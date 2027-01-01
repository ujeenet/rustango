//! Admin writes on `audit(...)` models audit in the write's transaction:
//! inline child rows; delete, soft delete, restore and bulk actions.
//! An inline delete of a `soft_delete` child stamps it.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin"
))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use rustango::admin::Builder;
use rustango::core::{Assignment, Filter, InsertQuery, Op, SqlValue, UpdateQuery, WhereExpr};
use rustango::orm::audit;
use rustango::orm::audit::AuditLog;
use rustango::prelude::*;
use rustango::sql::{Auto, DialectKind, Pool};
use rustango::testkit::matrix;
use rustango::{sql, tri_dialect_test, Model};
use serde_json::json;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "aaw_order")]
#[allow(dead_code)]
pub struct Order {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aaw_line", audit(track = "qty, note"))]
#[allow(dead_code)]
pub struct Line {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aaw_order", on = "id")]
    pub order_id: i64,
    pub qty: i32,
    #[rustango(max_length = 32)]
    pub note: String,
}

/// A key longer than the audit log's `entity_pk` (255), so its audit row
/// fails on PG and MySQL.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aaw_tag", audit(track = "note, order_id"))]
#[allow(dead_code)]
pub struct Tag {
    #[rustango(primary_key, max_length = 300)]
    pub code: String,
    #[rustango(fk = "aaw_order", on = "id")]
    pub order_id: i64,
    #[rustango(max_length = 32)]
    pub note: String,
}

/// Hard delete. The long key fails the audit row on PG and MySQL.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "aaw_note",
    audit(track = "body"),
    admin(actions = "delete_selected")
)]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key, max_length = 300)]
    pub code: String,
    #[rustango(max_length = 32)]
    pub body: String,
}

/// Soft delete and restore.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "aaw_memo",
    audit(track = "body, deleted_at"),
    admin(actions = "delete_selected, restore_selected")
)]
#[allow(dead_code)]
pub struct Memo {
    #[rustango(primary_key, max_length = 300)]
    pub code: String,
    #[rustango(max_length = 32)]
    pub body: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Typed values and a field the admin shows as a password.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aaw_sheet", admin(formfield_overrides = "pin:password"))]
#[allow(dead_code)]
pub struct Sheet {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub pin: String,
    pub meta: serde_json::Value,
    #[rustango(max_digits = 8, decimal_places = 2)]
    pub price: rust_decimal::Decimal,
}

/// The same password field, logged by the ORM on its own.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "aaw_safe",
    audit(track = "pin, note"),
    admin(formfield_overrides = "pin:password")
)]
#[allow(dead_code)]
pub struct Safe {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub pin: String,
    #[rustango(max_length = 32)]
    pub note: String,
}

/// A custom action that writes in the admin's transaction.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aaw_card", audit(track = "body"), admin(actions = "stamp"))]
#[allow(dead_code)]
pub struct Card {
    #[rustango(primary_key, max_length = 300)]
    pub code: String,
    #[rustango(max_length = 32)]
    pub body: String,
}

rustango::register_admin_inline!(
    parent = "aaw_order",
    child = "aaw_line",
    fk = "order_id",
    fields = &["qty", "note"],
    extra = 1,
);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aaw_step", audit(track = "note, deleted_at"))]
#[allow(dead_code)]
pub struct Step {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aaw_order", on = "id")]
    pub order_id: i64,
    #[rustango(max_length = 32)]
    pub note: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}

rustango::register_admin_inline!(
    parent = "aaw_order",
    child = "aaw_step",
    fk = "order_id",
    fields = &["note"],
    max_num = Some(1),
);

/// No `audit(...)`: its inline writes are audited best-effort, as on its own page.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aaw_item")]
#[allow(dead_code)]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aaw_order", on = "id")]
    pub order_id: i64,
    pub qty: i32,
}

rustango::register_admin_inline!(
    parent = "aaw_order",
    child = "aaw_item",
    fk = "order_id",
    fields = &["qty"],
    extra = 1,
    max_num = Some(2),
);

