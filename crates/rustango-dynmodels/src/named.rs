//! Formulas of one's own with a name and arguments: `margin(price, cost)`.
//! Where one is used, its definition goes along and is written in place, as
//! not every database calls a function in a check or a calculated column.

use super::check::{invalid, lowercase, MAX_DIGITS};
use super::formula::{lower, DynFunction, DynResult};
use super::spec::DynDecimal;
use super::text::{is_word, parse_condition, parse_expr};
use super::{DynCondition, DynExpr, DynIdent, DynModelError, DynType};

/// The most arguments of one formula.
const MAX_ARGS: usize = 10;

/// One argument of a [`DynFormula`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynArg {
    pub name: DynIdent,
    /// `I64` takes every whole number and `F64` every number. JSON, binary and
    /// the smaller number types are refused.
    pub ty: DynType,
    /// Of a `Decimal`: a value with more places is rounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decimal: Option<DynDecimal>,
}

impl DynArg {
    #[must_use]
    pub fn new(name: DynIdent, ty: DynType) -> Self {
        Self {
            name,
            ty,
            decimal: None,
        }
    }

    #[must_use]
    pub fn decimal(name: DynIdent, digits: u32, places: u32) -> Self {
        Self {
            name,
            ty: DynType::Decimal,
            decimal: Some(DynDecimal { digits, places }),
        }
    }

    pub(crate) fn holds(&self) -> DynResult {
        DynResult {
            decimal: self.decimal,
            ..DynResult::plain(self.ty)
        }
    }
}

/// A formula with a name. It reads only its arguments, and may use other
/// formulas with a name.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynFormula {
    pub name: DynIdent,
    pub args: Vec<DynArg>,
    pub formula: DynExpr,
}

impl DynFormula {
    /// # Errors
    /// As [`Self::result`].
    pub fn new(
        name: DynIdent,
        args: Vec<DynArg>,
        formula: DynExpr,
    ) -> Result<Self, DynModelError> {
        let new = Self {
            name,
            args,
            formula,
        };
        new.result()?;
        Ok(new)
    }

    /// The type it gives, after every check of it.
    ///
    /// # Errors
    /// [`DynModelError::InvalidSpec`]: a name with another meaning, an argument
    /// that is not used, or a formula that does not fit the arguments.
    pub fn result(&self) -> Result<DynResult, DynModelError> {
        self.checked().map_err(|why| invalid(&self.name, why))
    }

    fn checked(&self) -> Result<DynResult, String> {
        for name in std::iter::once(&self.name).chain(self.args.iter().map(|a| &a.name)) {
            lowercase(name)?;
            name.as_column().map_err(|e| e.to_string())?;
        }
        if is_word(self.name.as_str()) {
            return Err("the name has another meaning in a formula".to_owned());
        }
        if self.args.is_empty() || self.args.len() > MAX_ARGS {
            return Err(format!("it needs 1 to {MAX_ARGS} arguments"));
        }
        let used = self.formula.columns();
        for (i, a) in self.args.iter().enumerate() {
            let is = |why: &str| Err(format!("argument `{}` {why}", a.name));
            if self.args[..i].iter().any(|b| b.name == a.name) {
                return is("is there twice");
            }
            if !used.contains(&&a.name) {
                return is("is not used");
            }
            use DynType as T;
            match (a.ty, a.decimal) {
                (T::Decimal, Some(d))
                    if (1..=MAX_DIGITS).contains(&d.digits) && d.places <= d.digits => {}
                (T::Decimal, _) => return is("needs 1 to 28 digits, and no more places than that"),
                (_, Some(_)) => return is("has digits, which only a decimal has"),
                (T::I16 | T::I32 | T::F32, _) => return is("needs the type I64 or F64"),
                (T::Json | T::Binary, _) => return is("has a type that no formula reads"),
                _ => {}
            }
        }
        let mut inner = Vec::new();
        self.formula.formulas(&mut inner);
        if inner.iter().any(|f| f.name == self.name) {
            return Err("it uses itself".to_owned());
        }
        let find = |join: Option<&str>, name: &str| {
            let a = self.args.iter().find(|a| a.name.as_str() == name)?;
            join.is_none().then(|| a.source(""))
        };
        lower(&self.formula, &find).map(|(_, is)| is)
    }

    /// This formula with these values, as part of another one.
    #[must_use]
    pub fn of(&self, args: Vec<DynExpr>) -> DynExpr {
        DynExpr::Named {
            formula: Box::new(self.clone()),
            args,
        }
    }
}

/// `margin(price decimal(10, 2), cost decimal(10, 2)) = price - cost`
impl std::fmt::Display for DynFormula {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}(", self.name)?;
        for (i, a) in self.args.iter().enumerate() {
            let comma = if i == 0 { "" } else { ", " };
            write!(f, "{comma}{} {}", a.name, a.holds())?;
        }
        write!(f, ") = {}", self.formula)
    }
}

/// The formulas a text may call besides [`DynFunction`].
#[derive(Debug, Clone, Default)]
pub struct DynFormulas(Vec<DynFormula>);

impl FromIterator<DynFormula> for DynFormulas {
    fn from_iter<T: IntoIterator<Item = DynFormula>>(all: T) -> Self {
        Self(all.into_iter().collect())
    }
}

impl DynFormulas {
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&DynFormula> {
        self.0.iter().find(|f| f.name.as_str() == name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &DynFormula> {
        self.0.iter()
    }

    /// [`DynExpr::parse`], where the text may call these too.
    ///
    /// # Errors
    /// As [`DynExpr::parse`].
    pub fn parse(&self, text: &str) -> Result<DynExpr, DynModelError> {
        parse_expr(text, self)
    }

    /// [`DynCondition::parse`], where the text may call these too.
    ///
    /// # Errors
    /// As [`DynExpr::parse`].
    pub fn parse_condition(&self, text: &str) -> Result<DynCondition, DynModelError> {
        parse_condition(text, self)
    }
}

/// Names a formula's text already gives a meaning.
pub(crate) fn is_function(name: &str) -> bool {
    const MORE: [&str; 8] = [
        "time", "uuid", "datetime", "count", "sum", "avg", "min", "max",
    ];
    MORE.contains(&name) || DynFunction::ALL.iter().any(|f| f.name() == name)
}
