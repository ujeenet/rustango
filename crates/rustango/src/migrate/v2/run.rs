//! The v2 runner: migrate and downgrade with units, fenced on a run id,
//! resumable from the frozen unit plan (6.2, 6.3, 6.5, 7.1, 9.2).
//!
//! Runs a single database, a tenancy registry or one tenant ([`RunAs`]);
//! batched ops move in batches, capped per run on the CLI.

use super::catalog::CatalogError;
use super::preflight::Need;
use super::session::DdlConn;
use super::step::{Batch, Progress, Scope, StepCtx, StepError, UnitError};
use crate::core::{FieldType, ModelScope, SqlValue};
#[cfg(feature = "sqlite")]
use crate::migrate::rebuild;
use crate::migrate::runner::Unfinished;
use crate::orm::databases;
use crate::{migrate, sql};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{atomic, Arc};
use std::time::{Duration, Instant};
use std::{fs, future, slice};

use super::format::{DataDown, File, Kind, OnFresh, Op, OpEnvelope, Phase};
use super::history::History;
use super::invert::{invert, Allow};
use super::ledger::{Brief, Ledger, ReadState, Row, RowState, Walk};
use super::load::{load_project, Loaded, Project};
use super::probe::{drift, probe, Mismatch, Renamed, Repair, Verdict};
use super::render::{render_plan, BatchPlan, Expect, Place, TableRef, Unit, UnitKind};
use super::replay::{apply, apply_file, Created, Ctx};
use super::state::{Backend, ColumnDef, HashMemo, State, TableState, Target};
use super::{
    catalog, checksum, data, format, history, ledger, load, preflight, render, session, state,
    step, system, Code, LoadError,
};
use crate::migrate::places::Placement;
use crate::migrate::{
    ensure, library, runner, LockScope, LockWaitScope, MigrateError, TableLockTimeout,
};
use crate::sql::{
    raw_execute_pool, raw_execute_tx, raw_query_pool, DialectKind, ExecError, Pool, PoolConn,
    PoolTx,
};

/// Run options.
#[derive(Debug, Default, Clone)]
pub(crate) struct Options {
    /// Record an adopt checkpoint over a catalog that differs from it, with the reason.
    pub(crate) accept_drift: Option<String>,
    /// Let a rollback re-create dropped tables and columns empty.
    pub(crate) accept_data_loss: bool,
    /// Plan only: list the SQL each pending migration would run.
    pub(crate) dry_run: bool,
    /// Set by a shutdown signal: the run stops after the unit in flight and
    /// the next start resumes (6.11).
    pub(crate) stop: Option<Arc<AtomicBool>>,
    /// The engine v1 ledger name whose v2 ledger this app uses; `None` = default.
    pub(crate) ledger: Option<String>,
    /// `--accept-step-change <id> --reason <why>`: resume a partial or
    /// failed data step whose code changed, recording the new hash.
    pub(crate) accept_step_change: Option<(String, String)>,
    /// One of many runs: `accept_step_change` may have nothing to accept here.
    pub(crate) accept_step_unused: bool,
    /// A data unit's statement runs at most this long; `None` = 5 min.
    pub(crate) data_statement_timeout: Option<Duration>,
    /// CLI `--max-duration`: stop cleanly between batches once it passes.
    pub(crate) max_duration: Option<Duration>,
    /// A CLI run honours `max_batches_per_run`; boot and embedded runs move
    /// every batch, so `/ready` never opens on a half-done move.
    pub(crate) per_run_limits: bool,
    /// Row estimate above which a batched op is a long move (`MV2-W011`).
    pub(crate) long_move_rows: Option<u64>,
    /// A boot waiter gives up when the lock holder's heartbeat is this old
    /// while it still holds the lock (6.11); `None` waits on.
    pub(crate) stale_after: Option<Duration>,
    /// `--accept-archive-size`: archive a drop above [`ARCHIVE_LIMIT`].
    pub(crate) accept_archive_size: bool,
    /// A single database, or under tenancy the registry chain or one
    /// tenant's chain (8.1).
    pub(crate) run_as: RunAs,
    /// The lock this run takes; a schema-mode tenant names its schema (6.6).
    pub(crate) lock_scope: LockScope,
    /// A tenant run: the registry ids applied, which `requires:
    /// "registry:<id>"` checks; `None` refuses such a file (8.4).
    pub(crate) registry_applied: Option<BTreeSet<String>>,
    /// A registry run: tenant ids every tenant has applied, which
    /// `requires: "tenants:<id>"` checks; `None` refuses such a file.
    pub(crate) tenants_applied: Option<BTreeSet<String>>,
    /// A registry run: tenants the fleet could not read, so `tenants_applied`
    /// may be wrong for them; a `requires: "tenants:<id>"` refuses, naming them.
    pub(crate) tenants_unknown: Vec<String>,
    /// A tenant run: the tenant's login role, which gets no write access
    /// to the ledger tables (8.1). PG only.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) revoke_from: Option<String>,
    /// `--accept-failover <reason>`: a recorded MySQL DDL session ran on
    /// another server; resume probes without ending it, logged (14 item 16).
    pub(crate) accept_failover: Option<String>,
    /// `--resume-forward`: a half rolled back migration goes forward again
    /// from where the rollback stopped (7.6).
    pub(crate) resume_forward: bool,
    /// `down --cascade`: roll back dependents in other apps too (7.1).
    pub(crate) cascade: bool,
    /// `apply <target>`: stop after this migration (`<app>:<id>` or `<id>`).
    pub(crate) up_to: Option<String>,
    /// `--phase expand` and the fleet's expand stage: stop before the first
    /// pending contract file (8.3).
    pub(crate) stop_before_contract: bool,
    /// The fleet's planner: the state at this target's applied set comes
    /// from the tip instead of a forward replay (4.2, 8.3).
    pub(crate) plan: Option<Arc<super::plan::TipPlanner>>,
    /// A fresh target installs the tip state in one go and runs the fresh
    /// data steps, when every one comes after the last schema op on its
    /// tables (8.5); otherwise every file runs.
    pub(crate) fast_fresh: bool,
    /// How often a run holding the lock refreshes its heartbeat; `None` = 30 s.
    pub(crate) heartbeat_every: Option<Duration>,
    /// Run only the chain of this configured database (target `database`);
    /// `pool` is that database.
    pub(crate) database: Option<String>,
    /// Test failpoint: stop as if the process died.
    #[cfg(test)]
    pub(crate) crash: Option<Crash>,
}

impl Options {
    /// The chains a run on its pool runs, in order.
    pub(crate) fn chains(&self) -> &'static [Target] {
        if self.database.is_some() {
            &[Target::Database]
        } else {
            self.run_as.chains()
        }
    }
}

/// Where a test run stops as if killed, counted in units this run ran.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Crash {
    BeforeUnit(usize),
    /// After a batch's statement, before its commit (counted in batches).
    MidBatch(usize),
    /// The batch committed and its answer was lost (counted in batches).
    LostAck(usize),
    /// An unbatched transactional unit committed and its answer was lost.
    LostUnitAck(usize),
    /// After a data unit's statement, before its commit.
    AfterData(usize),
    /// After an autocommit unit's started mark, before its statement.
    AfterStart(usize),
    /// An autocommit unit's statement left running on the server, as a
    /// killed client's DDL keeps running (6.3).
    DdlLeftRunning(usize),
    AfterStatement(usize),
    /// Between a rollback's began event and its row turning `rolling_back`.
    BeforeRollbackBegins,
    /// After a rolled-back row's delete, before its transaction commits.
    MidForget,
}

/// What a run did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    /// With `dry_run`: per migration, the SQL it would run.
    pub(crate) planned: Vec<String>,
    pub(crate) system: Vec<String>,
    pub(crate) applied: Vec<String>,
    pub(crate) rolled_back: Vec<String>,
    /// Data steps whose code changed after they ran, and long moves.
    pub(crate) warnings: Vec<String>,
    /// Why a clean stop ended the run early; the next run resumes.
    pub(crate) stopped: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RunError {
    #[error(transparent)]
    Load(#[from] LoadError),
    #[error(transparent)]
    Db(#[from] MigrateError),
    /// A planned stop (SIGTERM, `--max-duration`, a batch cap): the row is
    /// failed with class `stopped` and the next run resumes it.
    #[error("{}: {}", STOPPED, .0)]
    Stopped(String),
}

/// How status, boot and the CLI name a planned stop.
pub(crate) const STOPPED: &str = "stopped, resumes on the next run";

/// The database a boot run applied migrations on, for its log lines.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AppliedOn<'a> {
    /// The single database.
    #[cfg_attr(not(feature = "manage"), allow(dead_code))]
    Database,
    /// The tenancy registry.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    Registry,
    /// One tenant, by slug.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    Tenant(&'a str),
}

/// One INFO line per applied id: what an operator reads in the deploy log.
#[cfg_attr(not(any(feature = "manage", feature = "tenancy")), allow(dead_code))]
pub(crate) fn log_applied(on: AppliedOn<'_>, ids: &[String]) {
    for id in ids {
        match on {
            AppliedOn::Database => {
                tracing::info!(target: "rustango::migrate", migration = %id, "applied");
            }
            AppliedOn::Registry => {
                tracing::info!(target: "rustango::migrate", registry = true, migration = %id, "applied");
            }
            AppliedOn::Tenant(slug) => {
                tracing::info!(target: "rustango::migrate", tenant = %slug, migration = %id, "applied");
            }
        }
    }
}

impl From<ExecError> for RunError {
    fn from(e: ExecError) -> Self {
        Self::Db(e.into())
    }
}

impl From<CatalogError> for RunError {
    fn from(e: CatalogError) -> Self {
        Self::Db(e.into())
    }
}

impl From<crate::sql::sqlx::Error> for RunError {
    fn from(e: crate::sql::sqlx::Error) -> Self {
        Self::Db(e.into())
    }
}

impl From<RunError> for MigrateError {
    fn from(e: RunError) -> Self {
        match e {
            RunError::Load(e) => e.into(),
            RunError::Db(e) => e,
            RunError::Stopped(why) => Self::Stopped(why),
        }
    }
}

impl RunError {
    pub(crate) fn code(&self) -> Option<Code> {
        match self {
            Self::Load(e) => Some(e.code),
            Self::Db(_) | Self::Stopped(_) => None,
        }
    }
}

fn refused(code: Code, at: &str, msg: impl Into<String>) -> RunError {
    RunError::Load(LoadError::new(code, at, msg))
}

/// `-- places: …` for a plan: each logical schema the run's chains hold,
/// with this database's physical name.
/// Where a rollback probe reads each table.
type ProbeAt = BTreeMap<String, TableRef>;

/// A rollback probe that runs after earlier reverse units: its forward op,
/// what it checks, and where its tables are by then.
type Late = (usize, Need, ProbeAt);

fn plan_places(
    project: &Project,
    placement: &Placement,
    opts: &Options,
) -> Result<Option<String>, RunError> {
    // Nothing placed: no header, and no replay per database.
    if !project.files.iter().any(|f| f.file.places()) {
        return Ok(None);
    }
    let states = load::replay_with(project, |_, _, _| {})?;
    let logical: Vec<String> = opts
        .chains()
        .iter()
        .filter_map(|c| states.get(c))
        .flat_map(state::logical_schemas)
        .collect();
    Ok(Place::Run(placement).describe(logical.iter().map(String::as_str)))
}

/// The names `t` takes in its schema on `b`, its own with `with_table`.
fn clash_names(b: Backend, t: &TableState, with_table: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if with_table {
        out.push(t.name.to_string());
    }
    match b {
        Backend::Postgres => {
            out.extend(t.pg_pkey.iter().chain(&t.pg_sequence).cloned());
            out.extend(
                t.indexes
                    .iter()
                    .filter(|i| !i.skipped_on.contains(&b))
                    .map(|i| i.name.clone()),
            );
        }
        Backend::Mysql => {
            out.extend(t.checks.iter().map(|c| c.name.clone()));
            out.extend(t.fks.iter().map(|f| f.name.clone()));
        }
        Backend::Sqlite => {}
    }
    out
}

/// Where `t` is in `st` for this run; a name the rule refuses is refused at `at`.
fn place_of(place: Place<'_>, st: &State, t: &str, at: &str) -> Result<TableRef, RunError> {
    place
        .of(st, t)
        .map_err(|e| refused(Code::AliasRule, at, e.to_string()))
}

pub(crate) fn backend_of(pool: &Pool) -> Backend {
    Backend::of(pool.dialect().kind())
}

/// A fencing token unique to this run: time, process and a counter, hashed.
pub(crate) fn new_run_id() -> String {
    use sha2::Digest as _;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = COUNTER.fetch_add(1, atomic::Ordering::Relaxed);
    let seed = format!("{nanos}:{}:{n}", std::process::id());
    checksum::hex(&sha2::Sha256::digest(seed.as_bytes()))[..32].to_owned()
}

/// `body` under the fleet lock on the registry (8.3): a second
/// orchestrator waits; per-target runs inside take their own locks.
///
/// # Errors
/// The lock's error, or `body`'s.
#[cfg(feature = "tenancy")]
pub(crate) async fn fleet_locked<F, Fut, R>(registry: &Pool, body: F) -> Result<R, MigrateError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<R, MigrateError>>,
{
    migrate::with_migrate_lock_held_v2(registry, &LockScope::Fleet, body).await
}

/// The ids applied on `pool`'s ledger, as `id` and `app:id`: what a
/// `requires` names (8.4).
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn applied_ids(pool: &Pool, opts: &Options) -> Result<BTreeSet<String>, RunError> {
    Ok(ids_of(&Ledger::of(opts).applied(pool).await?))
}

#[cfg(feature = "tenancy")]
fn ids_of(rows: &[Brief]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for r in rows.iter().filter(|r| r.state == RowState::Applied) {
        out.insert(format!("{}:{}", r.app, r.id));
        out.insert(r.id.clone());
    }
    out
}

/// The ids a registry run with `opts` leaves applied when it ends well:
/// those applied now and every file of its chains. Tenants are planned
/// against it before the registry chain writes anything (8.3).
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn registry_after(
    pool: &Pool,
    project: &Project,
    opts: &Options,
) -> Result<BTreeSet<String>, RunError> {
    let mut ids = applied_ids(pool, opts).await?;
    for &c in opts.chains() {
        for i in super::load::chain(project, c, None) {
            let f = &project.files[i].file;
            ids.insert(format!("{}:{}", f.app, f.id));
            ids.insert(f.id.clone());
        }
    }
    Ok(ids)
}

/// The newest ledger row `down <steps>` keeps on `pool` (`app:id`); `None`
/// when it rolls back every row. A row half rolled back counts as a step,
/// as [`downgrade`] counts it.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn head_after_down(
    pool: &Pool,
    opts: &Options,
    steps: usize,
) -> Result<Option<String>, RunError> {
    let rows = Ledger::of(opts).rows(pool).await?;
    Ok(History::read(rows.iter().collect())?.head_after(steps))
}

/// The steps [`downgrade`] takes on `pool` to leave `head` the newest row
/// (`None`: no row); `0` once it is, or once `head` is gone.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn steps_to_head(
    pool: &Pool,
    opts: &Options,
    head: Option<&str>,
) -> Result<usize, RunError> {
    let rows = Ledger::of(opts).rows(pool).await?;
    Ok(History::read(rows.iter().collect())?.steps_to(head))
}

/// A file's `requires` (8.4): `registry:<id>` from a tenant run needs that
/// registry migration applied; `tenants:<id>` from a registry run needs
/// every tenant past it.
fn requires_met(f: &Loaded, opts: &Options) -> Result<(), RunError> {
    for req in &f.file.requires {
        let (side, id) = req.split_once(':').unwrap_or(("", req));
        let set = match side {
            "registry" => &opts.registry_applied,
            "tenants" => &opts.tenants_applied,
            _ => {
                return Err(refused(
                    Code::File,
                    &f.at,
                    format!(
                        "`requires: {req}` is not `registry:<app>:<id>` or `tenants:<app>:<id>` \
                         (or a bare `<id>`)"
                    ),
                ))
            }
        };
        if side == "tenants" && !opts.tenants_unknown.is_empty() {
            return Err(refused(
                Code::State,
                &f.at,
                format!(
                    "`requires: {req}` cannot be checked while these tenants are not read: {}",
                    opts.tenants_unknown.join(", ")
                ),
            ));
        }
        if !set.as_ref().is_some_and(|s| s.contains(id)) {
            return Err(refused(
                Code::State,
                &f.at,
                format!("apply {side} `{id}` first (`manage dbmigrate apply`)"),
            ));
        }
    }
    Ok(())
}

/// What refuses a run with `opts` on a target where nothing is applied,
/// read from the files alone: a data step this binary lacks, or an unmet
/// `requires`. The fleet plans a tenant whose schema is not made yet so.
///
/// # Errors
/// That refusal.
#[cfg(feature = "tenancy")]
pub(crate) fn fresh_refusal(project: &Project, opts: &Options, b: Backend) -> Result<(), RunError> {
    let files: Vec<&Loaded> = opts
        .chains()
        .iter()
        .flat_map(|&c| load::chain(project, c, None))
        .map(|i| &project.files[i])
        .collect();
    for f in &files {
        render::refuse_placed(&f.file, &f.at, b)?;
    }
    let misses: Vec<String> = files
        .iter()
        .flat_map(|f| data::misses(&f.file, b, false))
        .collect();
    data::refuse_misses(&misses, "plan")?;
    files.into_iter().try_for_each(|f| requires_met(f, opts))
}

/// A target's ledgers read once: its applied ids, and whether every file of
/// its chains (system and project) is applied as on disk, so a run would
/// do nothing.
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone, Default)]
pub(crate) struct Survey {
    pub(crate) applied: BTreeSet<String>,
    pub(crate) current: bool,
}

/// [`Survey`] of `pool` for a run with `opts` over `project`.
///
/// # Errors
/// Driver failures, or a broken system build.
#[cfg(feature = "tenancy")]
pub(crate) async fn survey(
    pool: &Pool,
    project: &Project,
    opts: &Options,
) -> Result<Survey, RunError> {
    let rows = Ledger::of(opts).applied(pool).await?;
    let mut current = up_to_date(project, opts.chains(), &rows);
    if current {
        let sys = load::system_project()?;
        current = up_to_date(&sys, opts.chains(), &Ledger::system().applied(pool).await?);
    }
    Ok(Survey {
        applied: ids_of(&rows),
        current,
    })
}

/// Every row applied and known, and every file of `chains` applied with its
/// checksum.
#[cfg(feature = "tenancy")]
fn up_to_date(project: &Project, chains: &[Target], rows: &[Brief]) -> bool {
    let files = chain_files(project, chains, None);
    rows.iter()
        .filter(|r| !left_alone(project, &r.app))
        .all(|r| {
            r.state == RowState::Applied
                && (files.contains_key(&(r.app.as_str(), r.id.as_str()))
                    || project
                        .replaced
                        .contains_key(&(r.app.clone(), r.id.clone())))
        })
        && holds_files(&files, rows)
}

/// Rows of a library app or a framework app this build has no file of (its
/// folder deleted, a feature off) are left alone and never block a run. A
/// project app's rows always count: deleting its files is refused.
fn left_alone(project: &Project, app: &str) -> bool {
    let has_files = project.files.iter().any(|f| f.file.app == app)
        || project.kept.keys().any(|(a, _)| a == app)
        || project.replaced.keys().any(|(a, _)| a == app);
    !has_files && (system::is_system_app(app) || library::is_registered(app))
}

/// A ledger row's or file's name in messages: `<app>:<id>`.
fn app_id(app: &str, id: &str) -> String {
    format!("{app}:{id}")
}

/// Each file of `chains` on configured database `db` (`None`: this
/// database's own), by `(app, id)`, to its checksum.
fn chain_files<'p>(
    project: &'p Project,
    chains: &[Target],
    db: Option<&'p str>,
) -> HashMap<(&'p str, &'p str), &'p str> {
    chains
        .iter()
        .flat_map(|&c| load::chain(project, c, db))
        .map(|i| {
            let f = &project.files[i];
            (
                (f.file.app.as_str(), f.file.id.as_str()),
                f.checksum.as_str(),
            )
        })
        .collect()
}

/// Every one of `files` applied with its checksum; rows past them (a
/// newer release's) do not count.
fn holds_files(files: &HashMap<(&str, &str), &str>, rows: &[Brief]) -> bool {
    let have: HashMap<(&str, &str), &str> = rows
        .iter()
        .filter(|r| r.state == RowState::Applied)
        .map(|r| ((r.app.as_str(), r.id.as_str()), r.checksum.as_str()))
        .collect();
    files.iter().all(|(k, sum)| have.get(k) == Some(sum))
}

/// What has not reached this binary's head: `here` when `pool` misses a
/// file of `opts`' chains or of the shipped system chain, then each
/// configured database a run on `pool` migrates too that misses one of its
/// `database` files. Boot wait mode opens once it is empty.
///
/// # Errors
/// Driver failures, a broken system build, or a `database` file naming a
/// database nobody configured.
#[cfg_attr(not(feature = "manage"), allow(dead_code))]
pub(crate) async fn behind_head(
    pool: &Pool,
    project: &Project,
    opts: &Options,
    here: &str,
) -> Result<Vec<String>, RunError> {
    let mut behind = Vec::new();
    let rows = Ledger::of(opts).applied(pool).await?;
    let own = opts.database.is_none();
    let mut reached = holds_files(
        &chain_files(project, opts.chains(), opts.database.as_deref()),
        &rows,
    );
    if reached && own {
        let sys = load::system_project()?;
        let sys_rows = Ledger::system().applied(pool).await?;
        reached = holds_files(&chain_files(&sys, opts.chains(), None), &sys_rows);
    }
    if !reached {
        behind.push(here.to_owned());
    }
    // A pod on the default database alone would serve ahead of its aliases.
    if own && opts.run_as.runs_databases() {
        for db in super::load::databases(project)? {
            let other = databases::get(db).ok_or_else(|| {
                refused(
                    Code::State,
                    db,
                    format!(
                        "database `{db}` is not configured: register it with \
                         `rustango::orm::databases::register(\"{db}\", pool)`"
                    ),
                )
            })?;
            let rows = Ledger::of(opts).applied(&other).await?;
            if !holds_files(&chain_files(project, &[Target::Database], Some(db)), &rows) {
                behind.push(format!("database `{db}`"));
            }
        }
    }
    Ok(behind)
}

/// The fleet's plan: every file of the project and its checksum, hashed,
/// so a fleet run record names the release that started it (8.3).
#[cfg(feature = "tenancy")]
pub(crate) fn plan_hash(project: &Project) -> String {
    use sha2::Digest as _;
    let mut parts: Vec<String> = project
        .files
        .iter()
        .map(|f| format!("{}:{}:{}", f.file.app, f.file.id, f.checksum))
        .collect();
    parts.sort();
    checksum::hex(&sha2::Sha256::digest(parts.join("\n").as_bytes()))
}

/// A fast fresh install's event reason: its tip `app:id`, a space, and a
/// hash of the files it covers in order with their checksums.
fn fast_cover(project: &Project, order: &[usize]) -> String {
    use sha2::Digest as _;
    let parts: Vec<String> = order
        .iter()
        .map(|&i| {
            let f = &project.files[i];
            format!("{}:{}:{}", f.file.app, f.file.id, f.checksum)
        })
        .collect();
    let tip = order.last().map_or_else(String::new, |&i| {
        let f = &project.files[i].file;
        format!("{}:{}", f.app, f.id)
    });
    let hash = checksum::hex(&sha2::Sha256::digest(parts.join("\n").as_bytes()));
    format!("{tip} {hash}")
}

/// The extensions `targets`' chains create on PG, each with the `schema`
/// its op names (8.2).
#[cfg(all(feature = "tenancy", feature = "postgres"))]
pub(crate) fn declared_extensions(
    project: &Project,
    targets: &[Target],
) -> BTreeMap<String, Option<String>> {
    project
        .files
        .iter()
        .filter(|f| targets.contains(&f.file.target))
        .flat_map(|f| f.file.extension_ops())
        .filter_map(|env| match env.op {
            Op::CreateExtension {
                name,
                schema,
                skipped_on,
            } if !skipped_on.contains(&Backend::Postgres) => Some((name, schema)),
            _ => None,
        })
        .collect()
}

/// Whether `target`'s chain has a contract file not in `done` (8.3).
#[cfg(feature = "tenancy")]
pub(crate) fn contract_pending(project: &Project, target: Target, done: &BTreeSet<String>) -> bool {
    project
        .order
        .get(&target)
        .into_iter()
        .flatten()
        .map(|&i| &project.files[i].file)
        .any(|f| f.phase == Phase::Contract && !done.contains(&format!("{}:{}", f.app, f.id)))
}

/// What a run migrates (8.1). Registry and tenant runs exist under tenancy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
pub(crate) enum RunAs {
    /// A project without tenancy: one database, every framework table.
    #[default]
    Single,
    /// The registry chain, once, on the registry database.
    Registry,
    /// One tenant's chain, on its schema or, `own_database`, its database.
    Tenant { own_database: bool },
}

