#![cfg(all(feature = "sqlite", feature = "tenancy", feature = "admin"))]
//! Tenant admin sessions end on a password change (#1338), for tenant
//! users and for operator impersonation (#1735). SQLite, no service.

use rustango::tenancy::operator_console::OperatorConsole;
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use rustango::admin::AdminSession;
use rustango::auth::object_permissions::Actor;
use rustango::auth::user::User;
use rustango::core::tenant::Org;
use rustango::sql::{sqlx, FetcherPool as _};
use rustango::tenancy::tenant_console::{
    encode, PasswordFingerprint, SessionSecret, TenantSessionPayload, COOKIE_NAME,
};
use rustango::tenancy::{
    admin::TenantAdminBuilder, routes::RouteConfig, ChainResolver, Operator, SubdomainResolver,
    TenantPools,
};
use tower::ServiceExt;

static UNIQ: AtomicU64 = AtomicU64::new(0);

/// Tracing's callsite interest is process-global: a sibling logging on another
/// thread can hide the handoff line from the capture test's scoped subscriber.
static SUITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// What a user detail page saw: the audit source token, the admin session
/// and the hooks' actor.
type Seen = (String, Option<AdminSession>, Actor);
static SEEN: std::sync::Mutex<Vec<Seen>> = std::sync::Mutex::new(Vec::new());

fn record_actor(parts: &axum::http::request::Parts, _: Option<&serde_json::Value>) -> bool {
    let source = rustango::orm::audit::current_source().as_token();
    let session = parts.extensions.get::<AdminSession>().cloned();
    SEEN.lock()
        .unwrap()
        .push((source, session, Actor::of(parts)));
    true
}
rustango::register_object_permission!("rustango_users", "view", record_actor);

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}{}x{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::SeqCst)
    )
}

struct Env {
    admin: axum::Router,
    pools: Arc<TenantPools<sqlx::Sqlite>>,
    registry: rustango::sql::Pool,
    tenant: rustango::sql::Pool,
    secret: SessionSecret,
    slug: String,
    /// Slug and org id, as tenant cookies bind them.
    bound: rustango::core::tenant::TenantSlug,
    host: String,
    reg_url: String,
    _dir: tempfile::TempDir,
    _suite: tokio::sync::MutexGuard<'static, ()>,
}

/// A migrated registry, one database-mode tenant with a users table,
/// and the tenant admin on legacy routes.
async fn boot() -> Env {
    let suite = SUITE.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let reg_url = format!("sqlite://{}?mode=rwc", dir.path().join("reg.db").display());
    let tenant_url = format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display());
    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(
        rustango::sql::SqlitePool::connect(&reg_url)
            .await
            .expect("registry"),
    ));
    let migrations = dir.path().join("migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    let mut out = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools.as_ref(),
        &reg_url,
        &migrations,
        vec!["migrate-registry".to_owned()],
        &mut out,
    )
    .await
    .expect("migrate-registry");
    let registry = pools.registry_pool();

    let slug = unique("t");
    let host = format!("{slug}.app.test");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.clone();
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = Some(tenant_url.clone());
        o.host_pattern = Some(host.clone());
    });
    org.insert(&registry).await.expect("seed org");
    let bound = rustango::core::tenant::TenantSlug::of(&org).expect("org id");

    let tenant = rustango::sql::Pool::connect(&tenant_url)
        .await
        .expect("tenant");
    rustango::testkit::create_tables_for::<User>(&tenant)
        .await
        .expect("users table");

    let secret = SessionSecret::from_bytes(b"tenant-admin-session-secret-32b!".to_vec());
    let admin = TenantAdminBuilder::new(
        pools.clone(),
        reg_url.clone(),
        ChainResolver::new().push(SubdomainResolver::new("app.test")),
    )
    .routes(RouteConfig::legacy())
    .with_session(secret.clone())
    .build();
    Env {
        admin,
        pools,
        registry,
        tenant,
        secret,
        slug,
        bound,
        host,
        reg_url,
        _dir: dir,
        _suite: suite,
    }
}

impl Env {
    async fn post(&self, uri: &str, cookie: &str, body: &str) -> axum::response::Response {
        self.admin
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::HOST, &self.host)
                    .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
                    .header("x-csrf-token", "t")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn get(&self, uri: &str, cookie: &str) -> axum::response::Response {
        self.admin
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::HOST, &self.host)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }
}

/// A password change stamped in the login second still ends a tenant
/// admin session. The old `iat < password_changed_at` check let it through.
#[tokio::test]
async fn a_password_change_in_the_login_second_ends_a_tenant_admin_session() {
    let env = boot().await;
    let mut user = rustango::testkit::user();
    user.is_superuser = true;
    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("first-password")).unwrap();
    user.insert(&env.tenant).await.expect("seed user");
    let uid = user.id.get().copied().unwrap();

    let login = TenantSessionPayload::new(
        rustango::auth::UserId::new(uid),
        &env.bound,
        3600,
        PasswordFingerprint::of(&env.secret, &user.password_hash),
    );
    let cookie = format!("{COOKIE_NAME}={}", encode(&env.secret, &login));
    assert_eq!(
        env.get("/__change-password", &cookie).await.status(),
        StatusCode::OK,
        "the session works before the change"
    );

    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("second-password")).unwrap();
    user.password_changed_at = chrono::DateTime::from_timestamp(login.iat, 999_000_000);
    user.save(&env.tenant).await.expect("change password");

    let res = env.get("/__change-password", &cookie).await;
    assert_eq!(
        res.status(),
        StatusCode::SEE_OTHER,
        "a session from the change's own second must be refused"
    );
}

