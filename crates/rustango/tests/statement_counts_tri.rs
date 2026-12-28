//! How many statements the ViewSet routes send, on every
//! backend, and that an answer built from fewer reads says the same.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "tenancy",
    feature = "serializer"
))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::{Auto, Pool};
use rustango::{tri_dialect_test, Model, Serializer};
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

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_serializer_patch_reads_the_stored_row_once,
    ],
}
