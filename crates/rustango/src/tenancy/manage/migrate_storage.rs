//! `migrate-tenant-storage <slug> --to schema|database` — flip a
//! populated tenant between `schema` and `database` storage modes
//! safely. Closes the gap that locks `storage_mode` in the operator
//! console (`op_orgs_edit.html` LOCKED_ORG_FIELDS) — without this
//! verb, an operator who flips the field via raw SQL ends up with
//! the data sitting at the OLD location and no resolver pointing at
//! it (split-brain).
//!
//! **Postgres-only by language**: this whole verb is gated on the
//! `postgres` feature because (a) `schema` storage mode requires
//! `SET search_path`, which is a PG-specific SQL statement; (b) the
//! data move uses `pg_dump | psql`, which is part of the PG client
//! tools and has no MySQL/SQLite analog with the same shape. Sqlite
//! and MySQL apps don't need this verb — they only have
//! `database` mode.
#![cfg(feature = "postgres")]
//!
//! ## Algorithm
//!
//! 1. Look up `Org` by slug. Validate target ≠ current storage_mode.
//! 2. Provision the target storage:
//!    - schema → the restore creates it; it must not exist yet. The
//!      registry user needs PG 15+ and `CREATEDB` (or a superuser on
//!      13/14) for a staging database. The registry gets the extensions
//!      the tenant uses and it lacks, in `public`: trusted ones, or those
//!      named by `--allow-extension`. An interrupted run can
//!      leave a `rustango_stage_*` database to drop by hand.
//!    - database → caller passes `--database-url`. Database must
//!      already exist (we don't `CREATE DATABASE` — that's a
//!      single-statement decision the operator should own). Its empty
//!      `public` is replaced by the restored schema, renamed to `public`;
//!      both emptiness and the right to drop it are checked first.
//! 3. Deactivate the tenant and wait `--drain-secs` (default: the tenant
//!    cache TTL) so servers stop writing the old copy. Requests already
//!    running and workers that bypass the resolver are not stopped.
//!    `active` comes back on success, failure and Ctrl-C, by an update
//!    guarded by `active = false`, so a suspension made during the move is
//!    still undone. If the process dies, `edit-tenant <slug> --activate`.
//!
//!    `pg_dump` the source (schema-scoped or full DB), pipe into
//!    `psql` against the target. Into a schema it goes through a
//!    staging database that renames `public` first.
//! 4. Smoke check: `SELECT 1 FROM <schema>.rustango_users LIMIT 1`
//!    against the new location, before the Org row moves.
//! 5. `UPDATE rustango_orgs SET storage_mode, database_url, schema_name
//!    (, active)` — only those columns, one short guarded update.
//! 6. `TenantPools::invalidate(slug)` so the next request rebuilds
//!    the cached pool against the new storage.
//!
//! Shells out to `pg_dump` and `psql` — operators must have both on
//! PATH. We considered an in-Rust dump implementation; pg_dump is
//! battle-tested for cross-version compat (extensions, sequences,
//! constraints, JSONB defaults) and shipping our own would be a
//! perpetual chase.
//!
//! ## What this verb does NOT do
//!
//! * It does NOT drop the source data after a successful move. The
//!   final message names the old schema or database; drop it by hand
//!   once the new side is healthy. Not with `purge-tenant`: that drops
//!   the tenant's *new* storage and its Org row.
//! * It does NOT create the target database. Database-mode targets
//!   need `createdb` / `CREATE DATABASE` to have run already.
//! * It does NOT verify the data row counts match between source
//!   and target — only that the new location is reachable. Strict
//!   parity is the operator's responsibility.

use crate::core::TextEnum as _;
use std::io::Write;
use std::process::Stdio;

use crate::cli_args::ArgError;
use crate::core::tenant::{Org, StorageMode};
use crate::core::Column as _;
use crate::sql::Dialect as _;
use crate::sql::UpdaterPool as _;
use crate::tenancy::db_server::TenantDatabase;
use crate::tenancy::error::TenancyError;
use crate::tenancy::manage::args::{flag_error, next_value};
use crate::tenancy::operation::{OpReporter, OperationStep};
use crate::tenancy::pools::TenantPools;
use crate::tenancy::provision_store::{self as store, RunKind};
use crate::tenancy::SchemaName;

/// Parsed `migrate-tenant-storage` arguments.
pub(super) struct MigrateStorageArgs {
    slug: String,
    target: StorageMode,
    /// `Some` exactly when `target = Database`; [`parse_args`] refuses the rest.
    database_url: Option<String>,
    /// Optional override for the target schema name (database → schema).
    /// Defaults to the slug. `None` when `target = Database`.
    schema_name: Option<String>,
    /// Untrusted extensions the move may create (`--allow-extension`).
    allow_extensions: Vec<String>,
    /// How long the tenant stays inactive before the dump.
    drain_secs: u64,
    dry_run: bool,
}

redacted_debug!(MigrateStorageArgs { slug, target, schema_name, allow_extensions, drain_secs, dry_run; database_url });

