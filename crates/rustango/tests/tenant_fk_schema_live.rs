#![cfg(all(feature = "tenancy", feature = "postgres"))]
//! #1645 — an FK an `ensure_*` path creates in a schema-mode tenant must
//! point inside that tenant's schema, never at a same-named table in
//! `public`. Runs in its own database so the looping `seed-permissions`
//! sees only this test's tenant. Reads `DATABASE_URL`; skips when unset.

use rustango::core::tenant::Org;
use rustango::core::Column as _;
use rustango::sql::sqlx;
use rustango::sql::{CounterPool as _, FetcherPool as _};
use rustango::tenancy::{manage, TenantPools};

#[path = "support/scratch_db.rs"]
mod scratch_db;
use scratch_db::ScratchDb;

/// FKs declared on `schema`'s tables whose target lives in another schema.
async fn cross_schema_fks(pool: &rustango::sql::PgPool, schema: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT c.conname || ' -> ' || tn.nspname || '.' || t.relname \
         FROM pg_constraint c \
         JOIN pg_class s ON s.oid = c.conrelid \
         JOIN pg_namespace sn ON sn.oid = s.relnamespace \
         JOIN pg_class t ON t.oid = c.confrelid \
         JOIN pg_namespace tn ON tn.oid = t.relnamespace \
         WHERE c.contype = 'f' AND sn.nspname = $1 AND tn.nspname <> $1",
    )
    .bind(schema)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Pools on the registry login, for DDL a tenant role may not run.
fn shared_login(registry: &rustango::sql::PgPool) -> TenantPools<rustango::sql::sqlx::Postgres> {
    TenantPools::new(registry.clone())
        .config(rustango::tenancy::TenantPoolsConfig::default().with_schema_tenant_roles(false))
}

async fn run(
    pools: &TenantPools<rustango::sql::sqlx::Postgres>,
    url: &str,
    parts: &[&str],
) -> Result<(), String> {
    let mut buf = Vec::new();
    let dir = std::env::temp_dir();
    let args = rustango::testkit::routed_args(parts);
    manage::run_with_writer(pools, url, &dir, args, &mut buf)
        .await
        .map_err(|e| format!("{e}: {}", String::from_utf8_lossy(&buf)))
}

