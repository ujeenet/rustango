//! Database-mode pools logging in as a derived tenant login, on live PG and
//! MySQL: the previous secret's fallback, its expiry, and `NotEnsured`.

use super::*;
use crate::auth::signed_cookie::SessionSecret;
use crate::core::tenant::BackendKind;
use crate::sql::{raw_query_pool, Pool};
use crate::tenancy::logins::{
    Fleet, Grantor, LiveRun, LoginDeriver, LoginError, ProbeAt, RUN_SECRET,
};

fn secret(bytes: [u8; 32]) -> SessionSecret {
    SessionSecret::from_bytes(bytes.to_vec())
}

/// `slug` on `url`, a database tenant on `raw`'s backend.
fn org(slug: &str, raw: &Pool, url: &crate::tenancy::logins::TenantUrl) -> Org {
    let mut org = Org::new(slug);
    org.storage_mode = StorageMode::Database;
    org.backend_kind = BackendKind::of(raw);
    org.database_url = Some(url.expose().to_owned());
    org
}

fn pools<DB: TenantDb>(
    raw: &Pool,
    current: [u8; 32],
    previous: Option<[u8; 32]>,
) -> TenantPools<DB> {
    TenantPools::<DB>::with_registry(raw.clone())
        .login_secrets(LoginDeriver::new(secret(current), previous.map(secret)))
}

/// A migrated registry in the run's database: a derived login is held to
/// its `TenantDatabase` record, so the table must exist.
async fn registry(r: &LiveRun) -> Pool {
    let reg = Pool::connect(r.url.expose()).await.expect("registry");
    crate::testkit::migrate_framework(&reg)
        .await
        .expect("migrate registry");
    reg
}

async fn expiring<DB: TenantDb>(pools: &TenantPools<DB>, slug: &str) -> bool {
    pools.cache.read().await[slug].expires.is_some()
}

/// The login exists on the previous secret's password: pools log in with
/// it and expire; on the current one only they are refused, typed.
async fn the_previous_secret_logs_in_and_expires<DB: TenantDb>(var: &str, backend: &str) {
    let Some(r) = LiveRun::new(var, backend).await else {
        return;
    };
    let a = r.admin().await;
    a.ensure(
        &r.login,
        &r.plan,
        Grantor::Admin,
        ProbeAt::Url(&r.url),
        &Fleet::new(&r.plan, []),
    )
    .await
    .expect("ensure on the old secret");
    a.close().await;
    // No password in the URL: the pools fill in the derived one.
    let acme = org("acme", &r.raw, &r.url.with_userinfo(r.login.name(), None));
    let new = [1; 32];

    let reg = registry(&r).await;
    let rotating = pools::<DB>(&reg, new, Some(RUN_SECRET));
    let pool = rotating
        .scoped_pool(&acme)
        .await
        .expect("logs in on the previous secret");
    // COUNT(*) is BIGINT on both backends; Postgres reads `1` as INT4.
    let one: Vec<(i64,)> = raw_query_pool("SELECT COUNT(*)", Vec::new(), &pool)
        .await
        .unwrap();
    assert_eq!(one[0].0, 1);
    assert!(
        expiring(&rotating, "acme").await,
        "a pool on a rotating secret expires"
    );

    let current_only = pools::<DB>(&reg, new, None);
    let refused = current_only.scoped_pool(&acme).await;
    assert!(
        matches!(
            refused,
            Err(TenancyError::Login(LoginError::NotEnsured { .. }))
        ),
        "{refused:?}"
    );

    let settled = pools::<DB>(&reg, RUN_SECRET, None);
    settled
        .scoped_pool(&acme)
        .await
        .expect("logs in on the current secret");
    assert!(
        !expiring(&settled, "acme").await,
        "no rotation: the pool stays"
    );
    // The current secret is tried first, and the pool still expires while
    // a previous one is set.
    let first = pools::<DB>(&reg, RUN_SECRET, Some(new));
    first
        .scoped_pool(&acme)
        .await
        .expect("logs in on the current secret");
    assert!(expiring(&first, "acme").await);
    reg.close().await;
    r.raw.close().await;
}

