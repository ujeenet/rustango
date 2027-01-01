//! SQL writer & executor errors.

use super::schema_alias::SchemaAliasError;
use crate::core::QueryError;
#[cfg(all(any(feature = "admin", feature = "tenancy"), feature = "_dynmodels"))]
use std::cell::Cell;
#[cfg(all(any(feature = "admin", feature = "tenancy"), feature = "_dynmodels"))]
use std::sync::Arc;

/// One rule of a table in words, for the person whose row breaks it. Passed
/// with each request: a text that people type is never leaked.
#[cfg(feature = "_dynmodels")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleText {
    /// The constraint's name in the database.
    pub name: String,
    pub says: String,
    /// The columns it is about.
    pub columns: Vec<String>,
}

#[cfg(feature = "_dynmodels")]
impl RuleText {
    #[must_use]
    pub fn message(&self) -> String {
        format!("This breaks the rule {}.", self.says)
    }
}

/// Raised while lowering a `SelectQuery` to a parameterized statement.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SqlError {
    /// `Op::In` was used with something other than `SqlValue::List`.
    #[error("`Op::In` requires `SqlValue::List`")]
    InRequiresList,

    /// `Op::IsNull` was used with something other than `SqlValue::Bool`.
    #[error("`Op::IsNull` requires `SqlValue::Bool` (true = IS NULL, false = IS NOT NULL)")]
    IsNullRequiresBool,

    /// `Op::Between` requires `SqlValue::List` with exactly two elements `[lo, hi]`.
    #[error("`Op::Between` requires `SqlValue::List([lo, hi])` with exactly two elements")]
    BetweenRequiresTwoElementList,

    /// `Op::JsonHasKey` requires `SqlValue::String`.
    #[error("`Op::JsonHasKey` requires `SqlValue::String`")]
    JsonKeyRequiresString,

    /// `Op::JsonHasAnyKey` / `Op::JsonHasAllKeys` require `SqlValue::List` of strings.
    #[error("`Op::JsonHasAnyKey` / `Op::JsonHasAllKeys` require `SqlValue::List` of strings")]
    JsonKeysRequiresList,

    /// A [`crate::core::JsonAs`] `String`, `Number` or `Bool` path used
    /// outside a comparison, or compared with a value or op of another type.
    #[error("typed JSON path: {reason}")]
    #[non_exhaustive]
    TypedJsonPath { reason: &'static str },

    /// A total or group key whose arithmetic gives another result per backend.
    #[error("total or group key: {reason}")]
    #[non_exhaustive]
    Arithmetic { reason: &'static str },

    /// A [`bucket`](crate::core::funcs::bucket) over something it cannot cut.
    #[error("date bucket: {reason}")]
    #[non_exhaustive]
    DateBucket { reason: &'static str },

    /// `Op::JsonContains` / `Op::JsonContainedBy` require `SqlValue::Json`.
    #[error("`Op::JsonContains` / `Op::JsonContainedBy` require `SqlValue::Json`")]
    JsonOpRequiresJson,

    /// The array operators need a [`crate::core::SqlValue::Array`],
    /// which binds as one parameter. A `List` would expand to
    /// separate placeholders, which is the wrong shape.
    #[error(
        "`Op::ArrayContains` / `Op::ArrayContainedBy` / `Op::ArrayOverlap` require `SqlValue::Array`"
    )]
    ArrayOpRequiresArray,

    /// `BulkUpdateQuery` on a model with no primary key, so there is
    /// nothing to match rows on.
    #[error("bulk UPDATE requires a primary key on the model")]
    MissingPrimaryKey,

    /// A relation aggregate other than `COUNT` arrived with no
    /// target column. The builder always supplies one, so this
    /// catches a hand-built node.
    #[error("relation aggregate `{kind}` requires a target column")]
    #[non_exhaustive]
    RelAggregateMissingColumn { kind: &'static str },

    /// `Op::In` with an empty list. The writers no longer return it: an
    /// empty list now writes `1 = 0` (`NOT IN`: `1 = 1`).
    #[error("empty `IN` list is not supported")]
    EmptyInList,

    /// `InsertQuery` had no columns.
    #[error("INSERT requires at least one column")]
    EmptyInsert,

    /// A model's `schema` has no physical name here: see
    /// [`crate::sql::SchemaNames::physical`].
    #[error(transparent)]
    SchemaAlias(#[from] SchemaAliasError),

    /// `InsertQuery.columns.len() != InsertQuery.values.len()`.
    #[error("INSERT columns ({columns}) and values ({values}) length mismatch")]
    #[non_exhaustive]
    InsertShapeMismatch { columns: usize, values: usize },

    /// `UpdateQuery` had no assignments; `SET` needs at least one.
    #[error("UPDATE requires at least one assignment in `set`")]
    EmptyUpdateSet,

    /// `BulkInsertQuery` had no rows; return early instead.
    #[error("bulk INSERT requires at least one row")]
    EmptyBulkInsert,

    /// `bulk_insert` got rows that disagree on whether their
    /// `Auto<T>` PKs are set, but one statement needs one column
    /// list. Set every PK or none; for a mix, insert row by row.
    #[error("bulk INSERT requires every row's `Auto<T>` PKs to agree on Set vs Unset; mixed Set/Unset is not supported")]
    BulkAutoMixed,

    /// `bulk_insert` returned a different number of rows than it was
    /// given, checked before filling in the `Auto` fields.
    #[error("bulk INSERT RETURNING returned {actual} rows but {expected} were inserted")]
    #[non_exhaustive]
    BulkInsertReturningMismatch { expected: usize, actual: usize },

    /// An `Or` with no children, which would match nothing. It is
    /// rejected so the mistake shows up instead of an empty result.
    /// An empty `And` is fine: that means "no filters".
    #[error("`WhereExpr::Or` with an empty branch list matches no rows; was that intentional?")]
    EmptyOrBranch,

    /// An `Xor` with no children, which is always false. As with
    /// [`Self::EmptyOrBranch`], that is almost always a mistake.
    #[error("`WhereExpr::Xor` with an empty branch list matches no rows; was that intentional?")]
    EmptyXorBranch,

    /// A statement shape or setting this backend cannot run: `RETURNING`
    /// on MySQL, a multi-statement write on a raw executor, `set_config`.
    // Text kept from the operator variant it split from.
    #[error("operator `{feature}` is not supported by the `{dialect}` dialect")]
    #[non_exhaustive]
    FeatureNotSupportedInDialect {
        feature: &'static str,
        dialect: &'static str,
    },

    /// The active dialect cannot express this `ON CONFLICT` shape.
    /// MySQL, for one, has no target column list.
    #[error("ON CONFLICT shape `{shape}` is not supported by the `{dialect}` dialect")]
    #[non_exhaustive]
    ConflictNotSupportedInDialect {
        shape: &'static str,
        dialect: &'static str,
    },

    /// An operator or function this backend cannot write: the JSONB and
    /// full-text operators off Postgres, `BitXor` on SQLite.
    #[error("operator `{op}` is not supported by the `{dialect}` dialect")]
    #[non_exhaustive]
    OpNotSupportedInDialect {
        op: &'static str,
        dialect: &'static str,
    },

    /// A Postgres-only value (array, range, hstore, vector, geometry)
    /// bound on another backend, or a raw `List` bind on any backend.
    #[error("{value} values are not supported by the `{dialect}` dialect")]
    #[non_exhaustive]
    ValueNotSupportedInDialect {
        value: &'static str,
        dialect: &'static str,
    },

    /// An aggregate this backend lacks: a Postgres-only one such as
    /// `array_agg` elsewhere, or a statistical one on SQLite. Branch on
    /// `pool.dialect().name()` yourself.
    #[error("aggregate `{aggregate}` is not supported by the `{dialect}` dialect")]
    #[non_exhaustive]
    AggregateNotSupportedInDialect {
        aggregate: &'static str,
        dialect: &'static str,
    },

    /// A scalar function with the wrong number of arguments. The
    /// builders fix the count at compile time, so this catches a
    /// hand-built `Expr::Function` before the database sees it.
    #[error("function `{func}` expects {expected} arg(s), got {got}")]
    #[non_exhaustive]
    FunctionArityMismatch {
        func: &'static str,
        expected: &'static str,
        got: usize,
    },

    /// A `CASE` with no branches. SQL needs at least one `WHEN`, and
    /// [`crate::core::case()`] does not stop you building none.
    #[error("CASE expression must have at least one WHEN branch")]
    EmptyCaseBranches,

    /// A `CASE` branch with an empty predicate. An empty `And` means
    /// "no filter" at the top of an UPDATE, but inside a `WHEN` it
    /// would leave a hole that no backend parses.
    #[error("CASE WHEN branch condition must not be empty")]
    EmptyCaseWhenCondition,

    /// An `OuterRef` outside any subquery. It only means something
    /// inside a correlated subquery, where there is an enclosing
    /// query to resolve the column against.
    #[error(
        "`OuterRef(\"{column}\")` used outside of a subquery — \
         it can only appear inside Exists / NotExists / InSubquery / \
         Subquery wrappers that know the enclosing query's table"
    )]
    #[non_exhaustive]
    OuterRefOutsideSubquery { column: &'static str },

    /// An aggregate call where SQL does not allow one. Only
    /// `HAVING`, an aggregating query's SELECT list, and that
    /// query's `ORDER BY` accept them.
    ///
    /// Filter on an annotation alias instead, which
    /// `QuerySet::filter` routes to `HAVING`, or move the aggregate
    /// into the SELECT list.
    #[error(
        "`Expr::Aggregate(...)` used outside of an aggregate-accepting \
         SQL slot — aggregates may only appear in SELECT projection, \
         HAVING predicate, or ORDER BY of an aggregating query"
    )]
    AggregateOutsideAggregateContext,

    /// A JOIN with an empty `on` predicate, which would leave a hole
    /// after `ON`. [`Self::EmptyCaseWhenCondition`] for joins.
    #[error("JOIN `on` predicate must not be empty")]
    EmptyJoinOnCondition,

    /// A badly nested `AggregateExpr`, such as a `Coalesced` inside
    /// a `Coalesced`. The [`crate::core::aggregates`] builders never
    /// make one, so this catches hand-built IR. `wrapper` names the
    /// shape.
    #[error("nested aggregate wrapper `{wrapper}` is not supported")]
    #[non_exhaustive]
    NestedAggregateWrapper { wrapper: &'static str },

    /// A [`crate::core::JoinKind`] was used on a dialect that doesn't
    /// support it. Today: `Right` on SQLite, `Full` on
    /// SQLite + MySQL. Caller can either switch dialects, restructure
    /// the query (e.g. swap operands and use `Left` instead of `Right`,
    /// or emulate `Full` via two `Left`/`Right` joins UNION'd), or
    /// gate the feature behind a `cfg`-flag.
    #[error("`{kind} JOIN` is not supported by the `{dialect}` dialect")]
    #[non_exhaustive]
    JoinKindNotSupported {
        kind: &'static str,
        dialect: &'static str,
    },

    /// A `JOIN LATERAL (...)` was
    /// emitted against a dialect without `LATERAL` support. PostgreSQL
    /// and MySQL ≥ 8.0.14 support it; SQLite does not. Rewrite as a
    /// correlated subquery / window function, or use a non-lateral
    /// `join_sub` against a pre-aggregated derived table.
    #[error(
        "`JOIN LATERAL` is not supported by the `{dialect}` dialect (PostgreSQL / MySQL only)"
    )]
    #[non_exhaustive]
    LateralJoinNotSupported { dialect: &'static str },

    /// A deduplicating set operation (`UNION`, `INTERSECT`, `EXCEPT`) or a
    /// `DISTINCT` branch ordered by a column its projection leaves out:
    /// carrying the column through would change which rows count as equal.
    #[error(
        "ORDER BY `{column}` on a set operation that removes duplicates needs `{column}` \
         in the projection; select it, or combine with UNION ALL and no DISTINCT"
    )]
    #[non_exhaustive]
    SetOpOrderOutsideProjection { column: &'static str },

    /// An `IN` / `NOT IN` list, bound one key per bind, takes the statement
    /// past the bind cap. Run, it is [`ExecError::InListUnsplittable`].
    #[error("`{table}`: {keys} IN-list keys do not fit the {max} binds left")]
    #[non_exhaustive]
    InListUnsplittable {
        table: &'static str,
        keys: usize,
        max: usize,
    },
}

