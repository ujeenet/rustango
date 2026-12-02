//! Cost of finding the open `atomic` block on a pool: what every pool
//! statement pays before it runs, outside a block and inside one.
//!
//! `cargo bench -p rustango --features sqlite --bench atomic_route`

use criterion::{criterion_group, criterion_main, Criterion};
use rustango::sql::{atomic, in_atomic, ExecError, Pool};

fn atomic_route(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pool = rt.block_on(Pool::connect("sqlite::memory:")).unwrap();
    c.bench_function("route_outside_a_block", |b| {
        b.iter(|| std::hint::black_box(in_atomic(std::hint::black_box(&pool))));
    });
    // Timed inside the block: the begin and commit stay out of the figure.
    c.bench_function("route_inside_a_block", |b| {
        b.iter_custom(|iters| {
            let q = pool.clone();
            rt.block_on(atomic(&pool, move |_tx| {
                Box::pin(async move {
                    let start = std::time::Instant::now();
                    for _ in 0..iters {
                        std::hint::black_box(in_atomic(std::hint::black_box(&q)));
                    }
                    Ok::<_, ExecError>(start.elapsed())
                })
            }))
            .unwrap()
        });
    });
}

criterion_group!(benches, atomic_route);
criterion_main!(benches);
