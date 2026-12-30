//! Creating a database-mode tenant on a saved server, on every registry
//! backend: the database, its own login, the sealed URL, the record, and
//! a full rollback when a later step fails.
//!
//! The server arms create databases and logins, so `DATABASE_URL` and
//! `MYSQL_TEST_URL` must be admin logins (MySQL: root).

#![cfg(all(feature = "tenancy", feature = "testkit", feature = "sqlite"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustango::core::tenant::{BackendKind, Org, StorageMode};
use rustango::core::Column as _;
use rustango::sql::{DatabaseName, FetcherPool as _, Login, LoginPassword, Pool};
use rustango::tenancy::manage::api::{create_tenant, CreateTenantOpts};
use rustango::tenancy::provision::{self, ProvisionRequest};
use rustango::tenancy::provision_store;
use rustango::tenancy::server_admin::{tenant_login_name, ServerAdmin};
use rustango::tenancy::{
    db_server, DbServerSpec, TenancyError, TenantDatabase, TenantPools, TlsMode,
};
use rustango::testkit::matrix::Needs;
use rustango::tri_dialect_test;

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

const KEY: &str = "tenant-provision-tri-key-0123456789abcdef";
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

/// A tenant slug unique to this process and scenario: tenant databases
/// and logins live on the shared server.
fn slug(tag: &str) -> String {
    format!("tp{}-{tag}", std::process::id())
}

fn db_name(slug: &str) -> DatabaseName {
    DatabaseName::new(slug).unwrap()
}

/// `url` pointed at database `db`.
fn on_db(url: &str, db: &str) -> String {
    let (base, rest) = url.rsplit_once('/').unwrap();
    let query = rest.split_once('?').map(|(_, q)| format!("?{q}"));
    format!("{base}/{db}{}", query.unwrap_or_default())
}

/// The password in `url`, if any.
fn password_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let userinfo = rest.rsplit_once('@')?.0;
    userinfo.split_once(':').map(|(_, p)| p.to_owned())
}

