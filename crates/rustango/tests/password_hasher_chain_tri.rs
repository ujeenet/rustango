//! With a configured hasher chain, a user with a bcrypt hash signs in
//! through every built-in login and leaves with an argon2id hash, on
//! every backend.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "testkit"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use axum::response::Response;
#[cfg(feature = "totp")]
use rustango::admin::totp_store;
use rustango::auth::passwords;
#[cfg(feature = "postgres")]
use rustango::testkit::matrix::Backend;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, request::Parts, Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use rustango::admin::AdminUser;
use rustango::auth::password_hashers::{
    Argon2idHasher, HasherError, PasswordHasher, PasswordHasherChain,
};
use rustango::auth::user::User;
use rustango::core::tenant::TenantSlug;

fn slug() -> TenantSlug {
    TenantSlug::new(1, "hasher-chain")
}

use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::auth_backends::{AuthBackend, ModelBackend};
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::{
    admin::TenantAdminBuilder, authenticate_operator, authenticate_user, routes::RouteConfig,
    ChainResolver, Operator, SubdomainResolver, TenantDb, TenantPools,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{testkit, tri_dialect_test};
use tower::ServiceExt;

static UNIQ: AtomicU64 = AtomicU64::new(0);

/// Hostname-safe: some of these become tenant slugs.
fn unique(prefix: &str) -> String {
    format!(
        "{prefix}{}x{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::SeqCst)
    )
}

/// The `$2a$`/`$2b$`/`$2y$` bcrypt an app may bring from another stack.
struct Bcrypt;

impl PasswordHasher for Bcrypt {
    fn algorithm(&self) -> &'static str {
        "bcrypt"
    }
    fn hash(&self, password: &str) -> Result<String, HasherError> {
        bcrypt::hash(password, 4).map_err(|e| HasherError::Hash(e.to_string()))
    }
    fn verify(&self, password: &str, stored: &str) -> Result<bool, HasherError> {
        bcrypt::verify(password, stored).map_err(|e| HasherError::Malformed(e.to_string()))
    }
    fn identify(&self, stored: &str) -> bool {
        ["$2a$", "$2b$", "$2y$"]
            .iter()
            .any(|m| stored.starts_with(m))
    }
}

/// A `$2y$` hash of [`&secrets::password("laravel-pass-123")`].
fn bcrypt_hash() -> String {
    bcrypt::hash_with_result(&secrets::password("laravel-pass-123"), 4)
        .unwrap()
        .format_for_version(bcrypt::Version::TwoY)
}

fn is_argon2id(hash: &str) -> bool {
    hash.starts_with("$argon2id$") && !passwords::needs_rehash(hash)
}

/// Process-wide; every scenario wants the same chain.
fn configure() {
    std::env::set_var("RUSTANGO_SECRET_KEY", "password-hasher-chain-tri-key");
    rustango::auth::password_hashers::configure_password_hashers(
        PasswordHasherChain::new()
            .with(Box::new(Argon2idHasher))
            .with(Box::new(Bcrypt)),
    );
}

async fn setup(pool: &Pool) {
    configure();
    // Shared with other suites: create what is missing, never drop.
    testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    #[cfg(feature = "totp")]
    totp_store::ensure_table(pool).await.expect("totp table");
}

async fn seed_user(pool: &Pool, hash: String) -> User {
    let mut u = testkit::user();
    u.username = unique("u");
    u.password_hash = hash;
    u.insert(pool).await.expect("seed user");
    u
}

async fn user_hash(pool: &Pool, user: &User) -> String {
    User::objects()
        .filter("id", user.id.get().copied().unwrap())
        .fetch(pool)
        .await
        .unwrap()
        .remove(0)
        .password_hash
}

/// A form request with the double-submit CSRF pair set.
async fn post(app: &Router, uri: &str, host: &str, body: String) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::HOST, host)
                .header(header::COOKIE, "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

fn sets_cookie(res: &Response, name: &str) -> bool {
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.starts_with(&format!("{name}=")))
}

