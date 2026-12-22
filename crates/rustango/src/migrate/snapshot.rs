//! Schema snapshots: a serializable copy of the model registry.
//!
//! A snapshot records table and column metadata as JSON, so two of
//! them can be diffed into DDL. It keeps only what the DDL writer
//! needs: type, nullability, primary key, `max_length`, min/max and
//! relations. Bounds become `CHECK` constraints and relations become
//! `FOREIGN KEY` statements.

use crate::core::{inventory, FieldType, ModelEntry, ModelSchema, Relation};
use serde::{Deserialize, Serialize};

/// Framework tables that exist in **every** rustango database, the
/// registry and every tenant, because both need audit rows and a
/// content-type catalog. A migration has one scope and cannot say
/// "both", so these appear in every scope's system migrations and
/// each database gets its own copy.
pub const SHARED_SYSTEM_TABLES: &[&str] = &["rustango_audit_log", "rustango_content_types"];

/// `true` when at least one framework model *declares* `scope`.
///
/// This is **not** the same as "the scope's snapshot is non-empty".
/// [`SHARED_SYSTEM_TABLES`] belong to the tenant scope but are copied
/// into every scope, so a registry snapshot is never empty even in a
/// build with no registry database.
#[must_use]
pub fn scope_owns_system_tables(scope: crate::core::ModelScope) -> bool {
    inventory::iter::<ModelEntry>
        .into_iter()
        .any(|e| e.schema.scope == scope && in_system_chain(e.schema, scope))
}

/// Whether `scope`'s system migrations create `schema`'s table.
#[must_use]
pub(crate) fn in_system_chain(schema: &ModelSchema, scope: crate::core::ModelScope) -> bool {
    (schema.scope == scope || SHARED_SYSTEM_TABLES.contains(&schema.table))
        && schema.table.starts_with("rustango_")
        && schema.owns_table()
}

/// A snapshot of every registered model, ordered by table name.
/// Stored format: frozen engine v1, with every `*Snapshot` type it holds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[non_exhaustive]
pub struct SchemaSnapshot {
    pub tables: Vec<TableSnapshot>,
    /// Junction tables from `ModelSchema::m2m`, sorted by `through`.
    /// Older snapshot files have no such key and load as empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub m2m_tables: Vec<M2MTableSnapshot>,
    /// Indexes from `ModelSchema::indexes`, sorted by name. Older
    /// snapshot files load as empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<IndexSnapshot>,
    /// CHECK constraints from `ModelSchema::check_constraints`, sorted
    /// by name. Older snapshot files load as empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<CheckSnapshot>,
    /// Postgres `EXCLUDE` constraints from
    /// `ModelSchema::exclusion_constraints`, sorted by name. Postgres
    /// only: MySQL and SQLite render nothing and log a warning. Older
    /// snapshot files load as empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excludes: Vec<ExclusionSnapshot>,
}

/// Snapshot of one Postgres `EXCLUDE` constraint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, PartialOrd)]
#[non_exhaustive]
pub struct ExclusionSnapshot {
    pub name: String,
    pub table: String,
    pub using: String,
    /// `(column, operator)` pairs in declaration order.
    pub elements: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_clause: Option<String>,
}

/// Snapshot of one table-level CHECK constraint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, PartialOrd)]
#[non_exhaustive]
pub struct CheckSnapshot {
    pub name: String,
    pub table: String,
    pub expr: String,
}

/// Snapshot of one `CREATE INDEX` declaration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, PartialOrd)]
#[non_exhaustive]
pub struct IndexSnapshot {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub unique: bool,
    /// Access method, lowercase: `btree`, `gin`, `gist`, `brin`,
    /// `spgist`, `hash` or `bloom`. Missing or unknown means `btree`,
    /// so older snapshot files still load.
    #[serde(default = "default_index_method")]
    pub method: String,
    /// `WHERE <expr>` clause for a partial index. `None` gives a
    /// plain index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_clause: Option<String>,
    /// Covering-index columns. Postgres 11 and newer only; MySQL and
    /// SQLite drop the clause and log a warning.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
}

impl IndexSnapshot {
    /// A plain (non-unique, btree) index `name` on `table(columns)`.
    #[must_use]
    pub fn new(name: impl Into<String>, table: impl Into<String>, columns: Vec<String>) -> Self {
        Self {
            name: name.into(),
            table: table.into(),
            columns,
            unique: false,
            method: default_index_method(),
            where_clause: None,
            include: Vec::new(),
        }
    }
}

fn default_index_method() -> String {
    "btree".to_owned()
}

/// Snapshot of one many-to-many junction table.
///
/// Equality and order ignore which end is the source: a mirrored
/// declaration is the same table, and a flip must not rebuild it (#2000).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct M2MTableSnapshot {
    /// Junction table name, such as `"post_tags"`.
    pub through: String,
    /// Source model's table, such as `"posts"`.
    pub src_table: String,
    /// Junction column pointing at the source, such as `"post_id"`.
    pub src_col: String,
    /// Target model's table, such as `"app_tags"`.
    pub dst_table: String,
    /// Junction column pointing at the target, such as `"tag_id"`.
    pub dst_col: String,
}

impl M2MTableSnapshot {
    /// The `(table, column)` ends, sorted.
    fn key(&self) -> (&str, [(&str, &str); 2]) {
        let mut e = [
            (&*self.src_table, &*self.src_col),
            (&*self.dst_table, &*self.dst_col),
        ];
        e.sort_unstable();
        (&self.through, e)
    }

    /// Source is the end that sorts first, so the snapshot never flips.
    fn canonical(mut self) -> Self {
        if (&self.src_table, &self.src_col) > (&self.dst_table, &self.dst_col) {
            std::mem::swap(&mut self.src_table, &mut self.dst_table);
            std::mem::swap(&mut self.src_col, &mut self.dst_col);
        }
        self
    }
}

