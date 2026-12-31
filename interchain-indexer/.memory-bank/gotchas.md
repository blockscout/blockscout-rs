# Gotchas

Non-obvious traps and their solutions.

## Message Finality is Complex

**Symptom:** Messages stuck in "Initiated"/"Partial" status despite execution events arriving, accumulating permanently in `pending_messages`.

**Root cause:** A message is NOT final if:
- Execution failed (can be retried via `retryMessageExecution()`)
- ICTT transfer incomplete

Before the incoming-ICTT-reconstruction task, "incomplete" meant "the
destination side produced no `TokensWithdrawn`/`CallSucceeded`/`CallFailed`",
full stop — which is wrong for two message shapes that will *never* get one:
an incoming ICTT message from a chain not configured for the bridge (no
`send`, so no destination-paired source side either), and a fully indexed
multi-hop first leg whose home chain routes onward (`TokensRouted`) instead
of crediting a recipient. Both stayed `Partial` forever, were never
stats-projected, and never left `pending_messages`.

**Fix:** The ICM payload (`TeleporterMessage.message`, decoded by
`ictt_payload.rs`) is what discriminates this: `SINGLE_HOP_SEND` /
`SINGLE_HOP_CALL` mean a destination credit is expected and completeness still
waits for it; `REGISTER_REMOTE` / `MULTI_HOP_SEND` / `MULTI_HOP_CALL` mean no
credit will ever arrive for this message id, so the transfer is complete as
soon as the available message evidence is present — for an unknown-source
message that has no source-side event at all, this means the receive or
failed-execution evidence is what completeness rests on, not a source side
that will never exist. This classification runs on every
`consolidate()` call that has any payload source (`send` | `receive` |
`execution = Failed`), not only when reconstruction can build a row. Check
`consolidation.rs`'s `ictt_completeness` / `classify_payload` for the logic.

To confirm this at runtime against a live database, see
`.memory-bank/runbooks/runtime-verification.md` queries F (incoming ICTT
reconstruction is landing) and G (`pending_messages` backlog trend).

---

## Events Filtered for Unconfigured Chains

**Symptom:** Events from a chain are not being indexed, only trace-level logs visible.

**Root cause:** Avalanche message filtering now has two sequential bridge-level filters:
1. `process_unknown_chains` (chain-config filter)
2. `home_chain_id` (endpoint narrowing filter)

The `chain_ids` HashSet is built from all chains that have:
1. A contract listed in `bridges.json` for this bridge
2. A chain configuration in `chains.json` with at least one enabled RPC provider

Filtering happens in 4 event handlers:
- `handle_send_cross_chain_message()` - checks **destination_chain_id**
- `handle_receive_cross_chain_message()` - checks **source_chain_id**
- `handle_message_executed()` - checks **source_chain_id**
- `handle_message_execution_failed()` - checks **source_chain_id**

Events are skipped when they fail either filter:
- both endpoints unknown are always skipped
- one-known/one-unknown requires `process_unknown_chains: true`
- if `home_chain_id` is set, at least one endpoint must equal it (even for configured-chain <> configured-chain messages)

**Fix:**
1. Add the chain to the bridge's configured chains in `bridges.json` (and ensure it has RPC config in `chains.json`)
2. OR set `process_unknown_chains: true` to allow one-known/one-unknown messages
3. Optionally set `home_chain_id: <chain_id>` to narrow to messages touching a specific chain
4. Check trace-level logs for "filtered by bridge chain policy"

**Note:** The filtering happens BEFORE messages enter the buffer, so unfiltered messages never reach consolidation or database layers.

**Testing note:** When every log in a batch is filtered out by bridge policy, no buffer mutation happens, so `indexer_checkpoints` may remain empty for that chain/bridge. In strict-filter tests, prefer asserting message/pending absence (or blockchain-ID resolution) instead of waiting for checkpoint rows.

---

## Checkpoint Stall When All Events Are Perpetually Filtered

**Symptom:** After a service restart, a chain/bridge pair re-processes blocks it already saw, wasting RPC calls until it catches back up.

**Root cause:** Checkpoint advancement depends on `touched_blocks` recorded during `buffer.alter()` calls. If bridge filtering rejects every event for a chain/bridge pair, no `alter()` happens, no `touched_blocks` are recorded, and the checkpoint for that pair never advances. During normal runtime the `LogStream` progresses in memory, so there is no livelock. But on restart, the indexer resumes from the stale checkpoint and replays already-filtered blocks.

**When this happens:** A chain/bridge pair where **all** messages are perpetually filtered — e.g., a chain that only communicates with unconfigured chains under `process_unknown_chains: false`, or a chain whose messages never touch `home_chain_id`.

**Impact:** No data loss or correctness issue. The cost is wasted RPC calls on restart proportional to how far the LogStream progressed beyond the stale checkpoint. Self-correcting once any event passes filtering and triggers a `buffer.alter()`.

**Mitigation:** If a chain/bridge pair is known to produce only filtered events, consider removing it from the bridge's contract config rather than relying on runtime filtering to discard everything.

**It also closes the OP interop expiry gate.** The expiry job acts for a
destination only when its `catchup_complete` is true (ADR-023 decision 3).
`CatchupProgress` reads `false` while the stored `realtime_cursor` is below
`start_block`. A destination that has recorded no indexed event since
`start_block` keeps `realtime_cursor = 0`, so no message to it expires, however
far its realtime stream has read. That chain needs no outgoing send or relay of
its own. A fresh local stand (supersim) shows this; a chain with live traffic
does not. One event on the destination opens the gate for good; the overdue
messages then expire on the next tick.

---

## AMB Source and Destination Events Can Arrive Out of Order

**Symptom:** AMB/Omnibridge messages are indexed, but transfers are missing for
one direction, especially when destination-chain execution is processed before
the source-chain request during catchup.

**Root cause:** AMB indexing merges independent chain streams. Destination
events such as `RelayedMessage` / `AffirmationCompleted` can be observed before
the matching `UserRequestForSignature` / `UserRequestForAffirmation`. Transfer
reconstruction must therefore not depend on having both sides in hand at the
same time.

**Fix:** Persist source-side `TokensBridgingInitiated` (`source_transfer`) and
destination-side `TokensBridged` (`destination_transfer`) details into the
buffered AMB message as each is observed. The transfer row is built at
consolidation from whichever sides are present; a side whose event has not yet
arrived is left NULL (see *AMB Transfer Sides Are Nullable and Never Mirrored*).
The transfer is **not** reconstructed from the AMB application calldata — see
[ADR-003](adr/003-amb-event-based-transfers.md).

Persistence must preserve this order independence too. A destination-only
finalized entry can be evicted, then a later source-only partial flush can hit
the same `(message_id, bridge_id, index)` transfer key. `crosschain_transfers`
conflict handling must merge nullable side columns with the stored row rather
than blindly updating them, or the late partial side will clear token/amount
data that was already extracted from the opposite-side event.

---

## AMB Collision Replacement Must Delete Before Insert

**Symptom:** After detecting an AMB `messageId` collision, the canonical
`crosschain_messages` row still contains fields from the displaced body
(`src_tx_hash`, `payload`, `sender_address`), or its `crosschain_transfers` row
still contains the displaced source-side token/amount.

**Root cause:** The normal AMB persistence path intentionally uses `COALESCE`
and nullable-side transfer merging so out-of-order source/destination events can
enrich each other. That merge policy is wrong for a confirmed collision: the
old row belongs to a different AMB body and must not be enriched.

**Fix:** Collision-produced canonical rows must request replacement. The
maintenance flush deletes the existing `(id, bridge_id)` row first, relying on
FK cascade to remove old transfers/confirmations, then inserts the executed body
and anomaly rows in the same transaction. Do not use replacement for ordinary
late source/destination merges.

---

## AMB Transfer Sides Are Nullable and Never Mirrored

**Symptom:** `crosschain_transfers` rows where `token_src_address == token_dst_address`
(and identical `src_amount`/`dst_amount`) for AMB/Omnibridge — i.e. a "transfer"
that looks like it moved the same token to itself.

**Root cause (historical):** `token_src_address`, `token_dst_address`,
`src_amount`, `dst_amount` were once `NOT NULL`. When a side was unknown, the
indexer substituted the only token it had into both columns. The substituted
value came from the AMB application calldata, whose token is the *native-chain*
token (source token for `handleBridgedTokens*`, but the **destination** token
for `handleNativeTokens*`), so mirroring conflated the two sides and corrupted
stats projection.

**Current behavior:** Those four columns are **nullable**. Each transfer side is
populated *only* from its own bridge event — source from `TokensBridgingInitiated`,
destination from `TokensBridged`. A side whose event has not been observed is
left **NULL**; it is never mirrored from the opposite side. So
`token_src_address == token_dst_address` now means a genuine same-address pair,
not a placeholder.

**Implications:**
- Readers must treat all four columns as optional. The proto layer emits
  `source_token`/`destination_token = None` and omits the amount when NULL.
- Stats projection skips a NULL endpoint (no token-key enrichment, no asset link
  for that side) and falls back to the known side's amount for edge volume; see
  `stats/projection.rs`.
- Old mirrored rows persist until reindexed — this change is go-forward only.
- The down migration backfills NULLs with a zero-address / zero-amount sentinel
  (not by mirroring) to restore `NOT NULL`.

See [ADR-003](adr/003-amb-event-based-transfers.md) and
`research/amb-omnibridge-token-reconstruction.md`.

---

## AMB Queued Events Must Preserve Their Emitting Chain

**Symptom:** `indexer_checkpoints.realtime_cursor` for Ethereum can jump to a
Gnosis block number, causing Ethereum realtime polling to wait forever because
the cursor is higher than the Ethereum latest block.

**Root cause:** AMB validator/signature events may be observed before the
matching source request and temporarily queued by `message_hash`. Any queued
event must store the chain that emitted it. If the event is later drained using
the source request's current chain context, the buffer records the queued
event's block number under the wrong chain and checkpoint maintenance persists
that wrong `(bridge_id, chain_id)` cursor.

**Fix:** Keep cursor attribution tied to the physical log source chain, not the
AMB header source/destination chain or the context that drains a pending queue.

---

## AMB Home/Foreign Side Comes From Proxy ABI Events

**Symptom:** AMB/Omnibridge indexing fails during startup with an error about a
missing Home or Foreign chain, or events are subscribed on the wrong side.

**Root cause:** AMB configs do not hardcode Ethereum/Gnosis chain IDs. The
indexer infers each configured `amb_proxy` as Foreign or Home from its ABI event
set:
- Foreign proxy ABI must include `UserRequestForAffirmation` and `RelayedMessage`
- Home proxy ABI must include `UserRequestForSignature`, `AffirmationCompleted`,
  validator signature events, and `CollectedSignatures`

The bridge config must contain exactly one Home and one Foreign proxy for
destination-side event annotation and collected-signature routing.

**Fix:** For non-mainnet AMB deployments, keep the side-specific proxy ABI
events in `bridges.json` / `bridges-testnet.json`. Do not rely on numeric chain
IDs to identify Home or Foreign.

---

## AMB Header Sender Is Not The Source Transaction Initiator

**Symptom:** AMB/Omnibridge `crosschain_messages.sender_address` can show the
AMB message header sender instead of the address that initiated the source-chain
transaction.

**Root cause:** AMB receipts include the EVM transaction origin (`receipt.from`),
but the shared EVM receipt helper currently drops it before AMB event dispatch.
Source request consolidation then writes `source_event.header.sender` into the
canonical message row. The AMB header sender/executor are protocol identity
fields and are still required for message matching and collision detection, but
they are not a substitute for the source transaction initiator.

Recipient has a separate semantic trap: AMB message destination is the AMB
message executor, not the Omnibridge transfer recipient. `TokensBridged.recipient`
belongs only to the transfer row (`crosschain_transfers.recipient_address`), not
to the canonical AMB message row.

**Fix:** Thread `receipt.from` through the AMB source request event and write it
to `crosschain_messages.sender_address` for source-led rows. Preserve AMB header
sender/executor separately for collision checks. For AMB message recipient,
write the message executor only: destination execution executor when available,
otherwise the source header executor. Do not fulfill message `recipient_address`
from `destination_transfer.recipient`. Existing rows need reindexing to change.

---

## Token Info Caches Errors

**Symptom:** Token metadata fetch fails once, then never retries.

**Root cause:** `TokenInfoService` caches fetch errors with a TTL to avoid hammering failed endpoints.

**Fix:** Wait for error cache TTL to expire, or restart service. Check `token_info/service.rs` for cache settings.

---

## Token Info Is Eventually Consistent and Reads Can Write Back

**Symptom:** API returns only token address with empty metadata on the first
request, or a token icon appears later without any re-indexing run.

**Root cause:** `TokenInfoService` returns a placeholder model immediately on
cache / DB miss and fetches metadata in the background. Separately, request-time
reads for an existing token can fetch a missing icon and persist it back into
`tokens`.

**Fix:** Treat token metadata as async enrichment, not as canonical indexed
state. Check provider config, `onchain_retry_interval`, and
`token_info/service.rs` when debugging token metadata gaps.

---

## Stats Edge Amount Side Must Follow Indexed Source Presence

**Symptom:** `stats_asset_edges.amount_side` flips to destination for a source-indexed transfer just because source token info was not fetched yet.

**Root cause:** Edge side selection is sticky, so choosing it from token metadata availability couples aggregation semantics to an async enrichment race. The stable provenance signal is `crosschain_messages.src_tx_hash`: when it is present, the source chain was indexed and source amounts should be used even if source token decimals are still missing.

**Fix:** For new stats edges, prefer `EdgeAmountSide::Source` whenever the parent message has `src_tx_hash`; only fall back to destination when the source chain truly was not indexed. Keep decimals enrichment separate from side selection.

---

## Stats Transfer Backfill Matches Failed AMB Projection Eligibility (RESOLVED)

**Status:** Resolved by the bridge-filtered projected-stats work
(`m20260720_120000_add_read_filters_and_bridge_stats`).

**Previous symptom:** After clearing stats projections, resetting
`stats_processed`, and running startup backfill, bridged-token stats previously
produced for terminal failed AMB messages went missing, because the transfer
candidate query in `backfill_stats_projection_round()` filtered the parent
message to `Completed` only while live `project_transfers_batch()` also accepts
failed AMB.

**Invariant now enforced:** Live projection and historical backfill share a
single eligibility predicate — `finalized_message_stats_condition()` in
`stats/projection.rs`, exposed as `pub(crate)`. Both the message backfill query
and the transfer backfill query in `database.rs` call it, and the transfer query
joins `crosschain_transfers -> crosschain_messages -> bridges` before applying
it (still requiring the parent's `stats_processed > 0` and the transfer's own
marker to be zero). A message/transfer counts when its (parent) message is
`Completed` (any bridge) or `Failed` on an AMB bridge; failed non-AMB rows stay
excluded on both paths. Regression tests
(`stats_backfill_failed_amb_included_non_amb_excluded_idempotent` and
`stats_projection_excluded_rows_still_excluded_from_daily_and_all_time`) cover
this. A full rebuild after a projection-invalidating migration therefore no
longer silently drops failed-AMB aggregates.

---

## Bridge Name Cache Has No Negative Caching

**Symptom:** Repeated DB queries for non-existent bridge IDs.

**Root cause:** `InterchainDatabase` caches known bridge names but doesn't cache "not found" results.

**Fix:** Ensure bridge IDs in messages always exist in database. Consider adding negative caching if this becomes a performance issue.

---

## SeaORM Entity Regeneration Overwrites Manual Changes

**Symptom:** Custom entity code disappears after `just generate-entities`.

**Root cause:** `sea-orm-cli generate entity` overwrites `src/codegen/`. Manual additions should go in `src/manual/`.

**Fix:** Put customizations in `interchain-indexer-entity/src/manual/`, not `codegen/`.

---

## PostgreSQL Bind Parameter Limit

**Symptom:** "too many bind variables" error on large inserts.

**Root cause:** PostgreSQL limits bind parameters to 65535 per statement.

**Fix:** Use `batched_upsert()` or `run_in_batches()` from `bulk.rs`. Calculate batch size as `65535 / columns_per_row`.

**This does not cover row-valued `IN` — see the next gotcha.** The fix above
only bounds *bind count*; a row-valued `IN` has a second, lower, and less
predictable ceiling that bind arithmetic cannot express.

---

## Row-Valued `IN` Has A Second, Lower Ceiling: Planner Stack Depth, Not Bind Count

**Symptom:** `stack depth limit exceeded`, appearing on the *same* query shape
that elsewhere fails with `too many arguments for query: N` depending on
cohort size — both are the same underlying bug (see
`.memory-bank/research/stats-projection-unbatched-pks-lookup-crash.md`).

**Root cause:** A composite/row-valued `IN` — `(a, b) IN ((...),(...))`, e.g.
SeaORM's `Expr::tuple([...]).in_tuples(...)` — is expanded by PostgreSQL into
an `OR`-tree of row comparisons, and the parser/planner recurses over that
tree. The ceiling this hits is `max_stack_depth`, not the 65535 bind-parameter
count above — and it is **lower and reached first**: 32 767 tuples in a
2-column row-`IN` (exactly `PG_BIND_PARAM_LIMIT / 2`, i.e. the "correctly
chunked" size by the bind-count rule) is precisely the shape that overflowed a
production planner stack while using barely half the bind budget. Applying the
"PostgreSQL Bind Parameter Limit" fix above (`PG_BIND_PARAM_LIMIT / width`) to
a row-valued `IN` is **bind-safe but not stack-safe** and was the mistake that
let this bug propagate to multiple sites in `stats/projection.rs` and
`stats/service.rs` before it was caught.

**Fix:** Use `bulk::ROW_IN_KEY_CHUNK` (a fixed, margin-justified-not-derived
constant) and `bulk::run_in_chunks()` for the write side; a hand-rolled
`for batch in keys.chunks(chunk) { ...; results.extend(...) }`
read-accumulator loop for the read side. Applies to `SELECT`, `UPDATE`, and
`DELETE` alike. When the query result feeds a cross-row aggregation (union-find
merges, additive counters, contradiction de-dup sets), chunk only the **load**
— chunking the aggregation itself is a silent correctness regression, not a
performance tweak; see `stats/projection.rs`'s `project_transfers_batch` for
why. See `.memory-bank/rules/database.md` §Batching for the full rule and
`.memory-bank/research/stats-projection-unbatched-pks-lookup-crash.md` for the
incident this was found in.

---

## A Panicked Indexer Is `failed` And Is Not Restarted

**Symptom:** One bridge is `failed: … task panicked: …` and indexes nothing,
while the service and the other bridges work.

**Root cause:** The instance ends when its indexing task or maintenance loop
ends. It is not drained (a batch may be half applied) and nothing restarts it.

**Fix:** Fix the cause and call `startBridge`. A process restart is needed only
when the fix is a configuration change (`runbooks/bridge-lifecycle.md`).

---

## A Drain Needs Every Buffer Mutator Stopped At A Batch Boundary

`MessageBuffer::drain` writes and removes every entry, so nothing holds the
cursors back afterwards. `alter` takes no lock: the maintenance lock does not
exclude it. Call `drain` only after all tasks that mutate the buffer ended
normally at the stop token. After an abort, an error or a panic a drain would
move the cursor past events that were never processed (ADR-024).

---

## The Connection Fence Does Not Work Behind A Transaction-Mode Pooler

The fence ends the sessions of an indexer by `application_name`
(`supervisor/instance_db.rs`). A transaction-mode pooler such as PgBouncer
shares server sessions between clients, so the name does not identify them: the
fence can report success while a statement is still on its way. Connect
directly to Postgres.

---

## A Dropped `BEGIN` Leaves A Pooled Connection Inside A Transaction

With sqlx 0.8, dropping a future while its `BEGIN` is in flight sends no
rollback. The connection returns to the pool with a transaction open on the
server. Later autocommit writes on it return `Ok`, hold their locks, and vanish
when the connection closes. This is why every indexer instance has its own pool,
and why that pool is never used again after the instance stopped. Do not move
instances to the main pool.

---

## A `LogStream` Is Not Polled While Its Consumer Processes A Batch

**Symptom:** A bridge indexes nothing more and logs nothing, its state is
`running`. In `pg_stat_activity` one session of the bridge is `idle in
transaction`, others wait for a `Lock`.

**Root cause:** The stream merges catch-up and realtime. `RangeDriver` takes a
batch of one half and does not poll the stream until the batch is done, so an
`await` inside the other half stands still for that time. If that half holds a
row lock or a pooled connection the batch needs, neither goes on. Postgres sees
no deadlock: the holder is only idle.

**Fix:** Work inside the stream that touches the database runs in a task of its
own, as `complete_catchup` in `log_stream.rs` does. Do the same for a new write
in either half.

---

## A New Indexer Instance Has Empty AMB/xDai Correlation Maps

**Symptom:** After a stop and start, or a restart, some messages have missing
validator confirmations or never reach `ReadyToClaim`.

**Root cause:** The correlation state of AMB and xDai is kept in memory only, and
a graceful stop drains the buffer, so no entry holds the cursor back for it.
After such a stop the new instance does not read those blocks again. An abort loses less: the
entries it leaves behind keep the cursor back, and part of the blocks is read again. The loss is
largest during catch-up, when a signature is often read long before its message.

**Fix:** Rescan the blocks that were read before the stop, on both chains in one request
(`runbooks/block-range-rescan.md`). See also "xDai Gno→Eth `messageHash` Correlation State Is
Process-Local".

---

## `started_at_block = NULL` Means "Index from Genesis"

**Symptom:** Indexing starts at block `0` when `started_at_block` is unset.

**Root cause:** `bridge_contracts.started_at_block` is nullable; `None` maps to `.unwrap_or(0)` in `BridgeContractConfig`.

**Fix:** Set `started_at_block` only for non-genesis starts. Treat `NULL` as expected (no warning).

---

## Avalanche Peer Resolution Can Fail On The Source Side Too

**Accepted scope:** [ADR-010](adr/010-unresolved-avalanche-destinations-and-protocol-metadata.md)
keeps `src_chain_id` NOT NULL and unresolved sources on the existing
`indexer_failures`/replay path. The nullable-source consequences below are
research findings, not instructions to expand the destination-metadata task.

`ReceiveCrossChainMessage`, `MessageExecuted`, and `MessageExecutionFailed`
resolve `sourceBlockchainID` through the same `BlockchainIdResolver` used for
outbound destinations. An incoming event does not establish that the external
Data API can supply an EVM chain ID. The observed destination is known from
`ctx.chain_id`; the peer source can still fail resolution before `buffer.alter`.
See `indexer/avalanche/mod.rs` and `blockchain_id_resolver.rs` under
`interchain-indexer-logic/src/`.

The current schema cannot store that partial identity: `crosschain_messages`
has nullable destination but NOT NULL source. If source is made nullable,
changing the entity alone is insufficient. In particular,
`STATS_CHAINS_MESSAGE_USER_COUNTS_SQL` in `database.rs` guards only
`sender_address` on the source arm, while its destination arm also guards the
chain ID. A nullable source would create a NULL-chain group unless that source
guard is added. Message live projection and backfill likewise currently rely
on source being non-null and only explicitly filter out NULL destinations.
The API serializer also always builds source `ChainInfo`.

These are current assumptions to revisit during a schema change, not evidence
of existing NULL-source rows or an observed production incoming incident.

The impact crosses process boundaries. `interchain-indexer-filters/src/lib.rs`
is shared with the sibling `stats` service; its permissive arm for a bridge
absent from configuration guards only the destination against NULL. A nullable
source would pass that arm until an equivalent source guard is added. `stats`
pins entity, filters, and migration to a common git revision in its Cargo.toml,
so fixing this workspace alone does not update that consumer.

The failure is not limited to reporting: message projection, canonical writes,
pending persistence and cursor persistence share the maintenance transaction.
If a newly allowed NULL source reaches a direction table that still requires
both chains, the failed projection rolls back the entire flush. Startup
backfill propagates its error too. Keep direction/token chain IDs mandatory
and explicitly defer partial message identities before projection.

---

## Avalanche Data API Has Two Indistinguishable 404 Shapes

**Symptom:** A blockchain ID that genuinely does not exist and a blockchain
ID request hitting a mistyped or moved Data API path both return HTTP 404
with `Content-Type: application/json` and an identical top-level
`"error":"Not Found"` field. Classifying by status code, or by checking the
body for a substring like `contains("not found")`, cannot tell them apart —
`"Cannot GET /v1/networks/mainnet/blockchains/222/yH8D7Th..."` also contains
`"error":"Not Found"` in the same envelope shape as the real not-found body.

**Root cause:** The Data API's 404 error envelope is generic
(`{"message": ..., "error": "Not Found", "statusCode": 404}`) regardless of
*why* the route 404'd. Only the `message` field's exact text distinguishes
"this blockchain ID is valid but unknown to the network" (`message:
"Blockchain not found"`) from every other 404 cause. Fixtures captured
against the live API (2026-09-10, four request shapes: unknown blockchain,
changed handler path, unknown network, invalid ID) are preserved as tests in
`interchain-indexer-logic/src/avalanche_data_api.rs`.

**Fix:** `classify_error_response` in `avalanche_data_api.rs` treats a 404 as
a confirmed missing destination (`DataApiError::BlockchainNotFound`) **only**
when the body decodes into the error envelope, `message` is a string, and it
equals `"Blockchain not found"` after `trim()` and case-insensitive
comparison. Every other shape — a different `message`, an unparseable body,
HTML from a proxy, or any non-404 status — stays `DataApiError::Status` and
remains a retryable processing error, never a resolved-as-data outcome. Do
not weaken this comparison to a substring match; do not classify by status
code or `Content-Type` alone. See
[ADR-010](adr/010-unresolved-avalanche-destinations-and-protocol-metadata.md)
for how this feeds `BlockchainIdResolver`'s destination-path
`Resolution::Unresolved` outcome.

---

## Resolved Avalanche Mappings Must Take Precedence Over Negative Cache Entries

`BlockchainIdResolver` shares its positive cache between source and destination
lookups, while only destination lookups use the negative cache. A source lookup
can therefore resolve an ID while its earlier negative entry is still alive.
`resolve_destination` must check the positive cache first; otherwise it reports
an already-known chain as unresolved until the negative TTL expires. With
`process_unknown_chains = false`, this can incorrectly filter out sends without
recording a failure for replay. The resolver's
`destination_negative_cache_does_not_leak_into_source_path` test covers the
sequence: negative destination → successful source → successful destination.

---

## Clamp Retry Backoff In Integer Space

`failure_ledger::policy::capped_backoff_secs` computes growth in `f64`, but
the configured cap is a `u64`. Above `2^53`, casting the cap to `f64` can
round it upward: `9007199254740995` becomes `9007199254740996`. Clamping
before casting back can therefore exceed the configured limit. Convert the
computed delay to `u64` first, then apply `.min(cap_secs)`; Rust's saturating
float-to-integer cast also handles infinite growth. The regression test
`capped_backoff_respects_caps_above_f64_exact_integer_range` covers this.

---

## Cross-Bridge Resolver Persistence Leaks

**Symptom:** Bridge B (with `process_unknown_chains: false`) resolves a previously unknown blockchain ID on the first lookup without hitting the Avalanche Data API.

**Root cause:** `BlockchainIdResolver` writes to the shared `chains` table and `avalanche_icm_blockchain_ids`. If bridge A has `process_unknown_chains: true` and discovers chain C, bridge B benefits from the cached resolution on subsequent lookups. The resolver cache and persistence layer are global, but the filtering decision (`should_process_message`) is per-bridge.

**Impact:** This is benign for filtering — bridge B still applies its own `chain_ids` set and rejects the message. The only effect is that bridge B avoids a Data API call. The `chains` table may contain entries created by one bridge's discovery policy that wouldn't exist under another bridge's stricter policy.

**Fix:** No fix needed. This is expected behavior. Be aware that the `chains` table reflects the union of all bridges' discovery activity, not any single bridge's configured set.

---

## Stats Asset Mapping Conflicts Merge; Only Same-Chain Collisions Skip

*(Rewritten 2026-09-15 for [ADR-011](adr/011-cross-asset-edges-and-per-transfer-linkage.md)'s
two-column `src_stats_asset_id` / `dst_stats_asset_id` and per-transfer
`asset_linkage`. Everything below about `merge_assets` and the refusal paths
applies to `mirror` transfers only — a `conversion` transfer never merges its
two endpoints; see "A `conversion` Transfer's Two Endpoints Are Never Merged,
Even When They Look Mergeable" below.)*

**Symptom:** A `mirror` transfer whose two endpoints already map to two
different `stats_assets` no longer stalls as a fragmented pair — the
components are merged automatically, visible as
`interchain_indexer_stats_asset_merges_total{outcome="merged"}` increasing.
The skip that remains is rarer: a warning like `stats projection: stats asset
already has a different token on the destination chain; skipping transfer`
(or `...two different tokens on one chain; skipping`), paired with
`interchain_indexer_stats_asset_merges_total{outcome="refused_chain_collision"}`
(a merge that would place two different tokens of one chain into one asset)
or `{outcome="refused_token_on_chain"}` (the counterpart-side lookup found the
asset already holding a different token on that chain, refused before a merge
was even attempted — added in ADR-011 so this path is observable too, not
just logged). Separately, `stats projection: skipping transfer due to
stats_asset_edges decimals mismatch` paired with
`interchain_indexer_stats_edge_decimals_conflict_total` is a different,
non-corrupting skip — see below.

**Root cause:** Asset identity is an incrementally discovered connected-component
problem — two complete `mirror` transfers on fully indexed chains can
legitimately form disjoint components (`{A,B}` and `{C,D}`) that a later
`B→C` transfer must join. `ensure_asset_for_transfer`'s `mirror` branch
resolves this via `merge_assets`: a transactional, validate-then-mutate union
(weighted — the component with more linked tokens wins, ties go to the lower
id) that repoints the loser's `stats_asset_tokens`, `stats_asset_edges`
(folding amounts on both the `src_stats_asset_id` and `dst_stats_asset_id`
columns now, rescaling for a decimals difference), and
`crosschain_transfers.src_stats_asset_id` / `dst_stats_asset_id` (via a single
`CASE WHEN … THEN winner ELSE …` update per column, so a row with the loser on
both sides is fixed in one pass), then deletes the loser `stats_assets` row,
all inside the same transaction as the triggering transfer. The only genuine
refusal left is a merge that would place two different tokens of one chain
into one `stats_asset` (a `stats_asset` can hold at most one token per chain)
— that case cannot be resolved automatically and cannot be forced without
corrupting the chain-uniqueness invariant.

A decimals conflict is a separate, unrelated skip on the *counting* path:
by the time it fires, this transfer's asset identity is already resolved
unambiguously (directly or via a merge) — the conflict is only about whether
this transfer's amount can be safely folded into the edge aggregate. It never
aborts the batch (task Decision 7) and, since identity succeeded here, the
transfer still links its resolved asset pair.

**Impact:** Canonical `crosschain_messages` / `crosschain_transfers` rows are
never at risk in any of these paths. For a successful merge, the database
changes: the winner asset absorbs the loser's tokens, edges, and transfers,
and the loser row is gone — by design, not a side effect to repair. For a
refused-merge (either outcome label), the transaction leaves the database
byte-identical: nothing is mutated beyond marking the triggering transfer
`stats_processed += 1` with both `src_stats_asset_id` and
`dst_stats_asset_id` left `NULL`. For a decimals conflict,
`stats_processed += 1` and both columns are set to the resolved pair
(`src == dst` for a mirror transfer), with no `stats_asset_edges`
contribution.

Read `crosschain_transfers.src_stats_asset_id` / `dst_stats_asset_id`
accordingly: both `NULL` means identity is genuinely unknown or ambiguous (a
refused-merge mirror transfer, or a linkage the indexer has not stated yet —
see the `asset_linkage IS NULL` deferral, a different, non-processed state);
both set with `stats_processed > 0` and no corresponding edge contribution
means identity is known but this transfer's amount was not counted (the
decimals-conflict case). Either way the skipped row is marked processed so it
does not re-warn every maintenance cycle; ongoing warnings usually mean new
transfers keep hitting the same bad token data or a backfill is processing
historical rows.

**Fix:** A successful merge needs no manual repair — it already is the repair.
A refused merge is a genuine data problem: verify the token address recorded
per chain for both components (a token's address was likely misattributed to
the wrong chain, **or** a converting route was declared `mirror` by mistake —
check `asset_linkage` on the transfers involved first, since that is now a
possible cause the warning message itself calls out), fix the source data,
then reset the affected transfers' `stats_processed` for re-projection. For
local development, a fresh reindex may be simpler.

To confirm this at runtime against a live database, see
`.memory-bank/runbooks/runtime-verification.md` queries A (split-asset
detector, now qualified to `mirror` rows only) and B (refusal legitimacy
check).

---

## A `conversion` Transfer's Two Endpoints Are Never Merged, Even When They Look Mergeable

**Symptom:** A converting bridge's two assets (e.g. Ethereum DAI and Gnosis
native xDAI) stay as two separate `stats_assets` rows joined by one
cross-asset `stats_asset_edges` row, even though a naive read might expect
"this is clearly the same economic movement, why doesn't it merge like the
mirror case does?"

