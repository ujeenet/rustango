//! `on_tenant_migrated`: once per tenant and run, on engine v1 and v2, in
//! schema and database mode, for a fleet run and for provisioning. A failing
//! or panicking hook fails its own tenant only, and the next run runs it again.

#![cfg(all(
    feature = "tenancy",
    feature = "manage",
    feature = "testkit",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rustango::auth::permissions::Role;
use rustango::core::tenant::{BackendKind, Org, StorageMode};
use rustango::manage::Cli;
use rustango::sql::{CounterPool as _, Pool};
use rustango::tenancy::manage::api::{create_tenant, CreateTenantOpts};
use rustango::tenancy::{migrate_tenants, MigrateOptions, TenantDb, TenantMigrated, TenantPools};
use rustango::testkit::matrix::{live_url, ScratchDb};

type HookResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// The cases set `DATABASE_URL` and the login secret.
fn env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Engine {
    V1,
    V2,
}

impl Engine {
    /// A project with one tenant table, `hook_t`.
    fn project(self, tmp: &Path) -> PathBuf {
        let dir = tmp.join("app").join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        self.write(
            &dir,
            "0001_t",
            None,
            "CREATE TABLE hook_t (id INT)",
            serde_json::json!([{"op": "create_table", "v": 1,
                "table": {"name": "hook_t", "scope": "tenant", "fields": [
                    {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        );
        dir
    }

    fn write(self, dir: &Path, id: &str, parent: Option<&str>, sql: &str, v2: serde_json::Value) {
        use rustango::migrate::{DataOp, Migration, MigrationScope, Operation};
        let path = dir.join(format!("{id}.json"));
        match self {
            Engine::V1 => rustango::migrate::file::write(
                &path,
                &Migration {
                    name: id.into(),
                    created_at: "2026-12-20T00:00:00Z".into(),
                    prev: parent.map(Into::into),
                    atomic: true,
                    scope: MigrationScope::Tenant,
                    replaces: Vec::new(),
                    merges: Vec::new(),
                    snapshot: Default::default(),
                    forward: vec![Operation::Data(DataOp {
                        sql: sql.into(),
                        reverse_sql: None,
                        reversible: false,
                    })],
                },
            )
            .unwrap(),
            Engine::V2 => {
                let file = serde_json::json!({"engine": 2, "format": 1, "id": id, "app": "project",
                    "parents": parent.map_or_else(Vec::new, |p| vec![p]), "target": "tenant",
                    "operations": v2});
                std::fs::write(path, file.to_string()).unwrap();
            }
        }
    }

    /// The manage command that migrates the fleet.
    fn apply(self) -> Vec<String> {
        let argv: &[&str] = match self {
            Engine::V1 => &["migrate"],
            Engine::V2 => &["dbmigrate", "apply"],
        };
        argv.iter().map(|s| (*s).to_owned()).collect()
    }
}

/// What the hook does on one tenant.
#[derive(Clone, Copy, PartialEq)]
enum Act {
    Fail,
    Panic,
}

/// The hook under test: logs its tenant and how much was applied, adds one
/// role by name, then does what `act` says for a tenant.
#[derive(Clone, Default)]
struct Hook {
    seen: Arc<Mutex<Vec<(String, usize)>>>,
    act: Arc<Mutex<Option<(String, Act)>>>,
}

impl Hook {
    async fn run(self, t: TenantMigrated) -> HookResult {
        let slug = t.org().slug.clone();
        self.seen
            .lock()
            .unwrap()
            .push((slug.clone(), t.applied().len()));
        let starters = Role::objects().filter("name", "starter".to_owned());
        if starters.count(t.pool()).await? == 0 {
            let mut role = Role {
                id: rustango::sql::Auto::default(),
                name: "starter".into(),
                description: slug.clone(),
                data: serde_json::json!({}),
                managed: false,
            };
            role.insert(t.pool()).await?;
        }
        let act = self.act.lock().unwrap().clone();
        match act {
            Some((s, Act::Fail)) if s == slug => Err("boom".into()),
            Some((s, Act::Panic)) if s == slug => panic!("hook exploded"),
            _ => Ok(()),
        }
    }

    fn act(&self, slug: &str, act: Act) {
        *self.act.lock().unwrap() = Some((slug.to_owned(), act));
    }

    fn behave(&self) {
        *self.act.lock().unwrap() = None;
    }

    /// The tenants seen since the last call, by slug, and whether the run applied anything.
    fn take(&self) -> Vec<(String, bool)> {
        let mut seen = std::mem::take(&mut *self.seen.lock().unwrap());
        seen.sort();
        seen.into_iter().map(|(s, n)| (s, n > 0)).collect()
    }
}

struct Env {
    url: String,
    admin: Option<String>,
    mode: StorageMode,
    kind: BackendKind,
    tmp: tempfile::TempDir,
    dbs: Vec<ScratchDb>,
}

impl Env {
    async fn new(kind: BackendKind, mode: StorageMode) -> Option<Self> {
        let admin = match kind {
            BackendKind::Postgres => Some(live_url("DATABASE_URL", "postgres")?),
            BackendKind::MySql => Some(live_url("MYSQL_TEST_URL", "mysql")?),
            _ => None,
        };
        let mut env = Self {
            url: String::new(),
            admin,
            mode,
            kind,
            tmp: tempfile::tempdir().unwrap(),
            dbs: Vec::new(),
        };
        env.url = env.database("reg").await;
        Some(env)
    }

    async fn database(&mut self, name: &str) -> String {
        match &self.admin {
            Some(admin) => {
                let db = ScratchDb::create(admin, &format!("rgo_hook_{name}")).await;
                let url = db.url().to_owned();
                self.dbs.push(db);
                url
            }
            None => format!(
                "sqlite://{}?mode=rwc",
                self.tmp.path().join(format!("{name}.db")).display()
            ),
        }
    }

    async fn opts(&mut self, slug: &str) -> CreateTenantOpts {
        let opts = CreateTenantOpts::default().with_mode(self.mode);
        let opts = if self.mode == StorageMode::Schema {
            opts.with_schema_name(Some(slug.replace('-', "_")))
        } else {
            opts.with_database_url(Some(self.database(slug).await))
        };
        rustango::testkit::routed_opts(slug, opts)
    }

    /// An active org row with storage of its own, not migrated.
    async fn org(&mut self, registry: &Pool, slug: &str) -> Org {
        let opts = self.opts(slug).await;
        let mut org = Org::new(slug);
        org.storage_mode = self.mode;
        org.backend_kind = self.kind;
        org.database_url = opts.database_url;
        org.schema_name = opts.schema_name;
        org.host_pattern = opts.host_pattern;
        org.insert(registry).await.unwrap();
        org
    }
}

/// How many starter roles `org` has.
async fn starters<DB: TenantDb>(registry: &Pool, org: &Org) -> i64 {
    let pools = TenantPools::<DB>::with_registry(registry.clone());
    let pool = pools.ddl_pool(org).await.expect("tenant pool");
    Role::objects()
        .filter("name", "starter".to_owned())
        .count(&pool)
        .await
        .expect("roles")
}

async fn case<DB: TenantDb>(engine: Engine, kind: BackendKind, mode: StorageMode) {
    let _env = env_lock().lock().await;
    std::env::set_var(
        "RUSTANGO_TENANT_ROLE_SECRET",
        "c2VydmVyLXRlbmFudC10cmktbG9naW4tc2VjcmV0LTAx",
    );
    let Some(mut env) = Env::new(kind, mode).await else {
        return;
    };
    let dir = engine.project(env.tmp.path());
    let url = env.url.clone();
    let registry = Pool::connect(&url).await.expect("registry");
    // MariaDB refuses engine v2; engine v1 still runs there.
    if matches!(engine, Engine::V2)
        && rustango::testkit::matrix::Needs::EngineV2
            .unmet(&registry, "tenant_migrated_hook_tri (engine v2)")
            .await
    {
        return;
    }
    let hook = Hook::default();
    let pools = {
        let hook = hook.clone();
        TenantPools::<DB>::with_registry(registry.clone())
            .on_tenant_migrated(move |t| hook.clone().run(t))
    };
    let fleet = async || {
        let opts = MigrateOptions::new().registry_url(url.clone());
        let report = migrate_tenants(&pools, &dir, opts).await.expect("fleet");
        let errors: Vec<(String, Option<String>)> = report
            .tenants
            .iter()
            .map(|t| (t.slug.clone(), t.error.as_ref().map(ToString::to_string)))
            .collect();
        errors
    };
    // The registry is no tenant: no hook.
    fleet().await;
    assert_eq!(hook.take(), []);

    let pid = std::process::id();
    let (a, b, c) = (format!("ha{pid}"), format!("hb{pid}"), format!("hc{pid}"));
    let (org_a, org_b) = (env.org(&registry, &a).await, env.org(&registry, &b).await);

    // The first tenant's hook fails: it is named, its migrations stay, B goes on.
    hook.act(&a, Act::Fail);
    let errors = fleet().await;
    assert_eq!(hook.take(), [(a.clone(), true), (b.clone(), true)]);
    assert_eq!(errors[1], (b.clone(), None));
    let e = errors[0].1.as_deref().expect("A failed");
    assert!(
        e.contains("on_tenant_migrated hook failed: boom")
            && e.contains(&a)
            && e.contains("were applied"),
        "{e}"
    );

    // The next run has nothing to apply and runs both again; a panic fails one.
    hook.act(&b, Act::Panic);
    let errors = fleet().await;
    assert_eq!(hook.take(), [(a.clone(), false), (b.clone(), false)]);
    assert_eq!(errors[0], (a.clone(), None));
    let e = errors[1].1.as_deref().expect("B failed");
    assert!(e.contains("it panicked: hook exploded"), "{e}");
    if engine == Engine::V2 {
        // As after a failed migration: B is in maintenance until a run succeeds.
        let served = TenantPools::<DB>::with_registry(registry.clone());
        let sweep =
            rustango::tenancy::for_each_tenant(&served, |_, _| async { HookResult::Ok(()) })
                .await
                .unwrap();
        assert_eq!(sweep.errors().map(|(s, _)| s).collect::<Vec<_>>(), [&b]);
    }

    // The command line runs it too, and fails with it.
    std::env::set_var("DATABASE_URL", &url);
    let cli = || {
        let hook = hook.clone();
        Cli::new()
            .tenancy()
            .migrations_dir(&dir)
            .on_tenant_migrated(move |t| hook.clone().run(t))
            .run_with_args(engine.apply())
    };
    cli().await.expect_err("B's hook panics");
    assert_eq!(hook.take(), [(a.clone(), false), (b.clone(), false)]);
    hook.behave();
    cli().await.expect("every hook works");
    assert_eq!(hook.take(), [(a.clone(), false), (b.clone(), false)]);
    assert_eq!(starters::<DB>(&registry, &org_a).await, 1);
    assert_eq!(starters::<DB>(&registry, &org_b).await, 1);

    // A tenant whose migrations fail gets no hook.
    engine.write(
        &dir,
        "0002_bad",
        Some("0001_t"),
        "INSERT INTO no_such_table (id) VALUES (1)",
        serde_json::json!([{"op": "data_sql", "v": 1, "id": "bad_v1",
            "tables": {"write": ["hook_t"]},
            "up": {"any": "INSERT INTO {{t:hook_t}} ({{c:id}}) VALUES (NULL), (NULL), ('x')"},
            "down": {"any": "DELETE FROM {{t:hook_t}}"}}]),
    );
    let errors = fleet().await;
    assert!(errors.iter().all(|(_, e)| e.is_some()), "{errors:?}");
    assert_eq!(hook.take(), []);
    std::fs::remove_file(dir.join("0002_bad.json")).unwrap();

    // A new tenant: the hook runs inside provisioning, whose failure it is.
    let opts = env.opts(&c).await;
    hook.act(&c, Act::Fail);
    let create = async |opts| create_tenant(&pools, &url, &dir, &c, opts).await;
    let e = create(opts).await.expect_err("C's hook fails").to_string();
    assert!(e.contains("on_tenant_migrated hook failed"), "{e}");
    assert_eq!(hook.take(), [(c.clone(), true)]);
    let live = Org::objects().filter("active", true);
    assert_eq!(live.count(&registry).await.unwrap(), 2, "C went live");
    hook.behave();
    let d = format!("hd{pid}");
    let opts = env.opts(&d).await;
    let org = create_tenant(&pools, &url, &dir, &d, opts)
        .await
        .expect("D is provisioned");
    assert_eq!(hook.take(), [(d, true)]);
    assert_eq!(starters::<DB>(&registry, &org).await, 1);
}

macro_rules! cases {
    ($($feature:literal, $db:ty, $kind:ident, $mode:ident, $v1:ident, $v2:ident;)*) => {$(
        #[cfg(feature = $feature)]
        #[tokio::test]
        async fn $v1() {
            case::<$db>(Engine::V1, BackendKind::$kind, StorageMode::$mode).await;
        }

        #[cfg(feature = $feature)]
        #[tokio::test]
        async fn $v2() {
            case::<$db>(Engine::V2, BackendKind::$kind, StorageMode::$mode).await;
        }
    )*};
}

cases! {
    "sqlite", rustango::sql::sqlx::Sqlite, Sqlite, Database, sqlite_v1, sqlite_v2;
    "mysql", rustango::sql::sqlx::MySql, MySql, Database, mysql_v1, mysql_v2;
    "postgres", rustango::sql::sqlx::Postgres, Postgres, Database, postgres_db_v1, postgres_db_v2;
    "postgres", rustango::sql::sqlx::Postgres, Postgres, Schema, postgres_schema_v1, postgres_schema_v2;
}

/// The typed error, for code that tells a hook failure from a migration's.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn one_tenant_reports_the_typed_error() {
    let _env = env_lock().lock().await;
    let mut env = Env::new(BackendKind::Sqlite, StorageMode::Database)
        .await
        .unwrap();
    let dir = Engine::V1.project(env.tmp.path());
    let registry = Pool::connect(&env.url).await.unwrap();
    let pools = TenantPools::<rustango::sql::sqlx::Sqlite>::with_registry(registry.clone())
        .on_tenant_migrated(|_| async { Err("boom".into()) });
    migrate_tenants(&pools, &dir, MigrateOptions::new())
        .await
        .unwrap();
    let org = env.org(&registry, "typed").await;
    let e = rustango::tenancy::migrate_one_tenant(&pools, &org, &dir, &env.url, None)
        .await
        .expect_err("the hook fails");
    assert!(
        matches!(&e, rustango::tenancy::TenancyError::MigratedHook { slug, applied, reason, .. }
            if slug == "typed" && *applied > 0 && reason == "boom"),
        "{e:?}"
    );
}

/// Without tenancy the hook would never run: refused.
#[tokio::test]
async fn a_single_database_app_is_refused() {
    let e = Cli::new()
        .on_tenant_migrated(|_| async { Ok(()) })
        .run_with_args(vec!["check".into()])
        .await
        .expect_err("no tenants");
    assert!(e.to_string().contains("needs .tenancy()"), "{e}");
}
