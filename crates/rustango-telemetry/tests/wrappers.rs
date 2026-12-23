//! The spans of the wrappers, and what they must not hold. An SDK in this
//! process takes the spans, so no collector and no database server.

#![cfg(all(
    feature = "sqlite",
    feature = "tenancy",
    feature = "jobs",
    feature = "cache",
    feature = "storage",
    feature = "email",
    feature = "login"
))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::http::HeaderMap;
use axum::routing::get;
use axum::Router;
use opentelemetry::trace::{Link, SpanId, SpanKind, Status, TraceId, TracerProvider as _};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{
    Sampler, SamplingDecision, SamplingResult, SdkTracerProvider, ShouldSample, SpanData,
    SpanExporter,
};
use rustango::cache::{DatabaseCache, InMemoryCache, NullCache};
use rustango::email::{Email, InMemoryMailer, MailError};
use rustango::http::http_client::{HttpClient, HttpError};
use rustango::jobs::{
    DatabaseJobQueue, Dispatch, InMemoryJobQueue, Job, JobError, JobQueue, JobRegistry, JobSink,
    PayloadCodec, TenantJobs,
};
use rustango::sql::sqlx::types::Json;
use rustango::sql::Pool;
use rustango::storage::{InMemoryStorage, StorageError};
use rustango::testkit::matrix::Backend;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_telemetry::{
    send, task, trace_logins, traced_cache, traced_mailer, traced_queue, traced_storage, with_trace,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::Instrument as _;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// In every payload, key, name and address here, and in no span.
const PLANTED: &str = "s3cr3t-eve";

// ------------------------------------------------------------------ The SDK

static SPANS: Mutex<Vec<SpanData>> = Mutex::new(Vec::new());
/// What the sampler says about a trace with no parent.
static KEEP: AtomicBool = AtomicBool::new(true);

#[derive(Debug)]
struct Store;

impl SpanExporter for Store {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        SPANS.lock().unwrap().extend(batch);
        Ok(())
    }
}

/// Stands in for the ratio of `parentbased_traceidratio`.
#[derive(Clone, Debug)]
struct Root;

impl ShouldSample for Root {
    fn should_sample(
        &self,
        parent: Option<&Context>,
        trace: TraceId,
        name: &str,
        kind: &SpanKind,
        attributes: &[KeyValue],
        links: &[Link],
    ) -> SamplingResult {
        let sampler = if KEEP.load(Ordering::SeqCst) {
            Sampler::AlwaysOn
        } else {
            Sampler::AlwaysOff
        };
        let out = sampler.should_sample(parent, trace, name, kind, attributes, links);
        assert_ne!(out.decision, SamplingDecision::RecordOnly);
        out
    }
}

/// The subscriber and the spans are the process's: one test at a time.
async fn recorder() -> tokio::sync::MutexGuard<'static, ()> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();
    let one = ONE.lock().await;
    PROVIDER.get_or_init(|| {
        // As `OTEL_TRACES_SAMPLER=parentbased_traceidratio` builds it.
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::ParentBased(Box::new(Root)))
            .with_simple_exporter(Store)
            .build();
        // The layer has the settings of `Setup`.
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        tracing_subscriber::registry()
            .with(
                tracing_opentelemetry::layer()
                    .with_threads(false)
                    .with_location(false)
                    .with_tracer(provider.tracer("test")),
            )
            .init();
        provider
    });
    KEEP.store(true, Ordering::SeqCst);
    SPANS.lock().unwrap().clear();
    one
}

/// The spans so far. None of them holds the planted value.
fn spans() -> Vec<SpanData> {
    let spans = SPANS.lock().unwrap().clone();
    let all = format!("{spans:?}");
    assert!(!all.contains(PLANTED), "{all}");
    spans
}

fn span(name: &str) -> SpanData {
    let found: Vec<_> = spans().into_iter().filter(|s| s.name == name).collect();
    assert_eq!(found.len(), 1, "{name}: {:?}", names());
    found.into_iter().next().unwrap()
}

fn names() -> Vec<String> {
    spans().iter().map(|s| s.name.to_string()).collect()
}

/// `key=value`, sorted, without the `target` that `tracing` adds.
fn facts(span: &SpanData) -> Vec<String> {
    let mut out: Vec<_> = span
        .attributes
        .iter()
        .filter(|a| a.key.as_str() != "target")
        .map(|a| format!("{}={}", a.key, a.value))
        .collect();
    out.sort();
    out
}

