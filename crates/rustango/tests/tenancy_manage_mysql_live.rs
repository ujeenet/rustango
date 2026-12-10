//! MySQL counterpart of `tenancy_manage_sqlite_live.rs`. Exercises
//! the full tenancy CLI cycle (`migrate-registry` → `create-tenant`
//! → `list-tenants`) against MySQL 8+.
//!
//! Pins the dialect-aware migration DDL emission contract on MySQL —
//! the generated system migration must emit `BIGINT NOT NULL AUTO_INCREMENT`
//! for `Auto<i64>` PKs (the MySQL equivalent of the SQLite
//! `INTEGER PRIMARY KEY AUTOINCREMENT` fix in slice 30).
//!
//! Skip-on-unset via `MYSQL_TEST_URL`.

#![cfg(all(feature = "mysql", feature = "tenancy"))]

use rustango::sql::sqlx;
use rustango::tenancy::TenantPools;
use tokio::sync::Mutex;

#[path = "support/scratch_db.rs"]
mod scratch_db;
use scratch_db::ScratchDb;

/// Suite-wide lock. Both tests in this file `DROP TABLE` the shared
/// registry tables and then re-run `migrate-registry`; without
/// serialization the parallel harness races and trips MySQL error 1050
/// or partial-drop FK errors.
fn live_lock() -> &'static Mutex<()> {
    use std::sync::OnceLock;
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

/// Each run owns its registry and tenant databases, so a parallel suite on
/// the same server cannot drop the tables under it. The guards drop them.
struct Dbs {
    _registry: ScratchDb,
    _tenant: ScratchDb,
    tenant_url: String,
}

async fn pools_or_skip() -> Option<(TenantPools<sqlx::MySql>, String, Dbs)> {
    let admin_url = std::env::var("MYSQL_TEST_URL").ok()?;
    let registry = ScratchDb::create(&admin_url, "rustango_tml_reg").await;
    let tenant = ScratchDb::create(&admin_url, "rustango_tml_ten").await;
    let url = registry.url().to_owned();
    let dbs = Dbs {
        tenant_url: tenant.url().to_owned(),
        _registry: registry,
        _tenant: tenant,
    };
    let pool = sqlx::MySqlPool::connect(&url)
        .await
        .expect("connect to the scratch registry");
    Some((TenantPools::<sqlx::MySql>::new(pool), url, dbs))
}

