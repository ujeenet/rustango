//! Why a runtime model could not be built.

use rustango::__dynmodels::CatalogError;
use rustango::core::QueryError;
use rustango::forms::FormError;
use rustango::sql::{ExecError, SchemaAliasError};

/// Why a [`DynModel`](super::DynModel) could not be built or used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DynModelError {
    /// Not a plain identifier of at most 63 bytes, or a column with `__`.
    #[error("invalid {what} name `{name}`")]
    #[non_exhaustive]
    InvalidName { what: &'static str, name: String },
    /// No such table where the pool looks.
    #[error("table `{table}` not found")]
    #[non_exhaustive]
    NotFound { table: String },
    /// A `#[derive(Model)]` owns the table.
    #[error("table `{table}` belongs to a registered model")]
    #[non_exhaustive]
    RegisteredTable { table: String },
    /// A framework, temporary, SQLite or junction table.
    #[error("table `{table}` is reserved")]
    #[non_exhaustive]
    ReservedTable { table: String },
    /// The live type has no field type the ORM carries.
    #[error("column `{column}` has type `{raw_type}`, which no field type carries")]
    #[non_exhaustive]
    UnsupportedType { column: String, raw_type: String },
    /// The primary key is missing or has more than one column, so no call
    /// can name one row.
    #[error("table `{table}` has no single-column primary key")]
    #[non_exhaustive]
    NoSinglePrimaryKey { table: String },
    /// A spec or an option disagrees with the live column.
    #[error("column `{column}`: {why}")]
    #[non_exhaustive]
    SpecMismatch {
        column: String,
        why: SpecMismatchKind,
    },
    /// An option names a column the model does not have.
    #[error("`{table}` has no column `{field}`")]
    #[non_exhaustive]
    UnknownField { table: String, field: String },
    /// The process's runtime-schema budget is spent; known shapes still serve.
    #[error("the runtime schema budget ({bytes} bytes) is spent")]
    #[non_exhaustive]
    InternLimit { bytes: usize },
    /// The tenant took its share of that budget: at most as much as is still
    /// free. Its known shapes and every other tenant go on.
    #[error(
        "this tenant's tables took {share} of the {bytes} bytes for table shapes, and one tenant \
         gets no more than is still free: its tables go on working as they are, a restart of the \
         server makes room for new shapes, and changing tables less often keeps it"
    )]
    #[non_exhaustive]
    TenantLimit { share: usize, bytes: usize },
    /// The person may not read a table or a column the query names.
    #[error("a query over `{table}`: {why}")]
    #[non_exhaustive]
    Forbidden { table: String, why: String },
    /// Reading the live catalog failed.
    #[error(transparent)]
    Catalog(CatalogFailure),
    /// JSON, binary and PG-only columns take no plain comparison, order or
    /// group, and some totals take only some types.
    #[error("field `{field}` has a type that cannot be filtered, ordered or totalled like this")]
    #[non_exhaustive]
    NotFilterable { field: String },
    /// A schema-mode tenant's pool that does not name its schema.
    #[error("tenant `{tenant}`'s pool does not name its schema")]
    #[non_exhaustive]
    UntaggedTenantPool { tenant: String },
    /// The pool or executor is not the one the model was read from.
    #[error("`{table}` was read from another pool")]
    #[non_exhaustive]
    WrongTarget { table: String },
    /// A write named credential columns; they are never written.
    #[error("`{table}`: credential fields {fields:?} are not written")]
    #[non_exhaustive]
    CredentialField { table: String, fields: Vec<String> },
    /// A value is missing or does not fit its column.
    #[error(transparent)]
    Form(Box<FormError>),
    /// A shared alias schema is read-only: mark every column read-only.
    #[error("schema `{logical}` is shared; a model in it must be read-only")]
    #[non_exhaustive]
    SharedSchemaWrite { logical: String },
    /// The schema alias cannot be resolved here.
    #[error(transparent)]
    SchemaAlias(Box<SchemaAliasError>),
    /// A JSON key path a view would refuse.
    #[error("JSON path `{path}`: {why}")]
    #[non_exhaustive]
    JsonPath { path: String, why: String },
    /// A column a view cannot page by with a cursor.
    #[error("cursor pages by `{field}`: {why}")]
    #[non_exhaustive]
    Cursor { field: String, why: String },
    /// A view whose access nobody decided, or that this build cannot check.
    #[error("{why}")]
    #[non_exhaustive]
    Undecided { why: String },
    /// The values break a rule of the table; `columns` are those it is about.
    #[error("{why}")]
    #[non_exhaustive]
    BrokenRule { columns: Vec<String>, why: String },
    /// The rows of a delete that others point to.
    #[error("rows of other tables point to a row of `{table}`: delete or change those first")]
    #[non_exhaustive]
    StillReferenced { table: String },
    /// The database does not have a rule of the spec, so nothing would keep it.
    #[error(
        "the database has no rule `{rule}` on `{table}`: add it there, or take it out of the spec"
    )]
    #[non_exhaustive]
    MissingRule { table: String, rule: String },
    /// `search` narrows reads only.
    #[error("an update or a delete cannot use `search`; filter instead")]
    SearchOnDelete,
    /// One row of many is wrong; none was written.
    #[error("row {row}: {why}")]
    #[non_exhaustive]
    Row { row: usize, why: Box<DynModelError> },
    /// The rows of a view or a summary table come from its query.
    #[error("`{table}` is made from a query: change the rows of the tables it reads")]
    #[non_exhaustive]
    ReadOnly { table: String },
    /// A refresh or a preview was stopped; nothing changed.
    #[error("the query of `{table}` took longer than {seconds} seconds")]
    #[non_exhaustive]
    TooSlow { table: String, seconds: u64 },
    /// Rows cannot be matched by these columns.
    #[error("`{table}`: {why}")]
    #[non_exhaustive]
    NotUnique { table: String, why: String },
    /// The key is one of a deleted row, which an update does not bring back.
    #[error("`{table}`: the row with this key is deleted; restore it first")]
    #[non_exhaustive]
    Deleted { table: String },
    /// `restore` or `force_delete` on a model without a soft-delete column.
    #[error("`{table}` has no soft-delete column, so it has no trash")]
    #[non_exhaustive]
    NoSoftDelete { table: String },
    /// A CSV file that cannot be read or written; `line` counts from 1.
    #[error("the CSV file, line {line}: {why}")]
    #[non_exhaustive]
    Csv { line: u64, why: String },
    /// Some rows of a CSV file are wrong, so none was saved.
    #[cfg(feature = "tables")]
    #[error("nothing was imported: {} rows are wrong{}", .0.refused, .0.first())]
    NotImported(Box<crate::CsvReport>),
    /// A join that follows no relation, or a name of one that is not joined.
    #[error("a query of `{table}`: {why}")]
    #[non_exhaustive]
    Join { table: String, why: String },
    /// Totals with a wrong alias, group, order key or `having`.
    #[error("totals of `{table}`: {why}")]
    #[non_exhaustive]
    Totals { table: String, why: TotalsError },
    /// [`Console::install`](crate::Console::install) ran twice in one process.
    #[cfg(feature = "console")]
    #[error("a console is installed already; one process has one")]
    ConsoleInstalled,
    /// A spec that no table can have; nothing ran.
    #[error("table `{table}`: {why}")]
    #[non_exhaustive]
    InvalidSpec { table: String, why: String },
    /// A text formula that does not read; `at` counts its letters from 1.
    #[error("the formula at letter {at}: {why}")]
    #[non_exhaustive]
    Formula { at: usize, why: String },
    /// The table's name does not start with the prefix of runtime tables.
    #[error("`{table}`: a table made at runtime is named `{prefix}…`")]
    #[non_exhaustive]
    Prefix { table: String, prefix: String },
    /// No login here may change tables: no tenant is known, or it is the
    /// registry's pool, or a schema tenant's own.
    #[error("cannot change tables here: {why}")]
    #[non_exhaustive]
    NoTarget { why: String },
    /// A table, view or index with this name is there.
    #[error("`{table}` exists")]
    #[non_exhaustive]
    Exists { table: String },
    /// A dropped table had this name, and the app's own permission source may
    /// still give rights to it: use another name.
    #[error("`{table}` was the name of a dropped table, and the app may still give rights to it")]
    #[non_exhaustive]
    NameUsedBefore { table: String },
    /// A migration or another change runs, or the table is in use.
    #[error("`{table}` is busy: try again")]
    #[non_exhaustive]
    Busy { table: String },
    /// The limit of tables, or of changes per day, is reached.
    #[error("the limit of {limit} {what} is reached")]
    #[non_exhaustive]
    Limit { what: &'static str, limit: u64 },
    /// The change ran in part, on a server that keeps each step. Not served
    /// until it is finished with `resume` or taken back with `undo`.
    #[error("the last change of `{table}` is not finished: {why}")]
    #[non_exhaustive]
    HalfDone { table: String, why: String },
    /// These steps may lose data, and the caller did not allow it.
    #[error("`{table}` may lose data: {}", steps.join(", "))]
    #[non_exhaustive]
    WouldLoseData { table: String, steps: Vec<String> },
    /// Something still uses the table or the column; nothing ran.
    #[error("`{what}` is used by {}", by.join(", "))]
    #[non_exhaustive]
    StillUsed { what: String, by: Vec<String> },
    /// Another table, view or summary table has an index or a rule of this name,
    /// or is called so; nothing ran.
    #[error("the name `{name}` is used by {by}")]
    #[non_exhaustive]
    NameTaken { name: String, by: String },
    /// The query of a view or a summary table would not fit the table after this
    /// change; nothing ran.
    #[error("`{table}`: {by} could not read it: {why}")]
    #[non_exhaustive]
    Breaks {
        table: String,
        by: String,
        why: String,
    },
    /// The query of a summary table made before reads a column that the options
    /// of the app hide now; its rows stay as they were.
    #[error("`{table}`: its question reads `{column}`, which the app hides now")]
    #[non_exhaustive]
    HiddenColumn { table: String, column: String },
    /// A summary table was refreshed while its rows were read in parts, so they
    /// do not fit together: read them again.
    #[error("`{table}` was refreshed while it was read: read it again")]
    #[non_exhaustive]
    Refreshed { table: String },
    /// The live table is not what its stored spec says; nothing ran.
    #[error("`{table}` was changed outside: {why}")]
    #[non_exhaustive]
    Drifted { table: String, why: String },
    /// The stored spec changed since the caller read it.
    #[error("`{table}` changed since you read it")]
    #[non_exhaustive]
    Stale { table: String },
    /// A newer version of this crate wrote the row; this one leaves it alone.
    #[error("`{table}` is stored in a format this version does not know")]
    #[non_exhaustive]
    UnknownFormat { table: String },
    /// The database refused the change; nothing stays of it.
    #[error("`{table}` was not changed: {why}")]
    #[non_exhaustive]
    Ddl { table: String, why: String },
    /// Building the query failed.
    #[error(transparent)]
    Query(Box<QueryError>),
    /// Running it failed.
    #[error(transparent)]
    Exec(Box<ExecError>),
}