impl RunAs {
    /// The chains it runs, in order: `every_database` first on a database
    /// of its own (design item 20); a schema-mode tenant shares the registry's.
    pub(crate) fn chains(self) -> &'static [Target] {
        match self {
            Self::Single | Self::Tenant { own_database: true } => {
                &[Target::EveryDatabase, Target::Tenant]
            }
            Self::Registry => &[Target::EveryDatabase, Target::Registry],
            Self::Tenant {
                own_database: false,
            } => &[Target::Tenant],
        }
    }

    /// Whether it also runs the `database` chains: once, never per tenant.
    fn runs_databases(self) -> bool {
        matches!(self, Self::Single | Self::Registry)
    }

    /// The model scopes of its framework system chain and bootstrap tables.
    fn scopes(self) -> &'static [ModelScope] {
        match self {
            Self::Single => &[ModelScope::Registry, ModelScope::Tenant],
            Self::Registry => &[ModelScope::Registry],
            Self::Tenant { .. } => &[ModelScope::Tenant],
        }
    }
}

/// The lock around `body`, then the framework's bootstrap tables. Without
/// `write` (a dry run) only `body` runs.
async fn locked<F, Fut, R>(
    pool: &Pool,
    write: bool,
    scope: &LockScope,
    run_as: RunAs,
    body: F,
) -> Result<R, RunError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<R, RunError>>,
{
    let scopes = run_as.scopes();
    migrate::with_migrate_lock_held_v2(pool, scope, || async move {
        let result = body().await;
        if write && result.is_ok() {
            if scopes.contains(&ModelScope::Registry) {
                ensure::ensure_bootstrap_tables(pool).await?;
            }
            if scopes.contains(&ModelScope::Tenant) {
                ensure::ensure_tenant_bootstrap_tables(pool).await?;
            }
        }
        Ok(result)
    })
    .await?
}

/// The system pass of a run: the shipped system apps for this target, on
/// the system ledger, before the project. Returns them as `app:id`.
async fn run_system(
    pool: &Pool,
    placement: &Placement,
    run_id: &str,
    opts: &Options,
) -> Result<Vec<String>, RunError> {
    let project = load::system_project()?;
    if project.files.is_empty() {
        return Ok(Vec::new());
    }
    let ledger = Ledger::system();
    // Only the project's own run knobs stay; failpoints and targets are its.
    let sys = Options {
        // A shutdown stops the project pass; the system pass is short.
        stop: None,
        up_to: None,
        stop_before_contract: false,
        plan: None,
        fast_fresh: false,
        #[cfg(test)]
        crash: None,
        ..opts.clone()
    };
    if !sys.dry_run {
        ledger.ensure(pool).await?;
        #[cfg(feature = "tenancy")]
        if let Some(role) = &sys.revoke_from {
            ledger.revoke(pool, role).await?;
        }
    }
    let done = |rows: Vec<Row>| -> BTreeSet<String> {
        rows.into_iter()
            .filter(|r| r.state == RowState::Applied)
            .map(|r| format!("{}:{}", r.app, r.id))
            .collect()
    };
    let before = done(ledger.rows(pool).await?);
    for &chain in sys.chains() {
        let mut runner = Runner {
            pool,
            placement,
            ledger: &ledger,
            run_id,
            b: backend_of(pool),
            opts: &sys,
            chain,
            units_run: 0,
            batches_run: 0,
            warnings: Vec::new(),
            started: Instant::now(),
            planned: Vec::new(),
            sweep: None,
            adopted_later: Vec::new(),
            op_tables: Vec::new(),
        };
        migrate::boxed(|| runner.apply_project(&project)).await?;
    }
    Ok(done(ledger.rows(pool).await?)
        .into_iter()
        .filter(|k| !before.contains(k))
        .collect())
}

/// Apply every pending migration of the engine v2 project around `dir`,
/// resuming a crashed one from its frozen plan.
///
/// # Errors
/// A load error, a refusal (edited applied file, drift, behind the v1
/// head, unowned tables), a failed unit, or a lost lock.
pub(crate) async fn migrate(pool: &Pool, dir: &Path, opts: &Options) -> Result<Report, RunError> {
    let project = load_project(dir)?;
    let placement = Placement::for_run(pool).await?;
    Box::pin(migrate_project(pool, &placement, &project, opts)).await
}

/// [`migrate`] over a project loaded once, as a fleet run does, with the
/// `placement` its siblings were prepared for.
///
/// # Errors
/// As [`migrate`].
#[cfg(feature = "tenancy")]
pub(crate) async fn migrate_loaded(
    pool: &Pool,
    placement: &Placement,
    project: &Project,
    opts: &Options,
) -> Result<Report, RunError> {
    // Boxed: a fleet nests it deep, past a debug test thread's 2 MiB stack.
    migrate::boxed(|| migrate_project(pool, placement, project, opts)).await
}

/// [`migrate`] for `embed_migrations!` folders, one per app.
///
/// # Errors
/// As [`migrate`], and an engine v1 entry.
pub(crate) async fn migrate_embedded(
    pool: &Pool,
    folders: &[&[(&str, &str)]],
    opts: &Options,
) -> Result<Report, RunError> {
    let project = load::load_embedded(folders)?;
    let placement = Placement::for_run(pool).await?;
    migrate::boxed(|| migrate_project(pool, &placement, &project, opts)).await
}

async fn migrate_project(
    pool: &Pool,
    placement: &Placement,
    project: &Project,
    opts: &Options,
) -> Result<Report, RunError> {
    step::refuse_duplicates().map_err(|e| refused(Code::Unresolved, "data steps", e))?;
    refuse_unknown_target(project, opts)?;
    // Registry files belong to a tenancy run, never a single database's.
    if opts.run_as == RunAs::Single {
        if let Some(f) = project
            .files
            .iter()
            .find(|f| f.file.target == Target::Registry)
        {
            return Err(refused(
                Code::State,
                &f.at,
                "a registry migration runs under tenancy: `manage dbmigrate apply` from the \
                 tenancy CLI migrates the registry, then every tenant",
            ));
        }
    }
    let ledger = Ledger::of(opts);
    let b = backend_of(pool);
    // Every data step the plan needs resolves before the lock and the
    // system chain, so a miss runs zero statements (5.2). A crashed row
    // resumes, so its steps count too.
    let rows = ledger.rows(pool).await?;
    let done: HashSet<(String, String)> = rows
        .iter()
        .filter(|r| r.state == RowState::Applied)
        .map(|r| (r.app.clone(), r.id.clone()))
        .collect();
    let pending = || {
        project
            .files
            .iter()
            .filter(|f| !done.contains(&(f.file.app.clone(), f.file.id.clone())))
    };
    for f in pending() {
        render::refuse_placed(&f.file, &f.at, b)?;
    }
    let misses: Vec<String> = pending()
        .flat_map(|f| data::misses(&f.file, b, false))
        .collect();
    data::refuse_misses(&misses, "plan")?;
    refuse_binlog_routines(pool, pending()).await?;
    let (mut warnings, old_hashes) =
        migrate::boxed(|| step_changes(pool, &ledger, project, &rows, opts)).await?;
    warnings.extend(library::stale_warnings(&project.libraries));
    // Before the system chain and the ledger: a refused switch leaves the
    // database as engine v1 can still migrate it.
    migrate::boxed(|| refuse_behind(pool, placement, project, &done, &rows, opts)).await?;
    let leaked_before = step::leaked_bytes();
    let sweep = sweep_targets(project)?;
    let run_id = new_run_id();
    let lock = LockWait::new(opts.stop.as_deref());
    // A dry run writes nothing: no system chain, no ledger table.
    // A configured database's run holds none of the framework's tables.
    let own = opts.database.is_none();
    // Boxed, as the steps inside are: the fleet nests this per tenant.
    let run = migrate::boxed(|| {
        locked(
            pool,
            !opts.dry_run && own,
            &opts.lock_scope,
            opts.run_as,
            || async {
                // A shutdown that came while it waited: run nothing (6.11).
                if lock.took_lock() {
                    return Ok((
                        Vec::new(),
                        Vec::new(),
                        Some(STOPPED_WAITING.to_owned()),
                        Vec::new(),
                        Vec::new(),
                    ));
                }
                // Boxed: the run future is large in debug builds.
                let work = Box::pin(async {
                    // The framework's system apps first, on their own ledger (design
                    // item 23): the project's ledger never holds them.
                    let system = if own {
                        migrate::boxed(|| run_system(pool, placement, &run_id, opts)).await?
                    } else {
                        Vec::new()
                    };
                    if !opts.dry_run {
                        ledger.ensure(pool).await?;
                        #[cfg(feature = "tenancy")]
                        if let Some(role) = &opts.revoke_from {
                            ledger.revoke(pool, role).await?;
                        }
                        renew_step_hashes(pool, &ledger, &old_hashes, &run_id).await?;
                    }
                    let (mut applied, mut planned, mut warnings) =
                        (Vec::new(), Vec::new(), Vec::new());
                    let mut sweep = Some(sweep);
                    for &chain in opts.chains() {
                        let mut runner = Runner {
                            pool,
                            placement,
                            ledger: &ledger,
                            run_id: &run_id,
                            b: backend_of(pool),
                            opts,
                            chain,
                            units_run: 0,
                            batches_run: 0,
                            warnings: Vec::new(),
                            started: Instant::now(),
                            planned: Vec::new(),
                            sweep: sweep.take(),
                            adopted_later: Vec::new(),
                            op_tables: Vec::new(),
                        };
                        let result = migrate::boxed(|| runner.apply_project(project)).await;
                        planned.append(&mut runner.planned);
                        warnings.append(&mut runner.warnings);
                        sweep = runner.sweep.take();
                        match result {
                            Ok(ids) => applied.extend(ids),
                            Err(RunError::Stopped(why)) => {
                                return Ok((applied, planned, Some(why), warnings, system))
                            }
                            Err(e) => return Err(e),
                        }
                        // `apply <id>` stops at its file, in whichever chain it is.
                        let up_to_here = opts.up_to.as_deref().is_some_and(|t| {
                            load::chain(project, chain, opts.database.as_deref()).any(|i| {
                                let f = &project.files[i].file;
                                names(t, &f.app, &f.id)
                            })
                        });
                        if up_to_here {
                            break;
                        }
                    }
                    // MySQL: the tenant login can use the tables this run made.
                    #[cfg(feature = "tenancy")]
                    if let (false, Some(role), DialectKind::Mysql) =
                        (opts.dry_run, &opts.revoke_from, pool.dialect().kind())
                    {
                        let mut conn = pool.acquire().await?;
                        Ledger::grant_rows(&mut conn, role, &[&ledger, &Ledger::system()]).await?;
                    }
                    Ok((applied, planned, None, warnings, system))
                });
                if opts.dry_run {
                    return work.await;
                }
                // From the lock on, every running row's heartbeat stays fresh
                // (a dead run's too), so boot waiters wait on a live holder.
                tokio::select! {
                    r = work => r,
                    never = heartbeats(pool, &ledger, opts.heartbeat_every.unwrap_or(HEARTBEAT_EVERY)) => match never {},
                }
            },
        )
    });
    // A boot waiter waits on the holder's heartbeat, never a flat lock timeout (6.11).
    let wait = async {
        match opts.stale_after {
            None => run.await,
            Some(stale) => tokio::select! {
                r = migrate::with_lock_timeout(Duration::MAX, run) => r,
                e = stale_holder(pool, &ledger, stale, lock.held()) => Err(e),
            },
        }
    };
    let (applied, planned, stopped, long_moves, system) = match lock.unless_stopped(wait).await {
        Some(r) => r?,
        None => (
            Vec::new(),
            Vec::new(),
            Some(STOPPED_WAITING.to_owned()),
            Vec::new(),
            Vec::new(),
        ),
    };
    warnings.extend(long_moves);
    let mut applied = applied;
    let mut planned = planned;
    if opts.dry_run && !planned.is_empty() {
        planned.splice(0..0, plan_places(project, placement, opts)?);
    }
    let reached = opts.up_to.as_deref().is_some_and(|t| {
        opts.chains().iter().any(|&c| {
            load::chain(project, c, None).any(|i| {
                let f = &project.files[i].file;
                names(t, &f.app, &f.id)
            })
        })
    });
    // Each configured database's chain, once, after this database's run.
    if own && opts.run_as.runs_databases() && stopped.is_none() && !reached {
        for db in super::load::databases(project)? {
            // `apply <id>` leaves a database holding neither it nor an ancestor alone.
            let order: Vec<usize> = load::chain(project, Target::Database, Some(db)).collect();
            if up_to_files(project, &order, Target::Database, opts.up_to.as_deref())
                .is_some_and(|w| w.is_empty())
            {
                continue;
            }
            let Some(other) = databases::get(db) else {
                return Err(refused(
                    Code::State,
                    db,
                    format!(
                        "database `{db}` is not configured: register it with \
                         `rustango::orm::databases::register(\"{db}\", pool)` before migrating"
                    ),
                ));
            };
            let one = Options {
                database: Some(db.to_owned()),
                lock_scope: LockScope::Session,
                revoke_from: None,
                plan: None,
                accept_step_unused: opts.accept_step_unused
                    || opts
                        .accept_step_change
                        .as_ref()
                        .is_some_and(|(want, _)| step_elsewhere(project, want, Some(db))),
                ..opts.clone()
            };
            let placement = Placement::for_run(&other).await?;
            let rep = Box::pin(migrate_project(&other, &placement, project, &one)).await?;
            applied.extend(rep.applied);
            planned.extend(rep.planned);
            warnings.extend(rep.warnings);
            if rep.stopped.is_some() {
                return Ok(Report {
                    planned,
                    system,
                    applied,
                    rolled_back: Vec::new(),
                    warnings,
                    stopped: rep.stopped,
                });
            }
        }
    }
    let leaked = step::leaked_bytes() - leaked_before;
    if leaked > 0 {
        tracing::info!(
            target: "rustango::migrate",
            leaked_bytes = leaked,
            total_bytes = step::leaked_bytes(),
            "historical tables interned this run"
        );
    }
    Ok(Report {
        planned,
        system,
        applied,
        rolled_back: Vec::new(),
        warnings,
        stopped,
    })
}

/// The ids `app`'s applied rows stand for: their own, and the files a
/// recorded squash checkpoint replaced.
fn ran_ids<'r>(
    rows: impl Iterator<Item = &'r Row>,
    app: &str,
) -> Result<HashSet<String>, RunError> {
    let mut done = HashSet::new();
    for r in rows.filter(|r| r.app == app && r.state == RowState::Applied) {
        done.insert(r.id.clone());
        done.extend(history::body(r)?.replaces);
    }
    Ok(done)
}

/// For a squash checkpoint `f` not recorded here over files this database
/// ran only part of: the kept files that bring it to the checkpoint, in
/// order (an applied older checkpoint first). `None` when it ran none or
/// all of them, or a missing one is not on disk (refused at the checkpoint).
fn kept_rest<'p>(
    project: &'p Project,
    f: &Loaded,
    rows: &HashMap<(String, String), Row>,
) -> Result<Option<Vec<&'p Loaded>>, RunError> {
    let app = &f.file.app;
    if f.file.replaces.is_empty() || rows.contains_key(&(app.clone(), f.file.id.clone())) {
        return Ok(None);
    }
    let done = ran_ids(rows.values(), app)?;
    let touched = |id: &String| done.contains(id) || rows.contains_key(&(app.clone(), id.clone()));
    if !f.file.replaces.iter().any(touched) || f.file.replaces.iter().all(|r| done.contains(r)) {
        return Ok(None);
    }
    let kept = |id: &str| project.kept.get(&(app.clone(), id.to_owned()));
    // The widest older checkpoint applied here stands for its own files.
    let older = project
        .kept
        .values()
        .filter(|l| &l.file.app == app && !l.file.replaces.is_empty())
        .filter(|l| {
            rows.get(&(app.clone(), l.file.id.clone()))
                .is_some_and(|r| r.state == RowState::Applied)
        })
        .max_by_key(|l| l.file.replaces.len());
    let mut out: Vec<&Loaded> = older.into_iter().collect();
    for id in &f.file.replaces {
        if older.is_some_and(|o| o.file.replaces.contains(id)) {
            continue;
        }
        match kept(id) {
            Some(l) => out.push(l),
            None => return Ok(None),
        }
    }
    Ok(Some(out))
}

/// `apply <id>`: its file and that file's ancestors (parents and
/// `depends_on`) among `order`, the files of `chain` on one database.
/// `None` with no target, or one in another chain that runs before or
/// after this one; a `database` file shares nothing with the other chains.
fn up_to_files(
    project: &Project,
    order: &[usize],
    chain: Target,
    target: Option<&str>,
) -> Option<BTreeSet<usize>> {
    let t = target?;
    let key = |i: usize| {
        (
            project.files[i].file.app.as_str(),
            project.files[i].file.id.as_str(),
        )
    };
    let at = (0..project.files.len()).find(|&i| {
        let (a, id) = key(i);
        names(t, a, id)
    })?;
    let of = project.files[at].file.target;
    if of != chain {
        let linked = of != Target::Database && chain != Target::Database;
        return if linked { None } else { Some(BTreeSet::new()) };
    }
    // Across every database of the chain: an ancestor may run on another.
    let whole = project.order.get(&of).map_or(&[][..], Vec::as_slice);
    let by_key: HashMap<(&str, &str), usize> = whole.iter().map(|&i| (key(i), i)).collect();
    let mut out = BTreeSet::new();
    let mut todo = vec![at];
    while let Some(i) = todo.pop() {
        if !out.insert(i) {
            continue;
        }
        let f = &project.files[i].file;
        let refs = f
            .parents
            .iter()
            .map(|p| (f.app.as_str(), p.as_str()))
            .chain(f.depends_on.iter().map(|(a, d)| (a.as_str(), d.as_str())));
        for (a, id) in refs {
            // A replaced parent stands for its squash checkpoint.
            let id = project
                .replaced
                .get(&(a.to_owned(), id.to_owned()))
                .map_or(id, String::as_str);
            if let Some(&j) = by_key.get(&(a, id)) {
                todo.push(j);
            }
        }
    }
    let here: HashSet<usize> = order.iter().copied().collect();
    out.retain(|i| here.contains(i));
    Some(out)
}

/// The file `target` names in `project`; a bare id several apps have is
/// refused, whichever of them a database ran.
pub(crate) fn named_in(project: &Project, target: &str) -> Result<Option<usize>, LoadError> {
    named_at(
        target,
        project
            .files
            .iter()
            .map(|f| (f.file.app.as_str(), f.file.id.as_str())),
    )
}

/// `apply <id>` names a file of this project: a typo never runs everything.
fn refuse_unknown_target(project: &Project, opts: &Options) -> Result<(), RunError> {
    let Some(t) = opts.up_to.as_deref() else {
        return Ok(());
    };
    if named_in(project, t)?.is_some() {
        return Ok(());
    }
    let why = match project.replaced.iter().find(|((a, i), _)| names(t, a, i)) {
        Some(((app, _), by)) => format!("`{t}` is replaced by the squash checkpoint `{app}:{by}`"),
        None => format!("no migration `{t}` in this project"),
    };
    Err(refused(Code::Graph, t, format!("{why}; nothing ran")))
}

/// The v1 ledger an adopt checkpoint reads (9.2): the run's custom one, else
/// the default; empty when absent.
async fn legacy_applied(pool: &Pool, opts: &Options) -> Result<HashSet<String>, RunError> {
    let v1 = opts.ledger.as_deref().unwrap_or(migrate::LEDGER_TABLE);
    if migrate::try_table_exists_here(pool, v1).await? {
        Ok(migrate::applied_set_with_ledger(pool, v1).await?)
    } else {
        Ok(Default::default())
    }
}

/// How to settle an `adopt_table` that differs: a framework table reaches
/// the engine v1 head; a project's own table, or its model, is fixed.
fn adopt_fix(app: &str) -> &'static str {
    if system::is_system_app(app) {
        "Bring the framework tables to the engine v1 head first: run `manage migrate` from \
         the commit before `dbmigrate adopt` (it also repairs old FK `on_delete` actions), \
         then `manage dbmigrate apply` again"
    } else {
        "Change the table to match (or the op and the model to match the table), then run \
         `manage dbmigrate apply` again"
    }
}

/// A database whose v1 ledger stops short of an adopt checkpoint's base.
fn behind(at: &str, legacy: &str) -> RunError {
    refused(
        Code::Behind,
        at,
        format!(
            "this database is behind the engine v1 head: run `manage migrate` from the commit \
             before `dbmigrate adopt` to reach `{legacy}`, then `manage dbmigrate apply`"
        ),
    )
}

/// MySQL: a pending trigger or function on a server that keeps a binary log
/// and does not trust function creators, run by a login without `SUPER`,
/// fails at its statement with error 1419; refuse it before any statement.
/// A setting or grant the server will not show does not block: the run tells.
async fn refuse_binlog_routines<'a>(
    pool: &Pool,
    pending: impl Iterator<Item = &'a Loaded>,
) -> Result<(), RunError> {
    let found: Vec<String> = pending
        .flat_map(|f| {
            render::mysql_trigger_or_function_ops(&f.file)
                .into_iter()
                .map(move |(op, kind)| format!("{} (`{op}`, a {kind})", f.at))
        })
        .collect();
    if found.is_empty() || !binlog_refuses_routines(pool).await {
        return Ok(());
    }
    Err(refused(
        Code::BinlogRoutine,
        "plan",
        format!("{BINLOG_REFUSES} Pending: {}", found.join(", ")),
    ))
}

/// What to do when [`binlog_refuses_routines`].
pub(crate) const BINLOG_REFUSES: &str =
    "MySQL refuses CREATE TRIGGER and CREATE FUNCTION from a login without SUPER while the \
     binary log is on and log_bin_trust_function_creators is off (error 1419); nothing ran. Run \
     `SET PERSIST log_bin_trust_function_creators = ON` (on RDS or Azure, set it in the managed \
     parameter group), or run as a login with SUPER.";

/// Whether `pool`'s login makes no trigger or function because of the server's
/// binary log. `false` when the server does not tell.
pub(crate) async fn binlog_refuses_routines(pool: &Pool) -> bool {
    let d = pool.dialect();
    let Some(sql) = d.binlog_routine_trust_sql() else {
        return false;
    };
    let vars: Option<Vec<(i64, i64)>> = raw_query_pool(sql, Vec::new(), pool).await.ok();
    let Some((1, 0)) = vars.and_then(|v| v.into_iter().next()) else {
        return false;
    };
    let grants = match d.login_grants_sql() {
        Some(sql) => raw_query_pool::<(String,)>(sql, Vec::new(), pool)
            .await
            .ok(),
        None => None,
    };
    let lines = grants.map(|g| g.into_iter().map(|(l,)| l).collect::<Vec<_>>());
    lines.is_some_and(|l| !crate::sql::server::mysql_holds_super(&l))
}

/// Each pending adopt checkpoint whose v1 base this database has not
/// reached, and each fresh checkpoint over existing tables, refused before
/// anything is written.
async fn refuse_behind(
    pool: &Pool,
    placement: &Placement,
    project: &Project,
    done: &HashSet<(String, String)>,
    rows: &[Row],
    opts: &Options,
) -> Result<(), RunError> {
    let pending: Vec<&Loaded> = opts
        .chains()
        .iter()
        .flat_map(|&c| load::chain(project, c, opts.database.as_deref()))
        .map(|i| &project.files[i])
        .filter(|f| f.file.kind == Kind::Checkpoint)
        .filter(|f| !done.contains(&(f.file.app.clone(), f.file.id.clone())))
        .collect();
    let (adopts, squashes): (Vec<&Loaded>, Vec<&Loaded>) =
        pending.into_iter().partition(|f| f.file.base.is_some());
    let unrecorded = |f: &Loaded| {
        !rows
            .iter()
            .any(|r| r.app == f.file.app && r.id == f.file.id)
    };
    for f in squashes.into_iter().filter(|f| unrecorded(f)) {
        // A database that ran none of what it replaces installs it fresh.
        let ran = ran_ids(rows.iter(), &f.file.app)?;
        if !f.file.replaces.iter().any(|id| ran.contains(id)) {
            let checkpoint = State::from_doc(f.file.state.clone().unwrap_or_default());
            refuse_unowned(pool, Place::Run(placement), f, &checkpoint).await?;
        }
    }
    if adopts.is_empty() {
        return Ok(());
    }
    let legacy = legacy_applied(pool, opts).await?;
    for f in adopts {
        let base = f.file.base.as_ref().expect("filtered");
        if !legacy.is_empty() && !legacy.contains(&base.legacy) {
            return Err(behind(&f.at, &base.legacy));
        }
        // A checkpoint with no row yet: its drift and ownership checks too.
        if unrecorded(f) {
            adopt_case(pool, Place::Run(placement), f, &legacy, opts).await?;
        }
    }
    Ok(())
}

