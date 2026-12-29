# Bridge Lifecycle: Stop, Start And Wipe

Read this to stop, start or wipe the indexer of one bridge, to find out why a
bridge is not indexing, or to deploy the service. The design is in
[ADR-024](../adr/024-bridge-indexer-lifecycle.md).

| Method | Effect | Stored data |
|---|---|---|
| `stopBridge` | the bridge's indexer stops | kept |
| `startBridge` | a new indexer starts from the stored checkpoints | kept |
| `wipeBridge` | indexing starts from scratch, unless an operator stopped the bridge | **deleted** |

The service and the other bridges go on in all three cases.

## Before You Call

Set `BASE` to the service URL (with `server.http.base_path`, if set) and `KEY`
to your write API key (`read -rs KEY`). Keys, the request format and the audit
log are described in [write-api.md](write-api.md). All three methods need
`bridge_id` and `reason` (1 to 1000 characters, for example a ticket link).

Look at the bridge first:

```sh
curl -sS "$BASE/api/v1/status/indexers"
```

| Field | Meaning |
|---|---|
| `bridge_id`, `bridge_name` | the bridge |
| `state` | `running`, `stopping`, `stopped`, `wiping` or `failed: <reason>` |
| `operator_stopped` | `true` when an operator stopped the bridge and no start was requested since |
| `state_since` | when this state began |

`running` says that the indexer is alive, not that it moves. For progress see
`GET /api/v1/status/indexing?bridge_id=1` and the log.

A bridge is listed only if it is enabled and an indexer can be built for it. The
methods refuse other bridges with `400`. `name` is empty for a bridge whose
indexer was never built in this process.

## Stop

```sh
curl -sS -X POST "$BASE/api/v1/admin/indexing:stopBridge" \
  -H 'content-type: application/json' -H "x-api-key: $KEY" \
  -d '{"bridge_id":1,"reason":"TICKET-1"}'
```

```json
{"audit_id":"17","state_before":"running","state_after":"stopped","changed":true,"drained":true}
```

The call returns when the indexer has stopped. With the default settings this
takes up to about 20 s. If your client gives up earlier, the stop goes on; check the
status.

- `drained: true`: everything the indexer held in memory is in the database.
- `drained: false`: the indexer was aborted, or the last write failed. The log
  event `indexer stopped` and the errors before it say why. The next start reads
  again from the stored checkpoints. That does not always cover what was only in
  memory: see the gotcha "Catch-Up Completion Skips The Hot-Entry Cursor
  Barrier". To read a range again, [rescan it](block-range-rescan.md).
- `drained: null`: no indexer was running.
- `changed: false`, `audit_id: null`: the bridge was already stopped by an
  operator. Nothing happened.

While a bridge is stopped:

- the API serves the data already stored; nothing new appears;
- on AMB and xDai, validator confirmations of messages in flight can be missing
  after the next start, also after a graceful stop, and such a message can stay
  `initiated` instead of `ready_to_claim` until it is executed. A stop during
  catch-up costs the most. To repair it, [rescan](block-range-rescan.md) the
  blocks that were read before the stop, on both chains in one request. A restart
  of the service loses them the same way;
- **the stop is kept in memory only. A restart or redeploy of the service starts
  the bridge again.** To keep a bridge off, disable it in `bridges.json`.

A `failed` bridge can be stopped too. It becomes `stopped` and
`operator_stopped`, so a wipe will not start it.

## Start

```sh
curl -sS -X POST "$BASE/api/v1/admin/indexing:startBridge" \
  -H 'content-type: application/json' -H "x-api-key: $KEY" \
  -d '{"bridge_id":1,"reason":"TICKET-1"}'
```

The response has the same fields; `drained` is always `null`.
`changed: false` means the bridge was already running.

A `200` means that the indexer started, not that it will stay up. Check the
status after a while. The service does not restart a failed bridge by itself:
fix the cause and call `startBridge`.

`startBridge` uses the configuration read at startup. If the fix is in
`chains.json`, `bridges.json` or an environment variable, restart the service
instead. That also starts the bridges an operator stopped.

## Wipe

A wipe deletes everything the indexing of one bridge has stored: messages,
transfers, AMB/xDai confirmations and anomalies, the OP interop ledger, pending
messages, failed ranges (queued rescans included), checkpoints and the bridge's
statistics. **It cannot be undone.**

### Check First

- **Only one process of the service runs.** Never wipe during a rollout.
- **The RPC nodes still serve the history** down to the configured
  `started_at_block` of every chain. What they do not serve is lost for good.
  The same is true for blocks below a `started_at_block` that was raised since
  they were indexed, and for a chain that was removed from the bridge in
  `bridges.json`: the dry run warns about such a chain.
- **The RPC of every chain of the bridge works now.** After a wipe there are no
  checkpoints, and without them the indexer needs the current head of every chain
  to start. One chain without a working RPC keeps the whole bridge `failed` and
  empty, also the healthy chains. The dry run does not check this. A bridge that
  is `running` proves nothing: with checkpoints it lives with a dead RPC.
