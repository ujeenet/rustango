//! Template views bind form, filter and FK-display values by field type, not as text.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "template_views"
))]

use axum::Router;
use chrono::{DateTime, NaiveDate, Utc};
use rustango::core::{Filter, Op, SqlValue, WhereExpr};
use rustango::prelude::*;
use rustango::templates::extensions;
#[cfg(feature = "sqlite")]
use rustango::templates::views::BulkActionFn;
use rustango::testkit::matrix;
#[cfg(feature = "sqlite")]
use rustango::testkit::matrix::Backend;
use serde_json::json;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::sql::{Auto, ForeignKey, Pool};
use rustango::templates::views::{CreateView, DeleteView, DetailView, ListView, UpdateView};
use rustango::{sql, tri_dialect_test, Model};
use tera::Tera;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "tv1915_event", app = "tv1915")]
pub struct Event {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub day: NaiveDate,
    pub at: DateTime<Utc>,
    /// A public id, not a credential, despite its name.
    #[rustango(secret = false)]
    pub token: uuid::Uuid,
    pub meta: serde_json::Value,
    pub done: bool,
    pub author_id: i64,
    #[rustango(max_length = 32)]
    pub note: Option<String>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "tv1915_tag", app = "tv1915", display = "name")]
pub struct Tag {
    #[rustango(primary_key, max_length = 64)]
    pub code: String,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "tv1915_pin", app = "tv1915")]
pub struct Pin {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub tag: ForeignKey<Tag, String, rustango::col!(Tag::code)>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "tv1915_label", app = "tv1915")]
pub struct Label {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(unique, max_length = 32)]
    pub code: String,
}

/// A composite UNIQUE: no single field to blame for a clash.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tv2073_slot", app = "tv1915", unique_together = "day, hour")]
pub struct Slot {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 16)]
    pub day: String,
    pub hour: i64,
}

/// `fresh_table` skips composite-unique indexes, so render Slot's here.
async fn slot_unique_index(pool: &Pool) {
    use rustango::migrate::{render_changes_split_with_dialect, SchemaChange, SchemaSnapshot};
    let change = SchemaChange::CreateIndex {
        name: "uq_tv2073_slot_day_hour".into(),
        table: Slot::SCHEMA.table.into(),
        columns: vec!["day".into(), "hour".into()],
        unique: true,
        method: "btree".into(),
        where_clause: None,
        include: Vec::new(),
    };
    let snap = SchemaSnapshot::from_models(&[]);
    let sql = render_changes_split_with_dialect(&[change], &snap, pool.dialect())
        .expect("render the slot index");
    for stmt in sql.immediate {
        sql::raw_execute_pool(&stmt, Vec::new(), pool)
            .await
            .expect("create the slot index");
    }
}

/// A Rust-filled v7 PK.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tv1725_doc", app = "tv1915")]
pub struct Doc {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<uuid::Uuid>,
    #[rustango(max_length = 32)]
    pub name: String,
}

/// `auto_now` beside `auto_now_add`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tv2527_memo", app = "tv1915")]
pub struct Memo {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

/// The form views write only their allow-list.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tv1136_story", app = "tv1915")]
pub struct Story {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
    #[rustango(max_length = 32)]
    pub note: Option<String>,
    pub featured: bool,
    pub owner_id: Option<i64>,
}

/// Listed fields with a column default.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tv1402_badge", app = "tv1915")]
pub struct Badge {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(max_length = 16, default = "'bronze'")]
    pub tier: String,
    #[rustango(default = "3")]
    pub rank: i64,
}

/// Columns named apart from their fields.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tv_note", app = "tv1915")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(column = "writer_id")]
    pub writer: i64,
    #[rustango(column = "body_text", max_length = 32)]
    pub body: String,
}

const STORY_FIELDS: &[&str] = &["title", "note", "featured"];
const EVENT_FIELDS: &[&str] = &["day", "at", "token", "meta", "done", "author_id", "note"];

// Route names the form views redirect to, and the list links with.
rustango::register_url!("tvnamed-event", "/events/{id}");
rustango::register_url!("tvnamed-event-edit", "/events/{pk}/edit");
rustango::register_url!("tvnamed-event-note", "/notes/{note}");
rustango::register_url!("tvnamed-tag", "/tags/{code}");
rustango::register_url!("tvnamed-rest", "/{*note}");
rustango::register_url!("tvnamed-doc", "/docs/{id}");

const CSRF: &str = "tv1915-csrf-token-tv1915-csrf-token-tv1915x";
const UUID_A: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
const FORM: &str = "application/x-www-form-urlencoded";

async fn setup(pool: &Pool) {
    matrix::drop_table(pool, Pin::SCHEMA.table).await;
    matrix::fresh_table::<Event>(pool).await;
    matrix::fresh_table::<Tag>(pool).await;
    matrix::fresh_table::<Pin>(pool).await;
    matrix::fresh_table::<Label>(pool).await;
    matrix::fresh_table::<Slot>(pool).await;
    slot_unique_index(pool).await;
    matrix::fresh_table::<Doc>(pool).await;
    matrix::fresh_table::<Memo>(pool).await;
    matrix::fresh_table::<Story>(pool).await;
    matrix::fresh_table::<Badge>(pool).await;
    matrix::fresh_table::<Note>(pool).await;
}

