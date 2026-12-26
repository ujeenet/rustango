//! What reaches the collector, and what must not. No database server: the app
//! runs on one file.

#![cfg(all(unix, feature = "sqlite", feature = "tenancy"))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::Path;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{any, get};
use axum::Router;
use common::{attribute, text, Answer, App, Collector};
use opentelemetry_proto::tonic::trace::v1::{status::StatusCode, Span};
use rustango::jobs::{
    DatabaseJobQueue, Job, JobError, JobQueue as _, JobRegistry as _, JobSink as _,
};
use rustango::manage::Cli;
use rustango::sql::{raw_execute_pool, Auto, Pool};
use rustango_telemetry::{Setup, TenantField};
use tracing::Instrument as _;

const OUTSIDE: &str = "traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const OUTSIDE_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

fn api<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/posts/{id}", any(post))
        .route("/sign-up", get(sign_up))
        .route("/slow", get(slow))
        .route("/slow-query", get(slow_query))
        .route("/boom", get(boom))
        .route("/spawn", get(spawn))
        .route("/calls", get(calls))
        .route("/only-get", get(calls))
        .route("/audit/mine", get(calls))
        .route("/queries/{n}", get(queries))
        .route("/list/{n}", get(list))
        .route("/cached/{n}", get(cached))
        .route("/stream", get(stream))
        .route("/refused", get(refused))
}

/// A site whose pages are looked up, not routed.
async fn page(uri: axum::http::Uri) -> (axum::http::StatusCode, &'static str) {
    use axum::http::StatusCode;
    count().await;
    tracing::info_span!("look_up").in_scope(|| ());
    match uri.path() {
        "/zzabout" => (StatusCode::OK, "about"),
        "/zzbroken" => (StatusCode::INTERNAL_SERVER_ERROR, "broken"),
        _ => (StatusCode::NOT_FOUND, "nothing here"),
    }
}

async fn count() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    raw_execute_pool("SELECT 'zzsql' AS n", Vec::new(), &pool)
        .await
        .unwrap();
}

/// As many queries as the visitor wants.
async fn queries(Path(n): Path<u32>) -> &'static str {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    for _ in 0..n {
        raw_execute_pool("SELECT 'zzsql' AS n", Vec::new(), &pool)
            .instrument(tracing::info_span!("shelf"))
            .await
            .unwrap();
    }
    "ok"
}

/// The same in one span, so nothing but queries ends meanwhile.
async fn list(Path(n): Path<u32>) -> &'static str {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    async {
        for _ in 0..n {
            raw_execute_pool("SELECT 'zzsql' AS n", Vec::new(), &pool)
                .await
                .unwrap();
        }
    }
    .instrument(tracing::info_span!("list"))
    .await;
    "ok"
}

/// As many cache calls as the visitor wants, and then a query.
async fn cached(Path(n): Path<u32>) -> &'static str {
    let cache = rustango::cache::observed(Arc::new(rustango::cache::NullCache));
    for _ in 0..n {
        cache.exists("zzkey").await.unwrap();
    }
    count().await;
    "ok"
}

/// Runs in a worker of its own, without a server.
#[derive(serde::Serialize, serde::Deserialize)]
struct Ping;

impl Job for Ping {
    const NAME: &'static str = "ping";
    async fn run(&self) -> Result<(), JobError> {
        println!("pong");
        Ok(())
    }
}

/// As `make:worker` writes it, for one job and its second run.
async fn work() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    DatabaseJobQueue::ensure_table(&pool).await.unwrap();
    let queue = DatabaseJobQueue::with_workers(pool, 1);
    queue.register::<Ping>().await;
    for _ in 0..2 {
        queue.dispatch(&Ping).await.unwrap();
    }
    queue.start().await;
    while queue.pending_count().await > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    queue.shutdown().await;
}

/// The query runs when the handler is over.
async fn stream() -> Response {
    let rows = futures_util::stream::once(async {
        count().await;
        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"ok"))
    });
    let body = axum::body::Body::from_stream(rustango_telemetry::in_request(rows));
    Response::new(body)
}

/// A refused row that ends in a 500, and one the app can live with.
async fn refused() -> Result<&'static str, axum::http::StatusCode> {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let ask = |sql: &'static str| raw_execute_pool(sql, Vec::new(), &pool);
    async {
        let err = ask("SELECT zzsql FROM zzsql").await.unwrap_err();
        rustango_telemetry::record_db_error(&err);
    }
    .instrument(tracing::info_span!("try"))
    .await;
    let err = ask("SELECT zzsql FROM zzsql").await.unwrap_err();
    rustango_telemetry::record_db_error(&err);
    Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
}

async fn post(Path(_): Path<u32>) -> &'static str {
    async { tokio::time::sleep(Duration::from_millis(2)).await }
        .instrument(tracing::info_span!("load_post"))
        .await;
    "ok"
}

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "tel_users")]
pub struct User {
    #[rustango(primary_key)]
    id: Auto<i64>,
    #[rustango(unique, max_length = 64)]
    email: String,
}

/// The second row is refused; the app says so in every way a span can hold.
async fn sign_up() -> &'static str {
    let pool = Pool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    rustango::testkit::create_tables_for::<User>(&pool)
        .await
        .unwrap();
    let eve = User {
        id: Auto::Unset,
        email: "eve@example.com".to_owned(),
    };
    eve.clone().insert(&pool).await.unwrap();
    let Err(refused) = eve.clone().insert(&pool).await else {
        return "taken twice";
    };
    let span = tracing::info_span!("insert_user", error = tracing::field::Empty);
    span.in_scope(|| {
        tracing::error!(
            error = &refused as &(dyn std::error::Error + 'static),
            "insert failed"
        );
        tracing::error!("{} is taken: {refused}", eve.email);
        tracing::Span::current().record("error", tracing::field::display(&refused));
    });
    "refused"
}

/// Counts further and further until one query takes longer than sqlx's second.
async fn slow_query() -> &'static str {
    let pool = Pool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    let mut rows = 1_000_000_u64;
    let span = tracing::info_span!("report");
    loop {
        let sql = format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows}) \
             SELECT count(*) FROM n WHERE 'zzsql@example.com' <> ''"
        );
        let start = std::time::Instant::now();
        rustango::sql::raw_execute_pool(&sql, Vec::new(), &pool)
            .instrument(span.clone())
            .await
            .unwrap();
        if start.elapsed() > Duration::from_millis(1200) {
            break;
        }
        rows *= 2;
    }
    span.in_scope(|| tracing::warn!("the report is done"));
    "ok"
}

async fn slow() -> &'static str {
    tokio::time::sleep(Duration::from_secs(30)).await;
    "ok"
}

#[allow(clippy::unused_async)]
async fn boom() -> &'static str {
    assert!(std::env::var_os("TEL_CHILD").is_none(), "boom");
    "ok"
}

