#![cfg(all(feature = "sqlite", feature = "admin", feature = "totp"))]
//! End-to-end HTTP test for admin TOTP two-factor login.
//!
//! Builds the real admin router via the public `admin::Builder` API
//! (session auth on) against a seeded SQLite database, then drives
//! `POST /login` through the full axum stack and asserts the challenge
//! gates correctly:
//! - enrolled user, **no code** → rejected (200 re-render, no session);
//! - enrolled user, **wrong code** → rejected;
//! - enrolled user, **correct code** → 303 + session cookie;
//! - **non-enrolled** user → logs in normally (no code required).

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use rustango::admin::{totp_store, AdminUser, Builder};
use rustango::auth::signed_cookie::SessionSecret;
use rustango::auth::totp;
use rustango::auth::totp::TotpSecret;
use rustango::orm::audit;
use rustango::sql::{FetcherPool as _, Pool, SqlitePoolOptions};
#[path = "support/refuse_updates.rs"]
mod refuse_updates;
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use tower::ServiceExt as _;

// `Builder::build()` merges the login/protected routes at the router
// root (the admin_prefix only rewrites internal links; the caller nests
// the whole router). So the login route is `/login`, not prefixed.
const PREFIX: &str = "";

async fn seed() -> (Pool, TotpSecret) {
    // `max_connections(1)`: a `sqlite::memory:` database is per-connection,
    // so a multi-connection pool would hand the router a *different*
    // (empty) DB than the one we seed on. Pinning to one connection keeps
    // the seed + every request on the same in-memory database. (Passes
    // locally either way, but CI's timing can open a second connection.)
    let p = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    let pool: Pool = p.into();
    // rustango_admin_users from `AdminUser::SCHEMA` (no hand-written DDL).
    rustango::testkit::create_tables_for::<AdminUser>(&pool)
        .await
        .unwrap();
    totp_store::ensure_table(&pool).await.unwrap();

    // Two superusers (only they sign in by default): "alice" (2FA-enrolled,
    // confirmed) and "bob" (no 2FA).
    for name in ["alice", "bob"] {
        let mut u =
            AdminUser::new_with_password(name, &secrets::password("correct horse"), true).unwrap();
        u.insert(&pool).await.unwrap();
    }
    let alice_id = AdminUser::objects()
        .filter("username", "alice")
        .fetch(&pool)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .id;
    let alice_id = *alice_id.get().unwrap();

    let secret = TotpSecret::generate();
    totp_store::start_enrollment(&pool, alice_id, &secret)
        .await
        .unwrap();
    totp_store::confirm(&pool, alice_id).await.unwrap();

    (pool, secret)
}

fn router(pool: Pool) -> Router {
    Builder::new(pool)
        .admin_prefix("")
        .with_session_auth(SessionSecret::from_bytes(vec![7u8; 32]))
        .build()
}

/// GET the login page, returning the `rustango_csrf` cookie value (the
/// double-submit token = the cookie value).
async fn fetch_csrf(app: &Router) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{PREFIX}/login"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let set_cookie = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|v| {
            let s = v.to_str().ok()?;
            s.strip_prefix("rustango_csrf=")
                .map(|rest| rest.split(';').next().unwrap_or("").to_owned())
        })
        .expect("csrf cookie issued on GET /login");
    assert!(!set_cookie.is_empty());
    set_cookie
}

/// POST /login with the given credentials + code. Returns
/// `(status, issued_session_cookie)`.
async fn login(
    app: &Router,
    csrf: &str,
    username: &str,
    password: &str,
    totp_code: &str,
) -> (StatusCode, bool) {
    let body = format!(
        "_csrf={csrf}&username={username}&password={password}&totp_code={totp_code}",
        password = urlencoding(password),
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("{PREFIX}/login"))
                .header("content-type", "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf={csrf}"))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let issued_session = resp.headers().get_all(header::SET_COOKIE).iter().any(|v| {
        v.to_str()
            .map(|s| s.contains("rustango_admin_session="))
            .unwrap_or(false)
    });
    (status, issued_session)
}

