//! SQLite's table rebuild: the one path for every change it cannot `ALTER`
//! (#1557, #1982), after <https://sqlite.org/lang_altertable.html#otheralter>.
//!
//! The runner turns FK enforcement off before the transaction, as step 1
//! requires: inside one the pragma is a no-op, and `DROP TABLE` would then
//! cascade into the rows that reference the table. A rename with
//! `legacy_alter_table` cannot dodge that: with FKs on it still rewrites
//! the children's `REFERENCES`.

use super::snapshot::{CheckSnapshot, SchemaSnapshot, TableSnapshot};
use crate::sql::Dialect;

/// The new table's name is this and the old name, until the swap.
pub(super) const REBUILD_PREFIX: &str = crate::core::framework_table("_rustango_rebuild_");

/// Rebuild one table into `target`'s shape: create it under a new name,
/// copy the rows, drop the old table, rename, then re-create its indexes
/// and triggers. Inbound FKs name the table, so they follow the rename.
#[derive(Debug, Clone, PartialEq)]
pub struct TableRebuild {
    target: TableSnapshot,
    /// The table's CHECKs: SQLite only takes them in `CREATE TABLE` (#2127).
    checks: Vec<CheckSnapshot>,
    /// Live columns the rebuild may leave behind; any other one refuses it.
    dropping: Vec<String>,
    /// `(column, expression)` copied instead of the bare column.
    copy: Vec<(String, String)>,
    /// A column whose single-column UNIQUE index goes, and the declared
    /// index names that stay.
    unique_drop: Option<(String, Vec<String>)>,
}

impl TableRebuild {
    /// A rebuild into `target`. Every stored target column is copied by name,
    /// so the old table must have each one.
    #[must_use]
    pub(crate) fn new(target: &TableSnapshot, checks: Vec<CheckSnapshot>) -> Self {
        Self {
            target: target.clone(),
            checks,
            dropping: Vec::new(),
            copy: Vec::new(),
            unique_drop: None,
        }
    }

    /// Leave out `column`'s single-column UNIQUE indexes, whatever their
    /// name, except the declared ones in `keep`.
    #[must_use]
    pub(crate) fn dropping_unique(mut self, column: &str, keep: Vec<String>) -> Self {
        self.unique_drop = Some((column.to_owned(), keep));
        self
    }

    /// Copy `column` as `expr` over the old table, e.g. a `COALESCE` that
    /// fills the NULLs a new NOT NULL refuses.
    #[must_use]
    pub(crate) fn copy_as(mut self, column: &str, expr: String) -> Self {
        self.copy.push((column.to_owned(), expr));
        self
    }

    /// Let the rebuild leave the live `column` behind.
    #[must_use]
    pub(crate) fn dropping(mut self, column: &str) -> Self {
        self.dropping.push(column.to_owned());
        self
    }

    /// `Some` where `dialect` changes `table` by rebuilding it into its shape
    /// in `after`.
    pub(crate) fn needed(
        dialect: &dyn Dialect,
        after: &SchemaSnapshot,
        table: &str,
    ) -> Option<Result<Self, String>> {
        dialect.alters_by_rebuild().then(|| {
            let checks = after.checks.iter().filter(|c| c.table == table);
            after
                .table(table)
                .map(|t| Self::new(t, checks.cloned().collect()))
                .ok_or_else(|| format!("no snapshot entry for `{table}` to rebuild it from"))
        })
    }

    /// The table being rebuilt.
    #[must_use]
    pub fn table(&self) -> &str {
        &self.target.name
    }

    /// Steps 4 to 7: create the new table, copy the rows, drop the old one,
    /// rename. Indexes and triggers are the runner's, read from the catalog.
    /// SQLite only: it writes `sqlite_sequence`.
    #[must_use]
    pub(crate) fn statements(&self, dialect: &dyn Dialect) -> Vec<String> {
        let old = &self.target.name;
        let new = format!("{REBUILD_PREFIX}{old}");
        let mut create = super::diff::create_table_sql_as(
            &self.target,
            &new,
            dialect,
            super::diff::At::default(),
        );
        if !self.checks.is_empty() {
            create.pop();
            for c in &self.checks {
                create.push_str(&format!(
                    ", CONSTRAINT {} CHECK ({})",
                    dialect.quote_ident(&c.name),
                    c.expr
                ));
            }
            create.push(')');
        }
        let mut out = vec![create];
        out.extend(self.copy_and_swap(dialect, &new));
        out
    }

