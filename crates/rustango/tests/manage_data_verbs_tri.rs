//! `flush`, `dumpdata` and `loaddata` on every backend.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::{Model as _, ModelSchema};
use rustango::sql::{
    raw_execute_pool, Array, Auto, CounterPool as _, FetcherPool as _, ForeignKey, Pool,
};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli1912_row", app = "cli1912")]
pub struct Row {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli1911_parent", app = "cli1911")]
pub struct Parent {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli1911_child", app = "cli1911")]
pub struct Child {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub parent: ForeignKey<Parent, i64>,
    pub at: chrono::NaiveTime,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli1911_node", app = "cli1911")]
pub struct Node {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "cli1911_node", on = "id")]
    pub parent_id: Option<i64>,
}

/// Rows that point at each other through two nullable self links.
#[derive(Model, Debug, Clone)]
#[rustango(table = "mdv_ring", app = "mdv")]
pub struct Ring {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "mdv_ring", on = "id")]
    pub prev_id: Option<i64>,
    #[rustango(fk = "mdv_ring", on = "id")]
    pub next_id: Option<i64>,
}

/// Never created: dumpdata must refuse it before it reads a row.
#[derive(Model, Debug, Clone)]
#[rustango(table = "cli1911_tagged", app = "cli1911")]
pub struct Tagged {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub tags: Array<String>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2285_owned", app = "cli2285")]
pub struct Owned {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2285_legacy", app = "cli2285", managed = false)]
pub struct Legacy {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2285_view", app = "cli2285", view)]
pub struct OwnedView {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2315_target", app = "cli2315")]
pub struct Target {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

/// Unmanaged, and it references a table `flush` clears.
#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2315_ref", app = "cli2315", managed = false)]
pub struct TargetRef {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub target: ForeignKey<Target, i64>,
}

// Two parent/child pairs declared in opposite orders, so one pair has the
// parent first whatever order the registry yields; plus a self-FK tree.
#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2316_parent_a", app = "cli2316")]
pub struct ParentA {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2316_child_a", app = "cli2316")]
pub struct ChildA {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub parent: ForeignKey<ParentA, i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2316_child_b", app = "cli2316")]
pub struct ChildB {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub parent: ForeignKey<ParentB, i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2316_parent_b", app = "cli2316")]
pub struct ParentB {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2316_tree", app = "cli2316")]
pub struct Tree {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "cli2316_tree", on = "id")]
    pub parent_id: Option<i64>,
}

/// Managed, with rows, next to a target the flush cannot clear.
#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2316_bystander", app = "cli2315")]
pub struct Bystander {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "cli2317_post",
    app = "cli2317",
    m2m(
        name = "tags",
        to = "cli2317_tag",
        through = "cli2317_post_tags",
        src = "post_id",
        dst = "tag_id"
    )
)]
pub struct M2mPost {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2317_tag", app = "cli2317")]
pub struct M2mTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub n: i64,
}

/// Text pk on both ends, with no model for the junction.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "cli1393_shelf",
    app = "cli1393",
    m2m(
        name = "labels",
        to = "cli1393_label",
        through = "cli1393_shelf_labels",
        src = "shelf_code",
        dst = "label_code"
    )
)]
pub struct TextShelf {
    #[rustango(primary_key, max_length = 32)]
    pub code: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli1393_label", app = "cli1393")]
pub struct TextLabel {
    #[rustango(primary_key, max_length = 32)]
    pub code: String,
}

/// One column of a two-column key marked, as inspectdb writes it.
#[derive(Model, Debug, Clone)]
#[rustango(table = "cli1399_line", app = "cli1399")]
pub struct Line {
    #[rustango(primary_key)]
    pub order_id: i64,
    pub line_no: i64,
}

// Two tables that reference each other through nullable links.
#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2318_a", app = "cli2318")]
pub struct CycA {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "cli2318_b", on = "id")]
    pub b_id: Option<i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "cli2318_b", app = "cli2318")]
pub struct CycB {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "cli2318_a", on = "id")]
    pub a_id: Option<i64>,
}

// An owner link back from the parent: nullable one way, NOT NULL the other.
#[derive(Model, Debug, Clone)]
#[rustango(table = "mdv_cyc_org", app = "mdv")]
pub struct CycOrg {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "mdv_cyc_member", on = "id")]
    pub owner_id: Option<i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "mdv_cyc_member", app = "mdv")]
pub struct CycMember {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub org: ForeignKey<CycOrg, i64>,
}

// Linked both ways, but the fixture's right rows never point back.
#[derive(Model, Debug, Clone)]
#[rustango(table = "mdv_ck_left", app = "mdv")]
pub struct CkLeft {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "mdv_ck_right", on = "id")]
    pub right_id: Option<i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "mdv_ck_right", app = "mdv")]
pub struct CkRight {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "mdv_ck_left", on = "id")]
    pub left_id: Option<i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "mdv_counter", app = "mdv")]
pub struct Counter {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    #[rustango(default = "5")]
    pub hits: i64,
}

/// Floats and JSON `null` must come back exactly through a dump.
#[derive(Model, Debug, Clone)]
#[rustango(table = "mdv_measure", app = "mdv")]
pub struct Measure {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub score: f64,
    pub meta: serde_json::Value,
    pub extra: Option<serde_json::Value>,
}

/// The database computes `twice`; a load must leave it out.
#[derive(Model, Debug, Clone)]
#[rustango(table = "mdv_gen", app = "mdv")]
pub struct Gen {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub qty: i64,
    #[rustango(generated_as = "qty * 2")]
    pub twice: i64,
}

/// Declared text; the test makes the column an integer, as a hand edit would.
#[derive(Model, Debug, Clone)]
#[rustango(table = "mdv_drift", app = "mdv")]
pub struct Drift {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 32)]
    pub label: String,
}

