# ADR-023: OP Interop Expiry Is A Terminal Status, Proven By The Destination Frontier

**Date:** 2026-12-02

**Authors:** @EvgenKor

**Status:** Accepted

## Scope

Part 1 (decisions 1-5): the `expired` status and the clock job that proves it
from the destination chain's confirmed block time. Part 2 (decisions 6-10): the
on-chain proof (`MessageExpired`), the refund attribute, the exporter event, and
the channel that attaches late evidence to an already-stored message.

## Context

- The product spec has a status `expired`: a message that passed its expiry
  time without a valid executing message. It is terminal, reachable from
  initiated, relayable and relay-reverted, and "clearly permanent".
- Nothing happens on chain at the deadline. No log marks the moment, so no
  event can drive the status; only time passing on the destination chain can.
- ADR-021 decision 3 allowed only non-terminal extensions and named
  `expired` as a value never to add.
- Mapping it to `failed` would merge two spec outcomes: with `expired` nothing
  failed and nothing was executed.

## Decision

1. **`expired` is a terminal extension.** It amends ADR-021 decision 3: a
   protocol may add a terminal value when its lifecycle defines a terminal
   outcome that is neither base meaning. `MessageStatus::is_terminal` returns
   `true` for it, so the upsert guard, the unsettled overwrite and eviction
   treat it as final with no further edit. It is not counted in stats:
   `finalized_message_stats_condition` admits only `completed` and, for AMB,
   `failed`.
