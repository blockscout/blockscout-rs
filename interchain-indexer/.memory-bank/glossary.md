# Glossary

## Bridge

A configured cross-chain mechanism that the service indexes as a single logical
unit. In this repo, a bridge carries metadata such as `bridge_id`, type,
enabled flag, filtering settings, and per-chain contracts.

## Bridge Contract

A contract address on a specific chain that belongs to a configured bridge.
Bridge contracts tell the indexer which on-chain logs to stream for that
bridge.

## Configured Chain

A chain that exists in `chains.json` and has usable RPC configuration. In
practice, bridge filtering logic treats configured chains as the known endpoints
 the indexer can reason about directly.

## Unknown Chain

A chain endpoint referenced by observed events but not fully configured for the
current bridge. Unknown-chain handling is controlled by
`process_unknown_chains`.

## Home Chain

An optional bridge setting that narrows indexing to messages where at least one
endpoint equals a specific chain. It is represented by `home_chain_id`.

## Cross-Chain Message

The canonical stored representation of an interchain message flow. In this repo
it is assembled from one or more protocol events and persisted into
`crosschain_messages` when the system has enough information.

## Cross-Chain Transfer

A transfer attached to a cross-chain message, typically representing token
movement associated with ICTT flows. Finalized transfers are stored in
`crosschain_transfers`.

## Pending Message

Intermediate persisted state for messages that are not yet final or were
offloaded from the hot in-memory buffer. Pending rows allow progress without
requiring every message to finalize in memory.

## Message Buffer

The tiered state assembly layer that keeps active message state in memory and
persists colder state to the database. It is the central mechanism for
assembling cross-chain state from multiple events over time.

## Consolidation

The step where the current buffered message state is evaluated and converted
into a `ConsolidatedMessage` candidate. Consolidation may return:

- nothing yet
- a partial consolidated state
- a final consolidated state

## Finality

The repo-specific condition under which a message is ready for canonical final
storage. For Avalanche flows, finality is more complex than “an execution event
exists”; it depends on execution success and, for ICTT, transfer completion.

## Terminal Status

`completed`, `failed` or OP interop `expired`: the row never again holds a
non-terminal status (ADR-021, ADR-023, `MessageStatus::is_terminal`). A stored
`completed` never becomes `expired`. Not the same as `is_final` (the
buffer entry may be evicted) or as countable (stats may count the row).
One exception: an OP interop `completed` that has not settled can move back
(ADR-025).

## Checkpoint

Persisted cursor state that lets an indexer resume log streaming safely after
restart. Checkpoints are updated from message-buffer maintenance rather than
directly from raw log observation.

## Projection

A derived write from canonical tables into aggregate tables. In this repo,
stats are projections from `crosschain_messages` and `crosschain_transfers`,
not primary ingestion tables.

## Observability Horizon

The stats layer's eligibility rule (ADR-004): a message or transfer counts
once the evidence it is still missing can no longer arrive, because the chain
that would produce it is not indexed by that bridge. Answered by exactly one
method, `IndexedChains::may_observe(bridge_id, chain_id)`, used identically by
projection and by the read-side unindexed-chain filter. Distinct from
protocol finality — a message can be observability-horizon-countable while
its protocol `status` is still `Initiated`.

## `IndexedChains`

The per-bridge set of chains a bridge actually indexes (a configured
contract there), built once at startup from the in-memory `bridges.json`
config — never from the `bridge_contracts` table, which is stale exactly when
backfill needs an accurate set. `AllIndexed` (no config, permissive default)
or `PerBridge(HashMap<bridge_id, HashSet<chain_id>>)`. A bridge absent from
the map is permissive (existing history stays countable); a bridge present
with an empty chain set is restrictive (a misconfiguration surfaced by a
startup warning). See `interchain-indexer-logic/src/stats/indexed_chains.rs`.

## Countable / Deferred (Stats)

The two outcomes of the observability-horizon eligibility check. *Countable*
means a message/transfer's missing evidence either arrived or can never
arrive, so it is safe to count now (increments `stats_processed` and the
matching aggregate). *Deferred* means the evidence could still arrive later
(its chain is indexed by the bridge), so the row waits, uncounted, for a
future flush. Deferral is re-evaluated, not remembered — a deferred row is
simply re-checked the next time its canonical key is flushed.

## Union-Find Asset Merge

