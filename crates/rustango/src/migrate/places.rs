//! Where a managed `schema = "…"` table lives, for both engines: one
//! database run's [`Placement`], a render's [`Place`], and an engine v1
//! migration's [`Placed`] tables. Each is passed explicitly, so no emitter
//! reads names from ambient state.

use std::collections::HashMap;

use super::{MigrateError, SchemaSnapshot};
#[cfg(feature = "tenancy")]
use crate::sql::server::SiblingName;
use crate::sql::{Dialect, Pool, SchemaAliasError, SchemaNames};

/// Where one database run puts aliased tables: the run's names and the
/// connection's own database (Postgres: schema).
#[derive(Debug, Clone)]
pub(crate) struct Placement {
    names: SchemaNames,
    own: Own,
}

#[derive(Debug, Clone)]
enum Own {
    /// The tenant the names were resolved for: its database, or its schema
    /// in schema mode. Never stored twice.
    Tenant,
    /// Read from the connection: no tenant, or a Postgres database-mode
    /// tenant, whose tables are in a schema of its database.
    Read(String),
}

impl Placement {
    /// The one constructor, from the pool the run uses: names from its
    /// tenant tag, so the run and its queries agree; the own name read once
    /// when the tag does not give it.
    ///
    /// # Errors
    /// A connection on no database; driver errors.
    pub(crate) async fn for_run(pool: &Pool) -> Result<Self, MigrateError> {
        let mut names = crate::sql::schema_alias::for_pool(pool);
        // No rule: a tenant's placed table would be one literal schema for all.
        if !crate::sql::schema_alias::schema_aliases_configured()
            && matches!(pool.role(), Some(crate::sql::PoolRole::Tenant(_)))
        {
            names = SchemaNames::refused(crate::sql::schema_alias::Refusal::NeedsRule);
        }
        if names.is_mapped() && tenant_is_own(pool) {
            return Ok(Self {
                names,
                own: Own::Tenant,
            });
        }
        let d = pool.dialect();
        let own = match d.own_schema_sql() {
            Some(sql) => {
                let rows: Vec<(Option<String>,)> =
                    crate::sql::raw_query_pool(sql, Vec::new(), pool).await?;
                rows.into_iter().next().and_then(|(n,)| n).ok_or_else(|| {
                    MigrateError::Validation("the connection is on no database".into())
                })?
            }
            // SQLite: one database per connection, `main`.
            None => "main".to_owned(),
        };
        Ok(Self {
            names,
            own: Own::Read(own),
        })
    }

    /// The run's names; siblings are made from them.
    #[cfg(feature = "tenancy")]
    pub(crate) fn names(&self) -> &SchemaNames {
        &self.names
    }

    /// The connection's own database (Postgres: schema).
    pub(crate) fn own(&self) -> &str {
        match &self.own {
            Own::Tenant => self.names.tenant().unwrap_or_default(),
            Own::Read(n) => n,
        }
    }

    /// Whether the own name is the tenant's name the rule matched, which
    /// its siblings share a namespace with.
    #[cfg(feature = "tenancy")]
    pub(crate) fn own_is_tenant(&self) -> bool {
        matches!(self.own, Own::Tenant)
    }

    /// Where a table at `logical` lives: `None` for the own database
    /// (Postgres: schema), also when the rule maps the name onto it.
    ///
    /// # Errors
    /// As [`SchemaNames::physical`].
    pub(crate) fn physical(
        &self,
        logical: Option<&str>,
    ) -> Result<Option<String>, crate::sql::SchemaAliasError> {
        let Some(logical) = logical else {
            return Ok(None);
        };
        let p = self.names.physical(logical)?;
        Ok((p != self.own()).then(|| p.to_owned()))
    }

    /// Hand-made names for a pure render: `own` read from no connection.
    #[cfg(test)]
    pub(crate) fn for_test(names: SchemaNames, own: &str) -> Self {
        Self {
            names,
            own: Own::Read(own.to_owned()),
        }
    }
}

