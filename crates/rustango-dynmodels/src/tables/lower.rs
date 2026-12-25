//! Steps as the migration engine's own changes, and a live table against its
//! spec. A step that already ran is left out, so a change can run twice.

use rustango::__dynmodels::{
    column_slot, fk_constraint_name, unique_constraint_name, DdlTarget, Found, LiveColumn,
    LiveIndex, LiveTable, TableChange,
};
use rustango::core::{DecimalSpec, Expr, FieldType};
use rustango::migrate::{IndexSnapshot, SchemaChange, SchemaSnapshot};
use rustango::sql::DialectKind;
use serde_json::{json, Value};

use crate::check::invalid;
use crate::formula::{lower, lower_condition, Source};
use crate::spec::{DynColumn, DynDefault, DynIndex, DynModelSpec, DynOnDelete};
use crate::{DynCheck, DynCondition, DynExpr, DynIdent, DynModelError, DynStep, DynType};

/// Turns specs and steps into the engine's snapshots and changes.
pub(super) struct Lower<'a> {
    pub(super) target: &'a DdlTarget,
    /// The key column of each table a relation points to.
    pub(super) keys: &'a (dyn Fn(&str) -> Option<String> + Sync),
}

impl Lower<'_> {
    /// `steps` from `old` to `new` that `live`, the table now, still needs.
    pub(super) fn change(
        &self,
        old: Option<&DynModelSpec>,
        new: Option<&DynModelSpec>,
        steps: &[DynStep],
        live: Option<&LiveTable>,
    ) -> Result<TableChange, DynModelError> {
        let after = self.snapshot(new)?;
        let mut changes = Vec::new();
        for step in steps {
            // A summary table with a new query is dropped first.
            let again = *step == DynStep::CreateTable && steps.contains(&DynStep::DropTable);
            let live = live.filter(|_| !again);
            self.step(step, steps, old, new, live, &after, &mut changes)?;
        }
        if let (Some(old), Some(new), Some(live)) = (old, new, live) {
            let kind = self.target.kind();
            for (column, has) in old_constraints(live, old, new, kind) {
                let (table, column) = (new.table.to_string(), column.to_string());
                match has {
                    // MySQL adds the relation of the column again with it.
                    Constraint::Unique => {
                        for unique in [false, true] {
                            changes.push(SchemaChange::AlterColumnUnique {
                                table: table.clone(),
                                column: column.clone(),
                                unique,
                            });
                        }
                    }
                    Constraint::Relation(on_delete) => {
                        changes.push(SchemaChange::AlterFkOnDelete {
                            table,
                            column,
                            from: None,
                            to: Some(on_delete.sql().to_owned()),
                        });
                    }
                }
            }
        }
        // MySQL adds a relation after its column: a crash between leaves none.
        if let (Some(new), Some(live)) = (new, live) {
            for c in &new.columns {
                let Some(r) = &c.references else { continue };
                let has = live.fks.iter().any(|fk| fk.columns == [c.name.as_str()]);
                let there = live.columns.iter().any(|l| l.name == c.name.as_str());
                if !has && there && !steps.contains(&DynStep::ChangeOnDelete(c.name.clone())) {
                    changes.push(SchemaChange::AlterFkOnDelete {
                        table: new.table.to_string(),
                        column: c.name.to_string(),
                        from: None,
                        to: Some(r.on_delete.sql().to_owned()),
                    });
                }
            }
        }
        Ok(TableChange {
            before: self.snapshot(old)?,
            after,
            changes,
            ..TableChange::default()
        })
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)] // One arm per step.
    fn step(
        &self,
        step: &DynStep,
        all: &[DynStep],
        old: Option<&DynModelSpec>,
        new: Option<&DynModelSpec>,
        live: Option<&LiveTable>,
        after: &SchemaSnapshot,
        out: &mut Vec<SchemaChange>,
    ) -> Result<(), DynModelError> {
        use SchemaChange as SC;
        let spec = new.or(old).expect("a change has a spec");
        let table = spec.table.to_string();
        let live_col =
            |name: &DynIdent| live.and_then(|t| t.columns.iter().find(|c| c.name == name.as_str()));
        let col = |name: &DynIdent| {
            spec.column(name.as_str())
                .ok_or_else(|| invalid(&spec.table, format!("no column `{name}`")))
        };
        let has_index = |name: &str| live.is_some_and(|t| t.indexes.iter().any(|i| i.name == name));
        let has_check = |name: &str| live.is_some_and(|t| t.checks.iter().any(|c| c == name));
        let push_index = |name: &DynIdent, out: &mut Vec<SC>| {
            if let Some(i) = after.indexes.iter().find(|i| i.name == name.as_str()) {
                out.push(SC::CreateIndex {
                    name: i.name.clone(),
                    table: i.table.clone(),
                    columns: i.columns.clone(),
                    unique: i.unique,
                    method: i.method.clone(),
                    where_clause: i.where_clause.clone(),
                    include: i.include.clone(),
                });
            }
        };
        let push_check = |name: &str, out: &mut Vec<SC>| {
            if let Some(c) = after.checks.iter().find(|c| c.name == name) {
                out.push(SC::AddCheckConstraint {
                    name: c.name.clone(),
                    table: c.table.clone(),
                    expr: c.expr.clone(),
                });
            }
        };
        match step {
            DynStep::CreateTable => {
                if live.is_none() {
                    out.push(SC::CreateTable(table));
                }
                for i in spec.indexes.iter().filter(|i| !has_index(i.name.as_str())) {
                    push_index(&i.name, out);
                }
                for c in spec.checks.iter().filter(|c| !has_check(c.name.as_str())) {
                    push_check(c.name.as_str(), out);
                }
            }
            DynStep::DropTable => {
                if live.is_some() {
                    out.push(SC::DropTable(table));
                }
            }
            DynStep::RenameTable { to } => {
                if let Some(was) = live.filter(|t| t.name != to.as_str()) {
                    out.push(SC::RenameTable {
                        old_name: was.name.clone(),
                        new_name: to.to_string(),
                    });
                }
            }
            DynStep::AddColumn(c) => {
                // Dropped by an earlier step, it is still in `live`.
                if live_col(c).is_none() || all.contains(&DynStep::DropColumn(c.clone())) {
                    out.push(SC::AddColumn {
                        table,
                        column: c.to_string(),
                    });
                }
            }
            DynStep::DropColumn(c) => {
                if live_col(c).is_some() {
                    out.push(SC::DropColumn {
                        table,
                        column: c.to_string(),
                    });
                }
            }
            DynStep::RenameColumn { from, to } => {
                // MySQL renames no column that a check or a formula reads: those
                // go first and come back.
                let mysql = self.target.kind() == DialectKind::Mysql;
                let to_name = to.as_str();
                let columns: Vec<_> = spec.columns.iter().filter(|c| c.reads(to_name)).collect();
                let calculated = |reads: &dyn Fn(&str) -> bool| {
                    mysql && columns.iter().any(|c| reads(c.name.as_str()))
                };
                let columns = columns.iter().filter(|_| mysql).map(|c| &c.name);
                let indexes = spec.indexes.iter().filter(|i| calculated(&|c| i.reads(c)));
                let checks = spec.checks.iter().filter(|k| {
                    (mysql && k.condition.reads(to_name)) || calculated(&|c| k.condition.reads(c))
                });
                let checks: Vec<&str> = checks.map(|c| c.name.as_str()).collect();
                let rename = live_col(from).is_some();
                for c in checks.iter().filter(|c| rename && has_check(c)) {
                    out.push(SC::DropCheckConstraint {
                        name: (*c).to_owned(),
                        table: table.clone(),
                    });
                }
                for i in indexes
                    .clone()
                    .filter(|i| rename && has_index(i.name.as_str()))
                {
                    out.push(SC::DropIndex {
                        name: i.name.to_string(),
                        table: table.clone(),
                    });
                }
                for c in columns.clone().filter(|c| rename && live_col(c).is_some()) {
                    out.push(SC::DropColumn {
                        table: table.clone(),
                        column: c.to_string(),
                    });
                }
                let adds = columns.filter(|c| rename || live_col(c).is_none());
                let adds = adds.map(|c| SC::AddColumn {
                    table: table.clone(),
                    column: c.to_string(),
                });
                let adds: Vec<SC> = adds.collect();
                if rename {
                    out.push(SC::RenameColumn {
                        table,
                        old_column: from.to_string(),
                        new_column: to.to_string(),
                    });
                }
                out.extend(adds);
                for i in indexes.filter(|i| rename || !has_index(i.name.as_str())) {
                    push_index(&i.name, out);
                }
                for c in checks.iter().filter(|c| rename || !has_check(c)) {
                    push_check(c, out);
                }
            }
            DynStep::ChangeType(c) => {
                let to = col(c)?;
                let from = old.and_then(|o| o.column(c.as_str())).unwrap_or(to);
                if type_name(from) != type_name(to) {
                    out.push(SC::AlterColumnType {
                        table: table.clone(),
                        column: c.to_string(),
                        from: type_name(from),
                        to: type_name(to),
                    });
                }
                if from.max_length != to.max_length {
                    out.push(SC::AlterColumnMaxLength {
                        table,
                        column: c.to_string(),
                        from: from.max_length,
                        to: to.max_length,
                    });
                }
            }
            DynStep::ChangeNullable(c) => out.push(SC::AlterColumnNullable {
                table,
                column: c.to_string(),
                nullable: col(c)?.nullable,
            }),
            DynStep::ChangeDefault(c) => {
                let fields = after.tables.iter().flat_map(|t| &t.fields);
                let field = fields.into_iter().find(|f| f.column == c.as_str());
                out.push(SC::AlterColumnDefault {
                    table,
                    column: c.to_string(),
                    from: None,
                    to: field.and_then(|f| f.default.clone()),
                });
            }
            DynStep::ChangeUnique(c) => {
                let unique = col(c)?.unique;
                if live_col(c).is_some_and(|l| l.unique != unique) {
                    out.push(SC::AlterColumnUnique {
                        table,
                        column: c.to_string(),
                        unique,
                    });
                }
            }
            DynStep::ChangeOnDelete(c) => out.push(SC::AlterFkOnDelete {
                table,
                column: c.to_string(),
                from: None,
                to: col(c)?
                    .references
                    .as_ref()
                    .map(|r| r.on_delete.sql().to_owned()),
            }),
            DynStep::ChangeRules(_)
            | DynStep::ChangeSoftDelete
            | DynStep::ChangeQuery
            | DynStep::ChangeTriggers => {}
            DynStep::AddIndex(i) => {
                if !has_index(i.as_str()) || all.contains(&DynStep::DropIndex(i.clone())) {
                    push_index(i, out);
                }
            }
            DynStep::DropIndex(i) => {
                if has_index(i.as_str()) {
                    out.push(SC::DropIndex {
                        name: i.to_string(),
                        table,
                    });
                }
            }
            DynStep::AddCheck(c) => {
                if !has_check(c.as_str()) || all.contains(&DynStep::DropCheck(c.clone())) {
                    push_check(c.as_str(), out);
                }
            }
            DynStep::DropCheck(c) => {
                if has_check(c.as_str()) {
                    out.push(SC::DropCheckConstraint {
                        name: c.to_string(),
                        table,
                    });
                }
            }
        }
        Ok(())
    }

    fn snapshot(&self, spec: Option<&DynModelSpec>) -> Result<SchemaSnapshot, DynModelError> {
        let Some(spec) = spec else {
            return Ok(SchemaSnapshot::new(Vec::new()));
        };
        let table = spec.table.as_str();
        let bad = |why: String| invalid(&spec.table, why);
        let mut fields = Vec::with_capacity(spec.columns.len());
        for c in &spec.columns {
            let default = match &c.default {
                None => None,
                Some(DynDefault::Now) => Some("now()".to_owned()),
                Some(DynDefault::Value(v)) => {
                    let v = v
                        .as_type(c.ty.field_type())
                        .ok_or_else(|| bad(format!("the default of `{}` does not fit", c.name)))?;
                    Some(self.target.literal(&v).map_err(bad)?)
                }
            };
            let fk = c
                .references
                .as_ref()
                .map(|r| -> Result<Value, DynModelError> {
                    let to = r.table.as_str();
                    let on = match spec.key().filter(|_| to == table) {
                        Some(own) => Some(own.name.to_string()),
                        None => (self.keys)(to),
                    };
                    let on = on.ok_or_else(|| bad(format!("there is no table `{to}`")))?;
                    let kind = if c.unique { "o2o" } else { "fk" };
                    Ok(json!({"kind": kind, "to": to, "on": on, "on_delete": r.on_delete.sql()}))
                });
            let formula = c.generated.as_ref().map(|e| self.formula(spec, e));
            fields.push(json!({
                "name": c.name, "column": c.name, "ty": type_name(c), "nullable": c.nullable,
                "primary_key": c.primary_key, "max_length": c.max_length, "default": default,
                "auto": c.auto, "unique": c.unique, "fk": fk.transpose()?,
                "generated_as": formula.transpose()?,
            }));
        }
        let checks = spec.checks.iter().map(|c| {
            let expr = self.condition(spec, &c.condition)?;
            Ok(json!({"name": c.name, "table": table, "expr": expr}))
        });
        let checks = checks.collect::<Result<Vec<Value>, DynModelError>>()?;
        let mut out: SchemaSnapshot = serde_json::from_value(json!({
            "tables": [{"name": table, "model": table, "fields": fields}],
            "checks": checks,
        }))
        .map_err(|e| bad(e.to_string()))?;
        for i in &spec.indexes {
            out.indexes.push(self.index(spec, i)?);
        }
        Ok(out)
    }

    fn index(&self, spec: &DynModelSpec, i: &DynIndex) -> Result<IndexSnapshot, DynModelError> {
        let columns = i.columns.iter().map(|c| c.name.to_string()).collect();
        let mut out = IndexSnapshot::new(i.name.as_str(), spec.table.as_str(), columns);
        out.unique = i.unique;
        i.method.sql().clone_into(&mut out.method);
        out.include = i.include.iter().map(ToString::to_string).collect();
        let only = i.only.as_ref().map(|c| self.condition(spec, c));
        out.where_clause = only.transpose()?;
        Ok(out)
    }

    /// `condition` as SQL, written by the ORM.
    fn condition(
        &self,
        spec: &DynModelSpec,
        condition: &DynCondition,
    ) -> Result<String, DynModelError> {
        let bad = |why| invalid(&spec.table, why);
        let expr = lower_condition(condition, &sources(spec)).map_err(bad)?;
        self.target.condition(&expr, &names(spec)).map_err(bad)
    }
}

