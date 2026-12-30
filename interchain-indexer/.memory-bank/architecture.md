# Architecture

## High-Level Data Flow

```text
Blockchain RPC
    ↓
LogStream (catchup + realtime modes)
    ↓ (Filter logs, batch by block)
Indexer Event Handlers (parse logs → typed events)
    ↓ (Group by transaction)
MessageBuffer.alter()
    ├→ Get-or-create buffer entry
    ├→ Mutate entry (add events)
    └→ Record cursor for safe advancement
    ↓
Maintenance Task
    ├→ Consolidate (check finality)
    ├→ Flush to PostgreSQL
    └→ Evict expired entries
    ↓
InterchainDatabase (upserts)
    ├→ crosschain_messages
    ├→ crosschain_transfers
    └→ pending_messages
```

## Core Abstractions

### CrosschainIndexer Trait

Location: `interchain-indexer-logic/src/indexer/crosschain_indexer.rs`

Plugin interface for bridge indexers.

```rust
pub trait CrosschainIndexer: Send + Sync {
    fn name(&self) -> String;
    fn description(&self) -> String;
    async fn start(&self) -> Result<(), Error>;
    fn lifecycle(&self) -> &InstanceLifecycle;
    fn get_state(&self) -> CrosschainIndexerState;
    fn get_status(&self) -> CrosschainIndexerStatus;
}
```

States: `Idle` → `Running` → `Stopping` → `Stopped`, or `Failed(String)`.

An instance is one-shot. `start` hands its indexing future, maintenance loop and
drain to `InstanceLifecycle` (`indexer/lifecycle.rs`), which all indexers share.
There is no per-indexer `stop`. A graceful stop lets both tasks finish their unit
of work and then drains the `MessageBuffer`; a forced stop aborts. A task that
ends by itself ends the whole instance as `Failed`.

### BridgeSupervisor

Location: `interchain-indexer-server/src/supervisor/`

Owns the indexer of every enabled bridge: builds a fresh instance with its own
database pool on each start, stops it, fences its database sessions, and runs
operations on one bridge under that bridge's lock. The shutdown of the service
and the `stopBridge`, `startBridge` and `wipeBridge` methods go through it
(ADR-024).

### OP Interop Indexer

Location: `interchain-indexer-logic/src/indexer/op_interop/`

Reads only logs, only up to a confirmed block tag (`HeadBlockTag` on
`LogStream`, ADR-018). Per transaction, `events::plan_transaction` (pure)
collects every `ExecutingMessage` and each relay's candidate executions;
`process_batch` writes every leg (linked) and every execution (unlinked) as
`op_interop_events` rows in one upsert, then `apply_actions` mutates
`MessageBuffer` entries keyed by the messenger `messageHash`.
`Message::consolidate` is infallible and selects the delivering execution by
content; `flush_to_final_storage` writes the legs and links that execution
(ADR-020). Besides `crosschain_messages`, every observed
`SentMessage`, `RelayedMessage` and `ExecutingMessage` log is written to
`op_interop_events`. A native ETH transfer through `SuperchainETHBridge`
is derived from the `SentMessage` payload (`op_interop/eth_transfer.rs`,
called from `Message::consolidate`); the bridge's `SendETH` / `RelayETH`
events (third contract kind `superchain_eth_bridge`) are cross-checks only
(ADR-019).

