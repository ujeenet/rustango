use super::super::{adopt, load, squash};
use super::*;
use crate::core::{FieldSchema, ModelSchema};
use crate::migrate::make;
#[cfg(feature = "tenancy")]
use crate::sql::schema_alias::test_rule;
use serde_json::json;
use std::fs;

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

fn id() -> Value {
    field(
        "id",
        "i64",
        json!({"primary_key": true, "auto": true, "nullable": false}),
    )
}

/// `mk_author` (unique email, a default, min/max) and `mk_book` (FK, no index).
fn models(rank: Value) -> SchemaSnapshot {
    serde_json::from_value(json!({"tables": [
        {"name": "mk_author", "model": "MkAuthor", "fields": [id(),
            field("name", "string", json!({"max_length": 50, "nullable": false, "default": "'x'"})),
            field("email", "string", json!({"max_length": 100, "unique": true})),
            field("rank", "i32", rank)]},
        {"name": "mk_book", "model": "MkBook", "fields": [id(),
            field("author_id", "i64", json!({"nullable": false,
                "fk": {"kind": "fk", "to": "mk_author", "on": "id", "on_delete": "CASCADE"}}))]},
    ]}))
    .unwrap()
}

fn opts() -> MakeOptions {
    MakeOptions {
        backends: vec![Backend::Postgres, Backend::Mysql, Backend::Sqlite],
        ..MakeOptions::default()
    }
}

fn ops_of(path: &Path) -> Vec<String> {
    let v: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    v["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["op"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn generating_twice_gives_identical_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let m = models(json!({"min": 0, "max": 9}));
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    assert!(made.path.ends_with("0001_initial.json"), "{:?}", made.path);
    let first = fs::read(&made.path).unwrap();
    // The chain now matches the models.
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
    fs::remove_file(&made.path).unwrap();
    let again = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    assert_eq!(fs::read(&again.path).unwrap(), first);
    // The uncovered FK got its index inside create_table, so it replays.
    let text = String::from_utf8(first).unwrap();
    assert!(text.contains("\"mk_book_author_id_idx\""), "{text}");
}

#[test]
fn min_and_max_lower_to_add_check() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    let made = make(&dir, &dir, &models(json!({"min": 0, "max": 9})), &opts())
        .unwrap()
        .unwrap();
    assert_eq!(ops_of(&made.path), ["add_check"]);
    let text = fs::read_to_string(&made.path).unwrap();
    let file: Value = serde_json::from_str(&text).unwrap();
    let op = &file["operations"][0];
    assert_eq!(
        (&op["column"], &op["min"], &op["max"]),
        (&json!("rank"), &json!(0), &json!(9)),
        "{text}"
    );
    assert!(op.get("expr").is_none(), "{text}");
    // Dropping the bound drops the check.
    let made = make(&dir, &dir, &models(json!({"min": 0})), &opts())
        .unwrap()
        .unwrap();
    assert_eq!(ops_of(&made.path), ["drop_check", "add_check"]);
}

#[test]
fn a_not_null_column_on_an_existing_table_needs_a_fill() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    let mut m = models(json!({}));
    let extra: FieldSnapshot =
        serde_json::from_value(field("pages", "i32", json!({"nullable": false}))).unwrap();
    m.tables[1].fields.push(extra);
    let e = make(&dir, &dir, &m, &opts()).unwrap_err();
    assert_eq!(e.code, Code::Fill, "{e}");
    let mut o = opts();
    o.fills.insert("mk_book.pages".into(), "0".into());
    let made = make(&dir, &dir, &m, &o).unwrap().unwrap();
    assert_eq!(ops_of(&made.path), ["add_column"]);
}

#[test]
fn a_default_with_two_spellings_is_refused_naming_the_backends() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let mut m = models(json!({}));
    let at: FieldSnapshot =
        serde_json::from_value(field("at", "time", json!({"default": "now()"}))).unwrap();
    m.tables[0].fields.push(at);
    let e = make(&dir, &dir, &m, &opts()).unwrap_err();
    assert_eq!(e.code, Code::Dialect, "{e}");
    assert!(e.msg.contains("postgres") && e.msg.contains("mysql"), "{e}");
    // One backend: its own spelling.
    let one = MakeOptions {
        backends: vec![Backend::Sqlite],
        ..MakeOptions::default()
    };
    let made = make(&dir, &dir, &m, &one).unwrap().unwrap();
    let text = fs::read_to_string(&made.path).unwrap();
    assert!(text.contains("strftime"), "{text}");
}

#[test]
fn drops_retypes_and_fks_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    let mut m = models(json!({}));
    // Drop `email` (and its unique index), retype `mk_author.id` (the FK
    // into it is dropped and re-added), drop the FK's table comment no-op.
    m.tables[0].fields.retain(|f| f.column != "email");
    m.tables[0].fields[0].ty = "i32".into();
    m.tables[1].fields[1].ty = "i32".into();
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    assert_eq!(
        ops_of(&made.path),
        [
            "drop_fk",
            "drop_index",
            "drop_column",
            "alter_column",
            "alter_column",
            "add_fk"
        ]
    );
    // Dropping a table.
    m.tables.remove(1);
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    assert_eq!(ops_of(&made.path), ["drop_table"]);
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
}

/// A shorter `max_length` or a smaller int is a contract op and warns; a
/// wider one does not.
#[test]
fn a_narrowing_alter_warns_and_is_a_contract_op() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    let warns = |made: &Made| {
        made.lines
            .iter()
            .filter(|l| l.starts_with("warning:"))
            .count()
    };
    let mut m = models(json!({}));
    m.tables[0].fields[1].max_length = Some(20);
    m.tables[0].fields[3].ty = "i16".into();
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    assert_eq!(warns(&made), 2, "{:?}", made.lines);
    let text = fs::read_to_string(&made.path).unwrap();
    assert!(text.contains("\"phase\": \"contract\""), "{text}");
    // Widening back is neither.
    let mut m = models(json!({}));
    m.tables[0].fields[1].max_length = Some(80);
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    assert_eq!(warns(&made), 0, "{:?}", made.lines);
    let text = fs::read_to_string(&made.path).unwrap();
    assert!(!text.contains("\"phase\": \"contract\""), "{text}");
}

/// A decimal's `(P, S)` is in its type, so changing it writes an `alter_column`.
#[test]
fn a_decimal_size_change_is_an_alter_column() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let sized = |ty: &str| {
        let mut m = models(json!({}));
        let price: FieldSnapshot = serde_json::from_value(field("price", ty, json!({}))).unwrap();
        m.tables[1].fields.push(price);
        m
    };
    make(&dir, &dir, &sized("decimal(10,2)"), &opts())
        .unwrap()
        .unwrap();
    assert!(make(&dir, &dir, &sized("decimal(10,2)"), &opts())
        .unwrap()
        .is_none());
    let made = make(&dir, &dir, &sized("decimal(12,3)"), &opts())
        .unwrap()
        .unwrap();
    assert_eq!(ops_of(&made.path), ["alter_column"]);
    let file: Value = serde_json::from_str(&fs::read_to_string(&made.path).unwrap()).unwrap();
    assert_eq!(
        file["operations"][0]["changes"]["ty"],
        json!({"from": "decimal(10,2)", "to": "decimal(12,3)"})
    );
}

#[test]
fn a_v1_project_is_refused_with_the_adopt_pointer() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let m = models(json!({}));
    make::make_migrations_from(&dir, &m, None).unwrap();
    let e = make(&dir, &dir, &m, &opts()).unwrap_err();
    assert_eq!(e.code, Code::Engine, "{e}");
    assert!(e.msg.contains("manage dbmigrate adopt"), "{e}");
}

/// `adopt` keeps a table's `schema` in its checkpoint (format 2), and the
/// chain then matches the models.
#[test]
fn adopt_keeps_a_table_in_another_database() {
    #[cfg(feature = "tenancy")]
    let _norule = test_rule::LOCK.blocking_lock();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let m: SchemaSnapshot = serde_json::from_value(json!({"tables": [
        {"name": "mk_far", "model": "MkFar", "fields": [id()], "schema": "warehouse"},
    ]}))
    .unwrap();
    make::make_migrations_from(&dir, &m, None).unwrap();
    let report = adopt::adopt(&dir, Backend::Postgres).unwrap();
    let cp = report
        .written
        .iter()
        .map(|p| read_json(p))
        .find(|v| v["kind"] == "checkpoint")
        .expect("a checkpoint");
    assert_eq!(cp["format"], 2, "{cp:#}");
    assert_eq!(
        cp["state"]["tables"]["mk_far"]["schema"], "warehouse",
        "{cp:#}"
    );
    let pg = MakeOptions {
        backends: vec![Backend::Postgres],
        ..MakeOptions::default()
    };
    assert!(make(&dir, &dir, &m, &pg).unwrap().is_none());
}

