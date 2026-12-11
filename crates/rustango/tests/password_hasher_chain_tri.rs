//! With a configured hasher chain, a user with a bcrypt hash signs in
//! through every built-in login and leaves with an argon2id hash, on
//! every backend.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "testkit"))]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, request::Parts, Request};
use axum::Router;
use rustango::admin::AdminUser;
use rustango::auth::password_hashers::{
    Argon2idHasher, HasherError, PasswordHasher, PasswordHasherChain,
};
use rustango::auth::user::User;
use rustango::core::tenant::TenantSlug;
use rustango::sql::{sqlx, FetcherPool as _, Pool};
use rustango::tenancy::auth_backends::{AuthBackend, ModelBackend};
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::{
    admin::TenantAdminBuilder, authenticate_operator, authenticate_user, routes::RouteConfig,
    ChainResolver, Operator, SubdomainResolver, TenantDb, TenantPools,
};
use rustango::tri_dialect_test;
use tower::ServiceExt;

const PASS: &str = "laravel-pass-123";

static UNIQ: AtomicU64 = AtomicU64::new(0);

/// Hostname-safe: some of these become tenant slugs.
fn unique(prefix: &str) -> String {
    format!(
        "{prefix}{}x{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::SeqCst)
    )
}

/// The `$2a$`/`$2b$`/`$2y$` bcrypt an app would bring from Laravel.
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

/// A Laravel-style `$2y$` hash of [`PASS`].
fn bcrypt_hash() -> String {
    bcrypt::hash_with_result(PASS, 4)
        .unwrap()
        .format_for_version(bcrypt::Version::TwoY)
}

fn is_argon2id(hash: &str) -> bool {
    hash.starts_with("$argon2id$") && !rustango::auth::passwords::needs_rehash(hash)
}

async fn setup(pool: &Pool) {
    std::env::set_var("RUSTANGO_SECRET_KEY", "password-hasher-chain-tri-key");
    // Process-wide; every scenario wants the same chain.
    rustango::auth::password_hashers::configure_password_hashers(
        PasswordHasherChain::new()
            .with(Box::new(Argon2idHasher))
            .with(Box::new(Bcrypt)),
    );
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(pool)
        .await
        .expect("totp table");
}

