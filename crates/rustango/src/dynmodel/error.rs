//! Why a runtime model could not be built.

/// Why a [`DynModel`](super::DynModel) could not be built or used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DynModelError {
    /// Not a plain identifier of at most 63 bytes, or it holds `__`.
    #[error("invalid {what} name `{name}`")]
    InvalidName { what: &'static str, name: String },
    /// No such table where the pool looks.
    #[error("table `{table}` not found")]
    NotFound { table: String },
    /// A `#[derive(Model)]` owns the table.
    #[error("table `{table}` belongs to a registered model")]
    RegisteredTable { table: String },
    /// A framework, temporary, SQLite or junction table.
    #[error("table `{table}` is reserved")]
    ReservedTable { table: String },
    /// The live type has no field type the ORM carries.
    #[error("column `{column}` has type `{raw_type}`, which no field type carries")]
    UnsupportedType { column: String, raw_type: String },
    /// None or more than one primary key column.
    #[error("table `{table}` has no single-column primary key")]
    NoSinglePrimaryKey { table: String },
    /// A spec or an option disagrees with the live column.
    #[error("column `{column}`: {why}")]
    SpecMismatch {
        column: String,
        why: SpecMismatchKind,
    },
    /// An option names a column the model does not have.
    #[error("`{table}` has no column `{field}`")]
    UnknownField { table: String, field: String },
    /// The process's runtime-schema budget is spent; known shapes still serve.
    #[error("the runtime schema budget ({bytes} bytes) is spent")]
    InternLimit { bytes: usize },
    /// Reading the live catalog failed.
    #[error(transparent)]
    Catalog(CatalogFailure),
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
    Type { live: String },
    /// Declared nullability differs from the live column's.
    #[error("declared nullability differs from the live column (nullable: {live})")]
    Nullable { live: bool },
    /// The declared key is neither the live key nor a unique NOT NULL column.
    #[error("not the live primary key or a unique NOT NULL column")]
    PrimaryKey,
    /// Longer than the live column takes.
    #[error("longer than the live column ({live})")]
    MaxLength { live: u32 },
    /// A soft-delete column must be a nullable timestamp.
    #[error("a soft-delete column must be a nullable timestamp")]
    SoftDelete,
}

/// A catalog read failure; the driver detail stays in its text.
#[derive(Debug, thiserror::Error)]
#[error("catalog read: {0}")]
pub struct CatalogFailure(String);

impl From<crate::migrate::v2::catalog::CatalogError> for DynModelError {
    fn from(e: crate::migrate::v2::catalog::CatalogError) -> Self {
        Self::Catalog(CatalogFailure(e.0))
    }
}
