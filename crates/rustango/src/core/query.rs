//! Dialect-neutral query IR.
//!
//! The query crate compiles a typed `QuerySet<T>` into a
//! [`SelectQuery`]. The SQL crate then walks that IR and writes one
//! parameterized statement per dialect, so both crates use the types
//! in this module.

#![deny(clippy::exhaustive_structs)]

use std::borrow::Cow;

use super::expr::Expr;
use super::{validate::validate_value, ModelSchema, QueryError, SqlValue};

/// Comparison operator on a single column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Op {
    Eq,
    /// `=` on a timestamp column. On SQLite it also matches a stored text of
    /// another spelling or precision, to the millisecond; elsewhere it is `=`.
    SameInstant,
    /// `=` that tells text apart byte for byte, where the default collation
    /// ignores case or accents (MySQL); `=` for other values and backends.
    ExactEq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
    /// Right-hand side must be `SqlValue::List`.
    In,
    /// Right-hand side must be `SqlValue::List`. Emits `NOT IN (…)`.
    NotIn,
    /// Case-sensitive `LIKE`. Pattern characters live inside the bound value.
    Like,
    /// Case-sensitive `NOT LIKE`.
    NotLike,
    /// Case-insensitive `ILIKE` (Postgres).
    ILike,
    /// Case-insensitive `NOT ILIKE` (Postgres).
    NotILike,
    /// Case-sensitive `LIKE` over a value escaped by [`escape_like`].
    /// Emits `LIKE ? ESCAPE '!'`, so the escaping holds on every
    /// dialect: SQLite has **no** default LIKE escape, and `ESCAPE '\'`
    /// is not portable because MySQL reads `\` as a string escape.
    /// Used by the `contains` / `startswith` / `endswith` lookups,
    /// which wrap **user input** in wildcards. Plain [`Op::Like`] is
    /// for caller-owned patterns and is never escaped.
    LikeEscaped,
    /// Case-insensitive form of [`Op::LikeEscaped`]: the dialect's
    /// ILIKE shape plus `ESCAPE '!'`.
    ILikeEscaped,
    /// Range check. The bound value must be `SqlValue::List([lo, hi])`.
    /// Emits `col BETWEEN $lo AND $hi`.
    Between,
    /// Negated range check. Same value shape as [`Op::Between`]
    /// (`SqlValue::List([lo, hi])`). Emits `col NOT BETWEEN $lo AND
    /// $hi`.
    NotBetween,
    /// Compares against `NULL`. The bound value must be
    /// `SqlValue::Bool`: `true` means `IS NULL`, `false` means
    /// `IS NOT NULL`.
    IsNull,
    /// Null-safe inequality: `IS DISTINCT FROM`. Unlike `<>`, it
    /// treats `NULL` as a comparable value, so
    /// `NULL IS NOT DISTINCT FROM NULL` is `true`. Bind any
    /// `SqlValue`.
    IsDistinctFrom,
    /// Null-safe equality: `IS NOT DISTINCT FROM`. The inverse of
    /// [`IsDistinctFrom`](Op::IsDistinctFrom).
    IsNotDistinctFrom,
    /// JSONB `@>` — left operand contains the right operand. Bind a
    /// `SqlValue::Json` value.
    JsonContains,
    /// JSONB `<@` — left operand is contained by the right operand.
    JsonContainedBy,
    /// JSONB `?` — the text key exists as a top-level key. Bind a
    /// `SqlValue::String`.
    JsonHasKey,
    /// JSONB `?|` — any of the text keys exist. Bind a `SqlValue::List`
    /// of `SqlValue::String`.
    JsonHasAnyKey,
    /// JSONB `?&` — all of the text keys exist. Bind a `SqlValue::List`
    /// of `SqlValue::String`.
    JsonHasAllKeys,
    /// POSIX regex match, case-sensitive — the `__regex` lookup. Bind a
    /// `SqlValue::String` holding the pattern. PG `~`, MySQL `REGEXP`,
    /// SQLite `REGEXP`. On SQLite the connection must register a
    /// `regexp(pattern, value)` function; sqlx-sqlite does not add it.
    Regex,
    /// POSIX regex non-match. PG `!~`, MySQL `NOT REGEXP`, SQLite
    /// `NOT REGEXP` (same SQLite caveat as [`Op::Regex`]).
    NotRegex,
    /// Case-insensitive regex match — the `__iregex` lookup. PG `~*`.
    /// MySQL and SQLite have no such operator, so the writer wraps
    /// both sides in `LOWER(...)` for ASCII case folding.
    IRegex,
    /// Case-insensitive regex non-match. PG `!~*`. MySQL and SQLite
    /// use `LOWER(<col>) NOT REGEXP LOWER(<pattern>)`, for the same
    /// reason as [`Op::IRegex`].
    NotIRegex,
    /// pg_trgm similarity — the `__trigram_similar` lookup. Emits
    /// `<col> % <pattern>`; bind a `SqlValue::String`. Needs
    /// `CREATE EXTENSION pg_trgm` (default threshold `0.3`, change it
    /// with `SET pg_trgm.similarity_threshold`). **PG-only** — MySQL
    /// and SQLite reject it when the query compiles.
    TrigramSimilar,
    /// pg_trgm word similarity — the `__trigram_word_similar` lookup.
    /// Emits `<col> %> <pattern>`, which matches when any single
    /// **word** in the column is similar; the bare `%` needs the whole
    /// string to be similar. **PG-only**, same extension requirement.
    TrigramWordSimilar,
    /// Postgres full-text search — the `__search` lookup. Emits
    /// `to_tsvector(<col>) @@ plainto_tsquery(<pattern>)` with the
    /// database's default text-search config; bind a
    /// `SqlValue::String`. For a chosen language, weighted vectors or
    /// websearch syntax, build the query with [`crate::core::fts`].
    /// **PG-only** — MySQL `MATCH … AGAINST` and SQLite FTS5 `MATCH`
    /// mean something different, so both reject at compile time.
    Search,
    /// Postgres array containment — the `__array_contains` lookup.
    /// Emits `<col> @> <value>`: rows whose array holds
    /// every element of the value array. **PG-only** — MySQL and
    /// SQLite have no array type and reject with
    /// `OpNotSupportedInDialect`.
    ArrayContains,
    /// Inverse of [`Self::ArrayContains`]: `<col> <@ <value>`, rows
    /// whose array is held by the value array — the
    /// `__array_contained_by` lookup. **PG-only**.
    ArrayContainedBy,
    /// Postgres array overlap — `<col> && <value>`: the two arrays
    /// share at least one element — the `__array_overlap` lookup.
    /// **PG-only**.
    ArrayOverlap,
    /// Postgres range containment — `<col> @> <value>`, the
    /// `__range_contains` lookup. The right side is a
    /// single element or a range literal. Same SQL operator as
    /// [`Self::ArrayContains`], but a separate variant so the intent
    /// is clear and the bind path can pick the value shape
    /// (`SqlValue::RangeLiteral` for range-vs-range, a scalar for
    /// range-vs-element). **PG-only**.
    RangeContains,
    /// Inverse of [`Self::RangeContains`]: `<col> <@ <value>`.
    /// The `__range_contained_by` lookup. **PG-only**.
    RangeContainedBy,
    /// Range overlap — `<col> && <value>`, the
    /// `__range_overlap` lookup. **PG-only**.
    RangeOverlap,
    /// Range strictly left of — `<col> << <value>`: the whole range
    /// falls below the value range. **PG-only**.
    RangeStrictlyLeft,
    /// Range strictly right of — `<col> >> <value>`. **PG-only**.
    RangeStrictlyRight,
    /// Range adjacent — `<col> -|- <value>`: the ranges touch, with
    /// no overlap and no gap. **PG-only**.
    RangeAdjacent,
}

/// The LIKE escape character for [`Op::LikeEscaped`] /
/// [`Op::ILikeEscaped`]. `!` is the portable choice: `ESCAPE '\'`
/// breaks on MySQL, where `\` is the string escape, and SQLite has no
/// default escape at all.
pub const LIKE_ESCAPE_CHAR: char = '!';

/// The SQL suffix the escaped ops add after their `LIKE`. A unit test
/// pins it to [`LIKE_ESCAPE_CHAR`], so the two cannot drift apart.
pub const LIKE_ESCAPE_CLAUSE: &str = " ESCAPE '!'";

/// Escape LIKE metacharacters in **user input**, so `%` and `_` match
/// as plain characters — `__contains` means a literal substring,
/// not a pattern.
///
/// The result only means anything under [`LIKE_ESCAPE_CLAUSE`], so
/// bind it to an [`Op::LikeEscaped`] / [`Op::ILikeEscaped`] predicate.
/// Wildcards the *caller* adds around the escaped value (the `%…%` of
/// a contains) stay unescaped and keep their meaning.
#[must_use]
pub fn escape_like(input: &str) -> String {
    let e = LIKE_ESCAPE_CHAR;
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        // Escape the escape character itself and the two LIKE
        // metacharacters.
        if ch == e || ch == '%' || ch == '_' {
            out.push(e);
        }
        out.push(ch);
    }
    out
}

/// One predicate in a `WHERE` clause: `column <op> value`. Always
/// the leaf of a [`WhereExpr`] tree.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Filter {
    pub column: &'static str,
    pub op: Op,
    pub value: SqlValue,
}

impl Filter {
    /// A `column <op> value` predicate.
    #[must_use]
    pub fn new(column: &'static str, op: Op, value: impl Into<SqlValue>) -> Self {
        Self {
            column,
            op,
            value: value.into(),
        }
    }
}

/// `WHERE` predicate that compares two columns of the same row, such
/// as `WHERE updated_at > created_at`.
///
/// Emits `<column> <op> <rhs>`. The left side is the model column
/// being filtered; `rhs` is any [`Expr`], usually `Expr::Column` for a
/// plain column-vs-column compare or a `BinOp` tree for arithmetic.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ColumnFilter {
    /// Left-hand column (the field being filtered on, schema-resolved).
    pub column: &'static str,
    /// Comparison operator. Only the binary compares in [`Op`] make
    /// sense here (`Eq`, `Ne`, `Lt`, `Lte`, `Gt`, `Gte`); the rest
    /// (`In`, `Between`, `IsNull`, the JSON ops) are rejected when the
    /// query is emitted.
    pub op: Op,
    /// Right-hand side. Usually `Expr::Column(other)`, but any
    /// expression tree works.
    pub rhs: Expr,
}

impl ColumnFilter {
    /// `column <op> rhs`.
    #[must_use]
    pub fn new(column: &'static str, op: Op, rhs: impl Into<Expr>) -> Self {
        Self {
            column,
            op,
            rhs: rhs.into(),
        }
    }
}

