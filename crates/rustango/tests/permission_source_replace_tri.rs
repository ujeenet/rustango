//! `GrantSource::replace`: the app's own grant table is the only store, on
//! every backend and both tenant modes.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

#[path = "support/permission_source.rs"]
mod support;

use rustango::auth::permissions::{has_perm, GrantSource};
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::TwoTenants;
use support::*;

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

rustango::two_tenants_test! {
    scenarios: [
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
