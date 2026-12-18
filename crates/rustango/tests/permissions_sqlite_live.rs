#![allow(irrefutable_let_patterns)] // Pool enum is single-variant in sqlite-only builds; pattern is refutable on multi-backend builds.
//! Live integration tests for the tri-dialect `permissions::*_pool`
//! family on SQLite — proves slice 25's new `_pool` companions
//! (`has_perm`, `has_any_perm`, `has_all_perms`,
//! `grant_role_perm`, `revoke_role_perm`,
//! `set_user_perm`, `clear_user_perm`,
//! `create_role`, `get_or_create_role`, `assign_role`,
//! `remove_role`, `user_roles`, `user_permissions`,
//! `user_roles_qs`, `ensure_tables`, and the typed
//! `*_for_model_pool` facade) actually work end-to-end on SQLite
//! instead of just compiling.

#![cfg(all(feature = "sqlite", feature = "tenancy"))]

use rustango::auth::permissions::{
    assign_role, clear_user_perm, create_role, get_or_create_role, grant_role_perm, has_all_perms,
    has_any_perm, has_perm, remove_role, revoke_role_perm, set_user_perm, user_permissions,
    user_roles, user_roles_qs, UserId,
};
use rustango::sql::{sqlx, Auto, Pool};
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "perm_sqlite_blog_post")]
#[rustango(app = "perm_sqlite_blog")]
#[allow(dead_code)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

async fn sqlite_pool() -> Pool {
    let p = rustango::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("sqlite memory pool");
    let pool = Pool::Sqlite(p);
    // The full framework schema (rustango_users + roles/permissions/join
    // tables with their composite-unique indexes) via the real migration
    // path — same as provisioning builds it.
    rustango::testkit::migrate_framework(&pool)
        .await
        .expect("migrate framework schema");
    pool
}

async fn make_user(pool: &Pool, name: &str) -> UserId {
    let Pool::Sqlite(sq) = pool else {
        unreachable!()
    };
    sqlx::query(
        "INSERT INTO rustango_users (username, password_hash, is_superuser, active, created_at) \
         VALUES (?, '', 0, 1, datetime('now'))",
    )
    .bind(name)
    .execute(sq)
    .await
    .expect("insert user");
    let (id,): (i64,) = sqlx::query_as("SELECT id FROM rustango_users WHERE username = ?")
        .bind(name)
        .fetch_one(sq)
        .await
        .expect("fetch id");
    UserId::new(id)
}

#[tokio::test]
async fn has_perm_pool_returns_false_when_no_grant() {
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "alice_none").await;
    let ok = has_perm(uid, "perm_sqlite_blog_post.change", &pool)
        .await
        .expect("has_perm");
    assert!(!ok, "user without any role should have no perms");
}

#[tokio::test]
async fn role_grant_flows_to_has_perm_pool() {
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "bob_editor").await;
    let role_id = create_role("editor", "Edits posts", &pool)
        .await
        .expect("create_role");
    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role_id,
        "perm_sqlite_blog_post.change",
        &pool,
    )
    .await
    .expect("grant_role_perm");
    assign_role(
        rustango::auth::permissions::Grantor::System,
        uid,
        role_id,
        &pool,
    )
    .await
    .expect("assign_role");
    let ok = has_perm(uid, "perm_sqlite_blog_post.change", &pool)
        .await
        .expect("has_perm");
    assert!(ok, "user with editor role should have post.change");

    // Revoke + re-check.
    revoke_role_perm(
        rustango::auth::permissions::Grantor::System,
        role_id,
        "perm_sqlite_blog_post.change",
        &pool,
    )
    .await
    .expect("revoke_role_perm");
    let ok = has_perm(uid, "perm_sqlite_blog_post.change", &pool)
        .await
        .expect("has_perm after revoke");
    assert!(!ok, "after revoke the user should lose the perm");
}

