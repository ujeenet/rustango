//! #2617 — a verified HTTP Basic credential skips argon2 for a short
//! while, but a password change or a deactivation is never masked.

#![cfg(all(feature = "tenancy", feature = "admin", feature = "testkit"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::http::{header, request::Parts, Request};
use rustango::auth::user::User;
use rustango::core::tenant::TenantSlug;
use rustango::core::Column as _;
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::auth_backends::{AuthBackend, ModelBackend};
use rustango::tri_dialect_test;

/// The cache, the throttle and the hash queue are process-global.
static SUITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static UNIQ: AtomicU64 = AtomicU64::new(0);

fn unique(pool: &Pool, prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}-{}",
        pool.dialect().name(),
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::SeqCst)
    )
}

async fn setup(pool: &Pool) {
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
}

fn parts(user: &str, pass: &str) -> Parts {
    let n = UNIQ.fetch_add(1, Ordering::SeqCst);
    let addr: std::net::SocketAddr = format!("10.61.{}.{}:1", (n >> 8) & 255, n & 255)
        .parse()
        .unwrap();
    parts_at(user, pass, addr)
}

fn parts_at(user: &str, pass: &str, addr: std::net::SocketAddr) -> Parts {
    use base64::Engine as _;
    let creds = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
    Request::builder()
        .header(header::AUTHORIZATION, format!("Basic {creds}"))
        .extension(TenantSlug::new(1, "basic-cache"))
        .extension(axum::extract::ConnectInfo(addr))
        .body(())
        .unwrap()
        .into_parts()
        .0
}

async fn seed(pool: &Pool, name: &str) -> User {
    let mut u = rustango::testkit::user();
    u.username = name.to_owned();
    u.password_hash =
        rustango::auth::passwords::hash(&secrets::password("right-pass-123")).unwrap();
    u.insert(pool).await.expect("seed user");
    u
}

async fn reload(pool: &Pool, name: &str) -> User {
    User::objects()
        .where_(User::username.eq(name.to_owned()))
        .fetch(pool)
        .await
        .unwrap()
        .remove(0)
}

async fn ok(pool: &Pool, user: &str, pass: &str) -> bool {
    matches!(
        ModelBackend.authenticate(&parts(user, pass), pool).await,
        Ok(Some(_))
    )
}

/// A hit needs no hashing slot; a new password is checked again.
async fn a_hit_skips_argon2_until_the_password_changes(pool: &Pool) {
    let _g = SUITE.lock().await;
    let name = unique(pool, "cache");
    seed(pool, &name).await;
    assert!(ok(pool, &name, &secrets::password("right-pass-123")).await);

    let held = rustango::auth::passwords::hold_all_hash_slots().await;
    let hit = ok(pool, &name, &secrets::password("right-pass-123")).await;
    drop(held);
    assert!(hit, "a verified credential ran argon2 again");

    let mut u = reload(pool, &name).await;
    u.password_hash = rustango::auth::passwords::hash(&secrets::password("new-pass-456")).unwrap();
    u.save(pool).await.unwrap();
    assert!(
        !ok(pool, &name, &secrets::password("right-pass-123")).await,
        "the cache masked a password change"
    );
    assert!(ok(pool, &name, &secrets::password("new-pass-456")).await);
}

async fn a_deactivation_is_not_masked(pool: &Pool) {
    let _g = SUITE.lock().await;
    let name = unique(pool, "inactive");
    seed(pool, &name).await;
    assert!(ok(pool, &name, &secrets::password("right-pass-123")).await);
    let mut u = reload(pool, &name).await;
    u.active = false;
    u.save(pool).await.unwrap();
    assert!(
        !ok(pool, &name, &secrets::password("right-pass-123")).await,
        "the cache masked a deactivation"
    );
}

