//! Pluggable caching layer.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::cache::{Cache, InMemoryCache, get_json, set_json, get_or_set};
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! // Build a shared cache (put it in axum Extension or your own state)
//! let cache: Arc<dyn Cache> = Arc::new(InMemoryCache::new());
//!
//! // Raw string values
//! cache.set("greeting", "hello", Some(Duration::from_secs(60))).await?;
//! let val: Option<String> = cache.get("greeting").await?;
//!
//! // Typed JSON helpers
//! set_json(&*cache, "user:1", &my_struct, Some(Duration::from_secs(300))).await?;
//! let user: Option<MyStruct> = get_json(&*cache, "user:1").await?;
//!
//! // Fetch-or-compute pattern
//! let posts: Vec<Post> = get_or_set(
//!     &*cache,
//!     "posts:recent",
//!     || async { Post::objects().order_by("-created_at").fetch(&pool).await.unwrap() },
//!     Some(Duration::from_secs(60)),
//! ).await?;
//! ```
//!
//! ## Backends
//!
//! | Type | Feature | Description |
//! |------|---------|-------------|
//! | [`NullCache`] | `cache` | Does nothing; every read returns `None`. Good for tests. |
//! | [`InMemoryCache`] | `cache` | Per-process HashMap with TTL. No external deps. |
//! | [`FileCache`] | `cache` | On disk, one file per key. |
//! | [`DatabaseCache`] | `cache` + any DB feature | A DB table. Works on all three dialects. |
//! | [`RedisCache`](crate::cache::redis_backend::RedisCache) | `cache-redis` | Redis, via an async connection manager. |
//!
//! ## Sharing a cache
//!
//! Share one instance as `Arc<dyn Cache>`. [`BoxedCache`] is the alias
//! for that type.
//!
//! [`NullCache`]: crate::cache::NullCache
//! [`InMemoryCache`]: crate::cache::InMemoryCache
//! [`FileCache`]: crate::cache::FileCache
//! [`BoxedCache`]: crate::cache::BoxedCache

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub mod db_backend;
#[cfg(feature = "cache-redis")]
pub mod redis_backend;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub use db_backend::DatabaseCache;

pub(crate) mod keyspace;
mod observed;
#[cfg(feature = "tenancy")]
mod scope;
pub mod scoped;
pub mod semaphore;
mod shared;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
mod stamped;
pub use observed::observed;
#[allow(unused_imports)] // each is used under some feature set
pub(crate) use observed::unobserved;
#[cfg(feature = "tenancy")]
pub use scope::CacheScope;
pub use scoped::{ScopedCache, TENANT_PREFIX};
#[cfg(all(feature = "config", feature = "manage"))]
pub(crate) use shared::install_shared_from_settings;
pub use shared::{configure_shared, shared, warn_weak_stores, OnStoreError};
#[allow(unused_imports)] // each is used under some feature set
pub(crate) use shared::{
    note_cache, note_on_shared, note_weak_store, shared_or_local, shared_store, SecurityStore,
    WeakStoreProbe, Weakness,
};
#[cfg(test)]
pub(crate) use shared::{testing, with_test_shared};
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub use stamped::StampedCache;

// ------------------------------------------------------------------ CacheError

/// Errors returned by cache operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CacheError {
    #[error("cache connection error: {0}")]
    Connection(String),
    #[error("cache serialization error: {0}")]
    Serialization(String),
    /// The call would do more than its view allows, such as a global app
    /// view's `clear()` wiping every tenant.
    #[error("cache operation refused: {0}")]
    Refused(String),
}

/// The error every backend returns when `incr` would leave the i64 range.
pub(crate) fn incr_overflow() -> CacheError {
    CacheError::Connection("incr: integer out of range (i64 overflow)".to_owned())
}

/// `cur + by`, or `None` past `max`. Without a `max` an overflow is an error.
fn add_up_to(cur: i64, by: i64, max: Option<i64>) -> Result<Option<i64>, CacheError> {
    match (cur.checked_add(by), max) {
        (Some(new), Some(max)) => Ok((new <= max).then_some(new)),
        (Some(new), None) => Ok(Some(new)),
        (None, Some(_)) => Ok(None),
        (None, None) => Err(incr_overflow()),
    }
}

/// A stored counter: only the exact text `i64::to_string` writes. Redis
/// `INCRBY` reads the same set, so every backend agrees.
pub(crate) fn counter_value(stored: &str) -> Option<i64> {
    stored
        .parse::<i64>()
        .ok()
        .filter(|n| n.to_string() == stored)
}

/// Every backend refuses a NUL in a text value: Postgres `TEXT` cannot hold one.
pub(crate) fn check_text(value: &str) -> Result<(), CacheError> {
    if value.contains('\0') {
        return Err(CacheError::Serialization(
            "a cache value cannot contain a NUL character; use `set_bytes`".to_owned(),
        ));
    }
    Ok(())
}

// ------------------------------------------------------------------ Cache trait

/// Pluggable async cache.
///
/// The trait is object-safe, so you can store a backend as
/// `Arc<dyn Cache>` and pass it through axum state or `Extension`.
///
/// Keeps `#[async_trait]` because it is used as `dyn`: shared as [`BoxedCache`] (`Arc<dyn Cache>`).
#[async_trait]
pub trait Cache: Send + Sync + 'static {
    /// Retrieve the value for `key`, or `None` if absent or expired.
    async fn get(&self, key: &str) -> Result<Option<String>, CacheError>;

    /// Store `value` under `key` with an optional TTL.
    ///
    /// `ttl = None` means "no expiry" (store indefinitely). A value with
    /// a NUL character is a [`CacheError::Serialization`] on every backend.
    async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<(), CacheError>;

    /// Store `value` with no expiry, even on a backend built with a
    /// default TTL. A bounded backend must not evict it either. Wrapping
    /// caches must forward it.
    async fn set_forever(&self, key: &str, value: &str) -> Result<(), CacheError> {
        self.set(key, value, None).await
    }

    /// Retrieve a value written by [`Self::set_bytes`]. Pair the two:
    /// a backend may store bytes and text differently, so [`Self::get`]
    /// on a `set_bytes` value differs between backends.
    ///
    /// The default base64-decodes [`Self::get`], so a text-only backend
    /// keeps working; a value that is not base64 is an error. The
    /// built-in backends except `DatabaseCache` store raw bytes.
    async fn get_bytes(&self, key: &str) -> Result<Option<bytes::Bytes>, CacheError> {
        use base64::Engine as _;
        let Some(text) = self.get(key).await? else {
            return Ok(None);
        };
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map(|v| Some(v.into()))
            .map_err(|e| CacheError::Serialization(e.to_string()))
    }

    /// Store raw bytes under `key`; read them back with [`Self::get_bytes`].
    /// The default stores them base64-encoded through [`Self::set`].
    async fn set_bytes(
        &self,
        key: &str,
        value: &[u8],
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        use base64::Engine as _;
        let text = base64::engine::general_purpose::STANDARD.encode(value);
        self.set(key, &text, ttl).await
    }

    /// Remove `key` from the cache. No-op if absent.
    async fn delete(&self, key: &str) -> Result<(), CacheError>;

    /// Return `true` when `key` is present and not expired.
    async fn exists(&self, key: &str) -> Result<bool, CacheError>;

    /// Remove all entries from the cache.
    async fn clear(&self) -> Result<(), CacheError>;

    /// `true` when entries live in this process only, so other replicas
    /// never see them. `check --deploy` flags security state kept here.
    fn is_process_local(&self) -> bool {
        false
    }

    /// The [`DatabaseCache`] behind this cache, if any. A wrapper passes its
    /// inner one on, so this names the database, not the keys.
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    #[doc(hidden)]
    fn as_database(&self) -> Option<&DatabaseCache> {
        None
    }

    /// The cache inside [`observed()`], itself and no wrapper around it.
    #[doc(hidden)]
    fn as_observed(&self) -> Option<&BoxedCache> {
        None
    }

    /// This cache with no [`observed()`] in it; `None` when it has none.
    #[doc(hidden)]
    fn without_observer(&self) -> Option<BoxedCache> {
        None
    }

    /// `true` when writes are dropped, so nothing built on this cache
    /// (a lockout, a limiter) ever counts.
    fn stores_nothing(&self) -> bool {
        false
    }

    /// Add `by` to the integer counter at `key` and return the new
    /// value. A stored value counts as an integer only in the exact form
    /// `i64::to_string` writes (no `+`, leading zero, space or `-0`);
    /// anything else counts as 0. An i64 overflow is an error and leaves
    /// the counter as it was. Every built-in backend follows these rules.
    ///
    /// The default is a get-parse-set, which is not atomic. Backends
    /// with a native counter override it: `RedisCache` uses `INCRBY` and
    /// `DatabaseCache` one upsert, so counters stay correct across replicas.
    ///
    /// Treat `ttl` as a hint. The default applies it on every call;
    /// native counters usually set it only when the key is created.
    async fn incr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        let cur = self
            .get(key)
            .await?
            .and_then(|s| counter_value(&s))
            .unwrap_or(0);
        let new = cur.checked_add(by).ok_or_else(incr_overflow)?;
        self.set(key, &new.to_string(), ttl).await?;
        Ok(new)
    }

    /// [`Self::incr`], only when the result is at most `max`: the new value,
    /// or `None` with the counter left as it was. A limiter spends several
    /// units at once this way.
    ///
    /// The default checks first and takes back what a racing call pushed
    /// over `max`, so for a moment another caller can see the higher count.
    /// The built-in backends do it in one atomic step. Wrapping caches must
    /// forward it.
    async fn incr_within(
        &self,
        key: &str,
        by: u32,
        max: i64,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        let by = i64::from(by);
        let cur = self
            .get(key)
            .await?
            .and_then(|s| counter_value(&s))
            .unwrap_or(0);
        if add_up_to(cur, by, Some(max))?.is_none() {
            return Ok(None);
        }
        let new = self.incr(key, by, ttl).await?;
        if new > max {
            self.decr(key, by, ttl).await?;
            return Ok(None);
        }
        Ok(Some(new))
    }

    /// Store the value only if the key is absent or expired.
    /// Returns `true` when the write happened.
    ///
    /// The default is `exists` then `set`, which can race between
    /// processes. Backends with a native "set if absent" (Redis
    /// `SET NX`) should override it.
    ///
    /// Handy as a light cross-process lock:
    ///
    /// ```ignore
    /// if cache.add("import-running", "1", Some(Duration::from_secs(60))).await? {
    ///     // We won the race — run the import.
    /// }
    /// ```
    async fn add(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        if self.exists(key).await? {
            return Ok(false);
        }
        self.set(key, value, ttl).await?;
        Ok(true)
    }

    /// Replace the TTL on a key without
    /// changing its value. Returns `true` when the key was there,
    /// `false` when it was absent or expired.
    ///
    /// `ttl = None` makes the entry last forever, as `set` does. It must
    /// not bring back a key deleted concurrently, so no `get` then `set`.
    async fn touch(&self, key: &str, ttl: Option<Duration>) -> Result<bool, CacheError>;

    /// Store `value` only if `key` is live; `true` when it wrote. Unlike
    /// `set`, it never brings back a key deleted concurrently.
    ///
    /// The default is `exists` then `set`, which can race; the built-in
    /// backends do it in one atomic step. Wrapping caches must forward it.
    async fn replace(
        &self,
        key: &str,
        value: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        if !self.exists(key).await? {
            return Ok(false);
        }
        self.set(key, value, ttl).await?;
        Ok(true)
    }

    /// Delete `key` only while it is live and still holds `expected`;
    /// `true` when it deleted. A lock holder frees its own lock this way,
    /// never the next holder's.
    ///
    /// The default reads, then deletes, so it is **not atomic**: the value
    /// can change in between. The built-in backends do it in one atomic
    /// step. Wrapping caches must forward it.
    async fn delete_if(&self, key: &str, expected: &str) -> Result<bool, CacheError> {
        check_text(expected)?;
        if self.get(key).await?.as_deref() != Some(expected) {
            return Ok(false);
        }
        self.delete(key).await?;
        Ok(true)
    }

    /// [`Self::touch`], only while `key` still holds `expected`; `true` when
    /// the TTL changed. A lease holder renews its own lease this way.
    ///
    /// The default reads, then touches, so it is **not atomic**, as
    /// [`Self::delete_if`]. Wrapping caches must forward it.
    async fn touch_if(
        &self,
        key: &str,
        expected: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        check_text(expected)?;
        if self.get(key).await?.as_deref() != Some(expected) {
            return Ok(false);
        }
        self.touch(key, ttl).await
    }

    /// Fetch many keys at once. Missing and expired keys are left out
    /// of the map. The order is not defined.
    ///
    /// The default runs one `get` per key; Redis overrides it with one `MGET`.
    async fn get_many(&self, keys: &[&str]) -> Result<HashMap<String, String>, CacheError> {
        let mut out = HashMap::with_capacity(keys.len());
        for k in keys {
            if let Some(v) = self.get(k).await? {
                out.insert((*k).to_owned(), v);
            }
        }
        Ok(out)
    }

    /// Store many key/value pairs under one shared TTL. The default
    /// loops over `set`; no shipped backend overrides it yet.
    async fn set_many(
        &self,
        entries: &[(&str, &str)],
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        for (k, v) in entries {
            self.set(k, v, ttl).await?;
        }
        Ok(())
    }

    /// Delete every listed key. Missing keys are ignored. The default
    /// loops over `delete`; no shipped backend overrides it yet.
    async fn delete_many(&self, keys: &[&str]) -> Result<(), CacheError> {
        for k in keys {
            self.delete(k).await?;
        }
        Ok(())
    }

    /// Alias for [`Self::exists`]. Never needs an override.
    async fn has_key(&self, key: &str) -> Result<bool, CacheError> {
        self.exists(key).await
    }

    /// Subtract `by` from the counter at `key` and return the new
    /// value. Forwards to [`Self::incr`] with a negated `by`, so a
    /// backend that makes `incr` atomic gets an atomic `decr` too.
    /// `ttl` is a hint, as it is for `incr`.
    async fn decr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        self.incr(key, by.checked_neg().ok_or_else(incr_overflow)?, ttl)
            .await
    }

    /// Return the stored value, or `default` when the key is absent or
    /// expired.
    ///
    /// ```ignore
    /// let name = cache.get_or("username", "anonymous").await?;
    /// ```
    ///
    /// `default` is a `&str`, so a hit allocates nothing extra.
    async fn get_or(&self, key: &str, default: &str) -> Result<String, CacheError> {
        Ok(self.get(key).await?.unwrap_or_else(|| default.to_owned()))
    }

    /// Delete every key that starts with `prefix`. This is what
    /// [`ScopedCache::clear`] calls, so it must drop one namespace's
    /// entries and leave the rest alone.
    ///
    /// **The default returns an error.** Clearing the whole cache
    /// instead would let one tenant wipe every other tenant's entries,
    /// plus rate-limit counters and lock keys. An error gives the
    /// author of a new backend a loud failure rather than silent data
    /// loss in someone else's namespace.
    ///
    /// **Every backend in this crate overrides it, and yours must
    /// too**, unless it stores nothing. [`InMemoryCache`] filters its
    /// map, `DatabaseCache` runs an exact-case prefix
    /// `DELETE`, `RedisCache` runs `SCAN MATCH` then `DEL`, and
    /// [`FileCache`] scans its directory (the filename is a hash, so
    /// the key has to be read from inside each file).
    ///
    /// `DatabaseCache` matches a prefix over 190 bytes on its first 190
    /// bytes, so it may delete extra keys, never fewer.
    async fn delete_prefix(&self, prefix: &str) -> Result<(), CacheError> {
        Err(CacheError::Connection(format!(
            "this cache backend does not implement `delete_prefix`, so the prefix \
             `{prefix}` cannot be deleted without clearing unrelated namespaces. \
             Implement `delete_prefix` on the backend — clearing everything is not \
             a safe fallback for a scoped delete."
        )))
    }

    /// [`Self::delete_prefix`] for each of `prefixes`. `RedisCache` does it
    /// in one keyspace scan; the default deletes one prefix at a time.
    async fn delete_prefixes(&self, prefixes: &[&str]) -> Result<(), CacheError> {
        for p in prefixes {
            self.delete_prefix(p).await?;
        }
        Ok(())
    }
}

