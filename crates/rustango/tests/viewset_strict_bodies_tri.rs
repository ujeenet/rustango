//! `strict_bodies(true)`: a JSON write body with an unknown or read-only
//! top-level key is a 400 naming it; off, such keys are ignored.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    any(feature = "admin", feature = "tenancy")
))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vssb_note", app = "vssb")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub title: String,
    pub meta: serde_json::Value,
    #[rustango(default = "0")]
    pub salary: i64,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vssb_tag", app = "vssb")]
pub struct Tag {
    #[rustango(primary_key, max_length = 64)]
    pub slug: String,
    #[rustango(max_length = 64)]
    pub name: String,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    rustango::testkit::matrix::fresh_table::<Tag>(pool).await;
}

/// `/tags`: a natural pk, forms accepted.
async fn tag_send(
    pool: &Pool,
    strict: bool,
    method: Method,
    uri: &str,
    (content_type, body): (&str, &str),
) -> (StatusCode, String) {
    let app = ViewSet::for_model(Tag::SCHEMA, &["slug", "name"])
        .strict_bodies(strict)
        .accept_forms()
        .allow_anonymous()
        .router("/tags", pool.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";

async fn send(
    pool: &Pool,
    strict: bool,
    method: Method,
    uri: &str,
    body: &str,
) -> (StatusCode, String) {
    let app = ViewSet::for_model(Note::SCHEMA, &["id", "title", "meta", "created_at"])
        .strict_bodies(strict)
        .allow_anonymous()
        .router("/notes", pool.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn count(pool: &Pool) -> usize {
    Note::objects().fetch(pool).await.expect("fetch").len()
}

async fn seed(pool: &Pool) -> i64 {
    let (s, b) = send(
        pool,
        false,
        Method::POST,
        "/notes",
        r#"{"title":"a","meta":{}}"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let rows: Vec<Note> = Note::objects().fetch(pool).await.expect("fetch");
    *rows[0].id.get().expect("pk")
}

/// Off: unknown and read-only keys are ignored, as before.
async fn off_ignores_extra_keys(pool: &Pool) {
    let body = r#"{"title":"a","meta":{},"nope":1,"id":99,"salary":5}"#;
    let (s, b) = send(pool, false, Method::POST, "/notes", body).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    assert_eq!(count(pool).await, 1);
}

/// On: an unknown key is a 400 naming it, and nothing is written.
async fn on_refuses_unknown(pool: &Pool) {
    let (s, b) = send(
        pool,
        true,
        Method::POST,
        "/notes",
        r#"{"title":"a","meta":{},"nope":1}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("nope"), "{b}");
    assert!(b.contains("unknown or read-only field"), "{b}");
    assert_eq!(count(pool).await, 0);
}

/// On: read-only keys (auto pk, auto_now, a column outside the list) are
/// each named in one 400.
async fn on_refuses_read_only(pool: &Pool) {
    let body = r#"{"title":"a","meta":{},"id":7,"created_at":"2020-01-01T00:00:00Z","salary":5}"#;
    let (s, b) = send(pool, true, Method::POST, "/notes", body).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    for key in ["id", "created_at", "salary"] {
        assert!(b.contains(&format!("\"{key}\"")), "{key} missing: {b}");
    }
    assert!(b.contains("unknown or read-only field"), "{b}");
    // An unknown key and a hidden column read the same.
    let (_, unknown) = send(
        pool,
        true,
        Method::POST,
        "/notes",
        r#"{"title":"a","meta":{},"zz":1}"#,
    )
    .await;
    let (_, hidden) = send(
        pool,
        true,
        Method::POST,
        "/notes",
        r#"{"title":"a","meta":{},"salary":1}"#,
    )
    .await;
    assert_eq!(unknown.replace("zz", "K"), hidden.replace("salary", "K"));
    assert_eq!(count(pool).await, 0);
}

/// On: a valid body passes, and keys nested in a JSON field are not checked.
async fn on_accepts_valid(pool: &Pool) {
    let body = r#"{"title":"a","meta":{"anything":{"nested":[1]}}}"#;
    let (s, b) = send(pool, true, Method::POST, "/notes", body).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let id = *Note::objects().fetch(pool).await.expect("fetch")[0]
        .id
        .get()
        .expect("pk");
    let (s, b) = send(pool, true, Method::PUT, &format!("/notes/{id}"), body).await;
    assert_eq!(s, StatusCode::OK, "{b}");
}

/// On: PUT and PATCH refuse the same keys; a partial body passes.
async fn on_patch_partial(pool: &Pool) {
    let id = seed(pool).await;
    let uri = format!("/notes/{id}");
    let (s, b) = send(pool, true, Method::PATCH, &uri, r#"{"title":"b"}"#).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = send(pool, true, Method::PATCH, &uri, r#"{"title":"c","nope":1}"#).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("nope"), "{b}");
    // The pk is read-only on update.
    let (s, b) = send(
        pool,
        true,
        Method::PATCH,
        &uri,
        &format!(r#"{{"id":{id}}}"#),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let (s, b) = send(
        pool,
        true,
        Method::PUT,
        &uri,
        r#"{"title":"d","meta":{},"zzz":1}"#,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("zzz"), "{b}");
    let rows: Vec<Note> = Note::objects().fetch(pool).await.expect("fetch");
    assert_eq!(rows[0].title, "b", "a refused body wrote nothing");
}

/// On: a bulk create refuses the whole batch and names every bad entry.
async fn on_bulk(pool: &Pool) {
    let body = r#"[{"title":"a","meta":{},"x":1},{"title":"b","meta":{}},{"title":"c","meta":{},"nope":1}]"#;
    let (s, b) = send(pool, true, Method::POST, "/notes", body).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).expect("json");
    let text = v.to_string();
    assert!(text.contains("0.x") && text.contains("2.nope"), "{b}");
    assert!(!text.contains("1."), "the good entry is not named: {b}");
    assert!(text.contains("bulk entries 0, 2"), "{b}");
    assert_eq!(count(pool).await, 0);
    let ok = r#"[{"title":"a","meta":{}},{"title":"b","meta":{}}]"#;
    let (s, b) = send(pool, true, Method::POST, "/notes", ok).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
}

/// Off: PATCH and bulk ignore extra keys as before.
async fn off_patch_and_bulk(pool: &Pool) {
    let id = seed(pool).await;
    let (s, b) = send(
        pool,
        false,
        Method::PATCH,
        &format!("/notes/{id}"),
        r#"{"title":"b","nope":1,"id":99}"#,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let bulk = r#"[{"title":"a","meta":{},"nope":1},{"title":"b","meta":{},"id":5}]"#;
    let (s, b) = send(pool, false, Method::POST, "/notes", bulk).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
}

/// A natural pk is input on insert and read-only on update.
async fn natural_pk_insert_vs_update(pool: &Pool) {
    let (s, b) = tag_send(
        pool,
        true,
        Method::POST,
        "/tags",
        (JSON, r#"{"slug":"a","name":"n"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    for method in [Method::PUT, Method::PATCH] {
        let (s, b) = tag_send(
            pool,
            true,
            method.clone(),
            "/tags/a",
            (JSON, r#"{"slug":"a","name":"m"}"#),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{method}: {b}");
        assert!(b.contains("slug"), "{b}");
    }
    let (s, b) = tag_send(
        pool,
        true,
        Method::PATCH,
        "/tags/a",
        (JSON, r#"{"name":"m"}"#),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
}

/// Form bodies (`accept_forms`) are checked too, without a serializer.
async fn form_bodies_are_checked(pool: &Pool) {
    let (s, b) = tag_send(
        pool,
        true,
        Method::POST,
        "/tags",
        (FORM, "slug=a&name=n&nope=1"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("nope"), "{b}");
    let (s, b) = tag_send(pool, true, Method::POST, "/tags", (FORM, "slug=a&name=n")).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let (s, b) = tag_send(pool, true, Method::PATCH, "/tags/a", (FORM, "slug=b")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let (s, b) = tag_send(
        pool,
        false,
        Method::PATCH,
        "/tags/a",
        (FORM, "name=z&nope=1"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "off: {b}");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        off_ignores_extra_keys,
        on_refuses_unknown,
        on_refuses_read_only,
        on_accepts_valid,
        on_patch_partial,
        on_bulk,
        off_patch_and_bulk,
        natural_pk_insert_vs_update,
        form_bodies_are_checked,
    ],
}