/// A dump of a generated column loads back; the database recomputes it.
async fn loaddata_skips_generated_columns(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Gen>(pool).await;
    let mut g = Gen {
        id: Auto::default(),
        qty: 3,
        twice: 0,
    };
    g.insert(pool).await.expect("gen");
    let dumped = manage(pool, &["dumpdata", "--model", "mdv.Gen"])
        .await
        .expect("dumpdata");
    assert!(dumped.contains("\"twice\": 6"), "{dumped}");
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = dir.path().join("gen.json");
    std::fs::write(&fixture, &dumped).unwrap();
    rustango::testkit::matrix::fresh_table::<Gen>(pool).await;
    let out = manage(
        pool,
        &["loaddata", fixture.to_str().unwrap(), "--fail-fast"],
    )
    .await;
    assert!(out.is_ok(), "loaddata: {out:?}");
    let rows: Vec<(i64, i64)> = Gen::objects()
        .fetch(pool)
        .await
        .expect("fetch")
        .into_iter()
        .map(|g| (g.qty, g.twice))
        .collect();
    assert_eq!(rows, [(3, 6)]);
}

/// A cell dumpdata cannot decode fails the dump instead of turning into
/// `null`; the lenient reader the admin uses still shows the row.
async fn dumpdata_refuses_an_undecodable_cell(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, Drift::SCHEMA.table).await;
    for sql in [
        "CREATE TABLE mdv_drift (id BIGINT PRIMARY KEY, label BIGINT NOT NULL)",
        "INSERT INTO mdv_drift (id, label) VALUES (1, 7)",
    ] {
        raw_execute_pool(sql, vec![], pool).await.expect(sql);
    }
    let err = manage(pool, &["dumpdata", "--model", "mdv.Drift"])
        .await
        .expect_err("an integer in a text field dumped as null");
    assert!(err.contains("label"), "{err}");
    let fields: Vec<_> = Drift::SCHEMA.scalar_fields().collect();
    let rows = rustango::sql::select_rows_as_json(
        &rustango::core::SelectQuery::new(Drift::SCHEMA),
        &fields,
        pool,
    )
    .await
    .expect("the lenient read");
    rustango::testkit::matrix::drop_table(pool, Drift::SCHEMA.table).await;
    assert_eq!(rows, [serde_json::json!({"id": 1, "label": null})]);
}

/// NaN and infinity have no JSON form: dumpdata refuses them, not `null`.
async fn dumpdata_refuses_a_non_finite_float(pool: &Pool) {
    // MySQL stores neither.
    let score = match pool.dialect().kind() {
        rustango::sql::DialectKind::Postgres => f64::NAN,
        rustango::sql::DialectKind::Sqlite => f64::INFINITY,
        rustango::sql::DialectKind::Mysql => return,
        _ => unreachable!("unhandled variant"),
    };
    rustango::testkit::matrix::fresh_table::<Measure>(pool).await;
    let mut m = Measure {
        id: Auto::default(),
        score,
        meta: serde_json::json!(1),
        extra: None,
    };
    m.insert(pool).await.expect("measure");
    let err = manage(pool, &["dumpdata", "--model", "mdv.Measure"])
        .await
        .expect_err("a non-finite float dumped as null");
    assert!(
        err.contains("score") && err.contains("no JSON form"),
        "{err}"
    );
}

/// `dumpdata -o` never writes through a link planted at its old temp
/// name, and the dump is owner-only.
async fn dumpdata_output_ignores_a_planted_link(pool: &Pool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut root = Node {
            id: Auto::default(),
            parent_id: None,
        };
        root.insert(pool).await.expect("root");
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("nodes.json");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "KEEP").unwrap();
        let planted = dir
            .path()
            .join(format!(".nodes.json.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        let res = manage(
            pool,
            &[
                "dumpdata",
                "--model",
                "cli1911.Node",
                "-o",
                out.to_str().unwrap(),
            ],
        )
        .await;
        assert!(res.is_ok(), "dumpdata: {res:?}");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "KEEP");
        let meta = std::fs::symlink_metadata(&out).unwrap();
        assert!(meta.is_file(), "the output is a link");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(std::fs::read_to_string(&out)
            .unwrap()
            .contains("cli1911.Node"));
    }
    #[cfg(not(unix))]
    let _ = pool;
}

