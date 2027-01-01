//! Logout ends a user's signed sessions server-side, on every backend.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "sso"))]

use axum::response::Response;
use chrono::{DateTime, Utc};
#[cfg(feature = "totp")]
use rustango::admin::totp_store;
use rustango::auth::{passwords, signed_cookie};
use rustango::core::tenant::TenantSlug;
use rustango::tenancy::operator_console::OperatorConsole;
use rustango::testkit::matrix::Backend;
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::Arc;
use tokio::sync::Mutex;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::{body, Router};
use base64::Engine as _;
use rustango::admin::{AdminUser, Builder};
use rustango::auth::user::User;
use rustango::sql::{sqlx, FetcherPool as _, Pool};

/// The console's pools type only needs some compiled backend; the registry pool picks the real one.
#[cfg(feature = "postgres")]
type AnyBackend = sqlx::Postgres;
#[cfg(all(not(feature = "postgres"), feature = "sqlite"))]
type AnyBackend = sqlx::Sqlite;
#[cfg(all(not(feature = "postgres"), not(feature = "sqlite")))]
type AnyBackend = sqlx::MySql;
use rustango::tenancy::member_auth::{decode, logout, mint_cookie};
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::TenantDb;
use rustango::tenancy::{
    admin::TenantAdminBuilder, routes::RouteConfig, tenant_console, ChainResolver, Operator,
    SubdomainResolver, TenantPools,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{testkit, tri_dialect_test};
use tower::ServiceExt;

type Ts = DateTime<Utc>;

async fn setup(pool: &Pool) {
    // Shared with other suites: create what is missing, never drop.
    testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    // The login reads the TOTP device table when `totp` is on.
    #[cfg(feature = "totp")]
    totp_store::ensure_table(pool).await.expect("totp table");
}

/// Unique per run: the shared tables keep earlier runs' rows.
fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

/// A whole-second cut-off a minute ahead, so no login can land after it by luck.
fn future_cutoff() -> Ts {
    DateTime::from_timestamp(Utc::now().timestamp() + 60, 0).unwrap()
}

/// The `name=value` part of the response's `Set-Cookie` for `name`.
fn set_cookie(res: &Response, name: &str) -> String {
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(&format!("{name}=")))
        .unwrap_or_else(|| panic!("no {name} cookie set: {:?}", res.headers()))
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

fn value(cookie: &str) -> &str {
    cookie.split_once('=').unwrap().1
}

/// A form request with the double-submit CSRF pair set.
async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    host: &str,
    body: String,
    cookie: &str,
) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, host)
                .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
                .header("x-csrf-token", "t")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

// ---- bare admin ---------------------------------------------------------

const ADMIN_COOKIE: &str = "rustango_admin_session";

struct Bare {
    app: Router,
    pool: Pool,
    admin: AdminUser,
}

async fn bare(pool: &Pool) -> Bare {
    let mut admin = AdminUser::new_with_password(
        &unique("adm"),
        &secrets::password("admin-password-1855"),
        true,
    )
    .unwrap();
    admin.insert(pool).await.expect("seed admin");
    let app = Builder::new(pool.clone())
        .admin_prefix("")
        .with_session_auth(SessionSecret::from_bytes(vec![7u8; 32]))
        .build();
    Bare {
        app,
        pool: pool.clone(),
        admin,
    }
}

impl Bare {
    async fn login(&self) -> String {
        let form = format!(
            "username={}&password={pw_admin_password_1855}&_csrf=t",
            self.admin.username,
            pw_admin_password_1855 = secrets::password("admin-password-1855")
        );
        set_cookie(
            &send(&self.app, "POST", "/login", "admin.test", form, "").await,
            ADMIN_COOKIE,
        )
    }

    async fn status(&self, cookie: &str) -> StatusCode {
        send(&self.app, "GET", "/", "admin.test", String::new(), cookie)
            .await
            .status()
    }

    async fn logout(&self, cookie: &str) -> StatusCode {
        send(
            &self.app,
            "POST",
            "/logout",
            "admin.test",
            "_csrf=t".into(),
            cookie,
        )
        .await
        .status()
    }

    async fn row(&self) -> AdminUser {
        AdminUser::objects()
            .filter("id", self.admin.id.get().copied().unwrap())
            .fetch(&self.pool)
            .await
            .unwrap()
            .remove(0)
    }

    async fn set_cutoff(&self, at: Option<Ts>) {
        let mut row = self.row().await;
        row.sessions_revoked_at = at;
        row.save(&self.pool).await.expect("stamp cut-off");
    }
}

/// The `iat` of a bare-admin cookie (`base64(json).sig`).
fn admin_iat(cookie: &str) -> i64 {
    let body = value(cookie).split_once('.').unwrap().0;
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&json).unwrap()["iat"]
        .as_i64()
        .unwrap()
}

