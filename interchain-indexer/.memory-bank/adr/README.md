# Architectural Decision Records

This directory contains Architectural Decision Records (ADRs) documenting significant technical decisions made in this project.

## What is an ADR?

An ADR captures the context, decision, and consequences of an architectural choice. They help:

- Understand why things are the way they are
- Onboard new team members
- Learn from past choices

## Index

| ADR | Title | Status | Date |
|-----|-------|--------|------|
| [001](./001-message-buffer-tiered-storage.md) | Message Buffer Tiered Storage | Accepted | 2026-01 |
| [002](./002-primary-chain-filtering.md) | Primary Chain Filtering for Unknown Chains | Proposed | 2026-02 |
| [003](./003-amb-event-based-transfers.md) | AMB Transfers Reconstructed From Events; Nullable Transfer Sides | Accepted | 2026-06 |
| [004](./004-stats-observability-horizon-and-asset-union-find.md) | Stats Eligibility From An Observability Horizon; Asset Identity As Union-Find | Accepted | 2026-07 |
| [005](./005-failed-range-ledger-and-checkpoint-independence.md) | Failed-Range Ledger, Independent of Checkpoints | Accepted | 2026-08 |
| [006](./006-contract-versioning-by-block.md) | Contract Versioning Resolved By Block, At Decode Time | Accepted | 2026-08 |
| [007](./007-scan-floor-reconciled-against-the-checkpoint.md) | The Scan Floor Is Reconciled Against The Checkpoint, Not `bridge_contracts` | Accepted (expires with bidirectional catch-up) | 2026-08 |
| [008](./008-per-chain-concurrency-within-a-bridge.md) | Per-Chain Concurrency Within A Bridge, Cooperative And Single-Task | Accepted | 2026-08 |
| [009](./009-stats-chains-global-and-per-bridge-snapshots.md) | Stats Chains Global-Plus-Per-Bridge Snapshots | Accepted | 2026-08 |
| [010](./010-unresolved-avalanche-destinations-and-protocol-metadata.md) | Unresolved Avalanche Destinations And Reusable Protocol Metadata | Accepted (implementation pending) | 2026-09-10 |
| [011](./011-cross-asset-edges-and-per-transfer-linkage.md) | Cross-Asset Stats Edges And Per-Transfer Asset Linkage | Accepted | 2026-09-15 |
| [012](./012-chain-local-token-types.md) | Token Type Belongs To The Chain-Local Token | Accepted | 2026-09-16 |
| [013](./013-xdai-multi-deployment-grammar.md) | xDai Deployment Constants Stay In Code, Keyed By Chain Id | Accepted | 2026-09-18 |
| [014](./014-first-seen-destination-execution-wins.md) | The First-Seen Destination Execution Is Canonical; Later Ones Are Recorded, Not Merged | Accepted | 2026-09-22 |
| [015](./015-message-level-confirmations-attach-to-stored-row.md) | Validator Confirmations Are Message-Level; Late Ones Attach To The Stored Row | Accepted | 2026-09-29 |
| [016](./016-operator-write-api-v1.md) | Operator Write API v1 | Accepted | 2026-10-02 |
| [017](./017-cluster-scoped-read-api.md) | Cluster-Scoped Read API | Accepted | 2026-11-03 |
| [018](./018-op-interop-confirmed-reading-and-leg-ledger.md) | OP Interop Indexer Reads Confirmed Blocks Only And Keeps A Leg Ledger | Accepted | 2026-11-14 |
| [019](./019-op-interop-eth-transfer-from-message-payload.md) | OP Interop ETH Transfers Are Derived From The Message Payload | Accepted | 2026-11-16 |
| [020](./020-op-interop-ledger-records-every-inbox-execution.md) | OP Interop Ledger Records Every CrossL2Inbox Execution And Is The Message Journal | Accepted | 2026-11-24 |
| [021](./021-message-status-base-set-with-non-terminal-extensions.md) | Message Status Is A Shared Base Set With Non-Terminal Extensions | Accepted | 2026-11-25 |
| [022](./022-op-interop-optimistic-overlay-and-retraction.md) | OP Interop Optimistic Overlay: Provisional Legs, Confirmation By Ledger Key, Retraction By Sweep | Accepted | 2026-11-26 |
| [023](./023-op-interop-expiry-is-a-terminal-status.md) | OP Interop Expiry Is A Terminal Status, Proven By The Destination Frontier | Accepted | 2026-12-02 |
| [024](./024-bridge-indexer-lifecycle.md) | Bridge Indexer Lifecycle: Supervisor, Fence, Stop, Start And Wipe | Accepted | 2026-12-23 |
| [025](./025-op-interop-settles-at-finalized.md) | OP Interop Settles At `finalized`: Status At `safe`, A Final Re-Read, And Retraction Of Confirmed Legs | Accepted | 2026-12-29 |
| [026](./026-op-interop-overlay-follows-block-hashes.md) | OP Interop Overlay Follows Block Hashes | Accepted | 2026-12-30 |

## Creating a New ADR

1. Copy `template.md` to `NNN-title.md` (next sequential number)
2. Fill in **relevant** sections, remove unnecessary ones
3. Update this index
4. Submit for review
