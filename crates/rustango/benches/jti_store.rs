//! Cost of the spent-token check every bearer and MCP request makes:
//! `DbJtiStore::is_used` for a live token (the common case) and for a
//! revoked one, on a SQLite file and on Postgres when `BENCH_PG_URL`
//! is set. The table is created in that database and dropped after.
//!
//! `BENCH_PG_URL=postgres://… cargo bench -p rustango --features sqlite,tenancy,postgres --bench jti_store`

use criterion::{criterion_group, criterion_main, Criterion};
use rustango::auth::jti_store::JtiStore as _;
use rustango::core::Column as _;
use rustango::sql::{ExistsPool as _, Pool};
use rustango::tenancy::{DbJtiStore, UsedJti};

const ROWS: usize = 10_000;

async fn setup(url: &str) -> Pool {
    let pool = Pool::connect(url).await.expect("connect");
    rustango::testkit::matrix::drop_table(&pool, "rustango_used_jti").await;
    rustango::testkit::create_tables_for::<UsedJti>(&pool)
        .await
        .expect("create table");
    let store = DbJtiStore::new(pool.clone());
    let exp = chrono::Utc::now().timestamp() + 3600;
    for i in 0..ROWS {
        assert!(store.mark_used(&format!("spent-{i}"), exp).await.unwrap());
    }
    pool
}

fn bench_backend(c: &mut Criterion, name: &str, url: &str) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pool = rt.block_on(setup(url));
    let plain = DbJtiStore::new(pool.clone());
    let cached = DbJtiStore::new(pool.clone()).with_spent_cache(1024);
    let mut g = c.benchmark_group(name);
    g.bench_function("is_used_live_token", |b| {
        b.iter(|| assert!(!rt.block_on(plain.is_used("live-token")).unwrap()));
    });
    g.bench_function("is_used_revoked", |b| {
        b.iter(|| assert!(rt.block_on(plain.is_used("spent-42")).unwrap()));
    });
    g.bench_function("cached_is_used_live_token", |b| {
        b.iter(|| assert!(!rt.block_on(cached.is_used("live-token")).unwrap()));
    });
    g.bench_function("cached_is_used_revoked", |b| {
        b.iter(|| assert!(rt.block_on(cached.is_used("spent-42")).unwrap()));
    });
    g.bench_function("query_exists", |b| {
        b.iter(|| {
            rt.block_on(
                UsedJti::objects()
                    .where_(UsedJti::jti.eq("live-token".to_owned()))
                    .exists(&pool),
            )
            .unwrap()
        });
    });
    g.bench_function("query_first", |b| {
        b.iter(|| {
            rt.block_on(
                UsedJti::objects()
                    .where_(UsedJti::jti.is_in(["live-token".to_owned()]))
                    .first(&pool),
            )
            .unwrap()
        });
    });
    g.finish();
    rt.block_on(rustango::testkit::matrix::drop_table(
        &pool,
        "rustango_used_jti",
    ));
}

fn jti_store(c: &mut Criterion) {
    let file = std::env::temp_dir().join(format!("rgo-jti-bench-{}.db", std::process::id()));
    bench_backend(c, "sqlite", &format!("sqlite:{}", file.display()));
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", file.display()));
    }
    if let Ok(url) = std::env::var("BENCH_PG_URL") {
        bench_backend(c, "postgres", &url);
    }
}

criterion_group!(benches, jti_store);
criterion_main!(benches);
