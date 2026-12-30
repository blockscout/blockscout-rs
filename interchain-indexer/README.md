Interchain Indexer Service
===

**Interchain Indexer** — a standalone Rust microservice designed to index and aggregate cross-chain interactions across multiple networks.

It extends the Blockscout ecosystem with the ability to process and unify data from bridges, native interop protocols, and other interchain mechanisms.

Traditional Blockscout instances are designed for single-network indexing.  
However, as cross-chain ecosystems evolve, monitoring interactions between multiple chains becomes essential.

`interchain-indexer` provides an independent service that:
- Collects and indexes cross-chain transaction data directly from multiple networks.
- Supports various bridge types and native interop mechanisms via pluggable workers.
- Maintains its own database schema optimized for interchain data representation.
- Can operate without relying on single-chain Blockscout instances.
- Provides a set of endpoints for querying interchain messages and transfers.

## Common Design Principles

1. The service works across multiple networks (a cluster) and can index several bridges.
    - **Maximal variant:** multiple networks with heterogeneous cross-chain mechanisms (e.g., Optimism Superchain with native interop and lock/mint bridges).
    - **Base variant:** two networks connected by one bridge (e.g., Gnosis ↔ Ethereum via OmniBridge).
    - **Minimal variant:** indexing L1 → L2 deposits within a single L2.
2. The service must operate **independently** from Blockscout instances. Integration should be optional and not a dependency.
3. It should focus on **cross-chain interactions**, primarily token transfers, while retaining other metadata for potential future use and schema migrations.
4. Configuration (networks, bridges, contracts) should be stored as JSON in a local database, not as environment variables.
5. Each cross-chain mechanism's indexing logic should be implemented as a **plugin**, not a config parameter, to ensure scalability.
6. Planned workers:
    - **CrosschainIndexer** indexes a single bridge and optionally combines the BridgeContractIndexer and MessageCollector entities.
    - **BridgeContractIndexer** collects raw on-chain events for each bridge contract and stores them in `bridge_txs`.
    - **MessageCollector** processes raw events into structured cross-chain messages and transfers.
    - **TokenFetcher** fetches metadata for newly encountered tokens.
    - **Renderer** serves processed data to users and external consumers.

## Configuration JSON Files

The service reads configuration from two required JSON files and one optional file:

- **Chains** — `INTERCHAIN_INDEXER__CHAINS_CONFIG` (e.g. `config/avalanche/chains.json`)
- **Bridges** — `INTERCHAIN_INDEXER__BRIDGES_CONFIG` (e.g. `config/avalanche/bridges.json`)
- **Clusters** (optional) — `INTERCHAIN_INDEXER__CLUSTERS_CONFIG` (e.g. `config/clusters.json`)

### `chains.json`

Defines the blockchains the indexer knows about. Each entry describes one chain:

| Field        | Description |
| ------------ | ----------- |
| `chain_id`   | Numeric chain identifier (e.g. 43114 for Avalanche C-Chain). |
| `name`       | Human-readable chain name. |
| `icon`       | Optional URL to chain icon. |
| `explorer`   | Optional explorer base URL and routes: `url`, `custom_tx_route`, `custom_address_route`, `custom_token_route`. |
| `rpcs`       | RPC providers for the chain — see below. |
| `pool_config` | Optional pool-wide transport settings: `health_period` (ms), `max_block_lag`, `retry_count`, `retry_initial_delay_ms`, `retry_max_delay_ms`. |

#### `rpcs`

An array of objects, each mapping a provider name to its settings. The provider
name is only a label (it shows up in logs as `<chain name>[<provider name>]`)
and the env-override key.

| Field | Default | Description |
| ----- | ------- | ----------- |
| `url` | — | HTTP endpoint. |
| `enabled` | `true` | `false` drops the provider from the pool entirely. |
| `order` | unset | Position in the failover pool, **ascending** — `0` is tried first and is the primary. Providers without an `order` rank after every provider that has one. Must be non-negative. |
| `max_rps` | `10` | Client-side rate limit. |
| `error_threshold` | `3` | Consecutive failures before the node is put in cooldown. |
| `cooldown_threshold` | `1` | Cooldowns before the primary pointer rotates off this node. |
| `cooldown_secs` | `60` | Cooldown duration. |
| `multicall_batching_us` | `60` | Multicall batching wait. |
| `api_key` | unset | Optional credential: `{"location": "header"\|"query"\|"path", "param_name": "...", "prefix": "...", "value_env": "..."}`. The object declares the credential's *shape* only — never a value; the secret comes from an environment variable (see "RPC provider API keys" below). `location: "header"` is preferred: a URL-embedded key (`query`/`path`) can be exposed by third-party debug logging this service does not control. `prefix` (e.g. `Bearer`) is supported for `header` only. |

Ordering is fully determined by `order`, then by position in the `rpcs` array,
then by provider name — **not** by key order inside one object, which does not
survive config loading. Set `order` explicitly whenever the preference matters:

```json
"rpcs": [
    {
        "gateway": { "url": "https://rpc.eth.gateway.fm", "order": 0 },
        "drpc":    { "url": "https://eth.drpc.org", "order": 1 }
    }
]
```

The primary is the *starting point* of node selection, not an exclusive one:
requests walk the pool round-robin from the primary, skipping nodes in cooldown
or over their `max_rps`, and repeated primary failures rotate the pointer
onward (`Rotating primary RPC node after repeated failures`). Each chain logs
its resolved pool once at startup, at INFO:

```text
Created layered provider for chain chain_id=1 chain_name=Ethereum
  primary="Ethereum[gateway]"
  nodes="Ethereum[gateway], Ethereum[drpc], Ethereum[1rpc]"
```

### `bridges.json`

Defines which bridges (cross-chain mechanisms) to index. Each entry is one bridge:

| Field        | Description |
| ------------ | ----------- |
| `bridge_id`  | Unique numeric id for the bridge. |
| `name`       | Human-readable bridge name. |
| `type`       | Bridge type (e.g. `avalanche_native`). |
| `indexer_type` | Indexer implementation (e.g. `icm_ictt`). |
| `enabled`    | Whether this bridge is indexed. |
| `api_url` / `ui_url` / `docs_url` | Optional external links. |
| `process_unknown_chains` | When `true`, allow messages with one unknown endpoint. When `false` (default), both endpoints must be configured chains. |
| `home_chain_id` | Optional chain id that narrows processing to messages where at least one endpoint is this chain. |
| `reconstruct_incoming_ictt_transfers` | Avalanche only. When `true` (default), an incoming ICTT transfer from a chain that is not configured for this bridge is reconstructed from the ICM payload. When `false`, no transfer row is built for such messages. |
| `contracts`  | Per-chain contract config: `chain_id`, `address`, `version`, `started_at_block`, optional `kind`, and optional inline `abi`. AMB uses `kind: "amb_proxy"` and `kind: "omnibridge_mediator"`; Avalanche configs leave `kind` unset. |

`process_unknown_chains` and `home_chain_id` apply as two sequential filters:

| `process_unknown_chains` | `home_chain_id` | Behavior |
| ------------------------ | --------------- | -------- |
| `false` (default) | `None` | Only process messages where both endpoints are configured chains. |
| `false` | `Some(h)` | Both endpoints must be configured and at least one endpoint must be `h`. |
| `true` | `None` | Process messages with at least one configured endpoint. |
| `true` | `Some(h)` | Process messages where at least one endpoint is `h` (unknown chains allowed). |

**`started_at_block`** — indexer starts scanning from this block on associated chain; set it to reduce initial sync time or to start from a specific deployment block.

#### Which contracts define a chain's scan floor

A `(bridge, chain)` pair has **one** scan floor, however many contracts it declares.

| Bridge type | Floor |
| ----------- | ----- |
| `amb` | lowest `started_at_block` among the chain's `kind: "amb_proxy"` entries |
| everything else | lowest `started_at_block` among all the chain's entries |

