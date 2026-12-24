//! What a formula gives and the ORM's own expression for it, found in one
//! walk, so the stored type is always the one of the SQL.

use rustango::core::funcs as f;
use rustango::core::{
    BinOp, CaseBranch, ColumnFilter, DateKind, Expr, FieldSchema, FieldType, Filter, Op, SqlValue,
    WeekStart, WhereExpr,
};

use super::check::{invalid, MAX_DIGITS, MAX_TEXT};
use super::expr::{DynCondition, DynExpr, DynMathOp, DynValue, DynWhen};
use super::named::DynArg;
use super::spec::{DynColumn, DynDecimal, DynModelSpec};
use super::{DynFormula, DynIdent, DynModelError, DynType};

/// More than any formula a person writes.
const MAX_PARTS: usize = 100;
/// A row of `if`s this deep still reads back from its JSON (128 levels).
pub(crate) const MAX_DEPTH: usize = 25;
/// The most places a formula keeps.
const MAX_PLACES: u32 = 12;
/// Functions that write what they read more than once, inside each other.
const MAX_AGAIN: usize = 3;
/// The places of `/`.
const DIV_PLACES: u32 = 10;

macro_rules! functions {
    ($($(#[$doc:meta])* $variant:ident = $name:literal,)*) => {
        /// What a formula can call. The names are those of the text form.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        #[non_exhaustive]
        pub enum DynFunction {
            $($(#[$doc])* $variant,)*
        }

        impl DynFunction {
            /// Every function, for a list to pick from.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }
        }
    };
}
functions! {
    /// `lower(text)`; SQLite changes only a to z.
    Lower = "lower",
    /// `upper(text)`; SQLite changes only a to z.
    Upper = "upper",
    /// `trim(text)`: without spaces at both ends.
    Trim = "trim",
    /// `concat(a, b, …)`: texts and whole numbers in one text; empty when one is.
    Concat = "concat",
    /// `substr(text, start, length)`; the first letter is 1.
    Substr = "substr",
    /// `replace(text, old, new)`
    Replace = "replace",
    /// `text(number)`: a whole number as text.
    Text = "text",
    /// `abs(number)`
    Abs = "abs",
    /// `round(number, places)`
    Round = "round",
    /// `length(text)`: how many characters.
    Length = "length",
    /// `ceil(number)`: the next whole number up.
    Ceil = "ceil",
    /// `floor(number)`: the next whole number down.
    Floor = "floor",
    /// `greatest(a, b, …)`: the largest number or the last date; empty when
    /// one is empty.
    Greatest = "greatest",
    /// `least(a, b, …)`: the smallest number or the first date; empty when one
    /// is empty.
    Least = "least",
    /// `coalesce(a, b, …)`: the first that is not empty.
    Coalesce = "coalesce",
    /// `nullif(a, b)`: empty when both are the same, else `a`.
    Nullif = "nullif",
    /// `year(day)`; every date function reads a time in UTC.
    Year = "year",
    /// `quarter(day)`: 1 to 4.
    Quarter = "quarter",
    /// `month(day)`: 1 to 12.
    Month = "month",
    /// `week(day)`: the ISO week, 1 to 53.
    Week = "week",
    /// `weekday(day)`: 0 is Sunday.
    Weekday = "weekday",
    /// `day(day)`: 1 to 31.
    Day = "day",
    /// `hour(time)`: 0 to 23.
    Hour = "hour",
    /// `minute(time)`: 0 to 59.
    Minute = "minute",
    /// `date(time)`: its day.
    Date = "date",
    /// `start_of_week(day)`: its Monday.
    StartOfWeek = "start_of_week",
    /// `start_of_month(day)`: its first day.
    StartOfMonth = "start_of_month",
    /// `start_of_quarter(day)`: its first day.
    StartOfQuarter = "start_of_quarter",
    /// `start_of_year(day)`: its first day.
    StartOfYear = "start_of_year",
}

/// The type a formula gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DynResult {
    pub ty: DynType,
    /// Of a text; `None` when nothing limits it.
    pub max_length: Option<u32>,
    /// Of a decimal.
    pub decimal: Option<DynDecimal>,
}

impl std::fmt::Display for DynResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.ty)?;
        if let Some(d) = self.decimal {
            write!(f, "({}, {})", d.digits, d.places)?;
        }
        self.max_length.map_or(Ok(()), |n| write!(f, "({n})"))
    }
}

impl DynResult {
    pub(crate) const fn plain(ty: DynType) -> Self {
        Self {
            ty,
            max_length: None,
            decimal: None,
        }
    }

    pub(crate) const fn of(c: &DynColumn) -> Self {
        Self {
            ty: c.ty,
            max_length: c.max_length,
            decimal: c.decimal,
        }
    }

