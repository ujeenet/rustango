//! At most N holders at once, over every process that shares a [`Cache`](crate::cache::Cache).
//!
//! A [`DistributedLock`](super::distributed_lock::DistributedLock) lets one
//! caller in; a [`Semaphore`] lets `permits` callers in. Use it for a partner
//! API that allows five calls at a time, or for work that needs much memory.
//!
//! ```no_run
//! # use rustango::cache::{semaphore::Semaphore, BoxedCache};
//! # use std::{num::NonZeroU32, time::Duration};
//! # async fn call_partner() -> Result<(), std::io::Error> { Ok(()) }
//! # async fn run(redis: BoxedCache) -> Result<(), Box<dyn std::error::Error>> {
//! let five = NonZeroU32::new(5).unwrap();
//! let calls = Semaphore::new(redis, "partner-api", five, Duration::from_secs(30))?;
//! let permit = calls.acquire(Duration::from_secs(10)).await?;
//! tokio::select! {
//!     r = call_partner() => r?,
//!     () = permit.lost() => return Err("the permit ran out".into()),
//! }
//! permit.release().await;
//! # Ok(())
//! # }
//! ```
//!
//! ## How it works
//!
//! Each permit is one slot key, `permit:<name>:<slot>`, taken with
//! [`Cache::add`](crate::cache::Cache::add). The key expires after `ttl`, so a crashed process frees its
//! permits by itself. A live permit is renewed every third of `ttl`.
//!
//! ## Clocks
//!
//! `DatabaseCache` compares expiry times with each server's own clock. Keep
//! the clocks within one sixth of `ttl` (5 s at the minimum of 30 s): a
//! permit counts as lost that long before its key expires.

use std::num::NonZeroU32;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::distributed_lock::{keep_trying, LockGuard, ReleaseOnDrop};
use super::keyspace::{Area, KeySpace};
use super::{BoxedCache, CacheError};

/// Most permits of one [`Semaphore`].
pub const MAX_PERMITS: u32 = 256;

/// Shortest `ttl` of a [`Semaphore`].
pub const MIN_TTL: Duration = Duration::from_secs(30);

/// Why a [`Semaphore`] was not built, or gave no permit.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SemaphoreError {
    /// Every permit is in use, and stayed so while the caller waited.
    #[error("every permit is in use")]
    Full,
    /// More than [`MAX_PERMITS`] permits.
    #[error("a semaphore has at most {MAX_PERMITS} permits, not {0}")]
    TooManyPermits(u32),
    /// A `ttl` under [`MIN_TTL`].
    #[error("a semaphore needs a ttl of at least {MIN_TTL:?}, not {0:?}")]
    TtlTooShort(Duration),
    /// The call cannot run here, such as a wait inside an `atomic` block.
    #[error("no permit: {0}")]
    Refused(String),
    /// The cache failed, so nobody knows how many permits are in use.
    #[error("the semaphore's cache failed: {0}")]
    Cache(#[source] CacheError),
}

impl From<CacheError> for SemaphoreError {
    fn from(e: CacheError) -> Self {
        match e {
            CacheError::Refused(why) => Self::Refused(why),
            e => Self::Cache(e),
        }
    }
}

/// A counter of permits shared through a [`Cache`](super::Cache). Cheap to
/// clone. Every process must use the same `permits` for the same name.
#[derive(Clone)]
pub struct Semaphore {
    cache: BoxedCache,
    space: KeySpace,
    name: String,
    permits: u32,
    ttl: Duration,
}

impl Semaphore {
    /// A semaphore for the whole platform. For one tenant use
    /// `CacheScope::semaphore`.
    ///
    /// # Errors
    /// [`SemaphoreError::TooManyPermits`] or [`SemaphoreError::TtlTooShort`].
    pub fn new(
        cache: BoxedCache,
        name: impl Into<String>,
        permits: NonZeroU32,
        ttl: Duration,
    ) -> Result<Self, SemaphoreError> {
        Self::in_space(cache, KeySpace::Global, name.into(), permits, ttl)
    }

    pub(crate) fn in_space(
        cache: BoxedCache,
        space: KeySpace,
        name: String,
        permits: NonZeroU32,
        ttl: Duration,
    ) -> Result<Self, SemaphoreError> {
        let permits = permits.get();
        if permits > MAX_PERMITS {
            return Err(SemaphoreError::TooManyPermits(permits));
        }
        if ttl < MIN_TTL {
            return Err(SemaphoreError::TtlTooShort(ttl));
        }
        Ok(Self {
            cache,
            space,
            name,
            permits,
            ttl,
        })
    }

