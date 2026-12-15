//! Schema aliases follow the connection on a live server: two Postgres
//! schema tenants and two MySQL database tenants each name their own
//! sibling through every pool and connection the framework hands out, an
//! off-pattern tenant is refused, and a request names only the tenant it was
//! dispatched to. An engine v1 tenant run claims and fills each sibling, and
//! reconciles against it. SQLite tenants have no aliases.
//!
//! The Postgres arm skips without `DATABASE_URL`, the MySQL arm without
//! `MYSQL_TEST_URL`; both logins must create databases.

#![cfg(all(feature = "tenancy", feature = "testkit"))]
// The helpers serve both live arms; a build with one backend uses part of them.
#![cfg_attr(
    not(all(feature = "postgres", feature = "mysql", feature = "sqlite")),
    allow(dead_code, unused_imports)
)]

use rustango::core::tenant::Org;
use rustango::prelude::*;
use rustango::sql::{
    raw_execute_pool, raw_query_pool, tenant_databases, tenant_databases_on, tenant_schema,
    tenant_schema_strict, tenant_schema_strict_on, Auto, CurrentTask, Pool, SchemaAliasError,
    SchemaSource,
};
use rustango::tenancy::{NoTenant, SchemaAliasRule, TenantDb, TenantPools, TenantPoolsConfig};
use rustango::Model;

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

/// In each tenant's `warehouse` sibling.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sat_facts", schema = "warehouse")]
pub struct Fact {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub label: String,
    /// MySQL reads it back after an upsert.
    #[rustango(auto_now_add)]
    pub created: Auto<chrono::DateTime<chrono::Utc>>,
}

/// In the shared `sat_lookup`: every tenant reads it, none writes it.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sat_lookup_rows", schema = "lookup", managed = false)]
pub struct LookupRow {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 50)]
    pub label: String,
}

/// `sat_lookup.sat_lookup_rows` with one row, made by the admin.
async fn make_shared(admin: &Pool, at: &str) {
    for sql in [
        format!("CREATE TABLE {at} (id BIGINT PRIMARY KEY, label VARCHAR(50) NOT NULL)"),
        format!("INSERT INTO {at} (id, label) VALUES (1, 'shared')"),
    ] {
        raw_execute_pool(&sql, vec![], admin).await.unwrap();
    }
}

/// Every ORM write to the shared name is refused before it reaches the
/// server, whatever the login may do; reads still work.
async fn shared_writes_are_refused(pool: &Pool) {
    let refused = |what: &str, e: Option<rustango::sql::ExecError>| {
        let e = e.unwrap_or_else(|| panic!("{what} wrote the shared name"));
        assert!(
            matches!(
                e,
                rustango::sql::ExecError::Sql(rustango::sql::SqlError::SchemaAlias(
                    SchemaAliasError::SharedReadOnly { .. }
                ))
            ),
            "{what}: {e:?}"
        );
    };
    let row = |id| LookupRow {
        id,
        label: "x".to_owned(),
    };
    refused("insert", row(2).insert(pool).await.err());
    refused(
        "bulk insert",
        LookupRow::bulk_insert(&mut [row(3), row(4)], pool)
            .await
            .err(),
    );
    refused(
        "update where",
        LookupRow::update_where("id", 1_i64, "label", "y", pool)
            .await
            .err(),
    );
    refused(
        "update",
        LookupRow::objects()
            .update()
            .set("label", "y")
            .execute(pool)
            .await
            .err(),
    );
    refused(
        "delete where",
        LookupRow::delete_where("id", 1_i64, pool).await.err(),
    );
    refused("truncate", LookupRow::truncate(pool).await.err());
    let rows = LookupRow::objects().fetch(pool).await.expect("read shared");
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        ["shared"]
    );
}

/// The rule is process-wide: one test at a time installs it.
static RULE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Removes the rule when the test ends, even on a panic.
struct Installed(#[allow(dead_code)] tokio::sync::MutexGuard<'static, ()>);

impl Drop for Installed {
    fn drop(&mut self) {
        rustango::testkit::reset_schema_aliases();
    }
}

async fn install(no_tenant: NoTenant) -> Installed {
    let guard = RULE_LOCK.lock().await;
    let rule = SchemaAliasRule::new(
        r"^(?P<prefix>sat[0-9]+[ab])_web$",
        no_tenant,
        // `sat_lookup` is shared and never made: no run writes it.
        [("warehouse", "{prefix}_dw"), ("lookup", "sat_lookup")],
    )
    .expect("rule");
    rustango::testkit::reset_schema_aliases();
    rustango::tenancy::install_schema_aliases(rule).expect("install");
    Installed(guard)
}

/// Holds the rule lock with no rule installed.
async fn no_rule() -> Installed {
    let guard = RULE_LOCK.lock().await;
    rustango::testkit::reset_schema_aliases();
    Installed(guard)
}

/// `source` takes its own names (and under the rule a map key), and refuses
/// `others`, a shared name, and any name that is no identifier.
fn assert_strict<S: SchemaSource + ?Sized>(
    source: &S,
    own: &str,
    dw: Option<&str>,
    others: &[&str],
) {
    let not_own = |name: &str| {
        let r = tenant_schema_strict(name, source);
        assert!(
            matches!(r, Err(SchemaAliasError::NotOwn { .. })),
            "{name} was not refused: {r:?}"
        );
    };
    assert_eq!(tenant_schema_strict(own, source).unwrap(), own);
    match dw {
        Some(dw) => {
            assert_eq!(tenant_schema_strict("warehouse", source).unwrap(), dw);
            assert_eq!(tenant_schema_strict(dw, source).unwrap(), dw);
            assert_eq!(
                tenant_schema_strict("lookup", source).unwrap(),
                "sat_lookup"
            );
            not_own("sat_lookup");
            assert_eq!(tenant_databases(source).unwrap(), [own, dw]);
        }
        None => {
            not_own("warehouse");
            assert_eq!(tenant_databases(source).unwrap(), [own]);
        }
    }
    for other in others {
        not_own(other);
    }
    for bad in [
        format!("{own}.x"),
        format!("`{own}`"),
        format!("\"{own}\""),
        format!("{own}'"),
    ] {
        assert!(
            matches!(
                tenant_schema_strict(&bad, source),
                Err(SchemaAliasError::InvalidName { .. })
            ),
            "{bad} was not refused"
        );
    }
}

/// Tenant `t`'s own name and its sibling: `sat<pid><t>_web`, `sat<pid><t>_dw`.
fn names(t: char) -> (String, String) {
    let pid = std::process::id();
    (format!("sat{pid}{t}_web"), format!("sat{pid}{t}_dw"))
}

fn fact(label: &str) -> Fact {
    Fact {
        id: Auto::default(),
        label: label.to_owned(),
        created: Auto::default(),
    }
}

fn org(
    slug: &str,
    storage: &str,
    backend: &str,
    url: Option<String>,
    schema: Option<String>,
) -> Org {
    let mut o = Org::new(slug.to_owned());
    o.storage_mode = storage.parse().unwrap();
    o.backend_kind = backend.parse().unwrap();
    o.database_url = url;
    o.schema_name = schema;
    o.host_pattern = Some(format!("{slug}.localhost"));
    o
}

async fn migrate_registry<DB: TenantDb>(pools: &TenantPools<DB>, url: &str) {
    let migrations = tempfile::tempdir().unwrap();
    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools,
        url,
        migrations.path(),
        vec!["migrate-registry".to_owned()],
        &mut buf,
    )
    .await
    .expect("migrate-registry");
}

