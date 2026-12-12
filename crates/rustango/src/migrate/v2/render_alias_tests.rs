//! Goldens for tables the rule places in another schema, rendered for one
//! database run (`data_warehouse = acme_dw`, own `acme`) with no pool. PG
//! and MySQL take them; SQLite refuses the file.

use std::path::PathBuf;

use serde_json::{json, Value};

use super::format::{decode, File};
use super::render::{golden, render_file, Expect, Place, TableRef, Unit};
use super::render_tests::CTX;
use super::state::{Backend, State};
use super::{Code, LoadError};
use crate::migrate::places::Placement;
use crate::sql::SchemaNames;

fn placement() -> Placement {
    let names = SchemaNames::mapped("acme", [("data_warehouse", "acme_dw")]).unwrap();
    Placement::for_test(names, "acme")
}

fn file(ops: &Value) -> File {
    let moves = ops
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["op"] == "move_table");
    decode(
        &json!({"engine": 2, "format": if moves { 2 } else { 1 }, "id": "0001_case",
                "app": "project", "target": "tenant", "operations": ops}),
        "case.json",
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

fn render(
    p: &Placement,
    state: &State,
    ops: &Value,
    b: Backend,
) -> Result<(Vec<Unit>, State), LoadError> {
    render_file(state, &file(ops), "case.json", &CTX, b, Place::Run(p))
}

fn col(name: &str, ty: &str) -> Value {
    json!({"column": name, "ty": ty, "nullable": true})
}

fn id() -> Value {
    json!({"column": "id", "ty": "i64", "primary_key": true, "auto": true, "nullable": false})
}

/// `name` in `schema` (`None`: the own one), with an id, `n` and `rest`.
fn table(name: &str, schema: Option<&str>, rest: Value) -> Value {
    let mut op = json!({"op": "create_table", "v": 1,
        "table": {"name": name, "scope": "tenant", "fields": [id(), col("n", "i32")]}});
    if let Some(s) = schema {
        op["v"] = json!(2);
        op["table"]["schema"] = json!(s);
    }
    if let Value::Object(m) = rest {
        for (k, v) in m {
            op[k] = v;
        }
    }
    op
}

fn far(rest: Value) -> Value {
    table("al_far", Some("data_warehouse"), rest)
}

fn fk_to(to: &str) -> Value {
    json!({"to": to, "on": "id", "name": format!("al_fk_{to}")})
}

/// `(name, setup, ops)`.
fn cases() -> Vec<(&'static str, Value, Value)> {
    let ix = json!({"indexes": [{"name": "al_far_n_idx", "columns": ["n"]}]});
    vec![
        (
            "create",
            json!([]),
            json!([far(json!({
                "indexes": [{"name": "al_far_n_idx", "columns": ["n"]}],
                "checks": [{"name": "al_far_n_pos", "expr": "n > 0"}]
            }))]),
        ),
        (
            // PG renames the key and sequence in the table's schema.
            "rename",
            json!([far(ix.clone())]),
            json!([{"op": "rename_table", "v": 1, "from": "al_far", "to": "al_far2"}]),
        ),
        (
            "index",
            json!([far(ix.clone())]),
            json!([
                {"op": "add_index", "v": 1, "table": "al_far", "name": "al_far_id_n",
                 "columns": ["id", "n"]},
                {"op": "rename_index", "v": 1, "table": "al_far", "from": "al_far_n_idx",
                 "to": "al_far_n_idx2"},
                {"op": "drop_index", "v": 1, "table": "al_far", "name": "al_far_id_n",
                 "was": {"name": "al_far_id_n", "columns": ["id", "n"]}}
            ]),
        ),
        (
            "add_column",
            json!([far(json!({}))]),
            json!([{"op": "add_column", "v": 1, "table": "al_far", "column": col("m", "i32")}]),
        ),
        (
            // Both ways: into the sibling, then back to the own schema.
            "move",
            json!([table("al_near", None, ix.clone())]),
            json!([
                {"op": "move_table", "v": 2, "table": "al_near", "from": null,
                 "to": "data_warehouse"},
                {"op": "move_table", "v": 2, "table": "al_near", "from": "data_warehouse",
                 "to": null}
            ]),
        ),
        (
            // A sibling child of an own parent, then an own child of a sibling parent.
            "fk",
            json!([table("al_near", None, json!({}))]),
            json!([
                {"op": "create_table", "v": 2, "table": {"name": "al_far", "scope": "tenant",
                 "schema": "data_warehouse", "fields": [id(),
                    {"column": "near_id", "ty": "i64", "nullable": true, "fk": fk_to("al_near")}]},
                 "indexes": [{"name": "al_far_near_idx", "columns": ["near_id"]}]},
                {"op": "add_column", "v": 1, "table": "al_near", "column": col("far_id", "i64")},
                {"op": "add_index", "v": 1, "table": "al_near", "name": "al_near_far_idx",
                 "columns": ["far_id"]},
                {"op": "add_fk", "v": 1, "table": "al_near", "column": "far_id",
                 "fk": fk_to("al_far")}
            ]),
        ),
    ]
}

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/goldens/migrate_v2/aliased")
}