**Root cause:** This is the entire point of [ADR-011](adr/011-cross-asset-edges-and-per-transfer-linkage.md)
and is not a bug. `ensure_asset_for_transfer`'s `conversion` branch resolves
each endpoint independently via `lookup_token_asset` / `insert_stats_asset`,
and never calls `merge_assets`. Two contradiction guards exist specifically to
flag it when a `mirror` declaration or bad token data has caused the two
sides to *end up* being the same asset anyway
(`STATS_ASSET_LINKAGE_CONTRADICTION_TOTAL{kind="conversion_self_asset"}`), or
when a later mirror merge folds a pre-existing cross-asset edge into a
self-edge (`{kind="cross_asset_edge_collapsed"}`) — both are warn-and-continue
diagnostics, not corrections.

**Fix:** Do not "fix" two assets for one converting route as if it were
fragmentation. If the two sides genuinely should be one asset (i.e. the
bridge is not actually converting), the fix is on the indexer side: the
transfer constructor is declaring the wrong linkage.

---

## The `..Default::default()` Omission Silently Defers Every Transfer From An Indexer

**Symptom:** Every transfer from one specific bridge/indexer sits at
`stats_processed = 0` forever, both `src_stats_asset_id` and
`dst_stats_asset_id` stay `NULL`, and
`STATS_TRANSFERS_DEFERRED_TOTAL{reason="linkage_unknown"}` climbs steadily —
with no other symptom. The code that builds the transfer looks completely
ordinary.

**Root cause:** `crosschain_transfers::ActiveModel`'s `Default` impl leaves
every field `ActiveValue::NotSet`, including `asset_linkage`. A `NotSet`
column is *omitted from the INSERT column list*, so on first insert the
column takes the database's default — SQL `NULL` — even though nothing looks
wrong in the constructor. Avalanche's three transfer constructors originally
built with `..Default::default()` and did not set `asset_linkage`,
`stats_processed`, or an asset link at all, so there was no local cue a stats
column was missing.

**Fix:** Every transfer constructor must start from
`interchain_indexer_entity::new_transfer(linkage)`
(`interchain-indexer-entity/src/manual/`), which sets `asset_linkage`,
`stats_processed = 0`, and both asset columns to `NotSet`/`None` correctly,
then `..` the rest in from there — never from `Default::default()` directly.
This is a correct-default-path fix, not enforcement: `ActiveModel` is a
public struct with public fields, so a seventh site can still write
`ActiveModel { .., ..Default::default() }` and compile. The actual guard is
at the single write chokepoint, `message_buffer::persistence::flush_to_final_storage`:
it `debug_assert!`s that `asset_linkage` was `Set` (so this fires loudly in
the first test that flushes such a transfer, since tests build in debug) and
in release warns + increments
`STATS_TRANSFER_ASSET_LINKAGE_UNSET_TOTAL` + leaves the value unset, so the
row defers rather than being silently stamped with a guessed `mirror`. If you
add a new indexer, use `new_transfer` and expect a debug-build panic
immediately if you forget — that is the intended, loud failure mode.

---

## `stats_asset_edges`'s Regenerated Primary-Key Tuple Order Is Table-Column Order, Not PK-Declaration Order

**Symptom:** After regenerating entities
(`interchain-indexer-entity/src/codegen/stats_asset_edges.rs`), the
`Model`'s `#[sea_orm(primary_key)]` field order does not match the `PRIMARY
KEY (...)` clause in the migration SQL, and a `find_by_id((...))` call
written to match the SQL's column order fails to compile or resolves to the
wrong row.

**Root cause:** `sea-orm-cli generate entity` emits primary-key fields in
**table column order** (the order `\d stats_asset_edges` would print them),
not in the order they appear inside `PRIMARY KEY (...)`. Since
`bridge_id` was appended to the table by an earlier migration
(`m20260720_120000_add_read_filters_and_bridge_stats`) and
`src_stats_asset_id` / `dst_stats_asset_id` were appended after that by a
later one, the generated tuple is
`(src_chain_id, dst_chain_id, bridge_id, src_stats_asset_id, dst_stats_asset_id)`
— not the SQL declaration's
`(src_stats_asset_id, dst_stats_asset_id, bridge_id, src_chain_id, dst_chain_id)`
and not the historical `(stats_asset_id, src_chain_id, dst_chain_id,
bridge_id)` order either.

**Fix:** After any migration that changes `stats_asset_edges`'s columns,
regenerate entities and **read the generated `Model` struct** to derive the
`find_by_id` tuple order — never assume it matches the migration SQL or patch
an old tuple by inserting an extra element. `database.rs`'s
`create_or_update_stats_asset_edge` and any test calling `find_by_id` on this
entity must be re-derived this way every time the column set changes.

---

## AMB `replace_existing` Does Not Roll Back The Asset Graph, So Write-Once Does Not Protect A Replacement Row

**Symptom:** (Not yet reachable — AMB only ever declares `mirror` — but a
real hazard for any future bridge that emits `conversion` *and* has a
message-replacement path like AMB's collision handling.) A replaced
`crosschain_transfers` row's `asset_linkage` is not what an earlier flush for
the *displaced* body had declared, even though `asset_linkage` is supposed to
be write-once.

**Root cause:** the AMB `messageId`-collision path
(`message_buffer/persistence.rs`'s `replace_existing` filter and
`delete_replaced_messages`) deletes the parent `crosschain_messages` row
first; `ON DELETE CASCADE` removes its `crosschain_transfers` row with it, and
the replacement body is inserted as a **fresh row** with
`stats_processed = 0` and no asset link. Write-once protects a value already
stored *on a row*, not the identity of "this canonical key" across a
replacement — the asset graph built from the displaced body's tokens is not
rolled back either, because `stats_asset_tokens` is keyed by token, not by
transfer.

**Fix:** Not applicable today (no reachable case). If a future bridge
combines `conversion` transfers with a collision-replacement path, the
replacement row must re-declare `asset_linkage` from scratch exactly like any
new row — do not assume a prior flush's declaration survives a
`replace_existing` cycle.

---

## Stats Eligibility Is About Observability, Not Protocol Terminality

**Symptom:** A bridged token appears as two one-token `stats_assets` (one per
chain); or a processed transfer is later found with both token endpoints while
its assigned asset contains only one of them; or a whole chain pair is missing
from bridged-token and message-path stats even though canonical rows exist.

**Root cause:** two different kinds of incompleteness get conflated.

- *Protocol terminality* — AMB destination execution is terminal even when the
  source-chain request has not been observed yet. Accepting that
  destination-only transfer creates a singleton asset and marks the transfer
  processed; a later source-side upsert fills the nullable canonical columns but
  preserves `stats_processed` / `stats_asset_id`, so stats never reconsiders the
  now-complete pair.
- *Observability* — a message whose counterpart chain is not configured for its
  bridge can never be confirmed. Judging it by `status = Completed` defers it
  forever, so its data disappears from stats instead of being available as an
  opt-in slice.

**Invariant:** the stats layer decides eligibility from one question — *can the
missing evidence still arrive?* It can exactly when the chain that would produce
it is indexed **by that bridge** (it has a configured contract there). Nothing in
this rule may branch on bridge type. The full rationale, the indexer contract it
depends on, and the rejected alternatives are in
`adr/004-stats-observability-horizon-and-asset-union-find.md`.

- missing token endpoint, counterpart chain indexed → defer;
- missing token endpoint, counterpart chain unindexed → commit to what is known;
- missing destination confirmation, destination chain indexed → defer;
- missing destination confirmation, destination chain unindexed → count now.

The indexed-chain set comes from the **in-memory config**, per bridge. Do not
read it from `bridge_contracts`: startup backfill runs before
`upsert_bridge_contracts`, so a DB-derived set is stale exactly when backfill
needs it. The same set must reach live projection and both backfill candidate
queries — a divergence either loses rows or makes backfill loop forever.

**A bridge removed from the config is not the same as a bridge with no
contracts** (added 2026-07-28). `may_observe` answers `true` for a bridge *absent*
from the set (permissive: defer, and keep showing its rows) and `false` for a
bridge *present* with an empty set (restrictive: count now, hide its rows).
Removing a bridge from `bridges.json` must therefore commit nothing and hide
nothing — `upsert_bridges` never deletes the `bridges` row and nothing filters on
`bridges.enabled`, so the rows stay joinable and only their classification could
change. The branch is unreachable on the live path (no indexer ⇒ no flushes) but
**reachable on startup backfill**, which scans every `stats_processed = 0` row
regardless of which indexers run. `map.get(&bridge_id).is_some_and(..)` is the
plausible-looking bug here; it must be `map_or(true, ..)`.

**Counting and identity are separate concerns.** `stats_processed` guards
counting only: additive, exactly once, never reversed. Asset identity — linking a
newly known token endpoint, merging two asset components — is idempotent
maintenance that may re-run for an already-counted transfer. Filling a missing
side always requires a flush of that canonical key, so the live path must run
identity maintenance for every flushed key, not only for entries whose incoming
buffer item is `is_final`.

**Warning:** never reset `stats_processed` after enrichment. `stats_asset_edges`
updates are additive and would double count the previous projection. Late repair
must go through identity maintenance, never through re-counting.

**Consequence to expect:** a transfer counted while its destination chain was
unindexed stays counted after that chain is added, even if it turns out the
movement never completed. That is an accepted inaccuracy for the opt-in
unindexed slice, not a bug. A transfer whose counterpart chain *is* indexed but
whose evidence is permanently lost (AMB `messageId` collision, history older than
the configured start block) stays deferred forever by design — a marker-zero row
with a NULL endpoint is not a backfill backlog.

To confirm this at runtime against a live database, see
`.memory-bank/runbooks/runtime-verification.md` queries D (deferred
transfers, classified by reason) and E (unindexed-chain edges).

---

## Recoverable Message Fields Are Not A "Never Mirror" Case

**Symptom:** For a message arriving from a chain the bridge does not index,
`crosschain_messages.sender_address`, `recipient_address`, and `payload` were
all NULL even though the `ReceiveCrossChainMessage` (or
`MessageExecutionFailed`) log the destination chain delivered carries all
three directly. On a live database this was 100% of unindexed→indexed
messages (13,865 rows on one bridge), versus 0% of indexed-source messages.
It looked intentional because a regression test asserted the NULLs as an
invariant.

**Root cause:** `SourceData::from_receive` / `from_execution` in
`indexer/avalanche/consolidation.rs` built with `..Default::default()`,
discarding all three fields — even though the very same `TeleporterMessage` is
read a few lines away in the same function, for payload classification and
ICTT reconstruction. This traces back to `4c7198d1` (the `SourceData` block was
byte-identical on `main` for a long time), but commit `9329320c` mistakenly
*codified* it: it added a test and a comment asserting the NULLs as correct,
borrowing ADR-003's "never mirror an unknown side" language and misapplying it
to fields that are not mirroring at all.

**The line ADR-003 actually draws:** ADR-003 forbids copying *one side's*
value into the *other side's* column when the true value for that side is
genuinely unknown and directionally ambiguous — its motivating case is the AMB
calldata `_token`, which means the source or the destination token depending on
which mediator function was called, so there is no way to know which side it
belongs to. Reading `originSenderAddress` / `destinationAddress` / `message`
out of a delivered, Warp-verified ICM message is not that: it is an
unambiguously named field the message carries **about itself**, observed from
an equally authoritative point (the destination chain's own receipt). The test
is whether a value is *ambiguous* or merely *late*. `src_tx_hash` is the one
field this reasoning does not rescue: it is a fact about a transaction on a
chain never observed, and no field anywhere carries it — it must stay NULL in
every fallback path.

**Fix:** `from_receive` and `from_execution`'s `Failed` arm now populate
`sender_address`, `recipient_address`, and `payload` from the delivered
`TeleporterMessage`; `from_execution`'s `Succeeded` arm is unchanged because
`MessageExecuted` carries only `messageID` + `sourceBlockchainID` — genuinely
nothing to recover there. This is the same "fill it if any single indexed
chain's events carry it" rule ADR-004 Decision 4 already states for
`crosschain_transfers` sides, generalized to `crosschain_messages` fields; see
that ADR's Decision 4.

**Before writing off a NULL as "the other side is unknown," check whether the
value is actually ambiguous or just sitting in an event you haven't read yet
in this code path.**

**Operational consequence:** this fix changes `stats_chains` unique-user
counts. `unique_message_users_count` counts distinct non-NULL
`recipient_address` values grouped by `dst_chain_id`
(`STATS_CHAINS_MESSAGE_USER_COUNTS_SQL` in `database.rs`, formerly
`select_stats_chains_message_user_counts` before ADR-009's bridge-qualified
rewrite); with
`recipient_address` NULL for every unindexed-source message, that chain's
count was silently deflated (one production chain showed 23 against 13,865
uncounted completed incoming messages). After this fix and a stats rebuild,
operators will see the number jump — that is a correction, not a bug.

---

## `recipient_address` On A Terminal `crosschain_messages` Row Can Never Be Patched Later

**Symptom:** A message's `recipient_address` stays NULL forever even after its
source chain is later added to the bridge config and the real `send` event
(carrying the correct value) is indexed — while `sender_address` and `payload`
*do* get filled in by that same later flush.

**Root cause:** `crosschain_messages_on_conflict` (`message_buffer/persistence.rs`)
does not apply one merge policy to all columns. `dst_chain_id`, `dst_tx_hash`,
and `recipient_address` use `keep_existing_if_terminal`: once `status` is
`completed`/`failed`, the **stored** value is kept unconditionally and the
incoming flush's value for that column is discarded outright — even if the
stored value is NULL and the incoming one is not. `sender_address`, `payload`,
and `src_tx_hash` instead use `prefer_incoming`
(`COALESCE(EXCLUDED.col, stored.col)`), which fills a NULL from a later flush
regardless of terminal status.

**Fix / implication:** a NULL `recipient_address` written on the row's first
terminal flush is **permanent** — there is no later opportunity to backfill
it, unlike `sender_address`/`payload`, which self-heal once a real `send`
arrives even if left NULL initially. This is exactly why the fix above must
populate `recipient_address` at first write for the unindexed-source fallback
path, not lean on "a later `send` will patch it": for this one column, that
assumption is false. If a future change needs `recipient_address` to be
correctable after terminal status, it requires either a different conflict
policy for that column or an explicit reconciliation path — the existing merge
will silently discard the correction.

---

## `pending_messages` Retention for Unconfigured Counterparts Is Load-Bearing, Not a Leak

**Symptom:** `pending_messages` grows and plateaus rather than draining to
zero, even long after catch-up finishes — most visibly for a bridge running
with `process_unknown_chains: true` against subnets it does not configure. A
live run on Avalanche bridge 2 (C-Chain + Numine configured,
`process_unknown_chains: true`) showed roughly 20k cold-tier rows with the
oldest row's timestamp not moving between snapshots.

**Root cause:** Removal from `pending_messages` is gated on **protocol
finality**, not on "has this key been flushed." A message flushed as
`Partial` keeps its buffered cold-tier row — permanently, if its counterpart
chain is unconfigured for the bridge. This is deliberate, not an oversight:

- consolidation reads only the buffered state for a key; it has no path to
  rehydrate a canonical row back into the buffer
- `Consolidate for Message`'s `consolidate()` refuses to proceed for a
  *configured* source chain with no `send` event yet
  (`(None, false) => Ok(None)` in `consolidation.rs`) — it will not fabricate
  a message from a destination-only view when the source chain could still
  produce one
- the retained cold-tier row is exactly what makes adding a chain to a
  bridge later **safe without rescanning the already-indexed chain**, whose
  checkpoint has already moved past the relevant blocks — the buffered row is
  the only place the destination-side information still lives

The asymmetry worth remembering: `SourceData::from_send` only consumes seven
fields off the `send` event, and the canonical row already stores every one
of them. So the retained buffer entry is not needed because information is
missing — it is needed because nothing ever arrives to **trigger**
re-consolidation for that key once its source chain is genuinely never
going to produce a `send`.

**Fix:** Do not treat a non-draining `pending_messages` count as a leak by
itself. Distinguish "still catching up" from "permanently retained": query the
oldest `updated_at`/`created_at` per `(bridge_id, chain_id)` twice, separated
by time, once catch-up has converged — if it has not moved and the message
count matches "one-sided messages whose counterpart chain is unconfigured,"
that is expected. If a chain is later added to a bridge's contracts, do not
attempt to clear or rescan these rows preemptively; the buffered entries pick
up the new configuration correctly once new events restore them into the hot
tier.

To confirm this at runtime against a live database, see
`.memory-bank/runbooks/runtime-verification.md` query G (`pending_messages`
backlog trend).

---

## `bridge_contracts` Is Only A Diagnostic Proxy For Runtime Membership

**Symptom:** A chain that is clearly indexed (or clearly not) for a bridge
disagrees with what `bridge_contracts` shows for that `(bridge_id, chain_id)`
pair.

**Root cause:** `bridge_contracts` is populated by `upsert_bridge_contracts`
at startup, which is intentionally sequenced **after** the stats backfill
pass (see `gotchas.md` / `stats-projection.md` on why `IndexedChains` must
come from in-memory config, never this table). Two effects follow:

- **under-populated during startup backfill:** the table has no rows for the
  current run yet exactly when backfill needs an accurate indexed-chain set
- **permanently over-populated after a chain is removed from a bridge:** no
  code path deletes a `bridge_contracts` row when `bridges.json` drops a
  contract, so the table keeps reporting a chain as configured long after it
  stopped being indexed

**Fix:** Treat `bridge_contracts` as useful for diagnostics and joins, never
as the authoritative "is this chain indexed for this bridge" answer. The
authoritative answer is always `IndexedChains::may_observe`, built once at
startup from the in-memory bridges config
(`interchain-indexer-logic/src/stats/indexed_chains.rs`,
`interchain-indexer-server/src/server.rs`). If a diagnostic query needs the
concrete configured set, prefer `IndexedChains::chain_ids_for(bridge_id)` /
`configured_pairs(...)` semantics as the reference, not a raw
`bridge_contracts` scan.

`.memory-bank/runbooks/runtime-verification.md` spells out this caveat in
full for the queries that join against `bridge_contracts` (D, E).

---

## `just test` / `just test-with-db` Silently Target The Dev Database

**Symptom:** Running `just test` (or `just test-with-db`) appears to pass or
fail against unexpected data, or interferes with a locally running dev
Postgres instance rather than an isolated test database.

**Root cause:** `justfile` computes `DATABASE_URL` from `DB_HOST`/`DB_PORT`
(defaulting to `localhost:5432`, the dev database's usual address) and
`export`s it, which **overrides** any `DATABASE_URL` already set in the
calling shell's environment. `just test-with-db` does start a separate
Postgres on `TEST_DB_PORT` (default `9433`) and reassigns `db-port`/`db-name`
for its own recipe invocation — but any direct `just test` call, or a
shell that already exported a different `DATABASE_URL` expecting it to be
honored, silently loses that value.

**Fix:** For a self-contained run, prefer `just test-with-db`, which manages
its own disposable Postgres end to end. For a targeted single-test run against
a specific database, invoke `cargo test` directly with an explicit
`DATABASE_URL=...` rather than going through `just test`, since the recipe
recomputes and exports the variable regardless of what the shell already set.
`just test-with-db` also runs its underlying `cargo test` as one invocation
across the workspace; a failure aborts that run rather than continuing to
exercise unrelated crates, so a single failing test elsewhere in the workspace
can stop you from seeing results for the crate you actually care about — scope
with `cargo test -p <crate>` when you only need one crate's tests.

---

## Two Pre-Existing `avalanche-e2e` Failures Are Environmental, Not Regressions

**Symptom:** Running the full `avalanche-e2e` suite
(`cargo test --package interchain-indexer-server --features avalanche-e2e --
--ignored --nocapture`) reproducibly fails exactly two tests out of nine,
independent of which commit is checked out.

**Root cause:** Both reproduce identically on `main` and are unrelated to any
in-flight change:

- `test_home_chain_does_not_override_strict_unknown_filter` polls for a
  `chains`/blockchain-ID-mapping row that `blockchain_id_resolver.rs` will
  never persist for its scenario: the resolver only writes a mapping when
  `process_unknown_chains` is set or the chain already exists, and this test
  deliberately configures neither. A test/contract mismatch predating any
  recent branch by several releases, not a network problem (the live
  Avalanche Data API was independently confirmed reachable and correct).
- `test_icm_and_ictt_are_indexed` races a checkpoint write in `log_stream.rs`:
  the realtime cursor is persisted when the catch-up loop exits, and this
  test forks both chains exactly at the event block, so there is no catch-up
  range at all — the checkpoint reports "done" before the realtime fetch of
  that very block has actually been handled. The test's readiness check is
  checkpoint equality, so it queries too early and fails as either
  `message not found` or `status Initiated` depending on scheduling. It is the
  only test in the suite with both sides forked at the event block *and* a
  checkpoint-based wait, which is why the other e2e tests are unaffected.

**Fix:** Do not chase these as regressions when validating a change against
`avalanche-e2e` — confirm they were already failing on `main` first. Fixing
either is a pre-existing-bug task, not part of feature work that happens to
touch nearby code: the resolver mismatch is fixable from either the resolver
or the test's scenario; the checkpoint race needs the catch-up-exit write in
`log_stream.rs` to not precede the realtime fetch it claims to cover, or the
test's readiness check to wait on something other than checkpoint equality.

---

## Token Identity In `stats_asset_tokens` Is The ICTT Contract Address, Not The Wrapped ERC-20

**Symptom:** Two chain-local token rows for the same `stats_asset` show the
identical token address, and it looks like the split-asset detector should
have flagged it but did not.

**Root cause:** This is intentional modelling, not a defect. Avalanche ICTT
transfers key chain-local token identity by the TokenTransferrer contract
address (the Home/Remote bridge contract), not by the wrapped ERC-20 the
contract wraps. When Home and Remote happen to be deployed at the same
address via CREATE2, the two chain-local rows for that asset legitimately
carry the same address — this is one asset observed on two chains, not two
assets that collided. The owner confirmed this modelling is intended
(observed on Avalanche NUMI/WTTC in a live run).

**Fix:** Do not "fix" a same-address pair across two chains in
`stats_asset_tokens` as if it were a bug — the split detector (`stats_asset_id`
per endpoint disagreeing) correctly does not flag it, because it is not a
split. If a genuine split is suspected, verify via the split detector
described in `gotchas.md`, "Stats Asset Mapping Conflicts Merge; Only
Same-Chain Collisions Skip," rather than by eyeballing address equality.

---

## ICTT Can Register Multiple Remote Contracts On One Remote Chain

**Symptom:** A second legitimate ICTT Remote on an already represented chain
hits the stats asset's one-token-per-chain guard, even though both transfers
are lock/mint transfers of the same home asset.

**Root cause:** ICTT does not enforce one Remote per blockchain. The Home's
registration and collateral accounting are keyed by `(remoteBlockchainID,
remoteTokenTransferrerAddress)`. Its registration guard rejects a duplicate
pair, and rejects a Remote on the Home's own chain; it does not reject a second
Remote address on another chain. Standard `ERC20TokenRemote` is itself an
ERC20 contract, so two deployments have two token addresses while representing
the same home asset. This does not require changing the backing token of an
existing Home, or replacing code at an existing Remote address.

**Implication:** Under the current transferrer-address identity convention,
`Home@A → Remote1@B` followed by `Home@A → Remote2@B` reaches the same-chain
mapping refusal in `stats/projection.rs`. Calling the second transfer a
conversion merely to avoid the constraint is not justified by standard ICTT
semantics. Supporting this topology needs an explicit asset-model decision.

Verified against Avalanche documentation and Ava Labs source on 2026-09-15:

- [ICTT design](https://docs.avax.network/academy/avalanche-l1/erc20-bridge/02-avalanche-interchain-token-transfer/02-bridge-design).
- [Home registration checks](https://github.com/ava-labs/icm-services/blob/b952c604bdf403b847ae88bb2e2e31f13627572e/icm-contracts/avalanche/ictt/TokenHome/TokenHome.sol#L158-L209).
- [ERC20 Remote implementation](https://github.com/ava-labs/icm-services/blob/b952c604bdf403b847ae88bb2e2e31f13627572e/icm-contracts/avalanche/ictt/TokenRemote/ERC20TokenRemoteUpgradeable.sol#L72-L89).

---

## Upgrading Unknown Chains to Proper Bridges

**Symptom:** You have partial messages (unknown source chain) and want to properly index that chain pair.

**Root cause:** Messages from unknown chains are indexed with `init_timestamp = last_update_timestamp` and no `src_tx_hash`. Re-indexing the source chain alone won't "upgrade" existing messages — the upsert would overwrite destination-side data with incomplete source-only data.

**Procedure:**

1. **Create a new bridge** for the chain pair (e.g., A ↔ C) with proper contracts config
2. **Update the original bridge** to stop processing the now-configured pair:
   - set `process_unknown_chains: false`
   - set `home_chain_id: null` (or remove `home_chain_id`) for strict mode
3. **Delete partial messages** from the original bridge (`DELETE FROM crosschain_messages WHERE bridge_id = X AND src_chain_id = C OR dst_chain_id = C`)
4. **Restart** — the new bridge indexes A ↔ C with full data

**Production model:**

```json
[
   {
      "name": "A-B strict bridge",
      "process_unknown_chains": false,
      "home_chain_id": null
   },
   {
      "name": "A-C strict bridge",
      "process_unknown_chains": false,
      "home_chain_id": null
   },
   {
      "name": "Monitoring bridge",
      "process_unknown_chains": true,
      "home_chain_id": 43114
   }
]
```

**Key insight:** Don't try to incrementally upgrade partial messages. Clean delete + fresh re-index is simpler and safer.

---

## Config Env Overrides: Null Replaces, JSON Quoting, Zero-Padded Numbers

Traps in the `INTERCHAIN_INDEXER_CHAINS*` / `INTERCHAIN_INDEXER_BRIDGES*`
env-override layer (`env_merge.rs`, see the README section "Overriding
chains.json / bridges.json via environment"):

**`null` replaces the value, never removes the key.**
`INTERCHAIN_INDEXER_BRIDGES__1__API_URL=null` yields `"api_url": null` in the
merged JSON — the key stays. This is deliberate: fields like `api_url` are
`Option` without `#[serde(default)]`, so key removal would cause
`missing field` errors. `null` for a whole entry
(`INTERCHAIN_INDEXER_CHAINS__137=null`) is a startup error — deletion via env
is not supported.