/// The tenant login: the password alone stores nothing, `complete` stores argon2id.
async fn a_tenant_login_moves_bcrypt_to_argon2id(pool: &Pool) {
    let bcrypt = bcrypt_hash();
    let user = seed_user(pool, bcrypt.clone()).await;
    let verified = testkit::password_verified(
        authenticate_user(
            pool,
            &slug(),
            &user.username,
            &secrets::password("laravel-pass-123"),
        )
        .await
        .unwrap(),
    )
    .expect("bcrypt password signs in");
    assert_eq!(user_hash(pool, &user).await, bcrypt);
    let done = verified.complete(pool).await;
    let stored = user_hash(pool, &user).await;
    assert_eq!(done.password_hash, stored);
    assert!(is_argon2id(&stored), "{stored}");
    assert!(authenticate_user(
        pool,
        &slug(),
        &user.username,
        &secrets::password("laravel-pass-123")
    )
    .await
    .unwrap()
    .is_some());
}

/// Two sign-ins at once with an old hash: both sessions fit the one new hash.
/// A password changed in between fits neither.
async fn two_logins_at_once_both_fit_the_new_hash(pool: &Pool) {
    let password = secrets::password("laravel-pass-123");
    let user = seed_user(pool, bcrypt_hash()).await;
    let login = || async {
        let found = authenticate_user(pool, &slug(), &user.username, &password).await;
        testkit::password_verified(found.unwrap()).expect("signs in")
    };
    let (first, second) = (login().await, login().await);
    let first = first.complete(pool).await.password_hash;
    assert_eq!(second.complete(pool).await.password_hash, first);
    assert_eq!(user_hash(pool, &user).await, first);

    let mut op = Operator::new(unique("op"), bcrypt_hash());
    op.insert(pool).await.expect("seed operator");
    let login = || async {
        let found = authenticate_operator(pool, &op.username, &password).await;
        found.unwrap().expect("signs in")
    };
    let (first, second) = (login().await, login().await);
    let first = first.complete(pool).await.password_hash;
    assert_eq!(second.complete(pool).await.password_hash, first);

    let old = bcrypt_hash();
    let mut user = seed_user(pool, old.clone()).await;
    let found = authenticate_user(pool, &slug(), &user.username, &password).await;
    let late = testkit::password_verified(found.unwrap()).expect("signs in");
    user.password_hash = passwords::hash(&secrets::password("another-pass-456")).unwrap();
    user.save(pool).await.expect("change the password");
    let late = late.complete(pool).await.password_hash;
    assert_eq!(late, old, "a session for the changed password");
    assert_eq!(user_hash(pool, &user).await, user.password_hash);
}

async fn a_wrong_password_leaves_the_bcrypt_hash(pool: &Pool) {
    let bcrypt = bcrypt_hash();
    let user = seed_user(pool, bcrypt.clone()).await;
    let got = authenticate_user(
        pool,
        &slug(),
        &user.username,
        &secrets::password("wrong-pass-123"),
    )
    .await
    .unwrap();
    assert!(got.is_none());
    assert_eq!(user_hash(pool, &user).await, bcrypt);
}

async fn an_operator_login_moves_bcrypt_to_argon2id(pool: &Pool) {
    let mut op = Operator::new(unique("op"), bcrypt_hash());
    op.insert(pool).await.expect("seed operator");
    let verified =
        authenticate_operator(pool, &op.username, &secrets::password("laravel-pass-123"))
            .await
            .unwrap()
            .expect("bcrypt password signs in");
    let done = verified.complete(pool).await;
    let stored = Operator::objects()
        .filter("id", op.id.get().copied().unwrap())
        .fetch(pool)
        .await
        .unwrap()
        .remove(0)
        .password_hash;
    assert_eq!(done.password_hash, stored);
    assert!(is_argon2id(&stored), "{stored}");
}

