//! Tenancy manage verbs and `api::create_tenant`, on every registry backend.
//! Each scenario gets a scratch registry, so no rows outlive it.

#![cfg(all(feature = "tenancy", feature = "testkit", feature = "sqlite"))]
#![recursion_limit = "256"]

use rustango::auth::User;
#[cfg(feature = "casts")]
use rustango::core::{BulkInsertQuery, Model};
use rustango::migrate::MigrationScope::{Registry, Tenant};
use rustango::migrate::{file, DataOp, Migration, MigrationScope, Operation};
use rustango::orm::audit::AuditLog;
#[cfg(feature = "casts")]
use rustango::orm::casts::{Cast, EncryptedString};
#[cfg(feature = "casts")]
use rustango::sql::Auto;
use rustango::tenancy::provision_store::ProvisioningRun;
use std::any::Any;
use std::collections::HashSet;
#[cfg(unix)]
use std::fs::Permissions;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
#[cfg(feature = "postgres")]
use std::time::Duration;
use std::time::Instant;
use std::{env, fs};

use rustango::core::tenant::{BackendKind, Org, StorageMode};
use rustango::core::{Column as _, SqlValue, TextEnum as _};
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::manage::api::{create_tenant, create_tenant_if_missing, CreateTenantOpts};
use rustango::tenancy::provision::{provision_tenant, ProvisionOutcome, ProvisionRequest};
use rustango::tenancy::{manage, provision, OrgHost, TenancyError, TenantPools};
use rustango::{migrate, sql, testkit, tri_dialect_test};

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;

/// Run `$body` with `$p` bound to a typed `TenantPools` over `$pool`.
macro_rules! typed {
    ($pool:expr, $p:ident => $body:expr) => {
        match $pool.clone() {
            #[cfg(feature = "postgres")]
            Pool::Postgres(x) => {
                let $p = TenantPools::new(x);
                $body
            }
            #[cfg(feature = "mysql")]
            Pool::Mysql(x) => {
                let $p = TenantPools::new(x);
                $body
            }
            Pool::Sqlite(x) => {
                let $p = TenantPools::new(x);
                $body
            }
            _ => unreachable!("unhandled variant"),
        }
    };
}

/// The macro's pool only picks the backend; every scenario builds an [`Env`].
async fn setup(_: &Pool) {}

struct Env {
    url: String,
    registry: Pool,
    tmp: tempfile::TempDir,
    // Dropped last: each removes a scratch database.
    #[allow(dead_code)]
    guards: Vec<Box<dyn Any>>,
}

impl Env {
    async fn new(backend: &Pool) -> Self {
        let env = Self::bare(backend).await;
        testkit::migrate_framework(&env.registry)
            .await
            .expect("framework tables");
        env
    }

    /// A registry with no framework tables yet: what `migrate` meets first.
    async fn bare(backend: &Pool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg_attr(not(any(feature = "postgres", feature = "mysql")), allow(unused_mut))]
        let mut guards: Vec<Box<dyn Any>> = Vec::new();
        let url = match backend {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => scratch(&mut guards, "DATABASE_URL").await,
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => scratch(&mut guards, "MYSQL_TEST_URL").await,
            Pool::Sqlite(_) => format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display()),
            _ => unreachable!("unhandled variant"),
        };
        let registry = Pool::connect(&url).await.expect("registry");
        Self {
            url,
            registry,
            tmp,
            guards,
        }
    }

    fn backend(&self) -> BackendKind {
        match &self.registry {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => BackendKind::Postgres,
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => BackendKind::MySql,
            Pool::Sqlite(_) => BackendKind::Sqlite,
            _ => unreachable!("unhandled variant"),
        }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `create_tenant` options for a tenant with storage of its own; the
    /// registry's own database is refused.
    async fn tenant_opts(&mut self, tag: &str) -> CreateTenantOpts {
        let org = self.own_tenant(tag).await;
        CreateTenantOpts::default()
            .with_mode(org.storage_mode)
            .with_backend(Some(self.backend()))
            .with_database_url(org.database_url)
            .with_schema_name(org.schema_name)
    }

    /// An unsaved, active tenant with a ledger of its own: a PG schema, a
    /// MySQL scratch database, a SQLite file.
    async fn own_tenant(&mut self, tag: &str) -> Org {
        let base = testkit::org_with(|o| {
            o.slug = format!("mt-{tag}");
            o.display_name = tag.into();
        });
        match self.backend() {
            BackendKind::Postgres => {
                let mut o = base;
                o.storage_mode = StorageMode::Schema;
                o.schema_name = Some(format!("mt_{tag}"));
                o
            }
            #[cfg(feature = "mysql")]
            BackendKind::MySql => {
                let url = scratch(&mut self.guards, "MYSQL_TEST_URL").await;
                let mut o = base;
                o.backend_kind = BackendKind::MySql;
                o.database_url = Some(url);
                o
            }
            _ => {
                let mut o = base;
                o.backend_kind = BackendKind::Sqlite;
                o.database_url = Some(format!(
                    "sqlite://{}?mode=rwc",
                    self.tmp.path().join(format!("{tag}.db")).display()
                ));
                o
            }
        }
    }

    async fn org(&self, slug: &str) -> Option<Org> {
        let rows: Vec<Org> = Org::objects()
            .where_(Org::slug.eq(slug.to_owned()))
            .fetch(&self.registry)
            .await
            .expect("fetch org");
        rows.into_iter().next()
    }

    async fn create(
        &self,
        dir: &Path,
        slug: &str,
        opts: CreateTenantOpts,
    ) -> Result<Org, TenancyError> {
        typed!(self.registry, p => create_tenant(&p, &self.url, dir, slug, testkit::routed_opts(slug, opts)).await)
    }

    async fn create_if_missing(
        &self,
        dir: &Path,
        slug: &str,
        opts: CreateTenantOpts,
    ) -> Result<Org, TenancyError> {
        typed!(self.registry, p => create_tenant_if_missing(&p, &self.url, dir, slug, testkit::routed_opts(slug, opts)).await)
    }

    /// Apply `dir` to `org` alone.
    async fn migrate(&self, org: &Org, dir: &Path) {
        typed!(self.registry, p => {
            rustango::tenancy::migrate::migrate_one_tenant(&p, org, dir, &self.url, None)
                .await
                .expect("tenant migrates");
        })
    }

    /// `org`'s applied project migrations.
    async fn applied(&self, org: &Org) -> HashSet<String> {
        let pool = typed!(self.registry, p => p.scoped_pool(org).await.expect("tenant pool"));
        migrate::applied_set(&pool).await.expect("ledger")
    }

    /// A database-mode tenant URL on the registry's backend; PG and MySQL
    /// ones carry a password.
    async fn tenant_db_url(&mut self, tag: &str) -> String {
        match self.backend() {
            #[cfg(feature = "postgres")]
            BackendKind::Postgres => scratch(&mut self.guards, "DATABASE_URL").await,
            #[cfg(feature = "mysql")]
            BackendKind::MySql => scratch(&mut self.guards, "MYSQL_TEST_URL").await,
            _ => {
                // Made, as a provisioned tenant's is: reseal opens no missing file.
                let path = self.tmp.path().join(format!("{tag}.db"));
                std::fs::File::create(&path).unwrap();
                format!("sqlite://{}?mode=rwc", path.display())
            }
        }
    }

    /// A URL the registry's driver does not speak. The SQLite file one is
    /// reachable, so only the backend check can refuse it.
    fn foreign_url(&self) -> String {
        match self.backend() {
            BackendKind::Sqlite => "postgres://u:pw@127.0.0.1:1/x".into(),
            _ => format!(
                "sqlite://{}?mode=rwc",
                self.tmp.path().join("foreign.db").display()
            ),
        }
    }

    /// A same-backend URL nothing answers on.
    fn unreachable_url(&self) -> String {
        match self.backend() {
            BackendKind::Postgres => "postgres://u:pw@127.0.0.1:1/x".into(),
            BackendKind::MySql => "mysql://u:pw@127.0.0.1:1/x".into(),
            BackendKind::Sqlite => format!(
                "sqlite://{}?mode=rwc",
                self.tmp.path().join("no/such/dir/x.db").display()
            ),
            _ => unreachable!("unhandled variant"),
        }
    }

    fn db_request(&self, slug: &str, url: &str) -> ProvisionRequest {
        testkit::routed(ProvisionRequest::database(slug, url).with_backend(Some(self.backend())))
    }

    async fn provision(
        &self,
        request: &ProvisionRequest,
    ) -> Result<ProvisionOutcome, TenancyError> {
        let dir = self.dir("migrations");
        typed!(self.registry, p => provision_tenant(&p, &self.url, &dir, &testkit::routed(request.clone()), None).await)
    }

    async fn run(&self, dir: &Path, args: &[&str]) -> Result<(), TenancyError> {
        self.run_out(dir, args).await.map(drop)
    }

    async fn run_out(&self, dir: &Path, args: &[&str]) -> Result<String, TenancyError> {
        let args = testkit::routed_args(args);
        let mut out = Vec::new();
        typed!(self.registry, p => manage::run_with_writer(&p, &self.url, dir, args, &mut out).await)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// The verb's result and its output, also on an error.
    async fn run_both(&self, dir: &Path, args: &[&str]) -> (Result<(), TenancyError>, String) {
        let args = testkit::routed_args(args);
        let mut out = Vec::new();
        let res = typed!(self.registry, p => manage::run_with_writer(&p, &self.url, dir, args, &mut out).await);
        (res, String::from_utf8_lossy(&out).into_owned())
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn scratch(guards: &mut Vec<Box<dyn Any>>, var: &str) -> String {
    let db = scratch_db::ScratchDb::create(&env::var(var).unwrap(), "rustango_mt").await;
    let url = db.url().to_owned();
    guards.push(Box::new(db));
    url
}

/// One tenant migration running `sql`.
fn migration(dir: &Path, name: &str, sql: &str) {
    scoped_migration(dir, name, sql, MigrationScope::Tenant);
}

/// One migration of `scope` running `sql`.
fn scoped_migration(dir: &Path, name: &str, sql: &str, scope: MigrationScope) {
    let mig = Migration {
        name: name.to_owned(),
        created_at: "2026-10-09T00:00:00Z".into(),
        prev: None,
        atomic: true,
        scope,
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: serde_json::from_value(serde_json::json!({ "tables": [] })).unwrap(),
        forward: vec![Operation::Data(DataOp {
            sql: sql.into(),
            reverse_sql: Some("SELECT 1".into()),
            reversible: true,
        })],
    };
    file::write(&dir.join(format!("{name}.json")), &mig).unwrap();
}

/// Fails on every backend and writes nothing.
const BROKEN: &str = "SELECT * FROM rustango_no_such_table_2392";

/// A failed migration is an error, and the tenant stays inactive.
async fn create_tenant_returns_a_failed_migration(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    migration(&dir, "0001_fail", BROKEN);
    let opts = env.tenant_opts("broken").await;
    let err = env
        .create(&dir, "broken", opts)
        .await
        .expect_err("a failed migration must fail create_tenant");
    assert!(
        err.to_string().contains("rustango_no_such_table_2392"),
        "{err}"
    );
    let org = env.org("broken").await.expect("row kept for the operator");
    assert!(!org.active, "a half-migrated tenant must not resolve");
}

/// `create_tenant_if_missing` finishes a create that failed at migrate.
async fn create_tenant_if_missing_finishes_a_failed_create(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    migration(&dir, "0001_fail", BROKEN);
    let opts = env.tenant_opts("retry").await;
    assert!(env.create(&dir, "retry", opts).await.is_err());
    fs::remove_file(dir.join("0001_fail.json")).unwrap();
    migration(&dir, "0001_ok", "SELECT 1");
    let org = env
        .create_if_missing(&dir, "retry", CreateTenantOpts::default())
        .await
        .expect("resume");
    assert!(org.active, "the failed create was not finished");
}

/// A suspended tenant is not reactivated by `create_tenant_if_missing`.
async fn create_tenant_if_missing_leaves_a_suspended_tenant(pool: &Pool) {
    let env = Env::new(pool).await;
    let mut org = testkit::org_with(|o| {
        o.slug = "paused".into();
        o.display_name = "paused".into();
        o.backend_kind = env.backend();
        o.database_url = Some(env.url.clone());
        o.active = false;
    });
    org.save(&env.registry).await.expect("insert org");
    let got = env
        .create_if_missing(
            &env.dir("migrations"),
            "paused",
            CreateTenantOpts::default(),
        )
        .await
        .expect("existing org");
    assert!(!got.active, "a suspended tenant was reactivated");
}

/// A clean run activates the tenant.
async fn create_tenant_activates_after_migrating(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let opts = env.tenant_opts("clean").await;
    let org = env
        .create(&env.dir("migrations"), "clean", opts)
        .await
        .expect("create");
    assert!(org.active);
}

/// Creating a tenant does not migrate the others.
async fn create_tenant_migrates_only_the_new_tenant(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let mut other = env.own_tenant("other").await;
    other.save(&env.registry).await.expect("other org");
    let first = env.dir("first");
    migration(&first, "0000_first", "SELECT 1");
    env.migrate(&other, &first).await;

    let dir = env.dir("migrations");
    migration(&dir, "0001_new", "SELECT 1");
    let opts = env.tenant_opts("new").await;
    let new = env.create(&dir, "new", opts).await.expect("create");
    assert!(env.applied(&new).await.contains("0001_new"));
    assert!(
        !env.applied(&other).await.contains("0001_new"),
        "an unrelated tenant was migrated"
    );
}

/// A migration only an inactive tenant's ledger records is not forgotten.
async fn forget_pending_refuses_a_tenant_applied_migration(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let mut org = env.own_tenant("fp").await;
    org.active = false;
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    env.migrate(&org, &dir).await;

    let err = env
        .run(&dir, &["forget-pending", "0001_tenant"])
        .await
        .expect_err("a tenant-applied migration must not be forgotten");
    assert!(
        err.to_string()
            .contains(&format!("already applied on tenant `{}`", org.slug)),
        "{err}"
    );
    assert!(
        dir.join("0001_tenant.json").exists(),
        "the JSON was deleted"
    );
}

/// Tenant-scoped migrations roll back from the CLI, in one tenant or all;
/// the registry `downgrade` points there instead of reporting nothing.
async fn downgrade_rolls_back_tenant_migrations(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    let mut orgs = Vec::new();
    for tag in ["dga", "dgb"] {
        let mut org = env.own_tenant(tag).await;
        org.save(&env.registry).await.expect("insert org");
        env.migrate(&org, &dir).await;
        orgs.push(org);
    }
    let mine = "0001_tenant";

    let out = env.run_out(&dir, &["downgrade"]).await.expect("registry");
    assert!(out.contains("downgrade [N] --tenant <slug>"), "{out}");
    assert!(env.applied(&orgs[0]).await.contains(mine));

    let slug = orgs[0].slug.clone();
    let out = env
        .run_out(&dir, &["downgrade", "--tenant", &slug])
        .await
        .expect("one tenant");
    assert!(out.contains("rolled back 0001_tenant"), "{out}");
    assert!(!env.applied(&orgs[0]).await.contains(mine));
    assert!(env.applied(&orgs[1]).await.contains(mine), "only {slug}");

    env.run(&dir, &["downgrade", "--all-tenants", "--yes"])
        .await
        .expect("all tenants");
    assert!(!env.applied(&orgs[1]).await.contains(mine));

    let err = env
        .run(&dir, &["migrate", mine])
        .await
        .expect_err("a tenant target");
    assert!(err.to_string().contains("downgrade [N] --tenant"), "{err}");
}

/// Tenants at different versions: `--all-tenants` shows each plan, runs
/// it only with `--yes`, and a target keeps what it names.
async fn downgrade_all_tenants_plans_to_a_target(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    let mut orgs = Vec::new();
    for tag in ["dpa", "dpb"] {
        let mut org = env.own_tenant(tag).await;
        org.save(&env.registry).await.expect("insert org");
        env.migrate(&org, &dir).await;
        orgs.push(org);
    }
    // Only the first tenant moves on to 0002.
    migration(&dir, "0002_tenant", "SELECT 1");
    env.migrate(&orgs[0], &dir).await;
    let both = ["0001_tenant", "0002_tenant"];

    let out = env
        .run_out(&dir, &["downgrade", "0001_tenant", "--all-tenants"])
        .await
        .expect("plan");
    assert!(
        out.contains(&format!("{}: would roll back 0002_tenant", orgs[0].slug)),
        "{out}"
    );
    assert!(
        out.contains(&format!("{}: nothing to downgrade", orgs[1].slug)),
        "{out}"
    );
    assert!(out.contains("--yes"), "{out}");
    let applied = env.applied(&orgs[0]).await;
    assert!(both.iter().all(|m| applied.contains(*m)), "a plan ran");

    env.run(
        &dir,
        &["downgrade", "0001_tenant", "--all-tenants", "--yes"],
    )
    .await
    .expect("run");
    let first = env.applied(&orgs[0]).await;
    assert!(first.contains("0001_tenant") && !first.contains("0002_tenant"));
    assert!(
        env.applied(&orgs[1]).await.contains("0001_tenant"),
        "target kept"
    );
}

/// Migrate-signal receivers are process-global.
fn signals_lock() -> &'static tokio::sync::Mutex<()> {
    static M: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// A tenant's run sends `pre_migrate` and `post_migrate` with its slug on
/// every backend; MySQL and SQLite tenants sent neither.
async fn tenant_migrate_sends_migrate_signals(pool: &Pool) {
    use rustango::orm::signals::migrate as sig;
    use std::sync::{Arc, Mutex};
    let _g = signals_lock().lock().await;
    let mut env = Env::new(pool).await;
    let mut org = env.own_tenant("sig").await;
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    migration(&dir, "0001_sig", "SELECT 1");

    let seen: Arc<Mutex<Vec<(&'static str, Option<String>)>>> = Arc::default();
    let pre = {
        let seen = seen.clone();
        sig::connect_pre_migrate(move |t| {
            seen.lock().unwrap().push(("pre", t.tenant));
            async {}
        })
    };
    let post = {
        let seen = seen.clone();
        sig::connect_post_migrate(move |t| {
            if t.applied.iter().any(|m| m == "0001_sig") {
                seen.lock().unwrap().push(("post", t.tenant));
            }
            async {}
        })
    };
    env.migrate(&org, &dir).await;
    sig::disconnect_pre_migrate(pre);
    sig::disconnect_post_migrate(post);

    let ours: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, t)| t.as_deref() == Some(org.slug.as_str()))
        .map(|(k, _)| *k)
        .collect();
    assert_eq!(ours, ["pre", "post"], "{:?}", env.backend());
}

/// A tenant whose ledger can't be read refuses, and a missing SQLite
/// file is not created by looking.
async fn forget_pending_refuses_an_unreadable_tenant(pool: &Pool) {
    let env = Env::new(pool).await;
    let missing = env.tmp.path().join("missing.db");
    let mut org = testkit::org();
    org.slug = "gone".into();
    org.display_name = "gone".into();
    org.backend_kind = BackendKind::Sqlite;
    org.database_url = Some(format!("sqlite://{}?mode=rwc", missing.display()));
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    migration(&dir, "0001_tenant", "SELECT 1");

    let err = env
        .run(&dir, &["forget-pending", "0001_tenant"])
        .await
        .expect_err("an unreadable tenant must refuse");
    assert!(
        err.to_string().contains("could not read tenant `gone`"),
        "{err}"
    );
    assert!(!missing.exists(), "forget-pending created the tenant file");
    assert!(
        dir.join("0001_tenant.json").exists(),
        "the JSON was deleted"
    );
}

#[cfg(feature = "postgres")]
async fn schema_exists(pool: &Pool, schema: &str) -> bool {
    let Pool::Postgres(pg) = pool else {
        unreachable!()
    };
    rustango::sql::sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)",
    )
    .bind(schema)
    .fetch_one(pg)
    .await
    .unwrap()
}

