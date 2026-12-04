//! Raw sqlx entry points for tests that build SQL text at run time.
//!
//! sqlx 0.9 takes only `&'static str` unless the text is wrapped in
//! `AssertSqlSafe`; these wrap it, copying the text. Test support, so not
//! covered by semver: never use them on user input.

use sqlx::{AssertSqlSafe, Database, FromRow};

/// `sqlx::query` on run-time SQL text.
pub fn query<'q, DB: Database>(
    sql: impl AsRef<str>,
) -> sqlx::query::Query<'q, DB, <DB as Database>::Arguments> {
    sqlx::query(AssertSqlSafe(sql.as_ref().to_owned()))
}

/// `sqlx::query_as` on run-time SQL text.
pub fn query_as<'q, DB: Database, O: for<'r> FromRow<'r, DB::Row>>(
    sql: impl AsRef<str>,
) -> sqlx::query::QueryAs<'q, DB, O, <DB as Database>::Arguments> {
    sqlx::query_as(AssertSqlSafe(sql.as_ref().to_owned()))
}

/// `sqlx::query_scalar` on run-time SQL text.
pub fn query_scalar<'q, DB: Database, O>(
    sql: impl AsRef<str>,
) -> sqlx::query::QueryScalar<'q, DB, O, <DB as Database>::Arguments>
where
    (O,): for<'r> FromRow<'r, DB::Row>,
{
    sqlx::query_scalar(AssertSqlSafe(sql.as_ref().to_owned()))
}

/// `sqlx::raw_sql` on run-time SQL text.
#[must_use]
pub fn raw_sql(sql: impl AsRef<str>) -> sqlx::RawSql {
    sqlx::raw_sql(AssertSqlSafe(sql.as_ref().to_owned()))
}