fn urlencoding(s: &str) -> String {
    s.replace(' ', "%20")
}

#[tokio::test]
async fn enrolled_user_is_gated_by_the_totp_code() {
    let (pool, secret) = seed().await;
    let app = router(pool);
    let csrf = fetch_csrf(&app).await;

    // Correct password, NO code → rejected (re-render, no session).
    let (status, sess) = login(
        &app,
        &csrf,
        "alice",
        &secrets::password("correct horse"),
        "",
    )
    .await;
    assert!(!sess, "no session without a TOTP code: {status}");

    // Correct password, WRONG code → rejected.
    let (_s, sess) = login(
        &app,
        &csrf,
        "alice",
        &secrets::password("correct horse"),
        "000000",
    )
    .await;
    assert!(!sess, "no session with a wrong TOTP code");

    // Correct password + correct code → session granted (303 redirect).
    let code = totp::generate(&secret, Default::default());
    let (status, sess) = login(
        &app,
        &csrf,
        "alice",
        &secrets::password("correct horse"),
        &code,
    )
    .await;
    assert!(sess, "valid code grants a session (status {status})");
    assert_eq!(status, StatusCode::SEE_OTHER, "success redirects");
}

/// A code that signed in once cannot sign in again.
#[tokio::test]
async fn a_used_code_cannot_sign_in_again() {
    let (pool, secret) = seed().await;
    let app = router(pool);
    let csrf = fetch_csrf(&app).await;
    let code = totp::generate(&secret, Default::default());
    let (_s, sess) = login(
        &app,
        &csrf,
        "alice",
        &secrets::password("correct horse"),
        &code,
    )
    .await;
    assert!(sess, "first use signs in");
    let (_s, sess) = login(
        &app,
        &csrf,
        "alice",
        &secrets::password("correct horse"),
        &code,
    )
    .await;
    assert!(!sess, "a replayed TOTP code granted a second session");
}

