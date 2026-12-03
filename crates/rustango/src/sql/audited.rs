//! sqlx 0.9 entry points for SQL the dialect emitters built.
//! SPIKE: the one place that asserts `AssertSqlSafe`; values travel as binds.

use sqlx::{AssertSqlSafe, Database, FromRow};

pub(crate) fn query<'a, DB: Database>(
    sql: impl AsRef<str>,
) -> sqlx::query::Query<'a, DB, <DB as Database>::Arguments> {
    sqlx::query(AssertSqlSafe(sql.as_ref().to_owned()))
}

pub(crate) fn query_as<'q, DB: Database, O: for<'r> FromRow<'r, DB::Row>>(
    sql: impl AsRef<str>,
) -> sqlx::query::QueryAs<'q, DB, O, <DB as Database>::Arguments> {
    sqlx::query_as(AssertSqlSafe(sql.as_ref().to_owned()))
}

pub(crate) fn query_scalar<'q, DB: Database, O>(
    sql: impl AsRef<str>,
) -> sqlx::query::QueryScalar<'q, DB, O, <DB as Database>::Arguments>
where
    (O,): for<'r> FromRow<'r, DB::Row>,
{
    sqlx::query_scalar(AssertSqlSafe(sql.as_ref().to_owned()))
}

pub(crate) fn raw_sql(sql: impl AsRef<str>) -> sqlx::RawSql {
    sqlx::raw_sql(AssertSqlSafe(sql.as_ref().to_owned()))
}
