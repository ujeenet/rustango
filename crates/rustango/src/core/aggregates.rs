//! Aggregate builders with an optional `FILTER` clause and default.
//!
//! Count or sum only the rows that match a predicate, and fall back to
//! a value when the result set is empty. Also the `StdDev` and
//! `Variance` families. On MySQL the `FILTER (WHERE …)` clause is
//! rewritten as `CASE WHEN`.
//!
//! ```ignore
//! use rustango::core::aggregates::{count, sum, avg};
//! use rustango::core::Column as _;
//!
//! // One summary row: `.aggregate()` adds no GROUP BY.
//! let rows = Post::objects()
//!     .aggregate()
//!     .annotate("posts_total", count("id").into())
//!     .annotate("active_posts", count("id").filter(Post::active.eq(true)).into())
//!     .annotate(
//!         "revenue_or_zero",
//!         sum("price")
//!             .filter(Post::status.eq("published"))
//!             .default(0_i64)
//!             .into(),
//!     )
//!     .fetch(&pool).await?;
//! ```
//!
//! Each builder takes a typed column (`sum(Post::price)`, the strict
//! form), its SQL column name (`sum("price")`), or an expression:
//!
//! ```
//! # #[derive(rustango::Model)]
//! # #[rustango(table = "doc_agg_item")]
//! # pub struct Item { #[rustango(primary_key)] pub id: i64, pub price: f64, pub qty: i32 }
//! # fn main() {
//! use rustango::core::aggregates::sum;
//! use rustango::core::Column as _;
//! let query = Item::objects()
//!     .aggregate()
//!     .annotate("revenue", sum(Item::price.f() * Item::qty).into())
//!     .compile()
//!     .unwrap();
//! # let _ = query;
//! # }
//! ```
//!
//! ## What a total reads as
//!
//! | Over | `sum` | `avg` | `min` / `max` |
//! |---|---|---|---|
//! | an integer expression | `i64` | `f64` | `i64` |
//! | a `Decimal` | `Decimal` | `f64` | `Decimal` |
//! | a float | `f64` | `f64` | the float |
//!
//! An integer total or row past `i64` is an error on every backend, never a
//! wrong number. A `Decimal` with a float in one formula, or `/` on a
//! `Decimal`, is refused: use [`cast`](super::funcs::cast) or
//! [`decimal_div`](super::funcs::decimal_div).
//!
//! ## Wrap order
//!
//! `Filtered` always sits inside `Coalesced`, so the SQL is
//! `COALESCE(SUM(col) FILTER (WHERE pred), default)`. Chain order does
//! not matter; `.build()` lowers both fields.
//!
//! ## Dialect support
//!
//! | Aggregate / wrapper | PG | MySQL | SQLite |
//! |---|---|---|---|
//! | `Count` / `Sum` / `Avg` / `Max` / `Min` | ✓ | ✓ | ✓ |
//! | `CountDistinct` | ✓ | ✓ | ✓ (3.35+) |
//! | `StdDev` / `StdDevPop` | ✓ | ✓ (8.0+) | ✗ |
//! | `Variance` / `VariancePop` | ✓ | ✓ (8.0+) | ✗ |
//! | `Filtered { … }` (`FILTER (WHERE …)`) | ✓ native | ✓ via `CASE WHEN` | ✓ native (3.30+) |
//! | `Coalesced { …, default }` (`COALESCE`) | ✓ | ✓ | ✓ |

use super::query::{AggFunc, AggregateExpr, WhereExpr};
use super::{AggArg, SqlValue};

/// Builder for an [`AggregateExpr`]. Start from a free function in
/// this module ([`count`], [`sum`], …) and pass the result to anything
/// taking an [`AggregateExpr`] via `.into()`, such as `.annotate(..)`.
#[must_use]
pub struct AggregateBuilder {
    kind: AggregateExpr,
    filter: Option<WhereExpr>,
    default: Option<SqlValue>,
}

impl AggregateBuilder {
    fn new(kind: AggregateExpr) -> Self {
        Self {
            kind,
            filter: None,
            default: None,
        }
    }

    /// Count only the rows matching `predicate`. PG and SQLite 3.30+
    /// get `FILTER (WHERE …)`; MySQL gets
    /// `<agg>(CASE WHEN … THEN <arg> END)`. The predicate takes the
    /// same shape as a `where_()` clause.
    ///
    /// ```ignore
    /// count("id").filter(Post::status.eq("published").and(Post::pages.gt(100)))
    /// ```
    pub fn filter(mut self, predicate: impl Into<WhereExpr>) -> Self {
        self.filter = Some(predicate.into());
        self
    }

    /// Fall back to `value` when the queryset matches no rows and the
    /// aggregate would be `NULL`. Emits `COALESCE`.
    ///
    /// ```ignore
    /// sum("price").default(0_i64)
    /// // → COALESCE(SUM("price"), 0)
    /// ```
    pub fn default(mut self, value: impl Into<SqlValue>) -> Self {
        self.default = Some(value.into());
        self
    }

    /// Finalize to an [`AggregateExpr`]. Same as `Into<AggregateExpr>`,
    /// but a method helps when type inference needs it. With both set,
    /// `Filtered` goes inside `Coalesced`.
    #[must_use]
    pub fn build(self) -> AggregateExpr {
        let mut out = self.kind;
        if let Some(f) = self.filter {
            out = AggregateExpr::Filtered {
                inner: Box::new(out),
                filter: f,
            };
        }
        if let Some(d) = self.default {
            out = AggregateExpr::Coalesced {
                inner: Box::new(out),
                default: d,
            };
        }
        out
    }
}