rustango::register_admin_inline!(
    parent = "aaw_order",
    child = "aaw_tag",
    fk = "order_id",
    fields = &["code", "note"],
    extra = 1,
);

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, "aaw_line").await;
    drop_table(pool, "aaw_tag").await;
    drop_table(pool, "aaw_step").await;
    drop_table(pool, "aaw_item").await;
    fresh_table::<Order>(pool).await;
    fresh_table::<Item>(pool).await;
    fresh_table::<Line>(pool).await;
    fresh_table::<Tag>(pool).await;
    fresh_table::<Step>(pool).await;
    fresh_table::<Note>(pool).await;
    fresh_table::<Memo>(pool).await;
    fresh_table::<Card>(pool).await;
    fresh_table::<Sheet>(pool).await;
    fresh_table::<Safe>(pool).await;
    audit::ensure_table(pool).await.expect("audit table");
    for t in [
        "aaw_order",
        "aaw_line",
        "aaw_tag",
        "aaw_note",
        "aaw_memo",
        "aaw_step",
        "aaw_card",
        "aaw_item",
        "aaw_sheet",
        "aaw_safe",
    ] {
        AuditLog::delete_where("entity_table", t, pool)
            .await
            .expect("clear audit rows");
    }
}

/// Make the next audit write fail: a too-long key on PG and MySQL, which
/// check `entity_pk`'s length; no audit table on the private SQLite pool.
async fn break_audit(pool: &Pool) -> String {
    if pool.dialect().kind() == DialectKind::Sqlite {
        matrix::drop_table(pool, "rustango_audit_log").await;
    }
    "k".repeat(300)
}

async fn post(pool: &Pool, uri: &str, form: &str) -> (StatusCode, String) {
    let app = Builder::new(pool.clone()).admin_prefix("").build();
    post_to(app, uri, form).await
}

