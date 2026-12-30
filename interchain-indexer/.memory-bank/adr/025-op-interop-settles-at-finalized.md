# ADR-025: OP Interop Settles At `finalized`: Status At `safe`, A Final Re-Read, And Retraction Of Confirmed Legs

**Date:** 2026-12-29

**Authors:** @EvgenKor

**Status:** Accepted

## Context

An L1 reorg before L1 finality can replace L2 blocks at or below `safe`. It was
reproduced twice (`research/op-interop-protocol-and-indexing-fit.md`, update
2026-12-16): the message stayed `completed` and counted after its relay was
gone, and the re-included send was never read.

Nothing could repair it. Confirmed rows never moved, the upsert guard refuses
`completed → initiated`, stats have no decrement, and cursors only rise.

Two cheaper signals do not work. A lower `safe` number does not prove a reorg.
A hash check of the stored rows misses a log that appears at a new height.
`finalized` never moved back in the reproductions.

The PRD's "relayed (final)" begins at cross-safe, so `completed` must stay at
`safe`.

## Decision

1. **Status follows `safe`, settling follows `finalized`.** `completed` still
   appears when both legs are confirmed at `safe`. The message *settles* when
   both active legs are also final. Until then it is `completed`, stays in the
   buffer (persisted in `pending_messages`), is not counted in stats, and can
   move back.
2. **The final flag.** Each leg carries `finalized`. The *final frontier* of a
   chain is the highest block the finality reader has checked and applied. A
   confirmed leg at or below the frontier of its own chain is final
   (`Message::mark_final`). The expiry queue wrappers apply the rule on every
   buffer mutation. A payload stored before this ADR reads as not final.
3. **The finality reader** (`op_interop/finality.rs`) is one loop per chain.
   - Its cursor is `indexer_checkpoints.finality_cursor`, the next block it
     will read. The final frontier is the cursor minus one.
   - On a first start the cursor is seeded past the current `finalized` head.
     A chain with no `finalized` block fails the start.
   - A tick reads a range up to `min(finalized, sweep_frontier)`, at most one
     window of up to `batch_size` blocks. Then, in this order: compare with the
     ledger, apply every log, settle the legs and persist the entries, flush,
     retract the orphan rows, move the cursor.
   - It applies all logs every time, whatever the ledger holds.
   - Its verdict ignores the leg's state. A leg whose log is on the final chain
     becomes `confirmed` and final; any other leg of the range becomes
     `retracted`.
   - It skips the legs of messages that are already settled. Their ledger rows
     are still written, and their facts still reach the stored row.
4. **Trust in an answer.** Only a node that has itself finalized a block speaks
   for the final chain at its height. A pool, or a balancer behind one URL,
   picks a node for every request, so the node that answers can be behind the
   one that named the `finalized` head, on a fork that head has left. So the
   logs of a range, and every by-number header, are asked in one JSON-RPC batch
   with that node's own `finalized` head, and refused when it is lower
   (`log_stream::final_answer`). The next tick repeats the range.
   The hash of the highest log's block is checked the same way before any write.
   If a confirmed row of the range is missing
   from the answer, the reader reads the whole range again, block by block by
   hash, before it writes. Every log of that read must carry the hash that was
   asked for, and every log the range answer holds for that hash must be in it.
   A node that ignores `blockHash` answers for another block or with an empty
   list; the attempt then fails before any write and is repeated at the next
   tick. So does a row that is on the canonical block but not in the answer: the
   filter covers every kind of row (a config without one of the four contracts
   does not start), so the node left the log out, and a log that is only a
   ledger row (a late fact, decision 8) would be lost.
5. **Late confirmed writes.** A confirmed batch with a log at or below the final
   frontier is checked against the final chain first, by the same rule: a node
   that has not finalized the block cannot confirm it. A batch from a stale fork
   fails and goes to the failure ledger. A bridge-wide read/write lock
   (`confirmed_writes`) orders these writes with the reader's comparison. No RPC
   call is made under the write lock.