/// Rotation step 1 (new secret, old one as `_PREVIOUS`, login still on the
/// old password): migrate and background work connect as the pools do.
async fn migrate_and_background_log_in_mid_rotation<DB: TenantDb>(var: &str, backend: &str) {
    let Some(r) = LiveRun::new(var, backend).await else {
        return;
    };
    let a = r.admin().await;
    a.ensure(
        &r.login,
        &r.plan,
        Grantor::Admin,
        ProbeAt::Url(&r.url),
        &Fleet::new(&r.plan, []),
    )
    .await
    .expect("ensure on the old secret");
    a.close().await;
    let acme = org("acme", &r.raw, &r.url.with_userinfo(r.login.name(), None));
    let count = |pool: crate::sql::Pool| async move {
        let one: Vec<(i64,)> = raw_query_pool("SELECT COUNT(*)", Vec::new(), &pool)
            .await
            .unwrap();
        assert_eq!(one[0].0, 1);
    };

    let reg = registry(&r).await;
    let rotating = pools::<DB>(&reg, [1; 32], Some(RUN_SECRET));
    let target = crate::tenancy::migrate_v2::target_as(&rotating, &acme, r.url.expose(), None)
        .await
        .expect("migrate target");
    let open = target
        .open()
        .await
        .expect("migrate logs in on the previous secret");
    count(open.pool.clone()).await;
    open.close().await;

    let background = rotating
        .background_pool(&acme)
        .await
        .expect("background pool");
    count(background.pool().clone()).await;
    background.close().await;

    let id = crate::tenancy::db_identity::DbIdentity::of_login(
        "acme",
        &rotating.pool_login(&acme).await.unwrap(),
    )
    .await;
    assert!(
        matches!(id, Ok(Some(_))),
        "decommission's identity probe: {id:?}"
    );

    // Without the previous secret, migrate is refused, typed.
    let current_only = pools::<DB>(&reg, [1; 32], None);
    let target = crate::tenancy::migrate_v2::target_as(&current_only, &acme, r.url.expose(), None)
        .await
        .expect("migrate target");
    let refused = target.open().await.map(drop);
    assert!(
        matches!(
            refused,
            Err(TenancyError::Login(LoginError::NotEnsured { .. }))
        ),
        "{refused:?}"
    );
    reg.close().await;
    r.raw.close().await;
}

/// A derived login no one made is refused with the fix, not a driver
/// error: named in the URL, or by a template naming no user. Needs password
/// auth (md5/scram): under PG `trust`/`peer` a missing role is 28000,
/// `LoginRefused`, and this test fails.
async fn a_missing_login_is_not_ensured<DB: TenantDb>(var: &str, backend: &str) {
    let Some(r) = LiveRun::new(var, backend).await else {
        return;
    };
    let reg = registry(&r).await;
    let p = pools::<DB>(&reg, [1; 32], None);
    let other = r.url.with_database(&r.other);
    let scope = crate::tenancy::logins::LoginScope::database(
        other.server().unwrap(),
        crate::sql::server::DbIdent::new(&r.other, r.raw.dialect().kind()).unwrap(),
    );
    let login = p
        .login_deriver()
        .unwrap()
        .login_for(&scope, crate::tenancy::logins::LoginGeneration::ZERO);
    let named = org("beta", &r.raw, &other.with_userinfo(login.name(), None));
    let refused = p.scoped_pool(&named).await;
    assert!(
        matches!(
            refused,
            Err(TenancyError::Login(LoginError::NotEnsured { .. }))
        ),
        "{refused:?}"
    );

    let (scheme, _, rest) =
        crate::sql::connect_diagnosis::split_userinfo(other.expose()).expect("admin userinfo");
    let template = format!("{scheme}://{}", rest.replacen(&r.other, "{slug}", 1));
    let p = pools::<DB>(&reg, [1; 32], None).url_template(template);
    let mut templated = org(&r.other, &r.raw, &other);
    templated.database_url = None;
    let refused = p.scoped_pool(&templated).await;
    assert!(
        matches!(
            refused,
            Err(TenancyError::Login(LoginError::NotEnsured { .. }))
        ),
        "{refused:?}"
    );
    reg.close().await;
    r.raw.close().await;
}

macro_rules! per_backend {
    ($($name:ident),* $(,)?) => {
        $(
            mod $name {
                #[cfg(feature = "postgres")]
                #[tokio::test]
                async fn postgres() {
                    super::$name::<sqlx::Postgres>("DATABASE_URL", "postgres").await;
                }

                #[cfg(feature = "mysql")]
                #[tokio::test]
                async fn mysql() {
                    super::$name::<sqlx::MySql>("MYSQL_TEST_URL", "mysql").await;
                }
            }
        )*
    };
}

per_backend!(
    the_previous_secret_logs_in_and_expires,
    migrate_and_background_log_in_mid_rotation,
    a_missing_login_is_not_ensured,
);
