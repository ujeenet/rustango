#![cfg(feature = "postgres")]
//! Integration test for the `migrate-tenant-storage` verb.
//! Most tests use `--dry-run`; the
//! restore test needs `pg_dump` / `psql` on PATH.

#![cfg(all(feature = "tenancy", feature = "postgres"))]

use std::sync::Arc;

use rustango::core::tenant::{Org, StorageMode};
use rustango::core::Column as _;
use rustango::sql::Auto;
use rustango::sql::PgPool;
use rustango::tenancy::{manage::run_with_writer, ChainSecretsResolver, TenantPools};

use tokio::sync::Mutex;

#[path = "support/scratch_db.rs"]
mod scratch_db;
use scratch_db::ScratchDb;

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

async fn pool() -> Option<PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    Some(
        PgPool::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("DATABASE_URL is set but unreachable ({url}): {e}")),
    )
}

/// A migrated registry of the test's own, so overlapping runs never share tables.
async fn fresh_registry(prefix: &str) -> Option<(ScratchDb, PgPool)> {
    std::env::var("DATABASE_URL").ok()?;
    Some(private_registry(prefix).await)
}

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

#[tokio::test]
async fn migrate_tenant_storage_dry_run_prints_plan() {
    let _g = live_lock().lock().await;
    if !has_pg_dump() {
        eprintln!("skipping: pg_dump missing");
        return;
    }
    let Some((db, pool)) = fresh_registry("rustango_mts_dry_run").await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let admin = std::env::var("DATABASE_URL").unwrap();
    let target = ScratchDb::create(&admin, "rustango_mts_dry_to").await;
    // The same database, with a password to look for in the plan.
    let (scheme, rest) = target.url().split_once("://").unwrap();
    let (userinfo, at) = rest.rsplit_once('@').unwrap();
    let target_url = if userinfo.contains(':') {
        target.url().to_owned()
    } else {
        format!("{scheme}://{userinfo}:password@{at}")
    };
    sqlx_exec(&pool, "CREATE SCHEMA acme_dryrun").await;

    // Seed a schema-mode tenant.
    let mut org = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "acme_dryrun".into();
        o.display_name = "ACME Dry Run".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("acme_dryrun".into());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::new(pool.clone());
    let registry_url = db.url().to_owned();
    let dir = std::env::temp_dir(); // not used by this verb

    let mut buf = Vec::<u8>::new();
    let res = run_with_writer(
        &pools,
        &registry_url,
        &dir,
        args(&[
            "migrate-tenant-storage",
            "acme_dryrun",
            "--to",
            "database",
            "--database-url",
            &target_url,
            "--dry-run",
        ]),
        &mut buf,
    )
    .await;
    res.unwrap();
    let org = org_row(&pool, "acme_dryrun").await;
    assert!(org.active && org.storage_mode == StorageMode::Schema);

    let output = String::from_utf8(buf).unwrap();
    assert!(
        output.contains("schema → database"),
        "expected mode-flip line: {output}"
    );
    assert!(
        output.contains("[dry-run] no changes"),
        "expected dry-run terminator: {output}"
    );
    assert!(
        output.contains(&format!("***@{at}")),
        "password should be redacted in printed plan: {output}"
    );
}

#[tokio::test]
async fn migrate_tenant_storage_rejects_same_mode_no_op() {
    let _g = live_lock().lock().await;
    let Some((db, pool)) = fresh_registry("rustango_mts_same_mode").await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let mut org = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "noop_tenant".into();
        o.display_name = "No-op".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("noop_tenant".into());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::new(pool.clone());
    let registry_url = db.url().to_owned();

    let mut buf = Vec::<u8>::new();
    let err = run_with_writer(
        &pools,
        &registry_url,
        &std::env::temp_dir(),
        args(&[
            "migrate-tenant-storage",
            "noop_tenant",
            "--to",
            "schema",
            "--dry-run",
        ]),
        &mut buf,
    )
    .await
    .unwrap_err();

    assert!(
        format!("{err}").contains("already in `schema`"),
        "expected same-mode error: {err}"
    );
}

#[tokio::test]
async fn migrate_tenant_storage_rejects_database_target_without_url() {
    let _g = live_lock().lock().await;
    let Some((db, pool)) = fresh_registry("rustango_mts_needs_url").await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let mut org = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "needs_url".into();
        o.display_name = "Needs URL".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("needs_url".into());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::new(pool.clone());
    let registry_url = db.url().to_owned();

    let mut buf = Vec::<u8>::new();
    let err = run_with_writer(
        &pools,
        &registry_url,
        &std::env::temp_dir(),
        args(&[
            "migrate-tenant-storage",
            "needs_url",
            "--to",
            "database",
            "--dry-run",
        ]),
        &mut buf,
    )
    .await
    .unwrap_err();

    assert!(
        format!("{err}").contains("--database-url"),
        "expected validation error mentioning --database-url: {err}"
    );
}

#[tokio::test]
async fn migrate_tenant_storage_rejects_unknown_slug() {
    let _g = live_lock().lock().await;
    let Some((db, pool)) = fresh_registry("rustango_mts_unknown_slug").await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let pools = TenantPools::new(pool.clone());
    let registry_url = db.url().to_owned();

    let mut buf = Vec::<u8>::new();
    let err = run_with_writer(
        &pools,
        &registry_url,
        &std::env::temp_dir(),
        args(&[
            "migrate-tenant-storage",
            "ghost_tenant",
            "--to",
            "database",
            "--database-url",
            "postgres://x:y@h/d",
            "--dry-run",
        ]),
        &mut buf,
    )
    .await
    .unwrap_err();

    assert!(
        format!("{err}").contains("not found"),
        "expected `not found` for unknown slug: {err}"
    );
}