fn labels(rows: &[Fact]) -> Vec<String> {
    let mut l: Vec<String> = rows.iter().map(|f| f.label.clone()).collect();
    l.sort();
    l
}

/// The labels in `table`, read by the admin.
async fn stored(admin: &Pool, table: &str) -> Vec<String> {
    let rows: Vec<(String,)> = raw_query_pool(
        &format!("SELECT label FROM {table} ORDER BY label"),
        vec![],
        admin,
    )
    .await
    .unwrap();
    rows.into_iter().map(|r| r.0).collect()
}

/// `url` pointed at database `db`.
#[cfg(feature = "mysql")]
fn on_db(url: &str, db: &str) -> String {
    let (base, rest) = url.rsplit_once('/').unwrap();
    let query = rest.split_once('?').map(|(_, q)| format!("?{q}"));
    format!("{base}/{db}{}", query.unwrap_or_default())
}

/// Rows of each tenant's `sat_owners` with their count of `sat_facts`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sat_owners")]
pub struct Owner {
    #[rustango(primary_key)]
    pub id: i64,
}

/// A v1 project whose one migration makes `Fact` in the sibling.
fn v1_project() -> tempfile::TempDir {
    use rustango::core::Model as _;
    let dir = tempfile::tempdir().unwrap();
    let snap = rustango::migrate::SchemaSnapshot::from_models(&[Fact::SCHEMA]);
    rustango::migrate::make_migrations_from(dir.path(), &snap, None)
        .unwrap()
        .unwrap();
    dir
}

/// A squash that replaces nothing this ledger holds: its table `sat_owners`
/// exists, so it is faked if `sat_facts.note` (in the sibling) is live.
fn v1_squash() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let field = |name: &str, ty: &str, pk: bool| {
        serde_json::json!({ "name": name, "column": name, "ty": ty,
            "nullable": !pk, "primary_key": pk })
    };
    let mig = serde_json::json!({
        "name": "0001_squashed",
        "created_at": "2026-12-10T00:00:00+00:00",
        "atomic": true,
        "replaces": ["0001_old"],
        "snapshot": { "tables": [
            { "name": "sat_owners", "model": "Owner", "fields": [field("id", "i64", true)] },
            { "name": "sat_facts", "model": "Fact", "schema": "warehouse",
              "fields": [field("id", "i64", true), field("note", "i64", false)] }
        ] },
        "forward": [
            { "schema": { "CreateTable": "sat_owners" } },
            { "schema": { "AddColumn": { "table": "sat_facts", "column": "note" } } }
        ]
    });
    std::fs::write(dir.path().join("0001_squashed.json"), mig.to_string()).unwrap();
    dir
}

/// A v1 project whose one migration makes `sat_lookup_rows` on the shared
/// name, plus `sat_refs` in the tenant's own schema with an FK into it.
fn v1_shared_project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let field = |name: &str, ty: &str, pk: bool| {
        serde_json::json!({ "name": name, "column": name, "ty": ty,
            "nullable": false, "primary_key": pk })
    };
    let mut fk = field("lookup_id", "i64", false);
    fk["fk"] = serde_json::json!({ "kind": "fk", "to": "sat_lookup_rows", "on": "id" });
    let mig = serde_json::json!({
        "name": "0001_shared",
        "created_at": "2026-12-11T00:00:00+00:00",
        "atomic": true,
        "snapshot": { "tables": [
            { "name": "sat_lookup_rows", "model": "LookupRow", "schema": "lookup",
              "fields": [field("id", "i64", true), field("label", "i64", false)] },
            { "name": "sat_refs", "model": "Ref",
              "fields": [field("id", "i64", true), fk] }
        ] },
        "forward": [
            { "schema": { "CreateTable": "sat_lookup_rows" } },
            { "schema": { "CreateTable": "sat_refs" } }
        ]
    });
    std::fs::write(dir.path().join("0001_shared.json"), mig.to_string()).unwrap();
    dir
}

/// The names the registry holds claimed for `slug`.
async fn claims(registry: &Pool, slug: &str) -> Vec<String> {
    let rows: Vec<(String,)> = raw_query_pool(
        &format!(
            "SELECT physical FROM rustango_tenant_siblings \
             WHERE org_slug = '{slug}' ORDER BY physical"
        ),
        vec![],
        registry,
    )
    .await
    .unwrap();
    rows.into_iter().map(|r| r.0).collect()
}

