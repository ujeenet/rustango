//! Apply DDL against a live Postgres pool.
//!
//! Two flows live here:
//!
//! * [`apply_all`] / [`drop_all`] walk the inventory registry directly
//!   — useful for fresh-DB bootstrap and tear-down in tests. No file
//!   I/O, no ledger.
//! * [`migrate`] applies pending migration files from a directory,
//!   using the `__rustango_migrations__` ledger table to skip files
//!   that have already been applied. Each file runs in its own
//!   transaction by default, so partial progress across files is
//!   recoverable.

use std::collections::HashSet;
use std::path::Path;

use crate::core::{inventory, ModelEntry, ModelSchema};
use crate::sql::sqlx;
// PG-typed shims below import these; sqlite/mysql-only builds get
// just the `_pool` entry points.
#[cfg(feature = "postgres")]
use crate::sql::PgPool;

use crate::core::framework_table;

use super::diff::At;
use super::file::{self, Migration, Operation};
use super::invert::{invert_migration, Allow};
use super::places::{Place, Placed, Placement};
use super::progress::{emit, MigrationEvent, MigrationObserver, Outcome};
use super::snapshot::SchemaSnapshot;
use super::{ddl, MigrateError};

/// Default bookkeeping-table name — stores one row per applied
/// migration. Double-underscored to avoid colliding with user
/// tables. Override per-app via `Builder::ledger`.
pub const LEDGER_TABLE: &str = framework_table("__rustango_migrations__");

/// Ledger for the framework's own ("system app") migrations — the
/// generated `system/migrations/` chain that stands up the `rustango_*`
/// tables. Kept separate from [`LEDGER_TABLE`] so the framework's chain and
/// the project's never collide or renumber each other.
pub const SYSTEM_LEDGER_TABLE: &str = framework_table("__rustango_system_migrations__");

/// A ledger table a migrations engine owns, under its default name.
#[cfg_attr(
    not(any(feature = "sqlite", all(feature = "tenancy", feature = "postgres"))),
    allow(dead_code)
)]
pub(crate) struct LedgerTable {
    pub(crate) name: &'static str,
    /// The datetime column old SQLite defaults wrote in a legacy shape;
    /// `None` for v2 tables, which bind the canonical shape from day one.
    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
    pub(crate) legacy_datetime: Option<&'static str>,
}

/// Every ledger table: v1's two with their unfinished records, and engine
/// v2's four (derived from [`LEDGER_TABLE`] by [`v2_ledger`]). The one list
/// every reader uses.
#[cfg_attr(
    not(any(feature = "sqlite", all(feature = "tenancy", feature = "postgres"))),
    allow(dead_code)
)]
pub(crate) const LEDGER_TABLES: &[LedgerTable] = &[
    LedgerTable {
        name: LEDGER_TABLE,
        legacy_datetime: Some("applied_at"),
    },
    LedgerTable {
        name: SYSTEM_LEDGER_TABLE,
        legacy_datetime: Some("applied_at"),
    },
    // `Unfinished::table` of the two above.
    LedgerTable {
        name: framework_table("__rustango_migrations_unfinished"),
        legacy_datetime: None,
    },
    LedgerTable {
        name: framework_table("__rustango_system_migrations_unfinished"),
        legacy_datetime: None,
    },
    LedgerTable {
        name: framework_table("__rustango_migrations_v2"),
        legacy_datetime: None,
    },
    LedgerTable {
        name: framework_table("__rustango_migrations_v2_progress"),
        legacy_datetime: None,
    },
    LedgerTable {
        name: framework_table("__rustango_migrations_v2_undo"),
        legacy_datetime: None,
    },
    LedgerTable {
        name: framework_table("__rustango_migrations_v2_events"),
        legacy_datetime: None,
    },
    LedgerTable {
        name: framework_table("__rustango_system_v2"),
        legacy_datetime: None,
    },
    LedgerTable {
        name: framework_table("__rustango_system_v2_progress"),
        legacy_datetime: None,
    },
    LedgerTable {
        name: framework_table("__rustango_system_v2_undo"),
        legacy_datetime: None,
    },
    LedgerTable {
        name: framework_table("__rustango_system_v2_events"),
        legacy_datetime: None,
    },
];

/// The engine v2 ledger that goes with the v1 ledger `ledger`.
pub(crate) fn v2_ledger(ledger: &str) -> String {
    format!("{}_v2", ledger.trim_end_matches('_'))
}

/// Refuse a database switched to engine v2: it holds `ledger`'s v2 ledger.
/// The system chain has no v2 ledger of its own until it moves to v2, so it
/// checks the project's.
async fn refuse_switched_db(pool: &crate::sql::Pool, ledger: &str) -> Result<(), MigrateError> {
    let base = if ledger == SYSTEM_LEDGER_TABLE {
        LEDGER_TABLE
    } else {
        ledger
    };
    let table = v2_ledger(base);
    if try_table_exists_here(pool, &table).await? {
        return Err(MigrateError::SwitchedToV2 { table });
    }
    Ok(())
}

/// Per-app migration runner config. Lets two rustango apps live in
/// the same Postgres database without colliding on the default
/// `__rustango_migrations__` ledger table — each app picks its own
/// ledger name and the runners stay independent.
///
/// All verbs are mirrored on the `Builder` so a custom-ledger app
/// has the same surface as the default free functions:
///
/// ```ignore
/// let mine = Builder::default().ledger("__myapp_migrations__");
/// mine.migrate(&pool, dir).await?;
/// mine.applied_set(&pool).await?;
/// ```
///
/// Ledger names must be valid SQL identifiers (`[A-Za-z_][A-Za-z0-9_]*`,
/// ≤ 63 bytes). `.ledger("…")` panics if not — this is a programming
/// error caught at config time, not a runtime input.
#[derive(Debug, Clone, Copy)]
pub struct Builder {
    ledger: &'static str,
    fake_initial: bool,
    accept_data_loss: bool,
}

impl Default for Builder {
    fn default() -> Self {
        Self {
            ledger: LEDGER_TABLE,
            fake_initial: false,
            accept_data_loss: false,
        }
    }
}

impl Builder {
    /// Equivalent to `Builder::default()`. Provided for symmetry with
    /// the rest of the workspace's builder constructors.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the ledger table name. Must be a valid SQL
    /// identifier (`[A-Za-z_][A-Za-z0-9_]*`, ≤ 63 bytes).
    ///
    /// # Panics
    /// Panics if `name` isn't a valid SQL identifier — the ledger
    /// name is interpolated into DDL (`CREATE TABLE`, `INSERT INTO`,
    /// `SELECT FROM`) so we refuse anything that could escape
    /// quoting.
    #[must_use]
    pub fn ledger(mut self, name: &'static str) -> Self {
        validate_ledger_name(name);
        self.ledger = name;
        self
    }

    /// The configured ledger table name.
    #[must_use]
    pub fn ledger_name(&self) -> &'static str {
        self.ledger
    }

    /// Record, without running it, a pending migration that only creates
    /// tables when every one of them already exists. For a subsystem
    /// whose tables an older release made outside migrations.
    #[must_use]
    pub fn fake_initial(mut self, on: bool) -> Self {
        self.fake_initial = on;
        self
    }

    /// Let rollbacks re-create dropped tables and columns empty. Off by
    /// default: a rollback over a drop is refused with
    /// [`MigrateError::DataLoss`].
    #[must_use]
    pub fn accept_data_loss(mut self, on: bool) -> Self {
        self.accept_data_loss = on;
        self
    }

    fn allow(&self) -> Allow {
        Allow {
            data_loss: self.accept_data_loss,
        }
    }

    /// As [`migrate`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`migrate`].
    pub async fn migrate(
        &self,
        pool: &crate::sql::Pool,
        dir: &Path,
    ) -> Result<Vec<Migration>, MigrateError> {
        self.run(pool, dir, None).await
    }

    /// [`Self::migrate`], reporting each migration to `observer` as it
    /// starts and finishes. The observer runs under the migrate lock, so
    /// it must not block.
    ///
    /// # Errors
    /// As [`migrate`].
    pub async fn migrate_with_progress(
        &self,
        pool: &crate::sql::Pool,
        dir: &Path,
        observer: &dyn MigrationObserver,
    ) -> Result<Vec<Migration>, MigrateError> {
        self.run(pool, dir, Some(observer)).await
    }

    async fn run(
        &self,
        pool: &crate::sql::Pool,
        dir: &Path,
        observer: Option<&dyn MigrationObserver>,
    ) -> Result<Vec<Migration>, MigrateError> {
        migrate_pool_with_ledger_opts(
            pool,
            dir,
            self.ledger,
            self.fake_initial,
            ChainOrigin::OnDisk,
            observer,
        )
        .await
    }

    /// As [`migrate_to`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`migrate_to`].
    pub async fn migrate_to(
        &self,
        pool: &crate::sql::Pool,
        dir: &Path,
        target: &str,
    ) -> Result<Vec<Migration>, MigrateError> {
        migrate_to_opts(pool, dir, target, self.ledger, self.allow()).await
    }

    /// As [`migrate_embedded`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`migrate_embedded`].
    pub async fn migrate_embedded(
        &self,
        pool: &crate::sql::Pool,
        embedded: &[(&str, &str)],
    ) -> Result<Vec<Migration>, MigrateError> {
        migrate_embedded_with_ledger(pool, embedded, self.ledger).await
    }

    /// As [`migrate_dry_run`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`migrate_dry_run`].
    pub async fn migrate_dry_run(
        &self,
        pool: &crate::sql::Pool,
        dir: &Path,
    ) -> Result<Vec<MigrationPreview>, MigrateError> {
        migrate_dry_run_with_ledger(pool, dir, self.ledger).await
    }

    /// As [`downgrade`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`downgrade`].
    pub async fn downgrade(
        &self,
        pool: &crate::sql::Pool,
        dir: &Path,
        steps: usize,
    ) -> Result<Vec<Migration>, MigrateError> {
        downgrade_opts(pool, dir, steps, self.ledger, self.allow()).await
    }

    /// As [`downgrade_plan`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`downgrade_plan`].
    pub async fn downgrade_plan(
        &self,
        pool: &crate::sql::Pool,
        dir: &Path,
        steps: usize,
    ) -> Result<Vec<MigrationPreview>, MigrateError> {
        downgrade_plan_opts(pool, dir, steps, self.ledger, self.allow()).await
    }

    /// As [`unapply`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`unapply`].
    pub async fn unapply(
        &self,
        pool: &crate::sql::Pool,
        dir: &Path,
        name: &str,
    ) -> Result<Migration, MigrateError> {
        unapply_opts(pool, dir, name, self.ledger, self.allow()).await
    }

    /// As [`unapply_force`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`unapply_force`].
    pub async fn unapply_force(
        &self,
        pool: &crate::sql::Pool,
        dir: &Path,
        name: &str,
    ) -> Result<Migration, MigrateError> {
        unapply_force_with_ledger(pool, dir, name, self.ledger, self.allow()).await
    }

    /// As [`applied_set`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`applied_set`].
    pub async fn applied_set(
        &self,
        pool: &crate::sql::Pool,
    ) -> Result<HashSet<String>, MigrateError> {
        applied_set_with_ledger(pool, self.ledger).await
    }

    /// As [`ensure_ledger`], with this builder's ledger.
    ///
    /// # Errors
    /// As [`ensure_ledger`].
    pub async fn ensure_ledger(&self, pool: &crate::sql::Pool) -> Result<(), MigrateError> {
        ensure_ledger_with_ledger(pool, self.ledger).await
    }
}

fn validate_ledger_name(name: &str) {
    // SQL identifier syntax: leading letter or `_`, then letters /
    // digits / `_`. Postgres limits identifiers to 63 bytes.
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    assert!(
        valid,
        "Builder::ledger({name:?}) is not a valid SQL identifier — \
         must match [A-Za-z_][A-Za-z0-9_]* and be ≤ 63 bytes"
    );
    if let Err(e) = refuse_long_v1_ledger(name) {
        panic!("Builder::ledger({name:?}): {e}");
    }
}

/// Refuse a ledger whose `tables` would pass the 63-byte identifier limit:
/// MySQL refuses them, Postgres cuts them onto each other. Each engine
/// checks only the tables it writes.
pub(crate) fn refuse_long_ledger<S: AsRef<str>>(
    ledger: &str,
    tables: &[S],
) -> Result<(), MigrateError> {
    match tables.iter().map(AsRef::as_ref).find(|n| n.len() > 63) {
        Some(long) => Err(MigrateError::Validation(format!(
            "ledger `{ledger}` is too long: its table `{long}` would pass 63 bytes"
        ))),
        None => Ok(()),
    }
}

/// [`refuse_long_ledger`] for engine v1's own tables.
fn refuse_long_v1_ledger(ledger: &str) -> Result<(), MigrateError> {
    refuse_long_ledger(ledger, &[Unfinished::table(ledger)])
}

/// Postgres advisory-lock key used to serialize concurrent
/// `migrate` / `migrate_to` / `unapply` / `downgrade` /
/// `migrate_embedded` calls across processes. Without this lock,
/// peer boots both query `applied_set`, both see the same pending
/// list, both try to apply it, and one loses the race with a
/// `relation already exists` or PK violation on the ledger INSERT.
///
/// "RUSTMIGT" in ASCII hex.
#[cfg(feature = "postgres")]
const MIGRATE_LOCK_KEY: i64 = 0x5255_5354_4d49_4754;

/// `pool`'s migrate lock key. PG advisory locks are per database, so a
/// schema-mode tenant folds in the schema its sessions create in: one key
/// for every schema made a tenant's run wait on all the others.
#[cfg(feature = "postgres")]
async fn pg_migrate_lock_key(pool: &PgPool) -> Result<i64, sqlx::Error> {
    let schema: Option<String> = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(pool)
        .await?;
    Ok(lock_key_for_schema(schema.as_deref()))
}

/// [`MIGRATE_LOCK_KEY`] for `public` (and no schema), as before; another
/// schema's mixes in its FNV-1a hash, stable across processes and builds.
#[cfg(feature = "postgres")]
fn lock_key_for_schema(schema: Option<&str>) -> i64 {
    let Some(schema) = schema.filter(|s| *s != "public") else {
        return MIGRATE_LOCK_KEY;
    };
    let hash = schema.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    MIGRATE_LOCK_KEY ^ i64::from_ne_bytes(hash.to_ne_bytes())
}

/// Collect every registered model's schema into a `Vec`. Order is the
/// order of registration (linker order); callers that care should sort.
#[must_use]
pub fn registered_models() -> Vec<&'static ModelSchema> {
    inventory::iter::<ModelEntry>
        .into_iter()
        .map(|e| e.schema)
        .collect()
}

/// The subset of [`registered_models`] the inventory-walk bootstrap
/// (`apply_all*` / `drop_all*`) should touch: framework-managed tables
/// only. A model marked `managed = false` means the framework
/// neither creates nor drops the table — the snapshot / migration path
/// already filters these (see `snapshot.rs`), and the bootstrap walk
/// must match. Otherwise a `managed = false` model (e.g.
/// `rustango_translations`, which owns its schema via its own
/// `ensure_table`) would get a second, schema-mismatched `CREATE TABLE`
/// emitted from its field metadata here.
fn bootstrap_models() -> Vec<&'static ModelSchema> {
    registered_models()
        .into_iter()
        .filter(|m| m.managed)
        .collect()
}

/// The bootstrap walk writes bare table names, so a managed model in
/// another database (`schema = "…"`) goes through `migrate` instead.
fn refuse_aliased_bootstrap(what: &str) -> Result<(), MigrateError> {
    let aliased: Vec<&str> = bootstrap_models()
        .into_iter()
        .filter(|m| m.table_schema.is_some())
        .map(|m| m.table)
        .collect();
    if aliased.is_empty() {
        return Ok(());
    }
    Err(MigrateError::Validation(format!(
        "{what} cannot manage tables in another database ({}); use `migrate`",
        aliased.join(", ")
    )))
}

/// `CREATE INDEX` for the declared indexes of `models`, `unique_together`
/// included, as the migration writer renders them. One that cannot be built
/// fails the run, as `migrate` does: a skipped unique index enforces nothing.
async fn create_bootstrap_indexes(
    pool: &crate::sql::Pool,
    models: &[&'static ModelSchema],
) -> Result<(), MigrateError> {
    let dialect = pool.dialect();
    let snapshot = SchemaSnapshot::from_models(models);
    for idx in &snapshot.indexes {
        let change = [super::diff::create_index(idx)];
        let ran = match super::diff::render_changes_split_with_dialect(&change, &snapshot, dialect)
        {
            Ok(batch) => {
                for w in &batch.warnings {
                    tracing::warn!(target: "rustango::migrate", "{w}");
                }
                super::ensure::run_statements(pool, &batch.immediate)
                    .await
                    .map_err(|e| e.to_string())
            }
            Err(e) => Err(e),
        };
        if let Err(error) = ran {
            let model = snapshot.table(&idx.table).map_or("?", |t| t.model.as_str());
            return Err(MigrateError::Validation(format!(
                "apply_all could not create index `{}` of `{model}`: {error}",
                idx.name
            )));
        }
    }
    Ok(())
}

/// Create every registered model's table on any backend. Uses the
/// dialect-aware DDL emitters from
/// [`crate::migrate::ddl::create_table_sql_with_dialect`] +
/// [`crate::migrate::ddl::create_constraints_sql_with_dialect`], so
/// MySQL gets backticks + `TINYINT(1)` + `BIGINT AUTO_INCREMENT` etc.
///
/// Useful for dev bootstrap, ephemeral test databases, and one-shot
/// CLI tools — for production schema evolution use the file-based
/// [`migrate`] runner.
///
/// # Errors
/// [`MigrateError`]: a driver, ledger or validation error.
pub async fn apply_all(pool: &crate::sql::Pool) -> Result<(), MigrateError> {
    refuse_aliased_bootstrap("apply_all")?;
    for model in bootstrap_models() {
        ddl::check_on_delete(pool.dialect(), model).map_err(MigrateError::Validation)?;
    }
    #[cfg(feature = "signals")]
    use crate::orm::signals::migrate::{
        send_post_migrate, send_pre_migrate, PostMigrateContext, PreMigrateContext,
    };
    #[cfg(feature = "signals")]
    send_pre_migrate(PreMigrateContext::new("apply_all", pool.clone(), None)).await;
    let dialect = pool.dialect();
    let models = bootstrap_models();
    if let Some(sql) = ddl::ci_text_extension_sql(dialect, &models) {
        crate::sql::raw_execute_pool(sql, ::std::vec::Vec::new(), pool).await?;
    }
    for model in &models {
        let sql = ddl::create_table_sql_with_dialect(dialect, model);
        crate::sql::raw_execute_pool(&sql, ::std::vec::Vec::new(), pool).await?;
    }
    create_bootstrap_indexes(pool, &models).await?;
    for model in &models {
        for sql in ddl::create_constraints_sql_with_dialect(dialect, model) {
            crate::sql::raw_execute_pool(&sql, ::std::vec::Vec::new(), pool).await?;
        }
    }
    // Post-hoc `COMMENT ON COLUMN` for dialects that need it
    // (Postgres). MySQL already inlined comments in CREATE TABLE;
    // SQLite returns an empty vec (no native column comments).
    for model in &models {
        for sql in ddl::column_comment_statements_with_dialect(dialect, model) {
            crate::sql::raw_execute_pool(&sql, ::std::vec::Vec::new(), pool).await?;
        }
    }
    // `db_table_comment` — same shape as column-level:
    // PG emits a post-hoc `COMMENT ON TABLE`, MySQL inlined it in
    // CREATE TABLE, SQLite emits nothing.
    for model in &models {
        for sql in ddl::table_comment_statements_with_dialect(dialect, model) {
            crate::sql::raw_execute_pool(&sql, ::std::vec::Vec::new(), pool).await?;
        }
    }
    // `post_migrate` fires once after the bootstrap walk
    // completes. `applied` is empty because apply_all doesn't
    // carry per-migration names — it walks the model inventory.
    #[cfg(feature = "signals")]
    send_post_migrate(PostMigrateContext::new(
        "apply_all",
        Vec::new(),
        pool.clone(),
        None,
    ))
    .await;
    Ok(())
}

/// Drop every registered model's table on any backend.
///
/// MySQL caveat: `DROP TABLE … CASCADE` is rejected by MySQL's parser
/// (MySQL drops cascade FK constraints automatically and doesn't take
/// the keyword). For now this routes the cascade flag through PG only;
/// MySQL gets `DROP TABLE IF EXISTS` without it. A future batch will
/// add `Dialect::supports_drop_cascade()` to gate the keyword cleanly.
///
/// # Errors
/// [`MigrateError`]: a driver, ledger or validation error.
pub async fn drop_all(pool: &crate::sql::Pool) -> Result<(), MigrateError> {
    refuse_aliased_bootstrap("drop_all")?;
    let dialect = pool.dialect();
    // Cascade only emitted for PG — MySQL parses it as syntax error.
    let cascade = dialect.kind() == crate::sql::DialectKind::Postgres;
    let models = bootstrap_models();
    // Phase 1 — drop FK constraints, so table drop order can't matter.
    // The mirror of `apply_all`'s two-phase create. Without it MySQL, which
    // enforces FKs and has no `DROP TABLE … CASCADE`, fails as soon as a
    // parent is dropped before its child. Best-effort: a constraint
    // may already be absent, and only PG can say `IF EXISTS` here.
    for model in &models {
        for sql in ddl::drop_constraints_sql_with_dialect(dialect, model) {
            let drop = crate::sql::raw_execute_pool(&sql, ::std::vec::Vec::new(), pool);
            let _ = crate::sql::caught(pool, drop).await;
        }
    }
    // Phase 2 — drop the tables themselves.
    for model in &models {
        let sql =
            ddl::drop_table_sql_with_dialect(dialect, model, /* if_exists */ true, cascade);
        crate::sql::raw_execute_pool(&sql, ::std::vec::Vec::new(), pool).await?;
    }
    Ok(())
}

/// Whether a run fires `pre_migrate` / `post_migrate`. They fire outside
/// the migrate lock, so a handler may migrate again.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signals<'a> {
    /// Every `migrate` run's contract; `tenant` names the run's tenant.
    Fire { tenant: Option<&'a str> },
    /// The registry's own run only.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    Skip,
}

/// `pre_migrate` / `post_migrate` around `run` on `pool` (`tenant`'s, if
/// set); `applied` names what it applied.
pub(crate) async fn with_migrate_signals<T>(
    run: impl std::future::Future<Output = Result<T, MigrateError>>,
    applied: impl FnOnce(&T) -> Vec<String>,
    pool: &crate::sql::Pool,
    tenant: Option<&str>,
) -> Result<T, MigrateError> {
    #[cfg(feature = "signals")]
    use crate::orm::signals::migrate::{
        send_post_migrate, send_pre_migrate, PostMigrateContext, PreMigrateContext,
    };
    #[cfg(feature = "signals")]
    let tenant = tenant.map(str::to_owned);
    #[cfg(not(feature = "signals"))]
    let _ = (pool, tenant);
    #[cfg(feature = "signals")]
    send_pre_migrate(PreMigrateContext::new(
        "migrate",
        pool.clone(),
        tenant.clone(),
    ))
    .await;
    let out = run.await?;
    // `post_migrate` fires once after the file-based migrate
    // session completes. `applied` lists newly-applied migration
    // names (empty when everything was already applied).
    #[cfg(feature = "signals")]
    send_post_migrate(PostMigrateContext::new(
        "migrate",
        applied(&out),
        pool.clone(),
        tenant,
    ))
    .await;
    #[cfg(not(feature = "signals"))]
    let _ = applied;
    Ok(out)
}

/// What `migrate <target>` unapplies first: every applied file after
/// `target`, newest first. Read from the ledger, not from a head name.
fn backward_from(all: &[Migration], applied: &HashSet<String>, target: &str) -> Vec<Migration> {
    all.iter()
        .rev()
        .filter(|m| m.name.as_str() > target && applied.contains(&m.name))
        .cloned()
        .collect()
}

/// What `migrate <target>` then applies: every pending file up to `target`,
/// even one sorting before the newest applied, squashes included.
fn forward_to(all: &[Migration], applied: &HashSet<String>, target: &str) -> Vec<Migration> {
    pending_migrations(all, applied)
        .into_iter()
        .filter(|m| m.name.as_str() <= target)
        .collect()
}

/// One pending migration the dry-run would apply.
///
/// `statements` is the literal SQL the runner would execute, in
/// order: each `SchemaChange` op's immediate DDL, each `DataOp`'s
/// `sql`, then any deferred FK ALTERs, then the
/// `INSERT INTO __rustango_migrations__` ledger row. Atomic
/// migrations also get synthetic `BEGIN`/`COMMIT` markers so the
/// reader can see where the transaction boundary is.
///
/// FK targets render unqualified here; on PostgreSQL the applied DDL
/// pins them to the session's schema.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MigrationPreview {
    pub name: String,
    /// `true` if the migration would run inside a transaction (the
    /// `atomic` flag on the file).
    pub atomic: bool,
    pub statements: Vec<String>,
}

/// `sqlmigrate <name>` — compute the SQL the named
/// migration would emit when applied, without touching the database.
/// Pure file I/O + render — no ledger read required. FK targets stay
/// unqualified; PostgreSQL applies pin them to the session's schema.
///
/// Use from `manage sqlmigrate <name>`.
///
/// # Errors
/// - [`MigrateError::Validation`] when `name` is not present in `dir`.
/// - Any IO / parse error from [`file::list_dir`].
pub fn sqlmigrate_one(
    dir: &Path,
    name: &str,
    dialect: &dyn crate::sql::Dialect,
) -> Result<MigrationPreview, MigrateError> {
    super::require_v1_project(dir)?;
    let all = file::list_dir(dir)?;
    let mig = all.iter().find(|m| m.name == name).ok_or_else(|| {
        MigrateError::Validation(format!("migration `{name}` not found in {}", dir.display()))
    })?;
    let before = prev_snapshot(&all, mig, dir)?;
    let placed = Placed::new(Place::Logical, &[&before, &mig.snapshot], dialect)?;
    preview_migration(mig, &before, dialect, LEDGER_TABLE, placed.as_ref())
}

