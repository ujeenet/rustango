//! A model's shape as data (it may come from a tenant's rows), and the
//! code-only options that adjust a reflected or specified model.

use std::collections::{BTreeMap, BTreeSet};

use super::check::invalid;
use super::expr::{DynCondition, DynExpr, DynValue};
use super::formula::DynResult;
use super::names::{self, MadeOf};
use super::saved::DynSource;
use super::{DynIdent, DynModelError};
use rustango::core::{FieldSchema, FieldType};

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

/// A table's declared shape. No schema or not-secret field: those are code
/// decisions ([`ReflectOptions`]).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynModelSpec {
    pub table: DynIdent,
    pub columns: Vec<DynColumn>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<DynIndex>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<DynCheck>,
    /// Rows with this empty date and time set are deleted: no read, view or
    /// refresh sees them unless it asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_delete: Option<DynIdent>,
    /// The database sets this date and time at every insert and update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touched: Option<DynIdent>,
    /// Where each row goes as it was, before an update or a delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_rows: Option<DynOldRows>,
    /// Where the rows of a view, a summary table or a table of old rows come
    /// from; a plain table has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DynSource>,
}

impl DynModelSpec {
    #[must_use]
    pub fn new(table: DynIdent, columns: Vec<DynColumn>) -> Self {
        Self {
            table,
            columns,
            indexes: Vec::new(),
            checks: Vec::new(),
            soft_delete: None,
            touched: None,
            old_rows: None,
            source: None,
        }
    }

    /// Mark deleted rows in `column`, a nullable `DateTime`: a delete sets it.
    #[must_use]
    pub fn soft_delete(mut self, column: DynIdent) -> Self {
        self.soft_delete = Some(column);
        self
    }

    /// Set `column` to the time of every insert and update. It is a `DateTime`
    /// that can be empty or starts as now.
    #[must_use]
    pub fn touched(mut self, column: DynIdent) -> Self {
        self.touched = Some(column);
        self
    }

    #[must_use]
    pub fn index(mut self, index: DynIndex) -> Self {
        self.indexes.push(index);
        self
    }

    #[must_use]
    pub fn check(mut self, check: DynCheck) -> Self {
        self.checks.push(check);
        self
    }

    /// Add a calculated column with the type `formula` gives, or give the
    /// calculated column `name` a new formula.
    ///
    /// # Errors
    /// [`DynModelError::InvalidSpec`]: the formula does not fit the columns, or
    /// `name` is a plain column.
    pub fn calculated(mut self, name: DynIdent, formula: DynExpr) -> Result<Self, DynModelError> {
        let is = formula.result(&self)?;
        let at = self.columns.iter().position(|c| c.name == name);
        let at = at.unwrap_or(self.columns.len());
        if self.columns.get(at).is_some_and(|c| c.generated.is_none()) {
            return Err(invalid(&self.table, format!("it has a column `{name}`")));
        }
        if at == self.columns.len() {
            self.columns.push(DynColumn::new(name, is.ty));
        }
        self.columns[at].generated = Some(formula);
        self.columns[at].take_result(is);
        Ok(self)
    }

    /// Give every calculated column the type its formula has now, after a
    /// change of the columns it reads.
    ///
    /// # Errors
    /// [`DynModelError::InvalidSpec`]: a formula does not fit any more.
    pub fn recalculate(mut self) -> Result<Self, DynModelError> {
        for i in 0..self.columns.len() {
            if let Some(formula) = &self.columns[i].generated {
                let is = formula.result(&self)?;
                self.columns[i].take_result(is);
            }
        }
        Ok(self)
    }

    /// The column named `name`.
    #[must_use]
    pub fn column(&self, name: &str) -> Option<&DynColumn> {
        self.columns.iter().find(|c| c.name.as_str() == name)
    }

    /// It has rows of its own only as the answer of its query.
    pub(crate) fn is_view(&self) -> bool {
        self.source.as_ref().is_some_and(DynSource::is_view)
    }

