//! Writers for the queries of a table worked off as a queue
//! ([`crate::core::ClaimQuery`], [`crate::core::RowChange`]).

use super::{
    write_delete, write_expr, write_insert_select, write_select_as, write_set, write_update,
    write_where_expr, Scope, Sql,
};
use crate::core::{ClaimQuery, Expr, RowChange, SelectQuery, UpdateQuery, WhereExpr};
use crate::sql::{CompiledStatement, Dialect, DialectKind, SqlError};

/// The column that answers [`ClaimQuery::also`].
pub(crate) const ALSO: &str = "__rustango_also";
/// The picked key, and the row it became.
const NEXT: &str = "__rustango_next";
const DONE: &str = "__rustango_done";

/// How a dialect claims.
pub(crate) enum ClaimSql {
    /// One statement. With `always` it gives one row whatever it found, its
    /// key NULL when nothing, and [`ALSO`]; else a row only when it claimed.
    One {
        stmt: CompiledStatement,
        always: bool,
    },
    /// No `UPDATE … RETURNING`: this locks the row and gives `(key, also)`,
    /// then [`claim_steps`] changes and reads it, in one transaction.
    Pick(CompiledStatement),
}

/// The key column of `query`'s table.
pub(crate) fn key_of(query: &ClaimQuery) -> Result<&'static str, SqlError> {
    let key = query.pick.model.primary_key().map(|pk| pk.column);
    key.ok_or(SqlError::MissingPrimaryKey)
}

pub(crate) fn compile_claim(d: &dyn Dialect, query: &ClaimQuery) -> Result<ClaimSql, SqlError> {
    let key = key_of(query)?;
    let mut b = Sql::new(d);
    match d.kind() {
        DialectKind::Postgres => {
            b.sql.push_str("WITH ");
            b.write_ident(NEXT);
            b.sql.push_str(" AS (");
            write_pick(&mut b, &query.pick)?;
            b.sql.push_str("), ");
            b.write_ident(DONE);
            b.sql.push_str(" AS (");
            write_claim_update(&mut b, query)?;
            b.sql.push_str(" WHERE ");
            b.write_ident(key);
            b.sql.push_str(" IN (SELECT ");
            b.write_ident(key);
            b.sql.push_str(" FROM ");
            b.write_ident(NEXT);
            b.sql.push(')');
            write_claimed(&mut b, " RETURNING ", query);
            b.sql.push_str(") SELECT ");
            b.write_ident(DONE);
            b.sql.push_str(".*, ");
            write_also(&mut b, query, "FALSE")?;
            // One row whatever was claimed, so the answer always comes.
            b.sql.push_str(" FROM (SELECT 1) AS one LEFT JOIN ");
            b.write_ident(DONE);
            b.sql.push_str(" ON TRUE");
            Ok(ClaimSql::One {
                stmt: b.finish()?,
                always: true,
            })
        }
        DialectKind::Mysql => {
            b.sql.push_str("SELECT ");
            b.write_ident(NEXT);
            b.sql.push('.');
            b.write_ident(key);
            b.sql.push_str(", ");
            write_also(&mut b, query, "0")?;
            b.sql.push_str(" FROM (SELECT 1 AS one) AS one LEFT JOIN (");
            write_pick(&mut b, &query.pick)?;
            b.sql.push_str(") AS ");
            b.write_ident(NEXT);
            b.sql.push_str(" ON TRUE");
            Ok(ClaimSql::Pick(b.finish()?))
        }
        DialectKind::Sqlite => {
            write_claim_update(&mut b, query)?;
            b.sql.push_str(" WHERE ");
            b.write_ident(key);
            b.sql.push_str(" = (");
            write_pick(&mut b, &query.pick)?;
            b.sql.push(')');
            write_claimed(&mut b, " RETURNING ", query);
            let mut stmt = b.finish()?;
            // Every column: the driver panics when a kept statement gives more
            // of them than it did before a migration.
            if query.returning.is_none() {
                stmt = stmt.with_types_of_now(d.kind());
            }
            Ok(ClaimSql::One {
                stmt,
                always: false,
            })
        }
    }
}

/// Change the picked row `id`, then read it.
pub(crate) fn claim_steps(
    d: &dyn Dialect,
    query: &ClaimQuery,
    id: i64,
) -> Result<[CompiledStatement; 2], SqlError> {
    let key = key_of(query)?;
    let this = || -> WhereExpr { crate::core::Filter::new(key, crate::core::Op::Eq, id).into() };
    let change = UpdateQuery::new(query.pick.model, query.set.clone(), this());
    let mut b = Sql::new(d);
    write_claimed(&mut b, "SELECT ", query);
    b.sql.push_str(" FROM ");
    b.write_model_table(query.pick.model, None);
    super::write_where(&mut b, &this(), Some(query.pick.model))?;
    Ok([d.compile_update(&change)?, b.finish()?])
}

