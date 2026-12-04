#![cfg(feature = "postgres")]
//! Live integration test for #67 — the "scaffold an app, see it in
//! admin as a non-superuser" loop that #61–#66 collectively broke.
//!
//! What this catches end-to-end:
//!   - #61: `auto_create_permissions_pool` actually runs (we invoke it
//!     here and assert the seeded codenames exist in
//!     `rustango_permissions`).
//!   - #62: framework models with the default `permissions = true`
//!     produce CRUD codenames so a non-superuser can be granted
//!     `<table>.view` and the admin renders them.
//!   - The full visibility chain: `admin::Builder::with_user_perms`
//!     filters the sidebar exactly to the codenames that were
//!     granted. Models the user can't view stay hidden.
//!
//! Activated when `DATABASE_URL` is set; skips silently otherwise.

#![cfg(feature = "tenancy")]

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use rustango::auth::permissions::{
    assign_role_pool, auto_create_permissions_pool, get_or_create_role_pool, grant_role_perm_pool,
    user_permissions_pool,
};
use rustango::auth::User;
use rustango::sql::sqlx;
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

async fn pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    Some(
        sqlx::PgPool::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("DATABASE_URL is set but unreachable ({url}): {e}")),
    )
}

async fn fresh(pool: &sqlx::PgPool) {
    rustango::migrate::drop_all_pool(&pool.clone().into())
        .await
        .unwrap();
    rustango::migrate::apply_all_pool(&pool.clone().into())
        .await
        .unwrap();
    for t in [
        "rustango_user_permissions",
        "rustango_user_roles",
        "rustango_role_permissions",
        "rustango_roles",
        "rustango_permissions",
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

/// `auto_create_permissions_pool` walks the inventory of registered models
/// and seeds the four CRUD codenames (`{table}.add/change/delete/view`)
/// for every model with the default `permissions = true`. After
/// running it, a known-permissions-enabled framework model
/// (`rustango_users`) must have its codenames in
/// `rustango_permissions`.
#[tokio::test]
async fn auto_create_permissions_seeds_codenames_for_default_models() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    fresh(&pool).await;

    auto_create_permissions_pool(&pool.clone().into())
        .await
        .unwrap();

    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM rustango_permissions WHERE codename = $1")
            .bind("rustango_users.view")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        count, 1,
        "expected `rustango_users.view` to exist after auto_create_permissions_pool"
    );
    // Sanity: all four CRUD verbs land for the same model.
    for action in ["add", "change", "delete", "view"] {
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM rustango_permissions WHERE codename = $1")
                .bind(format!("rustango_users.{action}"))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            n, 1,
            "expected `rustango_users.{action}` codename after auto_create_permissions_pool"
        );
    }
    // #2061: the reserved codenames too, as `auto_create_permissions_pool` seeds.
    for codename in [
        rustango::auth::permissions::ACCESS_ADMIN_CODENAME,
        rustango::orm::audit::VIEW_CODENAME,
    ] {
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM rustango_permissions WHERE codename = $1")
                .bind(codename)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            n, 1,
            "expected `{codename}` after auto_create_permissions_pool"
        );
    }
}

/// End-to-end: a non-superuser whose only granted codename is
/// `rustango_users.view` sees the User model in the sidebar / index
/// AND can hit its list page; models they have no view perm for
/// (e.g. `rustango_roles`) are hidden + 404 on direct access.
///
/// Catches #62 (default `permissions = true`): if a framework model
/// somehow lacked the flag, no codename would exist for it, and a
/// non-superuser could never be granted view — they'd see an empty
/// sidebar regardless of how many roles they were assigned. This
/// test would fail loudly in that case.
#[tokio::test]
async fn non_superuser_with_view_perm_sees_model_in_admin() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    fresh(&pool).await;

    auto_create_permissions_pool(&pool.clone().into())
        .await
        .unwrap();

    // Provision a non-superuser.
    let mut user = User {
        username: format!(
            "vis_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ),
        password_hash: "x".into(),
        // The rest from testkit, so a feature-gated field cannot break the literal.
        ..rustango::testkit::user()
    };
    user.insert(&pool.clone().into()).await.unwrap();
    let user_id = *user.id.get().expect("PK assigned");

    // Role grants `rustango_users.view` only — explicitly NOT
    // `rustango_roles.view`, so we can assert the sidebar
    // filtering really does exclude unviewable models.
    let role_id = get_or_create_role_pool("user_viewer", "Can read users", &pool.clone().into())
        .await
        .unwrap();
    grant_role_perm_pool(role_id, "rustango_users.view", &pool.clone().into())
        .await
        .unwrap();
    assign_role_pool(
        rustango::auth::permissions::UserId::new(user_id),
        role_id,
        &pool.clone().into(),
    )
    .await
    .unwrap();

    let perms = user_permissions_pool(
        rustango::auth::permissions::UserId::new(user_id),
        &pool.clone().into(),
    )
    .await
    .unwrap();
    assert!(
        perms.iter().any(|p| p == "rustango_users.view"),
        "user should have rustango_users.view in effective set; got {perms:?}"
    );
    assert!(
        !perms.iter().any(|p| p == "rustango_roles.view"),
        "user should NOT have rustango_roles.view; got {perms:?}"
    );

    // Build the admin router scoped to this user's perms.
    let app = rustango::admin::Builder::new(pool.clone())
        .with_user_perms(perms.iter().cloned())
        .build();

    // GET admin index → must contain User table link, must NOT
    // contain Role table link.
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = to_bytes(res.into_body(), 1_000_000).await.unwrap();
    let html = String::from_utf8(body.to_vec()).unwrap();

    assert!(
        html.contains("rustango_users"),
        "non-superuser with rustango_users.view should see the User model in the index: {html}"
    );
    // The Role model link should NOT appear because we didn't grant
    // `rustango_roles.view` and the user isn't a superuser.
    assert!(
        !html.contains("href=\"/rustango_roles\""),
        "non-superuser without rustango_roles.view should NOT see Role link in the index: {html}"
    );

    // Direct hit on the allowed table → 200.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/rustango_users")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "GET /rustango_users should succeed for a user holding rustango_users.view"
    );

    // Direct hit on a not-viewable table → 404 (NOT 500). The
    // user shouldn't even know `rustango_roles` exists from this
    // perspective.
    let res = app
        .oneshot(
            Request::builder()
                .uri("/rustango_roles")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::NOT_FOUND,
        "GET /rustango_roles should 404 for a user without rustango_roles.view"
    );
}
