//! Pluggable JTI (JWT ID) revocation / single-use store.
//!
//! A `JtiStore` records which JWT ids are spent: revoked at logout, or
//! consumed by a single-use impersonation handoff. A request carrying
//! a spent `jti` must be rejected, or the token can be replayed until
//! it expires.
//!
//! Anything the store forgets becomes valid again. A restart or an
//! eviction can drop an entry. A store that is not shared never sees
//! the other processes. In both cases a revoked `jti` still works
//! until its `exp`. Use a shared, durable store once you run more
//! than one instance.
//!
//! - `tenancy::DbJtiStore` — a registry table, the default for the
//!   JWT routers and the impersonation handoff.
//! - [`CacheJtiStore`] — the shared cache (Redis), for replicas that
//!   share a cache but should not write the registry database on each
//!   refresh. Entries live until the token's `exp`, so an evicting or
//!   restarted cache forgets them: use Redis with persistence and no
//!   eviction of these keys, else `DbJtiStore`.
//! - [`InMemoryJtiStore`] — process-local map, an explicit opt-in.
//!   Good for one instance, dev and tests.
//!   `mark_used` pops expired entries off an expiry heap, so memory
//!   stays bounded with no sweeper and no full-map scan.
//! - Anything else — implement [`JtiStore`] over another shared store.
//!
//! [`CacheJtiStore`]: crate::auth::jti_store::CacheJtiStore
//! [`InMemoryJtiStore`]: crate::auth::jti_store::InMemoryJtiStore
//! [`JtiStore`]: crate::auth::jti_store::JtiStore

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// Future returned by the [`JtiStore`] methods.
///
/// Boxed because consumers hold the store as `Arc<dyn JtiStore>`, and
/// `async fn` in a trait is not dyn-compatible. Written by hand rather
/// than with `#[async_trait]` so this ungated module still builds when
/// the optional `async-trait` dependency is off.
pub type JtiFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A [`JtiStore`] that could not answer (an outage, a timeout, a full
/// store). The framework refuses the token: an error never reads as "not spent".
#[derive(Debug, thiserror::Error)]
#[error("JTI store failed: {source}")]
pub struct JtiStoreError {
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl JtiStoreError {
    /// Wrap the backend's error, or a message.
    pub fn new(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self {
            source: source.into(),
        }
    }
}

/// The answer to act on: `closed` when the store failed, logged.
#[cfg(feature = "tenancy")]
pub(crate) fn or_closed(answer: Result<bool, JtiStoreError>, closed: bool) -> bool {
    answer.unwrap_or_else(|e| {
        tracing::error!(target: "rustango::jti_store", error = %e, "refusing the token");
        closed
    })
}

/// A store that answers nothing, as while its database is down.
#[cfg(all(test, feature = "tenancy", feature = "sqlite"))]
pub(crate) struct DownStore;

#[cfg(all(test, feature = "tenancy", feature = "sqlite"))]
impl JtiStore for DownStore {
    fn is_used<'a>(&'a self, _: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async { Err(JtiStoreError::new("connection refused")) })
    }
    fn mark_used<'a>(&'a self, _: &'a str, _: i64) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async { Err(JtiStoreError::new("connection refused")) })
    }
}

/// Storage backend for "this JTI is no longer valid" lookups.
///
/// Implementations MUST make `mark_used` atomic: for one `jti`, exactly
/// one concurrent caller may see `true` and every other must see
/// `false`. Otherwise two requests can spend the same single-use token.
///
/// The methods return futures so a durable store can `await` its write.
/// Revoking is the one operation you want to be immediate everywhere; a
/// store that buffers writes keeps accepting a revoked `jti` on other
/// instances until it catches up.
///
/// A synchronous implementation just wraps the body:
///
/// ```ignore
/// impl JtiStore for MyStore {
///     fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
///         Box::pin(async move { Ok(self.map.lock().unwrap().contains_key(jti)) })
///     }
///     fn mark_used<'a>(&'a self, jti: &'a str, exp_unix: i64) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
///         Box::pin(async move { /* … */ Ok(true) })
///     }
/// }
/// ```
///
/// …and a durable one is a single query:
///
/// ```ignore
/// fn mark_used<'a>(&'a self, jti: &'a str, exp_unix: i64) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
///     Box::pin(async move {
///         // One atomic round trip. Not `rows_affected == 1`: a MySQL
///         // skip also reports 1 row, so a replay would pass.
///         rustango::sql::insert_or_ignore(&insert, &pool).await.map_err(JtiStoreError::new)
///     })
/// }
/// ```
pub trait JtiStore: Send + Sync {
    /// Returns `true` if `jti` has previously been marked used /
    /// blacklisted. Read-only; never mutates the store. `Err` when the
    /// store cannot answer: the token is refused.
    fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>>;