/// After `adopt` the chain matches the models it came from, on each backend.
#[test]
fn after_adopt_the_models_match() {
    for b in [Backend::Postgres, Backend::Mysql, Backend::Sqlite] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        let m = models(json!({"min": 0, "max": 9}));
        make::make_migrations_from(&dir, &m, None).unwrap();
        adopt::adopt(&dir, b).unwrap();
        let one = MakeOptions {
            backends: vec![b],
            ..MakeOptions::default()
        };
        let made = make(&dir, &dir, &m, &one).unwrap();
        assert!(made.is_none(), "{b:?}: {:?}", made.map(|m| m.lines));
    }
}

/// `rustango_users` as a v1 chain creates it, and `mk_note` with an FK to
/// it; `also` adds an FK to that framework table too.
fn users_and_note(also: Option<&str>, fk_ty: &str) -> SchemaSnapshot {
    let fk = |col: &str, to: &str| {
        field(
            col,
            fk_ty,
            json!({"fk": {"kind": "fk", "to": to, "on": "id", "on_delete": "CASCADE"}}),
        )
    };
    let mut note = vec![id(), fk("owner_id", "rustango_users")];
    note.extend(also.map(|to| fk("extra_id", to)));
    serde_json::from_value(json!({"tables": [
        {"name": "rustango_users", "model": "User", "fields": [id(),
            field("email", "string", json!({"max_length": 100, "unique": true})),
            field("active", "bool", json!({}))]},
        {"name": "mk_note", "model": "MkNote", "fields": note},
    ]}))
    .unwrap()
}

/// After `adopt`, an FK to a framework table plans nothing; a new framework
/// FK target plans just its extern; a retyped one is refused.
fn adopted_framework_fks(b: Backend, tenancy: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make::make_migrations_from(&dir, &users_and_note(None, "i64"), None).unwrap();
    adopt::adopt(&dir, b).unwrap();
    let one = MakeOptions {
        backends: vec![b],
        tenancy,
        ..MakeOptions::default()
    };
    let check = MakeOptions {
        dry_run: true,
        ..one.clone()
    };
    let made = make(&dir, &dir, &users_and_note(None, "i64"), &check).unwrap();
    assert!(made.is_none(), "{b:?}: {:?}", made.map(|m| m.lines));
    let e = make(&dir, &dir, &users_and_note(None, "i32"), &check).unwrap_err();
    assert_eq!(e.code, Code::State, "{e}");
    assert!(e.msg.contains("rustango_users.id"), "{e}");
    let more = users_and_note(Some("rustango_roles"), "i64");
    let made = make(&dir, &dir, &more, &one).unwrap().unwrap();
    let externs: Vec<&String> = made
        .lines
        .iter()
        .filter(|l| l.contains("extern_table"))
        .collect();
    assert_eq!(externs, ["+ extern_table rustango_roles"], "{b:?}");
    let made = make(&dir, &dir, &more, &one).unwrap();
    assert!(made.is_none(), "{b:?}: {:?}", made.map(|m| m.lines));
}

#[test]
fn after_adopt_a_framework_fk_plans_nothing() {
    for b in [Backend::Postgres, Backend::Mysql, Backend::Sqlite] {
        adopted_framework_fks(b, false);
    }
}

/// An FK to another column of a declared extern adds just that column, and
/// the chain then loads and plans nothing more.
#[test]
fn a_new_fk_column_widens_a_declared_extern() {
    let note = |also: bool| -> SchemaSnapshot {
        let fk = |col: &str, ty: &str, on: &str| {
            field(
                col,
                ty,
                json!({"max_length": 100, "fk": {"kind": "fk", "to": "rustango_users",
                    "on": on, "on_delete": "CASCADE"}}),
            )
        };
        let mut fields = vec![id(), fk("owner_id", "i64", "id")];
        fields.extend(also.then(|| fk("owner_name", "string", "username")));
        serde_json::from_value(json!({"tables": [
            {"name": "mk_note", "model": "MkNote", "fields": fields},
        ]}))
        .unwrap()
    };
    for b in [Backend::Postgres, Backend::Mysql, Backend::Sqlite] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        let opts = MakeOptions {
            backends: vec![b],
            ..MakeOptions::default()
        };
        make(&dir, &dir, &note(false), &opts).unwrap().unwrap();
        let made = make(&dir, &dir, &note(true), &opts).unwrap().unwrap();
        assert!(
            made.lines
                .iter()
                .any(|l| l == "+ extern_table rustango_users (username)"),
            "{b:?}: {:?}",
            made.lines
        );
        let again = make(&dir, &dir, &note(true), &opts).unwrap();
        assert!(again.is_none(), "{b:?}: {:?}", again.map(|m| m.lines));
    }
}

/// The reported shape: SQLite, database-mode tenancy, a tenant model with
/// an FK to `rustango_users`.
#[test]
fn after_adopt_a_framework_fk_plans_nothing_under_tenancy() {
    adopted_framework_fks(Backend::Sqlite, true);
}

#[test]
fn a_drop_and_an_add_of_one_type_needs_rename_or_no_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make(&dir, &dir, &models(json!({"min": 0, "max": 9})), &opts())
        .unwrap()
        .unwrap();
    // `rank` becomes `level`: same type, with its range check.
    let mut m = models(json!({"min": 0, "max": 9}));
    for f in &mut m.tables[0].fields {
        if f.column == "rank" {
            f.column = "level".into();
            f.name = "level".into();
        }
    }
    let e = make(&dir, &dir, &m, &opts()).unwrap_err();
    assert_eq!(e.code, Code::Rename, "{e}");
    assert!(e.msg.contains("--rename mk_author.rank:level"), "{e}");
    let mut o = opts();
    o.renames = vec![("mk_author".into(), "nope".into(), "level".into())];
    assert_eq!(make(&dir, &dir, &m, &o).unwrap_err().code, Code::Rename);
    let dry = MakeOptions {
        no_rename: true,
        dry_run: true,
        ..opts()
    };
    let made = make(&dir, &dir, &m, &dry).unwrap().unwrap();
    assert!(
        made.lines
            .iter()
            .any(|l| l == "- drop_column mk_author.rank")
            && made
                .lines
                .iter()
                .any(|l| l == "+ add_column mk_author.level"),
        "{:?}",
        made.lines
    );
    o.renames = vec![("mk_author".into(), "rank".into(), "level".into())];
    let made = make(&dir, &dir, &m, &o).unwrap().unwrap();
    assert_eq!(
        ops_of(&made.path),
        ["drop_check", "rename_column", "add_check"]
    );
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
}

#[test]
fn make_data_rust_writes_the_op_the_stub_and_the_mod_line() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("src/migrations");
    make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    let made = make_data_rust(
        &dir,
        &dir,
        "fill_rank",
        &["mk_author".to_owned()],
        &["mk_author.rank".to_owned()],
    )
    .unwrap();
    assert!(
        made.path.ends_with("0002_fill_rank.json"),
        "{:?}",
        made.path
    );
    let op = &serde_json::from_str::<Value>(&fs::read_to_string(&made.path).unwrap()).unwrap()
        ["operations"][0];
    assert_eq!(op["op"], "data_rust");
    assert_eq!(op["id"], "fill_rank_v1");
    assert_eq!(op["tables"]["write"], json!(["mk_author.rank"]));
    let stub = fs::read_to_string(tmp.path().join("src/data_steps/fill_rank.rs")).unwrap();
    assert!(stub.contains("#[rustango::data_step(app = \"project\", id = \"fill_rank_v1\")]"));
    assert!(stub.contains("impl FillRank"), "{stub}");
    assert!(stub.contains("testing::at_url"), "{stub}");
    let mods = fs::read_to_string(tmp.path().join("src/data_steps/mod.rs")).unwrap();
    assert_eq!(mods, "pub mod fill_rank;\n");
    load::load_project(&dir).unwrap();
    // A footprint table not in state is refused, and nothing is written.
    let e = make_data_rust(&dir, &dir, "nope", &["ghost".to_owned()], &[]).unwrap_err();
    assert_eq!(e.code, Code::Footprint, "{e}");
    assert!(!dir.join("0003_nope.json").exists());
}

