//! Engine v2 under tenancy, live: schema mode on PG, DB mode on all three.

use std::path::Path;
#[cfg(any(feature = "postgres", feature = "sqlite"))]
use std::path::PathBuf;

use serde_json::{json, Value};

use super::*;
#[cfg(feature = "postgres")]
use crate::migrate::v2::ledger::cache_all;
use crate::migrate::v2::ledger::Ledger;
use crate::sql::{raw_execute_pool, raw_query_pool, Pool};
use crate::tenancy::TenantDb;

/// Every test here shares servers: one at a time.
fn serial() -> &'static tokio::sync::Mutex<()> {
    static M: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn file(id: &str, parents: &[&str], target: &str, ops: Value) -> Value {
    json!({"engine": 2, "format": 1, "id": id, "app": "project", "parents": parents,
           "target": target, "operations": ops})
}

fn put(dir: &Path, id: &str, v: &Value) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{id}.json")), v.to_string()).unwrap();
}

fn items() -> Value {
    json!([{"op": "create_table", "v": 1, "table": {"name": "items", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                   {"column": "code", "ty": "string", "max_length": 40, "nullable": true}]},
        "indexes": [{"name": "items_code_key", "columns": ["code"], "unique": true}]}])
}

/// A database of the test's own on a server; dropped (and the roles the
/// test made) on drop.
#[cfg(any(feature = "postgres", feature = "mysql"))]
struct Scratch {
    admin: String,
    name: String,
    url: String,
    roles: Vec<String>,
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl Scratch {
    async fn create(admin: &str, tag: &str) -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("rv5_{tag}_{}_{n}", std::process::id());
        let a = Pool::connect(admin).await.unwrap();
        let sql = format!("CREATE DATABASE {}", a.dialect().quote_ident(&name));
        raw_execute_pool(&sql, Vec::new(), &a).await.unwrap();
        a.close().await;
        let (base, _) = admin.rsplit_once('/').unwrap();
        Self {
            admin: admin.to_owned(),
            url: format!("{base}/{name}"),
            name,
            roles: Vec::new(),
        }
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl Drop for Scratch {
    fn drop(&mut self) {
        let (admin, name, roles, url) = (
            self.admin.clone(),
            self.name.clone(),
            self.roles.clone(),
            self.url.clone(),
        );
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
                let mut roles = roles;
                #[cfg(feature = "postgres")]
                roles.extend(crate::testkit::matrix::tenant_roles_in(&url).await);
                #[cfg(not(feature = "postgres"))]
                let _ = &url;
                let Ok(a) = Pool::connect(&admin).await else {
                    return;
                };
                let d = a.dialect();
                let force = if d.kind() == crate::sql::DialectKind::Postgres {
                    " WITH (FORCE)"
                } else {
                    ""
                };
                let sql = format!("DROP DATABASE IF EXISTS {}{force}", d.quote_ident(&name));
                let _ = raw_execute_pool(&sql, Vec::new(), &a).await;
                for r in roles {
                    let sql = format!("DROP ROLE IF EXISTS {}", d.quote_ident(&r));
                    let _ = raw_execute_pool(&sql, Vec::new(), &a).await;
                }
                a.close().await;
            });
        })
        .join();
    }
}

async fn count(pool: &Pool, sql: &str) -> i64 {
    let r: Vec<(i64,)> = raw_query_pool(sql, Vec::new(), pool).await.unwrap();
    r[0].0
}

/// Every `(id, code)` in `table`, in id order: an exact list per tenant.
async fn rows(pool: &Pool, table: &str) -> Vec<(i64, String)> {
    raw_query_pool(
        &format!("SELECT id, code FROM {table} ORDER BY id"),
        Vec::new(),
        pool,
    )
    .await
    .unwrap()
}

#[cfg(feature = "postgres")]
async fn exists_in(pool: &Pool, schema: &str, table: &str) -> bool {
    count(
        pool,
        &format!(
            "SELECT COUNT(*) FROM information_schema.tables \
             WHERE table_schema = '{schema}' AND table_name = '{table}'"
        ),
    )
    .await
        > 0
}

/// A PG registry in its own database, `migrations/` beside it.
#[cfg(feature = "postgres")]
struct PgFleet {
    db: Scratch,
    pg: crate::sql::PgPool,
    root: tempfile::TempDir,
}

#[cfg(feature = "postgres")]
impl PgFleet {
    async fn new(tag: &str) -> Option<Self> {
        let admin = crate::testkit::matrix::live_url("DATABASE_URL", "postgres")?;
        let db = Scratch::create(&admin, tag).await;
        let pg = crate::sql::PgPool::connect(&db.url).await.unwrap();
        Some(Self {
            db,
            pg,
            root: tempfile::tempdir().unwrap(),
        })
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("migrations")
    }

    fn registry(&self) -> Pool {
        self.pg.clone().into()
    }

    fn pools(&self) -> TenantPools<sqlx::Postgres> {
        TenantPools::new(self.pg.clone())
    }

    async fn fleet(&self, fo: &FleetOptions) -> Result<FleetReport, TenancyError> {
        run_fleet(&self.pools(), &self.dir(), &self.db.url, fo).await
    }

    /// The registry chain once (it makes the orgs table), then schema orgs.
    async fn with_orgs(&self, slugs: &[&str]) {
        std::fs::create_dir_all(self.dir()).unwrap();
        self.fleet(&FleetOptions::default()).await.unwrap();
        for slug in slugs {
            self.add_org(slug).await;
        }
    }

    /// A schema org `slug` in schema `s_<slug>`.
    async fn add_org(&self, slug: &str) {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Schema;
            o.backend_kind = crate::core::tenant::BackendKind::Postgres;
            o.database_url = None;
            o.schema_name = Some(format!("s_{slug}"));
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&self.registry()).await.unwrap();
    }

    async fn org(&self, slug: &str) -> Org {
        use crate::core::Column as _;
        use crate::sql::FetcherPool as _;
        Org::objects()
            .where_(Org::slug.eq(slug.to_owned()))
            .fetch(&self.registry())
            .await
            .unwrap()
            .remove(0)
    }
}

/// Schema mode: tenants with the same row ids stay apart; rolling one back
/// and re-applying it leaves the other as it was (8.6).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_tenants_stay_apart() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("apart").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let reg = f.registry();
    // The same id in both, with a code of each tenant's own.
    for (s, code) in [("s_t1", "a"), ("s_t2", "b")] {
        raw_execute_pool(
            &format!("INSERT INTO {s}.items (id, code) VALUES (1, '{code}')"),
            Vec::new(),
            &reg,
        )
        .await
        .unwrap();
    }
    // The registry's public schema got neither the table nor a tenant ledger row.
    assert!(!exists_in(&reg, "public", "items").await);
    let t1 = target(&f.pools(), &f.org("t1").await, &f.db.url)
        .await
        .unwrap();
    // The step pool is the tenant's, so its schema aliases name `s_t1`.
    assert_eq!(
        t1.pool().await.role(),
        Some(crate::sql::PoolRole::Tenant(
            crate::sql::TenantPlace::Schema("s_t1".into())
        ))
    );
    // The tenant's path is its schema alone: a registry table, named bare,
    // fails loudly instead of falling through to `public` (decision 1).
    let orgs = {
        use crate::core::Model as _;
        Org::SCHEMA.table
    };
    let stray: Result<Vec<(i64,)>, _> = raw_query_pool(
        &format!("SELECT COUNT(*) FROM {orgs}"),
        Vec::new(),
        &t1.pool().await,
    )
    .await;
    assert!(stray.is_err(), "{stray:?}");
    let back = super::tenant_opts(&t1);
    assert_eq!(
        run::downgrade(&t1.pool().await, &f.dir(), 1, &back)
            .await
            .unwrap()
            .rolled_back,
        ["0001_items"]
    );
    assert!(!exists_in(&reg, "s_t1", "items").await);
    assert_eq!(rows(&reg, "s_t2.items").await, [(1, "b".to_owned())]);
    f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rows(&reg, "s_t1.items").await, []);
    assert_eq!(rows(&reg, "s_t2.items").await, [(1, "b".to_owned())]);
}

/// The app's registry goes through PgBouncer in transaction mode: the
/// fleet is refused on it, and runs on the migrator's registry, which the
/// schema tenants derive from (`[migrate] database_url`).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_migrator_registry_runs_the_fleet_past_a_pooler() {
    let _g = serial().lock().await;
    let Some(pgb) = crate::testkit::matrix::live_url("PGBOUNCER_TEST_URL", "pgbouncer") else {
        return;
    };
    let Some(f) = PgFleet::new("mupool").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let pooled = format!("{}/{}", pgb.rsplit_once('/').unwrap().0, f.db.name);
    let app = TenantPools::new(crate::sql::PgPool::connect(&pooled).await.unwrap());
    let fo = FleetOptions::default();
    let e = run_fleet(&app, &f.dir(), &pooled, &fo)
        .await
        .expect_err("the pooler is refused");
    assert!(
        matches!(
            e,
            TenancyError::Migrate(crate::migrate::MigrateError::TransactionPooler)
        ),
        "{e}"
    );
    let migrator = app.on_registry(f.registry());
    let rep = run_fleet(&migrator, &f.dir(), &f.db.url, &fo)
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    assert!(exists_in(&f.registry(), "s_t1", "items").await);
    app.registry_pool().close().await;
}

/// `requires: registry:<id>` refuses the tenant file, and so the fleet,
/// until that registry migration is applied; then it runs (8.4).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn requires_waits_for_the_registry() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("requires").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    let flag = |name: &str| {
        json!([{"op": "create_table", "v": 1, "table": {"name": name, "scope": "registry",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}])
    };
    put(
        &f.dir(),
        "0001_reg",
        &file("0001_reg", &[], "registry", flag("reg_one")),
    );
    let mut t = file("0001_items", &[], "tenant", items());
    t["requires"] = json!(["registry:0002_reg"]);
    put(&f.dir(), "0001_items", &t);
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("refused");
    assert!(
        e.to_string().contains("apply registry `0002_reg` first"),
        "{e}"
    );
    assert!(!exists_in(&f.registry(), "s_t1", "items").await);
    // Refused before any write: the registry chain did not run either.
    assert!(!exists_in(&f.registry(), "public", "reg_one").await);
    put(
        &f.dir(),
        "0002_reg",
        &file("0002_reg", &["0001_reg"], "registry", flag("reg_two")),
    );
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.registry, ["0001_reg", "0002_reg"]);
    assert!(exists_in(&f.registry(), "s_t1", "items").await);
}

/// The registry cache holds no row value: every text in it.
#[cfg(feature = "postgres")]
async fn cache_text(registry: &Pool) -> String {
    format!("{:?}", cache_all(registry).await.unwrap())
}

/// A failure in tenant 2 of 5: within `--max-failures 1` the fleet goes on;
/// the failed tenant's cache row holds the error class only, never the row
/// value in the driver's message (8.3).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_failed_tenant_does_not_stop_the_fleet() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("maxfail").await else {
        return;
    };
    let slugs = ["t1", "t2", "t3", "t4", "t5"];
    f.with_orgs(&slugs).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    let reg = f.registry();
    raw_execute_pool(
        "INSERT INTO s_t2.items (id, code) VALUES (99, 'secret-xyz')",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    // Every tenant gets row 1; tenant 2's row 99 makes the cast fail with
    // the row's value in the driver's message.
    let insert = json!([{"op": "data_sql", "v": 1, "id": "seed_v1",
        "tables": {"write": ["items"]},
        "up": {"any": "INSERT INTO {{t:items}} ({{c:id}}, {{c:code}}) SELECT 1, 'one' WHERE NOT EXISTS (SELECT 1 FROM {{t:items}} WHERE CAST({{c:code}} AS BIGINT) > 0)"},
        "down": {"any": "DELETE FROM {{t:items}} WHERE {{c:id}} = 1"}}]);
    put(
        &f.dir(),
        "0002_seed",
        &file("0002_seed", &["0001_items"], "tenant", insert),
    );
    let rep = f
        .fleet(&FleetOptions {
            max_failures: Some(1),
            ..FleetOptions::default()
        })
        .await
        .unwrap();
    let failed: Vec<&str> = rep.failed().map(|t| t.slug.as_str()).collect();
    assert_eq!(failed, ["t2"], "{rep:?}");
    assert!(!rep.stopped);
    assert!(
        rep.failed()
            .all(|t| t.error.as_deref().is_some_and(|e| e.contains("secret-xyz"))),
        "the failure carries the value in the log only: {rep:?}"
    );
    for s in ["s_t1", "s_t3", "s_t4", "s_t5"] {
        assert_eq!(
            count(
                &reg,
                &format!("SELECT COUNT(*) FROM {s}.items WHERE id = 1")
            )
            .await,
            1
        );
    }
    let cache = cache_text(&reg).await;
    assert!(!cache.contains("secret-xyz"), "{cache}");
    assert!(cache.contains("\"failed\""), "{cache}");
    let t2 = cache_all(&reg).await.unwrap();
    let t2 = t2.iter().find(|r| r.0 == "t2").unwrap();
    assert_eq!(
        t2.2.as_deref(),
        Some("0001_items"),
        "a failed tenant keeps its head"
    );
}

/// `--max-failures 0`: the first failure stops the fleet; later tenants
/// do not run.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn max_failures_zero_stops_at_the_first() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("maxzero").await else {
        return;
    };
    f.with_orgs(&["t1", "t2", "t3"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    let reg = f.registry();
    raw_execute_pool(
        "INSERT INTO s_t1.items (id, code) VALUES (99, 'dup')",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    let insert = json!([{"op": "data_sql", "v": 1, "id": "seed_v1",
        "tables": {"write": ["items"]},
        "up": {"any": "INSERT INTO {{t:items}} ({{c:id}}, {{c:code}}) VALUES (1, 'dup')"},
        "down": {"any": "DELETE FROM {{t:items}} WHERE {{c:id}} = 1"}}]);
    put(
        &f.dir(),
        "0002_seed",
        &file("0002_seed", &["0001_items"], "tenant", insert),
    );
    let rep = f
        .fleet(&FleetOptions {
            max_failures: Some(0),
            ..FleetOptions::default()
        })
        .await
        .unwrap();
    assert!(rep.stopped, "{rep:?}");
    let ran: Vec<&str> = rep.tenants.iter().map(|t| t.slug.as_str()).collect();
    assert_eq!(ran, ["t1"], "{rep:?}");
    assert_eq!(count(&reg, "SELECT COUNT(*) FROM s_t2.items").await, 0);
}

/// A blocker in one tenant (here an edited applied file, as its ledger
/// sees it) refuses the whole fleet before any tenant changes (8.3).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_blocker_in_one_tenant_refuses_all() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("blocker").await else {
        return;
    };
    f.with_orgs(&["t1", "t2", "t3"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    let reg = f.registry();
    raw_execute_pool(
        &format!(
            "UPDATE s_t3.{} SET checksum = 'edited'",
            Ledger::default_names().table
        ),
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    let other = json!([{"op": "create_table", "v": 1, "table": {"name": "other", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]);
    put(
        &f.dir(),
        "0002_other",
        &file("0002_other", &["0001_items"], "tenant", other),
    );
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("blocked");
    assert!(
        e.to_string().contains("t3") && e.to_string().contains("blocked"),
        "{e}"
    );
    for s in ["s_t1", "s_t2", "s_t3"] {
        assert!(!exists_in(&reg, s, "other").await, "{s}");
    }
}

/// Two orchestrators: the second waits on the fleet lock, then finds
/// nothing to do (8.3).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_second_orchestrator_waits() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("orch").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let holder_pool: Pool = crate::sql::PgPool::connect(&f.db.url).await.unwrap().into();
    let (held_tx, held) = tokio::sync::oneshot::channel();
    let holder = tokio::spawn(async move {
        run::fleet_locked(&holder_pool, || async {
            held_tx.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            Ok(())
        })
        .await
        .unwrap();
        holder_pool.close().await;
    });
    held.await.unwrap();
    let started = std::time::Instant::now();
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(1300),
        "did not wait"
    );
    assert_eq!(rep.tenants[0].applied, ["0001_items"]);
    holder.await.unwrap();
}

/// With per-tenant login roles, the tenant login reads the ledger but
/// cannot write it (8.1).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_tenant_login_cannot_write_the_ledger() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("revoke").await else {
        return;
    };
    let secret = crate::auth::signed_cookie::SessionSecret::from_bytes(vec![42; 32]);
    let pools = TenantPools::new(f.pg.clone())
        .config(crate::tenancy::TenantPoolsConfig {
            schema_tenant_roles: true,
            ..crate::tenancy::TenantPoolsConfig::default()
        })
        .login_secrets(crate::tenancy::logins::LoginDeriver::new(secret, None));
    f.with_orgs(&["t1"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let rep = run_fleet(&pools, &f.dir(), &f.db.url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    // Role set-up outside a fleet run (`ensure-tenant-roles`) keeps it locked.
    pools
        .ensure_tenant_role(crate::tenancy::logins::LoginGeneration::ZERO, "s_t1")
        .await
        .unwrap();
    let role = pools
        .tenant_role(crate::tenancy::logins::LoginGeneration::ZERO, "s_t1")
        .await
        .unwrap()
        .expect("roles on");
    let mut db = f.db;
    db.roles.push(role.name().to_owned());
    let opts: sqlx::postgres::PgConnectOptions = db.url.parse().unwrap();
    let mut conn = <sqlx::PgConnection as sqlx::Connection>::connect_with(
        &crate::tenancy::pools::pg_login(&role, opts),
    )
    .await
    .unwrap();
    let ledger = format!("s_t1.{}", Ledger::default_names().table);
    let read: (i64,) = crate::testkit::sql::query_as(&format!("SELECT COUNT(*) FROM {ledger}"))
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert!(read.0 >= 1);
    let write = crate::testkit::sql::query(&format!("UPDATE {ledger} SET pos = pos"))
        .execute(&mut conn)
        .await
        .expect_err("refused");
    assert!(write.to_string().contains("permission denied"), "{write}");
}

/// A separate, non-superuser migrator role runs the registry chain and
/// the fleet with only the grants the docs name (8.1).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_separate_migrator_role_runs_the_fleet() {
    let _g = serial().lock().await;
    let Some(mut f) = PgFleet::new("migrator").await else {
        return;
    };
    let role = format!("rv5_mig_{}", std::process::id());
    f.db.roles.push(role.clone());
    let reg = f.registry();
    for sql in [
        // CREATEROLE: schema tenants get login roles of their own.
        format!("CREATE ROLE {role} LOGIN CREATEROLE PASSWORD 'pw'"),
        format!("GRANT CREATE ON DATABASE {} TO {role}", f.db.name),
        format!("GRANT CREATE ON SCHEMA public TO {role}"),
        // As the owner, so tenant roles cannot create objects (the role
        // check); PG 14 and older also grant PUBLIC CREATE on `public`.
        format!("REVOKE TEMPORARY ON DATABASE {} FROM PUBLIC", f.db.name),
        "REVOKE CREATE ON SCHEMA public FROM PUBLIC".to_owned(),
    ] {
        raw_execute_pool(&sql, Vec::new(), &reg).await.unwrap();
    }
    let (scheme, rest) = f.db.url.split_once("://").unwrap();
    let host = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    let mig_url = format!("{scheme}://{role}:pw@{host}");
    let mig = crate::sql::PgPool::connect(&mig_url).await.unwrap();
    let pools = TenantPools::new(mig.clone());
    std::fs::create_dir_all(f.dir()).unwrap();
    run_fleet(&pools, &f.dir(), &mig_url, &FleetOptions::default())
        .await
        .unwrap();
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "m1".into();
        o.display_name = "m1".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = crate::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("s_m1".into());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&mig.clone().into()).await.unwrap();
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let rep = run_fleet(&pools, &f.dir(), &mig_url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    assert!(exists_in(&reg, "s_m1", "items").await);
    mig.close().await;
}

/// A schema tenant migrated by a separate migrator login, beside an app
/// login that reads the registry and may make tables in the tenant schema
/// (and its sibling, with `sibling`), as for job tables. Roles on.
#[cfg(feature = "postgres")]
struct TwoLogins {
    f: PgFleet,
    migrator: TenantPools<sqlx::Postgres>,
    app: TenantPools<sqlx::Postgres>,
    mig_url: String,
    app_url: String,
    org: Org,
    schema: String,
    sibling: Option<String>,
    _rule: Option<crate::sql::schema_alias::test_rule::Installed>,
}

#[cfg(feature = "postgres")]
impl TwoLogins {
    async fn new(tag: &str, sibling: bool) -> Option<Self> {
        use crate::sql::schema_alias::{test_rule, NoTenant, SchemaAliasRule};
        let mut f = PgFleet::new(tag).await?;
        let hex = format!("{:012x}", u64::from(std::process::id()));
        let schema = format!("sx_{hex}_web");
        let rule = if sibling {
            let rule = SchemaAliasRule::new(
                r"^(?P<prefix>sx_[0-9a-f]{12})_web$",
                NoTenant::Error,
                [("warehouse", "{prefix}_dw")],
            )
            .unwrap();
            Some(test_rule::install(rule).await)
        } else {
            None
        };
        let (mig_role, app_role) = (
            format!("rv5_{tag}_mig_{}", std::process::id()),
            format!("rv5_{tag}_app_{}", std::process::id()),
        );
        f.db.roles.extend([mig_role.clone(), app_role.clone()]);
        let reg = f.registry();
        for sql in [
            format!("CREATE ROLE {mig_role} LOGIN CREATEROLE PASSWORD 'pw'"),
            format!("CREATE ROLE {app_role} LOGIN PASSWORD 'pw'"),
            format!("GRANT CREATE ON DATABASE {} TO {mig_role}", f.db.name),
            format!("GRANT CREATE ON SCHEMA public TO {mig_role}"),
            // As the owner: the role check refuses PUBLIC writes (PG 14 grants CREATE).
            format!("REVOKE TEMPORARY ON DATABASE {} FROM PUBLIC", f.db.name),
            "REVOKE CREATE ON SCHEMA public FROM PUBLIC".to_owned(),
        ] {
            raw_execute_pool(&sql, Vec::new(), &reg).await.unwrap();
        }
        let (scheme, rest) = f.db.url.split_once("://").unwrap();
        let host = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
        let login = |role: &str| format!("{scheme}://{role}:pw@{host}");
        let (mig_url, app_url) = (login(&mig_role), login(&app_role));
        let secret = crate::auth::signed_cookie::SessionSecret::from_bytes(vec![7; 32]);
        let with_roles = |pg: crate::sql::PgPool| {
            TenantPools::new(pg)
                .config(crate::tenancy::TenantPoolsConfig {
                    schema_tenant_roles: true,
                    ..crate::tenancy::TenantPoolsConfig::default()
                })
                .login_secrets(crate::tenancy::logins::LoginDeriver::new(
                    secret.clone(),
                    None,
                ))
        };
        let mig = crate::sql::PgPool::connect(&mig_url).await.unwrap();
        let migrator = with_roles(mig.clone());
        std::fs::create_dir_all(f.dir()).unwrap();
        run_fleet(&migrator, &f.dir(), &mig_url, &FleetOptions::default())
            .await
            .unwrap();
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = "a1".into();
            o.display_name = "a1".into();
            o.storage_mode = StorageMode::Schema;
            o.backend_kind = crate::core::tenant::BackendKind::Postgres;
            o.database_url = None;
            o.schema_name = Some(schema.clone());
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&mig.clone().into()).await.unwrap();
        put(
            &f.dir(),
            "0001_items",
            &file("0001_items", &[], "tenant", items()),
        );
        let rep = run_fleet(&migrator, &f.dir(), &mig_url, &FleetOptions::default())
            .await
            .unwrap();
        assert_eq!(rep.failed().count(), 0, "{rep:?}");
        let sibling = sibling.then(|| format!("sx_{hex}_dw"));
        let mut grants = vec![
            format!(
                "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {app_role}"
            ),
            format!("GRANT USAGE, CREATE ON SCHEMA {schema} TO {app_role}"),
        ];
        if let Some(sib) = &sibling {
            assert!(exists_schema(&reg, sib).await, "the fleet made {sib}");
            grants.push(format!("GRANT USAGE, CREATE ON SCHEMA {sib} TO {app_role}"));
        }
        for sql in &grants {
            raw_execute_pool(sql, Vec::new(), &reg).await.unwrap();
        }
        let app = with_roles(crate::sql::PgPool::connect(&app_url).await.unwrap());
        Some(Self {
            f,
            migrator,
            app,
            mig_url,
            app_url,
            org,
            schema,
            sibling,
            _rule: rule,
        })
    }

    /// A connection as the tenant's own role.
    async fn tenant(&self) -> sqlx::PgConnection {
        let role = self
            .migrator
            .tenant_role(crate::tenancy::logins::LoginGeneration::ZERO, &self.schema)
            .await
            .unwrap()
            .expect("roles on");
        let opts: sqlx::postgres::PgConnectOptions = self.f.db.url.parse().unwrap();
        <sqlx::PgConnection as sqlx::Connection>::connect_with(&crate::tenancy::pools::pg_login(
            &role, opts,
        ))
        .await
        .unwrap()
    }

    /// Run `sql` as the app login on a bare connection: no rustango pool.
    async fn as_app(&self, sql: &str) {
        let pool = Pool::connect(&self.app_url).await.unwrap();
        raw_execute_pool(sql, Vec::new(), &pool).await.unwrap();
        pool.close().await;
    }

    async fn done(self) {
        self.app.invalidate("a1").await;
    }
}

#[cfg(feature = "postgres")]
async fn exists_schema(pool: &Pool, schema: &str) -> bool {
    let rows: Vec<(i64,)> = raw_query_pool(
        "SELECT count(*) FROM pg_catalog.pg_namespace WHERE nspname = $1",
        vec![schema.into()],
        pool,
    )
    .await
    .unwrap();
    rows[0].0 == 1
}

/// Beside a migrator, a table the app login makes through `ddl_pool` reaches
/// the tenant role, and the migrator still sets the role up afterwards.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_table_the_app_login_makes_beside_a_migrator_reaches_the_tenant_role() {
    let _g = serial().lock().await;
    let Some(t) = TwoLogins::new("ddl2nd", false).await else {
        return;
    };
    let ddl = t.app.ddl_pool(&t.org).await.unwrap();
    raw_execute_pool("CREATE TABLE app_jobs (id INT)", Vec::new(), &ddl)
        .await
        .unwrap();
    ddl.close().await;
    let mut conn = t.tenant().await;
    crate::testkit::sql::query(&format!("INSERT INTO {}.app_jobs VALUES (1)", t.schema))
        .execute(&mut conn)
        .await
        .expect("the tenant role writes the app login's table");
    // The migrator's next set-up skips the table it may not grant on.
    t.migrator
        .ensure_tenant_role(crate::tenancy::logins::LoginGeneration::ZERO, &t.schema)
        .await
        .expect("set-up beside a table the app login owns");
    let scoped = t.app.scoped_pool(&t.org).await.unwrap();
    let rows: Vec<(i32,)> = raw_query_pool("SELECT id FROM app_jobs", Vec::new(), &scoped)
        .await
        .expect("the app's tenant pool reads it");
    assert_eq!(rows.len(), 1);
    <sqlx::PgConnection as sqlx::Connection>::close(conn)
        .await
        .unwrap();
    t.done().await;
}

/// A table the app login made before its first pool for the tenant reaches
/// the tenant role through that pool's set-up, not only later ones.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_table_the_app_login_made_earlier_reaches_the_tenant_role() {
    let _g = serial().lock().await;
    let Some(t) = TwoLogins::new("ddlpre", false).await else {
        return;
    };
    t.as_app(&format!("CREATE TABLE {}.early (id INT)", t.schema))
        .await;
    let scoped = t.app.scoped_pool(&t.org).await.unwrap();
    raw_execute_pool("INSERT INTO early VALUES (1)", Vec::new(), &scoped)
        .await
        .expect("the tenant pool writes the earlier table");
    t.done().await;
}

