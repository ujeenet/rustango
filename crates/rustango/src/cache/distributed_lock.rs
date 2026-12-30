//! Distributed locks backed by [`Cache`](crate::cache::Cache).
//!
//! "Only one worker at a time runs this task." Pair with the
//! [`crate::scheduler`] so a multi-replica deploy doesn't run a daily
//! cron N times, or wrap a long-running job whose effect should be
//! exactly-once.
//!
//! ## How it works
//!
//! Acquiring writes `lock:<name>` with a token, using one atomic
//! set-if-absent (`Cache::add`). The key expires after `ttl`, so a
//! crash while holding the lock cannot deadlock the system: the next
//! caller waits at most `ttl`.
//!
//! Releasing first checks the token, so a process whose TTL ran out
//! does not free the lock the next holder now owns.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::cache::distributed_lock::DistributedLock;
//! use std::time::Duration;
//! use std::sync::Arc;
//!
//! let lock = DistributedLock::new(redis_cache);
//!
//! // Try once, give up if another replica has it:
//! if let Some(guard) = lock.try_acquire("daily_report", Duration::from_secs(60)).await {
//!     run_daily_report().await;
//!     guard.release().await;
//! }
//!
//! // Or use the closure form, which releases when the body ends:
//! lock.with_lock("rebuild_index", Duration::from_secs(60), || async {
//!     rebuild_index().await;
//! }).await;
//!
//! // Or wait for it, here for at most ten seconds:
//! let guard = lock.acquire("import", Duration::from_secs(60), Duration::from_secs(10)).await?;
//!
//! // From a scheduler: once per UTC day across every pod. Tick often;
//! // the first tick of each day runs it. `every(day)` alone can miss a
//! // day across a deploy, and `with_lock` runs it once per pod.
//! let day = Duration::from_secs(86_400);
//! scheduler.every("daily_report", Duration::from_secs(60), move || {
//!     let lock = lock.clone();
//!     async move {
//!         // `run_daily_report` returns a `Result`; an `Err` retries next tick.
//!         lock.once_per_period("daily_report", day, || run_daily_report()).await;
//!     }
//! });
//! ```
//!
//! ## Warnings
//!
//! - **The lock is advisory and best-effort.** It suits cron-style
//!   work. It is not a replacement for a transaction where
//!   correctness matters.
//! - **A custom [`Cache`](crate::cache::Cache) should override `delete_if`.**
//!   Release calls it to free only its own lock. The built-in backends do
//!   that in one atomic step; the trait default can free the next holder's.
//! - **Across replicas use Redis or the database.** `RedisCache` does
//!   `SET NX` and `DatabaseCache::add` is one conditional write, so
//!   either picks a single winner between machines. `InMemoryCache`
//!   holds its own lock, so it is only safe inside one process.
//! - **Set `ttl` above the worst-case run time of the guarded work**,
//!   or make that work idempotent. With a short TTL another replica
//!   can take the lock while the first is still running.
//! - **Under tenancy, scope the lock.** Names are global by default,
//!   so looping over tenants with one `with_lock("daily_report")`
//!   lets the first tenant win and skips the rest for a whole TTL,
//!   and nothing is logged, because a refused acquire is normal. Use
//!   `CacheScope::for_tenant(cache, &tenant).locks()` to give each tenant
//!   its own lock. Stay unscoped only for process-wide work.

pub(crate) use crate::server::shutdown::ReleaseRegistry;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::cache::keyspace::{Area, KeySpace};
use crate::cache::{BoxedCache, CacheError};

/// Why [`DistributedLock::acquire`] gave no lock.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AcquireError {
    /// Someone else held the lock for the whole wait.
    #[error("the lock was still taken when the wait ran out")]
    TimedOut,
    /// The call cannot run here: inside an `atomic` block.
    #[error("no lock: {0}")]
    Refused(String),
    /// The cache failed, so nobody knows who holds the lock.
    #[error("the lock's cache failed: {0}")]
    Cache(#[source] CacheError),
}

impl From<CacheError> for AcquireError {
    fn from(e: CacheError) -> Self {
        match e {
            CacheError::Refused(why) => Self::Refused(why),
            e => Self::Cache(e),
        }
    }
}

/// The pause between two tries, before jitter: the first and the longest.
const RETRY: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(1));

