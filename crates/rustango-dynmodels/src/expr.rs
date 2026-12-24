//! Formulas and rules as data: a calculated column, the condition of a check
//! or of a partial index. No SQL text can be given; the ORM writes it.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use rust_decimal::prelude::ToPrimitive as _;
use rust_decimal::Decimal;
use rustango::core::{FieldType, Op, SqlValue};
use uuid::Uuid;

use super::formula::DynFunction;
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
            (Self::Decimal(d), T::F32 | T::F64) => {
                return Self::Float(d.to_f64()?).as_type(ty);
            }
            (Self::DateTime(t), T::DateTime) => SqlValue::DateTime(*t),
            (Self::Date(d), T::Date) => SqlValue::Date(*d),
            (Self::Time(t), T::Time) => SqlValue::Time(*t),
            (Self::Uuid(u), T::Uuid) => SqlValue::Uuid(*u),
            _ => return None,
        })
    }
}

/// A formula over the columns of one row. Written as text it is
/// [`Self::parse`]; [`Display`](std::fmt::Display) gives the text back.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynExpr {
    Column(DynIdent),
    /// A column of a joined row, `customer.city`: only in a query.
    Joined {
        join: DynIdent,
        column: DynIdent,
    },
    Value(DynValue),
    Math {
        left: Box<DynExpr>,
        op: DynMathOp,
        right: Box<DynExpr>,
    },
    Call {
        function: DynFunction,
        args: Vec<DynExpr>,
    },
    /// The first branch whose condition is true, else `otherwise`, else empty.
    Case {
        when: Vec<DynWhen>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        otherwise: Option<Box<DynExpr>>,
    },
}

/// One branch of [`DynExpr::Case`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynWhen {
    #[serde(rename = "if")]
    pub condition: DynCondition,
    pub then: DynExpr,
}

/// `/` gives a decimal with 10 places, and nothing for a zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynMathOp {
    Add,
    Sub,
    Mul,
    Div,
    /// What is left of a division of whole numbers.
    Rem,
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

    /// `self <op> right`, as `DynMathOp::Mul`.
    #[must_use]
    pub fn math(self, op: DynMathOp, right: Self) -> Self {
        Self::Math {
            left: Box::new(self),
            op,
            right: Box::new(right),
        }
    }

    #[must_use]
    pub fn call(function: DynFunction, args: Vec<Self>) -> Self {
        Self::Call { function, args }
    }

    /// `then` when `condition` is true, else `otherwise`.
    #[must_use]
    pub fn case(condition: DynCondition, then: Self, otherwise: Self) -> Self {
        Self::Case {
            when: vec![DynWhen { condition, then }],
            otherwise: Some(Box::new(otherwise)),
        }
    }

    /// `self <op> right`.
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

    /// `column` of the row that the join `join` follows, in a [`crate::DynQuerySpec`].
    #[must_use]
    pub fn joined(join: DynIdent, column: DynIdent) -> Self {
        Self::Joined { join, column }
    }

    /// Show `see` every column it names, with its join. All that asks what a
    /// formula uses goes through here.
    pub(crate) fn visit<'e>(&'e self, see: &mut See<'_, 'e>) {
        match self {
            Self::Column(c) => see(None, c),
            Self::Joined { join, column } => see(Some(join), column),
            Self::Value(_) => {}
            Self::Math { left, right, .. } => {
                left.visit(see);
                right.visit(see);
            }
            Self::Call { args, .. } => args.iter().for_each(|a| a.visit(see)),
            Self::Case { when, otherwise } => {
                for w in when {
                    w.condition.visit(see);
                    w.then.visit(see);
                }
                if let Some(e) = otherwise {
                    e.visit(see);
                }
            }
        }
    }

    /// [`Self::visit`], where `see` may write another name: the one rewrite of
    /// a renamed column.
    #[cfg_attr(not(feature = "tables"), allow(dead_code))]
    pub(crate) fn visit_mut(&mut self, see: &mut SeeMut<'_>) {
        match self {
            Self::Column(c) => see(None, c),
            Self::Joined { join, column } => see(Some(join), column),
            Self::Value(_) => {}
            Self::Math { left, right, .. } => {
                left.visit_mut(see);
                right.visit_mut(see);
            }
            Self::Call { args, .. } => args.iter_mut().for_each(|a| a.visit_mut(see)),
            Self::Case { when, otherwise } => {
                for w in when {
                    w.condition.visit_mut(see);
                    w.then.visit_mut(see);
                }
                if let Some(e) = otherwise {
                    e.visit_mut(see);
                }
            }
        }
    }

    /// Every column of its own table it names.
    #[must_use]
    pub fn columns(&self) -> Vec<&DynIdent> {
        let mut out = Vec::new();
        self.visit(&mut |join, c| out.extend(join.is_none().then_some(c)));
        out
    }

    #[cfg_attr(not(feature = "tables"), allow(dead_code))]
    pub(crate) fn rename_column(&mut self, from: &DynIdent, to: &DynIdent) {
        self.visit_mut(&mut own_name(from, to));
    }
}

/// Gets the join and the name of a column.
type See<'s, 'e> = dyn FnMut(Option<&'e DynIdent>, &'e DynIdent) + 's;
type SeeMut<'s> = dyn FnMut(Option<&DynIdent>, &mut DynIdent) + 's;

#[cfg_attr(not(feature = "tables"), allow(dead_code))]
fn own_name<'a>(
    from: &'a DynIdent,
    to: &'a DynIdent,
) -> impl FnMut(Option<&DynIdent>, &mut DynIdent) + 'a {
    move |join, c| {
        if join.is_none() && c == from {
            c.clone_from(to);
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
    pub(crate) const fn op(self) -> Op {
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

/// A yes-or-no question about one row. [`Self::parse`] reads it from text.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynCondition {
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

impl DynCondition {
    #[must_use]
    pub fn negate(self) -> Self {
        Self::Not(Box::new(self))
    }

    /// As [`DynExpr::visit`].
    pub(crate) fn visit<'e>(&'e self, see: &mut See<'_, 'e>) {
        match self {
            Self::Compare { left, right, .. } => {
                left.visit(see);
                right.visit(see);
            }
            Self::IsNull(e) => e.visit(see),
            Self::And(xs) | Self::Or(xs) => xs.iter().for_each(|x| x.visit(see)),
            Self::Not(x) => x.visit(see),
        }
    }

    #[cfg_attr(not(feature = "tables"), allow(dead_code))]
    pub(crate) fn visit_mut(&mut self, see: &mut SeeMut<'_>) {
        match self {
            Self::Compare { left, right, .. } => {
                left.visit_mut(see);
                right.visit_mut(see);
            }
            Self::IsNull(e) => e.visit_mut(see),
            Self::And(xs) | Self::Or(xs) => xs.iter_mut().for_each(|x| x.visit_mut(see)),
            Self::Not(x) => x.visit_mut(see),
        }
    }

    /// Every column of its own table it names.
    #[must_use]
    pub fn columns(&self) -> Vec<&DynIdent> {
        let mut out = Vec::new();
        self.visit(&mut |join, c| out.extend(join.is_none().then_some(c)));
        out
    }

    pub(crate) fn reads(&self, column: &str) -> bool {
        self.columns().iter().any(|n| n.as_str() == column)
    }

    #[cfg_attr(not(feature = "tables"), allow(dead_code))]
    pub(crate) fn rename_column(&mut self, from: &DynIdent, to: &DynIdent) {
        self.visit_mut(&mut own_name(from, to));
    }
}