/// A fixture key that is absent takes the column default, pk included.
async fn loaddata_leaves_missing_keys_to_the_column_default(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Counter>(pool).await;
    let fixture = serde_json::json!([
        {"model": "mdv.Counter", "fields": {"name": "a"}},
        {"model": "mdv.Counter", "pk": 9, "fields": {"name": "b", "hits": 1}},
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("partial.json");
    std::fs::write(&path, fixture.to_string()).unwrap();
    let out = manage(pool, &["loaddata", path.to_str().unwrap(), "--fail-fast"]).await;
    assert!(out.is_ok(), "loaddata: {out:?}");
    let mut rows: Vec<(String, i64)> = Counter::objects()
        .fetch(pool)
        .await
        .expect("fetch")
        .into_iter()
        .map(|c| (c.name, c.hits))
        .collect();
    rows.sort();
    assert_eq!(rows, [("a".to_owned(), 5), ("b".to_owned(), 1)]);
}

async fn fresh_parent_child(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, Child::SCHEMA.table).await;
    rustango::testkit::matrix::fresh_table::<Parent>(pool).await;
    rustango::testkit::matrix::fresh_table::<Child>(pool).await;
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Row>(pool).await;
    rustango::testkit::matrix::fresh_table::<Node>(pool).await;
    rustango::testkit::matrix::fresh_table::<Ring>(pool).await;
    fresh_parent_child(pool).await;
}

/// `--fail-fast` stops on a bad row but still moves the id sequence past
/// the rows it already wrote, so the next insert does not collide.
async fn fail_fast_still_resets_sequences(pool: &Pool) {
    let fixture = serde_json::json!([
        {"model": "cli1911.Parent", "pk": 1, "fields": {"name": "a"}},
        {"model": "nope.Unknown", "pk": 1, "fields": {}},
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bad.json");
    std::fs::write(&path, fixture.to_string()).unwrap();
    let res = manage(pool, &["loaddata", path.to_str().unwrap(), "--fail-fast"]).await;
    assert!(res.is_err(), "the unknown model must fail: {res:?}");
    let mut next = Parent {
        id: Auto::default(),
        name: "next".into(),
    };
    next.insert(pool)
        .await
        .expect("an insert after a --fail-fast load reused a loaded id");
}

/// A self-FK child listed before its parent still loads (tree tables).
async fn self_fk_child_before_parent_loads(pool: &Pool) {
    let mut root = Node {
        id: Auto::default(),
        parent_id: None,
    };
    root.insert(pool).await.expect("root");
    let mut leaf = Node {
        id: Auto::default(),
        parent_id: Some(root.id.get().copied().expect("pk")),
    };
    leaf.insert(pool).await.expect("leaf");

    let dumped = manage(
        pool,
        &["dumpdata", "--model", "cli1911.Node", "--indent", "0"],
    )
    .await
    .expect("dumpdata");
    let before: serde_json::Value = serde_json::from_str(dumped.trim()).unwrap();
    let mut rows = before.as_array().expect("array").clone();
    rows.sort_by_key(|e| e["fields"]["parent_id"].is_null());
    assert!(
        !rows[0]["fields"]["parent_id"].is_null(),
        "child first: {rows:?}"
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = dir.path().join("nodes.json");
    std::fs::write(&fixture, serde_json::to_string(&rows).unwrap()).unwrap();

    rustango::testkit::matrix::fresh_table::<Node>(pool).await;
    let out = manage(pool, &["loaddata", fixture.to_str().unwrap()]).await;
    assert!(out.is_ok(), "loaddata: {out:?}");
    let n: Vec<Node> = Node::objects().fetch(pool).await.expect("fetch");
    assert_eq!(n.len(), 2);
}

/// Rows linked both ways through nullable self links (prev/next) reload: the
/// links go in as NULL and are set once every row is in.
async fn loaddata_breaks_a_self_link_ring(pool: &Pool) {
    let rows = serde_json::json!([
        {"model": "mdv.Ring", "pk": 1, "fields": {"prev_id": 3, "next_id": 2}},
        {"model": "mdv.Ring", "pk": 2, "fields": {"prev_id": 1, "next_id": 3}},
        {"model": "mdv.Ring", "pk": 3, "fields": {"prev_id": 2, "next_id": 1}},
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let out = manage(pool, &["loaddata", &write_fixture(&dir, &rows)]).await;
    assert!(out.is_ok(), "loaddata: {out:?}");
    let mut got: Vec<(i64, Option<i64>, Option<i64>)> = Ring::objects()
        .fetch(pool)
        .await
        .expect("rows")
        .into_iter()
        .map(|r| (r.id.get().copied().unwrap(), r.prev_id, r.next_id))
        .collect();
    got.sort_unstable();
    assert_eq!(
        got,
        [
            (1, Some(3), Some(2)),
            (2, Some(1), Some(3)),
            (3, Some(2), Some(1))
        ]
    );
}

/// `dumpdata --output` writes UTF-8; a copy PowerShell 5.1's `>` would make
/// (UTF-16 LE with a BOM) and one with a UTF-8 BOM both load back.
async fn a_utf16_or_bom_fixture_loads(pool: &Pool) {
    let mut root = Node {
        id: Auto::default(),
        parent_id: None,
    };
    root.insert(pool).await.expect("root");
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("nodes.json");
    manage(
        pool,
        &[
            "dumpdata",
            "--model",
            "cli1911.Node",
            "--output",
            out.to_str().unwrap(),
        ],
    )
    .await
    .expect("dumpdata");
    let text = std::fs::read_to_string(&out).expect("UTF-8 output");
    let mut utf16 = vec![0xFF, 0xFE];
    utf16.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend(text.bytes());
    for (name, bytes) in [("utf16.json", utf16), ("bom.json", bom)] {
        let file = dir.path().join(name);
        std::fs::write(&file, bytes).unwrap();
        rustango::testkit::matrix::fresh_table::<Node>(pool).await;
        let res = manage(pool, &["loaddata", file.to_str().unwrap()]).await;
        assert!(res.is_ok(), "{name}: {res:?}");
        let n: Vec<Node> = Node::objects().fetch(pool).await.expect("fetch");
        assert_eq!(n.len(), 1, "{name}");
    }
}

/// A dump that fails part-way leaves an existing `--output` file as it was.
async fn a_failed_dump_keeps_the_old_output(pool: &Pool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("nodes.json");
    std::fs::write(&out, "OLD").unwrap();
    let table = <Node as rustango::core::Model>::SCHEMA.table;
    rustango::sql::raw_execute_pool(&format!("DROP TABLE {table}"), Vec::new(), pool)
        .await
        .expect("drop the table");
    let res = manage(
        pool,
        &[
            "dumpdata",
            "--model",
            "cli1911.Node",
            "-o",
            out.to_str().unwrap(),
        ],
    )
    .await;
    rustango::testkit::matrix::fresh_table::<Node>(pool).await;
    assert!(res.is_err(), "the select fails: {res:?}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "OLD");
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "no temp file left"
    );
}

async fn manage(pool: &Pool, args: &[&str]) -> Result<String, String> {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut buf: Vec<u8> = Vec::new();
    rustango::manage::migrate::run_with_writer(
        pool,
        dir.path(),
        args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        &mut buf,
    )
    .await
    .map(|()| String::from_utf8_lossy(&buf).into_owned())
    .map_err(|e| e.to_string())
}

async fn insert(pool: &Pool, name: &str) {
    let mut r = Row {
        id: Auto::default(),
        name: name.into(),
    };
    r.insert(pool).await.expect("insert");
}

/// `flush --yes` clears the table; it once sent `DELETE FROM "t"` to MySQL.
async fn flush_yes_clears_the_table(pool: &Pool) {
    insert(pool, "a").await;
    insert(pool, "b").await;
    manage(pool, &["flush", "--yes", "--model", "cli1912.Row"])
        .await
        .expect("flush --yes");
    let left: Vec<Row> = Row::objects().fetch(pool).await.expect("fetch");
    assert!(left.is_empty(), "flush left {} row(s)", left.len());
}

/// One misspelt name among good ones clears nothing.
async fn flush_refuses_a_name_it_does_not_know(pool: &Pool) {
    insert(pool, "kept").await;
    for (flag, name) in [("--model", "cli1912.Rwo"), ("--app", "cli1921")] {
        let err = manage(
            pool,
            &["flush", "--yes", "--model", "cli1912.Row", flag, name],
        )
        .await
        .expect_err(flag);
        assert!(err.contains(name), "{err}");
    }
    let left: Vec<Row> = Row::objects().fetch(pool).await.expect("fetch");
    assert_eq!(left.len(), 1);
}

/// `flush` leaves unmanaged tables and views alone.
async fn flush_skips_unmanaged_tables_and_views(pool: &Pool) {
    let _ = raw_execute_pool("DROP VIEW IF EXISTS cli2285_view", vec![], pool).await;
    rustango::testkit::matrix::fresh_table::<Owned>(pool).await;
    rustango::testkit::matrix::fresh_table::<Legacy>(pool).await;
    raw_execute_pool(
        "CREATE VIEW cli2285_view AS SELECT id, name FROM cli2285_owned",
        vec![],
        pool,
    )
    .await
    .expect("create view");
    for name in ["a", "b"] {
        let mut o = Owned {
            id: Auto::default(),
            name: name.into(),
        };
        o.insert(pool).await.expect("owned");
        let mut l = Legacy {
            id: Auto::default(),
            name: name.into(),
        };
        l.insert(pool).await.expect("legacy");
    }

    let out = manage(pool, &["flush", "--yes", "--app", "cli2285"]).await;
    let owned: Vec<Owned> = Owned::objects().fetch(pool).await.expect("owned");
    let legacy: Vec<Legacy> = Legacy::objects().fetch(pool).await.expect("legacy");
    raw_execute_pool("DROP VIEW cli2285_view", vec![], pool)
        .await
        .expect("drop view");
    let out = out.expect("flush --app cli2285");
    assert!(out.contains("cleared 1 table(s)"), "{out}");
    assert!(
        owned.is_empty(),
        "the managed table kept {} row(s)",
        owned.len()
    );
    assert_eq!(legacy.len(), 2, "flush wiped the unmanaged table");
}

/// An unmanaged table referencing a flushed one makes flush fail, not empty it.
async fn flush_refuses_when_an_unmanaged_table_references_a_target(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, TargetRef::SCHEMA.table).await;
    rustango::testkit::matrix::fresh_table::<Target>(pool).await;
    rustango::testkit::matrix::fresh_table::<TargetRef>(pool).await;
    let mut t = Target {
        id: Auto::default(),
        name: "t".into(),
    };
    t.insert(pool).await.expect("target");
    let mut r = TargetRef {
        id: Auto::default(),
        target: ForeignKey::new(t.id.get().copied().expect("pk")),
    };
    r.insert(pool).await.expect("ref");
    rustango::testkit::matrix::fresh_table::<Bystander>(pool).await;
    let mut b = Bystander {
        id: Auto::default(),
        n: 1,
    };
    b.insert(pool).await.expect("bystander");

    let out = manage(pool, &["flush", "--yes", "--app", "cli2315"]).await;
    let refs: Vec<TargetRef> = TargetRef::objects().fetch(pool).await.expect("refs");
    let targets: Vec<Target> = Target::objects().fetch(pool).await.expect("targets");
    let bystanders: Vec<Bystander> = Bystander::objects().fetch(pool).await.expect("bystander");
    rustango::testkit::matrix::drop_table(pool, TargetRef::SCHEMA.table).await;
    assert_eq!(bystanders.len(), 1, "a failed flush must clear nothing");
    assert_eq!(refs.len(), 1, "flush emptied the unmanaged table");
    assert_eq!(
        targets.len(),
        1,
        "the refused flush still cleared the target"
    );
    let err = out.expect_err("flush must fail");
    // SQLite reports a deferred FK failure at COMMIT, with no table name.
    if pool.dialect().kind() != rustango::sql::DialectKind::Sqlite {
        assert!(
            err.contains("cli2315_ref"),
            "name the blocking table: {err}"
        );
    }
}

/// Parents with children and a self-FK tree all clear, children first.
async fn flush_clears_children_before_parents(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, ChildA::SCHEMA.table).await;
    drop_table(pool, ChildB::SCHEMA.table).await;
    fresh_table::<ParentA>(pool).await;
    fresh_table::<ParentB>(pool).await;
    fresh_table::<ChildA>(pool).await;
    fresh_table::<ChildB>(pool).await;
    fresh_table::<Tree>(pool).await;
    let mut pa = ParentA {
        id: Auto::default(),
        n: 1,
    };
    pa.insert(pool).await.expect("parent a");
    let mut pb = ParentB {
        id: Auto::default(),
        n: 1,
    };
    pb.insert(pool).await.expect("parent b");
    let mut ca = ChildA {
        id: Auto::default(),
        parent: ForeignKey::new(pa.id.get().copied().expect("pk")),
    };
    ca.insert(pool).await.expect("child a");
    let mut cb = ChildB {
        id: Auto::default(),
        parent: ForeignKey::new(pb.id.get().copied().expect("pk")),
    };
    cb.insert(pool).await.expect("child b");
    // root <- mid <- leaf: the DELETE meets the root first.
    let mut parent_id = None;
    for _ in 0..3 {
        let mut n = Tree {
            id: Auto::default(),
            parent_id,
        };
        n.insert(pool).await.expect("tree");
        parent_id = n.id.get().copied();
    }

    let out = manage(pool, &["flush", "--yes", "--app", "cli2316"]).await;
    let left = [
        ParentA::objects().count(pool).await.expect("a"),
        ParentB::objects().count(pool).await.expect("b"),
        ChildA::objects().count(pool).await.expect("ca"),
        ChildB::objects().count(pool).await.expect("cb"),
        Tree::objects().count(pool).await.expect("tree"),
    ];
    out.expect("flush --app cli2316");
    assert_eq!(left, [0; 5], "rows left behind");
}

/// Two tables linked both ways through nullable FKs still flush.
async fn flush_breaks_a_nullable_cycle(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    // Clear old links first: they block a DROP of either table on MySQL/PG.
    if let Ok(rows) = CycA::objects().fetch(pool).await {
        for mut a in rows {
            a.b_id = None;
            let _ = a.save(pool).await;
        }
    }
    // PG and MySQL drop the pair together; SQLite takes one table at a time.
    let q = |t| pool.dialect().quote_ident(t);
    let both = format!(
        "DROP TABLE IF EXISTS {}, {}",
        q(CycA::SCHEMA.table),
        q(CycB::SCHEMA.table)
    );
    let _ = raw_execute_pool(&both, vec![], pool).await;
    for t in [CycA::SCHEMA.table, CycB::SCHEMA.table] {
        drop_table(pool, t).await;
    }
    rustango::testkit::create_tables(pool, &[CycA::SCHEMA, CycB::SCHEMA])
        .await
        .expect("cycle tables");
    let mut a = CycA {
        id: Auto::default(),
        b_id: None,
    };
    a.insert(pool).await.expect("a");
    let mut b = CycB {
        id: Auto::default(),
        a_id: a.id.get().copied(),
    };
    b.insert(pool).await.expect("b");
    a.b_id = b.id.get().copied();
    a.save(pool).await.expect("close the cycle");

    let out = manage(pool, &["flush", "--yes", "--app", "cli2318"]).await;
    let left = [
        CycA::objects().count(pool).await.expect("a"),
        CycB::objects().count(pool).await.expect("b"),
    ];
    out.expect("flush --app cli2318");
    assert_eq!(left, [0, 0], "rows left behind");
}

/// Drop two tables that reference each other, then create them empty.
async fn fresh_pair(pool: &Pool, a: &'static ModelSchema, b: &'static ModelSchema) {
    use rustango::testkit::matrix::drop_table;
    // PG and MySQL drop the pair together; SQLite takes one table at a time.
    // MariaDB refuses a pair that references each other unless FK checks are off.
    let q = |t| pool.dialect().quote_ident(t);
    let maria = if pool.dialect().kind() == rustango::sql::DialectKind::Mysql {
        "/*M! SET STATEMENT foreign_key_checks=0 FOR */ "
    } else {
        ""
    };
    let both = format!("{maria}DROP TABLE IF EXISTS {}, {}", q(a.table), q(b.table));
    let _ = raw_execute_pool(&both, vec![], pool).await;
    drop_table(pool, b.table).await;
    drop_table(pool, a.table).await;
    rustango::testkit::create_tables(pool, &[a, b])
        .await
        .expect("cycle tables");
}

async fn fresh_cycle(pool: &Pool) {
    if let Ok(rows) = CycOrg::objects().fetch(pool).await {
        for mut o in rows {
            o.owner_id = None;
            let _ = o.save(pool).await;
        }
    }
    fresh_pair(pool, CycOrg::SCHEMA, CycMember::SCHEMA).await;
}

/// `(org id, owner id)` per org, sorted.
async fn org_owners(pool: &Pool) -> Vec<(i64, Option<i64>)> {
    let mut orgs: Vec<(i64, Option<i64>)> = CycOrg::objects()
        .fetch(pool)
        .await
        .expect("orgs")
        .into_iter()
        .map(|o| (o.id.get().copied().unwrap(), o.owner_id))
        .collect();
    orgs.sort_unstable();
    orgs
}

fn write_fixture(dir: &tempfile::TempDir, rows: &serde_json::Value) -> String {
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, rows.to_string()).unwrap();
    path.to_str().unwrap().to_owned()
}

/// Tables that reference each other reload when one link is nullable.
async fn loaddata_breaks_a_nullable_cycle(pool: &Pool) {
    fresh_cycle(pool).await;
    let mut owners = Vec::new();
    for _ in 0..2 {
        let mut org = CycOrg {
            id: Auto::default(),
            owner_id: None,
        };
        org.insert(pool).await.expect("org");
        let org_id = org.id.get().copied().expect("org pk");
        let mut member = CycMember {
            id: Auto::default(),
            org: ForeignKey::new(org_id),
        };
        member.insert(pool).await.expect("member");
        org.owner_id = member.id.get().copied();
        org.save(pool).await.expect("close the cycle");
        owners.push((org_id, org.owner_id));
    }

    let dumped = manage(
        pool,
        &[
            "dumpdata",
            "--model",
            "mdv.CycMember",
            "--model",
            "mdv.CycOrg",
            "--indent",
            "0",
        ],
    )
    .await
    .expect("dumpdata");
    let mut rows: Vec<serde_json::Value> = serde_json::from_str(dumped.trim()).unwrap();
    // Members first: neither order loads without breaking the cycle.
    rows.sort_by_key(|e| e["model"] != "mdv.CycMember");
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = write_fixture(&dir, &serde_json::json!(rows));

    let flush = [
        "flush",
        "--yes",
        "--model",
        "mdv.CycOrg",
        "--model",
        "mdv.CycMember",
    ];
    manage(pool, &flush).await.expect("flush");
    let out = manage(pool, &["loaddata", &fixture]).await;
    assert!(out.is_ok(), "loaddata: {out:?}");
    assert_eq!(org_owners(pool).await, owners, "owner links restored");
    assert_eq!(CycMember::objects().count(pool).await.expect("members"), 2);
}

/// Load two cycle orgs whose `pk` is `pk`, after an org already in, so
/// their ids (2, 3) differ from their fixture positions.
async fn load_pk_less_orgs(pool: &Pool, pk: Option<serde_json::Value>) {
    fresh_cycle(pool).await;
    let mut first = CycOrg {
        id: Auto::default(),
        owner_id: None,
    };
    first.insert(pool).await.expect("org already in");
    let org = |owner: i64| {
        let mut row = serde_json::json!({"model": "mdv.CycOrg", "fields": {"owner_id": owner}});
        if let Some(pk) = &pk {
            row["pk"] = pk.clone();
        }
        row
    };
    let rows = serde_json::json!([
        {"model": "mdv.CycMember", "pk": 1, "fields": {"org": 2}},
        {"model": "mdv.CycMember", "pk": 2, "fields": {"org": 3}},
        org(2),
        org(1),
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let out = manage(pool, &["loaddata", &write_fixture(&dir, &rows)]).await;
    assert!(out.is_ok(), "loaddata: {out:?}");
    assert_eq!(
        org_owners(pool).await,
        [(1, None), (2, Some(2)), (3, Some(1))]
    );
}

/// A cycle row without a `pk` is relinked through the pk the insert returned.
async fn loaddata_relinks_cycle_rows_without_a_pk(pool: &Pool) {
    load_pk_less_orgs(pool, None).await;
}

/// `"pk": null` is no pk: it went in as NULL and its relink matched no row.
async fn loaddata_relinks_cycle_rows_with_a_null_pk(pool: &Pool) {
    load_pk_less_orgs(pool, Some(serde_json::Value::Null)).await;
}

/// `--fail-fast` still sets the links of the rows that went in.
async fn loaddata_fail_fast_relinks_the_rows_in(pool: &Pool) {
    fresh_cycle(pool).await;
    let rows = serde_json::json!([
        {"model": "mdv.CycOrg", "pk": 1, "fields": {"owner_id": 1}},
        {"model": "mdv.CycMember", "pk": 1, "fields": {"org": 1}},
        {"model": "mdv.CycMember", "pk": 2, "fields": {"org": 99}},
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_fixture(&dir, &rows);
    let out = manage(pool, &["loaddata", &path, "--fail-fast"]).await;
    assert!(out.is_err(), "the bad member must fail: {out:?}");
    assert_eq!(org_owners(pool).await, [(1, Some(1))], "link left unset");
}

/// A fixture that loads in order keeps its links inline: a rule that the
/// link is set on insert (a CHECK, a trigger) must not see a NULL.
async fn loaddata_keeps_an_orderable_fixture_inline(pool: &Pool) {
    fresh_pair(pool, CkLeft::SCHEMA, CkRight::SCHEMA).await;
    let table = pool.dialect().quote_ident(CkLeft::SCHEMA.table);
    let col = pool.dialect().quote_ident("right_id");
    let rule = match pool.dialect().kind() {
        rustango::sql::DialectKind::Sqlite => format!(
            "CREATE TRIGGER mdv_ck_left_set BEFORE INSERT ON {table} \
             WHEN NEW.{col} IS NULL BEGIN SELECT RAISE(ABORT, 'right_id required'); END"
        ),
        rustango::sql::DialectKind::Postgres | rustango::sql::DialectKind::Mysql => {
            format!("ALTER TABLE {table} ADD CONSTRAINT mdv_ck_left_set CHECK ({col} IS NOT NULL)")
        }
        _ => unreachable!("unhandled variant"),
    };
    raw_execute_pool(&rule, vec![], pool).await.expect("rule");
    let rows = serde_json::json!([
        {"model": "mdv.CkLeft", "pk": 1, "fields": {"right_id": 1}},
        {"model": "mdv.CkRight", "pk": 1, "fields": {"left_id": null}},
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let out = manage(pool, &["loaddata", &write_fixture(&dir, &rows)]).await;
    assert!(out.is_ok(), "loaddata: {out:?}");
    let left: Vec<CkLeft> = CkLeft::objects().fetch(pool).await.expect("left");
    assert_eq!(left[0].right_id, Some(1));
}

/// Empty post and tag tables, joined by the junction migrations build.
async fn fresh_m2m(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, "cli2317_post_tags").await;
    fresh_table::<M2mPost>(pool).await;
    fresh_table::<M2mTag>(pool).await;
    // The junction as migrations build it, FKs included.
    rustango::testkit::create_junctions(pool, &[M2mPost::SCHEMA, M2mTag::SCHEMA])
        .await
        .expect("junction ddl");
}

/// An auto-created M2M junction with rows does not block the flush; it clears too.
async fn flush_clears_auto_m2m_junctions(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    fresh_m2m(pool).await;
    let mut post = M2mPost {
        id: Auto::default(),
        n: 1,
    };
    post.insert(pool).await.expect("post");
    let mut tag = M2mTag {
        id: Auto::default(),
        n: 1,
    };
    tag.insert(pool).await.expect("tag");
    let tag_id = tag.id.get().copied().expect("pk");
    post.tags_m2m().add(tag_id, pool).await.expect("link");

    let out = manage(pool, &["flush", "--yes", "--app", "cli2317"]).await;
    let links = post.tags_m2m().all::<i64>(pool).await.expect("links");
    let left = [
        M2mPost::objects().count(pool).await.expect("posts"),
        M2mTag::objects().count(pool).await.expect("tags"),
    ];
    drop_table(pool, "cli2317_post_tags").await;
    let out = out.expect("flush --app cli2317");
    assert!(out.contains("cleared 3 table(s)"), "{out}");
    assert_eq!((left, links.len()), ([0, 0], 0), "rows left behind");
}

/// dumpdata → loaddata keeps auto-created M2M links.
async fn dump_and_load_keeps_m2m_links(pool: &Pool) {
    fresh_m2m(pool).await;
    let mut post = M2mPost {
        id: Auto::default(),
        n: 1,
    };
    post.insert(pool).await.expect("post");
    let mut want = Vec::new();
    for n in [1, 2] {
        let mut tag = M2mTag {
            id: Auto::default(),
            n,
        };
        tag.insert(pool).await.expect("tag");
        let id = tag.id.get().copied().expect("pk");
        post.tags_m2m().add(id, pool).await.expect("link");
        want.push(id);
    }
    let dumped = manage(
        pool,
        &[
            "dumpdata",
            "--model",
            "cli2317.M2mPost",
            "--model",
            "cli2317.M2mTag",
            "--indent",
            "0",
        ],
    )
    .await
    .expect("dumpdata");
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = dir.path().join("m2m.json");
    std::fs::write(&fixture, dumped.trim()).unwrap();

    fresh_m2m(pool).await;
    let out = manage(pool, &["loaddata", fixture.to_str().unwrap()]).await;
    let mut links = post.tags_m2m().all::<i64>(pool).await.expect("links");
    rustango::testkit::matrix::drop_table(pool, "cli2317_post_tags").await;
    out.expect("loaddata");
    links.sort_unstable();
    assert_eq!(links, want, "the reload lost the M2M links: {dumped}");
}

/// Empty shelf and label tables and the text-keyed junction migrations build.
async fn fresh_text_m2m(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, "cli1393_shelf_labels").await;
    fresh_table::<TextShelf>(pool).await;
    fresh_table::<TextLabel>(pool).await;
    rustango::testkit::create_junctions(pool, &[TextShelf::SCHEMA, TextLabel::SCHEMA])
        .await
        .expect("junction ddl");
}

/// dumpdata reads rows and their links a page at a time.
async fn dumpdata_pages_rows_and_links(pool: &Pool) {
    fresh_m2m(pool).await;
    let mut tag = M2mTag {
        id: Auto::default(),
        n: 1,
    };
    tag.insert(pool).await.expect("tag");
    let tag_id = tag.id.get().copied().expect("pk");
    // Scans come back out of pk order unless sorted: PG in heap (insert)
    // order, MySQL through the covering index on `n`.
    raw_execute_pool(
        "CREATE INDEX cli2317_post_n ON cli2317_post (n)",
        vec![],
        pool,
    )
    .await
    .expect("index");
    // One past the 500-row page: two pages.
    for id in (1..=501).rev() {
        let mut post = M2mPost {
            id: Auto::from(id),
            n: 1000 - id,
        };
        post.insert(pool).await.expect("post");
        post.tags_m2m().add(tag_id, pool).await.expect("link");
    }
    let args = ["dumpdata", "--model", "cli2317.M2mPost", "--indent", "0"];
    // Per page: one select of posts, one of their links.
    let dumped = rustango::testkit::assertions::assert_num_queries(4, manage(pool, &args)).await;
    rustango::testkit::matrix::drop_table(pool, "cli2317_post_tags").await;
    let dumped = dumped.expect("dumpdata");
    let rows: serde_json::Value = serde_json::from_str(dumped.trim()).expect("json");
    let rows = rows.as_array().expect("array");
    let pks: Vec<i64> = rows.iter().filter_map(|r| r["pk"].as_i64()).collect();
    assert_eq!(
        pks,
        (1..=501).collect::<Vec<_>>(),
        "rows skipped or repeated"
    );
    assert!(
        rows.iter()
            .all(|r| r["fields"]["tags"] == serde_json::json!([tag_id])),
        "a row lost its link"
    );
}

/// A marked pk that is only part of the key does not page: `pk > last`
/// would drop the rows tied on it.
async fn dumpdata_keeps_rows_tied_on_a_partial_pk(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    drop_table(pool, Line::SCHEMA.table).await;
    raw_execute_pool(
        "CREATE TABLE cli1399_line (order_id BIGINT NOT NULL, line_no BIGINT NOT NULL, \
         PRIMARY KEY (order_id, line_no))",
        vec![],
        pool,
    )
    .await
    .expect("table");
    for line_no in 0..501 {
        let l = Line {
            order_id: 7,
            line_no,
        };
        l.insert(pool).await.expect("line");
    }
    let out = manage(
        pool,
        &["dumpdata", "--model", "cli1399.Line", "--indent", "0"],
    )
    .await;
    drop_table(pool, Line::SCHEMA.table).await;
    let rows: serde_json::Value = serde_json::from_str(out.expect("dumpdata").trim()).unwrap();
    assert_eq!(rows.as_array().expect("array").len(), 501, "rows dropped");
}

/// Text pks keep their M2M links through dumpdata → loaddata.
async fn dump_and_load_keeps_text_pk_m2m_links(pool: &Pool) {
    fresh_text_m2m(pool).await;
    let fixture = serde_json::json!([
        {"model": "cli1393.TextLabel", "pk": "a", "fields": {}},
        {"model": "cli1393.TextLabel", "pk": "b", "fields": {}},
        {"model": "cli1393.TextShelf", "pk": "s1", "fields": {"labels": ["b", "a"]}},
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("text_m2m.json");
    std::fs::write(&path, fixture.to_string()).unwrap();
    let loaded = manage(pool, &["loaddata", path.to_str().unwrap()]).await;
    let dumped = manage(
        pool,
        &["dumpdata", "--model", "cli1393.TextShelf", "--indent", "0"],
    )
    .await;
    rustango::testkit::matrix::drop_table(pool, "cli1393_shelf_labels").await;
    loaded.expect("loaddata");
    let dumped = dumped.expect("dumpdata");
    let rows: serde_json::Value = serde_json::from_str(dumped.trim()).expect("json");
    assert_eq!(
        rows[0]["fields"]["labels"],
        serde_json::json!(["a", "b"]),
        "the round trip lost the M2M links: {dumped}"
    );
}

/// One bad link skips only its own row's links.
async fn a_bad_m2m_link_skips_only_its_row(pool: &Pool) {
    fresh_text_m2m(pool).await;
    let fixture = serde_json::json!([
        {"model": "cli1393.TextLabel", "pk": "a", "fields": {}},
        {"model": "cli1393.TextShelf", "pk": "s1", "fields": {"labels": ["a"]}},
        {"model": "cli1393.TextShelf", "pk": "s2", "fields": {"labels": [{"not": "a pk"}]}},
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bad_link.json");
    std::fs::write(&path, fixture.to_string()).unwrap();
    let loaded = manage(pool, &["loaddata", path.to_str().unwrap()]).await;
    let dumped = manage(
        pool,
        &["dumpdata", "--model", "cli1393.TextShelf", "--indent", "0"],
    )
    .await;
    rustango::testkit::matrix::drop_table(pool, "cli1393_shelf_labels").await;
    assert!(loaded.is_err(), "a skipped link fails the load: {loaded:?}");
    let dumped = dumped.expect("dumpdata");
    let rows: serde_json::Value = serde_json::from_str(dumped.trim()).expect("json");
    let s1 = rows
        .as_array()
        .and_then(|r| r.iter().find(|r| r["pk"] == "s1"))
        .unwrap_or_else(|| panic!("s1 loaded: {dumped}"));
    assert_eq!(s1["fields"]["labels"], serde_json::json!(["a"]), "{dumped}");
}

async fn dump(pool: &Pool) -> serde_json::Value {
    let out = manage(
        pool,
        &[
            "dumpdata",
            "--model",
            "cli1911.Parent",
            "--model",
            "cli1911.Child",
            "--indent",
            "0",
        ],
    )
    .await
    .expect("dumpdata");
    serde_json::from_str(out.trim()).expect("dumpdata JSON")
}

/// dump → fresh tables → load (children first) → dump gives the same
/// rows, and the next plain insert does not reuse a loaded id.
async fn dump_and_load_round_trip(pool: &Pool) {
    let mut p = Parent {
        id: Auto::default(),
        name: "p".into(),
    };
    p.insert(pool).await.expect("parent");
    let mut c = Child {
        id: Auto::default(),
        parent: ForeignKey::new(p.id.get().copied().expect("pk")),
        at: chrono::NaiveTime::from_hms_milli_opt(12, 34, 56, 789).unwrap(),
        n: 7,
    };
    c.insert(pool).await.expect("child");

    let before = dump(pool).await;
    let mut reversed = before.as_array().expect("array").clone();
    reversed.sort_by_key(|e| e["model"] != "cli1911.Child");
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = dir.path().join("fixture.json");
    std::fs::write(&fixture, serde_json::to_string(&reversed).unwrap()).unwrap();

    fresh_parent_child(pool).await;
    let out = manage(pool, &["loaddata", fixture.to_str().unwrap()]).await;
    assert!(out.is_ok(), "loaddata: {out:?}");
    assert_eq!(dump(pool).await, before, "the reload changed the rows");

    let mut next = Parent {
        id: Auto::default(),
        name: "after".into(),
    };
    next.insert(pool)
        .await
        .expect("an insert after loaddata reused a loaded id");
}

type MeasureRow = (i64, u64, serde_json::Value, Option<serde_json::Value>);

async fn measures(pool: &Pool) -> Vec<MeasureRow> {
    let mut rows: Vec<MeasureRow> = Measure::objects()
        .fetch(pool)
        .await
        .expect("fetch")
        .into_iter()
        .map(|m| (*m.id.get().expect("pk"), m.score.to_bits(), m.meta, m.extra))
        .collect();
    rows.sort_by_key(|r| r.0);
    rows
}

/// dump -> flush -> load gives back every f64 bit and keeps JSON `null`
/// apart from SQL NULL; an old dump's `null` still loads.
async fn dump_and_load_keeps_floats_and_json_null(pool: &Pool) {
    use serde_json::json;
    rustango::testkit::matrix::fresh_table::<Measure>(pool).await;
    let seed = [
        (123_456_789.123_456_79, json!(null), Some(json!(null))),
        (0.1 + 0.2, json!({"$json": 1}), None),
        (-1.0e-300, json!([1, null]), Some(json!({"$json": null}))),
        (2.0_f64.powi(60) + 1.0e3, json!("s"), Some(json!(7))),
    ];
    for (score, meta, extra) in seed {
        let mut m = Measure {
            id: Auto::default(),
            score,
            meta,
            extra,
        };
        m.insert(pool).await.expect("measure");
    }
    let before = measures(pool).await;
    assert_eq!(before[0].2, json!(null), "seed stored SQL NULL");
    assert_eq!(before[0].3, Some(json!(null)), "seed stored SQL NULL");

    let dumped = manage(pool, &["dumpdata", "--model", "mdv.Measure"])
        .await
        .expect("dumpdata");
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = dir.path().join("measure.json");
    std::fs::write(&fixture, &dumped).unwrap();
    manage(pool, &["flush", "--yes", "--model", "mdv.Measure"])
        .await
        .expect("flush");
    let out = manage(
        pool,
        &["loaddata", fixture.to_str().unwrap(), "--fail-fast"],
    )
    .await;
    assert!(out.is_ok(), "loaddata: {out:?}\n{dumped}");
    assert_eq!(
        measures(pool).await,
        before,
        "the reload changed the rows\n{dumped}"
    );

    // A dump from before JSON null was tagged: plain `null` everywhere.
    rustango::testkit::matrix::fresh_table::<Measure>(pool).await;
    let old = json!([{"model": "mdv.Measure", "pk": 1,
        "fields": {"score": 1.5, "meta": null, "extra": null}}]);
    std::fs::write(&fixture, old.to_string()).unwrap();
    let out = manage(
        pool,
        &["loaddata", fixture.to_str().unwrap(), "--fail-fast"],
    )
    .await;
    assert!(out.is_ok(), "old dump: {out:?}");
    let rows = measures(pool).await;
    assert_eq!((&rows[0].2, &rows[0].3), (&json!(null), &None));
}

/// A column dumpdata would write as `null` is refused, not silently lost.
async fn dumpdata_refuses_columns_it_cannot_read(pool: &Pool) {
    let err = manage(pool, &["dumpdata", "--model", "cli1911.Tagged"])
        .await
        .expect_err("an Array column dumped as null");
    assert!(err.contains("tags") && err.contains("cannot"), "{err}");
    let out = manage(
        pool,
        &[
            "dumpdata",
            "--model",
            "cli1911.Tagged",
            "--exclude",
            "cli1911.Tagged",
        ],
    )
    .await
    .expect("--exclude leaves it out");
    assert_eq!(out.trim(), "[]");
}

/// A misspelt `--model` / `--exclude` fails rather than dumping `[]`.
async fn dumpdata_refuses_an_unknown_model_name(pool: &Pool) {
    for flag in ["--model", "--exclude"] {
        let err = manage(pool, &["dumpdata", flag, "cli1911.Psot"])
            .await
            .expect_err(flag);
        assert!(err.contains("cli1911.Psot"), "{flag}: {err}");
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        flush_yes_clears_the_table,
        flush_refuses_a_name_it_does_not_know,
        flush_skips_unmanaged_tables_and_views,
        flush_refuses_when_an_unmanaged_table_references_a_target,
        flush_clears_children_before_parents,
        flush_clears_auto_m2m_junctions,
        flush_breaks_a_nullable_cycle,
        dump_and_load_round_trip,
        dumpdata_refuses_columns_it_cannot_read,
        self_fk_child_before_parent_loads,
        loaddata_breaks_a_self_link_ring,
        a_utf16_or_bom_fixture_loads,
        a_failed_dump_keeps_the_old_output,
        fail_fast_still_resets_sequences,
        dumpdata_refuses_an_unknown_model_name,
        dumpdata_pages_rows_and_links,
        dumpdata_keeps_rows_tied_on_a_partial_pk,
        dump_and_load_keeps_m2m_links,
        dump_and_load_keeps_text_pk_m2m_links,
        a_bad_m2m_link_skips_only_its_row,
        loaddata_leaves_missing_keys_to_the_column_default,
        dump_and_load_keeps_floats_and_json_null,
        loaddata_breaks_a_nullable_cycle,
        loaddata_relinks_cycle_rows_without_a_pk,
        loaddata_relinks_cycle_rows_with_a_null_pk,
        loaddata_fail_fast_relinks_the_rows_in,
        loaddata_keeps_an_orderable_fixture_inline,
        loaddata_skips_generated_columns,
        dumpdata_refuses_an_undecodable_cell,
        dumpdata_refuses_a_non_finite_float,
        dumpdata_output_ignores_a_planted_link,
    ],
}
