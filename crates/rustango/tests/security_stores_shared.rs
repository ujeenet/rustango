//! With a shared cache installed, the default lockout and login limits
//! count in it and boot names no per-process store. Own binary: it sets
//! the process-wide shared cache.

#![cfg(all(
    feature = "admin",
    feature = "sqlite",
    feature = "runtime",
    feature = "testkit"
))]

use std::sync::Arc;
use std::time::Duration;

use rustango::auth::{account_lockout, login_throttle};
use rustango::cache::DatabaseCache;
use rustango::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt};
use rustango::testkit::CaptureWriter;

#[tokio::test]
async fn the_shared_cache_backs_the_stores_and_boot_stays_quiet() {
    let pool = rustango::sql::Pool::connect("sqlite::memory:")
        .await
        .unwrap();
    let cache = DatabaseCache::new(pool, "rustango_cache");
    cache.ensure_table().await.unwrap();
    assert!(rustango::cache::configure_shared(Arc::new(cache)));

    assert!(!account_lockout::shared().is_process_local());
    assert!(!login_throttle::shared().is_process_local());

    let log = CaptureWriter::default();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.clone())
        .finish();
    tracing::subscriber::with_default(sub, || {
        let _app: axum::Router =
            axum::Router::new().rate_limit(RateLimitLayer::global(5, Duration::from_secs(60)));
        rustango::cache::warn_weak_stores();
    });
    let out = log.contents();
    assert!(!out.contains("counts in this process"), "{out}");
}