/// The framework's errors are boxed, so a `Result` of this one stays small.
macro_rules! boxed {
    ($($variant:ident($inner:ty)),* $(,)?) => {$(
        impl From<$inner> for DynModelError {
            fn from(e: $inner) -> Self {
                Self::$variant(Box::new(e))
            }
        }
    )*};
}

boxed! {
    Form(FormError),
    SchemaAlias(SchemaAliasError),
    Query(QueryError),
    Exec(ExecError),
}

// Clippy warns at 128 bytes, in every app that returns it.
const _: () = assert!(std::mem::size_of::<DynModelError>() <= 96);

/// `atomic_retry` sees a conflict inside it.
impl rustango::sql::RetryError for DynModelError {
    fn exec_error(&self) -> Option<&ExecError> {
        match self {
            Self::Exec(e) => Some(e),
            _ => None,
        }
    }
}

impl DynModelError {
    /// A name no runtime model may serve, or no such table: over HTTP, one 404.
    #[must_use]
    pub fn is_unknown_table(&self) -> bool {
        matches!(
            self,
            Self::InvalidName { .. }
                | Self::NotFound { .. }
                | Self::RegisteredTable { .. }
                | Self::ReservedTable { .. }
        )
    }
}

impl DynModelError {
    /// The table is being changed, or changed after its model was read: load the
    /// model again, or answer 503. Nothing was written.
    #[must_use]
    pub fn table_changed(&self) -> bool {
        match self {
            Self::Busy { .. } | Self::HalfDone { .. } | Self::MissingRule { .. } => true,
            Self::SpecMismatch { why, .. } => why.is_drift(),
            Self::Exec(e) => rustango::__dynmodels::is_stale_table(e),
            Self::Row { why, .. } => why.table_changed(),
            _ => false,
        }
    }
}

