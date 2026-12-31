//! `RedisCache::delete_prefix` against a live Redis.
//!
//! This file exists because of a bug that shipped in review: `Cache`
//! grew a `delete_prefix` whose default clears the WHOLE cache (safe on
//! a backend that cannot enumerate its keys — under-deleting would let
//! another namespace read a stale entry). `RedisCache` did not override
//! it, and `RedisCache::clear()` is **`FLUSHDB`** — so one tenant's
//! `ScopedCache::clear()` would have wiped every other tenant's
//! entries, every rate-limit counter, and every `lock:*` key, letting
//! two replicas both take a "once per cluster" lock.
//!
//! Nothing caught it: the crate had no Redis tests and CI runs no Redis
//! service, because `cache-redis` is off by default.
//!
//! Reads `REDIS_TEST_URL`; skips silently when unset:
//!
//! ```bash
//! docker run -d -p 6399:6379 redis:7-alpine
//! REDIS_TEST_URL=redis://127.0.0.1:6399/ \
//!   cargo test -p rustango --features cache,cache-redis --test cache_redis_prefix_live
//! ```

#![cfg(feature = "cache-redis")]

use chrono::Utc;
use rustango::auth::jti_store::CacheJtiStore;
use std::sync::Arc;

use rustango::cache::redis_backend::RedisCache;
use rustango::cache::{BoxedCache, Cache, ScopedCache};
use tokio::sync::Mutex;

/// Suite-wide lock. Every test here starts from an empty keyspace, and
/// the reset is `FLUSHDB` — which is global. Without serializing, one
/// test's setup wipes another's data mid-run and they fail in exactly
/// the way a real prefix-delete bug would, which is worse than useless.
fn live_lock() -> &'static Mutex<()> {
    use std::sync::OnceLock;
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

async fn cache() -> Option<RedisCache> {
    let url = std::env::var("REDIS_TEST_URL").ok()?;
    Some(RedisCache::new(&url).await.expect("connect REDIS_TEST_URL"))
}

/// The regression: a scoped clear must delete only its own namespace.
/// Before the `SCAN`-based override this flushed the entire database.
#[tokio::test]
async fn scoped_clear_does_not_flush_other_namespaces() {
    let _g = live_lock().lock().await;
    let Some(redis) = cache().await else {
        return;
    };
    redis.clear().await.expect("start from an empty db");

    let shared: BoxedCache = Arc::new(redis);
    let acme = ScopedCache::new(shared.clone(), "tenant:acme");
    let globex = ScopedCache::new(shared.clone(), "tenant:globex");

    acme.set("stats", "acme-value", None).await.unwrap();
    globex.set("stats", "globex-value", None).await.unwrap();
    // Unscoped keys standing in for the collateral damage FLUSHDB did:
    // a distributed lock and a rate-limit counter.
    shared
        .set("lock:nightly_prune", "held", None)
        .await
        .unwrap();
    shared.set("ratelimit:1.2.3.4", "7", None).await.unwrap();

    acme.clear().await.expect("scoped clear");

    assert_eq!(
        acme.get("stats").await.unwrap(),
        None,
        "acme's own key goes"
    );
    assert_eq!(
        globex.get("stats").await.unwrap().as_deref(),
        Some("globex-value"),
        "another tenant's entry must survive — this is the FLUSHDB regression"
    );
    assert_eq!(
        shared.get("lock:nightly_prune").await.unwrap().as_deref(),
        Some("held"),
        "a distributed lock must survive a tenant's cache invalidation"
    );
    assert_eq!(
        shared.get("ratelimit:1.2.3.4").await.unwrap().as_deref(),
        Some("7"),
        "rate-limit counters must survive a tenant's cache invalidation"
    );

    shared.clear().await.ok();
}