/// A ledger the app login makes after its default privileges are in stays
/// read-only to the tenant role.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_ledger_the_app_login_makes_stays_read_only_to_the_tenant() {
    let _g = serial().lock().await;
    let Some(t) = TwoLogins::new("ddlledg", false).await else {
        return;
    };
    let ledger = Ledger::default_names();
    let reg = t.f.registry();
    for table in [
        &ledger.table,
        &ledger.events,
        &ledger.progress,
        &ledger.undo,
    ] {
        let sql = format!("DROP TABLE {}.{table}", t.schema);
        raw_execute_pool(&sql, Vec::new(), &reg).await.unwrap();
    }
    let ddl = t.app.ddl_pool(&t.org).await.unwrap();
    ledger.ensure(&ddl).await.unwrap();
    ddl.close().await;
    let mut conn = t.tenant().await;
    let main = format!("{}.{}", t.schema, ledger.table);
    crate::testkit::sql::query(&format!("SELECT count(*) FROM {main}"))
        .execute(&mut conn)
        .await
        .expect("the tenant reads the ledger");
    for table in [&ledger.table, &ledger.events] {
        let write = crate::testkit::sql::query(&format!("DELETE FROM {}.{table}", t.schema))
            .execute(&mut conn)
            .await;
        assert!(
            write.is_err_and(|e| e.to_string().contains("permission denied")),
            "the tenant role writes {table}"
        );
    }
    <sqlx::PgConnection as sqlx::Connection>::close(conn)
        .await
        .unwrap();
    t.done().await;
}

/// A sibling table the app login makes reaches the tenant role, and the
/// migrator's set-up and runs still pass beside it.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_sibling_table_the_app_login_makes_reaches_the_tenant_role() {
    let _g = serial().lock().await;
    let Some(t) = TwoLogins::new("ddlsib", true).await else {
        return;
    };
    let sib = t.sibling.clone().unwrap();
    let ddl = t.app.ddl_pool(&t.org).await.unwrap();
    let sql = format!("CREATE TABLE {sib}.app_rows (id INT)");
    raw_execute_pool(&sql, Vec::new(), &ddl).await.unwrap();
    ddl.close().await;
    let mut conn = t.tenant().await;
    crate::testkit::sql::query(&format!("INSERT INTO {sib}.app_rows VALUES (1)"))
        .execute(&mut conn)
        .await
        .expect("the tenant role writes the app login's sibling table");
    t.migrator
        .ensure_tenant_role(crate::tenancy::logins::LoginGeneration::ZERO, &t.schema)
        .await
        .expect("set-up beside a sibling table the app login owns");
    let more = json!([{"op": "create_table", "v": 1, "table": {"name": "more", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]);
    put(
        &t.f.dir(),
        "0002_more",
        &file("0002_more", &["0001_items"], "tenant", more),
    );
    let rep = run_fleet(
        &t.migrator,
        &t.f.dir(),
        &t.mig_url,
        &FleetOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    <sqlx::PgConnection as sqlx::Connection>::close(conn)
        .await
        .unwrap();
    t.done().await;
}

/// DB mode on `DB`: a registry and two tenant databases; the same row ids
/// in both; rolling one back leaves the other as it was (8.6).
async fn db_mode_tenants_stay_apart<DB: TenantDb>(
    registry_url: String,
    tenants: [String; 2],
    kind: crate::core::tenant::BackendKind,
) {
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    for (i, url) in tenants.iter().enumerate() {
        let slug = format!("d{i}");
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.clone();
            o.display_name = slug.clone();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let rep = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let conns: Vec<Pool> = {
        let mut v = Vec::new();
        for url in &tenants {
            v.push(Pool::connect(url).await.unwrap());
        }
        v
    };
    // A model's content type and codenames are there, with no seeding call.
    for c in &conns {
        crate::orm::contenttypes::GenericForeignKey::for_target::<crate::auth::permissions::Role>(
            c, 1,
        )
        .await
        .expect("the tenant's content types are seeded");
        assert!(count(c, "SELECT COUNT(*) FROM rustango_permissions").await > 0);
    }
    // The same id in both, with a code of each tenant's own.
    for (c, code) in conns.iter().zip(["a", "b"]) {
        raw_execute_pool(
            &format!("INSERT INTO items (id, code) VALUES (1, '{code}')"),
            Vec::new(),
            c,
        )
        .await
        .unwrap();
    }
    assert_eq!(rows(&conns[0], "items").await, [(1, "a".to_owned())]);
    assert_eq!(rows(&conns[1], "items").await, [(1, "b".to_owned())]);
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    let d0 = Org::objects()
        .where_(Org::slug.eq("d0".to_owned()))
        .fetch(&registry)
        .await
        .unwrap()
        .remove(0);
    let t0 = target(&pools, &d0, &registry_url).await.unwrap();
    // Each step pool is the tenant's; SQLite has no schema aliases to name.
    let step = t0.pool().await;
    let want = (kind != crate::core::tenant::BackendKind::Sqlite).then(|| {
        let db = tenants[0]
            .rsplit('/')
            .next()
            .unwrap()
            .split('?')
            .next()
            .unwrap();
        crate::sql::PoolRole::Tenant(crate::sql::TenantPlace::Database(db.to_owned()))
    });
    assert_eq!(step.role(), want);
    step.close().await;
    assert_eq!(
        pools.registry_pool().role(),
        Some(crate::sql::PoolRole::Registry)
    );
    let back = super::tenant_opts(&t0);
    assert_eq!(
        run::downgrade(&t0.pool().await, &dir, 1, &back)
            .await
            .unwrap()
            .rolled_back,
        ["0001_items"]
    );
    assert!(crate::migrate::v2::catalog::read_table(&conns[0], "items")
        .await
        .unwrap()
        .is_none());
    assert_eq!(rows(&conns[1], "items").await, [(1, "b".to_owned())]);
    // Nothing of the tenants' reached the registry.
    assert!(crate::migrate::v2::catalog::read_table(&registry, "items")
        .await
        .unwrap()
        .is_none());
    for c in conns {
        c.close().await;
    }
    registry.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn db_mode_tenants_stay_apart_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "dbr").await,
        Scratch::create(&admin, "dba").await,
        Scratch::create(&admin, "dbb").await,
    );
    db_mode_tenants_stay_apart::<sqlx::Postgres>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::Postgres,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn db_mode_tenants_stay_apart_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("db_mode_tenants_stay_apart_mysql").await else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "dbr").await,
        Scratch::create(&admin, "dba").await,
        Scratch::create(&admin, "dbb").await,
    );
    db_mode_tenants_stay_apart::<sqlx::MySql>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn db_mode_tenants_stay_apart_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
    db_mode_tenants_stay_apart::<sqlx::Sqlite>(
        url("registry.db"),
        [url("a.db"), url("b.db")],
        crate::core::tenant::BackendKind::Sqlite,
    )
    .await;
}

const LB_ITEM: &str = r#"{"engine": 2, "format": 1, "id": "0001_initial", "app": "lb", "target": "tenant",
  "parents": [], "operations": [{"op": "adopt_table", "v": 1, "table": {"name": "lb_item",
  "scope": "tenant", "fields": [{"column": "id", "ty": "i64", "primary_key": true,
  "nullable": false}, {"column": "code", "ty": "string", "max_length": 40, "nullable": true}]}}]}"#;

/// A synced library (`lb`, owning `lb_item`) and a project file whose FK
/// waits for it.
fn library_project(dir: &Path) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let order = json!([{"op": "create_table", "v": 1, "table": {"name": "lb_order", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                   {"column": "item_id", "ty": "i64", "nullable": false,
                    "fk": {"name": "lb_order_item_id_fk", "to": "lb_item", "on": "id"}}]},
        "indexes": [{"name": "lb_order_item_id_idx", "columns": ["item_id"]}]}]);
    let mut f = file("0001_orders", &[], "tenant", order);
    f["depends_on"] = json!(["lb:0001_initial"]);
    put(dir, "0001_orders", &f);
    let lib =
        crate::migrate::library::Library::new("lb-lib", "1.0.0", &[("0001_initial", LB_ITEM)])
            .unwrap();
    let r = lib.sync(dir).unwrap();
    assert!(!r.marker_only && r.written.len() == 1, "{r:?}");
    r.folder
}

/// A hand edit of a library file, and a project file waiting behind it.
fn edit_library(dir: &Path, folder: &Path) {
    std::fs::write(
        folder.join("0001_initial.json"),
        LB_ITEM.replace("40", "41"),
    )
    .unwrap();
    let n = json!([{"op": "add_column", "v": 1, "table": "lb_order",
        "column": {"column": "n", "ty": "i32", "nullable": true}}]);
    put(
        dir,
        "0002_n",
        &file("0002_n", &["0001_orders"], "tenant", n),
    );
}

/// Schema mode: the library's files run in every tenant's schema like the
/// project's; an edited library file refuses the fleet before any tenant.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_library_chain_runs_in_schema_tenants() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("libs").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    let folder = library_project(&f.dir());
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let reg = f.registry();
    for s in ["s_t1", "s_t2"] {
        assert!(exists_in(&reg, s, "lb_item").await && exists_in(&reg, s, "lb_order").await);
        let rows = count(
            &reg,
            &format!(
                "SELECT COUNT(*) FROM {s}.{} WHERE app = 'lb' AND id = '0001_initial'",
                Ledger::default_names().table
            ),
        )
        .await;
        assert_eq!(rows, 1, "{s}");
    }
    assert!(!exists_in(&reg, "public", "lb_item").await);
    edit_library(&f.dir(), &folder);
    let e = f.fleet(&FleetOptions::default()).await.unwrap_err();
    assert!(
        e.to_string().contains("MV2-E021") && e.to_string().contains("lb-lib"),
        "{e}"
    );
    for s in ["s_t1", "s_t2"] {
        let n = count(
            &reg,
            &format!(
                "SELECT COUNT(*) FROM information_schema.columns \
                 WHERE table_schema = '{s}' AND table_name = 'lb_order' AND column_name = 'n'"
            ),
        )
        .await;
        assert_eq!(n, 0, "{s}");
    }
}

/// DB mode on `DB`: the same, per tenant database.
async fn a_library_chain_runs_in_db_tenants<DB: TenantDb>(
    registry_url: String,
    tenants: [String; 2],
    kind: crate::core::tenant::BackendKind,
) {
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    for (i, url) in tenants.iter().enumerate() {
        let slug = format!("l{i}");
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.clone();
            o.display_name = slug.clone();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    let folder = library_project(&dir);
    let rep = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let mut conns = Vec::new();
    for url in &tenants {
        let c = Pool::connect(url).await.unwrap();
        for t in ["lb_item", "lb_order"] {
            assert!(
                crate::migrate::v2::catalog::read_table(&c, t)
                    .await
                    .unwrap()
                    .is_some(),
                "{t}"
            );
        }
        let rows = Ledger::default_names().rows(&c).await.unwrap();
        assert!(
            rows.iter().any(|r| r.app == "lb" && r.id == "0001_initial"),
            "{rows:?}"
        );
        conns.push(c);
    }
    assert!(
        crate::migrate::v2::catalog::read_table(&registry, "lb_item")
            .await
            .unwrap()
            .is_none()
    );
    edit_library(&dir, &folder);
    let e = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("MV2-E021") && e.to_string().contains("lb-lib"),
        "{e}"
    );
    for c in conns {
        let t = crate::migrate::v2::catalog::read_table(&c, "lb_order")
            .await
            .unwrap()
            .unwrap();
        assert!(!t.columns.iter().any(|x| x.name == "n"));
        c.close().await;
    }
    registry.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_library_chain_runs_in_db_tenants_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "lbr").await,
        Scratch::create(&admin, "lba").await,
        Scratch::create(&admin, "lbb").await,
    );
    a_library_chain_runs_in_db_tenants::<sqlx::Postgres>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::Postgres,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_library_chain_runs_in_db_tenants_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("a_library_chain_runs_in_db_tenants_mysql").await else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "lbr").await,
        Scratch::create(&admin, "lba").await,
        Scratch::create(&admin, "lbb").await,
    );
    a_library_chain_runs_in_db_tenants::<sqlx::MySql>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_library_chain_runs_in_db_tenants_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
    a_library_chain_runs_in_db_tenants::<sqlx::Sqlite>(
        url("registry.db"),
        [url("a.db"), url("b.db")],
        crate::core::tenant::BackendKind::Sqlite,
    )
    .await;
}

/// Boot (8.3): two replicas boot together on one registry; the fleet runs
/// once. A tenant whose migration fails does not stop the boot: it is in
/// maintenance and answers 503, the other tenant serves.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn boot_runs_the_fleet_and_parks_a_failed_tenant() {
    use tower::ServiceExt as _;
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite://{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let registry = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let root = tmp.path().join("project");
    let dir = root.join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let builder =
        || crate::server::Builder::from_pool(registry.clone(), registry_url.clone(), "localhost");
    let first = builder().migrate(&root).await.unwrap();
    let pools = first.pools().clone();
    for slug in ["ok", "bad"] {
        let mut o = Org::new(slug.to_owned());
        o.storage_mode = StorageMode::Database;
        o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
        o.database_url = Some(url(&format!("{slug}.db")));
        o.host_pattern = Some(format!("{slug}.localhost"));
        o.insert(&pools.registry_pool()).await.unwrap();
    }
    // `bad` already holds a table named like the one the file creates.
    let bad = Pool::connect(&url("bad.db")).await.unwrap();
    raw_execute_pool("CREATE TABLE items (x INTEGER)", Vec::new(), &bad)
        .await
        .unwrap();
    bad.close().await;
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let (a, b) = tokio::join!(builder().migrate(&root), builder().migrate(&root));
    let (a, _b) = (a.unwrap(), b.unwrap());
    let ok = Pool::connect(&url("ok.db")).await.unwrap();
    let ledger = Ledger::default_names().table;
    assert_eq!(
        count(
            &ok,
            &format!("SELECT COUNT(*) FROM {ledger} WHERE id = '0001_items'")
        )
        .await,
        1
    );
    ok.close().await;
    assert_eq!(a.pools().tenants_in_maintenance(), ["bad"]);
    let app = a
        .api(
            axum::Router::new().route(
                "/who",
                axum::routing::get(
                    |t: crate::tenancy::extractors::Tenant<sqlx::Sqlite>| async move {
                        t.org.slug.clone()
                    },
                ),
            ),
        )
        .into_router()
        .await
        .unwrap();
    let get = |host: &str| {
        axum::http::Request::builder()
            .uri("/who")
            .header("host", host)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let resp = app.clone().oneshot(get("ok.localhost")).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let resp = app.clone().oneshot(get("bad.localhost")).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    // Fixed, and migrated by another process: it serves again, no restart.
    let bad = Pool::connect(&url("bad.db")).await.unwrap();
    raw_execute_pool("DROP TABLE items", Vec::new(), &bad)
        .await
        .unwrap();
    bad.close().await;
    let other = TenantPools::new(registry.clone());
    let rep = run_fleet(&other, &root, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let resp = app.clone().oneshot(get("bad.localhost")).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    // Rolled back from the CLI: the running server parks it too.
    tenancy_cli(
        &other,
        &registry_url,
        &dir,
        &["dbmigrate", "down", "--tenant", "ok"],
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let resp = app.clone().oneshot(get("ok.localhost")).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    // Applied again by another run: it serves.
    run_fleet(&other, &root, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let resp = app.oneshot(get("ok.localhost")).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
}

/// The same tenant file, with `phase`.
/// Boot logs what the fleet applied: the registry's ids and each tenant's,
/// as a single-database boot logs its own.
#[cfg(all(feature = "sqlite", feature = "runtime"))]
#[tokio::test]
async fn boot_logs_what_the_fleet_applied() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite://{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let registry = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let root = tmp.path().join("project");
    let dir = root.join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let builder =
        || crate::server::Builder::from_pool(registry.clone(), registry_url.clone(), "localhost");
    let first = builder().migrate(&root).await.unwrap();
    let mut o = Org::new("acme".to_owned());
    o.storage_mode = StorageMode::Database;
    o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
    o.database_url = Some(url("acme.db"));
    o.insert(&first.pools().registry_pool()).await.unwrap();
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let buf = crate::testkit::CaptureWriter::default();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(buf.clone()),
    );
    let guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    builder().migrate(&root).await.unwrap();
    drop(guard);
    let out = buf.contents();
    assert!(
        out.lines().any(|l| l.contains("applied")
            && l.contains("tenant=acme")
            && l.contains("migration=0001_items")),
        "{out}"
    );
}

/// The public entry runs whichever engine the project uses: v1 on a project
/// with no v2 file, the v2 fleet once one lands, with one report shape.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn migrate_tenants_runs_either_engine() {
    use crate::tenancy::migrate::{migrate_tenants, MigrateOptions, TenantMigrationEvent};
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite://{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let registry = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let root = tmp.path().join("project");
    let dir = root.join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let booted = crate::server::Builder::from_pool(registry.clone(), registry_url, "localhost")
        .migrate(&root)
        .await
        .unwrap();
    let mut o = Org::new("acme".to_owned());
    o.storage_mode = StorageMode::Database;
    o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
    o.database_url = Some(url("acme.db"));
    o.insert(&booted.pools().registry_pool()).await.unwrap();
    let pools = TenantPools::new(registry);

    let v1 = migrate_tenants(&pools, &root, MigrateOptions::new())
        .await
        .unwrap();
    assert!(v1.all_ok(), "{v1:?}");
    assert_eq!(
        v1.tenants
            .iter()
            .map(|t| t.slug.as_str())
            .collect::<Vec<_>>(),
        ["acme"]
    );

    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let seen = std::sync::Mutex::new(Vec::new());
    let observer = |e: TenantMigrationEvent| seen.lock().unwrap().push(e);
    let v2 = migrate_tenants(&pools, &root, MigrateOptions::new().observer(&observer))
        .await
        .unwrap();
    assert!(v2.all_ok(), "{v2:?}");
    let applied: Vec<_> = v2.tenants[0]
        .applied
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    assert_eq!(
        (v2.tenants[0].slug.as_str(), applied),
        ("acme", vec!["0001_items"])
    );
    let seen = seen.into_inner().unwrap();
    assert!(
        seen.iter().any(|e| matches!(
            e,
            TenantMigrationEvent::TenantFinished { slug, applied: 1, error: None, .. } if slug == "acme"
        )),
        "{seen:?}"
    );
}

#[cfg(any(feature = "postgres", feature = "sqlite"))]
/// A SQLite tenant's file is created by a run on a registered tenant only:
/// never by a read, nor for a tenant purged since its row was read.
#[cfg(all(feature = "sqlite", feature = "manage"))]
#[tokio::test]
async fn only_a_run_of_a_registered_tenant_creates_its_sqlite_file() {
    use crate::core::Column as _;
    let _g = serial().lock().await;
    // Engine v1 (no files), then engine v2.
    for v2 in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let url = |n: &str| format!("sqlite://{}?mode=rwc", tmp.path().join(n).display());
        let registry_url = url("registry.db");
        let registry = crate::sql::SqlitePool::connect(&registry_url)
            .await
            .unwrap();
        let root = tmp.path().join("project");
        let dir = root.join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        if v2 {
            put(
                &dir,
                "0001_items",
                &file("0001_items", &[], "tenant", items()),
            );
        }
        let builder =
            crate::server::Builder::from_pool(registry.clone(), registry_url.clone(), "localhost");
        builder.migrate(&root).await.unwrap();
        let pools = TenantPools::new(registry);
        let db = tmp.path().join("acme.db");
        let mut org = Org::new("acme".to_owned());
        org.storage_mode = StorageMode::Database;
        org.backend_kind = crate::core::tenant::BackendKind::Sqlite;
        org.database_url = Some(url("acme.db"));
        org.insert(&pools.registry_pool()).await.unwrap();

        if v2 {
            let fo = FleetOptions::default();
            let plan = plan_fleet(&pools, &dir, &registry_url, &fo).await.unwrap();
            let acme = plan.iter().find(|(t, _)| t == "tenant acme").unwrap();
            let planned = acme.1.as_ref().unwrap();
            assert!(planned.iter().any(|l| l == "-- 0001_items"), "{planned:?}");
            let behind = fleet_behind(&pools, &dir, &registry_url, &fo)
                .await
                .unwrap();
            assert_eq!(behind, ["acme"]);
            assert!(!db.exists(), "a read created the tenant file");
        }

        let migrate =
            || crate::tenancy::migrate_one_tenant(&pools, &org, &dir, &registry_url, None);
        migrate().await.unwrap();
        assert!(db.exists(), "v2 = {v2}: the run did not create the file");

        // As a purge does: deactivate, delete the file, then the row.
        let registry = pools.registry_pool();
        let row = || Org::objects().where_(Org::slug.eq("acme".to_owned()));
        let off = row().update().set("active", false).compile().unwrap();
        crate::sql::update_pool(&off, &registry).await.unwrap();
        assert!(pools.close_tenant("acme").await);
        std::fs::remove_file(&db).unwrap();
        for step in ["deactivated", "deleted"] {
            let e = migrate().await.unwrap_err();
            assert!(
                matches!(&e, TenancyError::DatabaseMissing { slug } if slug == "acme"),
                "v2 = {v2}, row {step}: {e:?}"
            );
            let del = row().compile_delete().unwrap();
            crate::sql::delete_pool(&del, &registry).await.unwrap();
        }
        // A fleet step that reached the tenant before the purge.
        let step = target(&pools, &org, &registry_url).await.unwrap();
        assert!(matches!(
            step.open().await.map(drop),
            Err(TenancyError::DatabaseMissing { .. })
        ));
        assert!(!db.exists(), "v2 = {v2}: a purged tenant's file came back");
    }
}

#[cfg(any(feature = "postgres", feature = "sqlite"))]
fn phased(id: &str, parents: &[&str], phase: &str, ops: Value) -> Value {
    let mut f = file(id, parents, "tenant", ops);
    f["phase"] = json!(phase);
    f
}

