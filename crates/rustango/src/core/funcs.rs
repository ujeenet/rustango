//! Scalar database functions — text, math, comparison, date/time.
//!
//! Each builder returns an [`Expr::Function`]. Calls compose freely
//! with `F()`, arithmetic, other functions, and literal values.
//!
//! ```ignore
//! use rustango::core::F;
//! use rustango::core::funcs::{
//!     lower, concat, coalesce, greatest, round_to,
//!     now, extract_year, extract_month, extract_weekday, bucket,
//! };
//!
//! // Text — normalize a name on the way in.
//! .set_expr("name_norm", lower(F("name")))
//!
//! // Text — build a display string. Array elements must be homogeneous;
//! // `.into()` lifts each one to `Expr`.
//! .set_expr("display", concat([F("first").into(), " ".into(), F("last").into()]))
//!
//! // Comparison — pick the first non-NULL.
//! .set_expr("nickname", coalesce([F("nickname").into(), F("username").into(), "anon".into()]))
//!
//! // Math composed with arithmetic from #1.
//! .set_expr("rounded", round_to(F("score") * 100_i64, 0_i32))
//! .where_(Post::priority.eq_expr(greatest([F("a").into(), F("b").into(), 5_i64.into()])))
//!
//! // Date/time — server-side wall-clock + denormalize date components
//! // into indexable integer columns for cheap cohort queries.
//! .set_expr("published_at", now())
//! .set_expr("bucket_year", extract_year(F("created_at")))
//! .set_expr("weekday", extract_weekday(F("created_at")))    // 0 = Sunday
//! .set_expr("month", bucket(F("created_at"), DateKind::Month)) // DATE on every backend
//! ```
//!
//! ## Per-dialect notes
//!
//! - **`concat`** emits `||` on PG and SQLite, `CONCAT` on MySQL. A NULL
//!   argument gives NULL on every database.
//! - **`greatest` / `least`** emit SQLite's scalar `MAX(a, b, …)` /
//!   `MIN(a, b, …)`. A single argument errors on SQLite, where it
//!   would mean the aggregate instead. **⚠ NULL differs:** PG skips it,
//!   MySQL and SQLite give NULL.
//! - **`length`** counts characters on every database; it emits
//!   `CHAR_LENGTH` on MySQL.
//! - **`round(x, n)`** wants a numeric on PG. A float column or literal is
//!   cast there and back for you; cast any other float expression first.
//! - **`lpad`, `rpad`, `repeat`, `substr`, `round`** take any integer type
//!   for a length or a place; on PG it must fit an `i32`.
//! - **`now()`** emits `NOW()` on PG, `UTC_TIMESTAMP(6)` on MySQL and an RFC3339
//!   `strftime(…, 'now')` on SQLite, so the value matches what every
//!   other write path stores in a SQLite datetime column.
//! - **`extract_*`** always return an integer.
//! - **`extract_weekday`** is normalized to 0 = Sunday, 6 = Saturday
//!   on all three backends.
//! - **`extract_quarter`** gives the same value on all three backends.
//! - **`extract_week`** is the ISO 8601 week on all three backends.
//! - **`bucket`** gives a `DATE` on every backend, in UTC or a fixed offset.
//! - **`decimal_div`** gives a decimal with 10 digits after the point, and
//!   NULL for a zero divisor.
//!
//! ## Composition with `F()` + arithmetic
//!
//! Every builder takes `impl Into<Expr>`, so [`F`], primitives,
//! [`SqlValue`] and any other [`Expr`] pass straight in:
//!
//! ```ignore
//! // Functions nest freely — each returns Expr.
//! upper(trim(F("name")))
//!
//! // Variadic builders take IntoIterator<Item = Expr>; lift each
//! // element with .into() at the call site.
//! concat([F("first").into(), " ".into(), F("last").into()])
//!
//! // Arithmetic from #1 composes with function results.
//! round_to(abs(F("score") * 100_i64), 2_i32)
//! ```
//!
//! [`F`]: crate::core::F
//! [`SqlValue`]: crate::core::SqlValue
//! [`Expr`]: crate::core::Expr
//! [`Expr::Function`]: crate::core::Expr::Function

use super::expr::{Expr, ScalarFn};
use super::{Bucket, DateKind, JsonAs, JsonPathStep, SqlValue};

// ---------- Unary functions ----------

/// `LOWER(arg)`.
#[must_use]
pub fn lower(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Lower, arg)
}