/// Under tenancy a tenant model's FK to a registry model is refused at
/// make, as replay refuses it (decision 4); a single database allows it.
#[cfg(feature = "tenancy")]
#[test]
fn a_tenant_fk_to_a_registry_model_is_refused_under_tenancy() {
    use crate::core::Model as _;
    let orgs = crate::core::tenant::Org::SCHEMA.table;
    let m: SchemaSnapshot = serde_json::from_value(json!({"tables": [
        {"name": "inv", "model": "Inv", "fields": [id(),
            field("org_id", "i64", json!({"nullable": false,
                "fk": {"kind": "fk", "to": orgs, "on": "id", "on_delete": "CASCADE"}}))]},
    ]}))
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let tenancy = MakeOptions {
        tenancy: true,
        dry_run: true,
        ..opts()
    };
    let e = make(&dir, &dir, &m, &tenancy).unwrap_err();
    assert_eq!(e.code, Code::CrossTarget, "{e}");
    assert!(e.msg.contains(&format!("registry table `{orgs}`")), "{e}");
}

/// The scope split, with a registry model that only tenancy builds
/// register: a single-database build must have none.
#[cfg(feature = "tenancy")]
mod scope_split {
    use super::*;
    use crate::migrate::v2::load;

    /// A registry-scoped model for the tenancy split.
    #[allow(dead_code)]
    #[derive(crate::Model, Debug)]
    #[rustango(table = "mk_plan", scope = "registry")]
    pub struct MkPlan {
        #[rustango(primary_key)]
        pub id: i64,
        pub seats: i32,
    }

    fn with_plan(mut m: SchemaSnapshot) -> SchemaSnapshot {
        use crate::core::Model as _;
        m.tables
            .push(crate::migrate::snapshot::TableSnapshot::from_schema(
                MkPlan::SCHEMA,
            ));
        m
    }

    fn target_of(path: &Path) -> String {
        let v: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        v["target"].as_str().unwrap().to_owned()
    }

    /// Under tenancy a registry model goes to a registry file and tenant models
    /// to a tenant file; a later change to either goes to its own target.
    #[test]
    fn registry_models_go_to_registry_files_under_tenancy() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        let tenancy = MakeOptions {
            tenancy: true,
            ..opts()
        };
        let mut m = with_plan(models(json!({})));
        let made = make(&dir, &dir, &m, &tenancy).unwrap().unwrap();
        assert_eq!(
            made.written,
            [dir.join("0001_initial.json"), dir.join("0002_initial.json")]
        );
        let (reg, ten) = (&made.written[0], &made.written[1]);
        assert_eq!(target_of(reg), "registry");
        assert_eq!(target_of(ten), "tenant");
        let reg_text = fs::read_to_string(reg).unwrap();
        assert!(reg_text.contains("\"mk_plan\"") && reg_text.contains("\"registry\""));
        assert!(!reg_text.contains("mk_author"), "{reg_text}");
        let ten_text = fs::read_to_string(ten).unwrap();
        assert!(!ten_text.contains("mk_plan"), "{ten_text}");
        // The chains match the models, with or without the flag.
        assert!(make(&dir, &dir, &m, &tenancy).unwrap().is_none());
        assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
        m.tables[2]
            .fields
            .push(serde_json::from_value(field("label", "i32", json!({}))).unwrap());
        let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
        assert_eq!(
            made.written,
            [dir.join("0003_add_column_mk_plan_label.json")]
        );
        assert_eq!(target_of(&made.path), "registry");
        m.tables[0]
            .fields
            .push(serde_json::from_value(field("bio", "i32", json!({}))).unwrap());
        let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
        assert_eq!(
            made.written,
            [dir.join("0004_add_column_mk_author_bio.json")]
        );
        assert_eq!(target_of(&made.path), "tenant");
        let state = load::replay(&load::load_project(&dir).unwrap())
            .unwrap()
            .states;
        assert!(state[&Target::Registry].tables.contains_key("mk_plan"));
        assert!(!state[&Target::Tenant].tables.contains_key("mk_plan"));
    }

    /// A single database keeps every model in the one chain.
    #[test]
    fn a_single_database_keeps_registry_models_in_its_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        let made = make(&dir, &dir, &with_plan(models(json!({}))), &opts())
            .unwrap()
            .unwrap();
        assert_eq!(made.written, [dir.join("0001_initial.json")]);
        assert_eq!(target_of(&made.path), "tenant");
        assert!(fs::read_to_string(&made.path).unwrap().contains("mk_plan"));
    }

    /// A registry model whose table the tenant chain already has is refused,
    /// naming the file; nothing is written and nothing is dropped.
    #[test]
    fn a_registry_table_in_the_tenant_chain_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        let m = with_plan(models(json!({})));
        make(&dir, &dir, &m, &opts()).unwrap().unwrap();
        let tenancy = MakeOptions {
            tenancy: true,
            ..opts()
        };
        let e = make(&dir, &dir, &m, &tenancy).unwrap_err();
        assert_eq!(e.code, Code::CrossTarget, "{e}");
        assert!(
            e.msg.contains("`mk_plan` is a registry model") && e.msg.contains("0001_initial.json"),
            "{e}"
        );
        assert!(!dir.join("0002_initial.json").exists());
    }
}

/// Expand/contract (6.8): an add and a drop become two files, the drop in
/// a `phase: contract` file on top; `--no-split` keeps one contract file.
#[test]
fn contract_ops_split_into_their_own_file() {
    for split in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        make(&dir, &dir, &models(json!({})), &opts())
            .unwrap()
            .unwrap();
        let mut m = models(json!({}));
        m.tables[0].fields.retain(|f| f.column != "email");
        let bio: crate::migrate::snapshot::FieldSnapshot =
            serde_json::from_value(field("bio", "i32", json!({}))).unwrap();
        m.tables[0].fields.push(bio);
        let o = MakeOptions {
            no_split: !split,
            ..opts()
        };
        let made = make(&dir, &dir, &m, &o).unwrap().unwrap();
        let read =
            |p: &Path| -> Value { serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap() };
        let mut files: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        if split {
            assert_eq!(files.len(), 3, "{files:?}");
            assert_eq!(ops_of(&made.path), ["add_column"]);
            assert!(read(&made.path).get("phase").is_none());
            let contract = read(&files[2]);
            assert_eq!(contract["phase"], "contract");
            assert_eq!(ops_of(&files[2]), ["drop_index", "drop_column"]);
        } else {
            assert_eq!(files.len(), 2, "{files:?}");
            assert_eq!(read(&made.path)["phase"], "contract");
        }
        load::load_project(&dir).unwrap();
        assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
    }
}

/// A model default every backend spells its own way becomes a typed
/// `portable_default` instead of a refusal (design item 21).
#[test]
fn portable_model_defaults_are_typed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let m: SchemaSnapshot = serde_json::from_value(json!({"tables": [
        {"name": "mk_pd", "model": "MkPd", "fields": [id(),
            field("at", "datetime", json!({"nullable": false, "default": "now()"})),
            field("on", "bool", json!({"nullable": false, "default": "true"})),
            field("prefs", "json", json!({"nullable": false, "default": "'{}'"}))]}]}))
    .unwrap();
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    let v: Value = serde_json::from_str(&fs::read_to_string(&made.path).unwrap()).unwrap();
    let fields = v["operations"][0]["table"]["fields"].as_array().unwrap();
    let pd = |c: &str| {
        fields
            .iter()
            .find(|f| f["column"] == c)
            .map(|f| (f["portable_default"].clone(), f.get("default").cloned()))
            .unwrap()
    };
    assert_eq!(pd("at"), (json!("now"), None));
    assert_eq!(pd("on"), (json!("true"), None));
    assert_eq!(pd("prefs"), (json!("empty_object"), None));
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
}

/// A partial index is written skipped on MySQL, and a skip is no change:
/// `make` stays stable however the file spells it (item 28).
#[test]
fn a_partial_index_is_skipped_where_it_cannot_be_built() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let mut m = models(json!({}));
    m.indexes = serde_json::from_value(
        json!([{"name": "mk_author_live_email", "table": "mk_author",
        "columns": ["email"], "unique": true, "method": "btree", "where_clause": "rank > 0"}]),
    )
    .unwrap();
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    let v: Value = serde_json::from_str(&fs::read_to_string(&made.path).unwrap()).unwrap();
    let ix = v["operations"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|o| o["indexes"].as_array().cloned().unwrap_or_default())
        .find(|i| i["name"] == "mk_author_live_email")
        .unwrap();
    assert_eq!(ix["skipped_on"], json!(["mysql"]));
    super::super::render::render_project(
        &load::load_project(&dir).unwrap(),
        Backend::Mysql,
        super::super::render::Place::Logical,
    )
    .unwrap();
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
    // A hand-written skip for SQLite too is still no change.
    let mut text = fs::read_to_string(&made.path).unwrap();
    text = text.replace("\"mysql\"\n", "\"mysql\",\n\"sqlite\"\n");
    fs::write(&made.path, text).unwrap();
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
}