/// Boolean expression in a `WHERE` clause — leaf [`Filter`]s composed
/// with `AND` / `OR` to arbitrary depth.
///
/// ```ignore
/// // a AND (b OR c)
/// WhereExpr::And(vec![
///     WhereExpr::Predicate(a),
///     WhereExpr::Or(vec![WhereExpr::Predicate(b), WhereExpr::Predicate(c)]),
/// ])
/// ```
///
/// An empty `And` or `Or` is allowed and means `TRUE` and `FALSE`.
/// `And(vec![])` is the internal "no filters" shape and the writer
/// emits no `WHERE` for it. `Or(vec![])` would quietly match nothing,
/// so the writer rejects it.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum WhereExpr {
    /// Leaf — a single column predicate.
    Predicate(Filter),
    /// Leaf — a column-vs-expression predicate (F() comparisons).
    ColumnCompare(ColumnFilter),
    /// All children must match. Empty list = vacuously true (no
    /// `WHERE` emitted by the writer).
    And(Vec<WhereExpr>),
    /// Any child must match. Empty list = vacuously false (rejected
    /// by the writer).
    Or(Vec<WhereExpr>),
    /// Logical negation. Emits `NOT (child)`.
    Not(Box<WhereExpr>),
    /// Logical XOR. True when an odd number of
    /// children are true; a NULL child counts as false. Only MySQL has
    /// a native XOR, so the writer folds the children into a
    /// CASE-WHEN-1/0 sum tested with `% 2 = 1`, each evaluated once. No
    /// children matches nothing and is rejected, like `Or(vec![])`; one
    /// child means the child itself.
    Xor(Vec<WhereExpr>),
    /// `EXISTS (<subquery>)` — true when the inner `SelectQuery`
    /// returns at least one row. Boxed because `SelectQuery` carries
    /// its own `WhereExpr`, which would make the enum unbounded.
    Exists(Box<SelectQuery>),
    /// `NOT EXISTS (<subquery>)` — the negation of [`Self::Exists`].
    NotExists(Box<SelectQuery>),
    /// `<col> IN (<subquery>)` / `<col> NOT IN (<subquery>)`. Like
    /// `Op::In` / `Op::NotIn` over a literal list, but the right side
    /// is a `SELECT`, correlated or not.
    InSubquery {
        column: &'static str,
        negated: bool,
        subquery: Box<SelectQuery>,
    },
    /// `<lhs> <op> <rhs>` with any [`Expr`] on both sides. Used in
    /// JOIN `ON` predicates, where a side usually needs a table alias
    /// ([`Expr::AliasedColumn`]). Outside a JOIN, use the narrower
    /// [`ColumnFilter`].
    ///
    /// Only the binary compares (`Eq`, `Ne`, `Lt`, `Lte`, `Gt`,
    /// `Gte`) make sense here; the writer rejects the rest, as it does
    /// for `ColumnFilter`.
    ExprCompare { lhs: Expr, op: Op, rhs: Expr },
    /// `[NOT ]EXISTS (SELECT 1 FROM <table> WHERE <correlation>)` over
    /// a **raw table** — the M2M / GFK arm of the relation-existence
    /// family. It holds no [`SelectQuery`], unlike [`Self::Exists`],
    /// because an M2M junction table has no model and the GFK case
    /// only needs a literal `SELECT 1`. [`RelCorrelation`] carries the
    /// link back to the outer row and, for a GFK, the content-type
    /// check.
    RelExists {
        table: &'static str,
        correlation: RelCorrelation,
        negated: bool,
    },
}

/// Aggregate function for a correlated raw-table relation aggregate
/// ([`Expr::RelAggregate`]). Separate from [`AggregateExpr`]: the
/// raw-table path (M2M / GFK) has no `ModelSchema` and supports only
/// `COUNT(*)` / `SUM` / `AVG` / `MAX` / `MIN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RelAggKind {
    Count,
    Sum,
    Avg,
    Max,
    Min,
}

/// Content-type check for a generic FK. AND-ed into a
/// [`RelCorrelation::Fk`] so a polymorphic child table keeps only the
/// rows that point at *this* parent model. Emits `<ct_column> =
/// (SELECT <ct_pk> FROM <ct_table> WHERE <ct_app_col> = '<app_label>'
/// AND <ct_name_col> = '<model_name>')`: the parent's content-type id
/// is resolved in SQL by its natural key, so no async lookup is needed
/// while the query is built.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CtFilter {
    pub ct_column: &'static str,
    pub ct_table: &'static str,
    pub ct_pk: &'static str,
    pub ct_app_col: &'static str,
    pub ct_name_col: &'static str,
    pub app_label: &'static str,
    pub model_name: String,
}

/// How a raw-table relation subquery ([`WhereExpr::RelExists`] /
/// [`Expr::RelAggregate`]) correlates back to the enclosing row.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RelCorrelation {
    /// `<table>.<fk_column> = <outer>.<outer_column>`, plus an
    /// optional GFK content-type check. Covers an M2M junction
    /// (`fk_column` is the junction's source column) and a generic
    /// child (`fk_column` is the `object_pk` column, with `ct` set).
    Fk {
        fk_column: &'static str,
        outer_column: &'static str,
        ct: Option<CtFilter>,
    },
    /// `<table>.<target_pk> IN (SELECT <dst_col> FROM <through> WHERE
    /// <src_col> = <outer>.<outer_column>)` — an M2M aggregate over a
    /// column on the *target* table, reached through the junction.
    Membership {
        target_pk: &'static str,
        through: &'static str,
        dst_col: &'static str,
        src_col: &'static str,
        outer_column: &'static str,
    },
}

impl WhereExpr {
    /// `true` when this expression carries no predicates (i.e. an
    /// empty `And`). Used by the writer to skip emitting `WHERE`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::And(items) if items.is_empty())
    }

    /// Build an AND of leaf filters — the common "list of predicates
    /// joined with AND" case.
    #[must_use]
    pub fn and_predicates(filters: Vec<Filter>) -> Self {
        Self::And(filters.into_iter().map(Self::Predicate).collect())
    }

    /// Add a predicate with AND. An existing `And(_)` takes the child
    /// in place; anything else is wrapped in a new `And` next to it.
    pub fn push_and(&mut self, child: Self) {
        match self {
            Self::And(items) => items.push(child),
            _ => {
                let prev = std::mem::replace(self, Self::And(Vec::new()));
                if let Self::And(items) = self {
                    items.push(prev);
                    items.push(child);
                }
            }
        }
    }

    /// The predicate list when this is a single `Predicate` or a flat
    /// AND of predicates; `None` for any tree with `Or` or a nested
    /// `And`. Lets a caller inspect an AND-only WHERE without walking
    /// the whole tree.
    #[must_use]
    pub fn as_flat_and(&self) -> Option<Vec<&Filter>> {
        match self {
            Self::Predicate(f) => Some(vec![f]),
            Self::And(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Self::Predicate(f) => out.push(f),
                        _ => return None,
                    }
                }
                Some(out)
            }
            // None of these hold a plain `Filter`: the compare
            // variants carry an `Expr` right side, and the subquery
            // shapes carry a whole query, so the flat-AND view cannot
            // hand any of them back as a `&Filter`.
            Self::ColumnCompare(_)
            | Self::Or(_)
            | Self::Xor(_)
            | Self::Not(_)
            | Self::Exists(_)
            | Self::NotExists(_)
            | Self::InSubquery { .. }
            | Self::ExprCompare { .. }
            | Self::RelExists { .. } => None,
        }
    }

    /// Walk the tree and check every leaf predicate against `model`.
    ///
    /// # Errors
    /// Returns [`QueryError::UnknownField`] when a predicate names a
    /// column the model does not have, at any depth, and
    /// [`QueryError::TypeMismatch`] when its value has another type.
    pub fn validate(&self, model: &'static ModelSchema) -> Result<(), QueryError> {
        match self {
            Self::Predicate(f) => {
                let Some(field) = model.field_by_column(f.column) else {
                    return Err(QueryError::UnknownField {
                        model: model.name,
                        field: f.column.to_owned(),
                    });
                };
                // A raw LIKE casts a non-text column, as `Q::like("n", "%4%")`.
                let like = matches!(
                    f.op,
                    Op::Like
                        | Op::NotLike
                        | Op::LikeEscaped
                        | Op::ILike
                        | Op::NotILike
                        | Op::ILikeEscaped
                );
                if like && matches!(f.value, SqlValue::String(_)) {
                    return Ok(());
                }
                check_value_type(model, field, f.op, &f.value)
            }
            Self::ColumnCompare(cf) => {
                if model.field_by_column(cf.column).is_none() {
                    return Err(QueryError::UnknownField {
                        model: model.name,
                        field: cf.column.to_owned(),
                    });
                }
                // Check every column named inside the rhs Expr tree.
                validate_expr_columns(model, &cf.rhs)?;
                Ok(())
            }
            Self::And(items) | Self::Or(items) | Self::Xor(items) => {
                for child in items {
                    child.validate(model)?;
                }
                Ok(())
            }
            Self::Not(child) => child.validate(model),
            // A subquery predicate checks its inner SELECT against
            // that SELECT's own model, when the inner queryset is
            // compiled. The outer model only owns the left column of
            // `InSubquery`.
            Self::Exists(_) | Self::NotExists(_) => Ok(()),
            // Raw-table relation existence (M2M / GFK): the table and
            // correlation columns live on a junction or polymorphic
            // child, not on `model`, and the framework builds them
            // from trusted relation metadata.
            Self::RelExists { .. } => Ok(()),
            Self::InSubquery { column, .. } => {
                if model.field_by_column(column).is_none() {
                    return Err(QueryError::UnknownField {
                        model: model.name,
                        field: (*column).to_owned(),
                    });
                }
                Ok(())
            }
            // ExprCompare is used in JOIN ON predicates, where both
            // sides usually carry their own alias. `model` is the
            // wrong schema for the alias side, and that schema is not
            // reachable here, so a bad column shows up at runtime.
            Self::ExprCompare { .. } => Ok(()),
        }
    }
}

/// A predicate value must have its field's type. `IsNull` carries a flag,
/// `In` a list, `JsonHasKey` a text key, and a text pattern on a JSON
/// column matches its text, so those skip the check.
///
/// # Errors
/// [`QueryError::TypeMismatch`] when the value has another type.
pub(crate) fn check_value_type(
    model: &'static ModelSchema,
    field: &super::FieldSchema,
    op: Op,
    value: &SqlValue,
) -> Result<(), QueryError> {
    let json_text = field.ty == super::FieldType::Json
        && matches!(value, SqlValue::String(_))
        && matches!(
            op,
            Op::Like | Op::NotLike | Op::LikeEscaped | Op::ILike | Op::NotILike | Op::ILikeEscaped
        );
    if json_text || matches!(op, Op::IsNull | Op::In | Op::JsonHasKey) {
        return Ok(());
    }
    match value.field_type() {
        Some(actual) if actual != field.ty => Err(QueryError::TypeMismatch {
            model: model.name,
            field: field.name.to_owned(),
            expected: field.ty,
            actual,
        }),
        _ => Ok(()),
    }
}

/// Walk an [`Expr`] and confirm every `Column` it names resolves on
/// `model`. Literals and arithmetic pass straight through.
fn validate_expr_columns(model: &'static ModelSchema, expr: &Expr) -> Result<(), QueryError> {
    match expr {
        Expr::Literal(_) => Ok(()),
        Expr::Column(name) => {
            if model.field_by_column(name).is_none() {
                Err(QueryError::UnknownField {
                    model: model.name,
                    field: (*name).to_owned(),
                })
            } else {
                Ok(())
            }
        }
        Expr::BinOp { left, right, .. } => {
            validate_expr_columns(model, left)?;
            validate_expr_columns(model, right)
        }
        Expr::Function { args, .. } => {
            for a in args {
                validate_expr_columns(model, a)?;
            }
            Ok(())
        }
        Expr::Cast { expr: inner, .. } => validate_expr_columns(model, inner),
        Expr::Case { branches, default } => {
            for b in branches {
                b.condition.validate(model)?;
                validate_expr_columns(model, &b.then)?;
            }
            if let Some(d) = default {
                validate_expr_columns(model, d)?;
            }
            Ok(())
        }
        // None of these resolve against `model`. A `Subquery` or
        // `AggregateSubquery` is checked against its own model when
        // that query is compiled. An `OuterRef` names a column on the
        // outer model, checked when the outer query embeds this one.
        // `AliasedColumn` carries its own table alias, and
        // `RelAggregate` reads a raw relation table (M2M junction or
        // GFK child) built from trusted relation metadata.
        Expr::Subquery(_)
        | Expr::AggregateSubquery(_)
        | Expr::OuterRef(_)
        | Expr::RelAggregate { .. }
        | Expr::AliasedColumn { .. } => Ok(()),
        // A window's args, partition_by and order_by all name columns
        // on this model, so check them.
        Expr::Window(w) => {
            for col in &w.partition_by {
                if model.field_by_column(col).is_none() {
                    return Err(QueryError::UnknownField {
                        model: model.name,
                        field: (*col).to_owned(),
                    });
                }
            }
            for o in &w.order_by {
                if model.field_by_column(o.column).is_none() {
                    return Err(QueryError::UnknownField {
                        model: model.name,
                        field: o.column.to_owned(),
                    });
                }
            }
            for arg in &w.args {
                validate_expr_columns(model, arg)?;
            }
            Ok(())
        }
        // The writer refuses an aggregate where this walker runs;
        // `AggregateBuilder::compile()` checks those of a grouped query.
        Expr::Aggregate(_) => Ok(()),
        // Only `source` names a model column; the path steps are JSON
        // keys and indices.
        Expr::JsonPath { source, .. } => validate_expr_columns(model, source),
    }
}