**A literal string that is valid JSON needs JSON-string quoting.**
Values are parsed as JSON first, falling back to a plain string. `NAME=123`
injects the *number* 123 and fails the typed parse for a string field; use
`NAME='"123"'` for the string `123`. Same for literal `true`/`false`/`null`
strings.

**Zero-padded numbers fall back to strings.**
`06` is not valid JSON (leading zero), so a value of `06` becomes the string
`"06"` and fails the typed parse for numeric fields. Write `6`. (Key *path
segments* like `…__CONTRACTS__100__<addr>__06` are more forgiving — they are
coerced with integer parsing — but don't rely on it.)

Debugging tip: serde errors after merging reference the merged JSON, not the
offending env var. The `applied config env override` info logs printed before
deserialization list every applied var and its JSON path; overrides that
replace an existing value emit an additional info line identifying the
replaced path (`config env override replaced an existing value`). Raw config
values never appear at info level (RPC URLs may embed API keys); enable debug
logging to see the old/new values of replacements.

---

## Former Raw Cursor Fields Are `reserved` — Never Un-Reserve Them

Until 2026-11 the list requests (`GetMessages*Request`,
`GetTransfers*Request`, `GetBridgedTokensRequest`, `GetChainsStatsRequest`)
also accepted raw pagination cursor fields (`timestamp`, `message_id`,
`bridge_id`, `index`, `direction`; `asset_id`, `name`, `name_blank`,
`count`; `chain_id`) for `api.use_pagination_token=false`. The setting and
the fields are gone; each request message reserves the old field numbers
**and names**, so protoc rejects any attempt to reuse them.

The names matter, not just the numbers: generated HTTP routes silently drop
undeclared query params (next gotcha). An old raw-mode client URL such as
`?bridge_id=2&direction=next` is ignored today (the client gets page 1). If a
field named `bridge_id` or `chain_id` came back with *filter* semantics, that
same URL would silently become a filter.

Use the read-filter vocabulary instead: `home_chain_id`,
`counterparty_chain_ids`, `bridge_ids`, `chain_ids`. The only cursor in either
direction is `page_token`. Every list response uses the shared cursor message
`Pagination { page_token }`, and its removed fields are reserved too.

---

## Unknown Query Params Are Silently Ignored by Generated HTTP Routes

`#[actix_prost_macros::serde]` expands to a plain
`#[derive(serde::Serialize, serde::Deserialize)]` **without**
`deny_unknown_fields` (verified in actix-prost-macros 0.3.1), so the
generated HTTP routes drop query parameters that are not declared proto
fields. Consequence: an endpoint cannot reject a filter it does not declare —
clients passing an unsupported filter would silently receive *unfiltered*
data, which for per-frontend slicing means leaking other bridges'/chains'
rows.

Pattern for the read-API filters: declare the field in proto even when the
endpoint cannot honor it yet, and return
`Status::invalid_argument("<param> is not supported by this endpoint yet")`
for non-blank values.

**Cluster routes are the deliberate exception.** `/api/v1/clusters/{cluster_id}/…`
request messages do not declare `home_chain_id`, `counterparty_chain_ids` or
`include_unindexed_chains`: the cluster preset supplies them, and a client
sending them gets them silently ignored. That is safe only because the result
stays bounded by the cluster. `bridge_ids` is declared, as a client selection
that `narrow_bridges` intersects with the cluster's own bridges (a disjoint
selection is an empty response, never "all bridges"). Never add one of the
other three to a `GetCluster*Request` message — the preset would become
client-overridable.

---

## SeaORM `insert_many` Cannot Mix Set and NotSet for the Same Column

**Symptom:** Mock DB seed fails with `null value in column "init_timestamp"
violates not-null constraint` even though some ActiveModels use
`..Default::default()` (expecting the PostgreSQL `DEFAULT now()`).

**Root cause:** In a single `Entity::insert_many([...])` batch, if any model
has `Set(init_timestamp)`, SeaORM includes that column for every row. Models
that left it `NotSet` then insert SQL `NULL` instead of omitting the column
(so the DB default never applies).

**Fix:** Split into separate inserts — one batch that relies on DB defaults,
another that explicitly `Set`s timestamps — or set the column on every model
in the batch.

---

## `abi_decode_validate` Does Not Reject Trailing Bytes

**Symptom:** Decoding a payload with garbage appended after a valid ABI
encoding still succeeds.

**Root cause:** `alloy_sol_types::SolValue::abi_decode_validate` only
type-checks the tokens it reads (correct offsets, correct word count for the
declared type); it does not verify that the input slice was fully consumed.
Non-canonical offsets and trailing bytes both pass silently.

**Fix:** Add an explicit canonicity round trip — re-encode the decoded value
(`decoded.abi_encode()`) and compare it byte-for-byte to the original input.
This is the layer that actually rejects trailing bytes and non-canonical
encodings. See `interchain-indexer-logic/src/indexer/avalanche/ictt_payload.rs`
(`decode_transferrer_message` / `decode_inner`) for the pattern — it matters
here because a false-positive ICTT payload decode would fabricate a bogus
`crosschain_transfers` row from an arbitrary ICM message.

---

## A Checkpoint Certifies Scanning, Not Correctness

**Symptom:** `indexer_checkpoints` shows a chain fully caught up, and
`GET /api/v1/status/indexing` reports `catchup_progress_percent: 100` — while
messages from blocks inside that range are missing from the database.

**Root cause:** A checkpoint records that `eth_getLogs` returned successfully for
a range, plus gaps between known blocks inferred as "scanned but empty". It has
never meant "every covered block was processed without errors". A range that was
fetched and then failed downstream leaves no hot barrier, so a later successful
item moves the frontier straight across it.

**Fix:** Read the two records together. Completeness lives in `indexer_failures`
(the failed-range ledger), not in the cursors — the percentage is the *scanned*
share and reaches 100% with holes still open, by design. The API payload reads
both for you: `catchup_complete` is `catchup_progress_percent == 100.0 &&
failed_blocks == 0`, so `catchup_progress_percent: 100` with
`catchup_complete: false` is the shape this gotcha produces, and `failed_blocks`
is the field that says how much. Operationally, alert on
`interchain_indexer_oldest_open_hole_age_seconds`: the retry pass is the only
recovery path, so a hole that stops draining is invisible otherwise.

**The converse does not hold**, and `catchup_complete: true` inherits the
limitation whole. `failed_blocks == 0` means "nothing was recorded", not
"nothing was lost". A failure only becomes a row if it reaches the
driver as a `BatchError`, so an error a handler swallows is invisible — and worse,
a replay covering that range reads as success and `resolve`s an existing hole.
Malformed input is skipped as data quality on purpose (a log without
`transaction_hash`, an event without `topic0`, a failed token-enrichment decode),
and `resolve` runs before the mutation is durable. When adding an indexer or an
event handler, propagating the failure is what buys you the guarantee; nothing
else does. See ADR-005 and
`.memory-bank/research/indexing-gaps-retries-and-checkpoint-safety.md`.

---

## The Failure Ledger's Healthy Path Is DB-Free Only Because One Process Owns A Bridge

**Symptom:** Running two replicas against the same database appears to work, then
produces overlapping `indexer_failures` rows, over-reported `failed_blocks`, and
holes that resolve on one replica while another still believes they are open.

**Root cause:** `FailureLedger` keeps an in-memory set of `(bridge_id, chain_id)`
pairs known to have open holes, so a successful batch on a healthy chain performs
**zero** database statements. That cache may be stale-*true* (one redundant
query, harmless) but must never be stale-*false* — which holds only while a single
process indexes a given bridge. `failed_blocks` also sums row widths directly,
which is exact only because rows for a pair are disjoint and non-adjacent, an
invariant maintained by merge-on-write within one writer.

**Fix:** Keep one replica per bridge. The assumption was already implicit in
checkpointing (`LEAST`/`GREATEST` upserts tolerate concurrency but do not make it
correct); the ledger simply gives it a second consumer. If multi-writer ever
becomes real, the ledger needs a database-level non-overlap constraint
(`EXCLUDE USING gist`) before the cache can be trusted.

---

## Failure Rows Are Coverage Sets, Not Stable Retry Tasks

`record_indexer_failures` merges overlapping **and adjacent** ranges with
`attempts = max(existing attempts) + 1`. Recording two failed halves therefore
reconstitutes the parent; it does not preserve a retry split. During replay,
recording a narrow `BatchError.attributed` inside an existing wide row also
leaves the wide coverage intact. Only a successful `resolve` subtracts blocks.

`resolve_indexer_failures` resets every affected remainder to `attempts = 1`
while retaining the parent's timestamps. Thus `attempts` is neither a lifetime
retry count nor the number of times each block was attempted. A retry policy
derived only from `batch_size` and this counter can repeatedly revisit coarse
widths after successful partial recovery. Any adaptive-width change must
account for the **current remainder's width** and the reset semantics together.

`retry_scheduler.rs` now emits one virtual chunk at a time under the shared
budget, so singleton replay retains memory proportional to open ledger rows,
not failed blocks. The coverage-set limitation remains: only `resolve` removes
blocks and `attempts` is still approximate after union/difference.

The adaptive retry scheduler accounts for these contracts with sticky in-memory
width, progress confirmed only by successful `resolve`, and reconciliation by
coverage overlap rather than DB row identity. Sources:
`interchain-indexer-logic/src/database.rs`
(`record_indexer_failures`, `resolve_indexer_failures`),
`interchain-indexer-logic/src/indexer/range_driver.rs`, and ADR-005.

---

## A Retry Cursor Over Only Due Rows Can Revisit The Same Prefix Forever

The old cursor over a pre-filtered due queue could starve interval tails. The
adaptive scheduler instead reconciles the full open snapshot each tick and
retains an active frontier per interval; ready sessions are selected round-robin
by stable local id. A missing target still consumes its position, so it cannot
pin a chain ahead of ready work elsewhere.

Related, and also fixed: continuous adjacent forward failures used to keep
updating one merged row's `updated_at` more often than its backoff expired, so
that row never became due at all. A row's `attempts`/`updated_at` are now read
exactly once, when the scheduler first bootstraps a session for it;
reconciliation afterwards inherits that session's own `next_due_at` and ignores
live DB values, so new records cannot postpone an already scheduled sweep
(`retry_scheduler.rs::reconcile`, pinned by
`changed_db_attempts_and_timestamp_do_not_reschedule_an_existing_session`).

What a stable finite-backlog convergence claim still excludes is the opposite
case: failures arriving faster than `max_chunks_per_pass` can replay them. A
frozen sweep end guarantees each *started* sweep finishes, not that replay keeps
up with an unbounded incoming stream.

Sources: `interchain-indexer-logic/src/indexer/range_driver.rs`
(`run_retry_tick`, `run_retry_tick_at`, `retry_chunk`),
`interchain-indexer-logic/src/indexer/retry_scheduler.rs`,
`interchain-indexer-logic/src/indexer/failure_ledger/policy.rs`, and
`interchain-indexer-logic/src/database.rs::record_indexer_failures`.

## External indexer_failures Writers: Ledger Cache And Scheduler Width (Fixed)

**Symptom (before the fix):**

- A failure row inserted by someone other than this process's
  `FailureLedger::record` (a rescan, manual SQL, another process) was replayed
  forever: the retry tick reported its chunk as resolved, yet the row stayed
  because `resolve` short-circuited with no SQL on a pair absent from
  `pairs_with_holes`.
- A fresh row inserted over just-resolved coverage inherited the old session's
  tiny width. Resolving a singleton `[100,100]` (width 1), then inserting
  `[100,1000099]` before the next snapshot, made the whole range replay one
  block per chunk: about 87 days for 1M blocks at eight chunks per minute.

**Root cause:**

- The in-memory "pairs with holes" cache is only updated by this process's own
  `record`, so a row written elsewhere is invisible to `resolve`.
- `RetryScheduler::reconcile` matches new rows against the previous tick's
  in-memory `coverage`, including coverage already removed by successful
  `resolve` calls, and inherits the parent's width. `finish_sweep` resets
  failure count and backoff on progress but never restores width.

**Fix:**

- `RangeDriver::run_retry_tick_at` calls `FailureLedger::note_open` for every
  pair of a successfully read snapshot, before any `resolve` of that tick.
  `note_open` is a `bump_epoch`, so it also stops an in-flight `resolve` from
  clearing the pair.
- `RetryScheduler` records chunks resolved through `report_outcome` in
  `resolved_since_snapshot`; `reconcile` takes that list and ignores a parent
  whose overlap with the row is entirely covered by those chunks, so the row
  starts a fresh session. A genuine remainder keeps the inherited adaptive state.

**Residual limitation:** blocks resolved by the forward path (not via
`report_outcome`) are not in the list. External writers should stay below the
realtime cursor and out of unscanned catch-up.

**Do not:**

- remove the `note_open` call or move it after the chunk loop's `resolve` calls;
- "simplify" the parent filter back to plain `overlaps`;
- clear `resolved_since_snapshot` anywhere but `reconcile` (a failed `open`
  never reaches `begin_tick` and must leave the list intact).

Sources: `interchain-indexer-logic/src/indexer/failure_ledger/mod.rs`
(`note_open`), `interchain-indexer-logic/src/indexer/range_driver.rs`
(`run_retry_tick_at`), `interchain-indexer-logic/src/indexer/retry_scheduler.rs`
(`report_outcome`, `reconcile`, `has_unresolved_overlap`).

## Token Cache Writers W1, W3 And Admin Invalidation Share The Per-Key Mutex

Three paths write the `TokenInfoService` cache of a token, and the cache has no
TTL for positive entries: W1 (background metadata upsert,
`persist_fetched_token`), W3 (request-time icon refill, `update_token_icon`:
DB write, DB read, stats propagation, then a cache patch with its own argument)
and the admin `invalidate_cached`. Invalidation alone does not fence W3: if W3
has written U to the DB and the admin commits A and invalidates, a read can
refill the cache with A before W3 resumes, and W3 then patches that entry back
to U while the DB keeps A. The divergence lasts until a restart. So all three
paths take the same per-key mutex (`get_lock_for_key`):

- The fast path of `get_token_info` returns a cached model directly only for a
  native token or a non-empty icon. Everything else (an ERC-20 without an icon)
  takes the mutex, so W3 runs under it.
- W1 publishes the `RETURNING` row of its upsert under the same mutex and runs
  `propagate_token_info_to_stats_tables` after releasing it.
- `invalidate_cached` removes the entry under the mutex, strictly **after** the
  admin transaction has committed.

**Do not:**

- take the mutex inside `update_token_icon` or `fetch_icon_if_needed`: their
  only caller, the slow path, already holds it, and the tokio `Mutex` is not
  reentrant (a self-deadlock);
- take the per-key mutex, or call `get_token_info`, while a DB transaction that
  holds a `tokens` row lock is open. W1 and W3 hold the mutex while they wait on
  that row, so the transaction would wait for the mutex and the mutex holder for
  the row: an application-level deadlock PostgreSQL cannot see;
- hold a `parking_lot` guard across an `.await`;
- "simplify" the handler's spawned invalidation into an inline `.await`: the
  invalidation can wait for a request-time Blockscout lookup (up to ~15 s), and a
  handler future dropped meanwhile (client reset, gRPC deadline) would skip it,
  leaving a committed change invisible in this process's cache. Dropping the
  `JoinHandle` of a spawned task does not cancel the task.

**Guarantee boundary:** a request that starts after a successful admin call sees
the database value. A request concurrent with the call may see either value. The
guarantee is per process: another process serving the API on the same database
keeps its cache until it restarts.

Test: `token_cache_db_delayed_icon_refill_cannot_overwrite_an_admin_write` in
`interchain-indexer-logic/src/token_info/service.rs` stops W3 after its DB write
(a second connection holds the linked `stats_assets` row) and asserts that the
invalidation waits for it. Restoring the old fast path makes it fail.
Sources: `interchain-indexer-logic/src/token_info/service.rs`
(`get_token_info`, `persist_fetched_token`, `invalidate_cached`,
`fetch_icon_if_needed`, `update_token_icon`),
`interchain-indexer-server/src/services/admin/mod.rs` (`apply_token_icon`).

---

## The AMB Scan Floor Is The `amb_proxy` Contract's `started_at_block`

**Symptom:** Lowering `omnibridge_mediator`'s `started_at_block` in
`config/omnibridge/bridges.json` changes nothing — no earlier history is scanned,
and the progress endpoint's denominator does not move.

**Root cause:** AMB declares two contracts per `(bridge, chain)`, but one log
stream covers both addresses, and its floor comes from the `amb_proxy` entries
alone. In the shipped config the mediator's value sits ~7.4M blocks below the
proxy's on chain 1, so taking `min` across a chain's contracts would understate
the scan floor by that much.

**Fix:** Change the `amb_proxy` value to reach earlier history. Do not add a
second place that derives a floor: `ChainPlan`/`plan_bridge`
(`interchain-indexer-server/src/indexers.rs`) is the one selection rule, and the
progress denominator, the running indexer's `genesis_block` and the startup
floor reconciliation all read it. The rule is `min` over the contracts of the
kind that drives the scan — `amb_proxy` for AMB, all of them otherwise — and
`min` rather than "the first one" because several versions of the same kind is
how a contract upgrade is expressed. An AMB chain with no `amb_proxy` yields no
floor at all rather than falling back to the mediator's: it cannot be indexed,
and a plausible number for a scan that never runs is worse than none.

A mediator floor *above* the proxy floor is legal — AMB-only operation indexes
messages without transfers — and both directions of divergence are warned about
once at startup by `log_amb_floor_divergence`. A chain with **no** mediator is
also legal and still indexed; a mediator that *is* configured but has a broken
ABI stays fatal, because that is a config error rather than a choice.

Operator-facing semantics of changing `started_at_block` — what is rescanned,
what the reported progress does, and why a failed floor reconciliation is a
`warn` — are in `README.md` → "Changing `started_at_block` on a live
deployment". Keep the two in step: the README is what an operator reads before
editing a live config.

---

## A Contract Version Is `(address, block)`, Not `address`