/// The callbacks an op list names, looked up before its first op runs, so
/// a missing registration fails with nothing applied.
struct Callbacks(Vec<&'static crate::migrate::callbacks::MigrationCallback>);

impl Callbacks {
    fn resolve(ops: &[Operation]) -> Result<Self, MigrateError> {
        ops.iter()
            .filter_map(|op| match op {
                Operation::Callback(c) => Some(c),
                _ => None,
            })
            .map(|c| crate::migrate::callbacks::find(&c.name).ok_or_else(|| unregistered(&c.name)))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    async fn run(
        &self,
        op: &crate::migrate::file::CallbackOp,
        pool: crate::sql::Pool,
    ) -> Result<(), MigrateError> {
        let cb = self
            .0
            .iter()
            .find(|cb| cb.name == op.name)
            .ok_or_else(|| unregistered(&op.name))?;
        (cb.forward)(pool).await
    }
}

fn unregistered(name: &str) -> MigrateError {
    MigrateError::Validation(format!(
        "migration callback `{name}` is not registered — \
         call `rustango::register_migration_callback!(\"{name}\", …)` \
         at startup",
    ))
}

/// The atomic runners' callback arm. `file::parse` already refuses this
/// shape; running it would hang on the tx's own locks.
fn callback_in_atomic(mig: &str, op: &crate::migrate::file::CallbackOp) -> MigrateError {
    MigrateError::Validation(format!(
        "{mig}: callback `{}` needs `\"atomic\": false`",
        op.name,
    ))
}

/// The schema before `mig`: its `prev` file's snapshot, or empty.
fn prev_snapshot(
    all: &[Migration],
    mig: &Migration,
    dir: &Path,
) -> Result<SchemaSnapshot, MigrateError> {
    snapshot_before(all, mig).map_err(|_| {
        MigrateError::Validation(format!(
            "migration `{}` declares prev=`{}` but that file is missing in {}",
            mig.name,
            mig.prev.as_deref().unwrap_or_default(),
            dir.display()
        ))
    })
}

/// The schema before `mig`, with its parent's hand-written renames as
/// makemigrations reads it.
///
/// # Errors
/// Its `prev` is missing from `all`.
fn snapshot_before(all: &[Migration], mig: &Migration) -> Result<SchemaSnapshot, MigrateError> {
    let Some(prev_name) = &mig.prev else {
        return Ok(SchemaSnapshot::default());
    };
    let chain: Vec<&Migration> = all.iter().collect();
    all.iter()
        .find(|m| &m.name == prev_name)
        .map(|m| super::make::effective_snapshot(&chain, m))
        .ok_or_else(|| {
            MigrateError::Validation(format!(
                "migration `{}` declares prev=`{prev_name}` but that migration is missing",
                mig.name
            ))
        })
}

/// Build a [`MigrationPreview`] for a single migration. Pure — no DB
/// access. Renders as the `_pool` runners do for `dialect`; `before` is
/// the schema `mig` starts from, for the FKs a MySQL column drop removes.
/// Placed tables are named as `placed` says, under a `-- places:` line.
fn preview_migration(
    mig: &Migration,
    before: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    ledger: &str,
    placed: Option<&Placed>,
) -> Result<MigrationPreview, MigrateError> {
    let mut p = preview_migration_at(mig, before, dialect, ledger, At::new(None, placed))?;
    if let Some(placed) = placed {
        p.statements.insert(0, placed.header().to_owned());
    }
    Ok(p)
}

fn preview_migration_at(
    mig: &Migration,
    before: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    ledger: &str,
    at: At<'_>,
) -> Result<MigrationPreview, MigrateError> {
    let mut statements = Vec::new();
    let mut deferred_fks: Vec<String> = Vec::new();
    let mut live = LiveFks::new(before);
    if mig.atomic {
        statements.push("BEGIN".to_string());
    }
    for op in &mig.forward {
        match op {
            Operation::Schema(change) => {
                let deferred = preview_schema_op(
                    change,
                    &mig.forward,
                    &mig.snapshot,
                    before,
                    dialect,
                    at,
                    &mut live,
                    &mut statements,
                )?;
                deferred_fks.extend(deferred);
            }
            Operation::Data(d) => {
                statements.push(d.sql.clone());
            }
            Operation::Callback(c) => {
                // RunPython preview. The callback body isn't
                // SQL, so the preview emits a comment marker so
                // operators can see WHERE the side effect lands in
                // the apply order.
                statements.push(format!("-- RunPython: {}", c.name));
            }
        }
    }
    statements.extend(deferred_fks);
    // The preview shows the column list the runners actually write,
    // `applied_at` included — a plan that omits a column the apply then
    // writes is a plan of a different statement.
    statements.push(format!(
        "INSERT INTO {ledger} (name, applied_at) VALUES ('{}', <now>)",
        mig.name.replace('\'', "''")
    ));
    if mig.atomic {
        statements.push("COMMIT".to_string());
    }
    Ok(MigrationPreview {
        name: mig.name.clone(),
        atomic: mig.atomic,
        statements,
    })
}

/// Render `change`, one of `ops`, as a preview: push its statements to
/// `statements` and return its deferred FKs. `before` is the schema `ops`
/// start from, for the FKs a MySQL column drop removes.
#[allow(clippy::too_many_arguments)]
fn preview_schema_op(
    change: &super::SchemaChange,
    ops: &[Operation],
    after: &SchemaSnapshot,
    before: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'_>,
    live: &mut LiveFks,
    statements: &mut Vec<String>,
) -> Result<Vec<String>, MigrateError> {
    let step = render_step(
        change,
        ops,
        before,
        after,
        dialect,
        at,
        &EmptyTables::default(),
    )?;
    // The runner looks these names up live; this is the name it has then.
    if let (Some(fk), Some(_)) = (&step.drop_fks, dialect.foreign_key_names_sql()) {
        if let Some(name) = live.take(&fk.table, &fk.column) {
            statements.extend(dialect.drop_foreign_key_sql(at.table(&fk.table), &name));
        }
    }
    // A key change moves the FKs apply finds in the catalog; these are the
    // ones the snapshots know, back under the names at the end.
    let mut moved = Vec::new();
    if let Some(mv) = &step.move_fks {
        let (end, end_column) = mv.at_end(&mv.table, &mv.column);
        let refs = referencing_columns(after, &end, &end_column);
        for (t, c) in live.columns() {
            let ends = mv.at_end(&t, &c);
            let own = t == mv.table && c == mv.column;
            let moves = own || (mv.singles == Singles::All && refs.contains(&ends));
            if !moves {
                continue;
            }
            if let Some(name) = live.take(&t, &c) {
                statements.extend(dialect.drop_foreign_key_sql(at.table(&t), &name));
                if !mv.back.iter().any(|(col, _)| *col == ends) {
                    moved.extend(
                        super::diff::column_fk_sql(after, &ends.0, &ends.1, dialect, at)
                            .map_err(MigrateError::Validation)?,
                    );
                }
            }
        }
    }
    if let Some((table, column)) = &step.readded_now {
        live.added(table, column);
    }
    // Apply drops the name it finds in the catalog; this is the usual one.
    if let (Some(u), Some(_)) = (&step.drop_unique, dialect.unique_index_names_sql()) {
        let name = ddl::unique_constraint_name(&u.table, &u.column);
        statements.extend(dialect.drop_unique_index_sql(at.table(&u.table), &name));
    }
    // An index's FK, as apply finds it: by the index's first column, when no
    // other index (declared, UNIQUE or the PK) starts with it at this op.
    let earlier = ops
        .iter()
        .position(|op| matches!(op, Operation::Schema(c) if std::ptr::eq(c, change)))
        .map_or(&[][..], |i| &ops[..i]);
    let dropped = step
        .index_fks
        .as_ref()
        .and_then(|ix| Some((ix, before.indexes.iter().find(|i| i.name == ix.index)?)));
    let (mut drops, mut readd) = dropped
        .and_then(|(ix, index)| {
            let column = index.columns.first()?;
            let field = before.table(&ix.table).and_then(|t| t.field(column));
            let served = field.is_some_and(|f| f.unique || f.primary_key)
                || leading_indexes_at(before, earlier, &ix.table, column)
                    .iter()
                    .any(|name| *name != ix.index);
            if served {
                return None;
            }
            // An earlier op of the migration already dropped a live one.
            let names: Vec<String> = live
                .get(&ix.table, column)
                .filter(|_| !fk_deferred_earlier(&ix.table, column, earlier))
                .into_iter()
                .collect();
            let (drops, readd) = ix.plan(column, &names, dialect, at);
            if readd.is_some() {
                live.added(&ix.table, column);
            } else if !drops.is_empty() {
                live.take(&ix.table, column);
            }
            Some((drops, readd.into_iter().collect::<Vec<_>>()))
        })
        .unwrap_or_default();
    // The composite FKs only this index serves, as apply finds them.
    if let Some((ix, index)) = dropped {
        let covers = |cols: &[String], fk: &[String]| cols.starts_with(fk);
        let names: Vec<(String, Vec<String>)> = before
            .table(&ix.table)
            .map_or(&[][..], |t| t.composite_fks.as_slice())
            .iter()
            .filter(|cf| covers(&index.columns, &cf.from))
            .filter(|cf| {
                !indexes_at(before, earlier, &ix.table)
                    .iter()
                    .any(|(n, cols)| *n != ix.index && covers(cols, &cf.from))
            })
            .map(|cf| {
                let columns = super::rebuild::columns_at_end(&ix.table, &cf.from, earlier);
                (ddl::fk_constraint_name(&ix.table, &cf.name), columns)
            })
            .collect();
        let (d, r) = ix.plan_composites(&names, dialect, at);
        drops.extend(d);
        readd.extend(r);
    }
    statements.extend(drops);
    // Apply finds these by their columns; this is the usual name.
    statements.extend(
        step.drop_composite_fks
            .iter()
            .filter_map(|fk| dialect.drop_foreign_key_sql(at.table(&fk.table), &fk.usual_name())),
    );
    statements.extend(step.batch.immediate);
    if let Some(retry) = &step.retry {
        statements.extend(retry.preview().map(|l| format!("-- {l}")));
    }
    statements.extend(readd);
    if let Some(rebuild) = &step.batch.rebuild {
        statements.extend(rebuild.statements(dialect));
        statements.push(format!(
            "-- re-create the indexes and triggers of {}",
            rebuild.table()
        ));
    }
    live.follow(change);
    let mut deferred = step.batch.deferred_fks;
    deferred.extend(moved);
    Ok(deferred)
}

/// The column FKs live at each op of a preview, by table and column, with
/// the name each has; apply finds them in the catalog instead.
struct LiveFks(std::collections::HashMap<(String, String), String>);

impl LiveFks {
    fn new(before: &SchemaSnapshot) -> Self {
        let fields = before.tables.iter().flat_map(|t| {
            t.fields
                .iter()
                .filter(|f| f.fk.is_some())
                .map(|f| (t.name.clone(), f.column.clone()))
        });
        let junctions = before
            .m2m_tables
            .iter()
            .flat_map(|m| [&m.src_col, &m.dst_col].map(|c| (m.through.clone(), c.clone())));
        Self(
            fields
                .chain(junctions)
                .map(|(t, c)| {
                    let name = ddl::fk_constraint_name(&t, &c);
                    ((t, c), name)
                })
                .collect(),
        )
    }

    fn get(&self, table: &str, column: &str) -> Option<String> {
        self.0.get(&(table.to_owned(), column.to_owned())).cloned()
    }

    /// The columns with a live FK, sorted.
    fn columns(&self) -> Vec<(String, String)> {
        let mut out: Vec<_> = self.0.keys().cloned().collect();
        out.sort();
        out
    }

    /// The live FK on `table.column`, which the op drops.
    fn take(&mut self, table: &str, column: &str) -> Option<String> {
        self.0.remove(&(table.to_owned(), column.to_owned()))
    }

    /// An FK the op adds on `table.column`, under the names then.
    fn added(&mut self, table: &str, column: &str) {
        let name = ddl::fk_constraint_name(table, column);
        self.0.insert((table.to_owned(), column.to_owned()), name);
    }

    /// Its FKs keep their names through renames, and go with their column.
    fn follow(&mut self, change: &super::SchemaChange) {
        use super::SchemaChange as SC;
        let rekey =
            |map: &mut std::collections::HashMap<_, _>,
             f: &dyn Fn(&(String, String)) -> Option<(String, String)>| {
                let moved: Vec<_> = map
                    .keys()
                    .filter_map(|k| f(k).map(|n| (k.clone(), n)))
                    .collect();
                for (old, new) in moved {
                    if let Some(name) = map.remove(&old) {
                        map.insert(new, name);
                    }
                }
            };
        match change {
            SC::RenameTable { old_name, new_name } => rekey(&mut self.0, &|(t, c)| {
                (t == old_name).then(|| (new_name.clone(), c.clone()))
            }),
            SC::RenameColumn {
                table,
                old_column,
                new_column,
            } => rekey(&mut self.0, &|(t, c)| {
                (t == table && c == old_column).then(|| (t.clone(), new_column.clone()))
            }),
            SC::DropColumn { table, column } => {
                self.take(table, column);
            }
            SC::DropTable(t) | SC::DropM2MTable { through: t } => {
                self.0.retain(|(table, _), _| table != t);
            }
            _ => {}
        }
    }
}

/// The DDL that moves `before` to `after` by `changes` on `dialect`, as
/// `sqlmigrate` prints it: a MySQL column drop drops its FK first.
///
/// # Errors
/// A change the dialect cannot render.
pub fn render_changes_between(
    changes: &[super::SchemaChange],
    before: &SchemaSnapshot,
    after: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> Result<Vec<String>, MigrateError> {
    let ops: Vec<Operation> = changes.iter().cloned().map(Operation::Schema).collect();
    let (mut statements, mut deferred) = (Vec::new(), Vec::new());
    let mut live = LiveFks::new(before);
    for op in &ops {
        if let Operation::Schema(change) = op {
            deferred.extend(preview_schema_op(
                change,
                &ops,
                after,
                before,
                dialect,
                At::default(),
                &mut live,
                &mut statements,
            )?);
        }
    }
    statements.extend(deferred);
    Ok(statements)
}

// ====================================================================
// `&Pool` file-based ledger runner — v0.23.0-batch12
// ====================================================================
//
// Bi-dialect counterpart to `migrate(&PgPool, dir)`. Same semantics
// (skip already-applied migrations from the ledger, apply each in a
// transaction by default), same default ledger table name. Skipped
// in this batch:
//
// - Advisory locks. PG and MySQL emit different lock-name shapes
//   (i64 vs string) and the bind needs per-backend dispatch — that's
//   batch 13. Until then, concurrent `migrate` calls against the
//   same DB can race; single-process bootstrap is safe.
// - migrate_to / unapply / downgrade / migrate_dry_run —
//   the harder direction-aware paths land in batch 13+ once the
//   advisory lock dispatch is in place.
// - Per-Builder customization on the `_pool` path. Default ledger
//   only for batch 12.

/// Ensure the default ledger table (`__rustango_migrations__`) exists
/// on either backend. Idempotent — re-running on an existing ledger
/// is a no-op.
///
/// Backend-specific ledger DDL (the `applied_at` column type differs):
/// - Postgres: `applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()`
/// - MySQL: `applied_at DATETIME(6) NOT NULL DEFAULT (UTC_TIMESTAMP(6))`
///
/// # Errors
/// Returns [`MigrateError::Exec`] for any executor / driver failure.
pub async fn ensure_ledger(pool: &crate::sql::Pool) -> Result<(), MigrateError> {
    ensure_ledger_with_ledger(pool, LEDGER_TABLE).await
}

/// Ensure a custom-named ledger table exists. Pair with the other
/// `*_pool_with_ledger` entry points to operate against a non-default
/// ledger.
pub async fn ensure_ledger_with_ledger(
    pool: &crate::sql::Pool,
    ledger: &str,
) -> Result<(), MigrateError> {
    with_migrate_lock_pool(pool, ledger, async { Ok(()) }).await
}

/// The ledger `CREATE TABLE IF NOT EXISTS`. Only under the migrate lock:
/// concurrent PG creators collide on `pg_type` (23505).
///
/// Every v1 ledger write starts here, so a database switched to engine v2
/// is refused here.
async fn create_ledger_locked(pool: &crate::sql::Pool, ledger: &str) -> Result<(), MigrateError> {
    refuse_long_v1_ledger(ledger)?;
    refuse_switched_db(pool, ledger).await?;
    // Was a three-arm match on the dialect name with a hand-written
    // type + DEFAULT each, whose SQLite arm carried a copy of the
    // canonical `strftime`. `Dialect` answers both halves now, so the
    // unreachable "unrecognized dialect" error goes too.
    let timestamp_col = pool.dialect().timestamp_now_column();
    let create_sql = format!(
        "CREATE TABLE IF NOT EXISTS {ledger} (\
         name VARCHAR(255) PRIMARY KEY, \
         applied_at {timestamp_col})"
    );
    crate::sql::raw_execute_pool(&create_sql, ::std::vec::Vec::new(), pool).await?;
    Ok(())
}

/// `ledger`'s names, creating it first: on PG a read before a tenant schema
/// has its ledger finds `public`'s, and the cached plan keeps it.
pub(crate) async fn ledger_names(
    _: LockHeld,
    pool: &crate::sql::Pool,
    ledger: &str,
) -> Result<HashSet<String>, MigrateError> {
    create_ledger_locked(pool, ledger).await?;
    applied_set_with_ledger(pool, ledger).await
}

/// The statement that records a migration as applied — one column list
/// for the five runners that write it.
///
/// `applied_at` is bound, not defaulted: a defaulted write on
/// an upgraded SQLite file puts the legacy spelling back into a column
/// `migrate`'s own sweep has just normalised. Nothing compares the
/// column today, so this is housekeeping, not a live defect.
fn ledger_insert_sql(dialect: &dyn crate::sql::Dialect, ledger: &str) -> String {
    let (p1, p2) = (dialect.placeholder(1), dialect.placeholder(2));
    format!("INSERT INTO {ledger} (name, applied_at) VALUES ({p1}, {p2})")
}

/// Set of migration names already recorded in the default ledger
/// against either backend.
///
/// # Errors
/// Returns [`MigrateError::Exec`] for any read failure (including a
/// missing ledger table — call [`ensure_ledger`] first).
pub async fn applied_set(pool: &crate::sql::Pool) -> Result<HashSet<String>, MigrateError> {
    applied_set_with_ledger(pool, LEDGER_TABLE).await
}

/// Read the applied-migration name set from a custom-named ledger
/// table. Pairs with [`ensure_ledger_with_ledger`] / the other
/// `*_pool_with_ledger` entry points.
pub async fn applied_set_with_ledger(
    pool: &crate::sql::Pool,
    ledger: &str,
) -> Result<HashSet<String>, MigrateError> {
    let sql = format!("SELECT name FROM {ledger}");
    // Was 3-arm `match pool` doing byte-identical
    // `try_get::<String, _>("name")` loops. The
    // `raw_query_pool::<(String,)>` positional tuple decode pulls
    // the single column on every backend via the `Maybe*FromRow`
    // blanket impls. `ExecError` rides in via `MigrateError::Exec`'s
    // `#[from]` impl.
    let rows: Vec<(String,)> = crate::sql::raw_query_pool(&sql, Vec::new(), pool).await?;
    Ok(rows.into_iter().map(|(name,)| name).collect())
}

/// Apply every pending migration in `dir` against either backend.
/// Each migration runs in its own transaction unless its `atomic`
/// field is `false` (e.g. `CREATE INDEX CONCURRENTLY`, which neither
/// PG nor MySQL allow inside a transaction).
///
/// Skips files already recorded in the ledger. Returns the migrations
/// that were newly applied.
///
/// Concurrent runs are serialized by the migrate lock (`pg_advisory_lock`
/// / `GET_LOCK`), ledger bootstrap included; SQLite relies on its file lock.
///
/// # Errors
/// [`MigrateError`]: a driver, ledger or validation error.
pub async fn migrate(pool: &crate::sql::Pool, dir: &Path) -> Result<Vec<Migration>, MigrateError> {
    migrate_with_ledger(pool, dir, LEDGER_TABLE).await
}

/// [`migrate`], reporting each migration to `observer` as it starts
/// and finishes.
///
/// The observer sees the pending count up front, then a
/// [`Started`](MigrationEvent::Started) and a
/// [`Finished`](MigrationEvent::Finished) per migration — carrying which
/// of the three apply paths it took and how long it took — or a
/// [`Failed`](MigrationEvent::Failed) naming the migration that died.
///
/// **The observer is called with the migrate lock held**, so it must not
/// block; see [the module docs](super::progress#observers-must-not-block).
///
/// # Errors
/// As [`migrate`]. The observer never changes the outcome: a run
/// with an observer applies exactly what the same run without one would.
pub async fn migrate_with_progress(
    pool: &crate::sql::Pool,
    dir: &Path,
    observer: &dyn MigrationObserver,
) -> Result<Vec<Migration>, MigrateError> {
    migrate_pool_with_ledger_opts(
        pool,
        dir,
        LEDGER_TABLE,
        false,
        ChainOrigin::OnDisk,
        Some(observer),
    )
    .await
}

/// [`migrate_with_ledger_fake_initial`] with progress reporting —
/// the framework's own system-migration path, which is where
/// [`Outcome::Faked`] actually shows up.
///
/// # Errors
/// As [`migrate_with_ledger_fake_initial`].
pub async fn migrate_with_ledger_fake_initial_with_progress(
    pool: &crate::sql::Pool,
    dir: &Path,
    ledger: &str,
    observer: &dyn MigrationObserver,
) -> Result<Vec<Migration>, MigrateError> {
    migrate_pool_with_ledger_opts(pool, dir, ledger, true, ChainOrigin::OnDisk, Some(observer))
        .await
}

/// Apply every pending migration in `dir` against a custom-named
/// ledger table. Sibling of [`migrate`] with operator-supplied
/// ledger name. Use for multi-tenant / multi-app
/// deployments where two migration directories share a database and
/// must not collide on the default `__rustango_migrations__`
/// bookkeeping table.
///
/// # Errors
/// As [`migrate`].
pub async fn migrate_with_ledger(
    pool: &crate::sql::Pool,
    dir: &Path,
    ledger: &str,
) -> Result<Vec<Migration>, MigrateError> {
    migrate_pool_with_ledger_opts(pool, dir, ledger, false, ChainOrigin::OnDisk, None).await
}

/// Like [`migrate_with_ledger`], but with **guarded fake-initial**
/// reconciliation: before applying, any pending migration that
/// is *purely* table-creation (`CreateTable` ops only) whose tables
/// **all already exist** is recorded in the ledger *without running its
/// SQL*. This is the upgrade path for a subsystem that used to build
/// its tables via the lazy `ensure_table` DDL and is now managed by a
/// system migration: on the first `migrate` after the upgrade, the
/// freshly-generated `CREATE TABLE` would otherwise collide with the
/// already-present table. Faking it records the migration as applied so
/// the chain moves on; existing data is untouched.
///
/// Scoped to the framework's own system-migration apply path (see
/// [`crate::tenancy`] provisioning) — user migrations go through the
/// plain [`migrate_with_ledger`] and never auto-fake. The guard is
/// deliberately narrow: a migration with *any* non-`CreateTable`
/// operation (a column add, a data backfill, a callback) is never
/// faked, and a create-migration is faked only when **every** table it
/// creates is already present (a partial state falls through to the
/// runner, which surfaces the collision loudly rather than papering
/// over it).
///
/// # Errors
/// As [`migrate_with_ledger`], plus a ledger-insert failure while
/// recording a faked migration.
pub async fn migrate_with_ledger_fake_initial(
    pool: &crate::sql::Pool,
    dir: &Path,
    ledger: &str,
) -> Result<Vec<Migration>, MigrateError> {
    migrate_pool_with_ledger_opts(pool, dir, ledger, true, ChainOrigin::OnDisk, None).await
}

/// Where a system chain's files came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChainOrigin {
    /// Shipped with the binary: its names match the ledger.
    OnDisk,
    /// Written from today's models into an empty dir. Its names depend on
    /// the features and version, so the ledger says nothing about it.
    Regenerated,
}

/// Apply `chain`'s files in `run_dir` (its dir, or a filtered copy of it)
/// under the system ledger.
///
/// # Errors
/// As [`migrate_with_ledger_fake_initial`], plus catalog reads and
/// what a [`ChainOrigin::Regenerated`] chain could not converge.
pub(crate) async fn migrate_system_chain(
    _: LockHeld,
    pool: &crate::sql::Pool,
    chain: &super::make::SystemChain,
    run_dir: &Path,
    observer: Option<&dyn MigrationObserver>,
) -> Result<Vec<Migration>, MigrateError> {
    let origin = chain.origin();
    create_ledger_locked(pool, SYSTEM_LEDGER_TABLE).await?;
    migrate_pool_body(pool, run_dir, SYSTEM_LEDGER_TABLE, true, origin, observer).await
}

/// [`migrate_with_progress`] for a caller that holds the migrate lock.
pub(crate) async fn migrate_pool_locked(
    _: LockHeld,
    pool: &crate::sql::Pool,
    dir: &Path,
    observer: Option<&dyn MigrationObserver>,
) -> Result<Vec<Migration>, MigrateError> {
    create_ledger_locked(pool, LEDGER_TABLE).await?;
    migrate_pool_body(
        pool,
        dir,
        LEDGER_TABLE,
        false,
        ChainOrigin::OnDisk,
        observer,
    )
    .await
}

async fn migrate_pool_with_ledger_opts(
    pool: &crate::sql::Pool,
    dir: &Path,
    ledger: &str,
    fake_initial: bool,
    origin: ChainOrigin,
    observer: Option<&dyn MigrationObserver>,
) -> Result<Vec<Migration>, MigrateError> {
    // Before the lock: a refused folder must leave no ledger behind.
    file::v1_folder(dir)?;
    with_migrate_lock_pool(
        pool,
        ledger,
        migrate_pool_body(pool, dir, ledger, fake_initial, origin, observer),
    )
    .await
}

/// The pool runner's apply loop over `dir`; the caller holds the migrate lock.
async fn migrate_pool_body(
    pool: &crate::sql::Pool,
    dir: &Path,
    ledger: &str,
    fake_initial: bool,
    origin: ChainOrigin,
    observer: Option<&dyn MigrationObserver>,
) -> Result<Vec<Migration>, MigrateError> {
    let all = file::list_dir(dir)?;
    apply_chain(pool, all, ledger, fake_initial, origin, observer).await
}

/// Apply `all`'s pending files, squashes reconciled; the caller holds the lock.
async fn apply_chain(
    pool: &crate::sql::Pool,
    all: Vec<Migration>,
    ledger: &str,
    fake_initial: bool,
    origin: ChainOrigin,
    observer: Option<&dyn MigrationObserver>,
) -> Result<Vec<Migration>, MigrateError> {
    let mut applied = applied_set_with_ledger(pool, ledger).await?;
    if origin == ChainOrigin::Regenerated && !applied.is_empty() {
        // Match the live schema, not the names, then record the chain.
        let mut unfixed = Vec::new();
        for mig in &all {
            let failed = converge_regenerated(pool, mig).await?;
            if failed.is_empty() {
                if applied.insert(mig.name.clone()) {
                    fake_apply_pool(pool, mig, ledger).await?;
                }
            } else {
                unfixed.extend(failed);
            }
        }
        if !unfixed.is_empty() {
            return Err(MigrateError::Validation(format!(
                "the database differs from the framework schema in ways `migrate` \
                     cannot fix; fix them by hand, then rerun `migrate`:\n  - {}",
                unfixed.join("\n  - ")
            )));
        }
    }
    let pending = pending_migrations(&all, &applied);
    let mut done = applied.clone();

    let total = pending.len();
    emit(observer, || MigrationEvent::Planned { total });

    let mut newly = Vec::with_capacity(total);
    let mut places = RunPlacement::default();
    for (i, mig) in pending.into_iter().enumerate() {
        let index = i + 1;
        emit(observer, || MigrationEvent::Started {
            name: mig.name.clone(),
            index,
            total,
        });
        let began = std::time::Instant::now();

        // The whole apply is wrapped so a failure can be reported to
        // the observer before it propagates. `?` on its own would
        // leave a watcher looking at a migration stuck on "started"
        // forever, which is the state this exists to prevent.
        let outcome = reconcile_and_apply(
            pool,
            &all,
            &done,
            &mig,
            &applied,
            ledger,
            fake_initial,
            &mut places,
        )
        .await;
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(e) => {
                emit(observer, || MigrationEvent::Failed {
                    name: mig.name.clone(),
                    index,
                    total,
                    error: e.to_string(),
                });
                return Err(e);
            }
        };

        emit(observer, || MigrationEvent::Finished {
            name: mig.name.clone(),
            index,
            total,
            outcome,
            elapsed: began.elapsed(),
        });
        done.insert(mig.name.clone());
        newly.push(mig);
    }
    Ok(newly)
}

/// Reconcile and apply a single pending migration, reporting which of
/// the three paths it took.
///
/// Split out of the loop so the caller can time it and report a failure
/// with the migration's name attached — the runner's `?` alone loses
/// which file died.
#[allow(clippy::too_many_arguments)]
async fn reconcile_and_apply(
    pool: &crate::sql::Pool,
    all: &[Migration],
    done: &HashSet<String>,
    mig: &Migration,
    applied: &HashSet<String>,
    ledger: &str,
    fake_initial: bool,
    places: &mut RunPlacement,
) -> Result<Outcome, MigrateError> {
    Unfinished::refuse(pool, ledger, &mig.name).await?;
    let before = snapshot_before(all, mig)?;
    let placed = places.placed(pool, &[&before, &mig.snapshot]).await?;
    let placed = placed.as_ref();
    match reconcile(pool, mig, applied, fake_initial, placed).await? {
        ReconcileAction::Fake => {
            fake_apply_pool(pool, mig, ledger).await?;
            Ok(Outcome::Faked)
        }
        other => {
            let (effective, outcome) = match other {
                ReconcileAction::RunPartial(existing) => (
                    std::borrow::Cow::Owned(without_tables(mig, &existing)),
                    Outcome::RanPartial { skipped: existing },
                ),
                ReconcileAction::RunOutside(existing) => (
                    std::borrow::Cow::Owned(outside_tables(mig, &existing)),
                    Outcome::RanPartial { skipped: existing },
                ),
                ReconcileAction::RunWithout(made) => {
                    (std::borrow::Cow::Owned(made.without(mig)), Outcome::Ran)
                }
                _ => (std::borrow::Cow::Borrowed(mig), Outcome::Ran),
            };
            apply_one_pool(
                pool,
                &on_live_branches(all, done, &effective),
                &before,
                ledger,
                placed,
            )
            .await?;
            Ok(outcome)
        }
    }
}

/// One run's [`Placement`], read on the first migration that places a table.
#[derive(Default)]
struct RunPlacement(Option<Placement>);

impl RunPlacement {
    /// `snaps`' placed tables for a run on `pool`; `None`, with no query,
    /// when they place none.
    async fn placed(
        &mut self,
        pool: &crate::sql::Pool,
        snaps: &[&SchemaSnapshot],
    ) -> Result<Option<Placed>, MigrateError> {
        if !super::places::any_placed(snaps) {
            return Ok(None);
        }
        let placement = match self.0.take() {
            Some(p) => p,
            None => Placement::for_run(pool).await?,
        };
        Placed::for_run(self.0.insert(placement), snaps, pool.dialect())
    }
}

/// `mig` with its snapshot widened by the other applied branches, so a
/// SQLite rebuild on one branch keeps a sibling branch's columns.
fn on_live_branches<'a>(
    all: &[Migration],
    done: &HashSet<String>,
    mig: &'a Migration,
) -> std::borrow::Cow<'a, Migration> {
    let snapshot = super::make::apply_snapshot(all, done, mig);
    if snapshot == mig.snapshot {
        std::borrow::Cow::Borrowed(mig)
    } else {
        std::borrow::Cow::Owned(Migration {
            snapshot,
            ..mig.clone()
        })
    }
}

// ------------------------------------------------------- reconciliation

/// What to do with a pending migration once it has been reconciled
/// against the database's actual state. See [`reconcile`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReconcileAction {
    /// Apply normally — run its `forward` ops, then record it.
    Run,
    /// Record it as applied (and tombstone anything it `replaces`)
    /// **without** running any DDL: the end state is already present.
    Fake,
    /// Apply it, but skip the operations for the listed tables — they
    /// already exist (created by the retired `ensure_*` DDL of an older
    /// build). Only the framework's own system chain uses this.
    RunPartial(Vec<String>),
    /// Apply only the schema ops on other tables: a squash whose tables
    /// already exist still carries changes to tables it does not create.
    RunOutside(Vec<String>),
    /// Apply it without what the database already shows. Only the
    /// framework's own system chain uses this.
    RunWithout(Made),
}

/// Ops of a system step already in effect.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Made {
    /// `CreateIndex` names whose index exists.
    indexes: Vec<String>,
    /// `AlterFkOnDelete` `(table, column)` whose FK has that action already.
    fk_actions: Vec<(String, String)>,
}

impl Made {
    fn is_empty(&self) -> bool {
        self.indexes.is_empty() && self.fk_actions.is_empty()
    }

    /// `mig` without these ops.
    fn without(&self, mig: &Migration) -> Migration {
        use super::diff::SchemaChange as SC;
        let forward = mig
            .forward
            .iter()
            .filter(|op| match op {
                Operation::Schema(SC::CreateIndex { name, .. }) => !self.indexes.contains(name),
                Operation::Schema(SC::AlterFkOnDelete { table, column, .. }) => !self
                    .fk_actions
                    .iter()
                    .any(|(t, c)| t == table && c == column),
                _ => true,
            })
            .cloned()
            .collect();
        Migration {
            forward,
            ..mig.clone()
        }
    }
}

/// Decide whether a pending migration should run or be reconciled.
///
/// Two independent reconciliation paths:
///
/// * **Squash** (`replaces` non-empty) — always considered, on every
///   runner. A squash collapses historical migrations into one file that
///   recreates the same end state, so on a database that already has that
///   history it must not re-run:
///   - every replaced migration present in the ledger → [`Fake`] (same-ledger)
///   - none present, but all the tables it creates already exist → [`Fake`]
///     (cross-ledger, the guarded fake-initial reconcile)
///   - a *partial* match either way → **error**, because the database is in
///     a state no automatic choice can safely resolve
///   - otherwise (fresh database) → [`Run`]
///
/// * **Plain migration** (`replaces` empty) — only when `fake_initial` is
///   set (the framework's own system-migration path): a *purely*
///   table-creating migration whose tables all already exist is faked, so a
///   subsystem that used to build its tables via the retired `ensure_table`
///   DDL upgrades cleanly. Deliberately conservative: any non-`CreateTable`
///   operation, or a partially-present table set, falls through to [`Run`]
///   so real work is never skipped and genuine collisions still surface.
///
/// [`Fake`]: ReconcileAction::Fake
/// [`Run`]: ReconcileAction::Run
async fn reconcile(
    pool: &crate::sql::Pool,
    mig: &Migration,
    applied: &HashSet<String>,
    fake_initial: bool,
    placed: Option<&Placed>,
) -> Result<ReconcileAction, MigrateError> {
    if !mig.replaces.is_empty() {
        let present = mig.replaces.iter().filter(|n| applied.contains(*n)).count();
        if present == mig.replaces.len() {
            tracing::info!(
                target: "rustango::migrate::runner", migration = %mig.name,
                replaces = ?mig.replaces,
                "reconciling squash — every replaced migration is already applied; \
                 recording it and tombstoning them without running DDL"
            );
            return Ok(ReconcileAction::Fake);
        }
        if present > 0 {
            let missing: Vec<&str> = mig
                .replaces
                .iter()
                .filter(|n| !applied.contains(*n))
                .map(String::as_str)
                .collect();
            return Err(MigrateError::Validation(format!(
                "cannot reconcile squash `{}`: it replaces {} migration(s) but only {} are \
                 recorded as applied (missing: {}). The database is in a partial state — \
                 resolve it by hand (see `migrate --fake <name>`) rather than guessing.",
                mig.name,
                mig.replaces.len(),
                present,
                missing.join(", "),
            )));
        }
        // None of the replaced set is in THIS ledger. The history may still
        // be present (a different ledger, or tables built out-of-band), so
        // fall back to comparing against the tables themselves.
        let targets = create_table_targets(mig);
        if targets.is_empty() {
            return Ok(ReconcileAction::Run);
        }
        let existing = count_existing_tables(pool, &targets, placed).await?;
        if existing == targets.len() {
            verify_tables(pool, mig, &targets, placed).await?;
            // Its changes to other tables: run them if none ran, fake if all did.
            let outside: Vec<&super::SchemaChange> = mig
                .forward
                .iter()
                .filter_map(|op| match op {
                    Operation::Schema(c) if !targets.iter().any(|t| t == c.table()) => Some(c),
                    _ => None,
                })
                .collect();
            let (present, absent) = applied_counts(pool, &outside, placed).await?;
            if present > 0 && absent > 0 {
                return Err(MigrateError::Validation(format!(
                    "cannot reconcile squash `{}`: its tables exist and {present} of its other \
                     changes are applied, {absent} are not. The database is in a partial \
                     state — resolve it by hand (see `migrate --fake <name>`).",
                    mig.name
                )));
            }
            if absent > 0 {
                if mig
                    .forward
                    .iter()
                    .any(|op| !matches!(op, Operation::Schema(_)))
                {
                    return Err(MigrateError::Validation(format!(
                        "cannot reconcile squash `{}`: its tables exist but its other changes \
                         do not, and whether its data operations ran is unknown. Resolve it \
                         by hand (see `migrate --fake <name>`).",
                        mig.name
                    )));
                }
                tracing::info!(
                    target: "rustango::migrate::runner", migration = %mig.name,
                    tables = %targets.join(", "),
                    "reconciling squash — its tables already exist (cross-ledger); \
                     running only its changes to other tables"
                );
                return Ok(ReconcileAction::RunOutside(targets));
            }
            tracing::info!(
                target: "rustango::migrate::runner", migration = %mig.name,
                tables = %targets.join(", "),
                "reconciling squash — its tables already exist (cross-ledger \
                 fake-initial); recording it without running DDL"
            );
            return Ok(ReconcileAction::Fake);
        }
        if existing > 0 {
            return Err(MigrateError::Validation(format!(
                "cannot reconcile squash `{}`: {} of its {} tables already exist but the rest \
                 do not. The database is in a partial state — resolve it by hand (see \
                 `migrate --fake <name>`) rather than guessing.",
                mig.name,
                existing,
                targets.len(),
            )));
        }
        return Ok(ReconcileAction::Run);
    }

    // Plain migration: only the framework's own system-migration path opts
    // into table-existence reconciliation.
    if fake_initial {
        if let Some(tables) = create_only_tables(mig) {
            let existing: Vec<String> = {
                let mut present = Vec::new();
                for t in &tables {
                    if count_existing_tables(pool, std::slice::from_ref(t), placed).await? == 1 {
                        present.push(t.clone());
                    }
                }
                present
            };
            verify_tables(pool, mig, &existing, placed).await?;
            if existing.len() == tables.len() {
                tracing::warn!(
                    target: "rustango::migrate::runner", migration = %mig.name,
                    tables = %tables.join(", "),
                    "fake-initial: tables already exist (pre-migration \
                     `ensure_table` era) — recorded as applied without \
                     running its CREATE TABLE; existing data left intact"
                );
                return Ok(ReconcileAction::Fake);
            }
            if !existing.is_empty() {
                // Partial: some of the framework's tables predate this chain
                // (the `ensure_table` era created them piecemeal — whichever
                // subsystems the app actually touched). Create only what's
                // missing and leave the rest alone. That is exactly the
                // `CREATE TABLE IF NOT EXISTS` semantics the retired `ensure_*`
                // calls had, so upgrading is never worse than before; refusing
                // here instead would simply break the upgrade.
                tracing::warn!(
                    target: "rustango::migrate::runner", migration = %mig.name,
                    existing = %existing.join(", "),
                    "fake-initial: some framework tables already exist — creating \
                     only the missing ones and leaving the existing untouched"
                );
                return Ok(ReconcileAction::RunPartial(existing));
            }
        }
        // An index the framework made before its model declared it: MySQL
        // has no `CREATE INDEX IF NOT EXISTS`, so skip it here instead. An
        // `ON DELETE` already in effect is skipped too: no DDL for a repair.
        let made = Made {
            indexes: made_indexes(pool, mig, placed).await?,
            fk_actions: set_fk_actions(pool, mig, placed).await?,
        };
        if !made.is_empty() {
            if made.without(mig).forward.is_empty() {
                return Ok(ReconcileAction::Fake);
            }
            return Ok(ReconcileAction::RunWithout(made));
        }
    }
    Ok(ReconcileAction::Run)
}

/// Refuse to record `mig` over its existing `tables` unless each column of
/// its snapshot is there with the same type and nullability.
async fn verify_tables(
    pool: &crate::sql::Pool,
    mig: &Migration,
    tables: &[String],
    placed: Option<&Placed>,
) -> Result<(), MigrateError> {
    use super::v2::norm::norm_type;
    let kind = pool.dialect().kind();
    let mut differences = Vec::new();
    for t in tables {
        // A junction table has no table snapshot: its columns are the FKs.
        let Some(want) = mig.snapshot.table(t) else {
            continue;
        };
        let at = super::v2::render::TableRef {
            table: t.clone(),
            schema: placed.and_then(|p| p.schema_of(t)).map(str::to_owned),
        };
        let live = super::v2::catalog::read_table(pool, at)
            .await
            .map_err(|e| MigrateError::Validation(format!("reading `{t}`: {}", e.0)))?;
        let Some(live) = live else {
            differences.push(format!("`{t}` is missing"));
            continue;
        };
        for f in &want.fields {
            let Some(got) = live.columns.iter().find(|c| c.name == f.column) else {
                differences.push(format!("`{t}.{}` is missing", f.column));
                continue;
            };
            let want_ty = super::diff::sql_type_with_dialect(f, pool.dialect());
            let (want_ty, got_ty) = (norm_type(kind, &want_ty), norm_type(kind, &got.raw_type));
            if want_ty != got_ty {
                differences.push(format!(
                    "`{t}.{}` is {got_ty}, the migration has {want_ty}",
                    f.column
                ));
            }
            let want_null = f.nullable && !f.primary_key;
            if want_null != got.nullable {
                let null = |n: bool| if n { "NULL" } else { "NOT NULL" };
                differences.push(format!(
                    "`{t}.{}` is {}, the migration has {}",
                    f.column,
                    null(got.nullable),
                    null(want_null)
                ));
            }
        }
    }
    if differences.is_empty() {
        return Ok(());
    }
    Err(MigrateError::DefinitionMismatch {
        migration: mig.name.clone(),
        differences,
    })
}

/// A copy of `mig` with every operation that targets an already-present
/// table removed — the `RunPartial` payload.
///
/// Both the `CreateTable` and any `CreateIndex` for a skipped table are
/// dropped: the table was created by an older framework build, which created
/// its indexes too, so re-running them would collide the same way. Operations
/// for tables we *are* creating pass through untouched.
pub(crate) fn without_tables(mig: &Migration, existing: &[String]) -> Migration {
    use super::diff::SchemaChange as SC;
    let skip = |t: &String| existing.iter().any(|e| e == t);
    let forward = mig
        .forward
        .iter()
        .filter(|op| match op {
            Operation::Schema(SC::CreateTable(t)) => !skip(t),
            Operation::Schema(SC::CreateIndex { table, .. }) => !skip(table),
            Operation::Schema(SC::CreateM2MTable { through, .. }) => !skip(through),
            _ => true,
        })
        .cloned()
        .collect();
    Migration {
        forward,
        ..mig.clone()
    }
}

/// How many of `changes` the live schema shows applied and not applied;
/// a change it cannot tell counts as neither.
async fn applied_counts(
    pool: &crate::sql::Pool,
    changes: &[&super::SchemaChange],
    placed: Option<&Placed>,
) -> Result<(usize, usize), MigrateError> {
    use super::SchemaChange as SC;
    let own = super::ensure::creation_schema(pool)
        .await?
        .unwrap_or_default();
    // A placed table is read in its own schema (MySQL: database).
    let schema = |t: &str| {
        placed
            .and_then(|p| p.schema_of(t))
            .unwrap_or(&own)
            .to_owned()
    };
    let (mut present, mut absent) = (0, 0);
    for change in changes {
        let applied = match change {
            SC::CreateTable(t) | SC::CreateM2MTable { through: t, .. } => {
                Some(table_exists(pool, t, placed).await?)
            }
            SC::DropTable(t) | SC::DropM2MTable { through: t } => {
                Some(!table_exists(pool, t, placed).await?)
            }
            SC::AddColumn { table, column } => Some(
                super::ensure::live_columns_in(pool, &schema(table), table)
                    .await?
                    .contains(column),
            ),
            SC::DropColumn { table, column } => Some(
                !super::ensure::live_columns_in(pool, &schema(table), table)
                    .await?
                    .contains(column),
            ),
            SC::CreateIndex { name, table, .. } => Some(
                !super::inspectdb::index_columns(pool, &schema(table), table, name)
                    .await?
                    .is_empty(),
            ),
            SC::DropIndex { name, table } => Some(
                super::inspectdb::index_columns(pool, &schema(table), table, name)
                    .await?
                    .is_empty(),
            ),
            _ => None,
        };
        match applied {
            Some(true) => present += 1,
            Some(false) => absent += 1,
            None => {}
        }
    }
    Ok((present, absent))
}

/// `mig` with only its schema ops on tables outside `existing`.
fn outside_tables(mig: &Migration, existing: &[String]) -> Migration {
    let forward = mig
        .forward
        .iter()
        .filter(|op| match op {
            Operation::Schema(c) => !existing.iter().any(|e| e == c.table()),
            _ => false,
        })
        .cloned()
        .collect();
    Migration {
        forward,
        ..mig.clone()
    }
}

/// The migrations in `all` that still need to be considered, given the
/// `applied` ledger set.
///
/// Beyond the obvious "not in the ledger" filter, this drops anything that an
/// **applied squash** declares it `replaces`. Once a squash is recorded, its
/// predecessors' ledger rows are tombstoned, but their *files* usually remain
/// on disk for a release or two, so older deployments can still migrate
/// forward. Without this filter those files would look pending
/// on the very next run and try to recreate tables that already exist.
fn pending_migrations(all: &[Migration], applied: &HashSet<String>) -> Vec<Migration> {
    migration_states(all, applied)
        .filter(|(_, s)| *s == MigrationState::Pending)
        .map(|(m, _)| m.clone())
        .collect()
}

/// Where a migration file stands against a ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MigrationState {
    Applied,
    /// An applied squash `replaces` it.
    Replaced,
    Pending,
}

/// Each of `all` with its state: the one reading `migrate`, `showmigrations`
/// and `--dry-run` share.
pub(crate) fn migration_states<'a>(
    all: &'a [Migration],
    applied: &'a HashSet<String>,
) -> impl Iterator<Item = (&'a Migration, MigrationState)> + 'a {
    all.iter().map(move |m| {
        let state = if applied.contains(&m.name) {
            MigrationState::Applied
        } else if replaced_by(all, applied, &m.name).is_some() {
            MigrationState::Replaced
        } else {
            MigrationState::Pending
        };
        (m, state)
    })
}

/// The applied squash in `all` that replaces `name`.
fn replaced_by<'a>(all: &'a [Migration], applied: &HashSet<String>, name: &str) -> Option<&'a str> {
    all.iter()
        .find(|m| applied.contains(&m.name) && m.replaces.iter().any(|r| r == name))
        .map(|m| m.name.as_str())
}