/// The cursor loop must delete every match, not just the first `COUNT`
/// batch — `SCAN` returns an arbitrary number of keys per call and a
/// non-zero cursor means "keep going".
#[tokio::test]
async fn delete_prefix_sweeps_past_one_scan_batch() {
    let _g = live_lock().lock().await;
    let Some(redis) = cache().await else {
        return;
    };
    redis.clear().await.expect("start from an empty db");

    // Comfortably more than the COUNT hint (512) so the loop must
    // iterate, plus a decoy namespace that must be untouched.
    for i in 0..1500 {
        redis
            .set(&format!("tenant:bulk:{i}"), "x", None)
            .await
            .unwrap();
    }
    redis.set("tenant:keep:0", "y", None).await.unwrap();

    redis.delete_prefix("tenant:bulk:").await.expect("sweep");

    for i in [0, 500, 999, 1499] {
        assert_eq!(
            redis.get(&format!("tenant:bulk:{i}")).await.unwrap(),
            None,
            "key {i} survived the sweep — the cursor loop stopped early"
        );
    }
    assert_eq!(
        redis.get("tenant:keep:0").await.unwrap().as_deref(),
        Some("y")
    );

    redis.clear().await.ok();
}

/// `MATCH` takes a glob. An unescaped `*` or `?` in the prefix would
/// match beyond its own namespace.
#[tokio::test]
async fn delete_prefix_escapes_glob_metacharacters() {
    let _g = live_lock().lock().await;
    let Some(redis) = cache().await else {
        return;
    };
    redis.clear().await.expect("start from an empty db");

    redis.set("a*b:key", "literal-star", None).await.unwrap();
    redis.set("axxb:key", "would-match", None).await.unwrap();
    redis.set("q?:key", "literal-question", None).await.unwrap();
    redis.set("qZ:key", "would-match", None).await.unwrap();

    redis.delete_prefix("a*b:").await.unwrap();
    assert_eq!(redis.get("a*b:key").await.unwrap(), None);
    assert_eq!(
        redis.get("axxb:key").await.unwrap().as_deref(),
        Some("would-match"),
        "`*` must be escaped, not treated as a glob wildcard"
    );

    redis.delete_prefix("q?:").await.unwrap();
    assert_eq!(redis.get("q?:key").await.unwrap(), None);
    assert_eq!(
        redis.get("qZ:key").await.unwrap().as_deref(),
        Some("would-match"),
        "`?` must be escaped, not treated as a single-character wildcard"
    );

    redis.clear().await.ok();
}

/// An empty keyspace must not error, and must not fall back to a flush.
#[tokio::test]
async fn delete_prefix_on_no_matches_is_a_noop() {
    let _g = live_lock().lock().await;
    let Some(redis) = cache().await else {
        return;
    };
    redis.clear().await.expect("start from an empty db");

    redis.set("untouched", "v", None).await.unwrap();
    redis.delete_prefix("nothing-here:").await.expect("noop");
    assert_eq!(redis.get("untouched").await.unwrap().as_deref(), Some("v"));

    redis.clear().await.ok();
}

/// Bytes go to Redis raw, not base64, through a scope too.
#[tokio::test]
async fn bytes_are_stored_raw() {
    let _g = live_lock().lock().await;
    let Some(redis) = cache().await else {
        return;
    };
    redis.clear().await.expect("start from an empty db");
    let shared: BoxedCache = Arc::new(redis);
    let acme = ScopedCache::new(shared.clone(), "tenant:acme");

    let raw: &[u8] = b"\xff\x00page\xfe";
    acme.set_bytes("bin", raw, Some(std::time::Duration::from_secs(60)))
        .await
        .unwrap();
    assert_eq!(acme.get_bytes("bin").await.unwrap().as_deref(), Some(raw));
    acme.set_bytes("txt", b"plain", None).await.unwrap();
    let key = format!("{}txt", acme.prefix());
    assert_eq!(shared.get(&key).await.unwrap().as_deref(), Some("plain"));
    assert_eq!(acme.get_bytes("none").await.unwrap(), None);

    shared.clear().await.ok();
}

