//! A template view's FK write names only a row the request can see: a
//! soft-deleted target is refused with or without the `admin` feature.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "template_views",
    feature = "testkit"
))]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::core::Model as _;
use rustango::sql::{Auto, Pool};
use rustango::templates::views::CreateView;
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "tvfk_post")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "tvfk_comment")]
pub struct Comment {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "tvfk_post", on = "id")]
    pub post_id: i64,
    #[rustango(max_length = 32)]
    pub body: String,
}

const CSRF: &str = "tvfk-csrf-token-tvfk-csrf-token-tvfk-csrf-x";

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, Comment::SCHEMA.table).await;
    rustango::testkit::matrix::fresh_table::<Post>(pool).await;
    rustango::testkit::matrix::fresh_table::<Comment>(pool).await;
}

async fn post_comment(pool: &Pool, post_id: i64) -> (StatusCode, String) {
    let mut t = rustango::templates::extensions::html_tera();
    t.add_raw_templates(vec![(
        "form.html",
        "form {{ form.errors | json_encode() | safe }}",
    )])
    .unwrap();
    let app = CreateView::for_model(Comment::SCHEMA, &["post_id", "body"])
        .allow_anonymous()
        .template("form.html")
        .success_url("/comments")
        .router("/comments", Arc::new(t), pool.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/comments/new")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf={CSRF}"))
                .body(Body::from(format!(
                    "_csrf={CSRF}&post_id={post_id}&body=hi"
                )))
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

async fn a_soft_deleted_fk_target_is_refused(pool: &Pool) {
    let mut live = Post {
        id: Auto::default(),
        title: "live".into(),
        deleted_at: None,
    };
    live.insert(pool).await.expect("live");
    let mut gone = Post {
        id: Auto::default(),
        title: "gone".into(),
        deleted_at: Some(chrono::Utc::now()),
    };
    gone.insert(pool).await.expect("gone");
    let (live, gone) = (*live.id.get().unwrap(), *gone.id.get().unwrap());

    let (status, body) = post_comment(pool, live).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let (status, body) = post_comment(pool, gone).await;
    assert!(!status.is_redirection(), "{status}: {body}");
    assert!(body.contains("no such object"), "{body}");
    let (count,): (i64,) =
        rustango::sql::raw_query_pool("SELECT COUNT(*) FROM tvfk_comment", Vec::new(), pool)
            .await
            .expect("count")
            .remove(0);
    assert_eq!(count, 1, "the refused write inserted a row");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [a_soft_deleted_fk_target_is_refused],
}