/// Database → schema restores the rows into the target schema.
/// `psql -c` ignored the piped dump, so the schema stayed empty.
#[tokio::test]
async fn migrate_tenant_storage_restores_rows_into_a_schema() {
    let _g = live_lock().lock().await;
    let Some(shared) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    if std::process::Command::new("pg_dump")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(std::env::var("CI").is_err(), "CI needs pg_dump and psql");
        eprintln!("skipping: pg_dump not on PATH");
        return;
    }
    let shared_before = extensions(&shared).await;
    let (registry, pool) = private_registry("rustango_t1864_reg").await;
    let registry_url = registry.url().to_owned();
    let src_db = ScratchDb::create(
        &std::env::var("DATABASE_URL").unwrap(),
        "rustango_t1864_src",
    )
    .await;
    let src_url = src_db.url().to_owned();
    // Stored as a secret reference: the move resolves it.
    std::env::set_var("RUSTANGO_T2384_SRC", &src_url);
    let mut org = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "t1864".into();
        o.display_name = "Moved".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = Some("env://RUSTANGO_T2384_SRC".into());
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::with_secrets(pool.clone(), ChainSecretsResolver::standard());
    let migrate = |drain: &'static str| {
        let (pools, registry_url) = (&pools, &registry_url);
        async move {
            let mut out = Vec::<u8>::new();
            run_with_writer(
                pools,
                registry_url,
                std::path::Path::new("."),
                args(&[
                    "migrate-tenant-storage",
                    "t1864",
                    "--to",
                    "schema",
                    "--schema-name",
                    "t1864_moved",
                    "--drain-secs",
                    drain,
                ]),
                &mut out,
            )
            .await
            .map(|()| String::from_utf8(out).unwrap())
        }
    };
    let extension = |name: &'static str| {
        let pool = pool.clone();
        async move {
            rustango::sql::sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pg_extension WHERE extname = $1",
            )
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap()
                == 1
        }
    };
    // A new registry lacks them, so the move has to create them.
    for ext in ["citext", "pg_trgm", "dblink", "earthdistance", "cube"] {
        assert!(!extension(ext).await, "the new registry has {ext}");
    }
    // An untrusted extension the tenant uses is refused up front.
    let src = PgPool::connect(&src_url).await.unwrap();
    for stmt in [
        "CREATE EXTENSION dblink",
        "CREATE EXTENSION earthdistance CASCADE",
        "CREATE TABLE places (id INT, at earth)",
    ] {
        sqlx_exec(&src, stmt).await;
    }
    let err = migrate("0").await.unwrap_err().to_string();
    assert!(
        err.contains("earthdistance") && err.contains("--allow-extension"),
        "{err}"
    );
    assert!(!extension("earthdistance").await && !extension("cube").await);
    sqlx_exec(&src, "DROP TABLE places").await;
    src.close().await;

    // No `rustango_users`: the smoke check fails and drops what it restored.
    let err = migrate("0").await.unwrap_err();
    assert!(err.to_string().contains("dropped"), "{err}");
    let left: i64 = rustango::sql::sqlx::query_scalar(
        "SELECT count(*) FROM pg_namespace WHERE nspname = 't1864_moved'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0, "the failed restore left its schema");
    // Offline for the move, active again after a failed one.
    assert!(org_row(&pool, "t1864").await.active, "left inactive");
    // An inactive tenant is not activated by a failed move either.
    set_active(&pool, "t1864", false).await;
    assert!(migrate("0").await.is_err());
    assert!(
        !org_row(&pool, "t1864").await.active,
        "a failed move activated it"
    );
    set_active(&pool, "t1864", true).await;

    let src = PgPool::connect(&src_url).await.unwrap();
    // Extension types and opclasses move too.
    for stmt in [
        "CREATE EXTENSION IF NOT EXISTS citext",
        "CREATE EXTENSION IF NOT EXISTS pg_trgm",
        "CREATE TABLE rustango_users (id BIGSERIAL PRIMARY KEY, username CITEXT NOT NULL, \
         tags CITEXT[])",
        "CREATE INDEX users_trgm ON rustango_users USING gin (username gin_trgm_ops)",
        "INSERT INTO rustango_users (username) VALUES ('ann'), ('bob')",
    ] {
        sqlx_exec(&src, stmt).await;
    }
    src.close().await;
    // Known limit: a suspension made during the move is undone by it.
    let out = migrate("0").await.unwrap_or_else(|e| panic!("{e}"));
    assert!(org_row(&pool, "t1864").await.active, "left inactive");
    // Names the old database as stored, never resolved or `purge-tenant`.
    let src_name = src_url.rsplit('/').next().unwrap();
    assert!(
        out.contains("the database at env://RUSTANGO_T2384_SRC; once")
            && out.contains("drop that database by hand"),
        "{out}"
    );
    assert!(!out.contains(src_name), "printed the resolved URL: {out}");
    assert_eq!(out.matches("purge-tenant").count(), 1, "{out}");
    assert!(out.contains("Not with `purge-tenant`"), "{out}");
    assert!(extension("citext").await && extension("pg_trgm").await);
    assert!(
        !extension("dblink").await && !extension("cube").await,
        "an unused extension was installed"
    );

    let names: Vec<(String,)> = rustango::sql::sqlx::query_as(
        "SELECT username::text FROM t1864_moved.rustango_users WHERE username = 'ANN' \
         OR username = 'Bob' ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(names, [("ann".to_owned(),), ("bob".to_owned(),)]);
    let staging: i64 = rustango::sql::sqlx::query_scalar(
        "SELECT count(*) FROM pg_database WHERE datname LIKE 'rustango_stage_%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(staging, 0, "staging database left behind");
    let moved: Vec<Org> = Org::objects()
        .where_(Org::slug.eq("t1864".to_owned()))
        .fetch_on(&pool)
        .await
        .unwrap();
    assert_eq!(moved[0].storage_mode, StorageMode::Schema);
    assert_eq!(moved[0].schema_name.as_deref(), Some("t1864_moved"));
    pool.close().await;
    assert_eq!(
        extensions(&shared).await,
        shared_before,
        "shared DB touched"
    );
}

/// Schema → database lands the rows in the new database's `public`.
#[tokio::test]
async fn migrate_tenant_storage_restores_rows_into_a_database() {
    let _g = live_lock().lock().await;
    let Some(shared) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    if std::process::Command::new("pg_dump")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(std::env::var("CI").is_err(), "CI needs pg_dump and psql");
        eprintln!("skipping: pg_dump not on PATH");
        return;
    }
    let shared_before = extensions(&shared).await;
    let (registry, pool) = private_registry("rustango_t2189_reg").await;
    let registry_url = registry.url().to_owned();
    let dst_db = ScratchDb::create(
        &std::env::var("DATABASE_URL").unwrap(),
        "rustango_t2189_dst",
    )
    .await;
    // Extension types and opclasses move too.
    for stmt in [
        "CREATE EXTENSION IF NOT EXISTS citext",
        "CREATE EXTENSION IF NOT EXISTS pg_trgm",
        "CREATE SCHEMA t2189_ext",
        "CREATE EXTENSION earthdistance WITH SCHEMA t2189_ext CASCADE",
        "CREATE SCHEMA t2189_src",
        // In the tenant's own schema: the dump creates it.
        "CREATE EXTENSION hstore WITH SCHEMA t2189_src",
        "CREATE TABLE t2189_src.places (id INT, at t2189_ext.earth)",
        // Only an array of it: the extension is found through the element.
        "CREATE TABLE t2189_src.notes (id INT, kv t2189_src.hstore[])",
        "CREATE TABLE t2189_src.rustango_users (id BIGSERIAL PRIMARY KEY, username CITEXT NOT NULL)",
        "CREATE INDEX users_trgm ON t2189_src.rustango_users USING gin (username gin_trgm_ops)",
        "INSERT INTO t2189_src.rustango_users (username) VALUES ('ann'), ('bob')",
    ] {
        sqlx_exec(&pool, stmt).await;
    }
    let dst_url = dst_db.url().to_owned();
    // Resolved to connect, stored as given.
    std::env::set_var("RUSTANGO_T2384_DST", &dst_url);
    let mut org = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "t2189".into();
        o.display_name = "Moved".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("t2189_src".into());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::with_secrets(pool.clone(), ChainSecretsResolver::standard());
    let migrate = |drain: &'static str| {
        let (pools, registry_url) = (&pools, &registry_url);
        async move {
            let mut out = Vec::<u8>::new();
            run_with_writer(
                pools,
                registry_url,
                std::path::Path::new("."),
                args(&[
                    "migrate-tenant-storage",
                    "t2189",
                    "--to",
                    "database",
                    "--database-url",
                    "env://RUSTANGO_T2384_DST",
                    "--drain-secs",
                    drain,
                ]),
                &mut out,
            )
            .await
            .map(|()| String::from_utf8(out).unwrap())
        }
    };
    // A non-empty `public` is refused before anything moves.
    let dst = PgPool::connect(&dst_url).await.unwrap();
    sqlx_exec(&dst, "CREATE TABLE public.junk (id INT)").await;
    let err = migrate("0").await.unwrap_err().to_string();
    assert!(
        err.contains("must be empty") && err.contains("junk"),
        "{err}"
    );
    let left: i64 = rustango::sql::sqlx::query_scalar(
        "SELECT count(*) FROM pg_namespace WHERE nspname = 't2189_src'",
    )
    .fetch_one(&dst)
    .await
    .unwrap();
    assert_eq!(left, 0, "a refused move restored something");
    sqlx_exec(&dst, "DROP TABLE public.junk").await;
    // An untrusted extension is refused only while the target lacks it.
    let err = migrate("0").await.unwrap_err().to_string();
    assert!(
        err.contains("earthdistance") && err.contains("--allow-extension"),
        "{err}"
    );
    // In another schema than the registry's: refused before the drain.
    for stmt in [
        "CREATE SCHEMA t2189_wrong",
        "CREATE EXTENSION earthdistance WITH SCHEMA t2189_wrong CASCADE",
    ] {
        sqlx_exec(&dst, stmt).await;
    }
    let started = std::time::Instant::now();
    let err = migrate("30").await.unwrap_err().to_string();
    assert!(
        err.contains("t2189_wrong") && err.contains("t2189_ext"),
        "{err}"
    );
    assert!(started.elapsed().as_secs() < 30, "refused after the drain");
    assert!(org_row(&pool, "t2189").await.active);
    for stmt in [
        "DROP EXTENSION earthdistance",
        "DROP EXTENSION cube",
        "DROP SCHEMA t2189_wrong",
        "CREATE SCHEMA t2189_ext",
        "CREATE EXTENSION earthdistance WITH SCHEMA t2189_ext CASCADE",
    ] {
        sqlx_exec(&dst, stmt).await;
    }

    // Interrupted while offline: back to active, nothing restored.
    let interrupt = async {
        wait_inactive(&pool, "t2189", 3).await;
        let pid = std::process::id().to_string();
        let sent = std::process::Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap();
        assert!(sent.success());
    };
    let (res, ()) = tokio::join!(migrate("5"), interrupt);
    let err = res.unwrap_err().to_string();
    assert!(err.contains("interrupted"), "{err}");
    assert!(org_row(&pool, "t2189").await.active, "left inactive");
    let left: i64 = rustango::sql::sqlx::query_scalar(
        "SELECT count(*) FROM pg_namespace WHERE nspname = 't2189_src'",
    )
    .fetch_one(&dst)
    .await
    .unwrap();
    assert_eq!(left, 0, "an interrupted move restored something");
    dst.close().await;

    // The source schema's login role, which the move must not leave behind.
    run_with_writer(
        &pools,
        &registry_url,
        std::path::Path::new("."),
        args(&["ensure-tenant-roles"]),
        &mut Vec::new(),
    )
    .await
    .expect("source role");
    let source_roles = "SELECT count(*) FROM pg_roles WHERE rolname LIKE 'rgo\\_t\\_%' \
                        AND has_schema_privilege(rolname, 't2189_src', 'USAGE')";
    let held: i64 = rustango::sql::sqlx::query_scalar(source_roles)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(held, 1);

    // Offline before the dump: a write made during the drain moves, and
    // an edit made meanwhile survives.
    let edit = async {
        wait_inactive(&pool, "t2189", 3).await;
        sqlx_exec(
            &pool,
            "INSERT INTO t2189_src.rustango_users (username) VALUES ('carol')",
        )
        .await;
        Org::objects()
            .where_(Org::slug.eq("t2189".to_owned()))
            .update()
            .set_typed(Org::display_name.set("Renamed".to_owned()))
            .execute_on(&pool)
            .await
            .unwrap();
    };
    let started = std::time::Instant::now();
    let (out, ()) = tokio::join!(migrate("3"), edit);
    let out = out.unwrap_or_else(|e| panic!("{e}"));
    assert!(started.elapsed().as_secs() >= 3, "no drain wait");
    assert!(out.contains("edit-tenant t2189 --activate"), "{out}");
    // The reference as given, never the resolved URL.
    let dst_name = dst_url.rsplit('/').next().unwrap();
    assert!(out.contains("target: env://RUSTANGO_T2384_DST"), "{out}");
    assert!(!out.contains(dst_name), "printed the resolved URL: {out}");
    // Names the old schema, never `purge-tenant`.
    assert!(
        out.contains("schema `t2189_src` on the registry")
            && out.contains("`DROP SCHEMA \"t2189_src\" CASCADE` there by hand"),
        "{out}"
    );
    assert_eq!(out.matches("purge-tenant").count(), 1, "{out}");
    assert!(out.contains("Not with `purge-tenant`"), "{out}");

    let dst = PgPool::connect(&dst_url).await.unwrap();
    let granted: bool = rustango::sql::sqlx::query_scalar(
        "SELECT has_schema_privilege('public', 'public', 'USAGE')",
    )
    .fetch_one(&dst)
    .await
    .unwrap();
    assert!(granted, "other roles lost USAGE on public");
    let hstore_at: String = rustango::sql::sqlx::query_scalar(
        "SELECT extnamespace::regnamespace::text FROM pg_extension WHERE extname = 'hstore'",
    )
    .fetch_one(&dst)
    .await
    .unwrap();
    assert_eq!(hstore_at, "public");
    let names: Vec<(String,)> = rustango::sql::sqlx::query_as(
        "SELECT username::text FROM rustango_users WHERE username = 'ANN' \
             OR username = 'Bob' OR username = 'carol' ORDER BY id",
    )
    .fetch_all(&dst)
    .await
    .unwrap();
    assert_eq!(
        names,
        [
            ("ann".to_owned(),),
            ("bob".to_owned(),),
            ("carol".to_owned(),)
        ]
    );
    let schemas: i64 = rustango::sql::sqlx::query_scalar(
        "SELECT count(*) FROM pg_namespace WHERE nspname = 't2189_src'",
    )
    .fetch_one(&dst)
    .await
    .unwrap();
    assert_eq!(
        schemas, 0,
        "the old schema name is left in the new database"
    );
    dst.close().await;
    let moved: Vec<Org> = Org::objects()
        .where_(Org::slug.eq("t2189".to_owned()))
        .fetch_on(&pool)
        .await
        .unwrap();
    assert_eq!(moved[0].storage_mode, StorageMode::Database);
    assert!(moved[0].active, "left inactive");
    assert_eq!(moved[0].display_name, "Renamed", "the edit was overwritten");
    let held: i64 = rustango::sql::sqlx::query_scalar(source_roles)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(held, 0, "the old schema's role still logs in");
    assert_eq!(
        moved[0].database_url.as_deref(),
        Some("env://RUSTANGO_T2384_DST")
    );
    pool.close().await;
    assert_eq!(
        extensions(&shared).await,
        shared_before,
        "shared DB touched"
    );
}