#[cfg(feature = "postgres")]
fn table_op(name: &str) -> Value {
    json!([{"op": "create_table", "v": 1, "table": {"name": name, "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}])
}

/// A seed that fails on a tenant holding row 99 (a duplicate key).
#[cfg(feature = "postgres")]
fn seed_failing_on_99() -> Value {
    json!([{"op": "data_sql", "v": 1, "id": "seed_v1",
        "tables": {"write": ["items"]},
        "up": {"any": "INSERT INTO {{t:items}} ({{c:id}}, {{c:code}}) VALUES (1, 'dup')"},
        "down": {"any": "DELETE FROM {{t:items}} WHERE {{c:id}} = 1"}}])
}

/// Decision 10: an inactive tenant is migrated by default; `--active-only`
/// leaves it out.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn an_inactive_tenant_is_migrated() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("inactive").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    let reg = f.registry();
    raw_execute_pool(
        "UPDATE rustango_orgs SET active = FALSE WHERE slug = 't2'",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    assert!(exists_in(&reg, "s_t2", "items").await);
    put(
        &f.dir(),
        "0002_other",
        &file("0002_other", &["0001_items"], "tenant", table_op("other")),
    );
    f.fleet(&FleetOptions {
        active_only: true,
        ..FleetOptions::default()
    })
    .await
    .unwrap();
    assert!(exists_in(&reg, "s_t1", "other").await);
    assert!(!exists_in(&reg, "s_t2", "other").await);
}

/// A tenant provisioned while the fleet runs is migrated before it ends:
/// the fleet re-reads the orgs until none is new (8.3).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_tenant_provisioned_mid_rollout_is_migrated() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("midroll").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    // Slow enough to provision a tenant while t1 migrates.
    let slow = json!([{"op": "create_table", "v": 1, "table": {"name": "items", "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}},
        {"op": "data_sql", "v": 1, "id": "slow_v1", "tables": {"write": ["items"]},
         "up": {"any": "INSERT INTO {{t:items}} ({{c:id}}) SELECT 1 FROM pg_sleep(1.5)"},
         "down": {"any": "DELETE FROM {{t:items}}"}}]);
    put(
        &f.dir(),
        "0001_slow",
        &file("0001_slow", &[], "tenant", slow),
    );
    let reg = f.registry();
    let poller = {
        let reg = reg.clone();
        tokio::spawn(async move {
            for _ in 0..200 {
                let running = cache_all(&reg)
                    .await
                    .unwrap_or_default()
                    .iter()
                    .any(|c| c.0 == "t1" && c.1 == "running");
                if running {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            false
        })
    };
    let fo = FleetOptions::default();
    let fleet = f.fleet(&fo);
    let provision = async {
        assert!(poller.await.unwrap(), "t1 never ran");
        f.add_org("t9").await;
    };
    let (rep, ()) = tokio::join!(fleet, provision);
    let rep = rep.unwrap();
    let ran: Vec<&str> = rep.tenants.iter().map(|t| t.slug.as_str()).collect();
    assert_eq!(ran, ["t1", "t9"], "{rep:?}");
    assert_eq!(count(&reg, "SELECT COUNT(*) FROM s_t9.items").await, 1);
}

/// Canaries go first; a canary failure stops the fleet and parks the rest.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_canary_failure_stops_the_fleet() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("canary").await else {
        return;
    };
    f.with_orgs(&["t1", "t2", "t3"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    let reg = f.registry();
    raw_execute_pool(
        "INSERT INTO s_t3.items (id, code) VALUES (1, 'x')",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    put(
        &f.dir(),
        "0002_seed",
        &file("0002_seed", &["0001_items"], "tenant", seed_failing_on_99()),
    );
    let rep = f
        .fleet(&FleetOptions {
            canaries: vec!["t3".into()],
            ..FleetOptions::default()
        })
        .await
        .unwrap();
    assert!(rep.stopped, "{rep:?}");
    let ran: Vec<&str> = rep.tenants.iter().map(|t| t.slug.as_str()).collect();
    assert_eq!(ran, ["t3"], "{rep:?}");
    assert_eq!(rep.skipped, ["t1", "t2"]);
    assert_eq!(count(&reg, "SELECT COUNT(*) FROM s_t1.items").await, 0);
}

/// `--parallel 3` migrates every tenant, each once.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_parallel_fleet_migrates_every_tenant() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("parallel").await else {
        return;
    };
    let slugs = ["t1", "t2", "t3", "t4", "t5"];
    f.with_orgs(&slugs).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let rep = f
        .fleet(&FleetOptions {
            parallel: 3,
            ..FleetOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let mut ran: Vec<&str> = rep.tenants.iter().map(|t| t.slug.as_str()).collect();
    ran.sort_unstable();
    assert_eq!(ran, slugs);
    for s in slugs {
        assert!(exists_in(&f.registry(), &format!("s_{s}"), "items").await);
    }
}

/// Schema mode: a `make --fill` default holds in the tenant schemas until
/// the fleet's contract stage, so an old writer keeps inserting in between.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn an_old_writer_survives_a_fleet_expand() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("oldw").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    let add = json!([{"op": "add_column", "v": 1, "table": "items",
        "column": {"column": "qty", "ty": "i64", "nullable": false, "default": "5"}}]);
    let drop = json!([{"op": "alter_column", "v": 1, "table": "items", "column": "qty",
        "changes": {"default": {"from": "5", "to": null}}}]);
    put(
        &f.dir(),
        "0002_qty",
        &file("0002_qty", &["0001_items"], "tenant", add),
    );
    put(
        &f.dir(),
        "0003_qty_contract",
        &phased("0003_qty_contract", &["0002_qty"], "contract", drop),
    );
    f.fleet(&FleetOptions {
        expand_only: true,
        ..FleetOptions::default()
    })
    .await
    .unwrap();
    let reg = f.registry();
    for s in ["s_t1", "s_t2"] {
        let sql = format!("INSERT INTO {s}.items (id, code) VALUES (1, 'old')");
        raw_execute_pool(&sql, Vec::new(), &reg)
            .await
            .unwrap_or_else(|e| panic!("{s}: an old writer fails after expand: {e}"));
        let qty = count(&reg, &format!("SELECT qty FROM {s}.items WHERE id = 1")).await;
        assert_eq!(qty, 5, "{s}");
    }
    f.fleet(&FleetOptions::default()).await.unwrap();
    for s in ["s_t1", "s_t2"] {
        let sql = format!("INSERT INTO {s}.items (id, code) VALUES (2, 'old')");
        assert!(
            raw_execute_pool(&sql, Vec::new(), &reg).await.is_err(),
            "{s}: the contract stage left the default"
        );
    }
}

/// Contract files wait until every tenant reached its expand head (8.3):
/// one tenant failing an expand file keeps contract files off all of them;
/// `--phase expand` stops there; `--allow-mixed-heads` lifts the gate.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn contract_files_wait_for_every_expand_head() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("contract").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    let reg = f.registry();
    raw_execute_pool(
        "INSERT INTO s_t2.items (id, code) VALUES (1, 'x')",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    put(
        &f.dir(),
        "0002_seed",
        &phased("0002_seed", &["0001_items"], "expand", seed_failing_on_99()),
    );
    put(
        &f.dir(),
        "0003_gone",
        &phased("0003_gone", &["0002_seed"], "contract", table_op("gone")),
    );
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(
        rep.failed().map(|t| t.slug.as_str()).collect::<Vec<_>>(),
        ["t2"]
    );
    assert_eq!(count(&reg, "SELECT COUNT(*) FROM s_t1.items").await, 1);
    assert!(!exists_in(&reg, "s_t1", "gone").await, "contract ran early");
    // `--phase expand` with every tenant able: still no contract file.
    raw_execute_pool("DELETE FROM s_t2.items", Vec::new(), &reg)
        .await
        .unwrap();
    f.fleet(&FleetOptions {
        expand_only: true,
        ..FleetOptions::default()
    })
    .await
    .unwrap();
    assert_eq!(count(&reg, "SELECT COUNT(*) FROM s_t2.items").await, 1);
    assert!(!exists_in(&reg, "s_t1", "gone").await);
    // A plain run: every expand head is reached, contract files run.
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    assert_eq!(rep.tenants.len(), 2, "one line per tenant: {rep:?}");
    for s in ["s_t1", "s_t2"] {
        assert!(exists_in(&reg, s, "gone").await, "{s}");
    }
    // `--allow-mixed-heads`: t1 takes a contract file while t2 fails its expand.
    raw_execute_pool(
        "INSERT INTO s_t2.items (id, code) VALUES (2, 'y')",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    let seed2 = json!([{"op": "data_sql", "v": 1, "id": "seed2_v1",
        "tables": {"write": ["items"]},
        "up": {"any": "INSERT INTO {{t:items}} ({{c:id}}, {{c:code}}) VALUES (2, 'y')"},
        "down": {"any": "DELETE FROM {{t:items}} WHERE {{c:id}} = 2"}}]);
    put(
        &f.dir(),
        "0004_seed",
        &phased("0004_seed", &["0003_gone"], "expand", seed2),
    );
    put(
        &f.dir(),
        "0005_gone",
        &phased("0005_gone", &["0004_seed"], "contract", table_op("gone2")),
    );
    f.fleet(&FleetOptions {
        allow_mixed_heads: true,
        ..FleetOptions::default()
    })
    .await
    .unwrap();
    assert!(exists_in(&reg, "s_t1", "gone2").await);
    assert!(!exists_in(&reg, "s_t2", "gone2").await);
}

/// The fleet run record (8.3): a run that died with another plan refuses
/// the next one until `--abandon-fleet-run`; the same plan resumes it.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn an_unfinished_fleet_run_with_another_plan_refuses() {
    use crate::migrate::v2::ledger::{fleet_runs, FLEET_RUNS};
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("record").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    let reg = f.registry();
    let runs = fleet_runs(&reg).await.unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(
        (runs[0].1.as_str(), runs[0].2.as_str()),
        ("up", "succeeded")
    );
    let dead = |id: &str, plan: &str| {
        format!(
            "INSERT INTO {FLEET_RUNS} (run_id, direction, plan_hash, state, started_at) \
             VALUES ('{id}', 'up', '{plan}', 'running', now())"
        )
    };
    raw_execute_pool(&dead("dead1", "an-older-plan"), Vec::new(), &reg)
        .await
        .unwrap();
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("refused");
    assert!(e.to_string().contains("--abandon-fleet-run"), "{e}");
    assert!(!exists_in(&reg, "s_t1", "items").await);
    f.fleet(&FleetOptions {
        abandon: true,
        ..FleetOptions::default()
    })
    .await
    .unwrap();
    assert!(exists_in(&reg, "s_t1", "items").await);
    let plan = run::plan_hash(&crate::migrate::v2::load::load_project(&f.dir()).unwrap());
    raw_execute_pool(&dead("dead2", &plan), Vec::new(), &reg)
        .await
        .unwrap();
    f.fleet(&FleetOptions::default()).await.unwrap();
    let states: std::collections::BTreeMap<String, String> = fleet_runs(&reg)
        .await
        .unwrap()
        .into_iter()
        .map(|(id, _, s)| (id, s))
        .collect();
    assert_eq!(states["dead1"], "abandoned");
    assert_eq!(states["dead2"], "resumed");
    assert!(!states.values().any(|s| s == "running"), "{states:?}");
}

/// A raw HTTP/1.1 GET: the status code.
#[cfg(all(feature = "sqlite", feature = "manage"))]
async fn http_status(port: u16, path: &str) -> Option<u16> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.ok()?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.ok()?;
    String::from_utf8_lossy(&buf)
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Boot binds before the fleet runs (6.11, 8.3): `/health` answers 200 and
/// `/ready` 503 while it waits for the fleet lock; the app opens after.
#[cfg(all(feature = "sqlite", feature = "manage"))]
#[tokio::test]
async fn boot_binds_before_the_fleet_runs() {
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let registry_url = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("registry.db").display()
    );
    let registry = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let root = tmp.path().join("project");
    // A v2 project: the boot runs the fleet.
    put(
        &root.join("migrations"),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (held_tx, held) = tokio::sync::oneshot::channel();
    let (go_tx, go) = tokio::sync::oneshot::channel::<()>();
    let holder_pool: Pool = registry.clone().into();
    let holder = tokio::spawn(async move {
        run::fleet_locked(&holder_pool, || async {
            held_tx.send(()).unwrap();
            let _ = go.await;
            Ok(())
        })
        .await
        .unwrap();
    });
    held.await.unwrap();
    // The boot future is not `Send`, as `run-server`'s: drive it beside the client.
    let b = crate::server::Builder::from_pool(registry.clone(), registry_url, "localhost")
        .with_health();
    let addr = format!("127.0.0.1:{port}");
    let server = b.serve_after_fleet(
        &addr,
        root,
        crate::server::FleetBoot::Migrate,
        crate::server::shutdown::ServeOptions::default(),
        |_| async { Ok(()) },
    );
    let client = async {
        let mut health = None;
        for _ in 0..100 {
            health = http_status(port, "/health").await;
            if health.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(health, Some(200));
        assert_eq!(http_status(port, "/ready").await, Some(503));
        go_tx.send(()).unwrap();
        holder.await.unwrap();
        let mut ready = None;
        for _ in 0..200 {
            ready = http_status(port, "/ready").await;
            if ready == Some(200) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(ready, Some(200));
    };
    tokio::select! {
        r = server => panic!("the server ended: {:?}", r.err().map(|e| e.to_string())),
        () = client => {}
    }
}

/// A registry table, and a tenant file with an FK to it.
fn put_fk_to_registry(dir: &Path) {
    let reg = json!([{"op": "create_table", "v": 1, "table": {"name": "plan", "scope": "registry",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]);
    put(dir, "0001_plan", &file("0001_plan", &[], "registry", reg));
    let t = json!([{"op": "create_table", "v": 1, "table": {"name": "invoice", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
            {"column": "plan_id", "ty": "i64", "nullable": false,
             "fk": {"to": "plan", "on": "id", "name": "invoice_plan_fk"}}]},
        "indexes": [{"name": "invoice_plan_idx", "columns": ["plan_id"]}]}]);
    put(dir, "0001_invoice", &file("0001_invoice", &[], "tenant", t));
}

fn assert_fk_refused(e: &TenancyError) {
    let msg = e.to_string();
    assert!(
        msg.contains("MV2-E030") && msg.contains("references registry table `plan`"),
        "{msg}"
    );
}

/// The tenant→registry FK ban in schema mode: the fleet refuses, no
/// tenant table is made (8.5).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_tenant_fk_to_the_registry_is_refused_in_schema_mode() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("fkschema").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    put_fk_to_registry(&f.dir());
    assert_fk_refused(
        &f.fleet(&FleetOptions::default())
            .await
            .expect_err("refused"),
    );
    assert!(!exists_in(&f.registry(), "s_t1", "invoice").await);
}

/// The FK ban in DB mode on `DB`.
async fn fk_to_registry_refused_db_mode<DB: TenantDb>(
    registry_url: String,
    tenant_url: String,
    kind: crate::core::tenant::BackendKind,
) {
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "d0".into();
        o.display_name = "d0".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = kind;
        o.database_url = Some(tenant_url.clone());
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&registry).await.unwrap();
    put_fk_to_registry(&dir);
    let e = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .expect_err("refused");
    assert_fk_refused(&e);
    let t = Pool::connect(&tenant_url).await.unwrap();
    assert!(crate::migrate::v2::catalog::read_table(&t, "invoice")
        .await
        .unwrap()
        .is_none());
    t.close().await;
    registry.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_tenant_fk_to_the_registry_is_refused_in_db_mode_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, a) = (
        Scratch::create(&admin, "fkr").await,
        Scratch::create(&admin, "fka").await,
    );
    fk_to_registry_refused_db_mode::<sqlx::Postgres>(
        r.url.clone(),
        a.url.clone(),
        crate::core::tenant::BackendKind::Postgres,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_tenant_fk_to_the_registry_is_refused_in_db_mode_mysql() {
    let _g = serial().lock().await;
    let Some(admin) =
        engine_mysql_url("a_tenant_fk_to_the_registry_is_refused_in_db_mode_mysql").await
    else {
        return;
    };
    let (r, a) = (
        Scratch::create(&admin, "fkr").await,
        Scratch::create(&admin, "fka").await,
    );
    fk_to_registry_refused_db_mode::<sqlx::MySql>(
        r.url.clone(),
        a.url.clone(),
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_tenant_fk_to_the_registry_is_refused_in_db_mode_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
    fk_to_registry_refused_db_mode::<sqlx::Sqlite>(
        url("registry.db"),
        url("a.db"),
        crate::core::tenant::BackendKind::Sqlite,
    )
    .await;
}

/// Adopt for a tenancy folder (9.2): every tenant behind the v1 head is
/// listed and the fleet blocks with the pre-switch message; caught up,
/// each target records its own checkpoint.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_tenancy_project_switches_and_behind_tenants_block() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("adopt").await else {
        return;
    };
    let dir = f.dir();
    crate::migrate::v2::run::live_tests::v1_tenancy_project(&dir, false);
    let pools = f.pools();
    crate::tenancy::migrate::migrate_registry(&pools, &dir)
        .await
        .unwrap();
    for slug in ["t1", "t2", "t3"] {
        f.add_org(slug).await;
    }
    crate::tenancy::migrate::migrate_tenants_pg(&pools, &dir, &f.db.url)
        .await
        .unwrap();
    let reg = f.registry();
    let v1 = crate::migrate::LEDGER_TABLE;
    let behind = |s: &str, from: &str, to: &str| {
        format!("UPDATE {s}.{v1} SET name = '{to}' WHERE name = '{from}'")
    };
    for s in ["s_t2", "s_t3"] {
        raw_execute_pool(&behind(s, "0003_total", "0003_x"), Vec::new(), &reg)
            .await
            .unwrap();
    }
    crate::migrate::v2::adopt::adopt(&dir, crate::migrate::v2::state::Backend::Postgres).unwrap();
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("blocked");
    let msg = e.to_string();
    assert!(
        msg.contains("t2:") && msg.contains("t3:") && !msg.contains("t1:"),
        "{msg}"
    );
    assert!(
        msg.contains("behind the engine v1 head") && msg.contains("to reach `0003_total`"),
        "{msg}"
    );
    for s in ["s_t2", "s_t3"] {
        raw_execute_pool(&behind(s, "0003_x", "0003_total"), Vec::new(), &reg)
            .await
            .unwrap();
    }
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    assert!(
        rep.tenants
            .iter()
            .all(|t| t.applied == ["0004_adopt_tenant"]),
        "{rep:?}"
    );
    let v2 = Ledger::default_names().table;
    assert_eq!(
        count(
            &reg,
            &format!("SELECT COUNT(*) FROM public.{v2} WHERE id = '0004_adopt_registry'")
        )
        .await,
        1
    );
    // The 0.69.0 upgrade (13.1 row 7): every framework table taken over
    // with no DDL, in the registry and in each tenant schema.
    no_system_ddl(&reg).await;
    for slug in ["t1", "t2", "t3"] {
        let t = target(&pools, &f.org(slug).await, &f.db.url).await.unwrap();
        no_system_ddl(&t.pool().await).await;
    }
}

/// A unit that changes the schema; data steps (the staff role seed) are not.
fn is_ddl(u: &crate::migrate::v2::render::Unit) -> bool {
    u.kind != crate::migrate::v2::render::UnitKind::Data
}

/// The system ledger here took over its framework tables: rows, and no
/// DDL unit in any of them.
async fn no_system_ddl(pool: &Pool) {
    let rows = Ledger::system().rows(pool).await.unwrap();
    assert!(!rows.is_empty(), "no system rows");
    let ran: Vec<String> = rows
        .iter()
        .filter(|r| r.units().unwrap().iter().any(is_ddl))
        .map(|r| r.app.clone())
        .collect();
    assert!(ran.is_empty(), "system apps ran DDL: {ran:?}");
}

/// The 0.69.0 upgrade under tenancy in DB mode on `DB`: v1 registry and
/// tenant chains, adopt, then the fleet takes over every framework table
/// in the registry and in each tenant database with no DDL.
async fn upgrade_from_0_69_db_mode<DB: TenantDb>(
    registry_url: String,
    tenants: [String; 2],
    kind: crate::core::tenant::BackendKind,
) {
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    crate::migrate::v2::run::live_tests::v1_tenancy_project(&dir, false);
    crate::tenancy::migrate::migrate_registry(&pools, &dir)
        .await
        .unwrap();
    for (i, url) in tenants.iter().enumerate() {
        let slug = format!("u{i}");
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.clone();
            o.display_name = slug.clone();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    let v1 = crate::tenancy::migrate::migrate_tenants_dyn(&pools, &dir, &registry_url)
        .await
        .unwrap();
    assert!(v1.tenants.iter().all(|t| t.error.is_none()), "{v1:?}");
    crate::migrate::v2::adopt::adopt(&dir, crate::migrate::v2::run::backend_of(&registry)).unwrap();
    let rep = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    no_system_ddl(&registry).await;
    for url in &tenants {
        let c = Pool::connect(url).await.unwrap();
        no_system_ddl(&c).await;
        c.close().await;
    }
    registry.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn upgrade_from_0_69_db_mode_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "upr").await,
        Scratch::create(&admin, "upa").await,
        Scratch::create(&admin, "upb").await,
    );
    upgrade_from_0_69_db_mode::<sqlx::Postgres>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::Postgres,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn upgrade_from_0_69_db_mode_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("upgrade_from_0_69_db_mode_mysql").await else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "upr").await,
        Scratch::create(&admin, "upa").await,
        Scratch::create(&admin, "upb").await,
    );
    upgrade_from_0_69_db_mode::<sqlx::MySql>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn upgrade_from_0_69_db_mode_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
    upgrade_from_0_69_db_mode::<sqlx::Sqlite>(
        url("registry.db"),
        [url("a.db"), url("b.db")],
        crate::core::tenant::BackendKind::Sqlite,
    )
    .await;
}

/// A registry-scoped model the scope-split tests adopt and change.
#[allow(dead_code)]
#[derive(crate::Model, Debug)]
#[rustango(table = "rs_plan", scope = "registry")]
pub struct RsPlan {
    #[rustango(primary_key)]
    pub id: i64,
    pub seats: i32,
}

/// The models of the scope-split project: `rs_plan` (registry) and
/// `rs_invoice` (tenant).
fn rs_models() -> crate::migrate::snapshot::SchemaSnapshot {
    use crate::core::Model as _;
    let mut m: crate::migrate::snapshot::SchemaSnapshot = serde_json::from_value(json!({
        "tables": [{"name": "rs_invoice", "model": "RsInvoice", "fields": [
            {"name": "id", "column": "id", "ty": "i64", "nullable": false,
             "primary_key": true, "auto": true}]}]}))
    .unwrap();
    m.tables
        .push(crate::migrate::snapshot::TableSnapshot::from_schema(
            RsPlan::SCHEMA,
        ));
    m
}

/// A v1 tenancy folder: `rs_plan` in the registry chain, `rs_invoice` in
/// the tenant chain.
fn rs_v1_project(dir: &Path) {
    let m = rs_models();
    let (invoice, plan) = (&m.tables[0], &m.tables[1]);
    put(
        dir,
        "0001_plan",
        &json!({"name": "0001_plan", "created_at": "", "scope": "registry",
            "snapshot": {"tables": [plan]},
            "forward": [{"schema": {"CreateTable": "rs_plan"}}]}),
    );
    put(
        dir,
        "0002_invoice",
        &json!({"name": "0002_invoice", "created_at": "",
            "snapshot": {"tables": [invoice]},
            "forward": [{"schema": {"CreateTable": "rs_invoice"}}]}),
    );
}

/// Where the scope-split test's tenants keep their tables.
enum TenantsAt {
    #[cfg(feature = "postgres")]
    Schemas(Vec<String>),
    Databases(Vec<String>),
}

/// Each tenant's columns of `table`, empty where it has no such table.
async fn tenant_columns(registry: &Pool, at: &TenantsAt, table: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    match at {
        #[cfg(feature = "postgres")]
        TenantsAt::Schemas(schemas) => {
            for s in schemas {
                let rows: Vec<(String,)> = raw_query_pool(
                    &format!(
                        "SELECT column_name::text FROM information_schema.columns \
                         WHERE table_schema = '{s}' AND table_name = '{table}' \
                         ORDER BY ordinal_position"
                    ),
                    Vec::new(),
                    registry,
                )
                .await
                .unwrap();
                out.push(rows.into_iter().map(|r| r.0).collect());
            }
        }
        TenantsAt::Databases(urls) => {
            let _ = registry;
            for url in urls {
                let c = Pool::connect(url).await.unwrap();
                out.push(live_columns(&c, table).await);
                c.close().await;
            }
        }
    }
    out
}

async fn live_columns(pool: &Pool, table: &str) -> Vec<String> {
    crate::migrate::v2::catalog::read_table(pool, table)
        .await
        .unwrap()
        .map(|l| l.columns.into_iter().map(|c| c.name).collect())
        .unwrap_or_default()
}

/// After `adopt` of a v1 tenancy folder: `check` is clean, a registry
/// change goes to a registry file and alters only the registry, a tenant
/// change goes to a tenant file, and no tenant ever has the registry table.
async fn registry_models_stay_in_the_registry<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    tenants: &TenantsAt,
) {
    use crate::migrate::v2::{check, make};
    let registry = pools.registry_pool();
    let b = run::backend_of(&registry);
    crate::migrate::v2::adopt::adopt(dir, b).unwrap();
    let state_of = |id: &str| -> Value {
        serde_json::from_str::<Value>(
            &std::fs::read_to_string(dir.join(format!("{id}.json"))).unwrap(),
        )
        .unwrap()["state"]["tables"]
            .clone()
    };
    assert!(state_of("0003_adopt_registry").get("rs_plan").is_some());
    assert!(state_of("0003_adopt_tenant").get("rs_plan").is_none());
    let check = |m: crate::migrate::snapshot::SchemaSnapshot| async move {
        let models = check::Models {
            folders: vec![(dir.to_path_buf(), m)],
            tenancy: false,
        };
        check::check(dir, &[b], Some(&models), None)
            .await
            .unwrap()
            .into_iter()
            .filter(|f| f.severity == check::Severity::Error)
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
    };
    let mut m = rs_models();
    assert_eq!(check(m.clone()).await, Vec::<String>::new());
    let rep = run_fleet(pools, dir, registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let col = |name: &str| -> crate::migrate::snapshot::FieldSnapshot {
        serde_json::from_value(json!({"name": name, "column": name, "ty": "i32",
            "nullable": true, "primary_key": false}))
        .unwrap()
    };
    m.tables[1].fields.push(col("label"));
    m.tables[0].fields.push(col("note"));
    let opts = make::MakeOptions {
        backends: vec![b],
        name: Some("extra".into()),
        tenancy: true,
        ..make::MakeOptions::default()
    };
    let made = make::make(dir, dir, &m, &opts).unwrap().unwrap();
    assert_eq!(
        made.written,
        [dir.join("0004_extra.json"), dir.join("0005_extra.json")]
    );
    let file_of = |n: usize| -> Value {
        serde_json::from_str(&std::fs::read_to_string(&made.written[n]).unwrap()).unwrap()
    };
    let (reg, ten) = (file_of(0), file_of(1));
    assert_eq!(reg["target"], "registry", "{reg}");
    assert_eq!(ten["target"], "tenant", "{ten}");
    assert!(!ten.to_string().contains("rs_plan"), "{ten}");
    let rep = run_fleet(pools, dir, registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    assert_eq!(rep.registry, ["0004_extra"], "{rep:?}");
    assert!(
        rep.tenants.iter().all(|t| t.applied == ["0005_extra"]),
        "{rep:?}"
    );
    assert_eq!(
        live_columns(&registry, "rs_plan").await,
        ["id", "seats", "label"]
    );
    for cols in tenant_columns(&registry, tenants, "rs_plan").await {
        assert!(cols.is_empty(), "a tenant has rs_plan: {cols:?}");
    }
    for cols in tenant_columns(&registry, tenants, "rs_invoice").await {
        assert_eq!(cols, ["id", "note"]);
    }
    assert_eq!(check(m).await, Vec::<String>::new());
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn registry_models_stay_in_the_registry_schema_mode() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("rsplit").await else {
        return;
    };
    let dir = f.dir();
    rs_v1_project(&dir);
    let pools = f.pools();
    crate::tenancy::migrate::migrate_registry(&pools, &dir)
        .await
        .unwrap();
    for slug in ["t1", "t2"] {
        f.add_org(slug).await;
    }
    crate::tenancy::migrate::migrate_tenants_pg(&pools, &dir, &f.db.url)
        .await
        .unwrap();
    let at = TenantsAt::Schemas(vec!["s_t1".into(), "s_t2".into()]);
    registry_models_stay_in_the_registry(&pools, &f.db.url, &dir, &at).await;
}

/// [`registry_models_stay_in_the_registry`] with database-mode tenants.
async fn registry_models_stay_db_mode<DB: TenantDb>(
    registry_url: String,
    tenants: [String; 2],
    kind: crate::core::tenant::BackendKind,
) {
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    rs_v1_project(&dir);
    crate::tenancy::migrate::migrate_registry(&pools, &dir)
        .await
        .unwrap();
    for (i, url) in tenants.iter().enumerate() {
        let slug = format!("r{i}");
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.clone();
            o.display_name = slug.clone();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    let v1 = crate::tenancy::migrate::migrate_tenants_dyn(&pools, &dir, &registry_url)
        .await
        .unwrap();
    assert!(v1.tenants.iter().all(|t| t.error.is_none()), "{v1:?}");
    let at = TenantsAt::Databases(tenants.to_vec());
    registry_models_stay_in_the_registry(&pools, &registry_url, &dir, &at).await;
    registry.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn registry_models_stay_in_the_registry_db_mode_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "rsr").await,
        Scratch::create(&admin, "rsa").await,
        Scratch::create(&admin, "rsb").await,
    );
    registry_models_stay_db_mode::<sqlx::Postgres>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::Postgres,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn registry_models_stay_in_the_registry_db_mode_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("registry_models_stay_in_the_registry_db_mode_mysql").await
    else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "rsr").await,
        Scratch::create(&admin, "rsa").await,
        Scratch::create(&admin, "rsb").await,
    );
    registry_models_stay_db_mode::<sqlx::MySql>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn registry_models_stay_in_the_registry_db_mode_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
    registry_models_stay_db_mode::<sqlx::Sqlite>(
        url("registry.db"),
        [url("a.db"), url("b.db")],
        crate::core::tenant::BackendKind::Sqlite,
    )
    .await;
}