    /// Steps 5 to 7 after `new` exists: copy the rows, keep the
    /// AUTOINCREMENT mark, drop the old table, rename `new` into its place.
    #[must_use]
    pub(crate) fn copy_and_swap(&self, dialect: &dyn Dialect, new: &str) -> Vec<String> {
        let old = &self.target.name;
        let stored = || {
            self.target
                .fields
                .iter()
                .filter(|f| f.generated_as.is_none())
        };
        let cols = stored()
            .map(|f| dialect.quote_ident(&f.column))
            .collect::<Vec<_>>()
            .join(", ");
        let exprs = stored()
            .map(|f| {
                self.copy
                    .iter()
                    .find(|(c, _)| *c == f.column)
                    .map_or_else(|| dialect.quote_ident(&f.column), |(_, e)| e.clone())
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut out = vec![format!(
            "INSERT INTO {} ({cols}) SELECT {exprs} FROM {}",
            dialect.quote_ident(new),
            dialect.quote_ident(old)
        )];
        let autoincrement = dialect.serial_type_includes_primary_key()
            && self
                .target
                .fields
                .iter()
                .any(|f| f.auto && f.primary_key && super::snapshot::is_integer_ty(&f.ty));
        if autoincrement {
            // Keep the high-water mark, or ids of deleted rows come back.
            let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
            out.push(format!(
                "DELETE FROM sqlite_sequence WHERE name = {}",
                lit(new)
            ));
            out.push(format!(
                "INSERT INTO sqlite_sequence (name, seq) \
                 SELECT {}, seq FROM sqlite_sequence WHERE name = {}",
                lit(new),
                lit(old)
            ));
        }
        out.push(format!("DROP TABLE {}", dialect.quote_ident(old)));
        out.push(format!(
            "ALTER TABLE {} RENAME TO {}",
            dialect.quote_ident(new),
            dialect.quote_ident(old)
        ));
        out
    }

    /// UNIQUE names the new `CREATE TABLE` carries itself.
    #[cfg(feature = "sqlite")]
    fn inline_uniques(&self) -> Vec<String> {
        self.target
            .fields
            .iter()
            .filter(|f| f.unique && !f.primary_key && f.generated_as.is_none())
            .map(|f| super::ddl::unique_constraint_name(&self.target.name, &f.column))
            .collect()
    }

    /// Run the rebuild in `tx`, whose connection has FK enforcement off.
    #[cfg(feature = "sqlite")]
    pub(crate) async fn run(&self, tx: &mut RebuildTx<'_>) -> Result<(), super::MigrateError> {
        if !tx.fks_off {
            return Err(super::MigrateError::Validation(format!(
                "rebuilding `{}` needs FOREIGN KEY enforcement off",
                self.table()
            )));
        }
        // A column the snapshot doesn't know would be lost without a word.
        let live: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
            .bind(self.table())
            .fetch_all(&mut *tx.tx)
            .await?;
        if let Some(lost) = live
            .iter()
            .find(|c| !self.dropping.contains(c) && self.target.field(c).is_none())
        {
            return Err(super::MigrateError::Validation(format!(
                "rebuilding `{}` would lose its column `{lost}`, which the migration's \
                 snapshot does not have; add it to the model or drop it first",
                self.table()
            )));
        }
        // Step 3: what DROP TABLE takes with it, minus what CREATE re-adds.
        let mut saved: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, sql FROM sqlite_master \
             WHERE tbl_name = ? AND type IN ('index', 'trigger') AND sql IS NOT NULL \
             ORDER BY type = 'trigger', rowid",
        )
        .bind(self.table())
        .fetch_all(&mut *tx.tx)
        .await?;
        let mut inline = self.inline_uniques();
        if let Some((column, keep)) = &self.unique_drop {
            let names: Vec<String> = sqlx::query_scalar(
                "SELECT il.name FROM pragma_index_list(?) il \
                 WHERE il.\"unique\" = 1 AND il.origin = 'c' \
                 AND (SELECT COUNT(*) FROM pragma_index_info(il.name)) = 1 \
                 AND (SELECT ii.name FROM pragma_index_info(il.name) ii) = ?",
            )
            .bind(self.table())
            .bind(column)
            .fetch_all(&mut *tx.tx)
            .await?;
            inline.extend(names.into_iter().filter(|n| !keep.contains(n)));
        }
        // An index on a column the rebuild leaves behind goes with it.
        let gone: Vec<&String> = live
            .iter()
            .filter(|c| self.target.field(c).is_none())
            .collect();
        if !gone.is_empty() {
            let cols: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT il.name, ii.name FROM pragma_index_list(?) il, pragma_index_info(il.name) ii",
            )
            .bind(self.table())
            .fetch_all(&mut *tx.tx)
            .await?;
            inline.extend(
                cols.into_iter()
                    .filter(|(_, c)| c.as_ref().is_some_and(|c| gone.contains(&c)))
                    .map(|(n, _)| n),
            );
        }
        let before = self.orphans(tx).await?;
        saved.retain(|(n, _)| !inline.contains(n));
        swap(
            tx,
            &format!("`{}`", self.table()),
            &self.statements(&crate::sql::Sqlite),
            &saved,
        )
        .await?;
        // Step 10, for this table and its referrers.
        let after = self.orphans(tx).await?;
        refuse_new_orphans(&format!("`{}`", self.table()), &before, after)
    }