/// The old schema stays after a move, so rights in it still name its login
/// role: on types, and in another login's grants and default privileges. The
/// role goes all the same, but not while another tenant uses the schema.
#[tokio::test]
async fn a_move_drops_the_old_schemas_role() {
    let _g = live_lock().lock().await;
    let Some(shared) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    if std::process::Command::new("pg_dump")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(std::env::var("CI").is_err(), "CI needs pg_dump and psql");
        eprintln!("skipping: pg_dump not on PATH");
        return;
    }
    let base_url = std::env::var("DATABASE_URL").unwrap();
    let (registry, pool) = private_registry("rustango_trole_reg").await;
    let registry_url = registry.url().to_owned();
    for stmt in [
        "CREATE SCHEMA trole_src",
        "CREATE TABLE trole_src.rustango_users (id BIGSERIAL PRIMARY KEY, username TEXT NOT NULL)",
    ] {
        sqlx_exec(&pool, stmt).await;
    }
    for slug in ["trole-a", "trole-b"] {
        let mut org = rustango::testkit::org_with(|o| {
            o.id = Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Schema;
            o.schema_name = Some("trole_src".into());
        });
        org.insert(&pool.clone().into()).await.unwrap();
    }
    let pools = TenantPools::new(pool.clone());
    let run = |list: Vec<String>| {
        let (pools, registry_url) = (&pools, &registry_url);
        async move {
            let mut out = Vec::<u8>::new();
            run_with_writer(
                pools,
                registry_url,
                std::path::Path::new("."),
                list,
                &mut out,
            )
            .await
            .unwrap_or_else(|e| panic!("{e}"));
            String::from_utf8(out).unwrap()
        }
    };
    run(args(&["ensure-tenant-roles"])).await;
    let role: String = rustango::sql::sqlx::query_scalar(
        "SELECT rolname::text FROM pg_roles WHERE rolname LIKE 'rgo\\_t\\_%' \
         AND has_schema_privilege(rolname, 'trole_src', 'USAGE')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let other = format!("rustango_trole_{}", std::process::id());
    let mut conn = pool.acquire().await.unwrap();
    for stmt in [
        // Under the registry login's default privileges for the role.
        "CREATE TYPE trole_src.mood AS ENUM ('ok')".to_owned(),
        format!("CREATE ROLE {other}"),
        format!("GRANT USAGE, CREATE ON SCHEMA trole_src TO {other}"),
        format!("SET ROLE {other}"),
        format!(
            "ALTER DEFAULT PRIVILEGES IN SCHEMA trole_src GRANT SELECT ON TABLES TO \"{role}\""
        ),
        "CREATE TABLE trole_src.theirs (id INT)".to_owned(),
        "RESET ROLE".to_owned(),
    ] {
        rustango::testkit::sql::query(&stmt)
            .execute(&mut *conn)
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    drop(conn);
    let role_exists = || async {
        let n: i64 = rustango::sql::sqlx::query_scalar(
            "SELECT count(*) FROM pg_roles WHERE rolname::text = $1",
        )
        .bind(&role)
        .fetch_one(&pool)
        .await
        .unwrap();
        n == 1
    };
    let mut targets = Vec::new();
    for (slug, kept) in [("trole-a", true), ("trole-b", false)] {
        let dst = ScratchDb::create(&base_url, "rustango_trole_dst").await;
        let out = run(args(&[
            "migrate-tenant-storage",
            slug,
            "--to",
            "database",
            "--database-url",
            dst.url(),
            "--drain-secs",
            "0",
        ]))
        .await;
        assert!(!out.contains("was not dropped"), "{out}");
        assert_eq!(out.contains("login role stays"), kept, "{out}");
        assert_eq!(role_exists().await, kept, "{slug}: {out}");
        targets.push(dst);
    }
    let rows: i64 = rustango::sql::sqlx::query_scalar("SELECT count(*) FROM trole_src.theirs")
        .fetch_one(&pool)
        .await
        .expect("the old copy is untouched");
    assert_eq!(rows, 0);
    pool.close().await;
    drop((targets, registry));
    sqlx_exec(&shared, &format!("DROP ROLE {other}")).await;
}

async fn set_active(pool: &PgPool, slug: &str, active: bool) {
    Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .update()
        .set_typed(Org::active.set(active))
        .execute_on(pool)
        .await
        .unwrap();
}

/// Poll until the move has taken `slug` offline.
async fn wait_inactive(pool: &PgPool, slug: &str, secs: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while org_row(pool, slug).await.active {
        assert!(
            std::time::Instant::now() < deadline,
            "the tenant stayed active for the move"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn org_row(pool: &PgPool, slug: &str) -> Org {
    Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .fetch_on(pool)
        .await
        .unwrap()
        .remove(0)
}

async fn sqlx_exec(pool: &PgPool, sql: &str) {
    rustango::testkit::sql::query(sql)
        .execute(pool)
        .await
        .unwrap();
}

/// A migrated registry of the test's own: other suites' extensions on the
/// shared DB stay out of reach.
async fn private_registry(prefix: &str) -> (ScratchDb, PgPool) {
    let db = ScratchDb::create(&std::env::var("DATABASE_URL").unwrap(), prefix).await;
    let pool = PgPool::connect(db.url()).await.unwrap();
    rustango::migrate::apply_all(&pool.clone().into())
        .await
        .unwrap();
    (db, pool)
}

async fn extensions(pool: &PgPool) -> Vec<String> {
    rustango::sql::sqlx::query_scalar("SELECT extname::text FROM pg_extension ORDER BY 1")
        .fetch_all(pool)
        .await
        .unwrap()
}

// Suppress unused-import warning when the file's only consumer
// is the test runner.
#[allow(dead_code)]
fn _force_use_arc() {
    let _: Option<Arc<TenantPools<rustango::sql::sqlx::Postgres>>> = None;
}

/// An extension the target has but another role owns cannot be moved by
/// the restore's `ALTER EXTENSION`: refused before the drain, not after it.
#[tokio::test]
async fn a_foreign_owned_extension_on_the_target_is_refused_up_front() {
    let _g = live_lock().lock().await;
    let Some(shared) = pool().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let base_url = std::env::var("DATABASE_URL").unwrap();
    let (registry, pool) = private_registry("rustango_tforeign_reg").await;
    let registry_url = registry.url().to_owned();
    for stmt in [
        "CREATE SCHEMA tforeign_ext",
        "CREATE EXTENSION citext WITH SCHEMA tforeign_ext",
        "CREATE SCHEMA tforeign_src",
        "CREATE TABLE tforeign_src.rustango_users (id BIGSERIAL PRIMARY KEY, username tforeign_ext.citext NOT NULL)",
    ] {
        sqlx_exec(&pool, stmt).await;
    }
    let dst_db = ScratchDb::create(&base_url, "rustango_tforeign_dst").await;
    // The target's owner, not a superuser; the extension is the superuser's.
    let role = format!("rustango_tforeign_{}", std::process::id());
    sqlx_exec(&shared, &format!("CREATE ROLE {role} LOGIN PASSWORD 'pw'")).await;
    sqlx_exec(
        &shared,
        &format!("ALTER DATABASE \"{}\" OWNER TO {role}", dst_db.name()),
    )
    .await;
    let dst = PgPool::connect(dst_db.url()).await.unwrap();
    for stmt in [
        "CREATE SCHEMA tforeign_ext".to_owned(),
        "CREATE EXTENSION citext WITH SCHEMA tforeign_ext".to_owned(),
        format!("GRANT USAGE ON SCHEMA tforeign_ext TO {role}"),
    ] {
        sqlx_exec(&dst, &stmt).await;
    }
    dst.close().await;
    let (scheme, rest) = dst_db.url().split_once("://").unwrap();
    let host = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    std::env::set_var(
        "RUSTANGO_TFOREIGN_DST",
        format!("{scheme}://{role}:pw@{host}"),
    );

    let mut org = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "tforeign".into();
        o.display_name = "Moved".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("tforeign_src".into());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&pool.clone().into()).await.unwrap();
    let pools = TenantPools::with_secrets(pool.clone(), ChainSecretsResolver::standard());
    let started = std::time::Instant::now();
    let mut out = Vec::<u8>::new();
    let res = run_with_writer(
        &pools,
        &registry_url,
        std::path::Path::new("."),
        args(&[
            "migrate-tenant-storage",
            "tforeign",
            "--to",
            "database",
            "--database-url",
            "env://RUSTANGO_TFOREIGN_DST",
            "--drain-secs",
            "5",
        ]),
        &mut out,
    )
    .await;
    let err = res
        .expect_err("a foreign-owned extension must be refused")
        .to_string();
    assert!(
        err.contains("citext") && err.contains("owned by another role"),
        "{err}"
    );
    assert!(started.elapsed().as_secs() < 5, "refused after the drain");
    assert!(org_row(&pool, "tforeign").await.active, "left inactive");
    pool.close().await;
    drop(dst_db);
    sqlx_exec(&shared, &format!("DROP ROLE {role}")).await;
}

/// Moving into a schema another tenant uses is refused before any copy.
#[tokio::test]
async fn migrate_tenant_storage_refuses_a_schema_another_tenant_uses() {
    let _g = live_lock().lock().await;
    let Some((db, pool)) = fresh_registry("rustango_mts_used_schema").await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    // `NULL` schema_name: the slug is the schema.
    let mut owner = rustango::testkit::org_with(|o| {
        o.slug = "taken_schema".into();
        o.display_name = "Owner".into();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = None;
    });
    owner.insert(&pool.clone().into()).await.unwrap();
    let mut mover = rustango::testkit::org_with(|o| {
        o.slug = "mover".into();
        o.display_name = "Mover".into();
        o.database_url = Some("postgres://example@db.example.com/mover".into());
    });
    mover.insert(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::new(pool.clone());
    let registry_url = db.url().to_owned();
    let mut buf = Vec::<u8>::new();
    let res = run_with_writer(
        &pools,
        &registry_url,
        &std::env::temp_dir(),
        args(&[
            "migrate-tenant-storage",
            "mover",
            "--to",
            "schema",
            "--schema-name",
            "taken_schema",
            "--dry-run",
        ]),
        &mut buf,
    )
    .await;
    let err = res.expect_err("a used schema must be refused");
    assert!(err.to_string().contains("already used"), "{err}");
}

/// A move carries only the tenant's own schema or database, so a tenant with
/// siblings is refused before anything is printed, both ways and in a dry run.
#[tokio::test]
async fn migrate_tenant_storage_refuses_a_tenant_with_siblings() {
    let _g = live_lock().lock().await;
    let Some((db, pool)) = fresh_registry("rustango_mts_siblings").await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    movable_tenant(&pool, "sib_db", "postgres://example@db.example.com/sib_db").await;
    let mut in_schema = rustango::testkit::org_with(|o| {
        o.slug = "sib_schema".into();
        o.display_name = "Schema".into();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = None;
    });
    in_schema.insert(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::new(pool.clone());
    let run = |a: Vec<&'static str>| {
        let (pools, url) = (&pools, db.url());
        async move {
            let mut out = Vec::<u8>::new();
            let dir = std::env::temp_dir();
            let done = run_with_writer(pools, url, &dir, args(&a), &mut out).await;
            let out = String::from_utf8_lossy(&out).into_owned();
            (done.map_err(|e| e.to_string()), out)
        }
    };
    let to_schema = vec!["migrate-tenant-storage", "sib_db", "--to", "schema"];
    let to_database = vec![
        "migrate-tenant-storage",
        "sib_schema",
        "--to",
        "database",
        "--database-url",
        "postgres://example@db.example.com/new_home",
    ];
    for (slug, logical, physical) in [
        // A tenant's own name is no sibling.
        ("sib_db", None, "sib_db"),
        ("sib_db", Some("warehouse"), "sib_db_warehouse"),
        ("sib_schema", Some("warehouse"), "sib_schema_warehouse"),
    ] {
        rustango::sql::sqlx::query(
            "INSERT INTO rustango_tenant_siblings (org_slug, place, logical, physical) \
             VALUES ($1, 'db.example.com:5432/x', $2, $3)",
        )
        .bind(slug)
        .bind(logical)
        .bind(physical)
        .execute(&pool)
        .await
        .unwrap();
        if logical.is_none() {
            let (done, _) = run([&to_schema[..], &["--dry-run"]].concat()).await;
            let text = done.err().unwrap_or_default();
            assert!(!text.contains("sibling"), "an own name blocked it: {text}");
        }
    }
    for (base, held) in [
        (to_schema, "sib_db_warehouse"),
        (to_database, "sib_schema_warehouse"),
    ] {
        for extra in [&["--dry-run"][..], &[]] {
            let (done, out) = run([&base[..], extra].concat()).await;
            let e = done.expect_err("siblings would stay behind");
            assert!(e.contains(held) && e.contains("cannot move them"), "{e}");
            assert!(e.contains("copy the data"), "no way out: {e}");
            assert!(out.is_empty(), "something ran first: {out}");
        }
    }
    assert!(org_row(&pool, "sib_db").await.active, "left inactive");
}

/// A dry run refuses what the move would refuse before the tenant goes
/// offline: no client tools, a schema that exists, and a target `public`
/// that holds data.
#[tokio::test]
async fn a_dry_run_refuses_what_the_move_refuses() {
    let _g = live_lock().lock().await;
    if pool().await.is_none() || !has_pg_dump() {
        eprintln!("skipping: DATABASE_URL or pg_dump missing");
        return;
    }
    let (registry, pool) = private_registry("rustango_drychk_reg").await;
    let admin = std::env::var("DATABASE_URL").unwrap();
    let src = ScratchDb::create(&admin, "rustango_drychk_src").await;
    let full = ScratchDb::create(&admin, "rustango_drychk_full").await;
    let full_pool = PgPool::connect(full.url()).await.unwrap();
    sqlx_exec(&full_pool, "CREATE TABLE notes (id INT)").await;
    full_pool.close().await;
    movable_tenant(&pool, "drychk", src.url()).await;
    let mut in_schema = rustango::testkit::org_with(|o| {
        o.slug = "drychk_s".into();
        o.display_name = "Schema".into();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = None;
    });
    in_schema.insert(&pool.clone().into()).await.unwrap();
    sqlx_exec(&pool, "CREATE SCHEMA drychk_s").await;
    sqlx_exec(&pool, "CREATE SCHEMA drychk_there").await;

    let pools = TenantPools::new(pool.clone());
    let dry = |a: Vec<String>| {
        let (pools, url) = (&pools, registry.url());
        async move {
            let mut out = Vec::<u8>::new();
            let argv = [&["migrate-tenant-storage".to_owned()][..], &a].concat();
            run_with_writer(pools, url, std::path::Path::new("."), argv, &mut out)
                .await
                .map_err(|e| e.to_string())
        }
    };
    let into_schema = |schema: &str| {
        args(&[
            "drychk",
            "--to",
            "schema",
            "--schema-name",
            schema,
            "--dry-run",
        ])
    };
    let into_database = |url: &str| {
        args(&[
            "drychk_s",
            "--to",
            "database",
            "--database-url",
            url,
            "--dry-run",
        ])
    };
    dry(into_schema("drychk_new")).await.expect("free");
    let e = dry(into_schema("drychk_there")).await.expect_err("taken");
    assert!(e.contains(SCHEMA_EXISTS), "{e}");
    let e = dry(into_database(full.url())).await.expect_err("not empty");
    assert!(e.contains("must be empty"), "{e}");
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::set_var("PATH", "/no/such/dir");
    let e = dry(into_schema("drychk_new")).await;
    std::env::set_var("PATH", path);
    let e = e.expect_err("no pg_dump");
    assert!(e.contains("pg_dump"), "{e}");
    assert!(!schema_exists(&pool, "drychk_new").await, "made something");
    assert!(org_row(&pool, "drychk").await.active);
    pool.close().await;
}

/// Runs the real `pg_dump`, then fails when the arguments hold `cut`: all
/// of the output came, and the exit code says it did not.
#[cfg(unix)]
fn failing_pg_dump(cut: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = std::env::var("PATH").unwrap();
    let script = format!(
        "#!/bin/sh\nPATH='{path}'\npg_dump \"$@\" || exit $?\n\
         case \"$*\" in *{cut}*) echo 'pg_dump: error: connection lost' >&2; exit 1;; esac\n"
    );
    let file = dir.path().join("pg_dump");
    std::fs::write(&file, script).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));
    dir
}

/// A move that fails after the restore committed drops its copy and says
/// so, whether the dump, the tenant's row or the target is at fault: the
/// tenant is back on its old storage and the next try goes through.
#[cfg(unix)]
#[tokio::test]
async fn a_move_failing_after_the_restore_leaves_no_copy() {
    let _g = live_lock().lock().await;
    if pool().await.is_none() || !has_pg_dump() {
        eprintln!("skipping: DATABASE_URL or pg_dump missing");
        return;
    }
    let (registry, pool) = private_registry("rustango_late_reg").await;
    let admin = std::env::var("DATABASE_URL").unwrap();
    let src = ScratchDb::create(&admin, "rustango_late_src").await;
    let src_pool = PgPool::connect(src.url()).await.unwrap();
    sqlx_exec(
        &src_pool,
        "CREATE TABLE rustango_users (id BIGSERIAL PRIMARY KEY)",
    )
    .await;
    src_pool.close().await;
    movable_tenant(&pool, "late", src.url()).await;
    let pools = TenantPools::new(pool.clone());
    let go = || move_into_schema(&pools, registry.url(), "late", "late_s");
    let back = |what: &'static str| {
        let pool = &pool;
        async move {
            let org = org_row(pool, "late").await;
            assert!(org.active, "{what}: left inactive");
            assert_eq!(org.storage_mode, StorageMode::Database, "{what}");
            assert!(
                !schema_exists(pool, "late_s").await,
                "{what}: a copy is left"
            );
        }
    };

    // The dump into the schema dies at its end.
    let path = std::env::var_os("PATH").unwrap();
    let cut = failing_pg_dump("--schema=");
    let e = go().await;
    std::env::set_var("PATH", &path);
    drop(cut);
    let e = e.expect_err("a cut dump");
    assert!(
        e.contains("connection lost") && e.contains("the restored schema was dropped"),
        "{e}"
    );
    back("cut dump").await;
    assert_eq!(move_data_steps(&pool).await, ["started", "failed"]);

    // The switch is refused.
    sqlx_exec(
        &pool,
        "CREATE FUNCTION no_switch() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'no switch today'; END $$",
    )
    .await;
    sqlx_exec(
        &pool,
        "CREATE TRIGGER no_switch BEFORE UPDATE OF storage_mode ON rustango_orgs \
         FOR EACH ROW EXECUTE FUNCTION no_switch()",
    )
    .await;
    let e = go().await.expect_err("no switch");
    assert!(e.contains("the restored schema was dropped"), "{e}");
    back("failed switch").await;
    sqlx_exec(&pool, "DROP TRIGGER no_switch ON rustango_orgs").await;

    go().await.expect("the next try");
    assert_eq!(
        org_row(&pool, "late").await.storage_mode,
        StorageMode::Schema
    );

    let steps = move_data_steps(&pool).await;
    assert_eq!(steps, ["started", "ok"], "the step ends with its run");

    // Into a database: the target is the operator's, so the error says it.
    let target = ScratchDb::create(&admin, "rustango_late_to").await;
    let cut = failing_pg_dump("--schema=");
    let mut out = Vec::<u8>::new();
    let e = run_with_writer(
        &pools,
        registry.url(),
        std::path::Path::new("."),
        args(&[
            "migrate-tenant-storage",
            "late",
            "--to",
            "database",
            "--database-url",
            target.url(),
            "--drain-secs",
            "0",
        ]),
        &mut out,
    )
    .await;
    std::env::set_var("PATH", &path);
    drop(cut);
    let e = e.expect_err("a cut dump").to_string();
    assert!(
        e.contains("recreate the target database before a rerun"),
        "{e}"
    );
    let org = org_row(&pool, "late").await;
    assert!(org.active && org.storage_mode == StorageMode::Schema);
    assert!(
        schema_exists(&pool, "late_s").await,
        "the source was dropped"
    );
    pool.close().await;
}

/// A dry run checks the source login: a source URL that does not resolve
/// is refused, not reported as fine.
#[tokio::test]
async fn migrate_tenant_storage_dry_run_checks_the_source_login() {
    let _g = live_lock().lock().await;
    let Some((db, pool)) = fresh_registry("rustango_mts_dry_login").await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let mut lost = rustango::testkit::org_with(|o| {
        o.slug = "lost".into();
        o.display_name = "Lost".into();
        o.database_url = Some("env://RUSTANGO_MTS_DRY_LOGIN_UNSET".into());
    });
    lost.insert(&pool.clone().into()).await.unwrap();

    let pools = TenantPools::new(pool.clone());
    let mut buf = Vec::<u8>::new();
    let res = run_with_writer(
        &pools,
        db.url(),
        &std::env::temp_dir(),
        args(&[
            "migrate-tenant-storage",
            "lost",
            "--to",
            "schema",
            "--dry-run",
        ]),
        &mut buf,
    )
    .await;
    let out = String::from_utf8_lossy(&buf);
    assert!(
        res.is_err(),
        "the dry run passed a source it cannot log in with: {out}"
    );
    assert!(!out.contains("[dry-run]"), "{out}");
}

/// The refusal `create-tenant` gives for a schema that already exists.
const SCHEMA_EXISTS: &str = "already exists — choose another schema name";

fn has_pg_dump() -> bool {
    let found = std::process::Command::new("pg_dump")
        .arg("--version")
        .output()
        .is_ok();
    assert!(
        found || std::env::var("CI").is_err(),
        "CI needs pg_dump and psql"
    );
    found
}

/// A database-mode tenant whose database holds `rustango_users`.
async fn movable_tenant(pool: &PgPool, slug: &str, src_url: &str) {
    let mut org = rustango::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = slug.into();
        o.display_name = slug.into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.database_url = Some(src_url.into());
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&pool.clone().into()).await.unwrap();
}

