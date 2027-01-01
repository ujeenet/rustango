//! Merge commutation (4.5): conflicting branches are refused at load with
//! both ops named; commuting ones load.

use serde_json::{json, Value};
use std::fs;
use std::path::Path;

use super::super::load::load_project;
use super::super::Code;

fn file(id: &str, parents: &[&str], ops: Value) -> Value {
    json!({"engine": 2, "format": 1, "id": id, "app": "project", "parents": parents,
           "target": "tenant", "operations": ops})
}

fn put(dir: &Path, id: &str, v: &Value) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(format!("{id}.json")), v.to_string()).unwrap();
}

fn base(dir: &Path) {
    put(
        dir,
        "0001_t",
        &file(
            "0001_t",
            &[],
            json!([{"op": "create_table", "v": 1, "table": {"name": "t", "scope": "tenant",
                "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                           {"column": "a", "ty": "i32", "nullable": true}]}}]),
        ),
    );
}

fn add_col(c: &str) -> Value {
    json!([{"op": "add_column", "v": 1, "table": "t",
        "column": {"column": c, "ty": "i32", "nullable": true}}])
}

fn branches(dir: &Path, left: Value, right: Value) {
    base(dir);
    put(dir, "0002_l", &file("0002_l", &["0001_t"], left));
    put(dir, "0002_r", &file("0002_r", &["0001_t"], right));
    put(
        dir,
        "0003_merge",
        &file("0003_merge", &["0002_l", "0002_r"], json!([])),
    );
}

#[test]
fn commuting_branches_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    branches(&dir, add_col("b"), add_col("c"));
    load_project(&dir).unwrap();
}

#[test]
fn conflicting_branches_are_refused_with_both_ops() {
    let cases = [
        // The same column, written twice.
        (add_col("b"), add_col("b")),
        // A column dropped on one side, indexed on the other.
        (
            json!([{"op": "drop_column", "v": 1, "table": "t", "column": "a",
                "was": {"column": "a", "ty": "i32", "nullable": true}}]),
            json!([{"op": "add_index", "v": 1, "table": "t", "name": "t_a_idx", "columns": ["a"]}]),
        ),
        // A check naming a column the other side renames.
        (
            json!([{"op": "rename_column", "v": 1, "table": "t", "from": "a", "to": "z"}]),
            json!([{"op": "add_check", "v": 1, "table": "t", "name": "t_a_ck", "expr": "a > 0"}]),
        ),
        // A data step writing the table the other side alters.
        (
            json!([{"op": "data_sql", "v": 1, "id": "d_v1", "tables": {"write": ["t"]},
                "up": {"any": "UPDATE {{t:t}} SET {{c:a}} = 1"}, "down": {"noop": "x"},
                "allow": [{"code": "MV2-E028", "reason": "x"}]}]),
            add_col("b"),
        ),
        // An FK on one side, a rename of the column it references on the other.
        (
            json!([{"op": "add_index", "v": 1, "table": "t", "name": "t_a_idx", "columns": ["a"]},
                   {"op": "alter_column", "v": 1, "table": "t", "column": "a",
                    "changes": {"ty": {"from": "i32", "to": "i64"}}},
                   {"op": "add_fk", "v": 1, "table": "t", "column": "a",
                    "fk": {"to": "t", "on": "id", "name": "t_a_fk"}}]),
            json!([{"op": "rename_column", "v": 1, "table": "t", "from": "id", "to": "pk"}]),
        ),
        // The same through an inline FK in create_table.
        (
            json!([{"op": "create_table", "v": 1, "table": {"name": "c", "scope": "tenant",
                "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                           {"column": "t_id", "ty": "i64", "nullable": true,
                            "fk": {"to": "t", "on": "id", "name": "c_t_fk"}}]},
                "indexes": [{"name": "c_t_idx", "columns": ["t_id"]}]}]),
            json!([{"op": "rename_column", "v": 1, "table": "t", "from": "id", "to": "pk"}]),
        ),
        // A column an index only includes, renamed on the other side.
        (
            json!([{"op": "add_index", "v": 1, "table": "t", "name": "t_id_idx",
                "columns": ["id"], "include": ["a"], "skipped_on": ["mysql", "sqlite"]}]),
            json!([{"op": "rename_column", "v": 1, "table": "t", "from": "a", "to": "z"}]),
        ),
        // One an index only names in its predicate.
        (
            json!([{"op": "add_index", "v": 1, "table": "t", "name": "t_id_idx",
                "columns": ["id"], "where": "a > 0", "skipped_on": ["mysql"]}]),
            json!([{"op": "rename_column", "v": 1, "table": "t", "from": "a", "to": "z"}]),
        ),
        // One a generated column is computed from.
        (
            json!([{"op": "add_column", "v": 1, "table": "t", "column": {"column": "twice",
                "ty": "i32", "nullable": true, "generated_as": "a * 2"}}]),
            json!([{"op": "rename_column", "v": 1, "table": "t", "from": "a", "to": "z"}]),
        ),
    ];
    for (left, right) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        branches(&dir, left.clone(), right.clone());
        let e = load_project(&dir).unwrap_err();
        assert_eq!(e.code, Code::Conflict, "{left} | {right}: {e}");
        assert!(
            e.msg.contains("project:0002_l") && e.msg.contains("project:0002_r"),
            "{e}"
        );
    }
}