/// `Arc<dyn Cache>` alias — the standard way to share a cache instance.
pub type BoxedCache = Arc<dyn Cache>;

/// A `[cache].backend` value, parsed once so both resolvers agree.
#[cfg(feature = "config")]
enum SettingsBackend<'a> {
    Memory,
    Null,
    File(&'a Path),
    Redis,
    Db,
}

/// Parse `[cache]`. An unknown name or `file` without a directory is an
/// error: an in-memory stand-in drops what a shared cache guarantees.
#[cfg(feature = "config")]
fn settings_backend(s: &crate::config::CacheSettings) -> Result<SettingsBackend<'_>, CacheError> {
    Ok(match s.backend.as_deref() {
        Some("memory") | None => SettingsBackend::Memory,
        Some("null" | "none") => SettingsBackend::Null,
        Some("file") => SettingsBackend::File(s.file_cache_dir.as_deref().ok_or_else(|| {
            CacheError::Connection(
                "cache.backend = \"file\" but [cache].file_cache_dir is unset".into(),
            )
        })?),
        Some("redis") => SettingsBackend::Redis,
        Some("db" | "database") => SettingsBackend::Db,
        Some(other) => {
            return Err(CacheError::Connection(format!(
                "unknown cache.backend `{other}`; use memory, null, file, redis or db (lowercase)"
            )))
        }
    })
}

/// Build a [`BoxedCache`] from a loaded
/// [`crate::config::CacheSettings`] section.
///
/// Backend selection from `s.backend`:
/// - `"memory"` (default) / unset → [`InMemoryCache`]
/// - `"null"` / `"none"` → [`NullCache`]
/// - `"file"` → [`FileCache`]. Needs `file_cache_dir`.
/// - `"redis"`, `"db"` / `"database"` → **panics**, see below
/// - anything else, or `"file"` without `file_cache_dir` → **panics**
///
/// # Panics
/// On `backend = "redis"` or `"db"`. Both need to connect, which this
/// sync function cannot do, and quietly substituting another backend
/// would be worse: a per-process cache is not a weaker shared one.
/// Rate limits would then scale with the replica count, and
/// single-use token checks would stop failing closed. Use
/// [`from_settings_async`] for redis, and build the DB backend where
/// the `Pool` is.
///
/// Also on an unknown or mis-cased name, or `file` without
/// `file_cache_dir`.
///
/// ```ignore
/// let cfg = rustango::config::Settings::load_from_env()?;
/// let cache: rustango::cache::BoxedCache =
///     rustango::cache::from_settings(&cfg.cache);
/// ```
#[cfg(feature = "config")]
#[must_use]
pub fn from_settings(s: &crate::config::CacheSettings) -> BoxedCache {
    let cache: BoxedCache = match settings_backend(s) {
        // Like `redis` and `db` below: a per-process stand-in would void
        // every protection that needs a shared cache.
        Err(e) => panic!("{e}; fix [cache] or use `from_settings_async`, which returns it"),
        // `redis` and `db` need to connect, so this sync resolver
        // cannot build either. Panic rather than pretend: silently
        // handing back a per-process cache voids every protection that
        // works only because the cache is shared.
        Ok(SettingsBackend::Redis) => panic!(
            "cache.backend = \"redis\" cannot be built by `from_settings`, which is \
             sync — `RedisCache::new(url)` is async because it pings the server to \
             surface a bad URL at boot.\n\n\
             Use `from_settings_async(&settings.cache).await?`, or build it yourself:\n\
             \x20   let cache: BoxedCache = Arc::new(RedisCache::new(&url).await?);\n\n\
             This used to fall back to an in-memory cache, which silently voided \
             every protection that depends on the cache being shared across replicas."
        ),
        Ok(SettingsBackend::Null) => Arc::new(NullCache),
        Ok(SettingsBackend::File(dir)) => Arc::new(file_cache(s, dir)),
        // `DatabaseCache` needs a runtime `Pool` and an async
        // `ensure_table()`. Settings alone cannot describe it, so even
        // the async resolver cannot build this one.
        Ok(SettingsBackend::Db) => panic!(
            "cache.backend = \"db\" cannot be built from settings: `DatabaseCache` \
             needs a runtime `&Pool`, which `[cache]` does not carry, plus an async \
             `ensure_table()` call.\n\n\
             Build it where the pool exists:\n\
             \x20   let cache = DatabaseCache::new(pool.clone(), \"rustango_cache\");\n\
             \x20   cache.ensure_table().await?;\n\
             \x20   let boxed: BoxedCache = Arc::new(cache);\n\n\
             This used to fall back to an in-memory cache, which silently voided \
             every protection that depends on the cache being shared across replicas."
        ),
        Ok(SettingsBackend::Memory) => Arc::new(InMemoryCache::new()),
    };
    observed(cache)
}

/// A [`FileCache`] at `dir` with the `[cache]` caps.
#[cfg(feature = "config")]
fn file_cache(s: &crate::config::CacheSettings, dir: &Path) -> FileCache {
    let mut cache = FileCache::new(dir);
    if let Some(n) = s.file_cache_max_entries {
        cache = cache.max_entries(n);
    }
    if let Some(n) = s.file_cache_max_bytes {
        cache = cache.max_bytes(n);
    }
    cache
}

/// [`from_settings`], but it can also build backends that connect —
/// today that is only `redis`. Use this one wherever you can `.await`.
///
/// `db` still cannot come from settings and returns an error saying
/// so: `DatabaseCache` needs a runtime `&Pool`, which `[cache]` does
/// not carry.
///
/// ```no_run
/// # async fn f() -> Result<(), rustango::cache::CacheError> {
/// let cfg = rustango::config::Settings::load_from_env().unwrap();
/// let cache: rustango::cache::BoxedCache =
///     rustango::cache::from_settings_async(&cfg.cache).await?;
/// # Ok(()) }
/// ```
///
/// # Errors
/// Returns [`CacheError`] when the configured backend cannot be built:
/// an unreachable Redis, a missing `redis_url`, `db`, an unknown name, or
/// `file` without `file_cache_dir`.
#[cfg(feature = "config")]
pub async fn from_settings_async(
    s: &crate::config::CacheSettings,
) -> Result<BoxedCache, CacheError> {
    match settings_backend(s) {
        Ok(SettingsBackend::Redis) => {
            #[cfg(feature = "cache-redis")]
            {
                let url = s
                    .redis_url
                    .as_deref()
                    .filter(|u| !u.is_empty())
                    .ok_or_else(|| {
                        CacheError::Connection(
                            "cache.backend = \"redis\" but [cache].redis_url is unset".into(),
                        )
                    })?;
                let defaults = redis_backend::RedisTimeouts::default();
                let ms = |v: Option<u64>, d| v.map_or(d, Duration::from_millis);
                let timeouts = redis_backend::RedisTimeouts::new(
                    ms(s.redis_connect_timeout_ms, defaults.connect),
                    ms(s.redis_command_timeout_ms, defaults.response),
                );
                Ok(observed(Arc::new(
                    redis_backend::RedisCache::with_timeouts(url, None, timeouts).await?,
                )))
            }
            #[cfg(not(feature = "cache-redis"))]
            {
                Err(CacheError::Connection(
                    "cache.backend = \"redis\" but the `cache-redis` feature is not \
                     compiled in — enable it, or change the backend"
                        .into(),
                ))
            }
        }
        Ok(SettingsBackend::Db) => Err(CacheError::Connection(
            "cache.backend = \"db\" cannot be built from settings: `DatabaseCache` needs \
             a runtime `&Pool`. Build it where the pool exists and pass the Arc directly."
                .into(),
        )),
        Err(e) => Err(e),
        // Everything else builds synchronously.
        Ok(_) => Ok(from_settings(s)),
    }
}

// ------------------------------------------------------------------ Typed helpers

/// Retrieve a JSON-deserializable value from the cache.
///
/// Returns `None` when the key is absent or expired.
///
/// # Errors
/// [`CacheError::Connection`] on backend failures.
/// [`CacheError::Serialization`] when the stored value can't be decoded.
pub async fn get_json<T: serde::de::DeserializeOwned>(
    cache: &dyn Cache,
    key: &str,
) -> Result<Option<T>, CacheError> {
    let Some(s) = cache.get(key).await? else {
        return Ok(None);
    };
    serde_json::from_str(&s)
        .map(Some)
        .map_err(|e| CacheError::Serialization(e.to_string()))
}

/// Serialize `value` to JSON and store it under `key` with an optional TTL.
///
/// # Errors
/// [`CacheError::Serialization`] when `value` can't be encoded.
/// [`CacheError::Connection`] on backend failures.
pub async fn set_json<T: serde::Serialize>(
    cache: &dyn Cache,
    key: &str,
    value: &T,
    ttl: Option<Duration>,
) -> Result<(), CacheError> {
    let s = serde_json::to_string(value).map_err(|e| CacheError::Serialization(e.to_string()))?;
    cache.set(key, &s, ttl).await
}

/// Return the cached value for `key`, or compute it with `factory`, cache
/// it, and return it.
///
/// The factory is only called on a cache miss. The computed value is stored
/// with `ttl`. A stored value that is not JSON for `T`, such as one written
/// before `T` got a new field, counts as a miss and is overwritten.
///
/// # Errors
/// [`CacheError::Serialization`] when encoding fails.
/// [`CacheError::Connection`] on backend failures.
pub async fn get_or_set<T, F, Fut>(
    cache: &dyn Cache,
    key: &str,
    factory: F,
    ttl: Option<Duration>,
) -> Result<T, CacheError>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
    F: FnOnce() -> Fut + Send,
    Fut: std::future::Future<Output = T> + Send,
{
    match get_json::<T>(cache, key).await {
        Ok(Some(cached)) => return Ok(cached),
        Ok(None) | Err(CacheError::Serialization(_)) => {}
        Err(e) => return Err(e),
    }
    let value = factory().await;
    set_json(cache, key, &value, ttl).await?;
    Ok(value)
}

// ------------------------------------------------------------------ NullCache

/// A cache that stores nothing and returns `None` for every read.
/// Use it in tests, or to turn caching off without touching call
/// sites.
///
/// ```ignore
/// let cache: Arc<dyn Cache> = Arc::new(NullCache);
/// assert!(cache.get("any").await?.is_none());
/// ```
pub struct NullCache;

