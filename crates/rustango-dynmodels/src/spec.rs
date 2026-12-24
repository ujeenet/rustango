//! A model's shape as data (it may come from a tenant's rows), and the
//! code-only options that adjust a reflected or specified model.

use std::collections::{BTreeMap, BTreeSet};

use super::DynIdent;
use rustango::core::FieldType;

/// The portable field types a spec may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynType {
    I16,
    I32,
    I64,
    F32,
    F64,
    Bool,
    String,
    DateTime,
    Date,
    Time,
    Uuid,
    Json,
    Decimal,
    Binary,
}

impl DynType {
    #[must_use]
    pub const fn field_type(self) -> FieldType {
        match self {
            Self::I16 => FieldType::I16,
            Self::I32 => FieldType::I32,
            Self::I64 => FieldType::I64,
            Self::F32 => FieldType::F32,
            Self::F64 => FieldType::F64,
            Self::Bool => FieldType::Bool,
            Self::String => FieldType::String,
            Self::DateTime => FieldType::DateTime,
            Self::Date => FieldType::Date,
            Self::Time => FieldType::Time,
            Self::Uuid => FieldType::Uuid,
            Self::Json => FieldType::Json,
            Self::Decimal => FieldType::Decimal,
            Self::Binary => FieldType::Binary,
        }
    }
}

/// A table's declared shape. No schema, soft-delete or not-secret field:
/// those are code decisions ([`ReflectOptions`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynModelSpec {
    pub table: DynIdent,
    pub columns: Vec<DynColumn>,
}

impl DynModelSpec {
    #[must_use]
    pub fn new(table: DynIdent, columns: Vec<DynColumn>) -> Self {
        Self { table, columns }
    }
}

/// One declared column; a live column it does not name is left out.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynColumn {
    /// Without `__` ([`DynIdent::column`]).
    #[serde(deserialize_with = "column_name")]
    pub name: DynIdent,
    pub ty: DynType,
    pub nullable: bool,
    pub primary_key: bool,
    #[serde(default)]
    pub max_length: Option<u32>,
    /// Add-only: `true` hides the column; `false` keeps the name check.
    #[serde(default)]
    pub secret: bool,
}

fn column_name<'de, D: serde::Deserializer<'de>>(d: D) -> Result<DynIdent, D::Error> {
    let name = <String as serde::Deserialize>::deserialize(d)?;
    DynIdent::column(name).map_err(serde::de::Error::custom)
}

impl DynColumn {
    /// A NOT NULL, non-key, non-secret column.
    #[must_use]
    pub fn new(name: DynIdent, ty: DynType) -> Self {
        Self {
            name,
            ty,
            nullable: false,
            primary_key: false,
            max_length: None,
            secret: false,
        }
    }

    #[must_use]
    pub fn nullable(mut self) -> Self {
        self.nullable = true;
        self
    }

    #[must_use]
    pub fn primary_key(mut self) -> Self {
        self.primary_key = true;
        self
    }

    #[must_use]
    pub fn max_length(mut self, n: u32) -> Self {
        self.max_length = Some(n);
        self
    }

    #[must_use]
    pub fn secret(mut self) -> Self {
        self.secret = true;
        self
    }
}

/// Code-only adjustments; never built from request or tenant data.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ReflectOptions {
    pub(crate) secret: BTreeMap<String, bool>,
    pub(crate) skip: BTreeSet<String>,
    pub(crate) read_only: BTreeSet<String>,
    pub(crate) soft_delete: Option<String>,
    pub(crate) ty: BTreeMap<String, FieldType>,
    pub(crate) in_schema: Option<String>,
}

impl ReflectOptions {
    /// Hide these columns as credentials.
    #[must_use]
    pub fn secret(mut self, cols: &[&str]) -> Self {
        self.secret
            .extend(cols.iter().map(|c| ((*c).to_owned(), true)));
        self
    }

    /// Serve these columns although their names look like credentials.
    #[must_use]
    pub fn not_secret(mut self, cols: &[&str]) -> Self {
        self.secret
            .extend(cols.iter().map(|c| ((*c).to_owned(), false)));
        self
    }

    /// Leave these columns out of the model.
    #[must_use]
    pub fn skip(mut self, cols: &[&str]) -> Self {
        self.skip.extend(cols.iter().map(|c| (*c).to_owned()));
        self
    }

    /// Never write these columns.
    #[must_use]
    pub fn read_only(mut self, cols: &[&str]) -> Self {
        self.read_only.extend(cols.iter().map(|c| (*c).to_owned()));
        self
    }

    /// Rows with this nullable timestamp set are deleted.
    #[must_use]
    pub fn soft_delete(mut self, col: &str) -> Self {
        self.soft_delete = Some(col.to_owned());
        self
    }

    /// Read `col` as `ty`, when its live type can hold it.
    #[must_use]
    pub fn ty(mut self, col: &str, ty: FieldType) -> Self {
        self.ty.insert(col.to_owned(), ty);
        self
    }

    /// Read the table in the logical schema `logical`, as a model's
    /// `schema = "…"`; schema aliases give the physical one.
    #[must_use]
    pub fn in_schema(mut self, logical: &str) -> Self {
        self.in_schema = Some(logical.to_owned());
        self
    }

    /// Every column the options name.
    pub(crate) fn named(&self) -> impl Iterator<Item = &str> {
        self.secret
            .keys()
            .chain(&self.skip)
            .chain(&self.read_only)
            .chain(self.soft_delete.iter())
            .chain(self.ty.keys())
            .map(String::as_str)
    }
}
