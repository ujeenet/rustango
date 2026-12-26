//! Sibling ownership at create-tenant and purge, on a live server: a name
//! another tenant owns refuses the create before anything is made; purge
//! drops only the siblings the tenant claimed and forgets the claims; a
//! sibling another tenant claimed, a shared name and (Postgres) an object
//! outside the sibling refuse the purge, which then changes nothing.
//! SQLite tenants have no siblings.
//!
//! The Postgres arm skips without `DATABASE_URL`, the MySQL arm without
//! `MYSQL_TEST_URL`; both logins must create databases.

#![cfg(all(feature = "tenancy", feature = "testkit"))]
// The helpers serve both live arms; a build with one backend uses part of them.
#![cfg_attr(
    not(all(feature = "postgres", feature = "mysql")),
    allow(dead_code, unused_imports)
)]

use rustango::core::tenant::Org;
use rustango::core::Column as _;
use rustango::sql::{raw_execute_pool, raw_query_pool, Pool};
use rustango::tenancy::{NoTenant, SchemaAliasRule, TenantDb, TenantPools};

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

/// The rule is process-wide: one test at a time installs it.
static RULE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Removes the rule when the test ends, even on a panic.
struct Installed(#[allow(dead_code)] tokio::sync::MutexGuard<'static, ()>);

impl Drop for Installed {
    fn drop(&mut self) {
        rustango::testkit::reset_schema_aliases();
    }
}

/// `pur<pid><t>`: a slug, and the own name the rule matches.
fn own(t: char) -> String {
    format!("pur{}{t}", std::process::id())
}

fn dw(t: char) -> String {
    format!("{}_dw", own(t))
}

/// The shared sibling every tenant reads.
fn shared() -> String {
    format!("pur{}ref", std::process::id())
}

/// Per tenant `warehouse` = `<own>_dw`; `lookup` is the shared name.
async fn install() -> Installed {
    let guard = RULE_LOCK.lock().await;
    put_rule(r"^(?P<t>pur[0-9]+[a-z])$", &shared());
    Installed(guard)
}

/// Replace the installed rule; the caller holds `RULE_LOCK`.
fn put_rule(pattern: &str, shared: &str) {
    let rule = SchemaAliasRule::new(
        pattern,
        NoTenant::Error,
        [
            ("warehouse", "{t}_dw".to_owned()),
            ("lookup", shared.to_owned()),
        ],
    )
    .expect("rule");
    rustango::testkit::reset_schema_aliases();
    rustango::tenancy::install_schema_aliases(rule).expect("install");
}

/// A rule whose `{t}_dw` is a name its own pattern matches.
fn put_wide_rule() {
    put_rule(
        r"^(?P<t>pur[0-9]+[a-z_]*)$",
        &format!("pur_{}ref", std::process::id()),
    );
}

async fn manage<DB: TenantDb>(
    pools: &TenantPools<DB>,
    url: &str,
    args: &[&str],
) -> Result<String, String> {
    let migrations = tempfile::tempdir().unwrap();
    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools,
        url,
        migrations.path(),
        rustango::testkit::routed_args(args),
        &mut buf,
    )
    .await
    .map(|()| String::from_utf8_lossy(&buf).into_owned())
    .map_err(|e| format!("{e}\n{}", String::from_utf8_lossy(&buf)))
}

async fn purge<DB: TenantDb>(
    pools: &TenantPools<DB>,
    url: &str,
    slug: &str,
) -> Result<String, String> {
    manage(
        pools,
        url,
        &["purge-tenant", slug, "--confirm", slug, "--purge-database"],
    )
    .await
}

