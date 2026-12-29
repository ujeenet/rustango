//! Template views run the object-permission hooks and queryset scopes a
//! ViewSet runs, on every backend: hidden is a 404, refused a 403.

#![cfg(all(feature = "template_views", feature = "admin"))]

use rustango::prelude::*;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::core::{Filter, Op, SqlValue};
use rustango::sql::{Auto, ForeignKey, Pool};
use rustango::templates::views::{CreateView, DeleteView, DetailView, ListView, UpdateView};
use rustango::testkit::assertions::QueryCounter;
use rustango::{tri_dialect_test, Model};
use serde_json::Value;
use tera::Tera;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_note", app = "tvop", display = "title")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_owned", app = "tvop")]
pub struct Owned {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub owner_id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_pin", app = "tvop")]
pub struct Pin {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub note: ForeignKey<Note>,
}

/// Audited, soft-deleted and scoped to owner 1, with no row hook.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_trash", app = "tvop", audit(track = "title"))]
pub struct Trash {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub owner_id: i64,
    #[rustango(max_length = 32)]
    pub title: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}
rustango::register_queryset_scope!("tvop_trash", owner_one);

/// A UUID key, seeded as upper-case text where the column keeps text.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_tag", app = "tvop")]
pub struct Tag {
    #[rustango(primary_key)]
    pub id: uuid::Uuid,
    #[rustango(max_length = 32)]
    pub title: String,
}

fn title(row: Option<&Value>) -> &str {
    row.and_then(|r| r["title"].as_str()).unwrap_or("")
}
fn view(_: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    !title(row).starts_with("hidden")
}
fn change(_: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    !title(row).starts_with("locked")
}
fn delete(_: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    !title(row).starts_with("keep")
}
rustango::register_object_permission!("tvop_note", "view", view);
rustango::register_object_permission!("tvop_note", "change", change);
rustango::register_object_permission!("tvop_note", "delete", delete);
fn add(_: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    !title(row).starts_with("noadd")
}
rustango::register_object_permission!("tvop_note", "add", add);
rustango::register_object_permission!("tvop_tag", "view", view);
fn touch(_: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    !title(row).starts_with("nope")
}
rustango::register_object_permission!("tvop_note", "touch", touch);

/// A superuser-only flag.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_member", app = "tvop")]
pub struct Member {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    pub boss: bool,
}
rustango::register_admin_superuser_fields!(Member, Add, [boss]);
rustango::register_admin_superuser_fields!(Member, Change, [boss]);

#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_post", app = "tvop")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
}

/// Goes with its post.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_reply", app = "tvop")]
pub struct Reply {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(on_delete = "cascade")]
    pub post: ForeignKey<Post>,
    #[rustango(max_length = 32)]
    pub title: String,
}
rustango::register_object_permission!("tvop_reply", "view", view);

/// Loses its post when the post goes; a "locked" one may not change.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_mark", app = "tvop")]
pub struct Mark {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(on_delete = "set_null")]
    pub post: Option<ForeignKey<Post>>,
    #[rustango(max_length = 32)]
    pub title: String,
}
rustango::register_object_permission!("tvop_mark", "change", change);

/// Named by a credential, and by a field only the admin form marks secret.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_token", app = "tvop", display = "api_key")]
pub struct Token {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub api_key: String,
}
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "tvop_door",
    app = "tvop",
    display = "code",
    admin(formfield_overrides = "code:password")
)]
pub struct Door {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub code: String,
}
/// `badge`, not `token`: a list leaves a column with a credential's name out.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_visit", app = "tvop")]
pub struct Visit {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub badge: ForeignKey<Token>,
    pub door: ForeignKey<Door>,
}
/// Its primary key has a credential's name, so no field may name a row.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_vault", app = "tvop", display = "api_key")]
pub struct Vault {
    #[rustango(primary_key, max_length = 16)]
    pub token: String,
    #[rustango(max_length = 32)]
    pub api_key: String,
}
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_deposit", app = "tvop")]
pub struct Deposit {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 16)]
    pub vault: ForeignKey<Vault, String>,
    #[rustango(max_length = 16, related_name = "+")]
    pub spare: Option<ForeignKey<Vault, String>>,
}

/// A field stored under another column name.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tvop_alias", app = "tvop")]
pub struct Alias {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(column = "label_col", max_length = 32)]
    pub label: String,
}
rustango::register_object_permission!("tvop_reply", "delete", delete);

fn owner_one(_: &axum::http::request::Parts) -> Vec<Filter> {
    vec![Filter::new("owner_id", Op::Eq, SqlValue::I64(1))]
}
rustango::register_queryset_scope!("tvop_owned", owner_one);

