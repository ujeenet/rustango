#![cfg(all(feature = "tenancy", feature = "postgres"))]
//! Live integration test for `ViewSet::tenant_router(prefix)` (#80, v0.30).
//!
//! Boots a single tenant in database storage mode (pointing at the same
//! DB the test connects to — degenerate but sufficient to exercise the
//! resolver-chain + per-request-conn-acquire flow), wraps a
//! `tenant_router` with the same `Extension(Arc<TenantContext>)` layer
//! `Server::Builder` mounts in production, and round-trips every CRUD
//! verb via `tower::ServiceExt::oneshot`.
//!
//! The test asserts the v0.30 unification — every builder knob that
//! works for the static `router(prefix, pool)` path also works for
//! `tenant_router(prefix)` — by configuring `filter_fields`,
//! `search_fields`, `ordering`, and `page_size` and exercising each.
//!
//! Reads `DATABASE_URL`. Skips silently when unset.
//!
//! Run: `DATABASE_URL=... cargo test --test viewset_tenant_router_live -- --test-threads=1`

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Extension;
use rustango::api::viewset::ViewSet;
use rustango::core::tenant::StorageMode;
use rustango::core::Model as _;
use rustango::sql::{sqlx, Auto};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::{
    session::SessionSecret, ChainResolver, HeaderResolver, TenantPools, TenantPoolsConfig,
};
use rustango::{migrate as rmig, Model};
use tower::ServiceExt;

static UNIQ: AtomicU64 = AtomicU64::new(0);

fn unique(prefix: &str) -> String {
    let n = UNIQ.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    format!("{prefix}_{pid}_{n}")
}

use tokio::sync::Mutex;

/// Suite-wide lock. Every test in this file resets the shared PG
/// schema; under cargo's default parallel harness two tests would race
/// on PG's `pg_type_typname_nsp_index` / `pg_class_relname_nsp_index`
/// system-catalog uniques when both try to CREATE/DROP the same table
/// at once.
fn live_lock() -> &'static Mutex<()> {
    use std::sync::OnceLock;
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

async fn pool() -> Option<rustango::sql::PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    Some(rustango::sql::PgPool::connect(&url).await.unwrap())
}

/// The test model — single string field so list/retrieve/create/update/
/// delete + filter/search are all exercisable. `ten_vs_widget` table
/// name avoids any collision with other live-test fixtures.
#[derive(Model, Debug, Clone)]
#[rustango(table = "ten_vs_widget", display = "label")]
#[allow(dead_code)]
pub struct Widget {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub label: String,
}

/// A unique column, for the tenant CreateView duplicate (#2033).
#[derive(Model, Debug, Clone)]
#[rustango(table = "ten_vs_code")]
#[allow(dead_code)]
pub struct Code {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(unique, max_length = 16)]
    pub code: String,
}

async fn fresh_widget_table(pool: &rustango::sql::PgPool) {
    sqlx::query(r#"DROP TABLE IF EXISTS ten_vs_widget CASCADE"#)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"CREATE TABLE ten_vs_widget (
            id    BIGSERIAL PRIMARY KEY,
            label VARCHAR(64) NOT NULL
        )"#,
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let s = body_string(resp).await;
    serde_json::from_str(&s).unwrap_or_else(|_| panic!("non-JSON response: {s}"))
}

