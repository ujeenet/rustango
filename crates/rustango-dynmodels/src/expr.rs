//! Rules as data: the condition of a check or a partial index. No SQL text
//! can be given; the ORM writes it.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use rust_decimal::Decimal;
use rustango::core::{ColumnFilter, Expr, FieldType, Filter, Op, SqlValue, WhereExpr};
use uuid::Uuid;

use super::DynIdent;

/// A typed value in a spec.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(String),
    Decimal(Decimal),
    DateTime(DateTime<Utc>),
    Date(NaiveDate),
    Time(NaiveTime),
    Uuid(Uuid),
}

macro_rules! from {
    ($($ty:ty => $variant:ident),* $(,)?) => {
        $(impl From<$ty> for DynValue {
            fn from(v: $ty) -> Self {
                Self::$variant(v.into())
            }
        })*
    };
}
from! {
    i32 => Int, i64 => Int, f64 => Float, bool => Bool, &str => Text, String => Text,
    Decimal => Decimal, DateTime<Utc> => DateTime, NaiveDate => Date, NaiveTime => Time,
    Uuid => Uuid,
}

impl DynValue {
    /// `None` for a type no rule holds, such as JSON.
    pub(crate) fn of(value: SqlValue) -> Option<Self> {
        Some(match value {
            SqlValue::I16(n) => Self::Int(n.into()),
            SqlValue::I32(n) => Self::Int(n.into()),
            SqlValue::I64(n) => Self::Int(n),
            SqlValue::F32(n) => Self::Float(n.into()),
            SqlValue::F64(n) => Self::Float(n),
            SqlValue::Bool(b) => Self::Bool(b),
            SqlValue::String(s) => Self::Text(s),
            SqlValue::Decimal(d) => Self::Decimal(d),
            SqlValue::DateTime(t) => Self::DateTime(t),
            SqlValue::Date(d) => Self::Date(d),
            SqlValue::Time(t) => Self::Time(t),
            SqlValue::Uuid(u) => Self::Uuid(u),
            _ => return None,
        })
    }

    /// As a column of type `ty` holds it; `None` when it cannot.
    #[must_use]
    pub fn as_type(&self, ty: FieldType) -> Option<SqlValue> {
        use FieldType as T;
        Some(match (self, ty) {
            (Self::Int(n), T::I16) => SqlValue::I16((*n).try_into().ok()?),
            (Self::Int(n), T::I32) => SqlValue::I32((*n).try_into().ok()?),
            (Self::Int(n), T::I64) => SqlValue::I64(*n),
            (Self::Int(n), T::Decimal) => SqlValue::Decimal((*n).into()),
            (Self::Int(n), T::F32 | T::F64) => {
                // Past 2^53 a float names another number.
                let n = i32::try_from(*n).ok()?;
                SqlValue::F64(n.into())
            }
            (Self::Float(v), T::F64) if v.is_finite() => SqlValue::F64(*v),
            #[allow(clippy::cast_possible_truncation)] // Rounds, as the column does.
            (Self::Float(v), T::F32) if (*v as f32).is_finite() => SqlValue::F32(*v as f32),
            (Self::Bool(b), T::Bool) => SqlValue::Bool(*b),
            (Self::Text(s), T::String) => SqlValue::String(s.clone()),
            (Self::Decimal(d), T::Decimal) => SqlValue::Decimal(*d),
            (Self::DateTime(t), T::DateTime) => SqlValue::DateTime(*t),
            (Self::Date(d), T::Date) => SqlValue::Date(*d),
            (Self::Time(t), T::Time) => SqlValue::Time(*t),
            (Self::Uuid(u), T::Uuid) => SqlValue::Uuid(*u),
            _ => return None,
        })
    }
}

/// One side of a comparison.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynExpr {
    Column(DynIdent),
    Value(DynValue),
}

impl DynExpr {
    #[must_use]
    pub fn column(name: DynIdent) -> Self {
        Self::Column(name)
    }

    #[must_use]
    pub fn value(value: impl Into<DynValue>) -> Self {
        Self::Value(value.into())
    }

    /// `self <op> right`; `self` must be a column.
    #[must_use]
    pub fn compare(self, op: DynOp, right: Self) -> DynCondition {
        DynCondition::Compare {
            left: self,
            op,
            right,
        }
    }

    #[must_use]
    pub fn is_null(self) -> DynCondition {
        DynCondition::IsNull(self)
    }

    fn named(&self) -> Option<&DynIdent> {
        match self {
            Self::Column(c) => Some(c),
            Self::Value(_) => None,
        }
    }
}

/// How two sides are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynOp {
    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
}

