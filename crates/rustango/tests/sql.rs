//! End-to-end check of the `QuerySet` → `SelectQuery` → Postgres SQL pipeline.

use rustango::core::{
    Assignment, BulkInsertQuery, ConflictClause, CountQuery, DeleteQuery, Expr, Filter,
    InsertQuery, Join, Model as _, Op, SearchClause, SelectQuery, SqlValue, UpdateQuery, WhereExpr,
};
use rustango::sql::{Dialect, Postgres, SqlError};
use rustango::Model;

/// Issue #80 migration helper — the 4 legacy FK-LEFT-JOIN sites in
/// this file used `Join { on_local, on_remote, … }`. The generalized
/// `Join` now carries `kind: JoinKind` + `on: WhereExpr`. This builds
/// the same SQL the old shape emitted: `<main_table>.<on_local> =
/// <alias>.<on_remote>` via a `WhereExpr::ExprCompare` over two
/// `AliasedColumn`s.
fn fk_left_join(
    target: &'static rustango::core::ModelSchema,
    main_table: &'static str,
    on_local: &'static str,
    on_remote: &'static str,
    alias: &'static str,
    project: Vec<&'static str>,
) -> Join {
    Join::left(
        target,
        alias,
        WhereExpr::ExprCompare {
            lhs: Expr::AliasedColumn {
                alias: main_table,
                column: on_local,
            },
            op: Op::Eq,
            rhs: Expr::AliasedColumn {
                alias,
                column: on_remote,
            },
        },
    )
    .with_project(project)
}

#[derive(Model)]
#[allow(dead_code)]
pub struct User {
    #[rustango(primary_key)]
    id: i64,
    name: String,
    is_active: bool,
}

#[derive(Model)]
#[rustango(table = "post")]
#[allow(dead_code)]
pub struct Post {
    #[rustango(primary_key)]
    id: i64,
    title: String,
    #[rustango(fk = "user", on = "id")]
    author_id: i64,
}

fn pg() -> Postgres {
    Postgres
}

#[test]
fn select_with_no_filters_lists_scalar_columns() {
    let stmt = pg()
        .compile_select(&User::objects().compile().unwrap())
        .unwrap();
    assert_eq!(stmt.sql, r#"SELECT "id", "name", "is_active" FROM "user""#);
    assert!(stmt.params().is_empty());
}

#[test]
fn equality_filter_emits_dollar_placeholder() {
    let stmt = pg()
        .compile_select(&User::objects().eq("name", "alice").compile().unwrap())
        .unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE "name" = $1"#
    );
    assert_eq!(stmt.params(), vec![SqlValue::String("alice".into())]);
}

#[test]
fn multiple_filters_join_with_and_and_increment_placeholders() {
    let stmt = pg()
        .compile_select(
            &User::objects()
                .eq("name", "alice")
                .filter_op("is_active", Op::Eq, true)
                .filter_op("id", Op::Gt, 10_i64)
                .compile()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE "name" = $1 AND "is_active" = $2 AND "id" > $3"#
    );
    assert_eq!(
        stmt.params(),
        vec![
            SqlValue::String("alice".into()),
            SqlValue::Bool(true),
            SqlValue::I64(10),
        ]
    );
}

#[test]
fn is_null_does_not_consume_placeholder() {
    let stmt = pg()
        .compile_select(
            &User::objects()
                .filter_op("name", Op::IsNull, true)
                .filter_op("id", Op::Eq, 1_i64)
                .compile()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE "name" IS NULL AND "id" = $1"#
    );
    assert_eq!(stmt.params(), vec![SqlValue::I64(1)]);
}

#[test]
fn is_not_null_emitted_for_false() {
    let stmt = pg()
        .compile_select(
            &User::objects()
                .filter_op("name", Op::IsNull, false)
                .compile()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE "name" IS NOT NULL"#
    );
}

