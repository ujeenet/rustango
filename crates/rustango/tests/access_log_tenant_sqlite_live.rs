#![cfg(all(feature = "sqlite", feature = "tenancy", feature = "testkit"))]
//! Backing test for `docs/logging.md` — the access-log and tenant sections.
//!
//! A log line says *which* tenant the request was for — issue #1463.
//!
//! Tenant identity is an axum extractor, so it lives in the request and
//! dies with it. Every access-log line named the method, path, status
//! and IP, and no line in the framework named the tenant: investigating
//! "tenant A saw tenant B's data" meant grepping logs that could not
//! distinguish the two.
//!
//! `tenant_log` holds a slot open across the handler that the resolver
//! fills, so the middleware outside can read back what was resolved
//! inside. These tests drive a real router through a real registry —
//! the assertion is on the rendered log line, not on the plumbing.

use std::sync::Arc;

use axum::body::Body;
use axum::routing::get;
use axum::Router;
use http::request::Parts;
use http::Request;
use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt, TenantField};
use rustango::sql::Pool;
use rustango::tenancy::{ChainResolver, OrgResolver};
use rustango::testkit::CaptureWriter;
use tower::ServiceExt;

/// The host cache and the registry breaker are process-global, so these
/// tests cannot run unserialised — a neighbour's `reset_org_cache()`
/// lands between this test's seed and its resolve.
fn lock() -> &'static tokio::sync::Mutex<()> {
    static M: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn registry() -> (Pool, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("reg.db").display());
    let pool = Pool::connect(&url).await.expect("sqlite");
    rustango::testkit::migrate_framework(&pool)
        .await
        .expect("framework tables");
    rustango::testkit::reset_org_cache();
    rustango::testkit::reset_registry_breaker();
    let mut org = rustango::testkit::org_with(|o| {
        o.id = rustango::sql::Auto::Unset;
        o.slug = "acme".into();
        o.display_name = "Acme".into();
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = Some("sqlite::memory:".into());
        o.host_pattern = Some("acme.app.test".into());
    });
    org.insert(&pool).await.expect("insert org");
    (pool, dir)
}

fn parts_for_host(host: &str) -> Parts {
    Request::builder()
        .uri("/")
        .header("host", host)
        .body(())
        .expect("request")
        .into_parts()
        .0
}

/// A router whose handler resolves the tenant, which is what the
/// `Tenant` extractor does on a real request. No logging of its own —
/// the span test asserts on span output and must not be able to read
/// the access log's field by accident.
fn resolving_router(pool: Pool) -> Router {
    let pool = Arc::new(pool);
    Router::new().route(
        "/",
        get(move |req: Request<Body>| {
            let pool = Arc::clone(&pool);
            async move {
                let (parts, _) = req.into_parts();
                let _ = ChainResolver::standard("app.test")
                    .resolve(&parts, &pool)
                    .await;
                "ok"
            }
        }),
    )
}

fn app(pool: Pool, layer: AccessLogLayer) -> Router {
    resolving_router(pool).access_log(layer)
}

/// Drive one request and return what the subscriber wrote.
async fn log_line_for(host: &str, layer: AccessLogLayer) -> String {
    let (pool, _dir) = registry().await;
    let buf = CaptureWriter::default();
    let writer = buf.clone();
    // `with_ansi(false)`: enabling the `ansi` feature (#1480) made
    // `fmt` colour by default, and escape codes land *between* the
    // characters a substring assertion looks for — `tenant=acme`
    // becomes `\x1b[3mtenant\x1b[0m\x1b[2m=\x1b[0macme`. A test that
    // reads rendered output must ask for plain text.
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::INFO)
        .with_target(true)
        .finish();
    // Thread-local default; `#[tokio::test]` is a current-thread runtime,
    // so the whole request is polled on this thread.
    let _guard = tracing::subscriber::set_default(subscriber);

    let res = app(pool, layer)
        .oneshot(
            Request::builder()
                .uri("/")
                .header("host", host)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(res.status(), 200);

    buf.contents()
}