#[async_trait]
impl Cache for NullCache {
    fn stores_nothing(&self) -> bool {
        true
    }

    async fn get(&self, _key: &str) -> Result<Option<String>, CacheError> {
        Ok(None)
    }

    async fn set(&self, _key: &str, value: &str, _ttl: Option<Duration>) -> Result<(), CacheError> {
        check_text(value)
    }

    async fn delete(&self, _key: &str) -> Result<(), CacheError> {
        Ok(())
    }

    async fn exists(&self, _key: &str) -> Result<bool, CacheError> {
        Ok(false)
    }

    /// Nothing is stored, so no key is ever there to touch.
    async fn touch(&self, _key: &str, _ttl: Option<Duration>) -> Result<bool, CacheError> {
        Ok(false)
    }

    async fn clear(&self) -> Result<(), CacheError> {
        Ok(())
    }

    /// Nothing is stored, so there is nothing to delete. Must not fall
    /// through to the trait default, which errors.
    async fn delete_prefix(&self, _prefix: &str) -> Result<(), CacheError> {
        Ok(())
    }
}

// ------------------------------------------------------------------ InMemoryCache

struct CacheEntry {
    /// Raw bytes, so `get_bytes` is a refcount bump, not a copy.
    value: bytes::Bytes,
    expires_at: Option<Instant>,
    /// Access tick for approximate LRU, bumped on every read and
    /// write. Atomic so a read, which holds only the read lock, can
    /// still update it.
    last_used: AtomicU64,
    /// `key.len() + value.len()`: this entry's share of the byte budget.
    size: usize,
    /// Written by `set_forever` within the pinned budget: never evicted.
    pinned: bool,
}

impl CacheEntry {
    fn new(value: bytes::Bytes, expires_at: Option<Instant>, tick: u64, size: usize) -> Self {
        Self {
            value,
            expires_at,
            last_used: AtomicU64::new(tick),
            size,
            pinned: false,
        }
    }

    fn is_expired(&self) -> bool {
        self.expires_at.map_or(false, |t| Instant::now() > t)
    }
}

/// The map and the totals of its evictable entries, behind one lock so
/// they cannot drift apart. Change the map only through `put`/`take`/`retain`.
struct Store {
    map: HashMap<String, CacheEntry>,
    /// Bytes of the non-pinned entries.
    used_bytes: usize,
    /// Count of the non-pinned entries.
    evictable: usize,
    /// Bytes of the pinned entries.
    pinned_bytes: usize,
    /// Count of the pinned entries.
    pinned: usize,
}

impl Store {
    fn put(&mut self, key: String, entry: CacheEntry) {
        self.take(&key);
        if entry.pinned {
            self.pinned_bytes += entry.size;
            self.pinned += 1;
        } else {
            self.used_bytes += entry.size;
            self.evictable += 1;
        }
        self.map.insert(key, entry);
    }

    fn take(&mut self, key: &str) -> Option<CacheEntry> {
        let e = self.map.remove(key)?;
        if e.pinned {
            self.pinned_bytes = self.pinned_bytes.saturating_sub(e.size);
            self.pinned = self.pinned.saturating_sub(1);
        } else {
            self.used_bytes = self.used_bytes.saturating_sub(e.size);
            self.evictable = self.evictable.saturating_sub(1);
        }
        Some(e)
    }

    /// Whether `key` is live, and holds `expected` when one is given.
    fn holds(&self, key: &str, expected: Option<&[u8]>) -> bool {
        self.map
            .get(key)
            .is_some_and(|e| !e.is_expired() && expected.is_none_or(|v| e.value == v))
    }

    fn retain(&mut self, mut keep: impl FnMut(&str, &CacheEntry) -> bool) {
        let (mut bytes, mut count, mut pbytes, mut pcount) = (0usize, 0usize, 0usize, 0usize);
        self.map.retain(|k, e| {
            let kept = keep(k, e);
            if !kept && e.pinned {
                pbytes += e.size;
                pcount += 1;
            } else if !kept {
                bytes += e.size;
                count += 1;
            }
            kept
        });
        self.used_bytes = self.used_bytes.saturating_sub(bytes);
        self.evictable = self.evictable.saturating_sub(count);
        self.pinned_bytes = self.pinned_bytes.saturating_sub(pbytes);
        self.pinned = self.pinned.saturating_sub(pcount);
    }

    /// Whether `key` can be pinned with `size` bytes without passing either pinned cap.
    fn pinned_fits(&self, key: &str, size: usize, max_bytes: usize, max_entries: usize) -> bool {
        let (old_bytes, old_count) = match self.map.get(key) {
            Some(e) if e.pinned => (e.size, 1),
            _ => (0, 0),
        };
        (max_bytes == 0 || self.pinned_bytes - old_bytes + size <= max_bytes)
            && (max_entries == 0 || self.pinned - old_count < max_entries)
    }
}

/// Eviction stops at 90% of a budget, so the sets after it skip the scan.
fn low_water(limit: usize) -> usize {
    limit - limit / 10
}

/// Default byte budget for [`InMemoryCache::new`]: 256 MiB. Large
/// enough that ordinary page and fragment caching never evicts, small
/// enough that a flood of unique keys (say `?cb=<random>`) cannot run
/// the process out of memory. Change or disable it with
/// [`InMemoryCache::with_max_bytes`].
pub const DEFAULT_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Default entry-count cap for [`InMemoryCache::new`]. Bounds memory
/// and the eviction scan even when every entry is tiny. `0` turns it
/// off; see [`InMemoryCache::with_max_entries`].
pub const DEFAULT_MAX_ENTRIES: usize = 100_000;

/// Default byte cap for `set_forever` entries; past it they are stored as ordinary entries.
pub const DEFAULT_MAX_PINNED_BYTES: usize = 16 * 1024 * 1024;

/// Default entry cap for `set_forever` entries; see [`DEFAULT_MAX_PINNED_BYTES`].
pub const DEFAULT_MAX_PINNED_ENTRIES: usize = 10_000;

/// Per-process cache over a `tokio::sync::RwLock<HashMap>`. Thread
/// safe, async friendly, no external dependencies.
///
/// TTLs are checked on read; there is no background reaper.
///
/// Size is bounded by [`DEFAULT_MAX_BYTES`] and
/// [`DEFAULT_MAX_ENTRIES`], so a flood of unique keys cannot grow the
/// process without limit. Eviction drops expired entries first, then
/// the least recently used, until both are 10% under budget. Change the
/// budgets with [`InMemoryCache::with_max_bytes`] and
/// [`InMemoryCache::with_max_entries`]; `0` means unbounded.
/// Entries written with `set_forever` sit outside both budgets and are never evicted,
/// up to their own caps ([`InMemoryCache::with_max_pinned_bytes`] / `_entries`).
///
/// Build with [`InMemoryCache::with_default_ttl`] to give every
/// `set(_, _, None)` call a TTL.
pub struct InMemoryCache {
    inner: tokio::sync::RwLock<Store>,
    default_ttl: Option<Duration>,
    /// Byte budget; `0` means unbounded.
    max_bytes: usize,
    /// Entry-count budget; `0` means unbounded.
    max_entries: usize,
    /// Pinned byte cap; `0` means unbounded.
    max_pinned_bytes: usize,
    /// Pinned entry cap; `0` means unbounded.
    max_pinned_entries: usize,
    /// Set once the first `set_forever` overflowed the pinned caps.
    pinned_full_warned: AtomicBool,
    /// Counter feeding each entry's `last_used`.
    tick: AtomicU64,
}

impl InMemoryCache {
    /// Cache with no default TTL and the default size budgets.
    #[must_use]
    pub fn new() -> Self {
        Self::build(None, DEFAULT_MAX_BYTES, DEFAULT_MAX_ENTRIES)
    }

    /// Cache where `set(key, value, None)` uses `default_ttl` instead
    /// of never expiring. Keeps the default budgets.
    #[must_use]
    pub fn with_default_ttl(default_ttl: Duration) -> Self {
        Self::build(Some(default_ttl), DEFAULT_MAX_BYTES, DEFAULT_MAX_ENTRIES)
    }

    /// Set the byte budget; `0` disables it. Chainable:
    /// `InMemoryCache::new().with_max_bytes(64 << 20)`.
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Set the entry-count budget; `0` disables it. Chainable.
    #[must_use]
    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries;
        self
    }

    /// Set the byte cap for `set_forever` entries; `0` disables it. Chainable.
    #[must_use]
    pub fn with_max_pinned_bytes(mut self, max_bytes: usize) -> Self {
        self.max_pinned_bytes = max_bytes;
        self
    }

    /// Set the entry cap for `set_forever` entries; `0` disables it. Chainable.
    #[must_use]
    pub fn with_max_pinned_entries(mut self, max_entries: usize) -> Self {
        self.max_pinned_entries = max_entries;
        self
    }

    fn build(default_ttl: Option<Duration>, max_bytes: usize, max_entries: usize) -> Self {
        Self {
            inner: tokio::sync::RwLock::new(Store {
                map: HashMap::new(),
                used_bytes: 0,
                evictable: 0,
                pinned_bytes: 0,
                pinned: 0,
            }),
            default_ttl,
            max_bytes,
            max_entries,
            max_pinned_bytes: DEFAULT_MAX_PINNED_BYTES,
            max_pinned_entries: DEFAULT_MAX_PINNED_ENTRIES,
            pinned_full_warned: AtomicBool::new(false),
            tick: AtomicU64::new(0),
        }
    }

    fn resolve_ttl(&self, ttl: Option<Duration>) -> Option<Instant> {
        // Saturate at a century: `Instant + Duration` panics past the platform's range.
        const FAR_FUTURE: Duration = Duration::from_secs(100 * 365 * 24 * 3600);
        let effective = ttl.or(self.default_ttl)?;
        Instant::now().checked_add(effective.min(FAR_FUTURE))
    }

    /// Store `value` expiring at `expires_at` (`None` = never).
    async fn insert(&self, key: &str, value: &[u8], expires_at: Option<Instant>, pinned: bool) {
        let size = key.len() + value.len();
        let value = bytes::Bytes::copy_from_slice(value);
        let mut store = self.inner.write().await;
        // Ticked under the lock, so no read queued alongside outranks it.
        let mut entry = CacheEntry::new(value, expires_at, self.next_tick(), size);
        if pinned {
            entry.pinned =
                store.pinned_fits(key, size, self.max_pinned_bytes, self.max_pinned_entries);
            if !entry.pinned {
                self.warn_pinned_full();
            }
        }
        store.put(key.to_owned(), entry);
        self.evict_locked(&mut store, key);
    }

    /// `touch` (`value` None) or `replace`: rewrite a live entry under the
    /// write lock, so a racing `delete` is never undone. With `expected`,
    /// only an entry that still holds it.
    async fn rewrite_live(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        value: Option<&[u8]>,
        ttl: Option<Duration>,
    ) -> bool {
        let expires_at = self.resolve_ttl(ttl);
        let mut store = self.inner.write().await;
        if !store.holds(key, expected) {
            return false;
        }
        let Some(mut e) = store.take(key) else {
            return false;
        };
        e.expires_at = expires_at;
        e.last_used.store(self.next_tick(), Ordering::Relaxed);
        match value {
            Some(v) => {
                e.value = bytes::Bytes::copy_from_slice(v);
                e.size = key.len() + v.len();
                // A `set`-like write is never pinned.
                e.pinned = false;
            }
            // An expiring entry is no longer `set_forever`: move it to the evictable budget.
            None => e.pinned &= expires_at.is_none(),
        }
        store.put(key.to_owned(), e);
        self.evict_locked(&mut store, key);
        true
    }

    /// Warn once that `set_forever` is past the pinned caps; the entry is stored evictable.
    fn warn_pinned_full(&self) {
        if !self.pinned_full_warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                target: "rustango::cache",
                max_bytes = self.max_pinned_bytes,
                max_entries = self.max_pinned_entries,
                "InMemoryCache: set_forever is past the pinned caps; new entries can be evicted"
            );
        }
    }

    fn next_tick(&self) -> u64 {
        self.tick.fetch_add(1, Ordering::Relaxed)
    }

    fn over(s: &Store, max_bytes: usize, max_entries: usize) -> bool {
        (max_bytes > 0 && s.used_bytes > max_bytes)
            || (max_entries > 0 && s.evictable > max_entries)
    }

    /// Once over budget, evict to the low-water mark: expired entries
    /// first, then the least recently used. The caller holds the write
    /// lock. `newest`, the key just written, always survives, so a value
    /// bigger than the whole budget still caches.
    fn evict_locked(&self, store: &mut Store, newest: &str) {
        if !Self::over(store, self.max_bytes, self.max_entries) {
            return;
        }
        let (bytes, entries) = (low_water(self.max_bytes), low_water(self.max_entries));
        store.retain(|_, e| !e.is_expired());
        if !Self::over(store, bytes, entries) {
            return;
        }
        let mut lru: Vec<(u64, String)> = store
            .map
            .iter()
            .filter(|(k, e)| !e.pinned && k.as_str() != newest)
            .map(|(k, e)| (e.last_used.load(Ordering::Relaxed), k.clone()))
            .collect();
        lru.sort_unstable_by_key(|(tick, _)| *tick);
        for (_, k) in lru {
            if !Self::over(store, bytes, entries) {
                break;
            }
            store.take(&k);
        }
    }
}

