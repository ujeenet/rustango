//! Models for tables known only at runtime: reflected from the live
//! catalog, or built from a spec that is checked against it.
//!
//! Shapes are interned as `&'static ModelSchema`, shared by content, under
//! a byte cap; the ORM then runs on them as on derived models.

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
mod view;
mod write;

pub use error::{CatalogFailure, DynModelError, SpecMismatchKind};
pub use ident::DynIdent;
pub use model::DynModel;
pub use query::DynQuerySet;
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use resolvers::{DynSpecSource, DynSpecs, DynTables, ViewHook};
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use router::{DynAccess, DynResolve, DynRouter, DynView};
pub use row::DynRow;
pub use spec::{DynColumn, DynModelSpec, DynType, ReflectOptions};

#[cfg(test)]
mod fixture;
#[cfg(test)]
mod query_tests;
#[cfg(all(test, any(feature = "admin", feature = "tenancy")))]
mod router_tests;
#[cfg(test)]
mod tests;
