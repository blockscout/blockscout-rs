---
paths:
  - "interchain-indexer-logic/src/database.rs"
  - "interchain-indexer-logic/src/bulk.rs"
  - "interchain-indexer-logic/src/pagination.rs"
  - "interchain-indexer-entity/**"
  - "interchain-indexer-migration/**"
globs:
  - "interchain-indexer-logic/src/database.rs"
  - "interchain-indexer-logic/src/bulk.rs"
  - "interchain-indexer-logic/src/pagination.rs"
  - "interchain-indexer-entity/**"
  - "interchain-indexer-migration/**"
---

# Database Rules

Rules for SeaORM entities, migrations, and database operations.

## Upsert Pattern

Always use `on_conflict()` for idempotent inserts:

```rust
Entity::insert_many(models)
    .on_conflict(
        OnConflict::column(Column::Id)
            .update_columns([Column::Field1, Column::Field2])
            .value(Column::UpdatedAt, Expr::current_timestamp())
            .to_owned()
    )
    .exec(db)
    .await?
```

## Batching

Respect PostgreSQL's bind parameter limit (65535):

```rust
const PG_BIND_PARAM_LIMIT: usize = 65535;

let batch_size = PG_BIND_PARAM_LIMIT / columns_per_row;
for batch in items.chunks(batch_size) {
    upsert_batch(batch).await?;
}
```

Use `batched_upsert()` or `run_in_batches()` from `bulk.rs`.

### Two different ceilings: flat statements vs. row-valued `IN`

The `PG_BIND_PARAM_LIMIT / columns_per_row` rule above is correct **only for
flat statements** — it does not generalize to every shape that looks like a
batching problem. There are two independent ceilings, and confusing them is
exactly how a production incident happened (see
`.memory-bank/research/stats-projection-unbatched-pks-lookup-crash.md`).

- **Flat statements** — `INSERT ... VALUES`, single-column `is_in()`.
  PostgreSQL folds these into a flat `ScalarArrayOpExpr`, so sizing by bind
  count is correct. Use `batched_upsert()` / `run_in_batches()`. **But count
  *all* binds carried by the statement, not just the id list** —
  `col_expr(...add(1))`, `Expr::value(x)`, and filter constants each consume
  one bind too, so `run_in_batches(&ids, 1, …)` on a statement with any other
  bound value overflows before the id list alone would. `stats/projection.rs`
  had exactly this bug at four `run_in_batches(&ids, 1, …)` sites carrying
  `SrcStatsAssetId`/`DstStatsAssetId` values beyond the id list; the fix was
  `run_in_batches(&ids, 4, …)`, not `1`.
- **Row-valued `IN`** — `(a, b) IN ((...),(...))`, e.g. SeaORM's
  `Expr::tuple([...]).in_tuples(...)`. PostgreSQL expands this into an
  `OR`-tree of row comparisons and recurses over it while parsing and
  planning, so the real ceiling is `max_stack_depth`, **not** the bind-param
  count — and no bind arithmetic can express it.
  `PG_BIND_PARAM_LIMIT / columns_per_row` is **bind-safe but not stack-safe**:
  32 767 tuples in a 2-column row-`IN` is exactly the shape that overflowed a
  production planner stack while using barely half the bind budget. Use
  `bulk::ROW_IN_KEY_CHUNK` (a fixed, margin-justified constant — not derived
  from `PG_BIND_PARAM_LIMIT`) and `bulk::run_in_chunks()` for the write side;
  hand-roll a `for batch in keys.chunks(chunk) { ...; results.extend(...) }`
  read-accumulator loop for the read side (`run_in_batches`'s closure cannot
  lend out a mutable accumulator). This applies equally to `SELECT`,
  `UPDATE`, and `DELETE` row-valued `IN` statements — chunk the **load**,
  never the aggregation that runs on top of it, when the query result feeds a
  cross-row aggregation (see `stats/projection.rs`'s
  `project_messages_batch` / `project_transfers_batch` for the
  concatenate-then-aggregate pattern this requires).

Never "simplify" a row-valued `IN` back to `PG_BIND_PARAM_LIMIT / width` —
that is bind arithmetic solving the wrong ceiling.

## Entity Generation

- Auto-generated entities go in `interchain-indexer-entity/src/codegen/`
- Manual customizations go in `interchain-indexer-entity/src/manual/`
- Regenerate with `just generate-entities` (overwrites codegen/), against a
  disposable database whose schema is current, never the dev one:
  `DB_PORT=9433 DB_NAME=<throwaway> just migrate-fresh-generate-entities`
  (create the database in the test container first, drop it afterwards).
  `migrate-fresh` drops every table of the database it targets.
- Revert any codegen change outside the tables you meant to change

## Migrations

- Create new migrations with `just new-migration <name>`
- Use `from_sql()` helper for raw SQL when needed
- Test migrations with `just migrate-fresh`
- Base backfills on kinds supported by deployed indexers and known production
  data, not every value reserved in an enum. Before the xDai migration,
  production transfers are ERC-20 only; ERC-721/ERC-1155 ingestion is unsupported.
  Do not scan `crosschain_transfers` to recover hypothetical NFT classifications.