/// Build the test fixture: registry tables + Org row + Widget table +
/// TenantContext + tenant_router-mounted axum::Router. Returns the slug
/// to put in the `x-org` header and the pool for direct seeding.
async fn fixture(pool: rustango::sql::PgPool) -> (String, rustango::sql::PgPool, axum::Router) {
    let url = std::env::var("DATABASE_URL").unwrap();

    // Registry tables (rustango_orgs etc).
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();
    fresh_widget_table(&pool).await;
    rustango::testkit::matrix::fresh_table::<Code>(&rustango::sql::Pool::Postgres(pool.clone()))
        .await;

    // Single tenant in database mode pointing at this same DB. This
    // avoids the schema-mode `SET search_path` setup the test would
    // otherwise need to manage manually — and the per-request conn
    // path is exercised the same way for either mode.
    let slug = unique("vstest");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.clone();
        o.display_name = "VS Test".into();
        o.storage_mode = StorageMode::Database;
        o.database_url = Some(url.clone());
        o.host_pattern = Some(format!("{slug}.app.test"));
    });
    org.insert(&pool.clone().into()).await.unwrap();

    let ctx = tenant_ctx(&pool);

    // The full v0.30 builder chain — unsupported in the v1
    // tenant_router. If any of these silently no-op, the assertions
    // below would catch it.
    let vs_router = ViewSet::for_model(Widget::SCHEMA, &["id", "label"])
        .allow_anonymous()
        .filter_fields(&["label"])
        .search_fields(&["label"])
        .ordering(&[("id", false)])
        .page_size(2)
        .tenant_router("/api/widgets");

    let app = axum::Router::new().merge(vs_router);
    #[cfg(feature = "template_views")]
    let app = app.merge(template_views_router());
    let app = app.layer(Extension(ctx));
    (slug, pool, app)
}

/// Header-based resolver so the test doesn't need DNS — same shape
/// tenant_admin_live.rs uses.
fn tenant_ctx(pool: &rustango::sql::PgPool) -> Arc<TenantContext<rustango::sql::sqlx::Postgres>> {
    Arc::new(TenantContext::new(
        Arc::new(TenantPools::new(pool.clone())),
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(b"a-test-secret-thirty-two-bytes-x".to_vec()),
        SessionSecret::from_bytes(b"a-test-secret-thirty-two-bytes-y".to_vec()),
    ))
}

/// #2076 — one client's spent budget on one tenant leaves another's intact.
#[tokio::test]
async fn throttle_budgets_are_per_tenant() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (slug_a, pool, _app) = fixture(pool).await;
    let slug_b = unique("vstest");
    let mut org_b = rustango::testkit::org_with(|o| {
        o.slug = slug_b.clone();
        o.storage_mode = StorageMode::Database;
        o.database_url = Some(std::env::var("DATABASE_URL").unwrap());
    });
    org_b.insert(&pool.clone().into()).await.unwrap();
    let app = ViewSet::for_model(Widget::SCHEMA, &["id", "label"])
        .allow_anonymous()
        .throttle_all(1, 60)
        .tenant_router("/api/widgets")
        .layer(Extension(tenant_ctx(&pool)));

    let status = |slug: &str| {
        let req = req_get("/api/widgets", slug);
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap().status() }
    };
    assert_eq!(status(&slug_a).await, StatusCode::OK);
    assert_eq!(status(&slug_a).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        status(&slug_b).await,
        StatusCode::OK,
        "tenant B shares A's budget"
    );
}

/// A throttled app with one tenant whose database is unreachable.
async fn throttled_with_dead_tenant() -> Option<(String, axum::Router)> {
    let pool = pool().await?;
    let (_slug, pool, _app) = fixture(pool).await;
    let dead = unique("vsdead");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = dead.clone();
        o.storage_mode = StorageMode::Database;
        o.database_url = Some("postgres://nobody:x@127.0.0.1:1/none".into());
    });
    org.insert(&pool.clone().into()).await.unwrap();
    let mut ctx = Arc::into_inner(tenant_ctx(&pool)).unwrap();
    ctx.pools = Arc::new(
        TenantPools::new(pool).config(
            TenantPoolsConfig::default()
                .with_database_pool_acquire_timeout(std::time::Duration::from_secs(1)),
        ),
    );
    let app = ViewSet::for_model(Widget::SCHEMA, &["id", "label"])
        .allow_anonymous()
        .throttle_all(1, 60)
        .tenant_router("/api/widgets")
        .layer(Extension(Arc::new(ctx)));
    Some((dead, app))
}