/// Moving to or rolling back `name` would undo `squash` and its rows.
fn replaced_error(name: &str, squash: &str) -> MigrateError {
    MigrateError::Validation(format!(
        "`{name}` was replaced by the applied squash `{squash}`; target `{squash}` \
         or a migration outside it instead"
    ))
}

/// `ledger`'s names, or none when it does not exist yet. Never creates it,
/// so a preview writes nothing.
///
/// # Errors
/// A failed catalog probe or ledger read.
pub(crate) async fn applied_or_empty(
    pool: &crate::sql::Pool,
    ledger: &str,
) -> Result<HashSet<String>, MigrateError> {
    if try_table_exists_here(pool, ledger).await? {
        applied_set_with_ledger(pool, ledger).await
    } else {
        Ok(HashSet::new())
    }
}

/// The SQL `migrate` would run for `all`'s `scope` files under `ledger`:
/// its pending set and reconcile verdicts, read without writing.
/// `owned` tables are left out, as the system chain leaves the project's.
///
/// # Errors
/// As the ledger read, a reconcile `migrate` would refuse, or a render.
pub(crate) async fn preview_pending(
    pool: &crate::sql::Pool,
    dir: &Path,
    all: &[Migration],
    scope: Option<super::MigrationScope>,
    ledger: &str,
    fake_initial: bool,
    owned: &[String],
) -> Result<Vec<MigrationPreview>, MigrateError> {
    let applied = applied_or_empty(pool, ledger).await?;
    let mut out = Vec::new();
    let mut places = RunPlacement::default();
    for mig in pending_migrations(all, &applied) {
        if scope.is_some_and(|s| s != mig.scope) {
            continue;
        }
        let before = prev_snapshot(all, &mig, dir)?;
        let mig = without_tables(&mig, owned);
        // A preview for this database names its physical siblings.
        let placed = places.placed(pool, &[&before, &mig.snapshot]).await?;
        let effective = match reconcile(pool, &mig, &applied, fake_initial, placed.as_ref()).await?
        {
            ReconcileAction::Fake => {
                out.push(faked_preview(&mig, ledger, pool.dialect()));
                continue;
            }
            ReconcileAction::Run => mig,
            ReconcileAction::RunPartial(existing) => without_tables(&mig, &existing),
            ReconcileAction::RunOutside(existing) => outside_tables(&mig, &existing),
            ReconcileAction::RunWithout(made) => made.without(&mig),
        };
        out.push(preview_migration(
            &effective,
            &before,
            pool.dialect(),
            ledger,
            placed.as_ref(),
        )?);
    }
    Ok(out)
}

/// What [`fake_apply_pool`] runs: a ledger row and the tombstones, no DDL.
fn faked_preview(
    mig: &Migration,
    ledger: &str,
    dialect: &dyn crate::sql::Dialect,
) -> MigrationPreview {
    let literal = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let (insert, _) = fake_statements(dialect, ledger, &literal(&mig.name));
    let mut statements = vec![
        "-- its end state is already present: recorded without running its SQL".to_owned(),
        insert,
    ];
    for r in &mig.replaces {
        statements.push(fake_statements(dialect, ledger, &literal(r)).1);
    }
    MigrationPreview {
        name: mig.name.clone(),
        atomic: false,
        statements,
    }
}

/// Every table this migration creates, in order. Unlike
/// [`create_only_tables`] this does **not** require the migration to be
/// purely table-creating — a squash legitimately carries other operations
/// alongside its `CreateTable`s, and it is the created tables that tell us
/// whether the end state is already present.
fn create_table_targets(mig: &Migration) -> Vec<String> {
    use super::diff::SchemaChange as SC;
    mig.forward
        .iter()
        .filter_map(|op| match op {
            Operation::Schema(SC::CreateTable(t) | SC::CreateM2MTable { through: t, .. }) => {
                Some(t.clone())
            }
            _ => None,
        })
        .collect()
}

/// The tables `mig` creates, when the migration does **nothing but** stand
/// those tables up; otherwise `None`.
///
/// "Nothing but" is judged against the real shape a generated initial
/// migration has, which is *not* only `CreateTable`: `makemigrations` emits
/// the table, then its indexes (and any M2M join table) as sibling
/// operations. A media-subsystem initial, for instance, is 4 `CreateTable` +
/// 6 `CreateIndex`. Requiring literal `CreateTable`-purity would reject every
/// real migration and silently disable fake-initial reconciliation — which is
/// exactly what it did before this was fixed.
///
/// So the accepted set is "operations that are part of creating these
/// tables":
/// * `CreateTable`
/// * `CreateIndex` / `CreateM2MTable`, but **only** when they target a table
///   this same migration creates — an index added to a *pre-existing* table
///   is real work that must not be skipped.
///
/// Everything else (a column add, an alter, a drop, a data backfill, a
/// callback) disqualifies the migration, so a genuine side effect is never
/// faked away.
/// The indexes `mig` creates that the database already has, by name.
async fn made_indexes(
    pool: &crate::sql::Pool,
    mig: &Migration,
    placed: Option<&Placed>,
) -> Result<Vec<String>, MigrateError> {
    use super::diff::SchemaChange as SC;
    let mut made = Vec::new();
    let mut schema = None;
    for op in &mig.forward {
        if let Operation::Schema(SC::CreateIndex { name, table, .. }) = op {
            if schema.is_none() {
                schema = Some(
                    super::ensure::creation_schema(pool)
                        .await?
                        .unwrap_or_default(),
                );
            }
            let s = placed
                .and_then(|p| p.schema_of(table))
                .or(schema.as_deref())
                .unwrap_or_default();
            if super::inspectdb::index_exists(pool, s, table, name).await? {
                made.push(name.clone());
            }
        }
    }
    Ok(made)
}

/// The `AlterFkOnDelete` ops of `mig` whose live FK already has that
/// action: the repair step on a database that never needed it.
async fn set_fk_actions(
    pool: &crate::sql::Pool,
    mig: &Migration,
    placed: Option<&Placed>,
) -> Result<Vec<(String, String)>, MigrateError> {
    use super::diff::SchemaChange as SC;
    let mut set = Vec::new();
    for op in &mig.forward {
        let Operation::Schema(SC::AlterFkOnDelete {
            table, column, to, ..
        }) = op
        else {
            continue;
        };
        let at = super::v2::render::TableRef {
            table: table.clone(),
            schema: placed.and_then(|p| p.schema_of(table)).map(str::to_owned),
        };
        let live = super::v2::catalog::read_table(pool, at)
            .await
            .map_err(|e| MigrateError::Validation(e.to_string()))?;
        let has = live.iter().flat_map(|t| &t.fks).any(|f| {
            f.columns == [column.as_str()]
                && super::diff::same_on_delete(Some(&f.on_delete), to.as_deref())
        });
        if has {
            set.push((table.clone(), column.clone()));
        }
    }
    Ok(set)
}

fn create_only_tables(mig: &Migration) -> Option<Vec<String>> {
    use super::diff::SchemaChange as SC;
    let mut tables: Vec<String> = Vec::new();
    let mut targeted: Vec<&str> = Vec::new();
    for op in &mig.forward {
        match op {
            Operation::Schema(SC::CreateTable(t)) => tables.push(t.clone()),
            Operation::Schema(SC::CreateIndex { table, .. }) => targeted.push(table.as_str()),
            Operation::Schema(SC::CreateM2MTable { through, .. }) => tables.push(through.clone()),
            _ => return None,
        }
    }
    if tables.is_empty() {
        return None;
    }
    // Every index must belong to a table this migration itself creates.
    if targeted
        .iter()
        .any(|t| !tables.iter().any(|created| created == t))
    {
        return None;
    }
    Some(tables)
}

/// Create what `mig` creates and the database lacks: missing tables with
/// their indexes, and missing columns of tables already there. One object
/// at a time, so one failure does not block the rest; returns the failures,
/// and the columns that differ from `mig`, which it cannot alter.
async fn converge_regenerated(
    pool: &crate::sql::Pool,
    mig: &Migration,
) -> Result<Vec<String>, MigrateError> {
    use super::diff::SchemaChange as SC;
    let mut groups: Vec<Vec<SC>> = Vec::new();
    let mut drift = Vec::new();
    for op in &mig.forward {
        let Operation::Schema(change) = op else {
            continue;
        };
        let table = match change {
            SC::CreateTable(t) => t,
            SC::CreateM2MTable { through, .. } => through,
            _ => continue,
        };
        if !try_table_exists_here(pool, table).await? {
            let indexes = mig.forward.iter().filter_map(|op| match op {
                Operation::Schema(c @ SC::CreateIndex { table: t, .. }) if t == table => {
                    Some(c.clone())
                }
                _ => None,
            });
            groups.push(std::iter::once(change.clone()).chain(indexes).collect());
            continue;
        }
        let (SC::CreateTable(_), Some(snap)) = (change, mig.snapshot.table(table)) else {
            continue;
        };
        drift.extend(super::ensure::column_drift(pool, snap, &mig.snapshot.indexes).await?);
        let live = super::ensure::live_columns(pool, table).await?;
        groups.extend(
            snap.fields
                .iter()
                .filter(|f| !live.contains(&f.column))
                .map(|f| {
                    vec![SC::AddColumn {
                        table: table.clone(),
                        column: f.column.clone(),
                    }]
                }),
        );
        // A create that already exists is skipped, so every index is offered.
        groups.extend(
            mig.snapshot
                .indexes
                .iter()
                .filter(|i| &i.table == table)
                .map(|i| vec![super::diff::create_index(i)]),
        );
        // Dropping a column loses data, so a leftover one is reported, not dropped.
        for column in live.iter().filter(|c| snap.field(c).is_none()) {
            tracing::warn!(
                target: "rustango::migrate",
                "`{table}.{column}` is not in the framework schema; drop it by hand \
                 if it is NOT NULL with no default, or inserts fail"
            );
        }
    }
    let mut failed = super::ensure::converge_groups(pool, &mig.snapshot, &groups).await?;
    warn_on_index_clash(pool, mig).await?;
    failed.extend(drift);
    Ok(failed)
}

/// An index create that hit an existing name was skipped; warn when that
/// live index is on another table or other columns.
async fn warn_on_index_clash(pool: &crate::sql::Pool, mig: &Migration) -> Result<(), MigrateError> {
    let schema = super::ensure::creation_schema(pool)
        .await?
        .unwrap_or_default();
    for idx in &mig.snapshot.indexes {
        let live = super::inspectdb::index_columns(pool, &schema, &idx.table, &idx.name).await?;
        let Some((table, _)) = live.first() else {
            continue;
        };
        let columns: Vec<&str> = live.iter().map(|(_, c)| c.as_str()).collect();
        if table != &idx.table || columns != idx.columns {
            tracing::warn!(
                target: "rustango::migrate",
                "index `{}` is on `{table}` ({}), not `{}` ({}); drop or rename it by hand",
                idx.name,
                columns.join(", "),
                idx.table,
                idx.columns.join(", "),
            );
        }
    }
    Ok(())
}

/// How many of `tables` exist where this run puts them ([`table_exists`]);
/// a failed probe is an error.
async fn count_existing_tables(
    pool: &crate::sql::Pool,
    tables: &[String],
    placed: Option<&Placed>,
) -> Result<usize, MigrateError> {
    let mut n = 0;
    for t in tables {
        if table_exists(pool, t, placed).await? {
            n += 1;
        }
    }
    Ok(n)
}

/// Whether `table` exists in its placed schema, else in the one this
/// connection writes to.
async fn table_exists(
    pool: &crate::sql::Pool,
    table: &str,
    placed: Option<&Placed>,
) -> Result<bool, sqlx::Error> {
    match placed.and_then(|p| p.schema_of(table)) {
        Some(schema) => try_table_exists_in(pool, schema, table).await,
        None => try_table_exists_here(pool, table).await,
    }
}

/// Does `table` exist **in the schema this connection writes to**?
///
/// Deliberately *not* `SELECT 1 FROM <table>`: an unqualified name resolves
/// through the search path, so in schema-mode multi-tenancy (`search_path =
/// <tenant>, public`) a probe would happily find a same-named table in
/// `public` and conclude the tenant already had one. Reconciliation would then
/// skip creating it and the tenant would silently come up without its tables.
///
/// Each backend is asked about its *current* namespace only:
/// * Postgres — `information_schema.tables` filtered to `current_schema()`
/// * MySQL — filtered to `DATABASE()` (a schema is a database here)
/// * SQLite — `sqlite_master`, which is inherently per-connection
///
/// A failed probe is an error, never "missing".
pub(crate) async fn try_table_exists_here(
    pool: &crate::sql::Pool,
    table: &str,
) -> Result<bool, sqlx::Error> {
    Ok(match pool {
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(pg) => pg_table_exists(pg, None, table).await?,
        #[cfg(feature = "mysql")]
        crate::sql::Pool::Mysql(my) => {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM information_schema.tables \
             WHERE table_schema = DATABASE() AND table_name = ?",
            )
            .bind(table)
            .fetch_one(my)
            .await?
                > 0
        }
        #[cfg(feature = "sqlite")]
        crate::sql::Pool::Sqlite(sq) => {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
            )
            .bind(table)
            .fetch_one(sq)
            .await?
                > 0
        }
    })
}

/// Whether `table` exists in the database (Postgres: schema) `schema`.
#[cfg_attr(
    not(any(feature = "mysql", feature = "postgres")),
    allow(unused_variables, clippy::unused_async)
)]
pub(crate) async fn try_table_exists_in(
    pool: &crate::sql::Pool,
    schema: &str,
    table: &str,
) -> Result<bool, sqlx::Error> {
    Ok(match pool {
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(pg) => pg_table_exists(pg, Some(schema), table).await?,
        #[cfg(feature = "mysql")]
        crate::sql::Pool::Mysql(my) => {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM information_schema.tables \
                 WHERE table_schema = ? AND table_name = ?",
            )
            .bind(schema)
            .bind(table)
            .fetch_one(my)
            .await?
                > 0
        }
        #[cfg(feature = "sqlite")]
        crate::sql::Pool::Sqlite(_) => false,
    })
}

/// Whether a `SELECT` from `table` would find it: views count, and on PG
/// the whole `search_path` does, unlike [`try_table_exists_here`]. A
/// `schema.table` name looks in that schema only.
pub(crate) async fn try_table_resolves(
    pool: &crate::sql::Pool,
    table: &str,
) -> Result<bool, sqlx::Error> {
    #[cfg_attr(
        not(any(feature = "mysql", feature = "sqlite")),
        allow(unused_variables)
    )]
    let (schema, bare) = crate::sql::split_qualified(table);
    Ok(match pool {
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(pg) => {
            sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NOT NULL")
                .bind(crate::sql::quote_qualified(&crate::sql::Postgres, table))
                .fetch_one(pg)
                .await?
        }
        #[cfg(feature = "mysql")]
        crate::sql::Pool::Mysql(my) => {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM information_schema.tables \
                 WHERE table_schema = COALESCE(?, DATABASE()) AND table_name = ?",
            )
            .bind(schema)
            .bind(bare)
            .fetch_one(my)
            .await?
                > 0
        }
        // SQLite resolves names case-insensitively; MySQL's catalog already follows the server.
        #[cfg(feature = "sqlite")]
        crate::sql::Pool::Sqlite(sq) => {
            // An unknown schema is no table, as on PG and MySQL, not an error.
            if let Some(s) = schema {
                let n = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM pragma_database_list WHERE name = ? COLLATE NOCASE",
                )
                .bind(s)
                .fetch_one(sq)
                .await?;
                if n == 0 {
                    return Ok(false);
                }
            }
            let master = match schema {
                Some(s) => format!(
                    "{}.sqlite_master",
                    crate::sql::Dialect::quote_ident(&crate::sql::Sqlite, s)
                ),
                None => "sqlite_master".to_owned(),
            };
            crate::sql::audited::query_scalar::<_, i64>(format!(
                "SELECT COUNT(*) FROM {master} WHERE type IN ('table', 'view') \
                 AND name = ? COLLATE NOCASE"
            ))
            .bind(bare)
            .fetch_one(sq)
            .await?
                > 0
        }
    })
}

/// Whether `schema.table` exists, by name: unlike [`try_table_exists_here`]
/// a missing schema never falls back to the search path.
#[cfg(all(feature = "tenancy", feature = "media", feature = "postgres"))]
pub(crate) async fn try_table_exists_in_schema(
    pg: &crate::sql::PgPool,
    schema: &str,
    table: &str,
) -> Result<bool, sqlx::Error> {
    pg_table_exists(pg, Some(schema), table).await
}

/// Indexed catalog lookup, run per request at sign-in. `None` is
/// `current_schema()` only, never the rest of `search_path`.
#[cfg(feature = "postgres")]
async fn pg_table_exists(
    pg: &crate::sql::PgPool,
    schema: Option<&str>,
    table: &str,
) -> Result<bool, sqlx::Error> {
    let n = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = COALESCE($1::name, current_schema()) AND c.relname = $2 \
         AND c.relkind IN ('r', 'p', 'v', 'f')",
    )
    .bind(schema)
    .bind(table)
    .fetch_one(pg)
    .await?;
    Ok(n > 0)
}

/// The ledger insert and tombstone delete of a fake apply, for `name`: a
/// placeholder when run, a literal when previewed.
fn fake_statements(
    dialect: &dyn crate::sql::Dialect,
    ledger: &str,
    name: &str,
) -> (String, String) {
    let table = dialect.quote_ident(ledger);
    let name_col = dialect.quote_ident("name");
    let conflict_tail = dialect.insert_on_conflict_skip(&[&name_col]);
    (
        format!("INSERT INTO {table} ({name_col}) VALUES ({name}) {conflict_tail}"),
        format!("DELETE FROM {table} WHERE {name_col} = {name}"),
    )
}

/// Record `mig` as applied **without running its `forward` ops**, and
/// tombstone every migration it `replaces`.
///
/// The squash row is inserted *before* the replaced rows are deleted, so a
/// crash midway leaves the ledger over-full (squash + some predecessors)
/// rather than empty — the next run then sees a full/partial state it can
/// report, instead of silently re-running the squash against live tables.
async fn fake_apply_pool(
    pool: &crate::sql::Pool,
    mig: &Migration,
    ledger: &str,
) -> Result<(), MigrateError> {
    // Render both statements before the first `.await` so the
    // `&dyn Dialect` borrow never crosses a suspend point (keeps this
    // future `Send` — see `count_existing_tables`).
    let (insert, delete) = {
        let dialect = pool.dialect();
        fake_statements(dialect, ledger, &dialect.placeholder(1))
    };
    crate::sql::raw_execute_pool(
        &insert,
        vec![crate::core::SqlValue::String(mig.name.clone())],
        pool,
    )
    .await
    .map_err(|e| {
        MigrateError::Validation(format!(
            "fake-apply: ledger insert for `{}` failed: {e}",
            mig.name
        ))
    })?;

    if mig.replaces.is_empty() {
        return Ok(());
    }
    for replaced in &mig.replaces {
        crate::sql::raw_execute_pool(
            &delete,
            vec![crate::core::SqlValue::String(replaced.clone())],
            pool,
        )
        .await
        .map_err(|e| {
            MigrateError::Validation(format!(
                "fake-apply: tombstoning `{replaced}` (replaced by `{}`) failed: {e}",
                mig.name
            ))
        })?;
    }
    Ok(())
}

/// Which migration chain a `migrate --fake` records into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FakeScope {
    /// The project's own migrations.
    Project,
    /// The framework's system chain (`system/migrations/`).
    System,
}

impl FakeScope {
    /// The `(directory, ledger)` this scope records into, from the
    /// project's migrations dir.
    pub(crate) fn resolve(self, dir: &Path) -> (std::path::PathBuf, &'static str) {
        match self {
            Self::Project => (dir.to_path_buf(), LEDGER_TABLE),
            Self::System => (super::make::SystemChain::dir_for(dir), SYSTEM_LEDGER_TABLE),
        }
    }
}

/// `migrate --fake <name>…`: record each of `names`, a file in `dir`, as
/// applied in `ledger` without running it, and clear its unfinished record.
/// `label` names the database in the output.
///
/// # Errors
/// A name not in `dir`, or a ledger write.
pub(crate) async fn fake_cmd<W: std::io::Write>(
    pool: &crate::sql::Pool,
    dir: &Path,
    ledger: &str,
    names: &[String],
    label: &str,
    w: &mut W,
) -> Result<(), MigrateError> {
    file::v1_folder(dir)?;
    let all = file::list_dir(dir)?;
    let migs = names
        .iter()
        .map(|n| {
            all.iter().find(|m| &m.name == n).ok_or_else(|| {
                MigrateError::Validation(format!(
                    "--fake: no migration named `{n}` in {} \
                     (run `showmigrations` to list available names)",
                    dir.display()
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let faked = with_migrate_lock_pool(pool, ledger, async {
        let applied = applied_set_with_ledger(pool, ledger).await?;
        let mut out = Vec::with_capacity(migs.len());
        for mig in migs {
            let new = !applied.contains(&mig.name);
            if new {
                fake_apply_pool(pool, mig, ledger).await?;
            }
            Unfinished::clear(pool, ledger, &mig.name).await?;
            out.push((mig.name.as_str(), new));
        }
        Ok(out)
    })
    .await?;
    for (name, new) in faked {
        if new {
            writeln!(w, "  + faked {name} (no SQL run; ledger row inserted)")?;
        } else {
            writeln!(w, "  · {name} already in ledger — left untouched")?;
        }
    }
    writeln!(
        w,
        "{label}: {} fake row(s) processed. Run `migrate` to apply any actually-pending migrations.",
        names.len()
    )?;
    Ok(())
}

/// Hold the migrate session-scoped advisory lock while `body` runs,
/// then release. Bi-dialect counterpart of [`with_migrate_lock`] —
/// dispatches the lock acquire/release SQL through the pool's dialect.
///
/// Backend-specific bind shapes:
/// - **Postgres** — `pg_advisory_lock($1)` takes an `i64`; we bind
///   [`pg_migrate_lock_key`] (the same key the legacy PgPool runner
///   uses, so the two paths coordinate): one per schema-mode tenant.
/// - **MySQL** — `GET_LOCK` names are server-wide, so the dialect
///   appends a hash of the URL's database to the bound `rustango_migrate_`
///   prefix: one lock per database, like PG advisory locks.
///
/// The lock is held on a connection of its own, outside the pool, until
/// `body` returns. SQLite locks a `-migrate.lock` file beside the database.
///
/// `ledger` is created under the lock before `body` runs.
async fn with_migrate_lock_pool<F, R>(
    pool: &crate::sql::Pool,
    ledger: &str,
    body: F,
) -> Result<R, MigrateError>
where
    F: std::future::Future<Output = Result<R, MigrateError>>,
{
    hold_migrate_lock(
        pool,
        &LockScope::Session,
        Box::pin(async {
            create_ledger_locked(pool, ledger).await?;
            body.await
        }),
    )
    .await
}

/// Proof the caller holds the migrate lock; only [`with_migrate_lock_held`]
/// mints one, so the `*_locked` runners can't run unlocked.
#[derive(Clone, Copy)]
pub(crate) struct LockHeld(());

/// Run `body` under one migrate lock. Locks don't nest across pooled
/// connections, so `body` must call the `LockHeld` runners, not re-lock.
pub(crate) async fn with_migrate_lock_held<F, Fut, R>(
    pool: &crate::sql::Pool,
    body: F,
) -> Result<R, MigrateError>
where
    F: FnOnce(LockHeld) -> Fut,
    Fut: std::future::Future<Output = Result<R, MigrateError>>,
{
    hold_migrate_lock(
        pool,
        &LockScope::Session,
        crate::migrate::boxed(|| body(LockHeld(()))),
    )
    .await
}

/// The migrate lock for the engine v2 runner: the same key, so v1 and v2
/// runs exclude each other. It mints no [`LockHeld`]: v2 runs no v1 chain.
pub(crate) async fn with_migrate_lock_held_v2<F, Fut, R>(
    pool: &crate::sql::Pool,
    scope: &LockScope,
    body: F,
) -> Result<R, MigrateError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<R, MigrateError>>,
{
    hold_migrate_lock(pool, scope, crate::migrate::boxed(|| body())).await
}

/// Which lock a run takes (6.6). Built from the target, never from the
/// pool's session: one pool serving several schemas still locks each apart.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum LockScope {
    /// The pool's database (MySQL: its URL's), and on PG the schema its
    /// DDL lands in (as engine v1).
    #[default]
    Session,
    /// A schema-mode tenant: PG keys on the schema, as v1's
    /// [`lock_key_for_schema`] does for that schema.
    #[cfg_attr(not(all(feature = "tenancy", feature = "postgres")), allow(dead_code))]
    Schema(String),
    /// The fleet run, in the registry: orchestrators exclude each other
    /// while per-target runs take their own locks inside it.
    Fleet,
}

/// The PG advisory key of `scope`, for a scope that names it.
#[cfg(feature = "postgres")]
pub(crate) fn lock_key_of(scope: &LockScope) -> Option<i64> {
    match scope {
        LockScope::Session => None,
        LockScope::Schema(s) => Some(lock_key_for_schema(Some(s))),
        LockScope::Fleet => Some(lock_key_for_schema(Some(FLEET_LOCK))),
    }
}

/// The fleet lock's name in the schema key space: no schema is named so.
#[cfg(feature = "postgres")]
const FLEET_LOCK: &str = "\u{0}rustango_fleet";

tokio::task_local! {
    /// Set while this task holds the migrate lock.
    static LOCK_HELD: ();
    /// How long migrates in this task wait for the lock; unset waits forever.
    static LOCK_TIMEOUT: std::time::Duration;
}

/// Run `fut` with migrates that give up waiting for another run's lock after
/// `timeout`, with [`MigrateError::LockTimeout`]. In-memory SQLite takes no lock, so it never times out.
pub async fn with_lock_timeout<F: std::future::Future>(
    timeout: std::time::Duration,
    fut: F,
) -> F::Output {
    LOCK_TIMEOUT.scope(timeout, fut).await
}

/// The [`with_lock_timeout`] this task runs under, if any.
pub(crate) fn lock_timeout_in_scope() -> Option<std::time::Duration> {
    LOCK_TIMEOUT.try_with(|d| *d).ok()
}

/// The database a MySQL lock is named for: the URL's, never the session's,
/// so pools without one cannot all share a single lock.
#[cfg(feature = "mysql")]
fn mysql_lock_database(opts: &sqlx::mysql::MySqlConnectOptions) -> Result<String, MigrateError> {
    opts.get_database().map(str::to_owned).ok_or_else(|| {
        MigrateError::Validation(
            "the MySQL URL names no database: the migrate lock and the ledger need one".into(),
        )
    })
}

/// MySQL `GET_LOCK`: 1 taken, 0 held elsewhere, NULL a server-side error.
#[cfg_attr(not(feature = "mysql"), allow(dead_code))]
fn mysql_lock_taken(got: Option<i64>) -> Result<bool, sqlx::Error> {
    got.map(|n| n == 1).ok_or_else(|| {
        sqlx::Error::Protocol("GET_LOCK returned NULL: the server could not take the lock".into())
    })
}

/// A second lock from the task holding it would wait on itself forever.
fn refuse_nested_lock() -> Result<(), MigrateError> {
    if LOCK_HELD.try_with(|()| ()).is_ok() {
        return Err(MigrateError::Validation(
            "migrate called while this task holds the migrate lock; \
             run it after the outer migrate returns"
                .into(),
        ));
    }
    Ok(())
}

/// `body` is boxed: inline, every caller's future carried it and migrate
/// overflowed a 2 MiB stack in debug builds.
async fn hold_migrate_lock<F, R>(
    pool: &crate::sql::Pool,
    scope: &LockScope,
    body: std::pin::Pin<Box<F>>,
) -> Result<R, MigrateError>
where
    F: std::future::Future<Output = Result<R, MigrateError>>,
{
    // The fleet lock wraps per-target runs, which take their own locks.
    if *scope == LockScope::Fleet {
        return hold_lock_session(pool, scope, body).await;
    }
    refuse_nested_lock()?;
    hold_lock_session(
        pool,
        scope,
        crate::migrate::boxed(|| LOCK_HELD.scope((), body)),
    )
    .await
}

/// How often a held lock's session is checked while its run goes on.
#[cfg(any(feature = "postgres", feature = "mysql"))]
const LOCK_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// The refusal of a run whose lock went while it ran.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn lock_lost() -> MigrateError {
    MigrateError::LockLost(
        "the migrate lock's session ended mid-run, so another run may start; this run stopped"
            .into(),
    )
}

/// How long a lock check, the release or the close waits for its answer:
/// a silent path (no reset) would otherwise hold the run for TCP's hours.
#[cfg(any(feature = "postgres", feature = "mysql"))]
const LOCK_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A run under a held lock: its result, and whether the lock's session
/// still answered at the end (a silent one is dropped, not released).
#[cfg(any(feature = "postgres", feature = "mysql"))]
struct HeldRun<R> {
    result: Result<R, MigrateError>,
    answers: bool,
}

/// `body`, stopped once `held` says `conn` no longer holds the lock, or
/// gives no answer within `timeout`.
///
/// A check in flight when `body` ends runs to its reply: dropped mid-query,
/// it left the session out of step and the release misread it as lost.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn while_held<C, F, R>(
    conn: &mut C,
    mut body: std::pin::Pin<Box<F>>,
    every: std::time::Duration,
    timeout: std::time::Duration,
    held: impl for<'c> Fn(&'c mut C) -> TryLock<'c>,
) -> HeldRun<R>
where
    F: std::future::Future<Output = Result<R, MigrateError>>,
{
    loop {
        tokio::select! {
            biased;
            r = &mut body => return HeldRun { result: r, answers: true },
            () = tokio::time::sleep(every) => {}
        }
        let mut check = held(conn);
        let deadline = tokio::time::Instant::now() + timeout;
        let alive = tokio::select! {
            biased;
            r = &mut body => {
                // The release after this confirms the lock.
                let answers = tokio::time::timeout_at(deadline, check).await.is_ok();
                return HeldRun { result: r, answers };
            }
            alive = tokio::time::timeout_at(deadline, &mut check) => alive,
        };
        match alive {
            Ok(Ok(true)) => {}
            Ok(_) => {
                return HeldRun {
                    result: Err(lock_lost()),
                    answers: true,
                }
            }
            Err(_) => {
                return HeldRun {
                    result: Err(lock_lost()),
                    answers: false,
                }
            }
        }
    }
}

/// The release's answer, if the session still answers in time.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn bounded_release<T, E>(
    answers: bool,
    release: impl std::future::Future<Output = Result<T, E>>,
) -> Option<T> {
    if !answers {
        return None;
    }
    tokio::time::timeout(LOCK_CHECK_TIMEOUT, release)
        .await
        .ok()?
        .ok()
}

/// A run's result once its lock was released: a lock not held at the end
/// was lost on the way, so even a success is not trusted.
#[cfg(any(feature = "postgres", feature = "mysql"))]
fn after_release<R>(result: Result<R, MigrateError>, released: bool) -> Result<R, MigrateError> {
    match result {
        Ok(_) if !released => Err(lock_lost()),
        other => other,
    }
}

/// Take `scope`'s lock on its own session, run `body`, release.
async fn hold_lock_session<F, R>(
    pool: &crate::sql::Pool,
    scope: &LockScope,
    body: std::pin::Pin<Box<F>>,
) -> Result<R, MigrateError>
where
    F: std::future::Future<Output = Result<R, MigrateError>>,
{
    let dialect = pool.dialect();
    let (Some(acquire), Some(release)) = (
        dialect.acquire_session_lock_sql(),
        dialect.release_session_lock_sql(),
    ) else {
        return body.await;
    };
    match pool {
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(pg) => {
            let opts = pg.connect_options();
            let connect_timeout = pg.options().get_acquire_timeout();
            let key = match lock_key_of(scope) {
                Some(key) => key,
                None => pg_migrate_lock_key(pg).await?,
            };
            let mut conn =
                LockSession::<sqlx::PgConnection>::connect(&opts, connect_timeout).await?;
            let pid = crate::migrate::boxed(|| pg_lock_session(&mut conn, pg)).await?;
            let mut held = LockSession::wait_on(conn, |conn| {
                let sql = acquire.clone();
                Box::pin(async move {
                    crate::sql::audited::query_scalar::<_, bool>(sql)
                        .bind(key)
                        .fetch_one(&mut *conn)
                        .await
                })
            })
            .await?;
            // A pooler the pid probe missed: the lock went to another backend.
            let ours =
                tokio::time::timeout(LOCK_CHECK_TIMEOUT, pg_lock_held(held.conn(), key, pid)).await;
            if !matches!(ours, Ok(Ok(true))) {
                let unlock = crate::sql::audited::query_scalar::<_, bool>(release.clone())
                    .bind(key)
                    .fetch_one(held.conn());
                let _ = crate::migrate::boxed(|| bounded_release(ours.is_ok(), unlock)).await;
                held.close(ours.is_ok()).await;
                return match ours {
                    Ok(Err(e)) => Err(e.into()),
                    _ => Err(MigrateError::TransactionPooler),
                };
            }
            // Boxed, like `body`: these futures sit in every migrate's stack.
            let run = crate::migrate::boxed(|| {
                while_held(
                    held.conn(),
                    body,
                    LOCK_CHECK_EVERY,
                    LOCK_CHECK_TIMEOUT,
                    |conn| pg_lock_held(conn, key, pid),
                )
            })
            .await;
            // A failed release means the session, and so the lock, went mid-run.
            let unlock = crate::sql::audited::query_scalar::<_, bool>(release)
                .bind(key)
                .fetch_one(held.conn());
            let released = crate::migrate::boxed(|| bounded_release(run.answers, unlock)).await;
            held.close(run.answers).await;
            after_release(run.result, released == Some(true))
        }
        #[cfg(feature = "mysql")]
        crate::sql::Pool::Mysql(my) => {
            let name = if *scope == LockScope::Fleet {
                "rustango_fleet_"
            } else {
                "rustango_migrate_"
            };
            let opts = my.connect_options();
            let database = mysql_lock_database(&opts)?;
            let connect_timeout = my.options().get_acquire_timeout();
            let mut held =
                LockSession::<sqlx::MySqlConnection>::wait(&opts, connect_timeout, |conn| {
                    let (sql, database) = (acquire.clone(), database.clone());
                    Box::pin(async move {
                        let got: Option<i64> = crate::sql::audited::query_scalar(sql)
                            .bind(name)
                            .bind(database)
                            .fetch_one(&mut *conn)
                            .await?;
                        mysql_lock_taken(got)
                    })
                })
                .await?;
            // The 2 s check keeps the session busy; a silent client's ends in a minute.
            Box::pin(sqlx::query(crate::sql::mysql::LOCK_SESSION_IDLE_SQL).execute(held.conn()))
                .await?;
            let check = crate::sql::mysql::session_lock_held_sql();
            // Boxed, like `body`: these futures sit in every migrate's stack.
            let run = crate::migrate::boxed(|| {
                while_held(
                    held.conn(),
                    body,
                    LOCK_CHECK_EVERY,
                    LOCK_CHECK_TIMEOUT,
                    |conn| {
                        let (sql, database) = (check.clone(), database.clone());
                        Box::pin(async move {
                            let held: Option<i64> = crate::sql::audited::query_scalar(sql)
                                .bind(name)
                                .bind(database)
                                .fetch_one(&mut *conn)
                                .await?;
                            Ok(held == Some(1))
                        })
                    },
                )
            })
            .await;
            // 1: released; 0 or NULL: another session had it, or nobody.
            let unlock = crate::sql::audited::query_scalar::<_, Option<i64>>(release)
                .bind(name)
                .bind(&database)
                .fetch_one(held.conn());
            let released = crate::migrate::boxed(|| bounded_release(run.answers, unlock)).await;
            held.close(run.answers).await;
            after_release(run.result, released == Some(Some(1)))
        }
        #[cfg(feature = "sqlite")]
        crate::sql::Pool::Sqlite(sq) => {
            let suffix = if *scope == LockScope::Fleet {
                SQLITE_FLEET_LOCK
            } else {
                SQLITE_MIGRATE_LOCK
            };
            let Some(opts) = sqlite_lock_options(sq, suffix).await? else {
                return body.await;
            };
            let connect_timeout = sq.options().get_acquire_timeout();
            let held =
                LockSession::<sqlx::SqliteConnection>::wait(&opts, connect_timeout, |conn| {
                    let sql = acquire.clone();
                    Box::pin(async move {
                        // SQLITE_BUSY in any of its extended codes.
                        let busy = |e: &sqlx::Error| {
                            e.as_database_error()
                                .and_then(|d| d.code()?.parse::<i32>().ok())
                                .is_some_and(|c| c & 0xff == 5)
                        };
                        match crate::sql::audited::query(sql).execute(&mut *conn).await {
                            Ok(_) => Ok(true),
                            Err(e) if busy(&e) => Ok(false),
                            Err(e) => Err(e),
                        }
                    })
                })
                .await;
            // A directory or file that refuses the lock file, as a read-only one does.
            let held = match held {
                Ok(held) => held,
                Err(MigrateError::Driver(e)) => {
                    tracing::warn!(
                        target: "rustango::migrate",
                        "migrating without the SQLite migrate lock: {e}"
                    );
                    return body.await;
                }
                Err(e) => return Err(e),
            };
            let mut guard = SqliteLockGuard {
                held: Some(held),
                pool: sq.clone(),
                release: release.to_string(),
            };
            let result = body.await;
            guard.release().await;
            result
        }
    }
}

/// The SQLite migrate lock while its body runs. A body dropped mid-statement
/// leaves that statement running on the pool's worker thread (SQLite runs
/// in-process), so the lock waits for the pool to go idle before it goes:
/// a next run must not start until a late write of the dropped one lands.
#[cfg(feature = "sqlite")]
struct SqliteLockGuard {
    held: Option<LockSession<sqlx::SqliteConnection>>,
    pool: crate::sql::SqlitePool,
    release: String,
}

#[cfg(feature = "sqlite")]
impl SqliteLockGuard {
    /// How long a dropped run may hold the lock for its last statement: the
    /// pool's busy timeout, plus the time to return the connection.
    const DRAIN: std::time::Duration = std::time::Duration::from_secs(10);

    async fn release(&mut self) {
        if let Some(held) = self.held.take() {
            Self::unlock(held, &self.release).await;
        }
    }

    async fn unlock(mut held: LockSession<sqlx::SqliteConnection>, release: &str) {
        let _ = crate::sql::audited::query(release.to_owned())
            .execute(held.conn())
            .await;
        held.close(true).await;
    }
}

#[cfg(feature = "sqlite")]
impl Drop for SqliteLockGuard {
    fn drop(&mut self) {
        let Some(held) = self.held.take() else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (pool, release) = (self.pool.clone(), std::mem::take(&mut self.release));
        rt.spawn(async move {
            // A connection goes back to the pool only after its worker ran
            // every queued statement, the dropped one included.
            let until = std::time::Instant::now() + Self::DRAIN;
            while pool.num_idle() < pool.size() as usize
                && !pool.is_closed()
                && std::time::Instant::now() < until
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Self::unlock(held, &release).await;
        });
    }
}

/// The SQLite lock files' suffixes, one per [`LockScope`] kind.
const SQLITE_MIGRATE_LOCK: &str = "migrate";
const SQLITE_FLEET_LOCK: &str = "fleet";
/// The beat file beside a SQLite database.
const SQLITE_BEAT_SUFFIX: &str = "-rgo-beat";

fn sqlite_lock_file(db: &str, suffix: &str) -> String {
    format!("{db}-{suffix}.lock")
}

/// Every file a migrate run may leave beside the SQLite database `db`: the
/// lock files (each a database, so with its journal) and the beat. A
/// dropped database takes them too.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
pub(crate) fn sqlite_side_files(db: &std::path::Path) -> Vec<std::path::PathBuf> {
    let db = db.to_string_lossy();
    let mut out = vec![std::path::PathBuf::from(format!(
        "{db}{SQLITE_BEAT_SUFFIX}"
    ))];
    for suffix in [SQLITE_MIGRATE_LOCK, SQLITE_FLEET_LOCK] {
        let lock = sqlite_lock_file(&db, suffix);
        for extra in ["", "-journal", "-wal", "-shm"] {
            out.push(std::path::PathBuf::from(format!("{lock}{extra}")));
        }
    }
    out
}

/// The migrate lock of a file database: a write transaction on a file
/// beside it, which every process on the file sees and a crash releases.
/// `None` in memory, which one process owns.
#[cfg(feature = "sqlite")]
async fn sqlite_lock_options(
    sq: &crate::sql::SqlitePool,
    suffix: &str,
) -> Result<Option<sqlx::sqlite::SqliteConnectOptions>, MigrateError> {
    let file: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(sq)
            .await?;
    if file.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(sqlite_lock_file(&file, suffix))
            .create_if_missing(true)
            .busy_timeout(std::time::Duration::ZERO),
    ))
}