/// Run `sql` as text, not prepared: MySQL cannot prepare `CREATE TRIGGER`.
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
        let tmp = tempfile::tempdir().unwrap();
        // Server tenants log in as logins derived from this secret.
        std::env::set_var(
            "RUSTANGO_TENANT_ROLE_SECRET",
            "c2VydmVyLXRlbmFudC10cmktbG9naW4tc2VjcmV0LTAx",
        );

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
        rustango::testkit::migrate_framework(&registry)
            .await
            .expect("framework tables");
        let env = Self {
            url,
            registry,
            tmp,
            guards,
        };
        write_migrations(&env.dir("good"), &["0001_notes"]);
        // Two files creating one table: the second fails.
        write_migrations(&env.dir("broken"), &["0001_notes", "0002_again"]);
        // Migrates fine, but seeds a user the first admin then collides with.
        write_migrations(&env.dir("taken"), &["0001_notes"]);
        write_seed_user(&env.dir("taken"), "taken");
        env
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

    /// Save server `name` as the live admin, or a directory on SQLite.
    async fn add_server(&self, name: &str) {
        self.add_server_as(name, None).await;
    }

    /// [`Self::add_server`] logging in as `user` / `password` instead.
    async fn add_server_as(&self, name: &str, login: Option<(&str, &str)>) {
        let base = DbServerSpec::default()
            .with_name(name.into())
            .with_backend(self.backend())
            .with_active(true);
        if !self.server_backend() {
            let dir = match login {
                Some(_) => self.tmp.path().join("no-such-dir"),
                None => self.dir("tenants"),
            };
            let spec = base.with_sqlite_dir(Some(dir.display().to_string()));
            db_server::add(&self.registry, &spec, None)
                .await
                .expect("add server");
            return;
        }
        let rest = self.url.split_once("://").unwrap().1;
        let (userinfo, rest) = rest.rsplit_once('@').unwrap();
        let (admin, admin_pw) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (user, pw) = login.unwrap_or((admin, admin_pw));
        let authority = rest.split(['/', '?']).next().unwrap();
        let (host, port) = authority.rsplit_once(':').unwrap();
        let spec = base
            .with_host(Some(host.into()))
            .with_port(Some(port.parse().unwrap()))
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

    /// An admin on the live server, or the tenants directory.
    async fn admin(&self) -> ServerAdmin {
        if self.server_backend() {
            ServerAdmin::connect(&self.url, T).await.expect("admin")
        } else {
            ServerAdmin::sqlite_dir(self.dir("tenants"))
        }
    }

    /// Drop a tenant database left by an earlier run of this process id.
    /// Retries while a dropped pool's sessions are still closing.
    async fn clean(&self, slugs: &[&str]) {
        let admin = self.admin().await;
        for s in slugs {
            let name = db_name(s);
            let login = Login::new(tenant_login_name(&name));
            for attempt in 0.. {
                match admin.drop_tenant_database(&name, &login).await {
                    Ok(()) => break,
                    Err(e) if attempt < 50 => {
                        let _ = e;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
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

    /// The derived login a `--server` tenant `slug` logs in as; none on SQLite.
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

    /// A database for `--database-url`, made outside the engine.
    async fn bare_database(&self, slug: &str) -> String {
        if !self.server_backend() {
            let file = self.dir("tenants").join(format!("{slug}.db"));
            return format!("sqlite://{}?mode=rwc", file.display());
        }
        let admin = self.admin().await;
        let name = db_name(slug);
        let login = Login::new(tenant_login_name(&name));
        admin
            .create_tenant_database(&name, &login, &LoginPassword::generate())
            .await
            .expect("create database");
        admin.close().await;
        on_db(&self.url, slug)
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
        // The derived login is gone too: making it again works.
        let derived_free = match self.derived_login(slug) {
            Some(d) => {
                let other = DatabaseName::new(format!("{slug}-none").as_str()).unwrap();
                admin.names_free(&other, &d).await.is_ok()
            }
            None => true,
        };
        admin.close().await;
        ok && derived_free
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

    async fn provision(&self, dir: &Path, request: &ProvisionRequest) -> Result<(), TenancyError> {
        typed!(self.registry, p => provision::provision_tenant_recorded(
            &p, &self.url, dir, &rustango::testkit::routed(request.clone()), None, None, None,
        )
        .await)
        .map(drop)
    }

    async fn run(&self, dir: &Path, args: &[&str]) -> Result<String, TenancyError> {
        let args = rustango::testkit::routed_args(args);
        let mut out = Vec::new();
        typed!(self.registry, p => rustango::tenancy::manage::run_with_writer(&p, &self.url, dir, args, &mut out).await)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Every stored event message of every run, and every audit change.
    async fn trail(&self) -> String {
        use rustango::tenancy::provision_store::{events_since, ProvisioningRun};
        let mut out = String::new();
        let runs: Vec<ProvisioningRun> = ProvisioningRun::objects()
            .fetch(&self.registry)
            .await
            .unwrap();
        for run in runs {
            out.push_str(&format!("{:?} {:?}\n", run.error, run.database_url));
            let id = run.id.get().copied().unwrap_or_default();
            for e in events_since(&self.registry, id, 0).await.unwrap() {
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

    /// The step/status pairs of `slug`'s latest run.
    async fn steps(&self, slug: &str) -> Vec<String> {
        use rustango::tenancy::provision_store::{events_since, ProvisioningRun};
        let run = ProvisioningRun::objects()
            .where_(ProvisioningRun::slug.eq(slug.to_owned()))
            .order_by(&[("id", true)])
            .first(&self.registry)
            .await
            .unwrap()
            .expect("a run");
        let id = run.id.get().copied().unwrap_or_default();
        events_since(&self.registry, id, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|e| format!("{}:{}", e.step, e.status))
            .collect()
    }

    /// Make linking a run to its tenant take a while.
    async fn slow_run_links(&self) {
        let sql: &[&str] = match self.backend() {
            BackendKind::Postgres => &[
                "CREATE FUNCTION tp_slow() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN PERFORM pg_sleep(0.5); RETURN NEW; END $$",
                "CREATE TRIGGER tp_slow BEFORE UPDATE OF org_id ON rustango_provisioning_runs \
                 FOR EACH ROW EXECUTE FUNCTION tp_slow()",
            ],
            BackendKind::MySql => &["CREATE TRIGGER tp_slow \
                 BEFORE UPDATE ON rustango_provisioning_runs FOR EACH ROW BEGIN \
                 IF NOT (NEW.org_id <=> OLD.org_id) THEN DO SLEEP(0.5); END IF; END"],
            // No sleep in SQLite: count instead.
            _ => &[
                "CREATE TRIGGER tp_slow BEFORE UPDATE OF org_id ON rustango_provisioning_runs \
                 BEGIN SELECT (WITH RECURSIVE c(x) AS \
                 (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3000000) \
                 SELECT max(x) FROM c); END",
            ],
        };
        for s in sql {
            exec_text(&self.registry, s).await;
        }
    }

    /// Refuse every new `rustango_orgs` row, or allow them again.
    async fn refuse_org_inserts(&self, on: bool) {
        let sql: &[&str] = match (self.backend(), on) {
            (BackendKind::Postgres, true) => &[
                "CREATE FUNCTION tp_refuse() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'injected insert failure'; END $$",
                "CREATE TRIGGER tp_refuse BEFORE INSERT ON rustango_orgs \
                 FOR EACH ROW EXECUTE FUNCTION tp_refuse()",
            ],
            (BackendKind::Postgres, false) => &["DROP TRIGGER tp_refuse ON rustango_orgs"],
            (BackendKind::MySql, true) => {
                &["CREATE TRIGGER tp_refuse BEFORE INSERT ON rustango_orgs \
                 FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected insert failure'"]
            }
            (BackendKind::Sqlite, true) => {
                &["CREATE TRIGGER tp_refuse BEFORE INSERT ON rustango_orgs \
                 BEGIN SELECT RAISE(ABORT, 'injected insert failure'); END"]
            }
            (_, false) => &["DROP TRIGGER tp_refuse"],
            _ => unreachable!("unhandled variant"),
        };
        for s in sql {
            exec_text(&self.registry, s).await;
        }
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn scratch(guards: &mut Vec<Box<dyn std::any::Any>>, var: &str) -> String {
    let db = scratch_db::ScratchDb::create(&std::env::var(var).unwrap(), "rustango_tprov").await;
    let url = db.url().to_owned();
    guards.push(Box::new(db));
    url
}

/// Tenant migrations each creating table `tp_notes`.
fn write_migrations(dir: &Path, names: &[&str]) {
    for name in names {
        write_table_migration(dir, name, "tp_notes");
    }
}

/// A tenant migration `name` creating `table`.
fn write_table_migration(dir: &Path, name: &str, table: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let mig = rustango::migrate::Migration {
        name: name.to_owned(),
        created_at: "2026-10-25T00:00:00Z".into(),
        prev: None,
        atomic: true,
        scope: rustango::migrate::MigrationScope::Tenant,
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: serde_json::from_value(serde_json::json!({
            "tables": [{
                "name": table, "model": "T",
                "fields": [{"name": "id", "column": "id", "ty": "i64",
                            "nullable": false, "primary_key": true}]
            }]
        }))
        .unwrap(),
        forward: vec![rustango::migrate::Operation::Schema(
            rustango::migrate::SchemaChange::CreateTable(table.into()),
        )],
    };
    rustango::migrate::file::write(&dir.join(format!("{name}.json")), &mig).unwrap();
}

/// A tenant data migration inserting user `username`. Runs after the
/// system chain, which makes `rustango_users`.
fn write_seed_user(dir: &Path, username: &str) {
    let mig = rustango::migrate::Migration {
        name: "0002_seed_user".to_owned(),
        created_at: "2026-10-25T00:00:01Z".into(),
        prev: None,
        atomic: true,
        scope: rustango::migrate::MigrationScope::Tenant,
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: serde_json::from_value(serde_json::json!({
            "tables": [{
                "name": "tp_notes", "model": "T",
                "fields": [{"name": "id", "column": "id", "ty": "i64",
                            "nullable": false, "primary_key": true}]
            }]
        }))
        .unwrap(),
        forward: vec![rustango::migrate::Operation::Data(
            rustango::migrate::DataOp {
                sql: format!(
                    "INSERT INTO rustango_users (username, password_hash, is_superuser, active, \
                 created_at, data) VALUES ('{username}', 'x', false, true, CURRENT_TIMESTAMP, '{{}}')"
                ),
                reverse_sql: None,
                reversible: false,
            },
        )],
    };
    rustango::migrate::file::write(&dir.join("0002_seed_user.json"), &mig).unwrap();
}

/// The tenant is active, its URL sealed, its record written, and its own
/// login built its schema. Returns the resolved URL.
async fn assert_provisioned(env: &Env, slug: &str) -> String {
    let org = env.org(slug).await.expect("org row");
    assert!(org.active, "{slug} inactive");
    let stored = org.database_url.clone().expect("a URL");
    let url = env.resolved_url(&org).await;
    let records = env.records(slug).await;
    assert_eq!(records.len(), 1, "{records:?}");
    let r = &records[0];
    assert_eq!(
        (r.server_name.as_str(), r.database_name.as_str()),
        ("main", slug)
    );
    assert_eq!(r.org_id, org.id.get().copied());
    if env.server_backend() {
        // Its derived login's password is filled in by the pools, never stored.
        let login = env.derived_login(slug).unwrap();
        assert!(
            stored.contains(&format!("://{}@", login.name())),
            "stored with a password"
        );
        assert_eq!(r.login_name.as_deref(), Some(login.name().as_str()));
        assert!(
            url.contains(&format!("://{}:", login.name())),
            "connects as its own login"
        );
    } else {
        assert_eq!(r.login_name, None);
        assert!(stored.contains(&format!("{slug}.db")), "{stored}");
    }
    let tenant = Pool::connect(&url).await.expect("tenant connects");
    let rows: Vec<(i64,)> =
        rustango::sql::raw_query_pool("SELECT COUNT(*) FROM tp_notes", vec![], &tenant)
            .await
            .expect("its migration ran");
    assert_eq!(rows[0].0, 0);
    tenant.close().await;
    url
}

// ------------------------------------------------------------- console

struct Console {
    app: axum::Router,
    cookie: String,
}

impl Console {
    async fn boot(env: &Env, migrations: &Path) -> Self {
        Self::boot_on(&env.registry, &env.url, migrations).await
    }

    /// A console on `registry`, reached as `url`.
    async fn boot_on(registry: &Pool, url: &str, migrations: &Path) -> Self {
        use rustango::tenancy::operator_console::{OperatorConsole, SessionSecret};
        let mut op = rustango::tenancy::Operator::new(
            "op",
            rustango::auth::passwords::hash(&secrets::password("letmein")).unwrap(),
        );
        op.insert(registry).await.expect("seed operator");
        let dir = migrations.to_owned();
        let app = typed!(registry, p => {
            let pools = std::sync::Arc::new(p);
            let provisioner = provision::Provisioner::new(pools.clone(), url.to_owned(), dir).erased();
            OperatorConsole::new(pools, SessionSecret::from_env_or_random()).provisioner(provisioner).router()
        });
        Self::log_in(app).await
    }

    /// Sign in to `app` as the operator `op`.
    async fn log_in(app: axum::Router) -> Self {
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
        body(self.app.clone().oneshot(req).await.unwrap()).await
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

    /// Submit the create form for `slug` on server `main`.
    async fn create(&self, slug: &str) -> axum::response::Response {
        self.post(
            "/orgs/new",
            &format!("slug={slug}&host_pattern={slug}.localhost&storage_mode=database&database_source=server&server=main"),
        )
        .await
    }
}

async fn body(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

// ----------------------------------------------------------- scenarios

/// The console creates the database and its login, migrates as that
/// login and activates; the password appears nowhere.
async fn the_console_creates_a_tenant_on_a_saved_server(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "the_console_creates_a_tenant_on_a_saved_server")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("con");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let c = Console::boot(&env, &env.dir("good")).await;

    let page = c.get("/orgs/new").await;
    assert!(
        page.contains("Create a new database on a saved server"),
        "{page}"
    );
    assert!(page.contains(r#"<option value="main""#), "{page}");
    assert!(
        page.contains(r#"type="password" id="database_url""#),
        "{page}"
    );
    // A saved server is the default; the shared-login path says so.
    let server_radio = page
        .split(r#"value="server""#)
        .nth(1)
        .unwrap()
        .split('>')
        .next()
        .unwrap();
    assert!(server_radio.contains("checked"), "{page}");
    assert!(page.contains("not isolated"), "{page}");

    let probe = body(
        c.post(
            "/orgs/test-connection",
            "storage_mode=database&database_source=server&server=main",
        )
        .await,
    )
    .await;
    let json: serde_json::Value = serde_json::from_str(&probe).expect("json");
    assert_eq!(json["status"], "ok", "{probe}");
    assert_eq!(json["can_create_database"], true, "{probe}");

    // A refused URL comes back as an error, never as a pre-filled field.
    let foreign = if env.backend() == BackendKind::Postgres {
        "mysql"
    } else {
        "postgres"
    };
    let leak = "Leak-q7Zx-pw";
    let refused = body(
        c.post(
            "/orgs/new",
            &format!(
                "slug={a}&host_pattern={a}.localhost&storage_mode=database&database_source=url&database_url={foreign}%3A%2F%2Fu%3A{leak}%40h%2Fx"
            ),
        )
        .await,
    )
    .await;
    assert!(refused.contains("alert-error"), "{refused}");
    assert!(!refused.contains(leak), "the typed URL was sent back");

    let resp = c.create(&a).await;
    assert_eq!(resp.status().as_u16(), 303, "{}", body(resp).await);
    let run_page = resp.headers()["location"].to_str().unwrap().to_owned();
    let url = assert_provisioned(&env, &a).await;
    let steps = env.steps(&a).await;
    let mut want = vec!["create_database:ok"];
    if env.server_backend() {
        want.extend(["create_login:ok", "grant:ok"]);
    } else {
        want.extend(["create_login:skipped", "grant:skipped"]);
    }
    for s in want {
        assert!(steps.iter().any(|x| x == s), "{s} missing: {steps:?}");
    }

    // The dry check now finds the slug taken.
    let probe = body(
        c.post(
            "/orgs/test-connection",
            &format!("slug={a}&host_pattern={a}.localhost&storage_mode=database&database_source=server&server=main"),
        )
        .await,
    )
    .await;
    assert!(
        probe.contains(r#""status":"bad""#) && probe.contains("already exists"),
        "{probe}"
    );

    let in_use = db_server::get(&env.registry, "main")
        .await
        .unwrap()
        .used_by(&env.registry, &rustango::tenancy::TenantSecrets::standard())
        .await
        .unwrap();
    assert!(in_use.contains(&a), "{in_use:?}");

    if let Some(pw) = password_of(&url) {
        let shown = format!(
            "{}{}{}",
            c.get(&format!("/orgs/{run_page}")).await,
            c.get(&format!("/orgs/{a}")).await,
            env.trail().await
        );
        assert!(!shown.contains(&pw), "the tenant password was shown");
    }
    // Its tenant pool holds sessions in the database.
    drop(c);
    env.clean(&[&a]).await;
}

/// `create-tenant --server`: two tenants, each login shut out of the
/// other's database.
async fn the_cli_creates_tenants_on_a_saved_server(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "the_cli_creates_tenants_on_a_saved_server")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let (a, b) = (slug("cli-a"), slug("cli-b"));
    env.clean(&[&a, &b]).await;
    env.add_server("main").await;
    let good = env.dir("good");

    let err = env
        .run(
            &good,
            &[
                "create-tenant",
                &a,
                "--server",
                "main",
                "--database-url",
                "x",
            ],
        )
        .await
        .expect_err("both sources");
    assert!(err.to_string().contains("not both"), "{err}");

    let mut out = String::new();
    for s in [&a, &b] {
        out.push_str(
            &env.run(
                &good,
                &["create-tenant", s, "--mode", "database", "--server", "main"],
            )
            .await
            .expect("create-tenant"),
        );
    }
    assert!(out.contains(&format!("created database `{a}`")), "{out}");
    let url_a = assert_provisioned(&env, &a).await;
    let url_b = assert_provisioned(&env, &b).await;
    if let Some(pw) = password_of(&url_a) {
        assert!(!out.contains(&pw), "{out}");
        assert!(!env.trail().await.contains(&pw));
        // A's login cannot open B's database, and B's still can.
        assert!(
            Pool::connect(&on_db(&url_a, &b)).await.is_err(),
            "a reached b"
        );
        Pool::connect(&url_b)
            .await
            .expect("b connects")
            .close()
            .await;
    }
    env.clean(&[&a, &b]).await;
}

/// A migration failure drops the new database, login, record and row;
/// a retry then starts clean.
async fn a_failed_migration_drops_everything_it_made(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_failed_migration_drops_everything_it_made")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("mig");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let c = Console::boot(&env, &env.dir("broken")).await;

    let resp = c.create(&a).await;
    assert_eq!(resp.status().as_u16(), 200, "the form comes back");
    let page = body(resp).await;
    assert!(
        page.contains("migrations failed") && page.contains("dropped"),
        "{page}"
    );
    assert!(env.org(&a).await.is_none(), "the row survived");
    assert!(env.records(&a).await.is_empty(), "the record survived");
    assert!(!env.database_exists(&a).await, "the database survived");
    assert!(env.nothing_left(&a).await, "a login or database survived");
    let steps = env.steps(&a).await;
    assert!(steps.iter().any(|s| s == "rollback:ok"), "{steps:?}");

    // Nothing left in the way of a retry.
    let req = ProvisionRequest::on_server(&a, "main");
    env.provision(&env.dir("good"), &req).await.expect("retry");
    assert_provisioned(&env, &a).await;
    env.clean(&[&a]).await;
}

/// `create-tenant` fails when the tenant's migrations do, and `--resume`
/// finishes the tenant it left inactive.
async fn the_cli_fails_on_a_failed_migration_and_resumes(pool: &Pool) {
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("resume");
    env.clean(&[&a]).await;
    let url = env.bare_database(&a).await;
    let args = ["create-tenant", a.as_str(), "--database-url", url.as_str()];

    let err = env
        .run(&env.dir("broken"), &args)
        .await
        .expect_err("a failed migration must fail the verb");
    assert!(err.to_string().contains("--resume"), "{err}");
    assert!(!env.org(&a).await.expect("row kept").active);

    let err = env.run(&env.dir("good"), &args).await.expect_err("taken");
    assert!(err.to_string().contains("already exists"), "{err}");

    let resumed = [&args[..], &["--resume"]].concat();
    env.run(&env.dir("good"), &resumed).await.expect("resume");
    assert!(env.org(&a).await.expect("row").active);

    // Switched off by a way that unlinks no run, it can be switched on again.
    use rustango::sql::UpdaterPool as _;
    Org::objects()
        .where_(Org::slug.eq(a.clone()))
        .update()
        .set("active", false)
        .execute(&env.registry)
        .await
        .unwrap();
    env.run(&env.dir("good"), &["edit-tenant", a.as_str(), "--activate"])
        .await
        .expect("the finished tenant still counts as half made");
    assert!(env.org(&a).await.expect("row").active);
    env.clean(&[&a]).await;
}

/// Put the run that made `slug`'s tenant back to `running`, its last step
/// `ago`: what a killed process leaves.
async fn as_if_killed(env: &Env, slug: &str, ago: chrono::Duration) {
    use provision_store::{ProvisioningEvent, ProvisioningRun};
    use rustango::sql::UpdaterPool as _;
    let run = ProvisioningRun::objects()
        .where_(ProvisioningRun::slug.eq(slug.to_owned()))
        .where_(ProvisioningRun::org_id.is_not_null())
        .first(&env.registry)
        .await
        .unwrap()
        .expect("a run");
    let id = run.id.get().copied().unwrap();
    let at = chrono::Utc::now() - ago;
    ProvisioningRun::objects()
        .where_(ProvisioningRun::id.eq(id))
        .update()
        .set("state", "running")
        .set("started_at", at)
        .execute(&env.registry)
        .await
        .unwrap();
    ProvisioningEvent::objects()
        .where_(ProvisioningEvent::run_id.eq(id))
        .update()
        .set("at", at)
        .execute(&env.registry)
        .await
        .unwrap();
}

/// A create killed at its migrations: nothing puts the half-made tenant
/// live, and `--resume` works once the run counts as dead.
async fn a_killed_create_is_resumed_and_never_activated(pool: &Pool) {
    use rustango::tenancy::org_edit::{apply, OrgPatch};
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("killed");
    env.clean(&[&a]).await;
    let url = env.bare_database(&a).await;
    let args = ["create-tenant", a.as_str(), "--database-url", url.as_str()];
    let resume = [&args[..], &["--resume"]].concat();
    env.run(&env.dir("broken"), &args)
        .await
        .expect_err("stopped at its migrations");
    let live = OrgPatch::default().with_active(Some(true));

    // Just killed: it may still be running, and both say until when.
    as_if_killed(&env, &a, chrono::Duration::minutes(5)).await;
    let err = apply(&env.registry, &a, &live)
        .await
        .expect_err("activated beside a running create");
    assert!(err.to_string().contains("may still be running"), "{err}");
    let err = env.run(&env.dir("good"), &resume).await.expect_err("early");
    assert!(err.to_string().contains("try again after"), "{err}");
    assert!(!env.org(&a).await.expect("row").active);

    as_if_killed(&env, &a, chrono::Duration::hours(2)).await;
    let err = apply(&env.registry, &a, &live)
        .await
        .expect_err("activated a half-made tenant");
    assert!(err.to_string().contains("resume that run"), "{err}");

    as_if_killed(&env, &a, chrono::Duration::hours(2)).await;
    env.run(&env.dir("good"), &resume).await.expect("resume");
    assert!(env.org(&a).await.expect("row").active);
    env.clean(&[&a]).await;
}

/// A first admin that cannot be created rolls the run back like any other
/// step; a good one is a superuser and nothing stores its handover.
async fn a_failed_first_admin_drops_everything_it_made(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_failed_first_admin_drops_everything_it_made")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("adm");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let admin =
        |name: &str| rustango::tenancy::FirstAdmin::new("ann@acme.test", Some(name)).unwrap();

    let req = ProvisionRequest::on_server(&a, "main").with_first_admin(Some(admin("taken")));
    let err = env
        .provision(&env.dir("taken"), &req)
        .await
        .expect_err("taken");
    assert!(err.to_string().contains("taken"), "{err}");
    assert!(env.org(&a).await.is_none(), "the row survived");
    assert!(env.records(&a).await.is_empty(), "the record survived");
    assert!(env.nothing_left(&a).await, "a login or database survived");
    let steps = env.steps(&a).await;
    assert!(
        steps.iter().any(|s| s == "create_admin:failed"),
        "{steps:?}"
    );
    assert!(steps.iter().any(|s| s == "rollback:ok"), "{steps:?}");
    assert!(!steps.iter().any(|s| s == "activate:ok"), "{steps:?}");

    let req = ProvisionRequest::on_server(&a, "main").with_first_admin(Some(admin("ann")));
    if let Err(e) = env.provision(&env.dir("good"), &req).await {
        panic!("retry: {e}: {:?}", env.steps(&a).await);
    }
    let url = assert_provisioned(&env, &a).await;
    let tenant = Pool::connect(&url).await.expect("tenant");
    let users: Vec<rustango::auth::User> = rustango::auth::User::objects()
        .where_(rustango::auth::User::username.eq("ann".to_owned()))
        .fetch(&tenant)
        .await
        .unwrap();
    assert!(users.len() == 1 && users[0].is_superuser, "{users:?}");
    assert!(
        users[0].password_changed_at.is_none(),
        "a set-password link needs it unset"
    );
    tenant.close().await;
    let audit = rustango::orm::audit::list(&env.registry, &Default::default(), 500, 0)
        .await
        .unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e.source == "provision:first_admin" && e.entity_table == "rustango_users"),
        "no audit row"
    );
    env.clean(&[&a]).await;
}

/// A failed insert of the tenant row drops the new database and login.
async fn a_failed_insert_drops_what_it_made(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_failed_insert_drops_what_it_made")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("ins");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let req = ProvisionRequest::on_server(&a, "main");

    env.refuse_org_inserts(true).await;
    let err = env
        .provision(&env.dir("good"), &req)
        .await
        .expect_err("insert refused");
    env.refuse_org_inserts(false).await;
    assert!(env.org(&a).await.is_none(), "{err}");
    assert!(env.records(&a).await.is_empty(), "the record survived");
    assert!(env.nothing_left(&a).await, "a login or database survived");
    let steps = env.steps(&a).await;
    assert!(steps.iter().any(|s| s == "rollback:ok"), "{steps:?}");

    env.provision(&env.dir("good"), &req).await.expect("retry");
    assert_provisioned(&env, &a).await;
    env.clean(&[&a]).await;
}

/// A database already named as the slug is refused and left alone.
async fn an_existing_database_is_refused_and_kept(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "an_existing_database_is_refused_and_kept")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("old");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    // Someone else's database, under another login.
    let admin = env.admin().await;
    let name = db_name(&a);
    let other = Login::new(rustango::sql::LoginName::new(format!("{a}-x")).unwrap());
    admin
        .create_tenant_database(&name, &other, &LoginPassword::generate())
        .await
        .expect("pre-existing");

    // The console's dry check sees it first, and creates nothing.
    let c = Console::boot(&env, &env.dir("good")).await;
    let probe = body(
        c.post(
            "/orgs/test-connection",
            &format!("slug={a}&host_pattern={a}.localhost&storage_mode=database&database_source=server&server=main"),
        )
        .await,
    )
    .await;
    assert!(
        probe.contains("database") && probe.contains("already exists"),
        "{probe}"
    );
    assert!(env.org(&a).await.is_none());
    drop(c);

    let err = env
        .provision(&env.dir("good"), &ProvisionRequest::on_server(&a, "main"))
        .await
        .expect_err("exists");
    assert!(err.to_string().contains("already exists"), "{err}");
    assert!(
        env.database_exists(&a).await,
        "a database it did not make was dropped"
    );
    assert!(env.org(&a).await.is_none() && env.records(&a).await.is_empty());
    let steps = env.steps(&a).await;
    assert!(
        steps.iter().any(|s| s == "create_database:failed"),
        "{steps:?}"
    );
    assert!(
        !steps.iter().any(|s| s.starts_with("rollback")),
        "{steps:?}"
    );

    admin
        .drop_tenant_database(&name, &other)
        .await
        .expect("cleanup");
    admin.close().await;
}

/// A server whose admin may not provision is refused before any DDL.
async fn a_blocked_server_is_refused_before_any_ddl(pool: &Pool) {
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("weak");
    env.clean(&[&a]).await;
    let weak = format!("tp{}weak", std::process::id());
    let drop_weak = match env.backend() {
        BackendKind::Postgres => {
            exec_text(&env.registry, &format!("DROP ROLE IF EXISTS \"{weak}\"")).await;
            exec_text(
                &env.registry,
                &format!(
                    "CREATE ROLE \"{weak}\" LOGIN PASSWORD '{}' NOCREATEDB NOCREATEROLE",
                    secrets::password("weakpw")
                ),
            )
            .await;
            Some(format!("DROP ROLE \"{weak}\""))
        }
        BackendKind::MySql => {
            exec_text(&env.registry, &format!("DROP USER IF EXISTS '{weak}'@'%'")).await;
            exec_text(
                &env.registry,
                &format!(
                    "CREATE USER '{weak}'@'%' IDENTIFIED BY '{}'",
                    secrets::password("weakpw")
                ),
            )
            .await;
            Some(format!("DROP USER '{weak}'@'%'"))
        }
        BackendKind::Sqlite => None,
        _ => unreachable!("unhandled variant"),
    };
    env.add_server_as("main", Some((&weak, &secrets::password("weakpw"))))
        .await;

    let err = env
        .provision(&env.dir("good"), &ProvisionRequest::on_server(&a, "main"))
        .await
        .expect_err("blocked");
    assert!(
        err.to_string().contains("cannot create tenant databases"),
        "{err}"
    );
    assert!(!env.database_exists(&a).await);
    let steps = env.steps(&a).await;
    assert!(
        steps.iter().any(|s| s == "check_connection:failed"),
        "{steps:?}"
    );
    assert!(
        !steps.iter().any(|s| s.starts_with("create_database")),
        "{steps:?}"
    );
    if let Some(sql) = drop_weak {
        exec_text(&env.registry, &sql).await;
    }
}

/// A login without the rights (the CI and docker-compose app login: its own
/// databases only) is told what is missing and what to run, the same way
/// by the server Test, the form Test, the run and the CLI; nothing is made.
async fn a_limited_admin_is_told_what_to_grant(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_limited_admin_is_told_what_to_grant")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("lim");
    env.clean(&[&a]).await;
    let weak = format!("tp{}lim", std::process::id());
    let (want, drop_weak): (Vec<String>, Option<String>) = match env.backend() {
        BackendKind::Postgres => {
            exec_text(&env.registry, &format!("DROP ROLE IF EXISTS \"{weak}\"")).await;
            exec_text(
                &env.registry,
                &format!(
                    "CREATE ROLE \"{weak}\" LOGIN PASSWORD '{}' NOCREATEDB NOCREATEROLE",
                    secrets::password("weakpw")
                ),
            )
            .await;
            (
                vec![
                    format!(
                        "The login `{weak}` cannot create databases (CREATEDB), create logins (CREATEROLE)"
                    ),
                    format!("ALTER ROLE \"{weak}\" CREATEDB CREATEROLE;"),
                ],
                Some(format!("DROP ROLE \"{weak}\"")),
            )
        }
        BackendKind::MySql => {
            exec_text(&env.registry, &format!("DROP USER IF EXISTS '{weak}'@'%'")).await;
            exec_text(
                &env.registry,
                &format!(
                    "CREATE USER '{weak}'@'%' IDENTIFIED BY '{}'",
                    secrets::password("weakpw")
                ),
            )
            .await;
            exec_text(
                &env.registry,
                &format!("GRANT ALL PRIVILEGES ON `{weak}\\_%`.* TO '{weak}'@'%'"),
            )
            .await;
            (
                vec![
                    format!(
                        "The login `{weak}` cannot create databases (CREATE, DROP), create logins (CREATE USER) or grant rights (GRANT OPTION)."
                    ),
                    format!("GRANT CREATE, DROP, CREATE USER ON *.* TO '{weak}'@'%';"),
                    format!("GRANT ALL PRIVILEGES ON *.* TO '{weak}'@'%' WITH GRANT OPTION;"),
                    "use `root` as the server's admin login".to_owned(),
                ],
                Some(format!("DROP USER '{weak}'@'%'")),
            )
        }
        BackendKind::Sqlite => (vec!["cannot write files in".to_owned()], None),
        _ => unreachable!("unhandled variant"),
    };
    if env.server_backend() {
        env.add_server_as("main", Some((&weak, &secrets::password("weakpw"))))
            .await;
    } else {
        // A read-only directory needs Unix permission bits.
        if cfg!(not(unix)) {
            return;
        }
        // A directory the app may read but not write.
        let ro = env.dir("readonly");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let spec = DbServerSpec::default()
            .with_name("main".into())
            .with_backend(BackendKind::Sqlite)
            .with_active(true)
            .with_sqlite_dir(Some(ro.display().to_string()));
        db_server::add(&env.registry, &spec, None).await.unwrap();
    }
    let has_all = |text: &str| {
        for w in &want {
            assert!(text.contains(w.as_str()), "missing `{w}` in:\n{text}");
        }
        assert!(text.contains("existing database"), "{text}");
        assert!(!text.contains(&secrets::password("weakpw")), "{text}");
    };

    // The CLI.
    let cli = env
        .run(&env.dir("good"), &["test-db-server", "main"])
        .await
        .expect_err("not ready")
        .to_string();
    has_all(&cli);

    // The console's server Test and the form's Test.
    let c = Console::boot(&env, &env.dir("good")).await;
    let unescape = |t: &str| {
        t.replace("&#x27;", "'")
            .replace("&#39;", "'")
            .replace("&quot;", "\"")
            .replace("&#x2F;", "/")
    };
    for (uri, form) in [
        ("/db-servers/main/test".to_owned(), String::new()),
        (
            "/orgs/test-connection".to_owned(),
            "storage_mode=database&database_source=server&server=main".to_owned(),
        ),
        (
            "/orgs/test-connection".to_owned(),
            format!(
                "slug={a}&host_pattern={a}.localhost&storage_mode=database&database_source=server&server=main"
            ),
        ),
    ] {
        let probe = body(c.post(&uri, &form).await).await;
        let json: serde_json::Value = serde_json::from_str(&probe).expect("json");
        assert_eq!(json["status"], "bad", "{uri}: {probe}");
        // The server Test lists each right; the dry run sends the refusal.
        let text = if json["rights"].is_array() && !json["rights"].as_array().unwrap().is_empty() {
            assert!(probe.contains(r#""has":"no""#), "{probe}");
            format!(
                "{} {} {} {}",
                json["message"].as_str().unwrap(),
                json["fix"].as_str().unwrap_or_default(),
                json["fix_sql"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap())
                    .collect::<Vec<_>>()
                    .join(" "),
                json["alternative"].as_str().unwrap_or_default()
            )
        } else {
            json["message"].as_str().unwrap().to_owned()
        };
        has_all(&text);
    }

    // The run: refused before any DDL, with the same text, escaped.
    let page = body(c.create(&a).await).await;
    assert!(page.contains("alert-lines"), "{page}");
    assert!(!page.contains("tenancy validation"), "{page}");
    has_all(&unescape(&page));
    assert!(!env.database_exists(&a).await);
    assert!(env.org(&a).await.is_none());
    let steps = env.steps(&a).await;
    assert!(
        steps.iter().any(|s| s == "check_connection:failed"),
        "{steps:?}"
    );
    assert!(
        !steps.iter().any(|s| s.starts_with("create_database")),
        "{steps:?}"
    );
    drop(c);
    if let Some(sql) = drop_weak {
        exec_text(&env.registry, &sql).await;
    }
}

/// MySQL / MariaDB: an admin whose rights come from a role, also through a
/// nested role, may provision.
async fn a_role_based_admin_may_provision(pool: &Pool) {
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::MySql {
        return;
    }
    let a = slug("role");
    env.clean(&[&a]).await;
    let pid = std::process::id();
    let (dba, outer, direct, nested) = (
        format!("tp{pid}dba"),
        format!("tp{pid}outer"),
        format!("tp{pid}u1"),
        format!("tp{pid}u2"),
    );
    let version: Vec<(String,)> =
        rustango::sql::raw_query_pool("SELECT VERSION()", vec![], &env.registry)
            .await
            .unwrap();
    let mariadb = version[0].0.contains("MariaDB");
    for sql in [
        format!("DROP USER IF EXISTS '{direct}'@'%', '{nested}'@'%'"),
        format!("DROP ROLE IF EXISTS '{outer}', '{dba}'"),
        format!("CREATE ROLE '{dba}'"),
        format!("GRANT ALL PRIVILEGES ON *.* TO '{dba}' WITH GRANT OPTION"),
        format!("CREATE ROLE '{outer}'"),
        format!("GRANT '{dba}' TO '{outer}'"),
        format!(
            "CREATE USER '{direct}'@'%' IDENTIFIED BY '{}'",
            secrets::password("rolepw")
        ),
        format!(
            "CREATE USER '{nested}'@'%' IDENTIFIED BY '{}'",
            secrets::password("rolepw")
        ),
        format!("GRANT '{dba}' TO '{direct}'@'%'"),
        format!("GRANT '{outer}' TO '{nested}'@'%'"),
    ] {
        exec_text(&env.registry, &sql).await;
    }
    if mariadb {
        exec_text(
            &env.registry,
            &format!("SET DEFAULT ROLE '{dba}' FOR '{direct}'@'%'"),
        )
        .await;
        exec_text(
            &env.registry,
            &format!("SET DEFAULT ROLE '{outer}' FOR '{nested}'@'%'"),
        )
        .await;
    } else {
        exec_text(
            &env.registry,
            &format!("SET DEFAULT ROLE ALL TO '{direct}'@'%', '{nested}'@'%'"),
        )
        .await;
    }
    env.add_server_as("direct", Some((&direct, &secrets::password("rolepw"))))
        .await;
    env.add_server_as("main", Some((&nested, &secrets::password("rolepw"))))
        .await;
    for name in ["direct", "main"] {
        let row = db_server::get(&env.registry, name).await.unwrap();
        let report = row.probe(T).await.expect("probe");
        assert!(report.can_provision(), "{name}: {:?}", report.blocker());
    }
    env.provision(&env.dir("good"), &ProvisionRequest::on_server(&a, "main"))
        .await
        .expect("a role-based admin provisions");
    assert_provisioned(&env, &a).await;
    env.clean(&[&a]).await;
    for sql in [
        format!("DROP USER '{direct}'@'%', '{nested}'@'%'"),
        format!("DROP ROLE '{outer}', '{dba}'"),
    ] {
        exec_text(&env.registry, &sql).await;
    }
}

/// Schema mode: a registry login without CREATE on its database is
/// refused before `CREATE SCHEMA`, by the run, the form Test and the CLI.
async fn a_registry_login_without_create_is_refused_for_schemas(pool: &Pool) {
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    let a = slug("sch");
    let reg = format!("tp{}reg", std::process::id());
    exec_text(&env.registry, &format!("DROP ROLE IF EXISTS \"{reg}\"")).await;
    for sql in [
        format!("CREATE ROLE \"{reg}\" LOGIN PASSWORD 'regpw'"),
        format!("GRANT ALL ON ALL TABLES IN SCHEMA public TO \"{reg}\""),
        format!("GRANT ALL ON ALL SEQUENCES IN SCHEMA public TO \"{reg}\""),
    ] {
        exec_text(&env.registry, &sql).await;
    }
    let rest = env.url.split_once("://").unwrap().1;
    let host_db = rest.rsplit_once('@').unwrap().1;
    let url = format!("postgres://{reg}:regpw@{host_db}");
    let db = host_db
        .split('/')
        .nth(1)
        .unwrap()
        .split('?')
        .next()
        .unwrap()
        .to_owned();
    let restricted = Pool::connect(&url).await.expect("restricted registry");
    let want = [
        format!(
            "The registry's login `{reg}` (DB_USER or DATABASE_URL) cannot create schemas in database `{db}` (CREATE)."
        ),
        format!("GRANT CREATE ON DATABASE \"{db}\" TO \"{reg}\";"),
    ];
    let has_all = |text: &str| {
        for w in &want {
            assert!(text.contains(w.as_str()), "missing `{w}` in:\n{text}");
        }
        assert!(!text.contains("regpw"), "{text}");
    };

    let req = rustango::testkit::routed(ProvisionRequest::new(
        &a,
        rustango::tenancy::provision::TenantStorage::Schema(None),
    ));
    let err = typed!(restricted, p => provision::provision_tenant_recorded(
        &p, &url, &env.dir("good"), &req, None, None, None,
    )
    .await)
    .map(drop)
    .expect_err("refused");
    has_all(&err.to_string());
    let cli = typed!(restricted, p => rustango::tenancy::manage::run_with_writer(
        &p, &url, &env.dir("good"),
        rustango::testkit::routed_args(&["create-tenant", a.as_str(), "--mode", "schema"]),
        &mut Vec::new(),
    ).await)
    .expect_err("refused")
    .to_string();
    has_all(&cli);
    let c = Console::boot_on(&restricted, &url, &env.dir("good")).await;
    let probe = body(
        c.post(
            "/orgs/test-connection",
            &format!("slug={a}&host_pattern={a}.localhost&storage_mode=schema"),
        )
        .await,
    )
    .await;
    let json: serde_json::Value = serde_json::from_str(&probe).expect("json");
    assert_eq!(json["status"], "bad", "{probe}");
    has_all(&format!("{} {}", json["message"], json["fix_sql"]).replace("\\\"", "\""));

    let schemas: Vec<(i64,)> = rustango::sql::raw_query_pool(
        &format!("SELECT COUNT(*) FROM pg_namespace WHERE nspname = '{a}'"),
        vec![],
        &env.registry,
    )
    .await
    .unwrap();
    assert_eq!(schemas[0].0, 0, "a schema was made");
    assert!(env.org(&a).await.is_none());
    let steps = env.steps(&a).await;
    assert!(
        steps.iter().any(|s| s == "check_connection:failed"),
        "{steps:?}"
    );
    assert!(
        !steps.iter().any(|s| s.starts_with("provision_storage")),
        "{steps:?}"
    );

    // With the right granted, the same request passes the check.
    exec_text(
        &env.registry,
        &format!("GRANT CREATE ON DATABASE \"{db}\" TO \"{reg}\""),
    )
    .await;
    let probe = body(c.post("/orgs/test-connection", "storage_mode=schema").await).await;
    assert!(probe.contains(r#""status":"ok""#), "{probe}");
    drop(c);
    restricted.close().await;
    for sql in [
        format!("DROP OWNED BY \"{reg}\""),
        format!("DROP ROLE \"{reg}\""),
    ] {
        exec_text(&env.registry, &sql).await;
    }
}

/// `api::create_tenant` takes the server path too; a backend other than
/// the registry's is refused.
async fn the_api_creates_on_a_saved_server(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "the_api_creates_on_a_saved_server")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("api");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let good = env.dir("good");
    let opts = || {
        CreateTenantOpts::default()
            .with_mode(StorageMode::Database)
            .with_database_server(Some("main".into()))
    };
    let both = opts().with_database_url(Some("x".into()));
    let err = typed!(env.registry, p => create_tenant(&p, &env.url, &good, &a, rustango::testkit::routed_opts(&a, both)).await)
        .expect_err("both sources");
    assert!(err.to_string().contains("not both"), "{err}");
    let other = if env.server_backend() {
        BackendKind::Sqlite
    } else {
        BackendKind::Postgres
    };
    let wrong = opts().with_backend(Some(other));
    let err = typed!(env.registry, p => create_tenant(&p, &env.url, &good, &a, rustango::testkit::routed_opts(&a, wrong)).await)
        .expect_err("another backend");
    assert!(err.to_string().contains("registry runs on"), "{err}");

    typed!(env.registry, p => create_tenant(&p, &env.url, &good, &a, rustango::testkit::routed_opts(&a, opts())).await)
        .expect("created");
    assert_provisioned(&env, &a).await;
    env.clean(&[&a]).await;

    // A recorded database keeps its server in use, tenant row or not.
    let mut ghost = TenantDatabase::new("ghost", "main", "ghost");
    ghost.insert(&env.registry).await.unwrap();
    // Only the record is left to say so.
    let orgs = Org::objects()
        .where_(Org::slug.eq(a.clone()))
        .compile_delete()
        .unwrap();
    rustango::sql::delete_pool(&orgs, &env.registry)
        .await
        .unwrap();
    let records = TenantDatabase::objects()
        .where_(TenantDatabase::org_slug.eq(a.clone()))
        .compile_delete()
        .unwrap();
    rustango::sql::delete_pool(&records, &env.registry)
        .await
        .unwrap();
    let err = env
        .run(&good, &["remove-db-server", "main"])
        .await
        .expect_err("in use");
    assert!(err.to_string().contains("ghost"), "{err}");
}

/// The new login signs in as it is made, before anything is registered; a
/// login the server will not admit is rolled back. MySQL: a more specific account of
/// the same name shadows it.
async fn a_login_that_cannot_sign_in_is_rolled_back(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_login_that_cannot_sign_in_is_rolled_back")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("shadow");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let req = ProvisionRequest::on_server(&a, "main");
    if env.backend() != BackendKind::MySql {
        env.provision(&env.dir("good"), &req)
            .await
            .expect("created");
        let want = if env.server_backend() {
            "check_login:ok"
        } else {
            "check_login:skipped"
        };
        assert!(
            env.steps(&a).await.iter().any(|s| s == want),
            "{:?}",
            env.steps(&a).await
        );
        env.clean(&[&a]).await;
        return;
    }
    // This client's address, as the server sees it.
    let rows: Vec<(String,)> = rustango::sql::raw_query_pool(
        "SELECT CAST(SUBSTRING_INDEX(USER(), '@', -1) AS CHAR)",
        vec![],
        &env.registry,
    )
    .await
    .unwrap();
    let login = env.derived_login(&a).unwrap();
    let shadow = format!("'{}'@'{}'", login.name(), rows[0].0);
    exec_text(&env.registry, &format!("DROP USER IF EXISTS {shadow}")).await;
    exec_text(
        &env.registry,
        &format!("CREATE USER {shadow} IDENTIFIED BY 'other-pw'"),
    )
    .await;

    let err = env
        .provision(&env.dir("good"), &req)
        .await
        .expect_err("shadowed");
    exec_text(&env.registry, &format!("DROP USER {shadow}")).await;
    let msg = err.to_string();
    assert!(
        msg.contains("cannot sign in") && msg.contains("shadow"),
        "{msg}"
    );
    assert!(
        env.org(&a).await.is_none() && env.records(&a).await.is_empty(),
        "{msg}"
    );
    assert!(env.nothing_left(&a).await, "the database or login survived");
    let steps = env.steps(&a).await;
    // The login service tries the login as it makes it.
    assert!(
        steps.iter().any(|s| s == "create_login:failed"),
        "{steps:?}"
    );
    assert!(steps.iter().any(|s| s == "rollback:ok"), "{steps:?}");
}

/// MySQL: the tenant database takes the registry's collation, not
/// utf8mb4's default, which ignores case.
async fn the_tenant_database_takes_the_registry_collation(pool: &Pool) {
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::MySql {
        return;
    }
    let a = slug("coll");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    exec_text(&env.registry, "ALTER DATABASE COLLATE utf8mb4_0900_as_cs").await;
    env.provision(&env.dir("good"), &ProvisionRequest::on_server(&a, "main"))
        .await
        .expect("created");
    let rows: Vec<(String,)> = rustango::sql::raw_query_pool(
        "SELECT CAST(DEFAULT_COLLATION_NAME AS CHAR) FROM information_schema.SCHEMATA \
         WHERE SCHEMA_NAME = ?",
        vec![a.clone().into()],
        &env.registry,
    )
    .await
    .unwrap();
    assert_eq!(rows[0].0, "utf8mb4_0900_as_cs");
    env.clean(&[&a]).await;
}

/// A failure at the login check or at activate drops everything the run
/// made, and the error names what was undone.
async fn late_failures_roll_back(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "late_failures_roll_back")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    env.add_server("main").await;
    for step in ["check_login", "activate"] {
        // A SQLite tenant has no login, so nothing to check.
        if step == "check_login" && !env.server_backend() {
            continue;
        }
        let a = slug(&format!("late-{}", &step[..3]));
        env.clean(&[&a]).await;
        std::env::set_var("RUSTANGO_PROVISION_FAIL_AT", step);
        let err = env
            .provision(&env.dir("good"), &ProvisionRequest::on_server(&a, "main"))
            .await
            .expect_err("injected");
        std::env::remove_var("RUSTANGO_PROVISION_FAIL_AT");
        let msg = err.to_string();
        assert!(msg.contains("dropped"), "{step}: {msg}");
        assert!(env.org(&a).await.is_none(), "{step}: the row survived");
        assert!(
            env.records(&a).await.is_empty(),
            "{step}: the record survived"
        );
        assert!(
            env.nothing_left(&a).await,
            "{step}: the database or login survived"
        );
        let steps = env.steps(&a).await;
        assert!(
            steps.iter().any(|s| s == "rollback:ok"),
            "{step}: {steps:?}"
        );
    }
}

/// A failed login create ends the sessions in the database it made, so
/// neither is left behind.
async fn a_failed_login_create_drops_a_database_in_use(pool: &Pool) {
    use rustango::tenancy::provision::{ProvisionEvent, ProvisionStep, StepStatus};
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    if !env.server_backend() {
        return;
    }
    env.add_server("main").await;
    let a = slug("inuse");
    env.clean(&[&a]).await;
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(Some(released));
    let url = on_db(&env.url, &a);
    // On its own thread and runtime: the observer may not await.
    let hold_open = |e: ProvisionEvent| {
        let ProvisionEvent::Step { step, status } = e else {
            return;
        };
        if step != ProvisionStep::CreateLogin || !matches!(status, StepStatus::Started) {
            return;
        }
        let Some(released) = released.lock().unwrap().take() else {
            return;
        };
        let (open, opened) = std::sync::mpsc::channel();
        let url = url.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _pool = rt.block_on(Pool::connect(&url)).expect("a session inside");
            open.send(()).unwrap();
            let _ = released.recv();
        });
        opened.recv().expect("the session is open");
    };
    std::env::set_var("RUSTANGO_PROVISION_FAIL_AT", "create_login");
    let request = rustango::testkit::routed(ProvisionRequest::on_server(&a, "main"));
    let done = typed!(env.registry, p => provision::provision_tenant_recorded(
        &p, &env.url, &env.dir("good"), &request, Some(&hold_open), None, None,
    )
    .await)
    .map(drop);
    std::env::remove_var("RUSTANGO_PROVISION_FAIL_AT");
    let steps = env.steps(&a).await;
    let clean = env.nothing_left(&a).await;
    drop(release);
    done.expect_err("injected");
    assert!(clean, "the database or login survived: {steps:?}");
    assert!(env.records(&a).await.is_empty(), "the record survived");
    assert!(steps.iter().any(|s| s == "rollback:ok"), "{steps:?}");
}

/// A record an interrupted run left is reclaimed when it says the database
/// is rustango's; a fresh one means a run is in progress and is refused.
async fn an_interrupted_run_is_reclaimed(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "an_interrupted_run_is_reclaimed")
        .await
    {
        return;
    }
    use rustango::sql::UpdaterPool as _;
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("intr");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    // What a run killed after its CREATE leaves behind.
    let admin = env.admin().await;
    let name = db_name(&a);
    admin
        .create_tenant_database(
            &name,
            &Login::new(tenant_login_name(&name)),
            &LoginPassword::generate(),
        )
        .await
        .expect("leftover");
    admin.close().await;
    let mut record = TenantDatabase::new(a.clone(), "main", a.clone());
    record.created = true;
    record.insert(&env.registry).await.unwrap();
    let req = ProvisionRequest::on_server(&a, "main");

    let err = env
        .provision(&env.dir("good"), &req)
        .await
        .expect_err("in progress");
    assert!(err.to_string().contains("another run"), "{err}");
    assert!(
        env.database_exists(&a).await,
        "a run in progress lost its database"
    );

    TenantDatabase::objects()
        .where_(TenantDatabase::org_slug.eq(a.clone()))
        .update()
        .set(
            "created_at",
            chrono::Utc::now() - chrono::Duration::hours(1),
        )
        .execute(&env.registry)
        .await
        .unwrap();
    env.provision(&env.dir("good"), &req)
        .await
        .expect("reclaimed and created");
    assert_provisioned(&env, &a).await;
    let steps = env.steps(&a).await;
    assert!(steps.iter().any(|s| s == "rollback:ok"), "{steps:?}");
    env.clean(&[&a]).await;
}

/// A reclaim drops the login its record names, never one derived from
/// the database name: a tenant's login may have been renamed since.
async fn a_reclaim_drops_the_recorded_login(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_reclaim_drops_the_recorded_login")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("rlog");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let admin = env.admin().await;
    let name = db_name(&a);
    let recorded = Login::new(rustango::sql::LoginName::new(format!("{a}_own")).unwrap());
    admin
        .create_tenant_database(&name, &recorded, &LoginPassword::generate())
        .await
        .expect("leftover");
    let mut record = TenantDatabase::new(a.clone(), "main", a.clone());
    record.created = true;
    record.login_name = (env.backend() != BackendKind::Sqlite).then(|| recorded.name().to_string());
    record.insert(&env.registry).await.unwrap();
    {
        use rustango::sql::UpdaterPool as _;
        TenantDatabase::objects()
            .where_(TenantDatabase::org_slug.eq(a.clone()))
            .update()
            .set(
                "created_at",
                chrono::Utc::now() - chrono::Duration::hours(1),
            )
            .execute(&env.registry)
            .await
            .unwrap();
    }
    env.provision(&env.dir("good"), &ProvisionRequest::on_server(&a, "main"))
        .await
        .expect("reclaimed and created");
    let other = DatabaseName::new(format!("{a}-none").as_str()).unwrap();
    let left = admin.names_free(&other, &recorded).await;
    admin.close().await;
    assert!(left.is_ok(), "the recorded login survived: {left:?}");
    env.clean(&[&a]).await;
    let admin = env.admin().await;
    let _ = admin.drop_login(&recorded).await;
    admin.close().await;
}

/// A project root with an app's migrations: `migrations/` and `blog/migrations/`.
fn project_root(env: &Env) -> PathBuf {
    let root = env.dir("project");
    write_migrations(&root.join("migrations"), &["0001_notes"]);
    write_table_migration(
        &root.join("blog").join("migrations"),
        "0001_posts",
        "tp_posts",
    );
    root
}

/// The tenant at `url` has the app's table too.
async fn assert_app_migrated(url: &str) {
    let tenant = Pool::connect(url).await.expect("tenant connects");
    rustango::sql::raw_query_pool::<(i64,)>("SELECT COUNT(*) FROM tp_posts", vec![], &tenant)
        .await
        .expect("the app's migration ran");
    tenant.close().await;
}

/// The engine takes a project root and migrates every app dir in it.
async fn the_engine_migrates_every_app_dir(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "the_engine_migrates_every_app_dir")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("root");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    env.provision(
        &project_root(&env),
        &ProvisionRequest::on_server(&a, "main"),
    )
    .await
    .expect("created");
    let url = assert_provisioned(&env, &a).await;
    assert_app_migrated(&url).await;
    // The project's one system chain; the app folder gets none.
    assert!(!env.dir("project").join("blog/system").exists());
    env.clean(&[&a]).await;
}

/// `api::create_tenant` runs the engine: its run records every step.
async fn the_api_runs_the_engine_steps(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "the_api_runs_the_engine_steps")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("apisteps");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let opts = CreateTenantOpts::default()
        .with_mode(StorageMode::Database)
        .with_database_server(Some("main".into()));
    let root = project_root(&env);
    typed!(env.registry, p => create_tenant(&p, &env.url, &root, &a, rustango::testkit::routed_opts(&a, opts)).await).expect("created");
    let url = assert_provisioned(&env, &a).await;
    assert_app_migrated(&url).await;
    let steps = env.steps(&a).await;
    for step in [
        "validate:ok",
        "check_connection:ok",
        "register_org:ok",
        "migrate:ok",
        "activate:ok",
    ] {
        assert!(steps.iter().any(|s| s == step), "{step}: {steps:?}");
    }
    env.clean(&[&a]).await;
}

/// Two creates of one slug at once: one tenant, one clear refusal.
async fn concurrent_creates_make_one_tenant(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "concurrent_creates_make_one_tenant")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("race");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let req = ProvisionRequest::on_server(&a, "main");
    let good = env.dir("good");
    let (x, y) = tokio::join!(env.provision(&good, &req), env.provision(&good, &req));
    assert_eq!(x.is_ok() as u8 + y.is_ok() as u8, 1, "{x:?} {y:?}");
    assert_provisioned(&env, &a).await;
    env.clean(&[&a]).await;
}

/// Provision each request at the same moment; the final slug, or the error.
async fn at_once(env: &Env, requests: Vec<ProvisionRequest>) -> Vec<Result<String, TenancyError>> {
    let good = env.dir("good");
    let creates = requests.into_iter().map(|request| {
        let good = good.clone();
        async move {
            typed!(env.registry, p => provision::provision_tenant_recorded(
                &p, &env.url, &good, &request, None, None, None,
            )
            .await)
            .map(|(_, outcome)| outcome.slug)
        }
    });
    futures_util::future::join_all(creates).await
}

/// Every loser says the name is taken and nothing about dropping it.
fn assert_taken(results: &[Result<String, TenancyError>]) {
    for e in results.iter().filter_map(|r| r.as_ref().err()) {
        assert!(matches!(e, TenancyError::Taken(_)), "{e:?}");
        assert!(!e.to_string().to_lowercase().contains("drop"), "{e}");
    }
}

/// Three creates of one display name at once: three tenants, each with its
/// own slug, host, database and login.
async fn one_name_at_once_makes_a_tenant_each(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "one_name_at_once_makes_a_tenant_each")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let a = slug("same");
    let all = [a.clone(), format!("{a}-2"), format!("{a}-3")];
    env.clean(&[&all[0], &all[1], &all[2]]).await;
    env.add_server("main").await;
    std::env::set_var("RUSTANGO_APEX_DOMAIN", "apex.test");
    let made = at_once(&env, vec![ProvisionRequest::named(a.clone()); 3]).await;
    std::env::remove_var("RUSTANGO_APEX_DOMAIN");
    let mut slugs: Vec<String> = made
        .into_iter()
        .map(|r| r.expect("a taken slug makes the next one"))
        .collect();
    slugs.sort();
    // The third try may already pick a random ending.
    assert_eq!(slugs[0], a);
    slugs.dedup();
    assert_eq!(slugs.len(), 3, "{slugs:?}");
    for s in &slugs {
        assert_provisioned(&env, s).await;
        let org = env.org(s).await.unwrap();
        assert_eq!(org.host_pattern, Some(format!("{s}.apex.test")));
        let steps = env.steps(s).await;
        assert!(steps.iter().any(|x| x == "activate:ok"), "{steps:?}");
    }
    let slugs: Vec<&str> = slugs.iter().map(String::as_str).collect();
    env.clean(&slugs).await;
}

/// Three creates of one chosen slug at once: one tenant, two clear refusals,
/// and nothing of the winner's is touched.
async fn one_chosen_slug_at_once_is_refused_as_taken(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "one_chosen_slug_at_once_is_refused_as_taken")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("chosen");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let request = rustango::testkit::routed(ProvisionRequest::on_server(&a, "main"));
    let made = at_once(&env, vec![request; 3]).await;
    assert_eq!(made.iter().filter(|r| r.is_ok()).count(), 1, "{made:?}");
    assert_taken(&made);
    assert_provisioned(&env, &a).await;
    env.clean(&[&a]).await;
}

/// The same two races for schema tenants.
async fn schema_tenants_race_for_a_name(pool: &Pool) {
    use rustango::tenancy::decommission::{decommission, Action};
    use rustango::tenancy::provision::TenantStorage;
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    if env.backend() != BackendKind::Postgres {
        return;
    }
    let a = slug("sch-same");
    let named = ProvisionRequest::named(a.clone()).with_storage(TenantStorage::Schema(None));
    std::env::set_var("RUSTANGO_APEX_DOMAIN", "apex.test");
    let made = at_once(&env, vec![named; 3]).await;
    std::env::remove_var("RUSTANGO_APEX_DOMAIN");
    let mut slugs: Vec<String> = made
        .into_iter()
        .map(|r| r.expect("a taken slug makes the next one"))
        .collect();

    let b = slug("sch-chosen");
    let chosen = rustango::testkit::routed(ProvisionRequest::new(&b, TenantStorage::Schema(None)));
    let made = at_once(&env, vec![chosen; 3]).await;
    assert_eq!(made.iter().filter(|r| r.is_ok()).count(), 1, "{made:?}");
    assert_taken(&made);
    slugs.push(b);

    slugs.sort();
    slugs.dedup();
    assert_eq!(slugs.len(), 4, "{slugs:?}");
    for s in &slugs {
        let org = env.org(s).await.expect("org row");
        assert!(org.active, "{s} inactive");
        // Its own schema and login, with the tables its migration made.
        typed!(env.registry, p => {
            let tenant = p.scoped_pool(&org).await.expect("signs in");
            let here: Vec<(String, i64)> = rustango::sql::raw_query_pool(
                "SELECT current_schema()::text, (SELECT COUNT(*) FROM tp_notes)",
                vec![],
                &tenant,
            )
            .await
            .expect("its table");
            assert_eq!(here[0], (s.clone(), 0));
            tenant.close().await;
            decommission(&p, s, Action::Purge { purge_database: false })
                .await
                .expect("purge");
        });
    }
}

// ------------------------------------------------- names and app hooks

/// Whether database `name` exists on the env's server, or as a file.
async fn named_database_exists(env: &Env, name: &str) -> bool {
    if !env.server_backend() {
        return env.dir("tenants").join(format!("{name}.db")).exists();
    }
    env.database_exists(name).await
}

/// The main database name recorded for `slug`.
async fn main_database(env: &Env, slug: &str) -> String {
    let org = env.org(slug).await.expect("the tenant");
    TenantDatabase::of_org(&env.registry, &org)
        .await
        .expect("records")
        .expect("a record")
        .database_name
}

/// A name alone makes the slug, picks the only saved server, names the
/// database by the template, runs the app's steps and its extra database,
/// and a purge drops both databases.
async fn a_name_alone_creates_a_tenant_with_app_setup(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_name_alone_creates_a_tenant_with_app_setup")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    env.add_server("main").await;
    let good = env.dir("good");
    let a = slug("café-named");
    // The slug made from the name.
    let a = a.replace('é', "e");
    let name = format!("TP{} Café Named", std::process::id());
    typed!(env.registry, p => named_create(&env, &good, p, &name, &a).await);
}

async fn named_create<DB: rustango::tenancy::TenantDb>(
    env: &Env,
    dir: &Path,
    pools: TenantPools<DB>,
    name: &str,
    expected: &str,
) {
    use rustango::tenancy::decommission::{decommission, Action};
    use rustango::tenancy::DatabaseNameTemplate;
    let purged = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, bool)>::new()));
    let pools = pools
        .tenant_database_name_template(DatabaseNameTemplate::parse("tpl_{random:10}").unwrap())
        .on_tenant_provisioned(|ctx| async move {
            ctx.create_database("{own}_extra").await?;
            // A rerun asks again; the tenant already has it.
            ctx.create_database("{own}_extra").await?;
            ctx.step("seed", async { Ok(()) }).await?;
            Ok(())
        })
        .on_tenant_purged({
            let purged = purged.clone();
            move |p| {
                let purged = purged.clone();
                async move {
                    // Before the storage goes: the tenant's pool still works.
                    let open = p.pool().is_some();
                    purged.lock().unwrap().push((p.org().slug.clone(), open));
                    Ok(())
                }
            }
        });
    let mut request = ProvisionRequest::named(name);
    request.host_pattern = Some(format!("{expected}.localhost"));
    let (_, outcome) =
        provision::provision_tenant_recorded(&pools, &env.url, dir, &request, None, None, None)
            .await
            .expect("a name alone is enough");
    assert_eq!(outcome.slug, expected);
    let own = main_database(env, expected).await;
    assert!(own.starts_with("tpl_") && own.len() == 14, "{own}");
    let extra = format!("{own}_extra");
    assert!(named_database_exists(env, &own).await, "{own}");
    assert!(named_database_exists(env, &extra).await, "{extra}");
    let steps = env.steps(expected).await;
    for step in ["app:seed:ok", "app_database:ok", "activate:ok"] {
        assert!(steps.iter().any(|s| s == step), "{step}: {steps:?}");
    }
    // The setup ran before the tenant went live.
    let seed = steps.iter().position(|s| s == "app:seed:ok").unwrap();
    let live = steps.iter().position(|s| s == "activate:ok").unwrap();
    assert!(seed < live, "{steps:?}");

    // Rerun: the extra database is kept, nothing new is made.
    provision::rerun_setup(&pools, expected, Some("test"))
        .await
        .expect("rerun");
    assert_eq!(env.records(expected).await.len(), 2);

    let report = decommission(
        &pools,
        expected,
        Action::Purge {
            purge_database: true,
        },
    )
    .await
    .expect("purge");
    assert_eq!(report.app_databases_dropped, vec![extra.clone()]);
    assert_eq!(
        *purged.lock().unwrap(),
        vec![(expected.to_owned(), true)],
        "on_tenant_purged ran once, with the pool"
    );
    assert!(!named_database_exists(env, &extra).await, "{extra} left");
    assert!(!named_database_exists(env, &own).await, "{own} left");
    assert!(env.records(expected).await.is_empty());
}

/// A failing app hook undoes its own work, drops its database and rolls
/// the tenant back.
async fn a_failing_app_hook_rolls_back(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_failing_app_hook_rolls_back")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("hook-fails");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let good = env.dir("good");
    let undone = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = undone.clone();
    let ok = typed!(env.registry, p => {
        let undone = undone.clone();
        let p = p.on_tenant_provisioned(move |ctx| {
            let undone = undone.clone();
            async move {
                ctx.create_database("{own}_extra").await?;
                ctx.on_rollback(move || async move {
                    undone.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                });
                ctx.step("boom", async { Err::<(), _>("injected hook failure".into()) })
                    .await
            }
        });
        provision::provision_tenant_recorded(
            &p, &env.url, &good,
            &rustango::testkit::routed(ProvisionRequest::on_server(&a, "main")),
            None, None, None,
        )
        .await
    });
    let err = ok.expect_err("the hook fails the run");
    // The hook's failure, and what the rollback dropped; never the cause.
    let text = err.to_string();
    assert!(text.contains("dropped"), "{text}");
    assert!(!text.contains("injected hook failure"), "{text}");
    assert!(seen.load(std::sync::atomic::Ordering::SeqCst), "undo ran");
    assert!(env.org(&a).await.is_none(), "the tenant is gone");
    assert!(env.records(&a).await.is_empty(), "the records are gone");
    assert!(
        !named_database_exists(&env, &format!("{a}_extra")).await,
        "the extra database is gone"
    );
    assert!(env.nothing_left(&a).await, "the tenant's database is gone");
    let steps = env.steps(&a).await;
    assert!(steps.iter().any(|s| s == "app:boom:failed"), "{steps:?}");
    // The cause is withheld from the run.
    assert!(!env.trail().await.contains("injected hook failure"));
}

/// An app that makes the first admin itself: rustango makes none, and the
/// app's link is the handover.
async fn the_app_makes_the_first_admin(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "the_app_makes_the_first_admin")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("app-admin");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let good = env.dir("good");
    let asked = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let got = asked.clone();
    let outcome = typed!(env.registry, p => {
        let asked = asked.clone();
        let p = p.on_first_admin(move |req| {
            let asked = asked.clone();
            async move {
                *asked.lock().unwrap() = req.admin().email().to_owned();
                Ok(rustango::tenancy::AppAdmin::new()
                    .user_id(7)
                    .set_password_link("https://app.example/invite/abc"))
            }
        });
        let mut request = rustango::testkit::routed(ProvisionRequest::on_server(&a, "main"));
        request.first_admin =
            Some(rustango::tenancy::FirstAdmin::new("owner@example.com", None).unwrap());
        provision::provision_tenant_recorded(&p, &env.url, &good, &request, None, None, None)
            .await
            .expect("provisioned")
            .1
    });
    assert_eq!(*got.lock().unwrap(), "owner@example.com");
    let admin = outcome.first_admin.expect("the app's admin");
    assert!(admin.made_by_app());
    assert_eq!(admin.user_id, 7);
    env.clean(&[&a]).await;
}

/// `SELECT COUNT(*)` on any backend.
async fn count(pool: &Pool, sql: &str) -> i64 {
    use rustango::testkit::sql::query_scalar;
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => query_scalar::<_, i64>(sql).fetch_one(p).await.expect(sql),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => query_scalar::<_, i64>(sql).fetch_one(p).await.expect(sql),
        Pool::Sqlite(p) => query_scalar::<_, i64>(sql).fetch_one(p).await.expect(sql),
        _ => unreachable!("unhandled variant"),
    }
}

/// A record of an app database rustango never made (`created = false`):
/// the purge deletes the record and leaves the database alone.
async fn a_purge_keeps_an_app_database_it_did_not_make(pool: &Pool) {
    use rustango::tenancy::decommission::{decommission, Action};
    if Needs::TenantDatabases
        .unmet(pool, "a_purge_keeps_an_app_database_it_did_not_make")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("keeps");
    let theirs = format!("{a}-theirs");
    env.clean(&[&a, &theirs]).await;
    env.add_server("main").await;
    if env.server_backend() {
        env.bare_database(&theirs).await;
    } else {
        std::fs::write(env.dir("tenants").join(format!("{theirs}.db")), b"").unwrap();
    }
    let good = env.dir("good");
    env.provision(
        &good,
        &rustango::testkit::routed(ProvisionRequest::on_server(&a, "main")),
    )
    .await
    .expect("provisioned");
    // A record as a create that hit a foreign database leaves it.
    let mut left = env.records(&a).await.pop().expect("the own record");
    left.id = rustango::sql::Auto::default();
    left.database_name = theirs.clone();
    left.login_name = None;
    left.created = false;
    left.made_by_app = true;
    left.insert(&env.registry).await.expect("a left record");
    let report = typed!(env.registry, p => decommission(&p, &a, Action::Purge { purge_database: true }).await)
        .expect("purge");
    assert!(
        report.app_databases_dropped.is_empty(),
        "{:?}",
        report.app_databases_dropped
    );
    assert!(
        report.notes.iter().any(|n| n.contains(&theirs)),
        "the operator is not told of {theirs}: {:?}",
        report.notes
    );
    assert!(env.trail().await.contains(&theirs), "nor in the run");
    assert!(
        named_database_exists(&env, &theirs).await,
        "a foreign database was dropped"
    );
    assert!(env.records(&a).await.is_empty(), "the record is gone");
    env.clean(&[&a, &theirs]).await;
}

/// The tenant's login works in its app database: makes a table and reads
/// it. A purge ends the sessions opened with `database_url`; a failed rerun
/// drops its new database and, on MySQL, takes back the login's grant.
async fn the_tenant_login_uses_its_app_database(pool: &Pool) {
    use rustango::tenancy::decommission::{decommission, Action};
    use std::sync::atomic::{AtomicBool, Ordering};
    if Needs::TenantDatabases
        .unmet(pool, "the_tenant_login_uses_its_app_database")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("appdb");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let good = env.dir("good");
    let held = std::sync::Arc::new(tokio::sync::Mutex::new(None::<Pool>));
    let fail = std::sync::Arc::new(AtomicBool::new(false));
    let (h, f) = (held.clone(), fail.clone());
    let ok = typed!(env.registry, p => {
        let p = p.on_tenant_provisioned(move |ctx| {
            let (held, fail) = (h.clone(), f.clone());
            async move {
                if fail.load(Ordering::SeqCst) {
                    ctx.create_database("{own}_late").await?;
                    return Err("injected rerun failure".into());
                }
                let name = ctx.create_database("{own}_extra").await?;
                let url = ctx.database_url(&name).ok_or("no url")?;
                let db = Pool::connect(&url).await?;
                exec_text(&db, "CREATE TABLE IF NOT EXISTS app_notes (id INTEGER PRIMARY KEY)").await;
                exec_text(&db, "INSERT INTO app_notes (id) VALUES (1)").await;
                assert_eq!(count(&db, "SELECT COUNT(*) FROM app_notes").await, 1);
                // Left open on purpose: the purge must end it.
                *held.lock().await = Some(db);
                Ok(())
            }
        });
        let made = provision::provision_tenant_recorded(
            &p, &env.url, &good,
            &rustango::testkit::routed(ProvisionRequest::on_server(&a, "main")),
            None, None, None,
        )
        .await
        .map(drop);
        made.expect("provisioned");
        let own = main_database(&env, &a).await;
        let late = format!("{own}_late");

        fail.store(true, Ordering::SeqCst);
        provision::rerun_setup(&p, &a, Some("test"))
            .await
            .expect_err("the rerun fails");
        assert!(!named_database_exists(&env, &late).await, "{late} left");
        if env.backend() == BackendKind::MySql {
            let pattern = late.replace('_', "\\\\_");
            let grants = count(
                &env.registry,
                &format!("SELECT COUNT(*) FROM mysql.db WHERE Db IN ('{late}', '{pattern}')"),
            )
            .await;
            assert_eq!(grants, 0, "the login keeps a grant on {late}");
        }
        decommission(&p, &a, Action::Purge { purge_database: true }).await
    });
    let report = ok.expect("the purge ends the app's sessions");
    assert_eq!(
        report.app_databases_dropped.len(),
        1,
        "{:?}",
        report.app_databases_dropped
    );
    if let Some(db) = held.lock().await.take() {
        db.close().await;
    }
    env.clean(&[&a]).await;
}

/// `ensure-tenant-roles` counts the app's databases as the tenant's own,
/// and skips one that is gone.
async fn ensuring_the_login_keeps_its_app_database(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "ensuring_the_login_keeps_its_app_database")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("ensapp");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    typed!(env.registry, p => {
        let p = p.on_tenant_provisioned(|ctx| async move {
            ctx.create_database("{own}_extra").await?;
            Ok(())
        });
        provision_with(&env, &p, &a).await.expect("provisioned");
    });
    let ensure = ["ensure-tenant-roles", "--tenant", a.as_str()];
    let out = env.run(&env.dir("good"), &ensure).await.expect("ensured");
    if env.backend() == BackendKind::MySql {
        // Postgres also reports the shared server's own databases here.
        assert!(out.contains("isolated"), "{out}");
        let check = [&ensure[..], &["--check"]].concat();
        env.run(&env.dir("good"), &check).await.expect("isolated");
    }
    let extra = format!("{}_extra", main_database(&env, &a).await);
    if env.backend() == BackendKind::Postgres {
        drop_by_hand(&env, &extra).await;
        env.run(&env.dir("good"), &ensure)
            .await
            .expect("without it");
    }
    env.clean(&[&a]).await;
    if named_database_exists(&env, &extra).await {
        drop_by_hand(&env, &extra).await;
    }
}

/// Two saved servers and no default: a name-only create is refused,
/// never quietly put in a schema.
async fn two_saved_servers_need_a_default(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "two_saved_servers_need_a_default")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    env.add_server("one").await;
    env.add_server("two").await;
    let done =
        provision::complete_request(&env.registry, &ProvisionRequest::named("Two Servers")).await;
    assert!(
        matches!(
            done,
            Err(TenancyError::Naming(
                rustango::tenancy::NamingError::NoDefaultServer { saved: 2, .. }
            ))
        ),
        "{done:?}"
    );
}

/// A slug made from a name skips one an open run is making and the names
/// the schema and database checks refuse.
async fn a_name_skips_open_runs_and_reserved_slugs(pool: &Pool) {
    use rustango::tenancy::provision_store::open_run;
    if Needs::TenantDatabases
        .unmet(pool, "a_name_skips_open_runs_and_reserved_slugs")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    env.add_server("main").await;
    let a = slug("busy");
    open_run(
        &env.registry,
        &a,
        "database",
        rustango::core::TextEnum::as_str(&env.backend()),
        None,
        Some("test"),
        None,
    )
    .await
    .expect("an open run");
    let slug_of = |name: String| {
        let registry = env.registry.clone();
        async move {
            provision::complete_request(&registry, &ProvisionRequest::named(name))
                .await
                .expect("completed")
                .slug
        }
    };
    assert_eq!(slug_of(a.clone()).await, format!("{a}-2"));
    assert_eq!(slug_of("Public".into()).await, "public-2");
    assert_eq!(slug_of("Postgres".into()).await, "postgres-2");
}

/// What a tenant with app databases is made with: the pools' hooks are the
/// test's.
async fn provision_with<DB: rustango::tenancy::TenantDb>(
    env: &Env,
    pools: &TenantPools<DB>,
    slug: &str,
) -> Result<(), TenancyError> {
    provision::provision_tenant_recorded(
        pools,
        &env.url,
        &env.dir("good"),
        &rustango::testkit::routed(ProvisionRequest::on_server(slug, "main")),
        None,
        None,
        None,
    )
    .await
    .map(drop)
}

/// Drop database `name` behind rustango's back.
async fn drop_by_hand(env: &Env, name: &str) {
    let admin = env.admin().await;
    admin
        .drop_database(&db_name(name), None)
        .await
        .expect("drop by hand");
    admin.close().await;
}

const PURGE: rustango::tenancy::decommission::Action =
    rustango::tenancy::decommission::Action::Purge {
        purge_database: true,
    };

/// The tenant's own record stays the own one when its link to the tenant
/// was lost, or when it was deleted by hand: a purge drops the tenant's
/// database and the app's, each for what it is.
async fn an_app_database_is_never_taken_for_the_own_one(pool: &Pool) {
    use rustango::sql::UpdaterPool as _;
    if Needs::TenantDatabases
        .unmet(pool, "an_app_database_is_never_taken_for_the_own_one")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let (a, b, c) = (slug("unlinked"), slug("norow"), slug("undone"));
    let extra = |s: &str| format!("{s}_extra");
    env.clean(&[&a, &b, &c, &extra(&a), &extra(&b), &extra(&c)])
        .await;
    env.add_server("main").await;
    typed!(env.registry, p => {
        let p = p.on_tenant_provisioned(|ctx| async move {
            ctx.create_database("{own}_extra").await.map(drop)
        });
        for s in [&a, &b, &c] {
            provision_with(&env, &p, s).await.expect("provisioned");
        }
        // The link could not be written: the app's record is linked, the own not.
        TenantDatabase::objects()
            .where_(TenantDatabase::database_name.eq(a.clone()))
            .update()
            .set("org_id", None::<i64>)
            .execute(&env.registry)
            .await
            .unwrap();
        assert_eq!(main_database(&env, &a).await, a);
        let done = rustango::tenancy::decommission::decommission(&p, &a, PURGE)
            .await
            .expect("purge");
        assert_eq!(done.app_databases_dropped, vec![extra(&a)]);

        // The operator deleted the own row, as a refused purge says to.
        for r in env.records(&b).await {
            if r.database_name == b {
                r.delete(&env.registry).await.unwrap();
            }
        }
        let org = env.org(&b).await.unwrap();
        let own = TenantDatabase::of_org(&env.registry, &org).await.unwrap();
        assert!(own.is_none(), "{own:?}");
        let done = rustango::tenancy::decommission::decommission(&p, &b, PURGE)
            .await
            .expect("purge");
        assert_eq!(done.app_databases_dropped, vec![extra(&b)]);

        // A rollback that dropped the own database, but neither the app's
        // nor the tenant's row.
        for r in env.records(&c).await {
            if r.database_name == c {
                r.delete(&env.registry).await.unwrap();
            }
        }
        Org::objects()
            .where_(Org::slug.eq(c.clone()))
            .update()
            .set("database_url", None::<String>)
            .set("active", false)
            .execute(&env.registry)
            .await
            .unwrap();
        p.close_tenant(&c).await;
        drop_by_hand(&env, &c).await;
        let done = rustango::tenancy::decommission::decommission(&p, &c, PURGE)
            .await
            .expect("purge");
        assert_eq!(done.app_databases_dropped, vec![extra(&c)]);
        // The rollback's login, which nothing records any more.
        env.clean(&[&c]).await;
    });
    for s in [&a, &b, &c] {
        assert!(!named_database_exists(&env, s).await, "{s} left");
        assert!(!named_database_exists(&env, &extra(s)).await, "{s} extra");
        assert!(env.records(s).await.is_empty());
        assert!(env.org(s).await.is_none());
    }
}

/// A purge stopped before any of its steps runs again to the end, and a
/// database it has nothing to do with stays. The hook gets a pool that
/// works, or none.
async fn a_purge_stopped_at_any_step_finishes_later(pool: &Pool) {
    use rustango::tenancy::decommission::decommission;
    if Needs::TenantDatabases
        .unmet(pool, "a_purge_stopped_at_any_step_finishes_later")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    env.add_server("main").await;
    let theirs = slug("bystander");
    env.clean(&[&theirs]).await;
    env.bare_database(&theirs).await;
    if !env.server_backend() {
        std::fs::write(env.dir("tenants").join(format!("{theirs}.db")), b"").unwrap();
    }
    let mut stops = vec![
        "deactivate:0",
        "app_cleanup:0",
        "drop_database:0",
        "drop_app_databases:0",
        "drop_app_databases:1",
        "remove_org:0",
    ];
    if cfg!(feature = "media") {
        stops.extend(["list_media:0", "purge_media:0"]);
    }
    if env.server_backend() {
        stops.push("drop_login:0");
    }
    typed!(env.registry, p => {
        let p = p
            .on_tenant_provisioned(|ctx| async move {
                ctx.create_database("{own}_one").await?;
                ctx.create_database("{own}_two").await.map(drop)
            })
            .on_tenant_purged(|t| async move {
                if let Some(pool) = t.pool() {
                    count(pool, "SELECT COUNT(*) FROM tp_notes").await;
                }
                Ok(())
            });
        for (n, stop) in stops.iter().enumerate() {
            let a = slug(&format!("stop{n}"));
            let all = [a.clone(), format!("{a}_one"), format!("{a}_two")];
            env.clean(&[&all[0], &all[1], &all[2]]).await;
            provision_with(&env, &p, &a).await.expect("provisioned");

            std::env::set_var("RUSTANGO_PURGE_FAIL_AT", stop);
            let stopped = decommission(&p, &a, PURGE).await;
            std::env::remove_var("RUSTANGO_PURGE_FAIL_AT");
            let e = stopped.expect_err(stop).to_string();
            assert!(e.contains("injected failure"), "{stop}: {e}");
            // What is gone is said, so the operator knows.
            if *stop == "drop_app_databases:1" {
                assert!(e.contains(&format!("app database `{}`", all[1])), "{e}");
            }
            // The own database goes first, the app's after it.
            if *stop == "drop_app_databases:0" {
                assert!(!named_database_exists(&env, &all[0]).await);
                assert!(named_database_exists(&env, &all[1]).await);
            }

            decommission(&p, &a, PURGE)
                .await
                .unwrap_or_else(|e| panic!("again after {stop}: {e}"));
            for name in &all {
                assert!(!named_database_exists(&env, name).await, "{stop}: {name} left");
            }
            assert!(env.org(&a).await.is_none(), "{stop}: the tenant is left");
            assert!(env.records(&a).await.is_empty(), "{stop}: a record is left");
        }
        // The record goes after the tenant: what a stop there leaves is a
        // record of nothing, which a new tenant of that name clears.
        let a = slug("stoprec");
        env.clean(&[&a, &format!("{a}_one"), &format!("{a}_two")]).await;
        provision_with(&env, &p, &a).await.expect("provisioned");
        std::env::set_var("RUSTANGO_PURGE_FAIL_AT", "delete_record:0");
        let stopped = decommission(&p, &a, PURGE).await;
        std::env::remove_var("RUSTANGO_PURGE_FAIL_AT");
        stopped.expect_err("stopped");
        assert!(env.org(&a).await.is_none());
        assert_eq!(env.records(&a).await.len(), 1);
        provision_with(&env, &p, &a).await.expect("the name is free");
        decommission(&p, &a, PURGE).await.expect("purge");
        assert!(env.records(&a).await.is_empty());
    });
    assert!(
        named_database_exists(&env, &theirs).await,
        "a purge dropped a database that is not the tenant's"
    );
    env.clean(&[&theirs]).await;
}

/// The checks look at the app's databases too: one in use elsewhere stops
/// the purge before the tenant is switched off and before the app's hook.
async fn a_shared_app_database_stops_the_purge_early(pool: &Pool) {
    use rustango::tenancy::decommission::decommission;
    use std::sync::atomic::{AtomicUsize, Ordering};
    if Needs::TenantDatabases
        .unmet(pool, "a_shared_app_database_stops_the_purge_early")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let (a, b) = (slug("early"), slug("sharer"));
    let extra = format!("{a}_extra");
    env.clean(&[&a, &extra]).await;
    env.add_server("main").await;
    let hooked = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = hooked.clone();
    typed!(env.registry, p => {
        let p = p
            .on_tenant_provisioned(|ctx| async move {
                ctx.create_database("{own}_extra").await.map(drop)
            })
            .on_tenant_purged(move |_| {
                seen.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            });
        provision_with(&env, &p, &a).await.expect("provisioned");
        // Another tenant was pointed at the app's database.
        let mut other = env.org(&a).await.unwrap();
        other.id = rustango::sql::Auto::default();
        other.slug = b.clone();
        other.host_pattern = Some(format!("{b}.localhost"));
        other.database_url = Some(if env.server_backend() {
            on_db(&env.url, &extra)
        } else {
            let file = env.dir("tenants").join(format!("{extra}.db"));
            format!("sqlite://{}?mode=rwc", file.display())
        });
        other.insert(&env.registry).await.unwrap();
        let e = decommission(&p, &a, PURGE).await.expect_err("shared").to_string();
        assert!(e.contains(&b), "{e}");
        assert!(env.org(&a).await.unwrap().active, "the tenant was switched off");
        assert_eq!(hooked.load(Ordering::SeqCst), 0, "the app's hook ran");
        assert!(named_database_exists(&env, &a).await);
        assert!(named_database_exists(&env, &extra).await);
        env.org(&b).await.unwrap().delete(&env.registry).await.unwrap();

        // A session that is not the tenant's (Postgres can tell).
        if env.backend() == BackendKind::Postgres {
            let foreign = Pool::connect(&on_db(&env.url, &extra)).await.unwrap();
            assert_eq!(count(&foreign, "SELECT COUNT(*) FROM pg_class WHERE false").await, 0);
            let e = decommission(&p, &a, PURGE).await.expect_err("in use").to_string();
            assert!(e.contains(&extra) && e.contains("sessions"), "{e}");
            assert!(env.org(&a).await.unwrap().active, "the tenant was switched off");
            assert_eq!(hooked.load(Ordering::SeqCst), 0, "the app's hook ran");
            foreign.close().await;
        }
        decommission(&p, &a, PURGE).await.expect("purge");
    });
    assert!(!named_database_exists(&env, &extra).await);
}

/// A session that is not the tenant's keeps the app's database, and that
/// keeps the login. The tenant's own database is gone: the row stops naming
/// it, a resume is refused, other tenants purge, and so does this one.
async fn a_failed_create_that_leaves_its_login_can_be_purged(pool: &Pool) {
    use rustango::tenancy::decommission::decommission;
    let name = "a_failed_create_that_leaves_its_login_can_be_purged";
    if Needs::TenantDatabases.unmet(pool, name).await {
        return;
    }
    // Only Postgres refuses to drop a database that others are in.
    if pool.dialect().kind() != rustango::sql::DialectKind::Postgres {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let (a, b) = (slug("stuck"), slug("stuckb"));
    let extra = format!("{a}_extra");
    env.clean(&[&extra, &a, &b]).await;
    env.add_server("main").await;
    let foreign = std::sync::Arc::new(tokio::sync::Mutex::new(None::<Pool>));
    typed!(env.registry, p => {
        provision_with(&env, &p, &b).await.expect("another tenant");
        let (url, held) = (on_db(&env.url, &extra), foreign.clone());
        let p = p.on_tenant_provisioned(move |ctx| {
            let (url, held) = (url.clone(), held.clone());
            async move {
                ctx.create_database("{own}_extra").await?;
                let session = Pool::connect(&url).await?;
                assert_eq!(count(&session, "SELECT COUNT(*) FROM pg_class WHERE false").await, 0);
                *held.lock().await = Some(session);
                Err("the search service is away".into())
            }
        });
        let e = provision_with(&env, &p, &a).await.expect_err("the hook failed").to_string();
        assert!(e.contains("is gone") && e.contains("purge it"), "{e}");
        assert!(!env.database_exists(&a).await, "the own database is gone");
        let left = env.org(&a).await.expect("the row stays");
        assert!(!left.active && left.database_url.is_none(), "{left:?}");

        let args = ["create-tenant", a.as_str(), "--server", "main", "--resume"];
        let e = env.run(&env.dir("good"), &args).await.expect_err("nothing to resume");
        assert!(e.to_string().contains("Purge the tenant"), "{e}");

        decommission(&p, &b, PURGE).await.expect("another tenant's purge");
        if let Some(session) = foreign.lock().await.take() {
            session.close().await;
        }
        // Someone else's database of that name is not the tenant's.
        let admin = env.admin().await;
        let spare = Login::new(tenant_login_name(&db_name(&a)));
        admin
            .create_tenant_database(&db_name(&a), &spare, &LoginPassword::generate())
            .await
            .expect("a database of that name");
        let e = decommission(&p, &a, PURGE).await.expect_err("not ours").to_string();
        assert!(e.contains("may be someone else's"), "{e}");
        admin.drop_tenant_database(&db_name(&a), &spare).await.unwrap();
        admin.close().await;

        let done = decommission(&p, &a, PURGE).await.expect("purge");
        assert_eq!(done.app_databases_dropped, vec![extra.clone()]);
        assert!(done.login_dropped.is_some(), "{done:?}");
    });
    assert!(env.org(&a).await.is_none());
    assert!(env.records(&a).await.is_empty());
    assert!(!named_database_exists(&env, &extra).await);
    assert!(env.nothing_left(&a).await, "the login is left");
}

/// A hook that gives up on a create, as a timeout does: the server may still
/// make the database, so the rollback waits for it and drops it.
async fn a_create_the_hook_gave_up_on_is_undone(pool: &Pool) {
    let name = "a_create_the_hook_gave_up_on_is_undone";
    if Needs::TenantDatabases.unmet(pool, name).await {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let a = slug("gaveup");
    let extra = format!("{a}_extra");
    env.clean(&[&a, &extra]).await;
    env.add_server("main").await;
    let (registry, wanted) = (env.registry.clone(), extra.clone());
    let hasty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let gives_up = hasty.clone();
    typed!(env.registry, p => {
        let p = p.on_tenant_provisioned(move |ctx| {
            let (registry, wanted) = (registry.clone(), wanted.clone());
            let gives_up = gives_up.load(std::sync::atomic::Ordering::SeqCst);
            async move {
                if !gives_up {
                    return ctx.create_database("{own}_extra").await.map(drop);
                }
                // The record is there just before the server is asked.
                let asked = async {
                    while TenantDatabase::objects()
                        .where_(TenantDatabase::database_name.eq(wanted.clone()))
                        .fetch(&registry)
                        .await?
                        .is_empty()
                    {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    Ok::<_, rustango::sql::ExecError>(())
                };
                tokio::select! {
                    made = ctx.create_database("{own}_extra") => drop(made?),
                    seen = asked => seen?,
                }
                Err("the search service is away".into())
            }
        });
        provision_with(&env, &p, &a).await.expect_err("the hook failed");
        assert!(!named_database_exists(&env, &extra).await, "left behind");
        assert!(env.records(&a).await.is_empty(), "a record is left");
        hasty.store(false, std::sync::atomic::Ordering::SeqCst);
        provision_with(&env, &p, &a).await.expect("the name is free");
        assert!(named_database_exists(&env, &extra).await);
    });
    // The extra one first: the login has rights on it.
    env.clean(&[&extra, &a]).await;
}

/// A setup that died around its `CREATE`: the next one makes the database
/// when it is absent, and refuses with a way out when one is there.
async fn an_interrupted_app_database_can_be_made_again(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "an_interrupted_app_database_can_be_made_again")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let a = slug("halfapp");
    let (gone, there) = (format!("{a}_gone"), format!("{a}_there"));
    env.clean(&[&a, &gone, &there]).await;
    env.add_server("main").await;
    let ask = std::sync::Arc::new(std::sync::Mutex::new(None::<&'static str>));
    let asked = ask.clone();
    typed!(env.registry, p => {
        let p = p.on_tenant_provisioned(move |ctx| {
            let name = *asked.lock().unwrap();
            async move {
                match name {
                    Some(n) => ctx.create_database(n).await.map(drop),
                    None => Ok(()),
                }
            }
        });
        provision_with(&env, &p, &a).await.expect("provisioned");
        for name in [&gone, &there] {
            let mut left = env.records(&a).await.into_iter().find(|r| r.database_name == a).unwrap();
            left.id = rustango::sql::Auto::default();
            left.database_name = name.clone();
            left.login_name = None;
            left.created = false;
            left.made_by_app = true;
            left.insert(&env.registry).await.unwrap();
        }
        env.bare_database(&there).await;
        if !env.server_backend() {
            std::fs::write(env.dir("tenants").join(format!("{there}.db")), b"").unwrap();
        }

        *ask.lock().unwrap() = Some("{own}_gone");
        provision::rerun_setup(&p, &a, Some("test")).await.expect("made now");
        assert!(named_database_exists(&env, &gone).await);

        *ask.lock().unwrap() = Some("{own}_there");
        provision::rerun_setup(&p, &a, Some("test")).await.expect_err("not ours for sure");
        assert!(named_database_exists(&env, &there).await, "it was dropped");
        drop_by_hand(&env, &there).await;
        provision::rerun_setup(&p, &a, Some("test")).await.expect("free now");
        let done = rustango::tenancy::decommission::decommission(&p, &a, PURGE)
            .await
            .expect("purge");
        assert_eq!(done.app_databases_dropped.len(), 2, "{done:?}");
    });
    env.clean(&[&a, &gone, &there]).await;
}

/// Asking again repairs: rights that are missing are granted, and a
/// database that is gone is made.
async fn asking_again_repairs_an_app_database(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "asking_again_repairs_an_app_database")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let a = slug("repair");
    let extra = format!("{a}_extra");
    env.clean(&[&a, &extra]).await;
    env.add_server("main").await;
    let works = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = works.clone();
    typed!(env.registry, p => {
        let p = p.on_tenant_provisioned(move |ctx| {
            let seen = seen.clone();
            async move {
                let name = ctx.create_database("{own}_extra").await?;
                let url = ctx.database_url(&name).ok_or("no url")?;
                let ok = match Pool::connect(&url).await {
                    Ok(db) => {
                        let ok = count(&db, "SELECT COUNT(*) FROM (SELECT 1 AS x) t").await == 1;
                        db.close().await;
                        ok
                    }
                    Err(_) => false,
                };
                seen.store(ok, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        });
        let ok = || works.swap(false, std::sync::atomic::Ordering::SeqCst);
        provision_with(&env, &p, &a).await.expect("provisioned");
        assert!(ok(), "the login uses its new database");

        // As after a grant that failed and could not be undone.
        if let Some(login) = env.derived_login(&a) {
            let user = login.name().as_str();
            let sql = if env.backend() == BackendKind::Postgres {
                format!("REVOKE ALL ON DATABASE \"{extra}\" FROM \"{user}\"")
            } else {
                let pattern = extra.replace('_', "\\_");
                format!("REVOKE ALL PRIVILEGES ON `{pattern}`.* FROM '{user}'@'%'")
            };
            exec_text(&env.registry, &sql).await;
        }
        provision::rerun_setup(&p, &a, Some("test")).await.expect("rerun");
        assert!(ok(), "the rights were not granted again");

        drop_by_hand(&env, &extra).await;
        provision::rerun_setup(&p, &a, Some("test")).await.expect("rerun");
        assert!(named_database_exists(&env, &extra).await, "{extra} was not made again");
        assert!(ok(), "the login uses the new database");
        rustango::tenancy::decommission::decommission(&p, &a, PURGE).await.expect("purge");
    });
    assert!(!named_database_exists(&env, &extra).await);
}

/// A run with a random database name died before its tenant row: the next
/// run for that slug drops what it left, under whatever name.
async fn a_leftover_under_another_name_is_reclaimed(pool: &Pool) {
    use rustango::tenancy::DatabaseNameTemplate;
    if Needs::TenantDatabases
        .unmet(pool, "a_leftover_under_another_name_is_reclaimed")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let a = slug("relic");
    let (old, kept) = (format!("{a}_old"), format!("{a}_kept"));
    env.clean(&[&a, &old, &kept]).await;
    env.add_server("main").await;
    for (name, created) in [(&old, true), (&kept, false)] {
        env.bare_database(name).await;
        if !env.server_backend() {
            std::fs::write(env.dir("tenants").join(format!("{name}.db")), b"").unwrap();
        }
        let mut left = TenantDatabase::new(a.clone(), "main", name.clone());
        left.created = created;
        left.login_name = env
            .server_backend()
            .then(|| tenant_login_name(&db_name(name)).to_string());
        left.insert(&env.registry).await.unwrap();
    }
    {
        use rustango::sql::UpdaterPool as _;
        TenantDatabase::objects()
            .where_(TenantDatabase::org_slug.eq(a.clone()))
            .update()
            .set(
                "created_at",
                chrono::Utc::now() - chrono::Duration::hours(1),
            )
            .execute(&env.registry)
            .await
            .unwrap();
    }
    typed!(env.registry, p => {
        let p = p.tenant_database_name_template(
            DatabaseNameTemplate::parse("tpl_{random:10}").unwrap(),
        );
        provision_with(&env, &p, &a).await.expect("provisioned");
        assert!(!named_database_exists(&env, &old).await, "{old} left");
        assert!(
            named_database_exists(&env, &kept).await,
            "a database it may not have made was dropped"
        );
        rustango::tenancy::decommission::decommission(&p, &a, PURGE).await.expect("purge");
    });
    env.clean(&[&old, &kept]).await;
}

/// A live tenant whose link failed and whose slug changed looks like a dead
/// run's record under the old slug: its database stays.
async fn a_renamed_tenant_keeps_its_unlinked_database(pool: &Pool) {
    use rustango::sql::UpdaterPool as _;
    if Needs::TenantDatabases
        .unmet(pool, "a_renamed_tenant_keeps_its_unlinked_database")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let (old, now) = (slug("oldname"), slug("newname"));
    env.clean(&[&old, &now]).await;
    env.add_server("main").await;
    typed!(env.registry, p => {
        provision_with(&env, &p, &now).await.expect("provisioned");
    });
    let of_old = || TenantDatabase::objects().where_(TenantDatabase::org_slug.eq(old.clone()));
    let record = TenantDatabase::objects()
        .where_(TenantDatabase::org_slug.eq(now.clone()))
        .first(&env.registry)
        .await
        .unwrap()
        .expect("record");
    TenantDatabase::objects()
        .where_(TenantDatabase::org_slug.eq(now.clone()))
        .update()
        .set("org_slug", old.clone())
        .set("org_id", None::<i64>)
        .set(
            "created_at",
            chrono::Utc::now() - chrono::Duration::hours(1),
        )
        .execute(&env.registry)
        .await
        .unwrap();
    // Fresh pools: no open session protects the database.
    typed!(env.registry, p => {
        let err = provision_with(&env, &p, &old).await.expect_err("refused");
        assert!(err.to_string().contains(now.as_str()), "{err}");
    });
    assert!(
        named_database_exists(&env, &record.database_name).await,
        "a live tenant's database was dropped"
    );
    let left = of_old().fetch(&env.registry).await.unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].created && left[0].org_id.is_none());
    env.clean(&[&old, &now]).await;
}

/// The only saved server is switched off: a name-only create is refused,
/// not put in a schema.
async fn the_only_server_turned_off_is_no_default(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "the_only_server_turned_off_is_no_default")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    env.add_server("main").await;
    let mut server = db_server::get(&env.registry, "main").await.unwrap();
    server.active = false;
    server.save(&env.registry).await.unwrap();
    let done =
        provision::complete_request(&env.registry, &ProvisionRequest::named("Server Off")).await;
    assert!(
        matches!(
            done,
            Err(TenancyError::Naming(
                rustango::tenancy::NamingError::NoDefaultServer { saved: 1, .. }
            ))
        ),
        "{done:?}"
    );
}

/// Undos run newest first: one registered after a database still finds it,
/// one registered before it does not.
async fn a_failed_create_undoes_newest_first(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_failed_create_undoes_newest_first")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = std::sync::Arc::new(Env::new(pool).await);
    let a = slug("undos");
    let extra = format!("{a}_extra");
    env.clean(&[&a, &extra]).await;
    env.add_server("main").await;
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(&str, bool)>::new()));
    let (out, url, dir) = (log.clone(), env.url.clone(), env.dir("tenants"));
    let on_server = env.server_backend();
    typed!(env.registry, p => {
        let p = p.on_tenant_provisioned(move |ctx| {
            let (out, url, dir) = (out.clone(), url.clone(), dir.clone());
            async move {
                let own = ctx.database_name().ok_or("no database")?.to_owned();
                let name = format!("{own}_extra");
                let undo = |tag: &'static str| {
                    let (out, url, name) = (out.clone(), url.clone(), name.clone());
                    let file = dir.join(format!("{name}.db"));
                    move || async move {
                        let there = if on_server {
                            match Pool::connect_admin(&url, Some(&name), T).await {
                                Ok(p) => {
                                    p.close().await;
                                    true
                                }
                                Err(_) => false,
                            }
                        } else {
                            file.exists()
                        };
                        out.lock().unwrap().push((tag, there));
                        Ok(())
                    }
                };
                ctx.on_rollback(undo("first"));
                ctx.create_database("{own}_extra").await?;
                ctx.on_rollback(undo("last"));
                Err("injected setup failure".into())
            }
        });
        provision_with(&env, &p, &a).await.expect_err("the setup fails");
    });
    assert_eq!(*log.lock().unwrap(), vec![("last", true), ("first", false)]);
    assert!(env.records(&a).await.is_empty());
    assert!(env.org(&a).await.is_none());
}

