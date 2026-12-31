//! Typed column references — the compile-time-checked side of the
//! query API.
//!
//! `#[derive(Model)]` makes one zero-sized type per scalar field and
//! exposes it as a `pub const` on the struct, so you write `User::id`,
//! `User::name` and so on. Each one carries its own `Value` type, so
//! `User::id.eq("alice")` fails to compile instead of raising a
//! runtime `TypeMismatch`.

use crate::sql::ForeignKey;
use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;

use super::{
    Assignment, Bucket, CaseBuilder, Expr, Filter, Model, NullsOrder, Op, OrderClause, SqlValue,
    TextEnum, WhereExpr,
};

/// A typed reference to a single scalar column on `Self::Model`.
///
/// `#[derive(Model)]` writes the impls. You normally reach them
/// through the `User::<field>` consts, not by naming the trait.
pub trait Column: Copy + 'static {
    /// The model the column belongs to.
    type Model: Model;
    /// The Rust-side type of the column. Must be convertible into `SqlValue`.
    type Value: Into<SqlValue>;
    /// Rust-side field name.
    const NAME: &'static str;
    /// SQL-side column name.
    const COLUMN: &'static str;
    /// Dialect-neutral classification.
    const FIELD_TYPE: super::FieldType;

    /// `column = value`.
    fn eq<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::Eq, value.into().into())
    }

    /// `column <> value`.
    fn ne<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::Ne, value.into().into())
    }

    /// `column < value`.
    fn lt<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::Lt, value.into().into())
    }

    /// `column <= value`.
    fn lte<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::Lte, value.into().into())
    }

    /// `column > value`.
    fn gt<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::Gt, value.into().into())
    }

    /// `column >= value`.
    fn gte<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::Gte, value.into().into())
    }

    /// `column LIKE value` — case-sensitive. In a pattern of your own a `\`
    /// escapes on PostgreSQL and MySQL and is a plain letter on SQLite; for
    /// text to find as it is, use the `__contains` lookup.
    fn like<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::Like, value.into().into())
    }

    /// `column NOT LIKE value` — case-sensitive.
    fn not_like<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::NotLike, value.into().into())
    }

    /// `column ILIKE value` — case-insensitive (Postgres).
    fn ilike<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::ILike, value.into().into())
    }

    /// `column NOT ILIKE value` — case-insensitive (Postgres).
    fn not_ilike<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::NotILike, value.into().into())
    }

    /// `__contains` — the value is a **literal** substring.
    /// `%` and `_` in it match themselves: they are escaped and the
    /// SQL carries `ESCAPE '!'` on every dialect. Use [`Column::like`]
    /// for a raw pattern you build yourself.
    ///
    /// On a JSON column it matches the stored text, which only agrees across
    /// backends inside one key or string value: SQLite stores `{"a":1}`,
    /// PostgreSQL and MySQL print `{"a": 1}`.
    fn contains(self, value: impl AsRef<str>) -> TypedFilter<Self::Model> {
        Self::escaped_like(self, "%", "%", value, false)
    }

    /// `__icontains` — case-insensitive literal substring
    /// match.
    fn icontains(self, value: impl AsRef<str>) -> TypedFilter<Self::Model> {
        Self::escaped_like(self, "%", "%", value, true)
    }

    /// `__startswith` — literal prefix match.
    fn startswith(self, value: impl AsRef<str>) -> TypedFilter<Self::Model> {
        Self::escaped_like(self, "", "%", value, false)
    }

    /// `__istartswith` — case-insensitive literal prefix
    /// match.
    fn istartswith(self, value: impl AsRef<str>) -> TypedFilter<Self::Model> {
        Self::escaped_like(self, "", "%", value, true)
    }

    /// `__endswith` — literal suffix match.
    fn endswith(self, value: impl AsRef<str>) -> TypedFilter<Self::Model> {
        Self::escaped_like(self, "%", "", value, false)
    }

    /// `__iendswith` — case-insensitive literal suffix match.
    fn iendswith(self, value: impl AsRef<str>) -> TypedFilter<Self::Model> {
        Self::escaped_like(self, "%", "", value, true)
    }

    /// `__iexact` — case-insensitive **equality**. The value
    /// is a literal, never a pattern: `%` and `_` match themselves.
    /// [`Column::ilike`] instead binds your pattern as written.
    fn iexact(self, value: impl AsRef<str>) -> TypedFilter<Self::Model> {
        Self::escaped_like(self, "", "", value, true)
    }

    /// Shared builder for the escaped-LIKE lookups above. It escapes
    /// the value with [`crate::core::escape_like`] and picks the
    /// matching `*Escaped` op, so the two can never drift apart.
    #[doc(hidden)]
    fn escaped_like(
        self,
        prefix: &str,
        suffix: &str,
        value: impl AsRef<str>,
        case_insensitive: bool,
    ) -> TypedFilter<Self::Model> {
        let escaped = super::query::escape_like(value.as_ref());
        let op = if case_insensitive {
            Op::ILikeEscaped
        } else {
            Op::LikeEscaped
        };
        TypedFilter::scalar(
            Self::COLUMN,
            op,
            SqlValue::String(format!("{prefix}{escaped}{suffix}")),
        )
    }

    /// `column REGEXP pattern` — POSIX regex match, the `__regex` lookup.
    /// The pattern is bound as a `String`. Emits PG `~`, MySQL
    /// `REGEXP`, SQLite `REGEXP`.
    ///
    /// On SQLite you must register a `regexp(pattern, value)`
    /// user-function yourself. sqlx-sqlite only provides one through
    /// its `regexp` cargo feature and the `.with_regexp()` builder.
    fn regex(self, pattern: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::Regex, SqlValue::String(pattern.into()))
    }

    /// `NOT column REGEXP pattern` — the negation of
    /// [`Column::regex`], with the same SQLite caveat.
    fn not_regex(self, pattern: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::NotRegex, SqlValue::String(pattern.into()))
    }

    /// Case-insensitive POSIX regex match, the `__iregex` lookup. Emits
    /// PG `~*`. MySQL and SQLite use
    /// `LOWER(col) REGEXP LOWER(pattern)`, so case folding does not
    /// depend on the collation.
    fn iregex(self, pattern: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::IRegex, SqlValue::String(pattern.into()))
    }

    /// Case-insensitive POSIX regex non-match — the negation of
    /// [`Column::iregex`].
    fn not_iregex(self, pattern: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::NotIRegex,
            SqlValue::String(pattern.into()),
        )
    }

    /// `column % pattern` — pg_trgm trigram similarity, the
    /// `__trigram_similar` lookup. Compares whole strings at
    /// `pg_trgm.similarity_threshold` (0.3 unless changed).
    /// **PG-only**: MySQL and SQLite reject it at compile time.
    /// Needs `CREATE EXTENSION pg_trgm` on the database.
    fn trigram_similar(self, pattern: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::TrigramSimilar,
            SqlValue::String(pattern.into()),
        )
    }

    /// `column %> pattern` — pg_trgm word similarity, the
    /// `__trigram_word_similar` lookup. Matches when **any word** in
    /// `column` is similar to the pattern. **PG-only**, and needs the
    /// same `pg_trgm` extension as [`Column::trigram_similar`].
    fn trigram_word_similar(self, pattern: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::TrigramWordSimilar,
            SqlValue::String(pattern.into()),
        )
    }

    /// `to_tsvector(column) @@ plainto_tsquery(query)` — Postgres
    /// full-text search, the `__search` lookup. Uses the database's
    /// default text-search config. **PG-only**: MySQL and SQLite
    /// reject it at compile time, because their FTS shapes
    /// (MATCH…AGAINST, FTS5 MATCH) need different table layouts.
    fn search(self, query: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::Search, SqlValue::String(query.into()))
    }

    /// `column @> value` — PG array containment, the
    /// `__array_contains` lookup. Returns rows whose array
    /// holds every element of `values`. **PG-only**: MySQL and SQLite
    /// have no array type and reject it at compile time.
    ///
    /// Only `I32`, `I64`, `String` and `Bool` elements can be bound.
    /// Any other element type panics at bind time.
    fn array_contains<V>(self, values: V) -> TypedFilter<Self::Model>
    where
        V: IntoIterator,
        V::Item: Into<SqlValue>,
    {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::ArrayContains,
            SqlValue::Array(values.into_iter().map(Into::into).collect()),
        )
    }

    /// `column <@ value` — PG array containment, inverted. The
    /// `__array_contained_by` lookup. **PG-only**.
    fn array_contained_by<V>(self, values: V) -> TypedFilter<Self::Model>
    where
        V: IntoIterator,
        V::Item: Into<SqlValue>,
    {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::ArrayContainedBy,
            SqlValue::Array(values.into_iter().map(Into::into).collect()),
        )
    }

    /// `column && value` — PG array overlap, the `__array_overlap`
    /// lookup. Returns rows whose array shares at least one element
    /// with `values`. **PG-only**.
    fn array_overlap<V>(self, values: V) -> TypedFilter<Self::Model>
    where
        V: IntoIterator,
        V::Item: Into<SqlValue>,
    {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::ArrayOverlap,
            SqlValue::Array(values.into_iter().map(Into::into).collect()),
        )
    }

    /// `column @> range_literal` — the range column contains the
    /// given range — the `__range_contains` lookup. `literal` is a PG
    /// range literal such as `"[1, 10)"` or
    /// `"[2025-01-01, 2025-02-01)"`; PG casts it to the column's
    /// range type. **PG-only**.
    fn range_contains(self, literal: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::RangeContains,
            SqlValue::RangeLiteral(literal.into()),
        )
    }

    /// `column <@ range_literal` — the range column is contained by
    /// the given range — the `__range_contained_by` lookup.
    /// **PG-only**.
    fn range_contained_by(self, literal: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::RangeContainedBy,
            SqlValue::RangeLiteral(literal.into()),
        )
    }

    /// `column && range_literal` — PG range overlap, the
    /// `__range_overlap` lookup. **PG-only**.
    fn range_overlap(self, literal: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::RangeOverlap,
            SqlValue::RangeLiteral(literal.into()),
        )
    }

    /// `column << range_literal` — PG strictly-left-of. **PG-only**.
    fn range_strictly_left(self, literal: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::RangeStrictlyLeft,
            SqlValue::RangeLiteral(literal.into()),
        )
    }

    /// `column >> range_literal` — PG strictly-right-of. **PG-only**.
    fn range_strictly_right(self, literal: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::RangeStrictlyRight,
            SqlValue::RangeLiteral(literal.into()),
        )
    }

    /// `column -|- range_literal` — PG range adjacency. **PG-only**.
    fn range_adjacent(self, literal: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::RangeAdjacent,
            SqlValue::RangeLiteral(literal.into()),
        )
    }

    /// `column IS NULL`.
    fn is_null(self) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::IsNull, SqlValue::Bool(true))
    }

    /// `column IS NOT NULL`.
    fn is_not_null(self) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::IsNull, SqlValue::Bool(false))
    }

    /// `column IN (v1, v2, …)`. An empty iterator matches no row.
    fn is_in<V, I>(self, values: I) -> TypedFilter<Self::Model>
    where
        V: Into<Self::Value>,
        I: IntoIterator<Item = V>,
    {
        let list: Vec<SqlValue> = values.into_iter().map(|v| v.into().into()).collect();
        TypedFilter::scalar(Self::COLUMN, Op::In, SqlValue::List(list))
    }

    /// `column IN (every spelling of value)`: rows stored under an alias
    /// match too, as they do when read back.
    fn eq_any_spelling(self, value: Self::Value) -> TypedFilter<Self::Model>
    where
        Self::Value: TextEnum,
    {
        let list = TextEnum::spellings(&value)
            .into_iter()
            .map(|s| SqlValue::String(s.to_owned()))
            .collect();
        TypedFilter::scalar(Self::COLUMN, Op::In, SqlValue::List(list))
    }

    /// `column NOT IN (v1, v2, …)`.
    fn not_in<V, I>(self, values: I) -> TypedFilter<Self::Model>
    where
        V: Into<Self::Value>,
        I: IntoIterator<Item = V>,
    {
        let list: Vec<SqlValue> = values.into_iter().map(|v| v.into().into()).collect();
        TypedFilter::scalar(Self::COLUMN, Op::NotIn, SqlValue::List(list))
    }

    /// `column BETWEEN lo AND hi`. Both bounds are inclusive.
    fn between<V: Into<Self::Value>>(self, lo: V, hi: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(
            Self::COLUMN,
            Op::Between,
            SqlValue::List(vec![lo.into().into(), hi.into().into()]),
        )
    }

    /// `column IS DISTINCT FROM value` — null-safe inequality.
    fn is_distinct_from<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::IsDistinctFrom, value.into().into())
    }

    /// `column IS NOT DISTINCT FROM value` — null-safe equality.
    fn is_not_distinct_from<V: Into<Self::Value>>(self, value: V) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::IsNotDistinctFrom, value.into().into())
    }

    /// JSONB `@>` — column contains the given JSON value.
    /// Bind a `serde_json::Value`.
    ///
    /// PostgreSQL and MySQL agree when the value has the column's shape at
    /// each key. MySQL also matches a scalar inside an array
    /// (`{"tags": "a"}` in `{"tags": ["a"]}`); SQLite has no containment.
    fn json_contains(self, value: serde_json::Value) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::JsonContains, SqlValue::Json(value))
    }

    /// JSONB `<@` — column is contained by the given JSON value.
    fn json_contained_by(self, value: serde_json::Value) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::JsonContainedBy, SqlValue::Json(value))
    }

    /// JSONB `?` — the key exists as a top-level key in the column.
    fn json_has_key(self, key: impl Into<String>) -> TypedFilter<Self::Model> {
        TypedFilter::scalar(Self::COLUMN, Op::JsonHasKey, SqlValue::String(key.into()))
    }

    /// JSONB `?|` — any of the given keys exist as top-level keys.
    fn json_has_any_key<I: IntoIterator<Item = impl Into<String>>>(
        self,
        keys: I,
    ) -> TypedFilter<Self::Model> {
        let list: Vec<SqlValue> = keys
            .into_iter()
            .map(|k| SqlValue::String(k.into()))
            .collect();
        TypedFilter::scalar(Self::COLUMN, Op::JsonHasAnyKey, SqlValue::List(list))
    }

    /// JSONB `?&` — all of the given keys exist as top-level keys.
    fn json_has_all_keys<I: IntoIterator<Item = impl Into<String>>>(
        self,
        keys: I,
    ) -> TypedFilter<Self::Model> {
        let list: Vec<SqlValue> = keys
            .into_iter()
            .map(|k| SqlValue::String(k.into()))
            .collect();
        TypedFilter::scalar(Self::COLUMN, Op::JsonHasAllKeys, SqlValue::List(list))
    }

    /// `SET column = value` for an UPDATE.
    fn set<V: Into<Self::Value>>(self, value: V) -> TypedAssignment<Self::Model> {
        // value: V → Self::Value → SqlValue → Expr; one `From` impl
        // per step.
        let sql: SqlValue = value.into().into();
        TypedAssignment {
            inner: Assignment {
                column: Self::COLUMN,
                value: sql.into(),
            },
            _model: PhantomData,
        }
    }

    /// `SET column = <expression>` for an UPDATE: a column of the same
    /// model (`Post::views.f() + 1`), an `F()` reference or any `Expr`.
    /// Use [`Column::set`] for a plain value.
    fn set_expr(self, expr: impl IntoModelExpr<Self::Model>) -> TypedAssignment<Self::Model> {
        TypedAssignment {
            inner: Assignment {
                column: Self::COLUMN,
                value: expr.into_model_expr(),
            },
            _model: PhantomData,
        }
    }

    /// This column in an expression: `Post::views.f() + 1`. Another
    /// model's column does not compile where a `Post` expression goes.
    fn f(self) -> ModelExpr<Self::Model> {
        ModelExpr::new(Expr::Column(Self::COLUMN))
    }

    /// `ORDER BY column ASC`, for [`QuerySet::order_by`](crate::query::QuerySet::order_by).
    fn asc(self) -> TypedOrder<Self::Model> {
        TypedOrder::new(Self::NAME, Self::COLUMN, false)
    }

    /// `ORDER BY column DESC`.
    fn desc(self) -> TypedOrder<Self::Model> {
        TypedOrder::new(Self::NAME, Self::COLUMN, true)
    }

    // ----- Column-vs-expression predicates -----

    /// `column = <expr>` — compare a column against another column
    /// or expression, not a bound value.
    /// Takes a column of the same model (`Post::b` or `Post::b.f() + 1`),
    /// an [`F`](crate::core::F) or any [`Expr`](crate::core::Expr); see
    /// [`IntoModelExpr`]. Returns a [`TypedExpr`], so `.and()` and
    /// `.or()` chain as usual.
    fn eq_expr(self, rhs: impl IntoModelExpr<Self::Model>) -> TypedExpr<Self::Model> {
        TypedExpr::column_cmp(Self::COLUMN, Op::Eq, rhs.into_model_expr())
    }

    /// `column <> <expr>`.
    fn ne_expr(self, rhs: impl IntoModelExpr<Self::Model>) -> TypedExpr<Self::Model> {
        TypedExpr::column_cmp(Self::COLUMN, Op::Ne, rhs.into_model_expr())
    }

    /// `column < <expr>` — the usual column-vs-column compare, e.g.
    /// `Booking::start_date.lt_expr(Booking::end_date)`.
    fn lt_expr(self, rhs: impl IntoModelExpr<Self::Model>) -> TypedExpr<Self::Model> {
        TypedExpr::column_cmp(Self::COLUMN, Op::Lt, rhs.into_model_expr())
    }

    /// `column <= <expr>`.
    fn lte_expr(self, rhs: impl IntoModelExpr<Self::Model>) -> TypedExpr<Self::Model> {
        TypedExpr::column_cmp(Self::COLUMN, Op::Lte, rhs.into_model_expr())
    }

    /// `column > <expr>`.
    fn gt_expr(self, rhs: impl IntoModelExpr<Self::Model>) -> TypedExpr<Self::Model> {
        TypedExpr::column_cmp(Self::COLUMN, Op::Gt, rhs.into_model_expr())
    }

    /// `column >= <expr>`.
    fn gte_expr(self, rhs: impl IntoModelExpr<Self::Model>) -> TypedExpr<Self::Model> {
        TypedExpr::column_cmp(Self::COLUMN, Op::Gte, rhs.into_model_expr())
    }
}

