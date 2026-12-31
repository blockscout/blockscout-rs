# OP Stack Interop (Lagoon): Protocol Model, Deployment Status, and Indexing Fit

## Scope

OP Stack native interoperability ("Superchain interop"), shipped by the
**Lagoon** L2 hardfork, as an *indexing target*: what is deployed and when, the
contract and event surface, how a message is identified end to end, what a
transfer can and cannot carry, the safety/finality model, and which parts of the
existing interchain-indexer architecture it fits.

In scope (primary target):

- `L2ToL2CrossDomainMessenger` messages (`SentMessage` → `RelayedMessage`)
- native ETH transfers via `SuperchainETHBridge` / `ETHLiquidity`
- message expiry and ETH refunds (`UndeliveredMessageExported`,
  `MessageExpired`, `RefundETH`)
- `CrossL2Inbox.ExecutingMessage` as an attribute of a messenger relay

Reference only, deferred to a second phase: the **pull model** (contracts
reading arbitrary logs through `CrossL2Inbox.validateMessage` without the
messenger).

Reference only, not a target: **ERC-7802** token events (see *ERC-7802 Is Not
Part of the Protocol*).

Out of scope: an implementation plan, concrete schema changes, the Super Fault
Dispute Game / super-root proofs, L1 contract upgrades (ETHLockbox, OPCM
`migrate`) beyond what an indexer observes on L2, and node-operator topology
beyond what constrains RPC choice.

Status: **an indexer now exists for messenger messages, confirmed blocks only
(`interchain-indexer-logic/src/indexer/op_interop/`, ADR-018); ETH transfers
are built too, derived from the message payload (`eth_transfer.rs`,
`consolidation.rs`, ADR-019); expiry/refund events and pull reads are not
built.**
Interop is **not live on any public network** as of the snapshot date; since
2026-11-13 it is active on two OP Labs staging devnets (see *Chains, devnets,
and Base*). Every other status fact below is a snapshot taken **2026-11-11**; protocol facts were read at
optimism `develop` `09c4bf5a3a` (2026-11-11) and specs `main` `1849ed23c2`
(2026-11-10). Evidence tags: **[V]** verified against source code, a primary
document, or on-chain state; **[R]** reported by a secondary source; **[I]**
inferred.

## Short Answer

Lagoon is not live on any public network (two staging devnets activated it on
2026-11-13). The first public activation is a *target*, not a scheduled
timestamp: OP Sepolia + Unichain Sepolia around 2026-12-03, then OP
Mainnet + Unichain around 2026-12-15 or 2027-01-11 (the operator notice gives
both), subject to a governance vote that has not been posted. Each pair forms a
two-chain dependency set; launch scope is **native ETH transfers only**. Base
left the OP Stack and is not part of interop.

The protocol has two layers. `CrossL2Inbox` (`0x4200…0022`) lets any
transaction "execute" any log from any dependency-set chain and emits
`ExecutingMessage(msgHash, Identifier)`. `L2ToL2CrossDomainMessenger`
(`0x4200…0023`) builds addressed, replay-protected messages on top of it:
`SentMessage` on the source, `relayMessage` by anyone on the destination, which
emits `ExecutingMessage` + target logs + `RelayedMessage` in one transaction.

A messenger message is identified by `(source_chain_id, nonce)`, equivalently
by the messenger `messageHash`, which `RelayedMessage`, `MessageExpired` and
`RefundETH` carry. Shape-wise it is a Teleporter-like two-sided message with
plain EVM chain IDs, so the existing buffer/consolidation pipeline fits. The new
parts are a status model with **no failure event** (a failed relay reverts and
leaves nothing), **late terminal events** (expiry/refund arrive on the source
chain 8+ days later, keyed only by `messageHash`), and **unsafe-block
replacement** when an executing message is invalid. `LogStream` currently reads
to `latest` with no reorg handling.

There is no canonical ERC-20 bridge at launch: `SuperchainTokenBridge` and
`SuperchainERC20` were deleted from the code, although the spec and parts of the
docs still describe them.

## Why This Matters

1. **The spec and docs lag the code.** The spec still defines
   `SuperchainTokenBridge` (`0x…28`), `OptimismSuperchainERC20Factory`/`Beacon`
   (`0x…26`/`0x…27`) and their events. None of them ships in Lagoon. The docs
   claim `CrossL2Inbox` checks that the source log exists. It does not; validity
   is enforced out of protocol. Design from the contracts, not the prose.
2. **Failure is invisible in logs.** A relay whose target reverts reverts as a
   whole, including `ExecutingMessage`. "Not relayed yet", "relay attempted and
   failed" and "will never be relayed" look identical until expiry.
3. **Two different hashes.** `ExecutingMessage.msgHash` is the hash of the
   source *log*. The messenger `messageHash` is the hash of the *message
   fields*. Mixing them breaks every join.
4. **Unsafe data can disappear.** A block with an invalid executing message is
   replaced by a deposits-only block at the same height. `latest` is not final,
   and `safe` is cross-chain-checked only on supernode-wired nodes.
5. **The ABI is still moving.** `RelayedMessage` changed `topic0` in 2025;
   `resendMessage` was removed and expiry/refund added in October–November 2026;
   `ETHLiquidity` renames are announced in code comments. Blockscout's existing
   indexer already filters on a stale `topic0` (see *Prior Art*).
6. **The same addresses mean different things on non-members.** On Base,
   `0x4200…0030` is `BaseTime`, not `UndeliveredMessageExporter`.

## Deployment Status (snapshot 2026-11-11)

### Lagoon

- **[V]** Lagoon is the L2 hardfork that activates interop. It was named
  "Interop" until optimism PR #21105 (merged 2026-06-03); the registry field
  `interop_time` became `lagoon_time` in superchain-registry PR #1255
  (2026-06-11).