fn schema_opts(backend: BackendKind, schema: &str) -> CreateTenantOpts {
    CreateTenantOpts::default()
        .with_mode(StorageMode::Schema)
        .with_backend(Some(backend))
        .with_schema_name(Some(schema.to_owned()))
        .with_no_migrate(true)
}

#[cfg(feature = "postgres")]
fn schema_request(slug: &str, schema: &str, host: Option<String>) -> ProvisionRequest {
    ProvisionRequest::new(
        slug,
        rustango::tenancy::provision::TenantStorage::Schema(Some(schema.to_owned())),
    )
    .with_backend(Some(BackendKind::Postgres))
    .with_host_pattern(host.or_else(|| Some(format!("{slug}.localhost"))))
    .with_run_migrations(false)
}

/// A schema-mode tenant does not adopt a schema that exists. Off
/// Postgres, schema mode itself is refused and no row is written.
async fn an_existing_schema_is_not_adopted(pool: &Pool) {
    let env = Env::new(pool).await;
    let dir = env.dir("migrations");
    if env.backend() != BackendKind::Postgres {
        let r = env
            .create(&dir, "adopt", schema_opts(env.backend(), "adopt"))
            .await;
        assert!(matches!(r, Err(TenancyError::Validation(_))), "{r:?}");
        assert!(env.org("adopt").await.is_none());
        return;
    }
    #[cfg(feature = "postgres")]
    {
        for sql in ["CREATE SCHEMA app", "CREATE TABLE app.keep (id INT)"] {
            sql::raw_execute_pool(sql, Vec::new(), &env.registry)
                .await
                .unwrap();
        }
        let err = env
            .create(&dir, "adopt", schema_opts(BackendKind::Postgres, "app"))
            .await
            .expect_err("create_tenant adopted the schema");
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(!err.to_string().contains("DROP"), "{err}");
        assert!(env.org("adopt").await.is_none());

        let r = typed!(env.registry, p => provision_tenant(&p, &env.url, &dir, &schema_request("adopt2", "app", None), None).await);
        assert!(
            matches!(&r, Err(e) if e.to_string().contains("already exists")),
            "provision adopted the schema: {r:?}"
        );
        assert!(env.org("adopt2").await.is_none());
        let kept: Vec<(i64,)> =
            sql::raw_query_pool("SELECT COUNT(*) FROM app.keep", Vec::new(), &env.registry)
                .await
                .expect("the app's table is untouched");
        assert_eq!(kept[0].0, 0);
    }
}