/// A cookie from before logout is refused on every device.
async fn a_bare_admin_logout_ends_every_session(pool: &Pool) {
    let env = bare(pool).await;
    let laptop = env.login().await;
    let phone = env.login().await;
    assert_eq!(env.status(&laptop).await, StatusCode::OK);

    assert!(env.logout(&laptop).await.is_redirection());
    for (device, cookie) in [("laptop", laptop), ("phone", phone)] {
        assert!(
            env.status(&cookie).await.is_redirection(),
            "the {device} cookie from before logout must be refused"
        );
    }
}

/// A login gets `iat` = cut-off + 1, so it works right after a logout.
async fn a_bare_admin_login_lands_after_the_cutoff(pool: &Pool) {
    let env = bare(pool).await;
    let cut = future_cutoff();
    env.set_cutoff(Some(cut)).await;
    let cookie = env.login().await;
    assert_eq!(admin_iat(&cookie), cut.timestamp() + 1);
    assert_eq!(env.status(&cookie).await, StatusCode::OK);
}

/// A cookie whose `iat` is ahead of this node's clock still ends at logout.
async fn a_bare_admin_logout_ends_a_cookie_from_a_faster_clock(pool: &Pool) {
    let env = bare(pool).await;
    env.set_cutoff(Some(future_cutoff())).await;
    let cookie = env.login().await;
    env.set_cutoff(None).await;
    assert_eq!(env.status(&cookie).await, StatusCode::OK);

    assert!(env.logout(&cookie).await.is_redirection());
    let cut = env.row().await.sessions_revoked_at.expect("stamped");
    assert_eq!(cut.timestamp(), admin_iat(&cookie) + 1);
    assert!(env.status(&cookie).await.is_redirection());
}

