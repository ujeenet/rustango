//! `[tenancy.schema_aliases]` on a real MySQL server: two tenants whose
//! `warehouse` tables live in their own sibling databases.
//!
//! The tenant login may touch `app\_%` only. Covers create-tenant (with
//! a mid-migration failure, a repair and `--resume`), migrate across tenants
//! with one failing, CRUD through querysets and a ViewSet, a cross-database
//! join and FKs both ways, a job under tenant context, the raw helper,
//! rollback and its plan, a changed rule, and purge.
//!
//! Skips without `MYSQL_TEST_URL`, whose login must create databases and
//! logins: it is the registry's and looks at every database; the test makes
//! the tenant login `sal_tenant`.

#![cfg(all(feature = "mysql", feature = "tenancy"))]

use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rustango::core::tenant::Org;
use rustango::core::{Column as _, Model as _};
use rustango::migrate::{DataOp, Operation, SchemaSnapshot};
use rustango::sql::sqlx;
use rustango::sql::MySqlPool;
use rustango::sql::{Auto, FetcherPool as _, ForeignKey, Pool, UpdaterPool as _};
use rustango::tenancy::TenantPools;
use rustango::Model;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "sal_owners")]
pub struct Owner {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub name: String,
}

/// Managed, in the tenant's `warehouse` sibling; FK to the tenant's own table.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sal_facts", schema = "warehouse")]
pub struct Fact {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub label: String,
    pub amount: i64,
    pub owner: ForeignKey<Owner>,
}

/// In the tenant's own database; FK to the sibling.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sal_notes")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub body: String,
    pub fact: ForeignKey<Fact>,
    #[rustango(max_length = 20)]
    pub extra: Option<String>,
}

/// Added by the second migration, in the sibling, FK back to `Note`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sal_tags", schema = "warehouse")]
pub struct Tag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub name: String,
    pub note: ForeignKey<Note>,
}

/// Unmanaged: the test makes it in each sibling.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sal_kinds", schema = "warehouse", managed = false)]
pub struct Kind {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub name: String,
}

const T1: &str = "app_aaaaaaaaaaaa_web";
const T2: &str = "app_bbbbbbbbbbbb_web";
const D1: &str = "app_aaaaaaaaaaaa_dw";
const D2: &str = "app_bbbbbbbbbbbb_dw";

fn install(template: &str) {
    let rule = rustango::tenancy::SchemaAliasRule::new(
        r"^(?P<prefix>app_[0-9a-f]{12})_web$",
        rustango::tenancy::NoTenant::Error,
        [("warehouse", template)],
    )
    .expect("rule");
    // Set once per process; the test swaps rules to play a rule change.
    rustango::testkit::reset_schema_aliases();
    rustango::tenancy::install_schema_aliases(rule).expect("install");
}

struct Env {
    registry: String,
    tenant: String,
    root: MySqlPool,
}

/// The registry URL, the tenant login's URL with no database, and the admin URL.
fn env() -> Option<(String, String, String)> {
    let admin = rustango::testkit::matrix::Backend::MySql.admin_url("schema_aliases_on_mysql")?;
    let (base, rest) = admin
        .rsplit_once('/')
        .expect("MYSQL_TEST_URL names a database");
    let query = rest
        .split_once('?')
        .map(|(_, q)| format!("?{q}"))
        .unwrap_or_default();
    let host = base.rsplit_once('@').map_or(base, |(_, h)| h);
    let host = host.trim_start_matches("mysql://");
    Some((
        format!("{base}/alias_registry{query}"),
        format!("mysql://{TENANT_LOGIN}:{TENANT_PASSWORD}@{host}"),
        admin,
    ))
}

const TENANT_LOGIN: &str = "sal_tenant";
const TENANT_PASSWORD: &str = "sal_tenant_pw";

