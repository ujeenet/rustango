//! Tri-dialect SQL-emission sanity tests for the WHERE clause built
//! by `QuerySet::in_bulk` (issue #24). The map-building part runs
//! against a live DB in `in_bulk_live.rs`; this file pins the SQL
//! shape (a plain `WHERE <col> IN (...)`) across all three dialects
//! without needing a database.

use rustango::core::{Op, SqlValue};
#[cfg(feature = "mysql")]
use rustango::sql::MySql;
#[cfg(feature = "sqlite")]
use rustango::sql::Sqlite;
use rustango::sql::{Dialect, Postgres};
use rustango::Model;

#[derive(Model)]
#[rustango(table = "ibulk_book")]
#[allow(dead_code)]
pub struct Book {
    #[rustango(primary_key)]
    id: i64,
    #[rustango(max_length = 32, unique)]
    isbn: String,
    #[rustango(max_length = 64)]
    title: String,
}

// `in_bulk` is `async` + needs a Pool, so we can't call it from
// a sync unit test without mocking. The function's only SQL-affecting
// step is `self.filter_op(C::COLUMN, Op::In, SqlValue::List(ids))`
// — pin that emission shape directly here.

fn build_in_filter<C: rustango::core::Column<Model = Book>>(
    _column: C,
    ids: Vec<SqlValue>,
) -> rustango::core::SelectQuery {
    Book::objects()
        .filter_op(C::COLUMN, Op::In, SqlValue::List(ids))
        .compile()
        .unwrap()
}

#[test]
fn in_bulk_emits_where_in_on_pg() {
    let q = build_in_filter(
        Book::id,
        vec![SqlValue::I64(1), SqlValue::I64(2), SqlValue::I64(3)],
    );
    let stmt = Postgres.compile_select(&q).unwrap();
    assert!(
        stmt.sql.contains(r#"WHERE "id" = ANY($1)"#),
        "PG: WHERE id = ANY(array): {}",
        stmt.sql
    );
    assert_eq!(stmt.params().len(), 1);
}

#[cfg(feature = "mysql")]
#[test]
fn in_bulk_emits_where_in_on_mysql() {
    let q = build_in_filter(Book::id, vec![SqlValue::I64(1), SqlValue::I64(2)]);
    let stmt = MySql.compile_select(&q).unwrap();
    assert!(
        stmt.sql
            .contains("WHERE `id` IN (SELECT rg_in.v FROM JSON_TABLE(?,"),
        "MySQL: WHERE id IN one JSON list (backticks): {}",
        stmt.sql
    );
    assert_eq!(stmt.params().len(), 1);
}

#[cfg(feature = "sqlite")]
#[test]
fn in_bulk_emits_where_in_on_sqlite() {
    let q = build_in_filter(
        Book::isbn,
        vec![
            SqlValue::String("isbn-1".into()),
            SqlValue::String("isbn-2".into()),
        ],
    );
    let stmt = Sqlite.compile_select(&q).unwrap();
    assert!(
        stmt.sql
            .contains(r#"WHERE "isbn" IN (SELECT value FROM json_each(?))"#),
        "SQLite: WHERE isbn IN one JSON list: {}",
        stmt.sql
    );
    assert_eq!(stmt.params().len(), 1);
}

/// Empty ids → short-circuit returns an empty map with no SQL. A raw empty
/// IN list still compiles, to a predicate that matches nothing.
#[test]
fn empty_in_list_compiles_to_match_nothing() {
    let q = Book::objects()
        .filter_op("id", Op::In, SqlValue::List(vec![]))
        .compile()
        .unwrap();
    let stmt = Postgres.compile_select(&q).unwrap();
    assert!(stmt.sql.ends_with("WHERE 1 = 0"), "{}", stmt.sql);
}