impl Lower<'_> {
    /// `formula` as SQL, written by the ORM.
    fn formula(&self, spec: &DynModelSpec, formula: &DynExpr) -> Result<String, DynModelError> {
        let bad = |why| invalid(&spec.table, why);
        let (expr, _) = lower(formula, &sources(spec)).map_err(bad)?;
        self.target.expr(&expr, &names(spec)).map_err(bad)
    }
}

/// `spec`'s columns as the engine writes them, each by its place.
fn sources(spec: &DynModelSpec) -> impl Fn(Option<&str>, &str) -> Option<Source> + '_ {
    |join, name| {
        let place = spec.columns.iter().position(|c| c.name.as_str() == name)?;
        let holds = spec.source(join, name)?.holds;
        let sql = Expr::Column(column_slot(place, holds.ty.field_type())?);
        Some(Source { sql, holds })
    }
}

fn names(spec: &DynModelSpec) -> Vec<&str> {
    spec.columns.iter().map(|c| c.name.as_str()).collect()
}

/// The type's name in a migration snapshot.
fn type_name(c: &DynColumn) -> String {
    use DynType as T;
    let plain = match c.ty {
        T::I16 => "i16",
        T::I32 => "i32",
        T::I64 => "i64",
        T::F32 => "f32",
        T::F64 => "f64",
        T::Bool => "bool",
        T::String => "string",
        T::DateTime => "datetime",
        T::Date => "date",
        T::Time => "time",
        T::Uuid => "uuid",
        T::Json => "json",
        T::Binary => "binary",
        T::Decimal => match c.decimal {
            Some(d) => return format!("decimal({},{})", d.digits, d.places),
            None => "decimal",
        },
    };
    plain.to_owned()
}

