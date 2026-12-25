//! Admin write errors on every backend: a bad action is a 400 (#2346);
//! a refused write shows a plain message, never the driver's text (#2345);
//! deleting a referenced row is a 409 naming a visible referrer (#2340); a bad
//! inline row re-renders the form and saves no inline row (#2339);
//! `admin_post_save` and the audit row follow the commit, never a rollback.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin"
))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use rustango::prelude::*;
use rustango::sql::{Auto, Pool};
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "wrerr_parent",
    display = "name",
    admin(list_display = "name", actions = "delete_selected")
)]
#[allow(dead_code)]
pub struct Parent {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32, unique)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "wrerr_child", admin(list_display = "note"))]
#[allow(dead_code)]
pub struct Child {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "wrerr_parent", on = "id")]
    pub parent_id: i64,
    pub qty: i32,
    #[rustango(max_length = 32, unique)]
    pub note: String,
}

/// Two foreign keys to one table.
#[derive(Model, Debug, Clone)]
#[rustango(table = "wrerr_pair")]
#[allow(dead_code)]
pub struct Pair {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "wrerr_parent", on = "id")]
    pub first_id: i64,
    #[rustango(fk = "wrerr_parent", on = "id")]
    pub second_id: i64,
}

/// A typed PK beside a unique field (correctness-002).
#[derive(Model, Debug, Clone)]
#[rustango(table = "wrerr_coded", admin(list_display = "slug"))]
#[allow(dead_code)]
pub struct Coded {
    #[rustango(primary_key, max_length = 16)]
    pub code: String,
    #[rustango(max_length = 32, unique)]
    pub slug: String,
}

/// Column defaults and an unticked box on the add form.
#[derive(Model, Debug, Clone)]
#[rustango(table = "wrerr_item", admin(list_display = "name"))]
#[allow(dead_code)]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(default = "0")]
    pub stock: i32,
    #[rustango(max_length = 16, default = "'new'")]
    pub label: String,
    pub active: bool,
}

/// A composite key with a shown label.
#[derive(Model, Debug, Clone)]
#[rustango(table = "wrerr_seat", unique_together = "hall, seat_no")]
#[allow(dead_code)]
pub struct Seat {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub hall: String,
    #[rustango(verbose_name = "Seat number")]
    pub seat_no: i32,
    pub price: i32,
}

/// Nullable here, NOT NULL in the table: the database refuses, not the form.
#[derive(Model, Debug, Clone)]
#[rustango(table = "wrerr_drift")]
#[allow(dead_code)]
pub struct Drift {
    #[rustango(primary_key, max_length = 16)]
    pub code: String,
    #[rustango(verbose_name = "Net price")]
    pub price: Option<i32>,
}

rustango::register_admin_inline!(
    parent = "wrerr_parent",
    child = "wrerr_child",
    fk = "parent_id",
    fields = &["qty", "note"],
    extra = 2,
);

/// An `audit(...)` parent: its entry is written inside the edit's tx.
#[derive(Model, Debug, Clone)]
#[rustango(table = "wrerr_aparent", audit(track = "name"))]
#[allow(dead_code)]
pub struct AParent {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "wrerr_achild")]
#[allow(dead_code)]
pub struct AChild {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "wrerr_aparent", on = "id")]
    pub parent_id: i64,
    pub qty: i32,
    #[rustango(max_length = 32, unique)]
    pub note: String,
}

rustango::register_admin_inline!(
    parent = "wrerr_aparent",
    child = "wrerr_achild",
    fk = "parent_id",
    fields = &["qty", "note"],
    extra = 2,
);

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, "wrerr_child").await;
    drop_table(pool, "wrerr_pair").await;
    drop_table(pool, "wrerr_achild").await;
    fresh_table::<Parent>(pool).await;
    fresh_table::<Child>(pool).await;
    fresh_table::<Pair>(pool).await;
    fresh_table::<Coded>(pool).await;
    fresh_table::<AParent>(pool).await;
    fresh_table::<AChild>(pool).await;
    fresh_table::<Item>(pool).await;
    fresh_table::<Seat>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
    for t in ["wrerr_parent", "wrerr_aparent", "wrerr_item"] {
        rustango::orm::audit::AuditLog::delete_where("entity_table", t, pool)
            .await
            .expect("clear audit rows");
    }
}