async fn exec(pool: &Pool, sql: &str) {
    raw_execute_pool(sql, vec![], pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// A claim of `name` for `slug` at `place`, written by hand: a tenant whose
/// run claimed it, or a stale row.
async fn plant_claim(reg: &Pool, slug: &str, place: &str, logical: &str, name: &str) {
    let pg = reg.dialect().kind() == rustango::sql::DialectKind::Postgres;
    let values = if pg { "$1, $2, $3, $4" } else { "?, ?, ?, ?" };
    raw_execute_pool(
        &format!(
            "INSERT INTO rustango_tenant_siblings (org_slug, place, logical, physical, created_at) \
             VALUES ({values}, CURRENT_TIMESTAMP)"
        ),
        vec![
            slug.to_owned().into(),
            place.to_owned().into(),
            logical.to_owned().into(),
            name.to_owned().into(),
        ],
        reg,
    )
    .await
    .expect("plant claim");
}

/// `(slug, physical)` of every claim, sorted.
async fn claims(reg: &Pool) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = raw_query_pool(
        "SELECT org_slug, physical FROM rustango_tenant_siblings",
        vec![],
        reg,
    )
    .await
    .unwrap();
    rows.sort();
    rows
}

async fn org(reg: &Pool, slug: &str) -> Option<Org> {
    Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .first(reg)
        .await
        .unwrap()
}

fn collision(err: &str, name: &str, with: &str) {
    assert!(
        err.contains(&format!("`{name}`")) && err.contains(with),
        "expected `{name}` refused for {with}: {err}"
    );
    assert!(!err.contains("`other`"), "names the other tenant: {err}");
}

// ------------------------------------------------------------------ Postgres

/// The registry's place as the claims spell it: `host:port/database`.
#[cfg(feature = "postgres")]
fn pg_place(url: &str) -> String {
    let o: rustango::sql::sqlx::postgres::PgConnectOptions = url.parse().unwrap();
    format!(
        "{}:{}/{}",
        o.get_host().to_ascii_lowercase(),
        o.get_port(),
        o.get_database().unwrap()
    )
}

#[cfg(feature = "postgres")]
async fn pg_schema_exists(reg: &Pool, name: &str) -> bool {
    let n: Vec<(i64,)> = raw_query_pool(
        "SELECT count(*) FROM pg_namespace WHERE nspname = $1",
        vec![name.to_owned().into()],
        reg,
    )
    .await
    .unwrap();
    n[0].0 > 0
}

/// A Postgres registry in a scratch database, with schema-tenant roles off.
#[cfg(feature = "postgres")]
async fn pg_registry(
    admin: &str,
    roles: bool,
) -> (
    scratch_db::ScratchDb,
    Pool,
    TenantPools<rustango::sql::sqlx::Postgres>,
) {
    rustango::testkit::reset_org_cache();
    let db = scratch_db::ScratchDb::create(admin, "rustango_pur").await;
    let raw = rustango::sql::PgPool::connect(db.url()).await.unwrap();
    let cfg = rustango::tenancy::TenantPoolsConfig::default().with_schema_tenant_roles(roles);
    let pools = TenantPools::new(raw.clone()).config(cfg).login_secrets(
        rustango::tenancy::logins::LoginDeriver::new(
            rustango::auth::signed_cookie::SessionSecret::from_bytes(vec![5; 32]),
            None,
        ),
    );
    manage(&pools, db.url(), &["migrate-registry"])
        .await
        .expect("migrate-registry");
    (db, Pool::from(raw), pools)
}

/// Whether `role` may use schema `name`.
#[cfg(feature = "postgres")]
async fn pg_usage(reg: &Pool, role: &str, name: &str) -> bool {
    let n: Vec<(bool,)> = raw_query_pool(
        "SELECT has_schema_privilege($1, $2, 'USAGE')",
        vec![role.to_owned().into(), name.to_owned().into()],
        reg,
    )
    .await
    .unwrap();
    n[0].0
}

/// `o`'s query pool, which sets its login up, and that login.
#[cfg(feature = "postgres")]
async fn pg_login<DB: TenantDb>(pools: &TenantPools<DB>, o: &Org) -> String {
    let pool = pools.scoped_pool(o).await.unwrap();
    let user: Vec<(String,)> = raw_query_pool("SELECT current_user::text", vec![], &pool)
        .await
        .unwrap();
    user[0].0.clone()
}

/// A schema tenant `t` with its schema and its `warehouse` sibling made.
#[cfg(feature = "postgres")]
async fn pg_tenant(reg: &Pool, t: char) -> Org {
    for sql in [
        format!("CREATE SCHEMA \"{}\"", own(t)),
        format!("CREATE SCHEMA \"{}\"", dw(t)),
        format!("CREATE TABLE \"{}\".facts (id BIGINT PRIMARY KEY)", dw(t)),
    ] {
        exec(reg, &sql).await;
    }
    let mut o = Org::new(own(t));
    o.storage_mode = "schema".parse().unwrap();
    o.backend_kind = "postgres".parse().unwrap();
    o.schema_name = Some(own(t));
    o.host_pattern = Some(format!("{}.localhost", own(t)));
    o.insert(reg).await.unwrap();
    o
}

/// A new schema tenant whose sibling is another tenant's schema, or a name
/// another tenant claimed, is refused before its schema or row is made.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_a_create_whose_names_are_taken_makes_nothing() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) =
        Backend::Postgres.admin_url("pg_a_create_whose_names_are_taken_makes_nothing")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, pools) = pg_registry(&admin, false).await;

    // An off-pattern schema tenant whose schema is `a`'s sibling.
    exec(&reg, &format!("CREATE SCHEMA \"{}\"", dw('a'))).await;
    let mut legacy = Org::new("legacy".to_owned());
    legacy.storage_mode = "schema".parse().unwrap();
    legacy.backend_kind = "postgres".parse().unwrap();
    legacy.schema_name = Some(dw('a'));
    legacy.host_pattern = Some("legacy.localhost".into());
    legacy.insert(&reg).await.unwrap();
    let a = own('a');
    let err = manage(&pools, db.url(), &["create-tenant", &a, "--mode", "schema"])
        .await
        .unwrap_err();
    collision(&err, &dw('a'), "another tenant's schema");
    assert!(org(&reg, &a).await.is_none());
    assert!(
        !pg_schema_exists(&reg, &a).await,
        "the refused tenant's schema"
    );

    // `b`'s sibling is claimed by another tenant.
    plant_claim(&reg, "other", &pg_place(db.url()), "warehouse", &dw('b')).await;
    let b = own('b');
    let err = manage(&pools, db.url(), &["create-tenant", &b, "--mode", "schema"])
        .await
        .unwrap_err();
    collision(&err, &dw('b'), "another tenant");
    assert!(org(&reg, &b).await.is_none());
    assert!(!pg_schema_exists(&reg, &b).await);
    assert_eq!(claims(&reg).await, [("other".to_owned(), dw('b'))]);

    // A free name goes through.
    let c = own('c');
    manage(&pools, db.url(), &["create-tenant", &c, "--mode", "schema"])
        .await
        .expect("create c");
    assert!(org(&reg, &c).await.is_some());
}

