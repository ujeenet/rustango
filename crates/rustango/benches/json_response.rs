//! A 50-row JSON response: `axum::Json` against `rustango::http::Json`.
//!
//! `cargo bench -p rustango --no-default-features --features sqlite,admin --bench json_response`

use axum::response::IntoResponse;
use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;

#[derive(serde::Serialize, Clone)]
struct Item {
    id: i64,
    name: String,
    category: i32,
    score: i32,
    created_at: chrono::DateTime<chrono::Utc>,
}

fn items() -> Vec<Item> {
    let at = chrono::DateTime::from_timestamp(1_700_000_000, 123_456_000).unwrap();
    (0..50)
        .map(|i| Item {
            id: i,
            name: format!("item number {i}"),
            category: (i % 7) as i32,
            score: (i * 37 % 1000) as i32,
            created_at: at + chrono::Duration::seconds(i),
        })
        .collect()
}

fn json_response(c: &mut Criterion) {
    let rows = items();
    let mut g = c.benchmark_group("json_50_items");
    g.bench_function("axum::Json", |b| {
        b.iter(|| black_box(axum::Json(black_box(&rows)).into_response()));
    });
    g.bench_function("rustango::http::Json", |b| {
        b.iter(|| black_box(rustango::http::Json(black_box(&rows)).into_response()));
    });
    g.finish();
}

criterion_group!(benches, json_response);
criterion_main!(benches);