#[tokio::test]
async fn seed_permissions_never_binds_a_tenant_fk_to_public() {
    let Ok(admin_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let db = ScratchDb::create(&admin_url, "rustango_t1645").await;
    let url = db.url().to_owned();

    // The registry's `public` holds every framework table, `rustango_users` included.
    let registry = rustango::sql::PgPool::connect(&url).await.unwrap();
    rustango::testkit::migrate_framework(&rustango::sql::Pool::from(registry.clone()))
        .await
        .unwrap();
    let pools = TenantPools::new(registry.clone());

    // A schema-mode tenant whose schema is still empty.
    let slug = "t1645-acme";
    run(
        &pools,
        &url,
        &["create-tenant", slug, "--mode", "schema", "--no-migrate"],
    )
    .await
    .unwrap();
    let org = Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .fetch(&rustango::sql::Pool::from(registry.clone()))
        .await
        .unwrap()
        .remove(0);
    let schema = org
        .schema_name
        .clone()
        .expect("schema-mode org has a schema");

    let res = run(&pools, &url, &["seed-permissions"]).await;
    assert_eq!(
        cross_schema_fks(&registry, &schema).await,
        Vec::<String>::new()
    );
    let err = res.expect_err("no rustango_users in the tenant: must refuse");
    let missing = format!(r#"relation "{schema}.rustango_users" does not exist"#);
    assert!(err.contains(&missing), "{err}");

    // Once the tenant has its own users table, the same path succeeds
    // and every FK stays inside the tenant.
    let scoped = shared_login(&registry).scoped_pool(&org).await.unwrap();
    rustango::testkit::migrate_framework(&scoped).await.unwrap();
    run(&pools, &url, &["seed-permissions"]).await.unwrap();
    assert_eq!(
        cross_schema_fks(&registry, &schema).await,
        Vec::<String>::new()
    );

    // UPGRADING's repair: drop the constraint, re-run `seed-permissions --slug`.
    let fks = [
        ("rustango_api_keys", "user_id"),
        ("rustango_role_permissions", "role_id"),
        ("rustango_user_roles", "user_id"),
        ("rustango_user_roles", "role_id"),
        ("rustango_user_permissions", "user_id"),
    ];
    for (table, column) in fks {
        rustango::testkit::sql::query(&format!(
            r#"ALTER TABLE "{schema}"."{table}" DROP CONSTRAINT "{table}_{column}_fkey""#
        ))
        .execute(&registry)
        .await
        .unwrap();
    }
    run(&pools, &url, &["seed-permissions", "--slug", slug])
        .await
        .unwrap();
    for (table, column) in fks {
        let target: String = sqlx::query_scalar(
            "SELECT tn.nspname FROM pg_constraint c \
             JOIN pg_class t ON t.oid = c.confrelid \
             JOIN pg_namespace tn ON tn.oid = t.relnamespace \
             JOIN pg_class s ON s.oid = c.conrelid \
             JOIN pg_namespace sn ON sn.oid = s.relnamespace \
             WHERE c.conname = $1 AND sn.nspname = $2",
        )
        .bind(format!("{table}_{column}_fkey"))
        .bind(&schema)
        .fetch_one(&registry)
        .await
        .unwrap_or_else(|e| panic!("{table}.{column} FK not re-created: {e}"));
        assert_eq!(target, schema, "{table}.{column}");
    }

    drop(scoped);
    drop(pools);
    registry.close().await;
}

/// A tenant whose seeding fails must not stop the next one (#2156).
#[tokio::test]
async fn seed_permissions_continues_past_a_failing_tenant() {
    let Ok(admin_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let db = ScratchDb::create(&admin_url, "rustango_t2156").await;
    let url = db.url().to_owned();
    let registry = rustango::sql::PgPool::connect(&url).await.unwrap();
    rustango::testkit::migrate_framework(&rustango::sql::Pool::from(registry.clone()))
        .await
        .unwrap();
    let pools = TenantPools::new(registry.clone());

    // `t2156-a-broken` has no users table, so its FKs cannot be added.
    // Created last, it still runs first: tenants go in slug order.
    for slug in ["t2156-b-ok", "t2156-a-broken"] {
        run(
            &pools,
            &url,
            &["create-tenant", slug, "--mode", "schema", "--no-migrate"],
        )
        .await
        .unwrap();
    }
    let ok = Org::objects()
        .where_(Org::slug.eq("t2156-b-ok".to_owned()))
        .fetch(&rustango::sql::Pool::from(registry.clone()))
        .await
        .unwrap()
        .remove(0);
    let scoped = shared_login(&registry).scoped_pool(&ok).await.unwrap();
    rustango::testkit::migrate_framework(&scoped).await.unwrap();

    let perms = || async {
        rustango::auth::permissions::Permission::objects()
            .count(&scoped)
            .await
            .unwrap_or(0)
    };
    assert_eq!(perms().await, 0);
    let err = run(&pools, &url, &["seed-permissions"])
        .await
        .expect_err("the broken tenant must fail the run");
    assert!(
        perms().await > 0,
        "the tenant after the broken one was not seeded"
    );
    assert!(err.contains("1 of 2 tenant(s) failed"), "{err}");
    let broken = err.find("failed `t2156-a-broken`").expect(&err);
    let seeded = err.find("seeded `t2156-b-ok`").expect(&err);
    assert!(broken < seeded, "tenants must run in slug order: {err}");

    drop(scoped);
    drop(pools);
    registry.close().await;
}

/// Logs of `migrate-tenants` on a schema tenant while `public` holds a
/// passkey. `existing`: the tenant had users before, as before 0.60.5.
#[cfg(all(feature = "passkey", feature = "runtime", feature = "testkit"))]
async fn migrate_logs_with_public_passkeys(
    db_name: &str,
    slug: &str,
    existing: bool,
) -> Option<String> {
    migrate_logs_with_public_passkeys_opts(db_name, slug, existing, false).await
}

/// As above; `fail_index` fails the run after the tenant's passkey table is made.
#[cfg(all(feature = "passkey", feature = "runtime", feature = "testkit"))]
async fn migrate_logs_with_public_passkeys_opts(
    db_name: &str,
    slug: &str,
    existing: bool,
    fail_index: bool,
) -> Option<String> {
    use rustango::sql::Auto;
    use tracing::instrument::WithSubscriber as _;
    let admin_url = std::env::var("DATABASE_URL").ok()?;
    let db = ScratchDb::create(&admin_url, db_name).await;
    let url = db.url().to_owned();
    let registry = rustango::sql::PgPool::connect(&url).await.unwrap();
    let reg = rustango::sql::Pool::from(registry.clone());
    rustango::testkit::migrate_framework(&reg).await.unwrap();
    // A pre-0.60.5 app kept passkeys in `public`.
    rustango::auth::passkey::ensure_table(&reg).await.unwrap();
    let mut cred = rustango::auth::passkey::WebauthnCredential {
        id: Auto::default(),
        user_id: 1,
        credential_id: "cred-1".into(),
        public_key: vec![1, 2, 3],
        sign_count: 0,
        label: String::new(),
        created_at: chrono::Utc::now(),
    };
    cred.insert(&reg).await.unwrap();
    let pools = TenantPools::new(registry.clone());
    run(
        &pools,
        &url,
        &["create-tenant", slug, "--mode", "schema", "--no-migrate"],
    )
    .await
    .unwrap();
    if existing {
        // Migrated before 0.60.5: users, but no tenant passkey table.
        run(&pools, &url, &["migrate-tenants"]).await.unwrap();
        let org = Org::objects()
            .where_(Org::slug.eq(slug.to_owned()))
            .fetch(&reg)
            .await
            .unwrap()
            .remove(0);
        let schema = org.schema_name.clone().unwrap_or_else(|| slug.to_owned());
        rustango::testkit::sql::query(&format!(
            r#"DROP TABLE "{schema}".rustango_webauthn_credentials"#
        ))
        .execute(&registry)
        .await
        .unwrap();
    }

    let buf = rustango::testkit::CaptureWriter::default();
    let sink = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || sink.clone())
        .with_max_level(tracing::Level::WARN)
        .finish();
    if fail_index {
        // An event trigger fails the passkey table's index, after the table exists.
        for sql in [
            "CREATE FUNCTION t_fail_passkey_index() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
             BEGIN IF EXISTS (SELECT 1 FROM pg_event_trigger_ddl_commands() \
             WHERE object_identity LIKE '%webauthn%') THEN RAISE EXCEPTION 'injected'; END IF; END $$",
            "CREATE EVENT TRIGGER t_fail_passkey_index ON ddl_command_end \
             WHEN TAG IN ('CREATE INDEX') EXECUTE FUNCTION t_fail_passkey_index()",
        ] {
            sqlx::query(sql).execute(&registry).await.unwrap();
        }
        run(&pools, &url, &["migrate-tenants"])
            .with_subscriber(subscriber)
            .await
            .expect_err("the injected index failure fails the run");
        sqlx::query("DROP EVENT TRIGGER t_fail_passkey_index")
            .execute(&registry)
            .await
            .unwrap();
        // The next run finds the table and must not be the first to stay quiet.
        let sink = buf.clone();
        let again = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .with_max_level(tracing::Level::WARN)
            .finish();
        run(&pools, &url, &["migrate-tenants"])
            .with_subscriber(again)
            .await
            .unwrap();
    } else {
        run(&pools, &url, &["migrate-tenants"])
            .with_subscriber(subscriber)
            .await
            .unwrap();
    }
    drop(pools);
    registry.close().await;
    Some(buf.contents())
}

/// A run that fails after making the tenant's passkey table still warns, as
/// no later run can tell the table is new.
#[cfg(all(feature = "passkey", feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn a_failed_migrate_still_warns_about_hidden_passkeys() {
    let Some(logs) =
        migrate_logs_with_public_passkeys_opts("rustango_t2518c", "t2518-fail", true, true).await
    else {
        return;
    };
    assert!(
        logs.contains("public.rustango_webauthn_credentials") && logs.contains("t2518-fail"),
        "no warning about hidden passkeys:\n{logs}"
    );
}

/// #2518 — an existing schema tenant's new passkey table hides the rows in
/// `public`; `migrate-tenants` must say so.
#[cfg(all(feature = "passkey", feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn migrate_warns_when_public_passkeys_get_hidden() {
    let Some(logs) = migrate_logs_with_public_passkeys("rustango_t2518", "t2518-acme", true).await
    else {
        return;
    };
    assert!(
        logs.contains("public.rustango_webauthn_credentials") && logs.contains("t2518-acme"),
        "no warning about hidden passkeys:\n{logs}"
    );
}

