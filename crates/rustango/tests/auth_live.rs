#![cfg(all(feature = "tenancy", feature = "postgres"))]
//! Live tests for the 2-domain auth model.
//!
//! Reads `DATABASE_URL`. Skips silently when unset.

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::atomic::{AtomicU64, Ordering};

use rustango::auth::passwords as password;
use rustango::core::tenant::Org;
use rustango::core::tenant::TenantSlug;
use rustango::core::Column as _;
use rustango::migrate as rmig;
use rustango::tenancy::{authenticate_operator, authenticate_user, manage, TenantPools};

use tokio::sync::Mutex;

/// Suite-wide lock. Every test in this file `rmig::drop_all` + `apply_all`
/// against the shared `DATABASE_URL` pool; under cargo's default parallel
/// harness two tests race on PG's `pg_type_typname_nsp_index` /
/// `pg_class_relname_nsp_index` system-catalog uniques when both try to
/// CREATE/DROP the same table at once.
fn live_lock() -> &'static Mutex<()> {
    use std::sync::OnceLock;
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

/// Build `rustango_users` inside a per-tenant Postgres schema from
/// `User::SCHEMA` (no hand-written DDL to drift). The schema-mode
/// tenancy tests need the table under `"{schema}"."rustango_users"`.
async fn create_users_in_schema(pool: &rustango::sql::PgPool, schema: &str) {
    rustango::testkit::create_tables_in_schema(
        &rustango::sql::Pool::Postgres(pool.clone()),
        schema,
        &[<rustango::auth::User as rustango::core::Model>::SCHEMA],
    )
    .await
    .expect("create rustango_users in schema");
}

async fn lookup_org(pool: &rustango::sql::PgPool, slug: &str) -> Org {
    let mut rows: Vec<Org> = Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .fetch_on(pool)
        .await
        .unwrap();
    rows.pop().expect("org should exist")
}

static UNIQ: AtomicU64 = AtomicU64::new(0);

/// Joined with hyphens, not underscores, because some of these names
/// become tenant slugs — and a slug is a hostname label, where `_` is
/// illegal. Usernames tolerate either, so one rule serves both.
fn unique(prefix: &str) -> String {
    let n = UNIQ.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    format!("{prefix}-{pid}-{n}")
}

async fn pool() -> Option<rustango::sql::PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    Some(rustango::sql::PgPool::connect(&url).await.unwrap())
}

async fn run(
    pools: &TenantPools<rustango::sql::sqlx::Postgres>,
    url: &str,
    parts: &[&str],
) -> Result<(), rustango::tenancy::TenancyError> {
    let mut buf: Vec<u8> = Vec::new();
    let dir = std::env::temp_dir().join("rustango_auth_dir");
    let _ = std::fs::create_dir_all(&dir);
    manage::run_with_writer(
        pools,
        url,
        &dir,
        rustango::testkit::routed_args(parts),
        &mut buf,
    )
    .await
}

