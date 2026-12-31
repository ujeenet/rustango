//! Backing test for `docs/testing.md` — the in-process `TestClient`: drive a
//! router over real HTTP semantics without binding a socket or booting a server.
//! (This test *is* the example.)
//!
//! Run: `cargo test -p rustango --test testing_doc`

#![cfg(feature = "admin")]

use axum::routing::{get, post};
use axum::{Json, Router};
#[cfg(feature = "sqlite")]
use rustango::sql;
#[cfg(feature = "sqlite")]
use rustango::sql::Pool;
use rustango::testkit::client::TestClient;
use serde_json::json;

/// The app under test — a tiny router. In a real project this is your
/// `urls::api()` (optionally with a test pool merged in).
fn app() -> Router {
    Router::new()
        .route("/ping", get(|| async { "pong" }))
        .route(
            "/echo",
            post(|Json(v): Json<serde_json::Value>| async move { Json(v) }),
        )
}

#[tokio::test]
async fn get_returns_status_and_body() {
    let client = TestClient::new(app());

    let res = client.get("/ping").send().await;
    assert_eq!(res.status, 200);
    assert_eq!(res.text(), "pong");
    // The content type is readable off the response.
    assert!(res.header("content-type").unwrap().contains("text/plain"));
}

#[tokio::test]
async fn post_json_round_trips() {
    let client = TestClient::new(app());

    let res = client
        .post("/echo")
        .json(&json!({ "name": "Ada", "admin": true }))
        .send()
        .await;

    assert_eq!(res.status, 200);
    // Inspect the JSON body untyped...
    assert_eq!(res.json_value()["name"], "Ada");

    // ...or deserialize it into a type.
    #[derive(serde::Deserialize)]
    struct Out {
        name: String,
        admin: bool,
    }
    let out: Out = res.json();
    assert_eq!(out.name, "Ada");
    assert!(out.admin);
}

#[tokio::test]
async fn unknown_route_is_404() {
    let client = TestClient::new(app());
    let res = client.get("/does-not-exist").send().await;
    assert_eq!(res.status, 404);
}

#[tokio::test]
async fn custom_headers_are_sent() {
    // Headers (auth tokens, content negotiation) attach via .header(..).
    let client = TestClient::new(app());
    let res = client
        .post("/echo")
        .header("x-request-id", "abc123")
        .json(&json!({ "ok": 1 }))
        .send()
        .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json_value()["ok"], 1);
}

/// The `test_pool()` the page defines, as published.
#[cfg(feature = "sqlite")]
async fn test_pool() -> Pool {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    rustango::migrate::apply_all(&pool).await.unwrap();
    pool
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn test_pool_opens_a_migrated_private_database() {
    let first = test_pool().await;
    let second = test_pool().await;
    // A second call is a second database: the first one's tables are not shared.
    sql::raw_execute_pool(
        "CREATE TABLE only_in_first (id INTEGER)",
        Vec::new(),
        &first,
    )
    .await
    .unwrap();
    let again = sql::raw_execute_pool(
        "CREATE TABLE only_in_first (id INTEGER)",
        Vec::new(),
        &second,
    )
    .await;
    assert!(
        again.is_ok(),
        "the second pool must not see the first one's table"
    );
}

/// Every locale of the page shows the same helper and the signed-in test.
#[test]
fn every_locale_shows_the_test_pool_and_the_signed_in_test() {
    for dir in ["", "de/", "es/", "fr/"] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs")
            .join(format!("{dir}testing.md"));
        let page = std::fs::read_to_string(&path).unwrap();
        for want in [
            "async fn test_pool() -> rustango::sql::Pool {",
            "rustango::sql::Pool::connect(\"sqlite::memory:\")",
            "rustango::migrate::apply_all(&pool)",
            "async fn a_signed_in_user_can_write_a_post()",
            "myblog::urls::rest_api(test_pool().await)",
            "Bearer {token}",
        ] {
            assert!(page.contains(want), "{}: missing `{want}`", path.display());
        }
    }
}