#[tokio::test]
async fn tenancy_manage_run_dispatches_init_then_create_then_list_on_mysql() {
    let _g = live_lock().lock().await;
    let Some((pools, url, dbs)) = pools_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let migrations_dir = tempfile::tempdir().expect("migrations tempdir");

    let tenant_url = dbs.tenant_url.clone();

    // Step 1: migrate-registry generates the framework's registry-scope
    // `system/migrations/` on demand from the compiled models and applies
    // them against MySQL. The runner must emit MySQL-flavored DDL
    // (`BIGINT AUTO_INCREMENT PRIMARY KEY`, `DATETIME(6)`, `JSON`,
    // backtick identifiers) — not PG-flavored `BIGSERIAL` / `TIMESTAMPTZ`.
    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        &pools,
        &url,
        migrations_dir.path(),
        vec!["migrate-registry".to_owned()],
        &mut buf,
    )
    .await
    .expect("migrate-registry");

    // Verify rustango_orgs exists. Pull its DDL via information_schema
    // and verify it carries MySQL-flavored types, not PG-only ones.
    let inner = pools.registry().as_mysql().unwrap();
    // CAST to CHAR so sqlx decodes into String — `information_schema`'s
    // COLUMN_TYPE has a binary collation on MySQL 8, which sqlx surfaces
    // as `SQL type BLOB` and rejects against a Rust `String` target.
    let create_sql: String = sqlx::query_scalar::<_, String>(
        "SELECT CAST(COLUMN_TYPE AS CHAR) FROM information_schema.columns \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'rustango_orgs' AND COLUMN_NAME = 'id'",
    )
    .fetch_one(inner)
    .await
    .expect("rustango_orgs.id column type");
    assert!(
        create_sql.to_lowercase().contains("bigint"),
        "expected MySQL-flavored BIGINT for Auto<i64> PK, got: {create_sql}"
    );

    // Step 3: create-tenant — INSERT against the registry. The Auto<i64>
    // PK must auto-fill via MySQL's AUTO_INCREMENT (was the bug surfaced
    // on SQLite — MySQL bypass would manifest the same way if the runner
    // emitted PG-only `BIGSERIAL`).
    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        &pools,
        &url,
        migrations_dir.path(),
        vec![
            "create-tenant".to_owned(),
            "acme".to_owned(),
            "--host-pattern".to_owned(),
            "acme.localhost".to_owned(),
            "--display-name".to_owned(),
            "Acme Corp".to_owned(),
            "--mode".to_owned(),
            "database".to_owned(),
            "--database-url".to_owned(),
            // The same MySQL server, a *different* database. This line
            // used to pass `url` — the registry's own — which is the
            // one target provisioning now refuses, because it runs the
            // tenant migration chain over the registry. The comment
            // already said "a parallel DATABASE name"; the code did not
            // do it.
            tenant_url.clone(),
        ],
        &mut buf,
    )
    .await
    .expect("create-tenant");

    // Step 4: list-tenants should now show `acme`.
    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        &pools,
        &url,
        migrations_dir.path(),
        vec!["list-tenants".to_owned()],
        &mut buf,
    )
    .await
    .expect("list-tenants");
    let out = String::from_utf8_lossy(&buf);
    assert!(
        out.contains("acme"),
        "list-tenants should mention `acme`, got:\n{out}"
    );

    // Step 5: flush --tenant clears the tenant database, never the registry (#2284).
    let run = |args: &[&str]| {
        let args = rustango::testkit::routed_args(args);
        let pools = &pools;
        let (url, dir) = (url.clone(), migrations_dir.path().to_owned());
        async move {
            let mut buf: Vec<u8> = Vec::new();
            rustango::tenancy::manage::run_with_writer(pools, &url, &dir, args, &mut buf)
                .await
                .map(|()| String::from_utf8_lossy(&buf).into_owned())
        }
    };
    let user = format!("flush-{}", std::process::id());
    run(&[
        "create-user",
        "acme",
        &user,
        "--skip-validation",
        "--password",
        "pw",
    ])
    .await
    .expect("create-user");
    let out = run(&["flush", "--tenant", "acme", "--yes"])
        .await
        .expect("flush --tenant acme");
    assert!(out.contains("cleared"), "{out}");
    assert!(
        run(&["set-superuser", "acme", &user, "--off"])
            .await
            .is_err(),
        "the tenant's user survived the flush"
    );
    let out = run(&["list-tenants"]).await.expect("list-tenants");
    assert!(out.contains("acme"), "flush touched the registry: {out}");
}

#[tokio::test]
async fn tenancy_manage_run_rejects_schema_mode_on_mysql_with_friendly_error() {
    let _g = live_lock().lock().await;
    let Some((pools, url, _dbs)) = pools_or_skip().await else {
        eprintln!("MYSQL_TEST_URL unset — skipping");
        return;
    };
    let migrations_dir = tempfile::tempdir().expect("migrations tempdir");

    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        &pools,
        &url,
        migrations_dir.path(),
        vec!["migrate-registry".to_owned()],
        &mut buf,
    )
    .await
    .expect("migrate-registry");

    let mut buf: Vec<u8> = Vec::new();
    let err = rustango::tenancy::manage::run_with_writer(
        &pools,
        &url,
        migrations_dir.path(),
        vec![
            "create-tenant".to_owned(),
            "schemamode_mysql".to_owned(),
            "--mode".to_owned(),
            "schema".to_owned(),
        ],
        &mut buf,
    )
    .await
    .expect_err("schema-mode on mysql should error");
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("schema") || msg.contains("postgres"),
        "expected error to mention schema-mode / Postgres, got: {err}"
    );
}
