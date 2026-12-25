//! Checks of a spec before any SQL.

use std::collections::BTreeSet;

use rustango::__dynmodels::{column_slots, named_validator};
use rustango::sql::DialectKind;

use super::expr::{DynExpr, DynValue};
use super::formula::{lower_condition, DynResult};
use super::ident::guard_table;
use super::spec::{DynColumn, DynDefault, DynIndex, DynIndexMethod, DynModelSpec, DynOnDelete};
use super::{DynIdent, DynModelError, DynSource, DynType};

/// The most columns of one table; each shape stays in memory for good.
pub const MAX_COLUMNS: usize = 50;
/// The most indexes and the most checks of one table.
const MAX_PARTS: usize = 20;
/// A longer `VARCHAR` passes MySQL's row size; leave the length unset.
pub(crate) const MAX_TEXT: u32 = 16_383;
/// `rust_decimal` holds no more digits.
pub(crate) const MAX_DIGITS: u32 = 28;
/// InnoDB's longest index key, in bytes.
const MYSQL_KEY_BYTES: u64 = 3072;

/// `why` this spec cannot be a table.
pub(crate) fn invalid(table: impl ToString, why: impl Into<String>) -> DynModelError {
    DynModelError::InvalidSpec {
        table: table.to_string(),
        why: why.into(),
    }
}

/// Lowercase only: MySQL and SQLite do not tell `A` from `a`, PostgreSQL does.
pub(crate) fn lowercase(name: &DynIdent) -> Result<(), String> {
    if name.as_str().bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(format!("`{name}` needs lowercase letters"));
    }
    Ok(())
}

/// Why a calculated column cannot read `c`.
pub(crate) fn not_in_formula(c: &DynColumn, kind: DialectKind) -> Option<&'static str> {
    Some(match &c.references {
        _ if c.generated.is_some() => "another calculated column",
        _ if c.auto => "the key, which has no number yet",
        _ if c.is_hidden() => "a secret column",
        Some(r) if kind == DialectKind::Mysql && r.on_delete != DynOnDelete::Restrict => {
            "a relation that a delete changes, which MySQL and MariaDB cannot follow"
        }
        _ => return None,
    })
}

impl DynColumn {
    /// Its formula names `column`.
    pub(crate) fn reads(&self, column: &str) -> bool {
        let formula = self.generated.as_ref();
        formula.is_some_and(|e| e.columns().iter().any(|n| n.as_str() == column))
    }

    /// Hidden from every read and never written: marked so, or named like one.
    pub(crate) fn is_hidden(&self) -> bool {
        self.secret || rustango::__dynmodels::is_credential_name(self.name.as_str())
    }

    /// Its validators are known ones, and its own texts pass them.
    pub(crate) fn check_validators(&self) -> Result<(), String> {
        if self.validators.is_empty() {
            return Ok(());
        }
        if self.ty != DynType::String || self.generated.is_some() {
            return Err(format!(
                "column `{}` has validators, which only a written text has",
                self.name
            ));
        }
        let default = match &self.default {
            Some(DynDefault::Value(DynValue::Text(s))) => Some(s.as_str()),
            _ => None,
        };
        let texts = self.choices.iter().map(String::as_str).chain(default);
        for name in &self.validators {
            for text in std::iter::once(None).chain(texts.clone().map(Some)) {
                match named_validator(name, text) {
                    Err(all) => {
                        return Err(format!(
                            "column `{}`: no validator is called `{name}`, only {all}",
                            self.name
                        ))
                    }
                    Ok((_, Some(why))) => {
                        return Err(format!(
                            "column `{}`: its own `{}` is refused: {why}",
                            self.name,
                            text.unwrap_or_default()
                        ))
                    }
                    Ok((_, None)) => {}
                }
            }
        }
        Ok(())
    }

