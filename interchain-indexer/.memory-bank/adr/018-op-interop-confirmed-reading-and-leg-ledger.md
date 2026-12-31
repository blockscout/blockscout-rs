# ADR-018: OP Interop Indexer Reads Confirmed Blocks Only And Keeps A Leg Ledger

**Date:** 2026-11-14

**Authors:** @EvgenKor

**Status:** Accepted

## Context

OP Stack native interop (the Lagoon hardfork) lets a message sent through
`L2ToL2CrossDomainMessenger` on one chain be relayed on another chain of the
same dependency set. The protocol facts the indexer relies on (event grammar,
the two hashes, the absence of a failure event) are in
`research/op-interop-protocol-and-indexing-fit.md`.

Two properties of the existing pipeline matter here:

- `LogStream` follows `latest` and has no rollback. Upserts into
  `crosschain_messages` are merge-only, stats projection is additive, and
  checkpoint cursors are monotonic.
- An unsafe block that holds an `ExecutingMessage` whose initiating message
  turns out to be invalid is replaced by the sequencer, at the same height with
  a different block hash. Nothing in this pipeline can retract what was written
  from the replaced block.

Every interop log is also useful as evidence, independent of the message row
built from it: where exactly was it observed, in which block.

## Decision

### 1. Read only up to a confirmed block tag

The OP interop indexer reads only up to a block tag: `finalized` by default,
`safe` by setting (`confirmation_block_tag`). `latest` is not representable in
the settings type. The tag bounds the realtime head of the `LogStream`
(`HeadBlockTag`, resolved with `eth_getBlockByNumber(<tag>, false)`) and seeds
the first-start cursors of a pair that has no checkpoint. An unavailable head,
a `null` head, or a head behind the cursor means wait; there is **no fallback
to `latest`**. All other indexers keep the `Latest` default with the same RPC
call as before.

*Amended 2026-11-26 by ADR-022:* with `optimistic_overlay`, a second read goes
up to `latest`. It writes only provisional ledger rows and buffer legs, records
no block and moves no checkpoint; only the confirmed stream confirms.

*Amended 2026-12-03:* the tag is fixed in code at `safe` (`CONFIRMATION_TAG`
in `indexer/op_interop/mod.rs`) for both the confirmed stream and the
overlay's starting point. `confirmation_block_tag` is removed; a config that
still sets it fails at startup (`deny_unknown_fields`). Why:

- The PRD's "relayed (final)" begins when the source leg is
  "cross-safe/finalized", that is at cross-safe. At `finalized` a relayed
  message stayed `pending_finality` about 20 minutes longer than that (staging
  run 2026-12-01/02: ~31 minutes from send to `completed`).
- The reason for the old default does not hold. OP's interop-prep notice
  (docs.optimism.io/notices/interop-prep) says that on an op-node which is not
  a Light CL following op-supernode, neither `safe` nor `finalized` can be
  trusted, and it requires every op-node, RPC nodes included, to run as a
  Light CL from Lagoon on. A correctly wired RPC is a precondition for both
  tags, and on such an RPC `safe` is cross-safe.
- Not closed: an L1 reorg before L1 finality can still roll a cross-safe
  block back. Normally the batch is posted again and the same block, with the
  same hash, is derived; a deep L1 reorg can change it. Nothing below the tag
  is rolled back or detected (ADR-021 decision 10), so such a block leaves its
  confirmed rows, statuses and stats in place.

The overlay read above the tag is no longer optional either: it always runs
(ADR-022, amendment 2026-12-03).

*Amended 2026-12-14:* the overlay's coverage also drives a provisional
`expired`, which the confirmed frontier confirms (ADR-023 decision 3).

*Amended 2026-12-16:* the "Not closed" L1-reorg case above was reproduced
twice on a local op-supernode devnet
(`research/op-interop-protocol-and-indexing-fit.md`, update 2026-12-16):
once with L2 `finalized` still at genesis, and once (2026-12-17) with
`finalized` 69 blocks below the first changed block. It is wider than
written:

- **A leg that the reorg re-includes below the realtime cursor is never
  read.** The confirmed stream resumes above its cursor, and the overlay
  never re-reads a height it has passed. A send re-included one or two
  blocks lower was missed.
- **The stale state can be a false `completed`.** The relay no longer
  existed. The message was still counted in stats, and its ledger rows stayed
  `confirmed` on orphaned block hashes.
- **Nothing reports it.** There is no WARN and no `indexer_failures` row. A
  restart does not change it, because the stored cursor is above the
  re-included leg.

The trigger is an L1 reorg deeper than the derivation conf depth, so that L2
`safe` moves back. To change the L2 blocks it must also be deeper than the
sequencer conf depth. Around the reset, the EL `safe` stepped back block by
block and then fell to the finalized head for 11–16 s, while `finalized`
never moved back. The "head behind cursor means wait" rule held.

*Amended 2026-12-29:* closed by ADR-025 for every block above `finalized`.
A second read at `finalized` applies the re-included legs and moves the
orphaned rows `confirmed → retracted`. It needs no stats decrement, because a
message is counted only once both legs are final, and no cursor rewind,
because the reader has its own cursor. A reorg below `finalized` stays outside
the model.

*Amended 2026-12-30:* above `safe` the overlay now reads replaced heights again,
so "the overlay never re-reads a height it has passed" (amendment of
2026-12-16) no longer holds there (ADR-026).

### 2. Fetch logs only

No receipts and no block headers. Block hash and block timestamp come from the
`eth_getLogs` rows. A log row without a block hash, timestamp, index or
transaction hash is a processing failure attributed to its block, so it lands
in `indexer_failures` and is retried; it is never skipped silently.

*Amended 2026-12-29:* headers are also fetched to check hashes, never for log
data: the finality reader and late confirmed batches compare an `eth_getLogs`
answer with the node's block hash, and the reader can read a range by
`blockHash` (ADR-025). The overlay and the expiry job already read block times
from headers (ADR-022, ADR-023, amendments 2026-12-14).

*Amended 2026-12-30:* the overlay also fetches headers to compare block hashes
(ADR-026).

### 3. Grammar pinned in code, versioned by `(address, block)`

Contract entries in `bridges.json` carry a `kind` (`cross_l2_inbox`,
`l2_to_l2_messenger`) and a grammar `version`, not an ABI. The event
signatures and their `topic0` literals live in `indexer/op_interop/version.rs`;
the literals are transcribed from live logs, not derived from the `sol!`
types they check. Version windows are resolved by `(address, block)` exactly as
ADR-006 describes. A wrong kind, address or version is a startup error.

### 4. Identity is the messenger `messageHash`

`crosschain_messages.native_id` is the messenger `messageHash`, computed on the
source side and carried as the third topic of `RelayedMessage`.
`ExecutingMessage.msgHash` is the hash of the source *log*, an attribute and a
cross-check; it is never a key. A destination-first entry waits in the buffer
for its source: no canonical row is written for a destination-only entry.

### 5. The `op_interop_events` ledger

*Amended 2026-11-25 by ADR-020:* the table was created as `op_interop_legs`
and renamed `op_interop_events` before the branch was deployed. Once every
`CrossL2Inbox` execution is a row, not every row is a leg of a message.

One row per observed interop log, keyed
`(bridge_id, chain_id, block_hash, log_index)`, with the block hash stored from
the start so two observations of one height can coexist later. There is no
foreign key to `crosschain_messages`: `message_id` links by value, and a leg
row must be able to outlive a deleted message. Rows are upserted on that key;
duplicate keys inside one flush are de-duplicated before the statement,
because they would otherwise be a statement error that rolls back the
maintenance transaction.

*Amended 2026-11-24 by ADR-020:* rows are written for every
`ExecutingMessage` of any origin; `message_id` / `message_hash` are nullable
and set only on the execution that delivered a message; raw executions are
written at ingestion, legs at the flush.

*Amended 2026-11-26 (ADR-020):* every leg is written when its log is read:
`sent_message` and `relayed_message` rows linked by `message_id` /
`message_hash` (known from `messageHash`), next to the unlinked executions,
before the batch's buffer actions. The flush writes the same rows again and
links the delivering execution.