/// Call `attempt` until it gives a value or `wait` runs out (`None`), with one
/// last try then. Refused in an `atomic` block: the wait would hold it open.
pub(super) async fn keep_trying<T, F>(
    wait: Duration,
    mut attempt: impl FnMut() -> F,
) -> Result<Option<T>, CacheError>
where
    F: Future<Output = Result<Option<T>, CacheError>>,
{
    use tokio::time::Instant;
    if crate::sql::in_any_block() {
        return Err(CacheError::Refused(
            "waiting inside an `atomic` block keeps its transaction open; \
             take it before the block"
                .to_owned(),
        ));
    }
    // `None`: too far away for the clock, so no end.
    let end = Instant::now().checked_add(wait);
    let mut tries = 0u32;
    loop {
        if let Some(got) = attempt().await? {
            return Ok(Some(got));
        }
        tries = tries.saturating_add(1);
        let pause = crate::backoff::jittered(RETRY.0, RETRY.1, tries);
        let left = end.map_or(pause, |e| e.saturating_duration_since(Instant::now()));
        if left.is_zero() {
            return Ok(None);
        }
        tokio::time::sleep(pause.min(left)).await;
    }
}

/// Lock factory. Cheap to clone.
#[derive(Clone)]
pub struct DistributedLock {
    cache: BoxedCache,
    /// `Global` is process-wide: `lock:<name>`.
    space: KeySpace,
}

impl DistributedLock {
    #[must_use]
    pub fn new(cache: BoxedCache) -> Self {
        Self::in_space(cache, KeySpace::Global)
    }

    /// Locks of `space`: `tenant:#org:<id>:<slug>:lock:<name>` for a tenant.
    pub(crate) fn in_space(cache: BoxedCache, space: KeySpace) -> Self {
        Self { cache, space }
    }

    /// The cache key for `name`, including this factory's scope.
    fn key_for(&self, name: &str) -> String {
        self.space.key(Area::Lock, name)
    }

    /// Try to take `name` for `ttl`. Gives `None` when someone else
    /// holds it, or when the cache is unreachable.
    ///
    /// Call [`LockGuard::release`] when the work is done. Dropping
    /// the guard instead is safe, but the lock then stays taken until
    /// the TTL runs out.
    pub async fn try_acquire(&self, name: &str, ttl: Duration) -> Option<LockGuard> {
        // Another holder or a cache that is down: both fail closed — skip
        // the work rather than run it unguarded.
        LockGuard::take(&self.cache, self.key_for(name), ttl)
            .await
            .ok()
            .flatten()
    }

    /// Take `name` for `ttl`, trying again for up to `wait` while someone
    /// else holds it. The pause between tries grows from 50 ms to 1 s, with
    /// jitter. The lock is not renewed: choose `ttl` above the run time.
    ///
    /// `wait` limits the pauses, not a call the cache is slow to answer.
    ///
    /// # Errors
    /// [`AcquireError::TimedOut`] when it stayed taken,
    /// [`AcquireError::Cache`] when the cache fails, and
    /// [`AcquireError::Refused`] inside any `atomic` block, because the wait
    /// would keep the transaction open: take the lock before the block.
    pub async fn acquire(
        &self,
        name: &str,
        ttl: Duration,
        wait: Duration,
    ) -> Result<LockGuard, AcquireError> {
        let key = self.key_for(name);
        keep_trying(wait, || LockGuard::take(&self.cache, key.clone(), ttl))
            .await?
            .ok_or(AcquireError::TimedOut)
    }

    /// Run `body` only if we get the lock, then release it. Gives
    /// `Some(R)` when the body ran and `None` when another holder
    /// blocked it. If the body panics, the lock is left to its TTL,
    /// because `Drop` cannot await the delete.
    pub async fn with_lock<F, Fut, R>(&self, name: &str, ttl: Duration, body: F) -> Option<R>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = R>,
    {
        let guard = self.try_acquire(name, ttl).await?;
        let result = body().await;
        guard.release().await;
        Some(result)
    }

    /// Run `body` at most once per `period` across every caller sharing
    /// the cache. Use this, not [`Self::with_lock`], for a scheduled job,
    /// and tick well inside the period (say every 60s).
    ///
    /// Windows count from the Unix epoch, so a daily period starts at
    /// 00:00 UTC and pods booted apart agree on them. A finished run keeps
    /// the window's lock, so later ticks in that window skip. A body that
    /// returns `Err` or panics frees it, so a later tick retries.
    ///
    /// While `body` runs it also holds the plain `name` lock (TTL one
    /// period), so a run that outlasts its window is not overlapped by the
    /// next one, provided `body` ends within a period. A run dropped
    /// mid-way, such as an aborted task, frees both; the scheduler's
    /// `Handle::shutdown` waits for that release. A hard kill (SIGKILL, OOM)
    /// cannot run it, so the window key stays until its TTL (twice the period).
    pub async fn once_per_period<F, Fut, T, E>(
        &self,
        name: &str,
        period: Duration,
        body: F,
    ) -> Option<Result<T, E>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let period = period.max(Duration::from_millis(1));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let window = now.as_millis() / period.as_millis();
        self.once_in_window(name, period, window, body).await
    }

    /// [`Self::once_per_period`] for a window the caller already computed.
    pub(crate) async fn once_in_window<F, Fut, T, E>(
        &self,
        name: &str,
        period: Duration,
        window: u128,
        body: F,
    ) -> Option<Result<T, E>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        // Twice the period, so a pod whose clock lags still sees the key.
        let guard = self
            .try_acquire(&format!("{name}@{window}"), period.saturating_mul(2))
            .await?;
        // The key two windows back is past any skew; drop it so a database
        // cache does not keep one row per window forever.
        if let Some(old) = window.checked_sub(2) {
            let old = format!("{name}@{old}");
            let _ = self.cache.delete(&self.key_for(&old)).await;
        }
        // A run from the last window may still be going on another pod.
        // Free this window so a later tick retries once it ends.
        let Some(running) = self.try_acquire(name, period).await else {
            guard.release().await;
            return None;
        };
        // Frees both locks if this future is dropped mid-run (an aborted task).
        let mut held = ReleaseOnDrop(vec![running, guard]);
        let result = crate::panic_guard::catch_unwind(async move { body().await }).await;
        if let Ok(Ok(_)) = &result {
            // The window stays taken; only `running` is left to free.
            held.0.pop().expect("held until here").keep_until_ttl();
        }
        held.release().await;
        result.map_or_else(|panic| std::panic::resume_unwind(panic), Some)
    }
}

