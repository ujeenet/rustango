//! Admin edit forms on every backend: an untouched save keeps what was
//! stored; inline rows take no auto or generated input.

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
use rustango::http::url_codec;
use rustango::orm::audit::AuditLog;
use rustango::prelude::*;
use rustango::sql::{Auto, ExecError, Pool};
use rustango::{tri_dialect_test, Model};
use serde_json::{json, Value};
use std::sync::OnceLock;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_doc")]
#[allow(dead_code)]
pub struct Doc {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    pub meta: Option<Value>,
    #[rustango(max_length = 16, choices = "draft:Draft, live:Live")]
    pub status: String,
}

#[derive(rustango::TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
pub enum Stage {
    Draft,
    #[text_enum(rename = "on_air", label = "Live")]
    Live,
}

/// A `text_enum` field: the admin offers the enum's values only.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_edoc")]
pub struct EDoc {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(text_enum, max_length = 16)]
    pub stage: Stage,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_order")]
#[allow(dead_code)]
pub struct Order {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_line")]
#[allow(dead_code)]
pub struct Line {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aed_order", on = "id")]
    pub order_id: i64,
    pub qty: i64,
    #[rustango(generated_as = "qty * 2")]
    pub twice: i64,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}

rustango::register_admin_inline!(
    parent = "aed_order",
    child = "aed_line",
    fk = "order_id",
    extra = 1,
);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_sorder")]
#[allow(dead_code)]
pub struct SOrder {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_sline")]
#[allow(dead_code)]
pub struct SLine {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aed_sorder", on = "id")]
    pub order_id: i64,
    pub qty: i64,
}

rustango::register_admin_inline!(
    parent = "aed_sorder",
    child = "aed_sline",
    fk = "order_id",
    fields = &["qty"],
);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_cparent")]
#[allow(dead_code)]
pub struct CParent {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 8)]
    pub name: String,
}

/// An inline child whose key and shown field have their own column names.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_cline")]
#[allow(dead_code)]
pub struct CLine {
    #[rustango(primary_key, column = "line_pk")]
    pub id: Auto<i64>,
    #[rustango(fk = "aed_cparent", on = "id")]
    pub parent_id: i64,
    #[rustango(column = "amt")]
    pub amount: i64,
}

rustango::register_admin_inline!(
    parent = "aed_cparent",
    child = "aed_cline",
    fk = "parent_id",
    fields = &["amount"],
);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_slug")]
#[allow(dead_code)]
pub struct Slugged {
    #[rustango(primary_key, max_length = 64)]
    pub slug: String,
    #[rustango(max_length = 32)]
    pub name: Option<String>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_slugref")]
#[allow(dead_code)]
pub struct SlugRef {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aed_slug", on = "slug", max_length = 64)]
    pub slug_id: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_dparent")]
#[allow(dead_code)]
pub struct DParent {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 8)]
    pub name: String,
}

/// An inline child with a defaulted field and a sub-millisecond time.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_dline")]
#[allow(dead_code)]
pub struct DLine {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aed_dparent", on = "id")]
    pub parent_id: i64,
    pub qty: i64,
    #[rustango(max_length = 16, default = "'draft'")]
    pub status: String,
    pub at: Option<DateTime<Utc>>,
}

rustango::register_admin_inline!(
    parent = "aed_dparent",
    child = "aed_dline",
    fk = "parent_id",
    fields = &["qty", "status", "at"],
);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_rparent")]
#[allow(dead_code)]
pub struct RParent {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    pub rank: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_rline")]
#[allow(dead_code)]
pub struct RLine {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aed_rparent", on = "id")]
    pub parent_id: i64,
    pub qty: i64,
    pub done: bool,
}

rustango::register_admin_inline!(
    parent = "aed_rparent",
    child = "aed_rline",
    fk = "parent_id",
    fields = &["qty", "done"],
    extra = 1,
);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_acct")]
#[allow(dead_code)]
pub struct Acct {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 8)]
    pub name: String,
}

/// A child shown twice under one parent, by each of its FKs.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_xfer")]
#[allow(dead_code)]
pub struct Xfer {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aed_acct", on = "id")]
    pub from_id: i64,
    #[rustango(fk = "aed_acct", on = "id")]
    pub to_id: i64,
    pub amount: i64,
    #[rustango(default = "5")]
    pub rank: i64,
    #[rustango(max_length = 16, default = "''")]
    pub note: String,
}

rustango::register_admin_inline!(
    parent = "aed_acct",
    child = "aed_xfer",
    fk = "from_id",
    fields = &["to_id", "amount", "rank", "note"],
    extra = 1,
    readonly_fields = &["note"],
);

rustango::register_admin_inline!(
    parent = "aed_acct",
    child = "aed_xfer",
    fk = "to_id",
    fields = &["from_id", "amount"],
);

/// A nullable text field an app may set to `""`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_note")]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(max_length = 32)]
    pub memo: Option<String>,
    pub score: Option<f64>,
}

/// Text an input cannot show whole, in a form and in an inline row.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "aed_paint",
    admin(formfield_overrides = "shade:color, level:range, mail:email")
)]
#[allow(dead_code)]
pub struct Paint {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(max_length = 60)]
    pub mail: String,
    #[rustango(max_length = 20)]
    pub shade: Option<String>,
    pub level: i32,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_coat", admin(formfield_overrides = "shade:color"))]
#[allow(dead_code)]
pub struct Coat {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aed_paint", on = "id")]
    pub paint_id: i64,
    #[rustango(max_length = 40)]
    pub label: String,
    #[rustango(max_length = 20)]
    pub shade: String,
}

rustango::register_admin_inline!(
    parent = "aed_paint",
    child = "aed_coat",
    fk = "paint_id",
    fields = &["label", "shade"],
);

/// A typed password beside a field the server refuses.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aed_vault", admin(formfield_overrides = "pin:password"))]
#[allow(dead_code)]
pub struct Vault {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub size: i32,
    #[rustango(max_length = 32)]
    pub pin: String,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    fresh_table::<Note>(pool).await;
    fresh_table::<Vault>(pool).await;
    drop_table(pool, "aed_coat").await;
    fresh_table::<Paint>(pool).await;
    fresh_table::<Coat>(pool).await;
    drop_table(pool, "aed_slugref").await;
    fresh_table::<Slugged>(pool).await;
    fresh_table::<SlugRef>(pool).await;
    fresh_table::<Doc>(pool).await;
    fresh_table::<EDoc>(pool).await;
    drop_table(pool, "aed_line").await;
    drop_table(pool, "aed_sline").await;
    drop_table(pool, "aed_cline").await;
    fresh_table::<CParent>(pool).await;
    fresh_table::<CLine>(pool).await;
    fresh_table::<Order>(pool).await;
    fresh_table::<Line>(pool).await;
    fresh_table::<SOrder>(pool).await;
    fresh_table::<SLine>(pool).await;
    drop_table(pool, "aed_dline").await;
    fresh_table::<DParent>(pool).await;
    fresh_table::<DLine>(pool).await;
    drop_table(pool, "aed_rline").await;
    fresh_table::<RParent>(pool).await;
    fresh_table::<RLine>(pool).await;
    drop_table(pool, "aed_xfer").await;
    fresh_table::<Acct>(pool).await;
    fresh_table::<Xfer>(pool).await;
}