/// The session cookie (`name=value`) a successful login sets.
async fn session_cookie(app: &Router, csrf: &str, username: &str, code: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("{PREFIX}/login"))
                .header("content-type", "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf={csrf}"))
                .body(Body::from(format!(
                    "_csrf={csrf}&username={username}&password={pw_correct_horse}&totp_code={code}",
                    pw_correct_horse = secrets::password("correct horse")
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|v| {
            let s = v.to_str().ok()?;
            s.starts_with("rustango_admin_session=")
                .then(|| s.split(';').next().unwrap_or("").to_owned())
        })
        .expect("session cookie")
}

/// The enroll page shows the setup key, so no cache may keep it.
#[tokio::test]
async fn the_enroll_page_is_never_cached() {
    let (pool, _secret) = seed().await;
    AdminUser::new_with_password("dave", &secrets::password("correct horse"), true)
        .unwrap()
        .insert(&pool)
        .await
        .unwrap();
    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    let session = session_cookie(&app, &csrf, "dave", "").await;
    let cookies = format!("rustango_csrf={csrf}; {session}");
    for post in [false, true] {
        let req = Request::builder()
            .uri(format!("{PREFIX}/account/totp"))
            .header(header::COOKIE, &cookies);
        let req = if post {
            req.method("POST")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&totp_code=000000")))
        } else {
            req.body(Body::empty())
        };
        let resp = app.clone().oneshot(req.unwrap()).await.unwrap();
        assert!(post || resp.status() == StatusCode::OK, "{}", resp.status());
        let cc = resp
            .headers()
            .get(header::CACHE_CONTROL)
            .map(|v| v.to_str().unwrap().to_owned());
        assert!(
            cc.as_deref().is_some_and(|v| v.contains("no-store")),
            "post={post}: Cache-Control {cc:?}"
        );
    }
}

/// The code that confirms enrollment cannot then sign in.
#[tokio::test]
async fn the_enrollment_code_cannot_sign_in() {
    let (pool, _secret) = seed().await;
    // A superuser without 2FA: only superusers reach the admin.
    AdminUser::new_with_password("carol", &secrets::password("correct horse"), true)
        .unwrap()
        .insert(&pool)
        .await
        .unwrap();
    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    let session = session_cookie(&app, &csrf, "carol", "").await;
    let cookies = format!("rustango_csrf={csrf}; {session}");

    // GET starts enrollment and stores a pending secret.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{PREFIX}/account/totp"))
                .header(header::COOKIE, &cookies)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let carol_id = *AdminUser::objects()
        .filter("username", "carol")
        .fetch(&pool)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .id
        .get()
        .unwrap();
    let device = totp_store::device(&pool, carol_id)
        .await
        .expect("pending device");
    let secret = TotpSecret::from_base32(&device.secret_base32).unwrap();
    let code = totp::generate(&secret, Default::default());

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("{PREFIX}/account/totp"))
                .header("content-type", "application/x-www-form-urlencoded")
                .header(header::COOKIE, &cookies)
                .body(Body::from(format!("_csrf={csrf}&totp_code={code}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        totp_store::confirmed_secret_checked(&pool, carol_id)
            .await
            .unwrap()
            .is_some(),
        "enrollment confirmed"
    );

    let (_s, sess) = login(
        &app,
        &csrf,
        "carol",
        &secrets::password("correct horse"),
        &code,
    )
    .await;
    assert!(!sess, "the enrollment code signed in a second time");
}

/// Turning the second factor on ends the user's other sessions, which never
/// gave one; this browser stays signed in, under its old expiry.
#[tokio::test]
async fn enrolling_ends_the_other_sessions() {
    let (pool, _secret) = seed().await;
    let password = secrets::password("correct horse");
    let mut user = AdminUser::new_with_password("kira1801", &password, true).unwrap();
    user.insert(&pool).await.unwrap();
    let id = *user.id.get().unwrap();
    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    let other = session_cookie(&app, &csrf, "kira1801", "").await;
    let first = session_cookie(&app, &csrf, "kira1801", "").await;
    let send = |cookie: String, form: Option<String>| {
        let req = Request::builder()
            .method(if form.is_some() { "POST" } else { "GET" })
            .uri(format!("{PREFIX}/account/totp"))
            .header("content-type", "application/x-www-form-urlencoded")
            .header(header::COOKIE, format!("rustango_csrf={csrf}; {cookie}"))
            .body(form.map_or_else(Body::empty, Body::from))
            .unwrap();
        app.clone().oneshot(req)
    };
    assert_eq!(
        send(other.clone(), None).await.unwrap().status(),
        StatusCode::OK
    );
    send(first.clone(), None).await.unwrap();
    let device = totp_store::device(&pool, id).await.expect("pending");
    let secret = TotpSecret::from_base32(&device.secret_base32).unwrap();
    let code = totp::generate(&secret, Default::default());
    let form = format!("_csrf={csrf}&totp_code={code}");
    let done = send(first.clone(), Some(form)).await.unwrap();
    assert_eq!(done.status(), StatusCode::OK);
    let kept = done.headers().get_all(header::SET_COOKIE).iter();
    let kept = kept
        .filter_map(|v| v.to_str().ok()?.split(';').next())
        .find(|v| v.starts_with("rustango_admin_session="))
        .expect("this browser stays signed in")
        .to_owned();
    for old in [other, first] {
        let resp = send(old, None).await.unwrap();
        assert_ne!(resp.status(), StatusCode::OK, "an old session lives on");
    }
    assert_eq!(send(kept, None).await.unwrap().status(), StatusCode::OK);
}

/// A superuser with a confirmed device. Own user per test: the login
/// lock is process-global.
async fn enrolled_user(pool: &Pool, name: &str) -> (i64, TotpSecret) {
    let mut u =
        AdminUser::new_with_password(name, &secrets::password("correct horse"), true).unwrap();
    u.insert(pool).await.unwrap();
    let id = *u.id.get().unwrap();
    let secret = TotpSecret::generate();
    totp_store::start_enrollment(pool, id, &secret)
        .await
        .unwrap();
    totp_store::confirm(pool, id).await.unwrap();
    (id, secret)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// GET (no body) or POST `form` to the enroll page; returns the HTML.
async fn totp_page(app: &Router, cookies: &str, form: Option<String>) -> String {
    let req = Request::builder()
        .uri(format!("{PREFIX}/account/totp"))
        .header(header::COOKIE, cookies);
    let req = match form {
        Some(f) => req
            .method("POST")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(f)),
        None => req.body(Body::empty()),
    };
    let resp = app.clone().oneshot(req.unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// A session alone cannot start a re-enroll; a fresh code can.
#[tokio::test]
async fn reenroll_needs_a_current_code() {
    let (pool, _alice) = seed().await;
    audit::ensure_table(&pool).await.unwrap();
    let (id, secret) = enrolled_user(&pool, "erin1776").await;
    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    let now = unix_now();
    let code = totp::generate_at(&secret, now, Default::default());
    let session = session_cookie(&app, &csrf, "erin1776", &code).await;
    let cookies = format!("rustango_csrf={csrf}; {session}");

    for body in [
        format!("_csrf={csrf}&reset=1"),
        format!("_csrf={csrf}&reset=1&totp_code=000000"),
        // Already spent on the login above.
        format!("_csrf={csrf}&reset=1&totp_code={code}"),
    ] {
        let html = totp_page(&app, &cookies, Some(body.clone())).await;
        let device = totp_store::device(&pool, id).await.expect("device");
        assert!(
            device.pending_secret_base32.is_none(),
            "{body} staged a secret"
        );
        assert!(
            html.contains("enabled</strong>"),
            "not the 2FA page: {html}"
        );
        assert!(!html.contains("Setup key"), "re-enroll started by {body}");
    }

    // The two codes sent and refused are on the trail; asking is not.
    assert_eq!(failed_rows(&pool, id).await, 2, "re-enroll");

    let next = totp::generate_at(&secret, now + 30, Default::default());
    let html = totp_page(
        &app,
        &cookies,
        Some(format!("_csrf={csrf}&reset=1&totp_code={next}")),
    )
    .await;
    assert!(html.contains("Setup key"), "a fresh code must start it");
}

/// Wrong codes at sign-in are code failures: a right code on the account page
/// clears them, as it clears its own.
#[tokio::test]
async fn a_right_code_clears_wrong_sign_in_codes() {
    let (pool, _alice) = seed().await;
    let (_id, secret) = enrolled_user(&pool, "ivan1776").await;
    let app = router(pool);
    let csrf = fetch_csrf(&app).await;
    let now = unix_now();
    let at = |t: u64| totp::generate_at(&secret, t, Default::default());
    let session = session_cookie(&app, &csrf, "ivan1776", &at(now)).await;
    let wrong = (0..1_000_000u32)
        .map(|n| format!("{n:06}"))
        .find(|c| {
            ![now - 30, now, now + 30, now + 60]
                .iter()
                .any(|t| *c == at(*t))
        })
        .unwrap();
    let password = secrets::password("correct horse");
    // One short of the lock, twice.
    for n in 0..4 {
        let (status, _) = login(&app, &csrf, "ivan1776", &password, &wrong).await;
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "first round, {n}");
    }
    let cookies = format!("rustango_csrf={csrf}; {session}");
    let right = format!("_csrf={csrf}&reset=1&totp_code={}", at(now + 30));
    let html = totp_page(&app, &cookies, Some(right)).await;
    assert!(html.contains("Setup key"), "the code was refused: {html}");
    for n in 0..4 {
        let (status, _) = login(&app, &csrf, "ivan1776", &password, &wrong).await;
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "second round, {n}");
    }
}

/// Wrong step-up codes lock the account like wrong login codes.
#[tokio::test]
async fn wrong_reenroll_codes_lock_the_account() {
    let (pool, _alice) = seed().await;
    let (_id, secret) = enrolled_user(&pool, "dave1776").await;
    let app = router(pool);
    let csrf = fetch_csrf(&app).await;
    let now = unix_now();
    let code = totp::generate_at(&secret, now, Default::default());
    let session = session_cookie(&app, &csrf, "dave1776", &code).await;
    let reenroll = |code: String| {
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("{PREFIX}/account/totp"))
                .header("content-type", "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf={csrf}; {session}"))
                .body(Body::from(format!("_csrf={csrf}&reset=1&totp_code={code}")))
                .unwrap(),
        )
    };
    let next = totp::generate_at(&secret, now + 30, Default::default());
    let wrong = if next == "000000" { "111111" } else { "000000" };
    for n in 0..5 {
        let r = reenroll(wrong.to_owned()).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "attempt {n}");
    }
    let r = reenroll(next).await.unwrap();
    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "a locked account must refuse even the right code"
    );
}