async fn seed_user(pool: &Pool, hash: String) -> User {
    let mut u = rustango::testkit::user();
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
async fn post(app: &Router, uri: &str, host: &str, body: String) -> axum::response::Response {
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

fn sets_cookie(res: &axum::response::Response, name: &str) -> bool {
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
    let verified = authenticate_user(pool, &user.username, PASS)
        .await
        .unwrap()
        .expect("bcrypt password signs in");
    assert_eq!(user_hash(pool, &user).await, bcrypt);
    let done = verified.complete(pool).await;
    let stored = user_hash(pool, &user).await;
    assert_eq!(done.password_hash, stored);
    assert!(is_argon2id(&stored), "{stored}");
    assert!(authenticate_user(pool, &user.username, PASS)
        .await
        .unwrap()
        .is_some());
}

async fn a_wrong_password_leaves_the_bcrypt_hash(pool: &Pool) {
    let bcrypt = bcrypt_hash();
    let user = seed_user(pool, bcrypt.clone()).await;
    let got = authenticate_user(pool, &user.username, "wrong-pass-123")
        .await
        .unwrap();
    assert!(got.is_none());
    assert_eq!(user_hash(pool, &user).await, bcrypt);
}

async fn an_operator_login_moves_bcrypt_to_argon2id(pool: &Pool) {
    let mut op = Operator::new(unique("op"), bcrypt_hash());
    op.insert(pool).await.expect("seed operator");
    let verified = authenticate_operator(pool, &op.username, PASS)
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
    let mut admin = rustango::testkit::admin_user();
    admin.username = unique("adm");
    admin.password_hash = bcrypt_hash();
    admin.insert(pool).await.expect("seed admin");
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .with_session_auth(SessionSecret::from_bytes(vec![7u8; 32]))
        .build();
    let form = format!("username={}&password={PASS}&_csrf=t", admin.username);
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
    use base64::Engine as _;
    let user = seed_user(pool, bcrypt_hash()).await;
    let n = UNIQ.fetch_add(1, Ordering::SeqCst);
    let addr: std::net::SocketAddr = format!("10.63.{}.{}:1", (n >> 8) & 255, n & 255)
        .parse()
        .unwrap();
    let creds =
        base64::engine::general_purpose::STANDARD.encode(format!("{}:{PASS}", user.username));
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

/// The tenant admin's own `/login`, over a database-mode tenant.
async fn the_tenant_admin_login_moves_bcrypt_to_argon2id(pool: &Pool) {
    // Holds the SQLite tenant file for the whole test.
    #[cfg(feature = "sqlite")]
    let dir = tempfile::tempdir().unwrap();
    let (url, kind) = match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => (
            rustango::testkit::matrix::Backend::Postgres.url().unwrap(),
            "postgres",
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => (
            rustango::testkit::matrix::Backend::MySql.url().unwrap(),
            "mysql",
        ),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => (
            format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display()),
            "sqlite",
        ),
        #[allow(unreachable_patterns)]
        _ => unreachable!("unknown backend"),
    };
    let db = Pool::connect(&url).await.unwrap();
    setup(&db).await;
    let slug = unique("t");
    let host = format!("{slug}.app.test");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.clone();
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = kind.parse().unwrap();
        o.database_url = Some(url.clone());
        o.host_pattern = Some(host.clone());
    });
    org.insert(&db).await.expect("seed org");
    let secret = SessionSecret::from_bytes(b"tenant-admin-session-secret-32b!".to_vec());
    let admin = match &db {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => {
            tenant_admin(TenantPools::<sqlx::Postgres>::new(p.clone()), &url, &secret)
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => tenant_admin(TenantPools::<sqlx::MySql>::new(p.clone()), &url, &secret),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => tenant_admin(TenantPools::<sqlx::Sqlite>::new(p.clone()), &url, &secret),
        #[allow(unreachable_patterns)]
        _ => unreachable!("unknown backend"),
    };

    let mut user = rustango::testkit::user();
    user.username = unique("u");
    user.is_superuser = true;
    user.password_hash = bcrypt_hash();
    user.insert(&db).await.expect("seed user");
    let form = format!("username={}&password={PASS}&_csrf=t", user.username);
    let res = post(&admin, "/__login", &host, form).await;
    assert!(
        sets_cookie(&res, rustango::tenancy::tenant_console::COOKIE_NAME),
        "{}",
        res.status()
    );
    let stored = user_hash(&db, &user).await;
    assert!(is_argon2id(&stored), "{stored}");
}

fn tenant_admin<DB: TenantDb>(pools: TenantPools<DB>, url: &str, secret: &SessionSecret) -> Router {
    TenantAdminBuilder::new(
        Arc::new(pools),
        url,
        ChainResolver::new().push(SubdomainResolver::new("app.test")),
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
        an_operator_login_moves_bcrypt_to_argon2id,
        the_admin_login_moves_bcrypt_to_argon2id,
        basic_auth_accepts_bcrypt,
        the_tenant_admin_login_moves_bcrypt_to_argon2id,
    ],
}

/// Schema mode: the upgrade lands in the tenant's own schema.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_schema_mode_tenant_login_moves_bcrypt_to_argon2id() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("skipping: no Postgres");
        return;
    };
    setup(&pool).await;
    let pg = pool.as_postgres().unwrap().clone();
    let schema = unique("s");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = schema.clone();
        o.storage_mode = rustango::core::tenant::StorageMode::Schema;
        o.schema_name = Some(schema.clone());
    });
    org.insert(&pool).await.expect("seed org");
    // Every tenant table, as `migrate-tenants` makes them: the strict path
    // refuses a schema whose missing tables `public` would serve.
    let pools = TenantPools::new(pg.clone());
    let url = rustango::testkit::matrix::Backend::Postgres.url().unwrap();
    rustango::testkit::migrate_schema_tenant(&pools, &org, &url)
        .await
        .expect("migrate tenant");
    let scoped = pools.scoped_pool(&org).await.unwrap();
    let user = seed_user(&scoped, bcrypt_hash()).await;

    let verified = authenticate_user(&scoped, &user.username, PASS)
        .await
        .unwrap()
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