impl Default for InMemoryCache {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryCache {
    /// Add `by` under the write lock; `None` when that passes `max`.
    async fn add_within(
        &self,
        key: &str,
        by: i64,
        max: Option<i64>,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        let mut store = self.inner.write().await;
        let tick = self.next_tick();
        let current = store
            .map
            .get(key)
            .filter(|e| !e.is_expired())
            .and_then(|e| counter_value(std::str::from_utf8(&e.value).ok()?))
            .unwrap_or(0);
        let Some(new) = add_up_to(current, by, max)? else {
            return Ok(None);
        };
        let value = bytes::Bytes::from(new.to_string());
        let size = key.len() + value.len();
        // Keep the existing expiry when the key is live and no TTL is
        // passed. That is the fixed-window behaviour counters need. A
        // supplied TTL, or a new or expired key, resets it.
        let (expires_at, pinned) = match store.map.get(key) {
            Some(e) if !e.is_expired() && ttl.is_none() => (e.expires_at, e.pinned),
            _ => (self.resolve_ttl(ttl), false),
        };
        let mut entry = CacheEntry::new(value, expires_at, tick, size);
        // A `set_forever` counter stays out of eviction's reach.
        entry.pinned =
            pinned && store.pinned_fits(key, size, self.max_pinned_bytes, self.max_pinned_entries);
        store.put(key.to_owned(), entry);
        self.evict_locked(&mut store, key);
        Ok(Some(new))
    }
}

#[async_trait]
impl Cache for InMemoryCache {
    fn is_process_local(&self) -> bool {
        true
    }

    /// A value stored as bytes that is not UTF-8 is an error, as on Redis.
    async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
        self.get_bytes(key)
            .await?
            .map(|b| {
                String::from_utf8(b.into()).map_err(|e| CacheError::Serialization(e.to_string()))
            })
            .transpose()
    }

    async fn get_bytes(&self, key: &str) -> Result<Option<bytes::Bytes>, CacheError> {
        let store = self.inner.read().await;
        Ok(store.map.get(key).and_then(|e| {
            if e.is_expired() {
                None
            } else {
                // LRU bump; the field is atomic, so a read lock is enough.
                e.last_used.store(self.next_tick(), Ordering::Relaxed);
                Some(e.value.clone())
            }
        }))
    }

    async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<(), CacheError> {
        check_text(value)?;
        self.insert(key, value.as_bytes(), self.resolve_ttl(ttl), false)
            .await;
        Ok(())
    }

    async fn set_bytes(
        &self,
        key: &str,
        value: &[u8],
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        self.insert(key, value, self.resolve_ttl(ttl), false).await;
        Ok(())
    }

    /// Pinned: no TTL, outside both budgets, never evicted while within the pinned caps.
    async fn set_forever(&self, key: &str, value: &str) -> Result<(), CacheError> {
        check_text(value)?;
        self.insert(key, value.as_bytes(), None, true).await;
        Ok(())
    }

    /// Atomic increment. Holds the write lock across the whole
    /// read-modify-write, so two callers cannot lose an update. The
    /// counters built on this — account lockout, distributed lock,
    /// rate limiting — need that. Across replicas you still need
    /// `RedisCache`; a per-process cache cannot help there.
    async fn incr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        self.add_within(key, by, None, ttl)
            .await?
            .ok_or_else(incr_overflow)
    }

    async fn incr_within(
        &self,
        key: &str,
        by: u32,
        max: i64,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        self.add_within(key, i64::from(by), Some(max), ttl).await
    }

    /// Atomic set-if-absent. Holds the write lock across the check and
    /// the insert, so it is a real test-and-set. `DistributedLock`
    /// builds its acquire on this.
    async fn add(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        check_text(value)?;
        let mut store = self.inner.write().await;
        if store.map.get(key).is_some_and(|e| !e.is_expired()) {
            return Ok(false);
        }
        let size = key.len() + value.len();
        let value = bytes::Bytes::copy_from_slice(value.as_bytes());
        let entry = CacheEntry::new(value, self.resolve_ttl(ttl), self.next_tick(), size);
        store.put(key.to_owned(), entry);
        self.evict_locked(&mut store, key);
        Ok(true)
    }

    /// Under the write lock, so a racing `delete` is never undone.
    async fn touch(&self, key: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        Ok(self.rewrite_live(key, None, None, ttl).await)
    }

    async fn replace(
        &self,
        key: &str,
        value: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        check_text(value)?;
        Ok(self
            .rewrite_live(key, None, Some(value.as_bytes()), ttl)
            .await)
    }

    async fn delete_if(&self, key: &str, expected: &str) -> Result<bool, CacheError> {
        check_text(expected)?;
        let mut store = self.inner.write().await;
        Ok(store.holds(key, Some(expected.as_bytes())) && store.take(key).is_some())
    }

    async fn touch_if(
        &self,
        key: &str,
        expected: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        check_text(expected)?;
        Ok(self
            .rewrite_live(key, Some(expected.as_bytes()), None, ttl)
            .await)
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        self.inner.write().await.take(key);
        Ok(())
    }

    async fn exists(&self, key: &str) -> Result<bool, CacheError> {
        let store = self.inner.read().await;
        Ok(store.map.get(key).map_or(false, |e| !e.is_expired()))
    }

    async fn clear(&self) -> Result<(), CacheError> {
        let mut store = self.inner.write().await;
        store.map.clear();
        store.used_bytes = 0;
        store.evictable = 0;
        store.pinned_bytes = 0;
        store.pinned = 0;
        Ok(())
    }

    /// Exact prefix delete: the map is right here, so it can be
    /// filtered. `Store::retain` keeps the budget totals honest.
    async fn delete_prefix(&self, prefix: &str) -> Result<(), CacheError> {
        self.inner
            .write()
            .await
            .retain(|k, _| !k.starts_with(prefix));
        Ok(())
    }
}

// ------------------------------------------------------------------ FileCache

/// Cache on disk, one file per key.
///
/// Use it when you want a cache that survives a restart without
/// running Redis, and the working set fits on local disk. Keys are
/// SHA-256 hashed into filenames, so no key can produce a path
/// separator, an over-long name, or a case clash on macOS. The
/// directory is created on the first `set`.
///
/// ## File format
///
/// `[magic "RCF1"][expires_at: i64 BE epoch-millis][key_len: u32 BE]
/// [key bytes][value bytes]`. `expires_at = 0` means no TTL, the largest
/// value one written by `set_forever`. Expired
/// entries are removed on the next `get` or `exists`, by
/// [`FileCache::purge_expired`], and by a sweep of one sixteenth of the
/// directory every 16 writes. The directory is created 0700 and entries
/// 0600 on Unix.
///
/// ## Limits
///
/// `set` writes a temp file and renames it into place, so readers see
/// the old or the new entry, never a partial one. `set`, `add`, `incr`,
/// `touch`, `delete`, `delete_if` and removing an expired entry hold an advisory lock (one of
/// 256 `.lock-XX` files), so `add` has one winner and `incr` loses no
/// count across processes on the host. `clear` doesn't lock.
/// Where the filesystem has no locks, they run unlocked after one warning.
/// Keep the directory private (0700): anyone who can open a lock file
/// can stall writers for up to 5 seconds per call.
/// Past [`FileCache::max_entries`] or [`FileCache::max_bytes`] the sweep
/// removes the oldest-written entries; each write sweep checks one stripe
/// against its sixteenth of the cap. `set_forever` entries have caps of their
/// own, [`DEFAULT_MAX_PINNED_ENTRIES`] and [`DEFAULT_MAX_PINNED_BYTES`]; past
/// those the newest count as ordinary ones. The directory is per host.
/// File I/O runs on tokio's blocking pool, or inline outside a tokio runtime.
pub struct FileCache {
    dir: PathBuf,
    sweep: Arc<Sweep>,
    limits: FileLimits,
}

/// Default [`FileCache::max_entries`].
pub const FILE_CACHE_MAX_ENTRIES: usize = 100_000;
/// Default [`FileCache::max_bytes`]: 1 GiB.
pub const FILE_CACHE_MAX_BYTES: u64 = 1 << 30;

/// The size caps of a [`FileCache`] directory.
#[derive(Clone, Copy)]
struct FileLimits {
    entries: usize,
    bytes: u64,
}

/// Write count and next stripe for the bounded expiry sweep.
#[derive(Default)]
struct Sweep {
    writes: std::sync::atomic::AtomicU32,
    busy: AtomicBool,
}

impl Sweep {
    /// Claim the sweep; `None` when one is already running.
    fn try_begin(&self) -> Option<SweepTurn<'_>> {
        (!self.busy.swap(true, Ordering::Acquire)).then_some(SweepTurn(self))
    }
}

/// Clears `busy` on drop, so a panicking sweep cannot stop sweeping for good.
struct SweepTurn<'a>(&'a Sweep);

impl Drop for SweepTurn<'_> {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

/// One sweep every this many writes; each covers one of 16 hex stripes.
const SWEEP_EVERY: u32 = 16;

impl FileCache {
    /// File-format marker. Bump the digit when the layout changes.
    /// An unknown magic makes the entry undecodable, and an
    /// undecodable entry is dropped on next access, so a bump migrates
    /// a cache directory on its own.
    const MAGIC: &'static [u8] = b"RCF1";

    /// The expiry of a `set_forever` entry: never, and not for eviction.
    const PINNED: i64 = i64::MAX;