## Type Conversions

Implement `From` for ActiveModel conversions:

```rust
impl From<Config> for entity::ActiveModel {
    fn from(config: Config) -> Self {
        Self {
            field: Set(config.field),
            ..Default::default()
        }
    }
}
```

## Timestamps

- Timestamp columns are `TIMESTAMP` (without time zone) holding UTC; Rust uses
  `chrono::NaiveDateTime` (UTC)
- sqlx starts every session with `TimeZone=UTC`, so `CURRENT_TIMESTAMP` stores
  UTC for this service. A value that must stay UTC regardless of the session
  (detection times such as `op_interop_events.*_seen_at`) is written as
  `timezone('utc', now())`, and a test pins it under another session zone
- Use `Expr::current_timestamp()` for `updated_at` in upserts
- Prefer application-managed `updated_at` writes for deterministic behavior

## Pagination

- Every list cursor is a marker type implementing `ListMarker`
  (`from_token` / `token`, `interchain-indexer-logic/src/pagination.rs`).
- Tokens are base64url (no padding) over a fixed per-marker binary layout,
  pinned by the golden-vector tests in `pagination.rs`. Changing a layout
  invalidates every token already handed to clients — treat it as an API
  change, and never edit a golden literal to match a changed encoder.
- Handlers parse request cursors only through `list_page_params!` /
  `parse_page_token` (malformed token → `InvalidArgument`) and emit only
  through `page_params` (a marker that fails to encode is logged and that side
  omitted; the page is still served). Never hand-roll either side.
- The response cursor is the shared proto `Pagination { string page_token = 1 }`.
  Never add raw cursor fields to requests or responses (see `gotchas.md`,
  "Former Raw Cursor Fields Are `reserved`").
