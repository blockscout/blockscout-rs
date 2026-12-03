# Rust Style Rules

Project-specific Rust style rules. For general conventions, see `../../RUST_CODE_STYLE_GUIDE.md`.

## Formatting

- Run `just format` before committing (applies `cargo sort` + `cargo fmt`)
- Import granularity is `Crate` level—group imports by crate

## Checking & Linting

- Run `just check` before committing (applies `cargo check` + `cargo clippy`)

## Config Structs

Always use `#[serde(deny_unknown_fields)]` for config structs to catch typos:

```rust
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexerSettings {
    pub pull_interval_ms: u64,
}
```

## Proto Build Serde Attributes

In `interchain-indexer-proto/build.rs`, treat serde field attributes as behavior, not decoration.

- Do not add `#[serde(skip_serializing_if = "Option::is_none")]` to proto request fields just because they are optional.
- For HTTP/query input handling, omitted proto3 `optional` fields already deserialize as `None`; `skip_serializing_if` does not make an input optional and does not affect request validation.
- Use `skip_serializing_if` when serialized output shape matters, for example response messages or other structs intentionally serialized back to clients where omitting `null` fields is part of the API contract.
- When a request field truly needs deserialization behavior on omission, prefer the attribute that matches that behavior. Example: non-optional enum query fields may need `#[serde(default)]`; `skip_serializing_if` is not a substitute.
- Before adding any new serde field attribute in `build.rs`, check whether the message is used as input, output, or both, and document the reason in the surrounding task artifacts or code comment when it is not obvious.

## Proto Enums: Scope Bare Value Names By Nesting

Protobuf scopes enum *value* names to the enclosing **package**, not to the
enum. A package-level `enum TokenType { UNSPECIFIED = 0; ERC20 = 1; ... }`
therefore reserves the bare names `UNSPECIFIED`, `ERC20`, `NATIVE`, … for the
whole of `blockscout.interchainIndexer.v1` and blocks every future enum in it
from reusing them. `MessageStatus` avoids this the conventional way, by
prefixing its values (`MESSAGE_STATUS_*`).

Prefixing is not always available. A value's JSON name is the proto value name
as written: `build.rs` sets `.retain_enum_prefix()`, so the generated Rust
variant idents are the proto value names verbatim, and
`actix_prost_macros::serde` renames them `SCREAMING_SNAKE_CASE` on the way out.
Renaming the values to `TOKEN_TYPE_*` would therefore change the REST payload,
and `prost-build` has no per-variant attribute hook to rename them back.

When an enum's public JSON strings must stay unprefixed, **nest it inside the
message that owns it** (`TokenInfo.TokenType`). Nesting scopes the value names
to that message and leaves the JSON untouched; only the generated Rust module
path and the swagger definition key change. Keep the rationale here rather than
in the `.proto` doc comment — `protoc-gen-openapiv2` copies attached comments
into the published swagger description, and detached comments are misattributed
to the enclosing message, so there is no in-proto place for it that stays out of
the public API docs.

Existing package-level enums with bare value names (`SortOrder`,
`BridgedTokensSort`, `StatsChainsSort` in `stats.proto`) are query-parameter
inputs; renaming them would break the live request contract, so they stay as
they are. Do not add new ones.

## `google.protobuf.Struct` In A Response: Integers As Strings, Keys Sorted

`InterchainMessage.extra` is a `google.protobuf.Struct`. Its only number type
is a double, so a JSON integer put into it reaches the client as `579196.0`,
and above 2^53 loses precision. A `PublicMetadata::extra_value` builder
(`protocol_metadata.rs`) therefore emits every integer as a decimal string,
with `decimal(...)`: `extra` holds no JSON numbers, and
`test_render_extra_holds_no_json_numbers` enforces it. The stored
`protocol_metadata` JSONB keeps numbers; the conversion happens only at render.

`IndexerStatus.extra_info` (status endpoint) is the same type and still
carries numbers (`chains_count`, `poll_interval_ms`, `batch_size`, …). It
predates this rule and is a live contract for every indexer, so it is left as
it is.

