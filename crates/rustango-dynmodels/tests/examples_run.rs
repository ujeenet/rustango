//! The examples do what they say: each runs, with its asserts.

#![cfg(all(feature = "sqlite", feature = "tables"))]
#![allow(clippy::duplicate_mod)] // Each brings its own `common`.

#[path = "../examples/calculate.rs"]
mod calculate;
#[path = "../examples/change_table.rs"]
mod change_table;
#[path = "../examples/create_table.rs"]
mod create_table;
#[path = "../examples/import_csv.rs"]
mod import_csv;
#[path = "../examples/join_tables.rs"]
mod join_tables;
#[path = "../examples/link_tables.rs"]
mod link_tables;
#[path = "../examples/summary_table.rs"]
mod summary_table;

#[test]
fn calculate_runs() {
    calculate::main().unwrap();
}

#[test]
fn create_table_runs() {
    create_table::main().unwrap();
}

#[test]
fn import_csv_runs() {
    import_csv::main().unwrap();
}

#[test]
fn join_tables_runs() {
    join_tables::main().unwrap();
}

#[test]
fn link_tables_runs() {
    link_tables::main().unwrap();
}

#[test]
fn summary_table_runs() {
    summary_table::main().unwrap();
}

#[test]
fn change_table_runs() {
    change_table::main().unwrap();
}
