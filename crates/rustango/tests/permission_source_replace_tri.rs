//! `GrantSource::replace`: the app's own grant table is the only store, on
//! every backend and both tenant modes.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

#[path = "support/permission_source.rs"]
mod support;

use axum::body::Body;
use axum::http::Request;
use rustango::auth::permissions::{
    adopt_role, assign_role, clear_builtin_grants, clear_user_perm, create_role,
    get_or_create_role, grant_role_perm, has_perm, remove_role, revoke_role_perm, set_user_perm,
    GrantRefusal, GrantSource, Grantor, RoleId, UserPermission,
};
use rustango::core::Model as _;
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::TenancyError;
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::TwoTenants;
use support::*;
use tower::ServiceExt as _;

fn mode() -> GrantSource {
    GrantSource::replace(AppGrants)
}

/// Only the app table counts: a framework row grants nothing.
async fn only_the_app_table_counts<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    app_grant(&pool, uid, "psrc_doc.view").await;
    framework_row(&pool, uid, "psrc_doc.edit", true).await;
    assert!(has_perm(uid, "psrc_doc.view", &pool).await.unwrap());
    assert!(!has_perm(uid, "psrc_doc.edit", &pool).await.unwrap());
}

fn managed_elsewhere<T: std::fmt::Debug>(what: &str, r: Result<T, TenancyError>) {
    assert!(
        matches!(
            r,
            Err(TenancyError::GrantRefused(GrantRefusal::ManagedElsewhere))
        ),
        "{what}: {r:?}"
    );
}

/// Every framework grant writer is refused, the trusted system grantor too.
async fn grant_writers_are_refused<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    let (sys, role) = (Grantor::System, RoleId::new(1));
    managed_elsewhere("create_role", create_role("r", "", &pool).await);
    managed_elsewhere(
        "get_or_create_role",
        get_or_create_role("r", "", &pool).await,
    );
    managed_elsewhere("adopt_role", adopt_role("r", &pool).await);
    managed_elsewhere(
        "grant_role_perm",
        grant_role_perm(sys, role, "psrc_doc.view", &pool).await,
    );
    managed_elsewhere(
        "revoke_role_perm",
        revoke_role_perm(sys, role, "psrc_doc.view", &pool).await,
    );
    managed_elsewhere("assign_role", assign_role(sys, uid, role, &pool).await);
    managed_elsewhere("remove_role", remove_role(sys, uid, role, &pool).await);
    managed_elsewhere(
        "set_user_perm",
        set_user_perm(sys, uid, "psrc_doc.view", true, &pool).await,
    );
    managed_elsewhere(
        "clear_user_perm",
        clear_user_perm(sys, uid, "psrc_doc.view", &pool).await,
    );
}

async fn framework_rows(pool: &Pool) -> usize {
    UserPermission::objects()
        .fetch(pool)
        .await
        .expect("rows")
        .len()
}

/// The admin treats the grant tables as read-only: a create is refused.
async fn admin_grant_tables_are_read_only<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    let before = framework_rows(&pool).await;
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build();
    let req = Request::builder()
        .method("POST")
        .uri("/rustango_user_permissions")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "user_id={}&codename=psrc_doc.view&granted=on&data=%7B%7D",
            uid.get()
        )))
        .unwrap();
    let status = app.oneshot(req).await.unwrap().status();
    assert!(!status.is_redirection(), "{status}");
    assert_eq!(framework_rows(&pool).await, before, "no row written");
}

/// Leftover framework rows can be cleared; they granted nothing meanwhile.
async fn leftover_rows_are_cleared<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    framework_row(&pool, uid, "psrc_doc.view", true).await;
    assert!(!has_perm(uid, "psrc_doc.view", &pool).await.unwrap());
    assert!(clear_builtin_grants(&pool).await.unwrap() >= 1);
    assert_eq!(framework_rows(&pool).await, 0);
}

/// SSO role settings and role landing rules are reported or refused.
#[cfg(feature = "sso")]
async fn sso_roles_are_refused<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::testkit::sso_check::{tenant_risks, Risk};
    let pool = prepare(tt).await;
    let mut p = rustango::auth::sso::SsoProvider::new("psrc", "google", "cid", "secret");
    p.default_roles = Some("Editor".into());
    p.insert(&pool).await.expect("provider");
    let risks = tenant_risks(&pool).await.expect("risks");
    assert!(
        risks.iter().any(|r| r.why == Risk::RolesManagedElsewhere),
        "{risks:?}"
    );
    let post = |form: &'static str| {
        let app = rustango::admin::Builder::new(pool.clone())
            .admin_prefix("")
            .build();
        let req = Request::builder()
            .method("POST")
            .uri("/rustango_sso_landing_rules")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap();
        async move { app.oneshot(req).await.unwrap().status() }
    };
    let role = post("position=1&match_kind=role&match_value=Editor&landing_url=%2Fx").await;
    assert!(!role.is_redirection(), "a role rule is refused: {role}");
    let any = post("position=2&match_kind=any&landing_url=%2Fy").await;
    assert!(any.is_redirection(), "an `any` rule saves: {any}");
}

#[cfg(not(feature = "sso"))]
async fn sso_roles_are_refused<DB: TenantDb>(_: &TwoTenants<DB>) {}

rustango::two_tenants_test! {
    scenarios: [
        grant_writers_are_refused,
        admin_grant_tables_are_read_only,
        leftover_rows_are_cleared,
        sso_roles_are_refused,
        only_the_app_table_counts,
        inactive_user_asks_no_source,
        superuser_comes_from_the_user_row,
        source_error_fails_closed,
        source_panic_never_allows,
        codenames_match_exactly,
        codenames_are_byte_sorted_once,
        a_request_asks_the_source_once,
        grants_stay_in_their_tenant,
    ]
}
