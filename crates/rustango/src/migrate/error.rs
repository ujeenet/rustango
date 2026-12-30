//! Migration errors.

use crate::sql::sqlx;

/// Raised while building or applying DDL, or while reading/writing
/// migration files on disk.
///
/// `#[non_exhaustive]`, so end a match on this with `_ =>`. New
/// variants such as [`Self::PartiallyApplied`] can then be added
/// without a breaking change.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MigrateError {
    #[error("{}", crate::sql::driver_message(.0))]
    Driver(sqlx::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A refused request: bad CLI usage, a failed check, or a broken
    /// migration file. The message names which, so it has no prefix.
    #[error("{0}")]
    Validation(String),
    /// A `manage` verb got wrong arguments, or `--help`. Same exit code as
    /// [`Self::Validation`].
    #[error(transparent)]
    Usage(crate::cli_args::ArgError),
    /// From the executor, for example when [`apply_all`] or
    /// [`drop_all`] run SQL through `raw_execute_pool`.
    ///
    /// [`apply_all`]: super::runner::apply_all
    /// [`drop_all`]: super::runner::drop_all
    #[error(transparent)]
    Exec(#[from] crate::sql::ExecError),
    /// A `schema = "…"` name that cannot be given or a sibling that cannot
    /// be made (`[tenancy.schema_aliases]`).
    #[error(transparent)]
    SchemaAlias(#[from] crate::sql::SchemaAliasError),
    /// Another run held the migrate lock longer than
    /// [`with_lock_timeout`](super::with_lock_timeout) allowed.
    #[error("another run held the migrate lock for over {0:?}; nothing was applied")]
    LockTimeout(std::time::Duration),
    /// The migrate lock's connection goes through a transaction-mode pooler
    /// (PgBouncer), where its session lock and settings do not hold.
    #[error(
        "the migrate lock's connection goes through a transaction-mode pooler (such as \
         PgBouncer): its session lock would leak to other clients; nothing was applied. \
         Set `[migrate] database_url` (or `RUSTANGO__MIGRATE__DATABASE_URL`) to the server \
         itself or a session-mode pool; the app keeps its pooled URL"
    )]
    TransactionPooler,

    /// A migration failed **after** part of it committed. The database
    /// moved and the ledger did not.
    ///
    /// MySQL commits the open transaction at the first DDL statement,
    /// even one that fails, and runs later operations in autocommit. So
    /// the transaction around an `atomic: true` migration only protects
    /// the data operations before the first DDL. An `atomic: false`
    /// migration commits each operation on its own on every backend.
    ///
    /// The runner records the migration as unfinished, so the next
    /// `migrate` refuses it with [`Self::Unfinished`] instead of running
    /// its first operations twice. Recovery: compare the schema against
    /// the migration, then run `manage migrate --fake <name>` once they
    /// match.
    ///
    /// Raised **only** when something really committed. A failure
    /// before that rolls back and returns the error unchanged.
    #[error(
        "migration `{migration}` failed after committing {applied} of {total} operations \
         and {ddl_applied} DDL statement(s).\n\
         That work is still applied and could not be undone (MySQL commits at every DDL \
         statement; a non-atomic migration commits each operation). The ledger row was not \
         written and `migrate` will refuse to run it again.\n\
         Recovery: inspect the database against this migration, then \
         `manage migrate --fake {migration}` once it matches (add `--all-tenants` under \
         tenancy).\n\
         Cause: {source}"
    )]
    #[non_exhaustive]
    PartiallyApplied {
        /// The migration that moved the schema without recording it.
        migration: String,
        /// Operations that ran to completion, and so committed, before
        /// the failure.
        applied: usize,
        /// Operations in the migration.
        total: usize,
        /// DDL **statements** committed before the failure. Counted
        /// per statement, not per operation: one operation can render
        /// several, and each commits on its own. Can be zero when only
        /// data operations committed.
        ddl_applied: usize,
        /// The driver error that stopped it.
        source: Box<sqlx::Error>,
    },

    /// A pending migration an earlier run left [`Self::PartiallyApplied`]:
    /// running it again would repeat the operations that committed.
    #[error(
        "migration `{migration}` stopped after {applied} of {total} operations on an earlier \
         run, so `migrate` will not run it again (its first operations would run twice).\n\
         Recovery: finish its remaining work by hand (`sqlmigrate {migration}` shows it), then \
         `manage migrate --fake {migration}` (add `--all-tenants` under tenancy). To run it \
         from the top instead, undo what it did and delete its row from `{marker}`."
    )]
    #[non_exhaustive]
    Unfinished {
        migration: String,
        /// Operations that committed before it failed.
        applied: usize,
        /// Operations in the migration.
        total: usize,
        /// The table holding the unfinished record.
        marker: String,
    },

    /// An applied migration whose rollback stopped part way on an earlier
    /// run: rolling it back again would repeat the operations that committed.
    #[error(
        "rolling back migration `{migration}` stopped after {applied} of {total} operations on \
         an earlier run, so it will not run again (its first operations would run twice).\n\
         Recovery: finish the rollback by hand, then delete its rows from `{ledger}` and \
         `{marker}`; or restore what it undid, then `manage migrate --fake {migration}` to \
         clear the record."
    )]
    #[non_exhaustive]
    RollbackUnfinished {
        migration: String,
        /// Operations of the rollback that committed before it failed.
        applied: usize,
        /// Operations in the rollback.
        total: usize,
        /// The ledger that still lists the migration as applied.
        ledger: String,
        /// The table holding the unfinished record.
        marker: String,
    },

    /// A rollback would re-create dropped tables or columns empty: the data
    /// they held is gone. Pass `--accept-data-loss` (`Builder::accept_data_loss`).
    #[error(
        "rolling back `{migration}` re-creates {} empty: their data is gone. \
         Pass `--accept-data-loss` to roll back anyway",
        .lost.join(", ")
    )]
    #[non_exhaustive]
    DataLoss {
        migration: String,
        /// The tables (`t`) and columns (`t.c`) it would re-create.
        lost: Vec<String>,
    },

    /// A migration the runner would record without running (a squash over
    /// existing tables, fake-initial) whose tables differ from its snapshot.
    #[error(
        "migration `{migration}`: its tables exist but differ from its snapshot, so it is not \
         recorded as applied:\n  - {}\n\
         Make the tables match, or `manage migrate --fake {migration}` to record it anyway",
        .differences.join("\n  - ")
    )]
    #[non_exhaustive]
    DefinitionMismatch {
        migration: String,
        /// One line per column that is missing or has another type or nullability.
        differences: Vec<String>,
    },

    /// A model's `schema = "…"` changed on an existing table: engine v1
    /// never moves a table between databases; engine v2 does (`move_table`).
    #[error(
        "`{table}` moves from {} to {}: engine v1 does not move a table between databases \
         (Postgres: schemas). Keep its `schema`, or move the project to migrations engine v2 \
         (`manage dbmigrate adopt`), which writes a `move_table`",
        place(.from),
        place(.to)
    )]
    #[non_exhaustive]
    MovedTable {
        table: String,
        /// The logical schema it had; `None` is the connection's own.
        from: Option<String>,
        /// The logical schema it has now.
        to: Option<String>,
    },

    /// Migration files written for engine v2, which the engine v1 verbs
    /// and runners do not run.
    #[error(
        "engine v2 migrations in {origin}: this project runs on migrations engine v2 \
         and the engine v1 verbs refuse it; use {instead}"
    )]
    #[non_exhaustive]
    EngineV2 {
        /// The folders, file or embedded entry that hold them.
        origin: String,
        /// What to run instead, as the message prints it (commands in backticks).
        instead: String,
    },

    /// Engine v1 and engine v2 migration files in one project.
    #[error(
        "this project mixes engine v1 and engine v2 migration files; a project runs one \
         engine. v1: {}. v2: {}.",
        super::engine::path_list(.v1),
        super::engine::path_list(.v2)
    )]
    #[non_exhaustive]
    MixedEngine {
        /// The v1 files.
        v1: Vec<std::path::PathBuf>,
        /// The v2 files.
        v2: Vec<std::path::PathBuf>,
    },

    /// An engine v2 file in the `system` folder, which stays engine v1.
    #[error(
        "the `system` folder is the framework's own chain and stays on engine v1; \
         move these engine v2 files to an app folder: {}",
        super::engine::path_list(.files)
    )]
    #[non_exhaustive]
    SystemChainV2 {
        /// The v2 files found there.
        files: Vec<std::path::PathBuf>,
    },

    /// The database was switched to engine v2: it holds the v2 ledger.
    #[error(
        "this database was switched to migrations engine v2 (table `{table}` exists), so \
         the engine v1 runner refuses it: migrate it with `manage dbmigrate apply`"
    )]
    #[non_exhaustive]
    SwitchedToV2 {
        /// The v2 ledger table found.
        table: String,
    },

    /// Engine v2 met a server it does not support.
    #[error(
        "migrations engine v2 needs MySQL 8.0.16+ and refuses MariaDB (server {server}): \
         a MariaDB project stays on engine v1 (`manage migrate`); one that already has \
         engine v2 files goes back to the commit before `dbmigrate adopt`"
    )]
    #[non_exhaustive]
    UnsupportedServer {
        /// What the server reports as its version.
        server: String,
    },

    /// Engine v2 met a server older than its floor: an expand-safe column
    /// add would copy the table there.
    #[error("migrations engine v2 needs {needs} or later (server {server})")]
    #[non_exhaustive]
    ServerTooOld {
        /// What the server reports as its version.
        server: String,
        /// The oldest release engine v2 runs on.
        needs: &'static str,
    },

    /// An engine v2 file or project refused, with its stable code.
    #[error("{code}: {at}: {msg}")]
    #[non_exhaustive]
    V2 {
        code: super::v2::Code,
        /// The file and JSON pointer, or `project`.
        at: String,
        msg: String,
    },

    /// A planned stop (shutdown signal, `--max-duration`, a batch cap);
    /// the next run resumes.
    #[error("{}: {}", super::v2::run::STOPPED, .0)]
    Stopped(String),

    /// A data step failed: its code or statement errored, or a retryable
    /// error outlived its retries. The run failed; it is not a refusal.
    #[error("{0}")]
    DataStep(String),

    /// The run's migrate lock, or its fencing token, went while it ran.
    #[error("lock lost: {0}")]
    LockLost(String),

    /// A waiter gave up on a lock holder whose heartbeat stopped.
    #[error(
        "the {lock} lock is held by {holder} whose heartbeat is {age_secs}s old: it looks \
         hung; stopping instead of waiting on it"
    )]
    #[non_exhaustive]
    HungLockHolder {
        /// `migrate` or `fleet`.
        lock: &'static str,
        /// The run holding it, as the message names it.
        holder: String,
        /// Its heartbeat's age.
        age_secs: i64,
    },

    /// The configured migrations dir is missing while the database, the
    /// project or `[migrate] engine` says engine v2: boot never falls back to v1.
    #[error(
        "the migrations dir {} does not exist, but {why}: ship it with the binary or point \
         the app at it; nothing was migrated",
        .dir.display()
    )]
    #[non_exhaustive]
    MigrationsDirMissing {
        /// The configured dir.
        dir: std::path::PathBuf,
        /// What says engine v2.
        why: String,
    },

    /// Tenants of a fleet run failed; each is in the report.
    #[error("{failed} of {total} tenant(s) failed, {skipped} skipped; see the report above")]
    #[non_exhaustive]
    TenantsFailed {
        failed: usize,
        total: usize,
        skipped: usize,
    },

    /// A migration statement waited longer than the
    /// [`TableLockTimeout`](super::TableLockTimeout) for a lock another session holds.
    #[error(
        "migration `{migration}` waited over {}s for a lock on {} that another session \
         holds; retry once it ends, or raise `[migrate] table_lock_timeout_secs` \
         (`--table-lock-timeout <secs>`)",
        .waited.as_secs(),
        .table.as_deref().map_or_else(|| "a table".to_owned(), |t| format!("table `{t}`"))
    )]
    #[non_exhaustive]
    TableLocked {
        /// The migration whose statement gave up.
        migration: String,
        /// The table it waited for, when the run knows it.
        table: Option<String>,
        /// The timeout it ran with.
        waited: std::time::Duration,
    },

    /// Two models declare an index, CHECK or EXCLUDE under one name with
    /// different definitions; a snapshot can hold only one of them.
    #[error(
        "{kind} `{name}` is declared differently by models `{first}` and `{second}`; \
         give one of them another name"
    )]
    #[non_exhaustive]
    NameClash {
        /// `index`, `CHECK` or `EXCLUDE`.
        kind: &'static str,
        /// The shared name.
        name: String,
        /// One model, as `Model (table)`.
        first: String,
        /// The other model.
        second: String,
    },
    /// `source` with the step it stopped in its text. Its exit code is the
    /// source's, so a lost database stays "try again".
    #[error("{text}")]
    #[non_exhaustive]
    Context {
        /// The whole message, the source's included.
        text: String,
        /// What went wrong.
        source: Box<MigrateError>,
    },
}
crate::sql::from_driver!(MigrateError, Driver);
crate::sql::retry_error!(MigrateError, [Exec], driver Driver);

