//! The app's shared cache, which the security stores count in by default,
//! the boot warning for stores that don't share, and what a store does
//! when its cache fails.
//!
//! Account lockout, the login throttle, `RateLimitLayer` and the HMAC nonce
//! store pick up the cache installed with [`configure_shared`] (or the Cli's
//! `[cache] backend = "redis"`) unless they were given their own. With none,
//! each replica counts on its own and boot logs which stores do.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

use super::{BoxedCache, Cache, InMemoryCache};

static SHARED: crate::boot_slot::BootSlot<Option<BoxedCache>> = crate::boot_slot::BootSlot::new();

/// Install the app's shared cache (Redis, a database) at boot, before the
/// first request. It replaces the `[cache]` one; `false` if an earlier call won.
pub fn configure_shared(cache: BoxedCache) -> bool {
    SHARED.set_explicit(Some(cache))
}

/// The `[cache]` one; `false` if app code already set one.
#[cfg(all(feature = "config", feature = "manage"))]
pub(crate) fn configure_shared_from_settings(cache: BoxedCache) -> bool {
    SHARED.set_from_settings(Some(cache))
}

/// The cache [`configure_shared`] or `[cache]` installed, if any.
#[must_use]
pub fn shared() -> Option<BoxedCache> {
    SHARED.get(|| None).clone()
}

#[cfg(test)]
tokio::task_local! {
    static TEST_SHARED: Option<BoxedCache>;
}

/// Run `f` with `cache` as this task's shared cache, so a test neither
/// sees nor sets the process-wide one.
#[cfg(test)]
pub(crate) async fn with_test_shared<F: std::future::Future>(
    cache: Option<BoxedCache>,
    f: F,
) -> F::Output {
    TEST_SHARED.scope(cache, f).await
}

/// [`shared`] when every replica sees it: not process-local, and it stores.
pub(crate) fn shared_store() -> Option<BoxedCache> {
    #[cfg(test)]
    if let Ok(c) = TEST_SHARED.try_with(Clone::clone) {
        return c;
    }
    shared().filter(|c| Weakness::of(c.as_ref()).is_none())
}

/// A store's default cache: the shared one, else its own in-process cache.
pub(crate) fn shared_or_local() -> BoxedCache {
    shared_store().unwrap_or_else(|| Arc::new(InMemoryCache::new()))
}

/// What a security check does when its cache fails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnStoreError {
    /// Let the request through and log it (the default).
    #[default]
    Allow,
    /// Refuse it and log it: `429` from a limiter, `503` otherwise.
    Deny,
}

/// A security store that may count per process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SecurityStore {
    AccountLockout,
    LoginThrottle,
    RateLimit,
    HmacNonce,
}

impl SecurityStore {
    const ALL: [Self; 4] = [
        Self::AccountLockout,
        Self::LoginThrottle,
        Self::RateLimit,
        Self::HmacNonce,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::AccountLockout => "account lockout",
            Self::LoginThrottle => "login per-IP and global limits",
            Self::RateLimit => "rate limiter",
            Self::HmacNonce => "HMAC nonce store",
        }
    }
}

/// Why a store's cache does not protect across replicas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Weakness {
    ProcessLocal,
    StoresNothing,
}

impl Weakness {
    pub(crate) fn of(cache: &dyn Cache) -> Option<Self> {
        if cache.stores_nothing() {
            Some(Self::StoresNothing)
        } else if cache.is_process_local() {
            Some(Self::ProcessLocal)
        } else {
            None
        }
    }

    fn bit(self) -> u8 {
        match self {
            Self::ProcessLocal => 1,
            Self::StoresNothing => 2,
        }
    }

    fn all() -> [Self; 2] {
        [Self::ProcessLocal, Self::StoresNothing]
    }
}

/// The one wording every weak store is logged with.
pub(crate) fn weak_store_message(store: SecurityStore, weakness: Weakness) -> String {
    let name = store.name();
    match weakness {
        Weakness::ProcessLocal => format!(
            "{name} counts in this process only, so each replica allows its own attempts; \
             install a shared cache with `[cache] backend = \"redis\"` or \
             `rustango::cache::configure_shared(cache)`"
        ),
        Weakness::StoresNothing => format!(
            "{name} uses a cache that stores nothing (`NullCache`), so it never counts; \
             use a Redis, database or in-memory cache"
        ),
    }
}

static NOTED: [AtomicU8; 4] = [const { AtomicU8::new(0) }; 4];
static WARNED: [AtomicU8; 4] = [const { AtomicU8::new(0) }; 4];
static BOOTED: AtomicBool = AtomicBool::new(false);

fn slot(store: SecurityStore) -> usize {
    store as usize
}

/// Record a weak store for the boot warning; logged now if boot already ran.
#[cfg_attr(
    not(any(feature = "admin", feature = "hmac-auth", feature = "_http_layers")),
    allow(dead_code)
)]
pub(crate) fn note_weak_store(store: SecurityStore, weakness: Weakness) {
    NOTED[slot(store)].fetch_or(weakness.bit(), Ordering::Relaxed);
    if BOOTED.load(Ordering::Relaxed) {
        emit(store, weakness);
    }
}

/// Bit for a store that counts in the shared cache when there is one.
const ON_SHARED: u8 = 4;

/// Record a store that counts in the shared cache, else per process;
/// boot warns if there is none by then.
#[cfg_attr(not(feature = "admin"), allow(dead_code))]
pub(crate) fn note_on_shared(store: SecurityStore) {
    NOTED[slot(store)].fetch_or(ON_SHARED, Ordering::Relaxed);
    if BOOTED.load(Ordering::Relaxed) && shared_store().is_none() {
        note_weak_store(store, Weakness::ProcessLocal);
    }
}

