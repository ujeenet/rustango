//! Formulas as a person types them: `price * qty`. The text becomes the same
//! data a program builds, so none of it reaches a database.

use std::fmt::{self, Display, Formatter};
use std::str::FromStr;

use rust_decimal::Decimal;

use super::expr::{DynCondition, DynExpr, DynMathOp, DynOp, DynValue, DynWhen};
use super::formula::{DynFunction, MAX_DEPTH};
use super::named::is_function;
use super::{DynFormulas, DynIdent, DynModelError};

/// The longest text read.
const MAX_LENGTH: usize = 4000;

/// Words with a meaning of their own; a column named so goes in backticks.
const WORDS: &[&str] = &["and", "or", "not", "is", "null", "true", "false", "if"];

#[derive(Debug, Clone, PartialEq)]
enum Token {
    /// Digits, maybe with a point or an exponent.
    Number(String),
    Text(String),
    Word(String),
    /// A column in backticks.
    Column(String),
    Sign(&'static str),
    End,
}

/// Longer signs first.
const SIGNS: &[&str] = &[
    "<=", ">=", "<>", "!=", "=", "<", ">", "+", "-", "*", "/", "%", "(", ")", ",", ".",
];

type Parsed<T> = Result<T, DynModelError>;

fn fail<T>(at: usize, why: impl Into<String>) -> Parsed<T> {
    Err(DynModelError::Formula {
        at,
        why: why.into(),
    })
}

/// The tokens of `text`, each with the place of its first letter, from 1.
fn tokens(text: &str) -> Parsed<Vec<(usize, Token)>> {
    if text.len() > MAX_LENGTH {
        return fail(1, format!("it is longer than {MAX_LENGTH} bytes"));
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let at = i + 1;
        let take = |ok: &dyn Fn(char) -> bool| -> String {
            chars[i..].iter().take_while(|c| ok(**c)).collect()
        };
        if c.is_whitespace() {
            i += 1;
        } else if c.is_ascii_digit()
            || (c == '.' && chars.get(at).is_some_and(char::is_ascii_digit))
        {
            let mut n = take(&|c| c.is_ascii_digit() || c == '.');
            i += n.len();
            if matches!(chars.get(i), Some('e' | 'E')) {
                let signed = matches!(chars.get(i + 1), Some('+' | '-'));
                let from = i + 1 + usize::from(signed);
                let end = chars[from.min(chars.len())..]
                    .iter()
                    .take_while(|c| c.is_ascii_digit())
                    .count();
                n.extend(&chars[i..(from + end).min(chars.len())]);
                i = (from + end).min(chars.len());
            }
            out.push((at, Token::Number(n)));
        } else if matches!(c, '\'' | '"' | '`') {
            // A doubled quote is the quote itself.
            let mut s = String::new();
            i += 1;
            loop {
                match chars.get(i) {
                    None => return fail(at, format!("the {c} is not closed")),
                    Some(q) if *q == c && chars.get(i + 1) == Some(&c) => i += 1,
                    Some(q) if *q == c => break,
                    Some(_) => {}
                }
                s.push(chars[i]);
                i += 1;
            }
            i += 1;
            out.push((
                at,
                match c {
                    '`' => Token::Column(s),
                    _ => Token::Text(s),
                },
            ));
        } else if c.is_alphabetic() || c == '_' {
            let word = take(&|c| c.is_alphanumeric() || c == '_');
            i += word.chars().count();
            out.push((at, Token::Word(word)));
        } else {
            let rest: String = chars[i..].iter().take(2).collect();
            let Some(sign) = SIGNS.iter().find(|s| rest.starts_with(**s)) else {
                return fail(at, format!("`{c}` has no meaning here"));
            };
            i += sign.len();
            out.push((at, Token::Sign(sign)));
        }
    }
    out.push((chars.len() + 1, Token::End));
    Ok(out)
}

/// What a piece of text turned out to be.
#[derive(Clone)]
enum Piece {
    Value(DynExpr),
    Test(DynCondition),
}

struct Parser<'f> {
    /// The formulas with a name it may call.
    own: &'f DynFormulas,
    tokens: Vec<(usize, Token)>,
    next: usize,
    depth: usize,
    /// Each finished piece and its first letter, the inner ones first; only
    /// for [`located`].
    places: Option<Vec<(usize, Piece)>>,
}

