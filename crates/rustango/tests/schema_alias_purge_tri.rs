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
    let rule = SchemaAliasRule::new(
        r"^(?P<t>pur[0-9]+[a-z])$",
        NoTenant::Error,
        [("warehouse", "{t}_dw".to_owned()), ("lookup", shared())],
    )
    .expect("rule");
    rustango::testkit::reset_schema_aliases();
    rustango::tenancy::install_schema_aliases(rule).expect("install");
    Installed(guard)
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
) -> (
    scratch_db::ScratchDb,
    Pool,
    TenantPools<rustango::sql::sqlx::Postgres>,
) {
    rustango::testkit::reset_org_cache();
    let db = scratch_db::ScratchDb::create(admin, "rustango_pur").await;
    let raw = rustango::sql::sqlx::PgPool::connect(db.url())
        .await
        .unwrap();
    let cfg = rustango::tenancy::TenantPoolsConfig::default().with_schema_tenant_roles(false);
    let pools = TenantPools::new(raw.clone()).config(cfg);
    manage(&pools, db.url(), &["migrate-registry"])
        .await
        .expect("migrate-registry");
    (db, Pool::from(raw), pools)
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
    let (db, reg, pools) = pg_registry(&admin).await;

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
    collision(&err, &dw('b'), "tenant `other`");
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
    let (db, reg, pools) = pg_registry(&admin).await;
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
    collision(&err, &dw('c'), "tenant `other`");
    assert!(pg_schema_exists(&reg, &dw('c')).await);
    assert!(pg_schema_exists(&reg, &own('c')).await);
    assert!(org(&reg, &own('c')).await.is_some_and(|o| o.active));
    assert_eq!(claims(&reg).await, want, "a refused purge claims nothing");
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
    let (db, reg, pools) = pg_registry(&admin).await;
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
    let (db, reg, pools) = pg_registry(&admin).await;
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
    let raw = rustango::sql::sqlx::MySqlPool::connect(db.url())
        .await
        .unwrap();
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
    collision(&err, &dw('a'), "tenant `other`");
    assert!(org(&reg, &own('a')).await.is_none());
    assert!(
        !my_database_exists(&root, &dw('a')).await,
        "a sibling was made"
    );

    // `b`'s database is a name another tenant claimed as its sibling.
    plant_claim(&reg, "other", &place, "archive", &own('b')).await;
    let err = my_tenant(&pools, db.url(), &admin, &root, 'b')
        .await
        .unwrap_err();
    collision(&err, &own('b'), "tenant `other`");
    assert!(org(&reg, &own('b')).await.is_none());
    assert_eq!(
        claims(&reg).await.len(),
        2,
        "a refused create claims nothing"
    );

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
    collision(&err, &dw('c'), "tenant `other`");
    assert!(my_database_exists(&root, &dw('c')).await);
    assert!(my_database_exists(&root, &own('c')).await);
    assert!(org(&reg, &own('c')).await.is_some_and(|o| o.active));
    assert_eq!(claims(&reg).await, want, "a refused purge claims nothing");

    my_reset(&root, &all).await;
}