/// An engine v1 run on tenant `o`: its sibling `dw` claimed and `sat_facts`
/// made there, not in `own`; then a squash reconciled against the sibling's
/// columns, and a child count read from it. `at` quotes `schema.table`.
async fn v1_run_places_and_reconciles<DB: TenantDb>(
    pools: &TenantPools<DB>,
    url: &str,
    o: &Org,
    (own, dw): (&str, &str),
    admin: &Pool,
    at: fn(&str, &str) -> String,
) {
    let project = v1_project();
    let report = rustango::tenancy::migrate_tenants(
        pools,
        project.path(),
        rustango::tenancy::MigrateOptions::new().registry_url(url),
    )
    .await
    .expect("v1 fleet run");
    assert!(report.all_ok(), "{:?}", report.tenants);
    let outcome = report.tenants.iter().find(|t| t.slug == o.slug).unwrap();
    assert_eq!(outcome.databases, [own, dw], "only what the run writes");
    let registry = pools.registry_pool();
    assert!(
        claims(&registry, &o.slug).await.iter().any(|c| c == dw),
        "the v1 run claimed no sibling"
    );
    assert!(stored(admin, &at(dw, "sat_facts")).await.is_empty());
    let in_own = raw_query_pool::<(String,)>(
        &format!("SELECT label FROM {}", at(own, "sat_facts")),
        vec![],
        admin,
    )
    .await;
    assert!(
        in_own.is_err(),
        "sat_facts was made in the tenant's own database"
    );

    // Reconcile reads the placed table where it lives.
    for sql in [
        format!(
            "CREATE TABLE {} (id BIGINT PRIMARY KEY)",
            at(own, "sat_owners")
        ),
        format!(
            "ALTER TABLE {} ADD COLUMN note BIGINT NULL",
            at(dw, "sat_facts")
        ),
    ] {
        raw_execute_pool(&sql, vec![], admin).await.unwrap();
    }
    let pool = pools.scoped_pool(o).await.unwrap();
    let squash = v1_squash();
    let ran = rustango::migrate::migrate_with_ledger(&pool, squash.path(), "sat_ledger")
        .await
        .expect("the squash reconciles against the sibling's columns");
    assert_eq!(ran.len(), 1);

    // A child count names the sibling.
    Owner { id: 1 }.insert(&pool).await.unwrap();
    let counted =
        rustango::sql::annotate_count_children_on(Owner::objects(), "sat_facts", "note", &pool)
            .await
            .expect("the child count reads the sibling");
    assert_eq!(counted.iter().map(|(_, n)| *n).collect::<Vec<_>>(), [0]);
}

// ------------------------------------------------------------------ Postgres

#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_schema_tenants_name_their_own_siblings() {
    use rustango::testkit::matrix::Backend;
    let Some(admin) = Backend::Postgres.admin_url("pg_schema_tenants_name_their_own_siblings")
    else {
        return;
    };
    let _rule = install(NoTenant::Error).await;
    rustango::testkit::reset_org_cache();
    let db = scratch_db::ScratchDb::create(&admin, "rustango_sat").await;
    let raw = rustango::sql::sqlx::PgPool::connect(db.url())
        .await
        .unwrap();
    let reg = Pool::from(raw.clone());
    let cfg = TenantPoolsConfig::default().with_schema_tenant_roles(false);
    let pools = TenantPools::new(raw.clone()).config(cfg.clone());
    migrate_registry(&pools, db.url()).await;
    let mut orgs = Vec::new();
    for t in ['a', 'b'] {
        let (own, dw) = names(t);
        for sql in [
            format!("CREATE SCHEMA \"{own}\""),
            format!("CREATE SCHEMA \"{dw}\""),
            format!(
                "CREATE TABLE \"{dw}\".sat_facts (id BIGSERIAL PRIMARY KEY, \
                 label VARCHAR(50) NOT NULL, created TIMESTAMPTZ NOT NULL)"
            ),
        ] {
            raw_execute_pool(&sql, vec![], &reg).await.unwrap();
        }
        let mut o = org(&format!("t{t}"), "schema", "postgres", None, Some(own));
        o.insert(&reg).await.unwrap();
        orgs.push(o);
    }
    let (a_dw, b_dw) = (names('a').1, names('b').1);
    raw_execute_pool("CREATE SCHEMA sat_lookup", vec![], &reg)
        .await
        .unwrap();
    make_shared(&reg, "sat_lookup.sat_lookup_rows").await;
    // No tenant logins: only the ORM keeps the shared name read-only.
    shared_writes_are_refused(&pools.scoped_pool(&orgs[0]).await.unwrap()).await;

    // The cached query pool: names and rows in each tenant's own sibling.
    for (o, dw, label) in [(&orgs[0], &a_dw, "a1"), (&orgs[1], &b_dw, "b1")] {
        let pool = pools.scoped_pool(o).await.unwrap();
        assert_eq!(tenant_schema("warehouse", &pool).unwrap(), *dw);
        fact(label).insert(&pool).await.unwrap();
    }
    assert_eq!(stored(&reg, &format!("\"{a_dw}\".sat_facts")).await, ["a1"]);
    assert_eq!(stored(&reg, &format!("\"{b_dw}\".sat_facts")).await, ["b1"]);

    // A raw `&PgPool` names its tenant through its tag.
    let pool_a = pools.scoped_pool(&orgs[0]).await.unwrap();
    let rows = Fact::objects()
        .fetch_on(pool_a.as_postgres().unwrap())
        .await
        .expect("a raw PgPool names its tenant");
    assert_eq!(labels(&rows), ["a1"]);

    // A held connection names itself; a bare one outside any scope is refused.
    let mut conn = pools.acquire(&orgs[1]).await.unwrap();
    assert_eq!(tenant_schema("warehouse", &conn).unwrap(), b_dw);
    let rows = Fact::objects()
        .fetch_on(&mut conn)
        .await
        .expect("the held connection names tenant b");
    assert_eq!(labels(&rows), ["b1"]);
    fact("b2").insert_on(&mut conn).await.unwrap();
    assert!(
        Fact::objects().fetch_on(&mut **conn).await.is_err(),
        "a bare connection with no scope took a guess"
    );
    // The server says which schema a bare connection is on.
    assert_eq!(
        rustango::sql::tenant_schema_on("warehouse", &mut **conn)
            .await
            .unwrap(),
        b_dw
    );
    drop(conn);
    assert_eq!(
        stored(&reg, &format!("\"{b_dw}\".sat_facts")).await,
        ["b1", "b2"]
    );

    // Uncached: a registry connection on the tenant's path, and the
    // transaction its insert opens, still name the tenant.
    rustango::testkit::reset_org_cache();
    let uncached =
        TenantPools::new(raw.clone()).config(cfg.clone().with_max_cached_scoped_pools(0));
    let mut conn = uncached.acquire(&orgs[0]).await.unwrap();
    assert_eq!(tenant_schema("warehouse", &conn).unwrap(), a_dw);
    fact("a2").insert_on(&mut conn).await.unwrap();
    assert_eq!(
        labels(&Fact::objects().fetch_on(&mut conn).await.unwrap()),
        ["a1", "a2"]
    );
    drop(conn);
    assert_eq!(
        stored(&reg, &format!("\"{a_dw}\".sat_facts")).await,
        ["a1", "a2"]
    );

    // The DDL pool logs in as the registry on the tenant's schema.
    let with_roles = TenantPools::new(raw.clone())
        .config(cfg.with_schema_tenant_roles(true))
        .login_secrets(rustango::tenancy::logins::LoginDeriver::new(
            rustango::auth::signed_cookie::SessionSecret::from_bytes(vec![7; 32]),
            None,
        ));
    let ddl = with_roles.ddl_pool(&orgs[1]).await.unwrap();
    assert_eq!(tenant_schema("warehouse", &ddl).unwrap(), b_dw);
    ddl.close().await;

    // The registry gets `no_tenant`, here refused.
    assert!(tenant_schema("warehouse", &pools.registry_pool()).is_err());
    raw.close().await;
}