/// How an adopt checkpoint applies here (9.2).
enum AdoptCase {
    /// The database is at the checkpoint's v1 head: verified, its
    /// differences accepted with `--accept-drift` (empty otherwise).
    Switch(Vec<Mismatch>),
    /// No v1 ledger and none of its tables: installed from its state.
    Fresh,
}

/// Decide `f`'s case on `pool` with the v1 ledger's `legacy` ids, or refuse:
/// drift without `--accept-drift`, a database behind the v1 head, tables no
/// ledger owns. Reads only, so the refusal comes before any write.
async fn adopt_case(
    pool: &Pool,
    place: Place<'_>,
    f: &Loaded,
    legacy: &HashSet<String>,
    opts: &Options,
) -> Result<AdoptCase, RunError> {
    let base = f.file.base.as_ref().expect("an adopt checkpoint");
    refuse_unfinished_v1(pool, f, opts).await?;
    let checkpoint = State::from_doc(f.file.state.clone().unwrap_or_default());
    if legacy.contains(&base.legacy) {
        let diff = drift(pool, &checkpoint, place).await?;
        if !diff.is_empty() && opts.accept_drift.is_none() {
            let list: Vec<String> = diff.iter().map(ToString::to_string).collect();
            return Err(refused(
                Code::Drift,
                &f.at,
                format!(
                    "the database differs from the checkpoint: {}; fix it, or pass \
                     --accept-drift <reason>",
                    list.join("; ")
                ),
            ));
        }
        return Ok(AdoptCase::Switch(diff));
    }
    if !legacy.is_empty() {
        return Err(behind(&f.at, &base.legacy));
    }
    refuse_unowned(pool, place, f, &checkpoint).await?;
    Ok(AdoptCase::Fresh)
}

/// An engine v1 migration or rollback that stopped part way leaves the
/// database between two v1 states: no checkpoint matches it. Reads only.
async fn refuse_unfinished_v1(pool: &Pool, f: &Loaded, opts: &Options) -> Result<(), RunError> {
    let project = opts.ledger.as_deref().unwrap_or(migrate::LEDGER_TABLE);
    for ledger in [project, migrate::SYSTEM_LEDGER_TABLE] {
        let stopped = Unfinished::find(pool, ledger, None).await?;
        if let Some((name, applied, total)) = stopped.first() {
            return Err(refused(
                Code::Behind,
                &f.at,
                format!(
                    "engine v1 migration `{name}` stopped after {applied} of {total} operations \
                     (`{}`): settle it on engine v1 first (finish it by hand, then `manage \
                     migrate --fake {name}` from the commit before `dbmigrate adopt`), then \
                     `manage dbmigrate apply`",
                    Unfinished::table(ledger)
                ),
            ));
        }
    }
    Ok(())
}

/// A checkpoint `f` installs `checkpoint` fresh: refused when one of its
/// tables exists already. Reads only.
async fn refuse_unowned(
    pool: &Pool,
    place: Place<'_>,
    f: &Loaded,
    checkpoint: &State,
) -> Result<(), RunError> {
    let hint = if f.file.base.is_some() {
        ""
    } else {
        "; a database not yet on engine v2 switches with a release from before the squash"
    };
    for t in checkpoint.tables.keys() {
        if catalog::table_exists(pool, &place_of(place, checkpoint, t, &f.at)?).await? {
            return Err(refused(
                Code::Unowned,
                &f.at,
                format!("table `{t}` exists but no ledger says how it got there{hint}"),
            ));
        }
    }
    Ok(())
}

/// Roll back the last `steps` applied migrations, newest first, from their
/// stored bodies. Stops at the adopt checkpoint.
///
/// # Errors
/// A blocker (dropped data, missing `down`, the switch point), a failed
/// unit, or a lost lock.
pub(crate) async fn downgrade(
    pool: &Pool,
    dir: &Path,
    steps: usize,
    opts: &Options,
) -> Result<Report, RunError> {
    rollback(pool, dir, Back::Steps(steps), opts).await
}

/// Roll back every migration the ledger applied after `to` (`<app>:<id>`
/// or `<id>`), newest first: ledger order, never file order.
///
/// # Errors
/// As [`downgrade`], and a `to` the ledger has not applied.
pub(crate) async fn downgrade_to(
    pool: &Pool,
    dir: &Path,
    to: &str,
    opts: &Options,
) -> Result<Report, RunError> {
    rollback(pool, dir, Back::To(to), opts).await
}

/// Whether `target` (`<app>:<id>` or `<id>`) names `(app, id)`.
pub(crate) fn names(target: &str, app: &str, id: &str) -> bool {
    match target.split_once(':') {
        Some((a, i)) => a == app && i == id,
        None => target == id,
    }
}

/// The index of the one `(app, id)` in `ids` that `target` names. A bare
/// `<id>` several apps have is refused: it never picks one silently.
///
/// # Errors
/// [`Code::Graph`] naming each `<app>:<id>` it could mean.
pub(crate) fn named_at<'a>(
    target: &str,
    ids: impl Iterator<Item = (&'a str, &'a str)>,
) -> Result<Option<usize>, LoadError> {
    let hits: Vec<(usize, String)> = ids
        .enumerate()
        .filter(|(_, (a, i))| names(target, a, i))
        .map(|(n, (a, i))| (n, format!("{a}:{i}")))
        .collect();
    let mut apps: Vec<&str> = hits.iter().map(|(_, k)| k.as_str()).collect();
    apps.sort_unstable();
    apps.dedup();
    if apps.len() > 1 {
        return Err(LoadError::new(
            Code::Graph,
            target,
            format!(
                "`{target}` names a migration in several apps ({}); write `<app>:<id>`",
                apps.join(", ")
            ),
        ));
    }
    Ok(hits.first().map(|(n, _)| *n))
}

/// A run on one configured database (`--database`) refuses, before it
/// writes, a file whose `depends_on` names a file another database has not
/// applied: without `--database`, that database runs first.
///
/// # Errors
/// Driver failures; a load error; [`Code::Graph`] naming the pending file.
pub(crate) async fn refuse_pending_alias_deps(
    pool: &Pool,
    dir: &Path,
    opts: &Options,
) -> Result<(), RunError> {
    let Some(here) = opts.database.as_deref() else {
        return Ok(());
    };
    let project = load_project(dir)?;
    let order: Vec<usize> = load::chain(&project, Target::Database, Some(here)).collect();
    let wanted = up_to_files(&project, &order, Target::Database, opts.up_to.as_deref());
    let ledger = Ledger::of(opts);
    let rows = ledger.rows(pool).await?;
    let mut theirs: HashMap<&str, Vec<Row>> = HashMap::new();
    for &i in &order {
        let f = &project.files[i];
        if wanted.as_ref().is_some_and(|w| !w.contains(&i))
            || ran_ids(rows.iter(), &f.file.app)?.contains(&f.file.id)
        {
            continue;
        }
        for (app, id) in &f.file.depends_on {
            let Some(there) = project
                .files
                .iter()
                .find(|l| l.file.app == *app && l.file.id == *id)
                .and_then(|l| l.file.database.as_deref())
                .filter(|d| *d != here)
            else {
                continue;
            };
            if !theirs.contains_key(there) {
                let other = databases::get(there).ok_or_else(|| {
                    refused(
                        Code::State,
                        there,
                        format!("database `{there}` is not configured; nothing ran"),
                    )
                })?;
                theirs.insert(there, ledger.rows(&other).await?);
            }
            if !ran_ids(theirs[there].iter(), app)?.contains(id) {
                return Err(refused(
                    Code::Graph,
                    &f.at,
                    format!(
                        "`{}:{}` depends on `{app}:{id}`, pending on database `{there}`: apply \
                         it there first, or run without `--database`; nothing ran",
                        f.file.app, f.file.id
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The configured database `target`'s file runs on: `None` for a file of
/// another target, or no such file.
///
/// # Errors
/// A load error; a bare id several apps have.
pub(crate) fn database_of(dir: &Path, target: &str) -> Result<Option<String>, RunError> {
    let project = load_project(dir)?;
    Ok(named_in(&project, target)?.and_then(|i| project.files[i].file.database.clone()))
}

/// For an applied `target`, the rows `down --to <target>` rolls back (its
/// descendants, newest last); `None` when it is not applied.
///
/// # Errors
/// Driver failures; a load error; a bare id several apps have; a target
/// of another database than the one `--database` selects.
pub(crate) async fn applied_after(
    pool: &Pool,
    dir: &Path,
    opts: &Options,
    target: &str,
) -> Result<Option<Vec<String>>, RunError> {
    let project = load_project(dir)?;
    if let (Some(i), Some(db)) = (named_in(&project, target)?, opts.database.as_deref()) {
        let f = &project.files[i];
        if f.file.database.as_deref() != Some(db) {
            return Err(refused(
                Code::Graph,
                &f.at,
                format!("migration `{target}` does not run on database `{db}`; nothing ran"),
            ));
        }
    }
    let rows = Ledger::of(opts).rows(pool).await?;
    Ok(History::read(rows.iter().collect())?.after(target)?)
}

/// Whether a data op among `earlier` (with a real down) declares that it
/// restores what `drop` removes: `table.column` for a column, `table` for a
/// table.
fn restored(earlier: &[OpEnvelope], drop: &Op) -> bool {
    let target = match drop {
        Op::DropColumn { table, column, .. } => format!("{table}.{column}"),
        Op::DropTable { table, .. } => table.clone(),
        _ => return false,
    };
    earlier.iter().any(|env| match &env.op {
        Op::DataSql {
            restores,
            down: DataDown::Sql(_),
            ..
        }
        | Op::DataRust {
            restores,
            down: super::format::RustDown::Rust,
            ..
        } => restores.contains(&target),
        _ => false,
    })
}

/// How far a rollback goes.
#[derive(Clone, Copy)]
enum Back<'a> {
    Steps(usize),
    To(&'a str),
}

async fn rollback(
    pool: &Pool,
    dir: &Path,
    back: Back<'_>,
    opts: &Options,
) -> Result<Report, RunError> {
    // A project that does not load is refused before the lock.
    let project = load_project(dir)?;
    if let Back::To(t) = back {
        named_in(&project, t)?;
    }
    let ledger = Ledger::of(opts);
    let run_id = new_run_id();
    let own = opts.database.is_none();
    let write = own && !opts.dry_run;
    let placement = Placement::for_run(pool).await?;
    let lock = LockWait::new(opts.stop.as_deref());
    let run = locked(pool, write, &opts.lock_scope, opts.run_as, || async {
        if lock.took_lock() {
            return Err(RunError::Stopped(STOPPED_WAITING.to_owned()));
        }
        // No ledger, nothing to roll back: the refusal makes none.
        let rows = ledger.rows(pool).await?;
        if !opts.dry_run && !rows.is_empty() {
            ledger.ensure(pool).await?;
        }
        let work = migrate::boxed(|| async {
            let mut runner = Runner {
                pool,
                placement: &placement,
                ledger: &ledger,
                run_id: &run_id,
                b: backend_of(pool),
                opts,
                chain: opts.chains().last().copied().unwrap_or_default(),
                units_run: 0,
                batches_run: 0,
                warnings: Vec::new(),
                started: Instant::now(),
                planned: Vec::new(),
                sweep: None,
                adopted_later: Vec::new(),
                op_tables: Vec::new(),
            };
            let (done, stopped) =
                migrate::boxed(|| runner.downgrade(back, &project, &rows)).await?;
            Ok((done, runner.planned, stopped, runner.warnings))
        });
        if opts.dry_run {
            return work.await;
        }
        // As a forward run: the rolling-back row's heartbeat stays fresh.
        tokio::select! {
            r = work => r,
            never = heartbeats(
                pool,
                &ledger,
                opts.heartbeat_every.unwrap_or(HEARTBEAT_EVERY),
            ) => match never {},
        }
    });
    // A planned stop is a report, as a forward run's: the next run resumes.
    let (rolled_back, planned, stopped, warnings) = match lock.unless_stopped(run).await {
        Some(Err(RunError::Stopped(why))) => (Vec::new(), Vec::new(), Some(why), Vec::new()),
        Some(r) => r?,
        None => (
            Vec::new(),
            Vec::new(),
            Some(STOPPED_WAITING.to_owned()),
            Vec::new(),
        ),
    };
    Ok(Report {
        planned,
        system: Vec::new(),
        applied: Vec::new(),
        rolled_back,
        warnings,
        stopped,
    })
}

/// Whether data step `id` is in a file of another database than `here`
/// (`None`: this run's own).
fn step_elsewhere(project: &Project, id: &str, here: Option<&str>) -> bool {
    project.files.iter().any(|f| {
        let mut ops = f.file.operations.iter();
        f.file.database.as_deref() != here
            && ops.any(|env| matches!(&env.op, Op::DataRust { id: own, .. } if own == id))
    })
}

/// Data steps whose code hash changed since the ledger recorded it: a
/// warning for an applied migration; for a partial or failed one, a
/// refusal unless `--accept-step-change` names the step (5.2). Also the
/// hashes recorded in the old form, for [`renew_step_hashes`].
async fn step_changes(
    pool: &Pool,
    ledger: &Ledger,
    project: &Project,
    rows: &[Row],
    opts: &Options,
) -> Result<(Vec<String>, OldHashes), RunError> {
    use super::step::CodeMatch;
    let recorded = ledger.step_hashes(pool).await?;
    let mut warnings = Vec::new();
    let mut old = OldHashes::new();
    let mut accepted: Vec<(String, String, String, String, String)> = Vec::new();
    for f in &project.files {
        let Some(row) = rows
            .iter()
            .find(|r| r.app == f.file.app && r.id == f.file.id)
        else {
            continue;
        };
        for env in &f.file.operations {
            let Op::DataRust { id, .. } = &env.op else {
                continue;
            };
            let key = (f.file.app.clone(), id.clone());
            let (Some(was), Some(step)) = (
                recorded.get(&key),
                step::registered(&f.file.app, id).into_iter().next(),
            ) else {
                continue;
            };
            let now = step.code_hash();
            let found = step.matches(was);
            // A row this run never resumes: a warning, not a refusal.
            let settled =
                row.state == RowState::Applied || matches!(row.state, ReadState::Newer(_));
            if found == CodeMatch::SameOld || (found == CodeMatch::Unclear && settled) {
                old.insert(
                    key,
                    OldHash {
                        mig: f.file.id.clone(),
                        was: was.clone(),
                        now: now.clone(),
                    },
                );
            }
            if matches!(found, CodeMatch::Same | CodeMatch::SameOld) {
                continue;
            }
            let what = format!(
                "data step `{}:{id}` changed since it ran in `{}`{}",
                f.file.app,
                f.file.id,
                found.note()
            );
            if settled {
                tracing::warn!(target: "rustango::migrate", "{what}");
                warnings.push(what);
                continue;
            }
            match &opts.accept_step_change {
                Some((want, reason)) if want == id => accepted.push((
                    f.file.app.clone(),
                    f.file.id.clone(),
                    row.run_id.clone(),
                    format!("{id} {now}"),
                    reason.clone(),
                )),
                _ => {
                    return Err(refused(
                        Code::StepChanged,
                        &f.at,
                        format!(
                            "{what} and did not finish: check the change, then pass \
                             `--accept-step-change {id} --reason <why>`"
                        ),
                    ))
                }
            }
        }
    }
    // Only a partial or failed step's change is accepted; an applied one
    // only warns.
    if let Some((want, _)) = &opts.accept_step_change {
        // A run of every database: the step may belong to a later one.
        let later = opts.run_as.runs_databases()
            && opts.database.is_none()
            && step_elsewhere(project, want, None);
        if accepted.is_empty() && !opts.accept_step_unused && !later {
            return Err(refused(
                Code::StepChanged,
                want,
                format!(
                    "`--accept-step-change {want}`: no partial or failed migration runs a changed \
                     `{want}`; an applied one only warns"
                ),
            ));
        }
    }
    if !opts.dry_run {
        for (app, mig, run_id, detail, reason) in &accepted {
            let k = (app.as_str(), mig.as_str());
            let why = format!("{detail} {reason}");
            ledger
                .event(pool, "step_change_accepted", k, None, run_id, Some(&why))
                .await?;
            ledger
                .event(pool, STEP_HASH, k, None, run_id, Some(detail))
                .await?;
        }
    }
    Ok((warnings, old))
}

/// Hashes recorded in the form of 0.98 and older, by `(app, step id)`.
type OldHashes = BTreeMap<(String, String), OldHash>;

struct OldHash {
    mig: String,
    was: String,
    now: String,
}

/// Record each old hash again in the fixed form. Under the migrate lock and
/// only while it is still the last one, so servers starting together write it once.
async fn renew_step_hashes(
    pool: &Pool,
    ledger: &Ledger,
    old: &OldHashes,
    run_id: &str,
) -> Result<(), RunError> {
    if old.is_empty() {
        return Ok(());
    }
    let recorded = ledger.step_hashes(pool).await?;
    for (key, h) in old {
        if recorded.get(key) == Some(&h.was) {
            let (k, detail) = (
                (key.0.as_str(), h.mig.as_str()),
                format!("{} {}", key.1, h.now),
            );
            ledger
                .event(pool, STEP_HASH, k, None, run_id, Some(&detail))
                .await?;
        }
    }
    Ok(())
}

/// The ledger event that records a data step's code hash: `"<id> <hash>"`.
pub(crate) const STEP_HASH: &str = "step_hash";

/// A `data_sql` unit as a step: its one statement.
fn sql_step<'t>(
    sql: String,
    binds: Vec<SqlValue>,
) -> impl for<'a> FnOnce(
    &'a mut StepCtx<'t>,
) -> futures_util::future::BoxFuture<'a, Result<u64, StepError>> {
    move |ctx| Box::pin(async move { Ok(ctx.execute(&sql, binds).await?) })
}

/// A `data_rust` unit or batch: the registered `up` or `down`.
fn rust_step<'t>(
    f: super::step::StepFn,
    batch: Batch,
) -> impl for<'a> FnOnce(
    &'a mut StepCtx<'t>,
) -> futures_util::future::BoxFuture<'a, Result<Progress, StepError>> {
    move |ctx| Box::pin(async move { f(ctx, batch).await })
}

/// How often a data unit that hit a deadlock or lock timeout runs again.
const DATA_RETRIES: u32 = 5;

/// The event a rollback opens with; its reason is the count of forward ops
/// it undoes.
const ROLLBACK_BEGAN: &str = "rollback_began";

/// The event on a fast fresh install's first row; its reason is
/// [`fast_cover`] of the files the install covers.
const FAST_FRESH: &str = "fast_fresh";

/// A fresh install's choice to leave a file's `on_fresh: "skip"` steps
/// out, recorded before its first unit so a resumed install keeps it.
const FRESH_SKIP: &str = "fresh_skip";

fn skip_on_fresh(env: &OpEnvelope) -> bool {
    matches!(
        env.op,
        Op::DataSql {
            on_fresh: OnFresh::Skip,
            ..
        } | Op::DataRust {
            on_fresh: OnFresh::Skip,
            ..
        }
    )
}

/// `f` as a fresh install runs it: each `on_fresh: "skip"` step a no-op
/// in place, so op positions hold and its `down` never runs. The checksum
/// stays the file's.
fn fresh_body(f: &Loaded) -> Result<Cow<'_, Loaded>, RunError> {
    if !f.file.operations.iter().any(skip_on_fresh) {
        return Ok(Cow::Borrowed(f));
    }
    let mut body: Value = serde_json::from_str(&f.body).map_err(MigrateError::from)?;
    for (i, _) in f
        .file
        .operations
        .iter()
        .enumerate()
        .filter(|(_, env)| skip_on_fresh(env))
    {
        body["operations"][i] = json!({"op": "state_only", "v": 1,
            "reason": "data step skipped on a fresh install", "ops": []});
    }
    Ok(Cow::Owned(Loaded {
        file: format::decode(&body, &f.at)?,
        body: body.to_string(),
        ..f.clone()
    }))
}

/// How a pending file of a library's chain meets tables that are there
/// already: a project made them on engine v1, from the crate's models.
enum LibraryCase {
    /// None of its tables is ahead of the ledger.
    Run,
    /// These tables of the file are there as it makes them: adopt them.
    Adopt(HashSet<String>),
    /// The tables are as a later file leaves them: these files, up to it,
    /// are recorded with no SQL.
    TakeOver(Vec<usize>),
}

/// Whether the catalog shows what `op` did: a file with any other op is
/// never recorded unrun.
fn catalog_shows(op: &Op) -> bool {
    !matches!(
        op,
        Op::RawSql { .. } | Op::CreateExtension { .. } | Op::DataSql { .. } | Op::DataRust { .. }
    )
}

/// `f` with `adopt_table` for its `create_table` of each table in `live`,
/// so a rollback never drops a table it did not make. The checksum stays
/// the file's.
fn adopting_body(f: &Loaded, live: &HashSet<String>) -> Result<Loaded, RunError> {
    let mut body: Value = serde_json::from_str(&f.body).map_err(MigrateError::from)?;
    for (i, env) in f.file.operations.iter().enumerate() {
        if matches!(&env.op, Op::CreateTable { table, .. } if live.contains(&table.name)) {
            body["operations"][i]["op"] = json!("adopt_table");
        }
    }
    Ok(Loaded {
        file: format::decode(&body, &f.at)?,
        body: body.to_string(),
        ..f.clone()
    })
}

/// The largest archive a drop makes without `--accept-archive-size`.
const ARCHIVE_LIMIT: u64 = 256 << 20;

/// Captured changes an undo restore puts back per transaction.
const UNDO_BATCH: u32 = 500;

/// Jittered backoff: about 200 ms, doubled per try, at most 5 s.
fn backoff(tries: u32) -> Duration {
    crate::backoff::jittered(Duration::from_millis(200), Duration::from_secs(5), tries)
}

/// A schema unit's transaction. SQLite checks `DROP`/`RENAME COLUMN` against
/// the connection's cached schema, never re-read: a schema read reloads it.
/// The write lock comes first: a deferred tx that read cannot upgrade past
/// another writer's commit, and busy_timeout does not retry that.
async fn schema_tx(conn: &mut PoolConn) -> Result<PoolTx<'_>, MigrateError> {
    let mut tx = TableLockTimeout::current().begin(conn).await?;
    let kind = tx.dialect().kind();
    if kind == DialectKind::Sqlite {
        raw_execute_tx(sql::SQLITE_SCHEMA_RELOAD, Vec::new(), &mut tx).await?;
    }
    // MySQL's is the session's: `begin` set its connection to close after.
    if let Some(sql) = session::no_statement_timeout(kind, LockWaitScope::Tx) {
        tx.execute_unprepared(sql).await?;
    }
    Ok(tx)
}

/// One attempt of a data unit failed: run it again, or give up.
enum Attempt {
    Retry(String),
    Fatal(RunError),
}

fn retry_or_fatal(e: RunError) -> Attempt {
    let retry = match &e {
        RunError::Db(MigrateError::Driver(d)) => step::retryable_driver(d),
        RunError::Db(MigrateError::Exec(x)) => step::retryable(x),
        _ => false,
    };
    if retry {
        Attempt::Retry(e.to_string())
    } else {
        Attempt::Fatal(e)
    }
}

/// The key bound of the next batch: the key `size` rows above `lo` (on the
/// database, so a string key follows its collation), and whether rows lie
/// beyond it. No row there: this is the last batch.
async fn keyset(
    tx: &mut PoolTx<'_>,
    bp: &BatchPlan,
    lo: Option<&SqlValue>,
) -> Result<(Option<SqlValue>, bool), RunError> {
    let keys = batch_keys(
        tx,
        bp,
        lo.map(|v| (">", v)),
        false,
        2,
        bp.size.saturating_sub(1),
    )
    .await?;
    let mut keys = keys.into_iter();
    let hi = keys.next();
    let more = keys.next().is_some();
    Ok((hi.clone(), hi.is_none() || !more))
}

/// The highest key above `lo`: the cursor a last, open-ended batch leaves,
/// so a down walk starts above every row it covered.
async fn top_key(
    tx: &mut PoolTx<'_>,
    bp: &BatchPlan,
    lo: Option<&SqlValue>,
) -> Result<Option<SqlValue>, RunError> {
    let keys = batch_keys(tx, bp, lo.map(|v| (">", v)), true, 1, 0).await?;
    Ok(keys.into_iter().next().or_else(|| lo.cloned()))
}

/// A down batch below `hi`: its exclusive lower key, `None` when the batch
/// reaches the bottom (the last one).
async fn keyset_down(
    tx: &mut PoolTx<'_>,
    bp: &BatchPlan,
    hi: &SqlValue,
) -> Result<Option<SqlValue>, RunError> {
    let keys = batch_keys(tx, bp, Some(("<=", hi)), true, 1, bp.size).await?;
    Ok(keys.into_iter().next())
}