/// A schema named after a database role would lead that role's default
/// `search_path` ("$user", public), so it is refused, and none is made.
async fn a_schema_named_after_a_role_is_refused(pool: &Pool) {
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    #[cfg(feature = "postgres")]
    {
        let dir = env.dir("migrations");
        let role: Vec<(String,)> = sql::raw_query_pool(
            "SELECT CAST(current_user AS TEXT)",
            Vec::new(),
            &env.registry,
        )
        .await
        .unwrap();
        let role = role[0].0.clone();
        let err = env
            .create(&dir, "rolecli", schema_opts(BackendKind::Postgres, &role))
            .await
            .expect_err("create_tenant took the role's schema");
        assert!(err.to_string().contains("role"), "{err}");
        let r = env
            .provision(&schema_request("roleprov", &role, None))
            .await;
        assert!(
            matches!(&r, Err(e) if e.to_string().contains("role")),
            "provision took the role's schema: {r:?}"
        );
        assert!(!schema_exists(&env.registry, &role).await, "schema made");
        assert!(env.org("rolecli").await.is_none());
        assert!(env.org("roleprov").await.is_none());
    }
}

/// A tenant that already lives in a role-named schema is named by `check --deploy`
/// and its pools refuse to open.
async fn check_deploy_names_a_role_named_schema(pool: &Pool) {
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    let role: Vec<(String,)> = sql::raw_query_pool(
        "SELECT CAST(current_user AS TEXT)",
        Vec::new(),
        &env.registry,
    )
    .await
    .unwrap();
    let mut org = testkit::org_with(|o| {
        o.slug = "rolehome".into();
        o.display_name = "rolehome".into();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = Some(role[0].0.clone());
    });
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    let mut out = Vec::new();
    let args = vec!["check".to_owned(), "--deploy".to_owned()];
    let _ = typed!(env.registry, p => manage::run_with_writer(&p, &env.url, &dir, args, &mut out).await);
    let out = String::from_utf8_lossy(&out);
    assert!(
        out.contains("`rolehome`") && out.contains("database role"),
        "{out}"
    );
    // Its pools refuse to open, so migrating it fails.
    let mut out = Vec::new();
    let args = vec!["migrate-tenants".to_owned()];
    let res = typed!(env.registry, p => manage::run_with_writer(&p, &env.url, &dir, args, &mut out).await);
    let all = format!("{res:?} {}", String::from_utf8_lossy(&out));
    assert!(all.contains("is the name of a database role"), "{all}");
}

/// Run `create` while an uncommitted extra-host row holds `host`; commit it
/// only once `schema` exists, so the INSERT loses after the schema is made.
#[cfg(feature = "postgres")]
async fn losing_the_insert<T, F>(env: &Env, host: &str, schema: &str, create: F) -> T
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let mut owner = testkit::org_with(|o| {
        o.slug = "owner".into();
        o.display_name = "owner".into();
        o.database_url = Some(env.url.clone());
    });
    owner.save(&env.registry).await.expect("owner");
    let mut tx = sql::transaction_pool(&env.registry).await.expect("begin");
    let mut row = OrgHost::new(*owner.id.get().unwrap(), host.to_owned());
    row.insert_tx(&mut tx).await.expect("held host");
    let create = tokio::spawn(create);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !schema_exists(&env.registry, schema).await {
        assert!(Instant::now() < deadline, "the schema was never created");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tx.commit().await.expect("commit");
    create.await.expect("join")
}

/// When `create_tenant`'s Org row fails, the schema it made is dropped.
async fn create_tenant_releases_its_schema_on_a_failed_insert(pool: &Pool) {
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    #[cfg(feature = "postgres")]
    {
        let host = "race.example.test";
        let opts =
            schema_opts(BackendKind::Postgres, "race").with_host_pattern(Some(host.to_owned()));
        let (registry, url) = (env.registry.clone(), env.url.clone());
        let r = losing_the_insert(&env, host, "race", async move {
            typed!(registry, p => create_tenant(&p, &url, Path::new("none"), "race", opts).await)
        })
        .await;
        assert!(
            matches!(&r, Err(e) if e.to_string().contains("already used")),
            "{r:?}"
        );
        assert!(
            !schema_exists(&env.registry, "race").await,
            "the new schema was left behind"
        );
    }
}

/// The same for `provision_tenant`.
async fn provision_releases_its_schema_on_a_failed_insert(pool: &Pool) {
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    #[cfg(feature = "postgres")]
    {
        let host = "race.example.test";
        let request = schema_request("race", "race", Some(host.to_owned()));
        let (registry, url) = (env.registry.clone(), env.url.clone());
        let r = losing_the_insert(&env, host, "race", async move {
            typed!(registry, p => provision_tenant(&p, &url, Path::new("none"), &request, None).await)
        })
        .await;
        assert!(
            matches!(&r, Err(e) if e.to_string().contains("already used")),
            "{r:?}"
        );
        assert!(
            !schema_exists(&env.registry, "race").await,
            "the new schema was left behind"
        );
    }
}

/// A create of a taken slug is refused before it opens a run.
async fn a_duplicate_slug_leaves_no_run(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    let opts = env.tenant_opts("dup").await;
    env.create(&dir, "dup", opts).await.expect("first create");
    let opts = env.tenant_opts("dup2").await;
    let err = env.create(&dir, "dup", opts).await.expect_err("taken slug");
    assert!(err.to_string().contains("already exists"), "{err}");
    let runs: Vec<ProvisioningRun> = ProvisioningRun::objects()
        .where_(ProvisioningRun::slug.eq("dup".to_owned()))
        .fetch(&env.registry)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1, "the refused create left a run: {runs:?}");
}

/// Two creates naming one schema at once, by name or slug default: one
/// tenant lives there, the other is refused. Both create paths race.
async fn concurrent_creates_never_share_a_schema(pool: &Pool) {
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    #[cfg(feature = "postgres")]
    for round in 0..20 {
        let shared = format!("sh{round}");
        // Odd rounds: the API tenant's slug is the schema, by default.
        let (api_slug, api_schema) = if round % 2 == 1 {
            (shared.clone(), None)
        } else {
            (format!("{shared}b"), Some(shared.clone()))
        };
        let barrier = tokio::sync::Barrier::new(2);
        let engine = async {
            barrier.wait().await;
            let request = schema_request(&format!("{shared}a"), &shared, None);
            typed!(env.registry, p => provision_tenant(&p, &env.url, Path::new("none"), &request, None).await)
                .map(drop)
        };
        let api = async {
            barrier.wait().await;
            let opts = schema_opts(BackendKind::Postgres, "unused").with_schema_name(api_schema);
            env.create(Path::new("none"), &api_slug, opts)
                .await
                .map(drop)
        };
        let (x, y) = tokio::join!(engine, api);
        assert_eq!(
            x.is_ok() as u8 + y.is_ok() as u8,
            1,
            "round {round}: {x:?} {y:?}"
        );
        let refused = x.err().or(y.err()).unwrap().to_string();
        assert!(refused.contains("already"), "round {round}: {refused}");
        let orgs: Vec<Org> = Org::objects().fetch(&env.registry).await.unwrap();
        let sharing = orgs
            .iter()
            .filter(|o| o.schema_name.as_deref().unwrap_or(&o.slug) == shared)
            .count();
        assert_eq!(sharing, 1, "round {round}: tenants share schema `{shared}`");
    }
}

/// `dumpdata` / `loaddata` run on the `--tenant` pool and touch only
/// that tenant; without it they cover registry models only.
async fn data_verbs_stay_in_their_tenant(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    for (tag, user) in [("a", "alice"), ("b", "bob")] {
        let opts = env.tenant_opts(tag).await;
        let slug = format!("mt-{tag}");
        env.create(&dir, &slug, opts).await.expect("tenant");
        env.run(
            &dir,
            &[
                "create-user",
                &slug,
                user,
                "--skip-validation",
                "--password",
                "pw",
            ],
        )
        .await
        .expect("user");
    }
    let dump = |slug: Option<&'static str>, model: &'static str| {
        let mut args = vec!["dumpdata", "--model", model, "--indent", "0"];
        args.extend(slug.map(|s| ["--tenant", s]).into_iter().flatten());
        let env = &env;
        let dir = dir.clone();
        async move { env.run_out(&dir, &args).await }
    };

    let a = dump(Some("mt-a"), "User").await.expect("dump mt-a");
    assert!(a.contains("alice") && !a.contains("bob"), "{a}");
    let orgs = dump(None, "Org").await.expect("registry dump");
    assert!(orgs.contains("mt-a") && orgs.contains("mt-b"), "{orgs}");
    let err = dump(None, "User")
        .await
        .expect_err("a tenant model on the registry");
    assert!(err.to_string().contains("--tenant"), "{err}");

    // Alice's row, renamed, into mt-b only.
    let mut rows: serde_json::Value = serde_json::from_str(a.trim()).unwrap();
    let row = &mut rows[0];
    row["pk"] = 99.into();
    row["fields"]["username"] = "carol".into();
    let fixture = env.tmp.path().join("carol.json");
    fs::write(&fixture, serde_json::to_string(&rows).unwrap()).unwrap();
    let fixture = fixture.to_str().unwrap();
    let err = env
        .run(&dir, &["loaddata", fixture, "--fail-fast"])
        .await
        .expect_err("a tenant fixture on the registry");
    assert!(err.to_string().contains("--tenant"), "{err}");
    env.run(&dir, &["loaddata", fixture, "--tenant", "mt-b"])
        .await
        .expect("load into mt-b");
    let b = dump(Some("mt-b"), "User").await.expect("dump mt-b");
    assert!(b.contains("carol") && b.contains("bob"), "{b}");
    let a = dump(Some("mt-a"), "User").await.expect("dump mt-a");
    assert!(!a.contains("carol"), "the load reached another tenant: {a}");

    // No --model: only that side's models. Unmanaged tables (TOTP and the
    // like) are made on first use; a missing one is skipped.
    let all = env
        .run_out(&dir, &["dumpdata", "--tenant", "mt-a", "--indent", "0"])
        .await
        .expect("full tenant dump");
    assert!(all.contains("alice"), "{all}");
    assert!(!all.contains("mt-b") && !all.contains("bob"), "{all}");
    let reg = env
        .run_out(&dir, &["dumpdata", "--indent", "0"])
        .await
        .expect("full registry dump");
    assert!(reg.contains("mt-b") && !reg.contains("alice"), "{reg}");
}

/// PG schema mode: a table missing from the tenant schema is refused, not
/// read from or written to `public`.
async fn schema_mode_data_verbs_skip_public(pool: &Pool) {
    let mut env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    let dir = env.dir("migrations");
    for tag in ["a", "b"] {
        let opts = env.tenant_opts(tag).await;
        env.create(&dir, &format!("mt-{tag}"), opts)
            .await
            .expect("tenant");
    }
    let user = [
        "create-user",
        "mt-b",
        "bob",
        "--skip-validation",
        "--password",
        "pw",
    ];
    env.run(&dir, &user).await.expect("user");
    let b = env
        .run_out(
            &dir,
            &[
                "dumpdata", "--tenant", "mt-b", "--model", "User", "--indent", "0",
            ],
        )
        .await
        .expect("dump mt-b");
    let fixture = env.tmp.path().join("bob.json");
    fs::write(&fixture, b.trim()).unwrap();
    sql::raw_execute_pool(
        "DROP TABLE mt_a.rustango_users CASCADE",
        Vec::new(),
        &env.registry,
    )
    .await
    .unwrap();

    for args in [
        &["dumpdata", "--tenant", "mt-a", "--model", "User"][..],
        &["dumpdata", "--tenant", "mt-a"][..],
        &["loaddata", fixture.to_str().unwrap(), "--tenant", "mt-a"][..],
    ] {
        let err = env
            .run(&dir, args)
            .await
            .expect_err("fell through to public");
        assert!(err.to_string().contains("mt_a"), "{args:?}: {err}");
    }
    let public: Vec<User> = User::objects().fetch(&env.registry).await.unwrap();
    assert!(public.is_empty(), "loaddata wrote to public");
}