    /// Atomically check and record. Returns `true` when the caller is
    /// the first to use this `jti`, `false` when it was already there
    /// (a replay — reject the request).
    ///
    /// `exp_unix` is the JWT's `exp` claim (unix seconds). Stores MAY
    /// use it to prune entries.
    ///
    /// Write it as one conditional write
    /// ([`insert_or_ignore`](crate::sql::insert_or_ignore), Redis `SET NX`),
    /// never a read then a write.
    /// `Err` when nothing could be recorded, a full store included.
    fn mark_used<'a>(
        &'a self,
        jti: &'a str,
        exp_unix: i64,
    ) -> JtiFuture<'a, Result<bool, JtiStoreError>>;

    /// `true` if any of `jtis` is used. The default asks [`Self::is_used`]
    /// for each; a durable store answers in one round trip.
    fn any_used<'a>(&'a self, jtis: &'a [&'a str]) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move {
            for jti in jtis {
                if self.is_used(jti).await? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    /// Rough count of tracked JTIs, for dashboards and tests. Not on
    /// the hot path.
    ///
    /// Returns `None` when the store cannot count cheaply, which is
    /// also the default, so an implementation may ignore this method.
    fn approx_size(&self) -> JtiFuture<'_, Option<usize>> {
        Box::pin(async { None })
    }

    /// `true` when revocations live in this process only; other
    /// replicas keep accepting a revoked token.
    fn is_process_local(&self) -> bool {
        false
    }
}

impl crate::weak_store::Backing for dyn JtiStore + '_ {
    fn weakness(&self) -> Option<crate::weak_store::Weakness> {
        self.is_process_local()
            .then_some(crate::weak_store::Weakness::ProcessLocal)
    }
}

/// Panic on the prod tier when `store` keeps revocations in one process;
/// `who` names the entry point. Every path that takes a store calls this.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
pub(crate) fn require_shared_store(store: &dyn JtiStore, who: &str) {
    if let Err(e) = crate::weak_store::require_shared(
        crate::weak_store::SecurityStore::JtiStore,
        store,
        &crate::env::Tier::current(),
    ) {
        panic!("{who}: {e}");
    }
}

/// In-process JTI store, for one process only. Its entries are lost on
/// restart and not shared with other processes, so a revoked `jti` can
/// still be replayed there.
///
/// Holds at most [`Self::with_capacity`] live entries (default
/// [`JTI_STORE_CAPACITY`]). When full, `mark_used` fails closed: it
/// returns `Err`, so a refresh or handoff is refused and a revocation
/// reports an error.
pub struct InMemoryJtiStore {
    inner: Mutex<JtiMap>,
    capacity: usize,
}

/// How long a spent id outlives its `exp`, so a replica whose clock runs
/// behind still sees it.
#[cfg(any(feature = "cache", feature = "tenancy"))]
pub(crate) const SKEW_MARGIN_SECS: i64 = 300;

/// Default [`InMemoryJtiStore::with_capacity`]: about 100 MB of entries.
pub const JTI_STORE_CAPACITY: usize = 1_000_000;

/// `jti -> exp` plus a min-heap on `exp`, so a prune pops only the
/// expired entries instead of scanning the whole map (#2514).
#[derive(Default)]
struct JtiMap {
    map: HashMap<Arc<str>, i64>,
    expiry: BinaryHeap<Reverse<(i64, Arc<str>)>>,
}