pub(super) async fn migrate_tenant_storage_cmd<W: Write + Send>(
    pools: &TenantPools<crate::sql::sqlx::Postgres>,
    registry_url: &str,
    args: &[String],
    writer: &mut W,
) -> Result<(), TenancyError> {
    let parsed = parse_args(args)?;

    // 1. Look up the Org row.
    let org = super::api::find_org(pools, &parsed.slug)
        .await?
        .ok_or_else(|| TenancyError::Validation(format!("tenant `{}` not found", parsed.slug)))?;

    let current = org.storage_mode;
    if current == parsed.target {
        return Err(TenancyError::Validation(format!(
            "tenant `{}` is already in `{}` mode — nothing to do",
            parsed.slug, parsed.target
        )));
    }
    // Only the tenant's own schema or database moves; siblings would stay behind.
    let siblings = crate::tenancy::siblings::siblings_of(&pools.registry_pool(), &org.slug).await?;
    if !siblings.is_empty() {
        return Err(TenancyError::Validation(format!(
            "tenant `{}` has sibling schemas from `[tenancy.schema_aliases]` ({}), and \
             migrate-tenant-storage cannot move them. Nothing was changed. Keep the tenant \
             where it is, or create a new tenant in `{}` mode and copy the data of all its \
             schemas into it",
            parsed.slug,
            siblings.join(", "),
            parsed.target
        )));
    }
    // Secret references (`env://…`) resolve to connect; only the
    // reference is printed and stored.
    let source_ref = match current {
        StorageMode::Schema => registry_url.to_owned(),
        StorageMode::Database => org.database_url.clone().unwrap_or_default(),
    };
    let source_schema = match current {
        StorageMode::Schema => Some(SchemaName::existing(org.effective_schema())?),
        StorageMode::Database => None,
    };
    let target_schema = match parsed.target {
        StorageMode::Schema => Some(SchemaName::parse(crate::core::tenant::effective_schema(
            parsed.schema_name.as_deref(),
            &parsed.slug,
        ))?),
        StorageMode::Database => None,
    };
    if let Some(schema) = &target_schema {
        let registry = pools.registry_pool();
        if crate::tenancy::org_host::schema_claimed(
            &registry,
            schema.as_str(),
            org.id.get().copied(),
        )
        .await?
        {
            return Err(TenancyError::Validation(format!(
                "schema `{schema}` is already used by another tenant"
            )));
        }
    }
    // The same checks as create and edit, before anything is printed or moved.
    let (target_ref, target_url) = match &parsed.database_url {
        Some(reference) if parsed.target == StorageMode::Database => {
            let resolved = crate::tenancy::provision::check_database_url(
                reference,
                pools.secrets(),
                &pools.registry_pool(),
                Some(registry_url),
            )
            .await?;
            (reference.clone(), resolved)
        }
        _ => (registry_url.to_owned(), registry_url.to_owned()),
    };
    // The database rustango made for the tenant stays behind; its record
    // goes with the move, so purge and rotate never act on it again.
    let made = TenantDatabase::of_org(&pools.registry_pool(), &org).await?;
    // Checked again in the switch: a setup rerun may make one meanwhile.
    refuse_app_databases(
        &parsed.slug,
        &TenantDatabase::app_databases(&pools.registry_pool(), &org).await?,
    )?;
    if matches!(parsed.target, StorageMode::Database) && parsed.database_url.is_some() {
        crate::tenancy::provision::registry_alias(&target_url, &pools.registry_pool()).await?;
    }

    writeln!(
        writer,
        "migrate-tenant-storage `{}`: {} → {}",
        parsed.slug, current, parsed.target,
    )?;
    if let Some(s) = &source_schema {
        writeln!(writer, "  source: {} (schema `{s}`)", shown(&source_ref))?;
    } else {
        writeln!(writer, "  source: {}", shown(&source_ref))?;
    }
    if let Some(s) = &target_schema {
        writeln!(writer, "  target: {} (schema `{s}`)", shown(&target_ref))?;
    } else {
        writeln!(writer, "  target: {}", shown(&target_ref))?;
    }

    let source_login = match current {
        StorageMode::Schema => None,
        StorageMode::Database => Some(pools.pool_login(&org).await?),
    };
    // Connects, so after every refusal above.
    let source_url = match source_login {
        None => registry_url.to_owned(),
        // Mid-rotation a derived login may still be on the previous secret.
        Some(login) => {
            login
                .live_url(&org.slug, std::time::Duration::from_secs(10))
                .await?
        }
    };
    // Sealed like a created tenant's; stored by the switch.
    let target_stored = match parsed.target {
        StorageMode::Database => Some(
            crate::tenancy::secrets::stored_form(&target_ref, &target_url, pools.secrets())
                .await
                .map_err(TenancyError::Validation)?,
        ),
        StorageMode::Schema => None,
    };

    // 2. Every refusal before the tenant goes offline. These only read.
    client_tools_run().await?;
    if let Some(schema) = &target_schema {
        let registry = pools.pg_registry(&parsed.slug)?;
        if crate::tenancy::migrate::schema_exists(registry, schema.as_str()).await? {
            return Err(crate::tenancy::error::TakenName::Schema(schema.to_string()).into());
        }
    }
    let restore = match (&target_schema, &source_schema) {
        (Some(schema), _) => {
            let allowed = &parsed.allow_extensions;
            Restore::IntoSchema(
                plan_into_schema(
                    pools.pg_registry(&parsed.slug)?,
                    &source_url,
                    schema,
                    allowed,
                )
                .await?,
            )
        }
        // A database-mode tenant lives in `public`.
        (None, Some(schema)) => into_public(pools, &parsed, &target_url, schema).await?,
        (None, None) => Restore::Dump {
            extensions: Vec::new(),
            before: Vec::new(),
            after: Vec::new(),
        },
    };

    if parsed.dry_run {
        writeln!(writer, "  [dry-run] no changes — exit.")?;
        return Ok(());
    }

    // 3. Offline for the move: a write to the old copy after the dump
    // would be lost.
    let id = org
        .id
        .get()
        .copied()
        .ok_or_else(|| TenancyError::Validation("Org row has no PK".into()))?;
    let generation = crate::tenancy::logins::LoginGeneration::of(&org)?;
    let slug = &parsed.slug;
    // Before going offline, so Ctrl-C reaches the code that comes back.
    let mut interrupt = Interrupt::listen()?;
    // Keeps a purge, a password change and another move out until this ends.
    let registry = pools.registry_pool();
    let run = store::open_operation_run(&registry, RunKind::MoveStorage, &org, Some("cli")).await?;
    let run = run.id.require()?;
    let rep = OpReporter::new(None).persisting(&registry, run, slug);
    let moved = async {
        // What the plan above was made from; a move or an edit may have ended since.
        let now = super::api::find_org(pools, slug).await?;
        if now.is_none_or(|now| {
            let place = (now.storage_mode, &now.database_url, now.effective_schema());
            place != (org.storage_mode, &org.database_url, org.effective_schema())
                || now.active != org.active
        }) {
            return Err(TenancyError::Validation(format!(
                "tenant `{slug}` changed meanwhile; nothing was moved, run it again"
            )));
        }
        // Created now, refused like `create-tenant` if it exists: a racing
        // create must not end up sharing it. The restore replaces it.
        if let Some(schema) = &target_schema {
            crate::tenancy::provision::provision_schema(pools, schema, generation).await?;
        }
        // Every way out before the move owns the schema drops it again.
        let offline = async {
            if org.active {
                writeln!(
                writer,
                "  deactivating the tenant; if this run dies, run `edit-tenant {slug} --activate`"
            )?;
                writeln!(
                    writer,
                    "  waiting {} s for running servers' tenant caches…",
                    parsed.drain_secs
                )?;
                set_active(pools, slug, id, false).await
            } else {
                writeln!(
                    writer,
                    "  the tenant is inactive and stays so; if an earlier move left it so, \
                 run `edit-tenant {slug} --activate` afterwards"
                )?;
                Ok(())
            }
        }
        .await;
        if let Err(e) = offline {
            if let Some(schema) = &target_schema {
                crate::tenancy::provision::release_schema(pools, schema).await;
            }
            return Err(e);
        }
        let ctx = MoveCtx {
            pools,
            parsed: &parsed,
            id,
            reactivate: org.active,
            source_url: &source_url,
            source_schema: source_schema.as_ref(),
            target_url: &target_url,
            target_stored,
            target_schema: target_schema.as_ref(),
            generation,
            made: made.as_ref(),
            run,
        };
        let work = Box::pin(ctx.run(restore, &mut interrupt, writer));
        still_running(&rep, work).await
    }
    .await;
    rep.finish(moved.as_ref().err()).await;
    moved?;

    writeln!(writer, "  Org row updated")?;
    // The old copy stays for the operator; its login must not, unless
    // another tenant on the same schema logs in with it.
    if let Some(s) = &source_schema {
        let registry = pools.registry_pool();
        let claimed =
            crate::tenancy::org_host::schema_claimed(&registry, s.as_str(), Some(id)).await;
        let dropped = match claimed {
            Ok(true) => {
                writeln!(
                    writer,
                    "  the old schema's login role stays: another tenant uses schema `{s}` too"
                )?;
                Ok(())
            }
            Ok(false) => pools.drop_tenant_role(s.as_str()).await,
            Err(e) => Err(e.into()),
        };
        if let Err(e) = dropped {
            writeln!(
                writer,
                "  ! the old schema's login role was not dropped: {e}"
            )?;
        }
    }
    writeln!(
        writer,
        "  running servers switch to the new location within {} s (their tenant cache TTL)",
        crate::tenancy::resolver::CACHE_TTL.as_secs()
    )?;
    writeln!(
        writer,
        "  ✓ migrated `{}` to {} mode.",
        parsed.slug, parsed.target,
    )?;
    writeln!(
        writer,
        "  {}",
        old_copy_advice(source_schema.as_ref(), &source_ref, made.as_ref())
    )?;
    Ok(())
}

/// The plan for a schema-mode tenant moving into `public` of its own database.
async fn into_public(
    pools: &TenantPools<crate::sql::sqlx::Postgres>,
    parsed: &MigrateStorageArgs,
    target_url: &str,
    schema: &SchemaName,
) -> Result<Restore, TenancyError> {
    check_public_is_replaceable(target_url).await?;
    // The dump names their objects where the registry has them; they
    // move with the tables into `public`.
    let used = extensions_used_by(pools.pg_registry(&parsed.slug)?, schema.as_str()).await?;
    refuse_fixed(used.iter().filter(|e| !e.relocatable))?;
    let pool = crate::sql::PgPoolOptions::new()
        .max_connections(1)
        .connect(target_url)
        .await?;
    // Only what the target lacks needs trust to create.
    let refused = async {
        let missing = missing_on(&pool, &used, schema.as_str()).await?;
        let present = used
            .iter()
            .filter(|e| !missing.iter().any(|m| m.name == e.name));
        refuse_foreign_owned(&pool, present).await?;
        refuse_untrusted(&pool, &missing, &parsed.allow_extensions, "the target").await
    }
    .await;
    pool.close().await;
    refused?;
    // One in the tenant's schema comes with the dump, which creates
    // that schema; `before` cannot.
    let (own, other): (Vec<&Extension>, _) = used.iter().partition(|e| e.schema == schema.as_str());
    let extensions = own.iter().map(|e| e.name.clone()).collect();
    let before = other.iter().flat_map(|e| e.create_in(&e.schema)).collect();
    let mut after: Vec<String> = used
        .iter()
        .flat_map(|e| e.move_to(schema.as_str()))
        .collect();
    // `--no-acl` drops the default grant, which other app roles need.
    after.extend([
        "DROP SCHEMA public".to_owned(),
        format!("ALTER SCHEMA {} RENAME TO public", schema.quoted()),
        "GRANT USAGE ON SCHEMA public TO PUBLIC".to_owned(),
    ]);
    Ok(Restore::Dump {
        extensions,
        before,
        after,
    })
}

/// How the data moves, decided before the tenant goes offline.
enum Restore {
    /// database → schema, through a staging database.
    IntoSchema(SchemaPlan),
    /// One `pg_dump | psql`, with statements around the dump.
    Dump {
        /// Extensions the dump itself creates (`pg_dump --extension`).
        extensions: Vec<String>,
        before: Vec<String>,
        after: Vec<String>,
    },
}

/// SIGINT / SIGTERM, caught while the tenant is offline so the move can
/// bring it back.
struct Interrupt {
    #[cfg(unix)]
    signals: [tokio::signal::unix::Signal; 2],
    #[cfg(windows)]
    stop: crate::server::shutdown::WindowsStop,
}