async fn post(pool: &Pool, uri: &str, form: &str) -> (StatusCode, String) {
    post_to(rustango::admin::Builder::new(pool.clone()), uri, form).await
}

async fn post_to(admin: rustango::admin::Builder, uri: &str, form: &str) -> (StatusCode, String) {
    let app = admin.admin_prefix("").build();
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_owned()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn seed_parent(pool: &Pool, name: &str) -> i64 {
    let mut p = Parent {
        id: Auto::default(),
        name: name.into(),
    };
    p.insert(pool).await.expect("insert parent");
    *p.id.get().expect("pk")
}

/// An action the model does not list is the client's error (#2346).
async fn unknown_action_is_a_400(pool: &Pool) {
    let p = seed_parent(pool, "p").await;
    let (status, body) = post(
        pool,
        "/wrerr_parent/__action",
        &format!("action=nope&_selected={p}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// What a driver message would put on the page.
fn assert_no_driver_text(body: &str) {
    for raw in [
        "violates",
        "constraint failed",
        "Duplicate entry",
        "foreign key constraint",
        "wrerr_parent_name_key",
        "wrerr_parent.name",
        "wrerr_child_parent_id_fkey",
    ] {
        assert!(!body.contains(raw), "driver text `{raw}` leaked");
    }
    assert!(body.contains("error id "), "no correlation id");
}

/// Whether input `name` is marked, with `text` right under it.
fn marks(body: &str, name: &str, text: &str) -> bool {
    body.contains(&format!(r#"name="{name}" aria-invalid="true""#))
        && body.contains(&format!(r#"id="{name}-error">{text}</p>"#))
}

/// A duplicate on create and on edit names the field, not the constraint.
async fn unique_refusal_is_a_plain_message(pool: &Pool) {
    seed_parent(pool, "taken").await;
    let other = seed_parent(pool, "other").await;
    for uri in ["/wrerr_parent".to_owned(), format!("/wrerr_parent/{other}")] {
        let (status, body) = post(pool, &uri, "name=taken").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_no_driver_text(&body);
        let text = "A Parent with this Name already exists.";
        assert!(marks(&body, "name", text), "{uri}: {body}");
    }
}

/// Every field of a composite key is named by its label and marked.
async fn a_composite_clash_marks_each_field(pool: &Pool) {
    let form = "hall=A&seat_no=1&price=5";
    let (status, body) = post(pool, "/wrerr_seat", form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let (status, body) = post(pool, "/wrerr_seat", form).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_driver_text(&body);
    let text = "A Seat with this Hall and Seat number already exists.";
    for name in ["hall", "seat_no"] {
        assert!(marks(&body, name, text), "{name}: {body}");
    }
    assert!(!body.contains(r#"id="price-error""#), "{body}");
}

/// A NOT NULL refusal of the database names the field by its label.
async fn a_missing_value_marks_its_field(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, "wrerr_drift").await;
    let ddl = "CREATE TABLE wrerr_drift (code VARCHAR(16) PRIMARY KEY, price INTEGER NOT NULL)";
    rustango::sql::raw_execute_pool(ddl, Vec::new(), pool)
        .await
        .expect("a stricter table");
    let (status, body) = post(pool, "/wrerr_drift", "code=a&price=").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_driver_text(&body);
    assert!(marks(&body, "price", "Net price is required."), "{body}");
}

/// A clash on a typed PK blames the key, not the unique field.
async fn unique_refusal_on_a_typed_pk_names_the_key(pool: &Pool) {
    let (status, body) = post(pool, "/wrerr_coded", "code=a&slug=one").await;
    assert!(status.is_redirection(), "{status}: {body}");
    let (status, body) = post(pool, "/wrerr_coded", "code=a&slug=two").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = "A Coded with this Code already exists.";
    assert!(marks(&body, "code", text), "{body}");
    assert!(!body.contains(r#"id="slug-error""#), "{body}");
}

/// A missing FK target is a plain message too.
async fn fk_refusal_is_a_plain_message(pool: &Pool) {
    let (status, body) = post(pool, "/wrerr_child", "parent_id=9999&qty=1&note=n").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_driver_text(&body);
    assert!(body.contains("does not exist"), "{body}");
    let text = "Parent ID points to a row that does not exist.";
    assert!(
        body.contains(r#"id="parent_id-error""#) && body.contains(text),
        "{body}"
    );
}

/// With two foreign keys the refused one is marked, where the database
/// names it.
async fn fk_refusal_marks_the_key_it_names(pool: &Pool) {
    let id = seed_parent(pool, "p").await;
    let form = format!("first_id={id}&second_id=9999");
    let (status, body) = post(pool, "/wrerr_pair", &form).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_driver_text(&body);
    let named = pool.dialect().kind() != rustango::sql::DialectKind::Sqlite;
    assert_eq!(body.contains(r#"id="second_id-error""#), named, "{body}");
    assert!(!body.contains(r#"id="first_id-error""#), "{body}");
}

async fn seed_child(pool: &Pool, parent_id: i64, note: &str) {
    let mut c = Child {
        id: Auto::default(),
        parent_id,
        qty: 1,
        note: note.into(),
    };
    c.insert(pool).await.expect("insert child");
}

async fn parent_count(pool: &Pool) -> usize {
    Parent::objects().fetch(pool).await.expect("fetch").len()
}

/// Single delete and `delete_selected` of a referenced row: 409, row kept.
async fn deleting_a_referenced_row_is_a_409(pool: &Pool) {
    let p = seed_parent(pool, "p").await;
    seed_child(pool, p, "c").await;
    for (uri, form) in [
        (format!("/wrerr_parent/{p}/delete"), String::new()),
        (
            "/wrerr_parent/__action".to_owned(),
            format!("action=delete_selected&_selected={p}"),
        ),
    ] {
        let (status, body) = post(pool, &uri, &form).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {body}");
        // Only PG's error names the table; elsewhere the 409 hedges.
        let by = if pool.dialect().kind() == rustango::sql::DialectKind::Postgres {
            "by rows in wrerr_child"
        } else {
            "by other rows, possibly in wrerr_child"
        };
        assert!(body.contains(by), "{uri}: {body}");
        assert_eq!(parent_count(pool).await, 1, "{uri}");
    }
    // A table the user cannot open in the admin is not named.
    let hidden = rustango::admin::Builder::new(pool.clone()).show_only(["wrerr_parent"]);
    let (status, body) = post_to(hidden, &format!("/wrerr_parent/{p}/delete"), "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(!body.contains("wrerr_child"), "{body}");
    assert!(body.contains("other rows"), "{body}");
    // Control: an unreferenced row still goes.
    let q = seed_parent(pool, "q").await;
    let (status, body) = post(pool, &format!("/wrerr_parent/{q}/delete"), "").await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(parent_count(pool).await, 1);
}

async fn notes(pool: &Pool) -> Vec<String> {
    let mut v: Vec<String> = Child::objects()
        .fetch(pool)
        .await
        .expect("fetch")
        .into_iter()
        .map(|c| c.note)
        .collect();
    v.sort();
    v
}

fn inline_form(rows: &[(&str, &str)]) -> String {
    inline_form_for("wrerr_child", rows)
}

fn inline_form_for(child: &str, rows: &[(&str, &str)]) -> String {
    let mut form = format!(
        "name=renamed&{child}-TOTAL_FORMS={}&{child}-INITIAL_FORMS=0",
        rows.len()
    );
    for (i, (qty, note)) in rows.iter().enumerate() {
        form.push_str(&format!("&{child}-{i}-qty={qty}&{child}-{i}-note={note}"));
    }
    form
}

/// An unparsable inline value refuses the POST, parent included (#2339).
async fn bad_inline_value_rerenders_the_form(pool: &Pool) {
    let p = seed_parent(pool, "p").await;
    let form = inline_form(&[("1", "ok"), ("abc", "bad")]);
    let (status, body) = post(pool, &format!("/wrerr_parent/{p}"), &form).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Child row 2"), "{body}");
    assert!(notes(pool).await.is_empty(), "inline rows saved");
    assert_eq!(parent_names(pool).await, ["p"]);
}

/// A bad value or PK on an existing inline row refuses too, not skips (#2339).
async fn bad_existing_inline_row_rerenders_the_form(pool: &Pool) {
    let p = seed_parent(pool, "p").await;
    seed_child(pool, p, "c").await;
    let cid = *Child::objects().fetch(pool).await.expect("fetch")[0]
        .id
        .get()
        .expect("pk");
    for (id, qty) in [(cid.to_string(), "abc"), ("xyz".to_owned(), "2")] {
        let form = format!(
            "name=renamed&wrerr_child-TOTAL_FORMS=1&wrerr_child-INITIAL_FORMS=1\
             &wrerr_child-0-id={id}&wrerr_child-0-qty={qty}&wrerr_child-0-note=c"
        );
        let (status, body) = post(pool, &format!("/wrerr_parent/{p}"), &form).await;
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
        assert!(body.contains("Child row 1"), "{id}: {body}");
        assert_eq!(parent_names(pool).await, ["p"], "{id}");
    }
}

async fn parent_names(pool: &Pool) -> Vec<String> {
    Parent::objects()
        .fetch(pool)
        .await
        .expect("fetch")
        .into_iter()
        .map(|p| p.name)
        .collect()
}

/// Signal receivers are process-global; the SQLite arm takes no live lock.
fn signal_lock() -> &'static tokio::sync::Mutex<()> {
    static M: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// POST `form` to the parent edit page, recording what an `admin_post_save`
/// receiver reads back from the pool for that parent.
async fn post_recording_saves(
    pool: &Pool,
    p: i64,
    form: &str,
) -> (StatusCode, String, Vec<String>) {
    use rustango::orm::signals::admin::{clear_all, connect_admin_post_save};
    use std::sync::{Arc, Mutex};
    let _guard = signal_lock().lock().await;
    clear_all();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (log, rx_pool) = (seen.clone(), pool.clone());
    connect_admin_post_save(move |ctx| {
        let (log, pool) = (log.clone(), rx_pool.clone());
        async move {
            if ctx.table != "wrerr_parent" {
                return;
            }
            // Fired inside the tx, the read waits on SQLite's one connection.
            let read = Parent::objects().fetch(&pool);
            let name = match tokio::time::timeout(std::time::Duration::from_secs(5), read).await {
                Ok(Ok(rows)) => rows
                    .into_iter()
                    .map(|r| r.name)
                    .collect::<Vec<_>>()
                    .join(","),
                Ok(Err(e)) => format!("read failed: {e}"),
                Err(_) => "read blocked by the open tx".to_owned(),
            };
            log.lock().unwrap().push(name);
        }
    });
    let (status, body) = post(pool, &format!("/wrerr_parent/{p}"), form).await;
    clear_all();
    let seen = seen.lock().unwrap().clone();
    (status, body, seen)
}

/// Control: a good edit fires `post_save` once, after the commit.
async fn post_save_sees_the_committed_edit(pool: &Pool) {
    let p = seed_parent(pool, "p").await;
    let form = inline_form(&[("1", "fresh")]);
    let (status, body, seen) = post_recording_saves(pool, p, &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(seen, ["renamed"], "post_save before the commit");
}

/// A refused inline write rolls back the inline rows and the parent edit (#2339).
async fn refused_inline_write_rolls_back(pool: &Pool) {
    let p = seed_parent(pool, "p").await;
    seed_child(pool, p, "taken").await;
    let form = inline_form(&[("1", "fresh"), ("2", "taken")]);
    let (status, body, seen) = post_recording_saves(pool, p, &form).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(seen.is_empty(), "post_save on a rolled-back edit: {seen:?}");
    assert_eq!(notes(pool).await, ["taken"], "partial inline write kept");
    assert_eq!(parent_names(pool).await, ["p"], "parent edit kept");
    assert_no_driver_text(&body);
    let text = "A Child with this Note already exists.";
    let summary = format!("Nothing was saved: Child row 2: {text}");
    assert!(body.contains(&summary), "{body}");
    // Below the stored row, the second typed one.
    assert!(marks(&body, "wrerr_child-2-note", text), "{body}");
}

async fn audit_rows(pool: &Pool, table: &str) -> i64 {
    rustango::orm::audit::AuditLog::objects()
        .filter("entity_table", table)
        .count(pool)
        .await
        .expect("count audit rows")
}

/// A rolled-back edit leaves no audit row, on both the after-commit
/// (plain) and in-tx (`audit(...)`) paths; a good edit leaves one.
async fn rolled_back_edit_leaves_no_audit_row(pool: &Pool) {
    let p = seed_parent(pool, "p").await;
    seed_child(pool, p, "taken").await;
    let mut a = AParent {
        id: Auto::default(),
        name: "p".into(),
    };
    a.insert(pool).await.expect("insert aparent");
    let a = *a.id.get().expect("pk");
    let mut c = AChild {
        id: Auto::default(),
        parent_id: a,
        qty: 1,
        note: "taken".into(),
    };
    c.insert(pool).await.expect("insert achild");
    for (parent, child, pk) in [
        ("wrerr_aparent", "wrerr_achild", a),
        ("wrerr_parent", "wrerr_child", p),
    ] {
        let before = audit_rows(pool, parent).await;
        let refused = inline_form_for(child, &[("1", "fresh"), ("2", "taken")]);
        let (status, body) = post(pool, &format!("/{parent}/{pk}"), &refused).await;
        assert!(
            body.contains("Nothing was saved"),
            "{parent}: {status} {body}"
        );
        assert_eq!(
            audit_rows(pool, parent).await,
            before,
            "{parent}: audit row kept"
        );
        let good = inline_form_for(child, &[("1", "fresh")]);
        let (status, body) = post(pool, &format!("/{parent}/{pk}"), &good).await;
        assert!(status.is_redirection(), "{parent}: {status} {body}");
        assert_eq!(audit_rows(pool, parent).await, before + 1, "{parent}");
    }
}

/// The create audit entry records what was written, an unticked box too.
async fn a_create_audit_records_an_unticked_box(pool: &Pool) {
    let (status, body) = post(pool, "/wrerr_item", "name=boxed&stock=5&label=x").await;
    assert!(status.is_redirection(), "{status} {body}");
    let row = Item::objects()
        .filter("name", "boxed".to_owned())
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    let pk = row.id.get().unwrap().to_string();
    let entries = rustango::orm::audit::fetch_for_entity(pool, "wrerr_item", &pk)
        .await
        .unwrap();
    let changes = &entries[0].changes;
    assert_eq!(changes["active"], serde_json::json!(false), "{changes}");
    assert_eq!(changes["stock"], serde_json::json!(5), "{changes}");
}

/// Behind the error-pages layer a browser still gets the admin's form.
async fn the_error_pages_layer_keeps_the_admin_form(pool: &Pool) {
    #[cfg(feature = "template_views")]
    {
        use rustango::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _};
        let app = rustango::admin::Builder::new(pool.clone())
            .admin_prefix("")
            .build()
            .error_pages(ErrorPagesLayer::new());
        let req = Request::builder()
            .method("POST")
            .uri("/wrerr_item")
            .header("accept", "text/html")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("name=&stock=abc&label=Typed"))
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&bytes);
        assert_eq!(status, StatusCode::OK, "{html}");
        assert!(html.contains(r#"value="Typed""#), "{html}");
    }
    #[cfg(not(feature = "template_views"))]
    let _ = pool;
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_create_audit_records_an_unticked_box,
        the_error_pages_layer_keeps_the_admin_form,
        unknown_action_is_a_400,
        unique_refusal_is_a_plain_message,
        unique_refusal_on_a_typed_pk_names_the_key,
        a_composite_clash_marks_each_field,
        a_missing_value_marks_its_field,
        fk_refusal_is_a_plain_message,
        fk_refusal_marks_the_key_it_names,
        deleting_a_referenced_row_is_a_409,
        bad_inline_value_rerenders_the_form,
        bad_existing_inline_row_rerenders_the_form,
        refused_inline_write_rolls_back,
        post_save_sees_the_committed_edit,
        rolled_back_edit_leaves_no_audit_row,
    ],
}
