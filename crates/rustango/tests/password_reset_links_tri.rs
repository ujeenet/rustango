//! A password change ends every older reset link, on every backend.

#![cfg(all(
    feature = "passwords",
    feature = "auth_flows",
    feature = "tenancy",
    feature = "testkit"
))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::time::Duration;

use rustango::auth::flows::{
    confirm_password_reset, confirm_password_reset_into, AuthFlowError, LinkScope, LinkTarget,
    PasswordReset, SingleDb,
};
use rustango::auth::User;
use rustango::sql::{DialectKind, FetcherPool as _, Pool};
use rustango::tri_dialect_test;

const SECRET: &[u8] = b"a-strong-32-byte-secret-key-here";

async fn setup(pool: &Pool) {
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
}

/// A fresh user, `password_changed_at` as given.
async fn user(pool: &Pool, changed: Option<chrono::DateTime<chrono::Utc>>) -> i64 {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut u = rustango::testkit::user();
    u.username = format!("reset{n}");
    u.password_hash = "OLD-HASH".into();
    u.password_changed_at = changed;
    u.insert(pool).await.expect("insert user");
    *u.id.get().unwrap()
}

fn link(pool: &Pool, id: i64) -> String {
    PasswordReset::issue(
        &LinkScope::audience(SingleDb::new(pool), "app"),
        "https://x/reset",
        id,
        SECRET,
        Duration::from_secs(600),
    )
}

async fn hash(pool: &Pool, id: i64) -> String {
    User::objects()
        .filter("id", id)
        .fetch(pool)
        .await
        .unwrap()
        .remove(0)
        .password_hash
}

/// A reset for a user who is gone wrote nothing, so it does not say OK.
async fn a_reset_of_a_deleted_user_is_refused(pool: &Pool) {
    let id = user(pool, None).await;
    let (first, second) = (link(pool, id), link(pool, id));
    let password = secrets::password("brand-new-strong-password-7!");
    let reset = |url: String| {
        let password = password.clone();
        async move {
            confirm_password_reset_into(
                LinkTarget::audience(SingleDb::new(pool), "app"),
                &url,
                &password,
                SECRET,
                "rustango_users",
                "id",
                "password_hash",
            )
            .await
        }
    };
    assert_eq!(reset(first).await, Ok(id));
    let gone = User::objects().filter("id", id).fetch(pool).await.unwrap();
    gone.into_iter().next().unwrap().delete(pool).await.unwrap();
    assert_eq!(reset(second).await, Err(AuthFlowError::Expired));
}

async fn using_a_newer_link_ends_an_older_one(pool: &Pool) {
    let id = user(pool, None).await;
    let (older, newer) = (link(pool, id), link(pool, id));

    confirm_password_reset(
        LinkTarget::audience(SingleDb::new(pool), "app"),
        &newer,
        &secrets::password("brand-new-strong-password-7!"),
        SECRET,
    )
    .await
    .expect("newer link resets");
    let after = hash(pool, id).await;

    let res = confirm_password_reset(
        LinkTarget::audience(SingleDb::new(pool), "app"),
        &older,
        &secrets::password("another-strong-pass-8?"),
        SECRET,
    )
    .await;
    assert_eq!(res, Err(AuthFlowError::Expired));
    assert_eq!(hash(pool, id).await, after, "older link must not write");
}

async fn a_used_link_cannot_be_replayed(pool: &Pool) {
    let id = user(pool, None).await;
    let url = link(pool, id);
    confirm_password_reset(
        LinkTarget::audience(SingleDb::new(pool), "app"),
        &url,
        &secrets::password("brand-new-strong-password-7!"),
        SECRET,
    )
    .await
    .expect("first use");
    let res = confirm_password_reset(
        LinkTarget::audience(SingleDb::new(pool), "app"),
        &url,
        &secrets::password("brand-new-strong-password-7!"),
        SECRET,
    )
    .await;
    assert_eq!(res, Err(AuthFlowError::Expired));
}

async fn a_link_issued_after_the_last_change_works(pool: &Pool) {
    let earlier = chrono::Utc::now() - chrono::Duration::seconds(60);
    let id = user(pool, Some(earlier)).await;
    confirm_password_reset(
        LinkTarget::audience(SingleDb::new(pool), "app"),
        &link(pool, id),
        &secrets::password("brand-new-strong-password-7!"),
        SECRET,
    )
    .await
    .expect("link newer than the change");
    assert_ne!(hash(pool, id).await, "OLD-HASH");
}

async fn a_link_asked_for_just_after_a_change_works(pool: &Pool) {
    let id = user(pool, Some(chrono::Utc::now())).await;
    confirm_password_reset(
        LinkTarget::audience(SingleDb::new(pool), "app"),
        &link(pool, id),
        &secrets::password("brand-new-strong-password-7!"),
        SECRET,
    )
    .await
    .expect("a link from the same second, after the change");
}

async fn a_link_without_an_issue_time_is_refused(pool: &Pool) {
    let id = user(pool, None).await;
    let url = format!("https://x/reset?user_id={id}&purpose=pwreset&scope=aud%3Aapp");
    let url = rustango::crypto::signed_url::sign(&url, SECRET, Some(Duration::from_secs(600)));
    let res = confirm_password_reset(
        LinkTarget::audience(SingleDb::new(pool), "app"),
        &url,
        &secrets::password("brand-new-strong-password-7!"),
        SECRET,
    )
    .await;
    assert_eq!(res, Err(AuthFlowError::Expired));
    assert_eq!(hash(pool, id).await, "OLD-HASH");
}

/// A database that is away is told apart from a bug, and the link stays good.
async fn an_outage_keeps_the_link(pool: &Pool) {
    let id = user(pool, None).await;
    let url = link(pool, id);
    let own = match pool.dialect().kind() {
        DialectKind::Postgres => std::env::var("DATABASE_URL").unwrap(),
        DialectKind::Mysql => std::env::var("MYSQL_TEST_URL").unwrap(),
        _ => "sqlite::memory:".to_owned(),
    };
    let away = Pool::connect(&own).await.expect("a pool of its own");
    away.close().await;
    let reset = |pool: Pool| {
        let url = url.clone();
        async move {
            confirm_password_reset(
                LinkTarget::audience(SingleDb::new(&pool), "app"),
                &url,
                &secrets::password("brand-new-strong-password-7!"),
                SECRET,
            )
            .await
        }
    };
    let res = reset(away).await;
    let Err(AuthFlowError::Database(fault)) = res else {
        panic!("{res:?}");
    };
    assert!(fault.is_try_later(), "{fault}");
    assert_eq!(reset(pool.clone()).await, Ok(id));
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        using_a_newer_link_ends_an_older_one,
        a_used_link_cannot_be_replayed,
        a_link_issued_after_the_last_change_works,
        a_link_asked_for_just_after_a_change_works,
        a_link_without_an_issue_time_is_refused,
        an_outage_keeps_the_link,
        a_reset_of_a_deleted_user_is_refused,
    ],
}