/// SQLite: the file next to the database a migrate run touches every beat.
/// Its unit holds SQLite's one write lock for its whole run, so the ledger
/// beat waits behind it; this beat never does. `None` off SQLite or in memory.
pub(crate) async fn sqlite_beat_file(pool: &crate::sql::Pool) -> Option<std::path::PathBuf> {
    #[cfg(feature = "sqlite")]
    #[allow(irrefutable_let_patterns)] // Pool has one variant in SQLite-only builds.
    if let crate::sql::Pool::Sqlite(sq) = pool {
        let file: Option<String> =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(sq)
                .await
                .ok();
        return file
            .filter(|f| !f.is_empty())
            .map(|f| std::path::PathBuf::from(format!("{f}{SQLITE_BEAT_SUFFIX}")));
    }
    let _ = pool;
    None
}

/// Write the beat: now, in milliseconds since the epoch. Written aside and
/// renamed over, so a reader never sees a half-written file.
pub(crate) fn sqlite_beat(path: &std::path::Path) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, chrono::Utc::now().timestamp_millis().to_string())?;
    std::fs::rename(&tmp, path)
}

/// How old the last beat in `path` is; `None` when there is none.
pub(crate) fn sqlite_beat_age(path: &std::path::Path) -> Option<std::time::Duration> {
    let ms: i64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    let age = chrono::Utc::now().timestamp_millis().saturating_sub(ms);
    Some(std::time::Duration::from_millis(
        u64::try_from(age).unwrap_or(0),
    ))
}

/// The migrate lock's own connection, outside the pool, so a pool of one
/// still runs the body. Dropping it, as a cancelled run does, releases the lock.
struct LockSession<C: sqlx::Connection>(C);

type TryLock<'c> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, sqlx::Error>> + Send + 'c>>;

impl<C: sqlx::Connection> LockSession<C> {
    /// Poll `try_lock` until it takes the lock. A waiting run holds no pool
    /// connection, so the holder's body can borrow one.
    /// The connect gives up after the pool's own acquire timeout.
    #[cfg_attr(not(any(feature = "mysql", feature = "sqlite")), allow(dead_code))]
    async fn wait<F>(
        opts: &C::Options,
        connect_timeout: std::time::Duration,
        try_lock: F,
    ) -> Result<Self, MigrateError>
    where
        F: for<'c> Fn(&'c mut C) -> TryLock<'c>,
    {
        Self::wait_on(Self::connect(opts, connect_timeout).await?, try_lock).await
    }

    /// A connection of the lock's own, outside the pool.
    async fn connect(
        opts: &C::Options,
        connect_timeout: std::time::Duration,
    ) -> Result<C, MigrateError> {
        use sqlx::ConnectOptions as _;
        Ok(tokio::time::timeout(connect_timeout, opts.connect())
            .await
            .map_err(|_| sqlx::Error::PoolTimedOut)??)
    }

    /// [`Self::wait`] on a connection already open.
    async fn wait_on<F>(mut conn: C, try_lock: F) -> Result<Self, MigrateError>
    where
        F: for<'c> Fn(&'c mut C) -> TryLock<'c>,
    {
        use std::hash::{BuildHasher as _, Hasher as _};
        use std::time::{Duration, Instant};
        let limit = lock_timeout_in_scope();
        let start = Instant::now();
        let mut pause = Duration::from_millis(10);
        let mut logged = false;
        loop {
            if try_lock(&mut conn).await? {
                return Ok(Self(conn));
            }
            if !std::mem::replace(&mut logged, true) {
                tracing::info!(target: "rustango::migrate", "waiting for another run's migrate lock");
            }
            // Jitter, so waiters started together don't retry in step.
            let rand = std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish();
            let sleep = pause / 2 + pause.mul_f64((rand % 1000) as f64 / 2000.0);
            if let Some(limit) = limit.filter(|l| start.elapsed() + sleep > *l) {
                return Err(MigrateError::LockTimeout(limit));
            }
            tokio::time::sleep(sleep).await;
            pause = (pause * 2).min(Duration::from_millis(500));
        }
    }

    fn conn(&mut self) -> &mut C {
        &mut self.0
    }

    /// Close it, bounded; a session that went silent is only dropped.
    async fn close(self, answers: bool) {
        if answers {
            let _ = tokio::time::timeout(LOCK_CLOSE_TIMEOUT, self.0.close()).await;
        }
    }
}

/// The lock as the server sees it: backend `pid`, this session's, holds `key`.
#[cfg(feature = "postgres")]
fn pg_lock_held(conn: &mut sqlx::PgConnection, key: i64, pid: i32) -> TryLock<'_> {
    Box::pin(async move {
        crate::sql::audited::query_scalar::<_, bool>(crate::sql::postgres::session_lock_held_sql())
            .bind(key)
            .bind(pid)
            .fetch_one(&mut *conn)
            .await
    })
}

/// How long closing a lock's session may take: past it, it is dropped.
const LOCK_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The lock session's backend pid, refused behind a transaction-mode pooler
/// (PgBouncer): a pool connection asked while this one is idle gets the same
/// backend there, never on a direct one. Then the server's TCP keepalive,
/// so a client gone silent frees the lock in about a minute.
#[cfg(feature = "postgres")]
async fn pg_lock_session(
    conn: &mut sqlx::PgConnection,
    pool: &crate::sql::PgPool,
) -> Result<i32, MigrateError> {
    const PID: &str = "SELECT pg_backend_pid()";
    let pid: i32 = sqlx::query_scalar(PID).fetch_one(&mut *conn).await?;
    // The run's own pool: no connection beyond those the run opens anyway.
    let theirs: i32 = sqlx::query_scalar(PID).fetch_one(pool).await?;
    if theirs == pid {
        return Err(MigrateError::TransactionPooler);
    }
    // Best effort: a server without TCP keepalive support keeps its default.
    let _ = sqlx::raw_sql(crate::sql::postgres::SESSION_KEEPALIVE_SQL)
        .execute(&mut *conn)
        .await;
    Ok(pid)
}

/// One schema op rendered for the runner.
struct Step<'a> {
    batch: super::diff::RenderedBatch,
    /// SQLite's retry for an AddColumn on a table with rows.
    retry: Option<super::ensure::FilledTableRetry>,
    /// Live FKs on a column to drop by catalog name before the step.
    #[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
    drop_fks: Option<ColumnRef>,
    /// A key change the FKs on or to its column refuse: they drop first and
    /// come back as the catalog had them.
    #[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
    move_fks: Option<Box<MoveFks>>,
    /// A dropped single-column UNIQUE, found by name in the catalog.
    #[cfg_attr(not(feature = "mysql"), allow(dead_code))]
    drop_unique: Option<ColumnRef>,
    /// Composite FKs to drop, found in the catalog by their columns.
    #[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
    drop_composite_fks: Vec<CompositeFkRef>,
    /// A MySQL index drop, which the FKs it serves refuse (1553). Boxed: `Step`
    /// sits in every migrate future, near a debug test thread's 2 MiB stack.
    index_fks: Option<Box<IndexFks>>,
    /// The column whose FK the step adds back before the migration ends.
    readded_now: Option<(String, String)>,
    /// Where its catalog lookups and drops name a table: the run's schema
    /// (PG), not `search_path`'s pick, and the migration's placed tables.
    #[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
    at: At<'a>,
}

/// The FKs a MySQL index drop must take off first, found in the catalog:
/// the one on the index's first column, and the composite FKs no other index
/// serves. They come back right after the drop, under the names at the op,
/// so a later alter or rename of the column finds them.
struct IndexFks {
    table: String,
    index: String,
    /// The table's columns at the op, with their FK to re-add. A column
    /// missing here goes away later, or an earlier op already defers its
    /// FK's re-add, so its FK just drops; `None` if the whole table goes.
    columns: Option<Vec<(String, Option<String>)>>,
    /// The table's composite FKs at the op as `(name, columns, re-add)`;
    /// one missing here just drops; `None` if the whole table goes.
    composites: Option<Vec<(String, Vec<String>, String)>>,
}

/// The indexes on `table` that start with `column` once `earlier` ran on
/// `before`: its own, less those dropped, plus those created.
fn leading_indexes_at<'a>(
    before: &'a SchemaSnapshot,
    earlier: &'a [Operation],
    table: &str,
    column: &str,
) -> Vec<&'a str> {
    indexes_at(before, earlier, table)
        .into_iter()
        .filter(|(_, cs)| cs.first().is_some_and(|c| c == column))
        .map(|(name, _)| name)
        .collect()
}

/// The declared indexes on `table` with their columns once `earlier` ran on `before`.
fn indexes_at<'a>(
    before: &'a SchemaSnapshot,
    earlier: &'a [Operation],
    table: &str,
) -> Vec<(&'a str, &'a [String])> {
    use super::SchemaChange as SC;
    let mut out: Vec<(&str, &[String])> = before
        .indexes
        .iter()
        .filter(|i| i.table == table)
        .map(|i| (i.name.as_str(), i.columns.as_slice()))
        .collect();
    for op in earlier {
        match op {
            Operation::Schema(SC::DropIndex { name, .. }) => out.retain(|(n, _)| n != name),
            Operation::Schema(SC::CreateIndex {
                name,
                table: t,
                columns,
                ..
            }) if t == table => out.push((name, columns)),
            _ => {}
        }
    }
    out
}

/// Whether an earlier op of the migration defers `table.column`'s FK
/// (re-)add, which a re-add at the DropIndex would then duplicate (1826).
fn fk_deferred_earlier(table: &str, column: &str, earlier: &[Operation]) -> bool {
    use super::SchemaChange as SC;
    earlier.iter().any(|op| match op {
        Operation::Schema(SC::CreateTable(t)) => t == table,
        Operation::Schema(
            SC::AddColumn {
                table: t,
                column: c,
            }
            | SC::AlterColumnType {
                table: t,
                column: c,
                ..
            }
            | SC::AlterColumnMaxLength {
                table: t,
                column: c,
                ..
            }
            | SC::AlterFkOnDelete {
                table: t,
                column: c,
                ..
            }
            | SC::RenameColumn {
                table: t,
                new_column: c,
                ..
            }
            | SC::AlterColumnUnique {
                table: t,
                column: c,
                unique: false,
            },
        ) => t == table && c == column,
        _ => false,
    })
}

/// What happens to the FK on an index's first column.
enum FkFate<'a> {
    /// No FK in the schema: leave a live one alone.
    Keep,
    /// Its column or table goes away later.
    Drop,
    Readd(&'a str),
}

impl IndexFks {
    /// For dropping `index` on `table`, `ops[at_op]`.
    fn at(
        table: &str,
        index: &str,
        ops: &[Operation],
        at_op: Option<usize>,
        after: &SchemaSnapshot,
        dialect: &dyn crate::sql::Dialect,
        within: At<'_>,
    ) -> Result<Self, MigrateError> {
        let (earlier, later) = at_op.map_or((&[][..], &[][..]), |i| (&ops[..i], &ops[i + 1..]));
        // Only a later DropTable means the table goes; any other failure to
        // build its shape at the op is an error, not a reason to drop FKs.
        let (columns, composites) = if dropped_later(table, later) {
            (None, None)
        } else {
            let (at, _) = super::rebuild::snapshot_at(table, later, after)
                .map_err(MigrateError::Validation)?;
            let at = at.table(table);
            let mut columns = at
                .map(|t| super::diff::column_fks(t, dialect, within))
                .transpose()
                .map_err(MigrateError::Validation)?;
            if let Some(cs) = &mut columns {
                cs.retain(|(c, fk)| fk.is_none() || !fk_deferred_earlier(table, c, earlier));
            }
            let composites = at.map(|t| {
                super::diff::composite_fks(t, dialect, within)
                    .into_iter()
                    .map(|(cf, sql)| (cf.name.clone(), cf.from.clone(), sql))
                    .collect()
            });
            (columns, composites)
        };
        Ok(Self {
            table: table.to_owned(),
            index: index.to_owned(),
            columns,
            composites,
        })
    }

    /// The drops of the live composite FKs `live` only the index serves, then
    /// the re-adds of those still declared, found by name, else by columns in
    /// order; an undeclared one stays.
    fn plan_composites(
        &self,
        live: &[(String, Vec<String>)],
        dialect: &dyn crate::sql::Dialect,
        at: At<'_>,
    ) -> (Vec<String>, Vec<String>) {
        let (mut drops, mut readds) = (Vec::new(), Vec::new());
        for (name, columns) in live {
            let readd = match &self.composites {
                None => None,
                Some(cs) => {
                    let named =
                        |n: &str| *name == n || *name == ddl::fk_constraint_name(&self.table, n);
                    let found = cs
                        .iter()
                        .find(|(n, _, _)| named(n))
                        .or_else(|| cs.iter().find(|(_, c, _)| c == columns));
                    match found {
                        Some((_, _, sql)) => Some(sql.clone()),
                        None => continue,
                    }
                }
            };
            drops.extend(dialect.drop_foreign_key_sql(at.table(&self.table), name));
            readds.extend(readd);
        }
        (drops, readds)
    }

    fn fate(&self, column: &str) -> FkFate<'_> {
        let found = self
            .columns
            .as_ref()
            .and_then(|cs| cs.iter().find(|(c, _)| c == column));
        match found {
            None => FkFate::Drop,
            Some((_, None)) => FkFate::Keep,
            Some((_, Some(sql))) => FkFate::Readd(sql),
        }
    }

    /// The drops of the live FKs `names` on `column`, then the re-add of the
    /// declared one, which also comes back if a failed run lost it.
    fn plan(
        &self,
        column: &str,
        names: &[String],
        dialect: &dyn crate::sql::Dialect,
        at: At<'_>,
    ) -> (Vec<String>, Option<String>) {
        let fate = self.fate(column);
        if matches!(fate, FkFate::Keep) {
            return (Vec::new(), None);
        }
        let drops = names
            .iter()
            .filter_map(|n| dialect.drop_foreign_key_sql(at.table(&self.table), n))
            .collect();
        match fate {
            FkFate::Readd(sql) => (drops, Some(sql.to_owned())),
            _ => (drops, None),
        }
    }
}

/// Whether a later op drops `table`, under whatever name it has by then.
fn dropped_later(table: &str, later: &[Operation]) -> bool {
    use super::SchemaChange as SC;
    let mut name = table.to_owned();
    for op in later {
        match op {
            Operation::Schema(SC::RenameTable { old_name, new_name }) if *old_name == name => {
                name.clone_from(new_name);
            }
            Operation::Schema(SC::DropTable(t)) if *t == name => return true,
            _ => {}
        }
    }
    false
}

/// Whether a later op renames `table` away.
fn renamed_later(table: &str, later: &[Operation]) -> bool {
    later.iter().any(|op| {
        matches!(op, Operation::Schema(super::SchemaChange::RenameTable { old_name, .. }) if old_name == table)
    })
}

/// A column whose FKs or UNIQUE the runner finds by name in the catalog:
/// a dropped column's FKs, which MySQL keeps (1828), one being
/// replaced, or an index under an altered column.
#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
struct ColumnRef {
    table: String,
    column: String,
    /// Declared indexes that stay.
    keep: Vec<String>,
}

/// A composite FK a step drops. Apply finds it in the catalog by its columns
/// and target: an older migration named it bare, and a table rename keeps
/// its name.
#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
struct CompositeFkRef {
    table: String,
    name: String,
    /// Its columns and target at the op; `None` if no snapshot or earlier op has it.
    declared: Option<DeclaredFk>,
    /// Indexes the snapshot or an earlier op declares on its table: not the FK's own.
    declared_indexes: Vec<String>,
    /// An earlier key change may have moved it off, to stay off.
    moved: bool,
}

/// A composite FK's columns, in key order, and the table it references.
#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
struct DeclaredFk {
    columns: Vec<String>,
    to: String,
}

/// One live FK, as the catalog describes it.
#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
struct CatalogFk {
    name: String,
    fk: DeclaredFk,
}

#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
impl CatalogFk {
    /// Group the catalog's `(name, column, referenced table)` rows, in key order.
    fn from_rows(rows: Vec<(String, String, String)>) -> Vec<Self> {
        let mut out: Vec<Self> = Vec::new();
        for (name, column, to) in rows {
            match out.last_mut() {
                Some(f) if f.name == name => f.fk.columns.push(column),
                _ => out.push(Self {
                    name,
                    fk: DeclaredFk {
                        columns: vec![column],
                        to,
                    },
                }),
            }
        }
        out
    }
}

#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
impl CompositeFkRef {
    /// `table.name` as `earlier`, run on `before`, leaves it.
    fn at(table: &str, name: &str, before: &SchemaSnapshot, earlier: &[Operation]) -> Self {
        use super::SchemaChange as SC;
        let added = earlier
            .iter()
            .enumerate()
            .rev()
            .find_map(|(j, op)| match op {
                Operation::Schema(SC::AddCompositeFk {
                    table: t,
                    name: n,
                    to,
                    from,
                    ..
                }) if n == name && super::rebuild::name_at_end(t, &earlier[j + 1..]) == table => {
                    let rest = &earlier[j + 1..];
                    Some(DeclaredFk {
                        columns: super::rebuild::columns_at_end(t, from, rest),
                        to: super::rebuild::name_at_end(to, rest),
                    })
                }
                _ => None,
            });
        let start = earlier
            .iter()
            .rev()
            .fold(table.to_owned(), |t, op| match op {
                Operation::Schema(SC::RenameTable { old_name, new_name }) if *new_name == t => {
                    old_name.clone()
                }
                _ => t,
            });
        let declared = added.or_else(|| {
            let cf = before.table(&start)?.composite_fk(name)?;
            Some(DeclaredFk {
                columns: super::rebuild::columns_at_end(&start, &cf.from, earlier),
                to: super::rebuild::name_at_end(&cf.to, earlier),
            })
        });
        let declared_indexes = before
            .indexes
            .iter()
            .filter(|i| i.table == start || i.table == table)
            .map(|i| i.name.clone())
            .chain(earlier.iter().filter_map(|op| match op {
                Operation::Schema(SC::CreateIndex { name, table: t, .. })
                    if t == table || *t == start =>
                {
                    Some(name.clone())
                }
                _ => None,
            }))
            .collect();
        Self {
            table: table.to_owned(),
            name: name.to_owned(),
            declared,
            declared_indexes,
            moved: false,
        }
    }

    /// Whether an op before `ops[at]` retypes, resizes or renames a column of
    /// it or of its target with a [`MoveFks`], which moved it off.
    fn moved_by(
        &self,
        ops: &[Operation],
        at: usize,
        after: &SchemaSnapshot,
        dialect: &dyn crate::sql::Dialect,
    ) -> bool {
        use super::SchemaChange as SC;
        let earlier = &ops[..at];
        earlier.iter().enumerate().any(|(i, op)| match op {
            Operation::Schema(
                SC::AlterColumnType { table, column, .. }
                | SC::AlterColumnMaxLength { table, column, .. }
                | SC::RenameColumn {
                    table,
                    new_column: column,
                    ..
                },
            ) if !is_rename(op) || rename_moves_fks(ops, i, after, dialect) => {
                let rest = &earlier[i + 1..];
                let t = super::rebuild::name_at_end(table, rest);
                let c = super::rebuild::columns_at_end(table, std::slice::from_ref(column), rest);
                match &self.declared {
                    Some(d) => (t == self.table && d.columns.contains(&c[0])) || t == d.to,
                    None => t == self.table,
                }
            }
            _ => false,
        })
    }

    /// The live FKs it is, of those on its table: the ones on its columns and
    /// target, the one its name gives first.
    ///
    /// # Errors
    /// Several such FKs, none under its name: dropping all could take a declared one.
    fn live_names(&self, live: Vec<CatalogFk>) -> Result<Vec<String>, String> {
        let usual = self.usual_name();
        let named = |f: &CatalogFk| f.name == self.name || f.name == usual;
        let found: Vec<CatalogFk> = match &self.declared {
            Some(d) => live.into_iter().filter(|f| f.fk == *d).collect(),
            None => live.into_iter().filter(|f| named(f)).collect(),
        };
        if found.len() > 1 && !found.iter().any(named) {
            let names: Vec<&str> = found.iter().map(|f| f.name.as_str()).collect();
            return Err(format!(
                "cannot drop composite FK `{}.{}`: the live FKs {} all match it and none is \
                 named `{}` or `{usual}`; drop the right one by hand",
                self.table,
                self.name,
                names.join(", "),
                self.name,
            ));
        }
        let any_named = found.iter().any(named);
        Ok(found
            .into_iter()
            .filter(|f| !any_named || named(f))
            .map(|f| f.name)
            .collect())
    }

    /// The name apply usually finds, for a preview.
    fn usual_name(&self) -> String {
        ddl::fk_constraint_name(&self.table, &self.name)
    }
}

/// Render `change`, one of `ops`, which together move the schema from
/// `before` to `after`.
fn render_step<'a>(
    change: &super::SchemaChange,
    ops: &[Operation],
    before: &SchemaSnapshot,
    after: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    within: At<'a>,
    empty: &EmptyTables,
) -> Result<Step<'a>, MigrateError> {
    use super::SchemaChange as SC;
    // The ops after `change`, which is borrowed from `ops`.
    let at_op = ops
        .iter()
        .position(|op| matches!(op, Operation::Schema(c) if std::ptr::eq(c, change)));
    let later = at_op.map_or(&[][..], |i| &ops[i + 1..]);
    let earlier = at_op.map_or(&[][..], |i| &ops[..i]);
    // Dropped by the name the catalog has, not rendered by its usual one.
    let mut drop_composite_fks: Vec<CompositeFkRef> = match change {
        SC::DropCompositeFk { table, name } if dialect.foreign_key_columns_sql().is_some() => {
            let mut fk = CompositeFkRef::at(table, name, before, earlier);
            fk.moved = at_op.is_some_and(|at| fk.moved_by(ops, at, after, dialect));
            vec![fk]
        }
        _ => Vec::new(),
    };
    // Its FK is deferred past the later renames, so it takes their names.
    let ended = match change {
        SC::AddCompositeFk {
            table,
            name,
            to,
            from,
            on,
        } if !dialect.alters_by_rebuild() => Some(SC::AddCompositeFk {
            table: super::rebuild::name_at_end(table, later),
            name: name.clone(),
            to: super::rebuild::name_at_end(to, later),
            from: super::rebuild::columns_at_end(table, from, later),
            on: super::rebuild::columns_at_end(to, on, later),
        }),
        _ => None,
    };
    let changes = if drop_composite_fks.is_empty() {
        std::slice::from_ref(ended.as_ref().unwrap_or(change))
    } else {
        &[]
    };
    // MySQL: one MODIFY per column per alter, at the op `restate` picks.
    let restate = match at_op {
        Some(at) => restate(ops, at, after, dialect).map_err(MigrateError::Validation)?,
        None => Restate::Own,
    };
    let (end_snap, run) = match &restate {
        Restate::Own => (None, super::diff::RunModify::Own),
        Restate::Skip {
            table,
            column,
            snap,
        } => (Some(snap), super::diff::RunModify::Skip(table, column)),
        Restate::Emit {
            snap,
            not_null,
            fill_after,
        } => (
            Some(snap),
            super::diff::RunModify::Emit {
                not_null: *not_null,
                fill_after: *fill_after,
            },
        ),
    };
    let render = |snap: &SchemaSnapshot| {
        super::diff::render_changes_split_step(
            changes,
            end_snap.unwrap_or(snap),
            dialect,
            within,
            empty.holds(change),
            run,
        )
    };
    let retry = super::ensure::filled_table_retry(dialect, after, changes, render)
        .transpose()
        .map_err(MigrateError::Validation)?;
    // The changes SQLite makes by rebuilding the table.
    let rebuilt = match change {
        SC::DropColumn { table, .. }
        | SC::AlterFkOnDelete { table, .. }
        | SC::AlterColumnType { table, .. }
        | SC::AlterColumnNullable { table, .. }
        | SC::AlterColumnDefault { table, .. }
        | SC::AlterColumnMaxLength { table, .. }
        | SC::AlterColumnUnique { table, .. }
        | SC::AddCheckConstraint { table, .. }
        | SC::DropCheckConstraint { table, .. }
        | SC::AddCompositeFk { table, .. }
        | SC::DropCompositeFk { table, .. } => Some(table.as_str()),
        _ => None,
    };
    // The changes MySQL makes by restating the whole column.
    let modified = match change {
        SC::AlterColumnType { table, .. }
        | SC::AlterColumnNullable { table, .. }
        | SC::AlterColumnDefault { table, .. }
        | SC::AlterColumnMaxLength { table, .. }
        | SC::AlterColumnUnique { table, .. }
        | SC::AlterColumnComment { table, .. } => Some(table.as_str()),
        _ => None,
    };
    let reshaped = match change {
        // Every backend looks up their FK or declared indexes by table name.
        SC::AlterFkOnDelete { table, .. }
        | SC::AlterColumnUnique {
            table,
            unique: false,
            ..
        } => Some(table.as_str()),
        // Before a later rename (an unapply's), `after` has it under another name.
        SC::AddColumn { table, .. } | SC::CreateTable(table)
            if after.table(table).is_none() && renamed_later(table, later) =>
        {
            Some(table.as_str())
        }
        _ if dialect.alters_by_rebuild() => rebuilt,
        // A retype renders, and moves its FKs, by the names at this op.
        SC::AlterColumnType { table, .. } if dialect.moved_foreign_keys_sql(&[]).is_some() => {
            Some(table.as_str())
        }
        _ => modified.filter(|_| dialect.modifies_whole_column()),
    };
    // Both take the table's shape at this op, not at the end.
    let (at, renamed) = match reshaped {
        Some(table) if later.iter().any(|op| touches_table(op, table)) => {
            let (at, renamed) = super::rebuild::snapshot_at(table, later, after)
                .map_err(MigrateError::Validation)?;
            (Some(at), renamed)
        }
        _ => (None, false),
    };
    let snap = at.as_ref().unwrap_or(after);
    let at_column = |table: &str, column: &str| ColumnRef {
        table: table.to_owned(),
        column: column.to_owned(),
        keep: super::diff::declared_indexes(snap, table),
    };
    let has_fk = |table: &str, column: &str| {
        snap.table(table)
            .and_then(|t| t.field(column))
            .is_some_and(|f| f.fk.is_some())
    };
    // A rename keeps the FK's old name, so its managed FK comes back under the new one,
    // with the names at the end, once the column's last rename ran. Its other FKs move
    // with it, as the catalog has them.
    let renamed_fk = match renamed_fk_column(change, later, after, dialect) {
        Some((end, column)) => super::diff::column_fk_sql(after, &end, &column, dialect, within)
            .map_err(MigrateError::Validation)?,
        None => None,
    };
    let drop_fks = match change {
        SC::DropColumn { table, column } | SC::AlterFkOnDelete { table, column, .. } => {
            Some(at_column(table, column))
        }
        _ => readds_fk(change, dialect)
            .filter(|(table, column)| has_fk(table, column))
            .map(|(table, column)| at_column(table, column)),
    };
    // MySQL's MODIFY refuses the column's FKs and composite ones to it, and a
    // retype every one to it; a PG retype all, unless the types still compare.
    let singles = match change {
        SC::AlterColumnType { .. } if dialect.modifies_whole_column() => Some(Singles::All),
        SC::AlterColumnMaxLength { .. } if dialect.modifies_whole_column() => Some(Singles::Own),
        SC::AlterColumnType { from, to, .. } if !super::diff::pg_retype_keeps_fks(from, to) => {
            Some(Singles::All)
        }
        _ => None,
    };
    let move_fks = match change {
        SC::RenameColumn {
            table, old_column, ..
        } if at_op.is_some_and(|at| rename_moves_fks(ops, at, after, dialect)) => at_op.map(|at| {
            Box::new(MoveFks::new(
                table,
                old_column,
                Singles::Own,
                ops,
                at,
                before,
                after,
                dialect,
            ))
        }),
        SC::AlterColumnType { table, column, .. }
        | SC::AlterColumnMaxLength { table, column, .. } => singles
            .filter(|_| dialect.moved_foreign_keys_sql(&[]).is_some())
            .zip(at_op)
            .map(|(singles, at)| {
                Box::new(MoveFks::new(
                    table, column, singles, ops, at, before, after, dialect,
                ))
            }),
        _ => None,
    };
    let drop_unique = match change {
        SC::AlterColumnUnique {
            table,
            column,
            unique: false,
        } => Some(at_column(table, column)),
        _ => None,
    };
    let index_fks = match change {
        SC::DropIndex { name, table } if dialect.sole_leading_column_sql().is_some() => {
            Some(Box::new(IndexFks::at(
                table, name, ops, at_op, after, dialect, within,
            )?))
        }
        _ => None,
    };
    let mut batch = render(snap).map_err(MigrateError::Validation)?;
    if let Some(at) = at_op.filter(|_| dialect.check_blocks_column_rename()) {
        let hoisted = hoisted_check_drops(ops);
        if hoisted.iter().any(|(_, drop)| *drop == at) {
            batch = super::diff::render_changes_split_in_schema(&[], snap, dialect, within)
                .map_err(MigrateError::Validation)?;
        }
        if let SC::RenameColumn { table, .. } = change {
            let drops: Vec<SC> = hoisted
                .iter()
                .filter(|(rename, _)| *rename == at)
                .filter_map(|(_, drop)| match &ops[*drop] {
                    Operation::Schema(SC::DropCheckConstraint { name, .. }) => {
                        Some(SC::DropCheckConstraint {
                            name: name.clone(),
                            table: table.clone(),
                        })
                    }
                    _ => None,
                })
                .collect();
            let mut first =
                super::diff::render_changes_split_in_schema(&drops, snap, dialect, within)
                    .map_err(MigrateError::Validation)?;
            first.immediate.append(&mut batch.immediate);
            batch.immediate = first.immediate;
        }
    }
    if let Some(at) = at_op.filter(|_| dialect.sole_leading_column_sql().is_some()) {
        let hoisted = hoisted_composite_drops(ops);
        // Its drop runs at the index drop instead.
        if hoisted.iter().any(|(_, drop)| *drop == at) {
            batch = super::diff::render_changes_split_in_schema(&[], snap, dialect, within)
                .map_err(MigrateError::Validation)?;
            drop_composite_fks.clear();
        }
        if let SC::DropIndex { table, .. } = change {
            drop_composite_fks.extend(hoisted.iter().filter(|(index, _)| *index == at).filter_map(
                |(_, drop)| match &ops[*drop] {
                    Operation::Schema(SC::DropCompositeFk { name, .. }) => {
                        Some(CompositeFkRef::at(table, name, before, earlier))
                    }
                    _ => None,
                },
            ));
        }
    }
    if let Some(sql) = renamed_fk {
        batch.deferred_fks.push(sql);
    }
    // The FK it re-adds, whose column a later rename takes off and re-adds.
    let column_renamed = !dialect.inline_fks_in_create_table()
        && readds_fk(change, dialect).is_some_and(|(table, column)| {
            super::rebuild::columns_at_end(table, &[column.to_owned()], later)[0] != column
        });
    let readded =
        readds_fk(change, dialect).filter(|_| renamed && !column_renamed && drop_fks.is_some());
    // On MySQL, unless a later op re-adds it, it waits for the end under the end
    // names: re-added now, it could precede a later retype of its key (3780).
    let at_end = readded
        .filter(|_| dialect.modifies_whole_column())
        .filter(|(t, c)| !fk_readded_later(t, c, later, dialect));
    let readded_now = readded
        .filter(|_| at_end.is_none())
        .map(|(t, c)| (t.to_owned(), c.to_owned()));
    let mut end_fks = Vec::new();
    if let Some((table, column)) = at_end {
        let own = super::diff::column_fk_sql(snap, table, column, dialect, within)
            .map_err(MigrateError::Validation)?;
        batch.deferred_fks.retain(|sql| Some(sql) != own.as_ref());
        let end = super::rebuild::name_at_end(table, later);
        let end_column = super::rebuild::columns_at_end(table, &[column.to_owned()], later);
        end_fks.extend(
            super::diff::column_fk_sql(after, &end, &end_column[0], dialect, within)
                .map_err(MigrateError::Validation)?,
        );
    }
    // The column's last rename adds it back at the end, under the end names;
    // a re-add here could precede a later retype of its key (MySQL error 3780).
    if let Some((table, column)) = readds_fk(change, dialect).filter(|_| column_renamed) {
        let own = super::diff::column_fk_sql(snap, table, column, dialect, within)
            .map_err(MigrateError::Validation)?;
        batch.deferred_fks.retain(|sql| Some(sql) != own.as_ref());
    }
    // A retype then a resize of one FK column: the last one adds it back (error 1826 twice).
    let readded_by_later = readds_fk(change, dialect)
        .filter(|_| !renamed && !matches!(change, SC::AlterFkOnDelete { .. }))
        .filter(|(table, column)| fk_readded_later(table, column, later, dialect));
    if let Some((table, column)) = readded_by_later {
        let own = super::diff::column_fk_sql(snap, table, column, dialect, within)
            .map_err(MigrateError::Validation)?;
        batch.deferred_fks.retain(|sql| Some(sql) != own.as_ref());
    }
    // The step's catalog replay brings its own FK back, not the snapshot.
    if let Some(mv) = &move_fks {
        for s in std::iter::once(snap).chain(end_snap) {
            let own = super::diff::column_fk_sql(s, &mv.table, &mv.column, dialect, within)
                .map_err(MigrateError::Validation)?;
            batch.deferred_fks.retain(|sql| Some(sql) != own.as_ref());
        }
    }
    // Its other FKs carry the names at this op, which a later table rename keeps.
    if renamed {
        let fks = std::mem::take(&mut batch.deferred_fks);
        batch.immediate.extend(fks);
    }
    batch.deferred_fks.extend(end_fks);
    // A junction column takes a widened pk's width before its FK comes back.
    let widens =
        |mv: &&Box<MoveFks>| mv.singles == Singles::All && dialect.fk_needs_same_int_width();
    if let Some(mv) = move_fks.as_ref().filter(widens) {
        let (end, end_column) = mv.at_end(&mv.table, &mv.column);
        for (t, c) in referencing_columns(after, &end, &end_column) {
            if !fk_comes_back_elsewhere(&t, &c, ops, at_op, dialect) {
                batch
                    .deferred_fks
                    .extend(super::diff::junction_modify_sql(after, &t, &c, dialect));
            }
        }
    }
    // A rebuild already leaves every column the later ops drop.
    batch.rebuild = batch.rebuild.map(|r| {
        let dropped: Vec<&str> = later
            .iter()
            .filter_map(|op| match op {
                Operation::Schema(super::SchemaChange::DropColumn { table, column })
                    if table == r.table() =>
                {
                    Some(column.as_str())
                }
                _ => None,
            })
            .collect();
        dropped.into_iter().fold(r, |r, c| r.dropping(c))
    });
    Ok(Step {
        batch,
        retry,
        drop_fks,
        move_fks,
        drop_unique,
        drop_composite_fks,
        index_fks,
        readded_now,
        at: within,
    })
}