### 6. Amendment to ADR-010 decision 3

ADR-010 keeps `protocol_metadata` sparse for resolved messages. The
`op_interop` namespace is the exception: it is written for **every** OP
message, is never cleared, and is merged **one level deep** at upsert
(`crosschain_messages_on_conflict`), because it is one object with a
sub-object per leg and a source-only flush can follow a complete one (a retry
or rescan re-reads the source block after the message was finalized and
evicted). Every other namespace still merges with a shallow `||`.

## Alternatives Considered

### Alternative 1: Read `latest` and handle reorgs

Would match the other indexers and have no latency, but needs retraction of
messages, stats and cursors that the pipeline was built without.

### Alternative 2: A per-bridge block tag

A tag on `bridges.json` instead of an indexer setting. Rejected: the tag is an
operational choice about RPC topology (`safe` is cross-chain validated only
behind op-supernode), not a property of the dependency set.
*Amended 2026-12-03:* the tag is no longer configurable at all (decision 1);
the RPC topology is a precondition for any tag, not a reason to pick one.

### Alternative 3: JSON ABI in the config

Rejected: the grammar is small, fixed per revision, and a mistyped ABI would
index nothing silently. With pinned literals, a signature string that does not
hash to its `topic0` literal is a startup error. This checks the code against
itself, not against the chain: the deployed contract's `version()` is not
read, so an event changed on chain still shows only as "no events".

### Alternative 4: A destination-only completed row

Writing a `completed` row from a relay alone would lose the source side and
need a later merge into a row without `src_chain_id` or `init_timestamp`
(both NOT NULL).

### Alternative 5: Render `extra` from the ledger at read time

Keeps the message row small but turns every list endpoint into a join, and the
ledger deliberately has no link to the message table.

## Consequences

### Positive

- Nothing written can be retracted by a reorg of an unconfirmed block.
  *Amended 2026-11-26 by ADR-022:* confirmed rows still cannot be; provisional
  rows are retracted by the confirmation sweep.
- No receipt or header RPC load: one `eth_getLogs` per range per chain.
- Per-leg evidence, with block hashes, is kept for a sent message even if it
  never completes. A relay seen before its source is not in the ledger yet:
  ledger rows are written with the message row, so that leg stays in
  `pending_messages` until the source leg arrives. *Amended 2026-11-24 by
  ADR-020:* its `ExecutingMessage` is, unlinked, from ingestion on; the
  `relayed_message` row still waits. *Amended 2026-11-26:* it no longer
  waits; it is written at ingestion.

### Negative

- Indexed data lags the chain by 20 to 30 minutes at `finalized`.
  *Amended 2026-12-03:* at `safe` (decision 1), by minutes: 3 to 9 on the
  devnets and the demo pair, 200 to 600 blocks on the staging pair.
- `sender_address` is the `sendMessage` caller, a contract for most traffic,
  not the transaction origin: no transaction is fetched.
- A one-sided replay (retry or rescan of only one chain's block) of an
  already finalized message leaves a row in `pending_messages` that never
  finalizes. Harmless to the canonical row; accepted. A destination-only
  replay also writes nothing, so repairing a stored message needs a replay of
  both its source and destination blocks (see `gotchas.md`). *Amended
  2026-11-24 by ADR-020:* it now writes the block's `executing_message` rows
  (unlinked, or keeping an existing link), and still nothing else.
  *Amended 2026-11-26 (ADR-020):* such a replay now also writes the block's
  `relayed_message` row (linked).
- Nodes of one RPC pool can disagree about the confirmed head.

### Neutral

- Expiry and refund events and pull reads are out of this slice. ETH
  transfers are built in [ADR-019](./019-op-interop-eth-transfer-from-message-payload.md).
  *Amended 2026-11-24 by ADR-020:* pull reads are stored as raw executions,
  not listed.

## References

- `research/op-interop-protocol-and-indexing-fit.md`
- ADR-006 (version by block), ADR-010 (protocol metadata), ADR-014/015
- `interchain-indexer-logic/src/indexer/op_interop/`