/// security-002 — more parallel cold logins than the lock allows all
/// pass with the right password.
async fn parallel_cold_logins_all_pass(pool: &Pool) {
    let _g = SUITE.lock().await;
    let name = unique(pool, "parallel");
    seed(pool, &name).await;
    let addr: std::net::SocketAddr = "10.60.0.1:1".parse().unwrap();
    let runs = (0..8).map(|_| {
        let parts = parts_at(&name, &secrets::password("right-pass-123"), addr);
        async move { ModelBackend.authenticate(&parts, pool).await }
    });
    for r in futures_util::future::join_all(runs).await {
        assert!(
            matches!(r, Ok(Some(_))),
            "a right password was refused: {r:?}"
        );
    }
}

/// security-003 — a locked account is refused even on a cache hit.
async fn a_locked_account_is_refused_on_a_cache_hit(pool: &Pool) {
    let _g = SUITE.lock().await;
    let name = unique(pool, "locked");
    seed(pool, &name).await;
    assert!(ok(pool, &name, &secrets::password("right-pass-123")).await);
    for _ in 0..rustango::auth::account_lockout::DEFAULT_MAX_ATTEMPTS {
        assert!(!ok(pool, &name, &secrets::password("wrong-pass")).await);
    }
    assert!(
        !ok(pool, &name, &secrets::password("right-pass-123")).await,
        "a cached credential skipped the lock"
    );
}

/// A cached credential stops working once password login is switched off.
async fn a_password_login_switch_off_is_not_masked(pool: &Pool) {
    #[cfg(feature = "sso")]
    {
        use rustango::auth::sso::policy::SsoTenantPolicy;
        let _g = SUITE.lock().await;
        let name = unique(pool, "sso-off");
        seed(pool, &name).await;
        assert!(ok(pool, &name, &secrets::password("right-pass-123")).await);
        rustango::testkit::matrix::fresh_table::<SsoTenantPolicy>(pool).await;
        SsoTenantPolicy {
            id: rustango::sql::Auto::default(),
            name: "default".into(),
            access_denied_message: None,
            password_login: "off".into(),
            sso_only: true,
            default_provider: None,
            signups_per_hour: None,
        }
        .insert(pool)
        .await
        .unwrap();
        let masked = ok(pool, &name, &secrets::password("right-pass-123")).await;
        rustango::testkit::matrix::drop_table(pool, "rustango_sso_tenant_policy").await;
        assert!(!masked, "the cache masked a password-login switch-off");
    }
    #[cfg(not(feature = "sso"))]
    let _ = pool;
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_hit_skips_argon2_until_the_password_changes,
        a_deactivation_is_not_masked,
        parallel_cold_logins_all_pass,
        a_locked_account_is_refused_on_a_cache_hit,
        a_password_login_switch_off_is_not_masked,
    ],
}

/// The same credential, active on tenant A and inactive on B: B refuses it,
/// also right after A verified and cached it.
async fn a_credential_cached_on_one_tenant_is_refused_where_inactive<
    DB: rustango::tenancy::TenantDb,
>(
    tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
) {
    use rustango::testkit::two_tenants::Side;
    let _g = SUITE.lock().await;
    tt.seed_users(Side::A, &["same"], &secrets::password("right-pass-123"))
        .await
        .unwrap();
    let mut b = tt
        .seed_users(Side::B, &["same"], &secrets::password("right-pass-123"))
        .await
        .unwrap();
    let (pa, pb) = (
        tt.pool(Side::A).await.unwrap(),
        tt.pool(Side::B).await.unwrap(),
    );
    b[0].active = false;
    b[0].save(&pb).await.unwrap();
    let on = |side: Side| {
        let mut p = parts("same", &secrets::password("right-pass-123"));
        p.extensions.insert(tt.tenant_slug(side));
        p
    };
    for _ in 0..2 {
        assert!(matches!(
            ModelBackend.authenticate(&on(Side::A), &pa).await,
            Ok(Some(_))
        ));
    }
    assert!(
        !matches!(
            ModelBackend.authenticate(&on(Side::B), &pb).await,
            Ok(Some(_))
        ),
        "tenant B accepted a credential its user may not use"
    );
}

rustango::two_tenants_test! {
    scenarios: [a_credential_cached_on_one_tenant_is_refused_where_inactive],
}