async fn the_admin_login_moves_bcrypt_to_argon2id(pool: &Pool) {
    let mut admin = testkit::admin_user();
    admin.username = unique("adm");
    admin.password_hash = bcrypt_hash();
    admin.insert(pool).await.expect("seed admin");
    let app = bare_admin(pool);
    let form = format!(
        "username={}&password={pw_laravel_pass_123}&_csrf=t",
        admin.username,
        pw_laravel_pass_123 = secrets::password("laravel-pass-123")
    );
    let res = post(&app, "/login", "admin.test", form).await;
    assert!(
        sets_cookie(&res, "rustango_admin_session"),
        "{}",
        res.status()
    );
    let stored = AdminUser::objects()
        .filter("id", admin.id.get().copied().unwrap())
        .fetch(pool)
        .await
        .unwrap()
        .remove(0)
        .password_hash;
    assert!(is_argon2id(&stored), "{stored}");
}

/// HTTP Basic accepts the old hash; like a weak argon2id one, it is not rewritten here.
async fn basic_auth_accepts_bcrypt(pool: &Pool) {
    let user = seed_user(pool, bcrypt_hash()).await;
    let n = UNIQ.fetch_add(1, Ordering::SeqCst);
    let addr: std::net::SocketAddr = format!("10.63.{}.{}:1", (n >> 8) & 255, n & 255)
        .parse()
        .unwrap();
    let creds = base64::engine::general_purpose::STANDARD.encode(format!(
        "{}:{pw_laravel_pass_123}",
        user.username,
        pw_laravel_pass_123 = secrets::password("laravel-pass-123")
    ));
    let parts: Parts = Request::builder()
        .header(header::AUTHORIZATION, format!("Basic {creds}"))
        .extension(TenantSlug::new(1, "hasher-chain"))
        .extension(axum::extract::ConnectInfo(addr))
        .body(())
        .unwrap()
        .into_parts()
        .0;
    let got = ModelBackend.authenticate(&parts, pool).await.unwrap();
    assert_eq!(got.map(|u| u.username().to_owned()), Some(user.username));
}

/// The tenant admin's own `/login`: the upgrade lands in that tenant only.
async fn the_tenant_admin_login_moves_bcrypt_to_argon2id<DB: TenantDb>(tt: &TwoTenants<DB>) {
    configure();
    let (a, b) = (
        tt.pool(Side::A).await.unwrap(),
        tt.pool(Side::B).await.unwrap(),
    );
    // DDL through the DDL pool: a schema tenant's own role cannot create tables.
    #[cfg(feature = "totp")]
    for side in [Side::A, Side::B] {
        let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
        totp_store::ensure_table(&ddl).await.expect("totp table");
    }
    let secret = SessionSecret::from_bytes(b"tenant-admin-session-secret-32b!".to_vec());
    let admin = tenant_admin(tt.pools().clone(), tt.registry_url(), &secret);

    let mut user = testkit::user();
    user.username = unique("u");
    user.is_superuser = true;
    user.password_hash = bcrypt_hash();
    user.insert(&a).await.expect("seed user");
    // The same name and hash on B, which nobody signs in to.
    let mut twin = user.clone();
    twin.id = rustango::sql::Auto::Unset;
    twin.insert(&b).await.expect("seed twin");
    let form = format!(
        "username={}&password={pw_laravel_pass_123}&_csrf=t",
        user.username,
        pw_laravel_pass_123 = secrets::password("laravel-pass-123")
    );
    let res = post(&admin, "/__login", tt.host(Side::A), form).await;
    assert!(
        sets_cookie(&res, rustango::tenancy::tenant_console::COOKIE_NAME),
        "{}",
        res.status()
    );
    let stored = user_hash(&a, &user).await;
    assert!(is_argon2id(&stored), "{stored}");
    let untouched = user_hash(&b, &twin).await;
    assert!(
        !is_argon2id(&untouched),
        "tenant B's hash moved: {untouched}"
    );
}

