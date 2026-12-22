//! v0.37 slice 7 — end-to-end admin CRUD against a real SQLite pool.
//!
//! Litmus test for v0.37: every fetch site in `admin::*` runs on the
//! tri-dialect `Pool` enum + JSON bridge. This file boots the
//! `admin::router(Pool::Sqlite(...))` in-memory, performs each CRUD
//! verb, and asserts the rendered HTML reflects the database state.
//!
//! Covered routes:
//!   GET  /                         — index lists registered models
//!   GET  /admin_blog_post          — list view with rows
//!   POST /admin_blog_post          — create
//!   GET  /admin_blog_post/:pk      — detail view + computed FK / audit
//!   GET  /admin_blog_post/:pk/edit — edit form (pre-fill)
//!   POST /admin_blog_post/:pk      — update
//!   POST /admin_blog_post/:pk/delete — delete
//!
//! Requires the `sqlite` + `admin` features (no postgres / tenancy).
//! Run with: `cargo test --no-default-features --features sqlite,admin
//!           --test admin_sqlite_live`.

#![cfg(all(feature = "sqlite", feature = "admin"))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use rustango::sql::Pool;
use rustango::Model;
use tower::ServiceExt;

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "admin_blog_post",
    display = "title",
    admin(
        list_display = "title, views, is_published",
        search_fields = "title",
        ordering = "-id",
    )
)]
pub struct AdminBlogPost {
    #[rustango(primary_key)]
    id: rustango::Auto<i64>,
    #[rustango(max_length = 200)]
    title: String,
    views: i64,
    is_published: bool,
}

async fn pool() -> Pool {
    Pool::connect("sqlite::memory:")
        .await
        .expect("sqlite in-memory pool")
}

/// Bootstrap the post table directly so we don't drag the full
/// migrate pipeline into this slim test. SQLite stores bools as
/// integers, hence the `INTEGER NOT NULL` shape (rustango's
/// `is_published: bool` decodes either INTEGER or BOOL columns).
async fn create_table(pool: &Pool) {
    rustango::sql::raw_execute_pool(
        r#"CREATE TABLE IF NOT EXISTS "admin_blog_post" (
            "id"            INTEGER PRIMARY KEY AUTOINCREMENT,
            "title"         TEXT NOT NULL,
            "views"         INTEGER NOT NULL,
            "is_published"  INTEGER NOT NULL
        )"#,
        Vec::new(),
        pool,
    )
    .await
    .expect("create table");
    // Admin edits commit with their audit row (#2060).
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// The trimmed `<dd>` after `<dt>{label}</dt>` on a detail page.
fn detail_value<'a>(body: &'a str, label: &str) -> Option<&'a str> {
    let rest = body.split_once(&format!("<dt>{label}</dt>"))?.1;
    let dd = rest.trim_start().strip_prefix("<dd>")?;
    Some(dd.split_once("</dd>")?.0.trim())
}

#[tokio::test]
async fn index_lists_registered_models_on_sqlite() {
    let pool = pool().await;
    create_table(&pool).await;
    let app = rustango::admin::router(pool);
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(
        body.contains("AdminBlogPost"),
        "missing model name in: {body}"
    );
}

#[tokio::test]
async fn empty_list_view_renders_no_rows_marker() {
    let pool = pool().await;
    create_table(&pool).await;
    let app = rustango::admin::router(pool);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/admin_blog_post")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(body.contains("No rows"), "missing empty marker: {body}");
}

#[tokio::test]
async fn create_then_list_then_detail_round_trips() {
    let pool = pool().await;
    create_table(&pool).await;
    let app = rustango::admin::router(pool.clone());

    // POST /admin_blog_post — create.
    let body = "title=Hello+World&views=42&is_published=on".to_owned();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/admin_blog_post")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::SEE_OTHER || resp.status() == StatusCode::OK,
        "expected redirect after create, got: {}",
        resp.status()
    );

    // GET /admin_blog_post — list shows the row.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin_blog_post")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(
        body.contains("Hello World"),
        "missing title in list: {body}"
    );
    assert!(body.contains("1 row"), "expected exactly 1 row: {body}");

    // GET /admin_blog_post/1 — detail view.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin_blog_post/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(body.contains("Hello World"), "detail missing title: {body}");
    assert_eq!(
        detail_value(&body, "Views"),
        Some("42"),
        "detail missing views=42: {body}"
    );
}