/// The tables a migration's NOT NULL AddColumns with no default go to that
/// hold no rows when it starts, so the column needs no value.
#[derive(Default)]
struct EmptyTables(Vec<String>);

impl EmptyTables {
    /// Probe `pool` for the tables of `ops`, which move the schema to `after`;
    /// a placed table where `at` puts it.
    async fn probe(
        pool: &crate::sql::Pool,
        ops: &[Operation],
        after: &SchemaSnapshot,
        at: At<'_>,
    ) -> Self {
        use super::SchemaChange as SC;
        let mut out: Vec<String> = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            let Operation::Schema(SC::AddColumn { table, column }) = op else {
                continue;
            };
            let unfilled = after
                .table(table)
                .and_then(|t| t.field(column))
                .is_some_and(|f| !f.nullable && f.default.is_none() && !f.primary_key);
            // An earlier op may fill the table, or put another one under its name.
            let moved = ops[..i].iter().any(|op| match op {
                Operation::Schema(SC::CreateTable(t) | SC::RenameTable { new_name: t, .. }) => {
                    t == table
                }
                Operation::Schema(_) => false,
                Operation::Data(_) | Operation::Callback(_) => true,
            });
            if !unfilled || moved || out.contains(table) {
                continue;
            }
            // A failed probe counts as rows, so the render refuses as before.
            if super::ensure::has_no_values(pool, at.placed_only().table(table), None)
                .await
                .unwrap_or(false)
            {
                out.push(table.clone());
            }
        }
        Self(out)
    }

    fn holds(&self, change: &super::SchemaChange) -> bool {
        matches!(change, super::SchemaChange::AddColumn { table, .. } if self.0.contains(table))
    }
}

/// The steps of `ops`' schema ops, rendered before any runs: a refusal after
/// MySQL or a non-atomic run committed the first ones left them applied.
struct Rendered<'a>(std::vec::IntoIter<Step<'a>>);

impl<'a> Rendered<'a> {
    /// The next schema op's step.
    fn next_step(&mut self) -> Step<'a> {
        self.0.next().expect("one step per schema op")
    }
}

fn render_steps<'a>(
    ops: &[Operation],
    before: &SchemaSnapshot,
    after: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
    at: At<'a>,
    empty: &EmptyTables,
) -> Result<Rendered<'a>, MigrateError> {
    let steps: Result<Vec<Step<'a>>, MigrateError> = ops
        .iter()
        .filter_map(|op| match op {
            Operation::Schema(change) => {
                Some(render_step(change, ops, before, after, dialect, at, empty))
            }
            _ => None,
        })
        .collect();
    Ok(Rendered(steps?.into_iter()))
}

/// Which op of a run of same-column alters writes their one MySQL `MODIFY`.
/// Every op of a run renders against `snap`, the table as the run leaves it.
enum Restate {
    /// Not in a run: the op renders as it always did.
    Own,
    /// Writes it; `not_null` when the run turns the column NOT NULL,
    /// `fill_after` when it retypes it too.
    Emit {
        snap: SchemaSnapshot,
        not_null: bool,
        fill_after: bool,
    },
    /// Another op of the run writes it for `(table, column)`.
    Skip {
        table: String,
        column: String,
        snap: SchemaSnapshot,
    },
}

/// The run of alters around `ops[at]` that one MySQL `MODIFY` carries: a
/// copy each. The retype writes it, so it runs under the FK drops a retype needs.
fn restate(
    ops: &[Operation],
    at: usize,
    after: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> Result<Restate, String> {
    use super::SchemaChange as SC;
    fn column_of(op: &Operation) -> Option<(&str, &str)> {
        match op {
            Operation::Schema(
                SC::AlterColumnType { table, column, .. }
                | SC::AlterColumnNullable { table, column, .. }
                | SC::AlterColumnDefault { table, column, .. }
                | SC::AlterColumnMaxLength { table, column, .. }
                | SC::AlterColumnUnique { table, column, .. }
                | SC::AlterColumnComment { table, column, .. },
            ) => Some((table.as_str(), column.as_str())),
            _ => None,
        }
    }
    let Some(key) = column_of(&ops[at]).filter(|_| dialect.modifies_whole_column()) else {
        return Ok(Restate::Own);
    };
    let start = ops[..at]
        .iter()
        .rposition(|op| column_of(op) != Some(key))
        .map_or(0, |i| i + 1);
    let end = ops[at..]
        .iter()
        .position(|op| column_of(op) != Some(key))
        .map_or(ops.len(), |i| at + i);
    let (table, column) = key;
    // The column as the run leaves it, under the names at this op.
    let rest = &ops[end..];
    let snap = if rest.iter().any(|op| touches_table(op, table)) {
        super::rebuild::snapshot_at(table, rest, after)?.0
    } else {
        after.clone()
    };
    let field = snap.table(table).and_then(|t| t.field(column));
    let is = |i: usize, want: fn(&SC) -> bool| matches!(&ops[i], Operation::Schema(c) if want(c));
    // A UNIQUE change writes no MODIFY; a sized TEXT-to-TEXT retype writes none.
    let writes = |i: &usize| match &ops[*i] {
        Operation::Schema(SC::AlterColumnUnique { .. }) => false,
        Operation::Schema(SC::AlterColumnType { from, to, .. }) => {
            !field.is_some_and(|f| super::diff::sized_type_noop(from, to, f, dialect))
        }
        _ => true,
    };
    let writers: Vec<usize> = (start..end).filter(writes).collect();
    if writers.len() < 2 {
        return Ok(Restate::Own);
    }
    let retype = |c: &SC| matches!(c, SC::AlterColumnType { .. });
    let resize = |c: &SC| matches!(c, SC::AlterColumnMaxLength { .. });
    let emitter = writers
        .iter()
        .find(|i| is(**i, retype))
        .or_else(|| writers.iter().find(|i| is(**i, resize)))
        .unwrap_or(&writers[0]);
    if *emitter != at {
        return Ok(Restate::Skip {
            table: table.to_owned(),
            column: column.to_owned(),
            snap,
        });
    }
    let not_null = (start..end).any(|i| {
        is(i, |c| {
            matches!(
                c,
                SC::AlterColumnNullable {
                    nullable: false,
                    ..
                }
            )
        })
    });
    let resized = writers.iter().any(|i| is(*i, retype) || is(*i, resize));
    Ok(Restate::Emit {
        not_null,
        fill_after: not_null && resized,
        snap,
    })
}

/// Whether `op` renames a table or column.
fn is_rename(op: &Operation) -> bool {
    use super::SchemaChange as SC;
    matches!(
        op,
        Operation::Schema(SC::RenameTable { .. } | SC::RenameColumn { .. })
    )
}

/// Which single-column FKs a [`MoveFks`] moves; composite ones always move.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Singles {
    All,
    /// The column's own; MySQL's resize leaves those referencing it.
    Own,
}

/// A column whose live FKs come off before its step and back, as the
/// catalog had them, at the migration's end. Boxed in [`Step`].
#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
struct MoveFks {
    table: String,
    column: String,
    singles: Singles,
    /// The migration's later renames and drops, for the names at the end.
    later: Vec<Operation>,
    /// The composite FK each later `DropCompositeFk` of `later` drops, by index.
    dropped_fks: Vec<(usize, CompositeFkRef)>,
    /// FKs a later op adds back itself from the snapshot, as `(column, referenced
    /// column)` under the names at the end.
    back: Vec<((String, String), (String, String))>,
}

#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
impl MoveFks {
    /// `table.column`'s move at `ops[at]`, which takes `before` to `after`.
    #[allow(clippy::too_many_arguments)]
    fn new(
        table: &str,
        column: &str,
        singles: Singles,
        ops: &[Operation],
        at: usize,
        before: &SchemaSnapshot,
        after: &SchemaSnapshot,
        dialect: &dyn crate::sql::Dialect,
    ) -> Self {
        use super::SchemaChange as SC;
        let later = &ops[at + 1..];
        let mut mv = Self {
            table: table.to_owned(),
            column: column.to_owned(),
            singles,
            later: Vec::new(),
            dropped_fks: Vec::new(),
            back: Vec::new(),
        };
        // A rename moves the FKs it renames the column of, so it is among the names.
        if is_rename(&ops[at]) {
            mv.later.push(ops[at].clone());
        }
        for (k, op) in ops.iter().enumerate().skip(at + 1) {
            match op {
                Operation::Schema(SC::DropCompositeFk { table, name }) => {
                    let fk = CompositeFkRef::at(table, name, before, &ops[..k]);
                    mv.dropped_fks.push((mv.later.len(), fk));
                }
                Operation::Schema(SC::DropTable(_) | SC::DropColumn { .. }) => {}
                _ if is_rename(op) => {}
                _ => continue,
            }
            mv.later.push(op.clone());
        }
        let own = mv.at_end(table, column);
        let own_fk = super::diff::column_fk_target(after, &own.0, &own.1, dialect)
            .map(|target| (own.clone(), target));
        let refs = referencing_columns(after, &own.0, &own.1)
            .into_iter()
            .map(|col| (col, own.clone()));
        mv.back = own_fk
            .into_iter()
            .chain(refs)
            // A rename's managed FK is re-added from the snapshot, under the new name.
            .filter(|((t, c), _)| {
                is_rename(&ops[at]) || fk_comes_back_elsewhere(t, c, later, None, dialect)
            })
            .collect();
        mv
    }

    /// `table.column` under the names at the end.
    fn at_end(&self, table: &str, column: &str) -> (String, String) {
        let c = super::rebuild::columns_at_end(table, &[column.to_owned()], &self.later).remove(0);
        (super::rebuild::name_at_end(table, &self.later), c)
    }

    /// Whether a later op drops `table` or one of its `columns`.
    fn dropped_later(&self, table: &str, columns: &[String]) -> bool {
        use super::SchemaChange as SC;
        self.later.iter().enumerate().any(|(i, op)| {
            let before = &self.later[..i];
            let t = super::rebuild::name_at_end(table, before);
            match op {
                Operation::Schema(SC::DropTable(dropped)) => *dropped == t,
                Operation::Schema(SC::DropColumn {
                    table: dropped,
                    column,
                }) => {
                    *dropped == t
                        && super::rebuild::columns_at_end(table, columns, before).contains(column)
                }
                _ => false,
            }
        })
    }

    /// Whether a later `DropCompositeFk` drops `fk`: by its name or, as apply
    /// finds it, by its columns and target at that op.
    fn fk_dropped_later(&self, fk: &LiveFk) -> bool {
        fk.schema.is_none()
            && self.dropped_fks.iter().any(|(i, d)| {
                let before = &self.later[..*i];
                let named = fk.name == d.name || fk.name == d.usual_name();
                let shape = DeclaredFk {
                    columns: super::rebuild::columns_at_end(&fk.table, &fk.columns, before),
                    to: super::rebuild::name_at_end(&fk.to, before),
                };
                super::rebuild::name_at_end(&fk.table, before) == d.table
                    && (named || d.declared.as_ref() == Some(&shape))
            })
    }

    /// The drops of the catalog's `rows` this moves, and the statements adding
    /// them back as they were: in their own schema, under the names at the end.
    /// Not one a later op drops or adds back itself.
    fn plan(
        &self,
        rows: Vec<LiveFkRow>,
        dialect: &dyn crate::sql::Dialect,
        within: At<'_>,
    ) -> (Vec<String>, Vec<String>) {
        use crate::sql::TableTarget;
        let (mut drops, mut readds) = (Vec::new(), Vec::new());
        let mut back = self.back.clone();
        for mut fk in LiveFk::from_rows(rows) {
            // A table the run places in a sibling is the run's own: it takes
            // the migration's renames and drops, and `target` qualifies it.
            let placed = |nsp: &mut Option<String>, table: &str| {
                if nsp.is_some()
                    && nsp.as_deref() == within.placed().and_then(|p| p.schema_of(table))
                {
                    *nsp = None;
                }
            };
            placed(&mut fk.schema, &fk.table);
            placed(&mut fk.to_schema, &fk.to);
            let single = fk.columns.len() == 1;
            let own = single
                && fk.schema.is_none()
                && fk.table == self.table
                && fk.columns[0] == self.column;
            let moves = !single || own || self.singles == Singles::All;
            if !moves {
                continue;
            }
            let at = |nsp: &Option<String>, table: &str| match nsp {
                Some(nsp) => TableTarget::in_schema(Some(nsp), table).quoted(dialect),
                None => within.table(table).quoted(dialect),
            };
            let drop_target = match &fk.schema {
                Some(nsp) => TableTarget::in_schema(Some(nsp), &fk.table),
                None => within.table(&fk.table),
            };
            drops.extend(dialect.drop_foreign_key_sql(drop_target, &fk.name));
            // Only the migrating schema's tables take its renames and drops.
            let local = |nsp: &Option<String>, table: &str, columns: &[String]| match nsp {
                Some(_) => (table.to_owned(), columns.to_vec(), false),
                None => (
                    super::rebuild::name_at_end(table, &self.later),
                    super::rebuild::columns_at_end(table, columns, &self.later),
                    self.dropped_later(table, columns),
                ),
            };
            let (table, columns, gone) = local(&fk.schema, &fk.table, &fk.columns);
            let set_columns = match &fk.schema {
                Some(_) => fk.delete_set_columns.clone(),
                None => {
                    super::rebuild::columns_at_end(&fk.table, &fk.delete_set_columns, &self.later)
                }
            };
            let (to, to_columns, to_gone) = local(&fk.to_schema, &fk.to, &fk.to_columns);
            // The snapshot's re-add stands in for one live FK per column.
            let end = (
                (table.clone(), columns[0].clone()),
                (to.clone(), to_columns[0].clone()),
            );
            let back = single
                && fk.schema.is_none()
                && fk.to_schema.is_none()
                && back
                    .iter()
                    .position(|b| *b == end)
                    .map(|i| back.swap_remove(i))
                    .is_some();
            if gone || to_gone || back || self.fk_dropped_later(&fk) {
                continue;
            }
            let cols = |cs: &[String]| {
                cs.iter()
                    .map(|c| dialect.quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let on_delete = rule(&fk.on_delete);
            let set_columns = match on_delete {
                "SET NULL" | "SET DEFAULT" if !set_columns.is_empty() => {
                    format!(" ({})", cols(&set_columns))
                }
                _ => String::new(),
            };
            readds.push(format!(
                "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}){} ON DELETE {}{} ON UPDATE {}{}",
                at(&fk.schema, &table),
                dialect.quote_ident(&fk.name),
                cols(&columns),
                match &fk.to_schema {
                    Some(_) => at(&fk.to_schema, &to),
                    None => within.fk(dialect, &to),
                },
                cols(&to_columns),
                fk.matching,
                on_delete,
                set_columns,
                rule(&fk.on_update),
                fk.options,
            ));
        }
        (drops, readds)
    }
}

/// A referential action from the catalog, as SQL; anything else is the default.
fn rule(r: &str) -> &'static str {
    match r {
        "CASCADE" => "CASCADE",
        "SET NULL" => "SET NULL",
        "RESTRICT" => "RESTRICT",
        "SET DEFAULT" => "SET DEFAULT",
        _ => "NO ACTION",
    }
}

/// The catalog's trailing FK options, rebuilt from the ones known.
fn clauses(options: &str) -> String {
    let deferral = if options.contains(" INITIALLY DEFERRED") {
        " DEFERRABLE INITIALLY DEFERRED"
    } else if options.contains(" DEFERRABLE") {
        " DEFERRABLE"
    } else {
        ""
    };
    // A NOT ENFORCED FK is never validated, so it takes no NOT VALID.
    let valid = if options.contains(" NOT ENFORCED") {
        " NOT ENFORCED"
    } else if options.contains(" NOT VALID") {
        " NOT VALID"
    } else {
        ""
    };
    format!("{deferral}{valid}")
}

/// A [`crate::sql::Dialect::moved_foreign_keys_sql`] row.
type LiveFkRow = (
    Option<String>,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);

/// One live FK, as the catalog describes it.
#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
struct LiveFk {
    schema: Option<String>,
    table: String,
    name: String,
    columns: Vec<String>,
    to_schema: Option<String>,
    to: String,
    to_columns: Vec<String>,
    on_delete: String,
    on_update: String,
    /// The `MATCH` clause, before the actions.
    matching: &'static str,
    /// What follows the actions: `DEFERRABLE`, `NOT VALID`, `NOT ENFORCED`.
    options: String,
    /// The columns of `ON DELETE SET NULL (..)` / `SET DEFAULT (..)` (PG 15+).
    delete_set_columns: Vec<String>,
}

#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
impl LiveFk {
    /// Group the catalog's rows, one per column in key order, by constraint.
    fn from_rows(rows: Vec<LiveFkRow>) -> Vec<Self> {
        let mut out: Vec<Self> = Vec::new();
        for (
            schema,
            table,
            name,
            column,
            to_schema,
            to,
            to_column,
            del,
            upd,
            matching,
            options,
            set_columns,
        ) in rows
        {
            match out.last_mut() {
                Some(fk) if fk.schema == schema && fk.table == table && fk.name == name => {
                    fk.columns.push(column);
                    fk.to_columns.push(to_column);
                }
                _ => out.push(Self {
                    schema,
                    table,
                    name,
                    columns: vec![column],
                    to_schema,
                    to,
                    to_columns: vec![to_column],
                    on_delete: del,
                    on_update: upd,
                    matching: if matching == " MATCH FULL" {
                        " MATCH FULL"
                    } else {
                        ""
                    },
                    options: clauses(&options),
                    delete_set_columns: set_columns
                        .and_then(|j| serde_json::from_str(&j).ok())
                        .unwrap_or_default(),
                }),
            }
        }
        out
    }
}

/// Live FKs a MySQL `MODIFY` dropped and the migration has not added back.
/// DDL commits as it runs, so if it stops first, dropping this logs the
/// statements that restore them.
#[derive(Default)]
struct DroppedFks(std::collections::VecDeque<String>);

#[cfg_attr(not(any(feature = "mysql", feature = "postgres")), allow(dead_code))]
impl DroppedFks {
    fn push(&mut self, sql: String) {
        self.0.push_back(sql);
    }

    /// The next re-add to run; [`Self::restored`] once it ran.
    fn next(&self) -> Option<String> {
        self.0.front().cloned()
    }

    fn restored(&mut self) {
        self.0.pop_front();
    }
}

impl Drop for DroppedFks {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            let restore: Vec<&str> = self.0.iter().map(String::as_str).collect();
            tracing::error!(
                target: "rustango::migrate",
                restore = %restore.join(";\n"),
                "the migration stopped with {} foreign keys dropped; run the statements in `restore` to add them back",
                restore.len(),
            );
        }
    }
}

/// The column whose live FK `change` drops and adds back from the snapshot:
/// ON DELETE everywhere, and a MySQL UNIQUE drop, which its index refuses
/// (1553). A retype or resize moves it with [`MoveFks`] instead.
fn readds_fk<'a>(
    change: &'a super::SchemaChange,
    dialect: &dyn crate::sql::Dialect,
) -> Option<(&'a str, &'a str)> {
    use super::SchemaChange as SC;
    match change {
        SC::AlterFkOnDelete { table, column, .. } => Some((table, column)),
        SC::AlterColumnUnique {
            table,
            column,
            unique: false,
        } if dialect.modifies_whole_column() => Some((table, column)),
        _ => None,
    }
}

/// Whether an op of `ops` other than the one `at` adds the FK of `t.c`
/// (names at the end) itself: it creates the table, adds or renames the
/// column, or alters it so its FK is re-added.
fn fk_comes_back_elsewhere(
    t: &str,
    c: &str,
    ops: &[Operation],
    at: Option<usize>,
    dialect: &dyn crate::sql::Dialect,
) -> bool {
    use super::SchemaChange as SC;
    ops.iter().enumerate().any(|(i, op)| {
        let Operation::Schema(change) = op else {
            return false;
        };
        let rest = &ops[i + 1..];
        let ends_as = |table: &str, column: &str| {
            super::rebuild::name_at_end(table, rest) == t
                && super::rebuild::columns_at_end(table, &[column.to_owned()], rest)[0] == c
        };
        match change {
            _ if Some(i) == at => false,
            SC::CreateTable(table) | SC::CreateM2MTable { through: table, .. } => {
                super::rebuild::name_at_end(table, rest) == t
            }
            SC::AddColumn { table, column }
            | SC::RenameColumn {
                table,
                new_column: column,
                ..
            } => ends_as(table, column),
            _ => readds_fk(change, dialect).is_some_and(|(table, column)| ends_as(table, column)),
        }
    })
}

/// The model and junction columns in `snap` whose FK references `table.column`.
fn referencing_columns(snap: &SchemaSnapshot, table: &str, column: &str) -> Vec<(String, String)> {
    let fields = snap
        .tables
        .iter()
        .flat_map(|t| t.fields.iter().map(move |f| (t, f)))
        .filter(|(_, f)| {
            f.fk.as_ref()
                .is_some_and(|r| r.to == table && r.on == column)
        })
        .map(|(t, f)| (t.name.clone(), f.column.clone()));
    // A junction references its end's single pk.
    let mut pks = snap
        .table(table)
        .into_iter()
        .flat_map(|t| t.fields.iter().filter(|f| f.primary_key));
    let is_pk = pks
        .next()
        .filter(|_| pks.next().is_none())
        .is_some_and(|f| f.column == column);
    let junctions = snap
        .m2m_tables
        .iter()
        .filter(|_| is_pk)
        .flat_map(|m| [(&m.src_table, &m.src_col), (&m.dst_table, &m.dst_col)].map(|e| (m, e)))
        .filter(|(_, (to, _))| *to == table)
        .map(|(m, (_, c))| (m.through.clone(), c.clone()));
    fields.chain(junctions).collect()
}

