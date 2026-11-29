// SPDX-License-Identifier: LicenseRef-Blockscout

use crate::{
    entity::subgraph::domain::{CreationAddr2Name, CreationDomain},
    protocols::Protocol,
    subgraph::sql::{Addr2NameTable, DbErr, DOMAIN_BLOCK_RANGE_WHERE_CLAUSE},
};
use sqlx::{PgPool, Postgres, Transaction};

/// Block range of the rows BENS inserts itself. Rows written by graph-node
/// start at the block of the event that created them, never at 0.
const OFFCHAIN_ROW_BLOCK_RANGE: &str = "int4range(0, null)";

/// Saves an offchain resolution of `domain` into the subgraph table: the
/// current row of the domain is updated if there is one, otherwise a row is
/// inserted.
pub async fn upsert_offchain_domain(
    pool: &PgPool,
    domain: CreationDomain,
    protocol: &Protocol,
) -> Result<(), DbErr> {
    let schema = &protocol.subgraph_schema;
    let mut tx = pool.begin().await?;
    lock_domain(&mut tx, schema, &domain.id).await?;
    let updated = update_domain(&mut tx, schema, &domain).await?;
    if updated == 0 {
        create_domain(&mut tx, schema, &domain).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Drops what offchain resolution saved for `domain_id`, once the name no
/// longer resolves: rows BENS inserted are deleted, and rows indexed by
/// graph-node get back the address of their own resolver.
///
/// Rows untouched by offchain resolution are left as they are, since
/// graph-node always indexes `stored_offchain` and `resolved_with_wildcard`
/// as false. Returns the number of rows changed.
pub async fn forget_offchain_domain(
    pool: &PgPool,
    domain_id: &str,
    protocol: &Protocol,
) -> Result<u64, DbErr> {
    let schema = &protocol.subgraph_schema;
    let mut tx = pool.begin().await?;
    lock_domain(&mut tx, schema, domain_id).await?;
    let deleted = sqlx::query(&format!(
        r#"
        DELETE FROM {schema}.domain
        WHERE
            id = $1
            AND block_range = {OFFCHAIN_ROW_BLOCK_RANGE}
            AND (stored_offchain OR resolved_with_wildcard)
        "#
    ))
    .bind(domain_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let restored = sqlx::query(&format!(
        r#"
        UPDATE {schema}.domain d
        SET
            resolved_address = (
                SELECT r.addr
                FROM {schema}.resolver r
                WHERE r.id = d.resolver AND r.{DOMAIN_BLOCK_RANGE_WHERE_CLAUSE}
                LIMIT 1
            ),
            stored_offchain = false,
            resolved_with_wildcard = false
        WHERE
            d.id = $1
            AND d.{DOMAIN_BLOCK_RANGE_WHERE_CLAUSE}
            AND (d.stored_offchain OR d.resolved_with_wildcard)
        "#
    ))
    .bind(domain_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(deleted + restored)
}

pub async fn create_or_update_reverse_record_in_addr2name(
    pool: &PgPool,
    reverse_record: CreationAddr2Name,
    protocol: &Protocol,
) -> Result<(), DbErr> {
    Addr2NameTable::upsert_reverse_record(pool, reverse_record, protocol).await
}

/// Serializes writes of one domain id across all BENS replicas sharing the
/// database until the transaction ends. graph-node tables do not have to
/// carry a unique constraint on `id`, so `ON CONFLICT` cannot be relied on.
async fn lock_domain(
    tx: &mut Transaction<'_, Postgres>,
    schema: &str,
    domain_id: &str,
) -> Result<(), DbErr> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("bens-offchain-domain:{schema}:{domain_id}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn create_domain(
    tx: &mut Transaction<'_, Postgres>,
    schema: &str,
    domain: &CreationDomain,
) -> Result<(), DbErr> {
    sqlx::query(&format!(
        r#"
        INSERT INTO {schema}.domain (
            id,
            name,
            label_name,
            labelhash,
            parent,
            subdomain_count,
            resolved_address,
            resolver,
            is_migrated,
            owner,
            created_at,
            stored_offchain,
            resolved_with_wildcard,
            block_range
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, {OFFCHAIN_ROW_BLOCK_RANGE})
        "#
    ))
    .bind(&domain.id)
    .bind(&domain.name)
    .bind(&domain.label_name)
    .bind(&domain.labelhash)
    .bind(&domain.parent)
    .bind(domain.subdomain_count)
    .bind(&domain.resolved_address)
    .bind(&domain.resolver)
    .bind(domain.is_migrated)
    .bind(&domain.owner)
    .bind(&domain.created_at)
    .bind(domain.stored_offchain)
    .bind(domain.resolved_with_wildcard)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Updates the current row of the domain, returns the number of rows updated.
async fn update_domain(
    tx: &mut Transaction<'_, Postgres>,
    schema: &str,
    domain: &CreationDomain,
) -> Result<u64, DbErr> {
    let result = sqlx::query(&format!(
        r#"
        UPDATE {schema}.domain
        SET
            resolved_address = $2,
            stored_offchain = $3,
            resolved_with_wildcard = $4,
            expiry_date = COALESCE($5, expiry_date),
            resolver = COALESCE($6, resolver)
        WHERE id = $1 AND {DOMAIN_BLOCK_RANGE_WHERE_CLAUSE}
        "#
    ))
    .bind(&domain.id)
    .bind(&domain.resolved_address)
    .bind(domain.stored_offchain)
    .bind(domain.resolved_with_wildcard)
    .bind(&domain.expiry_date)
    .bind(&domain.resolver)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    const VITALIK_ID: &str = "0xee6c4522aab0003e8d14cd40a6af439055fd2577951148c14b6cea9a53475835";
    const VITALIK_ADDR: &str = "0xd8da6bf26964af9d7eed9e03e53415d37aa96045";
    const NEW_ID: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
    const ADDR_A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ADDR_B: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
    struct Row {
        block_range: String,
        resolved_address: Option<String>,
        stored_offchain: bool,
        resolved_with_wildcard: bool,
    }

    fn protocol() -> Protocol {
        Protocol {
            subgraph_schema: "sgd1".to_string(),
            ..Default::default()
        }
    }

    /// The fixture inserts rows with explicit vids and leaves the sequence at
    /// its start, so inserts relying on the default would collide.
    async fn sync_vid_sequence(pool: &PgPool) {
        sqlx::query("SELECT setval('sgd1.domain_vid_seq', (SELECT max(vid) FROM sgd1.domain))")
            .execute(pool)
            .await
            .unwrap();
    }

    fn offchain_domain(id: &str, addr: &str) -> CreationDomain {
        CreationDomain {
            id: id.to_string(),
            name: Some("sub.offchain.eth".to_string()),
            resolved_address: Some(addr.to_string()),
            owner: "0x0000000000000000000000000000000000000000".to_string(),
            stored_offchain: true,
            resolved_with_wildcard: true,
            ..Default::default()
        }
    }

    async fn rows(pool: &PgPool, id: &str) -> Vec<Row> {
        sqlx::query_as(
            "SELECT block_range::text, resolved_address, stored_offchain, resolved_with_wildcard \
             FROM sgd1.domain WHERE id = $1 AND block_range @> 2147483647 ORDER BY vid",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn offchain_row(block_range: &str, addr: &str) -> Row {
        Row {
            block_range: block_range.to_string(),
            resolved_address: Some(addr.to_string()),
            stored_offchain: true,
            resolved_with_wildcard: true,
        }
    }

    fn indexed_vitalik() -> Row {
        Row {
            block_range: "[13695732,)".to_string(),
            resolved_address: Some(VITALIK_ADDR.to_string()),
            stored_offchain: false,
            resolved_with_wildcard: false,
        }
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn upsert_inserts_once_then_updates(pool: PgPool) {
        sync_vid_sequence(&pool).await;
        upsert_offchain_domain(&pool, offchain_domain(NEW_ID, ADDR_A), &protocol())
            .await
            .unwrap();
        assert_eq!(
            rows(&pool, NEW_ID).await,
            vec![offchain_row("[0,)", ADDR_A)]
        );

        upsert_offchain_domain(&pool, offchain_domain(NEW_ID, ADDR_B), &protocol())
            .await
            .unwrap();
        assert_eq!(
            rows(&pool, NEW_ID).await,
            vec![offchain_row("[0,)", ADDR_B)]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn upsert_waits_for_other_writer_of_same_domain(pool: PgPool) {
        sync_vid_sequence(&pool).await;
        // another replica is between its UPDATE and INSERT of the same id
        let mut other = pool.begin().await.unwrap();
        lock_domain(&mut other, "sgd1", NEW_ID).await.unwrap();
        create_domain(&mut other, "sgd1", &offchain_domain(NEW_ID, ADDR_A))
            .await
            .unwrap();

        let upsert = {
            let pool = pool.clone();
            tokio::spawn(async move {
                upsert_offchain_domain(&pool, offchain_domain(NEW_ID, ADDR_B), &protocol()).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!upsert.is_finished(), "upsert must wait for the lock");

        other.commit().await.unwrap();
        upsert.await.unwrap().unwrap();
        // it saw the committed row and updated it instead of inserting another
        assert_eq!(
            rows(&pool, NEW_ID).await,
            vec![offchain_row("[0,)", ADDR_B)]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn upsert_updates_indexed_row_in_place(pool: PgPool) {
        upsert_offchain_domain(&pool, offchain_domain(VITALIK_ID, ADDR_A), &protocol())
            .await
            .unwrap();
        assert_eq!(
            rows(&pool, VITALIK_ID).await,
            vec![offchain_row("[13695732,)", ADDR_A)]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_deletes_inserted_row(pool: PgPool) {
        sync_vid_sequence(&pool).await;
        upsert_offchain_domain(&pool, offchain_domain(NEW_ID, ADDR_A), &protocol())
            .await
            .unwrap();
        let changed = forget_offchain_domain(&pool, NEW_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(rows(&pool, NEW_ID).await, vec![]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_restores_address_of_indexed_row(pool: PgPool) {
        upsert_offchain_domain(&pool, offchain_domain(VITALIK_ID, ADDR_A), &protocol())
            .await
            .unwrap();
        let changed = forget_offchain_domain(&pool, VITALIK_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(rows(&pool, VITALIK_ID).await, vec![indexed_vitalik()]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_keeps_rows_without_offchain_resolution(pool: PgPool) {
        let changed = forget_offchain_domain(&pool, VITALIK_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(changed, 0);
        assert_eq!(rows(&pool, VITALIK_ID).await, vec![indexed_vitalik()]);
    }
}