/// `UPPER(arg)`.
#[must_use]
pub fn upper(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Upper, arg)
}

/// How many characters `arg` has: `LENGTH(arg)`, on MySQL `CHAR_LENGTH(arg)`.
#[must_use]
pub fn length(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Length, arg)
}

/// `TRIM(arg)` — strip leading and trailing whitespace.
#[must_use]
pub fn trim(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Trim, arg)
}

/// `LTRIM(arg)` — strip leading whitespace.
#[must_use]
pub fn ltrim(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::LTrim, arg)
}

/// `RTRIM(arg)` — strip trailing whitespace.
#[must_use]
pub fn rtrim(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::RTrim, arg)
}

/// `ABS(arg)` — absolute value.
#[must_use]
pub fn abs(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Abs, arg)
}

/// `CEIL(arg)` — ceiling. The bundled SQLite has no `CEIL`, so it gets the
/// same result built from `ROUND`.
#[must_use]
pub fn ceil(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Ceil, arg)
}

/// `FLOOR(arg)` — floor. On SQLite as [`ceil`].
#[must_use]
pub fn floor(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Floor, arg)
}

// ---------- Binary / 3-ary ----------

/// `ROUND(x)` — round to integer. See [`round_to`] for precision arg.
#[must_use]
pub fn round(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Round, arg)
}

/// `ROUND(x, n)` — round to `n` decimal places. `n` is typically an
/// integer literal; pass `0` for integer rounding, and a negative one for
/// tens and hundreds (1234.56 at -2 is 1200). SQLite reads negative places
/// that come from a column as 0.
#[must_use]
pub fn round_to(arg: impl Into<Expr>, n: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::Round,
        args: vec![arg.into(), n.into()],
    }
}

/// `SUBSTRING(s, start, length)` — 1-indexed. PG uses the `FROM…FOR…`
/// form, MySQL / SQLite the comma form. Same result.
#[must_use]
pub fn substr(s: impl Into<Expr>, start: impl Into<Expr>, length: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::Substr,
        args: vec![s.into(), start.into(), length.into()],
    }
}

/// `REPLACE(s, from, to)` — replace every non-overlapping match.
#[must_use]
pub fn replace(s: impl Into<Expr>, from: impl Into<Expr>, to: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::Replace,
        args: vec![s.into(), from.into(), to.into()],
    }
}

/// `NULLIF(a, b)` — `NULL` when `a == b`, else `a`.
#[must_use]
pub fn nullif(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::NullIf,
        args: vec![a.into(), b.into()],
    }
}

/// Digits after the point in a [`decimal_div`].
pub(crate) const DECIMAL_DIV_PLACES: u32 = 10;

/// `a / b` as a decimal with 10 digits after the point, the same on every
/// backend, and NULL when `b` is zero. A plain `/` on two integers drops the
/// fraction, and fails on a zero in PostgreSQL.
///
/// ```
/// use rustango::core::funcs::decimal_div;
/// use rustango::core::F;
/// let each = decimal_div(F("total"), F("qty"));
/// ```
#[must_use]
pub fn decimal_div(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::DecimalDiv,
        args: vec![a.into(), b.into()],
    }
}

// ---------- Variadic ----------

/// `CONCAT(a, b, …)` — string concatenation. PG and SQLite emit `||`.
/// NULL when any argument is NULL.
///
/// Takes `IntoIterator<Item = Expr>`. A Rust array is homogeneous, so
/// call `.into()` on every element:
///
/// ```ignore
/// concat([F("first").into(), " ".into(), F("last").into()])
/// ```
#[must_use]
pub fn concat<I>(args: I) -> Expr
where
    I: IntoIterator<Item = Expr>,
{
    variadic(ScalarFn::Concat, args)
}

/// `COALESCE(a, b, c, …)` — first non-NULL argument.
/// See [`concat()`](crate::core::funcs::concat) re: passing args as
/// already-lifted `Expr`.
#[must_use]
pub fn coalesce<I>(args: I) -> Expr
where
    I: IntoIterator<Item = Expr>,
{
    variadic(ScalarFn::Coalesce, args)
}

/// `GREATEST(a, b, …)` (PG/MySQL) / `MAX(a, b, …)` scalar (SQLite).
/// PG skips a NULL argument; MySQL and SQLite then give NULL.
#[must_use]
pub fn greatest<I>(args: I) -> Expr
where
    I: IntoIterator<Item = Expr>,
{
    variadic(ScalarFn::Greatest, args)
}