impl PartialEq for M2MTableSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl PartialOrd for M2MTableSnapshot {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.key().cmp(&other.key()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct TableSnapshot {
    pub name: String,
    pub model: String,
    pub fields: Vec<FieldSnapshot>,
    /// Multi-column FKs from `#[rustango(fk_composite(...))]`. Left
    /// out of the JSON when empty, so older snapshots stay
    /// diff-clean.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub composite_fks: Vec<CompositeFkSnapshot>,
    /// Table comment from `db_table_comment = "..."`; absent in older snapshots.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub db_table_comment: Option<String>,
    /// The logical `schema = "…"` of a table in another database. The
    /// runner resolves it per tenant; absent for every other table.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub schema: Option<String>,
}

/// Serialized [`crate::core::CompositeFkRelation`], stored per table
/// in [`TableSnapshot`] in declaration order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct CompositeFkSnapshot {
    /// Relation name, a free-form Rust identifier.
    pub name: String,
    /// Target table name.
    pub to: String,
    /// Source columns, in declaration order.
    pub from: Vec<String>,
    /// Target columns, same length and order as `from`.
    pub on: Vec<String>,
}

/// A MySQL text type a model's field cannot name.
#[cfg(feature = "jobs-postgres")]
#[derive(Clone, Copy)]
pub(crate) enum MySqlText {
    /// `VARCHAR(n)` in the table's own collation.
    Chars(u32),
    /// `VARCHAR(n)` that compares byte for byte.
    Bytes(u32),
    /// `TEXT`, up to 65,535 bytes.
    Text,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct FieldSnapshot {
    pub name: String,
    pub column: String,
    pub ty: String,
    pub nullable: bool,
    pub primary_key: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub max_length: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub min: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub max: Option<i64>,
    /// Raw SQL fragment for `DEFAULT` if the model declared one.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub default: Option<String>,
    /// `true` for an `Auto<T>` field: a server-assigned PK that
    /// becomes `BIGSERIAL` or `SERIAL` in DDL.
    #[serde(skip_serializing_if = "is_false", default)]
    pub auto: bool,
    /// `true` when the model declared `#[rustango(unique)]`.
    #[serde(skip_serializing_if = "is_false", default)]
    pub unique: bool,
    /// Case-insensitive text column. The DDL writer then uses
    /// `dialect.ci_text_type(max_length)`.
    #[serde(skip_serializing_if = "is_false", default)]
    pub case_insensitive: bool,
    /// Text of a bootstrap table compared by case and accent on MySQL too:
    /// `dialect.cs_text_type(max_length)`. Never in a migration file.
    #[serde(skip)]
    pub(crate) case_sensitive: bool,
    /// SQL expression for a `GENERATED ALWAYS AS (...) STORED`
    /// column. Must be captured here: system migrations render from
    /// the snapshot, not the live registry.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub generated_as: Option<String>,
    /// Column comment from `db_comment="..."`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub db_comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub fk: Option<RelationSnapshot>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct RelationSnapshot {
    /// `"fk"` or `"o2o"`.
    pub kind: String,
    pub to: String,
    pub on: String,
    /// The `ON DELETE` action as its SQL token: `"CASCADE"`,
    /// `"SET NULL"` and so on.
    ///
    /// Must be captured here. System migrations render from the
    /// snapshot, so an action missing from it never reaches the
    /// database and a declared `cascade` silently becomes
    /// `NO ACTION`. Older snapshots with no key load as `None`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub on_delete: Option<String>,
}

/// Keep one model per table, or the migration emits two `CREATE TABLE`s.
pub(crate) fn one_owner_per_table<'a>(
    entries: impl Iterator<Item = &'a ModelEntry>,
) -> Vec<&'a ModelEntry> {
    // A custom user model declares
    // `rustango_users` while the built-in `User` derive is always
    // present, so both reach the inventory. Dedupe by table and
    // let the downstream model win: naming a framework table is a
    // deliberate override.
    let mut by_table: std::collections::BTreeMap<&'static str, &'a ModelEntry> =
        std::collections::BTreeMap::new();
    for e in entries {
        match by_table.entry(e.schema.table) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(e);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                let held = *slot.get();
                match (held.is_framework(), e.is_framework()) {
                    // Downstream model overrides the framework's own.
                    (true, false) => {
                        tracing::warn!(
                            target: "rustango::migrate",
                            table = %e.schema.table,
                            model = %e.module_path,
                            "a project model is overriding a framework table — its \
                             schema will be used instead of rustango's. If this was \
                             not intended, the table name is a typo."
                        );
                        slot.insert(e);
                    }
                    // Two downstream models on one table is
                    // ambiguous. Pick by module path, not
                    // inventory order, so the migration is the
                    // same on every build, and warn about it.
                    (false, false) => {
                        tracing::warn!(
                            target: "rustango::migrate",
                            table = %e.schema.table,
                            candidates = %format!("{}, {}", held.module_path, e.module_path),
                            "two models declare the same table — using the \
                             lexicographically first module path; remove one or mark it `proxy`"
                        );
                        if e.module_path < held.module_path {
                            slot.insert(e);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    by_table.into_values().collect()
}

impl SchemaSnapshot {
    /// A snapshot of `tables` with no junction tables, indexes or constraints.
    #[must_use]
    pub fn new(tables: Vec<TableSnapshot>) -> Self {
        Self {
            tables,
            ..Self::default()
        }
    }

    /// Capture every model registered in the binary's `inventory`.
    ///
    /// `#[rustango(view)]` models are left out. The operator owns
    /// their SQL view, so the diff must never emit `CREATE TABLE` or
    /// `DROP TABLE` for one.
    #[must_use]
    pub fn from_registry() -> Self {
        Self::from_user_entries(inventory::iter::<ModelEntry>.into_iter())
    }

    /// Capture only the models whose
    /// [`crate::core::ModelSchema::scope`] matches `scope`, so
    /// `makemigrations` writes registry and tenant changes into
    /// separate files tagged with the matching
    /// [`super::MigrationScope`].
    ///
    /// **The split is required.** A registry table inside a
    /// tenant-scoped migration replays under the tenant's
    /// `search_path`, where its ALTERs hit the registry copy and
    /// fail.
    #[must_use]
    pub fn from_registry_for_scope(scope: crate::core::ModelScope) -> Self {
        Self::from_user_entries(
            inventory::iter::<ModelEntry>
                .into_iter()
                .filter(|e| e.schema.scope == scope),
        )
    }

    /// Capture only **framework** models, those with a `rustango_`
    /// table name, whose scope matches `scope`. This is the "system
    /// app": `makemigrations` writes it to the project's
    /// `system/migrations/` folder. User models are left out so the
    /// framework's migrations never mix with the app's.
    ///
    /// Every scope also carries [`SHARED_SYSTEM_TABLES`], so a
    /// non-empty snapshot does not mean the scope is in use. Use
    /// [`scope_owns_system_tables`] for that.
    #[must_use]
    pub fn from_registry_system_for_scope(scope: crate::core::ModelScope) -> Self {
        let matching = inventory::iter::<ModelEntry>
            .into_iter()
            .filter(|e| in_system_chain(e.schema, scope));
        let entries = one_owner_per_table(matching);
        let mut tables: Vec<TableSnapshot> = entries
            .iter()
            .map(|e| TableSnapshot::from_schema(e.schema))
            .collect();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        let m2m_tables = collect_m2m_tables(entries.iter().map(|e| e.schema));
        let indexes = collect_indexes(entries.iter().map(|e| e.schema));
        let checks = collect_checks(entries.iter().map(|e| e.schema));
        let excludes = collect_excludes(entries.iter().map(|e| e.schema));
        Self {
            tables,
            m2m_tables,
            indexes,
            checks,
            excludes,
        }
    }

    /// Keep only the tables, indexes and checks whose owning model has
    /// [`crate::core::ModelSchema::scope`] equal to `scope`.
    ///
    /// Use it on an on-disk snapshot before diffing: older snapshots
    /// hold every framework table whatever scope the migration ran in.
    ///
    /// A table no longer in the inventory counts as
    /// [`ModelScope::Tenant`](crate::core::ModelScope::Tenant), which
    /// matches `MigrationScope`'s
    /// default and never pulls a removed registry table back into a
    /// tenant migration.
    #[must_use]
    pub fn filtered_to_scope(&self, scope: crate::core::ModelScope) -> Self {
        self.filtered_by_scope(scope, crate::core::ModelScope::Tenant)
    }

    /// [`Self::filtered_to_scope`], counting a table no model owns as `unowned`.
    pub(crate) fn filtered_by_scope(
        &self,
        scope: crate::core::ModelScope,
        unowned: crate::core::ModelScope,
    ) -> Self {
        let scope_of =
            |table: &str| ModelEntry::for_table(table).map_or(unowned, |e| e.schema.scope);
        let tables: Vec<TableSnapshot> = self
            .tables
            .iter()
            .filter(|t| scope_of(&t.name) == scope)
            .cloned()
            .collect();
        // M2M, indexes and checks hang off a parent table, so keep
        // only those whose parent survived the filter.
        let table_names: std::collections::HashSet<&str> =
            tables.iter().map(|t| t.name.as_str()).collect();
        let m2m_tables = self
            .m2m_tables
            .iter()
            .filter(|m| table_names.contains(m.src_table.as_str()))
            .cloned()
            .collect();
        let indexes = self
            .indexes
            .iter()
            .filter(|i| table_names.contains(i.table.as_str()))
            .cloned()
            .collect();
        let checks = self
            .checks
            .iter()
            .filter(|c| table_names.contains(c.table.as_str()))
            .cloned()
            .collect();
        let excludes = self
            .excludes
            .iter()
            .filter(|x| table_names.contains(x.table.as_str()))
            .cloned()
            .collect();
        Self {
            tables,
            m2m_tables,
            indexes,
            checks,
            excludes,
        }
    }

    /// Capture only the models whose [`ModelEntry::resolved_app_label`]
    /// is `app`, for `manage makemigrations <app>`.
    ///
    /// Models with no app label are left out: they belong to the
    /// project's top-level `migrations/` folder.
    #[must_use]
    pub fn from_registry_for_app(app: &str) -> Self {
        Self::from_user_entries(
            inventory::iter::<ModelEntry>
                .into_iter()
                .filter(|e| e.resolved_app_label() == Some(app)),
        )
    }

    /// Snapshot the table-owning entries: views, unmanaged models and
    /// proxies are dropped, and one model is kept per table.
    fn from_user_entries<'a>(entries: impl Iterator<Item = &'a ModelEntry>) -> Self {
        let owners = one_owner_per_table(entries.filter(|e| e.schema.owns_table()));
        Self::build_from(owners.into_iter().map(|e| e.schema))
    }

    /// Capture an explicit list of model schemas instead of the whole
    /// inventory. Use it for a curated snapshot, such as a bootstrap
    /// migration pinned to a few known tables.
    ///
    /// `#[rustango(view)]` models are skipped, as in
    /// [`Self::from_registry`].
    #[must_use]
    pub fn from_models(models: &[&ModelSchema]) -> Self {
        Self::build_from(models.iter().copied().filter(|s| s.owns_table()))
    }

    /// Like [`Self::from_models`], but keeps `managed = false`
    /// models. The `ensure_*` table helpers need this: their models
    /// sit outside the migration set, yet the helper still renders
    /// their `CREATE TABLE` from [`ModelSchema`] instead of
    /// hand-written per-dialect DDL. Views are still skipped.
    #[must_use]
    pub fn from_models_forced(models: &[&ModelSchema]) -> Self {
        Self::build_from(models.iter().copied().filter(|s| !s.is_view))
    }

    /// Compare `columns`, bounded text of a bootstrap `table`, by case and
    /// accent on MySQL too. A model has no attribute for it yet.
    #[cfg(feature = "jobs-postgres")]
    #[must_use]
    pub(crate) fn case_sensitive(mut self, table: &str, columns: &[&str]) -> Self {
        for f in self
            .tables
            .iter_mut()
            .filter(|t| t.name == table)
            .flat_map(|t| &mut t.fields)
        {
            f.case_sensitive |= columns.contains(&f.column.as_str());
        }
        self
    }

    /// Keep `model`, a bootstrap table older than its model, as releases
    /// before it made the table on `d`: its columns in the model's order, and
    /// on MySQL the text types `texts` and the clock those defaults use.
    #[cfg(feature = "jobs-postgres")]
    #[must_use]
    pub(crate) fn as_first_made(
        mut self,
        d: &dyn crate::sql::Dialect,
        model: &ModelSchema,
        texts: &[(&str, MySqlText)],
    ) -> Self {
        let Some(table) = self.tables.iter_mut().find(|t| t.name == model.table) else {
            return self;
        };
        table
            .fields
            .sort_by_key(|f| model.fields.iter().position(|m| m.column == f.column));
        if d.kind() == crate::sql::DialectKind::Mysql {
            for f in &mut table.fields {
                match texts.iter().find(|(c, _)| *c == f.column).map(|t| t.1) {
                    Some(MySqlText::Chars(n)) => f.max_length = Some(n),
                    Some(MySqlText::Bytes(n)) => {
                        f.ty = format!("varchar({n}) character set utf8mb4 collate utf8mb4_bin");
                    }
                    Some(MySqlText::Text) => f.ty = "text".to_owned(),
                    None => {}
                }
                if f.default.as_deref() == Some("now()") {
                    f.default = Some("CURRENT_TIMESTAMP(6)".to_owned());
                }
            }
        }
        self
    }

    /// Shared body of [`Self::from_models`] and
    /// [`Self::from_models_forced`], over an already-filtered
    /// iterator.
    fn build_from<'a>(models: impl Iterator<Item = &'a ModelSchema>) -> Self {
        let models: Vec<&ModelSchema> = models.collect();
        let mut tables: Vec<TableSnapshot> = models
            .iter()
            .map(|s| TableSnapshot::from_schema(s))
            .collect();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        let m2m_tables = collect_m2m_tables(models.iter().copied());
        let indexes = collect_indexes(models.iter().copied());
        let checks = collect_checks(models.iter().copied());
        let excludes = collect_excludes(models.iter().copied());
        Self {
            tables,
            m2m_tables,
            indexes,
            checks,
            excludes,
        }
    }

    /// New composite FKs whose target columns are neither the target's
    /// primary key nor a full unique key in that order: PG and MySQL
    /// refuse them at `migrate`, SQLite at the first write. Targets outside this snapshot are
    /// not checked.
    pub(crate) fn unkeyed_composite_fks(&self, prev: &Self) -> Vec<String> {
        let mut out = Vec::new();
        for t in &self.tables {
            for fk in &t.composite_fks {
                let unchanged = prev
                    .table(&t.name)
                    .is_some_and(|p| p.composite_fks.contains(fk));
                if unchanged {
                    continue;
                }
                let Some(target) = self.table(&fk.to) else {
                    continue;
                };
                if !self.is_unique_key(target, &fk.on) {
                    out.push(format!(
                        "`{}.{}`: ({}) on `{}` is not its primary key or a unique key; \
                         add `unique_together = \"{}\"` to the target model",
                        t.name,
                        fk.name,
                        fk.on.join(", "),
                        fk.to,
                        fk.on.join(", "),
                    ));
                }
            }
        }
        out
    }

    /// Whether `columns`, in order, are `table`'s primary key, a unique
    /// column, or a full unique index: MySQL wants the key's own order.
    fn is_unique_key(&self, table: &TableSnapshot, columns: &[String]) -> bool {
        let pk: Vec<&String> = table
            .fields
            .iter()
            .filter(|f| f.primary_key)
            .map(|f| &f.column)
            .collect();
        if pk.iter().copied().eq(columns.iter()) {
            return true;
        }
        if let [one] = columns {
            if table.fields.iter().any(|f| f.unique && f.column == *one) {
                return true;
            }
        }
        self.indexes.iter().any(|i| {
            i.table == table.name && i.unique && i.where_clause.is_none() && i.columns == columns
        })
    }

    /// Look up an M2M table snapshot by junction table name.
    #[must_use]
    pub fn m2m_table(&self, through: &str) -> Option<&M2MTableSnapshot> {
        self.m2m_tables.iter().find(|t| t.through == through)
    }

    /// Look up an index snapshot by name.
    #[must_use]
    pub fn index(&self, name: &str) -> Option<&IndexSnapshot> {
        self.indexes.iter().find(|i| i.name == name)
    }

    /// Look up a check-constraint snapshot by name.
    #[must_use]
    pub fn check(&self, name: &str) -> Option<&CheckSnapshot> {
        self.checks.iter().find(|c| c.name == name)
    }

    /// Look up a table by SQL name.
    #[must_use]
    pub fn table(&self, name: &str) -> Option<&TableSnapshot> {
        self.tables.iter().find(|t| t.name == name)
    }

    /// Carry `prev`'s entries for tables whose model is now unmanaged or a
    /// view: migrations stop owning the table but never drop it (#2576).
    pub(crate) fn keep_unmanaged(&mut self, prev: &Self) {
        let kept: std::collections::HashSet<&str> = prev
            .tables
            .iter()
            .map(|t| t.name.as_str())
            .filter(|t| {
                self.table(t).is_none()
                    && ModelEntry::for_table(t)
                        .is_some_and(|e| !e.schema.managed || e.schema.is_view)
            })
            .collect();
        if kept.is_empty() {
            return;
        }
        let on_kept = |t: &str| kept.contains(t);
        for t in prev.tables.iter().filter(|t| on_kept(&t.name)) {
            self.tables.push(t.clone());
        }
        let m2m: Vec<M2MTableSnapshot> = prev
            .m2m_tables
            .iter()
            .filter(|m| on_kept(&m.src_table) || on_kept(&m.dst_table))
            .filter(|m| self.m2m_table(&m.through).is_none())
            .cloned()
            .collect();
        self.m2m_tables.extend(m2m);
        for i in prev.indexes.iter().filter(|i| on_kept(&i.table)) {
            self.indexes.push(i.clone());
        }
        for c in prev.checks.iter().filter(|c| on_kept(&c.table)) {
            self.checks.push(c.clone());
        }
        for x in prev.excludes.iter().filter(|x| on_kept(&x.table)) {
            self.excludes.push(x.clone());
        }
        self.sort();
    }

    /// Index each FK of a managed table that no index, unique column or
    /// primary key leads with, as engine v2's make does: a new FK gets
    /// `<table>_<columns>_idx`, one `prev` has keeps only the index this gave it.
    /// Returns the names of the indexes it adds for new FKs.
    pub(crate) fn cover_fks(&mut self, prev: &Self) -> Vec<String> {
        let mut add: Vec<IndexSnapshot> = Vec::new();
        let mut new: Vec<String> = Vec::new();
        for t in &self.tables {
            if ModelEntry::for_table(&t.name).is_some_and(|e| !e.schema.managed || e.schema.is_view)
            {
                continue;
            }
            let single = t
                .fields
                .iter()
                .filter(|f| f.fk.is_some())
                .map(|f| vec![f.column.clone()]);
            let mut fks: Vec<Vec<String>> = single
                .chain(t.composite_fks.iter().map(|c| c.from.clone()))
                .collect();
            // Wider FKs first: their index covers a narrower one on its lead.
            fks.sort_by_key(|c| std::cmp::Reverse(c.len()));
            let pk: Vec<String> = t
                .fields
                .iter()
                .filter(|f| f.primary_key)
                .map(|f| f.column.clone())
                .collect();
            for cols in fks {
                let leads = |ix: &[String]| ix.len() >= cols.len() && ix[..cols.len()] == cols[..];
                let unique =
                    cols.len() == 1 && t.fields.iter().any(|f| f.column == cols[0] && f.unique);
                let indexed = self
                    .indexes
                    .iter()
                    .chain(&add)
                    .any(|i| i.table == t.name && leads(&i.columns));
                if unique || leads(&pk) || indexed {
                    continue;
                }
                let had = prev.table(&t.name).is_some_and(|p| {
                    p.fields
                        .iter()
                        .any(|f| f.fk.is_some() && cols.len() == 1 && f.column == cols[0])
                        || p.composite_fks.iter().any(|c| c.from == cols)
                });
                let joined = cols.join("_");
                let on_cols = |i: &IndexSnapshot| i.table == t.name && i.columns == cols;
                if had {
                    // An FK made before these indexes keeps what it has: the
                    // index this added for it, else none. A declared one goes.
                    let auto =
                        super::v2::state::pg_object_name(&t.name, Some(&joined), "idx", |n| {
                            prev.indexes.iter().any(|i| i.name == n && !on_cols(i))
                        });
                    let kept = prev.indexes.iter().find(|i| i.name == auto && on_cols(i));
                    add.extend(kept.cloned());
                    continue;
                }
                let name = super::v2::state::pg_object_name(&t.name, Some(&joined), "idx", |n| {
                    self.index(n).is_some() || add.iter().any(|i| i.name == n)
                });
                new.push(name.clone());
                add.push(IndexSnapshot::new(name, t.name.clone(), cols));
            }
        }
        if !add.is_empty() {
            self.indexes.extend(add);
            self.sort();
        }
        new
    }

    /// Apply a hand-written `RenameTable` / `RenameColumn`; one already in
    /// the snapshot is a no-op (#2573).
    pub(crate) fn apply_rename(&mut self, change: &super::SchemaChange) {
        use super::SchemaChange as SC;
        let swap = |s: &mut String, from: &str, to: &str| {
            if s == from {
                *s = to.to_owned();
            }
        };
        match change {
            SC::RenameTable { old_name, new_name } => {
                let taken = self.table(new_name).is_some() || self.m2m_table(new_name).is_some();
                // A junction's own name: `through` is all that names it.
                if let Some(m) = self.m2m_tables.iter_mut().find(|m| m.through == *old_name) {
                    if !taken {
                        m.through.clone_from(new_name);
                        self.sort();
                    }
                    return;
                }
                if taken || self.table(old_name).is_none() {
                    return;
                }
                for t in &mut self.tables {
                    swap(&mut t.name, old_name, new_name);
                    for rel in t.fields.iter_mut().filter_map(|f| f.fk.as_mut()) {
                        swap(&mut rel.to, old_name, new_name);
                    }
                    for c in &mut t.composite_fks {
                        swap(&mut c.to, old_name, new_name);
                    }
                }
                for m in &mut self.m2m_tables {
                    swap(&mut m.src_table, old_name, new_name);
                    swap(&mut m.dst_table, old_name, new_name);
                }
                for i in &mut self.indexes {
                    swap(&mut i.table, old_name, new_name);
                }
                for c in &mut self.checks {
                    swap(&mut c.table, old_name, new_name);
                }
                for x in &mut self.excludes {
                    swap(&mut x.table, old_name, new_name);
                }
            }
            SC::RenameColumn {
                table,
                old_column,
                new_column,
            } => {
                let (old, new) = (old_column.as_str(), new_column.as_str());
                // A junction's own column: M2M diffs emit these.
                if let Some(m) = self.m2m_tables.iter_mut().find(|m| m.through == *table) {
                    if m.src_col != new && m.dst_col != new {
                        swap(&mut m.src_col, old, new);
                        swap(&mut m.dst_col, old, new);
                    }
                }
                let Some(t) = self
                    .tables
                    .iter_mut()
                    .find(|t| t.name == *table && t.field(new).is_none() && t.field(old).is_some())
                else {
                    return;
                };
                for f in &mut t.fields {
                    swap(&mut f.column, old, new);
                }
                for c in t.composite_fks.iter_mut().flat_map(|c| c.from.iter_mut()) {
                    swap(c, old, new);
                }
                for t in &mut self.tables {
                    for rel in t.fields.iter_mut().filter_map(|f| f.fk.as_mut()) {
                        if rel.to == *table {
                            swap(&mut rel.on, old, new);
                        }
                    }
                    for c in t.composite_fks.iter_mut().filter(|c| c.to == *table) {
                        for on in &mut c.on {
                            swap(on, old, new);
                        }
                    }
                }
                for i in self.indexes.iter_mut().filter(|i| i.table == *table) {
                    for c in i.columns.iter_mut().chain(i.include.iter_mut()) {
                        swap(c, old, new);
                    }
                }
                for x in self.excludes.iter_mut().filter(|x| x.table == *table) {
                    for (c, _) in &mut x.elements {
                        swap(c, old, new);
                    }
                }
            }
            _ => return,
        }
        self.sort();
    }

    /// Add what branch `theirs` changed since `base`, so a merge node holds
    /// both branches and nothing unmigrated (#2574).
    ///
    /// # Errors
    /// What both branches changed differently, left unmerged.
    pub(crate) fn merge_branch(&mut self, base: &Self, theirs: &Self) -> Result<(), Vec<String>> {
        let mut conflicts = Vec::new();
        for b in &base.tables {
            if theirs.table(&b.name).is_none() {
                match self.table(&b.name) {
                    Some(o) if o != b => conflicts.push(format!(
                        "table `{}`: dropped on one branch, changed on the other",
                        b.name
                    )),
                    _ => self.tables.retain(|t| t.name != b.name),
                }
            }
        }
        for t in &theirs.tables {
            let was = base.table(&t.name);
            if was == Some(t) {
                continue;
            }
            let Some(ours) = self.tables.iter_mut().find(|o| o.name == t.name) else {
                if was.is_some() {
                    conflicts.push(format!(
                        "table `{}`: dropped on one branch, changed on the other",
                        t.name
                    ));
                } else {
                    self.tables.push(t.clone());
                }
                continue;
            };
            let (fields, fks) = was.map_or((&[][..], &[][..]), |w| {
                (&w.fields[..], &w.composite_fks[..])
            });
            let what = |kind: &str| format!("table `{}` {kind}", t.name);
            conflicts.extend(
                merge_keyed(fields, &mut ours.fields, &t.fields, |f| f.column.clone())
                    .into_iter()
                    .map(|k| format!("{} `{k}`", what("column"))),
            );
            conflicts.extend(
                merge_keyed(fks, &mut ours.composite_fks, &t.composite_fks, |c| {
                    c.name.clone()
                })
                .into_iter()
                .map(|k| format!("{} `{k}`", what("composite FK"))),
            );
            let base_model = was.map(|w| &w.model);
            if base_model != Some(&t.model) {
                if base_model != Some(&ours.model) && ours.model != t.model {
                    conflicts.push(what("model"));
                } else {
                    ours.model.clone_from(&t.model);
                }
            }
        }
        let mut keyed = |kind: &str, found: Vec<String>| {
            conflicts.extend(found.into_iter().map(|k| format!("{kind} `{k}`")));
        };
        keyed(
            "m2m table",
            merge_keyed(
                &base.m2m_tables,
                &mut self.m2m_tables,
                &theirs.m2m_tables,
                |m| m.through.clone(),
            ),
        );
        keyed(
            "index",
            merge_keyed(&base.indexes, &mut self.indexes, &theirs.indexes, |i| {
                i.name.clone()
            }),
        );
        keyed(
            "check",
            merge_keyed(&base.checks, &mut self.checks, &theirs.checks, |c| {
                c.name.clone()
            }),
        );
        keyed(
            "exclusion constraint",
            merge_keyed(&base.excludes, &mut self.excludes, &theirs.excludes, |x| {
                x.name.clone()
            }),
        );
        self.sort();
        if conflicts.is_empty() {
            Ok(())
        } else {
            Err(conflicts)
        }
    }

    /// The order `from_registry` writes, so a rebuilt snapshot diffs clean.
    fn sort(&mut self) {
        self.tables.sort_by(|a, b| a.name.cmp(&b.name));
        for t in &mut self.tables {
            t.fields.sort_by(|a, b| a.column.cmp(&b.column));
        }
        self.m2m_tables.sort_by(|a, b| a.through.cmp(&b.through));
        self.indexes.sort_by(|a, b| a.name.cmp(&b.name));
        self.checks.sort_by(|a, b| a.name.cmp(&b.name));
        self.excludes.sort_by(|a, b| a.name.cmp(&b.name));
    }
}

/// Three-way merge by `key`: each entry `theirs` added, changed or dropped
/// since `base` lands in `ours`. Returns the keys `ours` also changed
/// differently, which stay as `ours` has them.
fn merge_keyed<T: Clone + PartialEq>(
    base: &[T],
    ours: &mut Vec<T>,
    theirs: &[T],
    key: impl Fn(&T) -> String,
) -> Vec<String> {
    let find = |xs: &[T], k: &str| xs.iter().find(|x| key(x) == k).cloned();
    let mut keys: Vec<String> = base.iter().chain(theirs).map(&key).collect();
    keys.sort();
    keys.dedup();
    let mut conflicts = Vec::new();
    for k in keys {
        let (b, t, o) = (find(base, &k), find(theirs, &k), find(ours, &k));
        if t == b {
            continue;
        }
        if o != b && o != t {
            conflicts.push(k);
            continue;
        }
        match (t, ours.iter_mut().find(|x| key(x) == k)) {
            (Some(t), Some(o)) => *o = t,
            (Some(t), None) => ours.push(t),
            (None, _) => ours.retain(|x| key(x) != k),
        }
    }
    conflicts
}

impl TableSnapshot {
    /// Build a snapshot row from a [`ModelSchema`]. Public so an
    /// outside caller can assemble its own snapshot without the
    /// global inventory.
    #[must_use]
    pub fn from_schema(s: &ModelSchema) -> Self {
        let mut fields: Vec<FieldSnapshot> =
            s.scalar_fields().map(FieldSnapshot::from_schema).collect();
        fields.sort_by(|a, b| a.column.cmp(&b.column));
        // Keep declaration order, so a reorder in the source does not
        // show up as a snapshot diff.
        let composite_fks: Vec<CompositeFkSnapshot> = s
            .composite_relations
            .iter()
            .map(|rel| CompositeFkSnapshot {
                name: rel.name.to_owned(),
                to: rel.to.to_owned(),
                from: rel.from.iter().map(|c| (*c).to_owned()).collect(),
                on: rel.on.iter().map(|c| (*c).to_owned()).collect(),
            })
            .collect();
        Self {
            name: s.table.to_owned(),
            model: s.name.to_owned(),
            fields,
            composite_fks,
            db_table_comment: s.db_table_comment.map(str::to_owned),
            schema: s.table_schema.map(str::to_owned),
        }
    }

    /// Look up a field by SQL column name.
    #[must_use]
    pub fn field(&self, column: &str) -> Option<&FieldSnapshot> {
        self.fields.iter().find(|f| f.column == column)
    }

    /// Look up a composite FK by constraint name.
    #[must_use]
    pub fn composite_fk(&self, name: &str) -> Option<&CompositeFkSnapshot> {
        self.composite_fks.iter().find(|c| c.name == name)
    }
}

impl FieldSnapshot {
    fn from_schema(f: &crate::core::FieldSchema) -> Self {
        let on_delete = f.fk_on_delete.map(|a| a.as_sql().to_owned());
        let fk = f.relation.and_then(|r| match r {
            Relation::Fk { to, on } => Some(RelationSnapshot {
                kind: "fk".into(),
                to: to.to_owned(),
                on: on.to_owned(),
                on_delete: on_delete.clone(),
            }),
            Relation::O2O { to, on } => Some(RelationSnapshot {
                kind: "o2o".into(),
                to: to.to_owned(),
                on: on.to_owned(),
                on_delete: on_delete.clone(),
            }),
        });
        Self {
            name: f.name.to_owned(),
            column: f.column.to_owned(),
            ty: column_type_name(f).into_owned(),
            nullable: f.nullable,
            primary_key: f.primary_key,
            max_length: f.max_length,
            min: f.min,
            max: f.max,
            default: f.default.map(str::to_owned),
            auto: f.auto,
            unique: f.unique,
            case_insensitive: f.case_insensitive,
            case_sensitive: false,
            generated_as: f.generated_as.map(str::to_owned),
            db_comment: f.db_comment.map(str::to_owned),
            fk,
        }
    }
}

/// The inverse of [`field_type_name`]; `None` for unknown names.
pub(crate) fn field_type_from_name(name: &str) -> Option<FieldType> {
    use crate::core::{ArrayElem, RangeElem};
    // `vector(3)`, `geometry(4326)`; the bare names are size 0.
    let sized = |prefix: &str| -> Option<u32> {
        let rest = name.strip_prefix(prefix)?;
        if rest.is_empty() {
            return Some(0);
        }
        rest.strip_prefix('(')?.strip_suffix(')')?.parse().ok()
    };
    if let Some(dims) = sized("vector") {
        return Some(FieldType::Vector(dims));
    }
    if let Some(srid) = sized("geometry") {
        return Some(FieldType::Geometry(srid));
    }
    if decimal_spec_from_name(name).is_some() {
        return Some(FieldType::Decimal);
    }
    Some(match name {
        "i16" => FieldType::I16,
        "i32" => FieldType::I32,
        "i64" => FieldType::I64,
        "f32" => FieldType::F32,
        "f64" => FieldType::F64,
        "bool" => FieldType::Bool,
        "string" => FieldType::String,
        "datetime" => FieldType::DateTime,
        "date" => FieldType::Date,
        "time" => FieldType::Time,
        "uuid" => FieldType::Uuid,
        "json" => FieldType::Json,
        "decimal" => FieldType::Decimal,
        "binary" => FieldType::Binary,
        "array_text" => FieldType::Array(ArrayElem::Text),
        "array_int" => FieldType::Array(ArrayElem::Int),
        "array_bigint" => FieldType::Array(ArrayElem::BigInt),
        "range_int" => FieldType::Range(RangeElem::Int),
        "range_bigint" => FieldType::Range(RangeElem::BigInt),
        "range_numeric" => FieldType::Range(RangeElem::Numeric),
        "range_date" => FieldType::Range(RangeElem::Date),
        "range_datetime" => FieldType::Range(RangeElem::DateTime),
        "hstore" => FieldType::HStore,
        _ => return None,
    })
}

/// The size in a `decimal(10,2)` type name; `None` for a bare `decimal`.
pub(crate) fn decimal_spec_from_name(name: &str) -> Option<crate::core::DecimalSpec> {
    let (p, s) = name
        .strip_prefix("decimal(")?
        .strip_suffix(')')?
        .split_once(',')?;
    let (p, s) = (p.trim().parse().ok()?, s.trim().parse().ok()?);
    let valid = (1..=crate::core::DecimalSpec::MAX_DIGITS).contains(&p) && s <= p;
    valid.then(|| crate::core::DecimalSpec::new(p, s))
}

/// [`field_type_name`] plus a decimal's size, so changing it is a diff.
pub(crate) fn column_type_name(f: &crate::core::FieldSchema) -> std::borrow::Cow<'static, str> {
    match (f.ty, f.decimal) {
        (FieldType::Decimal, Some(spec)) => {
            format!("decimal({},{})", spec.max_digits(), spec.decimal_places()).into()
        }
        (ty, _) => field_type_name(ty),
    }
}

/// A snapshot type name of an integer column.
pub(crate) fn is_integer_ty(name: &str) -> bool {
    matches!(
        field_type_from_name(name),
        Some(FieldType::I16 | FieldType::I32 | FieldType::I64)
    )
}

pub(crate) fn field_type_name(ty: FieldType) -> std::borrow::Cow<'static, str> {
    // Like `FieldType::as_str`, but with names that are stable in
    // snapshot JSON. The size is in the name, so changing it is a diff.
    match ty {
        FieldType::Vector(0) => return "vector".into(),
        FieldType::Vector(dims) => return format!("vector({dims})").into(),
        FieldType::Geometry(0) => return "geometry".into(),
        FieldType::Geometry(srid) => return format!("geometry({srid})").into(),
        _ => {}
    }
    std::borrow::Cow::Borrowed(match ty {
        FieldType::I16 => "i16",
        FieldType::I32 => "i32",
        FieldType::I64 => "i64",
        FieldType::F32 => "f32",
        FieldType::F64 => "f64",
        FieldType::Bool => "bool",
        FieldType::String => "string",
        FieldType::DateTime => "datetime",
        FieldType::Date => "date",
        FieldType::Time => "time",
        FieldType::Uuid => "uuid",
        FieldType::Json => "json",
        FieldType::Decimal => "decimal",
        FieldType::Binary => "binary",
        FieldType::Array(crate::core::ArrayElem::Text) => "array_text",
        FieldType::Array(crate::core::ArrayElem::Int) => "array_int",
        FieldType::Array(crate::core::ArrayElem::BigInt) => "array_bigint",
        FieldType::Range(crate::core::RangeElem::Int) => "range_int",
        FieldType::Range(crate::core::RangeElem::BigInt) => "range_bigint",
        FieldType::Range(crate::core::RangeElem::Numeric) => "range_numeric",
        FieldType::Range(crate::core::RangeElem::Date) => "range_date",
        FieldType::Range(crate::core::RangeElem::DateTime) => "range_datetime",
        FieldType::HStore => "hstore",
        FieldType::Vector(_) | FieldType::Geometry(_) => unreachable!("named above"),
    })
}