    pub(crate) fn of_field(f: &FieldSchema) -> Self {
        use FieldType as F;
        Self {
            ty: match f.ty {
                F::I16 => DynType::I16,
                F::I32 => DynType::I32,
                F::I64 => DynType::I64,
                F::F32 => DynType::F32,
                F::F64 => DynType::F64,
                F::Bool => DynType::Bool,
                F::String => DynType::String,
                F::DateTime => DynType::DateTime,
                F::Date => DynType::Date,
                F::Time => DynType::Time,
                F::Uuid => DynType::Uuid,
                F::Decimal => DynType::Decimal,
                // No formula reads one.
                _ => DynType::Json,
            },
            max_length: f.max_length,
            decimal: f.decimal.map(|d| DynDecimal {
                digits: d.max_digits(),
                places: d.decimal_places(),
            }),
        }
    }

    /// Past the longest text a table declares, it has no limit.
    fn text(length: Option<u64>) -> Self {
        let length = length.filter(|n| *n <= u64::from(MAX_TEXT));
        Self {
            max_length: length.map(|n| u32::try_from(n.max(1)).expect("checked")),
            ..Self::plain(DynType::String)
        }
    }

    /// `whole` digits before the point and `places` after, as far as both fit.
    fn decimal(whole: u32, places: u32) -> Self {
        let places = places.min(MAX_PLACES);
        let digits = (whole + places).clamp(1, MAX_DIGITS);
        Self {
            decimal: Some(DynDecimal { digits, places }),
            ..Self::plain(DynType::Decimal)
        }
    }

    fn value(v: &DynValue) -> Self {
        use DynType as T;
        Self::plain(match v {
            DynValue::Int(_) => T::I64,
            DynValue::Float(_) => T::F64,
            DynValue::Bool(_) => T::Bool,
            DynValue::Text(s) => return Self::text(Some(s.chars().count() as u64)),
            DynValue::Decimal(d) => {
                let whole = d.trunc().abs().to_string();
                let whole = whole.trim_start_matches('0').len();
                return Self::decimal(u32::try_from(whole).expect("28 at most"), d.scale());
            }
            DynValue::DateTime(_) => T::DateTime,
            DynValue::Date(_) => T::Date,
            DynValue::Time(_) => T::Time,
            DynValue::Uuid(_) => T::Uuid,
        })
    }

    const fn is_whole(self) -> bool {
        matches!(self.ty, DynType::I16 | DynType::I32 | DynType::I64)
    }

    const fn is_float(self) -> bool {
        matches!(self.ty, DynType::F32 | DynType::F64)
    }

    const fn is_number(self) -> bool {
        self.is_whole() || self.is_float() || matches!(self.ty, DynType::Decimal)
    }

    const fn is_day(self) -> bool {
        matches!(self.ty, DynType::Date | DynType::DateTime)
    }

    /// Digits before and after the point.
    fn size(self) -> (u32, u32) {
        match (self.ty, self.decimal) {
            (DynType::I16, _) => (5, 0),
            (DynType::I32, _) => (10, 0),
            (_, Some(d)) => (d.digits.saturating_sub(d.places), d.places),
            _ => (19, 0),
        }
    }

    /// What a sum of many gives.
    #[cfg(feature = "tables")]
    pub(crate) fn summed(self) -> Self {
        match self.decimal {
            Some(d) => Self::decimal(MAX_DIGITS, d.places),
            None if self.is_whole() => Self::plain(DynType::I64),
            None => Self::plain(DynType::F64),
        }
    }

    /// The type that holds both.
    fn both(self, other: Self) -> Option<Self> {
        if self.ty == DynType::String && other.ty == DynType::String {
            let length = self.max_length.zip(other.max_length);
            return Some(Self::text(length.map(|(a, b)| a.max(b).into())));
        }
        if self == other {
            return Some(self);
        }
        if !self.is_number() || !other.is_number() {
            return None;
        }
        Some(if self.is_float() || other.is_float() {
            Self::plain(DynType::F64)
        } else if self.is_whole() && other.is_whole() {
            Self::plain(DynType::I64)
        } else {
            let ((a, b), (c, d)) = (self.size(), other.size());
            Self::decimal(a.max(c), b.max(d))
        })
    }

    /// In words, for a message.
    pub(crate) fn kind(self) -> &'static str {
        match self.ty {
            _ if self.is_number() => "a number",
            DynType::String => "text",
            DynType::Bool => "a yes or no",
            DynType::Date => "a date",
            DynType::DateTime => "a date and time",
            DynType::Time => "a time",
            DynType::Uuid => "a UUID",
            _ => "JSON or binary data",
        }
    }
}

/// What a name in a formula stands for: a column, or an output of a query.
#[derive(Clone)]
pub(crate) struct Source {
    pub(crate) sql: Expr,
    pub(crate) holds: DynResult,
}

/// Finds a column by its join and its name.
pub(crate) type ColumnOf<'a> = &'a dyn Fn(Option<&str>, &str) -> Option<Source>;

const fn is_column(e: &Expr) -> bool {
    matches!(e, Expr::Column(_) | Expr::AliasedColumn { .. })
}