6. **A confirmed read always wins, in the ledger and in the entry.** An upsert
   that says `confirmed` sets the row to `confirmed`, also over `retracted`, and
   `apply_leg` does the same with the leg. Everything else moves `provisional`
   only. So a leg the sweep retracted is confirmed again at `safe` when the fork
   flips back and the block is read again. Without the ledger half an entry
   could hold a confirmed leg whose row stays `retracted` (a swept row, a lost
   hot entry, then such a re-read). The reader finds the legs of a range by
   their confirmed rows, so it would never judge that leg. A row confirmed from
   a stale read is retracted by the reader.
   *Amended 2026-12-30:* any later read brings back a `retracted` row or leg,
   an overlay read too (ADR-026).
7. **The marker.** `protocol_metadata.op_interop.final` is written at every
   status. It is `true` when every active leg is confirmed and final
   (`lifecycle::settled`), so nothing the row shows can move back, and `false`
   otherwise, also for a retracted send. It is never absent: the merge does not
   remove a key. A row without the marker is from before this decision and
   counts as settled. It is not shown in `extra`.
   - The guarded overwrite also rewrites a stored `completed` whose marker is
     `false`, if it is not counted (ADR-021 decision 10, ADR-022).
   - The stats gate refuses a row whose marker is `false`, in the ADR-004
     branch too: a send to a chain that left the bridge's config counts on its
     own, but only once it is final, never when it is `invalidated`, and never
     while the row shows a relay that can still be taken back.
   - A counted row does not take a message whose marker is `false` (I4). This
     matters when such a chain returns to the config: the counted send stays
     `initiated` until the relay is final, instead of `completed` at `safe`.
8. **Late facts.** `MessageExpired` and `RefundETH` enter an entry only from
   blocks at or below the final frontier. Above it they are ledger rows only,
   and the finality reader applies them.
9. **Expiry.** A message cannot expire before its send is final. The confirmed
   expiry clock is `min(sweep_frontier, final_frontier)` (ADR-023).
10. **A block the reader cannot process** holds settling back for its chain. The
   reader repeats the range and records nothing in `indexer_failures`. The alert
   is a `finality_frontier` that stands still while the `finalized` head moves.
11. **Invariants.**
    - **I1.** `final_frontier(chain)` = stored `finality_cursor - 1`. Every
      confirmed leg of the chain at or below it, in any buffer entry, is on the
      final chain. The exception is a leg confirmed before the upgrade.
    - **I2.** After the frontier passed a block, no confirmed write at or below
      it is accepted without a check against the final chain.
    - **I3.** The cursor moves only after every log of the range is durable in
      the buffer or in a settled row, the canonical rows are flushed, and the
      ledger is corrected. A ledger row is never proof that its log was applied.
    - **I4.** A counted row (`stats_processed > 0`) is never moved back. So it
      is counted, and later changed, only from legs that are all final.

### RPC Fault Model

*Added 2026-12-30.* What the reader protects from, and where it stops. Combined
faults have no end, so the limit is written down.

**Covered**, at every block above the seed of the cursor:

- a node that is behind, or still on the fork a reorg replaced (decision 4);
- an answer by hash that belongs to another block, is empty, or lacks a log
  that the range answer or a `confirmed` ledger row has;
- a late confirmed batch (a retry, a catch-up, a rescan) that holds a log of a
  replaced block (decision 5);
- an error or a stop at any step (I3).

**Assumed.** Nothing checks these; a node that breaks one can leave wrong data:

- `eth_getLogs` returns logs of the asked range only, each with its true block
  number. A late fact from above the range would be applied as final;
- a node's `finalized` is on the right chain (its op-node follows op-supernode)
  and does not go back;
- one node answers a whole JSON-RPC batch, one entry after another. JSON-RPC
  allows any order; op-geth and reth keep it.

**Accepted.** Known cases that are not handled:

- *History below the seed.* The reader never reads the blocks that were already
  final at the first start. A catch-up or a retry there uses the common log
  reading of all indexers: an empty answer is taken as it is, and a partial one
  is checked only up to its highest log. If a node on an old fork answers, a
  relay is missed and the message stays `initiated`. Reading the range again
  (`RescanBlockRanges`) repairs it while the message is `initiated`. It was the
  same before this decision, for every block.
- *A log that the ledger does not hold as `confirmed`* and that the node leaves
  out of the range answer. This includes a row the sweep retracted before the
  fork flipped back: the message stays `invalidated` until the block is read
  again.
- *A send that a reorg moves while its destination is out of the config.* The
  new log is skipped like any message to an unconfigured chain, and the message
  stays `invalidated` until that block is read again with the destination
  configured.