/// Leaves a task behind that holds on to the request's span.
async fn spawn() -> &'static str {
    let task = tokio::time::sleep(Duration::from_secs(3));
    tokio::spawn(task.instrument(tracing::info_span!("after_the_answer")));
    "ok"
}

/// The trace header a call to another service would carry.
async fn calls() -> String {
    let mut headers = HeaderMap::new();
    rustango_telemetry::inject(&mut headers);
    let header = headers.get("traceparent").map(|v| v.to_str().unwrap());
    header.unwrap_or("none").to_owned()
}

/// The app. `TEL_CHILD` is its command line, `TEL_SETUP` its options.
#[test]
#[ignore = "the cases below start it as a child process"]
fn child() {
    let Ok(args) = std::env::var("TEL_CHILD") else {
        return;
    };
    let app = move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        if let Err(e) = runtime.block_on(run(&args)) {
            eprintln!("Error: {e:?}");
            std::process::exit(3);
        }
    };
    // As big as the main thread's stack: a test's own is a quarter of it.
    let main = std::thread::Builder::new().stack_size(8 << 20);
    main.spawn(app).unwrap().join().unwrap();
}

async fn run(args: &str) -> Result<(), Box<dyn std::error::Error>> {
    let options = std::env::var("TEL_SETUP").unwrap_or_default();
    let has = |option: &str| options.split_whitespace().any(|o| o == option);
    if has("logs-first") {
        rustango::logging::setup();
    }
    if has("cache-first") {
        let _ = rustango::cache::observed(std::sync::Arc::new(rustango::cache::NullCache));
    }
    let mut setup = Setup::new().span_events(has("span-events"));
    if has("trust") {
        setup = setup.trust_callers(["127.0.0.0/8"]);
    }
    if has("trust-nonsense") {
        setup = setup.trust_callers(["the office"]);
    }
    if has("body-sizes") {
        setup = setup.body_sizes(true);
    }
    if has("three-queries") {
        setup = setup.max_queries(3);
    }
    if has("no-query-spans") {
        setup = setup.query_spans(false);
    }
    if has("query-metrics") {
        setup = setup.query_metrics(true);
    }
    if has("no-tenant") {
        setup = setup.tenant(TenantField::Off);
    }
    if has("facts") {
        setup = setup.resource([("service.name", "code"), ("zone", "code")]);
    }
    if has("spans-off") {
        setup = setup.spans("off");
    }
    if has("no-cache-spans") {
        setup = setup.spans("info,rustango_telemetry::cache=off");
    }
    let telemetry = setup.init()?;
    println!("{telemetry:?}");
    if has("scoped-logs") {
        // As a library or a test may do on a thread of its own.
        std::thread::spawn(|| {
            let quiet = tracing::subscriber::NoSubscriber::default();
            let _guard = tracing::subscriber::set_default(quiet);
            std::thread::sleep(Duration::from_secs(600));
        });
        std::thread::sleep(Duration::from_millis(50));
    }
    if has("twice") {
        let _second = rustango_telemetry::init()?;
    }
    if has("alone") {
        use tower::ServiceExt as _;
        let request = axum::http::Request::get("/posts/7").body(axum::body::Body::empty());
        let app = rustango_telemetry::trace(api::<()>());
        app.oneshot(request?).await?;
        return Ok(());
    }
    let mut kept = Some(telemetry);
    if has("dropped") {
        kept = None;
    }
    let mut cli = Cli::new().migrate_on_boot(false).with_settings_from_env();
    if has("tenants") {
        cli = cli.tenancy();
    }
    if has("mails") {
        cli = cli.mailer(std::sync::Arc::new(rustango::email::NullMailer));
    }
    let done = cli
        .command("work", "Run two jobs", |_, _| async {
            work().await;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .command("count", "Print a number", |_, _| async {
            tracing::info_span!("counting").in_scope(|| tracing::warn!("a log line"));
            println!("42");
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .api(if has("fallback") {
            api().fallback(page)
        } else if has("asks-early") {
            let ask = |req: axum::extract::Request, next: axum::middleware::Next| async {
                count().await;
                next.run(req).await
            };
            rustango_telemetry::trace(api()).layer(axum::middleware::from_fn(ask))
        } else if has("twice-traced") {
            rustango_telemetry::trace(rustango_telemetry::trace(api()))
        } else {
            api()
        })
        .run_with_args(args.split_whitespace().map(str::to_owned).collect())
        .await;
    drop(kept);
    done
}

/// SIGTERM sends what is left; the log level `warn` does not silence the spans.
#[test]
fn a_request_becomes_a_span_and_a_number() {
    let collector = Collector::start();
    let server = App::new(&collector.url).serve();
    server.get("/posts/7?page=2", &["User-Agent: test"]);
    let ended = server.stop();
    assert!(ended.ok, "{}", ended.err);

    let request = collector.span("GET /posts/{id}");
    assert_eq!(attribute(&request, "http.route").unwrap(), "/posts/{id}");
    assert_eq!(
        attribute(&request, "http.response.status_code").unwrap(),
        "200"
    );
    let child = collector.span("load_post");
    assert_eq!(child.trace_id, request.trace_id);
    assert_eq!(child.parent_span_id, request.span_id);
    // rustango's own request span would double it.
    assert_eq!(collector.spans().len(), 2);
    assert!(collector.has("shop"), "the service name");

    let requests = collector.metric("http.server.request.duration");
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests[0].0.contains("http.route=/posts/{id}"),
        "{requests:?}"
    );
    assert_eq!(requests[0].1, 1);
    assert!(collector.logs().is_empty());
}

/// Route, not path; no query; no made-up method.
#[test]
fn an_address_leaves_without_what_the_visitor_typed() {
    let collector = Collector::start();
    let server = App::new(&collector.url).serve();
    server.get("/posts/7?token=zzleak1&page=zzleak2", &[]);
    server.get("/zzleak3/reset?x=zzleak4", &[]);
    server.send("ZZLEAK5", "/posts/8", &[], Duration::from_secs(30));
    server.stop();
    let known = collector.span("GET /posts/{id}");
    assert_eq!(attribute(&known, "url.path").unwrap(), "/posts/{id}");
    assert_eq!(attribute(&known, "url.query"), None);
    // The unknown page is counted, without its address, and has no span.
    assert_eq!(requests(&collector, "404"), [None]);
    assert_eq!(names(&collector, "GET ").len(), 1);
    let made_up = collector.span("HTTP /posts/{id}");
    assert_eq!(
        attribute(&made_up, "http.request.method").unwrap(),
        "_OTHER"
    );
    assert!(!collector.has("zzleak") && !collector.has("ZZLEAK"));
    assert!(!collector.has("/posts/7"));
}

/// A query is a span inside the span that asked, by its words and tables.
#[test]
fn a_query_is_a_span_without_its_text() {
    let collector = Collector::start();
    let server = App::new(&collector.url).serve();
    server.get("/sign-up", &[]);
    server.get("/queries/2", &[]);
    server.stop();
    let request = collector.span("GET /sign-up");
    let create = collector.span("CREATE tel_users");
    assert_eq!(create.trace_id, request.trace_id);
    assert_eq!(create.parent_span_id, request.span_id);
    assert_eq!(create.kind, 3, "a client");
    assert!(create.start_time_unix_nano >= request.start_time_unix_nano);
    assert!(create.end_time_unix_nano <= request.end_time_unix_nano);
    assert_eq!(attribute(&create, "db.system.name").unwrap(), "sqlite");
    // The refused row too: sqlx says it is over like any other.
    assert_eq!(names(&collector, "INSERT tel_users").len(), 2);
    let spans = collector.spans();
    let shelves: Vec<_> = spans.iter().filter(|s| s.name == "shelf").collect();
    let asked: Vec<_> = spans.iter().filter(|s| s.name == "SELECT").collect();
    assert_eq!((shelves.len(), asked.len()), (2, 2));
    for query in asked {
        assert!(shelves.iter().any(|s| s.span_id == query.parent_span_id));
        let rows = attribute(query, "db.response.returned_rows");
        assert_eq!(rows.unwrap(), "1");
    }
    // Making a connection ready is not the app's work.
    for word in ["zzsql", "eve@", "PRAGMA", "app.db", "CREATE TABLE"] {
        assert!(!collector.has(word), "{word}");
    }
}

/// Before `trace` knows the route, after the handler has ended.
#[test]
fn a_query_at_the_edges_belongs_to_its_request() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("TEL_SETUP", "asks-early");
    let server = app.serve();
    server.get("/queries/1", &[]);
    assert!(server.get("/stream", &[]).contains("ok"));
    // Nobody serves it, so nobody sees its queries.
    server.get("/zzleak", &[]);
    server.stop();
    let early = collector.span("GET /queries/{n}");
    let spans = collector.spans();
    let of = |parent: &Span| {
        let of = |s: &&Span| s.trace_id == parent.trace_id && s.name == "SELECT";
        spans.iter().filter(of).count()
    };
    // One of the layer around `trace`, one inside it.
    assert_eq!(of(&early), 2);
    assert_eq!(of(&collector.span("GET /stream")), 2);
    assert_eq!(names(&collector, "SELECT").len(), 4);
}

/// A page served by the router's fallback has a span like any other; an address
/// nobody serves has none, and its queries neither.
#[test]
fn a_page_of_the_fallback_has_a_span() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("TEL_SETUP", "fallback");
    let server = app.serve();
    server.get("/zzabout?q=zzleak", &["User-Agent: test", OUTSIDE]);
    server.get("/zzbroken", &[]);
    server.get("/zznobody", &[]);
    server.get("/posts/7", &[]);
    server.stop();
    let spans = collector.spans();
    let pages: Vec<_> = spans
        .iter()
        .filter(|s| s.name == "GET (fallback)")
        .collect();
    let status = |s: &Span| attribute(s, "http.response.status_code").unwrap();
    let mut answers: Vec<_> = pages.iter().map(|s| status(s)).collect();
    answers.sort();
    assert_eq!(answers, ["200", "500"]);
    for page in &pages {
        assert_eq!(attribute(page, "http.route").unwrap(), "(fallback)");
        for name in ["SELECT", "look_up"] {
            let inside = |s: &&Span| s.name == name && s.parent_span_id == page.span_id;
            assert_eq!(spans.iter().filter(inside).count(), 1, "{name}");
        }
    }
    assert_eq!(names(&collector, "SELECT").len(), 2);
    let about = pages.iter().find(|s| status(s) == "200").unwrap();
    assert_eq!(attribute(about, "user_agent.original").unwrap(), "test");
    assert_eq!(hex(&about.links[0].trace_id), OUTSIDE_TRACE);
    collector.span("GET /posts/{id}");
    assert_eq!(
        requests(&collector, "200").iter().flatten().count(),
        2,
        "the page and the route"
    );
    assert_eq!(requests(&collector, "404"), [None]);
    assert!(!collector.has("/zz") && !collector.has("zzleak"));
    assert!(!collector.has("rustango.unserved"));
}

#[test]
fn a_page_with_many_queries_says_how_many_are_missing() {
    for (option, sent, missing) in [("three-queries", 3, Some("7")), ("no-query-spans", 0, None)] {
        let collector = Collector::start();
        let app = App::new(&collector.url).with("TEL_SETUP", option);
        let server = app.serve();
        server.get("/queries/10", &[]);
        let ended = server.stop();
        assert_eq!(names(&collector, "SELECT").len(), sent);
        let request = collector.span("GET /queries/{n}");
        let left_out = attribute(&request, "rustango.queries_left_out");
        assert_eq!(left_out.as_deref(), missing);
        let said = ended.err.matches("some query spans are not sent").count();
        assert_eq!(said, usize::from(missing.is_some()), "{}", ended.err);
    }
}

/// Cache calls share the room of the queries, unless they are switched off.
#[test]
fn cache_calls_that_are_switched_off_take_no_room() {
    let page = |setup| {
        let collector = Collector::start();
        let server = App::new(&collector.url).with("TEL_SETUP", setup).serve();
        server.get("/cached/201", &[]);
        server.stop();
        let cached = names(&collector, "cache.").len();
        let left_out = attribute(
            &collector.span("GET /cached/{n}"),
            "rustango.queries_left_out",
        );
        (cached, names(&collector, "SELECT").len(), left_out)
    };
    let (cached, queries, left_out) = page("");
    assert_eq!((cached, queries), (200, 0));
    assert_eq!(left_out.unwrap(), "2", "a call and the query");
    assert_eq!(page("no-cache-spans"), (0, 1, None));
}

/// Also when no request is recorded.
#[test]
fn queries_are_counted_when_asked() {
    let collector = Collector::start();
    let app = App::new(&collector.url)
        .with("TEL_SETUP", "query-metrics")
        .with("OTEL_TRACES_SAMPLER", "always_off");
    let server = app.serve();
    server.get("/queries/5", &[]);
    server.stop();
    let counted = collector.metric("db.client.operation.duration");
    let labels = "db.query.summary=SELECT db.system.name=sqlite";
    assert_eq!(counted, [(labels.to_owned(), 5)]);
    assert!(collector.spans().is_empty());
}

/// `SQLite` works on a thread of its own, so the span around the query has it.
#[test]
fn a_failed_query_says_its_code() {
    let collector = Collector::start();
    let server = App::new(&collector.url).serve();
    server.get("/refused", &[]);
    server.stop();
    let tried = collector.span("try");
    assert_eq!(attribute(&tried, "error.type").unwrap(), "1");
    assert_eq!(attribute(&tried, "db.response.status_code").unwrap(), "1");
    let request = collector.span("GET /refused");
    assert_eq!(attribute(&request, "error.type").unwrap(), "1");
    let counted = collector.metric("http.server.request.duration");
    assert!(counted[0].0.contains("error.type=500"), "{counted:?}");
    assert!(!collector.has("zzsql"));
}

/// A slow collector and pages full of queries: the queue of the queries runs
/// over, and still no request is missing.
#[test]
fn a_full_queue_costs_queries_and_no_request() {
    let collector = Collector::answering(Answer::Slow(Duration::from_millis(700)));
    let app = App::new(&collector.url)
        .with("OTEL_BSP_MAX_QUEUE_SIZE", "256")
        .with("OTEL_BSP_MAX_EXPORT_BATCH_SIZE", "128");
    let server = app.serve();
    let (pages, queries) = (60, 200);
    for _ in 0..pages {
        assert_eq!(server.get(&format!("/queries/{queries}"), &[]), "ok");
    }
    server.stop();
    let sent = names(&collector, "SELECT").len();
    assert!(sent > 0 && sent < pages * queries, "{sent} queries");
    assert_eq!(names(&collector, "GET ").len(), pages);
}

/// A full queue is said once, and not in the middle of a query's line: that would
/// make the logs and the span events take the line, with its SQL.
#[test]
fn a_full_queue_lets_no_sql_out() {
    let collector = Collector::answering(Answer::Slow(Duration::from_millis(300)));
    let server = App::new(&collector.url)
        .with("TEL_SETUP", "span-events")
        .with("OTEL_LOGS_EXPORTER", "otlp")
        .with("OTEL_BSP_MAX_QUEUE_SIZE", "8")
        .with("OTEL_BSP_MAX_EXPORT_BATCH_SIZE", "4")
        .serve();
    assert_eq!(server.get("/list/150", &[]), "ok");
    let ended = server.stop();
    assert!(!collector.has("zzsql"));
    let sent = names(&collector, "SELECT").len();
    assert!(sent > 0 && sent < 150, "{sent} queries");
    let said = ended.err.matches("some spans are not sent").count();
    assert_eq!(said, 1, "{}", ended.err);
    assert!(!ended.err.contains("BatchSpanProcessor"), "{}", ended.err);
}

/// Somebody else's `set_default`, on any thread, changes how each line travels.
#[test]
fn a_scoped_subscriber_breaks_no_query() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("TEL_SETUP", "scoped-logs");
    let server = app.serve();
    assert_eq!(server.get("/queries/2", &[]), "ok");
    let ended = server.stop();
    assert!(!ended.err.contains("panicked"), "{}", ended.err);
    assert_eq!(names(&collector, "SELECT").len(), 2);
}