fn is_child(child: &SpanData, parent: &SpanData) -> bool {
    child.parent_span_id == parent.span_context.span_id()
        && child.span_context.trace_id() == parent.span_context.trace_id()
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}: {:?}", names());
}

/// Stands in for a request.
async fn request<T>(work: impl std::future::Future<Output = T>) -> T {
    work.instrument(tracing::info_span!("request")).await
}

// ------------------------------------------------------------------ Jobs

static RAN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn ran() -> Vec<String> {
    RAN.lock().unwrap().clone()
}

#[derive(Serialize, Deserialize)]
struct Plain {
    text: String,
}

impl Job for Plain {
    const NAME: &'static str = "plain";
    async fn run(&self) -> Result<(), JobError> {
        async {}.instrument(tracing::info_span!("inside")).await;
        RAN.lock().unwrap().push(self.text.clone());
        Ok(())
    }
}

fn plain() -> Plain {
    Plain {
        text: PLANTED.to_owned(),
    }
}

#[tokio::test]
async fn a_run_is_its_own_trace_with_a_link_to_the_request() {
    let _one = recorder().await;
    RAN.lock().unwrap().clear();
    let queue = traced_queue(InMemoryJobQueue::new());
    queue.register::<Plain>().await;
    queue.start().await;
    request(async {
        queue.dispatch(&plain()).await.unwrap();
        queue.enqueue(&plain(), Dispatch::now()).await.unwrap();
        let now = chrono::Utc::now();
        queue.dispatch_at(&plain(), now).await.unwrap();
    })
    .await;
    until("three runs", || {
        names().iter().filter(|n| *n == "process plain").count() == 3
    })
    .await;
    // Outside a request there is nothing to link to.
    queue.dispatch(&plain()).await.unwrap();
    until("the fourth", || {
        names().iter().filter(|n| *n == "process plain").count() == 4
    })
    .await;
    queue.shutdown().await;

    let request = span("request");
    let all = spans();
    let runs: Vec<_> = all.iter().filter(|s| s.name == "process plain").collect();
    for run in &runs[..3] {
        assert_eq!(run.parent_span_id, SpanId::INVALID);
        assert_ne!(run.span_context.trace_id(), request.span_context.trace_id());
        let link = &run.links.links[0].span_context;
        assert_eq!(link.trace_id(), request.span_context.trace_id());
        assert_eq!(link.span_id(), request.span_context.span_id());
        assert!(all.iter().any(|s| s.name == "inside" && is_child(s, run)));
    }
    assert!(runs[3].links.links.is_empty());
    assert_eq!(runs[0].span_kind, SpanKind::Consumer);
    assert_eq!(
        facts(runs[0]),
        [
            "messaging.destination.name=plain",
            "messaging.operation.name=process",
            "messaging.operation.type=process",
            "messaging.system=rustango",
        ]
    );
    // The job got its payload as it was sent.
    assert_eq!(ran(), [PLANTED; 4]);
}

/// Else a link could lead to a trace nobody kept, or a kept one to nothing.
#[tokio::test]
async fn a_run_is_kept_when_its_request_is() {
    let _one = recorder().await;
    RAN.lock().unwrap().clear();
    let queue = traced_queue(InMemoryJobQueue::new());
    queue.register::<Plain>().await;
    for kept in [true, false] {
        KEEP.store(kept, Ordering::SeqCst);
        request(async { queue.dispatch(&plain()).await.unwrap() }).await;
        // The worker's own dice say the opposite.
        KEEP.store(!kept, Ordering::SeqCst);
        queue.start().await;
        let before = ran().len();
        until("the run", || ran().len() > before).await;
        queue.shutdown().await;
        let runs = names().iter().filter(|n| *n == "process plain").count();
        assert_eq!(runs, 1, "kept: {kept}");
    }
    let run = span("process plain");
    assert_eq!(run.parent_span_id, SpanId::INVALID, "still a root");
}

/// Fails, then fails for good.
#[derive(Serialize, Deserialize)]
struct Broken;

impl Job for Broken {
    const NAME: &'static str = "broken";
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_millis(1)
    }
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