impl Default for WhereExpr {
    fn default() -> Self {
        Self::And(Vec::new())
    }
}

impl From<Filter> for WhereExpr {
    fn from(f: Filter) -> Self {
        Self::Predicate(f)
    }
}

/// Compiled `SELECT` over one model, with an optional `WHERE` given
/// as a [`WhereExpr`] tree.
///
/// `limit` and `offset` are `None` by default and emit no clause.
/// `search`, when set, adds a parenthesized `(col ILIKE $N OR …)`
/// group AND-ed to `where_clause`. `joins` adds JOIN clauses and
/// pulls extra columns into the projection under aliased names.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SelectQuery {
    pub model: &'static ModelSchema,
    pub where_clause: WhereExpr,
    pub search: Option<SearchClause>,
    pub joins: Vec<Join>,
    /// Derived-table joins — `JOIN [LATERAL] (<subquery>) AS alias ON
    /// …` (Eloquent `joinSub` / `joinLateral`). Emitted in the `FROM`
    /// clause after the model [`Self::joins`]. Empty by default.
    pub subquery_joins: Vec<SubqueryJoin>,
    /// `ORDER BY` items, in the order they appear in SQL. Emitted
    /// after WHERE / JOIN / GROUP BY and before LIMIT / OFFSET.
    /// Empty = no `ORDER BY`.
    pub order_by: Vec<OrderItem>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    /// Row lock appended after LIMIT/OFFSET.
    /// `None` emits no lock clause. Run it inside a transaction on PG
    /// and MySQL; SQLite has no row-level lock syntax, so the writer
    /// does nothing there.
    pub lock_mode: Option<LockMode>,
    /// Set-algebra branches combined with this query, via
    /// `.union()` / `.intersection()` /
    /// `.difference()`. Empty emits a plain `SELECT …`.
    /// Non-empty wraps every branch in parens and joins them with the
    /// matching keyword:
    ///
    /// ```text
    /// (SELECT … this query …)
    /// UNION [ALL] | INTERSECT | EXCEPT
    /// (SELECT … branch_1 …)
    /// …
    /// ORDER BY …      ← outer order_by applies to the whole compound
    /// LIMIT N         ← outer limit/offset apply to the combined result
    /// ```
    ///
    /// Each branch keeps its own WHERE / ORDER BY / LIMIT inside the
    /// parens. The outer `order_by` / `limit` / `offset` /
    /// `lock_mode` apply to the merged result.
    pub compound: Vec<CompoundBranch>,
    /// Column list for a pure projection, from `.values_dict()` /
    /// `.values_list()`. `None` emits every scalar field on the
    /// model; `Some(cols)` emits exactly `cols`, in that order. Joins
    /// still add their `project` columns. Checked when the query is
    /// built, so every column resolves on the model schema. A dotted
    /// `alias.col` reads a joined column, labelled `alias__col`.
    pub projection: Option<Vec<&'static str>>,
    /// DISTINCT mode. `None` emits no DISTINCT clause.
    /// `Some(DistinctMode::All)` emits `SELECT DISTINCT ...`.
    /// `Some(DistinctMode::On(cols))` emits PG `SELECT DISTINCT ON
    /// (cols) ...`; on MySQL and SQLite the writer wraps the query in
    /// a `ROW_NUMBER() OVER (PARTITION BY cols ORDER BY <order_by>)
    /// AS __rn` subquery with an outer `WHERE __rn = 1`, which keeps
    /// the "first row per group" meaning.
    pub distinct: Option<DistinctMode>,
    /// `ORDER BY` for the COMBINED result of a set operation: the
    /// clauses chained AFTER the first `.union()` / `.intersection()`
    /// / `.difference()` call. Empty when there is no compound, or
    /// when the ordering was set BEFORE the first set-op call — that
    /// one belongs to the head branch and lives in
    /// [`Self::order_by`], which the writer wraps. Emitted after the
    /// last branch.
    pub compound_order_by: Vec<OrderItem>,
    /// `LIMIT` on the merged result, chained after the first set-op
    /// call. See [`Self::compound_order_by`].
    pub compound_limit: Option<i64>,
    /// `OFFSET` on the merged result, chained after the first set-op
    /// call. See [`Self::compound_order_by`].
    pub compound_offset: Option<i64>,
    /// Aliases of the [`Self::joins`] a typed fetch decodes into the
    /// model's `ForeignKey`s: the `select_related` ones. Other joins
    /// only filter, order or project into value rows (#2412).
    pub select_related: Vec<&'static str>,
    /// Stop the whole statement after this long, on MySQL and MariaDB. SQLite
    /// has no such limit; on Postgres the caller's transaction sets
    /// `statement_timeout`.
    pub(crate) run_time_limit: Option<std::time::Duration>,
    /// Values selected after the columns, read by position; aggregates too.
    /// With an empty [`Self::projection`] these are the whole select list, and
    /// with neither each row is a bare `1`.
    pub(crate) computed: Vec<Expr>,
    /// The index MySQL should read; the other backends plan without it. A
    /// name that is not there is only a warning.
    pub(crate) index_hint: Option<&'static str>,
}

impl SelectQuery {
    /// This query narrowed by the model's global scopes.
    #[must_use]
    pub fn with_global_scopes(mut self) -> Self {
        self.where_clause = self.model.with_global_scopes(self.where_clause);
        self
    }

    /// Construct an empty `SelectQuery` against `model`: no filters
    /// (`WhereExpr::And(vec![])`, vacuously true), empty lists, `None`
    /// options. Set the rest with the builders or by assigning a field:
    ///
    /// ```ignore
    /// use rustango::core::SelectQuery;
    ///
    /// let mut q = SelectQuery::new(MyModel::SCHEMA).where_clause(filter.into());
    /// q.limit = Some(10);
    /// ```
    #[must_use]
    pub fn new(model: &'static ModelSchema) -> Self {
        Self {
            model,
            // Vacuously true; the writer rejects `Or(vec![])` —
            // see the `WhereExpr` doc.
            where_clause: WhereExpr::And(Vec::new()),
            search: None,
            joins: Vec::new(),
            subquery_joins: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            lock_mode: None,
            compound: Vec::new(),
            projection: None,
            distinct: None,
            compound_order_by: Vec::new(),
            compound_limit: None,
            compound_offset: None,
            select_related: Vec::new(),
            run_time_limit: None,
            computed: Vec::new(),
            index_hint: None,
        }
    }

    /// Select exactly `values`, no column of their own accord.
    #[cfg(feature = "jobs-postgres")]
    #[must_use]
    pub(crate) fn computed(mut self, values: Vec<Expr>) -> Self {
        self.projection = Some(Vec::new());
        self.computed = values;
        self
    }

    /// A single-PK lookup — the most common shape in the framework.
    /// Use it when the WHERE is one `<pk_column> = <value>` and you
    /// want one row back. Sets `LIMIT 1`.
    #[must_use]
    pub fn by_pk(model: &'static ModelSchema, pk_column: &'static str, pk_value: SqlValue) -> Self {
        Self {
            where_clause: WhereExpr::Predicate(Filter {
                column: pk_column,
                op: Op::Eq,
                value: pk_value,
            }),
            limit: Some(1),
            ..Self::new(model)
        }
    }

    /// Multi-PK `IN (...)` lookup. Companion to [`Self::by_pk`] for bulk
    /// fetch, bulk delete by id, and FK display fetches.
    ///
    /// No `LIMIT` is set. Assign `q.limit = Some(50)` if you need one.
    #[must_use]
    pub fn by_pk_in(
        model: &'static ModelSchema,
        pk_column: &'static str,
        pk_values: Vec<SqlValue>,
    ) -> Self {
        Self {
            where_clause: WhereExpr::Predicate(Filter {
                column: pk_column,
                op: Op::In,
                value: SqlValue::List(pk_values),
            }),
            ..Self::new(model)
        }
    }

    /// Replace the `WHERE` tree.
    #[must_use]
    pub fn where_clause(mut self, where_clause: WhereExpr) -> Self {
        self.where_clause = where_clause;
        self
    }

    /// Project exactly `columns` instead of every scalar field.
    #[must_use]
    pub fn projection(mut self, columns: Vec<&'static str>) -> Self {
        self.projection = Some(columns);
        self
    }
}

/// Distinct mode — all columns, or a named subset.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DistinctMode {
    /// `SELECT DISTINCT ...` — the same on every dialect.
    All,
    /// `SELECT DISTINCT ON (cols) ...` on PG, with a portable
    /// `ROW_NUMBER()` fallback on MySQL / SQLite. Empty `cols` is
    /// rejected when the query compiles; use `All` instead.
    On(Vec<&'static str>),
}

/// One branch of a set-algebra compound query.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CompoundBranch {
    /// `UNION` / `UNION ALL` / `INTERSECT` / `EXCEPT`.
    pub op: SetOp,
    /// The branch itself — a complete `SelectQuery` whose projection
    /// must match the outer query's column shape (same model).
    pub query: Box<SelectQuery>,
}

impl CompoundBranch {
    /// `op (query)`.
    #[must_use]
    pub fn new(op: SetOp, query: SelectQuery) -> Self {
        Self {
            op,
            query: Box::new(query),
        }
    }
}

/// SQL set-algebra operator, behind `.union()` / `.intersection()` /
/// `.difference()`.
///
/// Dialect support:
/// - **Postgres**: all four ops.
/// - **SQLite**: all four ops.
/// - **MySQL 8.0+**: `UNION` / `UNION ALL` only. `INTERSECT` / `EXCEPT`
///   landed in MySQL 8.0.31; older versions return a syntax error
///   from the driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SetOp {
    /// `UNION` — combine + deduplicate.
    Union,
    /// `UNION ALL` — combine, keep duplicates. Cheaper than `UNION`
    /// because no DISTINCT pass.
    UnionAll,
    /// `INTERSECT` — rows present in every branch.
    Intersection,
    /// `EXCEPT` — rows in the first branch but not the others.
    Difference,
}

impl SetOp {
    /// SQL keyword for this operator.
    #[must_use]
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Union => "UNION",
            Self::UnionAll => "UNION ALL",
            Self::Intersection => "INTERSECT",
            Self::Difference => "EXCEPT",
        }
    }
}

/// Manual `PartialEq`: `CompoundBranch` nests `SelectQuery`, which
/// compares its `ModelSchema` by pointer.
impl PartialEq for CompoundBranch {
    fn eq(&self, other: &Self) -> bool {
        // No `..`: a new field does not compile until it is compared.
        let Self { op, query } = self;
        *op == other.op && *query == other.query
    }
}