/// Log an operator into the console: the operator, the console and its cookie.
async fn console_session(env: &Env) -> (Operator, axum::Router, String) {
    let password = &secrets::password("operator-password-1");
    let mut op = Operator::new(
        unique("op"),
        rustango::auth::passwords::hash(password).unwrap(),
    );
    op.insert(&env.registry).await.expect("seed operator");

    let console = OperatorConsole::new(
        env.pools.clone(),
        SessionSecret::from_bytes(b"operator-console-secret-32bytes!".to_vec()),
    )
    .brand_storage(Arc::new(rustango::storage::LocalStorage::new(
        env._dir.path().join("brand"),
    )))
    .impersonation(
        env.secret.clone(),
        RouteConfig::legacy().impersonation_handoff_url,
    )
    .router();
    let post = |uri: String, body: String, cookie: String| {
        let console = console.clone();
        async move {
            console
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
                        .header("x-csrf-token", "t")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };
    let first = |resp: &axum::response::Response, name| {
        resp.headers()
            .get(name)
            .unwrap_or_else(|| panic!("response has {name}"))
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    };

    let login = post(
        "/login".into(),
        format!("username={}&password={password}", op.username),
        String::new(),
    )
    .await;
    let op_cookie = first(&login, "set-cookie");
    (op, console, op_cookie)
}

/// Log an operator into the console and start impersonating `env`'s
/// tenant. Returns the operator and the handoff redirect.
async fn start_impersonation(env: &Env) -> (Operator, String) {
    let (op, console, op_cookie) = console_session(env).await;
    let post = |uri: String, body: String, cookie: String| {
        let console = console.clone();
        async move {
            console
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
                        .header("x-csrf-token", "t")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };
    let first = |resp: &axum::response::Response, name| {
        resp.headers()
            .get(name)
            .unwrap_or_else(|| panic!("response has {name}"))
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    };

    let start = post(
        format!("/orgs/{}/impersonate", env.slug),
        String::new(),
        op_cookie,
    )
    .await;
    let location = first(&start, "location");
    (op, location)
}

/// A port-routed org's handoff lands on its own port (#1933).
#[tokio::test]
async fn impersonating_a_port_routed_org_lands_on_its_port() {
    let env = boot().await;
    let mut org = Org::objects()
        .filter("slug", env.slug.as_str())
        .fetch(&env.registry)
        .await
        .unwrap()
        .remove(0);
    org.port = Some(8443);
    org.save(&env.registry).await.expect("set port");
    let (_, location) = start_impersonation(&env).await;
    assert!(
        location.contains(&format!("{}:8443/", env.host)),
        "got {location}"
    );
}

/// #2425 — with Secure cookies and no `RUSTANGO_TENANT_SCHEME`, the
/// handoff (a one-time login) goes to https.
#[tokio::test]
async fn the_handoff_uses_https_when_cookies_are_secure() {
    let env = boot().await;
    // Process-wide and set once; skip if an earlier test fixed it off.
    let ours = rustango::auth::signed_cookie::set_secure_cookies(true);
    if (!ours && !rustango::auth::signed_cookie::secure_cookies())
        || std::env::var("RUSTANGO_TENANT_SCHEME").is_ok_and(|s| !s.is_empty())
    {
        return;
    }
    let (_, location) = start_impersonation(&env).await;
    assert!(
        location.starts_with(&format!("https://{}", env.host)),
        "got {location}"
    );
}

/// The handoff token is a live login: the info log names the URL, not it (#2107).
#[tokio::test]
async fn the_handoff_token_is_not_logged() {
    let env = boot().await;
    let out = rustango::testkit::CaptureWriter::default();
    let writer = out.clone();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(sub);
    let (_, location) = start_impersonation(&env).await;
    let token = location.split("token=").nth(1).expect("token in redirect");
    let logged = out.contents();
    assert!(
        logged.contains("minted impersonation handoff token"),
        "{logged}"
    );
    assert!(!logged.contains(token), "{logged}");
}

/// A path-prefix tenant's admin and handoff live under its prefix (#2059).
#[tokio::test]
async fn a_path_prefix_tenant_admin_is_served_under_its_prefix() {
    let env = boot().await;
    let mut org = Org::objects()
        .filter("slug", env.slug.as_str())
        .fetch(&env.registry)
        .await
        .unwrap()
        .remove(0);
    org.path_prefix = Some("/acme".into());
    org.save(&env.registry).await.expect("set prefix");
    rustango::tenancy::invalidate_org_cache();

    let (_, location) = start_impersonation(&env).await;
    assert!(
        location.contains(&format!("{}/acme/__impersonation_handoff?", env.host)),
        "got {location}"
    );
    let handoff = &location[location.find("/acme/").expect("prefixed handoff")..];
    let redeemed = env.get(handoff, "").await;
    let set_cookie = redeemed
        .headers()
        .get("set-cookie")
        .unwrap_or_else(|| panic!("handoff should set a cookie, got {}", redeemed.status()))
        .to_str()
        .unwrap()
        .to_owned();
    // Scoped to the prefix, so a second prefix tenant on this host keeps its own (#2098).
    assert!(set_cookie.contains("Path=/acme;"), "{set_cookie}");
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    assert_eq!(
        redeemed
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap(),
        "/acme/__admin/"
    );
    let page = env.get("/acme/__admin/", &cookie).await;
    assert_eq!(page.status(), StatusCode::OK);
    // On the apex path prefix too, the hooks see the impersonated tenant.
    let mut seen_user = rustango::testkit::user();
    seen_user.username = "prefix-seen".into();
    seen_user.insert(&env.tenant).await.expect("seed user");
    let uid = seen_user.id.get().copied().unwrap();
    SEEN.lock().unwrap().clear();
    let detail = env
        .get(&format!("/acme/__admin/rustango_users/{uid}"), &cookie)
        .await;
    assert_eq!(detail.status(), StatusCode::OK);
    let (_, _, actor) = SEEN.lock().unwrap().pop().expect("the hook ran");
    assert!(
        matches!(&actor, Actor::Operator { impersonating: Some(t), .. } if *t == env.slug),
        "{actor:?}"
    );
    let html = axum::body::to_bytes(page.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);
    // The sidebar link is the full route, not `{admin_prefix}{route}` (#2102).
    assert!(
        html.contains(r#"href="/acme/__change-password""#),
        "sidebar change-password link: {html}"
    );

    // Anonymous: the login redirect keeps the prefix.
    let anon = env.get("/acme/__admin/", "").await;
    assert!(
        anon.headers()
            .get("location")
            .is_some_and(|l| l.to_str().unwrap().starts_with("/acme/__login")),
        "{:?}",
        anon.headers().get("location")
    );

    // #2098 — end-impersonation clears the prefix cookie and a legacy `Path=/` one.
    let ended = env
        .post("/acme/__admin/__end-impersonation", &cookie, "")
        .await;
    let paths = session_cookie_paths(&ended);
    assert_eq!(paths, ["/acme", "/"], "end-impersonation clears");

    // Login and logout use the prefix path too.
    let mut user = rustango::testkit::user();
    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("first-password")).unwrap();
    user.insert(&env.tenant).await.expect("seed user");
    let login = env
        .post(
            "/acme/__login",
            "",
            &format!(
                "username=alice&password={pw_first_password}&_csrf=t",
                pw_first_password = secrets::password("first-password")
            ),
        )
        .await;
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    assert_eq!(session_cookie_paths(&login), ["/acme"], "login sets");
    let session = login.headers()["set-cookie"].to_str().unwrap();
    let session = session.split(';').next().unwrap().to_owned();
    let logout = env.post("/acme/__logout", &session, "").await;
    assert_eq!(session_cookie_paths(&logout), ["/acme"], "logout clears");
}

/// The `Path` of every tenant session `Set-Cookie` on `resp`.
fn session_cookie_paths(resp: &axum::response::Response) -> Vec<String> {
    resp.headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .filter(|v| v.starts_with(&format!("{COOKIE_NAME}=")))
        .map(|v| {
            v.split("; ")
                .find_map(|a| a.strip_prefix("Path="))
                .unwrap_or("")
                .to_owned()
        })
        .collect()
}

/// A `server::Builder` stack serves a path-prefix tenant at
/// `<apex>/<prefix>`, and its console links use the Builder's apex.
#[tokio::test]
async fn a_builder_serves_a_path_prefix_tenant_on_its_apex() {
    let env = boot().await;
    let mut org = Org::objects()
        .filter("slug", env.slug.as_str())
        .fetch(&env.registry)
        .await
        .unwrap()
        .remove(0);
    org.host_pattern = None;
    org.path_prefix = Some("/acme".into());
    org.save(&env.registry).await.expect("set prefix");
    rustango::tenancy::invalidate_org_cache();

    let password = &secrets::password("operator-password-1");
    let mut op = Operator::new(
        unique("op"),
        rustango::auth::passwords::hash(password).unwrap(),
    );
    op.insert(&env.registry).await.expect("seed operator");

    let registry = rustango::sql::SqlitePool::connect(&env.reg_url)
        .await
        .unwrap();
    let app = rustango::server::Builder::from_pool(registry, env.reg_url.clone(), "apex.test")
        .routes(RouteConfig::legacy())
        .into_router()
        .await
        .expect("router");
    let send = |method: &'static str, host: &str, uri: String, cookie: String, body: String| {
        let (app, host) = (app.clone(), host.to_owned());
        async move {
            app.oneshot(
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
    };
    let header_of = |resp: &axum::response::Response, name| {
        resp.headers()
            .get(name)
            .unwrap_or_else(|| panic!("{} has no {name}", resp.status()))
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    };

    let login = send(
        "POST",
        "apex.test",
        "/login".into(),
        String::new(),
        format!("username={}&password={password}", op.username),
    )
    .await;
    let op_cookie = header_of(&login, "set-cookie");
    let start = send(
        "POST",
        "apex.test",
        format!("/orgs/{}/impersonate", env.slug),
        op_cookie.clone(),
        String::new(),
    )
    .await;
    let location = header_of(&start, "location");
    assert!(
        location.contains("//apex.test/acme/__impersonation_handoff?"),
        "got {location}"
    );
    let handoff = location[location.find("/acme/").unwrap()..].to_owned();
    let redeemed = send("GET", "apex.test", handoff, String::new(), String::new()).await;
    assert_eq!(header_of(&redeemed, "location"), "/acme/__admin/");
    let cookie = header_of(&redeemed, "set-cookie");
    let page = send(
        "GET",
        "apex.test",
        "/acme/__admin/".into(),
        cookie.clone(),
        String::new(),
    )
    .await;
    assert_eq!(page.status(), StatusCode::OK);
    let ended = send(
        "POST",
        "apex.test",
        "/acme/__admin/__end-impersonation".into(),
        cookie,
        String::new(),
    )
    .await;
    let back = header_of(&ended, "location");
    assert!(back.ends_with("//apex.test/orgs"), "got {back}");

    // The rest of the apex is still the console; another host's path picks no tenant.
    let console = send("GET", "apex.test", "/orgs".into(), op_cookie, String::new()).await;
    assert_eq!(console.status(), StatusCode::OK);
    let other = send(
        "GET",
        "other.test",
        "/acme/__admin/".into(),
        String::new(),
        String::new(),
    )
    .await;
    assert_eq!(other.status(), StatusCode::NOT_FOUND);

    // With a host of its own too, its prefixed admin is served there.
    org.host_pattern = Some(env.host.clone());
    org.save(&env.registry).await.expect("set host");
    rustango::tenancy::invalidate_org_cache();
    let anon = send(
        "GET",
        &env.host,
        "/acme/__admin/".into(),
        String::new(),
        String::new(),
    )
    .await;
    let to = header_of(&anon, "location");
    assert!(to.starts_with("/acme/__login"), "got {to}");
}

/// A seeded operator and a `server::Builder` app on apex `apex.test`.
async fn builder_app(env: &Env) -> (Operator, axum::Router) {
    let mut op = Operator::new(
        unique("op"),
        rustango::auth::passwords::hash(&secrets::password("operator-password-1")).unwrap(),
    );
    op.insert(&env.registry).await.expect("seed operator");
    let registry = rustango::sql::SqlitePool::connect(&env.reg_url)
        .await
        .unwrap();
    let app = rustango::server::Builder::from_pool(registry, env.reg_url.clone(), "apex.test")
        .routes(RouteConfig::legacy())
        .into_router()
        .await
        .expect("router");
    (op, app)
}

async fn apex_request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    cookie: &str,
    body: String,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, "apex.test")
                .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
                .header("x-csrf-token", "t")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// The page an admin `GET` answers, as text.
async fn page(res: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The `<title>`, the sidebar and the heading name the tenant admin one way,
/// on its own host and on the apex path prefix; links take the org's color.
#[tokio::test]
async fn the_tenant_admin_names_itself_one_way_and_takes_the_org_color() {
    let env = boot().await;
    let mut org = Org::objects()
        .filter("slug", env.slug.as_str())
        .fetch(&env.registry)
        .await
        .unwrap()
        .remove(0);
    org.display_name = "Org Display".into();
    org.brand_name = None;
    org.primary_color = Some("#123456".into());
    org.save(&env.registry).await.expect("brand org");
    rustango::tenancy::invalidate_org_cache();
    let mut user = rustango::testkit::user();
    user.username = "brand-boss".into();
    user.is_superuser = true;
    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("brand-password-1")).unwrap();
    user.insert(&env.tenant).await.expect("seed user");
    let login = TenantSessionPayload::new(
        user.user_id().unwrap(),
        &env.bound,
        3600,
        PasswordFingerprint::of(&env.secret, &user.password_hash),
    );
    let cookie = format!("{COOKIE_NAME}={}", encode(&env.secret, &login));
    let named = |html: &str, name: &str| {
        assert!(
            html.contains(&format!("<title>{name}</title>")),
            "<title>: {html}"
        );
        assert!(
            html.contains(&format!(r#"class="brand-name">{name}</span>"#)),
            "sidebar: {html}"
        );
        assert!(
            html.contains(&format!("<h1>{name}</h1>")),
            "heading: {html}"
        );
        assert!(!html.contains("Rustango Admin"), "{html}");
        assert!(html.contains("--rg-brand: #123456;"), "brand color: {html}");
    };

    // Own host: the configured title, then the org's display name.
    let titled = TenantAdminBuilder::new(
        env.pools.clone(),
        env.reg_url.clone(),
        ChainResolver::new().push(SubdomainResolver::new("app.test")),
    )
    .routes(RouteConfig::legacy())
    .with_session(env.secret.clone())
    .title("Acme Admin")
    .build();
    let get = |app: axum::Router| {
        let req = Request::builder()
            .uri("/__admin/")
            .header(header::HOST, &env.host)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        async move { app.oneshot(req).await.unwrap() }
    };
    named(&page(get(titled).await).await, "Acme Admin");
    named(&page(get(env.admin.clone()).await).await, "Org Display");

    // Apex + path prefix, through a server built with the title.
    org.host_pattern = None;
    org.path_prefix = Some("/acme".into());
    org.save(&env.registry).await.expect("prefix org");
    rustango::tenancy::invalidate_org_cache();
    let registry = rustango::sql::SqlitePool::connect(&env.reg_url)
        .await
        .unwrap();
    let app = rustango::server::Builder::from_pool(registry, env.reg_url.clone(), "apex.test")
        .routes(RouteConfig::legacy())
        .admin_title("Acme Admin")
        .into_router()
        .await
        .expect("router");
    // This server signs its own sessions: sign in through its form.
    let form = format!(
        "username=brand-boss&password={pw_brand_password_1}&_csrf=t",
        pw_brand_password_1 = secrets::password("brand-password-1")
    )
    .to_owned();
    let signed = apex_request(&app, "POST", "/acme/__login", "", form).await;
    let session = signed.headers()["set-cookie"].to_str().unwrap();
    let session = session.split(';').next().unwrap().to_owned();
    let res = apex_request(&app, "GET", "/acme/__admin/", &session, String::new()).await;
    assert_eq!(res.status(), StatusCode::OK);
    named(&page(res).await, "Acme Admin");
}

/// The operator console answers the browser's `/favicon.ico` with the admin icon.
#[tokio::test]
async fn the_console_serves_a_favicon() {
    let env = boot().await;
    let (_, app) = builder_app(&env).await;
    let res = apex_request(&app, "GET", "/favicon.ico", "", String::new()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "image/png");
}

/// A tenant prefix equal to a console path never takes it over: the console
/// keeps `/orgs` and warns once; a path it does not serve reaches the tenant.
#[tokio::test]
async fn a_console_route_wins_over_a_tenant_prefix() {
    let env = boot().await;
    let mut org = Org::objects()
        .filter("slug", env.slug.as_str())
        .fetch(&env.registry)
        .await
        .unwrap()
        .remove(0);
    org.host_pattern = None;
    org.path_prefix = Some("/orgs".into());
    org.save(&env.registry).await.expect("set prefix");
    rustango::tenancy::invalidate_org_cache();
    let (op, app) = builder_app(&env).await;

    let out = rustango::testkit::CaptureWriter::default();
    let writer = out.clone();
    let sub = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::WARN)
        .finish();
    let _guard = tracing::subscriber::set_default(sub);

    let login = apex_request(
        &app,
        "POST",
        "/login",
        "",
        format!(
            "username={}&password={pw_operator_password_1}",
            op.username,
            pw_operator_password_1 = secrets::password("operator-password-1")
        ),
    )
    .await;
    let cookie = login.headers()["set-cookie"].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap().to_owned();
    for _ in 0..2 {
        let page = apex_request(&app, "GET", "/orgs", &cookie, String::new()).await;
        assert_eq!(page.status(), StatusCode::OK);
        let html = axum::body::to_bytes(page.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&html).contains(&env.slug),
            "not the console's tenant list"
        );
    }
    // The shadow check logs from a spawned task: wait for it, then make
    // sure it warned once, not once per request.
    let warned = |s: &str| s.matches("shadowed by an operator console route").count();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while warned(&out.contents()) == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let logged = out.contents();
    assert_eq!(warned(&logged), 1, "{logged}");
    let anon = apex_request(&app, "GET", "/orgs/__admin/", "", String::new()).await;
    let to = anon.headers()["location"].to_str().unwrap();
    assert!(to.starts_with("/orgs/__login"), "got {to}");
}

/// Apex requests reuse the cached prefix lookup: none queries the registry.
#[tokio::test]
async fn apex_requests_do_not_query_the_registry_each_time() {
    let env = boot().await;
    let (_, app) = builder_app(&env).await;
    let paths = ["/nosuch", "/login", "/orgs"];
    for path in paths {
        apex_request(&app, "GET", path, "", String::new()).await;
    }
    let queries = rustango::testkit::assertions::QueryCounter::scope(async {
        for _ in 0..5 {
            for path in paths {
                apex_request(&app, "GET", path, "", String::new()).await;
            }
        }
        rustango::testkit::assertions::QueryCounter::current()
    })
    .await;
    assert_eq!(queries, 0, "registry queries for 15 cached apex requests");
}

/// An operator password change ends their open impersonation session.
/// The cookie is minted through the real console and handoff.
#[tokio::test]
async fn an_operator_password_change_ends_their_impersonation_session() {
    let env = boot().await;
    let (mut op, location) = start_impersonation(&env).await;
    let first = |resp: &axum::response::Response, name| {
        resp.headers()
            .get(name)
            .unwrap_or_else(|| panic!("response has {name}"))
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    };
    let handoff = &location[location
        .find("/__impersonation_handoff")
        .expect("handoff url")..];

    let redeemed = env.get(handoff, "").await;
    let imp_cookie = first(&redeemed, "set-cookie");
    assert!(imp_cookie.starts_with(COOKIE_NAME), "got {imp_cookie}");
    let index = env.get("/__admin/", &imp_cookie).await;
    assert_eq!(
        index.status(),
        StatusCode::OK,
        "the impersonation session works before the change"
    );
    // The sidebar names the operator by id, not by a name (#2110).
    let html = axum::body::to_bytes(index.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);
    let op_id = op.id.get().copied().unwrap();
    assert!(
        html.contains(&format!(
            "Impersonating as operator <strong>#{op_id}</strong>"
        )),
        "the sidebar should name the operator"
    );

    // A reset: new hash, stamped now.
    op.password_hash =
        rustango::auth::passwords::hash(&secrets::password("operator-password-2")).unwrap();
    op.password_changed_at = Some(chrono::Utc::now());
    op.save(&env.registry).await.expect("reset password");

    assert_eq!(
        env.get("/__admin/", &imp_cookie).await.status(),
        StatusCode::SEE_OTHER,
        "the impersonation session must end with the operator's password"
    );
}

/// Ending an impersonation, by its button or by logout, revokes the
/// cookie server-side: a copy stops working (#2038).
#[tokio::test]
async fn ending_an_impersonation_revokes_a_copy_of_its_cookie() {
    let env = boot().await;
    for end in ["/__admin/__end-impersonation", "/__logout"] {
        let (op, location) = start_impersonation(&env).await;
        let handoff = &location[location
            .find("/__impersonation_handoff")
            .expect("handoff url")..];
        let redeemed = env.get(handoff, "").await;
        let cookie = redeemed.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(env.get("/__admin/", &cookie).await.status(), StatusCode::OK);

        let ended = env.post(end, &cookie, "").await;
        assert!(ended.status().is_redirection(), "{end}: {}", ended.status());
        assert_eq!(
            env.get("/__admin/", &cookie).await.status(),
            StatusCode::SEE_OTHER,
            "{end}: a kept copy must be refused"
        );
        let op = Operator::objects()
            .filter("id", op.id.get().copied().unwrap())
            .fetch(&env.registry)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(
            op.sessions_revoked_at, None,
            "{end}: the console session stays"
        );
    }

    // A cookie with no session id could never be revoked, so it is refused.
    let (op, _) = start_impersonation(&env).await;
    let mut legacy = TenantSessionPayload::impersonation(
        op.id.get().copied().unwrap(),
        &env.bound,
        3600,
        PasswordFingerprint::of(&env.secret, &op.password_hash),
        "unused",
    );
    legacy.sid = None;
    let legacy = format!("{COOKIE_NAME}={}", encode(&env.secret, &legacy));
    assert_eq!(
        env.get("/__admin/", &legacy).await.status(),
        StatusCode::SEE_OTHER
    );
}

/// By default the spent handoff and the ended impersonation live in the
/// registry, so a restarted or second replica refuses the copied cookie.
#[tokio::test]
async fn an_ended_impersonation_stays_ended_on_another_replica() {
    use rustango::sql::CounterPool as _;
    let mut env = boot().await;
    let (_, location) = start_impersonation(&env).await;
    let handoff = &location[location
        .find("/__impersonation_handoff")
        .expect("handoff url")..];
    let redeemed = env.get(handoff, "").await;
    let cookie = redeemed.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let ended = env.post("/__admin/__end-impersonation", &cookie, "").await;
    assert!(ended.status().is_redirection(), "{}", ended.status());
    let rows = rustango::tenancy::UsedJti::objects()
        .count(&env.registry)
        .await
        .unwrap();
    assert_eq!(rows, 2, "the handoff jti and the ended session");

    // A fresh process: its own store instance, the same registry.
    let fresh = rustango::tenancy::DbJtiStore::new(env.registry.clone());
    env.admin = admin_with_jti(&env, Arc::new(fresh), false);
    assert_eq!(
        env.get("/__admin/", &cookie).await.status(),
        StatusCode::SEE_OTHER
    );
}

/// The tenant admin with its own handoff/revoke store, set before or
/// after `with_session`.
fn admin_with_jti(
    env: &Env,
    store: Arc<dyn rustango::auth::jti_store::JtiStore>,
    store_first: bool,
) -> axum::Router {
    let reg_url = format!(
        "sqlite://{}?mode=rwc",
        env._dir.path().join("reg.db").display()
    );
    let b = TenantAdminBuilder::new(
        env.pools.clone(),
        reg_url,
        ChainResolver::new().push(SubdomainResolver::new("app.test")),
    )
    .routes(RouteConfig::legacy());
    let b = if store_first {
        b.impersonation_jti_store(store)
            .with_session(env.secret.clone())
    } else {
        b.with_session(env.secret.clone())
            .impersonation_jti_store(store)
    };
    b.build()
}

/// A plugged store holds the used handoff and the ended impersonation,
/// whatever the builder call order, and only that store is read (#2176).
#[tokio::test]
async fn a_plugged_jti_store_backs_the_impersonation_revoke() {
    use rustango::auth::jti_store::{InMemoryJtiStore, JtiStore as _};
    let mut env = boot().await;
    for store_first in [false, true] {
        let store = Arc::new(InMemoryJtiStore::new());
        env.admin = admin_with_jti(&env, store.clone(), store_first);

        let (_, location) = start_impersonation(&env).await;
        let handoff = &location[location
            .find("/__impersonation_handoff")
            .expect("handoff url")..];
        let redeemed = env.get(handoff, "").await;
        let cookie = redeemed.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(
            store.approx_size().await,
            Some(1),
            "{store_first}: the handoff jti"
        );

        let ended = env.post("/__admin/__end-impersonation", &cookie, "").await;
        assert!(ended.status().is_redirection(), "{}", ended.status());
        assert_eq!(
            store.approx_size().await,
            Some(2),
            "{store_first}: the ended session"
        );
        assert_eq!(
            env.get("/__admin/", &cookie).await.status(),
            StatusCode::SEE_OTHER
        );

        // A replica with another store never saw the revoke.
        env.admin = admin_with_jti(&env, Arc::new(InMemoryJtiStore::new()), store_first);
        assert_eq!(env.get("/__admin/", &cookie).await.status(), StatusCode::OK);
    }
}

/// The tenant change-password form applies the shared 8-character rule (#1874).
#[tokio::test]
async fn a_short_new_password_is_refused_by_the_tenant_admin() {
    let env = boot().await;
    let mut user = rustango::testkit::user();
    user.is_superuser = true;
    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("first-password")).unwrap();
    user.insert(&env.tenant).await.expect("seed user");
    let uid = user.id.get().copied().unwrap();
    let login = TenantSessionPayload::new(
        rustango::auth::UserId::new(uid),
        &env.bound,
        3600,
        PasswordFingerprint::of(&env.secret, &user.password_hash),
    );
    let cookie = format!("{COOKIE_NAME}={}", encode(&env.secret, &login));
    let res = env
        .admin
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/__change-password")
                .header(header::HOST, &env.host)
                .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
                .header("x-csrf-token", "t")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "current_password={pw_first_password}&new_password=abc&confirm_password=abc",
                    pw_first_password = secrets::password("first-password")
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = res
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        location.contains("error=") && location.contains("12"),
        "got {location}"
    );
    let stored: Vec<User> = User::objects().fetch(&env.tenant).await.unwrap();
    assert!(
        rustango::auth::passwords::verify(
            &secrets::password("first-password"),
            &stored[0].password_hash
        )
        .unwrap(),
        "the short password must not be stored"
    );
}

