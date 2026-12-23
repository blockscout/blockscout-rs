// SPDX-License-Identifier: LicenseRef-Blockscout

//! HTTP smoke test of the operator write API: the `x-api-key` header must reach
//! the handler, and the JSON/HTTP contract (401, 404, 400) must hold.
//!
//! One test function on purpose: every `init_interchain_indexer_server` boots a
//! whole service and never shuts it down, so more of them exhaust the file
//! descriptor limit on macOS (see the `test` recipe in the justfile).

mod helpers;

use interchain_indexer_entity::stats_assets;
use reqwest::StatusCode;
use sea_orm::{ActiveValue::Set, EntityTrait};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ROUTE: &str = "/api/v1/admin/stats/assets:setIcon";
const TOKEN_ROUTE: &str = "/api/v1/admin/tokens:setIcon";
const RESCAN_ROUTE: &str = "/api/v1/admin/indexing:rescanBlockRanges";
const STOP_ROUTE: &str = "/api/v1/admin/indexing:stopBridge";
const START_ROUTE: &str = "/api/v1/admin/indexing:startBridge";
const RESET_ROUTE: &str = "/api/v1/admin/indexing:resetBridge";
const KEY: &str = "test-key";

#[tokio::test]
#[ignore = "needs database"]
async fn write_api_http_smoke() {
    let db = helpers::init_db("write_api", "write_api_http_smoke").await;
    let key_digest = hex::encode(Sha256::digest(KEY.as_bytes()));
    let base = helpers::init_interchain_indexer_server(db.db_url(), |mut settings| {
        settings
            .write_api
            .keys_sha256
            .insert("tester".to_string(), key_digest.clone());
        settings
    })
    .await;
    let url = base.join(ROUTE).unwrap();
    let client = reqwest::Client::new();

    let asset_id = stats_assets::Entity::insert(stats_assets::ActiveModel {
        icon_url: Set(None),
        ..Default::default()
    })
    .exec_with_returning(db.client().as_ref())
    .await
    .unwrap()
    .id;

    // The body is JSON and int64 values are JSON strings.
    let post = |key: Option<&str>, content_type: Option<&str>, body: Value| {
        let mut request = client.post(url.clone()).body(body.to_string());
        if let Some(key) = key {
            request = request.header("x-api-key", key);
        }
        if let Some(content_type) = content_type {
            request = request.header("content-type", content_type);
        }
        async move {
            let response = request.send().await.expect("request failed");
            let status = response.status();
            let body: Value = response.json().await.expect("body is not JSON");
            (status, body)
        }
    };
    let json_type = Some("application/json");
    let unknown_asset = json!({
        "stats_asset_id": "999999",
        "icon_url": "https://example.com/i.png",
        "reason": "smoke",
    });

    // No key: 401 with the gRPC `UNAUTHENTICATED` code in the body.
    let (status, body) = post(None, json_type, unknown_asset.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["code"], json!(16), "{body}");

    // A wrong key is the same 401.
    let (status, body) = post(Some("wrong-key"), json_type, unknown_asset.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // A valid key reaches the handler (so the header got into the request
    // metadata), which reports the unknown asset.
    let (status, body) = post(Some(KEY), json_type, unknown_asset).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], json!(5), "{body}");

    // The token method is routed the same way: a valid key reaches its handler,
    // which reports a token that has no row (and inserts none).
    let response = client
        .post(base.join(TOKEN_ROUTE).unwrap())
        .header("x-api-key", KEY)
        .header("content-type", "application/json")
        .body(
            json!({
                "chain_id": "1",
                "address": "0x00000000000000000000000000000000000000aa",
                "icon_url": "https://example.com/i.png",
                "reason": "smoke",
            })
            .to_string(),
        )
        .send()
        .await
        .expect("request failed");
    let status = response.status();
    let body: Value = response.json().await.expect("body is not JSON");
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], json!(5), "{body}");

    // The rescan method is routed and authenticated the same way, a dry run
    // included. The block range lies below the pair's scan floor, so a valid
    // key reaches the handler and is rejected there. A successful rescan needs
    // a checkpoint, which this offline service never writes; it is verified
    // below the HTTP layer.
    let rescan = |key: Option<&str>| {
        let mut request = client
            .post(base.join(RESCAN_ROUTE).unwrap())
            .header("content-type", "application/json")
            .body(
                json!({
                    "ranges": [{
                        "bridge_id": 1,
                        "chain_id": "1",
                        "from_block": "10",
                        "to_block": "20",
                    }],
                    "reason": "smoke",
                    "dry_run": true,
                })
                .to_string(),
            );
        if let Some(key) = key {
            request = request.header("x-api-key", key);
        }
        async move {
            let response = request.send().await.expect("request failed");
            let status = response.status();
            let body: Value = response.json().await.expect("body is not JSON");
            (status, body)
        }
    };
    let (status, body) = rescan(None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["code"], json!(16), "{body}");
    let (status, body) = rescan(Some(KEY)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], json!(3), "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("below the scan floor")),
        "{body}"
    );

    // The lifecycle methods. Bridge 1 is in the configuration, so stopping it
    // applies whether or not its offline indexer started; starting an unknown
    // bridge is refused by the handler.
    let lifecycle = |route: &str, bridge_id: i32| {
        let request = client
            .post(base.join(route).unwrap())
            .header("x-api-key", KEY)
            .header("content-type", "application/json")
            .body(json!({"bridge_id": bridge_id, "reason": "smoke"}).to_string());
        async move {
            let response = request.send().await.expect("request failed");
            let status = response.status();
            let body: Value = response.json().await.expect("body is not JSON");
            (status, body)
        }
    };
    let (status, body) = lifecycle(STOP_ROUTE, 1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state_after"], json!("stopped"), "{body}");
    assert_eq!(body["changed"], json!(true), "{body}");
    assert!(
        body["audit_id"].is_string(),
        "int64 is a JSON string: {body}"
    );
    let (status, body) = lifecycle(START_ROUTE, 999).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], json!(3), "{body}");

    // A dry run of a reset reports and writes nothing; an apply under another
    // name is refused.
    let reset = |body: Value| {
        let request = client
            .post(base.join(RESET_ROUTE).unwrap())
            .header("x-api-key", KEY)
            .header("content-type", "application/json")
            .body(body.to_string());
        async move {
            let response = request.send().await.expect("request failed");
            let status = response.status();
            let body: Value = response.json().await.expect("body is not JSON");
            (status, body)
        }
    };
    let (status, body) = reset(json!({"bridge_id": 1, "reason": "smoke", "dry_run": true})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["operation_id"], Value::Null, "{body}");
    assert_eq!(body["impact"]["will_start"], json!(false), "{body}");
    assert!(
        body["impact"]["rows"][0]["rows"].is_string(),
        "uint64 is a JSON string: {body}"
    );
    let name = body["impact"]["bridge_name"].clone();
    let token = body["confirmation_token"].clone();
    let apply = |name: Value, token: Value| {
        reset(json!({
            "bridge_id": 1,
            "reason": "smoke",
            "confirmation_token": token,
            "confirm_bridge_name": name,
        }))
    };
    let (status, body) = apply(json!("not the name"), token).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], json!(3), "{body}");
    // A token that is no longer valid: `FAILED_PRECONDITION`.
    let expired = format!("v1.1.{}", "0".repeat(64));
    let (status, body) = apply(name, json!(expired)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], json!(9), "{body}");

    // int64 as a JSON number is rejected before the handler.
    let (status, body) = post(
        Some(KEY),
        json_type,
        json!({
            "stats_asset_id": 999999,
            "icon_url": "https://example.com/i.png",
            "reason": "smoke",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // So is a body sent without `Content-Type: application/json`.
    let (status, body) = post(
        Some(KEY),
        None,
        json!({
            "stats_asset_id": asset_id.to_string(),
            "icon_url": "https://example.com/i.png",
            "reason": "smoke",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A request that passes everything applies, and `null` is explicit in the
    // response for an asset that had no icon.
    let (status, body) = post(
        Some(KEY),
        json_type,
        json!({
            "stats_asset_id": asset_id.to_string(),
            "icon_url": "https://example.com/i.png",
            "reason": "smoke",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body.get("icon_url_before"),
        Some(&Value::Null),
        "the field must be present and null, not omitted: {body}"
    );
    assert_eq!(body["icon_url_after"], json!("https://example.com/i.png"));
    assert!(
        body["audit_id"].is_string(),
        "int64 is a JSON string: {body}"
    );
}
