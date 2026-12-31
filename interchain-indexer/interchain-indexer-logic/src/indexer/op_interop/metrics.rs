// SPDX-License-Identifier: LicenseRef-Blockscout

use lazy_static::lazy_static;
use prometheus::{IntCounterVec, IntGaugeVec, register_int_counter_vec, register_int_gauge_vec};

// OP interop metrics. Keep labels low-cardinality: bridge_id, chain_id and a
// closed set of reasons. Wrong-version drops are not here: they use the shared
// `crate::indexer::metrics::LOGS_DROPPED_WRONG_VERSION_TOTAL` with
// `protocol = "op_interop"`.
lazy_static! {
    /// Interop logs decoded, by event. `event` is a closed set:
    /// `sent_message`, `executing_message`, `relayed_message`, `send_eth`,
    /// `relay_eth`, `message_expired`, `refund_eth`,
    /// `undelivered_message_exported`.
    ///
    /// Counted per processing attempt, so a retried or rescanned block counts
    /// again. A log that only the finality reader saw is not counted. On one
    /// chain, `relayed_message` should grow together with
    /// `raw_executions_total{origin="messenger"}`; a persistent gap means the
    /// inbox event changed shape.
    pub static ref OP_INTEROP_EVENTS_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_events_total",
        "OP interop logs decoded, by event",
        &["bridge_id", "chain_id", "event"],
    )
    .unwrap();

    /// Messages not indexed because their other endpoint is outside this
    /// bridge. `reason` is a closed set: `destination_not_configured`,
    /// `destination_out_of_range`, `source_not_configured`,
    /// `source_out_of_range`. A skip creates no buffer entry and is not an
    /// error.
    pub static ref OP_INTEROP_SKIPPED_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_skipped_total",
        "OP interop messages skipped because the other chain is not part of the bridge",
        &["bridge_id", "chain_id", "reason"],
    )
    .unwrap();

    /// Every `CrossL2Inbox` `ExecutingMessage` indexed as a ledger row, by the
    /// origin in its identifier. `origin` is a closed set: `messenger` (the
    /// messenger's own executions and pull reads of messenger logs) and
    /// `foreign` (reads of any other contract's log). Counted per processing
    /// attempt, so a retried or rescanned block counts again; a failed write
    /// still counts (write failures show in the failure-ledger metrics). Per
    /// chain, `messenger` minus the relays that found a candidate
    /// (`events_total{event="relayed_message"}` minus
    /// `relays_unpaired_total`) is the number of messenger-origin pull reads.
    pub static ref OP_INTEROP_RAW_EXECUTIONS_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_raw_executions_total",
        "OP interop CrossL2Inbox ExecutingMessage logs indexed as ledger rows, by identifier origin",
        &["bridge_id", "chain_id", "origin"],
    )
    .unwrap();

    /// `RelayedMessage` logs with no candidate in their relay window (no
    /// messenger-origin `ExecutingMessage` of their source chain since the
    /// previous relay). The message still completes; only its
    /// `executing_message` detail is missing. Zero is the expected value.
    pub static ref OP_INTEROP_RELAYS_UNPAIRED_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_relays_unpaired_total",
        "OP interop relays indexed without a paired ExecutingMessage",
        &["bridge_id", "chain_id"],
    )
    .unwrap();

    /// kind: unrecognized_payload, send_eth_missing, send_eth_unpaired,
    /// send_eth_mismatch, relay_eth_missing, relay_eth_mismatch. Zero is the
    /// expected value. The two relay kinds are counted once per completing
    /// consolidation (a provisional re-flush does not count the same pair
    /// again); the other four are counted per ingestion of the transaction, so
    /// a retried or rescanned block counts them again.
    pub static ref OP_INTEROP_ETH_TRANSFER_ANOMALIES_TOTAL: IntCounterVec =
        register_int_counter_vec!(
            "interchain_indexer_op_interop_eth_transfer_anomalies_total",
            "OP interop ETH transfer payloads or bridge events that disagree with the expected shape",
            &["bridge_id", "kind"],
        )
        .unwrap();

    /// Observations that contradict what the buffer already holds. `kind` is
    /// a closed set: `duplicate_leg` (a second **confirmed** log for a side
    /// that already holds a confirmed one; impossible on a canonical chain, both
    /// are kept; also counted after an L1 reorg, until the finality reader
    /// retracts the orphan), `key_collision` (two message hashes under one 64-bit buffer
    /// key; the later leg is dropped) and `identifier_mismatch` (a relay has
    /// candidates but none points at the indexed source log; nothing is nested
    /// or linked; counted once per completing consolidation). Zero is the
    /// expected value.
    pub static ref OP_INTEROP_LEG_CONFLICTS_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_leg_conflicts_total",
        "OP interop observations that conflict with the buffered message",
        &["bridge_id", "kind"],
    )
    .unwrap();

    /// OP interop ledger rows retracted by the confirmation sweep (ADR-022) or
    /// by the overlay after an unsafe reorg (ADR-026).
    /// `event_kind` is a closed set, the ledger's: `sent_message`,
    /// `relayed_message`, `executing_message`, `message_expired`,
    /// `refund_eth`, `undelivered_message_exported`.
    pub static ref OP_INTEROP_LEGS_RETRACTED_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_legs_retracted_total",
        "OP interop ledger rows retracted by the confirmation sweep or the overlay",
        &["bridge_id", "chain_id", "event_kind"],
    )
    .unwrap();

    /// The OP confirmation sweep's frontier per chain: the end of the last
    /// confirmed realtime range whose failures are recorded. The sweep never
    /// looks above it; it trails the confirmation tag head by up to one batch.
    pub static ref OP_INTEROP_SWEEP_FRONTIER: IntGaugeVec = register_int_gauge_vec!(
        "interchain_indexer_op_interop_sweep_frontier",
        "OP interop confirmation sweep frontier per chain",
        &["bridge_id", "chain_id"],
    )
    .unwrap();

    /// The finality reader's frontier per chain: every block at or below it was
    /// read again at `finalized` and applied (ADR-025). A frontier that stands
    /// still while the `finalized` head moves is the alert.
    pub static ref OP_INTEROP_FINALITY_FRONTIER: IntGaugeVec = register_int_gauge_vec!(
        "interchain_indexer_op_interop_finality_frontier",
        "OP interop finality reader frontier per chain",
        &["bridge_id", "chain_id"],
    )
    .unwrap();

    /// Ledger rows the finality reader retracted because their log is not on
    /// the final chain (ADR-025). `event_kind` is the ledger's closed set. Zero
    /// is the expected value.
    pub static ref OP_INTEROP_LEGS_ORPHANED_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_legs_orphaned_total",
        "OP interop confirmed ledger rows that are not on the final chain",
        &["bridge_id", "chain_id", "event_kind"],
    )
    .unwrap();

    /// Finality reader ticks that failed, by `stage`: `head` (the `finalized`
    /// head), `fetch` (`eth_getLogs` and its hash check), `strict` (the read by
    /// block hash), `compare`, `apply`, `settle`, `flush`, `retract`, `cursor`.
    pub static ref OP_INTEROP_FINALITY_ERRORS_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_finality_errors_total",
        "OP interop finality reader failures, by stage",
        &["bridge_id", "chain_id", "stage"],
    )
    .unwrap();

    /// Overlay ticks that failed a step, by `stage`: `head` (latest, the tag
    /// head, or a block hash the comparison needs), `fetch` (`eth_getLogs`),
    /// `process` (the overlay write or apply), `settle` (the retraction of
    /// replaced rows), `sweep`. An answer from a node that is behind or on
    /// another fork counts too, so behind a balancer it grows all the time
    /// (ADR-026). Never retried by the failure ledger: the confirmed stream
    /// delivers the same logs later.
    pub static ref OP_INTEROP_OVERLAY_ERRORS_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_overlay_errors_total",
        "OP interop overlay tick steps that failed",
        &["bridge_id", "chain_id", "stage"],
    )
    .unwrap();

    /// Overlay ticks that found a block they had seen above `safe` replaced
    /// (ADR-026).
    pub static ref OP_INTEROP_UNSAFE_REORGS_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_unsafe_reorgs_total",
        "OP interop overlay ticks that found a replaced unsafe block",
        &["bridge_id", "chain_id"],
    )
    .unwrap();

    /// OP interop rows `expired` after the expiry job proved them (ADR-023),
    /// counted at the first flush, which may be provisional; `chain_id` is
    /// the destination. A re-proven leftover of an already `expired` message
    /// may count again.
    pub static ref OP_INTEROP_MESSAGES_EXPIRED_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_messages_expired_total",
        "OP interop messages the expiry job moved to expired",
        &["bridge_id", "chain_id"],
    )
    .unwrap();

    /// A provisional OP interop `expired` overturned by a valid relay (one at
    /// or before the deadline) read after it: the named rare cases of a replaced
    /// unsafe destination block, a pool node on another fork, or an endpoint
    /// that clamps `eth_getLogs`. `chain_id` is the destination. Counted by the
    /// completing consolidation, so a maintenance commit that fails and is
    /// retried counts it again. Zero is the expected value.
    pub static ref OP_INTEROP_EXPIRY_REVOKED_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_expiry_revoked_total",
        "OP interop provisional expiries overturned by a valid relay",
        &["bridge_id", "chain_id"],
    )
    .unwrap();

    /// Failures of the expiry job. `stage` is a closed set: `load` (its
    /// `chain_id` is empty: the load is per bridge), `gate`, `head`, `alter`,
    /// `confirm`, `flush`, `missing_entry`.
    pub static ref OP_INTEROP_EXPIRY_ERRORS_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_expiry_errors_total",
        "OP interop expiry job failures, by stage",
        &["bridge_id", "chain_id", "stage"],
    )
    .unwrap();

    /// Open (`initiated`) messages the expiry job tracks, per destination.
    /// Grows with unrelayed messages, about 100 B of memory each.
    pub static ref OP_INTEROP_EXPIRY_QUEUE_ITEMS: IntGaugeVec = register_int_gauge_vec!(
        "interchain_indexer_op_interop_expiry_queue_items",
        "OP interop open messages the expiry job tracks, per destination",
        &["bridge_id", "chain_id"],
    )
    .unwrap();

    /// Provisional expiries waiting for the confirmed and final frontier, plus
    /// missing-entry rows parked for it.
    pub static ref OP_INTEROP_EXPIRY_HELD_ITEMS: IntGaugeVec = register_int_gauge_vec!(
        "interchain_indexer_op_interop_expiry_held_items",
        "OP interop provisional expiries waiting for the confirmed and final frontier",
        &["bridge_id", "chain_id"],
    )
    .unwrap();

    /// Due items checked, by `outcome`: `expired`, `rescheduled`, `dropped`,
    /// `missing_entry`.
    pub static ref OP_INTEROP_EXPIRY_CHECKS_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_expiry_checks_total",
        "OP interop due expiry items checked, by outcome",
        &["bridge_id", "chain_id", "outcome"],
    )
    .unwrap();

    /// Held entries confirmed final, once `finalized` passed the deadline on the
    /// destination.
    pub static ref OP_INTEROP_EXPIRY_CONFIRMED_TOTAL: IntCounterVec = register_int_counter_vec!(
        "interchain_indexer_op_interop_expiry_confirmed_total",
        "OP interop held provisional expiries confirmed final",
        &["bridge_id", "chain_id"],
    )
    .unwrap();

    /// The clock block the last expiry check selected by, `U` or `F'` after
    /// its refresh; a tick skipped by a backoff or with no clock keeps the
    /// last value. Compare with `sweep_frontier` and `finality_frontier`.
    pub static ref OP_INTEROP_EXPIRY_CLOCK_BLOCK: IntGaugeVec = register_int_gauge_vec!(
        "interchain_indexer_op_interop_expiry_clock_block",
        "OP interop expiry job clock block of the last check, per destination",
        &["bridge_id", "chain_id"],
    )
    .unwrap();
}