/// A database that cannot check the code says "try again" at sign-in and on
/// the account page: no lock, no audit row, and the code still works.
#[tokio::test]
async fn a_failing_database_does_not_judge_the_code() {
    let (pool, _alice) = seed().await;
    audit::ensure_table(&pool).await.unwrap();
    let (id, secret) = enrolled_user(&pool, "olga").await;
    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    let now = unix_now();
    let first = totp::generate_at(&secret, now, Default::default());
    let session = session_cookie(&app, &csrf, "olga", &first).await;
    let next = totp::generate_at(&secret, now + 30, Default::default());
    let password = secrets::password("correct horse");
    let before = failed_rows(&pool, id).await;

    refuse_updates::refuse_updates(&pool, "rustango_admin_totp", true).await;
    for _ in 0..4 {
        let (status, issued) = login(&app, &csrf, "olga", &password, &next).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!issued);
    }
    for (path, body) in [("/account/totp", "&reset=1"), ("/account/totp/disable", "")] {
        let req = Request::builder()
            .method("POST")
            .uri(format!("{PREFIX}{path}"))
            .header("content-type", "application/x-www-form-urlencoded")
            .header(header::COOKIE, format!("rustango_csrf={csrf}; {session}"))
            .body(Body::from(format!("_csrf={csrf}{body}&totp_code={next}")))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert!(resp.headers().contains_key(header::RETRY_AFTER), "{path}");
    }
    refuse_updates::refuse_updates(&pool, "rustango_admin_totp", false).await;
    assert_eq!(failed_rows(&pool, id).await, before);
    let (status, issued) = login(&app, &csrf, "olga", &password, &next).await;
    assert!(
        issued,
        "the code was burned or the account locked: {status}"
    );
}