async fn move_into_schema(
    pools: &TenantPools<rustango::sql::sqlx::Postgres>,
    registry_url: &str,
    slug: &str,
    schema: &str,
) -> Result<(), String> {
    let mut out = Vec::<u8>::new();
    run_with_writer(
        pools,
        registry_url,
        std::path::Path::new("."),
        args(&[
            "migrate-tenant-storage",
            slug,
            "--to",
            "schema",
            "--schema-name",
            schema,
            "--drain-secs",
            "0",
        ]),
        &mut out,
    )
    .await
    .map_err(|e| e.to_string())
}

async fn schema_exists(pool: &PgPool, schema: &str) -> bool {
    rustango::sql::sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_namespace WHERE nspname = $1",
    )
    .bind(schema)
    .fetch_one(pool)
    .await
    .unwrap()
        == 1
}

/// The `move_data` statuses of the newest run, in order.
async fn move_data_steps(pool: &PgPool) -> Vec<String> {
    use rustango::sql::FetcherPool as _;
    use rustango::tenancy::provision_store::ProvisioningEvent;
    let events = ProvisioningEvent::objects().filter("step", "move_data");
    let events = events.order_by(&[("run_id", false), ("seq", false)]);
    let events = events.fetch(&pool.clone().into()).await.unwrap();
    let last = events.last().map(|e| e.run_id);
    let of_last = events.into_iter().filter(|e| Some(e.run_id) == last);
    of_last.map(|e| e.status).collect()
}

