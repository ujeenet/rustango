//! Diff two `SchemaSnapshot`s into a list of DDL statements.
//!
//! Detects added and dropped tables, columns, indexes, constraints
//! and junction tables, plus column type, nullability, default,
//! length and uniqueness changes.
//!
//! **Statement order is a contract.** Indexes, constraints and junction
//! tables drop before the columns and tables they hang off. `CREATE
//! TABLE` comes before `ADD COLUMN`, so a new column can reference a new
//! table. Tables drop child first. FK constraints for new tables come last.
//!
//! `ADD COLUMN ... NOT NULL` only works when the field has a
//! `default`, which backfills the existing rows. Without one it is
//! an error, and the message names the two fixes: make the field
//! `Option<T>`, or add `#[rustango(default = "…")]`.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use super::snapshot::{FieldSnapshot, RelationSnapshot, SchemaSnapshot, TableSnapshot};
use crate::sql::DialectKind;

fn default_index_method_diff() -> String {
    "btree".to_owned()
}

fn default_exclusion_method() -> String {
    "gist".to_owned()
}

/// One thing that must change to move from `prev` to `current`.
///
/// Serialized externally tagged, as `{"CreateTable": "foo"}` or
/// `{"AddColumn": {"table": "foo", "column": "bar"}}`. This is what
/// a migration file stores under `Operation::Schema`.
/// Stored format: frozen engine v1, no new variants.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SchemaChange {
    CreateTable(String /* table name */),
    DropTable(String /* table name */),
    AddColumn {
        table: String,
        column: String,
    },
    DropColumn {
        table: String,
        column: String,
    },
    /// Change a column's type, such as `i32` to `i64`.
    ///
    /// The types are the neutral name strings from
    /// `FieldSnapshot.ty`, not the closed `FieldType` enum, so an
    /// existing migration file keeps loading when a new type is
    /// added. `string` to `string` restates the type for a
    /// `case_insensitive` change.
    AlterColumnType {
        table: String,
        column: String,
        from: String,
        to: String,
    },
    /// Switch a column between nullable and NOT NULL. `nullable` is
    /// the **new** state.
    AlterColumnNullable {
        table: String,
        column: String,
        nullable: bool,
    },
    /// Change a column's `DEFAULT`. `Some(expr)` sets it, `None`
    /// drops it. Both sides are carried so the op inverts without a
    /// snapshot.
    AlterColumnDefault {
        table: String,
        column: String,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        to: Option<String>,
    },
    /// Change a string column's `max_length`, so between two
    /// `VARCHAR` sizes or between `VARCHAR(N)` and `TEXT`.
    AlterColumnMaxLength {
        table: String,
        column: String,
        #[serde(default)]
        from: Option<u32>,
        #[serde(default)]
        to: Option<u32>,
    },
    /// Change a column's `db_comment`; `None` drops it. SQLite has no
    /// comments, so it writes nothing there.
    AlterColumnComment {
        table: String,
        column: String,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        to: Option<String>,
    },
    /// Change a table's `db_table_comment`; `None` drops it. SQLite has
    /// no comments, so it writes nothing there.
    AlterTableComment {
        table: String,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        to: Option<String>,
    },
    /// Rename a table. `detect_changes` never emits this: a snapshot
    /// diff cannot tell a rename from a drop plus an add. Write it by
    /// hand with `manage makemigrations --empty <name>`, then edit
    /// the JSON.
    RenameTable {
        old_name: String,
        new_name: String,
    },
    /// Rename a column. Hand-authored, like `RenameTable`.
    RenameColumn {
        table: String,
        old_column: String,
        new_column: String,
    },
    /// Add or drop a `UNIQUE` constraint on one column. `unique` is
    /// the **new** state.
    AlterColumnUnique {
        table: String,
        column: String,
        unique: bool,
    },
    /// Change an FK column's `ON DELETE` action; `None` is NO ACTION.
    /// The FK is dropped and re-added; SQLite rebuilds the table (#1557).
    AlterFkOnDelete {
        table: String,
        column: String,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        to: Option<String>,
    },
    /// Create a `CREATE [UNIQUE] INDEX` on a model table.
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
        /// Access method, lowercase: `btree`, `gin`, `gist` and so
        /// on. Missing means `btree`, so older files still load.
        #[serde(default = "default_index_method_diff")]
        method: String,
        /// `WHERE` clause for a partial index. `None` gives a plain
        /// index. **MySQL has no partial-index syntax**, so the
        /// writer drops the clause there and warns.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        where_clause: Option<String>,
        /// Covering-index columns, for Postgres 11's `INCLUDE (...)`.
        /// **MySQL and SQLite lack it**, so the writer drops the
        /// clause there and warns.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        include: Vec<String>,
    },
    /// Drop an index by name.
    ///
    /// **`table` is needed on MySQL**, whose syntax is
    /// `DROP INDEX <name> ON <table>`. PG and SQLite drop by name
    /// alone. `makemigrations` emits one `DropIndex` per index when
    /// a model goes away, so without the table those migrations
    /// cannot run on MySQL.
    ///
    /// `#[serde(default)]` keeps older files loading. They still
    /// apply on PG and SQLite, and give a clear message on MySQL
    /// rather than a serde error.
    DropIndex {
        name: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        table: String,
    },
    /// Add a table-level CHECK constraint.
    AddCheckConstraint {
        name: String,
        table: String,
        expr: String,
    },
    /// Drop a CHECK constraint by name.
    DropCheckConstraint {
        name: String,
        table: String,
    },
    /// Add a Postgres `EXCLUDE` constraint.
    ///
    /// **Postgres only.** MySQL and SQLite have no equivalent, so
    /// the writer emits nothing and warns, and the rest of the
    /// migration still applies.
    ///
    /// A typical booking-conflict constraint reads
    /// `EXCLUDE USING gist (room_id WITH =, during WITH &&)`.
    AddExclusionConstraint {
        name: String,
        table: String,
        /// Index method: `gist`, `btree_gist` or `spgist`. Missing
        /// means `gist`, which supports range overlap.
        #[serde(default = "default_exclusion_method")]
        using: String,
        /// `(column, operator)` pairs in declaration order, where
        /// the operator is the PG comparison for that column: `=`
        /// for equality, `&&` for range overlap, `@>` for
        /// containment.
        elements: Vec<(String, String)>,
        /// `WHERE` predicate limiting the constraint to some rows.
        /// `None` applies it to all of them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        where_clause: Option<String>,
    },
    /// Drop an `EXCLUDE` constraint by name. Postgres only.
    DropExclusionConstraint {
        name: String,
        table: String,
    },
    /// Create a many-to-many junction table: two `NOT NULL` FK columns
    /// typed like the pks they reference, and a composite `PRIMARY KEY`.
    CreateM2MTable {
        through: String,
        src_table: String,
        src_col: String,
        dst_table: String,
        dst_col: String,
    },
    /// Drop a many-to-many junction table.
    DropM2MTable {
        through: String,
    },
    /// Add a multi-column foreign key from
    /// `#[rustango(fk_composite(...))]`. The statement is deferred
    /// to the end of the batch, so the referenced table exists by
    /// the time the constraint is created.
    AddCompositeFk {
        table: String,
        name: String,
        to: String,
        from: Vec<String>,
        on: Vec<String>,
    },
    /// Drop a composite FK by constraint name.
    DropCompositeFk {
        table: String,
        name: String,
    },
}

impl SchemaChange {
    /// The table this change writes.
    pub(crate) fn table(&self) -> &str {
        match self {
            Self::CreateTable(t)
            | Self::DropTable(t)
            | Self::DropM2MTable { through: t }
            | Self::CreateM2MTable { through: t, .. }
            | Self::RenameTable { old_name: t, .. }
            | Self::AddColumn { table: t, .. }
            | Self::DropColumn { table: t, .. }
            | Self::AlterColumnType { table: t, .. }
            | Self::AlterColumnNullable { table: t, .. }
            | Self::AlterColumnDefault { table: t, .. }
            | Self::AlterColumnMaxLength { table: t, .. }
            | Self::AlterColumnComment { table: t, .. }
            | Self::AlterTableComment { table: t, .. }
            | Self::RenameColumn { table: t, .. }
            | Self::AlterColumnUnique { table: t, .. }
            | Self::AlterFkOnDelete { table: t, .. }
            | Self::CreateIndex { table: t, .. }
            | Self::DropIndex { table: t, .. }
            | Self::AddCheckConstraint { table: t, .. }
            | Self::DropCheckConstraint { table: t, .. }
            | Self::AddExclusionConstraint { table: t, .. }
            | Self::DropExclusionConstraint { table: t, .. }
            | Self::AddCompositeFk { table: t, .. }
            | Self::DropCompositeFk { table: t, .. } => t,
        }
    }

    /// Whether this change writes `table` or adds an FK to it. FK targets
    /// live in `snapshot`, the migration's after-state.
    pub(crate) fn touches(&self, table: &str, snapshot: &super::SchemaSnapshot) -> bool {
        let fk_to = |f: &FieldSnapshot| f.fk.as_ref().is_some_and(|r| r.to == table);
        self.table() == table
            || match self {
                Self::RenameTable { new_name, .. } => new_name == table,
                Self::CreateM2MTable {
                    src_table,
                    dst_table,
                    ..
                } => src_table == table || dst_table == table,
                Self::AddCompositeFk { to, .. } => to == table,
                Self::CreateTable(t) => snapshot.table(t).is_some_and(|s| {
                    s.fields.iter().any(fk_to) || s.composite_fks.iter().any(|c| c.to == table)
                }),
                Self::AddColumn { table: t, column }
                | Self::AlterFkOnDelete {
                    table: t, column, ..
                } => snapshot
                    .table(t)
                    .and_then(|s| s.field(column))
                    .is_some_and(fk_to),
                _ => false,
            }
    }
}

/// Compute the ordered list of changes from `prev` to `current`.
///
/// **The order is a contract:** drop what hangs off a table or column
/// (indexes, checks, excludes, composite FKs, then M2M junctions), create
/// tables, add columns, alter columns, drop columns, drop tables child
/// first, then create the dependents. MySQL commits each DDL statement, so
/// a drop that fails after its column or table went cannot roll back (#1879).
///
/// Table and model-column renames are never emitted: a snapshot diff cannot
/// tell them from a drop plus an add. Write those by hand with
/// `manage makemigrations --empty <name>`. A changed M2M junction column is
/// the exception: its junction stays, so it is a `RenameColumn`. Changes this cannot
/// express are reported by [`detect_unsupported_field_changes`]
/// instead of being silently skipped.
#[must_use]
pub fn detect_changes(prev: &SchemaSnapshot, current: &SchemaSnapshot) -> Vec<SchemaChange> {
    let mut changes = Vec::new();
    // Created after the tables and columns; the drop halves of changed
    // objects go in the first phase with the other drops.
    let mut creates = Vec::new();
    // Recreated composite FKs go last, after the unique index they reference.
    let mut fk_creates = Vec::new();

    // Dropped or edited composite FKs on tables that stay, before the
    // unique index they reference; a dropped table takes its own. An edit
    // that keeps the name is a Drop + Add, like an index (#1881).
    for pt in &prev.tables {
        let Some(ct) = current.table(&pt.name) else {
            continue;
        };
        for pf in &pt.composite_fks {
            let now = ct.composite_fks.iter().find(|c| c.name == pf.name);
            if now == Some(pf) {
                continue;
            }
            changes.push(SchemaChange::DropCompositeFk {
                table: pt.name.clone(),
                name: pf.name.clone(),
            });
            fk_creates.extend(now.map(|c| add_composite_fk(&ct.name, c)));
        }
    }
    // Dropped and changed indexes. A changed one (same name, new shape)
    // lowers to a Drop + Create pair, or the database keeps the old one.
    for idx in &prev.indexes {
        let changed = current.index(&idx.name).map(|c| {
            (c.columns != idx.columns
                || c.unique != idx.unique
                || c.table != idx.table
                || c.method != idx.method
                || c.where_clause != idx.where_clause
                || c.include != idx.include)
                .then_some(c)
        });
        if matches!(changed, None | Some(Some(_))) {
            // `idx.table`: an index that moved tables is dropped where it is now.
            changes.push(SchemaChange::DropIndex {
                name: idx.name.clone(),
                table: idx.table.clone(),
            });
        }
        if let Some(Some(c)) = changed {
            creates.push(create_index(c));
        }
    }
    // Dropped or edited CHECK constraints.
    for c in &prev.checks {
        let now = current.check(&c.name);
        if now != Some(c) {
            changes.push(SchemaChange::DropCheckConstraint {
                name: c.name.clone(),
                table: c.table.clone(),
            });
            creates.extend(now.map(add_check));
        }
    }
    // Dropped or edited PG EXCLUDE constraints.
    for x in &prev.excludes {
        let now = current.excludes.iter().find(|c| c.name == x.name);
        if now != Some(x) {
            changes.push(SchemaChange::DropExclusionConstraint {
                name: x.name.clone(),
                table: x.table.clone(),
            });
            creates.extend(now.map(add_exclude));
        }
    }
    // Dropped or edited M2M junctions, before the tables they reference.
    // A gone junction is never matched to a new one by its ends: two M2M
    // fields between the same models share them, so a guess moves rows
    // to the wrong relation. A `through` rename is written by hand.
    for mt in &prev.m2m_tables {
        let now = current.m2m_table(&mt.through);
        if let Some(renames) = now.filter(|c| *c != mt).and_then(|c| m2m_renames(mt, c)) {
            changes.extend(renames);
        } else if now != Some(mt) {
            changes.push(SchemaChange::DropM2MTable {
                through: mt.through.clone(),
            });
            creates.extend(now.map(create_m2m));
        }
    }

    // New tables.
    for t in &current.tables {
        if prev.table(&t.name).is_none() {
            changes.push(SchemaChange::CreateTable(t.name.clone()));
        }
    }
    // New columns on existing tables.
    for t in &current.tables {
        let Some(pt) = prev.table(&t.name) else {
            continue;
        };
        for f in &t.fields {
            if pt.field(&f.column).is_none() {
                changes.push(SchemaChange::AddColumn {
                    table: t.name.clone(),
                    column: f.column.clone(),
                });
            }
        }
    }
    // Metadata changes on columns that kept their name: type,
    // nullability, default and max_length become AlterColumn ops.
    for ct in &current.tables {
        let Some(pt) = prev.table(&ct.name) else {
            continue;
        };
        for cf in &ct.fields {
            let Some(pf) = pt.field(&cf.column) else {
                continue;
            };
            push_alter_changes(&ct.name, pf, cf, &mut changes);
        }
    }
    // Table comments on tables that stay; a new table writes its own.
    for ct in &current.tables {
        let Some(pt) = prev.table(&ct.name) else {
            continue;
        };
        if pt.db_table_comment != ct.db_table_comment {
            changes.push(SchemaChange::AlterTableComment {
                table: ct.name.clone(),
                from: pt.db_table_comment.clone(),
                to: ct.db_table_comment.clone(),
            });
        }
    }
    // Dropped columns on remaining tables.
    for pt in &prev.tables {
        let Some(t) = current.table(&pt.name) else {
            continue;
        };
        for f in &pt.fields {
            if t.field(&f.column).is_none() {
                changes.push(SchemaChange::DropColumn {
                    table: pt.name.clone(),
                    column: f.column.clone(),
                });
            }
        }
    }
    // Dropped tables, each before the tables it references.
    for name in dropped_tables_child_first(prev, current) {
        changes.push(SchemaChange::DropTable(name.to_owned()));
    }

    // New indexes, then the recreated halves of changed objects.
    for idx in &current.indexes {
        if prev.index(&idx.name).is_none() {
            changes.push(create_index(idx));
        }
    }
    changes.append(&mut creates);
    // New CHECK constraints.
    for c in &current.checks {
        if prev.check(&c.name).is_none() {
            changes.push(add_check(c));
        }
    }
    // New PG EXCLUDE constraints (issue #319).
    for x in &current.excludes {
        if !prev.excludes.iter().any(|p| p.name == x.name) {
            changes.push(add_exclude(x));
        }
    }
    // New M2M junction tables.
    for mt in &current.m2m_tables {
        if prev.m2m_table(&mt.through).is_none() {
            changes.push(create_m2m(mt));
        }
    }
    // New composite FKs on existing tables. A new table's come with its
    // `CreateTable`; emitting them here too added each one twice (#1983).
    for ct in &current.tables {
        let Some(pt) = prev.table(&ct.name) else {
            continue;
        };
        let prev_fks = pt.composite_fks.as_slice();
        for cf in &ct.composite_fks {
            if !prev_fks.iter().any(|p| p.name == cf.name) {
                changes.push(add_composite_fk(&ct.name, cf));
            }
        }
    }
    changes.append(&mut fk_creates);
    changes
}

/// Warnings for every dropped table and column in `changes` (its data is
/// deleted; a NOT NULL column with no default also cannot be unapplied once
/// the table has rows), and for a junction dropped beside a new one with its ends.
pub(crate) fn irreversible_drops(prev: &SchemaSnapshot, changes: &[SchemaChange]) -> Vec<String> {
    changes
        .iter()
        .filter_map(|c| match c {
            SchemaChange::DropColumn { table, column } => {
                let f = prev.table(table).and_then(|t| t.field(column))?;
                let mut w = format!("dropping `{table}.{column}` deletes the data in it");
                if !f.nullable && f.default.is_none() {
                    w.push_str(
                        "; it is NOT NULL with no default, so this migration cannot be \
                         unapplied once the table has rows (add a `default` first)",
                    );
                }
                Some(w)
            }
            SchemaChange::DropTable(table) => {
                Some(format!("dropping table `{table}` deletes every row in it"))
            }
            SchemaChange::DropM2MTable { through } => {
                let gone = prev.m2m_table(through)?;
                let key = junction_ends(
                    &gone.src_table,
                    &gone.src_col,
                    &gone.dst_table,
                    &gone.dst_col,
                );
                changes.iter().find_map(|c| match c {
                    SchemaChange::CreateM2MTable {
                        through: new,
                        src_table,
                        src_col,
                        dst_table,
                        dst_col,
                    } if junction_ends(src_table, src_col, dst_table, dst_col) == key => {
                        Some(format!(
                            "dropping junction `{through}` and creating `{new}` over the same \
                             columns: its rows are not moved; if `{new}` is `{through}` renamed, \
                             write that `RenameTable` by hand in a `makemigrations --empty` file"
                        ))
                    }
                    _ => None,
                })
            }
            _ => None,
        })
        .collect()
}

/// `(table, dropped, added)` for each column `changes` drops beside a new
/// column of the same type on the same table: likely a renamed field,
/// which a drop + add would empty. Never guessed into a `RenameColumn`.
pub(crate) fn suspected_renames(
    prev: &SchemaSnapshot,
    current: &SchemaSnapshot,
    changes: &[SchemaChange],
) -> Vec<(String, String, String)> {
    let ty = |snap: &SchemaSnapshot, table: &str, column: &str| {
        snap.table(table)
            .and_then(|t| t.field(column))
            .map(|f| f.ty.clone())
    };
    let mut out = Vec::new();
    for c in changes {
        let SchemaChange::DropColumn { table, column } = c else {
            continue;
        };
        let Some(dropped) = ty(prev, table, column) else {
            continue;
        };
        for a in changes {
            if let SchemaChange::AddColumn {
                table: t,
                column: added,
            } = a
            {
                if t == table && ty(current, t, added).as_ref() == Some(&dropped) {
                    out.push((table.clone(), column.clone(), added.clone()));
                }
            }
        }
    }
    out
}

/// `(dropped, created)` for each table `changes` drops beside a new table
/// with the same column names: likely a changed `table =`, which a drop +
/// create empties. Never guessed into a `RenameTable`.
pub(crate) fn suspected_table_renames(
    prev: &SchemaSnapshot,
    current: &SchemaSnapshot,
    changes: &[SchemaChange],
) -> Vec<(String, String)> {
    fn columns(t: &TableSnapshot) -> std::collections::BTreeSet<&str> {
        t.fields.iter().map(|f| f.column.as_str()).collect()
    }
    let mut out = Vec::new();
    for c in changes {
        let SchemaChange::DropTable(old) = c else {
            continue;
        };
        let Some(dropped) = prev.table(old).map(columns) else {
            continue;
        };
        for a in changes {
            if let SchemaChange::CreateTable(new) = a {
                if current.table(new).map(columns).as_ref() == Some(&dropped) {
                    out.push((old.clone(), new.clone()));
                }
            }
        }
    }
    out
}

/// A junction's `(table, column)` ends, in either declared order.
fn junction_ends<'a>(
    st: &'a str,
    sc: &'a str,
    dt: &'a str,
    dc: &'a str,
) -> [(&'a str, &'a str); 2] {
    let mut e = [(st, sc), (dt, dc)];
    e.sort_unstable();
    e
}

pub(super) fn create_index(idx: &super::snapshot::IndexSnapshot) -> SchemaChange {
    SchemaChange::CreateIndex {
        name: idx.name.clone(),
        table: idx.table.clone(),
        columns: idx.columns.clone(),
        unique: idx.unique,
        method: idx.method.clone(),
        where_clause: idx.where_clause.clone(),
        include: idx.include.clone(),
    }
}

fn add_check(c: &super::snapshot::CheckSnapshot) -> SchemaChange {
    SchemaChange::AddCheckConstraint {
        name: c.name.clone(),
        table: c.table.clone(),
        expr: c.expr.clone(),
    }
}

pub(super) fn add_exclude(x: &super::snapshot::ExclusionSnapshot) -> SchemaChange {
    SchemaChange::AddExclusionConstraint {
        name: x.name.clone(),
        table: x.table.clone(),
        using: x.using.clone(),
        elements: x.elements.clone(),
        where_clause: x.where_clause.clone(),
    }
}

