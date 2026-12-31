# Exploration Map

## If You Need to Understand the Whole System

- `.memory-bank/project-context.md`
  - high-level repo scope, crate responsibilities, runtime components, and local workflow
- `.memory-bank/architecture.md`
  - high-level data flow summary and core abstractions
- `interchain-indexer-server/src/bin/interchain-indexer-server.rs`
  - process entrypoint and config bootstrap
- `interchain-indexer-server/src/server.rs`
  - startup wiring, DB initialization, config loading, services, and server launch
- `interchain-indexer-server/src/indexers.rs`
  - bridge-to-indexer wiring between config and logic
- then continue to:
  - `interchain-indexer-logic/src/indexer/avalanche/mod.rs`
  - `interchain-indexer-logic/src/message_buffer/maintenance.rs`
  - `interchain-indexer-logic/src/stats/projection.rs`

## If You Need to Understand Common Indexer Architecture

- `interchain-indexer-logic/src/indexer/crosschain_indexer.rs`
  - shared indexer trait, lifecycle, state model, and status contract
- `interchain-indexer-server/src/indexers.rs`
  - server-side mapping from bridge config to concrete indexer instances
- `interchain-indexer-logic/src/message_buffer/mod.rs`
  - shared buffering boundary used by indexers to hand off partially assembled state
- `interchain-indexer-logic/src/message_buffer/types.rs`
  - `Consolidate` and `ConsolidatedMessage` contracts that define how protocol-specific state becomes canonical storage input
- `interchain-indexer-logic/src/message_buffer/maintenance.rs`
  - shared maintenance flow that offloads pending state, flushes finalized entries, and advances checkpoints
- `interchain-indexer-logic/src/log_stream.rs`
  - reusable catchup/real-time log streaming primitive that indexers can build on

## If You Need to Understand Stopping, Starting Or Wiping A Bridge

- `.memory-bank/adr/024-bridge-indexer-lifecycle.md`
  - the decisions; operation is in `runbooks/bridge-lifecycle.md`
- `interchain-indexer-logic/src/indexer/lifecycle.rs`
  - `InstanceLifecycle`: graceful and forced stop, drain, end of an instance
- `interchain-indexer-server/src/supervisor/mod.rs` (`slot.rs`,
  `instance_db.rs`)
  - `BridgeSupervisor`, bridge states and locks, per-instance pool, the fence,
    shutdown (`run_shutdown`)
- `interchain-indexer-server/src/services/admin/lifecycle.rs` and `wipe.rs`
  - Stop and Start; the wipe challenge and job
- `interchain-indexer-logic/src/write_api.rs`
  - `BRIDGE_DELETE_SET`, `BRIDGE_KEEP_SET`, `delete_bridge_rows`
- `interchain-indexer-logic/src/log_stream.rs`,
  `interchain-indexer-logic/src/indexer/range_driver.rs`
  - how the stop token ends the streams and the run loop

## If You Need to Understand Indexing Concurrency, Throughput Or Why One Chain Is Slow

- `.memory-bank/research/indexing-concurrency-model.md`
  - start here: how concurrent the pipeline is at every level, the invariants
    that constrain any change, measured throughput, and how to reproduce the
    measurements
- `.memory-bank/adr/008-per-chain-concurrency-within-a-bridge.md`
  - why it is cooperative and single-task, and why per-chain drivers and
    `tokio::spawn` were both rejected
- `interchain-indexer-logic/src/indexer/range_driver.rs`
  - `RangeDriver::run`: one sequential handler future per chain joined with
    `try_join_all`, raced against the retry future
- `interchain-indexer-logic/src/provider_layers.rs`
  - per-node `max_rps` limiter (`until_ready()` is the yield point a throttled
    chain parks on), `RPC_HTTP_TIMEOUT`, `mark_error` cooldown
- `scripts/indexing_throughput.py`, `scripts/indexing_coupling.py`
  - the log analysers; the coupling one is the decisive check for "is a slow
    chain dragging its siblings down"

## If You Need to Understand Avalanche Indexing

- `interchain-indexer-logic/src/indexer/avalanche/mod.rs`
  - main indexer implementation, stream orchestration, event handlers
- `interchain-indexer-logic/src/indexer/avalanche/consolidation.rs`
  - finality and message assembly rules
- `interchain-indexer-logic/src/indexer/avalanche/types.rs`
  - message/event domain types