/// The tenant login: every `app_*` database, nothing else.
async fn tenant_login(env: &Env) {
    for sql in [
        format!("DROP USER IF EXISTS '{TENANT_LOGIN}'@'%'"),
        format!("CREATE USER '{TENANT_LOGIN}'@'%' IDENTIFIED BY '{TENANT_PASSWORD}'"),
        format!("GRANT ALL PRIVILEGES ON `app\\_%`.* TO '{TENANT_LOGIN}'@'%'"),
    ] {
        env.root_exec(&sql).await;
    }
}

impl Env {
    fn tenant_url(&self, db: &str) -> String {
        format!("{}/{db}", self.tenant.trim_end_matches('/'))
    }

    async fn databases(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT CAST(SCHEMA_NAME AS CHAR) FROM information_schema.SCHEMATA")
            .fetch_all(&self.root)
            .await
            .unwrap()
    }

    async fn tables(&self, db: &str) -> Vec<String> {
        let mut t: Vec<String> = sqlx::query_scalar(
            "SELECT CAST(TABLE_NAME AS CHAR) FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?",
        )
        .bind(db)
        .fetch_all(&self.root)
        .await
        .unwrap();
        t.sort();
        t
    }

    async fn count(&self, db: &str, table: &str) -> i64 {
        rustango::testkit::sql::query_scalar(format!("SELECT COUNT(*) FROM `{db}`.`{table}`"))
            .fetch_one(&self.root)
            .await
            .unwrap()
    }

    async fn columns(&self, db: &str, table: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT CAST(COLUMN_NAME AS CHAR) FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
        )
        .bind(db)
        .bind(table)
        .fetch_all(&self.root)
        .await
        .unwrap()
    }

    /// The sibling names the registry holds claimed for `slug`.
    async fn claims(&self, slug: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT CAST(physical AS CHAR) FROM alias_registry.rustango_tenant_siblings \
             WHERE org_slug = ? AND logical IS NOT NULL",
        )
        .bind(slug)
        .fetch_all(&self.root)
        .await
        .unwrap()
    }

    async fn root_exec(&self, sql: &str) {
        rustango::testkit::sql::query(sql)
            .execute(&self.root)
            .await
            .unwrap();
    }

    /// Drop `name`'s unfinished record in `db`, so it runs from the top.
    async fn clear_unfinished(&self, db: &str, name: &str) {
        self.root_exec(&format!(
            "DELETE FROM `{db}`.__rustango_migrations_unfinished WHERE name = '{name}'"
        ))
        .await;
    }
}

async fn reset(env: &Env) {
    // A failed run can leave FKs across databases: drop with checks off.
    let mut conn = env.root.acquire().await.unwrap();
    sqlx::query("SET FOREIGN_KEY_CHECKS = 0")
        .execute(&mut *conn)
        .await
        .unwrap();
    for db in env.databases().await {
        if db.starts_with("app_") {
            rustango::testkit::sql::query(format!("DROP DATABASE `{db}`"))
                .execute(&mut *conn)
                .await
                .unwrap();
        }
    }
    drop(conn);
    env.root_exec("DROP DATABASE IF EXISTS alias_registry")
        .await;
    env.root_exec("CREATE DATABASE alias_registry").await;
}

/// The models' snapshot as JSON, to drop or add columns per migration.
fn snapshot(models: &[&'static rustango::core::ModelSchema]) -> serde_json::Value {
    serde_json::to_value(SchemaSnapshot::from_models(models)).unwrap()
}

fn table_mut<'a>(snap: &'a mut serde_json::Value, name: &str) -> &'a mut serde_json::Value {
    snap["tables"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|t| t["name"] == name)
        .unwrap()
}

fn drop_field(snap: &mut serde_json::Value, table: &str, column: &str) {
    table_mut(snap, table)["fields"]
        .as_array_mut()
        .unwrap()
        .retain(|f| f["column"] != column);
}

fn add_field(snap: &mut serde_json::Value, table: &str, column: &str) {
    table_mut(snap, table)["fields"]
        .as_array_mut()
        .unwrap()
        .push(
            serde_json::json!({ "name": column, "column": column, "ty": "i64",
            "nullable": true, "primary_key": false }),
        );
}