#[tokio::test]
async fn edit_form_prefills_existing_row() {
    let pool = pool().await;
    create_table(&pool).await;
    AdminBlogPost {
        id: rustango::Auto::Set(1),
        title: "Original".into(),
        views: 5,
        is_published: false,
    }
    .insert(&pool)
    .await
    .unwrap();

    let app = rustango::admin::router(pool.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/admin_blog_post/1/edit")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    // `title` renders as a `<textarea>` (maxlength=200 hits the
    // textarea threshold), so the pre-fill is in the body text;
    // `views` renders as `<input value=...>`.
    assert!(
        body.contains(">Original</textarea>"),
        "edit form should pre-fill title: {body}"
    );
    assert!(
        body.contains(r#"value="5""#),
        "edit form should pre-fill views: {body}"
    );
}

#[tokio::test]
async fn update_submit_persists_change() {
    let pool = pool().await;
    create_table(&pool).await;
    AdminBlogPost {
        id: rustango::Auto::Set(1),
        title: "Before".into(),
        views: 0,
        is_published: false,
    }
    .insert(&pool)
    .await
    .unwrap();

    let app = rustango::admin::router(pool.clone());
    let body = "title=After&views=99&is_published=on".to_owned();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/admin_blog_post/1")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::SEE_OTHER || resp.status() == StatusCode::OK,
        "expected redirect after update, got: {}",
        resp.status()
    );

    // Detail should reflect the new state.
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/admin_blog_post/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_string(resp).await;
    assert!(body.contains("After"), "missing updated title: {body}");
    assert_eq!(
        detail_value(&body, "Views"),
        Some("99"),
        "missing updated views: {body}"
    );
}

#[tokio::test]
async fn delete_submit_removes_row() {
    let pool = pool().await;
    create_table(&pool).await;
    AdminBlogPost {
        id: rustango::Auto::Set(1),
        title: "Doomed".into(),
        views: 0,
        is_published: false,
    }
    .insert(&pool)
    .await
    .unwrap();

    let app = rustango::admin::router(pool.clone());
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/admin_blog_post/1/delete")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::SEE_OTHER || resp.status() == StatusCode::OK,
        "expected redirect after delete, got: {}",
        resp.status()
    );

    // List should show "no rows".
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/admin_blog_post")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_string(resp).await;
    assert!(body.contains("No rows"), "row not removed: {body}");
}

#[tokio::test]
async fn list_view_search_filters_results() {
    let pool = pool().await;
    create_table(&pool).await;
    for (id, title) in [(1_i64, "Hello world"), (2, "Goodbye world"), (3, "Other")] {
        AdminBlogPost {
            id: rustango::Auto::Set(id),
            title: title.into(),
            views: 0,
            is_published: false,
        }
        .insert(&pool)
        .await
        .unwrap();
    }

    let app = rustango::admin::router(pool);
    // First verify the list works without search (regression guard
    // — slice 3 should already cover this but easier to debug if a
    // future change breaks it).
    let resp_all = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin_blog_post")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body_all = body_string(resp_all).await;
    assert!(body_all.contains("Hello world"));
    assert!(body_all.contains("Other"));

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/admin_blog_post?q=world")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = body_string(resp).await;
    assert_eq!(status, StatusCode::OK, "search failed: {body}");
    assert!(body.contains("Hello world"), "missing match: {body}");
    assert!(body.contains("Goodbye world"), "missing match: {body}");
    assert!(
        !body.contains(">Other<"),
        "non-match leaked through: {body}"
    );
}

