//! Work shared by several pods over a live Redis: compare-and-delete and locks.
//!
//! Reads `REDIS_TEST_URL`. Skips when it is unset, but fails when
//! `RUSTANGO_REQUIRE_LIVE` names `redis`, as the CI job does.

#![cfg(feature = "cache-redis")]

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustango::cache::distributed_lock::DistributedLock;
use rustango::cache::redis_backend::RedisCache;
use rustango::cache::BoxedCache;
use tokio::sync::{Mutex, MutexGuard};

#[path = "support/cache_compare_rules.rs"]
mod cache_compare_rules;

/// An empty Redis, held by one test at a time: the reset is `FLUSHDB`.
async fn redis() -> Option<(MutexGuard<'static, ()>, BoxedCache)> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    let guard = M.get_or_init(Mutex::default).lock().await;
    let url = rustango::testkit::matrix::live_url("REDIS_TEST_URL", "redis")?;
    let cache: BoxedCache = Arc::new(RedisCache::new(&url).await.expect("connect"));
    cache.clear().await.expect("start from an empty db");
    Some((guard, cache))
}

#[tokio::test]
async fn compare_rules_match_every_backend() {
    let Some((_g, cache)) = redis().await else {
        return;
    };
    cache_compare_rules::assert_compare_rules(&*cache, "redis").await;
    cache_compare_rules::assert_delete_if_is_atomic(&*cache, "redis", 300).await;
}

#[tokio::test]
async fn a_released_lock_is_free_again() {
    let Some((_g, cache)) = redis().await else {
        return;
    };
    let lock = DistributedLock::new(cache);
    let ttl = Duration::from_secs(60);
    let held = lock.try_acquire("job", ttl).await.expect("free");
    assert!(lock.try_acquire("job", ttl).await.is_none());
    held.release().await;
    assert!(lock.try_acquire("job", ttl).await.is_some());
}