    /// Store entries under `dir`, which is created on the first `set`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            sweep: Arc::default(),
            limits: FileLimits {
                entries: FILE_CACHE_MAX_ENTRIES,
                bytes: FILE_CACHE_MAX_BYTES,
            },
        }
    }

    /// Most entries kept (default [`FILE_CACHE_MAX_ENTRIES`]); past it the
    /// oldest-written go first. `0` lifts the cap.
    #[must_use]
    pub fn max_entries(mut self, n: usize) -> Self {
        self.limits.entries = n;
        self
    }

    /// Most bytes of entry files kept (default [`FILE_CACHE_MAX_BYTES`]);
    /// past it the oldest-written go first. `0` lifts the cap.
    #[must_use]
    pub fn max_bytes(mut self, n: u64) -> Self {
        self.limits.bytes = n;
        self
    }

    /// Create the cache dir, owner-only on Unix: entries hold keys in clear.
    fn make_dir(&self) -> Result<(), CacheError> {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&self.dir)
            .map_err(|e| CacheError::Connection(format!("create_dir_all: {e}")))
    }

    /// The directory entries are stored under.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Delete every expired or unreadable entry now, then the oldest past
    /// the caps, and return how many went. Writes already sweep a sixteenth
    /// of the directory every 16 calls; run this on a schedule to reclaim space sooner.
    ///
    /// # Errors
    /// [`CacheError::Connection`] when the directory cannot be read.
    pub async fn purge_expired(&self) -> Result<u64, CacheError> {
        self.blocking(|c| c.sweep_dir(None)).await
    }

    /// Hash the key into a stable, filesystem-safe filename: SHA-256
    /// in hex, so no separators and no length surprises.
    fn key_path(&self, key: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(key.as_bytes());
        let mut name = String::with_capacity(64 + 6);
        for b in hash {
            use std::fmt::Write as _;
            let _ = write!(&mut name, "{b:02x}");
        }
        name.push_str(".cache");
        self.dir.join(name)
    }

    /// Epoch milliseconds. Seconds are too coarse: an entry stamped at
    /// second granularity can be born already expired.
    fn now_unix_millis() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0)
    }

    /// Write one entry in the format described on [`FileCache`].
    ///
    /// The key itself is stored because the filename is only its
    /// SHA-256, so nothing about the key can be read back from disk.
    /// Without the key, `delete_prefix` would be impossible.
    ///
    /// Timestamps are in milliseconds. At second granularity a `set`
    /// at `T.999` stamps `T + 1` and expires a millisecond later, and
    /// any sub-second TTL rounds to zero and is born expired.
    fn encode(key: &str, value: &[u8], ttl: Option<Duration>) -> Vec<u8> {
        let expires_at = ttl
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .map(|ms| Self::now_unix_millis().saturating_add(ms))
            .unwrap_or(0);
        Self::encode_at(key, value, expires_at)
    }

    /// [`Self::encode`] with an absolute expiry (`0` = none).
    fn encode_at(key: &str, value: &[u8], expires_at: i64) -> Vec<u8> {
        let key_len = u32::try_from(key.len()).unwrap_or(u32::MAX);
        let mut out = Vec::with_capacity(Self::MAGIC.len() + 12 + key.len() + value.len());
        out.extend_from_slice(Self::MAGIC);
        out.extend_from_slice(&expires_at.to_be_bytes());
        out.extend_from_slice(&key_len.to_be_bytes());
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(value);
        out
    }

    /// Decode a file body into `(key, value, expired, expires_at)`.
    ///
    /// Returns `None` for anything unreadable: a truncated write, an
    /// older format, a bad length. The caller then removes the file,
    /// which is how a format change migrates itself.
    ///
    /// Expiry uses `>`, not `>=`, so an entry stays live for the whole
    /// duration it was given.
    fn decode(buf: &[u8]) -> Option<(String, Vec<u8>, bool /* expired */, i64)> {
        let rest = buf.strip_prefix(Self::MAGIC)?;
        if rest.len() < 12 {
            return None;
        }
        let mut ts = [0u8; 8];
        ts.copy_from_slice(&rest[..8]);
        let expires_at = i64::from_be_bytes(ts);

        let mut kl = [0u8; 4];
        kl.copy_from_slice(&rest[8..12]);
        let key_len = usize::try_from(u32::from_be_bytes(kl)).ok()?;

        let body = rest.get(12..)?;
        let key = std::str::from_utf8(body.get(..key_len)?).ok()?.to_owned();
        let value = body.get(key_len..)?.to_vec();

        let expired = expires_at != 0 && Self::now_unix_millis() > expires_at;
        Some((key, value, expired, expires_at))
    }

    /// Write an entry to a fresh temp file in the cache dir, ready to be
    /// renamed into place. The name has no `.cache` extension.
    fn write_tmp(&self, bytes: &[u8]) -> Result<PathBuf, CacheError> {
        use std::io::Write as _;
        self.make_dir()?;
        let tmp = self
            .dir
            .join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
        crate::private_file::create(&tmp)
            .and_then(|mut f| f.write_all(bytes))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                CacheError::Connection(format!("write: {e}"))
            })?;
        Ok(tmp)
    }

    /// The state of the entry file at `path`, from its header alone. One that
    /// cannot be opened is live. Non-regular files are skipped by the callers.
    fn header_state(path: &Path) -> Header {
        use std::io::Read as _;
        let mut head = [0u8; 12];
        let Ok(mut f) = std::fs::File::open(path) else {
            return Header::Live;
        };
        if f.read_exact(&mut head).is_err() || &head[..4] != Self::MAGIC {
            return Header::Dead;
        }
        let mut ts = [0u8; 8];
        ts.copy_from_slice(&head[4..]);
        match i64::from_be_bytes(ts) {
            Self::PINNED => Header::Pinned,
            at if at != 0 && Self::now_unix_millis() > at => Header::Dead,
            _ => Header::Live,
        }
    }

    /// Remove dead entries whose name starts with `stripe` (all when `None`),
    /// then the oldest live ones past that part's share of the caps.
    fn sweep_dir(&self, stripe: Option<char>) -> Result<u64, CacheError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(CacheError::Connection(format!("read_dir: {e}"))),
        };
        let mut removed = 0;
        let (mut live, mut pinned) = (Vec::new(), Vec::new());
        for entry in entries.flatten() {
            // Name first: entries outside the stripe cost no stat or path.
            let name = entry.file_name();
            let name = name.to_str().unwrap_or("");
            if !stripe.is_none_or(|c| name.starts_with(c))
                || Path::new(name).extension().and_then(|s| s.to_str()) != Some("cache")
            {
                continue;
            }
            let path = entry.path();
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let state = Self::header_state(&path);
            if state != Header::Dead {
                if let Ok(meta) = entry.metadata() {
                    let at = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    let kept = if state == Header::Pinned {
                        &mut pinned
                    } else {
                        &mut live
                    };
                    kept.push((at, meta.len(), path));
                }
                continue;
            }
            // Re-checked under the stripe lock, so a racing `set` survives.
            if self.clear_dead(&path).is_ok() && !path.exists() {
                removed += 1;
            }
        }
        let parts = if stripe.is_some() { 16 } else { 1 };
        live.extend(Self::past_pinned_caps(pinned, parts));
        Ok(removed + self.evict_oldest(live, parts))
    }

    /// The `set_forever` files past `1 / parts` of the pinned caps, newest
    /// first: as in `InMemoryCache`, those count as ordinary entries.
    fn past_pinned_caps(mut pinned: Vec<LiveFile>, parts: usize) -> Vec<LiveFile> {
        let max_bytes = (DEFAULT_MAX_PINNED_BYTES / parts) as u64;
        pinned.sort_unstable_by_key(|(at, _, _)| *at);
        let mut bytes = 0;
        let fits = pinned
            .iter()
            .take(DEFAULT_MAX_PINNED_ENTRIES.div_ceil(parts))
            .take_while(|(_, len, _)| {
                bytes += len;
                bytes <= max_bytes
            })
            .count();
        pinned.split_off(fits)
    }

    /// Remove the oldest of `live` until it fits `1 / parts` of the caps.
    fn evict_oldest(&self, mut live: Vec<LiveFile>, parts: usize) -> u64 {
        let max_entries = match self.limits.entries {
            0 => usize::MAX,
            n => n.div_ceil(parts),
        };
        let max_bytes = match self.limits.bytes {
            0 => u64::MAX,
            n => n / parts as u64,
        };
        let mut bytes: u64 = live.iter().map(|(_, len, _)| len).sum();
        if live.len() <= max_entries && bytes <= max_bytes {
            return 0;
        }
        live.sort_unstable_by_key(|(at, _, _)| *at);
        let (mut count, mut removed) = (live.len(), 0);
        for (at, len, path) in live {
            if count <= max_entries && bytes <= max_bytes {
                break;
            }
            // A racing write since the scan made it new: keep it.
            let Ok(_lock) = self.lock_entry(&path) else {
                continue;
            };
            let same = std::fs::metadata(&path).and_then(|m| m.modified()).ok() == Some(at);
            if same && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
            count -= 1;
            bytes = bytes.saturating_sub(len);
        }
        removed
    }

    /// Every `SWEEP_EVERY` writes, sweep the next stripe. Best effort.
    fn after_write(&self) {
        use std::sync::atomic::Ordering;
        let n = self.sweep.writes.fetch_add(1, Ordering::Relaxed);
        if n % SWEEP_EVERY != SWEEP_EVERY - 1 {
            return;
        }
        let Some(_turn) = self.sweep.try_begin() else {
            return;
        };
        let stripe = char::from_digit((n / SWEEP_EVERY) % 16, 16).unwrap_or('0');
        let _ = self.sweep_dir(Some(stripe));
    }

    /// Longest wait for a stripe lock before the call fails.
    const LOCK_WAIT: Duration = Duration::from_secs(5);

    /// Run `op` on tokio's blocking pool. Every method's file I/O goes
    /// through here, so none of it parks an async worker.
    /// Outside a tokio runtime it runs inline, as before.
    async fn blocking<T, F>(&self, op: F) -> Result<T, CacheError>
    where
        T: Send + 'static,
        F: FnOnce(&Self) -> Result<T, CacheError> + Send + 'static,
    {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return op(self);
        };
        let me = Self {
            dir: self.dir.clone(),
            sweep: self.sweep.clone(),
            limits: self.limits,
        };
        rt.spawn_blocking(move || op(&me))
            .await
            .map_err(|e| CacheError::Connection(format!("blocking task: {e}")))?
    }

    /// Lock the stripe that owns `path`. POSIX has no conditional
    /// unlink, so every replace or removal of an existing entry happens
    /// under this lock. Called only inside [`Self::blocking`].
    fn lock_entry(&self, path: &Path) -> Result<EntryLock, CacheError> {
        use fs4::TryLockError;
        let file = self.open_lock(path)?;
        let deadline = Instant::now() + Self::LOCK_WAIT;
        let mut pause = Duration::from_millis(1);
        loop {
            match fs4::FileExt::try_lock(&file) {
                Ok(()) => return Ok(EntryLock(Some(file))),
                Err(TryLockError::Error(e)) => return Self::lock_failed(&e),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err(CacheError::Connection("lock: timed out".into()));
                }
                Err(TryLockError::WouldBlock) => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(5));
                }
            }
        }
    }

    /// Open the stripe's lock file: owner-only, never through a symlink.
    fn open_lock(&self, path: &Path) -> Result<std::fs::File, CacheError> {
        let stripe = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.get(..2))
            .unwrap_or("00");
        self.make_dir()?;
        crate::private_file::open_or_create(&self.dir.join(format!(".lock-{stripe}")))
            .map_err(|e| CacheError::Connection(format!("open lock: {e}")))
    }

    /// A lock error: go on unlocked where the filesystem has no locks,
    /// else fail the call.
    fn lock_failed(e: &std::io::Error) -> Result<EntryLock, CacheError> {
        if Self::no_lock_support(e) {
            Ok(Self::unlocked(e))
        } else {
            Err(CacheError::Connection(format!("lock: {e}")))
        }
    }

    /// `true` when the error means "this filesystem can't lock", not a fault.
    fn no_lock_support(e: &std::io::Error) -> bool {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ENOLCK) {
            return true;
        }
        e.kind() == std::io::ErrorKind::Unsupported
    }

    /// No locks on this filesystem: go on unlocked, and say so once.
    fn unlocked(e: &std::io::Error) -> EntryLock {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                target: "rustango::cache",
                error = %e,
                "FileCache: the filesystem refused a file lock, so racing `add`/`incr` \
                 calls are not serialized; use a local disk or Redis"
            );
        });
        EntryLock(None)
    }

    fn read_entry(path: &Path) -> Result<Entry, CacheError> {
        let mut retries = 0;
        loop {
            match std::fs::read(path) {
                Ok(b) => {
                    return Ok(match Self::decode(&b) {
                        Some((_, v, false, at)) => Entry::Live(v, at),
                        _ => Entry::Dead,
                    })
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Entry::Missing),
                // Runs on the blocking pool, so a short sleep parks no async worker.
                Err(e) if retries < 4 && is_replace_race(&e) => {
                    retries += 1;
                    std::thread::sleep(Duration::from_millis(1 << retries));
                }
                Err(e) => return Err(CacheError::Connection(format!("read: {e}"))),
            }
        }
    }

    /// Remove `path` if it is still expired or undecodable once locked,
    /// and return its value if a racer replaced it with a live one.
    fn clear_dead(&self, path: &Path) -> Result<Option<Vec<u8>>, CacheError> {
        let _lock = self.lock_entry(path)?;
        match Self::read_entry(path)? {
            Entry::Live(v, _) => Ok(Some(v)),
            Entry::Dead => {
                let _ = std::fs::remove_file(path);
                Ok(None)
            }
            Entry::Missing => Ok(None),
        }
    }

    /// Lock `path`'s stripe for a write already staged in `tmp`,
    /// removing `tmp` if the lock can't be had.
    fn lock_for(&self, tmp: &Path, path: &Path) -> Result<EntryLock, CacheError> {
        self.lock_entry(path).inspect_err(|_| {
            let _ = std::fs::remove_file(tmp);
        })
    }

    /// Rename `tmp` onto `path`, removing `tmp` if that fails.
    fn put(tmp: &Path, path: &Path) -> Result<(), CacheError> {
        std::fs::rename(tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(tmp);
            CacheError::Connection(format!("rename: {e}"))
        })
    }

    fn get_entry(&self, key: &str) -> Result<Option<Vec<u8>>, CacheError> {
        let path = self.key_path(key);
        match Self::read_entry(&path)? {
            Entry::Missing => Ok(None),
            Entry::Live(v, _) => Ok(Some(v)),
            Entry::Dead => self.clear_dead(&path),
        }
    }

    fn set_entry(&self, key: &str, entry: &[u8]) -> Result<(), CacheError> {
        let path = self.key_path(key);
        let tmp = self.write_tmp(entry)?;
        let lock = self.lock_for(&tmp, &path)?;
        Self::put(&tmp, &path)?;
        drop(lock);
        self.after_write();
        Ok(())
    }

    /// Add `by` under the stripe lock; `None` when that passes `max`.
    fn incr_entry(
        &self,
        key: &str,
        by: i64,
        max: Option<i64>,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        let path = self.key_path(key);
        let lock = self.lock_entry(&path)?;
        let (cur, kept) = match Self::read_entry(&path)? {
            Entry::Live(v, at) => (
                std::str::from_utf8(&v)
                    .ok()
                    .and_then(counter_value)
                    .unwrap_or(0),
                Some(at),
            ),
            Entry::Dead | Entry::Missing => (0, None),
        };
        let Some(new) = add_up_to(cur, by, max)? else {
            return Ok(None);
        };
        let bytes = match (ttl, kept) {
            (None, Some(at)) => Self::encode_at(key, new.to_string().as_bytes(), at),
            _ => Self::encode(key, new.to_string().as_bytes(), ttl),
        };
        let tmp = self.write_tmp(&bytes)?;
        Self::put(&tmp, &path)?;
        // Dropped first: the sweep takes stripe locks.
        drop(lock);
        self.after_write();
        Ok(Some(new))
    }

    /// `touch` (`value` None) or `replace`: rewrite a live entry under the stripe
    /// lock. With `expected`, only an entry that still holds it.
    fn rewrite_entry(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        value: Option<&[u8]>,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        let path = self.key_path(key);
        let _lock = self.lock_entry(&path)?;
        let Entry::Live(old, at) = Self::read_entry(&path)? else {
            return Ok(false);
        };
        if expected.is_some_and(|v| v != old) {
            return Ok(false);
        }
        let entry = match (value, ttl) {
            // A `touch` with no TTL leaves a `set_forever` entry pinned.
            (None, None) if at == Self::PINNED => Self::encode_at(key, &old, at),
            _ => Self::encode(key, value.unwrap_or(&old), ttl),
        };
        let tmp = self.write_tmp(&entry)?;
        Self::put(&tmp, &path).map(|()| true)
    }

    /// Delete a live entry that still holds `expected`, under the stripe lock.
    fn delete_entry_if(&self, key: &str, expected: &[u8]) -> Result<bool, CacheError> {
        let path = self.key_path(key);
        if !path.exists() {
            return Ok(false);
        }
        let _lock = self.lock_entry(&path)?;
        match Self::read_entry(&path)? {
            Entry::Live(v, _) if v == expected => std::fs::remove_file(&path)
                .map(|()| true)
                .map_err(|e| CacheError::Connection(format!("remove_file: {e}"))),
            _ => Ok(false),
        }
    }

    fn delete_entry(&self, key: &str) -> Result<(), CacheError> {
        let path = self.key_path(key);
        if !path.exists() {
            return Ok(());
        }
        // Locked, so a `touch` mid-rewrite cannot put the entry back.
        // A lock failure still deletes: a logout must never fail.
        let _lock = self.lock_entry(&path).ok();
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(CacheError::Connection(format!("remove_file: {e}"))),
        }
    }

    fn add_entry(
        &self,
        key: &str,
        value: &[u8],
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        let path = self.key_path(key);
        let tmp = self.write_tmp(&Self::encode(key, value, ttl))?;
        let lock = self.lock_for(&tmp, &path)?;
        let live = match Self::read_entry(&path) {
            Ok(entry) => matches!(entry, Entry::Live(..)),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        if live {
            let _ = std::fs::remove_file(&tmp);
            return Ok(false);
        }
        Self::put(&tmp, &path)?;
        drop(lock);
        self.after_write();
        Ok(true)
    }

    fn clear_entries(&self) -> Result<(), CacheError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(CacheError::Connection(format!("read_dir: {e}"))),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("cache") {
                let _ = std::fs::remove_file(&path);
            }
        }
        Ok(())
    }

    fn delete_prefix_entries(&self, prefix: &str) -> Result<(), CacheError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(CacheError::Connection(format!("read_dir: {e}"))),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("cache") {
                continue;
            }
            let Ok(buf) = std::fs::read(&path) else {
                continue;
            };
            match Self::decode(&buf) {
                // Matching entry: same path means same key, so no re-check.
                Some((key, ..)) if key.starts_with(prefix) => {
                    let _ = std::fs::remove_file(&path);
                }
                // Another namespace's live entry — leave it alone.
                Some((_, _, false, _)) => {}
                // Expired, unreadable, or an older format: drop it if still dead.
                _ => {
                    let _ = self.clear_dead(&path);
                }
            }
        }
        Ok(())
    }
}

