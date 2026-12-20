//! Work shared by several pods over a `DatabaseCache`: compare-and-delete and
//! locks, on every dialect.

#![cfg(all(
    feature = "cache",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

use std::sync::Arc;
use std::time::Duration;

use rustango::cache::distributed_lock::{AcquireError, DistributedLock};
use rustango::cache::{BoxedCache, CacheError, DatabaseCache, StampedCache};
use rustango::sql::{atomic, ExecError, Pool};
use rustango::tri_dialect_test;

#[path = "support/cache_compare_rules.rs"]
mod cache_compare_rules;

async fn noop(_: &Pool) {}

/// One table per scenario: nextest runs them in parallel.
async fn fresh(pool: &Pool, table: &str) -> DatabaseCache {
    let cache = DatabaseCache::new(pool.clone(), table);
    let _ = cache.drop_table().await;
    cache.ensure_table().await.expect("ensure_table");
    cache
}

async fn compare_rules_match_every_backend(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_cmp").await;
    cache_compare_rules::assert_compare_rules(&cache, pool.backend_name()).await;
    let _ = cache.drop_table().await;
}

async fn delete_if_is_one_step(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_cmp_race").await;
    cache_compare_rules::assert_delete_if_is_atomic(&cache, pool.backend_name(), 100).await;
    let _ = cache.drop_table().await;
}

/// Both need their result at once, so a block on the cache's pool refuses
/// them; a lock released there is freed when the block ends, rollback or not.
async fn a_block_on_the_cache_pool(pool: &Pool) {
    let cache: BoxedCache = Arc::new(fresh(pool, "rustango_cache_cmp_block").await);
    let lock = DistributedLock::new(cache.clone());
    let ttl = Duration::from_secs(60);
    for commit in [true, false] {
        let guard = lock.try_acquire("job", ttl).await.expect("free");
        let c = cache.clone();
        let r: Result<(), ExecError> = atomic(pool, |_tx| {
            Box::pin(async move {
                for r in [
                    c.delete_if("k", "v").await,
                    c.touch_if("k", "v", None).await,
                ] {
                    assert!(matches!(r, Err(CacheError::Refused(_))), "{r:?}");
                }
                guard.release().await;
                assert!(c.exists("lock:job").await.unwrap(), "freed in the block");
                if commit {
                    Ok(())
                } else {
                    Err(ExecError::AtomicAborted)
                }
            })
        })
        .await;
        assert_eq!(r.is_ok(), commit);
        assert!(
            !cache.exists("lock:job").await.unwrap(),
            "still held after the block (commit: {commit})"
        );
    }
    let _ = DatabaseCache::new(pool.clone(), "rustango_cache_cmp_block")
        .drop_table()
        .await;
}

/// `acquire` gets the lock of a holder that leaves, or says the time is up.
async fn acquire_waits_then_gives_up(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_acquire").await;
    let ttl = Duration::from_secs(60);
    let (one, two) = (
        DistributedLock::new(Arc::new(cache.clone())),
        DistributedLock::new(Arc::new(cache.clone())),
    );
    let held = one.try_acquire("job", ttl).await.expect("free");
    let r = two.acquire("job", ttl, Duration::from_millis(300)).await;
    assert!(matches!(r, Err(AcquireError::TimedOut)));
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        held.release().await;
    });
    let got = two.acquire("job", ttl, Duration::from_secs(30)).await;
    got.expect("the freed lock").release().await;
    let _ = cache.drop_table().await;
}

/// A wait in a block holds its transaction open, whatever cache the lock uses.
async fn acquire_in_a_block_is_refused(pool: &Pool) {
    let memory: BoxedCache = Arc::new(rustango::cache::InMemoryCache::new());
    let lock = DistributedLock::new(memory);
    let r: Result<(), ExecError> = atomic(pool, |_tx| {
        Box::pin(async move {
            let ttl = Duration::from_secs(60);
            let r = lock.acquire("job", ttl, ttl).await;
            assert!(matches!(r, Err(AcquireError::Refused(_))));
            Ok(())
        })
    })
    .await;
    r.unwrap();
}

/// A request builds its own cache and handle, and finds the values of the last one.
async fn a_cache_built_per_request_keeps_its_values(pool: &Pool) {
    let table = "rustango_cache_per_request";
    let cache = fresh(pool, table).await;
    let request = || {
        let root = Arc::new(DatabaseCache::new(pool.clone(), table));
        StampedCache::<u32>::new(root, "per-request", 10, Duration::from_secs(600))
    };
    for loaded in [1, 2] {
        let c = request();
        let got = c.get_or_load("k", || async { Ok::<_, ExecError>(loaded) });
        assert_eq!(got.await.unwrap(), 1, "loaded again");
    }
    let c = request();
    c.invalidate(pool, "k").await.unwrap();
    let got = c.get_or_load("k", || async { Ok::<_, ExecError>(3) });
    assert_eq!(got.await.unwrap(), 3);
    let _ = cache.drop_table().await;
}

tri_dialect_test! {
    setup: noop,
    scenarios: [
        compare_rules_match_every_backend,
        delete_if_is_one_step,
        a_block_on_the_cache_pool,
        acquire_waits_then_gives_up,
        acquire_in_a_block_is_refused,
        a_cache_built_per_request_keeps_its_values,
    ],
}