impl Interrupt {
    fn listen() -> Result<Self, TenancyError> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Ok(Self {
                signals: [
                    signal(SignalKind::interrupt()).map_err(TenancyError::Io)?,
                    signal(SignalKind::terminate()).map_err(TenancyError::Io)?,
                ],
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                stop: crate::server::shutdown::WindowsStop::listen().map_err(TenancyError::Io)?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        Ok(Self {})
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            let [int, term] = &mut self.signals;
            tokio::select! {
                _ = int.recv() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(windows)]
        {
            self.stop.recv().await;
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }

    /// `work`, or "interrupted" once a signal comes. Dropping `work` kills
    /// its children; a signal that came earlier is still seen here.
    async fn guard<T>(
        &mut self,
        work: impl std::future::Future<Output = Result<T, TenancyError>>,
    ) -> Result<T, TenancyError> {
        tokio::select! {
            r = work => r,
            () = self.recv() => Err(TenancyError::Validation("interrupted".into())),
        }
    }
}

/// The part of the move that runs while the tenant is offline.
struct MoveCtx<'a> {
    pools: &'a TenantPools<crate::sql::sqlx::Postgres>,
    parsed: &'a MigrateStorageArgs,
    id: i64,
    /// The move deactivated the tenant, so it brings it back.
    reactivate: bool,
    source_url: &'a str,
    source_schema: Option<&'a SchemaName>,
    target_url: &'a str,
    /// What `database_url` becomes: the reference, or the literal sealed.
    target_stored: Option<String>,
    target_schema: Option<&'a SchemaName>,
    /// The org's `login_generation`, which its schema role derives from.
    generation: crate::tenancy::logins::LoginGeneration,
    /// The record of a database rustango made for the tenant, deleted by the switch.
    made: Option<&'a TenantDatabase>,
    /// The move's own run; the tenant's row changes only while it is open.
    run: i64,
}

/// `work`, recording now and then that it goes on: a dump may take hours, and
/// a silent run is taken for dead.
async fn still_running(
    rep: &OpReporter<'_>,
    work: impl std::future::Future<Output = Result<(), TenancyError>>,
) -> Result<(), TenancyError> {
    rep.started(OperationStep::MoveData).await;
    let beat = async {
        loop {
            tokio::time::sleep(store::STALE_RUN_AFTER / 6).await;
            rep.started(OperationStep::MoveData).await;
        }
    };
    let done = tokio::select! {
        done = work => done,
        () = beat => unreachable!("the beat never ends"),
    };
    match done {
        Ok(()) => rep.ok(OperationStep::MoveData).await,
        Err(e) => return rep.fail(OperationStep::MoveData, e).await,
    }
    Ok(())
}

/// An error's text without its log prefix, to build a longer one from.
fn plain(e: &TenancyError) -> String {
    e.refusal().unwrap_or_else(|| e.to_string())
}

impl MoveCtx<'_> {
    /// No lock is held across the move: the switch and the reactivation
    /// are short updates guarded by `active = false` and by the open run. A suspension made
    /// during the move is still undone by them; a "moved by migrate"
    /// marker column would fix that (0.62.0).
    async fn run<W: Write + Send>(
        self,
        restore: Restore,
        interrupt: &mut Interrupt,
        writer: &mut W,
    ) -> Result<(), TenancyError> {
        // Only the drain and the dumps listen, so cleanup always runs.
        let result = match self.copy_and_switch(restore, interrupt, writer).await {
            Ok(()) => Ok(()),
            Err(e) if self.reactivate => match self.come_back().await {
                Ok(()) => Err(e),
                Err(again) => Err(self.left_inactive(format!("{e}; {again}"))),
            },
            Err(e) => Err(e),
        };
        crate::tenancy::invalidate_org_cache();
        self.pools.invalidate(&self.parsed.slug).await;
        result
    }

    /// The move's own `active = false`, guarded the same way as the switch.
    fn offline(&self) -> crate::query::QuerySet<Org> {
        let rows = Org::objects().where_(Org::id.eq(self.id));
        if self.reactivate {
            rows.where_(Org::active.eq(false))
        } else {
            rows
        }
    }

