#![cfg(all(feature = "sqlite", feature = "admin", feature = "totp"))]
//! Live SQLite test for the admin TOTP 2FA store + gating logic —
//! issue #367. Covers the security-critical invariants the login
//! challenge relies on:
//! - only a **confirmed** device gates login (`confirmed_secret_checked`
//!   returns `None` for a pending enrollment);
//! - the stored secret round-trips so a code generated against it
//!   verifies (this is exactly what `login_submit` does);
//! - re-enrollment replaces the device and drops back to pending.
//!
//! The RFC 6238 math itself is covered by `crate::auth::totp`'s own tests;
//! here we exercise the persistence + the enroll → confirm → verify
//! lifecycle end-to-end against a real engine.

use rustango::admin::totp_store;
use rustango::auth::totp::{self, TotpSecret};
use rustango::sql::{sqlx, Pool};

async fn pool() -> Pool {
    // Pin to one connection: a `sqlite::memory:` DB is per-connection, so
    // a multi-connection pool could route the seed and a later query to
    // different (empty) databases.
    let p = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite memory");
    let pool: Pool = p.into();
    totp_store::ensure_table(&pool).await.expect("ensure_table");
    pool
}

#[tokio::test]
async fn enroll_confirm_verify_lifecycle() {
    let pool = pool().await;
    let uid = 42_i64;

    // No device yet → nothing gates login.
    assert!(totp_store::confirmed_secret_checked(&pool, uid)
        .await
        .unwrap()
        .is_none());
    assert!(totp_store::device(&pool, uid).await.is_none());

    // Start enrollment → a *pending* (unconfirmed) device exists, but it
    // must NOT gate login until confirmed.
    let secret = TotpSecret::generate();
    totp_store::start_enrollment(&pool, uid, &secret)
        .await
        .expect("start_enrollment");
    let dev = totp_store::device(&pool, uid).await.expect("device");
    assert!(!dev.confirmed, "fresh enrollment is pending");
    assert!(
        totp_store::confirmed_secret_checked(&pool, uid)
            .await
            .unwrap()
            .is_none(),
        "a pending device must not gate login"
    );

    // Confirm → now it gates login, and the stored secret round-trips.
    totp_store::confirm(&pool, uid).await.expect("confirm");
    let got = totp_store::confirmed_secret_checked(&pool, uid)
        .await
        .unwrap()
        .expect("confirmed secret present");
    assert_eq!(
        got.as_bytes(),
        secret.as_bytes(),
        "stored secret round-trips byte-for-byte"
    );

    // A code generated against the stored secret verifies (the exact
    // check `login_submit` performs); a wrong code does not.
    let t = 1_700_000_000_u64;
    let code = totp::generate_at(&got, t, Default::default());
    assert!(
        totp::verify_at(&got, &code, t, Default::default()),
        "valid code passes"
    );
    let bad = if code == "000000" { "111111" } else { "000000" };
    assert!(
        !totp::verify_at(&got, bad, t, Default::default()),
        "wrong code rejected"
    );

    // Re-enrollment keeps the old secret active until a code confirms
    // the new one (#1756).
    let secret2 = TotpSecret::generate();
    totp_store::start_enrollment(&pool, uid, &secret2)
        .await
        .expect("re-enroll");
    let still = totp_store::confirmed_secret_checked(&pool, uid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        still.as_bytes(),
        secret.as_bytes(),
        "the old secret gates login until confirmed"
    );
    let code2 = totp::generate(&secret2, Default::default());
    assert!(totp_store::confirm_with_code(&pool, uid, &secret2, &code2)
        .await
        .unwrap());
    let got2 = totp_store::confirmed_secret_checked(&pool, uid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got2.as_bytes(),
        secret2.as_bytes(),
        "new secret is the active one"
    );
    assert_ne!(
        got2.as_bytes(),
        secret.as_bytes(),
        "old secret no longer stored"
    );
}

/// An unreadable device table is an error, not "this admin has no
/// second factor" (#1644).
///
/// `device()` cannot tell the two apart — it returns `None`
/// either way — and the login gate read that as "no 2FA" and granted
/// the session on the password alone. `rustango_admin_totp` is
/// `managed = false`, so a missing table is a reachable state.
///
/// The assertion is on the *checked* variant, because the plain one
/// returns `None` in both cases and so proves nothing.
#[tokio::test]
async fn an_unreadable_device_table_is_an_error_not_an_absent_device() {
    let pool = pool().await;
    let uid = 7;
    let secret = TotpSecret::generate();
    totp_store::start_enrollment(&pool, uid, &secret)
        .await
        .expect("enroll");
    totp_store::confirm(&pool, uid).await.expect("confirm");

    // Enrolled and readable: Ok(Some).
    assert!(
        totp_store::confirmed_secret_checked(&pool, uid)
            .await
            .expect("readable")
            .is_some(),
        "an enrolled, confirmed admin must report a second factor"
    );

    rustango::sql::raw_execute_pool("DROP TABLE rustango_admin_totp", Vec::new(), &pool)
        .await
        .expect("drop the device table");

    assert!(
        totp_store::confirmed_secret_checked(&pool, uid)
            .await
            .is_err(),
        "a missing device table must surface as an error; returning \
         Ok(None) is what let the login gate skip 2FA entirely"
    );
    // `device()` still maps the error to `None` — which is why the gate
    // must not use it.
    assert!(totp_store::device(&pool, uid).await.is_none());
}

/// A confirmed row whose secret won't decode still gates login: it is an
/// error, not "no second factor" (#1875).
#[tokio::test]
async fn an_undecodable_confirmed_secret_is_an_error() {
    use rustango::sql::UpdaterPool as _;
    let pool = pool().await;
    let uid = 9;
    let secret = TotpSecret::generate();
    totp_store::start_enrollment(&pool, uid, &secret)
        .await
        .expect("enroll");
    totp_store::confirm(&pool, uid).await.expect("confirm");
    let dev = totp_store::device(&pool, uid).await.expect("device");
    assert!(
        !format!("{dev:?}").contains(&secret.to_base32()),
        "Debug leaks the secret"
    );
    totp_store::AdminTotp::objects()
        .filter("user_id", uid)
        .update()
        .set("secret_base32", "not-base32!")
        .execute(&pool)
        .await
        .expect("corrupt the secret");
    assert!(totp_store::confirmed_secret_checked(&pool, uid)
        .await
        .is_err());
    // An empty secret decodes as base32 but is no key.
    totp_store::AdminTotp::objects()
        .filter("user_id", uid)
        .update()
        .set("secret_base32", "")
        .execute(&pool)
        .await
        .expect("empty the secret");
    assert!(totp_store::confirmed_secret_checked(&pool, uid)
        .await
        .is_err());
}