/// A v2 tenant's runtime pool keeps `public` off its path like the unit
/// connection does, even with an extension installed there later.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn v2_tenant_runtime_path_leaves_public_out() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("rtpath").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let reg = f.registry();
    raw_execute_pool("CREATE EXTENSION pg_trgm SCHEMA public", Vec::new(), &reg)
        .await
        .unwrap();
    let orgs = {
        use crate::core::Model as _;
        Org::SCHEMA.table
    };
    // The registry login, as with tenant roles off and in `ddl_pool`.
    let pools = f.pools().config(crate::tenancy::TenantPoolsConfig {
        schema_tenant_roles: false,
        ..crate::tenancy::TenantPoolsConfig::default()
    });
    let scoped: Pool = pools.scoped_pool(&f.org("t1").await).await.unwrap();
    let path: Vec<(String,)> =
        raw_query_pool("SELECT current_setting('search_path')", Vec::new(), &scoped)
            .await
            .unwrap();
    assert!(!path[0].0.contains("public"), "{}", path[0].0);
    let stray: Result<Vec<(i64,)>, _> =
        raw_query_pool(&format!("SELECT COUNT(*) FROM {orgs}"), Vec::new(), &scoped).await;
    assert!(stray.is_err(), "fell through to public: {stray:?}");
    assert_eq!(count(&scoped, "SELECT COUNT(*) FROM items").await, 0);
}

/// Squashed chains install fresh on a schema tenant: the `every_database`
/// checkpoint creates its extension in `extensions` before the tenant's
/// CITEXT table, and the tenant checkpoint runs its kept trigger SQL.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn squashed_chains_install_extensions_and_raw_sql_fresh() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("sqx").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    let dir = f.dir();
    let pg = |sql: &str| json!({"postgres": sql, "mysql": null, "sqlite": null});
    put(
        &dir,
        "0001_ext",
        &file(
            "0001_ext",
            &[],
            "every_database",
            json!([
        {"op": "create_extension", "v": 1, "name": "citext", "skipped_on": ["mysql", "sqlite"]}]),
        ),
    );
    put(
        &dir,
        "0002_marks",
        &file(
            "0002_marks",
            &["0001_ext"],
            "every_database",
            json!([
        {"op": "create_table", "v": 1, "table": {"name": "sqx_marks", "scope": "every_database",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        ),
    );
    put(
        &dir,
        "0003_items",
        &file(
            "0003_items",
            &[],
            "tenant",
            json!([
        {"op": "create_table", "v": 1, "table": {"name": "sqx_items", "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
            {"column": "name", "ty": "string", "nullable": true, "case_insensitive": true}]}},
        {"op": "create_table", "v": 1, "table": {"name": "sqx_log", "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false},
            {"column": "name", "ty": "string", "nullable": true}]}}]),
        ),
    );
    put(
        &dir,
        "0004_trg",
        &file(
            "0004_trg",
            &["0003_items"],
            "tenant",
            json!([
        {"op": "raw_sql", "v": 1, "id": "fn", "state": [],
         "up": pg("CREATE FUNCTION sqx_log_fn() RETURNS trigger LANGUAGE plpgsql SET search_path FROM CURRENT AS $$ \
                   BEGIN INSERT INTO sqx_log (name) VALUES (NEW.name); RETURN NEW; END $$")},
        {"op": "raw_sql", "v": 1, "id": "trg", "state": [],
         "up": pg("CREATE TRIGGER sqx_t AFTER INSERT ON sqx_items FOR EACH ROW \
                   EXECUTE FUNCTION sqx_log_fn()")}]),
        ),
    );
    let sq = crate::migrate::v2::squash::squash;
    sq(&dir, &dir, "project", "0001_ext", "0002_marks").unwrap();
    sq(&dir, &dir, "project", "0003_items", "0004_trg").unwrap();
    for id in ["0001_ext", "0002_marks", "0003_items", "0004_trg"] {
        std::fs::remove_file(dir.join(format!("{id}.json"))).unwrap();
    }
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let reg = f.registry();
    let home = "SELECT COUNT(*) FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
                WHERE e.extname = 'citext' AND n.nspname = 'extensions'";
    assert_eq!(count(&reg, home).await, 1);
    // Each tenant's function and trigger sit in its own schema, none in `public`.
    let objects = |schema: &str| {
        format!(
            "SELECT (SELECT COUNT(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
               WHERE p.proname = 'sqx_log_fn' AND n.nspname = '{schema}') \
             + (SELECT COUNT(*) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
               JOIN pg_namespace n ON n.oid = c.relnamespace \
               WHERE t.tgname = 'sqx_t' AND n.nspname = '{schema}')"
        )
    };
    assert_eq!(count(&reg, &objects("s_t1")).await, 2);
    assert_eq!(count(&reg, &objects("s_t2")).await, 2);
    assert_eq!(count(&reg, &objects("public")).await, 0);
    raw_execute_pool(
        "INSERT INTO s_t1.sqx_items (id, name) VALUES (1, 'Ab')",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    assert_eq!(count(&reg, "SELECT COUNT(*) FROM s_t1.sqx_log").await, 1);
    // A t2 row logs in t2 only.
    raw_execute_pool(
        "INSERT INTO s_t2.sqx_items (id, name) VALUES (1, 'Cd')",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    assert_eq!(count(&reg, "SELECT COUNT(*) FROM s_t2.sqx_log").await, 1);
    assert_eq!(count(&reg, "SELECT COUNT(*) FROM s_t1.sqx_log").await, 1);
}

/// A tenant file's `create_extension` under schema mode would install it in
/// the first tenant's schema: the fleet and provisioning refuse it before
/// any change, until it is installed in `extensions`; then both migrate.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_tenant_file_extension_is_refused_under_schema_mode() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("tenext").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    put(
        &f.dir(),
        "0001_ci",
        &file(
            "0001_ci",
            &[],
            "tenant",
            json!([
        {"op": "create_extension", "v": 1, "name": "citext", "skipped_on": ["mysql", "sqlite"]},
        {"op": "create_table", "v": 1, "table": {"name": "ci_items", "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
            {"column": "name", "ty": "string", "nullable": true, "case_insensitive": true}]}}]),
        ),
    );
    let reg = f.registry();
    let installed = "SELECT COUNT(*) FROM pg_extension WHERE extname = 'citext'";
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("a tenant file's extension");
    assert!(e.to_string().contains("every_database"), "{e}");
    let e = super::migrate_tenant(&f.pools(), &f.org("t1").await, &f.dir(), &f.db.url)
        .await
        .expect_err("provisioning");
    assert!(e.to_string().contains("every_database"), "{e}");
    assert_eq!(count(&reg, installed).await, 0);
    for s in ["s_t1", "s_t2"] {
        assert!(!exists_in(&reg, s, "ci_items").await, "{s}");
    }
    // Installed where tenant paths find it, the op is a no-op on each.
    for sql in [
        "CREATE SCHEMA IF NOT EXISTS extensions",
        "CREATE EXTENSION citext SCHEMA extensions",
    ] {
        raw_execute_pool(sql, Vec::new(), &reg).await.unwrap();
    }
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    for s in ["s_t1", "s_t2"] {
        assert!(exists_in(&reg, s, "ci_items").await, "{s}");
    }
    let home = "SELECT COUNT(*) FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
                WHERE e.extname = 'citext' AND n.nspname = 'extensions'";
    assert_eq!(count(&reg, home).await, 1);
}

/// The extension move (8.2): citext installed in `public` moves to
/// `extensions` and tenant compares stay case-insensitive; a needed
/// extension in a schema tenant paths leave out, or a missing one, refuses
/// before any tenant runs, naming the fix.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn extensions_move_to_their_own_schema() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("ext").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    let reg = f.registry();
    raw_execute_pool("CREATE EXTENSION citext", Vec::new(), &reg)
        .await
        .unwrap();
    let ext = |name: &str| json!([{"op": "create_extension", "v": 1, "name": name}]);
    put(
        &f.dir(),
        "0001_ext",
        &file("0001_ext", &[], "registry", ext("citext")),
    );
    let mut ci = items();
    ci.as_array_mut().unwrap().push(json!({"op": "data_sql", "v": 1, "id": "ci_v1",
        "tables": {"write": ["items"]},
        "up": {"any": "INSERT INTO {{t:items}} ({{c:id}}) SELECT 1 WHERE CAST('ABC' AS citext) = CAST('abc' AS citext)"},
        "down": {"any": "DELETE FROM {{t:items}}"}}));
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", ci),
    );
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let home = |name: &str| {
        format!(
            "SELECT COUNT(*) FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
             WHERE e.extname = '{name}' AND n.nspname = 'extensions'"
        )
    };
    assert_eq!(count(&reg, &home("citext")).await, 1);
    assert_eq!(count(&reg, "SELECT COUNT(*) FROM s_t1.items").await, 1);
    // Skipped: pg_trgm sits in a schema with a table of its own.
    for sql in [
        "CREATE SCHEMA junk",
        "CREATE TABLE junk.t (id INTEGER)",
        "CREATE EXTENSION pg_trgm SCHEMA junk",
    ] {
        raw_execute_pool(sql, Vec::new(), &reg).await.unwrap();
    }
    put(
        &f.dir(),
        "0002_trgm",
        &file("0002_trgm", &["0001_ext"], "registry", ext("pg_trgm")),
    );
    put(
        &f.dir(),
        "0002_other",
        &file("0002_other", &["0001_items"], "tenant", table_op("other")),
    );
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("skipped");
    assert!(
        e.to_string()
            .contains("ALTER EXTENSION pg_trgm SET SCHEMA extensions"),
        "{e}"
    );
    for s in ["s_t1", "s_t2"] {
        assert!(!exists_in(&reg, s, "other").await, "{s}");
    }
    // Missing.
    raw_execute_pool("DROP EXTENSION pg_trgm", Vec::new(), &reg)
        .await
        .unwrap();
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("missing");
    assert!(
        e.to_string()
            .contains("CREATE EXTENSION pg_trgm SCHEMA extensions"),
        "{e}"
    );
    for s in ["s_t1", "s_t2"] {
        assert!(!exists_in(&reg, s, "other").await, "{s}");
    }
    raw_execute_pool(
        "CREATE EXTENSION pg_trgm SCHEMA extensions",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    f.fleet(&FleetOptions::default()).await.unwrap();
    for s in ["s_t1", "s_t2"] {
        assert!(exists_in(&reg, s, "other").await, "{s}");
    }
}

/// MySQL DB mode with a separate migrator login (design item 18): the
/// tenant login's table-level ledger grants are revoked, SELECT on the
/// ledger kept.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_tenant_login_loses_table_level_ledger_writes() {
    mysql_revoke_case(false).await;
}

/// A tenant login with database-level writes refuses the fleet before any
/// change, naming the fix (design item 18).
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_tenant_login_with_database_writes_refuses() {
    mysql_revoke_case(true).await;
}