/// Sort by name and keep one entry per name: the smallest definition,
/// not the first in `inventory` order, which a rebuild can change. The
/// diff compares whole definitions, so a flipping winner meant a Drop +
/// Create every run, and for a junction table, lost rows.
fn dedup_by_name<T: PartialOrd + std::fmt::Debug>(
    mut out: Vec<T>,
    kind: &str,
    name: impl Fn(&T) -> &str,
) -> Vec<T> {
    out.sort_by(|a, b| {
        name(a)
            .cmp(name(b))
            .then_with(|| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
    });
    out.dedup_by(|later, kept| {
        if name(later) != name(kept) {
            return false;
        }
        if *later != *kept {
            tracing::warn!(
                target: "rustango::migrate",
                name = %name(kept),
                kept = ?kept,
                ignored = ?later,
                "two models declare {kind} `{}` differently; using the first in sort order",
                name(kept),
            );
        }
        true
    });
    out
}

/// Collect all CHECK constraint descriptors, deduplicating by name.
fn collect_checks<'a>(schemas: impl Iterator<Item = &'a ModelSchema>) -> Vec<CheckSnapshot> {
    dedup_by_name(gather_checks(schemas), "CHECK", |c| &c.name)
}

fn gather_checks<'a>(schemas: impl Iterator<Item = &'a ModelSchema>) -> Vec<CheckSnapshot> {
    let mut out: Vec<CheckSnapshot> = Vec::new();
    for schema in schemas {
        for c in schema.check_constraints {
            out.push(CheckSnapshot {
                name: c.name.to_owned(),
                table: schema.table.to_owned(),
                expr: c.expr.to_owned(),
            });
        }
    }
    out
}