/// A `Filter` tagged with the model it applies to.
///
/// Built by the [`Column`] methods. `QuerySet<M>::where_` takes only
/// `TypedFilter<M>`, so a filter for one model cannot reach another
/// model's queryset.
pub struct TypedFilter<M: Model> {
    pub(crate) inner: Filter,
    _model: PhantomData<fn() -> M>,
}

impl<M: Model> TypedFilter<M> {
    fn scalar(column: &'static str, op: Op, value: SqlValue) -> Self {
        Self {
            inner: Filter { column, op, value },
            _model: PhantomData,
        }
    }

    /// Unwrap to the dialect-neutral filter form.
    #[must_use]
    pub fn into_filter(self) -> Filter {
        self.inner
    }

    /// Join with another predicate using SQL `AND`. Returns a
    /// [`TypedExpr`], so `.and()` / `.or()` can chain on the result.
    #[must_use]
    pub fn and<E: Into<TypedExpr<M>>>(self, rhs: E) -> TypedExpr<M> {
        TypedExpr::from(self).and(rhs)
    }

    /// Join with another predicate using SQL `OR`. Returns a
    /// [`TypedExpr`], so `.and()` / `.or()` can chain on the result.
    #[must_use]
    pub fn or<E: Into<TypedExpr<M>>>(self, rhs: E) -> TypedExpr<M> {
        TypedExpr::from(self).or(rhs)
    }

