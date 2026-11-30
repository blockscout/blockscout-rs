// SPDX-License-Identifier: LicenseRef-Blockscout

use alloy::primitives::TxHash;
use cached::proc_macro::cached;
use futures::StreamExt;
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::{policies::ExponentialBackoff, RetryTransientMiddleware};
use std::{collections::HashMap, fmt::Debug, sync::Arc};
use tokio::sync::Semaphore;
use tracing::instrument;

#[derive(Debug, Clone)]
pub struct BlockscoutClient {
    url: url::Url,
    inner: ClientWithMiddleware,
    max_concurrent_requests: usize,
    /// Caps upstream requests in flight to this Blockscout instance across all
    /// callers, so concurrent BENS requests cannot multiply the load on it.
    in_flight: Arc<Semaphore>,
}

impl BlockscoutClient {
    pub fn new(url: url::Url, max_concurrent_requests: usize, timeout_seconds: u64) -> Self {
        let max_concurrent_requests = max_concurrent_requests.max(1);
        let retry_policy = ExponentialBackoff::builder().build_with_max_retries(3);
        let client = ClientBuilder::new(
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(timeout_seconds))
                .build()
                .expect("valid client"),
        )
        .with(RetryTransientMiddleware::new_with_policy(retry_policy))
        .build();
        Self {
            url,
            inner: client,
            max_concurrent_requests,
            in_flight: Arc::new(Semaphore::new(max_concurrent_requests)),
        }
    }

    pub fn url(&self) -> &url::Url {
        &self.url
    }
}

use reqwest::StatusCode;
use serde::{de::DeserializeOwned, Deserialize};
#[derive(Debug, Clone, Deserialize)]
pub struct TransactionFrom {
    pub hash: alloy::primitives::Address,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Transaction {
    pub timestamp: String,
    pub method: Option<String>,
    pub from: TransactionFrom,
    pub hash: alloy::primitives::TxHash,
    pub block_number: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum Response<T> {
    Ok(T),
    NotFound(String),
    Error(String),
}

impl<T> Response<T>
where
    T: DeserializeOwned,
{
    async fn try_from_reqwest_response(
        response: reqwest::Response,
    ) -> reqwest_middleware::Result<Self> {
        let response = match response.status() {
            StatusCode::OK => Response::Ok(response.json().await?),
            StatusCode::NOT_FOUND => Response::NotFound(response.text().await?),
            _ => Response::Error(response.text().await?),
        };
        Ok(response)
    }
}

#[cached(
    key = "String",
    convert = r#"{ 
        let url = client.url();
        format!("{url}/tx/{transaction_hash:#}")
    }"#,
    result = true,
    time = 86_400, // 24 * 60 * 60 seconds
    size = 50_000,
)]
/// Only successful lookups are cached (`Err` is not), so a failed concurrent
/// fetch of the same transaction cannot overwrite a cached success.
async fn cached_transaction(
    client: &BlockscoutClient,
    transaction_hash: &alloy::primitives::TxHash,
) -> Result<Transaction, UncachedResponse> {
    // No `sync_writes` above: it would hold the cache-wide lock for the whole
    // upstream request and serialize every cache miss of the service behind it.
    let _permit = client
        .in_flight
        .acquire()
        .await
        .expect("semaphore is never closed");
    let response = client
        .inner
        .get(
            client
                .url
                .join(&format!("/api/v2/transactions/{transaction_hash:#x}"))
                .unwrap(),
        )
        .send()
        .await?;
    match Response::try_from_reqwest_response(response).await? {
        Response::Ok(transaction) => Ok(transaction),
        Response::NotFound(message) => Err(UncachedResponse::NotFound(message)),
        Response::Error(message) => Err(UncachedResponse::Error(message)),
    }
}

#[derive(Debug)]
enum UncachedResponse {
    Request(reqwest_middleware::Error),
    NotFound(String),
    Error(String),
}

impl From<reqwest_middleware::Error> for UncachedResponse {
    fn from(e: reqwest_middleware::Error) -> Self {
        Self::Request(e)
    }
}

impl From<reqwest::Error> for UncachedResponse {
    fn from(e: reqwest::Error) -> Self {
        reqwest_middleware::Error::from(e).into()
    }
}

impl BlockscoutClient {
    #[instrument(name = "blockscout_api:transaction", skip(self), err, level = "debug")]
    pub async fn transaction(
        &self,
        transaction_hash: &alloy::primitives::TxHash,
    ) -> reqwest_middleware::Result<Response<Transaction>> {
        match cached_transaction(self, transaction_hash).await {
            Ok(transaction) => Ok(Response::Ok(transaction)),
            Err(UncachedResponse::NotFound(message)) => Ok(Response::NotFound(message)),
            Err(UncachedResponse::Error(message)) => Ok(Response::Error(message)),
            Err(UncachedResponse::Request(e)) => Err(e),
        }
    }

    pub async fn transactions_batch(
        self: Arc<Self>,
        transaction_hashes: impl IntoIterator<Item = alloy::primitives::TxHash>,
    ) -> reqwest_middleware::Result<HashMap<TxHash, Response<Transaction>>> {
        let fetches = futures::stream::iter(transaction_hashes.into_iter().map(|hash| {
            let client = self.clone();
            async move {
                let result = client.transaction(&hash).await;
                result.map(|r| (hash, r))
            }
        }))
        .buffer_unordered(self.max_concurrent_requests)
        .collect::<Vec<_>>();
        let result = fetches
            .await
            .into_iter()
            .collect::<Result<HashMap<_, _>, _>>()?;
        Ok(result)
    }
}
