//! Values kept in this process, checked against a shared stamp.
//!
//! Some values are slow to build: a decrypted key, a compiled template. A
//! [`StampedCache`] keeps the built value in memory and one small random
//! token, the stamp, in the shared [`Cache`]. Each read compares the stamps;
//! [`StampedCache::invalidate`] writes a new one, so every process builds the
//! value again at its next read.
//!
//! ```no_run
//! # use rustango::{cache::{BoxedCache, StampedCache}, sql::Pool};
//! # use std::{sync::Arc, time::Duration};
//! # struct ApiKey;
//! # async fn decrypt_key(_: &Pool, _: &str) -> Result<Arc<ApiKey>, std::io::Error> { Ok(Arc::new(ApiKey)) }
//! # async fn run(redis: BoxedCache, pool: Pool) -> Result<(), Box<dyn std::error::Error>> {
//! let keys = StampedCache::<Arc<ApiKey>>::new(redis, "api-keys", 500, Duration::from_secs(600));
//! let key = keys.get_or_load("stripe", || decrypt_key(&pool, "stripe")).await?;
//!
//! // After a change, in the same block as the write:
//! keys.invalidate(&pool, "stripe").await?;
//! # let _ = key;
//! # Ok(())
//! # }
//! ```
//!
//! ## Cost
//!
//! A read costs one round trip to the shared cache. On a `DatabaseCache`
//! that is one query, so it pays only when the loader costs more than one
//! read: decrypting or compiling, not one plain row.
//!
//! Callers that miss at the same time each run the loader.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::keyspace::{Area, KeySpace};
use super::{BoxedCache, Cache, CacheError};
use crate::sql::{Pool, PoolRef};

/// A cache of `V` in this process, shared by every handle with the same root
/// cache, tenant, name and type. Cheap to build and to clone, so a request
/// can make its own handle.
///
/// Two `DatabaseCache`s on the same pool and table are the same root. Any
/// other cache is itself only: keep one and clone its `Arc`.
pub struct StampedCache<V> {
    shared: BoxedCache,
    space: KeySpace,
    name: String,
    capacity: usize,
    max_age: Duration,
    local: Arc<Mutex<Local<V>>>,
}

impl<V> Clone for StampedCache<V> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            space: self.space.clone(),
            name: self.name.clone(),
            capacity: self.capacity,
            max_age: self.max_age,
            local: self.local.clone(),
        }
    }
}

