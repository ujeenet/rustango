//! Live test for admin list-view rendering of `#[rustango(generic_fk)]`
//! columns as clickable target links.
//!
//! Seeds a Comment model carrying `(content_type_id, object_pk)`
//! pointing at two different target tables (Post + Article), declares
//! `list_display = "body, content_object"`, then GETs the list page
//! and asserts the `content_object` column renders an `<a href>` for
//! each row.

#![cfg(all(feature = "postgres", feature = "admin"))]

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use rustango::orm::contenttypes;
use rustango::sql::{sqlx, PgPool, Pool};
use rustango::sql::{Auto, FetcherPool as _};
use rustango::testkit::matrix;
use rustango::{admin, Model};
use tower::ServiceExt;

use tokio::sync::Mutex;

fn live_lock() -> &'static Mutex<()> {
    use std::sync::OnceLock;
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

async fn pool() -> Option<PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    Some(
        PgPool::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("DATABASE_URL is set but unreachable ({url}): {e}")),
    )
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "gfklist_post")]
#[rustango(app = "gfklist_blog")]
#[allow(dead_code)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "gfklist_article")]
#[rustango(app = "gfklist_blog")]
#[allow(dead_code)]
pub struct Article {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "gfklist_comment")]
#[rustango(app = "gfklist_blog")]
#[rustango(generic_fk(
    name = "content_object",
    ct_column = "content_type_id",
    pk_column = "object_pk"
))]
// list_display includes the GFK relation by its `name` —
// `content_object` collapses the (ct_column, pk_column) pair into a
// single clickable cell.
#[rustango(admin(list_display = "body, content_object"))]
#[allow(dead_code)]
pub struct Comment {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub content_type_id: i64,
    pub object_pk: i64,
    #[rustango(max_length = 500)]
    pub body: String,
}

/// Its two columns are named other than their fields.
#[derive(Model, Debug, Clone)]
#[rustango(table = "gfklist_note")]
#[rustango(app = "gfklist_blog")]
#[rustango(generic_fk(name = "about", ct_column = "ct_ref", pk_column = "pk_ref"))]
#[rustango(admin(list_display = "body, about"))]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(column = "ct_ref")]
    pub kind_id: i64,
    #[rustango(column = "pk_ref")]
    pub target_id: i64,
    #[rustango(max_length = 500)]
    pub body: String,
}