/// #1703 — the tenant login, admin pages, change-password page and the
/// logged-in operator console all run under a strict CSP.
#[tokio::test]
async fn tenant_pages_pass_a_strict_csp() {
    use rustango::testkit::{assert_strict_csp_page, with_strict_csp};
    let env = boot().await;
    let app = with_strict_csp(env.admin.clone());
    let mut user = rustango::testkit::user();
    user.is_superuser = true;
    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("first-password")).unwrap();
    user.insert(&env.tenant).await.expect("seed user");
    let uid = user.id.get().copied().unwrap();
    let login = TenantSessionPayload::new(
        rustango::auth::UserId::new(uid),
        &env.bound,
        3600,
        PasswordFingerprint::of(&env.secret, &user.password_hash),
    );
    let cookie = format!("{COOKIE_NAME}={}", encode(&env.secret, &login));
    let get = |uri: String, cookie: String| {
        let app = app.clone();
        let host = env.host.clone();
        async move {
            let req = Request::builder()
                .uri(uri)
                .header(header::HOST, host)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap();
            app.oneshot(req).await.unwrap()
        }
    };
    let pages = [
        ("/__login".to_owned(), String::new()),
        ("/__admin/".to_owned(), cookie.clone()),
        ("/__admin/rustango_users".to_owned(), cookie.clone()),
        ("/__admin/rustango_users/new".to_owned(), cookie.clone()),
        (format!("/__admin/rustango_users/{uid}"), cookie.clone()),
        ("/__admin/__audit".to_owned(), cookie.clone()),
        ("/__change-password".to_owned(), cookie.clone()),
    ];
    for (uri, cookie) in pages {
        assert_strict_csp_page(get(uri.clone(), cookie).await, &uri).await;
    }

    // The console, signed in: every page an operator reads.
    let (_op, console, op_cookie) = console_session(&env).await;
    let console = with_strict_csp(console);
    let mut uris = vec![
        "/".to_owned(),
        "/orgs".to_owned(),
        "/operators".to_owned(),
        "/audit".to_owned(),
        "/change-password".to_owned(),
        format!("/orgs/{}/edit", env.slug),
        format!("/orgs/{}/hosts", env.slug),
    ];
    if cfg!(feature = "admin-sso") {
        uris.push("/sso-shared".to_owned());
    }
    for uri in uris {
        let req = Request::builder()
            .uri(&uri)
            .header(header::COOKIE, &op_cookie)
            .body(Body::empty())
            .unwrap();
        let resp = console.clone().oneshot(req).await.unwrap();
        assert_strict_csp_page(resp, &format!("console {uri}")).await;
    }
}