impl SqlError {
    /// For derive-generated code; not public API.
    #[doc(hidden)]
    #[must_use]
    pub fn __bulk_insert_returning_mismatch(expected: usize, actual: usize) -> Self {
        Self::BulkInsertReturningMismatch { expected, actual }
    }
}

/// Formats a driver error as sqlx 0.8 did: sqlx-postgres 0.9 appends
/// ` at line N` (a server source line) to database errors; only that suffix goes.
pub(crate) fn driver_message(e: &sqlx::Error) -> String {
    if let sqlx::Error::Database(db) = e {
        let (full, msg) = (db.to_string(), db.message());
        let pg_line = full
            .strip_prefix(msg)
            .and_then(|r| r.strip_prefix(" at line "))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if pg_line {
            return format!("error returned from database: {msg}");
        }
    }
    e.to_string()
}

/// `From<sqlx::Error>` for a variant shown with [`driver_message`]. Not `#[from]`:
/// that would make the sqlx error a `source()` and print its text twice.
macro_rules! from_driver {
    ($t:ty, $v:ident) => {
        impl From<$crate::sql::sqlx::Error> for $t {
            fn from(e: $crate::sql::sqlx::Error) -> Self {
                Self::$v(e)
            }
        }
    };
}
pub(crate) use from_driver;

/// [`RetryError`](crate::sql::RetryError) for a framework error: the variants
/// that hold an error with the trait, and the one that holds a raw sqlx error.
macro_rules! retry_error {
    ($t:ty, [$($v:ident),+] $(, driver $driver:ident)?) => {
        impl $crate::sql::RetryError for $t {
            fn exec_error(&self) -> Option<&$crate::sql::ExecError> {
                match self {
                    $(Self::$v(e) => $crate::sql::RetryError::exec_error(e),)+
                    _ => None,
                }
            }

            fn is_transient(&self) -> bool {
                match self {
                    $(Self::$v(e) => $crate::sql::RetryError::is_transient(e),)+
                    $(Self::$driver(e) => $crate::sql::is_transient_driver(e),)?
                    _ => false,
                }
            }

            fn __is_outage(&self) -> bool {
                match self {
                    $(Self::$v(e) => $crate::sql::RetryError::__is_outage(e),)+
                    $(Self::$driver(e) => $crate::sql::is_outage_driver(e),)?
                    _ => false,
                }
            }
        }
    };
}
pub(crate) use retry_error;

