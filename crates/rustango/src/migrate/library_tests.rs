use super::*;
use crate::migrate::v2::make::MakeOptions;
use crate::migrate::v2::state::Backend;
use serde_json::{json, Value};

const SHOP_1: &str = r#"{"engine": 2, "format": 1, "id": "0001_initial", "app": "shop", "target": "tenant",
  "parents": [], "operations": [{"op": "adopt_table", "v": 1, "table": {"name": "shop_item",
  "scope": "tenant", "fields": [{"column": "id", "ty": "i64", "primary_key": true, "auto": true,
  "nullable": false}, {"column": "name", "ty": "string", "max_length": 40, "nullable": false}]}}]}"#;

const SHOP_2: &str = r#"{"engine": 2, "format": 1, "id": "0002_note", "app": "shop", "target": "tenant",
  "parents": ["0001_initial"], "operations": [{"op": "add_column", "v": 1, "table": "shop_item",
  "column": {"column": "note", "ty": "string", "max_length": 40, "nullable": true}}]}"#;

fn shop(files: &[(&'static str, &'static str)]) -> Library {
    Library::new("shop-lib", "1.0.0", files).unwrap()
}

fn v2_file(id: &str, app: &str, parents: &[&str], op: Value) -> String {
    json!({"engine": 2, "format": 1, "id": id, "app": app, "target": "tenant",
        "parents": parents, "operations": [op]})
    .to_string()
}

/// A v2 project: one flat file creating `pj_t`.
fn v2_project(root: &Path) -> PathBuf {
    let dir = root.join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "pj_t", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}});
    std::fs::write(
        dir.join("0001_t.json"),
        v2_file("0001_t", "project", &[], create),
    )
    .unwrap();
    dir
}

fn load(dir: &Path) -> Result<crate::migrate::v2::load::Project, LoadError> {
    crate::migrate::v2::load::load_project(dir)
}

#[test]
fn a_marker_round_trips_and_refuses_unknown_shapes() {
    let lib = shop(&[("0001_initial", SHOP_1), ("0002_note", SHOP_2)]);
    let m = lib.marker();
    assert_eq!(m.app, "shop");
    assert_eq!(m.tables, ["shop_item"]);
    assert_eq!(m.root(), Some("0001_initial"));
    assert_eq!(m.files.len(), 2);
    let text = m.to_toml();
    assert!(text.contains("crate = \"shop-lib\""), "{text}");
    assert_eq!(&Marker::parse(&text).unwrap(), m);
    let newer = text.replace("format = 1", "format = 2");
    assert!(Marker::parse(&newer).unwrap_err().contains("newer"));
    let unknown = format!("{text}\nextra = 1\n");
    assert!(Marker::parse(&unknown).is_err());
}

#[test]
fn a_library_chain_must_be_its_own_app() {
    let project = SHOP_1.replace("\"shop\"", "\"project\"");
    let leaked: &'static str = Box::leak(project.into_boxed_str());
    let e = Library::new("shop-lib", "1.0.0", &[("0001_initial", leaked)]).unwrap_err();
    assert!(
        matches!(e, LibraryError::Chain { .. }) && e.to_string().contains("shop-lib"),
        "{e}"
    );
    let req = SHOP_2.replace(
        "\"parents\"",
        "\"requires\": [\"tenant:project:0001_t\"], \"parents\"",
    );
    let leaked: &'static str = Box::leak(req.into_boxed_str());
    let e = Library::new(
        "shop-lib",
        "1.0.0",
        &[("0001_initial", SHOP_1), ("0002_note", leaked)],
    )
    .unwrap_err();
    assert!(e.to_string().contains("requires"), "{e}");
}

