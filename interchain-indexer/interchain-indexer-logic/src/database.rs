// SPDX-License-Identifier: LicenseRef-Blockscout

use chrono::{NaiveDate, NaiveDateTime};
use interchain_indexer_entity::{
    avalanche_icm_blockchain_ids, bridge_contracts, bridges, chains, crosschain_messages,
    crosschain_transfers, indexer_checkpoints, indexer_failures, pending_messages,
    sea_orm_active_enums::{EdgeAmountSide, MessageStatus},
    stats_asset_edges, stats_asset_tokens, stats_assets, stats_chains, stats_chains_by_bridge,
    stats_messages, tokens,
};
use parking_lot::RwLock;
use sea_orm::{
    ActiveValue, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    DatabaseTransaction, DbErr, EntityTrait, FromQueryResult, IntoSimpleExpr, JoinType,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait, RelationTrait, Select,
    Statement, TransactionTrait, Value,
    entity::prelude::*,
    prelude::Expr,
    sea_query::{
        Alias, Asterisk, OnConflict, Order, Query, SelectStatement, SimpleExpr, UnionType,
    },
};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use anyhow::Context;

use crate::{
    IndexedChains, TokenInfoService,
    filters::ChainBridgeFilter,
    indexer::failure_ledger::interval::{BlockRange, FailedInterval, fold_adjacent, subtract},
    pagination::{
        MessagesPaginationLogic, OutputPagination, PaginationDirection, TransfersPaginationLogic,
    },
    stats::indexed_chains::{message_countable_condition, transfer_identity_ready_condition},
};

/// Outcome of a public message-details lookup.
///
/// Ambiguity (the same public message ID under more than one bridge) is a valid
/// data outcome, not a database failure — it stays in the `Ok` variant so the
/// API boundary can map it to `FailedPrecondition` rather than an internal error.
// The `Found` variant is intentionally unboxed: this outcome is produced once
// per single-message read and immediately destructured at the call site, so the
// size difference does not matter here.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum CrosschainMessageLookup {
    Found(crosschain_messages::Model, Vec<crosschain_transfers::Model>),
    NotFound,
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct MessagePathStatsRow {
    pub src_chain_id: i64,
    pub dst_chain_id: i64,
    pub messages_count: i64,
}

/// What a messages/transfers list is restricted to on top of its
/// `ChainBridgeFilter`: a `:byTx` / `:byAddress` path param or a plain
/// list's `q`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListSubject {
    All,
    /// `:byTx`: source or destination tx hash. A static list: page 1 has no
    /// prev marker.
    Transaction(Vec<u8>),
    /// `:byAddress` and a 20-byte `q`: the row's own sender or recipient.
    Address(Vec<u8>),
    /// A 32-byte `q`: source/destination tx hash or message `native_id`
    /// (the parent message's on transfers). Keeps its prev marker.
    Hash(Vec<u8>),
}

#[derive(Debug, FromQueryResult)]
pub struct JoinedTransfer {
    // transfer fields
    pub id: i64,
    pub message_id: i64,
    pub bridge_id: i32,
    pub index: i16,
    pub token_src_chain_id: i64,
    pub token_dst_chain_id: i64,
    pub src_amount: Option<BigDecimal>,
    pub dst_amount: Option<BigDecimal>,
    pub token_src_address: Option<Vec<u8>>,
    pub token_dst_address: Option<Vec<u8>>,
    pub sender_address: Option<Vec<u8>>,
    pub recipient_address: Option<Vec<u8>>,
    pub token_ids: Option<Vec<Decimal>>,

    // joined message fields
    pub status: MessageStatus,
    pub init_timestamp: NaiveDateTime,
    pub last_update_timestamp: Option<NaiveDateTime>,
    pub native_id: Option<Vec<u8>>,
    pub src_tx_hash: Option<Vec<u8>>,
    pub dst_tx_hash: Option<Vec<u8>>,
}

/// Batch size for startup stats backfill (per message pass and per transfer pass each round).
pub const STATS_BACKFILL_BATCH: u64 = 50;

#[derive(Debug, Default, Clone)]
pub struct BackfillStatsReport {
    pub messages_processed: usize,
    /// Candidate rows the message query selected this round, before
    /// projection. Deferred rows are permanently eligible-but-not-yet-final, so
    /// this (not `messages_processed`) is what tells the caller whether the
    /// message cursor should advance.
    pub messages_scanned: usize,
    /// Highest `id` among scanned message candidates this round (`None` when
    /// none were scanned). Feeds the next round's `min_id` so permanently
    /// deferred rows are not rescanned forever.
    pub messages_highest_candidate_id: Option<i64>,
    pub transfers_processed: usize,
    /// Candidate rows the transfer query selected this round, before
    /// projection. See [`Self::messages_scanned`].
    pub transfers_scanned: usize,
    /// Highest `id` among scanned transfer candidates this round. See
    /// [`Self::messages_highest_candidate_id`].
    pub transfers_highest_candidate_id: Option<i64>,
    /// Src/dst token keys from transfers projected this round (kickoff enrichment **after** tx).
    pub token_keys_for_enrichment: Vec<(i64, Vec<u8>)>,
}

#[derive(Clone)]
pub struct InterchainDatabase {
    pub db: Arc<DatabaseConnection>,

    bridges_names: Arc<RwLock<HashMap<i32, String>>>, // Lazy loaded bridge names
}

/// Bridge-qualified per-chain distinct user counts from `crosschain_messages`
/// (sender ∪ recipient). The `bridge_id IS NULL` rows are the global count,
/// deduplicated `(chain_id, address)` across every bridge — exactly today's
/// `stats_chains` semantics. The remaining rows are exact per-bridge distinct
/// counts, `GROUP BY (bridge_id, chain_id)`.
///
/// `MATERIALIZED` computes `bridge_user_pairs` once and shares it between both
/// arms, which is what buys the per-bridge report without a second full
/// canonical scan. Kept as a raw SQL string rather than a `sea_query` builder:
/// `sea_query` has no ergonomic way to express a `MATERIALIZED` CTE feeding two
/// grouped arms combined with `UNION ALL`.
///
/// No status filter except `invalidated`: a message whose source block was
/// replaced has no canonical sender (ADR-022). No transfer-to-message join,
/// NULL addresses excluded. The recompute is a periodic full refresh, so a
/// revived message counts again at the next run. Provisional rows
/// (`pending_finality`, `initiated` with an unconfirmed source) still count
/// until they resolve: the sender of a retracted relay is real, and an
/// unconfirmed source either confirms or becomes `invalidated`.
const STATS_CHAINS_MESSAGE_USER_COUNTS_SQL: &str = r#"
WITH bridge_user_pairs AS MATERIALIZED (
  SELECT bridge_id, src_chain_id AS chain_id, sender_address AS addr
  FROM crosschain_messages
  WHERE sender_address IS NOT NULL AND status <> 'invalidated'
  UNION
  SELECT bridge_id, dst_chain_id AS chain_id, recipient_address AS addr
  FROM crosschain_messages
  WHERE dst_chain_id IS NOT NULL AND recipient_address IS NOT NULL
    AND status <> 'invalidated'
)
SELECT NULL::integer AS bridge_id, chain_id, COUNT(DISTINCT addr)::bigint AS user_count
FROM bridge_user_pairs
GROUP BY chain_id
UNION ALL
SELECT bridge_id, chain_id, COUNT(*)::bigint AS user_count
FROM bridge_user_pairs
GROUP BY bridge_id, chain_id
"#;

/// Transfer-domain counterpart of [`STATS_CHAINS_MESSAGE_USER_COUNTS_SQL`]: same
/// shape, over `crosschain_transfers` token src/dst roles. No status filter
/// except `invalidated`: the transfers of an `invalidated` message are excluded
/// (ADR-022).
const STATS_CHAINS_TRANSFER_USER_COUNTS_SQL: &str = r#"
WITH bridge_user_pairs AS MATERIALIZED (
  SELECT t.bridge_id, t.token_src_chain_id AS chain_id, t.sender_address AS addr
  FROM crosschain_transfers t
  WHERE t.sender_address IS NOT NULL
    AND NOT EXISTS (
      SELECT 1 FROM crosschain_messages m
      WHERE m.id = t.message_id AND m.bridge_id = t.bridge_id
        AND m.status = 'invalidated')
  UNION
  SELECT t.bridge_id, t.token_dst_chain_id AS chain_id, t.recipient_address AS addr
  FROM crosschain_transfers t
  WHERE t.recipient_address IS NOT NULL
    AND NOT EXISTS (
      SELECT 1 FROM crosschain_messages m
      WHERE m.id = t.message_id AND m.bridge_id = t.bridge_id
        AND m.status = 'invalidated')
)
SELECT NULL::integer AS bridge_id, chain_id, COUNT(DISTINCT addr)::bigint AS user_count
FROM bridge_user_pairs
GROUP BY chain_id
UNION ALL
SELECT bridge_id, chain_id, COUNT(*)::bigint AS user_count
FROM bridge_user_pairs
GROUP BY bridge_id, chain_id
"#;

/// One row of either bridge-qualified count query. `bridge_id: None` is the
/// global (all-bridges-deduplicated) arm; `Some(_)` is one bridge's exact cell.
#[derive(Debug, FromQueryResult)]
struct BridgeChainUserCountRow {
    bridge_id: Option<i32>,
    chain_id: i64,
    user_count: i64,
}

/// At most ten deterministic `(chain_id, transfer_delta, message_delta)`
/// samples from [`StatsChainsRecomputeReport::samples`], for the startup/
/// recomputation overlap warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatsChainsOverlapSample {
    pub chain_id: i64,
    pub transfer_delta: i64,
    pub message_delta: i64,
}

/// Outcome of one [`InterchainDatabase::recompute_stats_chains`] run.
///
/// `*_overcount_users` counts **extra address contributions**, not people: an
/// address present on one chain in three bridges contributes 2, not 1. It is
/// computed across *all* configured and historical bridges, so it is an upper
/// bound for the overcount any particular multi-bridge request would actually
/// see (`GetChainsStats` requests only ever select a subset).
#[derive(Debug, Clone, Default)]
pub struct StatsChainsRecomputeReport {
    pub global_rows: usize,
    pub bridge_rows: usize,
    /// SUM over chains of `(SUM(per_bridge_count) - global_distinct_count)`.
    pub transfer_overcount_users: i64,
    pub message_overcount_users: i64,
    pub transfer_affected_chains: usize,
    pub message_affected_chains: usize,
    /// Deterministic, sorted by `chain_id`, truncated to 10.
    pub samples: Vec<StatsChainsOverlapSample>,
}

impl StatsChainsRecomputeReport {
    /// Whether this run found any actual cross-bridge duplicate-user impact
    /// (the recomputation-time signal, as opposed to `configured_overlaps()`'s
    /// structural configuration signal).
    pub fn has_overlap(&self) -> bool {
        self.transfer_overcount_users > 0 || self.message_overcount_users > 0
    }
}

/// Per-chain `SUM(per_bridge_count) - global_distinct_count`, for one domain
/// (message or transfer). Every chain with a positive global count has at
/// least one per-bridge contribution from the same source rows, so the delta
/// is always non-negative; `BTreeMap` keeps the result sorted by `chain_id` for
/// deterministic sample truncation.
fn stats_chains_overcount_by_chain(
    global_by_chain: &HashMap<i64, i64>,
    per_bridge_by_chain: &HashMap<(i32, i64), i64>,
) -> std::collections::BTreeMap<i64, i64> {
    let mut sum_per_bridge: HashMap<i64, i64> = HashMap::new();
    for (&(_, chain_id), &count) in per_bridge_by_chain {
        *sum_per_bridge.entry(chain_id).or_insert(0) += count;
    }

    sum_per_bridge
        .into_iter()
        .map(|(chain_id, sum)| {
            let global = global_by_chain.get(&chain_id).copied().unwrap_or(0);
            (chain_id, sum - global)
        })
        .collect()
}

#[derive(Copy, Clone)]
enum MessagePathDirection {
    Outgoing,
    Incoming,
}

/// Appends an `IN (...)` predicate over `column` for `ids` to `where_parts`,
/// pushing one bind value per id (via `to_value`) and advancing `*placeholder`.
/// No-op for an absent/empty set (an absent bridge/counterparty set is "all").
fn push_in_predicate<T: Copy>(
    where_parts: &mut Vec<String>,
    values: &mut Vec<Value>,
    placeholder: &mut usize,
    column: &str,
    ids: Option<&[T]>,
    to_value: impl Fn(T) -> Value,
) {
    if let Some(ids) = ids.filter(|s| !s.is_empty()) {
        let placeholders: Vec<String> = (0..ids.len())
            .map(|i| format!("${}", *placeholder + i))
            .collect();
        where_parts.push(format!("{column} IN ({})", placeholders.join(", ")));
        for &id in ids {
            values.push(to_value(id));
        }
        *placeholder += ids.len();
    }
}

/// Appends a parenthesized per-bridge indexed-chain restriction over
/// `bridge_col` / `src_col` / `dst_col`:
///
/// ```sql
/// (   bridge_id NOT IN ($7, $10)
///  OR (bridge_id = $7 AND src_chain_id IN ($8, $9) AND dst_chain_id IN ($8, $9))
///  OR (bridge_id = $10 AND src_chain_id IN ($11) AND dst_chain_id IN ($11)) )
/// ```
///
/// The first arm is the **permissive** one: a bridge missing from the current
/// config is not restricted, because deleting a bridge from `bridges.json` must
/// not hide history it did fully observe (ADR-004 Decision 5). It is not a leak.
/// A bridge that *is* listed but has an empty chain set gets the opposite
/// treatment: its `IN` lists render `FALSE`, and the `NOT IN` arm excludes it too.
///
/// No-op when `pairs` is `None`, and **also a no-op for `Some(&[])`** — with no
/// bridge configured every bridge is "absent", so nothing is restricted
/// (defensive only; the startup guard rejects an empty config).
///
/// The outer parentheses are mandatory. `where_parts` is joined with ` AND `, so
/// an unparenthesized `OR` would bind loosely and admit rows the caller did not
/// select. With the permissive arm present this is sharper than a plain `IN`
/// filter would be: unparenthesized, a single `bridge_col NOT IN (..)` disjunct
/// would satisfy the whole `WHERE` for any row of a decommissioned bridge,
/// disabling every other predicate in the same clause for that row.
///
/// All three tables this is used on (`stats_asset_edges`, `stats_messages`,
/// `stats_messages_days`) have NOT NULL chain columns, so no `IS NOT NULL` guard
/// is needed on the permissive arm. That guard exists only in
/// `ChainBridgeFilter::messages_condition()`, over the nullable
/// `crosschain_messages.dst_chain_id`.
pub(crate) fn push_indexed_pairs_predicate(
    where_parts: &mut Vec<String>,
    values: &mut Vec<Value>,
    placeholder: &mut usize,
    bridge_col: &str,
    src_col: &str,
    dst_col: &str,
    pairs: Option<&[(i32, Vec<i64>)]>,
) {
    let Some(pairs) = pairs.filter(|p| !p.is_empty()) else {
        return;
    };

    let mut bridge_placeholders: Vec<String> = Vec::with_capacity(pairs.len());
    let mut disjuncts: Vec<String> = Vec::with_capacity(pairs.len());

    for (bridge_id, chains) in pairs {
        let bridge_ph = format!("${}", *placeholder);
        values.push(Value::Int(Some(*bridge_id)));
        *placeholder += 1;
        bridge_placeholders.push(bridge_ph.clone());

        if chains.is_empty() {
            // Present with an empty set: this bridge observes nothing, so its
            // `IN` lists must render `FALSE` rather than the invalid `IN ()`.
            disjuncts.push(format!("({bridge_col} = {bridge_ph} AND FALSE)"));
            continue;
        }

        let chain_placeholders: Vec<String> = chains
            .iter()
            .map(|chain_id| {
                let ph = format!("${}", *placeholder);
                values.push(Value::BigInt(Some(*chain_id)));
                *placeholder += 1;
                ph
            })
            .collect();
        // The same placeholders are reused for both the src and dst `IN`
        // lists: bind each chain once, reference its placeholder twice.
        let chain_list = chain_placeholders.join(", ");
        disjuncts.push(format!(
            "({bridge_col} = {bridge_ph} AND {src_col} IN ({chain_list}) AND {dst_col} IN ({chain_list}))"
        ));
    }

    // The permissive arm: a bridge not in `pairs` is absent from the config and
    // stays unrestricted (ADR-004 Decision 5) — this is the decision, not a leak.
    let not_in = bridge_placeholders.join(", ");
    where_parts.push(format!(
        "({bridge_col} NOT IN ({not_in}) OR {})",
        disjuncts.join(" OR ")
    ));
}

/// Appends the `(c.id IN (...) OR sm.messages_count IS NOT NULL)` guard shared
/// by the `include_zero_chains` branches of `build_all_time_message_paths_query`
/// and `build_bounded_message_paths_query`.
///
/// Restricts the *invented zero rows* to the union over bridges in scope,
/// without deleting a real non-zero row that a removed bridge (permissive in
/// the aggregate above) still contributes. Without the `sm.messages_count IS
/// NOT NULL` escape, a bare `c.id IN (..)` would delete that row outright
/// instead of merely denying it a zero row — see coding-task-2b item 5.
///
/// `ids` contract:
/// - `None` is a no-op: no restriction. This is how the caller encodes
///   "restrict nothing" (opt-in, `AllIndexed`, or no bridge configured at all).
/// - `Some(empty)` means no chain is a zero-row candidate, so only real rows
///   survive (`sm.messages_count IS NOT NULL`). It binds no value and leaves
///   the placeholder untouched. This deliberately differs from
///   `push_in_predicate`, whose empty no-op is the "no bridge configured"
///   convention for real rows.
/// - A non-empty list advances `*placeholder` by `ids.len()`, same as every
///   other predicate-pushing block in this file. This is the last predicate
///   built in both call sites today, but the counter must stay correct
///   regardless of what a future change appends afterward.
fn push_zero_chains_guard_predicate(
    where_parts: &mut Vec<String>,
    values: &mut Vec<Value>,
    placeholder: &mut usize,
    ids: Option<&[i64]>,
) {
    match ids {
        None => {}
        Some([]) => where_parts.push("sm.messages_count IS NOT NULL".to_string()),
        Some(ids) => {
            let start = *placeholder;
            let placeholders: Vec<String> =
                (0..ids.len()).map(|i| format!("${}", start + i)).collect();
            values.extend(ids.iter().map(|id| Value::BigInt(Some(*id))));
            where_parts.push(format!(
                "(c.id IN ({}) OR sm.messages_count IS NOT NULL)",
                placeholders.join(", ")
            ));
            *placeholder += ids.len();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_all_time_message_paths_query(
    chain_id: i64,
    direction: MessagePathDirection,
    counterparty_chain_ids: Option<&[i64]>,
    bridge_ids: Option<&[i32]>,
    include_zero_chains: bool,
    indexed_pairs: Option<&[(i32, Vec<i64>)]>,
    indexed_chain_ids: Option<&[i64]>,
) -> (String, Vec<Value>) {
    let filter_column = match direction {
        MessagePathDirection::Outgoing => "src_chain_id",
        MessagePathDirection::Incoming => "dst_chain_id",
    };
    let counterparty_column = match direction {
        MessagePathDirection::Outgoing => "dst_chain_id",
        MessagePathDirection::Incoming => "src_chain_id",
    };

    if include_zero_chains {
        // Aggregate bridge rows for the focal chain before left-joining known
        // chains, so a configured counterparty with no matching bridge row is
        // still reported as zero. The bridge filter belongs inside the aggregate.
        let mut aggregate_where_parts = vec![format!("{filter_column} = $1")];
        let mut values = vec![Value::BigInt(Some(chain_id))];
        let mut placeholder = 2;

        push_in_predicate(
            &mut aggregate_where_parts,
            &mut values,
            &mut placeholder,
            "bridge_id",
            bridge_ids,
            |id| Value::Int(Some(id)),
        );
        push_indexed_pairs_predicate(
            &mut aggregate_where_parts,
            &mut values,
            &mut placeholder,
            "bridge_id",
            "src_chain_id",
            "dst_chain_id",
            indexed_pairs,
        );

        let mut where_parts = vec![
            "c.id <> $1".to_string(),
            "EXISTS (SELECT 1 FROM chains WHERE id = $1)".to_string(),
        ];
        push_in_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            "c.id",
            counterparty_chain_ids,
            |id| Value::BigInt(Some(id)),
        );
        push_zero_chains_guard_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            indexed_chain_ids,
        );

        let sql = match direction {
            MessagePathDirection::Outgoing => format!(
                r#"
SELECT $1::bigint AS src_chain_id,
       c.id AS dst_chain_id,
       COALESCE(sm.messages_count, 0)::bigint AS messages_count
FROM chains c
LEFT JOIN (
    SELECT dst_chain_id,
           SUM(messages_count)::bigint AS messages_count
    FROM stats_messages
    WHERE {}
    GROUP BY dst_chain_id
) sm ON sm.dst_chain_id = c.id
WHERE {}
ORDER BY messages_count DESC, src_chain_id ASC, dst_chain_id ASC
"#,
                aggregate_where_parts.join(" AND "),
                where_parts.join("\n  AND ")
            ),
            MessagePathDirection::Incoming => format!(
                r#"
SELECT c.id AS src_chain_id,
       $1::bigint AS dst_chain_id,
       COALESCE(sm.messages_count, 0)::bigint AS messages_count
FROM chains c
LEFT JOIN (
    SELECT src_chain_id,
           SUM(messages_count)::bigint AS messages_count
    FROM stats_messages
    WHERE {}
    GROUP BY src_chain_id
) sm ON sm.src_chain_id = c.id
WHERE {}
ORDER BY messages_count DESC, src_chain_id ASC, dst_chain_id ASC
"#,
                aggregate_where_parts.join(" AND "),
                where_parts.join("\n  AND ")
            ),
        };

        return (sql, values);
    }

    let mut where_parts = vec![format!("{filter_column} = $1")];
    let mut values = vec![Value::BigInt(Some(chain_id))];
    let mut placeholder = 2;

    // Counterparty and bridge restrictions compose through AND.
    push_in_predicate(
        &mut where_parts,
        &mut values,
        &mut placeholder,
        counterparty_column,
        counterparty_chain_ids,
        |id| Value::BigInt(Some(id)),
    );
    push_in_predicate(
        &mut where_parts,
        &mut values,
        &mut placeholder,
        "bridge_id",
        bridge_ids,
        |id| Value::Int(Some(id)),
    );
    push_indexed_pairs_predicate(
        &mut where_parts,
        &mut values,
        &mut placeholder,
        "bridge_id",
        "src_chain_id",
        "dst_chain_id",
        indexed_pairs,
    );

    // Collapse bridge rows into one row per directional edge before ordering.
    let sql = format!(
        r#"
SELECT src_chain_id,
       dst_chain_id,
       SUM(messages_count)::bigint AS messages_count
FROM stats_messages
WHERE {}
GROUP BY src_chain_id, dst_chain_id
ORDER BY messages_count DESC, src_chain_id ASC, dst_chain_id ASC
"#,
        where_parts.join(" AND ")
    );

    (sql, values)
}

#[allow(clippy::too_many_arguments)]
fn build_bounded_message_paths_query(
    chain_id: i64,
    from_date: Option<NaiveDate>,
    to_date: Option<NaiveDate>,
    direction: MessagePathDirection,
    counterparty_chain_ids: Option<&[i64]>,
    bridge_ids: Option<&[i32]>,
    include_zero_chains: bool,
    indexed_pairs: Option<&[(i32, Vec<i64>)]>,
    indexed_chain_ids: Option<&[i64]>,
) -> (String, Vec<Value>) {
    let filter_column = match direction {
        MessagePathDirection::Outgoing => "src_chain_id",
        MessagePathDirection::Incoming => "dst_chain_id",
    };
    let counterparty_column = match direction {
        MessagePathDirection::Outgoing => "dst_chain_id",
        MessagePathDirection::Incoming => "src_chain_id",
    };

    if include_zero_chains {
        let mut aggregate_where_parts = vec![format!("{filter_column} = $1")];
        let mut values = vec![Value::BigInt(Some(chain_id))];
        let mut placeholder = 2;

        if let Some(from_date) = from_date {
            aggregate_where_parts.push(format!("date >= ${placeholder}"));
            values.push(Value::ChronoDate(Some(Box::new(from_date))));
            placeholder += 1;
        }

        if let Some(to_date) = to_date {
            aggregate_where_parts.push(format!("date < ${placeholder}"));
            values.push(Value::ChronoDate(Some(Box::new(to_date))));
            placeholder += 1;
        }

        // Bridge restriction lives inside the daily aggregate.
        push_in_predicate(
            &mut aggregate_where_parts,
            &mut values,
            &mut placeholder,
            "bridge_id",
            bridge_ids,
            |id| Value::Int(Some(id)),
        );
        push_indexed_pairs_predicate(
            &mut aggregate_where_parts,
            &mut values,
            &mut placeholder,
            "bridge_id",
            "src_chain_id",
            "dst_chain_id",
            indexed_pairs,
        );

        let mut where_parts = vec![
            "c.id <> $1".to_string(),
            "EXISTS (SELECT 1 FROM chains WHERE id = $1)".to_string(),
        ];
        push_in_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            "c.id",
            counterparty_chain_ids,
            |id| Value::BigInt(Some(id)),
        );
        push_zero_chains_guard_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            indexed_chain_ids,
        );

        let sql = match direction {
            MessagePathDirection::Outgoing => format!(
                r#"
SELECT $1::bigint AS src_chain_id,
       c.id AS dst_chain_id,
       COALESCE(sm.messages_count, 0)::bigint AS messages_count
FROM chains c
LEFT JOIN (
    SELECT dst_chain_id,
           SUM(messages_count)::bigint AS messages_count
    FROM stats_messages_days
    WHERE {}
    GROUP BY dst_chain_id
) sm ON sm.dst_chain_id = c.id
WHERE {}
ORDER BY messages_count DESC, src_chain_id ASC, dst_chain_id ASC
"#,
                aggregate_where_parts.join(" AND "),
                where_parts.join("\n  AND ")
            ),
            MessagePathDirection::Incoming => format!(
                r#"
SELECT c.id AS src_chain_id,
       $1::bigint AS dst_chain_id,
       COALESCE(sm.messages_count, 0)::bigint AS messages_count
FROM chains c
LEFT JOIN (
    SELECT src_chain_id,
           SUM(messages_count)::bigint AS messages_count
    FROM stats_messages_days
    WHERE {}
    GROUP BY src_chain_id
) sm ON sm.src_chain_id = c.id
WHERE {}
ORDER BY messages_count DESC, src_chain_id ASC, dst_chain_id ASC
"#,
                aggregate_where_parts.join(" AND "),
                where_parts.join("\n  AND ")
            ),
        };

        return (sql, values);
    }

    let mut where_parts = vec![format!("{filter_column} = $1")];
    let mut values = vec![Value::BigInt(Some(chain_id))];
    let mut placeholder = 2;

    if let Some(from_date) = from_date {
        where_parts.push(format!("date >= ${placeholder}"));
        values.push(Value::ChronoDate(Some(Box::new(from_date))));
        placeholder += 1;
    }

    if let Some(to_date) = to_date {
        where_parts.push(format!("date < ${placeholder}"));
        values.push(Value::ChronoDate(Some(Box::new(to_date))));
        placeholder += 1;
    }

    // Counterparty and bridge restrictions compose through AND.
    push_in_predicate(
        &mut where_parts,
        &mut values,
        &mut placeholder,
        counterparty_column,
        counterparty_chain_ids,
        |id| Value::BigInt(Some(id)),
    );
    push_in_predicate(
        &mut where_parts,
        &mut values,
        &mut placeholder,
        "bridge_id",
        bridge_ids,
        |id| Value::Int(Some(id)),
    );
    push_indexed_pairs_predicate(
        &mut where_parts,
        &mut values,
        &mut placeholder,
        "bridge_id",
        "src_chain_id",
        "dst_chain_id",
        indexed_pairs,
    );

    (
        format!(
            r#"
SELECT src_chain_id,
       dst_chain_id,
       SUM(messages_count)::bigint AS messages_count
FROM stats_messages_days
WHERE {}
GROUP BY src_chain_id, dst_chain_id
ORDER BY messages_count DESC, src_chain_id ASC, dst_chain_id ASC
"#,
            where_parts.join(" AND ")
        ),
        values,
    )
}

/// Fold a caller-supplied `(range, reason)` list together in memory before it
/// reaches the database. When two inputs merge, the later one's reason wins
/// — consistent with `record_indexer_failures`'s "most recent reason wins"
/// rule for merges against existing rows.
///
/// Delegates to [`fold_adjacent`] rather than hand-rolling its own
/// sort-and-fold loop, so the merge predicate (`overlaps_or_adjacent` +
/// `merge_bounds`) has a single implementation shared with [`pre_union`].
fn pre_union_with_reason(ranges: Vec<(BlockRange, String)>) -> Vec<(BlockRange, String)> {
    fold_adjacent(ranges)
}

/// The UNION step shared by [`InterchainDatabase::record_indexer_failures`] and
/// [`InterchainDatabase::record_indexer_failures_tx`]: for each already-folded
/// `(from, to, reason)`, replaces the overlapping or adjacent rows of the pair
/// with one merged row. The caller owns the transaction.
async fn record_folded_failures(
    tx: &DatabaseTransaction,
    bridge_id: i32,
    chain_id: i64,
    merged: Vec<(i64, i64, String)>,
) -> Result<(), DbErr> {
    for (from_i64, to_i64, reason) in merged {
        let candidates = indexer_failures::Entity::find()
            .filter(indexer_failures::Column::BridgeId.eq(bridge_id))
            .filter(indexer_failures::Column::ChainId.eq(chain_id))
            .filter(indexer_failures::Column::FromBlock.lte(to_i64.saturating_add(1)))
            .filter(indexer_failures::Column::ToBlock.gte(from_i64.saturating_sub(1)))
            .lock_exclusive()
            .all(tx)
            .await?;

        let now = chrono::Utc::now().naive_utc();

        let merged_from = candidates
            .iter()
            .map(|c| c.from_block)
            .fold(from_i64, i64::min);
        let merged_to = candidates.iter().map(|c| c.to_block).fold(to_i64, i64::max);
        let attempts = candidates
            .iter()
            .map(|c| c.attempts)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        // `min(candidate created_at values, now())`: candidate
        // rows always predate `now`, so taking the plain min
        // of the non-null candidate values (defaulting to
        // `now` when there are none) is equivalent.
        let created_at = candidates
            .iter()
            .filter_map(|c| c.created_at)
            .min()
            .unwrap_or(now);

        if !candidates.is_empty() {
            let ids: Vec<i64> = candidates.iter().map(|c| c.id).collect();
            indexer_failures::Entity::delete_many()
                .filter(indexer_failures::Column::Id.is_in(ids))
                .exec(tx)
                .await?;
        }

        indexer_failures::Entity::insert(indexer_failures::ActiveModel {
            id: ActiveValue::NotSet,
            bridge_id: ActiveValue::Set(bridge_id),
            chain_id: ActiveValue::Set(chain_id),
            from_block: ActiveValue::Set(merged_from),
            to_block: ActiveValue::Set(merged_to),
            attempts: ActiveValue::Set(attempts),
            reason: ActiveValue::Set(Some(reason)),
            // Explicitly `Set`, never `NotSet`: the column
            // `DEFAULT`s to `now()`, so leaving it `NotSet`
            // would silently reset a merged hole's age and
            // disable `oldest_open_hole_age_seconds`.
            created_at: ActiveValue::Set(Some(created_at)),
            updated_at: ActiveValue::Set(Some(now)),
        })
        .exec(tx)
        .await?;
    }

    Ok(())
}

impl InterchainDatabase {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            bridges_names: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    // CONFIGURATION TABLE: chains
    pub async fn upsert_chains(&self, chains: Vec<chains::ActiveModel>) -> anyhow::Result<()> {
        if chains.is_empty() {
            return Ok(());
        }

        match chains::Entity::insert_many(chains)
            .on_conflict(
                OnConflict::column(chains::Column::Id)
                    .update_columns([
                        chains::Column::Name,
                        chains::Column::Icon,
                        chains::Column::Explorer,
                        chains::Column::CustomRoutes,
                    ])
                    .value(chains::Column::UpdatedAt, Expr::current_timestamp())
                    .to_owned(),
            )
            .exec(self.db.as_ref())
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::error!(err =? e, "Failed to upsert chains");
                Err(e.into())
            }
        }
    }

    pub async fn get_all_chains(&self) -> anyhow::Result<Vec<chains::Model>> {
        match chains::Entity::find()
            .order_by_asc(chains::Column::Id)
            .all(self.db.as_ref())
            .await
        {
            Ok(result) => Ok(result),

            Err(e) => {
                tracing::error!(err =? e, "Failed to fetch all chains");
                Err(e.into())
            }
        }
    }

    pub async fn get_chain_by_id(&self, chain_id: u64) -> anyhow::Result<Option<chains::Model>> {
        match chains::Entity::find_by_id(chain_id as i64)
            .one(self.db.as_ref())
            .await
        {
            Ok(result) => Ok(result),
            Err(e) => {
                tracing::error!(err =? e, chain_id, "Failed to fetch chain by id");
                Err(e.into())
            }
        }
    }

    pub async fn ensure_chain_exists(
        &self,
        chain_id: i64,
        preferred_name: Option<String>,
        icon: Option<String>,
    ) -> anyhow::Result<()> {
        if chains::Entity::find_by_id(chain_id)
            .one(self.db.as_ref())
            .await?
            .is_some()
        {
            return Ok(());
        }

        let try_insert = |name: String, icon: Option<String>| async move {
            let model = chains::ActiveModel {
                id: ActiveValue::Set(chain_id),
                name: ActiveValue::Set(name),
                icon: ActiveValue::Set(icon),
                ..Default::default()
            };

            chains::Entity::insert(model)
                .on_conflict(
                    OnConflict::column(chains::Column::Id)
                        .do_nothing()
                        .to_owned(),
                )
                .exec(self.db.as_ref())
                .await
        };

        let name = preferred_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("EVM Chain {chain_id}"));

        match try_insert(name.clone(), icon.clone()).await {
            Ok(_) => Ok(()),
            Err(err) => {
                // Most commonly: UNIQUE(name) violation. Retry with a deterministic unique-ish name.
                tracing::warn!(
                    err = ?err,
                    chain_id,
                    name = %name,
                    "failed to insert chains row; retrying with fallback name"
                );

                let fallback = format!("EVM Chain {chain_id}");
                try_insert(fallback, icon).await?;
                Ok(())
            }
        }
    }

    /// Load a map of Avalanche blockchain IDs (bytes in `avalanche_icm_blockchain_ids`)
    /// normalized as `0x`-prefixed hex strings to chain id.
    ///
    /// This is used to pre-populate a per-indexer in-memory cache so handlers don't need to
    /// hit the database for every log.
    pub async fn load_native_id_map(&self) -> anyhow::Result<HashMap<String, i64>> {
        avalanche_icm_blockchain_ids::Entity::find()
            .all(self.db.as_ref())
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(|row| {
                        (
                            format!("0x{}", hex::encode(row.blockchain_id)),
                            row.chain_id,
                        )
                    })
                    .collect::<HashMap<_, _>>()
            })
            .map_err(|e| {
                tracing::error!(
                    err = ?e,
                    "Failed to load avalanche_icm blockchain id -> chain id map"
                );
                e.into()
            })
    }

    pub async fn get_avalanche_icm_chain_id_by_blockchain_id(
        &self,
        blockchain_id: &[u8],
    ) -> anyhow::Result<Option<i64>> {
        let row = avalanche_icm_blockchain_ids::Entity::find_by_id(blockchain_id.to_vec())
            .one(self.db.as_ref())
            .await?;
        Ok(row.map(|m| m.chain_id))
    }

    pub async fn upsert_avalanche_icm_blockchain_id(
        &self,
        blockchain_id: Vec<u8>,
        chain_id: i64,
    ) -> anyhow::Result<()> {
        let insert = avalanche_icm_blockchain_ids::ActiveModel {
            blockchain_id: ActiveValue::Set(blockchain_id.clone()),
            chain_id: ActiveValue::Set(chain_id),
            ..Default::default()
        };

        // First, handle the common path: upsert by primary key (blockchain_id).
        // This covers re-mapping a previously seen blockchain_id.
        match avalanche_icm_blockchain_ids::Entity::insert(insert)
            .on_conflict(
                OnConflict::column(avalanche_icm_blockchain_ids::Column::BlockchainId)
                    .update_columns([avalanche_icm_blockchain_ids::Column::ChainId])
                    .value(
                        avalanche_icm_blockchain_ids::Column::UpdatedAt,
                        Expr::current_timestamp(),
                    )
                    .to_owned(),
            )
            .exec(self.db.as_ref())
            .await
        {
            Ok(_) => return Ok(()),
            Err(e) => {
                // If we hit UNIQUE(chain_id), update that row to point at the new blockchain_id.
                // (The mapping is conceptually 1 chain_id -> 1 blockchain_id.)
                let msg = e.to_string();
                let looks_like_unique_chain_id = msg.contains("avalanche_icm_blockchain_ids")
                    && msg.contains("chain_id")
                    && (msg.contains("duplicate") || msg.contains("unique"));
                if !looks_like_unique_chain_id {
                    return Err(e.into());
                }
            }
        }

        let res = avalanche_icm_blockchain_ids::Entity::update_many()
            .col_expr(
                avalanche_icm_blockchain_ids::Column::BlockchainId,
                Expr::val(blockchain_id).into(),
            )
            .col_expr(
                avalanche_icm_blockchain_ids::Column::UpdatedAt,
                Expr::current_timestamp().into(),
            )
            .filter(avalanche_icm_blockchain_ids::Column::ChainId.eq(chain_id))
            .exec(self.db.as_ref())
            .await?;

        if res.rows_affected == 0 {
            return Err(anyhow::anyhow!(
                "failed to upsert avalanche_icm_blockchain_ids: insert \
                 failed and no row updated"
            ));
        }

        Ok(())
    }

    // CONFIGURATION TABLE: bridges
    // Updating the name of a bridge with an existing ID is prohibited
    // Renaming a bridge is allowed only via a direct SQL request
    pub async fn upsert_bridges(&self, bridges: Vec<bridges::ActiveModel>) -> anyhow::Result<()> {
        // Extract id and name from input bridges for validation
        let bridge_id_name_map: HashMap<i32, String> = bridges
            .iter()
            .filter_map(|bridge| match (&bridge.id, &bridge.name) {
                (ActiveValue::Set(id), ActiveValue::Set(name)) => Some((*id, name.clone())),
                _ => None,
            })
            .collect();

        // Check existing bridges and validate id+name match
        let bridge_ids: Vec<i32> = bridge_id_name_map.keys().copied().collect();
        if !bridge_ids.is_empty() {
            match bridges::Entity::find()
                .filter(bridges::Column::Id.is_in(bridge_ids))
                .all(self.db.as_ref())
                .await
            {
                Ok(existing_bridges) => {
                    for existing in existing_bridges {
                        if let Some(expected_name) = bridge_id_name_map.get(&existing.id)
                            && existing.name != *expected_name
                        {
                            let err_msg = format!(
                                "Bridge with id {} exists but has different \
                                 name: expected '{}', found '{}'",
                                existing.id, expected_name, existing.name
                            );
                            tracing::error!("{}", err_msg);
                            return Err(anyhow::anyhow!(err_msg));
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(err =? e, "Failed to check existing bridges");
                    return Err(e.into());
                }
            }
        }

        self.db
            .transaction::<_, (), DbErr>(|tx| {
                Box::pin(async move {
                    // First, disable all existing bridges
                    // The upsert below will set the appropriate enabled flags for bridges in the input list
                    bridges::Entity::update_many()
                        .col_expr(bridges::Column::Enabled, Expr::value(false))
                        .exec(tx)
                        .await?;

                    // Next proceed with upsert (if any)
                    if !bridges.is_empty() {
                        bridges::Entity::insert_many(bridges)
                            .on_conflict(
                                OnConflict::column(bridges::Column::Id)
                                    .update_columns([
                                        bridges::Column::Type,
                                        bridges::Column::Enabled,
                                        bridges::Column::ApiUrl,
                                        bridges::Column::UiUrl,
                                        bridges::Column::DocsUrl,
                                    ])
                                    .to_owned(),
                            )
                            .exec(tx)
                            .await?;
                    }

                    Ok(())
                })
            })
            .await?;

        // Most likely bridges upserting will be invoked just on service startup,
        // but just in case, we invalidate the cache anyway.
        self.bridges_names.write().clear();

        Ok(())
    }

    pub async fn get_all_bridges(&self) -> anyhow::Result<Vec<bridges::Model>> {
        match bridges::Entity::find()
            .order_by_asc(bridges::Column::Id)
            .all(self.db.as_ref())
            .await
        {
            Ok(result) => Ok(result),
            Err(e) => {
                tracing::error!(err =? e, "Failed to fetch all bridges");
                Err(e.into())
            }
        }
    }

    pub async fn get_bridge_name(&self, bridge_id: i32) -> anyhow::Result<String> {
        if self.bridges_names.read().is_empty() {
            let bridges = self.get_all_bridges().await?;
            *self.bridges_names.write() = bridges.into_iter().map(|b| (b.id, b.name)).collect();
        }

        self.bridges_names
            .read()
            .get(&bridge_id)
            .cloned()
            .ok_or(anyhow::anyhow!("Unknown bridge id: {}", bridge_id))
    }

    pub async fn get_bridge(&self, bridge_id: i32) -> anyhow::Result<Option<bridges::Model>> {
        match bridges::Entity::find()
            .filter(bridges::Column::Id.eq(bridge_id))
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(result)) => Ok(Some(result)),
            Ok(None) => {
                tracing::error!(bridge_id =? bridge_id, "Bridge not found");
                Ok(None)
            }
            Err(e) => {
                tracing::error!(err =? e, bridge_id =? bridge_id, "Failed to fetch the bridge");
                Err(e.into())
            }
        }
    }

    // STATS ASSETS: canonical asset mapping and aggregated edges
    pub async fn create_stats_asset(
        &self,
        name: Option<String>,
        symbol: Option<String>,
        icon_url: Option<String>,
    ) -> anyhow::Result<stats_assets::Model> {
        let model = stats_assets::ActiveModel {
            name: ActiveValue::Set(name),
            symbol: ActiveValue::Set(symbol),
            icon_url: ActiveValue::Set(icon_url),
            ..Default::default()
        };
        match stats_assets::Entity::insert(model)
            .exec_with_returning(self.db.as_ref())
            .await
        {
            Ok(m) => Ok(m),
            Err(e) => {
                tracing::error!(err = ?e, "Failed to create stats asset");
                Err(e.into())
            }
        }
    }

    /// Links a token (chain_id, token_address) to a stats asset. Does not require a row in `tokens`.
    /// Fails if (chain_id, token_address) is already linked to another stats asset, or if
    /// this stats asset already has a different token on the same chain.
    pub async fn link_token_to_stats_asset(
        &self,
        stats_asset_id: i64,
        chain_id: i64,
        token_address: Vec<u8>,
    ) -> anyhow::Result<()> {
        let token_type = tokens::Entity::find_by_id((chain_id, token_address.clone()))
            .one(self.db.as_ref())
            .await?
            .map(|token| token.r#type)
            .unwrap_or_else(|| {
                interchain_indexer_entity::sea_orm_active_enums::TokenType::from_address(
                    &token_address,
                )
            });
        let model = stats_asset_tokens::ActiveModel {
            stats_asset_id: ActiveValue::Set(stats_asset_id),
            chain_id: ActiveValue::Set(chain_id),
            token_address: ActiveValue::Set(token_address),
            r#type: ActiveValue::Set(token_type),
            ..Default::default()
        };
        match stats_asset_tokens::Entity::insert(model)
            .exec(self.db.as_ref())
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::error!(
                    err = ?e,
                    stats_asset_id,
                    chain_id,
                    "Failed to link token to stats asset"
                );
                Err(e.into())
            }
        }
    }

    pub async fn get_stats_asset_by_id(
        &self,
        id: i64,
    ) -> anyhow::Result<Option<stats_assets::Model>> {
        match stats_assets::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await
        {
            Ok(r) => Ok(r),
            Err(e) => {
                tracing::error!(err = ?e, id, "Failed to fetch stats asset by id");
                Err(e.into())
            }
        }
    }

    pub async fn get_stats_asset_by_token(
        &self,
        chain_id: i64,
        token_address: &[u8],
    ) -> anyhow::Result<Option<stats_assets::Model>> {
        let token_row = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::ChainId.eq(chain_id))
            .filter(stats_asset_tokens::Column::TokenAddress.eq(token_address.to_vec()))
            .one(self.db.as_ref())
            .await?;
        let Some(t) = token_row else {
            return Ok(None);
        };
        stats_assets::Entity::find_by_id(t.stats_asset_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| {
                tracing::error!(
                    err = ?e,
                    stats_asset_id = t.stats_asset_id,
                    "Failed to fetch stats asset by token"
                );
                e.into()
            })
    }

    /// Creates or updates a stats asset edge: on insert sets transfers_count=1 and cumulative_amount;
    /// on conflict increments transfers_count and adds to cumulative_amount. Preserves `amount_side`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_or_update_stats_asset_edge(
        &self,
        src_stats_asset_id: i64,
        dst_stats_asset_id: i64,
        bridge_id: i32,
        src_chain_id: i64,
        dst_chain_id: i64,
        amount: sea_orm::prelude::BigDecimal,
        amount_side: EdgeAmountSide,
        decimals: Option<i16>,
    ) -> anyhow::Result<()> {
        // Tuple order re-derived from the regenerated entity: sea-orm-cli emits
        // `#[sea_orm(primary_key)]` in table column order, which puts the two
        // asset columns after `bridge_id` (they were appended after it).
        let existing = stats_asset_edges::Entity::find_by_id((
            src_chain_id,
            dst_chain_id,
            bridge_id,
            src_stats_asset_id,
            dst_stats_asset_id,
        ))
        .one(self.db.as_ref())
        .await?;

        if existing.is_some() {
            stats_asset_edges::Entity::update_many()
                .col_expr(
                    stats_asset_edges::Column::TransfersCount,
                    Expr::col(stats_asset_edges::Column::TransfersCount).add(1),
                )
                .col_expr(
                    stats_asset_edges::Column::CumulativeAmount,
                    Expr::col(stats_asset_edges::Column::CumulativeAmount).add(amount),
                )
                .col_expr(
                    stats_asset_edges::Column::UpdatedAt,
                    Expr::current_timestamp().into(),
                )
                .filter(stats_asset_edges::Column::SrcStatsAssetId.eq(src_stats_asset_id))
                .filter(stats_asset_edges::Column::DstStatsAssetId.eq(dst_stats_asset_id))
                .filter(stats_asset_edges::Column::BridgeId.eq(bridge_id))
                .filter(stats_asset_edges::Column::SrcChainId.eq(src_chain_id))
                .filter(stats_asset_edges::Column::DstChainId.eq(dst_chain_id))
                .exec(self.db.as_ref())
                .await
                .map_err(|e| {
                    tracing::error!(
                        err = ?e,
                        src_stats_asset_id,
                        dst_stats_asset_id,
                        bridge_id,
                        src_chain_id,
                        dst_chain_id,
                        "Failed to update stats asset edge"
                    );
                    e
                })?;
        } else {
            let model = stats_asset_edges::ActiveModel {
                src_stats_asset_id: ActiveValue::Set(src_stats_asset_id),
                dst_stats_asset_id: ActiveValue::Set(dst_stats_asset_id),
                bridge_id: ActiveValue::Set(bridge_id),
                src_chain_id: ActiveValue::Set(src_chain_id),
                dst_chain_id: ActiveValue::Set(dst_chain_id),
                transfers_count: ActiveValue::Set(1),
                cumulative_amount: ActiveValue::Set(amount),
                decimals: ActiveValue::Set(decimals),
                amount_side: ActiveValue::Set(amount_side),
                ..Default::default()
            };
            stats_asset_edges::Entity::insert(model)
                .exec(self.db.as_ref())
                .await
                .map_err(|e| {
                    tracing::error!(
                        err = ?e,
                        src_stats_asset_id,
                        dst_stats_asset_id,
                        bridge_id,
                        src_chain_id,
                        dst_chain_id,
                        "Failed to insert stats asset edge"
                    );
                    e
                })?;
        }
        Ok(())
    }

    /// Updates decimals for an existing edge. Does not change `amount_side`.
    pub async fn update_edge_decimals(
        &self,
        src_stats_asset_id: i64,
        dst_stats_asset_id: i64,
        bridge_id: i32,
        src_chain_id: i64,
        dst_chain_id: i64,
        decimals: i16,
    ) -> anyhow::Result<()> {
        let res = stats_asset_edges::Entity::update_many()
            .col_expr(stats_asset_edges::Column::Decimals, Expr::value(decimals))
            .col_expr(
                stats_asset_edges::Column::UpdatedAt,
                Expr::current_timestamp().into(),
            )
            .filter(stats_asset_edges::Column::SrcStatsAssetId.eq(src_stats_asset_id))
            .filter(stats_asset_edges::Column::DstStatsAssetId.eq(dst_stats_asset_id))
            .filter(stats_asset_edges::Column::BridgeId.eq(bridge_id))
            .filter(stats_asset_edges::Column::SrcChainId.eq(src_chain_id))
            .filter(stats_asset_edges::Column::DstChainId.eq(dst_chain_id))
            .exec(self.db.as_ref())
            .await
            .map_err(|e| {
                tracing::error!(
                    err = ?e,
                    src_stats_asset_id,
                    dst_stats_asset_id,
                    bridge_id,
                    src_chain_id,
                    dst_chain_id,
                    "Failed to update edge decimals"
                );
                e
            })?;
        if res.rows_affected == 0 {
            tracing::warn!(
                src_stats_asset_id,
                dst_stats_asset_id,
                bridge_id,
                src_chain_id,
                dst_chain_id,
                "update_edge_decimals: no row updated"
            );
        }
        Ok(())
    }

    pub async fn upsert_stats_chains(
        &self,
        chain_id: i64,
        unique_transfer_users_count: i64,
        unique_message_users_count: i64,
    ) -> anyhow::Result<()> {
        let model = stats_chains::ActiveModel {
            chain_id: ActiveValue::Set(chain_id),
            unique_transfer_users_count: ActiveValue::Set(unique_transfer_users_count),
            unique_message_users_count: ActiveValue::Set(unique_message_users_count),
            ..Default::default()
        };
        match stats_chains::Entity::insert(model)
            .on_conflict(
                OnConflict::column(stats_chains::Column::ChainId)
                    .update_columns([
                        stats_chains::Column::UniqueTransferUsersCount,
                        stats_chains::Column::UniqueMessageUsersCount,
                    ])
                    .value(stats_chains::Column::UpdatedAt, Expr::current_timestamp())
                    .to_owned(),
            )
            .exec(self.db.as_ref())
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::error!(err = ?e, chain_id, "Failed to upsert stats_chains");
                Err(e.into())
            }
        }
    }

    /// Full refresh of **both** `stats_chains` (global) and `stats_chains_by_bridge`
    /// (per-bridge) from `crosschain_messages` and `crosschain_transfers`, in one
    /// transaction.
    ///
    /// Counts distinct `(chain_id, address)` with **UNION** semantics between sender and
    /// recipient roles (no status filter, no transfer–message join) — unchanged from
    /// before this task, and still exactly what the global snapshot reflects. The
    /// per-bridge snapshot additionally isolates each bridge's own distinct
    /// `(chain_id, address)` set, which is what makes a single-bridge filtered read
    /// exact; summing it across a multi-bridge selection can still overcount an
    /// address present on the same chain through more than one selected bridge (see
    /// [`StatsChainsRecomputeReport`]).
    ///
    /// Implementation: `DELETE` all rows of both tables in this transaction, then
    /// batch-insert the recomputed snapshots (`ON CONFLICT` matches insert-only after
    /// the delete), then commit once. Any error rolls back both deletes and all
    /// inserts, so readers keep seeing the previous generation of both tables — the
    /// report is only returned after a successful commit.
    pub async fn recompute_stats_chains(&self) -> anyhow::Result<StatsChainsRecomputeReport> {
        let txn = self.db.begin().await?;
        let backend = txn.get_database_backend();

        let message_rows = BridgeChainUserCountRow::find_by_statement(Statement::from_string(
            backend,
            STATS_CHAINS_MESSAGE_USER_COUNTS_SQL,
        ))
        .all(&txn)
        .await?;

        let transfer_rows = BridgeChainUserCountRow::find_by_statement(Statement::from_string(
            backend,
            STATS_CHAINS_TRANSFER_USER_COUNTS_SQL,
        ))
        .all(&txn)
        .await?;

        let mut message_by_chain: HashMap<i64, i64> = HashMap::new();
        let mut message_by_bridge_chain: HashMap<(i32, i64), i64> = HashMap::new();
        for r in message_rows {
            match r.bridge_id {
                None => {
                    message_by_chain.insert(r.chain_id, r.user_count);
                }
                Some(bridge_id) => {
                    message_by_bridge_chain.insert((bridge_id, r.chain_id), r.user_count);
                }
            }
        }
        let mut transfer_by_chain: HashMap<i64, i64> = HashMap::new();
        let mut transfer_by_bridge_chain: HashMap<(i32, i64), i64> = HashMap::new();
        for r in transfer_rows {
            match r.bridge_id {
                None => {
                    transfer_by_chain.insert(r.chain_id, r.user_count);
                }
                Some(bridge_id) => {
                    transfer_by_bridge_chain.insert((bridge_id, r.chain_id), r.user_count);
                }
            }
        }

        let transfer_deltas =
            stats_chains_overcount_by_chain(&transfer_by_chain, &transfer_by_bridge_chain);
        let message_deltas =
            stats_chains_overcount_by_chain(&message_by_chain, &message_by_bridge_chain);

        let transfer_overcount_users: i64 = transfer_deltas.values().sum();
        let message_overcount_users: i64 = message_deltas.values().sum();
        let transfer_affected_chains = transfer_deltas.values().filter(|&&d| d > 0).count();
        let message_affected_chains = message_deltas.values().filter(|&&d| d > 0).count();

        let mut affected_chain_ids: BTreeSet<i64> = BTreeSet::new();
        affected_chain_ids.extend(
            transfer_deltas
                .iter()
                .filter(|&(_, &d)| d > 0)
                .map(|(&c, _)| c),
        );
        affected_chain_ids.extend(
            message_deltas
                .iter()
                .filter(|&(_, &d)| d > 0)
                .map(|(&c, _)| c),
        );
        let samples: Vec<StatsChainsOverlapSample> = affected_chain_ids
            .into_iter()
            .take(10)
            .map(|chain_id| StatsChainsOverlapSample {
                chain_id,
                transfer_delta: transfer_deltas.get(&chain_id).copied().unwrap_or(0),
                message_delta: message_deltas.get(&chain_id).copied().unwrap_or(0),
            })
            .collect();

        let mut chain_ids_set: BTreeSet<i64> = BTreeSet::new();
        chain_ids_set.extend(message_by_chain.keys().copied());
        chain_ids_set.extend(transfer_by_chain.keys().copied());
        let chain_ids: Vec<i64> = chain_ids_set.into_iter().collect();

        let mut bridge_chain_keys: BTreeSet<(i32, i64)> = BTreeSet::new();
        bridge_chain_keys.extend(message_by_bridge_chain.keys().copied());
        bridge_chain_keys.extend(transfer_by_bridge_chain.keys().copied());
        let bridge_chain_keys: Vec<(i32, i64)> = bridge_chain_keys.into_iter().collect();

        stats_chains::Entity::delete_many().exec(&txn).await?;
        stats_chains_by_bridge::Entity::delete_many()
            .exec(&txn)
            .await?;

        let global_models: Vec<stats_chains::ActiveModel> = chain_ids
            .iter()
            .map(|chain_id| stats_chains::ActiveModel {
                chain_id: ActiveValue::Set(*chain_id),
                unique_transfer_users_count: ActiveValue::Set(
                    *transfer_by_chain.get(chain_id).unwrap_or(&0),
                ),
                unique_message_users_count: ActiveValue::Set(
                    *message_by_chain.get(chain_id).unwrap_or(&0),
                ),
                ..Default::default()
            })
            .collect();

        if !global_models.is_empty() {
            let on_conflict = OnConflict::column(stats_chains::Column::ChainId)
                .update_columns([
                    stats_chains::Column::UniqueTransferUsersCount,
                    stats_chains::Column::UniqueMessageUsersCount,
                ])
                .value(stats_chains::Column::UpdatedAt, Expr::current_timestamp())
                .to_owned();
            crate::bulk::batched_upsert(&txn, &global_models, on_conflict).await?;
        }

        let bridge_models: Vec<stats_chains_by_bridge::ActiveModel> = bridge_chain_keys
            .iter()
            .map(
                |&(bridge_id, chain_id)| stats_chains_by_bridge::ActiveModel {
                    bridge_id: ActiveValue::Set(bridge_id),
                    chain_id: ActiveValue::Set(chain_id),
                    unique_transfer_users_count: ActiveValue::Set(
                        *transfer_by_bridge_chain
                            .get(&(bridge_id, chain_id))
                            .unwrap_or(&0),
                    ),
                    unique_message_users_count: ActiveValue::Set(
                        *message_by_bridge_chain
                            .get(&(bridge_id, chain_id))
                            .unwrap_or(&0),
                    ),
                    ..Default::default()
                },
            )
            .collect();

        if !bridge_models.is_empty() {
            let on_conflict = OnConflict::columns([
                stats_chains_by_bridge::Column::BridgeId,
                stats_chains_by_bridge::Column::ChainId,
            ])
            .update_columns([
                stats_chains_by_bridge::Column::UniqueTransferUsersCount,
                stats_chains_by_bridge::Column::UniqueMessageUsersCount,
            ])
            .value(
                stats_chains_by_bridge::Column::UpdatedAt,
                Expr::current_timestamp(),
            )
            .to_owned();
            crate::bulk::batched_upsert(&txn, &bridge_models, on_conflict).await?;
        }

        txn.commit().await?;

        Ok(StatsChainsRecomputeReport {
            global_rows: global_models.len(),
            bridge_rows: bridge_models.len(),
            transfer_overcount_users,
            message_overcount_users,
            transfer_affected_chains,
            message_affected_chains,
            samples,
        })
    }

    /// Creates or increments the directional message count from src_chain_id to dst_chain_id.
    /// Insert with messages_count=1; on conflict increment messages_count and update updated_at.
    pub async fn create_or_update_stats_messages(
        &self,
        bridge_id: i32,
        src_chain_id: i64,
        dst_chain_id: i64,
        messages_delta: i64,
    ) -> anyhow::Result<()> {
        let model = stats_messages::ActiveModel {
            bridge_id: ActiveValue::Set(bridge_id),
            src_chain_id: ActiveValue::Set(src_chain_id),
            dst_chain_id: ActiveValue::Set(dst_chain_id),
            messages_count: ActiveValue::Set(messages_delta),
            ..Default::default()
        };
        match stats_messages::Entity::insert(model)
            .on_conflict(
                OnConflict::columns([
                    stats_messages::Column::BridgeId,
                    stats_messages::Column::SrcChainId,
                    stats_messages::Column::DstChainId,
                ])
                .value(
                    stats_messages::Column::MessagesCount,
                    Expr::col((
                        stats_messages::Entity,
                        stats_messages::Column::MessagesCount,
                    ))
                    .add(messages_delta),
                )
                .value(stats_messages::Column::UpdatedAt, Expr::current_timestamp())
                .to_owned(),
            )
            .exec(self.db.as_ref())
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::error!(
                    err = ?e,
                    bridge_id,
                    src_chain_id,
                    dst_chain_id,
                    "Failed to create or update stats_messages"
                );
                Err(e.into())
            }
        }
    }

    /// Returns the stats_messages row for the given (bridge_id, src_chain_id, dst_chain_id), if any.
    pub async fn get_stats_messages_row(
        &self,
        bridge_id: i32,
        src_chain_id: i64,
        dst_chain_id: i64,
    ) -> anyhow::Result<Option<stats_messages::Model>> {
        match stats_messages::Entity::find_by_id((src_chain_id, dst_chain_id, bridge_id))
            .one(self.db.as_ref())
            .await
        {
            Ok(r) => Ok(r),
            Err(e) => {
                tracing::error!(
                    err = ?e,
                    bridge_id,
                    src_chain_id,
                    dst_chain_id,
                    "Failed to fetch stats_messages row"
                );
                Err(e.into())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_outgoing_message_paths(
        &self,
        chain_id: i64,
        from_date: Option<NaiveDate>,
        to_date: Option<NaiveDate>,
        counterparty_chain_ids: Option<&[i64]>,
        bridge_ids: Option<&[i32]>,
        include_zero_chains: bool,
        indexed_pairs: Option<&[(i32, Vec<i64>)]>,
        indexed_chain_ids: Option<&[i64]>,
    ) -> anyhow::Result<Vec<MessagePathStatsRow>> {
        self.get_message_paths(
            chain_id,
            from_date,
            to_date,
            MessagePathDirection::Outgoing,
            counterparty_chain_ids,
            bridge_ids,
            include_zero_chains,
            indexed_pairs,
            indexed_chain_ids,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_incoming_message_paths(
        &self,
        chain_id: i64,
        from_date: Option<NaiveDate>,
        to_date: Option<NaiveDate>,
        counterparty_chain_ids: Option<&[i64]>,
        bridge_ids: Option<&[i32]>,
        include_zero_chains: bool,
        indexed_pairs: Option<&[(i32, Vec<i64>)]>,
        indexed_chain_ids: Option<&[i64]>,
    ) -> anyhow::Result<Vec<MessagePathStatsRow>> {
        self.get_message_paths(
            chain_id,
            from_date,
            to_date,
            MessagePathDirection::Incoming,
            counterparty_chain_ids,
            bridge_ids,
            include_zero_chains,
            indexed_pairs,
            indexed_chain_ids,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn get_message_paths(
        &self,
        chain_id: i64,
        from_date: Option<NaiveDate>,
        to_date: Option<NaiveDate>,
        direction: MessagePathDirection,
        counterparty_chain_ids: Option<&[i64]>,
        bridge_ids: Option<&[i32]>,
        include_zero_chains: bool,
        indexed_pairs: Option<&[(i32, Vec<i64>)]>,
        indexed_chain_ids: Option<&[i64]>,
    ) -> anyhow::Result<Vec<MessagePathStatsRow>> {
        if let (Some(from_date), Some(to_date)) = (from_date, to_date)
            && from_date >= to_date
        {
            return Ok(Vec::new());
        }

        let (sql, values) = match (from_date, to_date) {
            (None, None) => build_all_time_message_paths_query(
                chain_id,
                direction,
                counterparty_chain_ids,
                bridge_ids,
                include_zero_chains,
                indexed_pairs,
                indexed_chain_ids,
            ),
            _ => build_bounded_message_paths_query(
                chain_id,
                from_date,
                to_date,
                direction,
                counterparty_chain_ids,
                bridge_ids,
                include_zero_chains,
                indexed_pairs,
                indexed_chain_ids,
            ),
        };
        let stmt = Statement::from_sql_and_values(DatabaseBackend::Postgres, sql, values);

        let raw = self.db.query_all(stmt).await?;
        let mut rows = Vec::with_capacity(raw.len());
        for row in raw {
            rows.push(MessagePathStatsRow::from_query_result(&row, "")?);
        }

        Ok(rows)
    }

    /// Assigns the two stats asset endpoints to a transfer. Either or both may
    /// stay `None` (identity unknown/ambiguous). Projection-owned columns —
    /// see `crosschain_transfers_on_conflict`, which never touches them.
    pub async fn assign_transfer_stats_asset(
        &self,
        transfer_id: i64,
        src_stats_asset_id: Option<i64>,
        dst_stats_asset_id: Option<i64>,
    ) -> anyhow::Result<()> {
        let transfer = match crosschain_transfers::Entity::find_by_id(transfer_id)
            .one(self.db.as_ref())
            .await?
        {
            Some(t) => t,
            None => {
                tracing::error!(transfer_id, "Transfer not found for stats asset assign");
                return Err(anyhow::anyhow!("Transfer {} not found", transfer_id));
            }
        };
        let mut am: crosschain_transfers::ActiveModel = transfer.into();
        am.src_stats_asset_id = ActiveValue::Set(src_stats_asset_id);
        am.dst_stats_asset_id = ActiveValue::Set(dst_stats_asset_id);
        am.update(self.db.as_ref()).await.map_err(|e| {
            tracing::error!(err = ?e, transfer_id, "Failed to assign transfer stats asset");
            e
        })?;
        Ok(())
    }

    /// Increments `stats_processed` by 1 for the given message and sets `updated_at`. Fails if the row does not exist.
    pub async fn increment_message_stats_processed(
        &self,
        message_id: i64,
        bridge_id: i32,
    ) -> anyhow::Result<()> {
        let res = crosschain_messages::Entity::update_many()
            .col_expr(
                crosschain_messages::Column::StatsProcessed,
                Expr::col(crosschain_messages::Column::StatsProcessed).add(1),
            )
            .col_expr(
                crosschain_messages::Column::UpdatedAt,
                Expr::current_timestamp().into(),
            )
            .filter(crosschain_messages::Column::Id.eq(message_id))
            .filter(crosschain_messages::Column::BridgeId.eq(bridge_id))
            .exec(self.db.as_ref())
            .await
            .map_err(|e| {
                tracing::error!(
                    err = ?e,
                    message_id,
                    bridge_id,
                    "Failed to increment message stats_processed"
                );
                e
            })?;
        if res.rows_affected == 0 {
            tracing::error!(
                message_id,
                bridge_id,
                "Message not found for stats_processed increment"
            );
            return Err(anyhow::anyhow!(
                "Message ({}, {}) not found",
                message_id,
                bridge_id
            ));
        }
        Ok(())
    }

    /// Increments `stats_processed` by 1 for the given transfer and sets `updated_at`. Fails if the row does not exist.
    pub async fn increment_transfer_stats_processed(&self, transfer_id: i64) -> anyhow::Result<()> {
        let res = crosschain_transfers::Entity::update_many()
            .col_expr(
                crosschain_transfers::Column::StatsProcessed,
                Expr::col(crosschain_transfers::Column::StatsProcessed).add(1),
            )
            .col_expr(
                crosschain_transfers::Column::UpdatedAt,
                Expr::current_timestamp().into(),
            )
            .filter(crosschain_transfers::Column::Id.eq(transfer_id))
            .exec(self.db.as_ref())
            .await
            .map_err(|e| {
                tracing::error!(
                    err = ?e,
                    transfer_id,
                    "Failed to increment transfer stats_processed"
                );
                e
            })?;
        if res.rows_affected == 0 {
            tracing::error!(
                transfer_id,
                "Transfer not found for stats_processed increment"
            );
            return Err(anyhow::anyhow!("Transfer {} not found", transfer_id));
        }
        Ok(())
    }

    /// One backfill pass: process up to `message_limit` messages with `id >
    /// message_min_id` and up to `transfer_limit` transfers with `id >
    /// transfer_min_id`, both with `stats_processed = 0`. Uses the same
    /// projection as inline processing; each batch is one transaction. Pass
    /// `0` for a phase's limit to skip its query entirely — used to drain
    /// messages and transfers as two independent phases (see
    /// [`Self::backfill_stats_until_idle_with_token_enrichment`]).
    ///
    /// Deferred rows (permanently eligible-but-not-yet-final) are never
    /// re-scanned within the same phase because the caller advances `min_id`
    /// to [`BackfillStatsReport::messages_highest_candidate_id`] /
    /// [`BackfillStatsReport::transfers_highest_candidate_id`] — the highest
    /// candidate *scanned*, not the highest *projected* — every round.
    pub async fn backfill_stats_projection_round(
        &self,
        indexed: &IndexedChains,
        message_min_id: i64,
        message_limit: u64,
        transfer_min_id: i64,
        transfer_limit: u64,
    ) -> anyhow::Result<BackfillStatsReport> {
        let mut report = BackfillStatsReport::default();

        if message_limit > 0 {
            let msg_rows = crosschain_messages::Entity::find()
                .join(
                    JoinType::InnerJoin,
                    crosschain_messages::Relation::Bridges.def(),
                )
                .filter(crosschain_messages::Column::StatsProcessed.eq(0i16))
                .filter(crosschain_messages::Column::Id.gt(message_min_id))
                // Same eligibility as live projection: the single shared
                // condition builder governs both paths so they cannot diverge.
                .filter(message_countable_condition(indexed))
                .filter(crosschain_messages::Column::DstChainId.is_not_null())
                .order_by_asc(crosschain_messages::Column::Id)
                .limit(message_limit)
                .all(self.db.as_ref())
                .await
                .map_err(|e| {
                    tracing::error!(err = ?e, "backfill_stats: list messages");
                    e
                })?;

            report.messages_scanned = msg_rows.len();
            report.messages_highest_candidate_id = msg_rows.iter().map(|m| m.id).max();

            if !msg_rows.is_empty() {
                let pks: Vec<(i64, i32)> = msg_rows.iter().map(|m| (m.id, m.bridge_id)).collect();
                let indexed_for_tx = indexed.clone();
                let processed = self
                    .db
                    .as_ref()
                    .transaction(|tx| {
                        let pks = pks.clone();
                        let indexed_for_tx = indexed_for_tx.clone();
                        Box::pin(async move {
                            crate::stats::projection::project_messages_batch(
                                tx,
                                &pks,
                                &indexed_for_tx,
                            )
                            .await
                        })
                    })
                    .await
                    .map_err(|e| {
                        tracing::error!(err = ?e, "backfill_stats: message transaction");
                        anyhow::anyhow!("{}", e)
                    })?;
                report.messages_processed = processed;
            }
        }

        if transfer_limit > 0 {
            let xfer_rows = crosschain_transfers::Entity::find()
                .join(
                    JoinType::InnerJoin,
                    crosschain_transfers::Relation::CrosschainMessages.def(),
                )
                .join(
                    JoinType::InnerJoin,
                    crosschain_messages::Relation::Bridges.def(),
                )
                // Same eligibility as live transfer projection (parent message
                // joined to its bridge). `stats_processed > 0` on the parent
                // keeps message projection strictly before transfer
                // projection, and the transfer marker must still be zero.
                .filter(message_countable_condition(indexed))
                .filter(transfer_identity_ready_condition(indexed))
                .filter(crosschain_messages::Column::StatsProcessed.gt(0i16))
                .filter(crosschain_transfers::Column::StatsProcessed.eq(0i16))
                .filter(crosschain_transfers::Column::Id.gt(transfer_min_id))
                .order_by_asc(crosschain_transfers::Column::Id)
                .limit(transfer_limit)
                .all(self.db.as_ref())
                .await
                .map_err(|e| {
                    tracing::error!(err = ?e, "backfill_stats: list transfers");
                    e
                })?;

            report.transfers_scanned = xfer_rows.len();
            report.transfers_highest_candidate_id = xfer_rows.iter().map(|t| t.id).max();

            if !xfer_rows.is_empty() {
                let ids: Vec<i64> = xfer_rows.iter().map(|t| t.id).collect();
                let indexed_for_tx = indexed.clone();
                let processed = self
                    .db
                    .as_ref()
                    .transaction(|tx| {
                        let ids = ids.clone();
                        let indexed_for_tx = indexed_for_tx.clone();
                        Box::pin(async move {
                            crate::stats::projection::project_transfers_batch(
                                tx,
                                &ids,
                                &indexed_for_tx,
                            )
                            .await
                        })
                    })
                    .await
                    .map_err(|e| {
                        tracing::error!(err = ?e, "backfill_stats: transfer transaction");
                        anyhow::anyhow!("{}", e)
                    })?;
                report.transfers_processed = processed;
                report.token_keys_for_enrichment =
                    crate::stats::projection::token_keys_for_stats_enrichment_from_transfer_models(
                        &xfer_rows,
                    );
            }
        }

        Ok(report)
    }

    /// Runs [`Self::backfill_stats_projection_round`] until no eligible rows remain.
    /// Uses a fixed batch size per round (see [`STATS_BACKFILL_BATCH`]).
    pub async fn backfill_stats_until_idle(&self, indexed: &IndexedChains) -> anyhow::Result<()> {
        self.backfill_stats_until_idle_with_token_enrichment(indexed, None)
            .await
    }

    /// Like [`Self::backfill_stats_until_idle`], but after each successful transfer-projection
    /// batch (outside the DB transaction), kicks off non-blocking token fetches for missing
    /// metadata — same path as inline buffer flush.
    ///
    /// Runs as **two sequential phases with independent monotonic id cursors**:
    /// messages are drained to idle first, then transfers. This is mandatory,
    /// not cosmetic — the transfer candidate query requires the parent
    /// message to already be counted (`crosschain_messages.stats_processed >
    /// 0`), so interleaving the two cursors could permanently skip a low-id
    /// transfer whose parent message has a high id. Message projection has no
    /// dependency on transfer projection, so draining messages first is safe.
    ///
    /// Each phase's cursor advances to the highest *candidate* id scanned that
    /// round (not the highest *projected* one), so permanently deferred rows
    /// (missing evidence whose counterpart chain is indexed) are scanned once
    /// and never rescanned, which is what makes this loop provably terminate.
    pub async fn backfill_stats_until_idle_with_token_enrichment(
        &self,
        indexed: &IndexedChains,
        token_info: Option<Arc<TokenInfoService>>,
    ) -> anyhow::Result<()> {
        let mut total_messages = 0usize;
        let mut message_min_id = i64::MIN;
        loop {
            let r = self
                .backfill_stats_projection_round(
                    indexed,
                    message_min_id,
                    STATS_BACKFILL_BATCH,
                    i64::MIN,
                    0,
                )
                .await?;
            // Deliberately `scanned == 0`, not `processed == 0`. The candidate query and
            // `project_messages_batch` both call `message_countable_condition`, so
            // `processed == 0 ⟺ scanned == 0` by construction; if that ever
            // drifts, breaking on `processed == 0` while `scanned > 0` would stop
            // the backfill early and silently strand a backlog unprojected, which
            // is worse than the alternative. Breaking on `scanned == 0` just walks
            // the id space via `min_id` below and terminates regardless. Without
            // this cursor,
            // candidates that are never projected would be rescanned forever,
            // so the cursor also prevents an infinite loop.
            if r.messages_scanned == 0 {
                break;
            }
            total_messages += r.messages_processed;
            message_min_id = r.messages_highest_candidate_id.unwrap_or(message_min_id);
            tracing::info!(
                messages_this_round = r.messages_processed,
                messages_scanned_this_round = r.messages_scanned,
                total_messages_so_far = total_messages,
                "stats backfill message phase progress"
            );
        }

        let mut total_transfers = 0usize;
        let mut transfer_min_id = i64::MIN;
        loop {
            let r = self
                .backfill_stats_projection_round(
                    indexed,
                    i64::MIN,
                    0,
                    transfer_min_id,
                    STATS_BACKFILL_BATCH,
                )
                .await?;
            // Same `scanned`-vs-`processed` rationale as the message loop above.
            if r.transfers_scanned == 0 {
                break;
            }
            total_transfers += r.transfers_processed;
            transfer_min_id = r.transfers_highest_candidate_id.unwrap_or(transfer_min_id);
            tracing::info!(
                transfers_this_round = r.transfers_processed,
                transfers_scanned_this_round = r.transfers_scanned,
                total_transfers_so_far = total_transfers,
                "stats backfill transfer phase progress"
            );
            if let (Some(svc), keys) = (token_info.as_ref(), &r.token_keys_for_enrichment)
                && !keys.is_empty()
            {
                svc.clone()
                    .kickoff_token_fetch_for_stats_enrichment(keys.clone());
            }
        }

        tracing::info!(
            total_messages = total_messages,
            total_transfers = total_transfers,
            "stats backfill on start finished"
        );
        Ok(())
    }

    // CONFIGURATION TABLE: bridge_contracts
    pub async fn upsert_bridge_contracts(
        &self,
        bridge_contracts: Vec<bridge_contracts::ActiveModel>,
    ) -> anyhow::Result<()> {
        if bridge_contracts.is_empty() {
            return Ok(());
        }

        match bridge_contracts::Entity::insert_many(bridge_contracts)
            .on_conflict(
                OnConflict::columns([
                    bridge_contracts::Column::BridgeId,
                    bridge_contracts::Column::ChainId,
                    bridge_contracts::Column::Address,
                    bridge_contracts::Column::Version,
                ])
                .update_columns([
                    bridge_contracts::Column::Abi,
                    bridge_contracts::Column::StartedAtBlock,
                ])
                .value(
                    bridge_contracts::Column::UpdatedAt,
                    Expr::current_timestamp(),
                )
                .to_owned(),
            )
            .exec(self.db.as_ref())
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::error!(err =? e, "Failed to upsert bridge contracts");
                Err(e.into())
            }
        }
    }

    pub async fn get_bridge_contracts(
        &self,
        bridge_id: i32,
    ) -> anyhow::Result<Vec<bridge_contracts::Model>> {
        match bridge_contracts::Entity::find()
            .filter(bridge_contracts::Column::BridgeId.eq(bridge_id))
            .all(self.db.as_ref())
            .await
        {
            Ok(result) => Ok(result),
            Err(e) => {
                tracing::error!(err =? e, "Failed to fetch bridge contracts");
                Err(e.into())
            }
        }
    }

    pub async fn get_bridge_contract(
        &self,
        bridge_id: i32,
        chain_id: i64,
    ) -> anyhow::Result<bridge_contracts::Model> {
        match bridge_contracts::Entity::find()
            .filter(bridge_contracts::Column::BridgeId.eq(bridge_id))
            .filter(bridge_contracts::Column::ChainId.eq(chain_id))
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(result)) => Ok(result),
            Ok(None) => {
                let err_msg = format!(
                    "No bridge contract found for bridge_id={} and chain_id={}",
                    bridge_id, chain_id
                );
                tracing::error!("{}", err_msg);
                Err(anyhow::anyhow!(err_msg))
            }
            Err(e) => {
                tracing::error!(err =? e, "Failed to fetch bridge contract");
                Err(e.into())
            }
        }
    }

    // VIEW TABLE: crosschain_messages
    // Returns paginated list of crosschain messages with transfers for each message
    pub async fn get_crosschain_messages(
        &self,
        subject: ListSubject,
        filter: ChainBridgeFilter,
        page_size: usize,
        last_page: bool,
        input_pagination: Option<MessagesPaginationLogic>,
    ) -> anyhow::Result<(
        Vec<(crosschain_messages::Model, Vec<crosschain_transfers::Model>)>,
        OutputPagination<MessagesPaginationLogic>,
    )> {
        let limit = page_size.max(1) as u64;

        let (items, pagination) = self
            .db
            .transaction(|tx| {
                //let input_pagination = input_pagination; // move into async block
                Box::pin(async move {
                    // Determine requested direction: default is Next
                    let query_direction = if last_page {
                        // Request rows from the end of the table to get the last page
                        // input pagination is ignored in this case
                        PaginationDirection::Prev
                    } else {
                        // Default direction is Next
                        input_pagination
                            .map(|m| m.direction)
                            .unwrap_or(PaginationDirection::Next)
                    };

                    // Base query
                    let mut query = crosschain_messages::Entity::find();

                    // Apply keyset pagination if marker is provided (and not requested the last page)
                    if !last_page && let Some(marker) = input_pagination {
                        query = query.filter(keyset_row_condition(
                            query_direction,
                            false,
                            [
                                crosschain_messages::Column::InitTimestamp.into_simple_expr(),
                                crosschain_messages::Column::Id.into_simple_expr(),
                                crosschain_messages::Column::BridgeId.into_simple_expr(),
                            ],
                            [
                                marker.timestamp.into(),
                                (marker.message_id as i64).into(),
                                (marker.bridge_id as i32).into(),
                            ],
                        ));
                    }

                    // `Address` is served by one ordered arm per column (`messages_address_union`).
                    let subject_condition = match &subject {
                        ListSubject::All | ListSubject::Address(_) => Condition::all(),
                        ListSubject::Transaction(hash) => tx_hash_condition(hash),
                        ListSubject::Hash(hash) => tx_hash_condition(hash)
                            .add(crosschain_messages::Column::NativeId.eq(hash.clone())),
                    };
                    query = query.filter(subject_condition); // an empty `Condition::all()` renders nothing

                    if !filter.is_empty() {
                        query = query.filter(filter.messages_condition());
                    }

                    // Apply ordering depending on requested direction
                    match query_direction {
                        PaginationDirection::Next => {
                            // Newest first
                            query = query
                                .order_by_desc(crosschain_messages::Column::InitTimestamp)
                                .order_by_desc(crosschain_messages::Column::Id)
                                .order_by_desc(crosschain_messages::Column::BridgeId);
                        }
                        PaginationDirection::Prev => {
                            // We fetch newer messages in ascending order and will reverse later
                            query = query
                                .order_by_asc(crosschain_messages::Column::InitTimestamp)
                                .order_by_asc(crosschain_messages::Column::Id)
                                .order_by_asc(crosschain_messages::Column::BridgeId);
                        }
                    }

                    // Fetch one extra row to detect "has more"
                    let mut messages: Vec<crosschain_messages::Model> = match &subject {
                        ListSubject::Address(address) => {
                            let union =
                                messages_address_union(&query, address, query_direction, limit);
                            crosschain_messages::Model::find_by_statement(
                                tx.get_database_backend().build(&union),
                            )
                            .all(tx)
                            .await?
                        }
                        _ => query.limit(limit + 1).all(tx).await?,
                    };

                    let has_more = messages.len() as u64 > limit;

                    if has_more {
                        messages.truncate(limit as usize);
                    }

                    // For Prev we fetched in ascending order, but external API expects
                    // consistent "newest first" order, so reverse here.
                    if matches!(query_direction, PaginationDirection::Prev) {
                        messages.reverse();
                    }

                    // Load transfers for each message
                    let mut result: Vec<(
                        crosschain_messages::Model,
                        Vec<crosschain_transfers::Model>,
                    )> = Vec::with_capacity(messages.len());

                    for msg in &messages {
                        let transfers = crosschain_transfers::Entity::find()
                            .filter(crosschain_transfers::Column::MessageId.eq(msg.id))
                            .filter(crosschain_transfers::Column::BridgeId.eq(msg.bridge_id))
                            .all(tx)
                            .await?;

                        result.push((msg.clone(), transfers));
                    }

                    let mut pagination = build_pagination_from_messages(
                        &messages,
                        query_direction,
                        has_more,
                        last_page,
                    );

                    if matches!(subject, ListSubject::Transaction(_)) && input_pagination.is_none()
                    {
                        // Remove prev marker for a static list of messages
                        // (we assume there are no more new messages appearing after the initial request)
                        pagination = OutputPagination {
                            prev_marker: None,
                            next_marker: pagination.next_marker,
                        };
                    }

                    Ok::<_, DbErr>((result, pagination))
                })
            })
            .await?;

        Ok((items, pagination))
    }

    /// Looks up a single logical message by its public ID, optionally qualified
    /// by `bridge_id`.
    ///
    /// The same public ID can exist under multiple bridges. When `bridge_id` is
    /// `None` the query is bounded to two candidate rows so a second match can be
    /// reported as [`CrosschainMessageLookup::Ambiguous`] without loading an
    /// unbounded result set or picking an arbitrary winner. When `bridge_id` is
    /// `Some`, the bridge predicate is applied to whichever public-ID predicate
    /// is used, so a native/long ID is qualified as safely as a numeric ID.
    ///
    /// `scope_filter` (cluster routes) restricts the candidate rows *before* the
    /// two-candidate ambiguity probe, so rows outside the scope neither match nor
    /// make an unqualified lookup ambiguous. Transfers of the selected row are
    /// loaded unfiltered. `None` (legacy route) keeps the unrestricted lookup.
    pub async fn get_crosschain_message(
        &self,
        message_id: Vec<u8>,
        bridge_id: Option<i32>,
        scope_filter: Option<&ChainBridgeFilter>,
    ) -> anyhow::Result<CrosschainMessageLookup> {
        // Owned before the transaction: its `for<'c>` closure cannot capture a
        // borrowed filter. An empty filter adds nothing, as in
        // `get_crosschain_messages`.
        let scope_condition = scope_filter
            .filter(|filter| !filter.is_empty())
            .map(ChainBridgeFilter::messages_condition);
        self.db
            .transaction(|tx| {
                Box::pin(async move {
                    // the filter depends on the length of the message_id
                    let f = if message_id.len() > 8 {
                        // long IDs are always stored into the native_id column
                        Expr::col(crosschain_messages::Column::NativeId).eq(message_id)
                    } else {
                        // IDs which fit in 8 bytes are stored in the PK
                        // left-pad with zeros to 8 bytes and interpret as big-endian integer
                        let mut buf = [0u8; 8];
                        buf[(8 - message_id.len())..].copy_from_slice(message_id.as_slice());
                        Expr::col(crosschain_messages::Column::Id).eq(i64::from_be_bytes(buf))
                    };

                    let mut query = crosschain_messages::Entity::find().filter(f);
                    if let Some(condition) = scope_condition {
                        query = query.filter(condition);
                    }
                    if let Some(bridge_id) = bridge_id {
                        query = query.filter(crosschain_messages::Column::BridgeId.eq(bridge_id));
                    }

                    // Select the single message row. Without a bridge qualifier the
                    // public ID may match more than one bridge; fetch at most two
                    // candidates to detect ambiguity without an unbounded scan or an
                    // arbitrary `.one()` winner.
                    let message = if bridge_id.is_some() {
                        query.one(tx).await?
                    } else {
                        let mut candidates = query.limit(2).all(tx).await?;
                        if candidates.len() > 1 {
                            return Ok(CrosschainMessageLookup::Ambiguous);
                        }
                        candidates.pop()
                    };

                    let Some(msg) = message else {
                        return Ok(CrosschainMessageLookup::NotFound);
                    };

                    // Load transfers by the selected row's composite key so a
                    // qualified response never mixes another bridge's transfers.
                    let transfers = crosschain_transfers::Entity::find()
                        .filter(crosschain_transfers::Column::MessageId.eq(msg.id))
                        .filter(crosschain_transfers::Column::BridgeId.eq(msg.bridge_id))
                        .all(tx)
                        .await?;

                    Ok(CrosschainMessageLookup::Found(msg, transfers))
                })
            })
            .await
            .map_err(|e: sea_orm::TransactionError<DbErr>| e.into())
    }

    // VIEW TABLE: crosschain_transfers
    pub async fn get_crosschain_transfers(
        &self,
        subject: ListSubject,
        filter: ChainBridgeFilter,
        page_size: usize,
        last_page: bool,
        input_pagination: Option<TransfersPaginationLogic>,
    ) -> anyhow::Result<(
        Vec<JoinedTransfer>,
        OutputPagination<TransfersPaginationLogic>,
    )> {
        let limit = page_size.max(1) as u64;

        let (items, pagination) = self
            .db
            .transaction(|tx| {
                let pagination_marker = input_pagination;
                let subject = subject.clone();

                Box::pin(async move {
                    let query_direction = if last_page {
                        PaginationDirection::Prev
                    } else {
                        pagination_marker
                            .map(|p| p.direction)
                            .unwrap_or(PaginationDirection::Next)
                    };

                    let mut query = crosschain_transfers::Entity::find()
                        .join(
                            JoinType::InnerJoin,
                            crosschain_transfers::Relation::CrosschainMessages.def(),
                        )
                        .select_only()
                        .column(crosschain_transfers::Column::Id)
                        .column(crosschain_transfers::Column::MessageId)
                        .column(crosschain_transfers::Column::BridgeId)
                        .column(crosschain_transfers::Column::Index)
                        .column(crosschain_transfers::Column::TokenSrcChainId)
                        .column(crosschain_transfers::Column::TokenDstChainId)
                        .column(crosschain_transfers::Column::SrcAmount)
                        .column(crosschain_transfers::Column::DstAmount)
                        .column(crosschain_transfers::Column::TokenSrcAddress)
                        .column(crosschain_transfers::Column::TokenDstAddress)
                        .column(crosschain_transfers::Column::SenderAddress)
                        .column(crosschain_transfers::Column::RecipientAddress)
                        .column(crosschain_transfers::Column::TokenIds)
                        .column(crosschain_messages::Column::Status)
                        .column(crosschain_messages::Column::InitTimestamp)
                        .column(crosschain_messages::Column::LastUpdateTimestamp)
                        .column(crosschain_messages::Column::NativeId)
                        .column(crosschain_messages::Column::SrcTxHash)
                        .column(crosschain_messages::Column::DstTxHash);

                    if !last_page && let Some(marker) = pagination_marker {
                        let (ts, message_id, bridge_id) = (
                            marker.timestamp,
                            marker.message_id as i64,
                            marker.bridge_id as i32,
                        );
                        query = query
                            .filter(keyset_row_condition(
                                query_direction,
                                false,
                                [
                                    crosschain_messages::Column::InitTimestamp.into_simple_expr(),
                                    crosschain_transfers::Column::MessageId.into_simple_expr(),
                                    crosschain_transfers::Column::BridgeId.into_simple_expr(),
                                    crosschain_transfers::Column::Index.into_simple_expr(),
                                ],
                                [
                                    ts.into(),
                                    message_id.into(),
                                    bridge_id.into(),
                                    (marker.index as i64).into(),
                                ],
                            ))
                            // Implied by the join (t.message_id = m.id, t.bridge_id = m.bridge_id).
                            // Inclusive: the marker's message may still have transfers on the
                            // next page. Lets the messages pagination index start at the cursor.
                            .filter(keyset_row_condition(
                                query_direction,
                                true,
                                [
                                    crosschain_messages::Column::InitTimestamp.into_simple_expr(),
                                    crosschain_messages::Column::Id.into_simple_expr(),
                                    crosschain_messages::Column::BridgeId.into_simple_expr(),
                                ],
                                [ts.into(), message_id.into(), bridge_id.into()],
                            ));
                    }

                    let subject_condition = match &subject {
                        ListSubject::All => Condition::all(),
                        ListSubject::Transaction(hash) => tx_hash_condition(hash),
                        ListSubject::Hash(hash) => tx_hash_condition(hash)
                            .add(crosschain_messages::Column::NativeId.eq(hash.clone())),
                        ListSubject::Address(address) => Condition::any()
                            .add(crosschain_transfers::Column::SenderAddress.eq(address.clone()))
                            .add(
                                crosschain_transfers::Column::RecipientAddress.eq(address.clone()),
                            ),
                    };
                    query = query.filter(subject_condition);

                    if !filter.is_empty() {
                        query = query.filter(filter.transfers_condition());
                    }

                    match query_direction {
                        PaginationDirection::Next => {
                            query = query
                                .order_by_desc(crosschain_messages::Column::InitTimestamp)
                                .order_by_desc(crosschain_transfers::Column::MessageId)
                                .order_by_desc(Expr::col((
                                    crosschain_transfers::Entity,
                                    crosschain_transfers::Column::BridgeId,
                                )))
                                .order_by_desc(Expr::col((
                                    crosschain_transfers::Entity,
                                    crosschain_transfers::Column::Index,
                                )));
                        }
                        PaginationDirection::Prev => {
                            query = query
                                .order_by_asc(crosschain_messages::Column::InitTimestamp)
                                .order_by_asc(crosschain_transfers::Column::MessageId)
                                .order_by_asc(Expr::col((
                                    crosschain_transfers::Entity,
                                    crosschain_transfers::Column::BridgeId,
                                )))
                                .order_by_asc(Expr::col((
                                    crosschain_transfers::Entity,
                                    crosschain_transfers::Column::Index,
                                )));
                        }
                    }

                    let mut transfers: Vec<JoinedTransfer> = query
                        .limit(limit + 1)
                        .into_model::<JoinedTransfer>()
                        .all(tx)
                        .await?;

                    let has_more = transfers.len() as u64 > limit;
                    if has_more {
                        transfers.truncate(limit as usize);
                    }

                    if matches!(query_direction, PaginationDirection::Prev) {
                        transfers.reverse();
                    }

                    let mut pagination = build_pagination_from_transfers(
                        &transfers,
                        query_direction,
                        has_more,
                        last_page,
                    );

                    if matches!(subject, ListSubject::Transaction(_)) && pagination_marker.is_none()
                    {
                        pagination.prev_marker = None;
                    }

                    Ok::<_, DbErr>((transfers, pagination))
                })
            })
            .await?;

        Ok((items, pagination))
    }

    // INDEXER TABLE: indexer_checkpoints
    /// Get checkpoint for a specific bridge and chain
    pub async fn get_checkpoint(
        &self,
        bridge_id: u64,
        chain_id: u64,
    ) -> anyhow::Result<Option<indexer_checkpoints::Model>> {
        indexer_checkpoints::Entity::find()
            .filter(indexer_checkpoints::Column::BridgeId.eq(bridge_id as i64))
            .filter(indexer_checkpoints::Column::ChainId.eq(chain_id as i64))
            .one(self.db.as_ref())
            .await
            .inspect_err(|e| tracing::error!(err =? e, "failed to query checkpoint from database"))
            .map_err(|e| e.into())
    }

    /// Lists checkpoint rows, optionally narrowed to one bridge and/or chain.
    /// Deterministic order so a dashboard diff is stable.
    pub async fn list_indexer_checkpoints(
        &self,
        bridge_id: Option<i32>,
        chain_id: Option<i64>,
    ) -> anyhow::Result<Vec<indexer_checkpoints::Model>> {
        let mut query = indexer_checkpoints::Entity::find()
            .order_by_asc(indexer_checkpoints::Column::BridgeId)
            .order_by_asc(indexer_checkpoints::Column::ChainId);

        if let Some(bridge_id) = bridge_id {
            query = query.filter(indexer_checkpoints::Column::BridgeId.eq(bridge_id));
        }
        if let Some(chain_id) = chain_id {
            query = query.filter(indexer_checkpoints::Column::ChainId.eq(chain_id));
        }

        query
            .all(self.db.as_ref())
            .await
            .inspect_err(|e| tracing::error!(err =? e, "failed to list indexer checkpoints"))
            .map_err(|e| e.into())
    }

    /// Mark catchup as finalized for a (bridge_id, chain_id) pair by lowering
    /// `catchup_max_cursor` down to `genesis_block`. Uses `LEAST(...)` so the
    /// cursor is never moved upward (catchup cursor only decreases as scanning
    /// progresses backward).
    ///
    /// Without this signal, catchup completion is invisible to the cursor
    /// machinery when there are no buffer items between the last observed
    /// message and the genesis block — restart would re-walk that empty range.
    ///
    /// When `realtime_cursor_on_insert` is provided, this uses upsert semantics
    /// and creates a missing checkpoint row with the supplied realtime cursor.
    /// Callers should only provide it after proving the catchup range before
    /// that realtime cursor contained no logs; otherwise creating a new row
    /// could hide unprocessed events after restart.
    pub async fn mark_catchup_complete(
        &self,
        bridge_id: u64,
        chain_id: u64,
        genesis_block: u64,
        realtime_cursor_on_insert: Option<u64>,
    ) -> anyhow::Result<()> {
        let genesis_block_i64 = genesis_block as i64;

        let query_result = if let Some(realtime_cursor) = realtime_cursor_on_insert {
            indexer_checkpoints::Entity::insert(indexer_checkpoints::ActiveModel {
                bridge_id: ActiveValue::Set(bridge_id as i32),
                chain_id: ActiveValue::Set(chain_id as i64),
                catchup_min_cursor: ActiveValue::Set(0),
                catchup_max_cursor: ActiveValue::Set(genesis_block_i64),
                finality_cursor: ActiveValue::Set(0),
                realtime_cursor: ActiveValue::Set(realtime_cursor as i64),
                created_at: ActiveValue::NotSet,
                updated_at: ActiveValue::NotSet,
            })
            .on_conflict(
                OnConflict::columns([
                    indexer_checkpoints::Column::BridgeId,
                    indexer_checkpoints::Column::ChainId,
                ])
                .value(
                    indexer_checkpoints::Column::CatchupMaxCursor,
                    Expr::cust(
                        "LEAST(indexer_checkpoints.catchup_max_cursor, EXCLUDED.catchup_max_cursor)",
                    ),
                )
                // Monotonicity insurance, not the healing mechanism: this
                // writer always supplies `0` on insert, and
                // `GREATEST(existing, 0) = existing` can never lower
                // anything, so this rule alone heals nothing. The startup
                // seed (`seed_catchup_floor`) is what heals a stored `0`.
                // The value of this rule is that a future writer supplying a
                // real floor inherits the correct conflict behaviour instead
                // of a plain assignment.
                .value(
                    indexer_checkpoints::Column::CatchupMinCursor,
                    Expr::cust(
                        "GREATEST(indexer_checkpoints.catchup_min_cursor, EXCLUDED.catchup_min_cursor)",
                    ),
                )
                .value(
                    indexer_checkpoints::Column::RealtimeCursor,
                    Expr::cust(
                        "GREATEST(indexer_checkpoints.realtime_cursor, EXCLUDED.realtime_cursor)",
                    ),
                )
                .value(
                    indexer_checkpoints::Column::UpdatedAt,
                    Expr::current_timestamp(),
                )
                .to_owned(),
            )
            .exec(self.db.as_ref())
            .await
            .map(|_| ())
        } else {
            indexer_checkpoints::Entity::update_many()
                .col_expr(
                    indexer_checkpoints::Column::CatchupMaxCursor,
                    Expr::cust(format!(
                        "LEAST(indexer_checkpoints.catchup_max_cursor, {genesis_block_i64})"
                    )),
                )
                .col_expr(
                    indexer_checkpoints::Column::UpdatedAt,
                    Expr::current_timestamp().into(),
                )
                .filter(indexer_checkpoints::Column::BridgeId.eq(bridge_id as i32))
                .filter(indexer_checkpoints::Column::ChainId.eq(chain_id as i64))
                .exec(self.db.as_ref())
                .await
                .map(|_| ())
        };

        query_result.inspect_err(|e| {
            tracing::error!(
                err = ?e,
                bridge_id,
                chain_id,
                genesis_block,
                realtime_cursor_on_insert,
                "failed to mark catchup complete in database"
            )
        })?;

        Ok(())
    }

    /// Creates the checkpoint row for a pair at startup and raises
    /// `catchup_min_cursor` to the configured scan floor. Called by the
    /// stream builders, which are the only place that knows
    /// `started_at_block` (buffer maintenance never sees bridge config).
    ///
    /// On CONFLICT this writes ONLY `catchup_min_cursor` and `updated_at`.
    /// Restricting the conflict clause to the floor is deliberate, not
    /// laziness: the two scan cursors the caller supplies came *out of* that
    /// same row moments earlier, so re-supplying them on conflict is at best
    /// a no-op and at worst lets a startup race disturb a frontier.
    /// Restricting the clause makes a restart provably unable to move
    /// `catchup_max_cursor` or `realtime_cursor`.
    pub async fn seed_catchup_floor(
        &self,
        bridge_id: i32,
        chain_id: i64,
        start_block: u64,
        catchup_max_cursor: u64,
        realtime_cursor: u64,
    ) -> anyhow::Result<()> {
        let start_block_i64 =
            i64::try_from(start_block).context("start_block does not fit into i64")?;
        let catchup_max_cursor_i64 = i64::try_from(catchup_max_cursor)
            .context("catchup_max_cursor does not fit into i64")?;
        let realtime_cursor_i64 =
            i64::try_from(realtime_cursor).context("realtime_cursor does not fit into i64")?;

        indexer_checkpoints::Entity::insert(indexer_checkpoints::ActiveModel {
            bridge_id: ActiveValue::Set(bridge_id),
            chain_id: ActiveValue::Set(chain_id),
            catchup_min_cursor: ActiveValue::Set(start_block_i64),
            catchup_max_cursor: ActiveValue::Set(catchup_max_cursor_i64),
            finality_cursor: ActiveValue::Set(0),
            realtime_cursor: ActiveValue::Set(realtime_cursor_i64),
            created_at: ActiveValue::NotSet,
            updated_at: ActiveValue::NotSet,
        })
        .on_conflict(
            OnConflict::columns([
                indexer_checkpoints::Column::BridgeId,
                indexer_checkpoints::Column::ChainId,
            ])
            .value(
                indexer_checkpoints::Column::CatchupMinCursor,
                Expr::cust(
                    "GREATEST(indexer_checkpoints.catchup_min_cursor, EXCLUDED.catchup_min_cursor)",
                ),
            )
            .value(
                indexer_checkpoints::Column::UpdatedAt,
                Expr::current_timestamp(),
            )
            .to_owned(),
        )
        .exec(self.db.as_ref())
        .await
        .inspect_err(|e| {
            tracing::error!(
                err = ?e,
                bridge_id,
                chain_id,
                start_block,
                "failed to seed catchup floor in database"
            )
        })?;

        Ok(())
    }

    /// Lowers a pair's stored scan floor to `new_floor`, used only when the
    /// configured `started_at_block` was lowered since the previous run. The
    /// `catchup_min_cursor > $new_floor` predicate makes the statement
    /// idempotent and unable to raise the floor. Returns the number of rows
    /// affected (0 = no row yet, or already at/below the floor).
    ///
    /// `catchup_max_cursor` is **not** touched — lowering the floor does not
    /// invalidate the downward frontier.
    pub async fn lower_catchup_floor(
        &self,
        bridge_id: i32,
        chain_id: i64,
        new_floor: u64,
    ) -> anyhow::Result<u64> {
        let new_floor_i64 = i64::try_from(new_floor).context("new_floor does not fit into i64")?;

        let result = indexer_checkpoints::Entity::update_many()
            .col_expr(
                indexer_checkpoints::Column::CatchupMinCursor,
                Expr::value(new_floor_i64),
            )
            .col_expr(
                indexer_checkpoints::Column::UpdatedAt,
                Expr::current_timestamp().into(),
            )
            .filter(indexer_checkpoints::Column::BridgeId.eq(bridge_id))
            .filter(indexer_checkpoints::Column::ChainId.eq(chain_id))
            .filter(indexer_checkpoints::Column::CatchupMinCursor.gt(new_floor_i64))
            .exec(self.db.as_ref())
            .await
            .inspect_err(|e| {
                tracing::error!(
                    err = ?e,
                    bridge_id,
                    chain_id,
                    new_floor,
                    "failed to lower catchup floor in database"
                )
            })?;

        Ok(result.rows_affected)
    }

    /// Moves the finality reader's cursor (the next block it will read, ADR-025)
    /// forward. It never moves back. A missing checkpoint row is an error: the
    /// caller must not believe a cursor that is not stored.
    pub async fn raise_finality_cursor(
        &self,
        bridge_id: i32,
        chain_id: i64,
        next_block: u64,
    ) -> anyhow::Result<()> {
        let next_block_i64 =
            i64::try_from(next_block).context("next_block does not fit into i64")?;

        let result = indexer_checkpoints::Entity::update_many()
            .col_expr(
                indexer_checkpoints::Column::FinalityCursor,
                Expr::cust_with_values("GREATEST(finality_cursor, $1)", [next_block_i64]),
            )
            .col_expr(
                indexer_checkpoints::Column::UpdatedAt,
                Expr::current_timestamp().into(),
            )
            .filter(indexer_checkpoints::Column::BridgeId.eq(bridge_id))
            .filter(indexer_checkpoints::Column::ChainId.eq(chain_id))
            .exec(self.db.as_ref())
            .await
            .inspect_err(|e| {
                tracing::error!(
                    err = ?e,
                    bridge_id,
                    chain_id,
                    next_block,
                    "failed to raise the finality cursor in database"
                )
            })?;
        anyhow::ensure!(
            result.rows_affected == 1,
            "no checkpoint row for bridge {bridge_id}, chain {chain_id}: \
             the finality cursor was not stored"
        );

        Ok(())
    }

    // INDEXER TABLE: indexer_failures
    //
    // `indexer_failures` stores a disjoint, non-adjacent set of failed block
    // intervals per `(bridge_id, chain_id)`. `record_indexer_failures` (and its
    // in-caller-transaction twin `record_indexer_failures_tx`) and
    // `resolve_indexer_failures` are the only writers (union / difference,
    // respectively); `open_indexer_failures` and `indexer_failure_totals` are
    // pure reads. Domain types (`BlockRange`, `u64`) are used end to end by
    // callers; the `u64` <-> `i64` conversion happens only inside these
    // functions, at the storage boundary.

    /// UNION: merge `ranges` into the failed-interval set for
    /// `(bridge_id, chain_id)`. Rows are read with `SELECT ... FOR UPDATE`
    /// before being replaced, never via a failing `INSERT` — a failed
    /// statement would poison the whole transaction.
    pub async fn record_indexer_failures(
        &self,
        bridge_id: i32,
        chain_id: i64,
        ranges: &[(BlockRange, String)],
    ) -> anyhow::Result<()> {
        if ranges.is_empty() {
            return Ok(());
        }

        // Fold the caller's own input together first (adjacency merge, most
        // recent reason wins) and convert to the storage type once, up
        // front, so the transaction closure only deals with `i64`.
        let merged = pre_union_with_reason(ranges.to_vec())
            .into_iter()
            .map(|(range, reason)| {
                let from = i64::try_from(range.from).context("from_block exceeds i64::MAX")?;
                let to = i64::try_from(range.to).context("to_block exceeds i64::MAX")?;
                Ok::<_, anyhow::Error>((from, to, reason))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        self.db
            .as_ref()
            .transaction(|tx| {
                Box::pin(
                    async move { record_folded_failures(tx, bridge_id, chain_id, merged).await },
                )
            })
            .await
            .map_err(|e| {
                tracing::error!(err = ?e, bridge_id, chain_id, "failed to record indexer failures");
                anyhow::anyhow!("{}", e)
            })?;

        Ok(())
    }

    /// Same UNION as [`Self::record_indexer_failures`], inside the caller's
    /// transaction (the caller commits). Precondition: every bound fits in
    /// `i64` (the API validates it); a violation is unreachable and surfaces
    /// as `DbErr::Custom`.
    pub async fn record_indexer_failures_tx(
        tx: &DatabaseTransaction,
        bridge_id: i32,
        chain_id: i64,
        ranges: &[(BlockRange, String)],
    ) -> Result<(), DbErr> {
        if ranges.is_empty() {
            return Ok(());
        }

        let merged = pre_union_with_reason(ranges.to_vec())
            .into_iter()
            .map(|(range, reason)| {
                let from = i64::try_from(range.from)
                    .map_err(|_| DbErr::Custom("block number exceeds i64::MAX".into()))?;
                let to = i64::try_from(range.to)
                    .map_err(|_| DbErr::Custom("block number exceeds i64::MAX".into()))?;
                Ok::<_, DbErr>((from, to, reason))
            })
            .collect::<Result<Vec<_>, DbErr>>()?;

        record_folded_failures(tx, bridge_id, chain_id, merged).await
    }

    /// DIFFERENCE: remove `ranges` from the failed-interval set for
    /// `(bridge_id, chain_id)`. Returns `true` when the pair's set is now
    /// empty. Rows are removed only here — nothing else expires them.
    ///
    /// Split remainders keep the parent row's `created_at` and `reason` (age
    /// tracking stays honest), but get `attempts = 1` and keep the parent's
    /// `updated_at` rather than resetting it to `now()`. A successful chunk
    /// proves the interval is recoverable, so the backoff resets: without
    /// this, a hole that accumulated a large `attempts` count (e.g. ~360
    /// after an hour of failures at a 10s poll) would have every split
    /// remainder inherit that count and get `updated_at = now()`, pinning
    /// the remainder at the capped backoff and draining a one-hour hole over
    /// many hours instead of clearing on the next tick. `attempts = 1`, not
    /// `0` — `attempts` doubles as the exponent in
    /// `policy::next_attempt_at` (`base * (9/8)^(attempts - 1)`) and as the
    /// count `record` increments, so a remainder must start at a real
    /// attempt.
    pub async fn resolve_indexer_failures(
        &self,
        bridge_id: i32,
        chain_id: i64,
        ranges: &[BlockRange],
    ) -> anyhow::Result<bool> {
        let ranges_i64 = ranges
            .iter()
            .map(|range| {
                let from = i64::try_from(range.from).context("from_block exceeds i64::MAX")?;
                let to = i64::try_from(range.to).context("to_block exceeds i64::MAX")?;
                Ok::<_, anyhow::Error>((from, to, *range))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let is_empty = self
            .db
            .as_ref()
            .transaction(|tx| {
                Box::pin(async move {
                    for (from_i64, to_i64, sub_range) in ranges_i64 {
                        let candidates = indexer_failures::Entity::find()
                            .filter(indexer_failures::Column::BridgeId.eq(bridge_id))
                            .filter(indexer_failures::Column::ChainId.eq(chain_id))
                            .filter(indexer_failures::Column::FromBlock.lte(to_i64))
                            .filter(indexer_failures::Column::ToBlock.gte(from_i64))
                            .lock_exclusive()
                            .all(tx)
                            .await?;

                        if candidates.is_empty() {
                            continue;
                        }

                        let ids: Vec<i64> = candidates.iter().map(|c| c.id).collect();
                        indexer_failures::Entity::delete_many()
                            .filter(indexer_failures::Column::Id.is_in(ids))
                            .exec(tx)
                            .await?;

                        let now = chrono::Utc::now().naive_utc();

                        for candidate in &candidates {
                            let row_from = u64::try_from(candidate.from_block).map_err(|e| {
                                DbErr::Custom(format!("stored from_block is negative: {e}"))
                            })?;
                            let row_to = u64::try_from(candidate.to_block).map_err(|e| {
                                DbErr::Custom(format!("stored to_block is negative: {e}"))
                            })?;
                            let row = BlockRange {
                                from: row_from,
                                to: row_to,
                            };

                            // Both split pieces inherit `reason` and
                            // `created_at` from the parent row (age tracking
                            // stays honest), but get `attempts = 1` and keep
                            // the parent's `updated_at` rather than `now()`:
                            // a successful chunk proves the interval is
                            // recoverable, so the backoff resets and the
                            // remainder is due again immediately rather than
                            // waiting out the parent's (possibly capped)
                            // backoff.
                            for piece in subtract(row, sub_range) {
                                let piece_from = i64::try_from(piece.from).map_err(|e| {
                                    DbErr::Custom(format!("piece.from exceeds i64::MAX: {e}"))
                                })?;
                                let piece_to = i64::try_from(piece.to).map_err(|e| {
                                    DbErr::Custom(format!("piece.to exceeds i64::MAX: {e}"))
                                })?;

                                indexer_failures::Entity::insert(indexer_failures::ActiveModel {
                                    id: ActiveValue::NotSet,
                                    bridge_id: ActiveValue::Set(bridge_id),
                                    chain_id: ActiveValue::Set(chain_id),
                                    from_block: ActiveValue::Set(piece_from),
                                    to_block: ActiveValue::Set(piece_to),
                                    // Not `0`: `policy::next_attempt_at`
                                    // computes `base * (9/8)^(attempts - 1)`
                                    // and `record` increments this same
                                    // count.
                                    attempts: ActiveValue::Set(1),
                                    reason: ActiveValue::Set(candidate.reason.clone()),
                                    created_at: ActiveValue::Set(Some(
                                        candidate.created_at.unwrap_or(now),
                                    )),
                                    updated_at: ActiveValue::Set(Some(
                                        candidate.updated_at.unwrap_or(now),
                                    )),
                                })
                                .exec(tx)
                                .await?;
                            }
                        }
                    }

                    let exists = indexer_failures::Entity::find()
                        .filter(indexer_failures::Column::BridgeId.eq(bridge_id))
                        .filter(indexer_failures::Column::ChainId.eq(chain_id))
                        .count(tx)
                        .await?
                        > 0;

                    Ok::<bool, DbErr>(!exists)
                })
            })
            .await
            .map_err(|e| {
                tracing::error!(err = ?e, bridge_id, chain_id, "failed to resolve indexer failures");
                anyhow::anyhow!("{}", e)
            })?;

        Ok(is_empty)
    }

    /// Pure read: no locking, no writes, no side effects — safe to call from
    /// a read path. Empty `pairs` returns `Ok(vec![])` without querying.
    pub async fn open_indexer_failures(
        &self,
        pairs: &[(i32, i64)],
    ) -> anyhow::Result<Vec<(i32, i64, FailedInterval)>> {
        if pairs.is_empty() {
            return Ok(vec![]);
        }

        let condition = pairs
            .iter()
            .fold(Condition::any(), |acc, (bridge_id, chain_id)| {
                acc.add(
                    Condition::all()
                        .add(indexer_failures::Column::BridgeId.eq(*bridge_id))
                        .add(indexer_failures::Column::ChainId.eq(*chain_id)),
                )
            });

        let rows = indexer_failures::Entity::find()
            .filter(condition)
            .order_by_asc(indexer_failures::Column::BridgeId)
            .order_by_asc(indexer_failures::Column::ChainId)
            .order_by_asc(indexer_failures::Column::FromBlock)
            .all(self.db.as_ref())
            .await
            .inspect_err(|e| tracing::error!(err =? e, "failed to query open indexer failures"))?;

        // A single malformed row must not disable the retry pass for every
        // other pair (`.memory-bank/rules/error-handling.md`, "Expected
        // Skips"): collecting into `anyhow::Result<Vec<_>>` would fail the
        // whole call on the first bad `from_block`/`to_block`/`attempts`.
        // Skip the bad row with a `warn` instead and return the rest.
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                if row.created_at.is_none() || row.updated_at.is_none() {
                    // A NULL can only originate from a row this code did not
                    // write — every `record`/`resolve` insert sets both
                    // columns explicitly. Coalesce, but never to the epoch:
                    // that would make the row permanently "maximally old"
                    // and drive `oldest_open_hole_age_seconds` (and any
                    // alert on it) meaningless.
                    tracing::warn!(
                        bridge_id = row.bridge_id,
                        chain_id = row.chain_id,
                        id = row.id,
                        "indexer_failures row has a NULL created_at/updated_at; coalescing"
                    );
                }

                let now = chrono::Utc::now().naive_utc();
                let last_attempt_at = row.updated_at.unwrap_or(now);
                let first_failed_at = row.created_at.or(row.updated_at).unwrap_or(now);

                let from = match u64::try_from(row.from_block) {
                    Ok(from) => from,
                    Err(err) => {
                        tracing::warn!(
                            err = ?err,
                            bridge_id = row.bridge_id,
                            chain_id = row.chain_id,
                            id = row.id,
                            from_block = row.from_block,
                            "skipping indexer_failures row with a negative from_block"
                        );
                        return None;
                    }
                };
                let to = match u64::try_from(row.to_block) {
                    Ok(to) => to,
                    Err(err) => {
                        tracing::warn!(
                            err = ?err,
                            bridge_id = row.bridge_id,
                            chain_id = row.chain_id,
                            id = row.id,
                            to_block = row.to_block,
                            "skipping indexer_failures row with a negative to_block"
                        );
                        return None;
                    }
                };
                let attempts = match u32::try_from(row.attempts) {
                    Ok(attempts) => attempts,
                    Err(err) => {
                        tracing::warn!(
                            err = ?err,
                            bridge_id = row.bridge_id,
                            chain_id = row.chain_id,
                            id = row.id,
                            attempts = row.attempts,
                            "skipping indexer_failures row with negative attempts"
                        );
                        return None;
                    }
                };

                Some((
                    row.bridge_id,
                    row.chain_id,
                    FailedInterval {
                        range: BlockRange { from, to },
                        attempts,
                        reason: row.reason,
                        first_failed_at,
                        last_attempt_at,
                    },
                ))
            })
            .collect())
    }

    /// Aggregate open failed-block totals per `(bridge_id, chain_id)`,
    /// optionally narrowed by `bridge_id` and/or `chain_id`. `blocks` is
    /// exact only because `record` keeps rows for a pair disjoint and
    /// non-adjacent by construction.
    pub async fn indexer_failure_totals(
        &self,
        bridge_id: Option<i32>,
        chain_id: Option<i64>,
    ) -> anyhow::Result<Vec<(i32, i64, u64, Option<NaiveDateTime>)>> {
        #[derive(Debug, FromQueryResult)]
        struct IndexerFailureTotalsRow {
            bridge_id: i32,
            chain_id: i64,
            blocks: i64,
            oldest: Option<NaiveDateTime>,
        }

        let mut query = indexer_failures::Entity::find()
            .select_only()
            .column(indexer_failures::Column::BridgeId)
            .column(indexer_failures::Column::ChainId)
            // PostgreSQL's SUM over bigint returns numeric, which will not
            // decode into i64 — the `::bigint` cast is required, not
            // cosmetic.
            .expr_as(
                Expr::cust("SUM(to_block - from_block + 1)::bigint"),
                "blocks",
            )
            .expr_as(Expr::cust("MIN(created_at)"), "oldest")
            .group_by(indexer_failures::Column::BridgeId)
            .group_by(indexer_failures::Column::ChainId)
            .order_by_asc(indexer_failures::Column::BridgeId)
            .order_by_asc(indexer_failures::Column::ChainId);

        if let Some(bridge_id) = bridge_id {
            query = query.filter(indexer_failures::Column::BridgeId.eq(bridge_id));
        }
        if let Some(chain_id) = chain_id {
            query = query.filter(indexer_failures::Column::ChainId.eq(chain_id));
        }

        let rows = query
            .into_model::<IndexerFailureTotalsRow>()
            .all(self.db.as_ref())
            .await
            .inspect_err(|e| tracing::error!(err =? e, "failed to query indexer failure totals"))?;

        // Skip a malformed aggregate row rather than failing the whole call
        // (`.memory-bank/rules/error-handling.md`, "Expected Skips") — same
        // reasoning as `open_indexer_failures`: one bad pair must not blind
        // the totals for every other pair.
        Ok(rows
            .into_iter()
            .filter_map(|row| match u64::try_from(row.blocks) {
                Ok(blocks) => Some((row.bridge_id, row.chain_id, blocks, row.oldest)),
                Err(err) => {
                    tracing::warn!(
                        err = ?err,
                        bridge_id = row.bridge_id,
                        chain_id = row.chain_id,
                        blocks = row.blocks,
                        "skipping indexer_failure_totals row with a negative blocks aggregate"
                    );
                    None
                }
            })
            .collect())
    }

    pub async fn get_token_info(
        &self,
        chain_id: u64,
        address: Vec<u8>,
    ) -> anyhow::Result<Option<tokens::Model>> {
        tokens::Entity::find()
            .filter(tokens::Column::ChainId.eq(chain_id as i64))
            .filter(tokens::Column::Address.eq(address))
            .one(self.db.as_ref())
            .await
            .inspect_err(|e| tracing::error!(err =? e, "failed to query token info from database"))
            .map_err(|e| e.into())
    }

    /// Inserts or updates one `tokens` row and returns the stored row.
    ///
    /// `token_icon` is a patch, not an overwrite: an incoming `NULL` (`Set(None)`
    /// or `NotSet`) keeps the stored icon and an incoming value replaces it. The
    /// xDai native seed (icon `NotSet`) must not wipe an icon on every start, the
    /// token-info source (Blockscout) stays the source of truth over a manual
    /// icon, and a Blockscout miss or error must not erase one. Do not turn this
    /// back into `update_columns([.., TokenIcon])`.
    pub async fn upsert_token_info(
        &self,
        mut token_info: tokens::ActiveModel,
    ) -> anyhow::Result<tokens::Model> {
        let explicit_type = !token_info.r#type.is_not_set();
        if !explicit_type
            && let ActiveValue::Set(address) | ActiveValue::Unchanged(address) = &token_info.address
        {
            token_info.r#type = ActiveValue::Set(
                interchain_indexer_entity::sea_orm_active_enums::TokenType::from_address(address),
            );
        }
        let mut on_conflict =
            OnConflict::columns([tokens::Column::ChainId, tokens::Column::Address]);
        on_conflict
            .update_columns([
                tokens::Column::Name,
                tokens::Column::Symbol,
                tokens::Column::Decimals,
            ])
            .value(
                tokens::Column::TokenIcon,
                Expr::cust(r#"COALESCE("excluded"."token_icon", "tokens"."token_icon")"#),
            )
            .value(tokens::Column::UpdatedAt, Expr::current_timestamp());
        // A metadata-only refresh must not replace an explicit registry kind
        // with the default used for a newly discovered contract token.
        if explicit_type {
            on_conflict.update_column(tokens::Column::Type);
        }
        let stored = tokens::Entity::insert(token_info)
            .on_conflict(on_conflict.to_owned())
            .exec_with_returning(self.db.as_ref())
            .await?;

        Ok(stored)
    }

    /// Push token metadata/decimals into `stats_assets` / `stats_asset_edges` for rows linked via
    /// `stats_asset_tokens`. Only fills empty stats fields; edge `decimals` only when NULL and
    /// `amount_side` matches this token's chain (source vs destination for aggregated amounts);
    /// logs and skips on conflicting decimals.
    pub async fn propagate_token_info_to_stats_tables(
        &self,
        chain_id: i64,
        address: &[u8],
        token: &tokens::Model,
    ) -> anyhow::Result<()> {
        fn empty_opt(s: &Option<String>) -> bool {
            s.as_ref().is_none_or(|t| t.trim().is_empty())
        }
        fn nonempty_opt(s: &Option<String>) -> bool {
            s.as_ref().is_some_and(|t| !t.trim().is_empty())
        }

        let addr = address.to_vec();
        let links = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::ChainId.eq(chain_id))
            .filter(stats_asset_tokens::Column::TokenAddress.eq(addr))
            .all(self.db.as_ref())
            .await?;

        let now = chrono::Utc::now().naive_utc();

        for link in links {
            let aid = link.stats_asset_id;
            if link.r#type != token.r#type {
                stats_asset_tokens::Entity::update(stats_asset_tokens::ActiveModel {
                    stats_asset_id: ActiveValue::Unchanged(aid),
                    chain_id: ActiveValue::Unchanged(link.chain_id),
                    r#type: ActiveValue::Set(token.r#type.clone()),
                    updated_at: ActiveValue::Set(now),
                    ..Default::default()
                })
                .exec(self.db.as_ref())
                .await?;
            }
            let Some(asset) = stats_assets::Entity::find_by_id(aid)
                .one(self.db.as_ref())
                .await?
            else {
                continue;
            };

            let mut name = asset.name.clone();
            let mut symbol = asset.symbol.clone();
            let mut icon = asset.icon_url.clone();
            let mut meta_changed = false;

            if empty_opt(&name) && nonempty_opt(&token.name) {
                name = token.name.clone();
                meta_changed = true;
            }
            if empty_opt(&symbol) && nonempty_opt(&token.symbol) {
                symbol = token.symbol.clone();
                meta_changed = true;
            }
            if empty_opt(&icon) && nonempty_opt(&token.token_icon) {
                icon = token.token_icon.clone();
                meta_changed = true;
            }

            if meta_changed {
                stats_assets::Entity::update(stats_assets::ActiveModel {
                    id: ActiveValue::Unchanged(aid),
                    name: ActiveValue::Set(name),
                    symbol: ActiveValue::Set(symbol),
                    icon_url: ActiveValue::Set(icon),
                    created_at: ActiveValue::Unchanged(asset.created_at),
                    updated_at: ActiveValue::Set(now),
                })
                .exec(self.db.as_ref())
                .await?;
            }

            // `aid` can now sit on either column, so fetch every edge touching
            // it on either side and then pair the asset column with the chain
            // column by side below. Filtering on either column alone would
            // write one token's decimals onto the other asset's side of a
            // conversion edge.
            let edges = stats_asset_edges::Entity::find()
                .filter(
                    Condition::any()
                        .add(stats_asset_edges::Column::SrcStatsAssetId.eq(aid))
                        .add(stats_asset_edges::Column::DstStatsAssetId.eq(aid)),
                )
                .all(self.db.as_ref())
                .await?;

            for edge in edges {
                let amount_side_matches_chain = match edge.amount_side {
                    EdgeAmountSide::Source => {
                        edge.src_stats_asset_id == aid && edge.src_chain_id == chain_id
                    }
                    EdgeAmountSide::Destination => {
                        edge.dst_stats_asset_id == aid && edge.dst_chain_id == chain_id
                    }
                };
                if !amount_side_matches_chain {
                    continue;
                }
                let Some(td) = token.decimals else {
                    continue;
                };
                match edge.decimals {
                    None => {
                        stats_asset_edges::Entity::update_many()
                            .col_expr(stats_asset_edges::Column::Decimals, Expr::value(td))
                            .col_expr(
                                stats_asset_edges::Column::UpdatedAt,
                                Expr::current_timestamp().into(),
                            )
                            .filter(
                                stats_asset_edges::Column::SrcStatsAssetId
                                    .eq(edge.src_stats_asset_id),
                            )
                            .filter(
                                stats_asset_edges::Column::DstStatsAssetId
                                    .eq(edge.dst_stats_asset_id),
                            )
                            .filter(stats_asset_edges::Column::BridgeId.eq(edge.bridge_id))
                            .filter(stats_asset_edges::Column::SrcChainId.eq(edge.src_chain_id))
                            .filter(stats_asset_edges::Column::DstChainId.eq(edge.dst_chain_id))
                            .exec(self.db.as_ref())
                            .await?;
                    }
                    Some(existing) if existing != td => {
                        tracing::warn!(
                            src_stats_asset_id = edge.src_stats_asset_id,
                            dst_stats_asset_id = edge.dst_stats_asset_id,
                            src_chain_id = edge.src_chain_id,
                            dst_chain_id = edge.dst_chain_id,
                            existing,
                            incoming = td,
                            "stats enrichment: not overwriting edge decimals (conflict)"
                        );
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Updates the token icon URL for a specific token.
    pub async fn update_token_icon(
        &self,
        chain_id: u64,
        address: Vec<u8>,
        icon_url: Option<String>,
    ) -> anyhow::Result<()> {
        tokens::Entity::update_many()
            .col_expr(tokens::Column::TokenIcon, Expr::value(icon_url))
            .col_expr(tokens::Column::UpdatedAt, Expr::current_timestamp().into())
            .filter(tokens::Column::ChainId.eq(chain_id as i64))
            .filter(tokens::Column::Address.eq(address))
            .exec(self.db.as_ref())
            .await
            .inspect_err(|e| tracing::error!(err =? e, "Failed to update token icon"))
            .map(|_| ())
            .map_err(|e| e.into())
    }

    // STAGING TABLE: pending_messages
    /// Insert or update a pending message (destination event arrived before source)
    pub async fn upsert_pending_message(
        &self,
        message: pending_messages::ActiveModel,
    ) -> anyhow::Result<()> {
        pending_messages::Entity::insert(message)
            .on_conflict(
                OnConflict::columns([
                    pending_messages::Column::MessageId,
                    pending_messages::Column::BridgeId,
                ])
                .update_columns([pending_messages::Column::Payload])
                .value(
                    pending_messages::Column::CreatedAt,
                    Expr::current_timestamp(),
                )
                .to_owned(),
            )
            .exec(self.db.as_ref())
            .await
            .inspect_err(|e| tracing::error!(err =? e, "Failed to upsert pending message"))
            .map(|_| ())
            .map_err(|e| e.into())
    }

    /// Get a crosschain message by primary key (message_id, bridge_id) with its transfers
    pub async fn get_crosschain_message_by_pk(
        &self,
        message_id: i64,
        bridge_id: i32,
    ) -> anyhow::Result<Option<(crosschain_messages::Model, Vec<crosschain_transfers::Model>)>>
    {
        let result = crosschain_messages::Entity::find_by_id((message_id, bridge_id))
            .find_with_related(crosschain_transfers::Entity)
            .all(self.db.as_ref())
            .await
            .inspect_err(|e| {
                tracing::error!(
                    err =? e,
                    message_id,
                    bridge_id,
                    "Failed to fetch crosschain message by PK"
                )
            })?;

        // find_with_related returns Vec<(Message, Vec<Transfer>)>, we only expect 0 or 1
        Ok(result.into_iter().next())
    }

    /// Check if a pending message exists for the given message_id and bridge_id
    pub async fn get_pending_message(
        &self,
        message_id: i64,
        bridge_id: i32,
    ) -> anyhow::Result<Option<pending_messages::Model>> {
        pending_messages::Entity::find()
            .filter(pending_messages::Column::MessageId.eq(message_id))
            .filter(pending_messages::Column::BridgeId.eq(bridge_id))
            .one(self.db.as_ref())
            .await
            .inspect_err(|e| {
                tracing::error!(
                    err =? e,
                    message_id,
                    bridge_id,
                    "Failed to fetch pending message"
                )
            })
            .map_err(|e| e.into())
    }

    /// Delete a pending message (called when both sides are found and message is promoted)
    pub async fn delete_pending_message(
        &self,
        message_id: i64,
        bridge_id: i32,
    ) -> anyhow::Result<()> {
        pending_messages::Entity::delete_many()
            .filter(pending_messages::Column::MessageId.eq(message_id))
            .filter(pending_messages::Column::BridgeId.eq(bridge_id))
            .exec(self.db.as_ref())
            .await
            .inspect_err(|e| {
                tracing::error!(
                    err =? e,
                    message_id,
                    bridge_id,
                    "Failed to delete pending message"
                )
            })
            .map(|_| ())
            .map_err(|e| e.into())
    }

    /// Paginated bridged-token statistics for `chain_id` (aggregated per `stats_asset`).
    #[allow(clippy::too_many_arguments)]
    pub async fn list_bridged_token_stats_for_chain(
        &self,
        chain_id: i64,
        counterparty_chain_ids: Option<&[i64]>,
        bridge_ids: Option<&[i32]>,
        indexed_pairs: Option<&[(i32, Vec<i64>)]>,
        params: crate::stats::StatsListQuery<
            '_,
            crate::pagination::BridgedTokensSortField,
            crate::pagination::BridgedTokensPaginationLogic,
        >,
    ) -> anyhow::Result<(
        Vec<crate::bridged_tokens_query::BridgedTokenAggDbRow>,
        OutputPagination<crate::pagination::BridgedTokensPaginationLogic>,
    )> {
        crate::bridged_tokens_query::list_bridged_token_stats_for_chain(
            self.db.as_ref(),
            chain_id,
            counterparty_chain_ids,
            bridge_ids,
            indexed_pairs,
            params,
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))
    }

    pub async fn list_stats_chains(
        &self,
        scope: crate::stats_chains_query::StatsChainsScope<'_>,
        chain_ids: &[i64],
        include_zero_chains: bool,
        indexed_chain_ids: Option<&[i64]>,
        params: crate::stats::StatsListQuery<
            '_,
            crate::pagination::StatsChainsSortField,
            crate::pagination::StatsChainsPaginationLogic,
        >,
    ) -> anyhow::Result<(
        Vec<crate::stats_chains_query::StatsChainListRow>,
        OutputPagination<crate::pagination::StatsChainsPaginationLogic>,
    )> {
        crate::stats_chains_query::list_stats_chains(
            self.db.as_ref(),
            scope,
            chain_ids,
            include_zero_chains,
            indexed_chain_ids,
            params,
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))
    }

    pub async fn fetch_bridged_token_items_for_assets(
        &self,
        asset_ids: &[i64],
        indexed_chain_ids: Option<&[i64]>,
    ) -> anyhow::Result<
        std::collections::HashMap<i64, Vec<crate::bridged_tokens_query::BridgedTokenLinkEnriched>>,
    > {
        crate::bridged_tokens_query::fetch_bridged_token_items_for_assets(
            self.db.as_ref(),
            asset_ids,
            indexed_chain_ids,
        )
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))
    }
}

/// Keyset predicate `(columns) OP (values)`: `<` / `<=` for Next, `>` / `>=`
/// for Prev. A row comparison is an index range on an index over `columns`;
/// the equivalent OR expansion is only a filter (see gotchas).
fn keyset_row_condition(
    direction: PaginationDirection,
    inclusive: bool,
    columns: impl IntoIterator<Item = SimpleExpr>,
    values: impl IntoIterator<Item = SimpleExpr>,
) -> SimpleExpr {
    let (columns, values) = (Expr::tuple(columns), Expr::tuple(values));
    match (direction, inclusive) {
        (PaginationDirection::Next, false) => columns.lt(values),
        (PaginationDirection::Next, true) => columns.lte(values),
        (PaginationDirection::Prev, false) => columns.gt(values),
        (PaginationDirection::Prev, true) => columns.gte(values),
    }
}

/// Source or destination tx hash of a message (through the join, of a
/// transfer's parent message).
fn tx_hash_condition(hash: &[u8]) -> Condition {
    Condition::any()
        .add(crosschain_messages::Column::SrcTxHash.eq(hash.to_vec()))
        .add(crosschain_messages::Column::DstTxHash.eq(hash.to_vec()))
}

/// `ListSubject::Address` on messages. An OR over the two address columns can
/// use neither index's order, so there is one arm per column, each in list
/// order with its own LIMIT: one range of
/// `crosschain_messages_{sender,recipient}_ts_idx`. The arms select only the
/// key, and those indexes INCLUDE `src_chain_id` / `dst_chain_id` (all the
/// `ChainBridgeFilter` reads besides the key), so each arm is an index-only
/// scan: an address whose rows the scope rejects costs index entries, not
/// heap reads. `UNION` drops the `sender = recipient` duplicates; the first
/// `limit + 1` distinct keys always lie within the two arms' first `limit + 1`.
/// Full rows are joined back by primary key. `query` already carries the
/// keyset, the `ChainBridgeFilter` and the direction's ORDER BY.
fn messages_address_union(
    query: &Select<crosschain_messages::Entity>,
    address: &[u8],
    direction: PaginationDirection,
    limit: u64,
) -> SelectStatement {
    use crosschain_messages::Column::{
        BridgeId, Id, InitTimestamp, RecipientAddress, SenderAddress,
    };
    let arm = |column: crosschain_messages::Column| {
        query
            .clone()
            .select_only()
            .columns([InitTimestamp, Id, BridgeId])
            .filter(column.eq(address.to_vec()))
            .limit(limit + 1)
            .into_query()
    };
    let order = match direction {
        PaginationDirection::Next => Order::Desc,
        PaginationDirection::Prev => Order::Asc,
    };
    let keys = Query::select()
        .column(Asterisk)
        // sea-query writes the first arm's own ORDER BY/LIMIT after the whole
        // UNION, so that arm is wrapped; later arms keep theirs in parentheses.
        .from_subquery(arm(SenderAddress), Alias::new("sender_arm"))
        .union(UnionType::Distinct, arm(RecipientAddress))
        // A set operation's ORDER BY names output columns: unqualified.
        .order_by(InitTimestamp, order.clone())
        .order_by(Id, order.clone())
        .order_by(BridgeId, order.clone())
        .limit(limit + 1)
        .to_owned();
    let keys_alias = Alias::new("keys");
    crosschain_messages::Entity::find()
        .into_query()
        .join_subquery(
            JoinType::InnerJoin,
            keys,
            keys_alias.clone(),
            Expr::col((crosschain_messages::Entity, Id))
                .equals((keys_alias.clone(), Id))
                .and(
                    Expr::col((crosschain_messages::Entity, BridgeId))
                        .equals((keys_alias, BridgeId)),
                ),
        )
        .order_by((crosschain_messages::Entity, InitTimestamp), order.clone())
        .order_by((crosschain_messages::Entity, Id), order.clone())
        .order_by((crosschain_messages::Entity, BridgeId), order)
        .to_owned()
}

/// Build OutputPagination from a page of messages.
/// prev_marker and next_marker are built from the first and last element (if exists) respectively.
/// We must take into account a few query parameters.
fn build_pagination_from_messages(
    messages: &[crosschain_messages::Model],
    query_direction: PaginationDirection,
    has_more: bool,
    last_page: bool,
) -> OutputPagination<MessagesPaginationLogic> {
    //We assume that new messages can appear in the database at any time,
    // so the prev marker should always be returned based on the first message
    // (except when there are no messages on the current page).
    let prev_marker = messages.first().map(|msg| MessagesPaginationLogic {
        timestamp: msg.init_timestamp,
        message_id: msg.id as u64,
        bridge_id: msg.bridge_id as u32,
        direction: PaginationDirection::Prev,
    });

    // The next marker should not be returned if the last page is requested
    // or if there are no more messages to fetch in the next direction.
    // When the query direction is prev (backward), we assume that
    // the next marker should always be returned.
    let next_marker = if !last_page && (query_direction == PaginationDirection::Prev || has_more) {
        messages.last().map(|msg| MessagesPaginationLogic {
            timestamp: msg.init_timestamp,
            message_id: msg.id as u64,
            bridge_id: msg.bridge_id as u32,
            direction: PaginationDirection::Next,
        })
    } else {
        None
    };

    OutputPagination {
        prev_marker,
        next_marker,
    }
}

/// Build OutputPagination from a page of transfers.
/// prev_marker and next_marker are built from the first and last element (if exists) respectively.
/// We must take into account a few query parameters.
fn build_pagination_from_transfers(
    transfers: &[JoinedTransfer],
    query_direction: PaginationDirection,
    has_more: bool,
    last_page: bool,
) -> OutputPagination<TransfersPaginationLogic> {
    //We assume that new messages can appear in the database at any time,
    // so the prev marker should always be returned based on the first message
    // (except when there are no messages on the current page).
    let prev_marker = transfers.first().map(|transfer| TransfersPaginationLogic {
        timestamp: transfer.init_timestamp,
        message_id: transfer.message_id as u64,
        bridge_id: transfer.bridge_id as u32,
        index: transfer.index as u64,
        direction: PaginationDirection::Prev,
    });

    // The next marker should not be returned if the last page is requested
    // or if there are no more messages to fetch in the next direction.
    // When the query direction is prev (backward), we assume that
    // the next marker should always be returned.
    let next_marker = if !last_page && (query_direction == PaginationDirection::Prev || has_more) {
        transfers.last().map(|transfer| TransfersPaginationLogic {
            timestamp: transfer.init_timestamp,
            message_id: transfer.message_id as u64,
            bridge_id: transfer.bridge_id as u32,
            index: transfer.index as u64,
            direction: PaginationDirection::Next,
        })
    } else {
        None
    };

    OutputPagination {
        prev_marker,
        next_marker,
    }
}

#[cfg(test)]
mod tests {
    use chrono::{NaiveDate, Utc};
    use interchain_indexer_entity::{
        bridges, chains, crosschain_messages, crosschain_transfers, indexer_checkpoints,
        indexer_failures,
        sea_orm_active_enums::{BridgeType, EdgeAmountSide, MessageStatus, TransferAssetLinkage},
        stats_asset_edges, stats_asset_tokens, stats_assets, stats_chains, stats_chains_by_bridge,
        stats_messages, stats_messages_days, tokens,
    };
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, Iterable, PaginatorTrait,
        QueryFilter, QueryOrder, TransactionTrait, Value, prelude::BigDecimal,
    };

    use super::{
        BlockRange, CrosschainMessageLookup, JoinedTransfer, ListSubject, StatsChainsOverlapSample,
        push_indexed_pairs_predicate, push_zero_chains_guard_predicate,
    };
    use crate::{
        ChainBridgeFilter, IndexedChains, InterchainDatabase, MessagePathStatsRow,
        STATS_BACKFILL_BATCH,
        test_utils::{
            init_db,
            mock_db::{fill_mock_interchain_database, mock_base_ts},
        },
    };

    /// Unwraps a [`CrosschainMessageLookup::Found`] or panics with the actual variant.
    fn expect_found(
        lookup: CrosschainMessageLookup,
    ) -> (crosschain_messages::Model, Vec<crosschain_transfers::Model>) {
        match lookup {
            CrosschainMessageLookup::Found(msg, transfers) => (msg, transfers),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    // --- push_indexed_pairs_predicate (coding-task-2b item 1, no DB) ---

    #[test]
    fn test_push_indexed_pairs_predicate_none_is_noop() {
        let mut where_parts = vec!["existing = $1".to_string()];
        let mut values = vec![Value::BigInt(Some(1))];
        let mut placeholder = 2usize;

        push_indexed_pairs_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            "bridge_id",
            "src_chain_id",
            "dst_chain_id",
            None,
        );

        assert_eq!(where_parts, vec!["existing = $1".to_string()]);
        assert_eq!(values.len(), 1);
        assert_eq!(placeholder, 2, "placeholder must stay untouched for None");
    }

    #[test]
    fn test_push_indexed_pairs_predicate_empty_pairs_is_noop() {
        // Inverted 2026-07-28: `Some(&[])` used to render `FALSE`; with no
        // bridge configured every bridge is "absent", so nothing is restricted.
        let mut where_parts: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut placeholder = 1usize;

        push_indexed_pairs_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            "bridge_id",
            "src_chain_id",
            "dst_chain_id",
            Some(&[]),
        );

        assert!(where_parts.is_empty());
        assert!(values.is_empty());
        assert_eq!(placeholder, 1);
        assert!(!where_parts.iter().any(|p| p.contains("FALSE")));
    }

    #[test]
    fn test_push_indexed_pairs_predicate_two_bridges_renders_not_in_and_disjuncts() {
        let mut where_parts: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut placeholder = 1usize;

        push_indexed_pairs_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            "bridge_id",
            "src_chain_id",
            "dst_chain_id",
            Some(&[(1, vec![1, 100]), (2, vec![250])]),
        );

        assert_eq!(where_parts.len(), 1);
        let sql = &where_parts[0];
        assert!(sql.starts_with('('), "must be outer-parenthesized: {sql}");
        assert!(sql.ends_with(')'), "must be outer-parenthesized: {sql}");
        assert!(sql.contains("bridge_id NOT IN ($1, $4)"), "sql was: {sql}");
        assert!(
            sql.contains(
                "(bridge_id = $1 AND src_chain_id IN ($2, $3) AND dst_chain_id IN ($2, $3))"
            ),
            "sql was: {sql}"
        );
        assert!(
            sql.contains("(bridge_id = $4 AND src_chain_id IN ($5) AND dst_chain_id IN ($5))"),
            "sql was: {sql}"
        );
        // Exactly one top-level OR joining the NOT-IN arm and the two disjuncts.
        assert_eq!(sql.matches(" OR ").count(), 2, "sql was: {sql}");

        // 2 bridge placeholders + 2 chains (bridge 1) + 1 chain (bridge 2) = 5 values.
        assert_eq!(values.len(), 5);
        assert_eq!(placeholder, 6, "placeholder must advance by exactly 5");
    }

    #[test]
    fn test_push_indexed_pairs_predicate_empty_chain_set_bridge_in_not_in_and_false_conjunct() {
        let mut where_parts: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut placeholder = 1usize;

        push_indexed_pairs_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            "bridge_id",
            "src_chain_id",
            "dst_chain_id",
            Some(&[(1, vec![])]),
        );

        assert_eq!(where_parts.len(), 1);
        let sql = &where_parts[0];
        assert!(sql.contains("bridge_id NOT IN ($1)"), "sql was: {sql}");
        assert!(
            sql.contains("(bridge_id = $1 AND FALSE)"),
            "empty chain set must render a FALSE conjunct, not an invalid IN (): {sql}"
        );
        // Only the bridge id itself is bound; no chain values.
        assert_eq!(values.len(), 1);
        assert_eq!(placeholder, 2);
    }

    #[test]
    fn test_push_indexed_pairs_predicate_contiguous_after_prior_predicates() {
        // Simulates being called after counterparty/bridge push_in_predicate
        // calls have already consumed $1..$3.
        let mut where_parts = vec!["dst_chain_id IN ($1, $2)".to_string()];
        let mut values = vec![Value::BigInt(Some(1)), Value::BigInt(Some(2))];
        let mut placeholder = 3usize;

        push_indexed_pairs_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            "bridge_id",
            "src_chain_id",
            "dst_chain_id",
            Some(&[(9, vec![42])]),
        );

        assert_eq!(where_parts.len(), 2);
        let sql = &where_parts[1];
        assert!(sql.contains("bridge_id NOT IN ($3)"), "sql was: {sql}");
        assert!(
            sql.contains("(bridge_id = $3 AND src_chain_id IN ($4) AND dst_chain_id IN ($4))"),
            "sql was: {sql}"
        );
        assert_eq!(values.len(), 4);
        assert_eq!(placeholder, 5);
    }

    // --- push_zero_chains_guard_predicate (follow-up to coding-task-2b review-2b,
    // "advance the placeholder counter" item, no DB) ---

    #[test]
    fn test_push_zero_chains_guard_predicate_none_is_noop() {
        let mut where_parts = vec!["existing = $1".to_string()];
        let mut values = vec![Value::BigInt(Some(1))];
        let mut placeholder = 2usize;

        push_zero_chains_guard_predicate(&mut where_parts, &mut values, &mut placeholder, None);

        assert_eq!(where_parts, vec!["existing = $1".to_string()]);
        assert_eq!(values.len(), 1);
        assert_eq!(placeholder, 2, "placeholder must stay untouched for None");
    }

    #[test]
    fn test_push_zero_chains_guard_predicate_empty_ids_keeps_real_rows_only() {
        let mut where_parts: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut placeholder = 1usize;

        push_zero_chains_guard_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            Some(&[]),
        );

        assert_eq!(
            where_parts,
            vec!["sm.messages_count IS NOT NULL".to_string()]
        );
        assert!(values.is_empty());
        assert_eq!(placeholder, 1, "placeholder must stay untouched");
    }

    #[test]
    fn test_push_zero_chains_guard_predicate_empty_ids_contiguous_with_predicate_after() {
        let mut where_parts = vec!["dst_chain_id IN ($1, $2)".to_string()];
        let mut values = vec![Value::BigInt(Some(1)), Value::BigInt(Some(2))];
        let mut placeholder = 3usize;

        push_zero_chains_guard_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            Some(&[]),
        );
        where_parts.push(format!("dummy_col = ${placeholder}"));

        assert_eq!(where_parts[1], "sm.messages_count IS NOT NULL");
        assert_eq!(where_parts[2], "dummy_col = $3");
        assert_eq!(values.len(), 2);
    }

    #[test]
    fn test_push_zero_chains_guard_predicate_renders_guard_and_advances_placeholder() {
        let mut where_parts: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut placeholder = 1usize;

        push_zero_chains_guard_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            Some(&[10, 20]),
        );

        assert_eq!(
            where_parts,
            vec!["(c.id IN ($1, $2) OR sm.messages_count IS NOT NULL)".to_string()]
        );
        assert_eq!(values.len(), 2);
        assert_eq!(placeholder, 3, "placeholder must advance by exactly 2");
    }

    #[test]
    fn test_push_zero_chains_guard_predicate_contiguous_with_predicate_appended_after() {
        // This is the case review-2b flagged: the guard used to leave
        // `placeholder` stale, which was invisible only because nothing was
        // ever built after it. Simulate a future predicate appended right
        // after the guard and assert its placeholder numbering is contiguous
        // — this is the test that would have caught the original omission.
        let mut where_parts = vec!["dst_chain_id IN ($1, $2)".to_string()];
        let mut values = vec![Value::BigInt(Some(1)), Value::BigInt(Some(2))];
        let mut placeholder = 3usize;

        push_zero_chains_guard_predicate(
            &mut where_parts,
            &mut values,
            &mut placeholder,
            Some(&[42]),
        );

        assert_eq!(where_parts.len(), 2);
        assert_eq!(
            where_parts[1],
            "(c.id IN ($3) OR sm.messages_count IS NOT NULL)"
        );
        assert_eq!(values.len(), 3);
        assert_eq!(
            placeholder, 4,
            "placeholder must advance past the guard's one chain id"
        );

        // A dummy predicate appended after the guard, using the shared
        // counter exactly as every other predicate-pushing block in this file
        // does. With the pre-fix code (no `*placeholder += ids.len()`), this
        // would render `dummy_col = $3`, colliding with the guard's own `$3`
        // placeholder instead of continuing at `$4`.
        where_parts.push(format!("dummy_col = ${placeholder}"));
        values.push(Value::BigInt(Some(999)));
        placeholder += 1;

        assert_eq!(where_parts[2], "dummy_col = $4");
        assert_eq!(values.len(), 4);
        assert_eq!(placeholder, 5);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn mock_db_works() {
        let db = init_db("mock_db_works").await;
        fill_mock_interchain_database(&db).await;

        let interchain_db = InterchainDatabase::new(db.client());

        let chains = interchain_db.get_all_chains().await.unwrap();
        assert_eq!(chains.len(), 3);

        let bridges = interchain_db.get_all_bridges().await.unwrap();
        assert_eq!(bridges.len(), 2);

        let bridge_contracts = interchain_db
            .get_bridge_contracts(bridges[0].id)
            .await
            .unwrap();
        assert_eq!(bridge_contracts.len(), 2);

        let bridge_contract = interchain_db
            .get_bridge_contract(bridges[0].id, chains[0].id)
            .await
            .unwrap();
        assert_eq!(bridge_contract.id, bridge_contracts[0].id);
        assert_eq!(bridge_contract.chain_id, chains[0].id);
        assert_eq!(bridge_contract.bridge_id, bridges[0].id);
        assert_eq!(bridge_contract.address, bridge_contracts[0].address);

        let (crosschain_messages, _) = interchain_db
            .get_crosschain_messages(
                ListSubject::All,
                ChainBridgeFilter::default(),
                100,
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(crosschain_messages.len(), 7);

        let crosschain_transfers = interchain_db
            .get_crosschain_transfers(
                ListSubject::All,
                ChainBridgeFilter::default(),
                50,
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(crosschain_transfers.0.len(), 7);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn mock_db_upsert_chain() {
        let db = init_db("mock_db_upsert_chain").await;
        fill_mock_interchain_database(&db).await;

        let interchain_db = InterchainDatabase::new(db.client());

        let mut ava_chain = chains::ActiveModel {
            id: Set(43114),
            name: Set("C-Chain".to_string()),
            icon: Set(Some(
                "https://chainlist.org/chain/43114/icon.png".to_string(),
            )),
            ..Default::default()
        };

        interchain_db.upsert_chains(vec![]).await.unwrap();
        interchain_db
            .upsert_chains(vec![ava_chain.clone()])
            .await
            .unwrap();

        let chains = interchain_db.get_all_chains().await.unwrap();
        assert_eq!(chains.len(), 4);

        ava_chain.name = Set("Avalanche C-Chain".to_string());
        interchain_db
            .upsert_chains(vec![ava_chain.clone()])
            .await
            .unwrap();

        let chains = interchain_db.get_all_chains().await.unwrap();
        assert_eq!(chains.len(), 4);
        let stored_chain = chains.iter().find(|chain| chain.id == 43114).unwrap();
        assert_eq!(stored_chain.name, ava_chain.name.unwrap());
        assert_eq!(stored_chain.icon, ava_chain.icon.unwrap());
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn mark_catchup_complete_upserts_empty_range_checkpoint() {
        let db = init_db("mark_catchup_complete_upserts_empty_range_checkpoint").await;
        fill_mock_interchain_database(&db).await;

        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .mark_catchup_complete(1, 1, 10, Some(100))
            .await
            .unwrap();

        let inserted = interchain_db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(inserted.catchup_max_cursor, 10);
        assert_eq!(inserted.realtime_cursor, 100);

        interchain_db
            .mark_catchup_complete(1, 1, 20, Some(90))
            .await
            .unwrap();

        let unchanged = interchain_db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(unchanged.catchup_max_cursor, 10);
        assert_eq!(unchanged.realtime_cursor, 100);

        interchain_db
            .mark_catchup_complete(1, 1, 5, Some(120))
            .await
            .unwrap();

        let updated = interchain_db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(updated.catchup_max_cursor, 5);
        assert_eq!(updated.realtime_cursor, 120);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn mark_catchup_complete_without_safe_realtime_cursor_does_not_insert() {
        let db = init_db("mark_catchup_complete_without_safe_realtime_cursor").await;
        fill_mock_interchain_database(&db).await;

        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .mark_catchup_complete(1, 100, 10, None)
            .await
            .unwrap();

        let checkpoints_count = indexer_checkpoints::Entity::find()
            .filter(indexer_checkpoints::Column::BridgeId.eq(1))
            .filter(indexer_checkpoints::Column::ChainId.eq(100))
            .count(interchain_db.db.as_ref())
            .await
            .unwrap();
        assert_eq!(checkpoints_count, 0);
    }

    // --- list_indexer_checkpoints / seed_catchup_floor / lower_catchup_floor
    // (indexing-progress API: read, seed, reconcile) ---

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn list_indexer_checkpoints_filters_and_orders_deterministically() {
        let db = init_db("list_indexer_checkpoints_filters").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .mark_catchup_complete(1, 100, 10, Some(100))
            .await
            .unwrap();
        interchain_db
            .mark_catchup_complete(1, 1, 10, Some(200))
            .await
            .unwrap();
        interchain_db
            .mark_catchup_complete(2, 1, 10, Some(300))
            .await
            .unwrap();

        let pairs = |rows: &[indexer_checkpoints::Model]| -> Vec<(i32, i64)> {
            rows.iter().map(|c| (c.bridge_id, c.chain_id)).collect()
        };

        let all = interchain_db
            .list_indexer_checkpoints(None, None)
            .await
            .unwrap();
        assert_eq!(pairs(&all), vec![(1, 1), (1, 100), (2, 1)]);

        let bridge_1 = interchain_db
            .list_indexer_checkpoints(Some(1), None)
            .await
            .unwrap();
        assert_eq!(pairs(&bridge_1), vec![(1, 1), (1, 100)]);

        let chain_1 = interchain_db
            .list_indexer_checkpoints(None, Some(1))
            .await
            .unwrap();
        assert_eq!(pairs(&chain_1), vec![(1, 1), (2, 1)]);

        let both = interchain_db
            .list_indexer_checkpoints(Some(2), Some(1))
            .await
            .unwrap();
        assert_eq!(pairs(&both), vec![(2, 1)]);

        let none = interchain_db
            .list_indexer_checkpoints(Some(999), None)
            .await
            .unwrap();
        assert!(
            none.is_empty(),
            "a filter matching nothing must return an empty list, not an error"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn seed_catchup_floor_inserts_row_when_none_exists() {
        let db = init_db("seed_catchup_floor_inserts").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .seed_catchup_floor(1, 1, 1000, 5000, 6000)
            .await
            .unwrap();

        let checkpoint = interchain_db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(checkpoint.catchup_min_cursor, 1000);
        assert_eq!(checkpoint.catchup_max_cursor, 5000);
        assert_eq!(checkpoint.realtime_cursor, 6000);
        assert_eq!(checkpoint.finality_cursor, 0);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn seed_catchup_floor_heals_a_stored_zero() {
        let db = init_db("seed_catchup_floor_heals_zero").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // `mark_catchup_complete`'s insert path always stores
        // `catchup_min_cursor = 0` -- the un-healed state the seed exists to fix.
        interchain_db
            .mark_catchup_complete(1, 1, 1000, Some(5000))
            .await
            .unwrap();
        assert_eq!(
            interchain_db
                .get_checkpoint(1, 1)
                .await
                .unwrap()
                .unwrap()
                .catchup_min_cursor,
            0
        );

        interchain_db
            .seed_catchup_floor(1, 1, 1000, 999, 5000)
            .await
            .unwrap();
        assert_eq!(
            interchain_db
                .get_checkpoint(1, 1)
                .await
                .unwrap()
                .unwrap()
                .catchup_min_cursor,
            1000
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn seed_catchup_floor_does_not_lower_an_already_advanced_floor() {
        let db = init_db("seed_catchup_floor_no_lower").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .seed_catchup_floor(1, 1, 5000, 999, 6000)
            .await
            .unwrap();
        // A later restart with a lower configured `started_at_block` must not
        // lower the floor -- that is the startup reconciliation's job, not
        // the seed's.
        interchain_db
            .seed_catchup_floor(1, 1, 1000, 999, 6000)
            .await
            .unwrap();

        assert_eq!(
            interchain_db
                .get_checkpoint(1, 1)
                .await
                .unwrap()
                .unwrap()
                .catchup_min_cursor,
            5000
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn seed_catchup_floor_conflict_clause_touches_only_the_floor_and_is_idempotent() {
        let db = init_db("seed_catchup_floor_idempotent").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .seed_catchup_floor(1, 1, 1000, 5000, 6000)
            .await
            .unwrap();
        // A later restart supplies the current (moved) scan cursors -- the
        // conflict clause must ignore them entirely, touching only the floor.
        interchain_db
            .seed_catchup_floor(1, 1, 1000, 4000, 7000)
            .await
            .unwrap();

        let checkpoint = interchain_db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(checkpoint.catchup_min_cursor, 1000);
        assert_eq!(
            checkpoint.catchup_max_cursor, 5000,
            "conflict clause must not touch catchup_max_cursor"
        );
        assert_eq!(
            checkpoint.realtime_cursor, 6000,
            "conflict clause must not touch realtime_cursor"
        );

        // A second, identical call is idempotent.
        interchain_db
            .seed_catchup_floor(1, 1, 1000, 4000, 7000)
            .await
            .unwrap();
        let checkpoint_again = interchain_db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(checkpoint_again.catchup_min_cursor, 1000);
        assert_eq!(checkpoint_again.catchup_max_cursor, 5000);
        assert_eq!(checkpoint_again.realtime_cursor, 6000);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn lower_catchup_floor_is_idempotent_and_never_raises_or_touches_max_cursor() {
        let db = init_db("lower_catchup_floor_idempotent").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // No row yet: 0 rows affected.
        assert_eq!(
            interchain_db.lower_catchup_floor(1, 1, 500).await.unwrap(),
            0
        );

        interchain_db
            .seed_catchup_floor(1, 1, 1000, 5000, 6000)
            .await
            .unwrap();

        assert_eq!(
            interchain_db.lower_catchup_floor(1, 1, 500).await.unwrap(),
            1
        );
        let checkpoint = interchain_db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(checkpoint.catchup_min_cursor, 500);
        assert_eq!(
            checkpoint.catchup_max_cursor, 5000,
            "lowering the floor must not touch catchup_max_cursor"
        );

        // Already at the floor: idempotent, 0 rows affected.
        assert_eq!(
            interchain_db.lower_catchup_floor(1, 1, 500).await.unwrap(),
            0
        );
        // Below the floor: must never raise it back up.
        assert_eq!(
            interchain_db.lower_catchup_floor(1, 1, 900).await.unwrap(),
            0
        );
        assert_eq!(
            interchain_db
                .get_checkpoint(1, 1)
                .await
                .unwrap()
                .unwrap()
                .catchup_min_cursor,
            500
        );
    }

    /// End to end over the write path: seed the floor, then complete catch-up
    /// via `mark_catchup_complete` exactly as `log_stream.rs` does (passing
    /// `start_block - 1`, not `start_block` -- the parameter is the first
    /// block *below* the covered floor, which is why seeding cannot reuse it),
    /// then read. The floor must be untouched by
    /// `mark_catchup_complete`, and `CatchupProgress::compute` must read the
    /// pair as fully, 100% scanned.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn seed_then_mark_catchup_complete_reads_as_fully_scanned() {
        let db = init_db("seed_then_mark_complete_end_to_end").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let start_block = 1000u64;
        interchain_db
            .seed_catchup_floor(1, 1, start_block, 5000, 6000)
            .await
            .unwrap();
        interchain_db
            .mark_catchup_complete(1, 1, start_block - 1, None)
            .await
            .unwrap();

        let checkpoint = interchain_db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(
            checkpoint.catchup_min_cursor, start_block as i64,
            "the floor must be untouched by mark_catchup_complete"
        );
        assert_eq!(checkpoint.catchup_max_cursor, (start_block - 1) as i64);

        let progress = crate::indexer::progress::CatchupProgress::compute(
            start_block,
            Some(crate::indexer::progress::CheckpointCursors {
                catchup_min_cursor: checkpoint.validated_catchup_min_cursor(),
                catchup_max_cursor: checkpoint.validated_catchup_cursor(),
                realtime_cursor: checkpoint.validated_realtime_cursor(),
            }),
        );
        assert!(progress.scan_complete);
        assert_eq!(progress.blocks_remaining, 0);
        assert_eq!(progress.progress_percent, 100.0);
    }

    // --- indexer_failures accessors (the failed-range ledger, ADR-005) ---

    async fn indexer_failures_rows_for(
        interchain_db: &InterchainDatabase,
        bridge_id: i32,
        chain_id: i64,
    ) -> Vec<indexer_failures::Model> {
        indexer_failures::Entity::find()
            .filter(indexer_failures::Column::BridgeId.eq(bridge_id))
            .filter(indexer_failures::Column::ChainId.eq(chain_id))
            .order_by_asc(indexer_failures::Column::FromBlock)
            .all(interchain_db.db.as_ref())
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn record_indexer_failures_merges_overlapping_and_adjacent_ranges_into_one_row() {
        let db = init_db("record_indexer_failures_merges_overlapping_adjacent").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1000,
                        to: 2000,
                    },
                    "boom".to_string(),
                )],
            )
            .await
            .unwrap();
        // Subsumed: fully inside the existing row.
        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1100,
                        to: 1200,
                    },
                    "boom2".to_string(),
                )],
            )
            .await
            .unwrap();
        // Overlapping: extends the upper bound.
        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1900,
                        to: 2500,
                    },
                    "boom3".to_string(),
                )],
            )
            .await
            .unwrap();
        // Adjacent: touches the upper bound with no gap.
        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 2501,
                        to: 3000,
                    },
                    "boom4".to_string(),
                )],
            )
            .await
            .unwrap();

        let rows = indexer_failures_rows_for(&interchain_db, 1, 1).await;
        assert_eq!(rows.len(), 1, "expected a single merged row, got {rows:?}");
        assert_eq!(rows[0].from_block, 1000);
        assert_eq!(rows[0].to_block, 3000);
        // attempts = max(existing) + 1 on every merge, never reset.
        assert_eq!(rows[0].attempts, 4);
        assert_eq!(rows[0].reason, Some("boom4".to_string()));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn record_indexer_failures_does_not_merge_across_a_real_gap() {
        let db = init_db("record_indexer_failures_does_not_merge_across_gap").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1000,
                        to: 2000,
                    },
                    "a".to_string(),
                )],
            )
            .await
            .unwrap();
        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 5000,
                        to: 6000,
                    },
                    "b".to_string(),
                )],
            )
            .await
            .unwrap();

        let rows = indexer_failures_rows_for(&interchain_db, 1, 1).await;
        assert_eq!(rows.len(), 2, "a real gap must not be merged: {rows:?}");
        assert_eq!((rows[0].from_block, rows[0].to_block), (1000, 2000));
        assert_eq!((rows[1].from_block, rows[1].to_block), (5000, 6000));
    }

    /// Regression test for the unbounded-growth hole: realtime never repeats
    /// a range (`from_block = to_block + 1` on every poll), so N consecutive
    /// failing realtime batches must still collapse into exactly one row.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn record_indexer_failures_growth_bound_for_consecutive_realtime_failures() {
        let db = init_db("record_indexer_failures_growth_bound").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        const CHUNK: u64 = 1000;
        const N: u64 = 20;
        for i in 0..N {
            let from = i * CHUNK;
            let to = from + CHUNK - 1;
            interchain_db
                .record_indexer_failures(
                    1,
                    1,
                    &[(BlockRange { from, to }, "realtime failure".to_string())],
                )
                .await
                .unwrap();
        }

        let rows = indexer_failures_rows_for(&interchain_db, 1, 1).await;
        assert_eq!(
            rows.len(),
            1,
            "N consecutive adjacent realtime failures must collapse into one row, got {rows:?}"
        );
        assert_eq!(rows[0].from_block, 0);
        assert_eq!(rows[0].to_block, (N * CHUNK - 1) as i64);
        assert_eq!(rows[0].attempts as u64, N);
    }

    /// Disjointness invariant: after a mix of overlapping and adjacent
    /// `record` calls, no two rows for a pair overlap or touch, and the
    /// summed row width equals the true union width. Part B sums row widths
    /// directly (`indexer_failure_totals`), so this must fail loudly if the
    /// merge logic ever regresses.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn record_indexer_failures_disjointness_holds_after_mixed_merges() {
        let db = init_db("record_indexer_failures_disjointness").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let inputs = [
            (1000u64, 2000u64),
            (1500, 2500),     // overlaps the first
            (2501, 3000),     // adjacent to the merged [1000,2500]
            (10_000, 11_000), // a real, disjoint gap
            (11_001, 12_000), // adjacent to the previous gap range
        ];
        for (from, to) in inputs {
            interchain_db
                .record_indexer_failures(1, 1, &[(BlockRange { from, to }, "x".to_string())])
                .await
                .unwrap();
        }

        let rows = indexer_failures_rows_for(&interchain_db, 1, 1).await;

        for i in 0..rows.len() {
            for j in (i + 1)..rows.len() {
                let a = BlockRange {
                    from: rows[i].from_block as u64,
                    to: rows[i].to_block as u64,
                };
                let b = BlockRange {
                    from: rows[j].from_block as u64,
                    to: rows[j].to_block as u64,
                };
                assert!(
                    !crate::indexer::failure_ledger::interval::overlaps_or_adjacent(a, b),
                    "rows {a:?} and {b:?} must be disjoint and non-adjacent"
                );
            }
        }

        let summed_width: u64 = rows
            .iter()
            .map(|r| (r.to_block - r.from_block + 1) as u64)
            .sum();
        // True union width computed independently from the raw inputs via the
        // same pure algebra, so this assertion does not just restate the SQL.
        let union = super::pre_union_with_reason(
            inputs
                .iter()
                .map(|(from, to)| {
                    (
                        BlockRange {
                            from: *from,
                            to: *to,
                        },
                        "x".to_string(),
                    )
                })
                .collect(),
        );
        let true_union_width: u64 = union.iter().map(|(r, _)| r.width()).sum();

        assert_eq!(summed_width, true_union_width);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn resolve_indexer_failures_splits_interval_on_partial_completion() {
        let db = init_db("resolve_indexer_failures_splits_interval").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1000,
                        to: 2000,
                    },
                    "boom".to_string(),
                )],
            )
            .await
            .unwrap();

        // Resolve the interior [1100,1200], leaving a prefix and a suffix.
        let is_empty = interchain_db
            .resolve_indexer_failures(
                1,
                1,
                &[BlockRange {
                    from: 1100,
                    to: 1200,
                }],
            )
            .await
            .unwrap();
        assert!(!is_empty);

        let rows = indexer_failures_rows_for(&interchain_db, 1, 1).await;
        assert_eq!(
            rows.len(),
            2,
            "interior resolve must split into two pieces: {rows:?}"
        );
        assert_eq!((rows[0].from_block, rows[0].to_block), (1000, 1099));
        assert_eq!((rows[1].from_block, rows[1].to_block), (1201, 2000));
        // Both pieces inherit `reason` from the parent row, but reset
        // `attempts` to 1 (proven progress resets the backoff). The parent
        // here was a brand-new row with `attempts = 1`, so this assertion
        // alone can't distinguish "reset" from "inherited" — see
        // `resolve_indexer_failures_resets_attempts_on_split_after_a_merge`
        // for that.
        assert_eq!(rows[0].attempts, 1);
        assert_eq!(rows[1].attempts, 1);
        assert_eq!(rows[0].reason, Some("boom".to_string()));
        assert_eq!(rows[1].reason, Some("boom".to_string()));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn resolve_indexer_failures_resets_attempts_but_keeps_parents_updated_at_on_split() {
        let db = init_db("resolve_indexer_failures_resets_attempts_on_split").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1000,
                        to: 2000,
                    },
                    "boom".to_string(),
                )],
            )
            .await
            .unwrap();

        // Merge a second failure into the same row so `attempts` is pushed
        // to 2 — proof that the parent carries more than the default
        // `attempts = 1` into the split below.
        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1000,
                        to: 2000,
                    },
                    "boom again".to_string(),
                )],
            )
            .await
            .unwrap();

        let parent_rows = indexer_failures_rows_for(&interchain_db, 1, 1).await;
        assert_eq!(parent_rows.len(), 1);
        assert_eq!(
            parent_rows[0].attempts, 2,
            "the merge must have bumped attempts to 2"
        );
        let parent_updated_at = parent_rows[0].updated_at;

        // A short delay so a regression that resets `updated_at` to `now()`
        // on split would be distinguishable from correctly inheriting the
        // parent's.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        interchain_db
            .resolve_indexer_failures(
                1,
                1,
                &[BlockRange {
                    from: 1100,
                    to: 1200,
                }],
            )
            .await
            .unwrap();

        let rows = indexer_failures_rows_for(&interchain_db, 1, 1).await;
        assert_eq!(
            rows.len(),
            2,
            "interior resolve must split into two pieces: {rows:?}"
        );

        for row in &rows {
            assert_eq!(
                row.attempts, 1,
                "proven progress must reset attempts to 1, not inherit the parent's higher \
                 count — otherwise the remainder is stuck at the parent's (possibly capped) \
                 backoff instead of being due again immediately: {row:?}"
            );
            assert_eq!(
                row.updated_at, parent_updated_at,
                "a split remainder must keep the parent's updated_at, not reset it to now(): \
                 {row:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn resolve_indexer_failures_returns_true_only_when_the_set_becomes_empty() {
        let db = init_db("resolve_indexer_failures_returns_true_when_empty").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1000,
                        to: 2000,
                    },
                    "boom".to_string(),
                )],
            )
            .await
            .unwrap();

        // Prefix removed only: the set is still non-empty.
        let is_empty = interchain_db
            .resolve_indexer_failures(
                1,
                1,
                &[BlockRange {
                    from: 1000,
                    to: 1500,
                }],
            )
            .await
            .unwrap();
        assert!(!is_empty);

        // Remove the rest: the set is now empty.
        let is_empty = interchain_db
            .resolve_indexer_failures(
                1,
                1,
                &[BlockRange {
                    from: 1501,
                    to: 2000,
                }],
            )
            .await
            .unwrap();
        assert!(is_empty);

        let rows = indexer_failures_rows_for(&interchain_db, 1, 1).await;
        assert!(rows.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn open_indexer_failures_is_a_pure_read_with_no_side_effects() {
        let db = init_db("open_indexer_failures_is_pure_read").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // Empty `pairs` returns `Ok(vec![])` without querying.
        let empty = interchain_db.open_indexer_failures(&[]).await.unwrap();
        assert!(empty.is_empty());

        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1000,
                        to: 2000,
                    },
                    "boom".to_string(),
                )],
            )
            .await
            .unwrap();

        let first_read = interchain_db
            .open_indexer_failures(&[(1, 1)])
            .await
            .unwrap();
        let second_read = interchain_db
            .open_indexer_failures(&[(1, 1)])
            .await
            .unwrap();

        assert_eq!(first_read.len(), 1);
        assert_eq!(first_read, second_read, "a pure read must be idempotent");

        let (bridge_id, chain_id, interval) = &first_read[0];
        assert_eq!(*bridge_id, 1);
        assert_eq!(*chain_id, 1);
        assert_eq!(
            interval.range,
            BlockRange {
                from: 1000,
                to: 2000
            }
        );
        assert_eq!(interval.reason, Some("boom".to_string()));

        // Rows are still there afterward: a read has no side effects.
        let rows = indexer_failures_rows_for(&interchain_db, 1, 1).await;
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn indexer_failure_totals_sums_blocks_and_reports_the_oldest_created_at() {
        let db = init_db("indexer_failure_totals_sums_blocks").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1000,
                        to: 1999,
                    },
                    "a".to_string(),
                )],
            )
            .await
            .unwrap();
        // A real gap: this must stay a second, disjoint row for the totals
        // sum to be meaningful (record merges on write, so summing rows for
        // a pair is only exact because they are disjoint and non-adjacent).
        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 5000,
                        to: 5999,
                    },
                    "b".to_string(),
                )],
            )
            .await
            .unwrap();

        let totals = interchain_db
            .indexer_failure_totals(Some(1), Some(1))
            .await
            .unwrap();
        assert_eq!(totals.len(), 1);
        let (bridge_id, chain_id, blocks, oldest) = &totals[0];
        assert_eq!(*bridge_id, 1);
        assert_eq!(*chain_id, 1);
        assert_eq!(
            *blocks, 2000,
            "1000 + 1000 blocks across the two disjoint rows"
        );
        assert!(
            oldest.is_some(),
            "oldest created_at must not be NULL for rows this code wrote"
        );
    }

    /// The independence guarantee this design rests on: a recorded failure
    /// and the catchup checkpoint are two separate records that do not read
    /// or write each other. Recording a hole must not perturb
    /// `mark_catchup_complete`'s behaviour, and advancing the checkpoint
    /// must not touch (or clear) the recorded hole.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn indexer_failures_and_mark_catchup_complete_are_independent_records() {
        let db = init_db("indexer_failures_and_checkpoints_are_independent").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .record_indexer_failures(
                1,
                1,
                &[(
                    BlockRange {
                        from: 1000,
                        to: 2000,
                    },
                    "boom".to_string(),
                )],
            )
            .await
            .unwrap();

        // Checkpoint advancement behaves exactly as
        // `mark_catchup_complete_upserts_empty_range_checkpoint` expects,
        // unaffected by the presence of a recorded failure for the same pair.
        interchain_db
            .mark_catchup_complete(1, 1, 10, Some(100))
            .await
            .unwrap();
        let checkpoint = interchain_db.get_checkpoint(1, 1).await.unwrap().unwrap();
        assert_eq!(checkpoint.catchup_max_cursor, 10);
        assert_eq!(checkpoint.realtime_cursor, 100);

        // The recorded hole survives the checkpoint advance untouched and is
        // still returned by `open()`.
        let open = interchain_db
            .open_indexer_failures(&[(1, 1)])
            .await
            .unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(
            open[0].2.range,
            BlockRange {
                from: 1000,
                to: 2000
            }
        );
    }

    fn failed_range(from: u64, to: u64, reason: &str) -> (BlockRange, String) {
        (BlockRange { from, to }, reason.to_string())
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn record_tx_db_commits_all_pairs_with_the_callers_transaction() {
        let db = init_db("record_tx_db_commits_all_pairs").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let tx = interchain_db.db.begin().await.unwrap();
        InterchainDatabase::record_indexer_failures_tx(
            &tx,
            1,
            1,
            &[failed_range(1000, 2000, "pair one")],
        )
        .await
        .unwrap();
        InterchainDatabase::record_indexer_failures_tx(
            &tx,
            1,
            100,
            &[failed_range(5000, 5999, "pair two")],
        )
        .await
        .unwrap();
        assert!(
            indexer_failures_rows_for(&interchain_db, 1, 1)
                .await
                .is_empty(),
            "nothing is visible to other connections before the caller commits"
        );
        tx.commit().await.unwrap();

        let first = indexer_failures_rows_for(&interchain_db, 1, 1).await;
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!((first[0].from_block, first[0].to_block), (1000, 2000));
        assert_eq!(first[0].reason.as_deref(), Some("pair one"));
        let second = indexer_failures_rows_for(&interchain_db, 1, 100).await;
        assert_eq!(second.len(), 1, "{second:?}");
        assert_eq!((second[0].from_block, second[0].to_block), (5000, 5999));
        assert_eq!(second[0].reason.as_deref(), Some("pair two"));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn record_tx_db_failure_on_second_pair_rolls_back_the_first() {
        let db = init_db("record_tx_db_failure_rolls_back_first").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let tx = interchain_db.db.begin().await.unwrap();
        InterchainDatabase::record_indexer_failures_tx(
            &tx,
            1,
            1,
            &[failed_range(1000, 2000, "pair one")],
        )
        .await
        .unwrap();
        let inside_tx = indexer_failures::Entity::find().all(&tx).await.unwrap();
        assert_eq!(
            inside_tx.len(),
            1,
            "the first pair is written inside the transaction: {inside_tx:?}"
        );

        // Bridge 999 does not exist: the insert violates the bridge foreign key.
        InterchainDatabase::record_indexer_failures_tx(
            &tx,
            999,
            1,
            &[failed_range(1000, 2000, "pair two")],
        )
        .await
        .expect_err("a nonexistent bridge must fail the write");
        drop(tx);

        assert!(
            indexer_failures_rows_for(&interchain_db, 1, 1)
                .await
                .is_empty(),
            "dropping the transaction must leave nothing of the first pair"
        );
        let all_rows = indexer_failures::Entity::find()
            .all(interchain_db.db.as_ref())
            .await
            .unwrap();
        assert!(all_rows.is_empty(), "{all_rows:?}");
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn record_tx_db_merges_like_the_non_tx_variant() {
        let db = init_db("record_tx_db_merges_like_non_tx").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // The same sequence on two pairs: an existing row, then two inputs that
        // are adjacent to each other and to the existing row.
        let existing = [failed_range(1000, 2000, "boom")];
        let adjacent_inputs = [
            failed_range(2001, 2500, "first"),
            failed_range(2501, 3000, "second"),
        ];

        interchain_db
            .record_indexer_failures(1, 1, &existing)
            .await
            .unwrap();
        interchain_db
            .record_indexer_failures(1, 1, &adjacent_inputs)
            .await
            .unwrap();

        interchain_db
            .record_indexer_failures(1, 100, &existing)
            .await
            .unwrap();
        let tx = interchain_db.db.begin().await.unwrap();
        InterchainDatabase::record_indexer_failures_tx(&tx, 1, 100, &adjacent_inputs)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // `(from, to, attempts, reason)`: everything the union decides.
        let summary = |rows: Vec<indexer_failures::Model>| {
            rows.into_iter()
                .map(|row| (row.from_block, row.to_block, row.attempts, row.reason))
                .collect::<Vec<_>>()
        };
        let via_non_tx = summary(indexer_failures_rows_for(&interchain_db, 1, 1).await);
        let via_tx = summary(indexer_failures_rows_for(&interchain_db, 1, 100).await);
        assert_eq!(
            via_tx,
            vec![(1000, 3000, 2, Some("second".to_string()))],
            "one merged row, later reason wins, attempts = max + 1"
        );
        assert_eq!(via_tx, via_non_tx);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn load_native_id_map_filters_missing_native_ids() {
        let db = init_db("load_native_id_map_filters_missing_native_ids").await;
        let interchain_db = InterchainDatabase::new(db.client());

        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("ChainA".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("ChainB".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("ChainC".to_string()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        // Create mappings for only some chains.
        interchain_indexer_entity::avalanche_icm_blockchain_ids::Entity::insert_many([
            interchain_indexer_entity::avalanche_icm_blockchain_ids::ActiveModel {
                blockchain_id: Set(vec![0xaa]),
                chain_id: Set(1),
                ..Default::default()
            },
            interchain_indexer_entity::avalanche_icm_blockchain_ids::ActiveModel {
                blockchain_id: Set(vec![0xbb]),
                chain_id: Set(2),
                ..Default::default()
            },
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let map = interchain_db.load_native_id_map().await.unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("0xaa"), Some(&1));
        assert_eq!(map.get("0xbb"), Some(&2));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn get_crosschain_message_unique_ids_return_found() {
        let db = init_db("get_crosschain_message_unique_ids_return_found").await;
        fill_mock_interchain_database(&db).await;

        let interchain_db = InterchainDatabase::new(db.client());

        // Unique numeric ID, unqualified -> Found.
        let (msg, transfers) = expect_found(
            interchain_db
                .get_crosschain_message(1001i64.to_be_bytes().to_vec(), None, None)
                .await
                .unwrap(),
        );
        assert_eq!(msg.id, 1001);
        assert_eq!(msg.bridge_id, 1);
        assert_eq!(transfers.len(), 1);

        // Unique long/native ID, unqualified -> Found.
        let native_id = vec![9u8; 16];
        crosschain_messages::Entity::insert(crosschain_messages::ActiveModel {
            id: Set(2001),
            bridge_id: Set(1),
            status: Set(MessageStatus::Initiated),
            src_chain_id: Set(1),
            dst_chain_id: Set(Some(100)),
            native_id: Set(Some(native_id.clone())),
            ..Default::default()
        })
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let (msg, transfers) = expect_found(
            interchain_db
                .get_crosschain_message(native_id.clone(), None, None)
                .await
                .unwrap(),
        );
        assert_eq!(msg.native_id, Some(native_id));
        assert!(transfers.is_empty());

        // In-range but nonexistent qualifier -> NotFound. (Numeric ID 1001 exists
        // only under bridge 1.)
        assert!(matches!(
            interchain_db
                .get_crosschain_message(1001i64.to_be_bytes().to_vec(), Some(2), None)
                .await
                .unwrap(),
            CrosschainMessageLookup::NotFound
        ));

        // Wholly nonexistent numeric ID, unqualified -> NotFound.
        assert!(matches!(
            interchain_db
                .get_crosschain_message(9999i64.to_be_bytes().to_vec(), None, None)
                .await
                .unwrap(),
            CrosschainMessageLookup::NotFound
        ));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn get_crosschain_message_numeric_collision_is_ambiguous_until_qualified() {
        let db =
            init_db("get_crosschain_message_numeric_collision_is_ambiguous_until_qualified").await;
        fill_mock_interchain_database(&db).await;

        let interchain_db = InterchainDatabase::new(db.client());

        // Same numeric id (3001) under bridge 1 and bridge 2, with distinct
        // payloads so a wrong-bridge selection cannot pass silently.
        crosschain_messages::Entity::insert_many([
            crosschain_messages::ActiveModel {
                id: Set(3001),
                bridge_id: Set(1),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(100)),
                payload: Set(Some(vec![0xB1])),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(3001),
                bridge_id: Set(2),
                status: Set(MessageStatus::Completed),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(250)),
                payload: Set(Some(vec![0xB2])),
                ..Default::default()
            },
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        crosschain_transfers::Entity::insert_many([
            crosschain_transfers::ActiveModel {
                id: Set(101),
                message_id: Set(3001),
                bridge_id: Set(1),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(100),
                src_amount: Set(Some(BigDecimal::from(11u32))),
                dst_amount: Set(Some(BigDecimal::from(11u32))),
                token_ids: Set(None),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            },
            crosschain_transfers::ActiveModel {
                id: Set(102),
                message_id: Set(3001),
                bridge_id: Set(2),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(250),
                src_amount: Set(Some(BigDecimal::from(22u32))),
                dst_amount: Set(Some(BigDecimal::from(22u32))),
                token_ids: Set(None),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            },
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let id_bytes = 3001i64.to_be_bytes().to_vec();

        // Unqualified numeric collision -> Ambiguous.
        assert!(matches!(
            interchain_db
                .get_crosschain_message(id_bytes.clone(), None, None)
                .await
                .unwrap(),
            CrosschainMessageLookup::Ambiguous
        ));

        // Qualified with bridge 1 -> that distinct row and only its transfers.
        let (msg, transfers) = expect_found(
            interchain_db
                .get_crosschain_message(id_bytes.clone(), Some(1), None)
                .await
                .unwrap(),
        );
        assert_eq!(msg.bridge_id, 1);
        assert_eq!(msg.payload, Some(vec![0xB1]));
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].id, 101);
        assert_eq!(transfers[0].bridge_id, 1);

        // Qualified with bridge 2 -> the other distinct row and only its transfers.
        let (msg, transfers) = expect_found(
            interchain_db
                .get_crosschain_message(id_bytes, Some(2), None)
                .await
                .unwrap(),
        );
        assert_eq!(msg.bridge_id, 2);
        assert_eq!(msg.payload, Some(vec![0xB2]));
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].id, 102);
        assert_eq!(transfers[0].bridge_id, 2);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn get_crosschain_message_native_collision_is_ambiguous_until_qualified() {
        let db =
            init_db("get_crosschain_message_native_collision_is_ambiguous_until_qualified").await;
        fill_mock_interchain_database(&db).await;

        let interchain_db = InterchainDatabase::new(db.client());

        // Same long/native ID under bridge 1 and bridge 2 (distinct PK ids and
        // payloads).
        let native_id = vec![7u8; 16];
        crosschain_messages::Entity::insert_many([
            crosschain_messages::ActiveModel {
                id: Set(4001),
                bridge_id: Set(1),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(100)),
                native_id: Set(Some(native_id.clone())),
                payload: Set(Some(vec![0xC1])),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(4002),
                bridge_id: Set(2),
                status: Set(MessageStatus::Completed),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(250)),
                native_id: Set(Some(native_id.clone())),
                payload: Set(Some(vec![0xC2])),
                ..Default::default()
            },
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        crosschain_transfers::Entity::insert_many([
            crosschain_transfers::ActiveModel {
                id: Set(103),
                message_id: Set(4001),
                bridge_id: Set(1),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(100),
                src_amount: Set(Some(BigDecimal::from(33u32))),
                dst_amount: Set(Some(BigDecimal::from(33u32))),
                token_ids: Set(None),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            },
            crosschain_transfers::ActiveModel {
                id: Set(104),
                message_id: Set(4002),
                bridge_id: Set(2),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(250),
                src_amount: Set(Some(BigDecimal::from(44u32))),
                dst_amount: Set(Some(BigDecimal::from(44u32))),
                token_ids: Set(None),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            },
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        // Unqualified native collision -> Ambiguous.
        assert!(matches!(
            interchain_db
                .get_crosschain_message(native_id.clone(), None, None)
                .await
                .unwrap(),
            CrosschainMessageLookup::Ambiguous
        ));

        // Qualified with bridge 1 -> that distinct row and only its transfers.
        let (msg, transfers) = expect_found(
            interchain_db
                .get_crosschain_message(native_id.clone(), Some(1), None)
                .await
                .unwrap(),
        );
        assert_eq!(msg.id, 4001);
        assert_eq!(msg.bridge_id, 1);
        assert_eq!(msg.payload, Some(vec![0xC1]));
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].id, 103);
        assert_eq!(transfers[0].bridge_id, 1);

        // Qualified with bridge 2 -> the other distinct row and only its transfers.
        let (msg, transfers) = expect_found(
            interchain_db
                .get_crosschain_message(native_id, Some(2), None)
                .await
                .unwrap(),
        );
        assert_eq!(msg.id, 4002);
        assert_eq!(msg.bridge_id, 2);
        assert_eq!(msg.payload, Some(vec![0xC2]));
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].id, 104);
        assert_eq!(transfers[0].bridge_id, 2);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn get_crosschain_message_scope_filter_restricts_candidates_before_the_ambiguity_probe() {
        let db = init_db(
            "get_crosschain_message_scope_filter_restricts_candidates_before_the_ambiguity_probe",
        )
        .await;
        fill_mock_interchain_database(&db).await;

        let interchain_db = InterchainDatabase::new(db.client());

        // The mock database has no chain 999, and `dst_chain_id` is a foreign key.
        chains::Entity::insert(chains::ActiveModel {
            id: Set(999),
            name: Set("Unindexed".to_string()),
            ..Default::default()
        })
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        // 3101 exists under bridge 1 (1 -> 100) and bridge 2 (1 -> 250);
        // 3102 exists only under bridge 1 (1 -> 999).
        crosschain_messages::Entity::insert_many([
            crosschain_messages::ActiveModel {
                id: Set(3101),
                bridge_id: Set(1),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(100)),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(3101),
                bridge_id: Set(2),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(250)),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(3102),
                bridge_id: Set(1),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(999)),
                ..Default::default()
            },
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let id = |n: i64| n.to_be_bytes().to_vec();

        // Baseline: no filter -> the two bridges collide.
        assert!(matches!(
            interchain_db
                .get_crosschain_message(id(3101), None, None)
                .await
                .unwrap(),
            CrosschainMessageLookup::Ambiguous
        ));

        // An empty filter restricts nothing.
        assert!(matches!(
            interchain_db
                .get_crosschain_message(id(3101), None, Some(&ChainBridgeFilter::default()))
                .await
                .unwrap(),
            CrosschainMessageLookup::Ambiguous
        ));

        // Restricting to bridge 1 removes the other candidate before the
        // probe, so the lookup is no longer ambiguous.
        let by_bridge = ChainBridgeFilter {
            bridge_ids: Some(vec![1]),
            ..Default::default()
        };
        let (msg, _) = expect_found(
            interchain_db
                .get_crosschain_message(id(3101), None, Some(&by_bridge))
                .await
                .unwrap(),
        );
        assert_eq!(msg.bridge_id, 1);

        // Same through the chain dimension: only bridge 2's row touches 250.
        let by_chain = ChainBridgeFilter {
            home_chain_id: Some(250),
            ..Default::default()
        };
        let (msg, _) = expect_found(
            interchain_db
                .get_crosschain_message(id(3101), None, Some(&by_chain))
                .await
                .unwrap(),
        );
        assert_eq!(msg.bridge_id, 2);

        // No candidate left inside the scope -> NotFound.
        let elsewhere = ChainBridgeFilter {
            home_chain_id: Some(42),
            ..Default::default()
        };
        assert!(matches!(
            interchain_db
                .get_crosschain_message(id(3101), None, Some(&elsewhere))
                .await
                .unwrap(),
            CrosschainMessageLookup::NotFound
        ));

        // A bridge qualifier outside the scope also finds nothing.
        assert!(matches!(
            interchain_db
                .get_crosschain_message(id(3101), Some(2), Some(&by_bridge))
                .await
                .unwrap(),
            CrosschainMessageLookup::NotFound
        ));

        // The unindexed-chain restriction applies as well: 999 is not indexed
        // by bridge 1.
        assert!(matches!(
            interchain_db
                .get_crosschain_message(id(3102), None, None)
                .await
                .unwrap(),
            CrosschainMessageLookup::Found(..)
        ));
        let only_indexed = ChainBridgeFilter {
            only_indexed_by_bridge: Some(vec![(1, vec![1, 100])]),
            ..Default::default()
        };
        assert!(matches!(
            interchain_db
                .get_crosschain_message(id(3102), None, Some(&only_indexed))
                .await
                .unwrap(),
            CrosschainMessageLookup::NotFound
        ));
    }

    fn message_ids(
        rows: &[(crosschain_messages::Model, Vec<crosschain_transfers::Model>)],
    ) -> Vec<i64> {
        let mut ids: Vec<i64> = rows.iter().map(|(m, _)| m.id).collect();
        ids.sort_unstable();
        ids
    }

    fn transfer_ids(rows: &[JoinedTransfer]) -> Vec<i64> {
        let mut ids: Vec<i64> = rows.iter().map(|t| t.id).collect();
        ids.sort_unstable();
        ids
    }

    /// Ensures a `bridges` row exists so bridge-qualified stats rows can satisfy
    /// their FK. Idempotent (ignores an already-present id).
    async fn seed_bridge_row(db: &sea_orm::DatabaseConnection, id: i32) {
        let _ = bridges::Entity::insert(bridges::ActiveModel {
            id: Set(id),
            name: Set(format!("test-bridge-{id}")),
            ..Default::default()
        })
        .exec(db)
        .await;
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_all_bridges_returns_seeded_rows_ordered() {
        let db = init_db("test_get_all_bridges_returns_seeded_rows_ordered").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let bridges = interchain_db.get_all_bridges().await.unwrap();
        assert_eq!(bridges.len(), 2);
        assert_eq!(bridges[0].id, 1);
        assert_eq!(bridges[0].name, "OmniBridge");
        assert_eq!(bridges[1].id, 2);
        assert_eq!(bridges[1].name, "Teleporter");
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_focal_home_250_only_touching() {
        let db = init_db("test_get_crosschain_messages_focal_home_250_only_touching").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            home_chain_id: Some(250),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1005]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_focal_set_1_250_only_pair() {
        let db = init_db("test_get_crosschain_messages_focal_set_1_250_only_pair").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            home_chain_id: Some(1),
            counterparty_chain_ids: Some(vec![250]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1005]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_focal_set_loopback_includes_100_100() {
        let db = init_db("test_get_crosschain_messages_focal_set_loopback_includes_100_100").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            home_chain_id: Some(100),
            counterparty_chain_ids: Some(vec![100]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1007]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_within_set_1_250_only_pair() {
        let db = init_db("test_get_crosschain_messages_within_set_1_250_only_pair").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            counterparty_chain_ids: Some(vec![1, 250]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1005]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_null_dst_excluded_under_set_included_under_focal() {
        let db = init_db(
            "test_get_crosschain_messages_null_dst_excluded_under_set_included_under_focal",
        )
        .await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let set_filter = ChainBridgeFilter {
            home_chain_id: Some(1),
            counterparty_chain_ids: Some(vec![100]),
            ..Default::default()
        };
        let (set_rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, set_filter, 100, false, None)
            .await
            .unwrap();
        let set_ids = message_ids(&set_rows);
        assert!(!set_ids.contains(&1006), "NULL-dst excluded under set mode");
        assert_eq!(set_ids, vec![1001, 1002, 1003, 1004]);

        let focal = ChainBridgeFilter {
            home_chain_id: Some(1),
            ..Default::default()
        };
        let (focal_rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, focal, 100, false, None)
            .await
            .unwrap();
        let focal_ids = message_ids(&focal_rows);
        assert!(
            focal_ids.contains(&1006),
            "NULL-dst included under bare focal home=1"
        );
        assert_eq!(focal_ids, vec![1001, 1002, 1003, 1004, 1005, 1006]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_bridge_only_returns_bridge_2() {
        let db = init_db("test_get_crosschain_messages_bridge_only_returns_bridge_2").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            bridge_ids: Some(vec![2]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1005]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_full_triple_returns_matching_row() {
        let db = init_db("test_get_crosschain_messages_full_triple_returns_matching_row").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            home_chain_id: Some(1),
            counterparty_chain_ids: Some(vec![250]),
            bridge_ids: Some(vec![2]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1005]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_filtered_pagination_marker_round_trip() {
        let db =
            init_db("test_get_crosschain_messages_filtered_pagination_marker_round_trip").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // Bare focal home=1 yields 6 messages — enough for two dense pages.
        let filter = ChainBridgeFilter {
            home_chain_id: Some(1),
            ..Default::default()
        };

        let (page1, pag1) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 1, false, None)
            .await
            .unwrap();
        assert_eq!(page1.len(), 1);
        let next = pag1.next_marker.expect("next marker");

        let (page2, pag2) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 1, false, Some(next))
            .await
            .unwrap();
        assert_eq!(page2.len(), 1);
        assert_ne!(page1[0].0.id, page2[0].0.id);
        let prev = pag2.prev_marker.expect("prev marker");

        let (page1b, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 1, false, Some(prev))
            .await
            .unwrap();
        assert_eq!(page1b.len(), 1);
        assert_eq!(page1b[0].0.id, page1[0].0.id);
        assert_eq!(page1b[0].0.bridge_id, page1[0].0.bridge_id);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_transfers_focal_home_250_only_touching() {
        let db = init_db("test_get_crosschain_transfers_focal_home_250_only_touching").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            home_chain_id: Some(250),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(transfer_ids(&rows), vec![6]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_transfers_within_set_1_250_only_pair() {
        let db = init_db("test_get_crosschain_transfers_within_set_1_250_only_pair").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            counterparty_chain_ids: Some(vec![1, 250]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(transfer_ids(&rows), vec![6]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_transfers_bridge_only_returns_bridge_2() {
        let db = init_db("test_get_crosschain_transfers_bridge_only_returns_bridge_2").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            bridge_ids: Some(vec![2]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(transfer_ids(&rows), vec![6]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_transfers_loopback_token_columns_included() {
        let db = init_db("test_get_crosschain_transfers_loopback_token_columns_included").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // Loopback analog: token 100→100 matches focal+set when N ∈ S.
        let filter = ChainBridgeFilter {
            home_chain_id: Some(100),
            counterparty_chain_ids: Some(vec![100]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(transfer_ids(&rows), vec![7]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_lists_compose_home_set_and_bridge_filters() {
        let db = init_db("test_lists_compose_home_set_and_bridge_filters").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            home_chain_id: Some(1),
            counterparty_chain_ids: Some(vec![100]),
            bridge_ids: Some(vec![1]),
            ..Default::default()
        };

        let (messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 100, false, None)
            .await
            .unwrap();
        let (transfers, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter.clone(), 100, false, None)
            .await
            .unwrap();

        // Set mode + bridge 1 keeps 1↔100 rows, drops NULL-dst / bridge-2 / loopback.
        assert_eq!(message_ids(&messages), vec![1001, 1002, 1003, 1004]);
        assert_eq!(transfer_ids(&transfers), vec![1, 2, 3, 4, 5]);
    }

    // --- Directional (src/dst) chain filtering ---

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_source_only_matches_src_column() {
        let db = init_db("test_get_crosschain_messages_source_only_matches_src_column").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            src_chain_ids: Some(vec![1]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        // src_chain_id = 1 includes the NULL-destination row 1006.
        assert_eq!(message_ids(&rows), vec![1001, 1002, 1005, 1006]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_destination_only_excludes_null_dst() {
        let db = init_db("test_get_crosschain_messages_destination_only_excludes_null_dst").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            dst_chain_ids: Some(vec![100]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        let ids = message_ids(&rows);
        assert_eq!(ids, vec![1001, 1002, 1007]);
        assert!(
            !ids.contains(&1006),
            "NULL-dst must be excluded by dst filter"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_source_and_destination_intersect() {
        let db = init_db("test_get_crosschain_messages_source_and_destination_intersect").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            src_chain_ids: Some(vec![1]),
            dst_chain_ids: Some(vec![100]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1001, 1002]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_transfers_source_and_destination_intersect() {
        let db = init_db("test_get_crosschain_transfers_source_and_destination_intersect").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            src_chain_ids: Some(vec![1]),
            dst_chain_ids: Some(vec![100]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(transfer_ids(&rows), vec![1, 2, 5]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_focal_plus_direction_narrows_not_replaces() {
        let db =
            init_db("test_get_crosschain_messages_focal_plus_direction_narrows_not_replaces").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // Focal home=1 <-> {100,250} alone would match 1001..1005; adding
        // src=[1] and dst=[100] narrows to the 1 -> 100 rows only.
        let focal = ChainBridgeFilter {
            home_chain_id: Some(1),
            counterparty_chain_ids: Some(vec![100, 250]),
            ..Default::default()
        };
        let (focal_rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, focal, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&focal_rows), vec![1001, 1002, 1003, 1004, 1005]);

        let narrowed = ChainBridgeFilter {
            home_chain_id: Some(1),
            counterparty_chain_ids: Some(vec![100, 250]),
            src_chain_ids: Some(vec![1]),
            dst_chain_ids: Some(vec![100]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, narrowed, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1001, 1002]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_get_crosschain_messages_direction_plus_bridge() {
        let db = init_db("test_get_crosschain_messages_direction_plus_bridge").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // src=[1] alone → 1001,1002,1005,1006; bridge 2 keeps only 1005.
        let filter = ChainBridgeFilter {
            src_chain_ids: Some(vec![1]),
            bridge_ids: Some(vec![2]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1005]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_directional_filters_compose_with_tx_and_address_scopes() {
        let db = init_db("test_directional_filters_compose_with_tx_and_address_scopes").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // Message: src=[100] → 1003,1004,1007; tx_hash 0x11..11 narrows to 1003.
        let msg_filter = ChainBridgeFilter {
            src_chain_ids: Some(vec![100]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_messages(
                ListSubject::Transaction(vec![0x11; 32]),
                msg_filter,
                100,
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(message_ids(&rows), vec![1003]);

        // Transfer: src=[1] + sender address of transfer 1 → transfer 1 only.
        let sender = {
            let mut v = vec![0u8; 20];
            v[19] = 1;
            v
        };
        let xfer_filter = ChainBridgeFilter {
            src_chain_ids: Some(vec![1]),
            ..Default::default()
        };
        let (rows, _) = interchain_db
            .get_crosschain_transfers(ListSubject::Address(sender), xfer_filter, 100, false, None)
            .await
            .unwrap();
        assert_eq!(transfer_ids(&rows), vec![1]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_transfers_use_own_token_chains_not_parent_message() {
        let db = init_db("test_transfers_use_own_token_chains_not_parent_message").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // Diverge transfer 6 (parent message 1005 stays 1 -> 250) to token 250 -> 1.
        let t6 = crosschain_transfers::Entity::find_by_id(6)
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        let mut am: crosschain_transfers::ActiveModel = t6.into();
        am.token_src_chain_id = Set(250);
        am.token_dst_chain_id = Set(1);
        am.update(interchain_db.db.as_ref()).await.unwrap();

        let dir = ChainBridgeFilter {
            src_chain_ids: Some(vec![250]),
            dst_chain_ids: Some(vec![1]),
            ..Default::default()
        };

        // Transfer list matches on the transfer's own token chains: only 6.
        let (transfers, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, dir.clone(), 100, false, None)
            .await
            .unwrap();
        assert_eq!(transfer_ids(&transfers), vec![6]);

        // Message list uses message chains: 1005 is 1 -> 250, so 250 -> 1 matches nothing.
        let (messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, dir.clone(), 100, false, None)
            .await
            .unwrap();
        assert!(
            !message_ids(&messages).contains(&1005),
            "message 1005 (1 -> 250) must not match a 250 -> 1 direction filter"
        );
        assert!(message_ids(&messages).is_empty());
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_lists_compose_focal_direction_and_bridge_filters() {
        let db = init_db("test_lists_compose_focal_direction_and_bridge_filters").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let filter = ChainBridgeFilter {
            home_chain_id: Some(1),
            counterparty_chain_ids: Some(vec![100, 250]),
            src_chain_ids: Some(vec![1]),
            dst_chain_ids: Some(vec![100]),
            bridge_ids: Some(vec![1]),
            ..Default::default()
        };

        let (messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 100, false, None)
            .await
            .unwrap();
        let (transfers, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter.clone(), 100, false, None)
            .await
            .unwrap();

        // Concrete cardinalities: narrowed to 1 -> 100 bridge-1 rows.
        assert_eq!(message_ids(&messages), vec![1001, 1002]);
        assert_eq!(transfer_ids(&transfers), vec![1, 2, 5]);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_directional_message_keyset_pagination_dense_and_newest_first() {
        let db = init_db("test_directional_message_keyset_pagination_dense_and_newest_first").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // src=[1] yields 4 messages: 1001,1002,1005,1006.
        let filter = ChainBridgeFilter {
            src_chain_ids: Some(vec![1]),
            ..Default::default()
        };

        let full = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 100, false, None)
            .await
            .unwrap()
            .0;
        assert_eq!(message_ids(&full), vec![1001, 1002, 1005, 1006]);
        // Newest-first: init_timestamp non-increasing.
        let mut ts_seq: Vec<_> = full.iter().map(|(m, _)| m.init_timestamp).collect();
        let sorted = {
            let mut s = ts_seq.clone();
            s.sort_by(|a, b| b.cmp(a));
            s
        };
        assert_eq!(ts_seq, sorted, "list must be newest-first");
        ts_seq.dedup();

        // Page 1 (size 2), full page.
        let (page1, pag1) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 2, false, None)
            .await
            .unwrap();
        assert_eq!(page1.len(), 2, "first page must be dense");
        let next = pag1.next_marker.expect("next marker");

        // Page 2 (size 2), no duplicates from page 1.
        let (page2, pag2) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 2, false, Some(next))
            .await
            .unwrap();
        assert_eq!(page2.len(), 2, "second page must be dense");
        let p1: Vec<i64> = page1.iter().map(|(m, _)| m.id).collect();
        let p2: Vec<i64> = page2.iter().map(|(m, _)| m.id).collect();
        assert!(
            p1.iter().all(|id| !p2.contains(id)),
            "no row may repeat across pages"
        );
        let mut all: Vec<i64> = p1.iter().chain(p2.iter()).copied().collect();
        all.sort_unstable();
        assert_eq!(all, vec![1001, 1002, 1005, 1006]);

        // Previous marker from page 2 returns page 1.
        let prev = pag2.prev_marker.expect("prev marker");
        let (page1b, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 2, false, Some(prev))
            .await
            .unwrap();
        let p1b: Vec<i64> = page1b.iter().map(|(m, _)| m.id).collect();
        assert_eq!(p1b, p1, "prev marker must reproduce the first page");

        // last_page returns the filtered tail (2 oldest).
        let (last, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 2, true, None)
            .await
            .unwrap();
        assert_eq!(last.len(), 2, "last page must be dense here");
        assert_eq!(message_ids(&last), message_ids(&page2));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_directional_transfer_keyset_pagination_dense_and_newest_first() {
        let db =
            init_db("test_directional_transfer_keyset_pagination_dense_and_newest_first").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // token src=[1] yields 4 transfers: 1,2,5,6.
        let filter = ChainBridgeFilter {
            src_chain_ids: Some(vec![1]),
            ..Default::default()
        };

        let full = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter.clone(), 100, false, None)
            .await
            .unwrap()
            .0;
        assert_eq!(transfer_ids(&full), vec![1, 2, 5, 6]);
        let ts_seq: Vec<_> = full.iter().map(|t| t.init_timestamp).collect();
        let sorted = {
            let mut s = ts_seq.clone();
            s.sort_by(|a, b| b.cmp(a));
            s
        };
        assert_eq!(ts_seq, sorted, "list must be newest-first");

        let (page1, pag1) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter.clone(), 2, false, None)
            .await
            .unwrap();
        assert_eq!(page1.len(), 2);
        let next = pag1.next_marker.expect("next marker");

        let (page2, pag2) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter.clone(), 2, false, Some(next))
            .await
            .unwrap();
        assert_eq!(page2.len(), 2);
        let p1: Vec<i64> = page1.iter().map(|t| t.id).collect();
        let p2: Vec<i64> = page2.iter().map(|t| t.id).collect();
        assert!(
            p1.iter().all(|id| !p2.contains(id)),
            "no row may repeat across pages"
        );
        let mut all: Vec<i64> = p1.iter().chain(p2.iter()).copied().collect();
        all.sort_unstable();
        assert_eq!(all, vec![1, 2, 5, 6]);

        let prev = pag2.prev_marker.expect("prev marker");
        let (page1b, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter.clone(), 2, false, Some(prev))
            .await
            .unwrap();
        let p1b: Vec<i64> = page1b.iter().map(|t| t.id).collect();
        assert_eq!(p1b, p1, "prev marker must reproduce the first page");

        let (last, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, filter, 2, true, None)
            .await
            .unwrap();
        assert_eq!(last.len(), 2);
        assert_eq!(transfer_ids(&last), transfer_ids(&page2));
    }

    // --- Stats assets migration and persistence tests ---

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_migration_applies() {
        let _db = init_db("stats_migration_applies").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        let asset = interchain_db
            .create_stats_asset(Some("Test".to_string()), Some("T".to_string()), None)
            .await
            .unwrap();
        assert!(asset.id > 0);
        assert_eq!(asset.name.as_deref(), Some("Test"));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_asset_insert_and_get() {
        let _db = init_db("stats_asset_insert_and_get").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        interchain_db
            .upsert_chains(vec![chains::ActiveModel {
                id: Set(1),
                name: Set("Chain1".to_string()),
                ..Default::default()
            }])
            .await
            .unwrap();

        let asset = interchain_db
            .create_stats_asset(Some("A".to_string()), Some("A".to_string()), None)
            .await
            .unwrap();
        let got = interchain_db
            .get_stats_asset_by_id(asset.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, asset.id);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_link_token_without_tokens_row() {
        let _db = init_db("stats_link_token_without_tokens_row").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        interchain_db
            .upsert_chains(vec![chains::ActiveModel {
                id: Set(1),
                name: Set("C1".to_string()),
                ..Default::default()
            }])
            .await
            .unwrap();
        let asset = interchain_db
            .create_stats_asset(Some("X".to_string()), Some("X".to_string()), None)
            .await
            .unwrap();
        let addr = vec![0xaa; 20];
        interchain_db
            .link_token_to_stats_asset(asset.id, 1, addr.clone())
            .await
            .unwrap();
        let found = interchain_db
            .get_stats_asset_by_token(1, &addr)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.id, asset.id);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_reject_same_token_two_assets() {
        let _db = init_db("stats_reject_same_token_two_assets").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        interchain_db
            .upsert_chains(vec![chains::ActiveModel {
                id: Set(1),
                name: Set("C1".to_string()),
                ..Default::default()
            }])
            .await
            .unwrap();
        let a1 = interchain_db
            .create_stats_asset(Some("A1".to_string()), None, None)
            .await
            .unwrap();
        let a2 = interchain_db
            .create_stats_asset(Some("A2".to_string()), None, None)
            .await
            .unwrap();
        let addr = vec![0xbb; 20];
        interchain_db
            .link_token_to_stats_asset(a1.id, 1, addr.clone())
            .await
            .unwrap();
        let res = interchain_db
            .link_token_to_stats_asset(a2.id, 1, addr)
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_reject_two_tokens_same_chain_one_asset() {
        let _db = init_db("stats_reject_two_tokens_same_chain_one_asset").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        interchain_db
            .upsert_chains(vec![chains::ActiveModel {
                id: Set(1),
                name: Set("C1".to_string()),
                ..Default::default()
            }])
            .await
            .unwrap();
        let asset = interchain_db
            .create_stats_asset(Some("A".to_string()), None, None)
            .await
            .unwrap();
        interchain_db
            .link_token_to_stats_asset(asset.id, 1, vec![1u8; 20])
            .await
            .unwrap();
        let res = interchain_db
            .link_token_to_stats_asset(asset.id, 1, vec![2u8; 20])
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_edge_insert_and_upsert() {
        let _db = init_db("stats_edge_insert_and_upsert").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("C1".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("C2".to_string()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        let asset = interchain_db
            .create_stats_asset(Some("E".to_string()), None, None)
            .await
            .unwrap();
        let amount = BigDecimal::from(1000u64);
        interchain_db
            .create_or_update_stats_asset_edge(
                asset.id,
                asset.id,
                1,
                1,
                2,
                amount.clone(),
                EdgeAmountSide::Source,
                Some(18),
            )
            .await
            .unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 2i64, 1i32, asset.id, asset.id))
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.transfers_count, 1);
        assert_eq!(edge.cumulative_amount, amount);
        assert_eq!(edge.amount_side, EdgeAmountSide::Source);
        assert_eq!(edge.decimals, Some(18));

        interchain_db
            .create_or_update_stats_asset_edge(
                asset.id,
                asset.id,
                1,
                1,
                2,
                BigDecimal::from(500u64),
                EdgeAmountSide::Source,
                None,
            )
            .await
            .unwrap();
        let edge2 = stats_asset_edges::Entity::find_by_id((1i64, 2i64, 1i32, asset.id, asset.id))
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge2.transfers_count, 2);
        assert_eq!(edge2.cumulative_amount, BigDecimal::from(1500u64));
        assert_eq!(edge2.amount_side, EdgeAmountSide::Source);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_edge_decimals_null_and_update() {
        let _db = init_db("stats_edge_decimals_null_and_update").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("C1".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("C2".to_string()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        let asset = interchain_db
            .create_stats_asset(Some("D".to_string()), None, None)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_asset_edge(
                asset.id,
                asset.id,
                1,
                1,
                2,
                BigDecimal::from(1u64),
                EdgeAmountSide::Destination,
                None,
            )
            .await
            .unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 2i64, 1i32, asset.id, asset.id))
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.decimals, None);
        assert_eq!(edge.amount_side, EdgeAmountSide::Destination);

        interchain_db
            .update_edge_decimals(asset.id, asset.id, 1, 1, 2, 6)
            .await
            .unwrap();
        let edge2 = stats_asset_edges::Entity::find_by_id((1i64, 2i64, 1i32, asset.id, asset.id))
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge2.decimals, Some(6));
        assert_eq!(edge2.amount_side, EdgeAmountSide::Destination);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_chains_upsert() {
        let _db = init_db("stats_chains_upsert").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        interchain_db
            .upsert_chains(vec![chains::ActiveModel {
                id: Set(1),
                name: Set("C1".to_string()),
                ..Default::default()
            }])
            .await
            .unwrap();
        interchain_db.upsert_stats_chains(1, 10, 20).await.unwrap();
        let row = stats_chains::Entity::find_by_id(1i64)
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.unique_transfer_users_count, 10);
        assert_eq!(row.unique_message_users_count, 20);

        interchain_db.upsert_stats_chains(1, 30, 40).await.unwrap();
        let row2 = stats_chains::Entity::find_by_id(1i64)
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row2.unique_transfer_users_count, 30);
        assert_eq!(row2.unique_message_users_count, 40);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn recompute_stats_chains_distinct_users_and_merges_message_transfer_sides() {
        use alloy::primitives::address;
        use interchain_indexer_entity::{bridge_contracts, bridges};

        let _db = init_db("recompute_stats_chains_distinct").await;
        let conn = _db.client();
        let interchain_db = InterchainDatabase::new(conn.clone());

        let c1 = 90_001i64;
        let c2 = 90_002i64;
        let c3 = 90_003i64;
        let c4 = 90_004i64;
        let c5 = 90_005i64;
        let c6 = 90_006i64;
        let c7 = 90_007i64;
        let c_idle = 90_008i64;

        let addr_a = address!("0x0000000000000000000000000000000000000a01")
            .as_slice()
            .to_vec();
        let addr_b = address!("0x0000000000000000000000000000000000000b02")
            .as_slice()
            .to_vec();
        let addr_c = address!("0x0000000000000000000000000000000000000c03")
            .as_slice()
            .to_vec();
        let addr_same = address!("0x000000000000000000000000000000000000d00d")
            .as_slice()
            .to_vec();
        let addr_x = address!("0x0000000000000000000000000000000000000e04")
            .as_slice()
            .to_vec();
        let addr_y = address!("0x0000000000000000000000000000000000000f05")
            .as_slice()
            .to_vec();
        let addr_t1 = address!("0x0000000000000000000000000000000000000111")
            .as_slice()
            .to_vec();
        let addr_t2 = address!("0x0000000000000000000000000000000000000222")
            .as_slice()
            .to_vec();
        let token = address!("0x1111111111111111111111111111111111111111")
            .as_slice()
            .to_vec();

        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(c1),
                name: Set("re_sc_c90001".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(c2),
                name: Set("re_sc_c90002".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(c3),
                name: Set("re_sc_c90003".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(c4),
                name: Set("re_sc_c90004".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(c5),
                name: Set("re_sc_c90005".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(c6),
                name: Set("re_sc_c90006".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(c7),
                name: Set("re_sc_c90007".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(c_idle),
                name: Set("re_sc_idle_no_stats".to_string()),
                ..Default::default()
            },
        ])
        .exec(conn.as_ref())
        .await
        .unwrap();

        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(1),
            name: Set("recompute_stats_chains_bridge".to_string()),
            enabled: Set(true),
            ..Default::default()
        })
        .exec(conn.as_ref())
        .await
        .unwrap();

        bridge_contracts::Entity::insert_many([
            bridge_contracts::ActiveModel {
                bridge_id: Set(1),
                chain_id: Set(c1),
                address: Set(vec![0x11; 20]),
                ..Default::default()
            },
            bridge_contracts::ActiveModel {
                bridge_id: Set(1),
                chain_id: Set(c2),
                address: Set(vec![0x22; 20]),
                ..Default::default()
            },
        ])
        .exec(conn.as_ref())
        .await
        .unwrap();

        // Duplicate (c1, addr_a) as sender — counts once. (c2, addr_b) twice as recipient — once.
        crosschain_messages::Entity::insert_many([
            crosschain_messages::ActiveModel {
                id: Set(50_001),
                bridge_id: Set(1),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c1),
                dst_chain_id: Set(Some(c2)),
                sender_address: Set(Some(addr_a.clone())),
                recipient_address: Set(Some(addr_b.clone())),
                stats_processed: Set(0),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(50_002),
                bridge_id: Set(1),
                status: Set(MessageStatus::Completed),
                src_chain_id: Set(c1),
                dst_chain_id: Set(Some(c2)),
                sender_address: Set(Some(addr_a.clone())),
                recipient_address: Set(Some(addr_b.clone())),
                stats_processed: Set(0),
                ..Default::default()
            },
            // c2 as src (addr_a), c3 as dst (addr_c) — message users on c2 include prior dst addr_b plus addr_a.
            crosschain_messages::ActiveModel {
                id: Set(50_003),
                bridge_id: Set(1),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c2),
                dst_chain_id: Set(Some(c3)),
                sender_address: Set(Some(addr_a.clone())),
                recipient_address: Set(Some(addr_c.clone())),
                stats_processed: Set(0),
                ..Default::default()
            },
            // Same raw address on c4 (src) and c4 (dst from another hop) — one user on c4.
            crosschain_messages::ActiveModel {
                id: Set(50_004),
                bridge_id: Set(1),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c4),
                dst_chain_id: Set(Some(c5)),
                sender_address: Set(Some(addr_same.clone())),
                recipient_address: Set(Some(addr_x.clone())),
                stats_processed: Set(0),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(50_005),
                bridge_id: Set(1),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c5),
                dst_chain_id: Set(Some(c4)),
                sender_address: Set(Some(addr_y.clone())),
                recipient_address: Set(Some(addr_same.clone())),
                stats_processed: Set(0),
                ..Default::default()
            },
            // Failed status still counts toward stats_chains.
            crosschain_messages::ActiveModel {
                id: Set(50_006),
                bridge_id: Set(1),
                status: Set(MessageStatus::Failed),
                src_chain_id: Set(c1),
                dst_chain_id: Set(Some(c2)),
                sender_address: Set(Some(addr_a.clone())),
                recipient_address: Set(Some(addr_b.clone())),
                stats_processed: Set(0),
                ..Default::default()
            },
            // Carrier message for transfer-only user paths (null message addresses).
            crosschain_messages::ActiveModel {
                id: Set(50_007),
                bridge_id: Set(1),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c6),
                dst_chain_id: Set(Some(c7)),
                sender_address: Set(None),
                recipient_address: Set(None),
                stats_processed: Set(0),
                ..Default::default()
            },
        ])
        .exec(conn.as_ref())
        .await
        .unwrap();

        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(90_001),
            message_id: Set(50_007),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(c6),
            token_dst_chain_id: Set(c7),
            src_amount: Set(Some(BigDecimal::from(1u64))),
            dst_amount: Set(Some(BigDecimal::from(1u64))),
            token_src_address: Set(Some(token.clone())),
            token_dst_address: Set(Some(token.clone())),
            sender_address: Set(Some(addr_t1.clone())),
            recipient_address: Set(Some(addr_t2.clone())),
            stats_processed: Set(0),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(conn.as_ref())
        .await
        .unwrap();

        interchain_db
            .upsert_stats_chains(c1, 999, 888)
            .await
            .unwrap();

        let report = interchain_db.recompute_stats_chains().await.unwrap();
        assert_eq!(
            report.transfer_overcount_users, 0,
            "single-bridge fixture: no cross-bridge duplicate possible"
        );
        assert_eq!(report.message_overcount_users, 0);
        assert_eq!(report.transfer_affected_chains, 0);
        assert_eq!(report.message_affected_chains, 0);
        assert!(report.samples.is_empty());

        let r1 = stats_chains::Entity::find_by_id(c1)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r1.unique_message_users_count, 1, "c1: only addr_a");
        assert_eq!(r1.unique_transfer_users_count, 0);

        let r2 = stats_chains::Entity::find_by_id(c2)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            r2.unique_message_users_count, 2,
            "c2: addr_b as dst, addr_a as src"
        );
        assert_eq!(r2.unique_transfer_users_count, 0);

        let r3 = stats_chains::Entity::find_by_id(c3)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r3.unique_message_users_count, 1);
        assert_eq!(r3.unique_transfer_users_count, 0);

        let r4 = stats_chains::Entity::find_by_id(c4)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            r4.unique_message_users_count, 1,
            "c4: union of same address on src and dst"
        );
        assert_eq!(r4.unique_transfer_users_count, 0);

        let r5 = stats_chains::Entity::find_by_id(c5)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r5.unique_message_users_count, 2);
        assert_eq!(r5.unique_transfer_users_count, 0);

        let r6 = stats_chains::Entity::find_by_id(c6)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r6.unique_message_users_count, 0);
        assert_eq!(r6.unique_transfer_users_count, 1);

        let r7 = stats_chains::Entity::find_by_id(c7)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r7.unique_message_users_count, 0);
        assert_eq!(r7.unique_transfer_users_count, 1);

        assert_ne!(
            r1.unique_message_users_count, 888,
            "stale upsert should be replaced"
        );

        assert!(
            stats_chains::Entity::find_by_id(c_idle)
                .one(conn.as_ref())
                .await
                .unwrap()
                .is_none(),
            "configured chain with no message/transfer users must not get a stats_chains row"
        );

        // Single-bridge fixture: every stats_chains_by_bridge cell for bridge 1
        // must exactly match the corresponding global row (no other bridge to
        // dedupe against), and the idle chain gets no per-bridge row either.
        for (chain_id, global) in [(c1, &r1), (c2, &r2), (c3, &r3), (c4, &r4), (c5, &r5)] {
            let by_bridge = stats_chains_by_bridge::Entity::find_by_id((1, chain_id))
                .one(conn.as_ref())
                .await
                .unwrap()
                .unwrap_or_else(|| {
                    panic!("missing stats_chains_by_bridge row for chain {chain_id}")
                });
            assert_eq!(
                by_bridge.unique_message_users_count, global.unique_message_users_count,
                "chain {chain_id}: single-bridge cell must match the global row"
            );
            assert_eq!(
                by_bridge.unique_transfer_users_count,
                global.unique_transfer_users_count
            );
        }
        assert!(
            stats_chains_by_bridge::Entity::find_by_id((1, c_idle))
                .one(conn.as_ref())
                .await
                .unwrap()
                .is_none(),
            "idle chain must not get a stats_chains_by_bridge row either"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn recompute_stats_chains_multi_bridge_overlap_and_removal() {
        use interchain_indexer_entity::{bridge_contracts, bridges};

        let _db = init_db("recompute_stats_chains_overlap").await;
        let conn = _db.client();
        let interchain_db = InterchainDatabase::new(conn.clone());

        // c_shared: bridges 1, 2, 3 all see addr_shared as a message sender —
        // a three-bridge duplicate. c_disjoint: only bridge 1, no overlap.
        let c_shared = 91_001i64;
        let c_disjoint = 91_002i64;

        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(c_shared),
                name: Set("re_sc_overlap_shared".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(c_disjoint),
                name: Set("re_sc_overlap_disjoint".to_string()),
                ..Default::default()
            },
        ])
        .exec(conn.as_ref())
        .await
        .unwrap();

        bridges::Entity::insert_many([
            bridges::ActiveModel {
                id: Set(101),
                name: Set("overlap_bridge_1".to_string()),
                enabled: Set(true),
                ..Default::default()
            },
            bridges::ActiveModel {
                id: Set(102),
                name: Set("overlap_bridge_2".to_string()),
                enabled: Set(true),
                ..Default::default()
            },
            bridges::ActiveModel {
                id: Set(103),
                name: Set("overlap_bridge_3".to_string()),
                enabled: Set(true),
                ..Default::default()
            },
        ])
        .exec(conn.as_ref())
        .await
        .unwrap();

        bridge_contracts::Entity::insert_many([
            bridge_contracts::ActiveModel {
                bridge_id: Set(101),
                chain_id: Set(c_shared),
                address: Set(vec![0x11; 20]),
                ..Default::default()
            },
            bridge_contracts::ActiveModel {
                bridge_id: Set(102),
                chain_id: Set(c_shared),
                address: Set(vec![0x22; 20]),
                ..Default::default()
            },
            bridge_contracts::ActiveModel {
                bridge_id: Set(103),
                chain_id: Set(c_shared),
                address: Set(vec![0x33; 20]),
                ..Default::default()
            },
        ])
        .exec(conn.as_ref())
        .await
        .unwrap();

        let addr_shared = vec![0x5e; 20];
        let addr_only_1 = vec![0xa0; 20];
        let addr_removable = vec![0xf0; 20];

        crosschain_messages::Entity::insert_many([
            // Three bridges, same chain, same address as sender: a genuine
            // three-way duplicate. Delta for c_shared must be 2 (3 - 1), not
            // a boolean.
            crosschain_messages::ActiveModel {
                id: Set(91_101),
                bridge_id: Set(101),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c_shared),
                dst_chain_id: Set(None),
                sender_address: Set(Some(addr_shared.clone())),
                recipient_address: Set(None),
                stats_processed: Set(0),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(91_102),
                bridge_id: Set(102),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c_shared),
                dst_chain_id: Set(None),
                sender_address: Set(Some(addr_shared.clone())),
                recipient_address: Set(None),
                stats_processed: Set(0),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(91_103),
                bridge_id: Set(103),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c_shared),
                dst_chain_id: Set(None),
                sender_address: Set(Some(addr_shared.clone())),
                recipient_address: Set(None),
                stats_processed: Set(0),
                ..Default::default()
            },
            // Disjoint chain, bridge 1 only, no overlap possible.
            crosschain_messages::ActiveModel {
                id: Set(91_104),
                bridge_id: Set(101),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c_disjoint),
                dst_chain_id: Set(None),
                sender_address: Set(Some(addr_only_1.clone())),
                recipient_address: Set(None),
                stats_processed: Set(0),
                ..Default::default()
            },
            // Will be deleted before the second recomputation, to prove
            // removed source rows drop from both snapshots.
            crosschain_messages::ActiveModel {
                id: Set(91_105),
                bridge_id: Set(101),
                status: Set(MessageStatus::Initiated),
                src_chain_id: Set(c_disjoint),
                dst_chain_id: Set(None),
                sender_address: Set(Some(addr_removable.clone())),
                recipient_address: Set(None),
                stats_processed: Set(0),
                ..Default::default()
            },
        ])
        .exec(conn.as_ref())
        .await
        .unwrap();

        let report = interchain_db.recompute_stats_chains().await.unwrap();

        // c_shared: global distinct = 1 (addr_shared counted once across all
        // bridges); per-bridge sum = 3 (once per bridge) => delta 2.
        let global_shared = stats_chains::Entity::find_by_id(c_shared)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(global_shared.unique_message_users_count, 1);

        for bridge_id in [101, 102, 103] {
            let cell = stats_chains_by_bridge::Entity::find_by_id((bridge_id, c_shared))
                .one(conn.as_ref())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cell.unique_message_users_count, 1);
        }

        let global_disjoint = stats_chains::Entity::find_by_id(c_disjoint)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(global_disjoint.unique_message_users_count, 2);
        let disjoint_cell = stats_chains_by_bridge::Entity::find_by_id((101, c_disjoint))
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(disjoint_cell.unique_message_users_count, 2);

        assert_eq!(
            report.message_overcount_users, 2,
            "three bridges over one address on one chain: excess is 3 - 1 = 2, not a boolean"
        );
        assert_eq!(report.transfer_overcount_users, 0);
        assert_eq!(report.message_affected_chains, 1);
        assert_eq!(report.transfer_affected_chains, 0);
        assert_eq!(
            report.samples,
            vec![StatsChainsOverlapSample {
                chain_id: c_shared,
                transfer_delta: 0,
                message_delta: 2,
            }],
            "samples are deterministic, sorted by chain_id"
        );

        // Remove one source row and recompute again: its contribution must
        // disappear from both snapshots, and no half-rebuilt generation is
        // ever visible (single transaction, single commit).
        crosschain_messages::Entity::delete_by_id((91_105i64, 101i32))
            .exec(conn.as_ref())
            .await
            .unwrap();
        let report2 = interchain_db.recompute_stats_chains().await.unwrap();
        assert_eq!(
            report2.message_overcount_users, 2,
            "shared overlap persists"
        );

        let global_disjoint_after = stats_chains::Entity::find_by_id(c_disjoint)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            global_disjoint_after.unique_message_users_count, 1,
            "removed address's contribution must drop from the global snapshot"
        );
        let disjoint_cell_after = stats_chains_by_bridge::Entity::find_by_id((101, c_disjoint))
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            disjoint_cell_after.unique_message_users_count, 1,
            "removed address's contribution must drop from the per-bridge snapshot too"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn transfer_stats_asset_id_null_and_set() {
        let _db = init_db("transfer_stats_asset_id_null_and_set").await;
        fill_mock_interchain_database(&_db).await;
        let interchain_db = InterchainDatabase::new(_db.client());
        let (transfers_list, _) = interchain_db
            .get_crosschain_transfers(
                ListSubject::All,
                ChainBridgeFilter::default(),
                10,
                false,
                None,
            )
            .await
            .unwrap();
        let transfer_id = transfers_list[0].id;
        let transfer_row = crosschain_transfers::Entity::find_by_id(transfer_id)
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(transfer_row.src_stats_asset_id, None);
        assert_eq!(transfer_row.dst_stats_asset_id, None);

        let asset = interchain_db
            .create_stats_asset(Some("T".to_string()), None, None)
            .await
            .unwrap();
        interchain_db
            .assign_transfer_stats_asset(transfer_id, Some(asset.id), Some(asset.id))
            .await
            .unwrap();
        let row2 = crosschain_transfers::Entity::find_by_id(transfer_id)
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row2.src_stats_asset_id, Some(asset.id));
        assert_eq!(row2.dst_stats_asset_id, Some(asset.id));
    }

    // --- stats_processed (incremental markers) ---

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_processed_seeded_messages_default_zero() {
        let _db = init_db("stats_processed_seeded_messages_default_zero").await;
        fill_mock_interchain_database(&_db).await;
        let interchain_db = InterchainDatabase::new(_db.client());
        let messages = crosschain_messages::Entity::find()
            .all(interchain_db.db.as_ref())
            .await
            .unwrap();
        assert!(!messages.is_empty());
        for msg in &messages {
            assert_eq!(
                msg.stats_processed, 0,
                "message id={} bridge_id={}",
                msg.id, msg.bridge_id
            );
        }
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_processed_seeded_transfers_default_zero() {
        let _db = init_db("stats_processed_seeded_transfers_default_zero").await;
        fill_mock_interchain_database(&_db).await;
        let interchain_db = InterchainDatabase::new(_db.client());
        let transfers = crosschain_transfers::Entity::find()
            .all(interchain_db.db.as_ref())
            .await
            .unwrap();
        assert!(!transfers.is_empty());
        for t in &transfers {
            assert_eq!(t.stats_processed, 0, "transfer id={}", t.id);
        }
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_processed_increment_message_works() {
        let _db = init_db("stats_processed_increment_message_works").await;
        fill_mock_interchain_database(&_db).await;
        let interchain_db = InterchainDatabase::new(_db.client());
        let message_id = 1001i64;
        let bridge_id = 1i32;

        let before = crosschain_messages::Entity::find_by_id((message_id, bridge_id))
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.stats_processed, 0);

        interchain_db
            .increment_message_stats_processed(message_id, bridge_id)
            .await
            .unwrap();

        let after = crosschain_messages::Entity::find_by_id((message_id, bridge_id))
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.stats_processed, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_processed_increment_transfer_works() {
        let _db = init_db("stats_processed_increment_transfer_works").await;
        fill_mock_interchain_database(&_db).await;
        let interchain_db = InterchainDatabase::new(_db.client());
        let transfer_id = 1i64;

        let before = crosschain_transfers::Entity::find_by_id(transfer_id)
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.stats_processed, 0);

        interchain_db
            .increment_transfer_stats_processed(transfer_id)
            .await
            .unwrap();

        let after = crosschain_transfers::Entity::find_by_id(transfer_id)
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.stats_processed, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_processed_repeated_increments_increase_value() {
        let _db = init_db("stats_processed_repeated_increments_increase_value").await;
        fill_mock_interchain_database(&_db).await;
        let interchain_db = InterchainDatabase::new(_db.client());
        let message_id = 1002i64;
        let bridge_id = 1i32;
        let transfer_id = 2i64;

        for _ in 0..3 {
            interchain_db
                .increment_message_stats_processed(message_id, bridge_id)
                .await
                .unwrap();
        }
        for _ in 0..5 {
            interchain_db
                .increment_transfer_stats_processed(transfer_id)
                .await
                .unwrap();
        }

        let msg = crosschain_messages::Entity::find_by_id((message_id, bridge_id))
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg.stats_processed, 3);

        let t = crosschain_transfers::Entity::find_by_id(transfer_id)
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 5);
    }

    // --- stats projection (inline + backfill shared path) ---

    async fn seed_minimal_bridge(db: &sea_orm::DatabaseConnection) {
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(1),
                name: Set("A".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(100),
                name: Set("B".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();
        interchain_indexer_entity::bridges::Entity::insert(
            interchain_indexer_entity::bridges::ActiveModel {
                id: Set(1),
                name: Set("Br".into()),
                ..Default::default()
            },
        )
        .exec(db)
        .await
        .unwrap();
    }

    fn completed_message(id: i64, src: i64, dst: i64) -> crosschain_messages::ActiveModel {
        crosschain_messages::ActiveModel {
            id: Set(id),
            bridge_id: Set(1),
            status: Set(MessageStatus::Completed),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(src),
            dst_chain_id: Set(Some(dst)),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(0),
            ..Default::default()
        }
    }

    fn completed_message_at(
        id: i64,
        src: i64,
        dst: i64,
        init_timestamp: chrono::NaiveDateTime,
    ) -> crosschain_messages::ActiveModel {
        crosschain_messages::ActiveModel {
            init_timestamp: Set(init_timestamp),
            ..completed_message(id, src, dst)
        }
    }

    fn completed_message_without_indexed_source(
        id: i64,
        src: i64,
        dst: i64,
    ) -> crosschain_messages::ActiveModel {
        crosschain_messages::ActiveModel {
            src_tx_hash: Set(None),
            ..completed_message(id, src, dst)
        }
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_message_updates_stats_messages() {
        let _db = init_db("stats_projection_message_updates_stats_messages").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(completed_message(92001, 1, 100))
            .exec(db)
            .await
            .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92001i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await
                .map(|_| ())
            })
        })
        .await
        .unwrap();

        let row = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.messages_count, 1);
        let m = crosschain_messages::Entity::find_by_id((92001i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m.stats_processed, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_message_updates_stats_messages_days() {
        let _db = init_db("stats_projection_message_updates_stats_messages_days").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let day = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
        crosschain_messages::Entity::insert(completed_message_at(
            92060,
            1,
            100,
            day.and_hms_opt(12, 34, 56).unwrap(),
        ))
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92060i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await
                .map(|_| ())
            })
        })
        .await
        .unwrap();

        let all_time = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(all_time.messages_count, 1);

        let daily = stats_messages_days::Entity::find_by_id((day, 1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(daily.messages_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_message_idempotent() {
        let _db = init_db("stats_projection_message_idempotent").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(completed_message(92002, 1, 100))
            .exec(db)
            .await
            .unwrap();

        for _ in 0..2 {
            db.transaction(|tx| {
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(
                        tx,
                        &[(92002i64, 1i32)],
                        &IndexedChains::AllIndexed,
                    )
                    .await
                    .map(|_| ())
                })
            })
            .await
            .unwrap();
        }
        let row = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.messages_count, 1);
        let daily_rows = stats_messages_days::Entity::find().all(db).await.unwrap();
        assert_eq!(daily_rows.len(), 1);
        assert_eq!(daily_rows[0].messages_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_same_edge_same_day_increments_single_daily_row() {
        let _db = init_db("stats_projection_same_edge_same_day").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let day = NaiveDate::from_ymd_opt(2026, 3, 2).unwrap();

        for (id, hour) in [(92061i64, 1u32), (92062i64, 23u32)] {
            crosschain_messages::Entity::insert(completed_message_at(
                id,
                1,
                100,
                day.and_hms_opt(hour, 0, 0).unwrap(),
            ))
            .exec(db)
            .await
            .unwrap();
        }

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92061i64, 1i32), (92062i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await
                .map(|_| ())
            })
        })
        .await
        .unwrap();

        let daily = stats_messages_days::Entity::find()
            .filter(stats_messages_days::Column::Date.eq(day))
            .filter(stats_messages_days::Column::SrcChainId.eq(1i64))
            .filter(stats_messages_days::Column::DstChainId.eq(100i64))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(daily.messages_count, 2);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_same_edge_different_days_create_separate_daily_rows() {
        let _db = init_db("stats_projection_same_edge_different_days").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let day1 = NaiveDate::from_ymd_opt(2026, 3, 3).unwrap();
        let day2 = NaiveDate::from_ymd_opt(2026, 3, 4).unwrap();

        crosschain_messages::Entity::insert_many([
            completed_message_at(92063, 1, 100, day1.and_hms_opt(1, 0, 0).unwrap()),
            completed_message_at(92064, 1, 100, day2.and_hms_opt(1, 0, 0).unwrap()),
        ])
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92063i64, 1i32), (92064i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await
                .map(|_| ())
            })
        })
        .await
        .unwrap();

        let rows = stats_messages_days::Entity::find()
            .filter(stats_messages_days::Column::SrcChainId.eq(1i64))
            .filter(stats_messages_days::Column::DstChainId.eq(100i64))
            .order_by_asc(stats_messages_days::Column::Date)
            .all(db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].date, day1);
        assert_eq!(rows[0].messages_count, 1);
        assert_eq!(rows[1].date, day2);
        assert_eq!(rows[1].messages_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_reversed_direction_separate_daily_rows() {
        let _db = init_db("stats_projection_reversed_direction_daily").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let day = NaiveDate::from_ymd_opt(2026, 3, 5).unwrap();

        crosschain_messages::Entity::insert_many([
            completed_message_at(92065, 1, 100, day.and_hms_opt(8, 0, 0).unwrap()),
            completed_message_at(92066, 100, 1, day.and_hms_opt(9, 0, 0).unwrap()),
        ])
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92065i64, 1i32), (92066i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await
                .map(|_| ())
            })
        })
        .await
        .unwrap();

        let forward = stats_messages_days::Entity::find_by_id((day, 1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let reverse = stats_messages_days::Entity::find_by_id((day, 100i64, 1i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(forward.messages_count, 1);
        assert_eq!(reverse.messages_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_excluded_rows_still_excluded_from_daily_and_all_time() {
        let _db = init_db("stats_projection_excluded_rows").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        bridges::Entity::update(bridges::ActiveModel {
            id: Set(1),
            r#type: Set(Some(BridgeType::Amb)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(2),
            name: Set("Non-AMB".into()),
            r#type: Set(Some(BridgeType::Lockmint)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert_many([
            crosschain_messages::ActiveModel {
                id: Set(92067),
                bridge_id: Set(1),
                status: Set(MessageStatus::Completed),
                init_timestamp: Set(Utc::now().naive_utc()),
                src_chain_id: Set(1),
                dst_chain_id: Set(None),
                src_tx_hash: Set(Some(vec![0xabu8; 32])),
                stats_processed: Set(0),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(92068),
                bridge_id: Set(1),
                status: Set(MessageStatus::Failed),
                init_timestamp: Set(Utc::now().naive_utc()),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(100)),
                src_tx_hash: Set(Some(vec![0xabu8; 32])),
                stats_processed: Set(0),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(92066),
                bridge_id: Set(2),
                status: Set(MessageStatus::Failed),
                init_timestamp: Set(Utc::now().naive_utc()),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(100)),
                src_tx_hash: Set(Some(vec![0xabu8; 32])),
                stats_processed: Set(0),
                ..Default::default()
            },
            crosschain_messages::ActiveModel {
                id: Set(92069),
                bridge_id: Set(1),
                status: Set(MessageStatus::Completed),
                init_timestamp: Set(Utc::now().naive_utc()),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(100)),
                src_tx_hash: Set(Some(vec![0xabu8; 32])),
                stats_processed: Set(1),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[
                        (92066i64, 2i32),
                        (92067i64, 1i32),
                        (92068i64, 1i32),
                        (92069i64, 1i32),
                    ],
                    &IndexedChains::AllIndexed,
                )
                .await
                .map(|_| ())
            })
        })
        .await
        .unwrap();

        assert_eq!(stats_messages::Entity::find().count(db).await.unwrap(), 1);
        assert_eq!(
            stats_messages_days::Entity::find().count(db).await.unwrap(),
            1
        );
    }

    /// avalanche-unresolved-destinations: an unresolved-destination row
    /// (`dst_chain_id = NULL`, otherwise a completed message) must not be
    /// projected. This locks in existing behavior — the `is_not_null()`
    /// filter in `project_messages_batch` already excludes it — rather than
    /// introducing anything new; `stats/**` is unchanged by that task.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_unresolved_destination_is_not_projected() {
        let _db = init_db("stats_projection_unresolved_destination_is_not_projected").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        crosschain_messages::Entity::insert(crosschain_messages::ActiveModel {
            id: Set(92070),
            bridge_id: Set(1),
            status: Set(MessageStatus::Completed),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(1),
            dst_chain_id: Set(None),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(0),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92070i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await
                .map(|_| ())
            })
        })
        .await
        .unwrap();

        let message = crosschain_messages::Entity::find_by_id((92070i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            message.stats_processed, 0,
            "an unresolved-destination row must not be marked processed"
        );
        assert_eq!(
            stats_messages::Entity::find().count(db).await.unwrap(),
            0,
            "no directional stats_messages row may be created for it"
        );
        assert_eq!(
            stats_messages_days::Entity::find().count(db).await.unwrap(),
            0,
            "no directional stats_messages_days row may be created for it"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_messages_days_chain_delete_cascades() {
        let _db = init_db("stats_messages_days_chain_delete_cascades").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("C1".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("C2".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C3".to_string()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        let day = NaiveDate::from_ymd_opt(2026, 3, 6).unwrap();

        stats_messages_days::Entity::insert_many([
            stats_messages_days::ActiveModel {
                bridge_id: Set(1),
                date: Set(day),
                src_chain_id: Set(1),
                dst_chain_id: Set(2),
                messages_count: Set(1),
                ..Default::default()
            },
            stats_messages_days::ActiveModel {
                bridge_id: Set(1),
                date: Set(day),
                src_chain_id: Set(2),
                dst_chain_id: Set(1),
                messages_count: Set(1),
                ..Default::default()
            },
            stats_messages_days::ActiveModel {
                bridge_id: Set(1),
                date: Set(day),
                src_chain_id: Set(1),
                dst_chain_id: Set(3),
                messages_count: Set(1),
                ..Default::default()
            },
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        chains::Entity::delete_by_id(2)
            .exec(interchain_db.db.as_ref())
            .await
            .unwrap();

        assert!(
            stats_messages_days::Entity::find_by_id((day, 1i64, 2i64, 1i32))
                .one(interchain_db.db.as_ref())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            stats_messages_days::Entity::find_by_id((day, 2i64, 1i64, 1i32))
                .one(interchain_db.db.as_ref())
                .await
                .unwrap()
                .is_none()
        );
        let survivor = stats_messages_days::Entity::find_by_id((day, 1i64, 3i64, 1i32))
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(survivor.messages_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_transfer_updates_asset_stats() {
        let _db = init_db("stats_projection_transfer_updates_asset_stats").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(completed_message(92003, 1, 100))
            .exec(db)
            .await
            .unwrap();
        let addr_a = [0x11u8; 20].to_vec();
        let addr_b = [0x22u8; 20].to_vec();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92003),
            message_id: Set(92003),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(5_000u64))),
            dst_amount: Set(Some(BigDecimal::from(5_000u64))),
            token_src_address: Set(Some(addr_a.clone())),
            token_dst_address: Set(Some(addr_b.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92003i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92003i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t = crosschain_transfers::Entity::find_by_id(92003i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 1);
        assert!(t.src_stats_asset_id.is_some());
        assert!(t.dst_stats_asset_id.is_some());
        let aid = t.src_stats_asset_id.unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.transfers_count, 1);
        assert_eq!(edge.cumulative_amount, BigDecimal::from(5_000u64));
        assert_eq!(edge.amount_side, EdgeAmountSide::Source);
    }

    // Regression: a transfer whose endpoints cannot be reconciled to one stats
    // asset (here a token already linked elsewhere on the destination chain)
    // must be skipped, not abort the batch — otherwise it would poison the
    // shared maintenance transaction and wedge message indexing every cycle.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_skips_conflicting_transfer_without_aborting() {
        let _db = init_db("stats_projection_skips_conflicting_transfer").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        let token_a = [0x1cu8; 20].to_vec();
        let token_b = [0x16u8; 20].to_vec();

        // Transfer 1: token_a on chain 1 <-> token_a on chain 100. Establishes an
        // asset that holds token_a on BOTH chains.
        crosschain_messages::Entity::insert(completed_message(92070, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92070),
            message_id: Set(92070),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(1_000u64))),
            dst_amount: Set(Some(BigDecimal::from(1_000u64))),
            token_src_address: Set(Some(token_a.clone())),
            token_dst_address: Set(Some(token_a.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92070i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        // Transfer 2: token_a on chain 1 <-> token_b on chain 100. token_a maps to
        // the asset from transfer 1, which already holds a token on chain 100, so
        // linking token_b would violate the (stats_asset_id, chain_id) PK.
        crosschain_messages::Entity::insert(completed_message(92071, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92071),
            message_id: Set(92071),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(2_000u64))),
            dst_amount: Set(Some(BigDecimal::from(2_000u64))),
            token_src_address: Set(Some(token_a.clone())),
            token_dst_address: Set(Some(token_b.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        // Must NOT abort; the conflicting transfer is skipped.
        let processed = db
            .transaction(|tx| {
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(
                        tx,
                        &[92071i64],
                        &IndexedChains::AllIndexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(
            processed, 1,
            "conflicting transfer counted as handled (skipped)"
        );

        let t = crosschain_transfers::Entity::find_by_id(92071i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            t.stats_processed, 1,
            "skipped transfer marked processed so it is not retried every cycle"
        );
        assert!(
            t.src_stats_asset_id.is_none(),
            "skipped transfer is left without a stats asset"
        );
        assert!(
            t.dst_stats_asset_id.is_none(),
            "skipped transfer is left without a stats asset"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_edge_uses_source_when_source_indexed_even_without_source_decimals() {
        let _db = init_db(
            "stats_projection_edge_uses_source_when_source_indexed_even_without_source_decimals",
        )
        .await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let addr_a = [0xa1u8; 20].to_vec();
        let addr_b = [0xb1u8; 20].to_vec();
        tokens::Entity::insert(tokens::ActiveModel {
            chain_id: Set(100),
            address: Set(addr_b.clone()),
            decimals: Set(Some(8)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert(completed_message(92020, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92020),
            message_id: Set(92020),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(100u64))),
            dst_amount: Set(Some(BigDecimal::from(50u64))),
            token_src_address: Set(Some(addr_a.clone())),
            token_dst_address: Set(Some(addr_b.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92020i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92020i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t = crosschain_transfers::Entity::find_by_id(92020i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let aid = t.src_stats_asset_id.unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.amount_side, EdgeAmountSide::Source);
        assert_eq!(edge.decimals, None);
        assert_eq!(edge.cumulative_amount, BigDecimal::from(100u64));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_edge_uses_source_when_source_decimals_known() {
        let _db = init_db("stats_projection_edge_uses_source_when_source_decimals_known").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let addr_a = [0xa2u8; 20].to_vec();
        let addr_b = [0xb2u8; 20].to_vec();
        tokens::Entity::insert(tokens::ActiveModel {
            chain_id: Set(1),
            address: Set(addr_a.clone()),
            decimals: Set(Some(6)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert(completed_message(92019, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92019),
            message_id: Set(92019),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(100u64))),
            dst_amount: Set(Some(BigDecimal::from(200u64))),
            token_src_address: Set(Some(addr_a.clone())),
            token_dst_address: Set(Some(addr_b.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92019i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92019i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t = crosschain_transfers::Entity::find_by_id(92019i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let aid = t.src_stats_asset_id.unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.amount_side, EdgeAmountSide::Source);
        assert_eq!(edge.decimals, Some(6));
        assert_eq!(edge.cumulative_amount, BigDecimal::from(100u64));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_edge_amount_side_sticky_uses_source_amounts_when_source_indexed() {
        let _db = init_db("stats_projection_edge_amount_side_sticky_uses_source_amounts").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let addr_a = [0xc1u8; 20].to_vec();
        let addr_b = [0xc2u8; 20].to_vec();

        crosschain_messages::Entity::insert(completed_message(92021, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92021),
            message_id: Set(92021),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(999u64))),
            dst_amount: Set(Some(BigDecimal::from(10u64))),
            token_src_address: Set(Some(addr_a.clone())),
            token_dst_address: Set(Some(addr_b.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92021i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92021i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        tokens::Entity::insert(tokens::ActiveModel {
            chain_id: Set(1),
            address: Set(addr_a.clone()),
            decimals: Set(Some(18)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert(completed_message(92022, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92022),
            message_id: Set(92022),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(888u64))),
            dst_amount: Set(Some(BigDecimal::from(7u64))),
            token_src_address: Set(Some(addr_a.clone())),
            token_dst_address: Set(Some(addr_b.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92022i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92022i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t = crosschain_transfers::Entity::find_by_id(92021i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let aid = t.src_stats_asset_id.unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.amount_side, EdgeAmountSide::Source);
        assert_eq!(edge.cumulative_amount, BigDecimal::from(1887u64));
        assert_eq!(edge.decimals, Some(18));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_edge_uses_destination_when_source_chain_not_indexed() {
        let _db =
            init_db("stats_projection_edge_uses_destination_when_source_chain_not_indexed").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let addr_a = [0xd1u8; 20].to_vec();
        let addr_b = [0xd2u8; 20].to_vec();
        tokens::Entity::insert(tokens::ActiveModel {
            chain_id: Set(100),
            address: Set(addr_b.clone()),
            decimals: Set(Some(8)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert(completed_message_without_indexed_source(
            92032, 1, 100,
        ))
        .exec(db)
        .await
        .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92032),
            message_id: Set(92032),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(100u64))),
            dst_amount: Set(Some(BigDecimal::from(50u64))),
            token_src_address: Set(Some(addr_a.clone())),
            token_dst_address: Set(Some(addr_b.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92032i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92032i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t = crosschain_transfers::Entity::find_by_id(92032i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let aid = t.src_stats_asset_id.unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.amount_side, EdgeAmountSide::Destination);
        assert_eq!(edge.decimals, Some(8));
        assert_eq!(edge.cumulative_amount, BigDecimal::from(50u64));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_batch_two_transfers_same_edge_one_call() {
        let _db = init_db("stats_projection_batch_two_transfers_same_edge").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let addr_a = [0xf1u8; 20].to_vec();
        let addr_b = [0xf2u8; 20].to_vec();

        for (mid, tid, src_amt, dst_amt) in [
            (92030i64, 92030i64, 999u64, 10u64),
            (92031i64, 92031i64, 888u64, 7u64),
        ] {
            crosschain_messages::Entity::insert(completed_message(mid, 1, 100))
                .exec(db)
                .await
                .unwrap();
            crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
                id: Set(tid),
                message_id: Set(mid),
                bridge_id: Set(1),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(100),
                src_amount: Set(Some(BigDecimal::from(src_amt))),
                dst_amount: Set(Some(BigDecimal::from(dst_amt))),
                token_src_address: Set(Some(addr_a.clone())),
                token_dst_address: Set(Some(addr_b.clone())),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            })
            .exec(db)
            .await
            .unwrap();
        }

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92030i64, 1i32), (92031i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92030i64, 92031i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t1 = crosschain_transfers::Entity::find_by_id(92030i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let t2 = crosschain_transfers::Entity::find_by_id(92031i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t1.stats_processed, 1);
        assert_eq!(t2.stats_processed, 1);
        let aid = t1.src_stats_asset_id.unwrap();
        assert_eq!(t2.src_stats_asset_id, Some(aid));
        assert_eq!(t2.dst_stats_asset_id, Some(aid));
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.amount_side, EdgeAmountSide::Source);
        assert_eq!(edge.transfers_count, 2);
        assert_eq!(edge.cumulative_amount, BigDecimal::from(1887u64));
    }

    // --- stats-projection-unbatched-cohort-queries: bound cohort-sized queries ---

    // Test 1 (the test that would have caught the incident): the failure
    // happens during statement construction, not row processing, so this needs
    // no seeded message rows at all. On pre-fix code this fails in about a
    // second with `too many arguments for query: ~80000`; after the fix it
    // must return `Ok(0)`.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_messages_batch_cohort_above_bind_limit_returns_zero() {
        let _db = init_db("stats_projection_messages_cohort_above_bind_limit").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        let pks: Vec<(i64, i32)> = (1..=40_000i64).map(|i| (i, 1i32)).collect();
        let result = db
            .transaction(|tx| {
                let pks = pks.clone();
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(
                        tx,
                        &pks,
                        &IndexedChains::AllIndexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(result, 0);
    }

    // Test 2 (mirror of Test 1, via `project_transfers_batch`): covers both
    // broken queries #2 and #3 in one shot. With zero rows returned, the
    // `transfer_ids.len() > transfers.len()` deferral branch is also taken, so
    // all 70 000 synthetic ids flow into the deferral lookup as well (70 001
    // binds pre-fix -> also rejected).
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_transfers_batch_cohort_above_bind_limit_returns_zero() {
        let _db = init_db("stats_projection_transfers_cohort_above_bind_limit").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        let ids: Vec<i64> = (1..=70_000i64).collect();
        let result = db
            .transaction(|tx| {
                let ids = ids.clone();
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(
                        tx,
                        &ids,
                        &IndexedChains::AllIndexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(result, 0);
    }

    // Test 3 (guards I1/I2 — chunk-boundary equivalence for
    // `project_messages_batch_with_chunk`): the identical fixture is run twice,
    // once at `chunk = 3` (three uneven chunks straddling both edge and day
    // boundaries) and once at `chunk = usize::MAX` (effectively unchunked), in
    // two separate databases, and the resulting row sets must be equal.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_messages_batch_chunked_matches_unchunked() {
        type MessagesState = (
            Vec<(i32, i64, i64, i64)>, // stats_messages: (bridge, src, dst, count)
            Vec<(NaiveDate, i32, i64, i64, i64)>, // stats_messages_days
            Vec<(i64, i16)>,           // (message id, stats_processed)
            usize,                     // return value
        );

        async fn run_fixture(db_name: &str, chunk: usize) -> MessagesState {
            let _db = init_db(db_name).await;
            let conn = _db.client();
            let db = conn.as_ref();
            seed_minimal_bridge(db).await;

            let day1 = NaiveDate::from_ymd_opt(2026, 3, 3).unwrap();
            let day2 = NaiveDate::from_ymd_opt(2026, 3, 4).unwrap();
            // Four distinct (date, edge) buckets from the two seeded chains and
            // two dates alone, unevenly split across `chunk = 3`.
            let specs: Vec<(i64, i64, i64, chrono::NaiveDate)> = vec![
                (95001, 1, 100, day1),
                (95002, 1, 100, day1),
                (95003, 1, 100, day2),
                (95004, 100, 1, day1),
                (95005, 100, 1, day1),
                (95006, 100, 1, day2),
                (95007, 100, 1, day2),
            ];
            let models: Vec<_> = specs
                .iter()
                .map(|(id, src, dst, day)| {
                    completed_message_at(*id, *src, *dst, day.and_hms_opt(1, 0, 0).unwrap())
                })
                .collect();
            crosschain_messages::Entity::insert_many(models)
                .exec(db)
                .await
                .unwrap();

            let ids: Vec<i64> = specs.iter().map(|(id, ..)| *id).collect();
            let pks: Vec<(i64, i32)> = ids.iter().map(|id| (*id, 1i32)).collect();

            let result = db
                .transaction(|tx| {
                    let pks = pks.clone();
                    Box::pin(async move {
                        crate::stats::projection::project_messages_batch_with_chunk(
                            tx,
                            &pks,
                            &IndexedChains::AllIndexed,
                            chunk,
                        )
                        .await
                    })
                })
                .await
                .unwrap();

            let mut stats_msgs: Vec<(i32, i64, i64, i64)> = stats_messages::Entity::find()
                .filter(stats_messages::Column::BridgeId.eq(1i32))
                .all(db)
                .await
                .unwrap()
                .into_iter()
                .map(|r| {
                    (
                        r.bridge_id,
                        r.src_chain_id,
                        r.dst_chain_id,
                        r.messages_count,
                    )
                })
                .collect();
            stats_msgs.sort();

            let mut stats_days: Vec<(NaiveDate, i32, i64, i64, i64)> =
                stats_messages_days::Entity::find()
                    .filter(stats_messages_days::Column::BridgeId.eq(1i32))
                    .all(db)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|r| {
                        (
                            r.date,
                            r.bridge_id,
                            r.src_chain_id,
                            r.dst_chain_id,
                            r.messages_count,
                        )
                    })
                    .collect();
            stats_days.sort();

            let mut processed: Vec<(i64, i16)> = crosschain_messages::Entity::find()
                .filter(crosschain_messages::Column::Id.is_in(ids.clone()))
                .all(db)
                .await
                .unwrap()
                .into_iter()
                .map(|m| (m.id, m.stats_processed))
                .collect();
            processed.sort();

            (stats_msgs, stats_days, processed, result)
        }

        let chunked = run_fixture("stats_projection_messages_chunked_matches_unchunked_a", 3).await;
        let unchunked = run_fixture(
            "stats_projection_messages_chunked_matches_unchunked_b",
            usize::MAX,
        )
        .await;

        assert_eq!(chunked, unchunked);
        assert_eq!(chunked.3, 7, "all seven eligible messages were counted");
        assert!(
            chunked.2.iter().all(|(_, sp)| *sp == 1),
            "every seeded message must be marked processed, including via the chunked mark-update"
        );
        // Two edges (1->100, 100->1), each split across two days.
        assert_eq!(chunked.0.len(), 2);
        assert_eq!(chunked.1.len(), 4);
    }

    // Test 4 (the R2 guard — chunk-boundary equivalence for
    // `project_transfers_batch_with_chunk`): the fixture includes a transitive
    // asset merge whose participants straddle the chunk-1/chunk-3 boundary at
    // `chunk = 3` (mirrors `test_merge_transitive_within_one_batch`'s proven
    // merge shape). If a future change chunks the function body instead of
    // only its load, the cross-chunk merge stops being remapped and this
    // equivalence diverges. Asserts database state only — no Prometheus
    // counter deltas, per `.memory-bank/rules/testing.md`.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_transfers_batch_chunked_matches_unchunked() {
        type TransfersState = (
            Vec<(i32, i64, i64, i64, i64, i64, BigDecimal)>, // stats_asset_edges
            Vec<(i64, i16, Option<i64>, Option<i64>)>,       // (id, stats_processed, src, dst)
            usize,                                           // return value
        );

        async fn run_fixture(db_name: &str, chunk: usize) -> TransfersState {
            let _db = init_db(db_name).await;
            let conn = _db.client();
            let db = conn.as_ref();
            seed_minimal_bridge(db).await;
            chains::Entity::insert_many([801, 802, 803, 804, 805].map(|id| chains::ActiveModel {
                id: Set(id),
                name: Set(format!("chain{id}")),
                ..Default::default()
            }))
            .exec(db)
            .await
            .unwrap();

            let addr_x = [0x91u8; 20].to_vec();
            let addr_y = [0x92u8; 20].to_vec();
            let addr_p = [0x93u8; 20].to_vec();
            let addr_q = [0x94u8; 20].to_vec();
            let tok_a = [0x95u8; 20].to_vec();
            let tok_b = [0x96u8; 20].to_vec();
            let tok_c1 = [0x97u8; 20].to_vec();
            let tok_c2 = [0x98u8; 20].to_vec();
            let tok_c3 = [0x99u8; 20].to_vec();

            // Pre-existing single/multi-chain asset components, exactly the
            // `test_merge_transitive_within_one_batch` shape: `a` (1 chain) and
            // `b` (1 chain) merge on a tie (lower id wins), then the winner
            // merges into `c` (3 chains, strictly bigger) — a transitive merge
            // where an early winner becomes a later loser.
            let a_id = stats_assets::Entity::insert(stats_assets::ActiveModel {
                ..Default::default()
            })
            .exec_with_returning(db)
            .await
            .unwrap()
            .id;
            stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(a_id),
                chain_id: Set(801),
                token_address: Set(tok_a.clone()),
                ..Default::default()
            })
            .exec(db)
            .await
            .unwrap();

            let b_id = stats_assets::Entity::insert(stats_assets::ActiveModel {
                ..Default::default()
            })
            .exec_with_returning(db)
            .await
            .unwrap()
            .id;
            stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(b_id),
                chain_id: Set(802),
                token_address: Set(tok_b.clone()),
                ..Default::default()
            })
            .exec(db)
            .await
            .unwrap();

            let c_id = stats_assets::Entity::insert(stats_assets::ActiveModel {
                ..Default::default()
            })
            .exec_with_returning(db)
            .await
            .unwrap()
            .id;
            stats_asset_tokens::Entity::insert_many([
                stats_asset_tokens::ActiveModel {
                    stats_asset_id: Set(c_id),
                    chain_id: Set(803),
                    token_address: Set(tok_c1.clone()),
                    ..Default::default()
                },
                stats_asset_tokens::ActiveModel {
                    stats_asset_id: Set(c_id),
                    chain_id: Set(804),
                    token_address: Set(tok_c2.clone()),
                    ..Default::default()
                },
                stats_asset_tokens::ActiveModel {
                    stats_asset_id: Set(c_id),
                    chain_id: Set(805),
                    token_address: Set(tok_c3.clone()),
                    ..Default::default()
                },
            ])
            .exec(db)
            .await
            .unwrap();
            assert!(a_id < b_id && b_id < c_id);

            // Nine transfers across three chunks of three (chunk = 3): two
            // filler edges on the seeded chain pair (M: 1<->100 via addr_x/
            // addr_y, N: 1<->100 via addr_p/addr_q) padding the cohort and
            // giving multiple edges, plus the two merge transfers — the first
            // (chunk 1) merges `a`/`b`, the second (chunk 3) merges the
            // chunk-1 winner into `c`.
            let ids = [
                95101i64, 95102, 95103, 95104, 95105, 95106, 95107, 95108, 95109,
            ];
            for id in ids {
                crosschain_messages::Entity::insert(completed_message(id, 1, 100))
                    .exec(db)
                    .await
                    .unwrap();
            }

            let filler =
                |id: i64, addr_src: Vec<u8>, addr_dst: Vec<u8>| crosschain_transfers::ActiveModel {
                    id: Set(id),
                    message_id: Set(id),
                    bridge_id: Set(1),
                    index: Set(0),
                    token_src_chain_id: Set(1),
                    token_dst_chain_id: Set(100),
                    src_amount: Set(Some(BigDecimal::from(10u64))),
                    dst_amount: Set(Some(BigDecimal::from(1u64))),
                    token_src_address: Set(Some(addr_src)),
                    token_dst_address: Set(Some(addr_dst)),
                    asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                    ..Default::default()
                };

            crosschain_transfers::Entity::insert(filler(ids[0], addr_x.clone(), addr_y.clone()))
                .exec(db)
                .await
                .unwrap();
            crosschain_transfers::Entity::insert(transfer_active_model(
                ids[1],
                ids[1],
                1,
                801,
                802,
                Some(tok_a.clone()),
                Some(tok_b.clone()),
            ))
            .exec(db)
            .await
            .unwrap();
            crosschain_transfers::Entity::insert(filler(ids[2], addr_x.clone(), addr_y.clone()))
                .exec(db)
                .await
                .unwrap();
            crosschain_transfers::Entity::insert(filler(ids[3], addr_p.clone(), addr_q.clone()))
                .exec(db)
                .await
                .unwrap();
            crosschain_transfers::Entity::insert(filler(ids[4], addr_p.clone(), addr_q.clone()))
                .exec(db)
                .await
                .unwrap();
            crosschain_transfers::Entity::insert(filler(ids[5], addr_p.clone(), addr_q.clone()))
                .exec(db)
                .await
                .unwrap();
            crosschain_transfers::Entity::insert(transfer_active_model(
                ids[6],
                ids[6],
                1,
                802,
                803,
                Some(tok_b.clone()),
                Some(tok_c1.clone()),
            ))
            .exec(db)
            .await
            .unwrap();
            crosschain_transfers::Entity::insert(filler(ids[7], addr_x.clone(), addr_y.clone()))
                .exec(db)
                .await
                .unwrap();
            crosschain_transfers::Entity::insert(filler(ids[8], addr_p.clone(), addr_q.clone()))
                .exec(db)
                .await
                .unwrap();

            let id_vec: Vec<i64> = ids.to_vec();
            let result = db
                .transaction(|tx| {
                    let id_vec = id_vec.clone();
                    Box::pin(async move {
                        crate::stats::projection::project_transfers_batch_with_chunk(
                            tx,
                            &id_vec,
                            &IndexedChains::AllIndexed,
                            chunk,
                        )
                        .await
                    })
                })
                .await
                .unwrap();

            let mut edges: Vec<(i32, i64, i64, i64, i64, i64, BigDecimal)> =
                stats_asset_edges::Entity::find()
                    .all(db)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|e| {
                        (
                            e.bridge_id,
                            e.src_chain_id,
                            e.dst_chain_id,
                            e.src_stats_asset_id,
                            e.dst_stats_asset_id,
                            e.transfers_count,
                            e.cumulative_amount,
                        )
                    })
                    .collect();
            edges.sort_by_key(|e| (e.0, e.1, e.2, e.3, e.4));

            let mut transfers: Vec<(i64, i16, Option<i64>, Option<i64>)> =
                crosschain_transfers::Entity::find()
                    .filter(crosschain_transfers::Column::Id.is_in(id_vec.clone()))
                    .all(db)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|t| {
                        (
                            t.id,
                            t.stats_processed,
                            t.src_stats_asset_id,
                            t.dst_stats_asset_id,
                        )
                    })
                    .collect();
            transfers.sort_by_key(|t| t.0);

            (edges, transfers, result)
        }

        let chunked =
            run_fixture("stats_projection_transfers_chunked_matches_unchunked_a", 3).await;
        let unchunked = run_fixture(
            "stats_projection_transfers_chunked_matches_unchunked_b",
            usize::MAX,
        )
        .await;

        assert_eq!(chunked, unchunked);
        assert_eq!(chunked.2, 9, "all nine transfers were newly counted");
        assert!(
            chunked.1.iter().all(|(_, sp, ..)| *sp == 1),
            "every transfer must be marked processed"
        );

        // The merged component (transfers 2 and 7) converges on one final
        // stats_asset_id, distinct from the two filler edges' assets.
        let merged_asset = chunked.1[1].2.expect("transfer 2 must have a src asset");
        assert_eq!(chunked.1[1].3, Some(merged_asset));
        assert_eq!(chunked.1[6].2, Some(merged_asset));
        assert_eq!(chunked.1[6].3, Some(merged_asset));
        // Exactly 4 stats_asset_edges rows: filler edge M, filler edge N, and
        // the two merge-transfer edges (801<->802, 802<->803), both on the
        // same final merged asset.
        assert_eq!(chunked.0.len(), 4);
        let merge_edges: Vec<_> = chunked
            .0
            .iter()
            .filter(|(_, _, _, src, dst, ..)| *src == merged_asset && *dst == merged_asset)
            .collect();
        assert_eq!(merge_edges.len(), 2);
    }

    // task Decision 7: a `decimals` mismatch on the non-merge counting path is
    // still anomalous (warned + metric-tracked), but must no longer abort the
    // shared maintenance transaction — that would roll back cursor writes
    // every cycle from one bad pair of edge rows. Supersedes the old
    // `stats_projection_rejects_conflicting_edge_decimals`, which pinned the
    // now-removed abort behaviour.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_decimals_conflict_on_counting_path_skips_transfer_without_aborting() {
        let _db =
            init_db("test_decimals_conflict_on_counting_path_skips_transfer_without_aborting")
                .await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let addr_a = [0xd1u8; 20].to_vec();
        let addr_b = [0xd2u8; 20].to_vec();

        let aid = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid),
            chain_id: Set(1),
            token_address: Set(addr_a.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid),
            chain_id: Set(100),
            token_address: Set(addr_b.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        tokens::Entity::insert(tokens::ActiveModel {
            chain_id: Set(1),
            address: Set(addr_a.clone()),
            decimals: Set(Some(18)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        stats_asset_edges::Entity::insert(stats_asset_edges::ActiveModel {
            src_stats_asset_id: Set(aid),
            dst_stats_asset_id: Set(aid),
            bridge_id: Set(1),
            src_chain_id: Set(1),
            dst_chain_id: Set(100),
            transfers_count: Set(3),
            cumulative_amount: Set(BigDecimal::from(300u64)),
            decimals: Set(Some(17)),
            amount_side: Set(EdgeAmountSide::Source),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert(completed_message(92023, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92023),
            message_id: Set(92023),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(1u64))),
            dst_amount: Set(Some(BigDecimal::from(1u64))),
            token_src_address: Set(Some(addr_a.clone())),
            token_dst_address: Set(Some(addr_b.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        // The transaction also carries a cursor-like write, mirroring the
        // shared maintenance transaction's cursor upserts: it must survive the
        // skip, proving this is no longer a poison pill.
        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92023i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92023i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                indexer_checkpoints::Entity::insert(indexer_checkpoints::ActiveModel {
                    bridge_id: Set(1),
                    chain_id: Set(1),
                    catchup_min_cursor: Set(0),
                    catchup_max_cursor: Set(42),
                    finality_cursor: Set(0),
                    realtime_cursor: Set(42),
                    ..Default::default()
                })
                .exec(tx)
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .expect("decimals conflict must not abort the transaction");

        // The `STATS_EDGE_DECIMALS_CONFLICT_TOTAL` metric is deliberately not
        // asserted here: it is a process-wide `lazy_static` counter shared by
        // every test in this binary, so a before/after delta on it is not
        // test-isolated under `cargo test`'s default parallelism (this test
        // used to race with `test_decimals_conflict_links_asset_but_mapping_conflict_leaves_it_null`,
        // which drives the same code path concurrently). The behavioural
        // contract this test exists to pin — skip, not abort, keep
        // `stats_asset_id`, leave the edge untouched, survive alongside the
        // cursor write — is fully covered by the DB-state assertions below.
        // Coverage for the metric-emission *decision* itself lives in
        // `edge_transfer_amount_for_side_tests` in `stats/projection.rs`,
        // which unit-tests the decision function directly without touching
        // the shared counter.
        let t = crosschain_transfers::Entity::find_by_id(92023i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            t.stats_processed, 1,
            "transfer must be marked processed despite the conflict"
        );
        assert_eq!(
            t.src_stats_asset_id,
            Some(aid),
            "decimals-conflict-skipped transfer still links its unambiguously resolved asset \
             (unlike a genuine mapping conflict, identity was already known here — only the \
             amount could not be safely counted)"
        );
        assert_eq!(
            t.dst_stats_asset_id,
            Some(aid),
            "decimals-conflict-skipped transfer still links its unambiguously resolved asset \
             (unlike a genuine mapping conflict, identity was already known here — only the \
             amount could not be safely counted)"
        );

        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.transfers_count, 3, "edge aggregate must be unchanged");
        assert_eq!(edge.cumulative_amount, BigDecimal::from(300u64));
        assert_eq!(edge.decimals, Some(17));

        let cursor = indexer_checkpoints::Entity::find_by_id((1i32, 1i64))
            .one(db)
            .await
            .unwrap();
        assert!(
            cursor.is_some(),
            "the cursor write inside the same transaction must survive (no poison pill)"
        );
    }

    // Contrasts the two counting-path skip kinds in one batch so a future
    // change cannot collapse `stats_asset_id` back to the same shape for both
    // (ADR-004 Decision 3: counting and identity are separate concerns).
    //
    // - A decimals conflict fires *after* `ensure_asset_for_transfer` already
    //   resolved this exact transfer's asset unambiguously — only the amount
    //   could not be safely folded into the edge, so `stats_asset_id` is
    //   still linked.
    // - A mapping conflict (here: two different tokens of one chain trying to
    //   link to a fresh asset) means identity itself is unresolved — there is
    //   no asset id to write, so `stats_asset_id` stays NULL.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_decimals_conflict_links_asset_but_mapping_conflict_leaves_it_null() {
        let _db =
            init_db("test_decimals_conflict_links_asset_but_mapping_conflict_leaves_it_null").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        // --- Transfer A: decimals conflict. Identity is unambiguous (both
        // endpoints already map to `aid`); only the edge's stored decimals
        // disagree with the incoming source decimals.
        let addr_a = [0xe1u8; 20].to_vec();
        let addr_b = [0xe2u8; 20].to_vec();
        let aid = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid),
            chain_id: Set(1),
            token_address: Set(addr_a.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid),
            chain_id: Set(100),
            token_address: Set(addr_b.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        tokens::Entity::insert(tokens::ActiveModel {
            chain_id: Set(1),
            address: Set(addr_a.clone()),
            decimals: Set(Some(18)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        stats_asset_edges::Entity::insert(stats_asset_edges::ActiveModel {
            src_stats_asset_id: Set(aid),
            dst_stats_asset_id: Set(aid),
            bridge_id: Set(1),
            src_chain_id: Set(1),
            dst_chain_id: Set(100),
            transfers_count: Set(3),
            cumulative_amount: Set(BigDecimal::from(300u64)),
            decimals: Set(Some(17)),
            amount_side: Set(EdgeAmountSide::Source),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        crosschain_messages::Entity::insert(completed_message(99010, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            99010,
            99010,
            1,
            1,
            100,
            Some(addr_a.clone()),
            Some(addr_b.clone()),
        ))
        .exec(db)
        .await
        .unwrap();

        // --- Transfer B: mapping conflict. Both endpoints are unmapped and
        // land on the same chain with two different addresses — a fresh
        // asset can hold at most one token per chain, so identity cannot be
        // resolved at all.
        let addr_c = [0xe3u8; 20].to_vec();
        let addr_d = [0xe4u8; 20].to_vec();
        crosschain_messages::Entity::insert(completed_message(99011, 1, 1))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            99011,
            99011,
            1,
            1,
            1,
            Some(addr_c.clone()),
            Some(addr_d.clone()),
        ))
        .exec(db)
        .await
        .unwrap();

        let processed = db
            .transaction(|tx| {
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(
                        tx,
                        &[99010i64, 99011i64],
                        &IndexedChains::AllIndexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(processed, 2, "both skipped transfers count as handled");

        let decimals_conflict_transfer = crosschain_transfers::Entity::find_by_id(99010i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decimals_conflict_transfer.stats_processed, 1);
        assert_eq!(
            decimals_conflict_transfer.src_stats_asset_id,
            Some(aid),
            "decimals conflict: identity was already known, so the asset stays linked"
        );
        assert_eq!(
            decimals_conflict_transfer.dst_stats_asset_id,
            Some(aid),
            "decimals conflict: identity was already known, so the asset stays linked"
        );

        let mapping_conflict_transfer = crosschain_transfers::Entity::find_by_id(99011i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping_conflict_transfer.stats_processed, 1);
        assert!(
            mapping_conflict_transfer.src_stats_asset_id.is_none(),
            "mapping conflict: identity is genuinely unresolved, so there is no asset to link"
        );
        assert!(
            mapping_conflict_transfer.dst_stats_asset_id.is_none(),
            "mapping conflict: identity is genuinely unresolved, so there is no asset to link"
        );
    }

    // A transfer whose two endpoints are already mapped to *different* stats
    // assets is no longer an unresolvable conflict (coding-task-4b): asset
    // identity is a union-find problem, and the two components are merged
    // (weighted union: more linked tokens wins, ties go to the lower id).
    // Supersedes the old `stats_projection_skips_transfer_with_conflicting_asset_mappings`,
    // which pinned the now-removed warn-and-skip behaviour.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_winner_is_larger_component_ties_to_lower_id() {
        let _db = init_db("test_merge_winner_is_larger_component_ties_to_lower_id").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many((501..=506).map(|id| chains::ActiveModel {
            id: Set(id),
            name: Set(format!("chain{id}")),
            ..Default::default()
        }))
        .exec(db)
        .await
        .unwrap();

        // --- Part 1: size beats id. The smaller (1-token) component is
        // created FIRST (lower id); the larger (3-token) component is created
        // SECOND (higher id). The larger one must still win.
        let addr_small = [0xf1u8; 20].to_vec();
        let addr_big1 = [0xf2u8; 20].to_vec();
        let addr_big2 = [0xf3u8; 20].to_vec();
        let addr_big3 = [0xf4u8; 20].to_vec();

        let aid_small = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid_small),
            chain_id: Set(501),
            token_address: Set(addr_small.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        let aid_big = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        assert!(
            aid_big > aid_small,
            "the larger component must be created with the HIGHER id to prove size, not id, decides"
        );
        stats_asset_tokens::Entity::insert_many([
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(aid_big),
                chain_id: Set(502),
                token_address: Set(addr_big1.clone()),
                ..Default::default()
            },
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(aid_big),
                chain_id: Set(503),
                token_address: Set(addr_big2.clone()),
                ..Default::default()
            },
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(aid_big),
                chain_id: Set(504),
                token_address: Set(addr_big3.clone()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert(completed_message(92024, 501, 502))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92024),
            message_id: Set(92024),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(501),
            token_dst_chain_id: Set(502),
            src_amount: Set(Some(BigDecimal::from(1u64))),
            dst_amount: Set(Some(BigDecimal::from(1u64))),
            token_src_address: Set(Some(addr_small.clone())),
            token_dst_address: Set(Some(addr_big1.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92024i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92024i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        assert!(
            stats_assets::Entity::find_by_id(aid_small)
                .one(db)
                .await
                .unwrap()
                .is_none(),
            "the smaller component must be the loser and be deleted"
        );
        assert!(
            stats_assets::Entity::find_by_id(aid_big)
                .one(db)
                .await
                .unwrap()
                .is_some(),
            "the larger component must survive as the winner"
        );
        let t = crosschain_transfers::Entity::find_by_id(92024i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.src_stats_asset_id, Some(aid_big));
        assert_eq!(t.dst_stats_asset_id, Some(aid_big));

        // --- Part 2: an exact tie (1 token each) breaks to the lower id.
        let addr_c = [0xf5u8; 20].to_vec();
        let addr_d = [0xf6u8; 20].to_vec();

        let aid_c = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid_c),
            chain_id: Set(505),
            token_address: Set(addr_c.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        let aid_d = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        assert!(aid_d > aid_c);
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid_d),
            chain_id: Set(506),
            token_address: Set(addr_d.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert(completed_message(92025, 505, 506))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92025),
            message_id: Set(92025),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(505),
            token_dst_chain_id: Set(506),
            src_amount: Set(Some(BigDecimal::from(1u64))),
            dst_amount: Set(Some(BigDecimal::from(1u64))),
            token_src_address: Set(Some(addr_c.clone())),
            token_dst_address: Set(Some(addr_d.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92025i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92025i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        assert!(
            stats_assets::Entity::find_by_id(aid_d)
                .one(db)
                .await
                .unwrap()
                .is_none(),
            "on a tie the higher id must be the loser"
        );
        let t2 = crosschain_transfers::Entity::find_by_id(92025i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            t2.src_stats_asset_id,
            Some(aid_c),
            "on a tie the lower id must win"
        );
        assert_eq!(
            t2.dst_stats_asset_id,
            Some(aid_c),
            "on a tie the lower id must win"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_enrichment_projection_fills_stats_asset_metadata_from_tokens() {
        let _db = init_db("stats_enrichment_projection_metadata").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let addr_a = [0x71u8; 20].to_vec();
        let addr_b = [0x72u8; 20].to_vec();

        tokens::Entity::insert(tokens::ActiveModel {
            chain_id: Set(1),
            address: Set(addr_a.clone()),
            name: Set(Some("SrcGold".to_string())),
            symbol: Set(Some("SGOLD".to_string())),
            token_icon: Set(Some("https://src/icon.png".to_string())),
            decimals: Set(Some(9)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        tokens::Entity::insert(tokens::ActiveModel {
            chain_id: Set(100),
            address: Set(addr_b.clone()),
            name: Set(Some("OnlyDst".to_string())),
            symbol: Set(Some("ODST".to_string())),
            decimals: Set(Some(8)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert(completed_message(92050, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92050),
            message_id: Set(92050),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(1u64))),
            dst_amount: Set(Some(BigDecimal::from(1u64))),
            token_src_address: Set(Some(addr_a.clone())),
            token_dst_address: Set(Some(addr_b.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92050i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92050i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t = crosschain_transfers::Entity::find_by_id(92050i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 1);
        let aid = t.src_stats_asset_id.unwrap();
        let asset = stats_assets::Entity::find_by_id(aid)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(asset.name.as_deref(), Some("SrcGold"));
        assert_eq!(asset.symbol.as_deref(), Some("SGOLD"));
        assert_eq!(asset.icon_url.as_deref(), Some("https://src/icon.png"));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_enrichment_projection_succeeds_without_token_rows() {
        let _db = init_db("stats_enrichment_no_tokens").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(completed_message(92051, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92051),
            message_id: Set(92051),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(3u64))),
            dst_amount: Set(Some(BigDecimal::from(3u64))),
            token_src_address: Set(Some([0x81u8; 20].to_vec())),
            token_dst_address: Set(Some([0x82u8; 20].to_vec())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92051i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92051i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t = crosschain_transfers::Entity::find_by_id(92051i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 1);
        let asset = stats_assets::Entity::find_by_id(t.src_stats_asset_id.unwrap())
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert!(asset.name.as_ref().is_none_or(|s| s.is_empty()));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_enrichment_propagate_upsert_fills_asset_and_edge_decimals() {
        let _db = init_db("stats_enrichment_propagate_edge").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let ic = InterchainDatabase::new(_db.client());
        let addr_b = [0x91u8; 20].to_vec();

        let aid = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid),
            chain_id: Set(100),
            token_address: Set(addr_b.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        stats_asset_edges::Entity::insert(stats_asset_edges::ActiveModel {
            src_stats_asset_id: Set(aid),
            dst_stats_asset_id: Set(aid),
            bridge_id: Set(1),
            src_chain_id: Set(1),
            dst_chain_id: Set(100),
            transfers_count: Set(0),
            cumulative_amount: Set(BigDecimal::from(0u64)),
            decimals: Set(None),
            amount_side: Set(EdgeAmountSide::Destination),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        ic.upsert_token_info(tokens::ActiveModel {
            chain_id: Set(100),
            address: Set(addr_b.clone()),
            name: Set(Some("Bridged".to_string())),
            symbol: Set(Some("BRG".to_string())),
            decimals: Set(Some(12)),
            token_icon: Set(None),
            ..Default::default()
        })
        .await
        .unwrap();

        let token = tokens::Entity::find()
            .filter(tokens::Column::ChainId.eq(100i64))
            .filter(tokens::Column::Address.eq(addr_b.clone()))
            .one(db)
            .await
            .unwrap()
            .unwrap();

        ic.propagate_token_info_to_stats_tables(100, &addr_b, &token)
            .await
            .unwrap();

        let asset = stats_assets::Entity::find_by_id(aid)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(asset.name.as_deref(), Some("Bridged"));
        assert_eq!(asset.symbol.as_deref(), Some("BRG"));

        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.decimals, Some(12));
    }

    /// ADR-011 finding 4: with two asset columns, the asset column and the
    /// chain column must be paired **by side**. Propagating a token's
    /// decimals onto a cross-asset edge must only fill the side that token
    /// actually belongs to.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_enrichment_propagate_fills_only_the_correct_side_of_a_conversion_edge() {
        let _db = init_db("stats_enrichment_conversion_edge_sides").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let ic = InterchainDatabase::new(_db.client());

        let addr_src = [0xb0u8; 20].to_vec(); // chain 1, e.g. DAI
        let addr_dst = [0xb1u8; 20].to_vec(); // chain 100, e.g. native xDAI

        let asset_src = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        let asset_dst = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        assert_ne!(
            asset_src, asset_dst,
            "a conversion's two sides are two different assets"
        );

        stats_asset_tokens::Entity::insert_many([
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(asset_src),
                chain_id: Set(1),
                token_address: Set(addr_src.clone()),
                ..Default::default()
            },
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(asset_dst),
                chain_id: Set(100),
                token_address: Set(addr_dst.clone()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        // A cross-asset edge whose amount_side is Source (chain 1 / asset_src).
        stats_asset_edges::Entity::insert(stats_asset_edges::ActiveModel {
            src_stats_asset_id: Set(asset_src),
            dst_stats_asset_id: Set(asset_dst),
            bridge_id: Set(1),
            src_chain_id: Set(1),
            dst_chain_id: Set(100),
            transfers_count: Set(1),
            cumulative_amount: Set(BigDecimal::from(1_000u64)),
            decimals: Set(None),
            amount_side: Set(EdgeAmountSide::Source),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        // Propagate the DESTINATION token's decimals first: must NOT fill
        // the Source-sided edge, even though it touches the same edge row.
        ic.upsert_token_info(tokens::ActiveModel {
            chain_id: Set(100),
            address: Set(addr_dst.clone()),
            name: Set(Some("xDai".to_string())),
            symbol: Set(Some("xDAI".to_string())),
            decimals: Set(Some(18)),
            token_icon: Set(None),
            ..Default::default()
        })
        .await
        .unwrap();
        let dst_token = tokens::Entity::find()
            .filter(tokens::Column::ChainId.eq(100i64))
            .filter(tokens::Column::Address.eq(addr_dst.clone()))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        ic.propagate_token_info_to_stats_tables(100, &addr_dst, &dst_token)
            .await
            .unwrap();

        let edge_after_dst =
            stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, asset_src, asset_dst))
                .one(db)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            edge_after_dst.decimals, None,
            "the destination token's decimals must not fill a Source-sided edge"
        );

        // Now propagate the SOURCE token's decimals: this must fill it.
        ic.upsert_token_info(tokens::ActiveModel {
            chain_id: Set(1),
            address: Set(addr_src.clone()),
            name: Set(Some("Dai".to_string())),
            symbol: Set(Some("DAI".to_string())),
            decimals: Set(Some(18)),
            token_icon: Set(None),
            ..Default::default()
        })
        .await
        .unwrap();
        let src_token = tokens::Entity::find()
            .filter(tokens::Column::ChainId.eq(1i64))
            .filter(tokens::Column::Address.eq(addr_src.clone()))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        ic.propagate_token_info_to_stats_tables(1, &addr_src, &src_token)
            .await
            .unwrap();

        let edge_after_src =
            stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, asset_src, asset_dst))
                .one(db)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            edge_after_src.decimals,
            Some(18),
            "the source token's decimals must fill a Source-sided edge"
        );

        // Metadata propagation also lands on the correct asset only.
        let src_asset_row = stats_assets::Entity::find_by_id(asset_src)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(src_asset_row.symbol.as_deref(), Some("DAI"));
        let dst_asset_row = stats_assets::Entity::find_by_id(asset_dst)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dst_asset_row.symbol.as_deref(), Some("xDAI"));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_enrichment_propagate_skips_unrelated_destination_edge() {
        let _db = init_db("stats_enrichment_unrelated_edge").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert(chains::ActiveModel {
            id: Set(200),
            name: Set("C".into()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        let ic = InterchainDatabase::new(_db.client());
        let addr_b = [0xa1u8; 20].to_vec();

        let aid = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid),
            chain_id: Set(100),
            token_address: Set(addr_b.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        stats_asset_edges::Entity::insert(stats_asset_edges::ActiveModel {
            src_stats_asset_id: Set(aid),
            dst_stats_asset_id: Set(aid),
            bridge_id: Set(1),
            src_chain_id: Set(1),
            dst_chain_id: Set(200i64),
            transfers_count: Set(0),
            cumulative_amount: Set(BigDecimal::from(0u64)),
            decimals: Set(None),
            amount_side: Set(EdgeAmountSide::Destination),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        ic.upsert_token_info(tokens::ActiveModel {
            chain_id: Set(100),
            address: Set(addr_b.clone()),
            name: Set(Some("T".to_string())),
            symbol: Set(Some("T".to_string())),
            decimals: Set(Some(7)),
            token_icon: Set(None),
            ..Default::default()
        })
        .await
        .unwrap();

        let token = tokens::Entity::find()
            .filter(tokens::Column::ChainId.eq(100i64))
            .filter(tokens::Column::Address.eq(addr_b.clone()))
            .one(db)
            .await
            .unwrap()
            .unwrap();

        ic.propagate_token_info_to_stats_tables(100, &addr_b, &token)
            .await
            .unwrap();

        let edge = stats_asset_edges::Entity::find_by_id((1i64, 200i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert!(
            edge.decimals.is_none(),
            "dst chain 200 should not take decimals from token on chain 100"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_enrichment_propagate_does_not_overwrite_conflicting_decimals() {
        let _db = init_db("stats_enrichment_decimal_conflict").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let ic = InterchainDatabase::new(_db.client());
        let addr_b = [0xb1u8; 20].to_vec();

        let aid = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid),
            chain_id: Set(100),
            token_address: Set(addr_b.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        stats_asset_edges::Entity::insert(stats_asset_edges::ActiveModel {
            src_stats_asset_id: Set(aid),
            dst_stats_asset_id: Set(aid),
            bridge_id: Set(1),
            src_chain_id: Set(1),
            dst_chain_id: Set(100),
            transfers_count: Set(0),
            cumulative_amount: Set(BigDecimal::from(0u64)),
            decimals: Set(Some(5)),
            amount_side: Set(EdgeAmountSide::Destination),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        ic.upsert_token_info(tokens::ActiveModel {
            chain_id: Set(100),
            address: Set(addr_b.clone()),
            name: Set(None),
            symbol: Set(None),
            decimals: Set(Some(11)),
            token_icon: Set(None),
            ..Default::default()
        })
        .await
        .unwrap();

        let token = tokens::Entity::find()
            .filter(tokens::Column::ChainId.eq(100i64))
            .filter(tokens::Column::Address.eq(addr_b.clone()))
            .one(db)
            .await
            .unwrap()
            .unwrap();

        ic.propagate_token_info_to_stats_tables(100, &addr_b, &token)
            .await
            .unwrap();

        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.decimals, Some(5));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_enrichment_propagate_preserves_non_empty_asset_metadata() {
        let _db = init_db("stats_enrichment_keep_metadata").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let ic = InterchainDatabase::new(_db.client());
        let addr_b = [0xc1u8; 20].to_vec();

        let aid = stats_assets::Entity::insert(stats_assets::ActiveModel {
            name: Set(Some("ManualName".to_string())),
            symbol: Set(Some("MN".to_string())),
            icon_url: Set(Some("https://keep.ico".to_string())),
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid),
            chain_id: Set(100),
            token_address: Set(addr_b.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        ic.upsert_token_info(tokens::ActiveModel {
            chain_id: Set(100),
            address: Set(addr_b.clone()),
            name: Set(Some("TokenOther".to_string())),
            symbol: Set(Some("TO".to_string())),
            decimals: Set(Some(6)),
            token_icon: Set(Some("https://other.ico".to_string())),
            ..Default::default()
        })
        .await
        .unwrap();

        let token = tokens::Entity::find()
            .filter(tokens::Column::ChainId.eq(100i64))
            .filter(tokens::Column::Address.eq(addr_b.clone()))
            .one(db)
            .await
            .unwrap()
            .unwrap();

        ic.propagate_token_info_to_stats_tables(100, &addr_b, &token)
            .await
            .unwrap();

        let asset = stats_assets::Entity::find_by_id(aid)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(asset.name.as_deref(), Some("ManualName"));
        assert_eq!(asset.symbol.as_deref(), Some("MN"));
        assert_eq!(asset.icon_url.as_deref(), Some("https://keep.ico"));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_transfer_idempotent() {
        let _db = init_db("stats_projection_transfer_idempotent").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(completed_message(92004, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92004),
            message_id: Set(92004),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(100u64))),
            dst_amount: Set(Some(BigDecimal::from(100u64))),
            token_src_address: Set(Some([0x33u8; 20].to_vec())),
            token_dst_address: Set(Some([0x44u8; 20].to_vec())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        for _ in 0..2 {
            db.transaction(|tx| {
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(
                        tx,
                        &[(92004i64, 1i32)],
                        &IndexedChains::AllIndexed,
                    )
                    .await?;
                    crate::stats::projection::project_transfers_batch(
                        tx,
                        &[92004i64],
                        &IndexedChains::AllIndexed,
                    )
                    .await?;
                    Ok::<(), sea_orm::DbErr>(())
                })
            })
            .await
            .unwrap();
        }
        let t = crosschain_transfers::Entity::find_by_id(92004i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let aid = t.src_stats_asset_id.unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.transfers_count, 1);
        assert_eq!(edge.cumulative_amount, BigDecimal::from(100u64));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_backfill_matches_inline_projection() {
        let _db = init_db("stats_backfill_matches_inline_projection").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(completed_message(92005, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92005),
            message_id: Set(92005),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(42u64))),
            dst_amount: Set(Some(BigDecimal::from(42u64))),
            token_src_address: Set(Some([0x55u8; 20].to_vec())),
            token_dst_address: Set(Some([0x66u8; 20].to_vec())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        let ic = InterchainDatabase::new(_db.client());
        let r = ic
            .backfill_stats_projection_round(&IndexedChains::AllIndexed, i64::MIN, 50, i64::MIN, 50)
            .await
            .unwrap();
        assert!(r.messages_processed >= 1);
        assert!(r.transfers_processed >= 1);

        let m = crosschain_messages::Entity::find_by_id((92005i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m.stats_processed, 1);
        let t = crosschain_transfers::Entity::find_by_id(92005i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 1);
        assert!(t.src_stats_asset_id.is_some());
        assert!(t.dst_stats_asset_id.is_some());

        let r2 = ic
            .backfill_stats_projection_round(&IndexedChains::AllIndexed, i64::MIN, 50, i64::MIN, 50)
            .await
            .unwrap();
        assert_eq!(r2.messages_processed, 0);
        assert_eq!(r2.transfers_processed, 0);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_backfill_until_idle_empty_succeeds() {
        let _db = init_db("stats_backfill_until_idle_empty_succeeds").await;
        let ic = InterchainDatabase::new(_db.client());
        ic.backfill_stats_until_idle(&IndexedChains::AllIndexed)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_backfill_until_idle_drains_pending() {
        let _db = init_db("stats_backfill_until_idle_drains_pending").await;
        let ic = InterchainDatabase::new(_db.client());
        let db = ic.db.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(completed_message(92008, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92008),
            message_id: Set(92008),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(7u64))),
            dst_amount: Set(Some(BigDecimal::from(7u64))),
            token_src_address: Set(Some([0x77u8; 20].to_vec())),
            token_dst_address: Set(Some([0x88u8; 20].to_vec())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        ic.backfill_stats_until_idle(&IndexedChains::AllIndexed)
            .await
            .unwrap();

        let m = crosschain_messages::Entity::find_by_id((92008i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m.stats_processed, 1);
        let t = crosschain_transfers::Entity::find_by_id(92008i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 1);
        let row = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.messages_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_rollback_does_not_increment_marker() {
        let _db = init_db("stats_projection_rollback_does_not_increment_marker").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(completed_message(92006, 1, 100))
            .exec(db)
            .await
            .unwrap();

        let res = db
            .transaction(|tx| {
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(
                        tx,
                        &[(92006i64, 1i32)],
                        &IndexedChains::AllIndexed,
                    )
                    .await?;
                    Err::<(), sea_orm::DbErr>(sea_orm::DbErr::Custom("forced abort".into()))
                })
            })
            .await;
        assert!(res.is_err());

        let m = crosschain_messages::Entity::find_by_id((92006i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m.stats_processed, 0);
        assert!(
            stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
                .one(db)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_asset_delete_cascades() {
        let _db = init_db("stats_asset_delete_cascades").await;
        fill_mock_interchain_database(&_db).await;
        let interchain_db = InterchainDatabase::new(_db.client());
        // mock has chains 1 (Ethereum) and 100 (Gnosis)
        let asset = interchain_db
            .create_stats_asset(Some("Del".to_string()), None, None)
            .await
            .unwrap();
        interchain_db
            .link_token_to_stats_asset(asset.id, 1, vec![0xdd; 20])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_asset_edge(
                asset.id,
                asset.id,
                1,
                1,
                100,
                BigDecimal::from(1u64),
                EdgeAmountSide::Source,
                None,
            )
            .await
            .unwrap();
        let transfer_id = 1i64;
        interchain_db
            .assign_transfer_stats_asset(transfer_id, Some(asset.id), Some(asset.id))
            .await
            .unwrap();

        stats_assets::Entity::delete_by_id(asset.id)
            .exec(interchain_db.db.as_ref())
            .await
            .unwrap();

        assert!(
            stats_asset_tokens::Entity::find()
                .filter(stats_asset_tokens::Column::StatsAssetId.eq(asset.id))
                .one(interchain_db.db.as_ref())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, asset.id, asset.id))
                .one(interchain_db.db.as_ref())
                .await
                .unwrap()
                .is_none()
        );
        let t = crosschain_transfers::Entity::find_by_id(transfer_id)
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.src_stats_asset_id, None);
        assert_eq!(t.dst_stats_asset_id, None);
    }

    // --- stats_messages: directional chain-to-chain message counts ---

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_messages_insert_first_row() {
        let _db = init_db("stats_messages_insert_first_row").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("C1".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("C2".to_string()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 1)
            .await
            .unwrap();

        let row = interchain_db
            .get_stats_messages_row(1, 1, 2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.src_chain_id, 1);
        assert_eq!(row.dst_chain_id, 2);
        assert_eq!(row.messages_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_messages_upsert_increments_count() {
        let _db = init_db("stats_messages_upsert_increments_count").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(10),
                    name: Set("A".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(20),
                    name: Set("B".to_string()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        interchain_db
            .create_or_update_stats_messages(1, 10, 20, 1)
            .await
            .unwrap();
        let r1 = interchain_db
            .get_stats_messages_row(1, 10, 20)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r1.messages_count, 1);

        interchain_db
            .create_or_update_stats_messages(1, 10, 20, 1)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 10, 20, 1)
            .await
            .unwrap();
        let r2 = interchain_db
            .get_stats_messages_row(1, 10, 20)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r2.messages_count, 3);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_messages_reversed_direction_separate_row() {
        let _db = init_db("stats_messages_reversed_direction_separate_row").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(100),
                    name: Set("X".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(200),
                    name: Set("Y".to_string()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        interchain_db
            .create_or_update_stats_messages(1, 100, 200, 1)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 200, 100, 1)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 200, 100, 1)
            .await
            .unwrap();

        let ab = interchain_db
            .get_stats_messages_row(1, 100, 200)
            .await
            .unwrap()
            .unwrap();
        let ba = interchain_db
            .get_stats_messages_row(1, 200, 100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ab.messages_count, 1);
        assert_eq!(ba.messages_count, 2);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_messages_chain_delete_cascades() {
        let _db = init_db("stats_messages_chain_delete_cascades").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("C1".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("C2".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C3".to_string()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 1)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 2, 1, 1)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 3, 1)
            .await
            .unwrap();

        chains::Entity::delete_by_id(2)
            .exec(interchain_db.db.as_ref())
            .await
            .unwrap();

        assert!(
            interchain_db
                .get_stats_messages_row(1, 1, 2)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            interchain_db
                .get_stats_messages_row(1, 2, 1)
                .await
                .unwrap()
                .is_none()
        );
        let row_1_3 = interchain_db
            .get_stats_messages_row(1, 1, 3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_1_3.messages_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_messages_migration_and_db_layer() {
        let _db = init_db("stats_messages_migration_and_db_layer").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("Chain1".to_string()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("Chain2".to_string()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 1)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 1)
            .await
            .unwrap();

        let row = stats_messages::Entity::find_by_id((1i64, 2i64, 1i32))
            .one(interchain_db.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.src_chain_id, 1);
        assert_eq!(row.dst_chain_id, 2);
        assert_eq!(row.messages_count, 2);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_outgoing_all_time_reads_stats_messages() {
        let _db = init_db("message_paths_outgoing_all_time").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 5)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 3, 2)
            .await
            .unwrap();
        stats_messages_days::Entity::insert(stats_messages_days::ActiveModel {
            bridge_id: Set(1),
            date: Set(NaiveDate::from_ymd_opt(2026, 3, 7).unwrap()),
            src_chain_id: Set(1),
            dst_chain_id: Set(2),
            messages_count: Set(999),
            ..Default::default()
        })
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let rows = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, false, None, None)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 2,
                    messages_count: 5
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 3,
                    messages_count: 2
                },
            ]
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_incoming_all_time_reads_stats_messages() {
        let _db = init_db("message_paths_incoming_all_time").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 3, 4)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 2, 3, 6)
            .await
            .unwrap();

        let rows = interchain_db
            .get_incoming_message_paths(3, None, None, None, None, false, None, None)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 2,
                    dst_chain_id: 3,
                    messages_count: 6
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 3,
                    messages_count: 4
                },
            ]
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_include_zero_outgoing_all_time_expands_known_chains() {
        let _db = init_db("message_paths_include_zero_outgoing_all_time").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(4),
                    name: Set("D".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 5)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 4, 2)
            .await
            .unwrap();

        let rows = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, true, None, None)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 2,
                    messages_count: 5
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 4,
                    messages_count: 2
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 3,
                    messages_count: 0
                },
            ]
        );
        assert!(rows.iter().all(|row| row.dst_chain_id != 1));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_include_zero_incoming_all_time_expands_known_chains() {
        let _db = init_db("message_paths_include_zero_incoming_all_time").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(4),
                    name: Set("D".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 4, 4)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 3, 4, 6)
            .await
            .unwrap();

        let rows = interchain_db
            .get_incoming_message_paths(4, None, None, None, None, true, None, None)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 3,
                    dst_chain_id: 4,
                    messages_count: 6
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 4,
                    messages_count: 4
                },
                MessagePathStatsRow {
                    src_chain_id: 2,
                    dst_chain_id: 4,
                    messages_count: 0
                },
            ]
        );
        assert!(rows.iter().all(|row| row.src_chain_id != 4));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_bounded_queries_sum_daily_rows_and_order_deterministically() {
        let _db = init_db("message_paths_bounded_queries").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(4),
                    name: Set("D".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        for (date, src, dst, count) in [
            (NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(), 1, 2, 2),
            (NaiveDate::from_ymd_opt(2026, 3, 9).unwrap(), 1, 2, 3),
            (NaiveDate::from_ymd_opt(2026, 3, 9).unwrap(), 1, 3, 5),
            (NaiveDate::from_ymd_opt(2026, 3, 10).unwrap(), 1, 4, 5),
            (NaiveDate::from_ymd_opt(2026, 3, 11).unwrap(), 2, 1, 4),
            (NaiveDate::from_ymd_opt(2026, 3, 12).unwrap(), 3, 1, 1),
        ] {
            stats_messages_days::Entity::insert(stats_messages_days::ActiveModel {
                bridge_id: Set(1),
                date: Set(date),
                src_chain_id: Set(src),
                dst_chain_id: Set(dst),
                messages_count: Set(count),
                ..Default::default()
            })
            .exec(interchain_db.db.as_ref())
            .await
            .unwrap();
        }

        let outgoing = interchain_db
            .get_outgoing_message_paths(
                1,
                Some(NaiveDate::from_ymd_opt(2026, 3, 8).unwrap()),
                Some(NaiveDate::from_ymd_opt(2026, 3, 11).unwrap()),
                None,
                None,
                false,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            outgoing,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 2,
                    messages_count: 5
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 3,
                    messages_count: 5
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 4,
                    messages_count: 5
                },
            ]
        );

        let incoming = interchain_db
            .get_incoming_message_paths(
                1,
                Some(NaiveDate::from_ymd_opt(2026, 3, 11).unwrap()),
                Some(NaiveDate::from_ymd_opt(2026, 3, 13).unwrap()),
                None,
                None,
                false,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            incoming,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 2,
                    dst_chain_id: 1,
                    messages_count: 4
                },
                MessagePathStatsRow {
                    src_chain_id: 3,
                    dst_chain_id: 1,
                    messages_count: 1
                },
            ]
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_bounded_queries_apply_open_and_half_open_ranges() {
        let _db = init_db("message_paths_bounded_ranges").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        for (date, src, dst, count) in [
            (NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(), 1, 2, 1),
            (NaiveDate::from_ymd_opt(2026, 3, 2).unwrap(), 1, 2, 2),
            (NaiveDate::from_ymd_opt(2026, 3, 3).unwrap(), 1, 3, 3),
            (NaiveDate::from_ymd_opt(2026, 3, 4).unwrap(), 2, 1, 4),
        ] {
            stats_messages_days::Entity::insert(stats_messages_days::ActiveModel {
                bridge_id: Set(1),
                date: Set(date),
                src_chain_id: Set(src),
                dst_chain_id: Set(dst),
                messages_count: Set(count),
                ..Default::default()
            })
            .exec(interchain_db.db.as_ref())
            .await
            .unwrap();
        }

        let from_only = interchain_db
            .get_outgoing_message_paths(
                1,
                Some(NaiveDate::from_ymd_opt(2026, 3, 2).unwrap()),
                None,
                None,
                None,
                false,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            from_only,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 3,
                    messages_count: 3
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 2,
                    messages_count: 2
                },
            ]
        );

        let to_only = interchain_db
            .get_outgoing_message_paths(
                1,
                None,
                Some(NaiveDate::from_ymd_opt(2026, 3, 3).unwrap()),
                None,
                None,
                false,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            to_only,
            vec![MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 2,
                messages_count: 3
            }]
        );

        let half_open = interchain_db
            .get_outgoing_message_paths(
                1,
                Some(NaiveDate::from_ymd_opt(2026, 3, 2).unwrap()),
                Some(NaiveDate::from_ymd_opt(2026, 3, 3).unwrap()),
                None,
                None,
                false,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            half_open,
            vec![MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 2,
                messages_count: 2
            }]
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_include_zero_bounded_queries_expand_known_chains() {
        let _db = init_db("message_paths_include_zero_bounded").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(4),
                    name: Set("D".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        for (date, src, dst, count) in [
            (NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(), 1, 2, 2),
            (NaiveDate::from_ymd_opt(2026, 3, 9).unwrap(), 1, 2, 3),
            (NaiveDate::from_ymd_opt(2026, 3, 9).unwrap(), 1, 4, 1),
        ] {
            stats_messages_days::Entity::insert(stats_messages_days::ActiveModel {
                bridge_id: Set(1),
                date: Set(date),
                src_chain_id: Set(src),
                dst_chain_id: Set(dst),
                messages_count: Set(count),
                ..Default::default()
            })
            .exec(interchain_db.db.as_ref())
            .await
            .unwrap();
        }

        let rows = interchain_db
            .get_outgoing_message_paths(
                1,
                Some(NaiveDate::from_ymd_opt(2026, 3, 8).unwrap()),
                Some(NaiveDate::from_ymd_opt(2026, 3, 10).unwrap()),
                None,
                None,
                true,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 2,
                    messages_count: 5
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 4,
                    messages_count: 1
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 3,
                    messages_count: 0
                },
            ]
        );
        assert!(rows.iter().all(|row| row.dst_chain_id != 1));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_invalid_or_empty_range_returns_empty() {
        let _db = init_db("message_paths_invalid_range").await;
        let interchain_db = InterchainDatabase::new(_db.client());

        assert!(
            interchain_db
                .get_outgoing_message_paths(
                    1,
                    Some(NaiveDate::from_ymd_opt(2026, 3, 2).unwrap()),
                    Some(NaiveDate::from_ymd_opt(2026, 3, 2).unwrap()),
                    None,
                    None,
                    true,
                    None,
                    None,
                )
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            interchain_db
                .get_incoming_message_paths(
                    1,
                    Some(NaiveDate::from_ymd_opt(2026, 3, 3).unwrap()),
                    Some(NaiveDate::from_ymd_opt(2026, 3, 2).unwrap()),
                    None,
                    None,
                    true,
                    None,
                    None,
                )
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_outgoing_counterparty_filters_destinations() {
        let _db = init_db("message_paths_outgoing_counterparty").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 5)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 3, 2)
            .await
            .unwrap();

        let rows = interchain_db
            .get_outgoing_message_paths(1, None, None, Some(&[3]), None, true, None, None)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 3,
                messages_count: 2
            }]
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_include_zero_counterparty_expands_requested_known_rows_only() {
        let _db = init_db("message_paths_include_zero_counterparty_expand").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(4),
                    name: Set("D".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 5)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 4, 7)
            .await
            .unwrap();

        let rows = interchain_db
            .get_outgoing_message_paths(
                1,
                None,
                None,
                Some(&[1, 3, 4, 999]),
                None,
                true,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 4,
                    messages_count: 7
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 3,
                    messages_count: 0
                },
            ]
        );
        assert!(rows.iter().all(|row| row.dst_chain_id != 1));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_incoming_counterparty_filters_sources() {
        let _db = init_db("message_paths_incoming_counterparty").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 3, 4)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 2, 3, 6)
            .await
            .unwrap();

        let rows = interchain_db
            .get_incoming_message_paths(3, None, None, Some(&[1]), None, true, None, None)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 3,
                messages_count: 4
            }]
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_include_zero_incoming_counterparty_expands_requested_known_rows_only() {
        let _db = init_db("message_paths_include_zero_incoming_counterparty_expand").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(4),
                    name: Set("D".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 3, 4)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 4, 3, 8)
            .await
            .unwrap();

        let rows = interchain_db
            .get_incoming_message_paths(
                3,
                None,
                None,
                Some(&[2, 3, 4, 999]),
                None,
                true,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 4,
                    dst_chain_id: 3,
                    messages_count: 8
                },
                MessagePathStatsRow {
                    src_chain_id: 2,
                    dst_chain_id: 3,
                    messages_count: 0
                },
            ]
        );
        assert!(rows.iter().all(|row| row.src_chain_id != 3));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_include_zero_bounded_counterparty_expands_requested_known_rows_only() {
        let _db = init_db("message_paths_include_zero_bounded_counterparty").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(4),
                    name: Set("D".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        for (date, src, dst, count) in [
            (NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(), 1, 2, 2),
            (NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(), 1, 4, 7),
        ] {
            stats_messages_days::Entity::insert(stats_messages_days::ActiveModel {
                bridge_id: Set(1),
                date: Set(date),
                src_chain_id: Set(src),
                dst_chain_id: Set(dst),
                messages_count: Set(count),
                ..Default::default()
            })
            .exec(interchain_db.db.as_ref())
            .await
            .unwrap();
        }

        let rows = interchain_db
            .get_outgoing_message_paths(
                1,
                Some(NaiveDate::from_ymd_opt(2026, 3, 8).unwrap()),
                Some(NaiveDate::from_ymd_opt(2026, 3, 9).unwrap()),
                Some(&[1, 2, 3, 999]),
                None,
                true,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 2,
                    messages_count: 2
                },
                MessagePathStatsRow {
                    src_chain_id: 1,
                    dst_chain_id: 3,
                    messages_count: 0
                },
            ]
        );
        assert!(rows.iter().all(|row| row.dst_chain_id != 1));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_omit_zero_mode_keeps_stats_only_behavior() {
        let _db = init_db("message_paths_omit_zero_mode").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 5)
            .await
            .unwrap();

        let rows = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, false, None, None)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 2,
                messages_count: 5
            }]
        );
    }

    // --- bridge-qualified projection / filtering regressions ---

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_projection_two_bridges_same_edge_create_separate_rows() {
        let _db = init_db("stats_projection_two_bridges_same_edge").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await; // chains 1, 100 + bridge 1
        seed_bridge_row(db, 2).await;

        crosschain_messages::Entity::insert_many([
            completed_message(93001, 1, 100),
            crosschain_messages::ActiveModel {
                bridge_id: Set(2),
                ..completed_message(93001, 1, 100)
            },
        ])
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(93001i64, 1i32), (93001i64, 2i32)],
                    &IndexedChains::AllIndexed,
                )
                .await
                .map(|_| ())
            })
        })
        .await
        .unwrap();

        // The same directional edge on two bridges must not be merged.
        let b1 = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let b2 = stats_messages::Entity::find_by_id((1i64, 100i64, 2i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b1.messages_count, 1);
        assert_eq!(b2.messages_count, 1);
        assert_eq!(stats_messages::Entity::find().count(db).await.unwrap(), 2);
        assert_eq!(
            stats_messages_days::Entity::find().count(db).await.unwrap(),
            2
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_sum_across_bridges_filter_and_compose_counterparty() {
        let _db = init_db("message_paths_bridge_filter_compose").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        seed_bridge_row(interchain_db.db.as_ref(), 2).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(3),
                    name: Set("C".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        // Edge 1->2 on bridge 1 (5) and bridge 2 (3); edge 1->3 on bridge 1 (2).
        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 5)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(2, 1, 2, 3)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 3, 2)
            .await
            .unwrap();

        let counts = |rows: Vec<MessagePathStatsRow>| {
            rows.into_iter()
                .map(|r| (r.src_chain_id, r.dst_chain_id, r.messages_count))
                .collect::<Vec<_>>()
        };

        // Unfiltered collapses both bridges of edge 1->2 into 8.
        let all = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, false, None, None)
            .await
            .unwrap();
        assert_eq!(counts(all), vec![(1, 2, 8), (1, 3, 2)]);

        let only_1 = interchain_db
            .get_outgoing_message_paths(1, None, None, None, Some(&[1]), false, None, None)
            .await
            .unwrap();
        assert_eq!(counts(only_1), vec![(1, 2, 5), (1, 3, 2)]);

        let only_2 = interchain_db
            .get_outgoing_message_paths(1, None, None, None, Some(&[2]), false, None, None)
            .await
            .unwrap();
        assert_eq!(counts(only_2), vec![(1, 2, 3)]);

        let both = interchain_db
            .get_outgoing_message_paths(1, None, None, None, Some(&[1, 2]), false, None, None)
            .await
            .unwrap();
        assert_eq!(counts(both), vec![(1, 2, 8), (1, 3, 2)]);

        // Counterparty AND bridge compose: counterparty {2} + bridge {1} -> only 1->2 on bridge 1.
        let composed = interchain_db
            .get_outgoing_message_paths(1, None, None, Some(&[2]), Some(&[1]), false, None, None)
            .await
            .unwrap();
        assert_eq!(counts(composed), vec![(1, 2, 5)]);
    }

    // --- indexed-chain restriction (coding-task-2b item 5, hazards 1/2, item 12/13) ---

    /// Bridge 1 indexes `{1, 100}`, bridge 2 indexes `{1, 250}` -- the fixture
    /// `coding-task-2b`'s Verification section prescribes.
    fn two_bridge_indexed_chains() -> IndexedChains {
        IndexedChains::from_pairs([(1, 1), (1, 100), (2, 1), (2, 250)])
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_default_excludes_pair_unindexed_for_its_bridge() {
        let _db = init_db("message_paths_default_excludes_unindexed_for_bridge").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        seed_bridge_row(interchain_db.db.as_ref(), 2).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(250),
                    name: Set("Z".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        // Bridge 1 does not index 250: this all-time row must be hidden by default.
        interchain_db
            .create_or_update_stats_messages(1, 1, 250, 9)
            .await
            .unwrap();
        // Bridge 2 does index 250: this row must stay visible.
        interchain_db
            .create_or_update_stats_messages(2, 1, 250, 4)
            .await
            .unwrap();

        let indexed = two_bridge_indexed_chains();
        let pairs = indexed.configured_pairs(None);

        let outgoing = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, false, pairs.as_deref(), None)
            .await
            .unwrap();
        assert_eq!(
            outgoing,
            vec![MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 250,
                messages_count: 4
            }],
            "only bridge 2's indexed row must be counted by default"
        );

        let incoming = interchain_db
            .get_incoming_message_paths(250, None, None, None, None, false, pairs.as_deref(), None)
            .await
            .unwrap();
        assert_eq!(
            incoming,
            vec![MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 250,
                messages_count: 4
            }]
        );

        // Bounded (stats_messages_days) shape: same restriction applies.
        stats_messages_days::Entity::insert(stats_messages_days::ActiveModel {
            bridge_id: Set(1),
            date: Set(NaiveDate::from_ymd_opt(2026, 3, 1).unwrap()),
            src_chain_id: Set(1),
            dst_chain_id: Set(250),
            messages_count: Set(9),
            ..Default::default()
        })
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();
        stats_messages_days::Entity::insert(stats_messages_days::ActiveModel {
            bridge_id: Set(2),
            date: Set(NaiveDate::from_ymd_opt(2026, 3, 1).unwrap()),
            src_chain_id: Set(1),
            dst_chain_id: Set(250),
            messages_count: Set(4),
            ..Default::default()
        })
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let bounded_outgoing = interchain_db
            .get_outgoing_message_paths(
                1,
                Some(NaiveDate::from_ymd_opt(2026, 2, 1).unwrap()),
                Some(NaiveDate::from_ymd_opt(2026, 4, 1).unwrap()),
                None,
                None,
                false,
                pairs.as_deref(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            bounded_outgoing,
            vec![MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 250,
                messages_count: 4
            }]
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_zero_chains_omits_chain_no_in_scope_bridge_indexes() {
        let _db = init_db("message_paths_zero_chains_omits_out_of_scope").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        seed_bridge_row(interchain_db.db.as_ref(), 2).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("Focal".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(100),
                    name: Set("Bridge1Only".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(250),
                    name: Set("Bridge2Only".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(999),
                    name: Set("NoBridge".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        let indexed = two_bridge_indexed_chains();
        // Union over all bridges in scope (no bridge_ids filter): {1, 100, 250}.
        let all_union = indexed.configured_union();
        let all_pairs = indexed.configured_pairs(None);

        let rows = interchain_db
            .get_outgoing_message_paths(
                1,
                None,
                None,
                None,
                None,
                true,
                all_pairs.as_deref(),
                all_union.as_deref(),
            )
            .await
            .unwrap();
        let dsts: Vec<i64> = rows.iter().map(|r| r.dst_chain_id).collect();
        assert!(
            dsts.contains(&100),
            "in-scope chain must still be enumerated: {dsts:?}"
        );
        assert!(
            dsts.contains(&250),
            "in-scope chain must still be enumerated: {dsts:?}"
        );
        assert!(
            !dsts.contains(&999),
            "chain no in-scope bridge indexes must get no zero row: {dsts:?}"
        );
        assert!(
            !dsts.contains(&1),
            "the focal chain is never enumerated as its own counterparty"
        );

        // With bridge_ids=[1], the union in scope narrows to bridge 1's set {1, 100}.
        let scoped_pairs = indexed.configured_pairs(Some(&[1]));
        let scoped_union = scoped_pairs.as_ref().map(|p| {
            let mut ids: Vec<i64> = p.iter().flat_map(|(_, c)| c.iter().copied()).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        });
        let scoped_rows = interchain_db
            .get_outgoing_message_paths(
                1,
                None,
                None,
                None,
                Some(&[1]),
                true,
                scoped_pairs.as_deref(),
                scoped_union.as_deref(),
            )
            .await
            .unwrap();
        let scoped_dsts: Vec<i64> = scoped_rows.iter().map(|r| r.dst_chain_id).collect();
        assert!(scoped_dsts.contains(&100));
        assert!(
            !scoped_dsts.contains(&250),
            "chain only bridge 2 indexes must get no zero row when scope is bridge 1: {scoped_dsts:?}"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_zero_chains_keeps_nonzero_row_for_unlisted_chain() {
        // Regression guard for the `sm.messages_count IS NOT NULL` disjunct
        // (coding-task-2b item 5 / hazard 1): a bare `c.id IN (union)` would
        // delete a chain's row outright when a *removed* bridge still
        // contributes non-zero counts for it, instead of merely denying it an
        // invented zero row.
        let _db = init_db("message_paths_zero_chains_keeps_nonzero_for_unlisted").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        seed_bridge_row(interchain_db.db.as_ref(), 5).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("Focal".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(999),
                    name: Set("RemovedBridgeCounterparty".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(1000),
                    name: Set("NoCounts".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        // Bridge 5 is absent from the config (removed) but still has real,
        // permissively-counted rows against chain 999.
        interchain_db
            .create_or_update_stats_messages(5, 1, 999, 7)
            .await
            .unwrap();

        // `IndexedChains` only knows about bridge 1; bridge 5 is absent.
        let indexed = IndexedChains::from_pairs([(1, 1)]);
        let pairs = indexed.configured_pairs(None);
        let union = indexed.configured_union();

        let rows = interchain_db
            .get_outgoing_message_paths(
                1,
                None,
                None,
                None,
                None,
                true,
                pairs.as_deref(),
                union.as_deref(),
            )
            .await
            .unwrap();

        let row_999 = rows.iter().find(|r| r.dst_chain_id == 999);
        assert_eq!(
            row_999,
            Some(&MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 999,
                messages_count: 7
            }),
            "a removed bridge's real non-zero row must survive, not be deleted: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.dst_chain_id == 1000),
            "a chain outside the union with no counts must get no zero row: {rows:?}"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_zero_chains_empty_union_invents_no_zero_rows() {
        // A bridge selection naming only a bridge absent from the config:
        // pairs and union are both `Some([])`. No chain is a zero-row
        // candidate, but the bridge's real row (permissive arm) must stay.
        let _db = init_db("message_paths_zero_chains_empty_union").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 7).await;
        interchain_db
            .upsert_chains(
                [1, 100, 250, 999]
                    .into_iter()
                    .map(|id| chains::ActiveModel {
                        id: Set(id),
                        name: Set(format!("Chain{id}")),
                        ..Default::default()
                    })
                    .collect(),
            )
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(7, 1, 100, 5)
            .await
            .unwrap();
        stats_messages_days::Entity::insert(stats_messages_days::ActiveModel {
            bridge_id: Set(7),
            date: Set(NaiveDate::from_ymd_opt(2026, 3, 1).unwrap()),
            src_chain_id: Set(1),
            dst_chain_id: Set(100),
            messages_count: Set(5),
            ..Default::default()
        })
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let expected = vec![MessagePathStatsRow {
            src_chain_id: 1,
            dst_chain_id: 100,
            messages_count: 5,
        }];

        // All-time query, outgoing.
        let all_time = interchain_db
            .get_outgoing_message_paths(1, None, None, None, Some(&[7]), true, Some(&[]), Some(&[]))
            .await
            .unwrap();
        assert_eq!(all_time, expected, "no zero rows for an empty union");

        // Bounded query, incoming.
        let bounded = interchain_db
            .get_incoming_message_paths(
                100,
                Some(NaiveDate::from_ymd_opt(2026, 2, 1).unwrap()),
                Some(NaiveDate::from_ymd_opt(2026, 4, 1).unwrap()),
                None,
                Some(&[7]),
                true,
                Some(&[]),
                Some(&[]),
            )
            .await
            .unwrap();
        assert_eq!(bounded, expected, "no zero rows for an empty union");
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_removed_bridge_included_present_but_empty_excluded() {
        let _db = init_db("message_paths_removed_bridge_vs_present_empty").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 5).await;
        seed_bridge_row(interchain_db.db.as_ref(), 6).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(999),
                    name: Set("Z".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        // Bridge 5 is absent from the config: permissive, stays counted even
        // though 999 is not indexed by anyone.
        interchain_db
            .create_or_update_stats_messages(5, 1, 999, 3)
            .await
            .unwrap();
        // Bridge 6 is present with an empty chain set: restrictive, excluded.
        interchain_db
            .create_or_update_stats_messages(6, 1, 999, 3)
            .await
            .unwrap();

        let indexed = IndexedChains::from_bridges([(6, vec![])]);
        let pairs = indexed.configured_pairs(None);

        let rows = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, false, pairs.as_deref(), None)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![MessagePathStatsRow {
                src_chain_id: 1,
                dst_chain_id: 999,
                messages_count: 3
            }],
            "bridge 5 (absent) must be counted; bridge 6 (present-but-empty) must not: {rows:?}"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_empty_configured_pairs_restricts_nothing() {
        let _db = init_db("message_paths_empty_configured_pairs_restricts_nothing").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(999),
                    name: Set("Z".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 999, 5)
            .await
            .unwrap();

        let with_none = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, false, None, None)
            .await
            .unwrap();
        let with_empty = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, false, Some(&[]), None)
            .await
            .unwrap();

        assert_eq!(with_none, with_empty);
        assert!(!with_none.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_pruning_bridge_ids_disjunction_no_result_change() {
        let _db = init_db("message_paths_pruning_bridge_ids_no_change").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        seed_bridge_row(interchain_db.db.as_ref(), 2).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(100),
                    name: Set("B".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(250),
                    name: Set("Z".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 100, 5)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(2, 1, 250, 7)
            .await
            .unwrap();

        let indexed = two_bridge_indexed_chains();
        let bridge_ids = [1i32];
        let pruned_pairs = indexed.configured_pairs(Some(&bridge_ids));
        let full_pairs = indexed.configured_pairs(None);
        assert_ne!(pruned_pairs, full_pairs, "fixture must exercise pruning");

        let with_pruned = interchain_db
            .get_outgoing_message_paths(
                1,
                None,
                None,
                None,
                Some(&bridge_ids),
                false,
                pruned_pairs.as_deref(),
                None,
            )
            .await
            .unwrap();
        let with_full = interchain_db
            .get_outgoing_message_paths(
                1,
                None,
                None,
                None,
                Some(&bridge_ids),
                false,
                full_pairs.as_deref(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(with_pruned, with_full);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn message_paths_opt_in_returns_same_rows_until_projection_widens() {
        // Same rationale as `bridged_tokens_opt_in_returns_same_rows_until_projection_widens`:
        // `stats_messages`/`stats_messages_days` rows are only ever written
        // today for chain pairs the row's own bridge indexes, so restricting by
        // `IndexedChains` is a no-op over today's data. Tighten to "opt-in
        // returns strictly more rows" once `prevent-split-stats-assets` lands.
        let _db = init_db("message_paths_opt_in_same_until_projection_widens").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        seed_bridge_row(interchain_db.db.as_ref(), 1).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(100),
                    name: Set("B".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(1, 1, 100, 5)
            .await
            .unwrap();

        let indexed = two_bridge_indexed_chains();
        let pairs = indexed.configured_pairs(None);

        let restricted = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, false, pairs.as_deref(), None)
            .await
            .unwrap();
        let opt_in = interchain_db
            .get_outgoing_message_paths(1, None, None, None, None, false, None, None)
            .await
            .unwrap();

        assert_eq!(restricted, opt_in);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_bridge_delete_cascades_projection_rows() {
        let _db = init_db("stats_bridge_delete_cascades").await;
        let interchain_db = InterchainDatabase::new(_db.client());
        let db = interchain_db.db.as_ref();
        seed_bridge_row(db, 1).await;
        seed_bridge_row(db, 2).await;
        interchain_db
            .upsert_chains(vec![
                chains::ActiveModel {
                    id: Set(1),
                    name: Set("A".into()),
                    ..Default::default()
                },
                chains::ActiveModel {
                    id: Set(2),
                    name: Set("B".into()),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();

        interchain_db
            .create_or_update_stats_messages(1, 1, 2, 4)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_messages(2, 1, 2, 7)
            .await
            .unwrap();
        let asset = interchain_db
            .create_stats_asset(Some("Cascade".into()), None, None)
            .await
            .unwrap();
        interchain_db
            .create_or_update_stats_asset_edge(
                asset.id,
                asset.id,
                1,
                1,
                2,
                BigDecimal::from(1u64),
                EdgeAmountSide::Source,
                None,
            )
            .await
            .unwrap();

        interchain_indexer_entity::bridges::Entity::delete_by_id(1)
            .exec(db)
            .await
            .unwrap();

        // Bridge 1 rows cascade away; bridge 2 message row survives.
        assert!(
            stats_messages::Entity::find_by_id((1i64, 2i64, 1i32))
                .one(db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            stats_messages::Entity::find_by_id((1i64, 2i64, 2i32))
                .one(db)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            stats_asset_edges::Entity::find_by_id((1i64, 2i64, 1i32, asset.id, asset.id))
                .one(db)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn stats_backfill_failed_amb_included_non_amb_excluded_idempotent() {
        let _db = init_db("stats_backfill_failed_amb").await;
        let ic = InterchainDatabase::new(_db.client());
        let db = ic.db.as_ref();
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(1),
                name: Set("A".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(100),
                name: Set("B".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();
        // Bridge 1 is AMB (failed is terminal); bridge 2 is not.
        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(1),
            name: Set("Amb".into()),
            r#type: Set(Some(BridgeType::Amb)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(2),
            name: Set("NonAmb".into()),
            r#type: Set(Some(BridgeType::Lockmint)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        let msg = |id: i64, bridge: i32, status: MessageStatus| crosschain_messages::ActiveModel {
            id: Set(id),
            bridge_id: Set(bridge),
            status: Set(status),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(1),
            dst_chain_id: Set(Some(100)),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(0),
            ..Default::default()
        };
        crosschain_messages::Entity::insert_many([
            msg(94001, 1, MessageStatus::Completed),
            msg(94002, 1, MessageStatus::Failed), // eligible: failed AMB
            msg(94003, 2, MessageStatus::Failed), // excluded: failed non-AMB
        ])
        .exec(db)
        .await
        .unwrap();

        let xfer = |id: i64, bridge: i32, tok: u8| crosschain_transfers::ActiveModel {
            id: Set(id),
            message_id: Set(id),
            bridge_id: Set(bridge),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(1u64))),
            dst_amount: Set(Some(BigDecimal::from(1u64))),
            token_src_address: Set(Some(vec![tok; 20])),
            token_dst_address: Set(Some(vec![tok.wrapping_add(1); 20])),
            stats_processed: Set(0),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        };
        crosschain_transfers::Entity::insert_many([
            xfer(94001, 1, 0x10),
            xfer(94002, 1, 0x20),
            xfer(94003, 2, 0x30),
        ])
        .exec(db)
        .await
        .unwrap();

        ic.backfill_stats_until_idle(&IndexedChains::AllIndexed)
            .await
            .unwrap();

        // Completed + failed AMB messages projected on bridge 1 (count 2); the
        // failed non-AMB message is left unprocessed.
        let bridge1 = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bridge1.messages_count, 2);
        assert!(
            stats_messages::Entity::find_by_id((1i64, 100i64, 2i32))
                .one(db)
                .await
                .unwrap()
                .is_none()
        );
        let excluded = crosschain_messages::Entity::find_by_id((94003i64, 2i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(excluded.stats_processed, 0, "failed non-AMB not projected");
        let excluded_xfer = crosschain_transfers::Entity::find_by_id(94003i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            excluded_xfer.stats_processed, 0,
            "non-AMB transfer not projected"
        );

        // Only the two eligible transfers produced edge rows on bridge 1.
        let edge_rows = stats_asset_edges::Entity::find().all(db).await.unwrap();
        assert_eq!(edge_rows.len(), 2);
        assert!(edge_rows.iter().all(|e| e.bridge_id == 1));

        // A second idle pass finds nothing eligible (no double counting).
        let again = ic
            .backfill_stats_projection_round(&IndexedChains::AllIndexed, i64::MIN, 50, i64::MIN, 50)
            .await
            .unwrap();
        assert_eq!(again.messages_processed, 0);
        assert_eq!(again.transfers_processed, 0);
    }

    // --- coding-task-4a: IndexedChains-based stats eligibility ---

    fn transfer_active_model(
        id: i64,
        message_id: i64,
        bridge_id: i32,
        token_src_chain_id: i64,
        token_dst_chain_id: i64,
        token_src_address: Option<Vec<u8>>,
        token_dst_address: Option<Vec<u8>>,
    ) -> crosschain_transfers::ActiveModel {
        crosschain_transfers::ActiveModel {
            id: Set(id),
            message_id: Set(message_id),
            bridge_id: Set(bridge_id),
            index: Set(0),
            token_src_chain_id: Set(token_src_chain_id),
            token_dst_chain_id: Set(token_dst_chain_id),
            src_amount: Set(token_src_address.as_ref().map(|_| BigDecimal::from(10u64))),
            dst_amount: Set(token_dst_address.as_ref().map(|_| BigDecimal::from(10u64))),
            token_src_address: Set(token_src_address),
            token_dst_address: Set(token_dst_address),
            stats_processed: Set(0),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        }
    }

    async fn seed_bridge5_backlog(db: &sea_orm::DatabaseConnection) {
        interchain_indexer_entity::bridges::Entity::insert(
            interchain_indexer_entity::bridges::ActiveModel {
                id: Set(5),
                name: Set("Removed".into()),
                ..Default::default()
            },
        )
        .exec(db)
        .await
        .unwrap();

        let msg = |id: i64| crosschain_messages::ActiveModel {
            id: Set(id),
            bridge_id: Set(5),
            status: Set(MessageStatus::Initiated),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(1),
            dst_chain_id: Set(Some(100)),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(0),
            ..Default::default()
        };
        crosschain_messages::Entity::insert_many([msg(95040), msg(95041)])
            .exec(db)
            .await
            .unwrap();

        crosschain_transfers::Entity::insert_many([
            transfer_active_model(95040, 95040, 5, 1, 100, None, Some([0xD1u8; 20].to_vec())),
            transfer_active_model(95041, 95041, 5, 1, 100, Some([0xD2u8; 20].to_vec()), None),
        ])
        .exec(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_project_transfer_missing_endpoint_indexed_counterpart_defers() {
        let _db =
            init_db("test_project_transfer_missing_endpoint_indexed_counterpart_defers").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        // Both chains are indexed for bridge 1: a missing endpoint on either
        // side must defer, never commit to a singleton asset.
        let indexed = IndexedChains::from_pairs([(1, 1), (1, 100)]);

        // Case A: destination known, source missing.
        crosschain_messages::Entity::insert(completed_message(95001, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            95001,
            95001,
            1,
            1,
            100,
            None,
            Some([0xA1u8; 20].to_vec()),
        ))
        .exec(db)
        .await
        .unwrap();

        // Case B: source known, destination missing.
        crosschain_messages::Entity::insert(completed_message(95002, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            95002,
            95002,
            1,
            1,
            100,
            Some([0xB1u8; 20].to_vec()),
            None,
        ))
        .exec(db)
        .await
        .unwrap();

        for id in [95001i64, 95002i64] {
            let indexed = indexed.clone();
            let n = db
                .transaction(|tx| {
                    Box::pin(async move {
                        crate::stats::projection::project_transfers_batch(tx, &[id], &indexed).await
                    })
                })
                .await
                .unwrap();
            assert_eq!(n, 0, "transfer {id} must defer, not project");

            let t = crosschain_transfers::Entity::find_by_id(id)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(t.stats_processed, 0);
            assert!(t.src_stats_asset_id.is_none());
            assert!(t.dst_stats_asset_id.is_none());
        }
        assert_eq!(stats_assets::Entity::find().count(db).await.unwrap(), 0);
        assert_eq!(
            stats_asset_edges::Entity::find().count(db).await.unwrap(),
            0
        );

        // Flush the missing side for each transfer (opposite discovery orders).
        crosschain_transfers::Entity::update(crosschain_transfers::ActiveModel {
            id: Set(95001),
            token_src_address: Set(Some([0xA2u8; 20].to_vec())),
            src_amount: Set(Some(BigDecimal::from(10u64))),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        crosschain_transfers::Entity::update(crosschain_transfers::ActiveModel {
            id: Set(95002),
            token_dst_address: Set(Some([0xB2u8; 20].to_vec())),
            dst_amount: Set(Some(BigDecimal::from(10u64))),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        for id in [95001i64, 95002i64] {
            let indexed = indexed.clone();
            let n = db
                .transaction(|tx| {
                    Box::pin(async move {
                        crate::stats::projection::project_transfers_batch(tx, &[id], &indexed).await
                    })
                })
                .await
                .unwrap();
            assert_eq!(n, 1, "transfer {id} must project once both sides are known");

            let t = crosschain_transfers::Entity::find_by_id(id)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(t.stats_processed, 1);
            let aid = t.src_stats_asset_id.unwrap();
            let tokens = stats_asset_tokens::Entity::find()
                .filter(stats_asset_tokens::Column::StatsAssetId.eq(aid))
                .all(db)
                .await
                .unwrap();
            assert_eq!(
                tokens.len(),
                2,
                "transfer {id} asset must hold both token mappings"
            );
            let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(edge.transfers_count, 1);
        }
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_project_transfer_unindexed_destination_counts_now() {
        let _db = init_db("test_project_transfer_unindexed_destination_counts_now").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        // Bridge 1 indexes chain 1 only; chain 100 (destination) is unindexed.
        let indexed = IndexedChains::from_pairs([(1, 1)]);

        crosschain_messages::Entity::insert(crosschain_messages::ActiveModel {
            id: Set(95010),
            bridge_id: Set(1),
            status: Set(MessageStatus::Initiated),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(1),
            dst_chain_id: Set(Some(100)),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(0),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            95010,
            95010,
            1,
            1,
            100,
            Some([0xC1u8; 20].to_vec()),
            Some([0xC2u8; 20].to_vec()),
        ))
        .exec(db)
        .await
        .unwrap();

        let n = db
            .transaction(|tx| {
                let indexed = indexed.clone();
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(tx, &[95010i64], &indexed)
                        .await
                })
            })
            .await
            .unwrap();
        assert_eq!(
            n, 1,
            "unconfirmed message with unindexed destination must count now"
        );

        let t = crosschain_transfers::Entity::find_by_id(95010i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 1);
        let aid = t.src_stats_asset_id.unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.transfers_count, 1);
        assert_eq!(edge.amount_side, EdgeAmountSide::Source);
        let cumulative_after_first = edge.cumulative_amount.clone();

        // Adding the chain to the config must not reclassify or reprocess.
        let indexed2 = IndexedChains::from_pairs([(1, 1), (1, 100)]);
        let n2 = db
            .transaction(|tx| {
                let indexed2 = indexed2.clone();
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(tx, &[95010i64], &indexed2)
                        .await
                })
            })
            .await
            .unwrap();
        assert_eq!(n2, 0, "already-processed row must not be reprojected");

        let t2 = crosschain_transfers::Entity::find_by_id(95010i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t2.stats_processed, 1);
        let edge2 = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge2.transfers_count, 1);
        assert_eq!(edge2.cumulative_amount, cumulative_after_first);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_project_message_null_dst_chain_defers_regardless_of_indexed_set() {
        let _db = init_db("test_project_message_null_dst_chain_defers_regardless").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(crosschain_messages::ActiveModel {
            id: Set(95020),
            bridge_id: Set(1),
            status: Set(MessageStatus::Initiated),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(1),
            dst_chain_id: Set(None),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(0),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        // Even the maximally restrictive indexed set (bridge present, no
        // contracts -> every chain unindexed for it) must not count a NULL
        // destination: the `dst_chain_id IS NOT NULL` filter is unconditional.
        let indexed = IndexedChains::from_bridges([(1, vec![])]);
        let n = db
            .transaction(|tx| {
                let indexed = indexed.clone();
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(
                        tx,
                        &[(95020i64, 1i32)],
                        &indexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(n, 0);
        let m = crosschain_messages::Entity::find_by_id((95020i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m.stats_processed, 0);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_project_message_unindexed_destination_counts() {
        let _db = init_db("test_project_message_unindexed_destination_counts").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(crosschain_messages::ActiveModel {
            id: Set(95030),
            bridge_id: Set(1),
            status: Set(MessageStatus::Initiated),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(1),
            dst_chain_id: Set(Some(100)),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(0),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        let indexed = IndexedChains::from_pairs([(1, 1)]); // chain 100 unindexed for bridge 1
        let n = db
            .transaction(|tx| {
                let indexed = indexed.clone();
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(
                        tx,
                        &[(95030i64, 1i32)],
                        &indexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(n, 1);

        let row = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.messages_count, 1);
        let daily_rows = stats_messages_days::Entity::find().all(db).await.unwrap();
        assert_eq!(daily_rows.len(), 1);
        assert_eq!(daily_rows[0].messages_count, 1);

        // Re-projecting the same key is a no-op.
        let n2 = db
            .transaction(|tx| {
                let indexed = indexed.clone();
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(
                        tx,
                        &[(95030i64, 1i32)],
                        &indexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(n2, 0);
        let row2 = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row2.messages_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_project_transfer_unknown_bridge_defers() {
        let _db = init_db("test_project_transfer_unknown_bridge_defers").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        seed_bridge5_backlog(db).await;

        // Bridge 5 was removed from the config: absent from the map entirely.
        let indexed = IndexedChains::from_pairs([(1, 1), (1, 100)]);

        for (mid, bid) in [(95040i64, 5i32), (95041i64, 5i32)] {
            let indexed = indexed.clone();
            let n = db
                .transaction(|tx| {
                    Box::pin(async move {
                        crate::stats::projection::project_messages_batch(
                            tx,
                            &[(mid, bid)],
                            &indexed,
                        )
                        .await
                    })
                })
                .await
                .unwrap();
            assert_eq!(
                n, 0,
                "message {mid} of a removed bridge must not be projected"
            );
        }
        for tid in [95040i64, 95041i64] {
            let indexed = indexed.clone();
            let n = db
                .transaction(|tx| {
                    Box::pin(async move {
                        crate::stats::projection::project_transfers_batch(tx, &[tid], &indexed)
                            .await
                    })
                })
                .await
                .unwrap();
            assert_eq!(
                n, 0,
                "transfer {tid} of a removed bridge must not be projected"
            );
        }

        // The whole backlog stays untouched.
        for mid in [95040i64, 95041i64] {
            let m = crosschain_messages::Entity::find_by_id((mid, 5i32))
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(m.stats_processed, 0);
        }
        for tid in [95040i64, 95041i64] {
            let t = crosschain_transfers::Entity::find_by_id(tid)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(t.stats_processed, 0);
        }
        assert_eq!(
            stats_messages::Entity::find()
                .filter(stats_messages::Column::BridgeId.eq(5i32))
                .count(db)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            stats_asset_edges::Entity::find().count(db).await.unwrap(),
            0
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_project_transfer_bridge_with_no_contracts_counts_now() {
        let _db = init_db("test_project_transfer_bridge_with_no_contracts_counts_now").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        seed_bridge5_backlog(db).await;

        // Bridge 5 is declared but has no configured contracts: present with
        // an empty set, the opposite half of the asymmetry from the test above.
        let indexed = IndexedChains::from_bridges([(1, vec![1, 100]), (5, vec![])]);

        for (mid, bid) in [(95040i64, 5i32), (95041i64, 5i32)] {
            let indexed = indexed.clone();
            let n = db
                .transaction(|tx| {
                    Box::pin(async move {
                        crate::stats::projection::project_messages_batch(
                            tx,
                            &[(mid, bid)],
                            &indexed,
                        )
                        .await
                    })
                })
                .await
                .unwrap();
            assert_eq!(
                n, 1,
                "message {mid} of a contract-less bridge must count now"
            );
        }
        for tid in [95040i64, 95041i64] {
            let indexed = indexed.clone();
            let n = db
                .transaction(|tx| {
                    Box::pin(async move {
                        crate::stats::projection::project_transfers_batch(tx, &[tid], &indexed)
                            .await
                    })
                })
                .await
                .unwrap();
            assert_eq!(
                n, 1,
                "transfer {tid} of a contract-less bridge must count now"
            );
        }

        for mid in [95040i64, 95041i64] {
            let m = crosschain_messages::Entity::find_by_id((mid, 5i32))
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(m.stats_processed, 1);
        }
        for tid in [95040i64, 95041i64] {
            let t = crosschain_transfers::Entity::find_by_id(tid)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(t.stats_processed, 1);
            assert!(t.src_stats_asset_id.is_some());
            assert!(t.dst_stats_asset_id.is_some());
        }
        let row = stats_messages::Entity::find_by_id((1i64, 100i64, 5i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.messages_count, 2);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_all_indexed_reproduces_current_counting() {
        let _db = init_db("test_all_indexed_reproduces_current_counting").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        crosschain_messages::Entity::insert(completed_message(95060, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            95060,
            95060,
            1,
            1,
            100,
            Some([0x91u8; 20].to_vec()),
            Some([0x92u8; 20].to_vec()),
        ))
        .exec(db)
        .await
        .unwrap();

        let indexed = IndexedChains::AllIndexed;
        let nm = db
            .transaction(|tx| {
                let indexed = indexed.clone();
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(
                        tx,
                        &[(95060i64, 1i32)],
                        &indexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(nm, 1);
        let nt = db
            .transaction(|tx| {
                let indexed = indexed.clone();
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(tx, &[95060i64], &indexed)
                        .await
                })
            })
            .await
            .unwrap();
        assert_eq!(nt, 1);

        let row = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.messages_count, 1);
        let t = crosschain_transfers::Entity::find_by_id(95060i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let aid = t.src_stats_asset_id.unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.transfers_count, 1);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_backfill_terminates_with_permanently_deferred_rows() {
        let _db = init_db("test_backfill_terminates_with_permanently_deferred_rows").await;
        let ic = InterchainDatabase::new(_db.client());
        let db = ic.db.as_ref();
        seed_minimal_bridge(db).await;

        // Both chains indexed for bridge 1: a missing endpoint here defers permanently.
        let indexed = IndexedChains::from_pairs([(1, 1), (1, 100)]);

        // Permanently deferred: destination-only transfer, source chain indexed.
        crosschain_messages::Entity::insert(completed_message(95070, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            95070,
            95070,
            1,
            1,
            100,
            None,
            Some([0xE1u8; 20].to_vec()),
        ))
        .exec(db)
        .await
        .unwrap();

        // Countable rows around it (lower and higher ids) to exercise the cursor.
        crosschain_messages::Entity::insert_many([
            completed_message(95069, 1, 100),
            completed_message(95071, 1, 100),
        ])
        .exec(db)
        .await
        .unwrap();
        crosschain_transfers::Entity::insert_many([
            transfer_active_model(
                95069,
                95069,
                1,
                1,
                100,
                Some([0xE2u8; 20].to_vec()),
                Some([0xE3u8; 20].to_vec()),
            ),
            transfer_active_model(
                95071,
                95071,
                1,
                1,
                100,
                Some([0xE4u8; 20].to_vec()),
                Some([0xE5u8; 20].to_vec()),
            ),
        ])
        .exec(db)
        .await
        .unwrap();

        ic.backfill_stats_until_idle(&indexed).await.unwrap();

        for id in [95069i64, 95071i64] {
            let t = crosschain_transfers::Entity::find_by_id(id)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                t.stats_processed, 1,
                "countable transfer {id} must be projected"
            );
        }
        let deferred = crosschain_transfers::Entity::find_by_id(95070i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            deferred.stats_processed, 0,
            "permanently deferred transfer must stay unprocessed"
        );
    }

    /// One cohort of the status-gate test. Message id = transfer id.
    struct StatusGateCohort {
        /// Non-terminal messages with `stats_processed = 0`, each with an
        /// uncounted transfer.
        fresh: Vec<(i64, i32)>,
        /// Non-terminal messages with `stats_processed = 1`, as if counted
        /// through the observability horizon before their destination chain
        /// became indexed, each with an uncounted transfer. Only this shape
        /// isolates `message_countable_condition` in the transfer backfill
        /// query, whose parent `stats_processed > 0` filter hides it otherwise.
        precounted: Vec<(i64, i32)>,
        /// `Completed` messages with an uncounted transfer: must be counted,
        /// which proves the fixture is otherwise countable.
        controls: Vec<(i64, i32)>,
    }

    impl StatusGateCohort {
        fn message_pks(&self) -> Vec<(i64, i32)> {
            self.fresh
                .iter()
                .chain(&self.precounted)
                .chain(&self.controls)
                .copied()
                .collect()
        }

        fn transfer_ids(&self) -> Vec<i64> {
            self.message_pks().into_iter().map(|(id, _)| id).collect()
        }
    }

    async fn insert_status_gate_row(
        db: &sea_orm::DatabaseConnection,
        id: i64,
        bridge_id: i32,
        status: MessageStatus,
        message_stats_processed: i16,
    ) {
        crosschain_messages::Entity::insert(crosschain_messages::ActiveModel {
            id: Set(id),
            bridge_id: Set(bridge_id),
            status: Set(status),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(1),
            dst_chain_id: Set(Some(100)),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(message_stats_processed),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        // Per-bridge tokens, so no asset is shared across bridges.
        let token = bridge_id as u8;
        crosschain_transfers::Entity::insert(transfer_active_model(
            id,
            id,
            bridge_id,
            1,
            100,
            Some(vec![token; 20]),
            Some(vec![token | 0x80; 20]),
        ))
        .exec(db)
        .await
        .unwrap();
    }

    async fn seed_status_gate_cohort(
        db: &sea_orm::DatabaseConnection,
        bridge_ids: &[i32],
        non_terminal: &[MessageStatus],
        id_base: i64,
    ) -> StatusGateCohort {
        let mut cohort = StatusGateCohort {
            fresh: Vec::new(),
            precounted: Vec::new(),
            controls: Vec::new(),
        };
        let mut next_id = id_base;
        for &bridge_id in bridge_ids {
            for status in non_terminal {
                insert_status_gate_row(db, next_id, bridge_id, status.clone(), 0).await;
                cohort.fresh.push((next_id, bridge_id));
                next_id += 1;
                insert_status_gate_row(db, next_id, bridge_id, status.clone(), 1).await;
                cohort.precounted.push((next_id, bridge_id));
                next_id += 1;
            }
            insert_status_gate_row(db, next_id, bridge_id, MessageStatus::Completed, 0).await;
            cohort.controls.push((next_id, bridge_id));
            next_id += 1;
        }
        cohort
    }

    async fn assert_status_gate_cohort(
        db: &sea_orm::DatabaseConnection,
        cohort: &StatusGateCohort,
        phase: &str,
    ) {
        let message = |id: i64, bridge_id: i32| async move {
            crosschain_messages::Entity::find_by_id((id, bridge_id))
                .one(db)
                .await
                .unwrap()
                .unwrap()
        };
        let transfer = |id: i64| async move {
            crosschain_transfers::Entity::find_by_id(id)
                .one(db)
                .await
                .unwrap()
                .unwrap()
        };
        for &(id, bridge_id) in &cohort.fresh {
            let m = message(id, bridge_id).await;
            assert_eq!(
                m.stats_processed, 0,
                "{phase}: non-terminal {:?} message {id} on bridge {bridge_id} was counted",
                m.status
            );
            assert_eq!(
                transfer(id).await.stats_processed,
                0,
                "{phase}: transfer of non-terminal {:?} message {id} on bridge {bridge_id} was counted",
                m.status
            );
        }
        for &(id, bridge_id) in &cohort.precounted {
            let m = message(id, bridge_id).await;
            assert_eq!(
                m.stats_processed, 1,
                "{phase}: pre-counted message {id} changed"
            );
            assert_eq!(
                transfer(id).await.stats_processed,
                0,
                "{phase}: transfer of non-terminal {:?} message {id} on bridge {bridge_id} was counted",
                m.status
            );
        }
        for &(id, bridge_id) in &cohort.controls {
            assert_eq!(
                message(id, bridge_id).await.stats_processed,
                1,
                "{phase}: completed control message {id} on bridge {bridge_id} was not counted"
            );
            assert_eq!(
                transfer(id).await.stats_processed,
                1,
                "{phase}: completed control transfer {id} on bridge {bridge_id} was not counted"
            );
        }
    }

    /// ADR-021 clause 3 against the stats gate. While a message's destination
    /// chain is indexed for its bridge, no non-terminal status is counted, by
    /// live message or transfer projection or by either backfill candidate
    /// query, on any bridge type. A value added later is covered with no edit.
    /// `failed` is left out on purpose: which terminal values count per
    /// bridge is a stats decision, covered by
    /// `stats_backfill_failed_amb_included_non_amb_excluded_idempotent`. The
    /// observability-horizon branch (ADR-004) is the stated exception and is
    /// not exercised here.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_stats_gate_counts_no_non_terminal_status_while_destination_is_indexed() {
        let _db = init_db("test_stats_gate_no_non_terminal_status").await;
        let conn = _db.client();
        let db = conn.as_ref();
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(1),
                name: Set("A".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(100),
                name: Set("B".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        // One bridge per bridge type, plus the legacy untyped bridge.
        let bridge_types: Vec<Option<BridgeType>> =
            BridgeType::iter().map(Some).chain([None]).collect();
        let bridge_ids: Vec<i32> = (1..=bridge_types.len() as i32).collect();
        for (&bridge_id, bridge_type) in bridge_ids.iter().zip(&bridge_types) {
            bridges::Entity::insert(bridges::ActiveModel {
                id: Set(bridge_id),
                name: Set(format!("gate-{bridge_id}")),
                r#type: Set(bridge_type.clone()),
                ..Default::default()
            })
            .exec(db)
            .await
            .unwrap();
        }
        // Every destination is indexed for every bridge.
        let indexed =
            IndexedChains::from_pairs(bridge_ids.iter().flat_map(|&b| [(b, 1i64), (b, 100i64)]));
        let non_terminal: Vec<MessageStatus> =
            MessageStatus::iter().filter(|s| !s.is_terminal()).collect();
        assert!(!non_terminal.is_empty(), "the test would pass vacuously");

        let assert_messages_count = |expected: i64| {
            let bridge_ids = bridge_ids.clone();
            async move {
                for bridge_id in bridge_ids {
                    let row = stats_messages::Entity::find_by_id((1i64, 100i64, bridge_id))
                        .one(db)
                        .await
                        .unwrap()
                        .expect("the control message must have created the stats row");
                    assert_eq!(row.messages_count, expected, "bridge {bridge_id}");
                }
            }
        };

        // Live projection, in the order `apply_stats_for_flushed_batch` uses.
        let live = seed_status_gate_cohort(db, &bridge_ids, &non_terminal, 10_000).await;
        let pks = live.message_pks();
        let ids = live.transfer_ids();
        db.transaction(|tx| {
            let indexed = indexed.clone();
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(tx, &pks, &indexed).await?;
                crate::stats::projection::project_transfers_batch(tx, &ids, &indexed).await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();
        assert_status_gate_cohort(db, &live, "live").await;
        assert_messages_count(1).await;

        // Backfill: a fresh cohort above every live id.
        let backfill = seed_status_gate_cohort(db, &bridge_ids, &non_terminal, 20_000).await;
        let ic = InterchainDatabase::new(conn.clone());
        let report = ic
            .backfill_stats_projection_round(&indexed, 19_999, 10_000, 19_999, 10_000)
            .await
            .unwrap();
        assert_eq!(
            report.messages_scanned,
            bridge_ids.len(),
            "the message candidate query must select only the completed controls"
        );
        assert_eq!(
            report.transfers_scanned,
            bridge_ids.len(),
            "the transfer candidate query must select only the completed controls"
        );
        assert_status_gate_cohort(db, &backfill, "backfill").await;
        assert_messages_count(2).await;
    }

    /// ADR-023: OP interop `expired` is terminal but never counted. Only
    /// `completed` (any bridge) and `failed` (AMB) are countable, so an
    /// `expired` message and its transfer stay `stats_processed = 0` after live
    /// projection and after the backfill, while the completed control beside
    /// each is counted.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_stats_gate_never_counts_an_expired_op_interop_message() {
        let _db = init_db("test_stats_gate_expired_op_interop").await;
        let conn = _db.client();
        let db = conn.as_ref();
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(1),
                name: Set("A".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(100),
                name: Set("B".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();
        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(1),
            name: Set("op-interop".into()),
            r#type: Set(Some(BridgeType::OpInterop)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        let indexed = IndexedChains::from_pairs([(1, 1i64), (1, 100i64)]);

        let seed = |base: i64| async move {
            insert_status_gate_row(db, base, 1, MessageStatus::Expired, 0).await;
            insert_status_gate_row(db, base + 1, 1, MessageStatus::Completed, 0).await;
        };
        let assert_counts = |base: i64, phase: &'static str| async move {
            for (id, counted) in [(base, 0), (base + 1, 1)] {
                let message = crosschain_messages::Entity::find_by_id((id, 1))
                    .one(db)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(message.stats_processed, counted, "{phase}: message {id}");
                let transfer = crosschain_transfers::Entity::find_by_id(id)
                    .one(db)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(transfer.stats_processed, counted, "{phase}: transfer {id}");
            }
        };

        // Live projection.
        seed(10_000).await;
        let pks = vec![(10_000i64, 1i32), (10_001, 1)];
        let ids = vec![10_000i64, 10_001];
        db.transaction(|tx| {
            let indexed = indexed.clone();
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(tx, &pks, &indexed).await?;
                crate::stats::projection::project_transfers_batch(tx, &ids, &indexed).await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();
        assert_counts(10_000, "live").await;

        // Backfill.
        seed(20_000).await;
        let report = InterchainDatabase::new(conn.clone())
            .backfill_stats_projection_round(&indexed, 19_999, 10_000, 19_999, 10_000)
            .await
            .unwrap();
        assert_eq!(report.messages_scanned, 1, "only the completed control");
        assert_eq!(report.transfers_scanned, 1, "only the completed control");
        assert_counts(20_000, "backfill").await;
    }

    #[rstest::rstest]
    #[case::every_chain_indexed("test_stats_gate_unsettled_indexed", &[(1, 1i64), (1, 100i64)])]
    #[case::destination_not_indexed("test_stats_gate_unsettled_unindexed", &[(1, 1i64)])]
    #[tokio::test]
    #[ignore = "needs database"]
    async fn test_stats_gate_never_counts_an_unsettled_op_interop_message(
        #[case] name: &str,
        #[case] pairs: &[(i32, i64)],
    ) {
        use sea_orm::ConnectionTrait;

        let _db = init_db(name).await;
        let conn = _db.client();
        let db = conn.as_ref();
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(1),
                name: Set("A".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(100),
                name: Set("B".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();
        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(1),
            name: Set("op-interop".into()),
            r#type: Set(Some(BridgeType::OpInterop)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        let indexed = IndexedChains::from_pairs(pairs.iter().copied());

        // Marker `false`, `true`, absent, and no metadata at all.
        let metadata = [
            Some(r#"{"op_interop":{"final":false}}"#),
            Some(r#"{"op_interop":{"final":true}}"#),
            Some(r#"{"op_interop":{"nonce":"0"}}"#),
            None,
        ];
        let seed = |base: i64| async move {
            for (id, metadata) in (base..).zip(metadata) {
                insert_status_gate_row(db, id, 1, MessageStatus::Completed, 0).await;
                if let Some(metadata) = metadata {
                    db.execute_unprepared(&format!(
                        "UPDATE crosschain_messages SET protocol_metadata = '{metadata}'::jsonb \
                         WHERE id = {id} AND bridge_id = 1"
                    ))
                    .await
                    .unwrap();
                }
            }
        };
        let assert_counts = |base: i64, phase: &'static str| async move {
            for (id, counted) in (base..).zip([0, 1, 1, 1]) {
                let message = crosschain_messages::Entity::find_by_id((id, 1))
                    .one(db)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(message.stats_processed, counted, "{phase}: message {id}");
                let transfer = crosschain_transfers::Entity::find_by_id(id)
                    .one(db)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(transfer.stats_processed, counted, "{phase}: transfer {id}");
            }
        };

        // Live projection.
        seed(10_000).await;
        let ids: Vec<i64> = (10_000..10_004).collect();
        let pks: Vec<(i64, i32)> = ids.iter().map(|id| (*id, 1)).collect();
        db.transaction(|tx| {
            let indexed = indexed.clone();
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(tx, &pks, &indexed).await?;
                crate::stats::projection::project_transfers_batch(tx, &ids, &indexed).await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();
        assert_counts(10_000, "live").await;

        // Backfill.
        seed(20_000).await;
        let report = InterchainDatabase::new(conn.clone())
            .backfill_stats_projection_round(&indexed, 19_999, 10_000, 19_999, 10_000)
            .await
            .unwrap();
        assert_eq!(report.messages_scanned, 3, "all but the unsettled one");
        assert_eq!(report.transfers_scanned, 3, "all but the unsettled one");
        assert_counts(20_000, "backfill").await;
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_backfill_and_live_projection_agree() {
        let _db = init_db("test_backfill_and_live_projection_agree").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        let indexed = IndexedChains::from_pairs([(1, 1), (1, 100)]);
        let src_tok = [0xF1u8; 20].to_vec();
        let dst_tok = [0xF2u8; 20].to_vec();

        // Half projected live (direct project_*_batch calls)...
        crosschain_messages::Entity::insert(completed_message(95080, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            95080,
            95080,
            1,
            1,
            100,
            Some(src_tok.clone()),
            Some(dst_tok.clone()),
        ))
        .exec(db)
        .await
        .unwrap();
        db.transaction(|tx| {
            let indexed = indexed.clone();
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(tx, &[(95080i64, 1i32)], &indexed)
                    .await?;
                crate::stats::projection::project_transfers_batch(tx, &[95080i64], &indexed)
                    .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        // ...half projected via backfill, same token pair.
        crosschain_messages::Entity::insert(completed_message(95081, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            95081,
            95081,
            1,
            1,
            100,
            Some(src_tok),
            Some(dst_tok),
        ))
        .exec(db)
        .await
        .unwrap();
        let ic = InterchainDatabase::new(conn.clone());
        ic.backfill_stats_until_idle(&indexed).await.unwrap();

        let t1 = crosschain_transfers::Entity::find_by_id(95080i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let t2 = crosschain_transfers::Entity::find_by_id(95081i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t1.stats_processed, 1);
        assert_eq!(t2.stats_processed, 1);
        assert_eq!(
            t1.src_stats_asset_id, t2.src_stats_asset_id,
            "same token pair must resolve to the same asset regardless of projection path"
        );
        assert_eq!(
            t1.dst_stats_asset_id, t2.dst_stats_asset_id,
            "same token pair must resolve to the same asset regardless of projection path"
        );
        let aid = t1.src_stats_asset_id.unwrap();
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge.transfers_count, 2);
        let row = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.messages_count, 2);
    }

    /// Regression guard for coding-task-4a item 5c (the `min_id` cursor).
    ///
    /// `test_backfill_terminates_with_permanently_deferred_rows` and
    /// `test_backfill_and_live_projection_agree` use 2-3 row fixtures that
    /// finish in a single round per phase, so they cannot exercise cursor
    /// advancement at all. This test seeds enough eligible rows (> 2 *
    /// `STATS_BACKFILL_BATCH`) to force multiple rounds per phase, and pins
    /// down the round primitive's cursor contract directly — feeding each
    /// round's own `*_highest_candidate_id` into the next call and asserting
    /// the exact, non-overlapping row set each round returns — rather than
    /// only inferring correctness from final row counts.
    ///
    /// Note on what this can and cannot prove: `message_countable_condition`
    /// / `transfer_identity_ready_condition` are baked into the candidate
    /// SELECT itself (predicate parity, item 5a), and every row selected by
    /// that SELECT does get marked processed by `project_*_batch` today —
    /// including conflict-skipped transfers (`projection.rs:1084-1104`
    /// marks them processed too, "so the maintenance loop does not
    /// reprocess and re-skip them every cycle"). So in the *current* code, a
    /// row that never becomes eligible is simply absent from every round's
    /// candidate set (it costs nothing) and a row that does become eligible
    /// is always resolved in the round that finds it; pinning `min_id` would
    /// not, by itself, produce a different final outcome, only a more
    /// expensive scan of an ever-growing already-processed prefix each
    /// round. What this test *can* and does pin down: (a) the round
    /// primitive's `min_id`/`*_highest_candidate_id` contract is exactly
    /// "strictly greater than", with no gap or overlap across rounds, which
    /// is the mechanism `backfill_stats_until_idle_with_token_enrichment`
    /// relies on; (b) permanently-ineligible rows at low ids never enter any
    /// round's candidate set, at any point across the whole multi-round run,
    /// so they cannot be mistaken for progress; and (c) message-phase /
    /// transfer-phase separation holds even when the transfer phase's
    /// cheapest-to-reach row depends on the message phase's *last* round.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_backfill_multi_round_advances_cursor_without_skipping_or_double_counting() {
        let _db = init_db(
            "test_backfill_multi_round_advances_cursor_without_skipping_or_double_counting",
        )
        .await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        // Both chains indexed for bridge 1, so a missing transfer endpoint
        // defers permanently instead of ever becoming countable.
        let indexed = IndexedChains::from_pairs([(1, 1), (1, 100)]);

        let deferred_message = |id: i64| crosschain_messages::ActiveModel {
            id: Set(id),
            bridge_id: Set(1),
            status: Set(MessageStatus::Initiated),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(1),
            dst_chain_id: Set(Some(100)),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(0),
            ..Default::default()
        };

        // --- Messages: 3 permanently-ineligible rows at the lowest ids
        // (never finalize; dst chain 100 is indexed for bridge 1, so per the
        // bridge-specific countability rule requires them to wait for
        // completion forever, which in this fixture never happens) below
        // 104 countable rows. `message_countable_condition` is part of the
        // candidate SELECT's WHERE clause, so the 3 ineligible
        // rows are never returned by any round's query at all — they must
        // not be mistaken for "scanned" capacity. 104 countable rows need
        // two full batches of 50 plus a 4-row tail, forcing 3 non-empty
        // message rounds (2 driven manually below, the tail through the
        // production loop). Each countable message hosts exactly one
        // transfer (`crosschain_transfers` has a unique `(message_id,
        // bridge_id, index)`), so there must be at least as many countable
        // messages as transfers that need a *distinct*, already-countable
        // parent: 1 special + 3 deferred + 100 regular = 104.
        const MSG_BASE: i64 = 700_000;
        const DEFERRED_MSG_COUNT: i64 = 3;
        const COUNTABLE_MSG_COUNT: i64 = 104;
        let last_msg_id = MSG_BASE + DEFERRED_MSG_COUNT + COUNTABLE_MSG_COUNT - 1;

        crosschain_messages::Entity::insert_many(
            (0..DEFERRED_MSG_COUNT).map(|i| deferred_message(MSG_BASE + i)),
        )
        .exec(db)
        .await
        .unwrap();
        crosschain_messages::Entity::insert_many(
            (0..COUNTABLE_MSG_COUNT)
                .map(|i| completed_message(MSG_BASE + DEFERRED_MSG_COUNT + i, 1, 100)),
        )
        .exec(db)
        .await
        .unwrap();

        // --- Transfers: one countable transfer (`special_xfer_id`, the
        // lowest transfer id of all) whose parent message is `last_msg_id`
        // — the *last* message id, only projected in the message phase's
        // final round. This is only reachable at all because the message
        // phase fully drains to idle before the transfer phase's first
        // round runs (item 5c's mandatory phase separation): the transfer
        // candidate query requires `crosschain_messages.stats_processed >
        // 0` on the parent, so if the phases were interleaved (a transfer
        // round run before the message phase reaches `last_msg_id`), this
        // specific transfer — despite having the *lowest* transfer id of
        // all, so it would otherwise be first in line — would not be a
        // candidate yet and would only be picked up if a later transfer
        // round revisits it. 3 permanently-ineligible transfers (missing
        // source, source chain 1 indexed) referencing early
        // already-countable parents, plus 100 more countable transfers
        // sharing one token pair so the aggregate edge count below pins
        // exact-once counting. 101 eligible transfers over 2 batches of 50
        // forces at least 2 non-empty transfer rounds.
        const XFER_BASE: i64 = 800_000;
        let special_xfer_id = XFER_BASE;
        const DEFERRED_XFER_COUNT: i64 = 3;
        const COUNTABLE_XFER_COUNT: i64 = 100;

        let shared_src_tok = vec![0xB1u8; 20];
        let shared_dst_tok = vec![0xB2u8; 20];

        crosschain_transfers::Entity::insert(transfer_active_model(
            special_xfer_id,
            last_msg_id,
            1,
            1,
            100,
            Some(shared_src_tok.clone()),
            Some(shared_dst_tok.clone()),
        ))
        .exec(db)
        .await
        .unwrap();

        // Deferred: destination-only, source chain (1) indexed -> can never
        // become countable. Parents are early messages, already countable
        // well before the transfer phase starts.
        crosschain_transfers::Entity::insert_many((0..DEFERRED_XFER_COUNT).map(|i| {
            transfer_active_model(
                XFER_BASE + 1 + i,
                MSG_BASE + DEFERRED_MSG_COUNT + i,
                1,
                1,
                100,
                None,
                Some([0xC1u8; 20].to_vec()),
            )
        }))
        .exec(db)
        .await
        .unwrap();

        crosschain_transfers::Entity::insert_many((0..COUNTABLE_XFER_COUNT).map(|i| {
            transfer_active_model(
                XFER_BASE + 1 + DEFERRED_XFER_COUNT + i,
                // Each transfer needs its own parent (unique `(message_id,
                // bridge_id, index)`), so use the countable messages that
                // are not already claimed by the deferred transfers'
                // parents (offsets 0..3) or by `last_msg_id` (reserved for
                // the special transfer above): offsets 3..103.
                MSG_BASE + DEFERRED_MSG_COUNT + DEFERRED_XFER_COUNT + i,
                1,
                1,
                100,
                Some(shared_src_tok.clone()),
                Some(shared_dst_tok.clone()),
            )
        }))
        .exec(db)
        .await
        .unwrap();

        let ic = InterchainDatabase::new(conn.clone());

        // Drive the message phase's two rounds manually (the exact
        // primitive `backfill_stats_until_idle_with_token_enrichment` calls
        // internally) to pin down the cursor contract explicitly, round by
        // round, rather than only inferring it from final row counts. The 3
        // deferred messages never satisfy `message_countable_condition`, so
        // they are never part of either round's result — both rounds are
        // 100% countable rows, first the lower 50 ids then the upper 50.
        let round1 = ic
            .backfill_stats_projection_round(&indexed, i64::MIN, STATS_BACKFILL_BATCH, i64::MIN, 0)
            .await
            .unwrap();
        assert_eq!(
            round1.messages_scanned, 50,
            "round 1 must scan exactly one batch of countable rows; the 3 deferred ones never match \
             message_countable_condition, so they are absent from the candidate set, not merely unprocessed"
        );
        assert_eq!(
            round1.messages_processed, 50,
            "every row round 1 selects is countable, so all of it gets projected"
        );
        let round1_highest = round1
            .messages_highest_candidate_id
            .expect("round 1 scanned rows, so it must report a highest candidate id");
        assert_eq!(round1_highest, MSG_BASE + DEFERRED_MSG_COUNT + 49);

        let round2 = ic
            .backfill_stats_projection_round(
                &indexed,
                round1_highest,
                STATS_BACKFILL_BATCH,
                i64::MIN,
                0,
            )
            .await
            .unwrap();
        assert!(
            round2.messages_scanned > 0,
            "the cursor must have advanced past round 1's rows, or round 2 would be empty"
        );
        assert_eq!(
            round2.messages_scanned, 50,
            "round 2 must scan exactly the next batch, none of it overlapping round 1's \
             (id > round1_highest is the whole point of passing the cursor forward)"
        );
        assert_eq!(
            round2.messages_processed, 50,
            "round 2's batch is entirely countable rows too"
        );
        let round2_highest = round2
            .messages_highest_candidate_id
            .expect("round 2 scanned rows, so it must report a highest candidate id");
        assert!(
            round2_highest > round1_highest,
            "cursor must strictly advance between consecutive non-empty rounds: {round2_highest} vs {round1_highest}"
        );
        assert_eq!(round2_highest, round1_highest + 50);
        assert!(
            round2_highest < last_msg_id,
            "rounds 1 and 2 cover only 100 of the 104 countable messages; \
             last_msg_id ({last_msg_id}) is in the 4-row tail, deliberately left \
             for the production loop below to prove it drives a 3rd round on its own"
        );

        // Finish the rest (the message phase's 4-row tail — including
        // `last_msg_id`, deliberately left undrained above — then the
        // entire transfer phase, which depends on `last_msg_id` already
        // being countable) through the real production entry point.
        // Wrapped in a timeout as a blunt but real backstop: if the cursor
        // ever regressed to pinning `min_id`, or a future change
        // reintroduced a genuinely stuck-but-selected row (e.g. by
        // weakening predicate parity between the candidate query and
        // `project_*_batch`), this would be the first thing to turn a
        // silent slow-down or an accidental infinite loop into a hard test
        // failure instead of a hang.
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            ic.backfill_stats_until_idle(&indexed),
        )
        .await
        .expect("backfill must terminate")
        .unwrap();

        // Fully idle now: a fresh round covering the whole id range on both
        // phases must scan nothing. This is also the direct proof that the
        // 3 deferred messages and 3 deferred transfers never became
        // candidates at any point — if they had been silently mis-marked
        // processed instead of staying correctly excluded, this round would
        // still read 0 (they're gone either way), but the per-row
        // `stats_processed == 0` assertions below distinguish the two.
        let idle = ic
            .backfill_stats_projection_round(&indexed, i64::MIN, 10_000, i64::MIN, 10_000)
            .await
            .unwrap();
        assert_eq!(idle.messages_scanned, 0, "message phase must be fully idle");
        assert_eq!(
            idle.transfers_scanned, 0,
            "transfer phase must be fully idle"
        );

        // Every countable message is projected exactly once; every
        // permanently-deferred message is untouched.
        for i in 0..COUNTABLE_MSG_COUNT {
            let id = MSG_BASE + DEFERRED_MSG_COUNT + i;
            let m = crosschain_messages::Entity::find_by_id((id, 1i32))
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                m.stats_processed, 1,
                "countable message {id} must be projected"
            );
        }
        for i in 0..DEFERRED_MSG_COUNT {
            let id = MSG_BASE + i;
            let m = crosschain_messages::Entity::find_by_id((id, 1i32))
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                m.stats_processed, 0,
                "deferred message {id} must stay unprocessed"
            );
        }

        // The load-bearing case: the transfer with the lowest id but the
        // latest-maturing parent must still be projected — it is exactly the
        // row a broken cursor (or interleaved phases) would strand.
        let special = crosschain_transfers::Entity::find_by_id(special_xfer_id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            special.stats_processed, 1,
            "the lowest-id transfer, whose parent is the last message to become countable, \
             must not be permanently skipped by the cursor"
        );

        for i in 0..COUNTABLE_XFER_COUNT {
            let id = XFER_BASE + 1 + DEFERRED_XFER_COUNT + i;
            let t = crosschain_transfers::Entity::find_by_id(id)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                t.stats_processed, 1,
                "countable transfer {id} must be projected"
            );
        }
        for i in 0..DEFERRED_XFER_COUNT {
            let id = XFER_BASE + 1 + i;
            let t = crosschain_transfers::Entity::find_by_id(id)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                t.stats_processed, 0,
                "deferred transfer {id} must stay unprocessed"
            );
        }

        // No double counting at the aggregate level: all 101 countable
        // transfers (the special one + the 100 regular ones) share one
        // token pair, so the edge's `transfers_count` must be exactly 101 —
        // not more (double projection) and not less (a skipped row).
        let special_after = crosschain_transfers::Entity::find_by_id(special_xfer_id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let asset_id = special_after
            .src_stats_asset_id
            .expect("special transfer must have resolved an asset");
        let edge = stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, asset_id, asset_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            edge.transfers_count,
            1 + COUNTABLE_XFER_COUNT,
            "exactly the special transfer plus the 100 regular countable transfers, once each"
        );

        // The 104 countable messages share one (src, dst, bridge) key too.
        let msg_row = stats_messages::Entity::find_by_id((1i64, 100i64, 1i32))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            msg_row.messages_count, COUNTABLE_MSG_COUNT,
            "exactly the 104 countable messages, once each"
        );
    }

    // --- Read-side unindexed-chain default-hide filter (coding-task-2a) ---
    //
    // `fill_mock_interchain_database` gives bridge 1 contracts on {1, 100} and
    // bridge 2 contracts on {1, 250}, so `IndexedChains::from_pairs([(1, 1),
    // (1, 100), (2, 1), (2, 250)])` mirrors it exactly. The cases the mock
    // fixture cannot express (an absent bridge, and a present-but-empty
    // bridge) are seeded here on top of it.

    /// Extra rows covering the per-row cases the base fixture cannot express:
    /// a bridge-1 row touching bridge-2's exclusive chain (250) and vice versa,
    /// a bridge whose id is absent from `IndexedChains` (bridge 3, "removed from
    /// config"), and a bridge present in `IndexedChains` with an empty chain set
    /// (bridge 4, "declared with no contracts"). Both extra bridge ids are only
    /// seeded into the `bridges` table to satisfy the FK — `IndexedChains` never
    /// reads that table.
    async fn seed_unindexed_chain_fixture_rows(db: &sea_orm::DatabaseConnection) {
        seed_bridge_row(db, 3).await;
        seed_bridge_row(db, 4).await;

        let ts = |secs_ago: i64| mock_base_ts() - chrono::Duration::seconds(secs_ago);

        crosschain_messages::Entity::insert_many([
            // Case 5: bridge 1, src in its set, dst known but outside its set
            // (chain 250 is bridge 2's exclusive chain).
            crosschain_messages::ActiveModel {
                id: Set(2001),
                bridge_id: Set(1),
                status: Set(MessageStatus::Completed),
                init_timestamp: Set(ts(40)),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(250)),
                ..Default::default()
            },
            // Mirrored case 5: bridge 2, dst known but outside its set (chain
            // 100 is bridge 1's exclusive chain).
            crosschain_messages::ActiveModel {
                id: Set(2002),
                bridge_id: Set(2),
                status: Set(MessageStatus::Completed),
                init_timestamp: Set(ts(41)),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(100)),
                ..Default::default()
            },
            // Case 1: bridge 3 is absent from `IndexedChains` (removed from
            // config); a real destination must still be shown, unflagged.
            crosschain_messages::ActiveModel {
                id: Set(2003),
                bridge_id: Set(3),
                status: Set(MessageStatus::Completed),
                init_timestamp: Set(ts(42)),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(250)),
                ..Default::default()
            },
            // Case 2: bridge 3 absent, but the destination is unknown (NULL) —
            // stays hidden and flagged even for an absent bridge.
            crosschain_messages::ActiveModel {
                id: Set(2004),
                bridge_id: Set(3),
                status: Set(MessageStatus::Initiated),
                init_timestamp: Set(ts(43)),
                src_chain_id: Set(1),
                dst_chain_id: Set(None),
                ..Default::default()
            },
            // Case 7: bridge 4 is present in `IndexedChains` with an empty
            // chain set (declared with no contracts) — hidden and flagged.
            crosschain_messages::ActiveModel {
                id: Set(2005),
                bridge_id: Set(4),
                status: Set(MessageStatus::Completed),
                init_timestamp: Set(ts(44)),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(100)),
                ..Default::default()
            },
            // Case 4: bridge 1, src outside its set ({1, 100}); dst value is
            // irrelevant to this case.
            crosschain_messages::ActiveModel {
                id: Set(2006),
                bridge_id: Set(1),
                status: Set(MessageStatus::Completed),
                init_timestamp: Set(ts(45)),
                src_chain_id: Set(250),
                dst_chain_id: Set(Some(1)),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        crosschain_transfers::Entity::insert_many([
            crosschain_transfers::ActiveModel {
                id: Set(3001),
                message_id: Set(2001),
                bridge_id: Set(1),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(250),
                token_ids: Set(None),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            },
            crosschain_transfers::ActiveModel {
                id: Set(3002),
                message_id: Set(2002),
                bridge_id: Set(2),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(100),
                token_ids: Set(None),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            },
            crosschain_transfers::ActiveModel {
                id: Set(3003),
                message_id: Set(2003),
                bridge_id: Set(3),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(250),
                token_ids: Set(None),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            },
            crosschain_transfers::ActiveModel {
                id: Set(3005),
                message_id: Set(2005),
                bridge_id: Set(4),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(100),
                token_ids: Set(None),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            },
            crosschain_transfers::ActiveModel {
                id: Set(3006),
                message_id: Set(2006),
                bridge_id: Set(1),
                index: Set(0),
                token_src_chain_id: Set(250),
                token_dst_chain_id: Set(1),
                token_ids: Set(None),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();
    }

    /// Mirrors `fill_mock_interchain_database`'s bridge/contract layout, plus
    /// bridge 4 present with zero contracts. Bridge 3 is intentionally absent.
    fn mock_indexed_chains() -> IndexedChains {
        IndexedChains::from_bridges([(1, vec![1, 100]), (2, vec![1, 250]), (4, vec![])])
    }

    fn default_filter(indexed: &IndexedChains) -> ChainBridgeFilter {
        ChainBridgeFilter {
            only_indexed_by_bridge: indexed.configured_pairs(None),
            ..Default::default()
        }
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_messages_default_hides_chain_not_indexed_by_own_bridge() {
        let db = init_db("test_messages_default_hides_chain_not_indexed_by_own_bridge").await;
        fill_mock_interchain_database(&db).await;
        seed_unindexed_chain_fixture_rows(db.client().as_ref()).await;
        let interchain_db = InterchainDatabase::new(db.client());
        let indexed = mock_indexed_chains();

        let (messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, default_filter(&indexed), 100, false, None)
            .await
            .unwrap();
        let ids = message_ids(&messages);

        // Bridge 2's 1 -> 250 row is visible; bridge 1's 1 -> 250 row is not.
        assert!(ids.contains(&1005), "bridge-2 1->250 row must be visible");
        assert!(
            !ids.contains(&2001),
            "bridge-1 row touching chain 250 (not indexed by bridge 1) must be hidden"
        );

        // Mirrored: bridge 1's 1 -> 100 rows are visible; bridge 2's is not.
        assert!(ids.contains(&1001), "bridge-1 1->100 row must be visible");
        assert!(
            !ids.contains(&2002),
            "bridge-2 row touching chain 100 (not indexed by bridge 2) must be hidden"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_messages_default_hides_null_destination() {
        let db = init_db("test_messages_default_hides_null_destination").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());
        let indexed = mock_indexed_chains();

        let (messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, default_filter(&indexed), 100, false, None)
            .await
            .unwrap();
        assert!(
            !message_ids(&messages).contains(&1006),
            "NULL-destination message must be hidden by default"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_messages_opt_in_includes_unindexed() {
        let db = init_db("test_messages_opt_in_includes_unindexed").await;
        fill_mock_interchain_database(&db).await;
        seed_unindexed_chain_fixture_rows(db.client().as_ref()).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // `include_unindexed_chains=true` translates to a `None` field.
        let filter = ChainBridgeFilter::default();
        let (messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        let ids = message_ids(&messages);

        for id in [1006, 2001, 2002, 2004, 2005, 2006] {
            assert!(
                ids.contains(&id),
                "opt-in must include row {id}; got {ids:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_transfers_default_hides_unindexed_by_own_bridge() {
        let db = init_db("test_transfers_default_hides_unindexed_by_own_bridge").await;
        fill_mock_interchain_database(&db).await;
        seed_unindexed_chain_fixture_rows(db.client().as_ref()).await;
        let interchain_db = InterchainDatabase::new(db.client());
        let indexed = mock_indexed_chains();

        let (transfers, _) = interchain_db
            .get_crosschain_transfers(ListSubject::All, default_filter(&indexed), 100, false, None)
            .await
            .unwrap();
        let ids = transfer_ids(&transfers);

        assert!(
            ids.contains(&6),
            "bridge-2 token 1->250 transfer must be visible"
        );
        assert!(
            !ids.contains(&3001),
            "bridge-1 transfer touching token chain 250 must be hidden"
        );
        assert!(
            ids.contains(&1),
            "bridge-1 token 1->100 transfer must be visible"
        );
        assert!(
            !ids.contains(&3002),
            "bridge-2 transfer touching token chain 100 must be hidden"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_removed_bridge_rows_visible_and_unflagged() {
        let db = init_db("test_removed_bridge_rows_visible_and_unflagged").await;
        fill_mock_interchain_database(&db).await;
        seed_unindexed_chain_fixture_rows(db.client().as_ref()).await;
        let interchain_db = InterchainDatabase::new(db.client());
        let indexed = mock_indexed_chains();

        let (messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, default_filter(&indexed), 100, false, None)
            .await
            .unwrap();
        let ids = message_ids(&messages);

        // Bridge 3 is absent from `IndexedChains`: a real destination is shown...
        assert!(
            ids.contains(&2003),
            "row of a bridge removed from config must remain visible"
        );
        assert!(!indexed.message_has_unindexed(3, 1, Some(250)));

        // ...but a NULL destination on that same absent bridge is still hidden
        // and flagged (an unobserved destination, regardless of who indexes it).
        assert!(
            !ids.contains(&2004),
            "NULL-dst row of an absent bridge must still be hidden"
        );
        assert!(indexed.message_has_unindexed(3, 1, None));

        // Bridge 4 is present with an empty chain set: hidden and flagged,
        // the opposite treatment of the absent bridge above.
        assert!(
            !ids.contains(&2005),
            "row of a present-but-empty bridge must be hidden"
        );
        assert!(indexed.message_has_unindexed(4, 1, Some(100)));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_hide_equals_flag_under_per_bridge() {
        let db = init_db("test_hide_equals_flag_under_per_bridge").await;
        fill_mock_interchain_database(&db).await;
        seed_unindexed_chain_fixture_rows(db.client().as_ref()).await;
        let interchain_db = InterchainDatabase::new(db.client());
        let indexed = mock_indexed_chains();

        let (all_messages, _) = interchain_db
            .get_crosschain_messages(
                ListSubject::All,
                ChainBridgeFilter::default(),
                1000,
                false,
                None,
            )
            .await
            .unwrap();
        let mut unflagged_message_ids: Vec<i64> = all_messages
            .iter()
            .filter(|(m, _)| {
                !indexed.message_has_unindexed(m.bridge_id, m.src_chain_id, m.dst_chain_id)
            })
            .map(|(m, _)| m.id)
            .collect();
        unflagged_message_ids.sort_unstable();

        let (shown_messages, _) = interchain_db
            .get_crosschain_messages(
                ListSubject::All,
                default_filter(&indexed),
                1000,
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(message_ids(&shown_messages), unflagged_message_ids);

        let (all_transfers, _) = interchain_db
            .get_crosschain_transfers(
                ListSubject::All,
                ChainBridgeFilter::default(),
                1000,
                false,
                None,
            )
            .await
            .unwrap();
        let mut unflagged_transfer_ids: Vec<i64> = all_transfers
            .iter()
            .filter(|t| {
                !indexed.transfer_has_unindexed(
                    t.bridge_id,
                    t.token_src_chain_id,
                    t.token_dst_chain_id,
                )
            })
            .map(|t| t.id)
            .collect();
        unflagged_transfer_ids.sort_unstable();

        let (shown_transfers, _) = interchain_db
            .get_crosschain_transfers(
                ListSubject::All,
                default_filter(&indexed),
                1000,
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(transfer_ids(&shown_transfers), unflagged_transfer_ids);
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_reclassification_flips_only_that_bridges_rows() {
        let db = init_db("test_reclassification_flips_only_that_bridges_rows").await;
        fill_mock_interchain_database(&db).await;
        seed_unindexed_chain_fixture_rows(db.client().as_ref()).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let before = mock_indexed_chains();
        let (before_messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, default_filter(&before), 1000, false, None)
            .await
            .unwrap();
        assert!(!message_ids(&before_messages).contains(&2001));

        // Chain 250 becomes indexed by bridge 1 too (config-only change; no row
        // is written or migrated).
        let after =
            IndexedChains::from_bridges([(1, vec![1, 100, 250]), (2, vec![1, 250]), (4, vec![])]);
        let (after_messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, default_filter(&after), 1000, false, None)
            .await
            .unwrap();
        let after_ids = message_ids(&after_messages);
        assert!(
            after_ids.contains(&2001),
            "bridge-1 row touching chain 250 must flip visible once bridge 1 indexes it"
        );

        // Bridge 2's rows are unaffected by bridge 1's reclassification.
        assert!(after_ids.contains(&1005));
        assert!(
            !after_ids.contains(&2002),
            "bridge 2's exclusion of chain 100 is unrelated to bridge 1's config change"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_keyset_pagination_dense_under_indexed_filter() {
        let db = init_db("test_keyset_pagination_dense_under_indexed_filter").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());
        let indexed = mock_indexed_chains();
        let filter = default_filter(&indexed);

        // Default-filtered set here: 1001,1002,1003,1004,1005,1007 (1006 is the
        // hidden NULL-dst row).
        let full = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 100, false, None)
            .await
            .unwrap()
            .0;
        let full_ids = message_ids(&full);
        assert!(!full_ids.contains(&1006));
        assert_eq!(full_ids.len(), 6);

        let (page1, pag1) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 2, false, None)
            .await
            .unwrap();
        assert_eq!(page1.len(), 2, "first page must be dense under the filter");
        let next = pag1.next_marker.expect("next marker");

        let (page2, pag2) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 2, false, Some(next))
            .await
            .unwrap();
        assert_eq!(page2.len(), 2, "second page must be dense under the filter");

        let p1: Vec<i64> = page1.iter().map(|(m, _)| m.id).collect();
        let p2: Vec<i64> = page2.iter().map(|(m, _)| m.id).collect();
        assert!(
            p1.iter().all(|id| !p2.contains(id)),
            "no row may repeat across pages"
        );

        // Marker round-trip: paging back from page 2 reproduces page 1 exactly,
        // under the same active predicate.
        let prev = pag2.prev_marker.expect("prev marker");
        let (page1b, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter.clone(), 2, false, Some(prev))
            .await
            .unwrap();
        let p1b: Vec<i64> = page1b.iter().map(|(m, _)| m.id).collect();
        assert_eq!(p1b, p1, "prev marker must reproduce the first page");

        // Newest-first ordering is unchanged by the predicate.
        let ts_seq: Vec<_> = full.iter().map(|(m, _)| m.init_timestamp).collect();
        let mut sorted = ts_seq.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(
            ts_seq, sorted,
            "list must remain newest-first under the filter"
        );
    }

    /// `(id, bridge_id)` of every message in the returned order (unlike
    /// `message_ids`, which sorts).
    fn message_keys(
        rows: &[(crosschain_messages::Model, Vec<crosschain_transfers::Model>)],
    ) -> Vec<(i64, i32)> {
        rows.iter().map(|(m, _)| (m.id, m.bridge_id)).collect()
    }

    /// Pages forward at `page_size = 1` until `next_marker` is `None`. Every
    /// page has one row, and every `prev_marker` reproduces the previous page.
    async fn walk_messages(
        db: &InterchainDatabase,
        subject: ListSubject,
        filter: ChainBridgeFilter,
    ) -> Vec<(i64, i32)> {
        let mut keys = Vec::new();
        let mut marker = None;
        let mut previous_page: Option<Vec<(i64, i32)>> = None;
        loop {
            let (rows, pagination) = db
                .get_crosschain_messages(subject.clone(), filter.clone(), 1, false, marker)
                .await
                .unwrap();
            let page = message_keys(&rows);
            assert_eq!(page.len(), 1, "every page must hold exactly one row");
            if let Some(previous_page) = previous_page {
                let prev = pagination.prev_marker.expect("prev marker");
                let (back, _) = db
                    .get_crosschain_messages(subject.clone(), filter.clone(), 1, false, Some(prev))
                    .await
                    .unwrap();
                assert_eq!(
                    message_keys(&back),
                    previous_page,
                    "prev marker must reproduce the previous page"
                );
            }
            keys.extend(page.iter().copied());
            previous_page = Some(page);
            match pagination.next_marker {
                Some(next) => marker = Some(next),
                None => break,
            }
        }
        keys
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_list_subject_address_union_pagination() {
        let db = init_db("test_list_subject_address_union_pagination").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let t = mock_base_ts() + chrono::Duration::hours(1);
        let a = vec![0xa1u8; 20];
        let b = vec![0xb2u8; 20];
        let c = vec![0xc3u8; 20];
        let message = |id: i64, bridge_id: i32, ts, sender: &[u8], recipient: Option<&[u8]>| {
            crosschain_messages::ActiveModel {
                id: Set(id),
                bridge_id: Set(bridge_id),
                status: Set(MessageStatus::Completed),
                src_chain_id: Set(1),
                dst_chain_id: Set(Some(100)),
                init_timestamp: Set(ts),
                sender_address: Set(Some(sender.to_vec())),
                recipient_address: Set(recipient.map(<[u8]>::to_vec)),
                ..Default::default()
            }
        };
        // NULL sender: only the recipient arm matches it.
        let mut null_sender = message(3003, 1, t, &a, Some(&a));
        null_sender.sender_address = Set(None);
        crosschain_messages::Entity::insert_many([
            message(3001, 1, t, &a, Some(&b)),
            message(3002, 1, t, &b, Some(&a)),
            message(3002, 2, t, &a, Some(&a)),
            null_sender,
            message(3000, 1, t - chrono::Duration::hours(1), &c, Some(&a)),
            message(3004, 1, t, &b, Some(&c)),
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let expected = vec![(3003, 1), (3002, 2), (3002, 1), (3001, 1), (3000, 1)];
        let (rows, _) = interchain_db
            .get_crosschain_messages(
                ListSubject::Address(a.clone()),
                ChainBridgeFilter::default(),
                100,
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(message_keys(&rows), expected);

        assert_eq!(
            walk_messages(
                &interchain_db,
                ListSubject::Address(a.clone()),
                ChainBridgeFilter::default()
            )
            .await,
            expected
        );

        for (page_size, want) in [(1usize, vec![(3000, 1)]), (2, vec![(3001, 1), (3000, 1)])] {
            let (rows, pagination) = interchain_db
                .get_crosschain_messages(
                    ListSubject::Address(a.clone()),
                    ChainBridgeFilter::default(),
                    page_size,
                    true,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(message_keys(&rows), want, "last page, size {page_size}");
            assert!(pagination.next_marker.is_none());
        }

        let (rows, _) = interchain_db
            .get_crosschain_messages(
                ListSubject::Address(a.clone()),
                ChainBridgeFilter {
                    bridge_ids: Some(vec![2]),
                    ..Default::default()
                },
                100,
                false,
                None,
            )
            .await
            .unwrap();
        assert_eq!(message_keys(&rows), vec![(3002, 2)]);

        let (all_rows, _) = interchain_db
            .get_crosschain_messages(
                ListSubject::All,
                ChainBridgeFilter::default(),
                100,
                false,
                None,
            )
            .await
            .unwrap();
        let all_keys = message_keys(&all_rows);
        assert_eq!(all_keys.len(), 13);
        assert_eq!(
            walk_messages(
                &interchain_db,
                ListSubject::All,
                ChainBridgeFilter::default()
            )
            .await,
            all_keys
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_list_subject_search_fields() {
        let db = init_db("test_list_subject_search_fields").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        let h = vec![0xe5u8; 32];
        let x = vec![0xf6u8; 20];
        let y = vec![0xe7u8; 20];
        let t = mock_base_ts();
        let message = |id: i64,
                       src_tx: Option<Vec<u8>>,
                       dst_tx: Option<Vec<u8>>,
                       native: Option<Vec<u8>>,
                       sender: &[u8]| crosschain_messages::ActiveModel {
            id: Set(id),
            bridge_id: Set(1),
            status: Set(MessageStatus::Completed),
            src_chain_id: Set(1),
            dst_chain_id: Set(Some(100)),
            init_timestamp: Set(t),
            src_tx_hash: Set(src_tx),
            dst_tx_hash: Set(dst_tx),
            native_id: Set(native),
            sender_address: Set(Some(sender.to_vec())),
            recipient_address: Set(Some(y.clone())),
            ..Default::default()
        };
        crosschain_messages::Entity::insert_many([
            message(4001, None, None, Some(h.clone()), &y),
            message(4002, Some(h.clone()), None, None, &x),
            message(4003, None, Some(h.clone()), None, &y),
            message(4004, Some(vec![0x44; 32]), None, Some(vec![0x44; 32]), &y),
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let transfer = |id: i64, message_id: i64, sender: &[u8], recipient: &[u8]| {
            crosschain_transfers::ActiveModel {
                id: Set(id),
                message_id: Set(message_id),
                bridge_id: Set(1),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(100),
                sender_address: Set(Some(sender.to_vec())),
                recipient_address: Set(Some(recipient.to_vec())),
                ..Default::default()
            }
        };
        crosschain_transfers::Entity::insert_many([
            transfer(4101, 4001, &x, &y),
            transfer(4102, 4002, &y, &y),
            transfer(4103, 4003, &y, &y),
            transfer(4104, 4004, &y, &x),
        ])
        .exec(interchain_db.db.as_ref())
        .await
        .unwrap();

        let messages = |subject: ListSubject| {
            let interchain_db = &interchain_db;
            async move {
                interchain_db
                    .get_crosschain_messages(
                        subject,
                        ChainBridgeFilter::default(),
                        100,
                        false,
                        None,
                    )
                    .await
                    .unwrap()
            }
        };
        let transfers = |subject: ListSubject| {
            let interchain_db = &interchain_db;
            async move {
                interchain_db
                    .get_crosschain_transfers(
                        subject,
                        ChainBridgeFilter::default(),
                        100,
                        false,
                        None,
                    )
                    .await
                    .unwrap()
            }
        };

        assert_eq!(
            message_ids(&messages(ListSubject::Hash(h.clone())).await.0),
            vec![4001, 4002, 4003]
        );
        assert_eq!(
            message_ids(&messages(ListSubject::Address(x.clone())).await.0),
            vec![4002]
        );
        assert_eq!(
            transfer_ids(&transfers(ListSubject::Hash(h.clone())).await.0),
            vec![4101, 4102, 4103]
        );
        assert_eq!(
            transfer_ids(&transfers(ListSubject::Address(x.clone())).await.0),
            vec![4101, 4104]
        );
        assert_eq!(
            message_ids(&messages(ListSubject::Transaction(h.clone())).await.0),
            vec![4002, 4003]
        );
        assert_eq!(
            transfer_ids(&transfers(ListSubject::Transaction(h.clone())).await.0),
            vec![4102, 4103]
        );

        // Page-1 prev marker: a static `:byTx` list has none, a `q` search keeps it.
        assert!(
            messages(ListSubject::Transaction(h.clone()))
                .await
                .1
                .prev_marker
                .is_none()
        );
        assert!(
            messages(ListSubject::Hash(h.clone()))
                .await
                .1
                .prev_marker
                .is_some()
        );
        assert!(
            transfers(ListSubject::Transaction(h.clone()))
                .await
                .1
                .prev_marker
                .is_none()
        );
        assert!(
            transfers(ListSubject::Hash(h.clone()))
                .await
                .1
                .prev_marker
                .is_some()
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_empty_per_bridge_restricts_nothing() {
        use sea_orm::QueryTrait;

        let db = init_db("test_empty_per_bridge_restricts_nothing").await;
        fill_mock_interchain_database(&db).await;
        let interchain_db = InterchainDatabase::new(db.client());

        // Degenerate config: no bridge at all. Defensive only (the startup
        // `bail!` rejects this when bridges are configured), but must fail
        // open, not hide everything.
        let indexed = IndexedChains::from_pairs(std::iter::empty());
        assert_eq!(indexed.configured_pairs(None), Some(Vec::new()));

        let filter = default_filter(&indexed);
        let sql = crosschain_messages::Entity::find()
            .filter(filter.messages_condition())
            .build(sea_orm::DatabaseBackend::Postgres)
            .to_string();
        assert!(
            sql.to_ascii_lowercase().contains("is not null"),
            "empty PerBridge must render the permissive arm, not FALSE; got: {sql}"
        );
        assert!(
            !sql.to_ascii_lowercase().contains("false"),
            "empty PerBridge must not hide everything; got: {sql}"
        );

        let (messages, _) = interchain_db
            .get_crosschain_messages(ListSubject::All, filter, 100, false, None)
            .await
            .unwrap();
        let ids = message_ids(&messages);
        assert!(!ids.contains(&1006), "NULL-dst row is still excluded");
        assert_eq!(ids.len(), 6, "every non-NULL-dst row must be returned");
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_hide_equals_flag_covers_all_predicate_cases() {
        let db = init_db("test_hide_equals_flag_covers_all_predicate_cases").await;
        fill_mock_interchain_database(&db).await;
        seed_unindexed_chain_fixture_rows(db.client().as_ref()).await;
        let interchain_db = InterchainDatabase::new(db.client());
        let indexed = mock_indexed_chains();

        let (all_messages, _) = interchain_db
            .get_crosschain_messages(
                ListSubject::All,
                ChainBridgeFilter::default(),
                1000,
                false,
                None,
            )
            .await
            .unwrap();
        let (shown_messages, _) = interchain_db
            .get_crosschain_messages(
                ListSubject::All,
                default_filter(&indexed),
                1000,
                false,
                None,
            )
            .await
            .unwrap();
        let shown_ids = message_ids(&shown_messages);
        let by_id: std::collections::HashMap<i64, &crosschain_messages::Model> =
            all_messages.iter().map(|(m, _)| (m.id, m)).collect();

        // (row id, bridge, src, dst, case description)
        let cases: [(i64, i32, i64, Option<i64>, &str); 7] = [
            (2003, 3, 1, Some(250), "case 1: absent bridge, real dst"),
            (2004, 3, 1, None, "case 2: absent bridge, NULL dst"),
            (1001, 1, 1, Some(100), "case 3: both endpoints indexed"),
            (2006, 1, 250, Some(1), "case 4: src not indexed"),
            (2001, 1, 1, Some(250), "case 5: dst known but not indexed"),
            (1006, 1, 1, None, "case 6: dst unknown (NULL)"),
            (2005, 4, 1, Some(100), "case 7: present-but-empty bridge"),
        ];

        for (id, bridge_id, src, dst, case) in cases {
            let model = by_id
                .get(&id)
                .unwrap_or_else(|| panic!("{case}: row {id} must exist"));
            assert_eq!(model.bridge_id, bridge_id, "{case}: unexpected bridge_id");
            assert_eq!(model.src_chain_id, src, "{case}: unexpected src_chain_id");
            assert_eq!(model.dst_chain_id, dst, "{case}: unexpected dst_chain_id");

            let flagged = indexed.message_has_unindexed(bridge_id, src, dst);
            let shown = shown_ids.contains(&id);
            assert_eq!(
                shown, !flagged,
                "{case}: hide (shown={shown}) must be the exact negation of flag (flagged={flagged})"
            );
        }
    }

    // --- coding-task-4b: union-find asset merge, identity vs counting ---

    /// Two complete transfers on fully indexed chains form two disjoint
    /// components (`{A,B}` and `{C,D}`); a later transfer bridging `B->C`
    /// must join them into one asset instead of being skipped forever.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_joins_three_chain_components() {
        let _db = init_db("test_merge_joins_three_chain_components").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await; // chains 1, 100 + bridge 1
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(200),
                name: Set("C".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(300),
                name: Set("D".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        let indexed = IndexedChains::AllIndexed;
        let addr_a = [0xa1u8; 20].to_vec();
        let addr_b = [0xb1u8; 20].to_vec();
        let addr_c = [0xc1u8; 20].to_vec();
        let addr_d = [0xd1u8; 20].to_vec();

        // Transfer 1: A(1) -> B(100).
        crosschain_messages::Entity::insert(completed_message(97001, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            97001,
            97001,
            1,
            1,
            100,
            Some(addr_a.clone()),
            Some(addr_b.clone()),
        ))
        .exec(db)
        .await
        .unwrap();
        db.transaction(|tx| {
            let indexed = indexed.clone();
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(tx, &[(97001i64, 1i32)], &indexed)
                    .await?;
                crate::stats::projection::project_transfers_batch(tx, &[97001i64], &indexed)
                    .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        // Transfer 2: C(200) -> D(300).
        crosschain_messages::Entity::insert(completed_message(97002, 200, 300))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            97002,
            97002,
            1,
            200,
            300,
            Some(addr_c.clone()),
            Some(addr_d.clone()),
        ))
        .exec(db)
        .await
        .unwrap();
        db.transaction(|tx| {
            let indexed = indexed.clone();
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(tx, &[(97002i64, 1i32)], &indexed)
                    .await?;
                crate::stats::projection::project_transfers_batch(tx, &[97002i64], &indexed)
                    .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t1 = crosschain_transfers::Entity::find_by_id(97001i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let t2 = crosschain_transfers::Entity::find_by_id(97002i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let asset_x = t1.src_stats_asset_id.unwrap();
        let asset_y = t2.src_stats_asset_id.unwrap();
        assert_ne!(asset_x, asset_y, "must start as two disjoint components");

        // Transfer 3: B(100) -> C(200), bridging the two components.
        crosschain_messages::Entity::insert(completed_message(97003, 100, 200))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            97003,
            97003,
            1,
            100,
            200,
            Some(addr_b.clone()),
            Some(addr_c.clone()),
        ))
        .exec(db)
        .await
        .unwrap();
        db.transaction(|tx| {
            let indexed = indexed.clone();
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(tx, &[(97003i64, 1i32)], &indexed)
                    .await?;
                crate::stats::projection::project_transfers_batch(tx, &[97003i64], &indexed)
                    .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let winner = asset_x.min(asset_y);
        let loser = asset_x.max(asset_y);

        assert!(
            stats_assets::Entity::find_by_id(loser)
                .one(db)
                .await
                .unwrap()
                .is_none(),
            "the losing asset row must be gone"
        );
        assert!(
            stats_assets::Entity::find_by_id(winner)
                .one(db)
                .await
                .unwrap()
                .is_some(),
            "the winning asset row must survive"
        );

        let tokens = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::StatsAssetId.eq(winner))
            .all(db)
            .await
            .unwrap();
        assert_eq!(
            tokens.len(),
            4,
            "all four token mappings must end up on the surviving asset"
        );
        let mut chain_ids: Vec<i64> = tokens.iter().map(|t| t.chain_id).collect();
        chain_ids.sort_unstable();
        assert_eq!(chain_ids, vec![1, 100, 200, 300]);

        for (transfer_id, src, dst) in [
            (97001i64, 1i64, 100i64),
            (97002i64, 200i64, 300i64),
            (97003i64, 100i64, 200i64),
        ] {
            let edge = stats_asset_edges::Entity::find_by_id((src, dst, 1i32, winner, winner))
                .one(db)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("edge for transfer {transfer_id} must exist"));
            assert_eq!(
                edge.transfers_count, 1,
                "edge for transfer {transfer_id} must not be double counted"
            );
        }

        for transfer_id in [97001i64, 97002i64, 97003i64] {
            let t = crosschain_transfers::Entity::find_by_id(transfer_id)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                t.src_stats_asset_id,
                Some(winner),
                "transfer {transfer_id} must be repointed to the surviving asset"
            );
            assert_eq!(
                t.dst_stats_asset_id,
                Some(winner),
                "transfer {transfer_id} must be repointed to the surviving asset"
            );
        }
    }

    /// Seeds a stand-alone stats asset with exactly one linked token, for
    /// constructing pre-merge fixtures directly (bypassing normal projection).
    #[allow(clippy::too_many_arguments)]
    async fn seed_singleton_asset_with_edge(
        db: &sea_orm::DatabaseConnection,
        chain_id: i64,
        token_address: Vec<u8>,
        bridge_id: i32,
        edge_src_chain_id: i64,
        edge_dst_chain_id: i64,
        transfers_count: i64,
        cumulative_amount: BigDecimal,
        decimals: Option<i16>,
        amount_side: EdgeAmountSide,
    ) -> i64 {
        let aid = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(aid),
            chain_id: Set(chain_id),
            token_address: Set(token_address),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        stats_asset_edges::Entity::insert(stats_asset_edges::ActiveModel {
            src_stats_asset_id: Set(aid),
            dst_stats_asset_id: Set(aid),
            bridge_id: Set(bridge_id),
            src_chain_id: Set(edge_src_chain_id),
            dst_chain_id: Set(edge_dst_chain_id),
            transfers_count: Set(transfers_count),
            cumulative_amount: Set(cumulative_amount),
            decimals: Set(decimals),
            amount_side: Set(amount_side),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        aid
    }

    /// Inserts an already-processed (`stats_processed = 1`) transfer whose two
    /// endpoints are already linked to two different pre-seeded assets. This
    /// is the repair path's trigger: `ensure_asset_for_transfer` still runs
    /// (identity maintenance is not gated on `stats_processed`), so it merges
    /// the two components without contributing any edge delta of its own
    /// (repair-path rows are excluded from `edge_acc` entirely) — letting a
    /// test observe a *pure* fold of the two pre-seeded edges.
    #[allow(clippy::too_many_arguments)]
    async fn insert_already_processed_bridging_transfer(
        db: &sea_orm::DatabaseConnection,
        id: i64,
        bridge_id: i32,
        src_chain_id: i64,
        dst_chain_id: i64,
        src_address: Vec<u8>,
        dst_address: Vec<u8>,
    ) {
        crosschain_messages::Entity::insert(completed_message(id, src_chain_id, dst_chain_id))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(id),
            message_id: Set(id),
            bridge_id: Set(bridge_id),
            index: Set(0),
            token_src_chain_id: Set(src_chain_id),
            token_dst_chain_id: Set(dst_chain_id),
            src_amount: Set(Some(BigDecimal::from(1u64))),
            dst_amount: Set(Some(BigDecimal::from(1u64))),
            token_src_address: Set(Some(src_address)),
            token_dst_address: Set(Some(dst_address)),
            stats_processed: Set(1),
            src_stats_asset_id: Set(None),
            dst_stats_asset_id: Set(None),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_folds_shared_edge_key() {
        let _db = init_db("test_merge_folds_shared_edge_key").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(601),
                name: Set("only_src_known".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(602),
                name: Set("only_dst_known".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        let tok_w = [0x60u8; 20].to_vec();
        let tok_l = [0x61u8; 20].to_vec();

        // W: dst-known-only component (its src_chain_id=601 is stored on the
        // edge but W holds no token there). Created FIRST -> lower id -> wins
        // the token-count tie against L below.
        let w_id = seed_singleton_asset_with_edge(
            db,
            602,
            tok_w.clone(),
            1,
            601,
            602,
            3,
            BigDecimal::from(1000u64),
            Some(18),
            EdgeAmountSide::Source,
        )
        .await;
        // L: src-known-only component, same edge chain pair, same decimals.
        let l_id = seed_singleton_asset_with_edge(
            db,
            601,
            tok_l.clone(),
            1,
            601,
            602,
            2,
            BigDecimal::from(500u64),
            Some(18),
            EdgeAmountSide::Source,
        )
        .await;
        assert!(w_id < l_id, "W must be created first to win the tie");

        insert_already_processed_bridging_transfer(db, 92100, 1, 601, 602, tok_l, tok_w).await;

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92100i64],
                    &IndexedChains::AllIndexed,
                )
                .await
            })
        })
        .await
        .unwrap();

        assert!(
            stats_assets::Entity::find_by_id(l_id)
                .one(db)
                .await
                .unwrap()
                .is_none(),
            "the loser must be gone"
        );
        let edge = stats_asset_edges::Entity::find_by_id((601i64, 602i64, 1i32, w_id, w_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            edge.transfers_count, 5,
            "folded transfers_count must be the sum (3 + 2)"
        );
        assert_eq!(
            edge.cumulative_amount,
            BigDecimal::from(1500u64),
            "folded cumulative_amount must be the sum (1000 + 500)"
        );
        assert_eq!(edge.decimals, Some(18));

        let t = crosschain_transfers::Entity::find_by_id(92100i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            t.src_stats_asset_id,
            Some(w_id),
            "the repair-path trigger must be linked to the winner"
        );
        assert_eq!(
            t.dst_stats_asset_id,
            Some(w_id),
            "the repair-path trigger must be linked to the winner"
        );
        assert_eq!(
            t.stats_processed, 1,
            "the repair path must never touch stats_processed"
        );
    }

    /// The edge fold must add the losers' contribution to the target row's
    /// current value, not overwrite it with a total computed from its own
    /// unlocked read: another bridge's maintenance transaction may increment
    /// that row concurrently, and its transfer is already `stats_processed`,
    /// so a dropped increment would never be re-counted.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_fold_keeps_concurrent_increment_on_target_edge() {
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

        let _db = init_db("test_merge_fold_keeps_concurrent_increment_on_target_edge").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(601),
                name: Set("only_src_known".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(602),
                name: Set("only_dst_known".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        let tok_w = [0x62u8; 20].to_vec();
        let tok_l = [0x63u8; 20].to_vec();
        // Same shape as `test_merge_folds_shared_edge_key`: W's edge is
        // already at the post-merge key and is the fold target.
        let w_id = seed_singleton_asset_with_edge(
            db,
            602,
            tok_w.clone(),
            1,
            601,
            602,
            3,
            BigDecimal::from(1000u64),
            Some(18),
            EdgeAmountSide::Source,
        )
        .await;
        let l_id = seed_singleton_asset_with_edge(
            db,
            601,
            tok_l.clone(),
            1,
            601,
            602,
            2,
            BigDecimal::from(500u64),
            Some(18),
            EdgeAmountSide::Source,
        )
        .await;
        assert!(w_id < l_id, "W must be created first to win the tie");

        insert_already_processed_bridging_transfer(db, 92200, 1, 601, 602, tok_l, tok_w).await;

        // A concurrent maintenance transaction holds an uncommitted increment
        // on the edge row the merge folds into.
        let concurrent = db.begin().await.unwrap();
        concurrent
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE stats_asset_edges \
                 SET transfers_count = transfers_count + 1, \
                     cumulative_amount = cumulative_amount + 10 \
                 WHERE src_stats_asset_id = $1 AND dst_stats_asset_id = $1",
                [w_id.into()],
            ))
            .await
            .unwrap();

        let merge_conn = conn.clone();
        let merge = tokio::spawn(async move {
            merge_conn
                .transaction(|tx| {
                    Box::pin(async move {
                        crate::stats::projection::project_transfers_batch(
                            tx,
                            &[92200i64],
                            &IndexedChains::AllIndexed,
                        )
                        .await
                    })
                })
                .await
        });

        // Commit only once the merge has read the edges and is blocked on the
        // target row, so the increment lands inside its read-to-write window.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let waiting: i64 = db
                .query_one(Statement::from_string(
                    DatabaseBackend::Postgres,
                    "SELECT count(*) AS n FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock'",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get("", "n")
                .unwrap();
            if waiting > 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the merge never blocked on the target edge row"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        concurrent.commit().await.unwrap();
        merge.await.unwrap().unwrap();

        let edge = stats_asset_edges::Entity::find_by_id((601i64, 602i64, 1i32, w_id, w_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            edge.transfers_count, 6,
            "3 (target) + 1 (concurrent) + 2 (loser)"
        );
        assert_eq!(
            edge.cumulative_amount,
            BigDecimal::from(1510u64),
            "1000 (target) + 10 (concurrent) + 500 (loser)"
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_mixed_amount_side_keeps_winner_side_and_adds() {
        let _db = init_db("test_merge_mixed_amount_side_keeps_winner_side_and_adds").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(611),
                name: Set("only_src_known".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(612),
                name: Set("only_dst_known".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        let tok_w = [0x62u8; 20].to_vec();
        let tok_l = [0x63u8; 20].to_vec();

        let w_id = seed_singleton_asset_with_edge(
            db,
            612,
            tok_w.clone(),
            1,
            611,
            612,
            1,
            BigDecimal::from(100u64),
            Some(18),
            EdgeAmountSide::Source,
        )
        .await;
        let l_id = seed_singleton_asset_with_edge(
            db,
            611,
            tok_l.clone(),
            1,
            611,
            612,
            1,
            BigDecimal::from(50u64),
            Some(18),
            EdgeAmountSide::Destination,
        )
        .await;
        assert!(w_id < l_id);

        insert_already_processed_bridging_transfer(db, 92110, 1, 611, 612, tok_l, tok_w).await;

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92110i64],
                    &IndexedChains::AllIndexed,
                )
                .await
            })
        })
        .await
        .unwrap();

        let edge = stats_asset_edges::Entity::find_by_id((611i64, 612i64, 1i32, w_id, w_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            edge.amount_side,
            EdgeAmountSide::Source,
            "the winner's amount_side must be retained"
        );
        assert_eq!(edge.cumulative_amount, BigDecimal::from(150u64));
        assert_eq!(edge.transfers_count, 2);

        // `STATS_EDGE_MIXED_AMOUNT_SIDE_TOTAL` is deliberately not asserted
        // here for the same reason as the decimals-conflict metric above: it
        // is a process-wide `lazy_static` counter, and a before/after delta
        // on it is not test-isolated under `cargo test`'s default
        // parallelism. This test is the only one in the suite that currently
        // drives this code path, so it does not race today, but the pattern
        // is fragile by construction and would break again the moment a
        // second mixed-side test is added anywhere in the crate. The
        // behavioural contract — winner's `amount_side` retained, amounts and
        // counts summed — is fully covered by the assertions above.
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_rescales_loser_amount_to_winner_decimals_scaled_up() {
        let _db = init_db("test_merge_rescales_loser_amount_to_winner_decimals_scaled_up").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(621),
                name: Set("only_src_known".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(622),
                name: Set("only_dst_known".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        let tok_w = [0x64u8; 20].to_vec();
        let tok_l = [0x65u8; 20].to_vec();

        // Winner: decimals = 18. Loser: decimals = 6 (a factor of 10^12 apart).
        let w_id = seed_singleton_asset_with_edge(
            db,
            622,
            tok_w.clone(),
            1,
            621,
            622,
            1,
            BigDecimal::from(1_000u64),
            Some(18),
            EdgeAmountSide::Source,
        )
        .await;
        let l_id = seed_singleton_asset_with_edge(
            db,
            621,
            tok_l.clone(),
            1,
            621,
            622,
            1,
            BigDecimal::from(3u64),
            Some(6),
            EdgeAmountSide::Source,
        )
        .await;
        assert!(w_id < l_id);

        insert_already_processed_bridging_transfer(db, 92120, 1, 621, 622, tok_l, tok_w).await;

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92120i64],
                    &IndexedChains::AllIndexed,
                )
                .await
            })
        })
        .await
        .unwrap();

        let edge = stats_asset_edges::Entity::find_by_id((621i64, 622i64, 1i32, w_id, w_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        // winner(1000) + loser(3) * 10^(18-6) = 1000 + 3_000_000_000_000
        assert_eq!(
            edge.cumulative_amount,
            BigDecimal::from(3_000_000_001_000u64)
        );
        assert_eq!(edge.decimals, Some(18), "the winner's decimals survive");
        assert_eq!(edge.amount_side, EdgeAmountSide::Source);

        // `STATS_EDGE_RESCALED_FOLD_TOTAL` (label `scaled_up`) is deliberately
        // not asserted here: it is a process-wide `lazy_static` counter, and a
        // before/after delta on it is not test-isolated under `cargo test`'s
        // default parallelism (see the decimals-conflict test above for the
        // pattern this replaces). The rescale behaviour it would confirm —
        // the loser's amount scaled up by the decimals difference — is
        // already pinned by the `cumulative_amount`/`decimals` assertions
        // above.
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_rescales_loser_amount_to_winner_decimals_scaled_down() {
        let _db = init_db("test_merge_rescales_loser_amount_to_winner_decimals_scaled_down").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(631),
                name: Set("only_src_known".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(632),
                name: Set("only_dst_known".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        let tok_w = [0x66u8; 20].to_vec();
        let tok_l = [0x67u8; 20].to_vec();

        // Winner: decimals = 6. Loser: decimals = 18. Loser amount
        // 2_500_000_000_000 (2.5 * 10^12) truncates to 2 at the winner's scale.
        let w_id = seed_singleton_asset_with_edge(
            db,
            632,
            tok_w.clone(),
            1,
            631,
            632,
            1,
            BigDecimal::from(1_000u64),
            Some(6),
            EdgeAmountSide::Source,
        )
        .await;
        let l_id = seed_singleton_asset_with_edge(
            db,
            631,
            tok_l.clone(),
            1,
            631,
            632,
            1,
            BigDecimal::from(2_500_000_000_000u64),
            Some(18),
            EdgeAmountSide::Source,
        )
        .await;
        assert!(w_id < l_id);

        insert_already_processed_bridging_transfer(db, 92130, 1, 631, 632, tok_l, tok_w).await;

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92130i64],
                    &IndexedChains::AllIndexed,
                )
                .await
            })
        })
        .await
        .unwrap();

        let edge = stats_asset_edges::Entity::find_by_id((631i64, 632i64, 1i32, w_id, w_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        // winner(1000) + floor(2_500_000_000_000 / 10^12) = 1000 + 2 = 1002
        assert_eq!(
            edge.cumulative_amount,
            BigDecimal::from(1_002u64),
            "integer division must truncate, not round"
        );
        assert_eq!(edge.decimals, Some(6));

        // `STATS_EDGE_RESCALED_FOLD_TOTAL` (label `scaled_down`) is
        // deliberately not asserted here for the same reason as the
        // `scaled_up` test above — the rescale behaviour is already pinned by
        // the `cumulative_amount`/`decimals` assertions.
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_unknown_decimals_adds_unscaled() {
        let _db = init_db("test_merge_unknown_decimals_adds_unscaled").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(641),
                name: Set("only_src_known".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(642),
                name: Set("only_dst_known".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        let tok_w = [0x68u8; 20].to_vec();
        let tok_l = [0x69u8; 20].to_vec();

        let w_id = seed_singleton_asset_with_edge(
            db,
            642,
            tok_w.clone(),
            1,
            641,
            642,
            1,
            BigDecimal::from(1_000u64),
            Some(9),
            EdgeAmountSide::Source,
        )
        .await;
        let l_id = seed_singleton_asset_with_edge(
            db,
            641,
            tok_l.clone(),
            1,
            641,
            642,
            1,
            BigDecimal::from(500u64),
            None,
            EdgeAmountSide::Source,
        )
        .await;
        assert!(w_id < l_id);

        insert_already_processed_bridging_transfer(db, 92140, 1, 641, 642, tok_l, tok_w).await;

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92140i64],
                    &IndexedChains::AllIndexed,
                )
                .await
            })
        })
        .await
        .unwrap();

        let edge = stats_asset_edges::Entity::find_by_id((641i64, 642i64, 1i32, w_id, w_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            edge.cumulative_amount,
            BigDecimal::from(1_500u64),
            "unknown-scale sum is added raw"
        );
        assert_eq!(edge.decimals, Some(9), "the known decimals must be adopted");

        // `STATS_EDGE_RESCALED_FOLD_TOTAL` (label `unscaled_unknown_decimals`)
        // is deliberately not asserted here for the same reason as the
        // `scaled_up`/`scaled_down` tests above — the raw-add behaviour is
        // already pinned by the `cumulative_amount`/`decimals` assertions.
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_overflow_guard_falls_back_to_unscaled() {
        let _db = init_db("test_merge_overflow_guard_falls_back_to_unscaled").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(651),
                name: Set("only_src_known".into()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(652),
                name: Set("only_dst_known".into()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        let tok_w = [0x6au8; 20].to_vec();
        let tok_l = [0x6bu8; 20].to_vec();

        // diff = 78 - 1 = 77; loser (99, two digits) scaled up would be a
        // 79-digit number, which overflows NUMERIC(78,0).
        let w_id = seed_singleton_asset_with_edge(
            db,
            652,
            tok_w.clone(),
            1,
            651,
            652,
            1,
            BigDecimal::from(1_000u64),
            Some(78),
            EdgeAmountSide::Source,
        )
        .await;
        let l_id = seed_singleton_asset_with_edge(
            db,
            651,
            tok_l.clone(),
            1,
            651,
            652,
            1,
            BigDecimal::from(99u64),
            Some(1),
            EdgeAmountSide::Source,
        )
        .await;
        assert!(w_id < l_id);

        insert_already_processed_bridging_transfer(db, 92150, 1, 651, 652, tok_l, tok_w).await;

        let res = db
            .transaction(|tx| {
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(
                        tx,
                        &[92150i64],
                        &IndexedChains::AllIndexed,
                    )
                    .await
                })
            })
            .await;
        assert!(
            res.is_ok(),
            "an overflow must fall back to an unscaled add, never fail"
        );

        let edge = stats_asset_edges::Entity::find_by_id((651i64, 652i64, 1i32, w_id, w_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            edge.cumulative_amount,
            BigDecimal::from(1_099u64),
            "the overflow guard must add the loser's raw value unscaled"
        );
        assert_eq!(edge.decimals, Some(78));

        // `STATS_EDGE_RESCALED_FOLD_TOTAL` (label `unscaled_overflow`) is
        // deliberately not asserted here for the same reason as the other
        // rescale-mode tests above — the overflow-guard fallback is already
        // pinned by the `cumulative_amount`/`decimals` assertions.
    }

    /// Two assets that each hold a *different* token on the same chain can
    /// never be merged: doing so would place two tokens on one chain in one
    /// asset. The refusal must leave the database byte-identical to the
    /// pre-merge state.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_refused_on_chain_collision_leaves_no_partial_mutation() {
        let _db = init_db("test_merge_refused_on_chain_collision_leaves_no_partial_mutation").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([700, 701, 702].map(|id| chains::ActiveModel {
            id: Set(id),
            name: Set(format!("chain{id}")),
            ..Default::default()
        }))
        .exec(db)
        .await
        .unwrap();

        let tok_x1 = [0x70u8; 20].to_vec();
        let tok_x2 = [0x71u8; 20].to_vec();
        let tok_y1 = [0x72u8; 20].to_vec(); // different token, same chain 700 as tok_x1
        let tok_y2 = [0x73u8; 20].to_vec();

        let x_id = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert_many([
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(x_id),
                chain_id: Set(700),
                token_address: Set(tok_x1.clone()),
                ..Default::default()
            },
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(x_id),
                chain_id: Set(701),
                token_address: Set(tok_x2.clone()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();
        stats_asset_edges::Entity::insert(stats_asset_edges::ActiveModel {
            src_stats_asset_id: Set(x_id),
            dst_stats_asset_id: Set(x_id),
            bridge_id: Set(1),
            src_chain_id: Set(700),
            dst_chain_id: Set(701),
            transfers_count: Set(1),
            cumulative_amount: Set(BigDecimal::from(10u64)),
            decimals: Set(None),
            amount_side: Set(EdgeAmountSide::Source),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        let y_id = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert_many([
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(y_id),
                chain_id: Set(700),
                token_address: Set(tok_y1.clone()),
                ..Default::default()
            },
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(y_id),
                chain_id: Set(702),
                token_address: Set(tok_y2.clone()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();
        stats_asset_edges::Entity::insert(stats_asset_edges::ActiveModel {
            src_stats_asset_id: Set(y_id),
            dst_stats_asset_id: Set(y_id),
            bridge_id: Set(1),
            src_chain_id: Set(700),
            dst_chain_id: Set(702),
            transfers_count: Set(1),
            cumulative_amount: Set(BigDecimal::from(20u64)),
            decimals: Set(None),
            amount_side: Set(EdgeAmountSide::Source),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        crosschain_messages::Entity::insert(completed_message(92160, 701, 702))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            92160,
            92160,
            1,
            701,
            702,
            Some(tok_x2.clone()),
            Some(tok_y2.clone()),
        ))
        .exec(db)
        .await
        .unwrap();

        let processed = db
            .transaction(|tx| {
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(
                        tx,
                        &[92160i64],
                        &IndexedChains::AllIndexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(processed, 1, "the refused transfer is still marked handled");

        // `STATS_ASSET_MERGES_TOTAL` (label `refused_chain_collision`) is
        // deliberately not asserted here: it is a process-wide `lazy_static`
        // counter, and a before/after delta on it is not test-isolated under
        // `cargo test`'s default parallelism (see the decimals-conflict test
        // in this module for the pattern this replaces). The refusal
        // behaviour is already pinned by the "byte-identical" assertions
        // below, which are the whole point of this test's name.

        // Nothing about either pre-existing component changed.
        assert!(
            stats_assets::Entity::find_by_id(x_id)
                .one(db)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            stats_assets::Entity::find_by_id(y_id)
                .one(db)
                .await
                .unwrap()
                .is_some()
        );
        let x_tokens = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::StatsAssetId.eq(x_id))
            .all(db)
            .await
            .unwrap();
        assert_eq!(x_tokens.len(), 2);
        let y_tokens = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::StatsAssetId.eq(y_id))
            .all(db)
            .await
            .unwrap();
        assert_eq!(y_tokens.len(), 2);
        assert_eq!(
            stats_asset_edges::Entity::find().count(db).await.unwrap(),
            2,
            "no new edge row may have been created for the refused transfer"
        );
        let x_edge = stats_asset_edges::Entity::find_by_id((700i64, 701i64, 1i32, x_id, x_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(x_edge.transfers_count, 1);
        assert_eq!(x_edge.cumulative_amount, BigDecimal::from(10u64));
        let y_edge = stats_asset_edges::Entity::find_by_id((700i64, 702i64, 1i32, y_id, y_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(y_edge.transfers_count, 1);
        assert_eq!(y_edge.cumulative_amount, BigDecimal::from(20u64));

        let t = crosschain_transfers::Entity::find_by_id(92160i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 1, "refused transfer marked processed");
        assert!(
            t.src_stats_asset_id.is_none(),
            "refused transfer keeps no stats asset link"
        );
        assert!(
            t.dst_stats_asset_id.is_none(),
            "refused transfer keeps no stats asset link"
        );
    }

    /// One `project_transfers_batch` call whose transfers trigger `a∪b` then
    /// `b∪c` (transitively, `a` also ends up merged into `c`). Regression
    /// guard for the `merged_away` remap: without it, transfer 1's already
    /// resolved (and since-merged-away) asset id would dangle.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_merge_transitive_within_one_batch() {
        let _db = init_db("test_merge_transitive_within_one_batch").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([801, 802, 803, 804, 805].map(|id| chains::ActiveModel {
            id: Set(id),
            name: Set(format!("chain{id}")),
            ..Default::default()
        }))
        .exec(db)
        .await
        .unwrap();

        let tok_a = [0x80u8; 20].to_vec();
        let tok_b = [0x81u8; 20].to_vec();
        let tok_c1 = [0x82u8; 20].to_vec();
        let tok_c2 = [0x83u8; 20].to_vec();
        let tok_c3 = [0x84u8; 20].to_vec();

        // A: singleton (chain 801). Created FIRST -> lowest id.
        let a_id = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(a_id),
            chain_id: Set(801),
            token_address: Set(tok_a.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        // B: singleton (chain 802). Created SECOND.
        let b_id = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert(stats_asset_tokens::ActiveModel {
            stats_asset_id: Set(b_id),
            chain_id: Set(802),
            token_address: Set(tok_b.clone()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        // C: three tokens (chains 803-805). Created THIRD, but bigger than
        // the merged A+B component, so C must win the second merge even
        // though it does not have the lowest id.
        let c_id = stats_assets::Entity::insert(stats_assets::ActiveModel {
            ..Default::default()
        })
        .exec_with_returning(db)
        .await
        .unwrap()
        .id;
        stats_asset_tokens::Entity::insert_many([
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(c_id),
                chain_id: Set(803),
                token_address: Set(tok_c1.clone()),
                ..Default::default()
            },
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(c_id),
                chain_id: Set(804),
                token_address: Set(tok_c2.clone()),
                ..Default::default()
            },
            stats_asset_tokens::ActiveModel {
                stats_asset_id: Set(c_id),
                chain_id: Set(805),
                token_address: Set(tok_c3.clone()),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        assert!(a_id < b_id && b_id < c_id);

        // Transfer 1 (lower id, processed first): a <-> b. Tie on token count
        // -> lower id (a) wins.
        crosschain_messages::Entity::insert(completed_message(92170, 801, 802))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            92170,
            92170,
            1,
            801,
            802,
            Some(tok_a.clone()),
            Some(tok_b.clone()),
        ))
        .exec(db)
        .await
        .unwrap();

        // Transfer 2 (higher id, processed second): b <-> c1. `b` resolves
        // via the in-batch cache to whatever transfer 1 left it as (a, after
        // remap). `a` (2 tokens) vs `c` (3 tokens) -> c wins, so `a` (the
        // winner of merge 1) becomes the loser of merge 2 -- the transitive
        // case.
        crosschain_messages::Entity::insert(completed_message(92171, 802, 803))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            92171,
            92171,
            1,
            802,
            803,
            Some(tok_b.clone()),
            Some(tok_c1.clone()),
        ))
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92170i64, 1i32), (92171i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92170i64, 92171i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        assert!(
            stats_assets::Entity::find_by_id(a_id)
                .one(db)
                .await
                .unwrap()
                .is_none(),
            "a must have been merged away (transitively) into c"
        );
        assert!(
            stats_assets::Entity::find_by_id(b_id)
                .one(db)
                .await
                .unwrap()
                .is_none(),
            "b must have been merged away into a, then transitively into c"
        );
        assert!(
            stats_assets::Entity::find_by_id(c_id)
                .one(db)
                .await
                .unwrap()
                .is_some(),
            "c must be the sole surviving asset"
        );

        let tokens = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::StatsAssetId.eq(c_id))
            .all(db)
            .await
            .unwrap();
        assert_eq!(tokens.len(), 5, "all five tokens must end up on c");

        // The critical regression guard: neither transfer may reference the
        // now-deleted `a`.
        let t1 = crosschain_transfers::Entity::find_by_id(92170i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let t2 = crosschain_transfers::Entity::find_by_id(92171i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            t1.src_stats_asset_id,
            Some(c_id),
            "transfer 1's asset id must be resolved through the transitive remap, not dangle at `a`"
        );
        assert_eq!(t1.dst_stats_asset_id, Some(c_id));
        assert_eq!(t2.src_stats_asset_id, Some(c_id));
        assert_eq!(t2.dst_stats_asset_id, Some(c_id));

        let edge1 = stats_asset_edges::Entity::find_by_id((801i64, 802i64, 1i32, c_id, c_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge1.transfers_count, 1);
        let edge2 = stats_asset_edges::Entity::find_by_id((802i64, 803i64, 1i32, c_id, c_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge2.transfers_count, 1);
    }

    /// ADR-011 contradiction guard 2: a `mirror` transfer joining two tokens
    /// already tied together by a pre-existing `conversion` edge must merge
    /// the two components into one self-edge without violating the PK, in
    /// two separate maintenance batches (so the cross-asset edge from batch 1
    /// is already committed by the time batch 2's merge runs).
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_cross_asset_edge_collapsed_by_separate_batches_reports_the_contradiction() {
        let _db = init_db("test_cross_asset_edge_collapsed_separate_batches").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        let token_dai = [0x90u8; 20].to_vec();
        let token_native = [0x91u8; 20].to_vec();

        // Batch 1: a `conversion` transfer resolves its two endpoints to two
        // different assets, joined by one cross-asset edge.
        crosschain_messages::Entity::insert(completed_message(92500, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92500),
            message_id: Set(92500),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(1_000u64))),
            dst_amount: Set(Some(BigDecimal::from(1_000u64))),
            token_src_address: Set(Some(token_dai.clone())),
            token_dst_address: Set(Some(token_native.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Conversion)),
            stats_processed: Set(0),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92500i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92500i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t1 = crosschain_transfers::Entity::find_by_id(92500i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let asset_a = t1.src_stats_asset_id.expect("source endpoint resolves");
        let asset_b = t1
            .dst_stats_asset_id
            .expect("destination endpoint resolves");
        assert_ne!(
            asset_a, asset_b,
            "a conversion transfer's two endpoints must not be merged"
        );

        let cross_edge =
            stats_asset_edges::Entity::find_by_id((1i64, 100i64, 1i32, asset_a, asset_b))
                .one(db)
                .await
                .unwrap()
                .expect("the conversion edge must exist");
        assert_eq!(cross_edge.transfers_count, 1);

        // Batch 2, a separate transaction: a `mirror` transfer joining the
        // SAME two tokens must merge the two components -- the cross-asset
        // edge collapse this batch's `merge_assets` call can actually see
        // (unlike the same-batch case, where the edge from transfer 1 is not
        // committed yet when transfer 2's merge runs).
        crosschain_messages::Entity::insert(completed_message(92501, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92501),
            message_id: Set(92501),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(Some(BigDecimal::from(500u64))),
            dst_amount: Set(Some(BigDecimal::from(500u64))),
            token_src_address: Set(Some(token_dai.clone())),
            token_dst_address: Set(Some(token_native.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            stats_processed: Set(0),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92501i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92501i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        // Exactly one of the two original assets survives.
        let a_row = stats_assets::Entity::find_by_id(asset_a)
            .one(db)
            .await
            .unwrap();
        let b_row = stats_assets::Entity::find_by_id(asset_b)
            .one(db)
            .await
            .unwrap();
        let winner = match (a_row.is_some(), b_row.is_some()) {
            (true, false) => asset_a,
            (false, true) => asset_b,
            other => panic!("expected exactly one survivor, got {other:?}"),
        };

        let t1_after = crosschain_transfers::Entity::find_by_id(92500i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let t2_after = crosschain_transfers::Entity::find_by_id(92501i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t1_after.src_stats_asset_id, Some(winner));
        assert_eq!(t1_after.dst_stats_asset_id, Some(winner));
        assert_eq!(t2_after.src_stats_asset_id, Some(winner));
        assert_eq!(t2_after.dst_stats_asset_id, Some(winner));

        let edges = stats_asset_edges::Entity::find()
            .filter(stats_asset_edges::Column::SrcStatsAssetId.eq(winner))
            .filter(stats_asset_edges::Column::DstStatsAssetId.eq(winner))
            .all(db)
            .await
            .unwrap();
        assert_eq!(
            edges.len(),
            1,
            "the cross-asset edge must collapse into exactly one self-edge, no PK violation"
        );
        assert_eq!(edges[0].transfers_count, 2);
        assert_eq!(edges[0].cumulative_amount, BigDecimal::from(1_500u64));
    }

    /// Same scenario as
    /// [`test_cross_asset_edge_collapsed_by_separate_batches_reports_the_contradiction`],
    /// but both transfers arrive in **one** `project_transfers_batch` call.
    /// Contradiction guard 2 cannot fire here (the conversion edge is not yet
    /// committed when the mirror transfer's merge runs within the same
    /// batch) -- guard 1's post-remap check is what catches this shape
    /// instead. The regression this guards is item 10e2 (ADR-011): the *data*
    /// outcome must be identical to the two-batch case regardless of which
    /// guard fires.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_cross_asset_edge_collapse_is_reported_the_same_way_within_one_batch() {
        let _db = init_db("test_cross_asset_edge_collapse_one_batch").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        let token_dai = [0x92u8; 20].to_vec();
        let token_native = [0x93u8; 20].to_vec();

        crosschain_messages::Entity::insert_many([
            completed_message(92510, 1, 100),
            completed_message(92511, 1, 100),
        ])
        .exec(db)
        .await
        .unwrap();
        crosschain_transfers::Entity::insert_many([
            crosschain_transfers::ActiveModel {
                id: Set(92510),
                message_id: Set(92510),
                bridge_id: Set(1),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(100),
                src_amount: Set(Some(BigDecimal::from(1_000u64))),
                dst_amount: Set(Some(BigDecimal::from(1_000u64))),
                token_src_address: Set(Some(token_dai.clone())),
                token_dst_address: Set(Some(token_native.clone())),
                asset_linkage: Set(Some(TransferAssetLinkage::Conversion)),
                stats_processed: Set(0),
                ..Default::default()
            },
            crosschain_transfers::ActiveModel {
                id: Set(92511),
                message_id: Set(92511),
                bridge_id: Set(1),
                index: Set(0),
                token_src_chain_id: Set(1),
                token_dst_chain_id: Set(100),
                src_amount: Set(Some(BigDecimal::from(500u64))),
                dst_amount: Set(Some(BigDecimal::from(500u64))),
                token_src_address: Set(Some(token_dai.clone())),
                token_dst_address: Set(Some(token_native.clone())),
                asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
                stats_processed: Set(0),
                ..Default::default()
            },
        ])
        .exec(db)
        .await
        .unwrap();

        db.transaction(|tx| {
            Box::pin(async move {
                crate::stats::projection::project_messages_batch(
                    tx,
                    &[(92510i64, 1i32), (92511i64, 1i32)],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                crate::stats::projection::project_transfers_batch(
                    tx,
                    &[92510i64, 92511i64],
                    &IndexedChains::AllIndexed,
                )
                .await?;
                Ok::<(), sea_orm::DbErr>(())
            })
        })
        .await
        .unwrap();

        let t1 = crosschain_transfers::Entity::find_by_id(92510i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let t2 = crosschain_transfers::Entity::find_by_id(92511i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();

        // Same outcome shape as the two-separate-batches case: one surviving
        // asset shared by both transfers, one self-edge summing both.
        let winner = t1.src_stats_asset_id.expect("identity must resolve");
        assert_eq!(t1.dst_stats_asset_id, Some(winner));
        assert_eq!(t2.src_stats_asset_id, Some(winner));
        assert_eq!(t2.dst_stats_asset_id, Some(winner));

        let edges = stats_asset_edges::Entity::find()
            .filter(stats_asset_edges::Column::SrcStatsAssetId.eq(winner))
            .filter(stats_asset_edges::Column::DstStatsAssetId.eq(winner))
            .all(db)
            .await
            .unwrap();
        assert_eq!(
            edges.len(),
            1,
            "must collapse into exactly one self-edge, no PK violation, whether the merge \
             happens within one batch or across two"
        );
        assert_eq!(edges[0].transfers_count, 2);
        assert_eq!(edges[0].cumulative_amount, BigDecimal::from(1_500u64));
    }

    /// A `conversion` transfer whose `amount_side` amount is absent must
    /// defer -- never borrow the opposite side's amount, unlike `mirror`.
    /// `stats_processed` stays `0` and nothing is written until the missing
    /// amount is supplied, at which point it is counted exactly once.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_conversion_amount_side_missing_defers_without_marking_processed() {
        let _db = init_db("test_conversion_amount_side_missing").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;

        let token_dai = [0x94u8; 20].to_vec();
        let token_native = [0x95u8; 20].to_vec();

        // `completed_message` sets `src_tx_hash`, so the source chain (1) is
        // indexed and `amount_side` will be `Source` -- but `src_amount` is
        // missing. A conversion transfer must not borrow `dst_amount` across
        // sides the way a mirror transfer's fallback would.
        crosschain_messages::Entity::insert(completed_message(92520, 1, 100))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(92520),
            message_id: Set(92520),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(1),
            token_dst_chain_id: Set(100),
            src_amount: Set(None),
            dst_amount: Set(Some(BigDecimal::from(2_000_000u64))),
            token_src_address: Set(Some(token_dai.clone())),
            token_dst_address: Set(Some(token_native.clone())),
            asset_linkage: Set(Some(TransferAssetLinkage::Conversion)),
            stats_processed: Set(0),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        let processed = db
            .transaction(|tx| {
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(
                        tx,
                        &[(92520i64, 1i32)],
                        &IndexedChains::AllIndexed,
                    )
                    .await?;
                    crate::stats::projection::project_transfers_batch(
                        tx,
                        &[92520i64],
                        &IndexedChains::AllIndexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(
            processed, 0,
            "a deferred transfer is neither counted nor skipped"
        );

        let t = crosschain_transfers::Entity::find_by_id(92520i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 0, "deferred, not skipped");
        assert_eq!(
            t.src_stats_asset_id, None,
            "no identity link while deferred"
        );
        assert_eq!(t.dst_stats_asset_id, None);
        assert!(
            stats_asset_edges::Entity::find()
                .all(db)
                .await
                .unwrap()
                .is_empty(),
            "no edge contribution while deferred"
        );

        // Supply the missing amount and re-project: must now be counted
        // exactly once, and the amount must be exactly the newly supplied
        // source amount -- nothing borrowed from the destination side.
        let mut active: crosschain_transfers::ActiveModel = t.into();
        active.src_amount = Set(Some(BigDecimal::from(1_000u64)));
        active.update(db).await.unwrap();

        let processed2 = db
            .transaction(|tx| {
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(
                        tx,
                        &[92520i64],
                        &IndexedChains::AllIndexed,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        assert_eq!(processed2, 1);

        let t2 = crosschain_transfers::Entity::find_by_id(92520i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t2.stats_processed, 1);
        assert!(t2.src_stats_asset_id.is_some());
        assert!(t2.dst_stats_asset_id.is_some());

        let edges = stats_asset_edges::Entity::find().all(db).await.unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].transfers_count, 1);
        assert_eq!(
            edges[0].cumulative_amount,
            BigDecimal::from(1_000u64),
            "the amount must come from the same side as amount_side (src), never borrowed \
             from dst"
        );
    }

    /// A late upsert that fills a previously missing token endpoint on an
    /// already-counted transfer links that token into the existing asset
    /// without recounting the transfer.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_late_endpoint_relinks_without_recounting() {
        let _db = init_db("test_late_endpoint_relinks_without_recounting").await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert(chains::ActiveModel {
            id: Set(900),
            name: Set("unindexed_dst".into()),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        // Chain 900 is unindexed for bridge 1 (present in the map, not in its set).
        let indexed = IndexedChains::from_pairs([(1, 1)]);

        crosschain_messages::Entity::insert(crosschain_messages::ActiveModel {
            id: Set(92180),
            bridge_id: Set(1),
            status: Set(MessageStatus::Initiated),
            init_timestamp: Set(Utc::now().naive_utc()),
            src_chain_id: Set(1),
            dst_chain_id: Set(Some(900)),
            src_tx_hash: Set(Some(vec![0xabu8; 32])),
            stats_processed: Set(0),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
        let addr_src = [0x77u8; 20].to_vec();
        crosschain_transfers::Entity::insert(transfer_active_model(
            92180,
            92180,
            1,
            1,
            900,
            Some(addr_src.clone()),
            None,
        ))
        .exec(db)
        .await
        .unwrap();

        let n = db
            .transaction(|tx| {
                let indexed = indexed.clone();
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(tx, &[92180i64], &indexed)
                        .await
                })
            })
            .await
            .unwrap();
        assert_eq!(
            n, 1,
            "single-known-side transfer to an unindexed chain counts now"
        );

        let t = crosschain_transfers::Entity::find_by_id(92180i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t.stats_processed, 1);
        let aid = t.src_stats_asset_id.unwrap();
        let tokens_before = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::StatsAssetId.eq(aid))
            .all(db)
            .await
            .unwrap();
        assert_eq!(
            tokens_before.len(),
            1,
            "only the known side is linked initially"
        );
        let edge_before = stats_asset_edges::Entity::find_by_id((1i64, 900i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge_before.transfers_count, 1);

        // Late upsert fills the previously-unknown destination token address
        // (mirrors what `crosschain_transfers_on_conflict`'s `COALESCE` would
        // produce on a later flush of the same canonical key).
        let addr_dst = [0x88u8; 20].to_vec();
        crosschain_transfers::Entity::update(crosschain_transfers::ActiveModel {
            id: Set(92180),
            token_dst_address: Set(Some(addr_dst.clone())),
            dst_amount: Set(Some(BigDecimal::from(10u64))),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();

        let n2 = db
            .transaction(|tx| {
                let indexed = indexed.clone();
                Box::pin(async move {
                    crate::stats::projection::project_transfers_batch(tx, &[92180i64], &indexed)
                        .await
                })
            })
            .await
            .unwrap();
        assert_eq!(n2, 0, "the repair path is not counted as newly processed");

        let t2 = crosschain_transfers::Entity::find_by_id(92180i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t2.stats_processed, 1, "marker must not change");
        assert_eq!(
            t2.src_stats_asset_id,
            Some(aid),
            "stays linked to the same asset"
        );
        assert_eq!(
            t2.dst_stats_asset_id,
            Some(aid),
            "stays linked to the same asset"
        );

        let tokens_after = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::StatsAssetId.eq(aid))
            .all(db)
            .await
            .unwrap();
        assert_eq!(
            tokens_after.len(),
            2,
            "the newly known side must now be linked too"
        );
        assert!(
            tokens_after
                .iter()
                .any(|t| t.chain_id == 900 && t.token_address == addr_dst)
        );

        let edge_after = stats_asset_edges::Entity::find_by_id((1i64, 900i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            edge_after.transfers_count, 1,
            "additive aggregate must not double count"
        );
        assert_eq!(
            edge_after.cumulative_amount, edge_before.cumulative_amount,
            "cumulative amount must be unchanged by the repair"
        );
    }

    /// coding-task-4b work item 5b: after `build_transfer` derives
    /// `token_dst_address` from the ICM message, a synthetic two-hop pair
    /// (`R1 -> Home -> R2`) must project as ONE asset with three token
    /// mappings, not two assets permanently refused on a chain collision.
    /// Hop 1's `token_dst_address` here is the Home *transferrer* address
    /// (the fixed value), which is exactly what hop 2's `token_src_address`
    /// also uses — so the two hops share a single token row on Home and
    /// never even need a merge.
    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_avalanche_multihop_pair_projects_as_one_asset_via_fixed_dst_address() {
        let _db =
            init_db("test_avalanche_multihop_pair_projects_as_one_asset_via_fixed_dst_address")
                .await;
        let conn = _db.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        chains::Entity::insert_many([1001, 1002, 1003].map(|id| chains::ActiveModel {
            id: Set(id),
            name: Set(format!("chain{id}")),
            ..Default::default()
        }))
        .exec(db)
        .await
        .unwrap();

        let tok_r1 = [0xd1u8; 20].to_vec();
        let tok_home = [0xd2u8; 20].to_vec(); // Home's transferrer address
        let tok_r2 = [0xd3u8; 20].to_vec();

        // Hop 1: R1(1001) -> Home(1002). token_dst_address = tok_home, the
        // Home transferrer -- exactly what the fixed `build_transfer` derives
        // from `TeleporterMessage.destinationAddress` for this hop.
        crosschain_messages::Entity::insert(completed_message(97010, 1001, 1002))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            97010,
            97010,
            1,
            1001,
            1002,
            Some(tok_r1.clone()),
            Some(tok_home.clone()),
        ))
        .exec(db)
        .await
        .unwrap();

        // Hop 2: Home(1002) -> R2(1003). token_src_address = tok_home, the
        // SAME address hop 1 linked -- so this hop extends the same asset
        // instead of forming (and later needing to merge) a second one.
        crosschain_messages::Entity::insert(completed_message(97011, 1002, 1003))
            .exec(db)
            .await
            .unwrap();
        crosschain_transfers::Entity::insert(transfer_active_model(
            97011,
            97011,
            1,
            1002,
            1003,
            Some(tok_home.clone()),
            Some(tok_r2.clone()),
        ))
        .exec(db)
        .await
        .unwrap();

        let indexed = IndexedChains::AllIndexed;
        for (mid, tid) in [(97010i64, 97010i64), (97011i64, 97011i64)] {
            db.transaction(|tx| {
                let indexed = indexed.clone();
                Box::pin(async move {
                    crate::stats::projection::project_messages_batch(tx, &[(mid, 1i32)], &indexed)
                        .await?;
                    crate::stats::projection::project_transfers_batch(tx, &[tid], &indexed).await?;
                    Ok::<(), sea_orm::DbErr>(())
                })
            })
            .await
            .unwrap();
        }

        let t1 = crosschain_transfers::Entity::find_by_id(97010i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let t2 = crosschain_transfers::Entity::find_by_id(97011i64)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            t1.src_stats_asset_id, t2.src_stats_asset_id,
            "both hops must resolve to ONE asset, not two"
        );
        assert_eq!(
            t1.dst_stats_asset_id, t2.dst_stats_asset_id,
            "both hops must resolve to ONE asset, not two"
        );
        let aid = t1.src_stats_asset_id.unwrap();

        let tokens = stats_asset_tokens::Entity::find()
            .filter(stats_asset_tokens::Column::StatsAssetId.eq(aid))
            .all(db)
            .await
            .unwrap();
        assert_eq!(
            tokens.len(),
            3,
            "the single surviving asset must hold all three token mappings (R1, Home, R2)"
        );
        assert_eq!(stats_assets::Entity::find().count(db).await.unwrap(), 1);

        // Per task Decision 8, multi-hop is counted per hop: two edges, each
        // with transfers_count = 1, not one collapsed edge.
        let edge1 = stats_asset_edges::Entity::find_by_id((1001i64, 1002i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge1.transfers_count, 1);
        let edge2 = stats_asset_edges::Entity::find_by_id((1002i64, 1003i64, 1i32, aid, aid))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(edge2.transfers_count, 1);
    }

    // --- upsert_token_info: token_icon is a patch (COALESCE), not an overwrite ---

    const TOKEN_ICON_X: &str = "https://icons.example/x.png";
    const TOKEN_ICON_Y: &str = "https://icons.example/y.png";

    fn token_upsert(address: &[u8], name: &str, icon: Option<Option<&str>>) -> tokens::ActiveModel {
        tokens::ActiveModel {
            chain_id: Set(1),
            address: Set(address.to_vec()),
            name: Set(Some(name.to_string())),
            symbol: Set(Some("TOK".to_string())),
            decimals: Set(Some(18)),
            token_icon: match icon {
                Some(icon) => Set(icon.map(str::to_string)),
                None => sea_orm::ActiveValue::NotSet,
            },
            ..Default::default()
        }
    }

    async fn stored_token(db: &sea_orm::DatabaseConnection, address: &[u8]) -> tokens::Model {
        tokens::Entity::find_by_id((1i64, address.to_vec()))
            .one(db)
            .await
            .unwrap()
            .expect("token row exists")
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn token_upsert_db_keeps_icon_when_incoming_icon_is_null() {
        let guard = init_db("token_upsert_db_keeps_icon").await;
        let conn = guard.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let ic = InterchainDatabase::new(conn.clone());
        let address = [0x71u8; 20];

        ic.upsert_token_info(token_upsert(&address, "First", Some(Some(TOKEN_ICON_X))))
            .await
            .unwrap();

        // `Set(None)`: a metadata refresh that found no icon.
        let after_none = ic
            .upsert_token_info(token_upsert(&address, "Second", Some(None)))
            .await
            .unwrap();
        assert_eq!(after_none.token_icon.as_deref(), Some(TOKEN_ICON_X));
        assert_eq!(
            after_none.name.as_deref(),
            Some("Second"),
            "the other columns are still refreshed"
        );

        // `NotSet`: the shape of the xDai native seed.
        let after_not_set = ic
            .upsert_token_info(token_upsert(&address, "Third", None))
            .await
            .unwrap();
        assert_eq!(after_not_set.token_icon.as_deref(), Some(TOKEN_ICON_X));
        assert_eq!(after_not_set.name.as_deref(), Some("Third"));

        let stored = stored_token(db, &address).await;
        assert_eq!(stored.token_icon.as_deref(), Some(TOKEN_ICON_X));
        assert_eq!(stored.name.as_deref(), Some("Third"));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn token_upsert_db_replaces_icon_when_incoming_icon_is_set() {
        let guard = init_db("token_upsert_db_replaces_icon").await;
        let conn = guard.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let ic = InterchainDatabase::new(conn.clone());
        let with_icon = [0x72u8; 20];
        let without_icon = [0x73u8; 20];

        ic.upsert_token_info(token_upsert(&with_icon, "A", Some(Some(TOKEN_ICON_X))))
            .await
            .unwrap();
        let replaced = ic
            .upsert_token_info(token_upsert(&with_icon, "A", Some(Some(TOKEN_ICON_Y))))
            .await
            .unwrap();
        assert_eq!(replaced.token_icon.as_deref(), Some(TOKEN_ICON_Y));
        assert_eq!(
            stored_token(db, &with_icon).await.token_icon.as_deref(),
            Some(TOKEN_ICON_Y)
        );

        // A token that had no icon gets one.
        ic.upsert_token_info(token_upsert(&without_icon, "B", Some(None)))
            .await
            .unwrap();
        let filled = ic
            .upsert_token_info(token_upsert(&without_icon, "B", Some(Some(TOKEN_ICON_X))))
            .await
            .unwrap();
        assert_eq!(filled.token_icon.as_deref(), Some(TOKEN_ICON_X));
        assert_eq!(
            stored_token(db, &without_icon).await.token_icon.as_deref(),
            Some(TOKEN_ICON_X)
        );
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn token_upsert_db_returns_the_persisted_row() {
        let guard = init_db("token_upsert_db_returns_row").await;
        let conn = guard.client();
        let db = conn.as_ref();
        seed_minimal_bridge(db).await;
        let ic = InterchainDatabase::new(conn.clone());
        let address = [0x74u8; 20];

        // The insert path.
        let inserted = ic
            .upsert_token_info(token_upsert(&address, "First", Some(Some(TOKEN_ICON_X))))
            .await
            .unwrap();
        assert_eq!(inserted, stored_token(db, &address).await);

        // The conflict path, where the icon is kept: the returned row is the
        // merged one, not the incoming values.
        let updated = ic
            .upsert_token_info(token_upsert(&address, "Second", Some(None)))
            .await
            .unwrap();
        assert_eq!(updated.token_icon.as_deref(), Some(TOKEN_ICON_X));
        assert_eq!(updated, stored_token(db, &address).await);
    }

    #[test]
    fn test_stats_chains_sql_excludes_the_invalidated_status() {
        use sea_orm::ActiveEnum;

        assert_eq!(MessageStatus::Invalidated.to_value(), "invalidated");
        assert!(super::STATS_CHAINS_MESSAGE_USER_COUNTS_SQL.contains("'invalidated'"));
        assert!(super::STATS_CHAINS_TRANSFER_USER_COUNTS_SQL.contains("'invalidated'"));
    }

    #[tokio::test]
    #[ignore = "needs database to run"]
    async fn test_stats_chains_excludes_invalidated_messages_and_their_transfers() {
        use interchain_indexer_entity::bridges;

        let _db = init_db("stats_chains_excludes_invalidated").await;
        let conn = _db.client();
        let interchain_db = InterchainDatabase::new(conn.clone());
        let (c1, c2) = (92_001i64, 92_002i64);

        chains::Entity::insert_many([
            chains::ActiveModel {
                id: Set(c1),
                name: Set("inv_c1".to_string()),
                ..Default::default()
            },
            chains::ActiveModel {
                id: Set(c2),
                name: Set("inv_c2".to_string()),
                ..Default::default()
            },
        ])
        .exec(conn.as_ref())
        .await
        .unwrap();
        bridges::Entity::insert(bridges::ActiveModel {
            id: Set(1),
            name: Set("inv_bridge".to_string()),
            enabled: Set(true),
            ..Default::default()
        })
        .exec(conn.as_ref())
        .await
        .unwrap();

        let message =
            |id: i64, status: MessageStatus, sender: u8| crosschain_messages::ActiveModel {
                id: Set(id),
                bridge_id: Set(1),
                status: Set(status),
                src_chain_id: Set(c1),
                dst_chain_id: Set(Some(c2)),
                sender_address: Set(Some(vec![sender; 20])),
                recipient_address: Set(None),
                stats_processed: Set(0),
                ..Default::default()
            };
        crosschain_messages::Entity::insert_many([
            message(1, MessageStatus::Invalidated, 0x0A),
            message(2, MessageStatus::Completed, 0x0B),
        ])
        .exec(conn.as_ref())
        .await
        .unwrap();
        crosschain_transfers::Entity::insert(crosschain_transfers::ActiveModel {
            id: Set(1),
            message_id: Set(1),
            bridge_id: Set(1),
            index: Set(0),
            token_src_chain_id: Set(c1),
            token_dst_chain_id: Set(c2),
            src_amount: Set(Some(BigDecimal::from(1u64))),
            dst_amount: Set(Some(BigDecimal::from(1u64))),
            token_src_address: Set(Some(vec![0x11; 20])),
            token_dst_address: Set(Some(vec![0x11; 20])),
            sender_address: Set(Some(vec![0x0C; 20])),
            recipient_address: Set(None),
            stats_processed: Set(0),
            asset_linkage: Set(Some(TransferAssetLinkage::Mirror)),
            ..Default::default()
        })
        .exec(conn.as_ref())
        .await
        .unwrap();

        interchain_db.recompute_stats_chains().await.unwrap();
        let row = stats_chains::Entity::find_by_id(c1)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.unique_message_users_count, 1,
            "only the completed sender"
        );
        assert_eq!(row.unique_transfer_users_count, 0);

        // The message is revived: it counts again at the next recompute.
        crosschain_messages::Entity::update_many()
            .col_expr(
                crosschain_messages::Column::Status,
                sea_orm::sea_query::Expr::val("initiated")
                    .cast_as(sea_orm::sea_query::Alias::new("message_status")),
            )
            .filter(crosschain_messages::Column::Id.eq(1))
            .exec(conn.as_ref())
            .await
            .unwrap();
        interchain_db.recompute_stats_chains().await.unwrap();
        let row = stats_chains::Entity::find_by_id(c1)
            .one(conn.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.unique_message_users_count, 2);
        assert_eq!(row.unique_transfer_users_count, 1);
    }
}
