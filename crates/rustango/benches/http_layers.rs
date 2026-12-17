//! Per-request cost of the default non-DB layers, and of the token draw
//! behind the CSP nonce and request id.
//!
//! `cargo bench -p rustango --no-default-features --features sqlite,manage,csp-nonce --bench http_layers`

use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use axum::Router;
use criterion::{criterion_group, criterion_main, Criterion};
use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt as _};
use rustango::middleware::csp_nonce::{CspNonceLayer, CspNonceRouterExt as _};
use rustango::middleware::request_id::{RequestIdLayer, RequestIdRouterExt as _};
use rustango::middleware::security_headers::{SecurityHeadersLayer, SecurityHeadersRouterExt as _};
use rustango::middleware::tracing_layer::TracingLayer;
use tower::ServiceExt as _;

fn http_layers(c: &mut Criterion) {
    // The nonce and request id draw from `thread_rng`.
    c.bench_function("thread_rng_16", |b| {
        use rand::RngCore as _;
        b.iter(|| {
            let mut buf = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut buf);
            std::hint::black_box(buf)
        });
    });
    c.bench_function("os_rng_16_baseline", |b| {
        use rand::RngCore as _;
        b.iter(|| {
            let mut buf = [0u8; 16];
            rand::rngs::OsRng.fill_bytes(&mut buf);
            std::hint::black_box(buf)
        });
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let app = rustango::server::catch_panics(Router::new().route("/", get(|| async { "ok" })))
        .security_headers(SecurityHeadersLayer::strict())
        .csp_nonce(CspNonceLayer::default())
        .request_id(RequestIdLayer::default());
    c.bench_function("default_layers_plaintext", |b| {
        b.iter(|| {
            let req = Request::builder().uri("/").body(Body::empty()).unwrap();
            std::hint::black_box(rt.block_on(app.clone().oneshot(req)).unwrap())
        });
    });

    // The serve path's stack: span, an `Extension` like the pool, the access log.
    let stack = app
        .access_log(AccessLogLayer::default())
        .layer(TracingLayer::new())
        .layer(axum::Extension(7_u64));
    let finalized = stack.clone().with_state::<()>(());
    for (name, app) in [
        ("served_stack", stack),
        ("served_stack_with_state", finalized),
    ] {
        c.bench_function(name, |b| {
            b.iter(|| {
                let req = Request::builder().uri("/?q=1").body(Body::empty()).unwrap();
                std::hint::black_box(rt.block_on(app.clone().oneshot(req)).unwrap())
            });
        });
    }
}

criterion_group!(benches, http_layers);
criterion_main!(benches);
