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
   `failed`. *Amended 2026-12-09:* that gate covers the finalized-message
   projection only. The `stats_chains` user counts have no status filter
   except `invalidated`, so the users of an `expired` message count there
   (ADR-022 decision 9).
2. **The deadline is computed once, at ingestion.** `expiry_deadline` = the
   `SentMessage` block timestamp + `expiry_window_secs` (default 7 days, the
   protocol's `EXPIRY_WINDOW`). It is stored in the source leg of the buffer
   entry and shown in `extra.op_interop.expiry_deadline`. The job and the fold
   read that stored value, never `init_timestamp + window`, so a changed window
   applies only to messages read afterwards.
3. **The gate.** For a destination `d`, the job acts only when `d`'s catch-up
   is complete with no open failed block, and then reads the timestamp of the
   block `F` = `ChainProgress.sweep_frontier` (loaded before the failure
   check, see the "not closed" list). A message expires when its deadline is
   strictly before `ts(F)`: a relay at exactly the deadline is still valid.
   Candidates are bounded below by the scan floor: only messages with
   `init_timestamp >= floor_time(d)` are considered, where `floor_time(d)` is
   the block timestamp of `d`'s configured `start_block` (fetched once per run
   and cached). Catch-up covers only `[start_block(d), F]`, and a valid relay
   has `exec_ts >= init_ts`, so a message sent before `floor_time(d)` could
   have been relayed below the scan floor, in a block never read; it stays
   `initiated`, the conservative choice. A candidate sent at or after
   `floor_time(d)` can only have been relayed at or after it. This is sound because every destination block at or below `F`
   was read by the confirmed stream (realtime up to `F`, catch-up below the
   realtime start, no failure still open), and `F` is raised only after the
   buffer actions of those batches. A valid relay (`exec_ts <= ts(F)`) is
   therefore already in the entry or in the database. The clock is the
   destination's own block time, never the wall clock.

   *Amended 2026-12-07:* "in the entry" must survive a restart. A hot entry
   holds the catch-up cursor at its block, but the catch-up completion write
   (`mark_catchup_complete`) moved the cursor below every block of the
   finished catch-up, past those entries, and a relay read before its source
   is not written anywhere until `hot_ttl`. A restart within that window
   lost it, and the job later expired a delivered message (a lost source
   left its message `initiated` for good instead). OP streams now pass
   `LogStream::before_catchup_complete`, which writes every hot entry to
   `pending_messages` (`MessageBuffer::persist_hot`) before the completion
   write and is retried until it succeeds. Avalanche, AMB and xDai do not
   pass it and keep the window, where a lost entry leaves a message
   `initiated`.

   *Amended 2026-12-09:* the hook first runs one maintenance cycle
   (`MessageBuffer::run`), then `persist_hot`. Startup never loads
   `pending_messages` on its own, so without the cycle a message that the last
   catch-up batch made ready (its relay read earlier, its source last) waited
   there for a later event of the same key, and a stop right after the
   completion write left it unpublished for good. The completion write is
   itself retried until it succeeds (`persist_catchup_complete`); before, one
   failed write kept this gate closed for the destination until a restart.
4. **The job writes through the buffer.** It puts a clock fact
   (`Message.clock_expiry`) into the existing entries with
   `alter_existing_durably` and runs one maintenance cycle. `lifecycle::status`
   turns the fact into `Expired` for a confirmed active source with no active
   relay; the entry is final and terminal, so it is flushed and evicted. The
   status is never written directly, except the fallback for a selected row
   that has no entry in either tier (not expected: an `initiated` message is
   never final and cold entries are never deleted), which is counted as
   `missing_entry`.

   *Amended 2026-12-07:* the fact goes in only where it proves expiry now
   (`Message::prove_clock_expiry`: the entry folds to `expired` with it and
   did not before), and then replaces a held one. Before, the first fact was
   kept whatever happened to the source, and every selected entry was
   touched on every tick. A source retracted and re-included later has a
   later deadline that the first frontier may not pass, so such a message
   stayed `initiated` for good; and an entry that could not expire was
   re-versioned every minute until its `u16` version overflowed (about 45
   days), after which the whole pass of its destination failed. One pass now
   walks the due rows in keyset order `(init_timestamp, id)` to the end:
   before, it re-read the first batch and stopped when that batch expired
   nothing, so up to 1000 rows that could not expire yet hid every later due
   message of the destination. The select also skips rows whose stored
   `op_interop.source.safety` is not `confirmed` (the fold needs a confirmed
   source); a row stored without one is selected.