impl<V: Clone + Send + Sync + 'static> StampedCache<V> {
    /// A cache for the whole platform. For one tenant use
    /// `CacheScope::stamped`.
    ///
    /// `capacity` is how many values are kept; the one unused for longest goes
    /// first. `max_age` is the longest a value is served when an invalidation
    /// was lost, for example in a crash right after the commit.
    #[must_use]
    pub fn new(
        shared: BoxedCache,
        name: impl Into<String>,
        capacity: usize,
        max_age: Duration,
    ) -> Self {
        Self::in_space(shared, KeySpace::Global, name.into(), capacity, max_age)
    }

    pub(crate) fn in_space(
        shared: BoxedCache,
        space: KeySpace,
        name: String,
        capacity: usize,
        max_age: Duration,
    ) -> Self {
        let local = local_of::<V>(&shared, &space, &name);
        Self {
            shared,
            space,
            name,
            capacity,
            max_age,
            local,
        }
    }

    /// The value of `key`: the one in memory while its stamp is current, else
    /// the result of `loader`, which is then kept.
    ///
    /// Inside an `atomic` block it always runs `loader` and keeps nothing, so
    /// uncommitted data never stays. With the shared cache down it does the
    /// same.
    ///
    /// # Errors
    /// The loader's error; nothing is kept then.
    pub async fn get_or_load<F, Fut, E>(&self, key: &str, loader: F) -> Result<V, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>>,
    {
        if crate::sql::in_any_block() {
            return loader().await;
        }
        // Read before the loader: a change during the load leaves an old stamp.
        let stamp = match self.stamp(key).await {
            Ok(Some(stamp)) => stamp,
            Ok(None) => return loader().await,
            Err(error) => {
                tracing::debug!(
                    target: "rustango::stamped_cache", name = %self.name, %error,
                    "the shared cache failed; loaded without keeping the value"
                );
                return loader().await;
            }
        };
        if let Some(value) = self.local().get(key, &stamp) {
            return Ok(value);
        }
        let until = Instant::now().checked_add(self.max_age);
        let value = loader().await?;
        self.local()
            .put(key, stamp, until, value.clone(), self.capacity);
        Ok(value)
    }

    /// Make every process load `key` again. Inside an `atomic` block on `pool`
    /// the new stamp is written after the commit, and never after a rollback:
    /// before the commit another process could load the old row and keep it.
    ///
    /// # Errors
    /// The shared cache's error. Other processes may then serve the old value
    /// for up to `max_age`. A failure after a commit is logged.
    pub async fn invalidate(&self, pool: &Pool, key: &str) -> Result<(), CacheError> {
        if !crate::sql::in_block(pool) {
            return self.restamp(key).await;
        }
        let (this, key) = (self.clone(), key.to_owned());
        crate::sql::after_commit_on(pool, move || {
            this.local().remove(&key);
            tokio::spawn(async move {
                if let Err(error) = this.restamp(&key).await {
                    tracing::error!(
                        target: "rustango::stamped_cache", name = %this.name, %error,
                        "could not invalidate after the commit; other processes may serve \
                         the old value until max_age"
                    );
                }
            });
        });
        Ok(())
    }

    /// Write a new stamp, and forget this process's value.
    async fn restamp(&self, key: &str) -> Result<(), CacheError> {
        self.local().remove(key);
        self.shared
            .set(&self.stamp_key(key), &new_stamp(), self.stamp_ttl())
            .await
    }

    /// The shared stamp of `key`, made when there is none. Read again after
    /// the `add`, so two processes agree on one; `None`: the cache keeps nothing.
    async fn stamp(&self, key: &str) -> Result<Option<String>, CacheError> {
        let stamp_key = self.stamp_key(key);
        if let Some(stamp) = self.shared.get(&stamp_key).await? {
            return Ok(Some(stamp));
        }
        self.shared
            .add(&stamp_key, &new_stamp(), self.stamp_ttl())
            .await?;
        self.shared.get(&stamp_key).await
    }

    /// The name's length keeps `a` + `b:c` apart from `a:b` + `c`.
    fn stamp_key(&self, key: &str) -> String {
        let rest = format!("{}:{}:{key}", self.name.len(), self.name);
        self.space.key(Area::Stamp, &rest)
    }

    /// An expired stamp only costs one more load, so unused keys go away.
    fn stamp_ttl(&self) -> Option<Duration> {
        Some(
            self.max_age
                .saturating_mul(2)
                .clamp(Duration::from_secs(60), Duration::from_secs(30 * 86_400)),
        )
    }

    fn local(&self) -> std::sync::MutexGuard<'_, Local<V>> {
        self.local.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn new_stamp() -> String {
    uuid::Uuid::new_v4().to_string()
}

struct Entry<V> {
    stamp: String,
    /// `None`: a `max_age` past the clock's range.
    until: Option<Instant>,
    used: u64,
    value: V,
}

impl<V> Entry<V> {
    fn is_old(&self) -> bool {
        self.until.is_some_and(|t| Instant::now() >= t)
    }
}

/// One tenant's values of one cache, least recently used first in `order`.
struct Local<V> {
    entries: HashMap<String, Entry<V>>,
    order: BTreeMap<u64, String>,
    tick: u64,
}

impl<V> Default for Local<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            tick: 0,
        }
    }
}

impl<V: Clone> Local<V> {
    fn get(&mut self, key: &str, stamp: &str) -> Option<V> {
        let e = self.entries.get_mut(key)?;
        if e.stamp != stamp || e.is_old() {
            self.remove(key);
            return None;
        }
        self.tick += 1;
        self.order.remove(&e.used);
        e.used = self.tick;
        self.order.insert(e.used, key.to_owned());
        Some(e.value.clone())
    }

    fn put(&mut self, key: &str, stamp: String, until: Option<Instant>, value: V, capacity: usize) {
        self.remove(key);
        if capacity == 0 {
            return;
        }
        while self.entries.len() >= capacity {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.tick += 1;
        self.order.insert(self.tick, key.to_owned());
        let entry = Entry {
            stamp,
            until,
            used: self.tick,
            value,
        };
        self.entries.insert(key.to_owned(), entry);
    }

    fn remove(&mut self, key: &str) {
        if let Some(e) = self.entries.remove(key) {
            self.order.remove(&e.used);
        }
    }
}

/// The shared cache the stamps are in. Its weak handle keeps the address in
/// [`RootId`] from being reused, and keeps neither a pool nor a cache open.
enum Root {
    Table { pool: PoolRef, table: String },
    Cache(Weak<dyn Cache>),
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum RootId {
    Table { pool: usize, table: String },
    Cache(usize),
}

impl Root {
    fn of(root: &BoxedCache) -> Self {
        // A cache is the same one with and without an observer.
        let root = root.as_observed().unwrap_or(root);
        match root.as_database() {
            // A wrapper reports the database behind it, but has its own keys.
            Some(db) if std::ptr::addr_eq(db, Arc::as_ptr(root)) => Self::Table {
                pool: PoolRef::of(db.pool()),
                table: db.table().to_owned(),
            },
            _ => Self::Cache(Arc::downgrade(root)),
        }
    }