/// A bare connection on an off-pattern schema is refused even under
/// `logical`; one on the registry's own schema gets `no_tenant`.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn an_off_pattern_pg_schema_is_refused_on_a_bare_connection() {
    use rustango::testkit::matrix::Backend;
    let test = "an_off_pattern_pg_schema_is_refused_on_a_bare_connection";
    let Some(admin) = Backend::Postgres.admin_url(test) else {
        return;
    };
    let _rule = install(NoTenant::Logical).await;
    let db = scratch_db::ScratchDb::create(&admin, "rustango_sat").await;
    let raw = rustango::sql::sqlx::PgPool::connect(db.url())
        .await
        .unwrap();
    let _pools = TenantPools::new(raw.clone());
    let legacy = format!("sat{}legacy", std::process::id());
    raw_execute_pool(
        &format!("CREATE SCHEMA \"{legacy}\""),
        vec![],
        &Pool::from(raw.clone()),
    )
    .await
    .unwrap();
    let mut conn = raw.acquire().await.unwrap();
    assert_eq!(
        rustango::sql::tenant_schema_on("warehouse", &mut *conn)
            .await
            .unwrap(),
        "warehouse"
    );
    drop(conn);
    // A connection opened by hand on the off-pattern schema.
    let opts: rustango::sql::sqlx::postgres::PgConnectOptions = db.url().parse().unwrap();
    let on_legacy =
        rustango::sql::sqlx::PgPool::connect_with(opts.options([("search_path", &legacy)]))
            .await
            .unwrap();
    let mut conn = on_legacy.acquire().await.unwrap();
    let err = rustango::sql::tenant_schema_on("warehouse", &mut *conn)
        .await
        .expect_err("an off-pattern schema read the shared one");
    assert!(err.to_string().contains(&legacy), "{err}");
    drop(conn);
    on_legacy.close().await;
    raw.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_v1_pg_schema_run_claims_and_fills_its_sibling() {
    use rustango::testkit::matrix::Backend;
    let test = "a_v1_pg_schema_run_claims_and_fills_its_sibling";
    let Some(admin) = Backend::Postgres.admin_url(test) else {
        return;
    };
    let _rule = install(NoTenant::Error).await;
    rustango::testkit::reset_org_cache();
    let db = scratch_db::ScratchDb::create(&admin, "rustango_sat").await;
    let raw = rustango::sql::sqlx::PgPool::connect(db.url())
        .await
        .unwrap();
    let reg = Pool::from(raw.clone());
    let cfg = TenantPoolsConfig::default().with_schema_tenant_roles(false);
    let pools = TenantPools::new(raw.clone()).config(cfg);
    migrate_registry(&pools, db.url()).await;
    let (own, dw) = names('a');
    let mut o = org("ta", "schema", "postgres", None, Some(own.clone()));
    o.insert(&reg).await.unwrap();
    v1_run_places_and_reconciles(&pools, db.url(), &o, (&own, &dw), &reg, |s, t| {
        format!("\"{s}\".\"{t}\"")
    })
    .await;
    raw.close().await;
}

/// Engine v1 refuses a managed model on the shared name, and an FK into
/// it, for the whole fleet before anything is claimed or made.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_v1_run_refuses_a_managed_model_on_a_shared_name() {
    use rustango::testkit::matrix::Backend;
    let test = "a_v1_run_refuses_a_managed_model_on_a_shared_name";
    let Some(admin) = Backend::Postgres.admin_url(test) else {
        return;
    };
    let _rule = install(NoTenant::Error).await;
    rustango::testkit::reset_org_cache();
    let db = scratch_db::ScratchDb::create(&admin, "rustango_sat").await;
    let raw = rustango::sql::sqlx::PgPool::connect(db.url())
        .await
        .unwrap();
    let reg = Pool::from(raw.clone());
    let cfg = TenantPoolsConfig::default().with_schema_tenant_roles(false);
    let pools = TenantPools::new(raw.clone()).config(cfg);
    migrate_registry(&pools, db.url()).await;
    for t in ['a', 'b'] {
        let (own, _) = names(t);
        raw_execute_pool(&format!("CREATE SCHEMA \"{own}\""), vec![], &reg)
            .await
            .unwrap();
        let mut o = org(&format!("t{t}"), "schema", "postgres", None, Some(own));
        o.insert(&reg).await.unwrap();
    }
    let project = v1_shared_project();
    let err = rustango::tenancy::migrate_tenants(
        &pools,
        project.path(),
        rustango::tenancy::MigrateOptions::new().registry_url(db.url()),
    )
    .await
    .expect_err("a managed model on the shared name");
    let msg = err.to_string();
    assert!(msg.contains("shared name `lookup`"), "{msg}");
    let made: Vec<(String,)> = raw_query_pool(
        "SELECT nspname::text FROM pg_namespace WHERE nspname LIKE 'sat%' ORDER BY 1",
        vec![],
        &reg,
    )
    .await
    .unwrap();
    let made: Vec<String> = made.into_iter().map(|r| r.0).collect();
    assert_eq!(made, [names('a').0, names('b').0], "no schema was made");
    let tables: Vec<(String,)> = raw_query_pool(
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_name IN ('sat_lookup_rows', 'sat_refs')",
        vec![],
        &reg,
    )
    .await
    .unwrap();
    assert!(tables.is_empty(), "{tables:?}");
    for t in ["ta", "tb"] {
        assert!(claims(&reg, t).await.is_empty(), "{t} claimed names");
    }
    // `makemigrations` refuses the same models.
    let file = std::fs::read_to_string(project.path().join("0001_shared.json")).unwrap();
    let mig: serde_json::Value = serde_json::from_str(&file).unwrap();
    let snap: rustango::migrate::SchemaSnapshot =
        serde_json::from_value(mig["snapshot"].clone()).unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let err = rustango::migrate::make_migrations_from(fresh.path(), &snap, None)
        .expect_err("make wrote a managed model on the shared name");
    assert!(err.to_string().contains("shared name `lookup`"), "{err}");
    raw.close().await;
}