impl JtiMap {
    fn prune(&mut self, now: i64) {
        while let Some(Reverse((exp, _))) = self.expiry.peek() {
            if *exp > now {
                break;
            }
            let Some(Reverse((exp, jti))) = self.expiry.pop() else {
                break;
            };
            // Only drop the entry this heap node was pushed for.
            if self.map.get(&jti) == Some(&exp) {
                self.map.remove(&jti);
            }
        }
    }

    fn insert(&mut self, jti: &str, exp: i64) {
        let key: Arc<str> = Arc::from(jti);
        self.map.insert(Arc::clone(&key), exp);
        self.expiry.push(Reverse((exp, key)));
    }
}

impl InMemoryJtiStore {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(JTI_STORE_CAPACITY)
    }

    /// A store that holds at most `capacity` unexpired entries.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(JtiMap::default()),
            capacity,
        }
    }

    /// Test-only entry count.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .len()
    }
}

impl Default for InMemoryJtiStore {
    fn default() -> Self {
        Self::new()
    }
}

impl JtiStore for InMemoryJtiStore {
    fn is_process_local(&self) -> bool {
        true
    }

    // Bodies await nothing, so the `std::sync::Mutex` guard never
    // crosses a suspend point.
    fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Ok(inner.map.contains_key(jti))
        })
    }

    fn mark_used<'a>(
        &'a self,
        jti: &'a str,
        exp_unix: i64,
    ) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.prune(chrono::Utc::now().timestamp());
            if inner.map.contains_key(jti) {
                return Ok(false);
            }
            if inner.map.len() >= self.capacity {
                warn_full(self.capacity);
                return Err(JtiStoreError::new("InMemoryJtiStore is full"));
            }
            inner.insert(jti, exp_unix);
            Ok(true)
        })
    }

    fn approx_size(&self) -> JtiFuture<'_, Option<usize>> {
        Box::pin(async move {
            Some(
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map
                    .len(),
            )
        })
    }
}

#[cfg(feature = "cache")]
pub use cache_store::{CacheJtiStore, UnfitJtiCache};

#[cfg(feature = "cache")]
mod cache_store {
    use super::{JtiFuture, JtiStore, JtiStoreError, SKEW_MARGIN_SECS};
    use crate::cache::keyspace::{Area, KeySpace};
    use crate::cache::BoxedCache;

    /// Why [`CacheJtiStore`] refused a cache.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
    #[non_exhaustive]
    pub enum UnfitJtiCache {
        /// In this process only: other replicas miss a spent id, and an
        /// evicted one redeems again.
        #[error("the cache is process-local; spent token ids need one every replica shares")]
        ProcessLocal,
        /// It keeps nothing, so every replay would pass.
        #[error("the cache stores nothing")]
        StoresNothing,
    }

    /// [`JtiStore`] on a cache every replica shares, such as Redis: one
    /// atomic `add` per spent id, kept until the token's `exp`.
    ///
    /// [`Self::new`] keys ids globally; `Self::in_scope` keys them under a
    /// tenant, so the tenant's purge drops them too. A process-local cache
    /// is refused: it evicts, and an evicted id is a token that redeems again.
    /// Redis must not evict these keys either (`maxmemory-policy noeviction`
    /// or `volatile-*` with room).
    #[derive(Clone)]
    pub struct CacheJtiStore {
        cache: BoxedCache,
        space: KeySpace,
    }

    impl CacheJtiStore {
        /// A store on `cache`, keyed `~jti:<id>`, out of reach of app keys.
        ///
        /// # Errors
        /// [`UnfitJtiCache`] for a process-local cache or one that stores nothing.
        pub fn new(cache: BoxedCache) -> Result<Self, UnfitJtiCache> {
            Self::checked(cache, KeySpace::Global)
        }

        /// A store on the cache installed with `cache::configure_shared`;
        /// `None` without one, or when it is process-local or stores nothing.
        #[must_use]
        pub fn shared() -> Option<Self> {
            Self::new(crate::cache::shared_store()?).ok()
        }

        /// A store on `scope`'s cache, keyed under its tenant so the
        /// tenant's `purge()` drops the ids; global for a global scope.
        ///
        /// # Errors
        /// As [`Self::new`].
        #[cfg(feature = "tenancy")]
        pub fn in_scope(scope: &crate::cache::CacheScope) -> Result<Self, UnfitJtiCache> {
            let (cache, space) = scope.parts();
            Self::checked(cache, space)
        }