/// Whether `pool`'s tenant name is where its tables live: a MySQL
/// database or a Postgres schema. A Postgres database tenant's tables are
/// in a schema of that database.
fn tenant_is_own(pool: &Pool) -> bool {
    use crate::sql::TenantPlace;
    match pool.role() {
        #[cfg(feature = "postgres")]
        Some(crate::sql::PoolRole::Tenant(TenantPlace::Schema(_))) => true,
        Some(crate::sql::PoolRole::Tenant(TenantPlace::Database(_))) => {
            pool.dialect().kind() == crate::sql::DialectKind::Mysql
        }
        _ => false,
    }
}

/// What the offline render writes for the own database, which only a
/// connection names.
const OWN: &str = "<own>";

/// Where a render puts placed tables (`schema = "…"`).
#[derive(Debug, Clone, Copy)]
pub(crate) enum Place<'a> {
    /// The logical names as files write them: `sql <id>`, `sqlmigrate`.
    Logical,
    /// One database run's physical names.
    Run(&'a Placement),
}

impl Place<'_> {
    /// The physical schema of a table at `logical`; `None` is the own one.
    ///
    /// # Errors
    /// A name the rule refuses for this database.
    pub(crate) fn schema(&self, logical: Option<&str>) -> Result<Option<String>, SchemaAliasError> {
        match self {
            Self::Logical => Ok(logical.map(str::to_owned)),
            Self::Run(p) => p.physical(logical),
        }
    }

    /// The own database's name, for a statement that must spell it.
    pub(crate) fn own(&self) -> &str {
        match self {
            Self::Logical => OWN,
            Self::Run(p) => p.own(),
        }
    }

    /// `-- places: …` for a plan's header: each logical name in `logical`
    /// with its physical one; `None` with none.
    pub(crate) fn describe<'n>(
        &self,
        logical: impl IntoIterator<Item = &'n str>,
    ) -> Option<String> {
        let mut names: Vec<&str> = logical.into_iter().collect();
        names.sort_unstable();
        names.dedup();
        if names.is_empty() {
            return None;
        }
        let pairs: Vec<String> = match self {
            Self::Logical => return Some("-- places: logical".to_owned()),
            Self::Run(_) => names
                .iter()
                .map(|l| match self.schema(Some(l)) {
                    Ok(Some(p)) => format!("{l} = {p}"),
                    Ok(None) => format!("{l} = {}", self.own()),
                    Err(e) => format!("{l} refused ({e})"),
                })
                .collect(),
        };
        Some(format!("-- places: {}", pairs.join(", ")))
    }
}

/// One engine v1 migration's placed tables, resolved once through a
/// [`Place`]: v1 emitters and catalog reads take it as an argument.
#[derive(Debug)]
pub(crate) struct Placed {
    /// Each placed table outside the own database (Postgres: schema).
    tables: HashMap<String, String>,
    own: String,
    header: String,
}

impl Placed {
    /// The tables `snaps` place, where `place` puts them; `None` when none
    /// is placed, so v1 DDL stays as it was.
    ///
    /// # Errors
    /// A name the rule refuses here, or any placed table on SQLite.
    pub(crate) fn new(
        place: Place<'_>,
        snaps: &[&SchemaSnapshot],
        dialect: &dyn Dialect,
    ) -> Result<Option<Self>, SchemaAliasError> {
        let logical = logical_tables(snaps);
        let Some(first) = logical.values().min() else {
            return Ok(None);
        };
        if dialect.kind() == crate::sql::DialectKind::Sqlite {
            return Err(SchemaAliasError::Unsupported {
                logical: (*first).to_owned(),
                reason: crate::sql::schema_alias::SQLITE_UNSUPPORTED,
            });
        }
        let mut tables = HashMap::new();
        for (table, schema) in &logical {
            if let Some(physical) = place.schema(Some(schema))? {
                tables.insert((*table).to_owned(), physical);
            }
        }
        Ok(Some(Self {
            tables,
            own: place.own().to_owned(),
            header: place
                .describe(logical.values().copied())
                .unwrap_or_default(),
        }))
    }