/// A bare connection to a Postgres database tenant sits on `public`: the
/// server's database names the tenant.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_bare_pg_connection_names_its_database_tenant() {
    use rustango::testkit::matrix::Backend;
    let test = "a_bare_pg_connection_names_its_database_tenant";
    let Some(admin) = Backend::Postgres.admin_url(test) else {
        return;
    };
    let _rule = install(NoTenant::Error).await;
    let (own, dw) = names('a');
    let db = scratch_db::ScratchDb::named(&admin, &own).await;
    let raw = rustango::sql::sqlx::PgPool::connect(db.url())
        .await
        .unwrap();
    let mut conn = raw.acquire().await.unwrap();
    assert_eq!(
        rustango::sql::tenant_schema_on("warehouse", &mut *conn)
            .await
            .expect("the database names the tenant"),
        dw
    );
    drop(conn);
    raw.close().await;
}

/// With tenant logins on, each tenant's login writes its own sibling and
/// is refused on the other tenant's.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_tenant_logins_reach_only_their_own_sibling() {
    use rustango::testkit::matrix::Backend;
    let test = "pg_tenant_logins_reach_only_their_own_sibling";
    let Some(admin) = Backend::Postgres.admin_url(test) else {
        return;
    };
    let _rule = install(NoTenant::Error).await;
    rustango::testkit::reset_org_cache();
    let db = scratch_db::ScratchDb::create(&admin, "rustango_sat").await;
    let raw = rustango::sql::sqlx::PgPool::connect(db.url())
        .await
        .unwrap();
    let reg = Pool::from(raw.clone());
    let pools = TenantPools::new(raw.clone())
        .config(TenantPoolsConfig::default().with_schema_tenant_roles(true))
        .login_secrets(rustango::tenancy::logins::LoginDeriver::new(
            rustango::auth::signed_cookie::SessionSecret::from_bytes(vec![9; 32]),
            None,
        ));
    migrate_registry(&pools, db.url()).await;
    let mut orgs = Vec::new();
    raw_execute_pool("CREATE SCHEMA sat_lookup", vec![], &reg)
        .await
        .unwrap();
    make_shared(&reg, "sat_lookup.sat_lookup_rows").await;
    for t in ['a', 'b'] {
        let (own, _) = names(t);
        raw_execute_pool(&format!("CREATE SCHEMA \"{own}\""), vec![], &reg)
            .await
            .unwrap();
        let mut o = org(&format!("t{t}"), "schema", "postgres", None, Some(own));
        o.insert(&reg).await.unwrap();
        orgs.push(o);
    }
    let project = v1_project();
    let report = rustango::tenancy::migrate_tenants(
        &pools,
        project.path(),
        rustango::tenancy::MigrateOptions::new().registry_url(db.url()),
    )
    .await
    .expect("v1 fleet run");
    assert!(report.all_ok(), "{:?}", report.tenants);
    for t in ['a', 'b'] {
        let sql = format!(
            "CREATE TABLE \"{}\".sat_marker (id BIGINT PRIMARY KEY)",
            names(t).0
        );
        raw_execute_pool(&sql, vec![], &reg).await.unwrap();
    }
    let registry_user: Vec<(String,)> = raw_query_pool("SELECT current_user::text", vec![], &reg)
        .await
        .unwrap();
    for (o, other) in [(&orgs[0], 'b'), (&orgs[1], 'a')] {
        let pool = pools.scoped_pool(o).await.unwrap();
        let user: Vec<(String,)> = raw_query_pool("SELECT current_user::text", vec![], &pool)
            .await
            .unwrap();
        assert_ne!(user, registry_user, "the query pool is the tenant's login");
        fact(&o.slug).insert(&pool).await.expect("own sibling");
        assert_eq!(
            labels(&Fact::objects().fetch(&pool).await.unwrap()),
            [o.slug.clone()]
        );
        let theirs = format!("SELECT label FROM \"{}\".sat_facts", names(other).1);
        let err = raw_query_pool::<(String,)>(&theirs, vec![], &pool)
            .await
            .expect_err("read the other tenant's sibling");
        assert!(err.to_string().contains("permission denied"), "{err}");
        // The other tenant's own schema is out of reach too.
        let own = format!("SELECT id FROM \"{}\".sat_marker", names(other).0);
        let err = raw_query_pool::<(i64,)>(&own, vec![], &pool)
            .await
            .expect_err("read the other tenant's own schema");
        assert!(err.to_string().contains("permission denied"), "{err}");
        // The shared name: the ORM refuses the write, and so does the login.
        shared_writes_are_refused(&pool).await;
        let err = raw_execute_pool(
            "INSERT INTO sat_lookup.sat_lookup_rows (id, label) VALUES (9, 'x')",
            vec![],
            &pool,
        )
        .await
        .expect_err("wrote the shared name");
        assert!(err.to_string().contains("permission denied"), "{err}");
    }
    raw.close().await;
}

// ------------------------------------------------------------------ MySQL

/// The strict resolver on a live Postgres: a schema tenant's pool, held and
/// bare connection take only its own names under the rule.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_strict_names_are_the_schema_tenants_own() {
    use rustango::testkit::matrix::Backend;
    let test = "pg_strict_names_are_the_schema_tenants_own";
    let Some(admin) = Backend::Postgres.admin_url(test) else {
        return;
    };
    let _rule = install(NoTenant::Logical).await;
    rustango::testkit::reset_org_cache();
    let db = scratch_db::ScratchDb::create(&admin, "rustango_sat").await;
    let raw = rustango::sql::sqlx::PgPool::connect(db.url())
        .await
        .unwrap();
    let reg = Pool::from(raw.clone());
    let cfg = TenantPoolsConfig::default().with_schema_tenant_roles(false);
    let pools = TenantPools::new(raw.clone()).config(cfg);
    migrate_registry(&pools, db.url()).await;
    let mut orgs = Vec::new();
    for t in ['a', 'b'] {
        let (own, dw) = names(t);
        for sql in [
            format!("CREATE SCHEMA \"{own}\""),
            format!("CREATE SCHEMA \"{dw}\""),
        ] {
            raw_execute_pool(&sql, vec![], &reg).await.unwrap();
        }
        let mut o = org(&format!("t{t}"), "schema", "postgres", None, Some(own));
        o.insert(&reg).await.unwrap();
        orgs.push(o);
    }
    let ((a, a_dw), (b, b_dw)) = (names('a'), names('b'));

    let pool_a = pools.scoped_pool(&orgs[0]).await.unwrap();
    assert_strict(&pool_a, &a, Some(&a_dw), &[&b, &b_dw, "public"]);
    assert_eq!(tenant_schema_strict_on(&a_dw, &pool_a).await.unwrap(), a_dw);
    let mut conn = pools.acquire(&orgs[1]).await.unwrap();
    assert_strict(&conn, &b, Some(&b_dw), &[&a, &a_dw]);
    assert_eq!(
        tenant_databases_on(&mut conn).await.unwrap(),
        [b.clone(), b_dw.clone()]
    );
    // A bare connection: the server says which schema it is on.
    assert_eq!(
        tenant_schema_strict_on("warehouse", &mut **conn)
            .await
            .unwrap(),
        b_dw
    );
    assert!(matches!(
        tenant_schema_strict_on(&a_dw, &mut **conn).await,
        Err(rustango::sql::ExecError::Sql(
            rustango::sql::SqlError::SchemaAlias(SchemaAliasError::NotOwn { .. })
        ))
    ));
    drop(conn);
    // The registry names no tenant, though `no_tenant = "logical"`.
    let registry = pools.registry_pool();
    assert_eq!(tenant_schema("warehouse", &registry).unwrap(), "warehouse");
    assert!(matches!(
        tenant_schema_strict("warehouse", &registry),
        Err(SchemaAliasError::Unsupported { .. })
    ));
    raw.close().await;
}