#[tokio::test]
async fn each_try_has_a_span_that_says_how_it_failed() {
    let _one = recorder().await;
    let queue = traced_queue(InMemoryJobQueue::new());
    queue
        .register_with(|_: Broken, ctx| async move {
            match ctx.attempt() {
                1 => Err(JobError::Retryable(PLANTED.into())),
                2 => panic!("{PLANTED}"),
                _ => Err(JobError::Fatal(PLANTED.into())),
            }
        })
        .await;
    queue.start().await;
    request(async { queue.dispatch(&Broken).await.unwrap() }).await;
    until("three tries", || {
        names().iter().filter(|n| *n == "process broken").count() == 3
    })
    .await;
    queue.shutdown().await;
    let kinds: Vec<String> = spans()
        .iter()
        .filter(|s| s.name == "process broken")
        .map(|s| {
            assert_eq!(s.status, Status::error(""));
            facts(s).into_iter().next().unwrap()
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "error.type=retryable",
            "error.type=panic",
            "error.type=fatal"
        ]
    );
}

/// A job whose payload is the map itself, so it can hold any key.
#[derive(Serialize, Deserialize)]
struct Open(serde_json::Map<String, Value>);

static OPEN: Mutex<Vec<Value>> = Mutex::new(Vec::new());

impl Job for Open {
    const NAME: &'static str = "open";
    async fn run(&self) -> Result<(), JobError> {
        OPEN.lock().unwrap().push(Value::Object(self.0.clone()));
        Ok(())
    }
}

/// Not an object, so there is no place for the key.
#[derive(Serialize, Deserialize)]
struct Number(i64);

impl Job for Number {
    const NAME: &'static str = "number";
    async fn run(&self) -> Result<(), JobError> {
        RAN.lock().unwrap().push(self.0.to_string());
        Ok(())
    }
}

#[tokio::test]
async fn a_key_of_the_apps_own_stays() {
    let _one = recorder().await;
    OPEN.lock().unwrap().clear();
    RAN.lock().unwrap().clear();
    let queue = traced_queue(InMemoryJobQueue::with_workers(1));
    queue.register::<Open>().await;
    queue.register::<Number>().await;
    let sent = [
        serde_json::json!({ "_trace": "mine" }),
        serde_json::json!({ "_trace": "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01" }),
        serde_json::json!({ "_trace": 7 }),
        serde_json::json!({ "a": 1 }),
    ];
    request(async {
        for payload in &sent {
            let map = payload.as_object().unwrap().clone();
            queue.dispatch(&Open(map)).await.unwrap();
        }
        queue.dispatch(&Number(7)).await.unwrap();
    })
    .await;
    queue.start().await;
    until("the last run", || {
        names().iter().any(|n| n == "process number")
    })
    .await;
    queue.shutdown().await;
    assert_eq!(*OPEN.lock().unwrap(), sent);
    assert_eq!(ran(), ["7"]);
    let links: Vec<usize> = spans()
        .iter()
        .filter(|s| s.name == "process open")
        .map(|s| s.links.links.len())
        .collect();
    assert_eq!(links, [0, 0, 0, 1]);
    assert!(span("process number").links.links.is_empty());
}

/// Refuses a key it does not know; one try, so it is dead at once.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Strict {
    n: i64,
}

impl Job for Strict {
    const NAME: &'static str = "strict";
    const MAX_ATTEMPTS: u32 = 1;
    async fn run(&self) -> Result<(), JobError> {
        RAN.lock().unwrap().push(format!("strict {}", self.n));
        Ok(())
    }
}

/// Sent through the wrapper and run by a worker without it: what a rolling
/// deploy does, and why `without_key` goes first.
#[tokio::test]
async fn a_worker_without_the_wrapper() {
    let _one = recorder().await;
    let entry = serde_json::json!({ "a": 1 });
    for key in [true, false] {
        OPEN.lock().unwrap().clear();
        RAN.lock().unwrap().clear();
        let pool = Backend::Sqlite.pool().await.unwrap();
        DatabaseJobQueue::ensure_table(&pool).await.unwrap();
        let mut sender =
            traced_queue(DatabaseJobQueue::new(pool.clone()).allow_unregistered_dispatch());
        if !key {
            sender = sender.without_key();
        }
        request(async {
            sender.dispatch(&plain()).await.unwrap();
            sender.dispatch(&Strict { n: 7 }).await.unwrap();
            let map = entry.as_object().unwrap().clone();
            sender.dispatch(&Open(map)).await.unwrap();
        })
        .await;
        let worker =
            DatabaseJobQueue::with_workers(pool, 1).poll_interval(Duration::from_millis(20));
        worker.register::<Plain>().await;
        worker.register::<Strict>().await;
        worker.register::<Open>().await;
        worker.start().await;
        until("the last job", || !OPEN.lock().unwrap().is_empty()).await;
        worker.shutdown().await;
        let open = OPEN.lock().unwrap()[0].clone();
        assert_eq!(open.get("_trace").is_some(), key, "{open}");
        if key {
            assert_eq!(ran(), [PLANTED], "the strict one never ran");
        } else {
            assert_eq!(ran(), [PLANTED, "strict 7"]);
            assert_eq!(open, entry);
        }
    }
}