/// The admin form holds an admin user's new password to the built-in policy.
async fn a_bare_admin_password_edit_applies_the_policy(pool: &Pool) {
    let env = bare(pool).await;
    let editor = env.login().await;
    let mut other = AdminUser::new_with_password(
        &unique("pw"),
        &secrets::password("admin-password-1855"),
        true,
    )
    .unwrap();
    other.insert(pool).await.expect("seed admin");
    let uri = format!("/rustango_admin_users/{}", other.id.get().copied().unwrap());
    let edit = |pw: &str| {
        format!(
            "username={}&password_hash={pw}&is_superuser=true&active=true&created_at=2026-01-01T00:00:00&_csrf=t",
            other.username
        )
    };
    let res = send(&env.app, "POST", &uri, "admin.test", edit("a"), &editor).await;
    assert!(!res.status().is_redirection(), "{}", res.status());
    let html = String::from_utf8(
        body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Password rejected"), "{html}");
    let res = send(
        &env.app,
        "POST",
        &uri,
        "admin.test",
        edit(&secrets::password("pw-policy-strong")),
        &editor,
    )
    .await;
    assert!(res.status().is_redirection(), "{}", res.status());
}

/// Deactivating an admin user in the admin stamps the logout cut-off, so
/// reactivating never brings an old cookie back.
async fn deactivating_a_bare_admin_ends_their_sessions(pool: &Pool) {
    let env = bare(pool).await;
    let editor = env.login().await;
    let mut other = AdminUser::new_with_password(
        &unique("off"),
        &secrets::password("admin-password-1855"),
        true,
    )
    .unwrap();
    other.insert(pool).await.expect("seed admin");
    let form = format!(
        "username={}&password={pw_admin_password_1855}&_csrf=t",
        other.username,
        pw_admin_password_1855 = secrets::password("admin-password-1855")
    );
    let theirs = set_cookie(
        &send(&env.app, "POST", "/login", "admin.test", form, "").await,
        ADMIN_COOKIE,
    );
    assert_eq!(env.status(&theirs).await, StatusCode::OK);

    let pk = other.id.get().copied().unwrap();
    let edit = |active: bool| {
        format!(
            "username={}&password_hash=&is_superuser=true{}&created_at=2026-01-01T00:00:00&_csrf=t",
            other.username,
            if active { "&active=true" } else { "" }
        )
    };
    let uri = format!("/rustango_admin_users/{pk}");
    for active in [false, true] {
        let res = send(&env.app, "POST", &uri, "admin.test", edit(active), &editor).await;
        assert!(res.status().is_redirection(), "{}", res.status());
    }
    let row = AdminUser::objects()
        .filter("id", pk)
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    assert!(row.active);
    assert!(
        env.status(&theirs).await.is_redirection(),
        "a cookie from before the deactivation came back"
    );
    assert!(
        row.sessions_revoked_at.is_some(),
        "deactivation not stamped"
    );
}

/// `session::deactivate` ends the sessions; reactivating with a plain ORM
/// save revives none.
async fn the_deactivate_helper_ends_sessions(pool: &Pool) {
    let env = bare(pool).await;
    let cookie = env.login().await;
    let pk = env.admin.id.get().copied().unwrap();
    assert!(signed_cookie::deactivate::<AdminUser>(pool, pk)
        .await
        .unwrap());
    let mut row = env.row().await;
    assert!(!row.active);
    assert!(
        row.sessions_revoked_at.is_some(),
        "deactivation not stamped"
    );
    row.active = true;
    row.save(pool).await.unwrap();
    assert!(
        env.status(&cookie).await.is_redirection(),
        "a cookie from before the deactivation came back"
    );
    assert!(!signed_cookie::deactivate::<AdminUser>(pool, i64::MAX)
        .await
        .unwrap());
}

/// A signed but stale cookie logs this browser out and revokes nothing.
async fn a_stale_bare_admin_cookie_cannot_revoke(pool: &Pool) {
    let env = bare(pool).await;
    let cookie = env.login().await;
    let mut row = env.row().await;
    row.password_hash = "$argon2id$changed".into();
    row.save(&env.pool).await.unwrap();

    assert!(env.logout(&cookie).await.is_redirection());
    assert_eq!(env.row().await.sessions_revoked_at, None);
}

/// A logout while the database is away is a 503, not a fake success.
async fn a_bare_admin_logout_that_cannot_read_fails(pool: &Pool) {
    let env = bare(pool).await;
    let cookie = env.login().await;
    pool.close().await;
    assert_eq!(env.logout(&cookie).await, StatusCode::SERVICE_UNAVAILABLE);
}

/// A login whose lookup fails is a 503 and never counts toward the lockout.
async fn a_bare_admin_login_db_error_is_503_and_not_a_failure(pool: &Pool) {
    let env = bare(pool).await;
    let backend = [Backend::Postgres, Backend::MySql, Backend::Sqlite]
        .into_iter()
        .find(|b| b.kind() == pool.dialect().kind())
        .unwrap();
    let broken_pool = backend.pool().await.unwrap();
    broken_pool.close().await;
    let broken = Builder::new(broken_pool)
        .admin_prefix("")
        .with_session_auth(SessionSecret::from_bytes(vec![7u8; 32]))
        .build();
    let form = format!(
        "username={}&password={pw_admin_password_1855}&_csrf=t",
        env.admin.username,
        pw_admin_password_1855 = secrets::password("admin-password-1855")
    );
    // One past the default lockout of five failures.
    for _ in 0..6 {
        let res = send(&broken, "POST", "/login", "admin.test", form.clone(), "").await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    // The cookie gate fails closed too, without signing the user out.
    let cookie = env.login().await;
    let res = send(&broken, "GET", "/", "admin.test", String::new(), &cookie).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(env.status(&cookie).await, StatusCode::OK);
}

// ---- tenant admin + operator console -----------------------------------

const OP_COOKIE: &str = "rustango_op_session";

struct Tenancy {
    admin: Router,
    console: Router,
    /// The registry: operators and orgs, never tenant data.
    registry: Pool,
    /// The tenant admin's cached tenant pool: the tenant's users.
    tenant_pool: Pool,
    /// The console's own registry pool.
    console_pool: Pool,
    secret: SessionSecret,
    op_secret: SessionSecret,
    slug: String,
    /// Slug and org id, as tenant cookies bind them.
    bound: TenantSlug,
    host: String,
    _dir: tempfile::TempDir,
    /// Keeps the fixture's databases alive.
    _tt: Box<dyn std::any::Any + Send + Sync>,
}

/// One database-mode tenant of a two-tenant fixture on `pool`'s backend,
/// its admin and the console. The registry is never the tenant's database.
async fn tenancy(pool: &Pool) -> Tenancy {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => tenancy_on::<sqlx::Postgres>().await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => tenancy_on::<sqlx::MySql>().await,
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => tenancy_on::<sqlx::Sqlite>().await,
        #[allow(unreachable_patterns)]
        _ => unreachable!("unknown backend"),
    }
}

async fn tenancy_on<DB: TenantDb>() -> Tenancy {
    let dir = tempfile::tempdir().unwrap();
    let tt = TwoTenants::<DB>::database("logout_revokes_sessions_tri")
        .await
        .expect("two tenants")
        .expect("the arm's backend is configured");
    let registry = tt.registry();
    #[cfg(feature = "totp")]
    for p in [registry.clone(), tt.pool(Side::A).await.unwrap()] {
        totp_store::ensure_table(&p).await.expect("totp table");
    }
    let url = tt.registry_url().to_owned();
    let org = tt.org(Side::A).clone();
    let slug = org.slug.clone();
    let host = tt.host(Side::A).to_owned();
    let bound = tt.tenant_slug(Side::A);

    let secret = SessionSecret::from_bytes(b"tenant-admin-session-secret-32b!".to_vec());
    let op_secret = SessionSecret::from_bytes(b"operator-console-secret-32bytes!".to_vec());
    let tenant_pool = tt.pool(Side::A).await.expect("tenant pool");
    let admin = TenantAdminBuilder::new(
        tt.pools().clone(),
        &url,
        ChainResolver::new().push(SubdomainResolver::new("localhost")),
    )
    .routes(RouteConfig::legacy())
    .with_session(secret.clone())
    .build();
    // The console's own registry pool, so a test can break it alone.
    let console_pool = Pool::connect(&url).await.unwrap();
    // Its own registry pool on any backend, as `with_registry` allows.
    let console_pools = Arc::new(TenantPools::<AnyBackend>::with_registry(
        console_pool.clone(),
    ));
    let console = OperatorConsole::new(console_pools, op_secret.clone())
        .brand_storage(Arc::new(rustango::storage::LocalStorage::new(
            dir.path().join("brand"),
        )))
        .impersonation(
            secret.clone(),
            RouteConfig::legacy().impersonation_handoff_url,
        )
        .router();
    Tenancy {
        admin,
        console,
        registry,
        tenant_pool,
        console_pool,
        secret,
        op_secret,
        slug,
        bound,
        host,
        _dir: dir,
        _tt: Box::new(tt),
    }
}

impl Tenancy {
    async fn admin_req(&self, method: &str, uri: &str, body: String, cookie: &str) -> Response {
        send(&self.admin, method, uri, &self.host, body, cookie).await
    }

    async fn console_req(&self, method: &str, uri: &str, body: String, cookie: &str) -> Response {
        send(&self.console, method, uri, "console.test", body, cookie).await
    }

    async fn user(&self) -> User {
        let mut user = testkit::user();
        user.username = unique("u");
        user.is_superuser = true;
        user.password_hash = passwords::hash(&secrets::password("tenant-password-1855")).unwrap();
        user.insert(&self.tenant_pool).await.expect("seed user");
        user
    }

    async fn user_row(&self, user: &User) -> User {
        User::objects()
            .filter("id", user.id.get().copied().unwrap())
            .fetch(&self.tenant_pool)
            .await
            .unwrap()
            .remove(0)
    }

    async fn set_user_cutoff(&self, user: &User, at: Option<Ts>) {
        let mut row = self.user_row(user).await;
        row.sessions_revoked_at = at;
        row.save(&self.tenant_pool).await.expect("stamp cut-off");
    }

    async fn login(&self, user: &User) -> String {
        let form = format!(
            "username={}&password={pw_tenant_password_1855}&_csrf=t",
            user.username,
            pw_tenant_password_1855 = secrets::password("tenant-password-1855")
        );
        let res = self.admin_req("POST", "/__login", form, "").await;
        set_cookie(&res, tenant_console::COOKIE_NAME)
    }

    async fn tenant_status(&self, cookie: &str) -> StatusCode {
        self.admin_req("GET", "/__change-password", String::new(), cookie)
            .await
            .status()
    }

    async fn tenant_logout(&self, cookie: &str) -> StatusCode {
        self.admin_req("POST", "/__logout", "_csrf=t".into(), cookie)
            .await
            .status()
    }

    fn tenant_iat(&self, cookie: &str) -> i64 {
        tenant_console::decode(&self.secret, &self.bound, value(cookie))
            .unwrap()
            .iat
    }

    async fn operator(&self) -> Operator {
        let mut op = Operator::new(
            unique("op"),
            passwords::hash(&secrets::password("operator-password-1855")).unwrap(),
        );
        op.insert(&self.registry).await.expect("seed operator");
        op
    }

    async fn op_row(&self, op: &Operator) -> Operator {
        Operator::objects()
            .filter("id", op.id.get().copied().unwrap())
            .fetch(&self.registry)
            .await
            .unwrap()
            .remove(0)
    }

    async fn set_op_cutoff(&self, op: &Operator, at: Option<Ts>) {
        let mut row = self.op_row(op).await;
        row.sessions_revoked_at = at;
        row.save(&self.registry).await.expect("stamp cut-off");
    }

    async fn console_login(&self, op: &Operator) -> String {
        let form = format!(
            "username={}&password={pw_operator_password_1855}",
            op.username,
            pw_operator_password_1855 = secrets::password("operator-password-1855")
        );
        set_cookie(
            &self.console_req("POST", "/login", form, "").await,
            OP_COOKIE,
        )
    }

    async fn console_status(&self, cookie: &str) -> StatusCode {
        self.console_req("GET", "/", String::new(), cookie)
            .await
            .status()
    }

    async fn console_logout(&self, cookie: &str) -> StatusCode {
        self.console_req("POST", "/logout", String::new(), cookie)
            .await
            .status()
    }

    fn console_iat(&self, cookie: &str) -> i64 {
        rustango::tenancy::session::decode(&self.op_secret, value(cookie))
            .unwrap()
            .iat
    }

    /// Start an impersonation from the console; the handoff URL path.
    async fn handoff(&self, op_cookie: &str) -> String {
        let start = self
            .console_req(
                "POST",
                &format!("/orgs/{}/impersonate", self.slug),
                String::new(),
                op_cookie,
            )
            .await;
        let location = start.headers()["location"].to_str().unwrap().to_owned();
        location[location
            .find("/__impersonation_handoff")
            .expect("handoff url")..]
            .to_owned()
    }

    async fn redeem(&self, handoff: &str) -> Response {
        self.admin_req("GET", handoff, String::new(), "").await
    }
}

/// Logout ends the tenant session on every device.
async fn a_tenant_admin_logout_ends_every_session(pool: &Pool) {
    let env = tenancy(pool).await;
    let user = env.user().await;
    let laptop = env.login(&user).await;
    let phone = env.login(&user).await;
    assert_eq!(env.tenant_status(&laptop).await, StatusCode::OK);

    assert!(env.tenant_logout(&laptop).await.is_redirection());
    for (device, cookie) in [("laptop", &laptop), ("phone", &phone)] {
        assert_eq!(
            env.tenant_status(cookie).await,
            StatusCode::SEE_OTHER,
            "the {device} cookie from before logout must be refused"
        );
    }
}

/// What the auth signals of these tests said: username, path.
static SIGNALLED: Mutex<Vec<(Option<String>, Option<String>)>> = Mutex::const_new(Vec::new());

/// The paths signalled for `name`, in order.
async fn signalled(name: &str) -> Vec<String> {
    let seen = SIGNALLED.lock().await;
    let of = seen.iter().filter(|(n, _)| n.as_deref() == Some(name));
    of.map(|(_, path)| path.clone().unwrap()).collect()
}

/// Sign-in and logout signals name the user and the path the client called,
/// on all three consoles and under a mount prefix.
async fn auth_signals_name_the_user_and_the_real_path(pool: &Pool) {
    use rustango::orm::signals::auth::{connect_user_logged_in, connect_user_logged_out};
    connect_user_logged_in(|ctx| async move {
        let said = (Some(ctx.username), ctx.request.path);
        SIGNALLED.lock().await.push(said);
    });
    connect_user_logged_out(|ctx| async move {
        SIGNALLED
            .lock()
            .await
            .push((ctx.username, ctx.request.path));
    });

    let mut env = tenancy(pool).await;
    let user = env.user().await;
    let cookie = env.login(&user).await;
    assert!(env.tenant_logout(&cookie).await.is_redirection());
    assert_eq!(signalled(&user.username).await, ["/__login", "/__logout"]);

    let op = env.operator().await;
    let cookie = env.console_login(&op).await;
    assert!(env.console_logout(&cookie).await.is_redirection());
    assert_eq!(signalled(&op.username).await, ["/login", "/logout"]);

    env.console = Router::new().nest("/ops", env.console);
    let op = env.operator().await;
    let form = format!(
        "username={}&password={}",
        op.username,
        secrets::password("operator-password-1855")
    );
    let res = send(&env.console, "POST", "/ops/login", "console.test", form, "").await;
    let cookie = set_cookie(&res, OP_COOKIE);
    let out = "/ops/logout";
    send(
        &env.console,
        "POST",
        out,
        "console.test",
        String::new(),
        &cookie,
    )
    .await;
    assert_eq!(signalled(&op.username).await, ["/ops/login", out]);

    let bare = bare(pool).await;
    let app = Router::new().nest("/back", bare.app);
    let form = format!(
        "username={}&password={}&_csrf=t",
        bare.admin.username,
        secrets::password("admin-password-1855")
    );
    let res = send(&app, "POST", "/back/login", "admin.test", form, "").await;
    let (cookie, out) = (set_cookie(&res, ADMIN_COOKIE), "/back/logout");
    send(&app, "POST", out, "admin.test", "_csrf=t".into(), &cookie).await;
    assert_eq!(signalled(&bare.admin.username).await, ["/back/login", out]);
}

/// A tenant login gets `iat` = cut-off + 1.
async fn a_tenant_admin_login_lands_after_the_cutoff(pool: &Pool) {
    let env = tenancy(pool).await;
    let user = env.user().await;
    let cut = future_cutoff();
    env.set_user_cutoff(&user, Some(cut)).await;
    let cookie = env.login(&user).await;
    assert_eq!(env.tenant_iat(&cookie), cut.timestamp() + 1);
    assert_eq!(env.tenant_status(&cookie).await, StatusCode::OK);
}

/// A tenant cookie whose `iat` is ahead of this node's clock ends at logout.
async fn a_tenant_admin_logout_ends_a_cookie_from_a_faster_clock(pool: &Pool) {
    let env = tenancy(pool).await;
    let user = env.user().await;
    env.set_user_cutoff(&user, Some(future_cutoff())).await;
    let cookie = env.login(&user).await;
    env.set_user_cutoff(&user, None).await;
    assert_eq!(env.tenant_status(&cookie).await, StatusCode::OK);

    assert!(env.tenant_logout(&cookie).await.is_redirection());
    let cut = env.user_row(&user).await.sessions_revoked_at.unwrap();
    assert_eq!(cut.timestamp(), env.tenant_iat(&cookie) + 1);
    assert_eq!(env.tenant_status(&cookie).await, StatusCode::SEE_OTHER);
}

/// A signed but stale tenant cookie revokes nothing.
async fn a_stale_tenant_admin_cookie_cannot_revoke(pool: &Pool) {
    let env = tenancy(pool).await;
    let user = env.user().await;
    let cookie = env.login(&user).await;
    let mut row = env.user_row(&user).await;
    row.password_hash = "$argon2id$changed".into();
    row.save(&env.tenant_pool).await.unwrap();

    assert!(env.tenant_logout(&cookie).await.is_redirection());
    assert_eq!(env.user_row(&user).await.sessions_revoked_at, None);
}

/// With the tenant's database down, every tenant page is the 503 a monitor
/// and a proxy retry, and names no cause.
async fn a_tenant_page_during_an_outage_is_a_503(pool: &Pool) {
    let env = tenancy(pool).await;
    let user = env.user().await;
    let cookie = env.login(&user).await;
    env.tenant_pool.close().await;
    let form = format!(
        "username={}&password={}&_csrf=t",
        user.username,
        secrets::password("tenant-password-1855")
    );
    for (method, uri, body, cookie) in [
        ("POST", "/__login", form.as_str(), ""),
        ("GET", "/", "", cookie.as_str()),
        ("GET", "/rustango_users", "", cookie.as_str()),
        ("GET", "/__change-password", "", cookie.as_str()),
        ("POST", "/__logout", "_csrf=t", cookie.as_str()),
    ] {
        let res = env.admin_req(method, uri, body.into(), cookie).await;
        assert_eq!(
            res.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {uri}"
        );
        assert!(res.headers().contains_key(header::RETRY_AFTER), "{uri}");
        let body = body::to_bytes(res.into_body(), 1 << 16).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("closed pool"), "{uri}: {text}");
    }
}

