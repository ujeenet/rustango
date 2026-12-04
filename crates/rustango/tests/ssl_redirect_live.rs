//! Integration test for the HTTP → HTTPS redirect middleware, driven
//! by the `SECURE_SSL_REDIRECT` setting. Mounts the layer on an axum
//! Router, sends requests via tower's oneshot, and asserts:
//!
//! * Plain HTTP request → 301 with `Location: https://...` set.
//! * `X-Forwarded-Proto: https` from proxy → pass-through (200).
//! * Exempt-prefix path → pass-through (200).
//! * Default layer (no proxy header configured) redirects every
//!   non-HTTPS request.

#![cfg(feature = "admin")]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::Router;
use rustango::middleware::ssl_redirect::{SslRedirectLayer, SslRedirectRouterExt};
use tower::ServiceExt;

fn app(layer: SslRedirectLayer) -> Router {
    Router::new()
        .route("/", get(|| async { "secure" }))
        .route("/health", get(|| async { "ok" }))
        .ssl_redirect(layer)
}

fn req(path: &str, host: &str, forwarded_proto: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .uri(path)
        .method("GET")
        .header("Host", host);
    if let Some(p) = forwarded_proto {
        b = b.header("X-Forwarded-Proto", p);
    }
    b.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn plain_http_redirects_to_https() {
    let app = app(SslRedirectLayer::new());
    let resp = app
        .oneshot(req("/api/users?page=2", "example.com", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
    let loc = resp
        .headers()
        .get("location")
        .expect("Location set")
        .to_str()
        .unwrap();
    assert_eq!(loc, "https://example.com/api/users?page=2");
}

/// A Host with userinfo must not steer the redirect elsewhere (#2173).
#[tokio::test]
async fn host_with_userinfo_is_refused_not_redirected() {
    for host in ["good.com:1@evil.com:2", "good.com@evil.com"] {
        let resp = app(SslRedirectLayer::new())
            .oneshot(req("/", host, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{host}");
        assert!(resp.headers().get("location").is_none(), "{host}");
    }
}

/// HTTP/2 has no `Host`; the URI authority is used, and checked too (#2181).
#[tokio::test]
async fn authority_without_host_still_redirects() {
    let no_host = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app(SslRedirectLayer::new())
        .oneshot(no_host("http://example.com:8080/a?b=1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(resp.headers()["location"], "https://example.com:8080/a?b=1");
    let resp = app(SslRedirectLayer::new())
        .oneshot(no_host("http://good.com@evil.com/"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn forwarded_proto_https_passes_through() {
    let app = app(SslRedirectLayer::new().proxy_ssl_header("X-Forwarded-Proto", "https"));
    let resp = app
        .oneshot(req("/", "example.com", Some("https")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn forwarded_proto_http_still_redirects() {
    let app = app(SslRedirectLayer::new().proxy_ssl_header("X-Forwarded-Proto", "https"));
    let resp = app
        .oneshot(req("/", "example.com", Some("http")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
}

#[tokio::test]
async fn exempt_path_bypasses_redirect() {
    let app = app(SslRedirectLayer::new().exempt(["/health"]));
    let resp = app
        .oneshot(req("/health", "example.com", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn exempt_prefix_matches_subpath() {
    let app = app(SslRedirectLayer::new().exempt(["/health"]));
    let resp = app
        .oneshot(req("/health/db", "example.com", None))
        .await
        .unwrap();
    // /health/db doesn't exist as a route → 404 — but the
    // redirect was correctly skipped (otherwise we'd see 301).
    assert_ne!(resp.status(), StatusCode::MOVED_PERMANENTLY);
}

#[tokio::test]
async fn non_exempt_path_redirects_with_query_intact() {
    let app = app(SslRedirectLayer::new().exempt(["/health"]));
    let resp = app
        .oneshot(req("/api/foo?bar=1&baz=2", "example.com", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
    let loc = resp.headers().get("location").unwrap().to_str().unwrap();
    assert_eq!(loc, "https://example.com/api/foo?bar=1&baz=2");
}