    #[cfg(feature = "sqlite")]
    async fn orphans(&self, tx: &mut RebuildTx<'_>) -> Result<Vec<Orphan>, sqlx::Error> {
        orphans(tx, Some(self.table())).await
    }
}

/// A `PRAGMA foreign_key_check` row: child table, rowid, parent table, and
/// the child's FK column(s).
#[cfg(feature = "sqlite")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Orphan {
    table: String,
    rowid: Option<i64>,
    parent: String,
    column: Option<String>,
}

#[cfg(feature = "sqlite")]
type OrphanRow = (String, Option<i64>, String, Option<String>);

#[cfg(feature = "sqlite")]
impl From<OrphanRow> for Orphan {
    fn from((table, rowid, parent, column): OrphanRow) -> Self {
        Self {
            table,
            rowid,
            parent,
            column,
        }
    }
}

/// `PRAGMA foreign_key_check` rows of `?` (every table with no argument),
/// each with the FK's column names.
#[cfg(feature = "sqlite")]
const FK_CHECK: &str = "SELECT c.\"table\" AS \"table\", c.rowid AS rowid, c.parent AS parent, \
     (SELECT group_concat(f.\"from\", ', ') FROM pragma_foreign_key_list(c.\"table\") f \
      WHERE f.id = c.fkid) AS \"column\" FROM pragma_foreign_key_check";

/// `PRAGMA foreign_key_check` rows of `table` and the tables that reference
/// it (every table when `None`); none when FK enforcement was off to begin with.
#[cfg(feature = "sqlite")]
pub(crate) async fn orphans(
    tx: &mut RebuildTx<'_>,
    table: Option<&str>,
) -> Result<Vec<Orphan>, sqlx::Error> {
    if !tx.check {
        return Ok(Vec::new());
    }
    let Some(table) = table else {
        let rows: Vec<OrphanRow> = crate::sql::audited::query_as(format!("{FK_CHECK} c"))
            .fetch_all(&mut *tx.tx)
            .await?;
        return Ok(rows.into_iter().map(Orphan::from).collect());
    };
    let mut tables: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT m.name FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
         WHERE m.type = 'table' AND f.\"table\" = ?",
    )
    .bind(table)
    .fetch_all(&mut *tx.tx)
    .await?;
    tables.push(table.to_owned());
    let mut out = Vec::new();
    for t in &tables {
        let rows: Vec<OrphanRow> = crate::sql::audited::query_as(format!("{FK_CHECK}(?) c"))
            .bind(t)
            .fetch_all(&mut *tx.tx)
            .await?;
        out.extend(rows.into_iter().map(Orphan::from));
    }
    Ok(out)
}