- *A changed `expiry_window_secs`* gives a new deadline to the sends that are
  not final yet (ADR-023 decision 2).

A new case is a defect of this decision, and not a new line in the list above,
when one of these holds:

- it needs no RPC fault and no config change;
- it is worse than without this decision;
- one covered fault alone leads to a wrong count, which nothing can undo.

### Enforcement

*Amended 2026-12-30:* two storage tests in this list were renamed (ADR-026).

- Final flag, status, marker:
  `test_mark_final_flags_confirmed_legs_at_or_below_their_own_chains_frontier`,
  `test_apply_leg_keeps_the_final_flag`,
  `test_apply_confirmed_wins_over_any_state`, `test_settle_range_verdicts`,
  `test_is_unsettled`, `test_status_table_clock_expiry`,
  `test_status_table_onchain_expiry`,
  `test_message_clock_expiry_is_stored_only_when_it_proves_expiry`,
  `test_consolidate_completed_with_a_non_final_leg_is_kept`,
  `test_consolidate_marks_a_message_final_with_its_active_legs`,
  `test_settled_needs_every_active_leg_final`,
  `test_render_extra_holds_no_json_numbers`, `test_wrappers_flag_final_legs`,
  `test_queue_a_legacy_payload_below_the_frontier_becomes_final_when_touched`.
- Storage and stats: `test_overwrite_sql_has_the_guard`,
  `test_overwrite_unsettled_moves_back_an_unsettled_completed_row`,
  `test_overwrite_unsettled_refuses_settled_counted_and_expired_rows`,
  `test_stats_gate_never_counts_an_unsettled_op_interop_message`,
  `test_completed_above_the_final_frontier_is_kept_persisted_and_uncounted`,
  `test_confirmed_upsert_wins_over_any_state`,
  `test_op_interop_events_upsert_moves_every_state_but_confirmed`,
  `test_events_in_range_select_and_retract`,
  `test_settled_messages_are_completed_rows_without_a_false_marker`,
  `raise_finality_cursor_only_moves_forward_and_needs_a_row`.
- The reader: `test_finality_settles_a_message_once_both_legs_are_final`,
  `test_finality_source_moved`, `test_finality_source_dropped`,
  `test_finality_relay_dropped_then_relayed_again`,
  `test_finality_both_legs_moved`,
  `test_finality_reads_a_log_the_confirmed_stream_never_saw`,
  `test_finality_empty_answer_with_the_same_hashes_retracts_nothing`,
  `test_finality_empty_answer_after_a_reorg_finds_the_moved_send`,
  `test_finality_refuses_logs_of_a_stale_fork`,
  `test_finality_null_header_in_the_strict_read_changes_nothing`,
  `test_finality_strict_read_refuses_the_logs_of_another_block`,
  `test_finality_strict_read_refuses_an_answer_without_a_log_of_the_range`,
  `test_finality_strict_read_refuses_an_answer_without_a_log_of_the_ledger`,
  `test_finality_refuses_a_node_that_has_not_finalized_the_range`,
  `test_final_answers_need_a_node_that_has_finalized_the_block`,
  `test_finality_resumes_after_a_stop`,
  `test_finality_resumes_with_only_the_other_side_stored`,
  `test_finality_and_the_sweep_agree`,
  `test_finality_applies_facts_only_from_final_blocks`,
  `test_finality_an_orphaned_fact_never_reaches_extra`,
  `test_finality_orphan_without_an_entry_keeps_the_row`,
  `test_finality_a_repeated_range_does_not_raise_the_version`,
  `test_finality_a_second_retraction_keeps_the_first_time`,
  `test_finality_a_block_it_cannot_process_holds_the_cursor`,
  `test_finality_window_narrows_and_widens`, `test_finality_seed`,
  `test_finality_seed_fails_without_a_finalized_head`,
  `test_finality_stops_during_a_fetch`, `test_run_seeds_the_finality_cursor`,
  `test_run_starts_the_finality_readers`,
  `test_finality_never_passes_the_sweep_frontier`,
  `test_finality_judges_a_confirmed_leg_whose_ledger_row_is_retracted`,
  `test_finality_a_confirmed_read_revives_a_swept_leg_before_it_is_final`,
  `test_finality_a_send_to_an_unindexed_chain_counts_once_it_is_final`,
  `test_finality_a_counted_send_takes_only_a_final_relay`,
  `test_finality_a_final_send_with_a_provisional_relay_is_not_counted`,
  `test_finality_a_counted_message_read_again_is_not_marked_open`.