    /// Take a permit now.
    ///
    /// # Errors
    /// [`SemaphoreError::Full`] when all are in use,
    /// [`SemaphoreError::Cache`] when the cache fails, and
    /// [`SemaphoreError::Refused`] on a `DatabaseCache` inside an `atomic`
    /// block on its pool.
    pub async fn try_acquire(&self) -> Result<Permit, SemaphoreError> {
        self.take().await?.ok_or(SemaphoreError::Full)
    }

    /// Take a permit, trying again for up to `wait` while all are in use.
    ///
    /// # Errors
    /// As [`Self::try_acquire`]; also [`SemaphoreError::Refused`] inside any
    /// `atomic` block, because the wait would keep the transaction open.
    pub async fn acquire(&self, wait: Duration) -> Result<Permit, SemaphoreError> {
        keep_trying(wait, || self.take())
            .await?
            .ok_or(SemaphoreError::Full)
    }

    fn key(&self, slot: u32) -> String {
        self.space
            .key(Area::Permit, &format!("{}:{slot}", self.name))
    }

    /// One random slot first; when it is taken, every slot that reads as free.
    async fn take(&self) -> Result<Option<Permit>, CacheError> {
        let n = self.permits;
        #[allow(clippy::cast_possible_truncation)] // Under `n`.
        let first = (uuid::Uuid::new_v4().as_u128() % u128::from(n)) as u32;
        if let Some(p) = self.take_slot(self.key(first)).await? {
            return Ok(Some(p));
        }
        let others: Vec<String> = (1..n).map(|i| self.key((first + i) % n)).collect();
        if others.is_empty() {
            return Ok(None);
        }
        let refs: Vec<&str> = others.iter().map(String::as_str).collect();
        let taken = self.cache.get_many(&refs).await?;
        for key in others {
            if !taken.contains_key(&key) {
                if let Some(p) = self.take_slot(key).await? {
                    return Ok(Some(p));
                }
            }
        }
        Ok(None)
    }

    async fn take_slot(&self, key: String) -> Result<Option<Permit>, CacheError> {
        // Counted from before the call: the key may be written at once.
        let asked = Instant::now();
        let guard = LockGuard::take(&self.cache, key, self.ttl).await?;
        Ok(guard.map(|g| Permit::new(g, self.ttl, asked)))
    }
}

/// How long before its key expires a permit counts as lost.
fn margin(ttl: Duration) -> Duration {
    ttl / 6
}

/// One permit of a [`Semaphore`]. It is renewed while you hold it.
///
/// Dropping it frees it too, in the background. In a scheduler job the
/// scheduler's `Handle::shutdown` waits for that.
#[must_use = "dropping a permit frees it"]
pub struct Permit {
    held: ReleaseOnDrop,
    /// When the permit is lost unless a renewal moves it.
    until: watch::Receiver<Instant>,
    renewing: tokio::task::AbortHandle,
}

impl Permit {
    fn new(guard: LockGuard, ttl: Duration, asked: Instant) -> Self {
        let (tx, until) = watch::channel(asked + ttl.saturating_sub(margin(ttl)));
        let renewing = tokio::spawn(renew(guard.renewer(), ttl, asked, tx)).abort_handle();
        Self {
            held: ReleaseOnDrop::one(guard),
            until,
            renewing,
        }
    }

    /// Free the permit for the next caller.
    pub async fn release(mut self) {
        self.renewing.abort();
        self.held.release().await;
    }

    /// Wait until the permit is lost: its renewals failed for too long, or
    /// its key was deleted. Stop the work then: another caller may get in.
    /// Never returns while the permit is good.
    pub async fn lost(&self) {
        let mut until = self.until.clone();
        loop {
            let at = *until.borrow_and_update();
            if Instant::now() >= at {
                return;
            }
            tokio::select! {
                () = tokio::time::sleep_until(at) => {}
                Ok(()) = until.changed() => {}
            }
        }
    }

    /// Whether the permit is lost, as [`Self::lost`].
    #[must_use]
    pub fn is_lost(&self) -> bool {
        Instant::now() >= *self.until.borrow()
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.renewing.abort();
    }
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Permit")
            .field("lost", &self.is_lost())
            .finish_non_exhaustive()
    }
}