/// An unfinished re-enroll keeps the old factor in force.
#[tokio::test]
async fn an_unfinished_reenroll_keeps_the_old_code() {
    let (pool, _alice) = seed().await;
    let (id, secret) = enrolled_user(&pool, "fay1756").await;
    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    let now = unix_now();
    let code = totp::generate_at(&secret, now, Default::default());
    let session = session_cookie(&app, &csrf, "fay1756", &code).await;
    let cookies = format!("rustango_csrf={csrf}; {session}");
    let next = totp::generate_at(&secret, now + 30, Default::default());
    let html = totp_page(
        &app,
        &cookies,
        Some(format!("_csrf={csrf}&reset=1&totp_code={next}")),
    )
    .await;
    assert!(html.contains("Setup key"), "the re-enroll did not start");

    // Both codes in the window are spent, so check the store, not a login.
    let device = totp_store::device(&pool, id).await.expect("device");
    assert!(device.pending_secret_base32.is_some(), "nothing staged");
    assert_eq!(
        totp_store::confirmed_secret_checked(&pool, id)
            .await
            .unwrap()
            .map(|s| s.to_base32()),
        Some(secret.to_base32()),
        "the unfinished re-enroll replaced the factor"
    );
    let (_s, sess) = login(
        &app,
        &csrf,
        "fay1756",
        &secrets::password("correct horse"),
        "",
    )
    .await;
    assert!(!sess, "a pending re-enroll let the password alone sign in");
}