/// Collect all PG `EXCLUDE` constraints, deduplicated by name.
/// Mirrors [`collect_checks`].
fn collect_excludes<'a>(schemas: impl Iterator<Item = &'a ModelSchema>) -> Vec<ExclusionSnapshot> {
    dedup_by_name(gather_excludes(schemas), "EXCLUDE", |x| &x.name)
}

fn gather_excludes<'a>(schemas: impl Iterator<Item = &'a ModelSchema>) -> Vec<ExclusionSnapshot> {
    let mut out: Vec<ExclusionSnapshot> = Vec::new();
    for schema in schemas {
        for x in schema.exclusion_constraints {
            out.push(ExclusionSnapshot {
                name: x.name.to_owned(),
                table: schema.table.to_owned(),
                using: x.using.to_owned(),
                elements: x
                    .elements
                    .iter()
                    .map(|(c, o)| ((*c).to_owned(), (*o).to_owned()))
                    .collect(),
                where_clause: x.where_clause.map(str::to_owned),
            });
        }
    }
    out
}

/// Collect all `CREATE INDEX` declarations, deduplicated by name and
/// sorted so the output is stable.
fn collect_indexes<'a>(schemas: impl Iterator<Item = &'a ModelSchema>) -> Vec<IndexSnapshot> {
    dedup_by_name(gather_indexes(schemas), "index", |i| &i.name)
}

