#![cfg(feature = "postgres")]
//! Live test for the v0.28 user-roles+permissions panel rendered on
//! the `rustango_users` admin detail page (Step 5 / item #76).
//!
//! Provisions one user, assigns them a role with two granted codenames
//! plus one direct denial, then GETs `/__admin/rustango_users/{id}` and
//! asserts the panel renders the role and the effective codenames.

#![cfg(feature = "tenancy")]

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use rustango::auth::permissions::{
    assign_role, get_or_create_role, grant_role_perm, set_user_perm,
};
use rustango::auth::User;
use rustango::sql::Pool;
use tower::ServiceExt;

use tokio::sync::Mutex;

/// Suite-wide lock. Every test in this file resets the shared PG
/// schema; under cargo's default parallel harness two tests would race
/// on PG's `pg_type_typname_nsp_index` / `pg_class_relname_nsp_index`
/// system-catalog uniques when both try to CREATE/DROP the same table
/// at once.
fn live_lock() -> &'static Mutex<()> {
    use std::sync::OnceLock;
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

async fn pool() -> Option<rustango::sql::PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    Some(
        rustango::sql::PgPool::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("DATABASE_URL is set but unreachable ({url}): {e}")),
    )
}

async fn fresh(pool: &rustango::sql::PgPool) {
    rustango::migrate::drop_all(&pool.clone().into())
        .await
        .unwrap();
    rustango::migrate::apply_all(&pool.clone().into())
        .await
        .unwrap();
    for t in [
        "rustango_user_permissions",
        "rustango_user_roles",
        "rustango_role_permissions",
        "rustango_roles",
    ] {
        rustango::testkit::sql::query(&format!(r#"DROP TABLE IF EXISTS "{t}" CASCADE"#))
            .execute(pool)
            .await
            .unwrap();
    }
    rustango::testkit::migrate_framework(&Pool::Postgres(pool.clone()))
        .await
        .unwrap();
}

#[tokio::test]
async fn user_detail_page_renders_roles_and_effective_perms() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    fresh(&pool).await;

    let mut user = User::new(
        format!(
            "panel_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ),
        "x",
    );
    user.insert(&pool.clone().into()).await.unwrap();
    let user_id = *user.id.get().expect("PK assigned");

    let role_id = get_or_create_role("editor_panel", "Edits content", &pool.clone().into())
        .await
        .unwrap();

    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role_id,
        "post.add",
        &pool.clone().into(),
    )
    .await
    .unwrap();
    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role_id,
        "post.change",
        &pool.clone().into(),
    )
    .await
    .unwrap();
    assign_role(
        rustango::auth::permissions::Grantor::System,
        rustango::auth::permissions::UserId::new(user_id),
        role_id,
        &pool.clone().into(),
    )
    .await
    .unwrap();

    // Direct grant + direct denial — the panel should show the grant
    // and *not* the denied codename even though the role would grant it.
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        rustango::auth::permissions::UserId::new(user_id),
        "comment.add",
        true,
        &pool.clone().into(),
    )
    .await
    .unwrap();
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        rustango::auth::permissions::UserId::new(user_id),
        "post.change",
        false,
        &pool.clone().into(),
    )
    .await
    .unwrap();

    let app = rustango::admin::router(pool.clone());
    let req = Request::builder()
        .uri(format!("/rustango_users/{user_id}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = to_bytes(res.into_body(), 1_000_000).await.unwrap();
    let html = String::from_utf8(body.to_vec()).unwrap();

    // Panel header rendered.
    assert!(
        html.contains("Roles &amp; permissions"),
        "panel header missing: {html}"
    );
    // Role assignment shown.
    assert!(
        html.contains("editor_panel"),
        "role name missing from panel: {html}"
    );
    // Effective grants visible.
    assert!(
        html.contains("post.add"),
        "post.add codename missing from effective perms: {html}"
    );
    assert!(
        html.contains("comment.add"),
        "comment.add direct grant missing from effective perms: {html}"
    );
    // Denied codename suppressed even though role grants it.
    assert!(
        !html.contains(">post.change<"),
        "post.change should be suppressed by direct denial: {html}"
    );
}