/// A many-to-many junction is a plain table: written, replayed, and
/// dropped like one; adopt captures it as engine v1 created it.
#[test]
fn many_to_many_junctions_are_tables() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let mut m = models(json!({}));
    m.m2m_tables = serde_json::from_value(json!([{"through": "mk_book_authors",
        "src_table": "mk_book", "src_col": "book_id", "dst_table": "mk_author",
        "dst_col": "author_id"}]))
    .unwrap();
    make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    let state = load::replay(&load::load_project(&dir).unwrap())
        .unwrap()
        .states
        .remove(&Target::Tenant)
        .unwrap();
    let j = state.tables.get("mk_book_authors").unwrap();
    let pk: Vec<&str> = j.primary_key().collect();
    assert_eq!(pk, ["book_id", "author_id"]);
    assert!(j.fks.iter().all(|f| f.on_delete == OnDelete::Cascade));
    assert!(j
        .fks
        .iter()
        .any(|f| f.name == "mk_book_authors_book_id_fkey"));
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
    m.m2m_tables.clear();
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    assert_eq!(ops_of(&made.path), ["drop_table"]);
}

/// `mk_book_authors` as a model's table: an `id` and the two ends.
fn book_authors_model() -> Value {
    json!({"name": "mk_book_authors", "model": "MkBookAuthor", "fields": [id(),
        field("book_id", "i64", json!({"nullable": false,
            "fk": {"kind": "fk", "to": "mk_book", "on": "id", "on_delete": "CASCADE"}})),
        field("author_id", "i64", json!({"nullable": false,
            "fk": {"kind": "fk", "to": "mk_author", "on": "id", "on_delete": "CASCADE"}}))]})
}

fn book_authors_junction() -> Value {
    json!([{"through": "mk_book_authors", "src_table": "mk_book", "src_col": "book_id",
        "dst_table": "mk_author", "dst_col": "author_id"}])
}

/// A model and a junction on one table: refused, not the last one kept.
#[test]
fn a_model_and_a_junction_on_one_table_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let mut m = models(json!({}));
    m.tables
        .push(serde_json::from_value(book_authors_model()).unwrap());
    m.m2m_tables = serde_json::from_value(book_authors_junction()).unwrap();
    let e = make(&dir, &dir, &m, &opts()).unwrap_err();
    assert_eq!(e.code, Code::State, "{e}");
    assert!(e.msg.contains("through = Model"), "{e}");
}

/// A junction in the files becoming a through model moves its primary key:
/// refused with the way out, as is a project made by the old overwrite.
#[test]
fn a_junction_turned_through_model_is_refused_with_the_recipe() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let mut m = models(json!({}));
    m.m2m_tables = serde_json::from_value(book_authors_junction()).unwrap();
    make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    m.m2m_tables.clear();
    m.tables
        .push(serde_json::from_value(book_authors_model()).unwrap());
    let e = make(&dir, &dir, &m, &opts()).unwrap_err();
    assert_eq!(e.code, Code::Unsupported, "{e}");
    assert!(e.msg.contains("(book_id, author_id) to (id)"), "{e}");
    assert!(e.msg.contains("through model"), "{e}");
}

/// `--fill` for a column that already exists is refused, never ignored.
#[test]
fn a_fill_for_an_existing_column_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    let mut m = models(json!({}));
    m.tables[0].fields[3].nullable = false;
    let mut o = opts();
    o.fills.insert("mk_author.rank".into(), "0".into());
    let e = make(&dir, &dir, &m, &o).unwrap_err();
    assert_eq!(e.code, Code::Fill, "{e}");
    assert!(e.msg.contains("already exists"), "{e}");
}

/// The `mod` line `make --data-rust` prints compiles from the crate root.
#[test]
fn the_data_steps_mod_line_compiles_from_the_crate_root() {
    assert_eq!(mod_line(Path::new("app/src")), "mod data_steps;");
    assert_eq!(
        mod_line(Path::new("app")),
        "#[path = \"../data_steps/mod.rs\"] mod data_steps;"
    );
}

/// A composite FK is written as `add_composite_fk` after its covering
/// index, replays, and is stable; dropping it writes `drop_composite_fk`.
#[test]
fn composite_fks_are_written() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let mut m = models(json!({}));
    m.tables[1].fields.push(
        serde_json::from_value(field("author_email", "string", json!({"max_length": 100})))
            .unwrap(),
    );
    m.tables[1].composite_fks = serde_json::from_value(json!([{"name": "writer",
        "to": "mk_author", "from": ["author_id", "author_email"], "on": ["id", "email"]}]))
    .unwrap();
    m.indexes = serde_json::from_value(json!([{"name": "mk_author_id_email", "table": "mk_author",
        "columns": ["id", "email"], "unique": true, "method": "btree"}]))
    .unwrap();
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    assert!(ops_of(&made.path).contains(&"add_composite_fk".to_owned()));
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
    m.tables[1].composite_fks.clear();
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    assert!(ops_of(&made.path).contains(&"drop_composite_fk".to_owned()));
}

fn fk_to(to: &str) -> Value {
    json!({"nullable": true, "fk": {"kind": "fk", "to": to, "on": "id", "on_delete": "CASCADE"}})
}

/// Removed tables drop children first, whatever their names; two that
/// point at each other drop their FKs first.
#[test]
fn removed_tables_drop_in_fk_order() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let keep = json!({"name": "mk_keep", "model": "MkKeep", "fields": [id()]});
    let with = |tables: Vec<Value>| -> SchemaSnapshot {
        serde_json::from_value(json!({"tables": tables})).unwrap()
    };
    let m = with(vec![
        keep.clone(),
        json!({"name": "mk_post", "model": "MkPost", "fields": [id()]}),
        json!({"name": "mk_comment", "model": "MkComment",
            "fields": [id(), field("post_id", "i64", fk_to("mk_post"))]}),
        json!({"name": "mk_a", "model": "MkA",
            "fields": [id(), field("b_id", "i64", fk_to("mk_b"))]}),
        json!({"name": "mk_b", "model": "MkB",
            "fields": [id(), field("a_id", "i64", fk_to("mk_a"))]}),
    ]);
    make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    let made = make(&dir, &dir, &with(vec![keep]), &opts())
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap();
    let v: Value = serde_json::from_str(&fs::read_to_string(&made.path).unwrap()).unwrap();
    let drops: Vec<&str> = v["operations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["op"] == "drop_table")
        .map(|o| o["table"].as_str().unwrap())
        .collect();
    let at = |t: &str| drops.iter().position(|d| *d == t).unwrap();
    assert!(at("mk_comment") < at("mk_post"), "{drops:?}");
    assert_eq!(drops.len(), 4, "{drops:?}");
}

/// `make --app` writes a junction to a model of another app, or to a
/// framework table, typed from that table's primary key.
#[test]
fn a_junction_to_another_apps_table() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let tags = tmp.path().join("tags/migrations");
    let tag: SchemaSnapshot = serde_json::from_value(json!({"tables": [
        {"name": "mk_tag", "model": "MkTag", "fields": [field("code", "string",
            json!({"primary_key": true, "nullable": false, "max_length": 20}))]}]}))
    .unwrap();
    make(&dir, &tags, &tag, &opts()).unwrap().unwrap();
    let blog = tmp.path().join("blog/migrations");
    let mut post: SchemaSnapshot = serde_json::from_value(json!({"tables": [
        {"name": "mk_post", "model": "MkPost", "fields": [id()]}]}))
    .unwrap();
    post.m2m_tables = serde_json::from_value(json!([{"through": "mk_post_tags",
        "src_table": "mk_post", "src_col": "post_id", "dst_table": "mk_tag",
        "dst_col": "tag_id"}]))
    .unwrap();
    make(&dir, &blog, &post, &opts())
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap();
    let state = load::replay(&load::load_project(&dir).unwrap())
        .unwrap()
        .states
        .remove(&Target::Tenant)
        .unwrap();
    let j = state.tables.get("mk_post_tags").unwrap();
    assert_eq!(j.column("tag_id").unwrap().ty, "string");
    assert_eq!(j.column("tag_id").unwrap().max_length, Some(20));
    // A framework end comes from the system chain's state.
    #[cfg(feature = "tenancy")]
    {
        post.m2m_tables = serde_json::from_value(json!([{"through": "mk_post_tags",
            "src_table": "mk_post", "src_col": "post_id", "dst_table": "mk_tag",
            "dst_col": "tag_id"}, {"through": "mk_post_readers", "src_table": "mk_post",
            "src_col": "post_id", "dst_table": "rustango_users", "dst_col": "user_id"}]))
        .unwrap();
        make(&dir, &blog, &post, &opts())
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap();
    }
}

