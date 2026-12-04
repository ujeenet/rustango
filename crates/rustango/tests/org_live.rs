#![cfg(all(feature = "tenancy", feature = "postgres"))]
//! Live tests for the `Org` registry model.
//!
//! Reads `DATABASE_URL`. If unset, every test returns silently — same
//! convention as the rest of the workspace's live suites.
//!
//! Slice 1 scope: insert + fetch + filter-by-slug round-trip. Resolver,
//! TenantPools, and scoped migrations land in slices 2-3.

use rustango::core::tenant::{Org, StorageMode};
use rustango::core::Column as _;
use rustango::migrate;
use rustango::sql::{sqlx, Auto};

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
            .expect("connect to DATABASE_URL"),
    )
}

#[tokio::test]
async fn org_round_trip_insert_and_fetch() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();

    let mut acme = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "acme".into();
        o.display_name = "ACME Corp".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("acme".into());
        o.host_pattern = Some("acme.app.test".into());
        o.port = None;
        o.path_prefix = None;
    });
    acme.insert(&pool.clone().into()).await.unwrap();
    let acme_id = *acme.id.get().unwrap();
    assert!(acme_id > 0, "BIGSERIAL should assign a positive id");

    let fetched: Vec<Org> = Org::objects().fetch_on(&pool).await.unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].slug, "acme");
    assert_eq!(fetched[0].storage_mode, StorageMode::Schema);
    assert_eq!(fetched[0].host_pattern.as_deref(), Some("acme.app.test"));

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn org_filter_by_slug_returns_single_match() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();

    for slug in ["acme", "globex", "initech"] {
        let mut org = rustango::testkit::org_with(|o| {
            o.id = Auto::default();
            o.slug = slug.into();
            o.display_name = slug.to_uppercase();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
            o.database_url = Some(format!("env://TENANT_{}_DB_URL", slug.to_uppercase()));
            o.schema_name = None;
            o.host_pattern = Some(format!("{slug}.app.test"));
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&pool.clone().into()).await.unwrap();
    }

    let matches: Vec<Org> = Org::objects()
        .where_(Org::slug.eq("globex"))
        .fetch_on(&pool)
        .await
        .unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].slug, "globex");
    assert_eq!(matches[0].storage_mode, StorageMode::Database);
    assert_eq!(
        matches[0].database_url.as_deref(),
        Some("env://TENANT_GLOBEX_DB_URL"),
        "secret-reference round-trips verbatim — Slice 3.5 will resolve it"
    );

    let actives: Vec<Org> = Org::objects()
        .where_(Org::active.eq(true))
        .fetch_on(&pool)
        .await
        .unwrap();
    assert_eq!(actives.len(), 3);

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[tokio::test]
async fn org_inactive_orgs_are_persistable_and_queryable() {
    // Soft-disable: `active = false` keeps the row but the eventual
    // resolver will reject. Slice 1 just confirms the column persists.
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
    migrate::apply_all_pool(&pool.clone().into()).await.unwrap();

    let mut frozen = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "frozen".into();
        o.display_name = "Frozen Tenant".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("frozen".into());
        o.host_pattern = Some("frozen.app.test".into());
        o.port = None;
        o.path_prefix = None;
        o.active = false;
    });
    frozen.insert(&pool.clone().into()).await.unwrap();

    let fetched: Vec<Org> = Org::objects()
        .where_(Org::active.eq(false))
        .fetch_on(&pool)
        .await
        .unwrap();
    assert_eq!(fetched.len(), 1);
    assert!(!fetched[0].active);

    migrate::drop_all_pool(&pool.clone().into()).await.unwrap();
}

#[test]
fn storage_mode_string_round_trip() {
    use rustango::core::TextEnum as _;
    assert_eq!(StorageMode::Schema.as_str(), "schema");
    assert_eq!(StorageMode::Database.as_str(), "database");
    assert_eq!(StorageMode::from_db("schema").unwrap(), StorageMode::Schema);
    assert_eq!(
        StorageMode::from_db("database").unwrap(),
        StorageMode::Database
    );
    assert!(StorageMode::from_db("nope").is_err());
}