/// Only the reset response shows a re-enroll's key; a code for
/// it then swaps the factor.
#[tokio::test]
async fn a_pending_reenroll_key_is_shown_once_and_promotes() {
    let (pool, _alice) = seed().await;
    let (id, old) = enrolled_user(&pool, "gus1756").await;
    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    let now = unix_now();
    let session = session_cookie(
        &app,
        &csrf,
        "gus1756",
        &totp::generate_at(&old, now, Default::default()),
    )
    .await;
    let cookies = format!("rustango_csrf={csrf}; {session}");

    let current = totp::generate_at(&old, now + 30, Default::default());
    let reset = totp_page(
        &app,
        &cookies,
        Some(format!("_csrf={csrf}&reset=1&totp_code={current}")),
    )
    .await;
    let pending = totp_store::device(&pool, id)
        .await
        .unwrap()
        .pending_secret_base32
        .expect("reset stages a pending secret");
    assert!(reset.contains(&pending), "the reset response shows the key");

    let get = totp_page(&app, &cookies, None).await;
    assert!(!get.contains(&pending), "GET leaked the pending key");
    let failed = totp_page(
        &app,
        &cookies,
        Some(format!("_csrf={csrf}&totp_code=000000")),
    )
    .await;
    assert!(
        !failed.contains(&pending),
        "a failed confirm leaked the key"
    );

    let fresh = TotpSecret::from_base32(&pending).unwrap();
    let code = totp::generate_at(&fresh, now, Default::default());
    let done = totp_page(
        &app,
        &cookies,
        Some(format!("_csrf={csrf}&totp_code={code}")),
    )
    .await;
    assert!(done.contains("now enabled"), "promote failed: {done}");

    // The old codes in the window are spent, so check the store.
    assert_eq!(
        totp_store::confirmed_secret_checked(&pool, id)
            .await
            .unwrap()
            .map(|s| s.to_base32()),
        Some(pending.clone()),
        "the old factor is still the confirmed one"
    );
    let new_next = totp::generate_at(&fresh, now + 30, Default::default());
    let (_s, sess) = login(
        &app,
        &csrf,
        "gus1756",
        &secrets::password("correct horse"),
        &new_next,
    )
    .await;
    assert!(sess, "the new factor must sign in");
}

#[tokio::test]
async fn non_enrolled_user_logs_in_without_a_code() {
    let (pool, _secret) = seed().await;
    let app = router(pool);
    let csrf = fetch_csrf(&app).await;

    // Bob has no 2FA device — a blank code is fine.
    let (status, sess) = login(&app, &csrf, "bob", &secrets::password("correct horse"), "").await;
    assert!(
        sess,
        "non-enrolled user logs in with no code (status {status})"
    );
    assert_eq!(status, StatusCode::SEE_OTHER);
}