fn gather_indexes<'a>(schemas: impl Iterator<Item = &'a ModelSchema>) -> Vec<IndexSnapshot> {
    let mut out: Vec<IndexSnapshot> = Vec::new();
    for schema in schemas {
        for idx in schema.indexes {
            out.push(IndexSnapshot {
                name: idx.name.to_owned(),
                table: schema.table.to_owned(),
                columns: idx.columns.iter().map(|&c| c.to_owned()).collect(),
                unique: idx.unique,
                method: idx.method.as_str().to_owned(),
                where_clause: idx.where_clause.map(str::to_owned),
                include: idx.include.iter().map(|&c| c.to_owned()).collect(),
            });
        }
    }
    out
}

/// Collect all M2M junction tables, deduplicated by `through` name
/// and sorted so the output is stable.
///
/// Relations with `auto_create = false` are skipped: the project owns
/// those junction tables through its own `#[derive(Model)]`, and a
/// second `CREATE TABLE` would clash on apply. The `<name>_m2m()`
/// accessor still works, because it uses the table name rather than
/// the snapshot.
fn collect_m2m_tables<'a>(schemas: impl Iterator<Item = &'a ModelSchema>) -> Vec<M2MTableSnapshot> {
    let out: Vec<M2MTableSnapshot> = schemas.flat_map(m2m_snapshots).collect();
    if let Some(e) = junction_conflict(&out) {
        panic!("{e}");
    }
    dedup_by_name(out, "M2M junction", |m| &m.through)
}

