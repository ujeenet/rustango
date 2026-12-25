//! `DatabaseCache::incr` is one atomic upsert on every dialect (#1871):
//! parallel increments are never lost, and the TTL is set only on insert.
//! Also `purge_expired` batching (#1906).

#![cfg(all(
    feature = "cache",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use rustango::cache::db_backend::PURGE_BATCH;
use rustango::cache::{Cache, DatabaseCache};
use rustango::core::SqlValue;
use rustango::sql::{raw_execute_pool, raw_query_pool, Pool};
use rustango::testkit::assertions::QueryCounter;
use rustango::tri_dialect_test;

#[path = "support/cache_incr_parity.rs"]
mod cache_incr_parity;

async fn noop(_: &Pool) {}

/// Counter and text rules match every other backend.
async fn incr_rules_match_every_backend(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_incr_parity").await;
    cache_incr_parity::assert_incr_rules(&cache, pool.backend_name()).await;
    let _ = cache.drop_table().await;
}

/// One table per scenario: nextest runs them in parallel.
async fn fresh(pool: &Pool, table: &str) -> DatabaseCache {
    let cache = DatabaseCache::new(pool.clone(), table);
    let _ = cache.drop_table().await;
    cache.ensure_table().await.expect("ensure_table");
    cache
}

/// Parallel failed logins must each count: every caller sees its own value.
async fn parallel_incr_loses_nothing(pool: &Pool) {
    let cache = Arc::new(fresh(pool, "rustango_cache_incr_par").await);
    const N: i64 = 32;
    let mut handles = Vec::new();
    for _ in 0..N {
        let c = Arc::clone(&cache);
        handles.push(tokio::spawn(async move {
            c.incr("lockout:uid:1", 1, Some(Duration::from_secs(60)))
                .await
                .expect("incr")
        }));
    }
    let mut seen = BTreeSet::new();
    for h in handles {
        seen.insert(h.await.unwrap());
    }
    assert_eq!(
        cache.get("lockout:uid:1").await.unwrap().as_deref(),
        Some(N.to_string().as_str()),
        "lost updates"
    );
    assert_eq!(seen, (1..=N).collect::<BTreeSet<_>>(), "duplicate returns");
    let _ = cache.drop_table().await;
}

/// Parallel spends of 3 under a cap of 10: three fit, and a refused one
/// never shows in the count another caller gets.
async fn parallel_incr_within_stays_under_the_cap(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_incr_within").await;
    let handles: Vec<_> = (0..12)
        .map(|_| {
            let cache = cache.clone();
            tokio::spawn(async move { cache.incr_within("w", 3, 10, None).await.unwrap() })
        })
        .collect();
    let mut seen = Vec::new();
    for h in handles {
        seen.extend(h.await.unwrap());
    }
    seen.sort_unstable();
    assert_eq!(seen, [3, 6, 9]);
    assert_eq!(cache.get("w").await.unwrap().as_deref(), Some("9"));
    let _ = cache.drop_table().await;
}

/// The TTL is set when the counter is created, not moved by later calls;
/// an expired counter starts again, and a non-integer value counts as 0.
async fn incr_ttl_and_reset(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_incr_ttl").await;
    let short = Some(Duration::from_millis(300));
    assert_eq!(cache.incr("w", 2, short).await.unwrap(), 2);
    assert_eq!(
        cache
            .incr("w", 3, Some(Duration::from_secs(60)))
            .await
            .unwrap(),
        5
    );
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(cache.get("w").await.unwrap(), None, "TTL was extended");
    assert_eq!(cache.incr("w", 4, short).await.unwrap(), 4, "expired reset");

    assert_eq!(cache.incr("forever", -3, None).await.unwrap(), -3);
    assert_eq!(cache.incr("forever", 1, None).await.unwrap(), -2);

    cache.set("junk", "abc", None).await.unwrap();
    assert_eq!(cache.incr("junk", 2, None).await.unwrap(), 2);
    let _ = cache.drop_table().await;
}

/// An i64 overflow is an error on every dialect and leaves the counter alone.
async fn incr_overflow_is_an_error(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_incr_ovf").await;
    let big = "999999999999999999";
    cache.set("n", big, None).await.unwrap();
    let err = cache.incr("n", i64::MAX, None).await.unwrap_err();
    assert!(err.to_string().contains("out of range"), "{err}");
    assert_eq!(cache.get("n").await.unwrap().as_deref(), Some(big));
    let _ = cache.drop_table().await;
}