/// A resumed tenant asks the app for its first admin again and says so, and
/// each answer is in the registry's audit log.
async fn a_resumed_first_admin_is_a_rerun(pool: &Pool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    if Needs::TenantDatabases
        .unmet(pool, "a_resumed_first_admin_is_a_rerun")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("again");
    env.clean(&[&a]).await;
    let url = env.bare_database(&a).await;
    let good = env.dir("good");
    let reruns = std::sync::Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
    let fail = std::sync::Arc::new(AtomicBool::new(true));
    let (seen, failing) = (reruns.clone(), fail.clone());
    typed!(env.registry, p => {
        let p = p
            .on_first_admin(move |req| {
                seen.lock().unwrap().push(req.is_rerun());
                async { Ok(rustango::tenancy::AppAdmin::new().user_id(41)) }
            })
            .on_tenant_provisioned(move |_| {
                let fail = failing.load(Ordering::SeqCst);
                async move {
                    if fail { Err("injected setup failure".into()) } else { Ok(()) }
                }
            });
        let args = |resume: bool| {
            let mut args = vec![
                "create-tenant", &a, "--mode", "database", "--database-url", &url,
                "--admin-email", "owner@example.com",
            ];
            if resume {
                args.push("--resume");
            }
            rustango::testkit::routed_args(&args)
        };
        let mut out = Vec::new();
        rustango::tenancy::manage::run_with_writer(&p, &env.url, &good, args(false), &mut out)
            .await
            .expect_err("the setup fails");
        assert!(!env.org(&a).await.expect("left to resume").active);
        fail.store(false, Ordering::SeqCst);
        rustango::tenancy::manage::run_with_writer(&p, &env.url, &good, args(true), &mut out)
            .await
            .expect("resumed");
    });
    assert_eq!(*reruns.lock().unwrap(), vec![false, true]);
    let audit = rustango::orm::audit::list(&env.registry, &Default::default(), 500, 0)
        .await
        .unwrap();
    let made: Vec<_> = audit
        .iter()
        .filter(|e| e.changes["made_by_app"] == serde_json::json!(true))
        .collect();
    assert_eq!(made.len(), 2, "{made:?}");
    assert!(made.iter().all(|e| e.entity_pk == format!("{a}:41")));
    env.clean(&[&a]).await;
}