const CSRF: &str = "tvop-csrf-token-tvop-csrf-token-tvop-csrf-x";

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, Pin::SCHEMA.table).await;
    rustango::testkit::matrix::drop_table(pool, Reply::SCHEMA.table).await;
    rustango::testkit::matrix::drop_table(pool, Mark::SCHEMA.table).await;
    rustango::testkit::matrix::drop_table(pool, Visit::SCHEMA.table).await;
    rustango::testkit::matrix::fresh_table::<Token>(pool).await;
    rustango::testkit::matrix::fresh_table::<Door>(pool).await;
    rustango::testkit::matrix::fresh_table::<Visit>(pool).await;
    rustango::testkit::matrix::drop_table(pool, Deposit::SCHEMA.table).await;
    rustango::testkit::matrix::fresh_table::<Vault>(pool).await;
    rustango::testkit::matrix::fresh_table::<Deposit>(pool).await;
    rustango::testkit::matrix::fresh_table::<Post>(pool).await;
    rustango::testkit::matrix::fresh_table::<Reply>(pool).await;
    rustango::testkit::matrix::fresh_table::<Mark>(pool).await;
    rustango::testkit::matrix::fresh_table::<Member>(pool).await;
    rustango::testkit::matrix::fresh_table::<Alias>(pool).await;
    rustango::testkit::matrix::fresh_table::<Note>(pool).await;
    rustango::testkit::matrix::fresh_table::<Pin>(pool).await;
    rustango::testkit::matrix::fresh_table::<Owned>(pool).await;
    rustango::testkit::matrix::fresh_table::<Tag>(pool).await;
    rustango::testkit::matrix::fresh_table::<Trash>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
    rustango::orm::audit::AuditLog::delete_where("entity_table", "tvop_trash", pool)
        .await
        .expect("clear audit rows");
}

fn app(pool: &Pool) -> axum::Router {
    let mut t = Tera::default();
    t.add_raw_templates(vec![
        ("page.html", "ok"),
        (
            "list.html",
            "{{ total }}:{% for r in object_list %}{{ r.title | default(value=r.id) }};{% endfor %}",
        ),
        (
            "pins.html",
            r#"{% for r in object_list %}{{ r.note_display | default(value="-") }};{% endfor %}"#,
        ),
        (
            "visits.html",
            "{% for r in object_list %}{{ r.badge_display }},{{ r.door_display }};{% endfor %}",
        ),
        (
            "deposits.html",
            r#"{% for r in object_list %}{{ r.vault_display }},{{ r.spare_display | default(value="-") }};{% endfor %}"#,
        ),
    ])
    .unwrap();
    let t = Arc::new(t);
    let mut app = axum::Router::new().merge(
        ListView::for_model(Trash::SCHEMA)
            .allow_anonymous()
            .template("list.html")
            .bulk_actions(true)
            .router("/trash", t.clone(), pool.clone()),
    );
    for (prefix, schema) in [("/notes", Note::SCHEMA), ("/owned", Owned::SCHEMA)] {
        let fields: &[&str] = if prefix == "/notes" {
            &["title"]
        } else {
            &["owner_id"]
        };
        app = app
            .merge(
                ListView::for_model(schema)
                    .allow_anonymous()
                    .template("list.html")
                    .bulk_actions(true)
                    .router(prefix, t.clone(), pool.clone()),
            )
            .merge(
                DetailView::for_model(schema)
                    .allow_anonymous()
                    .template("page.html")
                    .router(prefix, t.clone(), pool.clone()),
            )
            .merge(
                UpdateView::for_model(schema, fields)
                    .allow_anonymous()
                    .template("page.html")
                    .success_url("/done")
                    .router(prefix, t.clone(), pool.clone()),
            )
            .merge(
                CreateView::for_model(schema, fields)
                    .allow_anonymous()
                    .template("page.html")
                    .success_url("/done")
                    .router(prefix, t.clone(), pool.clone()),
            )
            .merge(
                DeleteView::for_model(schema)
                    .allow_anonymous()
                    .template("page.html")
                    .success_url("/done")
                    .router(prefix, t.clone(), pool.clone()),
            );
    }
    app.merge(
        ListView::for_model(Pin::SCHEMA)
            .allow_anonymous()
            .template("pins.html")
            .with_fk_display(true)
            .router("/pins", t.clone(), pool.clone()),
    )
    .merge(
        ListView::for_model(Visit::SCHEMA)
            .allow_anonymous()
            .template("visits.html")
            .with_fk_display(true)
            .router("/visits", t.clone(), pool.clone()),
    )
    .merge(
        ListView::for_model(Deposit::SCHEMA)
            .allow_anonymous()
            .template("deposits.html")
            .with_fk_display(true)
            .router("/deposits", t.clone(), pool.clone()),
    )
    .merge(
        CreateView::for_model(Pin::SCHEMA, &["note"])
            .allow_anonymous()
            .template("page.html")
            .success_url("/done")
            .router("/pinform", t.clone(), pool.clone()),
    )
    .merge(
        UpdateView::for_model(Pin::SCHEMA, &["note"])
            .allow_anonymous()
            .template("page.html")
            .success_url("/done")
            .router("/pinform", t.clone(), pool.clone()),
    )
    .merge(
        ListView::for_model(Note::SCHEMA)
            .allow_anonymous()
            .template("list.html")
            .view_hook_scan_cap(2)
            .filter_fields(&["title"])
            .router("/capped", t.clone(), pool.clone()),
    )
    .merge(
        ListView::for_model(Tag::SCHEMA)
            .allow_anonymous()
            .template("list.html")
            .bulk_actions(true)
            .router("/tags", t.clone(), pool.clone()),
    )
    .merge(
        ListView::for_model(Note::SCHEMA)
            .allow_anonymous()
            .template("list.html")
            .bulk_actions(true)
            .action("touch", "Touch", Arc::new(touch_rows))
            .router("/touch", t.clone(), pool.clone()),
    )
    .merge(
        ListView::for_model(Note::SCHEMA)
            .allow_anonymous()
            .template("list.html")
            .bulk_actions(true)
            .action_tx("touch", "Touch", Arc::new(touch_rows_tx))
            .action_tx("spoil", "Spoil", Arc::new(spoil_rows))
            .router("/touchtx", t.clone(), pool.clone()),
    )
    .merge(
        CreateView::for_model(Member::SCHEMA, &["name", "boss"])
            .allow_anonymous()
            .template("page.html")
            .success_url("/done")
            .router("/members", t.clone(), pool.clone()),
    )
    .merge(
        UpdateView::for_model(Member::SCHEMA, &["name", "boss"])
            .allow_anonymous()
            .template("page.html")
            .success_url("/done")
            .router("/members", t.clone(), pool.clone()),
    )
    .merge(
        CreateView::for_model(Alias::SCHEMA, &["label"])
            .allow_anonymous()
            .template("page.html")
            .success_url("/done")
            .validator(|data| {
                let mut errs = rustango::forms::FormErrors::default();
                if data.get("label").is_some_and(|l| l == "bad") {
                    errs.add("label", "refused");
                }
                if errs.is_empty() {
                    Ok(())
                } else {
                    Err(errs)
                }
            })
            .router("/aliases", t.clone(), pool.clone()),
    )
    .merge(
        DeleteView::for_model(Post::SCHEMA)
            .allow_anonymous()
            .template("page.html")
            .success_url("/done")
            .router("/posts", t.clone(), pool.clone()),
    )
    .merge(
        ListView::for_model(Post::SCHEMA)
            .allow_anonymous()
            .template("list.html")
            .bulk_actions(true)
            .router("/posts", t, pool.clone()),
    )
}