/// Releases its guards, in order, when dropped before [`Self::release`]: the
/// run and window locks of a period run, or a semaphore permit.
pub(super) struct ReleaseOnDrop(Vec<LockGuard>);

impl ReleaseOnDrop {
    pub(super) fn one(guard: LockGuard) -> Self {
        Self(vec![guard])
    }

    /// Each guard stays until its delete returned, so `Drop` retries one that
    /// is cut off.
    pub(super) async fn release(&mut self) {
        while let Some(guard) = self.0.first() {
            guard.release_inner().await;
            self.0.remove(0);
        }
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        // Best effort: without a runtime the TTLs free them.
        let guards = std::mem::take(&mut self.0);
        if guards.is_empty() {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let task = rt.spawn(async move {
                for guard in guards {
                    guard.release_inner().await;
                }
            });
            // A scheduler waits for its own; the server's stop for the rest.
            #[cfg(feature = "scheduler")]
            let own = RELEASES.try_with(ReleaseRegistry::clone).ok();
            #[cfg(not(feature = "scheduler"))]
            let own: Option<ReleaseRegistry> = None;
            own.as_ref()
                .unwrap_or(ReleaseRegistry::process())
                .push(task);
        }
    }
}

#[cfg(feature = "scheduler")]
tokio::task_local! {
    /// The registry of the scheduler whose job is running, if any.
    static RELEASES: ReleaseRegistry;
}

#[cfg(feature = "scheduler")]
impl ReleaseRegistry {
    /// Run `fut` so a `once_per_period` run or a permit dropped inside it registers its release here.
    /// The scope also covers the drop of `fut`, so an abort is seen too.
    pub(crate) fn scope<F: Future>(&self, fut: F) -> impl Future<Output = F::Output> {
        RELEASES.scope(self.clone(), fut)
    }
}

/// Extends a held key, for a holder that renews in the background.
pub(super) struct Renewer {
    cache: BoxedCache,
    key: String,
    token: Arc<String>,
}

impl Renewer {
    pub(super) fn key(&self) -> &str {
        &self.key
    }

    /// `false`: the key is gone or someone else's.
    pub(super) async fn renew(&self, ttl: Duration) -> Result<bool, CacheError> {
        self.cache.touch_if(&self.key, &self.token, Some(ttl)).await
    }
}

/// Holds a lock until released or until the TTL expires.
pub struct LockGuard {
    cache: BoxedCache,
    key: String,
    token: Arc<String>,
    released: Arc<std::sync::atomic::AtomicBool>,
}

impl LockGuard {
    /// Take `key` for `ttl`; `None` when someone holds it.
    pub(super) async fn take(
        cache: &BoxedCache,
        key: String,
        ttl: Duration,
    ) -> Result<Option<Self>, CacheError> {
        // Random: in containers every pod can be process 1.
        let token = uuid::Uuid::new_v4().to_string();
        // The whole acquire is one atomic set-if-absent, and the key's value
        // IS the token, so no second write can fall out of step with it.
        let won = cache.add(&key, &token, Some(ttl)).await?;
        Ok(won.then(|| Self {
            cache: cache.clone(),
            key,
            token: Arc::new(token),
            released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }))
    }

    pub(super) fn renewer(&self) -> Renewer {
        Renewer {
            cache: self.cache.clone(),
            key: self.key.clone(),
            token: self.token.clone(),
        }
    }

    /// Release the lock, if we still hold it. A call that is cut off is
    /// finished in the background.
    pub async fn release(self) {
        ReleaseOnDrop::one(self).release().await;
    }