/// Logging out of an impersonation leaves the operator signed in; the
/// console logout then ends both.
async fn an_impersonation_logout_keeps_the_operator_signed_in(pool: &Pool) {
    let env = tenancy(pool).await;
    let op = env.operator().await;
    let op_cookie = env.console_login(&op).await;
    let imp = set_cookie(
        &env.redeem(&env.handoff(&op_cookie).await).await,
        tenant_console::COOKIE_NAME,
    );
    assert_eq!(env.tenant_status(&imp).await, StatusCode::OK);

    assert!(env.tenant_logout(&imp).await.is_redirection());
    assert_eq!(env.op_row(&op).await.sessions_revoked_at, None);
    assert_eq!(
        env.console_status(&op_cookie).await,
        StatusCode::OK,
        "an impersonation logout must not sign the operator out"
    );

    let imp = set_cookie(
        &env.redeem(&env.handoff(&op_cookie).await).await,
        tenant_console::COOKIE_NAME,
    );
    assert!(env.console_logout(&op_cookie).await.is_redirection());
    assert_eq!(env.console_status(&op_cookie).await, StatusCode::SEE_OTHER);
    assert_eq!(
        env.tenant_status(&imp).await,
        StatusCode::SEE_OTHER,
        "an impersonation cookie must end with the operator's logout"
    );
}