    async fn come_back(&self) -> Result<(), TenancyError> {
        let mut tx = self.pools.pg_registry(&self.parsed.slug)?.begin().await?;
        let back = self.offline().update().set_typed(Org::active.set(true));
        let n = back.execute_on(&mut *tx).await?;
        self.expect_ours(n, &mut tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Whether the update in `tx` found the tenant's row, now locked, and this
    /// move's run is still open: a purge that took the run for dead closed it.
    async fn expect_ours(
        &self,
        updated: u64,
        tx: &mut crate::sql::DbTx<'_, crate::sql::sqlx::Postgres>,
    ) -> Result<(), TenancyError> {
        expect_one(updated, &self.parsed.slug)?;
        let open = store::ProvisioningRun::objects()
            .where_(store::ProvisioningRun::id.eq(self.run))
            .where_(store::ProvisioningRun::state.eq(store::RunState::Running.as_str().to_owned()))
            .fetch_on(&mut **tx)
            .await?;
        if open.is_empty() {
            return Err(TenancyError::Validation(format!(
                "run {} of this move was closed meanwhile, so the tenant's row was left alone",
                self.run
            )));
        }
        Ok(())
    }

    /// `e`, plus the way back when the move left the tenant inactive.
    fn left_inactive(&self, e: impl std::fmt::Display) -> TenancyError {
        let slug = &self.parsed.slug;
        if self.reactivate {
            TenancyError::Validation(format!(
                "{e}; the tenant stays inactive: run `edit-tenant {slug} --activate`"
            ))
        } else {
            TenancyError::Validation(e.to_string())
        }
    }

    /// 3. to 5.; a failure drops what this move put in the target, and the
    /// error says what is left there.
    async fn copy_and_switch<W: Write + Send>(
        &self,
        restore: Restore,
        interrupt: &mut Interrupt,
        writer: &mut W,
    ) -> Result<(), TenancyError> {
        let restored = match self.restore(restore, interrupt, writer).await {
            Ok(restored) => restored,
            Err(e) => return Err(self.release_claim(e).await),
        };
        let rest = async {
            restored.whole()?;
            writeln!(writer, "  data move OK")?;
            // 4. Before the Org row moves, so a bad restore leaves it in place.
            self.smoke(writer).await?;
            // The restored tables belong to the registry login; the tenant role needs them.
            if let Some(s) = self.target_schema {
                self.pools
                    .ensure_tenant_role(self.generation, s.as_str())
                    .await?;
            }
            self.switch().await
        }
        .await;
        match rest {
            Ok(()) => Ok(()),
            Err(e) => Err(self.drop_copy(e).await),
        }
    }

    /// `why`, after dropping the target schema the move created, while still
    /// empty: nothing was restored into it.
    async fn release_claim(&self, why: TenancyError) -> TenancyError {
        let Some(s) = self.target_schema else {
            return why;
        };
        match crate::tenancy::provision::drop_empty_schema(self.pools, s).await {
            Ok(()) => why,
            Err(e) => TenancyError::Validation(format!(
                "{}; schema `{s}`, which this move made, or its login role is left ({}): \
                 look at it and drop it by hand before a rerun",
                plain(&why),
                plain(&e)
            )),
        }
    }

    /// `why`, after dropping the copy this move restored, so a rerun finds
    /// the target free. A target database is the operator's to recreate.
    async fn drop_copy(&self, why: TenancyError) -> TenancyError {
        let why = plain(&why);
        let Some(s) = self.target_schema else {
            return TenancyError::Validation(format!(
                "{why}; the target database holds a copy of the data: recreate the target \
                 database before a rerun"
            ));
        };
        TenancyError::Validation(match self.drop_restored_schema(s).await {
            Ok(true) => format!("{why}; the restored schema was dropped"),
            Ok(false) => format!("{why}; schema `{s}` was kept, as a tenant's row names it"),
            Err(e) => format!(
                "{why}; schema `{s}` still holds a copy of the data and could not be dropped \
                 ({}): drop it by hand before a rerun",
                plain(&e)
            ),
        })
    }

    /// Drop the schema this move created and restored into; `false` when a
    /// tenant's row names it. A switch whose commit was not acknowledged may
    /// have moved the tenant there, so its row is locked for the look.
    async fn drop_restored_schema(&self, s: &SchemaName) -> Result<bool, TenancyError> {
        let registry = self.pools.registry_pool();
        if crate::tenancy::org_host::schema_claimed(&registry, s.as_str(), Some(self.id)).await? {
            return Ok(false);
        }
        let mut tx = self.pools.pg_registry(&self.parsed.slug)?.begin().await?;
        let own: Vec<Org> = Org::objects()
            .where_(Org::id.eq(self.id))
            .select_for_update()
            .fetch_on(&mut *tx)
            .await?;
        if own.iter().any(|o| o.own_schema() == Some(s.as_str())) {
            return Ok(false);
        }
        let drop = s.drop_sql(crate::tenancy::SchemaDrop::IfExistsCascade);
        crate::sql::audited::query(drop).execute(&mut *tx).await?;
        tx.commit().await?;
        self.pools.drop_tenant_role(s.as_str()).await?;
        Ok(true)
    }

    /// Drain, then 3. dump → restore.
    async fn restore<W: Write + Send>(
        &self,
        restore: Restore,
        interrupt: &mut Interrupt,
        writer: &mut W,
    ) -> Result<Restored, TenancyError> {
        if self.reactivate {
            let drain = std::time::Duration::from_secs(self.parsed.drain_secs);
            interrupt
                .guard(async {
                    tokio::time::sleep(drain).await;
                    Ok(())
                })
                .await?;
        }
        // Streams pg_dump stdout into psql stdin so we never buffer the
        // full snapshot in memory.
        writeln!(writer, "  starting pg_dump → psql pipe…")?;
        let conn = |url| Conn::new(url).map_err(TenancyError::Validation);
        let (source, target) = (conn(self.source_url)?, conn(self.target_url)?);
        match restore {
            Restore::IntoSchema(plan) => {
                run_into_schema(
                    self.pools.pg_registry(&self.parsed.slug)?,
                    &source,
                    &target,
                    plan,
                    interrupt,
                )
                .await
            }
            Restore::Dump {
                extensions,
                before,
                after,
            } => {
                let scope = self.source_schema;
                let dump = pg_dump_to_psql(&source, scope, &extensions, &target, &before, &after);
                interrupt.guard(dump).await
            }
        }
    }

    /// Smoke-check what [`Self::restore`] moved.
    async fn smoke<W: Write + Send>(&self, writer: &mut W) -> Result<(), TenancyError> {
        smoke_check(self.target_url, self.target_schema.map(SchemaName::as_str))
            .await
            .map_err(|e| TenancyError::Validation(format!("smoke-check failed: {e}")))?;
        writeln!(writer, "  smoke-check OK")?;
        Ok(())
    }

    /// 5. Only the storage columns (and `active`), one guarded update, and
    /// the made database's record deleted in the same transaction.
    async fn switch(&self) -> Result<(), TenancyError> {
        let (database_url, schema_name) = match self.parsed.target {
            StorageMode::Database => (self.target_stored.clone(), None),
            StorageMode::Schema => (None, self.target_schema.map(|s| s.as_str().to_owned())),
        };
        let mut update = self
            .offline()
            .update()
            .set_typed(Org::storage_mode.set(self.parsed.target))
            .set_typed(Org::database_url.set(database_url))
            .set_typed(Org::schema_name.set(schema_name));
        if self.reactivate {
            update = update.set_typed(Org::active.set(true));
        }
        // The storage switch commits on its own registry transaction.
        let mut tx = self.pools.pg_registry(&self.parsed.slug)?.begin().await?;
        let n = update.execute_on(&mut *tx).await?;
        self.expect_ours(n, &mut tx).await?;
        // The update holds the tenant's row, which a setup locks to record a
        // database: none can come after this read.
        let extra = TenantDatabase::objects()
            .where_(TenantDatabase::org_id.eq(Some(self.id)))
            .where_(TenantDatabase::made_by_app.eq(true))
            .fetch_on(&mut *tx)
            .await?;
        refuse_app_databases(&self.parsed.slug, &extra)?;
        if let Some(id) = self.made.and_then(|r| r.id.get().copied()) {
            TenantDatabase::objects()
                .where_(TenantDatabase::id.eq(id))
                .delete_on(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

/// A move takes the tenant's own database only: `extra` would stay behind,
/// linked to a tenant that lives elsewhere.
fn refuse_app_databases(slug: &str, extra: &[TenantDatabase]) -> Result<(), TenancyError> {
    if extra.is_empty() {
        return Ok(());
    }
    let names: Vec<&str> = extra.iter().map(|d| d.database_name.as_str()).collect();
    Err(TenancyError::Validation(format!(
        "tenant `{slug}` has databases its app made ({}); a move would leave them behind. \
         Purge the tenant, or keep it on its saved server",
        names.join(", ")
    )))
}

/// Set the tenant's `active` column alone, and drop this process's caches.
async fn set_active(
    pools: &TenantPools<crate::sql::sqlx::Postgres>,
    slug: &str,
    id: i64,
    active: bool,
) -> Result<(), TenancyError> {
    let n = Org::objects()
        .where_(Org::id.eq(id))
        .update()
        .set_typed(Org::active.set(active))
        .execute(&pools.registry_pool())
        .await?;
    crate::tenancy::invalidate_org_cache();
    pools.invalidate(slug).await;
    expect_one(n, slug)
}

/// An Org row update must hit exactly the tenant's row: none means it was
/// deleted, or reactivated during the move.
fn expect_one(updated: u64, slug: &str) -> Result<(), TenancyError> {
    if updated == 1 {
        return Ok(());
    }
    Err(TenancyError::Validation(format!(
        "tenant `{slug}` was deleted or reactivated meanwhile; its Org row was not updated"
    )))
}

/// A URL or keyword conninfo, its password masked.
fn shown(conninfo: &str) -> String {
    if conninfo.contains("://") {
        return redact_url(conninfo);
    }
    conninfo
        .split(' ')
        .map(|kv| match kv.split_once('=') {
            Some((k, _)) if k == "password" => "password=***".to_owned(),
            _ => kv.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Where the old copy is and how to drop it. Never `purge-tenant`: it
/// drops the tenant's current (new) storage and its Org row.
/// `purge-tenant`'s check that no other tenant shares it is not done here.
fn old_copy_advice(
    source_schema: Option<&SchemaName>,
    source_ref: &str,
    made: Option<&TenantDatabase>,
) -> String {
    let what = match source_schema {
        Some(s) => format!(
            "schema `{s}` on the registry database ({}); once the new location is \
             healthy and no other tenant uses it, run `DROP SCHEMA {} CASCADE` there",
            shown(source_ref),
            s.quoted()
        ),
        None => format!(
            "the database at {}; once the new location is healthy and no other tenant \
             uses it, drop that database",
            shown(source_ref)
        ),
    };
    let made = made.map_or_else(String::new, |r| {
        let login = r
            .login_name
            .as_deref()
            .map_or_else(String::new, |l| format!(" and its login `{l}`"));
        let (name, server) = (&r.database_name, &r.server_name);
        if r.created {
            format!(
                " Database `{name}`{login} on server `{server}` are no longer tracked by \
                 rustango; drop them there by hand too."
            )
        } else {
            // The run that recorded it stopped before its `CREATE` succeeded.
            format!(
                " Its record of database `{name}`{login} on server `{server}` is gone; \
                 rustango may not have made them, so check before dropping either."
            )
        }
    });
    format!(
        "The old copy is still in {what} by hand. Not with `purge-tenant`: it would drop \
         the new location and the Org row.{made}"
    )
}

const USAGE: &str = "migrate-tenant-storage <slug> --to schema|database \
     [--database-url <conninfo>] [--schema-name <s>] \
     [--allow-extension <name>]... [--drain-secs <n>] [--dry-run]";

pub(super) fn parse_args(args: &[String]) -> Result<MigrateStorageArgs, TenancyError> {
    super::args::reject_leading_flag(args, "migrate-tenant-storage", "slug", USAGE)?;
    let mut iter = args.iter();
    let slug = iter
        .next()
        .cloned()
        .ok_or_else(|| super::args::usage_error("migrate-tenant-storage: missing <slug>".into()))?;
    let mut target: Option<StorageMode> = None;
    let mut database_url: Option<String> = None;
    let mut schema_name: Option<String> = None;
    let mut allow_extensions = Vec::new();
    let mut drain_secs = crate::tenancy::resolver::CACHE_TTL.as_secs();
    let mut dry_run = false;
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--to" => {
                let v = next_value(&mut iter, "--to")?;
                target = Some(StorageMode::from_db(&v).map_err(|e| flag_error("--to", &e))?);
            }
            "--database-url" => database_url = Some(next_value(&mut iter, "--database-url")?),
            "--schema-name" => schema_name = Some(next_value(&mut iter, "--schema-name")?),
            "--allow-extension" => {
                allow_extensions.push(next_value(&mut iter, "--allow-extension")?);
            }
            "--drain-secs" => {
                let v = next_value(&mut iter, "--drain-secs")?;
                drain_secs = v.parse().map_err(|_| {
                    super::args::usage_error(format!("--drain-secs must be a number, got `{v}`"))
                })?;
            }
            "--dry-run" => dry_run = true,
            other => {
                return Err(ArgError::unexpected("migrate-tenant-storage", other, USAGE).into());
            }
        }
    }
    let target = target.ok_or_else(|| {
        super::args::usage_error("migrate-tenant-storage: --to schema|database is required".into())
    })?;
    let refuse = |m: &str| {
        Err(super::args::usage_error(format!(
            "migrate-tenant-storage: {m}"
        )))
    };
    match target {
        StorageMode::Database if database_url.is_none() => {
            return refuse("--to database requires --database-url <conninfo>")
        }
        StorageMode::Database if schema_name.is_some() => {
            return refuse("--schema-name applies to `--to schema` only")
        }
        StorageMode::Schema if database_url.is_some() => {
            return refuse("--database-url applies to `--to database` only")
        }
        _ => {}
    }
    Ok(MigrateStorageArgs {
        slug,
        target,
        database_url,
        schema_name,
        allow_extensions,
        drain_secs,
        dry_run,
    })
}

use crate::dbshell::LibpqConn as Conn;

impl Conn {
    fn psql(&self) -> std::process::Command {
        let mut cmd = self.command("psql");
        cmd.args(["--quiet", "--no-psqlrc", "-v", "ON_ERROR_STOP=1"]);
        cmd
    }
}

/// An extension as one database has it.
struct Extension {
    name: String,
    schema: String,
    relocatable: bool,
}

impl Extension {
    fn create_in(&self, schema: &str) -> [String; 2] {
        [
            format!(
                "CREATE SCHEMA IF NOT EXISTS {}",
                crate::sql::Postgres.quote_ident(schema)
            ),
            format!(
                "CREATE EXTENSION IF NOT EXISTS {} WITH SCHEMA {} CASCADE",
                crate::sql::Postgres.quote_ident(&self.name),
                crate::sql::Postgres.quote_ident(schema)
            ),
        ]
    }

    fn move_to(&self, schema: &str) -> [String; 2] {
        [
            format!(
                "CREATE SCHEMA IF NOT EXISTS {}",
                crate::sql::Postgres.quote_ident(schema)
            ),
            format!(
                "ALTER EXTENSION {} SET SCHEMA {}",
                crate::sql::Postgres.quote_ident(&self.name),
                crate::sql::Postgres.quote_ident(schema)
            ),
        ]
    }
}

const EXTENSIONS: &str = "SELECT DISTINCT e.extname, n.nspname, e.extrelocatable \
     FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace";

async fn fetch_extensions(
    pool: &crate::sql::PgPool,
    sql: &str,
    bind: &str,
) -> Result<Vec<Extension>, TenancyError> {
    let rows: Vec<(String, String, bool)> = crate::sql::audited::query_as(sql.to_owned())
        .bind(bind)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(name, schema, relocatable)| Extension {
            name,
            schema,
            relocatable,
        })
        .collect())
}

/// The extensions that the objects of schema `$1` use. `own` is the
/// schema's tables, types and functions that no extension owns, and what
/// hangs off them (columns, defaults, CHECKs, indexes, view rules,
/// triggers); `refs` is what those reference, with array and domain types
/// mapped to their element and base types.
const USED_BY: &str = "WITH RECURSIVE own(classid, objid) AS ( \
        SELECT o.classid, o.objid FROM ( \
            SELECT 'pg_class'::regclass AS classid, c.oid AS objid FROM pg_class c \
             WHERE c.relnamespace = $1::text::regnamespace AND NOT EXISTS ( \
                SELECT 1 FROM pg_depend x WHERE x.classid = 'pg_type'::regclass \
                   AND x.objid = c.reltype AND x.deptype = 'e') \
            UNION ALL SELECT 'pg_type'::regclass, t.oid FROM pg_type t \
             WHERE t.typnamespace = $1::text::regnamespace AND t.typrelid = 0 \
               AND t.typcategory <> 'A' \
            UNION ALL SELECT 'pg_proc'::regclass, p.oid FROM pg_proc p \
             WHERE p.pronamespace = $1::text::regnamespace \
        ) o WHERE NOT EXISTS (SELECT 1 FROM pg_depend x \
            WHERE x.classid = o.classid AND x.objid = o.objid AND x.deptype = 'e') \
      UNION \
        SELECT d.classid, d.objid FROM pg_depend d \
          JOIN own ON d.refclassid = own.classid AND d.refobjid = own.objid \
         WHERE d.deptype IN ('n', 'a', 'i') \
    ), refs(classid, objid) AS ( \
        SELECT d.refclassid, d.refobjid FROM pg_depend d \
          JOIN own ON d.classid = own.classid AND d.objid = own.objid \
      UNION \
        SELECT 'pg_type'::regclass, v.base FROM refs \
          JOIN pg_type t ON refs.classid = 'pg_type'::regclass AND t.oid = refs.objid, \
          LATERAL (VALUES (t.typelem), (t.typbasetype)) v(base) \
         WHERE v.base <> 0 \
    ) \
    SELECT DISTINCT e.extname, n.nspname, e.extrelocatable FROM refs \
      JOIN pg_depend m ON m.classid = refs.classid AND m.objid = refs.objid \
       AND m.deptype = 'e' \
      JOIN pg_extension e ON e.oid = m.refobjid \
      JOIN pg_namespace n ON n.oid = e.extnamespace \
     WHERE e.extname <> 'plpgsql' ORDER BY 1";

/// The extensions `schema`'s objects use, and the ones those require.
async fn extensions_used_by(
    pool: &crate::sql::PgPool,
    schema: &str,
) -> Result<Vec<Extension>, TenancyError> {
    let mut used = fetch_extensions(pool, USED_BY, schema).await?;
    let one = format!("{EXTENSIONS} WHERE e.extname = $1");
    let mut i = 0;
    while i < used.len() {
        let requires: Option<Option<Vec<String>>> = crate::sql::sqlx::query_scalar(
            "SELECT v.requires::text[] FROM pg_available_extension_versions v \
             JOIN pg_extension e ON e.extname = v.name AND e.extversion = v.version \
             WHERE v.name = $1",
        )
        .bind(&used[i].name)
        .fetch_optional(pool)
        .await?;
        for name in requires.flatten().unwrap_or_default() {
            if !used.iter().any(|e| e.name == name) {
                used.extend(fetch_extensions(pool, &one, &name).await?);
            }
        }
        i += 1;
    }
    Ok(used)
}

/// The extensions of `used` that `pool`'s database lacks. One it has must
/// sit where the dump names it, or the restore fails after the drain;
/// one in the tenant's schema the dump creates itself.
async fn missing_on<'e>(
    pool: &crate::sql::PgPool,
    used: &'e [Extension],
    tenant_schema: &str,
) -> Result<Vec<&'e Extension>, TenancyError> {
    let sql = format!("{EXTENSIONS} WHERE e.extname = $1");
    let mut missing = Vec::new();
    for e in used {
        let Some(found) = fetch_extensions(pool, &sql, &e.name).await?.pop() else {
            missing.push(e);
            continue;
        };
        if e.schema == tenant_schema {
            return Err(TenancyError::Validation(format!(
                "extension `{}` is already on the target (schema `{}`), but the dump \
                 creates it with the tenant's schema: drop it there",
                e.name, found.schema
            )));
        }
        if found.schema != e.schema {
            return Err(TenancyError::Validation(format!(
                "extension `{}` is in schema `{}` on the target, but the tenant uses it \
                 from `{}`: move it there",
                e.name, found.schema, e.schema
            )));
        }
    }
    Ok(missing)
}

/// Refuse to create on `pool`'s server an extension it does not trust,
/// unless the operator allowed it: one untrusted extension in a tenant
/// must not install itself in a shared database.
async fn refuse_untrusted(
    pool: &crate::sql::PgPool,
    creating: &[&Extension],
    allowed: &[String],
    place: &str,
) -> Result<(), TenancyError> {
    let mut refused = Vec::new();
    for e in creating.iter().filter(|e| !allowed.contains(&e.name)) {
        let trusted: Option<bool> = crate::sql::sqlx::query_scalar(
            "SELECT v.trusted FROM pg_available_extension_versions v \
             JOIN pg_available_extensions a ON a.name = v.name \
              AND a.default_version = v.version WHERE v.name = $1",
        )
        .bind(&e.name)
        .fetch_optional(pool)
        .await?;
        if trusted != Some(true) {
            refused.push(e.name.as_str());
        }
    }
    if refused.is_empty() {
        return Ok(());
    }
    Err(TenancyError::Validation(format!(
        "extension(s) {} would be created on {place}, which does not trust them: \
         create them there by hand, or pass --allow-extension <name>",
        refused.join(", ")
    )))
}

/// Refuse an extension the target has but this user does not own: the
/// restore moves it with `ALTER EXTENSION`, which only its owner may run.
async fn refuse_foreign_owned<'e>(
    pool: &crate::sql::PgPool,
    present: impl Iterator<Item = &'e Extension>,
) -> Result<(), TenancyError> {
    let mut foreign = Vec::new();
    for e in present {
        let mine: Option<bool> = crate::sql::sqlx::query_scalar(
            "SELECT pg_has_role(extowner, 'USAGE') FROM pg_extension WHERE extname = $1",
        )
        .bind(&e.name)
        .fetch_optional(pool)
        .await?;
        if mine == Some(false) {
            foreign.push(e.name.as_str());
        }
    }
    if foreign.is_empty() {
        return Ok(());
    }
    Err(TenancyError::Validation(format!(
        "extension(s) {} on the target are owned by another role, so the restore cannot \
         move them: connect as their owner or a superuser, or drop them there",
        foreign.join(", ")
    )))
}

/// Refuse the extensions that would have to change schema but cannot.
fn refuse_fixed<'e>(fixed: impl Iterator<Item = &'e Extension>) -> Result<(), TenancyError> {
    let names: Vec<&str> = fixed.map(|e| e.name.as_str()).collect();
    if names.is_empty() {
        return Ok(());
    }
    Err(TenancyError::Validation(format!(
        "extension(s) {} cannot change schema (not relocatable), so this tenant cannot move",
        names.join(", ")
    )))
}