/// Refuse when `after` holds an orphan `before` did not: only a row the
/// rebuild orphaned refuses it, not an old one elsewhere (step 10).
#[cfg(feature = "sqlite")]
pub(crate) fn refuse_new_orphans(
    what: &str,
    before: &[Orphan],
    after: Vec<Orphan>,
) -> Result<(), super::MigrateError> {
    let new: Vec<_> = after.into_iter().filter(|o| !before.contains(o)).collect();
    if let Some(o) = new.first() {
        let column = o.column.as_deref().unwrap_or("?");
        let row = o
            .rowid
            .map_or_else(|| "a row".to_owned(), |r| format!("rowid {r}"));
        return Err(super::MigrateError::Validation(format!(
            "rebuilding {what} left {} row(s) whose FOREIGN KEY points at no row: first \
             `{}`.`{column}` at {row} -> `{}`. Point those rows at an existing `{}` row or \
             set `{column}` to NULL (or delete them), then run the migration again; \
             the rebuild was rolled back",
            new.len(),
            o.table,
            o.parent,
            o.parent
        )));
    }
    Ok(())
}

/// Run a rebuild's `statements` (`DROP TABLE` + `RENAME TO`) in `tx` as
/// SQLite allows: `legacy_alter_table` on, so a view or trigger naming the
/// table survives the rename; each `saved` `(name, sql)` the drop took
/// along is re-created; a view that compiled before still compiles. Engine
/// v1 and v2 rebuild through it.
#[cfg(feature = "sqlite")]
pub(crate) async fn swap(
    tx: &mut RebuildTx<'_>,
    what: &str,
    statements: &[String],
    saved: &[(String, String)],
) -> Result<(), super::MigrateError> {
    let views = working_views(tx).await?;
    // Else RENAME TO fails on a view or trigger naming the dropped table.
    sqlx::query("PRAGMA legacy_alter_table = ON")
        .execute(&mut *tx.tx)
        .await?;
    let mut ran = Ok(());
    for stmt in statements {
        ran = crate::sql::audited::query(stmt.to_owned())
            .execute(&mut *tx.tx)
            .await
            .map(drop);
        if ran.is_err() {
            break;
        }
    }
    // A connection setting that sqlx never resets, so restore it on every path.
    sqlx::query("PRAGMA legacy_alter_table = OFF")
        .execute(&mut *tx.tx)
        .await?;
    ran?;
    for (name, sql) in saved {
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = ?")
            .bind(name)
            .fetch_one(&mut *tx.tx)
            .await?;
        if left == 0 {
            crate::sql::audited::query(sql.to_owned())
                .execute(&mut *tx.tx)
                .await?;
        }
    }
    for view in &views {
        if let Err(e) = probe_view(tx, view).await {
            return Err(super::MigrateError::Validation(format!(
                "rebuilding {what} breaks the view `{view}` ({e}); drop or change the view first"
            )));
        }
    }
    Ok(())
}

/// Every trigger's `(name, sql)`: what a rebuild must put back, as the drop
/// takes the rebuilt table's along.
#[cfg(feature = "sqlite")]
pub(crate) async fn triggers(tx: &mut RebuildTx<'_>) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND sql IS NOT NULL \
         ORDER BY rowid",
    )
    .fetch_all(&mut *tx.tx)
    .await
}

/// The views that compile now, so a rebuild can tell the ones it broke.
#[cfg(feature = "sqlite")]
async fn working_views(tx: &mut RebuildTx<'_>) -> Result<Vec<String>, sqlx::Error> {
    let all: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'view' ORDER BY rowid")
            .fetch_all(&mut *tx.tx)
            .await?;
    let mut out = Vec::with_capacity(all.len());
    for view in all {
        if probe_view(tx, &view).await.is_ok() {
            out.push(view);
        }
    }
    Ok(out)
}

/// Compile `view`'s query without reading a row.
#[cfg(feature = "sqlite")]
async fn probe_view(tx: &mut RebuildTx<'_>, view: &str) -> Result<(), sqlx::Error> {
    let probe = format!(
        "SELECT * FROM {} LIMIT 0",
        crate::sql::quote_with(view, '"')
    );
    crate::sql::audited::query(probe)
        .execute(&mut *tx.tx)
        .await
        .map(drop)
}