/// One key for every scenario here, so parallel tests never disagree.
fn with_secret_key() {
    env::set_var(
        "RUSTANGO_SECRET_KEY",
        "tenancy-manage-tri-key-0123456789abcdef",
    );
}

/// The preflight probes the URL an `env://` reference names, and the row
/// keeps the reference.
async fn provision_resolves_an_env_reference(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let url = env.tenant_db_url("envref").await;
    let var = format!(
        "RUSTANGO_MT_ENVREF_{}",
        env.backend().as_str().to_uppercase()
    );
    env::set_var(&var, &url);
    let reference = format!("env://{var}");
    env.provision(&env.db_request("envref", &reference))
        .await
        .expect("an env:// reference provisions");
    let org = env.org("envref").await.expect("row");
    assert!(org.active);
    assert_eq!(org.database_url.as_deref(), Some(reference.as_str()));
}

/// `api::create_tenant` probes before it writes, like the provisioner.
async fn create_tenant_probes_before_writing(pool: &Pool) {
    let env = Env::new(pool).await;
    let opts = CreateTenantOpts::default()
        .with_mode(StorageMode::Database)
        .with_backend(Some(env.backend()))
        .with_database_url(Some(env.unreachable_url()));
    let err = env
        .create(&env.dir("migrations"), "unreach", opts)
        .await
        .expect_err("nothing answers");
    assert!(
        env.org("unreach").await.is_none(),
        "a row was written before the probe: {err}"
    );
}

/// Another backend's URL is refused at provision and at edit.
async fn a_url_of_another_backend_is_refused(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let foreign = env.foreign_url();
    let err = env
        .provision(&env.db_request("foreign", &foreign))
        .await
        .err()
        .expect("another backend's URL");
    assert!(err.to_string().contains("registry runs on"), "{err}");
    assert!(env.org("foreign").await.is_none());

    let url = env.tenant_db_url("edited").await;
    let mut org = testkit::org_with(|o| {
        o.slug = "edited".into();
        o.display_name = "edited".into();
        o.backend_kind = env.backend();
        o.database_url = Some(url.clone());
    });
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    let err = env
        .run(&dir, &["edit-tenant", "edited", "--database-url", &foreign])
        .await
        .expect_err("edit to another backend");
    assert!(err.to_string().contains("registry runs on"), "{err}");
    let kept = env.org("edited").await.expect("row").database_url;
    assert_eq!(kept.as_deref(), Some(url.as_str()));
}

/// A literal URL with a password is stored sealed by provision and edit,
/// and still opens through the default resolver.
async fn a_password_url_is_stored_sealed(pool: &Pool) {
    with_secret_key();
    let mut env = Env::new(pool).await;
    let url = env.tenant_db_url("sealed").await;
    env.provision(&env.db_request("sealed", &url))
        .await
        .expect("provisions");
    let org = env.org("sealed").await.expect("row");
    assert!(org.active);
    let stored = org.database_url.clone().expect("url");
    if env.backend() == BackendKind::Sqlite {
        assert_eq!(stored, url, "no password, nothing to seal");
        // sqlx refuses `?password=` on SQLite, so one is never stored, and
        // the refusal masks it.
        let with_password = format!("{url}&password=hunter2");
        let err = env
            .run(
                &env.dir("migrations"),
                &["edit-tenant", "sealed", "--database-url", &with_password],
            )
            .await
            .expect_err("sqlx refuses the parameter")
            .to_string();
        assert!(!err.contains("hunter2"), "{err}");
        let kept = env.org("sealed").await.expect("row").database_url;
        assert_eq!(kept.as_deref(), Some(url.as_str()));
        return;
    }
    assert!(stored.starts_with("enc:v1:"), "{stored}");
    let opened = typed!(env.registry, p => p.resolved_database_url(&org).await.expect("opens"));
    assert_eq!(opened, url);

    let dir = env.dir("migrations");
    env.run(&dir, &["edit-tenant", "sealed", "--database-url", &url])
        .await
        .expect("edit");
    let edited = env
        .org("sealed")
        .await
        .expect("row")
        .database_url
        .expect("url");
    assert!(
        edited.starts_with("enc:v1:") && edited != stored,
        "{edited}"
    );
}

/// A reference resolving to a bare secret is never echoed: not by
/// provision, the run store, or the CLI.
async fn a_resolved_secret_is_never_echoed(pool: &Pool) {
    use rustango::tenancy::provision_store::ProvisioningEvent;
    let env = Env::new(pool).await;
    let var = format!("RUSTANGO_MT_LEAK_{}", env.backend().as_str().to_uppercase());
    env::set_var(&var, "hunter2-leak");
    let reference = format!("env://{var}");
    let dir = env.dir("migrations");
    let request = env.db_request("leak", &reference);
    let r = typed!(env.registry, p => provision::provision_tenant_recorded(
        &p, &env.url, &dir, &request, None, None, None).await.map(drop));
    let err = r.expect_err("not a URL").to_string();
    assert!(!err.contains("hunter2"), "{err}");
    let runs: Vec<ProvisioningRun> = ProvisioningRun::objects()
        .fetch(&env.registry)
        .await
        .unwrap();
    let events: Vec<ProvisioningEvent> = ProvisioningEvent::objects()
        .fetch(&env.registry)
        .await
        .unwrap();
    let stored = format!("{runs:?}{events:?}");
    assert!(!runs.is_empty() && !stored.contains("hunter2"), "{stored}");

    let mut org = testkit::org_with(|o| {
        o.slug = "leak-edit".into();
        o.display_name = "leak-edit".into();
        o.backend_kind = env.backend();
        o.database_url = Some(env.unreachable_url());
    });
    org.save(&env.registry).await.expect("insert org");
    let err = env
        .run(
            &dir,
            &["edit-tenant", "leak-edit", "--database-url", &reference],
        )
        .await
        .expect_err("not a URL")
        .to_string();
    assert!(
        !err.contains("hunter2") && err.contains(&reference),
        "{err}"
    );
}

/// `migrate-tenant-storage --to database` checks the target like create does.
async fn migrate_storage_checks_the_target_url(pool: &Pool) {
    let mut env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    let dir = env.dir("migrations");
    let opts = env.tenant_opts("mv").await;
    env.create(&dir, "mt-mv", opts)
        .await
        .expect("schema tenant");
    let foreign = env.foreign_url();
    let err = env
        .run(
            &dir,
            &[
                "migrate-tenant-storage",
                "mt-mv",
                "--to",
                "database",
                "--database-url",
                &foreign,
                "--dry-run",
            ],
        )
        .await
        .expect_err("another backend's URL");
    assert!(err.to_string().contains("registry runs on"), "{err}");
}

/// The registry under another host name passes the endpoint check; the
/// connection check refuses it, at create and at edit. SQLite: a hard
/// link to the open registry does not even connect.
async fn the_registry_under_an_alias_is_refused(pool: &Pool) {
    let env = Env::new(pool).await;
    let alias = match env.backend() {
        BackendKind::Sqlite => return,
        _ if env.url.contains("127.0.0.1") => env.url.replace("127.0.0.1", "localhost"),
        _ => env.url.replace("localhost", "127.0.0.1"),
    };
    assert_ne!(
        alias, env.url,
        "the URL names neither localhost nor 127.0.0.1"
    );
    let request = env.db_request("alias", &alias).with_run_migrations(false);
    let dir = env.dir("migrations");
    let err = typed!(env.registry, p => provision::provision_tenant_recorded(
        &p, &env.url, &dir, &request, None, None, None,
    )
    .await)
    .expect_err("the registry under an alias is refused");
    assert!(err.to_string().contains("registry's own database"), "{err}");
    // An edit to the alias is refused too.
    let mut other = testkit::org_with(|o| {
        o.slug = "aliased".into();
        o.display_name = "aliased".into();
        o.backend_kind = env.backend();
        o.database_url = Some("unused".into());
    });
    other.save(&env.registry).await.expect("insert org");
    let err = env
        .run_out(&dir, &["edit-tenant", "aliased", "--database-url", &alias])
        .await
        .expect_err("refused");
    assert!(err.to_string().contains("registry's own database"), "{err}");
}

/// `reseal-tenant-secrets` lists, then seals, a plain password URL.
async fn reseal_seals_a_plain_password_url(pool: &Pool) {
    with_secret_key();
    let mut env = Env::new(pool).await;
    let url = env.tenant_db_url("plain").await;
    let mut org = testkit::org_with(|o| {
        o.slug = "plain".into();
        o.display_name = "plain".into();
        o.backend_kind = env.backend();
        o.database_url = Some(url.clone());
        o.host_pattern = Some("plain.localhost".into());
    });
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    let out = env
        .run_out(&dir, &["reseal-tenant-secrets"])
        .await
        .expect("dry run");
    let stored = || async {
        env.org("plain")
            .await
            .expect("row")
            .database_url
            .expect("url")
    };
    assert_eq!(stored().await, url, "a dry run wrote: {out}");
    if env.backend() == BackendKind::Sqlite {
        assert!(
            out.contains("0 to change"),
            "no password, nothing to seal: {out}"
        );
        return;
    }
    assert!(out.contains("plain: would seal"), "{out}");
    env.run_out(&dir, &["reseal-tenant-secrets", "--apply"])
        .await
        .expect("apply");
    let sealed = stored().await;
    assert!(sealed.starts_with("enc:v1:"), "{sealed}");
    let org = env.org("plain").await.expect("row");
    let opened = typed!(env.registry, p => p.resolved_database_url(&org).await.expect("opens"));
    assert_eq!(opened, url);
}

/// A tenant model with a sealed cast, for `reseal-tenant-secrets`. Unmanaged:
/// only that scenario makes the table, and the dump verbs skip it elsewhere.
#[cfg(feature = "casts")]
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "rmt_patient", managed = false)]
pub struct Patient {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub ssn: Cast<EncryptedString>,
}

/// A registry model with a sealed cast.
#[cfg(feature = "casts")]
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "rmt_vault", scope = "registry", managed = false)]
pub struct Vault {
    #[rustango(primary_key, max_length = 16)]
    pub name: String,
    pub token: Option<Cast<EncryptedString>>,
}