    /// Join with another predicate using SQL `XOR`.
    /// Returns a [`TypedExpr`], so `.and()` / `.or()`
    /// / `.xor()` can chain on the result.
    #[must_use]
    pub fn xor<E: Into<TypedExpr<M>>>(self, rhs: E) -> TypedExpr<M> {
        TypedExpr::from(self).xor(rhs)
    }

    /// Negate this predicate — emits `NOT (col op val)`.
    #[must_use]
    pub fn not(self) -> TypedExpr<M> {
        TypedExpr::from(self).not()
    }
}

impl<M: Model> From<TypedFilter<M>> for TypedExpr<M> {
    fn from(tf: TypedFilter<M>) -> Self {
        Self {
            inner: WhereExpr::Predicate(tf.inner),
            _model: PhantomData,
        }
    }
}

// --- Untyped lowering for `case().when(...)` and similar consumers.
//     It drops the model tag, so the caller must use the right
//     model's columns; the queryset still checks them at `compile()`
//     time.

impl<M: Model> From<TypedFilter<M>> for WhereExpr {
    fn from(tf: TypedFilter<M>) -> Self {
        Self::Predicate(tf.inner)
    }
}

impl<M: Model> From<TypedExpr<M>> for WhereExpr {
    fn from(te: TypedExpr<M>) -> Self {
        te.inner
    }
}

