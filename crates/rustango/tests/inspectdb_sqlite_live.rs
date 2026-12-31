#![cfg(feature = "sqlite")]
//! Live integration test for `manage inspectdb` against a SQLite DB.
//!
//! Inspectdb is tri-dialect; this test creates a
//! temporary SQLite database with a couple of tables (one with a FK,
//! one with composite columns) and asserts that the emitted Rust
//! source contains the expected `#[derive(Model)]` shape.

use rustango::manage::migrate;
use rustango::sql::{Auto, Pool};
use rustango::Model;
use std::path::Path;

async fn make_pool() -> Pool {
    let tmp = tempfile::NamedTempFile::new().expect("tempfile");
    let url = format!("sqlite://{}?mode=rwc", tmp.path().display());
    std::mem::forget(tmp);
    let pool = rustango::sql::SqlitePoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("sqlite connect");

    sqlx::query(
        "CREATE TABLE authors (
            id   INTEGER PRIMARY KEY AUTOINCREMENT,
            name VARCHAR(80) NOT NULL,
            bio  TEXT
         )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TABLE posts (
            id        INTEGER PRIMARY KEY AUTOINCREMENT,
            author_id INTEGER NOT NULL REFERENCES authors(id),
            title     VARCHAR(200) NOT NULL,
            published BOOLEAN NOT NULL DEFAULT 0
         )",
    )
    .execute(&pool)
    .await
    .unwrap();

    Pool::Sqlite(pool)
}

#[tokio::test]
async fn inspectdb_emits_model_with_auto_pk_max_length_and_fk_on_sqlite() {
    let pool = make_pool().await;
    let mut buf: Vec<u8> = Vec::new();
    migrate::run_with_writer(
        &pool,
        Path::new("./migrations"),
        vec!["inspectdb".to_owned()],
        &mut buf,
    )
    .await
    .expect("inspectdb_cmd");
    let out = String::from_utf8(buf).expect("utf8 output");

    // Authors table — autoincrement PK + max_length(80) + nullable bio.
    assert!(
        out.contains("pub struct Authors"),
        "expected `pub struct Authors`, got:\n{out}"
    );
    assert!(
        out.contains("pub id: Auto<i64>"),
        "expected Auto<i64> PK on authors, got:\n{out}"
    );
    assert!(
        out.contains("max_length = 80"),
        "expected `max_length = 80` for authors.name, got:\n{out}"
    );
    assert!(
        out.contains("pub bio: Option<String>"),
        "expected `Option<String>` for nullable bio, got:\n{out}"
    );

    // Posts table — FK back to authors.
    assert!(
        out.contains("pub struct Posts"),
        "expected `pub struct Posts`, got:\n{out}"
    );
    assert!(
        out.contains(r#"fk = "authors""#),
        "expected `fk = \"authors\"` on posts.author_id, got:\n{out}"
    );
    assert!(
        out.contains("pub author_id: i64"),
        "expected non-null author_id i64, got:\n{out}"
    );
    assert!(
        out.contains("max_length = 200"),
        "expected `max_length = 200` for posts.title, got:\n{out}"
    );
}

#[tokio::test]
async fn inspectdb_filters_by_table_flag_on_sqlite() {
    let pool = make_pool().await;
    let mut buf: Vec<u8> = Vec::new();
    migrate::run_with_writer(
        &pool,
        Path::new("./migrations"),
        vec![
            "inspectdb".to_owned(),
            "--table".to_owned(),
            "authors".to_owned(),
        ],
        &mut buf,
    )
    .await
    .expect("inspectdb_cmd --table");
    let out = String::from_utf8(buf).expect("utf8 output");
    assert!(
        out.contains("pub struct Authors"),
        "expected Authors when --table=authors, got:\n{out}"
    );
    assert!(
        !out.contains("pub struct Posts"),
        "did NOT expect Posts when filtered to authors, got:\n{out}"
    );
}

/// Items and their text, so the test can hold inspectdb's output to a
/// model that compiles.
macro_rules! compiled_with_text {
    ($text:ident; $($item:tt)*) => {
        $($item)*
        const $text: &str = stringify!($($item)*);
    };
}

// What inspectdb must emit for `Order_Items` below.
compiled_with_text! { ORDER_ITEMS;
    #[derive(Model, Debug, Clone)]
    #[rustango(table = "Order_Items")]
    pub struct OrderItems {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(column = "OrderDate", default = "'a::b'")]
        pub orderdate: String,
        #[rustango(default = "'it''s \"x\" \\ y'")]
        pub r#type: String,
        #[rustango(column = "self", default = "0")]
        pub self_: i64,
    }
}