/// #2097 — `api::create_tenant` refuses a bad host and a host, prefix or
/// port another tenant routes on.
#[tokio::test]
async fn api_create_tenant_checks_the_host() {
    use rustango::core::tenant::{BackendKind, StorageMode};
    use rustango::tenancy::manage::api::{create_tenant, CreateTenantOpts};
    use rustango::tenancy::TenancyError;
    let env = boot().await;
    let mut org = Org::objects()
        .filter("slug", env.slug.as_str())
        .fetch(&env.registry)
        .await
        .unwrap()
        .remove(0);
    org.path_prefix = Some("/taken".into());
    org.port = Some(8443);
    org.save(&env.registry)
        .await
        .expect("claim prefix and port");
    let dir = tempfile::tempdir().unwrap();
    let opts = |host: &str| {
        CreateTenantOpts::default()
            .with_mode(StorageMode::Database)
            .with_backend(Some(BackendKind::Sqlite))
            .with_database_url(Some(format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("new.db").display()
            )))
            .with_host_pattern(Some(host.to_owned()))
            .with_no_migrate(true)
    };
    let reg = "sqlite::memory:";
    let cases = [
        (opts(&env.host), "already used by another tenant"),
        (opts("bad host!"), "host"),
        (
            opts("p.app.test").with_path_prefix(Some("/taken".into())),
            "path prefix `/taken` is already used",
        ),
        (
            opts("q.app.test").with_port(Some(8443)),
            "port 8443 is already used",
        ),
    ];
    for (o, want) in cases {
        match create_tenant(env.pools.as_ref(), reg, dir.path(), &unique("n"), o).await {
            Err(TenancyError::Validation(msg)) => assert!(msg.contains(want), "{msg}"),
            other => panic!("want Validation({want}), got {other:?}"),
        }
    }
    let ok = create_tenant(
        env.pools.as_ref(),
        reg,
        dir.path(),
        &unique("n"),
        opts("fresh.app.test"),
    )
    .await;
    assert!(ok.is_ok(), "{ok:?}");
}