/// A tenant switched off or on while the move is planned: the plan was made
/// for the other state, so nothing moves and the switch stays.
#[tokio::test]
async fn a_move_sees_a_tenant_switched_off_meanwhile() {
    let _g = live_lock().lock().await;
    if pool().await.is_none() || !has_pg_dump() {
        eprintln!("skipping: DATABASE_URL or pg_dump missing");
        return;
    }
    let (registry, pool) = private_registry("rustango_flip_reg").await;
    let admin = std::env::var("DATABASE_URL").unwrap();
    let src = ScratchDb::create(&admin, "rustango_flip_src").await;
    let src_pool = PgPool::connect(src.url()).await.unwrap();
    sqlx_exec(
        &src_pool,
        "CREATE TABLE rustango_users (id BIGSERIAL PRIMARY KEY)",
    )
    .await;
    src_pool.close().await;
    movable_tenant(&pool, "flip", src.url()).await;
    let pools = TenantPools::new(pool.clone());
    // The run opens after the plan and before the recheck.
    sqlx_exec(
        &pool,
        "CREATE FUNCTION flip() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN UPDATE rustango_orgs SET active = NOT active; RETURN NEW; END $$",
    )
    .await;
    sqlx_exec(
        &pool,
        "CREATE TRIGGER flip AFTER INSERT ON rustango_provisioning_runs \
         FOR EACH ROW EXECUTE FUNCTION flip()",
    )
    .await;
    for after in [false, true] {
        let e = move_into_schema(&pools, registry.url(), "flip", "flip_s").await;
        let e = e.expect_err("switched meanwhile");
        assert!(e.contains("changed meanwhile"), "{e}");
        let org = org_row(&pool, "flip").await;
        assert_eq!(org.active, after, "the switch was undone");
        assert_eq!(org.storage_mode, StorageMode::Database);
        assert!(!schema_exists(&pool, "flip_s").await, "a copy is left");
    }
    pool.close().await;
}