/// `LEAST(a, b, …)` (PG/MySQL) / `MIN(a, b, …)` scalar (SQLite).
/// NULL as in [`greatest`].
#[must_use]
pub fn least<I>(args: I) -> Expr
where
    I: IntoIterator<Item = Expr>,
{
    variadic(ScalarFn::Least, args)
}

// ---------- Date / time functions ----------

/// `NOW()` — server-side wall-clock timestamp. 0-arg. SQLite emits an
/// RFC3339 `strftime(…, 'now')` so the text matches other write paths.
#[must_use]
pub fn now() -> Expr {
    Expr::Function {
        kind: ScalarFn::Now,
        args: Vec::new(),
    }
}

/// [`now`] plus `secs` seconds, by the database's clock; a negative number
/// is in the past. Lease and claim code on several servers then shares one
/// clock. NULL seconds give NULL.
///
/// ```
/// use rustango::core::funcs::now_plus_secs;
/// let lease_until = now_plus_secs(30_i64);
/// ```
#[must_use]
pub fn now_plus_secs(secs: impl Into<Expr>) -> Expr {
    // One bind type: a cached PostgreSQL statement keeps its first one, so a
    // fraction after a whole number would be read as the wrong type.
    let secs = match secs.into() {
        Expr::Literal(SqlValue::I16(n)) => Expr::Literal(SqlValue::F64(n.into())),
        Expr::Literal(SqlValue::I32(n)) => Expr::Literal(SqlValue::F64(n.into())),
        #[allow(clippy::cast_precision_loss)]
        Expr::Literal(SqlValue::I64(n)) => Expr::Literal(SqlValue::F64(n as f64)),
        Expr::Literal(SqlValue::F32(n)) => Expr::Literal(SqlValue::F64(n.into())),
        other => other,
    };
    unary(ScalarFn::NowPlusSecs, secs)
}

/// `EXTRACT(YEAR FROM x)` — calendar year as integer.
#[must_use]
pub fn extract_year(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ExtractYear, arg)
}

/// `EXTRACT(MONTH FROM x)` — month component (1–12) as integer.
#[must_use]
pub fn extract_month(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ExtractMonth, arg)
}

/// `EXTRACT(DAY FROM x)` — day-of-month (1–31) as integer.
#[must_use]
pub fn extract_day(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ExtractDay, arg)
}

/// `EXTRACT(HOUR FROM x)` — hour (0–23) as integer.
#[must_use]
pub fn extract_hour(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ExtractHour, arg)
}

/// `EXTRACT(MINUTE FROM x)` — minute (0–59) as integer.
#[must_use]
pub fn extract_minute(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ExtractMinute, arg)
}

/// `EXTRACT(SECOND FROM x)` — second (0–59) as integer.
#[must_use]
pub fn extract_second(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ExtractSecond, arg)
}

/// `EXTRACT(WEEK FROM x)` — the ISO 8601 week (1–53, Monday start) as
/// an integer, the same on every backend. 2023-01-01 is week 52.
#[must_use]
pub fn extract_week(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ExtractWeek, arg)
}

/// `EXTRACT(DOW FROM x)` — day-of-week. **Normalized to 0 = Sunday,
/// 6 = Saturday** across all three dialects. See [`ScalarFn::ExtractWeekDay`].
#[must_use]
pub fn extract_weekday(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ExtractWeekDay, arg)
}

/// `EXTRACT(QUARTER FROM x)` — quarter (1–4) as integer. Native on
/// PG / MySQL; SQLite computes it from the month as `((month + 2) / 3)`.
#[must_use]
pub fn extract_quarter(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ExtractQuarter, arg)
}

/// The first day of the year, quarter, month, week or day that holds `source`,
/// a date or a time. A `NaiveDate` on every backend, NULL for NULL; UTC unless
/// [`Bucket::zone`] says otherwise.
///
/// ```
/// use rustango::core::funcs::bucket;
/// use rustango::core::{DateKind, Expr, WeekStart, F};
/// let month = bucket(F("placed_at"), DateKind::Month);
/// let india = chrono::FixedOffset::east_opt(19_800).unwrap(); // +05:30
/// let week = bucket(F("placed_at"), DateKind::Week(WeekStart::Monday)).zone(india);
/// # let _: (Expr, Expr) = (month.into(), week.into());
/// ```
pub fn bucket(source: impl Into<Expr>, unit: DateKind) -> Bucket {
    Bucket::new(source.into(), unit)
}