/// 19-digit counters keep counting; the i64 edges are an error, not a reset.
async fn incr_covers_the_full_i64_range(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_incr_i64").await;
    cache.set("n", "999999999999999999", None).await.unwrap();
    assert_eq!(cache.incr("n", 1, None).await.unwrap(), 10i64.pow(18));
    assert_eq!(cache.incr("n", 1, None).await.unwrap(), 10i64.pow(18) + 1);

    cache
        .set("max", &(i64::MAX - 1).to_string(), None)
        .await
        .unwrap();
    assert_eq!(cache.incr("max", 1, None).await.unwrap(), i64::MAX);
    let err = cache.incr("max", 1, None).await.unwrap_err();
    assert!(err.to_string().contains("out of range"), "{err}");
    let max = i64::MAX.to_string();
    assert_eq!(cache.get("max").await.unwrap(), Some(max));

    cache
        .set("min", &(i64::MIN + 1).to_string(), None)
        .await
        .unwrap();
    assert_eq!(cache.decr("min", 1, None).await.unwrap(), i64::MIN);
    let err = cache.decr("min", 1, None).await.unwrap_err();
    assert!(err.to_string().contains("out of range"), "{err}");
    let min = i64::MIN.to_string();
    assert_eq!(cache.get("min").await.unwrap(), Some(min));

    // Past i64: not an integer, so it counts as 0.
    cache.set("big", "9223372036854775808", None).await.unwrap();
    assert_eq!(cache.incr("big", 2, None).await.unwrap(), 2);
    let _ = cache.drop_table().await;
}

/// `purge_expired` deletes in bounded batches, keeps live rows, and
/// `ensure_table` adds the `expires` index it scans by (#1906).
async fn purge_is_batched_and_indexed(pool: &Pool) {
    let table = "rustango_cache_purge";
    let cache = fresh(pool, table).await.purge_every(0);
    cache
        .ensure_table()
        .await
        .expect("ensure_table is idempotent");
    let batch = usize::try_from(PURGE_BATCH).unwrap();
    for i in 0..2 * batch + 5 {
        let ttl = Some(Duration::from_millis(1));
        cache.set(&format!("old{i}"), "v", ttl).await.unwrap();
    }
    cache.set("forever", "v", None).await.unwrap();
    let live = Some(Duration::from_secs(60));
    cache.set("live", "v", live).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (purged, statements) = QueryCounter::scope(async {
        let n = cache.purge_expired().await.unwrap();
        (n, QueryCounter::current())
    })
    .await;
    assert_eq!(purged, 2 * PURGE_BATCH + 5);
    assert_eq!(statements, 3, "one DELETE per batch");
    assert!(cache.exists("forever").await.unwrap());
    assert!(cache.exists("live").await.unwrap());

    assert_eq!(index_count(pool, format!("{table}_expires_idx")).await, 1);
    let _ = cache.drop_table().await;
}