/// A tenant whose names are not claimed yet still owns what the rule
/// renders for it: no new tenant's schema may be its sibling, and no login
/// is granted a sibling the registry has not claimed for its tenant.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_an_unclaimed_sibling_is_no_new_tenants_schema() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) =
        Backend::Postgres.admin_url("pg_an_unclaimed_sibling_is_no_new_tenants_schema")
    else {
        return;
    };
    let _rule = install().await;
    put_wide_rule();
    let (db, reg, pools) = pg_registry(&admin, true).await;
    let mut a = Org::new(own('a'));
    a.storage_mode = "schema".parse().unwrap();
    a.backend_kind = "postgres".parse().unwrap();
    a.schema_name = Some(own('a'));
    a.host_pattern = Some(format!("{}.localhost", own('a')));
    exec(&reg, &format!("CREATE SCHEMA \"{}\"", own('a'))).await;
    a.insert(&reg).await.unwrap();

    // `a`'s sibling as a new tenant's schema.
    let slug = format!("{}-dw", own('a'));
    let err = manage(
        &pools,
        db.url(),
        &[
            "create-tenant",
            &slug,
            "--mode",
            "schema",
            "--schema-name",
            &dw('a'),
        ],
    )
    .await
    .unwrap_err();
    collision(&err, &dw('a'), "another tenant");
    assert!(!err.contains(&format!("`{}`", own('a'))), "{err}");
    assert!(org(&reg, &slug).await.is_none());
    assert!(!pg_schema_exists(&reg, &dw('a')).await);

    // Made anyway (by hand, or before the rule): `a`'s login never gets it.
    exec(&reg, &format!("CREATE SCHEMA \"{}\"", dw('a'))).await;
    let login = pg_login(&pools, &a).await;
    assert!(pg_usage(&reg, &login, &own('a')).await);
    assert!(
        !pg_usage(&reg, &login, &dw('a')).await,
        "granted b's schema"
    );

    // A well-formed sibling no run claimed yet is not granted either.
    put_rule(r"^(?P<t>pur[0-9]+[a-z])$", &shared());
    let c = pg_tenant(&reg, 'c').await;
    let login = pg_login(&pools, &c).await;
    assert!(!pg_usage(&reg, &login, &dw('c')).await, "granted unclaimed");
    // Claimed (as its run would), it is granted when the login is set up again.
    let place = pg_place(db.url());
    plant_claim(&reg, &c.slug, &place, "warehouse", &dw('c')).await;
    exec(
        &reg,
        &format!(
            "INSERT INTO rustango_tenant_siblings (org_slug, place, physical, created_at) \
             VALUES ('{}', '{place}', '{}', CURRENT_TIMESTAMP)",
            c.slug,
            own('c')
        ),
    )
    .await;
    exec(
        &reg,
        &format!("REVOKE ALL ON SCHEMA \"{}\" FROM \"{login}\"", own('c')),
    )
    .await;
    pools.invalidate(&c.slug).await;
    let login = pg_login(&pools, &c).await;
    assert!(
        pg_usage(&reg, &login, &dw('c')).await,
        "the claimed sibling"
    );
}