/// The column, under the names at the end, whose managed FK rename `change`
/// re-adds itself: after the column's last rename, unless a later op does.
fn renamed_fk_column(
    change: &super::SchemaChange,
    later: &[Operation],
    after: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> Option<(String, String)> {
    let super::SchemaChange::RenameColumn {
        table, new_column, ..
    } = change
    else {
        return None;
    };
    if dialect.inline_fks_in_create_table() || fk_readded_later(table, new_column, later, dialect) {
        return None;
    }
    let end = super::rebuild::name_at_end(table, later);
    let column =
        super::rebuild::columns_at_end(table, std::slice::from_ref(new_column), later).remove(0);
    (column == *new_column
        && super::diff::column_fk_target(after, &end, &column, dialect).is_some())
    .then_some((end, column))
}

/// Whether rename `ops[at]` moves its column's FKs off with a [`MoveFks`].
fn rename_moves_fks(
    ops: &[Operation],
    at: usize,
    after: &SchemaSnapshot,
    dialect: &dyn crate::sql::Dialect,
) -> bool {
    let Operation::Schema(change) = &ops[at] else {
        return false;
    };
    dialect.moved_foreign_keys_sql(&[]).is_some()
        && renamed_fk_column(change, &ops[at + 1..], after, dialect).is_some()
}

/// Whether one of `later` re-adds the FK of `table.column`, so a rename
/// leaves it to that op rather than adding it twice.
fn fk_readded_later(
    table: &str,
    column: &str,
    later: &[Operation],
    dialect: &dyn crate::sql::Dialect,
) -> bool {
    later.iter().enumerate().any(|(i, op)| {
        let Operation::Schema(change) = op else {
            return false;
        };
        readds_fk(change, dialect).is_some_and(|(t, c)| {
            let before = &later[..i];
            t == super::rebuild::name_at_end(table, before)
                && super::rebuild::columns_at_end(table, &[column.to_owned()], before)[0] == c
        })
    })
}

/// MySQL refuses to rename a column a CHECK reads (3959), so a CHECK `ops`
/// drop on a table goes before the first column rename on it, as
/// `(rename index, drop index)` pairs.
fn hoisted_check_drops(ops: &[Operation]) -> Vec<(usize, usize)> {
    use super::SchemaChange as SC;
    ops.iter()
        .enumerate()
        .filter_map(|(j, op)| match op {
            Operation::Schema(SC::DropCheckConstraint { table: t, name }) => (0..j)
                .find(|&i| match &ops[i] {
                    Operation::Schema(SC::RenameColumn { table, .. }) => {
                        super::rebuild::name_at_end(table, &ops[i + 1..j]) == *t
                    }
                    _ => false,
                })
                // Not one the migration adds in between.
                .filter(|&i| {
                    !ops[i..j].iter().any(|op| {
                        matches!(op, Operation::Schema(SC::AddCheckConstraint { name: n, .. }) if n == name)
                    })
                })
                .map(|i| (i, j)),
            _ => None,
        })
        .collect()
}

/// MySQL refuses to drop an index a composite FK still uses (1553), so a
/// composite FK `ops` drop goes before the first earlier index drop on its
/// table, as `(index drop, FK drop)` pairs.
fn hoisted_composite_drops(ops: &[Operation]) -> Vec<(usize, usize)> {
    use super::SchemaChange as SC;
    ops.iter()
        .enumerate()
        .filter_map(|(j, op)| match op {
            Operation::Schema(SC::DropCompositeFk { table: t, name }) => (0..j)
                .find(|&i| match &ops[i] {
                    Operation::Schema(SC::DropIndex { table, .. }) => {
                        super::rebuild::name_at_end(table, &ops[i + 1..j]) == *t
                    }
                    _ => false,
                })
                // Not one the migration adds in between.
                .filter(|&i| {
                    !ops[i..j].iter().any(|op| {
                        matches!(op, Operation::Schema(SC::AddCompositeFk { name: n, .. }) if n == name)
                    })
                })
                .map(|i| (i, j)),
            _ => None,
        })
        .collect()
}

/// Whether `op` changes `table` or renames it.
fn touches_table(op: &Operation, table: &str) -> bool {
    matches!(op, Operation::Schema(c) if c.table() == table)
}

/// Whether `op`, one of `ops`, rebuilds a table, so FK enforcement must go off.
#[cfg(feature = "sqlite")]
fn rebuilds(
    op: &Operation,
    ops: &[Operation],
    after: &SchemaSnapshot,
    empty: &EmptyTables,
) -> Result<bool, MigrateError> {
    let Operation::Schema(change) = op else {
        return Ok(false);
    };
    Ok(
        // SQLite drops a composite FK by rebuild, so needs no `before`.
        render_step(
            change,
            ops,
            &SchemaSnapshot::default(),
            after,
            &crate::sql::Sqlite,
            At::default(),
            empty,
        )?
        .batch
        .rebuild
        .is_some(),
    )
}

/// Run `step` on SQLite, retrying an ADD COLUMN refused for a non-constant
/// DEFAULT, as `ensure` does. Returns the deferred FK statements.
#[cfg(feature = "sqlite")]
async fn run_step_sqlite(
    tx: &mut super::rebuild::RebuildTx<'_>,
    step: Step<'_>,
) -> Result<Vec<String>, MigrateError> {
    let Step { batch, retry, .. } = step;
    for (i, stmt) in batch.immediate.iter().enumerate() {
        let Err(e) = crate::sql::audited::query(stmt.to_owned())
            .execute(&mut **tx)
            .await
        else {
            continue;
        };
        // The ADD COLUMN is the first statement; nothing ran before it.
        let Some(retry) = retry.filter(|_| i == 0 && super::ensure::is_non_constant_default(&e))
        else {
            return Err(e.into());
        };
        tracing::warn!(target: "rustango::migrate", "column {}", retry.warning);
        for stmt in &retry.batch.immediate {
            crate::sql::audited::query(stmt.to_owned())
                .execute(&mut **tx)
                .await?;
        }
        return Ok(retry.batch.deferred_fks);
    }
    if let Some(rebuild) = &batch.rebuild {
        rebuild.run(tx).await?;
    }
    Ok(batch.deferred_fks)
}

/// `step`'s statements on `$conn`, after dropping its live FKs by their
/// catalog names, which renames and old 64-byte names don't match. The
/// exact re-adds of the FKs it moves go to `$moved`.
#[cfg(any(feature = "mysql", feature = "postgres"))]
macro_rules! step_statements {
    ($conn:expr, $step:expr, $dialect:expr, $moved:expr) => {{
        use crate::sql::Dialect as _;
        let (step, dialect): (&Step<'_>, _) = ($step, $dialect);
        // Looked up and dropped where the step's table is, not where `search_path` finds one.
        let at = step.at;
        let schema = at.schema();
        let mut out = Vec::new();
        // The migration's sibling databases only: the whole server's catalog is slow.
        let siblings = at.placed().map(super::places::Placed::siblings).unwrap_or_default();
        if let (Some(mv), Some(sql)) = (&step.move_fks, dialect.moved_foreign_keys_sql(&siblings)) {
            let rows: Vec<LiveFkRow> = crate::sql::audited::query_as(sql)
                .bind(dialect.catalog_table(at.table(&mv.table)))
                .bind(&mv.column)
                .bind(schema)
                .fetch_all(&mut *$conn)
                .await?;
            let (drops, readds) = mv.plan(rows, &dialect, at);
            out.extend(drops);
            readds.into_iter().for_each(|sql| $moved.push(sql));
        }
        if let (Some(fk), Some(sql)) = (&step.drop_fks, dialect.foreign_key_names_sql()) {
            let names: Vec<String> = sqlx::query_scalar(sql)
                .bind(dialect.catalog_table(at.table(&fk.table)))
                .bind(&fk.column)
                .fetch_all(&mut *$conn)
                .await?;
            out.extend(
                names
                    .iter()
                    .filter_map(|n| dialect.drop_foreign_key_sql(at.table(&fk.table), n)),
            );
        }
        if let (Some(u), Some(sql)) = (&step.drop_unique, dialect.unique_index_names_sql()) {
            let names: Vec<String> = sqlx::query_scalar(sql)
                .bind(dialect.catalog_table(at.table(&u.table)))
                .bind(&u.column)
                .fetch_all(&mut *$conn)
                .await?;
            out.extend(
                names
                    .iter()
                    .filter(|n| !u.keep.contains(n))
                    .filter_map(|n| dialect.drop_unique_index_sql(at.table(&u.table), n)),
            );
        }
        if let Some(sql) = dialect.foreign_key_columns_sql() {
            for fk in &step.drop_composite_fks {
                let rows: Vec<(String, String, String)> = sqlx::query_as(sql)
                    .bind(dialect.catalog_table(at.table(&fk.table)))
                    .fetch_all(&mut *$conn)
                    .await?;
                let live = CatalogFk::from_rows(rows);
                let names = fk
                    .live_names(live.clone())
                    .map_err(MigrateError::Validation)?;
                // MySQL would record the drop as applied with the FK still there.
                // One an earlier key change moved off stays off.
                if names.is_empty() && !fk.moved {
                    let missing = format!("composite FK `{}.{}` is not in the catalog", fk.table, fk.name);
                    if !dialect.drops_missing_foreign_key() {
                        return Err(MigrateError::Validation(missing));
                    }
                    tracing::warn!(target: "rustango::migrate", "{missing}; nothing to drop");
                }
                out.extend(
                    names
                        .iter()
                        .filter_map(|n| dialect.drop_foreign_key_sql(at.table(&fk.table), n)),
                );
                // The index MySQL made for the FK outlives it; no snapshot has it.
                if let Some(ix_sql) = dialect.foreign_key_index_sql() {
                    for n in &names {
                        let cols: Vec<String> = sqlx::query_scalar(ix_sql)
                            .bind(dialect.catalog_table(at.table(&fk.table)))
                            .bind(n)
                            .fetch_all(&mut *$conn)
                            .await?;
                        // Only an index on the FK's own columns that no snapshot declares.
                        let own = live.iter().any(|f| f.name == *n && f.fk.columns == cols)
                            && !fk.declared_indexes.contains(n);
                        if own {
                            out.extend(dialect.drop_unique_index_sql(at.table(&fk.table), n));
                        }
                    }
                }
            }
        }
        out.extend(step.batch.immediate.iter().cloned());
        Ok(out)
    }};
}

/// `step`'s statements on MySQL. The FKs its MODIFY moves go to
/// `dropped`, to be added back as they were once the migration's ops ran.
#[cfg(feature = "mysql")]
async fn mysql_statements(
    conn: &mut sqlx::MySqlConnection,
    step: &Step<'_>,
    dropped: &mut DroppedFks,
) -> Result<Vec<String>, MigrateError> {
    let (mut out, readd) = match &step.index_fks {
        Some(ix) => Box::pin(mysql_index_fks(conn, ix, step.at)).await?,
        None => (Vec::new(), Vec::new()),
    };
    let rest: Result<Vec<String>, MigrateError> =
        step_statements!(conn, step, crate::sql::MySql, dropped);
    out.extend(rest?);
    out.extend(readd);
    Ok(out)
}

/// [`IndexFks::plan`] for the index's first column, when no other index
/// starts with it: then MySQL needs it for the FK (1553), and otherwise a
/// plain drop works without the FK's table-copy re-add. Then the same for
/// the composite FKs only it serves. Boxed by the caller.
#[cfg(feature = "mysql")]
async fn mysql_index_fks(
    conn: &mut sqlx::MySqlConnection,
    ix: &IndexFks,
    at: At<'_>,
) -> Result<(Vec<String>, Vec<String>), sqlx::Error> {
    use crate::sql::Dialect as _;
    let dialect = crate::sql::MySql;
    let (Some(lead_sql), Some(names_sql), Some(composite_sql), Some(columns_sql)) = (
        dialect.sole_leading_column_sql(),
        dialect.foreign_key_names_sql(),
        dialect.composite_fks_needing_index_sql(),
        dialect.foreign_key_columns_sql(),
    ) else {
        return Ok((Vec::new(), Vec::new()));
    };
    // `db.table` for a table in a sibling database.
    let table = dialect.catalog_table(at.table(&ix.table));
    let lead: Option<String> = sqlx::query_scalar(lead_sql)
        .bind(&table)
        .bind(&ix.index)
        .fetch_optional(&mut *conn)
        .await?;
    let (mut drops, mut readds) = (Vec::new(), Vec::new());
    if let Some(column) = lead {
        let names: Vec<String> = sqlx::query_scalar(names_sql)
            .bind(&table)
            .bind(&column)
            .fetch_all(&mut *conn)
            .await?;
        let (d, r) = ix.plan(&column, &names, &dialect, at);
        drops.extend(d);
        readds.extend(r);
    }
    let names: Vec<String> = sqlx::query_scalar(composite_sql)
        .bind(&table)
        .bind(&ix.index)
        .bind(&ix.index)
        .fetch_all(&mut *conn)
        .await?;
    let live: Vec<(String, Vec<String>)> = if names.is_empty() {
        Vec::new()
    } else {
        let rows = sqlx::query_as(columns_sql)
            .bind(&table)
            .fetch_all(&mut *conn)
            .await?;
        CatalogFk::from_rows(rows)
            .into_iter()
            .filter(|f| names.contains(&f.name))
            .map(|f| (f.name, f.fk.columns))
            .collect()
    };
    let (d, r) = ix.plan_composites(&live, &dialect, at);
    drops.extend(d);
    readds.extend(r);
    Ok((drops, readds))
}

#[cfg(feature = "postgres")]
async fn pg_statements(
    conn: &mut sqlx::PgConnection,
    step: &Step<'_>,
    readds: &mut Vec<String>,
) -> Result<Vec<String>, MigrateError> {
    step_statements!(conn, step, crate::sql::Postgres, readds)
}

/// Where a migration's transaction records it in the ledger.
#[cfg(any(feature = "sqlite", feature = "mysql"))]
#[derive(Clone, Copy)]
enum LedgerWrite<'a> {
    Insert(&'a str),
    Delete(&'a str),
}

/// Run `ops` on MySQL in a transaction that only covers data ops before the
/// first DDL; a failure after it is `PartiallyApplied`.
#[cfg(feature = "mysql")]
async fn atomic_mysql(
    my: &crate::sql::MySqlPool,
    name: &str,
    ops: &[Operation],
    before: &SchemaSnapshot,
    after: &SchemaSnapshot,
    at: At<'_>,
    ledger: Option<LedgerWrite<'_>>,
) -> Result<(), MigrateError> {
    // Refused before any DDL commits.
    if let Some(Operation::Callback(c)) = ops.iter().find(|op| matches!(op, Operation::Callback(_)))
    {
        return Err(callback_in_atomic(name, c));
    }
    let empty = EmptyTables::probe(&my.clone().into(), ops, after, at).await;
    let mut steps = render_steps(ops, before, after, &crate::sql::MySql, at, &empty)?;
    // Every statement waits at most this long for a lock; the session's
    // setting ends with this connection.
    let lock_wait = super::TableLockTimeout::current();
    let mut conn = my.acquire().await?;
    lock_wait
        .on_driver(crate::sql::DialectKind::Mysql, &mut conn)
        .await?;
    // The table of the op in flight, for a lock timeout's error.
    let mut table: Option<&str>;
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let mut deferred_fks: Vec<String> = Vec::new();
    let mut dropped = DroppedFks::default();
    // What has already committed when something fails.
    //
    // Once a DDL statement was sent, every finished operation
    // is committed, so a failure then is reported with what it
    // left behind. Before that it rolls back.
    let total = ops.len();
    let mut applied = 0usize;
    let mut ddl_applied = 0usize;
    let mut ddl_sent = false;
    // Wrap a driver error with what survived it.
    macro_rules! stuck {
        ($e:expr) => {{
            let e: sqlx::Error = $e;
            if !ddl_sent || (applied == 0 && ddl_applied == 0) {
                lock_wait.name(MigrateError::Driver(e), name, table)
            } else {
                MigrateError::PartiallyApplied {
                    migration: name.to_owned(),
                    applied,
                    total,
                    ddl_applied,
                    source: Box::new(e),
                }
            }
        }};
    }
    for op in ops {
        match op {
            Operation::Schema(change) => {
                table = Some(change.table());
                let step = steps.next_step();
                // A refusal after DDL committed still says what survived it.
                let stmts = mysql_statements(&mut tx, &step, &mut dropped)
                    .await
                    .map_err(|e| match e {
                        MigrateError::Driver(e) => stuck!(e),
                        other => match stuck!(sqlx::Error::Protocol(other.to_string())) {
                            MigrateError::Driver(_) => other,
                            partial => partial,
                        },
                    })?;
                // An FK whose action changes over a live one: swapped under a lock.
                let lock = replaced_fk_lock(change, &stmts, after, at);
                if let Some(lock) = lock {
                    if !ddl_sent {
                        tx.commit().await?;
                        ddl_sent = true;
                        tx = sqlx::Connection::begin(&mut *conn)
                            .await
                            .map_err(|e| stuck!(e))?;
                    }
                    let adds = &step.batch.deferred_fks;
                    replace_fk_locked(&mut tx, &lock, &stmts, adds, std::future::ready(()))
                        .await
                        .map_err(|e| stuck!(e))?;
                    ddl_applied += stmts.len() + adds.len();
                    applied += 1;
                    continue;
                }
                // Counted per *statement*, not per operation:
                // one operation can render several, and each
                // auto-commits on its own, so an operation
                // that fails halfway has still left the
                // earlier ones applied.
                for stmt in stmts {
                    // DDL that fails to parse does not commit;
                    // commit first so the count holds either way.
                    if !ddl_sent {
                        tx.commit().await?;
                        // Committed now: a failed `begin` must say so.
                        ddl_sent = true;
                        tx = sqlx::Connection::begin(&mut *conn)
                            .await
                            .map_err(|e| stuck!(e))?;
                    }
                    crate::sql::audited::query(stmt)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| stuck!(e))?;
                    ddl_applied += 1;
                }
                deferred_fks.extend(step.batch.deferred_fks);
            }
            Operation::Data(d) => {
                table = None;
                sqlx::Executor::execute(&mut *tx, crate::sql::audited::raw_sql(d.sql.clone()))
                    .await
                    .map_err(|e| stuck!(e))?;
            }
            Operation::Callback(c) => return Err(callback_in_atomic(name, c)),
        }
        applied += 1;
    }
    // Deferred FKs and restores name no one table.
    table = None;
    for stmt in deferred_fks {
        crate::sql::audited::query(stmt)
            .execute(&mut *tx)
            .await
            .map_err(|e| stuck!(e))?;
    }
    while let Some(stmt) = dropped.next() {
        crate::sql::audited::query(stmt)
            .execute(&mut *tx)
            .await
            .map_err(|e| stuck!(e))?;
        dropped.restored();
    }
    match ledger {
        Some(LedgerWrite::Insert(ledger)) => {
            crate::sql::audited::query(ledger_insert_sql(&crate::sql::MySql, ledger))
                .bind(name)
                .bind(chrono::Utc::now())
                .execute(&mut *tx)
                .await
                .map_err(|e| stuck!(e))?
        }
        Some(LedgerWrite::Delete(ledger)) => {
            crate::sql::audited::query(format!("DELETE FROM {ledger} WHERE name = ?"))
                .bind(name)
                .execute(&mut *tx)
                .await
                .map_err(|e| stuck!(e))?
        }
        None => return tx.commit().await.map_err(|e| stuck!(e)),
    };
    tx.commit().await.map_err(|e| stuck!(e))?;
    Ok(())
}

/// `LOCK TABLES` for an `AlterFkOnDelete` that drops a live FK (`drops`):
/// its table for writing, the FK's target for reading.
#[cfg(feature = "mysql")]
fn replaced_fk_lock(
    change: &super::diff::SchemaChange,
    drops: &[String],
    after: &SchemaSnapshot,
    at: At<'_>,
) -> Option<String> {
    let super::diff::SchemaChange::AlterFkOnDelete { table, column, .. } = change else {
        return None;
    };
    let to = &after.table(table)?.field(column)?.fk.as_ref()?.to;
    if drops.is_empty() {
        return None;
    }
    let q = |t: &str| at.table(t).quoted(&crate::sql::MySql);
    Some(if to == table {
        format!("LOCK TABLES {} WRITE", q(table))
    } else {
        format!("LOCK TABLES {} WRITE, {} READ", q(table), q(to))
    })
}

/// Replace a live FK: `drops`, then `adds`, under `lock` so no write reaches
/// its table in between. FK checks are off meanwhile (the old FK checked the
/// rows), so MySQL adds it in place, not by copying the table. Checks and
/// locks go back even on failure: the connection is pooled.
#[cfg(feature = "mysql")]
pub(crate) async fn replace_fk_locked(
    conn: &mut sqlx::MySqlConnection,
    lock: &str,
    drops: &[String],
    adds: &[String],
    between: impl std::future::Future<Output = ()>,
) -> Result<(), sqlx::Error> {
    // LOCK and UNLOCK TABLES do not run as prepared statements.
    sqlx::Executor::execute(&mut *conn, crate::sql::audited::raw_sql(lock.to_owned())).await?;
    let ran = async {
        sqlx::query("SET foreign_key_checks = 0")
            .execute(&mut *conn)
            .await?;
        for s in drops {
            crate::sql::audited::query(s.to_owned())
                .execute(&mut *conn)
                .await?;
        }
        between.await;
        for s in adds {
            crate::sql::audited::query(s.to_owned())
                .execute(&mut *conn)
                .await?;
        }
        Ok::<(), sqlx::Error>(())
    }
    .await;
    let checks = sqlx::query("SET foreign_key_checks = 1")
        .execute(&mut *conn)
        .await;
    let unlock = sqlx::Executor::execute(&mut *conn, sqlx::raw_sql("UNLOCK TABLES")).await;
    ran?;
    checks?;
    unlock?;
    Ok(())
}

/// Run `ops` on SQLite in one transaction, or one per [`sqlite_segments`]
/// range when a RunSQL sits beside a rebuild; a failure after the first
/// range is `PartiallyApplied`.
#[cfg(feature = "sqlite")]
async fn atomic_sqlite(
    sq: &crate::sql::SqlitePool,
    name: &str,
    ops: &[Operation],
    after: &SchemaSnapshot,
    ledger: Option<LedgerWrite<'_>>,
) -> Result<(), MigrateError> {
    // Refused before any range commits.
    if let Some(Operation::Callback(c)) = ops.iter().find(|op| matches!(op, Operation::Callback(_)))
    {
        return Err(callback_in_atomic(name, c));
    }
    let empty = EmptyTables::probe(&sq.clone().into(), ops, after, At::default()).await;
    let segments = sqlite_segments(ops, after, &empty)?;
    let total = ops.len();
    let mut deferred_fks: Vec<String> = Vec::new();
    let mut applied = 0usize;
    let mut ddl_applied = 0usize;
    for (i, (range, rebuilds)) in segments.iter().enumerate() {
        let last = i + 1 == segments.len();
        let ledger = ledger.filter(|_| last);
        let ran = atomic_sqlite_segment(
            sq,
            name,
            ops,
            range.clone(),
            *rebuilds,
            after,
            &empty,
            &mut deferred_fks,
            ledger,
        )
        .await;
        let ran_ddl = ops[range.clone()]
            .iter()
            .filter(|op| matches!(op, Operation::Schema(_)))
            .count();
        if let Err(failed) = ran {
            if failed.committed {
                applied += range.len();
                ddl_applied += ran_ddl;
            }
            return failed.outcome(name, last, applied, ddl_applied, total);
        }
        applied += range.len();
        ddl_applied += ran_ddl;
    }
    Ok(())
}

/// A failed [`atomic_sqlite_segment`]: `committed` when only the FK restore
/// after its COMMIT failed.
#[cfg(feature = "sqlite")]
struct SegmentFailed {
    committed: bool,
    error: MigrateError,
}

#[cfg(feature = "sqlite")]
impl SegmentFailed {
    /// The run's result, `applied` counting this range if it committed. A
    /// committed last range wrote the ledger row, so it only warns.
    fn outcome(
        self,
        name: &str,
        last: bool,
        applied: usize,
        ddl_applied: usize,
        total: usize,
    ) -> Result<(), MigrateError> {
        let Self { committed, error } = self;
        if committed && last {
            tracing::warn!(
                target: "rustango::migrate",
                migration = %name,
                "ran and recorded in the ledger, but restoring SQLite FK enforcement failed: {error}"
            );
            return Ok(());
        }
        Err(partially_applied(name, applied, total, ddl_applied, error))
    }
}

/// `error` as [`MigrateError::PartiallyApplied`] once an operation or a
/// DDL statement committed; unchanged before that.
fn partially_applied(
    name: &str,
    applied: usize,
    total: usize,
    ddl_applied: usize,
    error: MigrateError,
) -> MigrateError {
    if applied == 0 && ddl_applied == 0 {
        return error;
    }
    let source = match error {
        MigrateError::Driver(d) => d,
        other => sqlx::Error::Protocol(other.to_string()),
    };
    MigrateError::PartiallyApplied {
        migration: name.to_owned(),
        applied,
        total,
        ddl_applied,
        source: Box::new(source),
    }
}

/// `ops` cut where a RunSQL meets a rebuild: FK enforcement can only change
/// outside a transaction, and a RunSQL needs it on for its ON DELETE actions.
/// Each range comes with whether it rebuilds.
#[cfg(feature = "sqlite")]
fn sqlite_segments(
    ops: &[Operation],
    after: &SchemaSnapshot,
    empty: &EmptyTables,
) -> Result<Vec<(std::ops::Range<usize>, bool)>, MigrateError> {
    let mut out: Vec<(std::ops::Range<usize>, bool)> = Vec::new();
    let (mut start, mut rebuilt, mut data) = (0, false, false);
    for (i, op) in ops.iter().enumerate() {
        let is_data = matches!(op, Operation::Data(_));
        let is_rebuild = rebuilds(op, ops, after, empty)?;
        if (is_data && rebuilt) || (is_rebuild && data) {
            out.push((start..i, rebuilt));
            (start, rebuilt, data) = (i, false, false);
        }
        rebuilt |= is_rebuild;
        data |= is_data;
    }
    out.push((start..ops.len(), rebuilt));
    Ok(out)
}

/// `ops[range]` in one SQLite transaction, FK enforcement off around it when
/// it rebuilds. `ledger` is written by the last range only.
#[cfg(feature = "sqlite")]
#[allow(clippy::too_many_arguments)]
async fn atomic_sqlite_segment(
    sq: &crate::sql::SqlitePool,
    name: &str,
    ops: &[Operation],
    range: std::ops::Range<usize>,
    rebuilds: bool,
    after: &SchemaSnapshot,
    empty: &EmptyTables,
    deferred_fks: &mut Vec<String>,
    ledger: Option<LedgerWrite<'_>>,
) -> Result<(), SegmentFailed> {
    let fail = |committed, error| SegmentFailed { committed, error };
    let mut conn = super::rebuild::RebuildConn::acquire(sq, rebuilds)
        .await
        .map_err(|e| fail(false, e.into()))?;
    let result: Result<(), MigrateError> = async {
        let mut tx = conn.begin().await?;
        for op in &ops[range] {
            match op {
                Operation::Schema(change) => {
                    // As in `rebuilds`: SQLite needs no `before`.
                    let before = SchemaSnapshot::default();
                    let step = render_step(
                        change,
                        ops,
                        &before,
                        after,
                        &crate::sql::Sqlite,
                        At::default(),
                        empty,
                    )?;
                    deferred_fks.extend(run_step_sqlite(&mut tx, step).await?);
                }
                Operation::Data(d) => {
                    sqlx::Executor::execute(&mut *tx, crate::sql::audited::raw_sql(d.sql.clone()))
                        .await?;
                }
                Operation::Callback(c) => return Err(callback_in_atomic(name, c)),
            }
        }
        let Some(ledger) = ledger else {
            return Ok(tx.commit().await?);
        };
        for stmt in std::mem::take(deferred_fks) {
            crate::sql::audited::query(stmt).execute(&mut *tx).await?;
        }
        match ledger {
            // `encode_datetime`, not a bare `DateTime<Utc>`: sqlx-sqlite
            // has its own RFC3339 formatter with a variable-width
            // fraction, which is a second spelling of the same instant.
            LedgerWrite::Insert(ledger) => {
                crate::sql::audited::query(ledger_insert_sql(&crate::sql::Sqlite, ledger))
                    .bind(name)
                    .bind(crate::sql::encode_datetime(chrono::Utc::now()))
                    .execute(&mut *tx)
                    .await?;
            }
            LedgerWrite::Delete(ledger) => {
                crate::sql::audited::query(format!("DELETE FROM {ledger} WHERE name = ?"))
                    .bind(name)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await
    }
    .await;
    // The migration's own error wins over a failed restore.
    let finished = conn.finish().await;
    result.map_err(|e| fail(false, e))?;
    finished.map_err(|e| fail(true, e.into()))
}

/// A PG migration transaction whose lock waits end at `lock`.
#[cfg(feature = "postgres")]
async fn pg_lock_bounded_tx(
    pg: &crate::sql::PgPool,
    lock: super::TableLockTimeout,
) -> Result<crate::sql::DbTx<'static, sqlx::Postgres>, sqlx::Error> {
    let mut tx = pg.begin().await?;
    let sql = lock.pg(super::LockWaitScope::Tx);
    sqlx::Executor::execute(&mut *tx, crate::sql::audited::raw_sql(sql)).await?;
    Ok(tx)
}

/// One bind-free statement of a non-atomic migration, its lock wait bounded.
async fn execute_bounded(pool: &crate::sql::Pool, sql: &str) -> Result<(), MigrateError> {
    let mut conn = pool.acquire().await?;
    super::TableLockTimeout::current()
        .on_conn(&mut conn)
        .await?;
    conn.execute_unprepared(sql).await?;
    Ok(())
}

/// A data op of a non-atomic migration. PG runs it with no lock timeout:
/// such a file is for `CREATE INDEX CONCURRENTLY`, which a timeout leaves
/// INVALID (an `IF NOT EXISTS` rerun keeps it); its wait blocks no writer.
async fn execute_nonatomic_data(pool: &crate::sql::Pool, sql: &str) -> Result<(), MigrateError> {
    if pool.dialect().kind() != crate::sql::DialectKind::Postgres {
        return execute_bounded(pool, sql).await;
    }
    let mut conn = pool.acquire().await?;
    conn.execute_unprepared(sql).await?;
    Ok(())
}

/// Run `step` for the non-atomic runners, on any backend. `committed` counts
/// its statements that committed, so a failure part way through one op is
/// still partial (SQLite: the step, in its own transaction).
async fn run_step_pool(
    pool: &crate::sql::Pool,
    step: Step<'_>,
    dropped: &mut DroppedFks,
    committed: &mut usize,
) -> Result<Vec<String>, MigrateError> {
    let _ = &dropped;
    match pool {
        #[cfg(feature = "sqlite")]
        crate::sql::Pool::Sqlite(sq) => {
            // A rebuild is several statements; it gets a transaction of its own.
            let mut conn =
                super::rebuild::RebuildConn::acquire(sq, step.batch.rebuild.is_some()).await?;
            let result: Result<Vec<String>, MigrateError> = async {
                let mut tx = conn.begin().await?;
                let deferred = run_step_sqlite(&mut tx, step).await?;
                tx.commit().await?;
                *committed += 1;
                Ok(deferred)
            }
            .await;
            let finished = conn.finish().await;
            let deferred = result?;
            finished?;
            Ok(deferred)
        }
        #[cfg(feature = "mysql")]
        crate::sql::Pool::Mysql(my) => {
            let mut conn = my.acquire().await?;
            super::TableLockTimeout::current()
                .on_driver(crate::sql::DialectKind::Mysql, &mut conn)
                .await?;
            for stmt in mysql_statements(&mut conn, &step, dropped).await? {
                crate::sql::audited::query(stmt).execute(&mut *conn).await?;
                *committed += 1;
            }
            Ok(step.batch.deferred_fks)
        }
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(pg) => {
            let mut conn = pg.acquire().await?;
            super::TableLockTimeout::current()
                .on_driver(crate::sql::DialectKind::Postgres, &mut conn)
                .await?;
            let mut readds = Vec::new();
            let stmts = pg_statements(&mut conn, &step, &mut readds).await?;
            readds.into_iter().for_each(|sql| dropped.push(sql));
            for stmt in stmts {
                crate::sql::audited::query(stmt).execute(&mut *conn).await?;
                *committed += 1;
            }
            Ok(step.batch.deferred_fks)
        }
    }
}

/// Apply one migration inside a transaction. Both backends support
/// the same `BEGIN`/`COMMIT`/`ROLLBACK` shape, but sqlx's `Transaction<DB>`
/// is generic over the backend so the body is inlined per-arm rather
/// than factored — `Executor<Database = sqlx::Postgres>` and
/// `Executor<Database = sqlx::MySql>` can't share a single generic
/// function without a Database-erased shim trait that doesn't ship
/// in sqlx.
///
/// No `ledger`: the change of one runtime table, which no file records and
/// whose drops take nothing along.
async fn apply_atomic_pool(
    pool: &crate::sql::Pool,
    mig: &Migration,
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(unused_variables)
    )]
    before: &SchemaSnapshot,
    ledger: Option<&str>,
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(unused_variables)
    )]
    placed: Option<&Placed>,
) -> Result<(), MigrateError> {
    tracing::info!(target: "rustango::migrate::runner", migration = %mig.name, "applying (atomic)");
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(unused_variables)
    )]
    let schema = super::ensure::creation_schema(pool).await?;
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(unused_variables)
    )]
    let at = At::new(schema.as_deref(), placed).bare_drops(ledger.is_none());
    #[cfg_attr(not(feature = "postgres"), allow(unused_variables))]
    let dialect = pool.dialect();
    match pool {
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(pg) => {
            let empty = EmptyTables::probe(pool, &mig.forward, &mig.snapshot, at).await;
            let lock = super::TableLockTimeout::current();
            let mut table: Option<&str> = None;
            let ran: Result<(), MigrateError> = async {
                let mut tx = pg_lock_bounded_tx(pg, lock).await?;
                let mut deferred_fks: Vec<String> = Vec::new();
                // A rollback undoes the drops too, so these need no restore log.
                let mut moved: Vec<String> = Vec::new();
                for op in &mig.forward {
                    match op {
                        Operation::Schema(change) => {
                            table = Some(change.table());
                            let step = render_step(
                                change,
                                &mig.forward,
                                before,
                                &mig.snapshot,
                                dialect,
                                at,
                                &empty,
                            )?;
                            for stmt in pg_statements(&mut tx, &step, &mut moved).await? {
                                crate::sql::audited::query(stmt).execute(&mut *tx).await?;
                            }
                            deferred_fks.extend(step.batch.deferred_fks);
                        }
                        Operation::Data(d) => {
                            table = None;
                            sqlx::Executor::execute(
                                &mut *tx,
                                crate::sql::audited::raw_sql(d.sql.clone()),
                            )
                            .await?;
                        }
                        Operation::Callback(c) => return Err(callback_in_atomic(&mig.name, c)),
                    }
                }
                table = None;
                for stmt in deferred_fks.into_iter().chain(moved) {
                    crate::sql::audited::query(stmt).execute(&mut *tx).await?;
                }
                if let Some(ledger) = ledger {
                    crate::sql::audited::query(ledger_insert_sql(&crate::sql::Postgres, ledger))
                        .bind(&mig.name)
                        .bind(chrono::Utc::now())
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await?;
                Ok(())
            }
            .await;
            ran.map_err(|e| lock.name(e, &mig.name, table))?;
        }
        #[cfg(feature = "mysql")]
        crate::sql::Pool::Mysql(my) => {
            // MySQL commits implicitly on every DDL statement and does not
            // roll DDL back. `atomic_mysql`'s BEGIN covers only data ops
            // before the first DDL; every op after it runs in autocommit.
            tracing::warn!(
                target: "rustango::migrate::runner", migration = %mig.name,
                "MySQL commits on every DDL statement: the atomic wrapper only covers \
                 data operations before the first DDL. A failure after it leaves the \
                 migration partially applied and needs manual recovery."
            );
            atomic_mysql(
                my,
                &mig.name,
                &mig.forward,
                before,
                &mig.snapshot,
                at,
                ledger.map(LedgerWrite::Insert),
            )
            .await?;
        }
        #[cfg(feature = "sqlite")]
        crate::sql::Pool::Sqlite(sq) => {
            atomic_sqlite(
                sq,
                &mig.name,
                &mig.forward,
                &mig.snapshot,
                ledger.map(LedgerWrite::Insert),
            )
            .await?;
        }
    }
    Ok(())
}

/// Run `changes` of one runtime table, which move `before` to `after`, as one
/// atomic migration that no ledger records. The caller holds the lock.
///
/// # Errors
/// As a migration; [`MigrateError::PartiallyApplied`] once MySQL committed a step.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn change_table(
    pool: &crate::sql::Pool,
    table: &str,
    first: Vec<String>,
    changes: Vec<super::SchemaChange>,
    last: Vec<String>,
    before: &SchemaSnapshot,
    after: SchemaSnapshot,
) -> Result<(), MigrateError> {
    let sql = |sql| {
        Operation::Data(super::DataOp {
            sql,
            reverse_sql: None,
            reversible: false,
        })
    };
    let first = first.into_iter().map(sql);
    let changes = changes.into_iter().map(Operation::Schema);
    let mig = Migration {
        name: table.to_owned(),
        created_at: String::new(),
        prev: None,
        atomic: true,
        scope: file::MigrationScope::Tenant,
        replaces: Vec::new(),
        merges: Vec::new(),
        snapshot: after,
        forward: first
            .chain(changes)
            .chain(last.into_iter().map(sql))
            .collect(),
    };
    apply_atomic_pool(pool, &mig, before, None, None).await
}

/// Apply one migration without a transaction (the file's `atomic`
/// field is `false` — typically because it contains `CREATE INDEX
/// CONCURRENTLY` which neither backend allows inside a transaction).
async fn apply_nonatomic_pool(
    pool: &crate::sql::Pool,
    mig: &Migration,
    before: &SchemaSnapshot,
    ledger: &str,
    placed: Option<&Placed>,
) -> Result<(), MigrateError> {
    crate::sql::refuse_ddl_in_block(pool, crate::sql::Ddl::NonTransactional)?;
    let callbacks = Callbacks::resolve(&mig.forward)?;
    tracing::info!(target: "rustango::migrate::runner", migration = %mig.name, "applying (non-atomic)");
    let schema = super::ensure::creation_schema(pool).await?;
    let at = At::new(schema.as_deref(), placed);
    let empty = EmptyTables::probe(pool, &mig.forward, &mig.snapshot, at).await;
    let mut steps = render_steps(
        &mig.forward,
        before,
        &mig.snapshot,
        pool.dialect(),
        at,
        &empty,
    )?;
    let mut deferred_fks: Vec<String> = Vec::new();
    let mut dropped = DroppedFks::default();
    let lock = super::TableLockTimeout::current();
    // Each operation commits on its own: a failure after one is partial.
    let (mut applied, mut ddl_applied) = (0usize, 0usize);
    let ran: Result<(), MigrateError> = async {
        for op in &mig.forward {
            match op {
                Operation::Schema(change) => {
                    let step =
                        run_step_pool(pool, steps.next_step(), &mut dropped, &mut ddl_applied)
                            .await
                            .map_err(|e| lock.name(e, &mig.name, Some(change.table())))?;
                    deferred_fks.extend(step);
                }
                Operation::Data(d) => {
                    execute_nonatomic_data(pool, &d.sql)
                        .await
                        .map_err(|e| lock.name(e, &mig.name, None))?;
                }
                Operation::Callback(c) => {
                    callbacks.run(c, pool.clone()).await?;
                }
            }
            applied += 1;
        }
        for stmt in std::mem::take(&mut deferred_fks) {
            execute_bounded(pool, &stmt)
                .await
                .map_err(|e| lock.name(e, &mig.name, None))?;
        }
        while let Some(stmt) = dropped.next() {
            execute_bounded(pool, &stmt)
                .await
                .map_err(|e| lock.name(e, &mig.name, None))?;
            dropped.restored();
        }
        let insert_sql = ledger_insert_sql(pool.dialect(), ledger);
        crate::sql::raw_execute_pool(
            &insert_sql,
            ::std::vec![
                crate::core::SqlValue::String(mig.name.clone()),
                crate::core::SqlValue::DateTime(chrono::Utc::now()),
            ],
            pool,
        )
        .await?;
        Ok(())
    }
    .await;
    let total = mig.forward.len();
    ran.map_err(|e| partially_applied(&mig.name, applied, total, ddl_applied, e))
}

// ====================================================================
// Direction-aware `_pool` runners — v0.23.0-batch14
// ====================================================================
//
// `migrate_to` / `unapply` / `unapply_force` /
// `downgrade` / `migrate_dry_run` — bi-dialect counterparts
// to the existing PgPool functions. Same semantics, advisory-locked
// via `with_migrate_lock_pool` (batch 13).
//
// `migrate_embedded` follows the same pattern but isn't yet
// emitted — the embed_migrations! macro and its callers are
// PgPool-bound and migrating them is a separate concern.

/// Move the database to a specific migration target on any backend.
///
/// # Errors
/// [`MigrateError`]: a driver, ledger or validation error. A target an
/// applied squash replaces is refused.
pub async fn migrate_to(
    pool: &crate::sql::Pool,
    dir: &Path,
    target: &str,
) -> Result<Vec<Migration>, MigrateError> {
    migrate_to_with_ledger(pool, dir, target, LEDGER_TABLE).await
}

/// Migrate to a specific target against a custom-named ledger.
/// Sibling of [`migrate_to`] with a custom ledger.
///
/// # Errors
/// As [`migrate_to`].
pub async fn migrate_to_with_ledger(
    pool: &crate::sql::Pool,
    dir: &Path,
    target: &str,
    ledger: &str,
) -> Result<Vec<Migration>, MigrateError> {
    migrate_to_opts(pool, dir, target, ledger, Allow::default()).await
}

async fn migrate_to_opts(
    pool: &crate::sql::Pool,
    dir: &Path,
    target: &str,
    ledger: &str,
    allow: Allow,
) -> Result<Vec<Migration>, MigrateError> {
    // Before the lock: a refused folder must leave no ledger behind.
    file::v1_folder(dir)?;
    let moved = with_migrate_lock_held(pool, |held| {
        migrate_to_locked(held, pool, dir, target, ledger, allow)
    })
    .await?;
    Ok(moved.unapplied.into_iter().chain(moved.applied).collect())
}

/// What [`migrate_to_locked`] did, in order: rolled back, then applied.
pub(crate) struct Moved {
    pub(crate) unapplied: Vec<Migration>,
    pub(crate) applied: Vec<Migration>,
}

/// `Err` unless `target` is one of `all`, the files in `dir`.
pub(crate) fn target_on_disk(
    all: &[Migration],
    dir: &Path,
    target: &str,
) -> Result<(), MigrateError> {
    if all.iter().any(|m| m.name == target) {
        return Ok(());
    }
    Err(MigrateError::Validation(format!(
        "target migration `{target}` not found in {}",
        dir.display()
    )))
}

/// [`migrate_to_with_ledger`] for a caller already holding the lock.
pub(crate) async fn migrate_to_locked(
    held: LockHeld,
    pool: &crate::sql::Pool,
    dir: &Path,
    target: &str,
    ledger: &str,
    allow: Allow,
) -> Result<Moved, MigrateError> {
    let all = file::list_dir(dir)?;
    let applied = ledger_names(held, pool, ledger).await?;

    if target == "zero" {
        let unapplied = unapply_all_in_order_pool(pool, dir, &all, &applied, ledger, allow).await?;
        return Ok(Moved {
            unapplied,
            applied: Vec::new(),
        });
    }

    target_on_disk(&all, dir, target)?;
    if let Some(squash) = replaced_by(&all, &applied, target) {
        return Err(replaced_error(target, squash));
    }

    let mut applied = applied;
    let mut moved = Moved {
        unapplied: Vec::new(),
        applied: Vec::new(),
    };
    let mut places = RunPlacement::default();
    for mig in backward_from(&all, &applied, target) {
        unapply_locked_pool(pool, dir, &mig.name, ledger, allow, &mut places).await?;
        applied.remove(&mig.name);
        moved.unapplied.push(mig);
    }
    let mut done = applied.clone();
    for mig in forward_to(&all, &applied, target) {
        reconcile_and_apply(
            pool,
            &all,
            &done,
            &mig,
            &applied,
            ledger,
            false,
            &mut places,
        )
        .await?;
        done.insert(mig.name.clone());
        moved.applied.push(mig);
    }
    Ok(moved)
}

/// Step back `steps` applied migrations against either backend.
///
/// # Errors
/// [`MigrateError`]: a driver, ledger or validation error.
pub async fn downgrade(
    pool: &crate::sql::Pool,
    dir: &Path,
    steps: usize,
) -> Result<Vec<Migration>, MigrateError> {
    downgrade_with_ledger(pool, dir, steps, LEDGER_TABLE).await
}

/// Roll back `steps` migrations against a custom-named ledger.
/// Sibling of [`downgrade`] with a custom ledger.
///
/// # Errors
/// As [`downgrade`].
pub async fn downgrade_with_ledger(
    pool: &crate::sql::Pool,
    dir: &Path,
    steps: usize,
    ledger: &str,
) -> Result<Vec<Migration>, MigrateError> {
    downgrade_opts(pool, dir, steps, ledger, Allow::default()).await
}

async fn downgrade_opts(
    pool: &crate::sql::Pool,
    dir: &Path,
    steps: usize,
    ledger: &str,
    allow: Allow,
) -> Result<Vec<Migration>, MigrateError> {
    // Before the lock: a refused folder must leave no ledger behind.
    file::v1_folder(dir)?;
    if steps == 0 {
        return Ok(Vec::new());
    }
    let dirs = [dir.to_path_buf()];
    let plan = rollback_pool(pool, &dirs, Rollback::Steps(steps), ledger, allow).await?;
    Ok(plan.unapply.into_iter().map(|(_, m)| m).collect())
}

/// The SQL [`downgrade`] would run, head first, without running it.
/// Aliased tables show the physical names this database resolves; a
/// rollback drops tables, never a sibling database.
///
/// # Errors
/// As [`downgrade`], before anything is written.
pub async fn downgrade_plan(
    pool: &crate::sql::Pool,
    dir: &Path,
    steps: usize,
) -> Result<Vec<MigrationPreview>, MigrateError> {
    downgrade_plan_opts(pool, dir, steps, LEDGER_TABLE, Allow::default()).await
}

async fn downgrade_plan_opts(
    pool: &crate::sql::Pool,
    dir: &Path,
    steps: usize,
    ledger: &str,
    allow: Allow,
) -> Result<Vec<MigrationPreview>, MigrateError> {
    file::v1_folder(dir)?;
    if steps == 0 {
        return Ok(Vec::new());
    }
    let dirs = [dir.to_path_buf()];
    rollback_previews(pool, &dirs, Rollback::Steps(steps), ledger, allow).await
}

/// The SQL of `rollback` over `dirs` on `pool`, head first, unrun.
pub(crate) async fn rollback_previews(
    pool: &crate::sql::Pool,
    dirs: &[std::path::PathBuf],
    rollback: Rollback<'_>,
    ledger: &str,
    allow: Allow,
) -> Result<Vec<MigrationPreview>, MigrateError> {
    let order = ApplyOrder::read(pool, ledger).await?;
    let plan = rollback.plan(dirs, &order)?;
    let mut applied = applied_set_with_ledger(pool, ledger).await?;
    let mut out = Vec::new();
    let mut places = RunPlacement::default();
    for (d, target) in &plan.unapply {
        let all = file::list_dir(d)?;
        let prev = prev_snapshot(&all, target, d)?;
        let inverted = invert_migration(target, &prev, allow)?;
        let placed = places.placed(pool, &[&prev, &target.snapshot]).await?;
        let after = super::make::rollback_snapshot(&all, &applied, target, prev);
        let down = Migration {
            forward: inverted,
            snapshot: after,
            ..target.clone()
        };
        let mut p = preview_migration(
            &down,
            &target.snapshot,
            pool.dialect(),
            ledger,
            placed.as_ref(),
        )?;
        let insert = format!("INSERT INTO {ledger} ");
        for s in &mut p.statements {
            if s.starts_with(&insert) {
                *s = format!(
                    "DELETE FROM {ledger} WHERE name = '{}'",
                    target.name.replace('\'', "''")
                );
            }
        }
        applied.remove(&target.name);
        out.push(p);
    }
    Ok(out)
}

/// What a rollback unapplies from a ledger.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Rollback<'a> {
    /// The last N applied.
    Steps(usize),
    /// Every file of this migration's folder applied after it; it stays.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    After(&'a str),
}

/// A ledger's names in apply order: `applied_at`, ties in file order.
#[derive(Debug, Default)]
pub(crate) struct ApplyOrder(std::collections::HashMap<String, i64>);