/// Typed boolean expression: a tree of [`TypedFilter`] joined with
/// `.and()` / `.or()`. Any `TypedFilter` converts into one through
/// `Into`, so you rarely name this type:
///
/// ```ignore
/// User::objects()
///     .where_(User::name.eq("alice").or(User::name.eq("bob")))
///     .where_(User::active.eq(true))
///     .fetch(&pool).await?;
/// // → WHERE ("name" = $1 OR "name" = $2) AND "active" = $3
/// ```
///
/// Each `.where_(…)` call AND-joins its expression to the WHERE
/// clause built so far. An `OR` must sit inside one `.where_()` call.
pub struct TypedExpr<M: Model> {
    pub(crate) inner: WhereExpr,
    _model: PhantomData<fn() -> M>,
}

impl<M: Model> TypedExpr<M> {
    /// Tag a dialect-neutral [`WhereExpr`] as an expression for `M`.
    /// Used by the [`crate::query::Q`] runtime builder and any other
    /// untyped source that needs to reach `.where_()`. Field names
    /// are still checked at `compile()` time, so a typo errors there.
    #[must_use]
    pub fn from_where_expr(inner: WhereExpr) -> Self {
        Self {
            inner,
            _model: PhantomData,
        }
    }

    /// Build a [`WhereExpr::ColumnCompare`] leaf — the `F()`-style
    /// "column <op> expr" predicate behind [`Column::eq_expr`] and
    /// friends.
    #[must_use]
    pub(crate) fn column_cmp(column: &'static str, op: Op, rhs: Expr) -> Self {
        Self {
            inner: WhereExpr::ColumnCompare(super::query::ColumnFilter { column, op, rhs }),
            _model: PhantomData,
        }
    }

    /// Unwrap to the dialect-neutral expression form.
    #[must_use]
    pub fn into_expr(self) -> WhereExpr {
        self.inner
    }

    /// Join with `AND`. Adjacent `And` nodes are flattened, so the
    /// tree stays shallow: `a.and(b).and(c)` gives
    /// `And(vec![a, b, c])`, not `And(And(a, b), c)`.
    #[must_use]
    pub fn and<E: Into<Self>>(self, rhs: E) -> Self {
        let rhs = rhs.into();
        let inner = match (self.inner, rhs.inner) {
            (WhereExpr::And(mut a), WhereExpr::And(b)) => {
                a.extend(b);
                WhereExpr::And(a)
            }
            (WhereExpr::And(mut a), b) => {
                a.push(b);
                WhereExpr::And(a)
            }
            (a, WhereExpr::And(mut b)) => {
                b.insert(0, a);
                WhereExpr::And(b)
            }
            (a, b) => WhereExpr::And(vec![a, b]),
        };
        Self {
            inner,
            _model: PhantomData,
        }
    }

    /// Join with `OR`. Adjacent `Or` nodes are flattened, so the tree
    /// stays shallow.
    #[must_use]
    pub fn or<E: Into<Self>>(self, rhs: E) -> Self {
        let rhs = rhs.into();
        let inner = match (self.inner, rhs.inner) {
            (WhereExpr::Or(mut a), WhereExpr::Or(b)) => {
                a.extend(b);
                WhereExpr::Or(a)
            }
            (WhereExpr::Or(mut a), b) => {
                a.push(b);
                WhereExpr::Or(a)
            }
            (a, WhereExpr::Or(mut b)) => {
                b.insert(0, a);
                WhereExpr::Or(b)
            }
            (a, b) => WhereExpr::Or(vec![a, b]),
        };
        Self {
            inner,
            _model: PhantomData,
        }
    }

    /// Join with `XOR`. Matches a row
    /// when an odd number of operands are true. Adjacent `Xor` nodes
    /// flatten like `.and()` / `.or()`, so `a.xor(b).xor(c)` keeps
    /// that odd-parity meaning instead of nesting `(a^b)^c`.
    #[must_use]
    pub fn xor<E: Into<Self>>(self, rhs: E) -> Self {
        let rhs = rhs.into();
        let inner = match (self.inner, rhs.inner) {
            (WhereExpr::Xor(mut a), WhereExpr::Xor(b)) => {
                a.extend(b);
                WhereExpr::Xor(a)
            }
            (WhereExpr::Xor(mut a), b) => {
                a.push(b);
                WhereExpr::Xor(a)
            }
            (a, WhereExpr::Xor(mut b)) => {
                b.insert(0, a);
                WhereExpr::Xor(b)
            }
            (a, b) => WhereExpr::Xor(vec![a, b]),
        };
        Self {
            inner,
            _model: PhantomData,
        }
    }

    /// Negate this expression — emits `NOT (…)`.
    #[must_use]
    pub fn not(self) -> Self {
        Self {
            inner: WhereExpr::Not(Box::new(self.inner)),
            _model: PhantomData,
        }
    }
}

/// An `Assignment` tagged with the model it applies to.
pub struct TypedAssignment<M: Model> {
    pub(crate) inner: Assignment,
    _model: PhantomData<fn() -> M>,
}

impl<M: Model> TypedAssignment<M> {
    /// Unwrap to the dialect-neutral assignment form.
    #[must_use]
    pub fn into_assignment(self) -> Assignment {
        self.inner
    }
}

/// A mixed list of typed [`Column`] references for one model. Drives
/// `Model::save_partial_typed(...)`.
///
/// Each field is its own zero-sized type, so `&[Post::title,
/// Post::slug]` does not type-check: the element types differ. A
/// tuple does, because every slot keeps its own type, and the
/// `Column<Model = M>` bound on each slot checks at compile time that
/// they all belong to the same model:
///
/// ```ignore
/// post.save_partial_typed((Post::title, Post::slug), &pool).await?;
/// //                       ──────────  ──────────
/// //                       title_col   slug_col   ← distinct ZSTs
/// //
/// // (Post::title, Author::name)  →  compile error: Author::name's
/// //                                  Model = Author, not Post.
/// ```
///
/// The trait is sealed: only the built-in tuple impls implement it.
pub trait TypedFieldList<M: Model>: sealed::Sealed {
    /// Rust-side field names, in tuple order. Passed to
    /// [`crate::core::ModelSchema::field`] to resolve SQL columns,
    /// the same way the string-keyed [`Model::save_partial`] path
    /// does.
    ///
    /// [`Model::save_partial`]: crate::core::Model
    fn rust_field_names(&self) -> Vec<&'static str>;
}