- The step order (I3): `test_finality_a_failed_step_is_followed_by_no_later_one`,
  `test_finality_a_stop_after_the_verdict_finishes_the_range`.
- The lock (I2):
  `test_finality_no_confirmed_write_between_the_verdict_and_the_frontier`,
  `test_finality_waits_for_a_confirmed_batch_in_its_ledger_write`.
- Confirmed writes:
  `test_process_refuses_a_stale_batch_at_or_below_the_final_frontier`,
  `test_process_above_the_final_frontier_asks_for_no_header`,
  `test_finality_a_late_read_from_a_lagging_node_is_refused`,
  `test_process_repeats_the_check_when_the_frontier_rises`,
  `test_finality_sees_a_confirmed_write_made_during_its_fetch`,
  `test_head_mock_serves_its_canonical_chain`.
- Expiry: `test_decide_due_table`, `test_missing_entry_decision_table`,
  `test_expiry_between_the_final_and_the_sweep_frontier_is_provisional`,
  `test_expiry_without_coverage_waits_for_finalized`,
  `test_expiry_a_non_final_source_is_rescheduled_and_not_versioned`.

## Alternatives Considered

- **Alert only.** The row and its stats stay wrong.
- **Repair at `safe` with a stats decrement.** The reverse stats projection is
  inexact (ADR-022).
- **Confirm at `finalized`.** `completed` would appear late, against the PRD.
- **A third `LogStream`.** Its cursor rules do not fit the step order above.
- **A `finalized_seen_at` column.** The cursor already says what was checked.

## Consequences

### Positive

- A reorg of confirmed blocks above `finalized` converges: once `finalized`
  passes them, status, `extra`, ledger states and stats follow the canonical
  chain. No ledger row is deleted.
- ADR-022's "a later confirmed read cannot revive it" is closed: the row and
  the leg in the buffer entry are revived at once.

### Negative

- Stats lag by the `safe → finalized` gap, about 20 minutes on the testnet pair.
  While `finalized` stalls, nothing settles and no new OP interop `completed` is
  counted.
- More writes. Each advance adds one `eth_getLogs` and at most one
  header, both with the node's `finalized` head in the batch. A
  confirmed batch at or below the final frontier (a retry, a catch-up) adds at
  least one header request.
- `message_expired` and `refund` appear in `extra` about 20 minutes later.
- A visible `completed → initiated`, `→ invalidated`, `→ pending_finality` or
  `→ expired`.
- A message that shows a non-final relay when its destination leaves the config
  is not counted until the destination returns.
- Not closed:
  - messages settled and legs confirmed before the upgrade, at blocks the
    reader never reads;
  - what the RPC fault model above assumes or accepts;
  - a source orphaned at the end of one window and re-included in the next shows
    `invalidated` until the next range;
  - a retry, a catch-up or a restart that reads a block after its message
    settled leaves a one-sided `pending_messages` row. Status and stats stay
    correct (gotcha "A One-Sided Replay Of A Finalized OP Interop Message…");
  - a reorg below `finalized`.
- Every RPC must accept a JSON-RPC batch of two requests. Without it nothing of
  that chain settles (stage `fetch`).
- Rollout: the first start on this build asks every chain of the bridge for its
  `finalized` head. One chain without an answer fails the start, and the bridge
  stays `Failed` until it is started again. Stop the old build gracefully: if a
  crash loses the hot entry of a stored `initiated` message and a reorg then
  drops its send, the row stays and later becomes `expired`.
- Rollback: an older build counts unsettled `completed` rows in its start-up
  backfill and leaves their `pending_messages` entries behind.

## References

- ADR-001, ADR-009, ADR-018, ADR-021, ADR-022, ADR-023
- `interchain-indexer-logic/src/indexer/op_interop/finality.rs`, `types.rs`,
  `indexer.rs`
- `message_buffer/persistence.rs`: `crosschain_messages_overwrite_unsettled`,
  `crosschain_messages_merge_unsettled_terminal`,
  `op_interop_events_on_conflict`
- `stats/indexed_chains.rs`: `message_countable_condition`
