#![cfg(all(feature = "tenancy", feature = "postgres"))]
//! Live tests for the tenant-side auth + `is_superuser` admin gating
//! shipped in v0.6 step 7.
//!
//! Reads `DATABASE_URL`. Skips silently when unset.

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use rustango::core::tenant::{Org, StorageMode};
use rustango::sql::{sqlx, Auto};
use rustango::tenancy::{
    admin::TenantAdminBuilder, routes::RouteConfig, tenant_console::SessionSecret, HeaderResolver,
    TenantPools,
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

fn secret() -> SessionSecret {
    SessionSecret::from_bytes(b"tenant-auth-test-secret-32-bytes".to_vec())
}

/// Demo model — same shape as admin_live's Widget so it has list/edit
/// surface to assert against.
#[derive(Model, Debug, Clone)]
#[rustango(table = "tenauth_widget", display = "label")]
#[allow(dead_code)]
pub struct Widget {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 64)]
    pub label: String,
}

async fn body_text(resp: axum::response::Response) -> String {
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Insert a tenant Org pointing at the registry DB (database mode is
/// the simplest setup for tests — same Postgres backs both layers).
async fn seed_db_mode_tenant(pool: &rustango::sql::PgPool, slug: &str, url: &str) -> Org {
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.to_owned();
        o.display_name = slug.to_owned();
        o.storage_mode = StorageMode::Database;
        o.database_url = Some(url.to_owned());
        o.host_pattern = Some(format!("{slug}.app.test"));
    });
    org.insert(&pool.clone().into()).await.unwrap();
    org
}

/// Recreate the tenant `rustango_users` table directly in `public`
/// (the test's Org points at the registry DB, so `public` is the
/// "tenant schema"). Drops + creates so the test starts clean.
async fn reset_users_table(pool: &rustango::sql::PgPool) {
    sqlx::query(r#"DROP TABLE IF EXISTS "rustango_users" CASCADE"#)
        .execute(pool)
        .await
        .unwrap();
    // Recreate from `User::SCHEMA` via the shared DDL emitter — no
    // hand-written CREATE TABLE to drift when the model gains a column.
    rustango::testkit::create_tables_for::<rustango::auth::User>(&rustango::sql::Pool::Postgres(
        pool.clone(),
    ))
    .await
    .unwrap();
}

async fn insert_user(
    pool: &rustango::sql::PgPool,
    username: &str,
    password: &str,
    is_superuser: bool,
) {
    let hash = rustango::auth::passwords::hash(password).unwrap();
    sqlx::query(
        r#"INSERT INTO "rustango_users" (username, password_hash, is_superuser, active, created_at) VALUES ($1, $2, $3, true, NOW())"#,
    )
    .bind(username)
    .bind(hash)
    .bind(is_superuser)
    .execute(pool)
    .await
    .unwrap();
}

fn build_app(pools: Arc<TenantPools<rustango::sql::sqlx::Postgres>>, url: String) -> axum::Router {
    // Opt into the legacy `/__login` / `/__admin` URL preset — this
    // suite was written against the pre-v0.29 (#85) route shape and its
    // `Location: /__login?...` assertions assume the legacy paths. The
    // friendly default (`/login`) is exercised by other tests; here we
    // pin the `__`-prefixed surface to keep this file self-consistent.
    TenantAdminBuilder::new(pools, url, HeaderResolver::default())
        .routes(RouteConfig::legacy())
        .show_only(["tenauth_widget"])
        .with_session(secret())
        .build()
}

/// Anon traffic to a private route is redirected to `/__login`.
#[tokio::test]
async fn anon_request_redirects_to_login() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let slug = unique("anon");
    seed_db_mode_tenant(&pool, &slug, &url).await;
    reset_users_table(&pool).await;

    let pools = Arc::new(TenantPools::new(pool.clone()));
    let app = build_app(pools, url);

    let req = Request::builder()
        .uri("/tenauth_widget")
        .header("x-org", &slug)
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "anon should 303");
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        location.starts_with("/__login"),
        "should redirect to login, got `{location}`"
    );
    assert!(
        location.contains("next="),
        "should preserve next, got `{location}`"
    );

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

