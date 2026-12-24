//! Runtime models for rustango: models for tables known only at runtime,
//! reflected from the live catalog, or built from a spec checked against it.
//!
//! Shapes are interned as `&'static ModelSchema`, shared by content, under
//! a byte cap; the ORM then runs on them as on derived models.
//!
//! Guide: <https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md>

mod aggregate;
#[cfg(feature = "console")]
mod console;
mod error;
mod ident;
mod model;
mod query;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod resolvers;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod router;
mod row;
mod spec;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod tuning;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod view;
mod write;

pub use aggregate::{aggregates, DynAggregate, DynAggregateBuilder};
#[cfg(feature = "console")]
pub use console::Console;
pub use error::{CatalogFailure, DynModelError, SpecMismatchKind, TotalsError};
pub use ident::DynIdent;
pub use model::DynModel;
pub use query::DynQuerySet;
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use resolvers::{DynSpecSource, DynSpecs, DynTables, ViewHook};
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use router::{DynAccess, DynResolve, DynRouter, DynView};
pub use row::DynRow;
pub use spec::{DynColumn, DynModelSpec, DynType, ReflectOptions};
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use tuning::DynTuning;

#[cfg(test)]
mod aggregate_tests;
#[cfg(test)]
mod fixture;
#[cfg(test)]
mod query_tests;
#[cfg(all(test, any(feature = "admin", feature = "tenancy")))]
mod router_tests;
#[cfg(test)]
mod tests;

/// Runs the examples of the README and of the agent card.
#[cfg(all(
    doctest,
    feature = "sqlite",
    any(feature = "admin", feature = "tenancy")
))]
mod examples {
    #[doc = include_str!("../README.md")]
    struct Readme;
    #[doc = include_str!("../../rustango/agents/dynamic-models.md")]
    struct AgentCard;
}