/// Purge drops the siblings the tenant claimed and its claims, and leaves
/// another tenant's sibling, its claim and the shared schema. A sibling
/// another tenant claimed refuses the purge, which then drops nothing.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_purge_drops_only_the_tenants_claimed_siblings() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) =
        Backend::Postgres.admin_url("pg_purge_drops_only_the_tenants_claimed_siblings")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, pools) = pg_registry(&admin, false).await;
    let place = pg_place(db.url());
    exec(&reg, &format!("CREATE SCHEMA \"{}\"", shared())).await;
    pg_tenant(&reg, 'a').await;
    pg_tenant(&reg, 'b').await;
    pg_tenant(&reg, 'c').await;
    plant_claim(&reg, &own('b'), &place, "warehouse", &dw('b')).await;
    plant_claim(&reg, "other", &place, "warehouse", &dw('c')).await;

    purge(&pools, db.url(), &own('a')).await.expect("purge a");
    assert!(!pg_schema_exists(&reg, &dw('a')).await, "a's sibling");
    assert!(!pg_schema_exists(&reg, &own('a')).await);
    for kept in [dw('b'), own('b'), shared()] {
        assert!(pg_schema_exists(&reg, &kept).await, "{kept}");
    }
    let mut want = vec![("other".to_owned(), dw('c')), (own('b'), dw('b'))];
    want.sort();
    assert_eq!(claims(&reg).await, want, "a's claims are gone, b's stay");

    let err = purge(&pools, db.url(), &own('c')).await.unwrap_err();
    collision(&err, &dw('c'), "another tenant");
    assert!(pg_schema_exists(&reg, &dw('c')).await);
    assert!(pg_schema_exists(&reg, &own('c')).await);
    assert!(org(&reg, &own('c')).await.is_some_and(|o| o.active));
    assert_eq!(claims(&reg).await, want, "a refused purge claims nothing");
}

/// The registry under another host name is the same registry: a purge and a
/// migrate take the claims along, and a create still sees the old ones.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_claims_follow_the_registry_to_a_new_host_name() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) =
        Backend::Postgres.admin_url("pg_claims_follow_the_registry_to_a_new_host_name")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, pools) = pg_registry(&admin, false).await;
    for t in ['a', 'b'] {
        manage(
            &pools,
            db.url(),
            &["create-tenant", &own(t), "--mode", "schema"],
        )
        .await
        .unwrap_or_else(|e| panic!("create {t}: {e}"));
    }
    let want = claims(&reg).await;
    assert_eq!(want.len(), 4, "{want:?}");
    let rename = "UPDATE rustango_tenant_siblings SET place = 'old.example:5432/registry'";
    exec(&reg, rename).await;

    purge(&pools, db.url(), &own('a')).await.expect("purge a");
    assert!(!pg_schema_exists(&reg, &dw('a')).await);
    manage(&pools, db.url(), &["migrate-tenants"])
        .await
        .expect("migrate b");
    let places: Vec<(String,)> = raw_query_pool(
        "SELECT DISTINCT place FROM rustango_tenant_siblings",
        vec![],
        &reg,
    )
    .await
    .unwrap();
    assert_eq!(places, vec![(pg_place(db.url()),)], "b's claims moved");
    assert_eq!(claims(&reg).await.len(), 2);

    // A schema tenant's claim under an old name still keeps its names.
    let old = "old.example:5432/registry";
    plant_claim(&reg, "other", old, "own", "other").await;
    plant_claim(&reg, "other", old, "warehouse", &dw('c')).await;
    exec(
        &reg,
        "UPDATE rustango_tenant_siblings SET logical = NULL WHERE logical = 'own'",
    )
    .await;
    let c = own('c');
    let err = manage(&pools, db.url(), &["create-tenant", &c, "--mode", "schema"])
        .await
        .unwrap_err();
    collision(&err, &dw('c'), "another tenant");
    assert!(org(&reg, &c).await.is_none());
}

/// One row that cannot be read stops neither `migrate` nor `create-tenant`,
/// and no new tenant takes a schema that may be its own.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_an_unreadable_row_stops_no_other_tenant() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) = Backend::Postgres.admin_url("pg_an_unreadable_row_stops_no_other_tenant")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, pools) = pg_registry(&admin, false).await;
    pg_tenant(&reg, 'a').await;
    // Its own schema is `c`'s sibling, and nothing claims it.
    let mut bad = Org::new("bad".to_owned());
    bad.storage_mode = "schema".parse().unwrap();
    bad.backend_kind = "postgres".parse().unwrap();
    bad.schema_name = Some(dw('c'));
    bad.host_pattern = Some("bad.localhost".into());
    bad.insert(&reg).await.unwrap();
    exec(
        &reg,
        "UPDATE rustango_orgs SET storage_mode = 'Schema' WHERE slug = 'bad'",
    )
    .await;

    let ran = manage(&pools, db.url(), &["migrate-tenants"]).await;
    let text = ran.unwrap_or_else(|e| e);
    assert!(text.contains("bad"), "the bad row is reported: {text}");
    assert_eq!(claims(&reg).await.len(), 2, "a claimed its names: {text}");
    let b = own('b');
    manage(&pools, db.url(), &["create-tenant", &b, "--mode", "schema"])
        .await
        .expect("create b");
    let c = own('c');
    let err = manage(&pools, db.url(), &["create-tenant", &c, "--mode", "schema"])
        .await
        .unwrap_err();
    collision(&err, &dw('c'), "whose row cannot be read");
    assert!(org(&reg, &c).await.is_none());
    assert!(!pg_schema_exists(&reg, &c).await);
}