#[test]
fn sync_writes_only_the_marker_on_engine_v1_then_the_files_on_v2() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("0001_a.json"),
        r#"{"name": "0001_a", "created_at": "", "snapshot": {"tables": []}, "forward": []}"#,
    )
    .unwrap();
    let lib = shop(&[("0001_initial", SHOP_1)]);
    let r = lib.sync(&dir).unwrap();
    assert!(r.marker_only && r.written.is_empty(), "{r:?}");
    assert!(r.folder.join(MARKER_FILE).is_file());
    assert_eq!(
        crate::migrate::ProjectEngine::of_project(&dir).unwrap(),
        crate::migrate::ProjectEngine::V1
    );

    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path());
    let r = lib.sync(&dir).unwrap();
    assert!(!r.marker_only && r.written.len() == 1, "{r:?}");
    let project = load(&dir).unwrap();
    assert_eq!(project.libraries.len(), 1);
    // Again: nothing new.
    assert!(lib.sync(&dir).unwrap().written.is_empty());
    // A release with one more file adds it.
    let next = shop(&[("0001_initial", SHOP_1), ("0002_note", SHOP_2)]);
    assert_eq!(next.sync(&dir).unwrap().written.len(), 1);
    load(&dir).unwrap();
}

#[test]
fn sync_refuses_an_edited_a_foreign_or_a_changed_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path());
    let lib = shop(&[("0001_initial", SHOP_1)]);
    let r = lib.sync(&dir).unwrap();
    let file = r.folder.join("0001_initial.json");

    std::fs::write(&file, SHOP_1.replace("40", "41")).unwrap();
    let e = lib.sync(&dir).unwrap_err();
    assert!(
        matches!(e, LibraryError::Edited { .. }) && e.to_string().contains("shop-lib"),
        "{e}"
    );
    std::fs::write(&file, SHOP_1).unwrap();

    let stray = r.folder.join("0002_mine.json");
    std::fs::write(&stray, SHOP_2.replace("0002_note", "0002_mine")).unwrap();
    let e = lib.sync(&dir).unwrap_err();
    assert!(matches!(e, LibraryError::Foreign { .. }), "{e}");
    std::fs::remove_file(&stray).unwrap();

    // A release that changes a file an earlier release shipped.
    let changed: &'static str = Box::leak(SHOP_1.replace("40", "60").into_boxed_str());
    let e = Library::new("shop-lib", "1.1.0", &[("0001_initial", changed)])
        .unwrap()
        .sync(&dir)
        .unwrap_err();
    assert!(
        matches!(e, LibraryError::Changed { .. }) && e.to_string().contains("1.0.0"),
        "{e}"
    );
    // One that drops a file the marker lists.
    let two = shop(&[("0001_initial", SHOP_1), ("0002_note", SHOP_2)]);
    two.sync(&dir).unwrap();
    let e = lib.sync(&dir).unwrap_err();
    assert!(
        matches!(e, LibraryError::Changed { .. }) && e.to_string().contains("0002_note"),
        "{e}"
    );
    // Another crate's folder.
    let e = Library::new("other-lib", "1.0.0", &[("0001_initial", SHOP_1)])
        .unwrap()
        .sync(&dir)
        .unwrap_err();
    assert!(matches!(e, LibraryError::Conflict { .. }), "{e}");
}

#[test]
fn sync_refuses_a_project_that_owns_a_library_table() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path());
    let own = json!({"op": "create_table", "v": 1, "table": {"name": "shop_item", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}});
    std::fs::write(
        dir.join("0002_shop.json"),
        v2_file("0002_shop", "project", &["0001_t"], own),
    )
    .unwrap();
    let e = shop(&[("0001_initial", SHOP_1)]).sync(&dir).unwrap_err();
    assert!(
        matches!(e, LibraryError::Conflict { .. }) && e.to_string().contains("shop_item"),
        "{e}"
    );
    assert!(!tmp
        .path()
        .join("shop/migrations")
        .join(MARKER_FILE)
        .exists());
}

