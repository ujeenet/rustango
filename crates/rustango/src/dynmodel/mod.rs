//! Models for tables known only at runtime: reflected from the live
//! catalog, or built from a spec that is checked against it.
//!
//! Shapes are interned as `&'static ModelSchema`, shared by content, under
//! a byte cap; the ORM then runs on them as on derived models.

#[cfg(test)]
mod fixture;