/// One batched delete removes exactly the keys each prefix would, not the
/// other keys its shared `MATCH` pattern also returns.
#[tokio::test]
async fn delete_prefixes_deletes_exactly_each_prefix() {
    let _g = live_lock().lock().await;
    let Some(redis) = cache().await else {
        return;
    };
    redis.clear().await.expect("start from an empty db");
    let gone = ["a:#org:1:x:k", "b:#org:1:x:k", "b:#org:1:x:[*]"];
    let kept = ["c:#org:1:x:k", "a:#org:1:xx", "#org:1:x:", "zz"];
    for k in gone.iter().chain(&kept) {
        redis.set(k, "v", None).await.unwrap();
    }
    let prefixes = ["a:#org:1:x:", "b:#org:1:x:"];
    redis.delete_prefixes(&prefixes).await.expect("delete");
    for k in gone {
        assert_eq!(redis.get(k).await.unwrap(), None, "{k} kept");
    }
    for k in kept {
        assert!(redis.get(k).await.unwrap().is_some(), "{k} deleted");
    }
    redis.clear().await.ok();
}

/// The cache JTI store on Redis: an id is spent once across two stores
/// (`SET NX`), out of reach of app keys, and looked up with one `MGET`.
#[tokio::test]
async fn the_cache_jti_store_is_single_use_and_apart_from_app_keys() {
    use rustango::auth::jti_store::JtiStore as _;
    let _g = live_lock().lock().await;
    let Some(redis) = cache().await else {
        return;
    };
    redis.clear().await.expect("start from an empty db");
    let root: BoxedCache = Arc::new(redis);
    let exp = Utc::now().timestamp() + 60;
    let (a, b) = (
        CacheJtiStore::new(root.clone()).unwrap(),
        CacheJtiStore::new(root.clone()).unwrap(),
    );
    assert!(a.mark_used("r1", exp).await.unwrap());
    assert!(!b.mark_used("r1", exp).await.unwrap(), "a replay");
    assert!(b.any_used(&["x", "r1"]).await.unwrap());
    assert!(!b.any_used(&["x", "y"]).await.unwrap());
    assert!(!b.is_process_local());
    let (x, y) = tokio::join!(a.mark_used("race", exp), b.mark_used("race", exp));
    assert!(x.unwrap() ^ y.unwrap(), "exactly one wins");
    // An app's `jti:` keys are not the spent ids.
    root.delete("jti:r1").await.unwrap();
    root.delete_prefix("jti:").await.unwrap();
    assert!(a.is_used("r1").await.unwrap());
    assert!(root.exists("~jti:r1").await.unwrap());
    let both = root.get_many(&["~jti:r1", "~jti:nope"]).await.unwrap();
    assert_eq!(both.len(), 1);
    assert!(both.contains_key("~jti:r1"));
}

/// A tenant's spent ids are its own, and its purge drops only them.
#[cfg(feature = "tenancy")]
#[tokio::test]
async fn the_cache_jti_store_is_per_tenant() {
    use rustango::auth::jti_store::JtiStore as _;
    use rustango::cache::CacheScope;
    use rustango::core::tenant::TenantSlug;
    let _g = live_lock().lock().await;
    let Some(redis) = cache().await else {
        return;
    };
    redis.clear().await.expect("start from an empty db");
    let root: BoxedCache = Arc::new(redis);
    let exp = Utc::now().timestamp() + 60;
    let global = CacheJtiStore::new(root.clone()).unwrap();
    assert!(global.mark_used("r1", exp).await.unwrap());
    let acme = CacheScope::for_tenant(root.clone(), &TenantSlug::new(1, "acme"));
    let globex = CacheScope::for_tenant(root.clone(), &TenantSlug::new(2, "globex"));
    let of = |s: &CacheScope| CacheJtiStore::in_scope(s).unwrap();
    assert!(of(&acme).mark_used("r2", exp).await.unwrap());
    assert!(!of(&globex).is_used("r2").await.unwrap());
    assert!(of(&globex).mark_used("r2", exp).await.unwrap());
    acme.purge().await.unwrap();
    assert!(!of(&acme).is_used("r2").await.unwrap());
    assert!(of(&globex).is_used("r2").await.unwrap());
    assert!(global.is_used("r1").await.unwrap());
}
