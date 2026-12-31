# ADR-026: OP Interop Overlay Follows Block Hashes

**Date:** 2026-12-30

**Authors:** @EvgenKor

**Status:** Accepted

## Context

The overlay (ADR-022) read each unsafe height once, by number. A replaced block
was noticed only when `safe` passed it, about 10 minutes later. An invalid block
takes every unsafe block above it with it, so the messages above it are wrong
for that whole time too.

A lower head number proves nothing: the node may only be behind. A reorg can
also happen without a lower head.

## Decision

1. **The overlay remembers the `latest` heads above the reach**, number and
   hash (`OverlayState.heads`). The invariant: for every height above the reach
   that was read, `heads` holds a head at or above it that was seen before the
   read, or held one that was replaced since.
   - A head is remembered before the read it covers, and only when no
     remembered head is above it.
   - Heads at or below the reach are dropped after the search, also after a
     failed one. Not before: take heads 32 and 40, both replaced, a new head 37,
     and a reach that rose from 30 to 35. Only head 32 can show the reorg.
2. **Replaced heads are dropped.** With each replaced head, the number of heads
   dropped without a check doubles. `next_from` goes back to the highest head
   left plus one. With none left, the overlay starts again above the
   confirmation tag head.
3. **Every clean read settles its range.** A provisional row is gone when it is
   above the head, when the canonical block at its height has another hash, or
   when it is at or above such a row. A row of a block that the answer holds a
   log of is kept, and so is a row that still waits for its read.
   - "Above the head" is safe: no remembered head is above the current one, so
     by the invariant such a row is of a replaced block.
   - A read costs at most one hash request, unless the node left out logs of
     blocks that still exist.
   - The retraction is the sweep's code and order (`sweep::retract`, ADR-022
     decision 8).
4. **One tick speaks about one fork.** Behind a balancer each request can reach
   another node. So every request for a block hash or for logs goes in one
   JSON-RPC batch with a request for the block `latest` named, and the answer is
   refused when that node does not have the block: it is behind, or on another
   fork. The tag head of a first tick stays a plain request. Such a refusal is not
   a fault: it is logged at debug level, does not narrow the window, and is
   counted in `interchain_indexer_op_interop_overlay_errors_total`.

   Assumed, as in ADR-025: one node answers a whole batch. On the public Unichain
   Sepolia endpoint it does: in 104 minutes (2026-12-30) 13 log reads reached a
   node that was behind, and all 13 had both answers from it.

   The price is delay. With one tick a second, the mean / 99th percentile time
   until a block is seen (simulated). Without the check some blocks are missed
   until `safe`; the table leaves them out:

   | Nodes behind the balancer | Without the check | With the check |
   | --- | --- | --- |
   | 2, one 1 block behind, 1 s blocks | 0.7 / 1 s | 1.3 / 4 s |
   | 4, 0 to 2 blocks behind, 2 s blocks | 1.6 / 5 s | 2.4 / 9 s |
   | 8, 0 to 3 blocks behind, 2 s blocks | 3.3 / 8 s | 5.2 / 15 s |

   In a model of a balancer, several percent of the runs stayed wrong until
   `safe` without the check, and almost none with it.
5. **Only `confirmed` is kept against an incoming state**, in the ledger upsert
   and in `apply_leg`. So any later read brings a `retracted` leg back, because
   a fork can come back. The flush must be able to do it too:
   1. the overlay writes the row `provisional`;
   2. a flush with an older copy of the entry writes `retracted`;
   3. the overlay changes the entry;
   4. the next flush must be allowed to write `provisional`.

   A leg that is gone cannot come back this way: a retraction and a whole flush
   hold the same lock.
6. **A found reorg cuts the coverage run** (ADR-023 decision 3), and the next
   read starts a new one. The provisional `expired` uses a run only when no block
   lies between it and the confirmed stream. So after a reorg it usually pauses
   until the confirmed stream has come that far. The final frontier still expires
   messages. A failed settle step does not cut the run, because the blocks it
   covers were applied. But the next tick reads the range again and starts a new
   run there, under the same rule.
7. **A read that fails halves the window**, for example because of too many
   results. A good one doubles it, up to `batch_size`.
8. **The setting `detect_unsafe_reorgs`** is on by default. When it is off,
   decisions 1 to 4 and 6 do not apply, and the requests are plain. Decisions 5
   and 7 stay.