/// A schema no tenant claims but that exists is refused like `create-tenant`
/// refuses it, before the tenant goes offline, and is left as it was.
#[tokio::test]
async fn migrate_into_an_existing_schema_is_refused_up_front() {
    let _g = live_lock().lock().await;
    if pool().await.is_none() || !has_pg_dump() {
        eprintln!("skipping: DATABASE_URL or pg_dump missing");
        return;
    }
    let (registry, pool) = private_registry("rustango_t1487_reg").await;
    let src = ScratchDb::create(
        &std::env::var("DATABASE_URL").unwrap(),
        "rustango_t1487_src",
    )
    .await;
    let src_pool = PgPool::connect(src.url()).await.unwrap();
    sqlx_exec(
        &src_pool,
        "CREATE TABLE rustango_users (id BIGSERIAL PRIMARY KEY)",
    )
    .await;
    src_pool.close().await;
    movable_tenant(&pool, "t1487", src.url()).await;
    sqlx_exec(&pool, "CREATE SCHEMA t1487_other").await;
    sqlx_exec(&pool, "CREATE TABLE t1487_other.keep (id INT)").await;

    let pools = TenantPools::new(pool.clone());
    let err = move_into_schema(&pools, registry.url(), "t1487", "t1487_other")
        .await
        .expect_err("an existing schema must be refused");
    assert!(err.contains(SCHEMA_EXISTS), "{err}");
    let org = org_row(&pool, "t1487").await;
    assert!(org.active, "left inactive");
    assert_eq!(org.storage_mode, StorageMode::Database);
    let kept: i64 = rustango::sql::sqlx::query_scalar("SELECT count(*) FROM t1487_other.keep")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, 0, "the other schema's table is gone");
    pool.close().await;
}

