//! Issue #363 — `register_admin_view!` adds a per-model
//! custom URL route to the admin Builder. This verifies the
//! end-to-end wiring: handler reaches HTTP, runs the handler body,
//! returns the response intact.
//!
//! Suffix-collision skip + handler routing both observable from a
//! single test app — one registered view that should mount, one
//! registered view whose suffix collides with `new` (built-in
//! route) that should be silently dropped, and one verb mismatch
//! that should return 405.

#![cfg(all(feature = "sqlite", feature = "admin", feature = "tenancy"))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use rustango::sql::Pool;
use rustango::Model;
use tower::ServiceExt;

#[derive(Model, Debug, Clone)]
#[rustango(table = "cv_post", display = "title")]
#[allow(dead_code)]
pub struct CvPost {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

// Mounted GET route — should be reachable at /cv_post/duplicate.
rustango::register_admin_view!(
    "cv_post",
    "duplicate",
    Method::GET,
    "Duplicate",
    |_pool, _req| async move {
        use axum::response::{Html, IntoResponse};
        Html("<p>duplicated cv_post</p>").into_response()
    },
);

// Suffix collision — `new` is reserved for the framework's
// create-form route. Registration should be silently skipped at
// build-time (with a tracing warning). The Builder should NOT
// overwrite the built-in handler; GET /cv_post/new should still
// return the framework's create form.
rustango::register_admin_view!(
    "cv_post",
    "new",
    Method::GET,
    "Collides with built-in /new",
    |_pool, _req| async move {
        use axum::response::{Html, IntoResponse};
        Html("<p>this handler should never run</p>").into_response()
    },
);

// POST handler — different verb on the SAME path tests method routing.
rustango::register_admin_view!(
    "cv_post",
    "duplicate",
    Method::POST,
    "Duplicate (POST)",
    |_pool, _req| async move {
        use axum::response::IntoResponse;
        (StatusCode::ACCEPTED, "post-duplicate ran").into_response()
    },
);

fn build_app(pool: Pool) -> axum::Router {
    rustango::admin::Builder::new(pool).admin_prefix("").build()
}

async fn fresh_pool() -> Pool {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::sql::raw_execute_pool(
        r#"CREATE TABLE "cv_post" (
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

async fn fetch(app: axum::Router, method: Method, uri: &str) -> (StatusCode, String) {
    let resp = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    (status, body)
}

#[tokio::test]
async fn custom_get_view_handler_runs() {
    let pool = fresh_pool().await;
    let (status, body) = fetch(build_app(pool), Method::GET, "/cv_post/duplicate").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("duplicated cv_post"),
        "handler body should be returned, got: {body}"
    );
}

#[tokio::test]
async fn custom_post_view_handler_runs_on_same_path() {
    let pool = fresh_pool().await;
    let (status, body) = fetch(build_app(pool), Method::POST, "/cv_post/duplicate").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(body.contains("post-duplicate ran"), "got: {body}");
}

#[tokio::test]
async fn reserved_suffix_does_not_overwrite_builtin_new() {
    // Sanity: registering a view at suffix `new` is silently
    // dropped. The framework's built-in `/cv_post/new` (the
    // create form) should still render its own page.
    let pool = fresh_pool().await;
    let (status, body) = fetch(build_app(pool), Method::GET, "/cv_post/new").await;
    assert_eq!(status, StatusCode::OK);
    // The framework's create form contains a form element, NOT
    // the user-supplied marker.
    assert!(
        !body.contains("this handler should never run"),
        "reserved-suffix view leaked into built-in /new route"
    );
    // Sanity — should look like a create form (has the title
    // input or a fieldset). Check for `<form` which the framework
    // always emits.
    assert!(
        body.contains("<form"),
        "built-in /new should still render the framework's create form"
    );
}

#[tokio::test]
async fn unmounted_verb_returns_405() {
    // PATCH was never registered for /duplicate — both registered
    // handlers are GET + POST. axum responds with 405 for an
    // unmatched method on a known path.
    let pool = fresh_pool().await;
    let (status, _) = fetch(build_app(pool), Method::PATCH, "/cv_post/duplicate").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

rustango::register_admin_view!(
    "cv_post",
    "publish",
    Method::POST,
    "Publish",
    |_pool, _req| async move {
        use axum::response::IntoResponse;
        (StatusCode::ACCEPTED, "published").into_response()
    },
    perm = "publish",
);

fn app_with_perms(pool: Pool, perms: &[&str]) -> axum::Router {
    rustango::admin::Builder::new(pool)
        .admin_prefix("")
        .with_user_perms(perms.iter().map(|p| (*p).to_owned()))
        .build()
}

/// A view-only user may GET a custom view but not POST one (#1862).
#[tokio::test]
async fn custom_post_view_needs_change() {
    let pool = fresh_pool().await;
    let view_only = || app_with_perms(pool.clone(), &["cv_post.view"]);
    let (status, _) = fetch(view_only(), Method::GET, "/cv_post/duplicate").await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = fetch(view_only(), Method::POST, "/cv_post/duplicate").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let editor = app_with_perms(pool.clone(), &["cv_post.view", "cv_post.change"]);
    let (status, _) = fetch(editor, Method::POST, "/cv_post/duplicate").await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

/// `perm = "publish"` requires `cv_post.publish`, not `change`.
#[tokio::test]
async fn custom_view_declares_its_codename() {
    let pool = fresh_pool().await;
    let editor = app_with_perms(pool.clone(), &["cv_post.view", "cv_post.change"]);
    let (status, _) = fetch(editor, Method::POST, "/cv_post/publish").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let publisher = app_with_perms(pool, &["cv_post.view", "cv_post.publish"]);
    let (status, body) = fetch(publisher, Method::POST, "/cv_post/publish").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

/// No perm set is a superuser, who holds a declared codename too.
#[tokio::test]
async fn declared_codename_passes_without_a_perm_set() {
    let pool = fresh_pool().await;
    let (status, body) = fetch(build_app(pool.clone()), Method::POST, "/cv_post/publish").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let viewer = app_with_perms(pool, &["cv_post.view"]);
    let (status, _) = fetch(viewer, Method::POST, "/cv_post/publish").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a perm set without it");
}

/// A read-only admin without `with_user_perms` still runs a POST view.
#[tokio::test]
async fn read_only_admin_without_perms_runs_post_views() {
    let pool = fresh_pool().await;
    let app = rustango::admin::Builder::new(pool)
        .admin_prefix("")
        .read_only_all()
        .build();
    let (status, body) = fetch(app, Method::POST, "/cv_post/duplicate").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

// Unsupported method: mounted as GET, so it needs `view`.
rustango::register_admin_view!(
    "cv_post",
    "peek",
    Method::OPTIONS,
    "Peek",
    |_pool, _req| async move {
        use axum::response::IntoResponse;
        (StatusCode::OK, "peeked").into_response()
    },
);

/// A view declared with an unsupported method is a GET and needs `view`.
#[tokio::test]
async fn unsupported_method_view_needs_view() {
    let pool = fresh_pool().await;
    let view_only = app_with_perms(pool, &["cv_post.view"]);
    let (status, body) = fetch(view_only, Method::GET, "/cv_post/peek").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn framed(_pool: Pool, req: Request<Body>) -> axum::response::Response {
    use axum::response::IntoResponse;
    use rustango::admin::{AdminCrumb, AdminHtml, AdminPage, AdminViewCtx};
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return (StatusCode::FORBIDDEN, "no admin request").into_response();
    };
    let body = AdminHtml::trusted("<form id=\"mine\">")
        .push(ctx.csrf_input())
        .push(AdminHtml::text("<b>data</b>"))
        .push(AdminHtml::trusted(format!(
            "</form><i>nonce={} change={} unserved={}</i>",
            ctx.csp_nonce(),
            ctx.holds("cv_post", "change"),
            ctx.holds("rustango_admin_users", "export"),
        )));
    ctx.render(
        AdminPage::new("<script>title", body)
            .with_subtitle("a <sub>".to_owned())
            .with_crumbs(vec![AdminCrumb::new("Posts & more", ctx.url("/cv_post"))])
            .with_status(StatusCode::UNPROCESSABLE_ENTITY),
    )
}

rustango::register_admin_view!("cv_post", "framed", Method::GET, "Framed", framed);

/// The body sits in the admin frame: sidebar, brand, crumbs, notice, token
/// and nonce; only the markup the view vouched for is not escaped.
#[tokio::test]
async fn a_view_renders_inside_the_admin_frame() {
    use rustango::middleware::csp_nonce::{CspNonceLayer, CspNonceRouterExt as _};
    let app = rustango::admin::Builder::new(fresh_pool().await)
        .title("Frame Brand")
        .admin_prefix("/back")
        .with_session_auth(rustango::auth::signed_cookie::SessionSecret::from_bytes(
            vec![3u8; 32],
        ))
        .build();
    // Without a login the gate answers, not the view.
    let (status, body) = fetch(app, Method::GET, "/cv_post/framed").await;
    assert_ne!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!body.contains("id=\"mine\""), "{body}");

    let app = rustango::admin::Builder::new(fresh_pool().await)
        .title("Frame Brand")
        .admin_prefix("/back")
        .build()
        .csp_nonce(CspNonceLayer::new());
    let (status, body) = fetch(app, Method::GET, "/cv_post/framed?_notice=saved").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    for want in [
        "Frame Brand",
        "data-rustango-nav-filter",
        "Changes saved.",
        "<form id=\"mine\">",
        "&lt;b&gt;data&lt;",
        "&lt;script&gt;title",
        "a &lt;sub&gt;",
        "Posts &amp; more",
        "change=true unserved=false",
    ] {
        assert!(body.contains(want), "{want} missing: {body}");
    }
    assert!(!body.contains("<script>title"), "{body}");
    let nonce = body
        .split("<i>nonce=")
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .unwrap();
    assert!(!nonce.is_empty(), "no nonce: {body}");
    assert!(
        body.contains(&format!("<script nonce=\"{nonce}\"")),
        "another nonce than the frame's: {body}"
    );
}

/// A read-only table refuses `change` to everyone, in the view too.
#[tokio::test]
async fn a_view_sees_the_read_only_flag() {
    let app = rustango::admin::Builder::new(fresh_pool().await)
        .admin_prefix("")
        .read_only_all()
        .build();
    let (_, body) = fetch(app, Method::GET, "/cv_post/framed").await;
    assert!(body.contains("change=false"), "{body}");
}

/// The same handler on a plain route has no context, so it renders nothing.
#[tokio::test]
async fn outside_the_admin_there_is_no_frame() {
    let pool = fresh_pool().await;
    let app = axum::Router::new().route(
        "/cv_post/framed",
        axum::routing::get(move |req: Request<Body>| framed(pool, req)),
    );
    let (status, body) = fetch(app, Method::GET, "/cv_post/framed").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, "no admin request");
}

/// Closed to the generic pages, with no page of its own for the list.
#[derive(Model, Debug, Clone)]
#[rustango(table = "cv_pageless", access = "own_pages")]
#[allow(dead_code)]
pub struct Pageless {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
}

/// With no page at `""` there is no link to a page that is not there.
#[tokio::test]
async fn an_own_pages_table_without_a_page_has_no_link() {
    let app = build_app(fresh_pool().await);
    let (status, home) = fetch(app.clone(), Method::GET, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(home.contains(r#"href="/cv_post""#), "{home}");
    assert!(!home.contains("/cv_pageless"), "{home}");
    let (status, _) = fetch(app, Method::GET, "/cv_pageless").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "cv_named",
    verbose_name = "Waffle iron",
    verbose_name_plural = "Waffle irons"
)]
#[allow(dead_code)]
pub struct Named {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
}

/// The sidebar names a model as the home page does.
#[tokio::test]
async fn the_sidebar_uses_the_readable_name() {
    let app = build_app(fresh_pool().await);
    let (_, page) = fetch(app, Method::GET, "/cv_post").await;
    let link = page.split(r#"href="/cv_named""#).nth(1).expect("its link");
    let link = link.split("</a>").next().unwrap();
    assert!(link.ends_with("Waffle irons"), "{link}");
}