    /// Where its old rows go now.
    pub(crate) fn keeps(&self) -> Option<&DynOldRows> {
        self.old_rows.as_ref().filter(|k| !k.stopped)
    }

    /// Show `see` every part of every formula in it.
    #[cfg(feature = "tables")]
    pub(crate) fn each<'e>(&'e self, see: &mut dyn FnMut(&'e DynExpr)) {
        for e in self.columns.iter().filter_map(|c| c.generated.as_ref()) {
            e.each(see);
        }
        let only = self.indexes.iter().filter_map(|i| i.only.as_ref());
        for c in self.checks.iter().map(|c| &c.condition).chain(only) {
            c.each(see);
        }
        if let Some(q) = self.source.as_ref().and_then(DynSource::query) {
            q.each(see);
        }
    }

    #[cfg(feature = "tables")]
    pub(crate) fn each_mut(&mut self, see: &mut dyn FnMut(&mut DynExpr)) {
        for e in self.columns.iter_mut().filter_map(|c| c.generated.as_mut()) {
            e.each_mut(see);
        }
        let only = self.indexes.iter_mut().filter_map(|i| i.only.as_mut());
        for c in self.checks.iter_mut().map(|c| &mut c.condition).chain(only) {
            c.each_mut(see);
        }
        if let Some(q) = self.source.as_mut().and_then(DynSource::query_mut) {
            q.each_mut(see);
        }
    }

    /// The tables its columns point to; one may be there twice.
    #[cfg(feature = "console")]
    pub(crate) fn targets(&self) -> impl Iterator<Item = &str> {
        let links = self.columns.iter().filter_map(|c| c.references.as_ref());
        links.map(|r| r.table.as_str())
    }

    /// The first key column.
    #[must_use]
    pub fn key(&self) -> Option<&DynColumn> {
        self.columns.iter().find(|c| c.primary_key)
    }
}

/// Where a table keeps its old rows, from `TableEditor::keep_old_rows`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynOldRows {
    pub table: DynIdent,
    /// The name of each column there: a renamed column keeps its first one, and
    /// one that is not here gets a new one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub named: BTreeMap<DynIdent, DynIdent>,
    /// `TableEditor::stop_keeping` was called: the names are for a next time.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stopped: bool,
}

#[cfg(any(feature = "tables", feature = "admin", feature = "tenancy"))]
impl DynOldRows {
    /// The name of `column` there.
    pub(crate) fn place<'a>(&'a self, column: &'a DynIdent) -> &'a DynIdent {
        self.named.get(column).unwrap_or(column)
    }
}

#[cfg(feature = "tables")]
impl DynOldRows {
    pub(crate) fn new(table: DynIdent) -> Self {
        Self {
            table,
            named: BTreeMap::new(),
            stopped: false,
        }
    }

    /// Without the names of columns that are not in `columns`.
    pub(crate) fn only(mut self, columns: &[DynColumn]) -> Self {
        self.named
            .retain(|n, _| columns.iter().any(|c| c.name == *n));
        self
    }

    /// Follow a renamed column.
    pub(crate) fn rename_column(&mut self, from: &DynIdent, to: &DynIdent) {
        if let Some(place) = self.named.remove(from) {
            self.named.insert(to.clone(), place);
        }
    }
}

/// Digits of a decimal column, and how many of them come after the point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynDecimal {
    pub digits: u32,
    pub places: u32,
}

/// What a row does when the row it points to is deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynOnDelete {
    /// The delete is refused.
    Restrict,
    /// This row is deleted too.
    Cascade,
    /// The column becomes empty; it must be nullable.
    SetNull,
}

impl DynOnDelete {
    #[cfg_attr(not(feature = "tables"), allow(dead_code))]
    pub(crate) const fn sql(self) -> &'static str {
        match self {
            Self::Restrict => "RESTRICT",
            Self::Cascade => "CASCADE",
            Self::SetNull => "SET NULL",
        }
    }
}