- `interchain-indexer-server/src/indexers.rs`
  - how Avalanche indexers are instantiated per bridge
- then continue to:
  - `interchain-indexer-logic/src/indexer/avalanche/blockchain_id_resolver.rs`
  - `interchain-indexer-logic/src/message_buffer/maintenance.rs`

## If You Need to Understand xDai Indexing

- `interchain-indexer-logic/src/indexer/xdai/indexer.rs`
  - stream orchestration per chain, counterpart resolution, failure ledger
- `interchain-indexer-logic/src/indexer/xdai/events.rs`
  - event handlers, source-receipt reconstruction (`decode_source_evidence`),
    canonical-vs-observed identity selection for hash-keyed completions
- `interchain-indexer-logic/src/indexer/xdai/version.rs`
  - deployment constants, grammar windows, epoch floors (ADR-013)
- `interchain-indexer-logic/src/indexer/xdai/consolidation.rs`
  - message assembly, finality, transfer building
- then continue to:
  - `interchain-indexer-logic/src/indexer/xdai/abi.rs`
    (registry, startup floor checks, window resolution by block)
  - `interchain-indexer-logic/src/message_buffer/persistence.rs`
    (`reconcile_destination_executions` — multiple-execution handling, ADR-014;
    `attach_detached_evidence` — late confirmations and metadata patches of stored messages,
    ADR-015)
  - `interchain-indexer-logic/src/indexer/xdai/events.rs`
    (`pair_colocated_hash_signatures` — a hash-keyed signature sharing its
    transaction with a hash-keyed completion follows the completion's canonical
    key, ADR-015)

## If You Need to Understand OP Interop Indexing

- `interchain-indexer-logic/src/indexer/op_interop/indexer.rs`
  - stream construction per chain with the confirmation tag, log validation,
    per-transaction grouping and sorting, plan → write ledger rows (legs and
    executions) → apply, failed-block attribution
- `interchain-indexer-logic/src/indexer/op_interop/events.rs`
  - `plan_transaction` (executions, relay windows, skip rules),
    `plan_and_report` and `apply_actions` (buffer mutation, metrics)
- `interchain-indexer-logic/src/indexer/op_interop/version.rs`
  - pinned `topic0` literals, contract kinds, grammar table
- `interchain-indexer-logic/src/indexer/op_interop/consolidation.rs`
  - infallible assembly, status, `op_interop_events` rows, `extra` metadata,
    the ETH transfer row and the `RelayETH` check; `delivering_execution`
    and `execution_row`
- `interchain-indexer-logic/src/indexer/op_interop/lifecycle.rs`
  - the status fold over leg candidates (`status`, `active`, `shown`)
- `interchain-indexer-logic/src/indexer/op_interop/sweep.rs`
  - the confirmation sweep: select provisional rows, retract in the buffer
    (durably), then in the ledger; `retract` is shared with the overlay
- `interchain-indexer-logic/src/indexer/op_interop/overlay.rs`
  - the per-chain overlay loop and its tick: sweep, resolve the `latest`
    header (number and time), read above the reach, process in overlay mode
    under the reach lock; `OverlayRun`, `after_tick` and `coverage_clock`
    publish the contiguous coverage run that is the provisional expiry
    clock (ADR-022, ADR-023)
  - it compares the block hashes of the heads it has seen, reads replaced
    heights again and retracts the rows of replaced blocks (ADR-026)
- `interchain-indexer-logic/src/indexer/op_interop/finality.rs`
  - the finality reader: one loop per chain, seeded from `finality_cursor`;
    reads a range at `finalized`, compares it with the confirmed ledger rows,
    applies every log, settles and persists the legs, flushes, retracts
    orphans, moves the cursor; `check_on_final_chain` guards late confirmed
    writes (ADR-025)
- `interchain-indexer-logic/src/indexer/op_interop/expiry.rs`
  - the clock expiry job: `load` (the queue, once at start), the two clocks
    (`F'` and the coverage clock `U`), the gate on the destination catch-up,
    the due table (`decide_due`, `check_due`), the held table (`check_held`),
    the per-key retry and backoff, and the missing-entry fallback
    (`missing_entry_decision`); puts a clock fact into entries and flushes
    (ADR-023)