/// With `without_key` a worker still takes the key out and makes the link.
#[tokio::test]
async fn without_key_still_reads_it() {
    let _one = recorder().await;
    RAN.lock().unwrap().clear();
    let pool = Backend::Sqlite.pool().await.unwrap();
    DatabaseJobQueue::ensure_table(&pool).await.unwrap();
    let sender = traced_queue(DatabaseJobQueue::new(pool.clone()).allow_unregistered_dispatch());
    let worker = traced_queue(
        DatabaseJobQueue::with_workers(pool, 1).poll_interval(Duration::from_millis(20)),
    )
    .without_key();
    worker.register::<Strict>().await;
    request(async {
        sender.dispatch(&Strict { n: 1 }).await.unwrap();
        worker.dispatch(&Strict { n: 2 }).await.unwrap();
    })
    .await;
    worker.start().await;
    until("both runs", || {
        names().iter().filter(|n| *n == "process strict").count() == 2
    })
    .await;
    worker.shutdown().await;
    assert_eq!(ran(), ["strict 1", "strict 2"]);
    let runs = spans().into_iter().filter(|s| s.name == "process strict");
    let links: Vec<usize> = runs.map(|s| s.links.links.len()).collect();
    assert_eq!(links, [1, 0]);
}

#[derive(Serialize, Deserialize)]
struct Reset {
    link: String,
}

impl Job for Reset {
    const NAME: &'static str = "reset";
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    const MAX_ATTEMPTS: u32 = 5;
    fn max_attempts(&self) -> u32 {
        3
    }
    async fn run(&self) -> Result<(), JobError> {
        RAN.lock().unwrap().push(self.link.clone());
        Ok(())
    }
}