/// The funnel: every request path resolves through `ChainResolver`, so
/// recording there is what makes the identity available downstream.
#[tokio::test]
async fn the_resolver_publishes_the_tenant_to_the_log_context() {
    let _g = lock().lock().await;
    let (pool, _dir) = registry().await;

    let seen = rustango::middleware::tenant_log::scope(async {
        let org = ChainResolver::standard("app.test")
            .resolve(&parts_for_host("acme.app.test"), &pool)
            .await
            .expect("resolve");
        assert!(org.is_some(), "the seeded host must resolve");
        rustango::middleware::tenant_log::current()
    })
    .await;

    let seen = seen.expect("the resolver must publish the tenant it found");
    assert_eq!(seen.slug, "acme");
    assert!(seen.id.is_some(), "a persisted org carries its id");
}

/// The headline. Without the scope held open across the handler this
/// reads `tenant=-`: the resolver runs below the middleware, so there
/// is nothing for the log line to read unless the slot outlives it.
#[tokio::test]
async fn an_access_log_line_names_the_tenant() {
    let _g = lock().lock().await;
    let out = log_line_for("acme.app.test", AccessLogLayer::default()).await;
    assert!(
        out.contains("tenant=acme"),
        "expected the resolved tenant on the access-log line, got:\n{out}"
    );
    assert!(
        out.contains("rustango::access_log"),
        "expected the access_log target, got:\n{out}"
    );
}

/// An apex request legitimately has no tenant. It must be visibly
/// distinct from one whose identity went missing.
#[tokio::test]
async fn an_unresolved_request_logs_a_dash() {
    let _g = lock().lock().await;
    let out = log_line_for("app.test", AccessLogLayer::default()).await;
    assert!(
        out.contains("tenant=-"),
        "an apex request must log `tenant=-`, not a blank field, got:\n{out}"
    );
}

/// The slug is operator-chosen and often the customer's name; a
/// deployment shipping logs off-site can label by id instead.
#[tokio::test]
async fn tenant_field_id_logs_the_org_id_instead_of_the_slug() {
    let _g = lock().lock().await;
    let out = log_line_for(
        "acme.app.test",
        AccessLogLayer::default().tenant_field(TenantField::Id),
    )
    .await;
    assert!(
        !out.contains("tenant=acme"),
        "the slug must not appear when labelling by id, got:\n{out}"
    );
    assert!(
        out.contains("tenant=1"),
        "expected the org id on the line, got:\n{out}"
    );
}

/// The other half of the design: with `TracingLayer` installed the
/// tenant lands on the request span, so every event emitted after
/// resolution — the ORM's included — carries it in span context
/// without any subsystem knowing what a tenant is.
#[cfg(feature = "admin")]
#[tokio::test]
async fn the_request_span_carries_the_tenant() {
    use rustango::middleware::tracing_layer::TracingLayer;
    use tower::ServiceBuilder;

    let _g = lock().lock().await;
    let (pool, _dir) = registry().await;
    let buf = CaptureWriter::default();
    let writer = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::INFO)
        // Print the span on close, when every recorded field is set.
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let svc = ServiceBuilder::new()
        .layer(TracingLayer::new())
        .service(resolving_router(pool));
    let res = svc
        .oneshot(
            Request::builder()
                .uri("/")
                .header("host", "acme.app.test")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(res.status(), 200);

    // sqlx's SQLite worker thread holds a clone of the request span and
    // drops it after replying, so the span can close after the response.
    let mut out = buf.contents();
    for _ in 0..500 {
        if out.contains("http.request{") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        out = buf.contents();
    }
    assert!(
        out.contains("http.request{"),
        "expected the request span in the output, got:\n{out}"
    );
    assert!(
        out.contains("tenant=\"acme\""),
        "expected the tenant recorded on the http.request span, got:\n{out}"
    );
}

#[tokio::test]
async fn tenant_field_off_never_labels() {
    let _g = lock().lock().await;
    let out = log_line_for(
        "acme.app.test",
        AccessLogLayer::default().tenant_field(TenantField::Off),
    )
    .await;
    assert!(
        out.contains("tenant=-"),
        "`Off` must not label even a resolved tenant, got:\n{out}"
    );
}