/// Keys of the batch table, ordered, filtered by `key <op> value`.
async fn batch_keys(
    tx: &mut PoolTx<'_>,
    bp: &BatchPlan,
    filter: Option<(&str, &SqlValue)>,
    desc: bool,
    limit: u32,
    offset: u64,
) -> Result<Vec<SqlValue>, RunError> {
    let d = tx.dialect();
    let k = d.quote_ident(&bp.key);
    let t = bp.table.quoted(d);
    let kind = d.kind();
    let as_text = match (kind, bp.key_ty.as_str()) {
        (DialectKind::Postgres, "i16" | "i32") => format!("CAST({k} AS BIGINT)"),
        (DialectKind::Mysql, "uuid") => format!("CAST({k} AS CHAR)"),
        // PG's uuid type and SQLite's 16-byte blob, as text.
        (_, "uuid") => d.like_operand(&k, Some(FieldType::Uuid)),
        (DialectKind::Mysql, "i16" | "i32") => format!("CAST({k} AS SIGNED)"),
        _ => k.clone(),
    };
    let mut binds = Vec::new();
    let mut sql = format!("SELECT {as_text} FROM {t}");
    if let Some((op, v)) = filter {
        binds.push(v.clone());
        sql.push_str(&format!(" WHERE {k} {op} "));
        d.push_placeholder(&mut sql, 1);
    }
    let dir = if desc { " DESC" } else { "" };
    sql.push_str(&format!(" ORDER BY {k}{dir} LIMIT {limit} OFFSET {offset}"));
    if data::BATCH_KEY_TYPES[..3].contains(&bp.key_ty.as_str()) {
        let rows: Vec<(i64,)> = sql::raw_query_tx(&sql, binds, tx).await?;
        Ok(rows.into_iter().map(|r| SqlValue::I64(r.0)).collect())
    } else {
        let rows: Vec<(String,)> = sql::raw_query_tx(&sql, binds, tx).await?;
        rows.into_iter()
            .map(|r| cursor_value(&Value::String(r.0).to_string(), &bp.key_ty))
            .collect::<Result<_, _>>()
            .map_err(|e| MigrateError::Validation(e).into())
    }
}

/// A cursor as stored in the progress row: JSON typed by the key.
fn cursor_json(v: &SqlValue) -> Result<String, String> {
    use crate::core::SqlValue as V;
    let j = match v {
        V::I16(n) => json!(n),
        V::I32(n) => json!(n),
        V::I64(n) => json!(n),
        V::String(s) => json!(s),
        V::Uuid(u) => json!(u.to_string()),
        other => return Err(format!("{other:?} cannot be a batch cursor")),
    };
    Ok(j.to_string())
}

/// A stored cursor back as the key's type.
fn cursor_value(json: &str, ty: &str) -> Result<SqlValue, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let ty = match ty {
        "i16" | "i32" | "i64" => FieldType::I64,
        other => crate::migrate::snapshot::field_type_from_name(other)
            .ok_or_else(|| format!("unknown key type `{other}`"))?,
    };
    crate::migrate::fixture_values::json_to_sql_value_of(&v, ty)
}

/// `next` is above `prev`: a row in `(prev, next]` puts it there in the key
/// column's own order (its collation, its type), as the keyset query walks
/// it; with none left (a batch that deletes what it read), the keys
/// themselves are compared.
async fn advances(
    tx: &mut PoolTx<'_>,
    bp: &BatchPlan,
    prev: &SqlValue,
    next: &SqlValue,
) -> Result<bool, RunError> {
    let d = tx.dialect();
    let k = d.quote_ident(&bp.key);
    // COUNT keeps the result a BIGINT on every backend.
    let mut sql = "SELECT COUNT(*) FROM (SELECT 1 AS one) one WHERE ".to_owned();
    d.push_placeholder(&mut sql, 1);
    sql.push_str(" > ");
    d.push_placeholder(&mut sql, 2);
    sql.push_str(&format!(
        " OR EXISTS (SELECT 1 FROM {} WHERE {k} > ",
        bp.table.quoted(d)
    ));
    d.push_placeholder(&mut sql, 3);
    sql.push_str(&format!(" AND {k} <= "));
    d.push_placeholder(&mut sql, 4);
    sql.push(')');
    let binds = vec![next.clone(), prev.clone(), prev.clone(), next.clone()];
    let rows: Vec<(i64,)> = sql::raw_query_tx(&sql, binds, tx).await?;
    Ok(rows.first().is_some_and(|r| r.0 > 0))
}

/// Session timeouts of the runner's data connection (5.4); PG sets its own
/// per transaction.
async fn session_timeouts(
    c: &mut PoolConn,
    b: Backend,
    lock: TableLockTimeout,
    stmt: Duration,
) -> Result<(), RunError> {
    let sql = match b {
        Backend::Postgres => return Ok(()),
        Backend::Mysql => format!(
            "{}, SESSION max_execution_time = {}",
            lock.mysql(),
            stmt.as_millis()
        ),
        Backend::Sqlite => format!("PRAGMA busy_timeout = {}", lock.duration().as_millis()),
    };
    let mut tx = c.begin().await?;
    tx.execute_unprepared(&sql)
        .await
        .map_err(MigrateError::Driver)?;
    tx.commit().await?;
    Ok(())
}

/// Row estimate above which a batched op is a long move (`MV2-W011`).
pub(crate) const LONG_MOVE_ROWS: u64 = 1_000_000;

/// A holder whose heartbeat is this old counts as hung or dead (6.11):
/// `[migrate] boot_stale_after_secs` by default, and the CLI fleet's.
#[cfg_attr(not(any(feature = "manage", feature = "tenancy")), allow(dead_code))]
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(120);

/// How often a run holding the lock refreshes its heartbeat.
pub(crate) const HEARTBEAT_EVERY: Duration = Duration::from_secs(30);

/// Refresh the running rows' heartbeat now, then every `every`; never
/// returns. Called by the lock holder only.
async fn heartbeats(pool: &Pool, ledger: &Ledger, every: Duration) -> Infallible {
    let Some(file) = runner::sqlite_beat_file(pool).await else {
        // Display and boot waiters only (6.2).
        if let Err(e) = ledger.touch(pool).await {
            tracing::warn!(target: "rustango::migrate", error = %e, "heartbeat failed");
        }
        match beat_every(every, || ledger.touch(pool)).await {}
    };
    // SQLite: a beat outside the database, which a long unit cannot block.
    struct Gone(std::path::PathBuf);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let mut tmp = self.0.as_os_str().to_owned();
            tmp.push(".tmp");
            let _ = fs::remove_file(tmp);
        }
    }
    let file = Gone(file);
    let path = &file.0;
    let beat = move || async move { runner::sqlite_beat(path).map_err(MigrateError::Io) };
    // The file first: the ledger beat can wait behind this run's own unit,
    // and a waiter must not take a holder with no beat yet for a hung one.
    if let Err(e) = beat().await {
        tracing::warn!(target: "rustango::migrate", error = %e, "heartbeat failed");
    }
    // The first ledger beat too: awaited alone, it would stop the file
    // beats while it waits out the unit's write lock.
    let ledger_beats = async {
        if let Err(e) = ledger.touch(pool).await {
            tracing::warn!(target: "rustango::migrate", error = %e, "heartbeat failed");
        }
        beat_every(every, || ledger.touch(pool)).await
    };
    tokio::select! {
        never = ledger_beats => never,
        never = beat_every(every, beat) => never,
    }
}

/// How often boot wait mode reads whether the databases reached its head.
#[cfg_attr(not(feature = "manage"), allow(dead_code))]
pub(crate) const BOOT_WAIT_EVERY: Duration = Duration::from_secs(2);

/// Boot wait mode (6.11): read `behind`, what has not reached this binary's
/// head, every `every` until it is empty. A read error is logged and waited
/// out; a shutdown signal ends the wait as a stop.
///
/// # Errors
/// [`MigrateError::Stopped`] once `stop` is set.
#[cfg_attr(not(feature = "manage"), allow(dead_code))]
pub(crate) async fn wait_for_head<F, Fut, E>(
    stop: &AtomicBool,
    every: Duration,
    behind: F,
) -> Result<(), MigrateError>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<Vec<String>, E>>,
    E: std::fmt::Display,
{
    let mut logged: Option<Instant> = None;
    loop {
        let due = logged.is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
        match behind().await {
            Ok(b) if b.is_empty() => {
                tracing::info!(target: "rustango::migrate", "migrations reached this release's head");
                return Ok(());
            }
            Ok(b) if due => {
                logged = Some(Instant::now());
                tracing::info!(
                    target: "rustango::migrate",
                    behind = %b.join(", "),
                    "boot = wait: waiting for another process to migrate"
                );
            }
            Err(e) if due => {
                logged = Some(Instant::now());
                tracing::warn!(target: "rustango::migrate", error = %e, "boot = wait: cannot read the ledger yet");
            }
            _ => {}
        }
        let until = Instant::now() + every;
        loop {
            if stop.load(SeqCst) {
                return Err(MigrateError::Stopped(STOPPED_WAITING_HEAD.to_owned()));
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left.min(Duration::from_millis(100))).await;
        }
    }
}

/// Why a boot in wait mode stopped before it opened.
#[cfg_attr(not(feature = "manage"), allow(dead_code))]
pub(crate) const STOPPED_WAITING_HEAD: &str =
    "a shutdown signal came while boot waited for migrations";

/// Why a run that a shutdown signal caught waiting for the lock ran nothing.
pub(crate) const STOPPED_WAITING: &str = "a shutdown signal came while it waited for the lock";

fn stopping(opts: &Options) -> bool {
    opts.stop
        .as_ref()
        .is_some_and(|s| s.load(atomic::Ordering::SeqCst))
}

/// A run's wait for its lock (6.11): a shutdown signal that comes while it
/// waits ends the wait, and the run runs nothing. A stop already set when
/// the run starts keeps its meaning: the run stops after its unit in
/// flight. The single database, the rollback and the fleet wait with it.
pub(crate) struct LockWait<'a> {
    got_lock: AtomicBool,
    /// The stop flag, when it was clear at the start.
    stop: Option<&'a AtomicBool>,
}

impl<'a> LockWait<'a> {
    pub(crate) fn new(stop: Option<&'a AtomicBool>) -> Self {
        Self {
            got_lock: AtomicBool::new(false),
            stop: stop.filter(|s| !s.load(SeqCst)),
        }
    }

    /// Called first under the lock: whether a shutdown came while it
    /// waited, so the run must stop before it does anything.
    pub(crate) fn took_lock(&self) -> bool {
        self.got_lock.store(true, SeqCst);
        self.stop.is_some_and(|s| s.load(SeqCst))
    }

    /// Whether the lock is held, for the stale-holder watch.
    pub(crate) fn held(&self) -> &AtomicBool {
        &self.got_lock
    }

    /// `wait`, a lock wait and the run behind it; `None` once a shutdown
    /// comes while the lock is not held yet. Dropping the wait closes its
    /// connection, so nothing is held.
    pub(crate) async fn unless_stopped<F: Future>(&self, wait: F) -> Option<F::Output> {
        // Boxed: a run or fleet future is large in debug builds.
        let wait = Box::pin(wait);
        let Some(stop) = self.stop else {
            return Some(wait.await);
        };
        let watch = async {
            loop {
                if self.got_lock.load(SeqCst) {
                    return future::pending::<()>().await;
                }
                if stop.load(SeqCst) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::select! {
            out = wait => Some(out),
            () = watch => None,
        }
    }
}

/// Run `beat` every `every`, best effort; never returns. The single
/// database and the fleet record both refresh their heartbeat with it.
pub(crate) async fn beat_every<F, Fut>(every: Duration, beat: F) -> Infallible
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<(), MigrateError>>,
{
    loop {
        tokio::time::sleep(every).await;
        if let Err(e) = beat().await {
            tracing::warn!(target: "rustango::migrate", error = %e, "heartbeat failed");
        }
    }
}

/// Resolves with an error once a run holding the lock has a heartbeat older
/// than `stale`, while this one still waits for the lock; pends after that.
async fn stale_holder(
    pool: &Pool,
    ledger: &Ledger,
    stale: Duration,
    got_lock: &AtomicBool,
) -> RunError {
    let probe = || async {
        // The ledger may not exist yet: keep waiting.
        let (app, id, age) = ledger.stale_running(pool, stale).await.ok().flatten()?;
        // On SQLite the holder's own unit blocks its ledger beat: its beat
        // file says whether it is alive. A hung holder stops beating.
        // A file that is there but cannot be read (being rewritten, or
        // locked on Windows) is no sign of a hung holder.
        if let Some(f) = runner::sqlite_beat_file(pool).await {
            match runner::sqlite_beat_age(&f) {
                Some(a) if a < stale => return None,
                None if f.exists() => return None,
                _ => {}
            }
        }
        Some((format!("`{app}:{id}`"), age))
    };
    let (holder, age) = stale_lock_holder(stale, got_lock, probe).await;
    RunError::Db(MigrateError::HungLockHolder {
        lock: "migrate",
        holder: format!("a run of {holder}"),
        age_secs: age,
    })
}

/// How often a watch on a holder with staleness `stale` probes it, and how
/// long its heartbeat must stay stale before the holder counts as dead.
pub(crate) fn stale_watch(stale: Duration) -> (Duration, Duration) {
    let every = (stale / 4).clamp(Duration::from_millis(100), Duration::from_secs(5));
    (every, (stale / 2).min(Duration::from_secs(10)).max(every))
}

/// A waiter's watch on the lock holder (6.11): resolves with `(holder, age)`
/// once `probe` reports the same holder's heartbeat older than `stale` for
/// a while (a live holder that just took the lock first takes over a dead
/// run's row), as long as this run still waits; pends once it holds the
/// lock. The single database and the fleet both wait with it.
pub(crate) async fn stale_lock_holder<F, Fut>(
    stale: Duration,
    got_lock: &AtomicBool,
    probe: F,
) -> (String, i64)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Option<(String, i64)>>,
{
    let (every, confirm) = stale_watch(stale);
    let mut seen: Option<(String, Instant)> = None;
    let mut logged = Instant::now();
    loop {
        tokio::time::sleep(every).await;
        if got_lock.load(SeqCst) {
            return future::pending().await;
        }
        let found = probe().await;
        if got_lock.load(SeqCst) {
            return future::pending().await;
        }
        match (found, &seen) {
            (Some((holder, age)), Some((was, since)))
                if *was == holder && since.elapsed() >= confirm =>
            {
                return (holder, age);
            }
            (Some((holder, _)), Some((was, _))) if *was == holder => {}
            (Some((holder, _)), _) => seen = Some((holder, Instant::now())),
            (None, _) => seen = None,
        }
        if logged.elapsed() >= Duration::from_secs(30) {
            logged = Instant::now();
            tracing::info!(target: "rustango::migrate", "still waiting for the migrate lock");
        }
    }
}

/// What resume does with a crashed row (6.5), decided before it is taken.
enum ResumeAt {
    /// Run from this unit.
    Unit(usize),
    /// The probe found this cut-off unit done: mark it, run the next.
    Done(usize),
    /// Drop these invalid indexes, in their tables' schemas, then run this unit again.
    Rebuild(usize, Vec<TableRef>),
}

/// A cut-off unit whose probe is neither done nor repairable.
fn half_way(at: &str, unit: usize, diff: &[Mismatch]) -> RunError {
    let list: Vec<String> = diff.iter().map(ToString::to_string).collect();
    refused(
        Code::State,
        at,
        format!(
            "unit {unit} was cut off and the catalog is half way: {}; the ledger is untouched",
            list.join("; ")
        ),
    )
}

/// The SQLite datetime sweep's columns for a v2 run: every datetime column
/// in the replayed state, and the ledgers (5.5, 5.7).
fn sweep_targets(project: &Project) -> Result<Vec<(String, String)>, RunError> {
    let mut out: Vec<(String, String)> = runner::LEDGER_TABLES
        .iter()
        .filter_map(|t| t.legacy_datetime.map(|c| (t.name.to_owned(), c.to_owned())))
        .collect();
    if let Some(state) = load::replay(project)?.states.get(&Target::Tenant) {
        for t in state.tables.values() {
            for c in t.columns.iter().filter(|c| c.ty == "datetime") {
                out.push((t.name.clone(), c.column.clone()));
            }
        }
    }
    Ok(out)
}

struct Runner<'a> {
    pool: &'a Pool,
    /// Where placed tables are in this database run.
    placement: &'a Placement,
    ledger: &'a Ledger,
    run_id: &'a str,
    b: Backend,
    opts: &'a Options,
    /// The chain this pass runs.
    chain: Target,
    /// Units run so far in this run, for the test failpoints.
    units_run: usize,
    /// Batches committed in this run, for the test failpoints and stops.
    batches_run: usize,
    /// Long moves found while applying.
    warnings: Vec<String>,
    started: Instant,
    /// What a dry run would execute.
    planned: Vec<String>,
    /// SQLite datetime columns to sweep before the first data unit; taken then.
    sweep: Option<Vec<(String, String)>>,
    /// `(table, column)` a pending `adopt_column` takes over: an
    /// `adopt_table` before it accepts that live column (design item 22).
    adopted_later: Vec<(String, ColumnDef, Vec<super::state::IndexDef>)>,
    /// The table each op of the file being run locks, for a lock timeout's error.
    op_tables: Vec<Option<String>>,
}

fn renamed_name(r: &Renamed) -> &str {
    match r {
        Renamed::Index(i) => &i.name,
        Renamed::Check(c) => &c.name,
        Renamed::Fk(f) => &f.name,
    }
}

fn key(f: &File) -> (&str, &str) {
    (&f.app, &f.id)
}

impl Runner<'_> {
    fn stopping(&self) -> bool {
        stopping(self.opts)
    }