impl<'f> Parser<'f> {
    fn of(text: &str, own: &'f DynFormulas) -> Parsed<Self> {
        Ok(Self {
            own,
            tokens: tokens(text)?,
            next: 0,
            depth: 0,
            places: None,
        })
    }

    /// `piece`, which began at `at`, is finished.
    fn done(&mut self, at: usize, piece: Piece) -> Piece {
        if let Some(places) = &mut self.places {
            places.push((at, piece.clone()));
        }
        piece
    }

    fn at(&self) -> usize {
        self.tokens[self.next].0
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.next].1
    }

    fn advance(&mut self) -> Token {
        let token = self.peek().clone();
        if token != Token::End {
            self.next += 1;
        }
        token
    }

    fn sign(&mut self, among: &[&'static str]) -> Option<&'static str> {
        match *self.peek() {
            Token::Sign(s) if among.contains(&s) => {
                self.next += 1;
                Some(s)
            }
            _ => None,
        }
    }

    fn word(&mut self, word: &str) -> bool {
        let is = matches!(self.peek(), Token::Word(w) if w.eq_ignore_ascii_case(word));
        self.next += usize::from(is);
        is
    }

    fn want(&mut self, sign: &'static str) -> Parsed<()> {
        match self.sign(&[sign]) {
            Some(_) => Ok(()),
            None => self.unexpected(&format!("`{sign}`")),
        }
    }

    fn unexpected<T>(&self, wanted: &str) -> Parsed<T> {
        let found = match self.peek() {
            Token::End => "the end".to_owned(),
            Token::Number(s) | Token::Word(s) | Token::Column(s) => format!("`{s}`"),
            Token::Text(s) => format!("'{s}'"),
            Token::Sign(s) => format!("`{s}`"),
        };
        fail(self.at(), format!("expected {wanted}, found {found}"))
    }

    fn end(&self) -> Parsed<()> {
        match self.peek() {
            Token::End => Ok(()),
            _ => self.unexpected("a sign such as `+`"),
        }
    }

    /// Text can nest deeper than data may; the stack must not.
    fn deeper<T>(&mut self, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        self.depth += 1;
        if self.depth > MAX_DEPTH * 2 {
            return fail(self.at(), "it nests too deep");
        }
        let out = read(self);
        self.depth -= 1;
        out
    }

    fn value(&self, at: usize, piece: Piece) -> Parsed<DynExpr> {
        match piece {
            Piece::Value(e) => Ok(e),
            Piece::Test(_) => fail(at, "a condition stands where a value should: use `if(…)`"),
        }
    }

    /// A yes-or-no column alone is a condition too.
    fn test(&self, at: usize, piece: Piece) -> Parsed<DynCondition> {
        match piece {
            Piece::Test(c) => Ok(c),
            Piece::Value(e @ DynExpr::Column(_)) => Ok(e.compare(DynOp::Eq, DynExpr::value(true))),
            Piece::Value(_) => fail(at, "a value stands where a condition should"),
        }
    }

    fn any(&mut self) -> Parsed<Piece> {
        self.deeper(|p| {
            p.joined("or", DynCondition::Or, |p| {
                p.joined("and", DynCondition::And, Self::not)
            })
        })
    }

    fn joined(
        &mut self,
        word: &str,
        join: fn(Vec<DynCondition>) -> DynCondition,
        read: impl Fn(&mut Self) -> Parsed<Piece>,
    ) -> Parsed<Piece> {
        let at = self.at();
        let first = read(self)?;
        if !self.word(word) {
            return Ok(first);
        }
        let mut all = vec![self.test(at, first)?];
        loop {
            let next_at = self.at();
            let next = read(self)?;
            all.push(self.test(next_at, next)?);
            if !self.word(word) {
                return Ok(self.done(at, Piece::Test(join(all))));
            }
        }
    }

    fn not(&mut self) -> Parsed<Piece> {
        if !self.word("not") {
            return self.compared();
        }
        let at = self.at();
        let piece = self.deeper(Self::not)?;
        Ok(Piece::Test(self.test(at, piece)?.negate()))
    }

    fn compared(&mut self) -> Parsed<Piece> {
        let at = self.at();
        let left = self.sum()?;
        if self.word("is") {
            let not = self.word("not");
            if !self.word("null") {
                return self.unexpected("`null`");
            }
            let test = self.value(at, left)?.is_null();
            let test = if not { test.negate() } else { test };
            return Ok(self.done(at, Piece::Test(test)));
        }
        let Some(sign) = self.sign(&["<=", ">=", "<>", "!=", "=", "<", ">"]) else {
            return Ok(left);
        };
        let op = match sign {
            "=" => DynOp::Eq,
            "<" => DynOp::Lt,
            "<=" => DynOp::Lte,
            ">" => DynOp::Gt,
            ">=" => DynOp::Gte,
            _ => DynOp::Ne,
        };
        let left = self.value(at, left)?;
        let right_at = self.at();
        let right = self.sum()?;
        let test = left.compare(op, self.value(right_at, right)?);
        Ok(self.done(at, Piece::Test(test)))
    }

    fn sum(&mut self) -> Parsed<Piece> {
        self.chain(&["+", "-"], |p| p.chain(&["*", "/", "%"], Self::signed))
    }

    fn chain(
        &mut self,
        signs: &[&'static str],
        read: impl Fn(&mut Self) -> Parsed<Piece>,
    ) -> Parsed<Piece> {
        let at = self.at();
        let mut left = read(self)?;
        while let Some(sign) = self.sign(signs) {
            let op = match sign {
                "+" => DynMathOp::Add,
                "-" => DynMathOp::Sub,
                "*" => DynMathOp::Mul,
                "/" => DynMathOp::Div,
                _ => DynMathOp::Rem,
            };
            let right_at = self.at();
            let right = read(self)?;
            let right = self.value(right_at, right)?;
            left = Piece::Value(self.value(at, left)?.math(op, right));
            left = self.done(at, left);
        }
        Ok(left)
    }

    fn signed(&mut self) -> Parsed<Piece> {
        let at = self.at();
        if self.sign(&["-"]).is_none() {
            return self.atom();
        }
        if let Token::Number(n) = self.peek().clone() {
            self.next += 1;
            return number(at, &format!("-{n}"));
        }
        let piece = self.deeper(Self::signed)?;
        let e = self.value(at, piece)?;
        Ok(Piece::Value(DynExpr::value(0_i64).math(DynMathOp::Sub, e)))
    }

    fn atom(&mut self) -> Parsed<Piece> {
        let at = self.at();
        let piece = self.one()?;
        Ok(self.done(at, piece))
    }

    fn one(&mut self) -> Parsed<Piece> {
        let at = self.at();
        let e = match self.peek().clone() {
            Token::Sign("(") => {
                self.next += 1;
                let inner = self.any()?;
                self.want(")")?;
                return Ok(inner);
            }
            Token::Sign(_) | Token::End => return self.unexpected("a column or a value"),
            Token::Number(n) => {
                self.next += 1;
                return number(at, &n);
            }
            Token::Text(s) => DynExpr::value(s),
            Token::Column(c) => return self.column(at, &c),
            Token::Word(w) => {
                let lower = w.to_ascii_lowercase();
                let called = matches!(self.tokens[self.next + 1].1, Token::Sign("("));
                if called {
                    return self.called(at, &lower);
                }
                match lower.as_str() {
                    "true" => DynExpr::value(true),
                    "false" => DynExpr::value(false),
                    "null" => return fail(at, "write `is null`, or `nullif(a, b)`"),
                    word if WORDS.contains(&word) => {
                        return self.unexpected("a column or a value");
                    }
                    _ => return self.column(at, &w),
                }
            }
        };
        self.advance();
        Ok(Piece::Value(e))
    }

    /// `city`, or `customer.city` of a joined row.
    fn column(&mut self, at: usize, name: &str) -> Parsed<Piece> {
        self.next += 1;
        let first = ident(at, name)?;
        if self.sign(&["."]).is_none() {
            return Ok(Piece::Value(DynExpr::Column(first)));
        }
        let at = self.at();
        let (Token::Word(name) | Token::Column(name)) = self.peek().clone() else {
            return self.unexpected("a column");
        };
        self.next += 1;
        Ok(Piece::Value(DynExpr::joined(first, ident(at, &name)?)))
    }

    fn called(&mut self, at: usize, name: &str) -> Parsed<Piece> {
        self.next += 2;
        if name == "if" {
            return self.branches();
        }
        // `date('2026-01-31')` and the like are plain values.
        let after = self.tokens.get(self.next + 1).map(|(_, t)| t);
        if let (Token::Text(s), Some(Token::Sign(")"))) = (self.peek().clone(), after) {
            let bad = || fail(at, format!("'{s}' is no {name}"));
            let value = match name {
                "date" => s.parse().ok().map(DynValue::Date),
                "time" => s.parse().ok().map(DynValue::Time),
                "uuid" => s.parse().ok().map(DynValue::Uuid),
                "datetime" => chrono::DateTime::parse_from_rfc3339(&s)
                    .ok()
                    .map(|t| DynValue::DateTime(t.with_timezone(&chrono::Utc))),
                _ => None,
            };
            if value.is_some() || matches!(name, "date" | "time" | "uuid" | "datetime") {
                let Some(value) = value else { return bad() };
                self.next += 2;
                return Ok(Piece::Value(DynExpr::Value(value)));
            }
        }
        let function = DynFunction::ALL.iter().find(|f| f.name() == name);
        let own = self.own;
        let formula = own.get(name).filter(|_| function.is_none());
        if function.is_none() && formula.is_none() {
            return fail(at, format!("there is no function `{name}`"));
        }
        let mut args = Vec::new();
        loop {
            let at = self.at();
            let arg = self.any()?;
            args.push(self.value(at, arg)?);
            if self.sign(&[","]).is_none() {
                self.want(")")?;
                break;
            }
        }
        Ok(Piece::Value(match (function, formula) {
            (Some(function), _) => DynExpr::call(*function, args),
            (None, Some(formula)) => formula.of(args),
            (None, None) => unreachable!("one of them"),
        }))
    }

    /// `if(condition, value, …, otherwise)`; the last one may be missing.
    fn branches(&mut self) -> Parsed<Piece> {
        let mut when = Vec::new();
        loop {
            let at = self.at();
            let first = self.any()?;
            if !when.is_empty() && self.sign(&[")"]).is_some() {
                let otherwise = Some(Box::new(self.value(at, first)?));
                return Ok(Piece::Value(DynExpr::Case { when, otherwise }));
            }
            let condition = self.test(at, first)?;
            self.want(",")?;
            let at = self.at();
            let then = self.any()?;
            let then = self.value(at, then)?;
            when.push(DynWhen { condition, then });
            if self.sign(&[","]).is_none() {
                self.want(")")?;
                let otherwise = None;
                return Ok(Piece::Value(DynExpr::Case { when, otherwise }));
            }
        }
    }
}

fn ident(at: usize, name: &str) -> Parsed<DynIdent> {
    DynIdent::column(name).or_else(|_| fail(at, format!("`{name}` is no name of a column")))
}

/// A name as [`DynExpr::parse`] reads it, in backticks when it is a word.
struct Named<'a>(&'a DynIdent);

impl Display for Named<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if WORDS.contains(&self.0.as_str().to_ascii_lowercase().as_str()) {
            write!(f, "`{}`", self.0)
        } else {
            write!(f, "{}", self.0)
        }
    }
}