        fn checked(cache: BoxedCache, space: KeySpace) -> Result<Self, UnfitJtiCache> {
            match crate::cache::Weakness::of(cache.as_ref()) {
                None => Ok(Self {
                    cache: crate::cache::unobserved(cache),
                    space,
                }),
                Some(crate::cache::Weakness::ProcessLocal) => Err(UnfitJtiCache::ProcessLocal),
                Some(crate::cache::Weakness::StoresNothing) => Err(UnfitJtiCache::StoresNothing),
            }
        }

        /// A store on any cache, for unit tests on `InMemoryCache`.
        #[cfg(test)]
        pub(crate) fn unchecked(cache: BoxedCache, space: KeySpace) -> Self {
            Self { cache, space }
        }

        fn key(&self, jti: &str) -> String {
            self.space.key(Area::Jti, jti)
        }
    }

    impl JtiStore for CacheJtiStore {
        fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
            Box::pin(async move {
                let found = self.cache.get(&self.key(jti)).await;
                Ok(found.map_err(JtiStoreError::new)?.is_some())
            })
        }

        // One `MGET` on Redis for a token id and its family.
        fn any_used<'a>(
            &'a self,
            jtis: &'a [&'a str],
        ) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
            Box::pin(async move {
                if jtis.is_empty() {
                    return Ok(false);
                }
                let keys: Vec<String> = jtis.iter().map(|j| self.key(j)).collect();
                let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
                let found = self.cache.get_many(&refs).await;
                Ok(!found.map_err(JtiStoreError::new)?.is_empty())
            })
        }

        fn mark_used<'a>(
            &'a self,
            jti: &'a str,
            exp_unix: i64,
        ) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
            Box::pin(async move {
                let now = crate::core::clock::unix_now_i64().map_err(JtiStoreError::new)?;
                let left = exp_unix.saturating_sub(now).max(0);
                let ttl = u64::try_from(left.saturating_add(SKEW_MARGIN_SECS)).unwrap_or(u64::MAX);
                self.cache
                    .add(
                        &self.key(jti),
                        &exp_unix.to_string(),
                        Some(std::time::Duration::from_secs(ttl)),
                    )
                    .await
                    .map_err(JtiStoreError::new)
            })
        }

        fn is_process_local(&self) -> bool {
            self.cache.is_process_local()
        }
    }
}