/// `models` with `mk_book` renamed to `mk_volume` and `mk_author` to `mk_writer`.
fn renamed_models() -> SchemaSnapshot {
    let mut m = models(json!({"min": 0, "max": 9}));
    m.tables[0].name = "mk_writer".into();
    m.tables[1].name = "mk_volume".into();
    m.tables[1].fields[1].fk.as_mut().unwrap().to = "mk_writer".into();
    m
}

/// A table that goes while one with its columns comes is a rename
/// question, never a silent drop of its rows.
#[test]
fn a_renamed_table_needs_rename_or_no_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make(&dir, &dir, &models(json!({"min": 0, "max": 9})), &opts())
        .unwrap()
        .unwrap();
    let m = renamed_models();
    let e = make(&dir, &dir, &m, &opts()).unwrap_err();
    assert_eq!(e.code, Code::Rename, "{e}");
    assert!(e.msg.contains("--rename mk_author:mk_writer"), "{e}");
    let mut o = opts();
    o.table_renames = vec![("mk_nope".into(), "mk_writer".into())];
    assert_eq!(make(&dir, &dir, &m, &o).unwrap_err().code, Code::Rename);
    let dry = MakeOptions {
        no_rename: true,
        dry_run: true,
        ..opts()
    };
    let made = make(&dir, &dir, &m, &dry).unwrap().unwrap();
    assert!(
        made.lines.iter().any(|l| l == "- drop_table mk_book"),
        "{:?}",
        made.lines
    );
    o.table_renames = vec![
        ("mk_author".into(), "mk_writer".into()),
        ("mk_book".into(), "mk_volume".into()),
    ];
    let made = make(&dir, &dir, &m, &o)
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap();
    assert_eq!(ops_of(&made.path), ["rename_table", "rename_table"]);
    // The chain keeps the names the tables were created with.
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
}

/// After a hand-written `rename_table`, the pkey, unique, check and FK keep
/// their first names: the models match, with no internal error.
#[test]
fn a_hand_written_rename_table_matches_the_models() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let first = make(&dir, &dir, &models(json!({"min": 0, "max": 9})), &opts())
        .unwrap()
        .unwrap();
    let parent = first.path.file_stem().unwrap().to_str().unwrap().to_owned();
    fs::write(
        dir.join("0002_rename.json"),
        serde_json::to_string_pretty(&json!({"engine": 2, "format": 1, "id": "0002_rename",
            "app": "project", "target": "tenant", "parents": [parent], "operations": [
            {"op": "rename_table", "v": 1, "from": "mk_author", "to": "mk_writer"},
            {"op": "rename_table", "v": 1, "from": "mk_book", "to": "mk_volume"}]}))
        .unwrap(),
    )
    .unwrap();
    let m = renamed_models();
    assert!(make(&dir, &dir, &m, &opts())
        .unwrap_or_else(|e| panic!("{e}"))
        .is_none());
}

/// Plain `make` diffs the project app only: a table another app's chain
/// owns stays that app's, so `check` passes on a two-app project.
#[test]
fn plain_make_leaves_another_apps_tables_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let tags = tmp.path().join("tags/migrations");
    let tag = |extra: Vec<Value>| -> SchemaSnapshot {
        let mut tables = vec![json!({"name": "mk_tag", "model": "MkTag", "fields": [id()]})];
        tables.extend(extra);
        serde_json::from_value(json!({"tables": tables})).unwrap()
    };
    make(&dir, &tags, &tag(vec![]), &opts()).unwrap().unwrap();
    let all = tag(vec![
        json!({"name": "mk_post", "model": "MkPost", "fields": [id()]}),
    ]);
    let made = make(&dir, &dir, &all, &opts())
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap();
    assert_eq!(ops_of(&made.path), ["create_table"]);
    assert!(
        made.lines.iter().all(|l| !l.contains("mk_tag")),
        "{:?}",
        made.lines
    );
    assert!(make(&dir, &dir, &all, &opts()).unwrap().is_none());
}

/// The owner of `mk_taggables`, a `generic_m2m` pivot to `mk_gtag`.
const MK_GPOST: &ModelSchema = &{
    const FIELDS: &[FieldSchema] = &[{
        let mut f = FieldSchema::new("id", "id", crate::core::FieldType::I64);
        f.primary_key = true;
        f
    }];
    let mut s = ModelSchema::new("MkGpost", "mk_gpost");
    s.fields = FIELDS;
    s
};

crate::core::inventory::submit! {
    crate::core::GenericM2MEntry::new(MK_GPOST, "mk_taggables", "taggable_id", "taggable_type")
        .related("tag_id", Some("mk_gtag"))
        .auto_create(true)
}

/// A `generic_m2m` pivot is made with its owner: the three columns are the
/// key, the related end cascades, and dropping the owner drops it.
#[test]
fn a_generic_m2m_pivot_is_made_with_its_owner() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let tables = |owner: bool| -> SchemaSnapshot {
        let mut t = vec![json!({"name": "mk_gtag", "model": "MkGtag", "fields": [id()]})];
        if owner {
            t.push(json!({"name": "mk_gpost", "model": "MkGpost", "fields": [id()]}));
        }
        serde_json::from_value(json!({"tables": t})).unwrap()
    };
    let made = make(&dir, &dir, &tables(true), &opts()).unwrap().unwrap();
    let text = fs::read_to_string(&made.path).unwrap();
    assert!(text.contains("\"mk_taggables\""), "{text}");
    let state = load::replay(&load::load_project(&dir).unwrap())
        .unwrap()
        .states
        .remove(&Target::Tenant)
        .unwrap();
    let p = state.tables.get("mk_taggables").expect("the pivot");
    let pk: Vec<&str> = p.primary_key().collect();
    assert_eq!(pk, ["taggable_id", "taggable_type", "tag_id"]);
    assert_eq!(p.fks.len(), 1, "{:?}", p.fks);
    assert_eq!(
        (p.fks[0].to.as_str(), p.fks[0].on_delete),
        ("mk_gtag", OnDelete::Cascade)
    );
    assert!(make(&dir, &dir, &tables(true), &opts()).unwrap().is_none());
    let made = make(&dir, &dir, &tables(false), &opts()).unwrap().unwrap();
    let text = fs::read_to_string(&made.path).unwrap();
    assert!(text.contains("\"mk_taggables\""), "{text}");
    assert!(ops_of(&made.path).iter().all(|o| o == "drop_table"));
}

/// `mk_far` on `far`, `mk_near` on `near`, and `mk_gone` in `data_warehouse`
/// when `gone`: each `None` is the own schema.
fn placed(far: Option<&str>, near: Option<&str>, gone: bool) -> SchemaSnapshot {
    let table = |name: &str, model: &str, schema: Option<&str>| {
        let mut t = json!({"name": name, "model": model, "fields": [id()]});
        if let Some(s) = schema {
            t["schema"] = json!(s);
        }
        t
    };
    let mut tables = vec![
        table("mk_far", "MkFar", far),
        table("mk_near", "MkNear", near),
    ];
    if gone {
        tables.push(table("mk_gone", "MkGone", Some("data_warehouse")));
    }
    serde_json::from_value(json!({ "tables": tables })).unwrap()
}

fn read_json(p: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap()
}

/// Every file `paths` names is format 1 and every op in it (nested too) v 1.
fn assert_format_1(paths: &[PathBuf]) {
    fn ops_v1(ops: &Value, at: &str) {
        for op in ops.as_array().into_iter().flatten() {
            assert_eq!(op["v"], 1, "{at}: {op}");
            for key in ["state", "ops"] {
                if let Some(nested) = op.get(key) {
                    ops_v1(nested, at);
                }
            }
        }
    }
    assert!(!paths.is_empty());
    for p in paths {
        let v = read_json(p);
        let at = p.display().to_string();
        assert_eq!(v["format"], 1, "{at}");
        ops_v1(&v["operations"], &at);
    }
}

