//! The `[mcp]` settings knobs are actually wired into
//! `secure_tenant_router_from_settings` (CORS / enable_sse / rate limit /
//! body cap), not just parsed and ignored.
#![cfg(all(feature = "sqlite", feature = "mcp", feature = "config"))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rustango::config::McpSettings;
use tower::ServiceExt;

#[tokio::test]
async fn allowed_origins_applies_a_cors_layer() {
    let settings = McpSettings::default().with_allowed_origins(vec!["https://app.example".into()]);
    let app = rustango::mcp::secure_tenant_router_from_settings(&settings);
    // A well-known GET needs no TenantContext; assert the CORS layer echoes
    // the allowed origin back.
    let req = Request::builder()
        .method("GET")
        .uri("/.well-known/oauth-authorization-server")
        .header("host", "app.example")
        .header("origin", "https://app.example")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://app.example")
    );
}

#[tokio::test]
async fn cors_layer_absent_when_no_origins_configured() {
    let app = rustango::mcp::secure_tenant_router_from_settings(&McpSettings::default());
    let req = Request::builder()
        .method("GET")
        .uri("/.well-known/oauth-authorization-server")
        .header("host", "app.example")
        .header("origin", "https://app.example")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert!(resp.headers().get("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn enable_sse_false_drops_the_get_stream() {
    let settings = McpSettings::default().with_enable_sse(Some(false));
    let app = rustango::mcp::secure_tenant_router_from_settings(&settings);
    // GET `/` with SSE disabled → only POST is registered → 405 (routing-layer,
    // before any extractor, so no TenantContext needed).
    let req = Request::builder()
        .method("GET")
        .uri("/")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn enable_sse_default_keeps_the_get_route() {
    // Default settings (enable_sse defaults true) → GET `/` routes to the SSE
    // handler. Without auth state it 500s ("not configured") but crucially is
    // NOT 405 — i.e. the route exists.
    let app = rustango::mcp::secure_tenant_router_from_settings(&McpSettings::default());
    let req = Request::builder()
        .method("GET")
        .uri("/")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_ne!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
}

fn well_known() -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri("/.well-known/oauth-authorization-server")
        .header("host", "app.example")
        .body(Body::empty())
        .unwrap()
}

/// `rate_limit_per_minute = 0` means unlimited, not "refuse all".
#[tokio::test]
async fn rate_limit_zero_is_unlimited() {
    let settings = McpSettings::default().with_rate_limit_per_minute(Some(0));
    let app = rustango::mcp::secure_tenant_router_from_settings(&settings);
    for _ in 0..3 {
        let resp = app.clone().oneshot(well_known()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn rate_limit_nonzero_still_limits() {
    let settings = McpSettings::default().with_rate_limit_per_minute(Some(1));
    let app = rustango::mcp::secure_tenant_router_from_settings(&settings);
    let first = app.clone().oneshot(well_known()).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let second = app.oneshot(well_known()).await.unwrap();
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
}

/// A browser must be able to read a refusal and its headers, and its
/// preflights cost none of its requests.
#[tokio::test]
async fn cors_covers_the_refusals() {
    let settings = McpSettings::default()
        .with_allowed_origins(vec!["https://app.example".into()])
        .with_rate_limit_per_minute(Some(1));
    let app = rustango::mcp::secure_tenant_router_from_settings(&settings);
    let from_browser = |mut req: Request<Body>| {
        let origin = "https://app.example".parse().unwrap();
        req.headers_mut().insert("origin", origin);
        app.clone().oneshot(req)
    };
    for _ in 0..3 {
        let preflight = Request::builder()
            .method("OPTIONS")
            .uri("/")
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap();
        let resp = from_browser(preflight).await.unwrap();
        assert_ne!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    let first = from_browser(well_known()).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let refused = from_browser(well_known()).await.unwrap();
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let header = |name| refused.headers().get(name).map(|v| v.to_str().unwrap());
    assert_eq!(
        header("access-control-allow-origin"),
        Some("https://app.example")
    );
    let exposed = header("access-control-expose-headers")
        .expect("exposed")
        .to_lowercase();
    assert!(
        exposed.contains("retry-after") && exposed.contains("www-authenticate"),
        "{exposed}"
    );
}