/// How a spec or option disagrees with the live column.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SpecMismatchKind {
    /// The table has no such column.
    #[error("no such live column")]
    Missing,
    /// The spec names the column twice.
    #[error("named twice")]
    Duplicate,
    /// The live type cannot hold the declared one.
    #[error("the live type `{live}` cannot hold the declared type")]
    #[non_exhaustive]
    Type { live: String },
    /// Declared nullability differs from the live column's.
    #[error("declared nullability differs from the live column (nullable: {live})")]
    #[non_exhaustive]
    Nullable { live: bool },
    /// The declared key is neither the live key nor a unique NOT NULL column.
    #[error("not the live primary key or a unique NOT NULL column")]
    PrimaryKey,
    /// Longer than the live column takes.
    #[error("longer than the live column ({live})")]
    #[non_exhaustive]
    MaxLength { live: u32 },
    /// A spec row does not parse.
    #[error("the spec does not parse: {0}")]
    Spec(String),
    /// A soft-delete column must be a nullable, writable timestamp.
    #[error("a soft-delete column must be a nullable timestamp it can write")]
    SoftDelete,
    /// No lookup can match a key of this type on this backend.
    #[error("a key of this type cannot be matched on this backend")]
    KeyType,
}

impl SpecMismatchKind {
    /// The live table moved away from its spec.
    pub(crate) fn is_drift(&self) -> bool {
        use SpecMismatchKind as K;
        matches!(
            self,
            K::Missing | K::Type { .. } | K::Nullable { .. } | K::PrimaryKey | K::MaxLength { .. }
        )
    }
}