/// A browser gets a missing, hidden or refused row and a bad request as an
/// error page, with the status and no more than the JSON says; an API client
/// keeps the JSON.
async fn a_browser_gets_a_page_for_every_refusal(pool: &Pool) {
    use rustango::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _};
    let ids = notes(pool, &["hidden-a", "locked-b", "keep-c"]).await;
    let (hidden, locked, keep) = (ids[0], ids[1], ids[2]);
    let missing = keep + 1000;
    let bare = app(pool);
    let app = app(pool).error_pages(ErrorPagesLayer::new().navigation_only());
    let ask = |app: &axum::Router, method: Method, uri: &str, body: &str, accept: &str| {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::ACCEPT, accept)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, format!("rustango_csrf={CSRF}"))
            .body(Body::from(format!("_csrf={CSRF}&{body}")))
            .unwrap();
        let app = app.clone();
        async move {
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let (get, post) = (Method::GET, Method::POST);
    let (gone, no) = (StatusCode::NOT_FOUND, StatusCode::FORBIDDEN);
    let mut pages = Vec::new();
    for (method, uri, form, want) in [
        (&get, format!("/notes/{missing}"), "", gone),
        (&get, format!("/notes/{hidden}"), "", gone),
        (&get, "/notes/no-key".to_owned(), "", gone),
        (&get, format!("/notes/{hidden}/edit"), "", gone),
        (&get, format!("/notes/{locked}/edit"), "", no),
        (&post, format!("/notes/{hidden}/edit"), "title=x", gone),
        (&post, format!("/notes/{locked}/edit"), "title=x", no),
        (&get, format!("/notes/{keep}/delete"), "", no),
        (&post, format!("/notes/{missing}/delete"), "", gone),
        (&post, format!("/notes/{keep}/delete"), "", no),
        (&post, "/notes/new".to_owned(), "title=noadd", no),
        (
            &post,
            "/notes".to_owned(),
            "action=nope&_selected_action=1",
            StatusCode::BAD_REQUEST,
        ),
        (&get, "/capped".to_owned(), "", StatusCode::BAD_REQUEST),
    ] {
        let at = format!("{method} {uri}");
        let (status, page) = ask(&app, method.clone(), &uri, form, "text/html").await;
        assert_eq!(status, want, "{at}: {page}");
        assert!(page.contains("<!doctype html>"), "{at}: {page}");
        for secret in ["hidden-a", "locked-b", "keep-c", "tvop_"] {
            assert!(!page.contains(secret), "{at}: {page}");
        }
        let (status, json) = ask(&app, method.clone(), &uri, form, "application/json").await;
        let plain = ask(&bare, method.clone(), &uri, form, "text/html").await;
        assert_eq!((status, &json), (plain.0, &plain.1), "{at}");
        assert_eq!(status, want, "{at}");
        assert!(serde_json::from_str::<Value>(&json).is_ok(), "{at}: {json}");
        pages.push(page.replace(&uri, ""));
    }
    assert_eq!(pages[0], pages[1], "a hidden row looks like a missing one");
}

/// The `touch` action: retitles the rows it is handed.
fn touch_rows<'a>(
    pool: &'a Pool,
    pks: &'a [SqlValue],
) -> rustango::templates::views::BulkActionFuture<'a> {
    Box::pin(async move {
        use rustango::core::{Assignment, UpdateQuery, WhereExpr};
        let q = UpdateQuery::new(
            Note::SCHEMA,
            vec![Assignment::new("title", SqlValue::from("touched"))],
            WhereExpr::Predicate(Filter::new("id", Op::In, SqlValue::List(pks.to_vec()))),
        );
        rustango::sql::update_pool(&q, pool)
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    })
}

