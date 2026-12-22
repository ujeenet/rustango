//! Cookies of an app that never runs `manage`: `Secure` unless `RUSTANGO_ENV`
//! names a development tier.

#![cfg(all(feature = "admin", feature = "sqlite"))]

use axum::body::Body;
use axum::http::{header, Request};
use axum::Router;
use rustango::auth::signed_cookie::{secure_cookies, SessionSecret};
use tower::ServiceExt as _;

/// The apps whose first page sets a cookie, with the page to ask for.
async fn apps() -> [(Router, &'static str); 2] {
    let pool = rustango::sql::Pool::connect("sqlite::memory:")
        .await
        .unwrap();
    let admin = rustango::admin::Builder::new(pool)
        .with_session_auth(SessionSecret::from_bytes(vec![7; 32]))
        .build();
    let form = Router::new()
        .route("/form", axum::routing::get(|| async { "ok" }))
        .layer(rustango::forms::csrf::layer());
    [(admin, "/login"), (form, "/form")]
}

/// Every `Set-Cookie` of a first visit to `apps`.
async fn cookies(apps: [(Router, &'static str); 2]) -> Vec<String> {
    let mut out = Vec::new();
    for (app, uri) in apps {
        let req = Request::get(uri).body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let set: Vec<String> = resp
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        assert!(!set.is_empty(), "{uri} set no cookie");
        out.extend(set);
    }
    out
}

/// One test: the environment and the policy are process-wide.
#[tokio::test]
async fn only_a_named_development_tier_sends_plain_cookies() {
    for (env, secure) in [
        (None, true),
        (Some(""), true),
        (Some("staging"), true),
        (Some("prod"), true),
        (Some("local"), true),
        (Some("dev"), false),
        (Some("test"), false),
    ] {
        match env {
            Some(v) => std::env::set_var("RUSTANGO_ENV", v),
            None => std::env::remove_var("RUSTANGO_ENV"),
        }
        assert_eq!(secure_cookies(), secure, "{env:?}");
        for cookie in cookies(apps().await).await {
            assert_eq!(cookie.contains("; Secure"), secure, "{env:?}: {cookie}");
        }
    }
    // The explicit choice beats the environment, also for an app that was
    // built before the settings were read.
    std::env::set_var("RUSTANGO_ENV", "prod");
    let built_first = apps().await;
    assert!(rustango::auth::signed_cookie::set_secure_cookies(false));
    for apps in [built_first, apps().await] {
        for cookie in cookies(apps).await {
            assert!(!cookie.contains("; Secure"), "{cookie}");
        }
    }
}