/// The one row of `rustango_jobs`: its payload and its cap.
async fn row(pool: &Pool) -> (Value, i32) {
    let rows: Vec<(Json<Value>, i32)> = rustango::sql::raw_query_pool(
        "SELECT payload, max_attempts FROM rustango_jobs",
        vec![],
        pool,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let (Json(payload), cap) = rows.into_iter().next().unwrap();
    (payload, cap)
}

fn assert_sealed(payload: &Value) {
    let stored = payload.to_string();
    assert!(payload.get("$rustango_sealed").is_some(), "{stored}");
    for clear in [PLANTED, "_trace", "link"] {
        assert!(!stored.contains(clear), "{clear} in {stored}");
    }
}

fn use_a_key() {
    std::env::set_var(
        "RUSTANGO_SECRET_KEY",
        "a-key-for-the-wrapper-tests-0123456789abcdef",
    );
}

#[tokio::test]
async fn a_sealed_job_stays_sealed() {
    let _one = recorder().await;
    use_a_key();
    RAN.lock().unwrap().clear();
    let pool = Backend::Sqlite.pool().await.unwrap();
    DatabaseJobQueue::ensure_table(&pool).await.unwrap();
    let queue = traced_queue(
        DatabaseJobQueue::with_workers(pool.clone(), 1).poll_interval(Duration::from_millis(20)),
    );
    queue.register::<Reset>().await;
    let reset = Reset {
        link: PLANTED.to_owned(),
    };
    request(async { queue.dispatch(&reset).await.unwrap() }).await;
    let (payload, cap) = row(&pool).await;
    assert_sealed(&payload);
    assert_eq!(cap, 3);

    queue.start().await;
    until("the run", || names().iter().any(|n| n == "process reset")).await;
    queue.shutdown().await;
    assert_eq!(ran(), [PLANTED]);
    let (run, request) = (span("process reset"), span("request"));
    let link = &run.links.links[0].span_context;
    assert_eq!(link.span_id(), request.span_context.span_id());
}

/// The control for the test above: a plain row shows both.
#[tokio::test]
async fn a_plain_row_shows_the_payload_and_the_key() {
    let _one = recorder().await;
    let pool = Backend::Sqlite.pool().await.unwrap();
    DatabaseJobQueue::ensure_table(&pool).await.unwrap();
    let queue = traced_queue(DatabaseJobQueue::new(pool.clone()));
    queue.register::<Plain>().await;
    request(async { queue.dispatch(&plain()).await.unwrap() }).await;
    let (payload, cap) = row(&pool).await;
    assert_eq!(payload["text"], PLANTED);
    assert_eq!(payload["_trace"].as_str().unwrap().len(), 55);
    assert_eq!(cap, 5);
}

/// `TenantJobs` registers, one tenant's queue sends; the row is in that
/// tenant's database and its worker opens it.
#[tokio::test]
async fn a_tenants_queue_works_the_same() {
    let _one = recorder().await;
    use_a_key();
    RAN.lock().unwrap().clear();
    let tenants = TwoTenants::<rustango::sql::sqlx::Sqlite>::database("wrappers")
        .await
        .unwrap()
        .unwrap();
    for side in [Side::A, Side::B] {
        let pool = tenants.pool(side).await.unwrap();
        DatabaseJobQueue::ensure_table(&pool).await.unwrap();
    }
    let jobs = TenantJobs::new().idle_poll_max(Duration::from_millis(100));
    traced_queue(jobs.clone()).register::<Reset>().await;
    let one = jobs
        .for_org(tenants.org(Side::A), tenants.pools())
        .await
        .unwrap();
    let queue = traced_queue(one);
    let reset = Reset {
        link: PLANTED.to_owned(),
    };
    request(async { queue.dispatch(&reset).await.unwrap() }).await;
    assert_sealed(&row(&tenants.pool(Side::A).await.unwrap()).await.0);

    let workers = jobs.start(Arc::clone(tenants.pools())).await.unwrap();
    until("the run", || names().iter().any(|n| n == "process reset")).await;
    workers.shutdown().await;
    assert_eq!(ran(), [PLANTED]);
    assert_eq!(span("process reset").links.links.len(), 1);
}

/// The form a handler uses.
#[allow(dead_code)]
async fn in_a_handler(
    jobs: TenantJobs,
    tenant: rustango::tenancy::extractors::TenantScope,
) -> Result<(), JobError> {
    traced_queue(jobs.on(&tenant)).dispatch(&plain()).await
}

// ------------------------------------------------------------------ Tasks

#[derive(Debug)]
struct Refused;

#[tokio::test]
async fn a_task_says_how_it_ended() {
    let _one = recorder().await;
    task("fine", async {
        async {}.instrument(tracing::info_span!("inside")).await;
    })
    .await;
    let refused: Result<(), Refused> = task("refused", async { Err(Refused) }).await;
    assert!(refused.is_err());
    let late = task("late", tokio::time::sleep(Duration::from_secs(30)));
    let _ = tokio::time::timeout(Duration::from_millis(5), late).await;
    let boom = tokio::spawn(task("boom", async {
        let bad = "seven".parse::<i64>();
        bad.expect(PLANTED);
    }));
    assert!(boom.await.is_err());
    // Made in the request, run after it.
    let after = request(async { tokio::spawn(task("after", async {})) }).await;
    after.await.unwrap();

    let fine = span("fine");
    assert_eq!(fine.parent_span_id, SpanId::INVALID);
    assert_eq!(facts(&fine), [""; 0]);
    assert!(is_child(&span("inside"), &fine));
    let refused = span("refused");
    assert_eq!(facts(&refused), ["error.type=wrappers::Refused"]);
    assert_eq!(refused.status, Status::error(""));
    assert_eq!(facts(&span("late")), ["error.type=cancelled"]);
    assert_eq!(facts(&span("boom")), ["error.type=panic"]);
    assert!(is_child(&span("after"), &span("request")));
}

/// A task it leaves behind does not keep its span open.
#[tokio::test]
async fn a_span_ends_with_its_work() {
    let _one = recorder().await;
    let (free, wait) = tokio::sync::oneshot::channel::<()>();
    let left = task("short", async {
        tokio::spawn(async { wait.await }.instrument(tracing::Span::current()));
    });
    left.await;
    assert_eq!(names(), ["short"]);
    free.send(()).unwrap();
}

// ------------------------------------------------------------------ Calls

/// Answers with the trace headers it got.
async fn other_service() -> String {
    async fn seen(headers: HeaderMap) -> String {
        let seen = |name| {
            headers
                .get(name)
                .map(|v: &axum::http::HeaderValue| v.to_str().unwrap())
        };
        format!("{:?} {:?}", seen("traceparent"), seen("tracestate"))
    }
    let app = Router::new()
        .route("/seen/{name}", get(seen))
        .route("/no", get(|| async { axum::http::StatusCode::IM_A_TEAPOT }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

#[tokio::test]
async fn a_call_has_a_span_and_the_trace_header_only_when_asked() {
    let _one = recorder().await;
    let base = other_service().await;
    let port = base.rsplit(':').next().unwrap().to_owned();
    let client = HttpClient::builder().max_retries(0).build().unwrap();
    let url = format!("{base}/seen/{PLANTED}?token={PLANTED}");
    let (plain, traced) = request(async {
        let plain = send(&client, reqwest::Method::GET, url.as_str(), "plain", Ok).await;
        let build = |request: rustango::http::http_client::RequestBuilder| {
            with_trace(request.header("x-key", PLANTED)?)
        };
        let traced = send(&client, reqwest::Method::GET, url.as_str(), "traced", build).await;
        send(
            &client,
            reqwest::Method::GET,
            format!("{base}/no"),
            "no",
            Ok,
        )
        .await
        .unwrap();
        let bad = send(&client, reqwest::Method::GET, PLANTED, "bad", Ok).await;
        assert!(matches!(bad, Err(HttpError::Url(_))));
        let gone = format!("http://127.0.0.1:1/{PLANTED}");
        let gone = send(&client, reqwest::Method::POST, gone, "gone", Ok).await;
        assert!(matches!(gone, Err(HttpError::Reqwest(_))));
        (
            plain.unwrap().text().await.unwrap(),
            traced.unwrap().text().await.unwrap(),
        )
    })
    .await;
    assert_eq!(plain, "None None");
    let call = span("GET traced");
    let expected = format!(
        "00-{}-{}-01",
        call.span_context.trace_id(),
        call.span_context.span_id()
    );
    assert_eq!(traced, format!("Some({expected:?}) None"));
    assert!(is_child(&call, &span("request")));
    assert_eq!(call.span_kind, SpanKind::Client);
    assert_eq!(
        facts(&call),
        [
            "http.request.method=GET".to_owned(),
            "http.response.status_code=200".to_owned(),
            "server.address=127.0.0.1".to_owned(),
            format!("server.port={port}"),
        ]
    );
    let no = span("GET no");
    assert_eq!(no.status, Status::error(""));
    assert!(facts(&no).contains(&"error.type=418".to_owned()));
    assert!(facts(&span("POST gone")).contains(&"error.type=transport".to_owned()));
}

// ------------------------------------------------------------------ Cache

#[tokio::test]
async fn a_cache_call_says_hit_and_size_and_no_key() {
    let _one = recorder().await;
    let cache = traced_cache(Arc::new(InMemoryCache::new()));
    // Limiters and locks work between requests too.
    cache.set("k", "v", None).await.unwrap();
    assert_eq!(names(), [""; 0]);
    request(async {
        cache.set(PLANTED, PLANTED, None).await.unwrap();
        let read = cache.get(PLANTED).await.unwrap();
        assert_eq!(read.as_deref(), Some(PLANTED));
        assert!(cache.get_bytes("none").await.unwrap().is_none());
        assert_eq!(cache.incr_within("n", 2, 3, None).await.unwrap(), Some(2));
        assert_eq!(cache.incr_within("n", 2, 3, None).await.unwrap(), None);
        assert!(cache.set("k", "a\0b", None).await.is_err());
    })
    .await;
    let bytes = format!("cache.bytes={}", PLANTED.len());
    assert_eq!(
        facts(&span("cache.get")),
        [bytes.as_str(), "cache.hit=true"]
    );
    assert_eq!(facts(&span("cache.get_bytes")), ["cache.hit=false"]);
    assert!(is_child(&span("cache.get"), &span("request")));
    let sets: Vec<_> = spans()
        .into_iter()
        .filter(|s| s.name == "cache.set")
        .collect();
    assert_eq!(facts(&sets[0]), [bytes.as_str()]);
    assert_eq!(facts(&sets[1]), ["error.type=serialization"]);
    assert_eq!(sets[1].status, Status::error(""));
}

/// What rustango's own checks ask a cache before they trust it.
#[tokio::test]
async fn a_wrapped_cache_still_says_what_it_is() {
    assert!(traced_cache(Arc::new(InMemoryCache::new())).is_process_local());
    assert!(traced_cache(Arc::new(NullCache)).stores_nothing());
    let pool = Backend::Sqlite.pool().await.unwrap();
    let database = traced_cache(Arc::new(DatabaseCache::new(pool, "wrapped")));
    assert!(!database.is_process_local());
    assert!(database.as_database().is_some());
    // Wrapped as the app holds it.
    assert!(traced_cache(database).as_database().is_some());
}

// ------------------------------------------------------------------ Files, mail

#[tokio::test]
async fn a_file_call_says_size_and_no_name() {
    let _one = recorder().await;
    let disk = traced_storage(Arc::new(InMemoryStorage::new()));
    disk.save(PLANTED, b"12345").await.unwrap();
    assert_eq!(disk.load(PLANTED).await.unwrap(), b"12345");
    let missing = disk.load_stream("none").await;
    assert!(matches!(missing, Err(StorageError::NotFound(_))));
    assert!(disk.save("../up", b"x").await.is_err());
    assert_eq!(
        facts(&span("storage.load")),
        ["storage.bytes=5", "storage.hit=true"]
    );
    let missing = span("storage.load_stream");
    assert_eq!(facts(&missing), ["storage.hit=false"]);
    assert_eq!(missing.status, Status::Unset);
    let saves: Vec<_> = spans()
        .into_iter()
        .filter(|s| s.name == "storage.save")
        .collect();
    assert_eq!(facts(&saves[0]), ["storage.bytes=5"]);
    assert_eq!(facts(&saves[1]), ["error.type=invalid_path"]);
}

#[tokio::test]
async fn a_mail_says_size_and_nobody() {
    let _one = recorder().await;
    let inner = Arc::new(InMemoryMailer::new());
    let mailer = traced_mailer(Arc::clone(&inner));
    assert!(mailer.is_process_local());
    let mail = Email::new()
        .subject(PLANTED)
        .body("12345")
        .html_body("<p>")
        .from(format!("{PLANTED}@example.com"))
        .to(format!("{PLANTED}@example.com"));
    mailer.send(&mail).await.unwrap();
    assert_eq!(inner.count(), 1);
    let nobody = mailer.send(&Email::new().subject(PLANTED)).await;
    assert!(matches!(nobody, Err(MailError::InvalidMessage(_))));
    let sent: Vec<_> = spans().iter().map(facts).collect();
    assert_eq!(sent[0], ["email.bytes=8"]);
    assert_eq!(sent[1], ["email.bytes=0", "error.type=invalid_message"]);
}

// ------------------------------------------------------------------ Logins

#[tokio::test]
async fn a_login_says_the_result_and_nobody() {
    use rustango::orm::signals::auth::{
        send_user_logged_in, send_user_login_failed, AuthFailureReason, AuthRequestMeta,
        UserLoggedInContext, UserLoginFailedContext,
    };
    let _one = recorder().await;
    trace_logins();
    trace_logins();
    let meta = AuthRequestMeta {
        ip_address: Some(PLANTED.to_owned()),
        user_agent: Some(PLANTED.to_owned()),
        path: Some(format!("/login?next={PLANTED}")),
    };
    request(async {
        let ok = UserLoggedInContext::new("admin", 7, PLANTED, true, meta.clone());
        send_user_logged_in(ok.with_tenant(Some(PLANTED.to_owned()))).await;
        let name = Some(PLANTED.to_owned());
        let reason = AuthFailureReason::Locked;
        send_user_login_failed(UserLoginFailedContext::new("jwt", name, reason, meta)).await;
    })
    .await;
    let logins: Vec<_> = spans().into_iter().filter(|s| s.name == "login").collect();
    assert_eq!(logins.len(), 2);
    assert_eq!(facts(&logins[0]), ["login.result=ok", "login.source=admin"]);
    assert_eq!(
        facts(&logins[1]),
        [
            "login.reason=locked",
            "login.result=failed",
            "login.source=jwt"
        ]
    );
    assert!(is_child(&logins[0], &span("request")));
}
