//! The type an expression gives, as far as the ORM can tell. The writer and
//! the row decoder both ask here, so they agree on a total's type.

use super::expr::{BinOp, Expr, ScalarFn};
use super::funcs::DECIMAL_DIV_PLACES;
use super::query::{AggFunc, AggregateExpr};
use super::{DecimalSpec, FieldSchema, FieldType, SqlValue, WindowExpr, WindowFn};
use std::iter;

/// A column's or expression's type, and the scale a sized decimal reads at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ValueType {
    pub(crate) ty: FieldType,
    pub(crate) scale: Option<DecimalSpec>,
}

/// Finds a column by its alias, if it has one, and its name.
pub(crate) type FindColumn<'a> = &'a dyn Fn(Option<&str>, &str) -> Option<&'static FieldSchema>;

impl ValueType {
    pub(crate) fn of(field: &FieldSchema) -> Self {
        Self {
            ty: field.ty,
            scale: field.decimal,
        }
    }

    fn plain(ty: FieldType) -> Self {
        Self { ty, scale: None }
    }

    /// `places` past what a decimal holds leaves it unsized.
    fn decimal(places: Option<u32>) -> Self {
        let places = places.filter(|p| *p <= DecimalSpec::MAX_DIGITS);
        Self {
            ty: FieldType::Decimal,
            scale: places.map(|p| DecimalSpec::new(DecimalSpec::MAX_DIGITS, p)),
        }
    }

    pub(crate) fn is_int(self) -> bool {
        matches!(self.ty, FieldType::I16 | FieldType::I32 | FieldType::I64)
    }

    pub(crate) fn is_float(self) -> bool {
        matches!(self.ty, FieldType::F32 | FieldType::F64)
    }

    /// Digits after the point; `None` for an unsized decimal.
    fn places(self) -> Option<u32> {
        if self.is_int() {
            return Some(0);
        }
        self.scale.map(DecimalSpec::decimal_places)
    }

    /// The type of `self <op> other`.
    fn combine(self, op: BinOp, other: Self) -> Option<Self> {
        match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {}
            _ if op.is_bitwise() => {
                return (self.is_int() && other.is_int()).then(|| Self::plain(FieldType::I64));
            }
            _ => return None,
        }
        let number = |t: Self| t.is_int() || t.is_float() || t.ty == FieldType::Decimal;
        if !number(self) || !number(other) {
            return None;
        }
        if self.is_int() && other.is_int() {
            return Some(Self::plain(FieldType::I64));
        }
        if self.is_float() || other.is_float() {
            return Some(Self::plain(FieldType::F64));
        }
        let places = self.places().zip(other.places());
        Some(Self::decimal(match op {
            BinOp::Mul => places.map(|(a, b)| a + b),
            BinOp::Add | BinOp::Sub => places.map(|(a, b)| a.max(b)),
            _ => None,
        }))
    }
}

/// The one type `values` share, a bare NULL left out.
fn shared<'e>(values: impl Iterator<Item = &'e Expr>, column: FindColumn<'_>) -> Option<ValueType> {
    values
        .filter(|v| !matches!(v, Expr::Literal(SqlValue::Null)))
        .map(|v| value_type(v, column))
        .reduce(|a, b| {
            let (a, b) = (a?, b?);
            // Numbers widen as in a sum; anything else has to be the same.
            if a == b {
                Some(a)
            } else {
                a.combine(BinOp::Add, b)
            }
        })?
}

/// `expr`'s type, or `None` when it cannot be told.
pub(crate) fn value_type(expr: &Expr, column: FindColumn<'_>) -> Option<ValueType> {
    match expr {
        Expr::Literal(SqlValue::Decimal(d)) => Some(ValueType::decimal(Some(d.scale()))),
        Expr::Literal(v) => v.field_type().map(ValueType::plain),
        Expr::Column(c) => column(None, c).map(ValueType::of),
        Expr::AliasedColumn { alias, column: c } => column(Some(alias), c).map(ValueType::of),
        Expr::BinOp { left, op, right } => {
            value_type(left, column)?.combine(*op, value_type(right, column)?)
        }
        Expr::Cast { ty, .. } => Some(ValueType::plain(*ty)),
        Expr::Case { branches, default } => shared(
            branches.iter().map(|b| &b.then).chain(default.as_deref()),
            column,
        ),
        Expr::Function { kind, args } => function_type(*kind, args, column),
        _ => None,
    }
}