/// Why `found` is not what `spec` describes; `None` when it is.
pub(super) fn differs(
    found: Option<&Found>,
    spec: &DynModelSpec,
    kind: DialectKind,
) -> Option<String> {
    match (found, spec.is_view()) {
        (None, false) => Some("the table is not there".to_owned()),
        (None, true) => Some("the view is not there".to_owned()),
        (Some(f), false) if f.is_view => Some("it is a view".to_owned()),
        (Some(f), true) if !f.is_view => Some("it is no view".to_owned()),
        (Some(_), true) => None,
        (Some(f), false) => difference(&f.table, spec, kind),
    }
}

/// Why `live` is not the table `spec` describes; `None` when it is.
pub(super) fn difference(
    live: &LiveTable,
    spec: &DynModelSpec,
    kind: DialectKind,
) -> Option<String> {
    for c in &spec.columns {
        let Some(l) = live.columns.iter().find(|l| l.name == c.name.as_str()) else {
            return Some(format!("column `{}` is missing", c.name));
        };
        if let Some(why) = column_difference(l, c, spec, kind) {
            return Some(format!("column `{}`: {why}", c.name));
        }
        let fk = live.fks.iter().find(|fk| fk.columns == [c.name.as_str()]);
        let same = match (&c.references, fk) {
            (None, None) => true,
            (Some(r), Some(fk)) => {
                // Two names for one rule: the delete is refused.
                let rule = match fk.on_delete.as_str() {
                    "NO ACTION" => "RESTRICT",
                    other => other,
                };
                fk.to == r.table.as_str() && rule == r.on_delete.sql()
            }
            _ => false,
        };
        if !same {
            return Some(format!("the relation of `{}` differs", c.name));
        }
    }
    let mut extra = live.columns.iter();
    if let Some(l) = extra.find(|l| spec.column(&l.name).is_none()) {
        return Some(format!("column `{}` is not in the spec", l.name));
    }
    for i in &spec.indexes {
        let columns = || i.columns.iter().map(|c| c.name.as_str());
        let same = |l: &LiveIndex| {
            l.name == i.name.as_str()
                && l.unique == i.unique
                && l.columns.iter().map(String::as_str).eq(columns())
        };
        if !live.indexes.iter().any(same) {
            return Some(format!("index `{}` is missing", i.name));
        }
    }
    let there = |c: &DynCheck| live.checks.iter().any(|l| l == c.name.as_str());
    let gone = spec.checks.iter().find(|c| !there(c));
    gone.map(|c| format!("check `{}` is missing", c.name))
}

