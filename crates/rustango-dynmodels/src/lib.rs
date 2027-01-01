//! Runtime models for rustango: models for tables known only at runtime,
//! reflected from the live catalog, or built from a spec checked against it.
//!
//! Shapes are interned as `&'static ModelSchema`, shared by content, under
//! a byte cap; the ORM then runs on them as on derived models.
//!
//! Guide: <https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md>
//!
//! The feature `tables` adds `TableEditor`, which makes and changes such tables:
//! <https://github.com/ujeenet/rustango/blob/main/docs/data-warehouse.md>

mod aggregate;
mod bulk;
mod check;
#[cfg(feature = "console")]
mod console;
mod error;
mod expr;
mod formula;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod hidden;
mod ident;
mod join;
mod links;
mod model;
mod named;
mod names;
mod or_create;
mod patch;
mod plan;
mod query;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod resolvers;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod router;
mod row;
mod saved;
mod spec;
#[cfg(feature = "tables")]
mod tables;
mod text;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod tuning;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod view;
mod write;

pub use aggregate::{aggregates, DynAggregate, DynAggregateBuilder, DynTotal};
pub use check::MAX_COLUMNS;
#[cfg(feature = "console")]
pub use console::Console;
pub use error::{CatalogFailure, DynModelError, SpecMismatchKind, TotalsError};
pub use expr::{DynCondition, DynExpr, DynMathOp, DynOp, DynValue, DynWhen};
pub use formula::{DynFunction, DynResult};
pub use ident::DynIdent;
pub use model::DynModel;
pub use named::{DynArg, DynFormula, DynFormulas};
pub use patch::DynPatch;
pub use plan::{plan, DynPlan, DynStep};
pub use query::DynQuerySet;
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use resolvers::{DynSpecSource, DynSpecs, DynTables, ViewHook};
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use router::{DynAccess, DynResolve, DynRouter, DynView};
pub use row::DynRow;
pub use saved::{DynJoin, DynOrder, DynOutput, DynQuerySpec, DynShown, DynSource};
pub use spec::{
    DynCheck, DynColumn, DynDecimal, DynDefault, DynIndex, DynIndexColumn, DynIndexMethod,
    DynModelSpec, DynOldRows, DynOnDelete, DynRef, DynType, ReflectOptions,
};
#[cfg(feature = "jobs")]
pub use tables::RefreshSummary;
#[cfg(feature = "tables")]
pub use tables::{
    refresh_summary, sync_migrations, CsvColumn, CsvExport, CsvImport, CsvPreview, CsvProblem,
    CsvReport, CsvRow, DataLoss, DynChange, DynImport, DynPreview, DynReader, DynRefresh,
    DynSavedFormula, DynState, DynTable, DynUpload, DynUploadState, TableEditor, TableRules,
    MIGRATIONS,
};
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use tuning::DynTuning;

#[cfg(test)]
mod aggregate_tests;
#[cfg(test)]
mod fixture;
#[cfg(test)]
mod formula_tests;
#[cfg(test)]
mod query_tests;
#[cfg(all(test, any(feature = "admin", feature = "tenancy")))]
mod router_tests;
#[cfg(test)]
mod rows_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod trash_tests;

/// Runs the examples of the README and of the agent cards.
#[cfg(all(
    doctest,
    feature = "sqlite",
    any(feature = "admin", feature = "tenancy")
))]
mod examples {
    #[cfg(feature = "console")]
    #[doc = include_str!("../README.md")]
    struct Readme;
    #[doc = include_str!("../../rustango/agents/dynamic-models.md")]
    struct AgentCard;
    #[cfg(feature = "tables")]
    #[doc = include_str!("../../rustango/agents/runtime-tables.md")]
    struct TablesCard;
}
