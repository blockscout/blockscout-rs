// SPDX-License-Identifier: LicenseRef-Blockscout

//! Redirect and response-size limits of the Sourcify client, checked against a
//! minimal local HTTP server.

use bytes::Bytes;
use sourcify::{Client, ClientBuilder, EmptyCustomError, Error, SourcifyError};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const NOT_FOUND_BODY: &str = r#"{"customCode":"not_found","message":"not found"}"#;

/// Serves every connection with the response `respond` builds from the request
/// path, and counts the requests received.
async fn serve(
    respond: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let respond = Arc::new(respond);

    let counter = hits.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let respond = respond.clone();
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = socket.read(&mut buf).await.unwrap();
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..read]);
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let request = String::from_utf8_lossy(&request);
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let _ = socket.write_all(&respond(path)).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, hits)
}

fn response(status: &str, headers: &[(&str, &str)], body: &str) -> Vec<u8> {
    let mut response = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    response.into_bytes()
}

fn redirect(location: &str) -> Vec<u8> {
    response("302 Found", &[("Location", location)], "")
}

fn not_found() -> Vec<u8> {
    response(
        "404 Not Found",
        &[("Content-Type", "application/json")],
        NOT_FOUND_BODY,
    )
}

fn client(base_url: &str) -> ClientBuilder {
    ClientBuilder::default()
        .try_base_url(base_url)
        .unwrap()
        .max_retries(0)
}

async fn get_contract(
    client: &Client,
) -> Result<sourcify::VerifiedContract, Error<EmptyCustomError>> {
    client
        .get_contract_v2("1", Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]))
        .await
}

#[tokio::test]
async fn same_origin_redirect_is_followed() {
    let (base_url, hits) = serve(|path| {
        if path.starts_with("/v2/contract/") {
            redirect("/moved")
        } else {
            not_found()
        }
    })
    .await;

    let error = get_contract(&client(&base_url).build())
        .await
        .expect_err("not found expected");
    assert!(
        matches!(error, Error::Sourcify(SourcifyError::NotFound(_))),
        "expected NotFound after following the redirect, got: {error:?}"
    );
    assert_eq!(2, hits.load(Ordering::SeqCst));
}

#[tokio::test]
async fn cross_origin_redirect_is_rejected() {
    let (target_url, target_hits) = serve(|_| not_found()).await;
    let (base_url, _) = serve(move |_| redirect(&format!("{target_url}moved"))).await;

    let error = get_contract(&client(&base_url).build())
        .await
        .expect_err("redirect error expected");
    assert!(
        matches!(&error, Error::Reqwest(err) if err.is_redirect()),
        "expected a redirect error, got: {error:?}"
    );
    assert_eq!(0, target_hits.load(Ordering::SeqCst));
}

#[tokio::test]
async fn redirects_beyond_limit_are_rejected() {
    let (base_url, hits) = serve(|_| redirect("/again")).await;

    let error = get_contract(&client(&base_url).max_redirects(2).build())
        .await
        .expect_err("redirect error expected");
    assert!(
        matches!(&error, Error::Reqwest(err) if err.is_redirect()),
        "expected a redirect error, got: {error:?}"
    );
    // The original request plus two followed redirects.
    assert_eq!(3, hits.load(Ordering::SeqCst));
}

#[tokio::test]
async fn body_over_declared_limit_is_rejected() {
    let (base_url, _) = serve(|_| not_found()).await;

    let error = get_contract(
        &client(&base_url)
            .max_response_size(NOT_FOUND_BODY.len() - 1)
            .build(),
    )
    .await
    .expect_err("size error expected");
    assert!(
        matches!(&error, Error::Sourcify(SourcifyError::InternalServerError(msg)) if msg.contains("exceeds")),
        "expected an oversized-body error, got: {error:?}"
    );

    // A body exactly at the limit is accepted.
    let error = get_contract(
        &client(&base_url)
            .max_response_size(NOT_FOUND_BODY.len())
            .build(),
    )
    .await
    .expect_err("not found expected");
    assert!(
        matches!(error, Error::Sourcify(SourcifyError::NotFound(_))),
        "expected NotFound, got: {error:?}"
    );
}

#[tokio::test]
async fn chunked_body_over_limit_is_rejected() {
    // No `Content-Length`: the limit has to be enforced while streaming.
    let (base_url, _) = serve(|_| {
        let chunk = "a".repeat(64);
        let mut response =
            "HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_string();
        for _ in 0..4 {
            response.push_str(&format!("{:x}\r\n{chunk}\r\n", chunk.len()));
        }
        response.push_str("0\r\n\r\n");
        response.into_bytes()
    })
    .await;

    let error = get_contract(&client(&base_url).max_response_size(100).build())
        .await
        .expect_err("size error expected");
    assert!(
        matches!(&error, Error::Sourcify(SourcifyError::InternalServerError(msg)) if msg.contains("exceeds")),
        "expected an oversized-body error, got: {error:?}"
    );
}

#[tokio::test]
async fn etherscan_import_submission_is_not_retried() {
    let (base_url, hits) = serve(|_| response("503 Service Unavailable", &[], "")).await;

    let client = ClientBuilder::default()
        .try_base_url(&base_url)
        .unwrap()
        .max_retries(3)
        .build();
    client
        .verify_from_etherscan_v2("1", Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]), None)
        .await
        .expect_err("error expected");
    assert_eq!(1, hits.load(Ordering::SeqCst));

    // Lookups are still retried on transient errors.
    hits.store(0, Ordering::SeqCst);
    get_contract(&client).await.expect_err("error expected");
    assert!(hits.load(Ordering::SeqCst) > 1);
}