mod sealed {
    pub trait Sealed {}
}

/// Single-element tuple — supports the `(Post::title,)` one-field call.
impl<M: Model, A: Column<Model = M>> TypedFieldList<M> for (A,) {
    fn rust_field_names(&self) -> Vec<&'static str> {
        vec![A::NAME]
    }
}
impl<A> sealed::Sealed for (A,) {}

// Tuple impls up to 12 elements. For more fields than that, use
// `save_partial(&[&str], _)` instead.
macro_rules! impl_typed_field_list_tuple {
    ( $( ( $($T:ident),+ ) ),+ $(,)? ) => {
        $(
            impl<M: Model, $($T: Column<Model = M>),+> TypedFieldList<M> for ($($T,)+) {
                fn rust_field_names(&self) -> Vec<&'static str> {
                    vec![$($T::NAME),+]
                }
            }
            impl<$($T),+> sealed::Sealed for ($($T,)+) {}
        )+
    };
}

impl_typed_field_list_tuple!(
    (A, B),
    (A, B, C),
    (A, B, C, D),
    (A, B, C, D, E),
    (A, B, C, D, E, F),
    (A, B, C, D, E, F, G),
    (A, B, C, D, E, F, G, H),
    (A, B, C, D, E, F, G, H, I),
    (A, B, C, D, E, F, G, H, I, J),
    (A, B, C, D, E, F, G, H, I, J, K),
    (A, B, C, D, E, F, G, H, I, J, K, L),
);

// ------------------------------------------------------------------
// Strict ordering, expressions, relations and aggregate inputs. Each
// trait below also takes the relaxed (string) form, so one method name
// serves both flavours.

/// Seals for the traits below: only rustango implements them.
pub(crate) mod seal {
    pub trait Order {}
    pub trait ModelExpr {}
    pub trait WindowOrder {}
    pub trait ColumnRef {}

    pub trait AggArg {}
    pub trait ColumnOf {}
    pub trait Related {}
    pub trait ForeignKey {}
    pub trait ForeignKeyOf {}
}

/// One typed `ORDER BY` key on a column of `M`, from
/// [`Column::asc`] / [`Column::desc`]. [`QuerySet::order_by`] takes it,
/// or an array of them, and refuses another model's column at build time.
///
/// ```no_run
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_ord_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub views: i64 }
/// # fn demo() {
/// use rustango::core::Column as _;
/// let qs = Post::objects().order_by([Post::views.desc(), Post::id.asc()]);
/// # }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0277
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_ord_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub views: i64 }
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_ord_author")]
/// # pub struct Author { #[rustango(primary_key)] pub id: i64, pub views: i64 }
/// # fn demo() {
/// use rustango::core::Column as _;
/// let qs = Post::objects().order_by(Author::id.asc());
/// # }
/// # fn main() {}
/// ```
///
/// [`QuerySet::order_by`]: crate::query::QuerySet::order_by
#[must_use]
pub struct TypedOrder<M: Model> {
    field: &'static str,
    column: &'static str,
    desc: bool,
    _model: PhantomData<fn() -> M>,
}

impl<M: Model> Clone for TypedOrder<M> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<M: Model> Copy for TypedOrder<M> {}

impl<M: Model> TypedOrder<M> {
    const fn new(field: &'static str, column: &'static str, desc: bool) -> Self {
        Self {
            field,
            column,
            desc,
            _model: PhantomData,
        }
    }

    /// NULLs before every value, on every backend.
    pub fn nulls_first(self) -> TypedNullsOrder<M> {
        TypedNullsOrder {
            order: self,
            nulls: NullsOrder::First,
        }
    }

    /// NULLs after every value, on every backend.
    pub fn nulls_last(self) -> TypedNullsOrder<M> {
        TypedNullsOrder {
            order: self,
            nulls: NullsOrder::Last,
        }
    }

    fn key(self, nulls: NullsOrder) -> OrderKey<'static> {
        OrderKey::Typed {
            field: self.field,
            desc: self.desc,
            nulls,
        }
    }
}

/// A [`TypedOrder`] with its NULL placement pinned, from
/// [`TypedOrder::nulls_first`] / [`TypedOrder::nulls_last`]. Window
/// `ORDER BY` has no NULL placement, so only querysets and aggregates take it.
#[must_use]
pub struct TypedNullsOrder<M: Model> {
    order: TypedOrder<M>,
    nulls: NullsOrder,
}

impl<M: Model> Clone for TypedNullsOrder<M> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<M: Model> Copy for TypedNullsOrder<M> {}

/// One `ORDER BY` key as the builders store it.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum OrderKey<'n> {
    /// A field name (or alias), checked at `compile()`.
    Name { name: &'n str, desc: bool },
    /// A typed column; `field` is its Rust name.
    Typed {
        field: &'static str,
        desc: bool,
        nulls: NullsOrder,
    },
}

/// What `order_by` takes on a queryset or aggregate of `M`: the relaxed
/// `&[("field", desc)]` (checked at `compile()`), or a strict
/// [`TypedOrder`] / [`TypedNullsOrder`], alone, in an array or a `Vec`.
pub trait IntoOrderBy<'n, M: Model>: seal::Order {
    #[doc(hidden)]
    fn into_order_keys(self) -> Vec<OrderKey<'n>>;
}

impl<'n> seal::Order for &[(&'n str, bool)] {}
impl<'n, M: Model> IntoOrderBy<'n, M> for &[(&'n str, bool)] {
    fn into_order_keys(self) -> Vec<OrderKey<'n>> {
        self.iter()
            .map(|&(name, desc)| OrderKey::Name { name, desc })
            .collect()
    }
}
impl<'n, const N: usize> seal::Order for &[(&'n str, bool); N] {}
impl<'n, M: Model, const N: usize> IntoOrderBy<'n, M> for &[(&'n str, bool); N] {
    fn into_order_keys(self) -> Vec<OrderKey<'n>> {
        IntoOrderBy::<M>::into_order_keys(self.as_slice())
    }
}
/// The borrowed forms `&[(&str, bool)]` took by deref.
macro_rules! order_by_deref {
    ($($ty:ty),+ $(,)?) => {$(
        impl<'n> seal::Order for &$ty {}
        impl<'n, M: Model> IntoOrderBy<'n, M> for &$ty {
            fn into_order_keys(self) -> Vec<OrderKey<'n>> {
                IntoOrderBy::<M>::into_order_keys(&**self)
            }
        }
    )+};
}