/// An impersonating operator acts as `operator:<id>:impersonating`, never
/// as `user:0` or a username a tenant user could also take (#2110).
#[tokio::test]
async fn an_impersonation_is_attributed_to_the_operator_id() {
    let env = boot().await;
    let (op, location) = start_impersonation(&env).await;
    let op_id = op.id.get().copied().unwrap();
    let mut user = rustango::testkit::user();
    user.username = format!("operator:{}", op.username);
    user.insert(&env.tenant).await.expect("seed user");
    let uid = user.id.get().copied().unwrap();

    let handoff = &location[location
        .find("/__impersonation_handoff")
        .expect("handoff url")..];
    let redeemed = env.get(handoff, "").await;
    let cookie = redeemed.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    SEEN.lock().unwrap().clear();
    let res = env
        .get(&format!("/__admin/rustango_users/{uid}"), &cookie)
        .await;
    assert_eq!(res.status(), StatusCode::OK);

    let (source, session, actor) = SEEN.lock().unwrap().pop().expect("the action ran");
    // Superuser in the impersonated tenant, the one the host routed to.
    let impersonating = Some(env.slug.clone());
    assert_eq!(
        actor,
        Actor::Operator {
            id: op_id,
            impersonating
        }
    );
    let token = format!("operator:{op_id}:impersonating");
    assert_eq!(source, token, "audited writes");
    let session = session.expect("an admin session");
    assert_eq!(session.impersonated_by, Some(op_id));
    assert_eq!(session.actor().as_token(), token, "updated_by");
    assert!(session.username.is_empty(), "{}", session.username);
}