/// Database-wide writes through a wildcard database grant or a role count
/// as wide too; a table-level grant does not.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_wildcard_and_role_grants_are_wide() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("mysql_wildcard_and_role_grants_are_wide").await else {
        return;
    };
    let db = Scratch::create(&admin, "wg").await;
    let pid = std::process::id();
    let (card, role, roled, narrow) = (
        format!("wgc_{pid}"),
        format!("wgr_{pid}"),
        format!("wgu_{pid}"),
        format!("wgn_{pid}"),
    );
    let pattern = format!("{}%", db.name[..db.name.len() - 1].replace('_', "\\_"));
    let root = Pool::connect(&db.url).await.unwrap();
    // Unprepared: MySQL refuses `CREATE ROLE` over the prepared protocol.
    let raw = crate::sql::MySqlPool::connect(&db.url).await.unwrap();
    for sql in [
        format!("CREATE USER '{card}'@'%' IDENTIFIED BY 'pw'"),
        format!("CREATE USER '{roled}'@'%' IDENTIFIED BY 'pw'"),
        format!("CREATE USER '{narrow}'@'%' IDENTIFIED BY 'pw'"),
        format!("CREATE ROLE '{role}'"),
        format!("GRANT ALL ON `{pattern}`.* TO '{card}'@'%'"),
        format!("GRANT INSERT, DELETE ON `{}`.* TO '{role}'", db.name),
        format!("GRANT '{role}' TO '{roled}'@'%'"),
        "CREATE TABLE t (id INT PRIMARY KEY)".to_owned(),
        format!("GRANT INSERT ON `{}`.`t` TO '{narrow}'@'%'", db.name),
    ] {
        crate::testkit::sql::raw_sql(&sql)
            .execute(&raw)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let mut found = Vec::new();
    for login in [&card, &roled, &narrow] {
        let wide = crate::migrate::v2::ledger::wide_grants(&root, login).await;
        found.push((login.clone(), wide.map(|w| w.is_some())));
    }
    for who in [&card, &roled, &narrow] {
        let sql = format!("DROP USER IF EXISTS '{who}'@'%'");
        let _ = crate::testkit::sql::raw_sql(&sql).execute(&raw).await;
    }
    let _ = crate::testkit::sql::raw_sql(&format!("DROP ROLE IF EXISTS '{role}'"))
        .execute(&raw)
        .await;
    raw.close().await;
    root.close().await;
    drop(db);
    let want = [true, true, false];
    let wrong: Vec<String> = found
        .into_iter()
        .zip(want)
        .filter(|((_, got), wide)| got.as_ref().ok() != Some(wide))
        .map(|((login, got), _)| format!("{login}: {got:?}"))
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[cfg(feature = "mysql")]
async fn mysql_revoke_case(wide_case: bool) {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("mysql_revoke_case").await else {
        return;
    };
    let (r, mut a, mut b) = (
        Scratch::create(&admin, "rvr").await,
        Scratch::create(&admin, "rva").await,
        Scratch::create(&admin, "rvb").await,
    );
    let (narrow, wide) = (
        format!("rv5n_{}", std::process::id()),
        format!("rv5w_{}", std::process::id()),
    );
    let root = Pool::connect(&admin).await.unwrap();
    for sql in [
        format!("CREATE USER '{narrow}'@'%' IDENTIFIED BY 'pw'"),
        format!("CREATE USER '{wide}'@'%' IDENTIFIED BY 'pw'"),
        format!("GRANT ALL ON `{}`.* TO '{wide}'@'%'", b.name),
    ] {
        raw_execute_pool(&sql, Vec::new(), &root).await.unwrap();
    }
    a.roles.push(narrow.clone());
    b.roles.push(wide.clone());
    let (user, rest) = admin
        .strip_prefix("mysql://")
        .unwrap()
        .split_once('@')
        .unwrap();
    let (mig_user, mig_pw) = user.split_once(':').unwrap();
    let host = rest.split_once('/').unwrap().0;
    let tenant_url = |login: &str, db: &str| format!("mysql://{login}:pw@{host}/{db}");
    let raw = crate::sql::MySqlPool::connect(&r.url).await.unwrap();
    let registry: Pool = raw.clone().into();
    let pools = TenantPools::new(raw);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let fo = FleetOptions {
        migrator: Some(MigratorLogin {
            user: mig_user.to_owned(),
            password: mig_pw.to_owned(),
        }),
        ..FleetOptions::default()
    };
    run_fleet(&pools, &dir, &r.url, &fo).await.unwrap();
    let add = |slug: &str, url: String| {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = crate::core::tenant::BackendKind::MySql;
            o.database_url = Some(url);
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        let registry = registry.clone();
        async move { org.insert(&registry).await.unwrap() }
    };
    if wide_case {
        add("wide", tenant_url(&wide, &b.name)).await;
        put(
            &dir,
            "0001_items",
            &file("0001_items", &[], "tenant", items()),
        );
        let e = run_fleet(&pools, &dir, &r.url, &fo)
            .await
            .expect_err("refused");
        let msg = e.to_string();
        assert!(
            msg.contains("wide") && msg.contains("database-level") && msg.contains("table-level"),
            "{msg}"
        );
        assert!(crate::migrate::v2::catalog::read_table(
            &Pool::connect(&b.url).await.unwrap(),
            "items"
        )
        .await
        .unwrap()
        .is_none());
        registry.close().await;
        root.close().await;
        return;
    }
    add("narrow", tenant_url(&narrow, &a.name)).await;
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    // The narrow login alone: it migrates, then gets table-level ledger grants.
    let rep = run_fleet(&pools, &dir, &r.url, &fo).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    // A login with no grant of its own can use the tables the migrator made.
    let as_narrow = Pool::connect(&tenant_url(&narrow, &a.name)).await.unwrap();
    raw_execute_pool("INSERT INTO items (id) VALUES (7)", Vec::new(), &as_narrow)
        .await
        .expect("the tenant login writes its rows");
    as_narrow.close().await;
    let ledger = Ledger::default_names();
    for t in [ledger.table.as_str(), ledger.events.as_str()] {
        let sql = format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON `{}`.`{t}` TO '{narrow}'@'%'",
            a.name
        );
        raw_execute_pool(&sql, Vec::new(), &root).await.unwrap();
    }
    put(
        &dir,
        "0002_more",
        &file(
            "0002_more",
            &["0001_items"],
            "tenant",
            json!([{"op": "create_table", "v": 1,
            "table": {"name": "more", "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        ),
    );
    let rep = run_fleet(&pools, &dir, &r.url, &fo).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    // One run makes `draft` and renames it, so the login never had rights on
    // that name: `down` gives them.
    let draft = json!([{"op": "create_table", "v": 1,
        "table": {"name": "draft", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]);
    put(
        &dir,
        "0003_draft",
        &file("0003_draft", &["0002_more"], "tenant", draft),
    );
    put(
        &dir,
        "0004_final",
        &file(
            "0004_final",
            &["0003_draft"],
            "tenant",
            json!([{"op": "rename_table", "v": 1, "from": "draft", "to": "final"}]),
        ),
    );
    let rep = run_fleet(&pools, &dir, &r.url, &fo).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    std::env::set_var(MigratorLogin::ENV, format!("{mig_user}:{mig_pw}"));
    let down = ["dbmigrate", "down", "1", "--tenant", "narrow"];
    let (back, out) = tenancy_cli_out(&pools, &r.url, &dir, &down).await;
    std::env::remove_var(MigratorLogin::ENV);
    back.unwrap_or_else(|e| panic!("{e}: {out}"));
    let as_tenant = Pool::connect(&tenant_url(&narrow, &a.name)).await.unwrap();
    let read: Vec<(i64,)> = raw_query_pool(
        &format!("SELECT COUNT(*) FROM {}", ledger.table),
        Vec::new(),
        &as_tenant,
    )
    .await
    .unwrap();
    assert!(read[0].0 >= 2);
    // A table a later migration added too.
    raw_execute_pool("INSERT INTO more (id) VALUES (1)", Vec::new(), &as_tenant)
        .await
        .expect("rows in a later table");
    raw_execute_pool("INSERT INTO draft (id) VALUES (1)", Vec::new(), &as_tenant)
        .await
        .expect("rows in a table `down` renamed back");
    for sql in [
        format!("UPDATE {} SET pos = pos", ledger.table),
        format!("DELETE FROM {}", ledger.events),
    ] {
        let e = raw_execute_pool(&sql, Vec::new(), &as_tenant)
            .await
            .expect_err("revoked");
        assert!(e.to_string().contains("denied"), "{sql}: {e}");
    }
    as_tenant.close().await;
    registry.close().await;
    root.close().await;
}

/// Prune under tenancy (9.6): refused while a tenant ran part of what the
/// checkpoint replaces; allowed once it caught up with the old files.
/// `slugs` are orgs already on `pools`, the registry chain run.
#[cfg(any(feature = "postgres", feature = "sqlite"))]
async fn prune_waits_for_tenants<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    slugs: [&str; 2],
) {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    let registry = pools.registry_pool();
    let org = |slug: &str| {
        let registry = registry.clone();
        let slug = slug.to_owned();
        async move {
            Org::objects()
                .where_(Org::slug.eq(slug))
                .fetch(&registry)
                .await
                .unwrap()
                .remove(0)
        }
    };
    let table = |name: &str| {
        json!([{"op": "create_table", "v": 1, "table": {"name": name, "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}])
    };
    put(dir, "0001_a", &file("0001_a", &[], "tenant", table("pr_a")));
    run_fleet(pools, dir, registry_url, &FleetOptions::default())
        .await
        .unwrap();
    put(
        dir,
        "0002_b",
        &file("0002_b", &["0001_a"], "tenant", table("pr_b")),
    );
    put(
        dir,
        "0003_c",
        &file("0003_c", &["0002_b"], "tenant", table("pr_c")),
    );
    // The pre-squash files, for the tenant that catches up later.
    let old = tempfile::tempdir().unwrap();
    let old_dir = old.path().join("migrations");
    std::fs::create_dir_all(&old_dir).unwrap();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        std::fs::copy(&p, old_dir.join(p.file_name().unwrap())).unwrap();
    }
    let run_one = |slug: &str, d: PathBuf| {
        let o = org(slug);
        async move {
            let t = target(pools, &o.await, registry_url).await.unwrap();
            let opts = super::tenant_opts(&t);
            run::migrate(&t.pool().await, &d, &opts).await.unwrap();
        }
    };
    run_one(slugs[0], dir.to_path_buf()).await;
    crate::migrate::v2::squash::squash(dir, dir, "project", "0001_a", "0003_c").unwrap();
    let gate = prune_gate(pools, dir, dir, registry_url, "0003_squash")
        .await
        .unwrap();
    assert_eq!(
        gate,
        crate::migrate::v2::squash::PruneGate::Fleet {
            behind: vec![slugs[1].to_owned()]
        }
    );
    let e = crate::migrate::v2::squash::prune(dir, dir, "0003_squash", &gate).unwrap_err();
    assert!(e.msg.contains(slugs[1]), "{e}");
    run_one(slugs[1], old_dir).await;
    // An org row this build cannot read counts as behind.
    let reg = pools.registry_pool();
    let was: Vec<(String,)> = raw_query_pool(
        &format!(
            "SELECT storage_mode FROM rustango_orgs WHERE slug = '{}'",
            slugs[1]
        ),
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    let set = |v: &str| {
        format!(
            "UPDATE rustango_orgs SET storage_mode = '{v}' WHERE slug = '{}'",
            slugs[1]
        )
    };
    raw_execute_pool(&set("bogus"), Vec::new(), &reg)
        .await
        .unwrap();
    let gate = prune_gate(pools, dir, dir, registry_url, "0003_squash")
        .await
        .unwrap();
    let crate::migrate::v2::squash::PruneGate::Fleet { behind } = &gate else {
        panic!("{gate:?}");
    };
    assert!(
        behind.iter().any(|b| b.ends_with("(unreadable)")),
        "{gate:?}"
    );
    raw_execute_pool(&set(&was[0].0), Vec::new(), &reg)
        .await
        .unwrap();
    let gate = prune_gate(pools, dir, dir, registry_url, "0003_squash")
        .await
        .unwrap();
    let removed = crate::migrate::v2::squash::prune(dir, dir, "0003_squash", &gate).unwrap();
    assert_eq!(removed.len(), 3);
    run_fleet(pools, dir, registry_url, &FleetOptions::default())
        .await
        .unwrap();
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn prune_waits_for_a_behind_schema_tenant() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("prune").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    prune_waits_for_tenants(&f.pools(), &f.db.url, &f.dir(), ["t1", "t2"]).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn prune_waits_for_a_behind_database_tenant() {
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let raw = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let pools = TenantPools::new(raw.clone());
    let dir = tmp.path().join("project").join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    for slug in ["d0", "d1"] {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
            o.database_url = Some(url(&format!("{slug}.db")));
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&Pool::from(raw.clone())).await.unwrap();
    }
    prune_waits_for_tenants(&pools, &registry_url, &dir, ["d0", "d1"]).await;
}

/// An `every_database` file: a table and, on PG, an extension.
fn marks() -> Value {
    json!([
        {"op": "create_extension", "v": 1, "name": "citext", "skipped_on": ["mysql", "sqlite"]},
        {"op": "create_table", "v": 1, "table": {"name": "marks", "scope": "every_database",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}])
}

async fn ledger_ids(pool: &Pool) -> Vec<String> {
    Ledger::default_names()
        .rows(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect()
}

/// `every_database` (design item 20) in DB mode on `DB`: once on the
/// registry and once on each tenant database, before the tenant chain,
/// with each database's ledger recording it; PG tenants get the extension.
async fn every_database_runs_on_each_database<DB: TenantDb>(
    registry_url: String,
    tenants: [String; 2],
    kind: crate::core::tenant::BackendKind,
) {
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    for (i, url) in tenants.iter().enumerate() {
        let slug = format!("e{i}");
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.clone();
            o.display_name = slug.clone();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    put(
        &dir,
        "0001_marks",
        &file("0001_marks", &[], "every_database", marks()),
    );
    put(
        &dir,
        "0002_items",
        &file("0002_items", &[], "tenant", items()),
    );
    let rep = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    assert_eq!(rep.registry, ["0001_marks"], "{rep:?}");
    assert!(
        rep.tenants
            .iter()
            .all(|t| t.applied == ["0001_marks", "0002_items"]),
        "{rep:?}"
    );
    assert_eq!(ledger_ids(&registry).await, ["0001_marks"]);
    let pg = kind == crate::core::tenant::BackendKind::Postgres;
    for url in &tenants {
        let c = Pool::connect(url).await.unwrap();
        assert!(crate::migrate::v2::catalog::read_table(&c, "marks")
            .await
            .unwrap()
            .is_some());
        assert_eq!(ledger_ids(&c).await, ["0001_marks", "0002_items"]);
        if pg {
            let n = count(
                &c,
                "SELECT COUNT(*) FROM pg_extension WHERE extname = 'citext'",
            )
            .await;
            assert_eq!(n, 1, "the tenant database got the extension");
        }
        c.close().await;
    }
    // A second fleet run changes nothing.
    let again = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert!(again.registry.is_empty() && again.tenants.iter().all(|t| t.applied.is_empty()));
    registry.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn every_database_runs_on_each_database_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "edr").await,
        Scratch::create(&admin, "eda").await,
        Scratch::create(&admin, "edb").await,
    );
    every_database_runs_on_each_database::<sqlx::Postgres>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::Postgres,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn every_database_runs_on_each_database_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("every_database_runs_on_each_database_mysql").await else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "edr").await,
        Scratch::create(&admin, "eda").await,
        Scratch::create(&admin, "edb").await,
    );
    every_database_runs_on_each_database::<sqlx::MySql>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn every_database_runs_on_each_database_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
    every_database_runs_on_each_database::<sqlx::Sqlite>(
        url("registry.db"),
        [url("a.db"), url("b.db")],
        crate::core::tenant::BackendKind::Sqlite,
    )
    .await;
}

/// Schema mode: tenants share the registry database, so an `every_database`
/// file runs once there, its extension in `extensions`, and never in a
/// tenant schema or a tenant ledger.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn every_database_runs_once_for_schema_tenants() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("edschema").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    put(
        &f.dir(),
        "0001_marks",
        &file("0001_marks", &[], "every_database", marks()),
    );
    put(
        &f.dir(),
        "0002_items",
        &file("0002_items", &[], "tenant", items()),
    );
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    assert_eq!(rep.registry, ["0001_marks"], "{rep:?}");
    assert!(
        rep.tenants.iter().all(|t| t.applied == ["0002_items"]),
        "{rep:?}"
    );
    let reg = f.registry();
    assert!(exists_in(&reg, "public", "marks").await);
    for s in ["s_t1", "s_t2"] {
        assert!(!exists_in(&reg, s, "marks").await, "{s}");
    }
    let home = "SELECT COUNT(*) FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
                WHERE e.extname = 'citext' AND n.nspname = 'extensions'";
    assert_eq!(count(&reg, home).await, 1);
}

/// Counts `sqlx::query` events process-wide (each test runs in its own process).
#[cfg(feature = "postgres")]
static QUERIES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(feature = "postgres")]
struct QueryCounter;

#[cfg(feature = "postgres")]
impl tracing::Subscriber for QueryCounter {
    fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
        m.target().starts_with("sqlx::query")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        if e.metadata().target().starts_with("sqlx::query") {
            QUERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The highest `count_sql` (a connection count) on `admin` while `work` ran.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn peak_connections<F: std::future::Future>(
    admin: &str,
    count_sql: &str,
    work: F,
) -> (F::Output, i64) {
    let watch = Pool::connect(admin).await.unwrap();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let poll = {
        let (watch, done, sql) = (watch.clone(), done.clone(), count_sql.to_owned());
        tokio::spawn(async move {
            let mut peak = 0;
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                peak = peak.max(count(&watch, &sql).await);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            peak
        })
    };
    let out = work.await;
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let peak = poll.await.unwrap();
    watch.close().await;
    (out, peak)
}

/// Open connections follow `--parallel`, not the number of tenants.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn fleet_connections_follow_parallel_not_tenants() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let db = Scratch::create(&admin, "conns").await;
    let pg = crate::sql::PgPoolOptions::new()
        .max_connections(2)
        .connect(&db.url)
        .await
        .unwrap();
    let f = PgFleet {
        db,
        pg,
        root: tempfile::tempdir().unwrap(),
    };
    let slugs: Vec<String> = (0..16).map(|i| format!("t{i:02}")).collect();
    let refs: Vec<&str> = slugs.iter().map(String::as_str).collect();
    f.with_orgs(&refs).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let sql = format!(
        "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = '{}'",
        f.db.name
    );
    let (rep, peak) = peak_connections(&admin, &sql, f.fleet(&FleetOptions::default())).await;
    let rep = rep.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    assert!(
        peak <= 8,
        "{peak} connections open for 16 tenants one by one"
    );
}

/// A fleet run with nothing to do costs a handful of statements per tenant.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_no_op_fleet_is_cheap_per_tenant() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("noop").await else {
        return;
    };
    let _ = tracing::subscriber::set_global_default(QueryCounter);
    let slugs: Vec<String> = (0..8).map(|i| format!("t{i}")).collect();
    let refs: Vec<&str> = slugs.iter().map(String::as_str).collect();
    f.with_orgs(&refs).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    // The registry's own cost, with no tenant, is not the tenants'.
    let run = |n: usize| {
        let f = &f;
        async move {
            let before = QUERIES.load(std::sync::atomic::Ordering::SeqCst);
            let rep = f.fleet(&FleetOptions::default()).await.unwrap();
            assert_eq!(rep.tenants.len(), n);
            assert!(rep.tenants.iter().all(|t| t.applied.is_empty()), "{rep:?}");
            QUERIES.load(std::sync::atomic::Ordering::SeqCst) - before
        }
    };
    let all = run(8).await;
    assert!(all > 0, "the counter saw no statement");
    raw_execute_pool(
        "UPDATE rustango_orgs SET active = FALSE WHERE slug <> 't0'",
        Vec::new(),
        &f.registry(),
    )
    .await
    .unwrap();
    let fo = FleetOptions {
        active_only: true,
        ..FleetOptions::default()
    };
    let before = QUERIES.load(std::sync::atomic::Ordering::SeqCst);
    f.fleet(&fo).await.unwrap();
    let one = QUERIES.load(std::sync::atomic::Ordering::SeqCst) - before;
    let per_tenant = (all - one) / 7;
    eprintln!("no-op fleet: {all} statements for 8 tenants, {one} for 1, {per_tenant} per tenant");
    assert!(
        per_tenant <= 12,
        "{per_tenant} statements per up-to-date tenant"
    );
}

/// PG database mode with a separate migrator follows the schema-mode model:
/// objects the tenant login made move to the migrator, the login keeps rows
/// (also in tables the migrator makes later), the ledger REVOKE holds, and
/// the login can create nothing the migrator would run.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_database_tenant_under_a_migrator_keeps_rows_only() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, mut a) = (
        Scratch::create(&admin, "pmr").await,
        Scratch::create(&admin, "pma").await,
    );
    let login = format!("rv5t_{}", std::process::id());
    a.roles.push(login.clone());
    let root = Pool::connect(&a.url).await.unwrap();
    for sql in [
        format!("CREATE ROLE {login} LOGIN PASSWORD 'pw'"),
        format!("REVOKE ALL ON DATABASE {} FROM PUBLIC", a.name),
        format!("GRANT ALL PRIVILEGES ON DATABASE {} TO {login}", a.name),
        format!("GRANT ALL ON SCHEMA public TO {login}"),
    ] {
        raw_execute_pool(&sql, Vec::new(), &root).await.unwrap();
    }
    let (scheme_user, rest) = admin.split_once('@').unwrap();
    let user = scheme_user
        .strip_prefix("postgres://")
        .or_else(|| scheme_user.strip_prefix("postgresql://"))
        .unwrap();
    let (mig_user, mig_pw) = user.split_once(':').unwrap();
    let host = rest.split_once('/').unwrap().0;
    let tenant_url = format!("postgres://{login}:pw@{host}/{}", a.name);
    let raw = crate::sql::PgPool::connect(&r.url).await.unwrap();
    let registry: Pool = raw.clone().into();
    let pools = TenantPools::new(raw);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &r.url, &FleetOptions::default())
        .await
        .unwrap();
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "pm".into();
        o.display_name = "pm".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = crate::core::tenant::BackendKind::Postgres;
        o.database_url = Some(tenant_url.clone());
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&registry).await.unwrap();
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    // Before the migrator is configured: the tenant login owns what it made.
    let rep = run_fleet(&pools, &dir, &r.url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let owner = |t: &str| {
        format!("SELECT COUNT(*) FROM pg_tables WHERE tablename = '{t}' AND tableowner = '{login}'")
    };
    assert_eq!(count(&root, &owner("items")).await, 1);
    let fo = FleetOptions {
        migrator: Some(MigratorLogin {
            user: mig_user.to_owned(),
            password: mig_pw.to_owned(),
        }),
        ..FleetOptions::default()
    };
    put(
        &dir,
        "0002_more",
        &file(
            "0002_more",
            &["0001_items"],
            "tenant",
            json!([{"op": "create_table", "v": 1,
            "table": {"name": "more", "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        ),
    );
    let rep = run_fleet(&pools, &dir, &r.url, &fo).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let ledger = Ledger::default_names();
    for t in ["items", "more", ledger.table.as_str()] {
        assert_eq!(count(&root, &owner(t)).await, 0, "{t} still tenant-owned");
    }
    let as_tenant = Pool::connect(&tenant_url).await.unwrap();
    for sql in [
        "INSERT INTO items (id, code) VALUES (1, 'a')",
        "INSERT INTO more (id) VALUES (1)",
    ] {
        raw_execute_pool(sql, Vec::new(), &as_tenant).await.unwrap();
    }
    assert!(
        count(
            &as_tenant,
            &format!("SELECT COUNT(*) FROM {}", ledger.table)
        )
        .await
            >= 2
    );
    for sql in [
        format!("UPDATE {} SET pos = pos", ledger.table),
        "CREATE TABLE planted (id int)".to_owned(),
        "CREATE SCHEMA planted".to_owned(),
        "CREATE FUNCTION public.f() RETURNS int LANGUAGE sql AS 'SELECT 1'".to_owned(),
    ] {
        let e = raw_execute_pool(&sql, Vec::new(), &as_tenant)
            .await
            .expect_err("refused");
        assert!(e.to_string().contains("permission denied"), "{sql}: {e}");
    }
    as_tenant.close().await;
    root.close().await;
    registry.close().await;
}

/// Provisioning on an engine v2 project runs the new tenant's v2 chain,
/// in schema mode and in database mode.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn provisioning_runs_the_v2_chain_in_schema_mode() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("prov").await else {
        return;
    };
    f.with_orgs(&[]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.add_org("p1").await;
    crate::tenancy::migrate_one_tenant(&f.pools(), &f.org("p1").await, &f.dir(), &f.db.url, None)
        .await
        .unwrap();
    assert!(exists_in(&f.registry(), "s_p1", "items").await);
    // A second call finds it current.
    crate::tenancy::migrate_one_tenant(&f.pools(), &f.org("p1").await, &f.dir(), &f.db.url, None)
        .await
        .unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn provisioning_runs_the_v2_chain_in_database_mode() {
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let raw = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let registry: Pool = raw.clone().into();
    let pools = TenantPools::new(raw);
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "p1".into();
        o.display_name = "p1".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
        o.database_url = Some(url("p1.db"));
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&registry).await.unwrap();
    let applied = crate::tenancy::migrate_one_tenant(&pools, &org, &dir, &registry_url, None)
        .await
        .unwrap();
    // The caller (create-tenant) counts and lists what ran.
    let names: Vec<_> = applied.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["0001_items"]);
    let t = Pool::connect(&url("p1.db")).await.unwrap();
    assert!(crate::migrate::v2::catalog::read_table(&t, "items")
        .await
        .unwrap()
        .is_some());
    t.close().await;
    registry.close().await;
}

/// A schema tenant named as the engine's `extensions` schema is refused
/// before the extension move, and provisioning refuses the name.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_tenant_schema_named_extensions_is_refused() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("extname").await else {
        return;
    };
    f.with_orgs(&[]).await;
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "x1".into();
        o.display_name = "x1".into();
        o.storage_mode = StorageMode::Schema;
        o.backend_kind = crate::core::tenant::BackendKind::Postgres;
        o.database_url = None;
        o.schema_name = Some("extensions".into());
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&f.registry()).await.unwrap();
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("refused");
    assert!(e.to_string().contains("migration engine owns"), "{e}");
    assert!(crate::tenancy::provision::validate_schema_name("extensions").is_err());
}

/// `requires: tenants:<id>` cannot hold while a tenant is unreachable: the
/// registry file waits and the refusal names the tenant.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn requires_tenants_waits_for_an_unreachable_tenant() {
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let raw = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let registry: Pool = raw.clone().into();
    let pools = TenantPools::new(raw);
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    for (slug, db) in [
        ("t1", url("t1.db")),
        ("t2", "sqlite:/nonexistent/dir/t2.db?mode=ro".to_owned()),
    ] {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
            o.database_url = Some(db.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let rep = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert!(
        rep.tenants
            .iter()
            .any(|t| t.slug == "t2" && t.error_class.as_deref() == Some("unreachable")),
        "{rep:?}"
    );
    let marks = json!([{"op": "create_table", "v": 1, "table": {"name": "reg_marks",
        "scope": "registry",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]);
    let mut reg_file = file("0002_reg", &[], "registry", marks);
    reg_file["requires"] = json!(["tenants:0001_items"]);
    put(&dir, "0002_reg", &reg_file);
    let e = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .expect_err("t2 was never read");
    assert!(e.to_string().contains("t2 (unreachable)"), "{e}");
    registry.close().await;
}

/// `manage <args>` from the tenancy CLI; its output.
async fn tenancy_cli<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: &[&str],
) -> Result<String, TenancyError> {
    let mut out = Vec::new();
    let args = args.iter().map(|a| (*a).to_owned());
    crate::tenancy::manage::run_with_writer(pools, registry_url, dir, args, &mut out).await?;
    Ok(String::from_utf8(out).unwrap())
}

async fn has_table(pool: &Pool, table: &str) -> bool {
    crate::migrate::v2::catalog::read_table(pool, table)
        .await
        .unwrap()
        .is_some()
}

/// `dbmigrate` from the tenancy CLI works per database (QA B2/B3): `apply`
/// puts tenant tables in each tenant and never in the registry; `status`
/// and `check --drift` see every database; `down` needs a target and rolls
/// tenants back before the registry; `--plan` writes nothing. `tenants`
/// are `(slug, pool on that tenant)`, the registry chain already applied.
async fn dbmigrate_routes_through_the_fleet<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    tenants: &[(&str, Pool)],
) {
    let cli = |args: &'static [&'static str]| tenancy_cli(pools, registry_url, dir, args);
    let registry = pools.registry_pool();
    put(
        dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let flags = json!([{"op": "create_table", "v": 1, "table": {"name": "flags",
        "scope": "registry", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]);
    put(
        dir,
        "0002_flags",
        &file("0002_flags", &[], "registry", flags),
    );
    let e = cli(&["dbmigrate", "down"]).await.expect_err("no target");
    assert!(
        e.to_string()
            .contains("--registry, --tenant <slug> or --all-tenants"),
        "{e}"
    );
    let e = cli(&["dbmigrate", "apply", "--bogus"])
        .await
        .expect_err("typo");
    assert!(e.to_string().contains("--bogus"), "{e}");
    // A plan of every database, nothing written.
    let plan = cli(&["dbmigrate", "apply", "--plan"]).await.unwrap();
    for (slug, _) in tenants {
        assert!(plan.contains(&format!("-- tenant {slug}")), "{plan}");
    }
    assert!(plan.contains("-- registry"), "{plan}");
    assert!(!has_table(&registry, "flags").await);
    for (_, t) in tenants {
        assert!(!has_table(t, "items").await);
    }
    let out = cli(&["dbmigrate", "apply"]).await.unwrap();
    assert!(out.contains("registry: applied 1 migration(s)"), "{out}");
    assert!(has_table(&registry, "flags").await);
    assert!(
        !has_table(&registry, "items").await,
        "a tenant table in the registry"
    );
    for (slug, t) in tenants {
        assert!(has_table(t, "items").await, "{slug}");
        assert!(!has_table(t, "flags").await, "{slug}: a registry table");
    }
    let status = cli(&["dbmigrate", "status"]).await.unwrap();
    assert!(
        status.contains("registry:\n  [X] project:0002_flags"),
        "{status}"
    );
    for (slug, _) in tenants {
        assert!(
            status.contains(&format!("tenant {slug}:\n  [X] project:0001_items")),
            "{status}"
        );
    }
    let drift = cli(&["dbmigrate", "check", "--drift"]).await.unwrap();
    assert!(drift.contains("registry: No drift."), "{drift}");
    let (first, rest) = tenants.split_first().unwrap();
    // `--plan` lists the rollback and runs none of it.
    let plan = tenancy_cli(
        pools,
        registry_url,
        dir,
        &["dbmigrate", "down", "--tenant", first.0, "--plan"],
    )
    .await
    .unwrap();
    assert!(plan.contains("DROP TABLE"), "{plan}");
    assert!(has_table(&first.1, "items").await);
    let out = tenancy_cli(
        pools,
        registry_url,
        dir,
        &["dbmigrate", "down", "--tenant", first.0],
    )
    .await
    .unwrap();
    assert!(out.contains("Rolled back 0001_items"), "{out}");
    assert!(!has_table(&first.1, "items").await);
    for (slug, t) in rest {
        assert!(has_table(t, "items").await, "{slug} kept its table");
    }
    assert!(has_table(&registry, "flags").await);
    let out = cli(&["dbmigrate", "down", "--all-tenants", "--registry"])
        .await
        .unwrap();
    let reg_at = out.find("registry: Rolled back 0002_flags").expect(&out);
    for (slug, t) in rest {
        let at = out
            .find(&format!("tenant {slug}: Rolled back 0001_items"))
            .expect(&out);
        assert!(at < reg_at, "tenants roll back before the registry: {out}");
        assert!(!has_table(t, "items").await);
    }
    assert!(!has_table(&registry, "flags").await);
    // A plan lists a tenant that would stop the run and still plans the rest.
    let drop = json!([{"op": "drop_index", "v": 1, "table": "items", "name": "items_code_key",
        "was": {"name": "items_code_key", "columns": ["code"], "unique": true}}]);
    let mut contract = file("0003_drop_key", &["0001_items"], "tenant", drop);
    contract["phase"] = json!("contract");
    put(dir, "0003_drop_key", &contract);
    cli(&["dbmigrate", "apply"]).await.unwrap();
    raw_execute_pool(
        "INSERT INTO items (id, code) VALUES (1, 'dup'), (2, 'dup')",
        Vec::new(),
        &first.1,
    )
    .await
    .unwrap();
    let mut out = Vec::new();
    let args = ["dbmigrate", "down", "1", "--all-tenants", "--plan"].map(str::to_owned);
    let e = crate::tenancy::manage::run_with_writer(pools, registry_url, dir, args, &mut out)
        .await
        .expect_err("a blocked tenant");
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains(&format!("tenant {}: refused:", first.0)),
        "{out}"
    );
    assert!(!out.contains("were not rolled back"), "{out}");
    for (slug, _) in rest {
        assert!(
            out.contains(&format!("tenant {slug}")),
            "{slug} planned: {out}"
        );
    }
    let e = e.to_string();
    assert!(e.contains(&format!("stop at tenant(s) {}", first.0)), "{e}");
    assert!(e.contains("nothing ran"), "{e}");
    assert!(has_table(&first.1, "items").await);
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn dbmigrate_routes_through_the_fleet_in_schema_mode() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("cli").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    let pools = f.pools();
    let mut tenants = Vec::new();
    for slug in ["t1", "t2"] {
        let t = target(&pools, &f.org(slug).await, &f.db.url).await.unwrap();
        tenants.push((slug, t.pool().await));
    }
    dbmigrate_routes_through_the_fleet(&pools, &f.db.url, &f.dir(), &tenants).await;
    let reg = f.registry();
    assert!(!exists_in(&reg, "public", "items").await);
}

/// The DB-mode set-up of [`dbmigrate_routes_through_the_fleet`].
async fn dbmigrate_routes_in_db_mode<DB: TenantDb>(
    registry_url: String,
    urls: [String; 2],
    kind: crate::core::tenant::BackendKind,
) {
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    let mut tenants = Vec::new();
    for (slug, url) in ["d0", "d1"].into_iter().zip(&urls) {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
        tenants.push((slug, Pool::connect(url).await.unwrap()));
    }
    dbmigrate_routes_through_the_fleet(&pools, &registry_url, &dir, &tenants).await;
    for (_, c) in tenants {
        c.close().await;
    }
    registry.close().await;
}

/// A debug-build fleet run needs about 1.25 MiB of stack: run it on 1.5 MiB,
/// so a future that grows back toward a test thread's 2 MiB fails here.
fn on_main_stack<F, Fut>(body: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()>,
{
    let run = move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(body());
    };
    let thread = std::thread::Builder::new()
        .stack_size(3 * 512 * 1024)
        .spawn(run)
        .unwrap();
    if let Err(panic) = thread.join() {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(feature = "postgres")]
#[test]
fn dbmigrate_routes_through_the_fleet_in_db_mode_postgres() {
    on_main_stack(|| async {
        let _g = serial().lock().await;
        let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
            return;
        };
        let (r, a, b) = (
            Scratch::create(&admin, "clr").await,
            Scratch::create(&admin, "cla").await,
            Scratch::create(&admin, "clb").await,
        );
        dbmigrate_routes_in_db_mode::<sqlx::Postgres>(
            r.url.clone(),
            [a.url.clone(), b.url.clone()],
            crate::core::tenant::BackendKind::Postgres,
        )
        .await;
    });
}

#[cfg(feature = "mysql")]
#[test]
fn dbmigrate_routes_through_the_fleet_in_db_mode_mysql() {
    on_main_stack(|| async {
        let _g = serial().lock().await;
        let Some(admin) =
            engine_mysql_url("dbmigrate_routes_through_the_fleet_in_db_mode_mysql").await
        else {
            return;
        };
        let (r, a, b) = (
            Scratch::create(&admin, "clr").await,
            Scratch::create(&admin, "cla").await,
            Scratch::create(&admin, "clb").await,
        );
        dbmigrate_routes_in_db_mode::<sqlx::MySql>(
            r.url.clone(),
            [a.url.clone(), b.url.clone()],
            crate::core::tenant::BackendKind::MySql,
        )
        .await;
    });
}

#[cfg(feature = "sqlite")]
#[test]
fn dbmigrate_routes_through_the_fleet_in_db_mode_sqlite() {
    on_main_stack(|| async {
        let _g = serial().lock().await;
        let dir = tempfile::tempdir().unwrap();
        let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
        dbmigrate_routes_in_db_mode::<sqlx::Sqlite>(
            url("registry.db"),
            [url("a.db"), url("b.db")],
            crate::core::tenant::BackendKind::Sqlite,
        )
        .await;
    });
}

/// `dbmigrate --help` from the tenancy CLI dials no registry.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn dbmigrate_help_needs_no_registry() {
    let unreachable = crate::sql::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect_lazy("postgres://u:p@127.0.0.1:1/none")
        .unwrap();
    let pools = TenantPools::new(unreachable);
    let dir = tempfile::tempdir().unwrap();
    let out = tenancy_cli(
        &pools,
        "postgres://u:p@127.0.0.1:1/none",
        dir.path(),
        &["dbmigrate", "--help"],
    )
    .await
    .unwrap();
    assert!(out.contains("down [<n> | --to <id>]"), "{out}");
}

/// `dbmigrate apply --plan` under tenancy writes nothing: a tenant whose
/// schema does not exist yet is reported, not created; `status` neither.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_tenancy_plan_writes_nothing() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("plan").await else {
        return;
    };
    // The fleet ran before the org: its schema is not made yet.
    f.with_orgs(&["t1"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let pools = f.pools();
    let schema_made = || async {
        count(
            &f.registry(),
            "SELECT COUNT(*) FROM pg_namespace WHERE nspname = 's_t1'",
        )
        .await
            > 0
    };
    assert!(!schema_made().await);
    let plan = tenancy_cli(
        &pools,
        &f.db.url,
        &f.dir(),
        &["dbmigrate", "apply", "--plan"],
    )
    .await
    .unwrap();
    assert!(
        plan.contains("-- tenant t1\nschema missing, would create"),
        "{plan}"
    );
    assert!(!schema_made().await, "the plan created the schema");
    let status = tenancy_cli(&pools, &f.db.url, &f.dir(), &["dbmigrate", "status"])
        .await
        .unwrap();
    assert!(status.contains("tenant t1:\n  schema missing"), "{status}");
    assert!(!schema_made().await, "status created the schema");
    tenancy_cli(&pools, &f.db.url, &f.dir(), &["dbmigrate", "apply"])
        .await
        .unwrap();
    assert!(exists_in(&f.registry(), "s_t1", "items").await);
}

/// A tenant file whose one data unit sleeps `secs` on PG.
#[cfg(feature = "postgres")]
fn slow_file(id: &str, parent: &str, secs: f64) -> Value {
    let up = format!(
        "INSERT INTO {{{{t:items}}}} ({{{{c:id}}}}, {{{{c:code}}}}) \
         SELECT 77, 'slow' FROM (SELECT pg_sleep({secs})) s"
    );
    let ops = json!([{"op": "data_sql", "v": 1, "id": format!("{id}_v1"),
        "tables": {"write": ["items"]},
        "up": {"any": up},
        "down": {"any": "DELETE FROM {{t:items}} WHERE {{c:id}} = 77"}}]);
    file(id, &[parent], "tenant", ops)
}

/// Polls until `slug`'s registry cache row says `running`; `false` after 10 s.
#[cfg(feature = "postgres")]
async fn wait_running(reg: &Pool, slug: &str) -> bool {
    for _ in 0..500 {
        let rows = cache_all(reg).await.unwrap_or_default();
        if rows.iter().any(|r| r.0 == slug && r.1 == "running") {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// A shutdown during a fleet run: the tenant in flight finishes its unit and
/// runs no other, later tenants do not start, the record says `stopped`,
/// and the next run resumes (6.11).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_shutdown_stops_the_fleet_after_the_unit_in_flight() {
    use crate::migrate::v2::ledger::fleet_runs;
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("sigterm").await else {
        return;
    };
    f.with_orgs(&["t1", "t2", "t3"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    put(
        &f.dir(),
        "0002_slow",
        &slow_file("0002_slow", "0001_items", 1.5),
    );
    put(
        &f.dir(),
        "0003_more",
        &file("0003_more", &["0002_slow"], "tenant", table_op("more")),
    );
    let reg = f.registry();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signal = {
        let (reg, stop) = (reg.clone(), stop.clone());
        // t1's own ledger row: its unit is in flight (the cache says
        // `running` before t1 takes its lock, and a stop then runs nothing).
        let row = format!(
            "SELECT COUNT(*) FROM s_t1.{} WHERE id = '0002_slow' AND state = 'running'",
            Ledger::default_names().table
        );
        tokio::spawn(async move {
            assert!(wait_running(&reg, "t1").await, "t1 never ran");
            for _ in 0..500 {
                let n: Vec<(i64,)> = raw_query_pool(&row, Vec::new(), &reg)
                    .await
                    .unwrap_or_default();
                if n.first().is_some_and(|r| r.0 > 0) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    };
    let rep = f
        .fleet(&FleetOptions {
            stop: Some(stop),
            ..FleetOptions::default()
        })
        .await
        .unwrap();
    signal.await.unwrap();
    assert!(rep.shutdown && rep.stop_error().is_some(), "{rep:?}");
    let slow = |s: &str| format!("SELECT COUNT(*) FROM {s}.items WHERE id = 77");
    assert_eq!(
        count(&reg, &slow("s_t1")).await,
        1,
        "the unit in flight ends"
    );
    assert!(
        !exists_in(&reg, "s_t1", "more").await,
        "a unit after the stop"
    );
    for s in ["s_t2", "s_t3"] {
        assert_eq!(count(&reg, &slow(s)).await, 0, "{s} started");
    }
    assert_eq!(rep.skipped, ["t2", "t3"]);
    let runs = fleet_runs(&reg).await.unwrap();
    assert_eq!(runs.last().unwrap().2, "stopped", "{runs:?}");
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    for s in ["s_t1", "s_t2", "s_t3"] {
        assert!(exists_in(&reg, s, "more").await, "{s} did not resume");
    }
}

/// Boot with the shutdown flag up: the fleet stops and boot fails, so
/// `/ready` never opens (6.11).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn boot_fails_on_a_shutdown_during_the_fleet() {
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite://{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let registry = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let root = tmp.path().join("project");
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    let builder =
        || crate::server::Builder::from_pool(registry.clone(), registry_url.clone(), "localhost");
    let first = builder().migrate(&root).await.unwrap();
    let mut o = Org::new("t1".to_owned());
    o.storage_mode = StorageMode::Database;
    o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
    o.database_url = Some(url("t1.db"));
    o.insert(&first.pools().registry_pool()).await.unwrap();
    put(
        &root.join("migrations"),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let mut b = builder();
    b.fleet.stop = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
        true,
    )));
    let e = b.migrate(&root).await.err().expect("a stopped boot fails");
    assert!(e.to_string().contains(run::STOPPED), "{e}");
}

/// The fleet record's heartbeat is refreshed on a timer, so it stays fresh
/// while one tenant takes longer than the staleness limit (6.11).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_fleet_heartbeat_stays_fresh_through_a_long_tenant() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("beat").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    put(
        &f.dir(),
        "0002_slow",
        &slow_file("0002_slow", "0001_items", 3.0),
    );
    let reg = f.registry();
    let watch = {
        let reg = reg.clone();
        tokio::spawn(async move {
            assert!(wait_running(&reg, "t1").await, "t1 never ran");
            for _ in 0..25 {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                let stale = crate::migrate::v2::ledger::fleet_stale(
                    &reg,
                    std::time::Duration::from_secs(1),
                )
                .await
                .unwrap();
                if stale.is_some() {
                    return stale;
                }
            }
            None
        })
    };
    let rep = f
        .fleet(&FleetOptions {
            heartbeat_every: Some(std::time::Duration::from_millis(200)),
            ..FleetOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    assert_eq!(watch.await.unwrap(), None, "the heartbeat went stale");
}

/// A booting replica waits on a live fleet holder past its staleness limit,
/// then finds nothing to do (6.11).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_booting_waiter_waits_on_a_live_fleet_holder() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("waitlive").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    put(
        &f.dir(),
        "0002_slow",
        &slow_file("0002_slow", "0001_items", 2.5),
    );
    // The fleet future is not `Send`: both run on this task.
    let beat = FleetOptions {
        heartbeat_every: Some(std::time::Duration::from_millis(200)),
        ..FleetOptions::default()
    };
    let holder = f.fleet(&beat);
    let waiter = async {
        assert!(wait_running(&f.registry(), "t1").await, "t1 never ran");
        f.fleet(&FleetOptions {
            stale_after: Some(std::time::Duration::from_secs(1)),
            ..FleetOptions::default()
        })
        .await
    };
    let (held, waited) = tokio::join!(holder, waiter);
    assert_eq!(held.unwrap().failed().count(), 0);
    let rep = waited.expect("waits on a live holder");
    assert!(rep.tenants.iter().all(|t| t.applied.is_empty()), "{rep:?}");
}

/// A booting replica gives up on a fleet holder whose record's heartbeat is
/// older than its staleness limit, on each backend's clock (6.11).
async fn a_waiter_leaves_a_hung_fleet_holder<DB: TenantDb>(registry_url: String) {
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    let t = registry
        .dialect()
        .quote_ident(crate::migrate::v2::ledger::FLEET_RUNS);
    raw_execute_pool(
        &format!(
            "INSERT INTO {t} (run_id, direction, plan_hash, state, heartbeat_at, started_at) \
             VALUES ('hung', 'up', 'x', 'running', '2000-01-01 00:00:00', '2000-01-01 00:00:00')"
        ),
        Vec::new(),
        &registry,
    )
    .await
    .unwrap();
    let holder_pool = Pool::connect(&registry_url).await.unwrap();
    let (held_tx, held) = tokio::sync::oneshot::channel();
    let (go_tx, go) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn(async move {
        run::fleet_locked(&holder_pool, || async {
            held_tx.send(()).unwrap();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(30), go).await;
            Ok(())
        })
        .await
        .unwrap();
        holder_pool.close().await;
    });
    held.await.unwrap();
    let fo = FleetOptions {
        stale_after: Some(std::time::Duration::from_secs(1)),
        ..FleetOptions::default()
    };
    let waited = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        run_fleet(&pools, &dir, &registry_url, &fo),
    )
    .await;
    let _ = go_tx.send(());
    holder.await.unwrap();
    let e = waited.expect("gave up in time").expect_err("a hung holder");
    assert!(e.to_string().contains("looks hung"), "{e}");
    registry.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_waiter_leaves_a_hung_fleet_holder_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let r = Scratch::create(&admin, "hung").await;
    a_waiter_leaves_a_hung_fleet_holder::<sqlx::Postgres>(r.url.clone()).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_waiter_leaves_a_hung_fleet_holder_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("a_waiter_leaves_a_hung_fleet_holder_mysql").await else {
        return;
    };
    let r = Scratch::create(&admin, "hung").await;
    a_waiter_leaves_a_hung_fleet_holder::<sqlx::MySql>(r.url.clone()).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_waiter_leaves_a_hung_fleet_holder_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite:{}?mode=rwc",
        dir.path().join("registry.db").display()
    );
    a_waiter_leaves_a_hung_fleet_holder::<sqlx::Sqlite>(url).await;
}

/// A refused fleet run writes nothing: no registry chain, no tenant schema.
/// Here another plan's unfinished run refuses it, then a tenant blocker.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_refused_fleet_run_writes_nothing() {
    use crate::migrate::v2::ledger::FLEET_RUNS;
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("refwrite").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    let reg = f.registry();
    raw_execute_pool(
        &format!(
            "INSERT INTO {FLEET_RUNS} (run_id, direction, plan_hash, state, started_at) \
             VALUES ('dead', 'up', 'another-plan', 'running', now())"
        ),
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    let flags = json!([{"op": "create_table", "v": 1, "table": {"name": "flags",
        "scope": "registry", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]);
    put(
        &f.dir(),
        "0002_flags",
        &file("0002_flags", &[], "registry", flags),
    );
    f.add_org("t2").await;
    let schema_made = |s: &'static str| {
        let reg = reg.clone();
        async move {
            count(
                &reg,
                &format!("SELECT COUNT(*) FROM pg_namespace WHERE nspname = '{s}'"),
            )
            .await
                > 0
        }
    };
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("refused");
    assert!(e.to_string().contains("--abandon-fleet-run"), "{e}");
    assert!(!has_table(&reg, "flags").await, "the registry chain ran");
    assert!(!schema_made("s_t2").await, "a tenant schema was made");
    raw_execute_pool(
        &format!("DELETE FROM {FLEET_RUNS} WHERE run_id = 'dead'"),
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    // A blocker in t1 (an edited applied file) refuses before the registry chain.
    raw_execute_pool(
        &format!(
            "UPDATE s_t1.{} SET checksum = 'edited'",
            Ledger::default_names().table
        ),
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    put(
        &f.dir(),
        "0003_other",
        &file("0003_other", &["0001_items"], "tenant", table_op("other")),
    );
    let e = f
        .fleet(&FleetOptions::default())
        .await
        .expect_err("blocked");
    assert!(e.to_string().contains("blocked"), "{e}");
    assert!(!has_table(&reg, "flags").await, "the registry chain ran");
    assert!(!schema_made("s_t2").await, "a tenant schema was made");
}

/// Database-mode tenants open short-lived connections: the peak follows
/// `--parallel`, not the tenant count, and none stays open after.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn db_mode_connections_follow_parallel<DB: TenantDb>(
    admin: &str,
    kind: crate::core::tenant::BackendKind,
    tenants: usize,
) {
    let r = Scratch::create(admin, "dbcr").await;
    let mut dbs = Vec::new();
    for _ in 0..tenants {
        dbs.push(Scratch::create(admin, "dbct").await);
    }
    let raw = rustango::sql::DbPool::<DB>::connect(&r.url).await.unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &r.url, &FleetOptions::default())
        .await
        .unwrap();
    for (i, db) in dbs.iter().enumerate() {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = format!("c{i:02}");
            o.display_name = o.slug.clone();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(db.url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let prefix = format!("rv5\\_dbct\\_{}\\_%", std::process::id());
    let sql = match kind {
        crate::core::tenant::BackendKind::MySql => {
            format!("SELECT COUNT(*) FROM information_schema.processlist WHERE db LIKE '{prefix}'")
        }
        _ => format!("SELECT COUNT(*) FROM pg_stat_activity WHERE datname LIKE '{prefix}'"),
    };
    let k = 2;
    let fo = FleetOptions {
        parallel: k,
        ..FleetOptions::default()
    };
    let (rep, peak) = peak_connections(admin, &sql, run_fleet(&pools, &dir, &r.url, &fo)).await;
    let rep = rep.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let watch = Pool::connect(admin).await.unwrap();
    let after = count(&watch, &sql).await;
    watch.close().await;
    eprintln!("{kind:?}: {tenants} tenants, --parallel {k}: peak {peak}, open after {after}");
    assert!(
        peak <= 3 * k as i64 + 1,
        "{peak} connections for {tenants} tenants"
    );
    assert_eq!(after, 0, "tenant connections left open");
    registry.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn db_mode_connections_follow_parallel_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    db_mode_connections_follow_parallel::<sqlx::Postgres>(
        &admin,
        crate::core::tenant::BackendKind::Postgres,
        12,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn db_mode_connections_follow_parallel_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("db_mode_connections_follow_parallel_mysql").await else {
        return;
    };
    db_mode_connections_follow_parallel::<sqlx::MySql>(
        &admin,
        crate::core::tenant::BackendKind::MySql,
        12,
    )
    .await;
}

/// The tenancy CLI's output, also when the verb fails.
async fn tenancy_cli_out<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: &[&str],
) -> (Result<(), TenancyError>, String) {
    let mut out = Vec::new();
    let args = args.iter().map(|a| (*a).to_owned());
    let r = crate::tenancy::manage::run_with_writer(pools, registry_url, dir, args, &mut out).await;
    (r, String::from_utf8(out).unwrap())
}

/// `dbmigrate apply` prints why a tenant failed, and counts and lists the
/// tenants a stop left out.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn apply_prints_why_a_tenant_failed() {
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let raw = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let registry: Pool = raw.clone().into();
    let pools = TenantPools::new(raw);
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    for (slug, db) in [
        ("t1", url("t1.db")),
        ("t2", "sqlite:/nonexistent/dir/t2.db?mode=ro".to_owned()),
        ("t3", url("t3.db")),
    ] {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
            o.database_url = Some(db.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let (r, out) = tenancy_cli_out(
        &pools,
        &registry_url,
        &dir,
        &["dbmigrate", "apply", "--fail-fast"],
    )
    .await;
    let line = out
        .lines()
        .find(|l| l.starts_with("tenant t2: failed (unreachable): "))
        .unwrap_or_else(|| panic!("no reason for t2: {out}"));
    assert!(
        line.len() > "tenant t2: failed (unreachable): ".len() + 5,
        "{out}"
    );
    assert!(out.contains("tenant t1: skipped, not run"), "{out}");
    let e = r.expect_err("t2 failed");
    assert!(
        e.to_string().contains("1 of 3 tenant(s) failed, 2 skipped"),
        "{e}"
    );
    registry.close().await;
}

/// Beside a migrator, a shared app login hands over only what it owns in
/// the tenant's database; a derived one, used by this tenant alone, hands
/// over everything (`REASSIGN OWNED`), other databases included.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_shared_app_login_keeps_what_it_owns_elsewhere() {
    use crate::sql::server::{Login, LoginName, ServerHost};
    use crate::tenancy::logins::{secure_beside_migrator, AppLogin};
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    for derived in [false, true] {
        let (mut a, other) = (
            Scratch::create(&admin, "sha").await,
            Scratch::create(&admin, "sho").await,
        );
        let app = format!("rv6a_{}_{derived}", std::process::id());
        a.roles.push(app.clone());
        let root = Pool::connect(&admin).await.unwrap();
        for sql in [
            format!("CREATE ROLE {app} LOGIN PASSWORD 'pw'"),
            format!("ALTER DATABASE {} OWNER TO {app}", other.name),
            format!("REVOKE ALL ON DATABASE {} FROM PUBLIC", a.name),
            format!("GRANT ALL PRIVILEGES ON DATABASE {} TO {app}", a.name),
        ] {
            raw_execute_pool(&sql, Vec::new(), &root).await.unwrap();
        }
        // The fleet's migrator: the admin, inside the tenant database.
        let migrator = Pool::connect(&a.url).await.unwrap();
        raw_execute_pool(
            &format!("GRANT ALL ON SCHEMA public TO {app}"),
            Vec::new(),
            &migrator,
        )
        .await
        .unwrap();
        let (base, _) = a.url.rsplit_once('@').unwrap();
        let scheme = base.split_once("://").unwrap().0;
        let rest = a.url.rsplit_once('@').unwrap().1;
        let as_app = Pool::connect(&format!("{scheme}://{app}:pw@{rest}"))
            .await
            .unwrap();
        raw_execute_pool(
            "CREATE TABLE items (id serial PRIMARY KEY)",
            Vec::new(),
            &as_app,
        )
        .await
        .unwrap();
        as_app.close().await;
        let login = Login::new(LoginName::new(app.as_str()).unwrap());
        let who = if derived {
            AppLogin::Derived(login)
        } else {
            AppLogin::Shared(login)
        };
        let server = ServerHost::of_url(&a.url).unwrap();
        secure_beside_migrator(&migrator, &who, &server)
            .await
            .unwrap();
        let owner_here = count(
            &migrator,
            &format!(
                "SELECT COUNT(*) FROM pg_tables WHERE tablename = 'items' AND tableowner = '{app}'"
            ),
        )
        .await;
        assert_eq!(
            owner_here, 0,
            "derived {derived}: items still the app login's"
        );
        let owns_other = count(
            &root,
            &format!(
                "SELECT COUNT(*) FROM pg_database WHERE datname = '{}' \
                 AND pg_get_userbyid(datdba) = '{app}'",
                other.name
            ),
        )
        .await;
        assert_eq!(
            owns_other,
            i64::from(!derived),
            "derived {derived}: the other database's owner"
        );
        migrator.close().await;
        for sql in [format!(
            "ALTER DATABASE {} OWNER TO CURRENT_USER",
            other.name
        )] {
            raw_execute_pool(&sql, Vec::new(), &root).await.unwrap();
        }
        root.close().await;
        drop(other);
        drop(a);
    }
}

/// A migrator cannot take over a database its tenant login owns: refused up
/// front, naming the fix, even with the login's rights granted (8.1).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_migrator_refuses_a_database_its_tenant_login_owns() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, mut a) = (
        Scratch::create(&admin, "omr").await,
        Scratch::create(&admin, "oma").await,
    );
    let (login, mig) = (
        format!("rv5ot_{}", std::process::id()),
        format!("rv5om_{}", std::process::id()),
    );
    a.roles.extend([mig.clone(), login.clone()]);
    let root = Pool::connect(&a.url).await.unwrap();
    for sql in [
        format!("CREATE ROLE {login} LOGIN PASSWORD 'pw'"),
        format!("CREATE ROLE {mig} LOGIN PASSWORD 'pw' NOSUPERUSER NOCREATEDB"),
        format!("ALTER DATABASE {} OWNER TO {login}", a.name),
        format!("GRANT {login} TO {mig}"),
    ] {
        raw_execute_pool(&sql, Vec::new(), &root).await.unwrap();
    }
    root.close().await;
    let host = admin.split_once('@').unwrap().1.split_once('/').unwrap().0;
    let raw = crate::sql::PgPool::connect(&r.url).await.unwrap();
    let registry: Pool = raw.clone().into();
    let pools = TenantPools::new(raw);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &r.url, &FleetOptions::default())
        .await
        .unwrap();
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "own".into();
        o.display_name = "own".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = crate::core::tenant::BackendKind::Postgres;
        o.database_url = Some(format!("postgres://{login}:pw@{host}/{}", a.name));
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&registry).await.unwrap();
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let fo = FleetOptions {
        migrator: Some(MigratorLogin {
            user: mig.clone(),
            password: "pw".into(),
        }),
        ..FleetOptions::default()
    };
    let rep = run_fleet(&pools, &dir, &r.url, &fo).await.unwrap();
    let e = rep
        .failed()
        .next()
        .and_then(|t| t.error.clone())
        .expect("refused");
    assert!(
        e.contains("owns its database") && e.contains("OWNER TO <migrator>"),
        "{e}"
    );
    registry.close().await;
}

/// A fleet `down 1` that failed part way, rerun: the tenants already rolled
/// back stay at the same target; the rest catch up (8.4). The failure names
/// `--to`.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_rerun_fleet_down_stops_at_the_same_targets() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("downrerun").await else {
        return;
    };
    f.with_orgs(&["t1", "t2", "t3"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let five = json!([{"op": "data_sql", "v": 1, "id": "five_v1",
        "tables": {"write": ["items"]},
        "up": {"any": "INSERT INTO {{t:items}} ({{c:id}}, {{c:code}}) VALUES (5, '5')"},
        "down": {"any": "DELETE FROM {{t:items}} WHERE CAST({{c:code}} AS BIGINT) = 5"}}]);
    put(
        &f.dir(),
        "0002_five",
        &file("0002_five", &["0001_items"], "tenant", five),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    let reg = f.registry();
    raw_execute_pool(
        "INSERT INTO s_t2.items (id, code) VALUES (9, 'xx')",
        Vec::new(),
        &reg,
    )
    .await
    .unwrap();
    let pools = f.pools();
    let down = ["dbmigrate", "down", "1", "--all-tenants"];
    let (r, _) = tenancy_cli_out(&pools, &f.db.url, &f.dir(), &down).await;
    let e = r.expect_err("t2 fails");
    assert!(
        e.to_string().contains("t2") && e.to_string().contains("--to"),
        "{e}"
    );
    let fives = |s: &str| format!("SELECT COUNT(*) FROM {s}.items WHERE id = 5");
    assert_eq!(count(&reg, &fives("s_t1")).await, 0);
    assert_eq!(count(&reg, &fives("s_t3")).await, 1);
    raw_execute_pool("DELETE FROM s_t2.items WHERE id = 9", Vec::new(), &reg)
        .await
        .unwrap();
    let (r, out) = tenancy_cli_out(&pools, &f.db.url, &f.dir(), &down).await;
    r.unwrap();
    assert!(out.contains("tenant t1: nothing to roll back"), "{out}");
    for s in ["s_t1", "s_t2", "s_t3"] {
        assert!(exists_in(&reg, s, "items").await, "{s} lost 0001_items");
        assert_eq!(count(&reg, &fives(s)).await, 0, "{s}");
    }
    // Finished: the same command again is a new run, one step further.
    let (r, _) = tenancy_cli_out(&pools, &f.db.url, &f.dir(), &down).await;
    r.unwrap();
    for s in ["s_t1", "s_t2", "s_t3"] {
        assert!(!exists_in(&reg, s, "items").await, "{s}");
    }
}

/// A `down` cut short stays open when only one tenant is migrated again: the
/// tenants it finished keep their heads. A run of every tenant ends it.
async fn a_partial_apply_keeps_the_rollback_open<DB: TenantDb>(
    kind: crate::core::tenant::BackendKind,
    registry_url: &str,
    urls: [String; 2],
) {
    use crate::migrate::v2::ledger::fleet_open_down;
    let raw = rustango::sql::DbPool::<DB>::connect(registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    // Rolled back it writes a row 9, which d1 has already.
    let mark = json!([{"op": "data_sql", "v": 1, "id": "mark_v1",
        "tables": {"write": ["items"]},
        "up": {"any": "DELETE FROM {{t:items}} WHERE {{c:id}} = 9"},
        "down": {"any": "INSERT INTO {{t:items}} ({{c:id}}, {{c:code}}) VALUES (9, '9')"}}]);
    put(
        &dir,
        "0002_mark",
        &file("0002_mark", &["0001_items"], "tenant", mark),
    );
    run_fleet(&pools, &dir, registry_url, &FleetOptions::default())
        .await
        .unwrap();
    for (slug, url) in ["d0", "d1"].into_iter().zip(&urls) {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    let cli = |args: &'static [&'static str]| tenancy_cli(&pools, registry_url, &dir, args);
    let down: &[&str] = &["dbmigrate", "down", "1", "--all-tenants"];
    cli(&["dbmigrate", "apply"]).await.unwrap();
    let [d0, d1] = [&urls[0], &urls[1]];
    let (d0, d1) = (
        Pool::connect(d0).await.unwrap(),
        Pool::connect(d1).await.unwrap(),
    );
    let run = |sql: &'static str| raw_execute_pool(sql, Vec::new(), &d1);
    run("INSERT INTO items (id, code) VALUES (9, 'x')")
        .await
        .unwrap();
    cli(down).await.expect_err("d1 has a row 9");
    assert_eq!(
        count(&d0, "SELECT COUNT(*) FROM items WHERE code = '9'").await,
        1
    );
    run("DELETE FROM items").await.unwrap();

    cli(&["dbmigrate", "apply", "--tenant", "d1", "--resume-forward"])
        .await
        .unwrap();
    cli(&["dbmigrate", "apply", "--registry"]).await.unwrap();
    cli(down).await.unwrap();
    for (pool, slug) in [(&d0, "d0"), (&d1, "d1")] {
        assert!(has_table(pool, "items").await, "{slug} lost 0001_items");
        assert_eq!(count(pool, "SELECT COUNT(*) FROM items").await, 1, "{slug}");
    }
    assert!(fleet_open_down(&registry).await.unwrap().is_none());

    // Its process died: a partial run takes the record over, still open.
    let open = |at: &'static str| {
        let sql = format!(
            "INSERT INTO __rustango_fleet_runs__ (run_id, direction, plan_hash, state, \
             heartbeat_at, started_at) VALUES ('{at}', 'down', 'p', 'running', \
             '2020-01-01 00:00:00', '2020-01-01 00:00:00')"
        );
        let registry = registry.clone();
        async move { raw_execute_pool(&sql, Vec::new(), &registry).await.unwrap() }
    };
    open("dead").await;
    let fo = |only: Option<Only>| FleetOptions {
        only,
        stale_after: Some(std::time::Duration::from_secs(1)),
        ..FleetOptions::default()
    };
    let part = fo(Some(Only::Registry));
    run_fleet(&pools, &dir, registry_url, &part).await.unwrap();
    let left = fleet_open_down(&registry).await.unwrap();
    assert_eq!(left.map(|(id, _)| id).as_deref(), Some("dead"));
    run_fleet(&pools, &dir, registry_url, &fo(None))
        .await
        .unwrap();
    assert!(fleet_open_down(&registry).await.unwrap().is_none());
    for pool in [d0, d1, registry] {
        pool.close().await;
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_partial_apply_keeps_the_rollback_open_pg() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "par").await,
        Scratch::create(&admin, "paa").await,
        Scratch::create(&admin, "pab").await,
    );
    a_partial_apply_keeps_the_rollback_open::<sqlx::Postgres>(
        crate::core::tenant::BackendKind::Postgres,
        &r.url,
        [a.url.clone(), b.url.clone()],
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_partial_apply_keeps_the_rollback_open_mysql() {
    let _g = serial().lock().await;
    let test = "a_partial_apply_keeps_the_rollback_open_mysql";
    let Some(admin) = engine_mysql_url(test).await else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "par").await,
        Scratch::create(&admin, "paa").await,
        Scratch::create(&admin, "pab").await,
    );
    a_partial_apply_keeps_the_rollback_open::<sqlx::MySql>(
        crate::core::tenant::BackendKind::MySql,
        &r.url,
        [a.url.clone(), b.url.clone()],
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_partial_apply_keeps_the_rollback_open_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
    a_partial_apply_keeps_the_rollback_open::<sqlx::Sqlite>(
        crate::core::tenant::BackendKind::Sqlite,
        &url("registry.db"),
        [url("a.db"), url("b.db")],
    )
    .await;
}

/// `--canary` keeps the order given, and a slug no tenant has is refused
/// before anything runs (8.3).
#[cfg(feature = "postgres")]
#[tokio::test]
async fn canaries_keep_their_order_and_an_unknown_one_refuses() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("canord").await else {
        return;
    };
    f.with_orgs(&["t1", "t2", "t3"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let e = f
        .fleet(&FleetOptions {
            canaries: vec!["t9".into()],
            ..FleetOptions::default()
        })
        .await
        .expect_err("an unknown canary");
    assert!(e.to_string().contains("t9"), "{e}");
    assert!(!exists_in(&f.registry(), "s_t1", "items").await);
    let rep = f
        .fleet(&FleetOptions {
            canaries: vec!["t3".into(), "t1".into()],
            ..FleetOptions::default()
        })
        .await
        .unwrap();
    let ran: Vec<&str> = rep.tenants.iter().map(|t| t.slug.as_str()).collect();
    assert_eq!(ran, ["t3", "t1", "t2"], "{rep:?}");
}

/// Two replicas booting on a fresh database revoke PUBLIC's TEMP at once:
/// the one that loses the race reads the grants again instead of failing.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_concurrent_public_revoke_is_not_an_error() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let db = Scratch::create(&admin, "race").await;
    let (a, b) = (
        crate::sql::PgPool::connect(&db.url).await.unwrap(),
        crate::sql::PgPool::connect(&db.url).await.unwrap(),
    );
    let mut tx = a.begin().await.unwrap();
    crate::testkit::sql::query(&format!(
        "REVOKE TEMPORARY ON DATABASE {} FROM PUBLIC",
        db.name
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    let other = tokio::spawn(async move {
        let pool = Pool::from(b);
        let admin = crate::tenancy::logins::LoginAdmin::over("race", &pool)
            .await
            .unwrap();
        admin.harden_public().await
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    tx.commit().await.unwrap();
    other.await.unwrap().expect("the second revoke reads again");
    a.close().await;
}

/// Squash under the fleet (item 30): a tenant `requires` naming a squashed
/// registry id follows the checkpoint; a tenant squash marker over another
/// app's row rolls back with `down`, and the next apply runs the kept file.
async fn squash_under_the_fleet<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
) {
    let table = |name: &str, scope: &str, fk_to: Option<&str>| {
        let mut fields =
            vec![json!({"column": "id", "ty": "i64", "primary_key": true, "nullable": false})];
        let mut op = json!({"op": "create_table", "v": 1, "table": {"name": name, "scope": scope}});
        if let Some(to) = fk_to {
            fields.push(json!({"column": "p_id", "ty": "i64", "nullable": true,
                "fk": {"name": format!("{name}_p_id_fkey"), "to": to, "on": "id"}}));
            op["indexes"] = json!([{"name": format!("{name}_p_id_idx"), "columns": ["p_id"]}]);
        }
        op["table"]["fields"] = json!(fields);
        json!([op])
    };
    let fleet = || async {
        let rep = run_fleet(pools, dir, registry_url, &FleetOptions::default())
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(rep.failed().count(), 0, "{rep:?}");
    };
    put(
        dir,
        "0001_reg",
        &file(
            "0001_reg",
            &[],
            "registry",
            table("sqf_one", "registry", None),
        ),
    );
    put(
        dir,
        "0002_reg",
        &file(
            "0002_reg",
            &["0001_reg"],
            "registry",
            table("sqf_two", "registry", None),
        ),
    );
    crate::migrate::v2::squash::squash(dir, dir, "project", "0001_reg", "0002_reg").unwrap();
    let mut a = file("0003_a", &[], "tenant", table("sqf_post", "tenant", None));
    a["requires"] = json!(["registry:project:0002_reg"]);
    put(dir, "0003_a", &a);
    let mut x = file(
        "0001_x",
        &[],
        "tenant",
        table("sqf_comment", "tenant", Some("sqf_post")),
    );
    x["app"] = json!("comments");
    x["depends_on"] = json!(["project:0003_a"]);
    put(
        &dir.parent().unwrap().join("comments/migrations"),
        "0001_x",
        &x,
    );
    put(
        dir,
        "0004_b",
        &file(
            "0004_b",
            &["0003_a"],
            "tenant",
            table("sqf_tag", "tenant", None),
        ),
    );
    fleet().await;
    crate::migrate::v2::squash::squash(dir, dir, "project", "0003_a", "0004_b").unwrap();
    fleet().await;
    let down = ["dbmigrate", "down", "1", "--all-tenants"];
    tenancy_cli(pools, registry_url, dir, &down)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    fleet().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn squash_under_the_fleet_in_schema_mode() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("sqf").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    squash_under_the_fleet(&f.pools(), &f.db.url, &f.dir()).await;
}

#[cfg(any(feature = "mysql", feature = "sqlite"))]
async fn squash_under_the_fleet_db_mode<DB: TenantDb>(
    registry_url: String,
    urls: [String; 2],
    kind: crate::core::tenant::BackendKind,
) {
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    for (slug, url) in ["d0", "d1"].into_iter().zip(&urls) {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    squash_under_the_fleet(&pools, &registry_url, &dir).await;
    registry.close().await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn squash_under_the_fleet_in_db_mode_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("squash_under_the_fleet_in_db_mode_mysql").await else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "sqr").await,
        Scratch::create(&admin, "sqa").await,
        Scratch::create(&admin, "sqb").await,
    );
    squash_under_the_fleet_db_mode::<sqlx::MySql>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn squash_under_the_fleet_in_db_mode_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
    squash_under_the_fleet_db_mode::<sqlx::Sqlite>(
        url("registry.db"),
        [url("a.db"), url("b.db")],
        crate::core::tenant::BackendKind::Sqlite,
    )
    .await;
}

/// A tenant's fast fresh install cut off once finishes on the next fleet
/// run, and through provisioning (item 30).
#[cfg(any(feature = "postgres", feature = "sqlite"))]
async fn a_cut_off_fast_fresh_tenant_finishes<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    orgs: [Org; 2],
) {
    let table = |name: &str| {
        json!([{"op": "create_table", "v": 1, "table": {"name": name, "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}])
    };
    put(
        dir,
        "0001_a",
        &file("0001_a", &[], "tenant", table("ffc_a")),
    );
    put(
        dir,
        "0002_b",
        &file("0002_b", &["0001_a"], "tenant", table("ffc_b")),
    );
    put(
        dir,
        "0003_c",
        &file("0003_c", &["0002_b"], "tenant", table("ffc_c")),
    );
    for org in &orgs {
        let t = target(pools, org, registry_url).await.unwrap();
        let cut = run::Options {
            fast_fresh: true,
            crash: Some(run::Crash::BeforeUnit(1)),
            ..super::tenant_opts(&t)
        };
        run::migrate(&t.pool().await, dir, &cut).await.unwrap_err();
    }
    crate::tenancy::migrate_one_tenant(pools, &orgs[1], dir, registry_url, None)
        .await
        .unwrap_or_else(|e| panic!("provisioning: {e}"));
    let rep = run_fleet(pools, dir, registry_url, &FleetOptions::default())
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    for org in &orgs {
        let t = target(pools, org, registry_url).await.unwrap();
        let p = t.pool().await;
        for tb in ["ffc_a", "ffc_b", "ffc_c"] {
            assert!(
                crate::migrate::v2::catalog::read_table(&p, tb)
                    .await
                    .unwrap()
                    .is_some(),
                "{}: {tb}",
                org.slug
            );
        }
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_cut_off_fast_fresh_tenant_finishes_in_schema_mode() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("ffc").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    let orgs = [f.org("t1").await, f.org("t2").await];
    a_cut_off_fast_fresh_tenant_finishes(&f.pools(), &f.db.url, &f.dir(), orgs).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_cut_off_fast_fresh_tenant_finishes_in_db_mode() {
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let raw = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let registry: Pool = raw.clone().into();
    let pools = TenantPools::new(raw);
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    let mut orgs = Vec::new();
    for slug in ["d0", "d1"] {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
            o.database_url = Some(url(&format!("{slug}.db")));
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
        // Provisioned: opening a tenant never creates its file.
        std::fs::File::create(tmp.path().join(format!("{slug}.db"))).unwrap();
        orgs.push(org);
    }
    let orgs: [Org; 2] = orgs.try_into().unwrap();
    a_cut_off_fast_fresh_tenant_finishes(&pools, &registry_url, &dir, orgs).await;
    registry.close().await;
}

/// Boot's `[migrate] fleet_canaries` naming no tenant (a fresh registry, a
/// deleted canary) warns and runs the rest; `--canary` still refuses.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_config_canary_with_no_tenant_does_not_stop_boot() {
    let _g = serial().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", tmp.path().join(n).display());
    let registry_url = url("registry.db");
    let raw = crate::sql::SqlitePool::connect(&registry_url)
        .await
        .unwrap();
    let registry: Pool = raw.clone().into();
    let pools = TenantPools::new(raw);
    let dir = tmp.path().join("migrations");
    put(
        &dir,
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let cli = FleetOptions {
        canaries: vec!["acme".into()],
        ..FleetOptions::default()
    };
    let boot = FleetOptions {
        unknown_canary: UnknownCanary::Skip,
        ..cli.clone()
    };
    run_fleet(&pools, &dir, &registry_url, &cli)
        .await
        .expect_err("--canary names no tenant");
    run_fleet(&pools, &dir, &registry_url, &boot)
        .await
        .unwrap_or_else(|e| panic!("boot on a fresh registry: {e}"));
    use crate::core::Model as _;
    assert!(
        crate::migrate::try_table_exists_here(&registry, Org::SCHEMA.table)
            .await
            .unwrap()
    );
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "d0".into();
        o.display_name = "d0".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
        o.database_url = Some(url("d0.db"));
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&registry).await.unwrap();
    let rep = run_fleet(
        &pools,
        &dir,
        &registry_url,
        &FleetOptions {
            canaries: vec!["acme".into(), "d0".into()],
            ..boot
        },
    )
    .await
    .unwrap_or_else(|e| panic!("a deleted canary: {e}"));
    let ran: Vec<&str> = rep.tenants.iter().map(|t| t.slug.as_str()).collect();
    assert_eq!(ran, ["d0"], "{rep:?}");
    registry.close().await;
}

// ---- bug hunt round 2 (item 31) ----

/// A SQLite registry with database-mode tenants, `migrations/` beside it.
#[cfg(feature = "sqlite")]
struct LiteFleet {
    tmp: tempfile::TempDir,
    registry_url: String,
    registry: Pool,
    pools: TenantPools<sqlx::Sqlite>,
}

#[cfg(feature = "sqlite")]
impl LiteFleet {
    /// The registry chain run once, so the orgs table exists.
    async fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let registry_url = format!(
            "sqlite:{}?mode=rwc",
            tmp.path().join("registry.db").display()
        );
        let raw = crate::sql::SqlitePool::connect(&registry_url)
            .await
            .unwrap();
        let f = Self {
            registry: raw.clone().into(),
            pools: TenantPools::new(raw),
            registry_url,
            tmp,
        };
        std::fs::create_dir_all(f.dir()).unwrap();
        f.fleet(&FleetOptions::default()).await.unwrap();
        f
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("migrations")
    }

    fn url(&self, name: &str) -> String {
        format!("sqlite:{}?mode=rwc", self.tmp.path().join(name).display())
    }

    async fn fleet(&self, fo: &FleetOptions) -> Result<FleetReport, TenancyError> {
        run_fleet(&self.pools, &self.dir(), &self.registry_url, fo).await
    }

    /// A database-mode org on `url`.
    async fn add(&self, slug: &str, url: &str, active: bool) {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
            o.database_url = Some(url.to_owned());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
            o.active = active;
        });
        org.insert(&self.registry).await.unwrap();
    }

    async fn tenant_has(&self, db: &str, table: &str) -> bool {
        let p = Pool::connect(&self.url(db)).await.unwrap();
        let has = has_table(&p, table).await;
        p.close().await;
        has
    }
}

#[cfg(feature = "sqlite")]
fn lite_table(name: &str) -> Value {
    json!([{"op": "create_table", "v": 1, "table": {"name": name, "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}])
}

/// An expand file and a contract file after it.
#[cfg(feature = "sqlite")]
fn expand_then_contract(dir: &Path, parents: &[&str]) {
    put(
        dir,
        "0001_e",
        &phased("0001_e", parents, "expand", lite_table("e1")),
    );
    put(
        dir,
        "0002_c",
        &phased("0002_c", &["0001_e"], "contract", lite_table("c1")),
    );
}

/// A tenant failing before its run (unreachable) still stops the fleet as
/// a canary, and keeps contract files off the others (8.3).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_tenant_failing_before_its_run_holds_the_fleet() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    // Not fresh: a fresh tenant installs the tip in one go.
    put(
        &f.dir(),
        "0000_base",
        &file("0000_base", &[], "tenant", lite_table("b0")),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    f.add("t2", "sqlite:/nonexistent/dir/t2.db?mode=ro", true)
        .await;
    expand_then_contract(&f.dir(), &["0000_base"]);
    let rep = f
        .fleet(&FleetOptions {
            canaries: vec!["t2".into()],
            ..FleetOptions::default()
        })
        .await
        .unwrap();
    assert!(rep.stopped, "{rep:?}");
    assert!(!f.tenant_has("t1.db", "e1").await, "the fleet went on");
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert!(f.tenant_has("t1.db", "e1").await, "{rep:?}");
    assert!(
        !f.tenant_has("t1.db", "c1").await,
        "contract ran before t2's expand head"
    );
}

/// A process with no watcher, such as a hand-built server, reads the
/// maintenance states itself before it serves a tenant.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn pools_with_no_watcher_refuse_a_parked_tenant() {
    use crate::migrate::v2::ledger::cache_put;
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    f.add("t2", &f.url("t2.db"), true).await;
    let org = async |slug: &str| Org::by_slug(&f.registry, slug).await.unwrap().unwrap();
    let (parked, fine) = (org("t1").await, org("t2").await);
    cache_put(&f.registry, "t1", "failed", None, Some("x"), "r1")
        .await
        .unwrap();
    for pool in [
        f.pools.scoped_pool(&parked).await.map(drop),
        f.pools.acquire(&parked).await.map(drop),
        f.pools.ddl_pool(&parked).await.map(drop),
    ] {
        assert!(
            matches!(pool, Err(TenancyError::Maintenance { .. })),
            "{pool:?}"
        );
    }
    let served = f.pools.scoped_pool(&fine).await;
    assert!(!matches!(served, Err(TenancyError::Maintenance { .. })));
}

/// Each parked tenant has its own recheck timer: a busy one never keeps
/// a fixed one on 503.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn each_parked_tenant_is_rechecked_on_its_own() {
    use crate::migrate::v2::ledger::cache_put;
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    for slug in ["a", "b"] {
        cache_put(&f.registry, slug, "failed", None, Some("x"), "r1")
            .await
            .unwrap();
    }
    f.pools.set_maintenance([
        ("a".to_owned(), Some("r1".to_owned())),
        ("b".to_owned(), Some("r1".to_owned())),
    ]);
    cache_put(&f.registry, "b", "applied", None, None, "r2")
        .await
        .unwrap();
    let mut freed = false;
    for _ in 0..5 {
        assert!(f.pools.refuse_maintenance("a").await.is_err());
        if f.pools.refuse_maintenance("b").await.is_ok() {
            freed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    assert!(freed, "b stayed parked behind a's rechecks");
}

/// `down --tenant` on a parked tenant keeps it parked: it is now further
/// behind the files the running binary needs.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_tenant_down_keeps_it_parked() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    put(
        &f.dir(),
        "0001_a",
        &file("0001_a", &[], "tenant", lite_table("a1")),
    );
    put(
        &f.dir(),
        "0002_b",
        &file("0002_b", &["0001_a"], "tenant", lite_table("b1")),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    let (_, run) = crate::migrate::v2::ledger::cache_one(&f.registry, "t1")
        .await
        .unwrap()
        .unwrap();
    f.pools.set_maintenance([("t1".to_owned(), run)]);
    tenancy_cli(
        &f.pools,
        &f.registry_url,
        &f.dir(),
        &["dbmigrate", "down", "1", "--tenant", "t1"],
    )
    .await
    .unwrap();
    assert!(!f.tenant_has("t1.db", "b1").await);
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(
        f.pools.refuse_maintenance("t1").await.is_err(),
        "a tenant behind head was freed"
    );
}

/// A tenant in maintenance refuses request pools, and runtime DDL, but an
/// operator still reaches it: a purge must list its media.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn an_operator_reaches_a_tenant_in_maintenance() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("parked").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    raw_execute_pool("CREATE SCHEMA s_t1", Vec::new(), &f.registry())
        .await
        .unwrap();
    let pools = f.pools().config(crate::tenancy::TenantPoolsConfig {
        schema_tenant_roles: false,
        ..crate::tenancy::TenantPoolsConfig::default()
    });
    let org = f.org("t1").await;
    pools.set_maintenance([("t1".to_owned(), None)]);
    assert!(pools.scoped_pool(&org).await.is_err(), "request pool");
    assert!(pools.ddl_pool(&org).await.is_err(), "runtime DDL");
    let (pool, own) = pools
        .operator_pool_dyn(&org)
        .await
        .expect("an operator reaches a parked tenant");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM pg_namespace WHERE nspname = 's_t1'"
        )
        .await,
        1
    );
    if own {
        pool.close().await;
    }
}

/// `apply --plan` shows what the same command without it runs: expand
/// files only with `--phase expand`, active tenants with `--active-only`,
/// and an unknown canary refused.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_fleet_plan_honours_the_rollout_flags() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    f.add("t2", &f.url("t2.db"), false).await;
    // Not fresh: a fresh tenant installs the tip in one go.
    put(
        &f.dir(),
        "0000_base",
        &file("0000_base", &[], "tenant", lite_table("b0")),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    expand_then_contract(&f.dir(), &["0000_base"]);
    let out = tenancy_cli(
        &f.pools,
        &f.registry_url,
        &f.dir(),
        &[
            "dbmigrate",
            "apply",
            "--plan",
            "--phase",
            "expand",
            "--active-only",
        ],
    )
    .await
    .unwrap();
    assert!(out.contains("-- tenant t1") && out.contains("e1"), "{out}");
    assert!(!out.contains("tenant t2"), "an inactive tenant: {out}");
    assert!(!out.contains("c1"), "a contract file: {out}");
    let e = tenancy_cli(
        &f.pools,
        &f.registry_url,
        &f.dir(),
        &["dbmigrate", "apply", "--plan", "--canary", "nope"],
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("--canary"), "{e}");
}

/// A fleet waiter stops at once on a shutdown signal, holding nothing (6.11).
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_fleet_waiter_stops_on_a_shutdown() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    let (held_tx, held) = tokio::sync::oneshot::channel();
    let (go_tx, go) = tokio::sync::oneshot::channel::<()>();
    let holder_pool = f.registry.clone();
    let holder = tokio::spawn(async move {
        run::fleet_locked(&holder_pool, || async {
            held_tx.send(()).unwrap();
            let _ = go.await;
            Ok(())
        })
        .await
        .unwrap();
    });
    held.await.unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fo = FleetOptions {
        stop: Some(stop.clone()),
        stale_after: Some(std::time::Duration::from_secs(60)),
        ..FleetOptions::default()
    };
    let signal = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let waited = tokio::time::timeout(std::time::Duration::from_secs(5), f.fleet(&fo));
    let ((), waited) = tokio::join!(signal, waited);
    let e = waited
        .expect("still waiting after the signal")
        .expect_err("a stopped wait fails");
    assert!(e.to_string().contains("waited for the lock"), "{e}");
    go_tx.send(()).unwrap();
    holder.await.unwrap();
}

/// A tenant purged after the survey is not set up again: no schema, no
/// role.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_tenant_purged_during_the_run_is_not_recreated() {
    use crate::core::Model as _;
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("purged").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    let org = f.org("t1").await;
    raw_execute_pool(
        &format!("DELETE FROM {} WHERE slug = 't1'", Org::SCHEMA.table),
        Vec::new(),
        &f.registry(),
    )
    .await
    .unwrap();
    let s = Surveyed {
        org,
        target: None,
        applied: std::collections::BTreeSet::new(),
        current: false,
    };
    let got = setup(&f.pools(), s, &f.db.url, None).await;
    assert!(
        matches!(got, Ok(None)),
        "{:?}",
        got.map(|t| t.map(|t| t.slug))
    );
    assert_eq!(
        count(
            &f.registry(),
            "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name = 's_t1'"
        )
        .await,
        0
    );
}

/// A refused port fails at once with the connect error, not after the
/// acquire timeout as "pool timed out".
#[cfg(any(feature = "postgres", feature = "mysql"))]
#[tokio::test]
async fn a_refused_port_fails_at_once_with_its_error() {
    let mut urls = Vec::new();
    #[cfg(feature = "postgres")]
    urls.push("postgres://u:p@127.0.0.1:1/db");
    #[cfg(feature = "mysql")]
    urls.push("mysql://u:p@127.0.0.1:1/db");
    for url in urls {
        let started = std::time::Instant::now();
        let e = connect_step(url, None, Some(std::time::Duration::from_secs(20)))
            .await
            .err()
            .unwrap_or_else(|| panic!("{url} connected"))
            .to_string();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{url}: {e}"
        );
        assert!(!e.contains("timed out"), "{url}: {e}");
    }
}

/// MariaDB: the wide-grant check refuses with the clear message before it
/// reads `mysql.role_edges`, which MariaDB lacks. Runs with `MARIADB_TEST_URL`.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mariadb_is_refused_before_the_grant_check() {
    let Ok(url) = std::env::var("MARIADB_TEST_URL") else {
        return;
    };
    let pool = Pool::connect(&url).await.unwrap();
    let e = crate::migrate::v2::ledger::wide_grants(&pool, "nobody")
        .await
        .expect_err("MariaDB is refused");
    assert!(
        matches!(e, crate::migrate::MigrateError::UnsupportedServer { .. }),
        "{e}"
    );
    pool.close().await;
}

/// `MYSQL_TEST_URL`, unless engine v2 refuses that server (MariaDB).
#[cfg(feature = "mysql")]
async fn engine_mysql_url(test: &str) -> Option<String> {
    let url = crate::testkit::matrix::live_url("MYSQL_TEST_URL", "mysql")?;
    let pool = Pool::connect(&url).await.unwrap();
    let unmet = crate::testkit::matrix::Needs::EngineV2
        .unmet(&pool, test)
        .await;
    pool.close().await;
    (!unmet).then_some(url)
}

/// Whether database (Postgres: schema) `name` exists on `pool`'s server.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn sibling_exists(pool: &Pool, name: &str) -> bool {
    let sib = crate::sql::server::SiblingName::new(name).unwrap();
    let n: Vec<(i64,)> = crate::sql::raw_query_stmt(sib.exists_sql(pool.dialect()).unwrap(), pool)
        .await
        .unwrap();
    n[0].0 > 0
}

