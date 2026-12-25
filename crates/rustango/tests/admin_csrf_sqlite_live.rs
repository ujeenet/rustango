//! Backing test for `docs/security.md` — CSRF on admin mutations (#1395).
//!
//! The page said the auto-admin "enables CSRF on every mutation by
//! default, and there is no way to opt out". Neither half was true: the
//! only protected route was `POST /login`, and `login.html` was the only
//! one of fourteen templates rendering a token. Create, update, delete,
//! bulk actions and audit cleanup all accepted a cross-site POST riding
//! the administrator's session cookie — audit cleanup included, so the
//! same request class could erase its own trace.
//!
//! The sentence is why it survived. An auditor reading "there is no way
//! to opt out" stops checking.
//!
//! These assert the two halves that had to land together: the layer that
//! rejects a tokenless mutation, and a token in the rendered form. Either
//! alone is useless — the layer without tokens turns every admin
//! mutation into a 403, and tokens without the layer protect nothing.

#![cfg(all(feature = "sqlite", feature = "admin", feature = "csrf"))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::sql::Pool;
use rustango::Model;
use tower::ServiceExt;

#[derive(Model, Debug, Clone)]
#[rustango(table = "csrf_post", admin(list_display = "title"))]
pub struct CsrfPost {
    #[rustango(primary_key)]
    id: rustango::Auto<i64>,
    #[rustango(max_length = 200)]
    title: String,
}

/// An unbounded text field, for forms larger than axum's 2 MiB default.
#[derive(Model, Debug, Clone)]
#[rustango(table = "csrf_note", admin(list_display = "id"))]
pub struct CsrfNote {
    #[rustango(primary_key)]
    id: rustango::Auto<i64>,
    body: String,
}

async fn pool() -> Pool {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::sql::raw_execute_pool(
        r#"CREATE TABLE IF NOT EXISTS "csrf_post" (
            "id"    INTEGER PRIMARY KEY AUTOINCREMENT,
            "title" TEXT NOT NULL
        )"#,
        Vec::new(),
        &pool,
    )
    .await
    .expect("create");
    pool
}

/// The admin as a real deployment builds it: session auth on. That is
/// the configuration CSRF is for — cookie-borne credentials.
fn app_with_session_auth(pool: Pool) -> axum::Router {
    rustango::admin::Builder::new(pool)
        .admin_prefix("")
        .with_session_auth(rustango::auth::signed_cookie::SessionSecret::from_bytes(
            vec![7u8; 32],
        ))
        .build()
}

/// A mutation with no token is refused, and refused as a *CSRF* failure
/// rather than an auth redirect.
///
/// The distinction matters: the layers are ordered so CSRF runs outside
/// the session gate, which is what makes this 403 instead of a 303 to
/// the login page. An unauthenticated attacker probing the admin should
/// not be able to tell the two apart, and more importantly the check
/// must not depend on the session being valid.
#[tokio::test]
async fn a_post_without_a_token_is_rejected() {
    let app = app_with_session_auth(pool().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/csrf_post")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("title=forged"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a tokenless admin mutation must be refused — this is the hole"
    );
}