/// #2518 — a brand-new tenant never read `public`, so it stays quiet.
#[cfg(all(feature = "passkey", feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn migrate_is_quiet_about_passkeys_for_a_new_tenant() {
    let Some(logs) = migrate_logs_with_public_passkeys("rustango_t2518b", "t2518-new", false).await
    else {
        return;
    };
    assert!(
        !logs.contains("rustango_webauthn_credentials"),
        "a new tenant was warned:\n{logs}"
    );
}

/// A scratch registry with the framework tables in `public` and an
/// unmigrated schema tenant `slug`, plus `extensions` installed in `public`.
#[cfg(all(feature = "runtime", feature = "testkit"))]
async fn unmigrated_schema_tenant(
    prefix: &str,
    slug: &str,
    extensions: &[&str],
) -> Option<(
    ScratchDb,
    rustango::sql::PgPool,
    TenantPools<rustango::sql::sqlx::Postgres>,
    Org,
)> {
    let admin_url = std::env::var("DATABASE_URL").ok()?;
    let db = ScratchDb::create(&admin_url, prefix).await;
    let url = db.url().to_owned();
    let registry = rustango::sql::PgPool::connect(&url).await.unwrap();
    for ext in extensions {
        rustango::testkit::sql::query(&format!(
            "CREATE EXTENSION IF NOT EXISTS {ext} SCHEMA public"
        ))
        .execute(&registry)
        .await
        .unwrap();
    }
    rustango::testkit::migrate_framework(&rustango::sql::Pool::from(registry.clone()))
        .await
        .unwrap();
    let pools = TenantPools::new(registry.clone());
    run(
        &pools,
        &url,
        &["create-tenant", slug, "--mode", "schema", "--no-migrate"],
    )
    .await
    .unwrap();
    let org = Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .fetch(&rustango::sql::Pool::from(registry.clone()))
        .await
        .unwrap()
        .remove(0);
    Some((db, registry, pools, org))
}