/// Renew every third of `ttl` until the permit is lost. Lost is final: a
/// renewal that lands too late does not bring it back.
async fn renew(
    key: super::distributed_lock::Renewer,
    ttl: Duration,
    asked: Instant,
    until: watch::Sender<Instant>,
) {
    let mut next = asked + ttl / 3;
    loop {
        tokio::time::sleep_until(next).await;
        let (start, end) = (Instant::now(), *until.borrow());
        if start >= end {
            return;
        }
        let limit = end.min(start + ttl / 6);
        match tokio::time::timeout_at(limit, key.renew(ttl)).await {
            Ok(Ok(true)) => {
                let moved = until.send_if_modified(|u| {
                    let good = Instant::now() < *u;
                    if good {
                        *u = start + ttl.saturating_sub(margin(ttl));
                    }
                    good
                });
                if !moved {
                    return;
                }
                next = start + ttl / 3;
            }
            Ok(Ok(false)) => {
                tracing::warn!(
                    target: "rustango::semaphore", key = %key.key(),
                    "the permit's key expired or was deleted; the permit is lost"
                );
                until.send_replace(Instant::now());
                return;
            }
            failed => {
                let error = match failed {
                    Ok(Err(e)) => e.to_string(),
                    _ => "timed out".to_owned(),
                };
                tracing::warn!(
                    target: "rustango::semaphore", key = %key.key(), %error,
                    "could not renew a permit; trying again"
                );
                next = Instant::now() + ttl / 20;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{Cache, InMemoryCache};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
    use std::sync::Arc;

    const TTL: Duration = Duration::from_secs(60);

    /// Keys without expiry, so a paused clock can drive the renewals.
    #[derive(Default)]
    struct Stub {
        inner: InMemoryCache,
        renewals: AtomicU32,
        down: AtomicBool,
        hang: AtomicBool,
    }

    impl Stub {
        fn check(&self) -> Result<(), CacheError> {
            if self.down.load(SeqCst) {
                return Err(CacheError::Connection("down".into()));
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl Cache for Stub {
        async fn get(&self, k: &str) -> Result<Option<String>, CacheError> {
            self.check()?;
            self.inner.get(k).await
        }
        async fn set(&self, k: &str, v: &str, _: Option<Duration>) -> Result<(), CacheError> {
            self.inner.set(k, v, None).await
        }
        async fn add(&self, k: &str, v: &str, _: Option<Duration>) -> Result<bool, CacheError> {
            self.check()?;
            self.inner.add(k, v, None).await
        }
        async fn delete(&self, k: &str) -> Result<(), CacheError> {
            self.inner.delete(k).await
        }
        async fn delete_if(&self, k: &str, v: &str) -> Result<bool, CacheError> {
            self.inner.delete_if(k, v).await
        }
        async fn touch_if(
            &self,
            k: &str,
            v: &str,
            _: Option<Duration>,
        ) -> Result<bool, CacheError> {
            self.renewals.fetch_add(1, SeqCst);
            if self.hang.load(SeqCst) {
                std::future::pending::<()>().await;
            }
            self.check()?;
            self.inner.touch_if(k, v, None).await
        }
        async fn exists(&self, k: &str) -> Result<bool, CacheError> {
            self.inner.exists(k).await
        }
        async fn clear(&self) -> Result<(), CacheError> {
            self.inner.clear().await
        }
        async fn touch(&self, k: &str, _: Option<Duration>) -> Result<bool, CacheError> {
            self.inner.touch(k, None).await
        }
    }

    fn sem(cache: &Arc<Stub>, permits: u32) -> Semaphore {
        let n = NonZeroU32::new(permits).unwrap();
        Semaphore::new(cache.clone(), "s", n, TTL).unwrap()
    }

    #[test]
    fn the_limits_are_errors_not_cuts() {
        let cache: BoxedCache = Arc::new(InMemoryCache::new());
        let new = |n, ttl| Semaphore::new(cache.clone(), "s", NonZeroU32::new(n).unwrap(), ttl);
        assert!(new(256, MIN_TTL).is_ok());
        let e = new(257, MIN_TTL).err();
        assert!(matches!(e, Some(SemaphoreError::TooManyPermits(257))));
        let e = new(1, Duration::from_secs(29)).err();
        assert!(matches!(e, Some(SemaphoreError::TtlTooShort(_))));
    }

    /// Every permit can be taken, whatever slot a caller starts at.
    #[tokio::test]
    async fn every_slot_is_tried_before_full() {
        for _ in 0..20 {
            let s = sem(&Arc::default(), 4);
            let mut held = Vec::new();
            for i in 0..4 {
                held.push(s.try_acquire().await.unwrap_or_else(|e| panic!("{i}: {e}")));
            }
            assert!(matches!(s.try_acquire().await, Err(SemaphoreError::Full)));
            held.pop().unwrap().release().await;
            held.push(s.try_acquire().await.expect("a freed permit"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_permit_is_renewed_every_third() {
        let cache = Arc::<Stub>::default();
        let p = sem(&cache, 1).try_acquire().await.unwrap();
        tokio::time::sleep(TTL * 10 + Duration::from_secs(1)).await;
        assert_eq!(cache.renewals.load(SeqCst), 30);
        assert!(!p.is_lost());
        p.release().await;
        tokio::time::sleep(TTL).await;
        assert_eq!(cache.renewals.load(SeqCst), 30, "renewed after release");
    }

    /// A cache that errors or never answers: lost before the key runs out,
    /// and for good.
    #[tokio::test(start_paused = true)]
    async fn lost_fires_before_the_ttl_runs_out() {
        for hang in [false, true] {
            let cache = Arc::<Stub>::default();
            let p = sem(&cache, 1).try_acquire().await.unwrap();
            let taken = Instant::now();
            let broken = if hang { &cache.hang } else { &cache.down };
            broken.store(true, SeqCst);
            p.lost().await;
            let after = taken.elapsed();
            assert!(after < TTL, "hang {hang}: {after:?}");
            assert!(after > TTL / 2, "hang {hang}: gave up early, {after:?}");
            assert!(cache.renewals.load(SeqCst) > 1, "one try only");
            broken.store(false, SeqCst);
            tokio::time::sleep(TTL).await;
            assert!(p.is_lost(), "hang {hang}: came back");
        }
    }

    /// One failed renewal is not a lost permit.
    #[tokio::test(start_paused = true)]
    async fn a_short_outage_keeps_the_permit() {
        let cache = Arc::<Stub>::default();
        let p = sem(&cache, 1).try_acquire().await.unwrap();
        cache.down.store(true, SeqCst);
        tokio::time::sleep(TTL / 2).await;
        cache.down.store(false, SeqCst);
        tokio::time::sleep(TTL * 3).await;
        assert!(!p.is_lost());
    }

    #[tokio::test(start_paused = true)]
    async fn a_deleted_key_loses_the_permit_at_the_next_renewal() {
        let cache = Arc::<Stub>::default();
        let p = sem(&cache, 1).try_acquire().await.unwrap();
        let taken = Instant::now();
        cache.delete("permit:s:0").await.unwrap();
        p.lost().await;
        assert!(taken.elapsed() <= TTL / 3 + Duration::from_secs(1));
    }

    /// "Full" and "cache down" are told apart, also after a wait.
    #[tokio::test(start_paused = true)]
    async fn full_and_down_are_two_errors() {
        let cache = Arc::<Stub>::default();
        let s = sem(&cache, 1);
        let held = s.try_acquire().await.unwrap();
        let start = Instant::now();
        let wait = Duration::from_secs(5);
        assert!(matches!(s.acquire(wait).await, Err(SemaphoreError::Full)));
        assert_eq!(start.elapsed(), wait);
        cache.down.store(true, SeqCst);
        for e in [s.try_acquire().await, s.acquire(wait).await] {
            assert!(matches!(e, Err(SemaphoreError::Cache(_))), "{e:?}");
        }
        drop(held);
    }

    #[tokio::test]
    async fn a_dropped_permit_is_freed() {
        let s = sem(&Arc::default(), 1);
        drop(s.try_acquire().await.unwrap());
        let again = s.acquire(Duration::from_secs(5)).await;
        again.expect("freed").release().await;
    }

    /// The scheduler's shutdown waits for the release of a dropped permit.
    #[cfg(feature = "scheduler")]
    #[tokio::test]
    async fn a_drop_in_a_scheduler_job_is_registered() {
        let cache = Arc::<Stub>::default();
        let s = sem(&cache, 1);
        let registry = crate::cache::distributed_lock::ReleaseRegistry::default();
        registry
            .scope(async { drop(s.try_acquire().await.unwrap()) })
            .await;
        registry.drain(Duration::from_secs(5)).await;
        assert!(!cache.exists("permit:s:0").await.unwrap());
    }
}