impl From<AggregateBuilder> for AggregateExpr {
    fn from(b: AggregateBuilder) -> Self {
        b.build()
    }
}

/// `COUNT(column)` — counts non-NULL values in `column`. For
/// `COUNT(*)`, use [`count_all`].
#[must_use]
pub fn count(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(AggFunc::Count, arg.into_agg_arg()))
}

/// `COUNT(*)` — counts every row regardless of NULL.
#[must_use]
pub fn count_all() -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::CountAll)
}

/// `COUNT(DISTINCT column)` — counts distinct non-NULL values.
#[must_use]
pub fn count_distinct(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::distinct(AggFunc::Count, arg.into_agg_arg()))
}

/// `SUM(column)`. Combined with `.default(0)`, an empty result set
/// reads back as zero instead of `NULL`.
#[must_use]
pub fn sum(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(AggFunc::Sum, arg.into_agg_arg()))
}

/// `AVG(column)`.
#[must_use]
pub fn avg(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(AggFunc::Avg, arg.into_agg_arg()))
}

/// `MAX(column)`.
#[must_use]
pub fn max(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(AggFunc::Max, arg.into_agg_arg()))
}

/// `MIN(column)`.
#[must_use]
pub fn min(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(AggFunc::Min, arg.into_agg_arg()))
}

/// `ANY_VALUE(column)` — any one value from the group. Use it to
/// select a column that is not in GROUP BY. Emits `any_value()` on PG
/// 16+, `ANY_VALUE()` on MySQL and `min()` on SQLite. PG below 16 has
/// no `any_value()`, so the server errors at run time.
#[must_use]
pub fn any_value(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(AggFunc::AnyValue, arg.into_agg_arg()))
}

/// `STDDEV_SAMP(column)` — sample standard deviation. Works on PG and
/// MySQL 8+. SQLite has no stddev, so the writer returns
/// `SqlError::AggregateNotSupportedInDialect`.
#[must_use]
pub fn stddev(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(AggFunc::StdDev, arg.into_agg_arg()))
}

/// `STDDEV_POP(column)` — population standard deviation. Same dialect
/// support as [`stddev`].
#[must_use]
pub fn stddev_pop(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(AggFunc::StdDevPop, arg.into_agg_arg()))
}

/// `VAR_SAMP(column)` — sample variance. Same dialect support as
/// [`stddev`].
#[must_use]
pub fn variance(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(AggFunc::Variance, arg.into_agg_arg()))
}

/// `VAR_POP(column)` — population variance. Same dialect support as
/// [`stddev`].
#[must_use]
pub fn variance_pop(arg: impl AggArg) -> AggregateBuilder {
    AggregateBuilder::new(AggregateExpr::over(
        AggFunc::VariancePop,
        arg.into_agg_arg(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Filter, Op};

    fn predicate(col: &'static str) -> WhereExpr {
        WhereExpr::Predicate(Filter {
            column: col,
            op: Op::Eq,
            value: SqlValue::Bool(true),
        })
    }

    #[test]
    fn bare_count_lowers_to_count_variant() {
        let e: AggregateExpr = count("id").into();
        assert!(e == AggregateExpr::Count(Some("id")));
    }

    #[test]
    fn count_all_emits_count_none() {
        let e: AggregateExpr = count_all().into();
        assert!(e == AggregateExpr::CountAll);
    }

    #[test]
    fn filter_wraps_in_filtered_variant() {
        let e: AggregateExpr = count("id").filter(predicate("active")).into();
        assert!(matches!(e, AggregateExpr::Filtered { .. }));
    }

    #[test]
    fn default_wraps_in_coalesced_variant() {
        let e: AggregateExpr = sum("price").default(0_i64).into();
        assert!(matches!(e, AggregateExpr::Coalesced { .. }));
    }

    #[test]
    fn filter_then_default_wraps_coalesced_outside_filtered() {
        let e: AggregateExpr = sum("price")
            .filter(predicate("active"))
            .default(0_i64)
            .into();
        match e {
            AggregateExpr::Coalesced { inner, .. } => match *inner {
                AggregateExpr::Filtered { inner, .. } => {
                    assert!(*inner == AggregateExpr::Sum("price"));
                }
                _ => panic!("expected Filtered inside Coalesced"),
            },
            _ => panic!("expected Coalesced at the top"),
        }
    }

    #[test]
    fn default_then_filter_still_wraps_coalesced_outside_filtered() {
        // Chain order does not matter; `.build()` lowers both fields.
        let e: AggregateExpr = sum("price")
            .default(0_i64)
            .filter(predicate("active"))
            .into();
        match e {
            AggregateExpr::Coalesced { inner, .. } => match *inner {
                AggregateExpr::Filtered { .. } => {}
                _ => panic!("expected Filtered inside Coalesced"),
            },
            _ => panic!("expected Coalesced at the top"),
        }
    }

    #[test]
    fn a_column_name_and_the_shortcut_lower_alike() {
        assert_eq!(stddev("x").build(), AggregateExpr::StdDev("x"));
        assert_eq!(stddev_pop("x").build(), AggregateExpr::StdDevPop("x"));
        assert_eq!(variance("x").build(), AggregateExpr::Variance("x"));
        assert_eq!(variance_pop("x").build(), AggregateExpr::VariancePop("x"));
        assert_eq!(
            count_distinct("x").build(),
            AggregateExpr::CountDistinct("x")
        );
    }
}