/// Restore a database-mode tenant's `public` into `schema` on the
/// registry. pg_dump names every object `public.`, so `public` is renamed
/// in a staging database first.
struct SchemaPlan {
    schema: SchemaName,
    /// Extensions the registry lacks, created before the restore.
    create: Vec<String>,
    /// Run in staging: the rename, and the extensions' moves.
    moves: Vec<String>,
}

/// The schemas besides `public` that hold something no extension owns.
async fn schemas_beside_public(pool: &crate::sql::PgPool) -> Result<Vec<String>, TenancyError> {
    Ok(crate::sql::sqlx::query_scalar(
        "SELECT n.nspname::text FROM pg_namespace n \
         WHERE n.nspname NOT IN ('public', 'information_schema') AND n.nspname !~ '^pg_' \
           AND EXISTS (SELECT 1 FROM pg_depend d \
             WHERE d.refclassid = 'pg_namespace'::regclass AND d.refobjid = n.oid \
               AND d.deptype = 'n' \
               AND NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = d.classid \
                               AND e.objid = d.objid AND e.deptype = 'e') \
               AND d.classid <> 'pg_extension'::regclass) \
         ORDER BY 1",
    )
    .fetch_all(pool)
    .await?)
}

/// The extensions it uses go back where the registry has them, or to
/// `public`, and the registry gets any it lacks.
async fn plan_into_schema(
    registry: &crate::sql::PgPool,
    source_url: &str,
    schema: &SchemaName,
    allowed: &[String],
) -> Result<SchemaPlan, TenancyError> {
    use crate::sql::PgPoolOptions;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(source_url)
        .await?;
    let left_out = schemas_beside_public(&pool).await;
    let extensions = extensions_used_by(&pool, "public").await;
    pool.close().await;
    let left_out = left_out?;
    if !left_out.is_empty() {
        return Err(TenancyError::Validation(format!(
            "the tenant's database also has data in these schemas: {}; the move takes only \
             `public`, so they would stay behind. Move their tables into `public`, or drop \
             them if nothing needs them, then try again",
            left_out.join(", ")
        )));
    }
    let extensions = extensions?;
    let mut create = Vec::new();
    let mut creating = Vec::new();
    let mut moves = vec![format!("ALTER SCHEMA public RENAME TO {}", schema.quoted())];
    let mut fixed = Vec::new();
    let sql = format!("{EXTENSIONS} WHERE e.extname = $1");
    for e in &extensions {
        let installed = fetch_extensions(registry, &sql, &e.name).await?;
        let home = installed.into_iter().next().map_or_else(
            || {
                create.extend(e.create_in("public"));
                creating.push(e);
                "public".to_owned()
            },
            |r| r.schema,
        );
        // Where the rename leaves it in staging.
        let at = if e.schema == "public" {
            schema.as_str()
        } else {
            &e.schema
        };
        if *at != home {
            moves.extend(e.move_to(&home));
            if !e.relocatable {
                fixed.push(e);
            }
        }
    }
    refuse_fixed(fixed.into_iter())?;
    refuse_untrusted(registry, &creating, allowed, "the registry").await?;
    Ok(SchemaPlan {
        schema: schema.clone(),
        create,
        moves,
    })
}

