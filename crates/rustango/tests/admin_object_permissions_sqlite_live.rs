//! `register_object_permission!` adds
//! per-row enforcement to the admin's `add` / `change` / `delete`
//! / `view` write paths. Each registered hook is consulted at
//! request time; a `false` return yields 403, or 404 when `view` hides the row.

#![cfg(all(feature = "sqlite", feature = "admin", feature = "tenancy"))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::sql::{FetcherPool as _, Pool};
use rustango::Model;
use serde_json::Value;
use tower::ServiceExt;

#[derive(Model, Debug, Clone)]
#[rustango(table = "op_post", display = "title")]
#[allow(dead_code)]
pub struct OpPost {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub owner_id: i64,
}

// Per-object hooks. The "owner_id == 42" rule deliberately denies
// the seeded row (which has owner_id = 7) for every action.
/// Owner 8 is visible but, like everyone but 42, may not change or delete.
fn only_owner_42_view(_parts: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    matches!(
        row.and_then(|r| r.get("owner_id").and_then(Value::as_i64)),
        Some(42 | 8)
    )
}
fn only_owner_42_change(_parts: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    row.and_then(|r| r.get("owner_id").and_then(Value::as_i64)) == Some(42)
}
fn only_owner_42_delete(_parts: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    row.and_then(|r| r.get("owner_id").and_then(Value::as_i64)) == Some(42)
}
fn deny_add(_parts: &axum::http::request::Parts, _row: Option<&Value>) -> bool {
    false
}

rustango::register_object_permission!("op_post", "view", only_owner_42_view);
rustango::register_object_permission!("op_post", "change", only_owner_42_change);
rustango::register_object_permission!("op_post", "delete", only_owner_42_delete);
rustango::register_object_permission!("op_post", "add", deny_add);

fn build_app(pool: Pool) -> axum::Router {
    rustango::admin::Builder::new(pool).admin_prefix("").build()
}

async fn fresh_pool() -> Pool {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::sql::raw_execute_pool(
        &pool,
        r#"CREATE TABLE op_post (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            title    TEXT NOT NULL,
            owner_id INTEGER NOT NULL
        )"#,
        Vec::new(),
    )
    .await
    .expect("create");
    rustango::sql::raw_execute_pool(
        &pool,
        "INSERT INTO op_post (id, title, owner_id) VALUES (1, 'Hi', 7), (2, 'Seen', 8)",
        Vec::new(),
    )
    .await
    .expect("seed");
    pool
}

async fn status_of(method: Method, uri: &str, body: Body) -> StatusCode {
    let pool = fresh_pool().await;
    let app = build_app(pool);
    let req = Request::builder().method(method).uri(uri);
    let req = req
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    resp.status()
}

