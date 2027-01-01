//! Window functions: `OVER (…)` with partition, order and frame
//! clauses.
//!
//! Every backend rustango supports has native window syntax
//! (PG 9.0+, MySQL 8.0+, SQLite 3.25+), so the SQL is the same on all
//! three.
//!
//! ```ignore
//! use rustango::core::window::{rank, row_number, lag};
//! use rustango::core::SqlValue;
//!
//! // "Rank users by score within each tenant" — the canonical
//! // window-function use case. Lives in the SELECT list via
//! // `annotate()`.
//! User::objects()
//!     .aggregate()
//!     .annotate(
//!         "tenant_rank",
//!         rank().partition_by("tenant_id").order_by(&[("score", true)]),
//!     )
//!     .compile()?;
//!
//! // Lag with a fallback value when there's no prior row. LAG itself
//! // returns NULL on the partition boundary; passing a `Some(default)`
//! // tells the SQL function to substitute it. Builder ends with
//! // `.into()` to lower into the `AggregateExpr` slot `annotate` takes.
//! Event::objects()
//!     .aggregate()
//!     .annotate(
//!         "prev_count",
//!         lag("count", 1, Some(SqlValue::I64(0)))
//!             .partition_by("user_id")
//!             .order_by(&[("day", false)])
//!             .into(),
//!     )
//!     .compile()?;
//! ```
//!
//! ## Where they are allowed
//!
//! SQL allows a window function only in the **SELECT list** and in
//! **ORDER BY**. It is rejected in `WHERE`, `HAVING`, `GROUP BY`,
//! `UPDATE SET`, `JOIN ON` and `RETURNING`.
//!
//! The IR does not check this, so `set_expr(..., row_number())`
//! compiles but fails when it runs. Build window expressions with
//! [`crate::query::AggregateBuilder::annotate`]. To filter on a window
//! result, wrap the windowed select in a subquery and filter that.
//!
//! ## Builder shape
//!
//! Each constructor ([`row_number`], [`rank`], [`lag`], …) returns a
//! [`WindowBuilder`] with three chainable modifiers:
//!
//! - `.partition_by(col)` — add a `PARTITION BY` column; call it again
//!   for more columns.
//! - `.order_by(&[("col", desc)])` — add `ORDER BY` columns.
//! - `.frame(WindowFrame::rows(start, end))` — set the `ROWS`/`RANGE` frame.
//!
//! The builder lowers through `Into<AggregateExpr>` for `annotate()`,
//! and `Into<Expr>` for the rest of the IR.

#![deny(clippy::exhaustive_structs)]

use super::expr::Expr;
use super::query::{AggregateExpr, OrderClause};
use super::SqlValue;
use super::{ColumnRef, IntoWindowOrder};

/// Which window function to emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WindowFn {
    /// `ROW_NUMBER()` — sequential row index within the partition.
    RowNumber,
    /// `RANK()` — rank within partition with gaps on ties.
    Rank,
    /// `DENSE_RANK()` — rank within partition without gaps.
    DenseRank,
    /// `NTILE(buckets)` — divide partition into `buckets` groups.
    Ntile,
    /// `LAG(value, offset, default)` — value from the row `offset`
    /// rows before the current row in the partition.
    Lag,
    /// `LEAD(value, offset, default)` — value from the row `offset`
    /// rows after the current row in the partition.
    Lead,
    /// `FIRST_VALUE(expr)` — value from the first row in the
    /// partition/frame.
    FirstValue,
    /// `LAST_VALUE(expr)` — value from the last row in the
    /// partition/frame.
    LastValue,
    /// `SUM(expr)` used as a window — running / partitioned total.
    Sum,
    /// `AVG(expr)` used as a window — partitioned / running mean.
    Avg,
    /// `MIN(expr)` used as a window — partitioned / running minimum.
    Min,
    /// `MAX(expr)` used as a window — partitioned / running maximum.
    Max,
    /// `COUNT(expr)` / `COUNT(*)` used as a window — partitioned /
    /// running count. Empty args render `COUNT(*)`.
    Count,
}

/// `ROWS` vs `RANGE` frame mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameKind {
    /// `ROWS BETWEEN …` — physical row offsets.
    Rows,
    /// `RANGE BETWEEN …` — logical value ranges relative to the
    /// current row's ORDER BY key.
    Range,
}