/// The names of the spans that start with `start`.
fn names(collector: &Collector, start: &str) -> Vec<String> {
    let names = collector.spans().into_iter().map(|s| s.name);
    names.filter(|n| n.starts_with(start)).collect()
}

/// The routes that were answered with `status`; `None` is an answer without one.
fn requests(collector: &Collector, status: &str) -> Vec<Option<String>> {
    let status = format!("http.response.status_code={status}");
    let counted = collector.metric("http.server.request.duration");
    let answered = counted.iter().filter(|(l, _)| l.contains(&status));
    answered
        .map(|(l, _)| fact(l, "http.route").map(ToOwned::to_owned))
        .collect()
}

/// Answers that no route gave: rustango's own page, a wrong method, a probe.
#[test]
fn an_answer_from_outside_the_routes_is_seen() {
    let collector = Collector::start();
    let server = App::new(&collector.url).serve();
    server.get("/admin/users/zzleak1?key=zzleak2", &["User-Agent: zzleak3"]);
    server.send("POST", "/only-get", &[], Duration::from_secs(30));
    server.get("/audit/mine", &[]);
    server.get("/health", &[]);
    server.stop();
    let page = collector.span("GET /admin");
    assert_eq!(attribute(&page, "url.path").unwrap(), "/admin");
    assert!(page.parent_span_id.is_empty());
    // The app's own route under a name of the operator console.
    let own = collector.span("GET /audit/mine");
    let routes = own.attributes.iter().filter(|a| a.key == "http.route");
    assert_eq!(routes.count(), 1);
    assert_eq!(requests(&collector, "405").len(), 1);
    let counted = collector.metric("http.server.request.duration");
    let all: i64 = counted.iter().map(|(_, n)| n).sum();
    assert_eq!(all, 3, "the probe is not counted: {counted:?}");
    assert!(!collector.has("zzleak") && !collector.has("/health"));
}