/// The delete route specifically, because it is destructive and was
/// among the exposed set.
#[tokio::test]
async fn a_delete_without_a_token_is_rejected() {
    let app = app_with_session_auth(pool().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/csrf_post/1/delete")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// A cookie that does not match the submitted token is refused too —
/// otherwise "has a token" would be the check rather than "has *the*
/// token", and an attacker can always put some value in a form.
#[tokio::test]
async fn a_mismatched_token_is_rejected() {
    let app = app_with_session_auth(pool().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/csrf_post")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, "rustango_csrf=aaaaaaaaaaaaaaaa")
                .body(Body::from("title=forged&_csrf=bbbbbbbbbbbbbbbb"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "the submitted token must match the cookie, not merely exist"
    );
}

/// A matching pair passes the CSRF layer. It then hits the session gate
/// and redirects to login, which is the correct next failure — the point
/// is that it is no longer a 403, so the layer is not simply refusing
/// everything.
///
/// Without this, the three tests above would also pass if CSRF rejected
/// every request unconditionally, which would be a different bug.
#[tokio::test]
async fn a_matching_token_passes_the_csrf_layer() {
    let app = app_with_session_auth(pool().await);
    let token = "cccccccccccccccccccccccccccccccc";
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/csrf_post")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf={token}"))
                .body(Body::from(format!("title=ok&_csrf={token}")))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::SEE_OTHER,
        "a valid token must get past CSRF — otherwise the fix is `deny everything`"
    );
    let to = resp.headers().get(header::LOCATION).unwrap();
    assert!(to.to_str().unwrap().starts_with("/login"), "{to:?}");
}

/// A GET seeds the cookie even though it is redirected to login, so the
/// browser has something to match when the form is finally submitted.
///
/// This is why the token middleware sits outside the session gate: if it
/// ran inside, an unauthenticated first visit would set no cookie and the
/// first post-login submission would fail.
#[tokio::test]
async fn a_get_seeds_the_csrf_cookie() {
    let app = app_with_session_auth(pool().await);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/csrf_post")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let cookies: Vec<String> = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(str::to_owned)
        .collect();

    assert!(
        cookies.iter().any(|c| c.starts_with("rustango_csrf=")),
        "a GET must seed the CSRF cookie; got {cookies:?}"
    );
}

async fn logout(cookie: &str, body: &str, origin: Option<&str>) -> StatusCode {
    let app = app_with_session_auth(pool().await);
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/logout")
        .header(header::HOST, "admin.test")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if !cookie.is_empty() {
        req = req.header(header::COOKIE, cookie);
    }
    if let Some(o) = origin {
        req = req.header(header::ORIGIN, o);
    }
    let req = req.body(Body::from(body.to_owned())).unwrap();
    app.oneshot(req).await.unwrap().status()
}

/// A forged logout is refused like the tenant admin and console ones.
#[tokio::test]
async fn logout_needs_a_csrf_token() {
    let t = "dddddddddddddddddddddddddddddddd";
    let pair = format!("rustango_csrf={t}");
    let body = format!("_csrf={t}");
    assert_eq!(logout("", "", None).await, StatusCode::FORBIDDEN);
    assert_eq!(logout(&pair, "_csrf=", None).await, StatusCode::FORBIDDEN);
    assert_eq!(
        logout(&pair, &body, Some("https://evil.example")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(logout(&pair, &body, None).await, StatusCode::SEE_OTHER);
}

/// The `rustango_csrf` values a response sets.
fn csrf_cookies(resp: &axum::response::Response) -> Vec<String> {
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.strip_prefix("rustango_csrf="))
        .map(|rest| rest.split(';').next().unwrap_or("").to_owned())
        .collect()
}

/// #1711 — a first visit sets one CSRF cookie, not two different ones,
/// and a login posted with it goes through.
#[tokio::test]
async fn a_first_visit_sets_one_csrf_cookie_that_logs_in() {
    use rustango::admin::AdminUser;
    // One connection: each `sqlite::memory:` connection is its own DB.
    let pool: Pool = rustango::sql::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite")
        .into();
    rustango::testkit::create_tables_for::<AdminUser>(&pool)
        .await
        .unwrap();
    // Login fails closed without the TOTP table.
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(&pool)
        .await
        .unwrap();
    let mut u = AdminUser::new_with_password("alice", "correct-horse", true).unwrap();
    u.insert(&pool).await.unwrap();
    let app = app_with_session_auth(pool);

    let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
    let first = app.clone().oneshot(get("/csrf_post")).await.unwrap();
    let cookies = csrf_cookies(&first);
    assert_eq!(
        cookies.len(),
        1,
        "one CSRF cookie per response: {cookies:?}"
    );
    let login_page = app.clone().oneshot(get("/login")).await.unwrap();
    assert_eq!(csrf_cookies(&login_page).len(), 1);

    let token = &cookies[0];
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf={token}"))
                .body(Body::from(format!(
                    "_csrf={token}&username=alice&password=correct-horse"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "login must succeed");
}

/// Over TLS the login form needs an Origin, as the CSRF layer does: a
/// matching token pair alone does not sign in.
#[tokio::test]
async fn a_tls_login_without_an_origin_is_refused() {
    use rustango::admin::AdminUser;
    let pool: Pool = rustango::sql::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite")
        .into();
    rustango::testkit::create_tables_for::<AdminUser>(&pool)
        .await
        .unwrap();
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(&pool)
        .await
        .unwrap();
    let mut u = AdminUser::new_with_password("alice", "correct-horse", true).unwrap();
    u.insert(&pool).await.unwrap();
    let app = app_with_session_auth(pool);
    let token = "ffffffffffffffffffffffffffffffff";
    let login = |origin: Option<&str>| {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("https://admin.example.com/login")
            .header(header::HOST, "admin.example.com")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, format!("rustango_csrf={token}"));
        if let Some(o) = origin {
            req = req.header(header::ORIGIN, o);
        }
        req.body(Body::from(format!(
            "_csrf={token}&username=alice&password=correct-horse"
        )))
        .unwrap()
    };
    let resp = app.clone().oneshot(login(None)).await.unwrap();
    assert_ne!(
        resp.status(),
        StatusCode::SEE_OTHER,
        "signed in with no Origin over TLS"
    );
    let resp = app
        .oneshot(login(Some("https://admin.example.com")))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::SEE_OTHER,
        "a same-origin login must pass"
    );
}

/// An app with `alice` signed in: `(app, "csrf=…; session=…" cookie, csrf token)`.
async fn signed_in() -> (axum::Router, String, String) {
    signed_in_as(true).await
}

/// As [`signed_in`], with `alice` a superuser or not.
async fn signed_in_as(superuser: bool) -> (axum::Router, String, String) {
    use rustango::admin::AdminUser;
    let pool: Pool = rustango::sql::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite")
        .into();
    rustango::testkit::create_tables_for::<AdminUser>(&pool)
        .await
        .unwrap();
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(&pool)
        .await
        .unwrap();
    rustango::sql::raw_execute_pool(r#"CREATE TABLE "csrf_post" ("id" INTEGER PRIMARY KEY AUTOINCREMENT, "title" TEXT NOT NULL)"#, Vec::new(), &pool)
    .await
    .unwrap();
    rustango::i18n::db::ensure_table(&pool).await.unwrap();
    rustango::testkit::create_tables_for::<CsrfNote>(&pool)
        .await
        .unwrap();
    // Only a superuser signs in; a non-superuser session is one demoted after sign-in.
    let mut u = AdminUser::new_with_password("alice", "correct-horse", true).unwrap();
    u.insert(&pool).await.unwrap();
    let app = app_with_session_auth(pool.clone());
    let token = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf={token}"))
                .body(Body::from(format!(
                    "_csrf={token}&username=alice&password=correct-horse"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let session = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("rustango_admin_session="))
        .and_then(|c| c.split(';').next())
        .expect("login sets the session cookie")
        .to_owned();
    if !superuser {
        u.is_superuser = false;
        u.save(&pool).await.unwrap();
    }
    (app, format!("rustango_csrf={token}; {session}"), token)
}

/// #1694 — the gate reads the session cookie: a signed-in GET is served.
#[tokio::test]
async fn a_signed_in_admin_passes_the_session_gate() {
    let (app, cookie, _) = signed_in().await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/csrf_post")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

/// With the body limit raised, admin create and edit forms over axum's
/// 2 MiB default save.
#[tokio::test]
async fn a_form_over_2_mib_saves_under_a_raised_body_limit() {
    use rustango::middleware::body_limit::{BodyLimitLayer, BodyLimitRouterExt as _};
    let (app, cookie, token) = signed_in().await;
    let app = app.body_limit(BodyLimitLayer::new(8 << 20));
    let big = "a".repeat(3 << 20);
    for (uri, notice) in [("/csrf_note", "created"), ("/csrf_note/1", "saved")] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, &cookie)
                    .body(Body::from(format!("_csrf={token}&_continue=1&body={big}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{uri}");
        let to = resp.headers().get(header::LOCATION).unwrap();
        assert_eq!(to, &format!("/csrf_note/1/edit?_notice={notice}"), "{uri}");
    }
}

/// The `_csrf` value of the first POST form in `html`, if it has one.
fn form_csrf_token(html: &str) -> Option<String> {
    let form = &html[html.find("<form")?..];
    let form = &form[..form.find("</form>")?];
    let rest = &form[form.find(r#"name="_csrf" value=""#)? + r#"name="_csrf" value=""#.len()..];
    Some(rest[..rest.find('"')?].to_owned())
}

/// GET `uri` as a browser would: returns the status, the cookie header
/// with any CSRF cookie the page set, and the form's `_csrf` value.
async fn get_form(app: &axum::Router, cookie: &str, uri: &str) -> (StatusCode, String, String) {
    let page = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = page.status();
    // `signed_in`'s cookie is `rustango_csrf=…; <session>`.
    let cookie = match csrf_cookies(&page).pop() {
        Some(t) => format!("rustango_csrf={t}; {}", cookie.split_once("; ").unwrap().1),
        None => cookie.to_owned(),
    };
    let html = axum::body::to_bytes(page.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);
    let token = form_csrf_token(&html).unwrap_or_else(|| panic!("no _csrf in form: {html}"));
    (status, cookie, token)
}

/// A non-superuser can sign out from the 403 page: the form
/// carries the token, and posting it as rendered logs out.
#[tokio::test]
async fn the_forbidden_page_sign_out_form_works() {
    let (app, cookie, _) = signed_in_as(false).await;
    let (status, cookie, token) = get_form(&app, &cookie, "/csrf_post").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/logout")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, cookie)
                .body(Body::from(format!("_csrf={token}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "signed out");
}

/// The translation editor form carries the token, so a save
/// posted as rendered is stored, not refused.
#[tokio::test]
async fn the_translation_editor_saves_with_its_rendered_token() {
    let (app, cookie, _) = signed_in().await;
    let editor = "/rustango_translations/editor";
    let (status, cookie, token) = get_form(&app, &cookie, editor).await;
    assert_eq!(status, StatusCode::OK);
    let save = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(editor)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, cookie.clone())
                .body(Body::from(format!(
                    "_csrf={token}&newkey=greeting&newval%3Aen=Hello"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save.status(), StatusCode::SEE_OTHER, "saved");
    let after = app
        .oneshot(
            Request::builder()
                .uri(editor)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = axum::body::to_bytes(after.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&html).contains(r#"name="tr:en:greeting" value="Hello""#));
}

/// #1694 — logout reads the session cookie, so the signal names the user.
#[tokio::test]
async fn logout_signal_names_the_signed_in_user() {
    use rustango::orm::signals::auth::{connect_user_logged_out, disconnect_user_logged_out};
    use std::sync::{Arc, Mutex};
    let (app, cookie, token) = signed_in().await;
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let sink = seen.clone();
    let id = connect_user_logged_out(move |ctx| {
        sink.lock().unwrap().push(ctx.username);
        async {}
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/logout")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, cookie)
                .body(Body::from(format!("_csrf={token}")))
                .unwrap(),
        )
        .await
        .unwrap();
    disconnect_user_logged_out(id);
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    // Other tests here log out anonymously; look for alice only.
    assert!(
        seen.lock().unwrap().contains(&Some("alice".to_owned())),
        "{:?}",
        seen.lock().unwrap()
    );
}

/// Every POST form in every admin template renders a token.
///
/// Source-level on purpose. The regression this guards is not "the
/// current forms lost their tokens" — it is *a new template arriving
/// without one*, which no end-to-end test covers because the test would
/// have to be written alongside the template that forgot.
///
/// It reads the templates out of the source tree rather than the
/// compiled binary, so a form added tomorrow is checked without anyone
/// remembering to extend this file. The layer would turn such a form
/// into a 403 on submit, which is safe but looks like a broken admin.
#[test]
fn every_admin_post_form_renders_a_csrf_token() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admin/templates");
    let mut checked = 0usize;
    let mut missing: Vec<String> = Vec::new();

    for entry in std::fs::read_dir(&dir)
        .expect("read admin templates")
        .flatten()
    {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("html") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned();

        // Each `<form … method="post"` opening, and the slice up to the
        // matching `</form>` — enough to see whether a token is inside
        // that form rather than merely somewhere on the page.
        let mut rest = text.as_str();
        while let Some(i) = rest.find("<form") {
            let after = &rest[i..];
            let end = after.find("</form>").map_or(after.len(), |e| e + 7);
            let block = &after[..end];
            if block.contains("method=\"post\"") || block.contains("method='post'") {
                checked += 1;
                if !block.contains("csrf_input") && !block.contains("_csrf") {
                    missing.push(format!(
                        "{name}: {}",
                        block.lines().next().unwrap_or("").trim()
                    ));
                }
            }
            rest = &after[end.max(1)..];
        }
    }

    assert!(
        checked > 0,
        "found no POST forms in the admin templates — this guard stopped reading \
         what it claims to"
    );
    assert!(
        missing.is_empty(),
        "{} admin POST form(s) render no CSRF token, so submitting them 403s:\n  {}",
        missing.len(),
        missing.join("\n  "),
    );
}

/// #2131 — basic auth rides the browser like a session cookie, so a
/// basic-auth admin refuses a tokenless mutation and renders a token.
#[tokio::test]
async fn a_basic_auth_admin_has_csrf_too() {
    let app = rustango::admin::protect_with_basic_auth(
        rustango::admin::Builder::new(pool().await)
            .admin_prefix("")
            .build(),
        "op",
        "pw",
    );
    // "op:pw"
    let auth = "Basic b3A6cHc=";
    let forged = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/csrf_post")
                .header(header::AUTHORIZATION, auth)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("title=forged"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);

    let form = app
        .oneshot(
            Request::builder()
                .uri("/csrf_post/new")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = csrf_cookies(&form).pop().expect("a GET seeds the cookie");
    let html = axum::body::to_bytes(form.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);
    assert!(
        html.contains(&format!(r#"name="_csrf" value="{cookie}""#)),
        "the form renders the cookie's token: {html}"
    );
}

/// #2131 — an app behind its own cookie auth can add the same protection.
#[tokio::test]
async fn protect_with_csrf_guards_an_app_gated_admin() {
    let app = rustango::admin::protect_with_csrf(
        rustango::admin::Builder::new(pool().await)
            .admin_prefix("")
            .build(),
    );
    let post = |cookie: &str, body: &str| {
        Request::builder()
            .method(Method::POST)
            .uri("/csrf_post")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, cookie.to_owned())
            .body(Body::from(body.to_owned()))
            .unwrap()
    };
    let forged = app.clone().oneshot(post("", "title=forged")).await.unwrap();
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let t = "ffffffffffffffffffffffffffffffff";
    let ok = app
        .oneshot(post(
            &format!("rustango_csrf={t}"),
            &format!("title=ok&_csrf={t}"),
        ))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::SEE_OTHER, "created");
}

/// #1703 — the signed-in admin pages run under a strict CSP.
#[tokio::test]
async fn signed_in_admin_pages_pass_a_strict_csp() {
    let (app, cookie, token) = signed_in().await;
    let app = rustango::testkit::with_strict_csp(app);
    let created = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/csrf_post")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, cookie.clone())
                .body(Body::from(format!("title=one&_csrf={token}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    let mut pages = vec![
        "/",
        "/csrf_post",
        "/csrf_post/new",
        "/csrf_post/1",
        "/csrf_post/1/edit",
        "/__audit",
        "/account/password",
    ];
    if cfg!(feature = "totp") {
        pages.push("/account/totp");
    }
    for uri in pages {
        let req = Request::builder()
            .uri(uri)
            .header(header::COOKIE, cookie.clone())
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        rustango::testkit::assert_strict_csp_page(resp, uri).await;
    }
}

/// #2131 — `protect_with_csrf` around a session admin still sets one
/// token, the one its form renders.
#[tokio::test]
async fn nested_csrf_layers_keep_one_token() {
    let app = rustango::admin::protect_with_csrf(app_with_session_auth(pool().await));
    let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
    // A gated page: both CsrfLayers see it.
    let gated = app.clone().oneshot(get("/csrf_post")).await.unwrap();
    assert_eq!(csrf_cookies(&gated).len(), 1, "{:?}", csrf_cookies(&gated));
    let resp = app.oneshot(get("/login")).await.unwrap();
    let cookies = csrf_cookies(&resp);
    assert_eq!(cookies.len(), 1, "{cookies:?}");
    let html = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);
    assert!(
        html.contains(&format!(r#"value="{}""#, cookies[0])),
        "{html}"
    );
}