/// A placed model writes its logical `schema` on `create_table` (op v 2,
/// file format 1); a move is a contract `move_table` and the drop of a
/// placed table keeps the schema in `was` (both v 2, file format 2).
#[test]
fn placed_models_write_their_schema_and_moves() {
    #[cfg(feature = "tenancy")]
    let _norule = test_rule::LOCK.blocking_lock();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let first = placed(Some("data_warehouse"), None, true);
    let made = make(&dir, &dir, &first, &opts()).unwrap().unwrap();
    let v = read_json(&made.path);
    assert_eq!(v["format"], 1);
    let ops = v["operations"].as_array().unwrap();
    let by_table = |name: &str| {
        ops.iter()
            .find(|o| o["table"]["name"] == name)
            .unwrap_or_else(|| panic!("{name}: {v:#}"))
    };
    let far = by_table("mk_far");
    assert_eq!(
        (&far["v"], &far["table"]["schema"]),
        (&json!(2), &json!("data_warehouse"))
    );
    let near = by_table("mk_near");
    assert_eq!(near["v"], 1);
    // `None` is left out, never written as `null`.
    assert!(near["table"].get("schema").is_none(), "{near}");
    assert!(make(&dir, &dir, &first, &opts()).unwrap().is_none());

    // `mk_near` moves in, `mk_gone` goes.
    let second = placed(Some("data_warehouse"), Some("data_warehouse"), false);
    let made = make(&dir, &dir, &second, &opts()).unwrap().unwrap();
    let v = read_json(&made.path);
    assert_eq!(
        (&v["format"], &v["phase"]),
        (&json!(2), &json!("contract")),
        "{v:#}"
    );
    assert_eq!(ops_of(&made.path), ["drop_table", "move_table"]);
    let (drop, mv) = (&v["operations"][0], &v["operations"][1]);
    assert_eq!(
        (&drop["v"], &drop["was"]["schema"]),
        (&json!(2), &json!("data_warehouse"))
    );
    assert_eq!(
        mv,
        &json!({"op": "move_table", "v": 2, "table": "mk_near", "from": null,
                "to": "data_warehouse"})
    );
    assert!(made
        .lines
        .iter()
        .any(|l| l.contains("move_table mk_near: own -> data_warehouse")));
    assert!(make(&dir, &dir, &second, &opts()).unwrap().is_none());

    // And back to the own schema.
    let third = placed(Some("data_warehouse"), None, false);
    let made = make(&dir, &dir, &third, &opts()).unwrap().unwrap();
    assert_eq!(
        read_json(&made.path)["operations"][0],
        json!({"op": "move_table", "v": 2, "table": "mk_near", "from": "data_warehouse",
               "to": null})
    );
    load::load_project(&dir).unwrap();
}

/// make, `--data-rust`, merge, squash and adopt over models with no
/// schema write format 1 and op v 1, as every release before.
#[test]
fn writers_stamp_format_1_without_a_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("src/migrations");
    let one = make(&dir, &dir, &models(json!({"min": 0, "max": 9})), &opts())
        .unwrap()
        .unwrap();
    let rust = make_data_rust(&dir, &dir, "fill_rank", &["mk_author".to_owned()], &[]).unwrap();
    let squashed = squash::squash(&dir, &dir, "project", "0001_initial", "0002_fill_rank").unwrap();
    assert_format_1(&[one.path, rust.path, squashed]);

    // Two leaves, merged.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let base = make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    for (id, table) in [("0002_a", "mk_author"), ("0002_b", "mk_book")] {
        let body = json!({"engine": 2, "format": 1, "id": id, "app": "project",
            "target": "tenant", "parents": ["0001_initial"], "operations": [
                {"op": "add_column", "v": 1, "table": table,
                 "column": {"column": "note", "ty": "string", "nullable": true}}]});
        fs::write(dir.join(format!("{id}.json")), body.to_string()).unwrap();
    }
    let merged = super::super::merge::merge(&dir, &dir).unwrap();
    assert_format_1(&[base.path, merged]);

    // An engine v1 chain, adopted.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make::make_migrations_from(&dir, &models(json!({})), None).unwrap();
    let report = adopt::adopt(&dir, Backend::Postgres).unwrap();
    assert_format_1(&report.written);
}

/// A squash checkpoint over placed tables keeps each `schema`: format 2.
#[test]
fn a_squash_keeps_the_schema_in_a_format_2_checkpoint() {
    #[cfg(feature = "tenancy")]
    let _norule = test_rule::LOCK.blocking_lock();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let m = placed(Some("data_warehouse"), None, false);
    make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    let m = placed(Some("data_warehouse"), Some("data_warehouse"), false);
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    let to = made.path.file_stem().unwrap().to_str().unwrap();
    let path = squash::squash(&dir, &dir, "project", "0001_initial", to).unwrap();
    let v = read_json(&path);
    assert_eq!(v["format"], 2, "{v:#}");
    for t in ["mk_far", "mk_near"] {
        assert_eq!(v["state"]["tables"][t]["schema"], "data_warehouse", "{v:#}");
    }
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
}

/// With a rule installed, make refuses a placed tenant model the rule
/// cannot serve: a logical name it lacks, a managed model on a shared
/// name, an FK into a table on one.
#[cfg(feature = "tenancy")]
#[tokio::test]
async fn make_refuses_what_the_schema_alias_rule_cannot_serve() {
    use crate::sql::schema_alias::NoTenant;
    use crate::sql::schema_alias::SchemaAliasRule;
    let rule = SchemaAliasRule::new(
        r"(?P<p>t_[a-z]+)",
        NoTenant::Logical,
        [("data_warehouse", "{p}_dw"), ("reference", "ref_data")],
    )
    .unwrap();
    let _rule = test_rule::install(rule).await;
    let snap = |tables: Value| -> SchemaSnapshot {
        serde_json::from_value(json!({ "tables": tables })).unwrap()
    };
    let refused = |m: &SchemaSnapshot, what: &str| {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        let e = make(&dir, &dir, m, &opts()).unwrap_err();
        assert_eq!(e.code, Code::AliasRule, "{what}: {e}");
        assert!(!dir.exists(), "{what}: nothing is written");
        e.msg
    };
    let ref_table = json!({"name": "mk_ref", "model": "MkRef", "fields": [id()],
                           "schema": "reference"});
    let msg = refused(&snap(json!([ref_table.clone()])), "managed on shared");
    assert!(
        msg.contains("mk_ref") && msg.contains("managed = false"),
        "{msg}"
    );
    let child = json!({"name": "mk_child", "model": "MkChild", "fields": [id(),
        field("ref_id", "i64", json!({"fk": {"kind": "fk", "to": "mk_ref", "on": "id"}}))]});
    let msg = refused(&snap(json!([child, ref_table])), "fk into shared");
    assert!(msg.contains("FK into `mk_ref`"), "{msg}");
    let lacking = json!({"name": "mk_x", "model": "MkX", "fields": [id()], "schema": "nope"});
    let msg = refused(&snap(json!([lacking])), "lacking");
    assert!(msg.contains("lacks"), "{msg}");
    // A per-tenant name is fine.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let m = placed(Some("data_warehouse"), None, false);
    make(&dir, &dir, &m, &opts()).unwrap().unwrap();
}

/// Under tenancy with no rule, make refuses a placed tenant model: every
/// tenant would share one literal schema. Without tenancy it is that schema.
#[cfg(feature = "tenancy")]
#[tokio::test]
async fn make_under_tenancy_refuses_a_placed_model_without_a_rule() {
    let _norule = test_rule::LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let m = placed(Some("data_warehouse"), None, false);
    let tenancy = MakeOptions {
        tenancy: true,
        ..opts()
    };
    let e = make(&dir, &dir, &m, &tenancy).unwrap_err();
    assert_eq!(e.code, Code::AliasRule, "{e}");
    assert!(
        e.msg.contains("mk_far") && e.msg.contains("[tenancy.schema_aliases]"),
        "{e}"
    );
    assert!(!dir.exists(), "nothing is written");
    make(&dir, &dir, &m, &opts()).unwrap().unwrap();
}

/// The 0.95.0 placed fixture replays, through its squash and through the
/// chain it replaces: `fmt_fact` and `fmt_moved` in `data_warehouse`,
/// `fmt_gone` dropped.
#[test]
fn the_0_95_placed_fixture_replays() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/formats/v0.95.0/v2");
    let tmp = tempfile::tempdir().unwrap();
    let chain = tmp.path().join("migrations");
    fs::create_dir_all(&chain).unwrap();
    for f in ["0001_initial.json", "0002_moved.json"] {
        fs::copy(dir.join(f), chain.join(f)).unwrap();
    }
    for d in [&dir, &chain] {
        let project = load::load_project(d).unwrap();
        let mut states = load::replay(&project).unwrap().states;
        let st = states.remove(&Target::Tenant).unwrap();
        let schema = |t: &str| st.tables[t].schema.clone();
        assert_eq!(
            schema("fmt_fact").as_deref(),
            Some("data_warehouse"),
            "{d:?}"
        );
        assert_eq!(
            schema("fmt_moved").as_deref(),
            Some("data_warehouse"),
            "{d:?}"
        );
        assert_eq!(schema("fmt_author"), None, "{d:?}");
        assert!(!st.tables.contains_key("fmt_gone"), "{d:?}");
    }
}