/// After a key rotation, app models' sealed casts are re-sealed under the
/// new key, on the registry and in each tenant; a re-run changes nothing.
#[cfg(feature = "casts")]
async fn reseal_covers_sealed_casts(pool: &Pool) {
    use rustango::testkit::matrix::fresh_table;
    const OLD: &str = "reseal-cast-old-key-0123456789abcdef";
    const NEW: &str = "reseal-cast-new-key-0123456789abcdef";
    env::set_var("RUSTANGO_SECRET_KEY", OLD);
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    let opts = env.tenant_opts("cast").await;
    env.create(&dir, "mt-cast", opts).await.expect("tenant");
    let org = env.org("mt-cast").await.expect("org");
    let tenant = typed!(env.registry, p => p.scoped_pool(&org).await.expect("tenant pool"));
    let ddl = typed!(env.registry, p => p.ddl_pool(&org).await.expect("tenant DDL pool"));
    fresh_table::<Patient>(&ddl).await;
    fresh_table::<Vault>(&env.registry).await;
    let mut patient = Patient {
        id: Auto::default(),
        ssn: Cast::new("123-45-6789".into()),
    };
    patient.insert(&tenant).await.expect("insert patient");
    let id = *patient.id.get().expect("pk");
    // More rows than one page, then one sealed under a key nobody has.
    let sealed = |key: &str, text: &str| {
        use rustango::orm::casts::CastValue as _;
        env::set_var("RUSTANGO_SECRET_KEY", key);
        let v = EncryptedString::to_db(&text.to_owned());
        env::set_var("RUSTANGO_SECRET_KEY", OLD);
        SqlValue::String(v)
    };
    let rows = (0..600)
        .map(|i| vec![sealed(OLD, &format!("p{i}"))])
        .collect();
    let bulk = BulkInsertQuery::new(<Patient as Model>::SCHEMA, vec!["ssn"], rows);
    sql::bulk_insert_pool(&bulk, &tenant)
        .await
        .expect("bulk insert patients");
    let lost = BulkInsertQuery::new(
        <Patient as Model>::SCHEMA,
        vec!["ssn"],
        vec![vec![sealed("a-key-nobody-has-0123456789abcdef", "lost")]],
    );
    sql::bulk_insert_pool(&lost, &tenant)
        .await
        .expect("insert a lost row");
    let vault = Vault {
        name: "main".into(),
        token: Some(Cast::new("tok".into())),
    };
    vault.insert(&env.registry).await.expect("insert vault");

    env::set_var("RUSTANGO_SECRET_KEY_PREVIOUS", OLD);
    env::set_var("RUSTANGO_SECRET_KEY", NEW);
    let patient_line = format!("cast mt-cast/rmt_patient.ssn {id}");
    let vault_line = "cast registry/rmt_vault.token main";
    let dry = env
        .run_out(&dir, &["reseal-tenant-secrets"])
        .await
        .expect("dry run");
    assert!(
        dry.contains(&format!("{patient_line}: would re-seal")),
        "{dry}"
    );
    assert!(
        dry.contains(&format!("{vault_line}: would re-seal")),
        "{dry}"
    );
    assert!(dry.contains("undecryptable, left alone"), "{dry}");
    // A MySQL tenant's sealed URL is counted too, so count the rows' lines.
    let planned = dry
        .lines()
        .filter(|l| l.contains("rmt_patient.ssn") && l.ends_with(": would re-seal"))
        .count();
    assert_eq!(planned, 601, "every page: {dry}");
    assert!(dry.contains(", 1 left alone"), "{dry}");
    let out = env
        .run_out(&dir, &["reseal-tenant-secrets", "--apply"])
        .await
        .expect("apply");
    assert!(out.contains(&format!("{patient_line}: re-sealed")), "{out}");
    assert!(out.contains(&format!("{vault_line}: re-sealed")), "{out}");
    let resealed = out
        .lines()
        .filter(|l| l.contains("rmt_patient.ssn") && l.ends_with(": re-sealed"))
        .count();
    assert_eq!(resealed, 601, "every page: {out}");
    assert!(out.contains("0 failed, 1 left alone"), "{out}");

    // The old key can go: both rows open under the new one alone.
    env::remove_var("RUSTANGO_SECRET_KEY_PREVIOUS");
    let patients: Vec<Patient> = Patient::objects()
        .filter("id", id)
        .fetch(&tenant)
        .await
        .expect("read");
    assert_eq!(&*patients[0].ssn, "123-45-6789");
    let vaults: Vec<Vault> = Vault::objects().fetch(&env.registry).await.expect("read");
    assert_eq!(vaults[0].token.as_deref().map(String::as_str), Some("tok"));
    let again = env
        .run_out(&dir, &["reseal-tenant-secrets", "--apply"])
        .await
        .expect("re-run");
    // The tenant URL pass re-seals a MySQL URL every run; casts are left alone.
    assert!(
        !again
            .lines()
            .any(|l| l.contains("cast ") && l.ends_with("re-sealed")),
        "a re-run re-sealed again: {again}"
    );
    with_secret_key();
}

#[cfg(not(feature = "casts"))]
async fn reseal_covers_sealed_casts(_: &Pool) {
    panic!("this scenario needs the `casts` feature");
}

/// A schema-mode tenant's leftover URL is left alone, not a failure on every run.
async fn reseal_leaves_a_schema_mode_url_alone(pool: &Pool) {
    with_secret_key();
    let env = Env::new(pool).await;
    let url = "postgres://u:pw@127.0.0.1:1/x";
    let mut org = testkit::org_with(|o| {
        o.slug = "schemaurl".into();
        o.display_name = "schemaurl".into();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = Some("mt_schemaurl".into());
        o.backend_kind = env.backend();
        o.database_url = Some(url.into());
    });
    org.save(&env.registry).await.expect("insert org");
    // The tenant passes open its pool, which refuses a schema that was never migrated.
    #[cfg(feature = "postgres")]
    if let Pool::Postgres(pg) = &env.registry {
        testkit::migrate_schema_tenant(&TenantPools::new(pg.clone()), &org, &env.url)
            .await
            .expect("migrate tenant");
    }
    let dir = env.dir("migrations");
    let (res, out) = env
        .run_both(&dir, &["reseal-tenant-secrets", "--apply"])
        .await;
    assert!(
        out.contains("schemaurl: schema mode reads no URL, left alone"),
        "{out}"
    );
    assert!(!out.contains("schemaurl: failed"), "{out}");
    // Off PG a schema-mode tenant cannot be opened, so the tenant passes fail.
    let opens_tenants = cfg!(any(feature = "sso", feature = "casts"));
    if env.backend() == BackendKind::Postgres || !opens_tenants {
        res.unwrap_or_else(|e| panic!("{e}: {out}"));
    }
    let stored = env.org("schemaurl").await.expect("row").database_url;
    assert_eq!(stored.as_deref(), Some(url));
}

/// The SSO pass never creates a missing tenant's SQLite file.
async fn reseal_creates_no_missing_tenant_file(pool: &Pool) {
    with_secret_key();
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::Sqlite {
        return;
    }
    let path = env.tmp.path().join("gone.db");
    let mut org = testkit::org();
    org.slug = "gone".into();
    org.display_name = "gone".into();
    org.backend_kind = BackendKind::Sqlite;
    org.database_url = Some(format!("sqlite://{}?mode=rwc", path.display()));
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    let (_, out) = env
        .run_both(&dir, &["reseal-tenant-secrets", "--apply"])
        .await;
    assert!(!path.exists(), "a tenant file was created: {out}");
}

/// `--apply` leaves a sealed URL without a password as it is, not unsealed.
async fn reseal_leaves_a_sealed_url_without_a_password(pool: &Pool) {
    with_secret_key();
    let mut env = Env::new(pool).await;
    let plain = match env.backend() {
        BackendKind::Sqlite => env.tenant_db_url("nopw").await,
        BackendKind::Postgres => "postgres://u@127.0.0.1:1/x".into(),
        BackendKind::MySql => "mysql://u@127.0.0.1:1/x".into(),
        _ => unreachable!("unhandled variant"),
    };
    let sealed = rustango::tenancy::seal(&plain).expect("seal");
    let mut org = testkit::org_with(|o| {
        o.slug = "nopw".into();
        o.display_name = "nopw".into();
        o.backend_kind = env.backend();
        o.database_url = Some(sealed.clone());
    });
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    let out = env
        .run_out(&dir, &["reseal-tenant-secrets", "--apply"])
        .await;
    // The server arms point at no server: its SSO secrets and sealed casts
    // can't be reached, which counts as a failure, but the URL is left as it
    // is. Without `casts` (which `sso` needs) the tenant is never opened.
    match env.backend() {
        BackendKind::Sqlite => drop(out.expect("apply")),
        _ if !cfg!(feature = "casts") => drop(out.expect("apply")),
        _ => {
            assert!(format!("{:?}", out.expect_err("unreachable")).contains("could not be resealed"))
        }
    }
    let stored = env.org("nopw").await.expect("row").database_url;
    assert_eq!(stored.as_deref(), Some(sealed.as_str()));
}

/// `check` output, whatever it returns.
async fn check_out(env: &Env, dir: &Path) -> String {
    check_out_with(env, dir, &[]).await
}

/// `check <extra>` output, whatever it returns.
async fn check_out_with(env: &Env, dir: &Path, extra: &[&str]) -> String {
    let mut out = Vec::new();
    let mut args = vec!["check".to_owned()];
    args.extend(extra.iter().map(|a| (*a).to_owned()));
    let _ =
        typed!(env.registry, p => manage::run_with_writer(&p, &env.url, dir, args, &mut out).await);
    String::from_utf8_lossy(&out).into_owned()
}