Every leg carries a state (`provisional | confirmed | retracted`) and a buffer
entry holds a candidate list per side; the pure fold `lifecycle::status` gives
the message status, including `pending_finality` and `invalidated`. An entry
with any non-confirmed candidate is written with the guarded overwrite
(`crosschain_messages_overwrite_unsettled`) and, while partial, persisted to
`pending_messages` with its flush; `sweep::sweep` retracts provisional rows
the confirmed stream passed (ADR-022). One overlay
loop per chain (`overlay.rs`) runs the sweep and reads above the confirmed
reach up to `latest`, always (no setting since 2026-12-03);
the per-chain `ChainProgress` holds the reach (raised before a confirmed batch
writes) and the sweep frontier (raised after its failures are recorded).
When a `latest` head the overlay has seen is replaced, it reads the heights
above the last common one again and retracts the rows of the replaced blocks
(`detect_unsafe_reorgs`, ADR-026).
`expiry.rs` runs one clock-expiry job per bridge, ticking every
`pull_interval_ms`. It uses two clocks per destination, never the wall clock:
`F'`, the confirmed and final frontier (`min(sweep_frontier,
final_frontier)`) and its block time, and `U`, the overlay's contiguous
coverage run when it joins the sweep frontier. Past either clock, it puts
a clock fact into `initiated` entries and the fold turns them into the
terminal `expired` (ADR-023). A fact proven by `U` is provisional: the row
shows `expired` but the entry is not final and stays held until `F'` passes
the deadline, when the job confirms it and the entry is flushed and evicted.
The job works from an in-memory queue (`expiry_queue.rs`) that is loaded once
at start and kept in step by the wrappers around every OP buffer mutation, so
it runs no periodic select. The late lifecycle
events (`MessageExpired`, `RefundETH` on the source chain,
`UndeliveredMessageExported` on the destination, fourth contract kind
`undelivered_message_exporter`) are written to the ledger at ingestion; the
first two enter the entry from final blocks only, and when the entry was
already evicted they reach the stored row through `detached_evidence`
(ADR-023, ADR-015).

`completed` appears at `safe`, but the message settles only at `finalized`.
One finality reader per chain (`finality.rs`, cursor `finality_cursor`) reads
every block again when `finalized` passes it: it applies every log, retracts
confirmed rows that are not on the final chain, and marks legs final. Until
both legs are final, the row carries `protocol_metadata.op_interop.final =
false`, stays in the buffer, is not counted in stats, and can move back
(ADR-025).

### MessageBuffer

Location: `interchain-indexer-logic/src/message_buffer/`

Tiered storage system for assembling cross-chain messages from multiple events:

- **Hot tier:** In-memory `DashMap` for fast access
- **Cold tier:** PostgreSQL for persistence
- **Features:** Entry versioning, TTL-based eviction, cursor tracking

### LogStream

Location: `interchain-indexer-logic/src/log_stream.rs`

Bidirectional blockchain log streaming:

- **Catchup mode:** Finite stream of historical blocks
- **Realtime mode:** Continuous stream of new blocks
- **Checkpointing:** Safe restart from last processed block

### Consolidate Trait

Location: `interchain-indexer-logic/src/message_buffer/types.rs`

Determines when a buffered message is ready for database persistence:

```rust
pub trait Consolidate: Clone + Send + Sync + 'static + Serialize + for<'de> Deserialize<'de> {
    fn consolidate(&self, key: &Key) -> Result<Option<ConsolidatedMessage>>;

    /// Observed destination executions, in first-appearance order. Defaulted
    /// to empty; only xDai implements it.
    fn destination_executions(&self, _key: &Key) -> Vec<DestinationExecution> {
        Vec::new()
    }

    /// Evidence (confirmations and/or a `protocol_metadata` patch) held by a
    /// dirty entry whose `consolidate` returned `Ok(None)`. Defaulted to
    /// `None`; xDai and OP interop implement it.
    fn detached_evidence(&self, _key: &Key) -> Option<DetachedEvidence> {
        None
    }
}
```

The second method is a **neutral observation channel**, not a second
consolidation path. `consolidate` cannot see the database, so a protocol that
must compare an observation against already-stored state reports its
observations here instead; `plan_maintenance` carries them into the maintenance
transaction, where `message_buffer::persistence::reconcile_destination_executions`
reads the stored row and decides. It returns a plain `Vec` because it runs
**before** the transaction opens — an `Err` there would abort plan building for
the whole bridge on every cycle. Protocols that do not participate pay nothing:
the default returns an empty vector and the reconciliation functions return
before their first query. See ADR-014.

The third method is a second channel of the same kind. A validator signature can
arrive after its message was finalized and evicted (backward catch-up delivers
older signatures in a later batch; a failure-ledger retry can replay an old
range). It then lands in a fresh entry under the same key that never
consolidates. `plan_maintenance` asks every dirty `NotReady` entry for its
confirmations, and `persistence::attach_detached_evidence` — after the
flush, before pending cleanup, inside the same transaction — checks with a
`SELECT` which keys already have a `crosschain_messages` row, inserts their
confirmations `ON CONFLICT DO NOTHING`, and resolves (clears from
`pending_messages`, CAS-evicts once) only entries that held nothing but
confirmations. Keys without a stored row stay buffered, so it never creates a
phantom message. Confirmation semantics are message-level: a row is a validator
whose signature belongs to an executed signing bucket that resolved to that
message, canonical or second execution, one row per validator. See ADR-015.