    fn check(&self, kind: DialectKind) -> Result<(), String> {
        lowercase(&self.name)?;
        self.name.as_column().map_err(|e| e.to_string())?;
        let is = |why: &str| Err(format!("column `{}` {why}", self.name));
        if self.primary_key {
            self.check_key(kind)?;
        } else if self.auto {
            return is("cannot be numbered by the server: only the key can");
        }
        match (self.ty, self.max_length) {
            (_, None) => {}
            (DynType::String, Some(1..=MAX_TEXT)) => {}
            (DynType::String, Some(_)) => {
                return is("has a wrong length: use 1 to 16383, or leave it out for long text")
            }
            _ => return is("has a length, which only text has"),
        }
        match (self.ty, self.decimal) {
            (DynType::Decimal, Some(d))
                if (1..=MAX_DIGITS).contains(&d.digits) && d.places <= d.digits => {}
            (DynType::Decimal, Some(_)) => {
                return is("has wrong digits: 1 to 28, and no more places than digits")
            }
            (DynType::Decimal, None) => return is("is a decimal and needs its digits and places"),
            (_, Some(_)) => return is("has digits, which only a decimal has"),
            (_, None) => {}
        }
        if self.unique && matches!(self.ty, DynType::Json | DynType::Binary) {
            return is("has a type that cannot be unique");
        }
        if !self.choices.is_empty() {
            let fits = |c: &String| {
                !c.is_empty()
                    && self
                        .max_length
                        .is_none_or(|n| c.chars().count() <= n as usize)
            };
            if self.ty != DynType::String || !self.choices.iter().all(fits) {
                return is("has choices that are no text of its length");
            }
        }
        if let Some(d) = &self.default {
            self.check_default(d)?;
        }
        self.check_validators()?;
        if let Some(r) = &self.references {
            lowercase(&r.table)?;
            if self.primary_key || self.default.is_some() || self.is_hidden() {
                return is("points to a table, so it can be no key, hidden or have a default");
            }
            if r.on_delete == DynOnDelete::SetNull && !self.nullable {
                return is("is set empty on delete, so it must be nullable");
            }
        }
        if self.is_hidden() && !self.nullable && self.default.is_none() {
            return is(
                "is a secret, which no form writes, so it must be nullable or have a default",
            );
        }
        Ok(())
    }

    /// A formula reads plain columns of its own row, and gives the type of
    /// the column.
    fn check_formula(
        &self,
        formula: &DynExpr,
        spec: &DynModelSpec,
        kind: DialectKind,
    ) -> Result<(), String> {
        let is = |why: &str| Err(format!("column `{}` is calculated, {why}", self.name));
        if self.primary_key || self.unique || self.auto {
            return is("so it cannot be the key or unique: a unique index can do that");
        }
        if self.default.is_some() || self.references.is_some() || !self.choices.is_empty() {
            return is("so it has no default, relation or choices");
        }
        if self.is_hidden() || !self.nullable {
            return is("so it must be nullable and no secret");
        }
        for name in formula.columns() {
            let Some(c) = spec.column(name.as_str()) else {
                continue; // Typing says so.
            };
            if let Some(why) = not_in_formula(c, kind) {
                return is(&format!("and `{name}` is {why}"));
            }
        }
        let gives = formula
            .typed(spec)
            .map_err(|why| format!("the formula of `{}`: {why}", self.name))?;
        if gives != DynResult::of(self) {
            return is(&format!(
                "and its formula gives {gives}: call `recalculate`"
            ));
        }
        Ok(())
    }

    fn check_key(&self, kind: DialectKind) -> Result<(), String> {
        use DynType as T;
        let is = |why: &str| Err(format!("the key `{}` {why}", self.name));
        match self.ty {
            T::I16 | T::I32 | T::I64 | T::String => {}
            T::Uuid if kind != DialectKind::Sqlite => {}
            T::Uuid => return is("cannot be a UUID on SQLite"),
            _ => return is("needs a whole number, text or a UUID"),
        }
        if self.auto && !matches!(self.ty, T::I32 | T::I64) {
            return is("can be numbered by the server only as an I32 or I64");
        }
        if kind == DialectKind::Sqlite && !self.auto && self.ty != T::String {
            return is("is a whole number, which SQLite always numbers itself: mark it `auto`");
        }
        if self.ty == T::String && self.max_length.is_none() {
            return is("is text, so it needs a length");
        }
        if self.nullable || self.is_hidden() || self.default.is_some() || self.unique {
            return is("cannot be nullable, hidden, marked unique or have a default");
        }
        Ok(())
    }

