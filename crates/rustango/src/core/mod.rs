//! Core types for rustango.
//!
//! Light on purpose: no async, no database drivers, no proc-macros.
//! Anything the macro output and the runtime both name lives here.

// A new public enum here must be `#[non_exhaustive]`, so it can grow
// without a breaking release.
#![deny(clippy::exhaustive_enums)]

pub mod aggregates;
pub mod case;
pub(crate) mod column;
mod date_bucket;
#[cfg(feature = "email")]
pub(crate) mod email_address;
mod error;
mod expr;
mod field_type;
pub mod fts;
pub mod funcs;
mod identity;
pub(crate) mod intern;
pub mod joins;
pub(crate) mod query;
#[cfg(feature = "jobs-postgres")]
mod queue;
mod schema;
pub mod subquery;
pub(crate) mod table_policy;
pub mod text_enum;
mod validate;
mod value;
pub(crate) mod value_type;
pub mod window;

pub use case::{case, value, CaseBuilder};
#[doc(hidden)]
pub use column::OrderKey;
pub use column::{
    AggArg, Column, ColumnOf, ColumnRef, FkTarget, ForeignKeyOf, ForeignKeyValue, IntoModelExpr,
    IntoOrderBy, IntoWindowOrder, ModelExpr, Pk, RelatedField, TypedAssignment, TypedExpr,
    TypedFieldList, TypedFilter, TypedNullsOrder, TypedOrder, __ColumnGet, __FieldCol, __FieldKey,
    __PkKey,
};
pub use date_bucket::{Bucket, DateKind, WeekStart, Zone};
pub use error::{BoundedDmlReason, QueryError};
pub(crate) use expr::is_safe_json_key;
pub use expr::{BinOp, CaseBranch, Expr, JsonAs, JsonPathStep, ScalarFn, VectorMetric, F};
pub use field_type::{ArrayElem, FieldType, RangeElem};
pub use identity::{AgentId, UserId};
pub(crate) use query::aggregate_field;
pub use query::{
    escape_like, AggFunc, AggregateExpr, AggregateQuery, Assignment, BulkInsertQuery,
    BulkUpdateQuery, ColumnFilter, CompoundBranch, ConflictClause, CountQuery, CtFilter,
    DeleteQuery, DerivedSource, DistinctMode, Filter, GroupExpr, InsertQuery, InsertSelectQuery,
    Join, JoinKind, LockMode, NullsOrder, Op, OrderClause, OrderItem, RelAggKind, RelCorrelation,
    SearchClause, SelectQuery, SetOp, SubqueryJoin, UpdateQuery, WhereExpr, LIKE_ESCAPE_CHAR,
    LIKE_ESCAPE_CLAUSE,
};
#[cfg(feature = "jobs-postgres")]
pub(crate) use queue::{ClaimQuery, RowChange};
#[cfg(feature = "_dynmodels")]
pub(crate) use schema::is_framework_table;
#[cfg(feature = "admin")]
pub(crate) use schema::is_secret_field;
#[doc(hidden)]
pub use schema::widget_names as __widget_names;
#[cfg(all(test, feature = "admin"))]
pub(crate) use schema::WIDGETS;
pub(crate) use schema::{framework_table, is_temp_table_name};
pub use schema::{
    infer_app_label_from_module_path, AdminConfig, CheckConstraint, CompositeFkRelation,
    DecimalSpec, ExclusionConstraint, FieldCast, FieldSchema, Fieldset, GenericRelation,
    GenericReverseRelation, GlobalScope, IndexMethod, IndexSchema, ListSelectRelated, M2MRelation,
    Model, ModelEntry, ModelSchema, ModelScope, OnDeleteAction, PrepopulatedField, Relation,
    ReverseRelation, TableAccess, WriteKind,
};
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) use schema::{label_field, SECRET_SET};
#[doc(hidden)]
pub use schema::{
    m2m_through, str_eq, AdminConfigParts, FieldSchemaParts, GenericM2MEntry, ModelSchemaParts,
};
pub use text_enum::{TextEnum, UnknownVariant};
#[cfg(feature = "_dynmodels")]
pub(crate) use validate::named_validator;
#[doc(hidden)]
pub use validate::names as __validator_names;
pub use validate::validate_value;
pub use value::SqlValue;
#[doc(hidden)]
pub use value::__json_value;
pub use window::{FrameBoundary, FrameKind, WindowExpr, WindowFn, WindowFrame};

/// Re-exported so `#[derive(Model)]` output can name `inventory`
/// without each downstream crate depending on it directly.
#[doc(hidden)]
pub use inventory;

/// Returns the crate version. Used by the workspace smoke test.
#[must_use]
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// The longest identifier every backend takes (PG truncates at 63 bytes).
pub(crate) const MAX_IDENT: usize = 63;

/// An ASCII identifier: a letter or `_`, then letters, digits or `_`.
pub(crate) fn is_plain_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes.iter().copied().all(is_ident_byte)
}

/// A letter, digit or `_`: what follows an identifier's first byte.
pub(crate) fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Standalone validators — `validate_email`,
/// `validate_url`, `validate_slug`, `validate_min_length` /
/// `validate_max_length`, `validate_min_value` / `validate_max_value`.
/// See [`validators`].
pub mod validators;

/// Context that follows work off the request thread — see
/// [`task_context::TaskContext`]. `tokio::spawn` inherits no
/// `task_local!`, so deferred work starts with none of its caller's
/// ambient context unless it is carried deliberately.
pub mod task_context;

/// The wall clock in unix seconds; a broken clock fails expiry checks closed.
pub mod clock;

/// The tenant a request or query belongs to: [`tenant::Org`],
/// [`tenant::TenantSlug`], [`tenant::RequestTenant`].
#[cfg(feature = "tenancy")]
pub mod tenant;