/// What a refused sign-in shows: status, where to, body. The signature of a
/// message and the form's token differ each time and are cut.
async fn shown(res: Response) -> (StatusCode, String, String) {
    let to = res.headers().get(header::LOCATION);
    let to = to.map_or("", |v| v.to_str().unwrap());
    let to = to
        .split("&flash_exp=")
        .next()
        .unwrap_or_default()
        .to_owned();
    let status = res.status();
    let body = axum::body::to_bytes(res.into_body(), 1 << 20).await;
    let body = String::from_utf8_lossy(&body.unwrap()).into_owned();
    let lines = body.lines().filter(|l| !l.contains("name=\"_csrf\""));
    let body = lines.collect::<Vec<_>>().join("\n");
    (status, to, body)
}

/// A stored hash no hasher reads answers like an unknown name, so it does not
/// show that the account exists.
async fn an_unreadable_hash_answers_like_an_unknown_user(pool: &Pool) {
    let password = secrets::password("laravel-pass-123");
    let user = seed_user(pool, "x".into()).await;
    let got = authenticate_user(pool, &slug(), &user.username, &password).await;
    assert!(got.expect("no error for the caller to show").is_none());
    let mut op = Operator::new(unique("op"), "x");
    op.insert(pool).await.expect("seed operator");
    let got = authenticate_operator(pool, &op.username, &password).await;
    assert!(got.expect("no error for the caller to show").is_none());

    let mut admin = testkit::admin_user();
    admin.username = unique("adm");
    admin.password_hash = "x".into();
    admin.insert(pool).await.expect("seed admin");
    let app = bare_admin(pool);
    let mut answers = Vec::new();
    let unknown = unique("adm");
    for name in [&admin.username, &unknown] {
        let form = format!("username={name}&password={password}&_csrf=t");
        let res = post(&app, "/login", "admin.test", form).await;
        let (status, to, body) = shown(res).await;
        answers.push((status, to, body.replace(name.as_str(), "NAME")));
    }
    assert_eq!(answers[0], answers[1]);
}

/// The same on the tenant admin's form and its JWT login.
async fn a_tenant_door_hides_an_unreadable_hash<DB: TenantDb>(tt: &TwoTenants<DB>) {
    configure();
    let a = tt.pool(Side::A).await.unwrap();
    let secret = SessionSecret::from_bytes(b"tenant-admin-session-secret-32b!".to_vec());
    let admin = tenant_admin(tt.pools().clone(), tt.registry_url(), &secret);
    let user = seed_user(&a, "x".into()).await;
    let mut answers = Vec::new();
    let unknown = unique("u");
    for name in [&user.username, &unknown] {
        let password = secrets::password("laravel-pass-123");
        let form = format!("username={name}&password={password}&_csrf=t");
        let res = post(&admin, "/__login", tt.host(Side::A), form).await;
        answers.push(shown(res).await);
    }
    assert_eq!(answers[0].0, StatusCode::SEE_OTHER);
    assert_eq!(answers[0], answers[1]);
}

/// A change-password form reads the current password with the same chain as
/// the sign-in: an old hash is no wrong password.
async fn change_password_accepts_a_bcrypt_hash(pool: &Pool) {
    let mut admin = testkit::admin_user();
    admin.username = unique("adm");
    admin.password_hash = bcrypt_hash();
    admin.insert(pool).await.expect("seed admin");
    let args = [
        "change-password".into(),
        admin.username.clone(),
        "--current".into(),
        secrets::password("laravel-pass-123"),
        "--password".into(),
        secrets::password("another-pass-456"),
    ];
    let (dir, mut out) = (std::path::Path::new("./migrations"), Vec::new());
    rustango::manage::migrate::run_with_writer(pool, dir, args, &mut out)
        .await
        .expect("the right password was refused");
}