/// Raised while compiling, writing, or executing a query end-to-end.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExecError {
    #[error(transparent)]
    Query(#[from] QueryError),

    #[error(transparent)]
    Sql(SqlError),

    #[error("{}", driver_message(.0))]
    Driver(sqlx::Error),

    /// A temporary-table operation refused; see [`super::TempConn`].
    #[error(transparent)]
    TempTable(#[from] super::TempTableError),

    /// A write that cannot record its audit rows, refused on an audited
    /// model rather than run unaudited.
    #[error("`{table}` is audited: {reason}")]
    #[non_exhaustive]
    AuditUnsupported {
        table: &'static str,
        reason: &'static str,
    },

    /// An operation that cannot yet reach a table in another database or
    /// schema (`#[rustango(schema = "…")]`), refused rather than run
    /// against a same-named table in the connection's own database.
    #[error("`{operation}` is not supported on `{schema}.{table}`, a table outside the connection's database")]
    #[non_exhaustive]
    QualifiedTableUnsupported {
        operation: &'static str,
        schema: &'static str,
        table: &'static str,
    },

    /// A plain truncate refused: rows in another table still reference it
    /// under an FK whose `ON DELETE` does not let them go.
    #[error("cannot truncate `{table}`: other rows still reference it; use `truncate_cascade` to empty those tables too")]
    #[non_exhaustive]
    TruncateReferenced {
        table: &'static str,
        #[source]
        source: sqlx::Error,
    },

    /// The audit row for a write failed, so the write was rolled back.
    /// A server fault, even when the driver error inside is a rejection.
    #[error("`{table}` audit write failed")]
    #[non_exhaustive]
    AuditWrite {
        table: &'static str,
        #[source]
        source: Box<ExecError>,
    },

    /// An INSERT's database-generated PK could not be read back: a PK
    /// type the backend can't return, or a failed decode.
    #[error("cannot read the generated primary key `{table}.{column}`")]
    #[non_exhaustive]
    GeneratedPkUnreadable {
        table: &'static str,
        column: &'static str,
    },

    /// `upsert` on a Rust-filled primary key with a `unique_together`
    /// target, on a backend with no RETURNING: a conflict keeps the stored
    /// row's key, which it cannot report. Refused before the write.
    #[error(
        "upsert on `{table}` is refused: on a conflict the row keeps its stored `{column}`, \
         and this backend (MySQL) cannot return it, so the struct would hold a key no row has. \
         Nothing was written. Find the row by its unique fields and `save()` it, or `insert` \
         a new one; PostgreSQL and SQLite return the stored key"
    )]
    #[non_exhaustive]
    UpsertPkUnreadable {
        table: &'static str,
        column: &'static str,
    },

    /// A write keyed on the primary key of a row never saved.
    #[error("{}", super::auto::UnsavedRow { table: *table, column: *column })]
    #[non_exhaustive]
    UnsavedRow {
        table: &'static str,
        /// The key column read, `""` for the primary key.
        column: &'static str,
    },

    /// A pool query inside a migration data step: a step writes only
    /// through its own unit, never through the app's pools.
    #[error("a migration data step cannot use a pool; run SQL through the step's context")]
    InMigrationStep,

    /// `insert_returning` was called with an `InsertQuery` carrying no
    /// `RETURNING` columns. Use `insert` for those.
    #[error("`insert_returning` requires `query.returning` to be non-empty; use `insert` instead")]
    EmptyReturning,

    /// A nested `atomic()` or `lock()` found the transaction in use: a
    /// `TxGuard` still held, or two nested blocks at once (`join!`).
    #[error("atomic transaction in use: drop the `TxGuard` and run nested blocks one at a time")]
    NestedAtomic,

    /// The `atomic` transaction was rolled back: a savepoint failed, or a
    /// statement error ended it (PG error, MySQL deadlock). Nothing committed.
    #[error("the atomic transaction was rolled back after a failed statement")]
    AtomicAborted,

    /// The server ended the `atomic` transaction without a failed statement,
    /// e.g. a MySQL DDL / TRUNCATE / LOCK TABLES implicit commit. Writes before
    /// and after it may already be committed, so do not blindly retry.
    #[error("the server ended the atomic transaction early; some writes may be committed")]
    AtomicEndedEarly,

    /// A [`TxSetting`](crate::sql::TxSetting) name that is not a custom
    /// `prefix.name` of plain identifiers.
    #[error("transaction setting `{name}` must be a custom `prefix.name`")]
    #[non_exhaustive]
    InvalidTxSetting { name: String },

    /// Refused inside an `atomic` block on the same pool: it would take a
    /// second connection, or end the block's transaction.
    #[error("{op} is refused inside an atomic block on its pool: {reason}")]
    #[non_exhaustive]
    InAtomic {
        op: &'static str,
        reason: &'static str,
    },

    /// `ForeignKey::get` resolved a PK that didn't match any row in
    /// the target table. Means the parent was deleted under a
    /// non-CASCADE constraint, or the FK was constructed by hand with
    /// an out-of-band value.
    #[error("foreign-key target `{table}` has no row with primary key {pk}")]
    #[non_exhaustive]
    ForeignKeyTargetMissing {
        table: &'static str,
        /// Display-formatted PK value. `String` rather than `i64` so
        /// the variant covers UUID, String, and other non-integer
        /// `ForeignKey<T, K>` shapes — `K`'s `Into<SqlValue>` lowering
        /// drives the rendering in `ForeignKey::get_on`.
        pk: String,
    },

    /// Prefetch needs the parent column a child FK points at (`on`), and
    /// the parent's hand-written `HasPkValue` cannot read it.
    #[error("prefetch cannot read `{table}.{column}`, the column the child FK points at; derive `Model` for `{table}`")]
    #[non_exhaustive]
    PrefetchColumnUnreadable {
        table: &'static str,
        column: &'static str,
    },

    /// A named prefetch was asked to load rows of a model its relation
    /// does not point at.
    #[error("prefetch `{model}.{relation}` loads `{expected}` rows, not `{got}`")]
    #[non_exhaustive]
    PrefetchTargetMismatch {
        model: &'static str,
        relation: String,
        expected: &'static str,
        got: &'static str,
    },

    /// Used when traversing schema metadata to resolve a foreign key
    /// or build a `WHERE pk = …` filter — the target model declares
    /// no `#[rustango(primary_key)]` field. Programming error;
    /// surfaces only if a model deriving `Model` somehow lacks a PK.
    #[error("model `{table}` has no `#[rustango(primary_key)]` field — required for FK lookup")]
    #[non_exhaustive]
    MissingPrimaryKey { table: &'static str },

    /// A polymorphic relation (generic FK / generic M2M)
    /// needed the owning model's `content_type_id`, but no
    /// `rustango_content_types` row exists for `{table}`. Content types
    /// are normally auto-seeded at migrate time; run the contenttypes
    /// seed (or `migrate`) so the discriminator can be resolved.
    #[error("no content type registered for model `{table}` — seed `rustango_content_types` (run migrate)")]
    #[non_exhaustive]
    ContentTypeNotRegistered { table: &'static str },

    /// An M2M manager was used on a source with no primary key yet.
    #[error("m2m on `{through}` needs a saved source row; its primary key is unset")]
    #[non_exhaustive]
    M2mUnsavedSource { through: &'static str },

    /// An `IN` list needs more binds than are left and cannot be split:
    /// any `QuerySet` list, or a prefetch / `in_bulk` whose limit or offset
    /// would apply per batch or whose own binds fill the cap.
    #[error("`{table}`: {keys} IN-list keys do not fit the {max} binds left, and the query cannot be split")]
    #[non_exhaustive]
    InListUnsplittable {
        table: &'static str,
        keys: usize,
        max: usize,
    },
    /// `get_or_create` / `update_or_create` was called with a
    /// filter that matches more than one row, so there is no single
    /// object to return. Tighten the filter or use
    /// [`crate::query::QuerySet::first`] when ambiguity is
    /// acceptable.
    #[error("`{op}` filter matched {count} rows on `{table}`; expected at most 1")]
    #[non_exhaustive]
    MultipleRowsReturned {
        op: &'static str,
        table: &'static str,
        count: usize,
    },

    /// A find-or-create missed, but a soft-deleted row matches its lookup:
    /// creating would duplicate it or overwrite it, so nothing was written.
    #[error("`{op}` on `{table}`: a soft-deleted row matches; restore it, or look it up with `.with_trashed()`")]
    #[non_exhaustive]
    SoftDeleted {
        op: &'static str,
        table: &'static str,
    },
}
from_driver!(ExecError, Driver);

/// One refusal for an over-cap `IN` list, however the statement was built.
impl From<SqlError> for ExecError {
    fn from(e: SqlError) -> Self {
        match e {
            SqlError::InListUnsplittable { table, keys, max } => {
                Self::InListUnsplittable { table, keys, max }
            }
            e => Self::Sql(e),
        }
    }
}

impl From<SchemaAliasError> for ExecError {
    fn from(e: SchemaAliasError) -> Self {
        Self::Sql(SqlError::SchemaAlias(e))
    }
}

impl From<super::auto::UnsavedRow> for ExecError {
    fn from(e: super::auto::UnsavedRow) -> Self {
        Self::UnsavedRow {
            table: e.table,
            column: e.column,
        }
    }
}

/// The declared constraint a database refused a write on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    Unique,
    ForeignKey,
    NotNull,
    Check,
}

#[cfg(any(
    feature = "template_views",
    feature = "admin",
    feature = "tenancy",
    feature = "_dynmodels"
))]
impl Refusal {
    /// A plain message for the refused write; never the driver's text.
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::Unique => "A row with these values already exists.",
            Self::ForeignKey => "A related object it points to does not exist.",
            Self::NotNull => "A required value is missing.",
            Self::Check => "A value is outside what this table allows.",
        }
    }
}

