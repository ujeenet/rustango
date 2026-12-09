#![cfg(all(feature = "tenancy", feature = "postgres"))]
//! Live tests for scoped tenant migrations.
//!
//! Bootstraps a registry with two schema-mode tenants, writes a
//! mixed-scope migration set, and proves:
//! * registry-scoped migrations apply to the registry's `public`,
//! * tenant-scoped migrations apply per-tenant under
//!   `<schema>.__rustango_migrations__` with isolated tables,
//! * one tenant's broken migration doesn't sink the rest of the batch.
//!
//! Provisioning also fans out the framework's own tables: `migrate_registry`
//! / `migrate_tenants` generate + apply the scope's *system* migration
//! (`system/migrations/`, tracked under `__rustango_system_migrations__`)
//! alongside the user migrations, so a tenant schema gets `rustango_users`
//! etc. without a separate bootstrap step. Each `applied` list therefore
//! includes both the user migration(s) and the system migration.
//!
//! Reads `DATABASE_URL`. Skips silently when unset.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rustango::core::tenant::StorageMode;
use rustango::migrate as rmig;
use rustango::sql::{sqlx, Auto};
use rustango::tenancy::{migrate_registry, migrate_tenants, TenantPools};

#[path = "support/scratch_db.rs"]
mod scratch_db;
use scratch_db::ScratchDb;

static UNIQ: AtomicU64 = AtomicU64::new(0);

fn unique(prefix: &str) -> String {
    let n = UNIQ.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    format!("{prefix}_{pid}_{n}")
}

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
    Some(sqlx::PgPool::connect(&url).await.unwrap())
}