/// Review of #2162 — the 429 comes before the tenant pool is touched.
#[tokio::test]
async fn a_throttled_request_never_connects_to_the_tenant() {
    let _g = live_lock().lock().await;
    let Some((dead, app)) = throttled_with_dead_tenant().await else {
        return;
    };
    let first = app.clone().oneshot(req_get("/api/widgets", &dead)).await;
    // The tenant's database is down: an outage, not a server fault.
    assert_eq!(first.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    let second = app.oneshot(req_get("/api/widgets", &dead)).await;
    assert_eq!(second.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
}

/// Review of #2162 — unknown tenants share one throttled bucket per client.
#[tokio::test]
async fn unknown_tenants_are_throttled() {
    let _g = live_lock().lock().await;
    let Some((_dead, app)) = throttled_with_dead_tenant().await else {
        return;
    };
    for (slug, want) in [
        ("no-such-a", StatusCode::NOT_FOUND),
        ("no-such-b", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let resp = app.clone().oneshot(req_get("/api/widgets", slug)).await;
        assert_eq!(resp.unwrap().status(), want, "{slug}");
    }
}

/// Tenant template views on the same model, for the bad-URL-PK 404 (#1950).
#[cfg(feature = "template_views")]
fn template_views_router() -> axum::Router {
    use rustango::templates::views::{CreateView, DeleteView, DetailView, UpdateView};
    let mut t = rustango::templates::extensions::html_tera();
    t.add_raw_template("page.html", "page").unwrap();
    t.add_raw_template("form.html", "form {{ form.errors | json_encode() | safe }}")
        .unwrap();
    let t = Arc::new(t);
    CreateView::for_model(Code::SCHEMA, &["code"])
        .allow_anonymous()
        .template("form.html")
        .success_url("/codes")
        .tenant_router("/codes", t.clone())
        .merge(
            DetailView::for_model(Widget::SCHEMA)
                .allow_anonymous()
                .template("page.html")
                .tenant_router("/tv", t.clone())
                .merge(
                    UpdateView::for_model(Widget::SCHEMA, &["label"])
                        .allow_anonymous()
                        .template("page.html")
                        .success_url("/tv")
                        .tenant_router("/tv", t.clone()),
                )
                .merge(
                    DeleteView::for_model(Widget::SCHEMA)
                        .allow_anonymous()
                        .template("page.html")
                        .success_url("/tv")
                        .tenant_router("/tv", t),
                ),
        )
}

/// A duplicate on the tenant CreateView is a form error, not a 500 (#2033).
#[cfg(feature = "template_views")]
#[tokio::test]
async fn tenant_create_view_duplicate_is_a_form_error() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (slug, _pool, app) = fixture(pool).await;
    let csrf = "ten-vs-csrf-token-ten-vs-csrf-token-ten-vs-x";
    let post = || {
        Request::builder()
            .method(Method::POST)
            .uri("/codes/new")
            .header("x-org", &slug)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, format!("rustango_csrf={csrf}"))
            .body(Body::from(format!("_csrf={csrf}&code=rs")))
            .unwrap()
    };
    let resp = app.clone().oneshot(post()).await.unwrap();
    assert!(resp.status().is_redirection(), "first: {}", resp.status());
    let resp = app.oneshot(post()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_string(resp).await,
        r#"form {"code":"a row with this value already exists"}"#
    );
}

/// A URL PK that is not an integer is a 404 on the tenant views, not a PG 500.
#[cfg(feature = "template_views")]
#[tokio::test]
async fn tenant_template_views_404_on_a_garbage_pk() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (slug, _pool, app) = fixture(pool).await;
    for uri in ["/tv/abc", "/tv/abc/edit", "/tv/abc/delete"] {
        let resp = app.clone().oneshot(req_get(uri, &slug)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "GET {uri}");
    }
}

fn req_get(uri: &str, slug: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("x-org", slug)
        .body(Body::empty())
        .unwrap()
}