/// The body of a 409 for a delete the database refused on an FK.
#[cfg(any(feature = "template_views", feature = "admin", feature = "tenancy"))]
pub(crate) const STILL_REFERENCED: &str =
    "This row is still referenced by other rows; delete or change those first.";

/// The column in a SQLite (`NOT NULL constraint failed: t.col`) or MySQL
/// (`Field 'x' doesn't have a default value`, `Column 'x' cannot be null`) message.
#[cfg(feature = "admin")]
fn not_null_column_in(msg: &str) -> Option<&str> {
    if let Some(rest) = msg.strip_prefix("NOT NULL constraint failed: ") {
        let name = rest.rsplit('.').next()?;
        return Some(name).filter(|n| !n.is_empty());
    }
    let rest = msg
        .strip_prefix("Field '")
        .or_else(|| msg.strip_prefix("Column '"))?;
    rest.split_once('\'')
        .map(|(c, _)| c)
        .filter(|c| !c.is_empty())
}

/// The key that refused a write, as the database names it.
#[cfg(feature = "admin")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ViolatedKey {
    /// SQLite names the columns.
    Columns(Vec<String>),
    /// PostgreSQL and MySQL name the constraint or index.
    Named(String),
    Primary,
}

/// The key in a SQLite (`UNIQUE constraint failed: t.a, t.b`, or `index 'x'`)
/// or MySQL (`Duplicate entry 'v' for key 't.x'`, no `t.` on MariaDB) message.
#[cfg(feature = "admin")]
fn violated_key_in(msg: &str) -> Option<ViolatedKey> {
    let bare = |s: &str| s.rsplit('.').next().unwrap_or(s).to_owned();
    if let Some(rest) = msg.strip_prefix("UNIQUE constraint failed: ") {
        return Some(match rest.strip_prefix("index '") {
            Some(name) => ViolatedKey::Named(name.trim_end_matches('\'').to_owned()),
            None => ViolatedKey::Columns(rest.split(", ").map(bare).collect()),
        });
    }
    // "... a foreign key constraint fails (`db`.`t`, CONSTRAINT `x` FOREIGN KEY ...)"
    if let Some(rest) = msg.strip_prefix("Cannot add or update a child row: ") {
        let name = rest.split_once("CONSTRAINT `")?.1.split('`').next()?;
        return Some(ViolatedKey::Named(name.to_owned()));
    }
    // The last one: the entry itself may hold the same words.
    let (_, key) = msg.rsplit_once(" for key '")?;
    match bare(key.trim_end_matches('\'')).as_str() {
        "PRIMARY" => Some(ViolatedKey::Primary),
        name => Some(ViolatedKey::Named(name.to_owned())),
    }
}

/// The check in a SQLite (`CHECK constraint failed: x`), MySQL (`Check
/// constraint 'x' is violated.`) or MariaDB (``CONSTRAINT `x` failed for …``) message.
#[cfg(feature = "_dynmodels")]
fn violated_check_in(msg: &str) -> Option<&str> {
    if let Some(name) = msg.strip_prefix("CHECK constraint failed: ") {
        return Some(name);
    }
    let (rest, end) = match msg.strip_prefix("Check constraint '") {
        Some(rest) => (rest, '\''),
        None => (msg.strip_prefix("CONSTRAINT `")?, '`'),
    };
    rest.split_once(end).map(|(name, _)| name)
}