5. **Concurrency.**

   | Situation | Result |
   | --- | --- |
   | A relay is already in the entry (read, not flushed) | The fold sees it: `completed` or `pending_finality`, never `expired`; the relay wins, and `expired_and_relayed` is reported only for an anomaly (decision 10) |
   | An `initiated` flush arrives after `expired` (a rescan of the source block) | The terminal guard keeps `expired`; the fresh source-only entry is not selected again, because the row is no longer `initiated` |
   | Ingestion or maintenance runs during the job | `alter_existing_durably` holds the maintenance lock; the job serializes with them |
   | A crash between the alter and the flush | The fact is persisted with the entry, which is dirty; the next tick finds the row still `initiated`, restores the entry and its cycle flushes it |
   | The message completes and is evicted between the select and the alter, and a rescan leaves a source-only entry | The fact lands in that entry and the fold says `expired`; the upsert guard keeps the stored `completed` (decision 10, *amended 2026-12-07*) |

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
    both keep `completed`. *Amended 2026-12-07:* the guard now does. Before,
    it kept a stored terminal status only against a non-terminal one, so an
    `expired` flushed from a source-only leftover entry replaced a stored
    `completed` that stayed counted. A stored `completed` now wins over an
    incoming `expired`; every other terminal move is unchanged, and
    `expired -> completed` still passes. In the usual order (relay, eviction, then
    `MessageExpired`) the fact arrives in a fresh entry and is attached to
    `extra` through the channel with no metric. Only a fact that meets a relay
    inside one entry is counted as `expired_and_relayed`, and only when it is
    an anomaly: an on-chain proof beside a relay, or a relay whose block time
    is after the deadline. A valid relay (block time at or before the
    deadline) beside only the clock fact is the race the job is designed for;
    the relay wins silently.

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
    `pending_messages` forever, as a relay-only entry does today; so do late
    events for a message whose send was skipped (the destination is not
    configured for the bridge);
  - a message sent before the destination's `start_block` time stays
    `initiated` (decision 3);
  - the catch-up variant of the failure-ledger race: a partially failing
    **last** catch-up batch whose successful lower blocks let a maintenance
    cycle move the checkpoint's catch-up cursor below `start_block` before the
    driver writes the failure row. A millisecond window, the class described in
    the gotcha "A Checkpoint Certifies Scanning, Not Correctness". The
    stream's own completion mark (`persist_catchup_complete`) runs only after
    the last yielded batch is handled, so it does not race. The realtime
    variant is closed by loading `F` before the failure totals, but only
    while the process runs. After a restart `F` starts at
    `realtime_cursor − 1`. A stop between the maintenance commit that moved
    the cursor past a failed destination block and that block's failure row
    (or a `record` that exhausts its retries) leaves the relay in it neither
    read nor recorded, and the job can later expire the delivered message
    (*added 2026-12-09*). It is ADR-005's batch in flight; closing it needs a
    frontier acknowledged after failure handling and a startup failure row for
    the gap below the cursor. Repair: rescan both blocks of the message (gotcha
    "A One-Sided Replay Of A Finalized OP Interop Message…");
  - a changed window applies to messages read afterwards;
  - on a database with old unrelayed messages, they all expire on the first
    tick after deployment;
  - the frontend must show `expired` before the backend is deployed (ADR-021
    decision 8; no runtime switch, decided; already there, keep);
  - rollout: the exporter contract kind (`undelivered_message_exporter`) is
    required in every OP bridge config, and startup fails without it; ranges
    indexed before this change need a rescan to pick up `MessageExpired`,
    `RefundETH` and `UndeliveredMessageExported`.

### Neutral

- Messages stored before this change have no deadline and never expire.
- **The job's select has no index of its own**, by decision. Without one
  the planner walks `crosschain_messages_bridge_ts_idx` over every message of
  the bridge and filters the rest: measured on 2026-12-02 on the OP staging
  set (50 077 messages, two chains), 67 ms per destination pass, about
  1.3 ms per thousand messages of the bridge, once a minute per destination
  (`expiry_check_interval_secs`). That is negligible at testnet volume and
  grows linearly. The job is background work (it holds the maintenance lock
  only for `alter_existing_durably`), so a slowdown shows only as database
  load: watch this select in Postgres monitoring (`pg_stat_statements`, the
  slow-query log); it has a stable shape.
- **When an index is needed**, add it in a later change as an index over
  open messages: `(bridge_id, dst_chain_id, init_timestamp) WHERE status NOT
  IN ('completed', 'failed', 'expired')`. It holds no `expired` or
  `completed` rows, and it covers a later non-terminal status the job selects
  (for example `relayable`) with no change, because the select names its
  statuses as literals and the planner proves `status IN (…)` implies the
  predicate (checked on PostgreSQL 16.4 on 2026-12-02, including a value added
  after the index). Only a new terminal value would be appended to the list.
  It cannot ship in the same change that adds `expired`: PostgreSQL forbids
  using an enum value in the transaction that added it to an existing type,
  which is the upgrade path from a database without the OP migration (a fresh
  database does not show it, because there the type is created in the same
  transaction; `rules/database.md`, "Adding a value", item 1). A later change
  can add it, in the same migration as a new status value if needed, since it
  names only values committed earlier.

## Enforcement

- `expiry.rs`: `test_expiry_gate_and_the_strict_deadline`,
  `test_expiry_a_relay_already_in_the_entry_wins`,
  `test_expiry_runs_in_batches_until_nothing_is_left`,
  `test_expiry_a_rescan_keeps_expired_and_is_not_reselected`,
  `test_expiry_scope_and_the_no_entry_fallback`,
  `test_expiry_a_head_error_changes_nothing_and_recovers`,
  `test_expiry_window_setting_flows_into_the_deadline`,
  `test_expiry_messages_sent_before_the_scan_floor_stay_initiated`,
  `test_expiry_a_missing_start_block_gates`,
  `test_expiry_a_reincluded_source_expires_against_a_later_frontier`,
  `test_expiry_a_provisional_source_is_not_selected`,
  `test_expiry_a_row_that_cannot_expire_neither_blocks_the_pass_nor_is_touched`,
  `test_expiry_never_turns_a_completed_message_expired`.
- `types.rs`: `test_message_clock_expiry_is_stored_only_when_it_proves_expiry`.
- `indexer.rs`: `test_catchup_completion_keeps_a_hot_source_across_a_restart`,
  `test_catchup_completion_keeps_a_hot_relay_across_a_restart`,
  `test_catchup_completion_publishes_a_message_its_last_batch_made_ready`,
  `test_a_refund_kept_by_the_version_check_reaches_an_expired_row`.
- `log_stream.rs`: `test_persist_catchup_complete_retries_a_failed_write`.
- `consolidation.rs`: `test_expired_and_relayed_branches`.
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
  `test_crosschain_messages_on_conflict_rendered_sql_is_pinned`,
  `test_status_merge_keeps_terminal_against_non_terminal_and_never_clears_destination`.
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