#[tokio::test]
async fn deactivated_user_with_role_grant_has_no_perm() {
    // Audit P3 — a user with a genuine role grant who is then
    // deactivated must NOT pass has_perm: the grant branches now
    // filter `active`, so the permission primitive is safe even for
    // callers that don't active-check first.
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "carol_fired").await;
    let role_id = create_role("ed2", "Edits", &pool)
        .await
        .expect("create_role");
    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role_id,
        "perm_sqlite_blog_post.change",
        &pool,
    )
    .await
    .expect("grant_role_perm");
    assign_role(
        rustango::auth::permissions::Grantor::System,
        uid,
        role_id,
        &pool,
    )
    .await
    .expect("assign_role");
    // While active, the grant flows through.
    assert!(has_perm(uid, "perm_sqlite_blog_post.change", &pool)
        .await
        .expect("has_perm active"));

    // Deactivate the account.
    let Pool::Sqlite(sq) = &pool else {
        unreachable!()
    };
    sqlx::query("UPDATE rustango_users SET active = 0 WHERE id = ?")
        .bind(uid.get())
        .execute(sq)
        .await
        .expect("deactivate");

    // The role grant must no longer authorize.
    let ok = has_perm(uid, "perm_sqlite_blog_post.change", &pool)
        .await
        .expect("has_perm inactive");
    assert!(!ok, "deactivated user must lose role-granted perm (P3)");
}

#[tokio::test]
async fn has_any_perm_pool_short_circuits_on_first_hit() {
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "carol_partial").await;
    let role_id = create_role("partial", "", &pool)
        .await
        .expect("create_role");
    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role_id,
        "perm_sqlite_blog_post.view",
        &pool,
    )
    .await
    .expect("grant_role_perm");
    assign_role(
        rustango::auth::permissions::Grantor::System,
        uid,
        role_id,
        &pool,
    )
    .await
    .expect("assign_role");
    let ok = has_any_perm(
        uid,
        &["perm_sqlite_blog_post.delete", "perm_sqlite_blog_post.view"],
        &pool,
    )
    .await
    .expect("has_any_perm");
    assert!(ok, "should hit on post.view (second slot)");

    let none = has_any_perm(
        uid,
        &["perm_sqlite_blog_post.delete", "perm_sqlite_blog_post.add"],
        &pool,
    )
    .await
    .expect("has_any_perm none");
    assert!(!none, "no granted codename in list — should be false");
}

#[tokio::test]
async fn has_all_perms_pool_returns_true_only_when_every_codename_granted() {
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "dave_admin").await;
    let role_id = create_role("admin", "", &pool).await.expect("create_role");
    for action in ["add", "change", "delete", "view"] {
        let codename = format!("perm_sqlite_blog_post.{action}");
        grant_role_perm(
            rustango::auth::permissions::Grantor::System,
            role_id,
            &codename,
            &pool,
        )
        .await
        .expect("grant_role_perm");
    }
    assign_role(
        rustango::auth::permissions::Grantor::System,
        uid,
        role_id,
        &pool,
    )
    .await
    .expect("assign_role");
    let all = has_all_perms(
        uid,
        &[
            "perm_sqlite_blog_post.add",
            "perm_sqlite_blog_post.change",
            "perm_sqlite_blog_post.view",
        ],
        &pool,
    )
    .await
    .expect("has_all_perms");
    assert!(all, "admin role grants all four CRUD codenames");

    // Add a codename the user does NOT have.
    let partial = has_all_perms(
        uid,
        &[
            "perm_sqlite_blog_post.change",
            "perm_sqlite_blog_post.export",
        ],
        &pool,
    )
    .await
    .expect("has_all_perms partial");
    assert!(!partial, "missing one codename should fail the check");
}

#[tokio::test]
async fn get_or_create_role_pool_is_idempotent() {
    let pool = sqlite_pool().await;
    let id1 = get_or_create_role("auditor", "Read-only", &pool)
        .await
        .expect("first call");
    let id2 = get_or_create_role("auditor", "doesn't matter", &pool)
        .await
        .expect("second call");
    assert_eq!(id1, id2, "second call should return existing role id");
}