The keys of `extra` come out sorted at every level. `prost_wkt_types::Struct` keeps its
fields in a `HashMap` and serializes them in that map's order, which changes
from one process to the next, so `build.rs` puts
`serialize_with = "crate::sorted_struct::serialize_option"` on
`InterchainMessage.extra` (`interchain-indexer-proto/src/sorted_struct.rs`,
pinned by `tests/extra_json.rs`). Sorting in `render_extra` cannot do it: the
order is lost when the map becomes a `Struct`. A new `Struct` field in a
response gets the same attribute; `extra_info` does not have it.

## Logging

Use `tracing` with field-style syntax (static messages, dynamic fields):

```rust
// Good: static message, dynamic fields
tracing::info!(bridge_id, chain_id, count = logs.len(), "fetched logs");
tracing::error!(err = ?e, chain_id = ?chain_id, tx_hash = ?tx_hash, "processing failed");

// Bad: dynamic message string
tracing::info!("fetched {} logs for bridge {}", count, bridge_id);
```

Include relevant metadata in log messages (while avoiding any security-sensitive data) to help identify the source of the log and make it reproducible. For example, for errors related to processing a specific transaction, include the transaction hash as well as the chain ID.

## Project-Specific Naming

| Element | Convention | Example |
|---------|------------|---------|
| Traits | PascalCase, descriptive | `CrosschainIndexer`, `Consolidate` |
| Type aliases | PascalCase | `TokenKey = (i64, Vec<u8>)` |
| Constants | SCREAMING_SNAKE | `PG_BIND_PARAM_LIMIT` |

## Domain Types over Storage Types

Use domain-specific types in logic; cast to storage types only at the DB write boundary.

- EVM chain IDs: `ChainId` (`u64` from alloy) everywhere except persistence, where `i64::try_from(chain_id)?` is explicit and isolated. `i64` is a PostgreSQL artefact — keep it there.

## Early Returns: prefer `Err(...)?` over `return Err(...)`

`return Err(...)` is imperative; prefer the functional equivalents:

- `Err(anyhow!("..."))?` — inline one-off errors
- `bail!("...")` — early exit with an anyhow error (most concise)
- `ensure!(condition, "...")` — guard conditions (`if !cond { bail! }` in one line)

```rust
// Bad
if x.is_empty() { return Err(anyhow!("empty")); }

// Good
ensure!(!x.is_empty(), "empty");
```

## Functional Style for Boolean Logic

Prefer `match` + guard arms and `Option::map_or` over imperative `if`/`return` chains:

```rust
match (src_configured, dst_configured) {
    (true, true)   => true,
    (false, false) => false,
    _ if !process_unknown => false,
    (true, false)  => primary.map_or(true, |p| src == p),
    (false, true)  => primary.map_or(true, |p| dst == p),
}
```

## Descriptive Parameter Names

Name parameters after semantic role, not position. Prefer `source_chain_id`/`dest_chain_id` over `chain_a`/`chain_b`.

## Filtered Read API Endpoints Have Two Entry Points

A Read API endpoint that takes the cluster filter fields (`home_chain_id`,
`counterparty_chain_ids`, `bridge_ids`, `include_unindexed_chains`) is written
once as a private core taking a `ReadScope` (or `ChainStatsScope` for
per-chain stats) plus its own params. Two thin entry points call it:

- the legacy trait method builds the scope with `ReadScope::from_query`
  (per-chain stats: from its own params, in its existing parse order);
- the cluster trait method (`services/*/cluster.rs`) resolves
  `self.clusters.scope(cluster_id)?` **first**, then builds the same inputs.

A new filtered endpoint gets both, plus an HTTP rule under
`/api/v1/clusters/{cluster_id}` and a `GetCluster*Request` message that never
declares `home_chain_id`, `counterparty_chain_ids` or
`include_unindexed_chains`. A `bridge_ids` it declares is applied with
`narrow_bridges`, never in place of the cluster's set. Universe derivations
(`select_rows`, `chain_stats_scope`, `narrow_bridges`) live in
`services/scope.rs`, never in a handler.
