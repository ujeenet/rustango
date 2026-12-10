//! Engine v2 on tables the rule places in a sibling, live on PG and MySQL:
//! a tenant database `deep_<hex>_web` with its sibling `deep_<hex>_dw`
//! (Postgres: a schema inside it). Apply, resume, roll back, move with FKs
//! both ways, and the name-clash refusal.

#![cfg(all(feature = "tenancy", any(feature = "postgres", feature = "mysql")))]

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::catalog::{read_table, table_exists};
use super::load::load_project;
use super::probe::drift;
use super::render::{Place, TableRef};
use super::run::{downgrade, migrate_loaded, Crash, Options, Report, RunError};
use super::Code;
use crate::migrate::places::Placement;
use crate::sql::schema_alias::{test_rule, NoTenant};
use crate::sql::server::SiblingName;
use crate::sql::{raw_execute_pool, Pool};
use crate::testkit::matrix::Backend;

/// The tenant database and its sibling, dropped on drop.
struct Tenant {
    pool: Pool,
    admin: String,
    own: String,
    dw: String,
    _rule: test_rule::Installed,
    root: tempfile::TempDir,
}

impl Tenant {
    async fn new(b: Backend, test: &str) -> Option<Self> {
        let admin = b.admin_url(test)?;
        // The rule lock serialises every test that installs the rule.
        let rule = test_rule::warehouse(NoTenant::Error).await;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let hex = format!("{:012x}", u64::from(std::process::id()) * 1000 + 600 + n);
        let (own, dw) = (format!("deep_{hex}_web"), format!("deep_{hex}_dw"));
        drop_dbs(&admin, &[&own, &dw]).await;
        let a = Pool::connect(&admin).await.unwrap();
        let sql = format!("CREATE DATABASE {}", a.dialect().quote_ident(&own));
        raw_execute_pool(&sql, Vec::new(), &a).await.unwrap();
        a.close().await;
        let (base, _) = admin.rsplit_once('/').unwrap();
        let pool = Pool::connect(&format!("{base}/{own}")).await.unwrap();
        crate::sql::tag_tenant_database(&pool);
        crate::migrate::places::create_sibling(&pool, &SiblingName::new(&dw).unwrap())
            .await
            .unwrap();
        Some(Self {
            pool,
            admin,
            own,
            dw,
            _rule: rule,
            root: tempfile::tempdir().unwrap(),
        })
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("migrations")
    }

    async fn placement(&self) -> Placement {
        Placement::for_run(&self.pool).await.unwrap()
    }

    async fn run(&self, opts: &Options) -> Result<Report, RunError> {
        let project = load_project(&self.dir()).unwrap();
        migrate_loaded(&self.pool, &self.placement().await, &project, opts).await
    }

    fn far(&self, table: &str) -> TableRef {
        TableRef {
            table: table.to_owned(),
            schema: Some(self.dw.clone()),
        }
    }

    /// Where `table` is: the sibling, the own database, or nowhere.
    async fn at(&self, table: &str) -> (bool, bool) {
        (
            table_exists(&self.pool, &self.far(table)).await.unwrap(),
            table_exists(&self.pool, &TableRef::own(table))
                .await
                .unwrap(),
        )
    }

    /// The catalog matches the files' state, placed tables in the sibling.
    async fn no_drift(&self) {
        let project = load_project(&self.dir()).unwrap();
        let states = super::load::replay(&project).unwrap().states;
        let state = &states[&super::state::Target::Tenant];
        let p = self.placement().await;
        let diff = drift(&self.pool, state, Place::Run(&p)).await.unwrap();
        assert!(diff.is_empty(), "{diff:?}");
    }

    async fn exec(&self, sql: &str) {
        raw_execute_pool(sql, Vec::new(), &self.pool).await.unwrap();
    }

    async fn close(self) {
        self.pool.close().await;
        drop_dbs(&self.admin, &[&self.own, &self.dw]).await;
    }
}

