//! An observer that panics costs a span, never the work. One test: the observer
//! is the process's.

#![cfg(all(
    feature = "cache",
    feature = "jobs",
    feature = "manage",
    feature = "scheduler",
    feature = "sqlite",
    feature = "testkit"
))]

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustango::cache::{self, InMemoryCache};
use rustango::jobs::{
    InMemoryJobQueue, Job, JobCtx, JobError, JobQueue as _, JobRegistry as _, JobSink as _,
};
use rustango::observe::{self, End, Observer, TraceLink, Work};
use rustango::testkit::CaptureWriter;
use serde::{Deserialize, Serialize};

/// The method that panics now.
static BROKEN: Mutex<&str> = Mutex::new("");
/// How often it did.
static PANICS: AtomicUsize = AtomicUsize::new(0);

fn at(method: &str) {
    let broken = *BROKEN.lock().unwrap();
    if broken == method {
        PANICS.fetch_add(1, SeqCst);
        panic!("the observer: {method}");
    }
}

struct Clumsy;

impl Observer for Clumsy {
    fn begin(&self, _: &Work<'_>) -> tracing::Span {
        at("begin");
        tracing::info_span!("work")
    }
    fn end(&self, _: &tracing::Span, _: &End) {
        at("end");
    }
    fn link(&self) -> Option<TraceLink> {
        at("link");
        None
    }
    fn routes(&self, router: axum::Router) -> axum::Router {
        at("routes");
        router
    }
    fn is_tracing(&self) -> bool {
        at("is_tracing");
        true
    }
}

static GOOD: AtomicU32 = AtomicU32::new(0);
static BAD: AtomicU32 = AtomicU32::new(0);

/// The good one must run once; the bad one panics itself, once.
#[derive(Serialize, Deserialize)]
struct Step {
    good: bool,
}

impl Job for Step {
    const NAME: &'static str = "step";
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_millis(1)
    }
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        if self.good {
            GOOD.fetch_add(1, SeqCst);
        } else {
            BAD.fetch_add(1, SeqCst);
            assert!(ctx.attempt() > 1, "the job itself");
        }
        Ok(())
    }
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
}

#[tokio::test]
async fn an_observer_that_panics_stops_no_work() {
    let said = CaptureWriter::default();
    tracing_subscriber::fmt()
        .with_writer(said.clone())
        .with_ansi(false)
        .init();
    observe::install(Clumsy).unwrap();
    let cache = cache::observed(Arc::new(InMemoryCache::new()));

    for method in ["begin", "end", "link", "routes", "is_tracing"] {
        for counter in [&GOOD, &BAD] {
            counter.store(0, SeqCst);
        }
        PANICS.store(0, SeqCst);
        *BROKEN.lock().unwrap() = method;

        // One worker, so one that died would run nothing more.
        let queue = InMemoryJobQueue::with_workers(1);
        queue.register::<Step>().await;
        queue.start().await;
        for good in [true, false, true] {
            queue.dispatch(&Step { good }).await.unwrap();
        }
        until(method, || GOOD.load(SeqCst) == 2 && BAD.load(SeqCst) == 2).await;
        queue.shutdown().await;
        assert_eq!(GOOD.load(SeqCst), 2, "{method}: a good job runs once");

        // Work that unwinds: a second panic there would end the process.
        let ticks = Arc::new(AtomicU32::new(0));
        let tick = ticks.clone();
        let scheduler = rustango::scheduler::Scheduler::new();
        scheduler.every("sweep", Duration::from_millis(10), move || {
            let n = tick.fetch_add(1, SeqCst);
            async move { assert!(n > 0, "the task itself") }
        });
        let running = scheduler.start();
        until(method, || ticks.load(SeqCst) > 2).await;
        running.shutdown().await;

        cache.set("k", method, None).await.unwrap();
        assert_eq!(cache.get("k").await.unwrap().as_deref(), Some(method));

        let pool = rustango::sql::Pool::connect("sqlite::memory:")
            .await
            .unwrap();
        let api = axum::Router::new().route("/x", axum::routing::get(|| async { "ok" }));
        let cli = rustango::manage::Cli::new().api(api);
        let app = cli.__served_router(pool.clone()).unwrap();
        let request = axum::http::Request::get("/x").header("host", "localhost");
        let request = request.body(axum::body::Body::empty()).unwrap();
        let answer = tower::ServiceExt::oneshot(app, request).await.unwrap();
        assert_eq!(answer.status(), 200, "{method}");

        // Its start asks whether anything is traced.
        let serve = rustango::server::AppBuilder::from_pool(pool).serve("127.0.0.1:0");
        let _ = tokio::time::timeout(Duration::from_millis(200), serve).await;
        assert!(PANICS.load(SeqCst) > 0, "{method} was called");
    }
    let text = said.contents();
    assert_eq!(text.matches("the observer panicked").count(), 1, "{text}");
}
