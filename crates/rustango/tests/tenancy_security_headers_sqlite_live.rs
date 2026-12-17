#![cfg(all(feature = "sqlite", feature = "tenancy", feature = "admin"))]
//! #1699, #1700 — `server::Builder`'s security headers, Host allowlist
//! and HTTPS redirect reach both branches of the Host dispatch: the
//! operator console and the tenant side (app routes, login, admin),
//! which the api-router layers never covered.
//!
//! The registry is not migrated, so tenant-host requests error (500):
//! any response from that branch is enough, because the layer wraps it.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use rustango::middleware::security_headers::SecurityHeadersLayer;
use rustango::sql::sqlx;
use tower::ServiceExt;

type Builder = rustango::server::Builder<sqlx::Sqlite>;

async fn build(f: impl FnOnce(Builder) -> Builder) -> (axum::Router, tempfile::TempDir) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pool = rustango::sql::SqlitePool::connect(&url)
        .await
        .expect("connect");
    // An api route with no layer of its own, so a layer moved onto the
    // admin routes alone would miss it.
    let api = axum::Router::new()
        .route("/app", get(|| async { "ok" }))
        .route(
            "/boom",
            get(|| async {
                if std::hint::black_box(true) {
                    panic!("boom");
                }
                "unreachable"
            }),
        );
    let b = Builder::from_pool(pool, url, "localhost").api(api);
    (f(b).into_router().await.expect("assemble"), tmp)
}

async fn app(headers: bool) -> (axum::Router, tempfile::TempDir) {
    build(|b| {
        if headers {
            b.security_headers(SecurityHeadersLayer::strict())
        } else {
            b
        }
    })
    .await
}