struct Typed {
    sql: Expr,
    is: DynResult,
}

impl Typed {
    fn new(sql: impl Into<Expr>, is: DynResult) -> Self {
        Self {
            sql: sql.into(),
            is,
        }
    }

    /// Rounded to its places: SQLite calculates decimals as floats.
    fn settled(self) -> Expr {
        match self.is.decimal {
            Some(d) if !(matches!(self.sql, Expr::Literal(_)) || is_column(&self.sql)) => {
                f::round_to(self.sql, small(d.places))
            }
            _ => self.sql,
        }
    }

    /// 64 bits wide on PostgreSQL too, where a small number stays small, also
    /// inside a function: `coalesce(small, 0)`.
    fn wide(self) -> Expr {
        let to = match self.is {
            is if is.is_whole() => DynType::I64,
            is if is.is_float() => DynType::F64,
            _ => return self.sql,
        };
        match self.sql {
            Expr::BinOp { .. } => self.sql,
            _ if is_column(&self.sql) && self.is.ty == to => self.sql,
            _ => f::cast(self.sql, to.field_type()),
        }
    }
}

/// A plain number as SQL reads it: PostgreSQL wants 32 bits for places.
fn small(n: impl TryInto<i32>) -> i32 {
    n.try_into().unwrap_or(i32::MAX)
}

/// One walk over a formula, which counts its parts.
struct Walk<'a> {
    column: ColumnOf<'a>,
    parts: usize,
    /// The `start_of…` around this place: each writes what it reads twice.
    start: Option<DynFunction>,
    /// How many functions around this place write what they read again.
    again: usize,
    /// The formulas with a name around this place, the inner one last.
    inside: Vec<Inside<'a>>,
}

/// A formula with a name that is written in place: its arguments stand for
/// these values.
struct Inside<'a> {
    takes: &'a [DynArg],
    gets: &'a [DynExpr],
}

impl DynArg {
    /// The argument as a formula reads it. A PostgreSQL function takes a
    /// decimal with any places.
    pub(crate) fn source(&self, name: &'static str) -> Source {
        let holds = self.holds();
        let sql = match self.decimal {
            Some(d) => f::round_to(Expr::Column(name), small(d.places)),
            None => Expr::Column(name),
        };
        Source { sql, holds }
    }
}

impl<'a> Walk<'a> {
    fn new(column: ColumnOf<'a>) -> Self {
        Self {
            column,
            parts: 0,
            start: None,
            again: 0,
            inside: Vec::new(),
        }
    }
}

/// `e` as an ORM expression with its type.
pub(crate) fn lower<'a>(e: &'a DynExpr, column: ColumnOf<'a>) -> Result<(Expr, DynResult), String> {
    let typed = Walk::new(column).expr(e, 0)?;
    let is = typed.is;
    Ok((typed.settled(), is))
}

/// `e` as the new value of a column that holds `to`.
pub(crate) fn lower_into(e: &DynExpr, to: DynResult, column: ColumnOf<'_>) -> Result<Expr, String> {
    if let DynExpr::Value(v) = e {
        let v = fit(v, to.ty).ok_or("the value does not fit the column")?;
        return Ok(Expr::Literal(v));
    }
    let (sql, is) = lower(e, column)?;
    let unlike = || format!("the column holds {:?}, and the formula gives {is}", to.ty);
    if to.is_whole() {
        return match is.decimal {
            _ if is.is_whole() => Ok(sql),
            Some(d) if d.places == 0 => Ok(f::cast(sql, FieldType::I64)),
            _ if is.is_number() => Err(format!("{}: use `floor` or `ceil`", unlike())),
            _ => Err(unlike()),
        };
    }
    match to.ty {
        DynType::Decimal if is.is_whole() => Ok(sql),
        DynType::Decimal => match (is.decimal, to.decimal) {
            (Some(is), Some(to)) if is.places > to.places => Ok(f::round_to(sql, small(to.places))),
            (Some(_), _) => Ok(sql),
            (None, _) => Err(unlike()),
        },
        DynType::F32 | DynType::F64 if is.is_number() => Ok(sql),
        DynType::String if is.ty == DynType::String => {
            let longer = match (is.max_length, to.max_length) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(is), Some(to)) => is > to,
            };
            match (longer, to.max_length) {
                (true, Some(n)) => Err(format!(
                    "the text can be longer than the {n} letters of the column: use `substr`"
                )),
                _ => Ok(sql),
            }
        }
        _ if is.ty == to.ty => Ok(sql),
        _ => Err(unlike()),
    }
}

/// `c` as the ORM's own condition.
pub(crate) fn lower_condition<'a>(
    c: &'a DynCondition,
    column: ColumnOf<'a>,
) -> Result<WhereExpr, String> {
    Walk::new(column).condition(c, 0)
}