For AMB this means **editing `omnibridge_mediator`'s `started_at_block` changes nothing about scanning.** In the shipped Gnosis config the mediator sits ~7.4M blocks below the proxy on chain 1; that range is deliberately not scanned. A mediator configured *above* the proxy floor is also legal — messages in between are indexed without token transfers. Both cases are warned about once at startup.

`0` is rejected at startup for every contract entry: a catch-up that completed at genesis is recorded as `floor - 1`, which is unrepresentable in `u64` when the floor is `0`.

#### Multiple versions of the same contract

An implementation upgrade is a **new entry**, not an edit: same `address`, higher `version`, and `started_at_block` set to the block the new implementation took effect. The old entry stays. `bridge_contracts` keys on `(bridge_id, chain_id, address, version)`, and events are decoded against whichever version was in force at the log's block.

Since the floor is the *minimum* across versions, adding a later version never raises it and never orphans history the previous version covered.

If `interchain_indexer_amb_logs_dropped_wrong_version_total` is non-zero, a version boundary disagrees with the chain: real events are being discarded. Nothing else reports this — the blocks were scanned, so no failure row exists.

#### xDai: `version` is the proxy's own counter, and `started_at_block` is an epoch floor

For `type: "xdai"`, `version` is the value `EternalStorageProxy.version()` returns on the configured proxy, written exactly as the chain reports it. That counter **restarts at 1 for every deployment**, so it is only meaningful together with the chain id: the Ethereum Foreign proxy reports 9/10 and the Gnosis Home proxy 6/7, while the Sepolia Foreign proxy reports 2 and the Chiado Home proxy 3. `interchain-indexer-logic/src/indexer/xdai/version.rs` therefore keys its grammar table on `(chain_id, side, version)`. A version number written under the wrong chain id is a hard startup error naming every registered deployment, not a silent selection of the other deployment's epoch floor and reserve asset. `getBridgeInterfacesVersion()` cannot be used instead — it returns `6.1.0` on all four proxies.

For the same bridge type, `started_at_block` is also an **identity epoch floor**, and the service refuses to start a window beneath its deployment's floor. Below the floor the same `topic0`s carry a source transaction hash in the `bytes32` field rather than a nonce, with no on-chain signal, so identities would be silently wrong. The floors are per deployment and live in `version.rs` beside the grammar; `.memory-bank/research/xdai-bridge-protocol-and-indexing-fit.md` and `…-testnet-deployment-fit.md` carry the on-chain evidence for each. Raising a window above its floor is legal and simply indexes less history; lowering it below is rejected.

#### OP interop: one bridge per dependency set, and `kind` replaces the ABI

For `type: "op_interop"` (OP Stack native interop, the Lagoon hardfork) one bridge covers one dependency set. Each chain has four contract entries: `kind: "cross_l2_inbox"` at `0x4200000000000000000000000000000000000022`, `kind: "l2_to_l2_messenger"` at `0x4200000000000000000000000000000000000023`, `kind: "superchain_eth_bridge"` at `0x4200000000000000000000000000000000000024` and `kind: "undelivered_message_exporter"` at `0x4200000000000000000000000000000000000030`. The address must be exactly that predeploy. `version` is this service's grammar revision, not an on-chain counter: `1` is `CrossL2Inbox` 1.1.0 / `L2ToL2CrossDomainMessenger` 2.1.0 / `SuperchainETHBridge` 2.0.0 / `UndeliveredMessageExporter`, and the older 1.0.2 / 1.3.1 / 1.0.1 deployed on the `interop-demo` devnets emit the same events. `started_at_block` is the chain's Lagoon activation block (all predeploys start there). Native ETH transfers sent through `SuperchainETHBridge` are derived from the message payload; the bridge's `SendETH` / `RelayETH` events are only cross-checks and never create or change a transfer. `abi` is not used: the events are pinned in code. A wrong `kind`, address or `version` is a startup error. Messages to or from a chain that is not configured for the bridge are skipped. Use one RPC backend (or a consistently wired pool) per chain, because nodes can disagree about the confirmed head. The RPC must return `blockTimestamp` on every log of `eth_getLogs`: the indexer takes no log data from block headers, so a log without it fails its block, which goes to the failure ledger and is retried, and nothing of that chain is indexed until the RPC is changed.

The indexer confirms a block at the `safe` tag, fixed in code: it reads only up to `safe`, so indexed data lags the chain by minutes. `safe` is cross-chain validated only when the RPC's op-node runs as a Light CL following op-supernode, which Lagoon requires of every op-node; on any other RPC neither `safe` nor `finalized` can be trusted. See [`config/op-interop/ENVs.md`](config/op-interop/ENVs.md) for ready-made configurations. Above `safe`, an optimistic overlay, always on, reads up to `latest` and shows those messages at once as provisional: a relayed message is `MESSAGE_STATUS_PENDING_FINALITY` until both legs are confirmed, a message whose source block was replaced is `MESSAGE_STATUS_INVALIDATED`, and `extra.op_interop` gives each leg's `safety` (`provisional`, `confirmed`, `retracted`). The overlay notices, usually within seconds, when a block it has read is replaced, and corrects the messages; a `retracted` leg can become `provisional` again when a fork comes back. `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__DETECT_UNSAFE_REORGS=false` turns this off. A provisional message is never counted in stats. A `completed` message can still move back until both its legs are at or below `finalized`, and stats count it only then. For this the indexer reads every block a second time when `finalized` passes it, so the RPC must also serve the `finalized` tag, `eth_getBlockByNumber` by number, `eth_getLogs` by `blockHash` and JSON-RPC batches of two requests (the overlay uses such batches too, unless `DETECT_UNSAFE_REORGS` is `false`); a chain with no `finalized` block cannot start for the first time. A message with no relay once the destination's final block time passes its relay deadline (`extra.op_interop.expiry_deadline`: the send time plus `expiry_window_secs`, 7 days by default), or once the source emits `MessageExpired`, is `MESSAGE_STATUS_EXPIRED`: terminal and never counted. The frontend must handle all three statuses.

**Rolling back to a release without OP interop.** The down migration of `m20261115_011222_add_op_interop_indexer` drops only `op_interop_events`. PostgreSQL cannot remove enum values, so `op_interop` bridges and their messages stay, and an older binary cannot decode them: loading the bridges fails, so `GetBridges` fails for every bridge, and OP messages carry statuses it does not know. After the down migration and before starting the older binary, delete the OP rows:

```sql
DELETE FROM pending_messages    WHERE bridge_id IN (SELECT id FROM bridges WHERE type = 'op_interop');
DELETE FROM indexer_failures    WHERE bridge_id IN (SELECT id FROM bridges WHERE type = 'op_interop');
DELETE FROM indexer_checkpoints WHERE bridge_id IN (SELECT id FROM bridges WHERE type = 'op_interop');
DELETE FROM bridge_contracts    WHERE bridge_id IN (SELECT id FROM bridges WHERE type = 'op_interop');
DELETE FROM crosschain_messages WHERE bridge_id IN (SELECT id FROM bridges WHERE type = 'op_interop'); -- cascades to crosschain_transfers
DELETE FROM bridges             WHERE type = 'op_interop'; -- cascades to the per-bridge stats rows
```

Rolling forward again re-indexes OP from its configured start, because the checkpoints are gone with the rows.

#### Changing `started_at_block` on a live deployment

Both directions are supported; neither deletes anything already indexed.

**Raising it.** Catch-up stops higher, and the stored floor is raised at startup. Blocks already indexed below the new floor stay in the database and are still served by the message APIs — they simply stop counting toward `catchup_blocks_remaining` and `catchup_progress_percent`, so reported progress can jump.

`catchup_complete` in `GET /api/v1/status/indexing` does **not** follow that jump on its own. It is `catchup_progress_percent == 100.0 && failed_blocks == 0`, and the failure ledger is not scoped by the floor: an unresolved hole recorded below the new floor keeps the pair reporting `catchup_complete: false` until the retry pass drains it.

**Lowering it.** The newly opened range *is* scanned. Catch-up walks downward from `catchup_max_cursor` to the configured floor, and a previously completed catch-up left that cursor at `old_floor - 1`, so the scan resumes exactly at the boundary and continues to the new floor. Nothing above the old floor is re-fetched.