fn req_json(method: Method, uri: &str, slug: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("x-org", slug)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn list_returns_paginated_payload_against_tenant_conn() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (slug, pool, app) = fixture(pool).await;

    for label in ["alpha", "beta", "gamma"] {
        sqlx::query("INSERT INTO ten_vs_widget (label) VALUES ($1)")
            .bind(label)
            .execute(&pool)
            .await
            .unwrap();
    }

    let resp = app
        .clone()
        .oneshot(req_get("/api/widgets", &slug))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    // page_size = 2 → first 2 rows of 3.
    assert_eq!(v["count"], serde_json::json!(3));
    assert_eq!(v["page"], serde_json::json!(1));
    assert_eq!(v["page_size"], serde_json::json!(2));
    assert_eq!(v["last_page"], serde_json::json!(2));
    let results = v["results"].as_array().expect("results array");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["label"], serde_json::json!("alpha"));
    assert_eq!(results[1]["label"], serde_json::json!("beta"));
}

#[tokio::test]
async fn search_param_narrows_via_tenant_router() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (slug, pool, app) = fixture(pool).await;

    for label in ["alpha", "beta", "gamma"] {
        sqlx::query("INSERT INTO ten_vs_widget (label) VALUES ($1)")
            .bind(label)
            .execute(&pool)
            .await
            .unwrap();
    }

    let resp = app
        .oneshot(req_get("/api/widgets?search=bet", &slug))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["count"], serde_json::json!(1));
    let results = v["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["label"], serde_json::json!("beta"));
}

#[tokio::test]
async fn filter_param_exact_match_via_tenant_router() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (slug, pool, app) = fixture(pool).await;

    for label in ["alpha", "beta"] {
        sqlx::query("INSERT INTO ten_vs_widget (label) VALUES ($1)")
            .bind(label)
            .execute(&pool)
            .await
            .unwrap();
    }

    let resp = app
        .oneshot(req_get("/api/widgets?label=alpha", &slug))
        .await
        .unwrap();
    let v = body_json(resp).await;
    let results = v["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["label"], serde_json::json!("alpha"));
}

#[tokio::test]
async fn retrieve_by_pk_via_tenant_router() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (slug, pool, app) = fixture(pool).await;

    let id: i64 = sqlx::query_scalar("INSERT INTO ten_vs_widget (label) VALUES ($1) RETURNING id")
        .bind("solo")
        .fetch_one(&pool)
        .await
        .unwrap();

    let resp = app
        .oneshot(req_get(&format!("/api/widgets/{id}"), &slug))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["id"], serde_json::json!(id));
    assert_eq!(v["label"], serde_json::json!("solo"));
}

#[tokio::test]
async fn create_then_retrieve_via_tenant_router() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (slug, pool, app) = fixture(pool).await;

    let resp = app
        .clone()
        .oneshot(req_json(
            Method::POST,
            "/api/widgets",
            &slug,
            serde_json::json!({ "label": "fresh" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let v = body_json(resp).await;
    let new_id = v["id"].as_i64().expect("returned id");
    assert_eq!(v["label"], serde_json::json!("fresh"));

    // Verify the row landed via direct SQL.
    let label: String = sqlx::query_scalar("SELECT label FROM ten_vs_widget WHERE id = $1")
        .bind(new_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(label, "fresh");
}

#[tokio::test]
async fn update_then_destroy_via_tenant_router() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (slug, pool, app) = fixture(pool).await;

    let id: i64 = sqlx::query_scalar("INSERT INTO ten_vs_widget (label) VALUES ($1) RETURNING id")
        .bind("before")
        .fetch_one(&pool)
        .await
        .unwrap();

    // PUT → full update.
    let resp = app
        .clone()
        .oneshot(req_json(
            Method::PUT,
            &format!("/api/widgets/{id}"),
            &slug,
            serde_json::json!({ "label": "after" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["label"], serde_json::json!("after"));

    // DELETE.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/widgets/{id}"))
                .header("x-org", &slug)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Confirm gone.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ten_vs_widget WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// Tenant resolver miss → the extractor returns 404 before any handler
/// runs. Confirms the `acquire(...)` path surfaces TenantRejection
/// cleanly rather than leaking a 500 from the inner SQL layer.
#[tokio::test]
async fn missing_tenant_header_yields_404() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else { return };
    let (_slug, _pool, app) = fixture(pool).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/widgets")
                // intentionally NO x-org header
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