- **[V]** The spec says Lagoon "is not finalized and should be considered
  experimental" (https://specs.optimism.io/protocol/lagoon/overview.html). The
  docs hardfork registry marks it "In development"
  (https://docs.optimism.io/op-stack/protocol/hardforks/lagoon.md).
- **[V]** Lagoon also carries non-interop changes that appear in the same
  blocks: post-exec transactions (tx type `0x7D`, last in a block, no logs), a
  receipt field `opGasRefund` from sequencer-defined metering, smaller BLS12-381
  precompile inputs, and an interop transaction pool. The Super Fault Dispute
  Game is explicitly not part of it.
- **[V]** The L2 upgrade bundle `op-core/nuts/bundles/lagoon_nut_bundle.json`
  deploys five interop predeploys only: `CrossL2Inbox` (1.1.0),
  `L2ToL2CrossDomainMessenger` (2.1.0), `SuperchainETHBridge` (2.0.0),
  `ETHLiquidity` (2.0.0), `UndeliveredMessageExporter` (1.0.0).
- **[V]** The contracts release is `op-contracts/v10.0.0-rc.1` (2026-11-05),
  described as "op-contracts for Upgrade 22 … the contracts for Lagoon interop".
- **[V]** No chain in superchain-registry `main` (2026-11-10) has `lagoon_time`.
  op-supernode v1.1.1 release notes (2026-11-05): "Lagoon not scheduled on any
  registry chain".

### Targets and governance

| Network | Chains | Target | Source |
|---|---|---|---|
| Testnet | OP Sepolia (11155420) + Unichain Sepolia (1301) | 2026-12-03 | interop-prep notice |
| Mainnet | OP Mainnet (10) + Unichain (130) | 2026-12-15 *or* 2027-01-11 | interop-prep notice (contradicts itself) |

- **[V] Update 2026-12-03** (interop-prep notice, read 2026-12-03): OP Sepolia
  and Unichain Sepolia activate on 2026-12-10 16:00:01 UTC (`1796918401`), OP
  Mainnet and Unichain on 2027-01-11 16:00:01 UTC (`1799683201`), the latter
  subject to governance approval. Required releases: op-supernode v1.2.0,
  op-node v1.21.0, op-reth v2.10.0 or later.
- **[V]** https://docs.optimism.io/notices/interop-prep.md: "the exact
  timestamps are not yet set"; mainnet is "pending governance approval". Its
  first sentence says January 11, 2027 (changed by optimism PR #23721,
  2026-10-27); its title and note still say December 15, 2026. The target moved
  repeatedly before: "July 2026" (May 2026), then late July, then
  December (2026-10-23).
- **[V]** Forum post "Towards Mainnet Interop", 2026-10-22
  (https://gov.optimism.io/t/towards-mainnet-interop-introducing-the-inaugural-unichain-and-op-mainnet-set/10919):
  the first release focuses on "native ETH transfers between Unichain and OP
  Mainnet". It explicitly excludes "generalized ERC20 transfer support for every
  existing token" and interoperability with every OP Stack chain. Other chains
  "join through later proposals". A separate activation proposal is still to
  come.
- **[V]** Prerequisites: Upgrade 20 (super-root dispute games) executed on OP
  Mainnet 2026-09-24. Upgrade 21 "Interop readiness" (ETHLockbox for every
  chain, OPCM `migrate()`) executed on Sepolia 2026-11-09, mainnet targeted
  2026-11-16. U21 "does not activate interop"
  (https://docs.optimism.io/notices/upgrade-21.md).

### On-chain verification

- **[V]** Proxies exist at `0x4200…0022`–`0x…0030` on OP Mainnet, Unichain,
  Base, Ink, Soneium, their testnets, and OP Labs staging devnets
  `sepolia-devnet-2..6`. Their EIP-1967 implementation slot is zero on all of
  them. The control `0x4200…0007` (L2CrossDomainMessenger) has an
  implementation.
- **[V]** Zero logs at `0x…22/23/24/25/28/30` in the last 10,000 blocks of each
  network listed above.
- **[V]** The L1 `SystemConfig` feature flag `INTEROP` is `false` for OP
  Mainnet, Unichain, OP Sepolia and Unichain Sepolia.

### Chains, devnets, and Base

- **[V]** All public interop devnets are offline: interop-alpha (420120000/1),
  rc-alpha, rc-betanet, interop-flash, rehearsals, interop-jnt-v0..v3,
  dev-preview, dev-preview-v2 (https://devnets.optimism.io/). The docs
  get-started page still points to interop-alpha, which returns 404. The only
  usable environment before testnet activation is local Supersim (chains
  901/902).
- **[V] Update 2026-11-14:** Lagoon is active on two OP Labs staging devnets,
  `sepolia-devnet-4` (chain 420130019, 2 s blocks,
  `https://sepolia-devnet-4.optimism.io/rpc`) and `sepolia-devnet-5`
  (420130020, 1 s blocks, `https://sepolia-devnet-5.optimism.io/rpc`), both
  op-reth. superchain-registry PR #1409 set `lagoon_time = 1794603601`
  (2026-11-13 21:00:01 UTC) and PR #1411 joined them into one dependency set
  hours before activation. Activation blocks: 465679 and 829213. Checked
  2026-11-14 15:20 UTC:
  - The five predeploys have implementations (same addresses on both chains)
    at the versions listed under *Predeploys*; `expiryPeriod()` is 691200 s.
  - No interop message has been sent on either chain (`messageNonce()` is 0).
    The only logs at the predeploy addresses are in the activation block:
    `Upgraded(address)` on each proxy, `Initialized(uint64)` on the messenger,
    `LiquidityFunded(address,uint256)` on `ETHLiquidity`. A log filter must
    therefore list topics, not only addresses.
  - Simulating `sendETH`, `sendMessage`, `relayMessage`,
    `exportUndeliveredMessage`, `expireMessage` and `refundETH` against the
    deployed bytecode (`eth_simulateV1`) reproduced every `topic0` in the
    event table, the log orders under *Step-by-Step Flow*, and both hash
    derivations under *`Identifier` and the two hashes*.
  - `eth_getLogs` rows carry `blockHash`, `blockTimestamp` and `removed`.
  - RPC limits: `eth_getLogs` at most 1000 blocks and HTTP 429 above roughly
    three calls per second; `debug_*` and `optimism_*` not whitelisted;
    `eth_getBlockReceipts`, `eth_simulateV1` and the `safe` / `finalized` tags
    available. Observed lag: `safe` 3 to 6 minutes, `finalized` 21 to 30
    minutes.
- **[V] Update 2026-11-18:** a second OP Labs pair carries real traffic,
  `interop-demo-0` (chain 420120232, 2 s blocks,
  `https://interop-demo-0.optimism.io`) and `interop-demo-1` (420120233, 1 s
  blocks, `https://interop-demo-1.optimism.io`), both op-reth v2.9.0-rc.1,
  same genesis timestamp. Config set `config/op-interop/*-demo.json`, bridge
  `2005`. Checked 2026-11-18 against every log at `0x42…22`–`0x42…25` from
  activation to head (archive state and logs available):
  - Activation is one bundled upgrade at 2026-09-11 17:00:00 UTC, blocks
    32376 and 64752 (first block where the EIP-1967 implementation slot of
    each interop proxy is non-zero). Most `0x42…` predeploys are upgraded in
    the same block; `ETHLiquidity` emits `LiquidityFunded`; the messenger
    emits no `Initialized`.
  - Older predeploys than sepolia-devnet-4/5: `version()` is `CrossL2Inbox`
    1.0.2, `L2ToL2CrossDomainMessenger` 1.3.1, `SuperchainETHBridge` 1.0.1,
    `ETHLiquidity` 1.1.0, at the same implementation addresses on both
    chains. Their event `topic0`s are exactly grammar `version` 1, and
    `RelayedMessage` carries `returnDataHash`.
  - Traffic up to 2026-11-18: 3624 `SentMessage` (439 demo-0 → demo-1,
    3185 demo-1 → demo-0), 3318 relayed, 306 unrelayed; 2626 are
    `relayETH` (`0x4f0edcc9`) to `SuperchainETHBridge`. For all 3318 relayed
    messages the `message_hash` derivation equals the `RelayedMessage`
    `messageHash` (with matching source, destination and nonce) and the
    `SentMessage` payload hash equals an `ExecutingMessage` `msgHash`.
    `ExecutingMessage` origins name only the peer chain, so the dependency
    set is exactly this pair.
  - 8 `ExecutingMessage`s are pull reads (origin is not the messenger), so
    the messenger indexer ignores them by design (`foreign_origin`). Six of
    them (demo-0 2934707/2934755/2934771, demo-1 5869389/5869500/5869526) are
    an EOA calling `0x…22` `validateMessage` (`0xab4d6f75`) directly, each
    reading the first log (`logIndex` 0, `topic0` `0x538c7f96…`, 2 topics,
    10 data bytes) of a freshly deployed contract on the peer chain
    (demo-1 5869408/5869506/5869535, demo-0 2934692/2934748/2934761). All
    six share one `msgHash` (`0x8966c409…`), which confirms that a pull read
    can be keyed neither by `msgHash` nor by payload. The source logs are
    plain contract events, invisible to a source-side scan without the
    destination's `Identifier`.
  - RPC: `eth_getLogs` up to 100000 blocks; ~2.5 calls per second drew no
    HTTP 429 (no burst test). Lag at check time: `safe` ~250 blocks (~8 min)
    on demo-0, `finalized` ~790 blocks (~26 min).
- **[V] Update 2026-12-01:** OP Labs replaced `sepolia-devnet-4/5` (both
  RPCs refuse connections) with staging replicas `op-int-0` (chain 420130023,
  2 s blocks, `https://op-int-0.optimism.io/rpc`) and `uni-int-0` (420130024,
  1 s blocks, `https://uni-int-0.optimism.io/rpc`), both op-reth
  v2.11.0-rc.1. superchain-ops `sep/126` upgraded them to op-contracts v10
  (U22) and `sep/128` migrated them into one dependency set. The
  superchain-registry (`superchain/configs/sepolia-devnets/`) lists both chains
  as the dependencies of each. Config set `config/op-interop/*-staging.json`,
  bridge `2006`. Checked 2026-12-01 against every log at `0x42…22`–`0x42…25`
  from activation to head (~6 hours of chain time):
  - Lagoon activation (`lagoon_time` 1796054401, 2026-11-30 16:00:01 UTC) is
    one bundled upgrade: blocks 509695 and 1017085, 32 deposits, 22 proxies
    emit `Upgraded`, including all four interop proxies. Their
    implementations and `version()` (1.1.0 / 2.1.0 / 2.0.0, `ETHLiquidity`
    2.0.0) are the same on both chains, which is exactly grammar `version` 1.
  - Load-test traffic: ~25000 `SentMessage` per chain, all to the peer, but
    only ~36 `RelayedMessage` per chain (with matching `SendETH` /
    `RelayETH`). ~2200 `ExecutingMessage` per chain name the messenger as
    origin and the peer chain, but they come from EOAs calling
    `CrossL2Inbox.validateMessage` (`0xab4d6f75`) directly, with no relay in
    the transaction. `plan_transaction` keeps them in the relay window and
    drops them at the end of the transaction, so they create no message.
    One uni-int-0 `ExecutingMessage` has a non-messenger origin (a pull read).
  - RPC: `eth_getLogs` at most 1000 blocks, and the gateway also caps the
    response size (`-32020 backend response too large`, HTTP 400). Interop
    logs reach 144 per block; a 500-block window on op-int-0 hit the cap,
    while 250-block windows passed. HTTP 429 appeared at ~2.5 calls per
    second. Lag at check time: `safe` 200 to 600 blocks, `finalized` 600 to
    1600 blocks.
  - The cap is on response bytes, about 10 MiB (bisected 2026-12-01 on
    op-int-0, indexer filter `0x42…22`–`24`): blocks 517550–517799 (12500
    logs, 10367286 bytes) pass, 517542–517799 (12900 logs, ~10.7 MB) fail.
    One log is ~830 bytes, so a window holds at most ~12600 logs. The densest
    100-block window of the whole load test held 5025 logs (4.2 MB, blocks
    517700–517799; uni-int-0: 3516). `batch_size` 100 therefore has ~2.5x
    headroom over the observed traffic, but no guarantee: 100 blocks at the
    observed peak of 144 logs per block would be ~12 MB.
  - Manual relays work through the public staging RPCs (unlike devnet-4/5,
    whose proxyd had no interop validation backend), but only with the full
    `CrossL2Inbox` access-list encoding the tx filter parses
    (`op-core/interop/messages` `ParseAccess`): a lookup entry `0x01 ‖ 3 zero
    bytes ‖ chainId u64 ‖ blockNumber u64 ‖ timestamp u64 ‖ logIndex u32`
    (source chain and log), then the checksum from `calculateChecksum`
    (`0x03…`). A bare checksum is refused with `-32602 "failed to read data:
    expected lookup, got entry type 3"`, although the on-chain
    `validateMessage` only checks the checksum slot.
  - **Live overlay run (2026-12-01/02, `OPTIMISTIC_OVERLAY=true`,
    `finalized`):** two generic messages and two `sendETH`, one per direction,
    plus one unrelayed message. Each send appeared as `initiated` with
    `source.safety = provisional` 1 to 4 s after its receipt; each relay
    turned the message into `pending_finality` 1 to 5 s after its receipt.
    The message stayed `pending_finality` after its source leg confirmed and
    became `completed` only when the relay leg's block was finalized too,
    ~31 minutes after the send. Transfers and messages were projected into
    stats once, at completion; the unrelayed message stayed `initiated`
    with `source.safety = confirmed`. No leg was retracted.
- **[V] Update 2026-12-03, real block replacement on local Supersim:**
  supersim 0.1.0-alpha.56 (chains 901/902, anvil 1.7.1) ships
  `CrossL2Inbox` 1.0.2, `L2ToL2CrossDomainMessenger` 1.3.0 and
  `SuperchainETHBridge` 1.0.1, whose event topics match grammar `version 1`.
  Its anvil chains mine every ~2 s and answer `safe` = latest − 32;
  `anvil_reorg <depth> []` through the supersim L2 port replaces the last
  blocks with empty ones and drops their transactions for good. A
  `sendMessage` and a `sendETH`, both relayed while their source blocks were
  above `safe`, went `pending_finality`; after `anvil_reorg` removed the
  source blocks, each turned `invalidated` when 901's `safe` reached its source
  block (~57 s after the reorg, one confirmation delay): the `sent_message`
  row `retracted`, `source.safety = retracted` with the old block hash kept.
  The relay legs stayed canonical (supersim does not replace a destination
  block holding an invalid executing message), confirmed later, and the status
  stayed `invalidated`; nothing reached stats, and both entries stayed in
  `pending_messages` as ADR-022 expects. A control message on the same stand
  went `pending_finality` → `completed` in ~65 s.
  - Relay rollback: a relay dropped by `anvil_reorg` on the destination
    (source already confirmed) turned the message from `pending_finality`
    back to `initiated` when the destination's `safe` passed the block:
    relay and executing rows `retracted`, `dst_tx_hash` NULL, the retracted
    relay kept in `extra.op_interop.destination`. A second relay completed it,
    counted in stats once.
  - Re-inclusion: `anvil_reorg <depth> [[raw tx, offset]]` moved two sends 3
    blocks later (same tx and message hashes). Each message was `invalidated`
    for the 2 to 3 blocks between the sweep passing its old block and the
    confirmed stream reading the new one, then revived on the same row. The
    re-included rows have `confirmed_seen_at` NULL (confirmed when first
    seen). A relay made before the reorg still names the old log in its
    `Identifier`; that message completed without `executing_message` detail,
    with the `identifier_mismatch` warning and metric. On a real chain such a
    relay is invalid and its block is replaced, which is the relay-rollback
    case above.
  - Both legs in one run, as the protocol behaves: reorgs on both chains
    re-included one send 3 blocks later and dropped another, and dropped both
    relays; the moved message was relayed again against its new log. The
    moved message went `invalidated` for a few blocks, then `completed` on the
    new legs, its `executing_message` naming the new source block, without an
    identifier mismatch. The new relay's `ExecutingMessage` was linked to the
    message only once the re-included send was read. The dropped message
    ended `invalidated` with every leg `retracted`, `dst_tx_hash` NULL, and
    the retracted relay and its identifier still shown in `extra`. Supersim
    did not exercise an indexer restart between a reorg and the sweep; the
    op-supernode devnet (below) did.
  - **Status history is recoverable from the ledger, in observation time.**
    `op_interop_events` rows are never deleted, a row's state only moves
    `provisional → confirmed | retracted`, and each move has its own
    timestamp (`created_at`, `confirmed_seen_at`, `retracted_seen_at`).
    `lifecycle::status` is a pure fold over the `sent_message` /
    `relayed_message` states, so replaying it over those timestamps gives the
    sequence of statuses the indexer held. On the stand this reproduced all
    eight messages' live timelines (revival, relay rollback and re-relay
    included) within 1 to 3 s; the canonical row changes at the buffer flush,
    a little after the ledger write. Limits: a leg confirmed on its first
    read (catch-up, or any block the overlay did not see) has
    `confirmed_seen_at` NULL and no provisional phase; `confirmed_seen_at`
    and `retracted_seen_at` are detection times, a confirmation delay after
    the chain events, and the reorg moment itself is not stored; clock expiry
    writes no ledger row (only `expiry_deadline` is kept); `relayable` is
    never stored; a reindex rebuilds confirmed rows only; and a replay applies
    the current fold, not the rules that were in force at the time.
    *Update 2026-12-29:* the finality reader can also move a row
    `confirmed → retracted` and `retracted → confirmed` (ADR-025). Only the
    first retraction time is kept, so such a timeline can no longer be rebuilt
    in full.
    *Update 2026-12-30:* an overlay read can move `retracted → provisional`
    (ADR-026).
  - `anvil_reorg` mines its replacement blocks with a single timestamp, so a
    stand built on it cannot show an `init_timestamp` change.
  - Supersim has no op-node, batcher, derivation or supernode: its `safe` is
    a fixed offset and nothing replaces a block by itself. The supernode
    devnet below covers what it cannot.
- **[V] Update 2026-12-16, replacement and L1 reorg on op-supernode:** a
  local harness, not committed here, ran optimism `develop` `167f6701be`
  (2026-12-11).
  - **Setup.** The op-devstack preset `NewTwoL2SupernodeInterop`
    (`op-devstack/presets/twol2.go`), in process. Chains 901/902 with 2 s
    blocks and op-reth ELs; a geth L1 with 3 s blocks. Its predeploys are the
    testnet pair's Lagoon set (`CrossL2Inbox` 1.1.0, messenger 2.1.0,
    `SuperchainETHBridge` 2.0.0, grammar `version 1`). The interop filter is
    permissive, so an invalid executing message reaches a block and the
    supernode itself replaces it.
  - **Levers.** They follow optimism's acceptance tests
    (`op-acceptance-tests/tests/interop/reorgs/init_exec_msg_test.go`,
    `l2_reorgs_after_l1_reorg_test.go`):
    - interop pause;
    - batcher and sequencer stop;
    - rebuild an L2 from a height with chosen transactions;
    - hand-built L1 blocks and an L1 fork.
  - **Lag.** Out of the box `safe` trails `latest` by at most ~6 s. A local
    patch makes two values settable: the virtual op-nodes'
    `VerifierConfDepth` (D, in L1 blocks; op-node's `verifier.l1-confs`
    defaults to 0) and the L1 finality distance (F). Measured, in L2 blocks:
    - `latest − safe` ≈ 1.5·D + 1.6;
    - `latest − finalized` ≈ 1.5·max(F, D) + 1.6;
    - at D = 12, F = 20: 19.5 and 31.8.
  - **EL `safe` is cross-safe.** Interop was paused. Local-safe passed both
    legs by more than 10 blocks, while cross-safe, EL `safe` and EL
    `finalized` stayed at the pause point:
    - every 1 s sample had EL `safe` equal to the supernode's cross-safe, by
      number and by hash;
    - the message stayed `pending_finality`;
    - it turned `completed` 2.3 s after the resume.

    ADR-018 is built on this premise.
  - **Protocol-driven replacement, all cases passed.** Final states match
    the ADR-022 fold; `indexer_failures` stayed empty, with no WARN.
    - **Invalid relay.** The relay's `Identifier` named `logIndex + 1`. About
      39 s after the relay, when local-safe reached its block, the supernode
      replaced that block with a deposits-only one. The sweep retracted both
      relay rows, giving `initiated`; a valid relay then gave `completed`.
      op-reth did not put the dropped relay back into its pool, so there was
      no replace loop.
    - **Same, with the indexer stopped across the replacement.** The
      provisional rows were written and the overlay state lost. Within 2 s of
      the restart, the confirmed stream read the replaced block and the sweep
      retracted the stale rows. Same end state. This is the restart case
      supersim did not cover.
    - **Source dropped.** The send's nonce was reused by another transaction
      in a rebuilt block. The supernode replaced the relay's block (a
      cascade), and the message went `invalidated`, with all three legs
      retracted in one sweep.
    - **Source re-included at the same position.** The block hash is new (a
      new L1 origin); the number, `logIndex` and timestamp are the same. The
      relay's `Identifier` still held, the supernode kept the destination
      block, and the message completed on the new source leg, without
      `identifier_mismatch`.
    - **Source re-included one block later.** The relay's block was replaced.
      The message went `pending_finality` → `initiated`, then `completed`
      after a new relay. Unlike supersim's move it never showed
      `invalidated`: the new source block was already at or below `safe` when
      the sweep retracted the old one, so the same cycle confirmed it.
    - **Timing.** A replacement took about one confirmation delay (~40 s at
      D = 12). After it, cross-safe could lag local-safe by up to ~75 s.
  - **`safe` is not monotonic; `finalized` was.** The EL `safe` of every
    chain in the set moved back in three ways:
    - **During each supernode invalidation,** it dropped to the finalized
      head for 2–4 s and came back with the same hashes. No block changed.
    - **During an L1 reorg (below), before the reset,** it stepped back one
      block at a time, on blocks that were replaced later. This is the
      supernode's "drift" rewind of cross-safe.
    - **During an L1 reorg, at the reset,** it dropped to the finalized
      head, for 11–16 s. On the young stand that head was still genesis, so
      `safe` read 0. After the reset `safe` once stepped back one block and
      returned to the same block a second later.

    The EL `finalized` never moved back in any run, not even while the
    devnet's L1 `finalized` label went back 18 blocks for ~9 s: the supernode
    ignored the lower L1 signal, kept its cached head and logged
    `ignoring old L1 finalized block signal!`. Instead, `finalized` stalled
    (26 s and 70 s) and then jumped (33 blocks). The confirmed stream waited
    every time (head behind cursor).
  - **L1 reorg below `safe`: ADR-018's "Not closed" item, reproduced** (two
    runs, D = 12, F = 60).
    - **The run.** A message was sent (901/55) and relayed (902/56). The L1
      origin of both blocks was the hand-built L1 block 37. The message
      reached `completed`. L1 was then forked from block 34, above L1
      finality.
    - **The chains.** Both L2s rewound. The send was re-included two blocks
      lower (901/53, same tx), and the relay disappeared: no receipt,
      `successfulMessages` false, the relayer's nonce on 902 back to 0. The
      real state is `initiated`.
    - **The indexer** kept the message `completed` and counted in
      `stats_messages`, with `confirmed` ledger rows on the two orphaned
      block hashes. Its realtime stream resumed at 59, the height after its
      cursor, and never read 901/53. Nothing logged a WARN or wrote a failure
      row.
    - **A restart did not change it.** The stored cursors (55/56) are above
      the re-included send.
    - **Rerun on an aged stand (2026-12-17).** EL `finalized` was 71 at the
      fork and the first changed L2 block was 140. The send moved from
      901/142 to 901/141 and the relay vanished. The indexer showed the same
      gap: `completed` and counted, ledger rows `confirmed` on orphaned
      hashes, 901/141 never read, no failure row and no ERROR. The gap does
      not depend on `finalized` being at genesis.
    - **The trigger.** The L1 reorg must be deeper than the derivation conf
      depth, for L2 `safe` to move back. To change L2 blocks it must also be
      deeper than the sequencer conf depth (`sequencer.l1-confs`, default 4),
      because their L1 origins have to change. A shallower reorg re-includes
      the batches, and the same blocks are derived again.
    - *Update 2026-12-29:* closed by ADR-025 for blocks above `finalized`.