fn in_stmt(d: &dyn Dialect, op: Op, list: Vec<SqlValue>) -> rustango::sql::CompiledStatement {
    d.compile_select(
        &User::objects()
            .filter_op("id", op, SqlValue::List(list))
            .compile()
            .unwrap(),
    )
    .unwrap()
}

fn i64s(ns: &[i64]) -> Vec<SqlValue> {
    ns.iter().copied().map(SqlValue::I64).collect()
}

#[test]
fn pg_in_list_binds_one_array() {
    let stmt = in_stmt(&Postgres, Op::In, i64s(&[1, 2, 3]));
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE "id" = ANY($1)"#
    );
    assert_eq!(stmt.params(), vec![SqlValue::Array(i64s(&[1, 2, 3]))]);
    let not_in = in_stmt(&Postgres, Op::NotIn, i64s(&[1, 2]));
    assert!(
        not_in.sql.ends_with(r#"WHERE "id" <> ALL($1)"#),
        "{}",
        not_in.sql
    );
}

#[test]
fn pg_in_lists_of_any_length_share_one_statement() {
    let two = in_stmt(&Postgres, Op::In, i64s(&[1, 2]));
    let five = in_stmt(&Postgres, Op::In, i64s(&[1, 2, 3, 4, 5]));
    assert_eq!(two.sql, five.sql);
}

/// A cached statement keeps the array type it was first bound with, so
/// every int list binds as int8[].
#[test]
fn pg_int_in_lists_bind_one_array_type() {
    let narrow = in_stmt(&Postgres, Op::In, vec![SqlValue::I32(1), SqlValue::I32(2)]);
    let wide = in_stmt(&Postgres, Op::In, i64s(&[1, 2]));
    assert_eq!(narrow.sql, wide.sql);
    assert_eq!(narrow.params(), vec![SqlValue::Array(i64s(&[1, 2]))]);
}