/// The detail page lists the first 100 inline rows and 20 audit entries,
/// with links to the rest.
async fn detail_page_bounds_inline_rows_and_history(pool: &Pool) {
    let mut o = SOrder {
        id: Auto::default(),
        name: "o".into(),
    };
    o.insert(pool).await.expect("order");
    let o = *o.id.get().expect("pk");
    for qty in 0..101 {
        let mut l = SLine {
            id: Auto::default(),
            order_id: o,
            qty,
        };
        l.insert(pool).await.expect("line");
    }
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
    AuditLog::delete_where("entity_table", "aed_sorder", pool)
        .await
        .expect("clear audit rows");
    for i in 0..21 {
        let mut e = AuditLog {
            id: Auto::default(),
            entity_table: "aed_sorder".into(),
            entity_pk: o.to_string(),
            operation: "update".into(),
            source: "test".into(),
            changes: json!({ "n": i }),
            occurred_at: Utc::now(),
        };
        e.insert(pool).await.expect("audit row");
    }
    let (status, html) = send(pool, "GET", &format!("/aed_sorder/{o}"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        html.matches(r#"href="/aed_sline/"#).count(),
        100,
        "inline rows"
    );
    assert!(
        html.contains(&format!(r#"href="/aed_sline?order_id={o}""#)),
        "no link to the other rows"
    );
    assert_eq!(
        html.matches(r#"class="audit-changes""#).count(),
        20,
        "audit rows"
    );
}

/// Queries one admin POST runs.
async fn post_counting(pool: &Pool, uri: &str, form: &str) -> (StatusCode, usize) {
    use rustango::testkit::assertions::QueryCounter;
    QueryCounter::scope(async {
        let (status, _) = send(pool, "POST", uri, form).await;
        (status, QueryCounter::current())
    })
    .await
}

/// Saving K unchanged inline rows reads them in one select, not K.
async fn inline_save_reads_children_in_one_select(pool: &Pool) {
    let mut o = SOrder {
        id: Auto::default(),
        name: "o".into(),
    };
    o.insert(pool).await.expect("order");
    let o = *o.id.get().expect("pk");
    let mut form_rows = Vec::new();
    for qty in 0..10 {
        let mut l = SLine {
            id: Auto::default(),
            order_id: o,
            qty,
        };
        l.insert(pool).await.expect("line");
        form_rows.push((*l.id.get().expect("pk"), qty));
    }
    let form = |rows: &[(i64, i64)]| {
        let mut f = format!(
            "name=o&aed_sline-TOTAL_FORMS={n}&aed_sline-INITIAL_FORMS={n}",
            n = rows.len()
        );
        for (i, (id, qty)) in rows.iter().enumerate() {
            f.push_str(&format!("&aed_sline-{i}-id={id}&aed_sline-{i}-qty={qty}"));
        }
        f
    };
    let uri = format!("/aed_sorder/{o}");
    let (s1, one) = post_counting(pool, &uri, &form(&form_rows[..1])).await;
    let (s10, ten) = post_counting(pool, &uri, &form(&form_rows)).await;
    assert!(s1.is_redirection() && s10.is_redirection(), "{s1} {s10}");
    assert_eq!(one, ten, "child reads scale with the rows");
}

/// Signal receivers are process-global; the SQLite arm takes no live lock.
fn signal_lock() -> &'static tokio::sync::Mutex<()> {
    static M: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Inline child writes send one admin signal per row, pre and post.
async fn inline_child_writes_send_admin_signals(pool: &Pool) {
    use rustango::orm::signals::admin as sig;
    use std::sync::{Arc, Mutex};
    let mut o = SOrder {
        id: Auto::default(),
        name: "o".into(),
    };
    o.insert(pool).await.expect("order");
    let o = *o.id.get().expect("pk");
    let mut ids = Vec::new();
    for qty in [1, 2] {
        let mut l = SLine {
            id: Auto::default(),
            order_id: o,
            qty,
        };
        l.insert(pool).await.expect("line");
        ids.push(*l.id.get().expect("pk"));
    }
    let _guard = signal_lock().lock().await;
    sig::clear_all();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = |tag: &'static str| {
        let seen = seen.clone();
        move |table: &'static str, pk: String, extra: &str| {
            if table == "aed_sline" {
                seen.lock().unwrap().push(format!("{tag} {pk}{extra}"));
            }
        }
    };
    let (a, b, c, d) = (
        log("pre_save"),
        log("post_save"),
        log("pre_delete"),
        log("post_delete"),
    );
    sig::connect_admin_pre_save(move |x| {
        a(x.table, x.pk, if x.change { " change" } else { " add" });
        async {}
    });
    sig::connect_admin_post_save(move |x| {
        b(x.table, x.pk, if x.change { " change" } else { " add" });
        async {}
    });
    sig::connect_admin_pre_delete(move |x| {
        c(x.table, x.pk, "");
        async {}
    });
    sig::connect_admin_post_delete(move |x| {
        d(x.table, x.pk, "");
        async {}
    });
    let form = format!(
        "name=o&aed_sline-TOTAL_FORMS=3&aed_sline-INITIAL_FORMS=2\
         &aed_sline-0-id={}&aed_sline-0-qty=5\
         &aed_sline-1-id={}&aed_sline-1-qty=2&aed_sline-1-DELETE=on\
         &aed_sline-2-qty=9",
        ids[0], ids[1]
    );
    let (status, body) = send(pool, "POST", &format!("/aed_sorder/{o}"), &form).await;
    sig::clear_all();
    assert!(status.is_redirection(), "{status}: {body}");
    let added = SLine::objects()
        .fetch(pool)
        .await
        .expect("lines")
        .into_iter()
        .find(|l| l.qty == 9)
        .expect("added row");
    let added = *added.id.get().expect("pk");
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 6, "{seen:?}");
    // Every pre comes before every post: the posts fire after the commit.
    let sorted = |s: &[String]| {
        let mut s = s.to_vec();
        s.sort();
        s
    };
    let mut pre = vec![
        format!("pre_save {} change", ids[0]),
        format!("pre_delete {}", ids[1]),
        "pre_save  add".to_owned(),
    ];
    pre.sort();
    let mut post = vec![
        format!("post_save {} change", ids[0]),
        format!("post_delete {}", ids[1]),
        format!("post_save {added} add"),
    ];
    post.sort();
    assert_eq!(sorted(&seen[..3]), pre, "{seen:?}");
    assert_eq!(sorted(&seen[3..]), post, "{seen:?}");
}

async fn seed_order(pool: &Pool) -> i64 {
    let mut o = Order {
        id: Auto::default(),
        name: "o".into(),
    };
    o.insert(pool).await.expect("order");
    *o.id.get().expect("pk")
}

async fn lines(pool: &Pool) -> Vec<Line> {
    Line::objects().fetch(pool).await.expect("lines")
}

/// Inline rows render no input for auto and generated fields, and a
/// row added or edited without them saves.
async fn inline_rows_take_no_auto_or_generated_input(pool: &Pool) {
    let o = seed_order(pool).await;
    let add = "name=o&aed_line-TOTAL_FORMS=1&aed_line-INITIAL_FORMS=0&aed_line-0-qty=3";
    let (status, body) = send(pool, "POST", &format!("/aed_order/{o}"), add).await;
    assert!(status.is_redirection(), "add: {status} {body}");
    let before = lines(pool).await.remove(0);
    let lid = *before.id.get().expect("pk");
    let stamp = *before.created_at.get().expect("stamped");

    let (status, html) = send(pool, "GET", &format!("/aed_order/{o}/edit"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    for f in ["created_at", "twice", "id"] {
        for i in 0..2 {
            let name = format!(r#"name="aed_line-{i}-{f}""#);
            let hidden = format!(r#"type="hidden" {name}"#);
            assert!(
                !html.contains(&name) || (f == "id" && html.contains(&hidden)),
                "input for {f} in row {i}"
            );
        }
    }

    let edit = format!(
        "name=o&aed_line-TOTAL_FORMS=1&aed_line-INITIAL_FORMS=1\
         &aed_line-0-id={lid}&aed_line-0-qty=5"
    );
    let (status, body) = send(pool, "POST", &format!("/aed_order/{o}"), &edit).await;
    assert!(status.is_redirection(), "edit: {status} {body}");
    let after = lines(pool).await.remove(0);
    assert_eq!(after.qty, 5);
    assert_eq!(after.twice, 10);
    assert_eq!(after.created_at.get(), Some(&stamp), "created_at rewritten");
}

async fn send(pool: &Pool, method: &str, uri: &str, form: &str) -> (StatusCode, String) {
    let app = Builder::new(pool.clone()).admin_prefix("").build();
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_owned()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// What a browser submits for control `name` of the rendered form.
fn shown(html: &str, name: &str) -> String {
    let open = format!(r#"name="{name}""#);
    let at = html
        .find(&open)
        .unwrap_or_else(|| panic!("no `{name}` control"));
    let tag_start = html[..at].rfind('<').unwrap();
    let rest = &html[tag_start..];
    if rest.starts_with("<textarea") {
        let body = &rest[rest.find('>').unwrap() + 1..];
        return unescape(&body[..body.find("</textarea>").unwrap()]);
    }
    if rest.starts_with("<select") {
        let select = &rest[..rest.find("</select>").unwrap()];
        let options: Vec<&str> = select.split("<option").skip(1).collect();
        let pick = options
            .iter()
            .find(|o| o[..o.find('>').unwrap()].contains(" selected"))
            .or(options.first())
            .expect("an option");
        let v = &pick[pick.find("value=\"").unwrap() + 7..];
        return unescape(&v[..v.find('"').unwrap()]);
    }
    let tag = &rest[..rest.find('>').unwrap()];
    let v = &tag[tag.find("value=\"").unwrap() + 7..];
    unescape(&v[..v.find('"').unwrap()])
}

fn encode(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", url_codec::url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Seed one doc, then rename it through the edit form as a browser would.
async fn rename_through_the_form(pool: &Pool, meta: Option<Value>, legacy: bool) -> Doc {
    let mut d = Doc {
        id: Auto::default(),
        name: "a".into(),
        meta,
        status: "draft".into(),
    };
    d.insert(pool).await.expect("insert");
    let id = *d.id.get().expect("pk");
    if legacy {
        // Written before `choices` dropped it; the ORM refuses it now.
        rustango::sql::raw_execute_pool("UPDATE aed_doc SET status = 'legacy'", Vec::new(), pool)
            .await
            .expect("legacy status");
    }
    let (status, html) = send(pool, "GET", &format!("/aed_doc/{id}/edit"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let form = encode(&[
        ("name", "renamed".to_owned()),
        ("meta", shown(&html, "meta")),
        ("status", shown(&html, "status")),
    ]);
    let (status, body) = send(pool, "POST", &format!("/aed_doc/{id}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let row = Doc::objects().fetch(pool).await.expect("fetch").remove(0);
    assert_eq!(row.name, "renamed");
    row
}

/// An edit inside a caller's `atomic` block rolls back with it.
async fn edit_rolls_back_with_the_callers_block(pool: &Pool) {
    let mut d = Doc {
        id: Auto::default(),
        name: "a".into(),
        meta: None,
        status: "draft".into(),
    };
    d.insert(pool).await.expect("insert");
    let id = *d.id.get().expect("pk");
    let q = pool.clone();
    let res: Result<(), ExecError> = rustango::atomic!(pool, |_tx| {
        let (status, html) = send(&q, "GET", &format!("/aed_doc/{id}/edit"), "").await;
        assert_eq!(status, StatusCode::OK, "{html}");
        let form = encode(&[
            ("name", "renamed".to_owned()),
            ("meta", shown(&html, "meta")),
            ("status", shown(&html, "status")),
        ]);
        let (status, body) = send(&q, "POST", &format!("/aed_doc/{id}"), &form).await;
        assert!(status.is_redirection(), "{status}: {body}");
        Err(ExecError::Sql(rustango::sql::SqlError::EmptyInList))
    })
    .await;
    assert!(res.is_err());
    let row = Doc::objects().fetch(pool).await.expect("fetch").remove(0);
    assert_eq!(row.name, "a", "the edit outlived the rolled-back block");
}

/// A nullable `{}` survives a save that only renames the row.
async fn untouched_nullable_json_object_is_kept(pool: &Pool) {
    let row = rename_through_the_form(pool, Some(json!({})), false).await;
    assert_eq!(row.meta, Some(json!({})), "nullable {{}} lost");
}

/// A stored `""` and a NULL both survive a save that only renames the row.
async fn untouched_empty_string_is_kept(pool: &Pool) {
    for memo in [Some(String::new()), None] {
        let mut n = Note {
            id: Auto::default(),
            name: "a".into(),
            memo: memo.clone(),
            score: None,
        };
        n.insert(pool).await.expect("insert");
        let id = *n.id.get().expect("pk");
        let (status, html) = send(pool, "GET", &format!("/aed_note/{id}/edit"), "").await;
        assert_eq!(status, StatusCode::OK, "{html}");
        let form = encode(&[
            ("name", "renamed".to_owned()),
            ("memo", shown(&html, "memo")),
        ]);
        let (status, body) = send(pool, "POST", &format!("/aed_note/{id}"), &form).await;
        assert!(status.is_redirection(), "{status}: {body}");
        let row = Note::objects().fetch(pool).await.expect("fetch").remove(0);
        assert_eq!(
            (row.name.as_str(), row.memo.clone()),
            ("renamed", memo),
            "memo rewritten"
        );
        row.delete(pool).await.expect("delete");
    }
}

/// What a browser posts back for every control of an untouched form: a
/// one-line input drops line breaks, an email its outer spaces, a colour
/// or a slider what it cannot show. Unticked boxes are left out.
fn browser_form(html: &str, names: &[&str]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in names {
        let Some(tag) = control(html, name) else {
            continue;
        };
        if tag.contains(r#"type="checkbox""#) {
            if tag.contains(" checked") {
                out.push(((*name).to_owned(), "1".to_owned()));
            }
            continue;
        }
        let mut v = shown(html, name);
        if tag.starts_with("<input") {
            v = v.replace(['\r', '\n'], "");
        }
        if tag.contains(r#"type="email""#) {
            v = v.trim().to_owned();
        }
        if tag.contains(r#"type="color""#) {
            let plain = v.len() == 7 && v.starts_with('#');
            v = if plain {
                v.to_lowercase()
            } else {
                "#000000".to_owned()
            };
        }
        if tag.contains(r#"type="range""#) {
            v = v.parse::<i64>().unwrap().clamp(0, 100).to_string();
        }
        out.push(((*name).to_owned(), v));
    }
    out
}

const PAINT: &[&str] = &[
    "name",
    "mail",
    "shade",
    "keep-shade",
    "level",
    "keep-level",
    "aed_coat-TOTAL_FORMS",
    "aed_coat-INITIAL_FORMS",
    "aed_coat-0-id",
    "aed_coat-0-label",
    "aed_coat-0-shade",
    "aed_coat-0-keep-shade",
];

/// A paint with one coat, all in values an input would change.
async fn seed_paint(pool: &Pool, shade: &str, level: i32) -> i64 {
    let mut p = Paint {
        id: Auto::default(),
        name: "one\ntwo".into(),
        mail: " a@b.example ".into(),
        shade: Some(shade.into()),
        level,
    };
    p.insert(pool).await.expect("paint");
    let id = *p.id.get().expect("pk");
    let mut c = Coat {
        id: Auto::default(),
        paint_id: id,
        label: "up\r\ndown".into(),
        shade: shade.into(),
    };
    c.insert(pool).await.expect("coat");
    id
}

async fn paint(pool: &Pool, id: i64) -> (Paint, Coat) {
    let p = Paint::objects()
        .filter("id", id)
        .fetch(pool)
        .await
        .expect("paint")
        .remove(0);
    let c = Coat::objects()
        .filter("paint_id", id)
        .fetch(pool)
        .await
        .expect("coat")
        .remove(0);
    (p, c)
}

/// An untouched save keeps text with line breaks or outer spaces, and a
/// colour or a number its input cannot show; in an inline row too.
async fn untouched_values_an_input_would_change_are_kept(pool: &Pool) {
    for (shade, level) in [("red", 500), ("#F00", -7), ("#AABBCC", 40)] {
        let id = seed_paint(pool, shade, level).await;
        let (status, html) = send(pool, "GET", &format!("/aed_paint/{id}/edit"), "").await;
        assert_eq!(status, StatusCode::OK, "{html}");
        let form = browser_form(&html, PAINT);
        let form: Vec<(&str, String)> = form.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let (status, body) = send(pool, "POST", &format!("/aed_paint/{id}"), &encode(&form)).await;
        assert!(status.is_redirection(), "{shade}: {status}: {body}");
        let (p, c) = paint(pool, id).await;
        assert_eq!(
            (p.name.as_str(), p.mail.as_str()),
            ("one\ntwo", " a@b.example ")
        );
        assert_eq!((p.shade.as_deref(), p.level), (Some(shade), level));
        assert_eq!((c.label.as_str(), c.shade.as_str()), ("up\r\ndown", shade));
    }
}

/// Unticking "Keep" saves the picked colour and number.
async fn a_new_colour_replaces_a_kept_one(pool: &Pool) {
    let id = seed_paint(pool, "red", 500).await;
    let (_, html) = send(pool, "GET", &format!("/aed_paint/{id}/edit"), "").await;
    assert!(html.contains("Keep <code>red</code>"), "{html}");
    assert!(html.contains("Keep <code>500</code>"), "{html}");
    let picked = |k: &str| match k {
        k if k.ends_with("shade") => Some("#112233"),
        "level" => Some("30"),
        _ => None,
    };
    let form = browser_form(&html, PAINT);
    let form: Vec<(&str, String)> = form
        .iter()
        .filter(|(k, _)| !k.contains("keep-"))
        .map(|(k, v)| {
            (
                k.as_str(),
                picked(k).map_or_else(|| v.clone(), str::to_owned),
            )
        })
        .collect();
    let (status, body) = send(pool, "POST", &format!("/aed_paint/{id}"), &encode(&form)).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let (p, c) = paint(pool, id).await;
    assert_eq!((p.shade.as_deref(), p.level), (Some("#112233"), 30));
    assert_eq!(c.shade, "#112233");
}

/// The refused form never sends a password back, and says so at its input.
async fn a_refused_form_asks_for_the_typed_password_again(pool: &Pool) {
    let mut v = Vault {
        id: Auto::default(),
        size: 1,
        pin: "old".into(),
    };
    v.insert(pool).await.expect("vault");
    let id = *v.id.get().expect("pk");
    let again = r#"id="pin-error">The new value was not saved. Type it again.</p>"#;
    let (status, body) = send(pool, "POST", &format!("/aed_vault/{id}"), "size=x&pin=n3w").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("n3w"), "{body}");
    assert!(body.contains(again), "{body}");
    // Left empty, it means "keep": nothing to say.
    let (_, body) = send(pool, "POST", &format!("/aed_vault/{id}"), "size=x&pin=").await;
    assert!(!body.contains(again), "{body}");
}

/// NaN and infinity re-show the form; the row keeps its value.
async fn non_finite_float_is_refused(pool: &Pool) {
    let mut n = Note {
        id: Auto::default(),
        name: "a".into(),
        memo: None,
        score: Some(1.5),
    };
    n.insert(pool).await.expect("insert");
    let id = *n.id.get().expect("pk");
    for bad in ["NaN", "inf", "-infinity"] {
        let form = encode(&[("name", "a".to_owned()), ("score", bad.to_owned())]);
        let (status, body) = send(pool, "POST", &format!("/aed_note/{id}"), &form).await;
        assert!(!status.is_redirection(), "{bad} saved: {status} {body}");
        let row = Note::objects().fetch(pool).await.expect("fetch").remove(0);
        assert_eq!(row.score, Some(1.5), "{bad}");
    }
    n.delete(pool).await.expect("delete");
}

/// An off-list value is a form error; the enum's stored names save.
async fn text_enum_off_list_value_is_a_form_error(pool: &Pool) {
    let mut d = EDoc {
        id: Auto::default(),
        stage: Stage::Draft,
    };
    d.insert(pool).await.expect("insert");
    let id = *d.id.get().expect("pk");
    let (status, html) = send(pool, "GET", &format!("/aed_edoc/{id}/edit"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains("<select") && html.contains("on_air"),
        "{html}"
    );
    for bad in ["Live", "live", "bogus"] {
        let form = encode(&[("stage", bad.to_owned())]);
        let (status, body) = send(pool, "POST", &format!("/aed_edoc/{id}"), &form).await;
        assert!(!status.is_redirection(), "{bad} saved: {status}");
        assert!(
            body.contains(&format!("value `{bad}` is not one of the declared choices")),
            "{bad}: {body}"
        );
    }
    let row = EDoc::objects().fetch(pool).await.expect("fetch").remove(0);
    assert_eq!(row.stage, Stage::Draft);
    let form = encode(&[("stage", "on_air".to_owned())]);
    let (status, body) = send(pool, "POST", &format!("/aed_edoc/{id}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let row = EDoc::objects().fetch(pool).await.expect("fetch").remove(0);
    assert_eq!(row.stage, Stage::Live);
}

/// A stored value outside `choices` survives a rename.
async fn untouched_unknown_choice_is_kept(pool: &Pool) {
    let row = rename_through_the_form(pool, None, true).await;
    assert_eq!(row.status, "legacy", "unknown choice overwritten");
    assert_eq!(row.meta, None);
}

/// A plain field sent as shown still overwrites a change made after the
/// form loaded: only lossy prefills are left out of the UPDATE.
async fn stale_form_still_wins(pool: &Pool) {
    use rustango::orm::signals::admin as sig;
    let mut d = Doc {
        id: Auto::default(),
        name: "a".into(),
        meta: None,
        status: "draft".into(),
    };
    d.insert(pool).await.expect("insert");
    let id = *d.id.get().expect("pk");
    let (status, html) = send(pool, "GET", &format!("/aed_doc/{id}/edit"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let form = encode(&[
        ("name", shown(&html, "name")),
        ("meta", shown(&html, "meta")),
        ("status", shown(&html, "status")),
    ]);
    let _guard = signal_lock().lock().await;
    sig::clear_all();
    // Another writer renames the row between the form's read and its UPDATE.
    let other = pool.clone();
    sig::connect_admin_pre_save(move |x| {
        let other = other.clone();
        async move {
            if x.table == "aed_doc" {
                let mut row = Doc::objects().fetch(&other).await.expect("fetch").remove(0);
                row.name = "z".into();
                row.save(&other).await.expect("concurrent edit");
            }
        }
    });
    let (status, body) = send(pool, "POST", &format!("/aed_doc/{id}"), &form).await;
    sig::clear_all();
    assert!(status.is_redirection(), "{status}: {body}");
    let row = Doc::objects().fetch(pool).await.expect("fetch").remove(0);
    assert_eq!(row.name, "a", "the submitted value lost to a later write");
}

/// Inline rows show a key and a field stored under other column names, and
/// an untouched save keeps the row instead of adding a copy.
async fn inline_rows_read_renamed_columns(pool: &Pool) {
    let mut p = CParent {
        id: Auto::default(),
        name: "p".into(),
    };
    p.insert(pool).await.expect("parent");
    let p = *p.id.get().expect("pk");
    let mut l = CLine {
        id: Auto::default(),
        parent_id: p,
        amount: 4242,
    };
    l.insert(pool).await.expect("line");
    let l = *l.id.get().expect("pk");

    let (status, html) = send(pool, "GET", &format!("/aed_cparent/{p}"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains(&format!(r#"href="/aed_cline/{l}""#)),
        "{html}"
    );
    assert!(html.contains("4242"), "the shown field is blank: {html}");

    let (status, html) = send(pool, "GET", &format!("/aed_cparent/{p}/edit"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let key = shown(&html, "aed_cline-0-id");
    assert_eq!(key, l.to_string(), "the row's hidden key");
    let form = format!(
        "name=p&aed_cline-TOTAL_FORMS=1&aed_cline-INITIAL_FORMS=1&aed_cline-0-id={key}&aed_cline-0-amount=4242"
    );
    let (status, body) = send(pool, "POST", &format!("/aed_cparent/{p}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(CLine::objects().count(pool).await.expect("count"), 1);
}

/// Keys that a raw URL segment would misroute, split or reject.
const AWKWARD_SLUGS: &[&str] = &["a/b", "a?b", "a#b", "50%", "a b", "café ü"];

async fn seed_slugs(pool: &Pool) {
    for slug in std::iter::once("a").chain(AWKWARD_SLUGS.iter().copied()) {
        let row = Slugged {
            slug: slug.to_owned(),
            name: Some(format!("n-{slug}")),
        };
        row.insert(pool).await.expect("insert slug");
    }
}

async fn slug_name(pool: &Pool, slug: &str) -> Option<String> {
    Slugged::objects()
        .filter("slug", slug.to_owned())
        .fetch(pool)
        .await
        .expect("fetch")
        .remove(0)
        .name
}

/// Detail, edit and delete links carry a string key as one encoded
/// segment, and following them reaches that row only.
async fn string_pk_links_are_encoded(pool: &Pool) {
    seed_slugs(pool).await;
    for slug in AWKWARD_SLUGS {
        let enc = url_codec::url_encode(slug);
        let (status, html) = send(pool, "GET", &format!("/aed_slug/{enc}"), "").await;
        assert_eq!(status, StatusCode::OK, "{slug}: {html}");
        for link in [
            format!(r#"href="/aed_slug/{enc}/edit""#),
            format!(r#"action="/aed_slug/{enc}/delete""#),
        ] {
            assert!(html.contains(&link), "{slug}: no {link}");
        }
        let (status, html) = send(pool, "GET", &format!("/aed_slug/{enc}/edit"), "").await;
        assert_eq!(status, StatusCode::OK, "{slug}: {html}");
        let html = html.replace("&#x2F;", "/");
        for link in [
            format!(r#"action="/aed_slug/{enc}""#),
            format!(r#"href="/aed_slug/{enc}">"#),
        ] {
            assert!(html.contains(&link), "{slug}: no {link}");
        }
        let form = encode(&[("name", format!("renamed-{slug}"))]);
        let (status, body) = send(pool, "POST", &format!("/aed_slug/{enc}"), &form).await;
        assert!(status.is_redirection(), "{slug}: {status}: {body}");
        assert_eq!(
            slug_name(pool, slug).await.as_deref(),
            Some(&*format!("renamed-{slug}"))
        );
    }
    assert_eq!(
        slug_name(pool, "a").await.as_deref(),
        Some("n-a"),
        "row `a` touched"
    );
}

/// A string FK cell on the list links to the target row's encoded URL.
async fn string_fk_cell_link_is_encoded(pool: &Pool) {
    seed_slugs(pool).await;
    for slug in AWKWARD_SLUGS {
        let mut r = SlugRef {
            id: Auto::default(),
            slug_id: (*slug).to_owned(),
        };
        r.insert(pool).await.expect("insert ref");
    }
    let (status, html) = send(pool, "GET", "/aed_slugref", "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    for slug in AWKWARD_SLUGS {
        let enc = url_codec::url_encode(slug);
        let link = format!(r#"href="/aed_slug/{enc}""#);
        assert!(html.contains(&link), "{slug}: no {link} in {html}");
    }
}

/// A user without `{table}.change` opening an edit link lands on the
/// read-only detail page instead of a form whose save is refused.
async fn read_only_edit_link_shows_detail(pool: &Pool) {
    seed_slugs(pool).await;
    let enc = url_codec::url_encode("a/b");
    let builders = [
        Builder::new(pool.clone()).with_user_perms(["aed_slug.view".to_owned()]),
        Builder::new(pool.clone()).read_only(["aed_slug"]),
    ];
    for builder in builders {
        let app = builder.admin_prefix("").build();
        let req = Request::builder()
            .uri(format!("/aed_slug/{enc}/edit"))
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert!(res.status().is_redirection(), "{}", res.status());
        let to = res.headers()["location"].to_str().unwrap().to_owned();
        assert_eq!(to, format!("/aed_slug/{enc}"));
    }
}

async fn seed_dparent(pool: &Pool) -> i64 {
    let mut p = DParent {
        id: Auto::default(),
        name: "p".into(),
    };
    p.insert(pool).await.expect("parent");
    *p.id.get().expect("pk")
}

/// An inline add row that does not send a defaulted field gets the column default.
async fn inline_add_row_takes_the_column_default(pool: &Pool) {
    let p = seed_dparent(pool).await;
    let add = "name=p&aed_dline-TOTAL_FORMS=1&aed_dline-INITIAL_FORMS=0&aed_dline-0-qty=3";
    let (status, body) = send(pool, "POST", &format!("/aed_dparent/{p}"), add).await;
    assert!(status.is_redirection(), "add: {status} {body}");
    let rows = DLine::objects().fetch(pool).await.expect("lines");
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].qty, rows[0].status.as_str()), (3, "draft"));
}

/// Editing one field of an inline row keeps a time the input shows only to ms.
async fn inline_edit_keeps_microseconds(pool: &Pool) {
    let p = seed_dparent(pool).await;
    let at = DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut line = DLine {
        id: Auto::default(),
        parent_id: p,
        qty: 1,
        status: "live".into(),
        at: Some(at),
    };
    line.insert(pool).await.expect("line");
    let lid = *line.id.get().expect("pk");
    let (status, html) = send(pool, "GET", &format!("/aed_dparent/{p}/edit"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let form = encode(&[
        ("name", "p".into()),
        ("aed_dline-TOTAL_FORMS", "1".into()),
        ("aed_dline-INITIAL_FORMS", "1".into()),
        ("aed_dline-0-id", lid.to_string()),
        ("aed_dline-0-qty", "2".into()),
        ("aed_dline-0-status", shown(&html, "aed_dline-0-status")),
        ("aed_dline-0-at", shown(&html, "aed_dline-0-at")),
    ]);
    let (status, body) = send(pool, "POST", &format!("/aed_dparent/{p}"), &form).await;
    assert!(status.is_redirection(), "edit: {status} {body}");
    let after = DLine::objects().fetch(pool).await.expect("lines").remove(0);
    assert_eq!((after.qty, after.at), (2, Some(at)));
}

/// A refused save shows the form again with the typed inline rows.
async fn refused_edit_keeps_the_typed_inline_rows(pool: &Pool) {
    let mut p = RParent {
        id: Auto::default(),
        name: "p".into(),
        rank: 1,
    };
    p.insert(pool).await.expect("parent");
    let pid = *p.id.get().expect("pk");
    let mut l = RLine {
        id: Auto::default(),
        parent_id: pid,
        qty: 1,
        done: false,
    };
    l.insert(pool).await.expect("line");
    let lid = *l.id.get().expect("pk");
    let form = |rank: &str, new_qty: &str| {
        format!(
            "name=p&rank={rank}&aed_rline-TOTAL_FORMS=2&aed_rline-INITIAL_FORMS=1\
             &aed_rline-0-id={lid}&aed_rline-0-qty=77&aed_rline-0-done=true\
             &aed_rline-0-DELETE=on&aed_rline-1-qty={new_qty}"
        )
    };
    // A parent field error, then an inline row error.
    for (rank, new_qty) in [("abc", "5"), ("2", "abc")] {
        let (status, html) = send(
            pool,
            "POST",
            &format!("/aed_rparent/{pid}"),
            &form(rank, new_qty),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{html}");
        assert_eq!(shown(&html, "aed_rline-TOTAL_FORMS"), "2", "{html}");
        assert_eq!(shown(&html, "aed_rline-0-qty"), "77", "typed edit lost");
        assert_eq!(
            shown(&html, "aed_rline-1-qty"),
            new_qty,
            "typed new row lost"
        );
        for (name, what) in [
            ("aed_rline-0-done", "box"),
            ("aed_rline-0-DELETE", "delete box"),
        ] {
            let at = html.find(&format!(r#"name="{name}""#)).expect(name);
            let tag = &html[html[..at].rfind('<').unwrap()..];
            assert!(
                tag[..tag.find('>').unwrap()].contains(" checked"),
                "{what} unchecked"
            );
        }
        assert!(
            html.replace("&#x2F;", "/")
                .contains(&format!(r#"action="/aed_rparent/{pid}""#)),
            "form action"
        );
    }
    let stored = RLine::objects().fetch(pool).await.expect("lines");
    assert_eq!(stored.len(), 1, "a refused save wrote rows");
    assert_eq!(stored[0].qty, 1, "a refused save wrote the row");
}

/// A refused save keys the typed inline rows by PK: a row deleted meanwhile
/// shows as an error, and the others keep their own values.
async fn refused_edit_keys_typed_rows_by_pk(pool: &Pool) {
    let mut p = RParent {
        id: Auto::default(),
        name: "p".into(),
        rank: 1,
    };
    p.insert(pool).await.expect("parent");
    let pid = *p.id.get().expect("pk");
    let mut lines = Vec::new();
    for qty in [1, 2, 3] {
        let mut l = RLine {
            id: Auto::default(),
            parent_id: pid,
            qty,
            done: false,
        };
        l.insert(pool).await.expect("line");
        lines.push(l);
    }
    let [a, b, c] = [0, 1, 2].map(|i| *lines[i].id.get().expect("pk"));
    // Another user deletes b after the page loaded.
    lines[1].delete(pool).await.expect("delete b");
    let form = format!(
        "name=p&rank=abc&aed_rline-TOTAL_FORMS=4&aed_rline-INITIAL_FORMS=3\
         &aed_rline-0-id={a}&aed_rline-0-qty=10\
         &aed_rline-1-id={b}&aed_rline-1-qty=20\
         &aed_rline-2-id={c}&aed_rline-2-qty=30\
         &aed_rline-3-qty=40"
    );
    let (status, html) = send(pool, "POST", &format!("/aed_rparent/{pid}"), &form).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(shown(&html, "aed_rline-INITIAL_FORMS"), "2", "{html}");
    assert_eq!(shown(&html, "aed_rline-TOTAL_FORMS"), "3", "{html}");
    let rows = [
        (
            shown(&html, "aed_rline-0-id"),
            shown(&html, "aed_rline-0-qty"),
        ),
        (
            shown(&html, "aed_rline-1-id"),
            shown(&html, "aed_rline-1-qty"),
        ),
    ];
    assert_eq!(
        rows,
        [(a.to_string(), "10".into()), (c.to_string(), "30".into())],
        "typed values moved to another row"
    );
    assert_eq!(shown(&html, "aed_rline-2-qty"), "40", "typed new row lost");
    assert!(!html.contains("aed_rline-3-"), "an extra slot: {html}");
    assert!(
        html.contains(&format!("Row {b} is not in this list")),
        "the gone row is not flagged: {html}"
    );

    // Save the form as shown, parent fixed: each row keeps its own data.
    let resubmit = encode(&[
        ("name", "p".into()),
        ("rank", "2".into()),
        ("aed_rline-TOTAL_FORMS", "3".into()),
        ("aed_rline-INITIAL_FORMS", "2".into()),
        ("aed_rline-0-id", rows[0].0.clone()),
        ("aed_rline-0-qty", rows[0].1.clone()),
        ("aed_rline-1-id", rows[1].0.clone()),
        ("aed_rline-1-qty", rows[1].1.clone()),
        ("aed_rline-2-qty", "40".into()),
    ]);
    let (status, body) = send(pool, "POST", &format!("/aed_rparent/{pid}"), &resubmit).await;
    assert!(status.is_redirection(), "save: {status} {body}");
    let mut stored: Vec<(i64, i64)> = RLine::objects()
        .fetch(pool)
        .await
        .expect("lines")
        .into_iter()
        .map(|l| (*l.id.get().expect("pk"), l.qty))
        .collect();
    stored.sort_unstable();
    assert_eq!(&stored[..2], [(a, 10), (c, 30)]);
    assert_eq!((stored.len(), stored[2].1), (3, 40));
}

/// Two accounts, a transfer each way; returns (a, b, a→b, b→a).
async fn seed_xfers(pool: &Pool) -> (i64, i64, i64, i64) {
    let mut ids = Vec::new();
    for name in ["a", "b"] {
        let mut acct = Acct {
            id: Auto::default(),
            name: name.into(),
        };
        acct.insert(pool).await.expect("acct");
        ids.push(*acct.id.get().expect("pk"));
    }
    let (a, b) = (ids[0], ids[1]);
    for (from_id, to_id, amount) in [(a, b, 1), (b, a, 2)] {
        let mut x = Xfer {
            id: Auto::default(),
            from_id,
            to_id,
            amount,
            rank: 1,
            note: format!("n{amount}"),
        };
        x.insert(pool).await.expect("xfer");
        ids.push(*x.id.get().expect("pk"));
    }
    (a, b, ids[2], ids[3])
}

/// The opening tag of control `name`.
fn control<'a>(html: &'a str, name: &str) -> Option<&'a str> {
    let at = html.find(&format!(r#"name="{name}""#))?;
    let start = html[..at].rfind('<')?;
    Some(&html[start..at + html[at..].find('>')?])
}

/// The panel prefix whose rows carry field `field`.
fn panel_prefix(html: &str, field: &str) -> String {
    html.split(r#"name=""#)
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .filter_map(|n| n.strip_suffix("-TOTAL_FORMS"))
        .find(|p| html.contains(&format!(r#"name="{p}-0-{field}""#)))
        .unwrap_or_else(|| panic!("no panel with {field}"))
        .to_owned()
}

/// Two inlines of one child table post apart; each saves its own row.
async fn two_inlines_of_one_child_keep_their_rows_apart(pool: &Pool) {
    let (a, b, ab, ba) = seed_xfers(pool).await;
    let (status, html) = send(pool, "GET", &format!("/aed_acct/{a}/edit"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let (out, inn) = (panel_prefix(&html, "to_id"), panel_prefix(&html, "from_id"));
    assert_ne!(out, inn, "one prefix for both panels");
    assert_eq!(shown(&html, &format!("{out}-0-id")), ab.to_string());
    assert_eq!(shown(&html, &format!("{inn}-0-id")), ba.to_string());
    let k = |p: &str, rest: &str| format!("{p}-{rest}");
    let form = encode(&[
        ("name", "a".into()),
        (&k(&out, "TOTAL_FORMS"), "1".into()),
        (&k(&out, "INITIAL_FORMS"), "1".into()),
        (&k(&out, "0-id"), ab.to_string()),
        (&k(&out, "0-to_id"), b.to_string()),
        (&k(&out, "0-amount"), "10".into()),
        (&k(&out, "0-rank"), "1".into()),
        (&k(&inn, "TOTAL_FORMS"), "1".into()),
        (&k(&inn, "INITIAL_FORMS"), "1".into()),
        (&k(&inn, "0-id"), ba.to_string()),
        (&k(&inn, "0-from_id"), b.to_string()),
        (&k(&inn, "0-amount"), "20".into()),
    ]);
    let (status, body) = send(pool, "POST", &format!("/aed_acct/{a}"), &form).await;
    assert!(status.is_redirection(), "save: {status} {body}");
    let mut got: Vec<(i64, i64)> = Xfer::objects()
        .fetch(pool)
        .await
        .expect("xfers")
        .into_iter()
        .map(|x| (*x.id.get().expect("pk"), x.amount))
        .collect();
    got.sort_unstable();
    assert_eq!(got, [(ab, 10), (ba, 20)]);
}

/// An inline's read-only field shows as text, on stored and blank rows, and
/// a posted value for it is not saved.
async fn inline_read_only_field_shows_as_text(pool: &Pool) {
    let (a, b, ab, ba) = seed_xfers(pool).await;
    let (status, html) = send(pool, "GET", &format!("/aed_acct/{a}/edit"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let (out, inn) = (panel_prefix(&html, "to_id"), panel_prefix(&html, "from_id"));
    for i in 0..2 {
        let name = format!("{out}-{i}-note");
        assert!(control(&html, &name).is_none(), "input for {name}");
    }
    assert!(
        html.contains(r#"<span class="readonly">n1</span>"#),
        "{html}"
    );
    let k = |p: &str, rest: &str| format!("{p}-{rest}");
    let form = encode(&[
        ("name", "a".into()),
        (&k(&out, "TOTAL_FORMS"), "1".into()),
        (&k(&out, "INITIAL_FORMS"), "1".into()),
        (&k(&out, "0-id"), ab.to_string()),
        (&k(&out, "0-to_id"), b.to_string()),
        (&k(&out, "0-amount"), "1".into()),
        (&k(&out, "0-rank"), "1".into()),
        (&k(&out, "0-note"), "forged".into()),
        (&k(&inn, "TOTAL_FORMS"), "1".into()),
        (&k(&inn, "INITIAL_FORMS"), "1".into()),
        (&k(&inn, "0-id"), ba.to_string()),
        (&k(&inn, "0-from_id"), b.to_string()),
        (&k(&inn, "0-amount"), "2".into()),
    ]);
    let (status, body) = send(pool, "POST", &format!("/aed_acct/{a}"), &form).await;
    assert!(status.is_redirection(), "save: {status} {body}");
    let notes: Vec<String> = Xfer::objects()
        .fetch(pool)
        .await
        .expect("xfers")
        .into_iter()
        .map(|x| x.note)
        .collect();
    assert!(!notes.iter().any(|n| n == "forged"), "{notes:?}");
}

/// An inline add row leaves a defaulted field optional; blank takes the default.
async fn inline_add_row_leaves_a_defaulted_field_optional(pool: &Pool) {
    let (a, b, ab, _) = seed_xfers(pool).await;
    let (status, html) = send(pool, "GET", &format!("/aed_acct/{a}/edit"), "").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let out = panel_prefix(&html, "to_id");
    let rank = control(&html, &format!("{out}-1-rank")).expect("add-row rank input");
    assert!(!rank.contains("required"), "{rank}");
    let k = |rest: &str| format!("{out}-{rest}");
    let form = encode(&[
        ("name", "a".into()),
        (&k("TOTAL_FORMS"), "2".into()),
        (&k("INITIAL_FORMS"), "1".into()),
        (&k("0-id"), ab.to_string()),
        (&k("0-to_id"), b.to_string()),
        (&k("0-amount"), "1".into()),
        (&k("0-rank"), "1".into()),
        (&k("1-to_id"), b.to_string()),
        (&k("1-amount"), "7".into()),
        (&k("1-rank"), String::new()),
    ]);
    let (status, body) = send(pool, "POST", &format!("/aed_acct/{a}"), &form).await;
    assert!(status.is_redirection(), "add: {status} {body}");
    let added: Vec<Xfer> = Xfer::objects()
        .fetch(pool)
        .await
        .expect("xfers")
        .into_iter()
        .filter(|x| x.amount == 7)
        .collect();
    assert_eq!(added.len(), 1);
    assert_eq!((added[0].from_id, added[0].rank), (a, 5));
}

/// The bare admin serves the favicon its pages link, outside the session gate.
async fn bare_admin_serves_the_favicon_it_links(pool: &Pool) {
    let admin = Builder::new(pool.clone()).admin_prefix("/admin").build();
    let app = Router::new().nest("/admin", admin);
    let get = |uri: String| {
        let app = app.clone();
        async move {
            let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let kind = res
                .headers()
                .get("content-type")
                .map(|v| v.to_str().unwrap().to_owned());
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            (status, kind, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let (status, _, html) = get("/admin/aed_doc".into()).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let at = html.find(r#"rel="icon""#).expect("a favicon link");
    let href = &html[at..];
    let href = &href[href.find("href=\"").unwrap() + 6..];
    let href = href[..href.find('"').unwrap()].replace("&#x2F;", "/");
    assert_eq!(href, "/admin/__static__/icon.png");
    let (status, kind, _) = get(href).await;
    assert_eq!(status, StatusCode::OK, "favicon");
    assert_eq!(kind.as_deref(), Some("image/png"));
    // Served before the session gate.
    let gated = Builder::new(pool.clone())
        .with_session_auth(rustango::auth::signed_cookie::SessionSecret::from_bytes(
            vec![7u8; 32],
        ))
        .build();
    let gated = Router::new().nest("/__admin", gated);
    let req = Request::builder()
        .uri("/__admin/__static__/icon.png")
        .body(Body::empty())
        .unwrap();
    let res = gated.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "gated favicon");
    // The login page links it too.
    let req = Request::builder()
        .uri("/__admin/login")
        .body(Body::empty())
        .unwrap();
    let res = gated.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "login");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8_lossy(&bytes).replace("&#x2F;", "/");
    assert!(
        html.contains(r#"<link rel="icon" type="image/png" href="/__admin/__static__/icon.png">"#),
        "{html}"
    );
}

/// Under a nested prefix, Home and the first breadcrumb open the index:
/// axum's `nest` serves `/admin`, and `/admin/` is 404.
async fn home_links_open_the_nested_index(pool: &Pool) {
    let admin = Builder::new(pool.clone()).admin_prefix("/admin").build();
    let app = Router::new().nest("/admin", admin);
    let get = |uri: String| {
        let app = app.clone();
        async move {
            let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    for page in ["/admin/aed_doc", "/admin/aed_doc/new"] {
        let (status, html) = get(page.into()).await;
        assert_eq!(status, StatusCode::OK, "{page}: {html}");
        let html = html.replace("&#x2F;", "/");
        assert!(!html.contains(r#"href="/admin/""#), "{page} links /admin/");
        let homes = html.matches(r#"href="/admin""#).count();
        assert!(homes >= 2, "{page}: sidebar and breadcrumb, got {homes}");
    }
    let (status, html) = get("/admin".into()).await;
    assert_eq!(status, StatusCode::OK, "{html}");
}

/// A client gone after the commit: every row's `post_save` still runs.
async fn a_lost_client_does_not_cost_the_signals(pool: &Pool) {
    use rustango::orm::signals::admin as sig;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    let mut o = SOrder {
        id: Auto::default(),
        name: "o".into(),
    };
    o.insert(pool).await.expect("order");
    let o = *o.id.get().expect("pk");
    let _guard = signal_lock().lock().await;
    sig::clear_all();
    let started = Arc::new(tokio::sync::Notify::new());
    let seen: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let (first, log) = (started.clone(), seen.clone());
    sig::connect_admin_post_save(move |x| {
        let (first, log) = (first.clone(), log.clone());
        async move {
            first.notify_one();
            tokio::time::sleep(Duration::from_millis(100)).await;
            log.lock().unwrap().push(x.table);
        }
    });
    let form = "name=new&aed_sline-TOTAL_FORMS=1&aed_sline-INITIAL_FORMS=0&aed_sline-0-qty=3";
    let uri = format!("/aed_sorder/{o}");
    let request = send(pool, "POST", &uri, form);
    tokio::select! {
        _ = request => panic!("answered before the first receiver ran"),
        () = started.notified() => {}
    }
    for _ in 0..50 {
        if seen.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    sig::clear_all();
    let mut tables = seen.lock().unwrap().clone();
    tables.sort_unstable();
    assert_eq!(tables, ["aed_sline", "aed_sorder"]);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        edit_rolls_back_with_the_callers_block,
        inline_add_row_takes_the_column_default,
        inline_edit_keeps_microseconds,
        string_pk_links_are_encoded,
        string_fk_cell_link_is_encoded,
        read_only_edit_link_shows_detail,
        inline_rows_read_renamed_columns,
        untouched_nullable_json_object_is_kept,
        untouched_empty_string_is_kept,
        untouched_values_an_input_would_change_are_kept,
        a_new_colour_replaces_a_kept_one,
        a_refused_form_asks_for_the_typed_password_again,
        non_finite_float_is_refused,
        text_enum_off_list_value_is_a_form_error,
        untouched_unknown_choice_is_kept,
        stale_form_still_wins,
        inline_rows_take_no_auto_or_generated_input,
        inline_child_writes_send_admin_signals,
        a_lost_client_does_not_cost_the_signals,
        detail_page_bounds_inline_rows_and_history,
        inline_save_reads_children_in_one_select,
        refused_edit_keeps_the_typed_inline_rows,
        refused_edit_keys_typed_rows_by_pk,
        bare_admin_serves_the_favicon_it_links,
        home_links_open_the_nested_index,
        two_inlines_of_one_child_keep_their_rows_apart,
        inline_read_only_field_shows_as_text,
        inline_add_row_leaves_a_defaulted_field_optional,
    ],
}

#[cfg(feature = "sqlite")]
mod sqlite_only {
    use super::*;
    use rustango::testkit::matrix::{live_lock, Backend};

    /// A UUID key the column default writes as TEXT, not a bound BLOB.
    #[derive(Model, Debug, Clone)]
    #[rustango(table = "aed_textkey", admin(actions = "delete_selected"))]
    #[allow(dead_code)]
    pub struct TextKey {
        #[rustango(primary_key, auto_uuid, default = "(lower(hex(randomblob(16))))")]
        pub id: Auto<uuid::Uuid>,
        #[rustango(max_length = 32)]
        pub name: String,
    }

    /// The admin finds a TEXT-stored UUID key on detail, edit and delete.
    #[tokio::test]
    async fn text_uuid_key_is_found_by_change_and_delete() {
        let _guard = live_lock().lock().await;
        let pool = Backend::Sqlite.pool().await.expect("sqlite pool");
        rustango::testkit::matrix::fresh_table::<TextKey>(&pool).await;
        let (status, body) = send(&pool, "POST", "/aed_textkey", "name=a").await;
        assert!(status.is_redirection(), "create: {status} {body}");
        let column = |c: &'static str| TextKey::objects().values_list_flat(c);
        let key: String = column("id")
            .fetch::<String>(&pool)
            .await
            .expect("read key")
            .remove(0);
        assert_eq!(key.len(), 32, "the default stores text: {key}");

        let (status, html) = send(&pool, "GET", &format!("/aed_textkey/{key}"), "").await;
        assert_eq!(status, StatusCode::OK, "detail: {html}");
        let (status, html) = send(&pool, "GET", &format!("/aed_textkey/{key}/edit"), "").await;
        assert_eq!(status, StatusCode::OK, "edit form: {html}");
        let (status, body) = send(&pool, "POST", &format!("/aed_textkey/{key}"), "name=b").await;
        assert!(status.is_redirection(), "edit: {status} {body}");
        let names = column("name")
            .fetch::<String>(&pool)
            .await
            .expect("read name");
        assert_eq!(names, ["b"], "the edit did not reach the row");
        let (status, body) = send(&pool, "POST", &format!("/aed_textkey/{key}/delete"), "").await;
        assert!(status.is_redirection(), "delete: {status} {body}");
        let left = column("id")
            .fetch::<String>(&pool)
            .await
            .expect("read keys");
        assert!(left.is_empty(), "the row was not deleted");
    }

    #[derive(Model, Debug, Clone)]
    #[rustango(table = "aed_tparent")]
    #[allow(dead_code)]
    pub struct TParent {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 32)]
        pub name: String,
    }

    /// An inline child whose UUID key the column default writes as TEXT.
    #[derive(Model, Debug, Clone)]
    #[rustango(table = "aed_tline")]
    #[allow(dead_code)]
    pub struct TLine {
        #[rustango(primary_key, auto_uuid, default = "(lower(hex(randomblob(16))))")]
        pub id: Auto<uuid::Uuid>,
        #[rustango(fk = "aed_tparent", on = "id")]
        pub parent_id: i64,
        pub qty: i64,
    }

    rustango::register_admin_inline!(
        parent = "aed_tparent",
        child = "aed_tline",
        fk = "parent_id",
        fields = &["qty"],
    );

    /// `delete_selected` and an inline edit find a TEXT-stored UUID key.
    #[tokio::test]
    async fn text_uuid_key_is_found_by_bulk_delete_and_inline_edit() {
        use rustango::testkit::matrix::drop_table;
        use rustango::testkit::matrix::fresh_table;
        let _guard = live_lock().lock().await;
        let pool = Backend::Sqlite.pool().await.expect("sqlite pool");
        fresh_table::<TextKey>(&pool).await;
        drop_table(&pool, "aed_tline").await;
        fresh_table::<TParent>(&pool).await;
        fresh_table::<TLine>(&pool).await;

        let (status, body) = send(&pool, "POST", "/aed_textkey", "name=a").await;
        assert!(status.is_redirection(), "create: {status} {body}");
        let keys = |pool: &Pool| {
            let pool = pool.clone();
            async move {
                TextKey::objects()
                    .values_list_flat("id")
                    .fetch::<String>(&pool)
                    .await
                    .expect("read keys")
            }
        };
        let key = keys(&pool).await.remove(0);
        assert_eq!(key.len(), 32, "the default stores text: {key}");
        let form = format!("action=delete_selected&_selected={key}");
        let (status, body) = send(&pool, "POST", "/aed_textkey/__action", &form).await;
        assert!(status.is_redirection(), "bulk delete: {status} {body}");
        assert!(
            keys(&pool).await.is_empty(),
            "delete_selected missed the row"
        );

        let mut parent = TParent {
            id: Auto::default(),
            name: "p".into(),
        };
        parent.insert(&pool).await.expect("parent");
        let pid = *parent.id.get().expect("pk");
        let add = "name=p&aed_tline-TOTAL_FORMS=1&aed_tline-INITIAL_FORMS=0&aed_tline-0-qty=3";
        let (status, body) = send(&pool, "POST", &format!("/aed_tparent/{pid}"), add).await;
        assert!(status.is_redirection(), "inline add: {status} {body}");
        // The admin binds a new key itself; make it the TEXT a default writes.
        let lines = TLine::objects()
            .values_list_flat("id")
            .fetch::<uuid::Uuid>(&pool)
            .await
            .expect("line key");
        let lid = lines[0].simple().to_string();
        rustango::sql::raw_execute_pool(
            "UPDATE aed_tline SET id = ?",
            vec![rustango::core::SqlValue::String(lid.clone())],
            &pool,
        )
        .await
        .expect("store the key as text");
        let edit = format!(
            "name=p&aed_tline-TOTAL_FORMS=1&aed_tline-INITIAL_FORMS=1\
             &aed_tline-0-id={lid}&aed_tline-0-qty=5"
        );
        let (status, body) = send(&pool, "POST", &format!("/aed_tparent/{pid}"), &edit).await;
        assert!(status.is_redirection(), "inline edit: {status} {body}");
        let qty = TLine::objects()
            .values_list_flat("qty")
            .fetch::<i64>(&pool)
            .await
            .expect("read qty");
        assert_eq!(qty, [5], "the inline edit did not reach the row");
    }
}

#[cfg(feature = "postgres")]
mod pg_only {
    use super::*;
    use rustango::sql::{Array, HStore, Range, Vector};

    #[derive(Model, Debug, Clone)]
    #[rustango(table = "aed_pgkinds")]
    #[allow(dead_code)]
    pub struct PgKinds {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 32)]
        pub name: String,
        pub tags: Array<String>,
        pub seats: Range<i32>,
        pub attrs: HStore,
        #[rustango(vector(dims = 3))]
        pub emb: Vector,
        #[rustango(vector(dims = 3))]
        pub opt_emb: Option<Vector>,
    }

    /// Array, range, hstore and vector columns show their value and
    /// survive an untouched save.
    #[tokio::test]
    async fn untouched_pg_types_are_kept() {
        use rustango::testkit::matrix::{live_lock, Backend};
        let _guard = live_lock().lock().await;
        let Some(pool) = Backend::Postgres.pool().await else {
            eprintln!("DATABASE_URL not set — skipping");
            return;
        };
        for ext in ["hstore", "vector"] {
            rustango::sql::raw_execute_pool(
                &format!("CREATE EXTENSION IF NOT EXISTS {ext}"),
                Vec::new(),
                &pool,
            )
            .await
            .expect("extension");
        }
        rustango::testkit::matrix::fresh_table::<PgKinds>(&pool).await;
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("k".to_owned(), Some("v".to_owned()));
        let mut row = PgKinds {
            id: Auto::default(),
            name: "a".into(),
            tags: Array(vec!["x".into(), "y".into()]),
            seats: Range::closed_open(1, 10),
            attrs: HStore(attrs.clone()),
            emb: Vector::new(vec![1.0, 2.0, 3.0]),
            opt_emb: Some(Vector::new(vec![0.5, 0.0, 0.0])),
        };
        row.insert(&pool).await.expect("insert");
        let id = *row.id.get().expect("pk");
        let (status, html) = send(&pool, "GET", &format!("/aed_pgkinds/{id}/edit"), "").await;
        assert_eq!(status, StatusCode::OK, "{html}");
        let mut pairs = vec![("name", "renamed".to_owned())];
        for f in ["tags", "seats", "attrs", "emb", "opt_emb"] {
            pairs.push((f, shown(&html, f)));
        }
        assert_eq!(pairs[1].1, "x, y", "array prefill");
        let (status, body) = send(
            &pool,
            "POST",
            &format!("/aed_pgkinds/{id}"),
            &encode(&pairs),
        )
        .await;
        assert!(status.is_redirection(), "{status}: {body}");
        let got = PgKinds::objects()
            .fetch(&pool)
            .await
            .expect("fetch")
            .remove(0);
        assert_eq!(got.name, "renamed");
        assert_eq!(got.tags.0, ["x", "y"]);
        assert_eq!(got.seats, Range::closed_open(1, 10));
        assert_eq!(got.attrs.0, attrs);
        assert_eq!(got.emb, Vector::new(vec![1.0, 2.0, 3.0]));
        assert_eq!(got.opt_emb, Some(Vector::new(vec![0.5, 0.0, 0.0])));
    }
}
