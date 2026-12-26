//! The spans `init()` makes of what rustango tells, and what they must not
//! hold: the real export, into a collector in this process.

#![cfg(all(feature = "sqlite", feature = "tenancy"))]

#[allow(dead_code)]
mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use axum::routing::get;
use axum::Router;
use common::{ask, attribute, labels, Collector};
use opentelemetry_proto::tonic::trace::v1::{span::SpanKind, Span};
use rustango::cache::{self, InMemoryCache};
use rustango::config::Settings;
use rustango::email::{self, Email, InMemoryMailer, MailError};
use rustango::http::http_client::{HttpClient, HttpError};
use rustango::jobs::{
    DatabaseJobQueue, Dispatch, InMemoryJobQueue, Job, JobError, JobQueue as _, JobRegistry as _,
    JobSink as _, PayloadCodec, TenantJobs,
};
use rustango::sql::sqlx::types::Json;
use rustango::storage::{self, InMemoryStorage, StorageError};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_telemetry::{send, task, with_trace, Setup, Telemetry};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::Instrument as _;

/// In every payload, key, name and address here, and in no span.
const PLANTED: &str = "s3cr3t-eve";

// ------------------------------------------------------------------ The export

static EXPORT: OnceLock<(Collector, Telemetry)> = OnceLock::new();

/// The spans of one test. The export is the process's: one test at a time.
struct Recorder {
    from: u64,
    _one: tokio::sync::MutexGuard<'static, ()>,
}

async fn recorder() -> Recorder {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let one = ONE.lock().await;
    EXPORT.get_or_init(|| {
        let collector = Collector::start();
        std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url);
        std::env::set_var("OTEL_METRICS_EXPORTER", "none");
        std::env::set_var("OTEL_BSP_SCHEDULE_DELAY", "20");
        std::env::set_var(
            "RUSTANGO_SECRET_KEY",
            "a-key-for-the-telemetry-tests-0123456789abcdef",
        );
        let telemetry = Setup::new().settings(&Settings::default()).init();
        (collector, telemetry.unwrap())
    });
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    Recorder {
        from: u64::try_from(now.as_nanos()).unwrap(),
        _one: one,
    }
}