/// A row the `view` hook hides is absent on every item page: a 403 would confirm it.
#[tokio::test]
async fn view_hook_hides_item_pages_with_404() {
    for (method, uri, body) in [
        (Method::GET, "/op_post/1", ""),
        (Method::GET, "/op_post/1/edit", ""),
        (Method::POST, "/op_post/1", "title=Edited&owner_id=7"),
        (Method::POST, "/op_post/1/delete", ""),
    ] {
        let status = status_of(method.clone(), uri, Body::from(body)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
}

#[tokio::test]
async fn change_hook_blocks_edit_form_with_403() {
    let status = status_of(Method::GET, "/op_post/2/edit", Body::empty()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn change_hook_blocks_update_submit_with_403() {
    let status = status_of(
        Method::POST,
        "/op_post/2",
        Body::from("title=Edited&owner_id=8"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn delete_hook_blocks_delete_submit_with_403() {
    let status = status_of(Method::POST, "/op_post/2/delete", Body::empty()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn add_hook_blocks_create_form_with_403() {
    let status = status_of(Method::GET, "/op_post/new", Body::empty()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn add_hook_blocks_create_submit_with_403() {
    let status = status_of(
        Method::POST,
        "/op_post",
        Body::from("title=New&owner_id=42"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

// #1762: the bulk actions run the same per-row hooks.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "op_bulk",
    admin(actions = "delete_selected, restore_selected, touch_selected, stamp_selected")
)]
#[allow(dead_code)]
pub struct OpBulk {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    pub owner_id: i64,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn owner_42(_parts: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    row.and_then(|r| r.get("owner_id").and_then(Value::as_i64)) == Some(42)
}
rustango::register_object_permission!("op_bulk", "delete", owner_42);
rustango::register_object_permission!("op_bulk", "change", owner_42);

fn deny(_parts: &axum::http::request::Parts, _row: Option<&Value>) -> bool {
    false
}
rustango::register_object_permission!("op_bulk", "stamp_selected", deny);

/// Row 1 belongs to owner 42, row 2 to owner 7; both deleted when `deleted`.
async fn bulk_pool(deleted: bool) -> Pool {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::sql::raw_execute_pool(
        &pool,
        "CREATE TABLE op_bulk (id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL, deleted_at TEXT)",
        Vec::new(),
    )
    .await
    .expect("create");
    rustango::orm::audit::ensure_table_pool(&pool)
        .await
        .expect("audit table");
    let at = if deleted {
        "'2026-01-01T00:00:00Z'"
    } else {
        "NULL"
    };
    rustango::sql::raw_execute_pool(
        &pool,
        &format!(
            "INSERT INTO op_bulk (id, owner_id, deleted_at) VALUES (1, 42, {at}), (2, 7, {at})"
        ),
        Vec::new(),
    )
    .await
    .expect("seed");
    pool
}

async fn run_action(pool: &Pool, form: &'static str) -> StatusCode {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/op_bulk/__action")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    build_app(pool.clone()).oneshot(req).await.unwrap().status()
}

async fn live_ids(pool: &Pool) -> Vec<i64> {
    OpBulk::objects()
        .fetch(pool)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.deleted_at.is_none())
        .map(|r| r.id.get().copied().unwrap())
        .collect()
}

#[tokio::test]
async fn delete_selected_refuses_when_a_row_hook_denies() {
    let pool = bulk_pool(false).await;
    let form = "action=delete_selected&_selected=1&_selected=2";
    assert_eq!(run_action(&pool, form).await, StatusCode::FORBIDDEN);
    assert_eq!(live_ids(&pool).await, vec![1, 2], "nothing deleted");
    let audit = rustango::orm::audit::fetch_for_entity_pool(&pool, "op_bulk", "1").await;
    assert!(
        audit.unwrap().is_empty(),
        "a refused action writes no audit row"
    );

    let form = "action=delete_selected&_selected=1";
    assert_eq!(run_action(&pool, form).await, StatusCode::SEE_OTHER);
    assert_eq!(live_ids(&pool).await, vec![2]);
    let audit = rustango::orm::audit::fetch_for_entity_pool(&pool, "op_bulk", "1").await;
    assert_eq!(audit.unwrap().len(), 1, "the allowed delete is audited");
}

#[tokio::test]
async fn restore_selected_refuses_when_a_row_hook_denies() {
    let pool = bulk_pool(true).await;
    let form = "action=restore_selected&_selected=1&_selected=2";
    assert_eq!(run_action(&pool, form).await, StatusCode::FORBIDDEN);
    assert!(live_ids(&pool).await.is_empty(), "nothing restored");
    let form = "action=restore_selected&_selected=1";
    assert_eq!(run_action(&pool, form).await, StatusCode::SEE_OTHER);
    assert_eq!(live_ids(&pool).await, vec![1]);
}

// #1805: a custom action needs the `change` hook and a hook named after it.
static TOUCHED: std::sync::Mutex<Vec<rustango::core::SqlValue>> = std::sync::Mutex::new(Vec::new());

fn record(ctx: rustango::admin::ActionCtx<'_>) -> rustango::admin::AdminActionFuture<'_> {
    TOUCHED.lock().unwrap().extend_from_slice(ctx.pks());
    Box::pin(async { Ok(()) })
}

async fn run_custom(pool: &Pool, form: &'static str) -> StatusCode {
    use rustango::admin::ActionPerm;
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .register_action("op_bulk", "touch_selected", ActionPerm::Change, record)
        .register_action("op_bulk", "stamp_selected", ActionPerm::Change, record)
        .build();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/op_bulk/__action")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    app.oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn custom_action_refuses_when_a_row_hook_denies() {
    let pool = bulk_pool(false).await;
    let form = "action=touch_selected&_selected=1&_selected=2";
    assert_eq!(run_custom(&pool, form).await, StatusCode::FORBIDDEN);
    assert!(TOUCHED.lock().unwrap().is_empty(), "handler not run");

    let form = "action=stamp_selected&_selected=1";
    assert_eq!(run_custom(&pool, form).await, StatusCode::FORBIDDEN);
    assert!(TOUCHED.lock().unwrap().is_empty(), "named hook refuses");

    let form = "action=touch_selected&_selected=1";
    assert_eq!(run_custom(&pool, form).await, StatusCode::SEE_OTHER);
    assert_eq!(
        *TOUCHED.lock().unwrap(),
        vec![rustango::core::SqlValue::I64(1)]
    );
}

// An action's context holds the rows and the actor the checks approved.
#[derive(Model, Debug, Clone)]
#[rustango(table = "op_ctx", admin(actions = "note_selected"))]
#[allow(dead_code)]
pub struct OpCtx {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    pub owner_id: i64,
}

/// The actor each `view` hook call saw; owner 7's rows are hidden.
static HOOK_ACTORS: std::sync::Mutex<Vec<rustango::auth::object_permissions::Actor>> =
    std::sync::Mutex::new(Vec::new());

fn ctx_view(parts: &axum::http::request::Parts, row: Option<&Value>) -> bool {
    HOOK_ACTORS
        .lock()
        .unwrap()
        .push(rustango::auth::object_permissions::Actor::of(parts));
    row.and_then(|r| r.get("owner_id").and_then(Value::as_i64)) != Some(7)
}
rustango::register_object_permission!("op_ctx", "view", ctx_view);

type CtxSeen = (
    Vec<rustango::core::SqlValue>,
    rustango::auth::object_permissions::Actor,
    String,
    String,
    Option<std::net::IpAddr>,
    bool,
);
static CTX_SEEN: std::sync::Mutex<Vec<CtxSeen>> = std::sync::Mutex::new(Vec::new());

#[tokio::test]
async fn action_ctx_has_the_checked_rows_and_actor() {
    use rustango::admin::{ActionCtx, ActionPerm, AdminActionFuture};
    fn note(ctx: ActionCtx<'_>) -> AdminActionFuture<'_> {
        CTX_SEEN.lock().unwrap().push((
            ctx.pks().to_vec(),
            ctx.actor().clone(),
            ctx.method().to_string(),
            ctx.path().to_owned(),
            ctx.client_ip(),
            ctx.org().is_none(),
        ));
        Box::pin(async { Ok(()) })
    }
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    for sql in [
        "CREATE TABLE op_ctx (id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL)",
        "INSERT INTO op_ctx (id, owner_id) VALUES (1, 42), (2, 7), (3, 42)",
    ] {
        rustango::sql::raw_execute_pool(&pool, sql, Vec::new())
            .await
            .expect(sql);
    }
    let app = rustango::admin::Builder::new(pool)
        .admin_prefix("")
        .register_action("op_ctx", "note_selected", ActionPerm::Change, note)
        .build();
    let addr: std::net::SocketAddr = "203.0.113.9:4000".parse().unwrap();
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/op_ctx/__action")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(
            "action=note_selected&_selected=1&_selected=2&_selected=3&_selected=99",
        ))
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(addr));
    let status = app.oneshot(req).await.unwrap().status();
    assert_eq!(status, StatusCode::SEE_OTHER);

    let seen = CTX_SEEN.lock().unwrap().clone();
    let [(pks, actor, method, path, ip, no_org)] = seen.as_slice() else {
        panic!("the handler ran once: {seen:?}");
    };
    use rustango::core::SqlValue::I64;
    assert_eq!(
        pks,
        &vec![I64(1), I64(3)],
        "hidden and missing rows are dropped"
    );
    let hooks = HOOK_ACTORS.lock().unwrap().clone();
    assert!(
        !hooks.is_empty() && hooks.iter().all(|a| a == actor),
        "{hooks:?} vs {actor:?}"
    );
    assert_eq!(actor, &rustango::auth::object_permissions::Actor::OpenAdmin);
    assert_eq!(
        (method.as_str(), path.as_str()),
        ("POST", "/op_ctx/__action")
    );
    assert_eq!(*ip, Some(addr.ip()));
    assert!(no_org, "a bare admin has no tenant");
}

// #2231: the "view" hook hides rows from the list, autocomplete and FK facet names.
#[derive(Model, Debug, Clone)]
#[rustango(table = "op_note", admin(list_display = "id", list_filter = "post_id"))]
#[allow(dead_code)]
pub struct OpNote {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(fk = "op_post", on = "id")]
    pub post_id: i64,
}

/// FK cells show the post's name (#2267).
#[derive(Model, Debug, Clone)]
#[rustango(table = "op_cite")]
#[allow(dead_code)]
pub struct OpCite {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(fk = "op_post", on = "id")]
    pub post_id: i64,
}

/// Post 1 belongs to owner 7 (denied), post 2 to owner 42; one note on each.
async fn view_pool() -> Pool {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    for sql in [
        "CREATE TABLE op_post (id INTEGER PRIMARY KEY, title TEXT NOT NULL, owner_id INTEGER NOT NULL)",
        "CREATE TABLE op_note (id INTEGER PRIMARY KEY, post_id INTEGER NOT NULL)",
        "INSERT INTO op_post (id, title, owner_id) VALUES (1, 'theirs-row', 7), (2, 'mine-row', 42)",
        // Denied rows that sort before every allowed one.
        "INSERT INTO op_post (id, title, owner_id) VALUES (3, 'aaa-1', 7), (4, 'aaa-2', 7), (5, 'aaa-3', 7)",
        "INSERT INTO op_note (id, post_id) VALUES (1, 1), (2, 2)",
        "CREATE TABLE op_cite (id INTEGER PRIMARY KEY, post_id INTEGER NOT NULL)",
        "INSERT INTO op_cite (id, post_id) VALUES (1, 1), (2, 2)",
    ] {
        rustango::sql::raw_execute_pool(&pool, sql, Vec::new())
            .await
            .expect(sql);
    }
    pool
}

async fn get_body(uri: &str) -> String {
    use http_body_util::BodyExt as _;
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = build_app(view_pool().await).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn view_hook_hides_rows_from_the_list() {
    let body = get_body("/op_post").await;
    assert!(body.contains("mine-row"), "control: an allowed row shows");
    assert!(!body.contains("theirs-row"), "a denied row is listed");
}

#[tokio::test]
async fn view_hook_hides_rows_from_autocomplete() {
    let body = get_body("/op_post/__autocomplete?q=row").await;
    assert!(body.contains("mine-row"), "control: {body}");
    assert!(
        !body.contains("theirs-row"),
        "a denied row is offered: {body}"
    );
}

#[tokio::test]
async fn view_hook_hides_fk_facet_names() {
    let body = get_body("/op_note").await;
    assert!(body.contains("mine-row"), "control: an allowed name shows");
    assert!(!body.contains("theirs-row"), "a denied row's name shows");
}

// #1818: an action registered with `ActionPerm::Delete` needs `delete`, not `change`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "op_purge", admin(actions = "purge_selected, tidy_selected"))]
#[allow(dead_code)]
pub struct OpPurge {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
}
rustango::register_object_permission!("op_purge", "delete", deny);

static PURGED: std::sync::Mutex<Vec<rustango::core::SqlValue>> = std::sync::Mutex::new(Vec::new());

fn purge(ctx: rustango::admin::ActionCtx<'_>) -> rustango::admin::AdminActionFuture<'_> {
    PURGED.lock().unwrap().extend_from_slice(ctx.pks());
    Box::pin(async { Ok(()) })
}

async fn run_purge(perms: Option<&[&str]>, form: &'static str) -> StatusCode {
    use rustango::admin::ActionPerm;
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::sql::raw_execute_pool(
        &pool,
        "CREATE TABLE op_purge (id INTEGER PRIMARY KEY)",
        Vec::new(),
    )
    .await
    .expect("create");
    rustango::sql::raw_execute_pool(&pool, "INSERT INTO op_purge (id) VALUES (1)", Vec::new())
        .await
        .expect("seed");
    rustango::orm::audit::ensure_table_pool(&pool)
        .await
        .expect("audit table");
    let mut b = rustango::admin::Builder::new(pool)
        .admin_prefix("")
        .register_action("op_purge", "purge_selected", ActionPerm::Delete, purge)
        .register_action("op_purge", "tidy_selected", ActionPerm::Change, purge);
    if let Some(p) = perms {
        b = b.with_user_perms(p.iter().map(|s| (*s).to_owned()));
    }
    let req = Request::builder()
        .method(Method::POST)
        .uri("/op_purge/__action")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    b.build().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn a_delete_action_runs_the_delete_hook_and_perm() {
    let purge_form = "action=purge_selected&_selected=1";
    assert_eq!(run_purge(None, purge_form).await, StatusCode::FORBIDDEN);
    let change_only: &[&str] = &["op_purge.view", "op_purge.change"];
    assert_eq!(
        run_purge(Some(change_only), purge_form).await,
        StatusCode::FORBIDDEN
    );
    assert!(PURGED.lock().unwrap().is_empty(), "handler not run");
    // The same handler as a `change` action passes: no `change` hook denies.
    let tidy = "action=tidy_selected&_selected=1";
    assert_eq!(
        run_purge(Some(change_only), tidy).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(PURGED.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn view_hook_hides_fk_cell_names() {
    let list = get_body("/op_cite").await;
    assert!(list.contains("mine-row"), "control: an allowed name shows");
    assert!(!list.contains("theirs-row"), "the list shows a denied name");
    let allowed = get_body("/op_cite/2").await;
    assert!(
        allowed.contains("mine-row"),
        "control: detail shows the name"
    );
    let denied = get_body("/op_cite/1").await;
    assert!(
        !denied.contains("theirs-row"),
        "the detail shows a denied name"
    );
}

// Autocomplete reads past a first page the hook fully denies.
#[tokio::test]
async fn autocomplete_fills_past_denied_rows() {
    let body = get_body("/op_post/__autocomplete?q=&limit=2").await;
    assert!(body.contains("mine-row"), "allowed row not reached: {body}");
    assert!(!body.contains("aaa-"), "a denied row is offered: {body}");
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "op_shared", display = "title")]
#[allow(dead_code)]
pub struct OpShared {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

/// Visible only when the request is marked as no tenant's.
fn only_global(parts: &axum::http::request::Parts, _row: Option<&Value>) -> bool {
    rustango::core::tenant::RequestTenant::get(&parts.extensions)
        == Some(&rustango::core::tenant::RequestTenant::Global)
}
rustango::register_object_permission!("op_shared", "view", only_global);

/// The fixed-pool admin serves data every tenant shares: a tenant host's
/// marker must not reach its hooks, so a tenant credential counts for nothing.
#[tokio::test]
async fn the_fixed_pool_admin_is_no_tenants() {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::sql::raw_execute_pool(
        &pool,
        "CREATE TABLE op_shared (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL)",
        Vec::new(),
    )
    .await
    .expect("create");
    rustango::sql::raw_execute_pool(
        &pool,
        "INSERT INTO op_shared (id, title) VALUES (1, 'Shared')",
        Vec::new(),
    )
    .await
    .expect("seed");
    // Stands in for the Builder's dispatcher on a tenant host.
    let app = build_app(pool).layer(axum::middleware::from_fn(
        |mut req: Request<Body>, next: axum::middleware::Next| async move {
            req.extensions_mut()
                .insert(rustango::core::tenant::RequestTenant::Tenant(
                    rustango::core::tenant::TenantSlug::new(1, "acme"),
                ));
            next.run(req).await
        },
    ));
    let req = Request::get("/op_shared/1").body(Body::empty()).unwrap();
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
}