fn fresh_dir(label: &str) -> PathBuf {
    let n = UNIQ.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    let mut p = std::env::temp_dir();
    p.push(format!("rustango_tenancy_mig_{label}_{pid}_{n}"));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write_migration(dir: &std::path::Path, mig: &rmig::Migration) {
    let path = dir.join(format!("{}.json", mig.name));
    rmig::file::write(&path, mig).unwrap();
}

fn snapshot_with_table(table: &str) -> rmig::SchemaSnapshot {
    let table: rmig::TableSnapshot = serde_json::from_value(serde_json::json!({
        "name": table,
        "model": "T",
        "fields": [
            {"name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true}
        ]
    }))
    .unwrap();
    rmig::SchemaSnapshot {
        tables: vec![table],
        ..Default::default()
    }
}

async fn drop_schema(pool: &sqlx::PgPool, name: &str) {
    let sql = format!(r#"DROP SCHEMA IF EXISTS "{name}" CASCADE"#);
    rustango::testkit::sql::query(&sql)
        .execute(pool)
        .await
        .unwrap();
}

async fn drop_table_in_public(pool: &sqlx::PgPool, table: &str) {
    let sql = format!(r#"DROP TABLE IF EXISTS public."{table}" CASCADE"#);
    rustango::testkit::sql::query(&sql)
        .execute(pool)
        .await
        .unwrap();
}

async fn delete_ledger_entry_in_public(pool: &sqlx::PgPool, name: &str) {
    // Best-effort: the user-migration ledger (`public.__rustango_migrations__`)
    // may not exist yet when this test runs in isolation (no sibling binary
    // has created it). A missing ledger simply means there's nothing to
    // delete, so swallow the undefined-table error.
    let _ = sqlx::query("DELETE FROM public.__rustango_migrations__ WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await;
}

async fn table_exists_in_schema(pool: &sqlx::PgPool, schema: &str, table: &str) -> bool {
    let sql =
        "SELECT EXISTS (SELECT 1 FROM information_schema.tables WHERE table_schema = $1 AND table_name = $2)";
    let row: (bool,) = sqlx::query_as(sql)
        .bind(schema)
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap();
    row.0
}

async fn ledger_entry_count_in_schema(pool: &sqlx::PgPool, schema: &str, name: &str) -> i64 {
    let sql = format!(r#"SELECT COUNT(*) FROM "{schema}".__rustango_migrations__ WHERE name = $1"#);
    let row: (i64,) = rustango::testkit::sql::query_as(&sql)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap();
    row.0
}

#[tokio::test]
async fn registry_migrate_applies_only_registry_scoped() {
    // Two migrations: one registry-scoped (creates a registry-side
    // table) and one tenant-scoped (creates a tenant-side table).
    // `migrate_registry` runs only the registry one.
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };

    // Clean slate: drop the framework tables AND both migration ledgers so
    // `migrate_registry` freshly (re)generates + applies the registry-scope
    // system migration. We must NOT leave the framework tables present with
    // an empty system ledger (as an `apply_all` would): the system
    // migration would then try to CREATE them again and collide. Tables
    // absent + ledger absent is the one consistent starting state.
    rmig::drop_all_pool(&pool.clone().into()).await.unwrap();
    for ledger in ["__rustango_migrations__", "__rustango_system_migrations__"] {
        rustango::testkit::sql::query(&format!(
            r#"DROP TABLE IF EXISTS public."{ledger}" CASCADE"#
        ))
        .execute(&pool)
        .await
        .unwrap();
    }

    let dir = fresh_dir("registry_only");
    let reg_table = unique("reg_audit");
    let tenant_table = unique("tenant_box");
    let reg_name = unique("0001_reg");
    let tenant_name = unique("0002_tenant");

    write_migration(
        &dir,
        &rmig::Migration {
            name: reg_name.clone(),
            created_at: "2026-04-28T00:00:00Z".into(),
            prev: None,
            atomic: true,
            scope: rmig::MigrationScope::Registry,
            replaces: Vec::new(),
            merges: Vec::new(),
            snapshot: snapshot_with_table(&reg_table),
            forward: vec![rmig::Operation::Schema(rmig::SchemaChange::CreateTable(
                reg_table.clone(),
            ))],
        },
    );
    write_migration(
        &dir,
        &rmig::Migration {
            name: tenant_name.clone(),
            created_at: "2026-04-28T00:00:00Z".into(),
            prev: Some(reg_name.clone()),
            atomic: true,
            scope: rmig::MigrationScope::Tenant,
            replaces: Vec::new(),
            merges: Vec::new(),
            snapshot: snapshot_with_table(&tenant_table),
            forward: vec![rmig::Operation::Schema(rmig::SchemaChange::CreateTable(
                tenant_table.clone(),
            ))],
        },
    );

    drop_table_in_public(&pool, &reg_table).await;
    drop_table_in_public(&pool, &tenant_table).await;
    delete_ledger_entry_in_public(&pool, &reg_name).await;
    delete_ledger_entry_in_public(&pool, &tenant_name).await;

    let pools = TenantPools::new(pool.clone());
    let applied = migrate_registry(&pools, &dir).await.unwrap();
    // `migrate_registry` applies the registry-scoped USER migration AND,
    // now, the framework's registry-scope *system* migration (which
    // creates `rustango_orgs`/`operators`/… — generated on demand from
    // the compiled models under `__rustango_system_migrations__`). Whether
    // the system migration is *newly* applied here depends on prior state
    // (a sibling test may have applied it already), so assert on presence
    // rather than an exact count: the registry user migration ran, the
    // tenant-scoped one did NOT.
    let names: Vec<&str> = applied.iter().map(|m| m.name.as_str()).collect();
    assert!(
        names.contains(&reg_name.as_str()),
        "registry migrate should apply the registry-scoped migration; got {names:?}"
    );
    assert!(
        !names.contains(&tenant_name.as_str()),
        "registry migrate must NOT apply the tenant-scoped migration; got {names:?}"
    );

    // Registry-scoped table exists; tenant-scoped does not.
    assert!(table_exists_in_schema(&pool, "public", &reg_table).await);
    assert!(!table_exists_in_schema(&pool, "public", &tenant_table).await);

    drop_table_in_public(&pool, &reg_table).await;
    drop_table_in_public(&pool, &tenant_table).await;
    delete_ledger_entry_in_public(&pool, &reg_name).await;
    delete_ledger_entry_in_public(&pool, &tenant_name).await;
    rmig::drop_all_pool(&pool.clone().into()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tenant_migrate_fans_out_per_active_org_with_per_schema_ledger() {
    // Two schema-mode tenants. Tenant migration creates an `items`
    // table in each tenant's schema. Each tenant's ledger lives in
    // its own schema. Registry's `public.__rustango_migrations__`
    // does NOT pick up the tenant migrations.
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();

    rmig::drop_all_pool(&pool.clone().into()).await.unwrap();
    rmig::apply_all_pool(&pool.clone().into()).await.unwrap();

    let acme_schema = unique("acme_sch");
    let globex_schema = unique("globex_sch");
    drop_schema(&pool, &acme_schema).await;
    drop_schema(&pool, &globex_schema).await;

    let mut acme = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = unique("acme");
        o.display_name = "ACME".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some(acme_schema.clone());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    acme.insert(&pool.clone().into()).await.unwrap();

    let mut globex = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = unique("globex");
        o.display_name = "GLOBEX".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some(globex_schema.clone());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    globex.insert(&pool.clone().into()).await.unwrap();

    let dir = fresh_dir("tenant_fanout");
    let mig_name = unique("0001_items");
    write_migration(
        &dir,
        &rmig::Migration {
            name: mig_name.clone(),
            created_at: "2026-04-28T00:00:00Z".into(),
            prev: None,
            atomic: true,
            scope: rmig::MigrationScope::Tenant,
            replaces: Vec::new(),
            merges: Vec::new(),
            snapshot: snapshot_with_table("items"),
            forward: vec![rmig::Operation::Schema(rmig::SchemaChange::CreateTable(
                "items".into(),
            ))],
        },
    );

    // post_migrate fires per tenant with that tenant's pool and slug.
    #[cfg(feature = "signals")]
    let seen: std::sync::Arc<Mutex<Vec<(Option<String>, String)>>> = Default::default();
    #[cfg(feature = "signals")]
    let receiver = {
        let seen = seen.clone();
        rustango::orm::signals::migrate::connect_post_migrate(move |target| {
            let seen = seen.clone();
            async move {
                let pg = target.pool.as_postgres().expect("pg").clone();
                let (schema,): (String,) = sqlx::query_as("SELECT current_schema()::text")
                    .fetch_one(&pg)
                    .await
                    .unwrap();
                seen.lock().await.push((target.tenant, schema));
            }
        })
    };

    let pools = TenantPools::new(pool.clone());
    let report = migrate_tenants(&pools, &dir, &url).await.unwrap();

    #[cfg(feature = "signals")]
    {
        rustango::orm::signals::migrate::disconnect_post_migrate(receiver);
        let mut got = seen.lock().await.clone();
        got.sort();
        let mut want = vec![
            (Some(acme.slug.clone()), acme_schema.clone()),
            (Some(globex.slug.clone()), globex_schema.clone()),
        ];
        want.sort();
        assert_eq!(got, want, "one post_migrate per tenant, on its own pool");
    }

    assert!(
        report.all_ok(),
        "all tenants should migrate cleanly: {:?}",
        report
    );
    assert_eq!(report.tenants.len(), 2);
    for outcome in &report.tenants {
        // Each tenant's `applied` now carries the tenant-scope USER
        // migration (`items`) AND the framework's tenant-scope *system*
        // migration (which provisions `rustango_users`/roles/permissions/…
        // into the tenant's own schema, under `__rustango_system_migrations__`).
        // Assert the user migration is present rather than pinning an exact
        // count — the framework's table set (hence the system migration's
        // op list) evolves independently of this test.
        let names: Vec<&str> = outcome.applied.iter().map(|m| m.name.as_str()).collect();
        assert!(
            names.contains(&mig_name.as_str()),
            "each tenant should apply the `items` migration; got {names:?}"
        );
    }

    // The framework's tenant tables were provisioned into each tenant
    // schema by the fanned-out system migration (the new plug-and-play
    // provisioning path — no separate bootstrap step).
    assert!(table_exists_in_schema(&pool, &acme_schema, "rustango_users").await);
    assert!(table_exists_in_schema(&pool, &globex_schema, "rustango_users").await);
    // Schema mode seeds the reserved codenames too, not just CRUD (#1933).
    let sql = format!(
        r#"SELECT COUNT(*) FROM "{acme_schema}".rustango_permissions WHERE codename = 'auth.access_admin'"#
    );
    let (seeded,): (i64,) = rustango::testkit::sql::query_as(&sql)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(seeded, 1, "schema-mode tenant lacks auth.access_admin");

    // `items` table exists in both tenant schemas, NOT in public.
    assert!(table_exists_in_schema(&pool, &acme_schema, "items").await);
    assert!(table_exists_in_schema(&pool, &globex_schema, "items").await);
    assert!(!table_exists_in_schema(&pool, "public", "items").await);

    // Each tenant's ledger has the entry.
    assert_eq!(
        ledger_entry_count_in_schema(&pool, &acme_schema, &mig_name).await,
        1
    );
    assert_eq!(
        ledger_entry_count_in_schema(&pool, &globex_schema, &mig_name).await,
        1
    );

    drop_schema(&pool, &acme_schema).await;
    drop_schema(&pool, &globex_schema).await;
    rmig::drop_all_pool(&pool.clone().into()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tenant_migrate_skips_inactive_orgs() {
    let _g = live_lock().lock().await;
    let Some(pool) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();

    rmig::drop_all_pool(&pool.clone().into()).await.unwrap();
    rmig::apply_all_pool(&pool.clone().into()).await.unwrap();

    let active_schema = unique("active_sch");
    let inactive_schema = unique("inactive_sch");
    drop_schema(&pool, &active_schema).await;
    drop_schema(&pool, &inactive_schema).await;

    let mut active = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = unique("active");
        o.display_name = "Active".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some(active_schema.clone());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    active.insert(&pool.clone().into()).await.unwrap();

    let mut inactive = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = unique("inactive");
        o.display_name = "Inactive".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some(inactive_schema.clone());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
        o.active = false;
    });
    inactive.insert(&pool.clone().into()).await.unwrap();

    let dir = fresh_dir("inactive_skip");
    let mig_name = unique("0001_thing");
    write_migration(
        &dir,
        &rmig::Migration {
            name: mig_name.clone(),
            created_at: "2026-04-28T00:00:00Z".into(),
            prev: None,
            atomic: true,
            scope: rmig::MigrationScope::Tenant,
            replaces: Vec::new(),
            merges: Vec::new(),
            snapshot: snapshot_with_table("thing"),
            forward: vec![rmig::Operation::Schema(rmig::SchemaChange::CreateTable(
                "thing".into(),
            ))],
        },
    );

    let pools = TenantPools::new(pool.clone());
    let report = migrate_tenants(&pools, &dir, &url).await.unwrap();

    assert_eq!(
        report.tenants.len(),
        1,
        "only the active tenant should be touched"
    );
    assert!(table_exists_in_schema(&pool, &active_schema, "thing").await);
    // Inactive schema doesn't even exist (we never created it).
    assert!(!table_exists_in_schema(&pool, &inactive_schema, "thing").await);

    drop_schema(&pool, &active_schema).await;
    rmig::drop_all_pool(&pool.clone().into()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// #1988 — the registry run fills a fresh dir first; every later schema
/// tenant must still converge, so a table and column dropped in the 2nd
/// come back. Runs in a database of its own, since it drops framework schema.
#[tokio::test]
async fn tenants_after_the_registry_restore_the_schema() {
    let _g = live_lock().lock().await;
    let Ok(base_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let db = ScratchDb::create(&base_url, "rustango_1988_tenants").await;
    let url = db.url().to_owned();
    let pg = sqlx::PgPool::connect(&url).await.unwrap();
    let pools = TenantPools::new(pg.clone());
    let boot = fresh_dir("1988_boot");
    migrate_registry(&pools, &boot).await.unwrap();
    for slug in ["t1", "t2", "t3"] {
        let mut org = rustango::testkit::org_with(|o| {
            o.id = Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Schema;
            o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
            o.database_url = None;
            o.schema_name = Some(format!("sch_{slug}"));
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&pg.clone().into()).await.unwrap();
    }
    for label in ["1988_deploy1", "1988_deploy2"] {
        let dir = fresh_dir(label).join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        migrate_registry(&pools, &dir).await.unwrap();
        let report = migrate_tenants(&pools, &dir, &url).await.unwrap();
        assert!(report.all_ok(), "{report:?}");
        if label.ends_with('1') {
            sqlx::query("DROP TABLE sch_t2.rustango_user_permissions CASCADE")
                .execute(&pg)
                .await
                .unwrap();
            sqlx::query("ALTER TABLE sch_t2.rustango_users DROP COLUMN password_changed_at")
                .execute(&pg)
                .await
                .unwrap();
        }
    }
    let table = table_exists_in_schema(&pg, "sch_t2", "rustango_user_permissions").await;
    let (column,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = 'sch_t2' \
         AND table_name = 'rustango_users' AND column_name = 'password_changed_at')",
    )
    .fetch_one(&pg)
    .await
    .unwrap();
    pg.close().await;
    assert!(table, "the 2nd tenant's dropped table was skipped");
    assert!(column, "the 2nd tenant's dropped column was skipped");
}

/// Two schema-mode tenants with a CITEXT column on a database without
/// `citext`: the second tenant could not find the type, and dropping the
/// first tenant's schema took the extension with it (#2269).
#[tokio::test]
async fn schema_mode_tenants_share_citext() {
    let _g = live_lock().lock().await;
    let Some(admin) = pool().await else {
        return;
    };
    let url = std::env::var("DATABASE_URL").unwrap();
    let db = unique("rustango_tm_citext");
    rustango::testkit::sql::query(&format!("CREATE DATABASE {db}"))
        .execute(&admin)
        .await
        .unwrap();
    let fresh_url = format!("{}/{db}", url.rsplit_once('/').unwrap().0);
    let pool = sqlx::PgPool::connect(&fresh_url).await.unwrap();
    rmig::apply_all_pool(&pool.clone().into()).await.unwrap();

    let schemas = [unique("ci_a"), unique("ci_b")];
    for schema in &schemas {
        let mut org = rustango::testkit::org_with(|o| {
            o.id = Auto::default();
            o.slug = unique("ci");
            o.display_name = "CI".into();
            o.storage_mode = StorageMode::Schema;
            o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
            o.database_url = None;
            o.schema_name = Some(schema.clone());
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&pool.clone().into()).await.unwrap();
    }
    let dir = fresh_dir("tenant_citext");
    let table: rmig::TableSnapshot = serde_json::from_value(serde_json::json!({
        "name": "ci_users", "model": "T", "fields": [
            {"name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true},
            {"name": "email", "column": "email", "ty": "string", "nullable": false,
             "primary_key": false, "max_length": 100, "case_insensitive": true, "unique": true}
        ]
    }))
    .unwrap();
    write_migration(
        &dir,
        &rmig::Migration {
            name: unique("0001_ci_users"),
            created_at: "2026-10-08T00:00:00Z".into(),
            prev: None,
            atomic: true,
            scope: rmig::MigrationScope::Tenant,
            replaces: Vec::new(),
            merges: Vec::new(),
            snapshot: rmig::SchemaSnapshot {
                tables: vec![table],
                ..Default::default()
            },
            forward: vec![rmig::Operation::Schema(rmig::SchemaChange::CreateTable(
                "ci_users".into(),
            ))],
        },
    );

    let pools = TenantPools::new(pool.clone());
    let report = migrate_tenants(&pools, &dir, &fresh_url).await.unwrap();
    assert!(report.all_ok(), "both tenants migrate: {report:?}");
    drop_schema(&pool, &schemas[0]).await;
    let b = &schemas[1];
    rustango::testkit::sql::query(&format!(
        r#"INSERT INTO "{b}".ci_users (id, email) VALUES (1, 'A@x.com')"#
    ))
    .execute(&pool)
    .await
    .unwrap();
    let dup = rustango::testkit::sql::query(&format!(
        r#"INSERT INTO "{b}".ci_users (id, email) VALUES (2, 'a@X.COM')"#
    ))
    .execute(&pool)
    .await;
    assert!(dup.is_err(), "citext outlives the first tenant's schema");

    pool.close().await;
    drop(pools);
    let _ = rustango::testkit::sql::query(&format!("DROP DATABASE {db} WITH (FORCE)"))
        .execute(&admin)
        .await;
    let _ = std::fs::remove_dir_all(&dir);
}