fn make(dir: &Path, snap: &serde_json::Value, name: &str) -> rustango::migrate::Migration {
    let s: SchemaSnapshot = serde_json::from_value(snap.clone()).unwrap();
    rustango::migrate::make_migrations_from(dir, &s, Some(name))
        .unwrap()
        .expect("a migration")
}

/// Put a data op between the two `AddColumn`s of `mig`, and save it.
fn gate(dir: &Path, mig: &rustango::migrate::Migration, sql: &str) {
    let mut m = mig.clone();
    assert_eq!(m.forward.len(), 2, "{:?}", m.forward);
    // The sibling's column first, so the failure lands after it committed.
    m.forward
        .sort_by_key(|op| !format!("{op:?}").contains("sal_facts"));
    m.forward.insert(
        1,
        Operation::Data(
            serde_json::from_value::<DataOp>(serde_json::json!({
                "sql": sql, "reverse_sql": "SELECT 1"
            }))
            .unwrap(),
        ),
    );
    let path = dir.join(format!("{}.json", m.name));
    rustango::migrate::file::write(&path, &m).unwrap();
}

async fn run(
    pools: &TenantPools<sqlx::MySql>,
    env: &Env,
    dir: &Path,
    args: &[&str],
) -> Result<String, String> {
    let mut buf: Vec<u8> = Vec::new();
    let args = rustango::testkit::routed_args(args);
    rustango::tenancy::manage::run_with_writer(pools, &env.registry, dir, args, &mut buf)
        .await
        .map(|()| String::from_utf8_lossy(&buf).into_owned())
        .map_err(|e| format!("{e}\n{}", String::from_utf8_lossy(&buf)))
}

async fn org(pools: &TenantPools<sqlx::MySql>, slug: &str) -> Org {
    Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .fetch(&pools.registry_pool())
        .await
        .unwrap()
        .pop()
        .unwrap()
}

async fn tenant_pool(pools: &TenantPools<sqlx::MySql>, slug: &str) -> Pool {
    let o = org(pools, slug).await;
    pools.scoped_pool(&o).await.unwrap()
}

