//! Backing test for `docs/tenant-databases.md` — purging a tenant whose
//! database rustango made on a saved server, and moving it to its own
//! login, on every registry backend.
//!
//! The server arms create databases and logins, so `DATABASE_URL` and
//! `MYSQL_TEST_URL` must be admin logins (MySQL: root).

#![cfg(all(feature = "tenancy", feature = "testkit", feature = "sqlite"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustango::core::tenant::{BackendKind, Org};
use rustango::core::Column as _;
use rustango::sql::{DatabaseName, FetcherPool as _, Login, LoginPassword, Pool, UpdaterPool as _};
use rustango::tenancy::provision::{self, ProvisionRequest};
use rustango::tenancy::provision_store::{self as store, ProvisioningRun, RunKind, RunState};
use rustango::tenancy::server_admin::{tenant_login_name, ServerAdmin};
use rustango::tenancy::{
    db_server, DbServerSpec, TenancyError, TenantDatabase, TenantPools, TlsMode,
};
use rustango::testkit::matrix::Needs;
use rustango::tri_dialect_test;

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

#[path = "support/reconnecting_pod.rs"]
mod reconnecting_pod;

const KEY: &str = "server-tenant-tri-key-0123456789abcdefgh";
const T: Duration = Duration::from_secs(10);

/// The scenarios set `RUSTANGO_SECRET_KEY`.
fn env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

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

async fn setup(_: &Pool) {}

/// Keys set, and pods converge fast so a login rotation waits two seconds.
fn prepare() {
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    // 32 bytes, base64: the tenant logins' derivation secret.
    std::env::set_var(
        "RUSTANGO_TENANT_ROLE_SECRET",
        "c2VydmVyLXRlbmFudC10cmktbG9naW4tc2VjcmV0LTAx",
    );
    std::env::set_var("RUSTANGO_HOST_GEN_CHECK_SECS", "1");
}

fn slug(tag: &str) -> String {
    format!("st{}-{tag}", std::process::id())
}

fn db_name(slug: &str) -> DatabaseName {
    DatabaseName::new(slug).unwrap()
}

fn password_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let userinfo = rest.rsplit_once('@')?.0;
    userinfo.split_once(':').map(|(_, p)| p.to_owned())
}

async fn exec_text(pool: &Pool, sql: &str) {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => drop(
            rustango::testkit::sql::raw_sql(sql)
                .execute(p)
                .await
                .expect(sql),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => drop(
            rustango::testkit::sql::raw_sql(sql)
                .execute(p)
                .await
                .expect(sql),
        ),
        Pool::Sqlite(p) => drop(
            rustango::testkit::sql::raw_sql(sql)
                .execute(p)
                .await
                .expect(sql),
        ),
        _ => unreachable!("unhandled variant"),
    }
}

struct Env {
    url: String,
    registry: Pool,
    tmp: tempfile::TempDir,
    #[allow(dead_code)]
    guards: Vec<Box<dyn std::any::Any>>,
}

impl Env {
    async fn new(backend: &Pool) -> Self {
        let env = Self::empty(backend).await;
        rustango::testkit::migrate_framework(&env.registry)
            .await
            .expect("framework tables");
        write_migrations(&env.dir("good"));
        env
    }

