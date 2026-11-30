// SPDX-License-Identifier: LicenseRef-Blockscout

use crate::{
    entity::subgraph::domain_event::DomainEventTransaction,
    protocols::{DomainName, Protocol},
    subgraph::{pagination::Order, sql::DbErr, EventSort, GetDomainHistoryInput},
};
use anyhow::Context;
use lazy_static::lazy_static;
use sqlx::postgres::PgPool;
use std::time::Duration;
use tera::Tera;
use tracing::instrument;

#[instrument(
    name = "find_transaction_events",
    skip(pool),
    err(level = "error"),
    level = "info"
)]
pub async fn find_transaction_events(
    pool: &PgPool,
    protocol: &Protocol,
    name: &DomainName,
    input: &GetDomainHistoryInput,
    statement_timeout: Duration,
) -> Result<Vec<DomainEventTransaction>, DbErr> {
    let sort = input.sort;
    let order = input.order;
    let cursor = input.pagination.cursor;
    let sql = sql_events_of_domain(&protocol.subgraph_schema, sort, order, cursor.is_some())
        .context("building sql from template")?;
    // One extra row tells whether there is a next page.
    let limit = i64::from(input.pagination.page_size) + 1;
    let mut query = sqlx::query_as(&sql).bind(name.id()).bind(limit);
    if let Some(cursor) = cursor {
        query = query
            .bind(cursor.block_number)
            .bind(cursor.transaction_id.as_slice().to_vec());
    }
    // Dropping the future on the request deadline does not stop the statement
    // on the server, so the database enforces the same budget. `SET LOCAL`
    // keeps the setting scoped to this transaction, not the pooled connection.
    let mut tx = pool.begin().await?;
    sqlx::query(&format!(
        "SET LOCAL statement_timeout = {}",
        statement_timeout.as_millis().max(1)
    ))
    .execute(&mut *tx)
    .await?;
    let transactions: Vec<DomainEventTransaction> = query.fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(transactions)
}

const SQL_HISTORY_TEMPLATE: &str = include_str!("history.sql");

lazy_static! {
    pub static ref TEMPLATES: Tera = {
        let mut tera = Tera::default();
        tera.add_raw_template("history.sql", SQL_HISTORY_TEMPLATE)
            .expect("failed to parse history.sql");
        tera.autoescape_on(vec![".sql"]);
        tera
    };
    pub static ref DEFAULT_HISTORY_CONTEXT: tera::Context = {
        tera::Context::from_value(serde_json::json!({
            "domain_event_tables": [
                "transfer",
                "new_owner",
                "new_resolver",
                "new_ttl",
                "wrapped_transfer",
                "name_wrapped",
                "name_unwrapped",
                "fuses_set",
                "expiry_extended",
            ],
            "resolver_event_tables": [
                "addr_changed",
                "multicoin_addr_changed",
                "name_changed",
                "abi_changed",
                "pubkey_changed",
                "text_changed",
                "contenthash_changed",
                "interface_changed",
                "authorisation_changed",
                "version_changed",
            ],
            "registration_event_tables": [
                "name_registered",
                "name_renewed",
                "name_transferred"
            ]
        }))
        .expect("failed to load history context")
    };
}

fn sql_events_of_domain(
    schema: &str,
    sort: EventSort,
    order: Order,
    has_cursor: bool,
) -> Result<String, tera::Error> {
    let mut context = DEFAULT_HISTORY_CONTEXT.clone();
    context.insert("schema", schema);
    context.insert("sort", &sort.to_string());
    context.insert("order", &order.to_string());
    context.insert("has_cursor", &has_cursor);
    TEMPLATES.render("history.sql", &context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn events_sql_works() {
        let sql = sql_events_of_domain("sgd1", EventSort::BlockNumber, Order::Asc, false)
            .expect("failed to render history.sql");
        let expected = include_str!("history_expected.sql");
        assert_eq!(sql, expected);
    }

    #[test]
    fn events_sql_with_cursor_works() {
        let asc = sql_events_of_domain("sgd1", EventSort::BlockNumber, Order::Asc, true)
            .expect("failed to render history.sql");
        assert!(asc.contains("HAVING (block_number, transaction_id) > ($3, $4)\n"));
        assert!(asc.contains("ORDER BY block_number asc, transaction_id asc\nLIMIT $2\n"));

        let desc = sql_events_of_domain("sgd1", EventSort::BlockNumber, Order::Desc, true)
            .expect("failed to render history.sql");
        assert!(desc.contains("HAVING (block_number, transaction_id) < ($3, $4)\n"));
        assert!(desc.contains("ORDER BY block_number desc, transaction_id desc\nLIMIT $2\n"));
    }
}