/// A view outside the sibling that `DROP SCHEMA … CASCADE` would take
/// refuses the purge before anything is claimed or dropped.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_an_outside_dependent_refuses_the_purge() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) = Backend::Postgres.admin_url("pg_an_outside_dependent_refuses_the_purge")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, pools) = pg_registry(&admin, false).await;
    pg_tenant(&reg, 'd').await;
    exec(
        &reg,
        &format!(
            "CREATE VIEW public.pur_outside AS SELECT id FROM \"{}\".facts",
            dw('d')
        ),
    )
    .await;

    let err = purge(&pools, db.url(), &own('d')).await.unwrap_err();
    assert!(err.contains("objects outside it"), "{err}");
    assert!(err.contains("pur_outside"), "{err}");
    assert!(pg_schema_exists(&reg, &dw('d')).await);
    assert!(pg_schema_exists(&reg, &own('d')).await);
    assert!(org(&reg, &own('d')).await.is_some_and(|o| o.active));
    assert!(
        claims(&reg).await.is_empty(),
        "a refused purge claims nothing"
    );
}

/// A claim on the shared name refuses the purge; without it the purge
/// drops the tenant's sibling and the shared schema stays.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_a_shared_name_survives_the_purge() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) = Backend::Postgres.admin_url("pg_a_shared_name_survives_the_purge") else {
        return;
    };
    let _rule = install().await;
    let (db, reg, pools) = pg_registry(&admin, false).await;
    exec(&reg, &format!("CREATE SCHEMA \"{}\"", shared())).await;
    exec(
        &reg,
        &format!("CREATE TABLE \"{}\".kinds (id INT)", shared()),
    )
    .await;
    pg_tenant(&reg, 'e').await;
    plant_claim(&reg, &own('e'), &pg_place(db.url()), "lookup", &shared()).await;

    let err = purge(&pools, db.url(), &own('e')).await.unwrap_err();
    collision(&err, &shared(), "shared");
    assert!(pg_schema_exists(&reg, &shared()).await);
    assert!(pg_schema_exists(&reg, &dw('e')).await);

    exec(&reg, "DELETE FROM rustango_tenant_siblings").await;
    purge(&pools, db.url(), &own('e')).await.expect("purge e");
    assert!(!pg_schema_exists(&reg, &dw('e')).await);
    assert!(pg_schema_exists(&reg, &shared()).await, "the shared schema");
    assert!(claims(&reg).await.is_empty());
}

// --------------------------------------------------------------------- MySQL

/// `url` pointed at database `db`.
#[cfg(feature = "mysql")]
fn on_db(url: &str, db: &str) -> String {
    let (base, rest) = url.rsplit_once('/').unwrap();
    let query = rest.split_once('?').map(|(_, q)| format!("?{q}"));
    format!("{base}/{db}{}", query.unwrap_or_default())
}

/// The server's place as the claims spell it: `host:port`.
#[cfg(feature = "mysql")]
fn my_place(url: &str) -> String {
    let o: rustango::sql::sqlx::mysql::MySqlConnectOptions = url.parse().unwrap();
    format!("{}:{}", o.get_host().to_ascii_lowercase(), o.get_port())
}

#[cfg(feature = "mysql")]
async fn my_database_exists(root: &Pool, name: &str) -> bool {
    let n: Vec<(i64,)> = raw_query_pool(
        "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
        vec![name.to_owned().into()],
        root,
    )
    .await
    .unwrap();
    n[0].0 > 0
}

#[cfg(feature = "mysql")]
async fn my_reset(root: &Pool, names: &[String]) {
    for n in names {
        exec(root, &format!("DROP DATABASE IF EXISTS `{n}`")).await;
    }
}

/// A MySQL registry in a scratch database, and the admin pool.
#[cfg(feature = "mysql")]
async fn my_registry(
    admin: &str,
) -> (
    scratch_db::ScratchDb,
    Pool,
    Pool,
    TenantPools<rustango::sql::sqlx::MySql>,
) {
    rustango::testkit::reset_org_cache();
    let db = scratch_db::ScratchDb::create(admin, "rustango_pur").await;
    let raw = rustango::sql::MySqlPool::connect(db.url()).await.unwrap();
    let pools = TenantPools::new(raw.clone());
    manage(&pools, db.url(), &["migrate-registry"])
        .await
        .expect("migrate-registry");
    let root = Pool::connect(admin).await.unwrap();
    (db, Pool::from(raw), root, pools)
}