**Symptom:** Adding a second entry for a contract in `bridges.json` — same
address, higher `version`, a `started_at_block` where the implementation
changed — changes nothing, or events stop decoding after that block.

**Root cause:** An AMB proxy is upgraded **behind the same address**. That is
what `bridge_contracts`' `UNIQUE(bridge_id, chain_id, address, version)` and its
`started_at_block` column ("needed to select proper contract for the concrete
block") are for. Address alone cannot identify the implementation, and neither
can `topic0`: it hashes the event signature, which does **not** include which
parameters are `indexed`, so two versions can share a topic and still decode
differently.

**Fix:** Resolve at decode time by `(address, block)` —
`AbiRegistry::resolve_log`. A version is in force from its `started_at_block`
until the next one's; the last is open-ended.

Deliberately *not* fixed by splitting the `eth_getLogs` call into per-version
windows. The fetch filter stays a union over every address and every version,
because narrowing the fetch would have to be mirrored exactly by the retry path,
and a replay whose filter is narrower than the forward scan resolves holes it
never re-read — the same class as the Avalanche multi-contract filter bug.
Version selection at decode costs one lookup and adds no cross-path invariant.

Consequence to watch: a log whose topic belongs to a *different* version window
than its block is dropped. That is correct only if the configured boundaries are
right, so it is counted by
`interchain_indexer_amb_logs_dropped_wrong_version_total` and warned about.
Non-zero means a `started_at_block` disagrees with the chain and real events are
being discarded — with no ledger row, because the blocks were scanned.

---

## One Scanner Per `(bridge, chain)`, Never One Per Contract

**Symptom:** A chain with more than one configured contract loses a block range
after a restart. No `indexer_failures` row, no RPC error, no gap in any log —
the checkpoint simply sits above blocks that were never scanned for one of the
addresses.

**Root cause:** `indexer_checkpoints`, `indexer_failures` and the progress API
are all keyed `(bridge_id, chain_id)`. Give a chain two independent scanners and
they share one scan frontier while each covers only part of the address set.
Catch-up completion is the sharpest form: `mark_catchup_complete` lowers
`catchup_max_cursor` with `LEAST`, so the first scanner to reach its floor
publishes that floor for the whole pair, and after a restart the other resumes
below its own remaining work. Realtime has the same shape whenever one scanner
stalls while another advances the cursor past it.

**Fix:** One `AvalancheChainConfig` (and one `LogStream`) per chain, with every
configured address in one filter and `min(started_at_block)` as the floor. AMB
was already built this way; Avalanche was not. When adding a protocol, the
invariant to hold is that the unit of scanning matches the key of the records
that describe scanning. Scanning a wider address set or a lower floor than
strictly needed is free; splitting the scan under a shared key is not.

---

## A Batch Is A Bridge-Wide Blocking Unit, So One Slow Chain Manufactures Timeouts On The Others

**Symptom:** Every stream of one bridge advances in bursts a few hundred
milliseconds wide, separated by 45–90 s of silence, and each burst is preceded
by a cluster of `TimedOut` RPC warnings for *different* chains sharing the same
millisecond. The endpoints named in those warnings are healthy — curl them and
they answer instantly. Nothing appears in `indexer_failures`.

**Root cause:** Three facts compose.

1. `RangeDriver::run` awaits `handle_batch` inside its `tokio::select!`, so
   while one chain's `process_batch` runs, `stream.next()` is not polled and
   every other chain's in-flight `eth_getLogs` future sits parked.
2. `RPC_HTTP_TIMEOUT` is 30 s (`provider_layers.rs`). A reqwest timeout is a
   tokio timer: it elapses whether or not the future is polled, and the error
   surfaces on the *next* poll — which is why the warnings share a millisecond
   with the log line that follows them.
3. A single `process_batch` can take far longer than 30 s. It issues two RPC
   calls per transaction under `buffer_unordered(25)`, and the per-node
   `max_rps` limiter throttles them: at `max_rps = 1`, a batch with N
   transactions takes ~2N seconds, all of it inside `handle_batch`.

Each fake timeout also feeds `mark_error`, so at `error_threshold = 3` the pool
cools down a node that never actually failed, and the primary rotates. The
timeouts never reach the ledger either: `fetch_logs` fails *inside* the stream,
which retries the same range without yielding a batch, so the driver never
learns and no `indexer_failures` row is written. The cost is invisible to every
metric.

**Fix:** Two config invariants, then a structural one.

- **`max_rps` must agree with the receipt concurrency.** Avalanche's
  the fan-out is `receipt_concurrency` (default 25, a setting on both adapters
  since ADR-008; it was a literal `buffer_unordered(25)` on Avalanche). A node
  left on `default_max_rps() = 10` puts 15 of every 25 calls on the
  wait-for-a-token path. Note this costs latency, not throughput — throughput is
  bounded by `max_rps` either way — so raising `max_rps` is the fix and lowering
  `receipt_concurrency` only trims in-flight futures. Set `max_rps` explicitly
  for every node a bridge indexes, fallbacks included.
- **Size `batch_size` by blocking time, not by RPC efficiency.** While the
  batch was indivisible for the whole bridge, a wide batch traded one long
  stall for the other chains' timeouts. On `config/full-mainnet` with three
  Avalanche chains, 1000 → 200 removed the timeouts outright and roughly
  doubled catch-up throughput.

**Status: fixed.** `RangeDriver::run` now drives one sequential handler future
per chain, joined with `try_join_all`, with the retry pass as a sibling future
— so a batch blocks only its own chain. A bridge whose chains have wildly
different `max_rps` is no longer pathological: the slow chain parks on its own
`until_ready()` and its siblings are polled throughout. `batch_size` is now
tuned for a chain's own latency rather than against bridge-wide blocking.

What remains true, and is the reason to keep this entry: a bridge is still ONE
tokio task, so a long *CPU-bound* stretch with no `.await` still delays
siblings. It is bounded by construction — `process_batch` awaits an RPC per
transaction — but the ceiling is real. See
`.memory-bank/research/indexing-concurrency-model.md`.

**Diagnosing it:** group the `scanning … logs` lines by `(bridge, chain,
direction)` and look at the gap distribution, not the averages. Independent
chains interleave smoothly; a shared blocked task shows near-identical gaps
across every stream of one bridge and near-zero gaps *within* a burst.

---

## `config/*/ENVs.md` Is Hand-Maintained; `check-envs` Only Touches `README.md`

**Symptom:** you edit `config/<set>/chains.json`, look for the command that
regenerates the matching `ENVs.md`, run `just generate-envs`, and conclude from
an unrelated dirty file that the tool rewrote your config.

**What is actually true.** `interchain-indexer-server/src/bin/check-envs.rs`
calls `run_env_collector_cli` six times with exactly one
`markdown_path("README.md")` and `config_path("…/config/example.toml")`. It
never reads or writes anything under `config/<set>/`. Its filters are all
`INTERCHAIN_INDEXER__*` — the **service settings** family. The
`INTERCHAIN_INDEXER_CHAINS*` / `INTERCHAIN_INDEXER_BRIDGES*` families that
`ENVs.md` documents are invisible to it (that is the whole point of the single
vs double underscore split — see the config gotcha below).

So:

- `just generate-envs` regenerates the settings tables in **`README.md`** only.
  On a clean tree it writes nothing else; verified empirically.
- `just check-envs` is the same binary with `--validate-only`. It reports
  "All variables are documented correctly" per collector run — again about
  `README.md`, not about `config/*/ENVs.md`.
- **Every `config/*/ENVs.md` is maintained by hand.** After changing a
  `chains.json` or `bridges.json`, update the matching `ENVs.md` yourself: both
  the one-variable JSON form and the field-by-field block, since they must
  agree with the file.
- The per-variable **descriptions** in `README.md` are also hand-maintained.
  The collector refreshes values and adds missing rows; it does not rewrite an
  existing description, so a description can silently go stale after a
  behaviour change. Two did on this branch.

**Why this is worth an entry.** The naming invites the wrong inference:
`generate-envs` sounds like it owns everything named `ENVs.md`. It does not,
and acting on that inference caused a `git checkout` over a hand-edited
`config/full-mainnet/chains.json` during this work. If a config file is dirty
and you did not edit it, read the diff and ask — do not attribute it to
tooling.

---

## A Replay Can Only Recover What The Replay Can Still Find

**Symptom:** A recorded `indexer_failures` row disappears after a retry pass
that "succeeded", but the data it covered is still missing.

**Root cause:** The ledger records *block ranges*, and a replay re-fetches those
blocks and reprocesses them. Anything the failed attempt consumed from memory —
an entry taken out of a correlation queue, a lookup removed, a channel drained —
is not restored by re-fetching the blocks. The replay then finds nothing to do,
returns `Ok`, and `resolve` deletes the row. The concrete instance: AMB's
message-hash queue used to `remove` the pending entry before running the
fallible applies, so a mid-drain failure lost the remainder while the block was
correctly recorded. Both halves looked right in isolation.

**Fix:** Consume in-memory state **last**. Work on a clone, and remove the
original only after every fallible step has succeeded. This makes the operation
at-least-once rather than exactly-once, which is already the regime for any
replayed range. When reviewing a new adapter, the question is not "is the
failure recorded" but "will a replay of those blocks reconstruct everything the
failed attempt consumed".

---

## The Retry Pass Starves The Forward Streams, And That Looks Like RPC Failure

**Symptom:** Catch-up and realtime stop logging for a minute or two, then a burst
of `RPC request to node failed ... source: TimedOut` warnings appears for *every*
configured chain at once, and only after that do the forward scans resume.
Nothing is wrong with the endpoints — the retry pass was making successful
`eth_getLogs` calls against the same node throughout.

**Root cause:** `RangeDriver::run` is a single task with one `tokio::select!`
([`range_driver.rs`](../interchain-indexer-logic/src/indexer/range_driver.rs)).
`run_retry_tick` is awaited *inside* one branch, so while it runs the
`stream.next()` branch is not polled and the combined log stream cannot advance.
The pass is a sequential loop of up to `max_chunks_per_pass` chunks, each with an
awaited `eth_getLogs` plus `process`, so the pause is
`max_chunks_per_pass × per-chunk latency` — a bound in chunks, not in time.

The timeout burst is a *consequence* of the pause, not a cause. The forward
requests already in flight had their deadlines registered before the pass began.
Their timers fire on schedule and wake the driver task, but the task is busy in
the retry pass, so nothing is polled; the first poll after the pass returns
`TimedOut` immediately. One warning per in-flight forward request — with N chains
that is 2N warnings (catch-up plus realtime) inside the same millisecond, which
is the signature to look for. A `scanning CATCHUP`/`scanning REALTIME` line is
printed *before* the await, so it means "request issued", never "response
received".

Observed on Avalanche C-Chain: `max_chunks_per_pass = 16` against
`api.avax.network` measured ~87s per pass, longer than the 60s `scan_interval`,
so the tick was already due when the pass returned and two passes ran
back-to-back with zero forward progress in between.

**Fix: done — the pass is now a sibling future.** `run_retry_tick` is raced
alongside the per-chain handlers inside the same task instead of occupying a
`select!` branch, so a replay pass no longer stops forward consumption. This
needed neither `Arc<P>` nor a `tokio::spawn`, which an earlier reading of this
entry assumed.

It does mean `process()` runs concurrently with the forward path, which this
entry previously called a design change of the class ADR-005 rejected. That was
right about the mechanism and wrong about the severity: cross-chain concurrency
introduces the same class regardless, and the two genuinely lossy interleavings
it exposes are both closed — the AMB correlation drain now compare-and-removes
only what it applied, and `FailureLedger` carries a per-pair record epoch so a
`record` landing inside a `resolve`'s round trip cannot be erased from the
cache.

`max_chunks_per_pass` still matters, and its default is `8`: it now bounds
replay *RPC load* per pass against the same rate-limited endpoints rather than a
pause. It remains bridge-wide across every due interval on every chain.

The timeout-burst symptom above is historical. Keep the diagnosis: it is still
how to read a cluster of same-millisecond `TimedOut` warnings if any future
change reintroduces a shared blocking section.

---

## `catchup_min_cursor` Is A Stored Floor, Not A Frontier — And Code Depends On That

**Symptom:** none yet. This is the precondition a whole startup path silently
rests on, recorded so the next person to touch cursor semantics sees it before
they break it.

**Root cause:** the name suggests a moving lower boundary, symmetric with
`catchup_max_cursor`. It is not. `catchup_min_cursor` never advances with
progress: `upsert_cursors` always supplies `0` for it and relies on
`GREATEST(existing, 0)` purely to preserve whatever is stored
([`message_buffer/persistence.rs`](../interchain-indexer-logic/src/message_buffer/persistence.rs)).
Exactly two writers move it — `seed_catchup_floor` (raise-only) and
`lower_catchup_floor` (lower-only) — so its value is the pair's configured scan
floor and nothing else.

`reconcile_catchup_floors` is licensed by precisely that. It enforces
`catchup_min_cursor == configured floor` by lowering the stored value whenever
configuration sits below it, unconditionally, every startup. That is exact only
because the stored value is a floor. Make it a frontier and the same comparison
becomes true whenever the ascending walk has progressed, so the pass would reset
that walk on **every** restart — a loop, not a one-off rescan. ADR-007 states the
expiry condition and the replacement (a dedicated floor column, plus
`catchup_max_cursor = old_floor - 1` to bound the rescan); ADR-005 records why
the failed write is only a `warn` today and why that must change too.

**Fix:** if you make `catchup_min_cursor` a real scan boundary, replace
`reconcile_catchup_floors` rather than extending it, and read ADR-007 first. The
tell that you are in this situation: you are adding a writer that raises
`catchup_min_cursor` for a reason other than a configuration change.

---

## Lowering A Scan Floor Does Not Cause A Rescan

**Symptom:** an operator expects lowering `started_at_block` to re-fetch
everything above the new floor, and plans a maintenance window for it.

**Root cause:** the descending catch-up resumes from `catchup_max_cursor`, and a
completed catch-up left that cursor at `old_floor - 1` (`mark_catchup_complete`),
which is exactly the top of the newly opened range. A catch-up still in progress
has the cursor above the old floor and simply keeps walking past it to the new
one. Either way only `[new_floor, old_floor - 1]` is fetched.

The reconciliation deliberately does not touch `catchup_max_cursor` for this
reason — writing it would at best be a no-op and at worst re-fetch a block.

**Fix:** nothing to do. The case that *does* rescan is the asymmetric one:
raising a floor and later restoring it re-fetches the range between the two
floors, because the raise let catch-up complete above the old floor and the
descending cursor moved on. Rows there are re-derived, not duplicated. Plan floor
changes as deliberate rescans only in that direction.

---

## `pull_interval_ms` Paces Historical Catch-Up, Not Just Realtime Polling

**Symptom:** adding a chain to a bridge — or forcing a rescan — takes days
rather than hours, and the catch-up log lines arrive at a steady, suspiciously
round rate no matter how empty the ranges are. The name reads like a realtime
polling knob, so nobody sizes the backfill window against it.

**Root cause:** `LogStream` carries **one** `poll_interval`, fed from the
indexer's `pull_interval_ms` by `build_log_stream_for_chain`
(`indexer/evm/log_stream_builder.rs`). `build_catchup_stream` (`log_stream.rs`)
sleeps for it after **every** batch, and that sleep is unconditional: it runs
even when `fetch_logs` returned nothing and no `LogBatch` was yielded. So
catch-up pacing has nothing to do with how much data the range holds — it is
pure throttle.

The ceiling is therefore `batch_size / pull_interval_ms`:

| Indexer | `BATCH_SIZE` | `PULL_INTERVAL_MS` | Ceiling |
| --- | --- | --- | --- |
| Avalanche | `1000` | `10000` | 100 blocks/s ≈ **8.6M blocks/day/chain** |
| AMB | `1000` | `500` | 2000 blocks/s ≈ 173M blocks/day/chain |

The two defaults differ by 20×, which is why this only bites on the Avalanche
side. A C-Chain catch-up from the ICTT floor (`42526120` in
`config/avalanche/bridges.json`) spans tens of millions of blocks — multiple
days at the Avalanche default, an afternoon at AMB's.

There is no separate catch-up knob, and the setting is per **indexer**, not per
chain: `run()` hands the same `settings.pull_interval_ms` to every chain's
stream. Raising catch-up throughput therefore also increases realtime
`eth_getLogs` / `eth_blockNumber` frequency on every chain of that bridge.

The retry pass is paced independently (`max_chunks_per_pass` / `scan_interval`,
`indexer/range_driver.rs`) and ignores `poll_interval` entirely — at its
defaults it is slower still, ~33 blocks/s. Neither number is a scan rate you
can infer from the other.

**Fix:** size the window from `batch_size / pull_interval_ms` *before* adding a
chain or planning a rescan, not after. For a one-off backfill, lower
`PULL_INTERVAL_MS` for the duration and restore it afterwards, bounded by the
provider's rate limit; `BATCH_SIZE` is the other half of the ratio and raising
it costs fewer requests for the same span, bounded by the provider's
`eth_getLogs` range limit. Both are per-bridge, so a deployment that needs one
chain backfilled fast and another polled gently cannot express that today.

---

## Server Tests Exhaust The Default macOS Descriptor Limit

**Symptom:** every test in a server test binary fails at once with
`Os { code: 24, kind: Uncategorized, message: "Too many open files" }`, panicking
inside `actix-server`'s worker loop, followed by
`Server did not start in time, and did not terminate` from
`test_server::init_server`. Running the tests serially with `--test-threads=1`
does not fix it — it only moves which test fails first.

**Root cause:** each test boots the *entire* service through `run()`: an actix
`HttpServer` (the launcher never calls `.workers(n)`, so actix uses one worker
per CPU core), a Postgres pool and the RPC provider pools for every configured
chain. `test_server::init_server` never shuts a server down, so all of that
stays alive for the rest of the process and the descriptors accumulate across
the tests of a binary. macOS defaults the *soft* limit to 256
(`launchctl limit maxfiles`), which is exhausted around the fourth server on a
14-core machine. Serial execution does not help precisely because the cost is
cumulative, not concurrent.

**Fix:** the `test` recipe in the `justfile` raises the soft limit to 8192
before invoking `cargo test`, and `test-with-db` inherits it. Running
`cargo test` directly still needs `ulimit -n 8192` in the shell first. The hard
limit is `unlimited` on macOS, so no `sudo` is involved. Measured on a 14-core
host: 256 fails 5/5, 1024 and above passes.

Related, and now closed: these tests assume no reachable RPC ("indexer failed to
start" is the state they exercise), which used to be a property of the *machine*
— `config/omnibridge/chains.json` carries real public endpoints, so on a
developer machine with egress the indexers genuinely started and scanned
mainnet. The harness now boots against
`interchain-indexer-server/tests/fixtures/chains-offline.json` (same chains,
`http://127.0.0.1:1`), so the state is a property of the fixture instead.
`test_offline_chains_fixture_matches_the_omnibridge_chains_config` keeps the two
chain sets in sync; add a chain to one and add it to the other.

The fixture is **not** a fix for the descriptor limit — measured separately, the
offline harness still fails 5/5 at `ulimit -n 256`, because actix workers, not
RPC sockets, are what exhausts it.

**The symptom that live RPC produces**, seen on GitHub Actions before the
fixture landed:

```
get_indexing_progress_pair_with_no_checkpoint_reports_zero_and_absent_updated_at
assertion `left == right` failed
  left: Number(0.000020304127402714295)
 right: Number(0.0)
```

`CatchupProgress::compute` returns exactly `0.0` when no checkpoint row exists,
so a non-zero value means one did. The only writer that can create it during
that test is `seed_catchup_floor`, called from `build_log_stream_for_chain`
*after* `get_block_number()` succeeds — a runner with egress reaches the public
endpoints, the indexer starts, and the row lands as
`(min = start_block, max = head - 1, realtime = head)`: exactly one scanned
block out of ~4.9M, which is that percentage. Reproduced bit-for-bit against a
local mock RPC, and it is a race — the same run passes whenever the HTTP query
beats the seeding, which is why it looked intermittent. The test now asserts
the premise (`indexer_checkpoints` empty) so this fails by name instead of by
float.

---

## RPC Pool Order Comes From `order`, Never From JSON Key Order

The primary RPC node is element 0 of the pool: `ProviderLayer::layer` sets
`primary_index: RwLock::new(0)`
(`interchain-indexer-logic/src/provider_layers.rs`). That element is chosen by
`ranked_rpc_providers` (`interchain-indexer-server/src/config.rs`), which sorts
enabled providers by `(order, index in the rpcs array, provider name)` —
`order` ascending, providers without one last (`u32::MAX`).

The field is `order: Option<u32>`, not `priority`, deliberately: "priority"
carries no agreed direction (DNS MX/SRV, AWS ALB rules and Envoy locality treat
lower as preferred; Kubernetes `PriorityClass` and VRRP treat higher as
preferred), and guessing wrong here silently inverts the pool without failing
anything. `order` reads as an ascending position. It is unsigned because unset
already means "rank me last", so a negative order would have no meaning — serde
rejects one at startup.

**Key order inside an `rpcs` object is not part of that key, because it does not
survive loading.** `chains[].rpcs` is `Vec<HashMap<String, RpcProviderConfig>>`,
and every config file is read through `serde_json::Value` (whose `Map` is a
`BTreeMap` — `preserve_order` is not enabled) before landing in a `HashMap`
whose iteration order is randomly seeded per process. So the *array* index is
usable as a tie-break; the object key order is gone by then. Writing providers
in your preferred order in the JSON and expecting the first one to be primary
does not work — set `order`.

Before the sort existed, the startup primary was literally whatever the
`HashMap` yielded: five runs of the equivalent four-key map produced four
different first keys, so two replicas on one config could disagree and a restart
could reshuffle away from a node you just fixed.
`test_ranked_rpc_providers_order_is_stable_across_parses` guards this — distinct
`HashMap` instances get distinct hasher seeds, so an order-by-iteration
regression fails it inside a single process run.

Diagnostics: node names are `"<chain name>[<provider key>]"` (e.g.
`Ethereum[drpc]`). Each chain logs its resolved pool once at startup, at INFO —
`Created layered provider for chain` carries `primary` (the startup primary) and
`nodes` (the full order), so the answer to "which node is primary" never
requires re-deriving the ranking by hand; failures and
rotations name the node in `RPC request to node failed` and
`Rotating primary RPC node after repeated failures` (`from`/`to`). URLs are
never logged — they may embed API keys.

Also worth knowing before chasing a rotation warning: primary is just the
*scan start*. `pick_node` walks the pool round-robin from `primary_index`,
skipping nodes in cooldown or over their `max_rps`, and the fallback path picks
uniformly at random among available nodes ignoring the limiter. So a
non-primary node serves plenty of traffic, and rotation only fires when the
failing node *is* the primary (deliberate — see the comment in `mark_error`).
Rotation is one-way: nothing moves the pointer back to the lowest-`order` node
except wrapping all the way around — `order` sets the *startup* position, it is
not a preference the pool drifts back to.

Per-provider rotation knobs (`RpcProviderConfig`): `error_threshold` (default
3) consecutive errors → cooldown; `cooldown_threshold` (default 1) cooldowns →
rotate the primary away; `cooldown_secs` (default 60); `enabled: false` drops
the provider from the pool entirely (and out of the ranking). Pool-wide
retry/lag settings live in the per-chain `pool_config` (`PoolConfig`).

---

## An RPC URL Reaches Postgres and the Public Status API Through `reqwest::Error` Rendering

**Symptom:** A secret embedded in an RPC URL (an API key in the path, query, or
userinfo) ends up persisted in the database and served by a public endpoint,
even though nothing in this codebase ever logs a URL on purpose.

**Root cause:** `reqwest::Error` renders the full request URL in **both**
`Display` (`" for url ({url})"`) and `Debug` (a literal `url` field). `alloy`
boxes it verbatim in `TransportErrorKind::Custom(Box<dyn Error>)` under
`#[derive(Debug, Error)]` with `#[error("{0}")]`, so both `{:?}` and `{:#}` of a
transport error expose the URL — `without_url()` is unreachable through the
box. Two sinks pick this text up and persist/serve it:

- `range_driver.rs` builds `indexer_failures.reason` from `{:#}` of the
  processing error before calling `FailureLedger::record` — a **Postgres**
  column.
- `indexer/lifecycle.rs` builds `CrosschainIndexerState::Failed` from `{:#}` of
  the error that ended an instance — rendered into
  `IndexerStatus.state` and returned by the **public** `GetFullStatus` /
  `GetStatusByIndexerName` endpoints.

**Fix:** `interchain-indexer-logic/src/secret.rs`'s `redact_urls` is the
required boundary at both sinks — it reduces every URL in a string to
`scheme://host[:port]/<redacted>`, dropping path, query, fragment, and
userinfo, with no regex dependency. **Redact before `truncate_reason`, never
after** — truncation can otherwise cut a URL mid-redaction and leave a
fragment (`range_driver.rs`'s `MAX_REASON_LEN` truncation runs after
`redact_urls` for exactly this reason).

For the API-key feature (`interchain-indexer-server/src/config.rs`'s
`ApiKeyConfig`/`ApiKeyLocation`), this is why `header` is the preferred
location and `NodeConfig`/`CredentialHeader`
(`interchain-indexer-logic/src/provider_layers.rs`) carry the key as a
`Secret<String>` rather than URL-embedded: `HeaderValue::set_sensitive(true)`
gives free redaction even from renderers this codebase does not control (it is
called exactly once, in `credential_header_map`). `query`/`path` keys have no
equivalent — they are part of the URL by construction, so they remain visible
at `RUST_LOG=debug` through `alloy-transport-http`'s own `debug_span!`, which
cannot be patched from this repo. The only reason that span is not currently
visible in normal operation is the `alloy_transport_http=warn` filter in
`justfile` and `docker/docker-compose.yml` — that is an incidental default, not
a policy this code enforces, so do not rely on it if the log level is ever
raised.

`NodeConfig` deliberately derives `Clone` only, never `Debug` — a derived
`Debug` on a struct holding a `Secret<String>` `http_url` would still be safe
(`Secret`'s own `Debug` redacts unconditionally), but the struct comment exists
so a future field addition doesn't assume otherwise.

**Known residual channel — `redact_urls` is URL-shaped, not value-shaped.** It
finds URLs, not secrets. If a node echoes the key back inside the *text* of a
JSON-RPC error (`{"error":{"message":"invalid api key abc123"}}`), that string is
not a URL, so it passes through unredacted into `failover_error`
(`provider_layers.rs`), the failure ledger, and indexer state. Closing it would
mean a process-wide registry of resolved secrets, scrubbing every error string by
value — much more surface than the leak it removes, so it was consciously not
built. Treat it as a reason to prefer `header` (a node cannot echo a header it
was never sent in a URL) and to read a provider's error semantics before pointing
production at it. Do not "fix" this by widening `redact_urls`: dropping arbitrary
tokens from error text would destroy the diagnostics the ledger exists for.

---

## `.env` Is Loaded By `just run-dev` Only — Never Add `set dotenv-load`

`justfile` deliberately does **not** set `dotenv-load`. The recipes that run
the service with a dotenv file are `run-dev` (`.env`) and `run-dev-testnet`
(`.env-testnet`):

```just
run-dev:
    dotenv -e .env -- just run
```

`set dotenv-load := true` is a **global** setting — just has no per-recipe scope
for it, and neither `dotenv-path` nor `dotenv-filename` changes that. Globally
loaded, `.env` also reaches `just test` and `just test-with-db`, and that breaks
them: the server tests boot the real `run()` against
`interchain-indexer-server/tests/fixtures/chains-offline.json` (chains `1` and
`100` only), and `load_chains_from_file` applies process-env overrides to
*whatever* file it was given. An override addressing any other chain does not
"not match" — per the env-merge rules it **appends a new entry** with the id
injected, so an `INTERCHAIN_INDEXER_CHAINS__8021__RPCS__GLACIER__API_KEY__LOCATION`
line in `.env` creates a chain `8021` carrying an `api_key` and nothing else,
failing the typed parse with `missing field name` in every server test in the
binary, from a file none of them mention.

Consequences worth keeping straight:

- Because `.env` is opt-in per invocation, it can hold both halves of a
  credential — the `…__RPCS__<PROVIDER>__API_KEY__*` shape and its
  `INTERCHAIN_INDEXER_RPC_API_KEY__*` value — which is what keeps `api_key` out of
  the committed config entirely. `just run` then starts the same service without
  the key, and `just run-dev` with it.
- `dotenv` puts the variables in the environment *before* `just` starts, so they
  also feed just's own `env_var_or_default` — `DB_*`, `RUST_LOG`, `DOCKER_NAME`
  work from `.env` under `run-dev`. Sourcing inside a recipe would not do that.
- Adding `set dotenv-load := true` reintroduces the fixture breakage above — and
  silently, since an override for a chain that *does* exist in the fixture (`1` or
  `100`) parses fine and merely changes what the "offline" tests talk to.
- No committed file under `config/` or `docker/` may declare an `api_key` at all:
  it would make the secret mandatory for every deployment reading that file.
  `test_no_repo_config_file_declares_an_api_key` enforces this.

---

## `stats_chains_by_bridge` Per-Bridge Uniques Are Not Additive (ADR-009)

`GET /api/v1/stats/chains` accepts an optional `bridge_ids` CSV filter backed
by a companion snapshot, `stats_chains_by_bridge (bridge_id, chain_id)`,
rebuilt in the same transaction as the exact global `stats_chains` by the same
periodic worker (`InterchainDatabase::recompute_stats_chains`).

**The exactness boundary, precisely:**

- no/blank `bridge_ids` → reads `stats_chains` directly, exact, unchanged from
  before this feature existed. This path must **never** be reimplemented as a
  sum over `stats_chains_by_bridge` rows — that would only be correct while no
  two bridges ever see the same address on the same chain, which is not
  guaranteed (a bridge with `process_unknown_chains = true` can observe a
  chain outside its own configured set).
- one `bridge_ids` value → exact. A single bridge's distinct-user count cannot
  be inflated by another bridge, because the cell is keyed by that bridge
  alone.
- two or more `bridge_ids` values → **sums per-bridge distinct counts**, which
  overcounts an address by exactly (number of selected bridges that saw it on
  that chain) − 1, but **only** when that address appears on the **same
  chain** through more than one of the *selected* bridges. The same address on
  two *different* chains is not an error — it legitimately belongs once in
  each chain's own row.

**Why the same-chain/same-address condition is the whole story:** the
recompute derives both snapshots from one bridge-qualified, `MATERIALIZED` CTE
of `(bridge_id, chain_id, address)` triples per domain (message/transfer).
`COUNT(DISTINCT address) GROUP BY chain_id` (global arm) already dedupes an
address across bridges on the same chain — that is what keeps `stats_chains`
exact. `COUNT(*) GROUP BY (bridge_id, chain_id)` (per-bridge arm) counts rows
that are already distinct *within* one bridge, so summing several such cells
double-counts exactly the addresses the global arm dedupes away and nothing
else.

**Reading the observability signals** (see `stats/metrics.rs`,
`stats/overlap_warning.rs`, `server.rs`):

- `IndexedChains::configured_overlaps()` (startup-only warning) is *structural
  risk*: it fires when a chain is configured for two or more distinct bridge
  ids, whether or not any of them has actually observed a duplicate address
  there yet. It says nothing about whether an overcount is currently real.
- `interchain_indexer_stats_chains_bridge_sum_overcount_users{kind}` /
  `..._affected_chains{kind}` (gauges, updated every successful recomputation)
  are the *actual* signal: `SUM` over chains of `SUM(per_bridge_count) -
  global_distinct_count`, computed **across all bridges**, not just a
  particular request's selection. A positive gauge means *some* multi-bridge
  selection is currently approximate somewhere in the config/history, not that
  every multi-bridge request is affected — it is an upper bound, not a
  per-request figure. Read it alongside `overlap_transition`'s one-shot
  warn-on-appearance log, not instead of it: neither signal substitutes for
  the other.
- Both counters (`unique_transfer_users_count` and `unique_message_users_count`)
  are scoped in every stats-chains snapshot even though only the transfer
  count is exposed in the API response — `include_zero_chains = false` reads
  both, so a message-only chain/bridge cell must still survive that guard.

**Do not** derive `stats_chains_by_bridge`'s candidate rows (for
`include_zero_chains = false`) from `bridge_contracts` — like every other
membership question in the stats layer, use the in-memory `IndexedChains`
(`selected_configured_union`), which distinguishes a bridge that is absent
from config (no current candidates, but retained history still queryable)
from one present with an empty contract set, per ADR-004 Decision 5.

**`bridge_ids` restricts the chain list too, on purpose.** A live report
(2026-08-25) initially read as "a chain visible without `bridge_ids` vanished
once `bridge_ids` was added" and got "fixed" by dropping the candidate
predicate entirely, making every known chain a zero-row candidate for any
`bridge_ids` value regardless of relevance. That is wrong: the confirmed,
correct contract is that `bridge_ids` scopes **both** the count and which
chains can appear — a chain neither touched by, nor currently configured for,
any of the selected bridges must not appear at all, even under
`include_unindexed_chains=true`. The candidate predicate (`agg.chain_id IS NOT
NULL OR c.id IN (selected bridges' current configured chains)`) is therefore
load-bearing, not incidental; the original live-report symptom traced back to
`stats_chains_by_bridge` simply being empty (periodic worker hadn't run yet
on a fresh database), not to this predicate. Do not remove it again on a
similar report — verify the snapshot actually has rows for the
bridge/chain pair in question first.

**An empty union has two meanings in message paths.** `message_paths`
(`services/stats.rs`) feeds `push_zero_chains_guard_predicate` a union of the
in-scope bridges' configured chains. Empty with no `bridge_ids` means no bridge
is configured at all: restrict nothing (`None`, ADR-004 Decision 5). Empty with
a `bridge_ids` selection (unknown ids, or bridges without contracts) means no
zero-row candidates: `zero_row_chains` yields `Some([])` and the guard renders
`sm.messages_count IS NOT NULL`, so only real rows remain. Before this was told
apart, `?bridge_ids=<unknown>` with `include_unindexed_chains=false` padded
every directory chain with a zero row. Do not collapse it back into the
`push_in_predicate` empty no-op, which stays for real rows. `chains_list` and
`chains_stats_page` make the same distinction.

**Placeholder numbering, fixed alongside the above.** The `chain_ids`
predicate in `list_stats_chains` hardcoded `$1, $2, ...` instead of deriving
from `values.len()`, silently mis-binding once `Bridges` scope's own bridge-id
(and, when non-empty, configured-chain-id) placeholders preceded it in
`values`. Masked in the one test that combined both filters, because its `q`
filter happened to narrow to the same answer the collision produced by
accident — see `stats_chains_bridges_scope_chain_ids_placeholders_stay_correct_after_bridge_scope`
for a case chosen so the collision is observably wrong instead of
coincidentally right. Per `.memory-bank/rules/database.md`'s placeholder
rule: derive every predicate's `$N` from `values.len() + 1` at the point of
use, never a literal count of that predicate's own values.

---

## Some RPC Gateways Cross-Contaminate `eth_call` Responses Per Address

**Symptom:** A token's `tokens.decimals` (and sometimes `name`/`symbol`) in
the DB does not match its real on-chain value — observed as `decimals=32` for
an 18-decimals token (chain 8021/Numine, WAVAX at
`0x012cb6651cb29c7d5dc96173756a773f7fb87cfb`), which then propagates into
`stats_asset_edges.decimals` and corrupts displayed/scaled amounts by orders
of magnitude in `/stats/*` responses.

**Root cause:** `Erc20TokenInfoFetcher::fetch_token_info`
(`interchain-indexer-logic/src/token_info/fetchers/erc20.rs`) calls
`name()`, `symbol()`, and `decimals()` on the same contract address in quick
succession. Some Avalanche subnet RPC gateways (confirmed on Glacier's
`https://glacier-api.avax.network/v1/ext/bc/{chainId}/rpc` proxy, at least
for chain 8021) occasionally return the *wrong* call's response for a given
request to the same `to` address — e.g. `decimals()` gets back the raw bytes
of a `name()`/`symbol()` response. Confirmed via direct reproduction against
the live endpoint: this happens with `tokio::try_join!` (concurrent) calls,
with plain sequential `.await` calls, with a fresh connection per call
(`pool_max_idle_per_host(0)`), and with HTTP/1.1 forced — so it is **not**
something fixable by changing call ordering, connection reuse, or HTTP
version on our side. It is an external gateway defect outside our control.

Decoding a `name()`/`symbol()` response (ABI-encoded dynamic `string`) as if
it were a `decimals()` response (ABI-encoded static `uint8`) reads the
leading word of that response, which per the ABI spec is *always* the offset
`0x20` for a single dynamic return value — i.e. decimals decodes to exactly
**32**, regardless of the actual string. Rejecting the *decoded value* `32`
outright is not sound though: a genuine `decimals() == 32` token would then
be permanently unpersistable, since every real fetch would also be rejected.
The decoded value alone cannot tell the two cases apart — the raw response
can.

**Fix:** `fetch_token_info` now inspects the raw `eth_call` response before
decoding, via the generated call builder's `.call_raw()` (`erc20.rs`,
`is_valid_uint8_word`). A genuine `decimals()` return is ABI-encoded as
exactly one right-padded 32-byte word, whatever its value; the
`name()`/`symbol()` string encoding this contamination actually carries is
always longer (offset word + length word + data). A response that isn't
exactly 32 raw bytes is rejected as a failed fetch — including a real
`decimals() == 32` token's genuine (also 32-byte) response, which passes and
decodes normally. Rejection leaves `tokens.decimals` as `NULL`, which the
existing `kickoff_token_fetch_for_stats_enrichment` eligibility check
(decimals `IS NULL`) already retries on a later background cycle — by then
the gateway is usually no longer misbehaving for that address. `name`/`symbol`
contamination has no equivalent generic detection (no ground truth to check
against) and is a known residual risk, but is cosmetic, not
financially significant like `decimals`.

Confirmed live against the real (still-misbehaving) gateway after the fix:
20/20 attempts against the corrupted address correctly rejected the 96-byte
contaminated response (offset + length + `"Wrapped AVAX"`/`"WAVAX"` data)
and never once decoded it into a bogus value.

**If you find more corrupted rows:** `SELECT decimals, count(*) FROM tokens
GROUP BY decimals ORDER BY decimals;` — real-world ERC20 decimals are
essentially always ≤ 18; an outlier value (32 or otherwise) on a chain with a
fragile/low-`max_rps` RPC provider is a strong signal of this same class of
bug. Fix the specific `tokens` row and any `stats_asset_edges` rows derived
from it directly via SQL — `propagate_token_info_to_stats_tables` only fills
edge `decimals` when `NULL`, so correcting `tokens` alone does not
retroactively fix an already-populated (wrong) edge value.

---

## Native Token Identity Must Survive Missing Seed Metadata

**Symptom:** A native token appears as a zero-address contract in an API
response, its metadata lookup tries ERC-20 calls, or its statistics edge has
`decimals = NULL` after an unsuccessful metadata seed.

**Root cause:** The Gnosis leg of every xDai transfer is native xDAI, which
has no token contract and therefore no address to record. Leaving that side
`NULL` is not an option: `stats/indexed_chains.rs::transfer_identity_ready_condition`
only accepts a `NULL` token endpoint when its chain is *unindexed* for the
bridge — Gnosis is very much indexed here, so every xDai transfer would
defer forever with `stats_processed = 0`, invisible in bridged-token stats.

The internal storage key is the twenty-byte zero-address sentinel:
`interchain-indexer-logic/src/indexer/xdai/types.rs::NATIVE_SENTINEL`
(`0x0000000000000000000000000000000000000000` on chain `100`), written to
`crosschain_transfers.token_dst_address` (Eth→Gno) or `token_src_address`
(Gno→Eth). This makes the Gnosis leg a
real, non-NULL endpoint, so `ensure_asset_for_transfer`'s `conversion` branch
(ADR-011) can resolve it to its own `stats_assets` row rather than deferring
with `identity_incomplete`.

**Post-ADR-011 correction:** the sentinel and the Ethereum-side ERC-20 land in
**two separate** `stats_assets` rows joined by one `stats_asset_edges` row
(`src_stats_asset_id` = the Ethereum DAI/USDS asset, `dst_stats_asset_id` = the
Gnosis native-xDAI asset, for an Eth→Gno transfer), never merged into one
shared row — merging them was the exact bug ADR-011 exists to fix. Do not
"fix" a test or a live observation showing two assets for a DAI↔xDAI pair as
if it were the fragmentation problem ADR-004's union-find addresses; that
union-find still applies to `mirror` transfers only.

**Type belongs to the token, independently of transfers.** Under
[ADR-012](./adr/012-chain-local-token-types.md), `tokens.type` is authoritative
and `stats_asset_tokens.type` carries its statistics projection. Both are
non-null. `crosschain_transfers.type` and the mixed transfer enum variants are
removed. `asset_linkage` still independently declares `mirror` or `conversion`.

Before registry metadata exists, the shared `TokenType::from_address`
fallback in `interchain-indexer-entity/src/manual/mod.rs` recognizes exactly
twenty zero bytes as native. An empty address or another zero-byte length is
not that sentinel. Other keys fall back to ERC-20 because all currently
indexed contract tokens are ERC-20; an explicit registry kind takes precedence
over the fallback. NFT ingestion is not supported.

Both transfer and statistics APIs return `type = NATIVE` and a null address
for native tokens. `TokenInfoService` skips contract fetching for the native
storage key in both request-time lookup and stats enrichment, even when the
metadata seed is missing. Do not remove these guards on the assumption that
startup always manages to seed metadata.

**Seed metadata separately:** `XDaiIndexer::start()` writes exactly one row —
`chain_id = 100, address = 0x00…00, type = native, symbol = "xDAI", name =
"xDai", decimals = 18` — through idempotent `upsert_token_info`. This remains
indexer-specific work rather than a `server::run` responsibility. A failure
logs a warning and does not stop ingestion; the seed retries on the next
restart. Missing metadata can still leave edge decimals null: projection
reads decimals from the endpoint selected by the sticky `amount_side`, so
Gno→Eth edges need the Gnosis sentinel's metadata. Missing metadata must not
change native identity, leak the sentinel, or cause a contract-fetch loop.

**The sentinel constant is shared, not xDai-private.** If another bridge
later writes a native leg on chain `100`, it must reuse
`xdai::types::NATIVE_SENTINEL` rather than its own zero-address literal, or
the two bridges' native xDAI legs form two disjoint `stats_assets` rows for
the same coin instead of sharing one. This still holds under ADR-011's
per-endpoint `conversion` resolution: `(100, NATIVE_SENTINEL)` is looked up
per side regardless of linkage, so reusing the constant is what makes a
second bridge's native leg land in the *same* Gnosis-native asset as xDai's,
even though it no longer also merges with whatever asset sits on the other
end of either bridge's edge.

OP interop (ADR-019) is the second user of the sentinel: it imports
`xdai::NATIVE_SENTINEL` (re-exported `pub(crate)` from `xdai/mod.rs`), writes
it on both ends of every ETH transfer with `mirror` linkage, and seeds one
`ETH` / 18-decimals native row per chain of the bridge at start. Like the xDai
seed, it overwrites name, symbol and decimals of an existing native row on
every start and keeps an existing icon.

---

## xDai Destination Events Can Carry Legacy Source Hashes Above The Epoch Floor

The 2025-04-15 floors (Ethereum `22273407`, Gnosis `39569937`) constrain
which logs are scanned, not the identity of messages completing there.
The research note's **The epoch boundary is not clean on the destination
side** documents 348 orphaned hash-based affirmations, three delayed Gno→Eth
claims and one affirmed Ethereum plain-transfer deposit. A maintenance pause
did not eliminate this population. Identity cannot be inferred solely from
the destination contract version.

Destination `bytes32` values are now classified per event: values through
`u64::MAX` are nonces, while larger values are raw 32-byte source transaction
hashes. The eight-byte threshold is about the numeric value (24 leading zero
bytes for a nonce), not about four or eight leading zero bytes. Source events
remain nonce-only and reject values above `u64::MAX`.

Hash completions fetch the counterpart receipt and block before mutating the
buffer. Their `native_id` and `src_tx_hash` are the raw source hash; sender and
initial timestamp come from that receipt/block. A matching legacy two-argument
source event supplies the observed source amount and recipient, while the
destination completion independently supplies the destination amount. When the
source event is not recognized, completion.value supplies both amounts, including
late Gno→Eth claims. That source amount is inferred, not independently observed;
Gno→Eth reconstruction emits a WARN with source hash/block and destination context.
Sender and source timestamp still come from the fetched receipt/block. Full API
fields do not imply full source verification: fallback cannot independently
validate source recipient or preserve a source/payout amount difference. The API
has no provenance marker for inferred src_amount; the WARN is the only indication.
This is an accepted limitation, not a request to add historical grammar support.

A hash-based `SignedForAffirmation` alone must not manufacture a transfer or
be attached to the genuine nonce-based message for the same source transaction:
those are distinct on-chain signing buckets. A successful legacy completion
is stronger evidence: its bytes32 identifies the source transaction on the
opposite chain, enabling a targeted source lookup even below the scan floor.
For an Ethereum plain ERC-20 transfer, no bridge source event exists at all;
only later affirmation makes it an observable cross-chain transfer.

Two reconstruction traps matter when implementing this support:

- A source block number belongs to the **source chain**. For a Gno→Eth
  claim, Gnosis block `39557691` must never be compared with Ethereum's
  USDS cutover `23748179`. The legacy 104-byte message format selects DAI
  through `Message.parseMessage`; only Eth→Gno uses Ethereum source-block
  asset thresholds. An asset resolver should require direction explicitly.
- The fetched source receipt can contain the legacy two-argument
  `UserRequestForSignature(address,uint256)` or
  `UserRequestForAffirmation(address,uint256)`. Decode the correct proxy's
  event to preserve its observed source amount and validate recipient;
  do not replace that amount with completion.value. A missing bridge source
  event is expected for an Ethereum plain token transfer. A Gnosis native send
  emits UserRequestForSignature, but an older event topic can be unrecognized
  by the decoder. Missing recognition must not prevent a successful legacy
  completion from being indexed. Malformed recognized events and recipient
  conflicts still fail rather than being silently replaced by the fallback.
- Solidity event names are part of topic0. A sol! declaration named
  `LegacyUserRequestForSignature` hashes that literal name, not the historical
  `UserRequestForSignature` name. Tests that encode with the same declaration
  cannot detect this mismatch; use the actual on-chain signature in fixtures.
  Full historical grammar support remains outside the current fallback fix.

Standalone hash confirmations — a hash-keyed `SignedForAffirmation` with no
hash-keyed `AffirmationCompleted` of the same `bytes32` in its transaction —
use the ordinary buffer/pending path and emit a WARN; they do not perform source
RPC and do not bypass the confirmations FK. On mainnet they sign a disjoint
on-chain `hashMsg` bucket that never executes, so they remain pending
indefinitely by design: they are not confirmations of any execution, and this
is not a reason to create a phantom message.

A hash-keyed signature that **does** share its transaction with a hash-keyed
completion is part of that execution (`executeAffirmation` emits both with one
`bytes32`). `xdai::events::dispatch_transaction` pairs them in a pre-pass
(`pair_colocated_hash_signatures`): the signature handler skips it and
`handle_affirmation_completed` inserts it, as the last mutation of its `alter`,
under the canonical key it resolved (ADR-015). Before this, the signature was
keyed on the raw hash and orphaned — Chiado nonce 2 was `completed` with zero
confirmations. Residual: when `requiredSignatures > 1`, the other hash-keyed
signatures of an executed hash bucket sit in *other* transactions and still
stay pending; no instance is known. A late confirmation for an already stored
key is attached by the detached-confirmation channel (see *Backward Catchup
Orphans Confirmations…*), so "a confirmation arriving after a completed message
was flushed can form a new pending entry" no longer holds for xDai.

**Late source enrichment and xDai amount assumptions.** Once a reconstructed completion and a source handler can
produce the same canonical key (modern nonce aliases or future hash-keyed
source handlers), finalization and eviction allow a later source-only entry
under that key. `xdai/consolidation.rs::build_transfer` fills its
unobserved destination amount from the source amount, and
`message_buffer/persistence.rs::crosschain_transfers_on_conflict` prefers the
incoming non-null amount. The message-level terminal guard does not protect
the transfer row. If source and payout amounts differ, this changes an observed
payout to an inferred amount. The requester confirmed equal source and
destination amounts for the current xDai alias-reconciliation scope; do not
require unequal-amount guards or fee-specific tests for that work. Revisit this
merge behavior only if unequal amounts become supported. This does not relax
the requirement to preserve the first canonical destination transaction when
a later execution is observed.

See [xDai protocol research](./research/xdai-bridge-protocol-and-indexing-fit.md),
sections **The epoch boundary is not clean on the destination side** and
**Plain-transfer deposits**. Ordinary nonce-based destination-only entries
still need their source event; do not generalize legacy reconstruction to them.

---

## xDai Deployments Are Keyed On `(chain_id, side, version)`, And Its `version` Is A Per-Deployment Proxy Counter

xDai no longer hardcodes chain ids 1 and 100. `Direction` maps to a *side*
(`initiator_side`/`destination_side`), and `abi::AbiRegistry::chain_ids()`
resolves that side to a configured chain id from `bridges.json`. Every id an
xDai message writes — `crosschain_messages.src_chain_id`/`dst_chain_id`, both
`crosschain_transfers` legs, and the leading 4 bytes of the `native_id` blob —
comes from that pair, which each event handler stamps onto the buffered
`Message` alongside `direction`.

A message with a direction but no `chain_ids` — a `pending_messages.payload`
written before the field existed and revived through `#[serde(default)]` —
never falls back to a literal. It is reported as **not consolidatable**
(`warn` + `interchain_indexer_xdai_messages_missing_chain_ids_total`), *not*
as an error: `Consolidate::consolidate` is called from
`maintenance.rs::classify_item`, which `?`-propagates into `plan_maintenance`
before the maintenance transaction is opened, so an `Err` there would abort
the flush, stats projection and cursor persistence for the whole bridge on
every cycle, permanently, over one buffer entry. The entry stays buffered
until its hot TTL offloads it; clear those `pending_messages` rows and let the
blocks be re-indexed.

The *chain ids* being config-driven is not the same as the *protocol
constants* being deployment-aware, and the second half is where the trap is.
Epoch floors and the Foreign reserve-asset table are **still in code**, in
`indexer/xdai/version.rs` — deliberately, because `bridges.json` would then
carry the same block numbers twice. They are simply no longer mainnet-only:
each is declared per deployment and selected by chain id.

Two registered deployments today:

| Deployment | Foreign | Home | Foreign floor | Home floor | Foreign asset(s) |
| --- | --- | --- | --- | --- | --- |
| mainnet | Ethereum `1` | Gnosis `100` | 22273407 | 39569937 | DAI below 23748179, USDS from it |
| testnet | Sepolia `11155111` | Chiado `10200` | 8239484 | 20553827 | one mock DAI, always |

**`version` in `bridges.json` is the proxy's own `EternalStorageProxy.version()`
counter, and it restarts at 1 per deployment.** Ethereum reports 9/10 and
Gnosis 6/7; Sepolia reports 2 and Chiado 3. The numbers are therefore *not* a
key on their own, which is why `version::grammar_for` takes
`(chain_id, side, version)`. Keyed on `(side, version)` alone, a mainnet config
could select the Sepolia grammar — and with it an epoch floor 14M blocks too
low and a `source_asset` that does not exist on Ethereum — merely by writing
`version: 2`. It is now a hard startup error that names every registered
deployment. `getBridgeInterfacesVersion()` is useless for telling them apart:
it returns `6.1.0` on all four proxies.

Adding a third deployment means adding its grammar windows, floor constants and
asset constants to `version.rs` — not a schema change. `bridges.json` is
unchanged by all of this.

Two things follow that are easy to get wrong:

- **The Chiado floor is a source-event boundary, but not a destination-identity
  boundary.** Block `20553827` installs Home v3 and changes
  `UserRequestForSignature(address,uint256,bytes32)` to
  `UserRequestForSignature(address,uint256,bytes32,address)`. The unchanged
  `AffirmationCompleted.bytes32`, however, is whatever the oracle hands
  `executeAffirmation`: the contract derives nothing, and the testnet oracle
  alternated between nonce and transaction-hash conventions inside one
  implementation window and re-affirmed deposits it had already affirmed the
  other way. `20553827` also happens to be the lowest implementation boundary
  that excludes every hash-keyed affirmation (the last is at 20553477; the
  only later nonce-keyed one is at 20706963). Lowering it
  produces **two `crosschain_messages` rows for one deposit**, which nothing
  detects — the contract's own dedup is over
  `keccak(recipient‖value‖bytes32)`, which differs between the two forms, so
  both executions are valid on chain. The accepted cost is that Sepolia
  deposits with nonces 0, 1 and 2 stay permanently `Initiated`: their
  affirmations are below this floor, which is why the bridge's two sides are
  indexed over ranges eleven months apart.

  **Do not "fix" the asymmetry by lowering the floor.** Four of the six
  hash-keyed affirmations it would admit resolve to Sepolia transactions
  emitting the *modern* three-argument source event, and
  `decode_legacy_source_event` ends with an `ensure!` rejecting exactly that
  ("source receipt contains unsupported modern xDai source-request grammar").
  Those blocks would not duplicate rows — they would error and retry forever.
  Re-keying the affirmation to its source nonce fixes that, and then collides
  with `ensure_completion_compatible` for the three deposits Chiado affirmed
  *twice*, in two distinct transactions. The full per-affirmation breakdown,
  and why closing the gap is not worth relaxing a mainnet-shared invariant, is
  in
  [the independent upgrade-history research](./research/xdai-bridge-sepolia-chiado-upgrade-history.md).
- **`legacy_home_ethereum_asset` is total on purpose.** It resolves the
  Home v6 `token_dst_address` fallback (the legacy 104-byte `parseMessage`
  hardcodes one ERC-20) from `chain_ids.foreign`, and returns DAI for any
  unrecognised chain id rather than erroring. It is read from
  `Consolidate::consolidate`, i.e. inside the maintenance plan — see the skip
  rationale above. Do not "tighten" it into a `Result`.

Related: the Foreign version windows in `bridges.json` and the DAI→USDS
boundary (`USDS_EPOCH_START_BLOCK`) are two independent statements of the same
fact. `AbiRegistry::from_chains` asserts that every Foreign window's
`source_asset` matches `legacy_ethereum_asset(chain_id, EthToGno,
started_at_block)`, so an env override that shifts `started_at_block` fails at
startup instead of silently labelling a range of transfers with the wrong
`token_src_address`. Both sides of that comparison are per deployment.

---

## Retyping A Numeric Proto Field To `string` Silently Turns Any Sort On It Lexicographic

**Symptom:** After `ChainIndexingProgress.chain_id` was retyped from `int64`
to `string`, `GET /api/v1/status/indexing` would have emitted chain ids
`{1, 2, 100}` in the order `1, 100, 2`. Nothing fails to compile: the sort key
is still valid, just a `String` now, and `String: Ord` is lexicographic.

**Root cause:** `collect_indexing_progress`
(`interchain-indexer-server/src/services/status.rs`) built the proto items
first and sorted them afterwards with
`items.sort_by_key(|item| (item.bridge_id, item.chain_id))`. The proto struct
is the *wire* representation; once its `chain_id` is a decimal string, that
line orders by string, not by number.

**Why no test caught it:** the shared test fixture
(`config/omnibridge/bridges.json`) declares only chains `{1, 100}`, whose
lexicographic and numeric orders coincide. A two-element fixture cannot
distinguish the two orderings at all — you need at least three ids where the
widths differ, e.g. `{1, 2, 100}`.

**Rule:** settle ordering on the domain type before converting to the wire
type, per `.memory-bank/rules/rust-style.md`'s "Domain Types over Storage
Types". `status.rs` now sorts the `IndexingTarget` slice on the numeric `i64`
and stringifies only when the proto struct is built;
`bridge_proto.rs`'s `indexed_chain_ids` likewise maps `to_string()` *after*
`IndexedChains::chain_ids_for`'s numeric sort.

**When you next stringify a numeric proto field, grep for every `sort`,
`sort_by_key`, `BTreeMap`, `BTreeSet`, `min`, `max` and `binary_search` that
touches it** — all of them change meaning silently, and only the ones with a
three-plus-element, mixed-width fixture will fail a test.
`test_collect_indexing_progress_orders_chain_ids_numerically` (`status.rs`)
is the guard for this specific field; it was confirmed to fail against the
lexicographic sort before landing.

---

## Third-Party Log Noise Is Suppressed In Code, Not Only Via `RUST_LOG`

`alloy_transport_http` wraps every JSON-RPC call in
`#[instrument(name = "request", ...)]`, and `#[instrument]` defaults to the
**INFO** level. `blockscout-service-launcher`'s `TracingFormat::Default` fmt
layer is built with `FmtSpan::NEW | FmtSpan::CLOSE`, so each RPC call prints
two INFO lines (`request{method_names=eth_getTransactionReceipt}: ... new` /
`... close time.busy=...`). At the indexer's request rate that buries every
other log line — including our own INFO logs — which is why deployments used
to carry `RUST_LOG=info,alloy_transport_http=warn`.

The launcher hardcodes `EnvFilter::builder().with_default_directive(INFO)
.from_env_lossy()`, so there is no way to inject extra *default* directives
through it. The programmatic hook it does expose is
`tracing::init_logs_with_filter`, which takes a `FilterFn<&Metadata>` layered
on top of that `EnvFilter`. `interchain-indexer-server/src/logging.rs` uses it:
`init_logs` there is a drop-in replacement for the launcher's `init_logs` and
drops anything from `NOISY_TARGETS` above `NOISY_TARGET_MAX_LEVEL` (WARN).

Two properties worth knowing before touching it:

- The filter is **AND**-ed with the `EnvFilter`, so it can only ever silence,
  never re-enable. To keep the debugging escape hatch, `suppressed_targets`
  drops any target that is *named* in `RUST_LOG` (coarse substring check), so
  `RUST_LOG=info,alloy_transport_http=debug` still works.
- A `FilterFn` on the fmt layer filters span lifecycle events too (that is what
  makes it work here at all), and it filters them by the **span's** metadata —
  suppressing the `request` span's `new`/`close` lines does **not** suppress a
  WARN/ERROR logged inside that span, since those events carry their own
  metadata. Real RPC failures still surface.

Adding a new noisy dependency? Append its target to `NOISY_TARGETS` rather than
extending a deployment's `RUST_LOG`.

---

## Published Message Aggregates Count Terminal States Only — Downstream Totals Will Not Match

**Symptom:** someone compares `stats_messages_days` / `stats_messages` against a naive
`count(*)` over `crosschain_messages`, or against the stats service's
`newMessagesInterchain` chart, and the numbers disagree by tens of percent. The instinct
is that one side is losing rows.

**Root cause:** our aggregates count messages that have reached a **terminal** state, i.e.
`completed` plus `failed`. In-flight messages (`initiated`, `ready_to_claim`) are not
counted. The stats service counts **every** message regardless of status, because its
chart is "messages initiated per day", not "messages delivered per day".

Measured on a live mainnet AMB/Omnibridge dataset filtered to `src=100 OR dst=100`
(2026-09-04), and the arithmetic closes exactly in both directions:

| | count |
|---|---|
| `stats_messages_days` (ours) | 50 262 |
| raw `completed` | 50 238 |
| raw `failed` | 24 |
| raw `initiated` | 21 158 |
| raw `ready_to_claim` | 270 |
| stats service, all statuses | 71 690 |

`50 238 + 24 = 50 262`, and the four statuses sum to `71 690`. So the gap is exactly the
21 428 in-flight messages — neither side is dropping anything.

**Why it matters:** the two numbers are both correct and answer different questions. If a
UI ever shows ours next to the stats service's, they will differ by the in-flight backlog
and look like a bug. Say which question is being answered before comparing.

Related: `stats_chains_by_bridge` per-bridge uniques are not additive either (ADR-009).

---

## Message History Is Not Append-Only — We Mutate Rows Long After Their Day Has Passed

**Symptom:** a downstream consumer caches per-day counts and they slowly go stale, or a
re-derived aggregate disagrees with a snapshot taken earlier, with no rows added for those
days.

**Root cause:** a bridge message is initiated on one chain and claimed on another, and the
delay is unbounded. When the claim lands we update the **existing** row — `status` moves
toward a terminal state, `dst_tx_hash` is filled — and that row's `init_timestamp` still
points at the original day. So the aggregate for a day weeks or months in the past changes
without any insert.

Measured on the live stand: a message initiated **2025-03-24** was updated **2026-09-04**
to `completed` with `dst_tx_hash` set, and 2909 rows were touched within one hour.
Re-scanning a range rewrites rows too, so `updated_at > init_timestamp` is the norm rather
than the exception here.

**Why it matters:** any consumer that assumes "days in the past are settled" is wrong for
this indexer, and the error accumulates silently. It is also why observability-sensitive
predicates change retroactively: a message only satisfies "destination-side observed" once
its `dst_tx_hash` arrives, which can be months after the day it belongs to.

The stats service hit exactly this — see its
`.memory-bank/gotchas.md` → *"Interchain Chart History Drifts After Catch-Up Completes"*.

---

## A `null` RPC Result Is Never A Failover Signal, So A Half-Archive Node Is Invisible

**Symptom:** `indexer_failures` fills with `transaction receipt not found for tx 0x…` for a
chain whose configured primary node serves every one of those receipts fine when queried by
hand. Forward indexing looks healthy; only the replay of historical ranges fails, forever,
with `attempts` climbing into the hundreds.

**Root cause, in three parts.**

1. **A provider can be archive for logs and not for receipts.** `gnosis.drpc.org` returned
   the *complete* `eth_getLogs` set for a 2024 Gnosis range — 344 logs, byte-identical to
   two archive nodes — while returning `null` from `eth_getTransactionReceipt` for those
   very same transaction hashes. Receipt history there is roughly the last 20k–100k blocks.
   So the pipeline always gets far enough to fail at the receipt stage, and never at the
   log stage. Do not infer "this node has the history" from a working `eth_getLogs`.

2. **`null` is a successful response, so the pool never punishes it.** `failover_error`
   (`provider_layers.rs`) only inspects JSON-RPC *error* payloads. An empty result reaches
   `dispatch` as `Ok`, hits `mark_ok`, and clears the node's error counter — no cooldown, no
   primary rotation. `fetch_receipts_for_transactions` then turns the `None` into a terminal
   error for the whole chunk, with no retry against a different provider. A node that lies
   by omission is treated as the healthiest node in the pool.

3. **The replay pass saturates the pool by construction, so "catch-up is done" buys
   nothing.** `pick_node` is a non-blocking round-robin: as soon as the primary's `max_rps`
   cells are spent, the next request goes to the next node, and when every limiter is dry
   `execute` falls through to `pick_node(true)`, which picks *uniformly at random* among
   available nodes. A single 500-block AMB chunk on Gnosis holds 47–365 transactions, and
   each one costs two calls (`eth_getTransactionReceipt` + an un-deduplicated
   `eth_getBlockByNumber`) — 94–730 calls per chunk, issued 25 at a time against a pool
   budget of 50 + 5 + 2 rps. The pool is saturated for the entire chunk even when the chain
   is fully caught up, so a ~3.5% share of calls lands on the bad node. Over 153
   transactions that is a 99.6% chance the chunk dies; over 365, 99.9998%. The same
   interval then fails on every retry, indefinitely.

Forward indexing survives the same code path only because 500 blocks take ~42 minutes to
produce at head: the identical work spread over that window never exhausts the primary's
budget, and recent receipts exist on the bad node anyway.

**Diagnosis:** query the *same* hash against every provider in the chain's pool
individually. A per-node split — some `OK`, some `null` — is this bug. Checking only the
node you believe is primary proves nothing, because the pool spreads load across all of
them regardless of `order`.

**Related:** `primary_index` is a one-way ratchet. The only write outside construction is
in `mark_error`; `health_tick` clears `disabled_until` and `consecutive_errors` but never
re-homes the pointer to the highest-`order` node that recovered. With
`cooldown_threshold: 1`, three consecutive errors permanently demote the preferred primary,
and a node whose failure mode is `null` can never be demoted in turn — so the pointer can
come to rest on the worst node in the pool and stay there.

See also: *"RPC Pool Order Comes From `order`, Never From JSON Key Order"* and *"Some RPC
Gateways Cross-Contaminate `eth_call` Responses Per Address"* — the same theme, a provider
that answers confidently and wrongly.

---

## `google.protobuf.Struct` Serializes In `HashMap` Order, So Its JSON Keys Are Not Stable

**Symptom:** `InterchainMessage.extra` and `IndexerStatus.extra_info` emit
their keys in a different order on every process start. Nothing is wrong with
the payload — the same keys and values are always there — but two responses
from two pods are not byte-identical, and a snapshot/golden-file assertion on
the serialized body would be flaky by construction.

**Root cause:** `prost_wkt_types::Struct` is generated by prost without
`btree_map`, so its field map is `std::collections::HashMap<String, Value>`
(see the generated `google.protobuf.rs` in the `prost-wkt-types` build dir).
Its hand-written `Serialize` impl iterates that map directly, and Rust's
`HashMap` uses a per-process-random hash seed. Our own `build.rs` calls
`.btree_map(["."])`, which is why every *other* map in this API is sorted —
but it cannot reach inside an `extern_path`-ed well-known type.

**Consequence worth knowing:** sorting a `serde_json::Value` before converting
it into a `Struct` does nothing. `get_indexer_status`
(`interchain-indexer-server/src/services/status.rs`) does exactly that with
`sort_json_value` before `serde_json::from_value::<prost_wkt_types::Struct>`;
the sort is discarded the moment the map becomes a `HashMap`.

**Rule:** treat `Struct`-typed API fields as unordered JSON objects, which is
what they are. Assert on parsed values (`body["extra"]["ns"]["field"]`), never
on key order or on a serialized string. If a field ever genuinely needs a
stable key order, it cannot be a `Struct` — it has to be a declared proto
message or a `map<string, string>`, both of which `btree_map` does cover.


## Raw SQL Must Cast PostgreSQL Enums For SeaORM ActiveEnum Decoding

SeaORM-generated entity selects cast enum columns appropriately, but a raw SQL
`QueryResult::try_get::<TokenType>` expects the enum's Rust representation
(`String` / SQL `TEXT`). Selecting `sat.type` directly fails at runtime with
"SQL type TEXT is not compatible with SQL type token_type". Select
`sat.type::text AS token_type` when decoding the raw stats query; see
`interchain-indexer-logic/src/bridged_tokens_query.rs` and its database-backed
token-list tests. A successful `cargo check` cannot catch this mismatch.

---

## xDai Destination Identity And Anomalousness Are Orthogonal — A Hash Alone Is Never An Anomaly

**Symptom:** It is tempting to treat any hash-keyed `AffirmationCompleted` /
`RelayedMessage` (`bytes32 > u64::MAX`) as suspicious, or to gate the
multiple-execution check on "is this identity a hash". Both are wrong.

**Root cause:** Two independent axes got conflated. The *raw observed
identity* (`MessageIdentity::Nonce` vs `MessageIdentity::SourceTransactionHash`,
decided purely by whether the destination event's `bytes32` fits in `u64`) is
about **how this one execution was encoded on chain**. *Anomalousness* is
about **execution multiplicity** — whether more than one destination
transaction resolves to the same *canonical* identity. These are unrelated:
a hash-keyed completion is completely ordinary (Chiado nonce 2's fixture is
the deliberate negative control — one hash-keyed completion, zero anomalies),
and a nonce-keyed completion can just as easily be the *second* execution of
a canonical key (nonce 0 and 1's direct nonce-keyed completions coexist with a
later hash-keyed alias of the same nonce in the same Chiado window).

**Fix:** Never branch multiple-execution logic on `MessageIdentity`'s variant.
The only question `message_buffer::persistence::reconcile_destination_executions`
asks is "does this observation's destination transaction hash match the
canonical one for this key" — see `xdai::types::ObservedExecution::observed_identity`'s
doc for why it stores the raw identity only as **provenance**, not as an input
to the anomaly decision.

---

## A Fixture Built From The Same `sol!` Declaration It Tests Cannot Catch A Wrong `topic0`

**Symptom:** `interchain-indexer-logic/src/indexer/xdai/events.rs`'s legacy
two-argument source-event decoder filtered on `topic0` values that no
deployed xDai contract has ever emitted (`LegacyUserRequestForAffirmation` /
`LegacyUserRequestForSignature`, invented names to work around `alloy::sol!`
rejecting two events of the same real name in one macro invocation) for an
entire prior task's implementation and review cycle, and every test for that
decoder passed the whole time.

**Root cause:** The old tests built their fixture logs via
`LegacyUserRequestForAffirmation { .. }.encode_log_data()` — which embeds
`LegacyUserRequestForAffirmation::SIGNATURE_HASH` as `topics[0]` — and the
decoder under test filtered on that exact same constant
(`LegacyUserRequestForAffirmation::SIGNATURE_HASH`). Both sides of the
assertion computed the identical (wrong) hash from the identical (wrong)
declaration, so the test could never observe that neither one matches what
the real two-argument `UserRequestForAffirmation(address,uint256)` /
`UserRequestForSignature(address,uint256)` events actually hash to on chain
(`0x1d491a42…` / `0x127650bc…`, verified via `cast keccak`).

**Fix:** A fixture testing topic0 recognition must supply the topic0 as a
literal hex string transcribed from an independent, verified source (an
on-chain log, a spec table, `cast keccak` output) — never by reading
`SomeType::SIGNATURE_HASH` off the same `sol!` block the code under test also
reads from. See `events.rs::tests::REAL_USER_REQUEST_FOR_AFFIRMATION_TWO_ARG_TOPIC0`
/ `REAL_USER_REQUEST_FOR_SIGNATURE_TWO_ARG_TOPIC0` and the
`legacy_two_arg_log` helper built around them for the pattern this now uses.
This generalizes beyond xDai: any test whose purpose is to pin an external
protocol constant (a signature hash, a magic byte sequence, an address) is
worthless if the value under test and the value asserted against trace back
to the same source.

---

## `flushed_for_stats` / `flushed_for_enrichment` Are Cloned Before Destination-Execution Neutralization

**Symptom (latent, not yet observed):** if stats projection or token
enrichment ever start reading a destination-owned field
(`dst_tx_hash`, `dst_amount`, `recipient_address`) off the `ConsolidatedMessage`
models passed to `apply_stats_for_flushed_batch` /
`kickoff_token_enrichment_for_flushed`, they will silently see the
**pre-neutralization** value even when
`message_buffer::persistence::reconcile_destination_executions` decided the
stored execution wins and rewrote those fields on the batch that actually
gets upserted.

**Root cause:** `message_buffer::maintenance.rs::commit_maintenance` clones
`flushed_for_stats` / `flushed_for_enrichment` from `consolidated_entries`
**before** entering the transaction closure that neutralizes fields (via
`reconcile_destination_executions`) and flushes. The clones and the
neutralized-then-flushed `consolidated_entries` are two different values from
that point on. This is currently safe only because
`apply_stats_for_flushed_batch` reads exclusively the primary key off each
model, and `token_keys_from_flushed_for_enrichment` reads exclusively token
addresses — neither of which neutralization touches.

When the stored execution wins, reconciliation restores the message's
destination-owned columns and **drops the entry's transfers entirely** rather
than neutralizing transfer columns one by one. The reason is the conflict
policy: `crosschain_transfers_on_conflict` is `COALESCE(EXCLUDED.col,
stored.col)` for every value column (plain `EXCLUDED` for the token chain
ids), so any completion-derived column left `Set` silently overwrites the
canonical transfer. For an xDai raw-hash identity whose source receipt has no
recognized source event, `recipient_address` and `src_amount` both come from
the completion, so a per-column fix that only nulled `dst_amount` let a late
execution rewrite them. Dropping is safe because the stored canonical row was
flushed with its transfer, and stats projection re-reads transfers from the
database by message PK. The clones still hold the dropped transfer, so
enrichment may look up its token addresses, which xDai takes from the shared
source side. Regression:
`persistence::tests::test_reconcile_late_raw_hash_execution_stored_wins_keeps_canonical_transfer`.

**Fix / rule:** if a future change makes either stats or enrichment read
`dst_tx_hash`, `dst_amount`, `recipient_address`, or `last_update_timestamp`
off these pre-transaction clones, it must instead read the neutralized,
post-reconciliation values — either move the clone to after
`reconcile_destination_executions` runs, or pass the reconciled amounts
through explicitly. Do not assume today's "clone before the transaction"
shape stays safe under a change to what these two functions read.

## `merge_assets` Must Fold Edge Aggregates Relatively — Bridges' Maintenance Transactions Overlap

**Symptom:** none at runtime. A `stats_asset_edges` row ends up with a lower
`transfers_count` / `cumulative_amount` than the transfers counted into it, with
no log line and no metric; the lost transfer is already `stats_processed = 1`,
so nothing ever re-counts it.

**Root cause:** every bridge runs its own `MessageBuffer` maintenance loop, so
maintenance transactions of different bridges run concurrently under READ
COMMITTED. `merge_assets`, called from one bridge's projection, rewrites the
winner/loser edges of **every** bridge, and it reads them without a lock. If the
fold writes `transfers_count = <total computed from that read>`, an increment
another bridge commits between the read and the `UPDATE` is overwritten. A
relative write (`transfers_count = transfers_count + <losers' sum>`) re-reads
the committed row after the row-lock wait and keeps it.

**Rule:** in `stats/projection.rs`, aggregate columns on rows another bridge may
touch are updated with `Expr::col(..).add(delta)`, never `Expr::value(total)`.
`test_merge_fold_keeps_concurrent_increment_on_target_edge` (`database.rs`)
holds an uncommitted increment on the fold target from a second connection and
fails on the absolute form. The loser-row read → `DELETE` race predates this and
is not closed; `SELECT … FOR UPDATE` on the edge load would close both.

## Backward Catchup Orphans Confirmations Of Messages Finalized In A Later Batch

**Status: fixed for xDai (2026-09-29, ADR-015); still present for AMB.** xDai
implements `Consolidate::detached_evidence`, and
`persistence::attach_detached_evidence` attaches such an entry's
confirmations to the stored row inside the maintenance transaction and resolves
the key. AMB keeps the `None` default, so the shape below still forms there.

**Symptom:** a `completed` message has fewer `amb_messages_confirmations` rows
than the bridge threshold, with no WARN and no failure-ledger entry. A
`pending_messages` row with the **same** `message_id` holds the missing
confirmations and nothing else (no source, no execution, `last_flushed_version
= 0`), and is never flushed.

**Root cause:** `LogStream` catchup scans *downward* in `batch_size` windows.
A message whose source is already buffered finalizes as soon as the batch with
its execution (and last signature) is processed; maintenance flushes it,
deletes its pending row and evicts it from hot. The next, older batch then
delivers the earlier signatures: `restore` misses (the pending row is gone),
`alter` creates a fresh default entry under the same key, and `consolidate`
returns `None` forever because it has no source. Realtime scans forward, so
signatures always precede the execution there — which is why "no new orphans
in the last N days" is not evidence the bug is inactive.

**Evidence (xDai mainnet, 2026-09-29, `batch_size = 500`):** 297 Eth→Gno
messages (plus one legacy hash-keyed one) had 1–3 of 4 confirmations; for every
one, stored + orphaned signatures sum to exactly 4 distinct validators, every
orphaned signature is strictly older than every stored one, and the split
between them falls on a batch boundary with one common residue mod 500 across
all 297. Gno→Eth is immune by construction: its source is the *oldest* Gnosis
event, so backward catchup delivers it last and the message cannot finalize
before its signatures arrive.

**Rule:** never delete `pending_messages` rows merely because a finalized
`crosschain_messages` row with the same key exists — such a row may be the only
copy of late evidence — unless the same transaction has just attached its
entire content (the xDai confirmation-only case). Any late arrival after
finalization (backward catchup, a failure-ledger retry of an old range,
arbitrary in-batch dispatch order racing a maintenance cycle) hits the same
path.

**Reproducing it on a stand:** a restricted recent range with a small
`INTERCHAIN_INDEXER__XDAI_INDEXER__BATCH_SIZE` multiplies batch boundaries; the
orphan check is "a `pending_messages` row that joins a `crosschain_messages` row
on `(message_id, bridge_id)` and whose payload holds only
`validator_confirmations`". Before the fix a 3-day mainnet range at
`batch_size = 20` left 2 such rows; after it, none. At the production-like
`batch_size = 500`, messages initiated 2026-04-15 – 2026-09-28 compared across two
full catch-ups: 280 of 1917 Eth→Gno messages under-counted (575 orphaned
signatures) before, all 1917 at 4 confirmations after, with 544 late signatures
attached and identical message counts.

**Also confirmed on AMB production (`bridge_id = 1`, 2026-09-29):** 1221
confirmation-only rows with the same three invariants (totals of exactly 4, no
duplicate validators, orphans strictly older). AMB adds a benign sibling shape:
because an execution alone finalizes an AMB message (`build_destination_only`),
a source processed *after* that creates a `pending_messages` row with source +
confirmations that is flushed as `Partial` (its confirmations *are* stored) and
then lingers forever — that is most of the ~31k leftover rows for completed
messages.

## AMB: ~7.7k Zero-Confirmation Messages With A Stored Source — Cause Not Yet Identified

**Status: open (2026-09-29).** Not explained by the backward-catchup orphaning
above (no `pending_messages` row holds their confirmations) and **not by a
restart** — the service ran without one from its first deploy. Nearly all were
processed in the first ~3 h after that deploy (initial catchup).

**Shapes on AMB production (`bridge_id = 1`):**

- 6579 Eth→Gno: `completed`, `src_tx_hash` set, zero confirmations, no pending
  row. On-chain the 4th `SignedForAffirmation` shares the execution's
  transaction (verified for recent executions and for 2025-02-19), so the
  signatures exist and are in scan range.
- 1088 Gno→Eth: `completed`, and a pending row with source only — no
  confirmations and no `CollectedSignatures`.
- Losses cluster by chain day (e.g. 2025-02-19: 214 of 277 Eth→Gno executions).

**Ruled out so far:** restart; configured ABI/version windows (one window per
contract, all `SignedFor*` events declared); lookup removal outside the
`messageId`-collision paths (both collision paths WARN, and a collision rewrites
the row as destination-only, which these rows are not); a `messageHash`
mismatch — for 60 sampled 2025-02-19 Eth→Gno executions the `SignedForAffirmation`
hash equals `keccak256(encodedData)` of the Foreign `UserRequestForAffirmation`.

**Code facts found on the way (verified, impact on this population unproven):**

- `amb::consolidation::build_destination_only` always returns empty
  `amb_confirmations`, ignoring `message.validator_confirmations`, and the
  collision branch sets `replace_existing`, whose delete cascades to stored
  confirmations.
- `message_hash_lookup` / `pending_message_hash_events` are process-local
  `DashMap`s, never persisted or rebuilt. A restart *would* lose them, and
  cursors do not protect queued events or cold-tier sources (`hot_ttl` default
  10 s). This is a latent risk, not the cause of the numbers above.
- `evm::group_logs_by_transaction` returns a `HashMap`, so transactions inside
  one batch are dispatched in arbitrary order, not block order.

## Resolved-Key Hot Eviction Must Happen At Most Once Per Key Per Cycle

**Symptom:** none visible — evidence that was never persisted silently
disappears from the hot tier.

**Root cause:** `evict_resolved_keys` removes an entry with
`remove_if(key, |item| item.version == planned_version)`. That CAS guards one
entry *instance* against modification, not against re-creation. After a
successful first removal (the Stale/Finalized path or the other resolution
channel), a concurrent `alter` can re-create the key from a cold miss; a fresh
default restarts at version 0 and reaches 1 after one mutation, which can equal
a late entry's planning-time version. A second `remove_if` in the same cycle
would then evict it.

**Rule:** `maintenance::resolved_hot_evictions` selects each resolved key at
most once and never a key already in `plan.hot_evictions`. The unit test
`resolved_hot_evictions_skips_already_evicted_and_dedupes` fails if that guard
is removed. Do not route resolved keys through `remove_from_hot_if_unchanged`
either: its `Counts` bookkeeping is for the Stale/Finalized reasons only.

## xDai `holds_only_confirmations` Must Classify Every `Message` Field

**Symptom:** a new field added to `xdai::types::Message` does not compile in
`xdai/consolidation.rs`.

**Why that is intended:** `holds_only_confirmations` destructures `Message`
exhaustively, without `..`. It decides whether the detached-confirmation channel
may resolve and **evict** an entry after attaching its confirmations, so a field
that carries evidence but is not checked would let real evidence be dropped.
Classify the new field explicitly: identity metadata (`identity`, `direction`,
`chain_ids` — ignored), the payload (`validator_confirmations`), or evidence
that must be empty. Add a case to
`detached_evidence_is_evidence_only_iff_no_evidence`.

## xDai Gno→Eth `messageHash` Correlation State Is Process-Local

`xdai::indexer` keeps `message_hash_lookup` (filled when
`UserRequestForSignature` is processed) and `pending_message_hash_events`
(`SignedForUserRequest` / `CollectedSignatures` that arrived before their
source) only in memory; they are never persisted or rebuilt. A restart loses
both. Cursors do not protect them: queued events are not buffer entries, and a
source entry stops holding the cursor once offloaded to the cold tier
(`hot_ttl` defaults to 10 s). So a restart between a Gno→Eth source and its
signatures can lose those signatures and the `ReadyToClaim` transition;
`Completed` still arrives through `RelayedMessage`. No such loss has been
observed on xDai: a crash-and-restart in the middle of a stand catch-up and a
restart-free full mainnet run both kept every Gno→Eth message at 4
confirmations. Kept out of ADR-015 deliberately (no evidence); the likely fix,
if it is ever needed, is rebuilding the lookup from `pending_messages`
source payloads at startup.

## Autoscout L1 Stats and Frontend Must Use the Same Interchain Slice

For a shared Avalanche indexer, each L1's `stats` in interchain mode applies
`STATS__INTERCHAIN_FILTER__HOME_CHAIN_ID`, `COUNTERPARTY_CHAIN_IDS` and
`BRIDGE_IDS` when materializing charts into its own DB; it cannot change that
slice at read time. The frontend queries the shared indexer directly for
messages and transfers, so it must pass the same home chain, permitted
counterparties, bridge IDs, and `include_unindexed_chains` setting. On the
frontend main commit `dec85c8`, API resource declarations omit
`counterparty_chain_ids`, and the scope resolver omits `bridge_ids` when a focal
`home_chain_id` is present. Until the frontend covers the full slice, it can
show routes outside the paid/plugin scope while stats shows only the L1's
configured charts. The old compose's `STATS__INTERCHAIN_PRIMARY_ID` is also
deprecated. Check the deployed image capabilities, not just the presence of
env names in `docker/docker-compose.yml`. See
`docs/autoscout-interchain-integration.md`, `stats/stats-server/src/settings.rs`
in the monorepo, and the frontend `src/api/utils/scope-filters.ts` and
`src/api/resources/services/interchain-indexer.ts`.

## Chain Icon Is Optional Even Though Runtime `ChainConfig` Uses `String`

`ChainConfig.icon` accepts an absent or JSON `null` value and normalizes it to
an empty string. Its conversion to the `chains` active model stores that empty
string as SQL `NULL`. An Autoscout L1 onboarding therefore does not need an
icon URL or `INTERCHAIN_INDEXER_CHAINS__<ID>__ICON`; passing an explicit URL
remains supported. See `interchain-indexer-server/src/config.rs`.

## Manual `stats_assets.icon_url` Is Permanent Except For Merge Loss And A One-Round-Trip Fill Race

Three production writers derive `stats_assets.icon_url`, and all of them are
fill-if-empty: `enrich_stats_assets_for_batch` and the metadata step of
`merge_assets` (`interchain-indexer-logic/src/stats/projection.rs`), and
`propagate_token_info_to_stats_tables`
(`interchain-indexer-logic/src/database.rs`). An icon set through
`SetStatsAssetIcon` therefore stays: no derivation replaces a non-empty value.
There are two exceptions.

1. **A lost merge.** `merge_assets` picks the winner by token count (ties go to
   the lower id). The winner takes the loser's icon only when its own is empty,
   and the loser row is deleted. A manual icon on a loser whose winner already
   has an icon is gone, and the old `stats_asset_id` answers `NOT_FOUND`
   afterwards. The audit row keeps `member_tokens`, which finds the successor
   (`runbooks/write-api.md`).
2. **A one-round-trip fill race.** Each writer reads the whole row and writes
   name, symbol and icon back with no lock. An operator write that commits
   between that read and that write is overwritten with the value the writer
   read. The window is one round trip. Locking in the method cannot close it,
   because the writers do not lock. Accepted in ADR-016.

The method takes `FOR NO KEY UPDATE`, not `FOR UPDATE`. Stats maintenance
checks its foreign keys (`stats_asset_tokens`, `stats_asset_edges`,
`crosschain_transfers`) with `FOR KEY SHARE` on the asset row. That is
compatible with `FOR NO KEY UPDATE` and conflicts with `FOR UPDATE`, which would
wait for a long maintenance transaction and block its inserts meanwhile.
`lock_timeout` (`SET LOCAL`, 5 s in the handler) bounds the wait for a
concurrent writer, and its expiry (SQLSTATE `55P03`) becomes `ABORTED`.

Do not lock `stats_asset_tokens` in the method: merge locks those rows while it
already holds asset rows, so locking them in the other order builds a deadlock
cycle. Source: `interchain-indexer-logic/src/write_api.rs`
(`set_stats_asset_icon_tx`); the `write_api_db_*` tests pin the precedence,
the lock compatibility and the timeout.

## Admin JSON Bodies: int64 Are Strings, Non-Optional Proto Fields Are Required, `Content-Type` Is Mandatory, `oneof` Hides Conflicts; Pre-Handler Rejects Are Not Traced

actix-prost deserializes the HTTP body into a generated JSON struct before the
handler runs:

- `int64` / `uint64` fields go through `DisplayFromStr`, so they are JSON
  **strings** only: `"stats_asset_id": "42"` works and `42` is a 400.
- Non-optional scalar, string and `repeated` fields are **required**: a missing
  `reason` is a 400. An `optional` field is an `Option`, and absence is `None`.
- A body without `Content-Type: application/json` is a 400 even when it is
  valid.
- A proto `oneof` is rendered with serde `flatten`, and a body that sets two
  variants silently picks one. That is why the admin selectors are `optional`
  fields and "both given" is checked explicitly (`resolve_icon_change`).

All of these rejections happen before the handler. The `x-api-key` header is not
checked and no trace event is emitted: an accepted deviation recorded in
ADR-016, because logging them would mean overriding the launcher's app-wide
`JsonConfig`. Do not expect the `write api …` trace events for such requests.
`write_api_http_smoke` pins the number-instead-of-string and the
missing-`Content-Type` cases. Sources: `interchain-indexer-proto/proto/v1/admin.proto`,
`interchain-indexer-proto/tests/admin_json.rs`.

## Write API Token Icon Is A Patch; TokenInfo (Blockscout) Is The Source Of Truth

`upsert_token_info` (`interchain-indexer-logic/src/database.rs`) writes
`token_icon` as `COALESCE("excluded"."token_icon", "tokens"."token_icon")`, not
as a plain `EXCLUDED` column. Consequences, all intended:

- The xDai native seed leaves the icon `NotSet`, so a re-seed on every start no
  longer wipes an icon (it used to write `NULL`).
- An icon from the token-info service (Blockscout) **replaces** a manual one:
  Blockscout is the source of truth, and `SetTokenIcon` only patches a value
  until it provides its own.
- A Blockscout miss or error (`token_icon = None`) never erases an icon.

This is what keeps a manual icon from `SetTokenIcon` alive across restarts and
background refreshes. Do not "simplify" it back to
`update_columns([.., TokenIcon])`. The `token_upsert_db_*` tests and
`token_icon_db_xdai_reseed_keeps_an_existing_native_icon` pin it.

`SetTokenIcon` updates only `tokens.token_icon` of an existing row and never
touches `stats_assets` or `stats_asset_tokens`; an empty asset icon can still be
filled later from the token by the existing fill-if-empty derivation.

After a code rollback to the old rule, the next xDai start erases the native
icon and Blockscout misses erase ERC-20 icons: re-apply manual icons from
`write_api_audit_log` (`runbooks/write-api.md`). The cache protocol that makes
the new value visible without a restart is described in "Token Cache Writers W1,
W3 And Admin Invalidation Share The Per-Key Mutex".

## Do Not Re-Enable actix-prost `conversions`

Until the `api-clusters` work, the root `Cargo.toml` enabled the
`conversions` feature of `actix-prost-build`. With it, actix-prost (0.3.1)
emits a `<Message>Internal` struct plus a `convert_trait::TryConvert` impl for
every message tree an RPC reaches, and deduplicates them **per service**
(`ActixGenerator::generate` builds a fresh `ConversionsGenerator` for each
service). A message reached from two services was therefore generated twice
into the one module `blockscout.interchain_indexer.v1.rs`, and the proto crate
failed with `E0428 <Message>Internal defined multiple times`. `ChainInfo` and
`Pagination` were patched out by a `build.rs` text hack
(`dedupe_actix_duplicate_internal_structs`) that keyed off literal generated
text and struct order.

Nothing in this repo used the `*Internal` / `TryConvert` code, and the
generated actix routes never call it. The feature, the `convert-trait`
dependency, the unused `convert/convert_options.proto` import and the patch
were removed; `multichain-aggregator` builds the same way.

Do not turn the feature back on: the legacy and cluster Read API services
share every response message, so the duplicate-definition errors would return
at once. If a conversion is ever needed, write it by hand.

---

## Keyset Cursor Keys Must Be Bounded By Construction

**Symptom:** a bridged-tokens list stops at one row. The page has no
`next_page_params` (or `prev_page_params`), and the server logs
`failed to encode page token` on every view of it. A related symptom: a
name-sorted walk never ends.

**Root cause:**

- Until this fix, the bridged-tokens cursor carried the full
  `stats_assets.name` as its name sort key in every sort mode. The
  page-token encoder caps that name at 512 bytes.
- Asset names come verbatim from on-chain `name()` and are unbounded
  `TEXT`. Anyone can choose one: Omnibridge bridges any ERC-20 and reads
  its name with no length limit.
- The encoder cap only moved the failure to the page boundary. Raising the
  cap would not help either: the production edge rejects a `page_token` of
  about 11,000 characters with HTTP 520, which the service never sees
  (measured 2026-11-03; 10,000 characters still passed).

**Fix:**

- Bound the key in the SQL expression that the ORDER BY reads:
  `left(name, 128)`, and 128 characters × 4 bytes = 512.
- Copy that column into the marker as is.
- Map a decoded cursor into the same key space before binding it, so old
  tokens still continue.
- Never re-derive a marker field in Rust differently from the SQL.

The whitespace-only loop was such a re-derivation. SQL sorted by the raw
`COALESCE(name, '')`, while `marker()` sent `''` for blank names, so a name
made of spaces made the walk revisit pages forever.

See `NAME_SORT_PREFIX_CHARS` in
`interchain-indexer-logic/src/bridged_tokens_query.rs`.

---

## An OR-Expanded Keyset Is A Filter, Not An Index Range

- `ts < $t OR (ts = $t AND id < $i) OR (…)` is never an index condition.
  PostgreSQL walks the pagination index from its start and filters, so page N
  re-reads every earlier page (local DB, offset 10k: 7,544 buffers vs 47).
- Write keyset predicates as row comparisons over the full ORDER BY key:
  `(init_timestamp, id, bridge_id) < (…)` (`keyset_row_condition`,
  `Expr::tuple`). This is equivalent only because every key column is
  NOT NULL and every ORDER BY uses one direction.
- The transfers key spans two tables, so no index matches it. The extra
  inclusive `(m.init_timestamp, m.id, m.bridge_id) <= (…)` bound, implied by
  the join, is what starts the messages pagination-index walk at the cursor.
- The same root cause applies to `sender = $a OR recipient = $a`: a BitmapOr
  loses order. Messages address search (`q`, `:byAddress`) is therefore a
  `UNION` of one ordered, limited arm per column over
  `crosschain_messages_{sender,recipient}_ts_idx`, with full rows joined back
  by primary key (`messages_address_union`).
- The arms select only the key, and the indexes `INCLUDE (src_chain_id,
  dst_chain_id)`. That is everything the `ChainBridgeFilter` reads besides the
  key, so an arm is an index-only scan. This matters when the scope rejects an
  address's rows:
  - Production (3.0M messages): `0x59211b…` has 1.04M messages as sender and
    0.35M as recipient, all on unindexed chain 68414, so the default scope
    rejects every row.
  - The old single-OR query walked the whole table and ran for more than 2
    minutes.
  - Without `INCLUDE`, the arms would still fetch 1.4M heap rows just to
    check the chain ids.
  - With it, the arms read only index entries: O(freq(address)), not
    O(table) or O(page). An index cannot know which chains the config
    indexes.
  - Adding a filter column to the messages scope means adding it to these
    `INCLUDE` lists, or the arms lose index-only scans.
- The arms are still a planner choice, not a guarantee. With the default
  `random_page_cost = 4`, a very hot address (29% of rows on the dev DB) made
  the recipient arm walk `crosschain_messages_pagination_idx` on keyset
  pages: up to 5,808 rows removed by the filter. The planner assumes the
  address is spread uniformly over time. With `random_page_cost = 1.1`
  (SSD), every page used `*_ts_idx` at about 40–60 buffers. Check that
  setting before blaming the query.
- Transfers address search has no such index, because its key leads with the
  parent's `init_timestamp`. It stays planner-dependent at any
  `random_page_cost`. On the dev DB, an address with 4% of transfers walked
  the messages pagination index with a transfers probe per message: 68,804
  buffers for page 1. `:byAddress` transfers behaves the same. A
  denormalized timestamp on transfers would close it.

## Catch-Up Batches Arrive In Descending `(block, log_index)` Order

`LogStream` sorts realtime batches ascending and catch-up batches
**descending** (the `.map` after each stream in `log_stream.rs`), and
`evm::group_logs_by_transaction` keeps input order. Any per-transaction logic
that depends on log order must sort its group ascending by `log_index` first.
The OP interop indexer cuts relay windows at each `RelayedMessage` and
collects candidate `ExecutingMessage`s per window; unsorted, the windows are
wrong. `indexer/op_interop/indexer.rs` sorts each group before `plan_and_report`,
and `test_replay_reversed_log_order_gives_same_result` pins it.

## `protocol_metadata` Upsert Is A Shallow `||`, Except For The `op_interop` Key

`crosschain_messages_on_conflict` merges `protocol_metadata` with a plain
JSONB `||`: a key in the incoming value replaces the stored key wholesale.
For `op_interop` it merges one level deep instead
(`jsonb_set(S || E, '{op_interop}', S->'op_interop' || E->'op_interop')`).
That namespace is one object with a sub-object per leg (`source`,
`destination`, `executing_message`), and a source-only flush can follow a
complete one: a retry or rescan re-reads the source block after the message
was finalized and evicted. With a shallow `||` the incoming `{op_interop:
{nonce, source}}` would erase the stored `destination`. A new namespace that
holds per-leg sub-objects needs the same rule; one that does not should keep
the shallow merge. See ADR-018.

## A One-Sided Replay Of A Finalized OP Interop Message Leaves A `pending_messages` Row

(An unsettled leftover against a terminal row is refused by the guarded
overwrite, never merged; ADR-022.)

If a retry or rescan re-reads only one chain's block of an already finalized
OP interop message (for example only the source block), the new buffer entry
holds one leg, consolidates as `initiated`, is flushed (non-regressing, so the
canonical row keeps its `completed` status and destination columns) and, once
stale, is offloaded to `pending_messages`. It can never finalize because the
other leg is not re-read. This is harmless to the canonical row and is not a
leak to chase. `test_replay_source_only_after_completion_keeps_destination`
asserts the single leftover row. See ADR-018.

The finality reader (ADR-025) does not create such a row: it skips the legs of
settled messages. A retry or a catch-up that reads the block after the reader
still does. Such a row with only the send goes away at the message's expiry
deadline; one with only the relay stays.

A plain restart is the most common trigger. The realtime stream restarts at
`realtime_cursor` inclusive (`scanning REALTIME logs from_block=<cursor>`), and
the cursor only rests on blocks that held events, so each restart re-reads one
event block per chain. Observed on the OP staging pair (2026-12-02): after a
restart, one `pending_messages` row appeared for a `completed` message whose
source block was re-read while its relay block on the other chain was not
(the other chain's cursor had already moved past it). So expect up to one
such row per finalized message leg sitting on a cursor block, per restart.

The two sides are not symmetric. A source-only replay reaches the upsert; a
**destination-only replay does not repair the message**: `consolidate` returns
`Ok(None)` for an entry without a source leg. Ingestion still writes the
block's `executing_message` rows (unlinked, or keeping an existing link) and
its `relayed_message` row (linked), but the message row and the
`sent_message` row are not touched, the rescan reports no failure, and the
only trace is the leftover `pending_messages` row. So a relay that was stored
wrongly — typically unpaired, because the `cross_l2_inbox` version window was
misconfigured and its `ExecutingMessage` resolved `WrongVersion` (a warning,
not a failed block) — is **not** repaired by rescanning the destination range
alone. To repair an OP interop message:

1. If a configured window caused it (a version boundary or `started_at_block`),
   correct the configuration and restart the indexer first. The registry is
   built from the configuration at startup and a rescan decodes with it, so a
   rescan under the old configuration drops the same log again and still
   reports success.
2. Rescan both of its blocks: the destination block and the source block
   (`protocol_metadata.op_interop.source.block_number` of the stored row).
   With both legs the entry consolidates, the one-level metadata merge adds
   the missing `executing_message` key, the ledger upsert adds the missing
   row, and the pending row is removed.

The same holds for a message that is already `expired` because its relay was
missed: the terminal merge accepts `expired` → `completed`, but only an entry
with both legs reaches it, so a destination-only rescan leaves the row
`expired`.

## An OP Interop ETH Transfer Row Exists Only If The Source Block Was Ingested By A Build That Derives It

The transfer is built by `consolidate` from the source leg's payload
(ADR-019). A message stored before that code shipped has no transfer row, and
a destination-only replay writes nothing. To add transfers to older messages,
rescan both chains' ranges; a source-only rescan also works (it upserts the
transfer and the projection counts it once) but leaves one `pending_messages`
row per message, as described above.

## `op_interop_events` Writers; The Link Is Never Cleared

Ingestion writes every leg (linked) and every execution (unlinked); the flush
writes the legs again and links the delivering execution. Both go through
`upsert_op_interop_events`. `message_id` / `message_hash` merge with
`COALESCE(EXCLUDED, stored)`, so neither write order clears a link. As a
result, a link or a nested identifier written wrongly is never repaired by a
replay; the one-level `op_interop` metadata merge never removes a key either.

`state` has its own rule: a stored `confirmed` stays, any other state takes the
incoming one. The `*_seen_at` stamps are set once, and `retracted_seen_at` stays
as history on a revived row. `apply_leg` keeps the same rule for the leg in the
buffer entry; change both or neither.

- Do not let an incoming state replace `confirmed`, and do not stop `confirmed`
  from replacing `retracted`: the finality reader finds the legs of a range by
  their confirmed rows, so a confirmed leg with a `retracted` row would never be
  checked and would settle a message on a replaced block (ADR-025).
- Do not forbid `retracted → provisional` to the flush. A flush with an older
  copy of the entry can write `retracted` over a leg the overlay has just
  brought back, and only the next flush repairs the row (ADR-026).

A new column still needs a rule that holds in every write order.

The table has five writers: confirmed ingestion, overlay ingestion, the flush,
the `UPDATE` of the sweep and of the overlay (`provisional → retracted`) and the
finality reader (the same upsert, and `confirmed → retracted`). Never write it
outside `upsert_op_interop_events` and `retract_op_interop_events`. See ADR-020,
ADR-022, ADR-025 and ADR-026.

## Every OP Interop Ledger Row Is Written At Ingestion, Before The Buffer Actions

`process_batch` plans every transaction, writes every leg and every execution
in one upsert, then applies the buffer actions. A write failure attributes the
blocks of every row as failed, and those blocks apply **nothing** to the
buffer: they are replayed whole, like a block with an invalid row. Applied
anyway, a relay could finalize its message before the replay, and the replay
would then put that relay into a fresh entry with no source, which never
finalizes (the one-sided leftover below).

The checkpoint can pass such a block (it certifies scanning; see "A Checkpoint
Certifies Scanning, Not Correctness"). The failure ledger is the guarantee.
Writing after the actions would open a single-fault window: a stop after
maintenance flushed the block's entry, but before the write.

## Two Reads Of The Same Source Log In One Relay Window Are Indistinguishable

When a pull read of the very `SentMessage` being relayed shares the relay's
window, both candidates match. The lower log index is linked, which may be the
pull read in a multicall that placed it before the relay. Identity is
identical and only `log_index` differs. Telling them apart needs a call trace.

## `replace_existing` Bypasses The Terminal Status Guard

`ConsolidatedMessage.replace_existing` makes `flush_to_final_storage` delete
the stored `crosschain_messages` row (`delete_replaced_messages`, cascading
to its transfers) before the upsert. The delete checks neither the status
nor `stats_processed`: a terminal or already-counted row goes, and the
replacement is a fresh row with `stats_processed = 0`. The terminal guard in
`crosschain_messages_on_conflict` never sees the old row. Only AMB
`messageId` collisions set the flag; that path predates ADR-021 and stays as
it is. A new path that deletes or rewrites a canonical row must not reuse
it: it must refuse a row whose status is terminal
(`MessageStatus::is_terminal`) or whose `stats_processed > 0`. See ADR-021.

## A Retraction Cannot Be An Upsert: Destination Columns Are Only Ever Filled

`crosschain_messages_on_conflict` never writes `NULL` into `dst_chain_id`,
`dst_tx_hash` or `recipient_address`. It keeps the stored value when the
stored status is terminal and the incoming one is not; in every other case
it takes `COALESCE(incoming, stored)`. The `protocol_metadata` merge removes nothing but
`unresolved_destination`. Re-flushing a message without its destination leg
therefore leaves the old destination on the row, and a client that reads
`dst_tx_hash` as "delivered" keeps showing it. Retracting a destination leg
needs a dedicated statement that clears those columns and refuses terminal
or counted rows (ADR-021). The status-merge matrix test in `persistence.rs`
pins this.

For OP interop an unsettled entry is that dedicated statement: the guarded
overwrite `crosschain_messages_overwrite_unsettled` (ADR-022). It refuses
counted rows and terminal rows, except a `completed` that has not settled
(ADR-025).

## Only The Overlay Writes `provisional`; Pick The `ReadMode` By Where You Read

`process_batch` takes a `ReadMode`: `Overlay` stamps legs `provisional`,
`Confirmed` and `Final` stamp them `confirmed`. A confirmed row over a block
that is later replaced is retracted only by the finality reader, and only above
its cursor. A new caller must pick the mode by where it reads: above the
confirmation tag (`Overlay`), at or below it (`Confirmed`), or at or below
`finalized` as the finality reader does (`Final`). A `Confirmed` caller must
also go through `RunContext::confirmed_write_guard`, which checks logs at or
below the final frontier against the node. The flush of an entry whose leg the
overlay has brought back writes `provisional` too (ADR-026). See ADR-022 and
ADR-025.

## An Overlay Or Sweep Mutation Must Never Record A Block

`MessageBuffer::alter` records the block, and `realtime_cursor` passes cold
blocks, so a provisional block recorded through `alter` can move the cursor past
the confirmed head. It cannot be undone (cursors are forward-only) and a lost
hot entry would never be re-read. Overlay legs use `alter_unrecorded`; the sweep
uses `alter_existing_durably`. See ADR-022.

The finality reader uses `alter_unrecorded` too, for confirmed data. That is
safe only because it persists the entries itself before its own cursor moves
(ADR-025).

## Unsettled Entries Are Persisted With Their Flush

A partial entry whose consolidation is `unsettled` is written to
`pending_messages` in the same maintenance transaction as its canonical row, so
the row never reflects a buffer state a crash could lose. As a result,
`pending_messages` may hold a row for an entry that is still hot. The persisted
copy is marked flushed at the version consolidated, so a restored copy does not
re-flush an older state over a newer row. See ADR-022.

Since ADR-025 a leg is unsettled until it is confirmed **and** final, so every
message between `safe` and `finalized` is persisted this way.

## `invalidated` And Relay-Retracted Entries Stay In `pending_messages`

Expected, not a leak: such an entry stays partial (a revival or a re-relay can
still arrive) and is offloaded when stale. The count is bounded by the reorg
rate. See ADR-022.

## The Guarded Overwrite Must Stay On `batched_upsert`

`crosschain_messages_overwrite_unsettled` refuses terminal and counted rows
with `ON CONFLICT DO UPDATE … WHERE`. When every row of a statement is refused,
PostgreSQL reports zero affected rows; `Insert::exec` turns that into
`DbErr::RecordNotInserted`, which would roll back the whole maintenance
transaction on every cycle. `batched_upsert` goes through `TryInsert`, which
maps it to a normal `Conflicted` result. Never call `Insert::exec` for it.

## The OP Sweep Frontier Is Not The Tagged Head

The sweep retracts provisional rows at or below `sweep_frontier`, the end of
the last confirmed realtime range whose failures are recorded
(`RangeProcessor::range_processed`). The RPC tag head would retract a leg whose
confirming batch is not yet read or committed, and nodes of one pool can
disagree about it. `confirmed_reach` is raised before a batch writes and the
frontier after it, so `reach >= frontier`. Both start at `realtime_cursor - 1`
after a restart. That start is safe only if every block below the cursor was
applied or recorded as failed. A stop between the maintenance commit that
moved the cursor and the `record` of a failed block of the same batch (ADR-005's
batch in flight) leaves an unrecorded failed block below it: the sweep can
then retract a leg that block would have confirmed (a false `invalidated`),
and the expiry gate can pass a relay that block held (a wrong `expired`).
Neither is closed below the finality cursor (ADR-022, ADR-023). Above it the
finality reader corrects both: it applies the block's logs, and the confirmed
expiry clock does not pass the block before that (ADR-025). Heights inside an
open failed range are not swept until their retry succeeds. See ADR-022.

The expiry job (ADR-023) has two clocks, not one: the confirmed frontier `F =
min(sweep_frontier, final_frontier)` and the overlay's coverage clock `U`
(`ChainProgress.overlay_run`). `U` is usable only when the overlay's run joins
`sweep_frontier` (`run.start <= sweep_frontier + 1`, `run.end >
sweep_frontier`, and the run's end time known); otherwise the job uses `F`.
A fact proven by `U` is provisional.

## The OP Overlay Never Writes At Or Below The Confirmed Reach

While running, the overlay can fall behind the confirmed stream (fetch errors,
slow ticks, a node whose tag head runs ahead), so both streams can read the
same heights. An overlay apply of a log the confirmed stream already applied, after maintenance evicted the completed
message, would create a fresh buffer entry that never finalizes. The overlay
therefore drops logs at or below the reach and holds the reach lock through its
write and apply; the confirmed path raises the reach under the same lock before
its write. The lock is never held across an RPC call. See ADR-022.

The overlay's coverage run (`overlay_run`) is published under the same lock,
and it starts above the reach read under that lock (`applied_from =
max(from, reach + 1)`). A run that started at or below the reach would claim
blocks the confirmed stream owns.
The run is cut without that lock when a reorg is found (step 3 of the tick,
ADR-026).

## With A Stalled Confirmation Tag, Every OP Message Stays `pending_finality`

On the Lagoon devnets the `finalized` tag stalled for more than a day. With the
overlay, every relayed message there stays `pending_finality` until the tag
(`safe` since 2026-12-03) passes its block. That is correct, not a bug.

While `finalized` stalls, messages still complete at `safe`, but none settles
or is counted, and `pending_messages` grows (ADR-025).

## A Drop Of The OP `safe` Tag Does Not Mean A Reorg

On op-supernode, the EL `safe` of every chain in the dependency set moves
back in several ways. Seen on a local devnet, 2026-12-16/17:
- **During each invalidation,** it drops to the finalized head for 2–4 s,
  then comes back with the same hashes. No block changed.
- **During an L1 reorg,** it first steps back one block at a time, on blocks
  that are replaced later. At the supernode's reset it drops to the
  finalized head for 11–16 s (genesis on a young chain, so `safe` reads 0).
  After the reset it can step back one block and return to the same block.

`finalized` itself never moved back, even while the devnet's L1 `finalized`
did: the supernode ignores a lower L1 signal. The confirmed stream reads a
head behind its cursor as "wait" (ADR-018), which is what keeps all of this
harmless. Anything that reacts to `safe` going back, such as a rewind or a
reorg alarm, must compare block hashes at the cursor, not head numbers: by
number, a dip, a one-block flicker and a real rollback look the same.

The finality reader (ADR-025) reacts to `finalized` only and compares block
hashes, so a `safe` dip cannot trigger it.

## An L1 Reorg Below `safe` Leaves A Silent False `completed`

A deep enough L1 reorg rewrites L2 blocks the OP indexer has already
confirmed. On a local op-supernode devnet (2026-12-16, rerun 2026-12-17):
- **The chains.** The send was re-included one or two blocks lower, and the
  relay vanished.
- **The indexer** kept the message `completed` and counted, with its ledger
  rows `confirmed` on orphaned hashes. It never read the re-included send:
  the confirmed stream resumes above its cursor, and the overlay reads
  nothing at or below the confirmed reach.
- **Nothing reports it.** There is no WARN and no `indexer_failures` row. A
  restart resumes from the stored cursor, which is above the leg.

The only trace is a ledger `block_hash` that is no longer canonical at its
height. A reindex from an empty database would read the canonical chain (not
tried), but it loses the ledger observations ("OP Ledger Observations Cannot
Be Rebuilt By A Reindex").

Fixed 2026-12-29 (ADR-025) for blocks above `finalized`: the finality reader
corrects the row about one `safe → finalized` gap later, before it is counted,
with a WARN per orphan. A message settled before that release keeps its false
`completed`. When both its blocks are read again after the upgrade and one leg
is then orphaned, the counted row stays as it is and the new buffer entry stays.

## The External Stats Service Counts Provisional Relays And `invalidated` Rows

It counts a provisional relay as received (`dst_tx_hash IS NOT NULL`) until its
retraction clears it and that day is recomputed; a day whose only received
message was retracted keeps its value until a full recompute; its all-message
charts count `invalidated` rows. Since 2026-12-03 the overlay cannot be turned
off, so these discrepancies are live wherever OP interop runs, until the stats
service excludes `invalidated`. They need a retraction, which needs an unsafe
block to be replaced, so they are rare. See ADR-022.

It also counts an OP interop `completed` before the message settles, so it can
differ from this service's stats for one `safe → finalized` gap (ADR-025).

## OP Ledger Observations Cannot Be Rebuilt By A Reindex

Provisional and retracted rows and their detection times exist only because the
overlay saw them live. A reindex reads confirmed blocks only; dropping the
database loses those observations for good.

## Indexer Metrics Need The Launcher's `prometheus` Version

The indexer metrics (`lazy_static` + `register_*!`) go into the default
registry of the `prometheus` version the logic crate links. `/metrics` is
served by `blockscout-service-launcher`, from the default registry of the
version *it* links. Two versions in the tree means two registries: everything
compiles and runs, and `/metrics` shows only the HTTP middleware metrics. The
workspace pinned `0.13` against the launcher's `0.14` from the service's
first commit, so no indexer metric was ever exported until the pin moved.

When bumping `blockscout-service-launcher`, bump the workspace `prometheus` to
the version it uses (`cargo tree -d -e normal` must not list `prometheus`).
`tests/metrics_endpoint.rs` in the server crate fails when they diverge.

## A Failed `eth_getLogs` Window Narrows; One Block Over The Cap Still Stalls

After a failed `eth_getLogs`, the catch-up and realtime streams
(`log_stream.rs`) halve the next request (`narrowed_width`, the same function
the ledger's retry sweeps use) and double it back to `batch_size` after each
success. A window that a node refuses as too dense no longer stalls the chain:
`-32602 query exceeds max results 20000` on the OP staging private RPC, or
`-32020 backend response too large` on the public gateway. The realtime tip
error (`from block is greater than latest block`) keeps the width.

Inside a long dense stretch every other request is refused, because the window
grows back after each success, and each refusal logs `failed to fetch catchup
logs batch, retrying` or `failed to fetch realtime logs` with `next_window`.
The 2026-12-07 load test on op-int-0 is such a stretch: blocks 824910–825338
hold 158400 `SentMessage`, up to 440 a block, so the private node took at most
45 blocks per request. No fixed `batch_size` got through it before the change:
2000, 200 and 100 all stalled there. After it, a stand catch-up over
824900–825500 at `batch_size` 200 needed 25 requests, 12 of them refused, and
stored exactly the 158400 messages an independent `eth_getLogs` count finds.

What still stalls: one block with more logs than the cap, which is retried
forever as before, and any error unrelated to size, which repeats at one block
until it clears. A forward fetch failure never reaches the failure ledger
(ADR-005, amendment 2026-12-09).

The OP overlay (`op_interop/overlay.rs`) narrows and widens like the others
(ADR-026). It reads from above the confirmed reach to the head, at most
`batch_size` blocks, so it usually reads only the block or two that are new
since the last tick. A wider read happens after a start, a stall or a reorg.
While such a read is refused and repeated with a narrower window, new messages
wait.

`batch_size` is again a throughput setting, not a correctness one. The OP
staging pair (`config/op-interop`, staging set) runs at the `justfile` default
of `200`.

## `max_rps` Does Not Cover The Pool's Health Probes

`PoolState::health_tick` (`provider_layers.rs`, present since the service's
first commit) sends `eth_blockNumber` to every node that is not in cooldown
once per `health_period` (default 1 s), calling the node's service directly.
The `max_rps` limiter is only consulted by `pick_node` and `dispatch`, so a node
receives up to `max_rps + 1000 / health_period_ms` calls per second. A failed
probe is ignored: it neither counts as a node error nor starts a cooldown. In a
one-node pool the probes buy nothing (the pool head is that node's own head, so
the `max_block_lag` check can never exclude it; cooldown expiry is checked by
time in `is_node_available`). `pool_config.health_period`
(`INTERCHAIN_INDEXER_CHAINS__<id>__POOL_CONFIG__HEALTH_PERIOD`) thins them out.

Do not assume the probes are what trips a rate limit, though. On the OP staging
pair (2026-12-01, both chains from one machine, `max_rps: 1`, caught up) the
steady state drew 7.1 HTTP 429 a minute with `health_period` 1 s and 6.7 a
minute with 10 s: no real change. With the overlay on, each OP chain wants about
1.5 calls a second at the default `pull_interval_ms` of 2000 (realtime tag head
0.5, overlay `latest` 0.5, overlay `eth_getLogs` 0.5; *since 2026-12-14* the
overlay's `latest` is `eth_getBlockByNumber("latest", false)`, which also gives
the head's block time, not `eth_blockNumber`; the count is the same), so at `max_rps:
1` the limiter is saturated all the time and the gateway still refuses part of
it. Whether that gateway limits per IP across `op-int-0` and `uni-int-0`, or
weights `eth_getLogs` more heavily, was not established.
*Since 2026-12-30* (ADR-026) the overlay also asks for one more header per tick
when the head moved by two or more blocks since the last one. That request and
its `eth_getLogs` are JSON-RPC batches of two calls: one request for the limiter,
two calls for an endpoint that counts them.

The 429s matter because three in a row put the node into a 60 s cooldown
(`error_threshold` / `cooldown_secs`), and a chain with one RPC node then stops
entirely, the OP overlay included. With `max_rps: 2` both staging chains
stalled ~60 s about every 90 s; with `max_rps: 1`, 9 stalls of 60 to 80 s in 29
minutes during catch-up. Catch-up throughput barely depends on `max_rps` there:
the catch-up stream sleeps `pull_interval_ms` after every window.

## OP Interop: The Flush Does Not Know The Clock

**OP interop: the flush does not know the clock.** `consolidate` has no clock,
so a clock expiry is a fact (`clock_expiry`) the expiry job puts into the
buffer entry; the fold turns it into `expired`. Writing the status directly
would leave the entry `initiated` in `pending_messages` forever and race a
relay that is read but not yet flushed. The fold decides by the stored
`expiry_deadline`; the expiry queue only schedules when to look, by
`init_timestamp + window` (ADR-023, decision 2 amended 2026-12-14).

## OP Interop: `MessageExpired` And `RefundETH` Arrive After Eviction

**OP interop: `MessageExpired` and `RefundETH` arrive after eviction.** The
clock job expires and evicts a message about 7 days after the send;
`MessageExpired` comes 8+ days after it and `RefundETH` later still. Both land
in a fresh entry with no source and reach the stored row only through
`Consolidate::detached_evidence` (ADR-023, ADR-015). Both reach the row only
when their block is final (ADR-025).

## An OP Clock Fact Must Prove Expiry Where It Is Stored

**Symptom (fixed 2026-12-07):** an OP interop message whose source was
retracted and re-included later stayed `initiated` for good, although the
destination's frontier had passed its new deadline.

**Root cause:** `Message.clock_expiry` kept the first fact it was given. The
expiry job could set it while the source was provisional, which expires
nothing. A re-included source has a later block time, so its deadline can be
later than the held fact's frontier time, and later ticks kept that old fact.
The same rule made the job touch every selected entry on every tick: an entry
that could not expire was re-versioned once a minute until its `u16` buffer
version overflowed (about 45 days), and from then on the destination's whole
pass failed.

**Fix:** `Message::prove_clock_expiry` stores a fact only when the entry folds
to `expired` with it and did not before, and then replaces the held one. An
entry that cannot expire yet is not changed and not versioned. A regression
test must move the re-included source's timestamp, not only its block hash
(`test_expiry_a_reincluded_source_expires_against_a_later_frontier`).

*Updated 2026-12-14:* a fact also has a kind. A provisional fact (proven by
the overlay's coverage clock) is replaced by a confirmed one (the upgrade),
never the other way: a confirmed fact or an on-chain `MessageExpired` is never
downgraded. A repeated provisional fact does not re-version an entry that is
already `expired`, or the `u16` overflow above comes back.

## A Batch Pass That Stops On Zero Progress Starves The Rows After It

**Symptom (fixed 2026-12-07):** newer OP interop messages to a destination
never expired while older due rows to it could not expire yet (provisional
sources whose confirmed read failed or lags).

**Root cause:** the expiry pass re-read the first 1000 due rows by
`(init_timestamp, id)` and stopped when that batch expired nothing, so the
same unready rows were the whole pass on every tick. Removing only the
zero-progress break turns it into an infinite loop over the same batch.

**Fix:** one pass walks the due rows in keyset order past the last inspected
`(init_timestamp, id)` until a short batch, whatever each batch expired. The
select also skips rows whose stored `op_interop.source.safety` is not
`confirmed`, so provisional sources are not restored every minute for
nothing. Any batched job that re-selects with `LIMIT` and no cursor has the
same trap.

*Updated 2026-12-14:* the select is gone. The in-memory expiry queue keeps the
lesson as an invariant: every checked id leaves the due prefix (it is removed,
held, or moved to a time not before the clock time), so unready items cannot
fill a batch again. A batch error is retried one key at a time, so one bad
entry does not starve its destination either. The general lesson stands for
any batched job.

*Updated 2026-12-14 (fixed):* `42fb8d3c` made `alter_batch` return the batch
error, without rescheduling, when every key also failed alone, to back off a
destination on a database outage. That condition also holds for one poisoned
pending payload alone in its batch: the item stayed in the due prefix, failed
every pass, and since the due batch runs first it kept healthy held entries
from being confirmed and evicted after `F` passed their deadlines. The
shortcut is gone: every failed key is rescheduled by one interval. **The
number of failed keys cannot show how wide the cause is.** Detect a shared
failure where it shows on its own: here the gate reads the database earlier
in the same pass and backs off when it cannot
(`test_expiry_a_lone_failing_due_key_neither_backs_off_nor_blocks_the_held_batch`).

## Terminal Guards Can Drop Late Facts After A CAS-Retained Flush

**Symptom (fixed 2026-12-07):** a confirmed `RefundETH` was in
`op_interop_events` but missing from `extra.op_interop.refund` of an `expired`
message whose source had once been reorged.

**Root cause:** an OP entry that ever held a retracted candidate stays
`is_unsettled()` for good, so every flush of it goes through
`crosschain_messages_overwrite_unsettled`, whose `WHERE` refuses a terminal
row whole, `protocol_metadata` included. When `RefundETH` entered the entry
while maintenance committed its `expired` snapshot, the version check kept the
newer entry (correctly), but its next flush met the now-terminal row, wrote
nothing, and maintenance evicted the entry as final.

**Fix:** `flush_to_final_storage` also runs the regular merge for unsettled
entries with a terminal status, after the overwrite (ADR-022, amendment
2026-12-07). A guard that refuses a row whole is only safe when the entry it
refused for is not evicted afterwards; check the eviction side of any new
guarded write.

## Every OP Buffer Mutation Goes Through The Expiry Queue Wrappers

`ExpiryQueue::{alter, alter_unrecorded, alter_existing_durably}`
(`op_interop/expiry_queue.rs`) call `sync` inside the buffer's mutator, under
the entry's `DashMap` guard, so the queue follows the entry. A direct
`MessageBuffer::alter*` call on an OP entry, in code or in a test, leaves the
queue out of step: its message can stay `initiated` until the next restart.
The wrappers also apply the final flag (`Message::mark_final`, ADR-025), so a
direct call can leave a leg that never becomes final.
The four call sites are `events.rs` `apply_action` (`alter` for a confirmed
read, `alter_unrecorded` for an overlay or a final read), `sweep.rs`
`retract_in_buffer` (`alter_existing_durably`), the expiry job
(`alter_existing_durably`) and `finality.rs` `settle_legs`
(`alter_existing_durably`). A new mutation path uses a wrapper (ADR-023
decision 4, amended 2026-12-14).

## The OP Expiry Queue Is Loaded Once At Start

There is no DB refill. A direct SQL edit of `crosschain_messages` (a status
or a deadline fixed by hand) is not seen until a restart. The load is a
snapshot, so stale items are harmless: an item whose message completed and
was evicted after the load read it as `initiated` reaches the missing-entry
fallback, which finds a row that is not `initiated` and drops the item
quietly, with no error stage and only a `debug` log. Do not chase these.
Only an `initiated` row with no entry is unexpected; it logs `warn` and counts
`missing_entry`.

## An `expired` OP Interop Row Can Still Have A Buffer Entry

A provisional expiry (proven by the overlay's coverage clock, ADR-023
decision 3) is stored as `expired` but is not final, so its entry is held, hot
and then in `pending_messages`, until the confirmed frontier
(`min(sweep_frontier, final_frontier)`) passes the deadline. That takes about
one `finalized` lag, and longer while `finalized` stalls. It is expected, not a leak:
`op_interop_expiry_held_items` shows the count, and a restart rebuilds the
held items from `pending_messages` joined to the `expired` rows. A held entry
that receives an overlay relay keeps its row `expired` while the entry is
`pending_finality`.

## A `completed` OP Interop Row Can Still Have A Buffer Entry

Between `safe` and `finalized` this is expected, not a leak. The row has
`protocol_metadata.op_interop.final = false` and `stats_processed = 0`, and the
entry is held, hot and then in `pending_messages`. The finality reader marks the
legs final; the next flush sets the marker to `true`, counts the message and
evicts the entry. See ADR-025.

Every other status carries the marker too: `true` when every active leg is
final, `false` before that and for good on an `invalidated` row. Write `true`,
never drop the key: the metadata merge does not remove one, so a stale `false`
would keep the row out of the stats forever.

## An OP Interop Message Can Be Counted While It Is `initiated`

This needs a destination that leaves the bridge's config: such a send counts
without a relay (ADR-004), once it is final. If the destination returns, the
counted row shows the relay only when the relay is final. Until then the message
stays `initiated` at `safe`, although its buffer entry holds the relay. That is
expected: a counted row cannot be moved back, so it takes final legs only
(ADR-025, I4).

## A Block The Finality Reader Cannot Process Stops Settling For Its Chain

**Symptom:** `interchain_indexer_op_interop_finality_frontier` stands still
while the `finalized` head moves, and
`interchain_indexer_op_interop_finality_errors_total{stage}` rises. Statuses
look fine, but messages with a leg on that chain are no longer counted.

**Where to look:** the WARN `OP interop finality reader could not settle a
range` names the chain, the range and the stage. The reader writes nothing to
`indexer_failures`; it repeats the same range until it succeeds.

Stage `fetch` on every tick can mean:

- an RPC that does not accept a JSON-RPC batch;
- `the node that answered has finalized block X only`: a node of the pool, or
  one behind the balancer, that stays behind. Take it out.

Stage `strict` on every tick can mean a node that leaves out logs, or answers
`eth_getLogs` by `blockHash` wrongly (the logs of another block, or an empty
list). The error text names the block. Point the chain at another node; nothing
was written meanwhile.

A failure after the logs reached the buffer (stage `settle`, `flush`, `retract`
or `cursor`) re-applies them on every tick. That is safe for any time: a repeat
that changes nothing does not raise the entry's `u16` version
(`MessageBuffer::alter_unrecorded`). See ADR-025.

## The Head And The Data Can Come From Two Nodes

Every request picks a node of the pool again, and one URL can be a balancer too.
A check of an answer against another answer of the same pool proves only that
the two agree: a node that is still on an old fork agrees with itself. The
health check does not help near the tip (`max_block_lag`, 100 blocks), nor in a
pool of one. When a decision cannot be undone, ask for the data and for the head
it depends on in one JSON-RPC batch, which one node answers
(`log_stream::final_answer`, ADR-025 decision 4).
The OP overlay does the same with the block `latest` named
(`log_stream::block_hash`, `fetch_logs_on_chain`, ADR-026). Its decisions can be
undone, but a missed reorg gives no second signal.

## A Ledger Row Is Not Proof That Its Log Was Applied

The ledger row is written before the buffer action. A crash between that write
and the persist of the hot entry leaves a row whose log no entry holds. This is
why the finality reader applies every log of its range again instead of reading
only what the ledger lacks (ADR-025).

## Catch-Up Completion Skips The Hot-Entry Cursor Barrier

This window is closed for a graceful stop, whose drain writes every hot entry
(ADR-024). It stays open for a crash, a forced stop and an instance that failed.

A hot buffer entry holds the cursors at its blocks, so a restart re-reads
anything only memory held. The catch-up completion write is the exception:
`mark_catchup_complete` sets `catchup_max_cursor` to `start_block - 1` with
`LEAST`, past every hot entry of the finished catch-up, and nothing raises it
again. An entry that is not written through (a confirmed `initiated` source,
a relay read before its source) lives only in memory until `hot_ttl`, so a
restart in that window loses it for good. OP streams pass
`LogStream::before_catchup_complete`, which persists every hot entry
(`MessageBuffer::persist_hot`) first (ADR-023, amendment 2026-12-07).
Avalanche, AMB and xDai do not, and keep the window: a lost entry leaves its
message `initiated`. Passing the same hook is a one-line change for them.

## `TooManyRedirects` From Every `https` RPC Means The RPC Client Has No TLS

alloy re-exports `reqwest` 0.13 with `default-features = false`, and its only
TLS backends come from alloy's `reqwest-*-tls` features. The default feature
set includes `reqwest-rustls-tls`, so declaring alloy with
`default-features = false` and an explicit list drops TLS unless the list names
one of them. The build passes, the tests pass (anvil and mocks speak `http`),
and every `https` RPC fails at runtime. #1814 shipped exactly that
(2026-12-01).

The error depends on the environment. Behind an HTTP proxy (`HTTPS_PROXY`, as
on a developer Mac) the client sends the request to the proxy in plain text,
the node answers `301` to the same `https` URL, and the loop ends in
`error following redirect ... too many redirects` on every node of every chain,
so the pool rotates between them and the indexer stops. Without a proxy, as in
a pod, it is `error sending request`. `curl` to the same URL works either way.

The workspace enables `reqwest-native-tls`: it reuses the OpenSSL stack our own
`reqwest` 0.12 already links, so no new crate enters the lockfile and
aws-lc-sys stays out of the build (the reason #1814 trimmed the features).
`provider_layers::rpc_client_builder` calls `tls_backend_native()`, which
exists only with that feature, so trimming it again fails the build instead.
