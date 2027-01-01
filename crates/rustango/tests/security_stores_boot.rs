//! Boot names each security store that counts per process, once each.
//! Own binary: the warning state is process-wide.

#![cfg(all(feature = "admin", feature = "runtime", feature = "testkit"))]

use axum::Router;
use rustango::cache;
use std::time::Duration;

use rustango::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt};
use rustango::testkit::CaptureWriter;

#[tokio::test]
async fn boot_warns_once_for_each_per_process_store() {
    let log = CaptureWriter::default();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.clone())
        .finish();
    tracing::subscriber::with_default(sub, || {
        let _app: Router =
            Router::new().rate_limit(RateLimitLayer::global(5, Duration::from_secs(60)));
        assert!(
            !log.contents().contains("counts in this process"),
            "warned before boot"
        );
        cache::warn_weak_stores();
        cache::warn_weak_stores();
    });
    let out = log.contents();
    for store in [
        "account lockout",
        "login per-IP and global limits",
        "rate limiter",
    ] {
        let line = format!("{store} counts in this process only");
        assert_eq!(out.matches(&line).count(), 1, "{store}: {out}");
    }
    assert!(out.contains("rustango::security_stores"), "{out}");
}