Three outcomes, not two: `Ok(None)` (not yet consolidatable), `Ok(Some(.. is_final:
false ..))` (partial — flushed but kept in the buffer), `Ok(Some(.. is_final: true
..))` (complete — flushed and evicted, only with a terminal status; a final
entry with a non-terminal status is kept as partial, ADR-021). "Ready for
finality" is not simply "all expected events received" for every protocol — see
`.memory-bank/research/message-lifecycle.md` for the full contract and
`interchain-indexer-logic/src/indexer/avalanche/consolidation.rs` for how
Avalanche's finality rule (execution success **and** ICTT completeness, where
completeness now also accounts for hops that never produce a destination
credit) fulfills it.

### `IndexedChains` (Stats Eligibility)

Location: `interchain-indexer-logic/src/stats/indexed_chains.rs`

The stats layer's single observability-horizon predicate: which chains a
bridge indexes, i.e. where its events can be observed at all. Answers "can
this evidence still arrive?" for both stats projection eligibility and the
read-side unindexed-chain filter, from one in-memory-config-derived set —
never from the `bridge_contracts` table. See
`.memory-bank/adr/004-stats-observability-horizon-and-asset-union-find.md`
and `.memory-bank/research/stats-subsystem.md`.

## Global Services

### ChainInfoService

Location: `interchain-indexer-logic/src/chain_info/`

Cached chain metadata (name, icon, explorer URLs). Falls back to "Unknown" for unconfigured chains.

### TokenInfoService

Location: `interchain-indexer-logic/src/token_info/`

Resolves token metadata (symbol, decimals, icon) via on-chain calls and Blockscout API. Uses per-key locking and background fetching to avoid duplicate requests.

<!-- TODO: Replace ASCII schema with more descriptive diagram from Notion -->
## Database Schema

```text
chains (id, name, icon, explorer, custom_routes)
    ↑
bridges (bridge_id, name, indexer, status)
    ↑
bridge_contracts (bridge_id, chain_id, address, kind)
    ↑
crosschain_messages (id, bridge_id, src_chain, dst_chain, status, ...)
    ↑
crosschain_transfers (message_id, bridge_id, token_address, amount, ...)

pending_messages (intermediate state before finality)
indexer_checkpoints (chain_id, bridge_id, block_number)
indexer_failures (error tracking)
tokens (cached token metadata)

stats_messages (bridge_id, src_chain_id, dst_chain_id, messages_count)
stats_messages_days (date, bridge_id, src_chain_id, dst_chain_id, messages_count)
stats_assets / stats_asset_tokens (logical bridged-token asset ↔ chain-local tokens, union-find merged)
stats_asset_edges (src_stats_asset_id, dst_stats_asset_id, bridge_id, src_chain_id, dst_chain_id, cumulative_amount) — binary since ADR-011: equal for a mirror edge, independent for a conversion one
stats_chains (chain_id, unique_transfer_users_count, unique_message_users_count — periodic snapshot, global exact)
stats_chains_by_bridge (bridge_id, chain_id, unique_transfer_users_count, unique_message_users_count — same worker, same transaction, per-bridge; backs GetChainsStats' bridge_ids filter, ADR-009)
```

Stats tables are projections from `crosschain_messages`/`crosschain_transfers`,
not primary ingestion tables — see `.memory-bank/research/stats-projection.md`
and `.memory-bank/research/stats-subsystem.md`.

## Indexer Implementations

### AvalancheIndexer

Primary implementation for Avalanche ecosystem:

- **Protocols:** Teleporter (ICM) cross-chain messaging + ICTT token transfers
- **Features:**
  - One sequential handler future per chain, joined with `try_join_all`
    inside the bridge's single task, so a slow or throttled chain cannot
    delay its siblings (ADR-008)
  - Blockchain ID resolution (native → EVM)
  - Transaction-grouped event processing
  - Incremental message state building
  - Chain-based event filtering