#[cfg(all(feature = "runtime", feature = "testkit"))]
async fn show_search_path(pool: &rustango::sql::Pool) -> String {
    sqlx::query_scalar("SHOW search_path")
        .fetch_one(pool.as_postgres().unwrap())
        .await
        .unwrap()
}

/// A schema name with a space and a backslash reaches the server's
/// `search_path` as written: escaped for the startup options once, not twice.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn an_odd_schema_name_reaches_the_search_path_as_written() {
    let Some((db, registry, pools, mut org)) =
        unmigrated_schema_tenant("rustango_todd", "todd-acme", &[]).await
    else {
        return;
    };
    let odd = r"todd a\b";
    let current = org.schema_name.clone().unwrap_or_else(|| org.slug.clone());
    rustango::testkit::sql::query(format!(r#"ALTER SCHEMA "{current}" RENAME TO "{odd}""#))
        .execute(&registry)
        .await
        .unwrap();
    org.schema_name = Some(odd.to_owned());
    org.save(&rustango::sql::Pool::from(registry.clone()))
        .await
        .unwrap();
    let scoped = TenantPools::new(registry.clone())
        .scoped_pool(&org)
        .await
        .unwrap();
    assert_eq!(show_search_path(&scoped).await, format!(r#""{odd}""#));
    scoped.close().await;
    drop(pools);
    registry.close().await;
    drop(db);
}

/// With no extension in `public`, a tenant's path leaves `public` out, so a
/// table only `public` has is unreachable through the tenant's pools.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn a_table_only_in_public_is_unreachable_through_a_tenant_pool() {
    let Some((db, registry, pools, org)) =
        unmigrated_schema_tenant("rustango_tstrict", "tstrict-acme", &[]).await
    else {
        return;
    };
    let scoped = pools.scoped_pool(&org).await.unwrap();
    let path = show_search_path(&scoped).await;
    assert!(
        !path.contains("public"),
        "public on the tenant's path: {path}"
    );
    let read = rustango::sql::raw_execute_pool(
        "SELECT 1 FROM rustango_users LIMIT 1",
        Vec::new(),
        &scoped,
    )
    .await;
    assert!(read.is_err(), "the tenant read public.rustango_users");
    let mut held = pools.acquire(&org).await.unwrap();
    let read = sqlx::query("SELECT 1 FROM rustango_users LIMIT 1")
        .execute(&mut **held)
        .await;
    assert!(
        read.is_err(),
        "a held connection read public.rustango_users"
    );
    drop(held);
    scoped.close().await;
    drop(pools);
    registry.close().await;
    drop(db);
}

/// An extension in `public` keeps it on the path: a tenant missing tables
/// `public` has is refused until `migrate-tenants` creates them.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn an_extension_in_public_refuses_a_tenant_missing_tables() {
    let Some((db, registry, pools, org)) =
        unmigrated_schema_tenant("rustango_trefuse", "trefuse-acme", &["citext"]).await
    else {
        return;
    };
    let err = pools.scoped_pool(&org).await.unwrap_err().to_string();
    assert!(err.contains("rustango_users"), "unexpected error: {err}");
    let err = pools.acquire(&org).await.err().expect("held pool refused");
    assert!(err.to_string().contains("rustango_users"), "{err}");

    // Migrate itself must not be refused: it creates those tables.
    run(&pools, db.url(), &["migrate-tenants"]).await.unwrap();
    let scoped = TenantPools::new(registry.clone())
        .scoped_pool(&org)
        .await
        .unwrap();
    let path = show_search_path(&scoped).await;
    assert!(path.contains("public"), "extension schema missing: {path}");
    scoped.close().await;
    drop(pools);
    registry.close().await;
    drop(db);
}

/// citext in `public` still resolves through a tenant pool, and compares
/// case-insensitively rather than falling back to text equality.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn citext_in_public_compares_case_insensitively_for_a_tenant() {
    let Some((db, registry, pools, org)) =
        unmigrated_schema_tenant("rustango_tcitext", "tcitext-acme", &["citext"]).await
    else {
        return;
    };
    run(&pools, db.url(), &["migrate-tenants"]).await.unwrap();
    // DDL is the registry login's; the tenant role reads and writes.
    let create = format!(
        r#"CREATE TABLE "{}".ci_probe (email citext)"#,
        org.schema_name.as_deref().unwrap_or(&org.slug)
    );
    rustango::testkit::sql::query(&create)
        .execute(&registry)
        .await
        .unwrap();
    let scoped = pools.scoped_pool(&org).await.unwrap();
    rustango::sql::raw_execute_pool(
        "INSERT INTO ci_probe VALUES ('A@x.io')",
        Vec::new(),
        &scoped,
    )
    .await
    .unwrap();
    let hits: i64 = sqlx::query_scalar("SELECT count(*) FROM ci_probe WHERE email = 'a@X.io'")
        .fetch_one(scoped.as_postgres().unwrap())
        .await
        .unwrap();
    assert_eq!(hits, 1, "citext compared case-sensitively");
    scoped.close().await;
    drop(pools);
    registry.close().await;
    drop(db);
}