/// `check` names the tenants whose ledger lacks a tenant-scoped file,
/// app folders included.
async fn check_names_tenants_behind_on_tenant_migrations(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    let app = env.dir("proj/blog/migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    let mut behind = env.own_tenant("ckb").await;
    behind.save(&env.registry).await.expect("insert org");
    env.migrate(&behind, &dir).await;
    // Migrating the project's dir applies its app folders too.
    migration(&app, "0002_blog", "SELECT 1");
    let mut ahead = env.own_tenant("cka").await;
    ahead.save(&env.registry).await.expect("insert org");
    env.migrate(&ahead, &dir).await;

    let out = check_out(&env, &dir).await;
    assert!(
        out.contains("1 tenant(s) behind on tenant migrations"),
        "{out}"
    );
    assert!(
        out.contains(&format!("{}: blog/0002_blog", behind.slug)),
        "{out}"
    );
    assert!(!out.contains(&format!("{}: ", ahead.slug)), "{out}");

    let out = check_out_with(&env, &dir, &["--no-tenants"]).await;
    assert!(
        out.contains("tenant ledgers not read (--no-tenants)"),
        "{out}"
    );
    assert!(!out.contains("behind on tenant migrations"), "{out}");
}

/// A tenant whose database never answers costs `check` seconds, not the
/// pool's acquire timeout, and is named as unreadable.
async fn check_bounds_an_unreachable_tenant(pool: &Pool) {
    let env = Env::new(pool).await;
    // Accepts every connection and never answers, so a connect hangs.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let _silent = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let url = match env.backend() {
        BackendKind::Postgres => format!("postgres://u:pw@127.0.0.1:{port}/x"),
        BackendKind::MySql => format!("mysql://u:pw@127.0.0.1:{port}/x"),
        BackendKind::Sqlite => return,
        _ => unreachable!("unhandled variant"),
    };
    let mut org = testkit::org_with(|o| {
        o.slug = "blackhole".into();
        o.display_name = "blackhole".into();
        o.backend_kind = env.backend();
        o.database_url = Some(url);
    });
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("proj/migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    let started = Instant::now();
    let out = check_out(&env, &dir).await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert!(out.contains("could not read 1 tenant ledger(s)"), "{out}");
    assert!(out.contains("blackhole: "), "{out}");
}

/// `check` compares the tenant-scoped system steps with each tenant's system ledger.
async fn check_names_tenants_behind_on_system_steps(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    let mut org = env.own_tenant("cks").await;
    org.save(&env.registry).await.expect("insert org");
    env.migrate(&org, &dir).await;
    let system = env.dir("proj/system/migrations");
    migration(&system, "0099_late_step", "SELECT 1");

    let out = check_out(&env, &dir).await;
    assert!(
        out.contains(&format!("{}: system/0099_late_step", org.slug)),
        "{out}"
    );
}

/// `migrate` and its two halves apply the `<app>/migrations/` folders too,
/// so `check` has nothing left to report.
async fn migrate_applies_app_folders(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    let app = env.dir("proj/blog/migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    migration(&app, "0002_blog", "SELECT 1");
    scoped_migration(&app, "0003_blog_registry", "SELECT 1", Registry);
    let mut org = env.own_tenant("mapp").await;
    org.save(&env.registry).await.expect("insert org");

    let out = env.run_out(&dir, &["migrate"]).await.expect("migrate");
    let applied = env.applied(&org).await;
    assert!(applied.contains("0001_tenant"), "{out}");
    assert!(applied.contains("0002_blog"), "{out}");
    let registry = migrate::applied_set(&env.registry)
        .await
        .expect("registry ledger");
    assert!(registry.contains("0003_blog_registry"), "{out}");
    let out = check_out(&env, &dir).await;
    assert!(!out.contains("not applied"), "{out}");
    assert!(!out.contains("behind on tenant migrations"), "{out}");

    // The split verbs walk the same folders.
    migration(&app, "0004_blog", "SELECT 1");
    scoped_migration(&app, "0005_blog_registry", "SELECT 1", Registry);
    env.run(&dir, &["migrate-registry"])
        .await
        .expect("migrate-registry");
    env.run(&dir, &["migrate-tenants"])
        .await
        .expect("migrate-tenants");
    assert!(env.applied(&org).await.contains("0004_blog"));
    let registry = migrate::applied_set(&env.registry)
        .await
        .expect("registry ledger");
    assert!(registry.contains("0005_blog_registry"));

    // One system chain, the project's: the app folder gets none.
    let root = env.tmp.path().join("proj");
    assert!(root.join("system/migrations").is_dir());
    assert!(!root.join("blog/system").exists());
    // A second run changes nothing.
    let system_files = fs::read_dir(root.join("system/migrations"))
        .unwrap()
        .count();
    let out = env
        .run_out(&dir, &["migrate"])
        .await
        .expect("migrate again");
    assert!(
        out.contains("registry: nothing to migrate (already up to date)"),
        "{out}"
    );
    assert!(
        out.contains(&format!("· {}: up to date", org.slug)),
        "{out}"
    );
    let again = fs::read_dir(root.join("system/migrations"))
        .unwrap()
        .count();
    assert_eq!(system_files, again, "{out}");
}

/// An app folder the process may not write to still migrates: nothing is
/// written beside it.
#[cfg(unix)]
async fn migrate_leaves_a_read_only_app_folder_alone(pool: &Pool) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    let blog = env.dir("proj/blog");
    let app = env.dir("proj/blog/migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    migration(&app, "0002_blog", "SELECT 1");
    let mut org = env.own_tenant("mro").await;
    org.save(&env.registry).await.expect("insert org");
    let read_only = Permissions::from_mode(0o555);
    for d in [&app, &blog] {
        fs::set_permissions(d, read_only.clone()).unwrap();
    }
    // As root 0555 blocks nothing, and the test would prove nothing.
    if fs::write(blog.join("probe"), b"").is_ok() {
        for d in [&blog, &app] {
            fs::set_permissions(d, Permissions::from_mode(0o755)).unwrap();
        }
        eprintln!(
            "SKIPPED migrate_leaves_a_read_only_app_folder_alone: 0555 does not stop this user writing"
        );
        return;
    }
    let res = env.run_out(&dir, &["migrate"]).await;
    for d in [&blog, &app] {
        fs::set_permissions(d, Permissions::from_mode(0o755)).unwrap();
    }
    let out = res.expect("migrate");
    assert!(env.applied(&org).await.contains("0002_blog"), "{out}");
}

#[cfg(not(unix))]
async fn migrate_leaves_a_read_only_app_folder_alone(_: &Pool) {}

/// `migrate --dry-run` previews the app folders' registry files, and
/// `migrate <target>` finds a target in one.
async fn dry_run_and_target_see_app_folders(pool: &Pool) {
    let env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    let app = env.dir("proj/blog/migrations");
    scoped_migration(&dir, "0001_registry", "SELECT 1", Registry);
    scoped_migration(&app, "0002_blog_registry", "SELECT 1", Registry);

    let out = env
        .run_out(&dir, &["migrate", "--dry-run"])
        .await
        .expect("dry run");
    assert!(out.contains("0001_registry"), "{out}");
    assert!(out.contains("0002_blog_registry"), "{out}");
    let out = env
        .run_out(&dir, &["migrate", "0002_blog_registry"])
        .await
        .expect("target");
    let registry = migrate::applied_set(&env.registry)
        .await
        .expect("registry ledger");
    assert!(registry.contains("0002_blog_registry"), "{out}");
    assert!(!env.tmp.path().join("proj/blog/system").exists());
}

/// The names `ledger` records on `pool`.
async fn ledger(pool: &Pool, ledger: &str) -> HashSet<String> {
    migrate::applied_set_with_ledger(pool, ledger)
        .await
        .expect("ledger")
}

/// The names of `scope` steps in the project's system chain.
fn system_steps(root: &Path, scope: MigrationScope) -> Vec<String> {
    file::list_dir(&root.join("system/migrations"))
        .expect("system chain")
        .into_iter()
        .filter(|m| m.scope == scope)
        .map(|m| m.name)
        .collect()
}

const SYSTEM_LEDGER: &str = "__rustango_system_migrations__";

/// `migrate <target>` on the registry runs the project's registry-scope
/// system chain, from its root: no tenant-scope step lands in the
/// registry, and no app folder gets a chain of its own.
async fn migrate_target_runs_the_projects_registry_chain(pool: &Pool) {
    let env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    let app = env.dir("proj/blog/migrations");
    scoped_migration(&dir, "0001_registry", "SELECT 1", Registry);
    migration(&dir, "0002_tenant", "SELECT 1");
    scoped_migration(&app, "0003_blog_registry", "SELECT 1", Registry);
    // No system ledger yet on a fresh registry.
    let before = migrate::applied_set_with_ledger(&env.registry, SYSTEM_LEDGER)
        .await
        .unwrap_or_default();

    for target in ["0001_registry", "0003_blog_registry"] {
        let out = env
            .run_out(&dir, &["migrate", target])
            .await
            .expect("target");
        let applied = migrate::applied_set(&env.registry)
            .await
            .expect("registry ledger");
        assert!(applied.contains(target), "{out}");
    }
    let root = env.tmp.path().join("proj");
    let registry_steps = system_steps(&root, Registry);
    let tenant_steps = system_steps(&root, Tenant);
    let after = ledger(&env.registry, SYSTEM_LEDGER).await;
    let added: Vec<&String> = after.difference(&before).collect();
    assert!(
        added.iter().all(|n| registry_steps.contains(n)),
        "not the project's registry steps: {added:?}"
    );
    assert!(
        !added.iter().any(|n| tenant_steps.contains(n)),
        "tenant-scope steps on the registry: {added:?}"
    );
    assert!(!root.join("blog/system").exists());
}

/// `migrate <target>` before a legacy file that creates `rustango_orgs`,
/// which framework steps reference: the system chain makes it, since that
/// file does not run.
async fn migrate_target_before_a_legacy_framework_table(pool: &Pool) {
    use rustango::core::Model as _;
    use rustango::migrate::SchemaChange;
    use rustango::migrate::SchemaSnapshot;
    use rustango::sql::CounterPool as _;
    let env = Env::bare(pool).await;
    let dir = env.dir("proj/migrations");
    scoped_migration(&dir, "0001_registry", "SELECT 1", Registry);
    let legacy = Migration {
        name: "0002_legacy_orgs".into(),
        created_at: "2026-10-09T00:00:00Z".into(),
        prev: Some("0001_registry".into()),
        atomic: true,
        scope: Registry,
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: SchemaSnapshot::from_models(&[Org::SCHEMA]),
        forward: vec![Operation::Schema(SchemaChange::CreateTable(
            Org::SCHEMA.table.into(),
        ))],
    };
    file::write(&dir.join("0002_legacy_orgs.json"), &legacy).unwrap();

    let out = env
        .run_out(&dir, &["migrate", "0001_registry"])
        .await
        .expect("migrate to 0001");
    let applied = migrate::applied_set(&env.registry)
        .await
        .expect("registry ledger");
    assert!(applied.contains("0001_registry"), "{out}");
    assert!(!applied.contains("0002_legacy_orgs"), "{out}");
    let orgs = Org::objects()
        .count(&env.registry)
        .await
        .expect("the system chain made the table");
    assert_eq!(orgs, 0);
    let hosts = OrgHost::objects()
        .count(&env.registry)
        .await
        .expect("and the steps that reference it ran");
    assert_eq!(hosts, 0);
}

/// A target name two folders share is refused before anything runs.
async fn a_target_in_two_folders_is_refused(pool: &Pool) {
    let env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    let app = env.dir("proj/blog/migrations");
    scoped_migration(&dir, "0001_dup", "SELECT 1", Registry);
    scoped_migration(&app, "0001_dup", "SELECT 1", Registry);
    let err = env
        .run(&dir, &["migrate", "0001_dup"])
        .await
        .expect_err("ambiguous target");
    assert!(err.to_string().contains("is in both"), "{err}");
    let applied = migrate::applied_set(&env.registry)
        .await
        .unwrap_or_default();
    assert!(!applied.contains("0001_dup"), "{applied:?}");
}

/// `downgrade` rolls back app-folder files, newest first, on the registry
/// and in a tenant, by count and to a target.
async fn downgrade_covers_app_folders(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    let app = env.dir("proj/blog/migrations");
    scoped_migration(&dir, "0001_registry", "SELECT 1", Registry);
    scoped_migration(&app, "0002_blog_registry", "SELECT 1", Registry);
    migration(&dir, "0001_tenant", "SELECT 1");
    migration(&app, "0002_blog", "SELECT 1");
    migration(&app, "0003_blog", "SELECT 1");
    let mut org = env.own_tenant("dgapp").await;
    org.save(&env.registry).await.expect("insert org");
    env.run(&dir, &["migrate"]).await.expect("migrate");

    let out = env.run_out(&dir, &["downgrade"]).await.expect("downgrade");
    assert!(
        out.contains("registry: rolled back 0002_blog_registry"),
        "{out}"
    );
    let registry = migrate::applied_set(&env.registry)
        .await
        .expect("registry ledger");
    assert!(!registry.contains("0002_blog_registry"), "{out}");
    assert!(registry.contains("0001_registry"), "{out}");

    let slug = org.slug.clone();
    let out = env
        .run_out(&dir, &["downgrade", "0002_blog", "--tenant", &slug])
        .await
        .expect("downgrade to a target");
    assert!(out.contains("rolled back 0003_blog"), "{out}");
    let out = env
        .run_out(&dir, &["downgrade", "--tenant", &slug])
        .await
        .expect("downgrade one");
    assert!(out.contains("rolled back 0002_blog"), "{out}");
    let applied = env.applied(&org).await;
    assert!(applied.contains("0001_tenant"), "{out}");
    assert!(!applied.contains("0002_blog") && !applied.contains("0003_blog"));
}

/// `downgrade` follows the ledger's apply order, not folder and name order;
/// a target rolls back its own folder and leaves other folders' later files.
async fn downgrade_follows_apply_order(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    let app = env.dir("proj/blog/migrations");
    scoped_migration(&dir, "0001_registry", "SELECT 1", Registry);
    scoped_migration(&app, "0002_blog_registry", "SELECT 1", Registry);
    migration(&dir, "0001_tenant", "SELECT 1");
    migration(&app, "0002_blog", "SELECT 1");
    migration(&app, "0003_blog", "SELECT 1");
    let mut org = env.own_tenant("dgorder").await;
    org.save(&env.registry).await.expect("insert org");
    env.run(&dir, &["migrate"]).await.expect("migrate");
    // Applied later, yet sorting before app files or the target.
    scoped_migration(&dir, "0005_registry", "SELECT 1", Registry);
    migration(&dir, "0004_tenant", "SELECT 1");
    migration(&app, "0001_blog_early", "SELECT 1");
    env.run(&dir, &["migrate"]).await.expect("migrate again");

    let out = env.run_out(&dir, &["downgrade"]).await.expect("downgrade");
    assert!(out.contains("registry: rolled back 0005_registry"), "{out}");
    let registry = migrate::applied_set(&env.registry)
        .await
        .expect("registry ledger");
    assert!(registry.contains("0002_blog_registry"), "{out}");

    let slug = org.slug.clone();
    let out = env
        .run_out(&dir, &["downgrade", "0002_blog", "--tenant", &slug])
        .await
        .expect("downgrade to a target");
    assert!(
        out.contains("rolled back 0001_blog_early, 0003_blog"),
        "{out}"
    );
    assert!(
        out.contains("left applied") && out.contains("0004_tenant"),
        "{out}"
    );
    let applied = env.applied(&org).await;
    assert!(
        applied.contains("0004_tenant") && applied.contains("0002_blog"),
        "{out}"
    );

    let out = env
        .run_out(&dir, &["downgrade", "--tenant", &slug])
        .await
        .expect("downgrade one");
    assert!(out.contains("rolled back 0004_tenant"), "{out}");
    let applied = env.applied(&org).await;
    assert!(
        applied.contains("0002_blog") && !applied.contains("0004_tenant"),
        "{out}"
    );
}

/// One run applies the system chain once per database, however many app
/// folders the project has.
async fn the_system_chain_runs_once_per_database(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    migration(&env.dir("proj/blog/migrations"), "0002_blog", "SELECT 1");
    migration(&env.dir("proj/shop/migrations"), "0003_shop", "SELECT 1");
    let mut org = env.own_tenant("once").await;
    org.save(&env.registry).await.expect("insert org");

    let out = env.run_out(&dir, &["migrate"]).await.expect("migrate");
    let started = format!("] {}\n", org.slug);
    assert_eq!(out.matches(&started).count(), 1, "{out}");
    let steps = system_steps(&env.tmp.path().join("proj"), Tenant);
    let ran = out.matches("applied system/").count();
    assert_eq!(ran, steps.len(), "{out}");
    let applied = env.applied(&org).await;
    for m in ["0001_tenant", "0002_blog", "0003_shop"] {
        assert!(applied.contains(m), "{out}");
    }
}

/// A folder that fails is named, with what ran before it, and the lock is
/// released: once fixed, the next run finishes.
async fn a_failing_app_folder_is_named(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    let app = env.dir("proj/blog/migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    migration(&app, "0002_blog", BROKEN);
    let mut org = env.own_tenant("fail").await;
    org.save(&env.registry).await.expect("insert org");

    let (res, out) = env.run_both(&dir, &["migrate"]).await;
    assert!(res.is_err(), "{out}");
    let line = out
        .lines()
        .find(|l| l.contains(&format!("✗ {}:", org.slug)))
        .unwrap_or_else(|| panic!("no failure line: {out}"));
    assert!(line.contains("blog/migrations"), "{line}");
    assert!(line.contains("applied before it: 0001_tenant"), "{line}");
    assert!(
        line.contains("the system chain applied before it"),
        "{line}"
    );

    migration(&app, "0002_blog", "SELECT 1");
    env.run(&dir, &["migrate"])
        .await
        .expect("the lock was released");
    assert!(env.applied(&org).await.contains("0002_blog"));
}

/// `check` lists the registry's pending framework steps from the system ledger.
async fn check_names_pending_registry_system_steps(pool: &Pool) {
    let env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    scoped_migration(&dir, "0001_registry", "SELECT 1", Registry);
    env.run(&dir, &["migrate"]).await.expect("migrate");
    late_system_step(
        &env.dir("proj/system/migrations"),
        "0099_late_registry_step",
        Registry,
    );

    let out = check_out(&env, &dir).await;
    assert!(
        out.contains("system migration(s) not applied — run `manage migrate`"),
        "{out}"
    );
    assert!(out.contains("system/0099_late_registry_step"), "{out}");
    env.run(&dir, &["migrate"]).await.expect("migrate");
    let out = check_out(&env, &dir).await;
    assert!(!out.contains("0099_late_registry_step"), "{out}");
}

/// A framework step after the last one of `scope`, keeping its snapshot so
/// `migrate` plans nothing more.
fn late_system_step(system: &Path, name: &str, scope: MigrationScope) {
    let mut step = file::list_dir(system)
        .expect("system chain")
        .into_iter()
        .filter(|m| m.scope == scope)
        .last()
        .expect("a generated step");
    step.prev = Some(step.name.clone());
    step.name = name.to_owned();
    step.replaces.clear();
    step.forward = vec![Operation::Data(DataOp {
        sql: "SELECT 1".into(),
        reverse_sql: Some("SELECT 1".into()),
        reversible: true,
    })];
    file::write(&system.join(format!("{name}.json")), &step).unwrap();
}

/// `check` keeps no tenant pool open once that tenant's ledger is read.
async fn check_keeps_no_tenant_pool_open(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("proj/migrations");
    migration(&dir, "0001_tenant", "SELECT 1");
    let mut org = env.own_tenant("ckp").await;
    org.save(&env.registry).await.expect("insert org");
    env.migrate(&org, &dir).await;
    let held = typed!(env.registry, p => {
        let mut out = Vec::new();
        let args = vec!["check".to_owned()];
        let _ = manage::run_with_writer(&p, &env.url, &dir, args, &mut out).await;
        p.cached_scoped_pool_count().await + p.cached_database_pool_count().await
    });
    assert_eq!(held, 0, "{:?}", env.backend());
}

/// Serialises the tests that set `RUSTANGO_TENANT_PORT_ROUTING`.
fn port_routing_lock() -> &'static tokio::sync::Mutex<()> {
    static M: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Create a tenant routed by port alone, with port routing `on` or off.
async fn create_port_only(pool: &Pool, tag: &str, on: bool) -> (Env, Result<Org, TenancyError>) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    let opts = env
        .tenant_opts(tag)
        .await
        .with_port(Some(8443))
        .with_no_migrate(true);
    let _g = port_routing_lock().lock().await;
    if on {
        env::set_var("RUSTANGO_TENANT_PORT_ROUTING", "1");
    } else {
        env::remove_var("RUSTANGO_TENANT_PORT_ROUTING");
    }
    // Not `env.create`: its routing default would add a host.
    let res = typed!(env.registry, p => create_tenant(&p, &env.url, &dir, tag, opts).await);
    env::remove_var("RUSTANGO_TENANT_PORT_ROUTING");
    (env, res)
}

/// The built-in server has no port resolver, so a tenant routed by port
/// alone would never be reached: creating one is refused.
async fn a_port_only_tenant_is_refused(pool: &Pool) {
    let (env, res) = create_port_only(pool, "portonly", false).await;
    let err = res.expect_err("a port-only tenant routes nowhere");
    assert!(
        err.to_string().contains("needs a host or a path prefix"),
        "{err}"
    );
    assert!(env.org("portonly").await.is_none(), "no org row");
}

/// With `RUSTANGO_TENANT_PORT_ROUTING=1` the app routes ports itself: accepted.
async fn a_port_only_tenant_is_accepted_with_port_routing(pool: &Pool) {
    let (env, res) = create_port_only(pool, "portok", true).await;
    let org = res.expect("port routing is on");
    assert_eq!(org.port, Some(8443));
    assert!(org.host_pattern.is_none(), "no host was added");
    assert!(env.org("portok").await.is_some());
}

/// `check --deploy` names an existing tenant that only a port routes.
async fn check_deploy_names_a_port_only_tenant(pool: &Pool) {
    let env = Env::new(pool).await;
    let mut org = testkit::org_with(|o| {
        o.slug = "portrow".into();
        o.display_name = "portrow".into();
        o.host_pattern = None;
        o.path_prefix = None;
        o.port = Some(8444);
        o.backend_kind = env.backend();
    });
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    let _g = port_routing_lock().lock().await;
    env::remove_var("RUSTANGO_TENANT_PORT_ROUTING");
    let (_, out) = env.run_both(&dir, &["check", "--deploy"]).await;
    assert!(
        out.contains("tenants no resolver reaches") && out.contains("portrow"),
        "{out}"
    );
}

/// Flags a verb would ignore are refused, and nothing is written.
async fn ignored_tenancy_flags_are_refused(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    let err = env
        .run(&dir, &["list-tenants", "--json"])
        .await
        .expect_err("list-tenants takes no arguments");
    assert!(err.to_string().contains("--json"), "{err}");

    let url = env.tenant_db_url("ign").await;
    let err = env
        .run(
            &dir,
            &[
                "create-tenant",
                "ign",
                "--mode",
                "database",
                "--database-url",
                &url,
                "--schema-name",
                "x",
            ],
        )
        .await
        .expect_err("--schema-name in database mode");
    assert!(err.to_string().contains("--schema-name"), "{err}");
    assert!(env.org("ign").await.is_none());

    let mut org = testkit::org_with(|o| {
        o.slug = "schemy".into();
        o.display_name = "schemy".into();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = Some("mt_schemy".into());
        o.backend_kind = env.backend();
    });
    org.save(&env.registry).await.expect("insert org");
    let err = env
        .run(&dir, &["edit-tenant", "schemy", "--database-url", &url])
        .await
        .expect_err("a URL on a schema-mode tenant");
    assert!(err.to_string().contains("schema mode"), "{err}");
    assert_eq!(env.org("schemy").await.unwrap().database_url, None);
}

/// `prune --tenant` names an unknown slug even when no prunable matches.
async fn prune_refuses_an_unknown_tenant(pool: &Pool) {
    let env = Env::new(pool).await;
    let dir = env.dir("migrations");
    let err = env
        .run(
            &dir,
            &["prune", "--tenant", "nosuch", "--model", "none_such"],
        )
        .await
        .expect_err("an unknown tenant");
    assert!(
        err.to_string().contains("tenant `nosuch` not found"),
        "{err}"
    );
}

/// The apex looks `path_prefix` up per new segment, so it is indexed.
async fn org_path_prefix_is_indexed(pool: &Pool) {
    let env = Env::new(pool).await;
    let sql = match env.backend() {
        BackendKind::Postgres => {
            "SELECT COUNT(*) FROM pg_indexes WHERE tablename = $1 AND indexname = $2"
        }
        BackendKind::MySql => {
            "SELECT COUNT(*) FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND INDEX_NAME = ?"
        }
        BackendKind::Sqlite => {
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = ? AND name = ?"
        }
        _ => unreachable!("unhandled variant"),
    };
    let binds = ["rustango_orgs", "rustango_orgs_path_prefix_idx"]
        .map(|v| SqlValue::String(v.to_owned()))
        .to_vec();
    let n: Vec<(i64,)> = sql::raw_query_pool(sql, binds, &env.registry)
        .await
        .expect("catalog");
    assert_eq!(n[0].0, 1, "{:?}", env.backend());
}

/// The `action`s the shell did on `table`, oldest first.
async fn cli_actions(pool: &Pool, table: &str) -> Vec<String> {
    let mut rows = AuditLog::objects()
        .filter("entity_table", table)
        .fetch(pool)
        .await
        .expect("audit rows");
    rows.sort_by_key(|r| r.id.get().copied());
    rows.iter()
        .filter(|r| r.source == "cli")
        .filter_map(|r| r.changes["action"].as_str().map(str::to_owned))
        .collect()
}

/// The verbs on operators and on tenant users leave an audit row where the
/// account is; the current password is no new one.
async fn account_verbs_are_audited(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let mut org = env.own_tenant("au").await;
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    let (one, two, three) = (
        secrets::password("Verb-pw-0001"),
        secrets::password("Verb-pw-0002"),
        secrets::password("Verb-pw-0003"),
    );
    env.migrate(&org, &dir).await;
    let tenant = typed!(env.registry, p => p.scoped_pool(&org).await.expect("tenant pool"));
    let slug = org.slug.clone();
    for args in [
        &["create-operator", "ada", "--password", &one][..],
        &["create-operator", "grace", "--password", &one],
        &["set-operator-active", "grace", "--off"],
        &["set-operator-active", "grace", "--on"],
        &["reset-operator-password", "ada", "--password", &two],
        &[
            "change-operator-password",
            "ada",
            "--current",
            &two,
            "--password",
            &three,
        ],
        &["create-user", &slug, "bob", "--password", &one],
        &["reset-password", &slug, "bob", "--password", &two],
        &[
            "change-password",
            &slug,
            "bob",
            "--current",
            &two,
            "--password",
            &three,
        ],
    ] {
        env.run(&dir, args)
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", args[0]));
    }
    for args in [
        &["change-operator-password", "ada"][..],
        &["change-password", &slug, "bob"],
    ] {
        let same = [args, &["--current", &three, "--password", &three]].concat();
        let err = env.run(&dir, &same).await.expect_err("the same password");
        assert!(err.to_string().contains("differ"), "{err}");
    }
    assert_eq!(
        cli_actions(&env.registry, "rustango_operators").await,
        [
            "operator_create",
            "operator_create",
            "operator_deactivate",
            "operator_activate",
            "operator_reset_password",
            "change_password",
        ]
    );
    assert_eq!(
        cli_actions(&tenant, "rustango_users").await,
        ["password_reset", "password_change"]
    );
}

/// The tenant, hostname and saved-server verbs leave the rows the console
/// leaves, from `cli`, and never a password or a URL.
async fn registry_verbs_are_audited(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let dir = env.dir("migrations");
    let url = env.tenant_db_url("aud").await;
    let taken = env.tenant_db_url("aud2").await;
    let servers = env.dir("servers").display().to_string();
    let mode = ["--mode", "database", "--database-url", &url];
    let create = [&["create-tenant", "aud"][..], &mode].concat();
    for args in [
        &create[..],
        &["edit-tenant", "aud", "--display-name", "Audited"],
        &["edit-tenant", "aud", "--database-url", &taken],
        &["add-host", "aud", "aud.example.test"],
        &["set-host-enabled", "aud", "aud.example.test", "--off"],
        &["set-host-enabled", "aud", "aud.example.test", "--on"],
        &["remove-host", "aud", "aud.example.test"],
        &["drop-tenant", "aud", "--confirm", "aud"],
    ] {
        env.run(&dir, args)
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", args[0]));
    }
    env.run(&dir, &create).await.expect_err("the slug is taken");
    let purge = ["purge-tenant", "aud", "--confirm", "aud"];
    let purge = [&purge[..], &["--purge-database"]].concat();
    env.run(&dir, &purge).await.expect("purge-tenant");
    assert_eq!(
        cli_actions(&env.registry, "rustango_orgs").await,
        [
            "create",
            "org.edit",
            "org.edit",
            "host_add",
            "host_disable",
            "host_enable",
            "host_remove",
            "tenant_deactivate",
            "create_failed",
            "tenant_purge",
        ]
    );
    if env.backend() == BackendKind::Sqlite {
        for args in [
            &["add-db-server", "files", "--sqlite-dir", &servers][..],
            &["test-db-server", "files"],
            &["edit-db-server", "files", "--off"],
            &["remove-db-server", "files"],
        ] {
            env.run(&dir, args)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", args[0]));
        }
        assert_eq!(
            cli_actions(&env.registry, "rustango_db_servers").await,
            [
                "db_server_add",
                "db_server_test",
                "db_server_edit",
                "db_server_delete",
            ]
        );
    }
    let rows = AuditLog::objects().fetch(&env.registry).await.unwrap();
    for row in rows.iter().filter(|r| r.source == "cli") {
        let said = row.changes.to_string();
        assert!(!said.contains("://"), "a URL is in the log: {said}");
        assert!(!said.contains(&servers), "a value is in the log: {said}");
    }
    let of_create = rows.iter().find(|r| r.changes["action"] == "create");
    let of_create = of_create.expect("the create's row");
    assert_eq!(of_create.entity_pk, "aud");
    assert_eq!(of_create.changes["tenant_slug"], "aud");
    assert!(of_create.changes["run_id"].is_i64(), "{of_create:?}");
}

/// A padded name is the same account, and two servers that boot together
/// both get it.
async fn seeding_an_account_twice_gives_the_same_one(pool: &Pool) {
    use rustango::tenancy::manage::api::{create_operator_if_missing, create_user_if_missing};
    let mut env = Env::new(pool).await;
    let mut org = env.own_tenant("seed").await;
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    env.migrate(&org, &dir).await;
    let (slug, pw) = (org.slug.clone(), secrets::password("Seed-pw-0001"));
    typed!(env.registry, p => {
        let (a, b) = tokio::join!(
            create_operator_if_missing(&p, " root ", &pw),
            create_operator_if_missing(&p, " root ", &pw),
        );
        let (a, b) = (a.expect("first operator"), b.expect("second operator"));
        let again = create_operator_if_missing(&p, " root ", &pw).await.expect("again");
        assert_eq!(a.username, "root");
        assert!(a.id.get() == b.id.get() && a.id.get() == again.id.get());

        let (a, b) = tokio::join!(
            create_user_if_missing(&p, &slug, " ann ", &pw, true),
            create_user_if_missing(&p, &slug, " ann ", &pw, true),
        );
        let (a, b) = (a.expect("first user"), b.expect("second user"));
        let again = create_user_if_missing(&p, &slug, "ann", &pw, true).await.expect("again");
        assert_eq!(a.username, "ann");
        assert!(a.id.get() == b.id.get() && a.id.get() == again.id.get());
    });
}

/// `list-roles` is in name order, whatever the order of the rows.
async fn list_roles_is_in_name_order(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let mut org = env.own_tenant("lr").await;
    org.save(&env.registry).await.expect("insert org");
    let dir = env.dir("migrations");
    env.migrate(&org, &dir).await;
    for role in ["zeta", "alpha", "mid"] {
        env.run(&dir, &["create-role", &org.slug, role])
            .await
            .expect("create-role");
    }
    let out = env
        .run_out(&dir, &["list-roles", &org.slug])
        .await
        .expect("list-roles");
    let at = |role| out.find(role).unwrap_or_else(|| panic!("{role}: {out}"));
    assert!(at("alpha") < at("mid") && at("mid") < at("zeta"), "{out}");
}

/// `ensure-tenant-roles` goes on past a tenant it cannot reach and names
/// each; a tenant with no database is skipped, by `--check` too.
async fn ensure_tenant_roles_goes_on_past_a_broken_tenant(pool: &Pool) {
    let env = Env::new(pool).await;
    let dir = env.dir("migrations");
    let database_org = |slug: &str, url: Option<&str>| {
        testkit::org_with(|o| {
            o.slug = slug.into();
            o.backend_kind = env.backend();
            o.storage_mode = StorageMode::Database;
            o.database_url = url.map(str::to_owned);
        })
    };
    let mut empty = database_org("no-database", None);
    empty.save(&env.registry).await.expect("insert org");
    let out = env
        .run_out(&dir, &["ensure-tenant-roles", "--check"])
        .await
        .expect("nothing to check");
    assert!(
        out.contains("no-database: no database URL, skipped"),
        "{out}"
    );

    let gone = "env://RUSTANGO_TEST_NO_SUCH_TENANT_URL";
    for slug in ["broken-a", "broken-b"] {
        let mut org = database_org(slug, Some(gone));
        org.save(&env.registry).await.expect("insert org");
    }
    // A plain run reads every tenant's URL first and stops at a broken one: it
    // cannot tell which logins to keep off that database.
    for action in ["--rotate", "--discard-old"] {
        let args = ["ensure-tenant-roles", action];
        let (res, out) = env.run_both(&dir, &args).await;
        let e = res.expect_err("two broken tenants").to_string();
        assert!(
            e.contains("failed for: broken-a, broken-b"),
            "{args:?}: {e}"
        );
        for slug in ["broken-a", "broken-b"] {
            assert!(
                out.contains(&format!("{slug}: failed: ")),
                "{args:?}: {out}"
            );
        }
        assert!(out.contains("3 database tenant(s)"), "{args:?}: {out}");
    }
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        seeding_an_account_twice_gives_the_same_one,
        list_roles_is_in_name_order,
        ensure_tenant_roles_goes_on_past_a_broken_tenant,
        a_port_only_tenant_is_refused,
        a_port_only_tenant_is_accepted_with_port_routing,
        check_deploy_names_a_port_only_tenant,
        reseal_leaves_a_sealed_url_without_a_password,
        a_resolved_secret_is_never_echoed,
        migrate_storage_checks_the_target_url,
        reseal_seals_a_plain_password_url,
        reseal_covers_sealed_casts,
        reseal_leaves_a_schema_mode_url_alone,
        reseal_creates_no_missing_tenant_file,
        provision_resolves_an_env_reference,
        create_tenant_probes_before_writing,
        a_url_of_another_backend_is_refused,
        a_password_url_is_stored_sealed,
        data_verbs_stay_in_their_tenant,
        schema_mode_data_verbs_skip_public,
        create_tenant_returns_a_failed_migration,
        create_tenant_if_missing_finishes_a_failed_create,
        create_tenant_if_missing_leaves_a_suspended_tenant,
        create_tenant_activates_after_migrating,
        create_tenant_migrates_only_the_new_tenant,
        forget_pending_refuses_a_tenant_applied_migration,
        downgrade_rolls_back_tenant_migrations,
        downgrade_all_tenants_plans_to_a_target,
        forget_pending_refuses_an_unreadable_tenant,
        tenant_migrate_sends_migrate_signals,
        an_existing_schema_is_not_adopted,
        a_schema_named_after_a_role_is_refused,
        create_tenant_releases_its_schema_on_a_failed_insert,
        provision_releases_its_schema_on_a_failed_insert,
        concurrent_creates_never_share_a_schema,
        a_duplicate_slug_leaves_no_run,
        the_registry_under_an_alias_is_refused,
        check_deploy_names_a_role_named_schema,
        check_names_tenants_behind_on_tenant_migrations,
        check_bounds_an_unreachable_tenant,
        check_names_tenants_behind_on_system_steps,
        check_keeps_no_tenant_pool_open,
        migrate_applies_app_folders,
        migrate_leaves_a_read_only_app_folder_alone,
        dry_run_and_target_see_app_folders,
        migrate_target_runs_the_projects_registry_chain,
        migrate_target_before_a_legacy_framework_table,
        a_target_in_two_folders_is_refused,
        downgrade_covers_app_folders,
        downgrade_follows_apply_order,
        the_system_chain_runs_once_per_database,
        a_failing_app_folder_is_named,
        check_names_pending_registry_system_steps,
        ignored_tenancy_flags_are_refused,
        prune_refuses_an_unknown_tenant,
        account_verbs_are_audited,
        registry_verbs_are_audited,
        org_path_prefix_is_indexed,
    ],
}