/// `after` with `table` as it is after the op that `later` follows: its
/// shape from [`shape_at`], its CHECKs and indexes under that name (#2140)
/// without the ones a later op adds, and its FK targets under their names
/// then. Also returns whether a later rename touches it, so its FKs cannot
/// wait for the end of the migration (#2149).
pub(crate) fn snapshot_at(
    table: &str,
    later: &[super::Operation],
    after: &SchemaSnapshot,
) -> Result<(SchemaSnapshot, bool), String> {
    use super::Operation as Op;
    use super::SchemaChange as SC;
    let (mut shape, last) = shape_at(table, later, after)?;
    let mut renamed = last != table;
    // Undo the later renames of its FK targets and their columns, last first.
    for op in later.iter().rev() {
        let Op::Schema(change) = op else {
            continue;
        };
        for r in shape.fields.iter_mut().filter_map(|f| f.fk.as_mut()) {
            renamed |= undo_target_rename(change, &mut r.to, &mut [&mut r.on]);
        }
        for c in &mut shape.composite_fks {
            let mut on: Vec<&mut String> = c.on.iter_mut().collect();
            renamed |= undo_target_rename(change, &mut c.to, &mut on);
        }
    }
    let mut at = after.clone();
    at.tables.retain(|t| t.name != table);
    at.tables.push(shape);
    at.checks.retain(|c| {
        !later.iter().any(
            |op| matches!(op, Op::Schema(SC::AddCheckConstraint { name, .. }) if *name == c.name),
        )
    });
    for c in at.checks.iter_mut().filter(|c| c.table == last) {
        c.table = table.to_owned();
    }
    at.indexes.retain(|i| {
        !later
            .iter()
            .any(|op| matches!(op, Op::Schema(SC::CreateIndex { name, .. }) if *name == i.name))
    });
    for i in at.indexes.iter_mut().filter(|i| i.table == last) {
        i.table = table.to_owned();
    }
    Ok((at, renamed))
}

/// Undo `change` on an FK's target `to` and its columns `on`, if it
/// renamed either. Whether it did.
fn undo_target_rename(
    change: &super::SchemaChange,
    to: &mut String,
    on: &mut [&mut String],
) -> bool {
    use super::SchemaChange as SC;
    match change {
        SC::RenameTable { old_name, new_name } if to == new_name => {
            to.clone_from(old_name);
            true
        }
        SC::RenameColumn {
            table,
            old_column,
            new_column,
        } if table == to => {
            let mut hit = false;
            for c in on.iter_mut().filter(|c| **c == new_column) {
                c.clone_from(old_column);
                hit = true;
            }
            hit
        }
        _ => false,
    }
}

/// `columns` of `table` once the renames in `later` have run.
pub(crate) fn columns_at_end(
    table: &str,
    columns: &[String],
    later: &[super::Operation],
) -> Vec<String> {
    use super::SchemaChange as SC;
    let mut name = table.to_owned();
    let mut columns = columns.to_vec();
    for op in later {
        match op {
            super::Operation::Schema(SC::RenameTable { old_name, new_name })
                if *old_name == name =>
            {
                name.clone_from(new_name);
            }
            super::Operation::Schema(SC::RenameColumn {
                table,
                old_column,
                new_column,
            }) if *table == name => {
                for c in columns.iter_mut().filter(|c| *c == old_column) {
                    c.clone_from(new_column);
                }
            }
            _ => {}
        }
    }
    columns
}

/// `table`'s name once the renames in `later` have run.
pub(crate) fn name_at_end(table: &str, later: &[super::Operation]) -> String {
    let mut name = table.to_owned();
    for op in later {
        if let super::Operation::Schema(super::SchemaChange::RenameTable { old_name, new_name }) =
            op
        {
            if *old_name == name {
                name.clone_from(new_name);
            }
        }
    }
    name
}