impl ExecError {
    /// The one of `rules` that refused the write.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn broken_rule<'r>(&self, rules: &'r [RuleText]) -> Option<&'r RuleText> {
        if self.refusal() != Some(Refusal::Check) {
            return None;
        }
        let Self::Driver(sqlx::Error::Database(db)) = self else {
            return None;
        };
        let name = db
            .constraint()
            .or_else(|| violated_check_in(db.message()))?;
        rules.iter().find(|r| r.name == name)
    }

    /// Why the values of a row were refused, for people; `None` for any other
    /// error. `rules` are those of its table.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn refused_values(&self, rules: &[RuleText]) -> Option<String> {
        if !self.is_refused_value() {
            return None;
        }
        if let Some(rule) = self.broken_rule(rules) {
            return Some(rule.message());
        }
        let words = self.refusal().map(Refusal::message);
        Some(
            words
                .unwrap_or("A value does not fit its column.")
                .to_owned(),
        )
    }

    /// For derive-generated code; not public API.
    #[doc(hidden)]
    #[must_use]
    pub fn __missing_primary_key(table: &'static str) -> Self {
        Self::MissingPrimaryKey { table }
    }

    /// For derive-generated code; not public API.
    #[doc(hidden)]
    #[must_use]
    pub fn __audit_unsupported(table: &'static str, reason: &'static str) -> Self {
        Self::AuditUnsupported { table, reason }
    }

    pub(crate) fn qualified_table_unsupported(
        operation: &'static str,
        schema: &'static str,
        table: &'static str,
    ) -> Self {
        Self::QualifiedTableUnsupported {
            operation,
            schema,
            table,
        }
    }

    /// A delete refused because other rows still point at the row.
    #[cfg(any(
        feature = "template_views",
        feature = "admin",
        feature = "tenancy",
        feature = "_dynmodels"
    ))]
    pub(crate) fn is_still_referenced(&self) -> bool {
        self.refusal() == Some(Refusal::ForeignKey)
    }

    /// Which constraint refused the write, read from sqlx's `ErrorKind`.
    pub(crate) fn refusal(&self) -> Option<Refusal> {
        use sqlx::error::ErrorKind;
        let db = match self {
            Self::Driver(sqlx::Error::Database(db)) => db,
            Self::TruncateReferenced { .. } => return Some(Refusal::ForeignKey),
            _ => return None,
        };
        match db.kind() {
            ErrorKind::UniqueViolation => Some(Refusal::Unique),
            // SQLite reports a RESTRICT refusal as code 1811, which sqlx leaves unkinded.
            _ if super::executor::is_fk_refusal(db.as_ref()) => Some(Refusal::ForeignKey),
            ErrorKind::NotNullViolation => Some(Refusal::NotNull),
            ErrorKind::CheckViolation => Some(Refusal::Check),
            _ => None,
        }
    }

    /// The column a NOT NULL refusal names: PG reports it, SQLite and MySQL
    /// only in the message.
    #[cfg(feature = "admin")]
    pub(crate) fn not_null_column(&self) -> Option<String> {
        let Self::Driver(sqlx::Error::Database(db)) = self else {
            return None;
        };
        if db.kind() != sqlx::error::ErrorKind::NotNullViolation {
            return None;
        }
        #[cfg(feature = "postgres")]
        if let Some(pg) = db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>() {
            return pg.column().map(str::to_owned);
        }
        not_null_column_in(db.message()).map(str::to_owned)
    }

    /// The unique or foreign key a refusal names: PG reports it, MySQL only
    /// in the message, and SQLite never names a foreign key.
    #[cfg(feature = "admin")]
    pub(crate) fn violated_key(&self) -> Option<ViolatedKey> {
        let Self::Driver(sqlx::Error::Database(db)) = self else {
            return None;
        };
        match db.constraint() {
            Some(name) => Some(ViolatedKey::Named(name.to_owned())),
            None => violated_key_in(db.message()),
        }
    }

    /// The columns of the unique key that refused the write; empty when it is
    /// not one of `model`'s.
    #[cfg(feature = "admin")]
    pub(crate) fn clashing_columns(
        &self,
        model: &'static crate::core::ModelSchema,
    ) -> Vec<&'static str> {
        let pk = || model.primary_key().map(|f| f.column);
        match self.violated_key() {
            Some(ViolatedKey::Columns(names)) => {
                let known: Option<Vec<_>> = names
                    .iter()
                    .map(|c| model.field_by_column(c).map(|f| f.column))
                    .collect();
                known.unwrap_or_default()
            }
            Some(ViolatedKey::Primary) => pk().into_iter().collect(),
            Some(ViolatedKey::Named(name)) => {
                if let Some(index) = model.indexes.iter().find(|i| i.unique && i.name == name) {
                    return index.columns.to_vec();
                }
                // MySQL names an inline UNIQUE after its column.
                let of_field = model.fields.iter().find(|f| {
                    f.unique
                        && (f.column == name
                            || crate::migrate::ddl::unique_constraint_name(model.table, f.column)
                                == name)
                });
                match of_field {
                    Some(f) => vec![f.column],
                    None if name == format!("{}_pkey", model.table) => pk().into_iter().collect(),
                    None => Vec::new(),
                }
            }
            None => Vec::new(),
        }
    }

    /// A UNIQUE or primary-key violation, on any backend: answer 409
    /// "already taken" on a sign-up instead of matching driver errors.
    #[must_use]
    pub fn is_unique_violation(&self) -> bool {
        self.refusal() == Some(Refusal::Unique)
    }

    /// No row matched: `get`, `save` on a gone row, `fetch_one` on nothing.
    /// Use this instead of matching the driver's `RowNotFound`.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Driver(sqlx::Error::RowNotFound))
    }

    /// The database's own error code: SQLSTATE on PostgreSQL and MySQL,
    /// the extended result code on SQLite. `None` when no database answered.
    #[must_use]
    pub fn db_code(&self) -> Option<String> {
        let db = match self {
            Self::Driver(sqlx::Error::Database(db)) => db,
            Self::TruncateReferenced {
                source: sqlx::Error::Database(db),
                ..
            } => db,
            Self::AuditWrite { source, .. } => return source.db_code(),
            _ => return None,
        };
        db.code().map(std::borrow::Cow::into_owned)
    }

    /// The referencing table of an FK refusal, where the driver names it (PG).
    #[cfg(feature = "admin")]
    pub(crate) fn fk_referencing_table(&self) -> Option<&str> {
        let Self::Driver(sqlx::Error::Database(db)) = self else {
            return None;
        };
        db.table().filter(|_| db.is_foreign_key_violation())
    }

    /// A row came back but a column did not decode, such as a stored
    /// value no `TextEnum` variant names: the row's fault, not the database's.
    #[must_use]
    pub fn is_row_decode(&self) -> bool {
        matches!(
            self,
            Self::Driver(sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_))
        )
    }

    /// A statement names a column its table does not have.
    #[cfg(feature = "tenancy")]
    pub(crate) fn is_missing_column(&self) -> bool {
        let Self::Driver(sqlx::Error::Database(db)) = self else {
            return false;
        };
        // PG and MySQL SQLSTATEs; SQLite has one code for every error, so its text.
        matches!(db.code().as_deref(), Some("42703" | "42S22")) || sqlite_lacks_column(db.as_ref())
    }

    /// A statement names a table that does not exist.
    #[cfg(feature = "tenancy")]
    pub(crate) fn is_missing_table(&self) -> bool {
        let Self::Driver(sqlx::Error::Database(db)) = self else {
            return false;
        };
        // PG and MySQL SQLSTATEs; SQLite has one code for every error, so its text.
        matches!(db.code().as_deref(), Some("42P01" | "42S02")) || sqlite_lacks_table(db.as_ref())
    }

    /// The table or a column is not what the model was read as: a missing
    /// table or column, a value of another type, or a cell that does not decode.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn is_stale_schema(&self) -> bool {
        if self.is_row_decode()
            || matches!(
                self,
                Self::Driver(sqlx::Error::ColumnNotFound(_) | sqlx::Error::TypeNotFound { .. })
            )
        {
            return true;
        }
        let Self::Driver(sqlx::Error::Database(db)) = self else {
            return false;
        };
        // PG and MySQL SQLSTATEs; SQLite has one code for every error, so its text.
        matches!(
            db.code().as_deref(),
            Some("42P01" | "42703" | "42804" | "42S02" | "42S22")
        ) || (db.code().as_deref() == Some("0A000") && db.message().starts_with("cached plan"))
            || sqlite_lacks_table(db.as_ref())
            || sqlite_lacks_column(db.as_ref())
    }

    /// A cell did not decode because its column has another type by now, not
    /// because one row is wrong.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn is_other_type(&self) -> bool {
        matches!(
            self,
            Self::Driver(sqlx::Error::ColumnDecode { source, .. })
                if source.is::<super::executor::row_to_json::OtherType>()
        )
    }

    /// The driver's error that failed the transaction: the statement's own, or
    /// that of the audit row written with it.
    fn lost_to(&self) -> Option<&sqlx::Error> {
        match self {
            Self::Driver(e) => Some(e),
            Self::AuditWrite { source, .. } => source.lost_to(),
            _ => None,
        }
    }

    /// A deadlock the database broke by aborting this transaction:
    /// MySQL 1213, PG 40P01.
    pub(crate) fn is_deadlock(&self) -> bool {
        self.lost_to().is_some_and(is_deadlock_driver)
    }

    /// The database refused the values of a write: the data and constraint
    /// classes only, so a timeout or a full disk is not one.
    #[cfg(any(feature = "_axum", feature = "_dynmodels"))]
    pub(crate) fn is_refused_value(&self) -> bool {
        let Self::Driver(sqlx::Error::Database(db)) = self else {
            return false;
        };
        #[cfg(feature = "mysql")]
        if let Some(m) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
            return refused_value_mysql(m.number(), m.code());
        }
        #[cfg(feature = "sqlite")]
        if db.try_downcast_ref::<sqlx::sqlite::SqliteError>().is_some() {
            return sqlite_code(db.as_ref()).is_some_and(refused_value_sqlite);
        }
        db.code().as_deref().is_some_and(refused_value_sqlstate)
    }

    /// A lock another session holds: MySQL 1205 and 3572, PG 55P03.
    #[cfg(any(
        feature = "_axum",
        feature = "_dynmodels",
        feature = "auth_flows",
        feature = "jobs"
    ))]
    pub(crate) fn is_lock_wait(&self) -> bool {
        self.lost_to()
            .is_some_and(crate::migrate::lock_wait::is_lock_wait)
    }

    /// The login may not do this, on any backend (see [`is_permission_denied`]).
    #[cfg(any(feature = "tenancy", feature = "jobs-postgres"))]
    pub(crate) fn is_permission_denied(&self) -> bool {
        matches!(self, Self::Driver(sqlx::Error::Database(db)) if is_permission_denied(db.as_ref()))
    }

    /// A conflict a retry can win: a deadlock, a serialization failure
    /// (40001), a MySQL lock-wait timeout (1205), a row changed since a
    /// MariaDB snapshot (1020), `SQLITE_BUSY` or `SQLITE_LOCKED`, or no free
    /// pool connection. An audit row that lost one counts too. Repeat the
    /// whole transaction, not the one statement:
    /// [`atomic_retry`](crate::sql::atomic_retry) does.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        self.lost_to().is_some_and(is_transient_driver)
    }

    /// The database is away: a refused or lost connection, a server that
    /// stops or starts, or one without free connections. Not
    /// [`Self::is_transient`]: a commit whose answer got lost may have landed.
    pub(crate) fn is_outage(&self) -> bool {
        self.lost_to().is_some_and(is_outage_driver)
    }

    /// The database is busy or away: the same work can succeed a little later.
    #[cfg(any(feature = "admin", feature = "auth_flows", feature = "jobs"))]
    pub(crate) fn is_try_later(&self) -> bool {
        self.is_transient() || self.is_lock_wait() || self.is_outage()
    }
}