/// With no rule a tenant's own name comes from its pool's tag, in schema and
/// database mode; nothing else passes.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn pg_strict_names_without_a_rule_are_the_tag() {
    use rustango::testkit::matrix::Backend;
    let test = "pg_strict_names_without_a_rule_are_the_tag";
    let Some(admin) = Backend::Postgres.admin_url(test) else {
        return;
    };
    let _rule = no_rule().await;
    rustango::testkit::reset_org_cache();
    let db = scratch_db::ScratchDb::create(&admin, "rustango_sat").await;
    let raw = rustango::sql::sqlx::PgPool::connect(db.url())
        .await
        .unwrap();
    let reg = Pool::from(raw.clone());
    let cfg = TenantPoolsConfig::default().with_schema_tenant_roles(false);
    let pools = TenantPools::new(raw.clone()).config(cfg);
    migrate_registry(&pools, db.url()).await;
    let (a, _) = names('a');
    let (b, _) = names('b');
    raw_execute_pool(&format!("CREATE SCHEMA \"{a}\""), vec![], &reg)
        .await
        .unwrap();
    let mut schema_t = org("ta", "schema", "postgres", None, Some(a.clone()));
    schema_t.insert(&reg).await.unwrap();
    let tenant_db = scratch_db::ScratchDb::named(&admin, &b).await;
    let mut db_t = org(
        "tb",
        "database",
        "postgres",
        Some(tenant_db.url().to_owned()),
        None,
    );
    db_t.insert(&reg).await.unwrap();

    let pool_a = pools.scoped_pool(&schema_t).await.unwrap();
    assert_strict(&pool_a, &a, None, &[&b, "public"]);
    let conn_a = pools.acquire(&schema_t).await.unwrap();
    assert_strict(&conn_a, &a, None, &[&b]);
    drop(conn_a);
    let pool_b = pools.scoped_pool(&db_t).await.unwrap();
    assert_strict(&pool_b, &b, None, &[&a, db.name()]);
    assert_eq!(tenant_databases_on(&pool_b).await.unwrap(), [b.clone()]);
    // A bare connection with no rule names no tenant.
    let mut bare = raw.acquire().await.unwrap();
    assert!(matches!(
        tenant_schema_strict_on(&a, &mut *bare).await,
        Err(rustango::sql::ExecError::Sql(
            rustango::sql::SqlError::SchemaAlias(SchemaAliasError::Unsupported { .. })
        ))
    ));
    drop(bare);
    assert!(tenant_schema_strict("public", &pools.registry_pool()).is_err());
    raw.close().await;
}

/// The registry and the tenant databases of one MySQL test.
#[cfg(feature = "mysql")]
struct MyFleet {
    admin_url: String,
    admin: Pool,
    registry: scratch_db::ScratchDb,
    pools: TenantPools<rustango::sql::sqlx::MySql>,
    raw: rustango::sql::sqlx::MySqlPool,
    _dbs: Vec<scratch_db::ScratchDb>,
}

#[cfg(feature = "mysql")]
impl MyFleet {
    async fn new(test: &str) -> Option<Self> {
        use rustango::testkit::matrix::Backend;
        let admin_url = Backend::MySql.admin_url(test)?;
        rustango::testkit::reset_org_cache();
        let registry = scratch_db::ScratchDb::create(&admin_url, "rustango_sat").await;
        let raw = rustango::sql::sqlx::MySqlPool::connect(registry.url())
            .await
            .unwrap();
        let pools = TenantPools::new(raw.clone());
        migrate_registry(&pools, registry.url()).await;
        Some(Self {
            admin: Pool::connect(&admin_url).await.unwrap(),
            admin_url,
            registry,
            pools,
            raw,
            _dbs: Vec::new(),
        })
    }

    /// A database-mode tenant on database `own`, with `sibling` beside it.
    async fn tenant(&mut self, slug: &str, own: &str, sibling: Option<&str>) -> Org {
        self._dbs
            .push(scratch_db::ScratchDb::named(&self.admin_url, own).await);
        if let Some(dw) = sibling {
            self._dbs
                .push(scratch_db::ScratchDb::named(&self.admin_url, dw).await);
            let sql = format!(
                "CREATE TABLE `{dw}`.sat_facts (id BIGINT AUTO_INCREMENT PRIMARY KEY, \
                 label VARCHAR(50) NOT NULL, created DATETIME(6) NOT NULL)"
            );
            raw_execute_pool(&sql, vec![], &self.admin).await.unwrap();
        }
        let url = on_db(&self.admin_url, own);
        let mut o = org(slug, "database", "mysql", Some(url), None);
        o.insert(&self.pools.registry_pool()).await.unwrap();
        o
    }