/// An index or check `old` has and `new` has not, still in `live`.
pub(super) fn leftover(live: &LiveTable, old: &DynModelSpec, new: &DynModelSpec) -> Option<String> {
    let there =
        |n: &str| live.indexes.iter().any(|i| i.name == n) || live.checks.iter().any(|c| c == n);
    old.part_names()
        .find(|n| there(n.as_str()) && !new.part_names().any(|m| m == *n))
        .map(|n| format!("`{n}` is still there"))
}

/// A constraint named after its table and column.
pub(super) enum Constraint {
    Unique,
    Relation(DynOnDelete),
}

/// The constraints of `new` that still have the name they got as part of
/// `old`, where another table or column could not take that name.
pub(super) fn old_constraints<'n>(
    live: &LiveTable,
    old: &DynModelSpec,
    new: &'n DynModelSpec,
    kind: DialectKind,
) -> Vec<(&'n DynIdent, Constraint)> {
    let mut out = Vec::new();
    // Any other change keeps the columns' names, or their places.
    let renamed = old.table != new.table || {
        let gone = old
            .columns
            .iter()
            .filter(|c| new.column(c.name.as_str()).is_none());
        let same_places = old.columns.len() == new.columns.len();
        same_places && gone.count() == 1
    };
    if kind == DialectKind::Sqlite || !renamed {
        return out;
    }
    for (was, is) in old.columns.iter().zip(&new.columns) {
        let moved = was.name != is.name;
        // One schema has one index of a name on PostgreSQL, one relation on MySQL.
        let pg = kind == DialectKind::Postgres;
        let has = |name: fn(&str, &str) -> String| {
            let was = name(old.table.as_str(), was.name.as_str());
            let there = live.indexes.iter().any(|i| i.name == was)
                || live.fks.iter().any(|f| f.name.as_ref() == Some(&was));
            there && was != name(new.table.as_str(), is.name.as_str())
        };
        if is.unique && (moved || pg) && has(unique_constraint_name) {
            out.push((&is.name, Constraint::Unique));
        } else if let Some(r) = &is.references {
            if (moved || !pg) && has(fk_constraint_name) {
                out.push((&is.name, Constraint::Relation(r.on_delete)));
            }
        }
    }
    out
}

