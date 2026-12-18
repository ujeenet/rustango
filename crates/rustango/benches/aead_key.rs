//! Cost of one seal and one open under `RUSTANGO_SECRET_KEY`, and of
//! opening a value sealed under `RUSTANGO_SECRET_KEY_PREVIOUS` while the
//! current key is set: the rotation case, which alternates both keys.
//!
//! `cargo bench -p rustango --features casts --bench aead_key`

use criterion::{criterion_group, criterion_main, Criterion};
use rustango::orm::casts::{CastValue as _, EncryptedString};

const CURRENT: &str = "bench-current-key-0123456789abcdef0123456789";
const PREVIOUS: &str = "bench-previous-key-0123456789abcdef012345678";

fn bench(c: &mut Criterion) {
    let link = "https://example.com/reset/token".to_owned();
    std::env::set_var("RUSTANGO_SECRET_KEY", PREVIOUS);
    let old = EncryptedString::to_db(&link);
    std::env::set_var("RUSTANGO_SECRET_KEY", CURRENT);
    std::env::set_var("RUSTANGO_SECRET_KEY_PREVIOUS", PREVIOUS);
    let new = EncryptedString::to_db(&link);
    let mut g = c.benchmark_group("aead_key");
    g.bench_function("seal", |b| b.iter(|| EncryptedString::to_db(&link)));
    g.bench_function("open_current", |b| {
        b.iter(|| EncryptedString::from_db(&new).unwrap())
    });
    g.bench_function("open_previous", |b| {
        b.iter(|| EncryptedString::from_db(&old).unwrap())
    });
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
