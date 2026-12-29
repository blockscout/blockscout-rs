# ADR-024: Bridge Indexer Lifecycle — Supervisor, Fence, Stop, Start And Wipe

**Date:** 2026-12-23

**Authors:** @EvgenKor

**Status:** Accepted

## Context

An operator needs to stop, start and wipe one bridge while the service and the
other bridges go on. Before this, `stop()` aborted an indexer's tasks wherever
they were and awaited nothing, and after startup nothing could replace an
instance.

Two facts make "stop, then delete" unsafe by itself:

- a statement that is already on its way to Postgres cannot be taken back by
  aborting the task that sent it, and it can commit later;
- with sqlx 0.8, a dropped `BEGIN` can leave a pooled connection inside a
  transaction (see `gotchas.md`).

## Decision

### 1. A supervisor owns the instances

`BridgeSupervisor` owns the indexer of every enabled bridge for which one can be
built. Every start builds a **fresh instance** with its own small database pool;
an instance is one-shot. An instance is built only after a **completed fence**
of every session of its bridge. Operations on one bridge are serialized by its
lock, and they never wait for it: a second one is refused.

### 2. Two ways to stop

- **Graceful**: a token is cancelled, every task finishes the unit of work it
  started, then a last maintenance cycle writes the whole message buffer (the
  drain). When the deadline passes, the instance is aborted.
- **Forced**: abort, wait until the tasks are gone, no drain.

A drain is allowed **only when every task ended normally at a batch boundary**.
The cursor treats an interval without in-memory entries as scanned. After an
abort, an error or a panic a batch can be half applied, and draining the buffer
would move the cursor past events that were never processed. For the same
reason catch-up is **never marked complete after a batch was discarded** at the
stop: `LogStream` takes the stop token itself and ends without the completion
write.

### 3. The connection fence

Every connection of an instance carries its own `application_name`
(`iidx:b<bridge_id>:<process>:<n>`). A fence closes the pool, calls
`pg_terminate_backend` on the matching sessions and counts them until none is
left. After that nothing of those sessions can still take effect. A stop fences
the sessions of that instance; a start and a wipe fence all sessions of the
bridge, whichever process opened them, because a `COMMIT` of a wipe can outlive
the process that sent it.

Preconditions:

- a **direct connection** to Postgres. Behind a transaction-mode pooler the
  server sessions are shared and `application_name` does not identify them;
- the service role may terminate its own earlier sessions.

The fence matches sessions of **its own database only**, because one Postgres
server can host several deployments. It does **not** cover a second live process
of the same deployment: that process opens new sessions at once, and each
process ends the sessions of the other. Deployments must not overlap.

### 4. An operator stop lives in memory

A restart of the service starts every enabled bridge. There is no stored state
to get out of step with the configuration. A requested start ends the operator
stop, also when the start fails.

### 5. The audit row of Stop and Start is written before the action

A runtime action cannot share a transaction with its audit row (ADR-016). The
row is committed first: a bridge never changes without a trace, and a row whose
action then failed is possible.

### 6. Wipe

`WipeBridge` deletes what the indexing of one bridge has stored.

- **Delete set** (`BRIDGE_DELETE_SET`): messages, transfers, confirmations,
  anomalies, the OP interop ledger, pending messages, failed ranges,
  checkpoints and the per-bridge statistics. `stats_asset_edges` is first: an
  asset merge of another bridge writes edges and then transfers, and the
  opposite order deadlocks.
- **Keep set** (`BRIDGE_KEEP_SET`, `bridge_contracts`), and everything without a
  `bridge_id`: bridges, chains, tokens, bridged-token assets, the audit log.
  A test fails when a new table with `bridge_id` is in neither set.
- **One transaction**, together with the audit row. After a failed `COMMIT` the
  audit row tells the outcome.
- **No drain**: the data goes away. The indexer is stopped by force and fenced.
- **Two-step challenge**: a dry run reports the impact and returns a token. The
  token is an HMAC, keyed with the digest of the caller's key, over the bridge,
  the expiry, the actor and the id of the last committed wipe. It is checked
  under the lock, so a repeated or delayed request cannot wipe twice.
- The job runs in the background. A bridge stopped by an operator stays stopped.

## Alternatives Considered

### Alternative 1: Wipe at process restart

A stored request that the next start executes before it starts the indexers.

**Cons:**
- A wipe of one bridge restarts all of them.

### Alternative 2: Abort the tasks and take `LOCK TABLE`

**Cons:**
- A statement still in the socket escapes the lock: it runs after the delete.
- The lock blocks the other bridges.

### Alternative 3: Cooperative stop alone

**Cons:**
- It covers neither errors nor panics, nor a task that does not leave in time.

## Consequences

### Positive

- One bridge can be stopped, started and wiped while the others run.
- A normal shutdown writes the message buffer (see ADR-005).
- A dead instance is noticed, fenced and shown as `failed`.

### Negative

- Every enabled bridge uses connections on top of the main pool.
- Rollouts must not overlap.
- An operator stop and `last_wipe` are lost on restart.
- Every graceful stop of an AMB or xDai bridge, a normal shutdown included, can
  lose validator signatures whose message was not read yet; during catch-up more
  than the abort did before. A message can then stay `initiated` instead of
  `ready_to_claim` until it is executed. Messages, transfers and statistics are
  not affected. A rescan of both chains repairs it. Closing it needs the
  correlation state in the database.
- A wipe removes the checkpoints, and without them an instance starts only when
  every chain of the bridge returns its head. One chain without a working RPC
  keeps the whole wiped bridge empty.
- A connection that dies without a reset packet during the wipe's `DELETE`
  leaves the wipe in `deleting` until the service restarts.

## References

- ADR-005 — failed-range ledger; ADR-016 — operator write API
- `.memory-bank/runbooks/bridge-lifecycle.md`
- `interchain-indexer-server/src/supervisor/`,
  `interchain-indexer-server/src/services/admin/{lifecycle,wipe}.rs`,
  `interchain-indexer-logic/src/indexer/lifecycle.rs`,
  `interchain-indexer-logic/src/write_api.rs`