/// Drop `names`; MySQL on one connection with FK checks off, as an FK
/// may cross from either database to the other.
async fn drop_dbs(admin: &str, names: &[&str]) {
    let a = Pool::connect(admin).await.unwrap();
    #[cfg(feature = "mysql")]
    let a = match a {
        Pool::Mysql(p) => {
            p.close().await;
            let one = sqlx::mysql::MySqlPoolOptions::new()
                .max_connections(1)
                .connect(admin)
                .await
                .unwrap();
            let one = Pool::Mysql(one);
            raw_execute_pool("SET FOREIGN_KEY_CHECKS = 0", Vec::new(), &one)
                .await
                .unwrap();
            one
        }
        #[allow(unreachable_patterns)]
        other => other,
    };
    let d = a.dialect();
    let force = if d.kind() == crate::sql::DialectKind::Postgres {
        " WITH (FORCE)"
    } else {
        ""
    };
    for n in names {
        let sql = format!("DROP DATABASE IF EXISTS {}{force}", d.quote_ident(n));
        raw_execute_pool(&sql, Vec::new(), &a).await.unwrap();
    }
    a.close().await;
}

fn put(dir: &Path, id: &str, parents: &[&str], ops: Value) {
    let moves = ops
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["op"] == "move_table");
    let v = json!({"engine": 2, "format": if moves { 2 } else { 1 }, "id": id,
                   "app": "project", "parents": parents, "target": "tenant",
                   "operations": ops});
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{id}.json")), v.to_string()).unwrap();
}