/// SQLite's words for a missing table, under the code of any error (1).
#[cfg(any(feature = "tenancy", feature = "_dynmodels"))]
fn sqlite_lacks_table(db: &dyn sqlx::error::DatabaseError) -> bool {
    db.code().as_deref() == Some("1") && db.message().starts_with("no such table")
}

/// The same for a missing column; an `INSERT` says `table t has no column named c`.
#[cfg(any(feature = "tenancy", feature = "_dynmodels"))]
fn sqlite_lacks_column(db: &dyn sqlx::error::DatabaseError) -> bool {
    let said = db.message();
    db.code().as_deref() == Some("1")
        && (said.starts_with("no such column")
            || (said.starts_with("table ") && said.contains(" has no column named ")))
}

/// [`ExecError::is_outage`] on the driver's error.
pub(crate) fn is_outage_driver(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::Io(_) | sqlx::Error::PoolClosed => true,
        // MySQL has SQLSTATEs of class 08 for these too. 08P01 is a
        // client's protocol fault.
        sqlx::Error::Database(db) => db.code().is_some_and(|c| {
            matches!(&*c, "57P01" | "57P02" | "57P03" | "53300")
                || (c.len() == 5 && c.starts_with("08") && c != "08P01")
        }),
        _ => false,
    }
}

/// [`ExecError::is_deadlock`] on the driver's error.
fn is_deadlock_driver(e: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db) = e else {
        return false;
    };
    #[cfg(feature = "mysql")]
    if db
        .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
        .is_some_and(|m| m.number() == 1213)
    {
        return true;
    }
    db.code().as_deref() == Some("40P01")
}

/// [`ExecError::is_transient`] on the driver's error.
pub(crate) fn is_transient_driver(e: &sqlx::Error) -> bool {
    if is_deadlock_driver(e) {
        return true;
    }
    let db = match e {
        sqlx::Error::PoolTimedOut => return true,
        sqlx::Error::Database(db) => db,
        _ => return false,
    };
    #[cfg(feature = "mysql")]
    if let Some(m) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return matches!(m.number(), 1205 | 1020);
    }
    #[cfg(feature = "sqlite")]
    if db.try_downcast_ref::<sqlx::sqlite::SqliteError>().is_some() {
        return sqlite_code(db.as_ref()).is_some_and(transient_sqlite);
    }
    db.code().as_deref() == Some("40001")
}

/// SQLite's extended result code.
#[cfg(feature = "sqlite")]
fn sqlite_code(db: &dyn sqlx::error::DatabaseError) -> Option<i32> {
    db.code()?.parse().ok()
}

/// Any extended code of BUSY (5) or LOCKED (6).
#[cfg(any(feature = "sqlite", test))]
const fn transient_sqlite(code: i32) -> bool {
    matches!(code & 0xff, 5 | 6)
}

/// SQLSTATE class 22 (data) or 23 (integrity), or a trigger's own PL/pgSQL
/// `RAISE EXCEPTION` (P0001).
#[cfg(any(feature = "_axum", feature = "_dynmodels", test))]
fn refused_value_sqlstate(state: &str) -> bool {
    state.starts_with("22") || state.starts_with("23") || state == "P0001"
}

/// The same classes, and those MySQL files under a general SQLSTATE: truncated
/// (1265), no default (1364), wrong value (1366), a trigger's `SIGNAL` (1644), CHECK (3819).
#[cfg(any(
    all(feature = "mysql", any(feature = "_axum", feature = "_dynmodels")),
    test
))]
fn refused_value_mysql(number: u16, state: Option<&str>) -> bool {
    matches!(number, 1265 | 1364 | 1366 | 1644 | 3819) || state.is_some_and(refused_value_sqlstate)
}

/// Any extended code of CONSTRAINT (19) or MISMATCH (20).
#[cfg(any(
    all(feature = "sqlite", any(feature = "_axum", feature = "_dynmodels")),
    test
))]
const fn refused_value_sqlite(code: i32) -> bool {
    matches!(code & 0xff, 19 | 20)
}

/// The one answer to "was this refused for want of rights": PG `42501`;
/// MySQL 1044 / 1142 / 1143 / 1227 / 1410 (database, table, column,
/// privilege, GRANT-created user); SQLite `PERM`, `READONLY` and `AUTH`.
pub(crate) fn is_permission_denied(d: &dyn sqlx::error::DatabaseError) -> bool {
    #[cfg(feature = "mysql")]
    if let Some(my) = d.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return permission_denied_mysql(my.number());
    }
    #[cfg(feature = "sqlite")]
    if d.try_downcast_ref::<sqlx::sqlite::SqliteError>().is_some() {
        return sqlite_code(d).is_some_and(permission_denied_sqlite);
    }
    d.code().as_deref() == Some("42501")
}

#[cfg(any(feature = "mysql", test))]
const fn permission_denied_mysql(number: u16) -> bool {
    matches!(number, 1044 | 1142 | 1143 | 1227 | 1410)
}

/// Any extended code of PERM (3), READONLY (8) or AUTH (23).
#[cfg(any(feature = "sqlite", test))]
const fn permission_denied_sqlite(code: i32) -> bool {
    matches!(code & 0xff, 3 | 8 | 23)
}

// =====================================================================
// Shared driver-error predicates
// =====================================================================
//
// MySQL has no `CREATE INDEX IF NOT EXISTS`, so idempotent DDL has to
// swallow the duplicate-name error. Callers use
// `crate::sql::is_mysql_dup_index_error`.

/// `true` when `e` is MySQL's `ER_DUP_KEYNAME` (1061) — raised by
/// `CREATE INDEX` against a name that already exists. MySQL has no
/// `CREATE INDEX IF NOT EXISTS`, so the idempotent ensure-table code
/// catches this error and continues.
///
/// On a build without the `mysql` cargo feature the predicate
/// returns `false` for every error — there's no MySQL driver
/// compiled in so this code path can't fire.
#[cfg(feature = "mysql")]
#[must_use]
pub fn is_mysql_dup_index_error(e: &crate::sql::sqlx::Error) -> bool {
    if let crate::sql::sqlx::Error::Database(db) = e {
        return db
            .try_downcast_ref::<crate::sql::sqlx::mysql::MySqlDatabaseError>()
            .is_some_and(|my| mysql_duplicate_decision(my.number()));
    }
    false
}

/// The decision, over the error *number*, so a test can reach it
/// without a driver error.
///
/// Numbers, not `SQLSTATE`s: `42000` is MySQL 8's catch-all for DDL
/// errors, including 1064 syntax error, 1071 key-too-long, 1072 unknown
/// key column and 1170 TEXT-in-index, which must not count as success.
/// Message text is not matched because MySQL localises it.
// Its only caller is `cfg(mysql)`, but the tests above it run on every
// backend, so compile it always rather than gate it.
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
#[must_use]
pub(crate) fn mysql_duplicate_decision(number: u16) -> bool {
    matches!(
        number,
        1050  // ER_TABLE_EXISTS_ERROR
        | 1061  // ER_DUP_KEYNAME
        | 1826 // ER_FK_DUP_NAME
    )
}

/// `cfg(not(mysql))` stub — see the documented variant above.
#[cfg(not(feature = "mysql"))]
#[must_use]
pub fn is_mysql_dup_index_error(_e: &crate::sql::sqlx::Error) -> bool {
    false
}

/// `true` when `e` is `SQLite` refusing to create a table or an index that
/// is already there. `SQLite` has no code for it, and never localises the text.
pub(crate) fn is_sqlite_dup_object_error(e: &sqlx::Error) -> bool {
    #[cfg(feature = "sqlite")]
    if let sqlx::Error::Database(db) = e {
        let sqlite = db.try_downcast_ref::<sqlx::sqlite::SqliteError>().is_some();
        return sqlite && db.message().ends_with(" already exists");
    }
    let _ = e;
    false
}