/// A case-insensitive column brings its PG extension in an `every_database`
/// file, which runs first on every database; once, and not for MySQL alone.
#[test]
fn a_citext_column_writes_its_extension() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let m: SchemaSnapshot = serde_json::from_value(json!({"tables": [
        {"name": "mk_ci", "model": "MkCi", "fields": [id(),
            field("email", "string", json!({"max_length": 100, "case_insensitive": true}))]}]}))
    .unwrap();
    let mysql = MakeOptions {
        backends: vec![Backend::Mysql],
        dry_run: true,
        ..MakeOptions::default()
    };
    let made = make(&dir, &dir, &m, &mysql).unwrap().unwrap();
    assert_eq!(made.written.len(), 1, "no extension for MySQL: {made:?}");
    let made = make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    let ext = made
        .written
        .iter()
        .find(|p| p.ends_with("0002_citext.json"))
        .unwrap_or_else(|| panic!("{made:?}"));
    let v: Value = serde_json::from_str(&fs::read_to_string(ext).unwrap()).unwrap();
    assert_eq!(v["target"], "every_database");
    assert_eq!(
        v["operations"],
        json!([{"op": "create_extension", "v": 1, "name": "citext",
                "skipped_on": ["mysql", "sqlite"]}])
    );
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none(), "once");
}

/// Under tenancy, citext in the registry chain does not reach a
/// database-mode tenant: the `every_database` file is still written.
#[test]
fn a_registry_extension_does_not_cover_every_database() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    let reg = json!({"engine": 2, "format": 1, "id": "0001_ext", "app": "project",
        "target": "registry", "parents": [], "operations": [{"op": "create_extension", "v": 1,
        "name": "citext", "skipped_on": ["mysql", "sqlite"]}]});
    fs::write(dir.join("0001_ext.json"), reg.to_string()).unwrap();
    let m: SchemaSnapshot = serde_json::from_value(json!({"tables": [
        {"name": "mk_ci2", "model": "MkCi2", "fields": [id(),
            field("email", "string", json!({"max_length": 100, "case_insensitive": true}))]}]}))
    .unwrap();
    let o = MakeOptions {
        tenancy: true,
        ..opts()
    };
    let made = make(&dir, &dir, &m, &o).unwrap().unwrap();
    assert!(
        made.written
            .iter()
            .any(|p| p.to_string_lossy().ends_with("_citext.json")),
        "{made:?}"
    );
}

/// `make` lists the models it read by app and warns on an app with none.
#[test]
fn make_reports_the_models_it_saw_and_warns_on_an_app_with_none() {
    let mut seen = BTreeMap::new();
    seen.insert(Some("blog"), vec!["Comment", "Post"]);
    seen.insert(None, vec!["Thing"]);
    let lines = seen_report(&seen, &["blog".to_owned(), "shop".to_owned()]);
    assert_eq!(
        lines[..3],
        [
            "Models seen (3):",
            "  (no app): Thing",
            "  blog: Comment, Post"
        ]
    );
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(
        lines[3].starts_with("warning: app `shop` has no registered models"),
        "{lines:?}"
    );
    assert_eq!(seen_report(&BTreeMap::new(), &[]), ["Models seen: none"]);
}

/// The models plus a NOT NULL `mk_book.pages` of type `ty`, over a chain
/// that has the tables already.
fn with_pages(ty: &str, extra: Value) -> (tempfile::TempDir, PathBuf, SchemaSnapshot) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    let mut m = models(json!({}));
    let mut f = field("pages", ty, json!({"nullable": false}));
    if let Value::Object(x) = extra {
        for (k, v) in x {
            f[k] = v;
        }
    }
    m.tables[1].fields.push(serde_json::from_value(f).unwrap());
    (tmp, dir, m)
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    files
}

/// `--fill` stays the column's default until the contract file drops it,
/// so code that leaves the column out keeps inserting in between.
#[test]
fn a_fill_stays_a_default_until_the_contract_file() {
    let (_tmp, dir, m) = with_pages("i32", json!({}));
    let mut o = opts();
    o.fills.insert("mk_book.pages".into(), "7".into());
    let made = make(&dir, &dir, &m, &o).unwrap().unwrap();
    let files = files_in(&dir);
    assert_eq!(files.len(), 3, "{files:?}");
    let expand = read_json(&made.path);
    assert!(expand.get("phase").is_none(), "{expand}");
    let add = &expand["operations"][0];
    assert_eq!(add["op"], "add_column");
    assert_eq!(add["column"]["default"], "7", "{add}");
    assert!(add.get("fill").is_none(), "{add}");
    let contract = read_json(&files[2]);
    assert_eq!(contract["phase"], "contract");
    assert_eq!(
        contract["operations"],
        json!([{"op": "alter_column", "v": 1, "table": "mk_book", "column": "pages",
            "changes": {"default": {"from": "7", "to": null}}}]),
        "{contract}"
    );
    load::load_project(&dir).unwrap();
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
}

/// A boolean fill is the typed default, so MySQL and SQLite write 1 and 0.
#[test]
fn a_boolean_fill_is_the_typed_default() {
    let (_tmp, dir, m) = with_pages("bool", json!({}));
    let mut o = opts();
    o.fills.insert("mk_book.pages".into(), "TRUE".into());
    let made = make(&dir, &dir, &m, &o).unwrap().unwrap();
    let add = &read_json(&made.path)["operations"][0];
    assert_eq!(add["column"]["portable_default"], "true", "{add}");
    assert!(add["column"].get("default").is_none(), "{add}");
    let contract = read_json(&files_in(&dir)[2]);
    assert_eq!(
        contract["operations"][0]["changes"],
        json!({"portable_default": {"from": "true", "to": null}})
    );
}

/// `--no-split`, or SQLite alone (a default drop is a rebuild there),
/// keeps the one-step `fill`.
#[test]
fn no_split_or_sqlite_alone_keeps_the_one_step_fill() {
    for o in [
        MakeOptions {
            no_split: true,
            ..opts()
        },
        MakeOptions {
            backends: vec![Backend::Sqlite],
            ..opts()
        },
    ] {
        let (_tmp, dir, m) = with_pages("i32", json!({}));
        let mut o = o;
        o.fills.insert("mk_book.pages".into(), "7".into());
        let made = make(&dir, &dir, &m, &o).unwrap().unwrap();
        assert_eq!(files_in(&dir).len(), 2);
        let add = &read_json(&made.path)["operations"][0];
        assert_eq!(add["fill"], "7", "{add}");
        assert!(add["column"].get("default").is_none(), "{add}");
    }
}

/// A fill that cannot be a default everywhere is refused, never written
/// as a one-step fill behind the user's back.
#[test]
fn a_fill_that_cannot_be_a_default_is_refused_with_the_fix() {
    for (ty, extra, fill, why) in [
        ("i32", json!({}), "length(name)", "not an integer"),
        ("string", json!({"max_length": 20}), r"'a\b'", "backslash"),
        ("string", json!({}), "'x'", "copies the whole table"),
    ] {
        let (_tmp, dir, m) = with_pages(ty, extra);
        let mut o = opts();
        o.fills.insert("mk_book.pages".into(), fill.into());
        let e = make(&dir, &dir, &m, &o).unwrap_err();
        assert_eq!(e.code, Code::Fill, "{e}");
        let msg = e.to_string();
        assert!(msg.contains(why) && msg.contains("--no-split"), "{msg}");
        assert_eq!(files_in(&dir).len(), 1, "nothing written");
    }
}

/// A change `make` cannot split refuses a fill, not a one-file plan
/// that drops the default at once.
#[test]
fn a_fill_in_a_change_that_cannot_split_is_refused() {
    let (_tmp, dir, mut m) = with_pages("i32", json!({}));
    let email = m.tables[0]
        .fields
        .iter_mut()
        .find(|f| f.column == "email")
        .unwrap();
    email.name = "mail".into();
    email.column = "mail".into();
    let mut o = opts();
    o.renames
        .push(("mk_author".into(), "email".into(), "mail".into()));
    o.fills.insert("mk_book.pages".into(), "7".into());
    let e = make(&dir, &dir, &m, &o).unwrap_err();
    assert_eq!(e.code, Code::Fill, "{e}");
    assert!(e.to_string().contains("cannot be split"), "{e}");
    assert_eq!(files_in(&dir).len(), 1, "nothing written");
}