/// A foreign key to the primary key of another runtime table. With `unique`
/// on its column it is a one-to-one relation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynRef {
    pub table: DynIdent,
    pub on_delete: DynOnDelete,
}

impl DynRef {
    #[must_use]
    pub fn new(table: DynIdent, on_delete: DynOnDelete) -> Self {
        Self { table, on_delete }
    }
}

/// What a column holds when an insert does not name it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynDefault {
    Value(DynValue),
    /// The time of the insert, for a `DateTime`.
    Now,
}

/// How an index is built. Only PostgreSQL has more than `Btree`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynIndexMethod {
    #[default]
    Btree,
    Hash,
    Gin,
    Gist,
    Brin,
}

impl DynIndexMethod {
    #[cfg_attr(not(feature = "tables"), allow(dead_code))]
    pub(crate) const fn sql(self) -> &'static str {
        match self {
            Self::Btree => "btree",
            Self::Hash => "hash",
            Self::Gin => "gin",
            Self::Gist => "gist",
            Self::Brin => "brin",
        }
    }
}

/// One column of an index.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynIndexColumn {
    pub name: DynIdent,
    /// Kept in the format; no database gets it yet, so it is refused.
    #[serde(default, skip_serializing_if = "is_false")]
    pub desc: bool,
}

/// An index over one or more columns.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynIndex {
    /// Unique among the names of its database, as PostgreSQL and SQLite want.
    pub name: DynIdent,
    pub columns: Vec<DynIndexColumn>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub unique: bool,
    #[serde(default, skip_serializing_if = "is_btree")]
    pub method: DynIndexMethod,
    /// Only the rows that match; not on MySQL and MariaDB.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub only: Option<DynCondition>,
    /// Columns kept in the index and not searched by; PostgreSQL only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<DynIdent>,
    /// Set when its name was made, not chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) made_of: Option<MadeOf>,
}

impl DynIndex {
    /// An index with a made name, which a rename of the table or a column changes.
    #[cfg_attr(not(feature = "console"), allow(dead_code))]
    pub(crate) fn on(
        spec: &DynModelSpec,
        columns: Vec<DynIdent>,
        taken: &dyn Fn(&str) -> bool,
    ) -> Self {
        let taken = |n: &str| taken(n) || spec.part_names().any(|p| p.as_str() == n);
        let name = names::made(&spec.table, &names::words_of(columns.iter()), &taken);
        let made_of = Some(MadeOf::Columns);
        Self {
            made_of,
            ..Self::new(name, columns)
        }
    }

    #[must_use]
    pub fn new(name: DynIdent, columns: Vec<DynIdent>) -> Self {
        let column = |name| DynIndexColumn { name, desc: false };
        Self {
            name,
            columns: columns.into_iter().map(column).collect(),
            unique: false,
            method: DynIndexMethod::Btree,
            only: None,
            include: Vec::new(),
            made_of: None,
        }
    }

    #[must_use]
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    #[must_use]
    pub fn method(mut self, method: DynIndexMethod) -> Self {
        self.method = method;
        self
    }

    /// Only the rows that match `condition`.
    #[must_use]
    pub fn only(mut self, condition: DynCondition) -> Self {
        self.only = Some(condition);
        self
    }

    #[must_use]
    pub fn include(mut self, columns: Vec<DynIdent>) -> Self {
        self.include = columns;
        self
    }
}

/// A rule the database checks on every write.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynCheck {
    pub name: DynIdent,
    pub condition: DynCondition,
    /// Set when its name was made, not chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) made_of: Option<MadeOf>,
}

impl DynCheck {
    #[must_use]
    pub fn new(name: DynIdent, condition: DynCondition) -> Self {
        Self {
            name,
            condition,
            made_of: None,
        }
    }

