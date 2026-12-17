//! A 50-row typed fetch plus its JSON body: in-memory SQLite, and Postgres
//! when `BENCH_PG_URL` is set.
//!
//! `cargo bench -p rustango --no-default-features --features sqlite,postgres --bench decode_rows`

use criterion::{criterion_group, criterion_main, Criterion};
use rustango::prelude::*;
use rustango::sql::{Auto, Pool};
use rustango::Model;

#[derive(Model, Debug, Clone, serde::Serialize)]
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

async fn seeded(url: &str) -> Pool {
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

fn decode_rows(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut pools = vec![("sqlite", rt.block_on(seeded("sqlite::memory:")))];
    if let Ok(url) = std::env::var("BENCH_PG_URL") {
        pools.push(("postgres", rt.block_on(seeded(&url))));
    }
    for (name, pool) in &pools {
        c.bench_function(&format!("fetch_50_and_json/{name}"), |b| {
            b.iter(|| {
                rt.block_on(async {
                    let rows = Item::objects()
                        .where_(Item::category.eq(1))
                        .order_by(Item::score.desc())
                        .limit(50)
                        .fetch(pool)
                        .await
                        .unwrap();
                    std::hint::black_box(serde_json::to_vec(&rows).unwrap())
                })
            });
        });
    }
}

criterion_group!(benches, decode_rows);
criterion_main!(benches);