/// One end of a frame range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameBoundary {
    /// `UNBOUNDED PRECEDING`.
    UnboundedPreceding,
    /// `<n> PRECEDING`.
    Preceding(i64),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `<n> FOLLOWING`.
    Following(i64),
    /// `UNBOUNDED FOLLOWING`.
    UnboundedFollowing,
}

/// Frame specification — `ROWS|RANGE BETWEEN <start> AND <end>`
/// (when `end` is `Some`) or just `ROWS|RANGE <start>` (when `end`
/// is `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WindowFrame {
    pub kind: FrameKind,
    pub start: FrameBoundary,
    pub end: Option<FrameBoundary>,
}

impl WindowFrame {
    /// A `kind` frame `BETWEEN start AND end`, or just `start` when `end` is `None`.
    #[must_use]
    pub const fn new(kind: FrameKind, start: FrameBoundary, end: Option<FrameBoundary>) -> Self {
        Self { kind, start, end }
    }

    /// `ROWS BETWEEN start AND end`.
    #[must_use]
    pub const fn rows(start: FrameBoundary, end: FrameBoundary) -> Self {
        Self::new(FrameKind::Rows, start, Some(end))
    }

    /// `RANGE BETWEEN start AND end`.
    #[must_use]
    pub const fn range(start: FrameBoundary, end: FrameBoundary) -> Self {
        Self::new(FrameKind::Range, start, Some(end))
    }
}

/// Window-expression IR. Carries the function kind, its arguments
/// (e.g. `LAG`'s expr/offset/default), and the OVER clause.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct WindowExpr {
    pub kind: WindowFn,
    pub args: Vec<Expr>,
    pub partition_by: Vec<&'static str>,
    pub order_by: Vec<OrderClause>,
    pub frame: Option<WindowFrame>,
    /// Which `partition_by` / `order_by` entries came from typed columns:
    /// SQL columns already, so a field spelled the same must not win.
    pub(crate) typed: TypedKeys,
}

/// Per-entry flags for [`WindowExpr`]; an entry past the end is a name.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TypedKeys {
    partition: Vec<bool>,
    order: Vec<bool>,
}

impl TypedKeys {
    pub(crate) fn partition(&self, i: usize) -> bool {
        self.partition.get(i).copied().unwrap_or(false)
    }

    pub(crate) fn order(&self, i: usize) -> bool {
        self.order.get(i).copied().unwrap_or(false)
    }
}

impl WindowExpr {
    /// `kind(args) OVER ()`; set the partition, order and frame fields after.
    #[must_use]
    pub fn new(kind: WindowFn, args: Vec<Expr>) -> Self {
        Self {
            kind,
            args,
            partition_by: Vec::new(),
            order_by: Vec::new(),
            frame: None,
            typed: TypedKeys::default(),
        }
    }
}

/// Fluent wrapper around a [`WindowExpr`]. Build one with the free
/// functions in this module ([`row_number`], [`rank`], …), then pass
/// it where `impl Into<Expr>` or `impl Into<AggregateExpr>` is
/// expected.
#[must_use]
pub struct WindowBuilder {
    inner: WindowExpr,
}

impl WindowBuilder {
    fn new(kind: WindowFn, args: Vec<Expr>) -> Self {
        Self {
            inner: WindowExpr {
                kind,
                args,
                partition_by: Vec::new(),
                order_by: Vec::new(),
                frame: None,
                typed: TypedKeys::default(),
            },
        }
    }

    /// Add a `PARTITION BY` column: a typed column (`Post::status`), or a
    /// field or column name. Call it again for more; they keep call
    /// order. Resolved by `AggregateBuilder::compile`.
    pub fn partition_by<C: ColumnRef>(mut self, column: C) -> Self {
        let w = &mut self.inner;
        w.typed.partition.resize(w.partition_by.len(), false);
        w.typed.partition.push(C::TYPED);
        w.partition_by.push(column.column_ref());
        self
    }

