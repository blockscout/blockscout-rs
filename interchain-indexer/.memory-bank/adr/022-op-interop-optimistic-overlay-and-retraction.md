# ADR-022: OP Interop Optimistic Overlay: Provisional Legs, Confirmation By Ledger Key, Retraction By Sweep

**Date:** 2026-11-26

**Authors:** @EvgenKor

**Status:** Accepted

## Context

- The confirmed-only OP interop indexer (ADR-018) reads every chain up to a
  confirmation tag (`finalized` by default) and lags `latest` by 20 to 30
  minutes.
- The product separates "relayed (unsafe source)", "relayed (final)" and
  "invalidated". Showing the first needs the data above the tag.
- Unsafe blocks can be replaced at the same height with a different hash; a
  relay in a block whose executing message is invalid is exactly such a block.
- The storage model is built for confirmed data only: canonical upserts are
  merge-only (ADR-021), stats are additive (no decrement path), cursors are
  forward-only, and the hot buffer tier is lost on a crash while
  `realtime_cursor` cannot pass a hot block (ADR-001).

The runtime (overlay loop, frontier, setting) is described below.

## Decision

1. **Ledger state.** A ledger row's state moves only
   `provisional → confirmed | retracted`, and each detection time is stamped
   once (UTC). Only the overlay writes `provisional`; only the confirmed
   stream writes `confirmed`; only the sweep (or the flush of an entry it
   retracted) writes `retracted`.
   *Amended 2026-12-29:* a write that says `confirmed` also moves `retracted →
   confirmed`, whoever makes it. The finality reader moves `confirmed →
   retracted` when the log is not on the final chain (ADR-025).
   *Amended 2026-12-30:* an overlay read, or the flush after it, also moves
   `retracted → provisional`, and the overlay also retracts the rows of
   replaced blocks (ADR-026).
2. **Confirmation by key.** A leg's finality comes from its own chain's
   confirmed stream, matched by `(bridge_id, chain_id, block_hash,
   log_index)` at ingestion, never by block number: a replaced block keeps its
   height.
3. **Every leg is written when read** (ADR-020 amendment): the ledger write
   precedes the buffer action, and a buffered provisional leg always has a
   ledger row.
4. **Candidates and the fold.** A buffer entry holds a list of candidates per
   side, each with a state. The pure fold `lifecycle::status(sources,
   relays)` gives the stored status, which is a cache of the fold over the
   message's ledger rows:

   | sources | relays | status |
   | --- | --- | --- |
   | none | any | no row |
   | all retracted | any | `invalidated` |
   | an active one | none active | `initiated` |
   | active, confirmed | active, confirmed | `completed` |
   | active | active, one provisional | `pending_finality` |

   Ordering: confirmed first, then the highest block, then the lowest log
   index, then the lowest block hash. A retracted candidate is never active.
5. **Statuses.** `pending_finality` (relayed, an active leg not confirmed) and
   `invalidated` (every source retracted; kept visible, never deleted) are
   non-terminal (ADR-021). A relay-only retraction returns the message to
   `initiated` with `dst_tx_hash` and `last_update_timestamp` cleared.
   `extra.op_interop` legs carry `safety`; a retracted destination carries its
   `tx_hash`.
6. **Unsettled entries.** An entry holding any non-confirmed candidate is
   written with the guarded overwrite
   (`crosschain_messages_overwrite_unsettled`: `ON CONFLICT DO UPDATE SET col =
   EXCLUDED.col WHERE` the stored row is neither terminal nor counted) and,
   while partial, persisted to `pending_messages` in the same maintenance
   transaction. A canonical row never reflects a buffer state a crash could
   lose. *Amended 2026-12-07:* an unsettled entry with a terminal status is
   also written with the regular merge, after the overwrite. An entry that
   once held a retracted candidate stays unsettled for good, so a late fact
   (`RefundETH`) that entered it while an earlier terminal flush committed
   (the version check keeps the newer entry) met an overwrite that refused
   the now-terminal row whole; the entry was then evicted with the fact
   unwritten. The merge keeps the stored status and adds the metadata, and
   leaves a row the overwrite did rewrite as it is.
   *Amended 2026-12-29:* an entry is unsettled while any candidate is not both
   confirmed and final. The guarded overwrite also rewrites an uncounted
   `completed` that has not settled (ADR-025).
   *Amended 2026-12-30:* the regular merge after the overwrite refuses a counted
   row while a leg of the entry is not final (ADR-025, I4).