    /// The name a person gave it, when its own is made from that.
    pub(crate) fn label(&self) -> Option<String> {
        let Some(MadeOf::Words(words)) = &self.made_of else {
            return None;
        };
        let words = words.replace('_', " ");
        let (first, rest) = words.split_at(1);
        Some(first.to_uppercase() + rest)
    }

    /// A check with a name made of `words`, which a rename of the table changes.
    #[cfg_attr(not(feature = "console"), allow(dead_code))]
    pub(crate) fn named(
        spec: &DynModelSpec,
        words: &str,
        condition: DynCondition,
        taken: &dyn Fn(&str) -> bool,
    ) -> Self {
        let taken = |n: &str| taken(n) || spec.part_names().any(|p| p.as_str() == n);
        Self {
            made_of: Some(MadeOf::Words(words.to_owned())),
            ..Self::new(names::made(&spec.table, words, &taken), condition)
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference.
fn is_false(v: &bool) -> bool {
    !*v
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_btree(v: &DynIndexMethod) -> bool {
    *v == DynIndexMethod::Btree
}

/// One declared column; a live column it does not name is left out.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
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
    /// The server numbers it: only an `I32` or `I64` key.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub unique: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<DynDefault>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decimal: Option<DynDecimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<DynRef>,
    /// The only texts a form or REST write may give a `String`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// Checks a text must pass, by the names a model's `validators` takes:
    /// `email`, `url`, `slug` and so on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub validators: Vec<String>,
    /// The database calculates it from the other columns of the row; nobody
    /// writes it. Made by [`DynModelSpec::calculated`], which sets the type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<DynExpr>,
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
            auto: false,
            unique: false,
            default: None,
            decimal: None,
            references: None,
            choices: Vec::new(),
            validators: Vec::new(),
            generated: None,
        }
    }

    /// The usual key: an `I64` the server numbers.
    #[must_use]
    pub fn id(name: DynIdent) -> Self {
        Self::new(name, DynType::I64).primary_key().auto()
    }

    /// What a formula gives; empty when a part of it is.
    pub(crate) fn take_result(&mut self, is: DynResult) {
        self.ty = is.ty;
        self.max_length = is.max_length;
        self.decimal = is.decimal;
        self.nullable = true;
    }

    #[must_use]
    pub fn auto(mut self) -> Self {
        self.auto = true;
        self
    }

    #[must_use]
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    #[must_use]
    pub fn default(mut self, value: impl Into<DynValue>) -> Self {
        self.default = Some(DynDefault::Value(value.into()));
        self
    }

    /// Default to the time of the insert.
    #[must_use]
    pub fn default_now(mut self) -> Self {
        self.default = Some(DynDefault::Now);
        self
    }

    #[must_use]
    pub fn decimal(mut self, digits: u32, places: u32) -> Self {
        self.decimal = Some(DynDecimal { digits, places });
        self
    }

    /// `text`, as typed in a form, as a value of this column's type, for
    /// [`Self::default`] or a condition.
    ///
    /// # Errors
    /// [`DynModelError::Form`] or [`DynModelError::Query`] when the text does
    /// not fit the type.
    pub fn value_from_text(&self, text: &str) -> Result<DynValue, DynModelError> {
        let mut field = FieldSchema::new("value", "value", self.ty.field_type());
        field.max_length = self.max_length;
        let value = rustango::forms::parse_form_value(&field, Some(text))?;
        rustango::core::validate_value("spec", &field, &value)?;
        DynValue::of(value).ok_or(DynModelError::NotFilterable {
            field: self.name.to_string(),
        })
    }

    /// Point to the key of `table`; the column needs that key's type.
    #[must_use]
    pub fn references(mut self, table: DynIdent, on_delete: DynOnDelete) -> Self {
        self.references = Some(DynRef::new(table, on_delete));
        self
    }

    #[must_use]
    pub fn choices(mut self, choices: Vec<String>) -> Self {
        self.choices = choices;
        self
    }

    /// Take only a text that this check of the framework passes: `email`,
    /// `url`, `slug`, `phone_e164`, `hex_color`, `iso_date` and so on. It checks
    /// what is written from now on, not the rows that are there.
    #[must_use]
    pub fn validator(mut self, name: impl Into<String>) -> Self {
        self.validators.push(name.into());
        self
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
    pub(crate) audit: Audit,
}

/// Which writes are in the audit log, and with what.
#[derive(Debug, Clone, Default)]
pub(crate) enum Audit {
    #[default]
    Off,
    Columns(BTreeSet<String>),
    All,
}

impl Audit {
    /// The columns an entry keeps, none for all; `None` when it is off.
    pub(crate) fn columns(&self) -> Option<Vec<String>> {
        match self {
            Self::Off => None,
            Self::Columns(c) => Some(c.iter().cloned().collect()),
            Self::All => Some(Vec::new()),
        }
    }
}

impl ReflectOptions {
    /// Write every insert, update and delete of a row to the
    /// [audit log](rustango::orm::audit), with the values of these columns, in the
    /// transaction of the write. Of a secret it says only that it is set.
    /// It is off by default.
    ///
    /// ```
    /// # use rustango_dynmodels::ReflectOptions;
    /// let opts = ReflectOptions::default().audit(&["price", "stock"]);
    /// # let _ = opts;
    /// ```
    #[must_use]
    pub fn audit(mut self, cols: &[&str]) -> Self {
        let cols = cols.iter().map(|c| (*c).to_owned());
        match &mut self.audit {
            Audit::All => {}
            Audit::Columns(c) => c.extend(cols),
            // Without a name it stays off: an empty list is no choice.
            Audit::Off if cols.len() == 0 => {}
            Audit::Off => self.audit = Audit::Columns(cols.collect()),
        }
        self
    }

    /// [`Self::audit`] with every column.
    #[must_use]
    pub fn audit_all(mut self) -> Self {
        self.audit = Audit::All;
        self
    }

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

    /// What these options say about the columns `spec` has. A column that
    /// cannot mark a row as deleted is a plain one.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn fitting(mut self, spec: &DynModelSpec) -> Self {
        let has = |c: &String| spec.column(c).is_some();
        self.secret.retain(|c, _| has(c));
        self.skip.retain(has);
        self.read_only.retain(has);
        self.ty.retain(|c, _| has(c));
        let marks = |c: &DynColumn| c.nullable && c.ty == DynType::DateTime;
        self.soft_delete = self
            .soft_delete
            .filter(|c| spec.column(c).is_some_and(marks));
        self.audit = match self.audit {
            Audit::Columns(mut c) => {
                c.retain(has);
                // An empty list would mean all columns.
                Some(c)
                    .filter(|c| !c.is_empty())
                    .map_or(Audit::Off, Audit::Columns)
            }
            other => other,
        };
        self
    }

    /// [`Self::fitting`] for the answer of a query, which decided which rows
    /// count.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn for_answer(self, spec: &DynModelSpec) -> Self {
        let mut out = self.fitting(spec);
        out.soft_delete = None;
        // Nobody writes its rows one by one.
        out.audit = Audit::Off;
        out
    }

    /// They hide a column.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn hide_any(&self) -> bool {
        !self.skip.is_empty() || self.secret.values().any(|hidden| *hidden)
    }

    /// No page shows a column `name`: it is skipped, or marked as a secret.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn hides(&self, name: &str) -> bool {
        self.skip.contains(name) || self.secret.get(name) == Some(&true)
    }

    /// Every column the options name.
    pub(crate) fn named(&self) -> impl Iterator<Item = &str> {
        self.secret
            .keys()
            .chain(&self.skip)
            .chain(&self.read_only)
            .chain(self.soft_delete.iter())
            .chain(self.ty.keys())
            .chain(
                match &self.audit {
                    Audit::Columns(c) => Some(c),
                    Audit::Off | Audit::All => None,
                }
                .into_iter()
                .flatten(),
            )
            .map(String::as_str)
    }
}