async fn fresh(pool: &PgPool) {
    let p = Pool::from(pool.clone());
    contenttypes::ensure_seeded(&p).await.unwrap();
    for t in ["gfklist_comment", "gfklist_article", "gfklist_post"] {
        rustango::testkit::sql::query(&format!(r#"DROP TABLE IF EXISTS "{t}" CASCADE"#))
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query(
        r#"CREATE TABLE "gfklist_post" (
               id BIGSERIAL PRIMARY KEY,
               title VARCHAR(200) NOT NULL
           )"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"CREATE TABLE "gfklist_article" (
               id BIGSERIAL PRIMARY KEY,
               title VARCHAR(200) NOT NULL
           )"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"CREATE TABLE "gfklist_comment" (
               id BIGSERIAL PRIMARY KEY,
               content_type_id BIGINT NOT NULL,
               object_pk BIGINT NOT NULL,
               body VARCHAR(500) NOT NULL
           )"#,
    )
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn list_view_renders_gfk_pair_as_single_clickable_cell() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    fresh(&pool).await;
    let p = Pool::from(pool.clone());

    // Seed one Post + one Article.
    let mut post = Post {
        id: Auto::Unset,
        title: "Post target".into(),
    };
    post.save(&p).await.unwrap();
    let post_pk = *post.id.get().unwrap();

    let mut article = Article {
        id: Auto::Unset,
        title: "Article target".into(),
    };
    article.save(&p).await.unwrap();
    let article_pk = *article.id.get().unwrap();

    // Comment 1 → Post, Comment 2 → Article. Uses the typed setter
    // to populate (content_type_id, object_pk).
    let mut c1 = Comment {
        id: Auto::Unset,
        content_type_id: 0,
        object_pk: 0,
        body: "comment on post".into(),
    };
    c1.set_content_object_for::<Post>(&p, post_pk)
        .await
        .unwrap();
    c1.save(&p).await.unwrap();

    let mut c2 = Comment {
        id: Auto::Unset,
        content_type_id: 0,
        object_pk: 0,
        body: "comment on article".into(),
    };
    c2.set_content_object_for::<Article>(&p, article_pk)
        .await
        .unwrap();
    c2.save(&p).await.unwrap();

    // GET the comment list view.
    let app = admin::router(pool.clone());
    let req = Request::builder()
        .uri("/gfklist_comment")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = to_bytes(res.into_body(), 1_000_000).await.unwrap();
    let html = String::from_utf8(body.to_vec()).unwrap();

    // The `content_object` column header is rendered (matches the
    // generic_fk `name`).
    assert!(
        html.contains(r#"<th scope="col">Content object</th>"#),
        "GFK column header missing: {html}"
    );
    // Comment 1 → Post link.
    let post_link = format!(r#"<a href="/__admin/gfklist_post/{post_pk}">"#);
    assert!(
        html.contains(&post_link),
        "Post link missing for comment 1: looked for `{post_link}` in: {html}"
    );
    assert!(
        html.contains(&format!("gfklist_blog.post #{post_pk}")),
        "Post label missing: {html}"
    );
    // Comment 2 → Article link.
    let article_link = format!(r#"<a href="/__admin/gfklist_article/{article_pk}">"#);
    assert!(
        html.contains(&article_link),
        "Article link missing for comment 2: looked for `{article_link}` in: {html}"
    );
    assert!(
        html.contains(&format!("gfklist_blog.article #{article_pk}")),
        "Article label missing: {html}"
    );
    // Neither the raw ct_column nor the raw pk_column should appear as
    // standalone header cells — the GFK declaration folds them into
    // the single `content_object` column.
    assert!(
        !html.contains(">content_type_id<"),
        "raw ct_column header should not render when GFK folds the pair: {html}"
    );
    assert!(
        !html.contains(">object_pk<"),
        "raw pk_column header should not render when GFK folds the pair: {html}"
    );
}

#[tokio::test]
async fn list_view_falls_back_to_placeholder_on_stale_content_type() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    fresh(&pool).await;

    // Insert a comment carrying a ct_id that's NOT seeded — simulates
    // "the source app got uninstalled but the comment row stuck around".
    sqlx::query(
        r#"INSERT INTO "gfklist_comment" (content_type_id, object_pk, body)
           VALUES (999999, 42, 'orphan')"#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let app = admin::router(pool.clone());
    let req = Request::builder()
        .uri("/gfklist_comment")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = to_bytes(res.into_body(), 1_000_000).await.unwrap();
    let html = String::from_utf8(body.to_vec()).unwrap();

    // Stale CT renders as `(ct=N, pk=M)` placeholder, same shape as
    // the admin GFK renderer's fallback.
    assert!(
        html.contains("(ct=999999, pk=42)"),
        "stale-CT fallback missing: {html}"
    );
}

async fn get_html(app: axum::Router, uri: &str) -> String {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "GET {uri}");
    let body = to_bytes(res.into_body(), 1_000_000).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

/// One Comment pointing at a fresh Post; returns `(comment_pk, post_pk)`.
async fn seed_comment_on_post(p: &Pool) -> (i64, i64) {
    let mut post = Post {
        id: Auto::Unset,
        title: "Post target".into(),
    };
    post.save(p).await.unwrap();
    let post_pk = *post.id.get().unwrap();
    let mut c = Comment {
        id: Auto::Unset,
        content_type_id: 0,
        object_pk: 0,
        body: "comment on post".into(),
    };
    c.set_content_object_for::<Post>(p, post_pk).await.unwrap();
    c.save(p).await.unwrap();
    (*c.id.get().unwrap(), post_pk)
}

// The detail page links under the admin prefix, like the list.
#[tokio::test]
async fn detail_view_gfk_link_keeps_admin_prefix() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    fresh(&pool).await;
    let p = Pool::from(pool.clone());
    let (c_pk, post_pk) = seed_comment_on_post(&p).await;

    let html = get_html(
        admin::router(pool.clone()),
        &format!("/gfklist_comment/{c_pk}"),
    )
    .await;
    let link = format!(r#"<a href="/__admin/gfklist_post/{post_pk}">"#);
    assert!(
        html.contains(&link),
        "detail GFK link missing `{link}`: {html}"
    );
}

// A target table the user cannot view gets no label or link.
#[tokio::test]
async fn gfk_target_without_view_perm_is_not_labelled() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    fresh(&pool).await;
    let p = Pool::from(pool.clone());
    let (c_pk, post_pk) = seed_comment_on_post(&p).await;

    for uri in [
        "/gfklist_comment".to_owned(),
        format!("/gfklist_comment/{c_pk}"),
    ] {
        let app = rustango::admin::Builder::new(pool.clone())
            .with_user_perms(["gfklist_comment.view".to_owned()])
            .build();
        let html = get_html(app, &uri).await;
        assert!(
            !html.contains("gfklist_blog.post #") && !html.contains("/gfklist_post/"),
            "{uri}: hidden target labelled or linked: {html}"
        );
        assert!(
            html.contains(&format!("pk={post_pk})")),
            "{uri}: fallback missing: {html}"
        );
    }
}

// A pair whose columns are named other than their fields still links.
#[tokio::test]
async fn a_renamed_gfk_pair_is_linked() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    fresh(&pool).await;
    let p = Pool::from(pool.clone());
    let (_, post_pk) = seed_comment_on_post(&p).await;
    matrix::fresh_table::<Note>(&p).await;
    let kind_id = Comment::objects().fetch(&p).await.expect("comment")[0].content_type_id;
    let mut note = Note {
        id: Auto::Unset,
        kind_id,
        target_id: post_pk,
        body: "n".into(),
    };
    note.save(&p).await.expect("note");
    let link = format!(r#"<a href="/__admin/gfklist_post/{post_pk}">"#);
    for uri in [
        "/gfklist_note".to_owned(),
        format!("/gfklist_note/{}", note.id.get().unwrap()),
    ] {
        let html = get_html(admin::router(pool.clone()), &uri).await;
        assert!(html.contains(&link), "{uri}: no `{link}`: {html}");
    }
}