fn m2m_snapshots(schema: &ModelSchema) -> impl Iterator<Item = M2MTableSnapshot> + '_ {
    schema.m2m.iter().filter(|r| r.auto_create).map(|rel| {
        M2MTableSnapshot {
            through: rel.through.to_owned(),
            src_table: schema.table.to_owned(),
            src_col: rel.src_col.to_owned(),
            dst_table: rel.to.to_owned(),
            dst_col: rel.dst_col.to_owned(),
        }
        .canonical()
    })
}

/// One table holds one pair of FKs, so declarations may differ only by
/// which side is the source. Picking one by sort order lost rows (#2000).
fn junction_conflict(out: &[M2MTableSnapshot]) -> Option<String> {
    out.iter().enumerate().find_map(|(i, a)| {
        out[..i]
            .iter()
            .find(|b| b.through == a.through && *b != a)
            .map(|b| {
                format!(
                    "M2M junction `{}` is declared with two shapes: {b:?} and {a:?}; \
                     give each relation its own `through` table",
                    a.through
                )
            })
    })
}

/// A `fk` / `o2o` naming a model instead of its table, or no column of a
/// registered table, fails only at `migrate` or write time; refuse it here.
/// A table no model registers (raw SQL, feature-gated model) only warns.
pub(crate) fn check_relation_targets() -> Result<(), super::MigrateError> {
    let all: Vec<&'static ModelSchema> = inventory::iter::<ModelEntry>
        .into_iter()
        .map(|e| e.schema)
        .collect();
    let found = relation_targets(&all);
    for w in &found.unregistered {
        tracing::warn!(target: "rustango::migrate", "{w}");
    }
    if found.errors.is_empty() {
        return Ok(());
    }
    Err(super::MigrateError::Validation(format!(
        "relation targets not found:\n  - {}",
        found.errors.join("\n  - ")
    )))
}

/// What [`relation_targets`] found: hard errors, and targets on tables no
/// registered model owns, which may exist outside the registry.
#[derive(Debug, Default)]
pub(crate) struct RelationTargets {
    pub(crate) errors: Vec<String>,
    pub(crate) unregistered: Vec<String>,
}