/// [`note_weak_store`] for a store on `cache`, if `cache` is weak.
#[cfg_attr(not(any(feature = "admin", feature = "hmac-auth")), allow(dead_code))]
pub(crate) fn note_cache(store: SecurityStore, cache: &dyn Cache) {
    if let Some(w) = Weakness::of(cache) {
        note_weak_store(store, w);
    }
}

fn emit(store: SecurityStore, weakness: Weakness) {
    let first = WARNED[slot(store)].fetch_or(weakness.bit(), Ordering::Relaxed) & weakness.bit();
    if first == 0 {
        tracing::warn!(
            target: "rustango::security_stores",
            store = store.name(),
            "{}",
            weak_store_message(store, weakness)
        );
    }
}

/// A store whose process-wide default boot checks even if nothing used it
/// yet. The store's own module submits it, so the cache names no store.
#[cfg_attr(not(feature = "admin"), allow(dead_code))]
pub(crate) struct WeakStoreProbe {
    pub(crate) store: SecurityStore,
    pub(crate) weakness: fn() -> Option<Weakness>,
}

inventory::collect!(WeakStoreProbe);

/// Log once each security store that counts per process or stores
/// nothing. Every built-in serve path calls this when it binds; call it
/// yourself, after building the app, if you serve it another way.
pub fn warn_weak_stores() {
    for probe in inventory::iter::<WeakStoreProbe> {
        if let Some(w) = (probe.weakness)() {
            NOTED[slot(probe.store)].fetch_or(w.bit(), Ordering::Relaxed);
        }
    }
    BOOTED.store(true, Ordering::Relaxed);
    let unshared = shared_store().is_none();
    for store in SecurityStore::ALL {
        let mut noted = NOTED[slot(store)].load(Ordering::Relaxed);
        if unshared && noted & ON_SHARED != 0 {
            noted |= Weakness::ProcessLocal.bit();
        }
        for w in Weakness::all() {
            if noted & w.bit() != 0 {
                emit(store, w);
            }
        }
    }
}

/// Install `[cache] backend = "redis"` as the shared cache. The other
/// backends are not shared across replicas, or (`db`) need a pool: install
/// those with [`configure_shared`]. An unreachable Redis is logged and the
/// stores count per process, which the boot warning then names.
#[cfg(all(feature = "config", feature = "manage"))]
pub(crate) async fn install_shared_from_settings(s: &crate::config::CacheSettings) {
    if s.backend.as_deref() != Some("redis") {
        return;
    }
    match super::from_settings_async(s).await {
        Ok(cache) => {
            let _ = configure_shared_from_settings(cache);
        }
        Err(e) => tracing::error!(
            target: "rustango::security_stores",
            error = %e,
            "[cache] redis is unreachable; the security stores count per process"
        ),
    }
}

/// Test caches: one every replica would see, and one that always fails.
#[cfg(test)]
pub(crate) mod testing {
    use std::time::Duration;

    use crate::cache::{Cache, CacheError, InMemoryCache};

    /// An in-memory cache that reports itself shared, like Redis.
    #[derive(Default)]
    pub(crate) struct SharedMemory(InMemoryCache);

    #[async_trait::async_trait]
    impl Cache for SharedMemory {
        async fn get(&self, k: &str) -> Result<Option<String>, CacheError> {
            self.0.get(k).await
        }
        async fn set(&self, k: &str, v: &str, ttl: Option<Duration>) -> Result<(), CacheError> {
            self.0.set(k, v, ttl).await
        }
        async fn delete(&self, k: &str) -> Result<(), CacheError> {
            self.0.delete(k).await
        }
        async fn exists(&self, k: &str) -> Result<bool, CacheError> {
            self.0.exists(k).await
        }
        async fn clear(&self) -> Result<(), CacheError> {
            self.0.clear().await
        }
        async fn touch(&self, k: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
            self.0.touch(k, ttl).await
        }
        async fn incr(&self, k: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
            self.0.incr(k, by, ttl).await
        }
        async fn decr(&self, k: &str, by: i64, ttl: Option<Duration>) -> Result<i64, CacheError> {
            self.0.decr(k, by, ttl).await
        }
        async fn add(&self, k: &str, v: &str, ttl: Option<Duration>) -> Result<bool, CacheError> {
            self.0.add(k, v, ttl).await
        }
    }

    /// A shared cache whose every call fails.
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    pub(crate) struct Down;

    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    fn down<T>() -> Result<T, CacheError> {
        Err(CacheError::Connection("down".into()))
    }

    #[async_trait::async_trait]
    impl Cache for Down {
        async fn get(&self, _: &str) -> Result<Option<String>, CacheError> {
            down()
        }
        async fn set(&self, _: &str, _: &str, _: Option<Duration>) -> Result<(), CacheError> {
            down()
        }
        async fn delete(&self, _: &str) -> Result<(), CacheError> {
            down()
        }
        async fn exists(&self, _: &str) -> Result<bool, CacheError> {
            down()
        }
        async fn clear(&self) -> Result<(), CacheError> {
            down()
        }
        async fn touch(&self, _: &str, _: Option<Duration>) -> Result<bool, CacheError> {
            down()
        }
        async fn incr(&self, _: &str, _: i64, _: Option<Duration>) -> Result<i64, CacheError> {
            down()
        }
        async fn add(&self, _: &str, _: &str, _: Option<Duration>) -> Result<bool, CacheError> {
            down()
        }
    }
}