/// `trace(trace(api()))` is one span and one request.
#[test]
fn a_router_given_twice_counts_once() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("TEL_SETUP", "twice-traced");
    let server = app.serve();
    server.get("/posts/7", &[]);
    server.stop();
    collector.span("GET /posts/{id}");
    let counted = collector.metric("http.server.request.duration");
    assert_eq!(counted.len(), 1);
    assert_eq!(counted[0].1, 1);
}

/// How big a request is costs two thirds of the series, so it waits to be asked.
#[test]
fn body_sizes_are_counted_when_asked() {
    for (option, sets) in [("", 0), ("body-sizes", 1)] {
        let collector = Collector::start();
        let server = App::new(&collector.url).with("TEL_SETUP", option).serve();
        server.get("/posts/7", &["Content-Length: 0"]);
        server.stop();
        for name in [
            "http.server.request.body.size",
            "http.server.response.body.size",
        ] {
            assert_eq!(collector.metric(name).len(), sets, "{name}");
        }
    }
}

/// A router served without rustango around it.
#[test]
fn a_router_of_its_own_is_traced() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("TEL_SETUP", "alone");
    let ended = app.run("alone");
    assert!(ended.ok, "{}", ended.err);
    let request = collector.span("GET /posts/{id}");
    assert_eq!(collector.span("load_post").parent_span_id, request.span_id);
    assert_eq!(
        attribute(&request, "http.response.status_code").unwrap(),
        "200"
    );
    assert_eq!(
        requests(&collector, "200"),
        [Some("/posts/{id}".to_owned())]
    );
}

/// A span does not say in which folder the app was built.
#[test]
fn a_source_path_stays_home() {
    let collector = Collector::start();
    let server = App::new(&collector.url).serve();
    server.get("/posts/7", &[]);
    server.stop();
    collector.span("load_post");
    assert!(!collector.has("tests/telemetry.rs"));
}