### Not Closed

- A chain that rolled back and gets no new block.
- A rollback below every head the overlay remembers. It remembers only heads it
  has seen, so this can happen soon after a start, or after a reorg that replaced
  all of them. The overlay then waits until the chain is as high as the lowest
  one again. On a local stand a fall of 16 blocks took 36 s.
- Two reorgs between two ticks that end on the first fork again, when the first
  of them happens inside one batch: the answer is from the other fork, and no
  remembered head shows it.
- Behind a balancer: a node still on the old fork names `latest` once more. The
  overlay goes back for a tick and may wait until the new chain reaches that
  height. After a restart, or after a search that ended with an error, live
  messages above the head of a node that is behind show as `retracted` until the
  next reads.
- A flush race: a leg comes back, a flush with an older copy writes its row
  `retracted`, and the block is replaced again before the next flush. Corrected
  at `safe`.
- A node that leaves out a log of a live block while a dead row is at the same
  height or lower, in the same answer.
- A processing error in the overlay: nothing is retracted for that range until
  `safe`. Otherwise a message whose new block could not be processed would show
  as `invalidated`.
- A provisional `expired` proven just before the reorg was seen stays until
  `safe` (ADR-023).
- A node without headers by number, or without JSON-RPC batches: the overlay
  reads next to nothing. If the node answers with a server error, the RPC pool
  also rests it for 60 s after three failures in a row, and with one node the
  chain's other readers wait too. The finality reader needs the same requests
  (ADR-025). A single header that the node never answers for holds the overlay
  until `safe` passes that height.

## Alternatives Considered

- **One remembered header:** reads the whole window for a one-block reorg, and
  sees a deep reorg only when the chain is as high as before.
- **Reading the window again on a timer:** needs a wide read all the time.
- **WebSocket logs with `removed: true`:** lost on a reconnect.
- **A new ledger state:** needs a migration and a rule in every writer; nothing
  goes wrong without it.

## Consequences

**Positive:** a reorg above `safe` is corrected in seconds instead of one `safe`
lag; the first reads after a restart settle the rows of the previous run above
the `safe` head; no migration.

**Negative:** a `retracted` leg can come back; one more request per tick when
the head moved by two or more blocks, and the overlay's hash and log requests
are batches of two calls; the overlay depends on headers by number and on
JSON-RPC batches.

## Enforcement

- The rule of decision 5: `test_overlay_read_brings_a_retracted_message_back`,
  `test_op_interop_events_upsert_moves_every_state_but_confirmed`.
- The search and the settle step: `test_drop_replaced_heads_table`,
  `test_drop_replaced_heads_keeps_what_it_found_before_an_error`,
  `test_drop_replaced_heads_does_not_skip_heights_not_read_yet`,
  `test_gone_rows_table`.
- The overlay: `test_overlay_after_a_reorg_the_state_is_that_of_a_fresh_read`,
  `test_overlay_relay_in_a_replaced_block`,
  `test_overlay_second_reorg_between_two_parts_of_a_re_read`,
  `test_overlay_does_not_remember_a_head_below_a_known_one`,
  `test_overlay_finds_a_reorg_below_a_reach_raised_since_the_last_tick`,
  `test_overlay_a_head_the_node_lost_stops_it_only_until_the_reach_passes`,
  `test_overlay_cuts_the_run_when_the_search_fails_half_way`,
  `test_overlay_retracts_above_a_lower_head_after_a_failed_read`,
  `test_overlay_first_tick_retracts_rows_of_the_previous_run_above_the_head`,
  `test_overlay_keeps_a_row_whose_log_the_node_left_out`,
  `test_overlay_repeats_a_range_it_could_not_settle`,
  `test_overlay_retracts_nothing_when_it_cannot_process_the_new_logs`,
  `test_overlay_narrows_a_refused_read`,
  `test_overlay_with_detection_off_leaves_a_reorg_to_the_sweep`,
  `test_overlay_refuses_the_answers_of_a_node_on_another_fork`.

## References

- ADR-018, ADR-020, ADR-022, ADR-023, ADR-025
- `indexer/op_interop/overlay.rs`, `sweep.rs`; `log_stream.rs`: `block_hash`,
  `fetch_logs_on_chain`; `message_buffer/persistence.rs`:
  `op_interop_events_on_conflict`
- `research/op-interop-unsafe-reorg-visibility.md`
