//! The one place SQL text reaches sqlx: text the dialect emitters built,
//! values travelling as binds, so it is asserted safe here and nowhere else.
//!
//! Cost per statement: a `&'static str` stays borrowed and a built `String`
//! moves (no copy, no allocation); only a borrowed `&str` copies, and only
//! where a caller writes `.to_owned()`.

use std::borrow::Cow;
use std::sync::Arc;

use sqlx::{AssertSqlSafe, Database, FromRow, SqlSafeStr, SqlStr};

/// SQL text the crate built. Not implemented for a borrowed `&str`, so a
/// copy is always spelled out at the call site.
pub(crate) trait AuditedSql {
    fn into_sql(self) -> SqlStr;
}

impl AuditedSql for &'static str {
    #[inline]
    fn into_sql(self) -> SqlStr {
        SqlStr::from_static(self)
    }
}

impl AuditedSql for String {
    #[inline]
    fn into_sql(self) -> SqlStr {
        AssertSqlSafe(self).into_sql_str()
    }
}

impl AuditedSql for Cow<'static, str> {
    #[inline]
    fn into_sql(self) -> SqlStr {
        AssertSqlSafe(self).into_sql_str()
    }
}

impl AuditedSql for Arc<str> {
    #[inline]
    fn into_sql(self) -> SqlStr {
        AssertSqlSafe(self).into_sql_str()
    }
}

impl AuditedSql for SqlStr {
    #[inline]
    fn into_sql(self) -> SqlStr {
        self
    }
}

pub(crate) fn query<'q, DB: Database>(
    sql: impl AuditedSql,
) -> sqlx::query::Query<'q, DB, <DB as Database>::Arguments> {
    sqlx::query(sql.into_sql())
}

pub(crate) fn query_as<'q, DB: Database, O: for<'r> FromRow<'r, DB::Row>>(
    sql: impl AuditedSql,
) -> sqlx::query::QueryAs<'q, DB, O, <DB as Database>::Arguments> {
    sqlx::query_as(sql.into_sql())
}

pub(crate) fn query_scalar<'q, DB: Database, O>(
    sql: impl AuditedSql,
) -> sqlx::query::QueryScalar<'q, DB, O, <DB as Database>::Arguments>
where
    (O,): for<'r> FromRow<'r, DB::Row>,
{
    sqlx::query_scalar(sql.into_sql())
}

/// The text for a bare `prepare`.
pub(crate) fn statement(sql: impl AuditedSql) -> SqlStr {
    sql.into_sql()
}

pub(crate) fn raw_sql(sql: impl AuditedSql) -> sqlx::RawSql {
    sqlx::raw_sql(sql.into_sql())
}