#[tokio::test]
async fn user_perm_overrides_and_clear_work_via_pool() {
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "eve_override").await;
    // No role; explicit per-user grant.
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        uid,
        "perm_sqlite_blog_post.publish",
        true,
        &pool,
    )
    .await
    .expect("set_user_perm grant");
    let ok = has_perm(uid, "perm_sqlite_blog_post.publish", &pool)
        .await
        .expect("has_perm after grant");
    assert!(ok, "explicit user grant should win");

    // Switch to explicit denial.
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        uid,
        "perm_sqlite_blog_post.publish",
        false,
        &pool,
    )
    .await
    .expect("set_user_perm deny");
    let ok = has_perm(uid, "perm_sqlite_blog_post.publish", &pool)
        .await
        .expect("has_perm after deny");
    assert!(!ok, "explicit denial should override");

    // Clear and verify default-false behavior.
    clear_user_perm(
        rustango::auth::permissions::Grantor::System,
        uid,
        "perm_sqlite_blog_post.publish",
        &pool,
    )
    .await
    .expect("clear_user_perm");
    let ok = has_perm(uid, "perm_sqlite_blog_post.publish", &pool)
        .await
        .expect("has_perm after clear");
    assert!(!ok, "after clear (and no role), user has no perm");
}

#[tokio::test]
async fn user_roles_pool_and_user_roles_qs_pool_return_consistent_results() {
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "frank_multi").await;
    let r1 = create_role("role_a", "", &pool).await.expect("a");
    let r2 = create_role("role_b", "", &pool).await.expect("b");
    assign_role(rustango::auth::permissions::Grantor::System, uid, r1, &pool)
        .await
        .expect("assign a");
    assign_role(rustango::auth::permissions::Grantor::System, uid, r2, &pool)
        .await
        .expect("assign b");

    let roles_typed = user_roles(uid, &pool).await.expect("user_roles");
    assert_eq!(roles_typed.len(), 2);
    let mut names: Vec<&str> = roles_typed.iter().map(|(_, n)| n.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["role_a", "role_b"]);

    let roles_qs = user_roles_qs(uid, &pool).await.expect("user_roles_qs");
    assert_eq!(roles_qs.len(), 2);

    // Remove one and re-check.
    remove_role(rustango::auth::permissions::Grantor::System, uid, r1, &pool)
        .await
        .expect("remove a");
    let after = user_roles(uid, &pool).await.expect("user_roles 2");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].1, "role_b");
}

#[tokio::test]
async fn user_permissions_pool_unions_role_and_direct_grants() {
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "grace_union").await;
    let role_id = create_role("union", "", &pool).await.expect("role");
    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role_id,
        "perm_sqlite_blog_post.view",
        &pool,
    )
    .await
    .expect("grant view via role");
    assign_role(
        rustango::auth::permissions::Grantor::System,
        uid,
        role_id,
        &pool,
    )
    .await
    .expect("assign role");
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        uid,
        "perm_sqlite_blog_post.export",
        true,
        &pool,
    )
    .await
    .expect("direct grant export");
    let mut perms = user_permissions(uid, &pool)
        .await
        .expect("user_permissions");
    perms.sort();
    assert_eq!(
        perms,
        vec![
            "perm_sqlite_blog_post.export".to_owned(),
            "perm_sqlite_blog_post.view".to_owned(),
        ]
    );
}

#[tokio::test]
async fn typed_facade_has_perm_for_model_pool_routes_through_codename() {
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "henry_typed").await;
    let role_id = create_role("typed", "", &pool).await.expect("role");
    // Build the codename via the typed facade's helper, grant via the
    // string codename, verify the typed lookup matches.
    let codename = rustango::auth::permissions::codename_for::<Post>("change");
    assert_eq!(codename, "perm_sqlite_blog_post.change");
    grant_role_perm(
        rustango::auth::permissions::Grantor::System,
        role_id,
        &codename,
        &pool,
    )
    .await
    .expect("grant");
    assign_role(
        rustango::auth::permissions::Grantor::System,
        uid,
        role_id,
        &pool,
    )
    .await
    .expect("assign");

    let ok = rustango::auth::permissions::has_perm_for_model::<Post>(uid, "change", &pool)
        .await
        .expect("has_perm_for_model");
    assert!(ok, "typed facade should agree with raw codename lookup");

    // Same shape for grant + revoke.
    let role2 = create_role("typed2", "", &pool).await.expect("role2");
    rustango::auth::permissions::grant_role_perm_for_model::<Post>(
        rustango::auth::permissions::Grantor::System,
        role2,
        "delete",
        &pool,
    )
    .await
    .expect("grant typed");
    assign_role(
        rustango::auth::permissions::Grantor::System,
        uid,
        role2,
        &pool,
    )
    .await
    .expect("assign 2");
    let ok = rustango::auth::permissions::has_perm_for_model::<Post>(uid, "delete", &pool)
        .await
        .expect("has typed delete");
    assert!(ok);
    rustango::auth::permissions::revoke_role_perm_for_model::<Post>(
        rustango::auth::permissions::Grantor::System,
        role2,
        "delete",
        &pool,
    )
    .await
    .expect("revoke typed");
    let gone = rustango::auth::permissions::has_perm_for_model::<Post>(uid, "delete", &pool)
        .await
        .expect("has typed delete after revoke");
    assert!(!gone, "after typed revoke the perm should be gone");
}