    /// As [`Self::new`] for a run, which refuses placed tables where no
    /// rule names them per tenant: they would land in one literal schema.
    ///
    /// # Errors
    /// As [`Self::new`]; [`MigrateError::Validation`] when a rule is needed.
    pub(crate) fn for_run(
        placement: &Placement,
        snaps: &[&SchemaSnapshot],
        dialect: &dyn Dialect,
    ) -> Result<Option<Self>, MigrateError> {
        #[cfg(feature = "tenancy")]
        if let (Some(rule), Some(snap)) =
            (crate::sql::schema_alias::schema_alias_rule(), snaps.last())
        {
            if let Some(msg) = shared_refusal(&rule, snap) {
                return Err(MigrateError::Validation(msg));
            }
        }
        if dialect.kind() != crate::sql::DialectKind::Sqlite && placement.names.needs_rule() {
            if let Some(msg) = rule_refusal(logical_tables(snaps)) {
                return Err(MigrateError::Validation(msg));
            }
        }
        Ok(Self::new(Place::Run(placement), snaps, dialect)?)
    }

    /// The physical schema of `table`; `None` for the own one.
    pub(crate) fn schema_of(&self, table: &str) -> Option<&str> {
        self.tables.get(table).map(String::as_str)
    }

    /// The own database, which a MySQL FK from a placed table spells.
    pub(crate) fn own(&self) -> &str {
        &self.own
    }
    /// The siblings this migration writes in, never the own database.
    #[cfg_attr(not(feature = "mysql"), allow(dead_code))]
    pub(crate) fn siblings(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self.tables.values().map(String::as_str).collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// `-- places: …`, the first line of a preview.
    pub(crate) fn header(&self) -> &str {
        &self.header
    }
}

/// What both engines refuse on a shared name: a managed model there (every
/// tenant would create and write it) or an FK into a table there.
#[cfg(feature = "tenancy")]
pub(crate) fn shared_refusal(
    rule: &crate::sql::schema_alias::SchemaAliasRule,
    snap: &SchemaSnapshot,
) -> Option<String> {
    let schema_of = |table: &str| -> Option<String> {
        match snap.tables.iter().find(|t| t.name == table) {
            Some(t) => t.schema.clone(),
            None => crate::core::ModelEntry::for_table(table)
                .and_then(|e| e.schema.table_schema)
                .map(str::to_owned),
        }
    };
    let fks = snap
        .tables
        .iter()
        .flat_map(|t| {
            let one = t
                .fields
                .iter()
                .filter_map(|f| f.fk.as_ref().map(|fk| &fk.to));
            let many = t.composite_fks.iter().map(|c| &c.to);
            one.chain(many)
                .map(move |to| (t.name.as_str(), to.as_str()))
        })
        .chain(snap.m2m_tables.iter().flat_map(|m| {
            [m.src_table.as_str(), m.dst_table.as_str()].map(|to| (m.through.as_str(), to))
        }));
    for (from, to) in fks {
        if let Some(s) = schema_of(to).filter(|s| rule.is_shared(s)) {
            return Some(format!(
                "`{from}` has an FK into `{to}`, which is on the shared name `{s}`: every \
                 tenant reads those rows, so keep the column plain"
            ));
        }
    }
    snap.tables.iter().find_map(|t| {
        let s = t.schema.as_deref().filter(|s| rule.is_shared(s))?;
        Some(format!(
            "`{}` is a managed tenant model on the shared name `{s}`: every tenant would \
             create it there; mark it `managed = false`",
            t.name
        ))
    })
}

/// Whether any table of `snaps` is placed.
pub(crate) fn any_placed(snaps: &[&SchemaSnapshot]) -> bool {
    snaps
        .iter()
        .any(|s| s.tables.iter().any(|t| t.schema.is_some()))
}

/// The logical schema of every placed table in `snaps`, later snapshots first.
fn logical_tables<'a>(snaps: &[&'a SchemaSnapshot]) -> HashMap<&'a str, &'a str> {
    let mut out = HashMap::new();
    for snap in snaps.iter().rev() {
        for t in &snap.tables {
            if let Some(s) = t.schema.as_deref() {
                out.entry(t.name.as_str()).or_insert(s);
            }
        }
    }
    out
}

/// With no rule installed, the refusal for `tables` (name, logical
/// schema): every tenant would share one literal schema. `None` with a
/// rule or no table.
pub(crate) fn needs_rule<'a>(
    tables: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<String> {
    if crate::sql::schema_alias::schema_aliases_configured() {
        return None;
    }
    rule_refusal(tables)
}