/// Tenant `t` on database `<own>` it brings, created through the CLI.
#[cfg(feature = "mysql")]
async fn my_tenant<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    admin: &str,
    root: &Pool,
    t: char,
) -> Result<String, String> {
    exec(root, &format!("CREATE DATABASE IF NOT EXISTS `{}`", own(t))).await;
    manage(
        pools,
        registry_url,
        &[
            "create-tenant",
            &own(t),
            "--mode",
            "database",
            "--database-url",
            &on_db(admin, &own(t)),
        ],
    )
    .await
}

/// A database tenant whose sibling, or whose own database, another tenant
/// claimed is refused before it is registered, and nothing is made.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_a_create_whose_names_are_taken_makes_nothing() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) =
        Backend::MySql.admin_url("mysql_a_create_whose_names_are_taken_makes_nothing")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, root, pools) = my_registry(&admin).await;
    let all = [own('a'), dw('a'), own('b'), dw('b')];
    my_reset(&root, &all).await;
    let place = my_place(&admin);

    plant_claim(&reg, "other", &place, "warehouse", &dw('a')).await;
    let err = my_tenant(&pools, db.url(), &admin, &root, 'a')
        .await
        .unwrap_err();
    collision(&err, &dw('a'), "another tenant");
    assert!(org(&reg, &own('a')).await.is_none());
    assert!(
        !my_database_exists(&root, &dw('a')).await,
        "a sibling was made"
    );

    // The same server spelled another way is the same server.
    plant_claim(
        &reg,
        "other",
        &format!("alias-{place}"),
        "archive",
        &dw('b'),
    )
    .await;
    let err = my_tenant(&pools, db.url(), &admin, &root, 'b')
        .await
        .unwrap_err();
    collision(&err, &dw('b'), "another tenant");
    assert!(org(&reg, &own('b')).await.is_none());
    exec(
        &reg,
        &format!(
            "DELETE FROM rustango_tenant_siblings WHERE physical = '{}'",
            dw('b')
        ),
    )
    .await;

    // `b`'s database is a name another tenant claimed as its sibling.
    plant_claim(&reg, "other", &place, "archive", &own('b')).await;
    let err = my_tenant(&pools, db.url(), &admin, &root, 'b')
        .await
        .unwrap_err();
    collision(&err, &own('b'), "another tenant");
    assert!(org(&reg, &own('b')).await.is_none());
    assert_eq!(
        claims(&reg).await.len(),
        2,
        "a refused create claims nothing"
    );

    my_reset(&root, &all).await;
}

/// A database tenant whose names are not claimed yet still owns its
/// sibling: no new tenant's database may be it.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_an_unclaimed_sibling_is_no_new_tenants_database() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) =
        Backend::MySql.admin_url("mysql_an_unclaimed_sibling_is_no_new_tenants_database")
    else {
        return;
    };
    let _rule = install().await;
    put_wide_rule();
    let (db, reg, root, pools) = my_registry(&admin).await;
    let dw_dw = format!("{}_dw", dw('a'));
    let all = [own('a'), dw('a'), dw_dw.clone()];
    my_reset(&root, &all).await;
    exec(&root, &format!("CREATE DATABASE `{}`", own('a'))).await;
    let mut a = Org::new(own('a'));
    a.storage_mode = "database".parse().unwrap();
    a.backend_kind = "mysql".parse().unwrap();
    a.database_url = Some(on_db(&admin, &own('a')));
    a.insert(&reg).await.unwrap();

    exec(&root, &format!("CREATE DATABASE `{}`", dw('a'))).await;
    let slug = format!("{}-dw", own('a'));
    let err = manage(
        &pools,
        db.url(),
        &[
            "create-tenant",
            &slug,
            "--mode",
            "database",
            "--database-url",
            &on_db(&admin, &dw('a')),
        ],
    )
    .await
    .unwrap_err();
    collision(&err, &dw('a'), "another tenant");
    assert!(!err.contains(&format!("`{}`", own('a'))), "{err}");
    assert!(org(&reg, &slug).await.is_none());
    assert!(
        claims(&reg).await.is_empty(),
        "a refused create claims nothing"
    );
    assert!(!my_database_exists(&root, &dw_dw).await);
    my_reset(&root, &all).await;
}