async fn status(app: &axum::Router, host: &str, uri: &str) -> StatusCode {
    let req = Request::builder()
        .uri(uri)
        .header("host", host)
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

async fn xfo(app: &axum::Router, host: &str, uri: &str) -> Option<String> {
    let req = Request::builder()
        .uri(uri)
        .header("host", host)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    resp.headers()
        .get("x-frame-options")
        .map(|v| v.to_str().unwrap().to_owned())
}

#[tokio::test]
async fn both_branches_carry_the_configured_headers() {
    let (app, _tmp) = app(true).await;
    for (host, uri) in [
        ("localhost", "/login"),
        ("acme.localhost", "/login"),
        ("acme.localhost", "/app"),
    ] {
        assert_eq!(
            xfo(&app, host, uri).await.as_deref(),
            Some("DENY"),
            "{host}{uri} must carry the headers"
        );
    }
}

#[tokio::test]
async fn nothing_is_added_without_the_setter() {
    let (app, _tmp) = app(false).await;
    assert_eq!(xfo(&app, "acme.localhost", "/login").await, None);
}

/// #1700 — an allowlist without the apex refuses the operator console
/// too, so the layer cannot sit on the tenant branch alone.
#[tokio::test]
async fn the_host_allowlist_covers_the_console() {
    use rustango::middleware::host_validation::AllowedHostsLayer;
    let (app, _tmp) = build(|b| b.allowed_hosts(AllowedHostsLayer::new(["acme.localhost"]))).await;
    assert_eq!(
        status(&app, "localhost", "/login").await,
        StatusCode::BAD_REQUEST
    );
    assert_ne!(
        status(&app, "acme.localhost", "/login").await,
        StatusCode::BAD_REQUEST
    );
}

/// #1700 — a disallowed Host is refused on the tenant login and admin,
/// not only on the api routes.
#[tokio::test]
async fn the_host_allowlist_covers_both_branches() {
    use rustango::middleware::host_validation::AllowedHostsLayer;
    let (app, _tmp) =
        build(|b| b.allowed_hosts(AllowedHostsLayer::new(["localhost", ".localhost"]))).await;
    for uri in ["/login", "/app"] {
        assert_eq!(
            status(&app, "evil.example", uri).await,
            StatusCode::BAD_REQUEST
        );
    }
    assert_ne!(
        status(&app, "localhost", "/login").await,
        StatusCode::BAD_REQUEST
    );
    assert_ne!(
        status(&app, "acme.localhost", "/login").await,
        StatusCode::BAD_REQUEST
    );
}

/// #1700 — plain HTTP is redirected on both branches.
#[tokio::test]
async fn the_https_redirect_covers_both_branches() {
    use rustango::middleware::ssl_redirect::SslRedirectLayer;
    let (app, _tmp) = build(|b| b.ssl_redirect(SslRedirectLayer::new())).await;
    for (host, uri) in [
        ("localhost", "/login"),
        ("acme.localhost", "/login"),
        ("acme.localhost", "/app"),
    ] {
        assert_eq!(
            status(&app, host, uri).await,
            StatusCode::MOVED_PERMANENTLY,
            "{host}{uri} must redirect"
        );
    }
}

/// #1541 — a panicking api route's 500 carries the security headers.
#[tokio::test]
async fn a_panic_500_carries_the_headers() {
    let (app, _tmp) = app(true).await;
    let req = Request::builder()
        .uri("/boom")
        .header("host", "acme.localhost")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(resp.headers()["x-frame-options"], "DENY");
    assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
}

/// #2105 — with observability and headers off, a panic is still an opaque 500.
#[tokio::test]
async fn a_panic_is_a_500_without_observability() {
    let (app, _tmp) = app(false).await;
    let req = Request::builder()
        .uri("/boom")
        .header("host", "acme.localhost")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
    // In the builder's error format.
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"], "internal_error");
    assert_eq!(v["message"], "internal server error");
}

/// #1703 — under a strict nonce CSP the console login nonces its tags,
/// and the header's placeholder is filled with that same nonce.
#[tokio::test]
async fn the_console_login_passes_a_strict_csp() {
    use rustango::middleware::csp_nonce::CSP_NONCE_PLACEHOLDER;
    let csp = format!(
        "default-src 'self'; script-src {CSP_NONCE_PLACEHOLDER}; style-src {CSP_NONCE_PLACEHOLDER}"
    );
    let (app, _tmp) = build(|b| b.security_headers(SecurityHeadersLayer::strict().csp(csp))).await;
    let req = Request::builder()
        .uri("/login")
        .header("host", "localhost")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    rustango::testkit::assert_strict_csp_page(resp, "console /login").await;
}

/// `with_health` answers `/health` and `/ready` on the apex too, not only on tenant hosts.
#[tokio::test]
async fn health_is_served_on_both_branches() {
    let (app, _tmp) = build(Builder::with_health).await;
    for host in ["localhost", "acme.localhost"] {
        for uri in ["/health", "/ready"] {
            assert_eq!(status(&app, host, uri).await, StatusCode::OK, "{host}{uri}");
        }
    }
}

async fn post_status(app: &axum::Router, host: &str, uri: &str, len: usize) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", host)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("content-length", len.to_string())
        .body(Body::from(vec![b'a'; len]))
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

/// `[server] max_body_bytes` reaches the operator console and the tenant
/// admin, not only the api router.
#[tokio::test]
async fn the_body_limit_covers_the_console_and_tenant_admin() {
    use rustango::middleware::body_limit::BodyLimitLayer;
    let (app, _tmp) = build(|b| b.body_limit(BodyLimitLayer::new(64))).await;
    for (host, uri) in [("localhost", "/login"), ("acme.localhost", "/login")] {
        assert_eq!(
            post_status(&app, host, uri, 1000).await,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{host}{uri} must carry the cap"
        );
    }
}

/// A raised cap lets the console read a form over axum's 2 MiB default.
#[tokio::test]
async fn a_raised_body_limit_reaches_the_console_form() {
    use rustango::middleware::body_limit::BodyLimitLayer;
    let (app, _tmp) = build(|b| b.body_limit(BodyLimitLayer::new(8 << 20))).await;
    assert_ne!(
        post_status(&app, "localhost", "/login", 3 << 20).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}
