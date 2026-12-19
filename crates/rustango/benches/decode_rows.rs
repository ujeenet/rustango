//! Decode 50 prefetched model rows by column name, by position, and by
//! position with the type check done once, and fetch 50 rows through the
//! ORM, on Postgres (`BENCH_PG_URL`) and MySQL (`BENCH_MY_URL`).
//!
//! `cargo bench -p rustango --no-default-features --features postgres,mysql,testkit --bench decode_rows`

use criterion::{criterion_group, criterion_main, Criterion};
use rustango::prelude::*;
use rustango::sql::sqlx::{self, Connection as _, Row as _};
use rustango::sql::{Auto, Pool};
use rustango::Model;
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static GLOBAL: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

#[derive(Model, Debug, Clone)]
#[rustango(table = "dr_item", app = "decode_rows")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    pub category: i32,
    pub score: i32,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

const SQL: &str = "SELECT id, name, category, score, created_at FROM dr_item ORDER BY score DESC";

async fn seed(url: &str) -> Pool {
    let pool = Pool::connect(url).await.unwrap();
    rustango::testkit::matrix::fresh_table::<Item>(&pool).await;
    let at = chrono::DateTime::from_timestamp(1_700_000_000, 123_456_000).unwrap();
    for i in 0..50 {
        let mut it = Item {
            id: Auto::Unset,
            name: format!("item number {i}"),
            category: 1,
            score: i,
            created_at: at + chrono::Duration::seconds(i64::from(i)),
        };
        it.insert(&pool).await.unwrap();
    }
    pool
}

/// Decode `rows` with `f` in a loop and print allocations per row once.
fn bench_rows<R>(c: &mut Criterion, name: &str, rows: &[R], f: impl Fn(&R) -> Item) {
    let region = Region::new(GLOBAL);
    for r in rows {
        std::hint::black_box(f(r));
    }
    let per_row = region.change().allocations as f64 / rows.len() as f64;
    println!("{name}: {per_row:.1} allocs/row");
    c.bench_function(name, |b| {
        b.iter(|| {
            for r in rows {
                std::hint::black_box(f(r));
            }
        });
    });
}

macro_rules! by_position {
    ($row:expr) => {
        Item {
            id: $row.try_get(0).unwrap(),
            name: $row.try_get(1).unwrap(),
            category: $row.try_get(2).unwrap(),
            score: $row.try_get(3).unwrap(),
            created_at: $row.try_get(4).unwrap(),
        }
    };
}

/// The ORM's typed fetch of all 50 rows.
fn bench_fetch(c: &mut Criterion, rt: &tokio::runtime::Runtime, name: &str, pool: &Pool) {
    let fetch = || async {
        let rows = Item::objects()
            .order_by(Item::score.desc())
            .fetch(pool)
            .await
            .unwrap();
        std::hint::black_box(rows)
    };
    let region = Region::new(GLOBAL);
    rt.block_on(fetch());
    println!("{name}: {} allocs/call", region.change().allocations);
    c.bench_function(name, |b| b.iter(|| rt.block_on(fetch())));
}

macro_rules! types_checked_once {
    ($row:expr) => {
        Item {
            id: $row.try_get_unchecked(0).unwrap(),
            name: $row.try_get_unchecked(1).unwrap(),
            category: $row.try_get_unchecked(2).unwrap(),
            score: $row.try_get_unchecked(3).unwrap(),
            created_at: $row.try_get_unchecked(4).unwrap(),
        }
    };
}

fn decode_rows(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    if let Ok(url) = std::env::var("BENCH_PG_URL") {
        let (pool, rows) = rt.block_on(async {
            let pool = seed(&url).await;
            let mut conn = sqlx::PgConnection::connect(&url).await.unwrap();
            (pool, sqlx::query(SQL).fetch_all(&mut conn).await.unwrap())
        });
        bench_rows(c, "decode_50/postgres/by_name", &rows, |r| {
            <Item as sqlx::FromRow<_>>::from_row(r).unwrap()
        });
        bench_rows(c, "decode_50/postgres/by_position", &rows, |r| {
            by_position!(r)
        });
        bench_rows(c, "decode_50/postgres/types_checked_once", &rows, |r| {
            types_checked_once!(r)
        });
        bench_fetch(c, &rt, "fetch_50/postgres", &pool);
    }
    if let Ok(url) = std::env::var("BENCH_MY_URL") {
        let (pool, rows) = rt.block_on(async {
            let pool = seed(&url).await;
            let mut conn = sqlx::MySqlConnection::connect(&url).await.unwrap();
            (pool, sqlx::query(SQL).fetch_all(&mut conn).await.unwrap())
        });
        bench_rows(c, "decode_50/mysql/by_name", &rows, |r| {
            <Item as sqlx::FromRow<_>>::from_row(r).unwrap()
        });
        bench_rows(c, "decode_50/mysql/by_position", &rows, |r| by_position!(r));
        bench_rows(c, "decode_50/mysql/types_checked_once", &rows, |r| {
            types_checked_once!(r)
        });
        bench_fetch(c, &rt, "fetch_50/mysql", &pool);
    }
}

criterion_group!(benches, decode_rows);
criterion_main!(benches);