/// `table`'s shape after the op that `later` follows, from the migration's
/// final `after`: later renames, added columns and FK actions undone. A
/// later op this cannot undo is refused rather than rebuilt past. Also
/// returns the table's name at the end.
fn shape_at(
    table: &str,
    later: &[super::Operation],
    after: &SchemaSnapshot,
) -> Result<(TableSnapshot, String), String> {
    use super::SchemaChange as SC;
    // The table's name when each later op runs.
    let mut name = table.to_owned();
    let mut named = Vec::new();
    for op in later {
        let super::Operation::Schema(change) = op else {
            continue;
        };
        named.push((change, name.clone()));
        if let SC::RenameTable { old_name, new_name } = change {
            if *old_name == name {
                name.clone_from(new_name);
            }
        }
    }
    let mut t = after
        .table(&name)
        .cloned()
        .ok_or_else(|| format!("no snapshot entry for `{name}` to rebuild `{table}` from"))?;
    t.name = table.to_owned();
    for (change, name) in named.into_iter().rev() {
        if change.table() != name {
            continue;
        }
        match change {
            SC::AddColumn { column, .. } => t.fields.retain(|f| f.column != *column),
            SC::RenameColumn {
                old_column,
                new_column,
                ..
            } => {
                if let Some(f) = t.fields.iter_mut().find(|f| f.column == *new_column) {
                    f.column.clone_from(old_column);
                }
                let from = t.composite_fks.iter_mut().flat_map(|c| c.from.iter_mut());
                for c in from.filter(|c| *c == new_column) {
                    c.clone_from(old_column);
                }
            }
            SC::AlterColumnType { column, from, .. } => {
                field(&mut t, column)?.ty.clone_from(from);
            }
            SC::AlterColumnNullable {
                column, nullable, ..
            } => field(&mut t, column)?.nullable = !nullable,
            SC::AlterColumnDefault { column, from, .. } => {
                // An older file sets NOT NULL before the default; keep the
                // default so that rebuild can fill the NULLs with it.
                let f = field(&mut t, column)?;
                if f.nullable || from.is_some() {
                    f.default.clone_from(from);
                }
            }
            SC::AlterColumnMaxLength { column, from, .. } => {
                field(&mut t, column)?.max_length = *from;
            }
            SC::AlterColumnComment { column, from, .. } => {
                field(&mut t, column)?.db_comment.clone_from(from);
            }
            SC::AlterTableComment { from, .. } => t.db_table_comment.clone_from(from),
            SC::AlterColumnUnique { column, unique, .. } => {
                field(&mut t, column)?.unique = !unique;
            }
            SC::AlterFkOnDelete { column, from, .. } => {
                if let Some(rel) = t
                    .fields
                    .iter_mut()
                    .find(|f| f.column == *column)
                    .and_then(|f| f.fk.as_mut())
                {
                    rel.on_delete.clone_from(from);
                }
            }
            SC::AddCompositeFk { name, .. } => t.composite_fks.retain(|c| c.name != *name),
            // Gone by then: the rebuild may drop it early. A later CHECK is
            // taken out of the snapshot by the caller.
            SC::DropColumn { .. }
            | SC::DropCompositeFk { .. }
            | SC::AddCheckConstraint { .. }
            | SC::DropCheckConstraint { .. }
            | SC::RenameTable { .. }
            | SC::CreateIndex { .. }
            | SC::DropIndex { .. }
            | SC::AddExclusionConstraint { .. }
            | SC::DropExclusionConstraint { .. } => {}
            other => {
                return Err(format!(
                    "`{table}` is rebuilt before a later `{other:?}` on it in the same \
                     migration; move that change to a migration of its own"
                ))
            }
        }
    }
    Ok((t, name))
}

fn field<'t>(
    t: &'t mut TableSnapshot,
    column: &str,
) -> Result<&'t mut super::snapshot::FieldSnapshot, String> {
    let name = t.name.clone();
    t.fields
        .iter_mut()
        .find(|f| f.column == column)
        .ok_or_else(|| format!("`{name}.{column}` is altered later but not in the snapshot"))
}

/// A pooled SQLite connection for migration DDL, FK enforcement off when it
/// may rebuild (steps 1 and 12). Dropped unfinished, it closes rather than
/// return to the pool with enforcement off.
#[cfg(feature = "sqlite")]
pub(crate) struct RebuildConn {
    conn: crate::sql::DbConn<sqlx::Sqlite>,
    fks_off: bool,
    was_on: bool,
    finished: bool,
}

