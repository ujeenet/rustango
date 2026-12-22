# Cache

A cache keeps the answer of slow work for a short time, in memory, Redis, your database or files. Cargo features: `cache`, `cache-redis` for Redis, `cache-page` for whole pages; other names: memoize, key-value store, TTL, page cache, feature flags.

## When to use

- Use it for data that is slow to build and may be a little old.
- Don't use it as the only place of data you need: any entry can vanish.
- To let several servers work together see [locks](locks.md).

## Cargo feature

`cache` (in `batteries`), `cache-redis`, `cache-page` (not in `batteries`).

## Example

```rust
use std::sync::Arc;
use std::time::Duration;

use rustango::cache::{get_or_set, BoxedCache, CacheScope, InMemoryCache};
use rustango::core::tenant::TenantSlug;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // In an app: rustango::cache::from_settings_async(&settings.cache).await?
    let cache: BoxedCache = Arc::new(InMemoryCache::new());

    let minute = Some(Duration::from_secs(60));
    let build = || async { 42_i64 }; // slow work: runs only on a miss
    let total: i64 = get_or_set(&*cache, "home:total", build, minute).await?;
    assert_eq!(total, 42);
    cache.delete("home:total").await?; // after a write

    // Many tenants: each one gets its own keys.
    let acme = CacheScope::for_tenant(cache.clone(), &TenantSlug::new(7, "acme")).app();
    acme.set("home:total", "1", minute).await?;
    assert_eq!(cache.get("home:total").await?, None);
    Ok(())
}
```

## Options

- `[cache] backend`: `memory` (default), `redis` with `redis_url`, `file`, `null`. `DatabaseCache::new(pool, "rustango_cache")` is built in code.
- `get_json` / `set_json` for your own types, `incr`, `incr_within` (only up to a maximum), `add` (only if absent), `delete_prefix`, `touch`.
- Whole pages: `CachePageLayer::new(cache).timeout(..)`. Switches: `cache::feature_flags::FeatureFlags`.

## Errors

- `CacheError`: the cache did not answer. Do the work without it.

## Traps

- `InMemoryCache` is per process: with two servers each one has its own values and its own counters.
- Under tenancy a plain key is shared by all tenants. Use `CacheScope::for_tenant`, and mount `CachePageLayer` inside the tenancy layer.
- `get_or_set` stores what the closure gives. If the work can fail, use `get_json` and `set_json`, and store only a good answer.
- `from_settings` (not async) panics for `redis` and `db`. Use `from_settings_async`.
- Delete the key when you write the data, or people see old values until the time ends.

## Full guide

[Caching](https://github.com/ujeenet/rustango/blob/main/docs/caching.md)