fn write_pick(b: &mut Sql<'_>, pick: &SelectQuery) -> Result<(), SqlError> {
    write_select_as(b, pick, Scope::plain(pick.model), false)
}

/// `UPDATE <table> SET …`, up to its `WHERE`.
fn write_claim_update(b: &mut Sql<'_>, query: &ClaimQuery) -> Result<(), SqlError> {
    let model = query.pick.model;
    b.sql.push_str("UPDATE ");
    b.write_model_target(model);
    b.scope_stack.push(Scope::plain(model));
    let set = write_set(b, model, &query.set);
    b.scope_stack.pop();
    set
}

/// `keyword` and the columns read back.
fn write_claimed(b: &mut Sql<'_>, keyword: &str, query: &ClaimQuery) {
    b.sql.push_str(keyword);
    let Some(columns) = &query.returning else {
        b.sql.push('*');
        return;
    };
    for (i, column) in columns.iter().enumerate() {
        if i > 0 {
            b.sql.push_str(", ");
        }
        b.write_ident(column);
    }
}

/// `EXISTS (…) AS <also>`, or `no` when nothing is asked.
fn write_also(b: &mut Sql<'_>, query: &ClaimQuery, no: &str) -> Result<(), SqlError> {
    match &query.also {
        Some(also) => {
            let also = also.clone().computed(Vec::new());
            write_where_expr(b, &WhereExpr::Exists(Box::new(also)), None)?;
        }
        None => b.sql.push_str(no),
    }
    b.sql.push_str(" AS ");
    b.write_ident(ALSO);
    Ok(())
}

pub(super) fn write_change(b: &mut Sql<'_>, change: &RowChange) -> Result<(), SqlError> {
    match change {
        RowChange::Update(q) => write_update(b, q),
        RowChange::Delete(q) => write_delete(b, q),
        RowChange::Copy(q) => write_insert_select(b, q),
    }
}

/// `change` as a statement of its own.
pub(crate) fn compile_change(
    d: &dyn Dialect,
    change: &RowChange,
) -> Result<CompiledStatement, SqlError> {
    match change {
        RowChange::Update(q) => d.compile_update(q),
        RowChange::Delete(q) => d.compile_delete(q),
        RowChange::Copy(q) => d.compile_insert_select(q),
    }
}

