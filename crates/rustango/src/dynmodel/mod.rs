//! Models for tables known only at runtime: reflected from the live
//! catalog, or built from a spec that is checked against it.
//!
//! Shapes are interned as `&'static ModelSchema`, shared by content, under
//! a byte cap; the ORM then runs on them as on derived models.

mod error;
mod ident;
mod model;
mod spec;

pub use error::{CatalogFailure, DynModelError, SpecMismatchKind};
pub use ident::DynIdent;
pub use model::DynModel;
pub use spec::{DynColumn, DynModelSpec, DynType, ReflectOptions};

#[cfg(test)]
mod fixture;
#[cfg(test)]
mod tests;