/// Check each table-owning model's `fk` / `o2o` `to` / `on` against `all`.
pub(crate) fn relation_targets(all: &[&'static ModelSchema]) -> RelationTargets {
    let mut out = RelationTargets::default();
    for model in all.iter().filter(|m| m.owns_table()) {
        for f in model.fields {
            let (kind, to, on) = match f.relation {
                Some(Relation::Fk { to, on }) => ("fk", to, on),
                Some(Relation::O2O { to, on }) => ("o2o", to, on),
                None => continue,
            };
            let at = format!("`{}.{}` ({kind} = \"{to}\")", model.name, f.name);
            match all.iter().find(|m| m.table == to) {
                Some(target) if target.field_by_column(on).is_none() => out
                    .errors
                    .push(format!("{at}: table `{to}` has no column `{on}`")),
                Some(_) => {}
                None => match all.iter().find(|m| m.name.eq_ignore_ascii_case(to)) {
                    Some(m) => out.errors.push(format!(
                        "{at}: `{to}` is a model; use its table `{}`, or `ForeignKey<{}>`",
                        m.table, m.name
                    )),
                    None => out.unregistered.push(format!(
                        "{at}: no registered model has table `{to}`; \
                         `migrate` fails unless the table exists"
                    )),
                },
            }
        }
    }
    out
}

/// `makemigrations` refuses a table with two owners as an error; the
/// snapshot builders can only panic.
pub(crate) fn check_table_owners() -> Result<(), super::MigrateError> {
    let all: Vec<&'static ModelSchema> = inventory::iter::<ModelEntry>
        .into_iter()
        .map(|e| e.schema)
        .collect();
    let errors = table_owners(&all);
    if errors.is_empty() {
        return Ok(());
    }
    Err(super::MigrateError::Validation(format!(
        "tables with two owners:\n  - {}",
        errors.join("\n  - ")
    )))
}

/// Why a table in `all` has more than one owner: two shapes of one
/// auto-created junction, a junction on a table a model owns, a `through`
/// naming a model instead of its table, or a through model whose scope or
/// keys do not fit its relation. Empty when each table has one owner.
pub(crate) fn table_owners(all: &[&'static ModelSchema]) -> Vec<String> {
    let owners: Vec<&ModelSchema> = all.iter().copied().filter(|m| m.owns_table()).collect();
    let junctions: Vec<M2MTableSnapshot> = owners.iter().flat_map(|m| m2m_snapshots(m)).collect();
    let mut out: Vec<String> = junction_conflict(&junctions).into_iter().collect();
    for source in &owners {
        for rel in source.m2m {
            let at = format!("`{}.{}`", source.name, rel.name);
            let Some(through) = owners.iter().find(|m| m.table == rel.through) else {
                // Table names are lower case; a capital means a model name.
                let named = rel.through.bytes().any(|b| b.is_ascii_uppercase());
                let model = all.iter().find(|m| named && m.name == rel.through);
                if let Some(m) = model {
                    out.push(format!(
                        "{at}: `through = \"{}\"` names a model; write `through = {}`",
                        rel.through, m.name
                    ));
                }
                continue;
            };
            if rel.auto_create {
                out.push(format!(
                    "`{}` is the table of `{}` and the auto-created junction of {at}; \
                     write `through = {}`",
                    rel.through, through.name, through.name
                ));
                continue;
            }
            if through.scope != source.scope {
                out.push(format!(
                    "{at}: through model `{}` is {:?}-scoped but `{}` is {:?}-scoped",
                    through.name, through.scope, source.name, source.scope
                ));
            }
            let target_pk = all
                .iter()
                .find(|m| m.table == rel.to)
                .and_then(|m| m.pk_column());
            let dst_on = through
                .field_by_column(rel.dst_col)
                .and_then(|f| match f.relation {
                    Some(Relation::Fk { to, on }) if to == rel.to => Some(on),
                    _ => None,
                });
            if let (Some(pk), Some(on)) = (target_pk, dst_on) {
                if on != pk {
                    out.push(format!(
                        "{at}: `{}.{}` must reference `{}.{pk}`, the key the manager stores",
                        through.name, rel.dst_col, rel.to
                    ));
                }
            }
        }
    }
    out
}

/// The models [`SchemaSnapshot::from_registry`] holds.
fn registry_owners() -> Vec<&'static ModelSchema> {
    one_owner_per_table(
        inventory::iter::<ModelEntry>
            .into_iter()
            .filter(|e| e.schema.owns_table()),
    )
    .into_iter()
    .map(|e| e.schema)
    .collect()
}

/// [`check_object_names`] per scope, as [`SchemaSnapshot::from_registry_for_scope`]
/// builds them: a registry and a tenant table never share that snapshot.
pub(crate) fn check_registry_object_names() -> Result<(), super::MigrateError> {
    let models = registry_owners();
    let scopes: std::collections::HashSet<crate::core::ModelScope> =
        models.iter().map(|m| m.scope).collect();
    for scope in scopes {
        let of: Vec<&ModelSchema> = models
            .iter()
            .copied()
            .filter(|m| m.scope == scope)
            .collect();
        check_object_names(&of)?;
    }
    Ok(())
}

/// [`check_object_names`] over every scope at once, as
/// [`SchemaSnapshot::from_registry`] and `from_registry_for_app` build them.
pub(crate) fn check_unscoped_object_names() -> Result<(), super::MigrateError> {
    check_object_names(&registry_owners())
}

/// Two models declaring one index, CHECK or EXCLUDE name with different
/// definitions: a snapshot keeps one, so this refuses it. Identical copies collapse.
pub(crate) fn check_object_names(models: &[&ModelSchema]) -> Result<(), super::MigrateError> {
    let mut models = models.to_vec();
    models.sort_by_key(|m| (m.table, m.name));
    let exact = |n: &str| n.to_owned();
    first_clash(
        "index",
        &models,
        |m| gather_indexes(std::iter::once(m)),
        |i| exact(&i.name),
    )?;
    // MySQL compares CHECK names without case, schema-wide.
    first_clash(
        "CHECK",
        &models,
        |m| gather_checks(std::iter::once(m)),
        |c| c.name.to_lowercase(),
    )?;
    first_clash(
        "EXCLUDE",
        &models,
        |m| gather_excludes(std::iter::once(m)),
        |x| exact(&x.name),
    )
}

/// `key` is the name as the database compares it.
fn first_clash<T: PartialEq>(
    kind: &'static str,
    models: &[&ModelSchema],
    gather: impl Fn(&ModelSchema) -> Vec<T>,
    key: impl Fn(&T) -> String,
) -> Result<(), super::MigrateError> {
    let label = |m: &ModelSchema| format!("{} ({})", m.name, m.table);
    let mut seen: Vec<(T, &ModelSchema)> = Vec::new();
    for m in models {
        for obj in gather(m) {
            match seen.iter().find(|(o, _)| key(o) == key(&obj)) {
                Some((o, _)) if *o == obj => {}
                Some((_, first)) => {
                    return Err(super::MigrateError::NameClash {
                        kind,
                        name: key(&obj),
                        first: label(first),
                        second: label(m),
                    });
                }
                None => seen.push((obj, m)),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod composite_fk_snapshot_tests {
    use super::*;
    use crate::core::{CompositeFkRelation, FieldSchema, FieldType};

    fn schema_with_composite_fk() -> &'static ModelSchema {
        static FIELDS: [FieldSchema; 1] = [FieldSchema {
            name: "id",
            column: "id",
            ty: FieldType::I64,
            nullable: false,
            primary_key: true,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: false,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }];
        static COMPS: [CompositeFkRelation; 1] = [CompositeFkRelation {
            name: "target",
            to: "other_table",
            from: &["a", "b"],
            on: &["x", "y"],
        }];
        static MS: ModelSchema = ModelSchema {
            name: "Demo",
            table: "demo",
            table_schema: None,
            fields: &FIELDS,
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            audit_track: None,
            permissions: false,
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            m2m: &[],
            composite_relations: &COMPS,
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        };
        &MS
    }

    #[test]
    fn from_schema_captures_composite_fks_in_declaration_order() {
        let snap = TableSnapshot::from_schema(schema_with_composite_fk());
        assert_eq!(snap.composite_fks.len(), 1);
        let c = &snap.composite_fks[0];
        assert_eq!(c.name, "target");
        assert_eq!(c.to, "other_table");
        assert_eq!(c.from, vec!["a", "b"]);
        assert_eq!(c.on, vec!["x", "y"]);
    }

    /// `#[rustango(managed = false)]` must keep a model out of
    /// `makemigrations`. Driven through `from_models` so nothing has
    /// to be registered in `inventory`, which would leak into every
    /// other test.
    #[test]
    fn unmanaged_models_are_skipped_by_snapshot_from_models() {
        static FIELDS: [FieldSchema; 1] = [FieldSchema {
            name: "id",
            column: "id",
            ty: FieldType::I64,
            nullable: false,
            primary_key: true,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: false,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }];
        static MANAGED: ModelSchema = ModelSchema {
            name: "Managed",
            table: "managed_table",
            table_schema: None,
            fields: &FIELDS,
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            audit_track: None,
            permissions: false,
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            m2m: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        };
        static UNMANAGED: ModelSchema = ModelSchema {
            name: "Unmanaged",
            table: "unmanaged_table",
            table_schema: None,
            fields: &FIELDS,
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            audit_track: None,
            permissions: false,
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            m2m: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: false,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        };
        let snap = SchemaSnapshot::from_models(&[&MANAGED, &UNMANAGED]);
        let table_names: Vec<&str> = snap.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            table_names,
            vec!["managed_table"],
            "unmanaged table must be skipped from the migration snapshot",
        );
    }

    #[test]
    fn empty_composite_fks_skipped_on_serialize_for_back_compat() {
        // A model with no composite FKs must leave the key out, so
        // older snapshot JSON stays diff-clean.
        static FIELDS: [FieldSchema; 1] = [FieldSchema {
            name: "id",
            column: "id",
            ty: FieldType::I64,
            nullable: false,
            primary_key: true,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: false,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }];
        static MS: ModelSchema = ModelSchema {
            name: "Plain",
            table: "plain",
            table_schema: None,
            fields: &FIELDS,
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            audit_track: None,
            permissions: false,
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            m2m: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        };
        let snap = TableSnapshot::from_schema(&MS);
        let json = serde_json::to_string(&snap).expect("serialize");
        assert!(
            !json.contains("composite_fks"),
            "empty composite_fks should not appear in JSON; got: {json}"
        );
    }

    /// Two models sharing a junction, CHECK, EXCLUDE or index name give
    /// the same snapshot in either `inventory` order.
    #[test]
    fn shared_names_do_not_depend_on_model_order() {
        use crate::core::{CheckConstraint, ExclusionConstraint, IndexSchema, M2MRelation};
        const TAGS: &[M2MRelation] = &[M2MRelation::new(
            "tags",
            "tag",
            "shared_tags",
            "post_id",
            "tag_id",
        )];
        // The same junction declared from the other side.
        const POSTS: &[M2MRelation] = &[M2MRelation::new(
            "posts",
            "post",
            "shared_tags",
            "tag_id",
            "post_id",
        )];
        const CK: &[CheckConstraint] = &[CheckConstraint::new("shared_ck", "id > 0")];
        const EX: &[ExclusionConstraint] = &[ExclusionConstraint::new(
            "shared_ex",
            "gist",
            &[("id", "=")],
        )];
        const IX: &[IndexSchema] = &[IndexSchema::new("shared_ix", &["id"])];
        const fn model(
            name: &'static str,
            table: &'static str,
            m2m: &'static [M2MRelation],
        ) -> ModelSchema {
            let mut s = ModelSchema::new(name, table);
            s.m2m = m2m;
            s.check_constraints = CK;
            s.exclusion_constraints = EX;
            s.indexes = IX;
            s
        }
        static POST: ModelSchema = model("Post", "post", TAGS);
        static TAG: ModelSchema = model("Tag", "tag", POSTS);
        let a = SchemaSnapshot::from_models(&[&POST, &TAG]);
        let b = SchemaSnapshot::from_models(&[&TAG, &POST]);
        assert_eq!(a, b);
        assert_eq!(a.m2m_tables.len(), 1);
        assert_eq!(a.m2m_tables[0].src_table, "post");
        assert_eq!(
            (a.checks.len(), a.excludes.len(), a.indexes.len()),
            (1, 1, 1)
        );
    }

    /// A new model that sorts first and reuses a junction must not take it over.
    #[test]
    #[should_panic(expected = "M2M junction `shared_tags` is declared with two shapes")]
    fn a_second_junction_shape_is_refused() {
        use crate::core::M2MRelation;
        const TAGS: &[M2MRelation] = &[M2MRelation::new(
            "tags",
            "tag",
            "shared_tags",
            "post_id",
            "tag_id",
        )];
        const fn model(name: &'static str, table: &'static str) -> ModelSchema {
            let mut s = ModelSchema::new(name, table);
            s.m2m = TAGS;
            s
        }
        static POST: ModelSchema = model("Post", "post");
        static ARTICLE: ModelSchema = model("Article", "article");
        let _ = SchemaSnapshot::from_models(&[&POST, &ARTICLE]);
    }
}

#[cfg(test)]
mod generated_as_and_db_comment_capture {
    use super::*;
    use crate::core::{FieldSchema, FieldType};

    fn schema_with_generated_and_comment() -> &'static ModelSchema {
        static FIELDS: [FieldSchema; 3] = [
            FieldSchema {
                name: "id",
                column: "id",
                ty: FieldType::I64,
                nullable: false,
                primary_key: true,
                relation: None,
                max_length: None,
                min: None,
                max: None,
                default: None,
                auto: true,
                auto_now: false,
                unique: false,
                generated_as: None,
                help_text: None,
                choices: None,
                db_comment: None,
                verbose_name: None,
                editable: true,
                blank: false,
                case_insensitive: false,
                fk_on_delete: None,
                validators: &[],
                cast: None,
                secret: None,
                decimal: None,
            },
            FieldSchema {
                name: "total",
                column: "total",
                ty: FieldType::F64,
                nullable: false,
                primary_key: false,
                relation: None,
                max_length: None,
                min: None,
                max: None,
                default: None,
                auto: false,
                auto_now: false,
                unique: false,
                generated_as: Some("price * quantity"),
                help_text: None,
                choices: None,
                db_comment: None,
                verbose_name: None,
                editable: true,
                blank: false,
                case_insensitive: false,
                fk_on_delete: None,
                validators: &[],
                cast: None,
                secret: None,
                decimal: None,
            },
            FieldSchema {
                name: "label",
                column: "label",
                ty: FieldType::String,
                nullable: false,
                primary_key: false,
                relation: None,
                max_length: Some(64),
                min: None,
                max: None,
                default: None,
                auto: false,
                auto_now: false,
                unique: false,
                generated_as: None,
                help_text: None,
                choices: None,
                db_comment: Some("Human-readable label."),
                verbose_name: None,
                editable: true,
                blank: false,
                case_insensitive: false,
                fk_on_delete: None,
                validators: &[],
                cast: None,
                secret: None,
                decimal: None,
            },
        ];
        static MS: ModelSchema = ModelSchema {
            name: "Item",
            table: "items",
            table_schema: None,
            fields: &FIELDS,
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            audit_track: None,
            permissions: false,
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            m2m: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        };
        &MS
    }

    #[test]
    fn snapshot_captures_generated_as() {
        let snap = TableSnapshot::from_schema(schema_with_generated_and_comment());
        let total = snap
            .fields
            .iter()
            .find(|f| f.column == "total")
            .expect("total field");
        assert_eq!(total.generated_as.as_deref(), Some("price * quantity"));
    }

    #[test]
    fn snapshot_captures_db_comment() {
        let snap = TableSnapshot::from_schema(schema_with_generated_and_comment());
        let label = snap
            .fields
            .iter()
            .find(|f| f.column == "label")
            .expect("label field");
        assert_eq!(label.db_comment.as_deref(), Some("Human-readable label."));
    }

    #[test]
    fn snapshot_serializes_generated_and_comment_back() {
        let snap = TableSnapshot::from_schema(schema_with_generated_and_comment());
        let json = serde_json::to_string(&snap).expect("serialize");
        // generated_as captured for the `total` column.
        assert!(
            json.contains(r#""generated_as":"price * quantity""#),
            "expected generated_as in JSON: {json}"
        );
        // db_comment captured for the `label` column.
        assert!(
            json.contains(r#""db_comment":"Human-readable label.""#),
            "expected db_comment in JSON: {json}"
        );
        // Round-trips through serde.
        let back: TableSnapshot = serde_json::from_str(&json).expect("deserialize");
        let total = back.fields.iter().find(|f| f.column == "total").unwrap();
        assert_eq!(total.generated_as.as_deref(), Some("price * quantity"));
        let label = back.fields.iter().find(|f| f.column == "label").unwrap();
        assert_eq!(label.db_comment.as_deref(), Some("Human-readable label."));
    }

    #[test]
    fn snapshot_skips_serializing_when_none() {
        let snap = TableSnapshot::from_schema(schema_with_generated_and_comment());
        let json = serde_json::to_string(&snap).expect("serialize");
        // `id` sets neither field, so neither key may appear in its
        // JSON object. Re-parse and check.
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let fields = value.get("fields").unwrap().as_array().unwrap();
        let id_field = fields
            .iter()
            .find(|f| f.get("column").and_then(|c| c.as_str()) == Some("id"))
            .unwrap();
        assert!(
            id_field.get("generated_as").is_none(),
            "id field should not have generated_as key"
        );
        assert!(
            id_field.get("db_comment").is_none(),
            "id field should not have db_comment key"
        );
    }
}

#[cfg(test)]
mod relation_target_tests {
    use super::*;
    use crate::core::{FieldSchema, FieldType};

    const fn rel_field(name: &'static str, rel: Relation) -> FieldSchema {
        let mut f = FieldSchema::new(name, name, FieldType::I64);
        f.relation = Some(rel);
        f
    }

    const AUTHOR: &ModelSchema = &{
        const FIELDS: &[FieldSchema] = &[FieldSchema::new("id", "id", FieldType::I64)];
        let mut s = ModelSchema::new("Author", "author");
        s.fields = FIELDS;
        s
    };

    fn targets_for(rel: Relation) -> RelationTargets {
        let fields: &'static [FieldSchema] = Box::leak(Box::new([rel_field("author_id", rel)]));
        let mut post = ModelSchema::new("Post", "post");
        post.fields = fields;
        let post: &'static ModelSchema = Box::leak(Box::new(post));
        relation_targets(&[AUTHOR, post])
    }

    fn errors_for(rel: Relation) -> Vec<String> {
        targets_for(rel).errors
    }

    /// A model name or a typo'd column fail at makemigrations.
    #[test]
    fn unknown_targets_are_named() {
        let e = errors_for(Relation::fk("Author", "id"));
        assert!(
            e[0].contains("`Author` is a model; use its table `author`"),
            "{e:?}"
        );
        let e = errors_for(Relation::fk("author", "idd"));
        assert!(e[0].contains("no column `idd`"), "{e:?}");
        let ok = targets_for(Relation::fk("author", "id"));
        assert!(ok.errors.is_empty() && ok.unregistered.is_empty());
    }

    /// A table no model registers (raw SQL, feature-gated model) only warns.
    #[test]
    fn unregistered_table_only_warns() {
        let t = targets_for(Relation::o2o("legacy_users", "id"));
        assert!(t.errors.is_empty(), "{:?}", t.errors);
        assert!(
            t.unregistered[0].contains("`Post.author_id`")
                && t.unregistered[0].contains("`legacy_users`"),
            "{:?}",
            t.unregistered
        );
    }

    /// Every relation the crate's own and test models declare resolves.
    #[test]
    fn registry_relations_resolve() {
        let all: Vec<&'static ModelSchema> = inventory::iter::<ModelEntry>
            .into_iter()
            .map(|e| e.schema)
            .collect();
        let t = relation_targets(&all);
        assert_eq!((t.errors, t.unregistered), (Vec::new(), Vec::new()));
    }
}

#[cfg(test)]
mod table_owner_tests {
    use super::*;
    use crate::core::{FieldSchema, FieldType, M2MRelation};

    const fn id() -> FieldSchema {
        let mut f = FieldSchema::new("id", "id", FieldType::I64);
        f.primary_key = true;
        f
    }

    const IDS: &[FieldSchema] = &[id()];

    const TAG: &ModelSchema = &{
        let mut s = ModelSchema::new("OwTag", "ow_tag");
        s.fields = IDS;
        s
    };

    /// `OwPost.tags` through `through`; `auto` as `auto_create`.
    fn post(through: &'static str, auto: bool) -> &'static ModelSchema {
        let mut rel = M2MRelation::new("tags", "ow_tag", through, "post_id", "tag_id");
        rel.auto_create = auto;
        let mut s = ModelSchema::new("OwPost", "ow_post");
        s.fields = IDS;
        s.m2m = Box::leak(Box::new([rel]));
        Box::leak(Box::new(s))
    }

    /// A model on `ow_post_tag`; `edit` changes it.
    fn link(edit: impl FnOnce(&mut ModelSchema)) -> &'static ModelSchema {
        let mut s = ModelSchema::new("OwPostTag", "ow_post_tag");
        s.fields = IDS;
        edit(&mut s);
        Box::leak(Box::new(s))
    }

    /// The F3 state: an auto junction on a table a model owns.
    #[test]
    fn a_junction_on_a_model_table_is_refused() {
        let e = table_owners(&[TAG, post("ow_post_tag", true), link(|_| {})]);
        assert!(
            e.iter()
                .any(|e| e.contains("`ow_post_tag` is the table of `OwPostTag`")
                    && e.contains("write `through = OwPostTag`")),
            "{e:?}"
        );
        // A model that does not own the table only reads it.
        let reader = link(|s| s.managed = false);
        assert!(table_owners(&[TAG, post("ow_post_tag", true), reader]).is_empty());
        // The model owning it is the documented form.
        assert!(table_owners(&[TAG, post("ow_post_tag", false), link(|_| {})]).is_empty());
    }

    /// `through = "OwPostTag"` names the model, not its table.
    #[test]
    fn a_through_naming_a_model_is_refused() {
        let e = table_owners(&[TAG, post("OwPostTag", true), link(|_| {})]);
        assert!(
            e.iter()
                .any(|e| e.contains("names a model; write `through = OwPostTag`")),
            "{e:?}"
        );
    }

    /// A through model lives where its source does, and stores the target's pk.
    #[test]
    fn a_through_model_must_fit_its_relation() {
        let registry = link(|s| s.scope = crate::core::ModelScope::Registry);
        let e = table_owners(&[TAG, post("ow_post_tag", false), registry]);
        assert!(e.iter().any(|e| e.contains("Registry-scoped")), "{e:?}");
        let by_name = link(|s| {
            let mut f = FieldSchema::new("tag_id", "tag_id", FieldType::I64);
            f.relation = Some(Relation::fk("ow_tag", "name"));
            s.fields = Box::leak(Box::new([id(), f]));
        });
        let e = table_owners(&[TAG, post("ow_post_tag", false), by_name]);
        assert!(
            e.iter().any(|e| e.contains("must reference `ow_tag.id`")),
            "{e:?}"
        );
    }
}