/// The whole flow is one deep future: run it on a thread with room.
#[test]
fn schema_aliases_on_mysql() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(flow());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn flow() {
    let Some((registry, tenant, root)) = env() else {
        return;
    };
    let env = Env {
        registry,
        tenant,
        root: MySqlPool::connect(&root).await.unwrap(),
    };
    reset(&env).await;
    // A shared server holds other suites' databases: only new ones count.
    let before = env.databases().await;
    tenant_login(&env).await;
    install("{prefix}_dw");

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let base = [Owner::SCHEMA, Fact::SCHEMA, Note::SCHEMA];
    let mut s1 = snapshot(&base);
    drop_field(&mut s1, "sal_notes", "extra");
    // 0001: a tenant table, a sibling table FK to it, and a tenant table FK to the sibling.
    make(dir, &s1, "initial");
    // 0002 mixes both databases: a column on the tenant side, a sibling table FK back.
    let s2 = snapshot(&[Owner::SCHEMA, Fact::SCHEMA, Note::SCHEMA, Tag::SCHEMA]);
    make(dir, &s2, "mixed");
    // 0003: sibling column, a data op that fails until `sal_gate` exists, tenant column.
    let mut s3 = s2.clone();
    add_field(&mut s3, "sal_facts", "late");
    add_field(&mut s3, "sal_notes", "late");
    let m3 = make(dir, &s3, "gated");
    gate(dir, &m3, "INSERT INTO sal_gate (n) VALUES (1)");

    let pools = TenantPools::<sqlx::MySql>::new(MySqlPool::connect(&env.registry).await.unwrap());
    run(&pools, &env, dir, &["migrate-registry"])
        .await
        .expect("migrate-registry");

    // The operator brings both tenant databases; the tenant login makes them.
    let tenant_root = MySqlPool::connect(&env.tenant_url("")).await;
    let admin = match tenant_root {
        Ok(p) => p,
        Err(_) => MySqlPool::connect(&format!("{}/{T1}", env.tenant))
            .await
            .unwrap(),
    };
    for db in [T1, T2] {
        rustango::testkit::sql::query(format!("CREATE DATABASE IF NOT EXISTS `{db}`"))
            .execute(&admin)
            .await
            .unwrap();
    }
    // Tenant 1 has the gate, tenant 2 not yet.
    rustango::testkit::sql::query(format!("CREATE TABLE `{T1}`.sal_gate (n INT)"))
        .execute(&admin)
        .await
        .unwrap();

    // --- create-tenant
    let out = run(
        &pools,
        &env,
        dir,
        &[
            "create-tenant",
            "t1",
            "--host-pattern",
            "t1.localhost",
            "--mode",
            "database",
            "--database-url",
            &env.tenant_url(T1),
        ],
    )
    .await
    .expect("create-tenant t1");
    eprintln!("{out}");
    assert!(
        env.databases().await.contains(&D1.to_owned()),
        "sibling made"
    );
    assert_eq!(env.tables(D1).await, ["sal_facts", "sal_tags"]);
    let t1_tables = env.tables(T1).await;
    assert!(t1_tables.contains(&"sal_notes".to_owned()));
    assert!(t1_tables.contains(&"sal_owners".to_owned()));
    assert!(!t1_tables.contains(&"sal_facts".to_owned()));
    // Claimed in the registry; the tenant keeps no record table of its own.
    assert!(!t1_tables.contains(&"rustango_schema_aliases".to_owned()));
    assert_eq!(env.claims("t1").await, [D1]);
    assert!(env
        .columns(D1, "sal_facts")
        .await
        .contains(&"late".to_owned()));

    // Tenant 2 fails mid-migration: the sibling column committed, the gate is missing.
    let err = run(
        &pools,
        &env,
        dir,
        &[
            "create-tenant",
            "t2",
            "--host-pattern",
            "t2.localhost",
            "--mode",
            "database",
            "--database-url",
            &env.tenant_url(T2),
        ],
    )
    .await
    .expect_err("t2 fails at the gate");
    eprintln!("t2 first try: {err}");
    assert!(err.contains("failed after committing"), "{err}");
    assert!(
        env.columns(D2, "sal_facts")
            .await
            .contains(&"late".to_owned()),
        "committed half"
    );
    assert!(!env
        .columns(T2, "sal_notes")
        .await
        .contains(&"late".to_owned()));
    // Repair: undo the committed column, clear the unfinished record and
    // add the gate, then resume from the top.
    env.root_exec(&format!("ALTER TABLE `{D2}`.sal_facts DROP COLUMN late"))
        .await;
    env.clear_unfinished(T2, "0003_gated").await;
    rustango::testkit::sql::query(format!("CREATE TABLE `{T2}`.sal_gate (n INT)"))
        .execute(&admin)
        .await
        .unwrap();
    let out = run(
        &pools,
        &env,
        dir,
        &[
            "create-tenant",
            "t2",
            "--host-pattern",
            "t2.localhost",
            "--mode",
            "database",
            "--database-url",
            &env.tenant_url(T2),
            "--resume",
        ],
    )
    .await
    .expect("resume t2");
    eprintln!("{out}");
    assert!(env
        .columns(T2, "sal_notes")
        .await
        .contains(&"late".to_owned()));
    assert_eq!(env.count(T2, "sal_gate").await, 1, "the data op ran once");
    assert_eq!(env.claims("t2").await, [D2]);

    // --- CRUD through querysets on each tenant's pool
    let p1 = tenant_pool(&pools, "t1").await;
    let p2 = tenant_pool(&pools, "t2").await;
    assert_eq!(rustango::sql::tenant_schema("warehouse", &p1).unwrap(), D1);
    assert_eq!(rustango::sql::tenant_schema("warehouse", &p2).unwrap(), D2);
    for (pool, who, n) in [(&p1, "one", 3_i64), (&p2, "two", 5)] {
        let mut o = Owner {
            id: Auto::default(),
            name: who.into(),
        };
        o.insert(pool).await.unwrap();
        let mut f = Fact {
            id: Auto::default(),
            label: format!("{who}-fact"),
            amount: n,
            owner: ForeignKey::new(*o.id.get().unwrap()),
        };
        f.insert(pool).await.unwrap();
        let mut note = Note {
            id: Auto::default(),
            body: format!("{who}-note"),
            fact: ForeignKey::new(*f.id.get().unwrap()),
            extra: None,
        };
        note.insert(pool).await.unwrap();
        let mut tag = Tag {
            id: Auto::default(),
            name: format!("{who}-tag"),
            note: ForeignKey::new(*note.id.get().unwrap()),
        };
        tag.insert(pool).await.unwrap();
        // Update and delete in the sibling.
        Fact::objects()
            .where_(Fact::id.eq(*f.id.get().unwrap()))
            .update()
            .set("amount", n * 10)
            .execute(pool)
            .await
            .unwrap();
        let mut extra = Fact {
            id: Auto::default(),
            label: "gone".into(),
            amount: 0,
            owner: ForeignKey::new(*o.id.get().unwrap()),
        };
        extra.insert(pool).await.unwrap();
        extra.delete(pool).await.unwrap();
        Fact::objects()
            .where_(Fact::label.eq("never"))
            .delete_on(pool)
            .await
            .unwrap();
        // A cross-database join.
        let notes = Note::objects()
            .select_related("fact")
            .fetch(pool)
            .await
            .unwrap();
        assert_eq!(notes.len(), 1);
        let fact = notes[0].fact.value().expect("joined fact");
        assert_eq!(fact.label, format!("{who}-fact"));
        assert_eq!(fact.amount, n * 10);
    }
    // Each tenant's rows are in its own databases only.
    assert_eq!(env.count(D1, "sal_facts").await, 1);
    assert_eq!(env.count(D2, "sal_facts").await, 1);
    let l1: String =
        rustango::testkit::sql::query_scalar(format!("SELECT label FROM `{D1}`.sal_facts"))
            .fetch_one(&env.root)
            .await
            .unwrap();
    let l2: String =
        rustango::testkit::sql::query_scalar(format!("SELECT label FROM `{D2}`.sal_facts"))
            .fetch_one(&env.root)
            .await
            .unwrap();
    assert_eq!((l1.as_str(), l2.as_str()), ("one-fact", "two-fact"));
    assert_eq!(env.count(D1, "sal_tags").await, 1);
    assert_eq!(env.count(D2, "sal_tags").await, 1);
    // The cross-database FK holds: a fact for a missing owner is refused.
    let bad = Fact {
        id: Auto::default(),
        label: "orphan".into(),
        amount: 1,
        owner: ForeignKey::new(999_999),
    };
    let err = bad
        .clone()
        .insert(&p1)
        .await
        .expect_err("FK to the tenant table");
    assert!(
        err.to_string().contains("foreign key constraint fails"),
        "not the FK refusal (1452): {err}"
    );

    // --- an unmanaged aliased model, made by hand in each sibling
    for d in [D1, D2] {
        env.root_exec(&format!(
            "CREATE TABLE `{d}`.sal_kinds (id BIGINT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(50))"
        ))
        .await;
    }
    let mut k = Kind {
        id: Auto::default(),
        name: "only-one".into(),
    };
    k.insert(&p1).await.unwrap();
    assert_eq!(env.count(D1, "sal_kinds").await, 1);
    assert_eq!(env.count(D2, "sal_kinds").await, 0);

    // --- a ViewSet on the tenant pool
    let app = rustango::api::viewset::ViewSet::for_model(
        Fact::SCHEMA,
        &["id", "label", "amount", "owner"],
    )
    .allow_anonymous()
    .router("/facts", p2.clone());
    let res = app
        .oneshot(
            Request::builder()
                .uri("/facts")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("two-fact") && !body.contains("one-fact"),
        "{body}"
    );

    // --- a job under tenant context, and the raw helper on a bare connection
    let t2 = org(&pools, "t2").await;
    let ctx = rustango::tenancy::sweep::with_tenant(&pools, &t2, |_pool| async {
        rustango::core::task_context::TaskContext::capture()
    })
    .await
    .unwrap();
    let pool_for_job = p2.clone();
    let (helper, raw_label) = tokio::spawn(ctx.install(async move {
        let helper =
            rustango::sql::tenant_schema("warehouse", &rustango::sql::CurrentTask).unwrap();
        // A pooled connection: names come from its database.
        let mut conn = pool_for_job.acquire().await.unwrap();
        let facts = Fact::objects().fetch_on(&mut conn).await.unwrap();
        let on = rustango::sql::tenant_schema_on("warehouse", &mut conn)
            .await
            .unwrap();
        assert_eq!(on, D2);
        (helper, facts[0].label.clone())
    }))
    .await
    .unwrap();
    assert_eq!(helper, D2);
    assert_eq!(raw_label, "two-fact");

    // --- rollback: the plan names physical databases; the sibling stays
    let plan = run(
        &pools,
        &env,
        dir,
        &["downgrade", "2", "--tenant", "t1", "--plan"],
    )
    .await
    .expect("downgrade plan");
    eprintln!("{plan}");
    assert!(plan.contains(&format!("warehouse = {D1}")), "{plan}");
    assert!(plan.contains(&format!("`{D1}`.`sal_tags`")), "{plan}");
    assert!(!plan.contains(D2), "{plan}");
    assert_eq!(
        env.tables(D1).await,
        ["sal_facts", "sal_kinds", "sal_tags"],
        "plan ran nothing"
    );
    let out = run(&pools, &env, dir, &["downgrade", "2", "--tenant", "t1"])
        .await
        .expect("downgrade t1");
    eprintln!("{out}");
    assert_eq!(
        env.tables(D1).await,
        ["sal_facts", "sal_kinds"],
        "tags dropped"
    );
    assert!(!env
        .columns(D1, "sal_facts")
        .await
        .contains(&"late".to_owned()));
    assert!(
        env.databases().await.contains(&D1.to_owned()),
        "a rollback keeps the sibling"
    );
    assert_eq!(
        env.tables(D2).await,
        ["sal_facts", "sal_kinds", "sal_tags"],
        "t2 untouched"
    );

    // --- migrate across tenants, one failing halfway
    let mut s4 = s3.clone();
    add_field(&mut s4, "sal_facts", "later");
    add_field(&mut s4, "sal_notes", "later");
    let m4 = make(dir, &s4, "gated_again");
    gate(dir, &m4, "INSERT INTO sal_gate2 (n) VALUES (1)");
    rustango::testkit::sql::query(format!("CREATE TABLE `{T2}`.sal_gate2 (n INT)"))
        .execute(&admin)
        .await
        .unwrap();
    let err = run(&pools, &env, dir, &["migrate"])
        .await
        .expect_err("t1 fails");
    eprintln!("migrate with t1 failing: {err}");
    assert!(err.contains(&format!("t1 [{T1}, {D1}]")), "{err}");
    assert!(
        env.columns(T2, "sal_notes")
            .await
            .contains(&"later".to_owned()),
        "t2 went on"
    );
    assert!(
        env.columns(D1, "sal_facts")
            .await
            .contains(&"later".to_owned()),
        "t1 half done"
    );
    assert!(
        env.columns(D1, "sal_facts")
            .await
            .contains(&"late".to_owned()),
        "t1 re-applied 0002, 0003"
    );
    // Repair t1 by hand: undo its committed column, clear the unfinished
    // record, add the gate, rerun.
    env.root_exec(&format!("ALTER TABLE `{D1}`.sal_facts DROP COLUMN later"))
        .await;
    env.clear_unfinished(T1, "0004_gated_again").await;
    rustango::testkit::sql::query(format!("CREATE TABLE `{T1}`.sal_gate2 (n INT)"))
        .execute(&admin)
        .await
        .unwrap();
    let out = run(&pools, &env, dir, &["migrate"])
        .await
        .expect("rerun finishes t1");
    eprintln!("{out}");
    assert!(env
        .columns(T1, "sal_notes")
        .await
        .contains(&"later".to_owned()));
    assert_eq!(env.count(T1, "sal_gate2").await, 1);
    assert_eq!(env.count(T2, "sal_gate2").await, 1);

    // --- the rule changes after tenants were migrated: refused, nothing made
    install("{prefix}_wh");
    let mut s5 = s4.clone();
    add_field(&mut s5, "sal_facts", "newest");
    make(dir, &s5, "after_rule_change");
    let err = run(&pools, &env, dir, &["migrate"])
        .await
        .expect_err("changed rule");
    eprintln!("changed rule: {err}");
    assert!(err.contains("was claimed as"), "{err}");
    assert!(
        !env.databases().await.iter().any(|d| d.ends_with("_wh")),
        "no new empty sibling"
    );
    install("{prefix}_dw");
    run(&pools, &env, dir, &["migrate"])
        .await
        .expect("migrate with the rule back");

    // --- purge tenant 2: its sibling goes, tenant 1's stays
    let d1_tables = env.tables(D1).await;
    let d1_facts = env.count(D1, "sal_facts").await;
    // The purge crosses an FK from t2's sibling into t2's own database.
    let cross: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.KEY_COLUMN_USAGE \
         WHERE TABLE_SCHEMA = ? AND REFERENCED_TABLE_SCHEMA = ?",
    )
    .bind(D2)
    .bind(T2)
    .fetch_one(&env.root)
    .await
    .unwrap();
    assert!(cross > 0, "an FK from {D2} into {T2}");
    let t1_tables = env.tables(T1).await;
    let mut t1_rows = Vec::new();
    for t in &t1_tables {
        t1_rows.push(env.count(T1, t).await);
    }
    let out = run(
        &pools,
        &env,
        dir,
        &["purge-tenant", "t2", "--confirm", "t2", "--purge-database"],
    )
    .await
    .expect("purge t2");
    eprintln!("{out}");
    let dbs = env.databases().await;
    assert!(!dbs.contains(&D2.to_owned()), "{dbs:?}");
    assert!(!dbs.contains(&T2.to_owned()), "{dbs:?}");
    assert!(dbs.contains(&D1.to_owned()), "{dbs:?}");
    assert_eq!(
        env.tables(D1).await,
        d1_tables,
        "t1's sibling kept its tables"
    );
    assert_eq!(env.count(D1, "sal_facts").await, d1_facts, "and its rows");
    assert!(dbs.contains(&T1.to_owned()), "{dbs:?}");
    assert_eq!(
        env.tables(T1).await,
        t1_tables,
        "t1's database kept its tables"
    );
    for (t, n) in t1_tables.iter().zip(&t1_rows) {
        assert_eq!(env.count(T1, t).await, *n, "t1's {t} kept its rows");
    }
    let registry_tables = env.tables("alias_registry").await;
    assert!(
        registry_tables.contains(&"rustango_orgs".to_owned())
            && registry_tables.contains(&"rustango_tenant_siblings".to_owned()),
        "{registry_tables:?}"
    );

    // Nothing was made outside `app_*` and the registry. Other suites make
    // databases meanwhile: only names this suite could make count.
    let ours = |d: &str| d.contains("warehouse") || d.contains("app_") || d.starts_with("alias");
    for d in env.databases().await {
        if ours(&d) && !before.contains(&d) {
            assert!(
                d.starts_with("app_") || d == "alias_registry",
                "unexpected database {d}"
            );
        }
    }
    for t in env.tables("alias_registry").await {
        assert!(
            !t.starts_with("sal_"),
            "an aliased table in the registry: {t}"
        );
    }
}