/// `touch` in the action's transaction.
fn touch_rows_tx<'a>(
    tx: &'a mut rustango::sql::PoolTx<'static>,
    pks: &'a [SqlValue],
) -> rustango::templates::views::BulkActionFuture<'a> {
    Box::pin(retitle(tx, pks, "touched"))
}

/// Retitles its rows, then fails: the write must roll back.
fn spoil_rows<'a>(
    tx: &'a mut rustango::sql::PoolTx<'static>,
    pks: &'a [SqlValue],
) -> rustango::templates::views::BulkActionFuture<'a> {
    Box::pin(async move {
        retitle(tx, pks, "spoiled").await?;
        Err("spoiled".to_owned())
    })
}

async fn retitle(
    tx: &mut rustango::sql::PoolTx<'static>,
    pks: &[SqlValue],
    title: &str,
) -> Result<(), String> {
    use rustango::core::{Assignment, UpdateQuery, WhereExpr};
    let q = UpdateQuery::new(
        Note::SCHEMA,
        vec![Assignment::new("title", SqlValue::from(title))],
        WhereExpr::Predicate(Filter::new("id", Op::In, SqlValue::List(pks.to_vec()))),
    );
    rustango::sql::update_tx(&q, tx)
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

async fn send(app: &axum::Router, method: Method, uri: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("rustango_csrf={CSRF}"))
        .body(Body::from(format!("_csrf={CSRF}&{body}")))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn notes(pool: &Pool, titles: &[&str]) -> Vec<i64> {
    let mut ids = Vec::new();
    for t in titles {
        let mut n = Note {
            id: Auto::default(),
            title: (*t).to_owned(),
        };
        n.insert(pool).await.expect("seed note");
        ids.push(*n.id.get().expect("pk"));
    }
    ids
}

async fn titles(pool: &Pool) -> Vec<String> {
    let mut t: Vec<String> = Note::objects()
        .fetch(pool)
        .await
        .expect("fetch")
        .into_iter()
        .map(|n| n.title)
        .collect();
    t.sort();
    t
}

/// Hidden reads as absent on every item view; a visible row a hook refuses is a 403.
async fn item_views_hide_with_404_and_refuse_with_403(pool: &Pool) {
    let ids = notes(pool, &["hidden-a", "locked-b", "keep-c", "open-d"]).await;
    let (hidden, locked, keep, open) = (ids[0], ids[1], ids[2], ids[3]);
    let app = app(pool);
    let get = |uri: String| {
        let app = app.clone();
        async move { send(&app, Method::GET, &uri, "").await.0 }
    };
    assert_eq!(get(format!("/notes/{hidden}")).await, StatusCode::NOT_FOUND);
    assert_eq!(get(format!("/notes/{open}")).await, StatusCode::OK);
    assert_eq!(
        get(format!("/notes/{hidden}/edit")).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(format!("/notes/{locked}/edit")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(format!("/notes/{hidden}/delete")).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(format!("/notes/{keep}/delete")).await,
        StatusCode::FORBIDDEN
    );
    let post = |uri: String, body: &'static str| {
        let app = app.clone();
        async move { send(&app, Method::POST, &uri, body).await.0 }
    };
    assert_eq!(
        post(format!("/notes/{hidden}/edit"), "title=x").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(format!("/notes/{locked}/edit"), "title=x").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(format!("/notes/{hidden}/delete"), "").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(format!("/notes/{keep}/delete"), "").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        titles(pool).await,
        ["hidden-a", "keep-c", "locked-b", "open-d"],
        "a refused write changed a row"
    );
    assert!(post(format!("/notes/{open}/edit"), "title=open-e")
        .await
        .is_redirection());
    assert!(post(format!("/notes/{open}/delete"), "")
        .await
        .is_redirection());
    assert_eq!(titles(pool).await, ["hidden-a", "keep-c", "locked-b"]);
}

/// A list leaves hidden rows out of its rows and its total; a bulk delete
/// skips them and refuses a row its "delete" hook refuses.
async fn lists_and_bulk_actions_skip_hidden_rows(pool: &Pool) {
    let ids = notes(pool, &["hidden-a", "keep-b", "open-c", "open-d"]).await;
    let app = app(pool);
    let (status, body) = send(&app, Method::GET, "/notes", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.starts_with("3:"), "{body}");
    assert!(!body.contains("hidden"), "{body}");
    let bulk = |pks: &[i64]| {
        let picks: String = pks
            .iter()
            .map(|p| format!("&_selected_action={p}"))
            .collect();
        format!("action=delete_selected{picks}")
    };
    let (status, _) = send(&app, Method::POST, "/notes", &bulk(&[ids[1], ids[2]])).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&app, Method::POST, "/notes", &bulk(&[ids[0], ids[3]])).await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(titles(pool).await, ["hidden-a", "keep-b", "open-c"]);
    // An FK to a hidden row shows no display name.
    for id in [ids[0], ids[2]] {
        let mut p = Pin {
            id: Auto::default(),
            note: ForeignKey::new(id),
        };
        p.insert(pool).await.expect("seed pin");
    }
    let (_, body) = send(&app, Method::GET, "/pins", "").await;
    assert_eq!(body, "-;open-c;");
}

