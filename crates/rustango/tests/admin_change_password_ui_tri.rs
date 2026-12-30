//! The tenant admin's self-serve change-password page: anonymous redirect
//! to login, the form, the POST that flips the stored hash, and sessions
//! from before a rotation. Tenant A of a two-tenant fixture, on every
//! backend and mode; tenant B holds a same-named user that must not change.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use rustango::auth::User;
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::tenant_console::{
    encode as encode_session, PasswordFingerprint, TenantSessionPayload, COOKIE_NAME,
};
use rustango::tenancy::{
    admin::TenantAdminBuilder, routes::RouteConfig, ChainResolver, SubdomainResolver, TenantDb,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use tower::ServiceExt;

fn test_secret() -> rustango::tenancy::tenant_console::SessionSecret {
    rustango::tenancy::tenant_console::SessionSecret::from_bytes(b"a".repeat(32))
}

fn app<DB: TenantDb>(tt: &TwoTenants<DB>) -> Router {
    let resolver = ChainResolver::new().push(SubdomainResolver::new("localhost"));
    TenantAdminBuilder::new(Arc::clone(tt.pools()), tt.registry_url(), resolver)
        .routes(RouteConfig::legacy())
        .with_session(test_secret())
        .build()
}

/// Superuser `alice` with `password` in `side`; her id and hash.
async fn alice<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, password: &str) -> (i64, String) {
    let hash = rustango::auth::passwords::hash(password).unwrap();
    let mut u = User::new("alice", hash.clone());
    u.is_superuser = true;
    u.insert(&tt.pool(side).await.unwrap()).await.unwrap();
    (*u.id.get().unwrap(), hash)
}

async fn stored_hash(pool: &Pool, id: i64) -> String {
    User::objects()
        .filter("id", id)
        .fetch(pool)
        .await
        .unwrap()
        .remove(0)
        .password_hash
}

/// A tenant-A session cookie for `user_id`, issued `iat` (default now).
fn cookie<DB: TenantDb>(tt: &TwoTenants<DB>, user_id: i64, hash: &str, iat: Option<i64>) -> String {
    let secret = test_secret();
    let mut payload = TenantSessionPayload::new(
        rustango::auth::UserId::new(user_id),
        &tt.tenant_slug(Side::A),
        3600,
        PasswordFingerprint::of(&secret, hash),
    );
    if let Some(iat) = iat {
        payload.iat = iat;
        payload.exp = iat + 3660;
    }
    format!("{COOKIE_NAME}={}", encode_session(&secret, &payload))
}