// ---------- Internal helpers ----------

fn unary(kind: ScalarFn, arg: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind,
        args: vec![arg.into()],
    }
}

fn variadic<I>(kind: ScalarFn, args: I) -> Expr
where
    I: IntoIterator<Item = Expr>,
{
    Expr::Function {
        kind,
        args: args.into_iter().collect(),
    }
}

// ---------- pg_trgm functions ----------

/// `SIMILARITY(a, b)` — pg_trgm trigram similarity, a `real` in
/// `[0, 1]`. Annotate with it and order by it for ranked fuzzy search:
///
/// ```ignore
/// use rustango::core::F;
/// use rustango::core::funcs::trigram_similarity;
/// Article::objects()
///     .annotate("rank", trigram_similarity(F("title"), "rusty programming"))
///     .order_by_desc("rank")
/// ```
///
/// Needs `CREATE EXTENSION pg_trgm`. **PG-only.**
#[must_use]
pub fn trigram_similarity(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::TrigramSimilarity,
        args: vec![a.into(), b.into()],
    }
}

/// `WORD_SIMILARITY(a, b)` — the per-word form of
/// [`trigram_similarity`]. Pairs with the `__trigram_word_similar`
/// lookup. Needs `CREATE EXTENSION pg_trgm`. **PG-only.**
#[must_use]
pub fn trigram_word_similarity(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::TrigramWordSimilarity,
        args: vec![a.into(), b.into()],
    }
}

// ---------- Postgres FTS scalar fns ----------

/// `to_tsvector(<expr>)` — build a `tsvector` from a text expression
/// using the database's default text-search config. Pairs with
/// [`plainto_tsquery`] + [`ts_rank`] for ranked search:
///
/// ```ignore
/// use rustango::core::funcs::{to_tsvector, plainto_tsquery, ts_rank};
/// use rustango::core::F;
/// Article::objects()
///     .annotate(
///         "rank",
///         ts_rank(to_tsvector(F("body")), plainto_tsquery("rust orm")),
///     )
///     .order_by_desc("rank")
/// ```
///
/// **PG-only.**
#[must_use]
pub fn to_tsvector(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ToTsVector, arg)
}

/// `plainto_tsquery(<expr>)` — parse a plain user string into a
/// `tsquery`. **PG-only.**
#[must_use]
pub fn plainto_tsquery(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::PlainToTsQuery, arg)
}

/// `ts_rank(<tsvector>, <tsquery>)` — FTS relevance score (`real`).
/// Order by it with [`to_tsvector`] + [`plainto_tsquery`].
/// **PG-only.**
#[must_use]
pub fn ts_rank(vector: impl Into<Expr>, query: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::TsRank,
        args: vec![vector.into(), query.into()],
    }
}

/// `ts_headline(<doc>, <tsquery>)` — FTS snippet with the default
/// `<b>…</b>` highlighting. Use [`ts_headline_with`] for custom
/// markers or fragment counts.
///
/// ```ignore
/// use rustango::core::funcs::{ts_headline, plainto_tsquery};
/// use rustango::core::F;
/// Article::objects()
///     .annotate("snippet", ts_headline(F("body"), plainto_tsquery("rust orm")))
/// ```
///
/// **PG-only**.
#[must_use]
pub fn ts_headline(doc: impl Into<Expr>, query: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::TsHeadline,
        args: vec![doc.into(), query.into()],
    }
}

/// `ts_headline(<doc>, <tsquery>, <options>)` — FTS snippet with
/// custom options. `options` is a key=value string, for example
/// `"StartSel='<mark>', StopSel='</mark>', MaxFragments=1"`.
/// **PG-only.**
#[must_use]
pub fn ts_headline_with(
    doc: impl Into<Expr>,
    query: impl Into<Expr>,
    options: impl Into<Expr>,
) -> Expr {
    Expr::Function {
        kind: ScalarFn::TsHeadline,
        args: vec![doc.into(), query.into(), options.into()],
    }
}

/// `phraseto_tsquery(<expr>)` — builds a `tsquery` that keeps word
/// order: `"rust orm"` → `'rust' <-> 'orm'`. Use it when the exact
/// phrase matters; [`plainto_tsquery`] ignores order. **PG-only.**
#[must_use]
pub fn phraseto_tsquery(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::PhraseToTsQuery, arg)
}

