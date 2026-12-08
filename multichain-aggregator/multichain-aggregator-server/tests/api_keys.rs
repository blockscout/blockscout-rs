// SPDX-License-Identifier: LicenseRef-Blockscout

#![allow(dead_code)]
mod helpers;

use blockscout_service_launcher::database;
use helpers::{create_test_chains, init_server, upsert_api_keys};
use migration::{Migrator, MigratorTrait};
use multichain_aggregator_logic::types::api_keys::ApiKey;
use reqwest::StatusCode;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement, prelude::Uuid};
use serde_json::json;
use url::Url;

async fn import_status(base: &Url, key: &str, chain_id: &str) -> StatusCode {
    reqwest::Client::new()
        .post(base.join("/api/v1/import:batch").unwrap())
        .json(&json!({ "chain_id": chain_id, "api_key": key }))
        .send()
        .await
        .unwrap()
        .status()
}

async fn insert_plaintext_key(db: &DatabaseConnection, key: Uuid, chain_id: i64) {
    db.execute(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO api_keys (key, chain_id) VALUES ($1, $2)",
        [key.into(), chain_id.into()],
    ))
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "Needs database to run"]
async fn test_api_keys_are_validated_by_hash() {
    let db = database!(Migrator);
    let conn = db.client();
    create_test_chains(conn.as_ref(), 2).await;

    // A key provisioned before hashing was introduced: roll back the hashing
    // migration, insert the plaintext key, and let the migration backfill it.
    let legacy = ApiKey {
        key: Uuid::new_v4(),
        chain_id: 1,
    };
    Migrator::down(conn.as_ref(), Some(1)).await.unwrap();
    insert_plaintext_key(conn.as_ref(), legacy.key, legacy.chain_id).await;
    Migrator::up(conn.as_ref(), None).await.unwrap();

    // A key provisioned after: only the hash is stored.
    let hashed = ApiKey {
        key: Uuid::new_v4(),
        chain_id: 2,
    };
    upsert_api_keys(conn.as_ref(), vec![hashed.clone()])
        .await
        .unwrap();

    let base = init_server(db.db_url()).await;

    let legacy_key = legacy.key.to_string();
    let hashed_key = hashed.key.to_string();
    assert_eq!(import_status(&base, &legacy_key, "1").await, StatusCode::OK);
    assert_eq!(
        import_status(&base, &legacy_key.to_uppercase(), "1").await,
        StatusCode::OK
    );
    assert_eq!(import_status(&base, &hashed_key, "2").await, StatusCode::OK);

    // Valid key for a different chain.
    assert_eq!(
        import_status(&base, &hashed_key, "1").await,
        StatusCode::FORBIDDEN
    );
    // Unknown key.
    assert_eq!(
        import_status(&base, &Uuid::new_v4().to_string(), "1").await,
        StatusCode::FORBIDDEN
    );
}
