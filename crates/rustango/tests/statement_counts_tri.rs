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
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use rust_decimal::Decimal;
use rustango::api::viewset::ViewSet;
use rustango::core::Model as _;
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::{Auto, DialectKind, Pool};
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

/// Every kind of column, and those the database fills: defaults, a generated
/// one and `slug`, which a `BEFORE` trigger sets on Postgres.
#[derive(Model, Debug, Clone)]
#[rustango(table = "stmt_wide", app = "stmt_counts")]
pub struct Wide {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub title: String,
    #[rustango(max_length = 50, default = "'none'")]
    pub slug: String,
    pub flag: bool,
    pub small: i16,
    pub mid: i32,
    #[rustango(default = "7")]
    pub big: i64,
    pub ratio: f32,
    pub score: f64,
    pub day: NaiveDate,
    pub at: NaiveTime,
    pub seen: DateTime<Utc>,
    pub uid: uuid::Uuid,
    pub doc: Value,
    #[rustango(max_digits = 10, decimal_places = 2)]
    pub price: Decimal,
    pub weight: Decimal,
    #[rustango(max_length = 50)]
    pub note: Option<String>,
    #[rustango(generated_as = "mid * 2")]
    pub doubled: i32,
    #[rustango(auto_now)]
    pub changed: Auto<DateTime<Utc>>,
}

/// Audited, with columns the database fills.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "stmt_audited",
    app = "stmt_counts",
    audit(track = "title, state, qty, doubled, at")
)]
pub struct Audited {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub title: String,
    #[rustango(max_length = 50, default = "'draft'")]
    pub state: String,
    pub qty: i32,
    #[rustango(generated_as = "qty * 2")]
    pub doubled: i32,
    pub at: DateTime<Utc>,
}

const WIDE: &[&str] = &[
    "id", "title", "slug", "flag", "small", "mid", "big", "ratio", "score", "day", "at", "seen",
    "uid", "doc", "price", "weight", "note", "doubled", "changed",
];

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Wide)]
struct WideSerializer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    pub title: String,
    #[serializer(read_only)]
    pub slug: String,
    pub flag: bool,
    pub mid: i32,
    #[serializer(read_only)]
    pub big: i64,
    pub ratio: f32,
    pub score: f64,
    pub small: i16,
    pub day: NaiveDate,
    pub at: NaiveTime,
    pub seen: DateTime<Utc>,
    pub uid: uuid::Uuid,
    pub doc: Value,
    pub price: Decimal,
    pub weight: Decimal,
    pub note: Option<String>,
    #[serializer(read_only)]
    pub doubled: i32,
}

const WIDE_BODY: &str = r#"{"title":"One Two","flag":true,"small":-3,"mid":21,"ratio":0.1,
    "score":3.0,"day":"2026-02-28","at":"09:30:00","seen":"2026-02-28T10:11:12.123456Z",
    "uid":"6f1c1f0e-52c5-4a5e-9f0e-0a4f3a8a1b2c","doc":{"b":[1,2.5,null],"a":"x"},
    "price":"12.5","weight":"1.250"}"#;

const FIELDS: &[&str] = &["id", "title", "stars"];

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    rustango::testkit::matrix::fresh_table::<Wide>(pool).await;
    rustango::testkit::matrix::fresh_table::<Audited>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit log");
    if pool.dialect().kind() == DialectKind::Postgres {
        for sql in [
            "CREATE OR REPLACE FUNCTION stmt_wide_slug() RETURNS trigger AS $$ BEGIN \
             NEW.slug := lower(NEW.title); RETURN NEW; END $$ LANGUAGE plpgsql",
            "CREATE TRIGGER stmt_wide_slug BEFORE INSERT OR UPDATE ON stmt_wide \
             FOR EACH ROW EXECUTE FUNCTION stmt_wide_slug()",
        ] {
            rustango::sql::raw_execute_pool(sql, vec![], pool)
                .await
                .expect("trigger");
        }
    }
}