The stored floor needs separate handling, because the cursor-maintenance writer can only ever raise it. A startup pass compares the configured floor against the stored `catchup_min_cursor` and lowers the stored value whenever configuration sits below it — so the two are back in agreement on the first restart after any floor change, however the change was expressed: editing `started_at_block` on an existing entry, or adding a new contract entry whose value is lower.

If that write fails, startup continues with a `warn` and the next restart re-applies it — the pass enforces the agreement every time rather than detecting a one-off transition. Until then **the scan is correct and only the reported progress under-states the remaining work**, because the scan takes its floor from config while the report reads the stored one.

Restoring a floor you previously raised is not symmetric with never having raised it: the range between the two floors is rescanned, and already-indexed rows in it are re-derived rather than duplicated. Raising a floor to skip history and then lowering it back is therefore safe but not free — plan floor changes as deliberate rescans.

### `clusters.json`

Optional. Defines **clusters**: named presets of the Read API filter fields
`home_chain_id`, `counterparty_chain_ids`, `bridge_ids` and
`include_unindexed_chains`. The cluster routes under
`/api/v1/clusters/{cluster_id}/…` apply a cluster's preset to the corresponding
Read API endpoint (the route behavior is documented in a later section). The
file is a JSON array; each entry is one cluster:

| Field        | Description |
| ------------ | ----------- |
| `id`         | Required. The cluster's name: the `{cluster_id}` URL path segment and the env-override key. |
| `home_chain_id` | Optional. Same meaning as the query param of the same name. |
| `counterparty_chain_ids` | Optional list of chain ids. Same meaning as the query param of the same name. |
| `bridge_ids` | Optional list of bridge ids. Same meaning as the query param of the same name. |
| `include_unindexed_chains` | Optional, default `false`. Same meaning as the query param of the same name. |

An omitted or `null` list means no restriction; an explicit `[]` is rejected.
An empty cluster (`{"id": "all"}`) is valid and means everything the indexed
bridges fully observe.

**Cluster ids** consist of lowercase letters and digits in groups separated by a
single `_` or `-` (`gnosis`, `eth-gno`), and must not be an integer. Ids are URL
path segments, so they are case-sensitive in URLs.

**Startup validation.** Clusters are loaded and validated at startup, before the
stats backfill and before any database seeding. Any of the following fails
startup with an error that names the cluster:

- an unknown field or a wrongly typed value;
- an invalid or duplicate `id`;
- an empty `counterparty_chain_ids` or `bridge_ids` list;
- a `bridge_ids` entry that is not in the bridges config (disabled bridges
  count as configured);
- a chain of the cluster (`home_chain_id` or `counterparty_chain_ids`) that none
  of its in-scope bridges indexes while `include_unindexed_chains` is `false`.
  In-scope bridges are the cluster's `bridge_ids`, or every configured bridge
  when `bridge_ids` is unset. Such a cluster could only return empty results.
  The check is skipped when no bridge is configured at all and the cluster has
  no `bridge_ids`.

Each configured cluster is logged at startup (`cluster configured`). Cluster
configuration is read once at startup; there is no runtime reload.

Example:

```json
[
  { "id": "gnosis", "home_chain_id": 100, "bridge_ids": [1] },
  { "id": "all" }
]
```

### Overriding `chains.json` / `bridges.json` / `clusters.json` via environment

At startup, environment variables under three dedicated prefixes are deep-merged
into the JSON read from the config files, **before** validation. Env always wins
over the file. Both single-field overrides and whole new entries (a new chain,
bridge, cluster, RPC provider, or contract version) are supported. With no such
vars set, behavior is unchanged.

Note the single underscore after `INTERCHAIN_INDEXER` — these prefixes are
separate from the main `INTERCHAIN_INDEXER__*` settings:

- `INTERCHAIN_INDEXER_CHAINS…` patches the chains config
- `INTERCHAIN_INDEXER_BRIDGES…` patches the bridges config
- `INTERCHAIN_INDEXER_CLUSTERS…` patches the clusters config (works without a file)

**Path grammar** (segments are separated by `__` and are case-insensitive):

```text
<PREFIX>                                  = whole-config array patch (value must be a JSON array)
<PREFIX>__<ID>                            = one entry (value: JSON object fragment)
<PREFIX>__<ID>__<FIELD>[__<FIELD>…]       = one field (value: scalar or JSON fragment)
```

**Array addressing** — arrays are addressed by id key(s), aligned with the DB
uniqueness keys, so entries that merge together are exactly the entries that
upsert to the same DB row:

| JSON location | Key | Env key segments |
|---|---|---|
| chains top-level array | `chain_id` | `INTERCHAIN_INDEXER_CHAINS__<CHAIN_ID>` |
| bridges top-level array | `bridge_id` | `INTERCHAIN_INDEXER_BRIDGES__<BRIDGE_ID>` |
| clusters top-level array | `id` | `INTERCHAIN_INDEXER_CLUSTERS__<ID>` |
| `bridges[].contracts` | `(chain_id, address, version)` | `…__CONTRACTS__<CHAIN_ID>__<ADDRESS>__<VERSION>` |
| `chains[].rpcs` | provider name (map key) | `…__RPCS__<PROVIDER_NAME>` |

Matching is exact: numbers numerically, strings (addresses) case-insensitively.
No match appends a new element with the key fields injected; more than one match
fails startup.

**Values** are parsed as JSON first, falling back to a plain string. So `true`,
`123`, `null`, `{…}`, `[…]` are JSON; `Polygon`, URLs, and `0x…` hex stay
strings. A *literal string* that happens to be valid JSON needs JSON-string
quoting: `NAME='"123"'` sets the string `123`. Beware zero-padded numbers:
`VERSION_FIELD=06` is not valid JSON, becomes the string `"06"`, and fails the
typed parse for numeric fields.

**Merge semantics:**

- Patches apply shallow-first: an entry fragment lands before deeper
  field-level vars, so the more specific var always wins.
- Objects deep-merge recursively; `null` **replaces** a field value but never
  removes the key (`"api_url": null` stays in the JSON).
- `null` for a whole entry (`…_CHAINS__137=null`) is an error — deletion via
  env is not supported.
- A nested whole-array value (`…__RPCS='[…]'`, `…__CONTRACTS='[…]'`) **replaces**
  the array wholesale (escape hatch).
- The bare prefix takes a JSON array; each element must contain the id field
  and is upserted (merged into the matching entry, or appended).
- Missing intermediate containers are created on demand, so a brand-new entry
  can be built entirely from field-level vars.
- Id fields inside an entry fragment (or a direct id-field var like
  `…__137__CHAIN_ID=…`) must match the key the entry is addressed by, or be
  omitted — a conflicting value fails startup instead of silently retargeting
  the entry. Entry values must be JSON objects.
- The merged result goes through the same strict validation as the files —
  unknown fields, missing required fields, or type mismatches fail startup.
  Every applied override is logged at startup (`applied config env override`);
  when an override **replaces an existing value**, an additional info line
  identifies the replaced path (`config env override replaced an existing
  value`). Raw config values are never logged at info level — RPC URLs may
  embed API keys; the old/new values are available at debug level.

**Examples:**