/// Writes purge expired rows on their own, so keys nobody reads again do not pile up.
async fn writes_purge_expired_rows(pool: &Pool) {
    for (every, left) in [(4, 1), (0, 4)] {
        let table = format!("rustango_cache_autopurge_{every}");
        let cache = fresh(pool, &table).await.purge_every(every);
        for i in 0..3 {
            let ttl = Some(Duration::from_millis(1));
            cache.set(&format!("old{i}"), "v", ttl).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(row_count(pool, &table).await, 3);
        // The fourth write runs one purge batch; `0` never purges.
        cache.set("live", "v", None).await.unwrap();
        assert_eq!(row_count(pool, &table).await, left, "purge_every({every})");
        assert!(cache.exists("live").await.unwrap());
        let _ = cache.drop_table().await;
    }
}

async fn row_count(pool: &Pool, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {}", pool.dialect().quote_ident(table));
    let rows: Vec<(i64,)> = raw_query_pool(&sql, vec![], pool).await.unwrap();
    rows[0].0
}

async fn index_count(pool: &Pool, index: String) -> i64 {
    let sql = match pool.dialect().kind() {
        rustango::sql::DialectKind::Postgres => {
            "SELECT COUNT(*) FROM pg_indexes WHERE indexname = $1"
        }
        rustango::sql::DialectKind::Mysql => {
            "SELECT COUNT(*) FROM information_schema.statistics \
             WHERE table_schema = DATABASE() AND index_name = ?"
        }
        rustango::sql::DialectKind::Sqlite => {
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?"
        }
        _ => unreachable!("unhandled variant"),
    };
    let rows: Vec<(i64,)> = raw_query_pool(sql, vec![SqlValue::String(index)], pool)
        .await
        .unwrap();
    rows[0].0
}

/// A failed `expires` index (here: the name is a view) still leaves a usable `ensure_table`.
async fn index_failure_is_not_fatal(pool: &Pool) {
    let table = "rustango_cache_idx_view";
    let cache = DatabaseCache::new(pool.clone(), table);
    let _ = cache.drop_table().await;
    let quoted = pool.dialect().quote_ident(table);
    let _ = raw_execute_pool(&format!("DROP VIEW IF EXISTS {quoted}"), vec![], pool).await;
    raw_execute_pool(
        &format!("CREATE VIEW {quoted} AS SELECT 1 AS expires"),
        vec![],
        pool,
    )
    .await
    .unwrap();
    let result = cache.ensure_table().await;
    raw_execute_pool(&format!("DROP VIEW {quoted}"), vec![], pool)
        .await
        .unwrap();
    result.expect("index failure must not fail ensure_table");
}

/// Long table names get a short, distinct `expires` index on every backend.
async fn long_table_names_get_distinct_indexes(pool: &Pool) {
    let base = "rustango_cache_with_a_table_name_long_enough_to_pass_limits";
    let (a, b) = (format!("{base}_a"), format!("{base}_b"));
    let (ca, cb) = (fresh(pool, &a).await, fresh(pool, &b).await);
    let (ia, ib) = (ca.expires_index(), cb.expires_index());
    assert!(ia.len() <= 63 && ia != ib, "{ia} / {ib}");
    for (cache, index) in [(&ca, ia), (&cb, ib)] {
        assert_eq!(index_count(pool, index).await, 1, "expires index");
        let _ = cache.drop_table().await;
    }
}

/// #2300 — `touch` extends a live row only; a missing or expired one stays gone.
async fn touch_extends_only_live_rows(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_touch").await;
    assert!(!cache.touch("absent", None).await.unwrap());
    assert_eq!(
        cache.get("absent").await.unwrap(),
        None,
        "touch created a row"
    );

    // Wide window: the touch must land before 1.5s even on a slow CI MySQL.
    cache
        .set("live", "v", Some(Duration::from_millis(1500)))
        .await
        .unwrap();
    assert!(cache
        .touch("live", Some(Duration::from_secs(60)))
        .await
        .unwrap());
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert_eq!(cache.get("live").await.unwrap().as_deref(), Some("v"));

    cache
        .set("old", "v", Some(Duration::from_millis(50)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !cache.touch("old", None).await.unwrap(),
        "expired row touched"
    );
    assert_eq!(cache.get("old").await.unwrap(), None);

    // An unchanged `expires` still reports the row (MySQL counts changed rows by default).
    cache.set("forever", "v", None).await.unwrap();
    assert!(cache.touch("forever", None).await.unwrap());
    let _ = cache.drop_table().await;
}

/// `replace` updates a live row only; absent, expired and deleted rows stay gone.
async fn replace_writes_only_live_rows(pool: &Pool) {
    let cache = fresh(pool, "rustango_cache_replace").await;
    cache_incr_parity::assert_replace_rules(&cache, pool.backend_name()).await;
    let _ = cache.drop_table().await;
}

tri_dialect_test! {
    setup: noop,
    scenarios: [
        replace_writes_only_live_rows,
        touch_extends_only_live_rows,
        parallel_incr_loses_nothing,
        parallel_incr_within_stays_under_the_cap,
        incr_ttl_and_reset,
        incr_overflow_is_an_error,
        incr_covers_the_full_i64_range,
        incr_rules_match_every_backend,
        purge_is_batched_and_indexed,
        writes_purge_expired_rows,
        index_failure_is_not_fatal,
        long_table_names_get_distinct_indexes,
    ],
}