    /// A registry with no table yet, and no migration file.
    async fn empty(backend: &Pool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg_attr(not(any(feature = "postgres", feature = "mysql")), allow(unused_mut))]
        let mut guards: Vec<Box<dyn std::any::Any>> = Vec::new();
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
        BackendKind::of(&self.registry)
    }

    fn server_backend(&self) -> bool {
        self.backend() != BackendKind::Sqlite
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The admin URL's user and password, host and port.
    fn admin_parts(&self) -> (String, String, String, u16) {
        let rest = self.url.split_once("://").unwrap().1;
        let (userinfo, rest) = rest.rsplit_once('@').unwrap();
        let (user, pw) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let authority = rest.split(['/', '?']).next().unwrap();
        let (host, port) = authority.rsplit_once(':').unwrap();
        (user.into(), pw.into(), host.into(), port.parse().unwrap())
    }

    /// Save server `name` as `login`, else the live admin; a directory on SQLite.
    async fn add_server_as(&self, name: &str, login: Option<(&str, &str)>) {
        let base = DbServerSpec::default()
            .with_name(name.into())
            .with_backend(self.backend())
            .with_active(true);
        if !self.server_backend() {
            let spec = base.with_sqlite_dir(Some(self.dir("tenants").display().to_string()));
            db_server::add(&self.registry, &spec, None)
                .await
                .expect("add server");
            return;
        }
        let (admin, admin_pw, host, port) = self.admin_parts();
        let (user, pw) = login.unwrap_or((&admin, &admin_pw));
        let spec = base
            .with_host(Some(host))
            .with_port(Some(port))
            .with_admin_user(Some(user.into()))
            // CI Postgres has no TLS; a new MySQL login signs in over TLS only (no RSA).
            .with_tls(Some(if self.backend() == BackendKind::MySql {
                TlsMode::Prefer
            } else {
                TlsMode::Disable
            }));
        let pw = LoginPassword::new(pw).unwrap();
        db_server::add(&self.registry, &spec, Some(&pw))
            .await
            .expect("add server");
    }

    async fn admin(&self) -> ServerAdmin {
        if self.server_backend() {
            ServerAdmin::connect(&self.url, T).await.expect("admin")
        } else {
            ServerAdmin::sqlite_dir(self.dir("tenants"))
        }
    }

    async fn clean(&self, slugs: &[&str]) {
        let admin = self.admin().await;
        for s in slugs {
            let name = db_name(s);
            let login = Login::new(tenant_login_name(&name));
            for attempt in 0.. {
                match admin.drop_tenant_database(&name, &login).await {
                    Ok(()) => break,
                    Err(_) if attempt < 50 => tokio::time::sleep(Duration::from_millis(100)).await,
                    Err(e) => panic!("clean {s}: {e}"),
                }
            }
            if let Some(derived) = self.derived_login(s) {
                admin
                    .drop_login(&derived)
                    .await
                    .expect("drop the derived login");
            }
        }
        admin.close().await;
    }

    /// The derived login `create-tenant --server` gives `slug`; none on SQLite.
    fn derived_login(&self, slug: &str) -> Option<Login> {
        use rustango::tenancy::logins::{LoginDeriver, LoginGeneration, LoginScope, TenantUrl};
        if !self.server_backend() {
            return None;
        }
        let url = TenantUrl::new(self.url.clone()).unwrap();
        let db = rustango::sql::server::DbIdent::new(slug, self.registry.dialect().kind()).unwrap();
        let scope = LoginScope::database(url.server().unwrap(), db);
        let login = LoginDeriver::from_env()
            .unwrap()
            .login_for(&scope, LoginGeneration::ZERO);
        Some(login.login().clone())
    }

    /// A tenant made the pre-0.96 way: a slug login with a random password
    /// in its stored URL, and the record naming it. Returns that URL.
    async fn stored_tenant(&self, slug: &str) -> String {
        let admin = self.admin().await;
        let name = db_name(slug);
        let made = admin
            .create_tenant_database(
                &name,
                &Login::new(tenant_login_name(&name)),
                &LoginPassword::generate(),
            )
            .await
            .expect("database");
        admin.close().await;
        let url = made.url().to_owned();
        self.provision(&ProvisionRequest::database(slug, url.clone()))
            .await;
        let id = self.org(slug).await.unwrap().id.get().copied().unwrap();
        exec_text(
            &self.registry,
            &format!(
                "INSERT INTO rustango_tenant_databases \
                 (org_slug, org_id, server_name, database_name, login_name, created, created_at) \
                 VALUES ('{slug}', {id}, 'main', '{slug}', '{}', TRUE, CURRENT_TIMESTAMP)",
                tenant_login_name(&name)
            ),
        )
        .await;
        url
    }

    async fn database_exists(&self, slug: &str) -> bool {
        if !self.server_backend() {
            return self.dir("tenants").join(format!("{slug}.db")).exists();
        }
        match Pool::connect_admin(&self.url, Some(slug), T).await {
            Ok(p) => {
                p.close().await;
                true
            }
            Err(_) => false,
        }
    }

    /// Neither the database nor its login exists: making both again works.
    async fn nothing_left(&self, slug: &str) -> bool {
        let admin = self.admin().await;
        let name = db_name(slug);
        let login = Login::new(tenant_login_name(&name));
        let made = admin
            .create_tenant_database(&name, &login, &LoginPassword::generate())
            .await;
        let ok = made.is_ok();
        if ok {
            admin
                .drop_tenant_database(&name, &login)
                .await
                .expect("drop again");
        }
        admin.close().await;
        let derived_gone = match self.derived_login(slug) {
            Some(l) => !self.login_exists(l.name().as_str()).await,
            None => true,
        };
        ok && derived_gone
    }

    async fn org(&self, slug: &str) -> Option<Org> {
        Org::objects()
            .where_(Org::slug.eq(slug.to_owned()))
            .first(&self.registry)
            .await
            .expect("fetch org")
    }

    async fn records(&self, slug: &str) -> Vec<TenantDatabase> {
        TenantDatabase::objects()
            .where_(TenantDatabase::org_slug.eq(slug.to_owned()))
            .fetch(&self.registry)
            .await
            .expect("fetch records")
    }

    async fn resolved_url(&self, org: &Org) -> String {
        typed!(self.registry, p => p.resolved_database_url(org).await.expect("opens"))
    }

    async fn provision(&self, request: &ProvisionRequest) {
        let dir = self.dir("good");
        typed!(self.registry, p => provision::provision_tenant_recorded(
            &p, &self.url, &dir, &rustango::testkit::routed(request.clone()), None, None, None,
        )
        .await)
        .expect("provision");
    }

    async fn run(&self, args: &[&str]) -> Result<String, TenancyError> {
        let (res, out) = self.run_out(args).await;
        res.map(|()| out)
    }

    /// The result and the output, which a failed command also writes.
    async fn run_out(&self, args: &[&str]) -> (Result<(), TenancyError>, String) {
        let dir = self.dir("good");
        let args = rustango::testkit::routed_args(args);
        let mut out = Vec::new();
        let res = typed!(self.registry, p => rustango::tenancy::manage::run_with_writer(&p, &self.url, &dir, args, &mut out).await);
        (res, String::from_utf8_lossy(&out).into_owned())
    }

    async fn purge(&self, slug: &str) -> Result<String, TenancyError> {
        self.run(&["purge-tenant", slug, "--confirm", slug, "--purge-database"])
            .await
    }

    /// The latest run of `kind` for `slug`, and its step/status pairs.
    async fn last_run(&self, slug: &str, kind: RunKind) -> (ProvisioningRun, Vec<String>) {
        let run = ProvisioningRun::objects()
            .where_(ProvisioningRun::slug.eq(slug.to_owned()))
            .where_(ProvisioningRun::kind.eq(kind.as_str().to_owned()))
            .order_by(&[("id", true)])
            .first(&self.registry)
            .await
            .unwrap()
            .expect("a run");
        let id = run.id.get().copied().unwrap_or_default();
        let steps = store::events_since(&self.registry, id, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|e| format!("{}:{}", e.step, e.status))
            .collect();
        (run, steps)
    }

    /// Every stored run error and event message, and every audit change.
    async fn trail(&self) -> String {
        let mut out = String::new();
        let runs: Vec<ProvisioningRun> = ProvisioningRun::objects()
            .fetch(&self.registry)
            .await
            .unwrap();
        for run in runs {
            out.push_str(&format!("{:?}\n", run.error));
            let id = run.id.get().copied().unwrap_or_default();
            for e in store::events_since(&self.registry, id, 0).await.unwrap() {
                out.push_str(&format!("{} {} {:?}\n", e.step, e.status, e.message));
            }
        }
        let audit = rustango::orm::audit::list(&self.registry, &Default::default(), 500, 0)
            .await
            .unwrap();
        out.push_str(&format!(
            "{:?}",
            audit.iter().map(|e| &e.changes).collect::<Vec<_>>()
        ));
        out
    }

    /// A tenant made on server `main`, with its resolved URL.
    async fn server_tenant(&self, slug: &str) -> String {
        self.provision(&ProvisionRequest::on_server(slug, "main"))
            .await;
        let org = self.org(slug).await.expect("org");
        self.resolved_url(&org).await
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn scratch(guards: &mut Vec<Box<dyn std::any::Any>>, var: &str) -> String {
    let db = scratch_db::ScratchDb::create(&std::env::var(var).unwrap(), "rustango_stenant").await;
    let url = db.url().to_owned();
    guards.push(Box::new(db));
    url
}

/// One tenant migration creating table `st_notes`.
fn write_migrations(dir: &Path) {
    let mig = rustango::migrate::Migration {
        name: "0001_notes".to_owned(),
        created_at: "2026-10-25T00:00:00Z".into(),
        prev: None,
        atomic: true,
        scope: rustango::migrate::MigrationScope::Tenant,
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: serde_json::from_value(serde_json::json!({
            "tables": [{
                "name": "st_notes", "model": "T",
                "fields": [{"name": "id", "column": "id", "ty": "i64",
                            "nullable": false, "primary_key": true}]
            }]
        }))
        .unwrap(),
        forward: vec![rustango::migrate::Operation::Schema(
            rustango::migrate::SchemaChange::CreateTable("st_notes".into()),
        )],
    };
    rustango::migrate::file::write(&dir.join("0001_notes.json"), &mig).unwrap();
}

// ----------------------------------------------------------- scenarios

/// `dbmigrate apply` opens each tenant before it changes the registry, so
/// it reads the login of a tenant from a record without the new column.
async fn a_tenant_with_its_own_login_upgrades_from_before_0_99(pool: &Pool) {
    let name = "a_tenant_with_its_own_login_upgrades_from_before_0_99";
    if Needs::TenantDatabases.unmet(pool, name).await {
        return;
    }
    if pool.dialect().kind() == rustango::sql::DialectKind::Mysql {
        let v: Vec<(String,)> = rustango::sql::raw_query_pool("SELECT VERSION()", vec![], pool)
            .await
            .unwrap();
        if v[0].0.contains("MariaDB") {
            eprintln!("skipping `{name}`: engine v2 does not run on MariaDB");
            return;
        }
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::empty(pool).await;
    let a = slug("up99");
    env.clean(&[&a]).await;
    env.run(&["dbmigrate", "apply"]).await.expect("registry");
    env.add_server_as("main", None).await;
    env.run(&[
        "create-tenant",
        &a,
        "--mode",
        "database",
        "--server",
        "main",
    ])
    .await
    .expect("create the tenant");
    for sql in [
        "ALTER TABLE rustango_tenant_databases DROP COLUMN made_by_app",
        "DELETE FROM __rustango_system_v2 WHERE app = 'rustango_tenancy_tenant_database_app'",
    ] {
        exec_text(&env.registry, sql).await;
    }
    let (done, out) = env.run_out(&["dbmigrate", "apply"]).await;
    done.unwrap_or_else(|e| panic!("{e}\n{out}"));
    assert_eq!(env.records(&a).await.len(), 1, "{out}");
    env.clean(&[&a]).await;
}

/// The server admin drops the database and the login, then the record
/// and the row; the CLI prints every step and the run records them.
async fn purge_drops_a_server_tenant_as_the_admin(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "purge_drops_a_server_tenant_as_the_admin")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    let a = slug("purge");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    let url = env.server_tenant(&a).await;

    let out = env.purge(&a).await.expect("purge");
    for step in [
        "check",
        "deactivate",
        "drop_database",
        "delete_record",
        "remove_org",
    ] {
        assert!(out.contains(&format!("  {step} ... ok")), "{step}: {out}");
    }
    assert!(env.org(&a).await.is_none(), "the row survived");
    assert!(env.records(&a).await.is_empty(), "the record survived");
    assert!(!env.database_exists(&a).await, "the database survived");
    if !env.server_backend() {
        // Nor any file the migrate run made beside it.
        let left: Vec<String> = std::fs::read_dir(env.dir("tenants"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with(&format!("{a}.db")))
            .collect();
        assert!(left.is_empty(), "left behind: {left:?}");
    }
    assert!(env.nothing_left(&a).await, "the login survived");
    let (run, steps) = env.last_run(&a, RunKind::Purge).await;
    assert_eq!(
        RunState::parse(&run.state),
        RunState::Succeeded,
        "{steps:?}"
    );
    let login_step = if env.server_backend() {
        "drop_login:ok"
    } else {
        "drop_login:skipped"
    };
    assert!(steps.iter().any(|s| s == login_step), "{steps:?}");
    if let Some(pw) = password_of(&url) {
        assert!(!out.contains(&pw), "{out}");
        assert!(!env.trail().await.contains(&pw));
    }
}

/// The tenant's own sessions, opened by another pod's pools, are ended.
async fn purge_ends_the_tenants_sessions_on_other_pods(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "purge_ends_the_tenants_sessions_on_other_pods")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    let a = slug("pods");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.server_tenant(&a).await;
    let org = env.org(&a).await.unwrap();

    typed!(env.registry, other_pod => {
        let held = other_pod.acquire(&org).await.expect("tenant session");
        let out = env.purge(&a).await.expect("purge with a session open");
        assert!(out.contains("  drop_database ... ok"), "{out}");
        drop(held);
    });
    assert!(!env.database_exists(&a).await, "the database survived");
}

/// A lock another session holds ends the purge of a server tenant with "in
/// use"; run again it finishes, also when the first run got past the drop.
async fn purge_reports_a_locked_database_and_runs_again(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "purge_reports_a_locked_database_and_runs_again")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("lock");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.server_tenant(&a).await;
    let db = db_name(&a);

    let hold = async |sql: String| match &env.registry {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => {
            let mut tx = p.begin().await.unwrap();
            rustango::testkit::sql::query(&sql)
                .execute(&mut *tx)
                .await
                .expect(&sql);
            Box::new(tx) as Box<dyn std::any::Any>
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => {
            let mut tx = p.begin().await.unwrap();
            rustango::testkit::sql::query(&sql)
                .execute(&mut *tx)
                .await
                .expect(&sql);
            Box::new(tx) as Box<dyn std::any::Any>
        }
        _ => unreachable!("no server to run {sql} on"),
    };
    let held: Box<dyn std::any::Any> = if env.backend() == BackendKind::Postgres {
        hold(format!("COMMENT ON DATABASE \"{db}\" IS 'held'")).await
    } else {
        hold(format!("SELECT * FROM `{db}`.st_notes")).await
    };
    let err = env.purge(&a).await.expect_err("locked");
    assert!(matches!(err, TenancyError::InUse { .. }), "{err:?}");
    assert!(err.to_string().contains(db.as_str()), "{err}");
    assert!(env.database_exists(&a).await, "the database went");
    assert!(!env.records(&a).await.is_empty(), "the record went");
    drop(held);

    // As if that run had stopped right after the drop.
    exec_text(
        &env.registry,
        &if env.backend() == BackendKind::Postgres {
            format!("DROP DATABASE \"{db}\" WITH (FORCE)")
        } else {
            format!("DROP DATABASE `{db}`")
        },
    )
    .await;
    env.purge(&a).await.expect("purge again");
    assert!(env.org(&a).await.is_none(), "the row survived");
    assert!(env.records(&a).await.is_empty(), "the record survived");
    assert!(env.nothing_left(&a).await, "the login survived");
}

/// A pod that reconnects as soon as its session ends cannot slip in before
/// the drop. MySQL drops a database with sessions in it, so only Postgres
/// had the race; SQLite deletes the file whatever holds it open.
async fn purge_wins_against_a_pod_that_reconnects(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "purge_wins_against_a_pod_that_reconnects")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("repod");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.server_tenant(&a).await;
    let org = env.org(&a).await.unwrap();

    let purged = typed!(env.registry, other_pod => {
        let pod = reconnecting_pod::ReconnectingPod::start(other_pod, org).await;
        let purged = match env.backend() {
            #[cfg(feature = "postgres")]
            BackendKind::Postgres => {
                let db = db_name(&a);
                reconnecting_pod::race_the_drop(&env.url, db.as_str(), env.purge(&a)).await
            }
            _ => env.purge(&a).await,
        };
        pod.stop().await;
        purged
    });
    let left = env.database_exists(&a).await;
    env.clean(&[&a]).await;
    let out = purged.expect("purge beside a reconnecting pod");
    assert!(out.contains("  drop_database ... ok"), "{out}");
    assert!(!left, "the database survived");
}

/// A tenant whose URL was moved off the recorded database is refused
/// before anything changes, by purge and by rotation.
async fn a_moved_tenant_is_refused_before_anything_changes(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_moved_tenant_is_refused_before_anything_changes")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    let (a, b) = (slug("moved"), slug("target"));
    env.clean(&[&a, &b]).await;
    env.add_server_as("main", None).await;
    env.server_tenant(&a).await;
    // Another database the tenant now points at, as after migrate-tenant-storage.
    let admin = env.admin().await;
    let other = admin
        .create_tenant_database(
            &db_name(&b),
            &Login::new(tenant_login_name(&db_name(&b))),
            &LoginPassword::generate(),
        )
        .await
        .expect("other database");
    let moved = rustango::tenancy::seal(other.url()).expect("seal");
    admin.close().await;
    let org = env.org(&a).await.unwrap();
    Org::objects()
        .where_(Org::id.eq(org.id.get().copied().unwrap()))
        .update()
        .set("database_url", Some(moved))
        .execute(&env.registry)
        .await
        .unwrap();

    let err = env.purge(&a).await.expect_err("moved");
    assert!(
        err.to_string().contains("no longer names the database"),
        "{err}"
    );
    let org = env.org(&a).await.expect("the row stays");
    assert!(org.active, "a refused purge deactivated it");
    assert_eq!(env.records(&a).await.len(), 1, "the record stays");
    assert!(env.database_exists(&a).await && env.database_exists(&b).await);
    let (_, steps) = env.last_run(&a, RunKind::Purge).await;
    assert_eq!(steps, ["check:started", "check:failed"], "{steps:?}");
    env.clean(&[&a, &b]).await;
}

/// A database the operator brought has no record: off Postgres too a purge
/// drops it through its own URL, never through a server's admin.
async fn a_brought_database_is_dropped_off_postgres(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if env.backend() == BackendKind::Postgres {
        return;
    }
    let a = slug("brought");
    env.clean(&[&a]).await;
    let admin = env.admin().await;
    let made = admin
        .create_tenant_database(
            &db_name(&a),
            &Login::new(tenant_login_name(&db_name(&a))),
            &LoginPassword::generate(),
        )
        .await
        .expect("brought database");
    admin.close().await;
    env.provision(&ProvisionRequest::database(&a, made.url()))
        .await;
    assert!(env.records(&a).await.is_empty());

    let out = env.purge(&a).await.expect("purge");
    assert!(out.contains("drop_database ... ok"), "{out}");
    assert!(out.contains("drop_login ... skipped"), "{out}");
    assert!(env.org(&a).await.is_none());
    assert!(
        !env.database_exists(&a).await,
        "a brought database survived the purge"
    );
    env.clean(&[&a]).await;
}

/// A brought name a grant could misread (here a `'`) is still dropped:
/// a purge only ever quotes it.
async fn a_brought_database_with_a_quote_in_its_name_still_purges(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("quote");
    let odd = format!("{a}-o'k");
    let q = env.registry.dialect().quote_ident(&odd);
    exec_text(&env.registry, &format!("DROP DATABASE IF EXISTS {q}")).await;
    exec_text(&env.registry, &format!("CREATE DATABASE {q}")).await;
    let (user, pw, host, port) = env.admin_parts();
    let scheme = env.url.split_once("://").unwrap().0;
    let url = format!("{scheme}://{user}:{pw}@{host}:{port}/{odd}");
    env.provision(&ProvisionRequest::database(&a, url)).await;

    let out = env.purge(&a).await.expect("purge");
    assert!(out.contains("drop_database ... ok"), "{out}");
    assert!(env.org(&a).await.is_none());
    let left = Pool::connect_admin(&env.url, Some(&odd), T).await;
    if let Ok(p) = &left {
        p.close().await;
        exec_text(&env.registry, &format!("DROP DATABASE IF EXISTS {q}")).await;
    }
    assert!(left.is_err(), "the brought database survived the purge");
}

/// The password in `url`, which a run's trail must never hold.
fn user_of(url: &str) -> String {
    let rest = url.split_once("://").unwrap().1;
    let userinfo = rest.rsplit_once('@').unwrap().0;
    userinfo.split(':').next().unwrap().to_owned()
}

impl Env {
    /// Drop a login `adopt` made, once its database is gone.
    async fn drop_login(&self, name: &str) {
        let sql = if self.backend() == BackendKind::MySql {
            format!("DROP USER IF EXISTS '{name}'@'%'")
        } else {
            format!("DROP ROLE IF EXISTS \"{name}\"")
        };
        exec_text(&self.registry, &sql).await;
    }

    async fn login_exists(&self, name: &str) -> bool {
        let sql = if self.backend() == BackendKind::MySql {
            "SELECT count(*) FROM mysql.user WHERE User = ?"
        } else {
            "SELECT count(*) FROM pg_roles WHERE rolname = $1"
        };
        let n: Vec<(i64,)> =
            rustango::sql::raw_query_pool(sql, vec![name.to_owned().into()], &self.registry)
                .await
                .unwrap();
        n[0].0 > 0
    }
}

/// Whether `url` opens its database and runs a query there.
async fn usable(url: &str) -> bool {
    match Pool::connect(url).await {
        Ok(p) => {
            let ok = rustango::sql::raw_execute_pool("SELECT 1", Vec::new(), &p)
                .await
                .is_ok();
            p.close().await;
            ok
        }
        Err(_) => false,
    }
}

/// A tenant on the login made before 0.96 moves to its own derived login
/// without a password in its trail; the old login is dropped, the record
/// follows, `--check` passes, and a generation bump changes its password.
async fn adopt_moves_a_stored_login_to_its_own(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    let a = slug("adopt");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    if !env.server_backend() {
        env.server_tenant(&a).await;
        let out = env
            .run(&["ensure-tenant-roles", "--check", "--tenant", &a])
            .await
            .expect("a file is isolated");
        assert!(out.contains("file isolation"), "{out}");
        let err = env
            .run(&["ensure-tenant-roles", "--adopt", "--tenant", &a])
            .await
            .expect_err("no login");
        assert!(
            err.to_string().contains("SQLite tenants have no logins"),
            "{err}"
        );
        return;
    }
    let old_url = env.stored_tenant(&a).await;
    let err = env
        .run(&["ensure-tenant-roles", "--check", "--tenant", &a])
        .await
        .expect_err("a stored login is not isolated");
    assert!(
        err.to_string().contains(&format!("not isolated: {a}")),
        "{err}"
    );

    let out = env
        .run(&["ensure-tenant-roles", "--adopt", "--tenant", &a])
        .await
        .expect("adopt");
    for step in [
        "check",
        "ensure_login",
        "switch_login",
        "settle",
        "hand_over",
    ] {
        assert!(out.contains(&format!("  {step} ... ok")), "{step}: {out}");
    }
    let org = env.org(&a).await.unwrap();
    // Pods derive the password: the stored URL holds none.
    assert_eq!(password_of(org.database_url.as_deref().unwrap()), None);
    let new_url = env.resolved_url(&org).await;
    let derived = user_of(&new_url);
    assert!(derived.starts_with("rgo_t_"), "{derived}");
    assert_eq!(
        env.records(&a).await[0].login_name.as_deref(),
        Some(derived.as_str())
    );
    assert!(usable(&new_url).await, "the derived login works");
    assert!(!usable(&old_url).await, "the old login still works");
    assert!(
        !env.login_exists(&user_of(&old_url)).await,
        "the stored login stays"
    );
    let (run, steps) = env.last_run(&a, RunKind::AdoptLogin).await;
    assert_eq!(
        RunState::parse(&run.state),
        RunState::Succeeded,
        "{steps:?}"
    );
    let trail = env.trail().await;
    for pw in [
        password_of(&old_url).unwrap(),
        password_of(&new_url).unwrap(),
    ] {
        assert!(
            !out.contains(&pw) && !trail.contains(&pw),
            "a password leaked"
        );
    }
    // A shared PG server may leave other databases open to PUBLIC: that
    // reach is reported, but the login itself holds its plan exactly.
    let (res, out) = env
        .run_out(&["ensure-tenant-roles", "--check", "--tenant", &a])
        .await;
    let line = format!("own login `{derived}`:");
    assert!(out.contains(&line), "{out}");
    if res.is_err() {
        assert!(
            out.contains(&format!("{line} reachable through"))
                && !out.contains("holds beyond")
                && !out.contains(" lacks "),
            "{out}"
        );
    }

    // A second adopt is refused; a generation bump changes the password.
    let err = env
        .run(&["ensure-tenant-roles", "--adopt", "--tenant", &a])
        .await
        .expect_err("already its own");
    assert!(err.to_string().contains("already logs in"), "{err}");
    let out = env
        .run(&["ensure-tenant-roles", "--rotate-generation", "--tenant", &a])
        .await
        .expect("rotate generation");
    assert!(out.contains("  store_generation ... ok"), "{out}");
    let org = env.org(&a).await.unwrap();
    assert_eq!(org.login_generation, 1);
    let rotated = env.resolved_url(&org).await;
    assert_ne!(password_of(&rotated), password_of(&new_url));
    let new_password = password_of(&rotated).expect("a password in the URL");
    assert!(
        !out.contains(&new_password),
        "the CLI printed the new password"
    );
    // The stored URL keeps no password: it is derived at connect time.
    assert_eq!(password_of(org.database_url.as_deref().unwrap()), None);
    assert!(usable(&rotated).await, "the new generation works");
    assert!(!usable(&new_url).await, "the old generation still works");

    env.clean(&[&a]).await;
    env.drop_login(&derived).await;
}

/// A shared login is the operator's choice: adopt moves the tenant off it,
/// takes its grants on the tenant back, and never drops it.
async fn adopt_keeps_a_shared_login(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("shared");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    let shared = format!("st{}sh", std::process::id());
    let admin = env.admin().await;
    let made = admin
        .create_tenant_database(
            &db_name(&a),
            &Login::new(rustango::sql::LoginName::new(&shared).unwrap()),
            &LoginPassword::generate(),
        )
        .await
        .expect("brought database");
    admin.close().await;
    let old_url = made.url().to_owned();
    env.provision(&ProvisionRequest::database(&a, old_url.clone()))
        .await;
    let err = env
        .run(&["ensure-tenant-roles", "--check"])
        .await
        .expect_err("shared");
    assert!(err.to_string().contains(&a), "{err}");

    let out = env
        .run(&["ensure-tenant-roles", "--adopt", "--tenant", &a])
        .await
        .expect("adopt");
    assert!(out.contains("now logs in as its own login"), "{out}");
    let new_url = env.resolved_url(&env.org(&a).await.unwrap()).await;
    assert!(usable(&new_url).await);
    assert!(
        env.login_exists(&shared).await,
        "a shared login is never dropped"
    );
    assert!(
        !usable(&old_url).await,
        "the shared login keeps its grants here"
    );

    env.clean(&[&a]).await;
    env.drop_login(&user_of(&new_url)).await;
    env.drop_login(&shared).await;
}

/// A run stopped after the switch is finished by the next: it hands the
/// old login over instead of refusing a tenant already on its own login.
async fn adopt_resumes_a_stopped_hand_over(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("resume");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    let old_url = env.stored_tenant(&a).await;
    let old = user_of(&old_url);
    // What the old login holds outside the tenant stops its drop.
    let (block, unblock) = if env.backend() == BackendKind::MySql {
        (
            vec![format!(
                "CREATE DEFINER = '{old}'@'%' VIEW stray AS SELECT 1"
            )],
            "DROP VIEW stray".to_owned(),
        )
    } else {
        (
            vec![
                "CREATE TABLE stray (id INT)".to_owned(),
                format!("ALTER TABLE stray OWNER TO \"{old}\""),
            ],
            "DROP TABLE stray".to_owned(),
        )
    };
    for sql in &block {
        exec_text(&env.registry, sql).await;
    }
    let adopt = ["ensure-tenant-roles", "--adopt", "--tenant", &a];
    env.run(&adopt).await.expect_err("stopped at the hand-over");
    let (_, steps) = env.last_run(&a, RunKind::AdoptLogin).await;
    assert!(steps.iter().any(|s| s == "switch_login:ok"), "{steps:?}");
    assert!(steps.iter().any(|s| s == "hand_over:failed"), "{steps:?}");
    assert!(env.login_exists(&old).await);

    exec_text(&env.registry, &unblock).await;
    let out = env.run(&adopt).await.expect("the hand-over resumes");
    assert!(out.contains("  switch_login ... skipped"), "{out}");
    // The first run stopped at an unknown moment, so the wait is run again.
    assert!(out.contains("  settle ... ok"), "{out}");
    assert!(out.contains("  hand_over ... ok"), "{out}");
    assert!(!env.login_exists(&old).await, "the stored login stays");
    let (run, steps) = env.last_run(&a, RunKind::AdoptLogin).await;
    assert_eq!(
        RunState::parse(&run.state),
        RunState::Succeeded,
        "{steps:?}"
    );
    let err = env.run(&adopt).await.expect_err("finished");
    assert!(err.to_string().contains("already logs in"), "{err}");
    env.clean(&[&a]).await;
}

/// MySQL: an object a stopped run left missing is put back first, by the
/// next run, from what the first one kept.
async fn adopt_puts_back_what_a_stopped_run_dropped(pool: &Pool) {
    // Without SYSTEM_USER the tenant login may rebuild the admin's routine.
    if Needs::SystemUser
        .unmet(pool, "adopt_puts_back_what_a_stopped_run_dropped")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::MySql {
        return;
    }
    let a = slug("putback");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.stored_tenant(&a).await;
    // Defined by the admin, which holds SYSTEM_USER: the tenant login may
    // not drop it, so every run stops at the rebuild.
    let inside = Pool::connect_admin(&env.url, Some(&a), T).await.unwrap();
    exec_text(
        &inside,
        "CREATE DEFINER = CURRENT_USER PROCEDURE p() SELECT 1",
    )
    .await;
    let adopt = ["ensure-tenant-roles", "--adopt", "--tenant", &a];
    env.run(&adopt).await.expect_err("stopped at the rebuild");
    let (_, steps) = env.last_run(&a, RunKind::AdoptLogin).await;
    assert!(
        steps.iter().any(|s| s == "rebuild_definers:failed"),
        "{steps:?}"
    );
    // As if the run had stopped between the drop and the create.
    exec_text(&inside, "DROP PROCEDURE p").await;
    env.run(&adopt).await.expect_err("stops again");
    let back: Vec<(i64,)> = rustango::sql::raw_query_pool(
        "SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ? AND ROUTINE_NAME = 'p'",
        vec![a.clone().into()],
        &env.registry,
    )
    .await
    .unwrap();
    assert_eq!(back[0].0, 1, "the dropped procedure was not put back");
    assert!(env.trail().await.contains("put back `p`"));
    inside.close().await;
    env.clean(&[&a]).await;
}

/// Two tenants on one database would share a login: adopt refuses first.
async fn adopt_refuses_a_second_tenant_on_the_database(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("same");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    let url = env.stored_tenant(&a).await;
    let before = env.org(&a).await.unwrap().database_url;
    let mut twin = rustango::testkit::org_with(|o| {
        o.slug = slug("twin");
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = env.backend();
        o.database_url = Some(url.clone());
    });
    twin.insert(&env.registry).await.expect("twin");
    let err = env
        .run(&["ensure-tenant-roles", "--adopt", "--tenant", &a])
        .await
        .expect_err("refused");
    assert!(err.to_string().contains("use the same database"), "{err}");
    assert_eq!(env.org(&a).await.unwrap().database_url, before);
    assert!(usable(&url).await, "nothing changed");
    twin.delete(&env.registry).await.expect("twin gone");
    env.clean(&[&a]).await;
}

/// A PG 16+ admin that did not create the login is refused with what to grant.
async fn a_replaced_admin_is_told_what_it_lacks(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    let version: Vec<(i32,)> = rustango::sql::raw_query_pool(
        "SELECT current_setting('server_version_num')::int",
        Vec::new(),
        &env.registry,
    )
    .await
    .unwrap();
    if version[0].0 < 160_000 {
        return;
    }
    let a = slug("adm");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.server_tenant(&a).await;
    let second = format!("st{}second", std::process::id());
    exec_text(&env.registry, &format!("DROP ROLE IF EXISTS \"{second}\"")).await;
    exec_text(
        &env.registry,
        &format!(
            "CREATE ROLE \"{second}\" LOGIN CREATEDB CREATEROLE PASSWORD '{}'",
            secrets::password("secondpw")
        ),
    )
    .await;
    env.add_server_as("second", Some((&second, &secrets::password("secondpw"))))
        .await;
    TenantDatabase::objects()
        .where_(TenantDatabase::org_slug.eq(a.clone()))
        .update()
        .set("server_name", "second")
        .execute(&env.registry)
        .await
        .unwrap();

    let err = env.purge(&a).await.expect_err("does not own it");
    assert!(err.to_string().contains("does not own database"), "{err}");
    assert!(env.org(&a).await.unwrap().active);

    TenantDatabase::objects()
        .where_(TenantDatabase::org_slug.eq(a.clone()))
        .update()
        .set("server_name", "main")
        .execute(&env.registry)
        .await
        .unwrap();
    env.clean(&[&a]).await;
    exec_text(&env.registry, &format!("DROP ROLE \"{second}\"")).await;
}

// ------------------------------------------------------------- console

struct Console {
    app: axum::Router,
    cookie: String,
}

impl Console {
    async fn boot(env: &Env) -> Self {
        use rustango::tenancy::operator_console::{OperatorConsole, SessionSecret};
        let mut op = rustango::tenancy::Operator::new(
            "op",
            rustango::auth::passwords::hash(&secrets::password("letmein")).unwrap(),
        );
        op.insert(&env.registry).await.expect("seed operator");
        let dir = env.dir("good");
        let app = typed!(env.registry, p => {
            let pools = std::sync::Arc::new(p);
            let provisioner = provision::Provisioner::new(pools.clone(), env.url.clone(), dir).erased();
            OperatorConsole::new(pools, SessionSecret::from_env_or_random()).provisioner(provisioner).router()
        });
        let mut c = Self {
            app,
            cookie: String::new(),
        };
        let login = c
            .post(
                "/login",
                &format!(
                    "username=op&password={pw_letmein}",
                    pw_letmein = secrets::password("letmein")
                ),
            )
            .await;
        c.cookie = login.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        c
    }

    async fn get(&self, uri: &str) -> String {
        use tower::ServiceExt as _;
        let req = axum::http::Request::builder()
            .uri(uri)
            .header("cookie", &self.cookie)
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn post(&self, uri: &str, form: &str) -> axum::response::Response {
        use tower::ServiceExt as _;
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("cookie", "rustango_csrf=t")
            .header("x-csrf-token", "t")
            .header("cookie", &self.cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(form.to_owned()))
            .unwrap();
        self.app.clone().oneshot(req).await.unwrap()
    }

    /// Post `form` to `uri`, follow the redirect to a run, wait for it to end.
    async fn run(&self, env: &Env, uri: &str, form: &str) -> (ProvisioningRun, String) {
        let resp = self.post(uri, form).await;
        assert_eq!(resp.status().as_u16(), 303, "{uri}");
        let to = resp.headers()["location"].to_str().unwrap().to_owned();
        let id: i64 = to.rsplit('/').next().unwrap().parse().expect("a run id");
        for _ in 0..600 {
            let run = store::run_by_id(&env.registry, id)
                .await
                .unwrap()
                .expect("run");
            if RunState::parse(&run.state).is_terminal() {
                return (run, self.get(&to).await);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("run {id} never finished");
    }
}

/// The tenant page offers no password rotation (logins rotate with
/// `ensure-tenant-roles`); a purge runs on the run page, step by step.
async fn the_console_purges_through_the_run_page(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "the_console_purges_through_the_run_page")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    let a = slug("con");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.server_tenant(&a).await;
    let c = Console::boot(&env).await;

    let page = c.get(&format!("/orgs/{a}/edit")).await;
    assert!(!page.contains("rotate-password"), "{page}");
    let (run, page) = c
        .run(
            &env,
            &format!("/orgs/{a}/purge"),
            &format!("confirm={a}&purge_database=on"),
        )
        .await;
    assert_eq!(RunState::parse(&run.state), RunState::Succeeded, "{page}");
    assert!(
        page.contains("Purging") && page.contains("drop_database"),
        "{page}"
    );
    assert!(env.org(&a).await.is_none());
    assert!(!env.database_exists(&a).await);
}

/// One purge or rotation at a time per tenant; the record goes after the row,
/// so a retry still finds it.
async fn operations_wait_for_each_other_and_the_record_goes_last(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(
            pool,
            "operations_wait_for_each_other_and_the_record_goes_last",
        )
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    let a = slug("busy");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.server_tenant(&a).await;
    let org = env.org(&a).await.unwrap();

    // The app's setup makes databases a purge must see.
    let setup = store::open_operation_run(&env.registry, RunKind::Setup, &org, None)
        .await
        .expect("a setup run");
    let err = env.purge(&a).await.expect_err("a purge during a setup");
    let id = setup.id.get().copied().unwrap();
    assert!(
        err.to_string()
            .contains(&format!("setup or storage move (run {id}) is running")),
        "{err}"
    );
    assert!(env.org(&a).await.unwrap().active);
    store::finish_run_text(&env.registry, id, RunState::Succeeded, None)
        .await
        .unwrap();

    let running = store::open_operation_run(&env.registry, RunKind::RotatePassword, &org, None)
        .await
        .expect("first run");
    let err = env.purge(&a).await.expect_err("a second operation");
    assert!(
        err.to_string()
            .contains("another purge, password change, setup or storage move"),
        "{err}"
    );
    assert!(env.org(&a).await.unwrap().active);
    assert!(env.database_exists(&a).await);
    let id = running.id.get().copied().unwrap();
    store::finish_run_text(&env.registry, id, RunState::Failed, None)
        .await
        .unwrap();

    env.purge(&a).await.expect("purge once the other run ended");
    let (_, steps) = env.last_run(&a, RunKind::Purge).await;
    let at = |s: &str| {
        steps
            .iter()
            .position(|x| x == s)
            .unwrap_or_else(|| panic!("{s}: {steps:?}"))
    };
    assert!(at("remove_org:ok") < at("delete_record:ok"), "{steps:?}");
}

/// Another tenant's URL that can't be read might name this database: refused.
async fn an_unreadable_tenant_url_blocks_the_drop(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "an_unreadable_tenant_url_blocks_the_drop")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("unread");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.server_tenant(&a).await;
    let scheme = if env.backend() == BackendKind::Postgres {
        "postgres"
    } else {
        "mysql"
    };
    let mut other = rustango::testkit::org_with(|o| {
        o.slug = slug("bad");
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = env.backend();
        o.database_url = Some(format!("{scheme}://u:p@db.internal:notaport/x"));
    });
    other
        .insert(&env.registry)
        .await
        .expect("org with a bad URL");

    let err = env.purge(&a).await.expect_err("refused");
    assert!(err.to_string().contains("may use it"), "{err}");
    assert!(env.database_exists(&a).await, "dropped anyway");
    env.clean(&[&a]).await;
}

const ROTATED: [&str; 2] = [
    "cm90YXRlZC1zZXJ2ZXItdGVuYW50LXNlY3JldC0wMDAy",
    "cm90YXRlZC1zZXJ2ZXItdGVuYW50LXNlY3JldC0wMDAz",
];

/// Rotate the fleet secret to `next` and run `--rotate`; the previous
/// secret is then dropped, as an operator does once every pod moved.
async fn rotate_secret(env: &Env, slug: &str, previous: &str, next: &str) {
    std::env::set_var("RUSTANGO_TENANT_ROLE_SECRET", next);
    std::env::set_var("RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS", previous);
    env.run(&["ensure-tenant-roles", "--rotate", "--tenant", slug])
        .await
        .expect("rotate");
    std::env::remove_var("RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS");
}

/// An adopted tenant still connects after a secret rotation once the
/// previous secret is gone: its stored URL holds no password to go stale.
async fn an_adopted_tenant_survives_a_secret_rotation(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("rotsec");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.stored_tenant(&a).await;
    env.run(&["ensure-tenant-roles", "--adopt", "--tenant", &a])
        .await
        .expect("adopt");
    let first = std::env::var("RUSTANGO_TENANT_ROLE_SECRET").unwrap();
    rotate_secret(&env, &a, &first, ROTATED[0]).await;
    let org = env.org(&a).await.unwrap();
    let url = typed!(env.registry, p => p.resolved_database_url(&org).await);
    let url = url.expect("the stored URL holds no stale password");
    assert!(usable(&url).await, "the rotated login works");
    let derived = user_of(&url);
    prepare();
    env.clean(&[&a]).await;
    env.drop_login(&derived).await;
}

/// `--rotate` run again, as after a tenant that failed, keeps the pods still
/// on the previous secret connected where the server keeps two passwords.
async fn rotating_twice_keeps_pods_on_the_previous_secret(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("twice");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.server_tenant(&a).await;
    let old = env.resolved_url(&env.org(&a).await.unwrap()).await;
    std::env::set_var(
        "RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS",
        std::env::var("RUSTANGO_TENANT_ROLE_SECRET").unwrap(),
    );
    std::env::set_var("RUSTANGO_TENANT_ROLE_SECRET", ROTATED[0]);
    let rotate = ["ensure-tenant-roles", "--rotate", "--tenant", &a];
    let first = env.run(&rotate).await;
    let second = env.run(&rotate).await;
    let on_old = usable(&old).await;
    // It would drop the old password at once.
    let bump = ["ensure-tenant-roles", "--rotate-generation", "--tenant", &a];
    let bumped = env.run(&bump).await;
    let generation = env.org(&a).await.unwrap().login_generation;
    std::env::remove_var("RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS");
    let new = env.resolved_url(&env.org(&a).await.unwrap()).await;
    let on_new = usable(&new).await;
    let discard = ["ensure-tenant-roles", "--discard-old", "--tenant", &a];
    let discarded = env.run(&discard).await;
    let (new_after, old_after) = (usable(&new).await, usable(&old).await);
    prepare();
    env.clean(&[&a]).await;
    env.drop_login(&user_of(&new)).await;

    first.expect("rotate");
    second.expect("rotate again");
    assert_eq!(on_old, env.backend() == BackendKind::MySql, "old password");
    assert!(on_new, "new password");
    let e = bumped.expect_err("the previous secret is set").to_string();
    assert!(e.contains("PREVIOUS is still set"), "{e}");
    assert_eq!(generation, 0);
    discarded.expect("discard");
    assert!(new_after && !old_after, "{new_after} {old_after}");
}

/// A derived login's URL stored with its password is rewritten without it
/// by `ensure-tenant-roles`, even once a rotation made that password stale.
async fn ensure_strips_a_stored_derived_password(pool: &Pool) {
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("strip");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    env.stored_tenant(&a).await;
    env.run(&["ensure-tenant-roles", "--adopt", "--tenant", &a])
        .await
        .expect("adopt");
    // As an earlier adopt stored it: the URL with the current password.
    let org = env.org(&a).await.unwrap();
    let with_password = env.resolved_url(&org).await;
    Org::objects()
        .where_(Org::slug.eq(a.clone()))
        .update()
        .set("database_url", Some(with_password.clone()))
        .execute(&env.registry)
        .await
        .unwrap();
    rustango::tenancy::invalidate_org_cache();
    let first = std::env::var("RUSTANGO_TENANT_ROLE_SECRET").unwrap();
    rotate_secret(&env, &a, &first, ROTATED[1]).await;
    let out = env
        .run(&["ensure-tenant-roles", "--tenant", &a])
        .await
        .expect("ensure cures the stale password");
    assert!(out.contains(&format!("{a}: own login")), "{out}");
    let org = env.org(&a).await.unwrap();
    assert_eq!(password_of(org.database_url.as_deref().unwrap()), None);
    assert!(usable(&env.resolved_url(&org).await).await);
    let derived = user_of(&with_password);
    prepare();
    env.clean(&[&a]).await;
    env.drop_login(&derived).await;
}

/// Login secrets set in code, with no env var, make a server tenant's
/// login: the create derives as every pod of those pools does.
async fn a_create_uses_the_login_secrets_set_in_code(pool: &Pool) {
    use rustango::auth::signed_cookie::SessionSecret;
    use rustango::tenancy::logins::LoginDeriver;
    let _g = env_lock().lock().await;
    prepare();
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    let a = slug("insecret");
    env.clean(&[&a]).await;
    env.add_server_as("main", None).await;
    std::env::remove_var("RUSTANGO_TENANT_ROLE_SECRET");
    let deriver = LoginDeriver::new(SessionSecret::from_bytes(vec![42; 32]), None);
    let dir = env.dir("good");
    let request = rustango::testkit::routed(ProvisionRequest::on_server(&a, "main"));
    let url = typed!(env.registry, p => {
        let p = p.login_secrets(deriver.clone());
        let made = provision::provision_tenant_recorded(
            &p, &env.url, &dir, &request, None, None, None,
        )
        .await;
        match made {
            Ok(_) => {
                let org = env.org(&a).await.expect("org");
                p.resolved_database_url(&org).await.ok()
            }
            Err(_) => None,
        }
    });
    prepare();
    let url = url.expect("the create used the secrets in code");
    assert!(
        usable(&url).await,
        "the login has the password the pools derive"
    );
    env.clean(&[&a]).await;
    env.drop_login(&user_of(&url)).await;
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        operations_wait_for_each_other_and_the_record_goes_last,
        an_unreadable_tenant_url_blocks_the_drop,
        purge_drops_a_server_tenant_as_the_admin,
        a_tenant_with_its_own_login_upgrades_from_before_0_99,
        purge_ends_the_tenants_sessions_on_other_pods,
    purge_reports_a_locked_database_and_runs_again,
        purge_wins_against_a_pod_that_reconnects,
        a_moved_tenant_is_refused_before_anything_changes,
        a_brought_database_is_dropped_off_postgres,
        a_brought_database_with_a_quote_in_its_name_still_purges,
        adopt_moves_a_stored_login_to_its_own,
        an_adopted_tenant_survives_a_secret_rotation,
        rotating_twice_keeps_pods_on_the_previous_secret,
        ensure_strips_a_stored_derived_password,
        a_create_uses_the_login_secrets_set_in_code,
        adopt_keeps_a_shared_login,
        adopt_refuses_a_second_tenant_on_the_database,
        adopt_resumes_a_stopped_hand_over,
        adopt_puts_back_what_a_stopped_run_dropped,
        a_replaced_admin_is_told_what_it_lacks,
        the_console_purges_through_the_run_page,
    ],
}