    fn check_default(&self, default: &DynDefault) -> Result<(), String> {
        let ok = match default {
            DynDefault::Now => self.ty == DynType::DateTime,
            DynDefault::Value(v) => {
                let fits = match (v, self.max_length, self.decimal) {
                    (DynValue::Text(s), Some(n), _) => s.chars().count() <= n as usize,
                    (DynValue::Decimal(d), _, Some(size)) => {
                        let whole = d.trunc().abs().to_string();
                        let whole = whole.trim_start_matches('0').len();
                        d.normalize().scale() <= size.places
                            && whole <= (size.digits - size.places) as usize
                    }
                    _ => true,
                };
                let listed = match v {
                    DynValue::Text(s) if !self.choices.is_empty() => self.choices.contains(s),
                    _ => true,
                };
                fits && listed
                    && self.ty != DynType::Uuid
                    && v.as_type(self.ty.field_type()).is_some()
            }
        };
        if ok {
            Ok(())
        } else {
            Err(format!("the default of `{}` does not fit it", self.name))
        }
    }

    /// Bytes this column takes in an InnoDB index.
    fn key_bytes(&self) -> u64 {
        match (self.ty, self.max_length) {
            (DynType::String, Some(n)) => u64::from(n) * 4,
            (DynType::String, None) => u64::MAX / 100,
            (DynType::Uuid, _) => 36 * 4,
            _ => 16,
        }
    }
}

impl DynIndex {
    pub(crate) fn reads(&self, column: &str) -> bool {
        let named = self.columns.iter().map(|c| &c.name).chain(&self.include);
        named.into_iter().any(|n| n.as_str() == column)
            || self.only.as_ref().is_some_and(|c| c.reads(column))
    }

    fn check(&self, spec: &DynModelSpec, kind: DialectKind) -> Result<(), String> {
        lowercase(&self.name)?;
        let is = |why: &str| Err(format!("index `{}` {why}", self.name));
        let mut seen = BTreeSet::new();
        for name in self.columns.iter().map(|c| &c.name).chain(&self.include) {
            if spec.column(name.as_str()).is_none() {
                return is(&format!("names no column `{name}`"));
            }
            if !seen.insert(name) {
                return is(&format!("names `{name}` twice"));
            }
        }
        if self.columns.is_empty() {
            return is("has no columns");
        }
        if self.columns.iter().any(|c| c.desc) {
            return is("sorts a column down, which is not supported yet");
        }
        let types = || {
            self.columns
                .iter()
                .filter_map(|c| spec.column(c.name.as_str()))
        };
        let pg = kind == DialectKind::Postgres;
        if self.method != DynIndexMethod::Btree {
            if !pg {
                return is("has a method that only PostgreSQL has");
            }
            if self.unique {
                return is("is unique, which only a btree index can be");
            }
        }
        let json = types().any(|c| c.ty == DynType::Json);
        match self.method {
            DynIndexMethod::Gin if !types().all(|c| c.ty == DynType::Json) => {
                return is("is a gin index, which takes only JSON columns")
            }
            DynIndexMethod::Gist => return is("is a gist index, and no column type here has one"),
            DynIndexMethod::Hash if self.columns.len() > 1 => {
                return is("is a hash index, which takes one column")
            }
            DynIndexMethod::Gin => {}
            _ if json => return is("has a JSON column, which only a gin index takes"),
            _ => {}
        }
        if types().any(|c| c.ty == DynType::Binary) {
            return is("has a binary column");
        }
        if !self.include.is_empty() && !(pg && self.method == DynIndexMethod::Btree) {
            return is("keeps extra columns, which only a btree index on PostgreSQL can");
        }
        // The engine would drop the condition there, and a unique index would cover every row.
        if self.only.is_some() && kind == DialectKind::Mysql {
            return is("has a condition, which MySQL and MariaDB do not have");
        }
        if kind == DialectKind::Mysql
            && types().map(DynColumn::key_bytes).sum::<u64>() > MYSQL_KEY_BYTES
        {
            return is("is too long for MySQL: give its text columns a shorter length");
        }
        Ok(())
    }
}

