# OP Interop: How The Overlay Sees The Unsafe Chain, And When A Reorg Becomes Visible

## Scope

How the OP interop indexer observes blocks between `safe` and `latest`, what it
does when those blocks are replaced, and what limits how fast a replaced message
is shown correctly.

In scope: the optimistic overlay (`overlay.rs`), the confirmation sweep
(`sweep.rs`), the leg states they write, and the size of the `safe`..`latest`
window on real networks.

Out of scope:

- blocks between `finalized` and `safe`: the finality reader owns them (ADR-025);
- the protocol model and the replacement experiments
  (`op-interop-protocol-and-indexing-fit.md`);
- other indexers: they have no unsafe reading.

Code read at `ea34ee70` (2026-12-30). Evidence tags: **[V]** verified in code or
measured; **[I]** inferred, not tested.

## Short Answer

This section and the flow below describe the state before ADR-026
(`../adr/026-op-interop-overlay-follows-block-hashes.md`), which closed the gap.
See "How It Works Now".

- The overlay follows block **numbers**, not hashes. It reads each height once
  and never notices that a block it read was replaced.
- Two things are therefore wrong until the confirmed stream passes the height,
  one `safe` lag later: a removed message still looks alive, and a message
  included at an already read height is missing.
- **[I]** Closing this does not need a new indexing architecture. The status
  fold, the guarded overwrite, the stats gate and the retraction order already
  allow a provisional leg to go away. Missing are a reorg signal, a re-read of
  the window, and one state move, `retracted → provisional`.
- After Lagoon `safe` is cross-safe and shared by the whole dependency set, so
  the window of a fast chain grows to that of the slowest one.

## Why This Matters

The product separates "relayed, not final" from "invalidated", and most of that
difference plays out inside this window. Its length is the time a user can look
at a message that no longer exists.

## Source-of-Truth Files

- `interchain-indexer-logic/src/indexer/op_interop/overlay.rs`: `tick`,
  `OverlayState`, `LatestHeader`, `after_tick`, `coverage_clock`
- `interchain-indexer-logic/src/indexer/op_interop/sweep.rs`: `sweep` and its
  three steps
- `interchain-indexer-logic/src/indexer/op_interop/indexer.rs`: `ChainProgress`
  (`confirmed_reach`, `sweep_frontier`), `process_batch`
- `interchain-indexer-logic/src/indexer/op_interop/types.rs`: `apply_leg`,
  `retract_legs`
- `interchain-indexer-logic/src/indexer/op_interop/lifecycle.rs`: `status`
- `interchain-indexer-logic/src/message_buffer/persistence.rs`:
  `op_interop_events_on_conflict`, `provisional_op_interop_events`,
  `retract_op_interop_events`
- ADR-022 (overlay and retraction), ADR-023 (expiry), ADR-025 (`finalized`),
  ADR-026 (block hashes)

## Key Types / Tables / Contracts

- `op_interop_events.state`: `provisional | confirmed | retracted`. The key holds
  the block hash, so the same log in two forks is two rows.
- `OverlayState`, in memory only: `next_from`, the next height to read, which
  goes back after an unsafe reorg; `heads`, the `latest` heads seen above the
  reach; `width`, the blocks per read.
- `LatestHeader`: the decoded `latest` block, with `number`, `hash`,
  `parentHash` and `timestamp`.
- `confirmed_reach`: the overlay writes nothing at or below it.
- `sweep_frontier`: the sweep retracts nothing above it.
- `OverlayRun`: the blocks the overlay claims to have covered. The provisional
  expiry clock trusts it.

## Step-by-Step Flow

### Before ADR-026 [V]

1. Each tick (`pull_interval_ms`, 1 s by default) first sweeps up to
   `sweep_frontier`, then asks for the `latest` header.
2. It reads `[max(next_from, confirmed_reach + 1), latest]`, at most
   `batch_size` blocks, and writes the legs as `provisional`.
3. It moves `next_from` past the range. A head below `next_from` means "nothing
   to read"; the tick does not ask why the head is lower.
4. When a block is replaced, nothing happens in the overlay. New blocks at
   heights below `next_from` are not read.
5. When `safe` passes the height, the confirmed stream reads the canonical block
   and confirms its legs. The next sweep retracts the provisional rows that were
   not confirmed: buffer first, then one flush, then the ledger.

After a restart the overlay starts above the `safe` head, so it reads the whole
window again. New inclusions then appear, but old legs still wait for the sweep.

### How It Works Now

ADR-026, with `detect_unsafe_reorgs` on (the default):

1. The overlay remembers number and hash of each `latest` head above the reach,
   before it reads the logs.
2. Each tick it checks that the highest remembered head at or below the current
   one is still on the chain. `latest` and its `parentHash` answer for the last
   two heights; an older one takes one header. A replaced head is dropped with
   everything above it, the search goes down, and `next_from` goes back. So a
   lower head does prove a reorg when a remembered head at or below it was
   replaced.
3. While a remembered head is above the current one, the overlay waits.
4. After every clean read it retracts the provisional rows whose block is gone,
   with the sweep's code and order.
5. Any later read brings a `retracted` leg back. The flush can do it too,
   because it can hold the newer state.
6. All block hashes and logs of one tick come from a node that has the tick's
   head block.