/// `v` as a column of type `ty` holds it; a text may write a date or a time.
pub(crate) fn fit(v: &DynValue, ty: DynType) -> Option<SqlValue> {
    let ty = ty.field_type();
    v.as_type(ty).or_else(|| match (v, ty) {
        (DynValue::Text(s), FieldType::Date) => s.parse().ok().map(SqlValue::Date),
        (DynValue::Text(s), FieldType::Time) => s.parse().ok().map(SqlValue::Time),
        (DynValue::Text(s), FieldType::DateTime) => {
            let at = chrono::DateTime::parse_from_rfc3339(s).ok()?;
            Some(SqlValue::DateTime(at.with_timezone(&chrono::Utc)))
        }
        (DynValue::Text(s), FieldType::Uuid) => s.parse().ok().map(SqlValue::Uuid),
        _ => None,
    })
}

impl<'a> Walk<'a> {
    /// The function `name` writes what it reads more than once.
    fn writes_again(&mut self, name: &str) -> Result<(), String> {
        self.again += 1;
        if self.again > MAX_AGAIN {
            return Err(format!(
                "`{name}` stands too deep inside others: put a part in a column of its own"
            ));
        }
        Ok(())
    }

    fn part(&mut self, depth: usize) -> Result<(), String> {
        self.parts += 1;
        if self.parts > MAX_PARTS || depth > MAX_DEPTH {
            return Err("it is too long: use fewer parts".to_owned());
        }
        Ok(())
    }

    fn found(&self, join: Option<&DynIdent>, c: &DynIdent) -> Result<Source, String> {
        let source = (self.column)(join.map(DynIdent::as_str), c.as_str());
        source.ok_or_else(|| match join {
            None => format!("there is no column `{c}`"),
            Some(j) => format!("there is no column `{j}.{c}` here"),
        })
    }

    fn named(&self, join: Option<&DynIdent>, c: &DynIdent) -> Result<Source, String> {
        let source = self.found(join, c)?;
        if matches!(source.holds.ty, DynType::Json | DynType::Binary) {
            return Err(format!("`{c}` is JSON or binary, which no formula reads"));
        }
        Ok(source)
    }

    /// The name `e` is, when it is nothing but one of a column.
    fn place(&self, e: &'a DynExpr) -> Option<(Option<&'a DynIdent>, &'a DynIdent)> {
        match e {
            _ if !self.inside.is_empty() => None,
            DynExpr::Column(c) => Some((None, c)),
            DynExpr::Joined { join, column } => Some((Some(join), column)),
            _ => None,
        }
    }

    /// The formula `of`, written in place.
    fn formula(
        &mut self,
        of: &'a DynFormula,
        gets: &'a [DynExpr],
        depth: usize,
    ) -> Result<Typed, String> {
        let (takes, name) = (&of.args[..], &of.name);
        if takes.len() != gets.len() {
            return Err(format!(
                "`{name}` takes {} values, not {}",
                takes.len(),
                gets.len()
            ));
        }
        self.inside.push(Inside { takes, gets });
        let out = self.expr(&of.formula, depth + 1);
        self.inside.pop();
        // Rounded here, as the function of its own on PostgreSQL is.
        let settled = |t: Typed| {
            let is = t.is;
            Typed::new(t.settled(), is)
        };
        out.map(settled)
            .map_err(|why| format!("in `{name}`: {why}"))
    }

    /// The value an argument stands for, seen from outside its formula.
    fn argument(&mut self, name: &DynIdent, depth: usize) -> Result<Typed, String> {
        let inside = self.inside.pop().expect("inside one");
        let at = inside.takes.iter().position(|a| a.name == *name);
        let out = match at {
            None => Err(format!("there is no argument `{name}`")),
            Some(i) => {
                let (arg, e) = (&inside.takes[i], &inside.gets[i]);
                let value = self.expr(e, depth + 1);
                value.and_then(|t| given(arg, e, t))
            }
        };
        self.inside.push(inside);
        out
    }

    fn expr(&mut self, e: &'a DynExpr, depth: usize) -> Result<Typed, String> {
        self.part(depth)?;
        if let (DynExpr::Column(c), false) = (e, self.inside.is_empty()) {
            return self.argument(c, depth);
        }
        if let Some((join, c)) = self.place(e) {
            let source = self.named(join, c)?;
            return Ok(Typed::new(source.sql, source.holds));
        }
        match e {
            DynExpr::Column(_) => unreachable!("a place"),
            DynExpr::Joined { .. } => Err("it reads only its arguments".to_owned()),
            DynExpr::Named { formula, args } => self.formula(formula, args, depth),
            DynExpr::Value(v) => {
                let is = DynResult::value(v);
                let v = fit(v, is.ty).ok_or("a value in it cannot be written")?;
                Ok(Typed::new(Expr::Literal(v), is))
            }
            DynExpr::Math { left, op, right } => self.math(left, *op, right, depth),
            DynExpr::Call { function, args } => self.call(*function, args, depth),
            DynExpr::Case { when, otherwise } => {
                if when.is_empty() {
                    return Err("`if` needs a condition".to_owned());
                }
                let mut conditions = Vec::with_capacity(when.len());
                for DynWhen { condition, .. } in when {
                    conditions.push(self.condition(condition, depth + 1)?);
                }
                let results = when.iter().map(|w| &w.then).chain(otherwise.as_deref());
                let (mut results, is) = self.alike("if", results, depth)?;
                let last = otherwise.as_ref().and_then(|_| results.pop());
                let default = last.map(|t| Box::new(t.sql));
                let branches = conditions
                    .into_iter()
                    .zip(results)
                    .map(|(c, then)| CaseBranch::new(c, then.sql))
                    .collect();
                Ok(Typed::new(Expr::Case { branches, default }, is))
            }
        }
    }