fn location(res: &axum::response::Response) -> String {
    res.headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

async fn get_page(app: &Router, host: &str, cookie: Option<&str>) -> axum::response::Response {
    let mut req = Request::builder()
        .uri("/__change-password")
        .header("Host", host);
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    app.clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn post_change(
    app: &Router,
    host: &str,
    cookie: &str,
    body: &str,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/__change-password")
                .header(header::COOKIE, "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .header("Host", host)
                .header(header::COOKIE, cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn change_password_anonymous_redirects_to_login<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let res = get_page(&app(tt), tt.host(Side::A), None).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let loc = location(&res);
    assert!(
        loc.starts_with("/__login"),
        "expected redirect to /__login, got `{loc}`"
    );
}

async fn change_password_authenticated_get_renders_form<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (user_id, hash) = alice(tt, Side::A, &secrets::password("old-pw-secret")).await;
    let c = cookie(tt, user_id, &hash, None);
    let res = get_page(&app(tt), tt.host(Side::A), Some(&c)).await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = to_bytes(res.into_body(), 1_000_000).await.unwrap();
    let html = String::from_utf8_lossy(&body);
    assert!(
        html.contains("Change password for"),
        "page header missing: {html}"
    );
    assert!(
        html.contains("name=\"current_password\""),
        "current_password input missing"
    );
    assert!(
        html.contains("name=\"new_password\""),
        "new_password input missing"
    );
    let inputs = new_password_inputs(&html);
    assert_eq!(inputs.len(), 2, "{html}");
    for tag in inputs {
        assert!(tag.contains(&min_length_attr()), "{tag}");
    }
}

async fn change_password_post_updates_stored_hash_when_current_matches<DB: TenantDb>(
    tt: &TwoTenants<DB>,
) {
    let (user_id, hash) = alice(tt, Side::A, &secrets::password("old-pw-secret")).await;
    let (twin_id, _) = alice(tt, Side::B, &secrets::password("old-pw-secret")).await;
    let c = cookie(tt, user_id, &hash, None);
    let body =
        &format!("current_password={pw_old_pw_secret}&new_password={pw_new_pw_secret}&confirm_password={pw_new_pw_secret}", pw_old_pw_secret = secrets::password("old-pw-secret"), pw_new_pw_secret = secrets::password("new-pw-secret"));
    let res = post_change(&app(tt), tt.host(Side::A), &c, body).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let loc = location(&res);
    assert!(loc.contains("ok=Password"), "got loc: {loc}");

    // The stored hash must verify against the new password and not the old one.
    let stored = stored_hash(&tt.pool(Side::A).await.unwrap(), user_id).await;
    assert!(
        rustango::auth::passwords::verify(&secrets::password("new-pw-secret"), &stored).unwrap()
    );
    assert!(
        !rustango::auth::passwords::verify(&secrets::password("old-pw-secret"), &stored).unwrap()
    );
    // Tenant B's alice keeps her password.
    let twin = stored_hash(&tt.pool(Side::B).await.unwrap(), twin_id).await;
    assert!(rustango::auth::passwords::verify(&secrets::password("old-pw-secret"), &twin).unwrap());
    // Her own history has it, in her tenant.
    let rows = rustango::orm::audit::AuditLog::objects()
        .filter("entity_table", "rustango_users")
        .filter("entity_pk", user_id.to_string())
        .fetch(&tt.pool(Side::A).await.unwrap())
        .await
        .unwrap();
    assert!(
        rows.iter()
            .any(|r| r.source == format!("user:{user_id}")
                && r.changes["action"] == "password_change"),
        "{rows:?}"
    );
}

async fn change_password_post_rejects_wrong_current<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (user_id, hash) = alice(tt, Side::A, &secrets::password("real-current")).await;
    let c = cookie(tt, user_id, &hash, None);
    let body =
        &format!("current_password={pw_wrong_pw}&new_password={pw_new_pw_secret}&confirm_password={pw_new_pw_secret}", pw_wrong_pw = secrets::password("wrong-pw"), pw_new_pw_secret = secrets::password("new-pw-secret"));
    let res = post_change(&app(tt), tt.host(Side::A), &c, body).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let loc = location(&res);
    assert!(
        loc.contains("error="),
        "expected error redirect, got: {loc}"
    );
    assert!(
        loc.contains("Current") && loc.contains("did") && loc.contains("match"),
        "expected mismatch error, got: {loc}"
    );

    // Stored hash must still be the original.
    let stored = stored_hash(&tt.pool(Side::A).await.unwrap(), user_id).await;
    assert!(
        rustango::auth::passwords::verify(&secrets::password("real-current"), &stored).unwrap()
    );
}

/// Sessions issued before the latest password rotation are rejected:
/// `payload.iat < password_changed_at` bounces to login.
async fn session_minted_before_password_rotation_is_rejected<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (user_id, hash) = alice(tt, Side::A, &secrets::password("starting-pw")).await;
    let now_ts = chrono::Utc::now().timestamp();
    let c = cookie(tt, user_id, &hash, Some(now_ts - 60));
    let app = app(tt);

    // Sanity: the cookie works while password_changed_at is NULL.
    let res = get_page(&app, tt.host(Side::A), Some(&c)).await;
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "pre-rotation cookie must work while password_changed_at IS NULL",
    );

    // Simulate a rotation: stamp password_changed_at = now.
    let pool = tt.pool(Side::A).await.unwrap();
    let mut row = User::objects()
        .filter("id", user_id)
        .fetch(&pool)
        .await
        .unwrap()
        .remove(0);
    row.password_changed_at = Some(chrono::Utc::now());
    row.save(&pool).await.unwrap();

    // The same cookie now bounces to login.
    let res = get_page(&app, tt.host(Side::A), Some(&c)).await;
    assert_eq!(
        res.status(),
        StatusCode::SEE_OTHER,
        "post-rotation cookie with stale iat must redirect",
    );
    let loc = location(&res);
    assert!(
        loc.contains("/__login") || loc.contains("/login"),
        "expected redirect to login, got: {loc}",
    );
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

rustango::two_tenants_test! {
    scenarios: [
        change_password_anonymous_redirects_to_login,
        change_password_authenticated_get_renders_form,
        change_password_post_updates_stored_hash_when_current_matches,
        change_password_post_rejects_wrong_current,
        session_minted_before_password_rotation_is_rejected,
    ],
}