/// `websearch_to_tsquery(<expr>)` — accepts Google-style syntax:
/// quoted `"exact phrase"`, `-exclude`, the literal `OR`. The best
/// fit for a user-facing search box. **PG-only.**
#[must_use]
pub fn websearch_to_tsquery(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::WebsearchToTsQuery, arg)
}

/// `to_tsquery(<expr>)` — the raw `tsquery` operator syntax
/// (`'rust & orm'`, `'rust | python'`, `'rust & !python'`). Lower
/// level than [`plainto_tsquery`]: you must pass valid syntax, so use
/// it for queries the app builds, not raw user input. **PG-only.**
#[must_use]
pub fn to_tsquery(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::ToTsQuery, arg)
}

/// `ts_rank_cd(<tsvector>, <tsquery>)` — cover-density ranking. Same
/// shape as [`ts_rank`], but it also weighs how close the matched
/// terms sit. Better for short documents and phrases. **PG-only.**
#[must_use]
pub fn ts_rank_cd(vector: impl Into<Expr>, query: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::TsRankCd,
        args: vec![vector.into(), query.into()],
    }
}

// ---------- Cast, padding, hashes, more math ----------

/// `CAST(<expr> AS <ty>)` — explicit type coercion. The writer maps
/// `ty` to the right SQL type token per dialect via
/// [`crate::sql::Dialect::cast_type`].
///
/// ```ignore
/// use rustango::core::{funcs, FieldType, F};
/// funcs::cast(F("amount"), FieldType::I64);
/// // CAST(amount AS BIGINT) on PG, AS SIGNED on MySQL, AS INTEGER on SQLite
/// ```
///
/// A cast to a whole number rounds: 3.7 is 4. A half goes away from zero,
/// but a float half goes to the even number on PG and MySQL (2.5 is 2). A
/// `DateTime` cast to `Date` or `Time` gives the day or the time in UTC;
/// SQLite keeps the time to the millisecond.
#[must_use]
pub fn cast(expr: impl Into<Expr>, ty: super::field_type::FieldType) -> Expr {
    Expr::Cast {
        expr: Box::new(expr.into()),
        ty,
    }
}

/// `LPAD(s, len, fill)` — left-pad `s` to `len` characters with
/// `fill`. SQLite has no such function, so it gets a
/// `substr(printf(...))` fallback.
#[must_use]
pub fn lpad(s: impl Into<Expr>, len: impl Into<Expr>, fill: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::LPad,
        args: vec![s.into(), len.into(), fill.into()],
    }
}

/// `RPAD(s, len, fill)` — right-pad. Mirror of [`lpad`].
#[must_use]
pub fn rpad(s: impl Into<Expr>, len: impl Into<Expr>, fill: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::RPad,
        args: vec![s.into(), len.into(), fill.into()],
    }
}

/// `MD5(s)` → hex string. Built in on PG and MySQL. **SQLite errors**
/// with `OpNotSupportedInDialect`.
#[must_use]
pub fn md5(s: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Md5, s)
}

/// `SHA1(s)` → hex string. PG uses `pgcrypto`'s `digest()`, so it
/// needs `CREATE EXTENSION pgcrypto`. MySQL uses `SHA1()`.
/// **SQLite errors.**
#[must_use]
pub fn sha1(s: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Sha1, s)
}

/// `SHA256(s)` → hex string. PG uses `pgcrypto`'s `digest()`, MySQL
/// `SHA2(s, 256)`. **SQLite errors.**
#[must_use]
pub fn sha256(s: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Sha256, s)
}

/// `POSITION(needle IN hay)` (PG) / `LOCATE(needle, hay)` (MySQL) /
/// `INSTR(hay, needle)` (SQLite). All return the 1-indexed position
/// of the first match, or 0 when there is none. Argument order is
/// `(needle, hay)`; the SQLite writer swaps the two for you. Upper and
/// lower case differ.
#[must_use]
pub fn position(needle: impl Into<Expr>, hay: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::Position,
        args: vec![needle.into(), hay.into()],
    }
}

/// `REPEAT(s, n)` — repeat `s` `n` times. SQLite has no such
/// function, so it gets a `replace(hex(zeroblob(n)), '00', s)` fallback.
#[must_use]
pub fn repeat(s: impl Into<Expr>, n: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::Repeat,
        args: vec![s.into(), n.into()],
    }
}

/// `REVERSE(s)` — reverse a string. PG and MySQL native;
/// **SQLite errors** (no built-in).
#[must_use]
pub fn reverse(s: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Reverse, s)
}

