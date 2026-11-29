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
const ZERO_ADDRESS: &str = "0x0000000000000000000000000000000000000000";
/// Orders events of alias `e` latest first. graph-node writes the entities of
/// a block in no particular order, so `vid` cannot break ties within a block;
/// the log index can: it is the last part of every event id in these
/// subgraphs (`block-logIndex` or `block-txIndex-logIndex`), and numbers the
/// logs of the whole block.
const LATEST_EVENT_FIRST: &str = "e.block_number DESC, \
     substring(e.id from '-([0-9]+)$')::bigint DESC NULLS LAST, \
     e.vid DESC";

/// Saves an offchain resolution of `domain` into the subgraph table: the
/// current row of the domain is updated if there is one, otherwise a row is
/// inserted.
///
/// A direct answer, with neither CCIP Read nor a wildcard, is what graph-node
/// indexes itself from the resolver's events. An indexed row receiving one is
/// therefore set back to its indexed values instead, which also undoes an
/// offchain answer saved on it earlier. D3 answers are never direct.
pub async fn upsert_offchain_domain(
    pool: &PgPool,
    domain: CreationDomain,
    protocol: &Protocol,
) -> Result<(), DbErr> {
    let schema = &protocol.subgraph_schema;
    let direct = !domain.stored_offchain && !domain.resolved_with_wildcard;
    let mut tx = pool.begin().await?;
    lock_domain(&mut tx, schema, &domain.id).await?;
    if direct && indexed_row_exists(&mut tx, schema, &domain.id).await? {
        restore_indexed_rows(&mut tx, schema, &domain.id).await?;
    } else if update_domain(&mut tx, schema, &domain).await? == 0 {
        create_domain(&mut tx, schema, &domain).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Drops what offchain resolution saved for `domain_id`, once the name is
/// confirmed not to resolve: rows BENS inserted are deleted, and rows indexed
/// by graph-node are set back to their indexed values, see
/// [`restore_indexed_rows`]. Neither step relies on the resolution flags,
/// which older BENS versions left false on values they wrote. Returns the
/// number of rows changed.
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
        "#
    ))
    .bind(domain_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let restored = restore_indexed_rows(&mut tx, schema, domain_id).await?;
    tx.commit().await?;
    Ok(deleted + restored)
}