/// A whole number, a decimal, or a float when it has an exponent.
fn number(at: usize, text: &str) -> Parsed<Piece> {
    let value = if text.contains(['e', 'E']) {
        let v = text.parse::<f64>().ok().filter(|v| v.is_finite());
        v.map(DynValue::Float)
    } else if text.contains('.') {
        text.parse::<Decimal>().ok().map(DynValue::Decimal)
    } else {
        text.parse::<i64>().ok().map(DynValue::Int)
    };
    match value {
        Some(v) => Ok(Piece::Value(DynExpr::Value(v))),
        None => fail(at, format!("`{text}` is no number, or too large")),
    }
}

pub(crate) fn parse_expr(text: &str, own: &DynFormulas) -> Parsed<DynExpr> {
    let mut p = Parser::of(text, own)?;
    let piece = p.any()?;
    p.end()?;
    p.value(1, piece)
}

pub(crate) fn parse_condition(text: &str, own: &DynFormulas) -> Parsed<DynCondition> {
    let mut p = Parser::of(text, own)?;
    let piece = p.any()?;
    p.end()?;
    p.test(1, piece)
}

/// `name` already means something in a formula.
pub(crate) fn is_word(name: &str) -> bool {
    WORDS.contains(&name) || is_function(name)
}

/// What [`located`] may find, as [`Piece`] knows it.
#[cfg(any(feature = "console", test))]
pub(crate) enum Asked<'a> {
    Value(&'a DynExpr),
    Test(&'a DynCondition),
}

/// The parsed text; `fits` says why a piece of it does not fit the table, and
/// the error then has the place of the innermost one that is wrong.
#[cfg(any(feature = "console", test))]
fn located(
    text: &str,
    own: &DynFormulas,
    whole: impl FnOnce(&Parser, Piece) -> Parsed<Piece>,
    fits: &dyn Fn(Asked<'_>) -> Result<(), String>,
) -> Parsed<Piece> {
    let mut p = Parser::of(text, own)?;
    p.places = Some(Vec::new());
    let piece = p.any()?;
    p.end()?;
    let piece = whole(&p, piece)?;
    let fits = |piece: &Piece| match piece {
        Piece::Value(e) => fits(Asked::Value(e)),
        Piece::Test(c) => fits(Asked::Test(c)),
    };
    let Err(why) = fits(&piece) else {
        return Ok(piece);
    };
    let places = p.places.unwrap_or_default();
    let place = |e: &DynExpr| {
        let mut all = places.iter().rev();
        all.find_map(|(at, p)| matches!(p, Piece::Value(x) if x == e).then_some(*at))
    };
    for (at, piece) in &places {
        let Err(why) = fits(piece) else { continue };
        let at = match piece {
            // The side that is no number.
            Piece::Value(DynExpr::Math { left, right, .. }) => {
                let zero = || DynExpr::value(0_i64);
                let bad = |e: &DynExpr| {
                    let alone = e.clone().math(DynMathOp::Add, zero());
                    fits(&Piece::Value(alone)).is_err()
                };
                let mut sides = [left, right].into_iter().filter(|e| bad(e));
                sides.next().and_then(|e| place(e))
            }
            Piece::Test(DynCondition::Compare { right, .. }) => place(right),
            _ => None,
        }
        .unwrap_or(*at);
        return fail(at, why);
    }
    fail(1, why)
}

impl DynExpr {
    /// [`Self::parse`], where `fits` judges each piece.
    #[cfg(any(feature = "console", test))]
    pub(crate) fn read(
        text: &str,
        fits: &dyn Fn(Asked<'_>) -> Result<(), String>,
    ) -> Result<Self, DynModelError> {
        let whole = |p: &Parser, piece| p.value(1, piece).map(Piece::Value);
        match located(text, &DynFormulas::default(), whole, fits)? {
            Piece::Value(e) => Ok(e),
            Piece::Test(_) => fail(1, "a condition stands where a value should: use `if(…)`"),
        }
    }

    /// A formula from text: `round(price * qty, 2)`.
    ///
    /// Columns by name, in a query also `customer.city`; `'text'`; `+ - * / %`; the functions of
    /// [`DynFunction`]; `if(paid = true, total, 0)`. [`DynFormulas::parse`] knows formulas of
    /// one's own too.
    ///
    /// # Errors
    /// [`DynModelError::Formula`], with the place of the first wrong letter.
    pub fn parse(text: &str) -> Result<Self, DynModelError> {
        parse_expr(text, &DynFormulas::default())
    }
}

impl DynCondition {
    /// [`Self::parse`], where `fits` judges each piece.
    #[cfg(any(feature = "console", test))]
    pub(crate) fn read(
        text: &str,
        fits: &dyn Fn(Asked<'_>) -> Result<(), String>,
    ) -> Result<Self, DynModelError> {
        let whole = |p: &Parser, piece| p.test(1, piece).map(Piece::Test);
        match located(text, &DynFormulas::default(), whole, fits)? {
            Piece::Test(c) => Ok(c),
            Piece::Value(_) => fail(1, "a value stands where a condition should"),
        }
    }

    /// A condition from text: `price > 0 and (paid or note is not null)`.
    ///
    /// # Errors
    /// As [`DynExpr::parse`].
    pub fn parse(text: &str) -> Result<Self, DynModelError> {
        parse_condition(text, &DynFormulas::default())
    }
}

impl FromStr for DynExpr {
    type Err = DynModelError;

    fn from_str(text: &str) -> Result<Self, DynModelError> {
        Self::parse(text)
    }
}

impl FromStr for DynCondition {
    type Err = DynModelError;

    fn from_str(text: &str) -> Result<Self, DynModelError> {
        Self::parse(text)
    }
}

fn quoted(f: &mut Formatter<'_>, s: &str) -> fmt::Result {
    write!(f, "'{}'", s.replace('\'', "''"))
}

impl Display for DynValue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(n) => write!(f, "{n}"),
            Self::Float(v) => write!(f, "{v:e}"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Text(s) => quoted(f, s),
            // With a point, or it reads back as a whole number.
            Self::Decimal(d) if d.scale() == 0 => write!(f, "{d}.0"),
            Self::Decimal(d) => write!(f, "{d}"),
            Self::DateTime(t) => write!(f, "datetime('{}')", t.to_rfc3339()),
            Self::Date(d) => write!(f, "date('{d}')"),
            Self::Time(t) => write!(f, "time('{t}')"),
            Self::Uuid(u) => write!(f, "uuid('{u}')"),
        }
    }
}

/// How tightly a formula's outer sign binds.
fn strength(e: &DynExpr) -> u8 {
    match e {
        DynExpr::Math {
            op: DynMathOp::Add | DynMathOp::Sub,
            ..
        } => 1,
        DynExpr::Math { .. } => 2,
        _ => 3,
    }
}

/// `inner`, in brackets when `loose`.
fn bracketed(f: &mut Formatter<'_>, inner: &dyn Display, loose: bool) -> fmt::Result {
    if loose {
        write!(f, "({inner})")
    } else {
        write!(f, "{inner}")
    }
}

fn listed(f: &mut Formatter<'_>, items: &[&dyn Display]) -> fmt::Result {
    for (i, item) in items.iter().enumerate() {
        let comma = if i == 0 { "" } else { ", " };
        write!(f, "{comma}{item}")?;
    }
    f.write_str(")")
}

/// The text [`Self::parse`] reads back as the same formula.
impl Display for DynExpr {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Column(c) => write!(f, "{}", Named(c)),
            Self::Joined { join, column } => write!(f, "{}.{}", Named(join), Named(column)),
            Self::Value(v) => write!(f, "{v}"),
            Self::Math { left, op, right } => {
                let sign = match op {
                    DynMathOp::Add => "+",
                    DynMathOp::Sub => "-",
                    DynMathOp::Mul => "*",
                    DynMathOp::Div => "/",
                    DynMathOp::Rem => "%",
                };
                let own = strength(self);
                bracketed(f, left, strength(left) < own)?;
                write!(f, " {sign} ")?;
                bracketed(f, right, strength(right) <= own)
            }
            Self::Call { function, args } => {
                write!(f, "{}(", function.name())?;
                let args: Vec<&dyn Display> = args.iter().map(|a| a as _).collect();
                listed(f, &args)
            }
            Self::Named { formula, args } => {
                write!(f, "{}(", formula.name)?;
                let args: Vec<&dyn Display> = args.iter().map(|a| a as _).collect();
                listed(f, &args)
            }
            Self::Case { when, otherwise } => {
                f.write_str("if(")?;
                let branches = when.iter();
                let mut items: Vec<&dyn Display> = branches
                    .flat_map(|w| [&w.condition as &dyn Display, &w.then])
                    .collect();
                items.extend(otherwise.as_deref().map(|e| e as &dyn Display));
                listed(f, &items)
            }
        }
    }
}

/// The text [`Self::parse`] reads back as the same condition.
impl Display for DynCondition {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let joined = |f: &mut Formatter<'_>, xs: &[Self], word: &str| {
            for (i, x) in xs.iter().enumerate() {
                if i > 0 {
                    write!(f, " {word} ")?;
                }
                bracketed(f, x, matches!(x, Self::And(_) | Self::Or(_)))?;
            }
            Ok(())
        };
        match self {
            Self::Compare { left, op, right } => {
                let sign = match op {
                    DynOp::Eq => "=",
                    DynOp::Ne => "<>",
                    DynOp::Lt => "<",
                    DynOp::Lte => "<=",
                    DynOp::Gt => ">",
                    DynOp::Gte => ">=",
                };
                write!(f, "{left} {sign} {right}")
            }
            Self::IsNull(e) => write!(f, "{e} is null"),
            Self::And(xs) => joined(f, xs, "and"),
            Self::Or(xs) => joined(f, xs, "or"),
            Self::Not(x) => {
                if let Self::IsNull(e) = &**x {
                    return write!(f, "{e} is not null");
                }
                f.write_str("not ")?;
                bracketed(f, x, !matches!(**x, Self::Not(_)))
            }
        }
    }
}