/// A tenant the rule matches: its plan names the place, the fleet claims
/// and makes its sibling and puts the placed table there. A changed rule
/// then refuses the run before the new sibling exists.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn a_placed_table_goes_to_the_tenants_sibling<DB: TenantDb>(
    admin: &str,
    kind: crate::core::tenant::BackendKind,
) {
    use crate::sql::schema_alias::{test_rule, NoTenant, SchemaAliasRule};
    let r = Scratch::create(admin, "alr").await;
    let rule = test_rule::warehouse(NoTenant::Error).await;
    let hex = format!("{:012x}", u64::from(std::process::id()) * 1000 + 700);
    let (own, dw, wh) = (
        format!("app_{hex}_web"),
        format!("app_{hex}_dw"),
        format!("app_{hex}_wh"),
    );
    let a = Pool::connect(admin).await.unwrap();
    let d = a.dialect();
    let force = if kind == crate::core::tenant::BackendKind::Postgres {
        " WITH (FORCE)"
    } else {
        ""
    };
    let drop_all = || async {
        for n in [&own, &dw, &wh] {
            let sql = format!("DROP DATABASE IF EXISTS {}{force}", d.quote_ident(n));
            raw_execute_pool(&sql, Vec::new(), &a).await.unwrap();
        }
    };
    drop_all().await;
    let sql = format!("CREATE DATABASE {}", d.quote_ident(&own));
    raw_execute_pool(&sql, Vec::new(), &a).await.unwrap();
    let (base, _) = admin.rsplit_once('/').unwrap();
    let tenant_url = format!("{base}/{own}");

    let raw = rustango::sql::DbPool::<DB>::connect(&r.url).await.unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &r.url, &FleetOptions::default())
        .await
        .unwrap();
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "al".into();
        o.display_name = "al".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = kind;
        o.database_url = Some(tenant_url.clone());
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&registry).await.unwrap();
    put(
        &dir,
        "0001_far",
        &file(
            "0001_far",
            &[],
            "tenant",
            json!([{"op": "create_table", "v": 2, "table": {"name": "al_far",
                "scope": "tenant", "schema": "warehouse", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        ),
    );

    let plan = plan_fleet(&pools, &dir, &r.url, &FleetOptions::default())
        .await
        .unwrap();
    let (_, tenant_plan) = plan.iter().find(|(n, _)| n == "tenant al").unwrap();
    let first = tenant_plan.as_ref().unwrap().first().cloned();
    assert_eq!(first, Some(format!("-- places: warehouse = {dw}")));
    let rep = run_fleet(&pools, &dir, &r.url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let tenant = Pool::connect(&tenant_url).await.unwrap();
    let at = |schema: Option<&str>| crate::migrate::v2::render::TableRef {
        table: "al_far".into(),
        schema: schema.map(str::to_owned),
    };
    use crate::migrate::v2::catalog::table_exists;
    assert!(table_exists(&tenant, &at(Some(&dw))).await.unwrap());
    assert!(!table_exists(&tenant, &at(None)).await.unwrap());
    use crate::sql::FetcherPool as _;
    let claimed: Vec<String> = super::super::siblings::TenantSibling::objects()
        .fetch(&registry)
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.org_slug == "al")
        .map(|c| c.physical)
        .collect();
    assert!(claimed.contains(&dw), "{claimed:?}");

    // The rule now names another sibling: refused, nothing made.
    drop(rule);
    let _rule = test_rule::install(
        SchemaAliasRule::new(
            r"^(?P<prefix>app_[0-9a-f]{12})_web$",
            NoTenant::Error,
            [("warehouse", "{prefix}_wh")],
        )
        .unwrap(),
    )
    .await;
    put(
        &dir,
        "0002_m",
        &file(
            "0002_m",
            &["0001_far"],
            "tenant",
            json!([{"op": "add_column", "v": 1, "table": "al_far",
                    "column": {"column": "m", "ty": "i32", "nullable": true}}]),
        ),
    );
    // The tenant's own run refuses it; the fleet reports that tenant failed.
    let rep = run_fleet(&pools, &dir, &r.url, &FleetOptions::default())
        .await
        .unwrap();
    let failed: Vec<_> = rep.failed().collect();
    assert_eq!(failed.len(), 1, "{rep:?}");
    let (t, err) = (failed[0], failed[0].error.as_deref().unwrap_or_default());
    assert_eq!(t.slug, "al", "{rep:?}");
    assert_eq!(t.error_class.as_deref(), Some("MV2-E036"), "{rep:?}");
    assert!(t.applied.is_empty(), "{rep:?}");
    assert!(
        err.contains(&format!("claimed as `{dw}`")) && err.contains(&format!("now gives `{wh}`")),
        "{err}"
    );
    assert!(!sibling_exists(&tenant, &wh).await, "no new sibling");
    let live = crate::migrate::v2::catalog::read_table(&tenant, &at(Some(&dw)))
        .await
        .unwrap()
        .unwrap();
    assert!(!live.columns.iter().any(|c| c.name == "m"));
    tenant.close().await;
    registry.close().await;
    drop_all().await;
    a.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_placed_table_goes_to_the_tenants_sibling_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    a_placed_table_goes_to_the_tenants_sibling::<sqlx::Postgres>(
        &admin,
        crate::core::tenant::BackendKind::Postgres,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_placed_table_goes_to_the_tenants_sibling_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("a_placed_table_goes_to_the_tenants_sibling_mysql").await
    else {
        return;
    };
    a_placed_table_goes_to_the_tenants_sibling::<sqlx::MySql>(
        &admin,
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

/// Under a separate migrator, the tenant's own login gets rows in the
/// sibling the run made, and nothing more; on Postgres it reads a shared
/// schema that exists and writes nothing there.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn a_tenant_login_gets_rows_in_its_sibling<DB: TenantDb>(
    admin: &str,
    kind: crate::core::tenant::BackendKind,
) {
    use crate::core::tenant::BackendKind;
    use crate::sql::schema_alias::{test_rule, NoTenant, SchemaAliasRule};
    let pg = kind == BackendKind::Postgres;
    let mut r = Scratch::create(admin, "alg").await;
    let hex = format!("{:012x}", u64::from(std::process::id()) * 1000 + 710);
    let (own, dw, shared) = (
        format!("app_{hex}_web"),
        format!("app_{hex}_dw"),
        format!("al_shared_{hex}"),
    );
    let _rule = test_rule::install(
        SchemaAliasRule::new(
            r"^(?P<prefix>app_[0-9a-f]{12})_web$",
            NoTenant::Error,
            [("warehouse", "{prefix}_dw"), ("lookup", shared.as_str())],
        )
        .unwrap(),
    )
    .await;
    let login = format!("rv8t_{}", std::process::id());
    r.roles.push(login.clone());
    let a = Pool::connect(admin).await.unwrap();
    let d = a.dialect();
    let force = if pg { " WITH (FORCE)" } else { "" };
    let drop_all = || async {
        for n in [&own, &dw] {
            let sql = format!("DROP DATABASE IF EXISTS {}{force}", d.quote_ident(n));
            raw_execute_pool(&sql, Vec::new(), &a).await.unwrap();
        }
    };
    drop_all().await;
    let sql = format!("CREATE DATABASE {}", d.quote_ident(&own));
    raw_execute_pool(&sql, Vec::new(), &a).await.unwrap();
    let (scheme_user, rest) = admin.split_once("://").unwrap().1.split_once('@').unwrap();
    let (mig_user, mig_pw) = scheme_user.split_once(':').unwrap();
    let host = rest.split_once('/').unwrap().0;
    let scheme = admin.split_once("://").unwrap().0;
    let tenant_url = format!("{scheme}://{login}:pw@{host}/{own}");
    let (base, _) = admin.rsplit_once('/').unwrap();
    let as_admin = Pool::connect(&format!("{base}/{own}")).await.unwrap();
    let setup: Vec<String> = if pg {
        vec![
            format!("CREATE ROLE {login} LOGIN PASSWORD 'pw'"),
            format!("REVOKE ALL ON DATABASE {own} FROM PUBLIC"),
            format!("GRANT CONNECT ON DATABASE {own} TO {login}"),
            format!("CREATE SCHEMA {shared}"),
            format!("CREATE TABLE {shared}.lk (id int)"),
            format!("INSERT INTO {shared}.lk VALUES (1)"),
        ]
    } else {
        vec![format!("CREATE USER '{login}'@'%' IDENTIFIED BY 'pw'")]
    };
    for sql in &setup {
        raw_execute_pool(sql, Vec::new(), &as_admin).await.unwrap();
    }

    let raw = rustango::sql::DbPool::<DB>::connect(&r.url).await.unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let fo = FleetOptions {
        migrator: Some(MigratorLogin {
            user: mig_user.to_owned(),
            password: mig_pw.to_owned(),
        }),
        ..FleetOptions::default()
    };
    run_fleet(&pools, &dir, &r.url, &fo).await.unwrap();
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "alg".into();
        o.display_name = "alg".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = kind;
        o.database_url = Some(tenant_url.clone());
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&registry).await.unwrap();
    put(
        &dir,
        "0001_far",
        &file(
            "0001_far",
            &[],
            "tenant",
            json!([{"op": "create_table", "v": 2, "table": {"name": "al_far",
                "scope": "tenant", "schema": "warehouse", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        ),
    );
    let rep = run_fleet(&pools, &dir, &r.url, &fo).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");

    let tenant = Pool::connect(&tenant_url).await.unwrap();
    let far = format!("{}.al_far", d.quote_ident(&dw));
    raw_execute_pool(
        &format!("INSERT INTO {far} (id) VALUES (1)"),
        Vec::new(),
        &tenant,
    )
    .await
    .expect("the tenant login writes rows in its sibling");
    assert_eq!(
        count(&tenant, &format!("SELECT COUNT(*) FROM {far}")).await,
        1
    );
    let planted = format!("CREATE TABLE {}.planted (id int)", d.quote_ident(&dw));
    let e = raw_execute_pool(&planted, Vec::new(), &tenant)
        .await
        .expect_err("rows only");
    assert!(e.to_string().contains("denied"), "{e}");
    if pg {
        assert_eq!(
            count(&tenant, &format!("SELECT COUNT(*) FROM {shared}.lk")).await,
            1
        );
        let e = raw_execute_pool(
            &format!("INSERT INTO {shared}.lk VALUES (2)"),
            Vec::new(),
            &tenant,
        )
        .await
        .expect_err("a shared schema is read-only");
        assert!(e.to_string().contains("denied"), "{e}");
    }
    tenant.close().await;
    as_admin.close().await;
    registry.close().await;
    drop_all().await;
    a.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_tenant_login_gets_rows_in_its_sibling_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    a_tenant_login_gets_rows_in_its_sibling::<sqlx::Postgres>(
        &admin,
        crate::core::tenant::BackendKind::Postgres,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_tenant_login_gets_rows_in_its_sibling_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("a_tenant_login_gets_rows_in_its_sibling_mysql").await
    else {
        return;
    };
    a_tenant_login_gets_rows_in_its_sibling::<sqlx::MySql>(
        &admin,
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

/// Under tenancy with no rule a placed tenant table is refused: every
/// tenant would share one literal schema, here one that exists.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_placed_table_without_a_rule_is_refused_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let _norule = crate::sql::schema_alias::test_rule::LOCK.lock().await;
    let (r, t) = (
        Scratch::create(&admin, "anr").await,
        Scratch::create(&admin, "ant").await,
    );
    let tenant = Pool::connect(&t.url).await.unwrap();
    raw_execute_pool("CREATE SCHEMA warehouse", Vec::new(), &tenant)
        .await
        .unwrap();
    let raw = crate::sql::PgPool::connect(&r.url).await.unwrap();
    let registry: Pool = raw.clone().into();
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &r.url, &FleetOptions::default())
        .await
        .unwrap();
    let mut org = crate::testkit::org_with(|o| {
        o.id = crate::sql::Auto::default();
        o.slug = "anr".into();
        o.display_name = "anr".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = crate::core::tenant::BackendKind::Postgres;
        o.database_url = Some(t.url.clone());
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(&registry).await.unwrap();
    put(
        &dir,
        "0001_far",
        &file(
            "0001_far",
            &[],
            "tenant",
            json!([{"op": "create_table", "v": 2, "table": {"name": "al_far",
                "scope": "tenant", "schema": "warehouse", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        ),
    );
    // Refused before the run, or as the tenant's failure.
    let msg = match run_fleet(&pools, &dir, &r.url, &FleetOptions::default()).await {
        Err(e) => e.to_string(),
        Ok(rep) => format!(
            "{:?}",
            rep.failed()
                .filter_map(|o| o.error.clone())
                .collect::<Vec<_>>()
        ),
    };
    assert!(msg.contains("[tenancy.schema_aliases]"), "{msg}");
    assert_eq!(
        count(
            &tenant,
            "SELECT COUNT(*) FROM pg_tables WHERE schemaname = 'warehouse' AND tablename = 'al_far'"
        )
        .await,
        0
    );
    tenant.close().await;
    registry.close().await;
}

// ---- Kubernetes readiness ----

/// The state of fleet record `run_id`.
#[cfg(any(feature = "postgres", feature = "sqlite"))]
async fn fleet_state(reg: &Pool, run_id: &str) -> String {
    let sql = format!(
        "SELECT state FROM {} WHERE run_id = '{run_id}'",
        crate::migrate::v2::ledger::FLEET_RUNS
    );
    let r: Vec<(String,)> = raw_query_pool(&sql, Vec::new(), reg).await.unwrap();
    r[0].0.clone()
}

/// A fleet record of another plan left `running` by a killed fleet Job:
/// a fresh heartbeat (it may still run) refuses; once its heartbeat is
/// older than `stale_after` the next fleet takes it over and runs.
#[cfg(any(feature = "postgres", feature = "sqlite"))]
async fn a_dead_fleet_record_is_taken_over<F, Fut>(reg: &Pool, fleet: F) -> bool
where
    F: Fn(FleetOptions) -> Fut,
    Fut: std::future::Future<Output = Result<FleetReport, TenancyError>>,
{
    use crate::migrate::v2::ledger::FLEET_RUNS;
    let ago = |secs: i64| match reg.dialect().kind() {
        crate::sql::DialectKind::Postgres => format!("now() - interval '{secs} seconds'"),
        crate::sql::DialectKind::Mysql => {
            format!("UTC_TIMESTAMP(6) - INTERVAL {secs} SECOND")
        }
        _ => format!("datetime('now', '-{secs} seconds')"),
    };
    raw_execute_pool(
        &format!(
            "INSERT INTO {FLEET_RUNS} (run_id, direction, plan_hash, state, heartbeat_at, \
             started_at) VALUES ('killed', 'up', 'an-older-plan', 'running', {}, {})",
            ago(0),
            ago(0)
        ),
        Vec::new(),
        reg,
    )
    .await
    .unwrap();
    let fo = || FleetOptions {
        stale_after: Some(std::time::Duration::from_secs(3)),
        ..FleetOptions::default()
    };
    let e = fleet(fo()).await.expect_err("a live record blocks");
    assert!(e.to_string().contains("may still run"), "{e}");
    assert_eq!(fleet_state(reg, "killed").await, "running");
    raw_execute_pool(
        &format!(
            "UPDATE {FLEET_RUNS} SET heartbeat_at = {} WHERE run_id = 'killed'",
            ago(3600)
        ),
        Vec::new(),
        reg,
    )
    .await
    .unwrap();
    fleet(fo()).await.unwrap();
    assert_eq!(fleet_state(reg, "killed").await, "taken_over");
    true
}

/// The first heartbeat has landed when the work ends, however short. Left
/// behind, it could land later and make a dead run's record look alive.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_short_fleet_leaves_no_heartbeat_behind() {
    use crate::migrate::v2::ledger::{fleet_stale, FLEET_RUNS};
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    let sql = format!(
        "INSERT INTO {FLEET_RUNS} (run_id, direction, plan_hash, state, heartbeat_at, started_at) \
         VALUES ('old', 'up', 'p', 'running', '2000-01-01 00:00:00', '2000-01-01 00:00:00')"
    );
    raw_execute_pool(&sql, Vec::new(), &f.registry)
        .await
        .unwrap();
    beating(&f.registry, None, std::future::ready(())).await;
    let stale = fleet_stale(&f.registry, std::time::Duration::from_secs(60)).await;
    assert_eq!(stale.unwrap(), None);
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_dead_fleet_record_is_taken_over_pg() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("takeover").await else {
        return;
    };
    f.with_orgs(&["t1"]).await;
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    let (reg, f) = (f.registry(), &f);
    assert!(a_dead_fleet_record_is_taken_over(&reg, |fo| async move { f.fleet(&fo).await }).await);
    assert!(exists_in(&reg, "s_t1", "items").await);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_dead_fleet_record_is_taken_over_sqlite() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    put(
        &f.dir(),
        "0001_x",
        &file("0001_x", &[], "tenant", lite_table("x1")),
    );
    let (reg, f) = (f.registry.clone(), &f);
    assert!(a_dead_fleet_record_is_taken_over(&reg, |fo| async move { f.fleet(&fo).await }).await);
    assert!(f.tenant_has("t1.db", "x1").await);
}

/// Boot wait mode under tenancy: a tenant behind this binary's head holds
/// the gate; once another process ran the fleet, nothing is behind.
#[cfg(all(feature = "sqlite", feature = "manage"))]
#[tokio::test]
async fn fleet_behind_names_each_tenant_until_the_fleet_ran() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    put(
        &f.dir(),
        "0001_x",
        &file("0001_x", &[], "tenant", lite_table("x1")),
    );
    let fo = FleetOptions::default();
    let behind = fleet_behind(&f.pools, &f.dir(), &f.registry_url, &fo)
        .await
        .unwrap();
    assert_eq!(behind, ["t1"]);
    assert!(!f.tenant_has("t1.db", "x1").await, "the wait migrated");
    f.fleet(&fo).await.unwrap();
    let behind = fleet_behind(&f.pools, &f.dir(), &f.registry_url, &fo)
        .await
        .unwrap();
    assert!(behind.is_empty(), "{behind:?}");
}

/// The through-model project of `run::live_tests` as a tenant file.
fn make_through_models(dir: &Path) {
    use crate::core::Model as _;
    use crate::migrate::v2::run::live_tests::{MtPost, MtPostTag, MtTag};
    use crate::migrate::v2::state::Backend;
    let models = crate::migrate::SchemaSnapshot::from_models(&[
        MtTag::SCHEMA,
        MtPost::SCHEMA,
        MtPostTag::SCHEMA,
    ]);
    let o = crate::migrate::v2::make::MakeOptions {
        backends: vec![Backend::Postgres, Backend::Mysql, Backend::Sqlite],
        tenancy: true,
        ..Default::default()
    };
    crate::migrate::v2::make::make(dir, dir, &models, &o)
        .unwrap()
        .unwrap();
}

/// A post with one tag linked through the model, on `pool`.
async fn link_one(pool: &Pool) {
    use crate::migrate::v2::run::live_tests::{MtPost, MtTag};
    let mut post = MtPost {
        id: crate::sql::Auto::default(),
        title: "p".into(),
    };
    post.insert(pool).await.unwrap();
    let mut tag = MtTag {
        id: crate::sql::Auto::default(),
        name: "t".into(),
    };
    tag.insert(pool).await.unwrap();
    post.tags_m2m()
        .add(*tag.id.get().unwrap(), pool)
        .await
        .unwrap();
}

/// Schema mode: a through model's table is made in each tenant schema and
/// the manager on a tenant's pool writes only there.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_tenants_keep_their_through_rows() {
    let _g = serial().lock().await;
    let Some(f) = PgFleet::new("through").await else {
        return;
    };
    f.with_orgs(&["t1", "t2"]).await;
    make_through_models(&f.dir());
    let rep = f.fleet(&FleetOptions::default()).await.unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let t1 = target(&f.pools(), &f.org("t1").await, &f.db.url)
        .await
        .unwrap();
    link_one(&t1.pool().await).await;
    let reg = f.registry();
    assert_eq!(
        count(&reg, "SELECT COUNT(*) FROM s_t1.mt_post_tag").await,
        1
    );
    assert_eq!(
        count(&reg, "SELECT COUNT(*) FROM s_t2.mt_post_tag").await,
        0
    );
    assert!(!exists_in(&reg, "public", "mt_post_tag").await);
}

/// Database mode: the same, one database per tenant.
async fn db_tenants_keep_their_through_rows<DB: TenantDb>(
    registry_url: String,
    tenants: [String; 2],
    kind: crate::core::tenant::BackendKind,
) {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    let raw = rustango::sql::DbPool::<DB>::connect(&registry_url)
        .await
        .unwrap();
    let registry = DB::into_pool(raw.clone());
    let pools = TenantPools::new(raw);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    for (i, url) in tenants.iter().enumerate() {
        let slug = format!("m{i}");
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::default();
            o.slug = slug.clone();
            o.display_name = slug.clone();
            o.storage_mode = StorageMode::Database;
            o.backend_kind = kind;
            o.database_url = Some(url.clone());
            o.schema_name = None;
            o.host_pattern = None;
            o.port = None;
            o.path_prefix = None;
        });
        org.insert(&registry).await.unwrap();
    }
    make_through_models(&dir);
    let rep = run_fleet(&pools, &dir, &registry_url, &FleetOptions::default())
        .await
        .unwrap();
    assert_eq!(rep.failed().count(), 0, "{rep:?}");
    let m0 = Org::objects()
        .where_(Org::slug.eq("m0".to_owned()))
        .fetch(&registry)
        .await
        .unwrap()
        .remove(0);
    let t0 = target(&pools, &m0, &registry_url).await.unwrap();
    let step = t0.pool().await;
    link_one(&step).await;
    step.close().await;
    let mut seen = Vec::new();
    for url in &tenants {
        let c = Pool::connect(url).await.unwrap();
        seen.push(count(&c, "SELECT COUNT(*) FROM mt_post_tag").await);
        c.close().await;
    }
    assert_eq!(seen, [1, 0]);
    assert!(
        crate::migrate::v2::catalog::read_table(&registry, "mt_post_tag")
            .await
            .unwrap()
            .is_none(),
        "nothing of the tenants' reached the registry"
    );
    registry.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn db_tenants_keep_their_through_rows_postgres() {
    let _g = serial().lock().await;
    let Some(admin) = crate::testkit::matrix::live_url("DATABASE_URL", "postgres") else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "thr").await,
        Scratch::create(&admin, "tha").await,
        Scratch::create(&admin, "thb").await,
    );
    db_tenants_keep_their_through_rows::<sqlx::Postgres>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::Postgres,
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn db_tenants_keep_their_through_rows_mysql() {
    let _g = serial().lock().await;
    let Some(admin) = engine_mysql_url("db_tenants_keep_their_through_rows_mysql").await else {
        return;
    };
    let (r, a, b) = (
        Scratch::create(&admin, "thr").await,
        Scratch::create(&admin, "tha").await,
        Scratch::create(&admin, "thb").await,
    );
    db_tenants_keep_their_through_rows::<sqlx::MySql>(
        r.url.clone(),
        [a.url.clone(), b.url.clone()],
        crate::core::tenant::BackendKind::MySql,
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn db_tenants_keep_their_through_rows_sqlite() {
    let _g = serial().lock().await;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite:{}?mode=rwc", dir.path().join(n).display());
    db_tenants_keep_their_through_rows::<sqlx::Sqlite>(
        url("registry.db"),
        [url("a.db"), url("b.db")],
        crate::core::tenant::BackendKind::Sqlite,
    )
    .await;
}

#[cfg(feature = "sqlite")]
impl LiteFleet {
    /// `manage <args>`: its output, or its error with the output.
    async fn cli(&self, args: &[&str]) -> Result<String, String> {
        let (r, out) = tenancy_cli_out(&self.pools, &self.registry_url, &self.dir(), args).await;
        match r {
            Ok(()) => Ok(out),
            Err(e) => Err(format!("{e}\n{out}")),
        }
    }
}

/// A fresh tenant installs every file in one go, also with `--phase expand`,
/// and its plan says so.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_fleet_plan_shows_a_fresh_tenants_install() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    expand_then_contract(&f.dir(), &[]);
    let run = ["dbmigrate", "apply", "--phase", "expand"];
    let out = f.cli(&[&run[..], &["--plan"]].concat()).await.unwrap();
    assert!(out.contains("e1") && out.contains("c1"), "{out}");
    assert!(!f.tenant_has("t1.db", "e1").await, "a plan wrote");
    f.cli(&run).await.unwrap();
    for t in ["e1", "c1"] {
        assert!(f.tenant_has("t1.db", t).await, "{t}");
    }
}

/// `apply --plan` counts the registry's own pending files, so a tenant file
/// that requires one of them is planned, as the run would apply it.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_fleet_plan_counts_the_registry_files_before_the_tenants() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    let mut reg = lite_table("reg_one");
    reg[0]["table"]["scope"] = json!("registry");
    put(
        &f.dir(),
        "0001_reg",
        &file("0001_reg", &[], "registry", reg),
    );
    let mut t = file("0001_items", &[], "tenant", items());
    t["requires"] = json!(["registry:0001_reg"]);
    put(&f.dir(), "0001_items", &t);
    let out = f.cli(&["dbmigrate", "apply", "--plan"]).await.unwrap();
    assert!(out.contains("reg_one") && out.contains("items"), "{out}");
    assert!(!f.tenant_has("t1.db", "items").await, "a plan wrote");
    f.cli(&["dbmigrate", "apply"]).await.unwrap();
    assert!(f.tenant_has("t1.db", "items").await);
}

/// `--tenant` and `--registry` run one database, and `--accept-drift` needs
/// one of them; an unknown tenant is refused.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn apply_runs_one_database_when_told() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    for (slug, db) in [("t1", "t1.db"), ("t2", "t2.db")] {
        f.add(slug, &f.url(db), true).await;
    }
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    for (args, want) in [
        (
            &["--accept-drift", "why"][..],
            "--tenant <slug> or --registry",
        ),
        (&["--tenant", "nope"], "no such tenant"),
        (&["--tenant", "t1", "--registry"], "pick one"),
    ] {
        let e = f
            .cli(&[&["dbmigrate", "apply"], args].concat())
            .await
            .expect_err(&args.join(" "));
        assert!(e.contains(want), "{args:?}: {e}");
    }
    f.cli(&["dbmigrate", "apply", "--registry"]).await.unwrap();
    assert!(!f.tenant_has("t1.db", "items").await);
    f.cli(&["dbmigrate", "apply", "--tenant", "t1"])
        .await
        .unwrap();
    assert!(f.tenant_has("t1.db", "items").await);
    assert!(
        !f.tenant_has("t2.db", "items").await,
        "the other tenant ran"
    );
}

/// A half done step whose code changed goes on with the flag its refusal
/// names, and the tenants with nothing to accept are no obstacle.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_fleet_takes_the_step_change_flag_its_error_names() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    f.add("t2", &f.url("t2.db"), true).await;
    let steps = |id: &str, parents: &[&str], op: Value| {
        let mut v = file(id, parents, "tenant", json!([op]));
        v["app"] = json!("steps");
        put(&f.dir(), id, &v);
    };
    steps(
        "0001_users",
        &[],
        json!({"op": "create_table", "v": 1, "table": {"name": "st_user", "scope": "tenant",
            "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false},
                {"column": "name", "ty": "string", "max_length": 20, "nullable": true},
                {"column": "greeting", "ty": "string", "max_length": 20, "nullable": true}]}}),
    );
    f.fleet(&FleetOptions::default()).await.unwrap();
    steps(
        "0002_step",
        &["0001_users"],
        json!({"op": "data_rust", "v": 1, "id": "greet_v1",
            "tables": {"read": ["st_user"], "write": ["st_user.greeting"]}, "down": "rust",
            "allow": [{"code": "MV2-E028", "reason": "test"}]}),
    );
    let t1 = Pool::connect(&f.url("t1.db")).await.unwrap();
    raw_execute_pool("INSERT INTO st_user (name) VALUES ('a')", Vec::new(), &t1)
        .await
        .unwrap();
    let killed = Options {
        run_as: RunAs::Tenant { own_database: true },
        crash: Some(run::Crash::AfterData(0)),
        ..Options::default()
    };
    run::migrate(&t1, &f.dir(), &killed)
        .await
        .expect_err("killed");
    Ledger::default_names()
        .event(
            &t1,
            run::STEP_HASH,
            ("steps", "0002_step"),
            None,
            "test",
            Some(&format!("greet_v1 v2:{}", "b".repeat(64))),
        )
        .await
        .unwrap();
    t1.close().await;
    let e = f.cli(&["dbmigrate", "apply"]).await.expect_err("changed");
    assert!(e.contains("--accept-step-change greet_v1"), "{e}");
    f.cli(&[
        "dbmigrate",
        "apply",
        "--accept-step-change",
        "greet_v1",
        "--reason",
        "same work",
    ])
    .await
    .unwrap();
}

/// What a run warned about names its database.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn apply_prints_each_databases_warnings() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    let mut reg = lite_table("reg_one");
    reg[0]["table"]["scope"] = json!("registry");
    put(
        &f.dir(),
        "0001_reg",
        &file("0001_reg", &[], "registry", reg),
    );
    put(
        &f.dir(),
        "0001_items",
        &file("0001_items", &[], "tenant", items()),
    );
    f.cli(&["dbmigrate", "apply"]).await.unwrap();
    // A binary without the newest files.
    for id in ["0001_reg", "0001_items"] {
        std::fs::remove_file(f.dir().join(format!("{id}.json"))).unwrap();
    }
    let out = f.cli(&["dbmigrate", "apply"]).await.unwrap();
    for (who, id) in [("registry", "0001_reg"), ("tenant t1", "0001_items")] {
        assert!(
            out.lines()
                .any(|l| l.starts_with(&format!("{who}: warning: ")) && l.contains(id)),
            "{who}: {out}"
        );
    }
}

/// The registry's ledger has no tenant files, so `check` under tenancy does
/// not call an applied one pending.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn check_does_not_ask_the_registry_about_tenant_files() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    expand_then_contract(&f.dir(), &[]);
    f.cli(&["dbmigrate", "apply"]).await.unwrap();
    let (Ok(out) | Err(out)) = f.cli(&["dbmigrate", "check"]).await;
    assert!(!out.contains("MV2-W012"), "{out}");

    // Files no tenant has yet are pending.
    put(
        &f.dir(),
        "0003_e",
        &phased("0003_e", &["0002_c"], "expand", lite_table("e2")),
    );
    put(
        &f.dir(),
        "0004_c",
        &phased("0004_c", &["0003_e"], "contract", lite_table("c2")),
    );
    let (Ok(out) | Err(out)) = f.cli(&["dbmigrate", "check"]).await;
    assert!(
        out.contains("`0004_c`") && out.contains("MV2-W012"),
        "{out}"
    );
    assert!(!out.contains("`0002_c`"), "{out}");
}

/// The tenants' `check --drift` covers the tables of every database.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn fleet_drift_covers_every_database_tables() {
    let _g = serial().lock().await;
    let f = LiteFleet::new().await;
    f.add("t1", &f.url("t1.db"), true).await;
    let mut marks = lite_table("dr_marks");
    marks[0]["table"]["scope"] = json!("every_database");
    put(
        &f.dir(),
        "0001_marks",
        &file("0001_marks", &[], "every_database", marks),
    );
    f.cli(&["dbmigrate", "apply"]).await.unwrap();
    f.cli(&["dbmigrate", "check", "--drift"]).await.unwrap();
    let t1 = Pool::connect(&f.url("t1.db")).await.unwrap();
    raw_execute_pool(
        "ALTER TABLE dr_marks ADD COLUMN stray INTEGER",
        Vec::new(),
        &t1,
    )
    .await
    .unwrap();
    t1.close().await;
    let e = f
        .cli(&["dbmigrate", "check", "--drift"])
        .await
        .expect_err("drift");
    assert!(
        e.lines()
            .any(|l| l.starts_with("tenant t1:") && l.contains("stray")),
        "{e}"
    );
}