/// The newest purge run of `slug`.
async fn purge_run(env: &Env, slug: &str) -> provision_store::ProvisioningRun {
    provision_store::ProvisioningRun::objects()
        .where_(provision_store::ProvisioningRun::slug.eq(slug.to_owned()))
        .where_(provision_store::ProvisioningRun::kind.eq("purge".to_owned()))
        .order_by(&[("id", true)])
        .first(&env.registry)
        .await
        .unwrap()
        .expect("a purge run")
}

/// A client that goes away in the middle of a purge does not stop it: the
/// admin's page, and the console without a provisioner.
async fn a_purge_outlives_its_client(pool: &Pool) {
    use rustango::tenancy::branding::{self, BrandAssetKind};
    use rustango::tenancy::operator_console::{OperatorConsole, SessionSecret};
    use tower::ServiceExt as _;
    if Needs::TenantDatabases
        .unmet(pool, "a_purge_outlives_its_client")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let (a, b) = (slug("gone-admin"), slug("gone-console"));
    env.clean(&[&a, &b]).await;
    env.add_server("main").await;
    let brand: rustango::storage::BoxedStorage =
        std::sync::Arc::new(rustango::storage::LocalStorage::new(env.dir("brand")));
    // The purge stands in the app's hook while the client leaves.
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let go = std::sync::Arc::new(tokio::sync::Notify::new());
    let (admin, console) = typed!(env.registry, p => {
        let (entered, go) = (entered.clone(), go.clone());
        let p = p.on_tenant_purged(move |_| {
            let (entered, go) = (entered.clone(), go.clone());
            async move {
                entered.notify_one();
                go.notified().await;
                Ok(())
            }
        });
        for s in [&a, &b] {
            provision_with(&env, &p, s).await.expect("provisioned");
        }
        let pools = std::sync::Arc::new(p);
        provision::set_admin_provisioner(
            provision::Provisioner::new(pools.clone(), env.url.clone(), env.dir("good"))
                .with_brand_storage(brand.clone())
                .erased(),
        );
        let mut op = rustango::tenancy::Operator::new(
            "op",
            rustango::auth::passwords::hash(&secrets::password("letmein")).unwrap(),
        );
        op.insert(&env.registry).await.expect("seed operator");
        let admin = rustango::admin::Builder::new(env.registry.clone())
            .admin_prefix("")
            .registry_mode()
            .with_user_perms(
                ["rustango_orgs.view", "rustango_orgs.delete"].map(str::to_owned),
            )
            .build();
        let console = OperatorConsole::new(pools, SessionSecret::from_env_or_random())
            .brand_storage(brand.clone())
            .router();
        (admin, Console::log_in(console).await)
    });

    for s in [&a, &b] {
        branding::save_brand_asset(s, BrandAssetKind::Logo, b"png", Some("image/png"), &brand)
            .await
            .expect("logo");
        let form = format!("confirm={s}&purge_database=on");
        let id = env.org(s).await.unwrap().id.get().copied().unwrap();
        {
            let sent = async {
                if s == &b {
                    return console.post(&format!("/orgs/{s}/purge"), &form).await;
                }
                let req = axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/rustango_orgs/{id}/purge"))
                    .header("host", "admin.localhost")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(form.clone()))
                    .unwrap();
                admin.clone().oneshot(req).await.unwrap()
            };
            tokio::select! {
                resp = sent => panic!("{s}: answered early: {}", body(resp).await),
                () = entered.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(60)) => panic!("{s}: no purge"),
            }
        }
        assert_eq!(purge_run(&env, s).await.state, "running");
        go.notify_one();
        let logo = || branding::load_brand_asset(s, "logo.png", &brand);
        for _ in 0..300 {
            if purge_run(&env, s).await.state != "running" && logo().await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(purge_run(&env, s).await.state, "succeeded", "{s}");
        assert!(env.org(s).await.is_none(), "{s}: the row stayed");
        assert!(env.nothing_left(s).await, "{s}: storage left");
        assert!(logo().await.is_err(), "{s}: the logo stayed");
    }
}