/// A path-prefix tenant's login sends the user home to its own prefix,
/// never to the apex or another tenant's prefix.
#[tokio::test]
async fn a_path_prefix_tenant_login_lands_under_its_prefix() {
    let env = boot().await;
    let mut org = Org::objects()
        .filter("slug", env.slug.as_str())
        .fetch(&env.registry)
        .await
        .unwrap()
        .remove(0);
    org.path_prefix = Some("/t1".into());
    org.save(&env.registry).await.expect("set prefix");
    rustango::tenancy::invalidate_org_cache();
    let mut user = rustango::testkit::user();
    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("first-password")).unwrap();
    user.insert(&env.tenant).await.expect("seed user");

    // Opened directly: the form invents no `next`.
    let form = env.get("/t1/__login", "").await;
    assert_eq!(form.status(), StatusCode::OK);
    let html = axum::body::to_bytes(form.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);
    assert!(
        html.contains(r#"name="next" value="""#),
        "login form next: {html}"
    );

    let login_to = |next: &'static str| {
        let env = &env;
        async move {
            let body = format!(
                "username=alice&password={pw_first_password}&_csrf=t&next={}",
                rustango::http::url_codec::url_encode(next),
                pw_first_password = secrets::password("first-password")
            );
            let resp = env.post("/t1/__login", "", &body).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "next={next}");
            resp.headers()["location"].to_str().unwrap().to_owned()
        }
    };
    // The form's empty `next`, and every `next` that would leave the tenant.
    for next in [
        "",
        "/t1/",
        "/",
        "/t2/x",
        "/t1/__login",
        "/t1/../t2/x",
        "/t1x/y",
    ] {
        assert_eq!(login_to(next).await, "/t1/", "next={next}");
    }
    assert_eq!(login_to("/t1/p/abc").await, "/t1/p/abc");
    // No `next` at all.
    let resp = env
        .post(
            "/t1/__login",
            "",
            &format!(
                "username=alice&password={pw_first_password}&_csrf=t",
                pw_first_password = secrets::password("first-password")
            ),
        )
        .await;
    assert_eq!(resp.headers()["location"], "/t1/");
}