/// The column renames that turn junction `old` into `new` over the same
/// tables, so its rows survive (#2245). `None` if an end's table changed,
/// or a self-referencing junction renamed both columns, which
/// [`detect_unsupported_field_changes`] refuses.
fn m2m_renames(
    old: &super::snapshot::M2MTableSnapshot,
    new: &super::snapshot::M2MTableSnapshot,
) -> Option<Vec<SchemaChange>> {
    let rename = |from: &str, to: &str| SchemaChange::RenameColumn {
        table: old.through.clone(),
        old_column: from.to_owned(),
        new_column: to.to_owned(),
    };
    // Self-referencing: the snapshot sorts the ends by name, so only a
    // column that keeps its name says which end is which.
    if is_self_ref(old) && is_self_ref(new) && old.src_table == new.src_table {
        let (olds, news) = ([&old.src_col, &old.dst_col], [&new.src_col, &new.dst_col]);
        let gone = olds.iter().find(|c| !news.contains(c))?;
        let came = news.iter().find(|c| !olds.contains(c))?;
        let kept = olds.iter().filter(|c| news.contains(c)).count();
        return (kept == 1).then(|| vec![rename(gone, came)]);
    }
    let direct = (old.src_table == new.src_table && old.dst_table == new.dst_table)
        .then_some([(&old.src_col, &new.src_col), (&old.dst_col, &new.dst_col)]);
    let mirrored = (old.src_table == new.dst_table && old.dst_table == new.src_table)
        .then_some([(&old.src_col, &new.dst_col), (&old.dst_col, &new.src_col)]);
    let pairs = direct.or(mirrored)?;
    let changed: Vec<_> = pairs.into_iter().filter(|(a, b)| a != b).collect();
    Some(match changed[..] {
        [(a, b)] => vec![rename(a, b)],
        // A swap goes through a spare name.
        [(a, b), (c, d)] if b == c && d == a => {
            let spare = swap_spare(a, b);
            vec![rename(a, &spare), rename(c, d), rename(&spare, b)]
        }
        // `b` is still `c`'s name until `c` moves.
        [(a, b), (c, d)] if b == c => vec![rename(c, d), rename(a, b)],
        [(a, b), (c, d)] => vec![rename(a, b), rename(c, d)],
        _ => Vec::new(),
    })
}

fn is_self_ref(m: &super::snapshot::M2MTableSnapshot) -> bool {
    m.src_table == m.dst_table
}

/// A junction column name that is neither `a` nor `b` and fits PG's 63 bytes.
fn swap_spare(a: &str, b: &str) -> String {
    let mut cut = a.len().min(56);
    while !a.is_char_boundary(cut) {
        cut -= 1;
    }
    let base = &a[..cut];
    (0..)
        .map(|i| format!("{base}_swp{i}"))
        .find(|s| s != a && s != b)
        .expect("an unbounded range finds a free name")
}

pub(super) fn create_m2m(mt: &super::snapshot::M2MTableSnapshot) -> SchemaChange {
    SchemaChange::CreateM2MTable {
        through: mt.through.clone(),
        src_table: mt.src_table.clone(),
        src_col: mt.src_col.clone(),
        dst_table: mt.dst_table.clone(),
        dst_col: mt.dst_col.clone(),
    }
}

pub(super) fn add_composite_fk(
    table: &str,
    cf: &super::snapshot::CompositeFkSnapshot,
) -> SchemaChange {
    SchemaChange::AddCompositeFk {
        table: table.to_owned(),
        name: cf.name.clone(),
        to: cf.to.clone(),
        from: cf.from.clone(),
        on: cf.on.clone(),
    }
}

/// Tables in `prev` but not `current`, each before any it references.
/// A cycle falls back to name order.
pub(super) fn dropped_tables_child_first<'a>(
    prev: &'a SchemaSnapshot,
    current: &SchemaSnapshot,
) -> Vec<&'a str> {
    let references = |t: &TableSnapshot, target: &str| {
        t.name != target
            && (t
                .fields
                .iter()
                .any(|f| f.fk.as_ref().is_some_and(|r| r.to == target))
                || t.composite_fks.iter().any(|c| c.to == target))
    };
    let mut left: Vec<&TableSnapshot> = prev
        .tables
        .iter()
        .filter(|t| current.table(&t.name).is_none())
        .collect();
    let mut out = Vec::with_capacity(left.len());
    while !left.is_empty() {
        let i = left
            .iter()
            .position(|t| !left.iter().any(|o| references(o, &t.name)))
            .unwrap_or(0);
        out.push(left.remove(i).name.as_str());
    }
    out
}

/// What an FK points at, without its `ON DELETE` action.
fn fk_identity(r: &RelationSnapshot) -> (&str, &str, &str) {
    (&r.kind, &r.to, &r.on)
}

/// Same action as the database applies it: no clause is `NO ACTION` on all
/// three backends, and SQL keywords ignore case (#1573).
pub(crate) fn same_on_delete(p: Option<&str>, c: Option<&str>) -> bool {
    p.unwrap_or("NO ACTION")
        .eq_ignore_ascii_case(c.unwrap_or("NO ACTION"))
}

pub(crate) fn push_alter_changes(
    table: &str,
    pf: &FieldSnapshot,
    cf: &FieldSnapshot,
    out: &mut Vec<SchemaChange>,
) {
    // A length change renders a string type, so it goes on the string side:
    // before the type when leaving a string, after it when entering one.
    // Run the other way it undid the type change (#1878).
    let max_length = (pf.max_length != cf.max_length).then(|| SchemaChange::AlterColumnMaxLength {
        table: table.to_owned(),
        column: cf.column.clone(),
        from: pf.max_length,
        to: cf.max_length,
    });
    let leaving_string = pf.ty != cf.ty && cf.ty != "string";
    if leaving_string {
        out.extend(max_length.clone());
    }
    // CITEXT, NOCASE or a `_ci` collation: a type change (#2239).
    let ci_flip = cf.ty == "string" && pf.case_insensitive != cf.case_insensitive;
    if pf.ty != cf.ty || ci_flip {
        out.push(SchemaChange::AlterColumnType {
            table: table.to_owned(),
            column: cf.column.clone(),
            from: pf.ty.clone(),
            to: cf.ty.clone(),
        });
    }
    if !leaving_string {
        out.extend(max_length);
    }
    // The default first: a SQLite rebuild to NOT NULL fills NULLs with it.
    // A type change writes the new default itself; a separate op undid
    // into `SET DEFAULT <old>` on the new type.
    if pf.default != cf.default && pf.ty == cf.ty {
        out.push(SchemaChange::AlterColumnDefault {
            table: table.to_owned(),
            column: cf.column.clone(),
            from: pf.default.clone(),
            to: cf.default.clone(),
        });
    }
    if pf.nullable != cf.nullable {
        out.push(SchemaChange::AlterColumnNullable {
            table: table.to_owned(),
            column: cf.column.clone(),
            nullable: cf.nullable,
        });
    }
    if pf.unique != cf.unique {
        out.push(SchemaChange::AlterColumnUnique {
            table: table.to_owned(),
            column: cf.column.clone(),
            unique: cf.unique,
        });
    }
    if pf.db_comment != cf.db_comment {
        out.push(SchemaChange::AlterColumnComment {
            table: table.to_owned(),
            column: cf.column.clone(),
            from: pf.db_comment.clone(),
            to: cf.db_comment.clone(),
        });
    }
    // Same FK, new action; `None → Some` included, or an upgrade never gets it (#1557).
    if let (Some(p), Some(c)) = (&pf.fk, &cf.fk) {
        if fk_identity(p) == fk_identity(c)
            && !same_on_delete(p.on_delete.as_deref(), c.on_delete.as_deref())
        {
            out.push(SchemaChange::AlterFkOnDelete {
                table: table.to_owned(),
                column: cf.column.clone(),
                from: p.on_delete.clone(),
                to: c.on_delete.clone(),
            });
        }
    }
    // primary_key, min, max, fk, auto changes still reach
    // `detect_unsupported_field_changes` and surface as the v0.3.1
    // hard error — ALTER PRIMARY KEY and CHECK manipulation are
    // dialect-fiddly and need a follow-up slice.
}

/// Detect column metadata changes that even v0.4 can't yet represent
/// — primary-key flips, `min`/`max` (CHECK) changes, FK target
/// changes, `Auto<T>` add/remove. v0.4 added concrete `AlterColumn*`
/// variants for type/nullable/default/max_length, so those are now
/// handled by `detect_changes` and don't surface here. The remaining
/// items still warrant a clear hard-error pointing at a future slice.
///
/// Returns one human-readable diff line per detected change. Empty on
/// success. `make_migrations_from` rejects any non-empty result —
/// otherwise these changes would silently no-op (the field still
/// exists so `detect_changes` skips it; the metadata diff is invisible
/// without explicit ops).
#[must_use]
pub fn detect_unsupported_field_changes(
    prev: &SchemaSnapshot,
    current: &SchemaSnapshot,
) -> Vec<String> {
    let mut out = Vec::new();
    for ct in &current.tables {
        let Some(pt) = prev.table(&ct.name) else {
            continue;
        };
        for cf in &ct.fields {
            let Some(pf) = pt.field(&cf.column) else {
                continue;
            };
            push_field_diffs(&ct.name, pf, cf, &mut out);
        }
    }
    // A junction that becomes a model's table, or back: the differ would
    // drop the old table with its rows and create the new one empty.
    for pm in &prev.m2m_tables {
        if current.table(&pm.through).is_some() && current.m2m_table(&pm.through).is_none() {
            out.push(format!(
                "M2M junction `{}` is now a model's table; its rows would be dropped. Move \
                 them by hand (see \"Switching an existing junction to a through model\" in \
                 docs/models.md)",
                pm.through
            ));
        }
    }
    for pt in &prev.tables {
        if current.m2m_table(&pt.name).is_some() && current.table(&pt.name).is_none() {
            out.push(format!(
                "table `{}` is now an auto-created M2M junction; its rows would be dropped. \
                 Keep the model and name it in `through = Model`",
                pt.name
            ));
        }
    }
    // A self-referencing junction with both columns renamed: which end is
    // which is unknown, and a Drop + Create would lose its rows (#2245).
    for pm in prev.m2m_tables.iter().filter(|m| is_self_ref(m)) {
        let Some(cm) = current.m2m_table(&pm.through) else {
            continue;
        };
        if cm != pm && is_self_ref(cm) && cm.src_table == pm.src_table {
            if m2m_renames(pm, cm).is_none() {
                out.push(format!(
                    "self-referencing M2M `{}` renamed both columns (`{}`, `{}` → `{}`, `{}`); \
                     rename one per migration, or write the RenameColumn ops by hand",
                    pm.through, pm.src_col, pm.dst_col, cm.src_col, cm.dst_col
                ));
            }
        }
    }
    out
}

fn push_field_diffs(table: &str, pf: &FieldSnapshot, cf: &FieldSnapshot, out: &mut Vec<String>) {
    let col = &cf.column;
    // type / nullable / default / max_length are handled by
    // `detect_changes` as `AlterColumn*` ops in v0.4 — don't
    // re-surface them here. The remaining items still need a
    // dedicated slice (PK alters, CHECK alters, FK alters, Auto
    // wrap/unwrap on existing columns).
    if pf.primary_key != cf.primary_key {
        out.push(format!(
            "`{table}.{col}` primary_key changed: {} → {}",
            pf.primary_key, cf.primary_key
        ));
    }
    if pf.min != cf.min {
        out.push(format!(
            "`{table}.{col}` min changed: {:?} → {:?}",
            pf.min, cf.min
        ));
    }
    if pf.max != cf.max {
        out.push(format!(
            "`{table}.{col}` max changed: {:?} → {:?}",
            pf.max, cf.max
        ));
    }
    // Identity only: an `on_delete` change is an `AlterFkOnDelete` op (#1557).
    if pf.fk.as_ref().map(fk_identity) != cf.fk.as_ref().map(fk_identity) {
        out.push(format!(
            "`{table}.{col}` fk changed: {:?} → {:?}",
            pf.fk, cf.fk
        ));
    }
    if pf.auto != cf.auto {
        out.push(format!(
            "`{table}.{col}` auto changed: {} → {}",
            pf.auto, cf.auto
        ));
    }
    // No backend alters a generated expression in place (#2239).
    if pf.generated_as != cf.generated_as {
        out.push(format!(
            "`{table}.{col}` generated_as changed: {:?} → {:?}",
            pf.generated_as, cf.generated_as
        ));
    }
    // `unique` changes are handled by `detect_changes` as
    // `AlterColumnUnique` ops — not surfaced here.
}

/// Render a list of [`SchemaChange`]s as Postgres DDL strings ready to
/// execute. The `current` snapshot is consulted to read field metadata
/// for each `AddColumn` and `CreateTable` (so we know type, nullability,
/// bounds, defaults, etc.).
///
/// **Order is preserved** — this function is order-preserving: changes
/// come out in the same order they came in, with the single exception
/// that FK constraint ALTERs for new tables are appended at the end (so
/// they run after every CREATE TABLE in the batch). Callers that care
/// about dependency-safe ordering (CREATE before ADD COLUMN, DROP COLUMN
/// before DROP TABLE) should hand the changes in already in that order.
/// [`detect_changes`] does that by construction.
///
/// # Errors
/// Returns an error string describing any unsupported change shape (e.g.
/// `AddColumn` referring to a missing field — shouldn't happen if the
/// snapshot was produced by `from_registry`, but worth surfacing).
pub fn render_changes(
    changes: &[SchemaChange],
    current: &SchemaSnapshot,
) -> Result<Vec<String>, String> {
    let RenderedBatch {
        mut immediate,
        deferred_fks,
        warnings: _,
        // Postgres never rebuilds.
        rebuild: _,
    } = render_changes_split(changes, current)?;
    immediate.extend(deferred_fks);
    Ok(immediate)
}

/// DDL rendered for one batch of [`SchemaChange`]s, with FK
/// constraint ALTERs split out from the immediate statements.
///
/// Callers that apply changes one-at-a-time (e.g. the runner walking
/// a `Migration::forward` list interleaved with data ops) need this
/// to defer FK ALTERs until **all** sibling `CreateTable`s in the
/// migration have run — otherwise an early `CreateTable` would emit
/// its FK ALTER referencing a table that hasn't been created yet.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct RenderedBatch {
    /// DDL to execute now, in the order it appears here.
    pub immediate: Vec<String>,
    /// FK `ALTER TABLE … ADD CONSTRAINT … FOREIGN KEY` statements
    /// for new tables in this batch. Run them after every other
    /// migration op has executed so the referenced tables exist.
    pub deferred_fks: Vec<String>,
    /// Non-fatal advisories the writer surfaced during rendering —
    /// e.g. "MySQL has no partial-index syntax; emitted plain UNIQUE
    /// INDEX, add an application-level uniqueness check". Issue #265
    /// / T1.3. Empty when there's nothing to flag.
    pub warnings: Vec<String>,
    /// A SQLite table rebuild that runs after `immediate`, for a change
    /// the engine cannot `ALTER` in place.
    pub rebuild: Option<super::rebuild::TableRebuild>,
}

impl RenderedBatch {
    /// One rebuild per batch: a second would silently replace the first.
    fn set_rebuild(&mut self, rebuild: super::rebuild::TableRebuild) -> Result<(), String> {
        if self.rebuild.is_some() {
            return Err(format!(
                "rebuilding `{}` needs a batch of its own; render SQLite changes one at a time",
                rebuild.table()
            ));
        }
        self.rebuild = Some(rebuild);
        Ok(())
    }
}

/// Same as [`render_changes`] but keeps FK ALTER constraints in a
/// separate bucket so callers can defer them.
///
/// # Errors
/// As [`render_changes`].
pub fn render_changes_split(
    changes: &[SchemaChange],
    current: &SchemaSnapshot,
) -> Result<RenderedBatch, String> {
    // v0.38 — PG-default for back-compat. The migration runner's
    // per-pool apply paths route through `render_changes_split_with_dialect`
    // with the live `&dyn Dialect` so the emitted DDL matches the
    // backend executing it (bootstrap CREATE TABLE was
    // emitting `BIGSERIAL` / `TIMESTAMPTZ` on SQLite, which SQLite
    // accepts as NUMERIC affinity columns but then rejects NULL
    // inserts because `BIGSERIAL` doesn't carry the SQLite-specific
    // `INTEGER PRIMARY KEY AUTOINCREMENT` semantics).
    render_changes_split_with_dialect(changes, current, &crate::sql::Postgres)
}

