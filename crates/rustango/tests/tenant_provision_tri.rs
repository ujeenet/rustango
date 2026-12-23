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
    left.insert(&env.registry).await.expect("a left record");
    let report = typed!(env.registry, p => decommission(&p, &a, Action::Purge { purge_database: true }).await)
        .expect("purge");
    assert!(
        report.app_databases_dropped.is_empty(),
        "{:?}",
        report.app_databases_dropped
    );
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

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        the_console_creates_a_tenant_on_a_saved_server,
        the_cli_creates_tenants_on_a_saved_server,
        a_failed_migration_drops_everything_it_made,
        the_cli_fails_on_a_failed_migration_and_resumes,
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
        a_purge_keeps_an_app_database_it_did_not_make,
        the_tenant_login_uses_its_app_database,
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
    ],
}
