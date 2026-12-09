// SPDX-License-Identifier: LicenseRef-Blockscout

use super::{
    api_client::SourcifyApiClient,
    types::{Error, Success},
};
use anyhow::anyhow;
use blockscout_display_bytes::decode_hex;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationRequest {
    pub address: String,
    pub chain: String,
    pub files: BTreeMap<String, String>,
    /// Retained for API compatibility. The Sourcify v2 metadata endpoint infers
    /// the target contract from the supplied metadata, so this is unused.
    pub chosen_contract: Option<usize>,
}

pub async fn verify(
    sourcify_client: Arc<SourcifyApiClient>,
    request: VerificationRequest,
) -> Result<Success, Error> {
    let address = decode_hex(&request.address)
        .map_err(|err| {
            Error::BadRequest(anyhow!(
                "invalid contract address '{}': {err}",
                request.address
            ))
        })?
        .into();

    let chain_id = validate_chain_id(&request.chain)?;
    let (sources, metadata) = split_metadata_and_sources(request.files)?;

    let verified_contract = sourcify_client
        .lib_client()
        .verify_via_metadata_v2(&chain_id, address, sources, metadata, None)
        .await
        .map_err(error_handler::process_sourcify_error)?;

    Success::try_from(verified_contract)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyFromEtherscanRequest {
    pub address: bytes::Bytes,
    pub chain: String,
}

pub async fn verify_from_etherscan(
    sourcify_client: Arc<SourcifyApiClient>,
    request: VerifyFromEtherscanRequest,
) -> Result<Success, Error> {
    let chain_id = validate_chain_id(&request.chain)?;
    let verified_contract = sourcify_client
        .lib_client()
        .verify_from_etherscan_v2(&chain_id, request.address, None)
        .await
        .map_err(error_handler::process_sourcify_error)?;

    Success::try_from(verified_contract)
}

/// Checks that `chain` is a decimal chain id and returns it in canonical form.
///
/// The chain id becomes a path segment of the Sourcify request URL, so
/// anything other than digits (`/`, `..`, `?`, `#`, ...) must not reach it.
fn validate_chain_id(chain: &str) -> Result<String, Error> {
    let is_decimal = !chain.is_empty() && chain.bytes().all(|b| b.is_ascii_digit());
    chain
        .parse::<u64>()
        .ok()
        .filter(|_| is_decimal)
        .map(|chain_id| chain_id.to_string())
        .ok_or_else(|| Error::Validation(format!("invalid chain id '{chain}'")))
}

/// Splits the uploaded files into the Solidity metadata document and the
/// remaining source files, as required by the Sourcify v2 metadata endpoint.
///
/// The metadata file is identified by its content (a JSON object carrying the
/// `compiler`, `settings` and `output` keys) rather than by a fixed file name,
/// mirroring how Sourcify itself detected it under the v1 file-upload flow.
fn split_metadata_and_sources(
    files: BTreeMap<String, String>,
) -> Result<(BTreeMap<String, String>, serde_json::Value), Error> {
    let mut sources = BTreeMap::new();
    let mut metadata = None;

    for (name, content) in files {
        if metadata.is_none() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
                let looks_like_metadata = value.get("compiler").is_some()
                    && value.get("settings").is_some()
                    && value.get("output").is_some();
                if looks_like_metadata {
                    metadata = Some(value);
                    continue;
                }
            }
        }
        sources.insert(name, content);
    }

    let metadata = metadata.ok_or_else(|| {
        Error::BadRequest(anyhow!(
            "no contract metadata was found among the provided files"
        ))
    })?;

    Ok((sources, metadata))
}

mod error_handler {
    use super::Error;
    use sourcify::{EmptyCustomError, VerifyFromEtherscanError};

    // Is public just to make it possible to use it for generics in outer functions.
    // Implementations for required custom errors are supposed to be added inside this module.
    //
    // Added to avoid passing the handler inside `process_sourcify_error`.
    pub trait ErrorHandler: Sized {
        fn handle(self) -> Error;
    }

    impl ErrorHandler for EmptyCustomError {
        fn handle(self) -> Error {
            // Empty error cannot be initialized
            unreachable!()
        }
    }

    impl ErrorHandler for VerifyFromEtherscanError {
        fn handle(self) -> Error {
            match self {
                VerifyFromEtherscanError::ChainNotSupported(msg) => Error::Verification(msg),
                VerifyFromEtherscanError::TooManyRequests(msg) => {
                    Error::Internal(anyhow::anyhow!(msg))
                }
                VerifyFromEtherscanError::ApiResponseError(msg) => {
                    Error::Internal(anyhow::anyhow!(msg))
                }
                VerifyFromEtherscanError::ContractNotVerified(msg) => Error::Verification(msg),
                VerifyFromEtherscanError::CannotGenerateSolcJsonInput(msg) => {
                    Error::Verification(msg)
                }
                VerifyFromEtherscanError::VerifiedWithErrors(msg) => Error::Verification(msg),
            }
        }
    }