/// A refused row: the database's error and the app's line with the email.
#[test]
fn an_error_text_leaves_only_when_asked() {
    let asked = [
        (("TEL_SETUP", ""), false),
        (("TEL_SETUP", "span-events"), true),
        (("OTEL_LOGS_EXPORTER", "otlp"), true),
    ];
    for ((name, value), sent) in asked {
        let collector = Collector::start();
        let server = App::new(&collector.url).with(name, value).serve();
        assert_eq!(server.get("/sign-up", &[]), "refused");
        let ended = server.stop();
        collector.span("insert_user");
        for text in ["UNIQUE constraint failed", "eve@example.com"] {
            assert!(ended.err.contains(text), "the log: {}", ended.err);
            assert_eq!(collector.has(text), sent, "{text} with {name}={value}");
        }
    }
}

/// sqlx quotes a slow query at `warn`, and every query at `debug`.
#[test]
fn the_text_of_a_query_never_leaves() {
    let collector = Collector::start();
    let server = App::new(&collector.url)
        .with("TEL_SETUP", "span-events")
        .with("OTEL_LOGS_EXPORTER", "otlp")
        .with("RUST_LOG", "info,sqlx=debug")
        .with("RUSTANGO__SERVER__REQUEST_TIMEOUT_SECS", "60")
        .serve();
    assert_eq!(server.get("/slow-query", &[]), "ok");
    let ended = server.stop();
    // Your own log has it, so the app did write it.
    for text in ["slow statement", "zzsql@example.com", "WITH RECURSIVE"] {
        assert!(ended.err.contains(text), "the log: {}", ended.err);
        assert!(!collector.has(text), "{text} was sent");
    }
    // Both ways out are open: the app's own line took them.
    let done = "the report is done";
    let report = collector.span("report");
    assert!(report.events.iter().any(|e| e.name == done), "{report:?}");
    let logs = collector.logs();
    assert!(logs
        .iter()
        .any(|l| text(l.body.as_ref().and_then(|b| b.value.as_ref())) == done));
}

fn fact<'a>(sender: &'a str, key: &str) -> Option<&'a str> {
    let start = format!("{key}=");
    sender.split(' ').find_map(|f| f.strip_prefix(&start))
}

/// Two copies of one app: one service, two ids, the same id on all three kinds.
#[test]
fn each_process_has_its_own_id() {
    let collector = Collector::start();
    let copy = || App::new(&collector.url).with("OTEL_LOGS_EXPORTER", "otlp");
    let copies = [copy().serve(), copy().serve()];
    for copy in &copies {
        copy.get("/sign-up", &[]);
    }
    for copy in copies {
        copy.stop();
    }
    assert!(!collector.spans().is_empty() && !collector.logs().is_empty());
    assert!(!collector.metric("http.server.request.duration").is_empty());
    let senders = collector.senders();
    assert_eq!(senders.len(), 2, "{senders:?}");
    let ids = senders.iter().map(|s| {
        assert_eq!(fact(s, "service.name"), Some("shop"));
        fact(s, "service.instance.id").expect("an id")
    });
    let ids: Vec<_> = ids.collect();
    assert_ne!(ids[0], ids[1]);
}

/// Code, then `OTEL_SERVICE_NAME`, then `OTEL_RESOURCE_ATTRIBUTES`, then detected.
#[test]
fn what_you_say_about_the_app_wins() {
    let sender = |facts: &str, setup| {
        let collector = Collector::start();
        let app = App::new(&collector.url)
            .with("OTEL_RESOURCE_ATTRIBUTES", facts)
            .with("TEL_SETUP", setup);
        assert!(app.run("count").ok);
        let senders = collector.senders();
        assert_eq!(senders.len(), 1, "{senders:?}");
        senders.into_iter().next().unwrap()
    };
    let facts = "service.name=list,zone=list,service.instance.id=mine";
    let said = sender(facts, "");
    assert_eq!(fact(&said, "service.name"), Some("shop"));
    assert_eq!(fact(&said, "zone"), Some("list"));
    assert_eq!(fact(&said, "service.instance.id"), Some("mine"));
    let coded = sender(facts, "facts");
    assert_eq!(fact(&coded, "service.name"), Some("code"));
    assert_eq!(fact(&coded, "zone"), Some("code"));
    // An id that was not filled in is no id.
    let empty = sender("service.instance.id=", "");
    assert_eq!(fact(&empty, "service.instance.id").unwrap().len(), 36);
}

/// The detectors find the command line; it stays home, as does a guessed pod.
#[test]
fn the_command_line_stays_home() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("HOSTNAME", "zzpod");
    assert!(app.run("count").ok);
    let senders = collector.senders();
    assert_eq!(senders.len(), 1, "{senders:?}");
    assert_eq!(fact(&senders[0], "k8s.pod.name"), None);
    // `--exact` is in the arguments of this very process.
    for private in ["--exact", "zzpod", "command_args", "host.id"] {
        assert!(!collector.has(private), "{private} in {senders:?}");
    }
}

/// On Kubernetes an id that every pod shares is said at the start.
#[test]
fn a_shared_id_is_said() {
    let app = |id| {
        App::new("")
            .with("KUBERNETES_SERVICE_HOST", "10.0.0.1")
            .with("HOSTNAME", "web-7f9c-x2")
            .with("OTEL_RESOURCE_ATTRIBUTES", id)
            .run("version")
            .err
    };
    let said = "does not name this pod";
    assert!(app("service.instance.id=web").contains(said));
    assert!(!app("service.instance.id=shop.web-7f9c-x2.web").contains(said));
    assert!(!app("").contains(said));
}

/// With the logs on, a log line belongs to its request's trace.
#[test]
fn the_logs_carry_their_trace() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("OTEL_LOGS_EXPORTER", "otlp");
    let server = app.serve();
    server.get("/sign-up", &[]);
    server.stop();
    let logs = collector.logs();
    let line = logs
        .iter()
        .find(|l| text(l.body.as_ref().and_then(|b| b.value.as_ref())) == "insert failed")
        .expect("the log line");
    assert_eq!(line.trace_id, collector.span("GET /sign-up").trace_id);
}

/// The app's own log, in each format.
#[test]
fn a_log_line_names_its_trace() {
    for format in ["json", "full", "compact", "pretty"] {
        let collector = Collector::start();
        let app = App::new(&collector.url)
            .with("RUSTANGO__LOGGING__FORMAT", format)
            // The caller's id is on the request's own span, at `info`.
            .with("RUST_LOG", "info");
        let server = app.serve();
        server.get("/sign-up", &[OUTSIDE]);
        let ended = server.stop();
        let request = collector.span("GET /sign-up");
        let (trace, span) = (hex(&request.trace_id), hex(&request.span_id));
        assert!(
            ended.err.contains("caller_trace_id"),
            "{format}: {}",
            ended.err
        );
        if format != "json" {
            let ids = format!("trace_id={trace} span_id={span}");
            assert!(ended.err.contains(&ids), "{format}: {}", ended.err);
            continue;
        }
        let lines = ended.err.lines();
        let lines = lines.filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok());
        let line = lines
            .into_iter()
            .find(|l| l["fields"]["message"] == "insert failed")
            .expect("the log line");
        // `hex` writes lowercase, as the standard wants.
        assert_eq!(line["trace_id"], trace.as_str());
        assert!(line["span_id"].as_str().is_some_and(|s| s.len() == 16));
        // Both ids of the caller's are still there, under a name of their own.
        assert_eq!(line["span"]["trace_id"], serde_json::Value::Null);
        let caller = line["spans"][0]["caller_trace_id"].as_str();
        assert_eq!(caller, Some(OUTSIDE_TRACE), "{line}");
    }
}

