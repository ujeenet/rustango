//! Permits and stamped values on the `rustango_cache` table that `migrate`
//! makes for each tenant: every dialect, both tenant modes.

#![cfg(all(feature = "tenancy", feature = "cache", feature = "testkit"))]

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use rustango::cache::distributed_lock::AcquireError;
use rustango::cache::semaphore::{Permit, SemaphoreError, MIN_TTL};
use rustango::cache::{BoxedCache, CacheScope, DatabaseCache, ScopedCache, StampedCache};
use rustango::sql::{atomic, ExecError, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::two_tenants_test;

const THREE: NonZeroU32 = NonZeroU32::new(3).unwrap();
const AGE: Duration = Duration::from_secs(600);

/// The tenant's own table, as a worker uses it. No `ensure_table`: `migrate`
/// made it. Each call builds its own cache, as each request does.
async fn request<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> (Pool, CacheScope) {
    let pool = tt.pool(side).await.unwrap();
    let root: BoxedCache = Arc::new(DatabaseCache::new(pool.clone(), "rustango_cache"));
    let scope = CacheScope::for_tenant(root, &tt.tenant_slug(side));
    (pool, scope)
}

/// As [`request`], in another process: the wrapper keeps the values apart
/// while the stamps stay in the same table.
async fn process<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> (Pool, CacheScope) {
    let pool = tt.pool(side).await.unwrap();
    let root: BoxedCache = Arc::new(DatabaseCache::new(pool.clone(), "rustango_cache"));
    let root = ScopedCache::new(root, "process").boxed();
    let scope = CacheScope::for_tenant(root, &tt.tenant_slug(side));
    (pool, scope)
}

/// Racing callers of two processes never hold more than the permits, and the
/// other tenant has its own.
async fn no_more_holders_than_permits<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.assert_not_in_registry("rustango_cache").await;
    let one = request(tt, Side::A).await.1;
    let two = request(tt, Side::A).await.1;
    let mut calls = tokio::task::JoinSet::new();
    for i in 0..12 {
        let scope = if i % 2 == 0 { &one } else { &two };
        let s = scope.semaphore("api", THREE, MIN_TTL).unwrap();
        calls.spawn(async move { s.try_acquire().await });
    }
    let mut held: Vec<Permit> = Vec::new();
    while let Some(r) = calls.join_next().await {
        match r.unwrap() {
            Ok(p) => held.push(p),
            Err(SemaphoreError::Full) => {}
            Err(e) => panic!("{e}"),
        }
    }
    assert!((1..=3).contains(&held.len()), "{} holders", held.len());
    let s = one.semaphore("api", THREE, MIN_TTL).unwrap();
    while held.len() < 3 {
        held.push(s.try_acquire().await.expect("a free permit"));
    }
    assert!(matches!(s.try_acquire().await, Err(SemaphoreError::Full)));

    let other = request(tt, Side::B).await.1;
    let other = other.semaphore("api", THREE, MIN_TTL).unwrap();
    other
        .try_acquire()
        .await
        .expect("another tenant")
        .release()
        .await;

    held.pop().unwrap().release().await;
    held.push(s.try_acquire().await.expect("a released permit"));
}

/// A wait would keep the block's transaction open, so it is refused; so is
/// any permit on the block's own pool.
async fn a_block_gives_no_permit_and_no_wait<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, scope) = request(tt, Side::A).await;
    let memory: BoxedCache = Arc::new(rustango::cache::InMemoryCache::new());
    let elsewhere = CacheScope::for_tenant(memory, &tt.tenant_slug(Side::A));
    let r: Result<(), ExecError> = atomic(&pool, |_tx| {
        Box::pin(async move {
            let wait = Duration::from_secs(30);
            let s = scope.semaphore("api", THREE, MIN_TTL).unwrap();
            for r in [s.try_acquire().await, s.acquire(wait).await] {
                assert!(matches!(r, Err(SemaphoreError::Refused(_))), "{r:?}");
            }
            for scope in [&scope, &elsewhere] {
                let r = scope.locks().acquire("job", MIN_TTL, wait).await;
                assert!(matches!(r, Err(AcquireError::Refused(_))));
            }
            Ok(())
        })
    })
    .await;
    r.unwrap();
}

async fn read(c: &StampedCache<u32>, loads: &Arc<AtomicU32>) -> u32 {
    c.get_or_load("k", || async {
        Ok::<_, ExecError>(loads.fetch_add(1, SeqCst) + 1)
    })
    .await
    .unwrap()
}

/// A rollback changes no stamp, a commit does, and nothing read inside the
/// block is kept.
async fn a_stamp_changes_with_the_commit_only<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, scope) = process(tt, Side::A).await;
    let here = scope.stamped::<u32>("c", 10, AGE);
    let there = process(tt, Side::A).await.1.stamped::<u32>("c", 10, AGE);
    let other = process(tt, Side::B).await.1.stamped::<u32>("c", 10, AGE);
    let loads = Arc::new(AtomicU32::new(0));
    assert_eq!(read(&here, &loads).await, 1);
    assert_eq!(read(&there, &loads).await, 2);
    assert_eq!(read(&other, &loads).await, 3);

    let mut next = 4;
    for commit in [false, true] {
        let (c, p, l) = (here.clone(), pool.clone(), loads.clone());
        let r: Result<(), ExecError> = atomic(&pool, |_tx| {
            Box::pin(async move {
                c.invalidate(&p, "k").await.unwrap();
                assert_eq!(read(&c, &l).await, next, "a block always loads");
                if commit {
                    Ok(())
                } else {
                    Err(ExecError::AtomicAborted)
                }
            })
        })
        .await;
        assert_eq!(r.is_ok(), commit);
        next += 1;
        if commit {
            // The stamp is written right after the commit, on its own task.
            let mut tries = 0;
            while read(&there, &loads).await == 2 {
                tries += 1;
                assert!(tries < 200, "the other process keeps the old value");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(read(&here, &loads).await > 4, "kept a value of the block");
        } else {
            assert_eq!(read(&here, &loads).await, 1);
            assert_eq!(read(&there, &loads).await, 2);
        }
    }
    assert_eq!(read(&other, &loads).await, 3, "told the other tenant");
}

/// Requests of one tenant find each other's values, and never another tenant's.
async fn requests_share_values_per_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let loads = Arc::new(AtomicU32::new(0));
    for (side, want) in [(Side::A, 1), (Side::A, 1), (Side::B, 2), (Side::B, 2)] {
        let c = request(tt, side).await.1.stamped::<u32>("shared", 10, AGE);
        assert_eq!(read(&c, &loads).await, want);
    }
}

two_tenants_test! {
    scenarios: [
        no_more_holders_than_permits,
        a_block_gives_no_permit_and_no_wait,
        a_stamp_changes_with_the_commit_only,
        requests_share_values_per_tenant,
    ],
}