impl DynModelSpec {
    /// Every rule that needs no database: names, types, defaults, indexes.
    ///
    /// # Errors
    /// The first broken one: [`DynModelError::InvalidSpec`], or as
    /// [`super::DynModel::from_spec`] for the table's name.
    pub fn validate(&self, kind: DialectKind) -> Result<(), DynModelError> {
        guard_table(&self.table)?;
        self.rules(kind).map_err(|why| invalid(&self.table, why))
    }

    fn rules(&self, kind: DialectKind) -> Result<(), String> {
        lowercase(&self.table)?;
        let places = column_slots();
        match self.source {
            // It also has the columns that are gone from its table.
            Some(DynSource::OldRows(_)) if self.columns.len() > places => {
                return Err(format!(
                    "it is full: old rows have {places} columns at most, and a dropped column \
                     keeps its own. Call `stop_keeping`, rename this table, and call \
                     `keep_old_rows` for a new one"
                ));
            }
            Some(DynSource::OldRows(_)) => {}
            _ if self.columns.len() > MAX_COLUMNS => {
                return Err(format!("more than {MAX_COLUMNS} columns"));
            }
            _ => {}
        }
        if self.indexes.len() > MAX_PARTS || self.checks.len() > MAX_PARTS {
            return Err(format!("more than {MAX_PARTS} indexes or checks"));
        }
        if self.columns.is_empty() {
            return Err("it has no columns: add a key column, such as `id`".to_owned());
        }
        match self.columns.iter().filter(|c| c.primary_key).count() {
            1 => {}
            // A view has one only when its rows are those of one table.
            0 if self.is_view() => {}
            0 => return Err("no column is the key: mark one, such as `id`".to_owned()),
            _ => return Err("more than one column is the key: mark only one".to_owned()),
        }
        let mut names = BTreeSet::new();
        for c in &self.columns {
            if !names.insert(&c.name) {
                return Err(format!("column `{}` is named twice", c.name));
            }
            // The table a view reads was checked for its own columns.
            if self.is_view() {
                lowercase(&c.name)?;
                continue;
            }
            c.check(kind)?;
            // Constraint names are `<table>_<column>_fkey`, and 63 bytes at most.
            let named = c.unique || c.references.is_some();
            if named && self.table.as_str().len() + c.name.as_str().len() > 57 {
                return Err(format!(
                    "the table's name and `{}` are too long together",
                    c.name
                ));
            }
            if c.unique && kind == DialectKind::Mysql && c.key_bytes() > MYSQL_KEY_BYTES {
                return Err(format!(
                    "`{}` is unique, so it needs a length of 768 or less",
                    c.name
                ));
            }
        }
        if let Some(name) = &self.soft_delete {
            let marks = |c: &&DynColumn| {
                c.name == *name
                    && c.nullable
                    && c.ty == DynType::DateTime
                    && c.default.is_none()
                    && c.generated.is_none()
            };
            if self.source.is_some() {
                return Err("its query says which rows it shows".to_owned());
            }
            if !self.columns.iter().any(|c| marks(&c)) {
                return Err(format!(
                    "`{name}` marks deleted rows, so it must be a DateTime that can be empty, without a default"
                ));
            }
        }
        if let Some(name) = &self.touched {
            let set = |c: &&DynColumn| {
                let starts = c.nullable || c.default == Some(DynDefault::Now);
                c.name == *name && c.ty == DynType::DateTime && c.generated.is_none() && starts
            };
            if self.soft_delete.as_ref() == Some(name) || !self.columns.iter().any(|c| set(&c)) {
                return Err(format!(
                    "`{name}` is set at each write, so it must be a DateTime of its own that can be empty or starts as now"
                ));
            }
        }
        if self.keeps().is_some() && kind == DialectKind::Mysql {
            // They run no trigger for it.
            let moved = |c: &&DynColumn| {
                let rule = c.references.as_ref().map(|r| r.on_delete);
                rule.is_some_and(|r| r != DynOnDelete::Restrict)
            };
            if let Some(c) = self.columns.iter().find(moved) {
                return Err(format!(
                    "MySQL and MariaDB keep no old row when a delete elsewhere changes this one: `{}` must refuse the delete",
                    c.name
                ));
            }
        }
        if self.touched.is_some() || self.keeps().is_some() {
            if self.source.is_some() {
                return Err("nobody writes to it, so nothing happens at a write".to_owned());
            }
            // Room for the names of the triggers.
            if self.table.as_str().len() > 50 {
                return Err(
                    "its name needs 50 letters or less for what happens at each write".to_owned(),
                );
            }
        }
        if self.is_view() && self.part_names().next().is_some() {
            return Err("a view has no indexes or checks".to_owned());
        }
        let mut names = BTreeSet::from([&self.table]);
        let taken = |n: &DynIdent| {
            let auto = |c: &DynColumn, end: &str| {
                *n.as_str() == format!("{}_{}_{end}", self.table, c.name)
            };
            self.columns
                .iter()
                .any(|c| auto(c, "key") || auto(c, "fkey"))
                || *n.as_str() == format!("{}_pkey", self.table)
        };
        for n in self.part_names() {
            if !names.insert(n) || taken(n) {
                return Err(format!("the name `{n}` is used twice"));
            }
        }
        for c in &self.columns {
            if let Some(formula) = &c.generated {
                c.check_formula(formula, self, kind)?;
            }
        }
        for ix in &self.indexes {
            ix.check(self, kind)?;
        }
        for c in &self.checks {
            lowercase(&c.name)?;
        }
        // Lowering finds a missing column, a wrong value and an empty list.
        let conditions = self.checks.iter().map(|c| (&c.name, &c.condition));
        let only = self
            .indexes
            .iter()
            .filter_map(|i| Some((&i.name, i.only.as_ref()?)));
        for (name, condition) in conditions.chain(only) {
            lower_condition(condition, &|j, n| self.source(j, n))
                .map_err(|why| format!("`{name}`: {why}"))?;
            if condition
                .columns()
                .iter()
                .any(|n| self.column(n.as_str()).is_some_and(DynColumn::is_hidden))
            {
                return Err(format!("`{name}` reads a secret column"));
            }
        }
        Ok(())
    }

    /// The names of its indexes and checks, which share one space.
    pub(crate) fn part_names(&self) -> impl Iterator<Item = &DynIdent> {
        let indexes = self.indexes.iter().map(|i| &i.name);
        indexes.chain(self.checks.iter().map(|c| &c.name))
    }

    /// What inside this table uses `column`: its indexes, checks and
    /// formulas. The one place that knows.
    #[must_use]
    pub fn uses_of_column(&self, column: &str) -> Vec<String> {
        let indexes = self.indexes.iter().filter(|i| i.reads(column));
        let checks = self.checks.iter().filter(|c| c.condition.reads(column));
        let formulas = self.columns.iter().filter(|c| c.reads(column));
        let touched = self.touched.iter().filter(|c| c.as_str() == column);
        let marks = self.soft_delete.iter().filter(|c| c.as_str() == column);
        indexes
            .map(|i| format!("index {}", i.name))
            .chain(checks.map(|c| format!("check {}", c.name)))
            .chain(formulas.map(|c| format!("calculated column {}", c.name)))
            .chain(marks.map(|_| "the soft delete".to_owned()))
            .chain(touched.map(|_| "the time of the last change".to_owned()))
            .collect()
    }
}
