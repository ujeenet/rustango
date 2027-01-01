//! Error types shared between the query and SQL layers.

use super::FieldType;

/// Error raised while building or compiling a `QuerySet`.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryError {
    #[error("model `{model}` has no field `{field}`")]
    #[non_exhaustive]
    UnknownField { model: &'static str, field: String },

    /// `bulk_update()` was asked to change the primary key. The key
    /// picks out each row in the `WHERE`/`CASE` join, so it cannot move.
    #[error("`bulk_update` cannot update the primary-key field `{model}.{field}`")]
    #[non_exhaustive]
    BulkUpdatePrimaryKey { model: &'static str, field: String },

    #[error("field `{model}.{field}` is type {expected}, but the bound value is type {actual}")]
    #[non_exhaustive]
    TypeMismatch {
        model: &'static str,
        field: String,
        expected: FieldType,
        actual: FieldType,
    },

    #[error("field `{model}.{field}` exceeds max_length {max} (got {actual})")]
    #[non_exhaustive]
    MaxLengthExceeded {
        model: &'static str,
        field: String,
        max: u32,
        actual: u32,
    },

    #[error("field `{model}.{field}` value {value} {}", range_rule(*min, *max))]
    #[non_exhaustive]
    OutOfRange {
        model: &'static str,
        field: String,
        value: i64,
        min: Option<i64>,
        max: Option<i64>,
    },

    /// The value is not one of the `#[rustango(choices = "…")]` entries.
    #[error(
        "field `{model}.{field}` value `{value}` is not one of the declared choices: {allowed:?}"
    )]
    #[non_exhaustive]
    InvalidChoice {
        model: &'static str,
        field: String,
        value: String,
        allowed: Vec<&'static str>,
    },

    /// `#[rustango(validators = "email,url")]` named a validator that
    /// does not exist. [`crate::core::FieldSchema::validators`] lists
    /// the valid names.
    #[error("field `{model}.{field}` references unknown validator `{validator}`")]
    #[non_exhaustive]
    UnknownValidator {
        model: &'static str,
        field: String,
        validator: &'static str,
    },

    /// One of the field's [`crate::core::FieldSchema::validators`]
    /// rejected the value.
    #[error("field `{model}.{field}` validator `{validator}` rejected value: {reason}")]
    #[non_exhaustive]
    ValidatorFailed {
        model: &'static str,
        field: String,
        validator: &'static str,
        reason: String,
    },

    /// `QuerySet::select_related("foo")` could not be lowered: no such
    /// field, the field is not a `ForeignKey<T>`, the target table is
    /// not registered in `inventory`, or the target has no primary key.
    #[error("select_related(`{field}`) on model `{model}` is invalid: {reason}")]
    #[non_exhaustive]
    SelectRelatedInvalid {
        model: &'static str,
        field: String,
        reason: String,
    },

    /// `AggregateBuilder::filter(alias, op, value)` got an `op` that
    /// does not compose against an aggregate left side via
    /// [`crate::core::WhereExpr::ExprCompare`]. Comparisons and the
    /// standard predicates (`In`, `Between`, `IsNull`, `Like`, …) work;
    /// the JSON ops and null-safe equality (`IsDistinctFrom` /
    /// `IsNotDistinctFrom`) do not, because they need a `&str` left side.
    ///
    /// For those, build a `WhereExpr` yourself and pass it to
    /// [`crate::query::AggregateBuilder::having`].
    #[error(
        "HAVING auto-routing for annotation alias `{alias}` doesn't support \
         {op:?} (JSON-op family + null-safe equality). Build a `WhereExpr` \
         directly and pass it through `AggregateBuilder::having`."
    )]
    #[non_exhaustive]
    HavingOpNotSupported { alias: String, op: super::Op },

    /// `.filter("field__lookup", value)` got a suffix the parser does
    /// not know. [`crate::query::QuerySet::filter`] lists the supported
    /// set; the error message repeats it.
    #[error(
        "unknown lookup suffix `__{suffix}` on field `{field}` — \
         supported: exact, iexact, contains, icontains, startswith, \
         istartswith, endswith, iendswith, gt, gte, lt, lte, ne, in, \
         isnull, between, range, regex, iregex, trigram_similar, \
         trigram_word_similar, search, array_contains, \
         array_contained_by, array_overlap, range_contains, \
         range_contained_by, range_overlap, range_strictly_left, \
         range_strictly_right, range_adjacent"
    )]
    #[non_exhaustive]
    UnknownLookup { field: String, suffix: String },

    /// A relation-spanning lookup (`author__name`) was used where the
    /// implicit JOIN is not available: `update()`, `delete()` and
    /// `.aggregate()`. It works in `filter()`, `exclude()` and
    /// `order_by()` on a SELECT. Elsewhere add the JOIN yourself with
    /// `.join(...)` plus `col_filter`.
    #[error(
        "relation-spanning lookup `{key}` is only supported in \
         filter()/exclude()/order_by() on a SELECT; for an aggregate add \
         the join via `.join(...)`, for update/delete use `where_in_subquery`"
    )]
    #[non_exhaustive]
    RelationSpanUnsupportedHere { key: String },

    /// `limit()`/`offset()` on `update()`/`delete()` could not be bounded
    /// by primary key, so the statement is refused rather than run unbounded.
    #[error("`{model}`: limit/offset on update()/delete() refused: {reason}")]
    #[non_exhaustive]
    BoundedDmlUnsupported {
        model: &'static str,
        reason: BoundedDmlReason,
    },

    /// `update()`/`delete()` on a `union`/`intersection`/`difference`:
    /// the statement cannot carry the set operation, so it is refused.
    #[error("`{model}`: update()/delete() refused: the queryset has a set operation")]
    #[non_exhaustive]
    SetOperationDml { model: &'static str },

    /// A call that chooses rows or columns after a `union`, `intersection` or
    /// `difference`: it would reach the first queryset alone.
    #[error(
        "`{model}`: {call} after a set operation would reach only the first queryset; \
         filter each queryset before you combine them"
    )]
    #[non_exhaustive]
    AfterSetOperation {
        model: &'static str,
        /// What was called, in words: "a filter", "`distinct`".
        call: &'static str,
    },

    /// An `order_by` across a relation after a `union`, `intersection` or
    /// `difference`: the merged rows have no join to sort by.
    #[error(
        "`{model}`: order_by across a relation after a set operation; \
         the merged rows sort only by the model's own columns"
    )]
    #[non_exhaustive]
    RelatedOrderAfterSetOperation { model: &'static str },

    /// `update()`/`delete()` after `join`/`join_sub`/`join_lateral`: the
    /// statement cannot carry the join, so it is refused, not widened.
    #[error(
        "`{model}`: update()/delete() refused: the queryset has a join; \
         narrow it with `where_in_subquery` instead"
    )]
    #[non_exhaustive]
    JoinDml { model: &'static str },

    /// `update()`/`delete()` on a `distinct_on` queryset: the statement has no
    /// "first row per group", so it is refused, not widened.
    #[error(
        "`{model}`: update()/delete() refused: the queryset has `distinct_on`; \
         read its keys first and write with `filter(\"<pk>__in\", keys)`"
    )]
    #[non_exhaustive]
    DistinctOnDml { model: &'static str },

    /// The value does not fit the lookup: `__in` without a list,
    /// `__isnull` without a bool, `__between` without exactly two
    /// elements.
    #[error(
        "lookup `__{suffix}` on field `{field}` requires {expected}; \
         got a value of shape {actual}"
    )]
    #[non_exhaustive]
    InvalidLookupValue {
        field: String,
        suffix: String,
        expected: &'static str,
        actual: &'static str,
    },

    /// `.values(cols)` was called with no aggregating `.annotate(...)`
    /// after it. Here `.values()` is only a GROUP BY hint, so it needs
    /// an aggregate. For plain projection use `QuerySet::values_dict`,
    /// `values_list` or `values_list_flat` instead.
    #[error(
        "AggregateBuilder::values({cols:?}) requires at least one \
         aggregating annotation (Count / Sum / Avg / Max / Min / \
         StdDev / Variance). For pure projection (no GROUP BY) use \
         `QuerySet::values_dict` / `values_list` / `values_list_flat` \
         instead (issue #22)."
    )]
    #[non_exhaustive]
    ValuesRequiresAggregate { cols: Vec<&'static str> },

    /// `.values_dict(&[])` / `.values_list(&[])` got an empty column
    /// list. Zero columns would emit `SELECT FROM …`, which every
    /// dialect rejects, so we catch it while building.
    #[error(
        "`.values_dict(...)` / `.values_list(...)` requires at least \
         one column. Pass the column names you want in the projection."
    )]
    EmptyValuesProjection,

    /// `.distinct_on(&[])` got an empty column list. It would behave
    /// like `.distinct()`, which is almost always a bug.
    #[error("`.distinct_on(...)` requires at least one column; use `.distinct()` for plain SELECT DISTINCT")]
    DistinctOnEmpty,

    /// `.distinct_on(cols)` needs those columns at the head of
    /// `ORDER BY`. The order is what makes "first row per group"
    /// deterministic.
    #[error(
        "`.distinct_on({distinct_on:?})` requires those columns at the head of `.order_by(...)`; \
         got order_by={order_by:?}"
    )]
    #[non_exhaustive]
    DistinctOnOrderByMismatch {
        distinct_on: Vec<String>,
        order_by: Vec<String>,
    },

    /// A relation span or `select_related` path longer than `max` hops.
    /// Each distinct path's alias lives for the process, so depth is capped.
    #[error("relation path `{path}` is deeper than {max} hops")]
    #[non_exhaustive]
    RelationPathTooDeep { path: String, max: usize },

    /// `.group_by_expr(name, …)` with a `name` that is a column, or used twice.
    #[error("`{name}` on `{model}` is a column or another output; name the group key differently")]
    #[non_exhaustive]
    GroupNameTaken { model: &'static str, name: String },

    /// A queryset ordered by a column was turned into totals (`annotate`,
    /// `aggregate`, `values().annotate`) whose rows do not hold it.
    #[error(
        "`{model}` was ordered by `{column}` before it was grouped, and the result rows have no \
         `{column}`; group by it, order after `.annotate(...)`, or drop the order with `.unordered()`"
    )]
    #[non_exhaustive]
    OrderNotInResult { model: &'static str, column: String },

    /// A grouped aggregate over a derived table (distinct, union, limit, ...)
    /// named a joined column the derived rows cannot carry.
    #[error(
        "`{model}`: cannot group by `{column}`: no such join, or the queryset has a set operation"
    )]
    #[non_exhaustive]
    GroupByJoinUnreachable { model: &'static str, column: String },

    /// A `.join(...)` alias is already taken by another join, such as the
    /// one a relation lookup (`author__name`) or `select_related` adds.
    #[error("join alias `{alias}` is used twice in one queryset")]
    #[non_exhaustive]
    DuplicateJoinAlias { alias: String },

    /// `limit` or `offset` got a negative number. SQLite reads it as "no
    /// limit"; the other databases refuse it.
    #[error("`{model}`: {clause} must not be negative, got {value}")]
    #[non_exhaustive]
    NegativeSlice {
        model: &'static str,
        /// `"limit"` or `"offset"`.
        clause: &'static str,
        value: i64,
    },
}

