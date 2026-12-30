//! MCP OAuth 2.1 discovery interop.
//!
//! The `.well-known/*` metadata endpoints require no `TenantContext`, so we
//! drive them over HTTP via `oneshot`. (The `client_credentials` token
//! endpoint shares the agent-token mint path, covered by `mcp_agent_tokens`.)
#![cfg(all(feature = "sqlite", feature = "mcp"))]
#![allow(irrefutable_let_patterns)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use rustango::tenancy::jwt_lifecycle::JwtLifecycle;
use serde_json::Value;
use tower::ServiceExt;

async fn get(path: &str) -> (StatusCode, Value) {
    let app = rustango::mcp::tenant_router_authed(Arc::new(JwtLifecycle::new(
        rustango::auth::signed_cookie::SessionSecret::from_bytes(
            b"oauth-test-secret-thirty-two-bytes-min!!".to_vec(),
        ),
    )));
    let req = Request::builder()
        .method("GET")
        .uri(path)
        .header("host", "app.example")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn protected_resource_metadata_is_served() {
    let (status, body) = get("/.well-known/oauth-protected-resource").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["resource"], "https://app.example");
    // The issuer the other document names, RFC 9728 §2.
    assert_eq!(body["authorization_servers"][0], "https://app.example");
    assert_eq!(body["bearer_methods_supported"][0], "header");
}

#[tokio::test]
async fn authorization_server_metadata_advertises_client_credentials() {
    let (status, body) = get("/.well-known/oauth-authorization-server").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["issuer"], "https://app.example");
    assert_eq!(body["token_endpoint"], "https://app.example/oauth/token");
    assert_eq!(body["grant_types_supported"][0], "client_credentials");
}

/// The recipe of docs/mcp.md for clients that ask at the host's root.
#[tokio::test]
async fn a_root_route_leads_to_the_nested_metadata() {
    use axum::{response::Redirect, routing::get};
    const DOCUMENT: &str = "/mcp/.well-known/oauth-authorization-server";
    let secret = b"oauth-test-secret-thirty-two-bytes-min!!".to_vec();
    let secret = rustango::auth::signed_cookie::SessionSecret::from_bytes(secret);
    let mcp = rustango::mcp::tenant_router_authed(Arc::new(JwtLifecycle::new(secret)));
    let app = axum::Router::new().nest("/mcp", mcp).route(
        "/.well-known/oauth-authorization-server/mcp",
        get(|| async { Redirect::temporary(DOCUMENT) }),
    );
    let ask = |path: &str| {
        let req = Request::get(path).header("host", "app.example");
        app.clone().oneshot(req.body(Body::empty()).unwrap())
    };
    let resp = ask("/.well-known/oauth-authorization-server/mcp")
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let resp = ask(resp.headers()["location"].to_str().unwrap()).await;
    let bytes = resp.unwrap().into_body().collect().await.unwrap();
    let body: Value = serde_json::from_slice(&bytes.to_bytes()).unwrap();
    assert_eq!(body["issuer"], "https://app.example/mcp");
}

// localhost origin falls back to http (dev).
#[tokio::test]
async fn localhost_origin_uses_http() {
    let app = rustango::mcp::tenant_router_authed(Arc::new(JwtLifecycle::new(
        rustango::auth::signed_cookie::SessionSecret::from_bytes(
            b"oauth-test-secret-thirty-two-bytes-min!!".to_vec(),
        ),
    )));
    let req = Request::builder()
        .method("GET")
        .uri("/.well-known/oauth-authorization-server")
        .header("host", "localhost:8080")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["issuer"], "http://localhost:8080");
}

// When the router is nested under a prefix, the advertised metadata
// URLs must track that prefix (RFC-9728 clients fetch the wrong path
// otherwise). Drives the real axum nest via `OriginalUri`.
#[tokio::test]
async fn metadata_urls_track_the_nest_prefix() {
    let mcp = rustango::mcp::tenant_router_authed(Arc::new(JwtLifecycle::new(
        rustango::auth::signed_cookie::SessionSecret::from_bytes(
            b"oauth-test-secret-thirty-two-bytes-min!!".to_vec(),
        ),
    )));
    let app = axum::Router::new().nest("/api/mcp", mcp);

    let req = Request::builder()
        .method("GET")
        .uri("/api/mcp/.well-known/oauth-protected-resource")
        .header("host", "app.example")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let prm: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(prm["resource"], "https://app.example/api/mcp");
    assert_eq!(
        prm["authorization_servers"][0],
        "https://app.example/api/mcp"
    );

    let req = Request::builder()
        .method("GET")
        .uri("/api/mcp/.well-known/oauth-authorization-server")
        .header("host", "app.example")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let asm: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(asm["issuer"], "https://app.example/api/mcp");
    assert_eq!(
        asm["token_endpoint"],
        "https://app.example/api/mcp/oauth/token"
    );
}

/// Both token endpoints answer `no-store`, refusals included (RFC 6749 §5.1).
#[tokio::test]
async fn token_replies_are_never_stored() {
    let app = rustango::mcp::tenant_router_authed(Arc::new(JwtLifecycle::new(
        rustango::auth::signed_cookie::SessionSecret::from_bytes(
            b"oauth-test-secret-thirty-two-bytes-min!!".to_vec(),
        ),
    )));
    for (path, ctype, body) in [
        ("/token", "application/json", r#"{"name":"a","secret":"b"}"#),
        (
            "/oauth/token",
            "application/x-www-form-urlencoded",
            "grant_type=client_credentials",
        ),
    ] {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", "app.example")
            .header("content-type", ctype)
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert!(!resp.status().is_success(), "{path}: no tenant");
        assert_eq!(resp.headers()["cache-control"], "no-store", "{path}");
        assert_eq!(resp.headers()["pragma"], "no-cache", "{path}");
    }
}