```bash
# Disable bridge 1
INTERCHAIN_INDEXER_BRIDGES__1__ENABLED=false

# Null out an optional field (key is kept, value becomes null)
INTERCHAIN_INDEXER_BRIDGES__1__API_URL=null

# Add a new chain field-by-field
INTERCHAIN_INDEXER_CHAINS__137__NAME=Polygon
INTERCHAIN_INDEXER_CHAINS__137__ICON=https://example.com/polygon.svg
INTERCHAIN_INDEXER_CHAINS__137__RPCS__MYNODE__URL=https://my.polygon.node

# …or as one JSON fragment (chain_id is injected from the path)
INTERCHAIN_INDEXER_CHAINS__137='{"name":"Polygon","icon":"https://example.com/polygon.svg","rpcs":[{"mynode":{"url":"https://my.polygon.node"}}]}'

# Tune an existing RPC provider / add a new one
INTERCHAIN_INDEXER_CHAINS__1__RPCS__DRPC__MAX_RPS=5
INTERCHAIN_INDEXER_CHAINS__1__RPCS__MYNODE='{"url":"https://my.eth.node","max_rps":2}'

# Tune an existing contract by (chain_id, address, version)…
INTERCHAIN_INDEXER_BRIDGES__1__CONTRACTS__100__0xf6A78083ca3e2a662D6dd1703c939c8aCE2e268d__6__STARTED_AT_BLOCK=18588922

# …or add a new contract *version* for the same chain+address (appends a new entry)
INTERCHAIN_INDEXER_BRIDGES__1__CONTRACTS__100__0xf6A78083ca3e2a662D6dd1703c939c8aCE2e268d__8__STARTED_AT_BLOCK=19000000

# Define a cluster with no clusters.json at all
INTERCHAIN_INDEXER_CLUSTERS__GNOSIS__HOME_CHAIN_ID=100
INTERCHAIN_INDEXER_CLUSTERS__GNOSIS__BRIDGE_IDS='[1,3]'   # lists are JSON arrays, not CSV
# Ids containing `-`: a shell cannot export INTERCHAIN_INDEXER_CLUSTERS__ETH-GNO__…
# (Kubernetes can). Use the bare-prefix JSON array form instead:
INTERCHAIN_INDEXER_CLUSTERS='[{"id":"eth-gno","counterparty_chain_ids":[1,100]}]'
```

### RPC provider API keys

An `rpcs` entry's `api_key` object (see `#### rpcs` above) declares only the
*shape* of a provider credential — `location`, `param_name`, optional `prefix`,
optional `value_env` — never the value. The secret always comes from the
environment, so it cannot end up committed to a config file even by accident:

- **Derived variable** (default): `INTERCHAIN_INDEXER_RPC_API_KEY__<CHAIN_ID>__<PROVIDER>`,
  where `<PROVIDER>` is the provider's map key, uppercased, with every
  character outside `[A-Z0-9_]` replaced by `_`.
- **Explicit override**: set `value_env` to name a different variable instead.

Exactly one variable is consulted per provider — the derived name, or
`value_env` when set. There is no fallback chain: a typo in `value_env` fails
startup rather than silently reading some other variable. A missing or empty
(including whitespace-only) value also fails startup, naming the chain, the
provider, and the exact variable that was checked.

Note the single underscore before `RPC_API_KEY` — like the `CHAINS`/`BRIDGES`
override prefixes above, this keeps the family outside the double-underscore
`INTERCHAIN_INDEXER__*` settings namespace.

#### Where each `location` puts the key

| `location` | `param_name` means | Key ends up in | `prefix` |
| ---------- | ------------------ | -------------- | -------- |
| `header`   | the header name | a request header; the URL is left byte-identical | supported |
| `query`    | the query parameter name | the request URL, as `?<param_name>=<key>` | rejected |
| `path`     | the placeholder name | the request URL, replacing `:<param_name>` | rejected |

In all three cases the credential applies to **every** request to that node,
including the pool's background health probes.

All examples below use chain `1`, so the derived variable is
`INTERCHAIN_INDEXER_RPC_API_KEY__1__<PROVIDER>`. Hostnames are placeholders —
check your provider's own documentation for which location it expects.

**`header`** — the preferred location. `prefix` covers the
`Authorization: Bearer <key>` convention; omit it and the header carries the bare
key (e.g. `param_name: "x-api-key"`).

```json
"rpcs": [
    { "drpc": { "url": "https://rpc.example.org/eth", "api_key": { "location": "header", "param_name": "Authorization", "prefix": "Bearer" } } }
]
```

```bash
INTERCHAIN_INDEXER_RPC_API_KEY__1__DRPC=sk-live-abc123
```

Requests go to `https://rpc.example.org/eth` — unchanged — carrying:

```text
Authorization: Bearer sk-live-abc123
```

**`query`** — the key is appended to the URL as a query parameter. Appending is
done through a URL parser, so an existing query string is extended with `&`
rather than overwritten, and the value is percent-encoded.

```json
"rpcs": [
    { "gateway": { "url": "https://rpc.example.org/eth", "api_key": { "location": "query", "param_name": "apikey" } } }
]
```

```bash
INTERCHAIN_INDEXER_RPC_API_KEY__1__GATEWAY=sk-live-abc123
```

Requests go to:

```text
https://rpc.example.org/eth?apikey=sk-live-abc123
```

**`path`** — the key is substituted into a `:<param_name>` placeholder that you
must put in `url` yourself. The placeholder name and `param_name` have to match;
if `url` contains no such placeholder the service **fails at startup** rather
than silently sending an unauthenticated request.

```json
"rpcs": [
    { "provider": { "url": "https://rpc.example.org/v1/:api_key/eth", "api_key": { "location": "path", "param_name": "api_key" } } }
]
```

```bash
INTERCHAIN_INDEXER_RPC_API_KEY__1__PROVIDER=sk-live-abc123
```

Requests go to:

```text
https://rpc.example.org/v1/sk-live-abc123/eth
```