/// `SIGN(x)` → -1, 0, or 1, and NULL for NULL. PG/MySQL native; SQLite
/// emits a CASE expression with the same result.
#[must_use]
pub fn sign(x: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Sign, x)
}

/// `a % b` — modulo. Every dialect uses `%`, so this lowers to
/// [`Expr::BinOp`] with [`super::expr::BinOp::Mod`] rather than a
/// function call. The function spelling is there so it composes with
/// the other `funcs` builders.
#[must_use]
pub fn mod_(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    a.into().binop(super::expr::BinOp::Mod, b)
}

/// `POWER(a, b)` — `a` raised to the `b`th. Native on PG / MySQL.
/// **SQLite errors**: the function needs
/// `SQLITE_ENABLE_MATH_FUNCTIONS`, which sqlx-sqlite does not build
/// with, so the writer fails early instead of at runtime.
#[must_use]
pub fn power(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::Power,
        args: vec![a.into(), b.into()],
    }
}

/// `SQRT(x)` — square root. Native on PG / MySQL; SQLite has the
/// same build-flag limit as [`power`].
#[must_use]
pub fn sqrt(x: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Sqrt, x)
}

// ---------- Trigonometry ----------

/// `SIN(x)`, `x` in radians. Native on PG / MySQL; SQLite has the same
/// build-flag limit as [`power`].
#[must_use]
pub fn sin(x: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Sin, x)
}

/// `COS(x)`, `x` in radians. Same SQLite limit as [`sin`].
#[must_use]
pub fn cos(x: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Cos, x)
}

/// `TAN(x)`, `x` in radians. Same SQLite limit as [`sin`].
#[must_use]
pub fn tan(x: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Tan, x)
}

/// `ATAN2(y, x)` — the angle of the point `(x, y)` in radians, from -π to
/// π. `y` comes first, as in [`f64::atan2`]. Same SQLite limit as [`sin`].
#[must_use]
pub fn atan2(y: impl Into<Expr>, x: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::Atan2,
        args: vec![y.into(), x.into()],
    }
}

/// `RADIANS(x)` — degrees to radians, on every backend.
#[must_use]
pub fn radians(x: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Radians, x)
}

/// `DEGREES(x)` — radians to degrees, on every backend.
#[must_use]
pub fn degrees(x: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Degrees, x)
}

// ---------- Logs, constants, intervals ----------

/// `LN(x)` — natural log (base e). Native on PG / MySQL. On SQLite it
/// needs 3.35+ built with `SQLITE_ENABLE_MATH_FUNCTIONS`, so the
/// writer errors on default sqlx-sqlite builds.
#[must_use]
pub fn log(x: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Log, x)
}

/// `LOG(base, x)` — log of `x` in base `base`, of integers, decimals or
/// floats. Same SQLite build-flag limit as [`log`].
#[must_use]
pub fn log_with_base(base: impl Into<Expr>, x: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::LogWithBase,
        args: vec![base.into(), x.into()],
    }
}

/// `EXP(x)` — `e^x`. Native on PG / MySQL; same SQLite build-flag
/// limit as [`log`].
#[must_use]
pub fn exp(x: impl Into<Expr>) -> Expr {
    unary(ScalarFn::Exp, x)
}

/// `PI()` — π as a numeric constant. PG `pi()`, MySQL `PI()`, SQLite
/// emits the literal `3.141592653589793`.
#[must_use]
pub fn pi() -> Expr {
    Expr::Function {
        kind: ScalarFn::Pi,
        args: Vec::new(),
    }
}

/// `RANDOM()` — pseudo-random number. **The range differs**: PG and
/// MySQL return a float in `[0, 1)`; SQLite returns a 64-bit integer
/// in `[-2^63, 2^63)`. Normalize app-side for portable code.
#[must_use]
pub fn random() -> Expr {
    Expr::Function {
        kind: ScalarFn::Random,
        args: Vec::new(),
    }
}

/// `MAKE_INTERVAL(years, months, days, hours, minutes, seconds)` —
/// **PG-only**; MySQL and SQLite have no `interval` type and emit
/// `OpNotSupportedInDialect`. Pass zeros for unused fields.
#[must_use]
pub fn make_interval(
    years: impl Into<Expr>,
    months: impl Into<Expr>,
    days: impl Into<Expr>,
    hours: impl Into<Expr>,
    minutes: impl Into<Expr>,
    seconds: impl Into<Expr>,
) -> Expr {
    Expr::Function {
        kind: ScalarFn::MakeInterval,
        args: vec![
            years.into(),
            months.into(),
            days.into(),
            hours.into(),
            minutes.into(),
            seconds.into(),
        ],
    }
}