- `interchain-indexer-logic/src/indexer/op_interop/expiry_queue.rs`
  - the in-memory expiry queue (`ExpiryQueue`: due and held items per
    destination), `sync`, and the three wrappers `alter`, `alter_unrecorded`
    and `alter_existing_durably` through which every OP buffer mutation goes
- `interchain-indexer-logic/src/indexer/op_interop/eth_transfer.rs`
  - `classify` (the single payload decoder), the transfer model,
    `check_relay_eth`
- `interchain-indexer-logic/src/log_stream.rs`
  - `HeadBlockTag` and `resolve_head_block`: the confirmed head
- `interchain-indexer-logic/src/message_buffer/persistence.rs`
  - the ledger write (`upsert_op_interop_events`, used by both writers, and the
    link rule) and the one-level `op_interop` metadata merge
- `.memory-bank/adr/018-op-interop-confirmed-reading-and-leg-ledger.md`
- `.memory-bank/adr/019-op-interop-eth-transfer-from-message-payload.md`
- `.memory-bank/adr/020-op-interop-ledger-records-every-inbox-execution.md`
- `.memory-bank/adr/021-message-status-base-set-with-non-terminal-extensions.md`
- `.memory-bank/adr/022-op-interop-optimistic-overlay-and-retraction.md`
- `.memory-bank/adr/023-op-interop-expiry-is-a-terminal-status.md`
- `.memory-bank/adr/025-op-interop-settles-at-finalized.md` — also for "why is
  a `completed` message not counted yet?"
- `.memory-bank/adr/026-op-interop-overlay-follows-block-hashes.md`

## If You Need to Understand Incoming ICTT Reconstruction / ICM Payload Decoding

- `interchain-indexer-logic/src/indexer/avalanche/ictt_payload.rs`
  - decodes `TeleporterMessage.message` into a `TransferrerMessage`,
    classifies the hop (`REGISTER_REMOTE` / `SINGLE_HOP_SEND` /
    `SINGLE_HOP_CALL` / `MULTI_HOP_SEND` / `MULTI_HOP_CALL`), enforces the
    canonicity round-trip that rejects trailing bytes
- `interchain-indexer-logic/src/indexer/avalanche/consolidation.rs`
  - `classify_payload` / `ictt_completeness` (finality classification),
    `try_reconstruct_transfer` / `build_reconstructed_transfer` (the
    reconstruction builder), `build_transfer` (the ordinary `send`-driven
    builder)
- `interchain-indexer-logic/src/indexer/avalanche/metrics.rs`
  - per-outcome reconstruction metric
- `interchain-indexer-logic/src/indexer/avalanche/abi.rs`
  - `TransferrerMessage` and per-hop-type ABI structs
- `interchain-indexer-server/src/config.rs`
  - `reconstruct_incoming_ictt_transfers` per-bridge kill switch (default `true`)
- then continue to:
  - `.memory-bank/gotchas.md` — "Message Finality is Complex"
  - `.memory-bank/research/message-lifecycle.md` — Layer 2 §8
  - `.memory-bank/research/avalanche-bridge-filtering.md` — point 2 in "Post-filter"

## If You Need to Understand Bridge Filtering

- `interchain-indexer-server/src/config.rs`
  - `BridgeConfig`, `process_unknown_chains`, `home_chain_id`
- `interchain-indexer-logic/src/indexer/avalanche/mod.rs`
  - chain filtering logic inside event handling
- `.memory-bank/gotchas.md`
  - existing summary of configured/unknown chain behavior
- then continue to:
  - `config/avalanche/bridges.json`

## If You Need to Understand Avalanche Blockchain ID Resolution

- `interchain-indexer-logic/src/indexer/avalanche/blockchain_id_resolver.rs`
  - native Avalanche blockchain ID to EVM chain ID resolution
- `interchain-indexer-logic/src/avalanche_data_api.rs`
  - external API client
- `interchain-indexer-logic/src/database.rs`
  - persistence APIs for `avalanche_icm_blockchain_ids`
- then continue to:
  - `.memory-bank/gotchas.md`

## If You Need to Understand Message Lifecycle

- `.memory-bank/research/message-lifecycle.md`
  - **start here** — end-to-end lifecycle research covering the generic
    pipeline (LogStream, buffer, maintenance, checkpoints, persistence) and
    Avalanche as the reference realization. Two-layer structure: Layer 1 is
    reusable for any future indexer; Layer 2 is Avalanche-specific. Future
    indexers get separate research notes referencing the generic layer.