/// A handler that answers in one step: the lines after it are written in the
/// same step, outside the handler.
#[test]
fn a_quick_answers_lines_name_its_trace() {
    let collector = Collector::start();
    let app = App::new(&collector.url)
        .with("RUSTANGO__LOGGING__FORMAT", "json")
        .with("RUST_LOG", "info")
        .with("OTEL_LOGS_EXPORTER", "otlp");
    let server = app.serve();
    server.get("/only-get", &[]);
    server.get("/boom", &[]);
    let ended = server.stop();
    let lines: Vec<serde_json::Value> = ended
        .err
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let logs = collector.logs();
    for (path, target, name) in [
        ("/only-get", "rustango::access_log", "GET /only-get"),
        ("/boom", "rustango::error", "GET /boom"),
        ("/boom", "rustango::access_log", "GET /boom"),
    ] {
        let request = collector.span(name);
        let line = lines
            .iter()
            .find(|l| l["target"] == target && l.to_string().contains(path))
            .unwrap_or_else(|| panic!("no {target} line for {path}: {}", ended.err));
        assert_eq!(line["trace_id"], hex(&request.trace_id), "{line}");
        assert_eq!(line["span_id"], hex(&request.span_id), "{line}");
        let sent = logs.iter().any(|l| l.trace_id == request.trace_id);
        assert!(sent, "no log record in the trace of {path}");
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// An outsider's id is a link, and does not name our trace.
#[test]
fn an_outside_trace_is_linked_and_not_joined() {
    let collector = Collector::start();
    let server = App::new(&collector.url).serve();
    // The second is the app's own, under a name of the operator console.
    for path in ["/posts/7", "/audit/mine"] {
        server.get(path, &[OUTSIDE, "tracestate: vendor=zzleak"]);
    }
    server.stop();
    for name in ["GET /posts/{id}", "GET /audit/mine"] {
        let request = collector.span(name);
        assert_ne!(hex(&request.trace_id), OUTSIDE_TRACE);
        assert!(request.parent_span_id.is_empty());
        let links: Vec<_> = request.links.iter().map(|l| hex(&l.trace_id)).collect();
        assert_eq!(links, [OUTSIDE_TRACE], "{name}");
    }
    // The rest of the header is free text.
    assert!(!collector.has("zzleak"));
}

/// The outsider sets "record this"; nothing is recorded.
#[test]
fn an_outsider_cannot_switch_recording_on() {
    for sampler in ["traceidratio", "parentbased_traceidratio"] {
        let app = |setup| {
            let collector = Collector::start();
            let app = App::new(&collector.url)
                .with("OTEL_TRACES_SAMPLER", sampler)
                .with("OTEL_TRACES_SAMPLER_ARG", "0")
                .with("TEL_SETUP", setup);
            let server = app.serve();
            server.get("/posts/7", &[OUTSIDE]);
            server.stop();
            collector.spans().len()
        };
        assert_eq!(app(""), 0, "{sampler}");
        // The other half of the proof: a trusted caller's choice counts.
        if sampler.starts_with("parentbased") {
            assert_eq!(app("trust"), 2);
        }
    }
}

/// A trusted caller's trace goes on, but not through a proxy nobody checked.
#[test]
fn a_trusted_caller_is_joined() {
    let collector = Collector::start();
    let server = App::new(&collector.url).with("TEL_SETUP", "trust").serve();
    server.get("/posts/7", &[OUTSIDE]);
    server.get("/audit/mine", &[OUTSIDE]);
    let proxies = [
        "X-Forwarded-For: 203.0.113.9",
        "X-Forwarded-Proto: https",
        "X-Forwarded-Host: shop.example.com",
        "Via: 1.1 proxy",
    ];
    for header in proxies {
        server.get("/calls", &[OUTSIDE, header]);
    }
    server.stop();
    for name in ["GET /posts/{id}", "GET /audit/mine"] {
        let joined = collector.span(name);
        assert_eq!(hex(&joined.trace_id), OUTSIDE_TRACE, "{name}");
        assert_eq!(hex(&joined.parent_span_id), "00f067aa0ba902b7");
        assert!(joined.links.is_empty());
    }
    let spans = collector.spans();
    let forwarded: Vec<_> = spans.iter().filter(|s| s.name == "GET /calls").collect();
    assert_eq!(forwarded.len(), proxies.len());
    for span in forwarded {
        assert_ne!(hex(&span.trace_id), OUTSIDE_TRACE);
        assert_eq!(span.links.len(), 1);
    }
}

#[test]
fn a_call_carries_the_trace_when_asked() {
    let collector = Collector::start();
    let server = App::new(&collector.url).serve();
    let header = server.get("/calls", &[]);
    server.stop();
    let request = collector.span("GET /calls");
    let want = format!("00-{}-{}-01", hex(&request.trace_id), hex(&request.span_id));
    assert_eq!(header, want);
}

/// Requests that end badly end all the same: the count of open ones is zero.
#[test]
fn a_cut_or_broken_request_is_not_open_for_ever() {
    let collector = Collector::start();
    let server = App::new(&collector.url).serve();
    server.get("/posts/7", &[]);
    server.get("/boom", &[]);
    // The visitor hangs up, then the server's own time limit of three seconds.
    server.send("GET", "/slow", &[], Duration::from_secs(1));
    server.get("/slow", &[]);
    server.stop();
    let open = collector.metric("http.server.active_requests");
    assert!(!open.is_empty());
    assert!(open.iter().all(|(_, n)| *n == 0), "{open:?}");
    let broken = collector.span("GET /boom");
    assert_eq!(attribute(&broken, "error.type").unwrap(), "panic");
    assert_eq!(broken.status.unwrap().code, StatusCode::Error as i32);
    let spans = collector.spans();
    let cut = spans.iter().filter(|s| s.name == "GET /slow");
    let mut why: Vec<_> = cut.map(|s| attribute(s, "error.type").unwrap()).collect();
    why.sort();
    assert_eq!(why, ["504", "cancelled"]);
    // The 500 and the 504 are made outside the routes, and counted with them.
    assert_eq!(requests(&collector, "500"), [Some("/boom".to_owned())]);
    assert_eq!(requests(&collector, "504"), [Some("/slow".to_owned())]);
}

/// The request's time is not the time of the task it left behind.
#[test]
fn a_request_ends_before_the_task_it_started() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("OTEL_BSP_SCHEDULE_DELAY", "50");
    let server = app.serve();
    server.get("/spawn", &[]);
    let start = std::time::Instant::now();
    while !collector.has("after_the_answer") && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(50));
    }
    server.stop();
    // The task sleeps three seconds; a request held open would end with it.
    let task = collector.span("after_the_answer");
    let request = collector.span("GET /spawn");
    assert!(request.end_time_unix_nano + 1_000_000_000 < task.end_time_unix_nano);
}

