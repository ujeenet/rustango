//! Sibling databases of `[tenancy.schema_aliases]` on a real MySQL server:
//! a server-created tenant's login gets its sibling and nothing that only
//! looks like it, a login without sibling rights is refused before the
//! tenant is registered, an id referenced across databases widens both
//! ways, a cascading truncate empties the sibling's child rows, and a
//! shared sibling is read-only to the tenant login.
//!
//! Skips without `MYSQL_TEST_URL`, whose login must create databases and
//! logins (with GRANT OPTION). Every name carries the process id.

#![cfg(all(feature = "mysql", feature = "tenancy"))]

use std::path::Path;
use std::time::Duration;

use rustango::core::tenant::Org;
use rustango::core::{Column as _, Model as _};
use rustango::migrate::SchemaSnapshot;
use rustango::sql::sqlx;
use rustango::sql::MySqlPool;
use rustango::sql::{Auto, ForeignKey, LoginPassword, Pool};
use rustango::tenancy::provision::{self, ProvisionRequest};
use rustango::tenancy::{db_server, DbServerSpec, TenantPools, TlsMode};
use rustango::Model;

#[path = "support/scratch_db.rs"]
mod scratch_db;

#[derive(Model, Debug, Clone)]
#[rustango(table = "sbl_owners")]
pub struct Owner {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub name: String,
}

/// In the tenant's `warehouse` sibling; FK to the tenant's own table.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sbl_facts", schema = "warehouse")]
pub struct Fact {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub owner: ForeignKey<Owner>,
}

/// In the tenant's own database; FK to the sibling.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sbl_notes")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub fact: ForeignKey<Fact>,
}

const KEY: &str = "schema-alias-siblings-key-0123456789abcdef";
const T: Duration = Duration::from_secs(10);

/// The rule is process-wide and set once: one test at a time installs it.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Env {
    admin_url: String,
    registry_url: String,
    root: Pool,
    pools: TenantPools<sqlx::MySql>,
    dir: tempfile::TempDir,
    _registry: scratch_db::ScratchDb,
}

/// `sbl<pid><tag>`: a slug, a database name and a tenant the rule matches.
fn name(tag: &str) -> String {
    format!("sbl{}{tag}", std::process::id())
}

fn sibling(db: &str) -> String {
    format!("{db}_dw")
}

/// The rule's shared sibling: `_` keeps it off the pattern.
fn shared() -> String {
    format!("sbl_ref{}", std::process::id())
}

async fn env(test: &str) -> Option<Env> {
    // Server tenants log in as logins derived from this secret.
    std::env::set_var(
        "RUSTANGO_TENANT_ROLE_SECRET",
        "c2VydmVyLXRlbmFudC10cmktbG9naW4tc2VjcmV0LTAx",
    );
    let admin_url = rustango::testkit::matrix::Backend::MySql.admin_url(test)?;
    let registry = scratch_db::ScratchDb::create(&admin_url, "rustango_sbl").await;
    let registry_url = registry.url().to_owned();
    let shared = shared();
    let rule = rustango::tenancy::SchemaAliasRule::new(
        r"^(?P<t>sbl[0-9a-z]+)$",
        rustango::tenancy::NoTenant::Error,
        [("warehouse", "{t}_dw"), ("reference", shared.as_str())],
    )
    .expect("rule");
    rustango::testkit::reset_schema_aliases();
    rustango::tenancy::install_schema_aliases(rule).expect("install");
    let env = Env {
        root: Pool::connect(&admin_url).await.unwrap(),
        pools: TenantPools::new(MySqlPool::connect(&registry_url).await.unwrap()),
        admin_url,
        registry_url,
        dir: tempfile::tempdir().unwrap(),
        _registry: registry,
    };
    env.run(&["migrate-registry"])
        .await
        .expect("migrate-registry");
    Some(env)
}

impl Env {
    fn dir(&self) -> &Path {
        self.dir.path()
    }