/// `GET /__login` renders the form. Public surface — no cookie needed.
#[tokio::test]
async fn login_form_renders_for_anon() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let slug = unique("loginform");
    seed_db_mode_tenant(&pool, &slug, &url).await;
    reset_users_table(&pool).await;

    let pools = Arc::new(TenantPools::new(pool.clone()));
    let app = build_app(pools, url);

    let req = Request::builder()
        .uri("/__login")
        .header("x-org", &slug)
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_text(resp).await;
    assert!(body.contains("Sign in"), "login form should render: {body}");
    assert!(body.contains(&slug), "should reference tenant slug");

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

/// GET the login form and take both halves of the double-submit CSRF
/// pair off the response: the `rustango_csrf` cookie and the token to
/// post back in `_csrf`. They are the same value (#1607).
///
/// Returns `None` when the build has no `csrf` feature, in which case
/// there is no cookie to read and nothing to verify against.
async fn login_csrf(app: &axum::Router, slug: &str) -> Option<String> {
    let req = Request::builder()
        .method("GET")
        .uri("/__login")
        .header("x-org", slug)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let tokens: Vec<String> = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| {
            v.strip_prefix("rustango_csrf=")
                .and_then(|rest| rest.split(';').next())
                .map(str::to_owned)
        })
        .collect();
    // One cookie, not two different ones (#1711).
    assert!(tokens.len() <= 1, "two CSRF cookies: {tokens:?}");
    tokens.into_iter().next()
}