order_by_deref!(
    Vec<(&'n str, bool)>,
    &[(&'n str, bool)],
    Box<[(&'n str, bool)]>,
    Cow<'_, [(&'n str, bool)]>,
);

/// `IntoOrderBy` for a typed key alone, in an array and in a `Vec`.
macro_rules! typed_order_by {
    ($($ty:ident => |$o:ident| $key:expr),+ $(,)?) => {$(
        impl<M: Model> seal::Order for $ty<M> {}
        impl<'n, M: Model> IntoOrderBy<'n, M> for $ty<M> {
            fn into_order_keys(self) -> Vec<OrderKey<'n>> {
                let $o = self;
                vec![$key]
            }
        }
        impl<M: Model, const N: usize> seal::Order for [$ty<M>; N] {}
        impl<'n, M: Model, const N: usize> IntoOrderBy<'n, M> for [$ty<M>; N] {
            fn into_order_keys(self) -> Vec<OrderKey<'n>> {
                self.into_iter().map(|$o| $key).collect()
            }
        }
        impl<M: Model> seal::Order for Vec<$ty<M>> {}
        impl<'n, M: Model> IntoOrderBy<'n, M> for Vec<$ty<M>> {
            fn into_order_keys(self) -> Vec<OrderKey<'n>> {
                self.into_iter().map(|$o| $key).collect()
            }
        }
    )+};
}

typed_order_by! {
    TypedOrder => |o| o.key(NullsOrder::Default),
    TypedNullsOrder => |o| o.order.key(o.nulls),
}

/// What a window's `order_by` takes: `&[("field", desc)]` or a
/// [`TypedOrder`] of any model, alone or in an array. `OVER (…)` has no
/// NULL placement, so a [`TypedNullsOrder`] does not compile:
///
/// ```no_run
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_wo_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub score: Option<i64> }
/// # fn demo() {
/// use rustango::core::{window::row_number, Column as _};
/// let rn = row_number().order_by(Post::score.desc());
/// # }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0277
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_wo_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub score: Option<i64> }
/// # fn demo() {
/// use rustango::core::{window::row_number, Column as _};
/// let rn = row_number().order_by(Post::score.desc().nulls_last());
/// # }
/// # fn main() {}
/// ```
pub trait IntoWindowOrder: seal::WindowOrder {
    /// The keys are SQL columns already: `compile()` must not read them
    /// as field names again.
    #[doc(hidden)]
    const TYPED: bool = false;
    #[doc(hidden)]
    fn into_window_order(self) -> Vec<OrderClause>;
}

impl seal::WindowOrder for &[(&'static str, bool)] {}
impl IntoWindowOrder for &[(&'static str, bool)] {
    fn into_window_order(self) -> Vec<OrderClause> {
        self.iter()
            .map(|&(column, desc)| OrderClause::new(column, desc))
            .collect()
    }
}
impl<const N: usize> seal::WindowOrder for &[(&'static str, bool); N] {}
impl<const N: usize> IntoWindowOrder for &[(&'static str, bool); N] {
    fn into_window_order(self) -> Vec<OrderClause> {
        self.as_slice().into_window_order()
    }
}
impl seal::WindowOrder for &Vec<(&'static str, bool)> {}
impl IntoWindowOrder for &Vec<(&'static str, bool)> {
    fn into_window_order(self) -> Vec<OrderClause> {
        self.as_slice().into_window_order()
    }
}
impl<M: Model> seal::WindowOrder for TypedOrder<M> {}
impl<M: Model> IntoWindowOrder for TypedOrder<M> {
    const TYPED: bool = true;
    fn into_window_order(self) -> Vec<OrderClause> {
        vec![OrderClause::new(self.column, self.desc)]
    }
}
impl<M: Model, const N: usize> seal::WindowOrder for [TypedOrder<M>; N] {}
impl<M: Model, const N: usize> IntoWindowOrder for [TypedOrder<M>; N] {
    const TYPED: bool = true;
    fn into_window_order(self) -> Vec<OrderClause> {
        self.into_iter()
            .map(|o| OrderClause::new(o.column, o.desc))
            .collect()
    }
}

/// An [`Expr`] over the columns of `M`, from [`Column::f`]. Arithmetic
/// with a column of another model does not compile:
///
/// ```no_run
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_mx_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub views: i64, pub likes: i64 }
/// # fn demo() {
/// use rustango::core::Column as _;
/// let bumped = Post::views.set_expr(Post::views.f() + Post::likes.f() * 2_i64);
/// # }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0277
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_mx_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub views: i64, pub likes: i64 }
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_mx_author")]
/// # pub struct Author { #[rustango(primary_key)] pub id: i64, pub likes: i64 }
/// # fn demo() {
/// use rustango::core::Column as _;
/// let bumped = Post::views.set_expr(Post::views.f() + Author::likes.f() * 2_i64);
/// # }
/// # fn main() {}
/// ```
///
/// It converts into a plain `Expr` (`.into()`), for the builders in
/// [`funcs`](crate::core::funcs) and [`case`](mod@crate::core::case); the
/// model check stops there.
#[must_use]
pub struct ModelExpr<M: Model> {
    inner: Expr,
    _model: PhantomData<fn() -> M>,
}

impl<M: Model> ModelExpr<M> {
    fn new(inner: Expr) -> Self {
        Self {
            inner,
            _model: PhantomData,
        }
    }

    /// The untyped expression.
    pub fn into_expr(self) -> Expr {
        self.inner
    }
}

impl<M: Model> Clone for ModelExpr<M> {
    fn clone(&self) -> Self {
        Self::new(self.inner.clone())
    }
}

impl<M: Model> fmt::Debug for ModelExpr<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl<M: Model> From<ModelExpr<M>> for Expr {
    fn from(e: ModelExpr<M>) -> Self {
        e.inner
    }
}

/// A right-hand side for the expression slots of a queryset or column of
/// `M` (`eq_expr`, `set_expr`, `order_by_expr`): a column of `M` or a
/// [`ModelExpr<M>`], or a model-free value: an `Expr`, an
/// [`F`](crate::core::F), a literal, a `case()` or window builder.
///
/// ```no_run
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_ime_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub views: i64, pub likes: i64 }
/// # fn demo() {
/// use rustango::core::Column as _;
/// let qs = Post::objects().where_(Post::views.gt_expr(Post::likes));
/// # }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0277
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_ime_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub views: i64, pub likes: i64 }
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_ime_author")]
/// # pub struct Author { #[rustango(primary_key)] pub id: i64, pub likes: i64 }
/// # fn demo() {
/// use rustango::core::Column as _;
/// let qs = Post::objects().where_(Post::views.gt_expr(Author::likes));
/// # }
/// # fn main() {}
/// ```
pub trait IntoModelExpr<M: Model>: seal::ModelExpr {
    /// Lower to the untyped expression.
    fn into_model_expr(self) -> Expr;
}

impl<M: Model> seal::ModelExpr for ModelExpr<M> {}
impl<M: Model> IntoModelExpr<M> for ModelExpr<M> {
    fn into_model_expr(self) -> Expr {
        self.inner
    }
}

impl<C: Column> seal::ModelExpr for C {}
impl<C: Column> IntoModelExpr<C::Model> for C {
    fn into_model_expr(self) -> Expr {
        Expr::Column(C::COLUMN)
    }
}

/// The model-free expression sources: every `From<_> for Expr` that is
/// not a typed column. The primitives get theirs in `expr.rs`, `Point`
/// in `sql/geometry.rs`.
macro_rules! model_free_expr {
    ($($ty:ty),+ $(,)?) => {$(
        impl seal::ModelExpr for $ty {}
        impl<M: Model> IntoModelExpr<M> for $ty {
            fn into_model_expr(self) -> Expr {
                self.into()
            }
        }
    )+};
}

model_free_expr! {
    Expr,
    super::F,
    SqlValue,
    CaseBuilder,
    super::window::WindowBuilder,
    Bucket,
}

/// `ModelExpr<M> <op> rhs`, where `rhs` is any [`IntoModelExpr<M>`].
macro_rules! model_expr_binop {
    ($($Trait:ident :: $method:ident => $op:ident),+ $(,)?) => {$(
        impl<M: Model, R: IntoModelExpr<M>> std::ops::$Trait<R> for ModelExpr<M> {
            type Output = ModelExpr<M>;
            fn $method(self, rhs: R) -> ModelExpr<M> {
                ModelExpr::new(self.inner.binop(super::BinOp::$op, rhs.into_model_expr()))
            }
        }
    )+};
}

model_expr_binop! {
    Add::add => Add,
    Sub::sub => Sub,
    Mul::mul => Mul,
    Div::div => Div,
    Rem::rem => Mod,
    BitAnd::bitand => BitAnd,
    BitOr::bitor => BitOr,
    BitXor::bitxor => BitXor,
    Shl::shl => BitShl,
    Shr::shr => BitShr,
}

/// A column for the untyped aggregate and window builders (`sum`,
/// `lag`, `partition_by`, …): a SQL column name, or a typed column of
/// any model, which gives its SQL column.
pub trait ColumnRef: seal::ColumnRef {
    /// A typed column: a window must not read it as a field name again.
    #[doc(hidden)]
    const TYPED: bool = false;
    #[doc(hidden)]
    fn column_ref(self) -> &'static str;
}

impl seal::ColumnRef for &'static str {}
impl ColumnRef for &'static str {
    fn column_ref(self) -> &'static str {
        self
    }
}
impl<C: Column> seal::ColumnRef for C {}
impl<C: Column> ColumnRef for C {
    const TYPED: bool = true;
    fn column_ref(self) -> &'static str {
        C::COLUMN
    }
}