impl QueryError {
    /// For derive-generated code; not public API.
    #[doc(hidden)]
    #[must_use]
    pub fn __unknown_field(model: &'static str, field: String) -> Self {
        Self::UnknownField { model, field }
    }

    /// For derive-generated code; not public API.
    #[doc(hidden)]
    #[must_use]
    pub fn __bulk_update_primary_key(model: &'static str, field: String) -> Self {
        Self::BulkUpdatePrimaryKey { model, field }
    }
}

impl QueryError {
    /// `(field, message)` when a field's declared rules rejected the value:
    /// the client's error, not the server's.
    #[must_use]
    #[cfg_attr(
        not(any(feature = "admin", feature = "tenancy", feature = "template_views")),
        allow(dead_code)
    )]
    pub(crate) fn value_rejection(&self) -> Option<(&str, String)> {
        match self {
            Self::MaxLengthExceeded {
                field, max, actual, ..
            } => Some((
                field,
                format!("must be {max} characters or fewer (got {actual})"),
            )),
            Self::OutOfRange {
                field,
                value,
                min,
                max,
                ..
            } => Some((
                field,
                match (min, max) {
                    (Some(lo), Some(hi)) => format!("must be between {lo} and {hi} (got {value})"),
                    (Some(lo), None) => format!("must be ≥ {lo} (got {value})"),
                    (None, Some(hi)) => format!("must be ≤ {hi} (got {value})"),
                    (None, None) => format!("invalid value: {value}"),
                },
            )),
            Self::InvalidChoice {
                field,
                value,
                allowed,
                ..
            } => Some((
                field,
                format!("`{value}` is not one of: {}", allowed.join(", ")),
            )),
            Self::ValidatorFailed { field, reason, .. } => Some((field, reason.clone())),
            _ => None,
        }
    }
}