7. **No block recorded.** Overlay and sweep mutations record no block
   (`alter_unrecorded`, `alter_existing_durably`), so `realtime_cursor` never
   passes the confirmed head.
8. **The sweep.** It selects provisional ledger rows at or below a frontier,
   outside open failed ranges (ADR-005), and never creates an entry. Order is
   the durability rule:
   1. retract the legs in the buffer and persist the entries
      (`alter_existing_durably`);
   2. run one maintenance cycle, which flushes the canonical row and the
      entries' leg rows (provisional → retracted) in one transaction;
   3. only then mark the ledger rows `retracted`.

   A cold entry is restored only on demand and the sweep no longer selects a
   row once it is `retracted`, so without step 2 a stop after step 3 would leave
   the canonical row showing the retracted leg forever. A failure or stop before
   step 3 leaves the rows provisional; the next sweep repeats (the retract is a
   no-op, the entry is persisted again and flushed, then step 3).
9. **Stats.** The gate is unchanged (only terminal values count, ADR-021);
   `stats_chains` user counts exclude `invalidated` messages and their
   transfers (ADR-009). *Amended 2026-12-09:* that is their only status
   filter, the same on every protocol, where `initiated` and `failed`
   messages count too. A provisional row (`pending_finality`, or `initiated`
   with an unconfirmed source) counts until it resolves: the sender of a
   retracted relay is real, and an unconfirmed source either confirms or
   becomes `invalidated`. An `expired` message (ADR-023) counts for good:
   - its sender on the source chain and its recipient on the destination
     chain, where nothing arrived, in the message counts;
   - the sender and recipient of its ETH transfer row, if it has one, in the
     transfer counts.

   The counts record the addresses that took part in a message, delivered or
   not.

   *Amended 2026-12-29:* the gate refuses an OP interop `completed` that has
   not settled, and any other row that shows a leg that is not final or a
   retracted send (ADR-025).

### Runtime

- **The overlay loop:** one future per chain inside the indexer's run future,
  next to the `RangeDriver`, dropped with it. Each `pull_interval_ms` tick:
  1. sweep to `sweep_frontier` (always);
  2. resolve `latest` (*amended 2026-12-03:* always; before, only with
     `optimistic_overlay` on); on the first tick after
     a start, resolve the confirmation tag head once and start above it
     (reading nothing until that succeeds);
  3. read `[max(next_from, confirmed_reach + 1), …]` with no lock held;
  4. drop logs at or below the reach;
  5. `process_batch(Overlay)` under the reach lock.

  No persisted cursor; each height is read once per process lifetime.

  *Amended 2026-12-30:* not after a reorg: the overlay then reads the replaced
  heights again. When every head it remembered was replaced, it resolves the
  confirmation tag head again, as in step 2 (ADR-026).

  *Amended 2026-12-14:*
  - Step 2 resolves the `latest` **header** with
    `eth_getBlockByNumber("latest", false)`, for the number and its block
    time. The call count is the same (`resolve_latest_header`).
  - Step 5 records the overlay's coverage run (`ChainProgress.overlay_run`,
    `after_tick`) under the reach lock, after `process_batch` returns.
- **Two progress values:** `confirmed_reach` (raised under its lock before a
  realtime batch writes) and `sweep_frontier` (raised by `range_processed`,
  after failures are recorded, also for empty ranges via
  `yield_empty_realtime`). Both start at `realtime_cursor − 1`;
  `reach ≥ frontier`. Why both: a sweep to the reach would retract in-flight
  legs, and an overlay apply below the reach could recreate an evicted
  message's entry.

  *Amended 2026-12-14:* three values. The third is the overlay's coverage run
  (`overlay_run`, from `start` to `end` with the block time of `end`), written
  only by the chain's overlay under the reach lock and read by the expiry job.
  It starts above the reach read under that lock.

  *Amended 2026-12-30:* `overlay_run` is also cut, outside that lock, when a
  reorg is found. There is no race: after the start the overlay loop is its only
  writer (ADR-026).

  *Amended 2026-12-29:* a fourth value, `final_frontier`: the highest block the
  finality reader has checked and applied. It is stored as
  `finality_cursor - 1` (ADR-025).