/// What an aggregate builder (`sum`, `avg`, …) works over: a SQL column name,
/// a typed column, or an expression such as `Item::price.f() * Item::qty`.
pub trait AggArg: seal::AggArg {
    #[doc(hidden)]
    fn into_agg_arg(self) -> Expr;
}

impl seal::AggArg for &'static str {}
impl AggArg for &'static str {
    fn into_agg_arg(self) -> Expr {
        Expr::Column(self)
    }
}
impl<C: Column> seal::AggArg for C {}
impl<C: Column> AggArg for C {
    fn into_agg_arg(self) -> Expr {
        Expr::Column(C::COLUMN)
    }
}
impl<M: Model> seal::AggArg for ModelExpr<M> {}
impl<M: Model> AggArg for ModelExpr<M> {
    fn into_agg_arg(self) -> Expr {
        self.inner
    }
}

macro_rules! agg_arg_expr {
    ($($ty:ty),+ $(,)?) => {$(
        impl seal::AggArg for $ty {}
        impl AggArg for $ty {
            fn into_agg_arg(self) -> Expr {
                self.into()
            }
        }
    )+};
}

agg_arg_expr! {
    Expr,
    CaseBuilder,
    Bucket,
}

/// A field of `M`, for builders that know their model (`group_by`, the
/// queryset `sum` / `avg` / `min` / `max`): a name checked at
/// `compile()`, or a typed column of `M`.
pub trait ColumnOf<'a, M: Model>: seal::ColumnOf {
    #[doc(hidden)]
    fn field_name(self) -> &'a str;
}

/// The names `&str` took by deref.
macro_rules! column_of_name {
    ($($ty:ty),+ $(,)?) => {$(
        impl seal::ColumnOf for &$ty {}
        impl<'a, M: Model> ColumnOf<'a, M> for &'a $ty {
            fn field_name(self) -> &'a str {
                self
            }
        }
    )+};
}

column_of_name!(str, String, Box<str>, Cow<'_, str>);
impl<C: Column> seal::ColumnOf for C {}
impl<C: Column> ColumnOf<'_, C::Model> for C {
    fn field_name(self) -> &'static str {
        C::NAME
    }
}

/// A column value that points at another model: `ForeignKey<T, K, On>` or
/// `Option<ForeignKey<T, K, On>>`, with `T` as the target.
pub trait ForeignKeyValue: seal::ForeignKey {
    /// The model the key points at.
    type Target: Model;
}

impl<T: Model, K, On> seal::ForeignKey for ForeignKey<T, K, On> {}
impl<T: Model, K, On> ForeignKeyValue for ForeignKey<T, K, On> {
    type Target = T;
}
impl<V: ForeignKeyValue> seal::ForeignKey for Option<V> {}
impl<V: ForeignKeyValue> ForeignKeyValue for Option<V> {
    type Target = V::Target;
}

/// What [`QuerySet::select_related`] takes: a field path checked at
/// `compile()` (`"author"`, `"author__country"`), or a typed
/// `ForeignKey` column of `M`. Any other column does not compile:
///
/// ```no_run
/// # #[derive(rustango::Model, Clone)]
/// # #[rustango(table = "doc_sr_author")]
/// # pub struct Author { #[rustango(primary_key)] pub id: i64 }
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_sr_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub author: rustango::sql::ForeignKey<Author>, pub views: i64 }
/// # fn demo() {
/// let qs = Post::objects().select_related(Post::author);
/// # }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0277
/// # #[derive(rustango::Model, Clone)]
/// # #[rustango(table = "doc_sr_author")]
/// # pub struct Author { #[rustango(primary_key)] pub id: i64 }
/// # #[derive(rustango::Model)]
/// # #[rustango(table = "doc_sr_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64, pub author: rustango::sql::ForeignKey<Author>, pub views: i64 }
/// # fn demo() {
/// let qs = Post::objects().select_related(Post::views);
/// # }
/// # fn main() {}
/// ```
///
/// [`QuerySet::select_related`]: crate::query::QuerySet::select_related
pub trait RelatedField<M: Model>: seal::Related {
    #[doc(hidden)]
    fn related_name(self) -> String;
}

/// The string forms `select_related` took as `impl Into<String>`.
macro_rules! related_by_name {
    ($($ty:ty),+ $(,)?) => {$(
        impl seal::Related for $ty {}
        impl<M: Model> RelatedField<M> for $ty {
            fn related_name(self) -> String {
                self.into()
            }
        }
    )+};
}