- Never expose internal IDs; use opaque tokens.
- Cursor marker fields must exactly match the SQL `ORDER BY` + tie-breaker fields.
- A cursor key derived from external data (names, symbols, anything read
  on-chain) must be bounded in the SQL key expression itself, and the
  marker copies that column as is. An encoder-side length cap only moves
  the failure to the page boundary (see `gotchas.md`, "Keyset Cursor Keys
  Must Be Bounded By Construction").
- Marker decode/encode order must be stable and deterministic across pages.
- When every keyset column is NOT NULL and the ORDER BY uses one direction
  (messages and transfers lists), the keyset predicate is a row comparison
  over the full key (`keyset_row_condition`), not an OR expansion (see
  `gotchas.md`, "An OR-Expanded Keyset Is A Filter, Not An Index Range").
  Mixed-direction keys (the stats lists) cannot use a row comparison and keep
  their OR form.
- Page 1's non-null `prev_page_params` is intentional, not a dead link. It
  lets a client fetch items newer than the page it holds (poll for new
  arrivals), so it returns an empty page only while nothing new has arrived.
  Lists that cannot grow drop it on purpose: messages/transfers `byTx`
  (`ListSubject::Transaction`) clear the prev marker on the first page;
  a `q` search keeps it (`database.rs`, "static list"). Do not
  report it as a bug or remove it because a frontend does not use it.

## Protocol Metadata

Per [ADR-010](../adr/010-unresolved-avalanche-destinations-and-protocol-metadata.md),
the planned `crosschain_messages.protocol_metadata` column and its surrounding
types must be reusable across indexers. Use a shared extensible representation
with typed protocol-specific payloads and explicit Read API `extra` rendering.
In the selected destination-resolution use case, successfully resolved
messages keep SQL NULL, not an empty JSON object, JSON null or resolved marker.
Clear obsolete unresolved metadata when destination identity becomes known;
do not reintroduce it from a stale snapshot. Source NOT NULL is unchanged.

## Message Status Values

`crosschain_messages.status` follows [ADR-021](../adr/021-message-status-base-set-with-non-terminal-extensions.md):

- **Base set, same meaning on every bridge:** `initiated` (the default,
  non-terminal), `completed`, `failed` (terminal).
- **Terminal** means the row never again holds a non-terminal status.
  `completed` ↔ `failed` only for a protocol-defined retry (Avalanche
  `failed → completed`). A stored `completed` never becomes `expired`: the
  upsert guard refuses that one terminal move (ADR-023, decision 10).
- **The exceptions to "never rewrite a terminal row":** `replace_existing`
  (AMB only, predates ADR-021), and the OP guarded overwrite, which also
  rewrites a `completed` that has not settled, while it is uncounted
  (`protocol_metadata.op_interop.final = false`, ADR-025). Such a row is not
  countable either (`message_countable_condition`).
- **Terminal is relative to the confirmation boundary.** Store a terminal
  status only for data the indexer treats as final. A reorg below that
  boundary is outside the model and is never handled by relaxing the guard
  (ADR-021, decision 10).
- **An added value is non-terminal by default.** Store a terminal outcome as
  `completed` or `failed`, with the protocol's reason in `protocol_metadata`
  (`extra`). The exception is a terminal outcome a protocol's lifecycle
  defines that is neither base meaning, added as a terminal extension with an
  ADR: OP interop `expired` (ADR-023, amending ADR-021 decision 3). Do not add
  `relayed_final` and the like.
- **`is_final` implies a terminal status**, not the converse.
- **Status is protocol lifecycle only** (ADR-004, decision 4.3).
- **Add a value in the change that first writes it.** PostgreSQL cannot
  drop an enum value.

`MessageStatus::is_terminal()` (`interchain-indexer-entity/src/manual/mod.rs`)
is the only definition of terminality. Never write the terminal set as a
literal, in SQL or in Rust; derive it. Countability is a separate decision
(`finalized_message_stats_condition`), and it must never admit a
non-terminal value.

A new path that deletes or rewrites a canonical row must refuse a terminal
row and a row with `stats_processed > 0` (see `gotchas.md`, "`replace_existing`
Bypasses The Terminal Status Guard") (pattern:
`crosschain_messages_overwrite_unsettled`, an `ON CONFLICT DO UPDATE …
WHERE` guard).

**The one exception is the bridge wipe** (`WipeBridge`, ADR-024): it deletes
terminal and counted rows. That is safe only because the per-bridge aggregates
are deleted in the same transaction, so that the re-sync counts each row once.

A new table with a `bridge_id` column must be added to `BRIDGE_DELETE_SET` or
`BRIDGE_KEEP_SET` (`interchain-indexer-logic/src/write_api.rs`); a database
test fails otherwise.

### Adding a value

1. Migration: `ALTER TYPE message_status ADD VALUE IF NOT EXISTS '<name>';`
   and nothing in the same migration that uses the value (no `DEFAULT`,
   `CHECK`, partial index or `UPDATE`). PostgreSQL forbids using a new enum
   value before commit, and `migrate-fresh` does not reproduce that (see
   `interchain-indexer-logic/src/migration_two_phase_test.rs`).
2. Entity regeneration, against a disposable database, never the dev one.
3. An `is_terminal` arm: `false`, unless the ADR makes it a terminal
   extension. The terminal-set test pins the terminal values.
4. Proto: `MESSAGE_STATUS_<NAME> = <next number>` in
   `interchain_indexer.proto`; the swagger is regenerated by the proto build.
5. Server: an arm in `message_status_to_proto` (an exhaustive `match`; the
   build fails without it).
6. TS types: rebuild and republish `@blockscout/interchain-indexer-types`
   (`types/`).
7. Frontend: the status pill, and a lifecycle that does not read
   `destination_transaction_hash` as "completed", released **before** the
   backend writes the value.
8. Tests: the generic status-merge and stats-gate tests
   (`persistence.rs`, `database.rs`) must pass **without edits**. A failure
   means the value is treated as terminal or counted somewhere.

## Client-Facing DB Errors

- Never propagate raw DB error messages to API clients
- Map DB failures to sanitized internal-error responses
- Log full DB error diagnostics with `tracing` at the service boundary

## Hand-Built Positional SQL Placeholders Must Leave The Counter Advanced

When building raw SQL with manual `$1, $2, ...` placeholders (as the stats
endpoints in `database.rs` do for filter predicates), a helper that appends a
predicate must advance the shared placeholder counter by exactly the number
of values it pushed — not just push the values themselves:

```rust
// Good: counter reflects every value actually pushed, so a predicate
// appended afterward starts numbering from the correct next slot.
fn push_predicate(where_parts: &mut Vec<String>, values: &mut Vec<Value>, placeholder: &mut usize, ids: &[i64]) {
    let start = *placeholder;
    for id in ids {
        values.push((*id).into());
        *placeholder += 1;
    }
    where_parts.push(format!("col IN ({})", (start..*placeholder).map(|n| format!("${n}")).collect::<Vec<_>>().join(", ")));
}
```

A block that pushes placeholders without advancing the counter (or advances
it by the wrong amount) is harmless in isolation — the bug only manifests
once a later call appends a further predicate after it, at which point the
new predicate's `$N` numbering silently misbinds against the wrong value.
This is easy to ship undetected because nothing before that point exercises
the interaction.

**Enforce with a test that appends a further dummy predicate after the
helper under test and asserts the resulting placeholder numbers are
contiguous** — this is the only way the invariant is actually exercised; a
test that only checks the helper's own output in isolation cannot catch it.
See `push_indexed_pairs_predicate` / `push_zero_chains_guard_predicate` in
`interchain-indexer-logic/src/database.rs` and their
`test_*_contiguous_after_prior_predicates` /
`test_*_contiguous_with_predicate_appended_after` tests for the pattern —
the guard-predicate test was written specifically because an earlier revision
of that helper left the counter stale in a way that was invisible only
because nothing was ever built after it.
