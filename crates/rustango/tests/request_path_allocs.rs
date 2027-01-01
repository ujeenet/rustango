//! Allocation guards for helpers that run on every request or render.
//! The counter is process-wide, so each test holds `SERIAL` while it counts.

#[cfg(all(feature = "config", feature = "manage", feature = "sqlite"))]
use axum::extract::Request;
#[cfg(all(feature = "config", feature = "manage", feature = "sqlite"))]
use axum::routing;
#[cfg(all(feature = "config", feature = "manage", feature = "sqlite"))]
use rustango::config::Settings;
#[cfg(all(feature = "config", feature = "manage", feature = "sqlite"))]
use rustango::manage::Cli;
#[cfg(all(
    feature = "config",
    feature = "manage",
    feature = "sqlite",
    feature = "tenancy"
))]
use rustango::server::Builder;
#[cfg(all(
    feature = "config",
    feature = "manage",
    feature = "sqlite",
    feature = "tenancy"
))]
use rustango::sql::sqlx::Sqlite;
#[cfg(all(feature = "config", feature = "manage", feature = "sqlite"))]
use rustango::sql::Pool;
use std::collections::HashMap;
#[cfg(all(feature = "config", feature = "manage", feature = "sqlite"))]
use std::convert::Infallible;
#[cfg(feature = "jobs")]
use std::sync::atomic;
#[cfg(feature = "jobs")]
use std::sync::atomic::AtomicUsize;
use std::sync::{Mutex, MutexGuard, PoisonError};
#[cfg(all(feature = "config", feature = "manage", feature = "sqlite"))]
use tokio::runtime::Runtime;

use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static GLOBAL: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Allocations `f` makes, and its result.
fn allocs<R>(f: impl FnOnce() -> R) -> (usize, R) {
    let region = Region::new(GLOBAL);
    let out = f();
    let stats = region.change();
    (stats.allocations + stats.reallocations, out)
}

/// Locale, key, params and the expected text.
type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], &'a str);

#[test]
fn translate_allocates_only_its_result() {
    use rustango::i18n::{Locale, Translator};
    let _serial = serial();
    let en = HashMap::from([
        ("hello".to_owned(), "Hello".to_owned()),
        ("greet".to_owned(), "Hi, {name}!".to_owned()),
    ]);
    let fr = HashMap::from([("hello".to_owned(), "Bonjour".to_owned())]);
    let t = Translator::new(Locale::new("en"))
        .add_locale(Locale::new("en"), en)
        .add_locale(Locale::new("fr"), fr);
    let cases: [Case; 5] = [
        ("en", "hello", &[], "Hello"),
        ("fr", "hello", &[], "Bonjour"),
        ("fr-ca", "hello", &[], "Bonjour"),
        ("en", "greet", &[("name", "Ann")], "Hi, Ann!"),
        ("de", "missing", &[], "missing"),
    ];
    for (locale, key, params, want) in cases {
        let (n, got) = allocs(|| t.translate(locale, key, params));
        assert_eq!(got, want);
        assert_eq!(n, 1, "translate({locale}, {key}) allocated {n} times");
    }
}

#[cfg(feature = "template_views")]
#[test]
fn dictsort_copies_only_the_list() {
    let _serial = serial();
    let list = serde_json::Value::Array(
        (0..200)
            .map(|i| serde_json::json!({ "name": format!("n{:03}", (i * 7919) % 200) }))
            .collect(),
    );
    let args = HashMap::from([("key".to_owned(), serde_json::json!("name"))]);
    let (copy, _) = allocs(|| list.clone());
    for name in ["dictsort", "dictsortreversed"] {
        let filter = rustango::templates::default_filters::FILTERS
            .iter()
            .find_map(|&(n, f)| (n == name).then_some(f))
            .unwrap();
        let (n, _) = allocs(|| filter(&list, &args).unwrap());
        // One more for the sort's merge buffer.
        assert!(
            n <= copy + 1,
            "{name}: {n} allocations, the list copy is {copy}"
        );
    }
}