/// Why totals were refused when they were built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TotalsError {
    /// `values(&[])`.
    #[error("`values` needs at least one column; use `aggregate` for one total row")]
    NoGroupColumn,
    /// `distinct` before totals, which count rows.
    #[error("totals take no `distinct` before them: use `values` or `count_distinct`")]
    Distinct,
    /// No `annotate` call.
    #[error("nothing to count or sum: call `annotate`")]
    NoTotal,
    /// Two result columns with one name.
    #[error("the name `{name}` is used twice in the result")]
    #[non_exhaustive]
    DuplicateName { name: String },
    /// `order_by` takes only what is in the result.
    #[error("`order_by`: `{key}` is neither an alias nor a group column")]
    #[non_exhaustive]
    UnknownOrderKey { key: String },
    /// `having` takes only an alias; use `filter` for a column.
    #[error("`having`: no `annotate` made the alias `{alias}`")]
    #[non_exhaustive]
    UnknownAlias { alias: String },
    /// `having` with an operator or a value the total does not take.
    #[error("`having`: `{alias}` is a {total}, and {op:?} does not take this value")]
    #[non_exhaustive]
    Having {
        alias: String,
        op: rustango::core::Op,
        total: rustango::core::FieldType,
    },
}

/// A catalog read failure; the driver detail stays in its text.
#[derive(Debug, thiserror::Error)]
#[error("catalog read: {0}")]
pub struct CatalogFailure(String);

impl From<CatalogError> for DynModelError {
    fn from(e: CatalogError) -> Self {
        Self::Catalog(CatalogFailure(e.0))
    }
}
