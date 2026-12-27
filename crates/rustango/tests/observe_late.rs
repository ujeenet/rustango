//! An observer that comes too late, and none at all. One test: both are about
//! the state of the whole process.

#![cfg(all(
    feature = "cache",
    feature = "email",
    feature = "jobs-postgres",
    feature = "manage",
    feature = "runtime",
    feature = "sqlite",
    feature = "storage",
    feature = "testkit"
))]

use std::sync::Arc;
use std::time::Duration;

use rustango::cache::{self, BoxedCache, InMemoryCache};
use rustango::email::{self, BoxedMailer, NullMailer};
use rustango::jobs::{DatabaseJobQueue, JobQueue as _};
use rustango::observe::{self, End, InstallError, Observer, Work};
use rustango::storage::{self, BoxedStorage, InMemoryStorage};
use rustango::testkit::CaptureWriter;

struct Quiet;

impl Observer for Quiet {
    fn begin(&self, _: &Work<'_>) -> tracing::Span {
        tracing::Span::none()
    }
    fn end(&self, _: &tracing::Span, end: &End) {
        panic!("nothing was begun: {end:?}");
    }
}

#[tokio::test]
async fn nothing_is_silent() {
    let said = CaptureWriter::default();
    tracing_subscriber::fmt()
        .with_writer(said.clone())
        .with_ansi(false)
        .init();
    std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4318");

    // Without an observer nothing is wrapped, so nothing costs anything.
    let raw: BoxedCache = Arc::new(InMemoryCache::new());
    assert!(Arc::ptr_eq(&raw, &cache::observed(raw.clone())));
    let disk: BoxedStorage = Arc::new(InMemoryStorage::new());
    assert!(Arc::ptr_eq(&disk, &storage::observed(disk.clone())));
    let mailer: BoxedMailer = Arc::new(NullMailer);
    assert!(Arc::ptr_eq(&mailer, &email::observed(mailer.clone())));

    // A worker without a server says it, and two servers after it do not again.
    let pool = rustango::sql::Pool::connect("sqlite::memory:")
        .await
        .unwrap();
    let worker = DatabaseJobQueue::new(pool);
    worker.start().await;
    worker.shutdown().await;
    let warning = "call `rustango_telemetry::init()` first in `main`";
    assert_eq!(said.contents().matches(warning).count(), 1);
    for _ in 0..2 {
        let pool = rustango::sql::Pool::connect("sqlite::memory:")
            .await
            .unwrap();
        let app = rustango::server::AppBuilder::from_pool(pool);
        let serve = app.serve("127.0.0.1:0");
        let _ = tokio::time::timeout(Duration::from_millis(300), serve).await;
    }
    let text = said.contents();
    assert_eq!(text.matches(warning).count(), 1, "{text}");

    assert_eq!(observe::install(Quiet), Err(InstallError::AfterFirstUse));
    // Installed all the same; it leaves everything out, and is told no end.
    let observed = cache::observed(raw.clone());
    assert!(!Arc::ptr_eq(&raw, &observed));
    observed.set("k", "v", None).await.unwrap();
    assert_eq!(observe::install(Quiet), Err(InstallError::AlreadyInstalled));
}