async fn run_into_schema(
    registry: &crate::sql::PgPool,
    source: &Conn,
    target: &Conn,
    plan: SchemaPlan,
    interrupt: &mut Interrupt,
) -> Result<Restored, TenancyError> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let staging = format!("rustango_stage_{nanos}");
    let quoted = crate::sql::Postgres.quote_ident(&staging);
    crate::sql::audited::query(format!("CREATE DATABASE {quoted}"))
        .execute(registry)
        .await?;
    let stage = target.database(&staging);
    // The dump creates the schema; drop the empty one the move claimed
    // in the same transaction, so nobody else can take the name meanwhile.
    let mut before = vec![plan.schema.drop_sql(crate::tenancy::SchemaDrop::Restrict)];
    before.extend(plan.create);
    // A dump cut before its own CREATE must not free the name on commit:
    // the schema a failed move then drops is always the one it made.
    let after = [format!(
        "CREATE SCHEMA IF NOT EXISTS {}",
        plan.schema.quoted()
    )];
    let moved = interrupt
        .guard(async {
            pg_dump_to_psql(source, None, &[], &stage, &[], &plan.moves)
                .await?
                .whole()?;
            pg_dump_to_psql(&stage, Some(&plan.schema), &[], target, &before, &after).await
        })
        .await;
    let dropped = crate::sql::audited::query(format!("DROP DATABASE {quoted} WITH (FORCE)"))
        .execute(registry)
        .await;
    match (moved?, dropped) {
        (Restored::Whole, Err(e)) => Ok(Restored::Broken(e.into())),
        (restored, _) => Ok(restored),
    }
}

/// What the target holds once `psql` committed there.
#[derive(Debug)]
enum Restored {
    Whole,
    /// A copy that is cut short, or whose move failed after it.
    Broken(TenancyError),
}

impl Restored {
    fn whole(self) -> Result<(), TenancyError> {
        match self {
            Self::Whole => Ok(()),
            Self::Broken(e) => Err(e),
        }
    }
}

/// Pipe `pg_dump <source>` into `psql <target>` in one transaction. When
/// the source is schema-scoped, pass `--schema=<name>` to pg_dump, and
/// `--extension` (pg_dump 14+) for each of `extensions`.
async fn pg_dump_to_psql(
    source: &Conn,
    source_schema: Option<&SchemaName>,
    extensions: &[String],
    target: &Conn,
    before: &[String],
    after: &[String],
) -> Result<Restored, TenancyError> {
    let mut dump_cmd = source.command("pg_dump");
    dump_cmd
        .arg("--no-owner")
        .arg("--no-acl")
        .arg("--format=plain")
        .arg("--no-publications")
        .arg("--no-subscriptions");
    if let Some(s) = source_schema {
        dump_cmd.arg(format!("--schema={}", s.quoted()));
    }
    // Quoted, so the pattern is the literal name.
    for e in extensions {
        dump_cmd.arg(format!(
            "--extension={}",
            crate::sql::Postgres.quote_ident(e)
        ));
    }

    let mut restore_cmd = target.psql();
    // psql reads no stdin once `-c` is given, so `-f -`; all in
    // one transaction, in this order.
    restore_cmd.arg("--single-transaction");
    for stmt in before {
        restore_cmd.arg("-c").arg(stmt);
    }
    restore_cmd.args(["-f", "-"]);
    for stmt in after {
        restore_cmd.arg("-c").arg(stmt);
    }
    pipe((dump_cmd, "pg_dump"), (restore_cmd, "psql restore")).await
}

/// Stream `dump`'s stdout into `restore`, reading both stderrs as they
/// run so neither blocks on a full pipe. Dropping the future kills both.
/// A dump that dies ends its output, and `restore` commits what came.
async fn pipe(
    (dump, dump_what): (std::process::Command, &str),
    (restore, restore_what): (std::process::Command, &str),
) -> Result<Restored, TenancyError> {
    let mut dump = tokio::process::Command::from(dump);
    dump.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut dump = spawn(&mut dump, dump_what)?;
    let dump_stdout: Stdio = dump
        .stdout
        .take()
        .expect("dump stdout was piped")
        .try_into()
        .map_err(TenancyError::Io)?;
    let mut restore = tokio::process::Command::from(restore);
    restore
        .stdin(dump_stdout)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let restore_child = spawn(&mut restore, restore_what)?;
    // Our copy of the piped stdin would keep the dump from seeing EPIPE.
    drop(restore);
    let (restored, dumped) =
        tokio::join!(restore_child.wait_with_output(), dump.wait_with_output());
    let (restored, dumped) = (
        restored.map_err(TenancyError::Io)?,
        dumped.map_err(TenancyError::Io)?,
    );
    let failed = |out: std::process::Output, what: &str| {
        TenancyError::Validation(format!(
            "{what} failed (exit {:?}): {}",
            out.status.code(),
            error_lines(&String::from_utf8_lossy(&out.stderr))
        ))
    };
    // A failed restore closes the pipe, which fails the dump too.
    if !restored.status.success() {
        return Err(failed(restored, restore_what));
    }
    if !dumped.status.success() {
        return Ok(Restored::Broken(failed(dumped, dump_what)));
    }
    Ok(Restored::Whole)
}

/// Both client tools start here, checked while the tenant is still online.
async fn client_tools_run() -> Result<(), TenancyError> {
    for tool in ["pg_dump", "psql"] {
        let mut cmd = tokio::process::Command::new(tool);
        cmd.arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = spawn(&mut cmd, tool)?.wait().await?;
        if !status.success() {
            return Err(TenancyError::Validation(format!(
                "`{tool} --version` failed ({status}); fix the Postgres client tools first"
            )));
        }
    }
    Ok(())
}

fn spawn(
    cmd: &mut tokio::process::Command,
    what: &str,
) -> Result<tokio::process::Child, TenancyError> {
    cmd.spawn().map_err(|e| {
        TenancyError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("failed to spawn `{what}`: {e} — install Postgres client tools?"),
        ))
    })
}

/// The lines that say why a client failed: psql prints NOTICEs first, so
/// its ERROR/DETAIL/HINT lines, else the last lines.
fn error_lines(s: &str) -> String {
    const MARKS: [&str; 6] = ["ERROR:", "FATAL:", "DETAIL:", "HINT:", "CONTEXT:", "error:"];
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    let errors: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| MARKS.iter().any(|m| l.contains(m)))
        .take(6)
        .collect();
    let shown = if errors.is_empty() {
        &lines[lines.len().saturating_sub(6)..]
    } else {
        &errors[..]
    };
    shown.join(" | ")
}

/// The target's `public` must be empty and ours to drop, or the restore
/// fails at `DROP SCHEMA public`.
async fn check_public_is_replaceable(target_url: &str) -> Result<(), TenancyError> {
    use crate::sql::PgPoolOptions;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(target_url)
        .await?;
    let owned: Option<bool> = crate::sql::sqlx::query_scalar(
        "SELECT pg_has_role(nspowner, 'USAGE') FROM pg_namespace WHERE nspname = 'public'",
    )
    .fetch_optional(&pool)
    .await?;
    // What DROP SCHEMA would refuse on, without an extension's members.
    let objects: Vec<String> = crate::sql::sqlx::query_scalar(
        "SELECT pg_describe_object(d.classid, d.objid, d.objsubid) FROM pg_depend d \
         WHERE d.refclassid = 'pg_namespace'::regclass \
           AND d.refobjid = 'public'::regnamespace AND d.deptype = 'n' \
           AND NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = d.classid \
                           AND e.objid = d.objid AND e.deptype = 'e') \
         ORDER BY 1",
    )
    .fetch_all(&pool)
    .await?;
    pool.close().await;
    if owned != Some(true) {
        return Err(TenancyError::Validation(
            "the target database's `public` schema must be droppable by this user: \
             connect as the database owner (PG 15+) or a superuser"
                .into(),
        ));
    }
    if !objects.is_empty() {
        let shown = objects
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return Err(TenancyError::Validation(format!(
            "the target database's `public` schema must be empty, it holds {} object(s): \
             {shown}. Use an empty database; keep extensions in their own schema",
            objects.len()
        )));
    }
    Ok(())
}

/// Check `rustango_users` is reachable at the new location; rows or not.
/// Schema-qualified: through the search_path, `public.rustango_users`
/// passed for an empty target schema.
async fn smoke_check(target_url: &str, target_schema: Option<&str>) -> Result<(), TenancyError> {
    use crate::sql::PgPoolOptions;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(target_url)
        .await?;
    let stmt = format!(
        "SELECT 1 FROM {}.rustango_users LIMIT 1",
        crate::sql::Postgres.quote_ident(target_schema.unwrap_or("public"))
    );
    let res = crate::sql::audited::query(stmt).fetch_optional(&pool).await;
    pool.close().await;
    res?;
    Ok(())
}