2. **The deadline is computed once, at ingestion.** `expiry_deadline` = the
   `SentMessage` block timestamp + `expiry_window_secs` (default 7 days, the
   protocol's `EXPIRY_WINDOW`). It is stored in the source leg of the buffer
   entry and shown in `extra.op_interop.expiry_deadline`. The job and the fold
   read that stored value, never `init_timestamp + window`, so a changed window
   applies only to messages read afterwards.
3. **The gate.** For a destination `d`, the job acts only when `d`'s catch-up
   is complete with no open failed block, and then reads the timestamp of the
   block `F` = `ChainProgress.sweep_frontier`. A message expires when its
   deadline is strictly before `ts(F)`: a relay at exactly the deadline is
   still valid. This is sound because every destination block at or below `F`
   was read by the confirmed stream (realtime up to `F`, catch-up below the
   realtime start, no failure still open), and `F` is raised only after the
   buffer actions of those batches. A valid relay (`exec_ts <= ts(F)`) is
   therefore already in the entry or in the database. The clock is the
   destination's own block time, never the wall clock.
4. **The job writes through the buffer.** It puts a clock fact
   (`Message.clock_expiry`) into the existing entries with
   `alter_existing_durably` and runs one maintenance cycle. `lifecycle::status`
   turns the fact into `Expired` for a confirmed active source with no active
   relay; the entry is final and terminal, so it is flushed and evicted. The
   status is never written directly, except the fallback for a selected row
   that has no entry in either tier (not expected: an `initiated` message is
   never final and cold entries are never deleted), which is counted as
   `missing_entry`.
5. **Concurrency.**

   | Situation | Result |
   | --- | --- |
   | A relay is already in the entry (read, not flushed) | The fold sees it: `completed` or `pending_finality`, never `expired`; the completing consolidation reports `expired_and_relayed` |
   | An `initiated` flush arrives after `expired` (a rescan of the source block) | The terminal guard keeps `expired`; the fresh source-only entry is not selected again, because the row is no longer `initiated` |
   | Ingestion or maintenance runs during the job | `alter_existing_durably` holds the maintenance lock; the job serializes with them |
   | A crash between the alter and the flush | The fact is persisted with the entry; the next tick finds the row still `initiated`, re-applies and flushes |

6. **`MessageExpired` is a second proof of `expired`.** The source messenger
   emits `MessageExpired(messageHash, undeliveredAt)`. It implies the PRD
   condition: the destination's `UndeliveredMessageExporter` reverts on a
   relayed message and stamps `undeliveredAt` with its own `block.timestamp`;
   `expireMessage` on the source requires `undeliveredAt > sentAt +
   expiryPeriod`; and `expiryPeriod` (8 days) exceeds the protocol's
   `EXPIRY_WINDOW` (7 days). So at a destination time past the deadline the
   message had no relay, and a later relay would be invalid. The fold accepts
   either proof (`ExpiryEvidence`: the clock condition or `onchain`) for a
   confirmed active source with no active relay; an active relay still wins.
   OP interop writes no `failed` at all.
7. **Facts enter the entry from the confirmed read only.** `MessageExpired` and
   `RefundETH` become `Message.expired_onchain` / `Message.refund` only in
   `ReadMode::Confirmed` (`TxAction::Expire` / `Refund`). The overlay writes
   their provisional ledger rows and nothing else, because a terminal status
   must never come from a block that can still be replaced (ADR-021 decision
   10). The confirmed read later upserts the rows `confirmed`, or the sweep's
   ledger step retracts them; the sweep needs no change. Two different logs for
   one fact keep the first in content order (block number, log index, block
   hash) and report `duplicate_leg`.
8. **`RefundETH` is an attribute; `UndeliveredMessageExported` is ledger-only.**
   `RefundETH` becomes `extra.op_interop.refund`; the status stays `expired`.
   `UndeliveredMessageExported` (on the destination) is recorded in the ledger
   only, because it carries no time condition, takes its fields as arguments,
   can name a message that does not exist, and can occur several times for one
   message. All three late events have `op_interop_events` rows linked by
   `(message_id, message_hash)`, written at ingestion with the batch's state;
   the flush never writes them.
9. **The channel is generalized to detached evidence.** The clock job expires
   and evicts a message about 7 days after the send; `MessageExpired` comes 8+
   days after it and `RefundETH` later still, so they land in a fresh entry with
   no source, which never consolidates. `Consolidate::detached_evidence`
   (formerly `detached_confirmations`, ADR-015 decision 2) now returns a
   `DetachedEvidence`: confirmations (xDai), and a `protocol_metadata` patch
   merged into the stored row with the flush's one-level-deep rule under
   `op_interop` (`persistence::merged_metadata_sql`, shared with the upsert).
   The attach never writes a status, never inserts a row, never touches stats;
   a key is resolved when it has a stored row and the entry held nothing else
   (`evidence_only`). An entry that also holds a relay is patched but kept.
10. **A protocol-impossible `MessageExpired` for a `completed` message** is
    attached to `extra` and the status stays: the terminal guard and the fold
    both keep `completed`, and the completing consolidation reports
    `expired_and_relayed`.

## Alternatives Considered

### Alternative 1: Compute expiry at read time

**Pros:**
- No job and no write.

**Cons:**
- The status would change with no change in the data, invisible to status
  filters and to stats.

### Alternative 2: A direct `UPDATE` of the canonical row

**Pros:**
- Simple.

**Cons:**
- The buffer entry is never evicted and stays `initiated` in
  `pending_messages`.
- It races a relay that was read but not yet flushed.
- The stored status would differ from the fold.

### Alternative 3: Wall-clock expiry

**Pros:**
- No RPC call.

**Cons:**
- A lagging or stopped indexer would expire messages whose valid relay it had
  not read yet.

### Alternative 4: `failed` with a reason in `extra`

**Pros:**
- No new status value.

**Cons:**
- Rejected against the product spec: it merges two outcomes.

## Consequences

### Positive

- `expired` is a first-class, terminal, never-counted status, derived by the
  same fold as every other status.

### Negative

- Not closed:
  - a reorg below the confirmation tag (ADR-021 decision 10);
  - no expiry towards a destination with an unfinished catch-up or any open
    failure (delayed, never wrong);
  - a source never indexed (below the scan floor) leaves its late entry in
    `pending_messages` forever, as a relay-only entry does today;
  - a changed window applies to messages read afterwards;
  - on a database with old unrelayed messages, they all expire on the first
    tick after deployment;
  - the frontend must show `expired` before the backend is deployed (ADR-021
    decision 8; no runtime switch, decided).

### Neutral

- Messages stored before this change have no deadline and never expire.

## Enforcement

- `expiry.rs`: `test_expiry_gate_and_the_strict_deadline`,
  `test_expiry_a_relay_already_in_the_entry_wins`,
  `test_expiry_runs_in_batches_until_nothing_is_left`,
  `test_expiry_a_rescan_keeps_expired_and_is_not_reselected`,
  `test_expiry_scope_and_the_no_entry_fallback`,
  `test_expiry_a_head_error_changes_nothing_and_recovers`,
  `test_expiry_window_setting_flows_into_the_deadline`.
- `lifecycle.rs`: `test_status_table_clock_expiry`,
  `test_status_table_onchain_expiry`.
- `indexer.rs`: `test_late_message_expired_without_clock_expires_the_message`,
  `test_late_backward_catch_up_order_refund_expire_send`,
  `test_late_refund_without_a_source_never_makes_a_row`,
  `test_late_export_before_a_relay_is_ledger_only`,
  `test_late_overlay_facts_write_only_provisional_ledger_rows`,
  `test_late_overlay_fact_in_a_replaced_block_is_retracted_by_the_sweep`,
  `test_late_expired_message_and_its_transfer_are_never_counted`.
- `expiry.rs`: `test_expiry_then_late_message_expired_and_refund_attach_to_the_row`.
- `message_buffer/maintenance.rs`:
  `test_detached_metadata_patch_merges_one_level_deep_and_resolves`,
  `test_detached_metadata_patch_keeps_non_evidence_only_and_never_inserts`.
- `message_buffer/persistence.rs`:
  `test_crosschain_messages_on_conflict_rendered_sql_is_pinned`.
- `interchain-indexer-entity/src/manual/mod.rs`:
  `test_message_status_is_terminal_only_for_completed_failed_and_expired`.
- `database.rs`: `test_stats_gate_never_counts_an_expired_op_interop_message`.

## References

- ADR-015 (amended by decision 9), ADR-018, ADR-021, ADR-022
- `interchain-indexer-logic/src/indexer/op_interop/expiry.rs`
- `interchain-indexer-logic/src/indexer/op_interop/lifecycle.rs`
- `interchain-indexer-logic/src/indexer/op_interop/consolidation.rs`
  (`detached_evidence`, `lifecycle_row`)
- `interchain-indexer-logic/src/message_buffer/persistence.rs`
  (`attach_detached_evidence`, `merged_metadata_sql`)