Both URL-embedded locations put the secret in the request URL, which is why
`header` is preferred: a URL is rendered by code this service does not control
(notably `alloy-transport-http`'s own debug span), so a `query`/`path` key can
surface in logs if the log level is raised. Service-owned sinks — the failure
ledger in Postgres, indexer state served by the status API, and this service's
own RPC warnings — redact URLs before writing them.

## Cluster-Scoped Read API

A cluster is a named preset of `home_chain_id`, `counterparty_chain_ids`,
`bridge_ids` and `include_unindexed_chains`, configured as described in
[Configuration JSON Files](#configuration-json-files). Every cluster is served
under `/api/v1/clusters/{cluster_id}/…`, so a frontend selects its slice of the
data with the URL alone and does not repeat the filter set on each call.

### Routes

Each route is a legacy Read API route prefixed with
`/api/v1/clusters/{cluster_id}`; the 13 routes are:

- the six message and transfer lists: `interchain/messages`,
  `interchain/messages:byTx/{tx_hash}`, `interchain/messages:byAddress/{address}`,
  `interchain/transfers`, `interchain/transfers:byTx/{tx_hash}` and
  `interchain/transfers:byAddress/{address}`;
- `interchain/chains`, `interchain/bridges` and
  `interchain/messages/{message_id}` (optional `bridge_id`);
- `stats/chains`, `stats/chain/{chain_id}/bridged-tokens` and
  `stats/chain/{chain_id}/messages-paths/{sent,received}`.

They are served over HTTP and over gRPC (`InterchainClusterService` and
`InterchainClusterStatisticsService`). The request and response shapes are in
the Swagger.

### Semantics

A cluster route never returns rows outside the cluster:

- **Client `bridge_ids`**, on every route whose legacy twin has it, narrows the
  cluster's bridges: the request runs with the selected bridges the cluster
  contains, or with the selection as sent when the cluster sets no
  `bridge_ids`. A selection that shares no bridge with the cluster returns an
  empty response (see Caveats).
- **Message and transfer lists** are the legacy route called with the
  cluster's four fields, `bridge_ids` narrowed as above. The client's `src_chain_ids` / `dst_chain_ids`, `q`
  and paging work as on the legacy route; the direction filters narrow the
  cluster's rows by AND.
- **Chain directories** (`interchain/chains`, `stats/chains`) return the
  cluster's chain set intersected with the client's `chain_ids`. The chain set
  is `{home_chain_id} ∪ counterparty_chain_ids`, `counterparty_chain_ids` alone,
  or every chain when the cluster sets no `counterparty_chain_ids`. An empty
  intersection is an empty list, never "all chains". The rows are then
  restricted exactly as on the legacy route (the cluster's bridges, and the
  unindexed-chain gate).
- **Per-chain stats** (`bridged-tokens`, `messages-paths/{sent,received}`)
  derive the focal and peer chains from the cluster and the `{chain_id}` path
  segment:

  | home | counterparty `S` | path chain `X` | focal | peers |
  | ---- | ---------------- | -------------- | ----- | ----- |
  | none | none             | any            | `X`   | none  |
  | none | `S`              | `X` in `S`     | `X`   | `S`   |
  | `h`  | none             | `X` = `h`      | `h`   | none  |
  | `h`  | none             | `X` != `h`     | `X`   | `{h}` |
  | `h`  | `S`              | `X` = `h`      | `h`   | `S`   |
  | `h`  | `S`              | `X` in `S`, `X` != `h` | `X` | `{h}` |

  Any other path chain is outside the cluster and gives HTTP 400
  (`chain_id X is not in cluster <id>`).
- **Bridges** (`interchain/bridges`) lists the cluster's `bridge_ids`, or every
  bridge when the cluster sets none.
- **Message details** apply the cluster's filter inside the lookup. A message
  outside the cluster is a 404, the same as a missing one, and an id shared
  with a bridge outside the cluster resolves without `bridge_id`. An id shared
  by two bridges inside the cluster is still ambiguous (HTTP 400). The
  message's own transfers are returned unfiltered.

### Errors

An unknown `cluster_id` is HTTP 404 (gRPC `NotFound`) with the message
`cluster not found: <id>`. The cluster is resolved before any other validation
the handler does, so a malformed `page_token`, CSV, date or hex path value under
an unknown cluster is still this 404. A param the HTTP layer cannot parse into
its declared type (for example a non-integer `chain_id` or `page_size`) is
rejected with 400 first.

### Caveats

- The cluster fields `home_chain_id`, `counterparty_chain_ids` and
  `include_unindexed_chains` are not parameters of the cluster routes. If sent
  as query params they are silently ignored and the result stays within the
  cluster.
- `bridge_ids` is a client selection inside the cluster: the request runs with
  the selected bridges that the cluster contains (the selection as sent when the
  cluster sets no `bridge_ids`). Ids outside the cluster are ignored, and a
  selection with none inside returns an empty list, never all bridges.
- A `page_token` is not bound to a cluster. Do not carry a token across
  clusters, or between a cluster route and the legacy route.
- The counts of `stats/chains` are not cluster-scoped: each row's
  `unique_transfer_users_count` is the chain's global deduplicated count or,
  when the request's effective bridge set is non-empty, the sum of the
  per-bridge counts of those bridges, which can overcount an address seen
  through several of them.
- The `tokens` list of a `stats/chain/{chain_id}/bridged-tokens` row is not
  cluster-scoped. The rows and their transfer counts are; the list, as on the
  legacy route, holds the asset's tokens on every chain some configured bridge
  indexes (every chain when the cluster sets `include_unindexed_chains`).

## Envs

### Main Service Settings

[anchor]: <> (anchors.envs.start.service)

| Variable                                                                | Req&#x200B;uir&#x200B;ed | Description                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | Default value |
| ----------------------------------------------------------------------- | ------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------- |
| `INTERCHAIN_INDEXER__BRIDGES_CONFIG`                                    | true                     | e.g. `config/avalanche/bridges.json`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |               |
| `INTERCHAIN_INDEXER__CHAINS_CONFIG`                                     | true                     | e.g. `config/avalanche/chains.json`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |               |
| `INTERCHAIN_INDEXER__DATABASE__CONNECT__URL`                            | true                     | e.g. `postgres://postgres:postgres@database:5433/blockscout`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |               |
| `INTERCHAIN_INDEXER__DATABASE__CREATE_DATABASE`                         |                          | Create database on service startup                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | `false`       |
| `INTERCHAIN_INDEXER__DATABASE__RUN_MIGRATIONS`                          |                          | Run DB migrations on startup                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | `false`       |
| `INTERCHAIN_INDEXER__API__DEFAULT_PAGE_SIZE`                            |                          | Default page size for paginated endpoints (`/api/v1/interchain/messages` and `/api/v1/interchain/transfers`)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | `50`          |
| `INTERCHAIN_INDEXER__API__MAX_PAGE_SIZE`                                |                          | Maximum supported page size for paginated endpoints (configured via `page_size` query parameter)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | `100`         |
| `INTERCHAIN_INDEXER__TOKEN_INFO__BLOCKSCOUT_TOKEN_INFO__IGNORE_CHAINS`  |                          | The list of chain IDs to be ignored by token info service. Comma-separated list of identifiers without spaces (e.g. `42,1000`)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | ``            |
| `INTERCHAIN_INDEXER__TOKEN_INFO__BLOCKSCOUT_TOKEN_INFO__RETRY_INTERVAL` |                          | If the token icon is not found in the external token info service do not retry fetching it during this interval. Unit: `seconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | `3600`        |
| `INTERCHAIN_INDEXER__TOKEN_INFO__BLOCKSCOUT_TOKEN_INFO__URL`            |                          | External Blockscout token info service. E.g. `https://contracts-info-test.k8s-dev.blockscout.com`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | `null`        |
| `INTERCHAIN_INDEXER__TOKEN_INFO__ONCHAIN_RETRY_INTERVAL`                |                          | If the on-chain request for the token info was unsuccessful, do not retry fetching it during this interval. Unit: `seconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | `10`          |
| `INTERCHAIN_INDEXER__CHAIN_INFO__COOLDOWN_INTERVAL`                     |                          | If the chain name is unknown, do not retry DB query during this interval. Unit: `seconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | `60`          |
| `INTERCHAIN_INDEXER__BUFFER_SETTINGS__HOT_TTL`                          |                          |                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | `10`          |
| `INTERCHAIN_INDEXER__BUFFER_SETTINGS__MAINTENANCE_INTERVAL`             |                          |                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | `500`         |
| `INTERCHAIN_INDEXER__STATS__BACKFILL_ON_START`                          |                          | Recalculate the statistics tables for messages and transfers (`stats_messages`, `stats_messages_days`, `stats_asset_edges`) on service startup, before indexers and the API start. Required as the catch-up mechanism after any projection-invalidating migration — not only the original `m20260312_175120_add_stats_tables` — for example the bridge-qualified `m20260720_120000_add_read_filters_and_bridge_stats` rebuild, which clears the additive aggregates and resets the canonical `stats_processed` markers. Such a deployment MUST run once with this flag enabled and MUST block until backfill reaches idle before serving (see the maintenance runbook below). This option should normally be disabled for steady-state operation to reduce service startup time. | `false`       |
| `INTERCHAIN_INDEXER__STATS__CHAINS_RECALCULATION_PERIOD_SECS`           |                          | Interval in seconds between full recomputations of per-chain distinct user counters (from `crosschain_messages` / `crosschain_transfers`, any status). One worker rebuilds both `stats_chains` (globally deduplicated) and `stats_chains_by_bridge` (per-bridge, backing the `bridge_ids` filter on `/api/v1/stats/chains`) atomically, in the same transaction. Only chains/bridge-chain cells with at least one counted user address keep a row; stale rows are deleted from both tables. Set to `0` to disable the background task.                                                                                                                                                                                                                                           | `3600`        |
| `INTERCHAIN_INDEXER__STATS__INCLUDE_ZERO_CHAINS`                        |                          | When `true`, stats endpoints (`/api/v1/stats/chains` and `/api/v1/stats/chain/{chain_id}/messages-paths/*`) include known chains from `chains` even when the aggregated stats row is missing or has a zero value. For message paths with `counterparty_chain_ids`, zero rows are still returned for the explicitly requested counterparties that exist in `chains`, and no other counterparties are added. Disable it to return only chains with positive aggregated stats.                                                                                                                                                                                                                                                                                                      | `true`        |
| `INTERCHAIN_INDEXER__WRITE_API__KEYS_SHA256__<KEY_NAME>`                |                          | SHA-256 digest (64 hex characters, either case) of a write API key, **not the key itself**. One variable per key. `<KEY_NAME>` (lowercased by the env loader) is recorded as the actor in the `write_api_audit_log` audit table. Generate a key and this variable with `just write-api-key <name>` (or hash an existing key with `just write-api-key-digest <name>`) instead of hashing by hand. With no key configured every write method rejects all requests (401). Set **only** this per-key form: a value assigned to `INTERCHAIN_INDEXER__WRITE_API__KEYS_SHA256` itself fails startup, and the error prints that value. See `.memory-bank/runbooks/write-api.md`.                                                                                                         | `null`        |
| `INTERCHAIN_INDEXER__CLUSTERS_CONFIG`                                   |                          | Optional path to a JSON array of cluster presets (see "Configuration JSON Files" → `clusters.json`). When unset, clusters come only from `INTERCHAIN_INDEXER_CLUSTERS*` env vars; with neither, no cluster is configured. e.g. `config/clusters.json`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | `null`        |
| `INTERCHAIN_INDEXER__INDEXER_LIFECYCLE__DB_MAX_CONNECTIONS_PER_BRIDGE`  |                          | Pool size of one bridge's indexer instance, at least 1. Every enabled bridge adds up to this number plus 1 connections on top of the main pool; keep the total below the `max_connections` of Postgres. The service must connect to Postgres directly, not through a transaction-mode pooler such as PgBouncer.                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | `4`           |
| `INTERCHAIN_INDEXER__INDEXER_LIFECYCLE__DRAIN_TIMEOUT_SECS`             |                          | Budget of a graceful indexer stop: the units in progress finish and the message buffer is written out. After it the instance is stopped by force. The orchestrator's grace period has to exceed this value plus `FENCE_TIMEOUT_SECS`. Unit: `seconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | `15`          |
| `INTERCHAIN_INDEXER__INDEXER_LIFECYCLE__FENCE_TIMEOUT_SECS`             |                          | Budget of ending the database sessions of a stopped indexer instance, at least 1. The orchestrator's grace period has to exceed `DRAIN_TIMEOUT_SECS` plus this value. Unit: `seconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | `5`           |

[anchor]: <> (anchors.envs.end.service)

### Avalanche Indexer Settings

[anchor]: <> (anchors.envs.start.avalanche)

| Variable                                                                             | Req&#x200B;uir&#x200B;ed | Description                                                                                                                                                                                                                                                                                                                                                                             | Default value |
| ------------------------------------------------------------------------------------ | ------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------- |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__BATCH_SIZE`                                  |                          | Number of blocks scanned per log request.                                                                                                                                                                                                                                                                                                                                               | `1000`        |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__PULL_INTERVAL_MS`                            |                          | Duration between pulling contract events. Unit: `milliseconds`                                                                                                                                                                                                                                                                                                                          | `500`         |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__RECEIPT_CONCURRENCY`                         |                          | Maximum concurrent receipt and block fetches per Avalanche batch. Does not set throughput — that is bounded by the node's `max_rps`; excess concurrency only parks futures against the limiter.                                                                                                                                                                                         | `25`          |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__DATA_API_CLIENT_SETTINGS__NETWORK`           |                          | Avalanche Data API network. One of `mainnet`, `fuji`, `testnet`.                                                                                                                                                                                                                                                                                                                        | `Mainnet`     |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__DATA_API_CLIENT_SETTINGS__API_KEY`           |                          | API key for Avalanche Data API (`x-glacier-api-key` header). Optional.                                                                                                                                                                                                                                                                                                                  | `null`        |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__FAILURE_RETRY__BACKOFF_BASE`                 |                          | Base delay used for initial due calculation and between complete retry sweeps. An active sweep continues across ticks without this delay. Unit: `seconds`                                                                                                                                                                                                                               | `30`          |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__FAILURE_RETRY__BACKOFF_CAP`                  |                          | Ceiling of the capped exponential backoff between wholly unsuccessful sweeps. This makes singleton retry forever affordable. Unit: `seconds`                                                                                                                                                                                                                                           | `3600`        |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__FAILURE_RETRY__ENABLED`                      |                          | Kill switch for the failed-range replay pass. Recording failed ranges still happens when `false`; only replay of already-recorded ranges is paused.                                                                                                                                                                                                                                     | `true`        |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__FAILURE_RETRY__MAX_CHUNKS_PER_PASS`          |                          | Maximum number of adaptively sized chunks emitted per retry tick, across all ready intervals and chains. Each chunk is at most `batch_size` blocks; the bridge-wide budget bounds replay RPC load.                                                                                                                                                                                       | `8`           |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__FAILURE_RETRY__RECORD_RETRY_ATTEMPTS`        |                          | Number of attempts to persist a failed range to `indexer_failures` before the indexer gives up and stops (enters a failed state).                                                                                                                                                                                                                                                       | `3`           |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__FAILURE_RETRY__RECORD_RETRY_INITIAL_BACKOFF` |                          | Initial delay before retrying a failed `indexer_failures` write; doubles on each subsequent retry. Unit: `milliseconds`                                                                                                                                                                                                                                                                 | `200`         |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__FAILURE_RETRY__SCAN_INTERVAL`                |                          | How often the retry tick reads the full open-ledger snapshot. Unit: `seconds`                                                                                                                                                                                                                                                                                                            | `60`          |
| `INTERCHAIN_INDEXER__AVALANCHE_INDEXER__FAILURE_RETRY__SPLIT_AFTER_ATTEMPTS`         |                          | Initial ledger record plus wholly unsuccessful replay sweeps required before request width starts halving. Width changes only after a complete sweep, never between its chunks.                                                                                                                                                                                                         | `3`           |

[anchor]: <> (anchors.envs.end.avalanche)

### AMB Indexer Settings

[anchor]: <> (anchors.envs.start.amb)

| Variable                                                                       | Req&#x200B;uir&#x200B;ed | Description                                                                                                                                                                                                                                                                                                                                                                             | Default value |
| ------------------------------------------------------------------------------ | ------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------- |
| `INTERCHAIN_INDEXER__AMB_INDEXER__BATCH_SIZE`                                  |                          | Number of blocks scanned per log request.                                                                                                                                                                                                                                                                                                                                               | `1000`        |
| `INTERCHAIN_INDEXER__AMB_INDEXER__PULL_INTERVAL_MS`                            |                          | Duration between pulling contract events. Unit: `milliseconds`                                                                                                                                                                                                                                                                                                                          | `500`         |
| `INTERCHAIN_INDEXER__AMB_INDEXER__RECEIPT_CONCURRENCY`                         |                          | Maximum concurrent receipt and block fetches per AMB batch.                                                                                                                                                                                                                                                                                                                             | `25`          |
| `INTERCHAIN_INDEXER__AMB_INDEXER__CLOCK_SKEW_TOLERANCE`                        |                          | Tolerance for a destination execution preceding its source request before flagging an AMB `messageId` collision. Unit: `seconds`                                                                                                                                                                                                                                                        | `300`         |
| `INTERCHAIN_INDEXER__AMB_INDEXER__FAILURE_RETRY__BACKOFF_BASE`                 |                          | Base delay used for initial due calculation and between complete retry sweeps. An active sweep continues across ticks without this delay. Unit: `seconds`                                                                                                                                                                                                                               | `30`          |
| `INTERCHAIN_INDEXER__AMB_INDEXER__FAILURE_RETRY__BACKOFF_CAP`                  |                          | Ceiling of the capped exponential backoff between wholly unsuccessful sweeps. This makes singleton retry forever affordable. Unit: `seconds`                                                                                                                                                                                                                                            | `3600`        |
| `INTERCHAIN_INDEXER__AMB_INDEXER__FAILURE_RETRY__ENABLED`                      |                          | Kill switch for the failed-range replay pass. Recording failed ranges still happens when `false`; only replay of already-recorded ranges is paused.                                                                                                                                                                                                                                     | `true`        |
| `INTERCHAIN_INDEXER__AMB_INDEXER__FAILURE_RETRY__MAX_CHUNKS_PER_PASS`          |                          | Maximum number of adaptively sized chunks emitted per retry tick, across all ready intervals and chains. Each chunk is at most `batch_size` blocks; the bridge-wide budget bounds replay RPC load.                                                                                                                                                                                      | `8`           |
| `INTERCHAIN_INDEXER__AMB_INDEXER__FAILURE_RETRY__RECORD_RETRY_ATTEMPTS`        |                          | Number of attempts to persist a failed range to `indexer_failures` before the indexer gives up and stops (enters a failed state).                                                                                                                                                                                                                                                       | `3`           |
| `INTERCHAIN_INDEXER__AMB_INDEXER__FAILURE_RETRY__RECORD_RETRY_INITIAL_BACKOFF` |                          | Initial delay before retrying a failed `indexer_failures` write; doubles on each subsequent retry. Unit: `milliseconds`                                                                                                                                                                                                                                                                 | `200`         |
| `INTERCHAIN_INDEXER__AMB_INDEXER__FAILURE_RETRY__SCAN_INTERVAL`                |                          | How often the retry tick reads the full open-ledger snapshot. Unit: `seconds`                                                                                                                                                                                                                                                                                                           | `60`          |
| `INTERCHAIN_INDEXER__AMB_INDEXER__FAILURE_RETRY__SPLIT_AFTER_ATTEMPTS`         |                          | Initial ledger record plus wholly unsuccessful replay sweeps required before request width starts halving. Width changes only after a complete sweep, never between its chunks.                                                                                                                                                                                                         | `3`           |

[anchor]: <> (anchors.envs.end.amb)

### xDai Indexer Settings

[anchor]: <> (anchors.envs.start.xdai)

| Variable                                                                             | Req&#x200B;uir&#x200B;ed | Description                                                                                                                                                                                                                                                                                                                                                                             | Default value |
| ------------------------------------------------------------------------------------ | ------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------- |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__BATCH_SIZE`                                  |                          | Number of blocks scanned per log request.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | `500`        |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__PULL_INTERVAL_MS`                            |                          | Duration between pulling xDai bridge events. Unit: `milliseconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | `500`         |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__RECEIPT_CONCURRENCY`                         |                          | Maximum concurrent receipt and block fetches per xDai batch.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | `25`          |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__FAILURE_RETRY__BACKOFF_BASE`                 |                          | Base delay of the capped exponential backoff between replay attempts for a recorded failed block range. Unit: `seconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | `30`          |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__FAILURE_RETRY__BACKOFF_CAP`                  |                          | Ceiling of the capped exponential backoff between replay attempts. This is the knob that makes retrying a permanently unrecoverable interval forever affordable. Unit: `seconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | `3600`        |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__FAILURE_RETRY__ENABLED`                      |                          | Kill switch for the failed-range replay pass. Recording failed ranges still happens when `false`; only replay of already-recorded ranges is paused.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | `true`        |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__FAILURE_RETRY__MAX_CHUNKS_PER_PASS`          |                          | Maximum number of `batch_size`-sized chunks replayed per retry tick, across all due failed ranges on every chain of the bridge. The pass runs as a sibling future of the per-chain handlers, so it no longer holds up the catch-up and realtime scans; the budget now bounds replay RPC load per pass against the same rate-limited endpoints. Keeping it low only starves the backlog.                                                                                                                                                                                                                                                                                                                                                                                          | `8`           |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__FAILURE_RETRY__RECORD_RETRY_ATTEMPTS`        |                          | Number of attempts to persist a failed range to `indexer_failures` before the indexer gives up and stops (enters a failed state).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | `3`           |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__FAILURE_RETRY__RECORD_RETRY_INITIAL_BACKOFF` |                          | Initial delay before retrying a failed `indexer_failures` write; doubles on each subsequent retry. Unit: `milliseconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | `200`         |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__FAILURE_RETRY__SCAN_INTERVAL`                |                          | How often the retry pass scans recorded failed ranges for ones that are due for another replay attempt. Unit: `seconds`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | `60`          |
| `INTERCHAIN_INDEXER__XDAI_INDEXER__FAILURE_RETRY__SPLIT_AFTER_ATTEMPTS`         |                          | Initial ledger record plus wholly unsuccessful replay sweeps required before request width starts halving. Width changes only after a complete sweep, never between its chunks.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | `3`           |

[anchor]: <> (anchors.envs.end.xdai)

### OP Interop Indexer Settings

[anchor]: <> (anchors.envs.start.op_interop)

| Variable                                                                              | Req&#x200B;uir&#x200B;ed | Description                                                                                                                                                                                                            | Default value |
| ------------------------------------------------------------------------------------- | ------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------- |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__BATCH_SIZE`                                  |                          | Number of blocks scanned per log request.                                                                                                                                                                              | `500`         |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__DETECT_UNSAFE_REORGS`                        |                          | Notice a replaced block above `safe`, usually within seconds, read the replaced heights again and correct their messages. When `false`, they are corrected only when `safe` passes them.                               | `true`        |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__FAILURE_RETRY__BACKOFF_BASE`                 |                          | Base delay used for initial due calculation and between complete retry sweeps. An active sweep continues across ticks without this delay. Unit: `seconds`                                                              | `30`          |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__FAILURE_RETRY__BACKOFF_CAP`                  |                          | Ceiling of the capped exponential backoff between wholly unsuccessful sweeps. This makes singleton retry forever affordable. Unit: `seconds`                                                                           | `3600`        |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__FAILURE_RETRY__ENABLED`                      |                          | Kill switch for the failed-range replay pass. Recording failed ranges still happens when `false`; only replay of already-recorded ranges is paused.                                                                    | `true`        |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__FAILURE_RETRY__MAX_CHUNKS_PER_PASS`          |                          | Maximum number of adaptively sized chunks emitted per retry tick, across all ready intervals and chains. Each chunk is at most `batch_size` blocks; the bridge-wide budget bounds replay RPC load.                     | `8`           |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__FAILURE_RETRY__RECORD_RETRY_ATTEMPTS`        |                          | Number of attempts to persist a failed range to `indexer_failures` before the indexer gives up and stops (enters a failed state).                                                                                      | `3`           |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__FAILURE_RETRY__RECORD_RETRY_INITIAL_BACKOFF` |                          | Initial delay before retrying a failed `indexer_failures` write; doubles on each subsequent retry. Unit: `milliseconds`                                                                                                | `200`         |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__FAILURE_RETRY__SCAN_INTERVAL`                |                          | How often the retry tick reads the full open-ledger snapshot. Unit: `seconds`                                                                                                                                          | `60`          |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__FAILURE_RETRY__SPLIT_AFTER_ATTEMPTS`         |                          | Initial ledger record plus wholly unsuccessful replay sweeps required before request width starts halving. Width changes only after a complete sweep, never between its chunks.                                        | `3`           |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__PULL_INTERVAL_MS`                            |                          | Duration between log requests, for both realtime polling and historical catch-up; also the tick of the optimistic overlay and of the expiry job. Unit: `milliseconds`                                                                                                                 | `1000`        |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__EXPIRY_CHECK_INTERVAL_SECS`                  |                          | The expiry job's slow cadence: how long it reuses the destination's confirmed-frontier block time, its backoff after a failed step, and how far it pushes back a message that cannot expire yet. The job itself ticks every `PULL_INTERVAL_MS`. Unit: `seconds`                                                                                                                                 | `60`          |
| `INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__EXPIRY_WINDOW_SECS`                          |                          | The protocol's relay window after a send. A message with no valid relay by its send block time plus this window becomes `expired`; read at ingestion, so a change applies to messages read afterwards; the expiry job schedules by the current value, so after a change it checks earlier (lowered) or expires later by the increase (raised). Unit: `seconds` | `604800`      |

[anchor]: <> (anchors.envs.end.op_interop)

### Metrics Settings (Prometheus-compatible)

[anchor]: <> (anchors.envs.start.metrics)

| Variable                               | Req&#x200B;uir&#x200B;ed | Description | Default value  |
| -------------------------------------- | ------------------------ | ----------- | -------------- |
| `INTERCHAIN_INDEXER__METRICS__ENABLED` |                          | Enable the metrics server | `false`        |
| `INTERCHAIN_INDEXER__METRICS__ADDR`    |                          | Address for the metrics listener | `0.0.0.0:6060` |
| `INTERCHAIN_INDEXER__METRICS__ROUTE`   |                          | HTTP path for metrics scraping | `/metrics`     |

[anchor]: <> (anchors.envs.end.metrics)

Expose the metrics port (default `6060`) when running in Docker (see docker-compose.yml) and scrape `{addr}{route}`.

### Auxiliary Settings

<details><summary>Server settings</summary>
<p>

[anchor]: <> (anchors.envs.start.server)

| Variable                                                           | Req&#x200B;uir&#x200B;ed | Description | Default value                            |
| ------------------------------------------------------------------ | ------------------------ | ----------- | ---------------------------------------- |
| `INTERCHAIN_INDEXER__SERVER__GRPC__ADDR`                           |                          |             | `0.0.0.0:8051`                           |
| `INTERCHAIN_INDEXER__SERVER__GRPC__ENABLED`                        |                          |             | `false`                                  |
| `INTERCHAIN_INDEXER__SERVER__HTTP__ADDR`                           |                          |             | `0.0.0.0:8050`                           |
| `INTERCHAIN_INDEXER__SERVER__HTTP__BASE_PATH`                      |                          |             | `null`                                   |
| `INTERCHAIN_INDEXER__SERVER__HTTP__CORS__ALLOWED_CREDENTIALS`      |                          |             | `true`                                   |
| `INTERCHAIN_INDEXER__SERVER__HTTP__CORS__ALLOWED_METHODS`          |                          |             | `PUT, GET, POST, OPTIONS, DELETE, PATCH` |
| `INTERCHAIN_INDEXER__SERVER__HTTP__CORS__ALLOWED_ORIGIN`           |                          |             | ``                                       |
| `INTERCHAIN_INDEXER__SERVER__HTTP__CORS__BLOCK_ON_ORIGIN_MISMATCH` |                          |             | `false`                                  |
| `INTERCHAIN_INDEXER__SERVER__HTTP__CORS__ENABLED`                  |                          |             | `false`                                  |
| `INTERCHAIN_INDEXER__SERVER__HTTP__CORS__MAX_AGE`                  |                          |             | `3600`                                   |
| `INTERCHAIN_INDEXER__SERVER__HTTP__CORS__SEND_WILDCARD`            |                          |             | `false`                                  |
| `INTERCHAIN_INDEXER__SERVER__HTTP__ENABLED`                        |                          |             | `true`                                   |
| `INTERCHAIN_INDEXER__SERVER__HTTP__MAX_BODY_SIZE`                  |                          |             | `2097152`                                |

[anchor]: <> (anchors.envs.end.server)

</p>
</details>

<details><summary>Tracing settings</summary>
<p>

[anchor]: <> (anchors.envs.start.tracing)

| Variable                                     | Req&#x200B;uir&#x200B;ed | Description | Default value    |
| -------------------------------------------- | ------------------------ | ----------- | ---------------- |
| `INTERCHAIN_INDEXER__JAEGER__AGENT_ENDPOINT` |                          |             | `127.0.0.1:6831` |
| `INTERCHAIN_INDEXER__JAEGER__ENABLED`        |                          |             | `false`          |
| `INTERCHAIN_INDEXER__TRACING__ENABLED`       |                          |             | `true`           |
| `INTERCHAIN_INDEXER__TRACING__FORMAT`        |                          |             | `default`        |

[anchor]: <> (anchors.envs.end.tracing)

</p>
</details>

## Stats projection maintenance rebuilds

The additive stats aggregates (`stats_messages`, `stats_messages_days`,
`stats_asset_edges`) are projected incrementally from canonical
`crosschain_messages` / `crosschain_transfers` rows and guarded by the
`stats_processed` markers. Some migrations are **projection-invalidating**: they
clear these aggregates and reset the markers so the projections can be rebuilt
in a new shape. The bridge-qualified stats migration
(`m20260720_120000_add_read_filters_and_bridge_stats`) is one such migration —
it adds a non-null `bridge_id` to all three aggregates, and existing rows cannot
be attributed to a bridge after the fact.

Clearing the aggregates and resetting the markers are **inseparable** and happen
in the single migration transaction. Reversing or partially performing them
causes either lost historical stats or double counting. After such a migration
the historical projections are empty until startup backfill rebuilds them.

### Deployment runbook (projection-invalidating migration)

1. **Baseline.** Record unfiltered endpoint totals, eligible canonical counts by
   bridge/status, current marker distributions, DB size, and take a recoverable
   backup/snapshot.
2. **Stop everything.** Stop every API and indexer instance that shares the
   database. Never run this migration as a rolling deployment: the old code is
   schema-incompatible and can race the rebuild.
3. **One maintenance instance.** Start exactly one new-version instance with
   migrations enabled and `INTERCHAIN_INDEXER__STATS__BACKFILL_ON_START=true`.
4. **Block on backfill.** Let the atomic migration commit, then let startup
   backfill run to idle. Startup blocks on backfill before spawning indexers or
   launching HTTP/gRPC, so no API or indexer serves until the rebuild is
   complete. If a batch fails the process exits rather than serving empty
   projections.
5. **Resume on failure.** On failure, fix the cause and restart the same version
   with the flag still `true`. Already-committed batches are skipped by their
   markers; the failed batch rolled back. Do not manually clear one table or
   reset one marker family.
6. **Validate.** Confirm marker exhaustion (no eligible zero-marker rows remain),
   per-bridge rows exist, unfiltered totals match the baseline (subject to
   legitimate failed-AMB corrections — see below), and representative filtered
   responses look correct.
7. **Return to normal.** Start the normal fleet. Keeping the flag `true` for the
   first fleet start is safe but redundant; disable it in the subsequent config
   rollout to avoid routine startup scans.

### Rollback

The down migration is symmetrical: it clears the aggregates, resets the markers,
and restores the bridge-collapsed schema (truncating before dropping `bridge_id`
so rows from different bridges cannot collide under the restored keys). To roll
back: stop the fleet, run the down migration, deploy the old binary with startup
backfill enabled, wait for the bridge-collapsed rebuild to reach idle, validate
against the recorded baseline, and only then restore traffic.

### Note on failed-AMB corrections

Live and backfill projection share one eligibility predicate: a message (or a
transfer's parent message) counts when it is `Completed` (any bridge) or
`Failed` on an AMB bridge. Failed AMB rows that an earlier incomplete backfill
missed may legitimately increase post-rebuild totals. Reconcile any measured
delta against canonical eligibility, not against stale aggregates.

## Dev

+ Install [just](https://github.com/casey/just) cli. Just is like make but better.
+ Install [dotenv-cli](https://www.npmjs.com/package/dotenv-cli) — used by `just run-dev` to run with `.env`
+ Execute `just` to see available dev commands

```bash
just
```
+ Start dev postgres service by just typing

```bash
just start-postgres
```

+ For ORM codegen and migrations install [sea-orm-cli](https://www.sea-ql.org/SeaORM/docs/generate-entity/sea-orm-cli/)


+ Write initial migration inside `interchain-indexer-logic/migration/src/m20220101_000001_create_table`.
+ If you want you can create another migration by just typing:

```bash
just new-migration <name>
```
+ Apply migration by just typing:
    ```bash
    just migrate-up
    ```

+ Generate ORM codegen by just typing:

    ```bash
    just generate-entities
    ```
+ Run against the OP Labs interop staging pair (`op-int-0` / `uni-int-0`) with `just run-op-staging`. The devnet, demo and testnet sets in `config/op-interop/` have no recipe; their settings are in `config/op-interop/ENVs.md`.
+ Now you ready to start API server! Just run it:
    ```
    just run
    ```
or run with ENVs from .env current
    ```
    just run-dev
    ```

`.env` (see [`.env.example`](.env.example)) is read by `just run-dev` and by nothing
else — no recipe loads it implicitly. That is why an RPC provider's `api_key` shape
can live there safely: `set dotenv-load := true` would also hand it to `just test`,
where a chains override for a chain outside the offline fixture fails the config load.

## Troubleshooting

1. Invalid tonic version

```text
`Router` and `Router` have similar names, but are actually distinct types
```

To fix this error you need to change tonic version of `tonic` in `blockscout-service-launcher` to `0.8`

For now you can only change in `Cargo.lock`