    /// Add `ORDER BY` keys: `Post::day.desc()` or `&[("day", true)]`.
    /// Later calls append after earlier ones.
    pub fn order_by<O: IntoWindowOrder>(mut self, items: O) -> Self {
        let w = &mut self.inner;
        w.typed.order.resize(w.order_by.len(), false);
        let keys = items.into_window_order();
        w.typed
            .order
            .extend(std::iter::repeat_n(O::TYPED, keys.len()));
        w.order_by.extend(keys);
        self
    }

    /// Set the frame clause. Replaces any previous frame.
    pub fn frame(mut self, frame: WindowFrame) -> Self {
        self.inner.frame = Some(frame);
        self
    }

    /// Finish and return an [`Expr`]. Same as `Into<Expr>::into(b)`,
    /// for when type inference needs help.
    #[must_use]
    pub fn build(self) -> Expr {
        Expr::Window(Box::new(self.inner))
    }
}

impl From<WindowBuilder> for Expr {
    fn from(b: WindowBuilder) -> Self {
        b.build()
    }
}

impl From<WindowBuilder> for AggregateExpr {
    fn from(b: WindowBuilder) -> Self {
        AggregateExpr::Window(Box::new(b.inner))
    }
}

// ---------------------------------------------------------------- builders

/// `ROW_NUMBER() OVER (…)` — sequential 1-based row index within
/// the partition. Ordering is required for deterministic output.
#[must_use]
pub fn row_number() -> WindowBuilder {
    WindowBuilder::new(WindowFn::RowNumber, vec![])
}

/// `RANK() OVER (…)` — rank within partition; tied rows share a
/// rank and the next row's rank skips ahead (e.g., 1, 2, 2, 4).
#[must_use]
pub fn rank() -> WindowBuilder {
    WindowBuilder::new(WindowFn::Rank, vec![])
}

/// `DENSE_RANK() OVER (…)` — rank within partition; tied rows share
/// a rank but the next row's rank doesn't skip (e.g., 1, 2, 2, 3).
#[must_use]
pub fn dense_rank() -> WindowBuilder {
    WindowBuilder::new(WindowFn::DenseRank, vec![])
}

/// `NTILE(buckets) OVER (…)` — divide the partition's rows into
/// `buckets` approximately-equal groups.
#[must_use]
pub fn ntile(buckets: i64) -> WindowBuilder {
    WindowBuilder::new(WindowFn::Ntile, vec![Expr::Literal(SqlValue::I64(buckets))])
}

/// `LAG(<column>, <offset>, <default>) OVER (…)` — value from the
/// row `offset` rows before the current one. Use `offset = 1` for the
/// previous row. `default = None` omits the third argument, so an
/// out-of-range row gives NULL.
#[must_use]
pub fn lag(column: impl ColumnRef, offset: i64, default: Option<SqlValue>) -> WindowBuilder {
    let mut args = vec![
        Expr::Column(column.column_ref()),
        Expr::Literal(SqlValue::I64(offset)),
    ];
    if let Some(d) = default {
        args.push(Expr::Literal(d));
    }
    WindowBuilder::new(WindowFn::Lag, args)
}

/// `LEAD(<column>, <offset>, <default>) OVER (…)` — value from the
/// row `offset` rows after the current row.
#[must_use]
pub fn lead(column: impl ColumnRef, offset: i64, default: Option<SqlValue>) -> WindowBuilder {
    let mut args = vec![
        Expr::Column(column.column_ref()),
        Expr::Literal(SqlValue::I64(offset)),
    ];
    if let Some(d) = default {
        args.push(Expr::Literal(d));
    }
    WindowBuilder::new(WindowFn::Lead, args)
}

/// `FIRST_VALUE(<column>) OVER (…)` — value of `column` from the
/// first row of the partition/frame.
#[must_use]
pub fn first_value(column: impl ColumnRef) -> WindowBuilder {
    WindowBuilder::new(
        WindowFn::FirstValue,
        vec![Expr::Column(column.column_ref())],
    )
}

/// `LAST_VALUE(<column>) OVER (…)` — value of `column` from the
/// last row of the partition/frame.
#[must_use]
pub fn last_value(column: impl ColumnRef) -> WindowBuilder {
    WindowBuilder::new(WindowFn::LastValue, vec![Expr::Column(column.column_ref())])
}