- **Postgres has free disk** for the WAL of one large delete, on the primary and
  the replicas.
- Take a backup if the data may be needed again.

### 1. Dry Run

```sh
curl -sS -X POST "$BASE/api/v1/admin/indexing:wipeBridge" \
  -H 'content-type: application/json' -H "x-api-key: $KEY" \
  -d '{"bridge_id":1,"reason":"TICKET-2","dry_run":true}'
```

Nothing is written. Read:

| Field | Meaning |
|---|---|
| `impact.bridge_name` | confirm that this is the bridge you mean |
| `impact.rows` | rows that would be deleted, per table |
| `impact.chains` | current cursors and `start_block`, the block indexing will walk down to |
| `impact.open_failed_blocks` | blocks in failed ranges now |
| `impact.will_start` | `false`: an operator stopped the bridge. It stays stopped and empty after the wipe |
| `impact.warnings` | what the wipe cannot bring back |
| `confirmation_token`, `token_expires_at` | needed to apply |
| `last_wipe` | the last wipe since the service started |

### 2. Apply

```sh
curl -sS -X POST "$BASE/api/v1/admin/indexing:wipeBridge" \
  -H 'content-type: application/json' -H "x-api-key: $KEY" \
  -d '{"bridge_id":1,"reason":"TICKET-2","confirmation_token":"<from the dry run>","confirm_bridge_name":"<impact.bridge_name>"}'
```

The token is valid for 10 minutes, for the key that asked for it, and until a
wipe of the bridge is committed. A failed wipe does not end it.

`200` with `operation_id` means the wipe was **accepted**, not finished. Keep
the `operation_id`.

**No response, or not sure that it was accepted? Do not apply again.** Do a dry
run and read `last_wipe`: if `actor` is your key name and `started_at` is the
time of your call, the wipe was accepted. Go on with step 3.

### 3. Watch The Wipe

The status shows `state: wiping`. When it shows another state, run the dry run
again and read `last_wipe`:

| Field | Meaning |
|---|---|
| `operation_id` | compare with yours. `last_wipe: null`, or another id: the service restarted, see [below](#if-the-service-restarted) |
| `actor`, `started_at`, `finished_at` | whose wipe it is, and when |
| `phase` | `stopping`, `deleting`, `starting`, then `done` or `failed` |
| `audit_id` | set once the data is deleted, also if a later step failed |
| `error` | a summary; the causes are in the log, under the `operation_id` |

A dry run changes nothing, but it returns a new token. Do not apply it unless
you want a second wipe.

`phase: done` means the data is deleted and the indexer started, or was left
stopped because of `will_start: false`. To index a stopped bridge, call
`startBridge`.

Check the `state` again a minute after `done`. `failed: failed to fetch … block
for chain …` means that the RPC of that chain does not work: call `startBridge`
when it does.

The delete is one transaction. It fails when it waits longer than 30 s for one
lock. On a large bridge `deleting` can last long. To see whether it still works,
list the sessions of the bridge with the query
[below](#failed-database-sessions-of-the-indexer-are-still-open). `active` means
that it works or waits for a lock: wait. No session, or `idle in transaction` for
minutes, means that the connection died: restart the service and go to
[If The Service Restarted](#if-the-service-restarted).

To cancel a wipe, restart the service while the phase is `stopping` or
`deleting`, then check the audit log the same way.

### After A Failure

Find your `last_wipe.error`:

| `error` | Data | What to do |
|---|---|---|
| ends with `; and the indexer did not start` | intact | fix the cause, `startBridge`, then wipe again |
| starts with `nothing was deleted:` | intact | fix the cause (usually [open sessions](#failed-database-sessions-of-the-indexer-are-still-open)), then wipe again |
| `failed to …` (session, transaction, lock timeout, checkpoints, rows) | intact | read the log; wait for the blocking work to end; wipe again |
| `the commit failed; nothing was deleted` | intact | read the log; wipe again |
| `the data was deleted, but the indexer did not start` | **deleted** | fix the cause and call `startBridge`. Do not wipe again |
| `the wipe task ended unexpectedly` | unknown | call `startBridge` first (it ends the session of the wipe), then read the audit log [below](#if-the-service-restarted): a row means deleted |

After the other failures with intact data the service starts the indexer again by
itself, unless an operator stopped the bridge.

### If The Service Restarted

`last_wipe` is lost on restart. A restart during the deletion normally abandons
the wipe, but a commit that was already sent can still take effect. Starting a
bridge ends every session that the old process left, so first check that the new
process did that: the state of the bridge is not
`failed: database sessions of the indexer are still open`. Then read the audit
log:

```sql
SELECT id, occurred_at, actor, request->>'operation_id' AS operation_id, result->'rows' AS rows
FROM write_api_audit_log
WHERE method = 'WipeBridge' AND request->>'bridge_id' = '1'
ORDER BY occurred_at DESC
LIMIT 5;
```

A row with your `operation_id` (without one: with your key name and the time of
your call) means the data was deleted. No row means nothing was deleted: request
the wipe again if you still need it.

### What Users See While The Bridge Re-Indexes

- The bridge's messages, transfers and statistics disappear when the delete
  commits.
- They come back as indexing goes, from the newest blocks down to
  `started_at_block`. Old data returns last.
- Per-chain unique user counts are recalculated shortly after the delete, and
  then on the usual period, so they lag behind the re-sync. With
  `stats.chains_recalculation_period_secs = 0` they are not recalculated at all.
- Watch `GET /api/v1/status/indexing?bridge_id=1`. The re-sync is complete when
  every chain has `catchup_complete: true`. `failed_blocks > 0` means holes are
  still being retried.

### What A Wipe Does Not Repair

- Bridges, contracts, chains and the configuration.
- Token metadata and icons.
- Bridged-token assets: a wrong merge caused by this bridge stays.
- OP interop provisional and retracted observations cannot be read again.
- History that the RPC nodes no longer serve.

## Errors

The error body is `{"code": <gRPC code>, "message": "..."}`.

| HTTP | Message | What to do |
|---|---|---|
| 400 | `bridge <id> is not a configured, enabled bridge with an indexer` | check `bridge_id` in the status |
| 400 | `failed to start the indexer: …` | fix the cause, call `startBridge` again |
| 400 | `confirm_bridge_name must equal the configured name of the bridge` | copy `impact.bridge_name` |
| 400 | `confirmation_token from a dry run is required` | pass the token unchanged |
| 400 | `confirmation token is expired or already used; …` | do a dry run and read `last_wipe` first: your wipe may be done already. Only if it is not, apply with the new token |
| 400 | invalid `reason` or body | fix the request |
| 401 | `missing or invalid x-api-key` | see [write-api.md](write-api.md) |
| 409 | `another operation is in progress on bridge <id>; retry` | a stop, start, wipe or rescan runs. Wait and retry; before you repeat a **wipe**, read `last_wipe`: it may be your own |
| 409 | `the service is shutting down; retry` | retry against the new process |
| 409 | `database sessions of the indexer are still open; retry` | see [below](#failed-database-sessions-of-the-indexer-are-still-open) |
| 500 | `internal server error` | read the server log |

`stopBridge` and `startBridge` write their audit row **before** they act. After
an error the row can exist although nothing changed. Check the status.

## A Bridge In `failed`

| `state` | Cause | What to do |
|---|---|---|
| `failed: the indexer did not start` | setup error | read the log event `failed to start indexer`, fix, `startBridge` (its response also names the cause) |
| `failed: database sessions of the indexer are still open` | a fence did not complete | see below |
| `failed: <other reason>` | the running indexer died (error or panic) | read the log event `indexer instance failed`, fix, `startBridge` |

### `failed: database sessions of the indexer are still open`

The service could not prove that the old database sessions of the bridge are
gone, so it does not start a new indexer. Call `startBridge` to try again. (After
a failed `stopBridge`, calling `stopBridge` again also retries; its response then
has `drained: null`.)

If it fails again, read the log (`indexer not started`, `fence of`) and check:

- the database answers;
- only one process of the service uses this database;
- the service connects directly to Postgres, not through a transaction-mode
  pooler;
- which sessions are left, and whose they are (replace `1` with the bridge id):

  ```sql
  SELECT pid, usename, state, xact_start, application_name
  FROM pg_stat_activity
  WHERE datname = current_database() AND application_name LIKE 'iidx:b1:%';
  ```

If only one process runs and the sessions stay (for example they belong to a
role the service may not terminate), end them with
`SELECT pg_terminate_backend(<pid>);` as an administrator, then call
`startBridge`.

## Deployment Requirements

- **Grace period of at least 25 s** with the default settings. On SIGTERM or
  SIGINT the service drains all bridges within
  `indexer_lifecycle.drain_timeout_secs` (15 s) and then ends their sessions
  within `fence_timeout_secs` (5 s); add a margin. The Kubernetes default of
  30 s is enough. Raise it when you raise these settings.
- **`Recreate` rollout strategy, one replica.** A new process ends the database
  sessions of the old one at startup, and two processes must never index the
  same bridge. So the old pod has to be gone before the new one starts.
- **Connections.** Every enabled bridge uses up to
  `indexer_lifecycle.db_max_connections_per_bridge` + 1 connections (5 by
  default) on top of the main pool. Keep the total below `max_connections`.
- **A direct connection to Postgres.** No transaction-mode pooler such as
  PgBouncer.

The settings are listed in the README
(`INTERCHAIN_INDEXER__INDEXER_LIFECYCLE__*`).