fn render_case(p: &Placement, setup: &Value, ops: &Value, b: Backend) -> Result<String, String> {
    let (_, s0) = render(p, &State::default(), setup, b).map_err(|e| e.code.to_string())?;
    let (units, _) = render(p, &s0, ops, b).map_err(|e| e.code.to_string())?;
    Ok(golden(&units))
}

/// Every placed case on every backend matches its golden: physical names,
/// PG renames bare and drops qualified, MySQL renames and references
/// qualified. `MV2_BLESS=1` rewrites them.
#[test]
fn aliased_goldens_render_for_one_run() {
    let p = placement();
    let bless = std::env::var_os("MV2_BLESS").is_some();
    let mut failed = Vec::new();
    for (name, setup, ops) in cases() {
        let mut text = String::new();
        for b in Backend::ALL {
            let got = match render_case(&p, &setup, &ops, b) {
                Ok(g) => g,
                Err(code) => format!("refused {code}\n"),
            };
            text.push_str(&format!("-- {}\n{got}", b.as_str()));
        }
        let path = golden_dir().join(format!("{name}.sql"));
        if bless {
            std::fs::create_dir_all(golden_dir()).unwrap();
            std::fs::write(&path, &text).unwrap();
            continue;
        }
        let want = std::fs::read_to_string(&path)
            .unwrap_or_else(|_| panic!("missing golden {}; run with MV2_BLESS=1", path.display()));
        if want != text {
            failed.push(format!("{name}:\n--- want\n{want}--- got\n{text}"));
        }
    }
    assert!(failed.is_empty(), "goldens differ:\n{}", failed.join("\n"));
}

/// Each MySQL unit's probe names where it wrote, so a resume after the
/// names change still probes the sibling.
#[test]
fn mysql_probes_carry_the_physical_schema() {
    let p = placement();
    let (_, s0) = render(
        &p,
        &State::default(),
        &json!([far(json!({}))]),
        Backend::Mysql,
    )
    .unwrap();
    let ops = json!([
        {"op": "add_column", "v": 1, "table": "al_far", "column": col("m", "i32")},
        {"op": "add_index", "v": 1, "table": "al_far", "name": "al_far_m_idx", "columns": ["m"]}
    ]);
    let (units, _) = render(&p, &s0, &ops, Backend::Mysql).unwrap();
    let dw = Some("acme_dw".to_owned());
    for u in &units {
        let probe = u.probe.as_ref().expect("an autocommit unit has a probe");
        for e in probe {
            let at: &TableRef = match e {
                Expect::Column { table, .. } | Expect::Index { table, .. } => table,
                other => panic!("unexpected probe {other:?}"),
            };
            assert_eq!(at.schema, dw, "{e:?}");
        }
    }
    // The stored form: the schema is a key of its own, absent when own.
    let stored = serde_json::to_value(&units[0].probe).unwrap();
    assert_eq!(stored[0]["schema"], "acme_dw", "{stored}");
}

/// A placed table on SQLite, and a name the rule does not map, are refused
/// before any SQL.
#[test]
fn unmapped_and_sqlite_refuse() {
    let p = placement();
    let e = render(
        &p,
        &State::default(),
        &json!([far(json!({}))]),
        Backend::Sqlite,
    )
    .unwrap_err();
    assert_eq!(e.code, Code::Placement, "{e}");
    let other = table("al_x", Some("ledger"), json!({}));
    let e = render(&p, &State::default(), &json!([other]), Backend::Postgres).unwrap_err();
    assert_eq!(e.code, Code::AliasRule, "{e}");
}
