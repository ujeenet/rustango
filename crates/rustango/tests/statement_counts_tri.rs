//! How many statements the ViewSet and HTML list routes send, on every
//! backend, and that an answer built from fewer reads says the same.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "tenancy",
    feature = "serializer",
    feature = "template_views"
))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::{Auto, Pool};
use rustango::{tri_dialect_test, Model, Serializer};
use serde_json::Value;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "stmt_note", app = "stmt_counts")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub title: String,
    pub stars: i64,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Note)]
struct NoteSerializer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    #[serializer(validate = "titled")]
    pub title: String,
    pub stars: i64,
}

impl NoteSerializer {
    fn titled(t: &String) -> Result<(), String> {
        if t.is_empty() {
            return Err("no title".to_owned());
        }
        Ok(())
    }
}

const FIELDS: &[&str] = &["id", "title", "stars"];

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
}

fn notes() -> ViewSet {
    ViewSet::for_model(Note::SCHEMA, FIELDS)
        .allow_anonymous()
        .page_size(3)
}

/// The answer, and the statements it took (`BEGIN` and `COMMIT` not counted).
async fn send(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: &str,
) -> (StatusCode, String, usize) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    QueryCounter::scope(async {
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        (status, text, QueryCounter::current())
    })
    .await
}

async fn seed(pool: &Pool, rows: i64) -> i64 {
    let mut last = 0;
    for n in 1..=rows {
        let mut note = Note {
            id: Auto::default(),
            title: format!("n{n}"),
            stars: n,
        };
        note.insert(pool).await.expect("insert");
        last = *note.id.get().expect("id");
    }
    last
}

/// The hooks and the serializer check judge the same locked read:
/// read, UPDATE, read back.
async fn a_serializer_patch_reads_the_stored_row_once(pool: &Pool) {
    let id = seed(pool, 1).await;
    let app = notes()
        .serializer::<NoteSerializer>()
        .router("/n", pool.clone());
    let uri = format!("/n/{id}");
    let (status, body, sent) = send(&app, Method::PATCH, &uri, r#"{"stars":9}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(r#""stars":9"#), "{body}");
    assert_eq!(sent, 3);
    let (status, body, sent) = send(&app, Method::PATCH, &uri, r#"{"title":""}"#).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(sent, 1);
}

/// `(uri, count in the answer, statements)`: 7 rows, pages of 3.
async fn a_last_page_needs_no_count(pool: &Pool) {
    seed(pool, 7).await;
    let paged = notes().filter_fields(&["stars"]).router("/n", pool.clone());
    let windowed = notes().limit_offset_pagination().router("/n", pool.clone());
    for (app, uri, count, statements) in [
        (&paged, "/n", 7, 2),
        (&paged, "/n?page=3", 7, 1),
        (&paged, "/n?page=4", 7, 2),
        (&paged, "/n?page_size=7", 7, 2),
        (&paged, "/n?page_size=8", 7, 1),
        (&paged, "/n?stars=5", 1, 1),
        (&paged, "/n?stars=99", 0, 1),
        (&windowed, "/n?limit=3&offset=5", 7, 1),
        (&windowed, "/n?limit=2&offset=5", 7, 2),
        (&windowed, "/n?limit=3&offset=9", 7, 2),
    ] {
        let (status, body, sent) = send(app, Method::GET, uri, "").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["count"], count, "{uri}: {body}");
        assert_eq!(sent, statements, "{uri}");
    }
}

async fn an_html_last_page_needs_no_count(pool: &Pool) {
    seed(pool, 7).await;
    let mut tera = rustango::templates::extensions::html_tera();
    tera.add_raw_template(
        "stmt_note_list.html",
        "{{ total }} rows, {{ total_pages }} pages, {{ object_list | length }} here",
    )
    .unwrap();
    let app = rustango::templates::views::ListView::for_model(Note::SCHEMA)
        .page_size(3)
        .allow_anonymous()
        .router("/n", std::sync::Arc::new(tera), pool.clone());
    for (uri, page, statements) in [
        ("/n", "7 rows, 3 pages, 3 here", 2),
        ("/n?page=3", "7 rows, 3 pages, 1 here", 1),
        ("/n?page=4", "7 rows, 3 pages, 0 here", 2),
    ] {
        let (status, body, sent) = send(&app, Method::GET, uri, "").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body, page, "{uri}");
        assert_eq!(sent, statements, "{uri}");
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_serializer_patch_reads_the_stored_row_once,
        a_last_page_needs_no_count,
        an_html_last_page_needs_no_count,
    ],
}