/// #1745 — behind `Builder::real_ip` the access log names the client
/// the trusted proxy forwarded, not the proxy. The builder mounts the
/// log on the outermost router, so a `RealIpLayer` on the api router
/// would run too late. Tenant host: the console logs on its own too.
#[cfg(feature = "admin")]
#[tokio::test]
async fn the_builder_access_log_names_the_client_behind_a_trusted_proxy() {
    use rustango::middleware::real_ip::RealIpLayer;
    use rustango::sql::sqlx;
    let _g = lock().lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("reg.db").display());
    let pool = rustango::sql::SqlitePool::connect(&url)
        .await
        .expect("connect");
    let api = Router::new().route("/app", get(|| async { "ok" }));
    let app = rustango::server::Builder::<sqlx::Sqlite>::from_pool(pool, url, "localhost")
        .api(api)
        .observability(Some(AccessLogLayer::default().use_real_ip(true)))
        .real_ip(
            RealIpLayer::default()
                .trust_proxies(["10.0.0.1"])
                .expect("cidr"),
        )
        .into_router()
        .await
        .expect("assemble");

    let buf = CaptureWriter::default();
    let writer = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let mut req = Request::builder()
        .uri("/app")
        .header("host", "acme.localhost")
        .header("x-forwarded-for", "203.0.113.7")
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(axum::extract::ConnectInfo(
        "10.0.0.1:4000".parse::<std::net::SocketAddr>().unwrap(),
    ));
    app.oneshot(req).await.expect("response");

    let out = buf.contents();
    let line = out
        .lines()
        .find(|l| l.contains("rustango::access_log"))
        .unwrap_or_else(|| panic!("no access-log line:\n{out}"));
    assert!(
        line.contains("client.address=203.0.113.7"),
        "expected the forwarded client, got:\n{line}"
    );
}

/// Two routes that panic with a secret in the path; the nested one has a
/// guard of its own, as an app may mount.
#[cfg(feature = "config")]
fn panicking_routes() -> Router {
    async fn boom() -> &'static str {
        panic!("boom")
    }
    let nested = Router::new().route("/t/{token}", get(boom));
    Router::new()
        .route("/t/{token}", get(boom))
        .nest("/own", rustango::server::catch_panics(nested))
}

/// Settings that hide the token of both routes, with the access log off.
#[cfg(feature = "config")]
fn hiding_settings() -> rustango::config::Settings {
    let mut s = rustango::config::Settings::default();
    s.audit.redact_paths = vec!["/t/{token}".into(), "/own/t/{token}".into()];
    s.logging.access_log = Some(false);
    s
}

/// Both panic lines of `app` hide the token, and nothing else shows it.
#[cfg(feature = "config")]
async fn assert_panic_lines_hide_the_token(app: Router, host: &str) {
    let buf = CaptureWriter::default();
    let writer = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for uri in ["/t/abc123secret", "/own/t/abc123secret"] {
        let req = Request::builder()
            .uri(uri)
            .header("host", host)
            .body(Body::empty())
            .expect("request");
        let resp = app.clone().oneshot(req).await.expect("response");
        assert_eq!(resp.status(), 500, "{uri}");
    }
    let out = buf.contents();
    let lines: Vec<&str> = out
        .lines()
        .filter(|l| l.contains("handler panicked"))
        .collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].contains(" path=/t/[redacted]"), "{out}");
    assert!(lines[1].contains(" path=/own/t/[redacted]"), "{out}");
    assert!(!out.contains("abc123secret"), "the token leaked:\n{out}");
}

/// `[audit] redact_paths` hides the path of a panic in a `Cli` app.
#[cfg(all(feature = "manage", feature = "config"))]
#[tokio::test]
async fn a_cli_panic_line_hides_the_path_secret() {
    let _g = lock().lock().await;
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite");
    let app = rustango::manage::Cli::new()
        .with_settings(&hiding_settings())
        .api(panicking_routes())
        .__served_router(pool)
        .expect("assemble");
    assert_panic_lines_hide_the_token(app, "localhost").await;
}

/// The same in a hand-built `server::Builder`.
#[cfg(all(feature = "admin", feature = "config"))]
#[tokio::test]
async fn a_builder_panic_line_hides_the_path_secret() {
    use rustango::sql::sqlx;
    let _g = lock().lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("reg.db").display());
    let pool = rustango::sql::SqlitePool::connect(&url)
        .await
        .expect("connect");
    let app = rustango::server::Builder::<sqlx::Sqlite>::from_pool(pool, url, "localhost")
        .api(panicking_routes())
        .observability(None)
        .span_redact_paths(hiding_settings().audit.redact_paths)
        .into_router()
        .await
        .expect("assemble");
    assert_panic_lines_hide_the_token(app, "acme.localhost").await;
}
