//! Bounded row totals. The admin never counts more than a cap of rows,
//! so a page view reads at most `cap + 1` rows instead of the whole table.

use crate::core::{CountQuery, SelectQuery};

/// Rows the admin counts before it shows "N+".
pub(crate) const DEFAULT_COUNT_CAP: u64 = 10_000;

/// The most rows one admin count reads. See [`super::Builder::count_cap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CountCap(i64);

impl Default for CountCap {
    fn default() -> Self {
        Self::new(DEFAULT_COUNT_CAP)
    }
}

impl CountCap {
    pub(crate) fn new(rows: u64) -> Self {
        // One below i64::MAX leaves room for the probe row.
        Self(
            i64::try_from(rows)
                .unwrap_or(i64::MAX - 1)
                .clamp(1, i64::MAX - 1),
        )
    }

    /// One row past the cap tells "more" without reading the rest.
    pub(crate) fn probe_limit(self) -> i64 {
        self.0 + 1
    }

    /// `SELECT COUNT(*) FROM (SELECT … LIMIT cap + 1)`.
    pub(crate) fn bounded(self, mut select: SelectQuery) -> CountQuery {
        select.limit = Some(self.probe_limit());
        select.offset = None;
        select.order_by.clear();
        CountQuery::from_select(select)
    }

    /// The total for a count of at most `cap + 1` rows.
    pub(crate) fn total(self, counted: i64) -> RowTotal {
        if counted > self.0 {
            RowTotal::AtLeast(self.0)
        } else {
            RowTotal::Exact(counted)
        }
    }

    /// Count `select`'s rows, stopping one past the cap.
    pub(crate) async fn count(
        self,
        pool: &crate::sql::Pool,
        select: SelectQuery,
    ) -> Result<RowTotal, crate::sql::ExecError> {
        let n = crate::sql::count_rows_pool(&self.bounded(select), pool).await?;
        Ok(self.total(n))
    }
}

/// A row total: exact under the cap, a lower bound at it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowTotal {
    Exact(i64),
    AtLeast(i64),
}

impl RowTotal {
    /// The exact count, `None` at the cap.
    pub(crate) fn exact(self) -> Option<i64> {
        match self {
            Self::Exact(n) => Some(n),
            Self::AtLeast(_) => None,
        }
    }

    /// The number to show: the count, or the cap.
    pub(crate) fn shown(self) -> i64 {
        match self {
            Self::Exact(n) | Self::AtLeast(n) => n,
        }
    }

    /// "1 row", "24 rows", "10,000+ rows".
    pub(crate) fn label(self, unit: (&str, &str)) -> String {
        match self {
            Self::Exact(1) => format!("1 {}", unit.0),
            Self::Exact(n) => format!("{} {}", thousands(n), unit.1),
            Self::AtLeast(n) => format!("{}+ {}", thousands(n), unit.1),
        }
    }
}

fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every backend reads at most `cap + 1` rows: the LIMIT sits in a
    /// derived table, which MySQL allows (unlike `IN (… LIMIT)`).
    #[test]
    fn the_bounded_count_limits_a_derived_table_on_every_backend() {
        use crate::core::{Filter, Model as _, Op, SqlValue, WhereExpr};
        let schema = crate::orm::audit::AuditLog::SCHEMA;
        let select = SelectQuery {
            where_clause: WhereExpr::and_predicates(vec![Filter::new(
                "operation",
                Op::Eq,
                SqlValue::String("create".into()),
            )]),
            ..SelectQuery::new(schema)
        };
        let query = CountCap::new(5).bounded(select);
        let dialects: [(&str, &dyn crate::sql::Dialect); 3] = [
            ("pg", &crate::sql::Postgres),
            ("mysql", &crate::sql::MySql),
            ("sqlite", &crate::sql::Sqlite),
        ];
        for (name, d) in dialects {
            let stmt = d.compile_count(&query).unwrap();
            let sql = stmt.sql.to_lowercase();
            assert!(
                sql.starts_with("select count(*) from (select "),
                "{name}: {sql}"
            );
            assert!(sql.contains(" limit "), "{name}: {sql}");
            assert!(sql.contains(") as "), "{name}: {sql}");
            assert!(
                stmt.params().iter().any(|p| matches!(p, SqlValue::I64(6)))
                    || sql.contains("limit 6"),
                "{name}: probe is cap + 1: {sql} {:?}",
                stmt.params()
            );
        }
    }

    #[test]
    fn a_count_past_the_cap_is_a_lower_bound() {
        let cap = CountCap::new(5);
        assert_eq!(cap.total(5), RowTotal::Exact(5));
        assert_eq!(cap.total(6), RowTotal::AtLeast(5));
        assert_eq!(
            RowTotal::AtLeast(10_000).label(("row", "rows")),
            "10,000+ rows"
        );
        assert_eq!(RowTotal::Exact(1).label(("row", "rows")), "1 row");
        assert_eq!(
            RowTotal::Exact(1234567).label(("row", "rows")),
            "1,234,567 rows"
        );
        assert_eq!(RowTotal::Exact(0).label(("row", "rows")), "0 rows");
    }
}