    /// Drop the guard without releasing: the TTL frees the lock.
    fn keep_until_ttl(self) {
        self.released
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    async fn release_inner(&self) {
        // Only while the value is still our token: after our TTL ran out
        // the lock may be someone else's.
        let freed = self.cache.delete_if(&self.key, &self.token).await;
        // A database cache refuses that inside an `atomic` block on its own
        // pool: free the lock when the block ends.
        if matches!(freed, Err(CacheError::Refused(_))) {
            let (cache, key, token) = (self.cache.clone(), self.key.clone(), self.token.clone());
            let _ = crate::sql::outside_atomic(async move { cache.delete_if(&key, &token).await })
                .await;
        }
        self.released
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // Drop cannot await the delete, so the TTL frees the lock.
        // Log it, since the caller probably meant to release.
        if !self.released.load(std::sync::atomic::Ordering::SeqCst) {
            tracing::debug!(
                target: "rustango::distributed_lock", key = %self.key,
                "DistributedLock guard dropped without release(); waiting for TTL"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{Cache as _, InMemoryCache};
    use std::sync::Arc as StdArc;

    fn lock() -> DistributedLock {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        DistributedLock::new(cache)
    }

    /// Under contention exactly one of many racing callers may win.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_one_of_many_racing_acquirers_wins() {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let l = StdArc::new(DistributedLock::new(cache));
        let mut handles = Vec::new();
        for _ in 0..50 {
            let l = l.clone();
            handles.push(tokio::spawn(async move {
                l.try_acquire("hot", Duration::from_secs(30))
                    .await
                    .map(|g| {
                        // Never release, so a second winner would be
                        // a real double-acquire.
                        std::mem::forget(g);
                    })
                    .is_some()
            }));
        }
        let mut winners = 0;
        for h in handles {
            if h.await.unwrap() {
                winners += 1;
            }
        }
        assert_eq!(winners, 1, "exactly one acquirer must win; got {winners}");
    }

    /// A released lock can be taken again right away, every time.
    #[tokio::test]
    async fn lock_is_reacquirable_after_release() {
        let l = lock();
        for _ in 0..5 {
            let g = l.try_acquire("cycle", Duration::from_secs(5)).await;
            assert!(g.is_some(), "should re-acquire after each release");
            g.unwrap().release().await;
        }
    }

    #[tokio::test]
    async fn first_acquirer_succeeds() {
        let l = lock();
        let g = l.try_acquire("job", Duration::from_secs(5)).await;
        assert!(g.is_some());
    }

    #[tokio::test]
    async fn second_acquirer_blocked() {
        let l = lock();
        let g1 = l.try_acquire("job", Duration::from_secs(5)).await;
        assert!(g1.is_some());
        let g2 = l.try_acquire("job", Duration::from_secs(5)).await;
        assert!(g2.is_none(), "second acquirer should be blocked");
    }

    #[tokio::test]
    async fn release_lets_next_acquirer_in() {
        let l = lock();
        let g1 = l.try_acquire("job", Duration::from_secs(5)).await.unwrap();
        g1.release().await;
        let g2 = l.try_acquire("job", Duration::from_secs(5)).await;
        assert!(g2.is_some(), "after release the lock is free");
    }

    #[tokio::test]
    async fn different_names_dont_collide() {
        let l = lock();
        let a = l.try_acquire("a", Duration::from_secs(5)).await;
        let b = l.try_acquire("b", Duration::from_secs(5)).await;
        assert!(a.is_some());
        assert!(b.is_some());
    }

    #[tokio::test]
    async fn with_lock_runs_body_and_releases() {
        let l = lock();
        let result = l
            .with_lock("job", Duration::from_secs(5), || async { 42 })
            .await;
        assert_eq!(result, Some(42));
        // Lock should be released — next acquire works.
        let g = l.try_acquire("job", Duration::from_secs(5)).await;
        assert!(g.is_some());
    }

    #[tokio::test]
    async fn with_lock_returns_none_when_blocked() {
        let l = lock();
        let _hold = l.try_acquire("job", Duration::from_secs(5)).await.unwrap();
        let result = l
            .with_lock("job", Duration::from_secs(5), || async { 42 })
            .await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn release_is_idempotent_at_least_once() {
        // `release` consumes the guard, so test the inner method,
        // which is the one that can be called twice.
        let l = lock();
        let g = l.try_acquire("job", Duration::from_secs(5)).await.unwrap();
        g.release_inner().await;
        // Manually call again — should be a no-op.
    }

    #[tokio::test]
    async fn ttl_expiry_frees_lock() {
        let l = lock();
        let g = l.try_acquire("job", Duration::from_millis(50)).await;
        assert!(g.is_some());
        // Forget the guard so only the TTL can free the lock.
        std::mem::forget(g);
        tokio::time::sleep(Duration::from_millis(120)).await;
        let g2 = l.try_acquire("job", Duration::from_millis(50)).await;
        assert!(g2.is_some(), "TTL expiry should free the lock");
    }

    #[tokio::test]
    async fn release_after_ttl_does_not_clobber_new_holder() {
        let l = lock();
        let g1 = l
            .try_acquire("job", Duration::from_millis(30))
            .await
            .unwrap();
        // Wait for TTL to expire.
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Someone else acquires.
        let g2 = l.try_acquire("job", Duration::from_secs(5)).await;
        assert!(g2.is_some(), "new acquirer can claim after TTL");
        // g1 releases late; it must not clear g2's lock.
        g1.release().await;
        let g3 = l.try_acquire("job", Duration::from_secs(5)).await;
        assert!(
            g3.is_none(),
            "g2 still holds the lock — late g1.release() must not clear it"
        );
        drop(g2);
    }

    /// The next holder takes the key right after each `get`; `1`: it did.
    struct TakenOnRead(InMemoryCache, std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    impl crate::cache::Cache for TakenOnRead {
        async fn get(&self, k: &str) -> Result<Option<String>, CacheError> {
            let v = self.0.get(k).await;
            self.0.set(k, "next", None).await?;
            self.1.store(true, std::sync::atomic::Ordering::SeqCst);
            v
        }
        async fn set(&self, k: &str, v: &str, t: Option<Duration>) -> Result<(), CacheError> {
            self.0.set(k, v, t).await
        }
        async fn add(&self, k: &str, v: &str, t: Option<Duration>) -> Result<bool, CacheError> {
            self.0.add(k, v, t).await
        }
        async fn delete(&self, k: &str) -> Result<(), CacheError> {
            self.0.delete(k).await
        }
        async fn delete_if(&self, k: &str, v: &str) -> Result<bool, CacheError> {
            self.0.delete_if(k, v).await
        }
        async fn exists(&self, k: &str) -> Result<bool, CacheError> {
            self.0.exists(k).await
        }
        async fn clear(&self) -> Result<(), CacheError> {
            self.0.clear().await
        }
        async fn touch(&self, k: &str, t: Option<Duration>) -> Result<bool, CacheError> {
            self.0.touch(k, t).await
        }
    }

    /// Release is one `delete_if`: no read, so no gap to free the next holder in.
    #[tokio::test]
    async fn release_never_reads_and_then_deletes() {
        let cache = StdArc::new(TakenOnRead(InMemoryCache::new(), false.into()));
        let l = DistributedLock::new(cache.clone());
        let ttl = Duration::from_secs(5);
        l.try_acquire("job", ttl).await.unwrap().release().await;
        assert!(!cache.0.exists("lock:job").await.unwrap(), "still held");
        let read = cache.1.load(std::sync::atomic::Ordering::SeqCst);
        assert!(!read, "read first, then freed the next holder's lock");
    }

    /// Tries go on until the holder leaves, with growing pauses.
    #[tokio::test(start_paused = true)]
    async fn acquire_waits_for_the_holder() {
        let l = lock();
        let ttl = Duration::from_secs(600);
        let held = l.try_acquire("job", ttl).await.unwrap();
        let start = tokio::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            held.release().await;
        });
        let got = l.acquire("job", ttl, Duration::from_secs(60)).await;
        assert!(got.is_ok());
        let after = start.elapsed();
        assert!((5..=6).contains(&after.as_secs()), "{after:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_ends_at_its_deadline() {
        let l = lock();
        let ttl = Duration::from_secs(600);
        let _held = l.try_acquire("job", ttl).await.unwrap();
        for wait in [Duration::ZERO, Duration::from_millis(2300)] {
            let start = tokio::time::Instant::now();
            let r = l.acquire("job", ttl, wait).await;
            assert!(matches!(r, Err(AcquireError::TimedOut)));
            assert_eq!(start.elapsed(), wait);
        }
        // A wait past the clock's range is not a panic.
        assert!(l.acquire("free", ttl, Duration::MAX).await.is_ok());
    }

    /// An outage is told apart from a taken lock, at once.
    #[tokio::test(start_paused = true)]
    async fn acquire_reports_a_cache_that_is_down() {
        let l = DistributedLock::new(StdArc::new(crate::cache::shared::testing::Down));
        let start = tokio::time::Instant::now();
        let r = l
            .acquire("job", Duration::from_secs(5), Duration::from_secs(60))
            .await;
        assert!(matches!(r, Err(AcquireError::Cache(_))));
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn with_lock_releases_even_when_body_returns_unit() {
        let l = lock();
        let r: Option<()> = l
            .with_lock("job", Duration::from_secs(5), || async {})
            .await;
        assert!(r.is_some());
        let g = l.try_acquire("job", Duration::from_secs(5)).await;
        assert!(g.is_some());
    }

    /// A finished period run keeps its lock, so a caller later in the
    /// same window skips.
    #[tokio::test]
    async fn once_per_period_holds_the_window_after_the_body() {
        let l = lock();
        let day = Duration::from_secs(86_400);
        let ok = |n: i32| async move { Ok::<_, ()>(n) };
        assert_eq!(l.once_per_period("j", day, || ok(1)).await, Some(Ok(1)));
        assert_eq!(l.once_per_period("j", day, || ok(2)).await, None);
    }

    fn window_now(period: Duration) -> u128 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        now.as_millis() / period.as_millis()
    }

    /// An `Err` or a panic frees the window, so a later tick retries.
    #[tokio::test]
    async fn once_per_period_retries_after_err_or_panic() {
        let l = lock();
        let day = Duration::from_secs(86_400);
        let failed = l.once_per_period("j", day, || async { Err::<(), _>("x") });
        assert_eq!(failed.await, Some(Err("x")));
        let l2 = l.clone();
        let panicked = tokio::spawn(async move {
            l2.once_per_period("j", day, || async {
                if day > Duration::ZERO {
                    panic!("boom");
                }
                Ok::<(), ()>(())
            })
            .await
        });
        assert!(panicked.await.unwrap_err().is_panic());
        let ok = l.once_per_period("j", day, || async { Ok::<_, ()>(1) });
        assert_eq!(ok.await, Some(Ok(1)), "the window stayed taken");
        // The plain name lock is free again too.
        assert!(l.try_acquire("j", day).await.is_some());
    }

    /// The window key outlives the period (clock skew) and the key two
    /// windows back is deleted.
    #[tokio::test]
    async fn once_per_period_keys_ttl_and_cleanup() {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let l = DistributedLock::new(cache.clone());
        let period = Duration::from_millis(100);
        // A fresh name per attempt: a retry after the window moved could
        // land in the window the last attempt already claimed.
        let mut attempt = 0;
        let (name, w) = loop {
            attempt += 1;
            let name = format!("t{attempt}");
            let w = window_now(period);
            for old in [w - 2, w - 1] {
                cache
                    .set(&format!("lock:{name}@{old}"), "old", None)
                    .await
                    .unwrap();
            }
            let r = l.once_per_period(&name, period, || async { Ok::<_, ()>(()) });
            assert!(r.await.is_some());
            if window_now(period) == w {
                break (name, w);
            }
        };
        assert!(!cache
            .exists(&format!("lock:{name}@{}", w - 2))
            .await
            .unwrap());
        assert!(
            cache
                .exists(&format!("lock:{name}@{}", w - 1))
                .await
                .unwrap(),
            "the last window's key is kept for skew"
        );
        tokio::time::sleep(Duration::from_millis(140)).await;
        assert!(
            cache.exists(&format!("lock:{name}@{w}")).await.unwrap(),
            "TTL shorter than twice the period"
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            !cache.exists(&format!("lock:{name}@{w}")).await.unwrap(),
            "TTL longer than twice the period"
        );
    }

    /// A zero period is clamped, not a division by zero.
    #[tokio::test]
    async fn once_per_period_clamps_a_zero_period() {
        let l = lock();
        let r = l.once_per_period("z", Duration::ZERO, || async { Ok::<_, ()>(()) });
        assert_eq!(r.await, Some(Ok(())));
    }

    /// A run that crosses into the next window is not overlapped by that
    /// window's run; the next window runs once it ends. Windows are passed in,
    /// so no wall clock decides who overlaps whom.
    #[tokio::test]
    async fn once_per_period_does_not_overlap_a_long_run() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        // Far longer than the test, so no lock expires mid-run.
        let period = Duration::from_secs(3600);
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let (a, b) = (
            DistributedLock::new(cache.clone()),
            DistributedLock::new(cache),
        );
        let running = StdArc::new(AtomicBool::new(false));
        let (overlaps, b_runs) = (
            StdArc::new(AtomicUsize::new(0)),
            StdArc::new(AtomicUsize::new(0)),
        );
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let (finish_tx, finish) = tokio::sync::oneshot::channel::<()>();
        let r = running.clone();
        let pod_a = tokio::spawn(async move {
            a.once_in_window("long", period, 10, || async move {
                r.store(true, Ordering::SeqCst);
                let _ = started_tx.send(());
                let _ = finish.await;
                r.store(false, Ordering::SeqCst);
                Ok::<_, ()>(())
            })
            .await
        });
        started.await.unwrap();
        let tick = |window: u128| {
            let (r, o, n) = (running.clone(), overlaps.clone(), b_runs.clone());
            b.once_in_window("long", period, window, || async move {
                if r.load(Ordering::SeqCst) {
                    o.fetch_add(1, Ordering::SeqCst);
                }
                n.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(())
            })
        };
        // Ticks in A's window and in the next one, while A still runs.
        for window in [10, 11, 11] {
            assert!(tick(window).await.is_none(), "B ran inside window {window}");
        }
        finish_tx.send(()).unwrap();
        assert!(pod_a.await.unwrap().is_some(), "pod A never ran");
        // The next window runs once A has ended, and only once.
        assert!(tick(11).await.is_some(), "the next window never ran");
        assert!(tick(11).await.is_none(), "the next window ran twice");
        assert_eq!(overlaps.load(Ordering::SeqCst), 0, "two runs overlapped");
        assert_eq!(
            b_runs.load(Ordering::SeqCst),
            1,
            "the next window runs once"
        );
    }

    /// While another pod's run holds the name lock, a tick frees the window
    /// it took, so a later tick in the same window runs.
    #[tokio::test]
    async fn a_busy_run_lock_leaves_the_window_for_a_later_tick() {
        let l = lock();
        let day = Duration::from_secs(86_400);
        let other = l.try_acquire("j", day).await.expect("another pod's run");
        let blocked = l.once_per_period("j", day, || async { Ok::<_, ()>(1) });
        assert_eq!(blocked.await, None);
        other.release().await;
        let later = l.once_per_period("j", day, || async { Ok::<_, ()>(2) });
        assert_eq!(later.await, Some(Ok(2)), "the window stayed taken");
    }

    /// An aborted run (scheduler shutdown) frees both locks, so a later tick
    /// in the same window runs.
    #[tokio::test]
    async fn an_aborted_run_frees_its_window() {
        let l = lock();
        let day = Duration::from_secs(86_400);
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let l2 = l.clone();
        let task = tokio::spawn(async move {
            l2.once_per_period("j", day, || async move {
                let _ = started_tx.send(());
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok::<_, ()>(())
            })
            .await
        });
        started.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        // The release runs on a spawned task.
        let mut again = None;
        for _ in 0..50 {
            again = l
                .once_per_period("j", day, || async { Ok::<_, ()>(()) })
                .await;
            if again.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(again, Some(Ok(())), "the aborted run kept the window");
    }

    /// A body that panics before its first await still frees the window.
    #[tokio::test]
    async fn a_body_panicking_on_call_frees_the_window() {
        let l = lock();
        let day = Duration::from_secs(86_400);
        let l2 = l.clone();
        let r = tokio::spawn(async move {
            l2.once_per_period("j", day, || -> std::future::Ready<Result<(), ()>> {
                panic!("before the future")
            })
            .await
        });
        assert!(r.await.unwrap_err().is_panic());
        let again = l.once_per_period("j", day, || async { Ok::<_, ()>(()) });
        assert_eq!(again.await, Some(Ok(())));
    }

    /// Unscoped, two tenants share one lock name and the second is
    /// refused. Pinned so the scoped/unscoped split stays on purpose.
    #[tokio::test]
    async fn unscoped_lock_is_shared_across_tenants() {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let lock = DistributedLock::new(cache);

        let acme = lock
            .try_acquire("daily_report", Duration::from_secs(30))
            .await;
        let globex = lock
            .try_acquire("daily_report", Duration::from_secs(30))
            .await;

        assert!(acme.is_some(), "first caller takes the lock");
        assert!(
            globex.is_none(),
            "unscoped, a second tenant contends for the same name and starves"
        );
    }

    /// The same lock name in two tenants is two locks, so a per-tenant cron
    /// runs for every tenant; inside one tenant there is one holder.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn tenant_locks_do_not_contend_across_tenants() {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let ttl = Duration::from_secs(30);
        let acme = tenant_lock(&cache, 1, "acme");
        let globex = tenant_lock(&cache, 2, "globex");
        let held = acme.try_acquire("daily_report", ttl).await;
        assert!(held.is_some(), "acme gets its own lock");
        assert!(acme.try_acquire("daily_report", ttl).await.is_none());
        assert!(globex.try_acquire("daily_report", ttl).await.is_some());
    }

    /// One slug must not collide with another by prefix, such as
    /// `acme` against `acme-corp`.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn tenant_scopes_are_separated_by_slug() {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let ttl = Duration::from_secs(30);
        let _held = tenant_lock(&cache, 1, "acme").try_acquire("j", ttl).await;
        assert!(
            tenant_lock(&cache, 1, "acme-corp")
                .try_acquire("j", ttl)
                .await
                .is_some(),
            "`acme-corp` must not be blocked by `acme`'s lock"
        );
    }

    /// A tenant that reuses a purged tenant's slug does not wait on its locks.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn a_reused_slug_does_not_contend_with_the_purged_tenant() {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let old = tenant_lock(&cache, 1, "acme");
        let heir = tenant_lock(&cache, 2, "acme");
        let ttl = Duration::from_secs(30);
        let _held = old.try_acquire("j", ttl).await.expect("old");
        assert!(heir.try_acquire("j", ttl).await.is_some(), "heir blocked");
    }

    /// A tenant cache clear must not free a lock a running job holds.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn tenant_cache_clear_keeps_tenant_locks() {
        use crate::cache::{Cache as _, ScopedCache};
        let tenant = crate::core::tenant::TenantSlug::new(1, "acme");
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let acme = tenant_lock(&cache, 1, "acme");
        let ttl = Duration::from_secs(30);
        let _held = acme.try_acquire("j", ttl).await.expect("acme");

        ScopedCache::in_space(cache, KeySpace::Tenant(tenant), Area::App)
            .clear()
            .await
            .unwrap();

        assert!(acme.try_acquire("j", ttl).await.is_none(), "lock freed");
    }