/// While the store of ended sessions fails, an impersonation is refused with
/// "try again", and goes on when the store is back.
async fn a_failing_store_does_not_end_an_impersonation(pool: &Pool) {
    let env = tenancy(pool).await;
    let op_cookie = env.console_login(&env.operator().await).await;
    let imp = set_cookie(
        &env.redeem(&env.handoff(&op_cookie).await).await,
        tenant_console::COOKIE_NAME,
    );
    let rename = |from: &str, to: &str| {
        let sql = format!("ALTER TABLE {from} RENAME TO {to}");
        let registry = env.registry.clone();
        async move {
            rustango::sql::raw_execute_pool(&sql, vec![], &registry)
                .await
                .expect("rename");
        }
    };
    rename("rustango_used_jti", "used_jti_away").await;
    let res = env
        .admin_req("GET", "/__change-password", String::new(), &imp)
        .await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(res.headers().contains_key(header::RETRY_AFTER));
    let cleared = res.headers().get_all(header::SET_COOKIE).iter();
    let cleared = cleared.filter(|v| {
        v.as_bytes()
            .starts_with(tenant_console::COOKIE_NAME.as_bytes())
    });
    assert_eq!(cleared.count(), 0, "the session cookie was dropped");
    rename("used_jti_away", "rustango_used_jti").await;
    assert_eq!(env.tenant_status(&imp).await, StatusCode::OK);
}