The strategy for resolving bridged-token identity in `stats_assets` /
`stats_asset_tokens` (ADR-004): a transfer is an edge between two token
vertices, an asset is a connected component, and linking two tokens already
in different components merges the components (repointing tokens, edges,
transfers, then deleting the losing row) rather than refusing. The only
unresolvable conflict is two different tokens of one chain landing in the
same asset. See `merge_assets` / `ensure_asset_for_transfer` in
`stats/projection.rs` and `gotchas.md`, "Stats Asset Mapping Conflicts Merge;
Only Same-Chain Collisions Skip."

## Canonical Identity / Observed Identity (xDai)

Two different answers to "which message is this?" for one xDai destination
event. The **observed identity** is the raw `bytes32` exactly as the log
carried it, classified by magnitude into `MessageIdentity::Nonce` or
`MessageIdentity::SourceTransactionHash`. The **canonical identity** is the one
the message is keyed and stored under: for a hash-keyed completion whose source
receipt holds a modern nonce-bearing event, it is that nonce, and the raw hash
survives only as provenance. They differ only on that path; everywhere else the
two coincide. Identity kind says nothing about correctness — see
*Multiple Execution* and ADR-014.

## Multiple Execution (xDai)

More than one distinct destination transaction resolving to the same canonical
identity, i.e. the same transfer paid out twice. The first one **in indexer
processing order** stays canonical in `crosschain_messages` /
`crosschain_transfers`; every later one becomes a row in
`amb_message_anomalies` (`event_kind = 'destination_execution'`) and an entry in
the public `protocol_metadata.multiple_executions` namespace. A hash-keyed
completion is never anomalous by itself — multiplicity is the predicate, not
identity kind (ADR-014).

## Destination Execution Channel

The defaulted `Consolidate::destination_executions` method: a protocol's way of
reporting observed destination executions to the maintenance transaction, where
they can be compared against the stored row. `consolidate` cannot read the
database, so the comparison cannot live there. Returns a plain `Vec` because it
runs before the transaction opens. AMB and Avalanche inherit the empty default
and pay nothing for it.

## Detached Evidence Channel

The defaulted `Consolidate::detached_evidence` method: an entry that cannot
consolidate on its own (a late validator signature, or an OP interop
`MessageExpired` / `RefundETH`, for an already finalized message) reports its
confirmations and/or a `protocol_metadata` patch, and the maintenance
transaction attaches them to the stored `crosschain_messages` row with the same
key (`persistence::attach_detached_evidence`). It never writes a status and
never inserts a row. Only an entry that held nothing but that evidence is
resolved and evicted. Returns `Option`, not `Result`, because it runs before the
transaction opens. AMB and Avalanche inherit the `None` default. See ADR-015 and
ADR-023.

## Teleporter / ICM

Avalanche native interchain messaging protocol. In this repo, Teleporter / ICM
events are the main message-level signal for the Avalanche indexer.

## ICTT

Avalanche Inter-Chain Token Transfer protocol. ICTT events extend message flows
with token transfer semantics and affect finality and stats behavior.

## ICM Payload / `TransferrerMessage`

The ICTT envelope carried inside `TeleporterMessage.message`, decoded by
`indexer/avalanche/ictt_payload.rs`. Its `messageType` classifies the hop
into `REGISTER_REMOTE`, `SINGLE_HOP_SEND`, `SINGLE_HOP_CALL`,
`MULTI_HOP_SEND`, or `MULTI_HOP_CALL`. `SINGLE_HOP_*` means a destination
credit event is expected before the transfer is complete; `MULTI_HOP_*` /
`REGISTER_REMOTE` mean none will ever arrive for this message id (a multi-hop
first leg re-sends under a *new* id at the home chain instead of crediting a
recipient) — this classification is what lets `consolidation.rs` finalize
such a message without waiting forever for a destination event that will
never come. Decoding enforces a canonicity round-trip (re-encode and
byte-compare) to reject non-canonical ABI encodings or trailing bytes.

## Incoming ICTT Reconstruction

The second transfer-building path in `consolidation.rs`
(`try_reconstruct_transfer` / `build_reconstructed_transfer`), which builds a
`crosschain_transfers` row purely from the ICM payload and a receiver-side
ICTT effect when the source chain is unconfigured (no `send` event will ever
arrive). Fires only for `SINGLE_HOP_SEND` / `SINGLE_HOP_CALL`; never races a
real `send` event; gated per bridge by `bridges.json`'s
`reconstruct_incoming_ictt_transfers` (default `true`).

## Unindexed-Chain Read Filter