impl DynOp {
    const fn op(self) -> Op {
        match self {
            Self::Eq => Op::Eq,
            Self::Ne => Op::Ne,
            Self::Lt => Op::Lt,
            Self::Lte => Op::Lte,
            Self::Gt => Op::Gt,
            Self::Gte => Op::Gte,
        }
    }
}

/// A yes-or-no question about one row.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynCondition {
    /// The left side is a column.
    Compare {
        left: DynExpr,
        op: DynOp,
        right: DynExpr,
    },
    IsNull(DynExpr),
    And(Vec<DynCondition>),
    Or(Vec<DynCondition>),
    Not(Box<DynCondition>),
}

/// More than any rule a person writes.
const MAX_PARTS: usize = 100;
const MAX_DEPTH: usize = 20;

/// The lasting name and the type of a column, by its name.
pub(crate) type ColumnOf<'a> = &'a dyn Fn(&str) -> Option<(&'static str, FieldType)>;

impl DynCondition {
    #[must_use]
    pub fn negate(self) -> Self {
        Self::Not(Box::new(self))
    }

    /// Every column it names. All that asks what a condition uses goes through here.
    #[must_use]
    pub fn columns(&self) -> Vec<&DynIdent> {
        match self {
            Self::Compare { left, right, .. } => {
                left.named().into_iter().chain(right.named()).collect()
            }
            Self::IsNull(e) => e.named().into_iter().collect(),
            Self::And(xs) | Self::Or(xs) => xs.iter().flat_map(Self::columns).collect(),
            Self::Not(x) => x.columns(),
        }
    }

    /// The one rewrite of a renamed column.
    #[cfg_attr(not(feature = "tables"), allow(dead_code))]
    pub(crate) fn rename_column(&mut self, from: &DynIdent, to: &DynIdent) {
        let one = |e: &mut DynExpr| {
            if e.named() == Some(from) {
                *e = DynExpr::Column(to.clone());
            }
        };
        match self {
            Self::Compare { left, right, .. } => {
                one(left);
                one(right);
            }
            Self::IsNull(e) => one(e),
            Self::And(xs) | Self::Or(xs) => {
                for x in xs {
                    x.rename_column(from, to);
                }
            }
            Self::Not(x) => x.rename_column(from, to),
        }
    }

    /// As the ORM's own condition.
    #[cfg_attr(not(feature = "tables"), allow(dead_code))]
    pub(crate) fn to_where(&self, column: ColumnOf<'_>) -> Result<WhereExpr, String> {
        self.lower(column, 0, &mut 0)
    }

    fn lower(
        &self,
        column: ColumnOf<'_>,
        depth: usize,
        parts: &mut usize,
    ) -> Result<WhereExpr, String> {
        *parts += 1;
        if *parts > MAX_PARTS || depth > MAX_DEPTH {
            return Err("the condition is too long".to_owned());
        }
        let col = |e: &DynExpr| match e.named() {
            Some(c) => {
                column(c.as_str()).ok_or_else(|| format!("the condition names no column `{c}`"))
            }
            None => Err("the left side of a condition must be a column".to_owned()),
        };
        let mut all = |xs: &[Self]| -> Result<Vec<WhereExpr>, String> {
            if xs.is_empty() {
                return Err("an empty list of conditions".to_owned());
            }
            xs.iter()
                .map(|x| x.lower(column, depth + 1, parts))
                .collect()
        };
        Ok(match self {
            Self::Compare { left, op, right } => {
                let (name, ty) = col(left)?;
                if matches!(ty, FieldType::Json | FieldType::Binary) {
                    return Err(format!("`{name}` has a type that cannot be compared"));
                }
                match right {
                    DynExpr::Column(_) => {
                        let (other, right_ty) = col(right)?;
                        if ty != right_ty {
                            return Err(format!("`{name}` and `{other}` have different types"));
                        }
                        let right = Expr::Column(other);
                        WhereExpr::ColumnCompare(ColumnFilter::new(name, op.op(), right))
                    }
                    DynExpr::Value(v) => {
                        let v = v
                            .as_type(ty)
                            .ok_or_else(|| format!("the value does not fit `{name}`"))?;
                        WhereExpr::Predicate(Filter::new(name, op.op(), v))
                    }
                }
            }
            Self::IsNull(e) => {
                WhereExpr::Predicate(Filter::new(col(e)?.0, Op::IsNull, SqlValue::Bool(true)))
            }
            Self::And(xs) => WhereExpr::And(all(xs)?),
            Self::Or(xs) => WhereExpr::Or(all(xs)?),
            Self::Not(x) => WhereExpr::Not(Box::new(x.lower(column, depth + 1, parts)?)),
        })
    }
}
