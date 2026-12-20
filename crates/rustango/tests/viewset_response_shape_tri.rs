//! `ViewSet::envelope` and `ViewSet::page_size_param` on every backend.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    any(feature = "admin", feature = "tenancy")
))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rustango::api::viewset::{Envelope, ViewSet};
use rustango::core::Model as _;
use rustango::sql::{Auto, Pool};
use rustango::{tri_dialect_test, Model};
use serde_json::{json, Value};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vs_shape_item")]
#[rustango(app = "viewset_response_shape_tri")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Item>(pool).await;
    for name in ["a", "b", "c"] {
        let mut row = Item {
            id: Auto::default(),
            name: name.into(),
        };
        row.save(pool).await.expect("seed");
    }
}

fn items() -> ViewSet {
    ViewSet::for_model(Item::SCHEMA, &["id", "name"]).allow_anonymous()
}

async fn send(
    vs: ViewSet,
    pool: &Pool,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = vs
        .router("/items", pool.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get(vs: ViewSet, pool: &Pool, query: &str) -> Value {
    let (status, body) = send(vs, pool, "GET", &format!("/items{query}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The same request with and without the envelope: only the wrapper differs.
async fn the_envelope_holds_every_success_body(pool: &Pool) {
    let wrapped = || items().envelope(Envelope::new("data").field("status", "success"));
    for (vs, env) in [
        (items(), wrapped()),
        (
            items().cursor_pagination("id"),
            wrapped().cursor_pagination("id"),
        ),
        (
            items().limit_offset_pagination(),
            wrapped().limit_offset_pagination(),
        ),
    ] {
        let bare = get(vs, pool, "").await;
        assert_eq!(bare["results"].as_array().unwrap().len(), 3);
        assert_eq!(
            get(env, pool, "").await,
            json!({"data": bare, "status": "success"})
        );
    }

    let one = get(items(), pool, "?name=a").await["results"][0].clone();
    let uri = format!("/items/{}", one["id"]);
    let data = |status: StatusCode, want: StatusCode, body: Value| {
        assert_eq!(status, want, "{body}");
        assert_eq!(body["status"], "success", "{body}");
        assert_eq!(body.as_object().unwrap().len(), 2, "{body}");
        body["data"].clone()
    };
    let (s, b) = send(wrapped(), pool, "GET", &uri, None).await;
    assert_eq!(data(s, StatusCode::OK, b), one);
    for method in ["PUT", "PATCH"] {
        let (s, b) = send(wrapped(), pool, method, &uri, Some(json!({"name": method}))).await;
        assert_eq!(data(s, StatusCode::OK, b)["name"], method);
    }
    let (s, b) = send(
        wrapped(),
        pool,
        "POST",
        "/items",
        Some(json!({"name": "d"})),
    )
    .await;
    assert_eq!(data(s, StatusCode::CREATED, b)["name"], "d");
    let many = json!([{"name": "e"}, {"name": "f"}]);
    let (s, b) = send(wrapped(), pool, "POST", "/items", Some(many)).await;
    assert_eq!(data(s, StatusCode::CREATED, b)[1]["name"], "f");
    let (s, b) = send(wrapped(), pool, "POST", "/items", Some(json!([]))).await;
    assert_eq!(data(s, StatusCode::CREATED, b), json!([]));
}

/// An error in a "success" envelope would read as a success.
async fn errors_and_204_stay_outside_the_envelope(pool: &Pool) {
    let wrapped = || items().envelope(Envelope::new("data").field("status", "success"));
    let (status, body) = send(wrapped(), pool, "GET", "/items/999999", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "not_found", "{body}");
    assert!(body.get("data").is_none(), "{body}");
    let (status, body) = send(wrapped(), pool, "GET", "/items?page=999999999", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.get("data").is_none(), "{body}");
    let id = get(items(), pool, "").await["results"][0]["id"].clone();
    let (status, body) = send(wrapped(), pool, "DELETE", &format!("/items/{id}"), None).await;
    assert_eq!((status, body), (StatusCode::NO_CONTENT, Value::Null));
}

async fn the_page_size_is_read_from_its_name(pool: &Pool) {
    let named = || items().page_size_param("per_page").max_page_size(2);
    let rows = |v: &Value| v["results"].as_array().unwrap().len();
    let v = get(named(), pool, "?per_page=1&page=2").await;
    assert_eq!(
        (rows(&v), &v["page_size"], &v["last_page"]),
        (1, &json!(1), &json!(3))
    );
    assert_eq!(v["results"][0]["name"], "b");
    // The cap still holds, and the old name does nothing.
    assert_eq!(rows(&get(named(), pool, "?per_page=50").await), 2);
    assert_eq!(rows(&get(named(), pool, "?page_size=1").await), 2);

    let cursor = || named().cursor_pagination("id");
    let first = get(cursor(), pool, "?per_page=1").await;
    let next = first["next"].as_str().expect("more rows");
    let second = get(cursor(), pool, &format!("?per_page=1&cursor={next}")).await;
    assert_eq!(second["results"][0]["name"], "b");

    // `limit` with page numbers, as some clients send it.
    let v = get(items().page_size_param("limit"), pool, "?limit=1&page=3").await;
    assert_eq!(v["results"][0]["name"], "c");
    // In limit/offset style `limit` keeps its own meaning.
    let v = get(named().limit_offset_pagination(), pool, "?limit=1&offset=1").await;
    assert_eq!((rows(&v), &v["results"][0]["name"]), (1, &json!("b")));
}

#[test]
fn a_name_another_list_key_owns_is_refused() {
    for name in ["", "page", "cursor", "offset", "ordering", "search"] {
        let built = std::panic::catch_unwind(|| items().page_size_param(name));
        assert!(built.is_err(), "`{name}` was accepted");
    }
}

#[tokio::test]
#[cfg(feature = "sqlite")]
#[should_panic(expected = "names both a filter and the page size")]
async fn a_filter_of_the_same_name_is_refused_at_mount() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let _ = items()
        .filter_fields(&["name"])
        .page_size_param("name")
        .router("/items", pool);
}

#[test]
#[should_panic(expected = "already holds the response body")]
fn a_field_cannot_replace_the_body() {
    let _ = Envelope::new("data").field("data", 1);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        the_envelope_holds_every_success_body,
        errors_and_204_stay_outside_the_envelope,
        the_page_size_is_read_from_its_name,
    ],
}