#[cfg(any(feature = "sessions", feature = "jwt", feature = "tenancy"))]
/// A typed read deserializes in place, no copy of the stored value first.
fn typed_read_costs_one_decode(
    get: impl FnOnce() -> Option<Vec<String>>,
    stored: &serde_json::Value,
) {
    use serde::Deserialize as _;
    let _serial = serial();
    let (decoding, _) = allocs(|| Vec::<String>::deserialize(stored).unwrap());
    let (reading, got) = allocs(get);
    assert_eq!(got.as_deref().map(<[String]>::len), Some(8));
    assert_eq!(
        reading, decoding,
        "a read made {reading} allocations, decoding alone {decoding}"
    );
}

#[cfg(any(feature = "sessions", feature = "jwt", feature = "tenancy"))]
fn tags() -> serde_json::Value {
    serde_json::json!(vec!["tag"; 8])
}

#[cfg(feature = "sessions")]
#[test]
fn session_get_decodes_in_place() {
    let mut s = rustango::auth::session_store::Session::new();
    s.set("tags", tags());
    typed_read_costs_one_decode(|| s.get("tags"), &tags());
}

#[cfg(feature = "jwt")]
#[test]
fn jwt_claim_get_decodes_in_place() {
    let mut c = rustango::auth::jwt::Claims::empty();
    c.set("tags", tags());
    typed_read_costs_one_decode(|| c.get("tags"), &tags());
}

#[cfg(feature = "tenancy")]
#[test]
fn jwt_custom_claim_decodes_in_place() {
    let c = rustango::tenancy::jwt_lifecycle::JwtClaims::__new(
        1,
        0,
        0,
        String::new(),
        rustango::tenancy::jwt_lifecycle::TokenType::Access,
        serde_json::Map::from_iter([("tags".to_owned(), tags())]),
    );
    typed_read_costs_one_decode(|| c.get_custom("tags"), &tags());
}

/// Allocations and bytes of one `call`, after a warm-up. The counter also sees
/// the pool's background work, which only adds, so the cheapest run is the cost.
#[cfg(any(
    feature = "_http_layers",
    all(feature = "manage", feature = "config", feature = "sqlite")
))]
fn cheapest<R>(call: impl Fn() -> R) -> (usize, usize) {
    drop(call());
    (0..10)
        .map(|_| {
            let region = Region::new(GLOBAL);
            drop(call());
            let s = region.change();
            (s.allocations + s.reallocations, s.bytes_allocated)
        })
        .min()
        .unwrap()
}

/// Allocations of one request through `app`, after a warm-up one.
#[cfg(feature = "_http_layers")]
fn request_allocs(app: axum::Router) -> usize {
    use tower::ServiceExt as _;
    let app = app.with_state::<()>(());
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let call = || {
        let req = axum::http::Request::builder()
            .uri("/")
            .body(axum::body::Body::empty())
            .unwrap();
        rt.block_on(app.clone().oneshot(req)).unwrap()
    };
    cheapest(call).0
}

/// With no subscriber listening, the request span adds no allocation.
#[cfg(feature = "_http_layers")]
#[test]
fn a_disabled_request_span_allocates_nothing() {
    use axum::routing::get;
    let _serial = serial();
    let app = || axum::Router::new().route("/", get(|| async { "ok" }));
    // Every `Router::layer` costs axum a boxed clone and a boxed future.
    let bare = request_allocs(app().layer(tower::layer::util::Identity::new()));
    let traced =
        request_allocs(app().layer(rustango::middleware::tracing_layer::TracingLayer::new()));
    assert_eq!(
        traced,
        bare,
        "the span layer allocated {} times",
        traced - bare
    );
}

