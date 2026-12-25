//! The examples do what they say: each runs, with its asserts.

#![cfg(all(feature = "sqlite", feature = "tables"))]
#![allow(clippy::duplicate_mod)] // Each brings its own `common`.

#[path = "../examples/calculate.rs"]
mod calculate;
#[path = "../examples/change_table.rs"]
mod change_table;
#[cfg(all(feature = "admin-staff", feature = "schedules"))]
#[path = "../examples/console.rs"]
#[allow(dead_code)] // Its `main` serves until it is stopped.
mod console;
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

/// The console's site is up, and its login guards the page "Warehouse".
#[cfg(all(feature = "admin-staff", feature = "schedules"))]
#[tokio::test]
async fn console_serves_its_admin() {
    use tower::ServiceExt as _;
    let (pool, _folder) = console::common::new_database().await.unwrap();
    let site = console::site(&pool).await.unwrap();
    let get = |uri: &str| {
        axum::http::Request::get(uri)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let login = site.clone().oneshot(get("/admin/login")).await.unwrap();
    assert_eq!(login.status(), 200);
    let tables = site.oneshot(get("/admin/dyn_table")).await.unwrap();
    assert_eq!(tables.status(), 303);
}