/// `--fill` on a nullable or defaulted column fills the rows already there
/// in one file: no old writer needs the temporary default, so its removal
/// waits for no contract file, on any backend set.
#[test]
fn a_fill_on_a_nullable_or_defaulted_column_is_one_file() {
    for (extra, to) in [
        (json!({"nullable": true}), Value::Null),
        (json!({"default": "3"}), json!("3")),
    ] {
        for o in [
            opts(),
            MakeOptions {
                no_split: true,
                ..opts()
            },
            MakeOptions {
                backends: vec![Backend::Sqlite],
                ..opts()
            },
        ] {
            let (_tmp, dir, m) = with_pages("i32", extra.clone());
            let mut o = o;
            o.fills.insert("mk_book.pages".into(), "7".into());
            let made = make(&dir, &dir, &m, &o).unwrap_or_else(|e| panic!("{extra}: {e}"));
            let made = made.unwrap();
            assert_eq!(files_in(&dir).len(), 2, "{extra}: no contract file");
            let file = read_json(&made.path);
            assert!(file.get("phase").is_none(), "{file}");
            assert_eq!(ops_of(&made.path), ["add_column", "alter_column"], "{file}");
            let add = &file["operations"][0];
            assert_eq!(add["column"]["default"], "7", "{add}");
            assert!(add.get("fill").is_none(), "{add}");
            assert_eq!(
                file["operations"][1]["changes"]["default"],
                json!({"from": "7", "to": to}),
                "{file}"
            );
            load::load_project(&dir).unwrap();
            assert!(make(&dir, &dir, &m, &opts()).unwrap().is_none());
        }
    }
}

/// A split that fails names every required column whose fill waits.
#[test]
fn a_fill_that_cannot_split_names_every_required_column() {
    let (_tmp, dir, mut m) = with_pages("i32", json!({}));
    let more: FieldSnapshot =
        serde_json::from_value(field("rank2", "i32", json!({"nullable": false}))).unwrap();
    m.tables[1].fields.push(more);
    let email = m.tables[0]
        .fields
        .iter_mut()
        .find(|f| f.column == "email")
        .unwrap();
    email.name = "mail".into();
    email.column = "mail".into();
    let mut o = opts();
    o.renames
        .push(("mk_author".into(), "email".into(), "mail".into()));
    o.fills.insert("mk_book.pages".into(), "7".into());
    o.fills.insert("mk_book.rank2".into(), "1".into());
    let e = make(&dir, &dir, &m, &o).unwrap_err();
    assert_eq!(e.code, Code::Fill, "{e}");
    assert!(
        e.msg.contains("mk_book.pages") && e.msg.contains("mk_book.rank2"),
        "{e}"
    );
}

/// A fill that is no literal on a nullable column cannot be a temporary
/// default; the error points at a backfill, not at `--no-split`.
#[test]
fn a_non_literal_fill_on_a_nullable_column_is_refused() {
    let (_tmp, dir, m) = with_pages("i32", json!({"nullable": true}));
    let mut o = opts();
    o.fills
        .insert("mk_book.pages".into(), "length(name)".into());
    let e = make(&dir, &dir, &m, &o).unwrap_err();
    assert_eq!(e.code, Code::Fill, "{e}");
    assert!(
        e.msg.contains("not an integer")
            && e.msg.contains("data_sql")
            && !e.msg.contains("--no-split"),
        "{e}"
    );
    assert_eq!(files_in(&dir).len(), 1, "nothing written");
}

/// A fill on a column whose model default is typed (`now()`, JSON) is the
/// only default while it fills: the typed one would win otherwise.
#[test]
fn a_fill_replaces_a_typed_model_default_until_it_ends() {
    for (ty, default, fill, backends) in [
        ("date", "now()", "'2020-01-01'", opts().backends),
        (
            "json",
            "'{}'::jsonb",
            "'[1]'",
            vec![Backend::Postgres, Backend::Sqlite],
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        let o = MakeOptions { backends, ..opts() };
        make(&dir, &dir, &models(json!({})), &o).unwrap().unwrap();
        let mut m = models(json!({}));
        let f: FieldSnapshot = serde_json::from_value(field(
            "d",
            ty,
            json!({"nullable": false, "default": default}),
        ))
        .unwrap();
        m.tables[1].fields.push(f);
        let mut o = o;
        o.fills.insert("mk_book.d".into(), fill.into());
        let made = make(&dir, &dir, &m, &o)
            .unwrap_or_else(|e| panic!("{ty}: {e}"))
            .unwrap();
        let file = read_json(&made.path);
        let add = &file["operations"][0]["column"];
        assert_eq!(add["default"], fill, "{ty}: {file}");
        assert!(add.get("portable_default").is_none(), "{ty}: {file}");
        let changes = &file["operations"][1]["changes"];
        assert_eq!(changes["default"]["to"], Value::Null, "{ty}: {file}");
        assert!(
            changes["portable_default"]["to"].is_string(),
            "{ty}: {file}"
        );
        assert!(make(&dir, &dir, &m, &opts_for_check(&o)).unwrap().is_none());
    }
}

fn opts_for_check(o: &MakeOptions) -> MakeOptions {
    MakeOptions {
        backends: o.backends.clone(),
        ..opts()
    }
}

/// A generated column on an existing table needs no fill, and takes none.
#[test]
fn a_generated_column_takes_no_fill() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    let mut m = models(json!({}));
    let extra: FieldSnapshot = serde_json::from_value(field(
        "twice",
        "i32",
        json!({"nullable": false, "generated_as": "id * 2"}),
    ))
    .unwrap();
    m.tables[1].fields.push(extra);
    let mut o = opts();
    o.fills.insert("mk_book.twice".into(), "0".into());
    let e = make(&dir, &dir, &m, &o).unwrap_err();
    assert_eq!(e.code, Code::Fill, "{e}");
    assert!(e.to_string().contains("generated column"), "{e}");
    assert!(make(&dir, &dir, &m, &opts()).unwrap().is_some());
}

/// A partial index does not serve an FK, as replay says: `make` writes one
/// that does.
#[test]
fn a_partial_index_does_not_cover_an_fk() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    let mut m = models(json!({}));
    m.indexes = serde_json::from_value(json!([{"name": "mk_book_some", "table": "mk_book",
        "columns": ["author_id"], "unique": false, "method": "btree",
        "where_clause": "author_id > 10"}]))
    .unwrap();
    make(&dir, &dir, &m, &opts()).unwrap().unwrap();
    let p = load::load_project(&dir).unwrap();
    let book = &load::replay(&p).unwrap().states[&Target::Tenant].tables["mk_book"];
    assert!(
        book.indexes
            .iter()
            .any(|i| i.name == "mk_book_author_id_idx"),
        "{book:?}"
    );
}

/// A table a `state_only` op makes belongs to the app that wrote the file:
/// another app's `make` leaves it alone.
#[test]
fn a_nested_create_table_is_owned() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    let nested = |op: Value| {
        json!({"engine": 2, "format": 1, "id": "0001_n", "app": "project", "target": "tenant",
            "parents": [], "operations": [op]})
    };
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "mk_nested",
        "scope": "tenant", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}});
    for op in [
        json!({"op": "state_only", "v": 1, "reason": "made by hand", "ops": [create]}),
        json!({"op": "raw_sql", "v": 1, "id": "by_hand", "up": {"any": "SELECT 1"},
            "state": [create]}),
    ] {
        fs::write(dir.join("0001_n.json"), nested(op).to_string()).unwrap();
        let p = load::load_project(&dir).unwrap();
        let owned = load::owned_tables(&p.files).unwrap();
        assert!(owned.contains("mk_nested"), "{owned:?}");
    }
}

/// A stub that is there already is refused before the migration file is
/// written, and a registry file's number is taken too.
#[test]
fn make_data_rust_writes_all_or_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("src/migrations");
    make(&dir, &dir, &models(json!({})), &opts())
        .unwrap()
        .unwrap();
    let reg = json!({"engine": 2, "format": 1, "id": "0002_reg", "app": "project",
        "target": "registry", "parents": [], "operations": [{"op": "create_table", "v": 1,
        "table": {"name": "mk_reg", "scope": "registry", "fields": [
            {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
    fs::write(dir.join("0002_reg.json"), reg.to_string()).unwrap();
    let read = ["mk_author".to_owned()];
    let steps = tmp.path().join("src/data_steps");
    fs::create_dir_all(&steps).unwrap();
    fs::write(steps.join("fill_rank.rs"), "// mine").unwrap();
    make_data_rust(&dir, &dir, "fill_rank", &read, &[]).unwrap_err();
    assert!(!dir.join("0003_fill_rank.json").exists());
    assert_eq!(
        fs::read_to_string(steps.join("fill_rank.rs")).unwrap(),
        "// mine"
    );
    let made = make_data_rust(&dir, &dir, "fill_name", &read, &[]).unwrap();
    assert!(
        made.path.ends_with("0003_fill_name.json"),
        "{:?}",
        made.path
    );
}