/// The access log costs its tenant slot and no boxed future or service clone.
#[cfg(feature = "_http_layers")]
#[test]
fn the_access_log_allocates_only_its_tenant_slot() {
    use axum::routing::get;
    use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt as _};
    let _serial = serial();
    let app = || axum::Router::new().route("/", get(|| async { "ok" }));
    let bare = request_allocs(app().layer(tower::layer::util::Identity::new()));
    let logged = request_allocs(app().access_log(AccessLogLayer::default()));
    assert_eq!(
        logged,
        bare + 1,
        "the access log allocated {logged} vs {bare}"
    );
}

#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
trait ServedApp:
    tower::Service<Request, Response = axum::response::Response, Error = Infallible> + Clone
{
}

#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
impl<S> ServedApp for S where
    S: tower::Service<Request, Response = axum::response::Response, Error = Infallible> + Clone
{
}

/// Allocations and bytes of one `GET {uri}` with `headers` through `app`, after a warm-up.
#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
fn request_cost(
    app: &impl ServedApp,
    rt: &Runtime,
    uri: &str,
    headers: &[(&str, &str)],
) -> (usize, usize) {
    use tower::ServiceExt as _;
    let call = || {
        let mut req = axum::http::Request::builder().uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = rt
            .block_on(
                app.clone()
                    .oneshot(req.body(axum::body::Body::empty()).unwrap()),
            )
            .unwrap();
        assert_eq!(res.status(), 200);
        res
    };
    cheapest(call)
}

#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
fn plaintext_routes() -> axum::Router {
    axum::Router::new().route("/plaintext", routing::get(|| async { "Hello, World!" }))
}

/// The served `Cli` router for `settings`, and the cost of a bare router.
#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
fn cli_and_bare(rt: &Runtime, cli: Cli) -> (impl ServedApp, (usize, usize)) {
    let pool = rt.block_on(Pool::connect("sqlite::memory:")).unwrap();
    let served = cli.api(plaintext_routes()).__served_app(pool).unwrap();
    let bare = request_cost(
        &plaintext_routes(),
        rt,
        "/plaintext",
        &[("host", "localhost")],
    );
    (served, bare)
}

#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
fn current_thread() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// The `Cli` stack with the Host check, the HTTPS redirect (passed: the
/// trusted proxy says https) and the real-IP layer in the path.
#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
#[test]
fn the_cli_stack_with_gates_allocation_budget() {
    let _serial = serial();
    let rt = current_thread();
    let mut s = Settings::default();
    s.security.allowed_hosts = vec!["localhost".into()];
    s.security.secure_ssl_redirect = Some(true);
    s.security.secure_proxy_ssl_header = vec!["x-forwarded-proto".into(), "https".into()];
    let cli = Cli::new()
        .with_settings(&s)
        .with_trusted_proxies(["127.0.0.1/32"])
        .unwrap();
    let (served, (bare, bare_bytes)) = cli_and_bare(&rt, cli);
    let headers = [
        ("host", "localhost"),
        ("x-forwarded-proto", "https"),
        ("x-forwarded-for", "203.0.113.7"),
    ];
    let (stack, stack_bytes) = request_cost(&served, &rt, "/plaintext", &headers);
    let (extra, extra_bytes) = (stack - bare, stack_bytes - bare_bytes);
    assert!(
        extra <= 25,
        "the Cli stack with gates allocated {extra} times ({extra_bytes} bytes) per request"
    );
}

/// The default error pages add no allocation to a request that succeeds,
/// a page load included.
#[cfg(all(
    feature = "manage",
    feature = "config",
    feature = "sqlite",
    feature = "template_views"
))]
#[test]
fn the_default_error_pages_cost_a_success_nothing() {
    let _serial = serial();
    let rt = current_thread();
    let s = Settings::default();
    let cli = || Cli::new().with_settings(&s);
    let (on, _) = cli_and_bare(&rt, cli());
    let (off, _) = cli_and_bare(&rt, cli().error_pages(None));
    for accept in ["*/*", "text/html"] {
        let headers = [("host", "localhost"), ("accept", accept)];
        let (with, _) = request_cost(&on, &rt, "/plaintext", &headers);
        let (without, _) = request_cost(&off, &rt, "/plaintext", &headers);
        assert_eq!(with, without, "accept: {accept}");
    }
}