/// The end of a command sends too. The stdout of rustango's own commands stays
/// clean; an app's own arguments may start a server, whose stdout is its log.
#[test]
fn a_command_sends_and_keeps_its_output_clean() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("RUST_LOG", "info");
    let start = format!("traces=to {}/v1/traces", collector.url);
    let own = app.run("count");
    assert!(own.ok, "{}", own.err);
    collector.span("counting");
    assert!(own.out.contains("42\n"), "{}", own.out);
    assert!(own.out.contains("a log line"), "{}", own.out);
    assert!(own.out.contains(&start), "{}", own.out);
    let rustangos = app.run("version");
    assert!(rustangos.ok, "{}", rustangos.err);
    assert!(!rustangos.out.contains(&start), "{}", rustangos.out);
    assert!(rustangos.err.contains(&start), "{}", rustangos.err);
}

/// A collector that never answers costs a stop three seconds, a request nothing.
#[test]
fn a_dead_collector_holds_nobody_up() {
    let collector = Collector::answering(Answer::Hang);
    let app = App::new(&collector.url)
        .with("OTEL_LOGS_EXPORTER", "otlp")
        .with("OTEL_EXPORTER_OTLP_TIMEOUT", "120000");
    let server = app.serve();
    let start = std::time::Instant::now();
    assert_eq!(server.get("/posts/7", &[]), "ok");
    assert!(start.elapsed() < Duration::from_secs(30));
    let ended = server.stop();
    assert!(ended.ok, "{}", ended.err);
    // Three seconds, and a lot of room for a slow machine: a hang takes 120.
    assert!(ended.took < Duration::from_secs(30), "{:?}", ended.took);
    assert!(
        ended.err.contains("the last telemetry was not sent"),
        "{}",
        ended.err
    );
}

/// Many failed batches, one line for each signal.
#[test]
fn a_failing_export_is_said_once() {
    let app = App::new("http://127.0.0.1:1")
        .with("OTEL_BSP_SCHEDULE_DELAY", "50")
        .with("OTEL_METRICS_EXPORTER", "none");
    let server = app.serve();
    for _ in 0..4 {
        server.get("/posts/7", &[]);
        std::thread::sleep(Duration::from_millis(1500));
    }
    let ended = server.stop();
    let said = ended.err.matches("telemetry export failed").count();
    assert_eq!(said, 1, "{}", ended.err);
    assert!(!ended.err.contains("Export.Failed"), "{}", ended.err);
}

/// A key goes to the collector, and into no log line, error or debug text.
#[test]
fn a_key_reaches_the_collector_only() {
    let collector = Collector::start();
    let app = App::new(&collector.url)
        .with("OTEL_EXPORTER_OTLP_HEADERS", "x-key=zzleak")
        .with("RUST_LOG", "debug");
    let ended = app.run("count");
    assert!(ended.ok, "{}", ended.err);
    let heads = collector.heads();
    assert!(!heads.is_empty());
    assert!(
        heads.iter().all(|h| h.contains("x-key: zzleak")),
        "{heads:?}"
    );
    assert!(ended.out.contains("Telemetry {"), "{}", ended.out);
    assert!(!ended.out.contains("zzleak"), "{}", ended.out);
    assert!(!ended.err.contains("zzleak"), "{}", ended.err);
}

/// What the paid services want: a path of their own, a key, `gzip` and `delta`.
#[test]
fn a_paid_service_gets_its_path_key_gzip_and_delta() {
    let collector = Collector::start();
    let app = App::new(&format!("{}/otlp", collector.url))
        .with(
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
            &format!("{}/v1/metrics", collector.url),
        )
        .with("OTEL_EXPORTER_OTLP_HEADERS", "authorization=Basic%20zzkey")
        .with("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip")
        .with("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE", "delta");
    let server = app.serve();
    server.get("/posts/7", &[]);
    server.stop();
    let heads = collector.heads();
    for path in ["post /otlp/v1/traces ", "post /v1/metrics "] {
        let sent = heads.iter().find(|h| h.starts_with(path)).expect(path);
        for header in [
            "authorization: basic zzkey",
            "content-encoding: gzip",
            "content-type: application/x-protobuf",
        ] {
            assert!(sent.contains(header), "{header}: {sent}");
        }
    }
    // Read after unpacking, so the body is what the header says.
    assert!(collector.is_delta("http.server.request.duration"));
}

#[test]
fn a_redirect_is_not_followed() {
    let other = Collector::start();
    let collector = Collector::answering(Answer::RedirectTo(other.url.clone()));
    let app = App::new(&collector.url).with("OTEL_EXPORTER_OTLP_HEADERS", "x-key=k");
    app.run("count");
    assert!(!collector.heads().is_empty());
    assert!(other.heads().is_empty());
}

/// The line that says what is traced, and the one that says what is not.
#[test]
fn the_start_says_what_is_traced() {
    let collector = Collector::start();
    let app = |setup| {
        let app = App::new(&collector.url).with("RUST_LOG", "info");
        app.with("TEL_SETUP", setup)
    };
    let line = |ended: &common::Ended| {
        let lines = ended.err.lines();
        let mut own = lines.filter(|l| l.contains("rustango::observe"));
        let line = own.next().expect("the line").to_owned();
        assert!(own.next().is_none(), "{}", ended.err);
        line
    };
    let ended = app("").serve().stop();
    let bare = r#"routes=true jobs="none" mail=false cache=false disks=false"#;
    assert!(line(&ended).contains(bare), "{}", line(&ended));
    // The mailer the app gives, and the disk of the tenants' logos.
    let full = app("tenants mails");
    assert!(full.run("dbmigrate apply").ok);
    let full = line(&full.serve().stop());
    assert!(
        full.contains("mail=true") && full.contains("disks=true"),
        "{full}"
    );

    // The export's own line says `off`, so this one says nothing.
    let quiet = [
        app("").with("OTEL_EXPORTER_OTLP_ENDPOINT", ""),
        app("").with("OTEL_SDK_DISABLED", "true"),
        app("").with("OTEL_TRACES_EXPORTER", "none"),
    ];
    for app in quiet {
        let ended = app.serve().stop();
        assert!(ended.err.contains("traces=off"), "{}", ended.err);
        assert!(!ended.err.contains("rustango::observe"), "{}", ended.err);
    }

    let late = app("").with("TEL_SETUP", "cache-first").serve().stop();
    let said = "call `rustango_telemetry::init()` first in `main`";
    assert!(late.ok && late.err.contains(said), "{}", late.err);
    assert!(!ended.err.contains(said), "{}", ended.err);
}

