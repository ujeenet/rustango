//! Issue #435 — the many-at-once serializer shape.
//! `POST <prefix>` with a JSON array body bulk-creates every entry
//! and returns the created rows in submission order. Validation
//! is atomic: a single bad entry rejects the whole bulk before
//! any insert lands.

#![cfg(all(feature = "sqlite", feature = "tenancy"))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::sql::{Auto, CounterPool as _, Pool};
use rustango::Model;
use tower::ServiceExt;

#[derive(Model, Debug, Clone)]
#[rustango(table = "bulk_widget", display = "label")]
#[allow(dead_code)]
pub struct Widget {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 60)]
    pub label: String,
    pub priority: i32,
}

async fn fresh_pool() -> Pool {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::sql::raw_execute_pool(
        r#"CREATE TABLE bulk_widget (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            label    TEXT NOT NULL,
            priority INTEGER NOT NULL
        )"#,
        Vec::new(),
        &pool,
    )
    .await
    .expect("create");
    pool
}

fn build_app(pool: Pool) -> axum::Router {
    ViewSet::for_model(Widget::SCHEMA, &["id", "label", "priority"])
        .allow_anonymous()
        .router("/widgets", pool)
}

async fn post_json(app: axum::Router, body: &str) -> (StatusCode, String) {
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/widgets")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn json_array_body_bulk_creates_rows_in_order() {
    let pool = fresh_pool().await;
    let app = build_app(pool.clone());
    let body = r#"[
        {"label":"first","priority":1},
        {"label":"second","priority":2},
        {"label":"third","priority":3}
    ]"#;
    let (status, body) = post_json(app, body).await;
    assert_eq!(status, StatusCode::CREATED, "got {status} {body}");
    let arr: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rows = arr.as_array().expect("expected JSON array response");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["label"], "first");
    assert_eq!(rows[1]["label"], "second");
    assert_eq!(rows[2]["label"], "third");
    // PKs auto-assigned in order.
    assert_eq!(rows[0]["id"], 1);
    assert_eq!(rows[2]["id"], 3);
}

#[tokio::test]
async fn empty_array_returns_201_with_empty_array() {
    let pool = fresh_pool().await;
    let app = build_app(pool);
    let (status, body) = post_json(app, "[]").await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body, "[]");
}

#[tokio::test]
async fn single_object_body_still_returns_single_row() {
    // Back-compat — the existing single-object shape must keep
    // working (returns a single JSON object, not an array).
    let pool = fresh_pool().await;
    let app = build_app(pool);
    let body = r#"{"label":"solo","priority":7}"#;
    let (status, body) = post_json(app, body).await;
    assert_eq!(status, StatusCode::CREATED);
    let row: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        row.is_object(),
        "single-object body should return an object, got {body}"
    );
    assert_eq!(row["label"], "solo");
    assert_eq!(row["id"], 1);
}

#[tokio::test]
async fn bulk_entry_with_invalid_field_rejects_whole_bulk_atomically() {
    let pool = fresh_pool().await;
    let app = build_app(pool.clone());
    // Second entry is missing the required `priority` field.
    let body = r#"[
        {"label":"valid","priority":5},
        {"label":"missing_priority"}
    ]"#;
    let (status, msg) = post_json(app, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        msg.contains("bulk entry 1"),
        "error message should identify the failing index, got: {msg}"
    );
    // Atomic-validate — the first entry must NOT have been inserted.
    let count =
        rustango::sql::raw_execute_pool("SELECT COUNT(*) FROM bulk_widget", Vec::new(), &pool)
            .await;
    assert!(count.is_ok());
    let sp = pool.as_sqlite().expect("test gated to sqlite");
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bulk_widget")
        .fetch_one(sp)
        .await
        .unwrap();
    assert_eq!(
        total, 0,
        "atomic-validate: a bad row must reject the whole bulk before any insert lands"
    );
}