/// Why a bounded `update()`/`delete()` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BoundedDmlReason {
    #[error("the model has no single-column primary key")]
    NoSinglePrimaryKey,
    #[error("order_by spans a relation")]
    RelationOrderBy,
    #[error("limit or offset is negative")]
    Negative,
}

/// The rule an out-of-range value broke, in words.
fn range_rule(min: Option<i64>, max: Option<i64>) -> String {
    match (min, max) {
        (Some(lo), Some(hi)) => format!("is not between {lo} and {hi}"),
        (Some(lo), None) => format!("is below the minimum {lo}"),
        (None, Some(hi)) => format!("is above the maximum {hi}"),
        (None, None) => "is out of range".to_owned(),
    }
}

#[cfg(test)]
mod range_message_tests {
    use super::*;

    #[test]
    fn out_of_range_reads_as_words() {
        let e = |value, min, max| {
            QueryError::OutOfRange {
                model: "Book",
                field: "year".into(),
                value,
                min,
                max,
            }
            .to_string()
        };
        assert_eq!(
            e(3000, Some(1450), Some(2100)),
            "field `Book.year` value 3000 is not between 1450 and 2100"
        );
        assert_eq!(
            e(-6, Some(0), None),
            "field `Book.year` value -6 is below the minimum 0"
        );
        assert_eq!(
            e(9, None, Some(5)),
            "field `Book.year` value 9 is above the maximum 5"
        );
    }
}