/// `SELECT … FOR UPDATE` row-lock options — `skip_locked`, `nowait`,
/// `of` and `no_key`.
///
/// It is `#[non_exhaustive]`, so a new per-backend flag can be added
/// without breaking code that builds a `LockMode` directly. Build one
/// with [`LockMode::default`] plus field assignment, or chain the
/// [`crate::query::QuerySet`] methods (`.select_for_update()`,
/// `.skip_locked()`, `.nowait()`, `.no_key()`, `.of(…)`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LockMode {
    /// PG 9.3+: `FOR NO KEY UPDATE` instead of `FOR UPDATE`. A weaker
    /// lock that does not block writers which leave the row's PK and
    /// unique columns alone. MySQL has no equivalent, so the writer
    /// falls back to `FOR UPDATE`.
    pub no_key: bool,
    /// PG / MySQL 8+: `SKIP LOCKED`. Rows another transaction holds
    /// are dropped from the result instead of waited for — the usual
    /// "claim the next free row" pattern.
    pub skip_locked: bool,
    /// PG / MySQL 8+: `NOWAIT`. Fails at once if any row in the
    /// result is locked. The database cannot combine it with
    /// `skip_locked`, so if both are set the writer emits
    /// `SKIP LOCKED`, the more forgiving one.
    pub nowait: bool,
    /// PG 9.3+: `FOR UPDATE OF table1, table2, …`. Locks only the
    /// named tables when the query joins. Pass table names or
    /// aliases; an empty vec emits no `OF` clause. MySQL supports it
    /// since 8.0.1; MariaDB has none and locks every table the query reads;
    /// on SQLite it does nothing.
    pub of: Vec<&'static str>,
    /// PG / MySQL: a shared lock (`FOR SHARE` / `LOCK IN SHARE MODE`)
    /// instead of `FOR UPDATE`. In a repeatable-read transaction it reads
    /// the latest committed row, not the snapshot. `skip_locked` and `nowait`
    /// apply as for `FOR UPDATE`; `of` applies on PG only; `no_key` is ignored.
    pub share: bool,
    /// Do not log the `tracing::warn!` the writer emits when this
    /// `LockMode` reaches a SQLite query. SQLite has no row-level
    /// lock syntax, so the clause is dropped and the warning says so.
    /// Set it on test fixtures or single-writer apps where SQLite's
    /// global writer lock is enough.
    pub silent_on_sqlite: bool,
}

/// `PartialEq` for `SelectQuery`, so [`crate::core::Expr`] (which
/// boxes one for subqueries) can keep its derive. `ModelSchema` has no
/// `PartialEq`, so `model` is compared by pointer: two queries against
/// the same schema are equal, which is right because schemas are
/// singletons.
impl PartialEq for SelectQuery {
    fn eq(&self, other: &Self) -> bool {
        // No `..`: a new field does not compile until it is compared.
        let Self {
            model,
            where_clause,
            search,
            joins,
            subquery_joins,
            order_by,
            limit,
            offset,
            lock_mode,
            compound,
            projection,
            distinct,
            compound_order_by,
            compound_limit,
            compound_offset,
            select_related,
            run_time_limit,
            computed,
            index_hint,
        } = self;
        std::ptr::eq(*model, other.model)
            && *where_clause == other.where_clause
            && *search == other.search
            && *joins == other.joins
            && *subquery_joins == other.subquery_joins
            && *order_by == other.order_by
            && *limit == other.limit
            && *offset == other.offset
            && *lock_mode == other.lock_mode
            && *compound == other.compound
            && *projection == other.projection
            && *distinct == other.distinct
            && *compound_order_by == other.compound_order_by
            && *compound_limit == other.compound_limit
            && *compound_offset == other.compound_offset
            && *select_related == other.select_related
            && *run_time_limit == other.run_time_limit
            && *computed == other.computed
            && *index_hint == other.index_hint
    }
}

/// Same pointer comparison for `Join`, which also holds a
/// `&'static ModelSchema` (the join target).
impl PartialEq for Join {
    fn eq(&self, other: &Self) -> bool {
        // No `..`: a new field does not compile until it is compared.
        let Self {
            target,
            alias,
            kind,
            on,
            project,
        } = self;
        std::ptr::eq(*target, other.target)
            && *alias == other.alias
            && *kind == other.kind
            && *on == other.on
            && *project == other.project
    }
}

/// One column plus a direction in an `ORDER BY` — the simple
/// "field name + ASC/DESC" form.
///
/// Prefer [`OrderItem`] in new code: it also takes an `Expr` and
/// controls `NULLS FIRST/LAST`. `OrderClause` stays as a short
/// constructor and converts with `Into<OrderItem>` in every
/// `SelectQuery` / `AggregateQuery` / window ORDER BY slot.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OrderClause {
    /// SQL column name on the main table. `QuerySet::order_by`
    /// already resolved it from the Rust field name, so the writer
    /// does not walk the schema again.
    pub column: &'static str,
    /// `true` for `DESC`, `false` for the default `ASC`.
    pub desc: bool,
}

impl OrderClause {
    /// Order by `column`, descending when `desc`.
    #[must_use]
    pub const fn new(column: &'static str, desc: bool) -> Self {
        Self { column, desc }
    }
}

/// Where NULLs sort next to real values.
///
/// The default differs per dialect: PG puts NULLs last on `ASC` and
/// first on `DESC`, while MySQL and SQLite treat NULL as smaller than
/// any value, so it comes first on `ASC` and last on `DESC`. `First` or
/// `Last` gives the same order on all three; MySQL has no `NULLS`
/// keywords, so the writer sorts on `<col> IS NULL` first there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::exhaustive_enums)] // SQL has only FIRST and LAST.
pub enum NullsOrder {
    /// Backend's native default — emits no `NULLS …` clause.
    #[default]
    Default,
    /// `NULLS FIRST` on PG / SQLite; `<col> IS NULL DESC, <col>` on
    /// MySQL.
    First,
    /// `NULLS LAST` on PG / SQLite; `<col> IS NULL ASC, <col>` on MySQL.
    Last,
}

/// One item of an `ORDER BY` list: a plain column with optional NULL
/// ordering, any [`Expr`] (`lower(col)`, `case(…)`, `F(a) + F(b)`, or
/// any builder result), or random order.
///
/// An [`OrderClause`] converts into the `Column` variant, so older
/// constructors keep working.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum OrderItem {
    /// `<col> [DESC] [NULLS FIRST|LAST]` — an [`OrderClause`] plus a
    /// [`NullsOrder`].
    Column {
        column: &'static str,
        desc: bool,
        nulls: NullsOrder,
    },
    /// `<expr> [DESC] [NULLS FIRST|LAST]`. The `expr` goes through
    /// the normal `Expr` writer, so function calls, `CASE` and
    /// arithmetic all work.
    Expr {
        expr: Expr,
        desc: bool,
        nulls: NullsOrder,
    },
    /// `ORDER BY RANDOM()` (PG / SQLite) or `ORDER BY RAND()`
    /// (MySQL). No direction and no NULLS
    /// clause: the random key is computed per row and is never NULL.
    ///
    /// **Performance**: this forces a full table scan and an
    /// in-memory sort, with no index to help. On a big table prefer a
    /// `WHERE pk >= rand_offset LIMIT N` pattern.
    Random,
}

impl From<OrderClause> for OrderItem {
    fn from(c: OrderClause) -> Self {
        Self::Column {
            column: c.column,
            desc: c.desc,
            nulls: NullsOrder::Default,
        }
    }
}

impl OrderItem {
    /// The common case: `<col> [DESC]` with default NULL ordering.
    #[must_use]
    pub fn column(column: &'static str, desc: bool) -> Self {
        Self::Column {
            column,
            desc,
            nulls: NullsOrder::Default,
        }
    }

    /// `<col> [DESC] [NULLS FIRST|LAST]`.
    #[must_use]
    pub fn column_with_nulls(column: &'static str, desc: bool, nulls: NullsOrder) -> Self {
        Self::Column {
            column,
            desc,
            nulls,
        }
    }

    /// `<expr> [DESC]` with default NULL ordering.
    #[must_use]
    pub fn expr(expr: Expr, desc: bool) -> Self {
        Self::Expr {
            expr,
            desc,
            nulls: NullsOrder::Default,
        }
    }

    /// `<expr> [DESC] [NULLS FIRST|LAST]`.
    #[must_use]
    pub fn expr_with_nulls(expr: Expr, desc: bool, nulls: NullsOrder) -> Self {
        Self::Expr { expr, desc, nulls }
    }

    /// A `Random` item — `ORDER BY RANDOM()` / `RAND()`.
    #[must_use]
    pub fn random() -> Self {
        Self::Random
    }

    /// The bare column name for a `Column` item; `None` for `Expr`
    /// and `Random`.
    #[must_use]
    pub fn column_name(&self) -> Option<&'static str> {
        match self {
            Self::Column { column, .. } => Some(column),
            Self::Expr { .. } | Self::Random => None,
        }
    }

    /// `true` if this item sorts descending. `Random` has no
    /// direction, so it returns `false`.
    #[must_use]
    pub fn is_desc(&self) -> bool {
        match self {
            Self::Column { desc, .. } | Self::Expr { desc, .. } => *desc,
            Self::Random => false,
        }
    }

    /// The `NullsOrder` of this item. `Random` returns `Default`: its
    /// key is per row and never NULL, so the clause does nothing.
    #[must_use]
    pub fn nulls_order(&self) -> NullsOrder {
        match self {
            Self::Column { nulls, .. } | Self::Expr { nulls, .. } => *nulls,
            Self::Random => NullsOrder::Default,
        }
    }
}

/// Which SQL `JOIN` keyword the writer emits.
///
/// `Left` is the default and matches FK-driven `select_related`,
/// which keeps every outer row even with no match on the target side.
/// `Inner` is the usual ad-hoc join and drops unmatched outer rows.
/// The IR accepts `Right` and `Full`, but not every dialect does: the
/// writer raises [`crate::sql::SqlError::JoinKindNotSupported`] for
/// `Right` on SQLite and `Full` on MySQL / SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum JoinKind {
    Inner,
    #[default]
    Left,
    Right,
    Full,
}

/// A JOIN against a target model, with a [`JoinKind`] and any
/// `WhereExpr` predicate (not only the FK shape
/// `main.fk = alias.target_pk`).
///
/// The writer emits `<kind> JOIN "<target.table>" AS "<alias>" ON
/// <on>` and adds each `project` column to the SELECT list as
/// `"<alias>"."<col>" AS "<alias>__<col>"`. Read joined values from
/// the row by that suffixed name.
///
/// When a `SelectQuery` has any join, the writer also qualifies the
/// main table's columns as `"<table>"."<col>"`, so nothing is
/// ambiguous. Inside `on`, point at another table with
/// [`Expr::AliasedColumn`].
///
/// [`Expr::AliasedColumn`]: crate::core::Expr::AliasedColumn
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Join {
    pub target: &'static ModelSchema,
    pub alias: &'static str,
    pub kind: JoinKind,
    pub on: WhereExpr,
    pub project: Vec<&'static str>,
}

impl Join {
    /// A `kind` join on `target AS alias ON on`, projecting no columns.
    #[must_use]
    pub const fn new(
        target: &'static ModelSchema,
        alias: &'static str,
        kind: JoinKind,
        on: WhereExpr,
    ) -> Self {
        Self {
            target,
            alias,
            kind,
            on,
            project: Vec::new(),
        }
    }

    /// `INNER JOIN target AS alias ON on`.
    #[must_use]
    pub const fn inner(target: &'static ModelSchema, alias: &'static str, on: WhereExpr) -> Self {
        Self::new(target, alias, JoinKind::Inner, on)
    }

    /// `LEFT JOIN target AS alias ON on`.
    #[must_use]
    pub const fn left(target: &'static ModelSchema, alias: &'static str, on: WhereExpr) -> Self {
        Self::new(target, alias, JoinKind::Left, on)
    }

    /// Add these target columns to the SELECT list as `<alias>__<col>`.
    #[must_use]
    pub fn with_project(mut self, project: Vec<&'static str>) -> Self {
        self.project = project;
        self
    }
}

/// What a derived-table join selects from: a plain typed `SELECT` or
/// an aggregate / window query.
///
/// Window functions compile to an [`AggregateQuery`], so
/// [`DerivedSource::Aggregate`] is how a windowed result becomes a
/// derived table. That is the way to filter on a window result — for
/// example, keep rows whose per-group `rank` is `<= N`, which a bare
/// `WHERE` cannot do.
///
/// The four derived-table join builders
/// ([`crate::query::QuerySet::join_sub`] and friends) take
/// `impl Into<DerivedSource>`, so both types work directly.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum DerivedSource {
    /// A plain typed `SELECT` derived table.
    Select(Box<SelectQuery>),
    /// An aggregate / window query as the derived table.
    Aggregate(Box<AggregateQuery>),
}

impl From<SelectQuery> for DerivedSource {
    fn from(q: SelectQuery) -> Self {
        DerivedSource::Select(Box::new(q))
    }
}