    /// `items` as values of one type; a plain value takes the type of the others.
    fn alike(
        &mut self,
        name: &str,
        items: impl Iterator<Item = &'a DynExpr>,
        depth: usize,
    ) -> Result<(Vec<Typed>, DynResult), String> {
        let mut typed = Vec::new();
        for e in items {
            let value = match e {
                DynExpr::Value(v) => Some(v),
                _ => None,
            };
            typed.push((value, self.expr(e, depth + 1)?));
        }
        let lead = typed.iter().find(|(v, _)| v.is_none()).map(|(_, t)| t.is);
        let mut is: Option<DynResult> = None;
        for (value, t) in &mut typed {
            if let (Some(v), Some(lead)) = (value, lead) {
                if let Some(v) = fit(v, lead.ty).filter(|_| !lead.is_number()) {
                    t.sql = Expr::Literal(v);
                    if lead.ty != DynType::String {
                        t.is = lead;
                    }
                }
            }
            is = Some(match is {
                None => t.is,
                Some(was) => was
                    .both(t.is)
                    .ok_or_else(|| format!("`{name}` mixes {} and {}", was.kind(), t.is.kind()))?,
            });
        }
        let is = is.ok_or_else(|| format!("`{name}` needs a value"))?;
        Ok((typed.into_iter().map(|(_, t)| t).collect(), is))
    }

    fn math(
        &mut self,
        left: &'a DynExpr,
        op: DynMathOp,
        right: &'a DynExpr,
        depth: usize,
    ) -> Result<Typed, String> {
        let l = self.expr(left, depth + 1)?;
        let r = self.expr(right, depth + 1)?;
        if let Some(bad) = [&l, &r].iter().find(|t| !t.is.is_number()) {
            let kind = bad.is.kind();
            let hint = match bad.is.ty {
                DynType::String => ": join texts with `concat(a, b)`",
                _ => "",
            };
            return Err(format!("it calculates with {kind}{hint}"));
        }
        let ((a, b), (c, d)) = (size(left, &l), size(right, &r));
        let whole = l.is.is_whole() && r.is.is_whole();
        let is = match op {
            DynMathOp::Div => DynResult::decimal(MAX_DIGITS - DIV_PLACES, DIV_PLACES),
            _ if whole => DynResult::plain(DynType::I64),
            DynMathOp::Rem => return Err("`%` takes only whole numbers".to_owned()),
            _ if l.is.is_float() || r.is.is_float() => DynResult::plain(DynType::F64),
            DynMathOp::Mul => DynResult::decimal(a + c, b + d),
            DynMathOp::Add | DynMathOp::Sub => DynResult::decimal(a.max(c) + 1, b.max(d)),
        };
        let wide = whole || (l.is.is_float() && op != DynMathOp::Div);
        let (l, r) = if wide {
            (l.wide(), r.sql)
        } else {
            (l.sql, r.sql)
        };
        let sql = |op, r| Expr::BinOp {
            left: Box::new(l.clone()),
            op,
            right: Box::new(r),
        };
        let sql = match op {
            DynMathOp::Add => sql(BinOp::Add, r),
            DynMathOp::Sub => sql(BinOp::Sub, r),
            DynMathOp::Mul => sql(BinOp::Mul, r),
            DynMathOp::Div => f::decimal_div(l, r),
            // Nothing for a zero, as `/`; PostgreSQL would fail.
            DynMathOp::Rem => sql(BinOp::Mod, f::nullif(r, 0_i64)),
        };
        Ok(Typed::new(sql, is))
    }