/// An extension in tenant A's schema must not put A's schema on tenant B's
/// path: B would read A's tables.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn an_extension_in_another_tenants_schema_stays_off_the_path() {
    let Some((db, registry, pools, a)) =
        unmigrated_schema_tenant("rustango_textleak", "textleak-a", &[]).await
    else {
        return;
    };
    let url = db.url().to_owned();
    run(
        &pools,
        &url,
        &[
            "create-tenant",
            "textleak-b",
            "--mode",
            "schema",
            "--no-migrate",
        ],
    )
    .await
    .unwrap();
    run(&pools, &url, &["migrate-tenants"]).await.unwrap();
    let a_pool = pools.scoped_pool(&a).await.unwrap();
    let a_name: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(a_pool.as_postgres().unwrap())
        .await
        .unwrap();
    a_pool.close().await;
    let a_schema = format!("\"{a_name}\"");
    for sql in [
        format!("CREATE EXTENSION pg_trgm SCHEMA {a_schema}"),
        format!("CREATE TABLE {a_schema}.a_secret (id int)"),
    ] {
        rustango::testkit::sql::query(&sql)
            .execute(&registry)
            .await
            .unwrap();
    }
    let b = Org::objects()
        .where_(Org::slug.eq("textleak-b".to_owned()))
        .fetch(&rustango::sql::Pool::from(registry.clone()))
        .await
        .unwrap()
        .remove(0);
    let scoped = TenantPools::new(registry.clone())
        .scoped_pool(&b)
        .await
        .unwrap();
    let path = show_search_path(&scoped).await;
    assert!(!path.contains(&a_name), "A's schema on B's path: {path}");
    let read = rustango::sql::raw_execute_pool("SELECT 1 FROM a_secret", Vec::new(), &scoped).await;
    assert!(read.is_err(), "tenant B read tenant A's table");
    scoped.close().await;
    drop(pools);
    registry.close().await;
    drop(db);
}