/// The needs-a-rule refusal for `tables` (name, logical schema); `None`
/// with no table.
fn rule_refusal<'a>(tables: impl IntoIterator<Item = (&'a str, &'a str)>) -> Option<String> {
    let mut tables: Vec<String> = tables
        .into_iter()
        .map(|(t, s)| format!("`{t}` (schema `{s}`)"))
        .collect();
    if tables.is_empty() {
        return None;
    }
    tables.sort();
    Some(format!(
        "migrations manage {}: {}",
        tables.join(", "),
        crate::sql::schema_alias::NEEDS_RULE
    ))
}

/// Whether `name` exists on `pool`'s server.
///
/// # Errors
/// Driver errors; SQLite is refused.
#[cfg(feature = "tenancy")]
pub(crate) async fn sibling_exists(pool: &Pool, name: &SiblingName) -> Result<bool, MigrateError> {
    let Some(exists) = name.exists_sql(pool.dialect()) else {
        return Err(SchemaAliasError::Unsupported {
            logical: name.to_string(),
            reason: crate::sql::schema_alias::SQLITE_UNSUPPORTED,
        }
        .into());
    };
    let found: Vec<(i64,)> = crate::sql::raw_query_stmt(exists, pool).await?;
    Ok(found.first().is_some_and(|(n,)| *n > 0))
}