    async fn exec(&self, sql: &str) {
        rustango::sql::raw_execute_pool(sql, Vec::new(), &self.root)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// Drop `dbs` with FK checks off: FKs point both ways across them.
    async fn drop_databases(&self, dbs: &[String]) {
        let Pool::Mysql(root) = &self.root else {
            unreachable!()
        };
        let mut conn = root.acquire().await.unwrap();
        sqlx::query("SET FOREIGN_KEY_CHECKS = 0")
            .execute(&mut *conn)
            .await
            .unwrap();
        for db in dbs {
            rustango::testkit::sql::query(format!("DROP DATABASE IF EXISTS `{db}`"))
                .execute(&mut *conn)
                .await
                .unwrap();
        }
        let _ = sqlx::query("SET FOREIGN_KEY_CHECKS = 1")
            .execute(&mut *conn)
            .await;
    }

    /// A URL on database `db` as `user` (the admin when `None`).
    fn url(&self, user: Option<(&str, &str)>, db: &str) -> String {
        let (base, rest) = self.admin_url.rsplit_once('/').unwrap();
        let query = rest
            .split_once('?')
            .map(|(_, q)| format!("?{q}"))
            .unwrap_or_default();
        match user {
            None => format!("{base}/{db}{query}"),
            Some((u, p)) => {
                let host = base.rsplit_once('@').map_or(base, |(_, h)| h);
                format!("mysql://{u}:{p}@{host}/{db}{query}")
            }
        }
    }

    async fn run(&self, args: &[&str]) -> Result<String, String> {
        let mut buf: Vec<u8> = Vec::new();
        let args = rustango::testkit::routed_args(args);
        rustango::tenancy::manage::run_with_writer(
            &self.pools,
            &self.registry_url,
            self.dir(),
            args,
            &mut buf,
        )
        .await
        .map(|()| String::from_utf8_lossy(&buf).into_owned())
        .map_err(|e| format!("{e}\n{}", String::from_utf8_lossy(&buf)))
    }

    async fn org(&self, slug: &str) -> Option<Org> {
        Org::objects()
            .where_(Org::slug.eq(slug.to_owned()))
            .first(&self.pools.registry_pool())
            .await
            .unwrap()
    }

    async fn claims(&self, slug: &str) -> Vec<String> {
        let mut out: Vec<(String,)> = rustango::sql::raw_query_pool(
            "SELECT physical FROM rustango_tenant_siblings WHERE org_slug = ?",
            vec![slug.to_owned().into()],
            &self.pools.registry_pool(),
        )
        .await
        .unwrap();
        out.sort();
        out.into_iter().map(|(p,)| p).collect()
    }

    async fn column_type(&self, db: &str, table: &str, column: &str) -> String {
        let rows: Vec<(String,)> = rustango::sql::raw_query_pool(
            "SELECT CAST(DATA_TYPE AS CHAR) FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND COLUMN_NAME = ?",
            vec![
                db.to_owned().into(),
                table.to_owned().into(),
                column.to_owned().into(),
            ],
            &self.root,
        )
        .await
        .unwrap();
        rows[0].0.clone()
    }

    async fn count(&self, db: &str, table: &str) -> i64 {
        let rows: Vec<(i64,)> = rustango::sql::raw_query_pool(
            &format!("SELECT COUNT(*) FROM `{db}`.`{table}`"),
            Vec::new(),
            &self.root,
        )
        .await
        .unwrap();
        rows[0].0
    }

    /// The admin URL's server, saved as `main`.
    async fn add_server(&self) {
        let rest = self.admin_url.split_once("://").unwrap().1;
        let (userinfo, rest) = rest.rsplit_once('@').unwrap();
        let (user, pw) = userinfo.split_once(':').unwrap();
        let (host, port) = rest
            .split(['/', '?'])
            .next()
            .unwrap()
            .rsplit_once(':')
            .unwrap();
        let spec = DbServerSpec::default()
            .with_name("main".into())
            .with_backend(rustango::core::tenant::BackendKind::MySql)
            .with_active(true)
            .with_host(Some(host.into()))
            .with_port(Some(port.parse().unwrap()))
            .with_admin_user(Some(user.into()))
            .with_tls(Some(TlsMode::Prefer));
        db_server::add(
            &self.pools.registry_pool(),
            &spec,
            Some(&LoginPassword::new(pw).unwrap()),
        )
        .await
        .expect("add server");
    }

    /// Create tenant `slug` on the saved server `main`.
    async fn on_server(&self, slug: &str) -> Result<(), String> {
        provision::provision_tenant(
            &self.pools,
            &self.registry_url,
            self.dir(),
            &rustango::testkit::routed(ProvisionRequest::on_server(slug, "main")),
            None,
        )
        .await
        .map(drop)
        .map_err(|e| e.to_string())
    }

    /// Whether database `db` exists on the server.
    async fn database_exists(&self, db: &str) -> bool {
        let n: Vec<(i64,)> = rustango::sql::raw_query_pool(
            "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
            vec![db.to_owned().into()],
            &self.root,
        )
        .await
        .unwrap();
        n[0].0 > 0
    }

    /// The hosts of the accounts named `user`.
    async fn account_hosts(&self, user: &str) -> Vec<String> {
        let mut out: Vec<(String,)> = rustango::sql::raw_query_pool(
            "SELECT CAST(Host AS CHAR) FROM mysql.user WHERE User = ?",
            vec![user.to_owned().into()],
            &self.root,
        )
        .await
        .unwrap();
        out.sort();
        out.into_iter().map(|(h,)| h).collect()
    }

    /// `SHOW GRANTS` for `user`@`host`.
    async fn grants(&self, user: &str, host: &str) -> Vec<String> {
        let rows: Vec<(String,)> = rustango::sql::raw_query_pool(
            &format!("SHOW GRANTS FOR '{user}'@'{host}'"),
            Vec::new(),
            &self.root,
        )
        .await
        .unwrap();
        rows.into_iter().map(|(g,)| g).collect()
    }

    /// The tenant `slug` on database `db` it brings, created as the admin
    /// with the migrations in the directory.
    async fn brought(&self, slug: &str, db: &str) -> Org {
        self.drop_databases(&[db.to_owned(), sibling(db)]).await;
        self.exec(&format!("CREATE DATABASE `{db}`")).await;
        self.run(&[
            "create-tenant",
            slug,
            "--mode",
            "database",
            "--database-url",
            &self.url(None, db),
        ])
        .await
        .expect("create-tenant");
        self.org(slug).await.expect("org")
    }
}

fn snapshot() -> serde_json::Value {
    serde_json::to_value(SchemaSnapshot::from_models(&[
        Owner::SCHEMA,
        Fact::SCHEMA,
        Note::SCHEMA,
    ]))
    .unwrap()
}

fn make(dir: &Path, snap: &serde_json::Value, name: &str) {
    let s: SchemaSnapshot = serde_json::from_value(snap.clone()).unwrap();
    rustango::migrate::make_migrations_from(dir, &s, Some(name))
        .unwrap()
        .expect("a migration");
}

/// Each listed `table.column` as a 32-bit integer.
fn narrow(snap: &mut serde_json::Value, columns: &[(&str, &str)]) {
    for (table, column) in columns {
        let t = snap["tables"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|t| t["name"] == *table)
            .unwrap();
        let f = t["fields"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|f| f["column"] == *column)
            .unwrap();
        f["ty"] = "i32".into();
    }
}

/// A database the server admin made: the tenant login gets its sibling,
/// made and claimed at create, and may migrate and use it. A database that
/// differs from the sibling only at its `_` stays closed to it.
#[tokio::test]
async fn a_server_tenant_login_uses_its_sibling_only() {
    let _s = SERIAL.lock().await;
    let Some(env) = env("a_server_tenant_login_uses_its_sibling_only").await else {
        return;
    };
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let slug = name("a");
    let (dw, variant) = (sibling(&slug), format!("{slug}xdw"));
    let admin = rustango::tenancy::server_admin::ServerAdmin::connect(&env.admin_url, T)
        .await
        .unwrap();
    let db = rustango::sql::DatabaseName::new(slug.clone()).unwrap();
    let login = tenant_login(&env, &db);
    let _ = admin.drop_tenant_database(&db, &login).await;
    env.drop_databases(&[dw.clone(), variant.clone()]).await;

    env.add_server().await;
    env.on_server(&slug).await.expect("provision");

    let mut want = vec![slug.clone(), dw.clone()];
    want.sort();
    assert_eq!(env.claims(&slug).await, want);
    let org = env.org(&slug).await.expect("org");
    let url = env.pools.resolved_database_url(&org).await.unwrap();
    let tenant = Pool::connect(&url).await.unwrap();
    for sql in [
        format!("CREATE TABLE `{dw}`.`probe` (id INT PRIMARY KEY, n INT)"),
        format!("CREATE INDEX probe_n ON `{dw}`.`probe` (n)"),
        format!("INSERT INTO `{dw}`.`probe` VALUES (1, 1)"),
        format!("UPDATE `{dw}`.`probe` SET n = 2"),
        format!("DELETE FROM `{dw}`.`probe` WHERE n = 3"),
    ] {
        rustango::sql::raw_execute_pool(&sql, Vec::new(), &tenant)
            .await
            .unwrap_or_else(|e| panic!("as the tenant login, {sql}: {e}"));
    }
    let n: Vec<(i32,)> = rustango::sql::raw_query_pool(
        &format!("SELECT n FROM `{dw}`.`probe`"),
        Vec::new(),
        &tenant,
    )
    .await
    .unwrap();
    assert_eq!(n, [(2,)]);

    env.exec(&format!("CREATE DATABASE `{variant}`")).await;
    env.exec(&format!("CREATE TABLE `{variant}`.`t` (id INT)"))
        .await;
    let read: Result<Vec<(i64,)>, _> = rustango::sql::raw_query_pool(
        &format!("SELECT COUNT(*) FROM `{variant}`.`t`"),
        Vec::new(),
        &tenant,
    )
    .await;
    assert!(read.is_err(), "the grant reaches `{variant}`");

    tenant.close().await;
    env.pools.close_tenant(&slug).await;
    env.drop_databases(&[dw, variant]).await;
    admin.drop_tenant_database(&db, &login).await.unwrap();
    admin.close().await;
}

/// A brought database whose login may create its sibling but not migrate
/// it (no ALTER, INDEX, REFERENCES or rows) is refused before the tenant is
/// registered, naming the grant; with it the create goes through.
#[tokio::test]
async fn a_login_without_sibling_rights_is_refused_at_create() {
    let _s = SERIAL.lock().await;
    let Some(env) = env("a_login_without_sibling_rights_is_refused_at_create").await else {
        return;
    };
    let db = name("b");
    let dw = sibling(&db);
    let user = format!("sblb{}", std::process::id());
    env.drop_databases(&[db.clone(), dw.clone()]).await;
    env.exec(&format!("DROP USER IF EXISTS `{user}`@`%`")).await;
    let escaped = dw.replace('_', "\\_");
    env.exec(&format!("CREATE DATABASE `{db}`")).await;
    env.exec(&format!("CREATE USER `{user}`@`%` IDENTIFIED BY 'sbl_pw'"))
        .await;
    env.exec(&format!("GRANT ALL PRIVILEGES ON `{db}`.* TO `{user}`@`%`"))
        .await;
    env.exec(&format!("GRANT CREATE ON `{escaped}`.* TO `{user}`@`%`"))
        .await;
    let url = env.url(Some((&user, "sbl_pw")), &db);
    let args = [
        "create-tenant",
        db.as_str(),
        "--mode",
        "database",
        "--database-url",
        url.as_str(),
    ];
    let create = || env.run(&args);

    let err = create().await.unwrap_err();
    assert!(err.contains("cannot use its sibling databases"), "{err}");
    assert!(err.contains(&format!("`{dw}`")), "{err}");
    assert!(err.contains(&format!("ON `{escaped}`.* TO")), "{err}");
    assert!(
        env.org(&db).await.is_none(),
        "a refused tenant is registered"
    );

    env.exec(&format!(
        "GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, INDEX, REFERENCES \
         ON `{escaped}`.* TO `{user}`@`%`"
    ))
    .await;
    create().await.expect("create with the sibling granted");
    assert!(env.org(&db).await.is_some());

    env.pools.close_tenant(&db).await;
    env.drop_databases(&[db, dw]).await;
    env.exec(&format!("DROP USER IF EXISTS `{user}`@`%`")).await;
}

/// Widening `sbl_owners.id`, referenced from the sibling, and
/// `sbl_facts.id`, referenced from the tenant database: each FK across
/// databases is moved off and back, not left to fail the MODIFY.
#[tokio::test]
async fn an_id_referenced_across_databases_widens_both_ways() {
    let _s = SERIAL.lock().await;
    let Some(env) = env("an_id_referenced_across_databases_widens_both_ways").await else {
        return;
    };
    let db = name("c");
    let dw = sibling(&db);
    let wide = snapshot();
    let mut narrow_snap = wide.clone();
    narrow(
        &mut narrow_snap,
        &[
            ("sbl_owners", "id"),
            ("sbl_facts", "id"),
            ("sbl_facts", "owner"),
            ("sbl_notes", "fact"),
        ],
    );
    make(env.dir(), &narrow_snap, "narrow");
    env.brought(&db, &db).await;
    assert_eq!(env.column_type(&db, "sbl_owners", "id").await, "int");
    make(env.dir(), &wide, "widen");
    env.run(&["migrate"]).await.expect("migrate widens");

    for (d, t, c) in [
        (&db, "sbl_owners", "id"),
        (&dw, "sbl_facts", "id"),
        (&dw, "sbl_facts", "owner"),
        (&db, "sbl_notes", "fact"),
    ] {
        assert_eq!(env.column_type(d, t, c).await, "bigint", "{d}.{t}.{c}");
    }
    // Both FKs are back, once each, and enforced.
    let fks: Vec<(String, String)> = rustango::sql::raw_query_pool(
        "SELECT CAST(TABLE_SCHEMA AS CHAR), CAST(TABLE_NAME AS CHAR) \
         FROM information_schema.KEY_COLUMN_USAGE \
         WHERE TABLE_SCHEMA IN (?, ?) AND TABLE_NAME IN ('sbl_facts', 'sbl_notes') \
         AND REFERENCED_TABLE_NAME IS NOT NULL ORDER BY 1, 2",
        vec![db.clone().into(), dw.clone().into()],
        &env.root,
    )
    .await
    .unwrap();
    let mut want = vec![
        (db.clone(), "sbl_notes".to_owned()),
        (dw.clone(), "sbl_facts".to_owned()),
    ];
    want.sort();
    assert_eq!(fks, want);
    let dangling = rustango::sql::raw_execute_pool(
        &format!("INSERT INTO `{dw}`.`sbl_facts` (id, owner) VALUES (1, 999)"),
        Vec::new(),
        &env.root,
    )
    .await;
    assert!(dangling.is_err(), "the sibling's FK is gone");

    env.pools.close_tenant(&db).await;
    env.drop_databases(&[db, dw]).await;
}

/// `truncate_cascade` on the tenant's own table empties the sibling's rows
/// that point at it, and the tenant rows that point at those.
#[tokio::test]
async fn truncate_cascade_empties_the_siblings_child_rows() {
    let _s = SERIAL.lock().await;
    let Some(env) = env("truncate_cascade_empties_the_siblings_child_rows").await else {
        return;
    };
    let db = name("d");
    let dw = sibling(&db);
    make(env.dir(), &snapshot(), "initial");
    let org = env.brought(&db, &db).await;
    for sql in [
        format!("INSERT INTO `{db}`.`sbl_owners` (id, name) VALUES (1, 'a')"),
        format!("INSERT INTO `{dw}`.`sbl_facts` (id, owner) VALUES (1, 1)"),
        format!("INSERT INTO `{db}`.`sbl_notes` (id, fact) VALUES (1, 1)"),
    ] {
        env.exec(&sql).await;
    }
    let pool = env.pools.scoped_pool(&org).await.unwrap();
    rustango::sql::truncate_cascade(Owner::SCHEMA, &pool)
        .await
        .unwrap();
    assert_eq!(env.count(&db, "sbl_owners").await, 0);
    assert_eq!(
        env.count(&dw, "sbl_facts").await,
        0,
        "sibling rows left dangling"
    );
    assert_eq!(env.count(&db, "sbl_notes").await, 0);

    env.pools.close_tenant(&db).await;
    env.drop_databases(&[db, dw]).await;
}

/// The server admin and login of a server tenant named `slug`, with any
/// database and login of an earlier run dropped.
/// The derived login a `--server` tenant on `db` logs in as.
fn tenant_login(env: &Env, db: &rustango::sql::DatabaseName) -> rustango::sql::Login {
    use rustango::tenancy::logins::{LoginDeriver, LoginGeneration, LoginScope, TenantUrl};
    let url = TenantUrl::new(env.admin_url.clone()).unwrap();
    let id = rustango::sql::server::DbIdent::new(db.as_str(), rustango::sql::DialectKind::Mysql)
        .unwrap();
    let scope = LoginScope::database(url.server().unwrap(), id);
    LoginDeriver::from_env()
        .unwrap()
        .login_for(&scope, LoginGeneration::ZERO)
        .login()
        .clone()
}

async fn fresh_server_tenant(
    env: &Env,
    slug: &str,
) -> (
    rustango::tenancy::server_admin::ServerAdmin,
    rustango::sql::DatabaseName,
    rustango::sql::Login,
) {
    let admin = rustango::tenancy::server_admin::ServerAdmin::connect(&env.admin_url, T)
        .await
        .unwrap();
    let db = rustango::sql::DatabaseName::new(slug.to_owned()).unwrap();
    let login = tenant_login(env, &db);
    let _ = admin.drop_tenant_database(&db, &login).await;
    env.drop_databases(&[sibling(slug)]).await;
    (admin, db, login)
}

/// A purge revokes every login's grants on the siblings it drops: MySQL
/// keeps them after `DROP DATABASE`, so a tenant reclaiming the name would
/// inherit them.
#[tokio::test]
async fn a_purge_leaves_no_grant_on_its_dropped_siblings() {
    let _s = SERIAL.lock().await;
    let Some(env) = env("a_purge_leaves_no_grant_on_its_dropped_siblings").await else {
        return;
    };
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let slug = name("pq");
    let dw = sibling(&slug);
    let (admin, db, login) = fresh_server_tenant(&env, &slug).await;
    let other = format!("sbl{}o", std::process::id());
    env.exec(&format!("DROP USER IF EXISTS '{other}'@'%'"))
        .await;
    env.exec(&format!("CREATE USER '{other}'@'%' IDENTIFIED BY 'pw'"))
        .await;
    env.add_server().await;
    env.on_server(&slug).await.expect("provision");
    let escaped = dw.replace('_', "\\_");
    env.exec(&format!("GRANT SELECT ON `{escaped}`.* TO '{other}'@'%'"))
        .await;
    let on_dw = |grants: &[String]| grants.iter().any(|g| g.contains(slug.as_str()));
    assert!(on_dw(&env.grants(&other, "%").await), "the planted grant");
    env.run(&[
        "purge-tenant",
        &slug,
        "--confirm",
        &slug,
        "--purge-database",
    ])
    .await
    .expect("purge");
    assert!(!env.database_exists(&dw).await, "the sibling was dropped");
    let left = env.grants(&other, "%").await;
    assert!(
        !on_dw(&left),
        "a grant on the dropped sibling remains: {left:?}"
    );
    env.exec(&format!("DROP USER IF EXISTS '{other}'@'%'"))
        .await;
    let _ = admin.drop_tenant_database(&db, &login).await;
    admin.close().await;
}

/// A sibling that exists before a server create is someone else's: the
/// create is refused before it is claimed or granted, and the sibling, its
/// rows, no tenant, no claim and no login are what is left.
#[tokio::test]
async fn a_sibling_that_exists_already_is_refused_at_server_create() {
    let _s = SERIAL.lock().await;
    let Some(env) = env("a_sibling_that_exists_already_is_refused_at_server_create").await else {
        return;
    };
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let slug = name("e");
    let dw = sibling(&slug);
    let (admin, db, login) = fresh_server_tenant(&env, &slug).await;
    env.exec(&format!("CREATE DATABASE `{dw}`")).await;
    env.exec(&format!("CREATE TABLE `{dw}`.`kept` (id INT PRIMARY KEY)"))
        .await;
    env.exec(&format!("INSERT INTO `{dw}`.`kept` VALUES (1)"))
        .await;
    env.add_server().await;

    let err = env.on_server(&slug).await.unwrap_err();
    assert!(err.contains(&format!("`{dw}`")), "{err}");
    assert!(err.contains("exists already"), "{err}");
    assert!(
        !err.contains("with siblings"),
        "nothing of it was dropped: {err}"
    );
    assert_eq!(env.count(&dw, "kept").await, 1, "the sibling's rows");
    assert!(env.org(&slug).await.is_none());
    assert!(env.claims(&slug).await.is_empty());
    assert!(!env.database_exists(&slug).await, "the new database stays");
    assert!(
        env.account_hosts(login.name().as_str()).await.is_empty(),
        "the new login stays"
    );

    env.drop_databases(&[dw]).await;
    let _ = admin.drop_tenant_database(&db, &login).await;
    admin.close().await;
}

/// The sibling grant goes to the login's own account, never to another
/// host's account that has the same user name.
#[tokio::test]
async fn another_hosts_account_of_the_login_gets_no_sibling_grant() {
    let _s = SERIAL.lock().await;
    let Some(env) = env("another_hosts_account_of_the_login_gets_no_sibling_grant").await else {
        return;
    };
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let slug = name("f");
    let dw = sibling(&slug);
    let (admin, db, login) = fresh_server_tenant(&env, &slug).await;
    let user = login.name().as_str().to_owned();
    let other = "10.9.9.%";
    env.exec(&format!("DROP USER IF EXISTS '{user}'@'{other}'"))
        .await;
    env.exec(&format!(
        "CREATE USER '{user}'@'{other}' IDENTIFIED BY 'other_pw'"
    ))
    .await;
    env.add_server().await;

    env.on_server(&slug).await.expect("provision");
    let escaped = format!("`{}`.*", dw.replace('_', "\\_"));
    let own = env.grants(&user, login.host()).await;
    assert!(own.iter().any(|g| g.contains(&escaped)), "{own:?}");
    let theirs = env.grants(&user, other).await;
    assert!(
        !theirs.iter().any(|g| g.contains(&dw.replace('_', "\\_"))),
        "{theirs:?}"
    );

    env.pools.close_tenant(&slug).await;
    env.exec(&format!("DROP USER IF EXISTS '{user}'@'{other}'"))
        .await;
    env.drop_databases(&[dw]).await;
    admin.drop_tenant_database(&db, &login).await.unwrap();
    admin.close().await;
}

/// A shared sibling that exists is read-only to the tenant login, as a
/// shared schema is on Postgres.
#[tokio::test]
async fn a_tenant_login_reads_the_shared_sibling_only() {
    let _s = SERIAL.lock().await;
    let Some(env) = env("a_tenant_login_reads_the_shared_sibling_only").await else {
        return;
    };
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let slug = name("h");
    let (dw, shared) = (sibling(&slug), shared());
    let (admin, db, login) = fresh_server_tenant(&env, &slug).await;
    env.drop_databases(&[shared.clone()]).await;
    env.exec(&format!("CREATE DATABASE `{shared}`")).await;
    env.exec(&format!(
        "CREATE TABLE `{shared}`.`codes` (id INT PRIMARY KEY)"
    ))
    .await;
    env.exec(&format!("INSERT INTO `{shared}`.`codes` VALUES (1)"))
        .await;
    env.add_server().await;

    env.on_server(&slug).await.expect("provision");
    let org = env.org(&slug).await.expect("org");
    let url = env.pools.resolved_database_url(&org).await.unwrap();
    let tenant = Pool::connect(&url).await.unwrap();
    let n: Vec<(i64,)> = rustango::sql::raw_query_pool(
        &format!("SELECT COUNT(*) FROM `{shared}`.`codes`"),
        Vec::new(),
        &tenant,
    )
    .await
    .expect("the tenant login reads the shared sibling");
    assert_eq!(n, [(1,)]);
    let write = rustango::sql::raw_execute_pool(
        &format!("INSERT INTO `{shared}`.`codes` VALUES (2)"),
        Vec::new(),
        &tenant,
    )
    .await;
    assert!(write.is_err(), "the tenant login writes the shared sibling");

    tenant.close().await;
    env.pools.close_tenant(&slug).await;
    env.drop_databases(&[dw, shared]).await;
    admin.drop_tenant_database(&db, &login).await.unwrap();
    admin.close().await;
}

/// A failure after the siblings were made rolls back what the run made:
/// the sibling, its claims, the tenant, the database and the login.
#[cfg(feature = "testkit")]
#[tokio::test]
async fn a_failure_after_the_siblings_are_made_drops_them_again() {
    let _s = SERIAL.lock().await;
    let Some(env) = env("a_failure_after_the_siblings_are_made_drops_them_again").await else {
        return;
    };
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
    let slug = name("g");
    let dw = sibling(&slug);
    let (admin, db, login) = fresh_server_tenant(&env, &slug).await;
    env.add_server().await;

    std::env::set_var("RUSTANGO_PROVISION_FAIL_AT", "grant");
    let err = env.on_server(&slug).await.unwrap_err();
    std::env::remove_var("RUSTANGO_PROVISION_FAIL_AT");
    assert!(err.contains(&format!("with siblings `{dw}`")), "{err}");
    assert!(!env.database_exists(&dw).await, "the made sibling stays");
    assert!(!env.database_exists(&slug).await);
    assert!(env.org(&slug).await.is_none());
    assert!(
        env.claims(&slug).await.is_empty(),
        "claims outlive the tenant"
    );
    assert!(env.account_hosts(login.name().as_str()).await.is_empty());

    let _ = admin.drop_tenant_database(&db, &login).await;
    admin.close().await;
}
