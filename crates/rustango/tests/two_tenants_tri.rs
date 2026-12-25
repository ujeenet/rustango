//! The two-tenant fixture keeps each tenant's rows, users and path its own,
//! on every backend and in both tenant modes.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

use rustango::auth::User;
use rustango::core::Model as _;
use rustango::sql::Auto;
use rustango::tenancy::{TenantDb, TenantPools};
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
#[cfg(any(feature = "postgres", feature = "mysql"))]
use rustango::testkit::matrix::Backend;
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

/// `create-user` names a taken name or email; any other unique key keeps the
/// database's own error.
async fn create_user_says_which_key_refused_it<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let dir = tempfile::tempdir().expect("dir");
    let create = |name: &'static str, email: &'static str| {
        let args = ["create-user", tt.slug(Side::A), name, "--email", email];
        let rest = ["--skip-validation", "--password", "pw"];
        let args: Vec<String> = args.iter().chain(&rest).map(|a| (*a).to_owned()).collect();
        let dir = dir.path().to_owned();
        async move {
            let (pools, url) = (tt.pools(), tt.registry_url());
            rustango::tenancy::manage::run_with_writer(pools, url, &dir, args, &mut Vec::new())
                .await
                .map_err(|e| e.to_string())
        }
    };
    create("bob", "bob@x.test").await.expect("bob");
    let taken = create("bob", "other@x.test").await.expect_err("name");
    assert!(taken.contains("user `bob` already exists"), "{taken}");
    let taken = create("rob", "bob@x.test").await.expect_err("email");
    assert!(taken.contains("the email `bob@x.test` already"), "{taken}");

    // A key of the app's own, over a column the command sets itself.
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.expect("pool");
    rustango::sql::raw_execute_pool(
        "CREATE UNIQUE INDEX tt_one_active ON rustango_users (active)",
        Vec::new(),
        &ddl,
    )
    .await
    .expect("index");
    let other = create("rob", "rob@x.test").await.expect_err("the index");
    assert!(!other.contains("already exists in tenant"), "{other}");
    assert!(
        other.to_lowercase().contains("unique") || other.contains("Duplicate"),
        "{other}"
    );
}

rustango::two_tenants_test! {
    scenarios: [
        rows_stay_in_their_tenant,
        users_stay_in_their_tenant,
        orgs_are_distinct,
        the_heir_takes_the_slug_under_a_new_id,
        create_user_says_which_key_refused_it,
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

/// Whether `pool` still hands out connections.
async fn opens(pool: &rustango::sql::Pool) -> bool {
    let tx = rustango::sql::atomic(pool, |_tx| {
        Box::pin(async { Ok::<_, rustango::sql::ExecError>(()) })
    });
    tx.await.is_ok()
}

/// Closing a tenant's DDL pool never closes the pool its requests share.
async fn closing_the_ddl_pool_leaves_requests_alone<DB: TenantDb>(url: &str) {
    let pools = TenantPools::<DB>::new(DB::connect_registry(url).await.expect("registry"));
    let org = rustango::testkit::org_with(|o| {
        o.slug = "ddl-close".into();
        o.backend_kind = DB::BACKEND;
        o.database_url = Some(url.to_owned());
    });
    let requests = pools.scoped_pool(&org).await.expect("tenant pool");
    let ddl = pools.ddl_pool(&org).await.expect("ddl pool");
    assert_eq!(ddl.scope_key(), requests.scope_key(), "one database");
    ddl.close().await;
    assert!(opens(&requests).await, "the shared pool is open");
    let again = pools.scoped_pool(&org).await.expect("tenant pool");
    assert!(opens(&again).await, "the cached pool is open");
    let ddl = pools.ddl_pool(&org).await.expect("ddl pool");
    assert!(opens(&ddl).await, "a second DDL pool is open");
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn closing_the_ddl_pool_leaves_requests_alone_postgres() {
    let name = "closing_the_ddl_pool_leaves_requests_alone_postgres";
    if let Some(url) = Backend::Postgres.admin_url(name) {
        closing_the_ddl_pool_leaves_requests_alone::<sqlx::Postgres>(&url).await;
    }
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn closing_the_ddl_pool_leaves_requests_alone_mysql() {
    let name = "closing_the_ddl_pool_leaves_requests_alone_mysql";
    if let Some(url) = Backend::MySql.admin_url(name) {
        closing_the_ddl_pool_leaves_requests_alone::<sqlx::MySql>(&url).await;
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn closing_the_ddl_pool_leaves_requests_alone_sqlite() {
    let dir = tempfile::tempdir().expect("dir");
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display());
    closing_the_ddl_pool_leaves_requests_alone::<sqlx::Sqlite>(&url).await;
}