#[cfg(feature = "sqlite")]
impl RebuildConn {
    /// A connection from `pool`; with `rebuilds`, FK enforcement turned off.
    pub(crate) async fn acquire(
        pool: &crate::sql::SqlitePool,
        rebuilds: bool,
    ) -> Result<Self, sqlx::Error> {
        let mut conn = pool.acquire().await?;
        let mut was_on = false;
        if rebuilds {
            was_on = sqlx::query_scalar::<_, i64>("PRAGMA foreign_keys")
                .fetch_one(&mut *conn)
                .await?
                == 1;
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *conn)
                .await?;
        }
        Ok(Self {
            conn,
            fks_off: rebuilds,
            was_on,
            finished: false,
        })
    }

    pub(crate) async fn begin(&mut self) -> Result<RebuildTx<'_>, sqlx::Error> {
        // Write lock first: a deferred tx that reads can't upgrade past
        // another writer's commit, and busy_timeout doesn't retry that.
        let mut tx = self.conn.begin_with("BEGIN IMMEDIATE").await?;
        // A connection idle while another one ran DDL prepares `RENAME COLUMN`
        // against its cached schema; reading `sqlite_master` reloads it.
        sqlx::query(crate::sql::SQLITE_SCHEMA_RELOAD)
            .fetch_all(&mut *tx)
            .await?;
        Ok(RebuildTx {
            tx,
            fks_off: self.fks_off,
            check: self.was_on,
        })
    }

    /// Step 12: FK enforcement back as it was.
    pub(crate) async fn finish(mut self) -> Result<(), sqlx::Error> {
        if self.was_on {
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *self.conn)
                .await?;
        }
        self.finished = true;
        Ok(())
    }
}

#[cfg(feature = "sqlite")]
impl Drop for RebuildConn {
    fn drop(&mut self) {
        if !self.finished && self.fks_off {
            self.conn.close_on_drop();
        }
    }
}

/// The migration transaction on a [`RebuildConn`].
#[cfg(feature = "sqlite")]
pub(crate) struct RebuildTx<'c> {
    tx: crate::sql::DbTx<'c, sqlx::Sqlite>,
    fks_off: bool,
    /// FK enforcement was on, so a rebuild checks what it orphaned.
    check: bool,
}

#[cfg(feature = "sqlite")]
impl RebuildTx<'_> {
    pub(crate) async fn commit(self) -> Result<(), super::MigrateError> {
        self.tx.commit().await?;
        Ok(())
    }
}

#[cfg(feature = "sqlite")]
impl std::ops::Deref for RebuildTx<'_> {
    type Target = sqlx::SqliteConnection;
    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