- `interchain-indexer-logic/src/indexer/avalanche/mod.rs`
  - raw logs to typed event handling and buffer mutation
- `interchain-indexer-logic/src/indexer/avalanche/consolidation.rs`
  - partial message to finalized message logic
- `interchain-indexer-logic/src/message_buffer/maintenance.rs`
  - periodic consolidation / offload / flush cycle
- `interchain-indexer-logic/src/message_buffer/persistence.rs`
  - writes into final and pending tables
- then continue to:
  - `.memory-bank/research/stats-projection.md`

## If You Need to Understand Buffer Persistence

- `interchain-indexer-logic/src/message_buffer/buffer.rs`
  - buffer structure and maintenance loop startup
- `interchain-indexer-logic/src/message_buffer/maintenance.rs`
  - maintenance planning and commit behavior
- `interchain-indexer-logic/src/message_buffer/persistence.rs`
  - DB persistence for pending and finalized items
- `interchain-indexer-logic/src/message_buffer/cursor.rs`
  - cursor merging and checkpoint inputs
- then continue to:
  - `interchain-indexer-logic/src/database.rs`

## If You Need to Understand Stats

- `interchain-indexer-logic/src/stats/indexed_chains.rs`
  - **start here for eligibility** — `IndexedChains`, `may_observe`, and the
    shared SQL condition builders (`message_countable_condition`,
    `transfer_identity_ready_condition`, `chain_unindexed_condition`) used by
    both live projection and backfill
- `interchain-indexer-logic/src/stats/projection.rs`
  - projection of canonical rows into stats tables; asset union-find merge
    (`merge_assets`, `ensure_asset_for_transfer`); decimals-conflict handling
- `interchain-indexer-logic/src/stats/metrics.rs`
  - eligibility, merge, and decimals-conflict metrics
- `interchain-indexer-logic/src/stats/service.rs`
  - backfill and recomputation orchestration; `apply_stats_for_flushed_batch`
    (the live projection hook, runs for every flushed entry, not only final)
- `interchain-indexer-logic/src/filters.rs`
  - `ChainBridgeFilter` — read-side SeaORM condition builder consuming
    `IndexedChains` for the unindexed-chain opt-in filter
- `interchain-indexer-server/src/services/bridge_proto.rs`
  - builds the `Bridge` proto message, including `indexed_chain_ids`
- `interchain-indexer-server/src/server.rs`
  - startup backfill, `IndexedChains::from_bridges` construction, and
    periodic stats chains worker
- `.memory-bank/adr/004-stats-observability-horizon-and-asset-union-find.md`
  - design rationale for the eligibility rule and asset merge
- `.memory-bank/research/stats-projection.md`
  - durable walkthrough for stats projection semantics
- `.memory-bank/research/stats-subsystem.md`
  - full stats API surface, eligibility rule, asset merge, and read-filter
    surface

## If You Need to Verify a Running Service / Diagnose Stats at Runtime

- `.memory-bank/runbooks/runtime-verification.md`
  - **start here** — copy-paste-runnable, read-only SQL checklist for
    confirming stats-projection and observability-horizon behavior against a
    live database: canaries to run routinely, diagnostics to reach for once
    a canary fires, and how to read `src_stats_asset_id` / `dst_stats_asset_id`
    / `asset_linkage` / `bridge_contracts` / the merge metrics
- `.memory-bank/adr/004-stats-observability-horizon-and-asset-union-find.md`
  - the design the runbook's queries verify
- `.memory-bank/adr/011-cross-asset-edges-and-per-transfer-linkage.md`
  - the binary-edge / per-transfer-linkage model layered on top of ADR-004
- then continue to:
  - `.memory-bank/gotchas.md` — "`bridge_contracts` Is Only A Diagnostic
    Proxy For Runtime Membership", "Stats Asset Mapping Conflicts Merge; Only
    Same-Chain Collisions Skip", "A `conversion` Transfer's Two Endpoints Are
    Never Merged, Even When They Look Mergeable", "Stats Eligibility Is About
    Observability, Not Protocol Terminality", "`pending_messages` Retention
    for Unconfigured Counterparts Is Load-Bearing, Not a Leak"

## If You Need to Understand Service-Wide Metadata Services

- `interchain-indexer-logic/src/chain_info/service.rs`
  - `ChainInfoService` resolves and caches chain metadata used across API and stats flows