impl From<AggregateQuery> for DerivedSource {
    fn from(q: AggregateQuery) -> Self {
        DerivedSource::Aggregate(Box::new(q))
    }
}

/// A JOIN whose right side is a **derived table** (a subquery) rather
/// than a model table — Eloquent's `joinSub` / `leftJoinSub`, or, with
/// `lateral = true`, `joinLateral` / `leftJoinLateral`.
///
/// The writer emits `<kind> JOIN [LATERAL] (<subquery>) AS "<alias>"
/// ON <on>`. There is no model schema behind the derived table, so
/// `on` must qualify every one of its columns with
/// [`Expr::AliasedColumn`] (`"<alias>"."<col>"`).
///
/// Unlike [`Join`], this adds **no** columns to the SELECT
/// projection: it only filters or correlates, so a typed fetch still
/// decodes the base model. Use an explicit `.values()` projection to
/// read derived values.
///
/// `lateral` emits the `LATERAL` keyword, which lets the subquery read
/// columns from earlier `FROM` items, such as the outer table — the
/// "top-N rows per group" shape. **PG and MySQL ≥ 8.0.14 only**; the
/// writer raises [`crate::sql::SqlError::LateralJoinNotSupported`] on
/// SQLite.
///
/// [`Expr::AliasedColumn`]: crate::core::Expr::AliasedColumn
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SubqueryJoin {
    /// The derived table — a plain `SELECT` or an aggregate/window query.
    pub subquery: DerivedSource,
    /// Alias the derived table is exposed under (`AS "<alias>"`).
    pub alias: &'static str,
    /// `INNER` or `LEFT` — the only kinds that make sense for a
    /// derived table, and the only two the QuerySet builders make.
    pub kind: JoinKind,
    /// Join predicate. It names the derived table as
    /// `"<alias>"."<col>"` and the outer table by its own name, both
    /// through [`Expr::AliasedColumn`]. A `LATERAL` join usually
    /// correlates inside the subquery's own `WHERE`, so `on` stays
    /// empty (`WhereExpr::And(vec![])`) and the writer emits
    /// `ON true`.
    pub on: WhereExpr,
    /// Emit the `LATERAL` keyword (PG / MySQL only).
    pub lateral: bool,
}

impl SubqueryJoin {
    /// A non-lateral `kind` join on `(subquery) AS alias ON on`.
    #[must_use]
    pub const fn new(
        subquery: DerivedSource,
        alias: &'static str,
        kind: JoinKind,
        on: WhereExpr,
    ) -> Self {
        Self {
            subquery,
            alias,
            kind,
            on,
            lateral: false,
        }
    }
}

/// `(col1 ILIKE %q% OR col2 ILIKE %q% …)` — single-parameter case-insensitive
/// substring match across multiple columns. Used by the admin's `?q=…` box.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SearchClause {
    /// SQL columns to search across. Empty with a query = matches nothing.
    pub columns: Vec<&'static str>,
    /// User-supplied query text. The writer wraps it in `%…%` for `ILIKE`.
    pub query: String,
}

impl SearchClause {
    /// Match `query` against `columns`.
    #[must_use]
    pub fn new(columns: Vec<&'static str>, query: impl Into<String>) -> Self {
        Self {
            columns,
            query: query.into(),
        }
    }
}

/// What to do when an insert hits a unique constraint. Set it on
/// [`InsertQuery::on_conflict`] or [`BulkInsertQuery::on_conflict`];
/// the writer emits the right shape for each dialect.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ConflictClause {
    /// `ON CONFLICT DO NOTHING` — skip the duplicate rows.
    DoNothing,
    /// `ON CONFLICT (target) DO UPDATE SET col = EXCLUDED.col` for
    /// every column in `update_columns`. `target` names the columns
    /// whose unique constraint defines the conflict, usually the PK
    /// or a `#[rustango(unique)]` column.
    #[non_exhaustive]
    DoUpdate {
        target: Vec<&'static str>,
        update_columns: Vec<&'static str>,
    },
}

impl ConflictClause {
    /// `ON CONFLICT (target) DO UPDATE SET` each of `update_columns`.
    #[must_use]
    pub fn do_update(target: Vec<&'static str>, update_columns: Vec<&'static str>) -> Self {
        Self::DoUpdate {
            target,
            update_columns,
        }
    }
}

/// Compiled `INSERT` of a single row.
///
/// `columns` and `values` are positional: `values[i]` binds to
/// `columns[i]`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InsertQuery {
    pub model: &'static ModelSchema,
    pub columns: Vec<&'static str>,
    pub values: Vec<SqlValue>,
    /// Columns for the `RETURNING` clause. Empty = no clause and the
    /// executor calls `execute()`. Non-empty = it calls `fetch_one()`
    /// and the caller reads the row back. This is how an `Auto<T>` PK
    /// works: the column is left out of the insert so the sequence
    /// default fires, then the new value is read back into the model.
    pub returning: Vec<&'static str>,
    /// Optional `ON CONFLICT` clause. `None` = a plain INSERT that
    /// fails on a constraint violation.
    pub on_conflict: Option<ConflictClause>,
    /// Bound `Auto` columns whose value the writer just generated
    /// (a fresh `default_uuid_v7`), so they cannot clash.
    pub generated: Vec<&'static str>,
    /// How long the statement waits for the table; see
    /// [`Self::table_lock_wait`](fn@Self::table_lock_wait).
    pub table_lock_wait: Option<std::time::Duration>,
}

/// `INSERT INTO model (columns) <source>`: rows copied by one statement,
/// never through the app. Built by [`crate::query::QuerySet::insert_from`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InsertSelectQuery {
    pub model: &'static ModelSchema,
    pub columns: Vec<&'static str>,
    pub source: SelectQuery,
}

impl InsertQuery {
    /// A plain single-row `INSERT`: no `RETURNING`, no `ON CONFLICT`.
    #[must_use]
    pub fn new(
        model: &'static ModelSchema,
        columns: Vec<&'static str>,
        values: Vec<SqlValue>,
    ) -> Self {
        Self {
            model,
            columns,
            values,
            returning: Vec::new(),
            on_conflict: None,
            generated: Vec::new(),
            table_lock_wait: None,
        }
    }

    /// Wait at most `limit` while another session keeps the whole table busy,
    /// as an `ALTER TABLE` or `LOCK TABLES` does, then fail with a lock wait
    /// error ([`ExecError::is_transient`] says `true`). For this statement
    /// only: no session setting changes.
    ///
    /// * MySQL and MariaDB count whole seconds: `limit` is rounded up, at least 1.
    ///   MariaDB limits the wait for a locked row too; MySQL has no such limit
    ///   for one statement, so there a row waits `innodb_lock_wait_timeout`.
    /// * PostgreSQL has no limit for one statement, so running it there
    ///   is [`SqlError::FeatureNotSupportedInDialect`].
    /// * SQLite has no table locks: the pool's busy timeout bounds the wait
    ///   for the file, and this does nothing.
    ///
    /// ```
    /// # #[derive(rustango::Model)] #[rustango(table = "notes")] pub struct Note { #[rustango(primary_key)] id: i64 }
    /// # fn main() {
    /// use rustango::core::{InsertQuery, Model as _, SqlValue};
    /// use std::time::Duration;
    /// let insert = InsertQuery::new(Note::SCHEMA, vec!["id"], vec![SqlValue::I64(1)])
    ///     .table_lock_wait(Duration::from_secs(2));
    /// # assert_eq!(insert.table_lock_wait, Some(Duration::from_secs(2)));
    /// # }
    /// ```
    ///
    /// [`ExecError::is_transient`]: crate::sql::ExecError::is_transient
    /// [`SqlError::FeatureNotSupportedInDialect`]: crate::sql::SqlError::FeatureNotSupportedInDialect
    #[must_use]
    pub fn table_lock_wait(mut self, limit: std::time::Duration) -> Self {
        self.table_lock_wait = Some(limit);
        self
    }

    /// Mark `columns` as holding values the writer generated (the `generated` field).
    #[must_use]
    pub fn generated(mut self, columns: Vec<&'static str>) -> Self {
        self.generated = columns;
        self
    }

    /// Read `columns` back from the inserted row.
    #[must_use]
    pub fn returning(mut self, columns: Vec<&'static str>) -> Self {
        self.returning = columns;
        self
    }

    /// Set the `ON CONFLICT` clause.
    #[must_use]
    pub fn on_conflict(mut self, clause: ConflictClause) -> Self {
        self.on_conflict = Some(clause);
        self
    }

    /// Check each `(column, value)` pair against the field's declared
    /// bounds (`max_length`, `min`, `max`).
    ///
    /// # Errors
    /// Returns [`QueryError::MaxLengthExceeded`] or
    /// [`QueryError::OutOfRange`] for a bad value, or
    /// [`QueryError::UnknownField`] if a column is not a field on
    /// `model`.
    pub fn validate(&self) -> Result<(), QueryError> {
        validate_row(self.model, &self.columns, &self.values)
    }
}

/// The one field-limit check behind every INSERT row (#2153).
fn validate_row(
    model: &'static ModelSchema,
    columns: &[&'static str],
    values: &[SqlValue],
) -> Result<(), QueryError> {
    for (column, value) in columns.iter().zip(values) {
        let field = model
            .field_by_column(column)
            .ok_or_else(|| QueryError::UnknownField {
                model: model.name,
                field: (*column).to_owned(),
            })?;
        validate_value(model.name, field, value)?;
    }
    Ok(())
}

/// Compiled multi-row `INSERT` — one round trip for N rows.
///
/// `rows[i]` is positional against `columns`: every row gives the
/// same columns in the same order. `returning` behaves as on
/// [`InsertQuery`]; non-empty makes the executor use `fetch_all` and
/// return one row per input row.
///
/// Rows cannot differ in shape: no row may drop a column with the
/// Postgres `DEFAULT` keyword, so every row needs a value for every
/// column. With an `Auto<T>` PK, pass `Auto::Unset` for every row
/// (the macro drops that column and the sequence fires) or
/// `Auto::Set(v)` for every row. Mixing the two in one call is
/// rejected at validate time.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BulkInsertQuery {
    pub model: &'static ModelSchema,
    pub columns: Vec<&'static str>,
    pub rows: Vec<Vec<SqlValue>>,
    pub returning: Vec<&'static str>,
    /// Optional `ON CONFLICT` clause applied to every row in the batch.
    pub on_conflict: Option<ConflictClause>,
    /// As `InsertQuery`'s `generated`: only columns generated on every row.
    pub generated: Vec<&'static str>,
}

impl BulkInsertQuery {
    /// A plain multi-row `INSERT`: no `RETURNING`, no `ON CONFLICT`.
    #[must_use]
    pub fn new(
        model: &'static ModelSchema,
        columns: Vec<&'static str>,
        rows: Vec<Vec<SqlValue>>,
    ) -> Self {
        Self {
            model,
            columns,
            rows,
            returning: Vec::new(),
            on_conflict: None,
            generated: Vec::new(),
        }
    }

    /// Mark `columns` as generated on every row (the `generated` field).
    #[must_use]
    pub fn generated(mut self, columns: Vec<&'static str>) -> Self {
        self.generated = columns;
        self
    }

    /// Read `columns` back from every inserted row.
    #[must_use]
    pub fn returning(mut self, columns: Vec<&'static str>) -> Self {
        self.returning = columns;
        self
    }

    /// Set the `ON CONFLICT` clause.
    #[must_use]
    pub fn on_conflict(mut self, clause: ConflictClause) -> Self {
        self.on_conflict = Some(clause);
        self
    }