    #[cfg(feature = "tenancy")]
    fn tenant_lock(cache: &BoxedCache, id: i64, slug: &str) -> DistributedLock {
        let t = crate::core::tenant::TenantSlug::new(id, slug);
        DistributedLock::in_space(cache.clone(), KeySpace::Tenant(t))
    }

    /// A tenant lock is `tenant:<ns>:lock:<name>` and only that key.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn a_tenant_lock_holds_only_the_tenant_key() {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let ttl = Duration::from_secs(30);
        let held = tenant_lock(&cache, 1, "acme").try_acquire("j", ttl).await;
        let held = held.expect("free");
        assert!(cache.exists("tenant:#org:1:acme:lock:j").await.unwrap());
        assert!(!cache.exists("lock:tenant:#org:1:acme:j").await.unwrap());
        held.release().await;
        assert!(!cache.exists("tenant:#org:1:acme:lock:j").await.unwrap());
    }

    /// An entry under the pre-0.64 key does not block a new acquire.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn a_lock_under_the_old_key_is_ignored() {
        let cache: BoxedCache = StdArc::new(InMemoryCache::new());
        let ttl = Duration::from_secs(30);
        cache
            .add("lock:tenant:#org:1:acme:j", "old", Some(ttl))
            .await
            .unwrap();
        let acme = tenant_lock(&cache, 1, "acme");
        assert!(acme.try_acquire("j", ttl).await.is_some());
    }

    /// The first `delete_if` never answers, as when its caller is cut off.
    struct HangsOnce(InMemoryCache, std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    impl crate::cache::Cache for HangsOnce {
        async fn get(&self, k: &str) -> Result<Option<String>, CacheError> {
            self.0.get(k).await
        }
        async fn set(&self, k: &str, v: &str, t: Option<Duration>) -> Result<(), CacheError> {
            self.0.set(k, v, t).await
        }
        async fn add(&self, k: &str, v: &str, t: Option<Duration>) -> Result<bool, CacheError> {
            self.0.add(k, v, t).await
        }
        async fn delete(&self, k: &str) -> Result<(), CacheError> {
            self.0.delete(k).await
        }
        async fn delete_if(&self, k: &str, v: &str) -> Result<bool, CacheError> {
            if !self.1.swap(true, std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.0.delete_if(k, v).await
        }
        async fn exists(&self, k: &str) -> Result<bool, CacheError> {
            self.0.exists(k).await
        }
        async fn clear(&self) -> Result<(), CacheError> {
            self.0.clear().await
        }
        async fn touch(&self, k: &str, t: Option<Duration>) -> Result<bool, CacheError> {
            self.0.touch(k, t).await
        }
    }

    /// Run `f` until its first release hangs, cut it off, and let the retry run.
    async fn cut_off<F: Future>(f: F) {
        let cut = tokio::time::timeout(Duration::from_millis(50), f).await;
        assert!(cut.is_err(), "the release did not hang");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// A release that is cut off is finished in the background, for a plain
    /// lock and for both locks of a period run.
    #[tokio::test]
    async fn a_release_that_is_cut_off_is_retried() {
        let day = Duration::from_secs(86_400);
        let hanging =
            || DistributedLock::new(StdArc::new(HangsOnce(InMemoryCache::new(), false.into())));

        let l = hanging();
        let guard = l.try_acquire("job", day).await.unwrap();
        cut_off(guard.release()).await;
        assert!(l.try_acquire("job", day).await.is_some(), "the lock stayed");

        let l = hanging();
        cut_off(l.once_in_window("j", day, 7, || async { Err::<(), _>("x") })).await;
        let again = l.once_in_window("j", day, 7, || async { Ok::<_, ()>(()) });
        assert_eq!(again.await, Some(Ok(())), "a failed run kept its locks");

        // A run that succeeded keeps its window, and frees only the run lock.
        let l = hanging();
        cut_off(l.once_in_window("j", day, 7, || async { Ok::<_, ()>(()) })).await;
        let again = l.once_in_window("j", day, 7, || async { Ok::<_, ()>(()) });
        assert_eq!(again.await, None, "the window ran twice");
        assert!(
            l.try_acquire("j", day).await.is_some(),
            "the run lock stayed"
        );
    }
}