#[cfg(feature = "sqlite")]
impl std::ops::DerefMut for RebuildTx<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.tx
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use serde_json::{json, Value};

    fn step(dir: &std::path::Path, name: &str, prev: Option<&str>, fields: &[Value], op: Value) {
        let snap =
            json!({ "tables": [{ "name": "widgets", "model": "Widget", "fields": fields }] });
        let mig: crate::migrate::file::Migration = serde_json::from_value(json!({
            "name": name, "created_at": "2026-01-01T00:00:00Z", "prev": prev,
            "snapshot": snap, "forward": [{ "schema": op }],
        }))
        .unwrap();
        crate::migrate::file::write(&dir.join(format!("{name}.json")), &mig).unwrap();
    }

    /// The pragma on both pooled connections, held at once so each is read.
    async fn legacy_alter_table(sq: &crate::sql::SqlitePool) -> i64 {
        let mut conns = [sq.acquire().await.unwrap(), sq.acquire().await.unwrap()];
        let mut on = 0;
        for c in &mut conns {
            let v: i64 = sqlx::query_scalar("PRAGMA legacy_alter_table")
                .fetch_one(&mut **c)
                .await
                .unwrap();
            on = on.max(v);
        }
        on
    }

    /// A rebuild keeps a view and another table's trigger naming the table
    /// working, leaves `legacy_alter_table` off, and refuses to break a view.
    #[tokio::test]
    async fn rebuild_keeps_views_valid() {
        let tmp = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}?mode=rwc", tmp.path().join("v.db").display());
        let sq = crate::sql::SqlitePoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        let pool = crate::sql::Pool::from(sq.clone());
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let id = json!({ "name": "id", "column": "id", "ty": "i64",
                         "nullable": false, "primary_key": true });
        // A table-level UNIQUE makes SQLite's DROP COLUMN a rebuild too.
        let code = json!({ "name": "code", "column": "code", "ty": "string",
                           "nullable": true, "primary_key": false, "unique": true });
        let name = |default: Option<&str>| {
            json!({ "name": "name", "column": "name", "ty": "string",
                    "nullable": true, "primary_key": false, "default": default })
        };
        let all = [id.clone(), code.clone(), name(None)];
        step(
            &dir,
            "0001_initial",
            None,
            &all,
            json!({ "CreateTable": "widgets" }),
        );
        crate::migrate::migrate(&pool, &dir).await.unwrap();
        for sql in [
            "INSERT INTO widgets (code, name) VALUES ('a', 'first')",
            "CREATE VIEW wv AS SELECT id, name FROM widgets",
            "CREATE TABLE log (id INTEGER)",
            "CREATE TRIGGER lt AFTER INSERT ON log BEGIN \
             INSERT INTO widgets (code) VALUES ('t'); END",
        ] {
            sqlx::query(sql).execute(&sq).await.unwrap();
        }

        let defaulted = [id.clone(), code.clone(), name(Some("'x'"))];
        let alter = json!({ "AlterColumnDefault": { "table": "widgets", "column": "name",
                                                    "from": null, "to": "'x'" } });
        step(
            &dir,
            "0002_default",
            Some("0001_initial"),
            &defaulted,
            alter,
        );
        crate::migrate::migrate(&pool, &dir)
            .await
            .expect("a view and a trigger naming the table do not block the rebuild");
        let names: Vec<String> = sqlx::query_scalar("SELECT name FROM wv")
            .fetch_all(&sq)
            .await
            .unwrap();
        assert_eq!(names, ["first"]);
        sqlx::query("INSERT INTO log VALUES (1)")
            .execute(&sq)
            .await
            .expect("the trigger still finds the table");
        assert_eq!(legacy_alter_table(&sq).await, 0);

        let drop = json!({ "DropColumn": { "table": "widgets", "column": "name" } });
        step(&dir, "0003_drop", Some("0002_default"), &[id, code], drop);
        let err = crate::migrate::migrate(&pool, &dir)
            .await
            .expect_err("dropping the view's column breaks it");
        assert!(err.to_string().contains("breaks the view `wv`"), "{err}");
        assert_eq!(legacy_alter_table(&sq).await, 0);
        sqlx::query("SELECT name FROM wv")
            .fetch_all(&sq)
            .await
            .expect("the failed rebuild rolled back");
    }

    /// A pooled connection idle while another one changed the schema still
    /// sees the new column in its migration transaction.
    #[tokio::test]
    async fn migration_tx_sees_ddl_from_another_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}?mode=rwc", tmp.path().join("r.db").display());
        let opts: sqlx::sqlite::SqliteConnectOptions = url.parse().unwrap();
        // Two connections, so the migration must take the stale one.
        let sq = crate::sql::SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(opts.journal_mode(sqlx::sqlite::SqliteJournalMode::Wal))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE t (a INTEGER)")
            .execute(&sq)
            .await
            .unwrap();
        let stale = sq.acquire().await.unwrap();
        let mut other = sq.acquire().await.unwrap();
        sqlx::query("ALTER TABLE t ADD COLUMN nick TEXT")
            .execute(&mut *other)
            .await
            .unwrap();
        // `other` stays held, so the migration gets the stale connection.
        drop(stale);
        let mut conn = super::RebuildConn::acquire(&sq, false).await.unwrap();
        let mut tx = conn.begin().await.unwrap();
        sqlx::query("ALTER TABLE t RENAME COLUMN nick TO nick2")
            .execute(&mut *tx)
            .await
            .expect("the rename sees the column another connection added");
    }

    /// A write committed while the migration tx is open waits for it,
    /// rather than leaving the migration's DDL `database is locked`.
    #[tokio::test]
    async fn migration_tx_holds_the_write_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}?mode=rwc", tmp.path().join("r.db").display());
        let opts: sqlx::sqlite::SqliteConnectOptions = url.parse().unwrap();
        let sq = crate::sql::SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(opts.journal_mode(sqlx::sqlite::SqliteJournalMode::Wal))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE t (a INTEGER)")
            .execute(&sq)
            .await
            .unwrap();
        let mut conn = super::RebuildConn::acquire(&sq, false).await.unwrap();
        let mut tx = conn.begin().await.unwrap();
        let writer = {
            let sq = sq.clone();
            tokio::spawn(async move { sqlx::query("INSERT INTO t VALUES (1)").execute(&sq).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        sqlx::query("CREATE TABLE u (b INTEGER)")
            .execute(&mut *tx)
            .await
            .expect("the migration keeps its write lock");
        tx.commit().await.unwrap();
        writer
            .await
            .unwrap()
            .expect("the writer ran after the migration");
    }
}