    /// Chainable builder — upsert on conflict. Sets `on_conflict` to
    /// `DoUpdate { target, update_columns }`.
    ///
    /// The writer emits:
    /// * Postgres / SQLite (3.24+): `ON CONFLICT (target) DO UPDATE SET col = EXCLUDED.col`
    /// * MySQL: `ON DUPLICATE KEY UPDATE col = VALUES(col)`. It matches
    ///   every UNIQUE index, so a target that is not the only one is refused.
    ///
    /// Rows repeating a `target` key: the executor keeps the last one.
    #[must_use]
    pub fn on_conflict_do_update(
        mut self,
        target: &[&'static str],
        update_columns: &[&'static str],
    ) -> Self {
        self.on_conflict = Some(ConflictClause::DoUpdate {
            target: target.to_vec(),
            update_columns: update_columns.to_vec(),
        });
        self
    }

    /// Chainable builder — skip rows that conflict.
    /// Sets `on_conflict` to `DoNothing`.
    ///
    /// The writer emits:
    /// * Postgres / SQLite: `ON CONFLICT DO NOTHING`
    /// * MySQL: `ON DUPLICATE KEY UPDATE <pivot> = <pivot>`, the
    ///   no-op write trick.
    #[must_use]
    pub fn on_conflict_do_nothing(mut self) -> Self {
        self.on_conflict = Some(ConflictClause::DoNothing);
        self
    }
}

impl BulkInsertQuery {
    /// Check every `(column, value)` pair in every row against the
    /// field's declared bounds.
    ///
    /// # Errors
    /// As [`InsertQuery::validate`].
    pub fn validate(&self) -> Result<(), QueryError> {
        self.rows
            .iter()
            .try_for_each(|row| validate_row(self.model, &self.columns, row))
    }

    /// For a `DoUpdate`, this batch keeping only the last row of each repeated
    /// conflict key: PG refuses to update one row twice in a statement. NULL keys never conflict.
    /// An owned batch drops the rows in place; a borrowed one is copied only if any repeat.
    #[must_use]
    pub(crate) fn last_per_conflict_key(query: Cow<'_, Self>) -> Cow<'_, Self> {
        let Some(keep) = query.rows_to_keep() else {
            return query;
        };
        match query {
            Cow::Borrowed(q) => Cow::Owned(Self {
                rows: q
                    .rows
                    .iter()
                    .zip(keep)
                    .filter_map(|(row, k)| k.then(|| row.clone()))
                    .collect(),
                ..q.header()
            }),
            Cow::Owned(mut q) => {
                let mut keep = keep.into_iter();
                q.rows.retain(|_| keep.next().unwrap_or(true));
                Cow::Owned(q)
            }
        }
    }

    /// Which rows [`Self::last_per_conflict_key`] keeps; `None` keeps all.
    fn rows_to_keep(&self) -> Option<Vec<bool>> {
        let Some(ConflictClause::DoUpdate { target, .. }) = &self.on_conflict else {
            return None;
        };
        let idx = target
            .iter()
            .map(|t| self.columns.iter().position(|c| c == t))
            .collect::<Option<Vec<usize>>>()?;
        let mut seen = std::collections::HashSet::new();
        let mut keep = vec![true; self.rows.len()];
        for (i, row) in self.rows.iter().enumerate().rev() {
            let keyed = idx
                .iter()
                .all(|&k| !matches!(row.get(k), None | Some(SqlValue::Null)));
            if keyed && !seen.insert(ConflictKey { row, idx: &idx }) {
                keep[i] = false;
            }
        }
        keep.contains(&false).then_some(keep)
    }

    /// This query with no rows.
    pub(crate) fn header(&self) -> Self {
        Self {
            model: self.model,
            columns: self.columns.clone(),
            rows: Vec::new(),
            returning: self.returning.clone(),
            on_conflict: self.on_conflict.clone(),
            generated: self.generated.clone(),
        }
    }
}

/// A row's conflict-key cells, equal when their `Debug` forms are. Hashed
/// by streaming that form, so a row costs no `String` unless it repeats.
struct ConflictKey<'a> {
    row: &'a [SqlValue],
    idx: &'a [usize],
}

impl std::hash::Hash for ConflictKey<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        struct Feed<'h, H>(&'h mut H);
        impl<H: std::hash::Hasher> std::fmt::Write for Feed<'_, H> {
            fn write_str(&mut self, s: &str) -> std::fmt::Result {
                self.0.write(s.as_bytes());
                Ok(())
            }
        }
        for &k in self.idx {
            let _ = std::fmt::Write::write_fmt(&mut Feed(state), format_args!("{:?}", self.row[k]));
            // Never in UTF-8: ends the cell, so cells cannot run together.
            state.write_u8(0xff);
        }
    }
}

impl PartialEq for ConflictKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.idx
            .iter()
            .all(|&k| format!("{:?}", self.row[k]) == format!("{:?}", other.row[k]))
    }
}

impl Eq for ConflictKey<'_> {}

/// One `column = value` pair in an `UPDATE … SET …`.
///
/// `value` is an [`Expr`]: a literal (`Expr::Literal`, the common
/// case), a column reference (`F("col")`, a column-to-column copy),
/// or arithmetic (`F("col") + 1`, the atomic counter pattern). An
/// [`SqlValue`] converts on its own through
/// `impl From<SqlValue> for Expr`, so `Column::set` and
/// `UpdateBuilder::set` keep their signatures.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Assignment {
    pub column: &'static str,
    pub value: Expr,
}

impl Assignment {
    /// `column = value`; a [`SqlValue`] converts into an `Expr::Literal`.
    #[must_use]
    pub fn new(column: &'static str, value: impl Into<Expr>) -> Self {
        Self {
            column,
            value: value.into(),
        }
    }
}

/// Compiled `UPDATE`.
///
/// `set` is emitted in order before `WHERE`, so its placeholders bind
/// first. An empty `where_clause` (the default
/// `WhereExpr::And(vec![])`) updates every row; the caller must mean
/// that.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct UpdateQuery {
    pub model: &'static ModelSchema,
    pub set: Vec<Assignment>,
    pub where_clause: WhereExpr,
    /// How long the statement waits for the table; see
    /// [`Self::table_lock_wait`](fn@Self::table_lock_wait).
    pub table_lock_wait: Option<std::time::Duration>,
}

impl UpdateQuery {
    /// This query narrowed by the model's global scopes.
    #[must_use]
    pub fn with_global_scopes(mut self) -> Self {
        self.where_clause = self.model.with_global_scopes(self.where_clause);
        self
    }

    /// `UPDATE <model> SET <set> WHERE <where_clause>`.
    #[must_use]
    pub fn new(model: &'static ModelSchema, set: Vec<Assignment>, where_clause: WhereExpr) -> Self {
        Self {
            model,
            set,
            where_clause,
            table_lock_wait: None,
        }
    }

    /// Wait at most `limit` while another session keeps the table busy, as
    /// [`InsertQuery::table_lock_wait`](fn@InsertQuery::table_lock_wait).
    #[must_use]
    pub fn table_lock_wait(mut self, limit: std::time::Duration) -> Self {
        self.table_lock_wait = Some(limit);
        self
    }

    /// Check each `SET column = value` against the field's declared
    /// bounds. Filters are not checked: they read existing rows
    /// instead of writing them.
    ///
    /// # Errors
    /// As [`InsertQuery::validate`].
    pub fn validate(&self) -> Result<(), QueryError> {
        for assignment in &self.set {
            let field = self
                .model
                .field_by_column(assignment.column)
                .ok_or_else(|| QueryError::UnknownField {
                    model: self.model.name,
                    field: assignment.column.to_owned(),
                })?;
            // Only a literal right side can be checked against the
            // field's bounds; a column reference or arithmetic tree
            // has no single value yet.
            if let Some(literal) = assignment.value.as_literal() {
                validate_value(self.model.name, field, literal)?;
            }
        }
        Ok(())
    }
}

/// Compiled `DELETE`.
///
/// As with `UpdateQuery`, an empty `where_clause` deletes every row.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DeleteQuery {
    pub model: &'static ModelSchema,
    pub where_clause: WhereExpr,
}

impl DeleteQuery {
    /// This query narrowed by the model's global scopes.
    #[must_use]
    pub fn with_global_scopes(mut self) -> Self {
        self.where_clause = self.model.with_global_scopes(self.where_clause);
        self
    }

    /// `DELETE FROM <model> WHERE <where_clause>`.
    #[must_use]
    pub fn new(model: &'static ModelSchema, where_clause: WhereExpr) -> Self {
        Self {
            model,
            where_clause,
        }
    }

    /// A `DELETE … WHERE <pk_column> = <pk_value>`. Companion to
    /// [`SelectQuery::by_pk`].
    #[must_use]
    pub fn by_pk(model: &'static ModelSchema, pk_column: &'static str, pk_value: SqlValue) -> Self {
        Self {
            model,
            where_clause: WhereExpr::Predicate(Filter {
                column: pk_column,
                op: Op::Eq,
                value: pk_value,
            }),
        }
    }

    /// A `DELETE … WHERE <pk_column> IN (...)` — the "delete
    /// selected" admin and API pattern. Companion to
    /// [`SelectQuery::by_pk_in`].
    #[must_use]
    pub fn by_pk_in(
        model: &'static ModelSchema,
        pk_column: &'static str,
        pk_values: Vec<SqlValue>,
    ) -> Self {
        Self {
            model,
            where_clause: WhereExpr::Predicate(Filter {
                column: pk_column,
                op: Op::In,
                value: SqlValue::List(pk_values),
            }),
        }
    }
}

/// Compiled `SELECT COUNT(*)` — model plus where clause, like a
/// `DeleteQuery`. The writer emits a `COUNT(*)` projection and no
/// `LIMIT` / `OFFSET`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CountQuery {
    pub model: &'static ModelSchema,
    pub where_clause: WhereExpr,
    /// Optional ILIKE search over the given columns. When set, the
    /// count keeps only rows that *also* match the search, so a
    /// paginated list shows the right total while `?search=...` is
    /// active.
    pub search: Option<SearchClause>,
    /// Count this SELECT's rows instead of the whole table. It is
    /// aliased as the model table, so `where_clause` still applies.
    pub source: Option<Box<SelectQuery>>,
}

impl SelectQuery {
    /// Only WHERE and search shape the read, so `COUNT(*)` or an
    /// aggregate can read the table directly instead of a derived table.
    fn is_plain_filter(&self) -> bool {
        self.joins.is_empty()
            && self.subquery_joins.is_empty()
            && self.limit.is_none()
            && self.offset.is_none()
            && self.distinct.is_none()
            && self.compound.is_empty()
            // A plain count has no slot for it.
            && self.run_time_limit.is_none()
    }

    /// Return at most one row: caps `LIMIT`, or the whole result's limit
    /// for a set operation, at 1.
    pub(crate) fn cap_one_row(&mut self) {
        let cap = if self.compound.is_empty() {
            &mut self.limit
        } else {
            &mut self.compound_limit
        };
        *cap = Some(cap.map_or(1, |n| n.min(1)));
    }

    /// This query as a derived table. A row lock has no meaning there.
    pub(crate) fn into_derived(mut self) -> Box<Self> {
        self.lock_mode = None;
        self.drop_unused_order();
        Box::new(self)
    }

    /// Drop ORDER BY clauses that pick no rows: those with no limit,
    /// offset or DISTINCT ON next to them.
    fn drop_unused_order(&mut self) {
        let distinct_on = matches!(self.distinct, Some(DistinctMode::On(_)));
        if self.limit.is_none() && self.offset.is_none() && !distinct_on {
            self.order_by.clear();
        }
        if self.compound_limit.is_none() && self.compound_offset.is_none() {
            self.compound_order_by.clear();
        }
    }
}

impl CountQuery {
    /// Count at most one of `select`'s rows, so `exists` stops at the
    /// first match instead of counting them all.
    #[must_use]
    pub fn exists(mut select: SelectQuery) -> Self {
        select.drop_unused_order();
        select.cap_one_row();
        Self::from_select(select)
    }

    /// Count the rows `select` returns, honouring its joins, limit,
    /// offset, DISTINCT and set operations.
    #[must_use]
    pub fn from_select(select: SelectQuery) -> Self {
        if select.is_plain_filter() {
            Self {
                model: select.model,
                where_clause: select.where_clause,
                search: select.search,
                source: None,
            }
        } else {
            let model = select.model;
            Self {
                source: Some(select.into_derived()),
                ..Self::new(model, WhereExpr::And(Vec::new()))
            }
        }
    }