/// `true` when `e` is `PostgreSQL` losing a race to create an object that
/// another session created first.
///
/// `CREATE TABLE IF NOT EXISTS` and `CREATE INDEX IF NOT EXISTS` are
/// **not atomic** in `PostgreSQL`. Two sessions can both pass the
/// existence check and both try to insert the catalogue row; the loser
/// gets an error even though the object it asked for now exists. This
/// is documented Postgres behaviour, not a version quirk.
///
/// That is exactly what two processes starting together do — the
/// documented web + worker topology, where both call
/// `DatabaseJobQueue::ensure_table` at boot. Before this predicate
/// the loser's error propagated and killed the process; under a
/// container restart policy the only trace was a restart count.
///
/// Two SQLSTATEs, because the race has two shapes:
///
/// * `23505` — `unique_violation` on `pg_class_relname_nsp_index`,
///   raised by the concurrent `CREATE INDEX`. The constraint name is
///   checked as well as the code, so an ordinary unique violation in
///   application data is never swallowed.
/// * `42P07` — `duplicate_table` / `duplicate_object`, raised by the
///   concurrent `CREATE TABLE`.
///
/// On a build without the `postgres` feature the predicate returns
/// `false` for every error — there is no Postgres driver compiled in,
/// so this path cannot fire.
#[cfg(feature = "postgres")]
#[must_use]
pub fn is_pg_dup_object_error(e: &crate::sql::sqlx::Error) -> bool {
    if let crate::sql::sqlx::Error::Database(db) = e {
        return pg_dup_object_decision(db.code().as_deref(), &db.message());
    }
    false
}

/// The decision, separated from the driver type so it can be tested.
///
/// The predicate above needs a `sqlx::Error::Database`, which cannot be
/// constructed outside the driver — so a test of the *narrowing* had to
/// go through a live query, and the obvious one (`raw_execute_pool` with
/// a duplicate key) never reaches this code at all: `run_ddl_idempotent`
/// is the only caller. The narrowing was therefore untested, and
/// widening `23505` to `true` would have gone unnoticed.
///
/// Which catalogue indexes matter is not obvious, and getting it wrong
/// leaves half the race unfixed:
///
/// * `pg_class_relname_nsp_index` — the relation row. Raised by a racing
///   `CREATE INDEX IF NOT EXISTS`, and by `CREATE TABLE` for the table
///   itself.
/// * `pg_type_typname_nsp_index` — Postgres creates a composite **type**
///   for every table, so a racing `CREATE TABLE IF NOT EXISTS` can lose
///   on the type row instead of the relation row. Omitting this leaves
///   the table half of the race crashing exactly as before.
/// * `pg_namespace_nspname_index` — the schema row, for a racing
///   `CREATE SCHEMA IF NOT EXISTS`. Tenant provisioning in schema mode
///   issues one per tenant.
/// * `pg_extension_name_index` — the extension row, for a racing
///   `CREATE EXTENSION IF NOT EXISTS`.
///
/// Everything else under `23505` stays an error: a bare unique violation
/// is ordinary application data, and swallowing those would hide real
/// bugs — a worse failure than the one being fixed.
// Its only non-test caller is the Postgres error path, so a
// SQLite- or MySQL-only build sees it as dead. Kept compiled there
// anyway: the unit tests that pin these SQLSTATEs must run on every
// build, not only the one that can reach the caller.
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
pub(crate) fn pg_dup_object_decision(code: Option<&str>, message: &str) -> bool {
    match code {
        // duplicate_table / duplicate_object — the non-racing spelling
        // of "it already exists", which is the whole post-condition.
        Some("42P07" | "42710") => true,
        Some("23505") => [
            "pg_class_relname_nsp_index",
            "pg_type_typname_nsp_index",
            "pg_namespace_nspname_index",
            "pg_extension_name_index",
        ]
        .iter()
        .any(|idx| message.contains(idx)),
        _ => false,
    }
}

#[cfg(all(test, feature = "postgres"))]
mod pg_dup_object_tests {
    use super::pg_dup_object_decision as decide;

    /// Every shape the concurrent-DDL race actually produces.
    #[test]
    fn the_race_shapes_are_swallowed() {
        assert!(decide(
            Some("42P07"),
            "relation \"rustango_jobs\" already exists"
        ));
        assert!(decide(Some("42710"), "object already exists"));
        assert!(decide(
            Some("23505"),
            "duplicate key value violates unique constraint \
             \"pg_class_relname_nsp_index\""
        ));
        // The table half of the race, which the first version missed.
        assert!(
            decide(
                Some("23505"),
                "duplicate key value violates unique constraint \
                 \"pg_type_typname_nsp_index\""
            ),
            "a racing CREATE TABLE can lose on the composite-type row rather than \
             the relation row; missing it leaves half of the rows unhandled"
        );
        assert!(decide(
            Some("23505"),
            "duplicate key value violates unique constraint \
             \"pg_namespace_nspname_index\""
        ));
        assert!(decide(
            Some("23505"),
            "duplicate key value violates unique constraint \
             \"pg_extension_name_index\""
        ));
    }

    /// The narrowing. This is the assertion that was missing: flip the
    /// `23505` arm to an unconditional `true` and this fails.
    #[test]
    fn an_ordinary_unique_violation_is_not_swallowed() {
        assert!(
            !decide(
                Some("23505"),
                "duplicate key value violates unique constraint \"users_email_key\""
            ),
            "a unique violation on application data must stay an error — swallowing \
             it would hide real bugs, which is worse than the race being fixed"
        );
        assert!(!decide(Some("23503"), "foreign key violation"));
        assert!(!decide(Some("42P01"), "relation does not exist"));
        assert!(!decide(None, "pg_class_relname_nsp_index"));
    }
}

/// `cfg(not(postgres))` stub — see the documented variant above.
#[cfg(not(feature = "postgres"))]
#[must_use]
pub fn is_pg_dup_object_error(_e: &crate::sql::sqlx::Error) -> bool {
    false
}

#[cfg(all(feature = "_dynmodels", any(feature = "admin", feature = "tenancy")))]
tokio::task_local! {
    /// The rules of the runtime model a request serves, and whether the model
    /// is out of date.
    static SERVED: (Arc<[RuleText]>, Cell<bool>);
}

/// Run `fut`, which serves a runtime model with `rules`, and say whether it met an
/// error [`ExecError::is_stale_schema`].
#[cfg(all(feature = "_dynmodels", any(feature = "admin", feature = "tenancy")))]
pub(crate) async fn watch_stale<F: std::future::Future>(
    rules: Arc<[RuleText]>,
    fut: F,
) -> (F::Output, bool) {
    SERVED
        .scope((rules, Cell::new(false)), async {
            let out = fut.await;
            (out, SERVED.with(|(_, stale)| stale.get()))
        })
        .await
}

/// Record `e` for the [`watch_stale`] around this task; a no-op outside one.
#[cfg(feature = "_axum")]
pub(crate) fn note_stale(e: &ExecError) {
    #[cfg(all(feature = "_dynmodels", any(feature = "admin", feature = "tenancy")))]
    if e.is_stale_schema() {
        let _ = SERVED.try_with(|(_, stale)| stale.set(true));
    }
    let _ = e;
}

/// [`ExecError::broken_rule`] of the runtime model [`watch_stale`] serves.
#[cfg(all(feature = "_dynmodels", any(feature = "admin", feature = "tenancy")))]
pub(crate) fn broken_rule_here(e: &ExecError) -> Option<RuleText> {
    SERVED
        .try_with(|(rules, _)| e.broken_rule(rules).cloned())
        .ok()?
}

#[cfg(test)]
mod mysql_duplicate_tests {
    use super::mysql_duplicate_decision as decide;