    fn call(
        &mut self,
        function: DynFunction,
        args: &'a [DynExpr],
        depth: usize,
    ) -> Result<Typed, String> {
        use DynFunction as F;
        let name = function.name();
        let takes = |n: std::ops::RangeInclusive<usize>| {
            if n.contains(&args.len()) {
                return Ok(());
            }
            let n = match n.into_inner() {
                (a, usize::MAX) => format!("{a} or more"),
                (a, b) if a == b => a.to_string(),
                (a, b) => format!("{a} to {b}"),
            };
            Err(format!("`{name}` takes {n} values, not {}", args.len()))
        };
        // A plain whole number from `low` up, which every database reads alike.
        let number = |i: usize, low: i64, high: i64| match args.get(i) {
            Some(DynExpr::Value(DynValue::Int(n))) if (low..=high).contains(n) => Ok(*n),
            _ => Err(format!(
                "value {} of `{name}` must be a plain number from {low} to {high}",
                i + 1
            )),
        };
        let wants = |t: &Typed, ok: bool, what: &str| match ok {
            true => Ok(()),
            false => Err(format!("`{name}` takes {what}, not {}", t.is.kind())),
        };
        if matches!(function, F::Coalesce | F::Nullif) {
            takes(match function {
                F::Nullif => 2..=2,
                _ => 2..=usize::MAX,
            })?;
            let (mut all, is) = self.alike(name, args.iter(), depth)?;
            return Ok(match function {
                F::Nullif => {
                    let b = all.pop().expect("two").sql;
                    let a = all.pop().expect("two");
                    Typed::new(f::nullif(a.sql, b), a.is)
                }
                _ => Typed::new(f::coalesce(all.into_iter().map(|t| t.sql)), is),
            });
        }
        if matches!(function, F::Greatest | F::Least) {
            takes(2..=usize::MAX)?;
            self.writes_again(name)?;
            let (all, is) = self.alike(name, args.iter(), depth)?;
            self.again -= 1;
            if !(is.is_number() || is.is_day() || is.ty == DynType::Time) {
                // Each database sorts texts its own way.
                return Err(format!(
                    "`{name}` takes numbers or dates, not {}",
                    is.kind()
                ));
            }
            // PostgreSQL leaves an empty value out, the others do not.
            let sql: Vec<Expr> = all.into_iter().map(Typed::wide).collect();
            let empty = sql.iter().filter(|e| !matches!(e, Expr::Literal(_)));
            let empty = empty.map(|e| WhereExpr::ExprCompare {
                lhs: e.clone(),
                op: Op::IsNull,
                rhs: Expr::Literal(SqlValue::Bool(false)),
            });
            let there = WhereExpr::And(empty.collect());
            let picked = match function {
                F::Greatest => f::greatest(sql),
                _ => f::least(sql),
            };
            let branches = vec![CaseBranch::new(there, picked)];
            let default = None;
            return Ok(Typed::new(Expr::Case { branches, default }, is));
        }
        let first = args
            .first()
            .ok_or_else(|| format!("`{name}` needs a value"))?;
        let around = self.start;
        if matches!(
            function,
            F::StartOfWeek | F::StartOfMonth | F::StartOfQuarter | F::StartOfYear
        ) {
            if let Some(outer) = around {
                return Err(format!(
                    "`{name}` cannot stand inside `{}`: put it in a column of its own",
                    outer.name()
                ));
            }
            self.start = Some(function);
        }
        // SQLite has neither, so the writer makes them of three rounds.
        let again = matches!(function, F::Ceil | F::Floor);
        if again {
            self.writes_again(name)?;
        }
        let x = self.expr(first, depth + 1)?;
        self.again -= usize::from(again);
        self.start = around;
        let length = x.is.max_length;
        let int = DynResult::plain(DynType::I32);
        let day = DynResult::plain(DynType::Date);
        let kept = x.is;
        Ok(match function {
            F::Lower | F::Upper | F::Trim => {
                takes(1..=1)?;
                wants(&x, x.is.ty == DynType::String, "text")?;
                let sql = match function {
                    F::Lower => f::lower(x.sql),
                    F::Upper => f::upper(x.sql),
                    _ => f::trim(x.sql),
                };
                Typed::new(sql, kept)
            }
            F::Concat => {
                takes(2..=usize::MAX)?;
                let mut all = vec![x];
                for a in &args[1..] {
                    all.push(self.expr(a, depth + 1)?);
                }
                let mut total = Some(0_u64);
                for t in &all {
                    let ok = t.is.ty == DynType::String || t.is.is_whole();
                    wants(t, ok, "text and whole numbers")?;
                    // The digits and the sign of a number.
                    let n = match t.is.ty {
                        DynType::String => t.is.max_length.map(u64::from),
                        _ => Some(20),
                    };
                    total = total.zip(n).map(|(a, b)| a + b);
                }
                Typed::new(
                    f::concat(all.into_iter().map(|t| t.sql)),
                    DynResult::text(total),
                )
            }
            F::Substr => {
                takes(3..=3)?;
                wants(&x, x.is.ty == DynType::String, "text")?;
                let high = i64::from(MAX_TEXT);
                let (from, n) = (number(1, 1, high)?, number(2, 1, high)?);
                let most = u64::try_from(n).expect("positive");
                let is = DynResult::text(Some(length.map_or(most, |l| most.min(l.into()))));
                Typed::new(f::substr(x.sql, small(from), small(n)), is)
            }
            F::Replace => {
                takes(3..=3)?;
                let old = self.expr(&args[1], depth + 1)?;
                let new = self.expr(&args[2], depth + 1)?;
                for t in [&x, &old, &new] {
                    wants(t, t.is.ty == DynType::String, "text")?;
                }
                // It can only grow when a longer text comes in.
                let plain = |e: &DynExpr| match e {
                    DynExpr::Value(DynValue::Text(s)) => Some(s.chars().count()),
                    _ => None,
                };
                let grows = plain(&args[1])
                    .zip(plain(&args[2]))
                    .is_none_or(|(old, new)| new > old);
                let is = DynResult::text(length.filter(|_| !grows).map(u64::from));
                Typed::new(f::replace(x.sql, old.sql, new.sql), is)
            }
            F::Text => {
                takes(1..=1)?;
                wants(&x, x.is.is_whole(), "a whole number")?;
                let sql = f::cast(x.sql, FieldType::String);
                Typed::new(sql, DynResult::text(Some(20)))
            }
            F::Abs => {
                takes(1..=1)?;
                wants(&x, x.is.is_number(), "a number")?;
                Typed::new(f::abs(x.sql), kept)
            }
            F::Length => {
                takes(1..=1)?;
                wants(&x, x.is.ty == DynType::String, "text")?;
                Typed::new(f::length(x.sql), int)
            }
            F::Ceil | F::Floor => {
                takes(1..=1)?;
                wants(&x, x.is.is_number(), "a number")?;
                if x.is.is_whole() {
                    return Ok(x);
                }
                let is = match x.is.decimal {
                    // A round up can need one more digit.
                    Some(d) => DynResult::decimal(d.digits - d.places + 1, 0),
                    None => kept,
                };
                // A decimal has its places first: SQLite calculates with floats.
                let x = x.settled();
                let sql = match function {
                    F::Ceil => f::ceil(x),
                    _ => f::floor(x),
                };
                Typed::new(sql, is)
            }
            F::Round => {
                takes(1..=2)?;
                wants(&x, x.is.is_number(), "a number")?;
                let places = match args.len() {
                    1 => 0,
                    _ => number(1, 0, MAX_PLACES.into())?,
                };
                let to = u32::try_from(places).expect("small");
                match x.is.decimal {
                    _ if x.is.is_whole() => x,
                    // A round up can need one more digit.
                    Some(d) if d.places > to => {
                        let is = DynResult::decimal(d.digits - d.places + 1, to);
                        Typed::new(f::round_to(x.sql, small(places)), is)
                    }
                    Some(_) => x,
                    None => Typed::new(f::round_to(x.sql, small(places)), kept),
                }
            }
            F::Hour | F::Minute => {
                takes(1..=1)?;
                wants(&x, x.is.ty == DynType::DateTime, "a date and time")?;
                let sql = match function {
                    F::Hour => f::extract_hour(x.sql),
                    _ => f::extract_minute(x.sql),
                };
                Typed::new(sql, int)
            }
            _ => {
                takes(1..=1)?;
                wants(&x, x.is.is_day(), "a date")?;
                let start = |x: Typed, unit| Typed::new(f::bucket(x.sql, unit), day);
                match function {
                    F::Year => Typed::new(f::extract_year(x.sql), int),
                    F::Quarter => Typed::new(f::extract_quarter(x.sql), int),
                    F::Month => Typed::new(f::extract_month(x.sql), int),
                    F::Week => Typed::new(f::extract_week(x.sql), int),
                    F::Weekday => Typed::new(f::extract_weekday(x.sql), int),
                    F::Day => Typed::new(f::extract_day(x.sql), int),
                    F::StartOfWeek => start(x, DateKind::Week(WeekStart::Monday)),
                    F::StartOfMonth => start(x, DateKind::Month),
                    F::StartOfQuarter => start(x, DateKind::Quarter),
                    F::StartOfYear => start(x, DateKind::Year),
                    _ => start(x, DateKind::Day),
                }
            }
        })
    }