/// Create `name` on `pool`'s server unless it exists, so a login that may
/// use but not create it still runs. MySQL takes the connection
/// database's utf8mb4 collation.
///
/// `true` when this call created it.
///
/// # Errors
/// Driver errors; SQLite is refused.
#[cfg(feature = "tenancy")]
pub(crate) async fn create_sibling(pool: &Pool, name: &SiblingName) -> Result<bool, MigrateError> {
    if sibling_exists(pool, name).await? {
        return Ok(false);
    }
    let d = pool.dialect();
    let collation = match d.default_collation_sql() {
        Some(sql) => {
            let rows: Vec<(Option<String>,)> =
                crate::sql::raw_query_pool(sql, Vec::new(), pool).await?;
            rows.into_iter()
                .next()
                .and_then(|(c,)| c)
                .and_then(|c| crate::sql::server::Collation::new(c).ok())
        }
        None => None,
    };
    let sql = name.create_sql(d, collation.as_ref()).unwrap_or_default();
    crate::sql::raw_execute_pool(&sql, Vec::new(), pool).await?;
    tracing::info!(target: "rustango::migrate", database = %name, "sibling database ready");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::diff::{render_changes_split_with_dialect, SchemaChange};
    use super::super::SchemaSnapshot;
    use super::{Place, Placed, Placement};
    use crate::sql::{Dialect, SchemaNames};

    /// `facts` in the `warehouse` sibling with an FK to the tenant's own
    /// `users`; `notes` in the tenant database with an FK to `facts`.
    fn snap() -> SchemaSnapshot {
        let id = serde_json::json!({ "name": "id", "column": "id", "ty": "i64",
            "nullable": false, "primary_key": true, "auto": true });
        let fk = |col: &str, to: &str| {
            serde_json::json!({ "name": col, "column": col,
            "ty": "i64", "nullable": true, "primary_key": false,
            "fk": { "kind": "fk", "to": to, "on": "id" } })
        };
        serde_json::from_value(serde_json::json!({
            "tables": [
                { "name": "users", "model": "User", "fields": [id] },
                { "name": "facts", "model": "Fact", "schema": "warehouse",
                  "fields": [id, fk("user_id", "users")] },
                { "name": "notes", "model": "Note", "fields": [id, fk("fact_id", "facts")] }
            ],
            "indexes": [{ "name": "facts_user_idx", "table": "facts",
                          "columns": ["user_id"], "unique": false }]
        }))
        .unwrap()
    }

    #[cfg(any(feature = "mysql", feature = "postgres"))]
    fn change(v: serde_json::Value) -> SchemaChange {
        serde_json::from_value(v).unwrap()
    }

    #[cfg(any(feature = "mysql", feature = "postgres"))]
    fn changes() -> Vec<SchemaChange> {
        vec![
            SchemaChange::CreateTable("facts".into()),
            SchemaChange::CreateTable("notes".into()),
            change(
                serde_json::json!({ "CreateIndex": { "name": "facts_user_idx",
                "table": "facts", "columns": ["user_id"], "unique": false } }),
            ),
            change(serde_json::json!({ "AddColumn": { "table": "facts", "column": "user_id" } })),
            SchemaChange::DropTable("facts".into()),
        ]
    }

    fn names(n: u8) -> SchemaNames {
        SchemaNames::mapped(
            format!("app_{n}_web"),
            [("warehouse", format!("app_{n}_dw"))],
        )
        .unwrap()
    }

    fn placement(n: u8) -> Placement {
        Placement::for_test(names(n), &format!("app_{n}_web"))
    }

    #[cfg(any(feature = "mysql", feature = "postgres"))]
    /// All statements of `changes` for tenant `n` on `d`.
    fn render(d: &dyn Dialect, n: u8, changes: &[SchemaChange]) -> Vec<String> {
        let p = placement(n);
        let placed = Placed::new(Place::Run(&p), &[&snap()], d).unwrap();
        assert!(placed.is_some());
        let at = super::super::diff::At::new(None, placed.as_ref());
        let b =
            super::super::diff::render_changes_split_in_schema(changes, &snap(), d, at).unwrap();
        b.immediate.into_iter().chain(b.deferred_fks).collect()
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_ddl_names_each_tenants_sibling_and_its_own_database() {
        let d = &crate::sql::MySql;
        for n in [1, 2] {
            let all = render(d, n, &changes()).join("\n");
            let other = if n == 1 { "app_2" } else { "app_1" };
            assert!(
                all.contains(&format!("CREATE TABLE `app_{n}_dw`.`facts`")),
                "{all}"
            );
            assert!(
                all.contains(&format!("ON `app_{n}_dw`.`facts`")),
                "index: {all}"
            );
            assert!(
                all.contains(&format!("ALTER TABLE `app_{n}_dw`.`facts` ADD")),
                "{all}"
            );
            assert!(
                all.contains(&format!("DROP TABLE `app_{n}_dw`.`facts`")),
                "{all}"
            );
            // A sibling's FK names its parent in the tenant's database.
            assert!(
                all.contains(&format!("REFERENCES `app_{n}_web`.`users`")),
                "{all}"
            );
            // A tenant table's FK names the sibling.
            assert!(
                all.contains(&format!("REFERENCES `app_{n}_dw`.`facts`")),
                "{all}"
            );
            assert!(!all.contains(other), "{all}");
            assert!(!all.contains("warehouse"), "{all}");
        }
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn postgres_ddl_names_each_tenants_schema() {
        let d = &crate::sql::Postgres;
        for n in [1, 2] {
            let all = render(d, n, &changes()).join("\n");
            assert!(
                all.contains(&format!(r#"CREATE TABLE "app_{n}_dw"."facts""#)),
                "{all}"
            );
            assert!(
                all.contains(&format!(r#"REFERENCES "app_{n}_dw"."facts""#)),
                "{all}"
            );
            assert!(
                all.contains(&format!(r#"DROP TABLE "app_{n}_dw"."facts""#)),
                "{all}"
            );
            assert!(!all.contains("warehouse"), "{all}");
        }
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn a_placed_table_is_refused_on_sqlite() {
        let p = placement(1);
        let err = Placed::new(Place::Run(&p), &[&snap()], &crate::sql::Sqlite).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("sqlite"), "{err}");
    }

    /// Outside a run nothing is qualified that the model does not name.
    #[test]
    fn with_no_places_ddl_is_unchanged() {
        let mut dialects: Vec<&dyn Dialect> = Vec::new();
        #[cfg(feature = "mysql")]
        dialects.push(&crate::sql::MySql);
        #[cfg(feature = "postgres")]
        dialects.push(&crate::sql::Postgres);
        #[cfg(feature = "sqlite")]
        dialects.push(&crate::sql::Sqlite);
        for d in dialects {
            let b = render_changes_split_with_dialect(
                &[SchemaChange::CreateTable("notes".into())],
                &snap(),
                d,
            )
            .unwrap();
            let all = b.immediate.join("\n");
            assert!(!all.contains("app_"), "{all}");
        }
    }

    /// The FK lookups read the migration's siblings, never the own database.
    #[cfg(any(feature = "mysql", feature = "postgres"))]
    #[test]
    fn siblings_are_the_placed_schemas_minus_the_own() {
        #[cfg(feature = "postgres")]
        let d = &crate::sql::Postgres;
        #[cfg(not(feature = "postgres"))]
        let d = &crate::sql::MySql;
        let p = placement(1);
        let placed = Placed::new(Place::Run(&p), &[&snap()], d).unwrap();
        assert_eq!(placed.unwrap().siblings(), ["app_1_dw"]);
    }

    /// An offline MySQL preview names `<own>` only as an FK target, so the
    /// statements on own tables can be pasted.
    #[cfg(feature = "mysql")]
    #[test]
    fn a_mysql_preview_spells_own_tables_bare() {
        let d = &crate::sql::MySql;
        let placed = Placed::new(Place::Logical, &[&snap()], d).unwrap();
        let at = super::super::diff::At::new(None, placed.as_ref());
        let notes = vec![
            change(serde_json::json!({ "AddColumn": { "table": "notes", "column": "fact_id" } })),
            change(
                serde_json::json!({ "CreateIndex": { "name": "notes_fact_idx",
                "table": "notes", "columns": ["fact_id"], "unique": false } }),
            ),
            SchemaChange::DropTable("notes".into()),
        ];
        let mut all = notes;
        all.extend(changes());
        let b = super::super::diff::render_changes_split_in_schema(&all, &snap(), d, at).unwrap();
        let all: Vec<String> = b.immediate.into_iter().chain(b.deferred_fks).collect();
        let all = all.join("\n");
        assert!(all.contains("ALTER TABLE `notes` ADD"), "{all}");
        assert!(all.contains("ON `notes`"), "{all}");
        assert!(all.contains("DROP TABLE `notes`"), "{all}");
        assert!(
            !all.contains("TABLE `<own>`") && !all.contains("ON `<own>`"),
            "{all}"
        );
        assert!(all.contains("REFERENCES `<own>`.`users`"), "{all}");
        assert!(all.contains("CREATE TABLE `warehouse`.`facts`"), "{all}");
    }

    /// A run with no rule for its tenant, or logical names under a rule,
    /// refuses placed tables instead of making one literal schema.
    #[cfg(all(feature = "tenancy", any(feature = "mysql", feature = "postgres")))]
    #[tokio::test]
    async fn a_run_refuses_placed_tables_without_per_tenant_names() {
        use crate::sql::schema_alias::{test_rule, NoTenant, Refusal};
        #[cfg(feature = "postgres")]
        let d = &crate::sql::Postgres;
        #[cfg(not(feature = "postgres"))]
        let d = &crate::sql::MySql;
        let refused = |p: &Placement| {
            let e = Placed::for_run(p, &[&snap()], d).unwrap_err().to_string();
            assert!(e.contains("`facts` (schema `warehouse`)"), "{e}");
            assert!(e.contains("managed = false"), "{e}");
        };
        let tenant = Placement::for_test(SchemaNames::refused(Refusal::NeedsRule), "app_1_web");
        refused(&tenant);
        let logical = Placement::for_test(SchemaNames::logical(), "plain");
        {
            let _rule = test_rule::warehouse(NoTenant::Logical).await;
            refused(&logical);
        }
        // No rule and no tenant: the literal schema, as before.
        let _norule = test_rule::LOCK.lock().await;
        assert!(Placed::for_run(&logical, &[&snap()], d).unwrap().is_some());
        assert!(Placed::for_run(&placement(1), &[&snap()], d)
            .unwrap()
            .is_some());
    }

    #[cfg(any(feature = "mysql", feature = "postgres"))]
    #[test]
    fn describe_names_logical_and_physical() {
        #[cfg(feature = "postgres")]
        let d = &crate::sql::Postgres;
        #[cfg(not(feature = "postgres"))]
        let d = &crate::sql::MySql;
        let logical = Placed::new(Place::Logical, &[&snap()], d).unwrap().unwrap();
        assert_eq!(logical.header(), "-- places: logical");
        let p = placement(1);
        let run = Placed::new(Place::Run(&p), &[&snap()], d).unwrap().unwrap();
        assert_eq!(run.header(), "-- places: warehouse = app_1_dw");
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn nothing_placed_is_none() {
        let mut plain = snap();
        plain.tables.iter_mut().for_each(|t| t.schema = None);
        let p = placement(1);
        assert!(
            Placed::new(Place::Run(&p), &[&plain], &crate::sql::Postgres)
                .unwrap()
                .is_none()
        );
    }
}