/// A logical schema as [`MigrateError::MovedTable`] prints it.
fn place(schema: &Option<String>) -> String {
    schema.as_deref().map_or_else(
        || "the connection's own database".to_owned(),
        |s| format!("`{s}`"),
    )
}

impl From<crate::sql::UnsavedRow> for MigrateError {
    fn from(e: crate::sql::UnsavedRow) -> Self {
        Self::Exec(e.into())
    }
}

impl MigrateError {
    /// `source` told as `{during}: {source}`, its class kept.
    pub(crate) fn during(during: impl std::fmt::Display, source: impl Into<Self>) -> Self {
        let source = source.into();
        Self::told(format!("{during}: {source}"), source)
    }

    /// `source` told as `text`, its class kept.
    pub(crate) fn told(text: String, source: impl Into<Self>) -> Self {
        Self::Context {
            text,
            source: Box::new(source.into()),
        }
    }

    /// `self` with `text` (built from it) as a [`Self::Validation`]. A partial
    /// run keeps its type, so its recovery stays matchable; `text` is logged.
    pub(crate) fn with_context(self, text: impl FnOnce(&Self) -> String) -> Self {
        match self {
            Self::PartiallyApplied { .. }
            | Self::Unfinished { .. }
            | Self::RollbackUnfinished { .. } => {
                tracing::warn!(target: "rustango::migrate", "{}", text(&self));
                self
            }
            other => Self::Validation(text(&other)),
        }
    }
}