/// The `Cli` stack with every `[server]`/`[security]` layer and error pages on.
#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
#[test]
fn the_cli_stack_with_settings_allocation_budget() {
    let _serial = serial();
    let rt = current_thread();
    let mut s = Settings::default();
    s.security.allowed_hosts = vec!["localhost".into()];
    s.security.cors_allowed_origins = vec!["https://app.example".into()];
    s.server.request_timeout_secs = Some(30);
    s.server.max_body_bytes = Some(1 << 20);
    s.errors.enabled = Some(true);
    let cli = Cli::new().with_settings(&s);
    let (served, (bare, bare_bytes)) = cli_and_bare(&rt, cli);
    let headers = [("host", "localhost"), ("origin", "https://app.example")];
    let (stack, stack_bytes) = request_cost(&served, &rt, "/plaintext", &headers);
    let (extra, extra_bytes) = (stack - bare, stack_bytes - bare_bytes);
    assert!(
        extra <= 24,
        "the Cli stack with settings allocated {extra} times ({extra_bytes} bytes) per request"
    );
}

/// The tenancy stack on the apex `/health`, with headers, Host check and limits on.
#[cfg(all(
    feature = "tenancy",
    feature = "admin",
    feature = "config",
    feature = "manage",
    feature = "sqlite"
))]
#[test]
fn the_tenancy_stack_allocation_budget() {
    use rustango::middleware::body_limit::BodyLimitLayer;
    use rustango::middleware::host_validation::AllowedHostsLayer;
    use rustango::middleware::request_timeout::RequestTimeoutLayer;
    use rustango::middleware::security_headers::SecurityHeadersLayer;
    let _serial = serial();
    let rt = current_thread();
    let tmp = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let app = rt.block_on(async {
        let pool = rustango::sql::SqlitePool::connect(&url).await.unwrap();
        Builder::<Sqlite>::from_pool(pool, url, "localhost")
            .api(plaintext_routes())
            .with_health()
            .observability(None)
            .security_headers(SecurityHeadersLayer::strict())
            .allowed_hosts(AllowedHostsLayer::new(["localhost"]))
            .body_limit(BodyLimitLayer::new(1 << 20))
            .request_timeout(RequestTimeoutLayer::new(std::time::Duration::from_secs(30)))
            .into_router()
            .await
            .unwrap()
    });
    let (cost, bytes) = request_cost(&app, &rt, "/health", &[("host", "localhost")]);
    assert!(
        cost <= 145,
        "a tenancy apex request allocated {cost} times ({bytes} bytes)"
    );
}

/// A cached tenant pool costs a request a few KB: the paths that build one
/// are boxed, not part of the extractor's future.
#[cfg(all(
    feature = "tenancy",
    feature = "manage",
    feature = "config",
    feature = "sqlite"
))]
#[test]
fn a_cached_tenant_pool_is_cheap_to_extract() {
    use rustango::core::tenant::{BackendKind, Org};
    let _serial = serial();
    let rt = current_thread();
    let tmp = tempfile::tempdir().unwrap();
    let url = |name: &str| format!("sqlite://{}?mode=rwc", tmp.path().join(name).display());
    let routes = plaintext_routes().route(
        "/tenant",
        routing::get(|t: rustango::tenancy::extractors::TenantScope| async move {
            assert_eq!(t.org.slug, "acme");
            "Hello, World!"
        }),
    );
    let app = rt.block_on(async {
        let registry = Pool::connect_sqlite(&url("reg.db")).await.unwrap();
        let pool = Pool::from(registry.clone());
        rustango::testkit::create_tables_for::<Org>(&pool)
            .await
            .unwrap();
        // A tenant pool never creates its file.
        std::fs::File::create(tmp.path().join("acme.db")).unwrap();
        let mut org = Org::new("acme");
        org.display_name = "Acme".into();
        org.backend_kind = BackendKind::Sqlite;
        org.database_url = Some(url("acme.db"));
        org.host_pattern = Some("acme.localhost".into());
        org.insert(&pool).await.unwrap();
        Builder::<Sqlite>::from_pool(registry, url("reg.db"), "localhost")
            .api(routes)
            .into_router()
            .await
            .unwrap()
    });
    let host = [("host", "acme.localhost")];
    let (_, plain) = request_cost(&app, &rt, "/plaintext", &host);
    let (_, tenant) = request_cost(&app, &rt, "/tenant", &host);
    let extra = tenant - plain;
    assert!(
        extra <= 16 * 1024,
        "the tenant extractor allocated {extra} bytes per request"
    );
}