use crate::sql::connect_diagnosis::redact as redact_url;

#[cfg(test)]
mod tests {
    use super::*;

    fn s(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn parse_args_requires_slug() {
        let err = parse_args(&[]).unwrap_err();
        assert!(format!("{err}").contains("missing <slug>"));
    }

    #[test]
    fn parse_args_requires_to_flag() {
        let err = parse_args(&s(&["acme"])).unwrap_err();
        assert!(format!("{err}").contains("--to"));
    }

    #[test]
    fn parse_args_rejects_unknown_to_value() {
        let err = parse_args(&s(&["acme", "--to", "redis"])).unwrap_err();
        assert!(
            format!("{err}").contains("--to: unknown value `redis` for StorageMode"),
            "{err}"
        );
    }

    #[test]
    fn parse_args_accepts_schema_target() {
        let parsed = parse_args(&s(&["acme", "--to", "schema"])).unwrap();
        assert_eq!(parsed.slug, "acme");
        assert_eq!(parsed.target, StorageMode::Schema);
        assert!(!parsed.dry_run);
    }

    #[test]
    fn parse_args_accepts_database_target_with_url() {
        let parsed = parse_args(&s(&[
            "acme",
            "--to",
            "database",
            "--database-url",
            "postgres://x:y@h/d",
            "--dry-run",
        ]))
        .unwrap();
        assert_eq!(parsed.target, StorageMode::Database);
        assert_eq!(parsed.database_url.as_deref(), Some("postgres://x:y@h/d"));
        assert!(parsed.dry_run);
    }

    #[test]
    fn parse_args_collects_allowed_extensions() {
        let parsed = parse_args(&s(&[
            "acme",
            "--to",
            "schema",
            "--allow-extension",
            "postgis",
            "--allow-extension",
            "dblink",
        ]))
        .unwrap();
        assert_eq!(parsed.allow_extensions, ["postgis", "dblink"]);
    }

    /// Waits out the tenant cache TTL unless told otherwise.
    #[test]
    fn parse_args_drain_secs() {
        let parsed = parse_args(&s(&["acme", "--to", "schema"])).unwrap();
        let ttl = crate::tenancy::resolver::CACHE_TTL.as_secs();
        assert_eq!(parsed.drain_secs, ttl);
        let parsed = parse_args(&s(&["acme", "--to", "schema", "--drain-secs", "5"])).unwrap();
        assert_eq!(parsed.drain_secs, 5);
        assert!(parse_args(&s(&["acme", "--to", "schema", "--drain-secs", "x"])).is_err());
    }

    /// A flag the target never reads is refused, not dropped.
    #[test]
    fn parse_args_refuses_flags_the_target_ignores() {
        let url = "postgres://x:y@h/d";
        let err = parse_args(&s(&[
            "acme",
            "--to",
            "database",
            "--database-url",
            url,
            "--schema-name",
            "x",
        ]))
        .unwrap_err();
        assert!(
            format!("{err}").contains("--schema-name applies to `--to schema`"),
            "{err}"
        );
        let err = parse_args(&s(&["acme", "--to", "schema", "--database-url", url])).unwrap_err();
        assert!(
            format!("{err}").contains("--database-url applies to `--to database`"),
            "{err}"
        );
        let err = parse_args(&s(&["acme", "--to", "database"])).unwrap_err();
        assert!(
            format!("{err}").contains("requires --database-url"),
            "{err}"
        );
    }

    #[test]
    fn parse_args_rejects_unknown_flag() {
        let err = parse_args(&s(&["acme", "--to", "schema", "--foo"])).unwrap_err();
        assert!(format!("{err}").contains("unknown flag `--foo`"));
    }

    #[test]
    fn redact_url_masks_password() {
        assert_eq!(
            redact_url("postgres://alice:secret@db.example.com/mydb"),
            "postgres://alice:***@db.example.com/mydb",
        );
    }

    #[test]
    fn redact_url_handles_no_password() {
        assert_eq!(
            redact_url("postgres://alice@db.example.com/mydb"),
            "postgres://alice@db.example.com/mydb",
        );
    }

    #[test]
    fn redact_url_handles_no_scheme() {
        assert_eq!(redact_url("just-a-string"), "just-a-string");
    }

    /// `script` run by `sh -c`.
    fn sh(script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    /// The dump's stderr is read while it runs: unread, >64 KiB of
    /// warnings filled the pipe and hung both clients.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_chatty_dump_does_not_hang_the_pipe() {
        let dump = sh("head -c 300000 /dev/zero | tr '\\0' w >&2; echo data");
        let done = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            pipe((dump, "dump"), (sh("cat >/dev/null"), "restore")),
        )
        .await;
        assert!(matches!(done, Ok(Ok(Restored::Whole))), "{done:?}");
    }

    /// SIGTERM during the dump stops it and kills both children, so the
    /// move can bring the tenant back before the supervisor kills us.
    /// It signals the whole test process, so it needs nextest's one
    /// process per test.
    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_during_the_dump_kills_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("pid");
        let dump = sh(&format!("echo $$ > '{}'; exec sleep 8", pid_file.display()));
        let mut interrupt = Interrupt::listen().expect("listen");
        let started = std::time::Instant::now();
        let term = async {
            while !pid_file.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let me = std::process::id().to_string();
            let sent = std::process::Command::new("kill")
                .args(["-TERM", &me])
                .status();
            assert!(sent.expect("kill").success());
        };
        let work = interrupt.guard(pipe((dump, "dump"), (sh("cat >/dev/null"), "restore")));
        let (done, ()) = tokio::join!(work, term);
        let err = done.expect_err("interrupted");
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
        let pid = std::fs::read_to_string(&pid_file).expect("pid");
        let gone = || {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .expect("ps");
            let stat = String::from_utf8_lossy(&out.stdout);
            stat.trim().is_empty() || stat.trim_start().starts_with('Z')
        };
        for _ in 0..100 {
            if gone() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the dump outlived the interrupt");
    }

    /// psql's error is shown, not the NOTICE lines before it.
    #[test]
    fn a_failure_shows_the_error_behind_the_notices() {
        let mut stderr = String::new();
        for i in 0..8 {
            stderr.push_str(&format!(
                "psql:<stdin>:{i}: NOTICE:  table \"t{i}\" does not exist\n"
            ));
        }
        stderr.push_str("psql:<stdin>:40: ERROR:  must be owner of extension citext\n");
        stderr.push_str("CONTEXT:  extension citext\n");
        let shown = error_lines(&stderr);
        assert!(
            shown.contains("must be owner of extension citext"),
            "{shown}"
        );
        assert!(!shown.contains("NOTICE"), "{shown}");
        // No ERROR line at all: the tail, where a client prints its reason.
        let tail = error_lines("a\nb\nc\nd\ne\nf\ng\npg_dump: aborting\n");
        assert!(tail.ends_with("pg_dump: aborting"), "{tail}");
    }

    /// A printed conninfo never shows its password.
    #[test]
    fn shown_masks_keyword_and_url_passwords() {
        assert_eq!(
            shown("host=db user=al password=s3cret dbname=app"),
            "host=db user=al password=*** dbname=app"
        );
        assert_eq!(
            shown("postgres://al:s3cret@h/app"),
            "postgres://al:***@h/app"
        );
        assert_eq!(shown("env://ACME_DB"), "env://ACME_DB");
    }

    /// An Org update that hits no row is an error, not a success.
    #[test]
    fn expect_one_refuses_a_missing_row() {
        assert!(expect_one(1, "acme").is_ok());
        let err = expect_one(0, "acme").unwrap_err().to_string();
        assert!(err.contains("`acme` was deleted or reactivated"), "{err}");
    }