/// `AGE(ts1, ts2)` — time between two timestamps. **The return type
/// differs**: PG gives an `interval`, MySQL numeric seconds, SQLite a
/// `REAL` count of seconds. Use it on one backend, or wrap the PG
/// call in `EXTRACT(EPOCH FROM …)` to get seconds everywhere.
#[must_use]
pub fn age(ts1: impl Into<Expr>, ts2: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::Age,
        args: vec![ts1.into(), ts2.into()],
    }
}

/// `date_trunc(unit, ts AT TIME ZONE tz)` (PG) and the equivalents on
/// MySQL / SQLite. `unit` is one of `"year" | "month" | "day" |
/// "hour" | "minute" | "second"`. `tz` is an IANA name on PG / MySQL
/// (`"America/New_York"`) or a `±HH:MM` offset on SQLite. Any other
/// unit emits `OpNotSupportedInDialect`.
///
/// PG returns a timestamp, MySQL / SQLite return text. Cast app-side
/// if you need a typed value. MySQL returns NULL for a named zone when
/// its time zone tables are not loaded; `check --deploy` warns.
#[must_use]
pub fn trunc_with_tz(ts: impl Into<Expr>, unit: &'static str, tz: &'static str) -> Expr {
    Expr::Function {
        kind: ScalarFn::TruncWithTz,
        args: vec![
            ts.into(),
            Expr::Literal(SqlValue::String(unit.to_owned())),
            Expr::Literal(SqlValue::String(tz.to_owned())),
        ],
    }
}

// ---------- JSON path extraction ----------

/// `<source> -> 'k1' -> 'k2' ->> 'k3'` (PG) /
/// `JSON_UNQUOTE(JSON_EXTRACT(...))` (MySQL) /
/// `json_extract(...)` (SQLite).
///
/// Builds an [`Expr::JsonPath`] over a JSON column or expression.
/// Each `&str` in `keys` is an object-key step (`$.<key>`); `as_`
/// picks how the value is read (see [`JsonAs`](super::JsonAs)).
///
/// ```ignore
/// use rustango::core::{JsonAs, F};
/// use rustango::core::funcs::json_path;
///
/// // data->'address'->>'city' (PG) /
/// // JSON_UNQUOTE(JSON_EXTRACT(data, '$."address"."city"')) (MySQL) /
/// // json_extract(data, '$.address.city') (SQLite)
/// json_path(F("data"), &["address", "city"], JsonAs::Text);
/// ```
///
/// Use [`json_path_indexed`] when array indices are needed.
#[must_use]
pub fn json_path(source: impl Into<Expr>, keys: &[&str], as_: JsonAs) -> Expr {
    Expr::JsonPath {
        source: Box::new(source.into()),
        path: keys
            .iter()
            .map(|k| JsonPathStep::Key((*k).to_owned()))
            .collect(),
        as_,
    }
}

/// `JSON_ARRAY_LENGTH(x)` — number of elements in a JSON array.
/// Emits `jsonb_array_length` on PG, `JSON_LENGTH` on MySQL,
/// `json_array_length` on SQLite.
///
/// ```ignore
/// use rustango::core::funcs::{json_array_length, json_path};
/// use rustango::core::{JsonAs, SqlValue};
///
/// // SELECT … WHERE jsonb_array_length(data -> 'tags') > 0
/// QuerySet::<Post>::default()
///     .where_raw(WhereExpr::ExprCompare {
///         lhs: json_array_length(json_path(F("data"), &["tags"], JsonAs::Json)),
///         op: Op::Gt,
///         rhs: Expr::Literal(SqlValue::I64(0)),
///     })
/// ```
///
/// Non-array input behaves differently on each backend: PG errors,
/// MySQL counts an object's keys and gives 1 for a scalar, SQLite
/// (3.38+) returns 0. If your data is mixed, filter the arrays first.
#[must_use]
pub fn json_array_length(arg: impl Into<Expr>) -> Expr {
    unary(ScalarFn::JsonArrayLength, arg)
}

/// Like [`json_path`], but the steps may mix keys and array indices:
/// `[JsonPathStep::Key("items"), JsonPathStep::Index(0),
/// JsonPathStep::Key("name")]` reads `data.items[0].name`.
#[must_use]
pub fn json_path_indexed(
    source: impl Into<Expr>,
    steps: impl IntoIterator<Item = JsonPathStep>,
    as_: JsonAs,
) -> Expr {
    Expr::JsonPath {
        source: Box::new(source.into()),
        path: steps.into_iter().collect(),
        as_,
    }
}

