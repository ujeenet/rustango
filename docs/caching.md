# Caching

Caching stores the result of expensive work (a heavy query, a rendered
fragment, a third-party API call), so the next request gets it instantly instead
of recomputing. **Rustango** gives you one `Cache` trait with swappable backends
(in-memory, Redis, database), a compute-on-miss helper (`get_or_set`), and typed
JSON helpers. Swap the backend without touching a single call site.

[![Caching in Rustango: get_or_set checks the cache, runs the factory only on a miss, stores the result with a TTL, and serves hits instantly; the same Cache trait backs InMemory, Redis, and DB](img/caching.png)](img/caching.png)

> **New to a term here?** *cache*, *TTL*, *key*, *backend*? See the
> [glossary](glossary.md).

> **Source:** `rustango::cache` (`Cache`, `InMemoryCache`, `NullCache`,
> `get_or_set`, `get_json`, `set_json`, `BoxedCache`, `from_settings`), behind
> the `cache` feature (on by default). `RedisCache` needs the `cache-redis`
> feature (off by default).
>
> **Runnable version:** every snippet is copied from
> [`cache_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/cache_doc.rs)
> (`cargo test -p rustango --test cache_doc`); the database backend is dogfooded
> on SQLite by
> [`cache_db_backend_sqlite_live.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/cache_db_backend_sqlite_live.rs).

## Table of contents