/// `[admin] url_prefix` moves the admin; its spans still leave the rest of the
/// path at home.
#[test]
fn a_moved_admin_is_named_by_its_prefix() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("RUSTANGO__ADMIN__URL_PREFIX", "/back-office");
    let server = app.serve();
    server.get("/back-office/zzusers/7", &[]);
    server.stop();
    collector.span("GET /back-office");
    assert!(!collector.has("zzusers"));
}

/// Without an address the app is as before.
#[test]
fn no_address_means_no_export() {
    let app = App::new("").with("RUST_LOG", "info");
    let server = app.serve();
    assert_eq!(server.get("/posts/7", &[OUTSIDE]), "ok");
    assert_eq!(server.get("/calls", &[OUTSIDE]), "none");
    let ended = server.stop();
    let why = "traces=off (OTEL_EXPORTER_OTLP_ENDPOINT is not set)";
    assert!(ended.err.contains(why), "{}", ended.err);

    let collector = Collector::start();
    let app = App::new(&collector.url).with("OTEL_SDK_DISABLED", "true");
    assert!(app.run("count").ok);
    assert!(collector.heads().is_empty());
}

#[test]
fn a_span_filter_chooses_only_your_own_spans() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("TEL_SETUP", "spans-off");
    let server = app.serve();
    server.get("/posts/7", &[]);
    server.stop();
    assert_eq!(collector.spans().len(), 1);
    collector.span("GET /posts/{id}");
}

/// The span names the tenant, a metric never does.
#[test]
fn a_tenants_request_names_it() {
    for (options, named) in [("tenants", true), ("tenants trust no-tenant", false)] {
        let collector = Collector::start();
        let app = App::new(&collector.url).with("TEL_SETUP", options);
        let registry = app.run("dbmigrate apply");
        assert!(registry.ok, "{}", registry.err);
        let tenant = format!(
            "create-tenant acme --mode database --database-url {}",
            app.database("acme")
        );
        let tenant = app.run(&tenant);
        assert!(tenant.ok, "{}", tenant.err);
        let server = app.serve();
        assert_eq!(server.get("/posts/7", &["Host: acme.localhost"]), "ok");
        server.get("/boom", &["Host: acme.localhost"]);
        // A page of rustango's own never comes to `trace`.
        server.get("/login", &[OUTSIDE]);
        server.stop();
        let page = collector.span("GET /login");
        assert_ne!(hex(&page.trace_id), OUTSIDE_TRACE);
        let queries = names(&collector, "SELECT rustango_");
        assert!(!queries.is_empty(), "{:?}", names(&collector, ""));
        for name in ["GET /posts/{id}", "GET /boom"] {
            let tenant = attribute(&collector.span(name), "tenant");
            assert_eq!(tenant.as_deref(), named.then_some("acme"), "{name}");
        }
        let requests = collector.metric("http.server.request.duration");
        assert!(!requests.is_empty());
        assert!(!format!("{requests:?}").contains("acme"), "{requests:?}");
        // rustango's own spans name the tenant too, and stay out.
        assert_eq!(collector.has("acme"), named);
    }
}

/// Every mistake stops the start with a sentence that says what to do.
#[test]
fn a_mistake_is_named_at_the_start() {
    let address = "https://collector.example.com:4318";
    let cases: &[(&[(&str, &str)], &str)] = &[
        (
            &[("TEL_SETUP", "logs-first")],
            "#[rustango::main(logging = false)]",
        ),
        (&[("TEL_SETUP", "twice")], "`init` was called twice"),
        (
            &[("TEL_SETUP", "trust-nonsense")],
            "`the office` is not an address",
        ),
        (&[("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")], "usually 4318"),
        (
            &[("OTEL_TRACES_EXPORTER", "zipkin")],
            "it can be `otlp` or `none`",
        ),
        (
            &[("OTEL_TRACES_SAMPLER", "sometimes")],
            "is `sometimes`; use always_on",
        ),
        (
            &[("OTEL_TRACES_SAMPLER", "traceidratio")],
            "a number from 0 to 1",
        ),
        (
            &[("OTEL_EXPORTER_OTLP_TIMEOUT", "10s")],
            "write milliseconds",
        ),
        (
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", "localhost:4318")],
            "is not an address like",
        ),
        (
            &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://me:zzleak@host:4318")],
            "put a key in",
        ),
        (
            &[("OTEL_EXPORTER_OTLP_HEADERS", "a=1,zzleak")],
            "at entry 2",
        ),
        (
            &[("OTEL_EXPORTER_OTLP_CERTIFICATE", "nowhere.pem")],
            "could not be read",
        ),
        (
            &[("OTEL_EXPORTER_OTLP_CERTIFICATE", "config/default.toml")],
            "holds no readable PEM certificate",
        ),
        (
            &[("OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE", "me.pem")],
            "cannot show a client certificate",
        ),
        (
            &[("OTEL_EXPORTER_OTLP_TRACES_CLIENT_KEY", "me.key")],
            "cannot show a client certificate",
        ),
        (
            &[
                (
                    "OTEL_EXPORTER_OTLP_ENDPOINT",
                    "http://collector.example.com:4318",
                ),
                ("OTEL_EXPORTER_OTLP_HEADERS", "authorization=zzleak"),
                ("RUSTANGO_ENV", "staging"),
            ],
            "OTEL_EXPORTER_OTLP_HEADERS holds a key",
        ),
    ];
    for (env, want) in cases {
        let app = env.iter().fold(App::new(address), |app, (name, value)| {
            app.with(name, value)
        });
        let ended = app.run("count");
        assert!(!ended.ok, "{env:?} started");
        assert!(ended.err.contains(want), "{env:?}: {}", ended.err);
        assert!(!ended.err.contains("zzleak"), "{env:?}: {}", ended.err);
    }
}

/// `let _ = init()?` ends the export before the server starts.
#[test]
fn a_lost_value_is_said() {
    let collector = Collector::start();
    let app = App::new(&collector.url).with("TEL_SETUP", "dropped");
    // A process that only runs jobs builds no router. Two runs, one warning.
    for ended in [app.serve().stop(), app.run("work")] {
        assert!(ended.ok, "{}", ended.err);
        let said = ended.err.matches("let _telemetry = ").count();
        assert_eq!(said, 1, "{}", ended.err);
    }
    let kept = App::new(&collector.url).run("work");
    assert!(
        kept.ok && !kept.err.contains("let _telemetry = "),
        "{}",
        kept.err
    );
    assert_eq!(names(&collector, "process ping").len(), 2);
}