    /// This query narrowed by the model's global scopes.
    #[must_use]
    pub fn with_global_scopes(mut self) -> Self {
        self.where_clause = self.model.with_global_scopes(self.where_clause);
        self
    }

    /// `SELECT COUNT(*) FROM <model> WHERE <where_clause>`, no search.
    #[must_use]
    pub fn new(model: &'static ModelSchema, where_clause: WhereExpr) -> Self {
        Self {
            model,
            where_clause,
            search: None,
            source: None,
        }
    }
}

/// Bulk per-row UPDATE using `UPDATE t SET … FROM (VALUES …)`: one
/// VALUES row per input item, and the PK picks the table row to
/// update.
///
/// Every row must give the same `update_columns` in the same order,
/// and the PK column must match `model.primary_key()`.
///
/// Run it with [`crate::sql::bulk_update_pool`], or build it directly.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BulkUpdateQuery {
    pub model: &'static ModelSchema,
    /// The columns to update, not counting the PK.
    pub update_columns: Vec<&'static str>,
    /// One `Vec<SqlValue>` per row:
    /// `[pk_value, col1_value, col2_value, …]`. The first element is
    /// always the PK; the rest line up with `update_columns`.
    pub rows: Vec<Vec<SqlValue>>,
}

impl BulkUpdateQuery {
    /// A per-row update; each row is `[pk, values of update_columns..]`.
    #[must_use]
    pub fn new(
        model: &'static ModelSchema,
        update_columns: Vec<&'static str>,
        rows: Vec<Vec<SqlValue>>,
    ) -> Self {
        Self {
            model,
            update_columns,
            rows,
        }
    }

    /// Check every row's values against the field limits (length, choices,
    /// validators, ranges), as an INSERT does.
    ///
    /// # Errors
    /// As [`InsertQuery::validate`].
    pub fn validate(&self) -> Result<(), QueryError> {
        self.rows.iter().try_for_each(|row| {
            validate_row(
                self.model,
                &self.update_columns,
                row.get(1..).unwrap_or_default(),
            )
        })
    }
}

/// The function of an [`AggregateExpr::Agg`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Max,
    Min,
    /// Some value of the group, for a column not in GROUP BY. PG 16+
    /// `any_value()`, MySQL `ANY_VALUE()`, SQLite and MariaDB `min()`.
    AnyValue,
    /// `STDDEV_SAMP`. SQLite has none, nor the three below: the writer raises
    /// [`crate::sql::SqlError::AggregateNotSupportedInDialect`].
    StdDev,
    StdDevPop,
    /// `VAR_SAMP`.
    Variance,
    VariancePop,
}