fn function_type(kind: ScalarFn, args: &[Expr], column: FindColumn<'_>) -> Option<ValueType> {
    use ScalarFn as F;
    match kind {
        F::Abs | F::NullIf => value_type(args.first()?, column),
        F::Coalesce | F::Greatest | F::Least => shared(args.iter(), column),
        F::Floor | F::Ceil => {
            let t = value_type(args.first()?, column)?;
            match t.ty {
                FieldType::Decimal => Some(ValueType::decimal(Some(0))),
                _ if t.is_float() => Some(ValueType::plain(FieldType::F64)),
                _ => t.is_int().then_some(ValueType::plain(FieldType::I64)),
            }
        }
        // PostgreSQL rounds an integer to a float, so only the others are told.
        F::Round => {
            let t = value_type(args.first()?, column)?;
            let places = match args.get(1) {
                None => Some(0),
                Some(Expr::Literal(SqlValue::I32(n))) => u32::try_from(*n).ok(),
                Some(Expr::Literal(SqlValue::I64(n))) => u32::try_from(*n).ok(),
                Some(_) => None,
            };
            match t.ty {
                FieldType::Decimal => Some(ValueType::decimal(places)),
                _ => t.is_float().then_some(t),
            }
        }
        F::Length
        | F::Position
        | F::JsonArrayLength
        | F::ExtractYear
        | F::ExtractQuarter
        | F::ExtractMonth
        | F::ExtractWeek
        | F::ExtractWeekDay
        | F::ExtractDay
        | F::ExtractHour
        | F::ExtractMinute
        | F::ExtractSecond => Some(ValueType::plain(FieldType::I32)),
        F::Now | F::NowPlusSecs => Some(ValueType::plain(FieldType::DateTime)),
        F::TruncDate | F::DateBucket { .. } => Some(ValueType::plain(FieldType::Date)),
        F::Sin | F::Cos | F::Tan | F::Atan2 | F::Radians | F::Degrees => {
            Some(ValueType::plain(FieldType::F64))
        }
        F::DecimalDiv => Some(ValueType::decimal(Some(DECIMAL_DIV_PLACES))),
        _ => None,
    }
}

/// The type a group key or a MAX of `expr` reads as: a column's own, while the
/// writer makes any other integer 64 bits wide.
pub(crate) fn read_type(expr: &Expr, column: FindColumn<'_>) -> Option<ValueType> {
    let t = value_type(expr, column)?;
    Some(match expr {
        Expr::Column(_) | Expr::AliasedColumn { .. } => t,
        _ if t.is_int() => ValueType::plain(FieldType::I64),
        _ => t,
    })
}

/// The type a total has beyond what the database reports: SQLite would read a
/// decimal total as a float and a date as text. `None` for a plain number.
pub(crate) fn total_type(expr: &AggregateExpr, column: FindColumn<'_>) -> Option<ValueType> {
    match expr {
        AggregateExpr::Agg { func, arg, .. } => {
            let t = value_type(arg, column)?;
            match func {
                AggFunc::Max | AggFunc::Min | AggFunc::AnyValue => read_type(arg, column),
                AggFunc::Sum => (t.ty == FieldType::Decimal).then_some(t),
                _ => None,
            }
        }
        AggregateExpr::Filtered { inner, .. } | AggregateExpr::Coalesced { inner, .. } => {
            total_type(inner, column)
        }
        AggregateExpr::Window(w) => window_type(w, column),
        _ => None,
    }
}

/// [`total_type`] of a window function. A rank or a count is a plain number.
fn window_type(w: &WindowExpr, column: FindColumn<'_>) -> Option<ValueType> {
    let arg = w.args.first()?;
    match w.kind {
        WindowFn::Sum => value_type(arg, column).filter(|t| t.ty == FieldType::Decimal),
        WindowFn::Min | WindowFn::Max | WindowFn::FirstValue | WindowFn::LastValue => {
            read_type(arg, column)
        }
        // The third argument fills a missing row.
        WindowFn::Lag | WindowFn::Lead => shared(iter::once(arg).chain(w.args.get(2)), column),
        _ => None,
    }
}