/// Resolvers graph-node indexed for `domain_ids`, as `(id, resolver)` pairs,
/// taken from the latest `NewResolver` event of each domain.
///
/// Events are read instead of `domain.resolver`, which BENS used to overwrite
/// with the resolver that answered, possibly a parent's: graph-node alone
/// writes the events. A domain whose latest event unset the resolver is
/// returned with the zero address, which does not parse as a resolver.
pub async fn find_indexed_resolvers(
    pool: &PgPool,
    protocol: &Protocol,
    domain_ids: &[String],
) -> Result<Vec<(String, String)>, DbErr> {
    let schema = &protocol.subgraph_schema;
    // one lookup per domain keeps the (domain, block_range) index usable,
    // which `domain = ANY(...)` would not
    let resolvers = sqlx::query_as(&format!(
        r#"
        SELECT ids.id, latest.resolver
        FROM unnest($1::text[]) AS ids(id)
        CROSS JOIN LATERAL (
            SELECT e.resolver
            FROM {schema}.new_resolver e
            WHERE e.domain = ids.id
            ORDER BY {LATEST_EVENT_FIRST}
            LIMIT 1
        ) latest
        "#
    ))
    .bind(domain_ids)
    .fetch_all(pool)
    .await?;
    Ok(resolvers)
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

/// Updates the current rows of the domain, returns how many there are.
///
/// The resolver of an indexed row is left as graph-node indexed it: the
/// resolver that answered may be a parent's, and writing it onto the row
/// would pin the name to it.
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
            resolver = CASE
                WHEN block_range = {OFFCHAIN_ROW_BLOCK_RANGE} THEN COALESCE($6, resolver)
                ELSE resolver
            END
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

async fn indexed_row_exists(
    tx: &mut Transaction<'_, Postgres>,
    schema: &str,
    domain_id: &str,
) -> Result<bool, DbErr> {
    let exists = sqlx::query_scalar(&format!(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM {schema}.domain
            WHERE
                id = $1
                AND {DOMAIN_BLOCK_RANGE_WHERE_CLAUSE}
                AND block_range <> {OFFCHAIN_ROW_BLOCK_RANGE}
        )
        "#
    ))
    .bind(domain_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Sets the current indexed rows of the domain back to what graph-node
/// indexed, returns the number of rows that differed.
///
/// The values are derived from the subgraph's own records, never from the
/// row, since older BENS versions overwrote both fields, without flags:
/// - the resolver comes from the latest `NewResolver` event; one that unset
///   it, or no event at all, means no resolver;
/// - the address is that resolver's `addr`. ENS-like subgraphs keep the
///   domain address equal to the `addr` of its current resolver: every write
///   of one copies or clears the other, `VersionChanged` included. D3 indexes
///   its address straight into `domain`, so this must not be used for D3.
///
/// Rows that already hold these values are not written.
async fn restore_indexed_rows(
    tx: &mut Transaction<'_, Postgres>,
    schema: &str,
    domain_id: &str,
) -> Result<u64, DbErr> {
    let result = sqlx::query(&format!(
        r#"
        UPDATE {schema}.domain d
        SET
            resolver = indexed.resolver,
            resolved_address = indexed.addr,
            stored_offchain = false,
            resolved_with_wildcard = false
        FROM (
            SELECT
                latest.resolver,
                (
                    SELECT r.addr
                    FROM {schema}.resolver r
                    WHERE r.id = latest.resolver AND r.{DOMAIN_BLOCK_RANGE_WHERE_CLAUSE}
                    LIMIT 1
                ) AS addr
            FROM (
                SELECT (
                    -- the subgraph records an unset resolver as the zero address
                    SELECT NULLIF(e.resolver, '{ZERO_ADDRESS}')
                    FROM {schema}.new_resolver e
                    WHERE e.domain = $1
                    ORDER BY {LATEST_EVENT_FIRST}
                    LIMIT 1
                ) AS resolver
            ) latest
        ) indexed
        WHERE
            d.id = $1
            AND d.{DOMAIN_BLOCK_RANGE_WHERE_CLAUSE}
            AND d.block_range <> {OFFCHAIN_ROW_BLOCK_RANGE}
            AND (
                d.resolver IS DISTINCT FROM indexed.resolver
                OR d.resolved_address IS DISTINCT FROM indexed.addr
                OR d.stored_offchain
                OR d.resolved_with_wildcard
            )
        "#
    ))
    .bind(domain_id)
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
    const VITALIK_RESOLVER: &str = "0x4976fb03c32e5b8cfe2b6ccb31c09ba78ebaba41-0xee6c4522aab0003e8d14cd40a6af439055fd2577951148c14b6cea9a53475835";
    const NEW_ID: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
    const ADDR_A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ADDR_B: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const RESOLVER_A: &str = "0x2222222222222222222222222222222222222222-0x11";
    const RESOLVER_B: &str = "0x3333333333333333333333333333333333333333-0x11";

    #[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
    struct Row {
        block_range: String,
        resolved_address: Option<String>,
        resolver: Option<String>,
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

    /// A wildcard answer served by a parent's resolver.
    fn offchain_domain(id: &str, addr: &str, resolver: &str) -> CreationDomain {
        CreationDomain {
            id: id.to_string(),
            name: Some("sub.offchain.eth".to_string()),
            resolved_address: Some(addr.to_string()),
            resolver: Some(resolver.to_string()),
            owner: "0x0000000000000000000000000000000000000000".to_string(),
            stored_offchain: true,
            resolved_with_wildcard: true,
            ..Default::default()
        }
    }

    async fn rows(pool: &PgPool, id: &str) -> Vec<Row> {
        sqlx::query_as(
            "SELECT block_range::text, resolved_address, resolver, stored_offchain, \
             resolved_with_wildcard \
             FROM sgd1.domain WHERE id = $1 AND block_range @> 2147483647 ORDER BY vid",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn saved_row(block_range: &str, addr: &str, resolver: &str) -> Row {
        Row {
            block_range: block_range.to_string(),
            resolved_address: Some(addr.to_string()),
            resolver: Some(resolver.to_string()),
            stored_offchain: true,
            resolved_with_wildcard: true,
        }
    }

    fn indexed_vitalik() -> Row {
        Row {
            block_range: "[13695732,)".to_string(),
            resolved_address: Some(VITALIK_ADDR.to_string()),
            resolver: Some(VITALIK_RESOLVER.to_string()),
            stored_offchain: false,
            resolved_with_wildcard: false,
        }
    }

    async fn upsert(pool: &PgPool, domain: CreationDomain) {
        upsert_offchain_domain(pool, domain, &protocol())
            .await
            .unwrap();
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn upsert_inserts_once_then_updates(pool: PgPool) {
        sync_vid_sequence(&pool).await;
        upsert(&pool, offchain_domain(NEW_ID, ADDR_A, RESOLVER_A)).await;
        assert_eq!(
            rows(&pool, NEW_ID).await,
            vec![saved_row("[0,)", ADDR_A, RESOLVER_A)]
        );

        upsert(&pool, offchain_domain(NEW_ID, ADDR_B, RESOLVER_B)).await;
        assert_eq!(
            rows(&pool, NEW_ID).await,
            vec![saved_row("[0,)", ADDR_B, RESOLVER_B)]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn upsert_waits_for_other_writer_of_same_domain(pool: PgPool) {
        sync_vid_sequence(&pool).await;
        // another replica is between its UPDATE and INSERT of the same id
        let mut other = pool.begin().await.unwrap();
        lock_domain(&mut other, "sgd1", NEW_ID).await.unwrap();
        create_domain(
            &mut other,
            "sgd1",
            &offchain_domain(NEW_ID, ADDR_A, RESOLVER_A),
        )
        .await
        .unwrap();

        let upsert = {
            let pool = pool.clone();
            tokio::spawn(async move {
                upsert_offchain_domain(
                    &pool,
                    offchain_domain(NEW_ID, ADDR_B, RESOLVER_A),
                    &protocol(),
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!upsert.is_finished(), "upsert must wait for the lock");

        other.commit().await.unwrap();
        upsert.await.unwrap().unwrap();
        // it saw the committed row and updated it instead of inserting another
        assert_eq!(
            rows(&pool, NEW_ID).await,
            vec![saved_row("[0,)", ADDR_B, RESOLVER_A)]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn upsert_keeps_resolver_of_indexed_row(pool: PgPool) {
        upsert(&pool, offchain_domain(VITALIK_ID, ADDR_A, RESOLVER_A)).await;
        assert_eq!(
            rows(&pool, VITALIK_ID).await,
            vec![saved_row("[13695732,)", ADDR_A, VITALIK_RESOLVER)]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn direct_answer_leaves_indexed_row_untouched(pool: PgPool) {
        sync_vid_sequence(&pool).await;
        let direct = CreationDomain {
            stored_offchain: false,
            resolved_with_wildcard: false,
            ..offchain_domain(VITALIK_ID, ADDR_A, RESOLVER_A)
        };
        upsert(&pool, direct).await;
        // neither changed nor duplicated by an insert
        assert_eq!(rows(&pool, VITALIK_ID).await, vec![indexed_vitalik()]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn direct_answer_undoes_earlier_offchain_answer(pool: PgPool) {
        upsert(&pool, offchain_domain(VITALIK_ID, ADDR_A, RESOLVER_A)).await;
        let direct = CreationDomain {
            stored_offchain: false,
            resolved_with_wildcard: false,
            ..offchain_domain(VITALIK_ID, ADDR_B, RESOLVER_B)
        };
        upsert(&pool, direct).await;
        assert_eq!(rows(&pool, VITALIK_ID).await, vec![indexed_vitalik()]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_deletes_inserted_rows_whatever_their_flags(pool: PgPool) {
        sync_vid_sequence(&pool).await;
        // a direct lookup ahead of the subgraph uses neither CCIP Read nor a wildcard
        let direct = CreationDomain {
            stored_offchain: false,
            resolved_with_wildcard: false,
            ..offchain_domain(NEW_ID, ADDR_A, RESOLVER_A)
        };
        upsert(&pool, direct).await;
        let changed = forget_offchain_domain(&pool, NEW_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(rows(&pool, NEW_ID).await, vec![]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_restores_address_of_indexed_row(pool: PgPool) {
        upsert(&pool, offchain_domain(VITALIK_ID, ADDR_A, RESOLVER_A)).await;
        let changed = forget_offchain_domain(&pool, VITALIK_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(rows(&pool, VITALIK_ID).await, vec![indexed_vitalik()]);
    }

    /// What older BENS versions left on an indexed row: a parent's resolver
    /// and its answer.
    async fn legacy_overwrite(pool: &PgPool) {
        legacy_overwrite_flagged(pool, true).await
    }

    /// `wildcard` false is a direct answer, which older versions wrote too.
    async fn legacy_overwrite_flagged(pool: &PgPool, wildcard: bool) {
        sqlx::query(
            "UPDATE sgd1.domain SET resolver = $1, resolved_address = $2, \
             resolved_with_wildcard = $3 WHERE id = $4",
        )
        .bind(RESOLVER_A)
        .bind(ADDR_A)
        .bind(wildcard)
        .bind(VITALIK_ID)
        .execute(pool)
        .await
        .unwrap();
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_restores_unflagged_values_of_older_versions(pool: PgPool) {
        legacy_overwrite_flagged(&pool, false).await;
        let changed = forget_offchain_domain(&pool, VITALIK_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(rows(&pool, VITALIK_ID).await, vec![indexed_vitalik()]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_restores_resolver_overwritten_by_older_versions(pool: PgPool) {
        legacy_overwrite(&pool).await;
        let changed = forget_offchain_domain(&pool, VITALIK_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(rows(&pool, VITALIK_ID).await, vec![indexed_vitalik()]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_follows_event_that_unset_resolver(pool: PgPool) {
        legacy_overwrite(&pool).await;
        sqlx::query(
            "INSERT INTO sgd1.new_resolver \
             (vid, block_range, id, domain, block_number, transaction_id, resolver) \
             VALUES (1000, '[20000000,)', '20000000-1', $1, 20000000, '\\x01', $2)",
        )
        .bind(VITALIK_ID)
        .bind(ZERO_ADDRESS)
        .execute(&pool)
        .await
        .unwrap();
        forget_offchain_domain(&pool, VITALIK_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(
            rows(&pool, VITALIK_ID).await,
            vec![Row {
                resolved_address: None,
                resolver: None,
                ..indexed_vitalik()
            }]
        );
    }

    /// In one later block the resolver is set (log 9) and then unset (log 10).
    /// The unset event is written first, so it has the lower vid, and `10`
    /// sorts before `9` as text.
    async fn set_then_unset_in_one_block(pool: &PgPool) {
        sqlx::query(
            "INSERT INTO sgd1.new_resolver \
             (vid, block_range, id, domain, block_number, transaction_id, resolver) VALUES \
             (1000, '[20000000,)', '20000000-10', $1, 20000000, '\\x01', $2), \
             (1001, '[20000000,)', '20000000-9', $1, 20000000, '\\x01', $3)",
        )
        .bind(VITALIK_ID)
        .bind(ZERO_ADDRESS)
        .bind(RESOLVER_A)
        .execute(pool)
        .await
        .unwrap();
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn indexed_resolvers_order_events_by_log_index(pool: PgPool) {
        set_then_unset_in_one_block(&pool).await;
        let ids = [VITALIK_ID.to_string()];
        let resolvers = find_indexed_resolvers(&pool, &protocol(), &ids)
            .await
            .unwrap();
        assert_eq!(
            resolvers,
            vec![(VITALIK_ID.to_string(), ZERO_ADDRESS.to_string())]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_orders_events_by_log_index(pool: PgPool) {
        legacy_overwrite(&pool).await;
        set_then_unset_in_one_block(&pool).await;
        forget_offchain_domain(&pool, VITALIK_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(
            rows(&pool, VITALIK_ID).await,
            vec![Row {
                resolved_address: None,
                resolver: None,
                ..indexed_vitalik()
            }]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn forget_keeps_rows_without_offchain_resolution(pool: PgPool) {
        let changed = forget_offchain_domain(&pool, VITALIK_ID, &protocol())
            .await
            .unwrap();
        assert_eq!(changed, 0);
        assert_eq!(rows(&pool, VITALIK_ID).await, vec![indexed_vitalik()]);
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn indexed_resolvers_come_from_resolver_events(pool: PgPool) {
        // the old upsert overwrote the resolver of indexed rows
        sqlx::query("UPDATE sgd1.domain SET resolver = $1 WHERE id = $2")
            .bind(RESOLVER_A)
            .bind(VITALIK_ID)
            .execute(&pool)
            .await
            .unwrap();
        let ids = [VITALIK_ID.to_string()];
        let resolvers = find_indexed_resolvers(&pool, &protocol(), &ids)
            .await
            .unwrap();
        // the latest of its two NewResolver events
        assert_eq!(
            resolvers,
            vec![(VITALIK_ID.to_string(), VITALIK_RESOLVER.to_string())]
        );
    }

    #[sqlx::test(migrations = "tests/migrations")]
    async fn indexed_resolvers_skip_rows_bens_inserted(pool: PgPool) {
        sync_vid_sequence(&pool).await;
        upsert(&pool, offchain_domain(NEW_ID, ADDR_A, RESOLVER_A)).await;
        let ids = [VITALIK_ID.to_string(), NEW_ID.to_string()];
        let resolvers = find_indexed_resolvers(&pool, &protocol(), &ids)
            .await
            .unwrap();
        assert_eq!(
            resolvers,
            vec![(VITALIK_ID.to_string(), VITALIK_RESOLVER.to_string())]
        );
    }
}