- **[V] Update 2026-12-01:** `sepolia-devnet-2` (420130015), `-3`
  (420130018) and `-6` (420130021) activated Lagoon at the same time (blocks
  6259153, 4705993, 1114123), but they were not migrated into an interop set.
  The registry's dependency set of each one is itself, the upgrade block
  upgrades 17 to 19 proxies but none of `0x42…22`–`25`, and those proxies
  still have no implementation (`version()` reverts `Proxy: implementation not
  initialized`) and no logs. superchain-ops `sep/127` says devnet-6 uses a
  custom gas token and so cannot join an interop set.
- **[V] Update 2026-12-10, first public activation:** OP Sepolia (11155420,
  2 s blocks) and Unichain Sepolia (1301, 1 s blocks) activated Lagoon at
  `lagoon_time` 1796918401 (2026-12-10 16:00:01 UTC). superchain-registry
  `superchain/configs/sepolia/op.toml` and `unichain.toml` list exactly these
  two chains as `[interop.dependencies]` of each. Config set
  `config/op-interop/*-testnet.json`, bridge `1004`. Checked 2026-12-10
  ~17:40 UTC against every log at `0x42…22`–`0x42…30` from activation to head:
  - Activation blocks 52557931 and 70065973: the first block with timestamp
    ≥ `lagoon_time`, and the first where the EIP-1967 implementation slot of
    `0x42…22`, `23`, `24`, `25` and `30` is non-zero. Implementations are the
    same on both chains; `version()` is `CrossL2Inbox` 1.1.0,
    `L2ToL2CrossDomainMessenger` 2.1.0, `SuperchainETHBridge` 2.0.0,
    `ETHLiquidity` 2.0.0, `UndeliveredMessageExporter` 1.0.0 (grammar
    `version` 1). The messenger's `expiryPeriod()` is 691200 s.
  - Traffic in the first ~1.7 hours: OP Sepolia → Unichain Sepolia 49
    `SentMessage`, 45 relayed; Unichain Sepolia → OP Sepolia 37 sent, 35
    relayed; every `SentMessage` has a matching `SendETH`. Every
    `ExecutingMessage` names the peer chain; 1 (OP Sepolia) and 2 (Unichain
    Sepolia) have a non-messenger origin (pull reads, no relay in the
    transaction). At most 5 interop logs per block. Every `topic0` matches the
    pinned grammar.
  - RPC (`https://sepolia.optimism.io`, `https://sepolia.unichain.org`):
    both op-reth; `eth_getLogs` rows carry `blockHash`, `blockTimestamp` and
    `removed`; `eth_getLogs` at most 10000 blocks on OP Sepolia (`-32614`) and
    1000 on Unichain Sepolia (`-32602 block range greater than 1000 max`);
    `optimism_*` not whitelisted. Lag at check time: `safe` 150 to 330 blocks
    (~5 min), `finalized` ~25 min on both.
  - **RPC quotas (measured 2026-12-11, open-loop probe from one IP):** both
    endpoints are `proxyd` and count per client IP in fixed windows aligned
    to the calendar minute; over quota every call is HTTP 429 / `-32016`
    until `:00`, with no trickle. OP Sepolia: 300 calls a minute,
    `eth_blockNumber`, `eth_getBlockByNumber` and `eth_getLogs` counted
    together (150 + 150 mixed calls also stopped at 300). Unichain Sepolia:
    1000 calls a minute, and `eth_getLogs` alone 100 a minute; 900
    `eth_blockNumber` a minute next to the `eth_getLogs` quota drew no 429, so
    `eth_getLogs` does not draw on the 1000. The two endpoints keep separate
    budgets. The stand (below) then ran 12 h 45 min on the public RPCs with
    no 429: 132 failed calls, all transport timeouts or connect errors from
    the local network, plus 3 overlay `eth_getLogs` refused on Unichain
    Sepolia with `-32602 block range extends beyond current head block` (the
    load-balanced backend behind the one that answered `eth_blockNumber`; the
    overlay keeps `next_from` and retried on the next tick).
  - **Stand run (2026-12-10 18:16–18:30 UTC, empty DB, public RPCs, default
    `BATCH_SIZE` 500):** catch-up from activation took 10 s (OP Sepolia) and
    20 s (Unichain Sepolia), with no HTTP 429 and an empty `indexer_failures`.
    Up to `safe` (52562289 / 70074691) the stand held exactly the on-chain
    set: 96 `SentMessage` and 89 `RelayedMessage`, equal by (source chain,
    nonce), direction and tx hash, and 96 ETH transfers whose amounts equal
    `SendETH`. The 7 unrelayed sends (OP Sepolia nonces 0, 2, 3, 28, 49, 53;
    Unichain Sepolia nonce 24) stay `initiated` until their 7-day deadline.
    Live messages showed as `pending_finality` with both legs `provisional`
    within seconds of the relay and turned `completed` once `safe` passed
    both legs, 4.5 to 9.5 minutes later (`safe` moves in steps). The legacy
    routes and the `op-sepolia`, `unichain-sepolia` and `multichain` clusters
    returned the same messages. Four request timeouts hit both chains within
    the same 18 s, so they are taken as a local network blip; none started a
    cooldown.