/// A host tenant's login still defaults to `/`.
#[tokio::test]
async fn a_host_tenant_login_defaults_to_the_root() {
    let env = boot().await;
    let form = env.get("/__login", "").await;
    let html = axum::body::to_bytes(form.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);
    assert!(
        html.contains(r#"name="next" value="""#),
        "login form next: {html}"
    );
    let mut user = rustango::testkit::user();
    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("first-password")).unwrap();
    user.insert(&env.tenant).await.expect("seed user");
    let resp = env
        .post(
            "/__login",
            "",
            &format!(
                "username=alice&password={pw_first_password}&_csrf=t&next=%2F__login",
                pw_first_password = secrets::password("first-password")
            ),
        )
        .await;
    assert_eq!(resp.headers()["location"], "/");
    // The form's own empty `next` lands on the root too.
    let resp = env
        .post(
            "/__login",
            "",
            &format!(
                "username=alice&password={pw_first_password}&_csrf=t&next=",
                pw_first_password = secrets::password("first-password")
            ),
        )
        .await;
    assert_eq!(resp.headers()["location"], "/");
}

/// Console pages talk to operators: no build commands, and an inactive
/// tenant shows no impersonate button; refusals come back as a flash.
#[tokio::test]
async fn console_pages_speak_to_operators_and_impersonate_flashes_refusals() {
    let env = boot().await;
    let (_, console, cookie) = console_session(&env).await;
    let send = |method: &str, uri: String| {
        let console = console.clone();
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
            .header("x-csrf-token", "t")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::empty())
            .unwrap();
        async move { console.oneshot(req).await.unwrap() }
    };
    let body = |resp: axum::response::Response| async move {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    };
    let edit = format!("/orgs/{}/edit", env.slug);
    for page in ["/".to_owned(), "/orgs".to_owned(), edit.clone()] {
        let html = body(send("GET", page.clone()).await).await;
        for dev in ["cargo run", "rustango::", "Org::SCHEMA"] {
            assert!(!html.contains(dev), "{page} shows `{dev}`");
        }
    }
    assert!(body(send("GET", edit.clone()).await)
        .await
        .contains("/impersonate"));

    let mut org = Org::objects()
        .filter("slug", env.slug.as_str())
        .fetch(&env.registry)
        .await
        .unwrap()
        .remove(0);
    org.active = false;
    org.save(&env.registry).await.expect("deactivate");
    assert!(
        !body(send("GET", edit.clone()).await)
            .await
            .contains("/impersonate"),
        "an inactive tenant offers impersonation"
    );

    let refused = send("POST", format!("/orgs/{}/impersonate", env.slug)).await;
    assert_eq!(refused.status(), StatusCode::SEE_OTHER);
    let location = refused.headers()["location"].to_str().unwrap();
    assert!(
        location.starts_with(&format!("{edit}?error=")),
        "{location}"
    );
    let missing = send("POST", "/orgs/nope/impersonate".to_owned()).await;
    assert_eq!(missing.status(), StatusCode::SEE_OTHER);
    let location = missing.headers()["location"].to_str().unwrap();
    assert!(location.starts_with("/orgs?error="), "{location}");
}

/// A tenant row a bulk action stamps; the `view` hook hides id 2.
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "ta_ctx", admin(actions = "stamp_selected"))]
#[allow(dead_code)]
pub struct TaCtx {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub note: String,
}

