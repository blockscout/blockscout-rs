# ADR-023: OP Interop Expiry Is A Terminal Status, Proven By The Destination Frontier

**Date:** 2026-12-02

**Authors:** @EvgenKor

**Status:** Accepted

## Scope

This is part 1: the `expired` status and the clock job that proves it from the
destination chain's confirmed block time. The on-chain proof (`MessageExpired`
and the refund) and the channel that attaches it to a message come in a
follow-up change, which extends this ADR.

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
- `lifecycle.rs`: `test_status_table_clock_expiry`.
- `interchain-indexer-entity/src/manual/mod.rs`:
  `test_message_status_is_terminal_only_for_completed_failed_and_expired`.
- `database.rs`: `test_stats_gate_never_counts_an_expired_op_interop_message`.

## References

- ADR-018, ADR-021, ADR-022
- `interchain-indexer-logic/src/indexer/op_interop/expiry.rs`
- `interchain-indexer-logic/src/indexer/op_interop/lifecycle.rs`