/// `SUM(<column>) OVER (…)` — a running or partitioned total, of the same
/// value kind as the plain `sum`: `I64`, `F64` or `Decimal`.
///
/// With an `ORDER BY` and no [`WindowBuilder::frame`], SQL defaults to
/// `RANGE UNBOUNDED PRECEDING .. CURRENT ROW`, so rows with equal
/// ORDER BY keys share the same total. Add `.frame(...)` to get `ROWS`
/// framing instead.
#[must_use]
pub fn sum_over(column: impl ColumnRef) -> WindowBuilder {
    WindowBuilder::new(WindowFn::Sum, vec![Expr::Column(column.column_ref())])
}

/// `AVG(<column>) OVER (…)` — partitioned / running mean, an `F64`. Same
/// framing note as [`sum_over`].
#[must_use]
pub fn avg_over(column: impl ColumnRef) -> WindowBuilder {
    WindowBuilder::new(WindowFn::Avg, vec![Expr::Column(column.column_ref())])
}

/// `MIN(<column>) OVER (…)` — partitioned / running minimum.
#[must_use]
pub fn min_over(column: impl ColumnRef) -> WindowBuilder {
    WindowBuilder::new(WindowFn::Min, vec![Expr::Column(column.column_ref())])
}

/// `MAX(<column>) OVER (…)` — partitioned / running maximum.
#[must_use]
pub fn max_over(column: impl ColumnRef) -> WindowBuilder {
    WindowBuilder::new(WindowFn::Max, vec![Expr::Column(column.column_ref())])
}

/// `COUNT(*) OVER (…)` — partitioned / running row count. For
/// `COUNT(<column>)` (non-NULL only), use [`count_column_over`].
#[must_use]
pub fn count_over() -> WindowBuilder {
    WindowBuilder::new(WindowFn::Count, vec![])
}

/// `COUNT(<column>) OVER (…)` — partitioned / running count of
/// non-NULL `column` values.
#[must_use]
pub fn count_column_over(column: impl ColumnRef) -> WindowBuilder {
    WindowBuilder::new(WindowFn::Count, vec![Expr::Column(column.column_ref())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_number_has_no_args() {
        let b = row_number();
        assert!(b.inner.args.is_empty());
        assert_eq!(b.inner.kind, WindowFn::RowNumber);
    }

    #[test]
    fn lag_default_none_omits_default_arg() {
        let b = lag("price", 1, None);
        assert_eq!(b.inner.args.len(), 2);
    }

    #[test]
    fn lag_default_some_includes_default_arg() {
        let b = lag("price", 1, Some(SqlValue::I64(0)));
        assert_eq!(b.inner.args.len(), 3);
    }

    #[test]
    fn partition_by_appends() {
        let b = row_number()
            .partition_by("tenant_id")
            .partition_by("region");
        assert_eq!(b.inner.partition_by, vec!["tenant_id", "region"]);
    }

    #[test]
    fn order_by_appends_multiple() {
        let b = row_number().order_by(&[("score", true), ("id", false)]);
        assert_eq!(b.inner.order_by.len(), 2);
        assert_eq!(b.inner.order_by[0].column, "score");
        assert!(b.inner.order_by[0].desc);
        assert!(!b.inner.order_by[1].desc);
    }

    #[test]
    fn frame_replaces_prior() {
        let f1 = WindowFrame {
            kind: FrameKind::Rows,
            start: FrameBoundary::UnboundedPreceding,
            end: Some(FrameBoundary::CurrentRow),
        };
        let f2 = WindowFrame {
            kind: FrameKind::Range,
            start: FrameBoundary::Preceding(5),
            end: Some(FrameBoundary::Following(5)),
        };
        let b = row_number().frame(f1).frame(f2.clone());
        assert_eq!(b.inner.frame, Some(f2));
    }

    #[test]
    fn lowers_to_expr_window_variant() {
        let e: Expr = row_number().into();
        assert!(matches!(e, Expr::Window(_)));
    }

    #[test]
    fn lowers_to_aggregate_expr_window_variant() {
        let a: AggregateExpr = rank().partition_by("tenant_id").into();
        assert!(matches!(a, AggregateExpr::Window(_)));
    }
}