    async fn two(&mut self) -> (Org, Org) {
        let (a, a_dw) = names('a');
        let (b, b_dw) = names('b');
        (
            self.tenant("ta", &a, Some(&a_dw)).await,
            self.tenant("tb", &b, Some(&b_dw)).await,
        )
    }
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_database_tenants_name_their_own_siblings() {
    use rustango::sql::with_schema_names;
    let _rule = install(NoTenant::Error).await;
    let Some(mut f) = MyFleet::new("mysql_database_tenants_name_their_own_siblings").await else {
        return;
    };
    let (ta, tb) = f.two().await;
    let (a_dw, b_dw) = (names('a').1, names('b').1);
    // One login for every tenant: only the ORM keeps the shared name read-only.
    f._dbs
        .push(scratch_db::ScratchDb::named(&f.admin_url, "sat_lookup").await);
    make_shared(&f.admin, "`sat_lookup`.sat_lookup_rows").await;
    shared_writes_are_refused(&f.pools.scoped_pool(&ta).await.unwrap()).await;

    for (o, dw, label) in [(&ta, &a_dw, "a1"), (&tb, &b_dw, "b1")] {
        let pool = f.pools.scoped_pool(o).await.unwrap();
        assert_eq!(tenant_schema("warehouse", &pool).unwrap(), *dw);
        fact(label).insert(&pool).await.unwrap();
    }
    assert_eq!(
        stored(&f.admin, &format!("`{a_dw}`.sat_facts")).await,
        ["a1"]
    );
    assert_eq!(
        stored(&f.admin, &format!("`{b_dw}`.sat_facts")).await,
        ["b1"]
    );

    // An upsert reads its `auto_now_add` back from the sibling it wrote,
    // on the pool and in a transaction, with no scope around it.
    let pool_a = f.pools.scoped_pool(&ta).await.unwrap();
    let mut up = fact("a-up");
    up.upsert(&pool_a)
        .await
        .expect("upsert read-back names the sibling");
    assert!(up.created.get().is_some());
    let mut pc = pool_a.acquire().await.unwrap();
    let mut tx = pc.begin().await.unwrap();
    let mut up_tx = fact("a-up-tx");
    up_tx
        .upsert_on(&mut tx)
        .await
        .expect("the transaction's read-back names the sibling");
    tx.commit().await.unwrap();
    drop(pc);
    assert_eq!(
        stored(&f.admin, &format!("`{a_dw}`.sat_facts")).await,
        ["a-up", "a-up-tx", "a1"]
    );

    // A held connection names itself.
    let mut conn = f.pools.acquire(&tb).await.unwrap();
    assert_eq!(tenant_schema("warehouse", &conn).unwrap(), b_dw);
    assert_eq!(
        labels(&Fact::objects().fetch_on(&mut conn).await.unwrap()),
        ["b1"]
    );
    drop(conn);

    // A's temp-table connection reads A's sibling inside B's scope.
    let b_names =
        rustango::sql::SchemaSource::schema_names(&f.pools.scoped_pool(&tb).await.unwrap());
    let conn_a = f.pools.acquire(&ta).await.unwrap();
    let mut temp = rustango::sql::TempConn::open(conn_a).await.unwrap();
    let rows = with_schema_names(b_names, async { Fact::objects().fetch_on(&mut temp).await })
        .await
        .unwrap();
    assert_eq!(labels(&rows), ["a-up", "a-up-tx", "a1"]);
    assert_eq!(tenant_schema("warehouse", &temp).unwrap(), a_dw);
    temp.finish().await.unwrap();

    // The DDL pool is the tenant's too.
    let ddl = f.pools.ddl_pool(&ta).await.unwrap();
    assert_eq!(tenant_schema("warehouse", &ddl).unwrap(), a_dw);
    assert!(tenant_schema("warehouse", &f.pools.registry_pool()).is_err());
    let _ = &f.registry;
    f.raw.close().await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_v1_mysql_run_claims_and_fills_its_sibling() {
    let _rule = install(NoTenant::Error).await;
    let Some(mut f) = MyFleet::new("a_v1_mysql_run_claims_and_fills_its_sibling").await else {
        return;
    };
    let (own, dw) = names('a');
    // The run creates it; the guard only drops it.
    f._dbs
        .push(scratch_db::ScratchDb::adopt(&f.admin_url, &dw).await);
    let o = f.tenant("ta", &own, None).await;
    let url = f.registry.url().to_owned();
    v1_run_places_and_reconciles(&f.pools, &url, &o, (&own, &dw), &f.admin, |s, t| {
        format!("`{s}`.`{t}`")
    })
    .await;
    f.raw.close().await;
}

/// With no rule a v1 tenant run refuses the placed model, and so does a
/// plain run under `no_tenant = "logical"`: each would share one database.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_v1_mysql_run_without_per_tenant_names_is_refused() {
    let norule = RULE_LOCK.lock().await;
    rustango::testkit::reset_schema_aliases();
    let Some(mut f) = MyFleet::new("a_v1_mysql_run_without_per_tenant_names_is_refused").await
    else {
        return;
    };
    let (own, _) = names('a');
    let o = f.tenant("ta", &own, None).await;
    let refused = |e: &str| {
        assert!(
            e.contains("`sat_facts` (schema `warehouse`)") && e.contains("managed = false"),
            "{e}"
        );
    };
    let project = v1_project();
    let url = f.registry.url().to_owned();
    let report = rustango::tenancy::migrate_tenants(
        &f.pools,
        project.path(),
        rustango::tenancy::MigrateOptions::new().registry_url(&url),
    )
    .await
    .expect("v1 fleet run");
    assert!(!report.all_ok());
    refused(&format!("{:?}", report.tenants));
    assert!(claims(&f.pools.registry_pool(), &o.slug).await.is_empty());
    drop(norule);

    let _rule = install(NoTenant::Logical).await;
    let plain = Pool::connect(&url).await.unwrap();
    let e = rustango::migrate::migrate_with_ledger(&plain, project.path(), "sat_plain")
        .await
        .expect_err("logical names make no literal database");
    refused(&e.to_string());
    plain.close().await;
    f.raw.close().await;
}

/// The strict resolver on live MySQL database tenants, with the rule and
/// without: only the tenant's own databases pass.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_strict_names_are_the_database_tenants_own() {
    let rule = install(NoTenant::Error).await;
    let Some(mut f) = MyFleet::new("mysql_strict_names_are_the_database_tenants_own").await else {
        return;
    };
    let (ta, tb) = f.two().await;
    let ((a, a_dw), (b, b_dw)) = (names('a'), names('b'));
    let registry_db = f.registry.name().to_owned();

    let pool_a = f.pools.scoped_pool(&ta).await.unwrap();
    assert_strict(
        &pool_a,
        &a,
        Some(&a_dw),
        &[&b, &b_dw, &registry_db, "mysql"],
    );
    let mut conn = f.pools.acquire(&tb).await.unwrap();
    assert_strict(&conn, &b, Some(&b_dw), &[&a, &a_dw]);
    assert_eq!(
        tenant_databases_on(&mut conn).await.unwrap(),
        [b.clone(), b_dw.clone()]
    );
    assert!(matches!(
        tenant_schema_strict_on(&a, &mut conn).await,
        Err(rustango::sql::ExecError::Sql(
            rustango::sql::SqlError::SchemaAlias(SchemaAliasError::NotOwn { .. })
        ))
    ));
    drop(conn);
    assert!(tenant_schema_strict(&registry_db, &f.pools.registry_pool()).is_err());
    drop(rule);

