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
   *Amended 2026-12-14:* "eviction treats it as final" holds only with
   confirmed proof: a confirmed clock fact or an on-chain `MessageExpired`.
   A provisional `expired` (decision 3, same date) is terminal and not final
   (ADR-021 decision 4), so it is flushed and kept in the buffer.
2. **The deadline is computed once, at ingestion.** `expiry_deadline` = the
   `SentMessage` block timestamp + `expiry_window_secs` (default 7 days, the
   protocol's `EXPIRY_WINDOW`). It is stored in the source leg of the buffer
   entry and shown in `extra.op_interop.expiry_deadline`. The job and the fold
   read that stored value, never `init_timestamp + window`, so a changed window
   applies only to messages read afterwards.

   *Amended 2026-12-14:* the expiry queue (decision 4) schedules open items by
   `init_timestamp` plus the current `expiry_window_secs`, as a hint only: the
   window is a protocol constant. The fold, the job's reschedules, held items
   and the missing-entry fallback all use the stored deadline. A changed
   window still changes no status early. A lowered one costs one extra check
   per message (it is checked early and rescheduled to the stored deadline); a
   raised one delays expiry by the increase.

   *Amended 2026-12-30:* a send that is read again takes the current window,
   because the leg is replaced as a whole. The finality reader reads every send
   again (ADR-025), so after a restart with a changed window every send that is
   not final yet gets a new deadline, and a lowered window can expire it
   earlier. Accepted: the window is a protocol constant.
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

   *Amended 2026-12-14:* a second clock, the overlay's coverage clock `U`.
   The job now has two clocks per destination; neither is the wall clock.
   - `F'`: the confirmed frontier `F` and its block time, fetched at most once
     per `expiry_check_interval_secs` and only while a held item waits for it
     or a due item has no usable `U`. A fact proven by it is confirmed.
   - `U`: the overlay's contiguous run of applied blocks
     (`ChainProgress.overlay_run`, ADR-022). The overlay publishes it under
     the reach lock after `process_batch` returns. It is cut (`None`) at every
     start, on a process error, and on a log without a block number.
     `coverage_clock` returns `U = run.end` only when `run.start <= F + 1`,
     `run.end > F` and `ts(end)` is known, that is, `end` was the `latest`
     head of the tick that extended the run (its time comes from the
     `eth_getBlockByNumber("latest", false)` header). A fact proven by it is
     provisional.
   - Why `U` is sound:
     - every block `<= F` was read by the confirmed stream;
     - every block in `[run.start, run.end]` was applied by the overlay;
     - `run.start <= F + 1`, so there is no gap between the two;
     - block times strictly increase and are fixed by height, so a valid relay
       (`exec_ts <= deadline < ts(U)`) is already in the entry.
   - Why it is only provisional: a block in `(F, U]` can still be replaced by
     a reorg. `F` confirms.
   - Assumptions:
     - a node refuses an `eth_getLogs` range past its head;
     - the derivation timestamp rule holds (a block's time is fixed by its
       height);
     - `l2_block_time` does not change between `F` and `U`;
     - one RPC backend per chain.
   - The gate is unchanged. It is checked after `F` is loaded, and `U` is read
     with `F`.
   - After a start `U` is unusable until `F` reaches the tag head of the
     overlay's first tick (the run starts above that head).
   - The wall clock is never an expiry proof.

   *Amended 2026-12-29:* for the confirmed fact, `F'` is
   `min(sweep_frontier, final_frontier)` and its block time (ADR-025). The
   coverage clock `U` still joins `sweep_frontier`. If the overlay's run is
   cut, `expired` waits for `finalized`.

   *Amended 2026-12-30:* the run is also cut when a reorg is found, outside the
   reach lock. The provisional `expired` then pauses until the confirmed stream
   joins the new run; the final frontier still expires messages. With
   `detect_unsafe_reorgs` on, the assumption that a node refuses an
   `eth_getLogs` range past its head is checked: the logs are taken only from a
   node that has the head block (ADR-026).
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

   *Amended 2026-12-14:* the select, the keyset pass and the per-minute pass
   are superseded (they stay above as history).
   - **The fact.** `ClockExpiry.provisional` is `#[serde(default)]`: payloads
     stored before it read as confirmed. `prove_clock_expiry` upgrades a
     provisional fact to a confirmed one and never downgrades. Repeated
     provisional facts do not re-version an entry. `is_final` (and so
     eviction) looks at confirmed evidence only (`expiry_is_final`).
   - **The queue.** `ExpiryQueue` (`expiry_queue.rs`) is in memory, one per
     bridge. It holds open messages (due at `init_timestamp + window`) and
     provisional expiries (held at the stored deadline). It is loaded once at
     start by two queries (see "Neutral") and kept in step by three wrappers,
     `alter`, `alter_unrecorded` and `alter_existing_durably`, which call
     `sync` inside the buffer's mutator. There is no regular DB refill. It is
     a hint: the fold over the entry decides every status.
   - **The due table**, first match wins. Every checked id leaves the due
     prefix (removed, held, or moved to a time not before the clock time).
     1. The fold is not `initiated`: dropped (`sync` decides the item).
     2. The source is not confirmed: rescheduled by one interval.
     3. No stored deadline: dropped.
     4. Sent before the destination's scan floor: dropped.
     5. `prove(F')` or `prove(U)`, confirmed first: expired. With `U` alone
        the fact is provisional and `sync` holds the item.
     6. Otherwise: rescheduled to the stored deadline (not earlier than the
        clock time).
   - **The held table**, against `F'` only:
     1. H1: already final: flushed and evicted (`changed = true`, even for a
        clean restored snapshot).
     2. H2: the confirmed fact proves: upgraded, final, flushed, evicted.
     3. H3: still provisional: rescheduled to the stored deadline (not earlier
        than `ts(F')`).
     4. H4: changed meanwhile (a relay, a retraction): `sync` decides.
   - **A failing key.** A batch error (a poisoned payload, a `u16` version
     overflow) retries the keys one at a time. The failing key is rescheduled
     by one interval and counted in `op_interop_expiry_errors_total`; its
     destination goes on, held batch included. This holds when every key
     fails too: the count cannot tell a shared cause from one bad entry alone
     in its batch. A database that cannot be read fails the gate earlier in
     the same pass and backs the destination off; one that cannot be written
     retries each key once per interval, the cadence of a backoff.
   - **Backoff.** A closed gate backs off 5 ticks; a failed step backs off
     `expiry_check_interval_secs`. An open gate is never cached.
   - **The missing-entry fallback.** An id the queue gave that has no entry in
     either tier is classified from its stored row first.
     - S: the row is absent, is not `initiated`, or is counted
       (`stats_processed != 0`). It is a stale item, dropped quietly: no
       warning, no error stage. *Stale items of evicted messages are expected
       after a load and are dropped by the fallback quietly.*
     - U1: no deadline, or sent before the floor. Removed.
     - U2: the stored source is provisional. Removed.
     - U3: `deadline < ts(F')`. A guarded `UPDATE` to `expired` (the guards
       repeat the decision).
     - U4: otherwise. Parked as held at the stored deadline.
     - Only an `initiated` row with no entry is unexpected. U1 to U4 log at
       `warn` and count `missing_entry`.
   - **Metrics** (prefix `interchain_indexer_`): `op_interop_expiry_queue_items`,
     `op_interop_expiry_held_items`, `op_interop_expiry_checks_total{outcome}`,
     `op_interop_expiry_confirmed_total`, `op_interop_expiry_revoked_total`,
     `op_interop_expiry_clock_block`, and `op_interop_expiry_errors_total`
     with the stages `load`, `gate`, `head`, `alter`, `confirm`, `flush` and
     `missing_entry` (`select` is gone). A failed due key counts under
     `alter`, a failed held key under `confirm`.
   *Amended 2026-12-29:* the source must be confirmed **and final** (ADR-025).
   This applies to due row 2 and to fallback U2, and the fold requires it for
   both proofs.

5. **Concurrency.**

   | Situation | Result |
   | --- | --- |
   | A relay is already in the entry (read, not flushed) | The fold sees it: `completed` or `pending_finality`, never `expired`; the relay wins, and `expired_and_relayed` is reported only for an anomaly (decision 10) |
   | An `initiated` flush arrives after `expired` (a rescan of the source block) | The terminal guard keeps `expired`; the fresh source-only entry is not selected again, because the row is no longer `initiated` |
   | Ingestion or maintenance runs during the job | `alter_existing_durably` holds the maintenance lock; the job serializes with them |
   | A crash between the alter and the flush | The fact is persisted with the entry, which is dirty; the next tick finds the row still `initiated`, restores the entry and its cycle flushes it |
   | The message completes and is evicted between the select and the alter, and a rescan leaves a source-only entry | The fact lands in that entry and the fold says `expired`; the upsert guard keeps the stored `completed` (decision 10, *amended 2026-12-07*) |

   *Amended 2026-12-14:* the queue replaced the select (decision 4), so
   "selected" above means "queued". The same change adds:

   | Situation | Result |
   | --- | --- |
   | Hooks under the entry lock | `sync` runs inside the `DashMap` guard, so the queue is linearizable per key. A mutation can be discarded only when `touch()` overflows in `alter` or `alter_unrecorded`; the wrapper then re-offers the pre-mutation item, so an extra item is possible and a lost one is not |
   | The load snapshot race | A hook may remove an item that the load then re-adds. The stale item is dropped by due row 1, or by the fallback (kind S) |
   | A restart | The load restores the due items. The held rebuild restores provisional expiries, a dirty confirmed fact (H1), and an `expired` row whose pending entry lost its fact (H2). That last one was formerly held for good and is now closed |
   | A confirmed relay after a provisional `expired` | The message becomes `completed` (`expired → completed`, which the guard allows), is counted, and is evicted. `op_interop_expiry_revoked_total` counts it |
   | An overlay relay after a provisional `expired` | **The row stays `expired` and `extra` is unchanged.** The unsettled overwrite refuses the terminal row, and the terminal merge runs only for a terminal incoming status. Only the entry is `pending_finality`, until the sweep retracts the relay (the row is `expired` again, re-held) or a confirmed read completes it |
   | A stop after a provisional alter, before its flush | The row is still `initiated`, so the load reads it; due row 1 holds it again and the flush writes `expired` |
   | A stop after the provisional flush | The held rebuild restores the item |
   | A stop after the confirming alter, before its flush | H1 flushes and evicts it |
   | An `initiated` flush after `expired` (the rescan row above) | The source-only leftover is now proven and evicted one check later. The guard keeps `expired`, and also keeps `completed` |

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
   their provisional ledger rows and nothing else, because a *final* terminal
   status must never come from a block that can still be replaced (ADR-021
   decision 10). The confirmed read later upserts the rows `confirmed`, or the sweep's
   ledger step retracts them; the sweep needs no change. Two different logs for
   one fact keep the first in content order (block number, log index, block
   hash) and report `duplicate_leg`.

   *Amended 2026-12-29:* facts enter the entry only from blocks at or below the
   final frontier: from a confirmed read of such a block, or from the finality
   reader. Above it they are ledger rows only (ADR-025).

   *Amended 2026-12-14:* "final" is the point. A provisional clock `expired`
   (decision 3) is terminal and not final: it comes from overlay-read blocks,
   is held in the buffer, and is confirmed or revoked.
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
    *Amended 2026-12-29:* closed above `finalized` (ADR-025);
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
    *Amended 2026-12-29:* above the finality cursor a confirmed `expired` no
    longer passes such a block: the finality reader applies its relay before
    the confirmed clock passes it (ADR-025);
  - a changed window applies to messages read afterwards;
  - on a database with old unrelayed messages, they all expire on the first
    tick after deployment;
  - the frontend must show `expired` before the backend is deployed (ADR-021
    decision 8; no runtime switch, decided; already there, keep);
  - rollout: the exporter contract kind (`undelivered_message_exporter`) is
    required in every OP bridge config, and startup fails without it; ranges
    indexed before this change need a rescan to pick up `MessageExpired`,
    `RefundETH` and `UndeliveredMessageExported`.

*Added 2026-12-14* (the coverage clock and the queue, decisions 3 and 4):

1. A visible `expired → completed` for up to one `safe` lag (longer while
   `safe` stalls), in the named cases:
   - a replaced unsafe block at or below `U` gaining a valid relay (sequencer
     equivocation, or the rebuild above a derivation-time replacement);
   - a pool node on another fork;
   - an endpoint that clamps `eth_getLogs`.

   `op_interop_expiry_revoked_total` counts it. It is **not counted** on an
   entry that holds no fact, after a restart and before its confirmation.
2. Delays, never wrong:
   - after a start, until `F` reaches the overlay's first tag head;
   - after an overlay process failure;
   - while the overlay is behind or stalled;
   - up to 5 ticks after a closed gate reopens;
   - up to one interval after a failed step.
3. A residual of a few seconds, plus sequencer or RPC lag behind wall time.
   The target is about one destination block plus two `pull_interval_ms`
   ticks after the deadline, while the indexer is at the head.
4. A future mutation path that bypasses the three wrappers leaves its message
   `initiated` until the next restart.
5. A raised window delays expiry, and the confirmation of loaded held items,
   by the increase.
6. Memory grows with open messages.
7. A rollback: the old binary's select never restores held entries. They stay
   in `pending_messages` and the row stays `expired` until the roll-forward. A
   held entry that an event restores under the old binary is finalized, and
   its re-persist drops `provisional`.
8. Direct SQL edits are not seen until a restart.
9. Cold source-only leftovers of `completed` messages from before a restart
   are not loaded (as before).
10. An entry that cannot be altered (a poisoned payload, a `u16` overflow)
    never expires, though it no longer blocks its destination.
11. `op_interop_messages_expired_total` may count again a re-proven leftover.

### Neutral

- Messages stored before this change have no deadline and never expire.
- *Superseded 2026-12-14:* the per-minute select below and its planned index
  over open messages. There is no periodic select. The job no longer reads
  the database while it runs, and that index is rejected. The measurements
  stay as the cost of the start-up load.
  - **Start-up cost.** Query 1 (the open `initiated`, uncounted rows of the
    bridge, a keyset walk in pages of 10 000) walks
    `crosschain_messages_bridge_ts_idx` at about 1.3 ms per thousand rows and
    is linear in the bridge's history. Query 2 is one scan of
    `pending_messages` with a primary-key join to the `expired` rows; it
    reads no payload.
  - **Steady state.** No DB read and no RPC call when nothing is due. While
    items are due, the gate (two small queries), the alter and the flush run
    each tick.
  - **Memory.** About 100 B per open message, uncapped. The gauges
    `op_interop_expiry_queue_items` and `op_interop_expiry_held_items` show
    it.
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

- `expiry.rs` (the pure decisions): `test_decide_due_table`,
  `test_decide_due_every_checked_id_leaves_the_prefix`,
  `test_check_due_proves_with_the_confirmed_fact_first`,
  `test_check_held_table`, `test_missing_entry_decision_table`,
  `test_needs_frontier_time`, `test_backoff_for`,
  `test_check_outcome_labels`, `test_first_wins_outcome_recording`.
- `expiry.rs` (the job against a database):
  `test_expiry_gate_and_the_strict_deadline`,
  `test_expiry_coverage_clock_variant_is_provisional_and_the_gate_backs_off`,
  `test_expiry_provisional_at_the_coverage_clock_then_held_confirmed_and_evicted`,
  `test_expiry_a_confirmed_relay_after_a_provisional_expiry_completes_the_message`,
  `test_expiry_a_coverage_gap_falls_back_to_the_frontier`,
  `test_expiry_restart_loads_items_and_rebuilds_held`,
  `test_expiry_a_stop_between_confirm_and_flush_is_flushed`,
  `test_expiry_held_final_entry_with_a_clean_snapshot_is_flushed_and_evicted`,
  `test_expiry_held_row_without_a_fact_is_confirmed_after_a_restart`,
  `test_expiry_a_source_only_leftover_never_turns_completed_into_expired_and_is_evicted`,
  `test_expiry_a_stale_item_of_an_evicted_message_is_dropped_quietly`,
  `test_expiry_the_no_entry_fallback_checks_the_stored_deadline_and_needs_f`,
  `test_expiry_load_scope`,
  `test_expiry_a_failing_entry_does_not_block_its_destination`,
  `test_expiry_a_lone_failing_due_key_neither_backs_off_nor_blocks_the_held_batch`,
  `test_expiry_after_downtime_waits_for_the_frontier`,
  `test_expiry_a_window_change_reschedules_exactly_or_expires_late`,
  `test_expiry_a_provisional_source_is_rescheduled_and_blocks_nothing`,
  `test_expiry_at_most_a_batch_per_tick`,
  `test_expiry_a_terminal_non_final_entry_is_flushed_kept_and_offloaded`,
  `test_expiry_a_rescan_keeps_expired_and_cleans_the_leftover`,
  `test_expiry_a_relay_retracted_after_the_deadline_expires`,
  `test_expiry_catchup_with_a_past_deadline_waits_for_the_gate`,
  `test_expiry_a_relay_already_in_the_entry_wins`,
  `test_expiry_a_head_error_changes_nothing_and_recovers`,
  `test_expiry_window_setting_flows_into_the_deadline`,
  `test_expiry_messages_sent_before_the_scan_floor_stay_initiated`,
  `test_expiry_a_missing_start_block_gates`,
  `test_expiry_a_reincluded_source_expires_against_a_later_frontier`.
- `expiry_queue.rs`: `test_placement_for_table`,
  `test_place_sets_and_switches_slot`, `test_place_if_absent_never_overrides`,
  `test_take_is_per_destination_strict_ordered_limited_and_copies`,
  `test_reschedule_keeps_slot_and_is_a_noop_when_absent`,
  `test_new_rejects_a_window_that_does_not_fit`,
  `test_queue_confirmed_send_is_due_at_init_plus_window`,
  `test_queue_overlay_then_confirmed_send_keeps_one_item`,
  `test_queue_retracted_source_has_no_item_and_reinclusion_is_due_later`,
  `test_queue_relay_removes_and_its_retraction_restores`,
  `test_queue_confirmed_relay_removes_the_item`,
  `test_queue_relay_first_then_source_never_has_an_item`,
  `test_queue_retry_batch_adds_the_item`,
  `test_queue_catchup_with_a_past_deadline_is_due_at_once`,
  `test_queue_onchain_expiry_removes_the_item`,
  `test_queue_late_overlay_relay_on_a_held_entry_keeps_the_row_expired`,
  `test_sweep_repeat_with_nothing_to_retract_still_syncs`,
  `test_expiry_queue_keeps_the_item_when_the_buffer_call_fails`.
- `overlay.rs`: `test_overlay_records_the_head_time_only_at_the_head`,
  `test_overlay_process_error_cuts_the_run`,
  `test_overlay_log_without_block_number_cuts_the_run`,
  `test_overlay_head_error_leaves_the_run_unchanged`,
  `test_overlay_run_after_tick_table`, `test_overlay_coverage_clock_cases`.
- `consolidation.rs`: `test_consolidate_confirmed_clock_expiry_is_expired_and_final`,
  `test_consolidate_provisional_clock_expiry_is_expired_not_final`,
  `test_message_expiry_is_final_cases`, `test_expiry_revoked_branches`,
  `test_consolidate_relay_beside_a_provisional_clock_fact_completes`.
- `indexer.rs`: `test_run_context_shares_the_indexers_queue`.
- `types.rs`: `test_message_clock_expiry_is_stored_only_when_it_proves_expiry`,
  `test_clock_expiry_payload_without_provisional_is_confirmed`.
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
- `interchain-indexer-logic/src/indexer/op_interop/expiry_queue.rs`
- `interchain-indexer-logic/src/indexer/op_interop/overlay.rs`
- `interchain-indexer-logic/src/indexer/op_interop/lifecycle.rs`
- `interchain-indexer-logic/src/indexer/op_interop/consolidation.rs`
  (`detached_evidence`, `lifecycle_row`)
- `interchain-indexer-logic/src/message_buffer/persistence.rs`
  (`attach_detached_evidence`, `merged_metadata_sql`)
