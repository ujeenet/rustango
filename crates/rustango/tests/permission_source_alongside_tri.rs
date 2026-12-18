//! `GrantSource::alongside`: the framework tables and the app's own grant
//! table both count, a framework denial wins, on every backend and both
//! tenant modes.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

#[path = "support/permission_source.rs"]
mod support;

use rustango::auth::permissions::{
    clear_builtin_grants, create_role, grant_role_perm, has_perm, set_user_perm, user_permissions,
    GrantRefusal, GrantSource, Grantor,
};
use rustango::tenancy::{TenancyError, TenantDb};
use rustango::testkit::two_tenants::TwoTenants;
use support::*;

fn mode() -> GrantSource {
    GrantSource::alongside(AppGrants)
}

/// A user holds the framework's grants and the app's.
async fn both_stores_count<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    app_grant(&pool, uid, "psrc_doc.view").await;
    set_user_perm(Grantor::System, uid, "psrc_doc.edit", true, &pool)
        .await
        .expect("framework grant");
    assert_eq!(
        user_permissions(uid, &pool).await.unwrap(),
        ["psrc_doc.edit", "psrc_doc.view"]
    );
}

/// A framework per-user denial beats an app grant.
async fn framework_denial_wins<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    app_grant(&pool, uid, "psrc_doc.view").await;
    set_user_perm(Grantor::System, uid, "psrc_doc.view", false, &pool)
        .await
        .expect("framework denial");
    assert!(!has_perm(uid, "psrc_doc.view", &pool).await.unwrap());
}

/// A grant write is judged on framework grants only: a codename held only
/// A grantor may grant what its source grants it; a framework denial still
/// wins, and a failing source refuses the write.
async fn grant_checks_count_source_grants<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let grantor = user(&pool, true, false).await;
    app_grant(&pool, grantor, "psrc_doc.view").await;
    app_grant(&pool, grantor, "psrc_doc.edit").await;
    let role = create_role("psrc_role", "", &pool).await.expect("role");
    grant_role_perm(Grantor::User(grantor), role, "psrc_doc.view", &pool)
        .await
        .expect("a source-held codename may be granted");
    set_user_perm(Grantor::System, grantor, "psrc_doc.edit", false, &pool)
        .await
        .expect("framework denial");
    let err = grant_role_perm(Grantor::User(grantor), role, "psrc_doc.edit", &pool)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            TenancyError::GrantRefused(GrantRefusal::NotHeld { .. })
        ),
        "a denied codename is not held: {err:?}"
    );
    app_grant(&pool, grantor, MISSING).await;
    let err = grant_role_perm(Grantor::User(grantor), role, "psrc_doc.view", &pool)
        .await
        .unwrap_err();
    assert!(
        !matches!(err, TenancyError::GrantRefused(_)),
        "a failing source is an error, not a pass: {err:?}"
    );
}

/// The framework tables still count, so they are not cleared.
async fn builtin_grants_are_not_cleared<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let err = clear_builtin_grants(&pool).await.unwrap_err();
    assert!(matches!(err, TenancyError::Validation(_)), "{err:?}");
}

/// The framework tables still count: no source wording, and roles are the hint.
async fn admin_keeps_role_wording<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let [list, read_only, missing] = admin_pages(&pool).await;
    assert!(!list.contains(SOURCE_WORDING), "{list}");
    assert!(!read_only.contains(SOURCE_WORDING), "{read_only}");
    assert!(read_only.contains("read-only"), "{read_only}");
    assert!(!missing.contains(SOURCE_WORDING), "{missing}");
    assert!(missing.contains(ROLE_HINT), "{missing}");
}

rustango::two_tenants_test! {
    scenarios: [
        admin_keeps_role_wording,
        builtin_grants_are_not_cleared,
        both_stores_count,
        framework_denial_wins,
        grant_checks_count_source_grants,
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