async fn get(app: &axum::Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// A save redirects with a fixed toast code and the next page shows the
/// toast; a crafted code shows nothing.
#[tokio::test]
async fn a_write_redirect_shows_a_toast_on_the_next_page() {
    let pool = pool().await;
    create_table(&pool).await;
    let app = rustango::admin::router(pool);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/admin_blog_post")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("title=Toast&views=1"))
                .unwrap(),
        )
        .await
        .unwrap();
    let to = resp.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(to, "/__admin/admin_blog_post?_notice=created");
    let (status, _, body) = get(&app, to.strip_prefix("/__admin").unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"class="toast-stack""#), "{body}");
    assert!(body.contains("Created."), "{body}");
    assert!(body.contains("1 row"), "the code is not a filter: {body}");
    let (_, _, body) = get(&app, "/admin_blog_post?_notice=%3Cb%3E").await;
    assert!(!body.contains(r#"class="toast-stack""#), "{body}");
}

/// Every admin page fits a phone and loads the same-origin stylesheet,
/// which the admin serves with its fonts.
#[tokio::test]
async fn pages_have_a_viewport_and_the_stylesheet_is_served() {
    let pool = pool().await;
    create_table(&pool).await;
    let app = rustango::admin::router(pool);
    let mut css_url = String::new();
    for uri in ["/", "/admin_blog_post", "/admin_blog_post/new", "/__docs"] {
        let (status, _, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(body.contains(r#"<meta name="viewport""#), "{uri}: {body}");
        // `router` links under its `/__admin` mount; the router itself serves `/`.
        let start = body
            .find("/__admin/__static__/theme.css?v=")
            .expect("stylesheet link");
        let end = start + body[start..].find('"').unwrap();
        css_url = body[start + "/__admin".len()..end].to_owned();
    }
    let (status, headers, css) = get(&app, &css_url).await;
    assert_eq!(status, StatusCode::OK, "{css_url}");
    assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
    assert!(css.contains("@font-face"));
    let (status, headers, _) = get(&app, "/__static__/fonts/InstrumentSans-latin.var.woff2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "font/woff2");
    let (status, _, licence) = get(&app, "/__static__/fonts/OFL.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert!(licence.contains("SIL OPEN FONT LICENSE"));
}

/// The brand colour reaches the admin as the one `--rg-brand` token.
#[tokio::test]
async fn the_brand_colour_tints_the_admin() {
    let pool = pool().await;
    create_table(&pool).await;
    let app = rustango::admin::Builder::new(pool)
        .admin_prefix("")
        .primary_color("#2C6FB0")
        .build();
    let (_, _, body) = get(&app, "/").await;
    assert!(body.contains(":root { --rg-brand: #2c6fb0; }"), "{body}");
    // Signed-in pages name the version; the login page does not.
    assert!(body.contains(env!("CARGO_PKG_VERSION")), "{body}");
}

/// The sign-in page lists only facts from config, and no version.
#[tokio::test]
async fn the_login_page_shows_config_facts_and_no_version() {
    let pool = pool().await;
    create_table(&pool).await;
    let app = rustango::admin::Builder::new(pool)
        .admin_prefix("")
        .secure_cookies(true)
        .with_session_auth(rustango::auth::signed_cookie::SessionSecret::from_bytes(
            vec![7u8; 32],
        ))
        .build();
    let (status, _, body) = get(&app, "/login").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"<meta name="viewport""#), "{body}");
    assert!(body.contains("HttpOnly · SameSite=Lax · Secure"), "{body}");
    assert!(!body.contains("TLS"), "{body}");
    assert!(
        !body.contains(env!("CARGO_PKG_VERSION")),
        "version leaked: {body}"
    );
}

/// The changelist reads like a product: sentence-case headers, numbers on
/// the right, bools as icons with a word, chips that drop one filter, and
/// a pager that says which rows are shown.
#[tokio::test]
async fn the_changelist_has_labels_icons_chips_and_a_row_range() {
    let pool = pool().await;
    create_table(&pool).await;
    for (i, title) in ["Alpha", "Beta", "Gamma"].iter().enumerate() {
        AdminBlogPost {
            id: rustango::Auto::Set(i as i64 + 1),
            title: (*title).into(),
            views: i as i64 * 10,
            is_published: i % 2 == 0,
        }
        .insert(&pool)
        .await
        .unwrap();
    }
    let app = rustango::admin::router(pool);
    let (status, _, body) = get(&app, "/admin_blog_post?q=a").await;
    assert_eq!(status, StatusCode::OK);
    for (class, name, label) in [
        ("", "is_published", "Is published"),
        (r#" class="num""#, "views", "Views"),
    ] {
        let th = format!(
            r#"<th{class} scope="col"><a class="th-sort" href="/__admin/admin_blog_post?q=a&sort={name}" title="Sort ascending">{label}<svg"#
        );
        assert!(body.contains(&th), "{th}: {body}");
    }
    assert!(
        body.contains(r#"data-label="Views" class="num">"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<span class="sr-only">Yes</span>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"class="chip-x" href="/__admin/admin_blog_post""#),
        "{body}"
    );
    assert!(
        body.contains("Showing <b>1&ndash;3</b> of <b>3</b>"),
        "{body}"
    );
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "admin_cap_item",
    display = "name",
    admin(list_display = "name, kind, is_on", list_filter = "kind, is_on, name")
)]
pub struct AdminCapItem {
    #[rustango(primary_key)]
    id: rustango::Auto<i64>,
    #[rustango(max_length = 40)]
    name: String,
    #[rustango(max_length = 16, choices = "new:New, used:Used")]
    kind: String,
    is_on: bool,
}

/// Past the count cap the list never counts the whole table: "5+ rows", no
/// last page, and facets list schema values without counts.
#[tokio::test]
async fn a_table_past_the_count_cap_shows_a_lower_bound() {
    let pool = pool().await;
    rustango::sql::raw_execute_pool(
        r#"CREATE TABLE "admin_cap_item" (
            "id" INTEGER PRIMARY KEY AUTOINCREMENT, "name" TEXT NOT NULL,
            "kind" TEXT NOT NULL, "is_on" INTEGER NOT NULL)"#,
        Vec::new(),
        &pool,
    )
    .await
    .unwrap();
    for i in 0..7_i64 {
        AdminCapItem {
            id: rustango::Auto::Set(i + 1),
            name: format!("item{i}"),
            kind: if i % 2 == 0 { "new" } else { "used" }.into(),
            is_on: i % 3 == 0,
        }
        .insert(&pool)
        .await
        .unwrap();
    }
    let capped = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .count_cap(5)
        .build();
    let (status, _, body) = get(&capped, "/admin_cap_item").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<span>5+ rows</span>"), "{body}");
    assert!(body.contains("<span>Page 1</span>"), "open pager: {body}");
    assert!(!body.contains(" of <b>"), "no last page: {body}");
    // One page of 7 rows: no next page, found without a count.
    assert!(
        body.contains(r#"<span class="disabled">next &rarr;</span>"#),
        "{body}"
    );
    // Schema values, no counts; a plain text column has no facet.
    assert!(
        body.contains("<h4>Kind</h4>") && body.contains("<h4>Is on</h4>"),
        "{body}"
    );
    assert!(!body.contains("<h4>Name</h4>"), "{body}");
    assert!(body.contains(">Used</a>"), "{body}");
    assert!(!body.contains(r#"<span class="count">"#), "{body}");
    // Under the cap the total is exact and facets count.
    let exact = rustango::admin::Builder::new(pool).admin_prefix("").build();
    let (_, _, body) = get(&exact, "/admin_cap_item").await;
    assert!(body.contains("<span>7 rows</span>"), "{body}");
    assert!(
        body.contains("Showing <b>1&ndash;7</b> of <b>7</b>"),
        "{body}"
    );
    assert!(body.contains(r#"<span class="count">4</span>"#), "{body}");
}

/// The project's theme CSS loads after the built-in theme, from the
/// admin's own static path.
#[tokio::test]
async fn the_theme_override_loads_after_the_theme() {
    let pool = pool().await;
    create_table(&pool).await;
    let app = rustango::admin::Builder::new(pool)
        .admin_prefix("")
        .theme_css(":root { --rg-r2: 0px; }")
        .build();
    let (_, _, body) = get(&app, "/").await;
    let theme = body
        .find(r#"href="/__static__/theme.css?v="#)
        .expect("theme link");
    let at = body
        .find(r#"href="/__static__/theme-override.css?v="#)
        .expect("override link");
    assert!(theme < at, "the override comes after the theme: {body}");
    let start = at + r#"href=""#.len();
    let url = &body[start..start + body[start..].find('"').unwrap()];
    let (status, _, css) = get(&app, url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(css, ":root { --rg-r2: 0px; }");
    rustango::theme::set_css("").unwrap();
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "admin_form_item", display = "short_name")]
pub struct AdminFormItem {
    #[rustango(primary_key)]
    id: rustango::Auto<i64>,
    #[rustango(max_length = 20)]
    short_name: String,
    #[rustango(max_length = 60)]
    note: Option<String>,
    count: i64,
}

/// The text from `<label for="{name}">` to the end of its field head.
fn field_head<'a>(body: &'a str, name: &str) -> &'a str {
    let start = body
        .find(&format!(r#"<label for="{name}">"#))
        .expect("label");
    let rest = &body[start..];
    &rest[..rest.find("</div>").expect("field head end")]
}

/// The change form lays fields on a grid with human labels, marks only the
/// optional ones, and puts Delete in the save bar; the detail page names
/// the row in a side panel.
#[tokio::test]
async fn the_change_form_marks_optional_fields_and_offers_delete() {
    let pool = pool().await;
    rustango::sql::raw_execute_pool(
        r#"CREATE TABLE "admin_form_item" (
            "id" INTEGER PRIMARY KEY AUTOINCREMENT, "short_name" TEXT NOT NULL,
            "note" TEXT NULL, "count" INTEGER NOT NULL)"#,
        Vec::new(),
        &pool,
    )
    .await
    .unwrap();
    AdminFormItem {
        id: rustango::Auto::Set(1),
        short_name: "kettle".into(),
        note: None,
        count: 3,
    }
    .insert(&pool)
    .await
    .unwrap();
    let app = rustango::admin::Builder::new(pool).admin_prefix("").build();

    let (status, _, body) = get(&app, "/admin_form_item/1/edit").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<label for="short_name">Short name</label>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<div class="field f-2">"#),
        "a 20-char field is narrow: {body}"
    );
    assert!(field_head(&body, "note").contains("Optional"), "{body}");
    assert!(
        !field_head(&body, "short_name").contains("Optional"),
        "{body}"
    );
    assert!(!field_head(&body, "count").contains("Optional"), "{body}");
    assert!(body.contains(r#"form="delete-form""#), "{body}");
    assert!(
        body.contains(r#"<form id="delete-form" method="post" class="inline-form" action="/admin_form_item/1/delete""#),
        "{body}"
    );
    // A new row has nothing to delete.
    let (_, _, body) = get(&app, "/admin_form_item/new").await;
    assert!(!body.contains("delete-form"), "{body}");

    let (_, _, body) = get(&app, "/admin_form_item/1").await;
    assert!(
        body.contains(r#"<dt>Table</dt><dd class="mono">admin_form_item</dd>"#),
        "{body}"
    );
    assert!(body.contains("<dt>Short name</dt>"), "{body}");
}

/// The home page lists the project's models first and folds the
/// framework's own tables below them; the sidebar folds them too.
#[tokio::test]
async fn the_home_page_folds_the_framework_tables() {
    let pool = pool().await;
    create_table(&pool).await;
    let app = rustango::admin::Builder::new(pool).admin_prefix("").build();
    let (_, _, body) = get(&app, "/").await;
    let main = &body[body.find(r#"class="index-main""#).expect("index")..];
    let project = main
        .find(r#"href="/admin_blog_post""#)
        .expect("project model");
    let fold = main
        .find(r#"<details class="card app-card framework-tables">"#)
        .expect("fold");
    let audit = main
        .find(r#"href="/rustango_audit_log""#)
        .expect("framework model");
    assert!(project < fold && fold < audit, "{main}");
    assert!(
        body.contains(r#"<details class="nav-fold" data-rustango-nav-fold>"#),
        "{body}"
    );
    // On a framework table's own page the sidebar fold opens.
    let (_, _, body) = get(&app, "/rustango_audit_log").await;
    assert!(
        body.contains(r#"<details class="nav-fold" data-rustango-nav-fold open>"#),
        "{body}"
    );
}
