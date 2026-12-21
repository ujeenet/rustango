# Locks, semaphores and StampedCache

These let several servers work together: a lock lets one in at a time, a semaphore lets a few in, and `StampedCache` tells all of them that a value changed. Cargo feature: `cache`; other names: distributed lock, mutex, leader election, concurrency limit, cache invalidation.

## When to use

- Lock: only one server may run an import or a sweep.
- Semaphore: a partner allows five calls at once, over all your servers.
- `StampedCache`: a value that is slow to build stays in memory, but every server must see a change.
- Inside one database transaction use `Model::objects().select_for_update()` instead, see [transactions](transactions.md).

## Cargo feature

`cache` (in `batteries`).

## Example

```rust
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use rustango::cache::distributed_lock::{AcquireError, DistributedLock};
use rustango::cache::{BoxedCache, CacheScope, InMemoryCache};
use rustango::core::tenant::TenantSlug;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Several servers need Redis or DatabaseCache here.
    let cache: BoxedCache = Arc::new(InMemoryCache::new());

    // One at a time: the lock lives 60 s, wait at most 1 s for it.
    let lock = DistributedLock::new(cache.clone());
    match lock.acquire("import", Duration::from_secs(60), Duration::from_secs(1)).await {
        Ok(guard) => {
            println!("importing");
            guard.release().await;
        }
        Err(AcquireError::TimedOut) => println!("another server does it"),
        Err(e) => return Err(e.into()),
    }

    // At most five at a time, for each tenant.
    let five = NonZeroU32::new(5).expect("not zero");
    let calls = CacheScope::for_tenant(cache, &TenantSlug::new(7, "acme"))
        .semaphore("partner-api", five, Duration::from_secs(30))?;
    let permit = calls.acquire(Duration::from_secs(1)).await?;
    permit.release().await;
    Ok(())
}
```

## Options

- `try_acquire` asks once; `acquire` waits.
- Semaphore: 1 to 256 places, `ttl` at least 30 seconds, renewed for you. `permit.lost()` ends when the place is gone.
- `CacheScope::for_tenant(..).stamped("name", 500, max_age)`, then `get_or_load(key, ..)` and `invalidate(&pool, key)`.

## Errors

- Somebody else is in: `AcquireError::TimedOut` for a lock, `SemaphoreError::Full` for a semaphore.
- Both: `Refused` when you ask inside `atomic`, `Cache` when the cache did not answer.

## Traps

- With `InMemoryCache` or `NullCache` a lock holds nothing between servers.
- A lock is not renewed: choose a time longer than the job. A semaphore permit is.
- Take the lock first, then open the transaction.
- `StampedCache` asks the shared cache at each read. For one plain row just read the row.

## Full guide

[Sharing work between pods](https://github.com/ujeenet/rustango/blob/main/docs/caching.md#sharing-work-between-pods)