#[test]
fn pg_in_list_with_null_or_mixed_types_keeps_in() {
    for list in [
        vec![SqlValue::I64(1), SqlValue::Null],
        vec![SqlValue::I64(1), SqlValue::I32(2)],
        vec![SqlValue::F64(1.5), SqlValue::F64(2.5)],
    ] {
        let stmt = in_stmt(&Postgres, Op::NotIn, list.clone());
        assert!(
            stmt.sql.contains(r#"WHERE "id" NOT IN ($1, $2"#),
            "{}",
            stmt.sql
        );
        assert_eq!(stmt.params(), list);
    }
}

#[test]
fn mysql_spells_out_short_lists_and_binds_long_ones_as_json() {
    let ids = |n: i64| i64s(&(1..=n).collect::<Vec<_>>());
    let texts: std::collections::BTreeSet<String> = (1..=128)
        .map(|n| in_stmt(&rustango::sql::MySql, Op::In, ids(n)).sql)
        .collect();
    assert_eq!(texts.len(), 5, "the lengths 1, 4, 16, 64 and 128");
    let one = in_stmt(&rustango::sql::MySql, Op::In, ids(1));
    assert!(one.sql.ends_with("WHERE `id` IN (?)"), "{}", one.sql);
    let two = in_stmt(&rustango::sql::MySql, Op::NotIn, ids(2));
    assert!(two.sql.ends_with("NOT IN (?, ?, ?, ?)"), "{}", two.sql);
    assert_eq!(two.params(), i64s(&[1, 2, 2, 2]));
    let long = in_stmt(&rustango::sql::MySql, Op::In, ids(129));
    assert!(
        long.sql.ends_with(
            "WHERE `id` IN (SELECT rg_in.v FROM JSON_TABLE(?, '$[*]' COLUMNS (v BIGINT PATH '$')) AS rg_in)"
        ),
        "{}",
        long.sql
    );
    assert_eq!(long.params().len(), 1);

    // All lists of one statement share the 128 binds.
    let many = User::objects()
        .filter_op("id", Op::In, SqlValue::List(ids(100)))
        .filter_op("id", Op::NotIn, SqlValue::List(ids(3)))
        .compile()
        .unwrap();
    let many = rustango::sql::MySql.compile_select(&many).unwrap();
    assert!(many.sql.contains("JSON_TABLE"), "{}", many.sql);
    assert_eq!(many.params().len(), 129);
}

#[test]
fn sqlite_binds_one_json_list() {
    let lite = in_stmt(&rustango::sql::Sqlite, Op::NotIn, i64s(&[1, 2]));
    assert!(
        lite.sql
            .ends_with(r#"WHERE "id" NOT IN (SELECT value FROM json_each(?))"#),
        "{}",
        lite.sql
    );
    assert_eq!(lite.params(), vec![SqlValue::String("[1,2]".into())]);
    let five = in_stmt(&rustango::sql::Sqlite, Op::NotIn, i64s(&[1, 2, 3, 4, 5]));
    assert_eq!(lite.sql, five.sql);
}

#[test]
fn mysql_and_sqlite_expand_lists_json_cannot_hold() {
    for list in [
        vec![SqlValue::I64(1), SqlValue::Null],
        vec![SqlValue::I64(1), SqlValue::I32(2)],
        vec![SqlValue::F64(1.5), SqlValue::F64(2.5)],
    ] {
        let my = in_stmt(&rustango::sql::MySql, Op::In, list.clone());
        assert!(my.sql.ends_with("WHERE `id` IN (?, ?)"), "{}", my.sql);
        assert_eq!(my.params(), list);
    }
}

#[test]
fn empty_in_list_matches_nothing() {
    for (op, want) in [(Op::In, "WHERE 1 = 0"), (Op::NotIn, "WHERE 1 = 1")] {
        let stmt = pg()
            .compile_select(
                &User::objects()
                    .filter_op("id", op, SqlValue::List(vec![]))
                    .compile()
                    .unwrap(),
            )
            .unwrap();
        assert!(stmt.sql.ends_with(want), "{}", stmt.sql);
        assert!(stmt.params().is_empty());
    }
}

#[test]
fn in_with_non_list_is_rejected() {
    let err = pg()
        .compile_select(
            &User::objects()
                .filter_op("id", Op::In, 1_i64)
                .compile()
                .unwrap(),
        )
        .unwrap_err();
    assert!(matches!(err, SqlError::InRequiresList));
}

#[test]
fn is_null_with_non_bool_is_rejected() {
    let err = pg()
        .compile_select(
            &User::objects()
                .filter_op("name", Op::IsNull, "alice")
                .compile()
                .unwrap(),
        )
        .unwrap_err();
    assert!(matches!(err, SqlError::IsNullRequiresBool));
}

#[test]
fn insert_emits_columns_and_placeholders() {
    let query = InsertQuery::new(
        User::SCHEMA,
        vec!["id", "name", "is_active"],
        vec![
            SqlValue::I64(7),
            SqlValue::String("alice".into()),
            SqlValue::Bool(true),
        ],
    );
    let stmt = pg().compile_insert(&query).unwrap();
    assert_eq!(
        stmt.sql,
        r#"INSERT INTO "user" ("id", "name", "is_active") VALUES ($1, $2, $3)"#,
    );
    assert_eq!(
        stmt.params(),
        vec![
            SqlValue::I64(7),
            SqlValue::String("alice".into()),
            SqlValue::Bool(true),
        ],
    );
}

#[test]
fn insert_on_conflict_do_nothing() {
    let query = InsertQuery::new(
        User::SCHEMA,
        vec!["id", "name"],
        vec![SqlValue::I64(1), SqlValue::String("alice".into())],
    )
    .on_conflict(ConflictClause::DoNothing);
    let stmt = pg().compile_insert(&query).unwrap();
    assert!(stmt.sql.contains("ON CONFLICT DO NOTHING"), "{}", stmt.sql);
}

#[test]
fn insert_on_conflict_do_update() {
    let query = InsertQuery::new(
        User::SCHEMA,
        vec!["id", "name", "is_active"],
        vec![
            SqlValue::I64(1),
            SqlValue::String("alice".into()),
            SqlValue::Bool(true),
        ],
    )
    .on_conflict(ConflictClause::do_update(
        vec!["id"],
        vec!["name", "is_active"],
    ));
    let stmt = pg().compile_insert(&query).unwrap();
    assert!(
        stmt.sql.contains(r#"ON CONFLICT ("id") DO UPDATE SET "name" = EXCLUDED."name", "is_active" = EXCLUDED."is_active""#),
        "{}",
        stmt.sql
    );
}

#[test]
fn insert_with_no_columns_is_rejected() {
    let query = InsertQuery::new(User::SCHEMA, vec![], vec![]);
    let err = pg().compile_insert(&query).unwrap_err();
    assert!(matches!(err, SqlError::EmptyInsert));
}

#[test]
fn insert_with_mismatched_lengths_is_rejected() {
    let query = InsertQuery::new(
        User::SCHEMA,
        vec!["id"],
        vec![SqlValue::I64(1), SqlValue::I64(2)],
    );
    let err = pg().compile_insert(&query).unwrap_err();
    assert!(matches!(
        err,
        SqlError::InsertShapeMismatch {
            columns: 1,
            values: 2,
            ..
        }
    ));
}

// ---------------- bulk INSERT ----------------

#[test]
fn bulk_insert_emits_one_values_tuple_per_row() {
    let query = BulkInsertQuery::new(
        User::SCHEMA,
        vec!["id", "name", "is_active"],
        vec![
            vec![
                SqlValue::I64(1),
                SqlValue::String("alice".into()),
                SqlValue::Bool(true),
            ],
            vec![
                SqlValue::I64(2),
                SqlValue::String("bob".into()),
                SqlValue::Bool(false),
            ],
        ],
    );
    let stmt = pg().compile_bulk_insert(&query).unwrap();
    assert_eq!(
        stmt.sql,
        r#"INSERT INTO "user" ("id", "name", "is_active") VALUES ($1, $2, $3), ($4, $5, $6)"#,
    );
    assert_eq!(stmt.params().len(), 6);
}

#[test]
fn bulk_insert_with_returning_appends_clause() {
    let query = BulkInsertQuery::new(
        User::SCHEMA,
        vec!["name", "is_active"],
        vec![
            vec![SqlValue::String("alice".into()), SqlValue::Bool(true)],
            vec![SqlValue::String("bob".into()), SqlValue::Bool(false)],
        ],
    )
    .returning(vec!["id"]);
    let stmt = pg().compile_bulk_insert(&query).unwrap();
    assert!(stmt.sql.ends_with(r#"RETURNING "id""#), "{}", stmt.sql);
}

#[test]
fn bulk_insert_empty_rows_is_rejected() {
    let query = BulkInsertQuery::new(User::SCHEMA, vec!["name"], vec![]);
    let err = pg().compile_bulk_insert(&query).unwrap_err();
    assert!(matches!(err, SqlError::EmptyBulkInsert));
}

#[test]
fn bulk_insert_row_shape_mismatch_is_rejected() {
    let query = BulkInsertQuery::new(
        User::SCHEMA,
        vec!["id", "name"],
        vec![
            vec![SqlValue::I64(1), SqlValue::String("alice".into())],
            vec![SqlValue::I64(2)],
        ],
    );
    let err = pg().compile_bulk_insert(&query).unwrap_err();
    assert!(matches!(err, SqlError::InsertShapeMismatch { .. }));
}

// ---------------- UPDATE ----------------

fn eq_filter(column: &'static str, value: SqlValue) -> Filter {
    Filter::new(column, Op::Eq, value)
}

#[test]
fn update_single_set_no_where_runs_table_wide() {
    let query = UpdateQuery::new(
        User::SCHEMA,
        vec![Assignment::new("is_active", SqlValue::Bool(false))],
        WhereExpr::And(vec![]),
    );
    let stmt = pg().compile_update(&query).unwrap();
    assert_eq!(stmt.sql, r#"UPDATE "user" SET "is_active" = $1"#);
    assert_eq!(stmt.params(), vec![SqlValue::Bool(false)]);
}

#[test]
fn update_multi_set_with_where_orders_set_then_filter_placeholders() {
    let query = UpdateQuery::new(
        User::SCHEMA,
        vec![
            Assignment::new("name", SqlValue::String("ALICE".into())),
            Assignment::new("is_active", SqlValue::Bool(false)),
        ],
        WhereExpr::Predicate(eq_filter("id", SqlValue::I64(7))),
    );
    let stmt = pg().compile_update(&query).unwrap();
    assert_eq!(
        stmt.sql,
        r#"UPDATE "user" SET "name" = $1, "is_active" = $2 WHERE "id" = $3"#,
    );
    assert_eq!(
        stmt.params(),
        vec![
            SqlValue::String("ALICE".into()),
            SqlValue::Bool(false),
            SqlValue::I64(7),
        ],
    );
}

#[test]
fn update_with_multiple_filters_chains_with_and() {
    let query = UpdateQuery::new(
        User::SCHEMA,
        vec![Assignment::new("is_active", SqlValue::Bool(true))],
        WhereExpr::and_predicates(vec![
            eq_filter("name", SqlValue::String("alice".into())),
            Filter::new("id", Op::Gt, SqlValue::I64(0)),
        ]),
    );
    let stmt = pg().compile_update(&query).unwrap();
    assert_eq!(
        stmt.sql,
        r#"UPDATE "user" SET "is_active" = $1 WHERE "name" = $2 AND "id" > $3"#,
    );
}

#[test]
fn update_with_empty_set_is_rejected() {
    let query = UpdateQuery::new(
        User::SCHEMA,
        vec![],
        WhereExpr::Predicate(eq_filter("id", SqlValue::I64(1))),
    );
    let err = pg().compile_update(&query).unwrap_err();
    assert!(matches!(err, SqlError::EmptyUpdateSet));
}

#[test]
fn update_propagates_filter_errors() {
    // `Op::In` with a non-list — same error path that compile_select uses.
    let query = UpdateQuery::new(
        User::SCHEMA,
        vec![Assignment::new("is_active", SqlValue::Bool(false))],
        WhereExpr::Predicate(Filter::new("id", Op::In, SqlValue::I64(1))),
    );
    let err = pg().compile_update(&query).unwrap_err();
    assert!(matches!(err, SqlError::InRequiresList));
}

// ---------------- DELETE ----------------

#[test]
fn delete_with_no_filters_runs_table_wide() {
    let query = DeleteQuery::new(User::SCHEMA, WhereExpr::And(vec![]));
    let stmt = pg().compile_delete(&query).unwrap();
    assert_eq!(stmt.sql, r#"DELETE FROM "user""#);
    assert!(stmt.params().is_empty());
}

#[test]
fn delete_with_single_filter() {
    let query = DeleteQuery::new(
        User::SCHEMA,
        WhereExpr::Predicate(eq_filter("id", SqlValue::I64(42))),
    );
    let stmt = pg().compile_delete(&query).unwrap();
    assert_eq!(stmt.sql, r#"DELETE FROM "user" WHERE "id" = $1"#);
    assert_eq!(stmt.params(), vec![SqlValue::I64(42)]);
}

#[test]
fn delete_with_multiple_filters_chains_with_and() {
    let query = DeleteQuery::new(
        User::SCHEMA,
        WhereExpr::and_predicates(vec![
            eq_filter("name", SqlValue::String("alice".into())),
            eq_filter("is_active", SqlValue::Bool(false)),
        ]),
    );
    let stmt = pg().compile_delete(&query).unwrap();
    assert_eq!(
        stmt.sql,
        r#"DELETE FROM "user" WHERE "name" = $1 AND "is_active" = $2"#,
    );
    assert_eq!(
        stmt.params(),
        vec![SqlValue::String("alice".into()), SqlValue::Bool(false)],
    );
}

#[test]
fn delete_with_in_list_expands_placeholders() {
    let query = DeleteQuery::new(
        User::SCHEMA,
        WhereExpr::Predicate(Filter::new(
            "id",
            Op::In,
            SqlValue::List(vec![SqlValue::I64(1), SqlValue::I64(2), SqlValue::I64(3)]),
        )),
    );
    let stmt = pg().compile_delete(&query).unwrap();
    assert_eq!(stmt.sql, r#"DELETE FROM "user" WHERE "id" = ANY($1)"#);
    assert_eq!(stmt.params(), vec![SqlValue::Array(i64s(&[1, 2, 3]))]);
}

#[test]
fn delete_with_is_null_does_not_consume_placeholder() {
    let query = DeleteQuery::new(
        User::SCHEMA,
        WhereExpr::Predicate(Filter::new("name", Op::IsNull, SqlValue::Bool(true))),
    );
    let stmt = pg().compile_delete(&query).unwrap();
    assert_eq!(stmt.sql, r#"DELETE FROM "user" WHERE "name" IS NULL"#);
    assert!(stmt.params().is_empty());
}

#[test]
fn delete_propagates_filter_errors() {
    let query = DeleteQuery::new(
        User::SCHEMA,
        WhereExpr::Predicate(Filter::new("id", Op::In, SqlValue::I64(1))),
    );
    let err = pg().compile_delete(&query).unwrap_err();
    assert!(matches!(err, SqlError::InRequiresList));
}

// ---------------- LIMIT / OFFSET on SelectQuery ----------------

fn empty_select() -> SelectQuery {
    SelectQuery::new(User::SCHEMA)
}

#[test]
fn select_emits_limit_when_set() {
    let mut q = empty_select();
    q.limit = Some(10);
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" LIMIT 10"#,
    );
}

#[test]
fn select_emits_offset_when_set() {
    let mut q = empty_select();
    q.offset = Some(20);
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" OFFSET 20"#,
    );
}

#[test]
fn select_emits_both_in_canonical_order() {
    let mut q = empty_select();
    q.limit = Some(5);
    q.offset = Some(10);
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" LIMIT 5 OFFSET 10"#,
    );
}

#[test]
fn select_with_filters_and_limit_orders_clauses() {
    let mut q = empty_select().where_clause(WhereExpr::Predicate(Filter::new(
        "is_active",
        Op::Eq,
        SqlValue::Bool(true),
    )));
    q.limit = Some(3);
    q.offset = Some(0);
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE "is_active" = $1 LIMIT 3 OFFSET 0"#,
    );
}

// ---------------- COUNT ----------------

#[test]
fn count_with_no_filters() {
    let q = CountQuery::new(User::SCHEMA, WhereExpr::And(vec![]));
    let stmt = pg().compile_count(&q).unwrap();
    assert_eq!(stmt.sql, r#"SELECT COUNT(*) FROM "user""#);
    assert!(stmt.params().is_empty());
}

#[test]
fn count_with_filters() {
    let q = CountQuery::new(
        User::SCHEMA,
        WhereExpr::and_predicates(vec![
            Filter::new("is_active", Op::Eq, SqlValue::Bool(true)),
            Filter::new("id", Op::Gt, SqlValue::I64(0)),
        ]),
    );
    let stmt = pg().compile_count(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT COUNT(*) FROM "user" WHERE "is_active" = $1 AND "id" > $2"#,
    );
    assert_eq!(stmt.params(), vec![SqlValue::Bool(true), SqlValue::I64(0)]);
}

#[test]
fn count_propagates_filter_errors() {
    let q = CountQuery::new(
        User::SCHEMA,
        WhereExpr::Predicate(Filter::new("id", Op::In, SqlValue::I64(1))),
    );
    let err = pg().compile_count(&q).unwrap_err();
    assert!(matches!(err, SqlError::InRequiresList));
}

// ---------------- SEARCH ----------------

#[test]
fn search_alone_emits_or_chain_with_one_param_per_column() {
    let mut q = empty_select();
    q.search = Some(SearchClause::new(vec!["name", "is_active"], "ali"));
    let stmt = pg().compile_select(&q).unwrap();
    // #438 — one param + placeholder per column instead of one shared
    // `$1` repeated. Lets MySQL/SQLite (positional `?`) round-trip
    // multi-column search; PG accepts either shape and the new one is
    // a hair more explicit. #2229 — the bool column is cast to text.
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE ("name" ILIKE $1 ESCAPE '!' OR CAST("is_active" AS TEXT) ILIKE $2 ESCAPE '!')"#,
    );
    assert_eq!(
        stmt.params(),
        vec![
            SqlValue::String("%ali%".into()),
            SqlValue::String("%ali%".into()),
        ],
    );
}

#[test]
fn search_combined_with_filter_uses_and() {
    let mut q = empty_select().where_clause(WhereExpr::Predicate(Filter::new(
        "is_active",
        Op::Eq,
        SqlValue::Bool(true),
    )));
    q.search = Some(SearchClause::new(vec!["name"], "ali"));
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE ("is_active" = $1) AND ("name" ILIKE $2 ESCAPE '!')"#,
    );
    assert_eq!(
        stmt.params(),
        vec![SqlValue::Bool(true), SqlValue::String("%ali%".into())],
    );
}

#[test]
fn search_after_a_top_level_or_keeps_it_parenthesized() {
    let mut q = empty_select().where_clause(WhereExpr::Or(vec![
        WhereExpr::Predicate(Filter::new("is_active", Op::Eq, SqlValue::Bool(true))),
        WhereExpr::Predicate(Filter::new("id", Op::Eq, SqlValue::I64(1))),
    ]));
    q.search = Some(SearchClause::new(vec!["name"], "ali"));
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE ("is_active" = $1 OR "id" = $2) AND ("name" ILIKE $3 ESCAPE '!')"#,
    );
}

#[test]
fn empty_search_query_emits_no_clause() {
    let mut q = empty_select();
    q.search = Some(SearchClause::new(vec!["name"], String::new()));
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(stmt.sql, r#"SELECT "id", "name", "is_active" FROM "user""#);
    assert!(stmt.params().is_empty());
}

/// A query with no column to search matches nothing (#2391).
#[test]
fn empty_search_columns_match_nothing() {
    let mut q = empty_select();
    q.search = Some(SearchClause::new(vec![], "anything"));
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE 1 = 0"#
    );
    assert!(stmt.params().is_empty());
}

#[test]
fn search_with_limit_offset_orders_clauses_correctly() {
    let mut q = empty_select();
    q.search = Some(SearchClause::new(vec!["name"], "x"));
    q.limit = Some(10);
    q.offset = Some(20);
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "id", "name", "is_active" FROM "user" WHERE ("name" ILIKE $1 ESCAPE '!') LIMIT 10 OFFSET 20"#,
    );
}

// ---------------- LEFT JOIN ----------------

fn empty_post_select() -> SelectQuery {
    SelectQuery::new(Post::SCHEMA)
}

#[test]
fn join_qualifies_main_columns_and_aliases_joined_ones() {
    let mut q = empty_post_select();
    q.joins = vec![fk_left_join(
        User::SCHEMA,
        "post",
        "author_id",
        "id",
        "author_id",
        vec!["name"],
    )];
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(
        stmt.sql,
        r#"SELECT "post"."id", "post"."title", "post"."author_id", "author_id"."name" AS "author_id__name" FROM "post" LEFT JOIN "user" AS "author_id" ON "post"."author_id" = "author_id"."id""#,
    );
    assert!(stmt.params().is_empty());
}

#[test]
fn join_with_filter_qualifies_filter_column() {
    let mut q = empty_post_select().where_clause(WhereExpr::Predicate(Filter::new(
        "title",
        Op::Eq,
        SqlValue::String("hi".into()),
    )));
    q.joins = vec![fk_left_join(
        User::SCHEMA,
        "post",
        "author_id",
        "id",
        "author_id",
        vec!["name"],
    )];
    let stmt = pg().compile_select(&q).unwrap();
    assert!(
        stmt.sql.contains(r#"WHERE "post"."title" = $1"#),
        "filter column not qualified: {}",
        stmt.sql,
    );
    assert!(stmt.sql.contains(r#"LEFT JOIN "user" AS "author_id""#));
}

#[test]
fn join_with_search_qualifies_search_columns() {
    let mut q = empty_post_select();
    q.search = Some(SearchClause::new(vec!["title"], "hi"));
    q.joins = vec![fk_left_join(
        User::SCHEMA,
        "post",
        "author_id",
        "id",
        "author_id",
        vec!["name"],
    )];
    let stmt = pg().compile_select(&q).unwrap();
    assert!(
        stmt.sql
            .contains(r#"WHERE ("post"."title" ILIKE $1 ESCAPE '!')"#),
        "search column not qualified: {}",
        stmt.sql,
    );
}

#[test]
fn no_joins_keeps_unqualified_select_shape() {
    // Backwards compatibility: when `joins` is empty, the SELECT must match
    // the existing unqualified shape so existing tests + admin output don't
    // shift around.
    let q = empty_post_select();
    let stmt = pg().compile_select(&q).unwrap();
    assert_eq!(stmt.sql, r#"SELECT "id", "title", "author_id" FROM "post""#,);
}

#[test]
fn join_with_limit_and_offset_orders_clauses() {
    let mut q = empty_post_select();
    q.joins = vec![fk_left_join(
        User::SCHEMA,
        "post",
        "author_id",
        "id",
        "author_id",
        vec!["name"],
    )];
    q.limit = Some(10);
    q.offset = Some(20);
    let stmt = pg().compile_select(&q).unwrap();
    // LIMIT/OFFSET come after the WHERE-less LEFT JOIN.
    assert!(
        stmt.sql.ends_with("LIMIT 10 OFFSET 20"),
        "tail wrong: {}",
        stmt.sql
    );
    assert!(stmt.sql.contains("LEFT JOIN"));
}

/// A hand-written statement is checked like a compiled one, so a value the
/// backend cannot bind is an error before it reaches the driver.
#[test]
fn a_hand_written_statement_refuses_a_postgres_only_value_off_postgres() {
    use rustango::sql::{CompiledStatement, MySql, Sqlite};
    let cases: [(&dyn Dialect, SqlValue, &str); 2] = [
        (&MySql, SqlValue::Vector(vec![1.0]), "vector"),
        (&Sqlite, SqlValue::Array(vec![SqlValue::I64(1)]), "array"),
    ];
    for (d, v, kind) in cases {
        match CompiledStatement::new(d, "SELECT ?", vec![v.clone()]) {
            Err(SqlError::ValueNotSupportedInDialect { value, .. }) => assert_eq!(value, kind),
            other => panic!("{}: {other:?}", d.name()),
        }
        let pg = CompiledStatement::new(&Postgres, "SELECT $1", vec![v]).unwrap();
        assert_eq!(pg.params().len(), 1);
    }
}

/// `==` on a query left `distinct` out, so two different reads were equal.
#[test]
fn queries_that_differ_in_distinct_are_not_equal() {
    let plain = User::objects().compile().unwrap();
    let distinct = User::objects().distinct().compile().unwrap();
    assert_ne!(plain, distinct);
    assert_eq!(distinct, User::objects().distinct().compile().unwrap());
}