/// A panic inside a purge closes its run, so the next purge may start.
async fn a_panic_closes_the_purge_run(pool: &Pool) {
    use rustango::tenancy::decommission::purge_recorded;
    use rustango::tenancy::operation::{OperationEvent, OperationStep};
    if Needs::TenantDatabases
        .unmet(pool, "a_panic_closes_the_purge_run")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    rustango::testkit::skip_purge_settle();
    let env = Env::new(pool).await;
    let a = slug("panic");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    typed!(env.registry, p => {
        provision_with(&env, &p, &a).await.expect("provisioned");
        let watch = |e: OperationEvent| assert!(e.step != OperationStep::ListMedia, "boom");
        let err = purge_recorded(&p, &a, true, Some(&watch), None)
            .await
            .expect_err("it panicked");
        assert!(!err.to_string().contains("boom"), "{err}");
        assert_eq!(purge_run(&env, &a).await.state, "failed");
        purge_recorded(&p, &a, true, None, None).await.expect("purged");
    });
    assert!(env.org(&a).await.is_none());
}

/// A display name its column cannot hold is refused before anything is
/// made; one that just fits, counted in characters, is stored whole.
async fn a_too_long_display_name_makes_nothing(pool: &Pool) {
    if Needs::TenantDatabases
        .unmet(pool, "a_too_long_display_name_makes_nothing")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("longname");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    let named = |chars: usize| {
        let mut req = ProvisionRequest::on_server(&a, "main");
        req.display_name = Some("é".repeat(chars));
        req
    };
    let err = env
        .provision(&env.dir("good"), &named(256))
        .await
        .expect_err("256 characters");
    assert!(err.to_string().contains("255 characters"), "{err}");
    let trail = env.trail().await;
    assert!(!trail.contains("rollback"), "something was made: {trail}");
    assert!(env.nothing_left(&a).await);

    env.provision(&env.dir("good"), &named(255))
        .await
        .expect("255 characters fit");
    let org = env.org(&a).await.expect("row");
    assert_eq!(org.display_name.chars().count(), 255);
    env.clean(&[&a]).await;
}