/// Mixed-case and keyword names and quoted defaults emit a model that
/// compiles.
#[tokio::test]
async fn inspectdb_emits_compiling_models_for_awkward_names_on_sqlite() {
    let schema = <OrderItems as rustango::core::Model>::SCHEMA;
    assert_eq!(
        schema.field("orderdate").map(|f| f.column),
        Some("OrderDate")
    );
    let pool = make_pool().await;
    sqlx::query(
        r#"CREATE TABLE "Order_Items" (
            id INTEGER PRIMARY KEY,
            "OrderDate" TEXT NOT NULL DEFAULT 'a::b',
            "type" TEXT NOT NULL DEFAULT 'it''s "x" \ y',
            "self" INTEGER NOT NULL DEFAULT 0
         )"#,
    )
    .execute(pool.as_sqlite().expect("sqlite"))
    .await
    .unwrap();
    let mut buf: Vec<u8> = Vec::new();
    migrate::run_with_writer(
        &pool,
        Path::new("./migrations"),
        vec!["inspectdb".into(), "--table".into(), "Order_Items".into()],
        &mut buf,
    )
    .await
    .expect("inspectdb_cmd");
    let out = String::from_utf8(buf).expect("utf8 output");
    // At a line start: the header comment names `#[derive(Model)]` too.
    let start = out.find("\n#[derive(Model").expect("a model") + 1;
    let end = start + out[start..].find("\n}").expect("struct end") + 2;
    let squash = |s: &str| s.split_whitespace().collect::<String>();
    assert_eq!(squash(&out[start..end]), squash(ORDER_ITEMS), "got:\n{out}");
}

// What inspectdb must emit for the `model` table below.
compiled_with_text! { MODEL_TABLE;
    #[derive(Model, Debug, Clone)]
    #[rustango(table = "model")]
    pub struct Model_ {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        pub name: String,
    }
}

/// A `model` table does not shadow the derive it is emitted with.
#[tokio::test]
async fn inspectdb_renames_a_model_table_on_sqlite() {
    let pool = make_pool().await;
    sqlx::query(r#"CREATE TABLE "model" (id INTEGER PRIMARY KEY, name TEXT NOT NULL)"#)
        .execute(pool.as_sqlite().expect("sqlite"))
        .await
        .unwrap();
    let mut buf: Vec<u8> = Vec::new();
    migrate::run_with_writer(
        &pool,
        Path::new("./migrations"),
        vec!["inspectdb".into(), "--table".into(), "model".into()],
        &mut buf,
    )
    .await
    .expect("inspectdb_cmd");
    let out = String::from_utf8(buf).expect("utf8 output");
    let start = out.find("\n#[derive(Model").expect("a model") + 1;
    let end = start + out[start..].find("\n}").expect("struct end") + 2;
    let squash = |s: &str| s.split_whitespace().collect::<String>();
    assert_eq!(squash(&out[start..end]), squash(MODEL_TABLE), "got:\n{out}");
}

/// `inspectdb --table <table>`'s output.
async fn inspected(pool: &Pool, table: &str) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let args = vec!["inspectdb".into(), "--table".into(), table.to_owned()];
    migrate::run_with_writer(pool, Path::new("./migrations"), args, &mut buf)
        .await
        .expect("inspectdb_cmd --table");
    String::from_utf8(buf).expect("utf8 output")
}

/// A foreign key names its column when that is not `id`, also when the table
/// leaves the column out.
#[tokio::test]
async fn inspectdb_names_the_target_column_on_sqlite() {
    let pool = make_pool().await;
    for sql in [
        "CREATE TABLE plans (code VARCHAR(20) PRIMARY KEY, slug VARCHAR(20) UNIQUE)",
        "CREATE TABLE seats (id INTEGER PRIMARY KEY, plan VARCHAR(20) REFERENCES plans, \
         slug VARCHAR(20) REFERENCES plans(slug), price DECIMAL(12, 3) NOT NULL)",
    ] {
        sqlx::query(sql)
            .execute(pool.as_sqlite().expect("sqlite"))
            .await
            .unwrap();
    }
    let out = inspected(&pool, "seats").await;
    for want in [
        r#"fk = "plans", on = "code""#,
        r#"fk = "plans", on = "slug""#,
        "max_digits = 12, decimal_places = 3",
    ] {
        assert!(out.contains(want), "missing `{want}` in:\n{out}");
    }
}

/// Only a lone `INTEGER` key takes its number from SQLite.
#[tokio::test]
async fn inspectdb_marks_only_a_rowid_key_as_auto_on_sqlite() {
    let pool = make_pool().await;
    for (table, columns, auto) in [
        ("rowid_key", "id INTEGER PRIMARY KEY", true),
        ("int_key", "id INT PRIMARY KEY NOT NULL", false),
        (
            "pair_key",
            "id INTEGER, b INTEGER, PRIMARY KEY (id, b)",
            false,
        ),
        // Not one of SQLite's own `sqlite_` tables.
        ("sqliteish", "id INTEGER PRIMARY KEY", true),
    ] {
        rustango::testkit::sql::query(&format!("CREATE TABLE {table} ({columns})"))
            .execute(pool.as_sqlite().expect("sqlite"))
            .await
            .unwrap();
        let out = inspected(&pool, table).await;
        assert!(out.contains("pub id: "), "{table}:\n{out}");
        assert_eq!(out.contains("pub id: Auto<"), auto, "{table}:\n{out}");
    }
}