/// Only `public` moves, so data in another schema is named and refused, not
/// left in a database the operator is then told to drop. An extension's own
/// schema and an empty one are no reason to refuse.
#[tokio::test]
async fn a_move_into_a_schema_refuses_data_beside_public() {
    let _g = live_lock().lock().await;
    if pool().await.is_none() || !has_pg_dump() {
        eprintln!("skipping: DATABASE_URL or pg_dump missing");
        return;
    }
    let (registry, pool) = private_registry("rustango_beside_reg").await;
    let src = ScratchDb::create(
        &std::env::var("DATABASE_URL").unwrap(),
        "rustango_beside_src",
    )
    .await;
    let src_pool = PgPool::connect(src.url()).await.unwrap();
    for sql in [
        "CREATE TABLE rustango_users (id BIGSERIAL PRIMARY KEY)",
        "CREATE SCHEMA empty_one",
        "CREATE SCHEMA ext",
        "CREATE EXTENSION citext SCHEMA ext",
        "CREATE SCHEMA reporting",
        "CREATE TABLE reporting.sales (id INT)",
    ] {
        sqlx_exec(&src_pool, sql).await;
    }
    src_pool.close().await;
    movable_tenant(&pool, "beside", src.url()).await;
    let pools = TenantPools::new(pool.clone());
    let err = move_into_schema(&pools, registry.url(), "beside", "beside_s")
        .await
        .expect_err("data would stay behind");
    assert!(err.contains("these schemas: reporting;"), "{err}");
    assert!(org_row(&pool, "beside").await.active, "left inactive");
    assert!(!schema_exists(&pool, "beside_s").await);
    pool.close().await;
}

