//! A form body to a serializer ViewSet types array, hstore and bytes
//! fields the way JSON would, so they validate and save (#1993 review).
//!
//! Skips locally when `DATABASE_URL` is unset or `hstore` can't be
//! created; fails in CI.

#![cfg(all(
    feature = "postgres",
    feature = "tenancy",
    feature = "serializer",
    feature = "testkit"
))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::core::Model as _;
use rustango::sql::{Array, Auto, HStore, Pool};
use rustango::{Model, Serializer};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vs_typed_form_post")]
#[rustango(app = "vs_typed_form")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub tags: Array<String>,
    pub attrs: HStore,
    pub blob: Vec<u8>,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Post)]
struct PostSerializer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    pub tags: Array<String>,
    pub attrs: HStore,
    pub blob: Vec<u8>,
}

async fn app() -> Option<axum::Router> {
    let url = rustango::testkit::matrix::required_env("DATABASE_URL")?;
    let pg = rustango::sql::PgPool::connect(&url)
        .await
        .unwrap_or_else(|e| panic!("DATABASE_URL is set but unreachable ({url}): {e}"));
    let pool = Pool::from(pg);
    if !rustango::testkit::matrix::pg_extension(&pool, "hstore").await {
        return None;
    }
    rustango::testkit::matrix::fresh_table::<Post>(&pool).await;
    Some(
        rustango::api::viewset::ViewSet::for_model(Post::SCHEMA, &["id", "tags", "attrs", "blob"])
            .allow_anonymous()
            .accept_forms()
            .serializer::<PostSerializer>()
            .router("/posts", pool),
    )
}

fn form(method: Method, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
}

#[tokio::test]
async fn form_array_hstore_and_bytes_fields_validate_and_save() {
    let Some(app) = app().await else {
        return;
    };
    // `attrs={"k":"v"}`, `blob=0aff` (hex).
    let resp = app
        .clone()
        .oneshot(form(
            Method::POST,
            "/posts",
            "tags=a%2Cb&attrs=%7B%22k%22%3A%22v%22%7D&blob=0aff",
        ))
        .await
        .unwrap();
    let status = resp.status();
    let v = json(resp).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["tags"], serde_json::json!(["a", "b"]), "{v}");
    assert_eq!(v["attrs"], serde_json::json!({"k": "v"}), "{v}");
    assert_eq!(v["blob"], serde_json::json!([10, 255]), "{v}");

    let id = v["id"].as_i64().unwrap();
    for method in [Method::PUT, Method::PATCH] {
        let resp = app
            .clone()
            .oneshot(form(
                method.clone(),
                &format!("/posts/{id}"),
                "tags=c&attrs=%7B%7D&blob=01",
            ))
            .await
            .unwrap();
        let status = resp.status();
        let v = json(resp).await;
        assert_eq!(status, StatusCode::OK, "{method}: {v}");
        assert_eq!(v["tags"], serde_json::json!(["c"]), "{method}: {v}");
    }
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vs_json_array_post")]
#[rustango(app = "vs_typed_form")]
pub struct Tagged {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub tags: Array<String>,
    pub sizes: Array<i32>,
}

/// A JSON item that is no text is refused, not stored as the text `null`,
/// `5` or `true`.
#[tokio::test]
async fn a_json_text_array_takes_only_strings() {
    let Some(url) = rustango::testkit::matrix::required_env("DATABASE_URL") else {
        return;
    };
    let pool = Pool::connect(&url).await.expect("DATABASE_URL");
    rustango::testkit::matrix::fresh_table::<Tagged>(&pool).await;
    let app = rustango::api::viewset::ViewSet::for_model(Tagged::SCHEMA, &["id", "tags", "sizes"])
        .allow_anonymous()
        .accept_forms()
        .router("/tagged", pool);
    let post = |kind: &'static str, body: &str| {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/tagged")
            .header(header::CONTENT_TYPE, kind)
            .body(Body::from(body.to_owned()))
            .unwrap();
        let app = app.clone();
        async move {
            let resp = app.oneshot(req).await.unwrap();
            (resp.status(), json(resp).await)
        }
    };
    for tags in [r#"["a",null]"#, r#"["a",5]"#, "[true]", r#"[["a"]]"#] {
        let body = format!(r#"{{"tags":{tags},"sizes":[1]}}"#);
        let (status, v) = post("application/json", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{tags}: {v}");
    }
    let (status, v) = post("application/json", r#"{"tags":["a,b",""],"sizes":[1]}"#).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["tags"], serde_json::json!(["a,b", ""]), "{v}");
    // A form has no types: its items stay text, but a null is no text either.
    let form = "application/x-www-form-urlencoded";
    let (status, v) = post(form, "tags=%5B1%2C2%5D&sizes=1").await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    assert_eq!(v["tags"], serde_json::json!(["1", "2"]), "{v}");
    let (status, v) = post(form, "tags=%5Bnull%5D&sizes=1").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
}