/// What a key's file holds. `Dead` is expired or undecodable. `Live`
/// carries the stored expiry (epoch ms, `0` = none).
enum Entry {
    Missing,
    Dead,
    Live(Vec<u8>, i64),
}

/// What an entry file's header says of it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Header {
    Dead,
    Live,
    /// Written by `set_forever`.
    Pinned,
}

/// An entry file the sweep keeps: last write, size, path.
type LiveFile = (std::time::SystemTime, u64, PathBuf);

/// Windows refuses to open a file while a rename replaces it: access
/// denied (5) for the pending-delete old file, or a sharing violation (32).
fn is_replace_race(e: &std::io::Error) -> bool {
    cfg!(windows) && is_windows_replace_race_code(e.raw_os_error())
}

/// Split out so the codes are tested on every platform; on Unix 5 is EIO.
fn is_windows_replace_race_code(code: Option<i32>) -> bool {
    matches!(code, Some(5 | 32))
}

/// Held stripe lock, released on drop. `None` where the filesystem has no locks.
struct EntryLock(Option<std::fs::File>);

impl Drop for EntryLock {
    fn drop(&mut self) {
        if let Some(f) = &self.0 {
            let _ = fs4::FileExt::unlock(f);
        }
    }
}

#[async_trait]
impl Cache for FileCache {
    /// One directory per host: other replicas don't see these entries.
    fn is_process_local(&self) -> bool {
        true
    }

    /// A value stored as bytes that is not UTF-8 is an error, as on Redis.
    async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
        let key = key.to_owned();
        self.blocking(move |c| c.get_entry(&key))
            .await?
            .map(|v| String::from_utf8(v).map_err(|e| CacheError::Serialization(e.to_string())))
            .transpose()
    }

    async fn get_bytes(&self, key: &str) -> Result<Option<bytes::Bytes>, CacheError> {
        let key = key.to_owned();
        Ok(self
            .blocking(move |c| c.get_entry(&key))
            .await?
            .map(Into::into))
    }

    async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<(), CacheError> {
        check_text(value)?;
        self.set_bytes(key, value.as_bytes(), ttl).await
    }

    async fn set_bytes(
        &self,
        key: &str,
        value: &[u8],
        ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        let (key, value) = (key.to_owned(), value.to_vec());
        self.blocking(move |c| c.set_entry(&key, &Self::encode(&key, &value, ttl)))
            .await
    }

    /// Never evicted while within the pinned caps.
    async fn set_forever(&self, key: &str, value: &str) -> Result<(), CacheError> {
        check_text(value)?;
        let (key, value) = (key.to_owned(), value.to_owned());
        self.blocking(move |c| {
            c.set_entry(&key, &Self::encode_at(&key, value.as_bytes(), Self::PINNED))
        })
        .await
    }

    /// Read, add and write under the stripe lock, so no count is lost.
    /// A non-integer counts as 0. As in `InMemoryCache`, a live key keeps
    /// its expiry when `ttl` is `None`; a `ttl`, or a new key, resets it.
    async fn incr(&self, key: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
        let key = key.to_owned();
        self.blocking(move |c| c.incr_entry(&key, by, None, ttl))
            .await?
            .ok_or_else(incr_overflow)
    }

    async fn incr_within(
        &self,
        key: &str,
        by: u32,
        max: i64,
        ttl: Option<Duration>,
    ) -> Result<Option<i64>, CacheError> {
        let key = key.to_owned();
        self.blocking(move |c| c.incr_entry(&key, i64::from(by), Some(max), ttl))
            .await
    }

    /// Rewrite a live entry with the new expiry, under the stripe lock.
    async fn touch(&self, key: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        let key = key.to_owned();
        self.blocking(move |c| c.rewrite_entry(&key, None, None, ttl))
            .await
    }

    /// Write a live entry only, under the stripe lock.
    async fn replace(
        &self,
        key: &str,
        value: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        check_text(value)?;
        let (key, value) = (key.to_owned(), value.as_bytes().to_vec());
        self.blocking(move |c| c.rewrite_entry(&key, None, Some(&value), ttl))
            .await
    }

    async fn delete_if(&self, key: &str, expected: &str) -> Result<bool, CacheError> {
        check_text(expected)?;
        let (key, expected) = (key.to_owned(), expected.as_bytes().to_vec());
        self.blocking(move |c| c.delete_entry_if(&key, &expected))
            .await
    }

    async fn touch_if(
        &self,
        key: &str,
        expected: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, CacheError> {
        check_text(expected)?;
        let (key, expected) = (key.to_owned(), expected.as_bytes().to_vec());
        self.blocking(move |c| c.rewrite_entry(&key, Some(&expected), None, ttl))
            .await
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        let key = key.to_owned();
        self.blocking(move |c| c.delete_entry(&key)).await
    }

    async fn exists(&self, key: &str) -> Result<bool, CacheError> {
        Ok(self.get_bytes(key).await?.is_some())
    }

    /// Atomic across processes on the host: the check and the rename
    /// happen under the entry's stripe lock.
    async fn add(&self, key: &str, value: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
        check_text(value)?;
        let (key, value) = (key.to_owned(), value.as_bytes().to_vec());
        self.blocking(move |c| c.add_entry(&key, &value, ttl)).await
    }

    async fn clear(&self) -> Result<(), CacheError> {
        self.blocking(Self::clear_entries).await
    }

    /// Delete only the entries whose key starts with `prefix`.
    ///
    /// Filenames are hashes, so the key has to be read from inside
    /// each file. That makes this a full directory scan with one read
    /// per file. A prefix delete is a rare admin action, so the cost
    /// is fine.
    ///
    /// Expired and undecodable entries are removed along the way, as
    /// the scan has already paid for the read.
    async fn delete_prefix(&self, prefix: &str) -> Result<(), CacheError> {
        let prefix = prefix.to_owned();
        self.blocking(move |c| c.delete_prefix_entries(&prefix))
            .await
    }
}

#[cfg(all(test, feature = "config"))]
mod settings_tests {
    use super::*;

    /// An unset backend gives an InMemoryCache. The concrete type is
    /// hidden, so check it by writing and reading back.
    #[tokio::test]
    async fn unset_backend_returns_inmemory() {
        let s = crate::config::CacheSettings::default();
        let cache = from_settings(&s);
        cache.set("k", "v", None).await.unwrap();
        assert_eq!(cache.get("k").await.unwrap().as_deref(), Some("v"));
    }

    /// Explicit `"memory"` matches the unset behavior.
    #[tokio::test]
    async fn memory_backend_works() {
        let mut s = crate::config::CacheSettings::default();
        s.backend = Some("memory".into());
        let cache = from_settings(&s);
        cache.set("k", "v", None).await.unwrap();
        assert_eq!(cache.get("k").await.unwrap().as_deref(), Some("v"));
    }

    /// `"null"` and `"none"` give a NullCache, so reads return None.
    #[tokio::test]
    async fn null_backend_drops_writes() {
        let mut s = crate::config::CacheSettings::default();
        s.backend = Some("null".into());
        let cache = from_settings(&s);
        cache.set("k", "v", None).await.unwrap();
        assert!(cache.get("k").await.unwrap().is_none());
    }

    /// An unknown name or `file` without a directory is refused by the
    /// sync resolver, never swapped for a per-process cache.
    #[test]
    #[should_panic(expected = "unknown cache.backend `Redis`")]
    fn an_unknown_backend_refuses_the_sync_resolver() {
        let s = crate::config::CacheSettings {
            backend: Some("Redis".into()),
            ..Default::default()
        };
        let _ = from_settings(&s);
    }

    /// The async resolver returns the same refusals as errors, and the
    /// message never carries the Redis password.
    #[tokio::test]
    async fn async_resolver_refuses_unknown_and_incomplete_backends() {
        for (backend, want) in [
            ("Redis", "unknown cache.backend `Redis`"),
            ("typo", "unknown cache.backend `typo`"),
            ("file", "file_cache_dir is unset"),
        ] {
            let mut s = crate::config::CacheSettings::default();
            s.backend = Some(backend.into());
            s.redis_url = Some("redis://user:hunter2@cache.test".into());
            let Err(e) = from_settings_async(&s).await else {
                panic!("`{backend}` must be refused");
            };
            let msg = e.to_string();
            assert!(msg.contains(want), "{msg}");
            assert!(!msg.contains("hunter2"), "{msg}");
        }
    }

    /// `[cache] redis_connect_timeout_ms` bounds the connect: an
    /// unroutable host fails within its attempts, not after TCP retries.
    #[cfg(feature = "cache-redis")]
    #[tokio::test]
    async fn the_redis_connect_timeout_setting_is_used() {
        let mut s = crate::config::CacheSettings::default();
        s.backend = Some("redis".into());
        s.redis_url = Some("redis://10.255.255.1:6379".into());
        s.redis_connect_timeout_ms = Some(200);
        let started = std::time::Instant::now();
        assert!(from_settings_async(&s).await.is_err());
        // Three 200 ms attempts plus capped backoff; the 5 s default takes 15 s or more.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    /// The sync resolver must refuse `redis`, not hand back an
    /// in-memory cache. A working cache of the wrong kind is exactly
    /// what the caller cannot detect.
    #[test]
    #[should_panic(expected = "cannot be built by `from_settings`")]
    fn redis_backend_refuses_the_sync_resolver() {
        let mut s = crate::config::CacheSettings::default();
        s.backend = Some("redis".into());
        let _ = from_settings(&s);
    }

    /// Same for `db`, which settings cannot describe at all:
    /// `DatabaseCache` needs a runtime `&Pool`.
    #[test]
    #[should_panic(expected = "cannot be built from settings")]
    fn db_backend_refuses_the_sync_resolver() {
        let mut s = crate::config::CacheSettings::default();
        s.backend = Some("db".into());
        let _ = from_settings(&s);
    }

    /// The async resolver errors on a missing url instead of quietly
    /// swapping in another backend.
    #[tokio::test]
    async fn async_resolver_errors_on_redis_without_url() {
        let mut s = crate::config::CacheSettings::default();
        s.backend = Some("redis".into());
        // `expect_err` needs `BoxedCache: Debug`, which it is not.
        // Match instead of widening the trait just for a test.
        let Err(err) = from_settings_async(&s).await else {
            panic!("missing redis_url must be an error, not a fallback");
        };
        let msg = err.to_string();
        assert!(
            msg.contains("redis"),
            "the error must name the backend it could not build: {msg}"
        );
    }

    /// The sync-buildable backends still work through it, so one
    /// resolver covers every case.
    #[tokio::test]
    async fn async_resolver_still_builds_the_sync_backends() {
        let mut s = crate::config::CacheSettings::default();
        s.backend = Some("memory".into());
        let cache = from_settings_async(&s).await.expect("memory builds");
        cache.set("k", "v", None).await.unwrap();
        assert_eq!(cache.get("k").await.unwrap().as_deref(), Some("v"));
    }
}

/// Fragment caching — cache one rendered piece of a page.
/// [`fragment::cached_render`] checks the cache before it calls your
/// compute closure. It is a handler-side helper rather than a Tera block
/// tag, because Tera has no block-tag extension API.
#[cfg(feature = "cache")]
pub mod fragment;

/// Per-view caching tower layer + `Cache-Control` / `Vary` header
/// builders. Caches a whole successful response and serves it again.
#[cfg(feature = "cache-page")]
pub mod page;

/// Feature flags / killswitches backed by [`Cache`] —
/// boolean killswitch + per-user override + stable percentage rollout.
/// See [`feature_flags::FeatureFlags`].
#[cfg(feature = "cache")]
pub mod feature_flags;

/// Distributed locks backed by [`Cache`] — only one worker runs a
/// task at a time. A TTL recovers the lock after a crash, and release is
/// token-checked. See [`distributed_lock::DistributedLock`].
#[cfg(feature = "cache")]
pub mod distributed_lock;

#[cfg(test)]
mod file_cache_tests {
    use super::*;