The opt-in read-side surface built on `IndexedChains::may_observe`:
`include_unindexed_chains` (request field, default `false`) widens list and
stats endpoints to include rows a bridge could not have fully observed;
`has_unindexed_chain` (response field on messages/transfers) flags such rows
either way; `indexed_chain_ids` (response field on `Bridge`) reports a
bridge's actual configured chain set. See `stats-subsystem.md`.

## Source-Indexed Data

Data attached to a message when the source-side chain was indexed directly.
Presence of source-side fields such as `src_tx_hash` is often the stable signal
for “source-indexed” semantics.

## Destination-Indexed Data

Data attached to a message when the destination-side chain is the indexed side
or when only destination-side observations are available.

## Cluster

An operator-configured named preset of the four cluster filter fields
(`home_chain_id`, `counterparty_chain_ids`, `bridge_ids`,
`include_unindexed_chains`), served under `/api/v1/clusters/{cluster_id}/…`.
Defined in `clusters.json` (see the README) and validated at startup.

## ReadScope

The typed form of the four cluster filter fields that Read API handler cores
take (`interchain-indexer-server/src/services/scope.rs`). Legacy entry points
build it from query params; cluster entry points take it from the
`ClusterRegistry`.

## Universe Semantics

A cluster route never returns rows outside the cluster. Chain directories
intersect with the cluster chain set, per-chain stats derive focal and peers or
reject the path chain, and empty intersections are empty.

## Raw Execution (OP Interop)

One `CrossL2Inbox` `ExecutingMessage` log, stored as an `op_interop_events` row
of any origin. It is linked to a message only if it delivered that message. It
carries no status and is not listed.

## Relay Window (OP Interop)

The messenger-origin `ExecutingMessage`s of a transaction since the previous
`RelayedMessage`. Those of the relay's source chain are its candidates, and
consolidation picks the delivering one by content.

## Provisional / Confirmed / Retracted (OP Interop Leg State)

The journal state of one `op_interop_events` row and of the buffered leg it
mirrors. `provisional` is read above the confirmation tag; it moves to
`confirmed` (the confirmed stream wrote the same `(bridge_id, chain_id,
block_hash, log_index)`) or `retracted` (the sweep, ADR-022, or the overlay
after an unsafe reorg, ADR-026). A later overlay read moves `retracted →
provisional` (ADR-026). The finality reader can also move `confirmed →
retracted`, and `retracted → confirmed` (ADR-025).

## Unsettled Entry

A buffer entry holding at least one candidate that is not both confirmed and
final (`Message::is_unsettled`, `ConsolidatedMessage.unsettled`). It is written with
the guarded overwrite instead of the merge and, while partial, persisted to
`pending_messages` in the maintenance transaction.

## `pending_finality`

Non-terminal message status: relayed, with an active source or relay leg that
is not yet confirmed.

## `invalidated`

Non-terminal message status: every source candidate was retracted. The row is
kept visible, never deleted, and any later source revives it, provisional or
confirmed.

## Confirmation Sweep

`op_interop::sweep::sweep`: retracts the provisional ledger rows at or below a
frontier and outside open failed ranges, in the buffer (durably) first, then in
the ledger.

## Optimistic Overlay (OP Interop)

The per-chain loop (`op_interop::overlay`) that reads `(confirmed head, latest]`
and shows its messages as provisional. It always runs (no setting since
2026-12-03). It is
not a scanner of record: no checkpoint, no failure rows (ADR-022). It follows
reorgs of the unsafe chain by the hashes of the heads it has seen (setting
`detect_unsafe_reorgs`, on by default; ADR-026).

## Confirmed Reach

`ChainProgress.confirmed_reach`: the highest block of any realtime batch the
confirmed stream has started to apply. Raised under a lock before the batch
writes; the overlay never writes or applies at or below it.

## Sweep Frontier

`ChainProgress.sweep_frontier`: the end of the last confirmed realtime range
that is fully handled (processed, failures recorded). The sweep never looks
above it. Never the RPC tag head.

## Final Frontier (OP Interop)

`ChainProgress.final_frontier`: the highest block of a chain the finality reader
has checked and applied (`finality_cursor - 1`). A confirmed leg at or below it
is final (ADR-025).

## Settled Message (OP Interop)

A message whose stored row is `completed` and whose
`protocol_metadata.op_interop.final` marker is not `false`. Both legs are final,
and it can no longer move back (ADR-025).

## Finality Reader (OP Interop)

The per-chain loop (`op_interop::finality`) that reads every block again when
`finalized` passes it, applies the logs, retracts confirmed rows that are not on
the final chain, and marks legs final (ADR-025).