impl Recorder {
    /// The spans that have ended. There are two queues, one for whole traces and
    /// one for what is inside, and each keeps its order: when a last span of our
    /// own has come out of both, all are here.
    async fn spans(&self) -> Vec<Span> {
        static LAST: AtomicU32 = AtomicU32::new(0);
        let (collector, _) = EXPORT.get().unwrap();
        let n = LAST.fetch_add(1, Ordering::SeqCst);
        let last = [format!("last-whole-{n}."), format!("last-part-{n}.")];
        tracing::info_span!(parent: None, "last", otel.name = last[0].as_str())
            .in_scope(|| drop(tracing::info_span!("last", otel.name = last[1].as_str())));
        for _ in 0..500 {
            if last.iter().all(|l| collector.has(l)) {
                assert!(!collector.has(PLANTED));
                let spans = collector.spans().into_iter();
                return spans
                    .filter(|s| s.start_time_unix_nano >= self.from && !s.name.starts_with("last-"))
                    .collect();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the export stands still");
    }

    async fn named(&self, name: &str) -> Vec<Span> {
        let mut spans = self.spans().await;
        spans.retain(|s| s.name == name);
        spans
    }

    async fn span(&self, name: &str) -> Span {
        let mut found = self.named(name).await;
        assert_eq!(found.len(), 1, "{name}: {:?}", self.names().await);
        found.remove(0)
    }

    async fn names(&self) -> Vec<String> {
        self.spans().await.into_iter().map(|s| s.name).collect()
    }

    async fn until(&self, count: usize, name: &str) {
        for _ in 0..500 {
            if self.named(name).await.len() == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never {count} of {name}: {:?}", self.names().await);
    }
}

fn is_child(child: &Span, parent: &Span) -> bool {
    child.parent_span_id == parent.span_id && child.trace_id == parent.trace_id
}

fn is_red(span: &Span) -> bool {
    let status = span.status.as_ref();
    // An error's text would be a leak.
    status.is_some_and(|s| s.code == 2 && s.message.is_empty())
}

/// Its attributes, as `key=value`, without the `target` that `tracing` adds.
fn facts(span: &Span) -> String {
    let mut own = span.attributes.clone();
    own.retain(|a| a.key != "target");
    labels(&own)
}

/// Stands in for a request.
async fn request<T>(work: impl std::future::Future<Output = T>) -> T {
    work.instrument(tracing::info_span!("request")).await
}

#[tokio::test]
async fn a_request_of_an_app_that_says_nothing_has_a_span() {
    let rec = recorder().await;
    let api = Router::new().route("/posts/{id}", get(|| async { "ok" }));
    ask(api, "/posts/7").await;
    let span = rec.span("GET /posts/{id}").await;
    assert_eq!(attribute(&span, "http.route").unwrap(), "/posts/{id}");
}

// ------------------------------------------------------------------ Jobs

static RAN: Mutex<Vec<String>> = Mutex::new(Vec::new());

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
    let rec = recorder().await;
    RAN.lock().unwrap().clear();
    let queue = InMemoryJobQueue::new();
    queue.register::<Plain>().await;
    queue.start().await;
    request(async {
        queue.dispatch(&plain()).await.unwrap();
        queue.enqueue(&plain(), Dispatch::now()).await.unwrap();
        let now = chrono::Utc::now();
        queue.dispatch_at(&plain(), now).await.unwrap();
    })
    .await;
    rec.until(3, "process plain").await;
    // Outside a request there is nothing to link to.
    queue.dispatch(&plain()).await.unwrap();
    rec.until(4, "process plain").await;
    queue.shutdown().await;

    let request = rec.span("request").await;
    let all = rec.spans().await;
    let runs: Vec<_> = all.iter().filter(|s| s.name == "process plain").collect();
    for run in &runs[..3] {
        assert!(run.parent_span_id.is_empty());
        assert_ne!(run.trace_id, request.trace_id);
        assert_eq!(run.links[0].trace_id, request.trace_id);
        assert_eq!(run.links[0].span_id, request.span_id);
        assert!(all.iter().any(|s| s.name == "inside" && is_child(s, run)));
    }
    assert!(runs[3].links.is_empty());
    assert_eq!(runs[0].kind, SpanKind::Consumer as i32);
    assert_eq!(
        facts(runs[0]),
        "messaging.destination.name=plain messaging.operation.name=process \
         messaging.operation.type=process messaging.system=rustango"
    );
    // The job got its payload as it was sent.
    assert_eq!(*RAN.lock().unwrap(), [PLANTED; 4]);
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
    let rec = recorder().await;
    let queue = InMemoryJobQueue::new();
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
    rec.until(3, "process broken").await;
    queue.shutdown().await;
    let request = rec.span("request").await;
    let tries = rec.named("process broken").await;
    assert!(tries.iter().all(is_red));
    // A later try still knows who sent the job.
    assert!(tries.iter().all(|t| t.links[0].span_id == request.span_id));
    let kinds = tries.iter().map(|t| attribute(t, "error.type").unwrap());
    let kinds: Vec<_> = kinds.collect();
    assert_eq!(kinds, ["retryable", "panic", "fatal"]);
}

#[derive(Serialize, Deserialize)]
struct Reset {
    link: String,
}

impl Job for Reset {
    const NAME: &'static str = "reset";
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    async fn run(&self) -> Result<(), JobError> {
        RAN.lock().unwrap().push(self.link.clone());
        Ok(())
    }
}

/// Registered once for all, sent on one tenant's queue: the run names that
/// tenant and leads back to the sender. The payload stays sealed.
#[tokio::test]
async fn a_tenants_job_names_its_tenant() {
    let rec = recorder().await;
    RAN.lock().unwrap().clear();
    let tenants = TwoTenants::<rustango::sql::sqlx::Sqlite>::database("observed")
        .await
        .unwrap()
        .unwrap();
    for side in [Side::A, Side::B] {
        let pool = tenants.pool(side).await.unwrap();
        DatabaseJobQueue::ensure_table(&pool).await.unwrap();
    }
    let jobs = TenantJobs::new().idle_poll_max(Duration::from_millis(100));
    jobs.register::<Reset>().await;
    let reset = Reset {
        link: PLANTED.to_owned(),
    };
    let queue = jobs.for_org(tenants.org(Side::A), tenants.pools()).await;
    request(async { queue.unwrap().dispatch(&reset).await.unwrap() }).await;
    let rows: Vec<(Json<Value>, Json<Value>)> = rustango::sql::raw_query_pool(
        "SELECT payload, context FROM rustango_jobs",
        vec![],
        &tenants.pool(Side::A).await.unwrap(),
    )
    .await
    .unwrap();
    let [(Json(payload), Json(context))] = &rows[..] else {
        panic!("{rows:?}");
    };
    assert!(payload.get("$rustango_sealed").is_some(), "{payload}");
    let request = rec.span("request").await;
    let place = format!("00-{}-{}-01", hex(&request.trace_id), hex(&request.span_id));
    assert_eq!(context["trace"], place);

    let workers = jobs.start(Arc::clone(tenants.pools())).await.unwrap();
    rec.until(1, "process reset").await;
    workers.shutdown().await;
    assert_eq!(*RAN.lock().unwrap(), [PLANTED]);
    let run = rec.span("process reset").await;
    assert_eq!(run.links[0].span_id, request.span_id);
    assert_eq!(attribute(&run, "tenant").unwrap(), tenants.slug(Side::A));
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A run and a tick start a trace of their own, also when the task that starts
/// the workers or the scheduler has one.
#[tokio::test]
async fn a_scheduled_task_is_a_trace_of_its_own() {
    let rec = recorder().await;
    let scheduler = rustango::scheduler::Scheduler::new();
    scheduler.every("sweep", Duration::from_millis(20), || {
        async {}.instrument(tracing::info_span!("inside"))
    });
    let running = request(async { scheduler.start() }).await;
    for _ in 0..500 {
        if rec.named("sweep").await.len() >= 2 {
            break;
        }
    }
    running.shutdown().await;
    let ticks = rec.named("sweep").await;
    assert_ne!(ticks[0].trace_id, ticks[1].trace_id);
    assert!(ticks.iter().all(|t| t.parent_span_id.is_empty()));
    assert!(is_child(&rec.named("inside").await[0], &ticks[0]));
}

// ------------------------------------------------------------------ Tasks

#[derive(Debug)]
struct Refused;

#[tokio::test]
async fn a_task_says_how_it_ended() {
    let rec = recorder().await;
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

    let fine = rec.span("fine").await;
    assert!(fine.parent_span_id.is_empty());
    assert_eq!(facts(&fine), "");
    assert!(is_child(&rec.span("inside").await, &fine));
    let refused = rec.span("refused").await;
    assert_eq!(facts(&refused), "error.type=observed::Refused");
    assert!(is_red(&refused));
    assert_eq!(facts(&rec.span("late").await), "error.type=cancelled");
    assert_eq!(facts(&rec.span("boom").await), "error.type=panic");
    let request = rec.span("request").await;
    assert!(is_child(&rec.span("after").await, &request));
}

/// A task it leaves behind does not keep its span open.
#[tokio::test]
async fn a_span_ends_with_its_work() {
    let rec = recorder().await;
    let (free, wait) = tokio::sync::oneshot::channel::<()>();
    let left = task("short", async {
        tokio::spawn(async { wait.await }.instrument(tracing::Span::current()));
    });
    left.await;
    assert_eq!(rec.names().await, ["short"]);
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
    let rec = recorder().await;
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
    let call = rec.span("GET traced").await;
    let expected = format!("00-{}-{}-01", hex(&call.trace_id), hex(&call.span_id));
    assert_eq!(traced, format!("Some({expected:?}) None"));
    assert!(is_child(&call, &rec.span("request").await));
    assert_eq!(call.kind, SpanKind::Client as i32);
    assert_eq!(
        facts(&call),
        format!(
            "http.request.method=GET http.response.status_code=200 \
             server.address=127.0.0.1 server.port={port}"
        )
    );
    let no = rec.span("GET no").await;
    assert!(is_red(&no));
    assert_eq!(attribute(&no, "error.type").unwrap(), "418");
    let gone = rec.span("POST gone").await;
    assert_eq!(attribute(&gone, "error.type").unwrap(), "transport");
}

// ------------------------------------------------------------------ Cache

#[tokio::test]
async fn a_cache_call_says_hit_and_size_and_no_key() {
    let rec = recorder().await;
    let cache = cache::observed(Arc::new(InMemoryCache::new()));
    // Limiters and locks work between requests too.
    cache.set("k", "v", None).await.unwrap();
    assert!(rec.names().await.is_empty());
    request(async {
        cache.set(PLANTED, PLANTED, None).await.unwrap();
        let read = cache.get(PLANTED).await.unwrap();
        assert_eq!(read.as_deref(), Some(PLANTED));
        assert!(cache.get_bytes("none").await.unwrap().is_none());
        assert!(cache.set("k", "a\0b", None).await.is_err());
    })
    .await;
    let bytes = format!("cache.bytes={}", PLANTED.len());
    let get = rec.span("cache.get").await;
    assert_eq!(facts(&get), format!("{bytes} cache.hit=true"));
    assert!(is_child(&get, &rec.span("request").await));
    let missing = rec.span("cache.get_bytes").await;
    assert_eq!(facts(&missing), "cache.hit=false");
    let sets = rec.named("cache.set").await;
    assert_eq!(facts(&sets[0]), bytes);
    assert_eq!(facts(&sets[1]), "error.type=serialization");
    assert!(is_red(&sets[1]) && sets.len() == 2);
}

/// They count against the limit of the queries, and the request says how many
/// are missing.
#[tokio::test]
async fn a_request_sends_two_hundred_cache_calls_at_most() {
    async fn read(count: usize) -> &'static str {
        let cache = cache::observed(Arc::new(InMemoryCache::new()));
        for _ in 0..count {
            cache.exists("k").await.unwrap();
        }
        "ok"
    }
    let rec = recorder().await;
    let api = Router::new()
        .route("/much", get(|| read(207)))
        .route("/little", get(|| read(3)));
    ask(api.clone(), "/much").await;
    assert_eq!(rec.named("cache.exists").await.len(), 200);
    let much = rec.span("GET /much").await;
    assert_eq!(attribute(&much, "rustango.queries_left_out").unwrap(), "7");
    // Each request has its own.
    ask(api, "/little").await;
    assert_eq!(rec.named("cache.exists").await.len(), 203);
}

// ------------------------------------------------------------------ Files, mail

#[tokio::test]
async fn a_file_call_says_size_and_no_name() {
    let rec = recorder().await;
    let disk = storage::observed(Arc::new(InMemoryStorage::new()));
    disk.save(PLANTED, b"12345").await.unwrap();
    assert_eq!(disk.load(PLANTED).await.unwrap(), b"12345");
    let missing = disk.load_stream("none").await;
    assert!(matches!(missing, Err(StorageError::NotFound(_))));
    assert!(disk.save("../up", b"x").await.is_err());
    let load = rec.span("storage.load").await;
    assert_eq!(facts(&load), "storage.bytes=5 storage.hit=true");
    let missing = rec.span("storage.load_stream").await;
    assert_eq!(facts(&missing), "storage.hit=false");
    assert!(!is_red(&missing));
    let saves = rec.named("storage.save").await;
    assert_eq!(facts(&saves[0]), "storage.bytes=5");
    assert_eq!(facts(&saves[1]), "error.type=invalid_path");
}

#[tokio::test]
async fn a_mail_says_size_and_nobody() {
    let rec = recorder().await;
    let inner = Arc::new(InMemoryMailer::new());
    let mailer = email::observed(inner.clone());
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
    let sent = rec.named("email.send").await;
    assert_eq!(facts(&sent[0]), "email.bytes=8");
    assert_eq!(facts(&sent[1]), "email.bytes=0 error.type=invalid_message");
}

// ------------------------------------------------------------------ Logins

#[tokio::test]
async fn a_login_says_the_result_and_nobody() {
    use rustango::orm::signals::auth::{
        send_user_logged_in, send_user_login_failed, AuthFailureReason, AuthRequestMeta,
        UserLoggedInContext, UserLoginFailedContext,
    };
    let rec = recorder().await;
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
    let logins = rec.named("login").await;
    assert_eq!(logins.len(), 2);
    assert_eq!(facts(&logins[0]), "login.result=ok login.source=admin");
    assert_eq!(
        facts(&logins[1]),
        "login.reason=locked login.result=failed login.source=jwt"
    );
    assert!(is_child(&logins[0], &rec.span("request").await));
}