/// Without the client tools the move is refused while the tenant is online.
#[tokio::test]
async fn a_move_without_pg_dump_is_refused_while_online() {
    let _g = live_lock().lock().await;
    if pool().await.is_none() {
        eprintln!("skipping: DATABASE_URL missing");
        return;
    }
    let (registry, pool) = private_registry("rustango_nodump_reg").await;
    let src = ScratchDb::create(
        &std::env::var("DATABASE_URL").unwrap(),
        "rustango_nodump_src",
    )
    .await;
    let src_pool = PgPool::connect(src.url()).await.unwrap();
    sqlx_exec(
        &src_pool,
        "CREATE TABLE rustango_users (id BIGSERIAL PRIMARY KEY)",
    )
    .await;
    src_pool.close().await;
    movable_tenant(&pool, "nodump", src.url()).await;

    let pools = TenantPools::new(pool.clone());
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::set_var("PATH", "/no/such/dir");
    let mut out = Vec::<u8>::new();
    let argv = [
        "migrate-tenant-storage",
        "nodump",
        "--to",
        "schema",
        "--schema-name",
        "nodump_new",
        "--drain-secs",
        "0",
    ];
    let moved = run_with_writer(
        &pools,
        registry.url(),
        std::path::Path::new("."),
        args(&argv),
        &mut out,
    )
    .await;
    std::env::set_var("PATH", path);
    let err = moved.expect_err("no pg_dump").to_string();
    assert!(err.contains("pg_dump"), "{err}");
    let out = String::from_utf8(out).unwrap();
    assert!(!out.contains("deactivating"), "it went offline: {out}");
    assert!(org_row(&pool, "nodump").await.active);
    assert!(!schema_exists(&pool, "nodump_new").await);
    pool.close().await;
}

/// A move and a create racing for one schema never both get it; the
/// loser gets the usual refusal.
#[tokio::test]
async fn a_move_and_a_create_racing_for_one_schema_never_share_it() {
    use rustango::tenancy::manage::api::{create_tenant, CreateTenantOpts};
    let _g = live_lock().lock().await;
    if pool().await.is_none() || !has_pg_dump() {
        eprintln!("skipping: DATABASE_URL or pg_dump missing");
        return;
    }
    let (registry, pool) = private_registry("rustango_t1487_race").await;
    let registry_url = registry.url().to_owned();
    let src = ScratchDb::create(&std::env::var("DATABASE_URL").unwrap(), "rustango_t1487_rs").await;
    let src_pool = PgPool::connect(src.url()).await.unwrap();
    sqlx_exec(
        &src_pool,
        "CREATE TABLE rustango_users (id BIGSERIAL PRIMARY KEY)",
    )
    .await;
    src_pool.close().await;
    let pools = Arc::new(TenantPools::new(pool.clone()));
    let (mut moves, mut creates) = (0, 0);
    for round in 0..8u64 {
        let (mover, schema) = (format!("t1487-m{round}"), format!("t1487_s{round}"));
        movable_tenant(&pool, &mover, src.url()).await;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        // In this task: the verb's future is not `Send`.
        let moved = async {
            barrier.wait().await;
            move_into_schema(&pools, &registry_url, &mover, &schema).await
        };
        let created = {
            let (pools, url, barrier) = (pools.clone(), registry_url.clone(), barrier.clone());
            let schema = schema.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                // Spread the create over the move's whole run.
                tokio::time::sleep(std::time::Duration::from_millis(round * 400)).await;
                let opts = CreateTenantOpts::default()
                    .with_mode(StorageMode::Schema)
                    .with_schema_name(Some(schema))
                    .with_no_migrate(true);
                let dir = std::path::Path::new("no-migrations");
                let slug = format!("t1487-c{round}");
                let opts = rustango::testkit::routed_opts(&slug, opts);
                create_tenant(&pools, &url, dir, &slug, opts)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
        };
        let (moved, created) = tokio::join!(moved, created);
        let created = created.unwrap();
        match (&moved, &created) {
            (Ok(()), Err(e)) => {
                assert!(
                    e.contains(SCHEMA_EXISTS) || e.contains("already used"),
                    "{e}"
                );
                moves += 1;
            }
            (Err(e), Ok(())) => {
                assert!(e.contains(SCHEMA_EXISTS), "round {round}: {e}");
                assert!(org_row(&pool, &mover).await.active, "left inactive");
                assert!(
                    schema_exists(&pool, &schema).await,
                    "the move dropped the create's schema"
                );
                creates += 1;
            }
            other => panic!("round {round}: both or neither got `{schema}`: {other:?}"),
        }
    }
    // Which side wins is up to the scheduler; every round above already
    // checked that exactly one got the schema.
    eprintln!("race outcomes: {moves} moves / {creates} creates");
    pool.close().await;
}

/// Fails every write once the move starts going offline.
struct FailsOffline(Vec<u8>);

impl std::io::Write for FailsOffline {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        if String::from_utf8_lossy(&self.0).contains("deactivating") {
            return Err(std::io::Error::other("closed"));
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A move that stops after claiming its schema drops it again.
#[tokio::test]
async fn a_move_failing_before_the_copy_drops_its_schema() {
    let _g = live_lock().lock().await;
    if pool().await.is_none() {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    }
    let (registry, pool) = private_registry("rustango_t1487_rel").await;
    let src = ScratchDb::create(
        &std::env::var("DATABASE_URL").unwrap(),
        "rustango_t1487_rsrc",
    )
    .await;
    movable_tenant(&pool, "t1487-rel", src.url()).await;
    let pools = TenantPools::new(pool.clone());
    let mut out = FailsOffline(Vec::new());
    let res = run_with_writer(
        &pools,
        registry.url(),
        std::path::Path::new("."),
        args(&[
            "migrate-tenant-storage",
            "t1487-rel",
            "--to",
            "schema",
            "--schema-name",
            "t1487_rel",
            "--drain-secs",
            "0",
        ]),
        &mut out,
    )
    .await;
    assert!(res.is_err(), "the writer failure was swallowed");
    assert!(
        !schema_exists(&pool, "t1487_rel").await,
        "the claimed schema was left behind"
    );
    assert!(org_row(&pool, "t1487-rel").await.active);
    pool.close().await;
}