    fn condition(&mut self, c: &'a DynCondition, depth: usize) -> Result<WhereExpr, String> {
        self.part(depth)?;
        Ok(match c {
            DynCondition::Compare { left, op, right } => {
                // A column against a value keeps the ORM's plain filter.
                match (self.place(left), right) {
                    (Some((join, c)), DynExpr::Value(v)) => {
                        let source = self.named(join, c)?;
                        if let Some(v) = fit(v, source.holds.ty) {
                            return Ok(compared(source.sql, op.op(), v));
                        }
                        // `5.5` against a whole number still compares.
                        if !(source.holds.is_number() && DynResult::value(v).is_number()) {
                            return Err(format!("the value does not fit `{c}`"));
                        }
                    }
                    (Some((None, a)), DynExpr::Column(b)) => {
                        let (a, b) = (self.named(None, a)?, self.named(None, b)?);
                        if let (Expr::Column(name), true) = (&a.sql, a.holds.ty == b.holds.ty) {
                            let test = ColumnFilter::new(name, op.op(), b.sql);
                            return Ok(WhereExpr::ColumnCompare(test));
                        }
                    }
                    _ => {}
                }
                let sides = [left, right].into_iter();
                let (mut sides, _) = self.alike("the comparison", sides, depth)?;
                let rhs = sides.pop().expect("two").settled();
                let lhs = sides.pop().expect("two").settled();
                WhereExpr::ExprCompare {
                    lhs,
                    op: op.op(),
                    rhs,
                }
            }
            DynCondition::IsNull(e) => {
                let sql = match self.place(e) {
                    // JSON and binary too: only whether it is there.
                    Some((join, c)) => self.found(join, c)?.sql,
                    None => self.expr(e, depth + 1)?.sql,
                };
                compared(sql, Op::IsNull, SqlValue::Bool(true))
            }
            DynCondition::And(xs) => WhereExpr::And(self.all(xs, depth)?),
            DynCondition::Or(xs) => WhereExpr::Or(self.all(xs, depth)?),
            DynCondition::Not(x) => WhereExpr::Not(Box::new(self.condition(x, depth + 1)?)),
        })
    }