/// Tenant B's `search_path` once `ext_sql` has run beside migrated tenants A and B.
#[cfg(all(feature = "runtime", feature = "testkit"))]
async fn b_path_after(prefix: &str, ext_sql: &[&str]) -> Option<String> {
    let (db, registry, pools, _a) = unmigrated_schema_tenant(prefix, "tedge-a", &[]).await?;
    let url = db.url().to_owned();
    run(
        &pools,
        &url,
        &[
            "create-tenant",
            "tedge-b",
            "--mode",
            "schema",
            "--no-migrate",
        ],
    )
    .await
    .unwrap();
    run(&pools, &url, &["migrate-tenants"]).await.unwrap();
    for sql in ext_sql {
        rustango::testkit::sql::query(sql)
            .execute(&registry)
            .await
            .unwrap();
    }
    let b = Org::objects()
        .where_(Org::slug.eq("tedge-b".to_owned()))
        .fetch(&rustango::sql::Pool::from(registry.clone()))
        .await
        .unwrap()
        .remove(0);
    let scoped = TenantPools::new(registry.clone())
        .scoped_pool(&b)
        .await
        .unwrap();
    let path = show_search_path(&scoped).await;
    scoped.close().await;
    drop(pools);
    registry.close().await;
    drop(db);
    Some(path)
}

/// A schema an org names stays off other tenants' paths even while it holds
/// nothing but an extension.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn an_org_schema_holding_only_an_extension_stays_off_the_path() {
    let Some(path) = b_path_after(
        "rustango_tedgeorg",
        &[
            "DROP SCHEMA IF EXISTS \"tedge-a\" CASCADE",
            "CREATE SCHEMA \"tedge-a\"",
            "CREATE EXTENSION pg_trgm SCHEMA \"tedge-a\"",
        ],
    )
    .await
    else {
        return;
    };
    assert!(
        !path.contains("tedge-a"),
        "an org's schema on B's path: {path}"
    );
}

/// A schema with a function no extension owns is not extension-only.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn a_schema_with_its_own_function_stays_off_the_path() {
    let Some(path) = b_path_after(
        "rustango_tedgefn",
        &[
            "CREATE SCHEMA shared_ext",
            "CREATE EXTENSION pg_trgm SCHEMA shared_ext",
            "CREATE FUNCTION shared_ext.f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
        ],
    )
    .await
    else {
        return;
    };
    assert!(
        !path.contains("shared_ext"),
        "shared_ext on B's path: {path}"
    );
}

/// The uncached `acquire` runs the same checks as a pool build: a schema
/// named after the database role is refused.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn uncached_acquire_refuses_a_role_named_schema() {
    let Some((db, registry, _pools, mut org)) =
        unmigrated_schema_tenant("rustango_tuncrole", "tuncrole", &[]).await
    else {
        return;
    };
    let role: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&registry)
        .await
        .unwrap();
    org.schema_name = Some(role);
    let pools = TenantPools::new(registry.clone())
        .config(rustango::tenancy::TenantPoolsConfig::default().with_max_cached_scoped_pools(0));
    let err = pools.acquire(&org).await.err().expect("refused");
    assert!(err.to_string().contains("database role"), "{err}");
    drop(pools);
    registry.close().await;
    drop(db);
}

/// A user composite type is the schema's own object, like a function.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn a_schema_with_its_own_composite_type_stays_off_the_path() {
    let Some(path) = b_path_after(
        "rustango_tedgety",
        &[
            "CREATE SCHEMA shared_ty",
            "CREATE EXTENSION pg_trgm SCHEMA shared_ty",
            "CREATE TYPE shared_ty.pair AS (a int, b int)",
        ],
    )
    .await
    else {
        return;
    };
    assert!(!path.contains("shared_ty"), "shared_ty on B's path: {path}");
}

/// A schema holding only extensions joins every tenant's path.
#[cfg(all(feature = "runtime", feature = "testkit"))]
#[tokio::test]
async fn an_extension_only_schema_joins_the_path() {
    let Some(path) = b_path_after(
        "rustango_tedgeok",
        &[
            "CREATE SCHEMA ext_only",
            "CREATE EXTENSION pg_trgm SCHEMA ext_only",
            "CREATE EXTENSION hstore SCHEMA ext_only",
        ],
    )
    .await
    else {
        return;
    };
    assert!(
        path.contains("ext_only"),
        "ext_only missing from B's path: {path}"
    );
}