/// A handoff minted before the operator logged out is refused.
async fn a_handoff_from_before_the_operator_logout_is_refused(pool: &Pool) {
    let env = tenancy(pool).await;
    let op = env.operator().await;
    let op_cookie = env.console_login(&op).await;
    let handoff = env.handoff(&op_cookie).await;
    assert!(env.console_logout(&op_cookie).await.is_redirection());
    assert_eq!(
        env.redeem(&handoff).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

/// The impersonation session dates from the handoff's mint: `iat` = the
/// operator's cut-off + 1, so it works right after a logout.
async fn an_impersonation_session_carries_the_handoff_mint_time(pool: &Pool) {
    let env = tenancy(pool).await;
    let op = env.operator().await;
    let cut = future_cutoff();
    env.set_op_cutoff(&op, Some(cut)).await;
    let op_cookie = env.console_login(&op).await;
    let imp = set_cookie(
        &env.redeem(&env.handoff(&op_cookie).await).await,
        tenant_console::COOKIE_NAME,
    );
    assert_eq!(env.tenant_iat(&imp), cut.timestamp() + 1);
    assert_eq!(env.tenant_status(&imp).await, StatusCode::OK);
}

/// A console login gets `iat` = cut-off + 1.
async fn a_console_login_lands_after_the_cutoff(pool: &Pool) {
    let env = tenancy(pool).await;
    let op = env.operator().await;
    let cut = future_cutoff();
    env.set_op_cutoff(&op, Some(cut)).await;
    let cookie = env.console_login(&op).await;
    assert_eq!(env.console_iat(&cookie), cut.timestamp() + 1);
    assert_eq!(env.console_status(&cookie).await, StatusCode::OK);
}

/// A console cookie whose `iat` is ahead of this node's clock ends at logout.
async fn a_console_logout_ends_a_cookie_from_a_faster_clock(pool: &Pool) {
    let env = tenancy(pool).await;
    let op = env.operator().await;
    env.set_op_cutoff(&op, Some(future_cutoff())).await;
    let cookie = env.console_login(&op).await;
    env.set_op_cutoff(&op, None).await;
    assert_eq!(env.console_status(&cookie).await, StatusCode::OK);

    assert!(env.console_logout(&cookie).await.is_redirection());
    let cut = env.op_row(&op).await.sessions_revoked_at.unwrap();
    assert_eq!(cut.timestamp(), env.console_iat(&cookie) + 1);
    assert_eq!(env.console_status(&cookie).await, StatusCode::SEE_OTHER);
}

/// A signed but stale console cookie revokes nothing.
async fn a_stale_console_cookie_cannot_revoke(pool: &Pool) {
    let env = tenancy(pool).await;
    let op = env.operator().await;
    let cookie = env.console_login(&op).await;
    let mut row = env.op_row(&op).await;
    row.password_hash = "$argon2id$changed".into();
    row.save(&env.registry).await.unwrap();

    assert!(env.console_logout(&cookie).await.is_redirection());
    assert_eq!(env.op_row(&op).await.sessions_revoked_at, None);
}

/// A console logout while the registry is away is a 503.
async fn a_console_logout_that_cannot_read_fails(pool: &Pool) {
    let env = tenancy(pool).await;
    let op = env.operator().await;
    let cookie = env.console_login(&op).await;
    env.console_pool.close().await;
    assert_eq!(
        env.console_logout(&cookie).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

/// A deactivation stamps the cut-off, so reactivating the
/// operator does not revive a cookie from before it.
async fn deactivating_an_operator_ends_their_console_sessions(pool: &Pool) {
    use rustango::tenancy::operators::set_active;
    let env = tenancy(pool).await;
    let _keeper = env.operator().await;
    let op = env.operator().await;
    let cookie = env.console_login(&op).await;
    assert_eq!(env.console_status(&cookie).await, StatusCode::OK);

    let mut row = env.op_row(&op).await;
    set_active(&env.registry, &mut row, false, None)
        .await
        .unwrap();
    set_active(&env.registry, &mut row, true, None)
        .await
        .unwrap();
    let cut = env.op_row(&op).await.sessions_revoked_at.expect("stamped");
    assert!(env.console_iat(&cookie) <= cut.timestamp());
    assert_eq!(env.console_status(&cookie).await, StatusCode::SEE_OTHER);

    let fresh = env.console_login(&op).await;
    assert_eq!(env.console_status(&fresh).await, StatusCode::OK);
}

// ---- change password ----------------------------------------------------

const NEW_PASSWORD: &str = "N3w-passw0rd-strong";

fn change_form(current: &str, new: &str) -> String {
    format!("current_password={current}&new_password={new}&confirm_password={new}&_csrf=t")
}

async fn body_text(res: Response) -> String {
    let bytes = body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn location(res: &Response) -> String {
    res.headers()[header::LOCATION].to_str().unwrap().to_owned()
}

/// A tenant password change keeps the session that made it, shows the
/// success flash, and ends the user's other sessions.
async fn a_tenant_password_change_ends_only_the_other_sessions(pool: &Pool) {
    let env = tenancy(pool).await;
    let user = env.user().await;
    let this = env.login(&user).await;
    let other = env.login(&user).await;
    let res = env
        .admin_req(
            "POST",
            "/__change-password",
            change_form(&secrets::password("tenant-password-1855"), NEW_PASSWORD),
            &this,
        )
        .await;
    assert!(res.status().is_redirection(), "{:?}", res.status());
    let (to, this) = (
        location(&res),
        set_cookie(&res, tenant_console::COOKIE_NAME),
    );
    let page = env.admin_req("GET", &to, String::new(), &this).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(body_text(page).await.contains("Password updated"));
    assert_eq!(env.tenant_status(&this).await, StatusCode::OK);
    assert_eq!(env.tenant_status(&other).await, StatusCode::SEE_OTHER);
}

/// The tenant change-password form applies the set-password link's policy.
async fn a_tenant_password_change_refuses_a_weak_password(pool: &Pool) {
    let env = tenancy(pool).await;
    let user = env.user().await;
    let cookie = env.login(&user).await;
    let res = env
        .admin_req(
            "POST",
            "/__change-password",
            change_form(&secrets::password("tenant-password-1855"), "password1"),
            &cookie,
        )
        .await;
    assert!(location(&res).contains("error="), "{}", location(&res));
    let row = env.user_row(&user).await;
    assert!(passwords::verify(
        &secrets::password("tenant-password-1855"),
        &row.password_hash
    )
    .unwrap());
}

/// The same on the operator console.
async fn a_console_password_change_ends_only_the_other_sessions(pool: &Pool) {
    let env = tenancy(pool).await;
    let op = env.operator().await;
    let this = env.console_login(&op).await;
    let other = env.console_login(&op).await;
    let res = env
        .console_req(
            "POST",
            "/change-password",
            change_form(&secrets::password("operator-password-1855"), NEW_PASSWORD),
            &this,
        )
        .await;
    assert!(res.status().is_redirection(), "{:?}", res.status());
    let (to, this) = (location(&res), set_cookie(&res, OP_COOKIE));
    let page = env.console_req("GET", &to, String::new(), &this).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(body_text(page).await.contains("Password updated"));
    assert_eq!(env.console_status(&this).await, StatusCode::OK);
    assert_eq!(env.console_status(&other).await, StatusCode::SEE_OTHER);
}

// ---- member -------------------------------------------------------------

/// The tenant user's cut-off: stored whole-second, never moved back, and
/// always before the next login's `iat`.
async fn a_member_logout_cutoff_round_trips(pool: &Pool) {
    let secret = SessionSecret::from_bytes(vec![9u8; 32]);
    let mut user = testkit::user();
    user.username = unique("m");
    user.insert(pool).await.expect("seed user");
    let reload = || async {
        User::objects()
            .filter("id", user.id.get().copied().unwrap())
            .fetch(pool)
            .await
            .unwrap()
            .remove(0)
    };
    let iat = |cookie: String| {
        let value = cookie
            .split(';')
            .next()
            .unwrap()
            .split_once('=')
            .unwrap()
            .1
            .to_owned();
        decode(&secret, &TenantSlug::new(1, "acme"), &value)
            .unwrap()
            .iat
    };

    let before = iat(mint_cookie(&secret, &user, &TenantSlug::new(1, "acme"), 3600).unwrap());
    logout(pool, &user).await.expect("logout");
    let user = reload().await;
    let cut = user.sessions_revoked_at.expect("stamped").timestamp();
    assert!(before <= cut, "the earlier session is covered");

    let next = iat(mint_cookie(&secret, &user, &TenantSlug::new(1, "acme"), 3600).unwrap());
    assert!(next > cut, "the next login lands after the cut-off");

    // A second logout in the same second still covers that login.
    logout(pool, &user).await.expect("logout again");
    let user = reload().await;
    assert!(next <= user.sessions_revoked_at.unwrap().timestamp());
    // A stale row cannot move the cut-off back.
    let mut stale = user.clone();
    stale.sessions_revoked_at = None;
    logout(pool, &stale).await.expect("stale logout");
    assert!(reload().await.sessions_revoked_at >= user.sessions_revoked_at);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_bare_admin_logout_ends_every_session,
        a_bare_admin_login_lands_after_the_cutoff,
        a_bare_admin_logout_ends_a_cookie_from_a_faster_clock,
        a_stale_bare_admin_cookie_cannot_revoke,
        deactivating_a_bare_admin_ends_their_sessions,
        a_bare_admin_password_edit_applies_the_policy,
        the_deactivate_helper_ends_sessions,
        a_bare_admin_logout_that_cannot_read_fails,
        a_bare_admin_login_db_error_is_503_and_not_a_failure,
        a_tenant_admin_logout_ends_every_session,
        auth_signals_name_the_user_and_the_real_path,
        a_tenant_admin_login_lands_after_the_cutoff,
        a_tenant_admin_logout_ends_a_cookie_from_a_faster_clock,
        a_stale_tenant_admin_cookie_cannot_revoke,
        a_tenant_page_during_an_outage_is_a_503,
        an_impersonation_logout_keeps_the_operator_signed_in,
        a_failing_store_does_not_end_an_impersonation,
        a_handoff_from_before_the_operator_logout_is_refused,
        an_impersonation_session_carries_the_handoff_mint_time,
        a_console_login_lands_after_the_cutoff,
        a_console_logout_ends_a_cookie_from_a_faster_clock,
        a_stale_console_cookie_cannot_revoke,
        a_console_logout_that_cannot_read_fails,
        deactivating_an_operator_ends_their_console_sessions,
        a_member_logout_cutoff_round_trips,
        a_tenant_password_change_ends_only_the_other_sessions,
        a_tenant_password_change_refuses_a_weak_password,
        a_console_password_change_ends_only_the_other_sessions,
    ],
}