/// An off-pattern tenant never claims its database: no new tenant's sibling
/// may be it, or the new tenant's first run would adopt it.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_an_off_pattern_database_is_no_new_tenants_sibling() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) =
        Backend::MySql.admin_url("mysql_an_off_pattern_database_is_no_new_tenants_sibling")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, root, pools) = my_registry(&admin).await;
    let all = [own('a'), dw('a')];
    my_reset(&root, &all).await;
    // `<a>_dw` is off the pattern: its tenant gets no names and claims none.
    exec(&root, &format!("CREATE DATABASE `{}`", dw('a'))).await;
    let mut off = Org::new(format!("{}-off", own('a')));
    off.storage_mode = "database".parse().unwrap();
    off.backend_kind = "mysql".parse().unwrap();
    off.database_url = Some(on_db(&admin, &dw('a')));
    off.insert(&reg).await.unwrap();

    exec(&root, &format!("CREATE DATABASE `{}`", own('a'))).await;
    let err = manage(
        &pools,
        db.url(),
        &[
            "create-tenant",
            &own('a'),
            "--mode",
            "database",
            "--database-url",
            &on_db(&admin, &own('a')),
        ],
    )
    .await
    .unwrap_err();
    collision(&err, &dw('a'), "another tenant");
    assert!(org(&reg, &own('a')).await.is_none());
    assert!(
        claims(&reg).await.is_empty(),
        "a refused create claims nothing"
    );
    assert!(my_database_exists(&root, &dw('a')).await);
    my_reset(&root, &all).await;
}

/// Purge drops the siblings the tenant claimed (claimed at purge when its
/// run has not yet) with their claims; another tenant's sibling and the
/// shared database stay. A sibling another tenant claimed refuses the
/// purge, which then drops nothing.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_purge_drops_only_the_tenants_claimed_siblings() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) =
        Backend::MySql.admin_url("mysql_purge_drops_only_the_tenants_claimed_siblings")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, root, pools) = my_registry(&admin).await;
    let all = [
        own('a'),
        dw('a'),
        own('b'),
        dw('b'),
        own('c'),
        dw('c'),
        shared(),
    ];
    my_reset(&root, &all).await;
    for n in [dw('a'), dw('b'), dw('c'), shared()] {
        exec(&root, &format!("CREATE DATABASE `{n}`")).await;
    }
    for t in ['a', 'b', 'c'] {
        my_tenant(&pools, db.url(), &admin, &root, t)
            .await
            .unwrap_or_else(|e| panic!("create {t}: {e}"));
    }
    // Each create's run claimed its database and sibling: `a` forgets its
    // sibling's claim, so the purge claims it, and `c`'s goes to another tenant.
    assert_eq!(claims(&reg).await.len(), 6, "each run claims its names");
    for sql in [
        format!(
            "DELETE FROM rustango_tenant_siblings WHERE physical = '{}'",
            dw('a')
        ),
        format!(
            "UPDATE rustango_tenant_siblings SET org_slug = 'other' WHERE physical = '{}'",
            dw('c')
        ),
    ] {
        exec(&reg, &sql).await;
    }

    purge(&pools, db.url(), &own('a')).await.expect("purge a");
    assert!(!my_database_exists(&root, &dw('a')).await, "a's sibling");
    assert!(!my_database_exists(&root, &own('a')).await);
    for kept in [dw('b'), own('b'), shared()] {
        assert!(my_database_exists(&root, &kept).await, "{kept}");
    }
    let mut want = vec![
        ("other".to_owned(), dw('c')),
        (own('b'), dw('b')),
        (own('b'), own('b')),
        (own('c'), own('c')),
    ];
    want.sort();
    assert_eq!(claims(&reg).await, want, "a's claims are gone, b's stay");

    let err = purge(&pools, db.url(), &own('c')).await.unwrap_err();
    collision(&err, &dw('c'), "another tenant");
    assert!(my_database_exists(&root, &dw('c')).await);
    assert!(my_database_exists(&root, &own('c')).await);
    assert!(org(&reg, &own('c')).await.is_some_and(|o| o.active));
    assert_eq!(claims(&reg).await, want, "a refused purge claims nothing");

    my_reset(&root, &all).await;
}

/// A tenant whose URL names its server another way still purges; one at a
/// place that cannot be shown to be that server does not.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_claims_follow_the_server_to_a_new_host_name() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) = Backend::MySql.admin_url("mysql_claims_follow_the_server_to_a_new_host_name")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, root, pools) = my_registry(&admin).await;
    let all = [own('a'), dw('a')];
    my_reset(&root, &all).await;
    my_tenant(&pools, db.url(), &admin, &root, 'a')
        .await
        .expect("create a");
    let place = my_place(&admin);
    let (host, port) = place.rsplit_once(':').unwrap();
    let at = |place: String| format!("UPDATE rustango_tenant_siblings SET place = '{place}'");
    exec(&reg, &at(format!("{host}:1"))).await;
    let err = purge(&pools, db.url(), &own('a')).await.unwrap_err();
    assert!(err.contains("was claimed as"), "{err}");
    assert!(my_database_exists(&root, &dw('a')).await);

    let alias = if host == "localhost" {
        "127.0.0.1"
    } else {
        "localhost"
    };
    exec(&reg, &at(format!("{alias}:{port}"))).await;
    purge(&pools, db.url(), &own('a')).await.expect("purge a");
    assert!(!my_database_exists(&root, &dw('a')).await, "a's sibling");
    assert!(claims(&reg).await.is_empty());
    my_reset(&root, &all).await;
}