/// Statements of a write whose answer is the row it returns; one more where
/// the row must be read back.
fn plus_read_back(pool: &Pool, writes: usize) -> usize {
    writes + usize::from(!pool.dialect().supports_returning())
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

/// The hooks and the serializer check judge the same locked read, and the
/// UPDATE returns the answer.
async fn a_serializer_patch_reads_the_stored_row_once(pool: &Pool) {
    let id = seed(pool, 1).await;
    let app = notes()
        .serializer::<NoteSerializer>()
        .router("/n", pool.clone());
    let uri = format!("/n/{id}");
    let (status, body, sent) = send(&app, Method::PATCH, &uri, r#"{"stars":9}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(r#""stars":9"#), "{body}");
    assert_eq!(sent, plus_read_back(pool, 2));
    let (status, body, sent) = send(&app, Method::PATCH, &uri, r#"{"title":""}"#).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(sent, 1);
}

/// The two shapes a wide row answers in: the field list and a serializer.
fn wide(pool: &Pool) -> [axum::Router; 2] {
    let set = || ViewSet::for_model(Wide::SCHEMA, WIDE).allow_anonymous();
    [
        set().router("/w", pool.clone()),
        set()
            .serializer::<WideSerializer>()
            .router("/w", pool.clone()),
    ]
}

/// The answer of a create is what a later GET says, byte for byte.
async fn a_create_answers_the_row_it_wrote(pool: &Pool) {
    for app in &wide(pool) {
        let (status, made, sent) = send(app, Method::POST, "/w", WIDE_BODY).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        assert_eq!(sent, plus_read_back(pool, 1), "{made}");
        let v: Value = serde_json::from_str(&made).unwrap();
        assert_eq!(
            (&v["big"], &v["doubled"]),
            (&7.into(), &42.into()),
            "{made}"
        );
        let slug = match pool.dialect().kind() {
            DialectKind::Postgres => "one two",
            _ => "none",
        };
        assert_eq!(v["slug"], slug, "{made}");
        let uri = format!("/w/{}", v["id"]);
        let (_, read, _) = send(app, Method::GET, &uri, "").await;
        assert_eq!(made, read);
    }
}

/// So is the answer of a PUT and of a PATCH.
async fn an_update_answers_the_row_it_wrote(pool: &Pool) {
    for app in &wide(pool) {
        let (_, made, _) = send(app, Method::POST, "/w", WIDE_BODY).await;
        let v: Value = serde_json::from_str(&made).unwrap();
        let uri = format!("/w/{}", v["id"]);
        // A PUT names every column the shape writes; a serializer skips the rest.
        let put = WIDE_BODY
            .replace("One Two", "Three")
            .replace("21", "50")
            .replacen('{', r#"{"slug":"x","big":9,"note":null,"#, 1);
        for (method, body, title, doubled) in [
            (Method::PATCH, r#"{"title":"Four","score":4}"#, "Four", 42),
            (Method::PUT, put.as_str(), "Three", 100),
        ] {
            let (status, saved, sent) = send(app, method, &uri, body).await;
            assert_eq!(status, StatusCode::OK, "{saved}");
            assert_eq!(sent, plus_read_back(pool, 2), "{saved}");
            let v: Value = serde_json::from_str(&saved).unwrap();
            assert_eq!(
                (&v["title"], &v["doubled"]),
                (&title.into(), &doubled.into())
            );
            if pool.dialect().kind() == DialectKind::Postgres {
                assert_eq!(v["slug"], title.to_lowercase(), "{saved}");
            }
            let (_, read, _) = send(app, Method::GET, &uri, "").await;
            assert_eq!(saved, read);
        }
    }
}

/// An audited write records the row it returns, not one it reads back.
async fn an_audited_write_records_the_row_it_wrote(pool: &Pool) {
    let fields = &["id", "title", "state", "qty", "doubled", "at"];
    let app = ViewSet::for_model(Audited::SCHEMA, fields)
        .allow_anonymous()
        .router("/a", pool.clone());
    // MySQL reads back twice: for the entry and for the answer.
    let read_backs = 2 * plus_read_back(pool, 0);
    let body = r#"{"title":"T","qty":4,"at":"2026-02-28T10:11:12.123456Z"}"#;
    let (status, made, sent) = send(&app, Method::POST, "/a", body).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(sent, 2 + read_backs, "INSERT, entry");
    let v: Value = serde_json::from_str(&made).unwrap();
    let uri = format!("/a/{}", v["id"]);
    let (status, saved, sent) = send(&app, Method::PATCH, &uri, r#"{"qty":5}"#).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(sent, 3 + read_backs, "locked read, UPDATE, entry");

    let id = v["id"].to_string();
    let log = rustango::orm::audit::fetch_for_entity(pool, "stmt_audited", &id)
        .await
        .unwrap();
    // Newest first; an earlier run may have left entries of its own.
    let newest = log.iter().take(2);
    let mut seen: Vec<_> = newest.map(|e| (&e.operation[..], &e.changes)).collect();
    seen.sort_by_key(|(op, _)| *op);
    let row = |qty: i32| {
        serde_json::json!({
            "title": "T", "state": "draft", "qty": qty, "doubled": qty * 2,
            "at": "2026-02-28T10:11:12.123456Z",
        })
    };
    assert_eq!(seen, [("create", &row(4)), ("update", &row(5))]);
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
        a_create_answers_the_row_it_wrote,
        an_update_answers_the_row_it_wrote,
        an_audited_write_records_the_row_it_wrote,
    ],
}
