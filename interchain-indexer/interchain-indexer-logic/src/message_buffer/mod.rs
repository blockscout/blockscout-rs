// SPDX-License-Identifier: LicenseRef-Blockscout

mod buffer;
mod buffer_item;
mod cursor;
mod maintenance;
mod metrics;
mod persistence;
mod types;

pub use buffer::MessageBuffer;
pub(crate) use persistence::LedgerEvent;
pub use types::{Consolidate, ConsolidatedMessage, DestinationExecution, DetachedEvidence, Key};

pub(crate) fn token_keys_from_flushed_for_enrichment(
    flushed: &[ConsolidatedMessage],
) -> Vec<(i64, Vec<u8>)> {
    persistence::token_keys_from_flushed_for_enrichment(flushed)
}

/// A writer of `op_interop_events`, shared by the maintenance flush (which uses
/// this same function) and OP interop ingestion (ADR-020). The writers of the
/// table are the two upserts and `retract_op_interop_events`.
pub(crate) async fn upsert_op_interop_events(
    db: &impl sea_orm::ConnectionTrait,
    legs: Vec<interchain_indexer_entity::op_interop_events::ActiveModel>,
) -> Result<(), sea_orm::DbErr> {
    persistence::upsert_op_interop_events(db, legs).await
}

/// The finality reader's upsert: `confirmed` from any state (ADR-025).
pub(crate) async fn upsert_final_op_interop_events(
    db: &impl sea_orm::ConnectionTrait,
    legs: Vec<interchain_indexer_entity::op_interop_events::ActiveModel>,
) -> Result<(), sea_orm::DbErr> {
    persistence::upsert_final_op_interop_events(db, legs).await
}

/// The confirmed ledger rows of a block range (the finality reader, ADR-025).
pub(crate) async fn confirmed_op_interop_events(
    db: &impl sea_orm::ConnectionTrait,
    bridge_id: i32,
    chain_id: i64,
    from: i64,
    to: i64,
) -> Result<Vec<LedgerEvent>, sea_orm::DbErr> {
    persistence::confirmed_op_interop_events(db, bridge_id, chain_id, from, to).await
}

/// The messages among `ids` that are settled (ADR-025).
pub(crate) async fn settled_op_interop_messages(
    db: &impl sea_orm::ConnectionTrait,
    bridge_id: i32,
    ids: &[i64],
) -> Result<std::collections::HashSet<i64>, sea_orm::DbErr> {
    persistence::settled_op_interop_messages(db, bridge_id, ids).await
}

// Internal re-exports for sibling submodules (maintenance, persistence).
use buffer_item::{BufferItem, BufferItemVersion};

/// Provisional ledger rows the confirmation sweep may retract (ADR-022).
pub(crate) async fn provisional_op_interop_events(
    db: &impl sea_orm::ConnectionTrait,
    bridge_id: i32,
    chain_id: i64,
    frontier: i64,
    limit: i64,
) -> Result<Vec<LedgerEvent>, sea_orm::DbErr> {
    persistence::provisional_op_interop_events(db, bridge_id, chain_id, frontier, limit).await
}

/// Marks ledger rows in state `from` `retracted` (the confirmation sweep,
/// ADR-022; the finality reader, ADR-025).
pub(crate) async fn retract_op_interop_events(
    db: &impl sea_orm::ConnectionTrait,
    bridge_id: i32,
    chain_id: i64,
    from: crate::protocol_metadata::OpInteropEventState,
    keys: &[(Vec<u8>, i64)],
) -> Result<u64, sea_orm::DbErr> {
    persistence::retract_op_interop_events(db, bridge_id, chain_id, from, keys).await
}