    // No rule: the pool's tag is the one own name.
    let _rule = no_rule().await;
    let pool_b = f.pools.scoped_pool(&tb).await.unwrap();
    assert_strict(&pool_b, &b, None, &[&a, &b_dw, &registry_db]);
    assert_eq!(tenant_schema_strict_on(&b, &pool_b).await.unwrap(), b);
    f.raw.close().await;
}

/// A tenant whose database the pattern does not match is refused, even
/// under `no_tenant = "logical"`: it never shares the logical database.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn an_off_pattern_mysql_tenant_is_refused() {
    let _rule = install(NoTenant::Logical).await;
    let Some(mut f) = MyFleet::new("an_off_pattern_mysql_tenant_is_refused").await else {
        return;
    };
    let legacy = format!("sat{}legacy", std::process::id());
    let o = f.tenant("legacy", &legacy, None).await;
    let pool = f.pools.scoped_pool(&o).await.unwrap();
    let err = tenant_schema("warehouse", &pool).expect_err("an off-pattern tenant got names");
    assert!(err.to_string().contains(&legacy), "{err}");
    assert!(Fact::objects().fetch(&pool).await.is_err());
    // The registry is not a tenant: `logical` applies to it.
    assert_eq!(
        tenant_schema("warehouse", &f.pools.registry_pool()).unwrap(),
        "warehouse"
    );
    f.raw.close().await;
}

/// A request names its dispatched tenant for bare connections once a tenant
/// extractor looked its pool up; another tenant's pool or connection in it
/// changes nothing. With no extractor a database tenant is refused.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_request_names_only_its_dispatched_tenant() {
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::Arc;
    use tower::ServiceExt as _;
    let _rule = install(NoTenant::Error).await;
    let Some(mut f) = MyFleet::new("a_request_names_only_its_dispatched_tenant").await else {
        return;
    };
    let (_ta, tb) = f.two().await;
    let builder = rustango::server::Builder::from_pool(
        f.raw.clone(),
        f.registry.url().to_owned(),
        "localhost",
    );
    let pools = builder.pools().clone();
    let other = Arc::new(tb);
    let route = axum::routing::get(move |_scope: rustango::tenancy::extractors::TenantScope| {
        let (pools, other) = (pools.clone(), other.clone());
        async move {
            // Another tenant first: its pool and connection.
            let pool_b = pools.scoped_pool(&other).await.unwrap();
            let conn_b = pools.acquire(&other).await.unwrap();
            let bare = tenant_schema("warehouse", &CurrentTask).unwrap_or_else(|e| e.to_string());
            format!(
                "{bare}|{}|{}",
                tenant_schema("warehouse", &pool_b).unwrap(),
                tenant_schema("warehouse", &conn_b).unwrap()
            )
        }
    });
    let unlooked = axum::routing::get(|| async {
        tenant_schema("warehouse", &CurrentTask).unwrap_or_else(|e| e.to_string())
    });
    let app = builder
        .api(
            axum::Router::new()
                .route("/names", route)
                .route("/unlooked", unlooked),
        )
        .into_router()
        .await
        .expect("assemble");
    let get = |path: &str| {
        let req = Request::builder()
            .uri(path)
            .header("host", "ta.localhost")
            .body(Body::empty())
            .unwrap();
        let app = app.clone();
        async move {
            let res = app.oneshot(req).await.unwrap();
            let body = axum::body::to_bytes(res.into_body(), 1 << 16)
                .await
                .unwrap();
            String::from_utf8_lossy(&body).into_owned()
        }
    };
    let (a_dw, b_dw) = (names('a').1, names('b').1);
    assert_eq!(
        get("/names").await,
        format!("{a_dw}|{b_dw}|{b_dw}"),
        "a bare connection in tenant a's request did not name tenant a"
    );
    let unlooked = get("/unlooked").await;
    assert!(
        unlooked.contains("not looked up"),
        "a database tenant was named with no pool lookup: {unlooked}"
    );
    f.raw.close().await;
}

// ------------------------------------------------------------------ SQLite

/// SQLite has no sibling databases: an aliased model is refused, never
/// read from a guessed file.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_tenants_refuse_aliased_models() {
    let _rule = install(NoTenant::Logical).await;
    rustango::testkit::reset_org_cache();
    let tmp = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let raw = rustango::sql::sqlx::SqlitePool::connect(&url)
        .await
        .unwrap();
    let pools = TenantPools::new(raw.clone());
    migrate_registry(&pools, &url).await;
    let (own, _) = names('a');
    let db = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join(format!("{own}.db")).display()
    );
    let mut o = org("ta", "database", "sqlite", Some(db), None);
    o.insert(&pools.registry_pool()).await.unwrap();
    let pool = pools.scoped_pool(&o).await.unwrap();
    let err = tenant_schema("warehouse", &pool).expect_err("SQLite named a sibling");
    assert!(err.to_string().contains("SQLite"), "{err}");
    let err = tenant_schema_strict(&own, &pool).expect_err("SQLite passed a strict name");
    assert!(err.to_string().contains("SQLite"), "{err}");
    let err = tenant_databases(&pool).expect_err("SQLite listed databases");
    assert!(err.to_string().contains("SQLite"), "{err}");
    raw.close().await;
}

/// With no rule SQLite is refused by the strict resolver too.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_strict_names_are_unsupported_without_a_rule() {
    let _rule = no_rule().await;
    let tmp = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("t.db").display());
    let raw = rustango::sql::sqlx::SqlitePool::connect(&url)
        .await
        .unwrap();
    let pool = Pool::from(raw.clone());
    for r in [
        tenant_schema_strict("t", &pool).map(|_| ()),
        tenant_databases(&pool).map(|_| ()),
    ] {
        assert!(
            matches!(&r, Err(SchemaAliasError::Unsupported { reason, .. }) if reason.contains("SQLite")),
            "{r:?}"
        );
    }
    let err = tenant_schema_strict_on("t", &pool)
        .await
        .expect_err("SQLite passed a strict name");
    assert!(err.to_string().contains("SQLite"), "{err}");
    raw.close().await;
}