    fn id(&self) -> RootId {
        match self {
            Self::Table { pool, table } => RootId::Table {
                pool: pool.addr(),
                table: table.clone(),
            },
            Self::Cache(cache) => RootId::Cache(cache.as_ptr().cast::<()>() as usize),
        }
    }

    fn is_gone(&self) -> bool {
        match self {
            Self::Table { pool, .. } => pool.is_closed(),
            Self::Cache(cache) => cache.strong_count() == 0,
        }
    }
}

/// Which [`Local`] a handle uses. The tenant is part of it, so no tenant ever
/// reads another one's value.
#[derive(Clone, PartialEq, Eq, Hash)]
struct LocalId {
    root: RootId,
    tenant: Option<String>,
    name: String,
    value: TypeId,
}

struct LocalSlot {
    root: Root,
    /// An `Arc<Mutex<Local<V>>>` of the id's type.
    local: Box<dyn Any + Send>,
    /// No handle uses it and every value is too old: an idle tenant's.
    idle: fn(&dyn Any) -> bool,
}

fn is_idle<V: 'static>(local: &dyn Any) -> bool {
    local
        .downcast_ref::<Arc<Mutex<Local<V>>>>()
        .is_some_and(|l| {
            Arc::strong_count(l) == 1
                && l.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .entries
                    .values()
                    .all(Entry::is_old)
        })
}

static LOCALS: LazyLock<Mutex<HashMap<LocalId, LocalSlot>>> = LazyLock::new(Mutex::default);

fn local_of<V: Send + 'static>(
    root: &BoxedCache,
    space: &KeySpace,
    name: &str,
) -> Arc<Mutex<Local<V>>> {
    let root = Root::of(root);
    let id = LocalId {
        root: root.id(),
        tenant: space.namespace(),
        name: name.to_owned(),
        value: TypeId::of::<V>(),
    };
    let mut locals = LOCALS.lock().unwrap_or_else(PoisonError::into_inner);
    let found = locals
        .get(&id)
        .and_then(|s| s.local.downcast_ref::<Arc<Mutex<Local<V>>>>());
    if let Some(local) = found {
        return local.clone();
    }
    locals.retain(|_, s| !s.root.is_gone() && !(s.idle)(&*s.local));
    let local = Arc::new(Mutex::new(Local::default()));
    let slot = LocalSlot {
        root,
        local: Box::new(local.clone()),
        idle: is_idle::<V>,
    };
    locals.insert(id, slot);
    local
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::InMemoryCache;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

    const AGE: Duration = Duration::from_secs(600);

    fn memory() -> BoxedCache {
        Arc::new(InMemoryCache::new())
    }

    /// Reads `key`, and says how often the loader ran so far.
    async fn read(c: &StampedCache<u32>, key: &str, loads: &AtomicU32) -> u32 {
        let load = || async { Ok::<_, ()>(loads.fetch_add(1, SeqCst) + 1) };
        c.get_or_load(key, load).await.unwrap()
    }

    /// A handle as another process has it: the same shared cache, its own values.
    fn other_process(c: &StampedCache<u32>) -> StampedCache<u32> {
        StampedCache {
            local: Arc::default(),
            ..c.clone()
        }
    }

    #[tokio::test]
    async fn it_loads_once_until_a_new_stamp() {
        let shared = memory();
        let here = StampedCache::<u32>::new(shared.clone(), "c", 10, AGE);
        let there = other_process(&here);
        let loads = AtomicU32::new(0);
        assert_eq!(read(&here, "k", &loads).await, 1);
        // A second handle shares the values.
        let again = StampedCache::<u32>::new(shared, "c", 10, AGE);
        assert_eq!(read(&again, "k", &loads).await, 1);
        assert_eq!(read(&there, "k", &loads).await, 2);
        assert_eq!(read(&there, "k", &loads).await, 2);
        here.restamp("k").await.unwrap();
        assert_eq!(read(&there, "k", &loads).await, 3, "served the old value");
        assert_eq!(read(&here, "k", &loads).await, 4);
    }

    /// A change while the loader runs: the loaded value may be the old one.
    #[tokio::test]
    async fn a_change_during_the_load_is_seen_at_the_next_read() {
        let c = StampedCache::<u32>::new(memory(), "c", 10, AGE);
        let there = other_process(&c);
        let old = c.get_or_load("k", || async {
            there.restamp("k").await.unwrap();
            Ok::<_, ()>(0)
        });
        assert_eq!(old.await, Ok(0));
        assert_eq!(read(&c, "k", &AtomicU32::new(6)).await, 7);
    }

    /// Counts every call to the shared cache.
    #[derive(Default)]
    struct Counted(InMemoryCache, AtomicU32);

    #[async_trait::async_trait]
    impl Cache for Counted {
        async fn get(&self, k: &str) -> Result<Option<String>, CacheError> {
            self.1.fetch_add(1, SeqCst);
            self.0.get(k).await
        }
        async fn set(&self, k: &str, v: &str, t: Option<Duration>) -> Result<(), CacheError> {
            self.1.fetch_add(1, SeqCst);
            self.0.set(k, v, t).await
        }
        async fn delete(&self, k: &str) -> Result<(), CacheError> {
            self.0.delete(k).await
        }
        async fn exists(&self, k: &str) -> Result<bool, CacheError> {
            self.1.fetch_add(1, SeqCst);
            self.0.exists(k).await
        }
        async fn clear(&self) -> Result<(), CacheError> {
            self.0.clear().await
        }
        async fn touch(&self, k: &str, t: Option<Duration>) -> Result<bool, CacheError> {
            self.0.touch(k, t).await
        }
    }

    #[tokio::test]
    async fn a_read_costs_one_round_trip() {
        let shared = Arc::new(Counted::default());
        let c = StampedCache::<u32>::new(shared.clone(), "c", 10, AGE);
        let loads = AtomicU32::new(0);
        read(&c, "k", &loads).await;
        for reload in [false, true] {
            if reload {
                c.local().remove("k");
            }
            let before = shared.1.load(SeqCst);
            read(&c, "k", &loads).await;
            assert_eq!(shared.1.load(SeqCst) - before, 1, "reload: {reload}");
        }
    }

    #[tokio::test]
    async fn an_old_value_is_loaded_again_after_max_age() {
        let c = StampedCache::<u32>::new(memory(), "c", 10, Duration::from_millis(40));
        let loads = AtomicU32::new(0);
        assert_eq!(read(&c, "k", &loads).await, 1);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(read(&c, "k", &loads).await, 2);
    }

    #[tokio::test]
    async fn a_cache_that_is_down_or_empty_keeps_nothing() {
        let down: BoxedCache = Arc::new(crate::cache::shared::testing::Down);
        for shared in [down, Arc::new(crate::cache::NullCache) as BoxedCache] {
            let c = StampedCache::<u32>::new(shared, "c", 10, AGE);
            let loads = AtomicU32::new(0);
            assert_eq!(read(&c, "k", &loads).await, 1);
            assert_eq!(read(&c, "k", &loads).await, 2);
            assert!(c.local().entries.is_empty());
        }
    }

    #[tokio::test]
    async fn the_least_recently_used_value_goes_first() {
        let c = StampedCache::<u32>::new(memory(), "c", 2, AGE);
        let loads = AtomicU32::new(0);
        read(&c, "a", &loads).await;
        read(&c, "b", &loads).await;
        read(&c, "a", &loads).await;
        read(&c, "c", &loads).await;
        assert_eq!(loads.load(SeqCst), 3);
        assert_eq!(read(&c, "a", &loads).await, 1);
        assert_eq!(read(&c, "b", &loads).await, 4);
        let local = c.local();
        assert_eq!((local.entries.len(), local.order.len()), (2, 2));
    }

    /// Same cache, name and key; only the tenant differs.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn tenants_share_neither_values_nor_stamps_nor_capacity() {
        use crate::core::tenant::TenantSlug;
        let root = memory();
        let of = |id, slug| {
            let space = KeySpace::Tenant(TenantSlug::new(id, slug));
            StampedCache::<u32>::in_space(root.clone(), space, "c".into(), 1, AGE)
        };
        // The last one is a deleted tenant's slug, used again.
        let (a, b, a2) = (of(1, "acme"), of(2, "globex"), of(3, "acme"));
        let loads = AtomicU32::new(0);
        assert_eq!(read(&a, "k", &loads).await, 1);
        assert_eq!(read(&b, "k", &loads).await, 2);
        assert_eq!(read(&a2, "k", &loads).await, 3);
        b.restamp("k").await.unwrap();
        assert_eq!(read(&a, "k", &loads).await, 1);
    }

    #[tokio::test]
    async fn names_and_keys_never_share_a_stamp() {
        let root = memory();
        let c = |name| StampedCache::<u32>::new(root.clone(), name, 10, AGE);
        assert_ne!(c("a").stamp_key("b:c"), c("a:b").stamp_key("c"));
    }

    /// A dropped root cache takes its values with it, and an idle tenant's
    /// values go once they are too old.
    #[tokio::test]
    async fn values_nobody_can_read_are_freed() {
        let root = memory();
        for (shared, max_age) in [(memory(), AGE), (root.clone(), Duration::ZERO)] {
            let value = Arc::new(());
            let c = StampedCache::<Arc<()>>::new(shared, "gone", 10, max_age);
            let v = value.clone();
            let _ = c.get_or_load("k", || async { Ok::<_, ()>(v) }).await;
            assert_eq!(Arc::strong_count(&value), 2);
            drop(c);
            let _next = StampedCache::<u32>::new(memory(), "next", 10, AGE);
            assert_eq!(Arc::strong_count(&value), 1);
        }
    }

    #[cfg(feature = "sqlite")]
    async fn sqlite() -> Pool {
        Pool::connect("sqlite::memory:").await.unwrap()
    }

    /// A root cache as each request builds it.
    #[cfg(feature = "sqlite")]
    fn table(pool: &Pool, table: &str) -> BoxedCache {
        Arc::new(crate::cache::DatabaseCache::new(pool.clone(), table))
    }

    /// Whether handles on two root caches use the same values.
    #[cfg(feature = "sqlite")]
    fn share(a: BoxedCache, b: BoxedCache) -> bool {
        let of = |root| StampedCache::<u32>::new(root, "share", 10, AGE).local;
        Arc::ptr_eq(&of(a), &of(b))
    }

    /// One pool and one table are one store, however often the cache is built.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn database_caches_share_values_by_pool_and_table() {
        use crate::cache::ScopedCache;
        let (pool, other) = (sqlite().await, sqlite().await);
        assert!(share(table(&pool, "a"), table(&pool.clone(), "a")));
        assert!(!share(table(&pool, "a"), table(&other, "a")), "two pools");
        assert!(!share(table(&pool, "a"), table(&pool, "b")), "two tables");
        let tenant = |name| ScopedCache::new(table(&pool, "a"), name).boxed();
        assert!(!share(tenant("acme"), tenant("globex")), "two namespaces");
        assert!(!share(tenant("acme"), table(&pool, "a")), "bare and scoped");
    }

    /// A pool that is closed or dropped takes its values with it.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn values_of_a_gone_pool_are_freed() {
        for close in [true, false] {
            let pool = sqlite().await;
            let value = Arc::new(());
            let c = StampedCache::<Arc<()>>::new(table(&pool, "a"), "gone-db", 10, AGE);
            let until = Instant::now().checked_add(AGE);
            c.local().put("k", new_stamp(), until, value.clone(), 10);
            drop(c);
            let _next = StampedCache::<u32>::new(memory(), "next", 10, AGE);
            assert_eq!(Arc::strong_count(&value), 2, "freed with the pool open");
            let kept = close.then(|| pool.clone());
            if close {
                pool.close().await;
            }
            drop(pool);
            let _next = StampedCache::<u32>::new(memory(), "next", 10, AGE);
            assert_eq!(Arc::strong_count(&value), 1, "close: {close}");
            drop(kept);
        }
    }

    /// A slot keeps its pool's address taken, so no new pool gets its values.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_new_pool_never_takes_the_identity_of_an_old_one() {
        let pool = sqlite().await;
        let old = Root::of(&table(&pool, "a"));
        let id = old.id();
        pool.close().await;
        drop(pool);
        assert!(old.is_gone());
        for _ in 0..200 {
            let next = sqlite().await;
            assert!(Root::of(&table(&next, "a")).id() != id, "address reused");
            next.close().await;
        }
    }
}