    fn all(&mut self, xs: &'a [DynCondition], depth: usize) -> Result<Vec<WhereExpr>, String> {
        if xs.is_empty() {
            return Err("an empty list of conditions".to_owned());
        }
        xs.iter().map(|x| self.condition(x, depth + 1)).collect()
    }
}

/// Digits before and after the point of `t`, the value of `e`. A plain number
/// is as long as it is written.
fn size(e: &DynExpr, t: &Typed) -> (u32, u32) {
    match e {
        DynExpr::Value(DynValue::Int(n)) => (n.unsigned_abs().max(1).ilog10() + 1, 0),
        _ => t.is.size(),
    }
}

/// `t`, the value of `e`, as `arg` holds it.
fn given(arg: &DynArg, e: &DynExpr, t: Typed) -> Result<Typed, String> {
    use DynType as T;
    let want = arg.holds();
    let bad = || {
        let hint = match (arg.ty, t.is.is_number()) {
            (T::I64, true) => ": use `floor` or `ceil`",
            _ => "",
        };
        Err(format!(
            "argument `{}` takes {want}, not {}{hint}",
            arg.name, t.is
        ))
    };
    if let DynExpr::Value(v) = e {
        let value = fit(v, arg.ty);
        return match value {
            Some(v) if arg.ty != T::Decimal && arg.ty != T::String => {
                Ok(Typed::new(Expr::Literal(v), want))
            }
            _ if arg.ty == T::Decimal && t.is.is_number() && !t.is.is_float() => {
                Ok(as_decimal(e, t, want))
            }
            _ if t.is.ty == arg.ty => Ok(t),
            _ => bad(),
        };
    }
    Ok(match arg.ty {
        T::I64 if t.is.is_whole() => Typed::new(t.wide(), want),
        T::F64 if t.is.is_float() => Typed::new(t.wide(), want),
        T::F64 if t.is.is_number() => Typed::new(f::cast(t.settled(), FieldType::F64), want),
        T::Decimal if t.is.is_number() && !t.is.is_float() => as_decimal(e, t, want),
        // A text keeps its own length.
        ty if ty == t.is.ty && !t.is.is_number() => t,
        _ => return bad(),
    })
}

/// `t` with the places of `want`, and all the digits it has before the point.
fn as_decimal(e: &DynExpr, t: Typed, want: DynResult) -> Typed {
    let ((whole, has), (least, places)) = (size(e, &t), want.size());
    let is = DynResult::decimal(whole.max(least), places);
    if has > places {
        return Typed::new(f::round_to(t.sql, small(places)), is);
    }
    if t.is.is_whole() {
        return Typed::new(t.wide(), is);
    }
    Typed::new(t.sql, is)
}

/// `sql <op> value`; a column keeps the ORM's plain filter.
fn compared(sql: Expr, op: Op, value: SqlValue) -> WhereExpr {
    match sql {
        Expr::Column(name) => WhereExpr::Predicate(Filter::new(name, op, value)),
        lhs => WhereExpr::ExprCompare {
            lhs,
            op,
            rhs: Expr::Literal(value),
        },
    }
}

impl DynExpr {
    /// The type this formula gives over `spec`'s columns.
    ///
    /// # Errors
    /// [`DynModelError::InvalidSpec`]: a missing column, or a type that does
    /// not fit.
    pub fn result(&self, spec: &DynModelSpec) -> Result<DynResult, DynModelError> {
        self.typed(spec).map_err(|why| invalid(&spec.table, why))
    }

    pub(crate) fn typed(&self, spec: &DynModelSpec) -> Result<DynResult, String> {
        lower(self, &|j, n| spec.source(j, n)).map(|(_, is)| is)
    }
}

impl DynModelSpec {
    /// A column as a formula sees it, for a check alone: its name is not kept.
    /// A table has no joined columns.
    pub(crate) fn source(&self, join: Option<&str>, name: &str) -> Option<Source> {
        let column = self.column(name).filter(|_| join.is_none())?;
        Some(Source {
            sql: Expr::Column(""),
            holds: DynResult::of(column),
        })
    }
}