    /// An empty target schema fails even with `public.rustango_users`
    /// present. Own database, so `public` is ours; skips without `DATABASE_URL`.
    #[tokio::test]
    async fn smoke_check_looks_only_in_the_target_schema() {
        use crate::sql::sqlx;
        let Ok(admin_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let admin = crate::sql::PgPool::connect(&admin_url).await.unwrap();
        let drop_db = "DROP DATABASE IF EXISTS rustango_t1864 WITH (FORCE)";
        sqlx::query(drop_db).execute(&admin).await.unwrap();
        sqlx::query("CREATE DATABASE rustango_t1864")
            .execute(&admin)
            .await
            .unwrap();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let url = format!("{base}/rustango_t1864");
        let pool = crate::sql::PgPool::connect(&url).await.unwrap();
        for stmt in [
            "CREATE TABLE public.rustango_users (id BIGINT)",
            "CREATE SCHEMA acme",
            "CREATE SCHEMA moved",
            "CREATE TABLE moved.rustango_users (id BIGINT)",
        ] {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }

        assert!(smoke_check(&url, Some("acme")).await.is_err());
        smoke_check(&url, Some("moved")).await.unwrap();
        smoke_check(&url, None).await.unwrap();
        sqlx::query("DROP TABLE public.rustango_users")
            .execute(&pool)
            .await
            .unwrap();
        assert!(smoke_check(&url, None).await.is_err());

        pool.close().await;
        sqlx::query(drop_db).execute(&admin).await.unwrap();
    }

    /// A tenant with a database its app made cannot move: the app record
    /// would outlive the own one and read as the tenant's database.
    #[tokio::test]
    async fn a_tenant_with_app_databases_is_not_moved() {
        use crate::sql::{sqlx, Auto};
        let Ok(admin_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let admin = crate::sql::PgPool::connect(&admin_url).await.unwrap();
        let drop_db = "DROP DATABASE IF EXISTS rustango_t_appmove WITH (FORCE)";
        sqlx::query(drop_db).execute(&admin).await.unwrap();
        sqlx::query("CREATE DATABASE rustango_t_appmove")
            .execute(&admin)
            .await
            .unwrap();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let url = format!("{base}/rustango_t_appmove");
        let pg = crate::sql::PgPool::connect(&url).await.unwrap();
        let registry = crate::sql::Pool::Postgres(pg.clone());
        crate::testkit::migrate_framework(&registry).await.unwrap();
        let mut org = crate::testkit::org_with(|o| {
            o.database_url = Some(url.clone());
        });
        org.insert(&registry).await.unwrap();
        let id = *org.id.get().unwrap();
        for (name, login) in [("acme", Some("acme")), ("acme_extra", None)] {
            let mut record = TenantDatabase {
                id: Auto::default(),
                org_slug: "acme".into(),
                org_id: Some(id),
                server_name: "s".into(),
                database_name: name.into(),
                login_name: login.map(Into::into),
                created: true,
                made_by_app: login.is_none(),
                created_at: Auto::default(),
            };
            record.insert(&registry).await.unwrap();
        }
        let pools = TenantPools::new(pg.clone());
        let mut out = Vec::new();
        let moved = migrate_tenant_storage_cmd(
            &pools,
            &url,
            &s(&["acme", "--to", "schema", "--dry-run"]),
            &mut out,
        )
        .await;
        pg.close().await;
        sqlx::query(drop_db).execute(&admin).await.unwrap();
        let e = moved.expect_err("refused");
        assert!(e.to_string().contains("acme_extra"), "{e}");
    }

    async fn open_move(registry: &crate::sql::Pool, org: &Org) -> i64 {
        let run = store::open_operation_run(registry, RunKind::MoveStorage, org, None).await;
        *run.unwrap().id.get().unwrap()
    }

    /// A failed move drops the schema it restored, and never one a tenant's
    /// row names: a switch can commit and still report an error.
    #[tokio::test]
    async fn a_failed_move_never_drops_a_schema_in_use() {
        use crate::sql::sqlx;
        let Ok(admin_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let admin = crate::sql::PgPool::connect(&admin_url).await.unwrap();
        let drop_db = "DROP DATABASE IF EXISTS rustango_t_dropcopy WITH (FORCE)";
        sqlx::query(drop_db).execute(&admin).await.unwrap();
        sqlx::query("CREATE DATABASE rustango_t_dropcopy")
            .execute(&admin)
            .await
            .unwrap();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let url = format!("{base}/rustango_t_dropcopy");
        let pg = crate::sql::PgPool::connect(&url).await.unwrap();
        let registry = crate::sql::Pool::Postgres(pg.clone());
        crate::testkit::migrate_framework(&registry).await.unwrap();
        let mut org = crate::testkit::org_with(|o| {
            o.database_url = Some("postgres://acme:pw@db.example/acme".into());
            o.active = false;
        });
        org.insert(&registry).await.unwrap();
        let pools = TenantPools::new(pg.clone());
        let parsed = parse_args(&s(&["acme", "--to", "schema"])).unwrap();
        let schema = SchemaName::parse("acme").unwrap();
        let ctx = MoveCtx {
            pools: &pools,
            parsed: &parsed,
            id: *org.id.get().unwrap(),
            reactivate: false,
            source_url: &url,
            source_schema: None,
            target_url: &url,
            target_stored: None,
            target_schema: Some(&schema),
            generation: crate::tenancy::logins::LoginGeneration::ZERO,
            made: None,
            run: open_move(&registry, &org).await,
        };
        let make = || async {
            for stmt in [
                "CREATE SCHEMA acme",
                "CREATE TABLE acme.rustango_users (id BIGINT)",
            ] {
                sqlx::query(stmt).execute(&pg).await.unwrap();
            }
        };
        let failed = || TenancyError::Validation("late".into());
        make().await;
        let dropped = ctx.drop_copy(failed()).await.to_string();
        make().await;
        ctx.switch().await.unwrap();
        let kept = ctx.drop_copy(failed()).await.to_string();
        let there = crate::tenancy::migrate::schema_exists(&pg, "acme").await;
        pools.registry_pool().close().await;
        pg.close().await;
        sqlx::query(drop_db).execute(&admin).await.unwrap();
        assert_eq!(
            dropped,
            "tenancy validation: late; the restored schema was dropped"
        );
        assert!(kept.contains("was kept"), "{kept}");
        assert!(there.unwrap(), "the tenant's schema was dropped");
    }

    /// A move away from a database rustango made deletes its record with the
    /// switch, and the advice names the login left on the server.
    #[tokio::test]
    async fn the_switch_deletes_the_made_database_record() {
        use crate::sql::{sqlx, Auto};
        let Ok(admin_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let admin = crate::sql::PgPool::connect(&admin_url).await.unwrap();
        let drop_db = "DROP DATABASE IF EXISTS rustango_t_switch WITH (FORCE)";
        sqlx::query(drop_db).execute(&admin).await.unwrap();
        sqlx::query("CREATE DATABASE rustango_t_switch")
            .execute(&admin)
            .await
            .unwrap();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let url = format!("{base}/rustango_t_switch");
        let pg = crate::sql::PgPool::connect(&url).await.unwrap();
        let registry = crate::sql::Pool::Postgres(pg.clone());
        crate::testkit::migrate_framework(&registry).await.unwrap();
        let mut org = crate::testkit::org_with(|o| {
            o.database_url = Some("postgres://acme:pw@db.example/acme".into());
            o.active = false;
        });
        org.insert(&registry).await.unwrap();
        let id = *org.id.get().unwrap();
        let mut record = TenantDatabase {
            id: Auto::default(),
            org_slug: "acme".into(),
            org_id: Some(id),
            server_name: "s".into(),
            database_name: "acme".into(),
            login_name: Some("acme".into()),
            created: true,
            made_by_app: false,
            created_at: Auto::default(),
        };
        record.insert(&registry).await.unwrap();

        let pools = TenantPools::new(pg.clone());
        let parsed = parse_args(&s(&["acme", "--to", "schema"])).unwrap();
        let schema = SchemaName::parse("acme").unwrap();
        let run = open_move(&registry, &org).await;
        let ctx = |made| MoveCtx {
            pools: &pools,
            parsed: &parsed,
            id,
            reactivate: false,
            source_url: &url,
            source_schema: None,
            target_url: &url,
            target_stored: None,
            target_schema: Some(&schema),
            generation: crate::tenancy::logins::LoginGeneration::ZERO,
            made,
            run,
        };
        // A setup rerun made a database after the move's first check.
        let mut late = TenantDatabase::new("acme", "s", "acme_late");
        (late.org_id, late.made_by_app) = (Some(id), true);
        late.insert(&registry).await.unwrap();
        let refused = ctx(Some(&record)).switch().await;
        let kept = TenantDatabase::of_org(&registry, &org).await.unwrap();
        late.delete(&registry).await.unwrap();
        // A purge waits for the move; one that took its run for dead stops the switch.
        let purge = store::open_operation_run(&registry, RunKind::Purge, &org, None).await;
        let dead = MoveCtx {
            run: run + 1000,
            ..ctx(Some(&record))
        };
        let stopped = dead.switch().await;
        let unmoved: Vec<Org> = Org::objects().fetch_on(&pg).await.unwrap();
        ctx(Some(&record)).switch().await.unwrap();
        let left = TenantDatabase::of_org(&registry, &org).await.unwrap();
        let moved: Vec<Org> = Org::objects().fetch_on(&pg).await.unwrap();
        pg.close().await;
        sqlx::query(drop_db).execute(&admin).await.unwrap();
        let e = purge.expect_err("a purge ran during the move").to_string();
        assert!(e.contains(&format!("run {run}")), "{e}");
        let e = stopped.expect_err("a closed run moved the tenant");
        assert!(e.to_string().contains("was closed meanwhile"), "{e}");
        assert_eq!(unmoved[0].storage_mode, StorageMode::Database);
        let e = refused.expect_err("an app database would stay behind");
        assert!(e.to_string().contains("acme_late"), "{e}");
        assert_eq!(kept.unwrap().database_name, "acme");
        assert!(left.is_none(), "the record is still linked");
        assert_eq!(moved[0].storage_mode, StorageMode::Schema);
        let advice = old_copy_advice(None, "postgres://acme:pw@db.example/acme", Some(&record));
        assert!(advice.contains("login `acme`"), "{advice}");
        assert!(advice.contains("server `s`"), "{advice}");
        assert!(advice.contains("drop them there by hand"), "{advice}");
    }

    /// A record whose `CREATE` never succeeded may name a database that is not
    /// ours: the advice says to check, not to drop.
    #[test]
    fn the_advice_drops_only_what_rustango_made() {
        let record = TenantDatabase {
            id: crate::sql::Auto::default(),
            org_slug: "acme".into(),
            org_id: Some(1),
            server_name: "s".into(),
            database_name: "acme".into(),
            login_name: Some("acme".into()),
            created: false,
            made_by_app: false,
            created_at: crate::sql::Auto::default(),
        };
        let advice = old_copy_advice(None, "postgres://acme@db.example/acme", Some(&record));
        assert!(!advice.contains("drop them there by hand"), "{advice}");
        assert!(advice.contains("check before dropping"), "{advice}");
    }
}