The sweep at `safe` stays as the backstop. A restart loses the remembered heads,
but the first reads after it correct the old rows.

## Invariants

- The confirmed stream owns every height at or below `confirmed_reach`; the
  overlay owns the heights above it. A row retracted by the sweep or the finality
  reader is therefore below anything the overlay writes in the same run. **[I]**
  So the only retracted legs an overlay read brings back are those of unsafe
  blocks.
- `retract_op_interop_events` and `retract_legs` never touch a confirmed leg when
  called for provisional ones, so a confirmation racing a retraction wins.
- Applying a log the entry already holds changes nothing and raises no version
  (`ExpiryQueue::alter_unrecorded`), so reading a height twice is safe.
- Overlay and sweep changes record no block, so cursors do not depend on unsafe
  data.
- Stats count a message only when it has settled at `finalized` (ADR-025), so
  moves inside this window need no decrement.

## Failure Modes / Observability

- A found reorg is logged ("overlay found a replaced unsafe block") and counted
  in `interchain_indexer_op_interop_unsafe_reorgs_total`. Retracted rows are in
  `interchain_indexer_op_interop_legs_retracted_total` and `retracted_seen_at`,
  which is a detection time, not the time of the reorg.
- With `detect_unsafe_reorgs` off, a replaced unsafe block gives no signal until
  the sweep, one `safe` lag later.
- A head below the remembered ones makes the overlay wait ("overlay waits for
  the chain to pass the heads it has seen", `debug`). This can be a rollback or
  a node that is behind.
- RPC nodes on different unsafe forks give refused answers, which count in
  `interchain_indexer_op_interop_overlay_errors_total`, and delay the messages.
  When a node on the old fork also names `latest`, statuses go back and forth
  for some ticks. One backend per chain (the advice in
  `config/op-interop/ENVs.md`) avoids it.

### Window Size, Measured [V]

Public RPCs, 2026-12-30, 48 samples 10 s apart. Lag is `latest − safe` by block
time.

| Chain | Lagoon | min | median | max |
| --- | --- | --- | --- | --- |
| OP Sepolia | active | 70 s | 479 s | 714 s |
| Unichain Sepolia | active | 313 s | 519 s | 753 s |
| OP Mainnet | not active | 14 s | 84 s | 230 s |
| Unichain | not active | 88 s | 313 s | 589 s |

- **Testnets share one `safe`.** The time of the `safe` block was equal to the
  second in 41 of 48 samples, and both stood still for almost 7 minutes.
- **They can differ while `safe` advances.** OP Sepolia was up to 674 s ahead.
  Unichain Sepolia reached one of the same marks about 40 s later. **[I]** Its
  public RPC receives the shared value later. The sampling ended before the two
  met again.
- **Mainnet chains are independent.** The difference ranged from −40 s to
  +480 s and was never zero. `lagoon_time` for both is 1799683201 (2027-01-11
  16:00:01 UTC, superchain-registry), and `0x42…22`–`25` have no implementation
  yet. **[I]** After it, the window of OP Mainnet grows to at least that of
  Unichain, because cross-safe cannot pass the slowest chain of the set.
- **The window can exceed one request.** 753 s is 753 blocks on Unichain
  Sepolia: above the default `batch_size` (500) and close to the 1000-block
  `eth_getLogs` limit of its public RPC.

## Edge Cases / Gotchas

- **An invalid relay is not removed early by the chain itself.** The supernode
  replaces its block only when the block becomes local-safe. On the local devnet
  cross-safe then followed within about 75 s
  (`op-interop-protocol-and-indexing-fit.md`, update 2026-12-16). So for that
  relay faster detection gains little. For messages in the blocks above it,
  which are replaced too, it can gain up to the whole window.
- **A source reorg shows on the message before the relay is replaced.** Once the
  source leg is retracted, the fold gives `invalidated` whatever the relay says.
- **Coverage can be false after a reorg.** `after_tick` joins runs by number
  only. A found reorg cuts the run (ADR-026). Until it is found, or with
  detection off, `OverlayRun` still claims replaced heights, and the clock can
  prove a provisional `expired`. It needs a message at its 7-day deadline, and
  the confirmed relay corrects it.
- **`expired` is sticky for provisional data.** A relay read by the overlay does
  not replace a provisional `expired`; only a confirmed one does (ADR-023). A
  wrong early retraction near the deadline would show `expired` until `safe`.
- **All ledger kinds are affected.** Rows such as `executing_message`,
  `message_expired` and `refund_eth` are provisional too, with or without a
  buffer entry. A retraction must select by state, as the sweep does, not by leg
  kind.
- **"Realtime" ends at the API.** A client sees the change only when it asks
  again.

## Change Triggers

Update this note when:

- the reorg search or the settle step of the overlay changes;
- the state rules of `op_interop_events` or `apply_leg` change;
- the confirmation tag or `ChainProgress` changes;
- Lagoon activates on mainnet: measure the window again.

## Open Questions

- How often unsafe blocks are replaced on public OP Stack chains. Not measured.
- Whether public RPCs behind a balancer serve different unsafe forks at the same
  time, and for how long.
- Whether `safe` on the testnet pair always meets again after an advance, and
  how fast.