fn id() -> Value {
    json!({"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false})
}

fn near() -> Value {
    json!({"op": "create_table", "v": 1, "table": {"name": "al_near", "scope": "tenant",
        "fields": [id()]}})
}

/// In the sibling, a child of `al_near`.
fn far() -> Value {
    json!({"op": "create_table", "v": 2, "table": {"name": "al_far", "scope": "tenant",
        "schema": "warehouse", "fields": [id(),
            {"column": "n", "ty": "i32", "nullable": true},
            {"column": "near_id", "ty": "i64", "nullable": true,
             "fk": {"to": "al_near", "on": "id", "name": "al_far_near_fk"}}]},
        "checks": [{"name": "al_far_n_pos", "expr": "n > 0"}],
        "indexes": [{"name": "al_far_n_idx", "columns": ["n"]},
                    {"name": "al_far_near_idx", "columns": ["near_id"]}]})
}

fn code(r: Result<Report, RunError>) -> Code {
    match r {
        Ok(rep) => panic!("expected a refusal, got {rep:?}"),
        Err(e) => e
            .code()
            .unwrap_or_else(|| panic!("not a coded refusal: {e}")),
    }
}

/// A plan names the places; a crash before the ADD COLUMN unit and a cut
/// after the ADD INDEX statement both resume in the sibling; rollback
/// drops them there.
async fn placed_tables_apply_resume_and_roll_back(b: Backend) {
    let Some(t) = Tenant::new(b, "placed_tables_apply_resume_and_roll_back").await else {
        return;
    };
    let dir = t.dir();
    put(&dir, "0001_far", &[], json!([near(), far()]));
    let plan = t
        .run(&Options {
            dry_run: true,
            ..Options::default()
        })
        .await
        .unwrap();
    assert_eq!(
        plan.planned.first().map(String::as_str),
        Some(format!("-- places: warehouse = {}", t.dw).as_str()),
        "{:?}",
        plan.planned
    );
    t.run(&Options::default()).await.unwrap();
    assert_eq!(t.at("al_far").await, (true, false));
    assert_eq!(t.at("al_near").await, (false, true));
    t.no_drift().await;

    put(
        &dir,
        "0002_m",
        &["0001_far"],
        json!([
            {"op": "add_column", "v": 1, "table": "al_far",
             "column": {"column": "m", "ty": "i32", "nullable": true}},
            {"op": "add_index", "v": 1, "table": "al_far", "name": "al_far_m_idx",
             "columns": ["m"], "unique": true}
        ]),
    );
    let crash = |c| Options {
        crash: Some(c),
        ..Options::default()
    };
    t.run(&crash(Crash::BeforeUnit(0)))
        .await
        .expect_err("crashed");
    // MySQL runs each statement on its own: the index unit's probe decides.
    if b == Backend::MySql {
        t.run(&crash(Crash::AfterStatement(1)))
            .await
            .expect_err("cut");
    }
    let rep = t.run(&Options::default()).await.unwrap();
    assert_eq!(rep.applied, ["0002_m"]);
    let live = read_table(&t.pool, &t.far("al_far"))
        .await
        .unwrap()
        .unwrap();
    let cols: Vec<&str> = live.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(cols, ["id", "n", "near_id", "m"]);
    assert!(live.indexes.iter().any(|i| i.name == "al_far_m_idx"));
    t.no_drift().await;

    // Its rollback puts the unique index back: the row probe reads the sibling.
    put(
        &dir,
        "0003_drop",
        &["0002_m"],
        json!([{"op": "drop_index", "v": 1, "table": "al_far", "name": "al_far_m_idx",
                "was": {"name": "al_far_m_idx", "columns": ["m"], "unique": true}}]),
    );
    t.run(&Options::default()).await.unwrap();
    let back = downgrade(&t.pool, &dir, 3, &Options::default())
        .await
        .unwrap();
    assert_eq!(back.rolled_back, ["0003_drop", "0002_m", "0001_far"]);
    assert_eq!(t.at("al_far").await, (false, false));
    assert_eq!(t.at("al_near").await, (false, false));
    t.close().await;
}

/// `move_table` both ways with FKs both ways: a sibling child of an own
/// parent and an own child of a sibling parent. A name the target holds
/// already refuses the move before any statement.
async fn a_move_keeps_fks_both_ways(b: Backend) {
    let Some(t) = Tenant::new(b, "a_move_keeps_fks_both_ways").await else {
        return;
    };
    let dir = t.dir();
    put(
        &dir,
        "0001_far",
        &[],
        json!([near(), far(),
            {"op": "add_column", "v": 1, "table": "al_near",
             "column": {"column": "far_id", "ty": "i64", "nullable": true}},
            {"op": "add_index", "v": 1, "table": "al_near", "name": "al_near_far_idx",
             "columns": ["far_id"]},
            {"op": "add_fk", "v": 1, "table": "al_near", "column": "far_id",
             "fk": {"to": "al_far", "on": "id", "name": "al_near_far_fk"}}]),
    );
    t.run(&Options::default()).await.unwrap();
    t.no_drift().await;

    // A live object in the own database holds one of `al_far`'s names.
    let pg = b == Backend::Postgres;
    if pg {
        t.exec("CREATE TABLE al_far_pkey (x int)").await;
    } else {
        t.exec("CREATE TABLE al_other (x int, CONSTRAINT al_far_n_pos CHECK (x > 0))")
            .await;
    }
    put(
        &dir,
        "0002_home",
        &["0001_far"],
        json!([{"op": "move_table", "v": 2, "table": "al_far", "from": "warehouse",
                "to": null}]),
    );
    assert_eq!(code(t.run(&Options::default()).await), Code::NameClash);
    assert_eq!(t.at("al_far").await, (true, false), "nothing moved");
    t.exec(if pg {
        "DROP TABLE al_far_pkey"
    } else {
        "DROP TABLE al_other"
    })
    .await;

    t.run(&Options::default()).await.unwrap();
    assert_eq!(t.at("al_far").await, (false, true));
    t.no_drift().await;
    put(
        &dir,
        "0003_away",
        &["0002_home"],
        json!([{"op": "move_table", "v": 2, "table": "al_near", "from": null,
                "to": "warehouse"}]),
    );
    t.run(&Options::default()).await.unwrap();
    assert_eq!(t.at("al_near").await, (true, false));
    t.no_drift().await;
    // Each FK still points across.
    let far = read_table(&t.pool, &TableRef::own("al_far"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(far.fks[0].ref_schema.as_deref(), Some(t.dw.as_str()));

    let back = downgrade(&t.pool, &dir, 2, &Options::default())
        .await
        .unwrap();
    assert_eq!(back.rolled_back, ["0003_away", "0002_home"]);
    assert_eq!(t.at("al_far").await, (true, false));
    assert_eq!(t.at("al_near").await, (false, true));
    t.close().await;
}

/// A probe that waits for a reverse data step reads its table where it is
/// by then: `al_near` moved away in 0003 is home again when 0002's NOT NULL
/// comes back.
async fn a_late_rollback_probe_reads_the_table_where_it_is(b: Backend) {
    let Some(t) = Tenant::new(b, "a_late_rollback_probe_reads_the_table_where_it_is").await else {
        return;
    };
    let dir = t.dir();
    put(
        &dir,
        "0001_near",
        &[],
        json!([{"op": "create_table", "v": 1, "table": {"name": "al_near", "scope": "tenant",
            "fields": [id(), {"column": "m", "ty": "i32", "nullable": false}]}}]),
    );
    put(
        &dir,
        "0002_relax",
        &["0001_near"],
        json!([
            {"op": "alter_column", "v": 1, "table": "al_near", "column": "m",
             "changes": {"nullable": {"from": false, "to": true}}},
            {"op": "data_sql", "v": 1, "id": "clear_m",
             "tables": {"read": ["al_near"], "write": ["al_near.m"]},
             "up": {"any": "UPDATE {{t:al_near}} SET {{c:m}} = NULL WHERE {{c:m}} = 0"},
             "down": {"any": "UPDATE {{t:al_near}} SET {{c:m}} = 0 WHERE {{c:m}} IS NULL"}}
        ]),
    );
    put(
        &dir,
        "0003_away",
        &["0002_relax"],
        json!([{"op": "move_table", "v": 2, "table": "al_near", "from": null,
                "to": "warehouse"}]),
    );
    t.run(&Options::default()).await.unwrap();
    assert_eq!(t.at("al_near").await, (true, false));
    let near = t.far("al_near").quoted(t.pool.dialect());
    t.exec(&format!("INSERT INTO {near} (id, m) VALUES (1, NULL)"))
        .await;
    let back = downgrade(&t.pool, &dir, 2, &Options::default())
        .await
        .unwrap();
    assert_eq!(back.rolled_back, ["0003_away", "0002_relax"]);
    assert_eq!(t.at("al_near").await, (false, true));
    let live = read_table(&t.pool, &TableRef::own("al_near"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        live.columns.iter().any(|c| c.name == "m" && !c.nullable),
        "{live:?}"
    );
    t.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_late_rollback_probe_reads_the_table_where_it_is_postgres() {
    a_late_rollback_probe_reads_the_table_where_it_is(Backend::Postgres).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_late_rollback_probe_reads_the_table_where_it_is_mysql() {
    a_late_rollback_probe_reads_the_table_where_it_is(Backend::MySql).await;
}

/// MySQL cannot `RENAME TABLE` a table with triggers into another
/// database: the move is refused before any statement.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_move_of_a_table_with_triggers_is_refused_mysql() {
    let Some(t) = Tenant::new(Backend::MySql, "a_move_of_a_table_with_triggers_is_refused").await
    else {
        return;
    };
    let dir = t.dir();
    put(&dir, "0001_near", &[], json!([near()]));
    t.run(&Options::default()).await.unwrap();
    // Not in the prepared protocol: a plain query.
    let my = t.pool.as_mysql().expect("a MySQL tenant");
    sqlx::raw_sql(
        "CREATE TRIGGER al_near_tg BEFORE INSERT ON al_near FOR EACH ROW SET NEW.id = NEW.id",
    )
    .execute(my)
    .await
    .unwrap();
    put(
        &dir,
        "0002_away",
        &["0001_near"],
        json!([{"op": "move_table", "v": 2, "table": "al_near", "from": null,
                "to": "warehouse"}]),
    );
    let r = t.run(&Options::default()).await;
    let msg = format!("{r:?}");
    assert_eq!(code(r), Code::NameClash);
    assert!(msg.contains("al_near_tg"), "{msg}");
    assert_eq!(t.at("al_near").await, (false, true), "nothing moved");
    t.close().await;
}

/// Postgres: a type in the sibling holding the table's name blocks its row
/// type, so the move is refused before any statement.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_type_named_like_the_table_refuses_the_move_postgres() {
    let Some(t) = Tenant::new(Backend::Postgres, "a_type_named_like_the_table_refuses").await
    else {
        return;
    };
    let dir = t.dir();
    put(&dir, "0001_near", &[], json!([near()]));
    t.run(&Options::default()).await.unwrap();
    let dw = t.pool.dialect().quote_ident(&t.dw);
    t.exec(&format!("CREATE TYPE {dw}.al_near AS ENUM ('x')"))
        .await;
    put(
        &dir,
        "0002_away",
        &["0001_near"],
        json!([{"op": "move_table", "v": 2, "table": "al_near", "from": null,
                "to": "warehouse"}]),
    );
    assert_eq!(code(t.run(&Options::default()).await), Code::NameClash);
    assert_eq!(t.at("al_near").await, (false, true), "nothing moved");
    t.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn placed_tables_apply_resume_and_roll_back_postgres() {
    placed_tables_apply_resume_and_roll_back(Backend::Postgres).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn placed_tables_apply_resume_and_roll_back_mysql() {
    placed_tables_apply_resume_and_roll_back(Backend::MySql).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_move_keeps_fks_both_ways_postgres() {
    a_move_keeps_fks_both_ways(Backend::Postgres).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_move_keeps_fks_both_ways_mysql() {
    a_move_keeps_fks_both_ways(Backend::MySql).await;
}