/// Allocations and bytes of one `GET /plaintext` through `app`, after a warm-up.
#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
fn plaintext_cost(app: impl ServedApp, rt: &Runtime) -> (usize, usize) {
    use tower::ServiceExt as _;
    let call = || {
        let req = axum::http::Request::builder()
            .uri("/plaintext")
            .header("host", "localhost")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = rt.block_on(app.clone().oneshot(req)).unwrap();
        assert_eq!(res.status(), 200);
        res
    };
    cheapest(call)
}

/// The `Cli` middleware stack's per-request cost over a bare router: its
/// layers share two `Router::layer` calls, and none boxes per request.
#[cfg(all(feature = "manage", feature = "config", feature = "sqlite"))]
#[test]
fn the_cli_stack_allocation_budget() {
    use axum::routing::get;
    let _serial = serial();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let routes = || axum::Router::new().route("/plaintext", get(|| async { "Hello, World!" }));
    let pool = rt.block_on(Pool::connect("sqlite::memory:")).unwrap();
    let served = Cli::new()
        .with_settings(&Settings::default())
        .api(routes())
        .__served_app(pool)
        .unwrap();
    let (bare, bare_bytes) = plaintext_cost(routes(), &rt);
    let (stack, stack_bytes) = plaintext_cost(served, &rt);
    let (extra, extra_bytes) = (stack - bare, stack_bytes - bare_bytes);
    // 16 today; 85 when each layer had its own `Router::layer` or `from_fn`.
    assert!(
        extra <= 18,
        "the Cli stack allocated {extra} times ({extra_bytes} bytes) per request"
    );
}

/// Without an observer a job is queued and run with the allocations it had
/// before there were any (measured then: the numbers here).
#[cfg(feature = "jobs")]
#[test]
fn a_job_without_an_observer_allocation_budget() {
    use rustango::jobs::{
        InMemoryJobQueue, Job, JobError, JobQueue as _, JobRegistry as _, JobSink as _,
    };
    static RAN: AtomicUsize = AtomicUsize::new(0);
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Small;
    impl Job for Small {
        const NAME: &'static str = "small";
        async fn run(&self) -> Result<(), JobError> {
            RAN.fetch_add(1, atomic::Ordering::SeqCst);
            Ok(())
        }
    }
    let _serial = serial();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let queue = InMemoryJobQueue::with_workers(1);
    rt.block_on(async {
        queue.register::<Small>().await;
        queue.start().await;
    });
    let job = || {
        rt.block_on(async {
            queue.dispatch(&Small).await.unwrap();
            let before = RAN.load(atomic::Ordering::SeqCst);
            while RAN.load(atomic::Ordering::SeqCst) == before {
                tokio::task::yield_now().await;
            }
        });
    };
    (0..64).for_each(|_| job());
    let (n, ()) = allocs(|| (0..64).for_each(|_| job()));
    assert!(n <= JOB_ALLOCS * 64, "{n} allocations for 64 jobs");
}

/// Per job, queued and run on the in-memory queue.
#[cfg(feature = "jobs")]
const JOB_ALLOCS: usize = 4;