- [Step 1 — Pick a backend](#step-1--pick-a-backend)
- [Step 2 — get / set / delete](#step-2--get--set--delete)
- [Step 3 — get_or_set (cache-aside)](#step-3--get_or_set-cache-aside)
- [Typed JSON values](#typed-json-values)
- [TTL and expiry](#ttl-and-expiry)
- [Swapping backends](#swapping-backends)
- [Feature flags](#feature-flags)
- [Caching under multi-tenancy](#caching-under-multi-tenancy)
- [Sharing work between pods](#sharing-work-between-pods)
- [Caching whole pages](#caching-whole-pages)
- [Reference](#reference)
- [See also](#see-also)

---

## Step 1 — Pick a backend

Every backend implements the same `Cache` trait, so your code is identical
whichever you choose. App code holds a **`BoxedCache`** (`Arc<dyn Cache>`) and
never names the concrete type:

```rust
use rustango::cache::{BoxedCache, InMemoryCache};
use std::sync::Arc;

let cache: BoxedCache = Arc::new(InMemoryCache::new());
```

| Backend | Feature | `[cache] backend` | Use for |
|---|---|---|---|
| `InMemoryCache` | `cache` | `memory` *(default)* | dev, tests, single process (per-process HashMap + TTL) |
| `RedisCache` | `cache-redis` | `redis` | production; shared across replicas |
| `DatabaseCache` | `cache` | `db` / `database` | production without Redis; a `rustango_cache` table |
| `FileCache` | `cache` | `file` | one file per key under `file_cache_dir`; shared only if the directory is |
| `NullCache` | `cache` | `null` / `none` | disable caching (every read misses); handy in tests |

There is no `postgres` value. The DB backend is `db` or `database`. Values
are lowercase. An unknown or mis-cased value (`Redis`, a typo), or `file`
without `file_cache_dir`, is refused: `from_settings` panics at boot and
`from_settings_async` returns the error. A per-process stand-in would break
what a shared cache guarantees.

`FileCache` sweeps one sixteenth of its directory for expired entries every 16
writes. Call `FileCache::purge_expired()` on a schedule to sweep it all. New
directories are created 0700 and entries 0600 on Unix.

---

## Step 2 — get / set / delete

The core of the trait is four async methods. `set` takes an optional TTL
(`None` = no expiry); `get` returns `Option<String>` (`None` on a miss):

```rust
use rustango::cache::{Cache, InMemoryCache};

let cache = InMemoryCache::new();

assert_eq!(cache.get("greeting").await?, None);     // miss
cache.set("greeting", "hello", None).await?;        // store, no expiry
assert_eq!(cache.get("greeting").await?.as_deref(), Some("hello"));
assert!(cache.exists("greeting").await?);

cache.delete("greeting").await?;                    // gone
```

There are batch variants too: `get_many` / `set_many` / `delete_many`.

---

## Step 3 — get_or_set (cache-aside)

This is the one you'll reach for most. `get_or_set` returns the cached value. Or,
on a miss it runs your factory, stores the result with a TTL, and returns it.
The factory **only runs on a miss**:

```rust
use rustango::cache::get_or_set;
use std::time::Duration;

let stats: HomeStats = get_or_set(
    &*cache,                       // &dyn Cache
    "home:stats",
    || async { compute_home_stats(&pool).await },   // runs only on a miss
    Some(Duration::from_secs(60)),                   // cache for 60s
).await?;
```

The backing test calls `get_or_set` twice for the same key and asserts the
factory ran **exactly once**: the second call is served from the cache.

> **Invalidate on write.** Cache-aside means stale data until the TTL expires.
> For data that changes, also `delete(key)` when you write it, for example from a
> [`post_save` signal](orm.md) you send after the save (saving does not send
> it). Then the next read recomputes.

---

## Typed JSON values

`get_json` / `set_json` serialize any `Serialize`/`Deserialize` type to JSON, so
you cache structs and lists, not just strings:

```rust
use rustango::cache::{get_json, set_json};

#[derive(serde::Serialize, serde::Deserialize)]
struct Profile { id: i64, name: String }

set_json(&*cache, "profile:7", &profile, None).await?;
let back: Option<Profile> = get_json(&*cache, "profile:7").await?;   // None on a miss
```

(`get_or_set` uses these under the hood, which is why its value type must be
`Serialize + Deserialize`.)

---

## TTL and expiry

Pass a `Duration` to `set` (or `get_or_set`) and the entry disappears after it.
Verified: a 50 ms entry is readable immediately and gone after 80 ms.

```rust
cache.set("flash", "x", Some(Duration::from_millis(50))).await?;
// ...50ms later...
assert_eq!(cache.get("flash").await?, None);   // expired
```

`InMemoryCache::with_default_ttl(d)` sets a default TTL applied when you pass
`None`.

### A TTL is an upper bound, not a guarantee

`InMemoryCache` is **size-bounded by default**: 256 MiB or 100 000 entries,
whichever it hits first, with approximate-LRU eviction. A flood of unique keys
cannot grow the process without limit, but it does mean **an entry can vanish
before its TTL expires** if it is the least recently used when the budget is
reached. Eviction drops already-expired entries first, then the least-recently
used, until both are 10% under budget. Entries written with `set_forever`
(feature flags) are outside the budgets and never evicted while they stay within
their own caps: 16 MiB or 10 000 entries (`.with_max_pinned_bytes(..)` /
`.with_max_pinned_entries(..)`). Past those, new `set_forever` entries are stored
as ordinary, evictable entries and a warning is logged once.

So treat a cache read as "may be absent" even inside the TTL. That is true of
every cache backend, but here it has a cause you can reason about and tune:

```rust
InMemoryCache::new()
    .with_max_bytes(512 * 1024 * 1024)   // raise the budget
    .with_max_entries(0)                 // 0 = unbounded (pre-bounding behaviour)
```

TTL itself is enforced lazily, on read. There is no background eviction
thread, so an expired entry still occupies its slot until something asks for it
or eviction reaches it.

---

## Swapping backends

Because everything is the `Cache` trait, switching from in-memory to Redis is a
one-line change at startup. Config usually drives it, so it differs per
environment:

```rust
// Build the cache from `[cache]` settings. `from_settings_async` is the one
// to reach for — it can build the backends that need to connect.
let cache: BoxedCache = rustango::cache::from_settings_async(&settings.cache).await?;
```

| `backend` | `from_settings` (sync) | `from_settings_async` |
|---|---|---|
| `memory`, `null`, `file` | ✓ | ✓ |
| `redis` | **panics**: cannot be built synchronously | ✓ |
| `db` | **panics**: needs a runtime `&Pool` | error; build it where the pool is |

The sync resolver panics rather than substituting a backend.
It used to warn and
return an in-memory cache, which is not a degraded shared cache. It is a
different one. A per-process cache multiplies `CacheRateLimitLayer`'s limit by
the replica count, and stops `verify_single_use` failing closed, so the same
reset link works once per replica. Both of those are documented as working
*because* the cache is shared, and a warning at boot does not reach whoever
debugs that a week later.

`db` cannot come from `[cache]` at all, because `DatabaseCache` needs a pool
that settings do not carry:

```rust
let cache = DatabaseCache::new(pool.clone(), "rustango_cache");
cache.ensure_table().await?;
let boxed: BoxedCache = std::sync::Arc::new(cache);
```

Under tenancy, build it on the registry pool (`pools.registry_pool()`), not on a
tenant's pool, and give each tenant a view with `CacheScope::for_tenant` (see
below). A schema-mode tenant's login role creates nothing, so `ensure_table` on
its pool fails, and a migration cannot create a `rustango_*` table (`MV2-E034`).
The registry login creates the table once, on every backend and storage mode.

In production, point it at Redis (shared across all your replicas):

```rust
use rustango::cache::RedisCache;   // needs the `cache-redis` feature
let cache: BoxedCache = std::sync::Arc::new(RedisCache::new("redis://localhost").await?);
```

Same `get` / `set` / `get_or_set` calls. Only the constructor changed.

---

The security stores (login limits, account lockout, the rate limiter and the HMAC nonce store) count in the shared
cache, else per process. Every built-in serve path calls `cache::warn_weak_stores()` when it binds; it logs once, under
the target `rustango::security_stores`, each store that counts per process or stores nothing. With `RUSTANGO_ENV` set to `dev` or `test` the line is
logged at `debug`, so you do not see it on your own machine; unset, it stays a warning. If you serve the app
another way, call it yourself after building the app.

### Redis timeouts

A Redis that stops answering should not freeze your app. Two keys put a time limit (in milliseconds) on the Redis backend:

```toml
[cache]
backend = "redis"
redis_url = "redis://localhost"
redis_connect_timeout_ms = 5000   # one connect attempt
redis_command_timeout_ms = 2000   # one command, from send to reply
```

Leave a key out and the value above is used. A cache call that runs out of time returns a cache error, so the caller can fall back to the database.

---

## Feature flags

A feature flag is an on/off switch you flip at run time, without a deploy. Use it to ship code switched off, turn it on for a few people, then for everyone. `FeatureFlags` keeps the switches in any `Cache`, so use Redis when every replica must see the same state.

```rust
use rustango::cache::feature_flags::FeatureFlags;
use rustango::cache::{BoxedCache, InMemoryCache};
use std::sync::Arc;

let cache: BoxedCache = Arc::new(InMemoryCache::new());
let flags = FeatureFlags::new(cache);

flags.enable_for_user("new_checkout", "u-42").await?; // one person
flags.set_percentage("new_checkout", 25).await?;      // a quarter of everyone

if flags.is_enabled_for("new_checkout", "u-7").await {
    // new path
}
```

For one user the first rule that applies wins: their own override, then the global `enable` or `disable`, then the percentage. The percentage hashes the user id, so a person stays on the same side and does not flicker. `is_enabled(name)` reads the global switch only. When the cache cannot be read, the answer is `false`: an outage never turns a flag on. Flags never expire unless you call `.ttl(duration)`. Under tenancy, `FeatureFlags::for_tenant(&slug)` keeps the per-user overrides apart for each tenant.

---

## Caching under multi-tenancy

`Cache` is a flat `&str`-keyed store, which under tenancy makes the natural
key the leaky key: a handler (or worse a background task, which has no
ambient tenant to borrow from) writes `"stats:monthly"` for one tenant and
every other tenant reads it back.

Take the tenant's view with **`CacheScope::for_tenant(..).app()`** (a
`ScopedCache` under the hood), so the namespace is applied for you and the call
site cannot forget:

```rust
use rustango::cache::CacheScope;

// From the Org the resolver already produced:
let tenant = TenantSlug::of(&t.org).expect("a registry org");
let cache = CacheScope::for_tenant(shared.clone(), &tenant).app();

cache.set("stats:monthly", &json, ttl).await?;   // stored as tenant:#org:7:acme:app:stats:monthly
cache.get("stats:monthly").await?;               // reads only acme's entry
cache.clear().await?;                            // drops ONLY acme's entries
```

The view is itself a `Cache`, so it drops into anything taking a
`BoxedCache`: `cache_page`, `cache_fragment`, the rate limiters,
`DistributedLock`. It forwards to the inner backend with mapped keys rather
than reimplementing anything, so native primitives (Redis `INCRBY`, `SET NX`)
keep their atomicity. `get_many` / `set_many` / `delete_many` forward too, but no
shipped backend batches them yet: each is one round trip per key.

**Atomic counters and locks.** `Cache::incr` backs [rate limiting](middleware.md)
and per-account lockout; `Cache::add` (set-if-absent) backs `DistributedLock`.
`Cache::add` is atomic on all three: `RedisCache` (`SET NX`), `InMemoryCache`
(which holds its lock across the read-modify-write) and `DatabaseCache`, which
does the test-and-set under row locks so a race resolves to exactly one winner.
`Cache::incr` is atomic on all three too: `DatabaseCache` does it in one upsert.
`FileCache` does both under a per-entry lock, which holds only on one host.
`incr_within(key, by, max, ttl)` adds only when the result is at most `max`, and
answers `None` when it is not: a full bus leaves nobody half inside.
Inside a transaction on its own pool (`atomic_requests` opens one) `DatabaseCache`
refuses these calls, so give the cache a pool of its own.
So a `DistributedLock` or an exact counter works across replicas on Redis or
the database. Every backend counts over the full `i64` range; an overflow is
an error and leaves the counter as it was.
A stored value counts only in the exact form `incr` writes (`"7"`, `"-3"`);
`"+7"`, `"007"`, `" 5"` or `"abc"` count as 0 everywhere. A text value with a
NUL character is refused on every backend; store such data with `set_bytes`.

**Act only if the value is still yours.** A *pod* is one running copy of your
app. `delete_if(key, expected)` deletes a key only while it still holds the
value you expect. `touch_if(key, expected, ttl)` gives it a new lifetime under
the same rule. Both answer `true` when they did it.

```rust
// Write our own mark, for one minute.
cache.set("export:owner", "pod-7", Some(Duration::from_secs(60))).await?;

// Still ours? Then keep it one more minute.
let kept = cache.touch_if("export:owner", "pod-7", Some(Duration::from_secs(60))).await?;

// Done: remove our mark, but never the mark of another pod.
let removed = cache.delete_if("export:owner", "pod-7").await?;
```

Think of a coat check: you get a coat back only with the right ticket. The check
and the action are one step in every built-in backend, so no other pod can write
in between. A `DistributedLock` is released this way: a slow pod never frees the
lock of the next one. If you write your own `Cache`, implement both: the default
reads first and acts second, which is not safe against a race.

Inside an `atomic` block on the cache's own database both return
`CacheError::Refused`, because the answer is needed at once. A lock released
there is freed when the block ends.

Two things worth knowing:

| | |
|---|---|
| **It is a namespace, not a boundary** | Everything still lives in one backend, and code holding the *unscoped* cache can read any key. The point is that the ergonomic path is the correct one. |
| **`clear()` needs key enumeration** | It routes through `Cache::delete_prefix`, and every built-in backend implements it: `InMemoryCache` filters its map, `DatabaseCache` issues `DELETE … LIKE 'prefix%'` with `%`, `_` and the escape character themselves escaped, `RedisCache` uses `SCAN`+`MATCH` with glob metacharacters escaped, and `FileCache` scans its directory and matches the key stored in each entry. A backend that does not implement it now gets an **error** rather than a fallback. `DatabaseCache` stores keys over 255 bytes hashed and matches a prefix over 190 bytes on its first 190 bytes, so it may delete extra keys, never fewer. |

The unscoped `Cache::clear()` is still process-global, so reach for the scoped
view whenever a single tenant's change is what triggered the invalidation.

**Where the table lives.** `migrate` creates the table `rustango_cache` in every
tenant's own place: its database, or its schema. It never creates one in the
*registry*, the database that lists your tenants. So a `DatabaseCache` for one
tenant needs no setup:

```rust
// `pool` is the tenant's pool, for example `ctx.pool()` in a tenant job.
let cache = Arc::new(DatabaseCache::new(pool.clone(), "rustango_cache"));
let locks = CacheScope::for_tenant(cache, &tenant).locks();
```

Workers use only the tenants' databases. If the shared cache
(`configure_shared`) keeps its table in the registry's database, `run-workers`
stops at boot and says so. Give it Redis, or a database of its own.

Tenant keys are `tenant:#org:<id>:<slug>:<area>:<rest>`, one area each for
app keys, locks, permits, stamps, idempotency, pages, `KeyBy::Tenant` rate limits, sessions and
flag overrides. Login throttle, account lockout and the MCP key cache keep
their own layout and their own purge. A tenant app `clear()` drops only the `app` area, so it never frees
a running job's lock.

A purged tenant's slug can be reused by a new tenant. To make `purge-tenant`
delete the old tenant's keys, call
`rustango::tenancy::decommission::clear_on_purge(cache)` at boot for each cache
that holds them. The purge deletes every area there
(`CacheScope::for_tenant(cache, &tenant).purge()` does the same by hand).

---

## Sharing work between pods

A *pod* is one running copy of your app. These tools let several pods work
together. Use Redis or `DatabaseCache` for them: a memory cache is seen by one
pod only.

### Wait for a lock

A *lock* lets one pod at a time do a job. `try_acquire` asks once and gives up.
`acquire(name, ttl, wait)` asks again and again, for as long as you allow:

```rust
use rustango::cache::distributed_lock::{AcquireError, DistributedLock};

let lock = DistributedLock::new(cache.clone());
// The lock lives for one minute; wait for it for at most ten seconds.
match lock.acquire("import", Duration::from_secs(60), Duration::from_secs(10)).await {
    Ok(guard) => {
        run_import().await;
        guard.release().await;
    }
    Err(AcquireError::TimedOut) => println!("another pod is still importing"),
    Err(e) => return Err(e.into()),
}
```

The pause between two tries grows from about 50 ms to one second and is a bit
random, so waiting pods do not all knock at the same moment.

| Error | What it means |
|---|---|
| `TimedOut` | Somebody else held the lock the whole time. |
| `Refused` | You asked inside an `atomic` block. A wait there would keep the database transaction open. Take the lock first, then open the block. |
| `Cache` | The cache did not answer, so nobody knows who has the lock. |

The lock is not extended while you work. Pick a `ttl` longer than the job.

### Let only a few in: `Semaphore`

A *semaphore* is a lock with several places. Think of a car park with five
spots: the sixth car waits until one leaves. Use it when a partner API allows
only five calls at a time, over all your pods together.

```rust
use std::num::NonZeroU32;

let five = NonZeroU32::new(5).expect("not zero");
// Each tenant has its own five places. `Semaphore::new(cache, ..)` has one set for all.
let calls = CacheScope::for_tenant(cache.clone(), &tenant)
    .semaphore("partner-api", five, Duration::from_secs(30))?;

let permit = calls.acquire(Duration::from_secs(10)).await?;
tokio::select! {
    answer = call_partner() => save(answer?).await?,
    () = permit.lost() => return Err("we lost our place".into()),
}
permit.release().await;
```

The place you hold is called a *permit*.

- **You do not extend it yourself.** A permit is renewed every third of `ttl`.
- **A crashed pod blocks nobody for long.** Its permits end after `ttl`.
- **`permit.lost()`** returns when the renewals failed for too long, for example
  while the cache is down. Stop the work then: soon another pod may take the place.
- **Dropping a permit frees it** in the background. A server or `run-workers`
  that stops waits up to five seconds for that, so the next pod can take the place.

| Option | Rule |
|---|---|
| `permits` | 1 to 256. More is the error `TooManyPermits`. Use the same number in every pod. |
| `ttl` | At least 30 seconds, else `TtlTooShort`. |
| `try_acquire()` / `acquire(wait)` | Ask once, or try for as long as `wait`. |

`Full` means every place is in use. `Cache` means the cache did not answer.
`Refused` means you asked inside an `atomic` block.

**Keep the clocks in step.** With `DatabaseCache`, each pod uses its own clock to
decide what has expired. Clocks may differ by at most one sixth of `ttl`: 5
seconds for a `ttl` of 30 seconds. Redis uses its own clock only.

### Keep built values in memory: `StampedCache`

Some values are slow to build: a decrypted key, a compiled template. You want to
keep them in memory, but then every pod must learn when one changes.

`StampedCache` solves this with a *stamp*: a small random word in the shared
cache. The value stays in your pod's memory. At each read the pod looks at the
stamp. Same stamp: use the value in memory. New stamp: build it again. It is like
the date on a milk carton: you check the date, you do not taste the milk.

```rust
use rustango::cache::StampedCache;

// At most 500 values per tenant, and none older than ten minutes.
let keys: StampedCache<Arc<ApiKey>> = CacheScope::for_tenant(cache.clone(), &tenant)
    .stamped("api-keys", 500, Duration::from_secs(600));

// Runs `decrypt_key` only when there is no current value.
let key = keys.get_or_load("stripe", || decrypt_key(&pool, "stripe")).await?;

// The key changed: tell every pod, after the commit.
rustango::sql::atomic(&pool, move |_tx| Box::pin(async move {
    save_new_key(&tx_pool).await?;
    keys.invalidate(&tx_pool, "stripe").await?;
    Ok::<_, AppError>(())
})).await?;
```

- **`capacity`** (here 500) counts values per tenant. The one unused for longest
  goes first.
- **`max_age`** is required. If a pod dies between the commit and the new stamp,
  the old value lives for at most this long.
- **`invalidate`** inside an `atomic` block waits for the commit. After a rollback
  nothing changes. Call it in the same block as the write.
- **Inside an `atomic` block** `get_or_load` always loads and keeps nothing, so
  data that is not committed never stays in memory.
- **Shared cache down?** It loads every time and keeps nothing.

**When does it pay?** Each read asks the shared cache once. With `DatabaseCache`
that is one query, so use it only when building the value costs more than one
query. For one plain row, just read the row.

`StampedCache::new(cache, name, capacity, max_age)` is the same for the whole
platform, without a tenant. Calling it again with the same cache, name and type
gives the same values, so you can build the handle in each request.

"The same cache" means: for a `DatabaseCache`, the same pool and the same table,
even if you build a new `DatabaseCache` each time. For any other cache, such as
Redis, build it once and clone its `Arc`: a new one starts with no values.

---

## Caching whole pages

`CachePageLayer::new(cache)` (in `rustango::cache::page`) stores GET responses
in any `BoxedCache`; `.timeout(dur)` sets how long (default 60 s). It is safe
by default:

- A request with `Authorization`, `Cookie` or `X-Api-Key` is neither served
  from nor stored in the cache. Name more credential headers (a custom token
  header) with `.credential_headers(["x-my-token"])`.
  `.cache_authenticated(true)` turns this off, only for a route whose page is
  the same for every caller.
- A response with `Set-Cookie`, or `Cache-Control: private`, `no-cache` or
  `no-store`, is never cached.
- `.vary_on([...])` puts request headers in the key.
- The raw query string is in the key by default, so each distinct query stores
  its own entry and `?x=<random>` can fill the cache. `.query_keys(["page", "q"])`
  keys only on those params, sorted; `.ignore_query()` leaves the query out.
- `.key_prefix(..)` gives each layer its own keyspace (default
  `rustango.cache_page`). `.cache_query(true)` also caches `QUERY` requests,
  keyed on a digest of the body (up to 1 MiB). `.tenant_agnostic(true)` caches
  without a resolved tenant, only for a page that is the same for every tenant.

To drop a page after a write, call
`layer.invalidate(&[PageKey::new(path, host)]).await?` on a clone of the layer
(under tenancy add `.tenant(&slug)`, the request's `TenantSlug`, e.g. from
`RequestTenant::tenant()`). It purges every cached variant
of that path: any query string, any `vary_on` value, any language, GET and `QUERY` alike. It
works through a per-path generation counter, so each cached GET reads one more
small cache key.

`invalidate` also deletes the stored entry of the variant you name; the others go
when their TTL ends. With a `LocaleMiddleware` outside the layer, name the language
too: `PageKey::new(path, host).locale("fr")`.

Under tenancy, mount the layer inside the tenancy layer; see
[Middleware](middleware.md).

---

## Reference

**`Cache` trait:** `get` · `set(key, value, ttl)` · `set_forever` · `delete` ·
`exists` / `has_key` · `clear` · `delete_prefix` · `incr` / `decr` · `incr_within` · `add`
(set-if-absent) · `touch` (new TTL) · `delete_if` / `touch_if` (only if the value matches) · `get_bytes` / `set_bytes` ·
`get_many` / `set_many` / `delete_many` · `get_or(key, default)`.

**Free helpers:** `get_or_set(cache, key, factory, ttl)` ·
`get_json` / `set_json` · `from_settings(&CacheSettings)` ·
`from_settings_async(&CacheSettings)`.

**Housekeeping:** `DatabaseCache::purge_expired()` and
`FileCache::purge_expired()` delete expired entries; call them on a schedule.
`DatabaseCache` also deletes one batch of expired rows every 256 writes
(`.purge_every(n)`, `0` turns it off). `FileCache` keeps at most 100 000 entries
and 1 GiB (`.max_entries(n)`, `.max_bytes(n)`, or `file_cache_max_entries` /
`file_cache_max_bytes` in `[cache]`; `0` lifts a cap) and drops the oldest first.
`set_forever` entries are kept while they fit 16 MiB and 10 000 entries.

**What's built on the cache:** server-side [sessions](auth-sessions.md),
distributed [rate limiting](middleware.md) (`CacheRateLimitLayer`), idempotency
keys, and feature flags all take a `BoxedCache`, so one Redis instance backs
all of them.

---

## See also

- [Telemetry](telemetry.md#jobs-cache-files-mail-and-sign-ins): the time and the hits of each cache call in a trace. For a cache you build
  yourself: `cache::observed(cache)`.
- [Background jobs](jobs.md): the other half of keeping requests fast (defer
  work instead of caching its result).
- [Sessions](auth-sessions.md): a server-side store built on `Cache`.
- [Middleware](middleware.md): `CacheRateLimitLayer` shares a counter across
  replicas via the cache.
- [ORM cookbook](orm.md): invalidate cached reads from a `post_save` signal.