    #[test]
    fn the_three_duplicate_numbers_are_swallowed() {
        assert!(decide(1050), "ER_TABLE_EXISTS_ERROR");
        assert!(decide(1061), "ER_DUP_KEYNAME");
        assert!(decide(1826), "ER_FK_DUP_NAME");
    }

    /// The regression this function exists to stop. Every one of these
    /// reports SQLSTATE `42000`, so the old predicate swallowed them
    /// and `run_ddl_idempotent` reported success for an index that was
    /// never created. Measured on MySQL 8.0.46.
    #[test]
    fn the_rest_of_sqlstate_42000_still_propagates() {
        assert!(!decide(1064), "syntax error");
        assert!(!decide(1071), "key too long");
        assert!(!decide(1072), "unknown column in key");
        assert!(!decide(1170), "BLOB/TEXT in key without a length");
        assert!(!decide(1062), "ER_DUP_ENTRY: the index genuinely failed");
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod refusal_tests {
    use super::{ExecError, Refusal};

    /// A RESTRICT child refuses a SQLite delete with code 1811, not as an FK kind.
    #[tokio::test]
    async fn a_sqlite_restrict_refusal_is_a_foreign_key_refusal() {
        // One connection: each `:memory:` connection is its own database.
        let pool = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for sql in [
            "PRAGMA foreign_keys = ON",
            "CREATE TABLE p (id INTEGER PRIMARY KEY)",
            "CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER REFERENCES p(id) ON DELETE RESTRICT)",
            "INSERT INTO p VALUES (1)",
            "INSERT INTO c VALUES (1, 1)",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        let err = sqlx::query("DELETE FROM p")
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(ExecError::Driver(err).refusal(), Some(Refusal::ForeignKey));
    }
}

#[cfg(all(test, feature = "admin"))]
mod not_null_column_tests {
    use super::not_null_column_in as col;

    #[test]
    fn names_the_column_from_sqlite_and_mysql_messages() {
        assert_eq!(col("NOT NULL constraint failed: posts.slug"), Some("slug"));
        assert_eq!(
            col("Field 'slug' doesn't have a default value"),
            Some("slug")
        );
        assert_eq!(col("Column 'slug' cannot be null"), Some("slug"));
        assert_eq!(col("UNIQUE constraint failed: posts.slug"), None);
        assert_eq!(col("NOT NULL constraint failed: "), None);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_sqlite_not_null_refusal_names_its_column() {
        let pool = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE posts (id INTEGER PRIMARY KEY, slug TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        let err = sqlx::query("INSERT INTO posts (id) VALUES (1)")
            .execute(&pool)
            .await
            .unwrap_err();
        let e = super::ExecError::Driver(err);
        assert_eq!(e.not_null_column().as_deref(), Some("slug"));
    }
}

#[cfg(test)]
mod driver_message_tests {
    use super::*;
    use std::error::Error as _;
    use std::{error, fmt};

    #[derive(Debug)]
    struct Fake;
    impl fmt::Display for Fake {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("violates foreign key constraint \"fk\" at line 2676")
        }
    }
    impl error::Error for Fake {}
    impl sqlx::error::DatabaseError for Fake {
        fn message(&self) -> &str {
            "violates foreign key constraint \"fk\""
        }
        fn as_error(&self) -> &(dyn error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::ForeignKeyViolation
        }
    }

    /// MySQL-style text: its code stays, nothing is stripped.
    #[derive(Debug)]
    struct FakeMy;
    impl fmt::Display for FakeMy {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("1093 (HY000): can't specify target table")
        }
    }
    impl error::Error for FakeMy {}
    impl sqlx::error::DatabaseError for FakeMy {
        fn message(&self) -> &str {
            "can't specify target table"
        }
        fn as_error(&self) -> &(dyn error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    #[test]
    fn other_database_errors_keep_their_text() {
        let e = ExecError::from(sqlx::Error::Database(Box::new(FakeMy)));
        assert!(e.to_string().contains("1093 (HY000)"), "{e}");
    }

    #[test]
    fn database_errors_drop_the_server_source_line() {
        let e = ExecError::from(sqlx::Error::Database(Box::new(Fake)));
        assert_eq!(
            e.to_string(),
            "error returned from database: violates foreign key constraint \"fk\""
        );
        assert!(
            e.source().is_none(),
            "the text is shown; a source would print it twice"
        );
        let m = crate::migrate::MigrateError::from(sqlx::Error::Database(Box::new(Fake)));
        assert!(!m.to_string().contains(" at line "));
    }

    #[test]
    fn other_driver_errors_keep_their_text() {
        assert_eq!(
            driver_message(&sqlx::Error::RowNotFound),
            sqlx::Error::RowNotFound.to_string()
        );
    }
}

#[cfg(test)]
mod error_class_tests {
    use super::{refused_value_mysql, refused_value_sqlite, refused_value_sqlstate, ExecError};

    /// A server fault is never the client's: codes no test server can raise
    /// on demand.
    #[test]
    fn only_data_and_constraint_codes_refuse_a_value() {
        for s in ["22001", "22P02", "23502", "23514", "P0001"] {
            assert!(refused_value_sqlstate(s), "{s}");
        }
        for s in ["57014", "53100", "57P01", "XX000", "42703"] {
            assert!(!refused_value_sqlstate(s), "{s}");
        }
        for (n, s) in [
            (1048, "23000"),
            (1062, "23000"),
            (1406, "22001"),
            (1452, "23000"),
            (1644, "45000"),
            (3819, "HY000"),
        ] {
            assert!(refused_value_mysql(n, Some(s)), "{n}");
        }
        for (n, s) in [(3024, "HY000"), (1054, "42S22"), (1021, "HY000")] {
            assert!(!refused_value_mysql(n, Some(s)), "{n}");
        }
        // CONSTRAINT_NOTNULL, CONSTRAINT_TRIGGER, MISMATCH.
        for c in [1299, 1811, 20] {
            assert!(refused_value_sqlite(c), "{c}");
        }
        // ERROR, IOERR_WRITE, FULL.
        for c in [1, 778, 13] {
            assert!(!refused_value_sqlite(c), "{c}");
        }
    }

    #[test]
    fn an_audit_row_fails_for_its_own_reason() {
        let audit = |e| ExecError::AuditWrite {
            table: "t",
            source: Box::new(ExecError::Driver(e)),
        };
        assert!(audit(sqlx::Error::PoolTimedOut).is_transient());
        let away = audit(sqlx::Error::PoolClosed);
        assert!(away.is_outage() && !away.is_transient());
        let bug = audit(sqlx::Error::RowNotFound);
        assert!(!bug.is_outage() && !bug.is_transient());
    }

    #[test]
    fn sqlite_busy_and_locked_can_be_tried_again() {
        // BUSY, BUSY_SNAPSHOT, LOCKED, LOCKED_SHAREDCACHE.
        for c in [5, 517, 6, 262] {
            assert!(super::transient_sqlite(c), "{c}");
        }
        assert!(!super::transient_sqlite(1));
    }
}

#[cfg(test)]
mod permission_denied_tests {
    use super::{permission_denied_mysql, permission_denied_sqlite};

    #[test]
    fn mysql_denials_are_the_access_numbers() {
        for n in [1044, 1142, 1143, 1227, 1410] {
            assert!(permission_denied_mysql(n), "{n}");
        }
        // 1045 bad password, 1146 no such table, 1049 no such database.
        for n in [1045, 1146, 1049, 1205] {
            assert!(!permission_denied_mysql(n), "{n}");
        }
    }

    #[test]
    fn sqlite_denials_include_extended_codes() {
        // PERM, READONLY, READONLY_DBMOVED (1032), AUTH.
        for c in [3, 8, 1032, 23] {
            assert!(permission_denied_sqlite(c), "{c}");
        }
        // BUSY, CANTOPEN, CONSTRAINT_UNIQUE (2067).
        for c in [5, 14, 2067] {
            assert!(!permission_denied_sqlite(c), "{c}");
        }
    }
}