#[test]
fn load_refuses_files_that_differ_from_the_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path());
    let r = shop(&[("0001_initial", SHOP_1), ("0002_note", SHOP_2)])
        .sync(&dir)
        .unwrap();
    let second = r.folder.join("0002_note.json");

    std::fs::write(&second, SHOP_2.replace("40", "41")).unwrap();
    let e = load(&dir).unwrap_err();
    assert_eq!(e.code, Code::Edited, "{e}");
    assert!(e.msg.contains("shop-lib 1.0.0"), "{e}");

    std::fs::remove_file(&second).unwrap();
    let e = load(&dir).unwrap_err();
    assert_eq!(e.code, Code::State, "{e}");
    assert!(e.msg.contains("0002_note") && e.msg.contains("sync"), "{e}");

    std::fs::write(&second, SHOP_2).unwrap();
    std::fs::write(
        r.folder.join("0003_mine.json"),
        SHOP_2
            .replace("0002_note", "0003_mine")
            .replace("\"note\"", "\"mine\""),
    )
    .unwrap();
    let e = load(&dir).unwrap_err();
    assert_eq!(e.code, Code::State, "{e}");
    assert!(e.msg.contains("does not ship"), "{e}");
}

#[test]
fn load_refuses_a_project_file_that_changes_a_library_table() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path());
    shop(&[("0001_initial", SHOP_1)]).sync(&dir).unwrap();
    let alter = json!({"op": "add_column", "v": 1, "table": "shop_item",
        "column": {"column": "x", "ty": "i32", "nullable": true}});
    let mut f: Value =
        serde_json::from_str(&v2_file("0002_x", "project", &["0001_t"], alter)).unwrap();
    f["depends_on"] = json!(["shop:0001_initial"]);
    std::fs::write(dir.join("0002_x.json"), f.to_string()).unwrap();
    let e = load(&dir).unwrap_err();
    assert_eq!(e.code, Code::FrameworkTable, "{e}");
    assert!(
        e.msg.contains("shop-lib") && e.msg.contains("shop_item"),
        "{e}"
    );
}

#[test]
fn a_checkpoint_that_holds_a_library_table_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    // An engine v1 project whose chain made the library's table, adopted
    // before the library had a chain: its checkpoint owns `shop_item`.
    crate::migrate::make::make_migrations_from(&dir, &models(), None).unwrap();
    crate::migrate::v2::adopt::adopt(&dir, Backend::Postgres).unwrap();
    load(&dir).unwrap();
    let e = shop(&[("0001_initial", SHOP_1)]).sync(&dir).unwrap_err();
    assert!(e.to_string().contains("shop_item"), "{e}");
}

fn field(name: &str, ty: &str, extra: Value) -> Value {
    let mut f =
        json!({"name": name, "column": name, "ty": ty, "nullable": true, "primary_key": false});
    if let Value::Object(m) = extra {
        for (k, v) in m {
            f[k] = v;
        }
    }
    f
}

/// The library's `shop_item` and the project's `pj_order` pointing at it.
fn models() -> crate::migrate::snapshot::SchemaSnapshot {
    let id = field(
        "id",
        "i64",
        json!({"primary_key": true, "auto": true, "nullable": false}),
    );
    serde_json::from_value(json!({"tables": [
        {"name": "shop_item", "model": "ShopItem", "fields": [id.clone(),
            field("name", "string", json!({"max_length": 40, "nullable": false}))]},
        {"name": "pj_order", "model": "PjOrder", "fields": [id,
            field("item_id", "i64", json!({"nullable": false,
                "fk": {"kind": "fk", "to": "shop_item", "on": "id", "on_delete": "CASCADE"}}))]},
    ]}))
    .unwrap()
}

#[test]
fn adopt_leaves_a_library_s_tables_to_its_chain() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    crate::migrate::make::make_migrations_from(&dir, &models(), None).unwrap();
    let lib = shop(&[("0001_initial", SHOP_1)]);
    assert!(lib.sync(&dir).unwrap().marker_only);
    let report = crate::migrate::v2::adopt::adopt(&dir, Backend::Postgres).unwrap();
    let cp: Value =
        serde_json::from_str(&std::fs::read_to_string(&report.written[0]).unwrap()).unwrap();
    let tables = cp["state"]["tables"].as_object().unwrap();
    assert!(
        tables.contains_key("pj_order") && !tables.contains_key("shop_item"),
        "{cp:#}"
    );
    assert_eq!(cp["depends_on"], json!(["shop:0001_initial"]), "{cp:#}");
    // Until the files are synced the project names what is missing.
    let e = load(&dir).unwrap_err();
    assert!(
        e.msg.contains("shop-lib") && e.msg.contains("0001_initial"),
        "{e}"
    );
    lib.sync(&dir).unwrap();
    let project = load(&dir).unwrap();
    crate::migrate::v2::load::replay(&project).unwrap();
}

