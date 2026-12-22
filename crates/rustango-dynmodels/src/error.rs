//! Why a runtime model could not be built.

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
    /// Reading the live catalog failed.
    #[error(transparent)]
    Catalog(CatalogFailure),
    /// JSON, binary and PG-only columns take no plain comparison or order.
    #[error("field `{field}` cannot be filtered or ordered on")]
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
    Form(#[from] rustango::forms::FormError),
    /// A shared alias schema is read-only: mark every column read-only.
    #[error("schema `{logical}` is shared; a model in it must be read-only")]
    #[non_exhaustive]
    SharedSchemaWrite { logical: String },
    /// The schema alias cannot be resolved here.
    #[error(transparent)]
    SchemaAlias(#[from] rustango::sql::SchemaAliasError),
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
    /// `search` narrows reads only.
    #[error("a delete cannot use `search`; filter instead")]
    SearchOnDelete,
    /// Building the query failed.
    #[error(transparent)]
    Query(#[from] rustango::core::QueryError),
    /// Running it failed.
    #[error(transparent)]
    Exec(#[from] rustango::sql::ExecError),
}

/// `atomic_retry` sees a conflict inside it.
impl rustango::sql::RetryError for DynModelError {
    fn exec_error(&self) -> Option<&rustango::sql::ExecError> {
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

/// A catalog read failure; the driver detail stays in its text.
#[derive(Debug, thiserror::Error)]
#[error("catalog read: {0}")]
pub struct CatalogFailure(String);

impl From<rustango::__dynmodels::CatalogError> for DynModelError {
    fn from(e: rustango::__dynmodels::CatalogError) -> Self {
        Self::Catalog(CatalogFailure(e.0))
    }
}