/// A slug made from a name skips one whose default host is another
/// tenant's; a request with its own host does not care.
async fn a_name_skips_a_slug_whose_host_is_taken(pool: &Pool) {
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    env.add_server("main").await;
    let a = slug("hosted");
    let mut holder = rustango::testkit::org_with(|o| {
        o.slug = slug("holder");
        o.host_pattern = Some(format!("{a}.apex.test"));
        o.database_url = Some("sqlite::memory:".into());
    });
    holder.insert(&env.registry).await.expect("holder");

    std::env::set_var("RUSTANGO_APEX_DOMAIN", "apex.test");
    let mut own_host = ProvisionRequest::named(a.clone());
    own_host.host_pattern = Some("elsewhere.test".into());
    let slugs = (
        provision::complete_request(&env.registry, &ProvisionRequest::named(a.clone())).await,
        provision::complete_request(&env.registry, &own_host).await,
    );
    std::env::remove_var("RUSTANGO_APEX_DOMAIN");
    assert_eq!(slugs.0.expect("completed").slug, format!("{a}-2"));
    assert_eq!(slugs.1.expect("completed").slug, a);
}

/// The tenant's row and its run's link appear together: a process killed
/// between them would leave a tenant no run can resume.
async fn a_new_tenant_is_never_seen_without_its_run(pool: &Pool) {
    use rustango::tenancy::provision_store::ProvisioningRun;
    if Needs::TenantDatabases
        .unmet(pool, "a_new_tenant_is_never_seen_without_its_run")
        .await
    {
        return;
    }
    let _g = env_lock().lock().await;
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let env = Env::new(pool).await;
    let a = slug("linked");
    env.clean(&[&a]).await;
    env.add_server("main").await;
    env.slow_run_links().await;

    let done = std::sync::atomic::AtomicBool::new(false);
    let request = ProvisionRequest::on_server(&a, "main");
    let dir = env.dir("good");
    let create = async {
        let made = env.provision(&dir, &request).await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        made
    };
    let watch = async {
        let mut unlinked = false;
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(org) = env.org(&a).await {
                let run = ProvisioningRun::objects()
                    .where_(ProvisioningRun::org_id.eq(org.id.get().copied()))
                    .first(&env.registry)
                    .await
                    .unwrap();
                unlinked |= run.is_none();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        unlinked
    };
    let (made, unlinked) = tokio::join!(create, watch);
    env.clean(&[&a]).await;
    made.expect("provision");
    assert!(!unlinked, "a tenant row with no run");
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        the_console_creates_a_tenant_on_a_saved_server,
        one_name_at_once_makes_a_tenant_each,
        one_chosen_slug_at_once_is_refused_as_taken,
        schema_tenants_race_for_a_name,
        the_cli_creates_tenants_on_a_saved_server,
        a_failed_migration_drops_everything_it_made,
        the_cli_fails_on_a_failed_migration_and_resumes,
        a_killed_create_is_resumed_and_never_activated,
        a_failed_first_admin_drops_everything_it_made,
        a_failed_insert_drops_what_it_made,
        an_existing_database_is_refused_and_kept,
        a_blocked_server_is_refused_before_any_ddl,
        a_limited_admin_is_told_what_to_grant,
        a_role_based_admin_may_provision,
        a_registry_login_without_create_is_refused_for_schemas,
        the_api_creates_on_a_saved_server,
        a_login_that_cannot_sign_in_is_rolled_back,
        the_tenant_database_takes_the_registry_collation,
        late_failures_roll_back,
        a_failed_login_create_drops_a_database_in_use,
        a_purge_keeps_an_app_database_it_did_not_make,
        the_tenant_login_uses_its_app_database,
        ensuring_the_login_keeps_its_app_database,
        two_saved_servers_need_a_default,
        a_name_skips_open_runs_and_reserved_slugs,
        an_interrupted_run_is_reclaimed,
        a_reclaim_drops_the_recorded_login,
        concurrent_creates_make_one_tenant,
        the_engine_migrates_every_app_dir,
        the_api_runs_the_engine_steps,
        a_name_alone_creates_a_tenant_with_app_setup,
        a_failing_app_hook_rolls_back,
        the_app_makes_the_first_admin,
        an_app_database_is_never_taken_for_the_own_one,
        a_purge_stopped_at_any_step_finishes_later,
        a_shared_app_database_stops_the_purge_early,
        a_create_the_hook_gave_up_on_is_undone,
        a_failed_create_that_leaves_its_login_can_be_purged,
        an_interrupted_app_database_can_be_made_again,
        asking_again_repairs_an_app_database,
        a_leftover_under_another_name_is_reclaimed,
        a_renamed_tenant_keeps_its_unlinked_database,
        the_only_server_turned_off_is_no_default,
        a_failed_create_undoes_newest_first,
        a_resumed_first_admin_is_a_rerun,
        a_purge_outlives_its_client,
        a_panic_closes_the_purge_run,
        a_too_long_display_name_makes_nothing,
        a_name_skips_a_slug_whose_host_is_taken,
        a_new_tenant_is_never_seen_without_its_run,
    ],
}