async fn drop_schema(pool: &rustango::sql::PgPool, name: &str) {
    let sql = format!(r#"DROP SCHEMA IF EXISTS "{name}" CASCADE"#);
    rustango::testkit::sql::query(&sql)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn create_operator_and_authenticate_round_trip() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::new(pool.clone());
    let username = unique("admin");
    run(
        &pools,
        &url,
        &[
            "create-operator",
            &username,
            "--skip-validation",
            "--password",
            &secrets::password("hunter2"),
        ],
    )
    .await
    .unwrap();

    // Right password authenticates.
    let op = authenticate_operator(
        &pool.clone().into(),
        &username,
        &secrets::password("hunter2"),
    )
    .await
    .unwrap();
    assert!(op.is_some(), "right password should authenticate");
    assert_eq!(op.unwrap().username, username);

    // Wrong password rejects.
    let op = authenticate_operator(&pool.clone().into(), &username, &secrets::password("wrong"))
        .await
        .unwrap();
    assert!(op.is_none(), "wrong password should reject");

    // Unknown username rejects.
    let op = authenticate_operator(
        &pool.clone().into(),
        "nobody",
        &secrets::password("hunter2"),
    )
    .await
    .unwrap();
    assert!(op.is_none(), "unknown user should reject");

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn create_operator_rejects_duplicate_username() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::new(pool.clone());
    let username = unique("dup");
    run(
        &pools,
        &url,
        &[
            "create-operator",
            &username,
            "--skip-validation",
            "--password",
            "x",
        ],
    )
    .await
    .unwrap();

    let err = run(
        &pools,
        &url,
        &[
            "create-operator",
            &username,
            "--skip-validation",
            "--password",
            "x",
        ],
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains("already exists"));

    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn create_user_in_schema_mode_tenant_authenticates_against_that_schema() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    // Provision a schema-mode tenant. We need the rustango_users
    // table in that schema — create it manually since slice 6 doesn't
    // ship a bootstrap migration. (v0.6 will package one with the
    // crate.)
    let slug = unique("acme");
    drop_schema(&pool, &slug).await;

    let pools = TenantPools::new(pool.clone());
    run(
        &pools,
        &url,
        &[
            "create-tenant",
            &slug,
            "--mode",
            "schema",
            "--schema-name",
            &slug,
            "--no-migrate",
        ],
    )
    .await
    .unwrap();
    // After: create-tenant refuses a schema that exists (#2394).
    create_users_in_schema(&pool, &slug).await;

    // Create a per-tenant user.
    let user = unique("alice");
    run(
        &pools,
        &url,
        &[
            "create-user",
            &slug,
            &user,
            "--skip-validation",
            "--password",
            &secrets::password("hunter2"),
            "--superuser",
        ],
    )
    .await
    .unwrap();

    // Authenticate on the tenant's schema-scoped pool.
    let org = lookup_org(pools.registry().as_postgres().unwrap(), &slug).await;
    let scoped = pools.scoped_pool(&org).await.unwrap();
    let tenant = TenantSlug::of(&org).unwrap();
    let auth = rustango::testkit::password_verified(
        authenticate_user(&scoped, &tenant, &user, &secrets::password("hunter2"))
            .await
            .unwrap(),
    );
    assert!(auth.is_some(), "right password should authenticate");
    let u = auth.unwrap();
    assert_eq!(u.username, user);
    assert!(u.is_superuser);

    // Wrong password rejects.
    let auth = authenticate_user(&scoped, &tenant, &user, &secrets::password("wrong"))
        .await
        .unwrap();
    assert!(auth.is_none());

    // The session cut-offs come back, so a login's `iat` can land after them (#1855).
    let at = chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp() + 60, 0).unwrap();
    {
        use rustango::sql::UpdaterPool as _;
        rustango::auth::User::objects()
            .filter("username", user.clone())
            .update()
            .set("sessions_revoked_at", at)
            .set("password_changed_at", at)
            .execute(&scoped)
            .await
            .unwrap();
    }
    let u = rustango::testkit::password_verified(
        authenticate_user(&scoped, &tenant, &user, &secrets::password("hunter2"))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(u.sessions_revoked_at, Some(at));
    assert_eq!(u.password_changed_at, Some(at));

    drop_schema(&pool, &slug).await;
    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn hard_wall_operator_credential_does_not_authenticate_against_tenant() {
    // Create an operator in the registry. Try to authenticate them
    // as a tenant user — must fail because the username doesn't
    // exist in the tenant's rustango_users.
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let slug = unique("acme-hw");
    drop_schema(&pool, &slug).await;

    let pools = TenantPools::new(pool.clone());
    let op_user = unique("operator_only");
    run(
        &pools,
        &url,
        &[
            "create-operator",
            &op_user,
            "--skip-validation",
            "--password",
            "secret",
        ],
    )
    .await
    .unwrap();

    run(
        &pools,
        &url,
        &[
            "create-tenant",
            &slug,
            "--mode",
            "schema",
            "--schema-name",
            &slug,
            "--no-migrate",
        ],
    )
    .await
    .unwrap();
    // After: create-tenant refuses a schema that exists (#2394).
    create_users_in_schema(&pool, &slug).await;

    let org = lookup_org(pools.registry().as_postgres().unwrap(), &slug).await;
    let scoped = pools.scoped_pool(&org).await.unwrap();
    // Operator's exact username + password — should NOT authenticate
    // as a tenant user (the hard wall).
    let tenant = TenantSlug::of(&org).unwrap();
    let auth = authenticate_user(&scoped, &tenant, &op_user, &secrets::password("secret"))
        .await
        .unwrap();
    assert!(
        auth.is_none(),
        "operator credentials must not authenticate against a tenant"
    );

    drop_schema(&pool, &slug).await;
    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn hard_wall_tenant_user_credential_does_not_authenticate_as_operator() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    rmig::drop_all(&pool.clone().into()).await.unwrap();
    rmig::apply_all(&pool.clone().into()).await.unwrap();

    let slug = unique("acme-hw2");
    drop_schema(&pool, &slug).await;

    let pools = TenantPools::new(pool.clone());
    run(
        &pools,
        &url,
        &[
            "create-tenant",
            &slug,
            "--mode",
            "schema",
            "--schema-name",
            &slug,
            "--no-migrate",
        ],
    )
    .await
    .unwrap();
    // After: create-tenant refuses a schema that exists (#2394).
    create_users_in_schema(&pool, &slug).await;
    let user = unique("tenant_super");
    run(
        &pools,
        &url,
        &[
            "create-user",
            &slug,
            &user,
            "--password",
            &secrets::password("Top-secret-pw-1"),
            "--superuser",
        ],
    )
    .await
    .unwrap();

    // The tenant user (even superuser) must NOT authenticate as an
    // operator — the username doesn't exist in rustango_operators.
    let op = authenticate_operator(
        &pool.clone().into(),
        &user,
        &secrets::password("Top-secret-pw-1"),
    )
    .await
    .unwrap();
    assert!(
        op.is_none(),
        "tenant user (even superuser) must not authenticate as operator"
    );

    drop_schema(&pool, &slug).await;
    rmig::drop_all(&pool.clone().into()).await.unwrap();
}

#[test]
fn password_helpers_match_in_test_only() {
    let h = password::hash(&secrets::password("hunter2")).unwrap();
    assert!(password::verify(&secrets::password("hunter2"), &h).unwrap());
    assert!(!password::verify(&secrets::password("wrong"), &h).unwrap());
}