fn app(pool: &Pool) -> Router {
    let mut t = extensions::html_tera();
    t.add_raw_templates(vec![
        ("form.html", "form {{ form.errors | json_encode() | safe }}"),
        ("list.html", "rows={{ object_list | length }}"),
        (
            "links.html",
            "{% for e in object_list %}{{ url(name='tvnamed-event', id=e.id) }};{% endfor %}",
        ),
        (
            "notes.html",
            "{% for r in object_list %}{{ r.body }};{% endfor %}",
        ),
        ("detail.html", "event"),
        (
            "pins.html",
            r#"{% for r in object_list %}{{ r.tag_display | default(value="-") }};{% endfor %}"#,
        ),
    ])
    .unwrap();
    let t = Arc::new(t);
    CreateView::for_model(Event::SCHEMA, EVENT_FIELDS)
        .allow_anonymous()
        .template("form.html")
        .success_url("/events")
        .router("/events", t.clone(), pool.clone())
        .merge(
            UpdateView::for_model(Event::SCHEMA, EVENT_FIELDS)
                .allow_anonymous()
                .template("form.html")
                .success_url("/events")
                .router("/events", t.clone(), pool.clone()),
        )
        .merge(
            ListView::for_model(Event::SCHEMA)
                .allow_anonymous()
                .template("list.html")
                .filter_fields(&["author_id", "done", "token", "day", "note", "at"])
                .search_fields(&["note"])
                .router("/events", t.clone(), pool.clone()),
        )
        .merge(
            DeleteView::for_model(Event::SCHEMA)
                .allow_anonymous()
                .template("detail.html")
                .success_url("/events")
                .router("/events", t.clone(), pool.clone()),
        )
        .merge(
            DetailView::for_model(Event::SCHEMA)
                .allow_anonymous()
                .template("detail.html")
                .router("/ev", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Label::SCHEMA, &["code"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/labels")
                .router("/labels", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Slot::SCHEMA, &["day", "hour"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/slots")
                .router("/slots", t.clone(), pool.clone()),
        )
        .merge(
            UpdateView::for_model(Slot::SCHEMA, &["day", "hour"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/slots")
                .router("/slots", t.clone(), pool.clone()),
        )
        .merge(
            UpdateView::for_model(Label::SCHEMA, &["code"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/labels")
                .router("/labels", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Label::SCHEMA, &["code"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/labels/{id}")
                .router("/rlabels", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Tag::SCHEMA, &["code", "name"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/tags")
                .router("/tags", t.clone(), pool.clone()),
        )
        .merge(
            DeleteView::for_model(Tag::SCHEMA)
                .allow_anonymous()
                .template("detail.html")
                .success_url("/tags")
                .router("/tags", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Doc::SCHEMA, &["name"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/docs")
                .router("/docs", t.clone(), pool.clone()),
        )
        .merge(
            UpdateView::for_model(Memo::SCHEMA, &["title"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/memos")
                .router("/memos", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Story::SCHEMA, STORY_FIELDS)
                .allow_anonymous()
                .template("form.html")
                .success_url("/stories")
                .router("/stories", t.clone(), pool.clone()),
        )
        .merge(
            UpdateView::for_model(Story::SCHEMA, STORY_FIELDS)
                .allow_anonymous()
                .template("form.html")
                .success_url("/stories")
                .router("/stories", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Badge::SCHEMA, &["name", "tier", "rank"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/badges")
                .router("/badges", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Event::SCHEMA, EVENT_FIELDS)
                .allow_anonymous()
                .template("form.html")
                .success_url("/ev/{pk}/{day}/{done}/{token}/{author_id}")
                .router("/tevents", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Event::SCHEMA, EVENT_FIELDS)
                .allow_anonymous()
                .template("form.html")
                .success_url("/ev/{note}")
                .router("/nevents", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Tag::SCHEMA, &["code", "name"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/tags/{pk}")
                .router("/ptags", t.clone(), pool.clone()),
        )
        .merge(
            ListView::for_model(Tag::SCHEMA)
                .allow_anonymous()
                .template("list.html")
                .bulk_actions(true)
                .router("/btags", t.clone(), pool.clone()),
        )
        .merge(
            ListView::for_model(Pin::SCHEMA)
                .allow_anonymous()
                .template("pins.html")
                .with_fk_display(true)
                .router("/pins", t.clone(), pool.clone()),
        )
        .merge(
            UpdateView::for_model(Event::SCHEMA, &["at"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/events")
                .router("/ats", t.clone(), pool.clone()),
        )
        .merge(
            ListView::for_model(Note::SCHEMA)
                .allow_anonymous()
                .template("notes.html")
                .filter_fields(&["writer_id"])
                .search_fields(&["body_text"])
                .ordering_fields(&["body_text"])
                .router("/colnotes", t.clone(), pool.clone()),
        )
        .merge(named_app(pool, t))
}

/// Views that redirect and link by route name.
fn named_app(pool: &Pool, t: Arc<Tera>) -> Router {
    CreateView::for_model(Event::SCHEMA, EVENT_FIELDS)
        .allow_anonymous()
        .template("form.html")
        .success_url("tvnamed-event")
        .router("/nmevents", t.clone(), pool.clone())
        .merge(
            UpdateView::for_model(Event::SCHEMA, EVENT_FIELDS)
                .allow_anonymous()
                .template("form.html")
                .success_url("tvnamed-event-edit")
                .router("/nmevents", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Event::SCHEMA, EVENT_FIELDS)
                .allow_anonymous()
                .template("form.html")
                .success_url("tvnamed-event-note")
                .router("/nnevents", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Tag::SCHEMA, &["code", "name"])
                .allow_anonymous()
                .template("form.html")
                .success_url("tvnamed-tag")
                .router("/ntags", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Event::SCHEMA, EVENT_FIELDS)
                .allow_anonymous()
                .template("form.html")
                .success_url("tvnamed-rest")
                .router("/wevents", t.clone(), pool.clone()),
        )
        .merge(
            CreateView::for_model(Doc::SCHEMA, &["name"])
                .allow_anonymous()
                .template("form.html")
                .success_url("tvnamed-doc")
                .router("/ndocs", t.clone(), pool.clone()),
        )
        .merge(
            ListView::for_model(Event::SCHEMA)
                .allow_anonymous()
                .template("links.html")
                .router("/nlist", t, pool.clone()),
        )
}

/// A form POST's status and `Location`.
async fn post_location(pool: &Pool, uri: &str, body: &str) -> (StatusCode, String) {
    let resp = app(pool)
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header(header::CONTENT_TYPE, FORM)
                .header(header::COOKIE, format!("rustango_csrf={CSRF}"))
                .body(Body::from(format!("_csrf={CSRF}&{body}")))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .map_or_else(String::new, |v| v.to_str().unwrap().to_owned());
    (resp.status(), location)
}

/// `success_url` placeholders of any type are read from the saved row on
/// every backend; one that cannot be filled redirects, never a 500 after the save.
async fn create_view_fills_typed_placeholders(pool: &Pool) {
    let (status, to) = post_location(pool, "/tevents/new", &form("2026-09-29", 7, true)).await;
    assert!(status.is_redirection(), "{status} {to}");
    let pk = *events(pool).await[0].id.get().expect("pk");
    assert_eq!(to, format!("/ev/{pk}/2026-09-29/true/{UUID_A}/7"));
    let (status, to) = post_location(pool, "/nevents/new", &form("2026-09-30", 7, true)).await;
    assert!(status.is_redirection(), "a NULL placeholder: {status} {to}");
    assert_eq!(to, "/ev/");
    assert_eq!(events(pool).await.len(), 2, "each create saved once");
    let (status, to) = post_location(pool, "/ptags/new", "code=go&name=Go").await;
    assert!(status.is_redirection(), "{status} {to}");
    assert_eq!(to, "/tags/go", "the natural pk as written");
}

/// A route-name `success_url` redirects to the saved row's page; a param
/// the row cannot fill is a 500, never a raw name in `Location`.
async fn success_url_by_name_fills_from_the_row(pool: &Pool) {
    let (status, to) = post_location(pool, "/nmevents/new", &form("2026-10-01", 3, false)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "create: {to}");
    let pk = *events(pool).await[0].id.get().expect("pk");
    assert_eq!(to, format!("/events/{pk}"), "`{{id}}` is the new row's pk");
    let edit = format!("/nmevents/{pk}/edit");
    let (status, to) = post_location(pool, &edit, &form("2026-10-02", 3, false)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "update: {to}");
    assert_eq!(to, format!("/events/{pk}/edit"));
    let (status, to) = post_location(pool, "/ntags/new", "code=a%2Fb&name=Go").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/tags/a%2Fb")
    );
    let (status, to) = post_location(pool, "/nnevents/new", &form("2026-10-03", 3, false)).await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a NULL param: {to}"
    );
    assert_eq!(to, "", "no Location on a 500");
}

/// A filled name never leaves the site; a uuid key fills `{id}`.
async fn success_url_by_name_stays_on_the_site(pool: &Pool) {
    let evil = format!("{}&note=%2Fevil.example%2Fx", form("2026-10-06", 3, false));
    let (status, to) = post_location(pool, "/wevents/new", &evil).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "off-site: {to}");
    assert_eq!(to, "", "no Location to another host");
    let ok = format!("{}&note=a%2Fb", form("2026-10-07", 3, false));
    let (status, to) = post_location(pool, "/wevents/new", &ok).await;
    assert_eq!((status, to.as_str()), (StatusCode::SEE_OTHER, "/a/b"));
    let (status, to) = post_location(pool, "/ndocs/new", "name=d").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let doc = Doc::objects().fetch(pool).await.expect("docs").remove(0);
    assert_eq!(to, format!("/docs/{}", doc.id.get().expect("uuid pk")));
}

/// An unregistered name, or a param an update cannot fill, refuses to mount.
async fn a_bad_success_url_name_refuses_to_mount(pool: &Pool) {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let t = Arc::new(extensions::html_tera());
    let create = |spec: &'static str| {
        let (t, pool) = (t.clone(), pool.clone());
        catch_unwind(AssertUnwindSafe(move || {
            CreateView::for_model(Event::SCHEMA, EVENT_FIELDS)
                .allow_anonymous()
                .success_url(spec)
                .router("/x", t, pool)
        }))
        .is_ok()
    };
    assert!(!create("tvnamed-nope"), "an unknown name");
    assert!(!create("https://evil.example/x"), "an off-site URL");
    assert!(create("/events"), "a path");
    assert!(create("tvnamed-event-note"), "a field param on a create");
    let update = catch_unwind(AssertUnwindSafe(|| {
        UpdateView::for_model(Event::SCHEMA, EVENT_FIELDS)
            .allow_anonymous()
            .success_url("tvnamed-event-note")
            .router("/x", t.clone(), pool.clone())
    }));
    assert!(update.is_err(), "an update knows only the pk");
}

/// `url()` in a list template links every row by name.
async fn list_template_links_rows_by_name(pool: &Pool) {
    for day in ["2026-10-04", "2026-10-05"] {
        let (status, to) = post_location(pool, "/events/new", &form(day, 3, false)).await;
        assert!(status.is_redirection(), "{status} {to}");
    }
    let (status, body) = send(pool, Method::GET, "/nlist", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for e in events(pool).await {
        let pk = e.id.get().expect("pk");
        assert!(body.contains(&format!("/events/{pk};")), "{body}");
    }
}

async fn send(pool: &Pool, method: Method, uri: &str, body: &str) -> (StatusCode, String) {
    let resp = app(pool)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, FORM)
                .header(header::COOKIE, format!("rustango_csrf={CSRF}"))
                .body(Body::from(format!("_csrf={CSRF}&{body}")))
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

fn form(day: &str, author: i64, done: bool) -> String {
    format!(
        "day={day}&at=2026-09-29T10%3A30%3A00Z&token={UUID_A}\
         &meta=%7B%22k%22%3A1%7D&done={done}&author_id={author}"
    )
}

async fn events(pool: &Pool) -> Vec<Event> {
    Event::objects().fetch(pool).await.expect("fetch")
}

async fn create_and_update_bind_typed_values(pool: &Pool) {
    let (status, body) = send(
        pool,
        Method::POST,
        "/events/new",
        &form("2026-09-29", 7, true),
    )
    .await;
    assert!(status.is_redirection(), "create: {status} {body}");
    let rows = events(pool).await;
    assert_eq!(rows.len(), 1);
    let e = &rows[0];
    assert_eq!(e.day.to_string(), "2026-09-29");
    assert_eq!(e.at.to_rfc3339(), "2026-09-29T10:30:00+00:00");
    assert_eq!(e.token.to_string(), UUID_A);
    assert_eq!(e.meta, json!({"k": 1}));
    assert!(e.done);

    let pk = *e.id.get().expect("pk");
    let uri = format!("/events/{pk}/edit");
    let (status, body) = send(pool, Method::POST, &uri, &form("2026-10-01", 8, false)).await;
    assert!(status.is_redirection(), "update: {status} {body}");
    let e = &events(pool).await[0];
    assert_eq!(e.day.to_string(), "2026-10-01");
    assert_eq!(e.author_id, 8);
    assert!(!e.done);
}

async fn list_filters_bind_typed_values(pool: &Pool) {
    for (day, author, done) in [("2026-09-29", 7, true), ("2026-09-30", 9, false)] {
        let (status, body) =
            send(pool, Method::POST, "/events/new", &form(day, author, done)).await;
        assert!(status.is_redirection(), "seed: {status} {body}");
    }
    for (uri, want) in [
        ("/events?author_id=7", "rows=1"),
        ("/events?done=true", "rows=1"),
        ("/events?done=false", "rows=1"),
        ("/events?day=2026-09-30", "rows=1"),
        (&*format!("/events?token={UUID_A}"), "rows=2"),
        // Empty and unparsable values are ignored, not `= NULL` / `true`.
        ("/events?note=", "rows=2"),
        ("/events?done=banana", "rows=2"),
        ("/events?done=on", "rows=1"),
        ("/events?at=2020-01-01%2000%3A00%3A00", "rows=0"),
        ("/events?at=2026-09-29%2010%3A30%3A00", "rows=2"),
    ] {
        let (status, body) = send(pool, Method::GET, uri, "").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body, want, "{uri}");
    }
}

/// Postgres refuses a NUL byte in text, so every backend answers 400, not 500.
async fn a_nul_byte_in_a_list_filter_or_search_is_400(pool: &Pool) {
    for uri in ["/events?note=a%00b", "/events?search=a%00b"] {
        let (status, body) = send(pool, Method::GET, uri, "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    }
}

/// A create or update form value with a NUL byte is a 400 on every backend; nothing is written.
async fn a_nul_byte_in_a_form_is_400(pool: &Pool) {
    let bad = format!("{}&note=a%00b", form("2026-09-29", 7, true));
    let (status, body) = send(pool, Method::POST, "/events/new", &bad).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "create: {body}");
    assert!(events(pool).await.is_empty(), "create wrote");
    let ok = format!("{}&note=n", form("2026-09-29", 7, true));
    let (status, body) = send(pool, Method::POST, "/events/new", &ok).await;
    assert!(status.is_redirection(), "{status} {body}");
    let pk = *events(pool).await[0].id.get().expect("pk");
    let uri = format!("/events/{pk}/edit");
    let (status, body) = send(pool, Method::POST, &uri, &bad).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "update: {body}");
    assert_eq!(
        events(pool).await[0].note.as_deref(),
        Some("n"),
        "update wrote"
    );
}

/// A NUL byte in a `delete_selected` string PK is a 400; nothing is deleted.
async fn a_nul_byte_in_a_bulk_action_is_400(pool: &Pool) {
    let tag = Tag {
        code: "go".into(),
        name: "Go".into(),
    };
    tag.insert(pool).await.expect("tag");
    let form = "action=delete_selected&_selected_action=go&_selected_action=go%00x";
    let (status, body) = send(pool, Method::POST, "/btags", form).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(Tag::objects().fetch(pool).await.expect("tags").len(), 1);
}

/// A JSON field value holding the escape `\u0000` is refused (Postgres jsonb
/// cannot store it); nothing is written.
async fn a_nul_escape_in_a_json_field_is_refused(pool: &Pool) {
    let bad = form("2026-09-29", 7, true).replace(
        "meta=%7B%22k%22%3A1%7D",
        "meta=%7B%22k%22%3A%22a%5Cu0000b%22%7D",
    );
    let (status, body) = send(pool, Method::POST, "/events/new", &bad).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("NUL"), "{body}");
    assert!(events(pool).await.is_empty(), "create wrote");
}

/// A string PK that looks like a UUID must bind as text, not uuid.
async fn fk_display_binds_the_target_pk_type(pool: &Pool) {
    let tag = Tag {
        code: UUID_A.into(),
        name: "Rust".into(),
    };
    tag.insert(pool).await.expect("tag");
    let mut pin = Pin {
        id: Auto::Unset,
        tag: ForeignKey::new(UUID_A.to_owned()),
    };
    pin.insert(pool).await.expect("pin");
    let (status, body) = send(pool, Method::GET, "/pins", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "Rust;");
}

/// A URL PK that does not parse as the PK type is a 404, not a PG cast 500.
async fn garbage_url_pk_is_a_404(pool: &Pool) {
    let (status, body) = send(pool, Method::GET, "/ev/not-a-number", "").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = send(
        pool,
        Method::POST,
        "/events/abc/edit",
        &form("2026-10-01", 1, true),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    for (method, uri) in [
        (Method::GET, "/events/abc/edit"),
        (Method::GET, "/events/abc/delete"),
        (Method::POST, "/events/abc/delete"),
    ] {
        let (status, body) = send(pool, method.clone(), uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {body}");
    }
}

/// `?page=i64::MAX` never overflows: the ListView refuses it past its offset
/// cap, the ORM pages it as empty.
async fn huge_page_is_an_empty_page(pool: &Pool) {
    let (status, body) = send(
        pool,
        Method::POST,
        "/events/new",
        &form("2026-09-29", 7, true),
    )
    .await;
    assert!(status.is_redirection(), "seed: {status} {body}");
    let (status, body) = send(pool, Method::GET, &format!("/events?page={}", i64::MAX), "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (rows, total) = Event::objects()
        .paginate(i64::MAX, 20, pool)
        .await
        .expect("paginate");
    assert_eq!((rows.len(), total), (0, 1));
    assert!(Event::for_page(i64::MAX, 20, pool)
        .await
        .expect("for_page")
        .is_empty());
}

/// A duplicate unique value re-renders the form with a field error,
/// without the driver text.
async fn a_duplicate_create_is_a_form_error(pool: &Pool) {
    let (status, body) = send(pool, Method::POST, "/labels/new", "code=rs").await;
    assert!(status.is_redirection(), "first create: {status} {body}");
    let (status, body) = send(pool, Method::POST, "/labels/new", "code=rs").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body, r#"form {"code":"a row with this value already exists"}"#,
        "{body}"
    );
    let (status, body) = send(pool, Method::POST, "/tags/new", "code=go&name=Go").await;
    assert!(status.is_redirection(), "first tag: {status} {body}");
    let (status, body) = send(pool, Method::POST, "/tags/new", "code=go&name=G2").await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "natural pk: {body}"
    );
    assert!(body.contains(r#""code":"a row with this value"#), "{body}");
    // The RETURNING path (`{id}` in `success_url`) maps it the same way.
    let (status, body) = send(pool, Method::POST, "/rlabels/new", "code=rs").await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "returning: {body}"
    );
    assert!(body.contains(r#""code":"a row with this value"#), "{body}");
}

/// UpdateView answers a taken unique value with a form error, not a 500.
async fn a_duplicate_update_is_a_form_error(pool: &Pool) {
    for code in ["rs", "go"] {
        let (status, body) = send(pool, Method::POST, "/labels/new", &format!("code={code}")).await;
        assert!(status.is_redirection(), "seed {code}: {status} {body}");
    }
    let go = Label::objects()
        .filter("code", "go")
        .fetch(pool)
        .await
        .expect("labels")[0]
        .id
        .get()
        .copied()
        .expect("pk");
    let edit = format!("/labels/{go}/edit");
    let (status, body) = send(pool, Method::POST, &edit, "code=rs").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body, r#"form {"code":"a row with this value already exists"}"#,
        "{body}"
    );
    // Keeping its own value is not a duplicate.
    let (status, body) = send(pool, Method::POST, &edit, "code=go").await;
    assert!(status.is_redirection(), "own value: {status} {body}");
}

/// A composite-UNIQUE clash is a form-wide error on create and update.
async fn a_composite_unique_clash_is_a_form_wide_error(pool: &Pool) {
    let all = r#"form {"__all__":"a row with this value already exists"}"#;
    for form in ["day=mon&hour=9", "day=mon&hour=10"] {
        let (status, body) = send(pool, Method::POST, "/slots/new", form).await;
        assert!(status.is_redirection(), "seed {form}: {status} {body}");
    }
    let (status, body) = send(pool, Method::POST, "/slots/new", "day=mon&hour=9").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "create: {body}");
    assert_eq!(body, all, "create");
    let ten = Slot::objects()
        .filter("hour", 10_i64)
        .fetch(pool)
        .await
        .expect("slots")[0]
        .id
        .get()
        .copied()
        .expect("pk");
    let edit = format!("/slots/{ten}/edit");
    let (status, body) = send(pool, Method::POST, &edit, "day=mon&hour=9").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "update: {body}");
    assert_eq!(body, all, "update");
}

/// CreateView inserts a natural PK from the form and fills a v7 one.
async fn create_view_writes_natural_and_v7_pks(pool: &Pool) {
    let (status, body) = send(pool, Method::POST, "/tags/new", "code=go&name=Go").await;
    assert!(status.is_redirection(), "natural pk: {status} {body}");
    let tags: Vec<Tag> = Tag::objects().fetch(pool).await.expect("tags");
    assert_eq!(tags.len(), 1);
    assert_eq!((tags[0].code.as_str(), tags[0].name.as_str()), ("go", "Go"));

    let (status, body) = send(pool, Method::POST, "/docs/new", "name=D").await;
    assert!(status.is_redirection(), "v7 pk: {status} {body}");
    let docs: Vec<Doc> = Doc::objects().fetch(pool).await.expect("docs");
    assert_eq!(docs.len(), 1);
    let id = *docs[0].id.get().expect("pk");
    assert_eq!(id.get_version_num(), 7, "{id}");
}

/// UpdateView restamps `auto_now` and leaves `auto_now_add`.
async fn update_view_restamps_auto_now(pool: &Pool) {
    use rustango::core::Assignment;
    use rustango::core::UpdateQuery;
    let mut memo = Memo {
        id: Auto::Unset,
        title: "a".into(),
        created_at: Auto::Unset,
        updated_at: Auto::Unset,
    };
    memo.insert(pool).await.expect("seed");
    let id = *memo.id.get().expect("pk");
    let old = DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let age = UpdateQuery::new(
        Memo::SCHEMA,
        vec![
            Assignment::new("created_at", SqlValue::DateTime(old)),
            Assignment::new("updated_at", SqlValue::DateTime(old)),
        ],
        WhereExpr::Predicate(Filter::new("id", Op::Eq, SqlValue::I64(id))),
    );
    sql::update_pool(&age, pool).await.expect("age the row");

    let (status, body) = send(pool, Method::POST, &format!("/memos/{id}/edit"), "title=b").await;
    assert!(status.is_redirection(), "{status} {body}");
    let memos: Vec<Memo> = Memo::objects().fetch(pool).await.expect("memos");
    assert_eq!(memos[0].title, "b");
    assert_eq!(memos[0].created_at.get(), Some(&old), "auto_now_add moved");
    assert!(memos[0].updated_at.get() > Some(&old), "auto_now stale");
}

/// A UUID key the column default writes as TEXT, not a bound BLOB.
#[cfg(feature = "sqlite")]
#[derive(Model, Debug, Clone)]
#[rustango(table = "tv_textkey", app = "tv1915")]
pub struct TextKey {
    #[rustango(primary_key, auto_uuid, default = "(lower(hex(randomblob(16))))")]
    pub id: Auto<uuid::Uuid>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Detail, update, delete and a bulk action find a TEXT-stored UUID key on SQLite.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_text_uuid_key_is_found_by_every_view() {
    let pool = Backend::Sqlite.pool().await.expect("sqlite");
    matrix::fresh_table::<TextKey>(&pool).await;
    let names = || async {
        TextKey::objects()
            .values_list_flat("name")
            .fetch::<String>(&pool)
            .await
            .expect("names")
    };

    let mut t = Tera::default();
    t.add_raw_templates(vec![("t.html", "ok"), ("form.html", "form")])
        .unwrap();
    let t = Arc::new(t);
    let rename: BulkActionFn = Arc::new(|pool, pks| {
        let pks = pks.to_vec();
        Box::pin(async move {
            TextKey::objects()
                .filter("id__in", SqlValue::List(pks))
                .update()
                .set("name", "c")
                .execute_on(pool)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    });
    let app = DetailView::for_model(TextKey::SCHEMA)
        .allow_anonymous()
        .template("t.html")
        .router("/tk", t.clone(), pool.clone())
        .merge(
            CreateView::for_model(TextKey::SCHEMA, &["name"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/tk")
                .router("/tk", t.clone(), pool.clone()),
        )
        .merge(
            UpdateView::for_model(TextKey::SCHEMA, &["name"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/tk")
                .router("/tk", t.clone(), pool.clone()),
        )
        .merge(
            ListView::for_model(TextKey::SCHEMA)
                .allow_anonymous()
                .template("t.html")
                .bulk_actions(true)
                .action("rename", "Rename", rename)
                .router("/tk", t.clone(), pool.clone()),
        )
        .merge(
            DeleteView::for_model(TextKey::SCHEMA)
                .allow_anonymous()
                .template("t.html")
                .success_url("/tk")
                .router("/tk", t, pool.clone()),
        );
    let call = |method: Method, uri: String, body: String| {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, FORM)
            .header(header::COOKIE, format!("rustango_csrf={CSRF}"))
            .body(Body::from(format!("_csrf={CSRF}&{body}")))
            .unwrap();
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap().status() }
    };

    let status = call(Method::POST, "/tk/new".into(), "name=a".into()).await;
    assert!(status.is_redirection(), "create: {status}");
    let key: String = TextKey::objects()
        .values_list_flat("id")
        .fetch::<String>(&pool)
        .await
        .expect("read key")
        .remove(0);
    assert_eq!(key.len(), 32, "the default stores text: {key}");
    let status = call(Method::GET, format!("/tk/{key}"), String::new()).await;
    assert_eq!(status, StatusCode::OK, "detail");
    let status = call(Method::GET, format!("/tk/{key}/edit"), String::new()).await;
    assert_eq!(status, StatusCode::OK, "edit form");
    let status = call(Method::POST, format!("/tk/{key}/edit"), "name=b".into()).await;
    assert!(status.is_redirection(), "edit: {status}");
    assert_eq!(names().await, ["b"], "the edit did not reach the row");
    let form = format!("action=rename&_selected_action={key}");
    let status = call(Method::POST, "/tk".into(), form).await;
    assert!(status.is_redirection(), "bulk action: {status}");
    assert_eq!(names().await, ["c"], "the bulk action missed the row");
    let status = call(Method::GET, format!("/tk/{key}/delete"), String::new()).await;
    assert_eq!(status, StatusCode::OK, "delete confirm");
    let status = call(Method::POST, format!("/tk/{key}/delete"), String::new()).await;
    assert!(status.is_redirection(), "delete: {status}");
    let live = TextKey::objects()
        .filter("deleted_at__isnull", true)
        .count(&pool)
        .await
        .expect("count");
    assert_eq!(live, 0, "the row was not deleted");
}

/// A TEXT-stored UUID key is found under any spelling the parser accepts.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_text_uuid_key_matches_any_spelling() {
    let pool = Backend::Sqlite.pool().await.expect("sqlite");
    matrix::fresh_table::<TextKey>(&pool).await;
    let mut t = Tera::default();
    t.add_raw_templates(vec![("t.html", "ok"), ("form.html", "form")])
        .unwrap();
    let t = Arc::new(t);
    let app = DetailView::for_model(TextKey::SCHEMA)
        .allow_anonymous()
        .template("t.html")
        .router("/tk", t.clone(), pool.clone())
        .merge(
            CreateView::for_model(TextKey::SCHEMA, &["name"])
                .allow_anonymous()
                .template("form.html")
                .success_url("/tk")
                .router("/tk", t, pool.clone()),
        );
    let status = post_form(&app, "/tk/new", "name=a").await;
    assert!(status.is_redirection(), "create: {status}");
    let key = TextKey::objects()
        .values_list_flat("id")
        .fetch::<String>(&pool)
        .await
        .expect("read key")
        .remove(0);
    let u = uuid::Uuid::parse_str(&key).expect("uuid");
    let upper = u.hyphenated().to_string().to_uppercase();
    for spelling in [upper, u.braced().to_string(), u.hyphenated().to_string()] {
        let req = Request::builder()
            .uri(format!("/tk/{spelling}"))
            .body(Body::empty())
            .unwrap();
        let status = app.clone().oneshot(req).await.unwrap().status();
        assert_eq!(status, StatusCode::OK, "detail by {spelling}");
    }
}

#[cfg(feature = "sqlite")]
async fn post_form(app: &Router, uri: &str, body: &str) -> StatusCode {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, FORM)
        .header(header::COOKIE, format!("rustango_csrf={CSRF}"))
        .body(Body::from(format!("_csrf={CSRF}&{body}")))
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[cfg(feature = "sqlite")]
fn mine_only() -> WhereExpr {
    WhereExpr::Predicate(Filter::new("mine", Op::Eq, SqlValue::Bool(true)))
}

/// One UUID may be stored twice on SQLite, once as BLOB and once as TEXT.
#[cfg(feature = "sqlite")]
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "tv_sharedkey",
    app = "tv1915",
    global_scope(name = "mine", apply = mine_only)
)]
pub struct SharedKey {
    #[rustango(primary_key, auto_uuid, default = "(lower(hex(randomblob(16))))")]
    pub id: Auto<uuid::Uuid>,
    #[rustango(max_length = 32)]
    pub name: String,
    pub mine: bool,
}

/// A scoped bulk action never reaches a hidden row that shares a visible row's UUID.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_bulk_action_skips_a_hidden_row_sharing_the_uuid() {
    let pool = Backend::Sqlite.pool().await.expect("sqlite");
    let mut t = Tera::default();
    t.add_raw_templates(vec![("t.html", "ok"), ("form.html", "form")])
        .unwrap();
    let t = Arc::new(t);
    // Unscoped on purpose: only the key narrowing protects the hidden row.
    let rename: BulkActionFn = Arc::new(|pool, pks| {
        let pks = pks.to_vec();
        Box::pin(async move {
            SharedKey::objects()
                .without_global_scopes()
                .filter("id__in", SqlValue::List(pks))
                .update()
                .set("name", "hit")
                .execute_on(pool)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    });
    let app = CreateView::for_model(SharedKey::SCHEMA, &["name", "mine"])
        .allow_anonymous()
        .template("form.html")
        .success_url("/sk")
        .router("/sk", t.clone(), pool.clone())
        .merge(
            ListView::for_model(SharedKey::SCHEMA)
                .allow_anonymous()
                .template("t.html")
                .bulk_actions(true)
                .action("rename", "Rename", rename)
                .router("/sk", t, pool.clone()),
        );
    let hidden = || async {
        SharedKey::objects()
            .without_global_scopes()
            .filter("mine", false)
            .values_list_flat("name")
            .fetch::<String>(&pool)
            .await
            .expect("hidden rows")
    };

    // The hidden row holds the TEXT form, then the BLOB form.
    for text_is_hidden in [true, false] {
        matrix::fresh_table::<SharedKey>(&pool).await;
        let status = post_form(&app, "/sk/new", "name=text&mine=true").await;
        assert!(status.is_redirection(), "create: {status}");
        let key = SharedKey::objects()
            .values_list_flat("id")
            .fetch::<String>(&pool)
            .await
            .expect("read key")
            .remove(0);
        assert_eq!(key.len(), 32, "the default stores text: {key}");
        let u = uuid::Uuid::parse_str(&key).expect("uuid");
        let mut blob = SharedKey {
            id: Auto::Set(u),
            name: "blob".into(),
            mine: text_is_hidden,
        };
        blob.insert(&pool).await.expect("blob row");
        SharedKey::objects()
            .without_global_scopes()
            .filter("name", "text")
            .update()
            .set("mine", !text_is_hidden)
            .execute_on(&pool)
            .await
            .expect("scope the text row");
        let before = hidden().await;
        assert_eq!(before.len(), 1, "one hidden row");

        for spelling in [key.clone(), u.hyphenated().to_string()] {
            let form = format!("action=rename&_selected_action={spelling}");
            post_form(&app, "/sk", &form).await;
            let form = format!("action=delete_selected&confirmed=true&_selected_action={spelling}");
            post_form(&app, "/sk", &form).await;
            let after = hidden().await;
            assert_eq!(
                after, before,
                "hidden row hit via {spelling} (text hidden: {text_is_hidden})"
            );
        }
    }
}

async fn seed_story(pool: &Pool) -> i64 {
    let mut s = Story {
        id: Auto::Unset,
        title: "a".into(),
        note: Some("keep".into()),
        featured: true,
        owner_id: Some(5),
    };
    s.insert(pool).await.expect("seed story");
    *s.id.get().expect("pk")
}

async fn story(pool: &Pool) -> Story {
    Story::objects()
        .fetch(pool)
        .await
        .expect("stories")
        .remove(0)
}

/// A posted column outside the allow-list is not written.
async fn form_views_ignore_unlisted_columns(pool: &Pool) {
    let id = seed_story(pool).await;
    let edit = format!("/stories/{id}/edit");
    let (status, body) = send(pool, Method::POST, &edit, "title=b&owner_id=99").await;
    assert!(status.is_redirection(), "update: {status} {body}");
    let s = story(pool).await;
    assert_eq!(s.title, "b");
    assert_eq!(s.owner_id, Some(5), "update mass-assigned");

    let (status, body) = send(
        pool,
        Method::POST,
        "/stories/new",
        "title=new&featured=on&owner_id=99",
    )
    .await;
    assert!(status.is_redirection(), "create: {status} {body}");
    let created = Story::objects()
        .filter("title", "new")
        .fetch(pool)
        .await
        .expect("created")
        .remove(0);
    assert!(created.featured);
    assert_eq!(created.owner_id, None, "create mass-assigned");
}

/// UpdateView keeps a listed field the POST leaves out.
async fn update_view_keeps_an_unsent_field(pool: &Pool) {
    let id = seed_story(pool).await;
    let edit = format!("/stories/{id}/edit");
    let (status, body) = send(pool, Method::POST, &edit, "title=b&featured=on").await;
    assert!(status.is_redirection(), "{status} {body}");
    let s = story(pool).await;
    assert_eq!(s.title, "b");
    assert_eq!(s.note.as_deref(), Some("keep"), "unsent field wiped");
}

/// An unticked checkbox sends nothing and still means `false`.
async fn update_view_unticked_checkbox_is_false(pool: &Pool) {
    let id = seed_story(pool).await;
    let edit = format!("/stories/{id}/edit");
    let (status, body) = send(pool, Method::POST, &edit, "title=b").await;
    assert!(status.is_redirection(), "{status} {body}");
    assert!(!story(pool).await.featured, "unticked box kept true");
}

/// A listed field the create POST leaves out takes its column default.
async fn create_view_unsent_field_takes_the_column_default(pool: &Pool) {
    let (status, body) = send(pool, Method::POST, "/badges/new", "name=a").await;
    assert!(status.is_redirection(), "create: {status} {body}");
    let b = Badge::objects()
        .fetch(pool)
        .await
        .expect("badges")
        .remove(0);
    assert_eq!((b.tier.as_str(), b.rank), ("bronze", 3));
    // A sent value still wins over the default.
    let (status, body) = send(pool, Method::POST, "/badges/new", "name=b&tier=gold&rank=1").await;
    assert!(status.is_redirection(), "create: {status} {body}");
    let b = Badge::objects()
        .filter("name", "b")
        .fetch(pool)
        .await
        .expect("b")
        .remove(0);
    assert_eq!((b.tier.as_str(), b.rank), ("gold", 1));
}

/// A value sent back as the form showed it stays as stored: microseconds, an
/// empty text beside NULL, line breaks.
async fn update_view_keeps_what_its_inputs_cannot_show(pool: &Pool) {
    let at = DateTime::from_timestamp_micros(1_700_000_000_123_456).unwrap();
    let mut e = Event {
        id: Auto::Unset,
        day: NaiveDate::from_ymd_opt(2026, 9, 29).unwrap(),
        at,
        token: UUID_A.parse().unwrap(),
        meta: json!({"k": 1}),
        done: false,
        author_id: 7,
        note: Some(String::new()),
    };
    e.insert(pool).await.expect("event");
    let id = *e.id.get().expect("pk");
    // `datetime-local` shows whole seconds.
    let shown = "at=2023-11-14T22%3A13%3A20";
    let body = format!(
        "day=2026-09-29&{shown}&token={UUID_A}&meta=%7B%22k%22%3A1%7D&done=false&author_id=8&note="
    );
    let edit = format!("/events/{id}/edit");
    let (status, page) = send(pool, Method::POST, &edit, &body).await;
    assert!(status.is_redirection(), "{status} {page}");
    let now = events(pool).await.remove(0);
    assert_eq!(now.author_id, 8);
    assert_eq!(now.at, at, "microseconds lost");
    assert_eq!(now.note.as_deref(), Some(""), "empty text became NULL");

    // With nothing changed at all the save is a success, not an empty update.
    let (status, page) = send(pool, Method::POST, &format!("/ats/{id}/edit"), shown).await;
    assert!(status.is_redirection(), "{status} {page}");
    assert_eq!(events(pool).await[0].at, at);

    // An edited value is still written.
    let edited = "at=2023-11-14T22%3A13%3A21";
    let (status, page) = send(pool, Method::POST, &format!("/ats/{id}/edit"), edited).await;
    assert!(status.is_redirection(), "{status} {page}");
    assert_eq!(
        events(pool).await[0].at.timestamp_micros(),
        1_700_000_001_000_000
    );
}

/// A browser posts CRLF: untouched text stays as stored, edited text gets LF.
async fn update_view_keeps_line_breaks(pool: &Pool) {
    let mut s = Story {
        id: Auto::Unset,
        title: "a\nb".into(),
        note: Some("x\r\ny".into()),
        featured: true,
        owner_id: None,
    };
    s.insert(pool).await.expect("seed story");
    let edit = format!("/stories/{}/edit", s.id.get().expect("pk"));
    let body = "title=a%0D%0Ab&note=x%0D%0Ay&featured=on";
    let (status, page) = send(pool, Method::POST, &edit, body).await;
    assert!(status.is_redirection(), "{status} {page}");
    let now = story(pool).await;
    assert_eq!(
        (now.title.as_str(), now.note.as_deref()),
        ("a\nb", Some("x\r\ny"))
    );
    let body = "title=a%0D%0Ac&note=z%0D%0Ay&featured=on";
    let (status, page) = send(pool, Method::POST, &edit, body).await;
    assert!(status.is_redirection(), "{status} {page}");
    let now = story(pool).await;
    assert_eq!(
        (now.title.as_str(), now.note.as_deref()),
        ("a\nc", Some("z\ny"))
    );
}

/// An empty object shows as an empty input: a save keeps it, and is no error.
async fn update_view_keeps_an_empty_json_object(pool: &Pool) {
    let (status, page) = send(
        pool,
        Method::POST,
        "/events/new",
        &form("2026-09-29", 7, true).replace("%7B%22k%22%3A1%7D", ""),
    )
    .await;
    assert!(status.is_redirection(), "create: {status} {page}");
    let e = events(pool).await.remove(0);
    assert_eq!(e.meta, json!({}));
    let edit = format!("/events/{}/edit", e.id.get().expect("pk"));
    let (status, page) = send(pool, Method::POST, &edit, "author_id=8&done=true&meta=").await;
    assert!(status.is_redirection(), "update: {status} {page}");
    let e = events(pool).await.remove(0);
    assert_eq!((e.author_id, e.meta), (8, json!({})));
}

/// A new row's text is stored with LF, and a line break counts once.
async fn create_view_saves_line_breaks_as_lf(pool: &Pool) {
    let long = "x".repeat(30);
    let body = format!("title={long}%0D%0Ab&note=a%0D%0Ab");
    let (status, page) = send(pool, Method::POST, "/stories/new", &body).await;
    assert!(status.is_redirection(), "{status} {page}");
    let now = story(pool).await;
    assert_eq!(now.title, format!("{long}\nb"));
    assert_eq!(now.note.as_deref(), Some("a\nb"));
}

/// The list's fields may be named by their SQL column.
async fn list_view_takes_column_names(pool: &Pool) {
    for (writer, body) in [(1, "pear"), (2, "apple"), (1, "plum")] {
        let mut note = Note {
            id: Auto::Unset,
            writer,
            body: body.into(),
        };
        note.insert(pool).await.expect("note");
    }
    for (query, rows) in [
        ("writer_id=1", "pear;plum;"),
        ("search=PP", "apple;"),
        ("ordering=body_text", "apple;pear;plum;"),
        ("ordering=-body_text", "plum;pear;apple;"),
        ("ordering=%20-body_text", "plum;pear;apple;"),
    ] {
        let page = send(pool, Method::GET, &format!("/colnotes?{query}"), "").await;
        assert_eq!(page, (StatusCode::OK, rows.to_owned()), "{query}");
    }
}

/// A page past the end shows the last page, not an empty one.
async fn a_page_past_the_end_shows_the_last_page(pool: &Pool) {
    for body in ["a", "b", "c"] {
        let mut note = Note {
            id: Auto::Unset,
            writer: 1,
            body: body.into(),
        };
        note.insert(pool).await.expect("note");
    }
    let mut t = extensions::html_tera();
    t.add_raw_template(
        "n.html",
        "{{ page }}/{{ total_pages }} {% for r in object_list %}{{ r.body }};{% endfor %}",
    )
    .unwrap();
    let list = |pool: &Pool| {
        ListView::for_model(Note::SCHEMA)
            .allow_anonymous()
            .template("n.html")
            .page_size(2)
            .router("/n", Arc::new(t.clone()), pool.clone())
    };
    let get = async |uri: &str| {
        let req = Request::get(uri).body(Body::empty()).unwrap();
        let res = list(pool).oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        String::from_utf8_lossy(&body).into_owned()
    };
    assert_eq!(get("/n?page=2&ordering=id").await, get("/n?page=99").await);
    assert!(get("/n?page=99").await.starts_with("2/2 "), "page 99");
    matrix::fresh_table::<Note>(pool).await;
    assert_eq!(get("/n?page=99").await, "1/1 ");
}

/// A refused delete answers in the app's error format, as other refusals do.
async fn a_delete_of_a_referenced_row_is_an_api_error(pool: &Pool) {
    let tag = Tag {
        code: "t".into(),
        name: "T".into(),
    };
    tag.insert(pool).await.expect("tag");
    let mut pin = Pin {
        id: Auto::Unset,
        tag: ForeignKey::new("t".to_owned()),
    };
    pin.insert(pool).await.expect("pin");
    let (status, body) = send(pool, Method::POST, "/tags/t/delete", "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).expect("a JSON error");
    assert!(json["error"].is_string(), "{json}");
}

/// These views do not check host claims, so they refuse the tables that hold them.
#[cfg(feature = "tenancy")]
#[test]
fn org_tables_get_no_form_views() {
    use rustango::core::tenant::Org;
    let refused = |mount: fn()| std::panic::catch_unwind(mount).is_err();
    assert!(refused(|| drop(CreateView::for_model(
        Org::SCHEMA,
        &["slug"]
    ))));
    assert!(refused(|| drop(UpdateView::for_model(
        Org::SCHEMA,
        &["slug"]
    ))));
    assert!(refused(|| drop(DeleteView::for_model(Org::SCHEMA))));
    assert!(!refused(|| drop(ListView::for_model(Org::SCHEMA))));
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        list_view_takes_column_names,
        a_page_past_the_end_shows_the_last_page,
        a_delete_of_a_referenced_row_is_an_api_error,
        update_view_keeps_what_its_inputs_cannot_show,
        update_view_keeps_line_breaks,
        update_view_keeps_an_empty_json_object,
        create_view_saves_line_breaks_as_lf,
        create_view_unsent_field_takes_the_column_default,
        form_views_ignore_unlisted_columns,
        update_view_keeps_an_unsent_field,
        update_view_unticked_checkbox_is_false,
        update_view_restamps_auto_now,
        a_duplicate_create_is_a_form_error,
        a_duplicate_update_is_a_form_error,
        a_composite_unique_clash_is_a_form_wide_error,
        create_and_update_bind_typed_values,
        list_filters_bind_typed_values,
        a_nul_byte_in_a_list_filter_or_search_is_400,
        a_nul_byte_in_a_form_is_400,
        a_nul_byte_in_a_bulk_action_is_400,
        a_nul_escape_in_a_json_field_is_refused,
        fk_display_binds_the_target_pk_type,
        garbage_url_pk_is_a_404,
        huge_page_is_an_empty_page,
        create_view_writes_natural_and_v7_pks,
        create_view_fills_typed_placeholders,
        success_url_by_name_fills_from_the_row,
        success_url_by_name_stays_on_the_site,
        a_bad_success_url_name_refuses_to_mount,
        list_template_links_rows_by_name,
    ],
}