- `interchain-indexer-logic/src/chain_info/settings.rs`
  - configuration for chain-info cooldown and lookup behavior
- `interchain-indexer-logic/src/token_info/service.rs`
  - `TokenInfoService` resolves, caches, and asynchronously enriches token metadata across ingestion and stats flows
- `interchain-indexer-logic/src/token_info/settings.rs`
  - configuration for retry intervals and external token info sources
- `interchain-indexer-logic/src/token_info/blockscout_tokeninfo.rs`
  - Blockscout token info client used as one metadata source

## If You Need to Understand API Serving

- `interchain-indexer-server/src/server.rs`
  - HTTP/gRPC router registration
- `interchain-indexer-server/src/services/interchain_service.rs`
  - interchain message/transfer queries
- `interchain-indexer-server/src/services/stats.rs`
  - statistics endpoints
- `interchain-indexer-server/src/services/admin/`, `interchain-indexer-server/src/auth.rs`
  and `interchain-indexer-logic/src/write_api.rs`
  - Write API (admin service): key authentication (`WriteApiAuth` → `Actor`),
    validation, the audited transaction (`AuditedTx`) and the database
    operations behind each method; decisions in ADR-016, operation in
    `runbooks/write-api.md`
- `interchain-indexer-server/src/services/status.rs`
  - indexer status reporting, and historical catch-up progress per
    `(bridge, chain)` (`GET /api/v1/status/indexing`)
- `interchain-indexer-logic/src/indexer/progress.rs`
  - the pure cursor arithmetic behind that endpoint — scanned share, blocks
    remaining, completion. Start here rather than in the service: every clamp
    has a reason, and the guard `lo = max(catchup_min_cursor, start_block)` is
    load-bearing. `catchup_complete` lives here too, as the one predicate that
    also takes the failure ledger's `failed_blocks` (passed in, so the module
    stays DB-free)
- `interchain-indexer-server/src/indexers.rs`
  - config-driven `(bridge, chain)` enumeration for that endpoint, and the
    startup reconciliation of a lowered `started_at_block`
- `interchain-indexer-proto/proto/v1/interchain_indexer.proto`
  - core API contract definitions
- `interchain-indexer-proto/proto/v1/stats.proto`
  - stats API contract definitions
- `interchain-indexer-proto/proto/v1/status.proto`
  - status and indexing-progress API contract definitions
- `interchain-indexer-server/src/services/scope.rs`
  - `ReadScope`, `ChainStatsScope`, `ClusterRegistry` and the universe
    derivations (`select_rows`, `chain_stats_scope`, and `narrow_bridges` for
    a client `bridge_ids` selection inside a cluster)
- `interchain-indexer-server/src/services/interchain_service/cluster.rs` and
  `interchain-indexer-server/src/services/stats/cluster.rs`
  - cluster entry points; each resolves the cluster first, then calls the same
    core as the legacy entry point
- `interchain-indexer-proto/proto/v1/cluster.proto`
  - cluster API contract definitions (`InterchainClusterService`,
    `InterchainClusterStatisticsService`)
- `ClusterConfig` / `load_clusters_from_file` / `validate_clusters` in
  `interchain-indexer-server/src/config.rs`
  - cluster preset loading and startup validation
- then continue to:
  - `interchain-indexer-logic/src/database.rs`

## If You Need to Understand Config Loading

- `interchain-indexer-server/src/settings.rs`
  - env-driven settings
- `interchain-indexer-server/src/config.rs`
  - JSON config models and loaders
- `interchain-indexer-server/config/example.toml`
  - example config shape
- `justfile`
  - local run defaults and operational commands
- then continue to:
  - `config/avalanche/chains.json`
  - `config/avalanche/bridges.json`

## If You Need to Understand Database Schema and Migrations

- `interchain-indexer-migration/src/m20251030_000001_initial.rs`
  - initial migration entry
- `interchain-indexer-migration/src/migrations_up/m20251030_000001_initial_up.sql`
  - base schema SQL
- `interchain-indexer-migration/src/m20260312_175120_add_stats_tables.rs`
  - stats migration entry
- `interchain-indexer-entity/src/codegen/`
  - generated entity view of the current schema
- `interchain-indexer-entity/src/manual/mod.rs`
  - place for manual entity customizations that survive regeneration;
    `MessageStatus::is_terminal`, the only definition of terminality
    (ADR-021)
