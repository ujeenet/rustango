//! What handing SQL text to the driver costs per statement: a model read,
//! a filtered count and a raw query on in-memory SQLite; with `postgres`,
//! a PG pool's cache identity too.
//!
//! `cargo bench -p rustango --no-default-features --features sqlite --bench sql_text`
//! Prints allocations per call before the timings.

use rustango::prelude::*;
use std::future::Future;

use criterion::{criterion_group, criterion_main, Criterion};
use rustango::core::Model as _;
use rustango::sql::{Auto, CounterPool as _, Pool};
use rustango::Model;
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static GLOBAL: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

#[derive(Model, Debug, Clone)]
#[rustango(table = "st_item", app = "sql_text")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Run `name` once to warm up, then time it; print allocations per call.
fn bench<F, Fut>(c: &mut Criterion, rt: &tokio::runtime::Runtime, name: &str, f: F)
where
    F: Fn() -> Fut,
    Fut: Future,
{
    rt.block_on(f());
    const N: usize = 200;
    let region = Region::new(GLOBAL);
    for _ in 0..N {
        rt.block_on(f());
    }
    let stats = region.change();
    println!(
        "allocs/call {name}: {} ({} bytes)",
        (stats.allocations + stats.reallocations) / N,
        stats.bytes_allocated / N,
    );
    c.bench_function(name, |b| b.iter(|| rt.block_on(f())));
}

fn sql_text(c: &mut Criterion) {
    let rt = runtime();
    let pool = rt.block_on(async {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        rustango::testkit::matrix::fresh_table::<Item>(&pool).await;
        for i in 0..100 {
            let mut it = Item {
                id: Auto::Unset,
                name: format!("n{i}"),
            };
            it.insert(&pool).await.unwrap();
        }
        pool
    });
    bench(c, &rt, "model_get_by_pk", || async {
        let it = Item::find_or_fail(42_i64, &pool).await.unwrap();
        assert_eq!(it.name, "n41");
    });
    bench(c, &rt, "model_count_filtered", || async {
        let n = Item::objects()
            .filter("name", "n7")
            .count(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1);
    });
    bench(c, &rt, "raw_query_literal", || async {
        let rows: Vec<(i64,)> = rustango::sql::raw_query_pool("SELECT 1", vec![], &pool)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
    });
    let _ = Item::SCHEMA;
    // A PG pool's cache identity reads `hostaddr` back from the options' URL.
    #[cfg(feature = "postgres")]
    {
        let _guard = rt.enter();
        let pg = Pool::Postgres(
            rustango::sql::sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://u@db.internal:5432/app?hostaddr=10.0.0.5")
                .unwrap(),
        );
        bench(c, &rt, "pg_scope_key", || {
            let k = std::hint::black_box(&pg).scope_key();
            async move { std::hint::black_box(k) }
        });
    }
}

criterion_group!(benches, sql_text);
criterion_main!(benches);