/// v0.38 — dialect-aware counterpart of [`render_changes_split`].
/// The runner's `apply_atomic_pool` / `apply_nonatomic_pool` match
/// arms pass `pool.dialect()` so a SQLite bootstrap migration emits
/// `INTEGER PRIMARY KEY AUTOINCREMENT` for `Auto<i64>` PKs (was
/// `BIGSERIAL`, which SQLite typed as NUMERIC and then rejected
/// NULL inserts into).
///
/// It has no before-snapshot, so a MySQL column drop lacks its FK drop;
/// [`super::render_changes_between`] has one (#2026).
///
/// # Errors
/// As [`render_changes_split`].
pub fn render_changes_split_with_dialect(
    changes: &[SchemaChange],
    current: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> Result<RenderedBatch, String> {
    render_changes_split_inner(
        changes,
        current,
        dialect,
        At::default(),
        false,
        false,
        RunModify::Own,
    )
}

/// As [`render_changes_split_with_dialect`], but every table is named
/// where `at` puts it, so it cannot resolve through `search_path` to a
/// same-named table elsewhere.
pub(crate) fn render_changes_split_in_schema(
    changes: &[SchemaChange],
    current: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Result<RenderedBatch, String> {
    render_changes_split_inner(changes, current, dialect, at, false, true, RunModify::Own)
}

/// As [`render_changes_split_in_schema`] for tables with no rows, where a
/// NOT NULL column needs no default (#2066).
pub(crate) fn render_changes_split_for_empty(
    changes: &[SchemaChange],
    current: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Result<RenderedBatch, String> {
    render_changes_split_inner(changes, current, dialect, at, true, true, RunModify::Own)
}

/// An op's share of the one MySQL `MODIFY` its run of same-column alters writes.
#[derive(Clone, Copy)]
pub(crate) enum RunModify<'a> {
    /// Not in a run: the changes rendered say it all.
    Own,
    /// Writes it; `not_null` when another op of the run turns the column NOT
    /// NULL, `fill_after` when the run retypes it too, so NULLs fill in the new type.
    Emit { not_null: bool, fill_after: bool },
    /// Another op of the run writes it for `(table, column)`.
    Skip(&'a str, &'a str),
}

/// Where a MySQL `MODIFY` fills the column's NULLs with its default.
#[derive(Clone, Copy, PartialEq)]
enum NullFill {
    /// It is not turning NOT NULL: a column that already is holds no NULL.
    None,
    Before,
    /// Between a NULL-able retype and the NOT NULL one.
    AfterRetype,
}

/// The runner's render of one op, with its share of a run's `MODIFY`.
pub(crate) fn render_changes_split_step(
    changes: &[SchemaChange],
    current: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
    empty_tables: bool,
    run: RunModify<'_>,
) -> Result<RenderedBatch, String> {
    render_changes_split_inner(changes, current, dialect, at, empty_tables, true, run)
}

/// Whether a vector/geometry size change is TEXT to TEXT on `dialect`.
pub(crate) fn sized_type_noop(
    from: &str,
    to: &str,
    f: &FieldSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> bool {
    let sized = |name: &str| {
        matches!(
            super::snapshot::field_type_from_name(name),
            Some(crate::core::FieldType::Vector(_) | crate::core::FieldType::Geometry(_))
        )
    };
    let old = FieldSnapshot {
        ty: from.to_owned(),
        ..f.clone()
    };
    sized(from)
        && sized(to)
        && sql_type_with_dialect(&old, dialect) == sql_type_with_dialect(f, dialect)
}

/// Where v1 DDL names a table: in the run's Postgres `schema`, so
/// `search_path` cannot pick another, unless the migration places it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct At<'a> {
    schema: Option<&'a str>,
    placed: Option<&'a super::places::Placed>,
    /// A dropped table takes nothing along: no `CASCADE`.
    bare_drops: bool,
}

impl<'a> At<'a> {
    pub(crate) fn new(schema: Option<&'a str>, placed: Option<&'a super::places::Placed>) -> Self {
        Self {
            schema,
            placed,
            bare_drops: false,
        }
    }

    /// The same places, where a table drop fails when something uses the table.
    pub(crate) fn bare_drops(self, on: bool) -> Self {
        Self {
            bare_drops: on,
            ..self
        }
    }

    /// In `schema`, with no placed table.
    pub(crate) fn in_schema(schema: Option<&'a str>) -> Self {
        Self::new(schema, None)
    }

    /// The run's schema; placed tables are in theirs.
    #[cfg_attr(not(any(feature = "postgres", feature = "mysql")), allow(dead_code))]
    pub(crate) fn schema(self) -> Option<&'a str> {
        self.schema
    }

    /// The migration's placed tables, if any.
    pub(crate) fn placed(self) -> Option<&'a super::places::Placed> {
        self.placed
    }

    /// The same places with no run schema: a name the backend resolves itself.
    pub(crate) fn placed_only(self) -> Self {
        Self::new(None, self.placed).bare_drops(self.bare_drops)
    }

    /// `table` in the run's schema, unless placed elsewhere or a shared
    /// registry table, which resolves through `search_path`.
    pub(crate) fn table(self, table: &'a str) -> crate::sql::TableTarget<'a> {
        self.name_in(table, table)
    }

    /// `name` (a table or index) in the schema [`Self::table`] puts `table` in.
    pub(crate) fn name_in(self, table: &str, name: &'a str) -> crate::sql::TableTarget<'a> {
        if let Some(physical) = self.placed.and_then(|p| p.schema_of(table)) {
            return crate::sql::TableTarget::in_schema(Some(physical), name);
        }
        let shared = || {
            crate::core::ModelEntry::for_table(table)
                .is_some_and(|e| e.schema.scope == crate::core::ModelScope::Registry)
        };
        crate::sql::TableTarget::in_schema(self.schema.filter(|_| !shared()), name)
    }

    /// `table` quoted as the subject of a statement: a bare name is the
    /// connection's own, so the own database is never spelled.
    pub(crate) fn quoted(self, dialect: &dyn crate::sql::Dialect, table: &'a str) -> String {
        self.table(table).quoted(dialect)
    }

    /// The quoted `REFERENCES` target of `table`.
    pub(crate) fn fk(self, dialect: &dyn crate::sql::Dialect, table: &'a str) -> String {
        let at = self.table(table);
        // MySQL reads a bare name in the child's database, which for a
        // placed table is not the connection's.
        match self.placed {
            Some(p) if at.schema().is_none() && dialect.kind() == DialectKind::Mysql => {
                crate::sql::TableTarget::in_schema(Some(p.own()), table).quoted(dialect)
            }
            _ => at.quoted(dialect),
        }
    }
}

/// An `AlterColumn*` on MySQL or SQLite (#1676). MySQL restates the whole
/// column with `MODIFY COLUMN`; SQLite rebuilds the table into `current`.
fn alter_column_elsewhere(
    change: &SchemaChange,
    table: &str,
    f: &FieldSnapshot,
    current: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
    unique_names: &UniqueNames,
    restated: &mut Vec<(String, String)>,
    fill: NullFill,
    out: &mut RenderedBatch,
) -> Result<(), String> {
    let unique = match change {
        SchemaChange::AlterColumnUnique { unique, .. } => Some(*unique),
        _ => None,
    };
    if let Some(rebuild) = super::rebuild::TableRebuild::needed(dialect, current, table) {
        let mut rebuild = rebuild?;
        // An AddColumn's unique index would come back from the catalog,
        // under whatever name a rename left it.
        if unique == Some(false) {
            rebuild = rebuild.dropping_unique(&f.column, declared_indexes(current, table));
        }
        if !f.nullable && f.generated_as.is_none() {
            if let Some(expr) = &f.default {
                let value = render_column_default(expr, &f.ty, f.max_length, dialect);
                let col = dialect.quote_ident(&f.column);
                rebuild = rebuild.copy_as(&f.column, format!("COALESCE({col}, {value})"));
            }
        }
        return out.set_rebuild(rebuild);
    }
    // MySQL refuses to change an FK column's type (3780) or drop its index
    // (1553) under the FK; the runner drops it, and it comes back here.
    let under_fk = matches!(
        change,
        SchemaChange::AlterColumnType { .. }
            | SchemaChange::AlterColumnMaxLength { .. }
            | SchemaChange::AlterColumnUnique { unique: false, .. }
    );
    if let Some(rel) = f.fk.as_ref().filter(|_| under_fk) {
        // A retype and a resize of one column both get here: added twice is error 1826.
        let fk = field_fk_sql(table, &f.column, rel, dialect, at)?;
        if !out.deferred_fks.contains(&fk) {
            out.deferred_fks.push(fk);
        }
    }
    match unique {
        Some(true) => {
            let name = unique_names.get(table, &f.column)?;
            out.immediate.push(dialect.add_unique_constraint_sql(
                at.table(table),
                &name,
                &f.column,
            ));
        }
        // The runner drops it by its name in the catalog.
        Some(false) => {}
        // One MODIFY per column carries every change to it: each is a table copy.
        None if restated.iter().any(|(t, c)| t == table && *c == f.column) => {}
        None => {
            restated.push((table.to_owned(), f.column.clone()));
            let modify = |f: &FieldSnapshot| {
                format!(
                    "ALTER TABLE {} MODIFY COLUMN {}",
                    at.quoted(dialect, table),
                    column_definition(f, dialect, DefaultText::Translate)
                )
            };
            let fills = fill != NullFill::None && !f.nullable && f.default.is_some();
            match fill {
                // The fill value may not fit the old type: retype NULL-able first.
                NullFill::AfterRetype if fills => {
                    let open = FieldSnapshot {
                        nullable: true,
                        ..f.clone()
                    };
                    out.immediate.push(modify(&open));
                    out.immediate.push(fill_nulls_sql(table, f, dialect, at));
                }
                _ if fills => out.immediate.push(fill_nulls_sql(table, f, dialect, at)),
                _ => {}
            }
            out.immediate.push(modify(f));
        }
    }
    Ok(())
}

/// PG's `COMMENT ON COLUMN` for `f`; MySQL inlines it and SQLite has none (#2270).
fn column_comment(
    table: crate::sql::TableTarget<'_>,
    f: &FieldSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> Option<String> {
    let comment = f.db_comment.as_deref()?;
    dialect.column_comment_statement(table, &f.column, comment)
}

/// The indexes `current` declares on `table`, which a UNIQUE drop keeps.
pub(crate) fn declared_indexes(current: &SchemaSnapshot, table: &str) -> Vec<String> {
    current
        .indexes
        .iter()
        .filter(|i| i.table == table)
        .map(|i| i.name.clone())
        .collect()
}

/// How a `DEFAULT` reaches DDL: v1 snapshots hold PG spelling; v2 files
/// hold the backend's own text, which is never translated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DefaultText {
    Translate,
    // Engine v2's renderer, wired to the runner in a later phase 1 branch.
    #[cfg_attr(not(test), allow(dead_code))]
    AsWritten,
}

/// `<column> <type> [DEFAULT …] [NOT NULL] [COMMENT …]`, as CREATE TABLE
/// writes it, for MySQL's `MODIFY COLUMN`; PK and CHECK stay where they are.
pub(crate) fn column_definition(
    f: &FieldSnapshot,
    dialect: &dyn crate::sql::Dialect,
    defaults: DefaultText,
) -> String {
    let mut sql = format!(
        "{} {}",
        dialect.quote_ident(&f.column),
        sql_type_with_dialect(f, dialect)
    );
    if let Some(expr) = &f.generated_as {
        dialect.write_generated_column(&mut sql, expr, f.nullable);
    } else {
        if let Some(expr) = &f.default {
            let rendered = match defaults {
                DefaultText::Translate => render_column_default(expr, &f.ty, f.max_length, dialect),
                DefaultText::AsWritten => expr.clone(),
            };
            let _ = write!(sql, " DEFAULT {rendered}");
        }
        if !f.nullable {
            sql.push_str(" NOT NULL");
        }
    }
    if let Some(comment) = &f.db_comment {
        if let Some(inline) = dialect.write_inline_column_comment(comment) {
            sql.push_str(&inline);
        }
    }
    sql
}

/// Who holds each UNIQUE name in `current`. Two columns that shorten to
/// one name are refused: PG would reject the second, and SQLite's
/// `DROP INDEX` for one would drop the other's.
struct UniqueNames {
    holders: std::collections::HashMap<String, Vec<String>>,
}

impl UniqueNames {
    fn new(current: &SchemaSnapshot) -> Self {
        let mut holders: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for t in &current.tables {
            for f in t
                .fields
                .iter()
                .filter(|f| f.unique && !f.primary_key && f.generated_as.is_none())
            {
                holders
                    .entry(super::ddl::unique_constraint_name(&t.name, &f.column))
                    .or_default()
                    .push(format!("`{}.{}`", t.name, f.column));
            }
        }
        for idx in &current.indexes {
            holders
                .entry(idx.name.clone())
                .or_default()
                .push(format!("index `{}`", idx.name));
        }
        Self { holders }
    }

    /// The UNIQUE name for `table.column`, unless something else holds it.
    fn get(&self, table: &str, column: &str) -> Result<String, String> {
        let name = super::ddl::unique_constraint_name(table, column);
        let me = format!("`{table}.{column}`");
        let others: Vec<&str> = self
            .holders
            .get(&name)
            .into_iter()
            .flatten()
            .map(String::as_str)
            .filter(|h| *h != me)
            .collect();
        if others.is_empty() {
            return Ok(name);
        }
        Err(format!(
            "the UNIQUE on {me} is named `{name}`, which {} also uses; \
             rename a table or column, or declare one as a named unique index",
            others.join(", ")
        ))
    }
}

/// Who holds each FK name in `current`, where `dialect` wants it unique:
/// per table on PG, per database on MySQL. Two FKs cut to one 63-byte
/// name are refused before any DDL runs (#2245).
struct FkNames {
    holders: std::collections::HashMap<(String, String), Vec<String>>,
    per_database: bool,
}

impl FkNames {
    fn new(current: &SchemaSnapshot, dialect: &dyn crate::sql::Dialect) -> Self {
        let mut names = Self {
            holders: std::collections::HashMap::new(),
            per_database: dialect.kind() == DialectKind::Mysql,
        };
        // SQLite's inline FK names need not be unique.
        if dialect.inline_fks_in_create_table() {
            return names;
        }
        for t in &current.tables {
            for f in t.fields.iter().filter(|f| f.fk.is_some()) {
                let name = super::ddl::fk_constraint_name(&t.name, &f.column);
                names.hold(&t.name, name, format!("`{}.{}`", t.name, f.column));
            }
            for c in &t.composite_fks {
                names.hold(
                    &t.name,
                    c.name.clone(),
                    format!("`{}` FK `{}`", t.name, c.name),
                );
            }
        }
        for m in &current.m2m_tables {
            for col in [&m.src_col, &m.dst_col] {
                let name = super::ddl::fk_constraint_name(&m.through, col);
                names.hold(&m.through, name, format!("`{}.{col}`", m.through));
            }
        }
        names
    }

    fn key(&self, table: &str, name: String) -> (String, String) {
        let scope = if self.per_database { "" } else { table };
        (scope.to_owned(), name)
    }

    fn hold(&mut self, table: &str, name: String, holder: String) {
        let key = self.key(table, name);
        self.holders.entry(key).or_default().push(holder);
    }

    /// Fails if another FK holds the name of the one on `table.column`.
    fn check(&self, table: &str, column: &str) -> Result<(), String> {
        let name = super::ddl::fk_constraint_name(table, column);
        let me = format!("`{table}.{column}`");
        let others: Vec<&str> = self
            .holders
            .get(&self.key(table, name.clone()))
            .into_iter()
            .flatten()
            .map(String::as_str)
            .filter(|h| *h != me)
            .collect();
        if others.is_empty() {
            return Ok(());
        }
        Err(format!(
            "the FK on {me} is named `{name}`, which {} also uses; rename a table or column",
            others.join(", ")
        ))
    }
}

fn render_changes_split_inner(
    changes: &[SchemaChange],
    current: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
    empty_tables: bool,
    // The runner drops a UNIQUE by its catalog name; offline, the usual one.
    by_catalog: bool,
    run: RunModify<'_>,
) -> Result<RenderedBatch, String> {
    let mut out = RenderedBatch::default();
    let mut restated: Vec<(String, String)> = match run {
        RunModify::Skip(t, c) => vec![(t.to_owned(), c.to_owned())],
        _ => Vec::new(),
    };
    let not_null: Vec<(&str, &str)> = changes
        .iter()
        .filter_map(|c| match c {
            SchemaChange::AlterColumnNullable {
                table,
                column,
                nullable: false,
            } => Some((table.as_str(), column.as_str())),
            _ => None,
        })
        .collect();
    let (run_not_null, run_fill_after) = match run {
        RunModify::Emit {
            not_null,
            fill_after,
        } => (not_null, fill_after),
        _ => (false, false),
    };
    let unique_names = UniqueNames::new(current);
    let fk_names = FkNames::new(current, dialect);
    // Once, before the first change that writes a CITEXT column (#2240).
    let mut ci_extension = dialect.ci_text_extension_sql();
    for change in changes {
        if writes_ci_text(change, current) {
            out.immediate.extend(ci_extension.take().map(str::to_owned));
        }
        check_key_sizes(change, current, dialect)?;
        match change {
            SchemaChange::CreateTable(name) => {
                let table = current.table(name).ok_or_else(|| {
                    format!("CreateTable for `{name}` but no snapshot entry for it")
                })?;
                for f in table
                    .fields
                    .iter()
                    .filter(|f| f.unique && !f.primary_key && f.generated_as.is_none())
                {
                    unique_names.get(name, &f.column)?;
                }
                for f in table.fields.iter().filter(|f| f.fk.is_some()) {
                    fk_names.check(name, &f.column)?;
                }
                out.immediate
                    .push(create_table_sql_from_snapshot_with_dialect(
                        table, dialect, at,
                    ));
                for f in &table.fields {
                    out.immediate
                        .extend(column_comment(at.table(name), f, dialect));
                }
                if let Some(comment) = &table.db_table_comment {
                    out.immediate
                        .extend(dialect.table_comment_statement(at.table(name), comment));
                }
                if !dialect.inline_fks_in_create_table() {
                    out.deferred_fks
                        .extend(constraints_sql_from_snapshot(table, dialect, at)?);
                }
            }
            SchemaChange::DropColumn { table, column } => {
                // SQLite refuses to drop an indexed column; AddColumn's
                // unique index is the one this renderer creates (#1877).
                // Skipped when another column now holds the name.
                if let Some(name) = unique_names
                    .get(table, column)
                    .ok()
                    .filter(|_| dialect.kind() == DialectKind::Sqlite)
                {
                    out.immediate.push(format!(
                        "DROP INDEX IF EXISTS {}",
                        dialect.quote_ident(&name)
                    ));
                }
                // SQLite's DROP COLUMN refuses a column in a table-level UNIQUE (#1982).
                if let Some(rebuild) = super::rebuild::TableRebuild::needed(dialect, current, table)
                {
                    out.set_rebuild(rebuild?.dropping(column))?;
                    continue;
                }
                out.immediate.push(format!(
                    "ALTER TABLE {} DROP COLUMN {}",
                    at.quoted(dialect, table),
                    dialect.quote_ident(column),
                ));
            }
            SchemaChange::AlterFkOnDelete { table, column, .. } => {
                if let Some(rebuild) = super::rebuild::TableRebuild::needed(dialect, current, table)
                {
                    out.set_rebuild(rebuild?)?;
                    continue;
                }
                let rel = current
                    .table(table)
                    .and_then(|t| t.field(column))
                    .and_then(|f| f.fk.as_ref())
                    .ok_or_else(|| {
                        format!("AlterFkOnDelete for `{table}.{column}` but no FK in the snapshot")
                    })?;
                // The runner drops the live FK by its catalog name first.
                out.deferred_fks
                    .push(field_fk_sql(table, column, rel, dialect, at)?);
            }
            SchemaChange::AddColumn { table, column } => {
                let t = current.table(table).ok_or_else(|| {
                    format!("AddColumn for `{table}.{column}` but table missing in snapshot")
                })?;
                let f = t.field(column).ok_or_else(|| {
                    format!("AddColumn for `{table}.{column}` but field missing in snapshot")
                })?;
                // SQLite cannot ADD a STORED generated column (#559).
                if f.generated_as.is_some() {
                    if let Some(rebuild) =
                        super::rebuild::TableRebuild::needed(dialect, current, table)
                    {
                        out.set_rebuild(rebuild?)?;
                        continue;
                    }
                }
                if !f.nullable && f.default.is_none() && f.generated_as.is_none() && !empty_tables {
                    return Err(format!(
                        "AddColumn `{table}.{column}` is NOT NULL with no `default` — \
                         the database can't backfill existing rows. Pick one:\n  \
                         (1) Make the field `Option<…>` — column becomes nullable and existing \
                         rows get NULL.\n  \
                         (2) Set `#[rustango(default = \"…\")]` so existing rows get the \
                         default backfill.\n  \
                         (3) (dev iteration / fresh table only) Delete the pending migration \
                         JSON that emitted this `AddColumn`, then re-run `makemigrations` so \
                         `{column}` lands in the original `CreateTable` for `{table}`, or \
                         run `migrate --squash`.\n  \
                         Note: option (3) requires the column to NOT exist in the database \
                         yet (i.e. the `CreateTable` migration hasn't been applied, OR you're \
                         willing to drop and recreate the table). Option (1) or (2) is the \
                         right fix for any table that has production data.",
                    ));
                }
                // Old rows copy another column, not the default (stale SSO links).
                if let Some(from) = backfilled_from(table, f) {
                    let at = if dialect.kind() == DialectKind::Mysql {
                        at.placed_only()
                    } else {
                        at
                    };
                    out.immediate
                        .extend(add_column_copied(table, f, from, dialect, at));
                    // SQLite: the rebuild after the copy sets the default and NOT NULL.
                    if let Some(rebuild) =
                        super::rebuild::TableRebuild::needed(dialect, current, table)
                    {
                        out.set_rebuild(rebuild?)?;
                    }
                } else if dialect.kind() == DialectKind::Mysql && is_uuid_default(f) {
                    out.immediate.extend(add_column_backfilled(
                        table,
                        f,
                        dialect,
                        at.placed_only(),
                    ));
                } else if dialect.kind() == DialectKind::Mysql
                    && !f.nullable
                    && f.default.is_none()
                    && f.generated_as.is_none()
                {
                    // MySQL fills a NOT NULL ADD with '' or 0; MODIFY fails on a NULL row instead.
                    out.immediate.extend(add_column_then_not_null(
                        table,
                        f,
                        dialect,
                        at.placed_only(),
                    ));
                } else {
                    out.immediate.push(add_column_sql(table, f, dialect, at));
                }
                out.immediate
                    .extend(column_comment(at.table(table), f, dialect));
                if f.fk.is_some()
                    && dialect.inline_fks_in_create_table()
                    && inline_fk_on_add_column(f, dialect).is_none()
                {
                    out.warnings.push(format!(
                        "`{table}.{column}` is added without its FOREIGN KEY: SQLite refuses \
                         REFERENCES with a non-NULL default on a table with rows. Rebuild \
                         the table by hand to add it (#559)."
                    ));
                }
                // CREATE TABLE's UNIQUE and FK, which a bare ADD COLUMN lacks (#1877).
                if f.unique && !f.primary_key {
                    let name = unique_names.get(table, column)?;
                    out.immediate.push(dialect.add_unique_constraint_sql(
                        at.table(table),
                        &name,
                        column,
                    ));
                }
                if let Some(rel) =
                    f.fk.as_ref()
                        .filter(|_| !dialect.inline_fks_in_create_table())
                {
                    fk_names.check(table, column)?;
                    out.deferred_fks
                        .push(field_fk_sql(table, column, rel, dialect, at)?);
                }
            }
            SchemaChange::DropTable(name) => {
                // CASCADE is Postgres-only — MySQL's parser rejects the
                // keyword and SQLite has no equivalent. (Mirrors the gate in
                // `ddl::drop_table_sql_with_dialect` / `drop_all`.)
                let cascade = if dialect.kind() == DialectKind::Postgres && !at.bare_drops {
                    " CASCADE"
                } else {
                    ""
                };
                out.immediate
                    .push(format!("DROP TABLE {}{cascade}", at.quoted(dialect, name)));
            }
            SchemaChange::AlterColumnType { table, column, .. }
            | SchemaChange::AlterColumnNullable { table, column, .. }
            | SchemaChange::AlterColumnDefault { table, column, .. }
            | SchemaChange::AlterColumnMaxLength { table, column, .. }
            | SchemaChange::AlterColumnUnique { table, column, .. }
            | SchemaChange::AlterColumnComment { table, column, .. }
                if dialect.alters_by_rebuild() || dialect.modifies_whole_column() =>
            {
                // VARCHAR(n) and TEXT are one affinity there, and n is never enforced (#1220).
                // Nor has it column comments.
                if dialect.alters_by_rebuild()
                    && matches!(
                        change,
                        SchemaChange::AlterColumnMaxLength { .. }
                            | SchemaChange::AlterColumnComment { .. }
                    )
                {
                    continue;
                }
                let f = current
                    .table(table)
                    .and_then(|t| t.field(column))
                    .ok_or_else(|| {
                        format!("altering `{table}.{column}` but the snapshot has no such column")
                    })?;
                // A vector/geometry size change is TEXT to TEXT here.
                if let SchemaChange::AlterColumnType { from, to, .. } = change {
                    if sized_type_noop(from, to, f, dialect) {
                        continue;
                    }
                }
                alter_column_elsewhere(
                    change,
                    table,
                    f,
                    current,
                    dialect,
                    at,
                    &unique_names,
                    &mut restated,
                    match () {
                        _ if !run_not_null
                            && !not_null.contains(&(table.as_str(), column.as_str())) =>
                        {
                            NullFill::None
                        }
                        _ if run_fill_after => NullFill::AfterRetype,
                        _ => NullFill::Before,
                    },
                    &mut out,
                )?;
            }
            SchemaChange::AlterColumnType {
                table,
                column,
                from,
                to,
            } => {
                let field = current
                    .table(table)
                    .and_then(|t| t.field(column))
                    .filter(|f| f.ty == *to);
                // In `schema`, not whatever `search_path` finds (#2308).
                let target = at.quoted(dialect, table);
                // The old DEFAULT may not cast to the new type, so it goes
                // first and the new one comes back after (#2242). A serial
                // or generated column keeps its own.
                let default = field.filter(|f| !f.auto && f.generated_as.is_none());
                if default.is_some() {
                    out.immediate.push(format!(
                        r#"ALTER TABLE {target} ALTER COLUMN "{column}" DROP DEFAULT"#,
                    ));
                }
                // A string takes the field's whole type, so CITEXT (#2238) or
                // VARCHAR(n) (#2239). No `USING`: the assignment cast refuses
                // what `::VARCHAR(n)` would truncate.
                let string = field.filter(|_| to == "string");
                out.immediate.push(match string {
                    Some(f) => format!(
                        r#"ALTER TABLE {target} ALTER COLUMN "{column}" TYPE {}"#,
                        sql_type_with_dialect(f, dialect)
                    ),
                    None => {
                        use crate::core::FieldType::Geometry;
                        let pg_to = pg_type_for_ty_name(to);
                        let from_ty = super::snapshot::field_type_from_name(from);
                        let using = match (from_ty, super::snapshot::field_type_from_name(to)) {
                            // An untyped column's SRID-0 rows take the SRID; other SRIDs still fail.
                            (Some(Geometry(0)), Some(Geometry(srid))) if srid != 0 => format!(
                                r#"CASE WHEN ST_SRID("{column}") = 0 THEN ST_SetSRID("{column}", {srid}) ELSE "{column}" END::{pg_to}"#
                            ),
                            _ => format!(r#""{column}"::{pg_to}"#),
                        };
                        format!(
                            r#"ALTER TABLE {target} ALTER COLUMN "{column}" TYPE {pg_to} USING {using}"#,
                        )
                    }
                });
                if let Some(f) = default {
                    if let Some(expr) = &f.default {
                        let value = render_column_default(expr, &f.ty, f.max_length, dialect);
                        out.immediate.push(format!(
                            r#"ALTER TABLE {target} ALTER COLUMN "{column}" SET DEFAULT {value}"#,
                        ));
                    }
                }
                // A serial's sequence keeps its old type, so i32 → i64 still stops at 2^31 (#2245).
                if field.is_some_and(|f| f.auto) && super::snapshot::is_integer_ty(to) {
                    // A tagged body, so a `$$` in a name cannot end it.
                    const TAG: &str = "$rustango_seq$";
                    if target.contains(TAG) || column.contains(TAG) {
                        return Err(format!("`{table}.{column}`: a name cannot contain `{TAG}`"));
                    }
                    out.immediate.push(format!(
                        "DO {TAG} DECLARE s text := pg_get_serial_sequence({}, {}); BEGIN \
                         IF s IS NOT NULL THEN EXECUTE format('ALTER SEQUENCE %s AS {}', s); \
                         END IF; END {TAG}",
                        dialect.quote_literal(&target),
                        dialect.quote_literal(column),
                        pg_type_for_ty_name(to),
                    ));
                }
            }
            SchemaChange::AlterColumnNullable {
                table,
                column,
                nullable,
            } => {
                // Option<T> → T with a default: fill the NULLs first, or
                // SET NOT NULL fails on them (#1881).
                let field = current.table(table).and_then(|t| t.field(column));
                if let Some(f) = field.filter(|f| !*nullable && f.default.is_some()) {
                    out.immediate.push(fill_nulls_sql(table, f, dialect, at));
                }
                let action = if *nullable {
                    "DROP NOT NULL"
                } else {
                    "SET NOT NULL"
                };
                let target = at.quoted(dialect, table);
                out.immediate.push(format!(
                    r#"ALTER TABLE {target} ALTER COLUMN "{column}" {action}"#,
                ));
            }
            SchemaChange::AlterColumnDefault {
                table,
                column,
                from: _,
                to,
            } => {
                let target = at.quoted(dialect, table);
                match to {
                    Some(expr) => {
                        // Empty-string default → the literal `''`, not nothing
                        // (#1161), so we don't emit `SET DEFAULT ` (invalid).
                        let rendered: &str = if expr.is_empty() { "''" } else { expr };
                        out.immediate.push(format!(
                            r#"ALTER TABLE {target} ALTER COLUMN "{column}" SET DEFAULT {rendered}"#,
                        ));
                    }
                    None => out.immediate.push(format!(
                        r#"ALTER TABLE {target} ALTER COLUMN "{column}" DROP DEFAULT"#,
                    )),
                }
            }
            SchemaChange::AlterColumnMaxLength {
                table,
                column,
                from: _,
                to,
            } => {
                let ci = current
                    .table(table)
                    .and_then(|t| t.field(column))
                    .is_some_and(is_ci_text);
                let pg_to = match to {
                    _ if ci => dialect.ci_text_type(*to),
                    Some(n) => format!("VARCHAR({n})"),
                    None => "TEXT".into(),
                };
                // No `USING`: a `::VARCHAR(n)` cast truncates, and without
                // it PG refuses to shrink over longer values (#1878).
                let target = at.quoted(dialect, table);
                out.immediate.push(format!(
                    r#"ALTER TABLE {target} ALTER COLUMN "{column}" TYPE {pg_to}"#,
                ));
            }
            // An empty comment drops it on PG.
            SchemaChange::AlterColumnComment {
                table, column, to, ..
            } => out.immediate.extend(dialect.column_comment_statement(
                at.table(table),
                column,
                to.as_deref().unwrap_or(""),
            )),
            SchemaChange::AlterTableComment { table, to, .. } => out.immediate.extend(
                dialect.alter_table_comment_statement(at.table(table), to.as_deref().unwrap_or("")),
            ),
            SchemaChange::AlterColumnUnique {
                table,
                column,
                unique,
            } => {
                // The runner drops the name it finds in the catalog (#2133).
                if *unique {
                    let name = unique_names.get(table, column)?;
                    out.immediate.push(dialect.add_unique_constraint_sql(
                        at.table(table),
                        &name,
                        column,
                    ));
                } else if !by_catalog {
                    out.immediate.push(format!(
                        "ALTER TABLE {} DROP CONSTRAINT {}",
                        at.quoted(dialect, table),
                        dialect.quote_ident(&unique_names.get(table, column)?),
                    ));
                }
            }
            // Both renames are genuinely portable — MySQL and SQLite
            // (3.25+) support them — so unlike the `AlterColumn*` arms
            // above there is nothing to guard. What they need is the
            // dialect's quoting, which they did not have: the literal
            // `"` here is a string delimiter on MySQL, so
            // `ALTER TABLE "post" RENAME TO "article"` is `ERROR 1064`,
            // the same failure as #1461 in the `DropCheckConstraint`
            // arm of this same match (#559).
            //
            // Named rather than counted, because the count has now been
            // wrong twice: it said "two arms further down" (#1507), and
            // the correction said "three arms sit between them" when it
            // is four (#1606 review). A position that moves whenever an
            // arm is added does not belong in a comment.
            SchemaChange::RenameTable { old_name, new_name } => {
                // MySQL moves a table renamed to a bare name into the
                // connection's database, so a table elsewhere keeps its
                // database; Postgres takes only a bare name.
                let new = if dialect.kind() == DialectKind::Mysql {
                    at.quoted(dialect, new_name)
                } else {
                    dialect.quote_ident(new_name)
                };
                out.immediate.push(format!(
                    "ALTER TABLE {} RENAME TO {new}",
                    at.quoted(dialect, old_name),
                ));
            }
            SchemaChange::RenameColumn {
                table,
                old_column,
                new_column,
            } => {
                out.immediate.push(format!(
                    "ALTER TABLE {} RENAME COLUMN {} TO {}",
                    at.quoted(dialect, table),
                    dialect.quote_ident(old_column),
                    dialect.quote_ident(new_column),
                ));
            }
            SchemaChange::CreateIndex {
                name,
                table,
                columns,
                unique,
                method,
                where_clause,
                include,
            } => {
                let unique_kw = if *unique { "UNIQUE " } else { "" };
                // No `IF NOT EXISTS`: it skipped an index whose name another
                // index holds, as MySQL never did. `ensure` adds it back.
                let cols = columns
                    .iter()
                    .map(|c| dialect.quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                // InnoDB takes `USING HASH` and builds a btree, so the
                // index would not be what the migration says.
                if dialect.kind() == DialectKind::Mysql && method.eq_ignore_ascii_case("hash") {
                    return Err(format!(
                        "index {name:?} on `{table}` uses method `hash`, which MySQL's InnoDB \
                         silently builds as a btree; declare it `btree` to run on MySQL"
                    ));
                }
                // `USING <method>` — emit only when non-default and
                // the dialect honours the keyword. Backends that
                // don't support the method silently fall through to
                // their default (btree); see `IndexMethod` docs.
                let using = dialect.index_method_clause(method);
                // Partial-index `WHERE <expr>` — issue #265 / T1.3.
                // PG / SQLite ship native partial indexes; MySQL has
                // no equivalent (the writer drops the clause + emits
                // a warning so the rest of the migration still
                // applies). The dialect controls inclusion.
                let where_suffix = if let Some(expr) = where_clause {
                    if dialect.supports_partial_index() {
                        format!(" WHERE {expr}")
                    } else {
                        out.warnings.push(format!(
                            "index {name:?} declares a partial WHERE \
                             clause ({expr:?}); {} has no partial-index \
                             syntax — emitting plain UNIQUE INDEX. Add \
                             an application-level uniqueness check to \
                             cover the partition.",
                            dialect.name()
                        ));
                        String::new()
                    }
                } else {
                    String::new()
                };
                // Covering-index `INCLUDE (cols)` — PG 11+ ships it.
                // SQLite + MySQL lack it; the writer drops the clause
                // with a warning so the rest of the migration still
                // applies. Routes through the dialect via the new
                // `supports("covering_index")` capability token —
                // Postgres's `supports` override advertises it under
                // the same name (`expression_index`-adjacent), but
                // PG-specific. The simplest gate is the existing
                // `dialect.kind() == DialectKind::Postgres` since covering
                // indexes are PG-only across rustango's matrix.
                let include_suffix = if include.is_empty() {
                    String::new()
                } else if dialect.kind() == DialectKind::Postgres {
                    let cols = include
                        .iter()
                        .map(|c| dialect.quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(" INCLUDE ({cols})")
                } else {
                    out.warnings.push(format!(
                        "index {name:?} declares INCLUDE ({}); {} has \
                         no covering-index syntax — emitting plain \
                         index. Add a redundant non-key column to the \
                         key tuple if you need the cover.",
                        include.join(", "),
                        dialect.name()
                    ));
                    String::new()
                };
                out.immediate.push(format!(
                    "CREATE {unique_kw}INDEX {} ON {}{} ({cols}){include_suffix}{where_suffix}",
                    dialect.quote_ident(name),
                    // In the table's schema, not whatever `search_path` finds first.
                    at.quoted(dialect, table),
                    using,
                ));
            }
            SchemaChange::DropIndex { name, table } => {
                // MySQL needs `DROP INDEX <name> ON <table>` and rejects
                // `IF EXISTS` on it. PostgreSQL and SQLite drop by name.
                if dialect.kind() == DialectKind::Mysql {
                    if table.is_empty() {
                        return Err(format!(
                            "DropIndex for `{name}` carries no table, and MySQL needs one \
                             (`DROP INDEX <name> ON <table>`). This migration file was \
                             written before #1588 added the field. Add \
                             `\"table\": \"<owning table>\"` beside `\"name\"` in the \
                             DropIndex op, or regenerate the migration. PostgreSQL and \
                             SQLite apply the file unchanged."
                        ));
                    }
                    out.immediate.push(format!(
                        "DROP INDEX {} ON {}",
                        dialect.quote_ident(name),
                        at.quoted(dialect, table),
                    ));
                    continue;
                }
                out.immediate.push(format!(
                    "DROP INDEX IF EXISTS {}",
                    at.name_in(table, name).quoted(dialect)
                ));
            }
            // SQLite takes CHECKs and composite FKs only in `CREATE TABLE` (#2127).
            SchemaChange::AddCheckConstraint { table, .. }
            | SchemaChange::DropCheckConstraint { table, .. }
            | SchemaChange::AddCompositeFk { table, .. }
            | SchemaChange::DropCompositeFk { table, .. }
                if dialect.alters_by_rebuild() =>
            {
                // A drop on a table this migration drops goes with the table.
                let dropped = matches!(
                    change,
                    SchemaChange::DropCheckConstraint { .. } | SchemaChange::DropCompositeFk { .. }
                ) && current.table(table).is_none();
                if dropped {
                    continue;
                }
                if let Some(rebuild) = super::rebuild::TableRebuild::needed(dialect, current, table)
                {
                    out.set_rebuild(rebuild?)?;
                }
            }
            SchemaChange::AddCheckConstraint { name, table, expr } => {
                out.immediate.push(format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} CHECK ({expr})",
                    at.quoted(dialect, table),
                    dialect.quote_ident(name),
                ));
            }
            SchemaChange::DropCheckConstraint { name, table } => {
                // The dialect owns both halves: whether it can drop a
                // constraint at all, and how it spells it. `None` is
                // SQLite saying it has no `ALTER TABLE DROP CONSTRAINT`.
                //
                // This arm used to branch on SQLite
                // itself and then hand-write the statement — which is
                // how it came to send PostgreSQL syntax to MySQL (#559).
                let Some(sql) = dialect.drop_check_constraint_sql(at.table(table), name) else {
                    return Err(format!(
                        "DropCheckConstraint for `{table}.{name}` is not yet supported on \
                         dialect `{}`. That dialect has no `ALTER TABLE DROP CONSTRAINT` \
                         syntax. Workaround: emit a hand-written `Operation::Data` (RunSQL) \
                         that rebuilds the table without the CHECK. Tracked in #559.",
                        dialect.name()
                    ));
                };
                out.immediate.push(sql);
            }
            SchemaChange::AddExclusionConstraint {
                name,
                table,
                using,
                elements,
                where_clause,
            } => {
                if dialect.kind() != DialectKind::Postgres {
                    // MySQL + SQLite have no EXCLUDE constraint. Emit
                    // nothing and warn so the rest of the migration
                    // applies cleanly; the user's app is responsible
                    // for porting the constraint to an
                    // application-level check (transaction-scoped
                    // SELECT + UPDATE) on these backends. Issue #32.
                    tracing::warn!(
                        target: "rustango::migrate::diff", constraint = %name,
                        table = %table,
                        dialect = dialect.name(),
                        "skipping AddExclusionConstraint — PG-only, no equivalent on this backend",
                    );
                    continue;
                }
                // PG: `ALTER TABLE "t" ADD CONSTRAINT "n" EXCLUDE
                // USING <using> ("col1" WITH op1, "col2" WITH op2)
                // [WHERE (<predicate>)]`.
                let elem_sql: Vec<String> = elements
                    .iter()
                    .map(|(col, op)| format!(r#""{col}" WITH {op}"#))
                    .collect();
                let mut stmt = format!(
                    r#"ALTER TABLE {} ADD CONSTRAINT "{name}" EXCLUDE USING {using} ({})"#,
                    at.quoted(dialect, table),
                    elem_sql.join(", "),
                );
                if let Some(pred) = where_clause {
                    stmt.push_str(&format!(" WHERE ({pred})"));
                }
                out.immediate.push(stmt);
            }
            SchemaChange::DropExclusionConstraint { name, table } => {
                if dialect.kind() != DialectKind::Postgres {
                    tracing::warn!(
                        target: "rustango::migrate::diff", constraint = %name,
                        table = %table,
                        dialect = dialect.name(),
                        "skipping DropExclusionConstraint — PG-only",
                    );
                    continue;
                }
                out.immediate.push(format!(
                    r#"ALTER TABLE {} DROP CONSTRAINT IF EXISTS "{name}""#,
                    at.quoted(dialect, table),
                ));
            }
            SchemaChange::CreateM2MTable {
                through,
                src_table,
                src_col,
                dst_table,
                dst_col,
            } => {
                fk_names.check(through, src_col)?;
                fk_names.check(through, dst_col)?;
                let q_through = dialect.quote_ident(through);
                let q_src_col = dialect.quote_ident(src_col);
                let q_dst_col = dialect.quote_ident(dst_col);
                let (src_ty, src_pk, src_key) = m2m_end(current, src_table, dialect);
                let (dst_ty, dst_pk, dst_key) = m2m_end(current, dst_table, dialect);
                key_fits(
                    dialect,
                    &format!("junction `{through}`: its primary key ({src_col}, {dst_col})"),
                    &[src_key, dst_key],
                )?;

                if dialect.inline_fks_in_create_table() {
                    // SQLite: ALTER TABLE … ADD CONSTRAINT FK isn't supported.
                    // Emit the FK clauses inside the CREATE TABLE statement.
                    let q_src_table = at.quoted(dialect, src_table);
                    let q_dst_table = at.fk(dialect, dst_table);
                    let src_on = dialect.quote_ident(src_pk);
                    let dst_on = dialect.quote_ident(dst_pk);
                    let q_src_fk =
                        dialect.quote_ident(&super::ddl::fk_constraint_name(through, src_col));
                    let q_dst_fk =
                        dialect.quote_ident(&super::ddl::fk_constraint_name(through, dst_col));
                    out.immediate.push(format!(
                        "CREATE TABLE {q_through} ({q_src_col} {src_ty} NOT NULL, {q_dst_col} {dst_ty} NOT NULL, \
                         PRIMARY KEY ({q_src_col}, {q_dst_col}), \
                         CONSTRAINT {q_src_fk} FOREIGN KEY ({q_src_col}) REFERENCES {q_src_table} ({src_on}) ON DELETE CASCADE, \
                         CONSTRAINT {q_dst_fk} FOREIGN KEY ({q_dst_col}) REFERENCES {q_dst_table} ({dst_on}) ON DELETE CASCADE)",
                    ));
                } else {
                    // PG / MySQL: defer FK creation so cross-table cycles
                    // resolve cleanly within a single migration batch.
                    out.immediate.push(format!(
                        "CREATE TABLE {q_through} ({q_src_col} {src_ty} NOT NULL, {q_dst_col} {dst_ty} NOT NULL, \
                         PRIMARY KEY ({q_src_col}, {q_dst_col}))",
                    ));
                    out.deferred_fks
                        .push(m2m_fk_sql(through, src_col, src_table, src_pk, dialect, at));
                    out.deferred_fks
                        .push(m2m_fk_sql(through, dst_col, dst_table, dst_pk, dialect, at));
                }
            }
            SchemaChange::DropM2MTable { through } => {
                let cascade = if dialect.kind() == DialectKind::Postgres {
                    " CASCADE"
                } else {
                    ""
                };
                out.immediate.push(format!(
                    "DROP TABLE IF EXISTS {}{cascade}",
                    at.quoted(dialect, through)
                ));
            }
            SchemaChange::AddCompositeFk {
                table,
                name,
                to,
                from,
                on,
            } => {
                out.deferred_fks
                    .push(composite_fk_sql(table, name, to, from, on, dialect, at));
            }
            SchemaChange::DropCompositeFk { table, name } => {
                // The usual name; the runner finds the live one by its columns.
                let fk = super::ddl::fk_constraint_name(table, name);
                let Some(sql) = dialect.drop_foreign_key_sql(at.table(table), &fk) else {
                    return Err(format!(
                        "DropCompositeFk for `{table}.{name}` is not yet supported on \
                         dialect `{}`. That dialect has no `ALTER TABLE DROP CONSTRAINT` \
                         syntax. Workaround: emit a hand-written `Operation::Data` (RunSQL) \
                         that rebuilds the table without the FK. Tracked in #559.",
                        dialect.name()
                    ));
                };
                out.immediate.push(sql);
            }
        }
    }
    Ok(out)
}

/// A case-insensitive string column, typed by `dialect.ci_text_type`.
pub(crate) fn is_ci_text(f: &FieldSnapshot) -> bool {
    f.case_insensitive && f.ty == "string"
}

/// Whether `change` gives a column its case-insensitive type.
fn writes_ci_text(change: &SchemaChange, current: &SchemaSnapshot) -> bool {
    let field = |t: &str, c: &str| current.table(t).and_then(|t| t.field(c));
    match change {
        SchemaChange::CreateTable(t) => current
            .table(t)
            .is_some_and(|t| t.fields.iter().any(is_ci_text)),
        SchemaChange::AddColumn { table, column }
        | SchemaChange::AlterColumnType { table, column, .. }
        | SchemaChange::AlterColumnMaxLength { table, column, .. } => {
            field(table, column).is_some_and(is_ci_text)
        }
        _ => false,
    }
}

/// Map a `FieldSnapshot.ty` name (matches `FieldType::as_str` in
/// rustango-core, but kept loose here for forward-compat with future
/// types externally-supplied migration files might carry) to its
/// Postgres column type. Used by `AlterColumnType`. For String,
/// returns `TEXT` — `AlterColumnMaxLength` is the dedicated
/// `VARCHAR(N)` rename op.
fn pg_type_for_ty_name(ty: &str) -> String {
    column_type_by_name(ty, None, &crate::sql::Postgres)
}

/// Whether PG still compares the old and new values of a retyped column with
/// the FKs on or to it (one btree family), so `ALTER TYPE` keeps them itself.
/// A CITEXT flip retypes a string to a string, and does not.
pub(crate) fn pg_retype_keeps_fks(from: &str, to: &str) -> bool {
    fn family(ty: &str) -> String {
        let t = pg_type_for_ty_name(ty);
        let base = t.split('(').next().unwrap_or(&t).trim().to_owned();
        match base.as_str() {
            "SMALLINT" | "INTEGER" | "BIGINT" | "SMALLSERIAL" | "SERIAL" | "BIGSERIAL" => {
                "int".into()
            }
            "REAL" | "DOUBLE PRECISION" => "float".into(),
            "TEXT" | "VARCHAR" | "CHAR" | "CHARACTER VARYING" => "text".into(),
            _ => base,
        }
    }
    from != to && family(from) == family(to)
}

fn create_table_sql_from_snapshot_with_dialect(
    t: &TableSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> String {
    create_table_sql_as(t, &t.name, dialect, at)
}

/// `CREATE TABLE <name>` in `t`'s shape; constraint names still follow `t.name`.
pub(super) fn create_table_sql_as(
    t: &TableSnapshot,
    name: &str,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> String {
    let mut sql = format!(
        "CREATE TABLE {} (",
        at.placed_only().table(name).quoted(dialect)
    );
    let mut first = true;
    for f in &t.fields {
        if !first {
            sql.push_str(", ");
        }
        first = false;
        let _ = write!(
            sql,
            "{} {}",
            dialect.quote_ident(&f.column),
            sql_type_with_dialect(f, dialect)
        );
        // Generated columns (#559) — `GENERATED ALWAYS AS (<expr>) STORED`.
        // Skips DEFAULT / PRIMARY KEY / UNIQUE / CHECK (Postgres rejects
        // all of these on generated columns). NOT NULL stays permitted.
        // Mirrors the live-registry behavior in
        // `migrate::ddl::write_column_def`.
        if let Some(expr) = &f.generated_as {
            dialect.write_generated_column(&mut sql, expr, f.nullable);
            // db_comment still applies on MySQL even for generated columns.
            if let Some(comment) = &f.db_comment {
                if let Some(inline) = dialect.write_inline_column_comment(comment) {
                    sql.push_str(&inline);
                }
            }
            continue;
        }
        if let Some(expr) = &f.default {
            let rendered = render_column_default(expr, &f.ty, f.max_length, dialect);
            let _ = write!(sql, " DEFAULT {rendered}");
        }
        if !f.nullable {
            sql.push_str(" NOT NULL");
        }
        // SQLite emits `INTEGER PRIMARY KEY AUTOINCREMENT` as a single
        // type token for `Auto<T>` PKs — `PRIMARY KEY` is part of the
        // type, not a separate clause. Skip the standalone append.
        let serial_pk_inline = f.auto
            && super::snapshot::is_integer_ty(&f.ty)
            && dialect.serial_type_includes_primary_key();
        if f.primary_key && !serial_pk_inline {
            sql.push_str(" PRIMARY KEY");
        }
        if f.min.is_some() || f.max.is_some() {
            sql.push_str(" CHECK (");
            let mut wrote = false;
            if let Some(min) = f.min {
                let _ = write!(sql, "{} >= {}", dialect.quote_ident(&f.column), min);
                wrote = true;
            }
            if let Some(max) = f.max {
                if wrote {
                    sql.push_str(" AND ");
                }
                let _ = write!(sql, "{} <= {}", dialect.quote_ident(&f.column), max);
            }
            sql.push(')');
        }
        // db_comment (#559) — MySQL inlines `COMMENT '...'` on the column
        // line. PG gets a separate `COMMENT ON COLUMN` statement post-
        // CREATE; SQLite has no native column comments.
        if let Some(comment) = &f.db_comment {
            if let Some(inline) = dialect.write_inline_column_comment(comment) {
                sql.push_str(&inline);
            }
        }
        // Inline FK clause for dialects that can't ALTER TABLE ADD CONSTRAINT
        // (SQLite). Postgres/MySQL keep the post-hoc ALTER path so cyclic
        // FK graphs resolve across the whole migration batch.
        if dialect.inline_fks_in_create_table() {
            if let Some(rel) = &f.fk {
                sql.push_str(&inline_references(rel, dialect));
            }
        }
    }
    // Named, table-level: `AlterColumnUnique` drops it by this name (#1880).
    for f in &t.fields {
        if f.unique && !f.primary_key && f.generated_as.is_none() {
            sql.push_str(", ");
            sql.push_str(&super::ddl::unique_clause(dialect, &t.name, &f.column));
        }
    }
    if dialect.inline_fks_in_create_table() {
        for cf in &t.composite_fks {
            sql.push_str(", FOREIGN KEY (");
            let from_cols: Vec<String> = cf.from.iter().map(|c| dialect.quote_ident(c)).collect();
            sql.push_str(&from_cols.join(", "));
            sql.push_str(") REFERENCES ");
            sql.push_str(&dialect.quote_ident(&cf.to));
            sql.push_str(" (");
            let on_cols: Vec<String> = cf.on.iter().map(|c| dialect.quote_ident(c)).collect();
            sql.push_str(&on_cols.join(", "));
            sql.push(')');
        }
    }
    sql.push(')');
    // MySQL's trailer; PG's `COMMENT ON TABLE` follows the CREATE.
    if let Some(inline) = t
        .db_table_comment
        .as_deref()
        .and_then(|c| dialect.write_inline_table_comment(c))
    {
        sql.push_str(&inline);
    }
    sql
}

fn constraints_sql_from_snapshot(
    t: &TableSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = t
        .fields
        .iter()
        .filter_map(|f| {
            f.fk.as_ref()
                .map(|rel| field_fk_sql(&t.name, &f.column, rel, dialect, at))
        })
        .collect::<Result<_, _>>()?;
    out.extend(
        composite_fks(t, dialect, at)
            .into_iter()
            .map(|(_, sql)| sql),
    );
    Ok(out)
}

/// Each composite FK of `t`, with its `ADD CONSTRAINT … FOREIGN KEY`.
pub(crate) fn composite_fks<'t>(
    t: &'t TableSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Vec<(&'t super::snapshot::CompositeFkSnapshot, String)> {
    t.composite_fks
        .iter()
        .map(|cf| {
            let sql = composite_fk_sql(&t.name, &cf.name, &cf.to, &cf.from, &cf.on, dialect, at);
            (cf, sql)
        })
        .collect()
}

fn composite_fk_sql(
    table: &str,
    name: &str,
    to: &str,
    from: &[String],
    on: &[String],
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> String {
    let cols = |cs: &[String]| {
        cs.iter()
            .map(|c| dialect.quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
        at.quoted(dialect, table),
        dialect.quote_ident(&super::ddl::fk_constraint_name(table, name)),
        cols(from),
        at.fk(dialect, to),
        cols(on),
    )
}

/// Each column of `t` with its `ADD CONSTRAINT … FOREIGN KEY`, if it has one.
pub(crate) fn column_fks(
    t: &TableSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Result<Vec<(String, Option<String>)>, String> {
    t.fields
        .iter()
        .map(|f| {
            let fk = f.fk.as_ref();
            let sql = fk
                .map(|rel| field_fk_sql(&t.name, &f.column, rel, dialect, at))
                .transpose()?;
            Ok((f.column.clone(), sql))
        })
        .collect()
}

/// The FK of a column: a model field's, or a junction column's.
pub(crate) enum ColumnFk<'a> {
    Field(&'a RelationSnapshot),
    /// The junction end's table.
    Junction(&'a str),
}

/// The FK `table.column` has in `snap`, if any.
pub(crate) fn column_fk<'a>(
    snap: &'a SchemaSnapshot,
    table: &str,
    column: &str,
) -> Option<ColumnFk<'a>> {
    let field = snap.table(table).and_then(|t| t.field(column));
    if let Some(rel) = field.and_then(|f| f.fk.as_ref()) {
        return Some(ColumnFk::Field(rel));
    }
    snap.m2m_table(table).and_then(|m| {
        [(&m.src_col, &m.src_table), (&m.dst_col, &m.dst_table)]
            .into_iter()
            .find_map(|(c, to)| (c == column).then_some(ColumnFk::Junction(to)))
    })
}

/// The `(table, column)` the FK `table.column` has in `snap` points at, a model's or a junction's.
pub(crate) fn column_fk_target(
    snap: &SchemaSnapshot,
    table: &str,
    column: &str,
    dialect: &dyn crate::sql::Dialect,
) -> Option<(String, String)> {
    column_fk(snap, table, column).map(|fk| match fk {
        ColumnFk::Field(rel) => (rel.to.clone(), rel.on.clone()),
        ColumnFk::Junction(to) => (to.to_owned(), m2m_end(snap, to, dialect).1.to_owned()),
    })
}

/// The `ADD CONSTRAINT … FOREIGN KEY` of `table.column` in `snap`, a model's or a junction's.
pub(crate) fn column_fk_sql(
    snap: &SchemaSnapshot,
    table: &str,
    column: &str,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Result<Option<String>, String> {
    column_fk(snap, table, column)
        .map(|fk| match fk {
            ColumnFk::Field(rel) => field_fk_sql(table, column, rel, dialect, at),
            ColumnFk::Junction(to) => {
                let (_, pk, _) = m2m_end(snap, to, dialect);
                Ok(m2m_fk_sql(table, column, to, pk, dialect, at))
            }
        })
        .transpose()
}

/// MySQL's `MODIFY` of junction column `through.column` to the width of the
/// pk it references in `snap`, so a widened pk takes the FK back (MySQL error 3780).
pub(crate) fn junction_modify_sql(
    snap: &SchemaSnapshot,
    through: &str,
    column: &str,
    dialect: &dyn crate::sql::Dialect,
) -> Option<String> {
    let Some(ColumnFk::Junction(to)) = column_fk(snap, through, column) else {
        return None;
    };
    let (ty, _, _) = m2m_end(snap, to, dialect);
    Some(format!(
        "ALTER TABLE {} MODIFY COLUMN {} {ty} NOT NULL",
        dialect.quote_ident(through),
        dialect.quote_ident(column),
    ))
}

/// A junction column's FK, which cascades.
fn m2m_fk_sql(
    through: &str,
    column: &str,
    to: &str,
    pk: &str,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> String {
    format!(
        "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}) ON DELETE CASCADE",
        at.quoted(dialect, through),
        dialect.quote_ident(&super::ddl::fk_constraint_name(through, column)),
        dialect.quote_ident(column),
        at.fk(dialect, to),
        dialect.quote_ident(pk),
    )
}

/// A junction column's type and the pk it references in `table`.
/// Typed by [`crate::sql::m2m::junction_column_type`], the runtime's rule, unless the
/// dialect's FKs need the pk's own width; a table outside
/// `current` keeps the old `BIGINT` to `id`. Also the `(type, max_length)` its key counts.
fn m2m_end<'a>(
    current: &'a SchemaSnapshot,
    table: &str,
    dialect: &dyn crate::sql::Dialect,
) -> (String, &'a str, (crate::core::FieldType, Option<u32>)) {
    use crate::core::FieldType;
    let bigint = || dialect.column_type(FieldType::I64, None);
    let mut pks = current
        .table(table)
        .into_iter()
        .flat_map(|t| t.fields.iter().filter(|f| f.primary_key));
    let Some(pk) = pks.next().filter(|_| pks.next().is_none()) else {
        return (bigint(), "id", (FieldType::I64, None));
    };
    let end = super::snapshot::field_type_from_name(&pk.ty).map(|ty| {
        if dialect.fk_needs_same_int_width() {
            ty
        } else {
            crate::sql::m2m::junction_column_type(ty)
        }
    });
    if end == Some(FieldType::I64) {
        return (bigint(), &pk.column, (FieldType::I64, None));
    }
    let key = (end.unwrap_or(FieldType::String), pk.max_length);
    let column = FieldSnapshot {
        primary_key: false,
        auto: false,
        default: None,
        generated_as: None,
        ..pk.clone()
    };
    (sql_type_with_dialect(&column, dialect), &pk.column, key)
}

/// Refuses a key over the backend's byte cap (MySQL 1071) before it runs.
fn key_fits(
    dialect: &dyn crate::sql::Dialect,
    what: &str,
    key: &[(crate::core::FieldType, Option<u32>)],
) -> Result<(), String> {
    match dialect.index_key_size(key) {
        Some((u32::MAX, _)) => Err(format!(
            "{what} has a column {} cannot index (unbounded text, binary or JSON); give its \
             string columns a max_length or drop it from the key",
            dialect.name(),
        )),
        Some((bytes, cap)) if bytes > cap => Err(format!(
            "{what} takes {bytes} bytes, over {}'s {cap}-byte key limit; shorten its string \
             columns' max_length",
            dialect.name(),
        )),
        _ => Ok(()),
    }
}

/// `table`'s indexes (unique_together included), or the model's when the snapshot lists none.
fn table_indexes<'a>(current: &'a SchemaSnapshot, table: &str) -> Vec<(&'a str, Vec<&'a str>)> {
    let snap: Vec<_> = current
        .indexes
        .iter()
        .filter(|i| i.table == table)
        .map(|i| {
            (
                i.name.as_str(),
                i.columns.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    if !snap.is_empty() {
        return snap;
    }
    crate::core::ModelEntry::for_table(table)
        .map(|e| {
            e.schema
                .indexes
                .iter()
                .map(|i| (i.name, i.columns.to_vec()))
                .collect()
        })
        .unwrap_or_default()
}

/// The keys `change` creates or widens on a model table must fit [`key_fits`].
fn check_key_sizes(
    change: &SchemaChange,
    current: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> Result<(), String> {
    let key_of = |t: &TableSnapshot, cols: &[&str]| -> Vec<_> {
        cols.iter()
            .filter_map(|c| t.field(c))
            .filter_map(|f| {
                super::snapshot::field_type_from_name(&f.ty).map(|ty| (ty, f.max_length))
            })
            .collect()
    };
    fn pk(t: &TableSnapshot) -> Vec<&str> {
        t.fields
            .iter()
            .filter(|f| f.primary_key)
            .map(|f| f.column.as_str())
            .collect()
    }
    let check = |t: &TableSnapshot, what: &str, cols: &[&str]| {
        key_fits(
            dialect,
            &format!("`{}`: {what} ({})", t.name, cols.join(", ")),
            &key_of(t, cols),
        )
    };
    // The pk and the column's own UNIQUE, whichever it is part of.
    let column_keys = |table: &str, column: &str| -> Result<(), String> {
        let Some(t) = current.table(table) else {
            return Ok(());
        };
        let Some(f) = t.field(column) else {
            return Ok(());
        };
        if f.primary_key {
            check(t, "primary key", &pk(t))?;
        }
        if f.unique && !f.primary_key {
            check(t, "unique", &[column])?;
        }
        // MySQL re-checks every index on a MODIFY; its DDL auto-commits, so refuse here.
        for (name, cols) in table_indexes(current, table) {
            if cols.contains(&column) {
                check(t, &format!("index `{name}`"), &cols)?;
            }
        }
        Ok(())
    };
    match change {
        SchemaChange::CreateTable(name) => {
            let Some(t) = current.table(name) else {
                return Ok(());
            };
            check(t, "primary key", &pk(t))?;
            for f in t.fields.iter().filter(|f| f.unique && !f.primary_key) {
                check(t, "unique", &[f.column.as_str()])?;
            }
            Ok(())
        }
        SchemaChange::AddColumn { table, column }
        | SchemaChange::AlterColumnType { table, column, .. }
        | SchemaChange::AlterColumnMaxLength { table, column, .. } => column_keys(table, column),
        SchemaChange::AlterColumnUnique {
            table,
            column,
            unique: true,
        } => match current.table(table) {
            Some(t) => check(t, "unique", &[column.as_str()]),
            None => Ok(()),
        },
        SchemaChange::CreateIndex {
            name,
            table,
            columns,
            ..
        } => match current.table(table) {
            Some(t) => {
                let cols: Vec<&str> = columns.iter().map(String::as_str).collect();
                check(t, &format!("index `{name}`"), &cols)
            }
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

/// ` REFERENCES <to> (<on>) [ON DELETE …]`, for SQLite's inline FKs.
fn inline_references(rel: &RelationSnapshot, dialect: &dyn crate::sql::Dialect) -> String {
    let mut s = format!(
        " REFERENCES {} ({})",
        dialect.quote_ident(&rel.to),
        dialect.quote_ident(&rel.on),
    );
    // #1549 — the declared action, or the constraint lands as
    // NO ACTION and a declared cascade becomes a refusal.
    if let Some(action) = &rel.on_delete {
        let _ = write!(s, " ON DELETE {action}");
    }
    s
}

/// `ALTER TABLE … ADD CONSTRAINT <table>_<column>_fkey FOREIGN KEY …`.
fn field_fk_sql(
    table: &str,
    column: &str,
    rel: &RelationSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Result<String, String> {
    let mut s = format!(
        "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
        at.quoted(dialect, table),
        dialect.quote_ident(&super::ddl::fk_constraint_name(table, column)),
        dialect.quote_ident(column),
        at.fk(dialect, &rel.to),
        dialect.quote_ident(&rel.on),
    );
    // #1549 — this is the path system migrations take, and
    // it was silently dropping the declared action.
    if let Some(action) = &rel.on_delete {
        // Accepted and then not enforced: refuse it rather than migrate a lie.
        let set_default = crate::core::OnDeleteAction::SetDefault.as_sql();
        if action.eq_ignore_ascii_case(set_default) && !dialect.supports_on_delete_set_default() {
            return Err(format!(
                "`{table}.{column}`: on_delete = \"set_default\" is not enforced on {} \
                 (the parent delete is refused); use another action (#1573)",
                dialect.name()
            ));
        }
        let _ = write!(s, " ON DELETE {action}");
    }
    Ok(s)
}

/// Render a column `DEFAULT` expression for CREATE TABLE / ADD COLUMN.
///
/// An empty-string default (`#[rustango(default = "")]`) means the literal
/// empty string — render it as `''` rather than a blank, or we emit
/// `DEFAULT  NOT NULL` which the driver rejects (#1161). The `''` literal is
/// then routed through [`Dialect::translate_default_expr`] like any other
/// expression so a MySQL LOB column (TEXT/JSON/BLOB) gets the parenthesized
/// expression form `DEFAULT ('')` it requires — MySQL rejects a *literal*
/// default on those types (error 1101), only the 8.0.13+ expression form is
/// legal. PG/SQLite leave `''` untouched (#1174).
pub(crate) fn render_column_default(
    expr: &str,
    ty: &str,
    max_length: Option<u32>,
    dialect: &dyn crate::sql::Dialect,
) -> String {
    let expr_to_render = if expr.is_empty() { "''" } else { expr };
    dialect.translate_default_expr(expr_to_render, ty, max_length)
}

fn add_column_sql(
    table: &str,
    f: &FieldSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> String {
    let col_q = dialect.quote_ident(&f.column);
    let mut sql = format!(
        "ALTER TABLE {} ADD COLUMN {} {}",
        at.quoted(dialect, table),
        col_q,
        sql_type_with_dialect(f, dialect)
    );
    // As CREATE TABLE: no DEFAULT, CHECK or FK beside the expression.
    if let Some(expr) = &f.generated_as {
        dialect.write_generated_column(&mut sql, expr, f.nullable);
        sql.push_str(&inline_comment(f, dialect));
        return sql;
    }
    if let Some(expr) = &f.default {
        let rendered = render_column_default(expr, &f.ty, f.max_length, dialect);
        let _ = write!(sql, " DEFAULT {rendered}");
    }
    if !f.nullable {
        sql.push_str(" NOT NULL");
    }
    if f.min.is_some() || f.max.is_some() {
        sql.push_str(" CHECK (");
        let mut wrote = false;
        if let Some(min) = f.min {
            let _ = write!(sql, "{col_q} >= {min}");
            wrote = true;
        }
        if let Some(max) = f.max {
            if wrote {
                sql.push_str(" AND ");
            }
            let _ = write!(sql, "{col_q} <= {max}");
        }
        sql.push(')');
    }
    // MySQL's comment; PG's comes after, as `COMMENT ON COLUMN` (#2270).
    sql.push_str(&inline_comment(f, dialect));
    // SQLite cannot `ADD CONSTRAINT`; its FK rides on the column (#1877).
    if let Some(rel) = inline_fk_on_add_column(f, dialect) {
        sql.push_str(&inline_references(rel, dialect));
    }
    sql
}

/// `true` for a column whose DEFAULT is a random UUID (`gen_random_uuid()`).
pub(crate) fn is_uuid_default(f: &FieldSnapshot) -> bool {
    f.default.as_deref().is_some_and(crate::sql::is_uuid_expr)
}

/// `f` added nullable with no DEFAULT, a fresh UUID per row, then the
/// DEFAULT and NOT NULL set by `MODIFY` (MySQL only).
fn add_column_backfilled(
    table: &str,
    f: &FieldSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Vec<String> {
    let bare = FieldSnapshot {
        default: None,
        nullable: true,
        ..f.clone()
    };
    let value = render_column_default(
        f.default.as_deref().unwrap_or_default(),
        &f.ty,
        f.max_length,
        dialect,
    );
    let null = if f.nullable { "" } else { " NOT NULL" };
    vec![
        add_column_sql(table, &bare, dialect, at),
        fill_nulls_sql(table, f, dialect, at),
        format!(
            "ALTER TABLE {} MODIFY COLUMN {} {} DEFAULT {value}{null}{}",
            at.quoted(dialect, table),
            dialect.quote_ident(&f.column),
            sql_type_with_dialect(f, dialect),
            inline_comment(f, dialect),
        ),
    ]
}

/// The column a framework [`BACKFILLED`](super::v2::system::BACKFILLED)
/// column copies on old rows, when `f` is its NOT NULL, defaulted form.
fn backfilled_from(table: &str, f: &FieldSnapshot) -> Option<&'static str> {
    super::v2::system::BACKFILLED
        .iter()
        .find(|(t, c, _)| *t == table && *c == f.column)
        .filter(|_| !f.nullable && f.default.is_some())
        .map(|(.., from)| *from)
}

/// `f` added bare, then its default (so writers mid-migration get it), then
/// `from` copied into old rows, then NOT NULL. SQLite's last two are a rebuild.
fn add_column_copied(
    table: &str,
    f: &FieldSnapshot,
    from: &str,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Vec<String> {
    let bare = FieldSnapshot {
        default: None,
        nullable: true,
        ..f.clone()
    };
    let t = at.quoted(dialect, table);
    let c = dialect.quote_ident(&f.column);
    let value = render_column_default(
        f.default.as_deref().unwrap_or_default(),
        &f.ty,
        f.max_length,
        dialect,
    );
    let copy = format!(
        "UPDATE {t} SET {c} = {} WHERE {c} IS NULL",
        dialect.quote_ident(from)
    );
    let mut out = vec![add_column_sql(table, &bare, dialect, at)];
    if dialect.alters_by_rebuild() {
        out.push(copy);
        return out;
    }
    if dialect.modifies_whole_column() {
        let modify = |null: &str| {
            format!(
                "ALTER TABLE {t} MODIFY COLUMN {c} {} DEFAULT {value}{null}{}",
                sql_type_with_dialect(f, dialect),
                inline_comment(f, dialect),
            )
        };
        out.extend([modify(" NULL"), copy, modify(" NOT NULL")]);
        return out;
    }
    out.extend([
        format!("ALTER TABLE {t} ALTER COLUMN {c} SET DEFAULT {value}"),
        copy,
        format!("ALTER TABLE {t} ALTER COLUMN {c} SET NOT NULL"),
    ]);
    out
}

/// MySQL's inline ` COMMENT '…'` for `f`; a `MODIFY` without it drops the comment.
fn inline_comment(f: &FieldSnapshot, dialect: &dyn crate::sql::Dialect) -> String {
    f.db_comment
        .as_deref()
        .and_then(|c| dialect.write_inline_column_comment(c))
        .unwrap_or_default()
}

/// `f` added nullable, then made NOT NULL by `MODIFY` (MySQL only).
fn add_column_then_not_null(
    table: &str,
    f: &FieldSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> Vec<String> {
    let bare = FieldSnapshot {
        nullable: true,
        ..f.clone()
    };
    vec![
        add_column_sql(table, &bare, dialect, at),
        format!(
            "ALTER TABLE {} MODIFY COLUMN {} {} NOT NULL{}",
            at.quoted(dialect, table),
            dialect.quote_ident(&f.column),
            sql_type_with_dialect(f, dialect),
            inline_comment(f, dialect),
        ),
    ]
}

/// `UPDATE` setting each NULL `f` to its DEFAULT, evaluated per row.
pub(crate) fn fill_nulls_sql(
    table: &str,
    f: &FieldSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
) -> String {
    let value = render_column_default(
        f.default.as_deref().unwrap_or_default(),
        &f.ty,
        f.max_length,
        dialect,
    );
    format!(
        "UPDATE {t} SET {c} = {value} WHERE {c} IS NULL",
        t = at.quoted(dialect, table),
        c = dialect.quote_ident(&f.column),
    )
}

/// SQLite's inline FK for `ADD COLUMN`. With `foreign_keys=ON` SQLite
/// refuses `REFERENCES` beside a non-NULL default once the table has rows.
fn inline_fk_on_add_column<'a>(
    f: &'a FieldSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> Option<&'a RelationSnapshot> {
    f.fk.as_ref()
        .filter(|_| dialect.inline_fks_in_create_table() && f.default.is_none())
}

#[cfg(test)]
fn sql_type(f: &FieldSnapshot) -> String {
    // v0.38 — PG-default kept for tests. Tri-dialect emitters go
    // through `sql_type_with_dialect`.
    sql_type_with_dialect(f, &crate::sql::Postgres)
}

/// v0.38 — dialect-aware sql_type. Routes integer-`Auto<T>` PKs
/// through `dialect.serial_type()` and every other field through
/// `dialect.column_type()`. SQLite's `Auto<i64>` PK becomes
/// `INTEGER PRIMARY KEY AUTOINCREMENT`; MySQL's becomes `BIGINT NOT NULL
/// AUTO_INCREMENT`; PG's stays `BIGSERIAL`.
pub(crate) fn sql_type_with_dialect(
    f: &FieldSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> String {
    use crate::core::FieldType;
    let ty = super::snapshot::field_type_from_name(&f.ty);
    // v0.13.2: `auto = true` historically meant "PK SERIAL/BIGSERIAL"
    // for integer types; field-mixin auto (auto_now_add etc.) on
    // non-integer types falls through to the regular column_type
    // mapping. Dialect-specific token is picked by `dialect.serial_type()`.
    if let Some(t @ (FieldType::I16 | FieldType::I32 | FieldType::I64)) = ty {
        if f.auto {
            return dialect.serial_type(t).to_owned();
        }
        // As `ddl::sql_type`: a DB default the PK type would ignore (#2137).
        if f.primary_key && f.default.is_some() {
            if let Some(pk_ty) = dialect.defaulted_integer_pk_type() {
                return pk_ty.to_owned();
            }
        }
    }
    // #344 — case-insensitive String columns route through
    // `dialect.ci_text_type` (PG → CITEXT, SQLite → TEXT COLLATE
    // NOCASE, MySQL → LONGTEXT with an `_as_ci` collation).
    if is_ci_text(f) {
        return dialect.ci_text_type(f.max_length);
    }
    if let (true, Some(n)) = (f.case_sensitive, f.max_length) {
        return dialect.cs_text_type(n);
    }
    column_type_by_name(&f.ty, f.max_length, dialect)
}

/// The column type a snapshot type name stands for; `decimal(10,2)` keeps its size.
fn column_type_by_name(
    name: &str,
    max_length: Option<u32>,
    dialect: &dyn crate::sql::Dialect,
) -> String {
    if let Some(spec) = super::snapshot::decimal_spec_from_name(name) {
        return dialect.decimal_type(spec);
    }
    match super::snapshot::field_type_from_name(name) {
        Some(t) => dialect.column_type(t, max_length),
        // Unknown type string — fall through to upper-case (preserves
        // pre-v0.38 behavior for any field type rustango doesn't model).
        None => name.to_uppercase(),
    }
}

#[cfg(test)]
mod sql_type_tests {
    use super::*;
    use crate::migrate::snapshot::FieldSnapshot;

    fn fs(ty: &str, auto: bool) -> FieldSnapshot {
        FieldSnapshot {
            name: "x".into(),
            column: "x".into(),
            ty: ty.into(),
            nullable: false,
            primary_key: false,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto,
            unique: false,
            case_insensitive: false,
            case_sensitive: false,
            generated_as: None,
            db_comment: None,
            fk: None,
        }
    }

    /// Added NOT NULL, MySQL would fill a row that slipped in after the empty check.
    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_not_null_add_on_empty_table_tightens_after() {
        let snap = SchemaSnapshot {
            tables: vec![TableSnapshot {
                name: "t".into(),
                model: "T".into(),
                fields: vec![fs("i32", false)],
                composite_fks: Vec::new(),
                db_table_comment: None,
                schema: None,
            }],
            ..Default::default()
        };
        let add = [SchemaChange::AddColumn {
            table: "t".into(),
            column: "x".into(),
        }];
        let out =
            render_changes_split_for_empty(&add, &snap, &crate::sql::MySql, At::default()).unwrap();
        assert_eq!(out.immediate.len(), 2, "{:?}", out.immediate);
        assert!(
            !out.immediate[0].contains("NOT NULL"),
            "{}",
            out.immediate[0]
        );
        assert!(
            out.immediate[1].starts_with("ALTER TABLE `t` MODIFY COLUMN `x` ")
                && out.immediate[1].ends_with(" NOT NULL"),
            "{}",
            out.immediate[1]
        );
    }

    /// Every drop warns that its data goes; one whose downgrade is refused says so too.
    #[test]
    fn dropping_any_column_warns_about_its_data() {
        let nullable = FieldSnapshot {
            column: "y".into(),
            nullable: true,
            ..fs("i32", false)
        };
        let snap = SchemaSnapshot {
            tables: vec![TableSnapshot {
                name: "t".into(),
                model: "T".into(),
                fields: vec![fs("i32", false), nullable],
                composite_fks: Vec::new(),
                db_table_comment: None,
                schema: None,
            }],
            ..Default::default()
        };
        let drop = |column: &str| SchemaChange::DropColumn {
            table: "t".into(),
            column: column.into(),
        };
        let warned = irreversible_drops(&snap, &[drop("x"), drop("y")]);
        assert_eq!(warned.len(), 2, "{warned:?}");
        assert!(
            warned[0].contains("`t.x` deletes the data") && warned[0].contains("NOT NULL"),
            "{}",
            warned[0]
        );
        assert!(
            warned[1].contains("`t.y` deletes the data") && !warned[1].contains("NOT NULL"),
            "{}",
            warned[1]
        );
    }

    /// A drop beside a same-type add on one table is a suspected rename;
    /// another type, or another table, is not.
    #[test]
    fn a_drop_beside_a_same_type_add_is_a_suspected_rename() {
        let field = |column: &str, ty: &str| FieldSnapshot {
            name: column.into(),
            column: column.into(),
            nullable: true,
            ..fs(ty, false)
        };
        let table = |name: &str, fields: Vec<FieldSnapshot>| TableSnapshot {
            name: name.into(),
            model: name.into(),
            fields,
            composite_fks: Vec::new(),
            db_table_comment: None,
            schema: None,
        };
        let prev = SchemaSnapshot {
            tables: vec![
                table(
                    "posts",
                    vec![field("subtitle", "string"), field("n", "i32")],
                ),
                table("tags", vec![field("label", "string")]),
            ],
            ..Default::default()
        };
        let current = SchemaSnapshot {
            tables: vec![
                table(
                    "posts",
                    vec![field("tagline", "string"), field("flag", "bool")],
                ),
                table(
                    "tags",
                    vec![field("label", "string"), field("note", "string")],
                ),
            ],
            ..Default::default()
        };
        let changes = detect_changes(&prev, &current);
        assert_eq!(
            suspected_renames(&prev, &current, &changes),
            vec![("posts".into(), "subtitle".into(), "tagline".into())]
        );
    }

    /// A dropped table beside a new one with its columns is a suspected
    /// rename; other columns are not. Every dropped table warns.
    #[test]
    fn a_dropped_table_beside_one_with_its_columns_is_a_suspected_rename() {
        let table = |name: &str, columns: &[&str]| TableSnapshot {
            name: name.into(),
            model: "M".into(),
            fields: columns
                .iter()
                .map(|c| FieldSnapshot {
                    name: (*c).into(),
                    column: (*c).into(),
                    ..fs("i64", false)
                })
                .collect(),
            composite_fks: Vec::new(),
            db_table_comment: None,
            schema: None,
        };
        let prev = SchemaSnapshot {
            tables: vec![
                table("posts", &["id", "n"]),
                table("tags", &["id", "label"]),
            ],
            ..Default::default()
        };
        let current = SchemaSnapshot {
            tables: vec![table("articles", &["n", "id"]), table("labels", &["id"])],
            ..Default::default()
        };
        let changes = detect_changes(&prev, &current);
        assert_eq!(
            suspected_table_renames(&prev, &current, &changes),
            vec![("posts".into(), "articles".into())]
        );
        let warned = irreversible_drops(&prev, &changes);
        assert_eq!(warned.len(), 2, "{warned:?}");
        assert!(warned.iter().any(|w| w.contains("`posts`")), "{warned:?}");
        assert!(warned.iter().any(|w| w.contains("`tags`")), "{warned:?}");
    }

    /// Swapping one M2M for another with the same ends drops the rows: say so.
    #[test]
    fn a_junction_swapped_for_one_with_its_ends_warns() {
        let m2m = |through: &str| super::super::snapshot::M2MTableSnapshot {
            through: through.into(),
            src_table: "post".into(),
            src_col: "post_id".into(),
            dst_table: "tag".into(),
            dst_col: "tag_id".into(),
        };
        let prev = SchemaSnapshot {
            m2m_tables: vec![m2m("post_featured")],
            ..Default::default()
        };
        let current = SchemaSnapshot {
            m2m_tables: vec![m2m("post_pinned")],
            ..Default::default()
        };
        let changes = detect_changes(&prev, &current);
        assert_eq!(
            changes,
            vec![
                SchemaChange::DropM2MTable {
                    through: "post_featured".into()
                },
                create_m2m(&m2m("post_pinned")),
            ]
        );
        let warned = irreversible_drops(&prev, &changes);
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("`post_featured`"), "{}", warned[0]);
    }

    #[test]
    fn auto_integer_emits_serial() {
        assert_eq!(sql_type(&fs("i32", true)), "SERIAL");
        assert_eq!(sql_type(&fs("i64", true)), "BIGSERIAL");
    }

    #[test]
    fn auto_non_integer_falls_through_to_real_type() {
        // v0.13.2 — B1 from the rustail postmortem. Auto on
        // non-integer types (auto_now_add / auto_now / auto_uuid)
        // must emit the real Postgres column type, not an
        // upper-cased version of the rustango-internal name. A
        // CREATE TABLE with `"created_at" DATETIME ...` makes
        // Postgres reject the migration.
        assert_eq!(sql_type(&fs("datetime", true)), "TIMESTAMPTZ");
        assert_eq!(sql_type(&fs("date", true)), "DATE");
        assert_eq!(sql_type(&fs("uuid", true)), "UUID");
        assert_eq!(sql_type(&fs("bool", true)), "BOOLEAN");
        assert_eq!(sql_type(&fs("string", true)), "TEXT");
    }

    #[test]
    fn non_auto_passes_through_normally() {
        assert_eq!(sql_type(&fs("i64", false)), "BIGINT");
        assert_eq!(sql_type(&fs("datetime", false)), "TIMESTAMPTZ");
    }

    /// #2137: an `INTEGER` PK is SQLite's rowid, which skips the default.
    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_defaulted_integer_pk_is_not_the_rowid() {
        let mut f = fs("i64", false);
        f.primary_key = true;
        f.default = Some("7".into());
        assert_eq!(sql_type_with_dialect(&f, &crate::sql::Sqlite), "BIGINT");
        f.default = None;
        assert_eq!(sql_type_with_dialect(&f, &crate::sql::Sqlite), "INTEGER");
    }

    // #559 — DROP arms must be dialect-aware. `CASCADE` is Postgres-only
    // (MySQL's parser rejects it, SQLite has no equivalent) and identifier
    // quoting differs (PG/SQLite double-quote, MySQL backtick).
    #[test]
    fn drop_arms_are_dialect_aware() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        let snap = SchemaSnapshot::from_models(&[]);

        let drop_table = [SchemaChange::DropTable("foo".into())];
        let pg =
            render_changes_split_with_dialect(&drop_table, &snap, &crate::sql::Postgres).unwrap();
        assert_eq!(
            pg.immediate,
            vec![r#"DROP TABLE "foo" CASCADE"#.to_string()]
        );
        #[cfg(feature = "mysql")]
        {
            let my =
                render_changes_split_with_dialect(&drop_table, &snap, &crate::sql::MySql).unwrap();
            assert_eq!(my.immediate, vec!["DROP TABLE `foo`".to_string()]);
        }
        #[cfg(feature = "sqlite")]
        {
            let sq =
                render_changes_split_with_dialect(&drop_table, &snap, &crate::sql::Sqlite).unwrap();
            assert_eq!(sq.immediate, vec![r#"DROP TABLE "foo""#.to_string()]);
        }

        // Bound inside the gate: nothing else reads it, so at
        // `--no-default-features --features sqlite` it is an unused
        // binding rather than a fixture (#1370).
        #[cfg(feature = "mysql")]
        {
            let drop_col = [SchemaChange::DropColumn {
                table: "t".into(),
                column: "c".into(),
            }];
            let my =
                render_changes_split_with_dialect(&drop_col, &snap, &crate::sql::MySql).unwrap();
            assert_eq!(
                my.immediate,
                vec!["ALTER TABLE `t` DROP COLUMN `c`".to_string()]
            );
        }
    }

    /// `a_b.c` and `a.b_c` both shorten to `a_b_c_key`.
    fn clashing_uniques() -> SchemaSnapshot {
        let uniq = |t: &str, c: &str| TableSnapshot {
            name: t.into(),
            model: t.into(),
            fields: vec![FieldSnapshot {
                name: c.into(),
                column: c.into(),
                unique: true,
                nullable: true,
                ..fs("i64", false)
            }],
            composite_fks: vec![],
            db_table_comment: None,
            schema: None,
        };
        SchemaSnapshot {
            tables: vec![uniq("a_b", "c"), uniq("a", "b_c")],
            ..SchemaSnapshot::default()
        }
    }

    #[test]
    fn clashing_unique_names_are_refused() {
        use crate::migrate::SchemaChange;
        let snap = clashing_uniques();
        let err = render_changes_split_with_dialect(
            &[SchemaChange::CreateTable("a_b".into())],
            &snap,
            &crate::sql::Postgres,
        )
        .expect_err("two UNIQUEs named a_b_c_key");
        assert!(
            err.contains("`a_b_c_key`") && err.contains("`a.b_c`"),
            "{err}"
        );
    }

    /// A dropped `a_b.c` must not drop `a.b_c`'s index.
    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_drop_column_keeps_another_tables_unique_index() {
        use crate::migrate::SchemaChange;
        let mut snap = clashing_uniques();
        snap.tables[0].fields.clear();
        let drop = [SchemaChange::DropColumn {
            table: "a_b".into(),
            column: "c".into(),
        }];
        let out = render_changes_split_with_dialect(&drop, &snap, &crate::sql::Sqlite).unwrap();
        assert!(out.immediate.is_empty(), "{:?}", out.immediate);
        assert_eq!(out.rebuild.as_ref().map(|r| r.table()), Some("a_b"));
        snap.tables.remove(1);
        let out = render_changes_split_with_dialect(&drop, &snap, &crate::sql::Sqlite).unwrap();
        assert_eq!(out.immediate, [r#"DROP INDEX IF EXISTS "a_b_c_key""#]);
    }

    /// An FK action set where none was is detected, not taken as the upgrade
    /// allowance; no clause and `NO ACTION` stay the same action.
    #[test]
    fn on_delete_from_none_is_detected() {
        use crate::migrate::{RelationSnapshot, SchemaChange};
        let snap = |on_delete: Option<&str>| SchemaSnapshot {
            tables: vec![TableSnapshot {
                name: "c".into(),
                model: "c".into(),
                fields: vec![
                    fs("i64", true),
                    FieldSnapshot {
                        name: "p_id".into(),
                        column: "p_id".into(),
                        fk: Some(RelationSnapshot {
                            kind: "fk".into(),
                            to: "p".into(),
                            on: "id".into(),
                            on_delete: on_delete.map(str::to_owned),
                        }),
                        ..fs("i64", false)
                    },
                ],
                composite_fks: vec![],
                db_table_comment: None,
                schema: None,
            }],
            ..SchemaSnapshot::default()
        };
        let changes = crate::migrate::detect_changes(&snap(None), &snap(Some("CASCADE")));
        assert!(
            changes.iter().any(|c| matches!(
                c,
                SchemaChange::AlterFkOnDelete { from: None, to: Some(to), .. } if to == "CASCADE"
            )),
            "{changes:?}"
        );
        assert!(crate::migrate::detect_changes(&snap(None), &snap(Some("no action"))).is_empty());
    }

    /// SQLite changes an FK action by rebuilding; PG and MySQL re-add the FK
    /// after the runner drops the live one (#1557).
    #[test]
    fn alter_fk_on_delete_renders_per_dialect() {
        use crate::migrate::{RelationSnapshot, SchemaChange};
        let mut child = TableSnapshot {
            name: "c".into(),
            model: "c".into(),
            fields: vec![FieldSnapshot {
                name: "p_id".into(),
                column: "p_id".into(),
                fk: Some(RelationSnapshot {
                    kind: "fk".into(),
                    to: "p".into(),
                    on: "id".into(),
                    on_delete: Some("CASCADE".into()),
                }),
                ..fs("i64", false)
            }],
            composite_fks: vec![],
            db_table_comment: None,
            schema: None,
        };
        child.fields.insert(0, fs("i64", true));
        let snap = SchemaSnapshot {
            tables: vec![child],
            ..SchemaSnapshot::default()
        };
        let alter = [SchemaChange::AlterFkOnDelete {
            table: "c".into(),
            column: "p_id".into(),
            from: None,
            to: Some("CASCADE".into()),
        }];
        let pg = render_changes_split_with_dialect(&alter, &snap, &crate::sql::Postgres).unwrap();
        assert!(pg.immediate.is_empty() && pg.rebuild.is_none());
        assert_eq!(
            pg.deferred_fks,
            [
                r#"ALTER TABLE "c" ADD CONSTRAINT "c_p_id_fkey" FOREIGN KEY ("p_id") REFERENCES "p" ("id") ON DELETE CASCADE"#
            ]
        );
        #[cfg(feature = "sqlite")]
        {
            let sq = render_changes_split_with_dialect(&alter, &snap, &crate::sql::Sqlite).unwrap();
            assert!(sq.immediate.is_empty() && sq.deferred_fks.is_empty());
            let twice = [alter[0].clone(), alter[0].clone()];
            assert!(render_changes_split_with_dialect(&twice, &snap, &crate::sql::Sqlite).is_err());
            let stmts = sq
                .rebuild
                .expect("a rebuild")
                .statements(&crate::sql::Sqlite);
            assert!(stmts[0].starts_with(r#"CREATE TABLE "_rustango_rebuild_c""#));
            assert!(stmts[0].contains("ON DELETE CASCADE"), "{}", stmts[0]);
            assert_eq!(
                stmts[stmts.len() - 2..],
                [
                    r#"DROP TABLE "c""#,
                    r#"ALTER TABLE "_rustango_rebuild_c" RENAME TO "c""#
                ]
            );
        }
    }

    /// InnoDB ignores `SET DEFAULT`, so MySQL refuses to render it (#1573).
    #[test]
    fn set_default_is_refused_where_not_enforced() {
        use crate::migrate::{RelationSnapshot, SchemaChange};
        let child = TableSnapshot {
            name: "c".into(),
            model: "c".into(),
            fields: vec![FieldSnapshot {
                name: "p_id".into(),
                column: "p_id".into(),
                fk: Some(RelationSnapshot {
                    kind: "fk".into(),
                    to: "p".into(),
                    on: "id".into(),
                    on_delete: Some("SET DEFAULT".into()),
                }),
                ..fs("i64", false)
            }],
            composite_fks: vec![],
            db_table_comment: None,
            schema: None,
        };
        let snap = SchemaSnapshot {
            tables: vec![child],
            ..SchemaSnapshot::default()
        };
        let create = [SchemaChange::CreateTable("c".into())];
        let pg = render_changes_split_with_dialect(&create, &snap, &crate::sql::Postgres).unwrap();
        assert!(pg.deferred_fks[0].ends_with("ON DELETE SET DEFAULT"));
        #[cfg(feature = "mysql")]
        {
            let err = render_changes_split_with_dialect(&create, &snap, &crate::sql::MySql)
                .expect_err("MySQL accepts SET DEFAULT and then refuses the delete");
            assert!(err.contains("set_default"), "{err}");
        }
    }

    // -------- AlterColumn* per dialect (#1676) --------

    fn empty_snap() -> SchemaSnapshot {
        SchemaSnapshot::default()
    }

    /// `t(id, c)` with `c` NOT NULL DEFAULT 7.
    fn alter_snap() -> SchemaSnapshot {
        SchemaSnapshot {
            tables: vec![TableSnapshot {
                name: "t".into(),
                model: "t".into(),
                fields: vec![
                    FieldSnapshot {
                        primary_key: true,
                        ..fs("i64", true)
                    },
                    FieldSnapshot {
                        name: "c".into(),
                        column: "c".into(),
                        default: Some("7".into()),
                        ..fs("i64", false)
                    },
                ],
                composite_fks: vec![],
                db_table_comment: None,
                schema: None,
            }],
            ..SchemaSnapshot::default()
        }
    }

    #[cfg(any(feature = "mysql", feature = "sqlite"))]
    fn not_null() -> Vec<SchemaChange> {
        vec![SchemaChange::AlterColumnNullable {
            table: "t".into(),
            column: "c".into(),
            nullable: false,
        }]
    }

    /// `t(id, c)` with `c` of snapshot type `ty`.
    fn typed_snap(ty: &str) -> SchemaSnapshot {
        let mut snap = alter_snap();
        let c = &mut snap.tables[0].fields[1];
        c.ty = ty.into();
        c.default = None;
        c.nullable = true;
        snap
    }

    /// The upgrade from a bare `vector` / `geometry` snapshot name.
    fn upgrade(from: &str, to: &str) -> (Vec<SchemaChange>, SchemaSnapshot) {
        let changes = vec![SchemaChange::AlterColumnType {
            table: "t".into(),
            column: "c".into(),
            from: from.into(),
            to: to.into(),
        }];
        (changes, typed_snap(to))
    }

    #[test]
    fn sized_type_upgrade_is_one_cast_on_postgres() {
        let (changes, snap) = upgrade("vector", "vector(3)");
        let out =
            render_changes_split_with_dialect(&changes, &snap, &crate::sql::Postgres).unwrap();
        assert!(
            out.immediate.contains(
                &r#"ALTER TABLE "t" ALTER COLUMN "c" TYPE vector(3) USING "c"::vector(3)"#.into()
            ),
            "{:?}",
            out.immediate
        );
        let (changes, snap) = upgrade("geometry", "geometry(4326)");
        let out =
            render_changes_split_with_dialect(&changes, &snap, &crate::sql::Postgres).unwrap();
        assert!(
            out.immediate
                .iter()
                .any(|s| s.contains(" TYPE geometry(Point,4326) USING ")
                    && s.contains(r#"ST_SetSRID("c", 4326)"#)),
            "SRID-0 rows fail the plain cast: {:?}",
            out.immediate
        );
    }

    /// TEXT before and after: no rebuild, no MODIFY.
    #[cfg(any(feature = "mysql", feature = "sqlite"))]
    #[test]
    fn sized_type_upgrade_is_nothing_on_text_dialects() {
        let dialects: Vec<&dyn crate::sql::Dialect> = vec![
            #[cfg(feature = "mysql")]
            &crate::sql::MySql,
            #[cfg(feature = "sqlite")]
            &crate::sql::Sqlite,
        ];
        for d in dialects {
            for (from, to) in [
                ("vector", "vector(3)"),
                ("vector(3)", "vector(4)"),
                ("geometry", "geometry(4326)"),
            ] {
                let (changes, snap) = upgrade(from, to);
                let out = render_changes_split_with_dialect(&changes, &snap, d).unwrap();
                assert!(
                    out.immediate.is_empty(),
                    "{}: {:?}",
                    d.name(),
                    out.immediate
                );
            }
        }
    }

    #[test]
    fn alter_column_type_emits_pg_sql_on_postgres() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::AlterColumnType {
            table: "t".into(),
            column: "c".into(),
            from: "i32".into(),
            to: "i64".into(),
        }];
        let out =
            render_changes_split_with_dialect(&changes, &snap, &crate::sql::Postgres).unwrap();
        assert_eq!(out.immediate.len(), 1);
        assert!(out.immediate[0].contains("ALTER COLUMN \"c\" TYPE"));
    }

    /// `t(id, email, name)`, `email` case-insensitive.
    fn ci_snap() -> SchemaSnapshot {
        let string = |name: &str, ci: bool| FieldSnapshot {
            name: name.into(),
            column: name.into(),
            max_length: Some(100),
            case_insensitive: ci,
            nullable: true,
            ..fs("string", false)
        };
        SchemaSnapshot {
            tables: vec![TableSnapshot {
                name: "t".into(),
                model: "t".into(),
                fields: vec![
                    FieldSnapshot {
                        primary_key: true,
                        ..fs("i64", true)
                    },
                    string("email", true),
                    string("name", false),
                ],
                composite_fks: vec![],
                db_table_comment: None,
                schema: None,
            }],
            ..SchemaSnapshot::default()
        }
    }

    fn add(column: &str) -> SchemaChange {
        SchemaChange::AddColumn {
            table: "t".into(),
            column: column.into(),
        }
    }

    /// The `citext` prelude comes once, before the first CITEXT column (#2240).
    #[test]
    fn citext_extension_precedes_the_first_citext_column() {
        let render = |changes: &[SchemaChange], dialect: &dyn crate::sql::Dialect| {
            render_changes_split_with_dialect(changes, &ci_snap(), dialect)
                .unwrap()
                .immediate
        };
        let prelude = "CREATE EXTENSION IF NOT EXISTS citext SCHEMA public;";
        let pg = render(
            &[
                add("name"),
                SchemaChange::CreateTable("t".into()),
                add("email"),
            ],
            &crate::sql::Postgres,
        );
        assert_eq!(pg.iter().filter(|s| *s == prelude).count(), 1, "{pg:?}");
        assert_eq!(pg[1], prelude, "{pg:?}");
        assert!(!render(&[add("name")], &crate::sql::Postgres).contains(&prelude.to_owned()));
        #[cfg(feature = "sqlite")]
        assert!(!render(&[add("email")], &crate::sql::Sqlite).contains(&prelude.to_owned()));
    }

    /// MySQL restates the whole column, NULLs filled first.
    #[cfg(feature = "mysql")]
    #[test]
    fn alter_column_is_a_modify_on_mysql() {
        let out = render_changes_split_with_dialect(&not_null(), &alter_snap(), &crate::sql::MySql)
            .unwrap();
        assert_eq!(
            out.immediate,
            [
                "UPDATE `t` SET `c` = 7 WHERE `c` IS NULL",
                "ALTER TABLE `t` MODIFY COLUMN `c` BIGINT DEFAULT 7 NOT NULL"
            ]
        );
    }

    /// SQLite rebuilds, copying NULLs as the default.
    #[cfg(feature = "sqlite")]
    #[test]
    fn alter_column_is_a_rebuild_on_sqlite() {
        let out =
            render_changes_split_with_dialect(&not_null(), &alter_snap(), &crate::sql::Sqlite)
                .unwrap();
        assert!(out.immediate.is_empty());
        let stmts = out
            .rebuild
            .expect("a rebuild")
            .statements(&crate::sql::Sqlite);
        assert!(
            stmts[1].contains(r#"SELECT "x", COALESCE("c", 7) FROM "t""#),
            "{}",
            stmts[1]
        );
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn alter_column_max_length_is_a_no_op_on_sqlite() {
        // #1220. This used to be `..._errors_on_sqlite`, asserting a
        // rejection. SQLite gives `VARCHAR(n)` and `TEXT` the same
        // affinity and never enforces the length, so there is no DDL
        // to emit and nothing to fail — refusing it failed a
        // migration over a change that does nothing.
        let snap = empty_snap();
        let changes = vec![SchemaChange::AlterColumnMaxLength {
            table: "t".into(),
            column: "c".into(),
            from: Some(50),
            to: Some(100),
        }];
        let batch = render_changes_split_with_dialect(&changes, &snap, &crate::sql::Sqlite)
            .expect("AlterColumnMaxLength must be accepted on SQLite");
        assert!(
            batch.immediate.is_empty() && batch.deferred_fks.is_empty(),
            "no statement should be emitted, got {:?} / {:?}",
            batch.immediate,
            batch.deferred_fks,
        );
    }

    // -------- CreateM2MTable (#559 tri-dialect) --------

    fn make_create_m2m() -> Vec<SchemaChange> {
        vec![SchemaChange::CreateM2MTable {
            through: "post_tags".into(),
            src_table: "posts".into(),
            src_col: "post_id".into(),
            dst_table: "tags".into(),
            dst_col: "tag_id".into(),
        }]
    }

    fn string_pk_snap(src_len: u32, dst_ty: &str) -> SchemaSnapshot {
        let table = |name: &str, ty: &str, len: Option<u32>| {
            serde_json::json!({ "name": name, "model": name, "fields": [
                { "name": "id", "column": "id", "ty": ty, "nullable": false,
                  "primary_key": true, "max_length": len }] })
        };
        serde_json::from_value(serde_json::json!({ "tables": [
            table("posts", "string", Some(src_len)),
            table("tags", dst_ty, (dst_ty == "string").then_some(src_len)),
        ] }))
        .unwrap()
    }

    /// Every snapshot type name maps back to its type, and PG ALTERs use
    /// the dialect's own type for it.
    #[test]
    fn field_type_names_round_trip() {
        use crate::core::{ArrayElem as A, FieldType as T, RangeElem as R};
        use crate::migrate::snapshot::{field_type_from_name, field_type_name};
        use crate::sql::Dialect as _;
        let all = [
            T::I16,
            T::I32,
            T::I64,
            T::F32,
            T::F64,
            T::Bool,
            T::String,
            T::DateTime,
            T::Date,
            T::Time,
            T::Uuid,
            T::Json,
            T::Decimal,
            T::Binary,
            T::Array(A::Text),
            T::Array(A::Int),
            T::Array(A::BigInt),
            T::Range(R::Int),
            T::Range(R::BigInt),
            T::Range(R::Numeric),
            T::Range(R::Date),
            T::Range(R::DateTime),
            T::HStore,
            T::Vector(0),
            T::Vector(1536),
            T::Geometry(0),
            T::Geometry(4326),
        ];
        for t in all {
            // A new variant fails to compile here: add it to `all`.
            match t {
                T::I16
                | T::I32
                | T::I64
                | T::F32
                | T::F64
                | T::Bool
                | T::String
                | T::DateTime
                | T::Date
                | T::Time
                | T::Uuid
                | T::Json
                | T::Decimal
                | T::Binary
                | T::Array(_)
                | T::Range(_)
                | T::HStore
                | T::Vector(_)
                | T::Geometry(_) => {}
            }
            let name = field_type_name(t);
            assert_eq!(field_type_from_name(&name), Some(t), "{name}");
            assert_eq!(
                pg_type_for_ty_name(&name),
                crate::sql::Postgres.column_type(t, None),
                "{name}"
            );
        }
    }

    /// A file migration's vector/geometry column matches live DDL on every
    /// backend, and a dimension change is a type change.
    #[test]
    fn vector_and_geometry_keep_their_size_in_file_migrations() {
        use crate::core::FieldType as T;
        use crate::migrate::snapshot::field_type_name;
        use crate::sql::Dialect as _;
        for t in [T::Vector(3), T::Geometry(4326)] {
            let f = fs(&field_type_name(t), false);
            assert_eq!(
                sql_type_with_dialect(&f, &crate::sql::Postgres),
                crate::sql::Postgres.column_type(t, None)
            );
            #[cfg(feature = "mysql")]
            assert_eq!(sql_type_with_dialect(&f, &crate::sql::MySql), "TEXT");
            #[cfg(feature = "sqlite")]
            assert_eq!(sql_type_with_dialect(&f, &crate::sql::Sqlite), "TEXT");
        }
        assert_ne!(
            field_type_name(T::Vector(3)),
            field_type_name(T::Vector(4)),
            "a dimension change is not diffed"
        );
        assert_ne!(
            field_type_name(T::Geometry(4326)),
            field_type_name(T::Geometry(3857)),
            "an SRID change is not diffed"
        );
    }

    /// A sized decimal keeps `(P, S)` in its type name, so a change is an
    /// alter, and renders it on every backend.
    #[test]
    fn a_sized_decimal_keeps_its_size_in_file_migrations() {
        use crate::core::{DecimalSpec, FieldSchema, FieldType};
        use crate::migrate::snapshot::{column_type_name, field_type_from_name};
        let mut field = FieldSchema::new("amount", "amount", FieldType::Decimal);
        assert_eq!(column_type_name(&field), "decimal");
        field.decimal = Some(DecimalSpec::new(10, 2));
        let name = column_type_name(&field);
        assert_eq!(name, "decimal(10,2)");
        assert_eq!(field_type_from_name(&name), Some(FieldType::Decimal));
        let f = fs(&name, false);
        assert_eq!(
            sql_type_with_dialect(&f, &crate::sql::Postgres),
            "NUMERIC(10, 2)"
        );
        assert_eq!(pg_type_for_ty_name(&name), "NUMERIC(10, 2)");
        assert_eq!(
            sql_type_with_dialect(&f, &crate::sql::MySql),
            "DECIMAL(10, 2)"
        );
        assert_eq!(
            sql_type_with_dialect(&f, &crate::sql::Sqlite),
            "NUMERIC(10, 2)"
        );
        let mut changes = Vec::new();
        push_alter_changes(
            "t",
            &fs("decimal(10,2)", false),
            &fs("decimal(12,3)", false),
            &mut changes,
        );
        assert!(
            matches!(&changes[..], [SchemaChange::AlterColumnType { to, .. }] if to == "decimal(12,3)"),
            "{changes:?}"
        );
    }

    /// MySQL caps a key at 3072 bytes (1071) and utf8mb4 VARCHAR(n) counts 4n.
    #[test]
    fn create_m2m_table_refuses_a_mysql_key_over_3072_bytes() {
        let m2m = make_create_m2m();
        let render = |snap: &SchemaSnapshot, d: &dyn crate::sql::Dialect| {
            render_changes_split_with_dialect(&m2m, snap, d)
        };
        // 400 + 400 chars: MySQL 8 refuses it; PG and SQLite take it.
        let wide = string_pk_snap(400, "string");
        let err = render(&wide, &crate::sql::MySql).unwrap_err();
        assert!(err.contains("post_tags") && err.contains("3072"), "{err}");
        render(&wide, &crate::sql::Postgres).unwrap();
        render(&wide, &crate::sql::Sqlite).unwrap();
        // Exactly 3072 bytes, as MySQL accepts: 384 + 384, and 766 + BIGINT.
        render(&string_pk_snap(384, "string"), &crate::sql::MySql).unwrap();
        render(&string_pk_snap(766, "i64"), &crate::sql::MySql).unwrap();
        render(&string_pk_snap(767, "i64"), &crate::sql::MySql).unwrap_err();
    }

    /// A model table's pk, unique column and index fit MySQL's 3072-byte key too.
    #[test]
    fn model_table_keys_refuse_a_mysql_key_over_3072_bytes() {
        let snap = |pk: u32, code: u32, note: u32| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [{
                "name": "t", "model": "t", "fields": [
                    { "name": "id", "column": "id", "ty": "string", "nullable": false,
                      "primary_key": true, "max_length": pk },
                    { "name": "code", "column": "code", "ty": "string", "nullable": true,
                      "primary_key": false, "unique": true, "max_length": code },
                    { "name": "note", "column": "note", "ty": "string", "nullable": true,
                      "primary_key": false, "max_length": note }] }] }))
            .unwrap()
        };
        let index = |cols: &[&str]| SchemaChange::CreateIndex {
            name: "t_idx".into(),
            table: "t".into(),
            columns: cols.iter().map(|c| (*c).to_owned()).collect(),
            unique: false,
            method: "btree".into(),
            where_clause: None,
            include: Vec::new(),
        };
        let add = |c: &str| SchemaChange::AddColumn {
            table: "t".into(),
            column: c.into(),
        };
        let unique = SchemaChange::AlterColumnUnique {
            table: "t".into(),
            column: "note".into(),
            unique: true,
        };
        let create = SchemaChange::CreateTable("t".into());
        let render = |changes: &[SchemaChange], s: &SchemaSnapshot, d: &dyn crate::sql::Dialect| {
            render_changes_split_with_dialect(changes, s, d)
        };
        let fits = snap(768, 768, 768);
        let wide = [
            (create.clone(), snap(769, 10, 10)),
            (add("code"), snap(10, 769, 10)),
            (index(&["note"]), snap(10, 10, 769)),
        ];
        for (change, s) in &wide {
            let one = std::slice::from_ref(change);
            let err = render(one, s, &crate::sql::MySql).unwrap_err();
            assert!(err.contains("3072"), "{change:?}: {err}");
            render(one, s, &crate::sql::Postgres).unwrap();
            render(one, s, &crate::sql::Sqlite).unwrap();
        }
        let err = render(&[index(&["code", "note"])], &fits, &crate::sql::MySql).unwrap_err();
        assert!(err.contains("t_idx"), "{err}");
        render(std::slice::from_ref(&unique), &fits, &crate::sql::MySql).unwrap();
        render(&[unique], &snap(10, 10, 769), &crate::sql::MySql).unwrap_err();
        render(&[create, index(&["note"])], &fits, &crate::sql::MySql).unwrap();
    }

    /// Widening a column inside an existing index re-checks that index (MySQL 1071 on MODIFY).
    #[test]
    fn widening_a_column_in_an_existing_index_refuses_a_mysql_key_over_3072_bytes() {
        let snap = |x: u32| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({
                "tables": [{ "name": "a", "model": "a", "fields": [
                    { "name": "id", "column": "id", "ty": "i64", "nullable": false,
                      "primary_key": true },
                    { "name": "x", "column": "x", "ty": "string", "nullable": true,
                      "primary_key": false, "max_length": x },
                    { "name": "y", "column": "y", "ty": "string", "nullable": true,
                      "primary_key": false, "max_length": 200 }] }],
                "indexes": [{ "name": "a_x_y_uq", "table": "a", "columns": ["x", "y"],
                              "unique": true }] }))
            .unwrap()
        };
        let widen = [SchemaChange::AlterColumnMaxLength {
            table: "a".into(),
            column: "x".into(),
            from: Some(500),
            to: Some(700),
        }];
        let retype = [SchemaChange::AlterColumnType {
            table: "a".into(),
            column: "x".into(),
            from: "i64".into(),
            to: "string".into(),
        }];
        for change in [&widen[..], &retype[..]] {
            // (700 + 200) * 4 = 3600 bytes.
            let err = render_changes_split_with_dialect(change, &snap(700), &crate::sql::MySql)
                .unwrap_err();
            assert!(err.contains("a_x_y_uq") && err.contains("3072"), "{err}");
            render_changes_split_with_dialect(change, &snap(700), &crate::sql::Postgres).unwrap();
            render_changes_split_with_dialect(change, &snap(700), &crate::sql::Sqlite).unwrap();
            // (568 + 200) * 4 = 3072 bytes, as MySQL accepts.
            render_changes_split_with_dialect(change, &snap(568), &crate::sql::MySql).unwrap();
        }
    }

    /// LONGTEXT / LONGBLOB in a key is MySQL 1170: refuse it before it runs.
    #[test]
    fn mysql_refuses_a_key_on_unbounded_text_or_binary() {
        let snap = |ty: &str| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [{
                "name": "t", "model": "t", "fields": [
                    { "name": "id", "column": "id", "ty": "i64", "nullable": false,
                      "primary_key": true },
                    { "name": "c", "column": "c", "ty": ty, "nullable": true,
                      "primary_key": false, "unique": true }] }] }))
            .unwrap()
        };
        let create = [SchemaChange::CreateTable("t".into())];
        for ty in ["string", "binary"] {
            let err = render_changes_split_with_dialect(&create, &snap(ty), &crate::sql::MySql)
                .unwrap_err();
            assert!(err.contains("cannot index"), "{ty}: {err}");
            render_changes_split_with_dialect(&create, &snap(ty), &crate::sql::Postgres).unwrap();
            render_changes_split_with_dialect(&create, &snap(ty), &crate::sql::Sqlite).unwrap();
        }
    }

    #[test]
    fn create_m2m_table_postgres_defers_fk_constraints() {
        let snap = empty_snap();
        let out =
            render_changes_split_with_dialect(&make_create_m2m(), &snap, &crate::sql::Postgres)
                .unwrap();
        assert_eq!(out.immediate.len(), 1);
        // PG: ANSI " quoting + bare CREATE TABLE without FKs inline.
        assert!(out.immediate[0].contains(r#"CREATE TABLE "post_tags""#));
        assert!(out.immediate[0].contains(r#"PRIMARY KEY ("post_id", "tag_id")"#));
        // FKs deferred to ALTER TABLE ADD CONSTRAINT.
        assert_eq!(out.deferred_fks.len(), 2);
        assert!(out.deferred_fks[0].contains(r#"ADD CONSTRAINT "post_tags_post_id_fkey""#));
        assert!(out.deferred_fks[0].contains(r#"REFERENCES "posts" ("id")"#));
        assert!(out.deferred_fks[1].contains(r#"ADD CONSTRAINT "post_tags_tag_id_fkey""#));
        assert!(out.deferred_fks[1].contains(r#"REFERENCES "tags" ("id")"#));
    }

    /// A MySQL `MODIFY` restates the whole column, so it keeps the comment.
    #[test]
    fn mysql_add_column_modify_keeps_the_comment() {
        let snap: SchemaSnapshot = serde_json::from_value(serde_json::json!({ "tables": [{
            "name": "t", "model": "T", "fields": [
                { "name": "c", "column": "c", "ty": "i64", "nullable": false,
                  "primary_key": false, "db_comment": "kept" },
                { "name": "u", "column": "u", "ty": "uuid", "nullable": false,
                  "primary_key": false, "default": "gen_random_uuid()",
                  "db_comment": "kept" }] }] }))
        .unwrap();
        for column in ["c", "u"] {
            let add = [SchemaChange::AddColumn {
                table: "t".into(),
                column: column.into(),
            }];
            let out =
                render_changes_split_for_empty(&add, &snap, &crate::sql::MySql, At::default())
                    .unwrap();
            let modify = out.immediate.iter().find(|s| s.contains("MODIFY COLUMN"));
            assert!(
                modify.is_some_and(|s| s.ends_with("COMMENT 'kept'")),
                "{:?}",
                out.immediate
            );
        }
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn create_m2m_table_mysql_uses_backtick_quoting() {
        let snap = empty_snap();
        let out = render_changes_split_with_dialect(&make_create_m2m(), &snap, &crate::sql::MySql)
            .unwrap();
        // MySQL must use backticks, NOT ANSI double-quotes.
        assert_eq!(out.immediate.len(), 1);
        assert!(out.immediate[0].contains("CREATE TABLE `post_tags`"));
        assert!(out.immediate[0].contains("PRIMARY KEY (`post_id`, `tag_id`)"));
        assert!(
            !out.immediate[0].contains('"'),
            "MySQL must not contain ANSI double-quotes: {}",
            out.immediate[0]
        );
        assert_eq!(out.deferred_fks.len(), 2);
        assert!(out.deferred_fks[0].contains("ADD CONSTRAINT `post_tags_post_id_fkey`"));
        assert!(out.deferred_fks[0].contains("REFERENCES `posts` (`id`)"));
        for stmt in &out.deferred_fks {
            assert!(!stmt.contains('"'), "MySQL FK must use backticks: {stmt}");
        }
    }

    // -------- DropIndex / AddCheckConstraint / DropCheckConstraint (#559) --------

    #[test]
    fn drop_index_postgres_uses_ansi_quoting_with_if_exists() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::DropIndex {
            name: "idx_post_slug".into(),
            table: "post".into(),
        }];
        let out =
            render_changes_split_with_dialect(&changes, &snap, &crate::sql::Postgres).unwrap();
        // PostgreSQL drops by name; the table is carried for MySQL's
        // sake and must not leak into this form.
        assert_eq!(
            out.immediate,
            vec![r#"DROP INDEX IF EXISTS "idx_post_slug""#.to_string()]
        );
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn drop_index_sqlite_uses_ansi_quoting_with_if_exists() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::DropIndex {
            name: "idx_post_slug".into(),
            table: "post".into(),
        }];
        let out = render_changes_split_with_dialect(&changes, &snap, &crate::sql::Sqlite).unwrap();
        assert_eq!(
            out.immediate,
            vec![r#"DROP INDEX IF EXISTS "idx_post_slug""#.to_string()]
        );
    }

    /// MySQL renders `DROP INDEX <name> ON <table>` — the form it
    /// actually accepts.
    ///
    /// This test replaces one that asserted the opposite. The old
    /// `drop_index_mysql_rejects_until_variant_carries_table` pinned
    /// the refusal as correct behaviour, so the bug in #1588 had a
    /// green test defending it: `makemigrations` generated `DropIndex`
    /// for every index of a dropped model, and the result was
    /// un-appliable on MySQL straight out of the generator.
    /// InnoDB builds `USING HASH` as a btree, so MySQL refuses it; PG builds it.
    #[cfg(feature = "mysql")]
    #[test]
    fn hash_index_is_refused_on_mysql() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::CreateIndex {
            name: "ix_t_a".into(),
            table: "t".into(),
            columns: vec!["a".into()],
            unique: false,
            method: "hash".into(),
            where_clause: None,
            include: Vec::new(),
        }];
        let err = render_changes_split_with_dialect(&changes, &snap, &crate::sql::MySql)
            .expect_err("MySQL refuses a hash index");
        assert!(
            err.contains("ix_t_a") && err.contains("hash") && err.contains("btree"),
            "{err}"
        );
        let pg = render_changes_split_with_dialect(&changes, &snap, &crate::sql::Postgres)
            .expect("PG builds a hash index");
        assert!(pg.immediate[0].contains("USING hash"), "{:?}", pg.immediate);
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn drop_index_mysql_names_the_table() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::DropIndex {
            name: "idx_post_slug".into(),
            table: "post".into(),
        }];
        let out = render_changes_split_with_dialect(&changes, &snap, &crate::sql::MySql)
            .expect("DropIndex renders on MySQL now that the variant carries the table");
        // No `IF EXISTS` — MySQL rejects it on DROP INDEX.
        assert_eq!(
            out.immediate,
            vec!["DROP INDEX `idx_post_slug` ON `post`".to_string()]
        );
    }

    /// A migration file written before #1588 carries no `table`, and
    /// `#[serde(default)]` gives it an empty one. On MySQL that cannot
    /// be rendered, and the error has to name the file's problem rather
    /// than emit `ON ``` and let the server complain.
    #[cfg(feature = "mysql")]
    #[test]
    fn drop_index_mysql_without_a_table_says_which_file_to_fix() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::DropIndex {
            name: "idx_post_slug".into(),
            table: String::new(),
        }];
        let err = render_changes_split_with_dialect(&changes, &snap, &crate::sql::MySql)
            .expect_err("an empty table cannot render on MySQL");
        assert!(err.contains("idx_post_slug"), "{err}");
        assert!(err.contains("carries no table"), "{err}");
        assert!(err.contains("\"table\""), "names the field to add: {err}");
    }

    /// …and the same legacy file still applies on PostgreSQL, because
    /// that dialect never needed the table. An upgrade must not break
    /// migrations that were working.
    #[test]
    fn drop_index_without_a_table_still_renders_on_postgres() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::DropIndex {
            name: "idx_post_slug".into(),
            table: String::new(),
        }];
        let out =
            render_changes_split_with_dialect(&changes, &snap, &crate::sql::Postgres).unwrap();
        assert_eq!(
            out.immediate,
            vec![r#"DROP INDEX IF EXISTS "idx_post_slug""#.to_string()]
        );
    }

    #[test]
    fn add_check_constraint_postgres_works() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::AddCheckConstraint {
            name: "ck_post_views_nonneg".into(),
            table: "posts".into(),
            expr: "views >= 0".into(),
        }];
        let out =
            render_changes_split_with_dialect(&changes, &snap, &crate::sql::Postgres).unwrap();
        assert_eq!(
            out.immediate,
            vec![
                r#"ALTER TABLE "posts" ADD CONSTRAINT "ck_post_views_nonneg" CHECK (views >= 0)"#
                    .to_string()
            ]
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn add_check_constraint_mysql_uses_backticks() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::AddCheckConstraint {
            name: "ck_post_views_nonneg".into(),
            table: "posts".into(),
            expr: "views >= 0".into(),
        }];
        let out = render_changes_split_with_dialect(&changes, &snap, &crate::sql::MySql).unwrap();
        assert_eq!(
            out.immediate,
            vec![
                "ALTER TABLE `posts` ADD CONSTRAINT `ck_post_views_nonneg` CHECK (views >= 0)"
                    .to_string()
            ]
        );
    }

    /// Offline renders drop a UNIQUE by its usual name; the runner's by the catalog's (#2133).
    #[test]
    fn unique_drop_is_rendered_offline_only() {
        let drop = vec![SchemaChange::AlterColumnUnique {
            table: "t".into(),
            column: "c".into(),
            unique: false,
        }];
        let snap = alter_snap();
        let offline = render_changes(&drop, &snap).unwrap();
        assert_eq!(
            offline,
            vec![r#"ALTER TABLE "t" DROP CONSTRAINT "t_c_key""#.to_string()]
        );
        let runner =
            render_changes_split_in_schema(&drop, &snap, &crate::sql::Postgres, At::default())
                .unwrap();
        assert!(runner.immediate.is_empty(), "{:?}", runner.immediate);
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn check_constraints_rebuild_on_sqlite() {
        let mut snap = alter_snap();
        snap.checks.push(super::super::snapshot::CheckSnapshot {
            name: "ck_t_c".into(),
            table: "t".into(),
            expr: "c >= 0".into(),
        });
        let add = vec![SchemaChange::AddCheckConstraint {
            name: "ck_t_c".into(),
            table: "t".into(),
            expr: "c >= 0".into(),
        }];
        let batch = render_changes_split_with_dialect(&add, &snap, &crate::sql::Sqlite).unwrap();
        let sql = batch
            .rebuild
            .expect("a rebuild")
            .statements(&crate::sql::Sqlite);
        assert!(
            sql[0].contains(r#"CONSTRAINT "ck_t_c" CHECK (c >= 0)"#),
            "{sql:?}"
        );
        snap.checks.clear();
        let drop = vec![SchemaChange::DropCheckConstraint {
            name: "ck_t_c".into(),
            table: "t".into(),
        }];
        let batch = render_changes_split_with_dialect(&drop, &snap, &crate::sql::Sqlite).unwrap();
        let sql = batch
            .rebuild
            .expect("a rebuild")
            .statements(&crate::sql::Sqlite);
        assert!(!sql[0].contains("CHECK"), "{sql:?}");
        // Its table is dropped in the same migration: nothing to rebuild.
        let gone =
            render_changes_split_with_dialect(&drop, &empty_snap(), &crate::sql::Sqlite).unwrap();
        assert!(gone.rebuild.is_none() && gone.immediate.is_empty());
    }

    /// MySQL spells a check drop `DROP CHECK` (MariaDB `DROP CONSTRAINT`),
    /// with no `IF EXISTS`.
    ///
    /// This test previously asserted
    /// `` ALTER TABLE `t` DROP CONSTRAINT IF EXISTS `ck_x` ``, which
    /// MySQL 8.0.46 rejects outright:
    ///
    /// ```text
    /// ERROR 1064 (42000): ... right syntax to use near 'IF EXISTS `ck_x`'
    /// ```
    ///
    /// It was named `..._uses_backticks` and it did check the quoting —
    /// the statement around the quoting was simply never run against a
    /// server. That is the whole hazard of an emission test: it proves
    /// the writer emitted what its author intended, never that the
    /// server accepts it (#1461).
    #[cfg(feature = "mysql")]
    #[test]
    fn drop_check_constraint_mysql_uses_drop_check() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::DropCheckConstraint {
            name: "ck_x".into(),
            table: "t".into(),
        }];
        let out = render_changes_split_with_dialect(&changes, &snap, &crate::sql::MySql).unwrap();
        assert_eq!(
            out.immediate,
            vec!["ALTER TABLE `t` DROP /*!80000 CHECK */ /*M! CONSTRAINT */ `ck_x`".to_string()]
        );
        assert!(
            !out.immediate[0].contains("IF EXISTS"),
            "MySQL parses no `IF EXISTS` on a constraint drop"
        );
    }

    /// Postgres keeps the idempotent form; only the MySQL arm changed.
    #[test]
    fn drop_check_constraint_postgres_keeps_if_exists() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::DropCheckConstraint {
            name: "ck_x".into(),
            table: "t".into(),
        }];
        let out =
            render_changes_split_with_dialect(&changes, &snap, &crate::sql::Postgres).unwrap();
        assert_eq!(
            out.immediate,
            vec![r#"ALTER TABLE "t" DROP CONSTRAINT IF EXISTS "ck_x""#.to_string()]
        );
    }

    // -------- Add/DropCompositeFk (#559) --------

    fn make_add_composite_fk() -> Vec<SchemaChange> {
        vec![SchemaChange::AddCompositeFk {
            table: "child".into(),
            name: "fk_child_parent_composite".into(),
            to: "parent".into(),
            from: vec!["pa_id".into(), "pb_id".into()],
            on: vec!["a_id".into(), "b_id".into()],
        }]
    }

    #[test]
    fn add_composite_fk_postgres_defers_with_ansi_quoting() {
        let snap = empty_snap();
        let out = render_changes_split_with_dialect(
            &make_add_composite_fk(),
            &snap,
            &crate::sql::Postgres,
        )
        .unwrap();
        assert_eq!(out.immediate.len(), 0);
        assert_eq!(out.deferred_fks.len(), 1);
        let stmt = &out.deferred_fks[0];
        assert!(stmt.contains(r#"ALTER TABLE "child""#));
        // Per table: MySQL names FKs per database.
        assert!(stmt.contains(r#"ADD CONSTRAINT "child_fk_child_parent_composite_fkey""#));
        assert!(stmt.contains(r#"FOREIGN KEY ("pa_id", "pb_id")"#));
        assert!(stmt.contains(r#"REFERENCES "parent" ("a_id", "b_id")"#));
    }

    /// Drops, alters and renames name the table in the schema, so they never
    /// reach a same-named table later on `search_path`.
    #[test]
    fn in_schema_render_qualifies_every_drop_and_alter() {
        let snap = alter_snap();
        let (t, c) = (|| "t".to_owned(), || "c".to_owned());
        let changes = [
            SchemaChange::DropColumn {
                table: t(),
                column: c(),
            },
            SchemaChange::DropTable(t()),
            SchemaChange::DropM2MTable { through: t() },
            SchemaChange::AddColumn {
                table: t(),
                column: c(),
            },
            SchemaChange::AlterColumnNullable {
                table: t(),
                column: c(),
                nullable: false,
            },
            SchemaChange::AlterColumnDefault {
                table: t(),
                column: c(),
                from: None,
                to: Some("8".into()),
            },
            SchemaChange::AlterColumnDefault {
                table: t(),
                column: c(),
                from: None,
                to: None,
            },
            SchemaChange::AlterColumnMaxLength {
                table: t(),
                column: c(),
                from: None,
                to: Some(9),
            },
            SchemaChange::RenameTable {
                old_name: t(),
                new_name: "u".into(),
            },
            SchemaChange::RenameColumn {
                table: t(),
                old_column: c(),
                new_column: "d".into(),
            },
            SchemaChange::DropIndex {
                name: "t_c_idx".into(),
                table: t(),
            },
            SchemaChange::AddCheckConstraint {
                name: "t_c_check".into(),
                table: t(),
                expr: "c > 0".into(),
            },
        ];
        for change in changes {
            let out = render_changes_split_in_schema(
                std::slice::from_ref(&change),
                &snap,
                &crate::sql::Postgres,
                At::in_schema(Some("t1")),
            )
            .unwrap();
            let stmts: Vec<&String> = out.immediate.iter().chain(&out.deferred_fks).collect();
            assert!(!stmts.is_empty(), "{change:?}");
            for stmt in stmts {
                assert!(stmt.contains(r#""t1"."t"#), "{change:?}: {stmt}");
            }
        }
    }

    /// #1645 — the m2m and composite arms qualify their targets too.
    #[test]
    fn in_schema_render_qualifies_every_fk_target() {
        let snap = empty_snap();
        let mut changes = make_create_m2m();
        changes.extend(make_add_composite_fk());
        let out = render_changes_split_in_schema(
            &changes,
            &snap,
            &crate::sql::Postgres,
            At::in_schema(Some("t1")),
        )
        .unwrap();
        assert!(out.deferred_fks[0].contains(r#"REFERENCES "t1"."posts" ("id")"#));
        assert!(out.deferred_fks[1].contains(r#"REFERENCES "t1"."tags" ("id")"#));
        assert!(out.deferred_fks[2].contains(r#"REFERENCES "t1"."parent" ("a_id", "b_id")"#));
    }

    /// #2308 — the widened PK's sequence is looked up in the schema.
    #[test]
    fn in_schema_render_qualifies_the_sequence_widen() {
        let snap: SchemaSnapshot = serde_json::from_value(serde_json::json!({ "tables": [{
            "name": "item", "model": "Item", "fields": [{
                "name": "id", "column": "id", "ty": "i64", "nullable": false,
                "primary_key": true, "auto": true }] }] }))
        .unwrap();
        let widen = [SchemaChange::AlterColumnType {
            table: "item".into(),
            column: "id".into(),
            from: "i32".into(),
            to: "i64".into(),
        }];
        let out = render_changes_split_in_schema(
            &widen,
            &snap,
            &crate::sql::Postgres,
            At::in_schema(Some("t1")),
        )
        .unwrap();
        let seq = out
            .immediate
            .iter()
            .find(|s| s.contains("pg_get_serial_sequence"));
        assert!(
            seq.is_some_and(|s| s.contains(r#"pg_get_serial_sequence('"t1"."item"', 'id')"#)),
            "{:?}",
            out.immediate
        );
        assert!(
            out.immediate[0].starts_with(r#"ALTER TABLE "t1"."item" ALTER COLUMN"#),
            "and the ALTER beside it: {:?}",
            out.immediate
        );
    }

    /// #1645 — the plain per-field FK arm qualifies its target.
    #[test]
    fn in_schema_render_qualifies_a_field_fk() {
        let table: TableSnapshot = serde_json::from_value(serde_json::json!({
            "name": "child", "model": "Child", "fields": [{
                "name": "user_id", "column": "user_id", "ty": "i64",
                "nullable": false, "primary_key": false,
                "fk": { "kind": "fk", "to": "rustango_users", "on": "id" },
            }],
        }))
        .unwrap();
        let pg = &crate::sql::Postgres;
        let fk = constraints_sql_from_snapshot(&table, pg, At::in_schema(Some("t1"))).unwrap();
        assert!(
            fk[0].contains(r#"REFERENCES "t1"."rustango_users" ("id")"#),
            "{fk:?}"
        );
        let fk = constraints_sql_from_snapshot(&table, pg, At::default()).unwrap();
        assert!(
            fk[0].contains(r#"REFERENCES "rustango_users" ("id")"#),
            "{fk:?}"
        );
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn add_composite_fk_mysql_uses_backticks() {
        let snap = empty_snap();
        let out =
            render_changes_split_with_dialect(&make_add_composite_fk(), &snap, &crate::sql::MySql)
                .unwrap();
        assert_eq!(out.deferred_fks.len(), 1);
        let stmt = &out.deferred_fks[0];
        assert!(stmt.contains("ALTER TABLE `child`"));
        assert!(stmt.contains("ADD CONSTRAINT `child_fk_child_parent_composite_fkey`"));
        assert!(stmt.contains("FOREIGN KEY (`pa_id`, `pb_id`)"));
        assert!(stmt.contains("REFERENCES `parent` (`a_id`, `b_id`)"));
        assert!(
            !stmt.contains('"'),
            "MySQL output must not contain ANSI quotes: {stmt}"
        );
    }

    #[test]
    fn drop_composite_fk_postgres_uses_ansi_quoting() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::DropCompositeFk {
            table: "child".into(),
            name: "fk_x".into(),
        }];
        let out =
            render_changes_split_with_dialect(&changes, &snap, &crate::sql::Postgres).unwrap();
        assert_eq!(
            out.immediate,
            vec![r#"ALTER TABLE "child" DROP CONSTRAINT IF EXISTS "child_fk_x_fkey""#.to_string()]
        );
    }

    /// MySQL spells an FK drop `DROP FOREIGN KEY`, with no `IF EXISTS`.
    ///
    /// Same story as `drop_check_constraint_mysql_uses_drop_check`: this
    /// asserted the Postgres shape, which is error 1064 on MySQL. The
    /// correct branch already existed one module away, in
    /// `ddl::drop_constraints_sql_with_dialect`, and `diff.rs` did not
    /// use it (#1461).
    #[cfg(feature = "mysql")]
    #[test]
    fn drop_composite_fk_mysql_uses_drop_foreign_key() {
        let snap = empty_snap();
        let changes = vec![SchemaChange::DropCompositeFk {
            table: "child".into(),
            name: "fk_x".into(),
        }];
        let out = render_changes_split_with_dialect(&changes, &snap, &crate::sql::MySql).unwrap();
        assert_eq!(
            out.immediate,
            vec!["ALTER TABLE `child` DROP FOREIGN KEY `child_fk_x_fkey`".to_string()]
        );
        assert!(
            !out.immediate[0].contains("IF EXISTS"),
            "MySQL parses no `IF EXISTS` on a constraint drop"
        );
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn create_m2m_table_sqlite_inlines_fks_in_create() {
        let snap = empty_snap();
        let out = render_changes_split_with_dialect(&make_create_m2m(), &snap, &crate::sql::Sqlite)
            .unwrap();
        // SQLite: FKs MUST be inline in CREATE TABLE — no deferred ALTERs.
        assert_eq!(out.immediate.len(), 1);
        assert_eq!(
            out.deferred_fks.len(),
            0,
            "SQLite must NOT defer FK constraints: {:?}",
            out.deferred_fks
        );
        let stmt = &out.immediate[0];
        assert!(stmt.contains(r#"CREATE TABLE "post_tags""#));
        assert!(stmt.contains(r#"PRIMARY KEY ("post_id", "tag_id")"#));
        assert!(stmt.contains(r#"CONSTRAINT "post_tags_post_id_fkey" FOREIGN KEY ("post_id") REFERENCES "posts" ("id") ON DELETE CASCADE"#));
        assert!(stmt.contains(r#"CONSTRAINT "post_tags_tag_id_fkey" FOREIGN KEY ("tag_id") REFERENCES "tags" ("id") ON DELETE CASCADE"#));
    }
}