/// One aggregate expression in an [`AggregateQuery`].
///
/// [`Agg`](AggregateExpr::Agg) emits the plain `FUNC(arg)` shape, and
/// `AggregateExpr::Sum("col")` and the like build one over a column. [`Filtered`] and [`Coalesced`] wrap another aggregate to
/// add a `FILTER (WHERE …)` predicate or a `COALESCE(…, default)`
/// fallback for an empty result.
///
/// Build these with the helpers in [`crate::core::aggregates`]
/// (`count`/`sum`/`avg`/`max`/`min`/`count_distinct`/`stddev`/
/// `stddev_pop`/`variance`/`variance_pop`) instead of by hand: they
/// apply the required wrap order, `Coalesced` outside `Filtered`.
///
/// [`Filtered`]: AggregateExpr::Filtered
/// [`Coalesced`]: AggregateExpr::Coalesced
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum AggregateExpr {
    /// `COUNT(*)`.
    CountAll,
    /// `<func>([DISTINCT] <arg>)`: one total over a column or an expression.
    Agg {
        func: AggFunc,
        arg: Box<Expr>,
        distinct: bool,
    },
    /// `<inner> FILTER (WHERE <filter>)` on PG / SQLite 3.30+; a
    /// CASE-WHEN argument on MySQL. Wraps any base aggregate. A
    /// nested `Filtered` is rejected at emit time, so the emission
    /// stays unambiguous.
    Filtered {
        inner: Box<AggregateExpr>,
        filter: WhereExpr,
    },
    /// `COALESCE(<inner>, <default>)` — a fallback for an empty
    /// result. Always outermost when combined with `Filtered` (the
    /// builder enforces that); a nested `Coalesced` is rejected at
    /// emit time.
    Coalesced {
        inner: Box<AggregateExpr>,
        default: SqlValue,
    },
    /// Window function — `<fn>(args) OVER (PARTITION BY … ORDER BY
    /// …)`. Not really an aggregate, since it works over a frame
    /// rather than a group, but it shares the `annotate()` slot
    /// because the projection shape is the same. Build it with
    /// [`crate::core::window`].
    Window(Box<super::window::WindowExpr>),
    /// PG `array_agg(column)`, collecting values into an array, or
    /// `array_agg(DISTINCT column)` when `distinct`. **Postgres-only**:
    /// MySQL and SQLite raise
    /// `SqlError::AggregateNotSupportedInDialect`. The result column
    /// is a `text[]` or `int[]`; decode it as `Vec<T>` through
    /// `serde_json::Value` if the `SqlValue` decoder does not know
    /// that array type.
    ArrayAgg {
        column: &'static str,
        distinct: bool,
    },
    /// PG `string_agg(column, delimiter)`, joining values with
    /// `delimiter`, or `string_agg(DISTINCT column, delimiter)` when
    /// `distinct`. The delimiter is bound as a parameter, so it
    /// cannot carry SQL injection. **Postgres-only**.
    StringAgg {
        column: &'static str,
        delimiter: String,
        distinct: bool,
        /// `ORDER BY` inside the aggregate. Empty = the backend picks the
        /// order. With `distinct`, every clause must order by
        /// `column` itself; that is checked at emit time.
        order_by: Vec<OrderClause>,
    },
    /// PG `jsonb_agg(column)`, collecting values into a JSONB array.
    /// **Postgres-only**.
    JsonbAgg { column: &'static str },
    /// Correlated relation aggregate — `withCount` / `withSum` /
    /// `withAvg` / `withMax` / `withMin` by relation name.
    ///
    /// It wraps the correlated subquery [`Expr`] (always an
    /// [`Expr::AggregateSubquery`]) built by the
    /// [`crate::core::subquery::reverse_has_aggregate`] family. The
    /// aggregation happens *inside* that subquery, over the **child**
    /// table; the outer query sees one scalar per row.
    ///
    /// [`is_aggregating()`](AggregateExpr::is_aggregating) returns
    /// `true`, so the builder's GROUP BY inference also projects the
    /// parent's scalar columns and rows come back as
    /// `{parent cols…, <rel>_<agg>}`. The value comes from a
    /// correlated subquery, not a JOIN, so it never double-counts.
    RelatedAggregate(Box<Expr>),
}

/// The one-column shortcuts, named like the function they write.
#[allow(non_snake_case)]
impl AggregateExpr {
    /// `COUNT(column)`, or `COUNT(*)` for `None`.
    #[must_use]
    pub fn Count(column: Option<&'static str>) -> Self {
        column.map_or(Self::CountAll, |c| {
            Self::over(AggFunc::Count, Expr::Column(c))
        })
    }

    /// `COUNT(DISTINCT column)`.
    #[must_use]
    pub fn CountDistinct(column: &'static str) -> Self {
        Self::distinct(AggFunc::Count, Expr::Column(column))
    }

    /// [`AggFunc::Sum`] over a column.
    #[must_use]
    pub fn Sum(column: &'static str) -> Self {
        Self::over(AggFunc::Sum, Expr::Column(column))
    }

    /// [`AggFunc::Avg`] over a column.
    #[must_use]
    pub fn Avg(column: &'static str) -> Self {
        Self::over(AggFunc::Avg, Expr::Column(column))
    }

    /// [`AggFunc::Max`] over a column.
    #[must_use]
    pub fn Max(column: &'static str) -> Self {
        Self::over(AggFunc::Max, Expr::Column(column))
    }

    /// [`AggFunc::Min`] over a column.
    #[must_use]
    pub fn Min(column: &'static str) -> Self {
        Self::over(AggFunc::Min, Expr::Column(column))
    }

    /// [`AggFunc::AnyValue`] over a column.
    #[must_use]
    pub fn AnyValue(column: &'static str) -> Self {
        Self::over(AggFunc::AnyValue, Expr::Column(column))
    }

    /// [`AggFunc::StdDev`] over a column.
    #[must_use]
    pub fn StdDev(column: &'static str) -> Self {
        Self::over(AggFunc::StdDev, Expr::Column(column))
    }

    /// [`AggFunc::StdDevPop`] over a column.
    #[must_use]
    pub fn StdDevPop(column: &'static str) -> Self {
        Self::over(AggFunc::StdDevPop, Expr::Column(column))
    }

    /// [`AggFunc::Variance`] over a column.
    #[must_use]
    pub fn Variance(column: &'static str) -> Self {
        Self::over(AggFunc::Variance, Expr::Column(column))
    }

    /// [`AggFunc::VariancePop`] over a column.
    #[must_use]
    pub fn VariancePop(column: &'static str) -> Self {
        Self::over(AggFunc::VariancePop, Expr::Column(column))
    }
}

impl AggregateExpr {
    /// `<func>(<arg>)`.
    #[must_use]
    pub fn over(func: AggFunc, arg: Expr) -> Self {
        Self::Agg {
            func,
            arg: Box::new(arg),
            distinct: false,
        }
    }

    /// `<func>(DISTINCT <arg>)`.
    #[must_use]
    pub fn distinct(func: AggFunc, arg: Expr) -> Self {
        Self::Agg {
            func,
            arg: Box::new(arg),
            distinct: true,
        }
    }

    /// Whether this annotation collapses rows, and so makes the
    /// builder infer a GROUP BY.
    ///
    /// - `CountAll` / `Agg` / `ArrayAgg` / `StringAgg` / `JsonbAgg`
    ///   → **aggregating**.
    /// - `Window` → **not aggregating** (per row, over a frame).
    /// - `Filtered { inner }` / `Coalesced { inner }` → recurse on `inner`.
    #[must_use]
    pub fn is_aggregating(&self) -> bool {
        match self {
            AggregateExpr::CountAll
            | AggregateExpr::Agg { .. }
            | AggregateExpr::ArrayAgg { .. }
            | AggregateExpr::StringAgg { .. }
            | AggregateExpr::JsonbAgg { .. }
            // The wrapped subquery aggregates the *child* table, and
            // the outer query sees a scalar. Report `true` anyway, so
            // the builder adds the parent's scalar columns to GROUP
            // BY and to the SELECT, giving `{parent cols…,
            // <rel>_<agg>}` rows. The PK is in GROUP BY, so the
            // correlated value is functionally determined and MySQL
            // `ONLY_FULL_GROUP_BY` accepts it.
            | AggregateExpr::RelatedAggregate(_) => true,
            AggregateExpr::Window(_) => false,
            AggregateExpr::Filtered { inner, .. } | AggregateExpr::Coalesced { inner, .. } => {
                inner.is_aggregating()
            }
        }
    }

    /// [`Expr::joined_columns`] of a total's argument.
    pub(crate) fn joined_columns(&self, out: &mut Vec<(&'static str, &'static str)>) {
        match self {
            Self::Agg { arg, .. } => arg.joined_columns(out),
            Self::Filtered { inner, .. } | Self::Coalesced { inner, .. } => {
                inner.joined_columns(out);
            }
            _ => {}
        }
    }

    /// [`AggregateExpr::ArrayAgg`] without `DISTINCT`.
    #[must_use]
    pub const fn array_agg(column: &'static str) -> Self {
        Self::ArrayAgg {
            column,
            distinct: false,
        }
    }

    /// `array_agg(DISTINCT column)`.
    #[must_use]
    pub const fn array_agg_distinct(column: &'static str) -> Self {
        Self::ArrayAgg {
            column,
            distinct: true,
        }
    }

    /// [`AggregateExpr::StringAgg`] without `DISTINCT`.
    #[must_use]
    pub fn string_agg(column: &'static str, delimiter: impl Into<String>) -> Self {
        Self::StringAgg {
            column,
            delimiter: delimiter.into(),
            distinct: false,
            order_by: Vec::new(),
        }
    }

    /// `string_agg(DISTINCT column, delimiter)`.
    #[must_use]
    pub fn string_agg_distinct(column: &'static str, delimiter: impl Into<String>) -> Self {
        Self::StringAgg {
            column,
            delimiter: delimiter.into(),
            distinct: true,
            order_by: Vec::new(),
        }
    }

    /// `string_agg(column, delimiter ORDER BY …)` — ordered
    /// concatenation. `order` is
    /// a slice of `(column, desc)` pairs, as in
    /// `WindowBuilder::order_by`.
    #[must_use]
    pub fn string_agg_ordered(
        column: &'static str,
        delimiter: impl Into<String>,
        order: &[(&'static str, bool)],
    ) -> Self {
        Self::StringAgg {
            column,
            delimiter: delimiter.into(),
            distinct: false,
            order_by: order
                .iter()
                .map(|(c, desc)| OrderClause {
                    column: c,
                    desc: *desc,
                })
                .collect(),
        }
    }

    /// `string_agg(DISTINCT column, delimiter ORDER BY …)`. With
    /// DISTINCT, `order` may only name `column` itself; PG requires
    /// that, and the emit step checks it on every dialect.
    #[must_use]
    pub fn string_agg_distinct_ordered(
        column: &'static str,
        delimiter: impl Into<String>,
        order: &[(&'static str, bool)],
    ) -> Self {
        Self::StringAgg {
            column,
            delimiter: delimiter.into(),
            distinct: true,
            order_by: order
                .iter()
                .map(|(c, desc)| OrderClause {
                    column: c,
                    desc: *desc,
                })
                .collect(),
        }
    }

    /// [`AggregateExpr::JsonbAgg`].
    #[must_use]
    pub const fn jsonb_agg(column: &'static str) -> Self {
        Self::JsonbAgg { column }
    }
}

/// An expression an [`AggregateQuery`] groups by.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct GroupExpr {
    pub expr: Expr,
    /// The key in each result row; `None` leaves the value out of it.
    pub alias: Option<Cow<'static, str>>,
}

impl GroupExpr {
    /// Group by `expr` without projecting it.
    #[must_use]
    pub fn hidden(expr: Expr) -> Self {
        Self { expr, alias: None }
    }

    /// Group by `expr` and project it as `alias`.
    #[must_use]
    pub fn named(alias: impl Into<Cow<'static, str>>, expr: Expr) -> Self {
        Self {
            expr,
            alias: Some(alias.into()),
        }
    }
}

/// A `SELECT … GROUP BY … HAVING …` query. Returned rows are untyped
/// (`HashMap<String, SqlValue>`) because the projection is dynamic.
///
/// Build via [`crate::query::QuerySet::aggregate`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AggregateQuery {
    pub model: &'static ModelSchema,
    /// FK-chain and ad-hoc JOINs, so an aggregate can group by a
    /// *related* column (`values("author.name").annotate(Count)`).
    /// Empty for a single-table aggregate. Emitted between `FROM` and
    /// `WHERE`, same shape as [`SelectQuery::joins`].
    pub joins: Vec<Join>,
    pub where_clause: WhereExpr,
    /// Columns to group by. A bare name (`"status"`) is a column on
    /// `model`; a dotted name (`"author.name"`) points at a JOINed
    /// alias, is emitted qualified, and skips model validation.
    pub group_by: Vec<&'static str>,
    /// Expressions grouped after [`Self::group_by`], such as
    /// `LOWER(email)`; one with an alias is projected too.
    pub group_by_exprs: Vec<GroupExpr>,
    /// `(alias, expr)` pairs — the alias is the key in each result
    /// row.
    ///
    /// The alias is a [`Cow<'static, str>`], not a bare
    /// `&'static str`: most call sites pass a literal (such as
    /// `Cow::Borrowed("post_count")`), but the relation-aggregate
    /// shortcuts ([`crate::query::QuerySet::annotate_count`] and
    /// friends) name the column from a runtime relation name
    /// (`{rel}_count`, `{rel}_sum_{col}`), which needs an owned
    /// string.
    pub aggregates: Vec<(Cow<'static, str>, AggregateExpr)>,
    /// Non-projected annotations, from `.alias()`. Same
    /// `(name, expr)` shape as [`Self::aggregates`], but the writer
    /// leaves them out of the SELECT projection. They still resolve
    /// in `HAVING` and `ORDER BY`, because the builder inlines the
    /// expression at compile time. Use them to filter or order by a
    /// derived aggregate without paying to decode the column.
    pub aliases: Vec<(Cow<'static, str>, AggregateExpr)>,
    /// Optional HAVING clause (applied after GROUP BY).
    pub having: Option<WhereExpr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    /// Aggregate this SELECT's rows instead of the whole table, as
    /// [`CountQuery::source`] does.
    pub source: Option<Box<SelectQuery>>,
}

impl AggregateQuery {
    /// An ungrouped aggregate over every row; set the rest by field.
    #[must_use]
    pub fn new(
        model: &'static ModelSchema,
        aggregates: Vec<(Cow<'static, str>, AggregateExpr)>,
    ) -> Self {
        Self {
            model,
            joins: Vec::new(),
            where_clause: WhereExpr::And(Vec::new()),
            group_by: Vec::new(),
            group_by_exprs: Vec::new(),
            aggregates,
            aliases: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            source: None,
        }
    }

    /// An ungrouped aggregate over the rows `select` returns, honouring
    /// its joins, limit, offset, DISTINCT and set operations.
    #[must_use]
    pub fn over_select(
        select: SelectQuery,
        aggregates: Vec<(Cow<'static, str>, AggregateExpr)>,
    ) -> Self {
        let model = select.model;
        // The aggregate writer has no search slot, so a search needs the derived table too.
        let (where_clause, source) = if select.search.is_none() && select.is_plain_filter() {
            (select.where_clause, None)
        } else {
            (WhereExpr::And(Vec::new()), Some(select.into_derived()))
        };
        Self {
            where_clause,
            source,
            ..Self::new(model, aggregates)
        }
    }
}

/// The field an aggregate's column stands for: `model`'s own first, then one
/// of `joins` (`(alias, target)`), named bare, `alias.col` or `alias__col`.
/// The writer and the decoder both ask here, so they agree on a total's type.
pub(crate) fn aggregate_field(
    model: &'static ModelSchema,
    joins: impl Iterator<Item = (&'static str, &'static ModelSchema)> + Clone,
    name: &str,
) -> Option<&'static crate::core::FieldSchema> {
    if let Some((alias, col)) = name.split_once('.') {
        let own = (alias == model.table).then_some(model);
        let joined = || joins.clone().find(|(a, _)| *a == alias).map(|(_, m)| m);
        return own.or_else(joined)?.field_by_column(col);
    }
    let labelled = |(alias, m): (&str, &'static ModelSchema)| {
        m.fields
            .iter()
            .find(|f| crate::core::joins::joined_label(alias, f.column).as_str() == name)
    };
    model
        .field_by_column(name)
        .or_else(|| joins.clone().find_map(|(_, m)| m.field_by_column(name)))
        .or_else(|| joins.clone().find_map(labelled))
}

/// `PartialEq` for `AggregateQuery`, so [`crate::core::Expr`] (which
/// boxes one for correlated count-comparator subqueries) can keep its
/// derive. Same as [`SelectQuery`]: `ModelSchema` has no `PartialEq`,
/// so `model` is compared by pointer, and two queries against the
/// same singleton schema are equal.
impl PartialEq for AggregateQuery {
    fn eq(&self, other: &Self) -> bool {
        // No `..`: a new field does not compile until it is compared.
        let Self {
            model,
            joins,
            where_clause,
            group_by,
            group_by_exprs,
            aggregates,
            aliases,
            having,
            order_by,
            limit,
            offset,
            source,
        } = self;
        std::ptr::eq(*model, other.model)
            && *joins == other.joins
            && *where_clause == other.where_clause
            && *group_by == other.group_by
            && *group_by_exprs == other.group_by_exprs
            && *aggregates == other.aggregates
            && *aliases == other.aliases
            && *having == other.having
            && *order_by == other.order_by
            && *limit == other.limit
            && *offset == other.offset
            && *source == other.source
    }
}

/// Each block builds one IR struct with `..X::new(..)` from outside the
/// crate, which only `#[non_exhaustive]` forbids (#1661). Dropping the
/// attribute makes that block compile, and fail.
///
/// ```compile_fail
/// # use rustango::core::*;
/// let _ = Filter { ..Filter::new("a", Op::Eq, SqlValue::Null) };
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// let _ = Assignment { ..Assignment::new("a", SqlValue::Null) };
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// # #[derive(rustango::Model)] #[rustango(table = "t")] pub struct T { #[rustango(primary_key)] id: i64 }
/// # fn main() {
/// let _ = SelectQuery { ..SelectQuery::new(T::SCHEMA) };
/// # }
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// # #[derive(rustango::Model)] #[rustango(table = "t")] pub struct T { #[rustango(primary_key)] id: i64 }
/// # fn main() {
/// let _ = InsertQuery { ..InsertQuery::new(T::SCHEMA, vec![], vec![]) };
/// # }
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// # #[derive(rustango::Model)] #[rustango(table = "t")] pub struct T { #[rustango(primary_key)] id: i64 }
/// # fn main() {
/// let _ = BulkInsertQuery { ..BulkInsertQuery::new(T::SCHEMA, vec![], vec![]) };
/// # }
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// # #[derive(rustango::Model)] #[rustango(table = "t")] pub struct T { #[rustango(primary_key)] id: i64 }
/// # fn main() {
/// let _ = UpdateQuery { ..UpdateQuery::new(T::SCHEMA, vec![], WhereExpr::And(vec![])) };
/// # }
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// # #[derive(rustango::Model)] #[rustango(table = "t")] pub struct T { #[rustango(primary_key)] id: i64 }
/// # fn main() {
/// let _ = BulkUpdateQuery { ..BulkUpdateQuery::new(T::SCHEMA, vec![], vec![]) };
/// # }
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// # #[derive(rustango::Model)] #[rustango(table = "t")] pub struct T { #[rustango(primary_key)] id: i64 }
/// # fn main() {
/// let _ = DeleteQuery { ..DeleteQuery::new(T::SCHEMA, WhereExpr::And(vec![])) };
/// # }
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// # #[derive(rustango::Model)] #[rustango(table = "t")] pub struct T { #[rustango(primary_key)] id: i64 }
/// # fn main() {
/// let _ = CountQuery { ..CountQuery::new(T::SCHEMA, WhereExpr::And(vec![])) };
/// # }
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// # #[derive(rustango::Model)] #[rustango(table = "t")] pub struct T { #[rustango(primary_key)] id: i64 }
/// # fn main() {
/// let _ = AggregateQuery { ..AggregateQuery::new(T::SCHEMA, vec![]) };
/// # }
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// let _ = OrderClause { ..OrderClause::new("a", false) };
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// let _ = SearchClause { ..SearchClause::new(vec!["a"], "q") };
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// let _ = ColumnFilter { ..ColumnFilter::new("a", Op::Eq, SqlValue::Null) };
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// let _ = CaseBranch { ..CaseBranch::new(WhereExpr::And(vec![]), SqlValue::Null) };
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// let _ = WindowFrame { ..WindowFrame::rows(FrameBoundary::CurrentRow, FrameBoundary::CurrentRow) };
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// let _ = WindowExpr { ..WindowExpr::new(WindowFn::RowNumber, vec![]) };
/// ```
/// ```compile_fail
/// # use rustango::core::*;
/// # #[derive(rustango::Model)] #[rustango(table = "t")] pub struct T { #[rustango(primary_key)] id: i64 }
/// # fn main() {
/// let _ = Join { ..Join::inner(T::SCHEMA, "t2", WhereExpr::And(vec![])) };
/// # }
/// ```
#[cfg(doctest)]
pub struct IrStructsStayNonExhaustive;