async fn post_to(app: Router, uri: &str, form: &str) -> (StatusCode, String) {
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

async fn seed_order(pool: &Pool) -> i64 {
    let mut o = Order {
        id: Auto::default(),
        name: "o".into(),
    };
    o.insert(pool).await.expect("insert order");
    *o.id.get().expect("pk")
}

async fn seed_line(pool: &Pool, order_id: i64, qty: i32, note: &str) -> i64 {
    let mut l = Line {
        id: Auto::default(),
        order_id,
        qty,
        note: note.into(),
    };
    l.insert(pool).await.expect("insert line");
    *l.id.get().expect("pk")
}

/// `(operation, entity_pk, changes)` of every audit row for `table`.
async fn audit_rows(pool: &Pool, table: &str) -> Vec<(String, String, serde_json::Value)> {
    let mut rows: Vec<_> = AuditLog::objects()
        .filter("entity_table", table)
        .fetch(pool)
        .await
        .expect("fetch audit rows")
        .into_iter()
        .map(|r| (r.operation, r.entity_pk, r.changes))
        .collect();
    rows.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    rows
}

/// An inline update, delete and insert each write their audit row.
async fn inline_child_writes_are_audited(pool: &Pool) {
    let o = seed_order(pool).await;
    let l1 = seed_line(pool, o, 1, "a").await;
    let l2 = seed_line(pool, o, 2, "b").await;
    AuditLog::delete_where("entity_table", "aaw_line", pool)
        .await
        .expect("clear seed audit rows");
    let form = format!(
        "name=o&aaw_line-TOTAL_FORMS=3&aaw_line-INITIAL_FORMS=2\
         &aaw_line-0-id={l1}&aaw_line-0-qty=5&aaw_line-0-note=a\
         &aaw_line-1-id={l2}&aaw_line-1-qty=2&aaw_line-1-note=b&aaw_line-1-DELETE=on\
         &aaw_line-2-qty=3&aaw_line-2-note=c\
         &aaw_tag-TOTAL_FORMS=1&aaw_tag-INITIAL_FORMS=0&aaw_tag-0-code=t1&aaw_tag-0-note=n"
    );
    let (status, body) = post(pool, &format!("/aaw_order/{o}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let lines = Line::objects().fetch(pool).await.expect("fetch lines");
    assert_eq!(lines.len(), 2);
    let new = lines
        .iter()
        .find(|l| l.note == "c")
        .map(|l| l.id.get().expect("pk").to_string())
        .expect("inserted line");

    let rows = audit_rows(pool, "aaw_line").await;
    let ops: Vec<(&str, &str)> = rows
        .iter()
        .map(|(op, pk, _)| (op.as_str(), pk.as_str()))
        .collect();
    let (l1, l2) = (l1.to_string(), l2.to_string());
    assert_eq!(
        ops,
        [
            ("create", new.as_str()),
            ("delete", l2.as_str()),
            ("update", l1.as_str())
        ]
    );
    assert_eq!(rows[0].2["note"], "c", "{:?}", rows[0].2);
    assert_eq!(rows[1].2["qty"], 2, "{:?}", rows[1].2);
    assert_eq!(rows[2].2["qty"]["before"], 1, "{:?}", rows[2].2);
    assert_eq!(rows[2].2["qty"]["after"], 5, "{:?}", rows[2].2);

    // A typed key; the snapshot names the parent too.
    let tags = audit_rows(pool, "aaw_tag").await;
    assert_eq!(tags.len(), 1, "{tags:?}");
    assert_eq!((tags[0].0.as_str(), tags[0].1.as_str()), ("create", "t1"));
    assert_eq!(tags[0].2["order_id"], o, "{:?}", tags[0].2);
}

/// A child without `audit(...)` gets the same history inline as on its own page.
async fn inline_writes_of_an_unaudited_child_are_logged(pool: &Pool) {
    let o = seed_order(pool).await;
    let mut ids = Vec::new();
    for qty in [1, 2] {
        let mut item = Item {
            id: Auto::default(),
            order_id: o,
            qty,
        };
        item.insert(pool).await.expect("insert item");
        ids.push(item.id.get().expect("pk").to_string());
    }
    AuditLog::delete_where("entity_table", "aaw_item", pool)
        .await
        .expect("clear seed audit rows");
    let (i1, i2) = (&ids[0], &ids[1]);
    let form = format!(
        "name=o&aaw_item-TOTAL_FORMS=3&aaw_item-INITIAL_FORMS=2\
         &aaw_item-0-id={i1}&aaw_item-0-qty=5\
         &aaw_item-1-id={i2}&aaw_item-1-qty=2&aaw_item-1-DELETE=on\
         &aaw_item-2-qty=3"
    );
    let (status, body) = post(pool, &format!("/aaw_order/{o}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let new = Item::objects()
        .filter("qty", 3)
        .fetch(pool)
        .await
        .expect("fetch items")
        .first()
        .map(|i| i.id.get().expect("pk").to_string())
        .expect("inserted item");
    let rows = audit_rows(pool, "aaw_item").await;
    let ops: Vec<(&str, &str)> = rows
        .iter()
        .map(|(op, pk, _)| (op.as_str(), pk.as_str()))
        .collect();
    assert_eq!(
        ops,
        [
            ("create", new.as_str()),
            ("delete", i2.as_str()),
            ("update", i1.as_str())
        ]
    );
    assert_eq!(rows[2].2["qty"]["after"], 5, "{:?}", rows[2].2);

    // Best-effort: a failed audit write keeps the save. On PG a failed write
    // inside the transaction would abort it, so the save would be lost.
    matrix::drop_table(pool, "rustango_audit_log").await;
    let form = format!(
        "name=o&aaw_item-TOTAL_FORMS=1&aaw_item-INITIAL_FORMS=1\
         &aaw_item-0-id={i1}&aaw_item-0-qty=9"
    );
    let (status, body) = post(pool, &format!("/aaw_order/{o}"), &form).await;
    audit::ensure_table(pool).await.expect("audit table");
    assert!(status.is_redirection(), "{status}: {body}");
    let qty: Vec<i32> = Item::objects()
        .filter("qty", 9)
        .fetch(pool)
        .await
        .expect("fetch items")
        .iter()
        .map(|i| i.qty)
        .collect();
    assert_eq!(qty, [9], "the save was rolled back");
}

/// The edit form offers no blank row that the save would refuse.
async fn blank_rows_stop_at_max_num(pool: &Pool) {
    let o = seed_order(pool).await;
    // `max_num` is 2 and `extra` 1: a blank row under one item, none under two.
    for (held, blank) in [(1, true), (2, false)] {
        let mut item = Item {
            id: Auto::default(),
            order_id: o,
            qty: held,
        };
        item.insert(pool).await.expect("insert item");
        let req = Request::builder()
            .uri(format!("/aaw_order/{o}/edit"))
            .body(Body::empty())
            .unwrap();
        let app = Builder::new(pool.clone()).admin_prefix("").build();
        let res = app.oneshot(req).await.unwrap();
        let html = res.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&html);
        let last = format!(r#"name="aaw_item-{}-qty""#, held - 1);
        assert!(html.contains(&last), "{html}");
        let next = format!(r#"name="aaw_item-{held}-qty""#);
        assert_eq!(html.contains(&next), blank, "{held} items: {html}");
    }
}

/// A refused inline save (past `max_num`) rolls back and leaves no history,
/// even for a child without `audit(...)`, whose rows are written after the commit.
async fn a_rolled_back_inline_save_leaves_no_history(pool: &Pool) {
    let o = seed_order(pool).await;
    let mut ids = Vec::new();
    for qty in [1, 2] {
        let mut item = Item {
            id: Auto::default(),
            order_id: o,
            qty,
        };
        item.insert(pool).await.expect("insert item");
        ids.push(item.id.get().expect("pk").to_string());
    }
    AuditLog::delete_where("entity_table", "aaw_item", pool)
        .await
        .expect("clear seed audit rows");
    let (i1, i2) = (&ids[0], &ids[1]);
    let form = format!(
        "name=o&aaw_item-TOTAL_FORMS=3&aaw_item-INITIAL_FORMS=2\
         &aaw_item-0-id={i1}&aaw_item-0-qty=5\
         &aaw_item-1-id={i2}&aaw_item-1-qty=2\
         &aaw_item-2-qty=3"
    );
    let (status, body) = post(pool, &format!("/aaw_order/{o}"), &form).await;
    assert!(
        !status.is_redirection(),
        "a third row passed max_num: {body}"
    );
    let qty: Vec<i32> = Item::objects()
        .filter("order_id", o)
        .fetch(pool)
        .await
        .expect("fetch items")
        .iter()
        .map(|i| i.qty)
        .collect();
    assert!(qty.contains(&1) && !qty.contains(&5), "{qty:?}");
    assert_eq!(audit_rows(pool, "aaw_item").await, []);
}

/// An inline DELETE or UPDATE whose audit row cannot be written saves
/// nothing.
async fn inline_delete_and_update_audit_failure_save_nothing(pool: &Pool) {
    let o = seed_order(pool).await;
    let base = break_audit(pool).await;
    let key = |i: usize| format!("{i}{}", &base[1..]);
    for i in 0..2 {
        let values = vec![key(i).into(), o.into(), "n".into()];
        let q = InsertQuery::new(Tag::SCHEMA, vec!["code", "order_id", "note"], values);
        sql::insert_pool(&q, pool).await.expect("seed tag");
    }
    let tag = |code: String| async move {
        Tag::objects()
            .filter("code", code)
            .fetch(pool)
            .await
            .expect("fetch tags")
    };
    let mut leaks = Vec::new();
    for (what, i, extra) in [
        ("delete", 0, "&aaw_tag-0-note=n&aaw_tag-0-DELETE=on"),
        ("update", 1, "&aaw_tag-0-note=changed"),
    ] {
        let form = format!(
            "name=renamed&aaw_tag-TOTAL_FORMS=1&aaw_tag-INITIAL_FORMS=1&aaw_tag-0-code={}{extra}",
            key(i)
        );
        let (status, body) = post(pool, &format!("/aaw_order/{o}"), &form).await;
        let rows = tag(key(i)).await;
        let kept = rows.len() == 1 && rows[0].note == "n";
        if status != StatusCode::OK || !body.contains("Nothing was saved") || !kept {
            leaks.push(format!("{what}: {status}, kept={kept}"));
        }
    }
    let orders = Order::objects().fetch(pool).await.expect("fetch orders");
    assert_eq!(orders[0].name, "o", "the parent edit committed");
    assert!(
        leaks.is_empty(),
        "committed without an audit row: {leaks:#?}"
    );
}

/// An inline row whose audit row cannot be written saves nothing.
async fn inline_child_audit_failure_saves_nothing(pool: &Pool) {
    let o = seed_order(pool).await;
    let code = break_audit(pool).await;
    let form = format!(
        "name=renamed&aaw_tag-TOTAL_FORMS=1&aaw_tag-INITIAL_FORMS=0\
         &aaw_tag-0-code={code}&aaw_tag-0-note=n"
    );
    let (status, body) = post(pool, &format!("/aaw_order/{o}"), &form).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Nothing was saved"), "{body}");
    assert_eq!(Tag::objects().count(pool).await.expect("count"), 0);
    let orders = Order::objects().fetch(pool).await.expect("fetch orders");
    assert_eq!(orders[0].name, "o", "the parent edit committed");
}

/// One note and one live memo under `code`, written without an audit row.
async fn seed_note_and_memo(pool: &Pool, code: &str) {
    for (table, schema) in [("note", Note::SCHEMA), ("memo", Memo::SCHEMA)] {
        let q = InsertQuery::new(
            schema,
            vec!["code", "body"],
            vec![code.into(), table.into()],
        );
        sql::insert_pool(&q, pool).await.expect("seed");
    }
}

async fn note_count(pool: &Pool) -> i64 {
    Note::objects().count(pool).await.expect("count notes")
}

async fn memo_stamped(pool: &Pool, code: &str) -> bool {
    let memos = Memo::objects()
        .with_trashed()
        .filter("code", code)
        .fetch(pool)
        .await;
    memos.expect("fetch memos")[0].deleted_at.is_some()
}

/// `(operation, entity_pk)` of every audit row for `table`, sorted.
async fn audited(pool: &Pool, table: &str) -> Vec<(String, String)> {
    let rows = audit_rows(pool, table).await;
    rows.into_iter().map(|r| (r.0, r.1)).collect()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

/// Single and bulk deletes, soft deletes and restores each write and
/// audit exactly their row.
async fn deletes_and_bulk_actions_are_audited(pool: &Pool) {
    let ok = |(status, body): (StatusCode, String)| {
        assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    };
    seed_note_and_memo(pool, "a").await;
    seed_note_and_memo(pool, "b").await;
    ok(post(pool, "/aaw_note/a/delete", "").await);
    ok(post(
        pool,
        "/aaw_note/__action",
        "action=delete_selected&_selected=b",
    )
    .await);
    assert_eq!(note_count(pool).await, 0);
    let notes = audit_rows(pool, "aaw_note").await;
    assert_eq!(
        notes
            .iter()
            .map(|r| (r.0.as_str(), r.1.as_str()))
            .collect::<Vec<_>>(),
        [("delete", "a"), ("delete", "b")]
    );
    assert!(notes.iter().all(|r| r.2["body"] == "note"), "{notes:?}");

    ok(post(pool, "/aaw_memo/a/delete", "").await);
    assert!(memo_stamped(pool, "a").await);
    ok(post(
        pool,
        "/aaw_memo/__action",
        "action=delete_selected&_selected=b",
    )
    .await);
    assert!(
        memo_stamped(pool, "b").await,
        "the bulk soft delete did not stamp"
    );
    let form = "action=restore_selected&_selected=a&trashed=1";
    ok(post(pool, "/aaw_memo/__action", form).await);
    assert!(!memo_stamped(pool, "a").await);
    assert!(
        memo_stamped(pool, "b").await,
        "the restore touched an unselected row"
    );
    // A bulk action audits as an `update` tagged with its name.
    assert_eq!(
        audited(pool, "aaw_memo").await,
        pairs(&[("soft_delete", "a"), ("soft_delete", "b"), ("update", "a")])
    );
    let memos = audit_rows(pool, "aaw_memo").await;
    assert_eq!(memos[2].2["__action"], "restore_selected", "{memos:?}");
}

/// The status a refused write answers with: the missing-table page on
/// SQLite (no audit table), a 500 on PG and MySQL (an overlong key).
fn refusal_status(pool: &Pool) -> StatusCode {
    if pool.dialect().kind() == DialectKind::Sqlite {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// A delete, soft delete or restore whose audit row cannot be written
/// writes nothing. Each write gets its own rows; leaks are
/// collected so one run shows every path that commits.
async fn delete_audit_failure_keeps_the_row(pool: &Pool) {
    let base = break_audit(pool).await;
    let key = |i: usize| format!("{i}{}", &base[1..]);
    let note_gone = |code: String| async move {
        Note::objects()
            .filter("code", code)
            .count(pool)
            .await
            .expect("count")
            == 0
    };
    for i in 0..5 {
        seed_note_and_memo(pool, &key(i)).await;
    }
    // Trash memo 4 without an audit row, to restore it below.
    let stamp = UpdateQuery::new(
        Memo::SCHEMA,
        vec![Assignment::new(
            "deleted_at",
            SqlValue::DateTime(Utc::now()),
        )],
        WhereExpr::Predicate(Filter::new("code", Op::Eq, SqlValue::String(key(4)))),
    );
    sql::update_pool(&stamp, pool).await.expect("trash");

    let mut leaks = Vec::new();
    let refused = refusal_status(pool);
    let mut check = |what: &'static str, (status, _): (StatusCode, String), wrote: bool| {
        if status != refused || wrote {
            leaks.push(format!("{what}: {status}, wrote={wrote}"));
        }
    };
    let r = post(pool, &format!("/aaw_note/{}/delete", key(0)), "").await;
    check("delete", r, note_gone(key(0)).await);
    let r = post(pool, &format!("/aaw_memo/{}/delete", key(1)), "").await;
    check("soft delete", r, memo_stamped(pool, &key(1)).await);
    let form = |action: &str, i: usize| format!("action={action}&_selected={}&trashed=1", key(i));
    let r = post(pool, "/aaw_note/__action", &form("delete_selected", 2)).await;
    check("bulk delete", r, note_gone(key(2)).await);
    let r = post(pool, "/aaw_memo/__action", &form("delete_selected", 3)).await;
    check("bulk soft delete", r, memo_stamped(pool, &key(3)).await);
    let r = post(pool, "/aaw_memo/__action", &form("restore_selected", 4)).await;
    check("bulk restore", r, !memo_stamped(pool, &key(4)).await);
    assert!(
        leaks.is_empty(),
        "committed without an audit row: {leaks:#?}"
    );
}

/// An admin whose `stamp` action writes in the admin's transaction.
fn stamping_admin(pool: &Pool) -> Router {
    Builder::new(pool.clone())
        .admin_prefix("")
        .register_action(
            "aaw_card",
            "stamp",
            rustango::admin::ActionPerm::Change,
            |mut ctx| {
                let pks = ctx.pks().to_vec();
                Box::pin(async move {
                    let q = UpdateQuery::new(
                        Card::SCHEMA,
                        vec![Assignment::new("body", SqlValue::String("stamped".into()))],
                        WhereExpr::Predicate(Filter::new("code", Op::In, SqlValue::List(pks))),
                    );
                    sql::update_tx(&q, ctx.tx())
                        .await
                        .map_err(|e| rustango::admin::AdminError::Internal(e.to_string()))?;
                    Ok(())
                })
            },
        )
        .build()
}

async fn card_body(pool: &Pool, code: &str) -> String {
    let cards = Card::objects().filter("code", code).fetch(pool).await;
    cards.expect("fetch cards")[0].body.clone()
}

/// A tx action audits in its own write's transaction, so a failed audit
/// row undoes the action's write.
async fn tx_action_audits_in_its_transaction(pool: &Pool) {
    let long = "k".repeat(300);
    for code in ["a", long.as_str()] {
        let q = InsertQuery::new(
            Card::SCHEMA,
            vec!["code", "body"],
            vec![code.into(), "card".into()],
        );
        sql::insert_pool(&q, pool).await.expect("seed");
    }
    let (status, body) = post_to(
        stamping_admin(pool),
        "/aaw_card/__action",
        "action=stamp&_selected=a",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(card_body(pool, "a").await, "stamped");
    let rows = audit_rows(pool, "aaw_card").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), ("update", "a"));
    assert_eq!(rows[0].2["__action"], "stamp", "{rows:?}");

    let key = break_audit(pool).await;
    let form = format!("action=stamp&_selected={key}");
    let (status, body) = post_to(stamping_admin(pool), "/aaw_card/__action", &form).await;
    assert_eq!(status, refusal_status(pool), "{body}");
    assert_eq!(
        card_body(pool, &key).await,
        "card",
        "committed without an audit row"
    );
}

/// An inline DELETE stamps a `soft_delete` child and audits it as a
/// soft delete; the stamped row frees its `max_num` slot.
async fn inline_delete_stamps_a_soft_delete_child(pool: &Pool) {
    let o = seed_order(pool).await;
    let mut step = Step {
        id: Auto::default(),
        order_id: o,
        note: "s".into(),
        deleted_at: None,
    };
    step.insert(pool).await.expect("insert step");
    let id = *step.id.get().expect("pk");
    AuditLog::delete_where("entity_table", "aaw_step", pool)
        .await
        .expect("clear seed audit rows");
    let form = format!(
        "name=o&aaw_step-TOTAL_FORMS=1&aaw_step-INITIAL_FORMS=1\
         &aaw_step-0-id={id}&aaw_step-0-note=s&aaw_step-0-DELETE=on"
    );
    let (status, body) = post(pool, &format!("/aaw_order/{o}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let steps = Step::objects().with_trashed().fetch(pool).await;
    let steps = steps.expect("fetch steps");
    assert_eq!(steps.len(), 1, "the child was hard-deleted");
    assert!(steps[0].deleted_at.is_some(), "the child was not stamped");
    let ops: Vec<String> = audit_rows(pool, "aaw_step")
        .await
        .into_iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(ops, ["soft_delete"]);

    let form = "name=o&aaw_step-TOTAL_FORMS=1&aaw_step-INITIAL_FORMS=0&aaw_step-0-note=t";
    let (status, body) = post(pool, &format!("/aaw_order/{o}"), form).await;
    assert!(
        status.is_redirection(),
        "a trashed row held the slot: {status}: {body}"
    );
}

/// The log holds what was stored: JSON as JSON, a decimal at its scale.
async fn a_logged_value_is_the_stored_one(pool: &Pool) {
    let form = "pin=first&meta=%7B%22a%22%3A%5B1%5D%7D&price=1.5";
    let (status, body) = post(pool, "/aaw_sheet", form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let id = Sheet::objects().fetch(pool).await.expect("sheet")[0].id;
    let id = id.get().expect("pk");
    let form = "pin=second&meta=%7B%22a%22%3A%5B2%5D%7D&price=1.50";
    let (status, body) = post(pool, &format!("/aaw_sheet/{id}"), form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let rows = audit_rows(pool, "aaw_sheet").await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let (created, updated) = (&rows[0].2, &rows[1].2);
    assert_eq!(created["meta"], json!({"a": [1]}), "{created}");
    let meta = json!({"before": {"a": [1]}, "after": {"a": [2]}});
    assert_eq!(updated["meta"], meta, "{updated}");
    assert!(updated.get("price").is_none(), "1.5 is 1.50: {updated}");
    for changes in [created, updated] {
        let text = changes.to_string();
        assert!(
            !text.contains("first") && !text.contains("second"),
            "{text}"
        );
    }
}

/// A field the admin shows as a password is masked in the ORM's own entries.
async fn an_orm_write_masks_a_password_field(pool: &Pool) {
    let mut safe = Safe {
        id: Auto::default(),
        pin: "first".into(),
        note: "a".into(),
    };
    safe.save(pool).await.expect("insert");
    safe.pin = "second".into();
    safe.note = "b".into();
    safe.save(pool).await.expect("update");
    let rows = audit_rows(pool, "aaw_safe").await;
    assert!(!rows.is_empty(), "no entry");
    for (_, _, changes) in &rows {
        let text = changes.to_string();
        assert!(
            !text.contains("first") && !text.contains("second"),
            "{text}"
        );
        assert!(changes.get("pin").is_some(), "the change is named: {text}");
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        inline_child_writes_are_audited,
        inline_writes_of_an_unaudited_child_are_logged,
        blank_rows_stop_at_max_num,
        a_rolled_back_inline_save_leaves_no_history,
        inline_child_audit_failure_saves_nothing,
        inline_delete_and_update_audit_failure_save_nothing,
        deletes_and_bulk_actions_are_audited,
        delete_audit_failure_keeps_the_row,
        inline_delete_stamps_a_soft_delete_child,
        tx_action_audits_in_its_transaction,
        a_logged_value_is_the_stored_one,
        an_orm_write_masks_a_password_field,
    ],
}