static CTX_HOOK_ACTORS: std::sync::Mutex<Vec<Actor>> = std::sync::Mutex::new(Vec::new());

fn ta_ctx_view(parts: &axum::http::request::Parts, row: Option<&serde_json::Value>) -> bool {
    CTX_HOOK_ACTORS.lock().unwrap().push(Actor::of(parts));
    row.and_then(|r| r.get("id").and_then(serde_json::Value::as_i64)) != Some(2)
}
rustango::register_object_permission!("ta_ctx", "view", ta_ctx_view);

type TaSeen = (Vec<rustango::core::SqlValue>, Actor, Option<String>);
static TA_SEEN: std::sync::Mutex<Vec<TaSeen>> = std::sync::Mutex::new(Vec::new());

/// Under the tenant admin, an action writes in the tenant's transaction
/// with the checked rows, the signed-in user and the tenant.
#[tokio::test]
async fn a_tenant_action_gets_the_tenant_tx_rows_user_and_org() {
    use rustango::admin::{ActionCtx, ActionPerm, AdminActionFuture};
    use rustango::core::{Assignment, Filter, Model as _, Op, SqlValue, UpdateQuery, WhereExpr};
    fn stamp(mut ctx: ActionCtx<'_>) -> AdminActionFuture<'_> {
        TA_SEEN.lock().unwrap().push((
            ctx.pks().to_vec(),
            ctx.actor().clone(),
            ctx.org().map(|o| o.slug.clone()),
        ));
        Box::pin(async move {
            let q = UpdateQuery::new(
                TaCtx::SCHEMA,
                vec![Assignment::new("note", SqlValue::String("done".into()))],
                WhereExpr::Predicate(Filter::new(
                    "id",
                    Op::In,
                    SqlValue::List(ctx.pks().to_vec()),
                )),
            );
            rustango::sql::update_tx(&q, ctx.tx()).await?;
            Ok(())
        })
    }
    let env = boot().await;
    rustango::testkit::create_tables_for::<TaCtx>(&env.tenant)
        .await
        .expect("ta_ctx table");
    for id in 1..=3 {
        TaCtx {
            id,
            note: "new".into(),
        }
        .insert(&env.tenant)
        .await
        .expect("seed");
    }
    let mut user = rustango::testkit::user();
    user.is_superuser = true;
    user.insert(&env.tenant).await.expect("seed user");
    let uid = user.id.get().copied().unwrap();
    let login = TenantSessionPayload::new(
        rustango::auth::UserId::new(uid),
        &env.bound,
        3600,
        PasswordFingerprint::of(&env.secret, &user.password_hash),
    );
    let cookie = format!("{COOKIE_NAME}={}", encode(&env.secret, &login));
    let admin = TenantAdminBuilder::new(
        env.pools.clone(),
        env.reg_url.clone(),
        ChainResolver::new().push(SubdomainResolver::new("app.test")),
    )
    .routes(RouteConfig::legacy())
    .with_session(env.secret.clone())
    .register_action("ta_ctx", "stamp_selected", ActionPerm::Change, stamp)
    .build();
    let env = Env { admin, ..env };
    let resp = env
        .post(
            "/__admin/ta_ctx/__action",
            &cookie,
            "action=stamp_selected&_selected=1&_selected=2&_selected=3",
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    let seen = TA_SEEN.lock().unwrap().clone();
    let [(pks, actor, org)] = seen.as_slice() else {
        panic!("the handler ran once: {seen:?}");
    };
    assert_eq!(pks, &vec![SqlValue::I64(1), SqlValue::I64(3)]);
    let Actor::TenantUser { id, tenant, .. } = actor else {
        panic!("the signed-in user, got {actor:?}");
    };
    assert_eq!((*id, tenant.as_deref()), (uid, Some(env.slug.as_str())));
    let hooks = CTX_HOOK_ACTORS.lock().unwrap().clone();
    assert!(
        !hooks.is_empty() && hooks.iter().all(|a| a == actor),
        "{hooks:?}"
    );
    assert_eq!(org.as_deref(), Some(env.slug.as_str()));
    let notes: Vec<String> = TaCtx::objects()
        .order_by(&[("id", false)])
        .fetch(&env.tenant)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.note)
        .collect();
    assert_eq!(
        notes,
        ["done", "new", "done"],
        "written in the tenant's transaction"
    );
}

/// `server::Builder::admin_read_only` reaches the tenant admin: a create
/// on a read-only table is refused there, and works without the call.
#[tokio::test]
async fn a_read_only_table_refuses_writes_in_the_tenant_admin() {
    let env = boot().await;
    let mut org = Org::objects()
        .filter("slug", env.slug.as_str())
        .fetch(&env.registry)
        .await
        .unwrap()
        .remove(0);
    org.host_pattern = None;
    org.path_prefix = Some("/acme".into());
    org.save(&env.registry).await.expect("prefix org");
    rustango::tenancy::invalidate_org_cache();
    let mut user = rustango::testkit::user();
    user.username = "ro-boss".into();
    user.is_superuser = true;
    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("ro-password-123")).unwrap();
    user.insert(&env.tenant).await.expect("seed user");
    let create = |read_only: bool| {
        let reg_url = env.reg_url.clone();
        async move {
            let registry = rustango::sql::SqlitePool::connect(&reg_url).await.unwrap();
            let b = rustango::server::Builder::from_pool(registry, reg_url, "apex.test")
                .routes(RouteConfig::legacy());
            let b = if read_only {
                b.admin_read_only(["rustango_users"])
            } else {
                b
            };
            let app = b.into_router().await.expect("router");
            let form = format!(
                "username=ro-boss&password={pw_ro_password_123}&_csrf=t",
                pw_ro_password_123 = secrets::password("ro-password-123")
            )
            .to_owned();
            let signed = apex_request(&app, "POST", "/acme/__login", "", form).await;
            let session = signed.headers()["set-cookie"].to_str().unwrap();
            let session = session.split(';').next().unwrap().to_owned();
            let body = format!("username={}&_csrf=t", unique("new"));
            apex_request(&app, "POST", "/acme/__admin/rustango_users", &session, body)
                .await
                .status()
        }
    };
    assert_eq!(create(true).await, StatusCode::FORBIDDEN);
    assert_ne!(create(false).await, StatusCode::FORBIDDEN);
}