#[test]
fn make_squash_rebase_and_merge_refuse_a_library_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path());
    let folder = shop(&[("0001_initial", SHOP_1), ("0002_note", SHOP_2)])
        .sync(&dir)
        .unwrap()
        .folder;
    let refused = |e: LoadError| {
        assert_eq!(e.code, Code::AppLabel, "{e}");
        assert!(e.msg.contains("shop-lib"), "{e}");
    };
    let opts = MakeOptions {
        backends: vec![Backend::Postgres],
        ..MakeOptions::default()
    };
    refused(crate::migrate::v2::make::make(&dir, &folder, &models(), &opts).unwrap_err());
    refused(crate::migrate::v2::make::make_data_rust(&dir, &folder, "fix", &[], &[]).unwrap_err());
    refused(
        crate::migrate::v2::squash::squash(&dir, &folder, "shop", "0001_initial", "0002_note")
            .unwrap_err(),
    );
    refused(
        crate::migrate::v2::squash::prune(
            &dir,
            &folder,
            "0002_note",
            &crate::migrate::v2::squash::PruneGate::Assumed,
        )
        .unwrap_err(),
    );
    refused(crate::migrate::v2::merge::merge(&dir, &folder).unwrap_err());
    refused(crate::migrate::v2::merge::leaf_file(&folder, "0002_note").unwrap_err());
    refused(
        crate::migrate::v2::merge::rebase(&dir, &folder, "0002_note", false, false, false)
            .unwrap_err(),
    );
    // A dry run (what `check` does) compares and writes nothing.
    let dry = MakeOptions {
        dry_run: true,
        ..opts
    };
    crate::migrate::v2::make::make(
        &dir,
        &folder,
        &crate::migrate::snapshot::SchemaSnapshot::default(),
        &dry,
    )
    .unwrap();
}

#[test]
fn table_owner_is_one_answer() {
    let lib = shop(&[("0001_initial", SHOP_1)]);
    let libs = std::slice::from_ref(lib.marker());
    assert_eq!(
        TableOwner::of("rustango_users", libs),
        TableOwner::Framework
    );
    assert_eq!(
        TableOwner::of("shop_item", libs),
        TableOwner::Library(lib.marker())
    );
    assert_eq!(TableOwner::of("pj_t", libs), TableOwner::Project);
}

#[test]
fn make_adopt_writes_adopt_table_with_self_references_inline() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("lib");
    let folder = root.join("shop").join("migrations");
    std::fs::create_dir_all(&folder).unwrap();
    let id = field(
        "id",
        "i64",
        json!({"primary_key": true, "auto": true, "nullable": false}),
    );
    let m: crate::migrate::snapshot::SchemaSnapshot = serde_json::from_value(json!({"tables": [
        {"name": "shop_node", "model": "ShopNode", "fields": [id,
            field("parent_id", "i64", json!({"fk": {"kind": "fk", "to": "shop_node", "on": "id"}})),
            field("doc", "json", json!({"default": "'{}'::jsonb", "nullable": false}))]},
    ]}))
    .unwrap();
    let opts = MakeOptions {
        backends: vec![Backend::Postgres, Backend::Mysql, Backend::Sqlite],
        adopt: true,
        ..MakeOptions::default()
    };
    let made = crate::migrate::v2::make::make(&root.join("migrations"), &folder, &m, &opts)
        .unwrap()
        .unwrap();
    let f: Value =
        serde_json::from_str(&std::fs::read_to_string(&made.written[0]).unwrap()).unwrap();
    let ops = f["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 1, "{f:#}");
    assert_eq!(ops[0]["op"], "adopt_table", "{f:#}");
    let fields = ops[0]["table"]["fields"].as_array().unwrap();
    assert_eq!(fields[1]["fk"]["to"], "shop_node", "{f:#}");
    assert_eq!(fields[2]["portable_default"], "empty_object", "{f:#}");
}