/// A foreign key named by a secret shows the target's key instead.
async fn a_secret_never_becomes_an_fk_display(pool: &Pool) {
    let mut token = Token {
        id: Auto::default(),
        api_key: "s3cret".into(),
    };
    token.insert(pool).await.expect("seed token");
    let mut door = Door {
        id: Auto::default(),
        code: "s3cret".into(),
    };
    door.insert(pool).await.expect("seed door");
    let (token, door) = (*token.id.get().expect("pk"), *door.id.get().expect("pk"));
    let mut v = Visit {
        id: Auto::default(),
        badge: ForeignKey::new(token),
        door: ForeignKey::new(door),
    };
    v.insert(pool).await.expect("seed visit");
    let (_, body) = send(&app(pool), Method::GET, "/visits", "").await;
    assert_eq!(body, format!("{token},{door};"));
}

/// With no field left to name the row, the page still renders, but the
/// display is a fixed text, not the key, and costs no query.
async fn an_fk_to_a_secret_key_still_has_a_display(pool: &Pool) {
    Vault {
        token: "live-tok-7f3a".into(),
        api_key: "s3cret".into(),
    }
    .insert(pool)
    .await
    .expect("seed vault");
    let mut d = Deposit {
        id: Auto::default(),
        vault: ForeignKey::new("live-tok-7f3a".to_owned()),
        spare: None,
    };
    d.insert(pool).await.expect("seed deposit");
    let (body, queries) = QueryCounter::scope(async {
        let (status, body) = send(&app(pool), Method::GET, "/deposits", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        (body, QueryCounter::current())
    })
    .await;
    assert!(!body.contains("live-tok-7f3a"), "{body}");
    assert_eq!(body, "set,-;");
    assert_eq!(queries, 1, "the rows, whose last page is their count");
}

/// A queryset scope narrows every template view.
async fn a_queryset_scope_narrows_template_views(pool: &Pool) {
    let mut ids = Vec::new();
    for owner in [1, 2] {
        let mut o = Owned {
            id: Auto::default(),
            owner_id: owner,
        };
        o.insert(pool).await.expect("seed");
        ids.push(*o.id.get().expect("pk"));
    }
    let other = ids[1];
    let app = app(pool);
    let (_, body) = send(&app, Method::GET, "/owned", "").await;
    assert!(body.starts_with("1:"), "{body}");
    for (method, uri, form) in [
        (Method::GET, format!("/owned/{other}"), ""),
        (Method::GET, format!("/owned/{other}/edit"), ""),
        (Method::POST, format!("/owned/{other}/edit"), "owner_id=1"),
        (Method::POST, format!("/owned/{other}/delete"), ""),
    ] {
        let (status, _) = send(&app, method.clone(), &uri, form).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
    let picks = format!("action=delete_selected&_selected_action={other}");
    let (status, _) = send(&app, Method::POST, "/owned", &picks).await;
    assert!(status.is_redirection(), "{status}");
    let left = Owned::objects().fetch(pool).await.expect("fetch");
    assert_eq!(left.len(), 2, "a scoped-out row was written");
    assert!(left.iter().any(|o| o.owner_id == 2));
}

/// Past its scan cap a list is a 400 that names the knob; under it, it serves.
async fn a_list_past_its_scan_cap_is_refused(pool: &Pool) {
    notes(pool, &["a", "b", "hidden-c"]).await;
    let app = app(pool);
    let (status, body) = send(&app, Method::GET, "/capped", "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("view_hook_scan_cap"), "{body}");
    let (status, body) = send(&app, Method::GET, "/capped?title=a", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(&app, Method::GET, "/notes", "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.starts_with("2:"), "{body}");
}

/// A form may not point an FK at a row the target's "view" hook hides: a form error.
async fn a_form_fk_to_a_hidden_target_is_refused(pool: &Pool) {
    let ids = notes(pool, &["hidden-a", "open-b"]).await;
    let app = app(pool);
    let (status, body) = send(
        &app,
        Method::POST,
        "/pinform/new",
        &format!("note={}", ids[0]),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = send(
        &app,
        Method::POST,
        "/pinform/new",
        &format!("note={}", ids[1]),
    )
    .await;
    assert!(status.is_redirection(), "{status}");
    let pin = Pin::objects().fetch(pool).await.expect("fetch").remove(0);
    let uri = format!("/pinform/{}/edit", pin.id.get().unwrap());
    let (status, _) = send(&app, Method::POST, &uri, &format!("note={}", ids[0])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let pins = Pin::objects().fetch(pool).await.expect("fetch");
    assert_eq!(pins.len(), 1);
    assert_eq!(*pins[0].note.key(), ids[1], "a refused FK was written");
}

/// A hooked bulk action matches a UUID key stored as other text.
async fn a_hooked_bulk_action_matches_uuid_keys(pool: &Pool) {
    const OPEN: &str = "0F8FAD5B-D9CB-469F-A165-70867728950E";
    const HIDDEN: &str = "7C9E6679-7425-40DE-944B-E07FC1F90AE7";
    for (id, title) in [(OPEN, "open-u"), (HIDDEN, "hidden-u")] {
        let sql = format!("INSERT INTO tvop_tag (id, title) VALUES ('{id}', '{title}')");
        rustango::sql::raw_execute_pool(&sql, Vec::new(), pool)
            .await
            .expect("seed tag");
    }
    let app = app(pool);
    let picks = format!("action=delete_selected&_selected_action={OPEN}&_selected_action={HIDDEN}");
    let (status, body) = send(&app, Method::POST, "/tags", &picks).await;
    assert!(status.is_redirection(), "{status} {body}");
    // Read as text: SQLite keeps the seeded key as TEXT, which a typed fetch rejects.
    let left: Vec<String> = Tag::objects()
        .values_list_flat("title")
        .fetch::<String>(pool)
        .await
        .expect("fetch");
    assert_eq!(left, ["hidden-u"], "the visible row was not deleted");
}

/// A create runs the "add" hook, and may not write a row the "view" hook or
/// a queryset scope would hide: 403 and no row.
async fn a_create_runs_the_add_hook(pool: &Pool) {
    let app = app(pool);
    for title in ["noadd-a", "hidden-b"] {
        let (status, body) =
            send(&app, Method::POST, "/notes/new", &format!("title={title}")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{title}: {body}");
    }
    let (status, _) = send(&app, Method::POST, "/owned/new", "owner_id=2").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(titles(pool).await.is_empty(), "a refused create wrote");
    assert!(Owned::objects()
        .fetch(pool)
        .await
        .expect("fetch")
        .is_empty());
    let (status, _) = send(&app, Method::POST, "/notes/new", "title=open-c").await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(titles(pool).await, ["open-c"]);
}

/// An edit that would move a row out of view or out of a queryset scope is
/// refused and rolled back.
async fn an_edit_cannot_hide_its_row(pool: &Pool) {
    let id = notes(pool, &["open-a"]).await[0];
    let mut own = Owned {
        id: Auto::default(),
        owner_id: 1,
    };
    own.insert(pool).await.expect("seed");
    let app = app(pool);
    let uri = format!("/notes/{id}/edit");
    let (status, _) = send(&app, Method::POST, &uri, "title=hidden-now").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let uri = format!("/owned/{}/edit", own.id.get().unwrap());
    let (status, _) = send(&app, Method::POST, &uri, "owner_id=2").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(titles(pool).await, ["open-a"], "a refused edit wrote");
    let left = Owned::objects().fetch(pool).await.expect("fetch");
    assert_eq!(left[0].owner_id, 1, "a refused edit wrote");
}

/// The hooks judge the rows locked in the write's transaction: an edit, a
/// delete or a bulk delete that waits on a concurrent change sees it.
/// SQLite serializes writers.
async fn a_concurrent_change_is_judged_after_it_lands(pool: &Pool) {
    use rustango::core::{Assignment, UpdateQuery, WhereExpr};
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return;
    }
    let ids = notes(pool, &["open-1", "open-2", "open-3", "open-4"]).await;
    let app = app(pool);
    // `delete_selected` of rows 3 and 4: row 3 turns "keep" meanwhile, so nothing goes.
    let bulk = format!(
        "action=delete_selected&_selected_action={}&_selected_action={}",
        ids[2], ids[3]
    );
    for (id, title, uri, form) in [
        (
            ids[0],
            "locked-1",
            format!("/notes/{}/edit", ids[0]),
            "title=open-x",
        ),
        (ids[1], "keep-2", format!("/notes/{}/delete", ids[1]), ""),
        (ids[2], "keep-3", "/notes".to_owned(), bulk.as_str()),
    ] {
        let mut tx = rustango::sql::write_transaction(pool).await.expect("tx");
        let edit = UpdateQuery::new(
            Note::SCHEMA,
            vec![Assignment::new("title", SqlValue::from(title))],
            WhereExpr::Predicate(Filter::new("id", Op::Eq, SqlValue::I64(id))),
        );
        rustango::sql::update_tx(&edit, &mut tx)
            .await
            .expect("edit");
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let call = tokio::spawn({
            let (app, barrier, uri) = (app.clone(), barrier.clone(), uri.clone());
            let form = form.to_owned();
            async move {
                barrier.wait().await;
                send(&app, Method::POST, &uri, &form).await.0
            }
        });
        barrier.wait().await;
        // Long enough for the request to block on the row lock.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        tx.commit().await.expect("commit");
        assert_eq!(call.await.unwrap(), StatusCode::FORBIDDEN, "{uri}");
    }
    assert_eq!(
        titles(pool).await,
        ["keep-2", "keep-3", "locked-1", "open-4"]
    );
}

/// A bulk soft delete audits only the rows it stamped: not a row already
/// in the trash, nor one outside the queryset scope.
async fn a_bulk_soft_delete_audits_only_the_rows_it_stamps(pool: &Pool) {
    let mut ids = Vec::new();
    for (owner, title, trashed) in [(1, "live", false), (1, "gone", true), (2, "theirs", false)] {
        let mut t = Trash {
            id: Auto::default(),
            owner_id: owner,
            title: title.to_owned(),
            deleted_at: trashed.then(chrono::Utc::now),
        };
        t.insert(pool).await.expect("seed");
        ids.push(*t.id.get().expect("pk"));
    }
    rustango::orm::audit::AuditLog::delete_where("entity_table", "tvop_trash", pool)
        .await
        .expect("clear audit rows");
    let picks: Vec<String> = ids
        .iter()
        .map(|id| format!("_selected_action={id}"))
        .collect();
    let form = format!("action=delete_selected&{}", picks.join("&"));
    let (status, body) = send(&app(pool), Method::POST, "/trash", &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let audited: Vec<(String, String)> = rustango::orm::audit::AuditLog::objects()
        .filter("entity_table", "tvop_trash")
        .fetch(pool)
        .await
        .expect("audit rows")
        .into_iter()
        .map(|r| (r.operation, r.entity_pk))
        .collect();
    assert_eq!(audited, [("soft_delete".to_owned(), ids[0].to_string())]);
}

/// A non-superuser's form never writes a superuser-only field; a superuser's does.
async fn superuser_only_fields_stay_locked(pool: &Pool) {
    let member = app(pool);
    let (status, body) = send(&member, Method::POST, "/members/new", "name=a&boss=on").await;
    assert!(status.is_redirection(), "{status}: {body}");
    let row = Member::objects()
        .fetch(pool)
        .await
        .expect("fetch")
        .remove(0);
    assert!(!row.boss, "a member's create set a superuser-only field");
    let uri = format!("/members/{}/edit", row.id.get().unwrap());
    let (status, body) = send(&member, Method::POST, &uri, "name=b&boss=on").await;
    assert!(status.is_redirection(), "{status}: {body}");
    let boss = |pool: &Pool| {
        let pool = pool.clone();
        async move {
            let row = Member::objects()
                .fetch(&pool)
                .await
                .expect("fetch")
                .remove(0);
            (row.name, row.boss)
        }
    };
    assert_eq!(boss(pool).await, ("b".to_owned(), false));
    let root = app(pool).layer(axum::Extension(rustango::admin::AdminSession::new(
        1, "root", true,
    )));
    let (status, _) = send(&root, Method::POST, &uri, "name=c&boss=on").await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(boss(pool).await, ("c".to_owned(), true));
    // Left out of a member's form, the flag keeps its stored value.
    let (status, _) = send(&member, Method::POST, &uri, "name=d").await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(boss(pool).await, ("d".to_owned(), true));
}

/// A custom bulk action runs the "change" hook and its own named hook on
/// every selected row: one refused row refuses the action, a 403.
async fn a_custom_action_runs_the_change_and_named_hooks(pool: &Pool) {
    let ids = notes(pool, &["locked-a", "nope-b", "open-c", "hidden-d"]).await;
    let app = app(pool);
    let pick = |pks: &[i64]| {
        let picks: String = pks
            .iter()
            .map(|p| format!("&_selected_action={p}"))
            .collect();
        format!("action=touch{picks}")
    };
    for refused in [ids[0], ids[1]] {
        let (status, body) = send(&app, Method::POST, "/touch", &pick(&[refused, ids[2]])).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    assert_eq!(
        titles(pool).await,
        ["hidden-d", "locked-a", "nope-b", "open-c"],
        "a refused action ran"
    );
    let (status, body) = send(&app, Method::POST, "/touch", &pick(&[ids[2], ids[3]])).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(
        titles(pool).await,
        ["hidden-d", "locked-a", "nope-b", "touched"]
    );
}

/// A transaction action judges its rows as `touch` does, and a failing
/// handler's writes roll back.
async fn a_tx_action_runs_the_hooks_and_rolls_back_on_error(pool: &Pool) {
    let ids = notes(pool, &["locked-a", "nope-b", "open-c", "hidden-d"]).await;
    let app = app(pool);
    let pick = |action: &str, pks: &[i64]| {
        let picks: String = pks
            .iter()
            .map(|p| format!("&_selected_action={p}"))
            .collect();
        format!("action={action}{picks}")
    };
    for refused in [ids[0], ids[1]] {
        let form = pick("touch", &[refused, ids[2]]);
        let (status, body) = send(&app, Method::POST, "/touchtx", &form).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let (status, body) = send(&app, Method::POST, "/touchtx", &pick("spoil", &[ids[2]])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        titles(pool).await,
        ["hidden-d", "locked-a", "nope-b", "open-c"],
        "a refused or failed action wrote"
    );
    let form = pick("touch", &[ids[2], ids[3]]);
    let (status, body) = send(&app, Method::POST, "/touchtx", &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(
        titles(pool).await,
        ["hidden-d", "locked-a", "nope-b", "touched"]
    );
}

/// A transaction action judges its rows locked in its transaction: one that
/// waits on a concurrent change sees it. SQLite serializes writers.
async fn a_tx_action_judges_rows_after_a_concurrent_change(pool: &Pool) {
    use rustango::core::{Assignment, UpdateQuery, WhereExpr};
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return;
    }
    let ids = notes(pool, &["open-1"]).await;
    let app = app(pool);
    let mut tx = rustango::sql::write_transaction(pool).await.expect("tx");
    let edit = UpdateQuery::new(
        Note::SCHEMA,
        vec![Assignment::new("title", SqlValue::from("locked-1"))],
        WhereExpr::Predicate(Filter::new("id", Op::Eq, SqlValue::I64(ids[0]))),
    );
    rustango::sql::update_tx(&edit, &mut tx)
        .await
        .expect("edit");
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let call = tokio::spawn({
        let (app, barrier) = (app.clone(), barrier.clone());
        let form = format!("action=touch&_selected_action={}", ids[0]);
        async move {
            barrier.wait().await;
            send(&app, Method::POST, "/touchtx", &form).await.0
        }
    });
    barrier.wait().await;
    // Long enough for the request to block on the row lock.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    tx.commit().await.expect("commit");
    assert_eq!(call.await.unwrap(), StatusCode::FORBIDDEN);
    assert_eq!(titles(pool).await, ["locked-1"]);
}

/// A delete that sets a child's FK to NULL runs the child's "change" hook.
async fn a_set_null_delete_runs_the_child_change_hook(pool: &Pool) {
    let app = app(pool);
    let mut ids = Vec::new();
    for title in ["locked-m", "fine-m"] {
        let id = post_with(pool, &[]).await;
        let mut m = Mark {
            id: Auto::default(),
            post: Some(ForeignKey::new(id)),
            title: title.to_owned(),
        };
        m.insert(pool).await.expect("seed mark");
        ids.push(id);
    }
    let (status, body) = send(&app, Method::POST, &format!("/posts/{}/delete", ids[0]), "").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("change rows of `tvop_mark`"), "{body}");
    let picks = format!("action=delete_selected&_selected_action={}", ids[0]);
    let (status, _) = send(&app, Method::POST, "/posts", &picks).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&app, Method::POST, &format!("/posts/{}/delete", ids[1]), "").await;
    assert!(status.is_redirection(), "{status}");
    let mut posts: Vec<Option<i64>> = Mark::objects()
        .fetch(pool)
        .await
        .expect("marks")
        .into_iter()
        .map(|m| m.post.map(ForeignKey::into_key))
        .collect();
    posts.sort();
    assert_eq!(posts, [None, Some(ids[0])]);
}

async fn post_with(pool: &Pool, replies: &[&str]) -> i64 {
    let mut p = Post {
        id: Auto::default(),
        title: "p".to_owned(),
    };
    p.insert(pool).await.expect("seed post");
    let id = *p.id.get().expect("pk");
    for t in replies {
        let mut r = Reply {
            id: Auto::default(),
            post: ForeignKey::new(id),
            title: (*t).to_owned(),
        };
        r.insert(pool).await.expect("seed reply");
    }
    id
}

async fn counts(pool: &Pool) -> (usize, usize) {
    let posts = Post::objects().fetch(pool).await.expect("posts").len();
    let replies = Reply::objects().fetch(pool).await.expect("replies").len();
    (posts, replies)
}

/// A delete may not cascade into a row the child's "delete" or "view" hook
/// refuses: 403 and nothing goes. Rows it may delete go with the parent.
async fn a_delete_cannot_cascade_past_the_child_hooks(pool: &Pool) {
    let app = app(pool);
    let keep = post_with(pool, &["fine", "keep-x"]).await;
    let hidden = post_with(pool, &["hidden-x"]).await;
    for id in [keep, hidden] {
        let (status, body) = send(&app, Method::POST, &format!("/posts/{id}/delete"), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("tvop_reply"), "{body}");
        let picks = format!("action=delete_selected&_selected_action={id}");
        let (status, _) = send(&app, Method::POST, "/posts", &picks).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert_eq!(counts(pool).await, (2, 3), "a refused delete cascaded");
    let fine = post_with(pool, &["fine-a", "fine-b"]).await;
    let bare = post_with(pool, &[]).await;
    let (status, _) = send(&app, Method::POST, &format!("/posts/{fine}/delete"), "").await;
    assert!(status.is_redirection(), "{status}");
    let picks = format!("action=delete_selected&_selected_action={bare}");
    let (status, _) = send(&app, Method::POST, "/posts", &picks).await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(counts(pool).await, (2, 3));
}

/// The validator sees the value the form writes: a field is read by its
/// name only, never by a renamed column's key.
async fn the_validator_sees_what_is_written(pool: &Pool) {
    let app = app(pool);
    for form in ["label_col=bad", "label=ok&label_col=bad", "label=bad"] {
        let (status, body) = send(&app, Method::POST, "/aliases/new", form).await;
        let saved: Vec<String> = Alias::objects()
            .fetch(pool)
            .await
            .expect("fetch")
            .into_iter()
            .map(|a| a.label)
            .collect();
        assert!(
            !saved.contains(&"bad".to_owned()),
            "{form}: {status} {body}"
        );
    }
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        the_validator_sees_what_is_written,
        superuser_only_fields_stay_locked,
        a_custom_action_runs_the_change_and_named_hooks,
        a_tx_action_runs_the_hooks_and_rolls_back_on_error,
        a_tx_action_judges_rows_after_a_concurrent_change,
        a_set_null_delete_runs_the_child_change_hook,
        a_delete_cannot_cascade_past_the_child_hooks,
        a_bulk_soft_delete_audits_only_the_rows_it_stamps,
        a_create_runs_the_add_hook,
        an_edit_cannot_hide_its_row,
        a_concurrent_change_is_judged_after_it_lands,
        a_list_past_its_scan_cap_is_refused,
        a_form_fk_to_a_hidden_target_is_refused,
        a_hooked_bulk_action_matches_uuid_keys,
        item_views_hide_with_404_and_refuse_with_403,
        a_browser_gets_a_page_for_every_refusal,
        lists_and_bulk_actions_skip_hidden_rows,
        a_secret_never_becomes_an_fk_display,
        an_fk_to_a_secret_key_still_has_a_display,
        a_queryset_scope_narrows_template_views,
    ],
);