/// The session and the page name an admin as stored, not as typed. Only a
/// case-insensitive database lets the other spelling in.
async fn an_admin_session_carries_the_stored_name(pool: &Pool) {
    let mut admin = testkit::admin_user();
    admin.username = unique("adm");
    admin.password_hash = bcrypt_hash();
    admin.insert(pool).await.expect("seed admin");
    let app = bare_admin(pool);
    let form = format!(
        "username={}&password={}&_csrf=t",
        admin.username.to_uppercase(),
        secrets::password("laravel-pass-123")
    );
    let res = post(&app, "/login", "admin.test", form).await;
    let cookie = res.headers().get_all(header::SET_COOKIE).iter();
    let cookie = cookie
        .filter_map(|v| v.to_str().ok()?.strip_prefix("rustango_admin_session="))
        .next();
    let Some(cookie) = cookie else {
        assert_ne!(pool.dialect().name(), "mysql", "{}", res.status());
        return;
    };
    let body = cookie.split('.').next().unwrap();
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body);
    let json = String::from_utf8(json.unwrap()).unwrap();
    assert!(json.contains(&admin.username), "{json}");
}

fn bare_admin(pool: &Pool) -> Router {
    rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .with_session_auth(SessionSecret::from_bytes(vec![7u8; 32]))
        .build()
}

fn tenant_admin<DB: TenantDb>(
    pools: Arc<TenantPools<DB>>,
    url: &str,
    secret: &SessionSecret,
) -> Router {
    TenantAdminBuilder::new(
        pools,
        url,
        ChainResolver::new().push(SubdomainResolver::new("localhost")),
    )
    .routes(RouteConfig::legacy())
    .with_session(secret.clone())
    .build()
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_tenant_login_moves_bcrypt_to_argon2id,
        a_wrong_password_leaves_the_bcrypt_hash,
        two_logins_at_once_both_fit_the_new_hash,
        an_operator_login_moves_bcrypt_to_argon2id,
        the_admin_login_moves_bcrypt_to_argon2id,
        basic_auth_accepts_bcrypt,
        an_unreadable_hash_answers_like_an_unknown_user,
        change_password_accepts_a_bcrypt_hash,
        an_admin_session_carries_the_stored_name,
    ],
}

rustango::two_tenants_test! {
    scenarios: [
        the_tenant_admin_login_moves_bcrypt_to_argon2id,
        a_tenant_door_hides_an_unreadable_hash,
    ],
}

/// Schema mode: the upgrade lands in the tenant's own schema.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_schema_mode_tenant_login_moves_bcrypt_to_argon2id() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = Backend::Postgres.pool().await else {
        eprintln!("skipping: no Postgres");
        return;
    };
    setup(&pool).await;
    let pg = pool.as_postgres().unwrap().clone();
    let schema = unique("s");
    let mut org = testkit::org_with(|o| {
        o.slug = schema.clone();
        o.storage_mode = rustango::core::tenant::StorageMode::Schema;
        o.schema_name = Some(schema.clone());
    });
    org.insert(&pool).await.expect("seed org");
    // Every tenant table, as `migrate-tenants` makes them: the strict path
    // refuses a schema whose missing tables `public` would serve.
    let pools = TenantPools::new(pg.clone());
    let url = Backend::Postgres.url().unwrap();
    testkit::migrate_schema_tenant(&pools, &org, &url)
        .await
        .expect("migrate tenant");
    let scoped = pools.scoped_pool(&org).await.unwrap();
    let user = seed_user(&scoped, bcrypt_hash()).await;

    let verified = testkit::password_verified(
        authenticate_user(
            &scoped,
            &slug(),
            &user.username,
            &secrets::password("laravel-pass-123"),
        )
        .await
        .unwrap(),
    )
    .expect("bcrypt password signs in");
    let done = verified.complete(&scoped).await;
    let stored = user_hash(&scoped, &user).await;
    assert_eq!(done.password_hash, stored);
    assert!(is_argon2id(&stored), "{stored}");
    // The registry's own table, if any, has no such row.
    assert!(User::objects()
        .filter("username", user.username.clone())
        .fetch(&pool)
        .await
        .unwrap()
        .is_empty());

    rustango::testkit::sql::query(&format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#))
        .execute(&pg)
        .await
        .unwrap();
}
