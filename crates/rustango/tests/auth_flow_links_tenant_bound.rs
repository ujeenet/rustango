//! A reset link minted for one tenant must not reset the same user id in
//! another tenant's database. Two tenants, each with its own database (or
//! schema), on every backend.

#![cfg(all(
    feature = "passwords",
    feature = "auth_flows",
    feature = "tenancy",
    feature = "testkit"
))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::time::Duration;

use rustango::auth::flows::{confirm_password_reset, AuthFlowError, LinkScope, PasswordReset};
use rustango::auth::User;
use rustango::sql::FetcherPool as _;
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};

const SECRET: &[u8] = b"a-strong-32-byte-secret-key-here";

/// `ada` in both tenants, the same id in each; that id.
async fn seed<DB: TenantDb>(tt: &TwoTenants<DB>) -> i64 {
    let a = tt
        .seed_users(Side::A, &["ada"], &secrets::password("old-password-1"))
        .await
        .unwrap();
    let b = tt
        .seed_users(Side::B, &["ada"], &secrets::password("old-password-1"))
        .await
        .unwrap();
    let id = *a[0].id.get().unwrap();
    assert_eq!(
        b[0].id.get(),
        Some(&id),
        "both tenants start at the same id"
    );
    id
}

async fn hash<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, id: i64) -> String {
    User::objects()
        .filter("id", id)
        .fetch(&tt.pool(side).await.unwrap())
        .await
        .unwrap()
        .remove(0)
        .password_hash
}

async fn a_link_for_another_tenant_does_not_reset_this_one<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let id = seed(tt).await;
    let (old_a, old_b) = (hash(tt, Side::A, id).await, hash(tt, Side::B, id).await);
    let tenant_a = tt.tenant(Side::A).await.unwrap();
    let tenant_b = tt.tenant(Side::B).await.unwrap();
    // Minted by tenant a for its own user.
    let url = PasswordReset::issue(
        &LinkScope::from(&tenant_a),
        "https://a.example.com/reset",
        id,
        SECRET,
        Duration::from_secs(600),
    );
    let res = confirm_password_reset(
        &tenant_b,
        &url,
        &secrets::password("brand-new-strong-password-7!"),
        SECRET,
    )
    .await;
    assert_eq!(res, Err(AuthFlowError::WrongScope), "a's link reset b");
    assert_eq!(hash(tt, Side::B, id).await, old_b);
    assert_eq!(hash(tt, Side::A, id).await, old_a);
}

async fn a_link_resets_in_its_own_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let id = seed(tt).await;
    let (old_a, old_b) = (hash(tt, Side::A, id).await, hash(tt, Side::B, id).await);
    let tenant_b = tt.tenant(Side::B).await.unwrap();
    let url = PasswordReset::issue(
        &LinkScope::from(&tenant_b),
        "https://b/reset",
        id,
        SECRET,
        Duration::from_secs(600),
    );
    confirm_password_reset(
        &tenant_b,
        &url,
        &secrets::password("brand-new-strong-password-7!"),
        SECRET,
    )
    .await
    .expect("own tenant");
    assert_ne!(hash(tt, Side::B, id).await, old_b);
    assert_eq!(
        hash(tt, Side::A, id).await,
        old_a,
        "the reset reached tenant a"
    );
}

rustango::two_tenants_test! {
    scenarios: [
        a_link_for_another_tenant_does_not_reset_this_one,
        a_link_resets_in_its_own_tenant,
    ],
}
