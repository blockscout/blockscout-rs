---
paths:
  - "interchain-indexer-logic/src/indexer/**"
  - "interchain-indexer-logic/src/message_buffer/**"
  - "interchain-indexer-logic/src/log_stream.rs"
  - "interchain-indexer-server/src/**"
globs:
  - "interchain-indexer-logic/src/indexer/**"
  - "interchain-indexer-logic/src/message_buffer/**"
  - "interchain-indexer-logic/src/log_stream.rs"
  - "interchain-indexer-server/src/**"
---

# Async Patterns Rules

Rules for async code in indexers, message buffer, and server components.

## Trait Methods

Prefer stabilized Rust async traits for statically-dispatched traits.
Use `#[async_trait]` only when dynamic dispatch (`dyn Trait`) is required.

```rust
pub trait CrosschainIndexer: Send + Sync {
    async fn start(&self) -> Result<(), Error>;
}
```

If the trait must be used as a trait object (`Box<dyn CrosschainIndexer>`), use
`#[async_trait]` intentionally and document why dynamic dispatch is needed.

## Shared State

Use `Arc<RwLock<T>>` for shared mutable state snapshots across tasks.
Use channels when ownership transfer or event
fan-out is the natural model.

```rust
// Good
pub struct Service {
    state: Arc<RwLock<State>>,
}

// Access
let state = self.state.read().await;
```

## Per-Key Locking

Use `DashMap` only when keyed-concurrency contention is real and measured.
For simpler flows, prefer explicit lock-based maps for clearer locking behavior.
When using `DashMap`, follow its locking caveats carefully to avoid deadlocks.

```rust
// Good: lock-free concurrent hashmap
let buffer: DashMap<Key, Entry> = DashMap::new();

// Atomic get-or-insert
buffer.entry(key).or_insert_with(|| Entry::new());
```

Safety notes:
- Do not hold `DashMap` guards across `.await` points.
- Avoid nested access patterns that can re-enter the same shard lock.

## Sync Locks

Prefer `std::sync::{Mutex, RwLock}` for sync locks.
Lock poisoning is useful as a signal after panic-related corruption.
Use `parking_lot` only with explicit justification (for example, measured hot
paths where std locks are a bottleneck).

```rust
use std::sync::RwLock;

// For non-async contexts
let guard = self.cache.read().expect("lock poisoned");
```

## Stream Processing

Use `StreamExt` combinators for async streams:

```rust
use futures::StreamExt;

while let Some(batch) = stream.next().await {
    process(batch).await?;
}
```

## Task Spawning

Always handle task join errors:

```rust
let handle = tokio::spawn(async move {
    // task work
});

// Later
match handle.await {
    Ok(result) => { /* use result */ }
    Err(e) => tracing::error!(err = ?e, "task panicked"),
}
```

For long-lived tasks:
- Store `JoinHandle`s on the owning service. An indexer instance hands its tasks
  to `InstanceLifecycle` (below).
- If task startup can fail, log and continue per indexer when possible instead of aborting all workers.

## Start/Stop Invariants

Indexer instances follow ADR-024.

- `start()` is one-shot. An instance that was started or stopped is not started
  again; build a new one.
- `start()` hands its indexing future, maintenance loop and drain to
  `InstanceLifecycle::start`. An indexer has no `stop()` of its own: it is
  stopped through `lifecycle()`.
- The indexing future returns `Ok` only after the stop token was cancelled, and
  only after it finished the unit of work it had started.
- Never race a database write or a `MessageBuffer` change against the stop
  token. Race only waits and reads: sleeps, ticks, RPC fetches.
- Work that must outlive an HTTP request goes through
  `BridgeSupervisor::exclusive`, never `tokio::spawn` in a handler: its runtime
  belongs to one HTTP worker and can end before the work does.

## Graceful Shutdown

- A state change that must happen on every exit belongs to the owner of the
  task (`InstanceLifecycle`), which also sees errors and panics.
- No leaked per-key locks or entries after early returns.
- Background loops end at the stop token.
