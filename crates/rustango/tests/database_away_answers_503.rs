//! While the database is away, reads answer `503` with `Retry-After`, not a
//! `500`. A closed pool stands in for it: the same class of error on every
//! backend, without a server to stop.

#![cfg(all(
    feature = "sqlite",
    feature = "admin",
    feature = "serializer",
    feature = "template_views"
))]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::http::shortcuts::get_object_or_404;
use rustango::sql::{sqlx, Auto, Pool};
use rustango::templates::views::{DetailView, ListView};
use rustango::Model;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone, serde::Serialize)]
#[rustango(table = "db_away_note", app = "db_away")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub title: String,
}

fn notes() -> ViewSet {
    ViewSet::for_model(Note::SCHEMA, &["id", "title"]).allow_anonymous()
}

fn app(pool: &Pool) -> Router {
    let mut tera = tera::Tera::default();
    tera.add_raw_templates([
        ("db_away_note_list.html", "list"),
        ("db_away_note_detail.html", "detail"),
    ])
    .unwrap();
    let tera = Arc::new(tera);
    let p = pool.clone();
    Router::new()
        .merge(notes().router("/pages", p.clone()))
        .merge(notes().cursor_pagination("id").router("/cursor", p.clone()))
        .merge(ListView::for_model(Note::SCHEMA).allow_anonymous().router(
            "/html",
            tera.clone(),
            p.clone(),
        ))
        .merge(
            DetailView::for_model(Note::SCHEMA)
                .allow_anonymous()
                .router("/html", tera, p.clone()),
        )
        .route(
            "/shortcut",
            get(move || {
                let p = p.clone();
                async move {
                    get_object_or_404(Note::objects().filter("id", 1_i64), &p)
                        .await
                        .map(|n: Note| n.title)
                }
            }),
        )
        .nest(
            "/admin",
            rustango::admin::Builder::new(pool.clone()).build(),
        )
}

const READS: &[&str] = &[
    "/pages",
    "/pages?limit=1&offset=0",
    "/pages/1",
    "/cursor",
    "/html",
    "/html/1",
    "/shortcut",
    "/admin/db_away_note",
];

#[tokio::test]
async fn reads_answer_503_with_retry_after_while_the_database_is_away() {
    let sq = rustango::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE db_away_note (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")
        .execute(&sq)
        .await
        .unwrap();
    sqlx::query("INSERT INTO db_away_note VALUES (1, 'a')")
        .execute(&sq)
        .await
        .unwrap();
    let pool = Pool::Sqlite(sq.clone());
    let app = app(&pool);
    let send = |path: &'static str| {
        let app = app.clone();
        async move {
            app.oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
        }
    };
    for path in READS {
        assert_eq!(
            send(path).await.status(),
            StatusCode::OK,
            "{path}, database up"
        );
    }

    sq.close().await;
    let mut wrong = Vec::new();
    for path in READS {
        let r = send(path).await;
        if r.status() != StatusCode::SERVICE_UNAVAILABLE
            || !r.headers().contains_key(header::RETRY_AFTER)
        {
            wrong.push(format!("{path}: {}", r.status()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
