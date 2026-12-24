//! What an update of many rows sets: plain values, or formulas over the row.

use rustango::core::{
    funcs, Assignment, CaseBranch, Expr, FieldSchema, FieldType, Op, SqlValue, WhereExpr,
};
use rustango::sql::DialectKind;
use serde_json::{Map, Value};

use super::check::invalid;
use super::expr::DynExpr;
use super::formula::{lower_into, DynResult, Source};
use super::{DynModel, DynModelError};

mod sealed {
    pub trait Sealed {}
}

/// What [`DynQuerySet::update`](super::DynQuerySet::update) sets: a JSON object
/// of plain values, or `&[("stock", formula)]`. A formula reads the row as it
/// was before the update.
pub trait DynPatch: sealed::Sealed {
    #[doc(hidden)]
    fn assignments(self, model: &DynModel) -> Result<Vec<Assignment>, DynModelError>;
}

impl sealed::Sealed for &Map<String, Value> {}
impl DynPatch for &Map<String, Value> {
    fn assignments(self, model: &DynModel) -> Result<Vec<Assignment>, DynModelError> {
        model.assignments(self)
    }
}

impl<const N: usize> sealed::Sealed for &[(&str, DynExpr); N] {}
impl<const N: usize> DynPatch for &[(&str, DynExpr); N] {
    fn assignments(self, model: &DynModel) -> Result<Vec<Assignment>, DynModelError> {
        self.as_slice().assignments(model)
    }
}

impl sealed::Sealed for &[(&str, DynExpr)] {}
impl DynPatch for &[(&str, DynExpr)] {
    fn assignments(self, model: &DynModel) -> Result<Vec<Assignment>, DynModelError> {
        model.check_writable()?;
        let mut set: Vec<Assignment> = Vec::with_capacity(self.len());
        for (name, formula) in self {
            let f = model.settable(name)?;
            if set.iter().any(|a| a.column == f.column) {
                return Err(invalid(model.table(), format!("`{name}` is set twice")));
            }
            set.push(Assignment::new(f.column, model.value_of(f, formula)?));
        }
        Ok(set)
    }
}

impl DynModel {
    /// `name` as a formula reads it.
    pub(crate) fn source_of(&self, name: &str) -> Option<Source> {
        let f = self.schema.field(name)?;
        Some(Source {
            sql: Expr::Column(f.column),
            holds: DynResult::of_field(f),
        })
    }

    /// `formula` as the new value of `f`.
    fn value_of(&self, f: &FieldSchema, formula: &DynExpr) -> Result<Expr, DynModelError> {
        let secret = |n: &&super::DynIdent| {
            let read = self.schema.field(n.as_str());
            read.is_some_and(FieldSchema::is_credential)
        };
        if let Some(name) = formula.columns().iter().find(|n| secret(n)) {
            return Err(DynModelError::CredentialField {
                table: self.table().to_owned(),
                fields: vec![name.to_string()],
            });
        }
        let of = |join: Option<&str>, name: &str| match join {
            None => self.source_of(name),
            Some(_) => None,
        };
        let bad = |why| invalid(self.table(), format!("the new `{}`: {why}", f.name));
        let value = lower_into(formula, DynResult::of_field(f), &of).map_err(bad)?;
        if let Expr::Literal(v) = &value {
            rustango::core::validate_value(self.table(), f, v)?;
            return Ok(value);
        }
        if f.choices.is_some() || !f.validators.is_empty() || f.min.is_some() || f.max.is_some() {
            return Err(bad(
                "it takes only some values, so set a plain one".to_owned()
            ));
        }
        Ok(match self.pin.kind() {
            DialectKind::Sqlite => bounded(value, f),
            _ => value,
        })
    }
}

/// SQLite stores a number of any size in any column: one that does not fit
/// ends the statement, as on the other databases.
fn bounded(value: Expr, f: &FieldSchema) -> Expr {
    let (low, high): (SqlValue, SqlValue) = match (f.ty, f.decimal) {
        (FieldType::I16, _) => (i64::from(i16::MIN).into(), i64::from(i16::MAX).into()),
        (FieldType::I32, _) => (i64::from(i32::MIN).into(), i64::from(i32::MAX).into()),
        (FieldType::I64, _) => (i64::MIN.into(), i64::MAX.into()),
        (FieldType::Decimal, Some(d)) => {
            // The first number with one digit more.
            let past = 10_f64.powi((d.max_digits() - d.decimal_places()) as i32);
            (SqlValue::F64(-past), SqlValue::F64(past))
        }
        _ => return value,
    };
    let (above, below) = match f.ty {
        FieldType::Decimal => (Op::Gt, Op::Lt),
        _ => (Op::Gte, Op::Lte),
    };
    let test = |op, limit| WhereExpr::ExprCompare {
        lhs: value.clone(),
        op,
        rhs: Expr::Literal(limit),
    };
    let fits = WhereExpr::And(vec![test(above, low), test(below, high)]);
    let empty = test(Op::IsNull, SqlValue::Bool(true));
    let fits = WhereExpr::Or(vec![empty, fits]);
    // It has no positive one, so `abs` fails: "integer overflow".
    let fails = funcs::abs(Expr::Literal(SqlValue::I64(i64::MIN)));
    Expr::Case {
        branches: vec![CaseBranch::new(fits, value)],
        default: Some(Box::new(fails)),
    }
}