/// Rows made of values alone, with no table: the database's clock, or several
/// reads in one round trip. Each row has the first one's columns and types.
/// `UNION ALL` keeps no order, so a row that must be told apart carries a label.
pub(crate) fn compile_value_rows(
    d: &dyn Dialect,
    rows: &[Vec<(&'static str, Expr)>],
) -> Result<CompiledStatement, SqlError> {
    let mut b = Sql::new(d);
    for (n, row) in rows.iter().enumerate() {
        b.sql.push_str(if n > 0 {
            " UNION ALL SELECT "
        } else {
            "SELECT "
        });
        for (i, (name, value)) in row.iter().enumerate() {
            if i > 0 {
                b.sql.push_str(", ");
            }
            write_expr(&mut b, value, None)?;
            b.sql.push_str(" AS ");
            b.write_ident(name);
        }
    }
    b.finish()
}

#[cfg(all(test, feature = "postgres", feature = "mysql", feature = "sqlite"))]
mod tests {
    use super::*;
    use crate::core::{Assignment, FieldSchema, FieldType, Filter, ModelSchema, Op, F};
    use crate::sql::{MySql, Postgres, Sqlite};

    const ID: FieldSchema = {
        let mut id = FieldSchema::new("id", "id", FieldType::I64);
        id.primary_key = true;
        id
    };

    const COLUMNS: &[FieldSchema] = &[ID, FieldSchema::new("n", "n", FieldType::I64)];

    static T: ModelSchema = {
        let mut t = ModelSchema::new("T", "t");
        t.fields = COLUMNS;
        t
    };

    fn with_n(op: Op, n: i64) -> SelectQuery {
        SelectQuery::new(&T).where_clause(Filter::new("n", op, n).into())
    }

    fn claim() -> ClaimQuery {
        let set = vec![Assignment::new("n", F("n") + 5_i64)];
        let mut query = ClaimQuery::new(with_n(Op::Lt, 1), set);
        query.returning = Some(vec!["id", "n"]);
        let mut also = with_n(Op::Gt, 2);
        also.index_hint = Some("t_n_idx");
        query.also = Some(also);
        query
    }

    /// One statement where the server can, and the lock skips taken rows.
    #[test]
    fn a_claim_is_one_statement_where_it_can_be() {
        let ClaimSql::One { stmt, always } = compile_claim(&Postgres, &claim()).unwrap() else {
            panic!("two steps on PostgreSQL");
        };
        assert!(always);
        assert_eq!(
            stmt.sql,
            "WITH \"__rustango_next\" AS (SELECT \"id\" FROM \"t\" WHERE \"n\" < $1 LIMIT 1 \
             FOR UPDATE SKIP LOCKED), \"__rustango_done\" AS (UPDATE \"t\" SET \"n\" = (\"n\" + $2) \
             WHERE \"id\" IN (SELECT \"id\" FROM \"__rustango_next\") RETURNING \"id\", \"n\") \
             SELECT \"__rustango_done\".*, EXISTS (SELECT 1 FROM \"t\" WHERE \"n\" > $3) AS \
             \"__rustango_also\" FROM (SELECT 1) AS one LEFT JOIN \"__rustango_done\" ON TRUE"
        );
        let ClaimSql::One { stmt, always } = compile_claim(&Sqlite, &claim()).unwrap() else {
            panic!("two steps on SQLite");
        };
        assert!(!always);
        assert_eq!(
            stmt.sql,
            "UPDATE \"t\" SET \"n\" = (\"n\" + ?) WHERE \"id\" = (SELECT \"id\" FROM \"t\" \
             WHERE \"n\" < ? LIMIT 1) RETURNING \"id\", \"n\""
        );
        let ClaimSql::Pick(pick) = compile_claim(&MySql, &claim()).unwrap() else {
            panic!("MySQL has no UPDATE … RETURNING");
        };
        assert_eq!(
            pick.sql,
            "SELECT `__rustango_next`.`id`, EXISTS (SELECT /*+ INDEX(t t_n_idx) */ 1 FROM `t` \
             WHERE `n` > ?) AS `__rustango_also` FROM (SELECT 1 AS one) AS one LEFT JOIN (SELECT \
             `id` FROM `t` WHERE `n` < ? LIMIT 1 FOR UPDATE SKIP LOCKED) AS `__rustango_next` ON TRUE"
        );
        let [change, read] = claim_steps(&MySql, &claim(), 9).unwrap();
        assert_eq!(change.sql, "UPDATE `t` SET `n` = (`n` + ?) WHERE `id` = ?");
        assert_eq!(read.sql, "SELECT `id`, `n` FROM `t` WHERE `id` = ?");
    }

    /// The hint names MySQL's index; the others never see it.
    #[test]
    fn an_index_hint_is_for_mysql_alone() {
        let mut hinted = with_n(Op::Gt, 2);
        hinted.index_hint = Some("t_n_idx");
        for d in [&Postgres as &dyn Dialect, &Sqlite] {
            let sql = d.compile_select(&hinted).unwrap().sql;
            assert!(!sql.contains("t_n_idx"), "{sql}");
        }
        let sql = MySql.compile_select(&hinted).unwrap().sql;
        assert!(
            sql.starts_with("SELECT /*+ INDEX(t t_n_idx) */ `id`"),
            "{sql}"
        );
    }

    /// MySQL reads only the first hint comment, so both hints share one.
    #[test]
    fn an_index_hint_and_a_time_limit_share_one_comment() {
        let mut both = with_n(Op::Gt, 2);
        both.index_hint = Some("t_n_idx");
        both.run_time_limit = Some(std::time::Duration::from_secs(5));
        let sql = MySql.compile_select(&both).unwrap().sql;
        assert_eq!(sql.matches("/*+").count(), 1, "{sql}");
        assert!(
            sql.contains("SELECT /*+ MAX_EXECUTION_TIME(5000) INDEX(t t_n_idx) */ `id`"),
            "{sql}"
        );
    }

    /// The window form of `DISTINCT ON` keeps the values and the hint.
    #[test]
    fn computed_values_survive_the_distinct_on_fallback() {
        let mut query = with_n(Op::Gt, 2).projection(vec!["id"]);
        query.distinct = Some(crate::core::DistinctMode::On(vec!["n"]));
        query.computed = vec![F("n") + 1_i64];
        query.index_hint = Some("t_n_idx");
        for (d, hint) in [
            (&MySql as &dyn Dialect, " /*+ INDEX(t t_n_idx) */"),
            (&Sqlite, ""),
        ] {
            let stmt = d.compile_select(&query).unwrap();
            let sql = stmt.sql.replace(['`', '"'], "");
            assert!(
                sql.starts_with(&format!(
                    "SELECT id, __rustango_value0 FROM (SELECT{hint} id, (n + ?) AS \
                     __rustango_value0, ROW_NUMBER()"
                )),
                "{sql}"
            );
            assert_eq!(stmt.params().len(), 2);
        }
    }

    /// Values follow the columns; with neither, a row is a bare 1.
    #[test]
    fn computed_values_follow_the_columns() {
        let mut both = with_n(Op::Gt, 2).projection(vec!["id"]);
        both.computed = vec![F("n") + 1_i64];
        let sql = Postgres.compile_select(&both).unwrap().sql;
        assert!(sql.starts_with("SELECT \"id\", (\"n\" + $1) FROM"), "{sql}");
        let bare = with_n(Op::Gt, 2).computed(Vec::new());
        let sql = Postgres.compile_select(&bare).unwrap().sql;
        assert!(sql.starts_with("SELECT 1 FROM"), "{sql}");
    }
}