#[tokio::test]
async fn typed_facade_set_and_clear_user_perm_for_model_pool() {
    // Coverage for `set_user_perm_for_model` +
    // `clear_user_perm_for_model` — the typed counterparts of
    // `set_user_perm` / `clear_user_perm` slice 25 helpers.
    let pool = sqlite_pool().await;
    let uid = make_user(&pool, "ivy_set_clear_typed").await;

    // Explicit grant via the typed facade.
    rustango::auth::permissions::set_user_perm_for_model::<Post>(
        rustango::auth::permissions::Grantor::System,
        uid,
        "approve",
        true,
        &pool,
    )
    .await
    .expect("set_user_perm_for_model grant");
    let ok = rustango::auth::permissions::has_perm_for_model::<Post>(uid, "approve", &pool)
        .await
        .expect("has after grant");
    assert!(ok, "typed grant should win when no role denies");

    // Flip to denial.
    rustango::auth::permissions::set_user_perm_for_model::<Post>(
        rustango::auth::permissions::Grantor::System,
        uid,
        "approve",
        false,
        &pool,
    )
    .await
    .expect("set_user_perm_for_model deny");
    let denied = rustango::auth::permissions::has_perm_for_model::<Post>(uid, "approve", &pool)
        .await
        .expect("has after deny");
    assert!(!denied, "explicit denial should flip the answer");

    // Clear via typed facade.
    rustango::auth::permissions::clear_user_perm_for_model::<Post>(
        rustango::auth::permissions::Grantor::System,
        uid,
        "approve",
        &pool,
    )
    .await
    .expect("clear_user_perm_for_model");
    let gone = rustango::auth::permissions::has_perm_for_model::<Post>(uid, "approve", &pool)
        .await
        .expect("has after clear");
    assert!(!gone, "after clear with no role, user has no perm");
}

#[tokio::test]
async fn auto_create_permissions_pool_seeds_codenames_on_sqlite() {
    // Coverage for `auto_create_permissions`, slice 25. Walks the
    // global inventory and inserts a row into `rustango_permissions`
    // for every `(table, action)` pair from every `#[derive(Model)]`
    // that opts into permissions. Idempotent — re-running is a no-op.
    let pool = sqlite_pool().await;
    rustango::auth::permissions::auto_create_permissions(&pool)
        .await
        .expect("auto_create_permissions");
    // Spot-check: the four CRUD codenames for the local Post model
    // should have landed.
    let Pool::Sqlite(sq) = &pool else {
        unreachable!()
    };
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM rustango_permissions WHERE table_name = ?")
            .bind("perm_sqlite_blog_post")
            .fetch_one(sq)
            .await
            .expect("count");
    assert!(
        count >= 4,
        "expected ≥4 codenames for Post (add/change/delete/view), got {count}"
    );
    // Idempotency: second call inserts nothing new.
    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rustango_permissions")
        .fetch_one(sq)
        .await
        .expect("count before");
    rustango::auth::permissions::auto_create_permissions(&pool)
        .await
        .expect("idempotent second call");
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rustango_permissions")
        .fetch_one(sq)
        .await
        .expect("count after");
    assert_eq!(before, after, "second seed should be a no-op");
}