impl ApplyOrder {
    /// Each name with how many rows were applied strictly before it.
    pub(crate) async fn read(pool: &crate::sql::Pool, ledger: &str) -> Result<Self, MigrateError> {
        let sql = format!(
            "SELECT l1.name, (SELECT COUNT(*) FROM {ledger} l2 \
             WHERE l2.applied_at < l1.applied_at) FROM {ledger} l1"
        );
        let rows: Vec<(String, i64)> = crate::sql::raw_query_pool(&sql, Vec::new(), pool).await?;
        Ok(Self(rows.into_iter().collect()))
    }

    /// [`Self::read`], empty while the ledger does not exist yet.
    #[cfg(feature = "tenancy")]
    pub(crate) async fn read_or_empty(
        pool: &crate::sql::Pool,
        ledger: &str,
    ) -> Result<Self, MigrateError> {
        if try_table_exists_here(pool, ledger).await? {
            Self::read(pool, ledger).await
        } else {
            Ok(Self::default())
        }
    }
}

/// A rollback's files, newest applied first, each with its folder.
#[derive(Debug, Default)]
pub(crate) struct RollbackPlan {
    pub(crate) unapply: Vec<(std::path::PathBuf, Migration)>,
    /// Other folders' files applied after an `After` target; left applied.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) kept: Vec<String>,
}

impl Rollback<'_> {
    /// Plan over `dirs`' files by apply order. A name in two folders that
    /// the plan touches is refused, so nothing is unapplied.
    pub(crate) fn plan(
        self,
        dirs: &[std::path::PathBuf],
        order: &ApplyOrder,
    ) -> Result<RollbackPlan, MigrateError> {
        let mut files: Vec<(usize, Migration)> = Vec::new();
        for (folder, dir) in dirs.iter().enumerate() {
            files.extend(file::list_dir(dir)?.into_iter().map(|m| (folder, m)));
        }
        let mut applied: Vec<(i64, usize)> = files
            .iter()
            .enumerate()
            .filter_map(|(at, (_, m))| order.0.get(&m.name).map(|&r| (r, at)))
            .collect();
        applied.sort_unstable_by(|a, b| b.cmp(a));
        let mut kept = Vec::new();
        let picked: Vec<usize> = match self {
            Rollback::Steps(n) => applied.iter().take(n).map(|&(_, at)| at).collect(),
            Rollback::After(target) => {
                let mut homes = files
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, m))| m.name == target);
                let (t, folder) = match (homes.next(), homes.next()) {
                    (Some((t, (folder, _))), None) => (t, *folder),
                    (None, _) => {
                        return Err(MigrateError::Validation(format!(
                            "target migration `{target}` not found"
                        )))
                    }
                    (Some(_), Some(_)) => return Err(in_two_folders(target)),
                };
                // An unapplied target has no apply time: later by name, in its folder.
                let key = order.0.get(target).map(|&r| (r, t));
                let mut picked = Vec::new();
                for &(r, at) in &applied {
                    let later = key.map_or(at > t, |k| (r, at) > k);
                    if !later {
                        continue;
                    }
                    if files[at].0 == folder {
                        picked.push(at);
                    } else if key.is_some() {
                        kept.push(files[at].1.name.clone());
                    }
                }
                picked
            }
        };
        let mut unapply = Vec::with_capacity(picked.len());
        for at in picked {
            let (folder, mig) = &files[at];
            if files.iter().filter(|(_, m)| m.name == mig.name).count() > 1 {
                return Err(in_two_folders(&mig.name));
            }
            unapply.push((dirs[*folder].clone(), mig.clone()));
        }
        Ok(RollbackPlan { unapply, kept })
    }
}

fn in_two_folders(name: &str) -> MigrateError {
    MigrateError::Validation(format!(
        "`{name}` is in more than one migrations folder; rename one"
    ))
}

/// Unapply `rollback`'s plan over `dirs`, newest applied first, read and run
/// under one migrate lock. Each file is unapplied against its own folder.
pub(crate) async fn rollback_pool(
    pool: &crate::sql::Pool,
    dirs: &[std::path::PathBuf],
    rollback: Rollback<'_>,
    ledger: &str,
    allow: Allow,
) -> Result<RollbackPlan, MigrateError> {
    with_migrate_lock_pool(pool, ledger, async {
        let plan = rollback.plan(dirs, &ApplyOrder::read(pool, ledger).await?)?;
        let mut places = RunPlacement::default();
        for (dir, mig) in &plan.unapply {
            unapply_locked_pool(pool, dir, &mig.name, ledger, allow, &mut places).await?;
        }
        Ok(plan)
    })
    .await
}

/// Roll back a single applied migration against either backend.
/// Refuses non-head targets (use [`downgrade`] /
/// [`migrate_to`] for ordered rollback, or
/// [`unapply_force`] to bypass).
///
/// # Errors
/// [`MigrateError`]: a driver, ledger or validation error. A target that is
/// not the head, or not applied, is refused.
pub async fn unapply(
    pool: &crate::sql::Pool,
    dir: &Path,
    name: &str,
) -> Result<Migration, MigrateError> {
    unapply_with_ledger(pool, dir, name, LEDGER_TABLE).await
}

/// Unapply a single named migration against a custom-named ledger.
/// Sibling of [`unapply`] with a custom ledger.
///
/// # Errors
/// As [`unapply`].
pub async fn unapply_with_ledger(
    pool: &crate::sql::Pool,
    dir: &Path,
    name: &str,
    ledger: &str,
) -> Result<Migration, MigrateError> {
    unapply_opts(pool, dir, name, ledger, Allow::default()).await
}

async fn unapply_opts(
    pool: &crate::sql::Pool,
    dir: &Path,
    name: &str,
    ledger: &str,
    allow: Allow,
) -> Result<Migration, MigrateError> {
    // Before the lock: a refused folder must leave no ledger behind.
    file::v1_folder(dir)?;
    with_migrate_lock_pool(pool, ledger, async {
        check_is_head_pool(pool, dir, name, ledger).await?;
        let mut places = RunPlacement::default();
        unapply_locked_pool(pool, dir, name, ledger, allow, &mut places).await
    })
    .await
}

/// Roll back any applied migration on either backend, even out of
/// order. Caller accepts responsibility for the resulting schema state.
///
/// # Errors
/// [`MigrateError`]: a driver, ledger or validation error. A target that
/// is not applied is refused.
pub async fn unapply_force(
    pool: &crate::sql::Pool,
    dir: &Path,
    name: &str,
) -> Result<Migration, MigrateError> {
    unapply_force_with_ledger(pool, dir, name, LEDGER_TABLE, Allow::default()).await
}

async fn unapply_force_with_ledger(
    pool: &crate::sql::Pool,
    dir: &Path,
    name: &str,
    ledger: &str,
    allow: Allow,
) -> Result<Migration, MigrateError> {
    // Before the lock: a refused folder must leave no ledger behind.
    file::v1_folder(dir)?;
    let mut places = RunPlacement::default();
    let unapply = unapply_locked_pool(pool, dir, name, ledger, allow, &mut places);
    with_migrate_lock_pool(pool, ledger, unapply).await
}

/// Compute the SQL `migrate(pool, dir)` would execute, without
/// running any of it.
///
/// # Errors
/// [`MigrateError`]: a driver, ledger or validation error.
pub async fn migrate_dry_run(
    pool: &crate::sql::Pool,
    dir: &Path,
) -> Result<Vec<MigrationPreview>, MigrateError> {
    migrate_dry_run_with_ledger(pool, dir, LEDGER_TABLE).await
}

/// Dry-run pending migrations against a custom-named ledger.
/// Sibling of [`migrate_dry_run`] with a custom ledger.
///
/// # Errors
/// As [`migrate_dry_run`].
pub async fn migrate_dry_run_with_ledger(
    pool: &crate::sql::Pool,
    dir: &Path,
    ledger: &str,
) -> Result<Vec<MigrationPreview>, MigrateError> {
    let all = file::list_dir(dir)?;
    preview_pending(pool, dir, &all, None, ledger, false, &[]).await
}

// ---- internal helpers ----

async fn apply_one_pool(
    pool: &crate::sql::Pool,
    mig: &Migration,
    before: &SchemaSnapshot,
    ledger: &str,
    placed: Option<&Placed>,
) -> Result<(), MigrateError> {
    refuse_duplicate_keys(pool, mig, At::new(None, placed)).await?;
    let ran = if mig.atomic {
        apply_atomic_pool(pool, mig, before, Some(ledger), placed).await
    } else {
        apply_nonatomic_pool(pool, mig, before, ledger, placed).await
    };
    Unfinished::record_partial(pool, ledger, ran).await
}

/// The record of migrations an earlier run left [`MigrateError::PartiallyApplied`],
/// beside `ledger`, made on the first one. `migrate` refuses them until
/// `migrate --fake` records them applied.
pub(crate) struct Unfinished;

impl Unfinished {
    /// The marker table for `ledger`.
    pub(crate) fn table(ledger: &str) -> String {
        format!("{}_unfinished", ledger.trim_end_matches('_'))
    }

    /// Record a run that `ran` left [`MigrateError::PartiallyApplied`], then
    /// pass it on.
    async fn record_partial(
        pool: &crate::sql::Pool,
        ledger: &str,
        ran: Result<(), MigrateError>,
    ) -> Result<(), MigrateError> {
        if let Err(MigrateError::PartiallyApplied {
            migration,
            applied,
            total,
            ..
        }) = &ran
        {
            if let Err(e) = Self::record(pool, ledger, migration, *applied, *total).await {
                tracing::error!(
                    target: "rustango::migrate::runner", migration = %migration,
                    "could not record the migration as unfinished: {e}"
                );
            }
        }
        ran
    }

    async fn record(
        pool: &crate::sql::Pool,
        ledger: &str,
        name: &str,
        applied: usize,
        total: usize,
    ) -> Result<(), MigrateError> {
        let table = Self::table(ledger);
        let create = format!(
            "CREATE TABLE IF NOT EXISTS {table} (name VARCHAR(255) PRIMARY KEY, \
             applied BIGINT NOT NULL, total BIGINT NOT NULL)"
        );
        crate::sql::raw_execute_pool(&create, Vec::new(), pool).await?;
        let insert = {
            let d = pool.dialect();
            format!(
                "INSERT INTO {table} (name, applied, total) VALUES ({}, {}, {})",
                d.placeholder(1),
                d.placeholder(2),
                d.placeholder(3),
            )
        };
        let n = |v: usize| crate::core::SqlValue::I64(i64::try_from(v).unwrap_or(i64::MAX));
        let values = vec![
            crate::core::SqlValue::String(name.to_owned()),
            n(applied),
            n(total),
        ];
        crate::sql::raw_execute_pool(&insert, values, pool).await?;
        Ok(())
    }

    /// `Err(Unfinished)` when an earlier run left pending `name` partially applied.
    async fn refuse(pool: &crate::sql::Pool, ledger: &str, name: &str) -> Result<(), MigrateError> {
        match Self::find(pool, ledger, Some(name)).await?.pop() {
            None => Ok(()),
            Some((migration, applied, total)) => Err(MigrateError::Unfinished {
                migration,
                applied,
                total,
                marker: Self::table(ledger),
            }),
        }
    }

    /// `Err(RollbackUnfinished)` when an earlier rollback of applied `name`
    /// stopped part way.
    async fn refuse_rollback(
        pool: &crate::sql::Pool,
        ledger: &str,
        name: &str,
    ) -> Result<(), MigrateError> {
        match Self::find(pool, ledger, Some(name)).await?.pop() {
            None => Ok(()),
            Some((migration, applied, total)) => Err(MigrateError::RollbackUnfinished {
                migration,
                applied,
                total,
                ledger: ledger.to_owned(),
                marker: Self::table(ledger),
            }),
        }
    }

    /// The recorded `(name, applied, total)` rows: `name`'s, or every one.
    pub(crate) async fn find(
        pool: &crate::sql::Pool,
        ledger: &str,
        name: Option<&str>,
    ) -> Result<Vec<(String, usize, usize)>, MigrateError> {
        let table = Self::table(ledger);
        if !try_table_exists_here(pool, &table).await? {
            return Ok(Vec::new());
        }
        let (filter, values) = match name {
            Some(n) => (
                format!(" WHERE name = {}", pool.dialect().placeholder(1)),
                vec![crate::core::SqlValue::String(n.to_owned())],
            ),
            None => (String::new(), Vec::new()),
        };
        let sql = format!("SELECT name, applied, total FROM {table}{filter} ORDER BY name");
        let rows: Vec<(String, i64, i64)> = crate::sql::raw_query_pool(&sql, values, pool).await?;
        let n = |v: i64| usize::try_from(v).unwrap_or_default();
        Ok(rows
            .into_iter()
            .map(|(name, applied, total)| (name, n(applied), n(total)))
            .collect())
    }

    /// Drop `name`'s record: it is applied now.
    async fn clear(pool: &crate::sql::Pool, ledger: &str, name: &str) -> Result<(), MigrateError> {
        let table = Self::table(ledger);
        if !try_table_exists_here(pool, &table).await? {
            return Ok(());
        }
        let sql = format!(
            "DELETE FROM {table} WHERE name = {}",
            pool.dialect().placeholder(1)
        );
        crate::sql::raw_execute_pool(
            &sql,
            vec![crate::core::SqlValue::String(name.to_owned())],
            pool,
        )
        .await?;
        Ok(())
    }
}

/// Refuse, before any DDL, a unique key that rows already repeat: the index
/// would fail midway (MySQL keeps what ran). Each probe scans the table.
/// Stops at the first data step, which may remove the duplicates; skips keys
/// on tables or columns this migration makes or renames.
async fn refuse_duplicate_keys(
    pool: &crate::sql::Pool,
    mig: &Migration,
    at: At<'_>,
) -> Result<(), MigrateError> {
    use super::diff::SchemaChange as SC;
    let mut new_tables: Vec<&str> = Vec::new();
    let mut new_columns: Vec<(&str, &str)> = Vec::new();
    for op in &mig.forward {
        let Operation::Schema(change) = op else {
            return Ok(());
        };
        let (name, table, columns): (&str, &str, Vec<&str>) = match change {
            SC::CreateTable(t)
            | SC::CreateM2MTable { through: t, .. }
            | SC::RenameTable { new_name: t, .. } => {
                new_tables.push(t);
                continue;
            }
            SC::AddColumn { table, column }
            | SC::RenameColumn {
                table,
                new_column: column,
                ..
            } => {
                new_columns.push((table, column));
                continue;
            }
            SC::CreateIndex {
                name,
                table,
                columns,
                unique: true,
                where_clause: None,
                ..
            } => (name, table, columns.iter().map(String::as_str).collect()),
            SC::AlterColumnUnique {
                table,
                column,
                unique: true,
            } => (column, table, vec![column.as_str()]),
            _ => continue,
        };
        if new_tables.contains(&table) || columns.iter().any(|c| new_columns.contains(&(table, *c)))
        {
            continue;
        }
        let target = at.placed_only().table(table);
        match super::ensure::has_duplicate_keys_at(pool, target, &columns, None, None).await {
            Ok(false) => {}
            Ok(true) => {
                let q = |n: &str| pool.dialect().quote_ident(n);
                let cols: Vec<String> = columns.iter().map(|c| q(c)).collect();
                let set: Vec<String> = cols.iter().map(|c| format!("{c} IS NOT NULL")).collect();
                let cols = cols.join(", ");
                return Err(MigrateError::Validation(format!(
                    "{}: cannot add unique `{name}` on `{table}`: existing rows repeat those \
                     values. Remove the extra rows, then run migrate again. They are:\n  \
                     SELECT {cols}, COUNT(*) FROM {} WHERE {} GROUP BY {cols} HAVING COUNT(*) > 1",
                    mig.name,
                    q(table),
                    set.join(" AND "),
                )));
            }
            Err(e) => tracing::warn!(
                target: "rustango::migrate",
                migration = %mig.name,
                "duplicate check for unique `{name}` on `{table}` skipped: {e}"
            ),
        }
    }
    Ok(())
}

async fn unapply_all_in_order_pool(
    pool: &crate::sql::Pool,
    dir: &Path,
    all: &[Migration],
    applied: &HashSet<String>,
    ledger: &str,
    allow: Allow,
) -> Result<Vec<Migration>, MigrateError> {
    let mut to_unapply: Vec<Migration> = all
        .iter()
        .filter(|m| applied.contains(&m.name))
        .cloned()
        .collect();
    to_unapply.reverse();
    let mut touched = Vec::with_capacity(to_unapply.len());
    let mut places = RunPlacement::default();
    for mig in to_unapply {
        unapply_locked_pool(pool, dir, &mig.name, ledger, allow, &mut places).await?;
        touched.push(mig);
    }
    Ok(touched)
}

/// `unapply`'s body without acquiring the migrate lock — used
/// by `migrate_to` and `downgrade` which already hold it.
async fn unapply_locked_pool(
    pool: &crate::sql::Pool,
    dir: &Path,
    name: &str,
    ledger: &str,
    allow: Allow,
    places: &mut RunPlacement,
) -> Result<Migration, MigrateError> {
    let all = file::list_dir(dir)?;
    let target = all
        .iter()
        .find(|m| m.name == name)
        .cloned()
        .ok_or_else(|| {
            MigrateError::Validation(format!("migration `{name}` not found in {}", dir.display()))
        })?;

    // Its inverse would undo what it never ran, or what a squash holds now.
    let applied = applied_set_with_ledger(pool, ledger).await?;
    if !applied.contains(name) {
        return Err(replaced_by(&all, &applied, name).map_or_else(
            || MigrateError::Validation(format!("migration `{name}` is not applied")),
            |squash| replaced_error(name, squash),
        ));
    }
    // Rerun from the top, the inverse would repeat what committed.
    Unfinished::refuse_rollback(pool, ledger, name).await?;
    let prev_snapshot = prev_snapshot(&all, &target, dir)?;

    let inverted = invert_migration(&target, &prev_snapshot, allow)?;
    let placed = places
        .placed(pool, &[&prev_snapshot, &target.snapshot])
        .await?;
    let after = super::make::rollback_snapshot(&all, &applied, &target, prev_snapshot);
    let placed = placed.as_ref();
    let ran = if target.atomic {
        unapply_atomic_pool(pool, &target, &inverted, &after, ledger, placed).await
    } else {
        unapply_nonatomic_pool(pool, &target, &inverted, &after, ledger, placed).await
    };
    Unfinished::record_partial(pool, ledger, ran).await?;

    Ok(target)
}

async fn check_is_head_pool(
    pool: &crate::sql::Pool,
    dir: &Path,
    name: &str,
    ledger: &str,
) -> Result<(), MigrateError> {
    let applied = applied_set_with_ledger(pool, ledger).await?;
    if !applied.contains(name) {
        return Ok(());
    }
    let all = file::list_dir(dir)?;
    let head = all
        .iter()
        .rev()
        .find(|m| applied.contains(&m.name))
        .map(|m| m.name.as_str());
    match head {
        Some(h) if h == name => Ok(()),
        Some(h) => Err(MigrateError::Validation(format!(
            "refusing to unapply `{name}` out of order: current head is `{h}`. \
             Use `downgrade(pool, dir, n)` / `migrate_to(pool, dir, target)` for \
             ordered rollback, or `unapply_force` to bypass.",
        ))),
        None => Ok(()),
    }
}

async fn unapply_atomic_pool(
    pool: &crate::sql::Pool,
    target: &Migration,
    inverted: &[Operation],
    snapshot: &SchemaSnapshot,
    ledger: &str,
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(unused_variables)
    )]
    placed: Option<&Placed>,
) -> Result<(), MigrateError> {
    tracing::info!(target: "rustango::migrate::runner", migration = %target.name, "unapplying (atomic)");
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(unused_variables)
    )]
    let schema = super::ensure::creation_schema(pool).await?;
    #[cfg_attr(
        not(any(feature = "postgres", feature = "mysql")),
        allow(unused_variables)
    )]
    let at = At::new(schema.as_deref(), placed);
    match pool {
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(pg) => {
            let empty = EmptyTables::probe(pool, inverted, snapshot, at).await;
            let lock = super::TableLockTimeout::current();
            let mut table: Option<&str> = None;
            let ran: Result<(), MigrateError> = async {
                let mut tx = pg_lock_bounded_tx(pg, lock).await?;
                let mut deferred_fks: Vec<String> = Vec::new();
                // A rollback undoes the drops too, so these need no restore log.
                let mut moved: Vec<String> = Vec::new();
                for op in inverted {
                    match op {
                        Operation::Schema(change) => {
                            table = Some(change.table());
                            let step = render_step(
                                change,
                                inverted,
                                &target.snapshot,
                                snapshot,
                                pool.dialect(),
                                at,
                                &empty,
                            )?;
                            for stmt in pg_statements(&mut tx, &step, &mut moved).await? {
                                crate::sql::audited::query(stmt).execute(&mut *tx).await?;
                            }
                            deferred_fks.extend(step.batch.deferred_fks);
                        }
                        Operation::Data(d) => {
                            table = None;
                            sqlx::Executor::execute(
                                &mut *tx,
                                crate::sql::audited::raw_sql(d.sql.clone()),
                            )
                            .await?;
                        }
                        Operation::Callback(c) => return Err(callback_in_atomic(&target.name, c)),
                    }
                }
                table = None;
                for stmt in deferred_fks.into_iter().chain(moved) {
                    crate::sql::audited::query(stmt).execute(&mut *tx).await?;
                }
                crate::sql::audited::query(format!("DELETE FROM {ledger} WHERE name = $1"))
                    .bind(&target.name)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Ok(())
            }
            .await;
            ran.map_err(|e| lock.name(e, &target.name, table))?;
        }
        #[cfg(feature = "mysql")]
        crate::sql::Pool::Mysql(my) => {
            // As in `apply_atomic_pool`: only ops before the first DDL are in the tx.
            tracing::warn!(
                target: "rustango::migrate::runner", migration = %target.name,
                "MySQL commits on every DDL statement: the atomic-unapply wrapper only \
                 covers data operations before the first DDL. A failure after it leaves \
                 the schema half-reverted and needs manual recovery."
            );
            atomic_mysql(
                my,
                &target.name,
                inverted,
                &target.snapshot,
                snapshot,
                at,
                Some(LedgerWrite::Delete(ledger)),
            )
            .await?;
        }
        #[cfg(feature = "sqlite")]
        crate::sql::Pool::Sqlite(sq) => {
            atomic_sqlite(
                sq,
                &target.name,
                inverted,
                snapshot,
                Some(LedgerWrite::Delete(ledger)),
            )
            .await?;
        }
    }
    Ok(())
}

/// Apply pending migrations from an in-memory `&[(name, json)]` slice
/// against either backend.
///
/// Built for single-binary deployments where shipping a `migrations/`
/// folder alongside the binary is awkward (Docker images, scratch
/// containers, embedded systems). Pair with the
/// [`embed_migrations!`](crate::embed_migrations) proc-macro, which
/// scans a directory at compile time and emits the slice via
/// `include_str!` per file.
///
/// Each entry's first item must equal the migration's `name` field
/// — a divergence would mean the slice was hand-built incorrectly.
/// Squashes reconcile as in [`migrate`].
///
/// # Errors
/// [`MigrateError`]: a driver, ledger or validation error, and
/// [`MigrateError::Validation`] when an
/// entry key doesn't match the migration's own `name` field.
pub async fn migrate_embedded(
    pool: &crate::sql::Pool,
    embedded: &[(&str, &str)],
) -> Result<Vec<Migration>, MigrateError> {
    migrate_embedded_with_ledger(pool, embedded, LEDGER_TABLE).await
}

