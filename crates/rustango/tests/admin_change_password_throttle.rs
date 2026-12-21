//! Bare admin change-password: wrong current passwords lock the account
//! like failed logins, so a stolen session cannot guess it (#1873), and
//! the new-password length is counted in characters (#1874).

#![cfg(all(feature = "sqlite", feature = "admin", feature = "testkit"))]

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use rustango::admin::{AdminUser, Builder};
use rustango::auth::signed_cookie::SessionSecret;
use rustango::sql::Pool;
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use tower::ServiceExt as _;

const CSRF: &str = "csrftokencsrftoken";

async fn post(
    app: &axum::Router,
    uri: &str,
    cookie: &str,
    body: String,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf={CSRF}; {cookie}"))
                .body(Body::from(format!("_csrf={CSRF}&{body}")))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn boot(name: &str) -> (axum::Router, String) {
    let (app, session, _) = boot_with_pool(name).await;
    (app, session)
}

async fn boot_with_pool(name: &str) -> (axum::Router, String, Pool) {
    let p = rustango::sql::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let pool: Pool = p.into();
    rustango::testkit::create_tables_for::<AdminUser>(&pool)
        .await
        .unwrap();
    // With `totp` on, login reads the device table.
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(&pool)
        .await
        .unwrap();
    AdminUser::new_with_password(name, &secrets::password("correct-horse"), true)
        .unwrap()
        .insert(&pool)
        .await
        .unwrap();
    let app = Builder::new(pool.clone())
        .admin_prefix("")
        .with_session_auth(SessionSecret::from_bytes(vec![7u8; 32]))
        .build();

    let login = |pass: &str| format!("username={name}&password={pass}");
    let resp = post(
        &app,
        "/login",
        "",
        login(&secrets::password("correct-horse")),
    )
    .await;
    let session = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|v| {
            let s = v.to_str().ok()?;
            s.starts_with("rustango_admin_session=")
                .then(|| s.split(';').next().unwrap_or("").to_owned())
        })
        .expect("session cookie");
    (app, session, pool)
}

#[tokio::test]
async fn change_password_misses_lock_the_account() {
    let name = format!("cpw{}", std::process::id());
    let (app, session) = boot(&name).await;
    let login = |pass: &str| format!("username={name}&password={pass}");
    let change = |current: &str| {
        format!("current_password={current}&new_password={pw_another_pass_9}&new_password_confirm={pw_another_pass_9}", pw_another_pass_9 = secrets::password("another-pass-9"))
    };
    for _ in 0..5 {
        let r = post(
            &app,
            "/account/password",
            &session,
            change(&secrets::password("wrong")),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    let r = post(
        &app,
        "/account/password",
        &session,
        change(&secrets::password("correct-horse")),
    )
    .await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "change-password");
    let r = post(
        &app,
        "/login",
        "",
        login(&secrets::password("correct-horse")),
    )
    .await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "login");
}

/// Ten two-byte characters are twenty bytes but still too short.
#[tokio::test]
async fn new_password_length_counts_characters_not_bytes() {
    let (app, session) = boot("cpwlen").await;
    let short = "%C3%A9".repeat(10);
    let body = format!(
        "current_password={pw_correct_horse}&new_password={short}&new_password_confirm={short}",
        pw_correct_horse = secrets::password("correct-horse")
    );
    let r = post(&app, "/account/password", &session, body).await;
    let html = String::from_utf8(
        axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains("at least 12"),
        "short password accepted: {html}"
    );
    let inputs = new_password_inputs(&html);
    assert_eq!(inputs.len(), 2, "{html}");
    for tag in inputs {
        assert!(tag.contains(&min_length_attr()), "{tag}");
    }
    let hint = format!(
        "At least {} characters",
        rustango::auth::password_validators::BUILTIN_FORM_MIN_LENGTH
    );
    assert!(html.contains(&hint), "{html}");
}

/// A failed password write shows a generic message, not the driver error.
#[tokio::test]
async fn a_failed_update_hides_the_driver_error() {
    let (app, session, pool) = boot_with_pool("cpwdb").await;
    rustango::sql::raw_execute_pool(
        "CREATE TRIGGER cpw_fail BEFORE UPDATE ON rustango_admin_users \
         BEGIN SELECT RAISE(ABORT, 'internal_constraint_q7Zx'); END",
        Vec::new(),
        &pool,
    )
    .await
    .unwrap();
    let body =
        &format!("current_password={pw_correct_horse}&new_password={pw_another_pass_9}&new_password_confirm={pw_another_pass_9}", pw_correct_horse = secrets::password("correct-horse"), pw_another_pass_9 = secrets::password("another-pass-9"));
    let r = post(&app, "/account/password", &session, body.to_owned()).await;
    let html = String::from_utf8(
        axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!html.contains("internal_constraint_q7Zx"), "{html}");
    assert!(html.contains("Could not save"), "{html}");
}

/// Every `<input>` tag in `html` that takes a new password.
fn new_password_inputs(html: &str) -> Vec<&str> {
    html.split("<input")
        .skip(1)
        .map(|t| &t[..t.find('>').unwrap_or(t.len())])
        .filter(|t| t.contains(r#"autocomplete="new-password""#))
        .collect()
}

/// The `minlength` every new-password field must carry.
fn min_length_attr() -> String {
    format!(
        r#"minlength="{}""#,
        rustango::auth::password_validators::BUILTIN_FORM_MIN_LENGTH
    )
}