related_by_name!(&str, String, &String, Box<str>, Cow<'_, str>);

impl<C: Column> seal::Related for C where C::Value: ForeignKeyValue {}
impl<C: Column> RelatedField<C::Model> for C
where
    C::Value: ForeignKeyValue,
{
    fn related_name(self) -> String {
        C::NAME.to_owned()
    }
}

/// The child's FK for [`fetch_with_prefetch`](crate::sql::fetch_with_prefetch):
/// its field name, or a typed `ForeignKey` column of `C` pointing at `P`.
/// An FK to another parent does not compile:
///
/// ```no_run
/// # #[derive(rustango::Model, Clone)]
/// # #[rustango(table = "doc_fko_author")]
/// # pub struct Author { #[rustango(primary_key)] pub id: i64 }
/// # #[derive(rustango::Model, Clone)]
/// # #[rustango(table = "doc_fko_blog")]
/// # pub struct Blog { #[rustango(primary_key)] pub id: i64 }
/// # #[derive(rustango::Model, Clone)]
/// # #[rustango(table = "doc_fko_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64,
/// #     pub author: rustango::sql::ForeignKey<Author>, pub blog: rustango::sql::ForeignKey<Blog> }
/// # async fn run(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
/// let rows = rustango::sql::fetch_with_prefetch(Author::objects(), Post::author, pool).await?;
/// # Ok(()) }
/// # fn main() {}
/// ```
///
/// ```compile_fail,E0277
/// # #[derive(rustango::Model, Clone)]
/// # #[rustango(table = "doc_fko_author")]
/// # pub struct Author { #[rustango(primary_key)] pub id: i64 }
/// # #[derive(rustango::Model, Clone)]
/// # #[rustango(table = "doc_fko_blog")]
/// # pub struct Blog { #[rustango(primary_key)] pub id: i64 }
/// # #[derive(rustango::Model, Clone)]
/// # #[rustango(table = "doc_fko_post")]
/// # pub struct Post { #[rustango(primary_key)] pub id: i64,
/// #     pub author: rustango::sql::ForeignKey<Author>, pub blog: rustango::sql::ForeignKey<Blog> }
/// # async fn run(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
/// let rows = rustango::sql::fetch_with_prefetch(Author::objects(), Post::blog, pool).await?;
/// # Ok(()) }
/// # fn main() {}
/// ```
pub trait ForeignKeyOf<C: Model, P: Model>: seal::ForeignKeyOf {
    #[doc(hidden)]
    fn fk_field(self) -> &'static str;
}

impl seal::ForeignKeyOf for &'static str {}
impl<C: Model, P: Model> ForeignKeyOf<C, P> for &'static str {
    fn fk_field(self) -> &'static str {
        self
    }
}
impl<K: Column> seal::ForeignKeyOf for K where K::Value: ForeignKeyValue {}
impl<K: Column> ForeignKeyOf<K::Model, <K::Value as ForeignKeyValue>::Target> for K
where
    K::Value: ForeignKeyValue,
{
    fn fk_field(self) -> &'static str {
        K::NAME
    }
}

// ============================================================ FK targets

/// The column a `ForeignKey<T, K, On>` points at, chosen by its `On` type:
/// [`Pk`] (the default) or a column type from `rustango::col!(T::field)`.
///
/// `#[derive(Model)]` writes every impl this needs; a key type `K` other
/// than the target column's is a compile error at the model (MySQL refuses
/// a FK between integer widths). Sealed: `get` and the joins must agree on
/// the column.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a column of `{T}` that a `{K}` key can point at",
    note = "the key type must be the target column's type, e.g. `i32` for an `Auto<i32>` key"
)]
pub trait FkTarget<T, K>: fk_sealed::Sealed + 'static {
    /// Rust field name of the target column.
    const FIELD: &'static str;
    /// SQL name of the target column.
    const COLUMN: &'static str;
    /// The key `value` holds in the target column; `None` while unsaved or NULL.
    #[doc(hidden)]
    fn key_of(value: &T) -> Option<K>;
}

mod fk_sealed {
    pub trait Sealed {}
    impl Sealed for super::Pk {}
    impl<C: super::__ColumnGet> Sealed for C {}
}

/// `On` for a foreign key to its target's primary key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(clippy::exhaustive_enums)] // Uninhabited type-level marker: no value to match.
pub enum Pk {}

impl<T: __PkKey, K> FkTarget<T, K> for Pk
where
    T::Col: FkTarget<T, K>,
{
    const FIELD: &'static str = <T::Col as FkTarget<T, K>>::FIELD;
    const COLUMN: &'static str = <T::Col as FkTarget<T, K>>::COLUMN;
    fn key_of(value: &T) -> Option<K> {
        <T::Col as FkTarget<T, K>>::key_of(value)
    }
}

impl<C: __ColumnGet> FkTarget<C::Model, <C::Value as __FieldKey>::Key> for C
where
    C::Value: __FieldKey,
{
    const FIELD: &'static str = C::NAME;
    const COLUMN: &'static str = C::COLUMN;
    fn key_of(value: &C::Model) -> Option<<C::Value as __FieldKey>::Key> {
        __FieldKey::__key(C::__get(value))
    }
}

/// The model's primary-key column. Written by `#[derive(Model)]`.
#[doc(hidden)]
pub trait __PkKey: Model {
    type Col: __ColumnGet<Model = Self>;
}

/// Reads a column's field off its model. Written by `#[derive(Model)]`.
#[doc(hidden)]
pub trait __ColumnGet: Column {
    fn __get(model: &Self::Model) -> &Self::Value;
}

/// `<Model as __FieldCol<{hash of field name}>>::Col` is that field's column
/// type; `rustango::col!` expands to it. Written by `#[derive(Model)]` for
/// key and `unique` fields only.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no unique or primary-key field with that name",
    note = "`col!(Model::field)` names a Rust field marked `primary_key` or `unique`"
)]
pub trait __FieldCol<const H: u64> {
    type Col;
}

/// The key a field value holds, for the field types a FK can point at.
#[doc(hidden)]
pub trait __FieldKey {
    type Key;
    fn __key(&self) -> Option<Self::Key>;
}

macro_rules! field_key_scalar {
    ($($t:ty),* $(,)?) => {$(
        impl __FieldKey for $t {
            type Key = $t;
            fn __key(&self) -> Option<$t> {
                Some(self.clone())
            }
        }
    )*};
}
field_key_scalar!(
    i16,
    i32,
    i64,
    bool,
    f32,
    f64,
    String,
    uuid::Uuid,
    chrono::NaiveDate,
    chrono::NaiveTime,
    chrono::NaiveDateTime,
    chrono::DateTime<chrono::Utc>,
    rust_decimal::Decimal,
    Vec<u8>,
);

impl<V: __FieldKey> __FieldKey for Option<V> {
    type Key = V::Key;
    fn __key(&self) -> Option<V::Key> {
        self.as_ref().and_then(V::__key)
    }
}