/// A valid pair and valid credentials from a foreign Origin
/// get no session.
#[tokio::test]
async fn login_from_a_foreign_origin_is_refused() {
    let (pool, _secret) = seed().await;
    let app = router(pool);
    let csrf = fetch_csrf(&app).await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("{PREFIX}/login"))
                .header("content-type", "application/x-www-form-urlencoded")
                .header(header::HOST, "admin.example.com")
                .header(header::ORIGIN, "http://evil.example")
                .header(header::COOKIE, format!("rustango_csrf={csrf}"))
                .body(Body::from(format!(
                    "_csrf={csrf}&username=bob&password={pw_correct_horse}&totp_code=",
                    pw_correct_horse = secrets::password("correct horse")
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let sess = resp.headers().get_all(header::SET_COOKIE).iter().any(|v| {
        v.to_str()
            .is_ok_and(|s| s.contains("rustango_admin_session="))
    });
    assert!(
        !sess,
        "foreign Origin must not get a session ({})",
        resp.status()
    );
}

#[tokio::test]
async fn wrong_password_never_reaches_the_totp_step() {
    let (pool, secret) = seed().await;
    let app = router(pool);
    let csrf = fetch_csrf(&app).await;

    // Even with a valid code, a wrong password fails (no session).
    let code = totp::generate(&secret, Default::default());
    let (_s, sess) = login(&app, &csrf, "alice", &secrets::password("wrong"), &code).await;
    assert!(!sess, "wrong password is rejected regardless of the code");
}

/// Fresh install: `migrate` creates the TOTP table, so a password login
/// works before anyone has opened the enroll page.
#[tokio::test]
async fn fresh_install_login_works_without_the_enroll_page() {
    let p = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite");
    let pool: Pool = p.into();
    let dir = tempfile::tempdir().unwrap();
    rustango::manage::migrate::run_with_writer(
        &pool,
        dir.path(),
        ["migrate".to_owned()],
        &mut Vec::new(),
    )
    .await
    .expect("migrate");
    let mut u =
        AdminUser::new_with_password("dora", &secrets::password("correct horse"), true).unwrap();
    u.insert(&pool).await.unwrap();
    let id = *u.id.get().unwrap();

    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    let (status, sess) = login(&app, &csrf, "dora", &secrets::password("correct horse"), "").await;
    assert!(
        sess,
        "fresh install refused a valid login (status {status})"
    );
    assert!(totp_store::confirmed_secret_checked(&pool, id)
        .await
        .is_ok());
}

/// `totp_failed` audit rows for `user_id`.
async fn failed_rows(pool: &Pool, user_id: i64) -> usize {
    rustango::orm::audit::AuditLog::objects()
        .filter("entity_pk", user_id.to_string())
        .fetch(pool)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.changes["action"] == "totp_failed")
        .count()
}

/// A wrong code at login and at enrollment writes a `totp_failed` row.
#[tokio::test]
async fn wrong_codes_at_login_and_enroll_are_audited() {
    let (pool, _alice) = seed().await;
    audit::ensure_table(&pool).await.unwrap();
    let (id, _secret) = enrolled_user(&pool, "frank1715").await;
    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    let (_s, sess) = login(
        &app,
        &csrf,
        "frank1715",
        &secrets::password("correct horse"),
        "000000",
    )
    .await;
    assert!(!sess);
    assert_eq!(failed_rows(&pool, id).await, 1, "login");

    let mut gina =
        AdminUser::new_with_password("gina1715", &secrets::password("correct horse"), true)
            .unwrap();
    gina.insert(&pool).await.unwrap();
    let gina_id = *gina.id.get().unwrap();
    let session = session_cookie(&app, &csrf, "gina1715", "").await;
    let cookies = format!("rustango_csrf={csrf}; {session}");
    totp_page(&app, &cookies, None).await;
    let device = totp_store::device(&pool, gina_id).await.expect("pending");
    let secret = TotpSecret::from_base32(&device.secret_base32).unwrap();
    let now = unix_now();
    let wrong = (0..1_000_000u32)
        .map(|n| format!("{n:06}"))
        .find(|c| {
            ![now - 30, now, now + 30]
                .iter()
                .any(|t| *c == totp::generate_at(&secret, *t, Default::default()))
        })
        .unwrap();
    totp_page(
        &app,
        &cookies,
        Some(format!("_csrf={csrf}&totp_code={wrong}")),
    )
    .await;
    assert_eq!(failed_rows(&pool, gina_id).await, 1, "enroll");
}

/// Asking for the code is not a failed sign-in; a wrong code is.
#[tokio::test]
async fn only_a_wrong_code_signals_a_failed_login() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static FAILED: AtomicUsize = AtomicUsize::new(0);
    rustango::orm::signals::auth::connect_user_login_failed(|ctx| async move {
        if ctx.attempted_username.as_deref() == Some("hana1715") {
            FAILED.fetch_add(1, Ordering::SeqCst);
        }
    });
    let (pool, _alice) = seed().await;
    enrolled_user(&pool, "hana1715").await;
    let app = router(pool.clone());
    let csrf = fetch_csrf(&app).await;
    for (code, failed) in [("", 0), ("000000", 1)] {
        let password = secrets::password("correct horse");
        let (_s, session) = login(&app, &csrf, "hana1715", &password, code).await;
        assert!(!session);
        assert_eq!(FAILED.load(Ordering::SeqCst), failed, "{code:?}");
    }
}