/// A login POST with no CSRF token is refused, and refused *before*
/// the credentials are looked at — so a third-party page cannot sign
/// the victim's browser into an attacker-controlled account (#1607).
///
/// `SameSite=Lax` does not cover this: login CSRF mints a **new**
/// session rather than replaying an existing one.
#[cfg(feature = "csrf")]
#[tokio::test]
async fn login_without_a_csrf_token_is_refused() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let slug = unique("logincsrf");
    seed_db_mode_tenant(&pool, &slug, &url).await;
    reset_users_table(&pool).await;
    insert_user(&pool, "alice", &secrets::password("hunter2"), true).await;

    let pools = Arc::new(TenantPools::new(pool.clone()));
    let app = build_app(pools, url);

    // Correct credentials, no token. Must be 403 — not a 303 into a
    // session, and not the invalid-credentials redirect either.
    let body = serde_urlencoded::to_string([
        ("username", "alice"),
        ("password", &secrets::password("hunter2")),
    ])
    .unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header("x-org", &slug)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a login POST with no CSRF token must be refused"
    );
    assert!(
        !resp
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| v.starts_with("rustango_tenant_session=")),
        "a refused login must not mint a session"
    );

    // A cookie without a matching form field is still refused — the
    // token has to be posted back, not merely held.
    let token = login_csrf(&app, &slug).await.expect("csrf cookie seeded");
    let body = serde_urlencoded::to_string([
        ("username", "alice"),
        ("password", &secrets::password("hunter2")),
    ])
    .unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header("x-org", &slug)
        .header("cookie", format!("rustango_csrf={token}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN,
        "cookie alone is not enough; the form must echo the token"
    );

    // A full pair from a foreign Origin is refused (#1695): tenants
    // share an apex, so another tenant's page can plant the cookie.
    let body = serde_urlencoded::to_string([
        ("username", "alice"),
        ("password", &secrets::password("hunter2")),
        ("_csrf", token.as_str()),
    ])
    .unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header("x-org", &slug)
        .header("host", "t01.example.com")
        .header("origin", "http://t02.example.com")
        .header("cookie", format!("rustango_csrf={token}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN,
        "a matching pair from a foreign Origin must be refused"
    );

    // And the real flow still works.
    let body = serde_urlencoded::to_string([
        ("username", "alice"),
        ("password", &secrets::password("hunter2")),
        ("_csrf", token.as_str()),
    ])
    .unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header("x-org", &slug)
        .header("cookie", format!("rustango_csrf={token}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::SEE_OTHER,
        "a legitimate login with a matching token must still succeed"
    );

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

/// Wrong credentials → 303 back to `/__login?error=...`.
#[tokio::test]
async fn login_with_wrong_credentials_redirects_to_error() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let slug = unique("badcreds");
    seed_db_mode_tenant(&pool, &slug, &url).await;
    reset_users_table(&pool).await;
    insert_user(&pool, "alice", &secrets::password("hunter2"), true).await;

    let pools = Arc::new(TenantPools::new(pool.clone()));
    let app = build_app(pools, url);

    // Carry a real CSRF token so this test still exercises the
    // credential path rather than stopping at the 403 (#1607).
    let token = login_csrf(&app, &slug).await.unwrap_or_default();
    let body = serde_urlencoded::to_string([
        ("username", "alice"),
        ("password", "WRONG"),
        ("_csrf", token.as_str()),
    ])
    .unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header("x-org", &slug)
        .header("cookie", format!("rustango_csrf={token}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(location.contains("error="), "got `{location}`");

    // No session cookie set.
    let set_cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("rustango_tenant_session="));
    if let Some(c) = set_cookie {
        assert!(
            c.contains("rustango_tenant_session=;") || c.contains("Max-Age=0"),
            "wrong creds should not mint a real session cookie, got: {c}"
        );
    }

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

/// Superuser login → 303, cookie minted, follow-up GET sees full
/// admin (write-buttons / `/new` link present).
#[tokio::test]
async fn superuser_login_grants_read_write_admin() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let slug = unique("super");
    seed_db_mode_tenant(&pool, &slug, &url).await;
    reset_users_table(&pool).await;
    insert_user(&pool, "alice", &secrets::password("hunter2"), true).await;

    // Seed a widget so the list view has content.
    let mut w = Widget {
        id: Auto::default(),
        label: "rw_marker".into(),
    };
    w.insert(&pool.clone().into()).await.unwrap();

    let pools = Arc::new(TenantPools::new(pool.clone()));
    let app = build_app(pools, url);

    // Login — with the CSRF pair, as a browser would (#1607).
    let token = login_csrf(&app, &slug).await.unwrap_or_default();
    let form = serde_urlencoded::to_string([
        ("username", "alice"),
        ("password", &secrets::password("hunter2")),
        ("_csrf", token.as_str()),
    ])
    .unwrap();
    let login_req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header("x-org", &slug)
        .header("cookie", format!("rustango_csrf={token}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let login_resp = app.clone().oneshot(login_req).await.unwrap();
    assert_eq!(login_resp.status(), StatusCode::SEE_OTHER);
    let cookie = extract_session_cookie(&login_resp).expect("cookie should be set");

    // Hit the list view with the cookie.
    let list_req = Request::builder()
        .uri("/tenauth_widget")
        .header("x-org", &slug)
        .header("cookie", &cookie)
        .body(Body::empty())
        .unwrap();
    let list_resp = app.oneshot(list_req).await.unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let body = body_text(list_resp).await;
    assert!(body.contains("rw_marker"), "row should render: {body}");
    // Superuser sees the "+ new" link.
    assert!(
        body.replace("&#x2F;", "/").contains(
            r#"<a href="/__admin/tenauth_widget/new" class="btn btn-primary btn-sm add-link">"#
        ),
        "superuser should see write-link, got: {body}"
    );

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

/// Non-superuser login → cookie minted, but the admin renders in
/// read-only mode (mutating routes 403, write-links hidden). The user
/// holds only `tenauth_widget.view`, which the list needs.
#[tokio::test]
async fn non_superuser_session_forces_read_only_admin() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let slug = unique("ronly");
    seed_db_mode_tenant(&pool, &slug, &url).await;
    reset_users_table(&pool).await;
    insert_user(&pool, "bob", &secrets::password("hunter2"), false).await;
    let bob = {
        use rustango::auth::User;
        use rustango::core::Column as _;
        use rustango::sql::FetcherPool as _;
        User::objects()
            .where_(User::username.eq("bob".to_owned()))
            .fetch(&rustango::sql::Pool::Postgres(pool.clone()))
            .await
            .unwrap()
            .remove(0)
    };
    {
        use rustango::auth::permissions::{assign_role, get_or_create_role, grant_role_perm};
        let role = get_or_create_role("viewer", "", &pool.clone().into())
            .await
            .unwrap();
        grant_role_perm(
            rustango::auth::permissions::Grantor::System,
            role,
            "tenauth_widget.view",
            &pool.clone().into(),
        )
        .await
        .unwrap();
        // The tenant admin lets a non-superuser in with this.
        let access = rustango::auth::permissions::ACCESS_ADMIN_CODENAME;
        grant_role_perm(
            rustango::auth::permissions::Grantor::System,
            role,
            access,
            &pool.clone().into(),
        )
        .await
        .unwrap();
        assign_role(
            rustango::auth::permissions::Grantor::System,
            bob.user_id().unwrap(),
            role,
            &pool.clone().into(),
        )
        .await
        .unwrap();
    }

    let mut w = Widget {
        id: Auto::default(),
        label: "ro_marker".into(),
    };
    w.insert(&pool.clone().into()).await.unwrap();

    let pools = Arc::new(TenantPools::new(pool.clone()));
    let app = build_app(pools, url);

    let token = login_csrf(&app, &slug).await.unwrap_or_default();
    let form = serde_urlencoded::to_string([
        ("username", "bob"),
        ("password", &secrets::password("hunter2")),
        ("_csrf", token.as_str()),
    ])
    .unwrap();
    let login_req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header("x-org", &slug)
        .header("cookie", format!("rustango_csrf={token}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let login_resp = app.clone().oneshot(login_req).await.unwrap();
    assert_eq!(login_resp.status(), StatusCode::SEE_OTHER);
    let cookie = extract_session_cookie(&login_resp).expect("cookie should be set");

    // List view renders OK with the row.
    let list_req = Request::builder()
        .uri("/tenauth_widget")
        .header("x-org", &slug)
        .header("cookie", &cookie)
        .body(Body::empty())
        .unwrap();
    let list_resp = app.clone().oneshot(list_req).await.unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let body = body_text(list_resp).await;
    assert!(body.contains("ro_marker"), "row should render: {body}");

    // Mutating route → 403 (rustango-admin returns FORBIDDEN for
    // read-only tables).
    let new_req = Request::builder()
        .uri("/tenauth_widget/new")
        .header("x-org", &slug)
        .header("cookie", &cookie)
        .body(Body::empty())
        .unwrap();
    let new_resp = app.oneshot(new_req).await.unwrap();
    assert_eq!(
        new_resp.status(),
        StatusCode::FORBIDDEN,
        "non-superuser /new should 403"
    );

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

/// Cookie minted for tenant A is rejected when sent against tenant B
/// (anti-replay defense — `payload.slug` mismatch).
#[tokio::test]
async fn cookie_from_one_tenant_is_rejected_at_another() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let slug_a = unique("a");
    let slug_b = unique("b");
    seed_db_mode_tenant(&pool, &slug_a, &url).await;
    seed_db_mode_tenant(&pool, &slug_b, &url).await;
    reset_users_table(&pool).await;
    insert_user(&pool, "alice", &secrets::password("hunter2"), true).await;

    let pools = Arc::new(TenantPools::new(pool.clone()));
    let app = build_app(pools, url);

    let token = login_csrf(&app, &slug_a).await.unwrap_or_default();
    let form = serde_urlencoded::to_string([
        ("username", "alice"),
        ("password", &secrets::password("hunter2")),
        ("_csrf", token.as_str()),
    ])
    .unwrap();
    let login_req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header("x-org", &slug_a)
        .header("cookie", format!("rustango_csrf={token}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let login_resp = app.clone().oneshot(login_req).await.unwrap();
    let cookie = extract_session_cookie(&login_resp).expect("cookie should be set");

    // Hit tenant B with tenant A's cookie → redirect to login.
    let req = Request::builder()
        .uri("/tenauth_widget")
        .header("x-org", &slug_b)
        .header("cookie", &cookie)
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(location.starts_with("/__login"), "got `{location}`");

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

/// v0.12.1 regression: when a request is authenticated, the tenant
/// admin wraps the inner-router dispatch in
/// `audit::with_source(User { id: session.uid })`. Any audited write
/// inside the request — including the admin's own create/update/delete
/// emit — records `source = "user:<uid>"`.
#[tokio::test]
async fn admin_write_records_user_source_via_with_source_install() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();
    rustango::orm::audit::ensure_table(&pool.clone().into())
        .await
        .unwrap();

    let slug = unique("aud");
    seed_db_mode_tenant(&pool, &slug, &url).await;
    reset_users_table(&pool).await;
    insert_user(&pool, "alice", &secrets::password("hunter2"), true).await;
    let alice_uid: i64 =
        sqlx::query_scalar(r#"SELECT "id" FROM "rustango_users" WHERE "username" = 'alice'"#)
            .fetch_one(&pool)
            .await
            .unwrap();

    let mut w = Widget {
        id: Auto::default(),
        label: "before-edit".into(),
    };
    w.insert(&pool.clone().into()).await.unwrap();
    let widget_pk = w.id.get().copied().unwrap();

    let pools = Arc::new(TenantPools::new(pool.clone()));
    let app = build_app(pools, url);

    // Login — with the CSRF pair, as a browser would (#1607).
    let token = login_csrf(&app, &slug).await.unwrap_or_default();
    let form = serde_urlencoded::to_string([
        ("username", "alice"),
        ("password", &secrets::password("hunter2")),
        ("_csrf", token.as_str()),
    ])
    .unwrap();
    let login_req = Request::builder()
        .method("POST")
        .uri("/__login")
        .header("x-org", &slug)
        .header("cookie", format!("rustango_csrf={token}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let login_resp = app.clone().oneshot(login_req).await.unwrap();
    let cookie = extract_session_cookie(&login_resp).expect("cookie should be set");

    // POST update via the admin.
    let update_form = serde_urlencoded::to_string([
        ("id", widget_pk.to_string().as_str()),
        ("label", "after-edit"),
    ])
    .unwrap();

    // #1713 — a forged update riding the session cookie is refused: no
    // token, or the full pair planted from a sibling tenant's Origin.
    for extra in [
        vec![],
        vec![
            ("cookie", format!("rustango_csrf={token}")),
            ("x-csrf-token", token.clone()),
            ("host", "t01.example.com".to_owned()),
            ("origin", "http://t02.example.com".to_owned()),
        ],
    ] {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!("/tenauth_widget/{widget_pk}"))
            .header("x-org", &slug)
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded");
        for (k, v) in &extra {
            req = req.header(*k, v);
        }
        let forged = req.body(Body::from(update_form.clone())).unwrap();
        let resp = app.clone().oneshot(forged).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{extra:?}");
    }
    let rows: Vec<Widget> = {
        use rustango::sql::FetcherPool as _;
        Widget::objects()
            .fetch(&rustango::sql::Pool::from(pool.clone()))
            .await
            .unwrap()
    };
    assert!(
        rows.iter().all(|w| w.label == "before-edit"),
        "a refused write must change nothing"
    );

    let update_req = Request::builder()
        .method("POST")
        .uri(format!("/tenauth_widget/{widget_pk}"))
        .header("x-org", &slug)
        .header("cookie", &cookie)
        // Admin writes need the CSRF pair too (#1713).
        .header("cookie", format!("rustango_csrf={token}"))
        .header("x-csrf-token", &token)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(update_form))
        .unwrap();
    let resp = app.oneshot(update_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    // Audit entry must be attributed to alice.
    let entries = rustango::orm::audit::fetch_for_entity(
        &pool.clone().into(),
        "tenauth_widget",
        &widget_pk.to_string(),
    )
    .await
    .unwrap();
    assert!(
        entries.iter().any(|e| e.operation == "update"),
        "no update entry recorded: {entries:?}",
    );
    let upd = entries.iter().find(|e| e.operation == "update").unwrap();
    assert_eq!(
        upd.source,
        format!("user:{alice_uid}"),
        "expected user:{alice_uid} attribution, got `{}`",
        upd.source
    );

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

fn extract_session_cookie(resp: &axum::http::Response<Body>) -> Option<String> {
    for v in resp.headers().get_all("set-cookie") {
        let s = v.to_str().ok()?;
        if s.starts_with("rustango_tenant_session=") {
            // Take the first segment up to ; — that's `name=value`.
            let head = s.split(';').next()?;
            return Some(head.to_owned());
        }
    }
    None
}