/// A lock on the sibling stops the purge after the tenant's own database
/// went: the error says so, and the next purge finishes.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_a_locked_sibling_names_what_is_gone_and_purges_again() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) =
        Backend::MySql.admin_url("mysql_a_locked_sibling_names_what_is_gone_and_purges_again")
    else {
        return;
    };
    let _rule = install().await;
    let (db, reg, root, pools) = my_registry(&admin).await;
    let all = [own('l'), dw('l'), shared()];
    my_reset(&root, &all).await;
    for n in [dw('l'), shared()] {
        exec(&root, &format!("CREATE DATABASE `{n}`")).await;
    }
    my_tenant(&pools, db.url(), &admin, &root, 'l')
        .await
        .unwrap_or_else(|e| panic!("create l: {e}"));
    // Keys both ways: no drop order passes the checks.
    let (o, d) = (own('l'), dw('l'));
    for sql in [
        format!("CREATE TABLE `{o}`.parent (id BIGINT PRIMARY KEY)"),
        format!(
            "CREATE TABLE `{d}`.facts (id BIGINT PRIMARY KEY, p BIGINT, \
             FOREIGN KEY (p) REFERENCES `{o}`.parent (id))"
        ),
        format!(
            "CREATE TABLE `{o}`.child (id BIGINT PRIMARY KEY, f BIGINT, \
             FOREIGN KEY (f) REFERENCES `{d}`.facts (id))"
        ),
        // Not reached by the keys, so the own database still drops.
        format!("CREATE TABLE `{d}`.held (id BIGINT PRIMARY KEY)"),
    ] {
        exec(&root, &sql).await;
    }
    let Pool::Mysql(my) = &root else {
        unreachable!()
    };
    let mut held = my.begin().await.unwrap();
    rustango::testkit::sql::query(&format!("SELECT * FROM `{d}`.held"))
        .execute(&mut *held)
        .await
        .unwrap();
    let err = purge(&pools, db.url(), &o).await.unwrap_err();
    assert!(err.contains("is in use"), "{err}");
    let gone = err.split("Already gone: ").nth(1).expect("what is gone");
    // The steps printed after it name the sibling too.
    let gone = gone.split(". The tenant").next().unwrap();
    assert!(gone.contains(&o) && !gone.contains(&d), "{err}");
    assert!(!my_database_exists(&root, &o).await);
    assert!(my_database_exists(&root, &d).await);
    assert!(org(&reg, &o).await.is_some_and(|row| !row.active));
    assert!(claims(&reg).await.iter().any(|(_, n)| *n == d));
    held.rollback().await.unwrap();

    purge(&pools, db.url(), &o).await.expect("purge again");
    assert!(!my_database_exists(&root, &d).await);
    assert!(org(&reg, &o).await.is_none());
    my_reset(&root, &all).await;
}

/// Postgres drops the schema and its siblings in one transaction: a lock on
/// one keeps them all.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_a_locked_sibling_keeps_every_schema() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) = Backend::Postgres.admin_url("pg_a_locked_sibling_keeps_every_schema") else {
        return;
    };
    let _rule = install().await;
    let (db, reg, pools) = pg_registry(&admin, false).await;
    pg_tenant(&reg, 'l').await;
    let Pool::Postgres(pg) = &reg else {
        unreachable!()
    };
    let mut held = pg.begin().await.unwrap();
    rustango::testkit::sql::query(&format!("SELECT * FROM \"{}\".facts", dw('l')))
        .execute(&mut *held)
        .await
        .unwrap();
    let err = purge(&pools, db.url(), &own('l')).await.unwrap_err();
    assert!(err.contains("is in use"), "{err}");
    assert!(!err.contains("Already gone"), "{err}");
    for kept in [own('l'), dw('l')] {
        assert!(pg_schema_exists(&reg, &kept).await, "{kept}");
    }
    held.rollback().await.unwrap();

    purge(&pools, db.url(), &own('l'))
        .await
        .expect("purge again");
    for gone in [own('l'), dw('l')] {
        assert!(!pg_schema_exists(&reg, &gone).await, "{gone}");
    }
}