/// Once per process: a full store refuses every new entry until some expire.
fn warn_full(capacity: usize) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            target: "rustango::jti_store",
            capacity,
            "InMemoryJtiStore is full; refreshes and revocations fail until entries expire"
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full store refuses new entries, and takes them again once some expire.
    #[tokio::test]
    async fn a_full_store_fails_closed() {
        let store = InMemoryJtiStore::with_capacity(2);
        let now = chrono::Utc::now().timestamp();
        assert!(store.mark_used("short", now + 1).await.unwrap());
        assert!(store.mark_used("long", now + 3600).await.unwrap());
        assert!(
            store.mark_used("third", now + 3600).await.is_err(),
            "over capacity"
        );
        assert!(
            !store.is_used("third").await.unwrap(),
            "a refused entry is not recorded"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        assert!(
            store.mark_used("third", now + 3600).await.unwrap(),
            "room after expiry"
        );
    }

    /// Two stores on one cache are one store: an id is spent once across
    /// them, concurrently too, and each tenant has its own ids.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn the_cache_store_is_single_use_and_per_tenant() {
        use crate::cache::keyspace::KeySpace;
        use crate::cache::{BoxedCache, CacheScope, InMemoryCache};
        use crate::core::tenant::TenantSlug;
        let root: BoxedCache = Arc::new(InMemoryCache::new());
        let exp = chrono::Utc::now().timestamp() + 60;
        let global = || CacheJtiStore::unchecked(root.clone(), KeySpace::Global);
        let (a, b) = (global(), global());
        assert!(!a.is_used("t1").await.unwrap());
        assert!(a.mark_used("t1", exp).await.unwrap());
        assert!(
            !b.mark_used("t1", exp).await.unwrap(),
            "a replay on the other"
        );
        assert!(b.is_used("t1").await.unwrap());
        assert!(b.any_used(&["x", "t1"]).await.unwrap());
        assert!(!b.any_used(&["x", "y"]).await.unwrap());
        let (x, y) = tokio::join!(a.mark_used("race", exp), b.mark_used("race", exp));
        assert!(x.unwrap() ^ y.unwrap(), "exactly one wins");
        // App keys never reach a spent id.
        assert!(root.exists("~jti:t1").await.unwrap());
        root.delete("jti:t1").await.unwrap();
        assert!(a.is_used("t1").await.unwrap());

        let scoped = |s: &CacheScope| {
            let (cache, space) = s.parts();
            CacheJtiStore::unchecked(cache, space)
        };
        let acme = CacheScope::for_tenant(root.clone(), &TenantSlug::new(1, "acme"));
        let globex = CacheScope::for_tenant(root.clone(), &TenantSlug::new(2, "globex"));
        assert!(
            !scoped(&acme).is_used("t1").await.unwrap(),
            "not the global id"
        );
        assert!(scoped(&acme).mark_used("t2", exp).await.unwrap());
        assert!(!scoped(&acme).mark_used("t2", exp).await.unwrap());
        assert!(!scoped(&globex).is_used("t2").await.unwrap());
        assert!(scoped(&globex).mark_used("t2", exp).await.unwrap());
        assert!(root.exists("tenant:#org:1:acme:jti:t2").await.unwrap());
        // A tenant's purge drops its ids only.
        acme.purge().await.unwrap();
        assert!(!scoped(&acme).is_used("t2").await.unwrap());
        assert!(scoped(&globex).is_used("t2").await.unwrap());
        assert!(a.is_used("t1").await.unwrap());
        // A process-local scope is refused, as is a bare in-process cache.
        assert_eq!(
            CacheJtiStore::in_scope(&acme).err(),
            Some(UnfitJtiCache::ProcessLocal)
        );
    }

    /// An evicting in-process cache or one that keeps nothing is refused up
    /// front; an expired token's id is still kept for the skew margin.
    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn the_cache_store_refuses_unfit_caches_and_keeps_expired_ids() {
        use crate::cache::keyspace::KeySpace;
        use crate::cache::{BoxedCache, InMemoryCache, NullCache};
        let root: BoxedCache = Arc::new(InMemoryCache::new());
        assert_eq!(
            CacheJtiStore::new(root.clone()).err(),
            Some(UnfitJtiCache::ProcessLocal)
        );
        assert_eq!(
            CacheJtiStore::new(Arc::new(NullCache) as BoxedCache).err(),
            Some(UnfitJtiCache::StoresNothing)
        );
        let store = CacheJtiStore::unchecked(root, KeySpace::Global);
        let now = chrono::Utc::now().timestamp();
        assert!(store.mark_used("old", now - 10_000).await.unwrap());
        assert!(store.is_used("old").await.unwrap());
    }

    #[tokio::test]
    async fn fresh_jti_is_not_used() {
        let store = InMemoryJtiStore::new();
        assert!(!store.is_used("token-1").await.unwrap());
    }

    #[tokio::test]
    async fn first_mark_used_returns_true() {
        let store = InMemoryJtiStore::new();
        let exp = chrono::Utc::now().timestamp() + 60;
        assert!(store.mark_used("token-1", exp).await.unwrap());
        assert!(store.is_used("token-1").await.unwrap());
    }

    #[tokio::test]
    async fn second_mark_used_returns_false_single_use_guarantee() {
        let store = InMemoryJtiStore::new();
        let exp = chrono::Utc::now().timestamp() + 60;
        assert!(store.mark_used("token-1", exp).await.unwrap());
        assert!(
            !store.mark_used("token-1", exp).await.unwrap(),
            "second use must return false to preserve single-use guard"
        );
    }

    #[tokio::test]
    async fn distinct_jtis_dont_collide() {
        let store = InMemoryJtiStore::new();
        let exp = chrono::Utc::now().timestamp() + 60;
        assert!(store.mark_used("token-a", exp).await.unwrap());
        assert!(store.mark_used("token-b", exp).await.unwrap());
        assert!(store.is_used("token-a").await.unwrap());
        assert!(store.is_used("token-b").await.unwrap());
        assert!(!store.is_used("token-c").await.unwrap());
    }

    #[tokio::test]
    async fn expired_entries_are_pruned_on_next_mark() {
        let store = InMemoryJtiStore::new();
        let already_expired = chrono::Utc::now().timestamp() - 60;
        // Insert the expired entry through the lock: `mark_used`
        // would prune it right away.
        store.inner.lock().unwrap().insert("stale", already_expired);
        assert_eq!(store.len(), 1);
        let fresh_exp = chrono::Utc::now().timestamp() + 60;
        assert!(store.mark_used("fresh", fresh_exp).await.unwrap());
        // `mark_used` pruned `stale`, so only `fresh` is left.
        assert_eq!(store.len(), 1);
        assert!(!store.is_used("stale").await.unwrap());
        assert!(store.is_used("fresh").await.unwrap());
    }

    /// A stale heap node for a re-used jti must not drop the live entry.
    #[test]
    fn prune_pops_only_expired_and_keeps_reinserted_jti() {
        let mut m = JtiMap::default();
        m.insert("a", 10);
        m.insert("b", 100);
        m.prune(50);
        assert!(!m.map.contains_key("a"));
        assert!(m.map.contains_key("b"));
        // Heap node for `b` stays; nothing else was scanned.
        assert_eq!(m.expiry.len(), 1);
        m.insert("a", 200);
        m.insert("c", 20);
        m.map.insert(Arc::from("c"), 300); // live exp moved past the old node
        m.prune(150);
        assert!(m.map.contains_key("a"));
        assert!(
            m.map.contains_key("c"),
            "stale heap node removed a live entry"
        );
        assert!(!m.map.contains_key("b"));
    }

    #[test]
    fn only_the_in_memory_store_is_process_local() {
        struct Shared;
        impl JtiStore for Shared {
            fn is_used<'a>(&'a self, _: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
                Box::pin(async { Ok(false) })
            }
            fn mark_used<'a>(
                &'a self,
                _: &'a str,
                _: i64,
            ) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
                Box::pin(async { Ok(true) })
            }
        }
        assert!(InMemoryJtiStore::new().is_process_local());
        assert!(!Shared.is_process_local());
    }

    #[tokio::test]
    async fn trait_object_is_usable() {
        // `Arc<dyn JtiStore>` is the shape every consumer takes, and
        // the reason the trait returns boxed futures.
        let store: std::sync::Arc<dyn JtiStore> = std::sync::Arc::new(InMemoryJtiStore::new());
        let exp = chrono::Utc::now().timestamp() + 60;
        assert!(store.mark_used("via-dyn", exp).await.unwrap());
        assert!(store.is_used("via-dyn").await.unwrap());
    }

    /// A store that awaits between the check and the record, like a
    /// database-backed one. `mark_used` must stay single-use under
    /// concurrency.
    #[tokio::test]
    async fn awaiting_store_keeps_the_single_use_guarantee() {
        struct AwaitingStore(Mutex<HashMap<String, i64>>);
        impl JtiStore for AwaitingStore {
            fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    Ok(self.0.lock().unwrap().contains_key(jti))
                })
            }
            fn mark_used<'a>(
                &'a self,
                jti: &'a str,
                exp_unix: i64,
            ) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    // Single conditional write, holding the lock across the
                    // check and the insert.
                    let mut map = self.0.lock().unwrap();
                    if map.contains_key(jti) {
                        return Ok(false);
                    }
                    map.insert(jti.to_owned(), exp_unix);
                    Ok(true)
                })
            }
        }

        let store: std::sync::Arc<dyn JtiStore> =
            std::sync::Arc::new(AwaitingStore(Mutex::new(HashMap::new())));
        let exp = chrono::Utc::now().timestamp() + 60;

        // Two concurrent claims on the same jti: exactly one must win.
        let (a, b) = tokio::join!(store.mark_used("race", exp), store.mark_used("race", exp));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a ^ b, "exactly one concurrent mark_used must succeed");
        assert!(store.is_used("race").await.unwrap());
    }
}