    /// Each host has its own directory, so replicas don't share entries.
    #[test]
    fn file_cache_reports_process_local() {
        assert!(FileCache::new("unused").is_process_local());
    }

    /// One sweep at a time, and a panic mid-sweep still frees the next one.
    #[test]
    fn a_panicking_sweep_releases_the_turn() {
        let sweep = Sweep::default();
        let turn = sweep.try_begin().expect("first turn");
        assert!(sweep.try_begin().is_none(), "two sweeps ran at once");
        drop(turn);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _turn = sweep.try_begin().expect("turn after release");
            panic!("sweep failed");
        }));
        assert!(r.is_err());
        assert!(sweep.try_begin().is_some(), "a panic left the sweep busy");
    }

    /// `delete_if` reads only once it has the entry's lock, so a writer that
    /// holds the lock is never undone.
    #[test]
    fn delete_if_waits_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let c = FileCache::new(dir.path());
        c.set_entry("k", &FileCache::encode("k", b"old", None))
            .unwrap();
        let path = c.key_path("k");
        let lock = c.lock_entry(&path).unwrap();
        let (other, (tx, rx)) = (FileCache::new(dir.path()), std::sync::mpsc::channel());
        let deleting = std::thread::spawn(move || {
            tx.send(other.delete_entry_if("k", b"old")).unwrap();
        });
        // No answer while the writer holds the lock.
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        let tmp = c.write_tmp(&FileCache::encode("k", b"new", None)).unwrap();
        FileCache::put(&tmp, &path).unwrap();
        drop(lock);
        assert!(!rx.recv().unwrap().unwrap(), "deleted a newer value");
        deleting.join().unwrap();
        assert_eq!(c.get_entry("k").unwrap().as_deref(), Some(&b"new"[..]));
    }

    fn tmp_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("rustango-fc-{label}-{}", uuid::Uuid::new_v4()))
    }

    /// `purge_expired` drops expired and unreadable entries, keeps the rest.
    #[tokio::test]
    async fn file_cache_purge_expired_keeps_live_entries() {
        let dir = tmp_dir("purge");
        let cache = FileCache::new(&dir);
        cache.set("live", "v", None).await.unwrap();
        cache
            .set("ttl", "v", Some(Duration::from_secs(60)))
            .await
            .unwrap();
        cache
            .set("old", "v", Some(Duration::from_millis(20)))
            .await
            .unwrap();
        std::fs::write(cache.key_path("junk"), b"not an entry").unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let removed = cache.purge_expired().await.unwrap();
        let live = (
            cache.get("live").await.unwrap(),
            cache.get("ttl").await.unwrap(),
        );
        let gone = !cache.key_path("old").exists() && !cache.key_path("junk").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(removed, 2);
        assert!(gone);
        assert_eq!(live, (Some("v".into()), Some("v".into())));
    }

    fn entry_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "cache"))
            .collect()
    }

    /// Past `max_entries` a full sweep drops the oldest entries; under it nothing goes.
    #[tokio::test]
    async fn file_cache_cap_evicts_the_oldest() {
        for (cap, left) in [(10, 10), (100, 40)] {
            let dir = tmp_dir("cap");
            let cache = FileCache::new(&dir).max_entries(cap);
            for i in 0..40 {
                cache.set(&format!("k{i}"), "v", None).await.unwrap();
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            cache.purge_expired().await.unwrap();
            let files = entry_files(&dir).len();
            let newest = cache.get("k39").await.unwrap();
            let oldest = cache.get("k0").await.unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(files, left, "max_entries({cap})");
            assert_eq!(newest.as_deref(), Some("v"));
            assert_eq!(oldest.is_some(), left == 40);
        }
    }

    /// `max_bytes` caps the directory's size the same way.
    #[tokio::test]
    async fn file_cache_byte_cap_evicts_the_oldest() {
        let dir = tmp_dir("bytes");
        let cache = FileCache::new(&dir).max_bytes(10_000);
        let value = "x".repeat(1000);
        for i in 0..30 {
            cache.set(&format!("k{i}"), &value, None).await.unwrap();
        }
        cache.purge_expired().await.unwrap();
        let total: u64 = entry_files(&dir)
            .iter()
            .map(|p| std::fs::metadata(p).unwrap().len())
            .sum();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(total <= 10_000 && total > 8_000, "{total} bytes left");
    }

    /// Writes alone keep the directory near its cap: each sweep trims one stripe.
    #[tokio::test]
    async fn file_cache_writes_enforce_the_cap() {
        let dir = tmp_dir("capw");
        let cache = FileCache::new(&dir).max_entries(16);
        for i in 0..512 {
            cache.set(&format!("k{i}"), "v", None).await.unwrap();
        }
        let files = entry_files(&dir).len();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            files < 300,
            "{files} entries after 512 writes with a cap of 16"
        );
    }

    /// Counters make files too: a rate limiter adds one per client and window.
    #[tokio::test]
    async fn file_cache_counters_enforce_the_cap() {
        let dir = tmp_dir("capi");
        let cache = FileCache::new(&dir).max_entries(16);
        for i in 0..512 {
            cache.incr(&format!("k{i}"), 1, None).await.unwrap();
        }
        let files = entry_files(&dir).len();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(files < 300, "{files} entries after 512 counts, cap 16");
    }

    /// Hold `key`'s stripe lock from outside the cache.
    fn hold_stripe(cache: &FileCache, key: &str) -> std::fs::File {
        let f = cache.open_lock(&cache.key_path(key)).unwrap();
        fs4::FileExt::lock(&f).unwrap();
        f
    }

    /// A held stripe must not park the async worker: other tasks keep running.
    #[tokio::test(flavor = "current_thread")]
    async fn waiting_for_a_stripe_leaves_the_worker_free() {
        let dir = tmp_dir("wait");
        let cache = std::sync::Arc::new(FileCache::new(&dir));
        let held = hold_stripe(&cache, "k");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        let writer = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.set("k", "v", None).await })
        };
        let start = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let waited = start.elapsed();
        writer.await.unwrap().unwrap();
        release.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            waited < Duration::from_millis(200),
            "worker blocked {waited:?}"
        );
    }

    /// Plant a FIFO at `key`'s entry path: opening it blocks until a writer comes.
    #[cfg(unix)]
    fn plant_fifo(cache: &FileCache, key: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(cache.dir()).unwrap();
        let path = cache.key_path(key);
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success(), "mkfifo failed");
        path
    }

    /// Run `op` beside a probe task on a current-thread runtime and report
    /// whether the probe ran while `op` waited on the FIFO. The FIFO is fed
    /// only after the probe runs, so an `op` that blocks the only worker
    ///  starves the probe until the feeder gives up.
    #[cfg(unix)]
    async fn worker_stays_free<F>(path: std::path::PathBuf, key: &str, op: F) -> bool
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let bytes = FileCache::encode(key, b"v", None);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let feeder = std::thread::spawn(move || {
            let probed = rx.recv_timeout(Duration::from_secs(10)).is_ok();
            std::fs::write(&path, bytes).unwrap();
            probed
        });
        let task = tokio::spawn(op);
        let probe = tokio::spawn(async move {
            let _ = tx.send(());
        });
        task.await.unwrap();
        probe.await.unwrap();
        feeder.join().unwrap()
    }

    /// A slow read leaves the worker free.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_slow_read_leaves_the_worker_free() {
        let dir = tmp_dir("fifo-get");
        let cache = std::sync::Arc::new(FileCache::new(&dir));
        let fifo = plant_fifo(&cache, "k");
        let c = cache.clone();
        let free = worker_stays_free(fifo, "k", async move { c.get("k").await.unwrap() }).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(free, "the read blocked the worker");
    }

    /// The `delete_prefix` scan reads off the worker too.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_slow_scan_leaves_the_worker_free() {
        let dir = tmp_dir("fifo-scan");
        let cache = std::sync::Arc::new(FileCache::new(&dir));
        let fifo = plant_fifo(&cache, "k");
        let c = cache.clone();
        let free = worker_stays_free(
            fifo,
            "k",
            async move { c.delete_prefix("x").await.unwrap() },
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(free, "the scan blocked the worker");
    }

    /// Poll `f` to completion with no runtime at all.
    fn block_on_no_runtime<F: std::future::Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        loop {
            if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    /// Outside a tokio runtime the I/O runs inline instead of panicking.
    #[test]
    fn works_without_a_tokio_runtime() {
        let dir = tmp_dir("nort");
        let cache = FileCache::new(&dir);
        block_on_no_runtime(cache.set("k", "v", None)).unwrap();
        let got = block_on_no_runtime(cache.get("k")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.as_deref(), Some("v"));
    }

    /// Only the Windows mid-replace codes retry, and only on Windows.
    #[test]
    fn a_read_retries_only_a_windows_replace_race() {
        assert!(is_windows_replace_race_code(Some(5)));
        assert!(is_windows_replace_race_code(Some(32)));
        assert!(!is_windows_replace_race_code(Some(2)));
        assert!(!is_windows_replace_race_code(None));
        let denied = std::io::Error::from_raw_os_error(5);
        assert_eq!(is_replace_race(&denied), cfg!(windows));
        let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(!is_replace_race(&not_found));
    }

    /// Racing writers and readers on one key never see it missing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn racing_set_and_get_never_miss() {
        let dir = tmp_dir("race");
        let cache = std::sync::Arc::new(FileCache::new(&dir));
        cache.set("k", "0", None).await.unwrap();
        let mut tasks = Vec::new();
        for i in 0..8 {
            let c = cache.clone();
            tasks.push(tokio::spawn(async move {
                for n in 0..50 {
                    if i % 2 == 0 {
                        c.set("k", &format!("{i}-{n}"), None).await.unwrap();
                    } else {
                        assert!(c.get("k").await.unwrap().is_some(), "torn read");
                    }
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stripe held past the deadline fails the call and leaves no temp file.
    #[tokio::test]
    async fn a_stripe_held_too_long_times_out_cleanly() {
        let dir = tmp_dir("timeout");
        let cache = FileCache::new(&dir);
        let _held = hold_stripe(&cache, "k");
        assert!(cache.set("k", "v", None).await.is_err());
        let tmps = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(tmps, 0, "temp file left behind");
    }

    /// `delete` waits for a `touch` holding the stripe, so it is not undone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_waits_for_the_stripe_lock() {
        let dir = tmp_dir("del-lock");
        let cache = std::sync::Arc::new(FileCache::new(&dir));
        cache.set("k", "v", None).await.unwrap();
        let held = hold_stripe(&cache, "k");
        let c = cache.clone();
        let del = tokio::spawn(async move { c.delete("k").await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let during = cache.get("k").await.unwrap();
        drop(held);
        del.await.unwrap().unwrap();
        let after = cache.get("k").await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(during.as_deref(), Some("v"), "delete ignored the lock");
        assert_eq!(after, None);
    }

    /// A stripe held past the deadline still lets `delete` remove the entry.
    #[tokio::test]
    async fn delete_still_removes_when_the_lock_times_out() {
        let dir = tmp_dir("del-timeout");
        let cache = FileCache::new(&dir);
        cache.set("k", "v", None).await.unwrap();
        let _held = hold_stripe(&cache, "k");
        let res = cache.delete("k").await;
        let after = cache.get("k").await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(after.unwrap(), None);
    }

    /// A planted symlink at a lock path is refused, not followed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_lock_file_is_not_followed() {
        let dir = tmp_dir("link");
        let cache = FileCache::new(&dir);
        let lock = cache.open_lock(&cache.key_path("k")).unwrap();
        drop(lock);
        let stripe = dir.join(format!(
            ".lock-{}",
            &cache.key_path("k").file_name().unwrap().to_str().unwrap()[..2]
        ));
        let target = dir.join("victim");
        std::fs::remove_file(&stripe).unwrap();
        std::os::unix::fs::symlink(&target, &stripe).unwrap();
        let res = cache.set("k", "v", None).await;
        let created = target.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err());
        assert!(!created, "the symlink target was created");
    }

    /// Only "no lock support" errors fall back to unlocked; the rest fail.
    #[test]
    fn only_unsupported_lock_errors_go_unlocked() {
        use std::io::{Error, ErrorKind};
        assert!(FileCache::no_lock_support(&Error::from(
            ErrorKind::Unsupported
        )));
        #[cfg(unix)]
        assert!(FileCache::no_lock_support(&Error::from_raw_os_error(
            libc::ENOLCK
        )));
        assert!(!FileCache::no_lock_support(&Error::from(
            ErrorKind::PermissionDenied
        )));
        #[cfg(unix)]
        assert!(!FileCache::no_lock_support(&Error::from_raw_os_error(
            libc::EBADF
        )));
    }

    /// Lock files are owner-only.
    #[cfg(unix)]
    #[test]
    fn lock_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tmp_dir("mode");
        let cache = FileCache::new(&dir);
        let f = cache.open_lock(&cache.key_path("k")).unwrap();
        let mode = f.metadata().unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode & 0o077, 0, "mode {mode:o}");
    }
}

#[cfg(test)]
mod bound_tests {
    use super::*;

    fn val(n: usize) -> String {
        "x".repeat(n)
    }

    /// A flood of unique keys never grows the cache past `max_bytes`.
    #[tokio::test]
    async fn byte_budget_caps_unique_key_flood() {
        let cache = InMemoryCache::new()
            .with_max_bytes(10 * 1024)
            .with_max_entries(0);
        for i in 0..1000 {
            cache.set(&format!("k{i}"), &val(1024), None).await.unwrap();
        }
        let store = cache.inner.read().await;
        assert!(
            store.used_bytes <= 10 * 1024,
            "used_bytes {} exceeded byte budget",
            store.used_bytes
        );
        assert!(
            store.map.len() <= 12,
            "entry count {} too high",
            store.map.len()
        );
    }

    /// The entry-count budget works on its own, without the byte one.
    #[tokio::test]
    async fn entry_budget_caps_count() {
        let cache = InMemoryCache::new().with_max_bytes(0).with_max_entries(5);
        for i in 0..50 {
            cache.set(&format!("k{i}"), "v", None).await.unwrap();
        }
        assert!(cache.inner.read().await.map.len() <= 5);
    }

    /// A key kept warm by reads survives a flood that evicts colder
    /// keys.
    #[tokio::test]
    async fn lru_keeps_recently_used() {
        let cache = InMemoryCache::new().with_max_bytes(0).with_max_entries(3);
        cache.set("hot", "v", None).await.unwrap();
        cache.set("a", "v", None).await.unwrap();
        cache.set("b", "v", None).await.unwrap();
        let _ = cache.get("hot").await.unwrap(); // touch -> most-recently-used
        cache.set("c", "v", None).await.unwrap(); // evicts LRU (a)
        cache.set("d", "v", None).await.unwrap(); // evicts LRU (b)
        assert_eq!(cache.get("hot").await.unwrap().as_deref(), Some("v"));
    }

    /// Reads that land while a write waits for the lock do not get the
    /// new entry evicted by its own insert.
    #[tokio::test]
    async fn the_written_entry_survives_reads_racing_its_insert() {
        let cache = Arc::new(InMemoryCache::new().with_max_bytes(32).with_max_entries(0));
        cache.set("a", "v", None).await.unwrap();
        cache.set("b", "v", None).await.unwrap();
        let reading = cache.inner.read().await;
        let c = cache.clone();
        let write = tokio::spawn(async move { c.set("big", &"x".repeat(100), None).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Reads holding the lock before the writer queued bump their keys.
        for k in ["a", "b"] {
            reading.map[k]
                .last_used
                .store(cache.next_tick(), Ordering::Relaxed);
        }
        drop(reading);
        write.await.unwrap().unwrap();
        assert!(cache.get("big").await.unwrap().is_some());
    }

    /// A budget of `0` means no limit.
    #[tokio::test]
    async fn zero_budget_is_unbounded() {
        let cache = InMemoryCache::new().with_max_bytes(0).with_max_entries(0);
        for i in 0..1000 {
            cache.set(&format!("k{i}"), "v", None).await.unwrap();
        }
        assert_eq!(cache.inner.read().await.map.len(), 1000);
    }

    /// Over budget, eviction goes down to the 90% mark, not to the cap.
    #[tokio::test]
    async fn eviction_stops_at_the_low_water_mark() {
        let cache = InMemoryCache::new().with_max_bytes(0).with_max_entries(100);
        for i in 0..=100 {
            cache.set(&format!("k{i}"), "v", None).await.unwrap();
        }
        assert_eq!(cache.inner.read().await.map.len(), 90);
        assert_eq!(cache.get("k100").await.unwrap().as_deref(), Some("v"));
    }

    /// `set_forever` entries survive a flood and use none of the budget.
    #[tokio::test]
    async fn set_forever_is_never_evicted() {
        let cache = InMemoryCache::new().with_max_bytes(64).with_max_entries(3);
        cache.set_forever("flag:x", "on").await.unwrap();
        for i in 0..50 {
            cache.set(&format!("k{i}"), "v", None).await.unwrap();
        }
        assert_eq!(cache.get("flag:x").await.unwrap().as_deref(), Some("on"));
        let store = cache.inner.read().await;
        assert!(store.evictable <= 3, "{}", store.evictable);
        drop(store);
        cache.delete("flag:x").await.unwrap();
        let store = cache.inner.read().await;
        assert_eq!(store.map.len(), store.evictable);
        assert_eq!((store.pinned, store.pinned_bytes), (0, 0));
    }

    /// Past the pinned caps `set_forever` stores an evictable entry, so pinned memory stays bounded.
    #[tokio::test]
    async fn set_forever_past_the_pinned_cap_is_evictable() {
        let cache = InMemoryCache::new()
            .with_max_bytes(0)
            .with_max_entries(10)
            .with_max_pinned_entries(2);
        for i in 0..50 {
            cache.set_forever(&format!("flag:{i}"), "on").await.unwrap();
        }
        // Re-pinning a pinned key does not count twice.
        cache.set_forever("flag:0", "off").await.unwrap();
        let store = cache.inner.read().await;
        assert_eq!(store.pinned, 2);
        assert!(store.map.len() <= 12, "{}", store.map.len());
        assert!(store.map["flag:0"].pinned && store.map["flag:1"].pinned);
        drop(store);
        assert_eq!(cache.get("flag:0").await.unwrap().as_deref(), Some("off"));
        assert_eq!(cache.get("flag:49").await.unwrap().as_deref(), Some("on"));
    }

    /// Deleting an entry returns its bytes to the budget.
    #[tokio::test]
    async fn delete_frees_bytes() {
        let cache = InMemoryCache::new();
        cache.set("k", &val(4096), None).await.unwrap();
        assert!(cache.inner.read().await.used_bytes >= 4096);
        cache.delete("k").await.unwrap();
        assert_eq!(cache.inner.read().await.used_bytes, 0);
    }

    /// `clear` frees the pinned budget, so later `set_forever` still pins.
    #[tokio::test]
    async fn clear_resets_the_pinned_budget() {
        let cache = InMemoryCache::new().with_max_pinned_entries(2);
        for round in 0..3 {
            cache.set_forever("a", "1").await.unwrap();
            cache.set_forever("b", "1").await.unwrap();
            assert!(cache.inner.read().await.map["b"].pinned, "round {round}");
            cache.clear().await.unwrap();
        }
        let store = cache.inner.read().await;
        assert_eq!((store.pinned, store.pinned_bytes), (0, 0));
    }

    /// `touch` with a TTL on a `set_forever` entry moves it to the evictable budget.
    #[tokio::test]
    async fn touch_with_a_ttl_unpins() {
        let cache = InMemoryCache::new();
        cache.set_forever("flag", "on").await.unwrap();
        assert!(cache.touch("flag", None).await.unwrap());
        assert!(
            cache.inner.read().await.map["flag"].pinned,
            "no TTL keeps it pinned"
        );
        assert!(cache
            .touch("flag", Some(Duration::from_secs(60)))
            .await
            .unwrap());
        let store = cache.inner.read().await;
        assert!(!store.map["flag"].pinned);
        assert_eq!((store.pinned, store.pinned_bytes), (0, 0));
        assert_eq!((store.evictable, store.used_bytes), (1, "flagon".len()));
    }

    /// `touch` extends a live entry and never brings back a gone one.
    #[tokio::test]
    async fn touch_extends_only_live_entries() {
        let cache = InMemoryCache::new();
        assert!(!cache.touch("absent", None).await.unwrap());
        assert!(!cache.exists("absent").await.unwrap());

        cache
            .set("k", "v", Some(Duration::from_millis(50)))
            .await
            .unwrap();
        assert!(cache
            .touch("k", Some(Duration::from_secs(60)))
            .await
            .unwrap());
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(cache.get("k").await.unwrap().as_deref(), Some("v"));

        cache
            .set("old", "v", Some(Duration::from_millis(10)))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!cache
            .touch("old", Some(Duration::from_secs(60)))
            .await
            .unwrap());
        assert_eq!(cache.get("old").await.unwrap(), None);
    }
}

/// The bytes API, native on the built-in backends.
#[cfg(test)]
mod bytes_tests {
    use super::*;

    const RAW: &[u8] = b"\xff\x00page\xfe";

    /// A text-only backend, so the trait defaults are what runs.
    #[derive(Default)]
    struct TextOnly(std::sync::Mutex<HashMap<String, String>>);

    #[async_trait]
    impl Cache for TextOnly {
        async fn touch(
            &self,
            _: &str,
            _: Option<std::time::Duration>,
        ) -> Result<bool, crate::cache::CacheError> {
            Ok(false)
        }
        async fn get(&self, key: &str) -> Result<Option<String>, CacheError> {
            Ok(self.0.lock().unwrap().get(key).cloned())
        }
        async fn set(&self, key: &str, value: &str, _: Option<Duration>) -> Result<(), CacheError> {
            self.0.lock().unwrap().insert(key.into(), value.into());
            Ok(())
        }
        async fn delete(&self, key: &str) -> Result<(), CacheError> {
            self.0.lock().unwrap().remove(key);
            Ok(())
        }
        async fn exists(&self, key: &str) -> Result<bool, CacheError> {
            Ok(self.0.lock().unwrap().contains_key(key))
        }
        async fn clear(&self) -> Result<(), CacheError> {
            self.0.lock().unwrap().clear();
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_default_round_trips_bytes_through_text() {
        let c = TextOnly::default();
        c.set_bytes("k", RAW, None).await.unwrap();
        assert_eq!(c.get_bytes("k").await.unwrap().as_deref(), Some(RAW));
        assert_eq!(c.get_bytes("none").await.unwrap(), None);
        c.set("plain", "{not base64}", None).await.unwrap();
        assert!(c.get_bytes("plain").await.is_err());
    }

    /// Native: the bytes are stored as given, so `get` sees them raw.
    async fn stores_raw_bytes(c: &dyn Cache) {
        c.set_bytes("k", RAW, Some(Duration::from_secs(60)))
            .await
            .unwrap();
        assert_eq!(c.get_bytes("k").await.unwrap().as_deref(), Some(RAW));
        assert!(c.get("k").await.is_err(), "non-UTF-8 is not a String");
        assert!(c.exists("k").await.unwrap());
        c.set_bytes("t", b"text", None).await.unwrap();
        assert_eq!(c.get("t").await.unwrap().as_deref(), Some("text"));
        c.set("s", "abc", None).await.unwrap();
        assert_eq!(
            c.get_bytes("s").await.unwrap().as_deref(),
            Some(&b"abc"[..])
        );
        c.set_bytes("gone", RAW, Some(Duration::from_millis(5)))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(c.get_bytes("gone").await.unwrap(), None);
    }

    #[tokio::test]
    async fn in_memory_stores_raw_bytes() {
        stores_raw_bytes(&InMemoryCache::new()).await;
    }

    #[tokio::test]
    async fn file_cache_stores_raw_bytes() {
        let dir = std::env::temp_dir().join(format!("rustango-fc-bytes-{}", uuid::Uuid::new_v4()));
        stores_raw_bytes(&FileCache::new(&dir)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scope forwards the bytes calls, so the inner backend stays native.
    #[tokio::test]
    async fn a_scope_forwards_bytes() {
        let inner: BoxedCache = Arc::new(InMemoryCache::new());
        let scoped = ScopedCache::new(inner.clone(), "tenant:acme");
        stores_raw_bytes(&scoped).await;
        scoped.set_bytes("p", b"plain", None).await.unwrap();
        let raw = inner.get(&format!("{}p", scoped.prefix())).await.unwrap();
        assert_eq!(
            raw.as_deref(),
            Some("plain"),
            "inner must hold raw bytes, not base64"
        );
    }

    /// A TTL past `Instant`'s range saturates to "no expiry" instead of panicking.
    #[tokio::test]
    async fn huge_ttl_saturates_instead_of_panicking() {
        let cache = InMemoryCache::new();
        let huge = Some(Duration::from_secs(u64::MAX));
        cache.set("k", "v", huge).await.unwrap();
        assert_eq!(cache.incr("n", 1, huge).await.unwrap(), 1);
        assert!(cache.add("a", "v", huge).await.unwrap());
        assert!(cache.touch("k", huge).await.unwrap());
        assert_eq!(cache.get("k").await.unwrap().as_deref(), Some("v"));
        let defaulted = InMemoryCache::with_default_ttl(Duration::MAX);
        defaulted.set("k", "v", None).await.unwrap();
        assert!(defaulted.exists("k").await.unwrap());
    }
}