#[tokio::test]
async fn bulk_entry_that_is_not_an_object_returns_400() {
    let pool = fresh_pool().await;
    let app = build_app(pool);
    let body = r#"[
        {"label":"ok","priority":1},
        42
    ]"#;
    let (status, msg) = post_json(app, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        msg.contains("not a JSON object") || msg.contains("entry 1"),
        "error message should call out the bad shape, got: {msg}"
    );
}

/// A bulk over `max_bulk_create` is a `413` and writes nothing (#1999).
#[tokio::test]
async fn bulk_over_the_row_cap_is_413() {
    let pool = fresh_pool().await;
    let app = ViewSet::for_model(Widget::SCHEMA, &["id", "label", "priority"])
        .allow_anonymous()
        .max_bulk_create(2)
        .router("/widgets", pool.clone());
    let three =
        r#"[{"label":"a","priority":1},{"label":"b","priority":2},{"label":"c","priority":3}]"#;
    let (status, body) = post_json(app.clone(), three).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(rows(&pool).await, 0, "the 413 wrote rows");
    let two = r#"[{"label":"a","priority":1},{"label":"b","priority":2}]"#;
    let (status, body) = post_json(app, two).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(rows(&pool).await, 2);
}

async fn rows(pool: &Pool) -> i64 {
    Widget::objects().count(pool).await.unwrap()
}

fn bulk(n: usize) -> String {
    let rows: Vec<_> = (0..n)
        .map(|i| serde_json::json!({"label": format!("r{i}"), "priority": 1}))
        .collect();
    serde_json::Value::from(rows).to_string()
}

/// A rejected bulk charges no throttle units; one over the whole window is a 413.
#[tokio::test]
async fn a_rejected_bulk_does_not_lock_the_client_out() {
    let pool = fresh_pool().await;
    let app = ViewSet::for_model(Widget::SCHEMA, &["id", "label", "priority"])
        .allow_anonymous()
        .throttle_all(4, 60)
        .router("/widgets", pool.clone());
    let (status, body) = post_json(app.clone(), &bulk(5)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert!(body.contains("create throttle of 4"), "{body}");
    // Spent: 1 (the 413 request). The 3-row bulk needs 3 more: over 4.
    let (status, _) = post_json(app.clone(), &bulk(1)).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = post_json(app.clone(), &bulk(3)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // The 429 bulk charged nothing past its own request unit.
    let (status, body) = post_json(app.clone(), &bulk(1)).await;
    assert_eq!(status, StatusCode::CREATED, "locked out: {body}");
    assert_eq!(rows(&pool).await, 2);
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "bulk_shelf")]
#[allow(dead_code)]
pub struct Shelf {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "bulk_book")]
#[allow(dead_code)]
pub struct Book {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "bulk_shelf", on = "id")]
    pub shelf_id: i64,
}

/// More distinct FK values than SQLite binds in one statement: the target
/// read is split, and the entry naming a deleted row is still refused.
#[tokio::test]
async fn fk_check_past_the_bind_cap_is_split() {
    const N: usize = 33_000;
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::testkit::matrix::fresh_table::<Shelf>(&pool).await;
    rustango::testkit::matrix::fresh_table::<Book>(&pool).await;
    // Seed in one statement; the ORM path is not under test here.
    rustango::sql::raw_execute_pool(
        &format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {N}) \
             INSERT INTO bulk_shelf (id, deleted_at) SELECT i, CASE WHEN i = {N} \
             THEN '2024-01-01T00:00:00Z' END FROM n"
        ),
        Vec::new(),
        &pool,
    )
    .await
    .expect("seed shelves");
    let app = ViewSet::for_model(Book::SCHEMA, &["id", "shelf_id"])
        .allow_anonymous()
        .max_bulk_create(N)
        .router("/books", pool.clone());
    let body: Vec<_> = (1..=N)
        .map(|i| serde_json::json!({ "shelf_id": i }))
        .collect();
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/books")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::Value::from(body).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{text}");
    assert!(text.contains(&format!("bulk entry {}", N - 1)), "{text}");
}