async fn migrate_embedded_with_ledger(
    pool: &crate::sql::Pool,
    embedded: &[(&str, &str)],
    ledger: &str,
) -> Result<Vec<Migration>, MigrateError> {
    // Parsed before the lock: an engine v2 entry creates no ledger.
    let mut all: Vec<Migration> = Vec::with_capacity(embedded.len());
    for (name, json) in embedded {
        let mig = file::parse_from(json, &format!("embedded migration `{name}`"))?;
        if mig.name != *name {
            return Err(MigrateError::Validation(format!(
                "embedded entry key `{name}` doesn't match migration `name` field `{}`",
                mig.name,
            )));
        }
        all.push(mig);
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    file::validate_chain(&all, "embedded slice")?;
    with_migrate_lock_pool(pool, ledger, async {
        apply_chain(pool, all, ledger, false, ChainOrigin::OnDisk, None).await
    })
    .await
}

async fn unapply_nonatomic_pool(
    pool: &crate::sql::Pool,
    target: &Migration,
    inverted: &[Operation],
    snapshot: &SchemaSnapshot,
    ledger: &str,
    placed: Option<&Placed>,
) -> Result<(), MigrateError> {
    crate::sql::refuse_ddl_in_block(pool, crate::sql::Ddl::NonTransactional)?;
    let callbacks = Callbacks::resolve(inverted)?;
    tracing::info!(target: "rustango::migrate::runner", migration = %target.name, "unapplying (non-atomic)");
    let schema = super::ensure::creation_schema(pool).await?;
    let at = At::new(schema.as_deref(), placed);
    let empty = EmptyTables::probe(pool, inverted, snapshot, at).await;
    let mut steps = render_steps(
        inverted,
        &target.snapshot,
        snapshot,
        pool.dialect(),
        at,
        &empty,
    )?;
    let mut deferred_fks: Vec<String> = Vec::new();
    let mut dropped = DroppedFks::default();
    let lock = super::TableLockTimeout::current();
    // Each operation commits on its own: a failure after one is partial.
    let (mut applied, mut ddl_applied) = (0usize, 0usize);
    let ran: Result<(), MigrateError> = async {
        for op in inverted {
            match op {
                Operation::Schema(change) => {
                    let step =
                        run_step_pool(pool, steps.next_step(), &mut dropped, &mut ddl_applied)
                            .await
                            .map_err(|e| lock.name(e, &target.name, Some(change.table())))?;
                    deferred_fks.extend(step);
                }
                Operation::Data(d) => {
                    execute_nonatomic_data(pool, &d.sql)
                        .await
                        .map_err(|e| lock.name(e, &target.name, None))?;
                }
                Operation::Callback(c) => {
                    callbacks.run(c, pool.clone()).await?;
                }
            }
            applied += 1;
        }
        for stmt in std::mem::take(&mut deferred_fks) {
            execute_bounded(pool, &stmt)
                .await
                .map_err(|e| lock.name(e, &target.name, None))?;
        }
        while let Some(stmt) = dropped.next() {
            execute_bounded(pool, &stmt)
                .await
                .map_err(|e| lock.name(e, &target.name, None))?;
            dropped.restored();
        }
        let placeholder = pool.dialect().placeholder(1);
        let delete_sql = format!("DELETE FROM {ledger} WHERE name = {placeholder}");
        crate::sql::raw_execute_pool(
            &delete_sql,
            ::std::vec![crate::core::SqlValue::String(target.name.clone())],
            pool,
        )
        .await?;
        Ok(())
    }
    .await;
    let total = inverted.len();
    ran.map_err(|e| partially_applied(&target.name, applied, total, ddl_applied, e))
}

#[cfg(test)]
mod tests {
    /// A lock check still waiting on a slow reply when the run ends gets
    /// its reply, and a slow check during the run is no lost lock.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    #[tokio::test]
    async fn a_slow_lock_check_is_never_cut_off() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;
        async fn run(body_ms: u64, replies: Arc<AtomicUsize>) -> Result<i32, super::MigrateError> {
            let body = Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(body_ms)).await;
                Ok(7)
            });
            let mut conn = ();
            super::while_held(
                &mut conn,
                body,
                Duration::from_millis(5),
                Duration::from_secs(5),
                move |_: &mut ()| {
                    let replies = Arc::clone(&replies);
                    Box::pin(async move {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        replies.fetch_add(1, Ordering::SeqCst);
                        Ok(true)
                    })
                },
            )
            .await
            .result
        }
        let replies = Arc::new(AtomicUsize::new(0));
        let ended = run(30, Arc::clone(&replies)).await;
        assert_eq!(ended.expect("run ends while a check waits"), 7);
        assert_eq!(
            replies.load(Ordering::SeqCst),
            1,
            "the check was dropped mid-reply"
        );
        let slow = run(400, Arc::clone(&replies)).await;
        assert_eq!(slow.expect("slow checks mid-run"), 7);
        assert!(replies.load(Ordering::SeqCst) >= 3);
    }

    /// A lock check that never answers is a lost lock once its timeout
    /// passes, and the session is marked silent so nothing waits on it.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    #[tokio::test]
    async fn a_silent_lock_check_is_a_lost_lock() {
        use std::time::Duration;
        let body = Box::pin(async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        });
        let mut conn = ();
        let run = tokio::time::timeout(
            Duration::from_secs(5),
            super::while_held(
                &mut conn,
                body,
                Duration::from_millis(5),
                Duration::from_millis(200),
                |_: &mut ()| Box::pin(std::future::pending()),
            ),
        )
        .await
        .expect("a silent check must not hang the run");
        assert!(!run.answers);
        let e = run.result.expect_err("lost");
        assert!(e.to_string().contains("lock lost"), "{e}");
    }

    /// A schema scope takes the key v1 takes for that schema (6.6): v1 and
    /// v2 runs on one tenant exclude each other; two schemas never share one.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_schema_scope_takes_v1s_key() {
        use super::{lock_key_for_schema, lock_key_of, LockScope};
        let t1 = lock_key_of(&LockScope::Schema("t1".into())).unwrap();
        assert_eq!(t1, lock_key_for_schema(Some("t1")));
        assert_ne!(t1, lock_key_of(&LockScope::Schema("t2".into())).unwrap());
        assert_eq!(
            lock_key_of(&LockScope::Schema("public".into())),
            Some(super::MIGRATE_LOCK_KEY)
        );
        let fleet = lock_key_of(&LockScope::Fleet).unwrap();
        assert_ne!(fleet, t1);
        assert_ne!(fleet, super::MIGRATE_LOCK_KEY);
        assert_eq!(lock_key_of(&LockScope::Session), None);
    }

    /// The list names each engine v2 table under the name `v2_ledger` derives.
    #[test]
    fn ledger_tables_hold_the_v2_names() {
        let names: Vec<&str> = super::LEDGER_TABLES.iter().map(|t| t.name).collect();
        let v2 = super::v2_ledger(super::LEDGER_TABLE);
        assert_eq!(v2, "__rustango_migrations_v2");
        let unfinished =
            [super::LEDGER_TABLE, super::SYSTEM_LEDGER_TABLE].map(super::Unfinished::table);
        let mut want = vec![super::LEDGER_TABLE, super::SYSTEM_LEDGER_TABLE];
        want.extend(unfinished.iter().map(String::as_str));
        let system = crate::migrate::v2::ledger::SYSTEM_LEDGER;
        let derived: Vec<String> = [v2.as_str(), system]
            .iter()
            .flat_map(|t| {
                ["", "_progress", "_undo", "_events"]
                    .iter()
                    .map(move |s| format!("{t}{s}"))
            })
            .collect();
        want.extend(derived.iter().map(String::as_str));
        assert_eq!(names, want);
        assert!(names.iter().all(|n| n.len() <= 63), "{names:?}");
        assert_eq!(super::v2_ledger("app_ledger"), "app_ledger_v2");
    }

    /// Each engine refuses a ledger only for its own tables: v1 for its
    /// marker, v2 for `<ledger>_v2_progress`; MySQL refuses them, Postgres cuts them.
    #[test]
    fn a_ledger_too_long_for_its_tables_is_refused() {
        let v1_fits = "l".repeat(52);
        let v1_long = "l".repeat(53);
        assert!(super::refuse_long_v1_ledger(&v1_fits).is_ok());
        let e = super::refuse_long_v1_ledger(&v1_long).expect_err("too long");
        assert!(matches!(e, super::MigrateError::Validation(_)), "{e}");
        // A v1 builder takes a ledger only engine v2 could not name.
        let fits: &'static str = Box::leak(v1_fits.clone().into_boxed_str());
        let _ = super::Builder::new().ledger(fits);
        let long: &'static str = Box::leak(v1_long.into_boxed_str());
        assert!(std::panic::catch_unwind(|| super::Builder::new().ledger(long)).is_err());
        let v2 = |n: usize| super::super::v2::ledger::Ledger::for_base(&"l".repeat(n));
        assert!(v2(51).refuse_long().is_ok());
        let e = v2(52).refuse_long().expect_err("too long");
        assert!(e.to_string().contains("_v2_progress"), "{e}");
    }

    /// A failure after a statement of the first op committed is partial: a
    /// rerun would repeat that statement.
    #[test]
    fn a_committed_statement_of_the_first_op_is_partial() {
        let e = super::partially_applied("m", 0, 2, 1, super::MigrateError::Validation("x".into()));
        assert!(
            matches!(
                e,
                super::MigrateError::PartiallyApplied {
                    applied: 0,
                    ddl_applied: 1,
                    ..
                }
            ),
            "{e}"
        );
        let e = super::partially_applied("m", 0, 2, 0, super::MigrateError::Validation("x".into()));
        assert!(matches!(e, super::MigrateError::Validation(_)), "{e}");
    }

    /// GET_LOCK's NULL is a server error, not "held elsewhere": polling it would spin forever.
    #[test]
    fn mysql_get_lock_null_is_an_error() {
        assert!(super::mysql_lock_taken(Some(1)).unwrap());
        assert!(!super::mysql_lock_taken(Some(0)).unwrap());
        assert!(super::mysql_lock_taken(None).is_err());
    }

    /// Only the FK restore failed after the last range committed the ledger
    /// row: the migration is applied, so the run is `Ok`.
    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_restore_failure_after_the_ledger_commit_is_ok() {
        use super::{MigrateError, SegmentFailed};
        let failed = |committed| SegmentFailed {
            committed,
            error: MigrateError::Validation("restore".into()),
        };
        assert!(failed(true).outcome("m", true, 2, 1, 2).is_ok());
        assert!(failed(false).outcome("m", true, 0, 0, 2).is_err());
        assert!(matches!(
            failed(true).outcome("m", false, 1, 1, 2),
            Err(MigrateError::PartiallyApplied { applied: 1, .. })
        ));
    }

    /// A failed table probe is an error, never "dropped" (which fakes a squash).
    #[tokio::test]
    async fn a_failed_table_probe_is_an_error() {
        use crate::testkit::matrix::Backend;
        let drop = crate::migrate::SchemaChange::DropTable("gone".into());
        for backend in [Backend::Postgres, Backend::MySql, Backend::Sqlite] {
            let Some(pool) = backend.pool().await else {
                continue;
            };
            pool.close().await;
            let got = super::applied_counts(&pool, &[&drop], None).await;
            assert!(got.is_err(), "{backend:?}: {got:?}");
        }
    }

    /// SQLite finds `CaseT` under any case, so the check must too.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_table_resolves_in_any_case() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        crate::sql::raw_execute_pool("CREATE TABLE CaseT (id INTEGER)", Vec::new(), &pool)
            .await
            .unwrap();
        assert!(super::try_table_resolves(&pool, "caset").await.unwrap());
        assert!(!super::try_table_resolves(&pool, "other").await.unwrap());
    }

    /// MySQL refuses to drop an FK column (1828); its FK goes first.
    #[cfg(feature = "mysql")]
    #[test]
    fn render_between_drops_the_fk_before_its_column() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        let table = |with_fk: bool| {
            let mut fields = vec![
                serde_json::json!({ "name": "id", "column": "id", "ty": "i64",
                "nullable": false, "primary_key": true }),
            ];
            if with_fk {
                fields.push(
                    serde_json::json!({ "name": "p", "column": "p_id", "ty": "i64",
                    "nullable": true, "primary_key": false,
                    "fk": { "kind": "fk", "to": "parent", "on": "id" } }),
                );
            }
            serde_json::json!({ "name": "child", "model": "Child", "fields": fields })
        };
        let snap = |with_fk: bool| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [table(with_fk)] })).unwrap()
        };
        let drop = [SchemaChange::DropColumn {
            table: "child".into(),
            column: "p_id".into(),
        }];
        let out =
            super::render_changes_between(&drop, &snap(true), &snap(false), &crate::sql::MySql)
                .unwrap();
        assert!(out[0].contains("DROP FOREIGN KEY"), "{out:?}");
        assert!(out[1].contains("DROP COLUMN `p_id`"), "{out:?}");
    }

    /// The index an FK uses drops after the FK, which comes back.
    #[test]
    fn render_between_drops_the_fk_around_its_index() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        let snap = |indexed: bool| -> SchemaSnapshot {
            let indexes = if indexed {
                serde_json::json!([{ "name": "child_p_idx", "table": "child",
                    "columns": ["p_id"], "unique": false }])
            } else {
                serde_json::json!([])
            };
            serde_json::from_value(serde_json::json!({ "tables": [{
                "name": "child", "model": "Child", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true },
                    { "name": "p", "column": "p_id", "ty": "i64",
                      "nullable": true, "primary_key": false,
                      "fk": { "kind": "fk", "to": "parent", "on": "id" } }] }],
                "indexes": indexes }))
            .unwrap()
        };
        let drop = [SchemaChange::DropIndex {
            name: "child_p_idx".into(),
            table: "child".into(),
        }];
        let out =
            super::render_changes_between(&drop, &snap(true), &snap(false), &crate::sql::MySql)
                .unwrap();
        assert!(out[0].contains("DROP FOREIGN KEY"), "{out:?}");
        assert!(out[1].starts_with("DROP INDEX"), "{out:?}");
        assert!(out[2].contains("ADD CONSTRAINT"), "{out:?}");
        let pg =
            super::render_changes_between(&drop, &snap(true), &snap(false), &crate::sql::Postgres)
                .unwrap();
        assert_eq!(pg.len(), 1, "PG needs no index under an FK: {pg:?}");
    }

    /// The second of two index drops is the one the FK needs: the
    /// first no longer serves it once dropped.
    #[test]
    fn render_between_takes_the_fk_off_for_the_last_index() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        let snap = |indexed: bool| -> SchemaSnapshot {
            let indexes = if indexed {
                serde_json::json!([
                    { "name": "idx_a", "table": "child", "columns": ["p_id", "x"], "unique": false },
                    { "name": "idx_b", "table": "child", "columns": ["p_id", "y"], "unique": false }])
            } else {
                serde_json::json!([])
            };
            serde_json::from_value(serde_json::json!({ "tables": [{
                "name": "child", "model": "Child", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true },
                    { "name": "p", "column": "p_id", "ty": "i64",
                      "nullable": true, "primary_key": false,
                      "fk": { "kind": "fk", "to": "parent", "on": "id" } }] }],
                "indexes": indexes }))
            .unwrap()
        };
        let drop = |name: &str| SchemaChange::DropIndex {
            name: name.into(),
            table: "child".into(),
        };
        let out = super::render_changes_between(
            &[drop("idx_a"), drop("idx_b")],
            &snap(true),
            &snap(false),
            &crate::sql::MySql,
        )
        .unwrap();
        assert!(out[0].starts_with("DROP INDEX `idx_a`"), "{out:?}");
        assert!(out[1].contains("DROP FOREIGN KEY"), "{out:?}");
        assert!(out[2].starts_with("DROP INDEX `idx_b`"), "{out:?}");
        assert!(out[3].contains("ADD CONSTRAINT"), "{out:?}");
        assert_eq!(out.len(), 4, "{out:?}");
    }

    /// `product.p1` on `(a, b)` to `parent`, as a migration drops it.
    fn p1_drop() -> super::CompositeFkRef {
        super::CompositeFkRef {
            table: "product".into(),
            name: "p1".into(),
            declared: Some(super::DeclaredFk {
                columns: vec!["a".into(), "b".into()],
                to: "parent".into(),
            }),
            declared_indexes: Vec::new(),
            moved: false,
        }
    }

    fn live(name: &str, columns: &[&str], to: &str) -> super::CatalogFk {
        super::CatalogFk {
            name: name.into(),
            fk: super::DeclaredFk {
                columns: columns.iter().map(|c| (*c).to_owned()).collect(),
                to: to.into(),
            },
        }
    }

    /// Two FKs on its columns and target: only the one its name gives drops.
    #[test]
    fn composite_drop_prefers_its_name() {
        let found = p1_drop()
            .live_names(vec![
                live("product_p1_fkey", &["a", "b"], "parent"),
                live("p2_by_hand", &["a", "b"], "parent"),
            ])
            .unwrap();
        assert_eq!(found, ["product_p1_fkey"]);
    }

    /// Several unnamed candidates (a renamed table) are refused, not all dropped.
    #[test]
    fn composite_drop_refuses_several_unnamed() {
        let err = p1_drop()
            .live_names(vec![
                live("item_p1_fkey", &["a", "b"], "parent"),
                live("item_p2_fkey", &["a", "b"], "parent"),
            ])
            .unwrap_err();
        assert!(
            err.contains("item_p1_fkey") && err.contains("item_p2_fkey"),
            "{err}"
        );
    }

    /// Another target, or the columns in another order, is another FK.
    #[test]
    fn composite_drop_matches_target_and_column_order() {
        let found = p1_drop()
            .live_names(vec![
                live("item_p1_fkey", &["a", "b"], "parent"),
                live("item_p2_fkey", &["a", "b"], "other"),
                live("item_p3_fkey", &["b", "a"], "parent"),
            ])
            .unwrap();
        assert_eq!(found, ["item_p1_fkey"]);
    }

    /// A composite FK an earlier rename of its FK column moved off counts as
    /// moved, so its later drop finding nothing is not an error.
    #[test]
    fn rename_of_an_fk_column_moves_its_composite_fk() {
        use crate::migrate::{Operation, SchemaChange as SC, SchemaSnapshot};
        let snap = |org: &str, composite: bool| -> SchemaSnapshot {
            let col = |c: &str| {
                serde_json::json!({ "name": c, "column": c, "ty": "i64",
                    "nullable": false, "primary_key": c == "id" })
            };
            let mut fk = col(org);
            fk["fk"] = serde_json::json!({ "kind": "fk", "to": "org", "on": "id" });
            let mut child = serde_json::json!({ "name": "member", "model": "Member",
                "fields": [col("id"), fk, col("b")] });
            if composite {
                child["composite_fks"] = serde_json::json!([{ "name": "ob", "to": "org",
                    "from": [org, "b"], "on": ["id", "b"] }]);
            }
            serde_json::from_value(serde_json::json!({ "tables": [
                { "name": "org", "model": "Org", "fields": [col("id"), col("b")] }, child],
                "indexes": [{ "name": "org_id_b", "table": "org",
                    "columns": ["id", "b"], "unique": true }] }))
            .unwrap()
        };
        let (before, after) = (snap("org", true), snap("organization", false));
        let rename = Operation::Schema(SC::RenameColumn {
            table: "member".into(),
            old_column: "org".into(),
            new_column: "organization".into(),
        });
        let drop = Operation::Schema(SC::DropCompositeFk {
            table: "member".into(),
            name: "ob".into(),
        });
        let moved = |ops: &[Operation], dialect: &dyn crate::sql::Dialect| {
            let Operation::Schema(change) = ops.last().unwrap() else {
                unreachable!()
            };
            let step = super::render_step(
                change,
                ops,
                &before,
                &after,
                dialect,
                super::At::default(),
                &super::EmptyTables::default(),
            )
            .unwrap();
            step.drop_composite_fks[0].moved
        };
        let both = [rename, drop.clone()];
        assert!(moved(&both, &crate::sql::MySql), "MySQL");
        assert!(moved(&both, &crate::sql::Postgres), "PG");
        assert!(!moved(&[drop], &crate::sql::MySql), "no rename, not moved");
    }

    /// A composite FK only the dropped index serves comes off around it,
    /// though another index starts with its first column.
    #[test]
    fn render_between_drops_a_composite_fk_around_its_index() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        // `other`: one more index on the table, which may serve the FK too.
        let snap = |indexed: bool, other: &[&str]| -> SchemaSnapshot {
            let mut indexes = vec![serde_json::json!({ "name": "child_p_idx",
                "table": "child", "columns": ["p_id"], "unique": false })];
            if indexed {
                indexes.push(
                    serde_json::json!({ "name": "child_pc_idx", "table": "child",
                    "columns": ["p_id", "code", "n"], "unique": false }),
                );
            }
            if !other.is_empty() {
                indexes.push(serde_json::json!({ "name": "child_other_idx",
                    "table": "child", "columns": other, "unique": false }));
            }
            let col = |c: &str| {
                serde_json::json!({ "name": c, "column": c, "ty": "i64",
                "nullable": true, "primary_key": false })
            };
            serde_json::from_value(serde_json::json!({ "tables": [{
                "name": "child", "model": "Child", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true },
                    col("p_id"), col("code"), col("n")],
                "composite_fks": [{ "name": "child_pc_fk", "to": "parent",
                    "from": ["p_id", "code"], "on": ["id", "code"] }] }],
                "indexes": indexes }))
            .unwrap()
        };
        let drop = [SchemaChange::DropIndex {
            name: "child_pc_idx".into(),
            table: "child".into(),
        }];
        let render = |other: &[&str]| {
            super::render_changes_between(
                &drop,
                &snap(true, other),
                &snap(false, other),
                &crate::sql::MySql,
            )
            .unwrap()
        };
        // `(code, p_id)` has the FK's columns in the wrong order.
        for other in [&[][..], &["code", "p_id"]] {
            let out = render(other);
            assert!(
                out[0].contains("DROP FOREIGN KEY `child_child_pc_fk_fkey`"),
                "{out:?}"
            );
            assert!(out[1].starts_with("DROP INDEX"), "{out:?}");
            assert!(
                out[2].contains("ADD CONSTRAINT `child_child_pc_fk_fkey`"),
                "{out:?}"
            );
            assert_eq!(out.len(), 3, "{out:?}");
        }
        let out = render(&["p_id", "code"]);
        assert_eq!(out.len(), 1, "another index serves it: {out:?}");
        assert!(out[0].starts_with("DROP INDEX"), "{out:?}");
    }

    /// A renamed FK column's FK comes back under the new name, once
    /// even when a later op re-adds it.
    #[test]
    fn render_between_renames_an_fk_once() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        let snap = |column: &str, on_delete: &str| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [
                { "name": "author", "model": "Author", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true }] },
                { "name": "book", "model": "Book", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true },
                    { "name": column, "column": column, "ty": "i64", "nullable": true,
                      "primary_key": false, "fk": { "kind": "fk", "to": "author",
                      "on": "id", "on_delete": on_delete } }] }] }))
            .unwrap()
        };
        let rename = SchemaChange::RenameColumn {
            table: "book".into(),
            old_column: "author_id".into(),
            new_column: "writer_id".into(),
        };
        let on_delete = SchemaChange::AlterFkOnDelete {
            table: "book".into(),
            column: "writer_id".into(),
            from: Some("CASCADE".into()),
            to: Some("SET NULL".into()),
        };
        let before = snap("author_id", "CASCADE");
        for dialect in [
            &crate::sql::Postgres as &dyn crate::sql::Dialect,
            &crate::sql::MySql,
        ] {
            let out = super::render_changes_between(
                std::slice::from_ref(&rename),
                &before,
                &snap("writer_id", "CASCADE"),
                dialect,
            )
            .unwrap();
            assert!(out[0].contains("book_author_id_fkey"), "{out:?}");
            assert!(out[2].contains("ADD CONSTRAINT") && out[2].contains("book_writer_id_fkey"));
            assert_eq!(out.len(), 3, "{out:?}");
            let both = [rename.clone(), on_delete.clone()];
            let out = super::render_changes_between(
                &both,
                &before,
                &snap("writer_id", "SET NULL"),
                dialect,
            )
            .unwrap();
            let adds = out.iter().filter(|s| s.contains("ADD CONSTRAINT")).count();
            assert_eq!(adds, 1, "{out:?}");
            // The ON DELETE op drops the FK under the name it still has.
            assert!(out[1].contains("DROP") && out[1].contains("book_author_id_fkey"));
            // Renamed again after: each op drops the name the FK has then.
            let chain = [
                rename.clone(),
                on_delete.clone(),
                SchemaChange::RenameColumn {
                    table: "book".into(),
                    old_column: "writer_id".into(),
                    new_column: "owner_id".into(),
                },
            ];
            let out = super::render_changes_between(
                &chain,
                &before,
                &snap("owner_id", "SET NULL"),
                dialect,
            )
            .unwrap();
            let fk_ops: Vec<&str> = out
                .iter()
                .filter_map(|s| {
                    let op = if s.contains("ADD CONSTRAINT") {
                        "add"
                    } else if s.contains("DROP CONSTRAINT") || s.contains("DROP FOREIGN KEY") {
                        "drop"
                    } else {
                        return None;
                    };
                    ["author_id", "writer_id", "owner_id"]
                        .into_iter()
                        .find(|c| s.contains(&format!("book_{c}_fkey")))
                        .map(|_| op)
                })
                .collect();
            // The last rename adds it back once, under the end name.
            assert_eq!(fk_ops, ["drop", "add"], "{out:?}");
            let named = |i: usize, c: &str| {
                out.iter()
                    .filter(|s| s.contains("CONSTRAINT") || s.contains("FOREIGN KEY"))
                    .nth(i)
                    .is_some_and(|s| s.contains(&format!("book_{c}_fkey")))
            };
            assert!(named(0, "author_id") && named(1, "owner_id"), "{out:?}");
        }
    }

    /// MySQL: the preview shows the referencing FKs apply drops, from the
    /// catalog, before it retypes the key they point at.
    #[test]
    fn render_between_drops_the_fks_on_a_retyped_key() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        let snap = |ty: &str| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [
                { "name": "author", "model": "Author", "fields": [
                    { "name": "id", "column": "id", "ty": ty,
                      "nullable": false, "primary_key": true }] },
                { "name": "book", "model": "Book", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true },
                    { "name": "author_id", "column": "author_id", "ty": ty,
                      "nullable": false, "primary_key": false,
                      "fk": { "kind": "fk", "to": "author", "on": "id" } }] }] }))
            .unwrap()
        };
        let widen = [SchemaChange::AlterColumnType {
            table: "author".into(),
            column: "id".into(),
            from: "i32".into(),
            to: "i64".into(),
        }];
        let out =
            super::render_changes_between(&widen, &snap("i32"), &snap("i64"), &crate::sql::MySql)
                .unwrap();
        let at = |p: &str| out.iter().position(|s| s.contains(p));
        let drop = at("ALTER TABLE `book` DROP FOREIGN KEY `book_author_id_fkey`");
        let modify = at("ALTER TABLE `author` MODIFY");
        assert!(drop.is_some() && drop < modify, "{out:?}");
        assert!(
            at("ADD CONSTRAINT `book_author_id_fkey`") > modify,
            "{out:?}"
        );
    }

    /// MySQL: a retyped FK column renamed later comes back once, after the
    /// key it references is retyped too, not before it (MySQL error 3780).
    #[test]
    fn render_between_readds_a_retyped_renamed_fk_after_its_key() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        let snap = |ty: &str, column: &str| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [
                { "name": "parent", "model": "Parent", "fields": [
                    { "name": "id", "column": "id", "ty": ty,
                      "nullable": false, "primary_key": true }] },
                { "name": "child", "model": "Child", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true },
                    { "name": column, "column": column, "ty": ty, "nullable": false,
                      "primary_key": false,
                      "fk": { "kind": "fk", "to": "parent", "on": "id" } }] }] }))
            .unwrap()
        };
        let retype = |table: &str, column: &str| SchemaChange::AlterColumnType {
            table: table.into(),
            column: column.into(),
            from: "i32".into(),
            to: "i64".into(),
        };
        let changes = [
            retype("child", "a"),
            retype("parent", "id"),
            SchemaChange::RenameColumn {
                table: "child".into(),
                old_column: "a".into(),
                new_column: "b".into(),
            },
        ];
        let out = super::render_changes_between(
            &changes,
            &snap("i32", "a"),
            &snap("i64", "b"),
            &crate::sql::MySql,
        )
        .unwrap();
        let at = |p: &dyn Fn(&String) -> bool| out.iter().position(|s| p(s));
        let key = at(&|s| s.starts_with("ALTER TABLE `parent` MODIFY")).expect("key MODIFY");
        let adds: Vec<usize> = (0..out.len())
            .filter(|&i| out[i].contains("ADD CONSTRAINT"))
            .collect();
        assert_eq!(adds.len(), 1, "{out:?}");
        assert!(
            adds[0] > key,
            "FK re-added before its key's retype: {out:?}"
        );
        assert!(out[adds[0]].contains("`child_b_fkey`"), "{out:?}");
    }

    /// MySQL: a retyped FK column whose table is renamed later comes back
    /// after its key's retype, under the end name (MySQL error 3780).
    #[test]
    fn render_between_readds_a_retyped_fk_of_a_renamed_table_after_its_key() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        let snap = |ty: &str, child: &str| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [
                { "name": "parent", "model": "Parent", "fields": [
                    { "name": "id", "column": "id", "ty": ty,
                      "nullable": false, "primary_key": true }] },
                { "name": child, "model": "Child", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true },
                    { "name": "a", "column": "a", "ty": ty, "nullable": false,
                      "primary_key": false,
                      "fk": { "kind": "fk", "to": "parent", "on": "id" } }] }] }))
            .unwrap()
        };
        let retype = |table: &str, column: &str| SchemaChange::AlterColumnType {
            table: table.into(),
            column: column.into(),
            from: "i32".into(),
            to: "i64".into(),
        };
        let changes = [
            retype("child", "a"),
            retype("parent", "id"),
            SchemaChange::RenameTable {
                old_name: "child".into(),
                new_name: "kid".into(),
            },
        ];
        let out = super::render_changes_between(
            &changes,
            &snap("i32", "child"),
            &snap("i64", "kid"),
            &crate::sql::MySql,
        )
        .unwrap();
        let key = out
            .iter()
            .position(|s| s.starts_with("ALTER TABLE `parent` MODIFY"))
            .expect("key MODIFY");
        let adds: Vec<usize> = (0..out.len())
            .filter(|&i| out[i].contains("ADD CONSTRAINT"))
            .collect();
        assert_eq!(adds.len(), 1, "{out:?}");
        assert!(
            adds[0] > key,
            "FK re-added before its key's retype: {out:?}"
        );
        assert!(out[adds[0]].starts_with("ALTER TABLE `kid`"), "{out:?}");
    }

    /// An ON DELETE change before its table's rename adds no FK after it on
    /// PG or SQLite: SQLite rebuilds, and PG re-adds it in place.
    #[test]
    fn render_between_keeps_on_delete_before_rename_in_place_off_mysql() {
        use crate::migrate::{SchemaChange, SchemaSnapshot};
        let snap = |child: &str, action: &str| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [
                { "name": "parent", "model": "Parent", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true }] },
                { "name": child, "model": "Child", "fields": [
                    { "name": "id", "column": "id", "ty": "i64",
                      "nullable": false, "primary_key": true },
                    { "name": "a", "column": "a", "ty": "i64", "nullable": true,
                      "primary_key": false,
                      "fk": { "kind": "fk", "to": "parent", "on": "id",
                              "on_delete": action } }] }] }))
            .unwrap()
        };
        let changes = [
            SchemaChange::AlterFkOnDelete {
                table: "child".into(),
                column: "a".into(),
                from: Some("CASCADE".into()),
                to: Some("SET NULL".into()),
            },
            SchemaChange::RenameTable {
                old_name: "child".into(),
                new_name: "kid".into(),
            },
        ];
        let (before, after) = (snap("child", "CASCADE"), snap("kid", "SET NULL"));
        let sqlite =
            super::render_changes_between(&changes, &before, &after, &crate::sql::Sqlite).unwrap();
        assert!(
            !sqlite.iter().any(|s| s.contains("ADD CONSTRAINT")),
            "{sqlite:?}"
        );
        let pg = super::render_changes_between(&changes, &before, &after, &crate::sql::Postgres)
            .unwrap();
        let rename = pg
            .iter()
            .position(|s| s.contains("RENAME TO"))
            .expect("rename");
        let add = pg
            .iter()
            .position(|s| s.contains("ADD CONSTRAINT"))
            .expect("add");
        assert!(add < rename, "{pg:?}");
    }

    /// A moved FK comes back unless a later op drops it or adds it back
    /// itself; its own single-column FK stays when only referencing ones move.
    #[cfg(feature = "mysql")]
    #[test]
    fn moved_fks_skip_what_later_ops_handle() {
        use super::{MoveFks, Operation, Singles};
        use crate::migrate::SchemaChange as SC;
        let row = |table: &str, name: &str, column: &str, to: &str, to_column: &str| {
            let s = |v: &str| v.to_owned();
            let (del, upd) = (s("SET NULL"), s("CASCADE"));
            (
                None,
                s(table),
                s(name),
                s(column),
                None,
                s(to),
                s(to_column),
                del,
                upd,
                s(""),
                s(""),
                None,
            )
        };
        let mv = MoveFks {
            table: "p".into(),
            column: "k".into(),
            singles: Singles::Own,
            later: vec![
                Operation::Schema(SC::DropColumn {
                    table: "gone".into(),
                    column: "pk".into(),
                }),
                Operation::Schema(SC::RenameTable {
                    old_name: "p".into(),
                    new_name: "q".into(),
                }),
                Operation::Schema(SC::DropCompositeFk {
                    table: "raw".into(),
                    name: "raw_fk".into(),
                }),
            ],
            dropped_fks: vec![(
                2,
                super::CompositeFkRef {
                    table: "raw".into(),
                    name: "raw_fk".into(),
                    declared: None,
                    declared_indexes: Vec::new(),
                    moved: false,
                },
            )],
            back: vec![(("q".into(), "k".into()), ("o".into(), "id".into()))],
        };
        let rows = vec![
            row("c", "c_fk", "pk", "p", "k"),
            row("gone", "gone_fk", "pk", "p", "k"),
            row("gone", "gone_fk", "b", "p", "b"),
            row("p", "own_fk", "k", "o", "id"),
            row("p", "twin_fk", "k", "o", "id"),
            row("raw", "raw_fk", "a", "p", "k"),
            row("raw", "raw_fk", "b", "p", "b"),
        ];
        let (drops, readds) = mv.plan(rows, &crate::sql::MySql, super::At::default());
        let names = ["gone_fk", "own_fk", "twin_fk", "raw_fk"];
        assert_eq!(drops.len(), names.len(), "{drops:?}");
        assert!(
            names.iter().zip(&drops).all(|(n, d)| d.contains(n)),
            "{drops:?}"
        );
        // The snapshot brings one back; the other is an extra no model declares.
        assert_eq!(
            readds,
            [
                "ALTER TABLE `q` ADD CONSTRAINT `twin_fk` FOREIGN KEY (`k`) REFERENCES `o` (`id`) \
              ON DELETE SET NULL ON UPDATE CASCADE"
            ]
        );
    }

    /// A moved PG FK comes back with its `SET NULL (cols)` list, under the
    /// columns' end names, and as NOT ENFORCED (never NOT VALID).
    #[cfg(feature = "postgres")]
    #[test]
    fn moved_fks_keep_set_null_columns_and_not_enforced() {
        use super::{MoveFks, Operation, Singles};
        use crate::migrate::SchemaChange as SC;
        let s = |v: &str| v.to_owned();
        let row = |column: &str, to_column: &str| {
            (
                None,
                s("raw"),
                s("raw_fk"),
                s(column),
                None,
                s("p"),
                s(to_column),
                s("SET NULL"),
                s("NO ACTION"),
                s(""),
                s(" NOT ENFORCED"),
                Some(s(r#"["a"]"#)),
            )
        };
        let mv = MoveFks {
            table: "p".into(),
            column: "k".into(),
            singles: Singles::Own,
            later: vec![Operation::Schema(SC::RenameColumn {
                table: "raw".into(),
                old_column: "a".into(),
                new_column: "a2".into(),
            })],
            dropped_fks: Vec::new(),
            back: Vec::new(),
        };
        let (_, readds) = mv.plan(
            vec![row("a", "k"), row("b", "b")],
            &crate::sql::Postgres,
            super::At::default(),
        );
        assert_eq!(
            readds,
            [
                "ALTER TABLE \"raw\" ADD CONSTRAINT \"raw_fk\" FOREIGN KEY (\"a2\", \"b\") \
                 REFERENCES \"p\" (\"k\", \"b\") ON DELETE SET NULL (\"a2\") ON UPDATE NO ACTION \
                 NOT ENFORCED"
            ]
        );
        assert_eq!(
            super::clauses(" DEFERRABLE NOT VALID"),
            " DEFERRABLE NOT VALID"
        );
        assert_eq!(super::clauses(" NOT ENFORCED"), " NOT ENFORCED");
    }

    /// One AlterField restates a MySQL column once, carrying every changed
    /// attribute; a NULL fill after a retype waits for the new type.
    #[cfg(all(feature = "mysql", feature = "postgres"))]
    #[test]
    fn one_alter_field_restates_the_column_once() {
        use crate::migrate::snapshot::FieldSnapshot;
        use crate::migrate::SchemaSnapshot;
        let snap = |f: &FieldSnapshot| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [{ "name": "t", "model": "T",
                "fields": [{ "name": "id", "column": "id", "ty": "i64", "nullable": false,
                "primary_key": true }, f] }] }))
            .unwrap()
        };
        let x = |ty: &str,
                 nullable: bool,
                 default: Option<&str>,
                 max: Option<u32>,
                 note: Option<&str>| {
            serde_json::from_value::<FieldSnapshot>(serde_json::json!({ "name": "x", "column": "x",
                "ty": ty, "nullable": nullable, "primary_key": false, "default": default,
                "max_length": max, "db_comment": note }))
            .unwrap()
        };
        // (from, to, MySQL statements by kind: M = MODIFY, U = NULL fill)
        let cases = [
            (
                x("i32", false, None, None, None),
                x("i64", false, Some("5"), None, Some("n")),
                "M",
            ),
            (
                x("i32", true, Some("1"), None, None),
                x("i32", false, Some("2"), None, None),
                "UM",
            ),
            (
                x("string", true, None, Some(20), None),
                x("i64", true, None, None, None),
                "M",
            ),
            (
                x("i32", true, None, None, None),
                x("i64", false, None, None, None),
                "M",
            ),
            (
                x("i32", true, None, None, None),
                x("i64", false, Some("0"), None, None),
                "MUM",
            ),
            (
                x("string", true, None, Some(20), None),
                x("i64", false, Some("0"), None, None),
                "MUM",
            ),
        ];
        let mut got = Vec::new();
        let mut rendered = Vec::new();
        for (from, to, _) in &cases {
            let mut changes = Vec::new();
            crate::migrate::diff::push_alter_changes("t", from, to, &mut changes);
            assert!(changes.len() >= 2, "{changes:?}");
            let render = |d: &dyn crate::sql::Dialect| {
                super::render_changes_between(&changes, &snap(from), &snap(to), d).unwrap()
            };
            let my = render(&crate::sql::MySql);
            got.push(
                my.iter()
                    .map(|s| if s.starts_with("UPDATE") { 'U' } else { 'M' })
                    .collect::<String>(),
            );
            // PG keeps its one statement per change.
            assert!(render(&crate::sql::Postgres).len() >= changes.len());
            rendered.push((to, my));
        }
        let want: Vec<&str> = cases.iter().map(|c| c.2).collect();
        assert_eq!(got, want);
        for (to, my) in rendered {
            // The last MODIFY holds the column as the alter leaves it.
            let def = crate::migrate::diff::column_definition(
                to,
                &crate::sql::MySql,
                crate::migrate::diff::DefaultText::Translate,
            );
            assert!(my.last().unwrap().ends_with(&def), "{my:#?}");
            // The first one already has the new type, so the fill runs in it.
            let ty = if to.ty == "i64" { "BIGINT" } else { "INT" };
            assert!(my[0].starts_with("UPDATE") || my[0].contains(ty), "{my:#?}");
        }
    }

    /// A MySQL MODIFY fills NULLs only when the column turns NOT NULL:
    /// one that already is has none, and the UPDATE would scan the table.
    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_fills_nulls_only_when_turning_not_null() {
        use crate::migrate::snapshot::FieldSnapshot;
        use crate::migrate::SchemaSnapshot;
        let snap = |f: &FieldSnapshot| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [{ "name": "t", "model": "T",
                "fields": [{ "name": "id", "column": "id", "ty": "i64", "nullable": false,
                "primary_key": true }, f] }] }))
            .unwrap()
        };
        let x = |ty: &str, nullable: bool, default: Option<&str>| {
            serde_json::from_value::<FieldSnapshot>(serde_json::json!({ "name": "x",
                "column": "x", "ty": ty, "nullable": nullable, "primary_key": false,
                "default": default }))
            .unwrap()
        };
        // (from, to, NULL fills wanted)
        let cases = [
            (x("i32", false, None), x("i64", false, Some("5")), 0),
            (x("i32", false, Some("1")), x("i32", false, Some("2")), 0),
            (x("i32", true, Some("1")), x("i32", false, Some("2")), 1),
            (x("i32", true, None), x("i64", false, Some("0")), 1),
        ];
        let mut got = Vec::new();
        for (from, to, _) in &cases {
            let mut changes = Vec::new();
            crate::migrate::diff::push_alter_changes("t", from, to, &mut changes);
            let my =
                super::render_changes_between(&changes, &snap(from), &snap(to), &crate::sql::MySql)
                    .unwrap();
            let batch = crate::migrate::diff::render_changes_split_with_dialect(
                &changes,
                &snap(to),
                &crate::sql::MySql,
            )
            .unwrap();
            let fills = |v: &[String]| v.iter().filter(|s| s.starts_with("UPDATE")).count();
            got.push((fills(&my), fills(&batch.immediate)));
        }
        let want: Vec<(usize, usize)> = cases.iter().map(|c| (c.2, c.2)).collect();
        assert_eq!(got, want);
    }

    /// A retype and a length change of one FK column re-add its FK once.
    #[cfg(feature = "mysql")]
    #[test]
    fn retype_and_resize_readd_the_fk_once() {
        use crate::migrate::snapshot::FieldSnapshot;
        use crate::migrate::SchemaSnapshot;
        let p = |ty: &str, max: Option<u32>| {
            serde_json::from_value::<FieldSnapshot>(serde_json::json!({ "name": "p",
                "column": "p", "ty": ty, "nullable": false, "primary_key": false,
                "max_length": max, "fk": { "kind": "fk", "to": "parent", "on": "k" } }))
            .unwrap()
        };
        let snap = |f: &FieldSnapshot| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [{ "name": "child",
                "model": "Child", "fields": [{ "name": "id", "column": "id", "ty": "i64",
                "nullable": false, "primary_key": true }, f] }] }))
            .unwrap()
        };
        for (from, to) in [
            (p("string", Some(20)), p("i64", None)),
            (p("i64", None), p("string", Some(20))),
        ] {
            let mut changes = Vec::new();
            crate::migrate::diff::push_alter_changes("child", &from, &to, &mut changes);
            assert_eq!(changes.len(), 2, "{changes:?}");
            let adds = |v: &[String]| {
                v.iter()
                    .filter(|s| s.contains("FOREIGN KEY") && !s.contains("DROP"))
                    .count()
            };
            let my = super::render_changes_between(
                &changes,
                &snap(&from),
                &snap(&to),
                &crate::sql::MySql,
            )
            .unwrap();
            let batch = crate::migrate::diff::render_changes_split_with_dialect(
                &changes,
                &snap(&to),
                &crate::sql::MySql,
            )
            .unwrap();
            assert_eq!((adds(&my), adds(&batch.deferred_fks)), (1, 1), "{my:#?}");
        }
    }

    /// A unique string key and the FK column on it, both retyped to BIGINT:
    /// PG drops the FK before either retype and adds it back once at the end.
    #[cfg(all(feature = "mysql", feature = "postgres"))]
    #[test]
    fn string_key_and_its_fk_retype_around_the_fk() {
        use crate::migrate::SchemaSnapshot;
        let snap = |ty: &str, max: Option<u32>| -> SchemaSnapshot {
            let id = serde_json::json!({ "name": "id", "column": "id", "ty": "i64",
                "nullable": false, "primary_key": true });
            serde_json::from_value(serde_json::json!({ "tables": [
                { "name": "parent", "model": "P", "fields": [id, { "name": "k", "column": "k",
                  "ty": ty, "nullable": false, "primary_key": false, "unique": true,
                  "max_length": max }] },
                { "name": "child", "model": "C", "fields": [id, { "name": "p", "column": "p",
                  "ty": ty, "nullable": false, "primary_key": false, "max_length": max,
                  "fk": { "kind": "fk", "to": "parent", "on": "k" } }] },
            ] }))
            .unwrap()
        };
        let (before, after) = (snap("string", Some(20)), snap("i64", None));
        let changes = crate::migrate::diff::detect_changes(&before, &after);
        for d in [
            &crate::sql::Postgres as &dyn crate::sql::Dialect,
            &crate::sql::MySql,
        ] {
            let out = super::render_changes_between(&changes, &before, &after, d).unwrap();
            let at = |want: &dyn Fn(&str) -> bool| out.iter().position(|s| want(s));
            let drop =
                at(&|s| s.contains("DROP") && s.contains("child_p_fkey")).expect("FK dropped");
            let add = at(&|s| s.contains("ADD CONSTRAINT") && s.contains("FOREIGN KEY"))
                .expect("FK added");
            let retypes: Vec<usize> = out
                .iter()
                .enumerate()
                .filter(|(_, s)| s.contains("BIGINT"))
                .map(|(i, _)| i)
                .collect();
            assert!(retypes.iter().all(|i| drop < *i && *i < add), "{out:#?}");
            let adds = out
                .iter()
                .filter(|s| s.contains("FOREIGN KEY") && !s.contains("DROP"))
                .count();
            assert_eq!(adds, 1, "{out:#?}");
        }
    }

    /// MySQL run edge cases: a later rename, a no-SQL retype, a hand-ordered
    /// NULL fill and a UNIQUE on an unindexable column.
    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_runs_resolve_by_the_op_state() {
        use crate::migrate::{SchemaChange as SC, SchemaSnapshot};
        let snap = |f: serde_json::Value| -> SchemaSnapshot {
            serde_json::from_value(serde_json::json!({ "tables": [{ "name": "t", "model": "T",
                "fields": [{ "name": "id", "column": "id", "ty": "i64", "nullable": false,
                "primary_key": true }, f] }] }))
            .unwrap()
        };
        let col = |name: &str, ty: &str, nullable: bool, extra: serde_json::Value| {
            let mut f = serde_json::json!({ "name": name, "column": name, "ty": ty,
                "nullable": nullable, "primary_key": false });
            f.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            f
        };
        let x = |c: &str| ("t".to_owned(), c.to_owned());
        let my = |ops: &[SC], b: &SchemaSnapshot, a: &SchemaSnapshot| {
            super::render_changes_between(ops, b, a, &crate::sql::MySql)
        };
        // A no-SQL retype (vector size is TEXT to TEXT) before a later column rename:
        // the comment still gets its MODIFY.
        let (t, c) = x("x");
        let ops = [
            SC::AlterColumnType {
                table: t.clone(),
                column: c.clone(),
                from: "vector(3)".into(),
                to: "vector(4)".into(),
            },
            SC::AlterColumnComment {
                table: t.clone(),
                column: c.clone(),
                from: None,
                to: Some("n".into()),
            },
            SC::RenameColumn {
                table: t.clone(),
                old_column: c.clone(),
                new_column: "y".into(),
            },
        ];
        let out = my(
            &ops,
            &snap(col("x", "vector(3)", true, serde_json::json!({}))),
            &snap(col(
                "y",
                "vector(4)",
                true,
                serde_json::json!({"db_comment": "n"}),
            )),
        )
        .unwrap();
        assert_eq!(
            out.iter()
                .filter(|s| s.contains("MODIFY") && s.contains("COMMENT"))
                .count(),
            1,
            "{out:#?}"
        );
        // NOT NULL before the retype: the fill still lands in the new type.
        let ops = [
            SC::AlterColumnNullable {
                table: t.clone(),
                column: c.clone(),
                nullable: false,
            },
            SC::AlterColumnType {
                table: t.clone(),
                column: c.clone(),
                from: "i32".into(),
                to: "string".into(),
            },
            SC::AlterColumnMaxLength {
                table: t.clone(),
                column: c.clone(),
                from: None,
                to: Some(20),
            },
        ];
        let out = my(
            &ops,
            &snap(col("x", "i32", true, serde_json::json!({}))),
            &snap(col(
                "x",
                "string",
                false,
                serde_json::json!({"max_length": 20, "default": "'abc'"}),
            )),
        )
        .unwrap();
        let fill = out
            .iter()
            .position(|s| s.starts_with("UPDATE"))
            .expect("fill");
        let retype = out
            .iter()
            .position(|s| s.contains("VARCHAR(20)"))
            .expect("retype");
        assert!(retype < fill, "{out:#?}");
        assert!(
            out.last().unwrap().contains("NOT NULL") && out.len() == 3,
            "{out:#?}"
        );
        // A UNIQUE on a TEXT column in a run is refused before any DDL.
        let ops = [
            SC::AlterColumnNullable {
                table: t.clone(),
                column: c.clone(),
                nullable: false,
            },
            SC::AlterColumnUnique {
                table: t.clone(),
                column: c.clone(),
                unique: true,
            },
            SC::AlterColumnComment {
                table: t.clone(),
                column: c.clone(),
                from: None,
                to: Some("n".into()),
            },
        ];
        let err = my(
            &ops,
            &snap(col("x", "string", true, serde_json::json!({}))),
            &snap(col(
                "x",
                "string",
                false,
                serde_json::json!({"unique": true, "db_comment": "n"}),
            )),
        );
        assert!(err.is_err(), "{err:?}");
    }
}