- **[V]** Explorers for the first pairs are Blockscout instances:
  `explorer.optimism.io`, `testnet-explorer.optimism.io`,
  `unichain.blockscout.com`, `unichain-sepolia.blockscout.com`.
- **[V]** Base announced on 2026-02-18 that it is moving to its own stack
  (https://base.org/blog/next-chapter-for-base-chain-1). It was removed from the
  superchain-registry on 2026-04-27 (superchain-registry PR #1212) and was not
  part of U20/U21. **[I]** Base does not participate in Superchain interop.
- **[R]** Unichain moved to "OP Enterprise" in October 2026 "to prepare for
  native interoperability" (https://blog.uniswap.org/unichain-is-upgrading-to-op-enterprise).
- **[V]** `op-supervisor` was deleted in May 2026 (optimism PR #20997). Its
  replacement is **op-supernode** (stable v1.0.0 August 2026, v1.1.1
  2026-11-05), which derives every chain of a dependency set in one process,
  plus "Light CL" op-nodes that follow it (`--l2.follow.source`).

## Source-of-Truth Files

### Protocol (external)

Contracts, in `ethereum-optimism/optimism` `packages/contracts-bedrock/`:

- `src/L2/CrossL2Inbox.sol` (1.1.0): `validateMessage`, `ExecutingMessage`,
  checksum
- `src/L2/L2ToL2CrossDomainMessenger.sol` (2.1.0): `sendMessage`,
  `relayMessage`, `expireMessage`, nonce, hashes
- `src/L2/SuperchainETHBridge.sol` (2.0.0), `src/L2/ETHLiquidity.sol` (2.0.0)
- `src/L2/UndeliveredMessageExporter.sol` (1.0.0)
- `src/libraries/Hashing.sol` (`hashL2toL2CrossDomainMessage`),
  `src/libraries/Encoding.sol` (versioned nonce), `src/libraries/Predeploys.sol`

Off-chain validators and tooling:

- `op-supernode/supernode/activity/interop/` (`algo.go`, `cycle.go`,
  `logdb.go`): the cross-safe verifier
- `op-interop-mon/`: a watchdog that validates every executing message against
  its source log, with a reference resolution algorithm
- `op-interop-filter/`: tx-pool validation (`interop_checkAccessList`)
- `op-core/interop/messages/`: Go decoders; `op-core/interop/depset/`:
  dependency-set links and expiry-window override
- `rust/kona/crates/protocol/interop/src/message.rs`: alloy `sol!` binding for
  `ExecutingMessage`

Specs, at https://specs.optimism.io/interop/: `messaging.html`,
`predeploys.html`, `message-expiry.html`, `superchain-eth-bridge.html`,
`eth-liquidity.html`, `derivation.html`, `verifier.html`, `sequencer.html`,
`dependency-set.html`. `token-bridging.html` is **stale** (describes deleted
code).

Registry: `ethereum-optimism/superchain-registry`, chain TOML `[hardforks]
lagoon_time` and `[interop] dependencies`.

### In this repo (what an OP indexer would sit beside or reuse)

- `interchain-indexer-logic/src/message_buffer/types.rs`: `Key`,
  `Consolidate`, `ConsolidatedMessage`
- `interchain-indexer-logic/src/indexer/evm/`: `log_stream_builder.rs`,
  `transaction_grouping.rs`, `receipt_fetch.rs`, `abi_registry.rs`
- `interchain-indexer-logic/src/log_stream.rs`: realtime head =
  `get_block_number()` (`latest`), no reorg handling
- `interchain-indexer-logic/src/indexer/avalanche/`: Teleporter + ICTT, the
  closest structural analog (send/receive message plus a token layer in the
  same transactions)
- `interchain-indexer-logic/src/indexer/xdai/types.rs`
  (`key_from_native_id`) and `amb/events.rs` (`key_from_message_id`): the
  32-byte-id → `i64` key pattern
- `interchain-indexer-logic/src/protocol_metadata.rs`: namespaced JSONB for
  protocol-specific fields
- `interchain-indexer-entity/src/codegen/sea_orm_active_enums.rs`:
  `MessageStatus` (`initiated`, `completed`, `failed`, `ready_to_claim`)
- `interchain-indexer-server/src/config.rs`: `IndexerType`,
  `BridgeConfig.process_unknown_chains`, `home_chain_id`
- `.memory-bank/adr/006-contract-versioning-by-block.md`: version-by-block
  decoding, relevant to ABI churn

## Key Types / Tables / Contracts

### Predeploys (identical address on every member chain)

| Address | Contract | Lagoon version | Indexer role |
|---|---|---|---|
| `0x4200…0022` | `CrossL2Inbox` | 1.1.0 | executing messages (relay attribute; pull reads in phase 2) |
| `0x4200…0023` | `L2ToL2CrossDomainMessenger` | 2.1.0 | message send / relay / expiry |
| `0x4200…0024` | `SuperchainETHBridge` | 2.0.0 | ETH transfer and refund |
| `0x4200…0025` | `ETHLiquidity` | 2.0.0 | optional; no user attribution |
| `0x4200…0030` | `UndeliveredMessageExporter` | 1.0.0 | expiry export (destination side) |

`0x…26`/`0x…27`/`0x…28` (OptimismSuperchainERC20 Factory/Beacon,
SuperchainTokenBridge) were removed from `Predeploys.sol` in optimism PR #19999
(2026-04-16, audit finding #25 in optimism issue #20078) and are not in the
Lagoon bundle. **[V]** Interop implementations are installed only on chains whose
dependency set has two or more members (`L2ContractsManager`,
`isFeatureEnabled(INTEROP)`).

### Event grammar (current; `topic0` recomputed with `cast keccak`)

| Contract | Event | `topic0` |
|---|---|---|
| CrossL2Inbox | `ExecutingMessage(bytes32 indexed msgHash, Identifier id)` | `0x5c37832d2e8d10e346e55ad62071a6a2f9fa5130614ef2ec6617555c6f467ba7` |
| L2ToL2CDM | `SentMessage(uint256 indexed destination, address indexed target, uint256 indexed messageNonce, address sender, bytes message)` | `0x382409ac69001e11931a28435afef442cbfd20d9891907e8fa373ba7d351f320` |
| L2ToL2CDM | `RelayedMessage(uint256 indexed source, uint256 indexed messageNonce, bytes32 indexed messageHash, bytes32 returnDataHash)` | `0xc270d73e26d2d39dee7ef92093555927e344e243415547ecc350b2b5385b68a2` |
| L2ToL2CDM | `MessageExpired(bytes32 indexed messageHash, uint256 undeliveredAt)` | `0x1eeb4f50372d18bdf2560c875fcaf19adee0adbe82a4242b47cd3ec5a3f3c32d` |
| UndeliveredMessageExporter | `UndeliveredMessageExported(bytes32 indexed messageHash, uint256 indexed source, address sourceMessenger, uint256 undeliveredAt)` | `0x1f8c424adc6dfc9721173830dfcfcc32cfa4495584f4e8eda281baddc12bfc6d` |
| SuperchainETHBridge | `SendETH(address indexed from, address indexed to, uint256 amount, uint256 destination)` | `0xed98a2ff78833375c368471a747cdf0633024dde3f870feb08a934ac5be83402` |
| SuperchainETHBridge | `RelayETH(address indexed from, address indexed to, uint256 amount, uint256 source)` | `0xe5479bb8ebad3b9ac81f55f424a6289cf0a54ff2641708f41dcb2b26f264d359` |
| SuperchainETHBridge | `RefundETH(address indexed from, uint256 amount, bytes32 indexed messageHash)` | `0x505de91519e0cf74e6679d1c1cff0321504bf8ad91b6af9be0b30f0150edad95` |
| ETHLiquidity | `LiquidityBurned(address indexed caller, uint256 value)` | `0x875e07afd7ce17c6531b1a6b7b34829dcd8b7e6639448afbd6a8e29fa1422b82` |
| ETHLiquidity | `LiquidityMinted(address indexed caller, uint256 value)` | `0x85719716ac5bd2744ae7ed3d16702129383049b97123b506320e7a5826ebbbba` |

`ETHLiquidity` 2.0.0 also emits `LiquidityFunded(address indexed funder,
uint256 amount)` (`0xbb9e497a…3598`, seen in the activation block) and
`PausedSet(bool paused, uint256 messageNonce)`. Neither is part of a message.

Historical (devnet/pre-Lagoon only, never on a public network): 3-argument
`RelayedMessage(uint256,uint256,bytes32)` = `0x59480765…a379` (until v1.1.0;
`returnDataHash` added in v1.2.0); `FailedRelayedMessage` (dropped in 2024);
`resendMessage` re-emitting `SentMessage` (v1.1.0–1.3.2, removed in v2.0.0,
optimism PR #23286); SuperchainETHBridge was named `SuperchainWETH` until
2025-04 (same address, same events). Spec-only names `SentERC20`/`RelayedERC20`
never existed in code (code had `SendERC20`/`RelayERC20`).

### `Identifier` and the two hashes

```solidity
struct Identifier { address origin; uint256 blockNumber; uint256 logIndex; uint256 timestamp; uint256 chainId; }
```

- `origin`: the contract that emitted the source log. `blockNumber`: the source
  block. `logIndex`: **0-based index across all logs of the source block**
  (deposits included, not per-transaction). `timestamp`: the source block's
  timestamp. `chainId`: the source chain. Bounds: block and timestamp `< 2^64`,
  `logIndex < 2^32`.
- `ExecutingMessage.msgHash = keccak256(topic0‖topic1‖…‖data)` of the source
  log, the **payload hash**.
- Messenger `messageHash = keccak256(abi.encode(destination, source, nonce,
  sender, target, message))`, the **message hash**. It is not emitted in
  `SentMessage`; compute it on the source side. `RelayedMessage`,
  `MessageExpired`, `UndeliveredMessageExported` and `RefundETH` carry it.
- The payload hash of a `SentMessage` log is computable from the indexed
  `SentMessage` alone. It does not include the source chain ID, so join on
  `(id.chainId, payloadHash)`.

### Message identity

- **[V]** Nonce: one `uint240 msgNonce` per source messenger, incremented on
  every `sendMessage`, **global across destinations**. It is exposed versioned:
  `(version << 240) | msgNonce`, version currently 0.
- **[V]** Unique key: `(source_chain_id, nonce)` ≡ `messageHash` (which also
  commits to the destination). `SentMessage` is emitted at most once per hash.
- **[V]** `sender` is the `msg.sender` of `sendMessage`. For ETH transfers it is
  `SuperchainETHBridge` itself (sender = target = `0x…24`); the user is inside
  the `relayETH(from, to, amount)` payload and in `SendETH`.

### Dependency set

- **[V]** A set of chain IDs per cluster, configured in client software and
  sourced from the superchain-registry (`[interop] dependencies`). It is a
  mesh; registry CI requires identical sets for all members. Chains can be
  added only by a network upgrade and can never be removed. Chain IDs fit in
  `uint64`. The proof system caps a set at 127 chains.
- **[V]** A chain is always in its own set, so same-chain reads are legal.
- **[I]** L1 and non-OP chains cannot be members: L1→L2 deposits cannot execute
  messages, and membership needs a shared ETHLockbox and dispute-game factory.

### Safety labels

- **[V]** `unsafe` (`latest`) → cross-unsafe (internal, not exposed over RPC) →
  `safe` (cross-safe) → `finalized`. Executing messages in unsafe blocks are not
  verified. A block is cross-safe only when everything it depends on is safe.
- **[V]** `safe` is cross-checked only when the RPC's op-node runs as a Light CL
  following an op-supernode. Otherwise "the op-node's safe head advances past
  the activation block without cross-chain validation" (interop-prep notice).
- **[V] Update 2026-12-03:** the same notice says that on such a node both
  `safe` and `finalized` cannot be trusted; it keeps running (the notice
  mentions no halt or warning). So `finalized` is not a fallback for an unwired RPC. The notice
  requires every op-node of a set member, RPC nodes and replicas included, to
  run as a Light CL following a supernode its operator runs or trusts; an
  `eth_*` endpoint from a provider cannot stand in, and OP runs no public
  follow source. Safe heads of the set's chains advance together.
- **[V] Update 2026-12-16 (op-supernode devnet; see *Chains, devnets, and
  Base*):** the EL `safe` equals the supernode's cross-safe, by hash. This
  holds while interop is paused and local-safe runs ahead.
  - **An L1 reorg can still move it back.** `op-supernode/safety-labels.md`
    keeps the label's promise of no revert only "barring L1 reverts". A
    reorg deeper than the derivation conf depth moves `safe` back. A reorg
    deeper than the sequencer conf depth also replaces the blocks under it.
  - **`safe` is not monotonic.** It drops to the finalized head during an
    invalidation and at the reset after an L1 reorg. Around that reset it
    also steps back one block at a time. `finalized` never moved back on the
    devnet: op-supernode ignores a lower L1 finalized signal and keeps its
    cached head.

## Step-by-Step Flow

### Messenger message (push)

1. **Source, any caller → `sendMessage(destination, target, message)`**: not
   payable. The only check is `destination != block.chainid`, so messages to
   arbitrary or non-member chain IDs are accepted and can never be relayed. It
   stores `sentMessages`/`sentMessageTimestamps` and emits `SentMessage`.
2. **Destination, anyone → `relayMessage(Identifier, sentMessage)`**: payable
   and `nonReentrant`. It checks `origin == 0x…23` and calls
   `CrossL2Inbox.validateMessage`, which emits `ExecutingMessage`. It decodes
   the payload, checks `destination == chainid`, rejects unsafe targets
   (L2CrossDomainMessenger, L2ToL1MessagePasser), checks
   `!successfulMessages[hash]`, sets it, and calls `target`. Target logs follow.
   Then it emits `RelayedMessage(source, nonce, messageHash, returnDataHash)`.
3. **Log order in a successful relay tx**: `ExecutingMessage` (`0x…22`) →
   target logs → `RelayedMessage` (`0x…23`). Relays never nest; a multicall
   holds several sequential groups. **[V]** against the
   `L2ToL2CrossDomainMessenger` 2.1.0 source: `relayMessage` is
   `nonReentrant`, calls `CrossL2Inbox.validateMessage` before `target.call`
   and emits `RelayedMessage` after it; `source` is `_id.chainId`.
4. A target with no code counts as a successful relay and consumes the message.

### ETH transfer

Built: the transfer row comes from the `SentMessage` payload
(`op_interop/eth_transfer.rs`); `SendETH` / `RelayETH` are cross-checks (ADR-019).

- **Source** (`sendETH{value}(to, chainId)`): `LiquidityBurned` →
  `SentMessage(dest, target = 0x…24, nonce, sender = 0x…24,
  relayETH(from, to, amount))` → `SendETH(from, to, amount, destination)`.
- **Destination** (inside the relay): `ExecutingMessage` → `LiquidityMinted` →
  `RelayETH(from, to, amount, source)` → `RelayedMessage`.
- `SendETH`/`RelayETH` carry **neither nonce nor hash**. Link them through the
  co-located `SentMessage`/`RelayedMessage` in the same transaction, or decode
  `relayETH(...)` from `SentMessage.message`. Amount is identical on both sides,
  a mirror transfer. The recipient is paid via `SafeSend` (no code execution).
- While `ETHLiquidity` is paused (mirroring the L1 pause), send, relay and
  refund all revert; relays can be retried after unpause.

### Failed relay

A target revert bubbles up and reverts the whole relay, `ExecutingMessage`
included. There is no event and no state change. Anyone can retry until expiry.
Detecting attempts needs transaction/receipt or trace scanning, and a filter on
`tx.to == 0x…23` misses relays made through wrappers (multicall, interop-lib
`GasTank`).

### Expiry and refund

1. Anyone calls `UndeliveredMessageExporter.exportUndeliveredMessage(...)` on
   the **destination**. It reverts if the message was relayed, and emits
   `UndeliveredMessageExported(messageHash, source, sourceMessenger,
   undeliveredAt)`. It can be forced via a deposit. **[V] The exporter has no
   time condition and takes the message fields as arguments** (contract 1.0.0;
   confirmed by simulation on the devnets, 2026-11-14): it can be called before
   the period has passed, for a message that will still be relayed, or for
   fields that match no sent message. The event alone is not evidence of
   expiry or of the message's existence. Only step 3 checks the period
   (production `expiryPeriod` = 8 days; protocol `EXPIRY_WINDOW` for executing
   messages = 7 days; test dependency sets may override the window).
2. The L2→L1 withdrawal is proven and finalized. The source chain's
   `L1CrossDomainMessenger.relayUndeliveredMessage` deposits `expireMessage`
   into the source.
3. **Source**: `expireMessage` requires `undeliveredAt > sentAt +
   expiryPeriod`, sets `expiredMessages[hash]`, and emits
   `MessageExpired(messageHash, undeliveredAt)`. A message is never both relayed
   and expired.
4. **ETH only**: the original `sendETH` caller calls `refundETH(destination,
   nonce, to, amount)` once, getting `LiquidityMinted` → `RefundETH(from, amount,
   messageHash)`.

Earliest observable expiry on the source is 8 days plus the destination's
withdrawal proof/finalization delay. Messages without a recorded send timestamp
never expire; messages to non-member chains stay pending forever.

### Pull read (reference; phase 2)

- **Built (ADR-020):** every `ExecutingMessage` of the configured chains is
  stored in `op_interop_events`, any origin, with the `Identifier` join key typed
  and indexed. Listing, counting and source resolution are not built.
- **[V]** `validateMessage` on-chain only rejects deposits, range-checks the
  `Identifier`, and requires the type-3 checksum slot to be warm, which only an
  EIP-2930 access-list entry under `0x…22` can achieve. Then it emits. The
  existence, origin, payload and timestamp of the source log, dependency-set
  membership, the 7-day window and cycles are all enforced **out of protocol**,
  by the sequencer/tx-pool and op-supernode. An invalid block is replaced with
  a deposits-only block.
- **[V]** There is no replay protection: one log can be executed many times in
  one transaction (N identical `ExecutingMessage`s), across transactions, and on
  every chain that has the source in its set.
- **[V]** The event does not carry the consumer. Only a call trace (the frame
  calling `validateMessage`, selector `0xab4d6f75`) identifies it. `tx.to` is
  often a wrapper, and EOAs call `0x…22` directly in OP's own tests.
- **[V]** Source resolution (spec reference algorithm, also used by
  op-interop-mon): `eth_getLogs(address = origin, block = id.blockNumber)`, pick
  the log whose **`logIndex` field** equals `id.logIndex` (not the array
  position), check `keccak(topics‖data) == msgHash` and block timestamp ==
  `id.timestamp`. Resolve number → hash first to avoid racing a reorg. The
  source RPC needs ≥ 7 days of receipts.
- **[V]** In Lagoon, only the messenger calls `validateMessage` among the
  predeploys. Known pull-model code is limited to supersim demos (TicTacToe,
  Contests), interop-lib `Promise`/`GasTank` (last commit 2025-07-10), and the
  test `EventLogger`. **[R]** No production app is announced.

## Invariants

- **[V]** One `SentMessage` per `messageHash`; at most one successful
  `RelayedMessage` per `messageHash` per destination.
- **[V]** Relayed and expired are mutually exclusive.
- **[V]** Every successful relay transaction contains, for each relay, an
  `ExecutingMessage` with `id.origin == 0x…23` before its `RelayedMessage`.
- **[V]** `init_ts ≤ exec_ts ≤ init_ts + 604800` for every valid executing
  message; logs in the activation block are never valid initiating messages.
- **[I]** Either side may be ingested first: chains are scanned independently,
  and same-timestamp execution is allowed.
- **[V]** Deposits can never execute messages, so every `ExecutingMessage` sits
  in a user transaction.

## Architecture Fit

### Maps directly

- **Two-sided message in `MessageBuffer`.** `SentMessage` creates or updates
  the source half; `RelayedMessage` the destination half; arrival order is free.
  Structurally this is Teleporter send/receive.
- **Key.** *(Built: `op_interop/types.rs`, `key_from_message_hash`.)*
  `messageHash` (32 bytes) goes in `crosschain_messages.native_id`;
  `Key.message_id` is a keccak prefix to `i64`, like `xdai::key_from_native_id`.
  `(source, nonce)` from `RelayedMessage` and the hash computed on the source
  side agree. No new message columns are needed.
- **Plain EVM chain IDs.** No Avalanche-style blockchain-ID resolution.
- **Same addresses on every member.** The config is the chain list plus five
  fixed contracts. Sends to non-configured chains fall under the existing
  `process_unknown_chains` gate.
- **ETH transfer.** One `crosschain_transfers` row per ETH message: native
  token, `src_amount == dst_amount` (mirror linkage), sender/recipient from
  `SendETH`/`RelayETH` or the `relayETH` payload. Correlating with the
  messenger event uses the existing transaction grouping
  (`indexer/evm/transaction_grouping.rs`), as ICTT does with Teleporter.
- **Relay attribute.** *(Built: `op_interop/events.rs`, `plan_transaction`;
  stored under `protocol_metadata.op_interop`.)* The `ExecutingMessage` paired with a relay gives the
  exact source pointer (`chainId`, `blockNumber`, `logIndex`, `timestamp`); it
  fits in a `protocol_metadata` namespace.

### New or open

- **Status model.** No failure event exists. Terminal outcomes are relayed,
  expired (`MessageExpired`, 8+ days, on the source), refunded (ETH only), or
  never (non-member destination, never exported). `MessageStatus` has no
  `expired`; mapping it to `failed` loses the distinction. A purely time-based
  "expired" (as `multichain-aggregator` does) is a heuristic, not the on-chain
  outcome.
- **Late terminal events.** `UndeliveredMessageExported`, `MessageExpired` and
  `RefundETH` arrive days after the message may already be flushed. They are
  keyed by `messageHash` only and must update a stored row. This is the same
  class of problem as AMB/xDai late confirmations (ADR-014, ADR-015).
- **Finality.** *Implemented differently from both options:* the indexer
  reads only up to the `safe` tag, fixed in code since 2026-12-03, so nothing
  below it is retracted (`HeadBlockTag` in `log_stream.rs`, ADR-018). Original analysis:
  `LogStream` follows `latest` with no reorg handling. Options:
  cap the realtime head at the `safe` tag (lag of minutes, needs a
  supernode-wired RPC), or accept `latest` and mark rows provisional until safe.
  Replacement happens at the same height with a new hash, so per-chain reorg
  handling suffices; no cross-chain invalidation logic is needed.
- **ABI churn.** *(Built: grammar table in `op_interop/version.rs`.)* Pin current signatures and use version windows per ADR-006 if
  pre-release ABIs ever matter. There is no public history to backfill:
  activation starts from zero.
- **Receipts on Lagoon chains.** Tx type `0x7D` and the `opGasRefund` receipt
  field are new. Whether `receipt_fetch.rs` (alloy `Ethereum` network types)
  decodes them must be checked if an OP indexer needs receipts. `eth_getLogs`
  is unaffected.
- **Stats semantics.** Messenger messages and (phase 2) pull reads must not be
  mixed in `stats_messages`. Either use separate bridges or a kind namespace in
  `protocol_metadata`.

### Pull reads (phase 2)

- One ledger row per `ExecutingMessage`, keyed by the ledger primary key; the
  `Identifier` join key is in `src_chain_id` / `src_block_number` /
  `src_log_index`, indexed, never a key.
- From logs alone: `src_chain_id`, source block/logIndex/timestamp, `origin`
  (as sender), payload hash, destination tx. Not available without extra work:
  `src_tx_hash` and payload (source resolution, asynchronous enrichment), the
  consumer (traces), and application meaning.
- No lifecycle: a read exists or it does not, so no buffering is needed beyond
  enrichment.
- Discovery is cheap: `eth_getLogs(address = 0x…22, topic0 = ExecutingMessage)`.
  Always filter by address; anyone can emit the same `topic0`.
- Double-counting rule: among the messenger-origin executions since the
  previous `RelayedMessage` whose `id.chainId` equals its source, the one whose
  identifier and `msgHash` point at the indexed `SentMessage` is linked and
  nested, the lowest log index if several do. Do not pair by `tx.to`.
  Everything else is a raw execution, including `origin == 0x…23` without a
  match.
- Same-chain reads (`id.chainId == dst`) and reads of chains outside the
  configured cluster are legitimate.
- Deferred because value at launch is low: no production users, and the data
  says only "chain B read log L of chain A".

### ERC-7802 Is Not Part of the Protocol

- **[V]** ERC-7802 (Draft, created 2024-10-30, largely OP Labs authors) is a
  bridge-agnostic mint/burn interface: `crosschainMint`/`crosschainBurn`,
  `CrosschainMint(address indexed to, uint256 amount, address indexed sender)`
  (`0xde22baff…ea04`), `CrosschainBurn(address indexed from, uint256 amount,
  address indexed sender)` (`0xb90795a6…1fd4`). `sender` is whichever bridge
  the token authorized (https://eips.ethereum.org/EIPS/eip-7802).
- **[V]** Lagoon gives it no role. Its only protocol caller,
  `SuperchainTokenBridge`, was deleted along with `SuperchainERC20` and the
  `IERC7802` interface in contracts-bedrock (optimism PR #19999). It is absent
  from the Lagoon bundle, absent from the current docs index, and the launch
  scope excludes ERC-20. Remnants: the stale spec page `token-bridging.md`
  (still linked from the Lagoon overview), orphan tutorial files
  `docs/public-docs/public/tutorials/CustomBridge.sol`/`InteropToken.sol` (an
  app bridge over the messenger using an ERC-7802 token), and interop-lib
  (unmaintained since 2025-07-10).
- **[V]** ERC-7802 events already occur on OP Mainnet from other bridges:
  `CrosschainBurn` from USDT0 (`0x01bf…1071`) with sender `0xF03b…A0aD`
  (implementation `OUpgradeable`, the LayerZero OFT), 7 logs in blocks
  159387942–159389942. No ERC-7802 logs on Unichain in blocks
  63629319–63630318.
- **[I]** If an app bridge over the messenger uses an ERC-7802 token, the only
  attribution to OP interop is co-location: `CrosschainBurn` with `SentMessage`
  in the source transaction, `CrosschainMint` inside the relay transaction
  between `ExecutingMessage` and `RelayedMessage`. A topic-wide scan
  (no address filter) would mostly catch unrelated bridges. Revisit when OP
  ships its announced "broader token support".

## Prior Art: Blockscout

### Elixir backend (`blockscout/blockscout`)

- `apps/indexer/lib/indexer/fetcher/optimism/interop/`: `message.ex`,
  `message_failed.ex`, `message_queue.ex`, `multichain_export.ex`. Schema
  `op_interop_messages`, primary key **`(nonce, init_chain_id)`**; the message
  hash is never stored. API `GET /api/v2/optimism/interop/messages` with
  statuses `Sent`/`Relayed`/`Failed`; no expiry.
- **Each instance indexes only its own chain** and exchanges the other half
  with peer instances (`MessageQueue`): a signed `POST
  /api/v2/import/optimism/interop/` every 3 s per pending message, with peer
  URLs from Chainscout and public keys fetched over HTTP. A second channel,
  `MultichainExport`, pushes halves to blockscout-rs `multichain-aggregator`.
- **[V] It is stale.** It still filters `RelayedMessage` on the old
  `0x59480765…` `topic0` (`message.ex:48`), so it would see no relays on
  Lagoon contracts. `MessageFailed` decodes only direct `tx.to == 0x…23` calls.
  Chain IDs are `int4`. The import route was broken from 2026-01 to 2026-10
  unnoticed (blockscout issue #14882). The frontend glossary marks the feature
  **Deprecated**. No live instance enables it: on `unichain.blockscout.com` and
  OP explorers the list is empty and `/public-key` reports no key.
- Payload decoding recognizes `relayETH` and the old `relayERC20` selectors
  only.

### `multichain-aggregator` (this monorepo)

- `multichain-aggregator-migration/src/m20250427_051405_add_interop_messages.rs`:
  tables `interop_messages` (`UNIQUE (nonce, init_chain_id)`) and
  `interop_messages_transfers`. Statuses `PENDING/FAILED/SUCCESS/EXPIRED`,
  where `EXPIRED` = no relay and `timestamp + 7 days < now`
  (`multichain-aggregator-logic/src/types/interop_messages.rs`). Fed only by
  Blockscout `MultichainExport`; the production `interop` cluster does not
  exist. Last interop change 2025-08.

### Lessons

1. One indexer reading every chain of the set removes the whole peer-exchange
   protocol. That is the interchain-indexer model.
2. Store the messenger `messageHash` alongside `(source, nonce)`: expiry and
   refund events carry only the hash.
3. Pin the current ABI and alert on "sends with no relay past the window"; the
   stale `topic0` went unnoticed for over a year.
4. Statuses must be monotonic and order-independent; a successful relay beats
   any earlier observation.
5. Use wide types: chain ID `u64`, nonce `u256` (versioned top bits).

## Failure Modes / Observability

- **Pending forever.** Destination is not a member, or the message is
  never exported. Only a time-based metric (sends with no relay after the
  window) surfaces it.
- **Silent loss of relays.** A wrong `RelayedMessage` `topic0` makes every
  message look pending. Detect by comparing relay counts against
  `ExecutingMessage` counts with `origin == 0x…23`.
- **Unsafe replacement.** A row indexed from a block later replaced by a
  deposits-only block becomes a phantom relay or read. Indexing at `safe`
  avoids it; at `latest`, it needs reorg detection (parent-hash continuity, as
  op-interop-mon does).
- **RPC not supernode-wired.** `safe` and `finalized` advance without
  cross-chain checks; the index looks consistent but carries no cross-chain
  guarantee.
- **L1 reorg below `safe`.** Confirmed rows, statuses and stats from the
  replaced blocks stay. A leg re-included below the realtime cursor is never
  read. On the op-supernode devnet this left a false `completed`, counted in
  stats. Nothing logs it, and a restart does not change it (ADR-018).
  *Update 2026-12-29:* closed by ADR-025 for blocks above `finalized`.
- **Late events without a row.** `MessageExpired` or `RefundETH` for a message
  not indexed (before the scan floor) must not create phantom messages; same
  rule as ADR-015.

## Edge Cases / Gotchas

- `SentMessage.sender` for ETH transfers is `0x…24`, not the user.
- `sendMessage` accepts any destination except itself; ETH sent to a non-member
  chain is lost until expiry and refund (spec aSEB-004).
- The nonce is global per source, so per-destination counts have gaps.
- `ExecutingMessage.msgHash` ≠ `RelayedMessage.messageHash`.
- `logIndex` in `Identifier` is block-level; after an address-filtered
  `eth_getLogs`, select by the field, not the array position.
- Public Unichain RPC caps `eth_getLogs` at 1,000 blocks.
- `0x4200…0030` on Base is `BaseTime`.
- Docs inconsistencies: two mainnet dates; the predeploy reference still lists
  `SuperchainTokenBridge`; the reading-logs guide says the contract checks log
  existence; the explainer says sets need not be symmetric, while spec and
  registry enforce a mesh.

## Change Triggers

Update this note when:

- `lagoon_time` and `[interop] dependencies` land in the superchain-registry,
  or the testnet (target 2026-12-03) / mainnet activation happens or slips;
- the governance activation proposal is posted or voted;
- release contract versions differ from `CrossL2Inbox` 1.1.0 /
  `L2ToL2CrossDomainMessenger` 2.1.0 / `SuperchainETHBridge` 2.0.0, or the
  announced `ETHLiquidity` `burn`→`deposit` / `mint`→`withdraw` rename lands;
- OP announces token support (a new canonical ERC-20 bridge would turn the
  ERC-7802 section into a target);
- new chains join a set, or a second set appears;
- an OP interop indexer is implemented here (replace proposals with the code);
- production pull-model apps appear (re-evaluate phase 2).

## Open Questions

- Which mainnet date holds (2026-12-15 vs 2027-01-11), and does the testnet
  date hold, given no registry timestamps or activation releases exist yet?
- Will public RPC endpoints for OP Mainnet/Unichain be supernode-wired Light
  CLs (trustworthy `safe`), and will they expose `eth_getBlockReceipts` and
  `debug_traceTransaction` (callTracer) for source resolution and consumer
  attribution? *Partly answered 2026-12-03:* the notice requires every
  op-node to be a Light CL; whether the endpoints Blockscout uses comply is
  still to be confirmed per endpoint.
- Does `receipt_fetch.rs` decode Lagoon receipts (tx type `0x7D`,
  `opGasRefund`) with alloy's `Ethereum` network types?
- Status model: add `expired` to `MessageStatus`, or keep terminal outcome in
  `protocol_metadata`? How to surface "relay window passed, not yet exported"?
- Messenger messages and pull reads: one bridge with a kind namespace, or two
  bridges over the same chains?
- Will the production dependency set override the 7-day expiry window?
- Will testnet traffic be dominated by OP test calls (EOA-direct
  `validateMessage`, `EventLogger`), skewing any early pull-read volume?