/// Writes `name` (after `prev`) holding one schema op on `widgets`.
fn widgets_step(
    dir: &std::path::Path,
    name: &str,
    prev: Option<&str>,
    fields: &serde_json::Value,
    op: serde_json::Value,
) {
    let tables = if fields.is_null() {
        serde_json::json!([])
    } else {
        serde_json::json!([{ "name": "widgets", "model": "Widget", "fields": fields }])
    };
    // Not atomic, so a leaked drop before a failing statement stays.
    let mig: rustango::migrate::file::Migration = serde_json::from_value(serde_json::json!({
        "name": name, "created_at": "2026-01-01T00:00:00Z", "prev": prev, "atomic": false,
        "snapshot": { "tables": tables }, "forward": [{ "schema": op }],
    }))
    .unwrap();
    rustango::migrate::file::write(&dir.join(format!("{name}.json")), &mig).unwrap();
}

/// A tenant migration's drops, alters, constraints and comments stay in its schema: a same-named
/// table in `public`, later on the migrate `search_path`, is never touched.
#[tokio::test]
async fn tenant_ddl_never_reaches_a_same_named_public_table() {
    use serde_json::json;
    let Ok(admin_url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let db = ScratchDb::create(&admin_url, "rustango_tddl").await;
    let url = db.url().to_owned();
    let admin = rustango::sql::PgPool::connect(&url).await.unwrap();
    for sql in [
        "CREATE TABLE public.widgets (id BIGINT PRIMARY KEY, note TEXT NOT NULL DEFAULT 'keep', \
         code TEXT CONSTRAINT widgets_code_key UNIQUE, \
         parent_id BIGINT CONSTRAINT widgets_parent_id_fkey REFERENCES public.widgets (id), \
         CONSTRAINT widgets_id_parent_key UNIQUE (id, parent_id), \
         CONSTRAINT widgets_pair_fkey FOREIGN KEY (parent_id, id) \
         REFERENCES public.widgets (id, parent_id), \
         CONSTRAINT ck_widgets_id CHECK (id > 0))",
        "CREATE INDEX widgets_note_idx ON public.widgets (note)",
        "INSERT INTO public.widgets (id) VALUES (1)",
    ] {
        sqlx::query(sql).execute(&admin).await.unwrap();
    }
    let fields = json!([
        { "name": "id", "column": "id", "ty": "i64", "nullable": false, "primary_key": true },
        { "name": "note", "column": "note", "ty": "string", "nullable": false,
          "primary_key": false, "default": "'keep'" },
        { "name": "code", "column": "code", "ty": "string", "nullable": true,
          "primary_key": false, "unique": true },
        { "name": "parent", "column": "parent_id", "ty": "i64", "nullable": true,
          "primary_key": false, "fk": { "kind": "fk", "to": "widgets", "on": "id" } },
    ]);
    let with = |i: usize, key: &str, value: serde_json::Value| {
        let mut f = fields.clone();
        f[i][key] = value;
        f
    };
    let without = |i: usize| {
        let mut f = fields.clone();
        f.as_array_mut().unwrap().remove(i);
        f
    };
    let ops = [
        (
            "nullable",
            with(1, "nullable", json!(true)),
            json!({ "AlterColumnNullable":
            { "table": "widgets", "column": "note", "nullable": true } }),
        ),
        (
            "default",
            with(1, "default", serde_json::Value::Null),
            json!({ "AlterColumnDefault":
            { "table": "widgets", "column": "note", "from": "'keep'", "to": null } }),
        ),
        (
            "index",
            fields.clone(),
            json!({ "DropIndex":
            { "name": "widgets_note_idx", "table": "widgets" } }),
        ),
        (
            "column",
            without(1),
            json!({ "DropColumn": { "table": "widgets", "column": "note" } }),
        ),
        (
            "unique",
            with(1, "unique", json!(true)),
            json!({ "AlterColumnUnique":
            { "table": "widgets", "column": "note", "unique": true } }),
        ),
        (
            "unique_drop",
            with(2, "unique", json!(false)),
            json!({ "AlterColumnUnique":
            { "table": "widgets", "column": "code", "unique": false } }),
        ),
        (
            "check",
            fields.clone(),
            json!({ "DropCheckConstraint": { "name": "ck_widgets_id", "table": "widgets" } }),
        ),
        (
            "col_comment",
            with(1, "db_comment", json!("leak")),
            json!({ "AlterColumnComment":
            { "table": "widgets", "column": "note", "from": null, "to": "leak" } }),
        ),
        (
            "table_comment",
            fields.clone(),
            json!({ "AlterTableComment": { "table": "widgets", "from": null, "to": "leak" } }),
        ),
        (
            "fk",
            without(3),
            json!({ "DropColumn": { "table": "widgets", "column": "parent_id" } }),
        ),
        (
            "composite",
            fields.clone(),
            json!({ "DropCompositeFk": { "table": "widgets", "name": "pair" } }),
        ),
        (
            "table",
            serde_json::Value::Null,
            json!({ "DropTable": "widgets" }),
        ),
        (
            "rename",
            serde_json::Value::Null,
            json!({ "RenameTable": { "old_name": "widgets", "new_name": "gadgets" } }),
        ),
    ];
    for (tag, snap, op) in ops {
        // Its own tenant schema, which lost `widgets` after creating it.
        let schema = format!("t_{tag}");
        rustango::testkit::sql::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let path = format!("SET search_path TO {schema}, public");
        let tenant = rustango::sql::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(move |conn| {
                let path = path.clone();
                Box::pin(async move {
                    rustango::testkit::sql::query(&path)
                        .execute(conn)
                        .await
                        .map(drop)
                })
            })
            .connect(&url)
            .await
            .unwrap();
        let pool = rustango::sql::Pool::from(tenant.clone());
        let tmp = tempfile::tempdir().unwrap();
        widgets_step(
            tmp.path(),
            "0001_initial",
            None,
            &fields,
            json!({ "CreateTable": "widgets" }),
        );
        rustango::migrate::migrate(&pool, tmp.path()).await.unwrap();
        rustango::testkit::sql::query(&format!("DROP TABLE {schema}.widgets"))
            .execute(&admin)
            .await
            .unwrap();
        widgets_step(tmp.path(), "0002_op", Some("0001_initial"), &snap, op);
        // Fails, or is a no-op for `DROP INDEX IF EXISTS`: the tenant has no widgets.
        let _ = rustango::migrate::migrate(&pool, tmp.path()).await;
        tenant.close().await;
    }
    let (note_null, note_default): (String, Option<String>) = sqlx::query_as(
        "SELECT is_nullable::text, column_default::text FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = 'widgets' AND column_name = 'note'",
    )
    .fetch_optional(&admin)
    .await
    .unwrap()
    .expect("public.widgets.note still exists");
    // Every leak at once, so a revert shows each statement that reached public.
    let mut leaks = Vec::new();
    if note_null != "NO" {
        leaks.push("note lost NOT NULL".to_owned());
    }
    if !note_default.is_some_and(|d| d.contains("keep")) {
        leaks.push("note lost its default".to_owned());
    }
    let index: Option<String> = sqlx::query_scalar(
        "SELECT indexname::text FROM pg_indexes \
         WHERE schemaname = 'public' AND indexname = 'widgets_note_idx'",
    )
    .fetch_optional(&admin)
    .await
    .unwrap();
    if index.is_none() {
        leaks.push("index dropped".to_owned());
    }
    let renamed: Option<String> = sqlx::query_scalar("SELECT to_regclass('public.gadgets')::text")
        .fetch_one(&admin)
        .await
        .unwrap();
    if renamed.is_some() {
        leaks.push("table renamed".to_owned());
    }
    let constraints: Vec<String> = sqlx::query_scalar(
        "SELECT conname::text FROM pg_constraint \
         WHERE conrelid = 'public.widgets'::regclass ORDER BY conname",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    let kept = [
        "ck_widgets_id",
        "widgets_code_key",
        "widgets_id_parent_key",
        "widgets_pair_fkey",
        "widgets_parent_id_fkey",
        "widgets_pkey",
    ];
    if constraints != kept {
        leaks.push(format!("constraints are {constraints:?}"));
    }
    let comments: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT obj_description('public.widgets'::regclass, 'pg_class'), \
         col_description('public.widgets'::regclass, 2)",
    )
    .fetch_one(&admin)
    .await
    .unwrap();
    if comments != (None, None) {
        leaks.push(format!("comments are {comments:?}"));
    }
    assert!(leaks.is_empty(), "tenant DDL reached public: {leaks:?}");
    admin.close().await;
}
