//! The two-tenant fixture keeps each tenant's rows, users and path its own,
//! on every backend and in both tenant modes.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

use rustango::auth::User;
use rustango::core::Model as _;
use rustango::sql::Auto;
use rustango::tenancy::TenantDb;
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use rustango::testkit::two_tenants::{Side, TwoTenants};

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "tt_note")]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub body: String,
}

async fn note(tt: &TwoTenants<impl TenantDb>, side: Side, body: &str) {
    let mut n = Note {
        id: Auto::Unset,
        body: body.to_owned(),
    };
    n.insert(&tt.pool(side).await.expect("tenant pool"))
        .await
        .expect("insert note");
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|&s| s.to_owned()).collect()
}

/// Rows written through one tenant's pool are read back there only.
async fn rows_stay_in_their_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.create_tables(&[Note::SCHEMA]).await.expect("tables");
    note(tt, Side::A, "a1").await;
    note(tt, Side::A, "a2").await;
    note(tt, Side::B, "b1").await;
    tt.assert_rows::<Note, String>(Side::A, "body", &strings(&["a1", "a2"]))
        .await;
    tt.assert_rows::<Note, String>(Side::B, "body", &strings(&["b1"]))
        .await;
    tt.assert_absent::<Note, String>(Side::B, "body", "a1".to_owned())
        .await;
    tt.assert_not_in_registry(Note::SCHEMA.table).await;
}

/// A user of one tenant is not a user of the other, nor of the registry.
async fn users_stay_in_their_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.seed_users(Side::A, &["ann"], &secrets::password("pw-123456"))
        .await
        .expect("seed a");
    tt.seed_users(Side::B, &["bob", "cat"], &secrets::password("pw-123456"))
        .await
        .expect("seed b");
    tt.assert_rows::<User, String>(Side::A, "username", &strings(&["ann"]))
        .await;
    tt.assert_rows::<User, String>(Side::B, "username", &strings(&["bob", "cat"]))
        .await;
    tt.assert_not_in_registry(User::SCHEMA.table).await;
}

/// The orgs differ in id and slug, and neither id is 1.
async fn orgs_are_distinct<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (a, b) = (tt.tenant_slug(Side::A), tt.tenant_slug(Side::B));
    assert_ne!(a.org_id, b.org_id);
    assert_ne!(a.slug, b.slug);
    assert!(a.org_id != 1 && b.org_id != 1, "{a:?} {b:?}");
    assert_eq!(Side::A.other(), Side::B);
}

/// A purged tenant's heir keeps the slug and the data under a new id.
async fn the_heir_takes_the_slug_under_a_new_id<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.create_tables(&[Note::SCHEMA]).await.expect("tables");
    note(tt, Side::A, "kept").await;
    let heir = tt.heir_of_a().await.expect("heir");
    assert_eq!(heir.slug, tt.slug(Side::A));
    assert_ne!(heir.id.get(), tt.org(Side::A).id.get());
    assert_ne!(heir.id.get(), tt.org(Side::B).id.get());
    let pool = tt.pools().scoped_pool(&heir).await.expect("heir pool");
    let bodies: Vec<String> = Note::objects()
        .pluck("body", &pool)
        .await
        .expect("read heir");
    assert_eq!(bodies, strings(&["kept"]));
}

rustango::two_tenants_test! {
    scenarios: [
        rows_stay_in_their_tenant,
        users_stay_in_their_tenant,
        orgs_are_distinct,
        the_heir_takes_the_slug_under_a_new_id,
    ],
}

/// A schema tenant's path is its schema, then `public` for `hstore`; the
/// tenants' tables never land in `public`.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_tenants_path_is_their_schema_then_public() {
    let _g = rustango::testkit::matrix::live_lock().lock().await;
    let Some(tt) = TwoTenants::schema("schema_tenants_path_is_their_schema_then_public")
        .await
        .expect("fixture")
    else {
        return;
    };
    tt.create_tables(&[Note::SCHEMA]).await.expect("tables");
    for side in [Side::A, Side::B] {
        let schema = tt.schema_name(side).to_owned();
        tt.assert_path_is(side, &[&schema, "public"]).await;
    }
    tt.assert_not_in_registry(Note::SCHEMA.table).await;
    tt.assert_not_in_registry(User::SCHEMA.table).await;
}