fn column_difference(
    l: &LiveColumn,
    c: &DynColumn,
    spec: &DynModelSpec,
    kind: DialectKind,
) -> Option<String> {
    let ty = c.ty.field_type();
    let other_type = || Some(format!("the live type is `{}`", l.raw_type));
    if !l.holds(ty) {
        return other_type();
    }
    // Not its text, which each server writes its own way.
    if l.generated.is_some() != c.generated.is_some() {
        let is = if l.generated.is_some() {
            "is"
        } else {
            "is not"
        };
        return Some(format!("it {is} calculated"));
    }
    if l.nullable != c.nullable && !c.primary_key {
        return Some(format!("nullable is {}", l.nullable));
    }
    if (l.pk > 0) != c.primary_key || l.auto != c.auto {
        return Some("the key differs".to_owned());
    }
    if l.default.is_some() != c.default.is_some() && !c.auto {
        return Some("the default differs".to_owned());
    }
    // SQLite keeps neither a size nor a width.
    if let Some(m) = l.mapped.as_ref().filter(|_| kind != DialectKind::Sqlite) {
        use FieldType as T;
        let digits = c.decimal.map(|d| DecimalSpec::new(d.digits, d.places));
        let same = match ty {
            T::I16 | T::I32 | T::I64 | T::F32 | T::F64 => m.ty == ty,
            T::String => m.max_length == c.max_length,
            T::Decimal => m.decimal == digits,
            _ => true,
        };
        if !same {
            return other_type();
        }
    }
    let alone = |i: &DynIndex| {
        i.unique && i.only.is_none() && i.columns.len() == 1 && i.columns[0].name == c.name
    };
    let unique = c.unique || spec.indexes.iter().any(alone);
    if !c.primary_key && l.unique != unique {
        return Some(format!("unique is {}", l.unique));
    }
    None
}