- **The overlay is not a scanner of record:** no checkpoint, no
  `indexer_failures`, errors counted and dropped.
  *Amended 2026-12-14:* this holds for data. Its contiguous coverage now also
  feeds the provisional expiry clock (ADR-023 decision 3). A process failure,
  a log without a block number, or a start cuts the run.
  *Amended 2026-12-30:* the next tick repeats a failed step, except a
  processing error. A found reorg also cuts the run (ADR-026).
- **The setting:** `optimistic_overlay` (default `false`), the rollout lever
  for the frontend and the stats service.
  *Amended 2026-12-03:* removed; the overlay always runs, and a config that
  still sets the key fails at startup (`deny_unknown_fields`). The V0
  statement of work requires a message to appear as soon as its
  `SentMessage` is read and a relay to show while its source is still
  unsafe, so production needs the overlay on anyway. Given up with the
  setting: the kill switch (turning the overlay off now takes a release)
  and the rollout lever, so the frontend must render `pending_finality` /
  `invalidated` wherever this ships, and the stats-service discrepancies
  below are live, though they need a retraction and so are rare.
- **RPC:** about double the `eth_getLogs` per chain; paced by the pool's
  limiter.
- **Consequences:** the external stats service counts a provisional relay as
  received (`dst_tx_hash IS NOT NULL`) until its retraction clears it and that
  day is recomputed. A day whose only received message was retracted keeps its
  value until a full recompute. Its all-message charts count `invalidated`
  rows. Metrics: `sweep_frontier`, `overlay_errors_total`,
  `legs_retracted_total`.

## Alternatives Considered

### Alternative 1: The sweep walks buffer entries

**Cons:**
- No height index over hot entries and JSON payloads; rebuilt after a restart.

### Alternative 2: The RPC tag head as the frontier

**Cons:**
- Retracts legs whose confirming batch is in flight; nodes disagree.

### Alternative 3: A retraction-only statement

**Cons:**
- Cannot express a revival or a re-relay.

### Alternative 4: A startup reconciliation instead of the write-through

**Cons:**
- Cannot rebuild a lost provisional-only entry.

### Alternative 5: Withholding `dst_tx_hash` until `completed`

**Cons:**
- Changes a generic field's meaning for one bridge.

### Alternative 6: A shared reorg mechanism for every indexer

**Cons:**
- The reverse stats projection is inexact.

## Consequences

### Positive

- Unsafe data is visible; stats, terminal rows and cursors keep their
  invariants.

### Negative

- The ledger holds observations a reindex cannot rebuild.
- `invalidated` and relay-retracted entries stay in `pending_messages` until
  revived.
- Retraction is detected up to one confirmation delay late.
  *Amended 2026-12-30:* for an unsafe reorg it takes seconds, with
  `detect_unsafe_reorgs` (ADR-026).
  *Amended 2026-12-29:* a leg already confirmed at `safe` is retracted up to one
  `finalized` delay late (ADR-025).
- ADR-005's in-flight limitation (a failure lost before it reaches the failure
  ledger) can retract a canonical leg; a later confirmed read cannot revive it.
  *Amended 2026-12-29:* closed: a confirmed read revives the row and the leg in
  the buffer entry (ADR-025).
- The external stats service counts `dst_tx_hash IS NOT NULL` and every
  status (filled in with the overlay loop).

## References

- ADR-001, ADR-005, ADR-009, ADR-018, ADR-020, ADR-021
- `interchain-indexer-logic/src/indexer/op_interop/lifecycle.rs`, `sweep.rs`
- `message_buffer/persistence.rs`: `crosschain_messages_overwrite_unsettled`