    pub fn process_sourcify_error<E: std::error::Error + ErrorHandler>(
        error: sourcify::Error<E>,
    ) -> Error {
        match error {
            sourcify::Error::Reqwest(_) | sourcify::Error::ReqwestMiddleware(_) => {
                Error::Internal(anyhow::anyhow!(error.to_string()))
            }
            sourcify::Error::Sourcify(sourcify::SourcifyError::InternalServerError(_)) => {
                Error::Internal(anyhow::anyhow!(error.to_string()))
            }
            sourcify::Error::Sourcify(sourcify::SourcifyError::NotFound(msg)) => {
                Error::BadRequest(anyhow::anyhow!("{msg}"))
            }
            sourcify::Error::Sourcify(sourcify::SourcifyError::ChainNotSupported(msg)) => {
                Error::BadRequest(anyhow::anyhow!("{msg}"))
            }
            sourcify::Error::Sourcify(sourcify::SourcifyError::VerificationFailure(msg)) => {
                Error::Verification(msg)
            }
            sourcify::Error::Sourcify(sourcify::SourcifyError::BadRequest(_)) => {
                tracing::error!(target: "sourcify", "{error}");
                Error::Internal(anyhow::anyhow!("{error}"))
            }
            sourcify::Error::Sourcify(sourcify::SourcifyError::BadGateway(_)) => {
                tracing::error!(target: "sourcify", "{error}");
                Error::Internal(anyhow::anyhow!("{error}"))
            }
            sourcify::Error::Sourcify(sourcify::SourcifyError::UnexpectedStatusCode { .. }) => {
                tracing::error!(target: "sourcify", "{error}");
                Error::Internal(anyhow::anyhow!("{error}"))
            }
            sourcify::Error::Sourcify(sourcify::SourcifyError::Custom(err)) => {
                tracing::error!(target: "sourcify", "custom endpoint error: {err}");
                E::handle(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_chain_id_accepts_decimal_ids() {
        for (input, expected) in [
            ("1", "1"),
            ("11155111", "11155111"),
            ("007", "7"),
            ("18446744073709551615", "18446744073709551615"),
        ] {
            assert_eq!(expected, validate_chain_id(input).unwrap(), "input={input}");
        }
    }

    #[test]
    fn validate_chain_id_rejects_non_decimal_ids() {
        for input in [
            "",
            "+1",
            "-1",
            " 1",
            "1 ",
            "0x1",
            "1/../../files",
            "..",
            "1?a=b",
            "1#frag",
            "1%2F",
            "//evil.example",
            "18446744073709551616",
        ] {
            assert!(
                matches!(validate_chain_id(input), Err(Error::Validation(_))),
                "input={input:?}"
            );
        }
    }

    mod sourcify_requests {
        use super::*;
        use std::num::NonZeroU32;
        use wiremock::{
            matchers::{any, method, path_regex},
            Mock, MockServer, ResponseTemplate,
        };

        fn client(server: &MockServer) -> Arc<SourcifyApiClient> {
            let client = SourcifyApiClient::new(
                server.uri().parse().unwrap(),
                5,
                NonZeroU32::new(1).unwrap(),
                std::time::Duration::from_millis(10),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap();
            Arc::new(client)
        }

        fn etherscan_request(chain: &str) -> VerifyFromEtherscanRequest {
            VerifyFromEtherscanRequest {
                address: bytes::Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
                chain: chain.to_string(),
            }
        }

        async fn requests_received(server: &MockServer) -> usize {
            server.received_requests().await.unwrap().len()
        }

        #[tokio::test]
        async fn redirect_to_another_host_is_not_followed() {
            let sourcify = MockServer::start().await;
            let foreign = MockServer::start().await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(200))
                .mount(&foreign)
                .await;
            Mock::given(method("POST"))
                .and(path_regex("^/v2/verify/etherscan/1/"))
                .respond_with(
                    ResponseTemplate::new(302)
                        .insert_header("Location", format!("{}/steal", foreign.uri()).as_str()),
                )
                .mount(&sourcify)
                .await;

            let result = verify_from_etherscan(client(&sourcify), etherscan_request("1")).await;

            assert!(matches!(result, Err(Error::Internal(_))), "{result:?}");
            assert_eq!(1, requests_received(&sourcify).await);
            assert_eq!(0, requests_received(&foreign).await);
        }

        #[tokio::test]
        async fn invalid_chain_id_is_not_sent_to_sourcify() {
            let sourcify = MockServer::start().await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(500))
                .mount(&sourcify)
                .await;

            let result =
                verify_from_etherscan(client(&sourcify), etherscan_request("1/../../files/any"))
                    .await;
            assert!(matches!(result, Err(Error::Validation(_))), "{result:?}");

            let metadata_request = VerificationRequest {
                address: "0xdeadbeef".to_string(),
                chain: "1?x=".to_string(),
                files: BTreeMap::new(),
                chosen_contract: None,
            };
            let result = verify(client(&sourcify), metadata_request).await;
            assert!(matches!(result, Err(Error::Validation(_))), "{result:?}");

            assert_eq!(0, requests_received(&sourcify).await);
        }
    }
}