// ---- PostGIS spatial functions -------
//
// All PG/PostGIS-only — MySQL / SQLite emit `OpNotSupportedInDialect`.
// Pass a column as `F("col")` and a literal point as a bare
// `crate::sql::Point`, which is `Into<Expr>`.

/// `ST_Distance(a, b)` — distance between two geometries in SRID
/// units, as `double precision`. Order by it for nearest-neighbour
/// queries, or use [`crate::query::QuerySet::order_by_distance_to`].
#[must_use]
pub fn st_distance(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::StDistance,
        args: vec![a.into(), b.into()],
    }
}

/// `ST_DWithin(a, b, distance)` — true when `a` is within `distance`
/// (SRID units) of `b`. Use it in `.where_raw(...)`, or use the
/// [`crate::query::QuerySet::filter_dwithin`] shortcut.
#[must_use]
pub fn st_dwithin(a: impl Into<Expr>, b: impl Into<Expr>, distance: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::StDWithin,
        args: vec![a.into(), b.into(), distance.into()],
    }
}

/// `ST_Contains(a, b)` — boolean "geometry `a` completely contains `b`".
#[must_use]
pub fn st_contains(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::StContains,
        args: vec![a.into(), b.into()],
    }
}

/// `ST_Within(a, b)` — boolean "geometry `a` is completely inside `b`".
#[must_use]
pub fn st_within(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::StWithin,
        args: vec![a.into(), b.into()],
    }
}

/// `ST_Intersects(a, b)` — boolean "the geometries share any point".
#[must_use]
pub fn st_intersects(a: impl Into<Expr>, b: impl Into<Expr>) -> Expr {
    Expr::Function {
        kind: ScalarFn::StIntersects,
        args: vec![a.into(), b.into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{SqlValue, F};

    #[test]
    fn unary_builds_function_with_one_arg() {
        let e = lower(F("name"));
        let Expr::Function { kind, args } = e else {
            panic!("expected Function variant")
        };
        assert_eq!(kind, ScalarFn::Lower);
        assert_eq!(args, vec![Expr::Column("name")]);
    }

    #[test]
    fn variadic_collects_iter() {
        let e = concat([F("a").into(), " ".into(), F("b").into()]);
        let Expr::Function { kind, args } = e else {
            panic!()
        };
        assert_eq!(kind, ScalarFn::Concat);
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], Expr::Column("a"));
        assert_eq!(args[1], Expr::Literal(SqlValue::String(" ".into())));
        assert_eq!(args[2], Expr::Column("b"));
    }

    #[test]
    fn coalesce_variadic_takes_vec() {
        let args: Vec<Expr> = vec![F("a").into(), F("b").into(), 0_i32.into()];
        let e = coalesce(args);
        let Expr::Function { kind, args } = e else {
            panic!()
        };
        assert_eq!(kind, ScalarFn::Coalesce);
        assert_eq!(args.len(), 3);
    }

    #[test]
    fn substr_is_3ary() {
        let e = substr(F("title"), 1_i64, 10_i64);
        let Expr::Function { kind, args } = e else {
            panic!()
        };
        assert_eq!(kind, ScalarFn::Substr);
        assert_eq!(args.len(), 3);
    }

    #[test]
    fn round_one_arg_vs_two() {
        let e = round(F("score"));
        let Expr::Function { args, .. } = e else {
            panic!()
        };
        assert_eq!(args.len(), 1);

        let e = round_to(F("score"), 2_i32);
        let Expr::Function { args, .. } = e else {
            panic!()
        };
        assert_eq!(args.len(), 2);
    }

    #[test]
    fn functions_compose_via_into_expr() {
        // upper(concat([first, " ", last]))
        let e = upper(concat([F("first").into(), " ".into(), F("last").into()]));
        let Expr::Function {
            kind: outer_kind,
            args: outer_args,
        } = e
        else {
            panic!()
        };
        assert_eq!(outer_kind, ScalarFn::Upper);
        assert_eq!(outer_args.len(), 1);
        let Expr::Function {
            kind: inner_kind, ..
        } = &outer_args[0]
        else {
            panic!("inner should be a Function")
        };
        assert_eq!(*inner_kind, ScalarFn::Concat);
    }
}