    fn place(&self) -> Place<'_> {
        Place::Run(self.placement)
    }

    /// Rows this binary has no file for, or in a state it does not know: a
    /// newer one migrated the database (7.8). With nothing pending it is
    /// ahead: warn and go on, never touching them. With work pending, it
    /// would run on a schema this binary cannot replay.
    fn refuse_unknown_rows(
        &mut self,
        project: &Project,
        order: &[usize],
        rows: &HashMap<(String, String), Row>,
    ) -> Result<(), RunError> {
        let mut newer: Vec<(&Row, &str)> = rows
            .values()
            .filter_map(|r| match &r.state {
                ReadState::Newer(raw) => Some((r, raw.as_str())),
                ReadState::Known(_) => None,
            })
            .collect();
        if !newer.is_empty() {
            newer.sort_by(|a, b| (&a.0.app, &a.0.id).cmp(&(&b.0.app, &b.0.id)));
            // Files with no row, or rows this run would resume or roll on.
            let work: Vec<String> = order
                .iter()
                .map(|&i| &project.files[i].file)
                .filter(|f| {
                    rows.get(&(f.app.clone(), f.id.clone())).is_none_or(
                        |r| matches!(r.state, ReadState::Known(s) if s != RowState::Applied),
                    )
                })
                .map(|f| app_id(&f.app, &f.id))
                .collect();
            let (row, raw) = newer[0];
            if !work.is_empty() {
                return Err(refused(
                    Code::State,
                    "ledger",
                    format!(
                        "{}; {} would run past it",
                        row.newer(&format!("state `{raw}`")),
                        work.join(", ")
                    ),
                ));
            }
            for (r, raw) in newer {
                self.warnings.push(format!(
                    "`{}:{}` is in state `{raw}`, its plan from rustango {}: this binary leaves \
                     it alone",
                    r.app, r.id, r.engine_version
                ));
            }
        }
        let known: HashSet<(&str, &str)> = project
            .files
            .iter()
            .map(|f| (f.file.app.as_str(), f.file.id.as_str()))
            .chain(
                project
                    .replaced
                    .keys()
                    .map(|(a, i)| (a.as_str(), i.as_str())),
            )
            .collect();
        let (here, gone): (Vec<_>, Vec<_>) = rows
            .keys()
            .filter(|(a, i)| !known.contains(&(a.as_str(), i.as_str())))
            .partition(|(a, _)| !left_alone(project, a));
        let mut unknown: Vec<String> = here.iter().map(|(a, i)| app_id(a, i)).collect();
        let mut gone: Vec<String> = gone.iter().map(|(a, i)| app_id(a, i)).collect();
        if !gone.is_empty() {
            gone.sort();
            self.warnings.push(format!(
                "the database holds {} of library or framework apps this build has no files \
                 for (a folder deleted or a feature off): left alone",
                gone.join(", ")
            ));
        }
        if unknown.is_empty() {
            return Ok(());
        }
        unknown.sort();
        let pending: Vec<String> = order
            .iter()
            .map(|&i| &project.files[i])
            .filter(|f| !rows.contains_key(&(f.file.app.clone(), f.file.id.clone())))
            .map(|f| app_id(&f.file.app, &f.file.id))
            .collect();
        if pending.is_empty() {
            self.warnings.push(format!(
                "the database is ahead of this binary: it holds {} it does not know",
                unknown.join(", ")
            ));
            return Ok(());
        }
        Err(refused(
            Code::State,
            "ledger",
            format!(
                "the database holds {} that this binary does not know, and {} pending here: roll \
                 back with the newer binary first",
                unknown.join(", "),
                pending.join(", ")
            ),
        ))
    }

    async fn apply_project(&mut self, project: &Project) -> Result<Vec<String>, RunError> {
        let rows: HashMap<(String, String), Row> = self
            .ledger
            .rows(self.pool)
            .await?
            .into_iter()
            .map(|r| ((r.app.clone(), r.id.clone()), r))
            .collect();
        let order: Vec<usize> =
            load::chain(project, self.chain, self.opts.database.as_deref()).collect();
        self.refuse_unknown_rows(project, &order, &rows)?;
        self.adopted_later = project
            .files
            .iter()
            .filter(|f| !rows.contains_key(&(f.file.app.clone(), f.file.id.clone())))
            .flat_map(|f| &f.file.operations)
            .filter_map(|e| match &e.op {
                Op::AdoptColumn {
                    table,
                    column,
                    indexes,
                } => Some((table.clone(), column.column.clone(), indexes.clone())),
                _ => None,
            })
            .collect();
        // Fresh: no row of this chain (an earlier chain's rows may exist).
        let fresh = order.iter().all(|&i| {
            let f = &project.files[i].file;
            !rows.contains_key(&(f.app.clone(), f.id.clone()))
        }) && !rows.keys().any(|k| project.replaced.contains_key(k));
        if self.opts.fast_fresh && fresh && self.opts.up_to.is_none() {
            if let Some(applied) = migrate::boxed(|| self.fast_fresh(project, &order)).await? {
                return Ok(applied);
            }
        }
        // A squash over files this database ran only part of runs the rest
        // from the kept files first, then records its marker (item 30).
        let mut steps: Vec<(Option<usize>, &Loaded)> = Vec::new();
        let mut partial: BTreeSet<usize> = BTreeSet::new();
        let wanted = up_to_files(project, &order, self.chain, self.opts.up_to.as_deref());
        for &i in &order {
            let f = &project.files[i];
            if let Some(rest) = kept_rest(project, f, &rows)? {
                steps.extend(rest.into_iter().map(|k| (None, k)));
                partial.insert(i);
            } else if wanted.as_ref().is_some_and(|w| !w.contains(&i))
                && !rows.contains_key(&(f.file.app.clone(), f.file.id.clone()))
            {
                // `apply <id>` runs its ancestors only, never another app's files.
                continue;
            }
            steps.push((Some(i), f));
        }
        let fresh_files = migrate::boxed(|| self.fresh_skips(&steps, &rows, fresh)).await?;
        let mut state = State::default();
        let mut memo = HashMemo::default();
        let mut applied = Vec::new();
        let applied_set: BTreeSet<usize> = order
            .iter()
            .copied()
            .filter(|&i| {
                let f = &project.files[i].file;
                rows.get(&(f.app.clone(), f.id.clone()))
                    .is_some_and(|r| r.state == RowState::Applied)
            })
            .collect();
        // Every applied file before every other one: the planner's state
        // at that set stands for replaying them.
        let planned = match &self.opts.plan {
            Some(p)
                if self.chain == Target::Tenant
                    && partial.is_empty()
                    && p.serves(project)
                    && order
                        .iter()
                        .skip_while(|i| applied_set.contains(i))
                        .all(|i| !applied_set.contains(i)) =>
            {
                state = (*p.state_at(project, &applied_set)?).clone();
                true
            }
            _ => false,
        };
        // A fast fresh install cut off: its first row holds the whole tip
        // install, so the files after it up to the one its event names are
        // recorded with no SQL, as that run would have (item 30).
        let mut fast_upto: Option<String> = None;
        if let Some(first) = order.first().map(|&i| &project.files[i].file) {
            let k0 = (first.app.clone(), first.id.clone());
            let open = order.iter().any(|&i| {
                let f = &project.files[i].file;
                !rows.contains_key(&(f.app.clone(), f.id.clone()))
            });
            if rows.contains_key(&k0) && open {
                fast_upto =
                    migrate::boxed(|| self.fast_cut_off(project, &order, (&k0.0, &k0.1))).await?;
            }
        }
        // The state before a partial squash's kept files: its marker's base.
        let mut before_kept: Option<State> = None;
        // Library files the live tables are already past.
        let mut taken: HashSet<usize> = HashSet::new();
        for (i, f) in steps {
            let k = (f.file.app.clone(), f.file.id.clone());
            let applied_row = i.is_some_and(|i| applied_set.contains(&i));
            if i.is_none() && before_kept.is_none() {
                before_kept = Some(state.clone());
            }
            if self.opts.stop_before_contract && f.file.phase == Phase::Contract && !applied_row {
                break;
            }
            match rows.get(&k) {
                Some(row) => {
                    if row.checksum != f.checksum {
                        return Err(refused(
                            Code::Edited,
                            &f.at,
                            format!(
                                "`{}:{}` changed after it ran (checksum {} in the ledger, {} on \
                                 disk); put the file back, or roll it back first",
                                f.file.app, f.file.id, row.checksum, f.checksum
                            ),
                        ));
                    }
                    match row.state {
                        // A newer state: nothing here runs past it (checked above).
                        ReadState::Known(RowState::Applied) | ReadState::Newer(_) => {}
                        ReadState::Known(RowState::RollingBack) if self.opts.resume_forward => {
                            migrate::boxed(|| self.resume_forward(f, row, &state)).await?;
                            applied.push(f.file.id.clone());
                        }
                        ReadState::Known(RowState::RollingBack) => {
                            return Err(refused(
                                Code::State,
                                &f.at,
                                "this migration is half rolled back: finish `manage dbmigrate \
                                 down` first, or `apply --resume-forward` to go forward again",
                            ))
                        }
                        ReadState::Known(RowState::Running | RowState::Failed)
                            if self.opts.dry_run =>
                        {
                            let units = row.units()?;
                            let from = usize::try_from(row.pos + 1).unwrap_or(0);
                            self.plan(&f.file.id, &units[from.min(units.len())..]);
                        }
                        ReadState::Known(RowState::Running | RowState::Failed) => {
                            migrate::boxed(|| self.resume(f, row)).await?;
                            applied.push(f.file.id.clone());
                        }
                    }
                    if !(planned && applied_row) {
                        apply_file(&mut state, &f.file, &f.at, &self.ctx())?;
                    }
                }
                None if i.is_some_and(|i| partial.contains(&i)) => {
                    let base = before_kept.take().expect("kept files came first");
                    if self.opts.dry_run {
                        // The kept files only planned: the marker has no SQL.
                        self.plan(&f.file.id, &[]);
                    } else {
                        // Recorded over them as a marker; the state is theirs.
                        migrate::boxed(|| self.adopt(f, base, &mut memo)).await?;
                    }
                    applied.push(f.file.id.clone());
                }
                None if f.file.kind == Kind::Checkpoint => {
                    state = migrate::boxed(|| self.adopt(f, state, &mut memo)).await?;
                    applied.push(f.file.id.clone());
                }
                None if fast_upto.is_some() => {
                    state = migrate::boxed(|| self.installed(f, state, &mut memo)).await?;
                    applied.push(f.file.id.clone());
                }
                None => {
                    self.check_requires(f)?;
                    let f = if fresh_files.contains(&k) {
                        fresh_body(f)?
                    } else {
                        Cow::Borrowed(f)
                    };
                    let case = match i {
                        Some(i) if taken.contains(&i) => LibraryCase::TakeOver(Vec::new()),
                        Some(i) => {
                            migrate::boxed(|| self.library_case(project, &order, i, &state)).await?
                        }
                        None => LibraryCase::Run,
                    };
                    state = match case {
                        LibraryCase::Run => {
                            migrate::boxed(|| self.forward(&f, state, &mut memo)).await?
                        }
                        LibraryCase::Adopt(live) => {
                            let f = adopting_body(&f, &live)?;
                            migrate::boxed(|| self.forward(&f, state, &mut memo)).await?
                        }
                        LibraryCase::TakeOver(files) => {
                            taken.extend(files);
                            migrate::boxed(|| self.take_over(&f, state, &mut memo)).await?
                        }
                    };
                    applied.push(f.file.id.clone());
                }
            }
            if fast_upto.as_deref() == Some(format!("{}:{}", f.file.app, f.file.id).as_str()) {
                fast_upto = None;
            }
            if self
                .opts
                .up_to
                .as_deref()
                .is_some_and(|t| names(t, &f.file.app, &f.file.id))
            {
                break;
            }
        }
        Ok(applied)
    }

    /// The files whose `on_fresh: "skip"` steps this run leaves out. A fresh
    /// install decides, and records it before its first unit; a later run
    /// keeps a recorded choice until the file rolls back or changes.
    async fn fresh_skips(
        &self,
        steps: &[(Option<usize>, &Loaded)],
        rows: &HashMap<(String, String), Row>,
        fresh: bool,
    ) -> Result<HashSet<(String, String)>, RunError> {
        let file_key = |f: &Loaded| (f.file.app.clone(), f.file.id.clone());
        let selected: Vec<&Loaded> = steps
            .iter()
            .map(|(_, f)| *f)
            .take_while(|f| {
                !self.opts.stop_before_contract
                    || f.file.phase != Phase::Contract
                    || rows
                        .get(&file_key(f))
                        .is_some_and(|r| r.state == RowState::Applied)
            })
            .collect();
        let candidates: Vec<&Loaded> = selected
            .iter()
            .copied()
            .filter(|f| {
                f.file.kind == Kind::Migration
                    && !rows.contains_key(&file_key(f))
                    && f.file.operations.iter().any(skip_on_fresh)
            })
            .collect();
        let mut skipped = HashSet::new();
        if candidates.is_empty() {
            return Ok(skipped);
        }
        if !fresh {
            for f in candidates {
                let Some((event, Some(checksum))) = self
                    .ledger
                    .last_event(self.pool, key(&f.file), FRESH_SKIP)
                    .await?
                else {
                    continue;
                };
                let k = file_key(f);
                if checksum == f.checksum
                    && !self
                        .ledger
                        .rolled_back_since(self.pool, event)
                        .await?
                        .contains(&k)
                {
                    skipped.insert(k);
                }
            }
            return Ok(skipped);
        }
        // A switched v1 database or an adopted table holds the app's rows:
        // that is an upgrade, never a fresh install.
        if selected.iter().any(|f| f.file.base.is_some())
            && !legacy_applied(self.pool, self.opts).await?.is_empty()
        {
            return Ok(skipped);
        }
        for f in &selected {
            for env in &f.file.operations {
                if let Op::AdoptTable { table, .. } = &env.op {
                    if migrate::try_table_exists_here(self.pool, &table.name).await? {
                        return Ok(skipped);
                    }
                }
            }
        }
        for f in candidates {
            if !self.opts.dry_run {
                self.ledger
                    .event(
                        self.pool,
                        FRESH_SKIP,
                        key(&f.file),
                        Some(&f.checksum),
                        self.run_id,
                        Some(&f.checksum),
                    )
                    .await?;
            }
            skipped.insert(file_key(f));
        }
        Ok(skipped)
    }

    /// The fresh fast path (8.5): `None` when the target is not fresh or a
    /// fresh data step would run on a shape a later op changes.
    async fn fast_fresh(
        &mut self,
        project: &Project,
        order: &[usize],
    ) -> Result<Option<Vec<String>>, RunError> {
        let order = order.to_vec();
        if order.is_empty() {
            return Ok(None);
        }
        let mut tip = State::default();
        let mut memo = HashMemo::default();
        let mut hashes = Vec::with_capacity(order.len());
        let mut fresh_ops: Vec<(usize, usize)> = Vec::new();
        for &i in &order {
            let f = &project.files[i];
            // Every file is about to be recorded: each `requires` holds first (8.4).
            self.check_requires(f)?;
            // A checkpoint's state may name extensions it keeps no op for.
            if !f.file.extension_ops().is_empty() {
                return Ok(None);
            }
            for (n, env) in f.file.operations.iter().enumerate() {
                match &env.op {
                    // Raw SQL and extensions do more than state says.
                    Op::RawSql { .. } | Op::CreateExtension { .. } => return Ok(None),
                    Op::DataSql { on_fresh, .. } | Op::DataRust { on_fresh, .. }
                        if *on_fresh == OnFresh::Run =>
                    {
                        fresh_ops.push((i, n));
                    }
                    _ => {}
                }
            }
            let before = tip.hash(&mut memo);
            apply_file(&mut tip, &f.file, &f.at, &self.ctx())?;
            hashes.push((before, tip.hash(&mut memo)));
        }
        if !super::squash::fresh_ops_follow_schema(project, &order, &fresh_ops)? {
            return Ok(None);
        }
        let v1 = self.opts.ledger.as_deref().unwrap_or(migrate::LEDGER_TABLE);
        if migrate::try_table_exists_here(self.pool, v1).await? {
            return Ok(None);
        }
        for t in tip.tables.keys() {
            let at = place_of(self.place(), &tip, t, &project.files[order[0]].at)?;
            if catalog::table_exists(self.pool, &at).await? {
                return Ok(None);
            }
        }
        let first = &project.files[order[0]];
        let mut externs = State::default();
        externs.externs.clone_from(&tip.externs);
        let tables = fk_order(&tip, &externs, &first.at)?;
        let mut units = render::render_install(&externs, &tables, &first.at, self.b, self.place())?;
        for &(i, n) in &fresh_ops {
            let f = &project.files[i];
            let one = File {
                kind: Kind::Migration,
                state: None,
                replaces: Vec::new(),
                operations: vec![f.file.operations[n].clone()],
                ..f.file.clone()
            };
            let (more, _) = render_plan(&tip, &one, &f.at, &self.ctx(), self.b, self.place())?;
            let base = units.len();
            units.extend(more.into_iter().map(|mut u| {
                // The install's ops are not the file's: no span to read later.
                u.op += base;
                u.last = None;
                u
            }));
        }
        if self.opts.dry_run {
            self.plan(&first.file.id, &units);
            return Ok(Some(Vec::new()));
        }
        let mut applied = Vec::with_capacity(order.len());
        let cover = fast_cover(project, &order);
        for (pos, &i) in order.iter().enumerate() {
            let f = &project.files[i];
            let mine: &[Unit] = if pos == 0 { &units } else { &[] };
            self.insert_running(
                fresh_body(f)?.as_ref(),
                mine,
                (&hashes[pos].0, &hashes[pos].1),
            )
            .await?;
            if pos == 0 {
                // Names the last file the install covers: a resume records
                // the rest up to it with no SQL (item 30).
                self.ledger
                    .event(
                        self.pool,
                        FAST_FRESH,
                        key(&f.file),
                        Some(&f.checksum),
                        self.run_id,
                        Some(&cover),
                    )
                    .await?;
            }
            self.finish(f, mine, 0).await?;
            applied.push(f.file.id.clone());
        }
        Ok(Some(applied))
    }

    /// The tip a cut-off fast fresh install still owes rows up to: only
    /// while the files up to it are the ones it installed and none of their
    /// rows was rolled back since (item 30).
    async fn fast_cut_off(
        &self,
        project: &Project,
        order: &[usize],
        first: (&str, &str),
    ) -> Result<Option<String>, RunError> {
        let Some((event, Some(reason))) =
            self.ledger.last_event(self.pool, first, FAST_FRESH).await?
        else {
            return Ok(None);
        };
        let Some((tip, _)) = reason.split_once(' ') else {
            return Ok(None);
        };
        let Some(end) = order.iter().position(|&i| {
            let f = &project.files[i].file;
            format!("{}:{}", f.app, f.id) == tip
        }) else {
            return Ok(None);
        };
        let covered = &order[..=end];
        if fast_cover(project, covered) != reason {
            return Ok(None);
        }
        let undone = self.ledger.rolled_back_since(self.pool, event).await?;
        let rolled_back = covered.iter().any(|&i| {
            let f = &project.files[i].file;
            undone.iter().any(|(a, m)| *a == f.app && *m == f.id)
        });
        Ok((!rolled_back).then(|| tip.to_owned()))
    }

    /// A file a cut-off fast fresh install already built: recorded with no SQL.
    async fn installed(
        &mut self,
        f: &Loaded,
        state: State,
        memo: &mut HashMemo,
    ) -> Result<State, RunError> {
        let mut after = state.clone();
        apply_file(&mut after, &f.file, &f.at, &self.ctx())?;
        if self.opts.dry_run {
            self.plan(&f.file.id, &[]);
            return Ok(after);
        }
        let hashes = (state.hash(memo), after.hash(memo));
        self.insert_running(fresh_body(f)?.as_ref(), &[], (&hashes.0, &hashes.1))
            .await?;
        self.finish(f, &[], 0).await?;
        Ok(after)
    }

    /// Where the live tables of file `i`'s library stand against its chain.
    /// The oldest later file they match wins, so every step after it runs.
    async fn library_case(
        &self,
        project: &Project,
        order: &[usize],
        i: usize,
        before: &State,
    ) -> Result<LibraryCase, RunError> {
        let f = &project.files[i];
        let app = &f.file.app;
        if f.file.kind != Kind::Migration
            || !(project.libraries.iter().any(|m| m.app() == app) || library::is_registered(app))
        {
            return Ok(LibraryCase::Run);
        }
        // Every name a table of the library has had up to a file.
        fn names(f: &File) -> impl Iterator<Item = &str> {
            f.operations.iter().filter_map(|e| match &e.op {
                Op::CreateTable { table, .. } | Op::AdoptTable { table, .. } => Some(&*table.name),
                Op::RenameTable { to, .. } => Some(to),
                _ => None,
            })
        }
        let pos = order.iter().position(|&o| o == i).unwrap_or(order.len());
        let mut mine: HashSet<&str> = order[..pos]
            .iter()
            .map(|&o| &project.files[o].file)
            .filter(|o| o.app == *app)
            .flat_map(names)
            .collect();
        let only = |st: &State, keep: &dyn Fn(&str) -> bool| {
            let mut st = st.clone();
            st.tables.retain(|t, _| keep(t));
            st
        };
        let behind = drift(
            self.pool,
            &only(before, &|t| mine.contains(t)),
            self.place(),
        )
        .await?;
        let mut after = before.clone();
        apply_file(&mut after, &f.file, &f.at, &self.ctx())?;
        let mut live = HashSet::new();
        for t in names(&f.file) {
            if before.tables.contains_key(t) || !after.tables.contains_key(t) {
                continue;
            }
            let at = place_of(self.place(), &after, t, &f.at)?;
            if catalog::table_exists(self.pool, &at).await? {
                live.insert(t.to_owned());
            }
        }
        if behind.is_empty() {
            if live.is_empty() {
                return Ok(LibraryCase::Run);
            }
            let made = only(&after, &|t| live.contains(t));
            if drift(self.pool, &made, self.place()).await?.is_empty() {
                return Ok(LibraryCase::Adopt(live));
            }
        }
        let mut st = before.clone();
        let mut files = Vec::new();
        let mut diff = Vec::new();
        for &o in &order[pos..] {
            let f = &project.files[o];
            let own = f.file.app == *app;
            if own && !f.file.operations.iter().all(|e| catalog_shows(&e.op)) {
                break;
            }
            // Another app's squash may not replay on this state.
            if apply_file(&mut st, &f.file, &f.at, &self.ctx()).is_err() {
                break;
            }
            if !own {
                continue;
            }
            files.push(o);
            mine.extend(names(&f.file));
            diff = drift(self.pool, &only(&st, &|t| mine.contains(t)), self.place()).await?;
            if diff.is_empty() {
                return Ok(LibraryCase::TakeOver(files));
            }
        }
        // An `adopt_table` says itself what differs; a fleet's plan goes on.
        let creates = |e: &OpEnvelope| matches!(&e.op, Op::CreateTable { table, .. } if live.contains(&table.name));
        if self.opts.dry_run || !f.file.operations.iter().any(creates) {
            return Ok(LibraryCase::Run);
        }
        let list: Vec<String> = diff.iter().map(ToString::to_string).collect();
        Err(refused(
            Code::Unowned,
            &f.at,
            format!(
                "the tables of library app `{app}` exist already and match none of its \
                 migrations; against the newest: {}. Bring them to the shape of the crate's \
                 models (`manage makemigrations` and `manage migrate` from the commit before \
                 `dbmigrate adopt`), then run `manage dbmigrate apply` again; nothing of it ran",
                list.join("; ")
            ),
        ))
    }

    /// Record a library file whose tables are there already: no SQL.
    async fn take_over(
        &mut self,
        f: &Loaded,
        state: State,
        memo: &mut HashMemo,
    ) -> Result<State, RunError> {
        let made = f.file.operations.iter().filter_map(|e| match &e.op {
            Op::CreateTable { table, .. } => Some(table.name.clone()),
            _ => None,
        });
        let f = adopting_body(f, &made.collect())?;
        let after = self.installed(&f, state, memo).await?;
        if !self.opts.dry_run {
            self.ledger
                .event(
                    self.pool,
                    "adopted",
                    key(&f.file),
                    Some(&f.checksum),
                    self.run_id,
                    None,
                )
                .await?;
        }
        Ok(after)
    }

    /// `f`'s ledger row, `running`, with its unit plan and state hashes.
    async fn insert_running(
        &self,
        f: &Loaded,
        units: &[Unit],
        hashes: (&str, &str),
    ) -> Result<(), RunError> {
        self.ledger
            .insert(
                self.pool,
                key(&f.file),
                &f.checksum,
                &f.body,
                RowState::Running,
                units,
                self.run_id,
                (hashes.0, Some(hashes.1)),
                false,
            )
            .await?;
        Ok(())
    }

    /// `adopt_table` (3.7): a table that exists is verified against the
    /// op's full definition and runs no DDL; a missing one is created. A
    /// `create_table` over a table that exists is refused, naming `adopt_table`.
    /// Also returns, per op of the result, the file op it came from.
    async fn adopt_tables(
        &self,
        f: &Loaded,
        state: &State,
    ) -> Result<(File, Vec<usize>), RunError> {
        let mut from: Vec<usize> = (0..f.file.operations.len()).collect();
        if !f.file.operations.iter().any(|e| {
            matches!(
                e.op,
                Op::AdoptTable { .. } | Op::AdoptColumn { .. } | Op::CreateTable { .. }
            )
        }) {
            return Ok((f.file.clone(), from));
        }
        let mut file = f.file.clone();
        let mut before = state.clone();
        let mut replace: Vec<(usize, Vec<Op>)> = Vec::new();
        // The state this file leaves: an adopted column may already be live as it.
        let mut end = state.clone();
        let mut created = Created::default();
        for (i, env) in f.file.operations.iter().enumerate() {
            let at = format!("{}#/operations/{i}", f.at);
            apply(&mut end, &env.op, &at, &self.ctx(), &mut created)?;
        }
        created = Created::default();
        for (i, env) in f.file.operations.iter().enumerate() {
            let at = format!("{}#/operations/{i}", f.at);
            let mut after = before.clone();
            apply(&mut after, &env.op, &at, &self.ctx(), &mut created)?;
            if let Op::CreateTable { table, .. } = &env.op {
                // A table the migrations know (dropped and made again here) is theirs.
                // Only a real run refuses: in a fleet's plan it would block every tenant.
                if f.file.kind == Kind::Migration
                    && !self.opts.dry_run
                    && !state.tables.contains_key(table.name.as_str())
                    && catalog::table_exists(
                        self.pool,
                        &place_of(self.place(), &after, &table.name, &at)?,
                    )
                    .await?
                {
                    return Err(refused(
                        Code::Unowned,
                        &at,
                        format!(
                            "table `{}` exists already, but no migration made it. To take over a \
                             table made by hand, write `adopt_table` in place of this \
                             `create_table` (same fields: it checks the table and runs no DDL), \
                             or drop the table; this migration did not run",
                            table.name
                        ),
                    ));
                }
            }
            if let Op::AdoptTable {
                table,
                indexes,
                checks,
            } = &env.op
            {
                let placed = place_of(self.place(), &after, &table.name, &at)?;
                if catalog::table_exists(self.pool, &placed).await? {
                    let mut one = after.clone();
                    one.tables.retain(|k, _| **k == *table.name);
                    // A live column a later `adopt_column` takes over is checked
                    // there, by its own definition, not taken for a difference.
                    let live = catalog::read_table(self.pool, &placed).await?;
                    let mut checked_later: Vec<String> = Vec::new();
                    let live_has = |c: &str| {
                        live.as_ref()
                            .is_some_and(|l| l.columns.iter().any(|x| x.name == c))
                    };
                    if let Some(t) = one.tables.get_mut(table.name.as_str()) {
                        let t = Arc::make_mut(t);
                        let live_index = |n: &str| {
                            live.as_ref()
                                .is_some_and(|l| l.indexes.iter().any(|x| x.name == n))
                        };
                        for (_, c, ixs) in self
                            .adopted_later
                            .iter()
                            .filter(|(n, _, _)| *n == table.name)
                        {
                            if t.column(&c.column).is_none() && live_has(&c.column) {
                                t.columns.push(c.clone());
                                checked_later.push(format!("{}.{}", table.name, c.column));
                            }
                            if t.column(&c.column).is_some() {
                                let fresh: Vec<_> = ixs
                                    .iter()
                                    .filter(|i| {
                                        live_index(&i.name)
                                            && !t.indexes.iter().any(|x| x.name == i.name)
                                    })
                                    .cloned()
                                    .collect();
                                t.indexes.extend(fresh);
                            }
                        }
                    }
                    let mut diff = drift(self.pool, &one, self.place()).await?;
                    diff.retain(|m| !checked_later.contains(&m.object));
                    if !diff.is_empty() {
                        let list: Vec<String> = diff.iter().map(ToString::to_string).collect();
                        return Err(refused(
                            Code::Drift,
                            &at,
                            format!(
                                "`{}` differs from the table it adopts: {}. {}",
                                table.name,
                                list.join("; "),
                                adopt_fix(&f.file.app)
                            ),
                        ));
                    }
                } else {
                    file.operations[i].op = Op::CreateAdopted {
                        table: table.clone(),
                        indexes: indexes.clone(),
                        checks: checks.clone(),
                    };
                }
            }
            if let Op::AdoptColumn {
                table,
                column,
                indexes,
            } = &env.op
            {
                let name = &column.column.column;
                let placed = place_of(self.place(), &after, table, &at)?;
                let live = catalog::read_table(self.pool, &placed).await?;
                let has_col = live
                    .as_ref()
                    .is_some_and(|l| l.columns.iter().any(|c| c.name == *name));
                // A column state holds came with its table: never added here.
                let in_state = before
                    .tables
                    .get(table.as_str())
                    .is_some_and(|t| t.column(name).is_some());
                let has_ix = |n: &str| {
                    live.as_ref()
                        .is_some_and(|l| l.indexes.iter().any(|x| x.name == n))
                };
                // What is there is checked by its own definition.
                let mut one = after.clone();
                one.tables.retain(|k, _| **k == **table);
                if let Some(t) = one.tables.get_mut(table.as_str()) {
                    let t = Arc::make_mut(t);
                    t.indexes
                        .retain(|i| !indexes.iter().any(|x| x.name == i.name) || has_ix(&i.name));
                }
                let obj = format!("{table}.{name}");
                let mine: Vec<&str> = indexes.iter().map(|i| i.name.as_str()).collect();
                let differs = |found: Vec<Mismatch>| -> Vec<String> {
                    found
                        .iter()
                        .filter(|m| {
                            ((has_col || in_state) && m.object == obj)
                                || mine.contains(&m.object.as_str())
                        })
                        .map(ToString::to_string)
                        .collect()
                };
                let diff = differs(drift(self.pool, &one, self.place()).await?);
                let last = end.tables.get(table.as_str()).and_then(|t| t.column(name));
                if !diff.is_empty()
                    && has_col
                    && !in_state
                    && last.is_some_and(|c| c != &column.column)
                {
                    // Live as this file leaves it (made by another engine): adopt
                    // that, and the file's later ops on the column run nothing.
                    let last = last.expect("checked").clone();
                    let mut as_left = one.clone();
                    if let Some(t) = as_left.tables.get_mut(table.as_str()) {
                        let t = Arc::make_mut(t);
                        if let Some(c) = t.columns.iter_mut().find(|c| c.column == *name) {
                            *c = last.clone();
                        }
                    }
                    if differs(drift(self.pool, &as_left, self.place()).await?).is_empty() {
                        let mut adopted = column.clone();
                        adopted.column = last;
                        replace.push((
                            i,
                            vec![Op::AdoptColumn {
                                table: table.clone(),
                                column: adopted,
                                indexes: indexes.clone(),
                            }],
                        ));
                        for (j, later) in f.file.operations.iter().enumerate().skip(i + 1) {
                            if only_touches(&later.op, table, name) {
                                replace.push((j, Vec::new()));
                            }
                        }
                        before = after;
                        continue;
                    }
                }
                if !diff.is_empty() {
                    return Err(refused(
                        Code::Drift,
                        &at,
                        format!(
                            "`{obj}` differs from the column it adopts: {}",
                            diff.join("; ")
                        ),
                    ));
                }
                // What is missing is made: the column, then its indexes.
                let mut made = Vec::new();
                if !has_col && !in_state {
                    made.push(Op::AddColumn {
                        table: table.clone(),
                        column: column.clone(),
                        fill: None,
                    });
                }
                made.extend(
                    indexes
                        .iter()
                        .filter(|i| !has_ix(&i.name))
                        .map(|i| Op::AddIndex {
                            table: table.clone(),
                            index: i.clone(),
                            concurrently: None,
                        }),
                );
                if !made.is_empty() {
                    // The column is adopted first (with the indexes it has), so
                    // new indexes render against it and the live ones stay in state.
                    if has_col || in_state {
                        made.insert(
                            0,
                            Op::AdoptColumn {
                                table: table.clone(),
                                column: column.clone(),
                                indexes: indexes
                                    .iter()
                                    .filter(|i| has_ix(&i.name))
                                    .cloned()
                                    .collect(),
                            },
                        );
                    }
                    replace.push((i, made));
                }
            }
            before = after;
        }
        // An op made of several (a column and its indexes) takes its place.
        replace.sort_by_key(|(i, _)| *i);
        for (i, made) in replace.into_iter().rev() {
            from.splice(i..=i, std::iter::repeat_n(i, made.len()));
            let env = file.operations.remove(i);
            for (k, op) in made.into_iter().enumerate() {
                file.operations.insert(
                    i + k,
                    OpEnvelope {
                        op,
                        tx: env.tx,
                        allow: env.allow.clone(),
                    },
                );
            }
        }
        Ok((file, from))
    }

    /// Render, record `running` with the frozen plan, run its units.
    async fn forward(
        &mut self,
        f: &Loaded,
        state: State,
        memo: &mut HashMemo,
    ) -> Result<State, RunError> {
        let (file, from) = self.adopt_tables(f, &state).await?;
        let (mut units, after) =
            render_plan(&state, &file, &f.at, &self.ctx(), self.b, self.place())?;
        // The ledger's units name the file's ops, as rollback and resume read them.
        for u in &mut units {
            u.renumber(|op| from[op]);
        }
        let moves = self.long_moves(&units).await?;
        let archives = self.archive_sizes(&f.file, &state, &f.at).await?;
        self.refuse_clashes(&file, &state, &f.at).await?;
        if self.opts.dry_run {
            self.plan(&f.file.id, &units);
            self.planned.extend(moves);
            self.planned.extend(archives);
            return Ok(after);
        }
        for m in moves.into_iter().filter(|m| m.contains("MV2-W011")) {
            tracing::warn!(target: "rustango::migrate", "{m}");
            self.warnings.push(m);
        }
        let hashes = (state.hash(memo), after.hash(memo));
        self.ledger
            .insert(
                self.pool,
                key(&f.file),
                &f.checksum,
                &f.body,
                RowState::Running,
                &units,
                self.run_id,
                (&hashes.0, Some(&hashes.1)),
                false,
            )
            .await?;
        migrate::boxed(|| self.finish(f, &units, 0)).await?;
        Ok(after)
    }

    /// A `create_table` into another schema or a `move_table` whose names
    /// (the table's, PG's keys, sequence and indexes, MySQL's checks and FKs)
    /// live objects in the target schema hold: refused before any statement,
    /// as the DDL would fail half-way.
    async fn refuse_clashes(&self, file: &File, before: &State, at: &str) -> Result<(), RunError> {
        if !file
            .operations
            .iter()
            .any(|e| matches!(e.op, Op::CreateTable { .. } | Op::MoveTable { .. }))
        {
            return Ok(());
        }
        let mut st = before.clone();
        let mut created = Created::default();
        for (i, env) in file.operations.iter().enumerate() {
            let at = format!("{at}#/operations/{i}");
            let mut after = st.clone();
            apply(&mut after, &env.op, &at, &self.ctx(), &mut created)?;
            let target = match &env.op {
                // The table's own name: `Unowned` refuses it on a real run.
                Op::CreateTable { table, .. } => place_of(self.place(), &after, &table.name, &at)?
                    .schema
                    .map(|s| (s, &*table.name, false)),
                Op::MoveTable { table, .. } => {
                    let from = place_of(self.place(), &st, table, &at)?;
                    let to = place_of(self.place(), &after, table, &at)?;
                    (from != to).then(|| {
                        let s = to.schema.unwrap_or_else(|| self.placement.own().to_owned());
                        (s, table.as_str(), true)
                    })
                }
                _ => None,
            };
            if let Op::MoveTable { table, .. } = &env.op {
                let from = place_of(self.place(), &st, table, &at)?;
                let moves = from != place_of(self.place(), &after, table, &at)?;
                let triggers = if moves {
                    catalog::triggers_on(self.pool, &from).await?
                } else {
                    Vec::new()
                };
                if !triggers.is_empty() {
                    return Err(refused(
                        Code::NameClash,
                        &at,
                        format!(
                            "`{table}` has triggers ({}), which MySQL cannot move to another \
                             database: drop them, run again, then create them there",
                            triggers.join(", ")
                        ),
                    ));
                }
            }
            if let Some((schema, table, with_table)) = target {
                if let Some(ts) = after.tables.get(table) {
                    let names = clash_names(self.b, ts, with_table);
                    let held = catalog::taken_in(self.pool, &schema, &names).await?;
                    if !held.is_empty() {
                        return Err(refused(
                            Code::NameClash,
                            &at,
                            format!(
                                "`{table}` cannot go into `{schema}`: {} exist there already; \
                                 rename or drop them, then run again",
                                held.join(", ")
                            ),
                        ));
                    }
                }
            }
            st = after;
        }
        Ok(())
    }

    /// Each archived drop's estimated size, as `--plan` prints it. Above
    /// [`ARCHIVE_LIMIT`] the run refuses before any statement, unless
    /// `--accept-archive-size` (7.5).
    async fn archive_sizes(
        &self,
        file: &File,
        before: &State,
        at: &str,
    ) -> Result<Vec<String>, RunError> {
        let mut out = Vec::new();
        for env in &file.operations {
            let Op::DropColumn {
                table,
                column,
                was,
                restore: super::format::Restore::Archive,
            } = &env.op
            else {
                continue;
            };
            if !before.tables.contains_key(table.as_str()) {
                continue;
            }
            let placed = place_of(self.place(), before, table, at)?;
            let rows = catalog::estimate_rows(self.pool, &placed)
                .await?
                .unwrap_or(0);
            let width = u64::from(was.column.max_length.unwrap_or(16)) + 8;
            let bytes = u64::try_from(rows).unwrap_or(0) * width;
            if bytes > ARCHIVE_LIMIT && !self.opts.accept_archive_size {
                return Err(refused(
                    Code::Blocked,
                    at,
                    format!(
                        "archiving `{table}.{column}` takes ~{} MiB, above {} MiB: pass \
                         --accept-archive-size, or drop it without `restore: \"archive\"`",
                        bytes >> 20,
                        ARCHIVE_LIMIT >> 20
                    ),
                ));
            }
            out.push(format!(
                "-- archive of `{table}.{column}` into `{}`: ~{rows} rows, ~{} KiB",
                format::archive_name((&file.app, &file.id), table, column),
                bytes >> 10
            ));
        }
        Ok(out)
    }

    fn plan(&mut self, id: &str, units: &[Unit]) {
        self.planned.push(format!("-- {id}"));
        self.planned.extend(
            units
                .iter()
                .flat_map(|u| u.sql.iter().map(|s| format!("{s};"))),
        );
    }

    /// Run `units` from `from`, then mark the row applied.
    async fn finish(&mut self, f: &Loaded, units: &[Unit], from: usize) -> Result<(), RunError> {
        let k = key(&f.file);
        self.op_tables = f
            .file
            .operations
            .iter()
            .map(|o| o.op.locks().map(str::to_owned))
            .collect();
        let ran = migrate::boxed(|| self.run_units(k, units, from)).await;
        self.op_tables.clear();
        if let Err(e) = ran {
            if let RunError::Stopped(why) = &e {
                // A planned stop: failed with class `stopped`, the event says why.
                self.ledger
                    .set_state(self.pool, k, self.run_id, RowState::Failed, Some("stopped"))
                    .await?;
                self.ledger
                    .event(self.pool, "stopped", k, None, self.run_id, Some(why))
                    .await?;
                return Err(e);
            }
            // Best effort: the row stays resumable; the class only, never driver text.
            let _ = self
                .ledger
                .set_state(
                    self.pool,
                    k,
                    self.run_id,
                    RowState::Failed,
                    Some(error_class(&e)),
                )
                .await;
            return Err(e);
        }
        self.ledger
            .set_state(self.pool, k, self.run_id, RowState::Applied, None)
            .await?;
        self.ledger
            .event(
                self.pool,
                "applied",
                k,
                Some(&f.checksum),
                self.run_id,
                None,
            )
            .await?;
        Ok(())
    }

    /// `--resume-forward` (7.6): a half rolled back row goes forward again
    /// from the first forward op its rollback touched; a batched data op the
    /// rollback walked down continues up from its cursor.
    async fn resume_forward(
        &mut self,
        f: &Loaded,
        row: &Row,
        before: &State,
    ) -> Result<(), RunError> {
        let k = key(&f.file);
        if row.started_unit.is_some() {
            return Err(refused(
                Code::State,
                &f.at,
                "a reverse unit was cut off: run `manage dbmigrate down` to settle it first",
            ));
        }
        let m: usize = self
            .ledger
            .last_reason(self.pool, k, ROLLBACK_BEGAN)
            .await?
            .and_then(|r| r.parse().ok())
            .ok_or_else(|| refused(Code::State, &f.at, "no record of where this rollback began"))?;
        let back = &row.units()?;
        let done = usize::try_from(row.pos + 1).unwrap_or(0).min(back.len());
        // What ran is the stored body: a fresh install's skips stay out.
        let ran = history::body(row)?;
        let back = &if back[..done].iter().all(|u| u.span().is_some()) {
            back.clone()
        } else {
            self.reverse_spans(back, before, &ran, m, &f.at)?
        };
        let lows = back[..done].iter().filter_map(Unit::span).map(|(lo, _)| lo);
        let mut touched: Vec<usize> = lows.collect();
        if let Some(next) = back.get(done) {
            if next.batch.is_some() {
                // Its batches may have walked down: it goes up again from the cursor.
                touched.push(next.op);
            } else if touched.last() == Some(&next.op) {
                return Err(refused(
                    Code::State,
                    &f.at,
                    format!(
                        "the rollback stopped inside the undo of op {}: run `manage dbmigrate \
                         down` to finish it, then apply",
                        next.op
                    ),
                ));
            }
        }
        let from_op = touched.into_iter().min().unwrap_or(m);
        let (units, _) = render_plan(before, &ran, &f.at, &self.ctx(), self.b, self.place())?;
        let first = units
            .iter()
            .position(|u| u.span().is_some_and(|(_, hi)| hi >= from_op))
            .unwrap_or(units.len());
        // Only some of the unit's ops were undone: running it repeats the rest.
        if let Some((lo, hi)) = units.get(first).and_then(Unit::span) {
            if lo < from_op {
                return Err(refused(
                    Code::State,
                    &f.at,
                    format!(
                        "the rollback undid op {from_op} but not op {lo}, and ops {lo} to {hi} \
                         run in one step: run `manage dbmigrate down` to finish it, then apply"
                    ),
                ));
            }
        }
        if self.opts.dry_run {
            self.plan(&f.file.id, &units[first..]);
            return Ok(());
        }
        let pos = i64::try_from(first).expect("unit index fits") - 1;
        self.ledger
            .replan(
                self.pool,
                k,
                (&row.run_id, self.run_id),
                RowState::Running,
                &units,
                pos,
            )
            .await?;
        self.ledger
            .event(
                self.pool,
                "resumed_forward",
                k,
                Some(&f.checksum),
                self.run_id,
                Some(&format!("from op {from_op}")),
            )
            .await?;
        self.finish(f, &units, first).await
    }

    /// The stored reverse plan `back` with the ops each unit undoes, for one
    /// an older release wrote: read from the same plan rendered again.
    fn reverse_spans(
        &self,
        back: &[Unit],
        before: &State,
        ran: &File,
        in_effect: usize,
        at: &str,
    ) -> Result<Vec<Unit>, RunError> {
        let mut file = ran.clone();
        file.operations.truncate(in_effect);
        // The rollback began, so its data loss was accepted then.
        let (down, of) = self.down_file(&file, before, at, Allow { data_loss: true })?;
        let mut after = before.clone();
        apply_file(&mut after, &file, at, &self.ctx())?;
        let (mut units, _) = render_plan(&after, &down, at, &self.ctx(), self.b, self.place())?;
        for u in &mut units {
            u.renumber(|op| of[op]);
        }
        render::with_spans(back, &units).ok_or_else(|| {
            refused(
                Code::State,
                at,
                "an older release planned this rollback, and its plan does not say which ops \
                 were undone: run `manage dbmigrate down` to finish it, then apply",
            )
        })
    }

    /// The ops still in the database after the half-done rollback `row` ends:
    /// releases before 0.99 planned the undo of a merged unit's first op only.
    async fn left_by_old_plan(
        &self,
        row: &Row,
        units: &[Unit],
        before: &State,
    ) -> Result<Option<String>, RunError> {
        if self.b == Backend::Mysql || units.iter().all(|u| u.span().is_some()) {
            return Ok(None);
        }
        let k = (row.app.as_str(), row.id.as_str());
        let began = self
            .ledger
            .last_reason(self.pool, k, ROLLBACK_BEGAN)
            .await?;
        let Some(m) = began.and_then(|r| r.parse::<usize>().ok()) else {
            return Ok(None);
        };
        let at = format!("ledger:{}:{}", row.app, row.id);
        let ran = history::body(row)?;
        let (fwd, _) = render_plan(before, &ran, &at, &self.ctx(), self.b, self.place())?;
        Ok(fwd
            .iter()
            .filter_map(Unit::span)
            .find(|(lo, hi)| *lo < m && m <= *hi)
            .map(|(_, hi)| {
                format!(
                    "`{}:{}` is rolled back, but an older release planned it and left out ops {m} \
                     to {hi} of its file (0 is the first): undo what they made by hand before the \
                     next apply",
                    row.app, row.id
                )
            }))
    }

    /// A crashed run's row: take it over, probe a started autocommit unit,
    /// then run the stored plan from the next unit. Never re-rendered.
    async fn resume(&mut self, f: &Loaded, row: &Row) -> Result<(), RunError> {
        let k = key(&f.file);
        // Decide before taking the row: a refusal leaves the ledger untouched.
        let units = row.units()?;
        let at = self.resume_point(row, &units, &f.at).await?;
        if row.run_id != self.run_id {
            self.ledger
                .claim(self.pool, k, &row.run_id, self.run_id)
                .await?;
        }
        self.ledger
            .event(
                self.pool,
                "resumed",
                k,
                Some(&f.checksum),
                self.run_id,
                None,
            )
            .await?;
        let from = self.take_resume(k, at).await?;
        self.finish(f, &units, from).await
    }

    /// Where a crashed row goes on: after its last unit, or, for an
    /// autocommit unit cut off after it started, what its probe says. Ends
    /// the unit's dead DDL session first; writes nothing to the ledger.
    async fn resume_point(
        &self,
        row: &Row,
        units: &[Unit],
        at: &str,
    ) -> Result<ResumeAt, RunError> {
        let from = usize::try_from(row.pos + 1).unwrap_or(0);
        let Some(started) = row.started_unit else {
            return Ok(ResumeAt::Unit(from));
        };
        let unit = usize::try_from(started).unwrap_or(0);
        // A dead client's DDL keeps running: end it before probing (6.5).
        if let Some(s) = &row.ddl_session()? {
            let reaped = session::reap(
                self.pool,
                s,
                self.lock_timeout().duration(),
                self.opts.accept_failover.is_some(),
            )
            .await
            .map_err(|e| match e {
                super::session::ReapError::Db(e) => RunError::Db(e),
                e => refused(Code::State, at, e.to_string()),
            })?;
            if let (super::session::Reaped::Failover(diff), Some(why)) =
                (reaped, &self.opts.accept_failover)
            {
                self.ledger
                    .event(
                        self.pool,
                        "accept_failover",
                        (&row.app, &row.id),
                        None,
                        self.run_id,
                        Some(&format!("{why}: {diff}")),
                    )
                    .await?;
            }
        }
        let expects = units
            .get(unit)
            .and_then(|u| u.probe.clone())
            .unwrap_or_default();
        Ok(match probe(self.pool, &expects).await? {
            Verdict::Present => ResumeAt::Done(unit),
            Verdict::Absent => ResumeAt::Unit(unit),
            Verdict::Partial(diff) => match super::probe::repair(&diff) {
                Some(Repair::Rerun) => ResumeAt::Unit(unit),
                Some(Repair::DropInvalid(names)) => {
                    let at = |n: String| {
                        expects
                            .iter()
                            .find_map(|e| match e {
                                Expect::Index { table, index } if index.name == n => {
                                    Some(table.sibling(&n))
                                }
                                _ => None,
                            })
                            .unwrap_or_else(|| TableRef::own(n))
                    };
                    ResumeAt::Rebuild(unit, names.into_iter().map(at).collect())
                }
                None => return Err(half_way(at, unit, &diff)),
            },
        })
    }

    /// Act on a [`ResumeAt`] once the row is this run's: the unit to run next.
    async fn take_resume(&mut self, k: (&str, &str), at: ResumeAt) -> Result<usize, RunError> {
        match at {
            ResumeAt::Unit(n) => Ok(n),
            ResumeAt::Done(n) => {
                let to = i64::try_from(n).expect("unit index fits");
                let (sql, binds) = self.ledger.advance(self.pool, k, self.run_id, to - 1, to);
                ledger::fenced(raw_execute_pool(&sql, binds, self.pool).await?)?;
                Ok(n + 1)
            }
            ResumeAt::Rebuild(n, names) => {
                let mut ddl = DdlConn::open(self.pool, &[], self.lock_timeout()).await?;
                for name in names {
                    let sql = format!(
                        "DROP INDEX CONCURRENTLY {}",
                        name.quoted(self.pool.dialect())
                    );
                    ddl.execute(&sql).await.map_err(MigrateError::Driver)?;
                }
                Ok(n)
            }
        }
    }

    /// The runner's own connection for a data unit, closed after the
    /// attempt: its session settings never reach the app's pool, and an
    /// in-memory SQLite pool of one is free again for the next unit.
    async fn unit_conn(&self) -> Result<PoolConn, Attempt> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| Attempt::Fatal(e.into()))?;
        conn.close_on_drop();
        session_timeouts(
            &mut conn,
            self.b,
            self.lock_timeout(),
            self.statement_timeout(),
        )
        .await
        .map_err(Attempt::Fatal)?;
        Ok(conn)
    }

    /// A data unit's write transaction, with PG's local timeouts.
    async fn unit_tx<'c>(&self, conn: &'c mut PoolConn) -> Result<PoolTx<'c>, Attempt> {
        let mut tx = conn
            .begin_write()
            .await
            .map_err(|e| retry_or_fatal(e.into()))?;
        if self.b == Backend::Postgres {
            tx.execute_unprepared(&format!(
                "{}; SET LOCAL statement_timeout = {}",
                self.lock_timeout().pg(LockWaitScope::Tx),
                self.statement_timeout().as_millis()
            ))
            .await
            .map_err(|e| Attempt::Fatal(MigrateError::Driver(e).into()))?;
        }
        Ok(tx)
    }

    fn statement_timeout(&self) -> Duration {
        self.opts
            .data_statement_timeout
            .unwrap_or(Duration::from_secs(300))
    }

    /// Replay context of this run's target.
    fn ctx(&self) -> Ctx<'static> {
        // On the registry database an `every_database` file renders as a
        // registry file does: extensions go to their own schema (8.2).
        let target = match (self.chain, self.opts.run_as) {
            (Target::EveryDatabase, RunAs::Registry) => Target::Registry,
            (chain, _) => chain,
        };
        Ctx {
            target,
            registry: None,
        }
    }

    /// A pending file's `requires` (8.4): `registry:<id>` from a tenant run
    /// needs that registry migration applied; `tenants:<id>` from a registry
    /// run needs every tenant past it.
    fn check_requires(&self, f: &Loaded) -> Result<(), RunError> {
        requires_met(f, self.opts)
    }

    /// The lock timeout of every unit; also how long a reaped session may take to go.
    fn lock_timeout(&self) -> TableLockTimeout {
        TableLockTimeout::current()
    }

    /// `e` as [`MigrateError::TableLocked`] when `u`'s lock wait ran out.
    fn locked(&self, k: (&str, &str), u: &Unit, e: MigrateError) -> MigrateError {
        // A merged unit's wait names a table only when all its ops share it.
        let (lo, hi) = u.span().unwrap_or((u.op, usize::MAX));
        let mut tables = self
            .op_tables
            .iter()
            .skip(lo)
            .take(hi.saturating_sub(lo).saturating_add(1));
        let first = tables.next().and_then(Option::as_deref);
        let table = first.filter(|t| tables.all(|o| o.as_deref() == Some(*t)));
        self.lock_timeout()
            .name(e, &format!("{}:{}", k.0, k.1), table)
    }

    /// Run units `from..`, each committing with its fenced position update.
    async fn run_units(
        &mut self,
        k: (&str, &str),
        units: &[Unit],
        from: usize,
    ) -> Result<(), RunError> {
        for (n, u) in units.iter().enumerate().skip(from) {
            if self.units_run > 0 && self.stopping() {
                return Err(RunError::Stopped(format!(
                    "a shutdown signal after {} unit(s)",
                    self.units_run
                )));
            }
            #[cfg(test)]
            if self.opts.crash == Some(Crash::BeforeUnit(self.units_run)) {
                return Err(MigrateError::Validation("test crash".into()).into());
            }
            let n = i64::try_from(n).expect("unit index fits");
            match u.kind {
                UnitKind::Tx => migrate::boxed(|| self.tx_unit(k, u, n)).await?,
                UnitKind::Rebuild => migrate::boxed(|| self.rebuild_unit(k, u, n)).await?,
                UnitKind::Data => migrate::boxed(|| self.data_unit(k, u, n)).await?,
                UnitKind::Autocommit
                    if u.indexes_an_archive()
                        && probe(self.pool, u.probe.as_deref().unwrap_or_default()).await?
                            == Verdict::Present =>
                {
                    let (sql, binds) = self.ledger.advance(self.pool, k, self.run_id, n - 1, n);
                    ledger::fenced(raw_execute_pool(&sql, binds, self.pool).await?)?;
                }
                UnitKind::Autocommit => {
                    // MySQL units are one statement (6.1 rule 3): the session names it.
                    let mut ddl =
                        migrate::boxed(|| DdlConn::open(self.pool, &u.sql, self.lock_timeout()))
                            .await?;
                    self.ledger
                        .start_unit(self.pool, k, self.run_id, n, ddl.session.as_ref())
                        .await?;
                    #[cfg(test)]
                    if self.opts.crash == Some(Crash::AfterStart(self.units_run)) {
                        return Err(MigrateError::Validation("test crash".into()).into());
                    }
                    #[cfg(test)]
                    if self.opts.crash == Some(Crash::DdlLeftRunning(self.units_run)) {
                        let sql = u.sql.clone();
                        tokio::spawn(async move {
                            for s in &sql {
                                let _ = ddl.execute(s).await;
                            }
                        });
                        return Err(MigrateError::Validation("test crash".into()).into());
                    }
                    for s in &u.sql {
                        ddl.execute(s)
                            .await
                            .map_err(|e| self.locked(k, u, MigrateError::Driver(e)))?;
                    }
                    drop(ddl);
                    #[cfg(test)]
                    if self.opts.crash == Some(Crash::AfterStatement(self.units_run)) {
                        return Err(MigrateError::Validation("test crash".into()).into());
                    }
                    let (sql, binds) = self.ledger.advance(self.pool, k, self.run_id, n - 1, n);
                    ledger::fenced(raw_execute_pool(&sql, binds, self.pool).await?)?;
                }
            }
            self.units_run += 1;
        }
        Ok(())
    }

    /// A data step on the runner's own connection: timeouts set, the escape
    /// guard on, rolled back when poisoned, the ledger moved in the same tx.
    async fn data_unit(&mut self, k: (&str, &str), u: &Unit, n: i64) -> Result<(), RunError> {
        // Only a SQLite pool holds legacy datetime text to sweep.
        if let Some(targets) = self.sweep.take() {
            #[cfg(feature = "sqlite")]
            crate::migrate::sqlite_datetime::normalise_sqlite_datetimes_in(self.pool, targets)
                .await?;
            #[cfg(not(feature = "sqlite"))]
            let _ = targets;
        }
        let ui = usize::try_from(n).unwrap_or(0);
        let mut batches_here = 0_u64;
        // An undo restore runs in batches, also of a step that had none.
        let restore = u.step.as_ref().filter(|s| s.reverse && s.undo);
        loop {
            if batches_here > 0 || self.batches_run > 0 {
                if (u.batch.is_some() || restore.is_some()) && self.stopping() {
                    return Err(RunError::Stopped(format!(
                        "a shutdown signal between batches of `{}:{}`",
                        k.0, k.1
                    )));
                }
                if let Some(bp) = &u.batch {
                    if self.out_of_time() {
                        return Err(RunError::Stopped(format!(
                            "--max-duration reached between batches of `{}:{}`",
                            k.0, k.1
                        )));
                    }
                    if self.opts.per_run_limits
                        && bp.max_batches_per_run.is_some_and(|m| batches_here >= m)
                    {
                        return Err(RunError::Stopped(format!(
                            "`{}:{}` ran its {batches_here} batches for this run",
                            k.0, k.1
                        )));
                    }
                }
            }
            let mut tries = 0_u32;
            let done = loop {
                let attempt = match restore {
                    Some(sr) => self.undo_attempt(k, n, sr).await,
                    None => self.data_attempt(k, u, n, ui).await,
                };
                match attempt {
                    Ok(done) => break done,
                    Err(Attempt::Retry(why)) if tries < DATA_RETRIES => {
                        tries += 1;
                        let pause = backoff(tries);
                        tracing::warn!(
                            target: "rustango::migrate",
                            "`{}:{}` unit {n}: {why}; retry {tries} of {DATA_RETRIES} in {pause:?}",
                            k.0,
                            k.1
                        );
                        tokio::time::sleep(pause).await;
                    }
                    Err(Attempt::Retry(why)) => {
                        return Err(MigrateError::DataStep(format!(
                            "data step in `{}:{}`: {why} ({DATA_RETRIES} retries)",
                            k.0, k.1
                        ))
                        .into())
                    }
                    Err(Attempt::Fatal(e)) => return Err(e),
                }
            };
            if (u.batch.is_none() && restore.is_none()) || done {
                return Ok(());
            }
            batches_here += 1;
            self.batches_run += 1;
            if let Some(ms) = u.batch.as_ref().and_then(|b| b.sleep_ms) {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
        }
    }

    /// Each batched unit's row estimate, as `--plan` prints it, marked
    /// `MV2-W011` above `long_move_rows`.
    async fn long_moves(&self, units: &[Unit]) -> Result<Vec<String>, RunError> {
        let limit = self.opts.long_move_rows.unwrap_or(LONG_MOVE_ROWS);
        let mut out = Vec::new();
        for bp in units.iter().filter_map(|u| u.batch.as_ref()) {
            let est = catalog::estimate_rows(self.pool, &bp.table).await?;
            let rows = est.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
            let long = est.is_some_and(|n| u64::try_from(n).unwrap_or(0) > limit);
            out.push(format!(
                "-- batched move over `{}` by `{}`, {} per batch, ~{rows} rows{}",
                bp.table,
                bp.key,
                bp.size,
                if long {
                    format!(" [MV2-W011: above {limit}; the app waits until it finishes]")
                } else {
                    String::new()
                }
            ));
        }
        Ok(out)
    }

    fn out_of_time(&self) -> bool {
        self.opts
            .max_duration
            .is_some_and(|d| self.started.elapsed() >= d)
    }

    /// One transaction of a data unit: the whole unit, or one batch. `Ok(true)`
    /// when the unit is done (its position moved).
    #[allow(clippy::too_many_lines)]
    async fn data_attempt(
        &mut self,
        k: (&str, &str),
        u: &Unit,
        n: i64,
        ui: usize,
    ) -> Result<bool, Attempt> {
        let fatal = |e: RunError| Attempt::Fatal(e);
        let mut conn = self.unit_conn().await?;
        let binds = data::bind_values(&u.binds)
            .map_err(|e| fatal(refused(Code::File, &format!("{}:{}", k.0, k.1), e)))?;
        let mut tx = self.unit_tx(&mut conn).await?;
        // A batched unit continues from its cursor, read in this transaction;
        // a reverse one from the forward op's.
        let pi = u.batch.as_ref().and_then(|b| b.down_of).unwrap_or(ui);
        let (lo, rows_done, batches) = match &u.batch {
            None => (None, 0, 0),
            Some(bp) => {
                let got = self
                    .ledger
                    .progress_tx(&mut tx, k, pi)
                    .await
                    .map_err(|e| fatal(e.into()))?;
                let (hi, rows, batches) = got.unwrap_or((None, 0, 0));
                let lo = hi
                    .map(|j| cursor_value(&j, &bp.key_ty))
                    .transpose()
                    .map_err(|e| fatal(refused(Code::State, &format!("{}:{}", k.0, k.1), e)))?;
                (lo, rows, batches)
            }
        };
        let mut hash = None;
        // (rows changed, the cursor after this batch, unit done)
        let (mut tx, r) = match (&u.step, &u.batch) {
            // Down: nothing in effect, nothing to undo.
            (_, Some(bp)) if bp.down_of.is_some() && lo.is_none() => (tx, Ok((0, None, true))),
            (_, Some(bp)) if bp.down_of.is_some() => {
                let hi = lo.clone().expect("checked above");
                let next = keyset_down(&mut tx, bp, &hi)
                    .await
                    .map_err(retry_or_fatal)?;
                let last = next.is_none();
                let (tx, r) = match &u.step {
                    None => {
                        let (sql, params) = data::expand(
                            &u.sql.join("\n"),
                            tx.dialect(),
                            binds,
                            &bp.key,
                            next.as_ref(),
                            Some(&hi),
                        );
                        step::run_step(tx, Scope::default(), sql_step(sql, params)).await
                    }
                    Some(sr) => {
                        let f = step::registered(k.0, &sr.id)
                            .first()
                            .and_then(|s| s.down)
                            .ok_or_else(|| {
                                fatal(refused(
                                    Code::Unresolved,
                                    &format!("{}:{}", k.0, k.1),
                                    format!("data step `{}:{}` has no down here", k.0, sr.id),
                                ))
                            })?;
                        let scope = Scope {
                            app: k.0.to_owned(),
                            footprint: sr.footprint.clone(),
                            tables: sr.tables.clone(),
                            undo: None,
                        };
                        let batch = Batch::down(next.clone(), hi.clone(), bp.size);
                        let (tx, r) = step::run_step(tx, scope, rust_step(f, batch)).await;
                        (tx, r.map(|_| 0))
                    }
                };
                (tx, r.map(|rows| (rows, next, last)))
            }
            (None, None) => {
                let sql = u.sql.join("\n");
                let (tx, r) = step::run_step(tx, Scope::default(), sql_step(sql, binds)).await;
                (tx, r.map(|rows| (rows, None, true)))
            }
            (None, Some(bp)) => {
                let (hi, last) = keyset(&mut tx, bp, lo.as_ref())
                    .await
                    .map_err(retry_or_fatal)?;
                let upper = if last { None } else { hi.clone() };
                let (sql, params) = data::expand(
                    &u.sql.join("\n"),
                    tx.dialect(),
                    binds,
                    &bp.key,
                    lo.as_ref(),
                    upper.as_ref(),
                );
                let (tx, r) = step::run_step(tx, Scope::default(), sql_step(sql, params)).await;
                let (mut tx, r) = (tx, r);
                // The last batch is open-ended: its cursor is the top key it covered.
                let cursor = if last && r.is_ok() {
                    top_key(&mut tx, bp, lo.as_ref())
                        .await
                        .map_err(retry_or_fatal)?
                } else {
                    hi
                };
                (tx, r.map(|rows| (rows, cursor, last)))
            }
            (Some(sr), _) => {
                let found = step::registered(k.0, &sr.id);
                let f = found
                    .first()
                    .and_then(|s| if sr.reverse { s.down } else { Some(s.up) })
                    .ok_or_else(|| {
                        fatal(refused(
                            Code::Unresolved,
                            &format!("{}:{}", k.0, k.1),
                            format!("data step `{}:{}` is not registered here", k.0, sr.id),
                        ))
                    })?;
                hash = found.first().map(|s| (sr.id.clone(), s.code_hash()));
                let scope = Scope {
                    app: k.0.to_owned(),
                    footprint: sr.footprint.clone(),
                    tables: sr.tables.clone(),
                    undo: (sr.undo && !sr.reverse).then(|| super::step::UndoTarget {
                        sql: self.ledger.undo_record_sql(tx.dialect()),
                        app: k.0.to_owned(),
                        mig: k.1.to_owned(),
                        op: i32::try_from(ui).unwrap_or(i32::MAX),
                    }),
                };
                let batch = match &u.batch {
                    Some(bp) => Batch::range(lo.clone(), bp.size),
                    None => Batch::whole(),
                };
                let (mut tx, r) = step::run_step(tx, scope, rust_step(f, batch)).await;
                // Strict progress, judged by the database's own key order.
                let moved = match (&r, &u.batch, &lo) {
                    (Ok(Progress::Next(v)), Some(bp), Some(prev)) => {
                        advances(&mut tx, bp, prev, v).await.map_err(fatal)?
                    }
                    _ => true,
                };
                let r = match (r, &u.batch) {
                    (Ok(Progress::Next(v)), Some(_)) => {
                        // Strict progress: the cursor moves up, or the step is wrong.
                        match &lo {
                            Some(prev) if !moved => {
                                Err(UnitError::Step(StepError::Message(format!(
                                    "the batch ended at {v:?}, not above the last cursor \
                                         {prev:?}: a batch must advance"
                                ))))
                            }
                            _ => Ok((0, Some(v), false)),
                        }
                    }
                    // Done: the cursor is the top key, so a down walk covers it all.
                    (Ok(_), Some(bp)) => top_key(&mut tx, bp, lo.as_ref())
                        .await
                        .map(|top| (0, top, true))
                        .map_err(|e| UnitError::Step(StepError::Message(e.to_string()))),
                    (Ok(_), None) => Ok((0, None, true)),
                    (Err(e), _) => Err(e),
                };
                (tx, r)
            }
        };
        #[cfg(feature = "_failpoints")]
        if u.batch.is_some() && r.is_ok() {
            super::failpoint::reached(super::failpoint::Point::MidBatch).await;
        }
        #[cfg(test)]
        let r = match r {
            Ok(v)
                if self.opts.crash == Some(Crash::AfterData(self.units_run))
                    || (u.batch.is_some()
                        && self.opts.crash == Some(Crash::MidBatch(self.batches_run))) =>
            {
                let _ = v;
                Err(UnitError::Step(StepError::Message("test crash".into())))
            }
            other => other,
        };
        let (rows, cursor, done) = match r {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.rollback().await;
                let why = format!("data step in `{}:{}`: {e}", k.0, k.1);
                return Err(if e.retryable() {
                    Attempt::Retry(why)
                } else {
                    fatal(MigrateError::DataStep(why).into())
                });
            }
        };
        let batches = batches + 1;
        if u.batch.is_some() {
            let rows_done = rows_done + i64::try_from(rows).unwrap_or(i64::MAX);
            let json = cursor
                .as_ref()
                .map(cursor_json)
                .transpose()
                .map_err(|e| fatal(refused(Code::State, &format!("{}:{}", k.0, k.1), e)))?;
            self.ledger
                .put_progress_tx(
                    &mut tx,
                    k,
                    pi,
                    json.as_deref(),
                    rows_done,
                    batches,
                    if u.batch.as_ref().is_some_and(|b| b.down_of.is_some()) {
                        Walk::Down
                    } else {
                        Walk::Up
                    },
                )
                .await
                .map_err(|e| fatal(e.into()))?;
            let detail = format!(
                "op {} batch {batches} up to {} ({rows} rows{})",
                u.op,
                json.as_deref().unwrap_or("the end"),
                if done { ", last" } else { "" }
            );
            let (sql, ev) =
                self.ledger
                    .event_stmt(tx.dialect(), "batch", k, None, self.run_id, Some(&detail));
            raw_execute_tx(&sql, ev, &mut tx)
                .await
                .map_err(|e| fatal(e.into()))?;
        }
        // Fenced: the unit's position when done, else a heartbeat at `pos`.
        let (sql, fb) = if done {
            self.ledger.advance(self.pool, k, self.run_id, n - 1, n)
        } else {
            self.ledger.heartbeat(self.pool, k, self.run_id, n - 1)
        };
        let moved = raw_execute_tx(&sql, fb, &mut tx)
            .await
            .map_err(|e| fatal(e.into()))?;
        if moved != 1 {
            let _ = tx.rollback().await;
            return Err(fatal(
                ledger::fenced(moved).expect_err("not one row").into(),
            ));
        }
        let committed = self.lose_ack(u.batch.is_some(), tx.commit().await);
        if let Err(e) = committed {
            // An unknown outcome (6.3): read what the database holds.
            let landed = match u.batch {
                Some(_) => self.batch_committed(k, pi, batches).await?,
                None => self.unit_committed(k, n).await.map_err(fatal)?,
            };
            if !landed {
                return Err(Attempt::Retry(format!("commit failed: {e}")));
            }
            tracing::warn!(
                target: "rustango::migrate",
                "`{}:{}` unit {n}: the commit's answer was lost ({e}); it committed",
                k.0,
                k.1
            );
        }
        if let Some((id, hash)) = hash {
            let detail = format!("{id} {hash}");
            self.ledger
                .event(self.pool, STEP_HASH, k, None, self.run_id, Some(&detail))
                .await
                .map_err(|e| fatal(e.into()))?;
        }
        Ok(done)
    }

    /// Test failpoint: report a commit that went through as lost.
    fn lose_ack(&self, batched: bool, r: Result<(), ExecError>) -> Result<(), ExecError> {
        #[cfg(test)]
        if r.is_ok()
            && self.opts.crash
                == Some(if batched {
                    Crash::LostAck(self.batches_run)
                } else {
                    Crash::LostUnitAck(self.units_run)
                })
        {
            return Err(sqlx::Error::Protocol("test: the commit's answer was lost".into()).into());
        }
        let _ = batched;
        r
    }

    /// One batch of an undo restore (7.4): up to [`UNDO_BATCH`] captured
    /// changes, newest first, put back and deleted in one transaction with
    /// the fenced heartbeat. `Ok(true)` once none are left (the unit is done).
    async fn undo_attempt(
        &mut self,
        k: (&str, &str),
        n: i64,
        sr: &super::render::StepRef,
    ) -> Result<bool, Attempt> {
        let fatal = |e: RunError| Attempt::Fatal(e);
        let at = format!("{}:{}", k.0, k.1);
        let of = sr.undo_of.ok_or_else(|| {
            fatal(refused(
                Code::State,
                &at,
                "an undo restore without its forward unit",
            ))
        })?;
        let mut conn = self.unit_conn().await?;
        let mut tx = self.unit_tx(&mut conn).await?;
        let recs = self
            .ledger
            .undo_rows_tx(&mut tx, k, of, UNDO_BATCH)
            .await
            .map_err(|e| retry_or_fatal(e.into()))?;
        let done = recs.is_empty();
        if !done {
            let scope = Scope {
                app: k.0.to_owned(),
                footprint: sr.footprint.clone(),
                tables: sr.tables.clone(),
                undo: None,
            };
            let batch = recs.clone();
            let (back, r) = step::run_step(tx, scope, move |ctx| {
                Box::pin(async move {
                    let mut skipped = 0_u64;
                    for rec in &batch {
                        if !step::restore(ctx, rec).await? {
                            skipped += 1;
                        }
                    }
                    Ok(skipped)
                })
            })
            .await;
            tx = back;
            match r {
                Ok(skipped) if skipped > 0 => tracing::info!(
                    target: "rustango::migrate",
                    "`{at}`: {skipped} captured change(s) left as they are: edited since, or gone"
                ),
                Ok(_) => {}
                Err(e) => {
                    let _ = tx.rollback().await;
                    let why = format!("undo restore in `{at}`: {e}");
                    return Err(if e.retryable() {
                        Attempt::Retry(why)
                    } else {
                        fatal(MigrateError::DataStep(why).into())
                    });
                }
            }
            let ids: Vec<i64> = recs.iter().map(|r| r.id).collect();
            self.ledger
                .undo_delete_tx(&mut tx, &ids)
                .await
                .map_err(|e| fatal(e.into()))?;
            #[cfg(test)]
            if self.opts.crash == Some(Crash::MidBatch(self.batches_run)) {
                let _ = tx.rollback().await;
                return Err(fatal(MigrateError::Validation("test crash".into()).into()));
            }
        }
        let (sql, fb) = if done {
            self.ledger.advance(self.pool, k, self.run_id, n - 1, n)
        } else {
            self.ledger.heartbeat(self.pool, k, self.run_id, n - 1)
        };
        let moved = raw_execute_tx(&sql, fb, &mut tx)
            .await
            .map_err(|e| fatal(e.into()))?;
        if moved != 1 {
            let _ = tx.rollback().await;
            return Err(fatal(
                ledger::fenced(moved).expect_err("not one row").into(),
            ));
        }
        // Restored rows are deleted with the batch, so a redo after a lost
        // answer finds the next ones; the last batch carries the advance.
        // Failpoint: a batch's lost answer counts in batches, the last one in units.
        if let Err(e) = self.lose_ack(!done, tx.commit().await) {
            if done && self.unit_committed(k, n).await.map_err(fatal)? {
                return Ok(true);
            }
            return Err(Attempt::Retry(format!("commit failed: {e}")));
        }
        Ok(done)
    }

    /// After a lost commit answer on unit `n`: its commit carries the
    /// ledger advance, so a row at `n` or past it means it committed.
    async fn unit_committed(&self, k: (&str, &str), n: i64) -> Result<bool, RunError> {
        let rows = self.ledger.rows(self.pool).await?;
        Ok(rows
            .iter()
            .any(|r| r.app == k.0 && r.id == k.1 && r.run_id == self.run_id && r.pos >= n))
    }

    /// The outcome of a transactional unit's commit: a lost answer whose
    /// ledger advance landed is done, never an error.
    async fn commit_outcome(
        &self,
        k: (&str, &str),
        n: i64,
        r: Result<(), MigrateError>,
    ) -> Result<(), RunError> {
        let r = r.and_then(|()| self.lose_ack(false, Ok(())).map_err(MigrateError::from));
        let Err(e) = r else {
            return Ok(());
        };
        if self.unit_committed(k, n).await? {
            tracing::warn!(
                target: "rustango::migrate",
                "`{}:{}` unit {n}: the commit's answer was lost ({e}); it committed",
                k.0,
                k.1
            );
            return Ok(());
        }
        Err(e.into())
    }

    /// After a lost commit answer: did batch `batches` of unit `ui` commit?
    async fn batch_committed(
        &self,
        k: (&str, &str),
        ui: usize,
        batches: i64,
    ) -> Result<bool, Attempt> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| Attempt::Fatal(e.into()))?;
        let mut tx = conn.begin().await.map_err(|e| Attempt::Fatal(e.into()))?;
        let got = self
            .ledger
            .progress_tx(&mut tx, k, ui)
            .await
            .map_err(|e| Attempt::Fatal(e.into()))?;
        let _ = tx.rollback().await;
        Ok(got.is_some_and(|(_, _, b)| b >= batches))
    }

    /// The statements and the fenced position update in one transaction.
    async fn tx_unit(&self, k: (&str, &str), u: &Unit, n: i64) -> Result<(), RunError> {
        let mut conn = self.pool.acquire().await?;
        // MySQL session state a raw statement sets (`SET @x`, a temporary
        // table) ends with the unit: its connection does not go back.
        if self.b == Backend::Mysql {
            conn.close_on_drop();
        }
        let mut tx = schema_tx(&mut conn).await?;
        for s in &u.sql {
            raw_execute_tx(s, Vec::new(), &mut tx)
                .await
                .map_err(|e| self.locked(k, u, e.into()))?;
        }
        let (sql, binds) = self.ledger.advance(self.pool, k, self.run_id, n - 1, n);
        let moved = raw_execute_tx(&sql, binds, &mut tx).await?;
        if moved != 1 {
            let _ = tx.rollback().await;
            return Err(ledger::fenced(moved).expect_err("not one row").into());
        }
        let r = tx.commit().await.map_err(MigrateError::from);
        self.commit_outcome(k, n, r).await
    }

    /// A SQLite rebuild: FK enforcement off outside, the ledger update inside
    /// the rebuild transaction (6.1 rule 4).
    #[cfg(feature = "sqlite")]
    #[allow(irrefutable_let_patterns)] // Pool has one variant in SQLite-only builds.
    async fn rebuild_unit(&self, k: (&str, &str), u: &Unit, n: i64) -> Result<(), RunError> {
        let Pool::Sqlite(sq) = self.pool else {
            return Err(MigrateError::Validation("a rebuild unit is SQLite only".into()).into());
        };
        let mut conn = crate::migrate::rebuild::RebuildConn::acquire(sq, true).await?;
        let result: Result<(), RunError> = async {
            let mut tx = conn.begin().await?;
            // As engine v1: triggers come back, views keep compiling.
            let saved = rebuild::triggers(&mut tx).await?;
            let what = format!("a table in `{}:{}`", k.0, k.1);
            // An older stored plan names no table: check every one.
            let table = u.rebuilds.as_deref();
            let before = rebuild::orphans(&mut tx, table).await?;
            rebuild::swap(&mut tx, &what, &u.sql, &saved).await?;
            let after = rebuild::orphans(&mut tx, table).await?;
            rebuild::refuse_new_orphans(&what, &before, after)?;
            let (sql, binds) = self.ledger.advance(self.pool, k, self.run_id, n - 1, n);
            let mut q = crate::sql::audited::query(sql);
            for b in binds {
                q = match b {
                    SqlValue::I64(v) => q.bind(v),
                    SqlValue::String(v) => q.bind(v),
                    other => unreachable!("the ledger binds text and integers: {other:?}"),
                };
            }
            let moved = q.execute(&mut *tx).await?.rows_affected();
            ledger::fenced(moved)?;
            let r = tx.commit().await;
            self.commit_outcome(k, n, r).await
        }
        .await;
        let finished = conn.finish().await;
        result?;
        finished?;
        Ok(())
    }

    #[cfg(not(feature = "sqlite"))]
    async fn rebuild_unit(&self, _k: (&str, &str), _u: &Unit, _n: i64) -> Result<(), RunError> {
        Err(MigrateError::Validation("a rebuild unit is SQLite only".into()).into())
    }

    /// The per-database switch (9.2) for an adopt checkpoint.
    async fn adopt(
        &mut self,
        f: &Loaded,
        state: State,
        memo: &mut HashMemo,
    ) -> Result<State, RunError> {
        if f.file.base.is_none() {
            return self.squash_checkpoint(f, state, memo).await;
        }
        let mut after = state.clone();
        apply_file(&mut after, &f.file, &f.at, &self.ctx())?;
        let doc = f.file.state.clone().unwrap_or_default();
        let checkpoint = State::from_doc(doc.clone());
        let legacy = legacy_applied(self.pool, self.opts).await?;
        let k = key(&f.file);
        let hashes = (state.hash(memo), after.hash(memo));
        // Checked before any write too (`refuse_behind`); again under the lock.
        let case = adopt_case(self.pool, self.place(), f, &legacy, self.opts).await?;
        if let AdoptCase::Switch(diff) = case {
            // Names v1 left to the backend become the checkpoint's: the only
            // DDL the switch runs, one unit per object.
            let renames = super::probe::renames(self.pool, &checkpoint, self.place()).await?;
            let units: Vec<Unit> = renames
                .iter()
                .filter_map(|r| render::rename_unit(self.b, r))
                .collect();
            if self.opts.dry_run {
                self.plan(&f.file.id, &units);
                return Ok(after);
            }
            self.ledger
                .insert(
                    self.pool,
                    k,
                    &f.checksum,
                    &f.body,
                    RowState::Running,
                    &units,
                    self.run_id,
                    (&hashes.0, Some(&hashes.1)),
                    true,
                )
                .await?;
            if !diff.is_empty() {
                let reason = self.opts.accept_drift.as_deref();
                self.ledger
                    .event(
                        self.pool,
                        "drift_accepted",
                        k,
                        Some(&f.checksum),
                        self.run_id,
                        reason,
                    )
                    .await?;
            }
            for r in &renames {
                let what = format!("{} -> {}", r.old, renamed_name(&r.to));
                self.ledger
                    .event(
                        self.pool,
                        "renamed",
                        k,
                        Some(&f.checksum),
                        self.run_id,
                        Some(&what),
                    )
                    .await?;
            }
            self.ledger
                .event(
                    self.pool,
                    "adopted",
                    k,
                    Some(&f.checksum),
                    self.run_id,
                    None,
                )
                .await?;
            migrate::boxed(|| self.finish(f, &units, 0)).await?;
            return Ok(after);
        }
        // Fresh: create the checkpoint's tables as it holds them, FK targets first.
        let mut externs = state.clone();
        externs.externs.extend(checkpoint.externs.clone());
        let order = fk_order(&checkpoint, &externs, &f.at)?;
        let units = render::render_install(&externs, &order, &f.at, self.b, self.place())?;
        if self.opts.dry_run {
            self.plan(&f.file.id, &units);
            return Ok(after);
        }
        self.ledger
            .insert(
                self.pool,
                k,
                &f.checksum,
                &f.body,
                RowState::Running,
                &units,
                self.run_id,
                (&hashes.0, Some(&hashes.1)),
                true,
            )
            .await?;
        migrate::boxed(|| self.finish(f, &units, 0)).await?;
        Ok(after)
    }

    /// A squash checkpoint (9.6): a database that applied every replaced
    /// id records it with no SQL; a fresh one installs its state and runs
    /// its kept data ops; a partial set is refused with the missing ids.
    async fn squash_checkpoint(
        &mut self,
        f: &Loaded,
        state: State,
        memo: &mut HashMemo,
    ) -> Result<State, RunError> {
        let mut after = state.clone();
        apply_file(&mut after, &f.file, &f.at, &self.ctx())?;
        let rows = self.ledger.rows(self.pool).await?;
        let done = ran_ids(rows.iter(), &f.file.app)?;
        let missing: Vec<&str> = f
            .file
            .replaces
            .iter()
            .map(String::as_str)
            .filter(|id| !done.contains(*id))
            .collect();
        let k = key(&f.file);
        let hashes = (state.hash(memo), after.hash(memo));
        let units = if missing.is_empty() {
            Vec::new()
        } else if missing.len() < f.file.replaces.len() {
            return Err(refused(
                Code::Behind,
                &f.at,
                format!(
                    "this database ran part of what `{}:{}` replaces; missing {}. This release \
                     runs them only as that checkpoint: migrate with the last release of your \
                     app from before `{}` was added (it runs them one by one), then deploy this \
                     one",
                    f.file.app,
                    f.file.id,
                    missing.join(", "),
                    f.file.id
                ),
            ));
        } else {
            let checkpoint = State::from_doc(f.file.state.clone().unwrap_or_default());
            // Checked before any write too (`refuse_behind`); again under the lock.
            refuse_unowned(self.pool, self.place(), f, &checkpoint).await?;
            let mut externs = state.clone();
            externs.externs.extend(checkpoint.externs.clone());
            let order = fk_order(&checkpoint, &externs, &f.at)?;
            let as_file = |operations| File {
                kind: Kind::Migration,
                replaces: Vec::new(),
                state: None,
                operations,
                ..f.file.clone()
            };
            // Extensions first: a table may use their types.
            let exts = as_file(f.file.extension_ops());
            let (mut units, _) =
                render_plan(&after, &exts, &f.at, &self.ctx(), self.b, self.place())?;
            let install = render::render_install(&externs, &order, &f.at, self.b, self.place())?;
            // The other kept ops run on the installed state, as a fresh file would.
            let rest: Vec<_> = f
                .file
                .operations
                .iter()
                .filter(|e| !matches!(e.op, Op::CreateExtension { .. }))
                .cloned()
                .collect();
            let (more, _) = render_plan(
                &after,
                &as_file(rest),
                &f.at,
                &self.ctx(),
                self.b,
                self.place(),
            )?;
            for part in [install, more] {
                let base = units.len();
                units.extend(part.into_iter().map(|mut u| {
                    u.op += base;
                    u.last = None;
                    u
                }));
            }
            units
        };
        if self.opts.dry_run {
            self.plan(&f.file.id, &units);
            return Ok(after);
        }
        self.ledger
            .insert(
                self.pool,
                k,
                &f.checksum,
                &f.body,
                RowState::Running,
                &units,
                self.run_id,
                (&hashes.0, Some(&hashes.1)),
                true,
            )
            .await?;
        let kind = if missing.is_empty() {
            "checkpointed"
        } else {
            "installed"
        };
        self.ledger
            .event(self.pool, kind, k, Some(&f.checksum), self.run_id, None)
            .await?;
        migrate::boxed(|| self.finish(f, &units, 0)).await?;
        Ok(after)
    }

    /// Plan every rollback first (each inverse and blocker), then run them,
    /// newest first: a blocker anywhere runs zero statements, and every
    /// blocker is printed (7.1).
    #[allow(clippy::too_many_lines)]
    /// The ids rolled back, and why a planned stop ended it early.
    async fn downgrade(
        &mut self,
        back: Back<'_>,
        project: &Project,
        rows: &[Row],
    ) -> Result<(Vec<String>, Option<String>), RunError> {
        // Applied rows, and a partial one: its forward work in effect rolls back (7.6).
        let applied: Vec<&Row> = rows
            .iter()
            .filter(|r| r.state != RowState::RollingBack)
            .collect();
        let mut hist = History::read(applied)?;
        // A half-finished rollback finishes first and counts as a step.
        let resuming = rows.len() - hist.len();
        // The chosen positions, newest first.
        let chosen: Vec<usize> = match back {
            Back::Steps(n) => hist.last_steps(n.saturating_sub(resuming)),
            Back::To(to) => {
                let pos = hist.position(to)?.ok_or_else(|| {
                    refused(Code::State, to, format!("`{to}` is not applied here"))
                })?;
                let set = hist.descendants(pos);
                let others: Vec<String> = set
                    .iter()
                    .filter(|&&i| hist.rows[i].app != hist.rows[pos].app)
                    .map(|&i| format!("{}:{}", hist.rows[i].app, hist.rows[i].id))
                    .collect();
                if !others.is_empty() && !self.opts.cascade {
                    return Err(refused(
                        Code::Blocked,
                        to,
                        format!(
                            "migrations in other apps depend on `{to}`: {}; pass --cascade to \
                             roll them back too",
                            others.join(", ")
                        ),
                    ));
                }
                set.into_iter().rev().collect()
            }
        };
        // What each chosen row has in effect: its whole body, or a partial
        // row's prefix.
        for &idx in &chosen {
            let at = format!("ledger:{}:{}", hist.rows[idx].app, hist.rows[idx].id);
            let before = hist.state_before(idx, &self.ctx())?;
            hist.bodies[idx] = self
                .in_effect(hist.rows[idx], hist.bodies[idx].clone(), &before, &at)
                .await?;
        }
        // Static blockers (7.1 step 5): all of them, not the first.
        let mut blockers: Vec<RunError> = Vec::new();
        let mut misses = Vec::new();
        for &idx in &chosen {
            if hist.bodies[idx].kind != Kind::Checkpoint {
                misses.extend(data::misses(&hist.bodies[idx], self.b, true));
            }
        }
        if let Err(e) = data::refuse_misses(&misses, "rollback plan") {
            blockers.push(e.into());
        }
        let allow = Allow {
            data_loss: self.opts.accept_data_loss,
        };
        let mut plan: Vec<(&Row, Vec<Unit>)> = Vec::new();
        let mut in_effect_ops: Vec<usize> = Vec::new();
        // Each reverse file, the forward op of each of its ops, its plan
        // entry, and the state it starts from.
        let mut downs: Vec<(File, Vec<usize>, usize, State)> = Vec::new();
        for &idx in &chosen {
            let row = hist.rows[idx];
            let at = format!("ledger:{}:{}", row.app, row.id);
            let file = hist.bodies[idx].clone();
            if file.kind == Kind::Checkpoint {
                // A marker over replaced files still on disk only goes (7.7).
                let kept = file
                    .replaces
                    .iter()
                    .all(|r| project.kept.contains_key(&(file.app.clone(), r.clone())));
                if hist.is_marker(idx) && kept {
                    plan.push((row, Vec::new()));
                    in_effect_ops.push(0);
                    continue;
                }
                blockers.push(floor(row, &file, hist.is_marker(idx)));
                continue;
            }
            // State before it: the stored bodies before it, in plan order.
            let state = hist.state_before(idx, &self.ctx())?;
            let (down, of) = match self.down_file(&file, &state, &at, allow) {
                Ok(d) => d,
                Err(e) if blocker(&e) => {
                    blockers.push(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let mut after = state.clone();
            apply_file(&mut after, &file, &at, &self.ctx())?;
            let (mut units, _) =
                render_plan(&after, &down, &at, &self.ctx(), self.b, self.place())?;
            // A batched reverse walks down the progress its forward unit
            // left; an undo restore reads that unit's undo rows. Only those
            // read the forward plan.
            let reads_fwd = |u: &Unit| u.batch.is_some() || u.step.as_ref().is_some_and(|s| s.undo);
            let fwd = if units.iter().any(reads_fwd) {
                row.units()?
            } else {
                Vec::new()
            };
            for u in &mut units {
                let fwd_op = of[u.op];
                if let Some(bp) = u.batch.as_mut() {
                    bp.down_of = fwd.iter().position(|f| f.op == fwd_op && f.batch.is_some());
                }
                if let Some(sr) = u.step.as_mut().filter(|s| s.undo) {
                    sr.undo_of = fwd.iter().position(|f| f.op == fwd_op && f.step.is_some());
                }
                // From here on a reverse unit names the forward op it undoes.
                u.renumber(|op| of[op]);
            }
            downs.push((down, of, plan.len(), after));
            plan.push((row, units));
            in_effect_ops.push(file.operations.len());
        }
        // Data probes before any statement (7.1 step 6): every hit is a
        // blocker; a probe an earlier reverse data step may fix runs after it.
        let mut hits = Vec::new();
        let mut late: Vec<Vec<Late>> = vec![Vec::new(); plan.len()];
        if !downs.is_empty() {
            let now = hist.state_before(hist.len(), &self.ctx())?;
            let ops: Vec<&OpEnvelope> = downs.iter().flat_map(|d| &d.0.operations).collect();
            // Each op's plan entry, forward op, reverse file and place in it.
            let at: Vec<(usize, usize, usize, usize)> = downs
                .iter()
                .enumerate()
                .flat_map(|(d, (_, of, p, _))| {
                    of.iter().enumerate().map(move |(k, &o)| (*p, o, d, k))
                })
                .collect();
            let planned = preflight::checkable(&ops, &now);
            let probe_at = preflight::places(&planned.now, self.place(), &now)
                .map_err(|e| refused(Code::AliasRule, "rollback plan", e.to_string()))?;
            hits = preflight::probe(self.pool, &planned.now, &probe_at).await?;
            blockers.extend(
                planned
                    .stuck
                    .into_iter()
                    .map(|why| refused(Code::Blocked, "rollback plan", why)),
            );
            for (i, need) in planned.later {
                let (p, fwd, d, k) = at[i];
                // A late probe reads its tables where they are when it runs:
                // after the reverse ops before it (a rename, a move).
                let (down, _, _, after) = &downs[d];
                let mut st = after.clone();
                let mut created = Created::default();
                for (j, env) in down.operations[..k].iter().enumerate() {
                    let op_at = format!("rollback plan#/operations/{j}");
                    apply(&mut st, &env.op, &op_at, &self.ctx(), &mut created)?;
                }
                let places = preflight::places(slice::from_ref(&need), self.place(), &st)
                    .map_err(|e| refused(Code::AliasRule, "rollback plan", e.to_string()))?;
                late[p].push((fwd, need, places));
            }
        }
        if blockers.len() == 1 && hits.is_empty() {
            return Err(blockers.remove(0));
        }
        if !blockers.is_empty() || !hits.is_empty() {
            let list: Vec<String> =
                blockers
                    .iter()
                    .map(ToString::to_string)
                    .chain(hits.iter().map(|h| {
                        format!("the rows do not fit the schema the rollback restores: {h}")
                    }))
                    .map(|l| format!("  - {l}"))
                    .collect();
            return Err(refused(
                Code::Blocked,
                "rollback plan",
                format!(
                    "{} blocker(s); nothing ran:\n{}",
                    list.len(),
                    list.join("\n")
                ),
            ));
        }
        // `--plan`: every blocker above was checked; nothing runs.
        if self.opts.dry_run {
            for row in rows.iter().filter(|r| r.state == RowState::RollingBack) {
                self.plan(&row.id, &row.units()?);
            }
            for (row, units) in &plan {
                self.plan(&row.id, units);
            }
            return Ok((Vec::new(), None));
        }
        let mut done = Vec::new();
        let before_half = hist.state_before(hist.len(), &self.ctx())?;
        // A half-finished rollback finishes first, from its frozen plan.
        for row in rows.iter().filter(|r| r.state == RowState::RollingBack) {
            let units = row.units()?;
            let left = self.left_by_old_plan(row, &units, &before_half).await?;
            match self.finish_rollback(row, &units, None, &[]).await {
                Err(RunError::Stopped(why)) => return Ok((done, Some(why))),
                r => r?,
            }
            if let Some(left) = left {
                tracing::warn!(target: "rustango::migrate", "{left}");
                self.warnings.push(left);
            }
            done.push(row.id.clone());
        }
        for (((row, units), ops), late) in plan.into_iter().zip(in_effect_ops).zip(late) {
            let k = (row.app.as_str(), row.id.as_str());
            // How many forward ops were in effect: `--resume-forward` needs it.
            // Written first, so a rolling_back row never meets an older count.
            self.ledger
                .event(
                    self.pool,
                    ROLLBACK_BEGAN,
                    k,
                    Some(&row.checksum),
                    self.run_id,
                    Some(&ops.to_string()),
                )
                .await?;
            #[cfg(test)]
            if matches!(self.opts.crash, Some(Crash::BeforeRollbackBegins)) {
                return Err(RunError::Db(MigrateError::Validation("crash".into())));
            }
            self.ledger
                .begin_rollback(self.pool, k, &row.run_id, self.run_id, &units)
                .await?;
            let mine = Row {
                run_id: self.run_id.to_owned(),
                pos: -1,
                started_unit: None,
                ..row.clone()
            };
            match migrate::boxed(|| self.finish_rollback(&mine, &units, Some(0), &late)).await {
                Err(RunError::Stopped(why)) => return Ok((done, Some(why))),
                r => r?,
            }
            done.push(row.id.clone());
        }
        Ok((done, None))
    }

    /// [`Self::roll_units`]; a planned stop leaves the row `rolling_back`,
    /// resumed by the next rollback, and its event says why.
    async fn finish_rollback(
        &mut self,
        row: &Row,
        units: &[Unit],
        from: Option<usize>,
        late: &[Late],
    ) -> Result<(), RunError> {
        let r = self.roll_units(row, units, from, late).await;
        if let Err(RunError::Stopped(why)) = &r {
            self.ledger
                .event(
                    self.pool,
                    "stopped",
                    (&row.app, &row.id),
                    None,
                    self.run_id,
                    Some(why),
                )
                .await?;
        }
        r
    }

    /// Run a rollback's units from `from`, or, for a cut-off one, from where
    /// its probe says, then drop its row. Each `late` need is probed right
    /// before the first reverse unit of its forward op.
    async fn roll_units(
        &mut self,
        row: &Row,
        units: &[Unit],
        from: Option<usize>,
        late: &[Late],
    ) -> Result<(), RunError> {
        let k = (row.app.as_str(), row.id.as_str());
        let at = match from {
            Some(n) => ResumeAt::Unit(n),
            None => {
                let at = format!("ledger:{}:{}", row.app, row.id);
                self.resume_point(row, units, &at).await?
            }
        };
        if row.run_id != self.run_id {
            self.ledger
                .claim(self.pool, k, &row.run_id, self.run_id)
                .await?;
        }
        let mut from = self.take_resume(k, at).await?;
        let mut probes: Vec<(usize, &Need, &ProbeAt)> = late
            .iter()
            // Reverse units run newest op first: an op's units start at the
            // first unit of it or of an older op (none: after the last).
            .map(|(op, n, at)| {
                (
                    units
                        .iter()
                        .position(|u| u.span().map_or(u.op, |(lo, _)| lo) <= *op)
                        .unwrap_or(units.len()),
                    n,
                    at,
                )
            })
            .filter(|(p, _, _)| *p >= from)
            .collect();
        probes.sort_by_key(|(p, _, _)| *p);
        for (p, need, at) in probes {
            self.run_units(k, &units[..p], from).await?;
            from = p;
            let hits = preflight::probe(self.pool, slice::from_ref(need), at).await?;
            if let Some(h) = hits.first() {
                return Err(refused(
                    Code::Blocked,
                    &format!("ledger:{}:{}", row.app, row.id),
                    format!(
                        "the rows do not fit the schema the rollback restores, after its data \
                         step: {h}; fix them, then run the rollback again"
                    ),
                ));
            }
        }
        migrate::boxed(|| self.run_units(k, units, from)).await?;
        self.forget(k, &row.checksum).await
    }

    /// Drop a rolled-back row with its progress, undo rows and event, all
    /// or nothing: a crash leaves the row, so no orphan undo row outlives it.
    async fn forget(&self, k: (&str, &str), checksum: &str) -> Result<(), RunError> {
        let stmts = self
            .ledger
            .remove_stmts(self.pool, k, self.run_id, checksum)
            .await?;
        let mut conn = self.pool.acquire().await?;
        let mut tx = conn.begin_write().await?;
        for (sql, binds, fenced) in stmts {
            let n = raw_execute_tx(&sql, binds, &mut tx).await?;
            if fenced {
                ledger::fenced(n)?;
                #[cfg(test)]
                if self.opts.crash == Some(Crash::MidForget) {
                    return Err(RunError::Db(MigrateError::Validation("crash".into())));
                }
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// The inverse of `file`'s ops, newest first, and for each reverse op the
    /// index of the forward op it undoes.
    fn down_file(
        &self,
        file: &File,
        before: &State,
        at: &str,
        allow: Allow,
    ) -> Result<(File, Vec<usize>), RunError> {
        let mut states = vec![before.clone()];
        let mut created = Created::default();
        for (i, env) in file.operations.iter().enumerate() {
            let mut next = states.last().expect("seeded").clone();
            apply(
                &mut next,
                &env.op,
                &format!("{at}#/operations/{i}"),
                &self.ctx(),
                &mut created,
            )?;
            states.push(next);
        }
        let mut ops = Vec::new();
        let mut of = Vec::new();
        for (i, env) in file.operations.iter().enumerate().rev() {
            let op_at = format!("{at}#/operations/{i}");
            // A drop that an earlier data op `restores` runs its reverse
            // down after the re-add: no data is lost (7.5).
            let allow = Allow {
                data_loss: allow.data_loss || restored(&file.operations[..i], &env.op),
            };
            for op in invert(
                &env.op,
                &states[i + 1],
                allow,
                &op_at,
                (&file.app, &file.id),
            )? {
                // A raw op keeps its unit kind on the way down.
                let tx = if matches!(op, Op::RawSql { .. }) {
                    env.tx
                } else {
                    None
                };
                ops.push(OpEnvelope {
                    op,
                    tx,
                    allow: Vec::new(),
                });
                of.push(i);
            }
        }
        Ok((
            File {
                operations: ops,
                ..file.clone()
            },
            of,
        ))
    }

    /// The ops unit `n` of a stored forward plan covers. A plan older than
    /// 0.99 does not say: the same plan rendered again does, or it is refused.
    fn forward_span(
        &self,
        units: &[Unit],
        n: usize,
        file: &File,
        before: &State,
        at: &str,
    ) -> Result<(usize, usize), RunError> {
        if let Some(span) = units[n].span() {
            return Ok(span);
        }
        // MySQL never merged units.
        if self.b == Backend::Mysql {
            return Ok((units[n].op, units[n].op));
        }
        render_plan(before, file, at, &self.ctx(), self.b, self.place())
            .ok()
            .and_then(|(now, _)| render::with_spans(units, &now)?.get(n)?.span())
            .ok_or_else(|| {
                refused(
                    Code::State,
                    at,
                    "the run stopped part way, and its stored plan does not say which ops are \
                     done: run `manage dbmigrate apply` to finish it, then roll back",
                )
            })
    }

    /// What `row` has in effect: an applied row its whole body; a partial
    /// one the ops its committed units cover, plus a batched op whose
    /// batches began. A cut inside any other multi-unit op is refused.
    async fn in_effect(
        &self,
        row: &Row,
        file: File,
        before: &State,
        at: &str,
    ) -> Result<File, RunError> {
        if row.known_state()? == RowState::Applied {
            return Ok(file);
        }
        if row.started_unit.is_some() {
            return Err(refused(
                Code::State,
                at,
                "an autocommit unit was cut off: run `manage dbmigrate apply` to settle it, then \
                 roll back",
            ));
        }
        let units = &row.units()?;
        let done = usize::try_from(row.pos + 1).unwrap_or(0);
        if done >= units.len() {
            return Ok(file);
        }
        let ran = done
            .checked_sub(1)
            .map(|last| self.forward_span(units, last, &file, before, at));
        let last = ran.transpose()?.map(|(_, hi)| hi);
        let mut ops = last.map_or(0, |hi| hi + 1);
        if let Some(next) = units.get(done) {
            let begun = next.batch.is_some() && {
                let mut conn = self.pool.acquire().await?;
                let mut tx = conn.begin().await?;
                let got = self
                    .ledger
                    .progress_tx(&mut tx, (&row.app, &row.id), done)
                    .await?;
                let _ = tx.rollback().await;
                got.is_some_and(|(_, _, batches)| batches > 0)
            };
            if begun {
                // An unranged down would undo rows the forward never reached.
                if let Some(Op::DataSql {
                    id,
                    down: DataDown::Sql(d),
                    ..
                }) = file.operations.get(next.op).map(|e| &e.op)
                {
                    if d.get(self.b)
                        .is_some_and(|t| !t.0.contains("{{batch_range}}"))
                    {
                        return Err(refused(
                            Code::Blocked,
                            at,
                            format!(
                                "data_sql `{id}` stopped part way and its `down` has no \
                                 `{{{{batch_range}}}}`: it would undo rows the forward never \
                                 reached. Run `manage dbmigrate apply` to finish it, then roll \
                                 back"
                            ),
                        ));
                    }
                }
                ops = next.op + 1;
            } else if last == Some(next.op) {
                return Err(refused(
                    Code::State,
                    at,
                    format!(
                        "the run stopped inside op {} (unit {done} of its units): run `manage \
                         dbmigrate apply` to finish it, then roll back",
                        next.op
                    ),
                ));
            }
        }
        Ok(File {
            operations: file.operations[..ops.min(file.operations.len())].to_vec(),
            ..file
        })
    }
}

/// Why a rollback stops at a checkpoint (7.7): the switch point, or a
/// squash checkpoint whose replaced files are gone.
fn floor(row: &Row, file: &File, marker: bool) -> RunError {
    let at = format!("ledger:{}:{}", row.app, row.id);
    refused(
        Code::Floor,
        &at,
        match &file.base {
            Some(base) => format!(
                "v2 rollback stops at the switch point (`{}:{}`, from v1 `{}`)",
                row.app, row.id, base.legacy
            ),
            None if marker => format!(
                "v2 rollback stops at the squash checkpoint: squashed at `{}:{}`; its replaced \
                 files were pruned, so the rows they ran cannot be rolled back with this release",
                row.app, row.id
            ),
            None => format!(
                "v2 rollback stops at the squash checkpoint: squashed at `{}:{}`",
                row.app, row.id
            ),
        },
    )
}

/// Whether a rollback plan error is a blocker, listed with the others.
fn blocker(e: &RunError) -> bool {
    matches!(
        e.code(),
        Some(Code::Blocked | Code::Floor | Code::NotEnabled | Code::Unresolved)
    )
}

/// The class of an error, for the ledger: never driver text or row values.
pub(crate) fn error_class(e: &RunError) -> &'static str {
    match e {
        RunError::Load(l) => l.code.as_str(),
        RunError::Db(e) => db_class(e),
        RunError::Stopped(_) => "stopped",
    }
}

fn db_class(e: &MigrateError) -> &'static str {
    match e {
        MigrateError::Context { source, .. } => db_class(source),
        MigrateError::Driver(_) | MigrateError::Exec(_) => "driver",
        MigrateError::Validation(_) | MigrateError::V2 { .. } | MigrateError::Stopped(_) => {
            "refused"
        }
        MigrateError::DataStep(_) => "step",
        _ => "other",
    }
}

/// `state`'s tables, FK targets first; a target in `present` (the state
/// the install builds on, other apps' tables and externs) exists already.
///
/// # Errors
/// FKs among the tables that form a cycle.
pub(crate) fn fk_order<'s>(
    state: &'s State,
    present: &State,
    at: &str,
) -> Result<Vec<&'s TableState>, RunError> {
    let sorted = state::fk_sorted(state.tables.values().map(|t| &**t).collect(), |t| {
        state.externs.contains_key(t)
            || present.tables.contains_key(t)
            || present.externs.contains_key(t)
    });
    if sorted.iter().any(|(_, cycle)| *cycle) {
        return Err(refused(
            Code::NotEnabled,
            at,
            "the checkpoint's FKs form a cycle; a fresh install of it is not enabled yet",
        ));
    }
    Ok(sorted.into_iter().map(|(t, _)| t).collect())
}

#[cfg(test)]
#[path = "run_live_tests.rs"]
pub(crate) mod live_tests;

/// Whether `op` changes only `table.column`: an `alter_column` of it, or a
/// data step that writes nothing else.
fn only_touches(op: &Op, table: &str, column: &str) -> bool {
    let own = format!("{table}.{column}");
    match op {
        Op::AlterColumn {
            table: t,
            column: c,
            ..
        } => t == table && c == column,
        Op::DataSql { tables, .. } => {
            !tables.write.is_empty() && tables.write.iter().all(|w| *w == own)
        }
        _ => false,
    }
}
