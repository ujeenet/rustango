//! The v2 ledger (6.2) and its events table. The ledger tables are v2
//! tables themselves: their DDL comes from the renderer, so the column
//! types follow the one type mapping.

use super::render::{create_table_sql_for, Unit};
use super::state::{ColumnDef, TableState, Target};
use crate::core::{framework_table, SqlValue};
use crate::migrate::MigrateError;
#[cfg(feature = "tenancy")]
use crate::sql::{raw_execute_on, raw_query_on, PoolConn};
use crate::sql::{raw_execute_pool, raw_query_pool, DialectKind, Pool};

/// Where a migration stands in the ledger. Pending = no row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowState {
    Running,
    Applied,
    Failed,
    RollingBack,
}

impl RowState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Applied => "applied",
            Self::Failed => "failed",
            Self::RollingBack => "rolling_back",
        }
    }
}

/// A row's state as read. Stored format: additive; a state a newer release
/// added stays raw, so it is never taken for one this release acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadState {
    Known(RowState),
    Newer(String),
}

impl ReadState {
    fn parse(s: &str) -> Self {
        Self::Known(match s {
            "running" | "partial" => RowState::Running,
            "applied" => RowState::Applied,
            "failed" => RowState::Failed,
            "rolling_back" => RowState::RollingBack,
            other => return Self::Newer(other.to_owned()),
        })
    }
}

impl PartialEq<RowState> for ReadState {
    fn eq(&self, other: &RowState) -> bool {
        matches!(self, Self::Known(s) if s == other)
    }
}

/// Stamped with each plan a row gets: the release that wrote the plan,
/// which an older release that cannot read it names.
const ENGINE: &str = env!("CARGO_PKG_VERSION");

/// One ledger row, as the runner reads it.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub(crate) app: String,
    pub(crate) id: String,
    pub(crate) checksum: String,
    pub(crate) applied_body: String,
    pub(crate) state: ReadState,
    /// Undecoded: only resume and rollback read it ([`Row::units`]).
    pub(crate) unit_plan: Stored,
    pub(crate) pos: i64,
    pub(crate) started_unit: Option<i64>,
    pub(crate) run_id: String,
    /// Why the row failed (class only); `stopped` for a planned stop.
    pub(crate) error_class: Option<String>,
    /// The DDL session of `started_unit`, reaped before its probe (6.5);
    /// undecoded like the plan ([`Row::ddl_session`]).
    pub(crate) session: Option<Stored>,
    /// The release that wrote the row's plan; a takeover or state change
    /// keeps it, so a plan is refused only by a release older than its writer.
    pub(crate) engine_version: String,
}

/// `(major, minor)` of a release version; `None` when it does not parse,
/// which never counts as newer.
fn minor_of(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.split('.').map(str::parse::<u64>);
    Some((parts.next()?.ok()?, parts.next()?.ok()?))
}

/// A row's JSON column as stored: an older release reads past what a
/// newer one wrote, and only fails where it must decode it.
#[derive(Debug, Clone)]
pub(crate) struct Stored(String);

impl Stored {
    /// The JSON of `units`, as the ledger stores a plan.
    #[cfg(test)]
    pub(crate) fn plan(units: &[Unit]) -> Self {
        Self(serde_json::to_string(units).expect("a plan serializes"))
    }
}

impl Row {
    /// The frozen unit plan.
    ///
    /// # Errors
    /// A plan a newer release wrote, naming that release. A newer minor
    /// release is refused even when the plan decodes: its additive fields
    /// (a probe's schema) would be dropped silently.
    pub(crate) fn units(&self) -> Result<Vec<Unit>, MigrateError> {
        if minor_of(&self.engine_version) > minor_of(ENGINE) {
            return Err(self.newer("plan"));
        }
        self.decode("plan", &self.unit_plan)
    }

    /// The DDL session of `started_unit`, if one was recorded.
    ///
    /// # Errors
    /// A session a newer release wrote, naming that release.
    pub(crate) fn ddl_session(&self) -> Result<Option<super::session::Session>, MigrateError> {
        self.session
            .as_ref()
            .map(|s| self.decode("DDL session", s))
            .transpose()
    }

    /// The state, for a step that acts on the row (resume, rollback, prune).
    ///
    /// # Errors
    /// A state a newer release wrote, naming that release.
    pub(crate) fn known_state(&self) -> Result<RowState, MigrateError> {
        match &self.state {
            ReadState::Known(s) => Ok(*s),
            ReadState::Newer(raw) => Err(self.newer(&format!("state `{raw}`"))),
        }
    }

    fn decode<T: serde::de::DeserializeOwned>(
        &self,
        what: &str,
        json: &Stored,
    ) -> Result<T, MigrateError> {
        serde_json::from_str(&json.0).map_err(|e| self.newer(&format!("{what} ({e})")))
    }

    /// The refusal for a part of this row only a newer release reads.
    pub(crate) fn newer(&self, what: &str) -> MigrateError {
        // `engine_version` names the plan's writer, not the state's.
        let by = if what.starts_with("plan") {
            format!("was written by rustango {}, which", self.engine_version)
        } else {
            format!(
                "comes from a newer release (its plan was written by rustango {}), which",
                self.engine_version
            )
        };
        MigrateError::Validation(format!(
            "the ledger's {what} of `{}:{}` {by} rustango {ENGINE} cannot read; upgrade \
             rustango to resume, roll back or prune over this migration",
            self.app, self.id,
        ))
    }
}

/// A ledger row's key, checksum and state ([`Ledger::applied`]).
#[derive(Debug, Clone)]
pub(crate) struct Brief {
    pub(crate) app: String,
    pub(crate) id: String,
    pub(crate) checksum: String,
    pub(crate) state: ReadState,
}

/// Which way a batched unit walks its key range (6.2 `direction`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Walk {
    Up,
    Down,
}

/// The ledger's table names, from the configured base.
#[derive(Debug, Clone)]
pub(crate) struct Ledger {
    pub(crate) table: String,
    pub(crate) events: String,
    /// Batch progress per `(app, id, op_index)` (6.2).
    pub(crate) progress: String,
    /// Undo rows of data steps that capture them (7.4).
    pub(crate) undo: String,
}

impl Ledger {
    /// The default ledger: `__rustango_migrations_v2` and `_v2_events`.
    pub(crate) fn default_names() -> Self {
        Self::for_base(crate::migrate::LEDGER_TABLE)
    }

    /// The v2 ledger of the v1 ledger name `base`: one per app sharing a database.
    pub(crate) fn for_base(base: &str) -> Self {
        let table = crate::migrate::v2_ledger(base);
        Self {
            events: format!("{table}_events"),
            progress: format!("{table}_progress"),
            undo: format!("{table}_undo"),
            table,
        }
    }

    /// Refuse names past the 63-byte identifier limit.
    pub(crate) fn refuse_long(&self) -> Result<(), MigrateError> {
        crate::migrate::runner::refuse_long_ledger(
            &self.table,
            &[&self.table, &self.events, &self.progress, &self.undo],
        )
    }

    /// The ledger `opts` names, else the default.
    /// The framework system chain's ledger (design item 23), one per database.
    pub(crate) fn system() -> Self {
        let table = SYSTEM_LEDGER.to_owned();
        Self {
            events: format!("{table}_events"),
            progress: format!("{table}_progress"),
            undo: format!("{table}_undo"),
            table,
        }
    }

    pub(crate) fn of(opts: &super::run::Options) -> Self {
        opts.ledger
            .as_deref()
            .map_or_else(Self::default_names, Self::for_base)
    }
}

/// The system chain's v2 ledger table.
pub(crate) const SYSTEM_LEDGER: &str = framework_table("__rustango_system_v2");

/// The event written with the delete of a rolled-back row.
const ROLLED_BACK: &str = "rolled_back";

fn col(name: &str, ty: &str, nullable: bool, max_length: Option<u32>) -> ColumnDef {
    ColumnDef {
        portable_default: None,
        column: name.into(),
        ty: ty.into(),
        nullable,
        max_length,
        primary_key: false,
        auto: false,
        default: None,
        generated_as: None,
        comment: None,
        case_insensitive: false,
        sealed: false,
    }
}

fn table(name: &str, columns: Vec<ColumnDef>) -> TableState {
    TableState {
        name: name.into(),
        scope: Target::Tenant,
        schema: None,
        columns,
        indexes: Vec::new(),
        checks: Vec::new(),
        fks: Vec::new(),
        comment: None,
        pg_pkey: None,
        pg_sequence: None,
    }
}

fn ledger_table(name: &str) -> TableState {
    let mut app = col("app", "string", false, Some(100));
    app.primary_key = true;
    let mut id = col("id", "string", false, Some(200));
    id.primary_key = true;
    let mut adopted = col("adopted_from_legacy", "bool", false, None);
    adopted.default = Some("FALSE".into());
    table(
        name,
        vec![
            app,
            id,
            col("seq", "i64", false, None),
            col("checksum", "string", false, Some(64)),
            col("checksum_alg", "i32", false, None),
            col("applied_body", "string", false, None),
            col("state", "string", false, Some(16)),
            col("unit_plan", "string", false, None),
            col("unit_plan_hash", "string", false, Some(64)),
            col("engine_version", "string", false, Some(32)),
            col("pos", "i64", false, None),
            col("started_unit", "i64", true, None),
            col("session", "string", true, None),
            col("run_id", "string", false, Some(64)),
            col("heartbeat_at", "datetime", true, None),
            col("started_at", "datetime", true, None),
            col("finished_at", "datetime", true, None),
            col("state_before_hash", "string", true, Some(64)),
            col("state_after_hash", "string", true, Some(64)),
            col("step_hashes", "string", true, None),
            col("error_class", "string", true, None),
            col("undo_pruned_at", "datetime", true, None),
            adopted,
        ],
    )
}

fn progress_table(name: &str) -> TableState {
    let mut app = col("app", "string", false, Some(100));
    app.primary_key = true;
    let mut id = col("id", "string", false, Some(200));
    id.primary_key = true;
    let mut op = col("op_index", "i32", false, None);
    op.primary_key = true;
    table(
        name,
        vec![
            app,
            id,
            op,
            // The cursor as JSON, typed by the key's `ty`.
            col("effect_hi", "string", true, None),
            col("done_hi", "string", true, None),
            col("rows_done", "i64", false, None),
            col("batches", "i64", false, None),
            col("direction", "string", false, Some(8)),
            col("overrides", "string", true, None),
            col("updated_at", "datetime", true, None),
        ],
    )
}

fn undo_table(name: &str) -> TableState {
    let mut id = col("id", "i64", false, None);
    id.primary_key = true;
    id.auto = true;
    table(
        name,
        vec![
            id,
            col("app", "string", false, Some(100)),
            col("mig", "string", false, Some(200)),
            col("op_index", "i32", false, None),
            // insert | update | delete
            col("kind", "string", false, Some(8)),
            col("tbl", "string", false, Some(63)),
            col("key_col", "string", false, Some(63)),
            // The key as JSON, decoded by the key column's type.
            col("key_json", "string", false, None),
            col("key_hash", "string", false, Some(64)),
            col("col", "string", true, Some(63)),
            col("old_json", "string", true, None),
            // The written value's canonical hash: the restore skips a row
            // whose value no longer matches (the user edited it).
            col("new_hash", "string", true, Some(64)),
            col("row_json", "string", true, None),
            col("at", "datetime", true, None),
        ],
    )
}

/// The registry's cache of each tenant's migrate state (8.3): one row per
/// tenant, the error class only, never driver text or row values.
#[cfg(feature = "tenancy")]
pub(crate) const TENANT_CACHE: &str = framework_table("__rustango_tenant_migrations__");

#[cfg(feature = "tenancy")]
fn tenant_cache_table() -> TableState {
    let mut slug = col("slug", "string", false, Some(200));
    slug.primary_key = true;
    table(
        TENANT_CACHE,
        vec![
            slug,
            // running | applied | failed | rolled_back
            col("state", "string", false, Some(16)),
            col("head", "string", true, Some(200)),
            col("error_class", "string", true, Some(64)),
            col("run_id", "string", true, Some(64)),
            col("updated_at", "datetime", true, None),
        ],
    )
}

/// One tenant's cached state: `(slug, state, head, error_class)`.
#[cfg(feature = "tenancy")]
pub(crate) type CachedTenant = (String, String, Option<String>, Option<String>);

/// Create the registry cache; once, before tenants run at once.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn cache_ensure(registry: &Pool) -> Result<(), MigrateError> {
    if !crate::migrate::try_table_exists_here(registry, TENANT_CACHE).await? {
        raw_execute_pool(
            &create_table_sql_for(registry.dialect(), &tenant_cache_table()),
            Vec::new(),
            registry,
        )
        .await?;
    }
    Ok(())
}

/// Write `slug`'s cached state, creating the cache on first use.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn cache_put(
    registry: &Pool,
    slug: &str,
    state: &str,
    head: Option<&str>,
    error_class: Option<&str>,
    run_id: &str,
) -> Result<(), MigrateError> {
    cache_ensure(registry).await?;
    let d = registry.dialect();
    let t = d.quote_ident(TENANT_CACHE);
    raw_execute_pool(
        &format!("DELETE FROM {t} WHERE slug = {}", d.placeholder(1)),
        vec![s(slug)],
        registry,
    )
    .await?;
    let opt = |v: Option<&str>| v.map_or(SqlValue::Null, s);
    raw_execute_pool(
        &format!(
            "INSERT INTO {t} (slug, state, head, error_class, run_id, updated_at) \
             VALUES ({}, {}, {}, {}, {}, {})",
            d.placeholder(1),
            d.placeholder(2),
            d.placeholder(3),
            d.placeholder(4),
            d.placeholder(5),
            d.utc_now_sql()
        ),
        vec![s(slug), s(state), opt(head), opt(error_class), s(run_id)],
        registry,
    )
    .await?;
    Ok(())
}

/// `slug`'s cached `(state, run_id)`; `None` before its first run.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn cache_one(
    registry: &Pool,
    slug: &str,
) -> Result<Option<(String, Option<String>)>, MigrateError> {
    if !crate::migrate::try_table_exists_here(registry, TENANT_CACHE).await? {
        return Ok(None);
    }
    let d = registry.dialect();
    let rows: Vec<(String, Option<String>)> = raw_query_pool(
        &format!(
            "SELECT state, run_id FROM {} WHERE slug = {}",
            d.quote_ident(TENANT_CACHE),
            d.placeholder(1)
        ),
        vec![s(slug)],
        registry,
    )
    .await?;
    Ok(rows.into_iter().next())
}

/// Every cached tenant's `(slug, state, run_id)`. `seen` is the caller's note
/// that the cache table is there: a repeated read then looks for it only
/// until it appears, and again after it is dropped.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn cache_runs(
    registry: &Pool,
    seen: &std::sync::atomic::AtomicBool,
) -> Result<Vec<(String, String, Option<String>)>, MigrateError> {
    use std::sync::atomic::Ordering::Relaxed;
    if !seen.load(Relaxed) {
        if !crate::migrate::try_table_exists_here(registry, TENANT_CACHE).await? {
            return Ok(Vec::new());
        }
        seen.store(true, Relaxed);
    }
    let sql = format!(
        "SELECT slug, state, run_id FROM {}",
        registry.dialect().quote_ident(TENANT_CACHE)
    );
    match raw_query_pool(&sql, Vec::new(), registry).await {
        Err(e) if e.is_missing_table() => {
            seen.store(false, Relaxed);
            Ok(Vec::new())
        }
        rows => Ok(rows?),
    }
}

/// Every cached tenant; none before the first fleet run.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn cache_all(registry: &Pool) -> Result<Vec<CachedTenant>, MigrateError> {
    if !crate::migrate::try_table_exists_here(registry, TENANT_CACHE).await? {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT slug, state, head, error_class FROM {} ORDER BY slug",
        registry.dialect().quote_ident(TENANT_CACHE)
    );
    Ok(raw_query_pool(&sql, Vec::new(), registry).await?)
}

/// The registry's fleet run record (8.3): one row per fleet run.
#[cfg(feature = "tenancy")]
pub(crate) const FLEET_RUNS: &str = framework_table("__rustango_fleet_runs__");

#[cfg(feature = "tenancy")]
fn fleet_runs_table() -> TableState {
    let mut id = col("run_id", "string", false, Some(64));
    id.primary_key = true;
    table(
        FLEET_RUNS,
        vec![
            id,
            // up | down
            col("direction", "string", false, Some(8)),
            col("plan_hash", "string", false, Some(64)),
            // running | succeeded | failed | stopped | abandoned | resumed | taken_over
            col("state", "string", false, Some(16)),
            col("heartbeat_at", "datetime", true, None),
            col("started_at", "datetime", true, None),
            col("finished_at", "datetime", true, None),
            // A `down` run's command and per-tenant targets (JSON).
            col("detail", "string", true, None),
        ],
    )
}

/// What a fleet run does.
#[cfg(feature = "tenancy")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FleetRun {
    /// Every tenant, the registry too.
    Up,
    /// One tenant or the registry alone.
    UpPart,
    Down,
}

#[cfg(feature = "tenancy")]
impl FleetRun {
    /// The record's `direction`.
    fn direction(self) -> &'static str {
        match self {
            Self::Up | Self::UpPart => "up",
            Self::Down => "down",
        }
    }
}

/// Open a fleet run record. Called under the fleet lock, so a `running`
/// row is a run that died: the same plan and direction resumes it.
/// Another one is taken over (`taken_over`) once its heartbeat stayed
/// older than `take_over` (6.11), and refuses before that unless `abandon`.
/// A `down` run that did not finish is abandoned: its targets no longer hold.
/// After [`FleetRun::UpPart`] they do, for every other tenant, so it stays.
///
/// # Errors
/// Another plan's unfinished run, or driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn fleet_open(
    registry: &Pool,
    run_id: &str,
    run: FleetRun,
    plan_hash: &str,
    abandon: bool,
    take_over: std::time::Duration,
    detail: Option<&str>,
) -> Result<(), MigrateError> {
    let d = registry.dialect();
    if !crate::migrate::try_table_exists_here(registry, FLEET_RUNS).await? {
        raw_execute_pool(
            &create_table_sql_for(d, &fleet_runs_table()),
            Vec::new(),
            registry,
        )
        .await?;
    }
    let direction = run.direction();
    let t = d.quote_ident(FLEET_RUNS);
    let open: Vec<(String, String, String)> = raw_query_pool(
        &format!(
            "SELECT run_id, direction, plan_hash FROM {t} WHERE state = {}",
            p(registry, 1)
        ),
        vec![s("running")],
        registry,
    )
    .await?;
    for (id, dir, plan) in open {
        let same = dir == direction && plan == plan_hash;
        let to = if same {
            "resumed"
        } else if abandon {
            "abandoned"
        } else {
            match fleet_dead(registry, &id, take_over).await? {
                Ok(()) if run == FleetRun::UpPart && dir == "down" => "failed",
                Ok(()) => "taken_over",
                Err(why) => {
                    return Err(MigrateError::Validation(format!(
                        "fleet run {id} ({dir}, plan {}) did not finish and this one has another \
                         plan; {why}, so it may still run: it is taken over once its heartbeat \
                         is {}s old, or finish it with the release that started it, or pass \
                         --abandon-fleet-run",
                        &plan[..plan.len().min(12)],
                        take_over.as_secs()
                    )))
                }
            }
        };
        tracing::warn!(target: "rustango::migrate", run = %id, by = %run_id, "unfinished fleet run {to}");
        fleet_set(registry, &id, to).await?;
    }
    if run != FleetRun::UpPart {
        raw_execute_pool(
            &format!(
                "UPDATE {t} SET state = {} WHERE direction = {} AND state IN ({}, {})",
                p(registry, 1),
                p(registry, 2),
                p(registry, 3),
                p(registry, 4),
            ),
            vec![s("abandoned"), s("down"), s("failed"), s("stopped")],
            registry,
        )
        .await?;
    }
    let opt = detail.map_or(SqlValue::Null, s);
    raw_execute_pool(
        &format!(
            "INSERT INTO {t} (run_id, direction, plan_hash, state, heartbeat_at, started_at, \
             detail) VALUES ({}, {}, {}, {}, {now}, {now}, {})",
            p(registry, 1),
            p(registry, 2),
            p(registry, 3),
            p(registry, 4),
            p(registry, 5),
            now = d.utc_now_sql()
        ),
        vec![s(run_id), s(direction), s(plan_hash), s("running"), opt],
        registry,
    )
    .await?;
    Ok(())
}

/// The newest `down` run that did not finish (running, failed or
/// stopped): `(run_id, detail)`.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn fleet_open_down(
    registry: &Pool,
) -> Result<Option<(String, Option<String>)>, MigrateError> {
    if !crate::migrate::try_table_exists_here(registry, FLEET_RUNS).await? {
        return Ok(None);
    }
    let rows: Vec<(String, Option<String>)> = raw_query_pool(
        &format!(
            "SELECT run_id, detail FROM {} WHERE direction = {} AND state IN ({}, {}, {}) \
             ORDER BY started_at DESC, run_id DESC",
            registry.dialect().quote_ident(FLEET_RUNS),
            p(registry, 1),
            p(registry, 2),
            p(registry, 3),
            p(registry, 4),
        ),
        vec![s("down"), s("running"), s("failed"), s("stopped")],
        registry,
    )
    .await?;
    Ok(rows.into_iter().next())
}

/// Take an unfinished run up again: `running`, its heartbeat now.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn fleet_reopen(registry: &Pool, run_id: &str) -> Result<(), MigrateError> {
    let d = registry.dialect();
    raw_execute_pool(
        &format!(
            "UPDATE {} SET state = {}, heartbeat_at = {}, finished_at = NULL WHERE run_id = {}",
            d.quote_ident(FLEET_RUNS),
            p(registry, 1),
            d.utc_now_sql(),
            p(registry, 2)
        ),
        vec![s("running"), s(run_id)],
        registry,
    )
    .await?;
    Ok(())
}

/// Abandon an unfinished run another command replaces.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn fleet_abandon(registry: &Pool, run_id: &str) -> Result<(), MigrateError> {
    fleet_set(registry, run_id, "abandoned").await
}

/// A `running` fleet record whose heartbeat is at least `stale` old, by
/// the DB clock: `(run_id, age in seconds)`.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn fleet_stale(
    registry: &Pool,
    stale: std::time::Duration,
) -> Result<Option<(String, i64)>, MigrateError> {
    if !crate::migrate::try_table_exists_here(registry, FLEET_RUNS).await? {
        return Ok(None);
    }
    let rows: Vec<(String, i64)> = raw_query_pool(
        &format!(
            "SELECT run_id, {} FROM {} WHERE state = {} AND heartbeat_at IS NOT NULL",
            heartbeat_age_sql(registry),
            registry.dialect().quote_ident(FLEET_RUNS),
            p(registry, 1),
        ),
        vec![s("running")],
        registry,
    )
    .await?;
    let limit = i64::try_from(stale.as_secs()).unwrap_or(i64::MAX);
    Ok(rows.into_iter().find(|r| r.1 >= limit))
}

/// Whether running fleet record `run_id` is dead: its heartbeat is at
/// least `stale` old and still is one probe later, as a boot waiter
/// confirms a hung holder. One probe, not the waiter's full window, so the
/// takeover ends before a waiter could take the old record for this run's.
/// `Err` says why it may still run; a record with no heartbeat is never dead.
#[cfg(feature = "tenancy")]
async fn fleet_dead(
    registry: &Pool,
    run_id: &str,
    stale: std::time::Duration,
) -> Result<Result<(), String>, MigrateError> {
    let limit = i64::try_from(stale.as_secs()).unwrap_or(i64::MAX);
    let age = || async {
        let rows: Vec<(i64,)> = raw_query_pool(
            &format!(
                "SELECT {} FROM {} WHERE run_id = {} AND state = {} AND heartbeat_at IS NOT NULL",
                heartbeat_age_sql(registry),
                registry.dialect().quote_ident(FLEET_RUNS),
                p(registry, 1),
                p(registry, 2),
            ),
            vec![s(run_id), s("running")],
            registry,
        )
        .await?;
        Ok::<_, MigrateError>(match rows.first() {
            Some(&(a,)) if a >= limit => Ok(()),
            Some(&(a,)) => Err(format!("its heartbeat is {a}s old")),
            None => Err("it has no heartbeat".to_owned()),
        })
    };
    if let Err(why) = age().await? {
        return Ok(Err(why));
    }
    tokio::time::sleep(super::run::stale_watch(stale).0).await;
    age().await
}

/// Seconds since `heartbeat_at`, by the clock the stamps are written with.
fn heartbeat_age_sql(pool: &Pool) -> String {
    age_sql(pool, "heartbeat_at")
}

/// Seconds since the stamp in `column`, by the clock it is written with.
fn age_sql(pool: &Pool, column: &str) -> String {
    let now = pool.dialect().utc_now_sql();
    match pool.dialect().kind() {
        crate::sql::DialectKind::Postgres => {
            format!("CAST(EXTRACT(EPOCH FROM ({now} - {column})) AS BIGINT)")
        }
        crate::sql::DialectKind::Mysql => format!("TIMESTAMPDIFF(SECOND, {column}, {now})"),
        _ => format!("CAST((julianday('now') - julianday({column})) * 86400 AS INTEGER)"),
    }
}

/// Refresh every running fleet record's heartbeat. Only the fleet lock's
/// holder calls it, so a dead run's record is one it resumes or abandons:
/// boot waiters must not take it for a hung holder (6.11).
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn fleet_beat(registry: &Pool) -> Result<(), MigrateError> {
    if !crate::migrate::try_table_exists_here(registry, FLEET_RUNS).await? {
        return Ok(());
    }
    let d = registry.dialect();
    raw_execute_pool(
        &format!(
            "UPDATE {} SET heartbeat_at = {} WHERE state = {}",
            d.quote_ident(FLEET_RUNS),
            d.utc_now_sql(),
            p(registry, 1)
        ),
        vec![s("running")],
        registry,
    )
    .await?;
    Ok(())
}

/// End a fleet run: `succeeded` or `failed`.
///
/// # Errors
/// Driver failures.
#[cfg(feature = "tenancy")]
pub(crate) async fn fleet_close(
    registry: &Pool,
    run_id: &str,
    state: &str,
) -> Result<(), MigrateError> {
    fleet_set(registry, run_id, state).await
}

#[cfg(feature = "tenancy")]
async fn fleet_set(registry: &Pool, run_id: &str, state: &str) -> Result<(), MigrateError> {
    let d = registry.dialect();
    raw_execute_pool(
        &format!(
            "UPDATE {} SET state = {}, finished_at = {} WHERE run_id = {}",
            d.quote_ident(FLEET_RUNS),
            p(registry, 1),
            d.utc_now_sql(),
            p(registry, 2)
        ),
        vec![s(state), s(run_id)],
        registry,
    )
    .await?;
    Ok(())
}

/// Every fleet run record, oldest first: `(run_id, direction, state)`.
///
/// # Errors
/// Driver failures.
#[cfg(all(test, feature = "tenancy", feature = "postgres"))]
pub(crate) async fn fleet_runs(
    registry: &Pool,
) -> Result<Vec<(String, String, String)>, MigrateError> {
    if !crate::migrate::try_table_exists_here(registry, FLEET_RUNS).await? {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT run_id, direction, state FROM {} ORDER BY started_at, run_id",
        registry.dialect().quote_ident(FLEET_RUNS)
    );
    Ok(raw_query_pool(&sql, Vec::new(), registry).await?)
}

/// One captured change, as the restore reads it.
#[derive(Debug, Clone)]
pub(crate) struct UndoRow {
    pub(crate) id: i64,
    pub(crate) kind: String,
    pub(crate) table: String,
    pub(crate) key_col: String,
    pub(crate) key_json: String,
    pub(crate) col: Option<String>,
    pub(crate) old_json: Option<String>,
    pub(crate) new_hash: Option<String>,
    pub(crate) row_json: Option<String>,
}

fn events_table(name: &str) -> TableState {
    let mut id = col("id", "i64", false, None);
    id.primary_key = true;
    id.auto = true;
    table(
        name,
        vec![
            id,
            col("kind", "string", false, Some(32)),
            col("app", "string", false, Some(100)),
            col("mig", "string", false, Some(200)),
            col("checksum", "string", true, Some(64)),
            col("run_id", "string", false, Some(64)),
            col("os_user", "string", true, Some(100)),
            col("host", "string", true, Some(200)),
            col("app_version", "string", true, Some(32)),
            col("reason", "string", true, None),
            col("at", "datetime", true, None),
        ],
    )
}

/// The user part of a MySQL `GRANTEE` (`'user'@'host'`).
#[cfg(any(feature = "mysql", feature = "tenancy"))]
pub(crate) const GRANTEE_USER: &str = "SUBSTRING(GRANTEE, 2, LOCATE('''@', GRANTEE) - 2)";

/// MySQL `GRANTEE` names the login bound at `n`.
#[cfg(feature = "tenancy")]
fn grantee_is(d: &dyn crate::sql::Dialect, n: usize) -> String {
    format!("{GRANTEE_USER} = {}", d.placeholder(n))
}

/// Write privileges MySQL `login` holds on the whole database or server:
/// no table-level REVOKE narrows them, so the ledger cannot be locked away
/// from it. The refusal names the fix; `None` elsewhere.
///
/// # Errors
/// Driver failures (reading grants needs `SELECT` on the `mysql` schema).
#[cfg(feature = "tenancy")]
pub(crate) async fn wide_grants(pool: &Pool, login: &str) -> Result<Option<String>, MigrateError> {
    const WRITES: &str = "('INSERT', 'UPDATE', 'DELETE', 'DROP', 'ALTER', 'CREATE')";
    if pool.dialect().kind() != crate::sql::DialectKind::Mysql {
        return Ok(None);
    }
    // MariaDB has no `mysql.role_edges`: its clear refusal comes first.
    refuse_unsupported(pool).await?;
    // The login and every role granted to it, nested ones too: a granted
    // role can be switched on with `SET ROLE`. A database grant may be a
    // wildcard pattern (`tenant\_%`), matched as MySQL does, with LIKE.
    let sql = format!(
        "WITH RECURSIVE who (u) AS (SELECT CAST({} AS CHAR(80)) UNION \
         SELECT e.FROM_USER FROM mysql.role_edges e JOIN who ON e.TO_USER = who.u) \
         SELECT PRIVILEGE_TYPE FROM information_schema.SCHEMA_PRIVILEGES \
         WHERE (TABLE_SCHEMA = DATABASE() OR DATABASE() LIKE TABLE_SCHEMA) \
         AND PRIVILEGE_TYPE IN {WRITES} AND {GRANTEE_USER} IN (SELECT u FROM who) \
         UNION SELECT PRIVILEGE_TYPE FROM information_schema.USER_PRIVILEGES \
         WHERE PRIVILEGE_TYPE IN {WRITES} AND {GRANTEE_USER} IN (SELECT u FROM who)",
        p(pool, 1),
    );
    let found: Vec<(String,)> = raw_query_pool(&sql, vec![s(login)], pool).await?;
    if found.is_empty() {
        return Ok(None);
    }
    let privs: Vec<String> = found.into_iter().map(|r| r.0).collect();
    let db: Vec<(String,)> =
        raw_query_pool("SELECT CAST(DATABASE() AS CHAR)", Vec::new(), pool).await?;
    let db = db.first().map_or("<db>", |r| r.0.as_str());
    Ok(Some(format!(
        "tenant login `{login}` holds database-level {} on its database, which MySQL cannot \
         narrow by table, so the ledger would stay writable to it: revoke them \
         (`REVOKE ALL ON `{db}`.* FROM '{login}'@'<host>'`, keeping its USAGE) and migrate \
         again; the migrator then gives it table-level row rights on each table it makes",
        privs.join(", ")
    )))
}

fn p(pool: &Pool, n: usize) -> String {
    pool.dialect().placeholder(n)
}

fn s(v: impl Into<String>) -> SqlValue {
    SqlValue::String(v.into())
}

/// Engine v2 refuses a server it does not support: MariaDB (design decision 9),
/// MySQL before 8.0.16 and PostgreSQL before 11 (no metadata-only column add).
///
/// # Errors
/// `version` names a MariaDB server or one below the floor.
pub(crate) fn refuse_server(kind: DialectKind, version: &str) -> Result<(), MigrateError> {
    let floor = match kind {
        DialectKind::Mysql if crate::sql::mysql::is_mariadb(version) => {
            return Err(MigrateError::UnsupportedServer {
                server: version.to_owned(),
            });
        }
        DialectKind::Mysql => ((8, 0, 16), "MySQL 8.0.16"),
        DialectKind::Postgres => ((11, 0, 0), "PostgreSQL 11"),
        _ => return Ok(()),
    };
    // `8.0.46-log`, `16.4 (Debian 16.4-1)`: the leading dotted numbers.
    let mut parts = version
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()
        .unwrap_or_default()
        .split('.')
        .map(|n| n.parse::<u32>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    let found = (next(), next(), next());
    if found < floor.0 {
        return Err(MigrateError::ServerTooOld {
            server: version.to_owned(),
            needs: floor.1,
        });
    }
    Ok(())
}

/// Every v2 verb and every ledger creation passes here first, so a refused
/// server holds no v2 table and no file changed (design item 29).
///
/// # Errors
/// A refused server ([`refuse_server`]), or driver failures.
pub(crate) async fn refuse_unsupported(pool: &Pool) -> Result<(), MigrateError> {
    let d = pool.dialect();
    if let Some(sql) = d.server_version_sql() {
        let rows: Vec<(String,)> = raw_query_pool(sql, Vec::new(), pool).await?;
        if let Some((version,)) = rows.first() {
            refuse_server(d.kind(), version)?;
        }
    }
    Ok(())
}

/// [`refuse_unsupported`] for a command that works without the server: its
/// refusal, or `None` when it runs engine v2 or does not answer in 3 seconds.
pub(crate) async fn refusal(pool: &Pool) -> Option<MigrateError> {
    let probe = std::time::Duration::from_secs(3);
    match tokio::time::timeout(probe, refuse_unsupported(pool)).await {
        Ok(Err(e @ MigrateError::UnsupportedServer { .. })) => Some(e),
        _ => None,
    }
}

impl Ledger {
    /// Whether the ledger table exists. Every v2 contact reads the ledger
    /// first, so an unsupported server is refused here, in the same query.
    async fn present(&self, pool: &Pool) -> Result<bool, MigrateError> {
        #[cfg(feature = "mysql")]
        #[allow(irrefutable_let_patterns)] // MySQL-only builds
        if let Pool::Mysql(my) = pool {
            let (version, n): (String, i64) = sqlx::query_as(
                "SELECT CAST(VERSION() AS CHAR), (SELECT COUNT(*) FROM information_schema.tables \
                 WHERE table_schema = DATABASE() AND table_name = ?)",
            )
            .bind(&self.table)
            .fetch_one(my)
            .await?;
            refuse_server(DialectKind::Mysql, &version)?;
            return Ok(n > 0);
        }
        Ok(crate::migrate::try_table_exists_here(pool, &self.table).await?)
    }

    /// The ledger table's name, quoted: a configured base may need it.
    fn qt(&self, pool: &Pool) -> String {
        pool.dialect().quote_ident(&self.table)
    }

    /// The events table's name, quoted.
    fn qe(&self, pool: &Pool) -> String {
        pool.dialect().quote_ident(&self.events)
    }

    /// Seconds since each applied row finished, keyed by `(app, id)`;
    /// `None` for a row with no finish stamp (adopted, or an older release's).
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn applied_ages(
        &self,
        pool: &Pool,
    ) -> Result<Vec<(String, String, Option<i64>)>, MigrateError> {
        if !self.present(pool).await? {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT app, id, {} FROM {} WHERE state = {}",
            age_sql(pool, "finished_at"),
            self.qt(pool),
            p(pool, 1)
        );
        Ok(raw_query_pool(&sql, vec![s(RowState::Applied.as_str())], pool).await?)
    }

    /// Create the ledger and events tables if absent (the caller holds the lock).
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn ensure(&self, pool: &Pool) -> Result<(), MigrateError> {
        self.refuse_long()?;
        refuse_unsupported(pool).await?;
        let d = pool.dialect();
        let mut created = false;
        for t in [
            ledger_table(&self.table),
            events_table(&self.events),
            progress_table(&self.progress),
            undo_table(&self.undo),
        ] {
            if !crate::migrate::try_table_exists_here(pool, &t.name).await? {
                created = true;
                raw_execute_pool(&create_table_sql_for(d, &t), Vec::new(), pool).await?;
                // The restore finds a key's captured changes by its hash (7.4).
                if t.name == self.undo {
                    let ix = format!(
                        "CREATE INDEX {} ON {} (key_hash)",
                        d.quote_ident(&format!("{}_kh", self.undo)),
                        d.quote_ident(&self.undo)
                    );
                    raw_execute_pool(&ix, Vec::new(), pool).await?;
                }
            }
        }
        #[cfg(all(feature = "tenancy", feature = "postgres"))]
        if created {
            self.lock_for_schema_tenant(pool).await?;
        }
        #[cfg(not(all(feature = "tenancy", feature = "postgres")))]
        let _ = created;
        Ok(())
    }

    /// New tables take the creating login's default privileges, which give a
    /// schema tenant's role rows: take them back as that login, whichever
    /// it is (8.1).
    #[cfg(all(feature = "tenancy", feature = "postgres"))]
    async fn lock_for_schema_tenant(&self, pool: &Pool) -> Result<(), MigrateError> {
        #[allow(irrefutable_let_patterns)] // Postgres-only builds
        let Pool::Postgres(pg) = pool
        else {
            return Ok(());
        };
        let mut conn = pg.acquire().await?;
        let (db, schema): (String, Option<String>) =
            sqlx::query_as("SELECT current_database()::text, current_schema()::text")
                .fetch_one(&mut *conn)
                .await?;
        let Some(schema) = schema else {
            return Ok(());
        };
        let Ok(scope) = crate::sql::server::LoginScope::schema(&db, &schema) else {
            return Ok(());
        };
        let role = scope.login_name().as_str().to_owned();
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1)",
        )
        .bind(&role)
        .fetch_one(&mut *conn)
        .await?;
        if !exists {
            return Ok(());
        }
        Self::pg_lock_down(&[self], &mut conn, Some(&schema), &role).await
    }

    /// The tenant login gets no write access to the ledger tables, only
    /// SELECT on the ledger for boot status (8.1). PG roles; a no-op elsewhere.
    ///
    /// # Errors
    /// Driver failures.
    #[cfg(feature = "tenancy")]
    pub(crate) async fn revoke(&self, pool: &Pool, role: &str) -> Result<(), MigrateError> {
        match pool.dialect().kind() {
            crate::sql::DialectKind::Postgres => self.revoke_pg(pool, role).await,
            crate::sql::DialectKind::Mysql => {
                self.revoke_mysql(&mut pool.acquire().await?, role).await
            }
            _ => Ok(()),
        }
    }

    /// Both ledgers read-only to tenant `login` on `conn` (its home):
    /// Postgres in `schema` or on the path; MySQL row rights per table. On
    /// one connection, so a caller holding a lock on it never waits on its pool.
    ///
    /// # Errors
    /// Driver failures, or `login` can still write a ledger table.
    #[cfg(feature = "tenancy")]
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))] // schema mode only, for now
    pub(crate) async fn lock_down_login(
        conn: &mut PoolConn,
        schema: Option<&str>,
        login: &str,
    ) -> Result<(), MigrateError> {
        let (project, system) = (Self::default_names(), Self::system());
        match conn.dialect().kind() {
            crate::sql::DialectKind::Mysql => {
                project.revoke_mysql(conn, login).await?;
                system.revoke_mysql(conn, login).await?;
                Self::grant_rows(conn, login, &[&project, &system]).await
            }
            #[cfg(feature = "postgres")]
            crate::sql::DialectKind::Postgres => {
                #[allow(irrefutable_let_patterns)] // Postgres-only builds
                let crate::sql::PooledConn::Postgres(pg) = conn.conn() else {
                    return Ok(());
                };
                Self::pg_lock_down(&[&project, &system], pg, schema, login).await
            }
            _ => {
                let _ = schema;
                Ok(())
            }
        }
    }

    #[cfg(feature = "tenancy")]
    async fn revoke_pg(&self, pool: &Pool, role: &str) -> Result<(), MigrateError> {
        #[cfg(feature = "postgres")]
        #[allow(irrefutable_let_patterns)] // Postgres-only builds
        if let Pool::Postgres(pg) = pool {
            let mut conn = pg.acquire().await?;
            return Self::pg_lock_down(&[self], &mut conn, None, role).await;
        }
        let _ = (pool, role);
        Ok(())
    }

    /// PG: `role` keeps only SELECT on the tables of `ledgers` that exist
    /// (in `schema`, or on the path), and the revoke is checked: an owner or
    /// a right through another role would keep writing, so it refuses. Only
    /// tables this login may revoke on are touched; the check covers all.
    ///
    /// # Errors
    /// Driver failures, or `role` can still write a ledger table.
    #[cfg(all(feature = "postgres", feature = "tenancy"))]
    pub(crate) async fn pg_lock_down(
        ledgers: &[&Self],
        conn: &mut sqlx::PgConnection,
        schema: Option<&str>,
        role: &str,
    ) -> Result<(), MigrateError> {
        let q = |t: &str| crate::sql::quote_with(t, '"');
        let name = |t: &str| schema.map_or_else(|| q(t), |s| format!("{}.{}", q(s), q(t)));
        let all: Vec<String> = ledgers
            .iter()
            .flat_map(|l| [&l.table, &l.events, &l.progress, &l.undo])
            .map(|t| name(t))
            .collect();
        let readable: Vec<String> = ledgers.iter().map(|l| name(&l.table)).collect();
        let present: Vec<String> = sqlx::query_scalar(
            "SELECT t FROM unnest($1::text[]) t WHERE to_regclass(t) IS NOT NULL",
        )
        .bind(&all)
        .fetch_all(&mut *conn)
        .await?;
        if present.is_empty() {
            return Ok(());
        }
        // Another login's table: PG refuses a REVOKE there with 42501.
        let mine: Vec<String> = sqlx::query_scalar(
            "SELECT t FROM unnest($1::text[]) t \
             WHERE has_table_privilege(t, 'SELECT WITH GRANT OPTION')",
        )
        .bind(&present)
        .fetch_all(&mut *conn)
        .await?;
        use crate::sql::logins::LoginEmitter as _;
        let to = crate::sql::ServerAccount {
            user: role.to_owned(),
            host: None,
        };
        let pg = crate::sql::Postgres;
        let mut stmts = pg.table_revoke_sql(&[], &mine, &to);
        let read: Vec<String> = readable.into_iter().filter(|t| mine.contains(t)).collect();
        stmts.extend(pg.table_grant_sql(&["SELECT"], &read, &to));
        for sql in &stmts {
            crate::sql::audited::query(sql.to_owned())
                .execute(&mut *conn)
                .await?;
        }
        let writable: Vec<String> = sqlx::query_scalar(
            "SELECT t FROM unnest($1::text[]) t \
             WHERE has_table_privilege($2, t, 'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')",
        )
        .bind(&present)
        .bind(role)
        .fetch_all(&mut *conn)
        .await?;
        if writable.is_empty() {
            return Ok(());
        }
        Err(MigrateError::Validation(format!(
            "tenant login `{role}` can still write {} after the revoke: it owns them or holds \
             rights through another role; make the migrator their owner (`ALTER TABLE .. OWNER \
             TO <migrator>`) and drop the other grants, then migrate again",
            writable.join(", ")
        )))
    }

    /// MySQL cannot narrow a database-level grant by table (design item
    /// 18): `login`'s table-level grants on the ledger tables go, SELECT on
    /// the ledger stays. [`wide_grants`] refuses the rest beforehand.
    #[cfg(feature = "tenancy")]
    async fn revoke_mysql(&self, conn: &mut PoolConn, login: &str) -> Result<(), MigrateError> {
        let d = conn.dialect();
        let Some(e) = d.logins() else {
            return Ok(());
        };
        for t in [&self.table, &self.events, &self.progress, &self.undo] {
            let grants: Vec<(String, String)> = raw_query_on(
                &format!(
                    "SELECT GRANTEE, PRIVILEGE_TYPE FROM information_schema.TABLE_PRIVILEGES \
                     WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {} AND {}",
                    d.placeholder(1),
                    grantee_is(d, 2)
                ),
                vec![s(t.as_str()), s(login)],
                &mut *conn,
            )
            .await?;
            let mut by_grantee: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            for (grantee, privilege) in grants {
                if !(t == &self.table && privilege == "SELECT") {
                    by_grantee.entry(grantee).or_default().push(privilege);
                }
            }
            for (grantee, privs) in by_grantee {
                let Some(from) = crate::sql::logins::parse_grantee(&grantee) else {
                    continue;
                };
                let privs: Vec<&str> = privs.iter().map(String::as_str).collect();
                for sql in e.table_revoke_sql(&privs, &[d.quote_ident(t)], &from) {
                    raw_execute_on(&sql, Vec::new(), &mut *conn).await?;
                }
            }
        }
        Ok(())
    }

    /// MySQL has no default privileges: after a run as the migrator, each
    /// account of `login` gets row rights on every base table but the
    /// `ledgers`' and SELECT on their ledger tables, as PG grants by default.
    ///
    /// # Errors
    /// Driver failures; a migrator without `GRANT OPTION` is told so.
    #[cfg(feature = "tenancy")]
    pub(crate) async fn grant_rows(
        conn: &mut PoolConn,
        login: &str,
        ledgers: &[&Self],
    ) -> Result<(), MigrateError> {
        const ROWS: [&str; 4] = ["SELECT", "INSERT", "UPDATE", "DELETE"];
        let d = conn.dialect();
        if d.kind() != crate::sql::DialectKind::Mysql {
            return Ok(());
        }
        let readable: Vec<&str> = ledgers.iter().map(|l| l.table.as_str()).collect();
        let locked: Vec<&str> = ledgers
            .iter()
            .flat_map(|l| [&l.events, &l.progress, &l.undo])
            .map(String::as_str)
            .collect();
        let accounts: Vec<(String,)> = raw_query_on(
            &format!(
                "SELECT CAST(CONCAT(QUOTE(User), '@', QUOTE(Host)) AS CHAR) FROM mysql.user \
                 WHERE User = {}",
                d.placeholder(1)
            ),
            vec![s(login)],
            &mut *conn,
        )
        .await?;
        let tables: Vec<(String,)> = raw_query_on(
            &format!(
                "SELECT CAST(TABLE_NAME AS CHAR) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = DATABASE() AND {}",
                crate::sql::BASE_TABLE
            ),
            Vec::new(),
            &mut *conn,
        )
        .await?;
        let held: Vec<(String, String, String)> = raw_query_on(
            &format!(
                "SELECT CAST(GRANTEE AS CHAR), CAST(TABLE_NAME AS CHAR), CAST(PRIVILEGE_TYPE AS CHAR) \
                 FROM information_schema.TABLE_PRIVILEGES \
                 WHERE TABLE_SCHEMA = DATABASE() AND {}",
                grantee_is(d, 1)
            ),
            vec![s(login)],
            &mut *conn,
        )
        .await?;
        let Some(e) = d.logins() else {
            return Ok(());
        };
        for (account,) in &accounts {
            let Some(to) = crate::sql::logins::parse_grantee(account) else {
                continue;
            };
            for (table,) in &tables {
                let want: &[&str] = if readable.contains(&table.as_str()) {
                    &ROWS[..1]
                } else if locked.contains(&table.as_str()) {
                    &[]
                } else {
                    &ROWS
                };
                let missing: Vec<&str> = want
                    .iter()
                    .copied()
                    .filter(|w| {
                        !held
                            .iter()
                            .any(|(g, t, pr)| g == account && t == table && pr == w)
                    })
                    .collect();
                if missing.is_empty() {
                    continue;
                }
                for sql in e.table_grant_sql(&missing, &[d.quote_ident(table)], &to) {
                    raw_execute_on(&sql, Vec::new(), &mut *conn)
                        .await
                        .map_err(|e| {
                            MigrateError::Validation(format!(
                                "the migrator could not give tenant login `{login}` rows in \
                                 `{table}` ({e}): grant the migrator these rights WITH GRANT \
                                 OPTION, then migrate again"
                            ))
                        })?;
                }
            }
        }
        Ok(())
    }

    /// Every row's key, checksum and state, without bodies or plans.
    ///
    /// # Errors
    /// Driver failures, or a state that does not decode.
    pub(crate) async fn applied(&self, pool: &Pool) -> Result<Vec<Brief>, MigrateError> {
        if !self.present(pool).await? {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT app, id, checksum, state FROM {} ORDER BY seq",
            self.qt(pool)
        );
        let raw: Vec<(String, String, String, String)> =
            raw_query_pool(&sql, Vec::new(), pool).await?;
        raw.into_iter()
            .map(|(app, id, checksum, state)| {
                Ok(Brief {
                    state: ReadState::parse(&state),
                    app,
                    id,
                    checksum,
                })
            })
            .collect()
    }

    /// Every row; plans and sessions stay undecoded until read.
    ///
    /// # Errors
    /// Driver failures, or a row with an unknown state.
    pub(crate) async fn rows(&self, pool: &Pool) -> Result<Vec<Row>, MigrateError> {
        if !self.present(pool).await? {
            return Ok(Vec::new());
        }
        type Raw = (
            String,
            String,
            String,
            String,
            String,
            String,
            i64,
            Option<i64>,
            String,
            Option<String>,
            Option<String>,
            String,
        );
        let sql = format!(
            "SELECT app, id, checksum, applied_body, state, unit_plan, pos, started_unit, run_id, \
             error_class, session, engine_version FROM {} ORDER BY seq",
            self.qt(pool)
        );
        let raw: Vec<Raw> = raw_query_pool(&sql, Vec::new(), pool).await?;
        raw.into_iter()
            .map(
                |(
                    app,
                    id,
                    checksum,
                    applied_body,
                    state,
                    plan,
                    pos,
                    started_unit,
                    run_id,
                    error_class,
                    session,
                    engine_version,
                )| {
                    Ok(Row {
                        unit_plan: Stored(plan),
                        state: ReadState::parse(&state),
                        app,
                        id,
                        checksum,
                        applied_body,
                        pos,
                        started_unit,
                        run_id,
                        error_class,
                        session: session.map(Stored),
                        engine_version,
                    })
                },
            )
            .collect()
    }

    /// Insert a `running` row (or `rolling_back` for a down plan's resume
    /// marker), position before the first unit.
    ///
    /// # Errors
    /// Driver failures.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn insert(
        &self,
        pool: &Pool,
        key: (&str, &str),
        checksum: &str,
        body: &str,
        state: RowState,
        plan: &[Unit],
        run_id: &str,
        hashes: (&str, Option<&str>),
        adopted: bool,
    ) -> Result<(), MigrateError> {
        let next: Vec<(i64,)> = raw_query_pool(
            &format!("SELECT COALESCE(MAX(seq), 0) FROM {}", self.qt(pool)),
            Vec::new(),
            pool,
        )
        .await?;
        let seq = next.first().map_or(0, |r| r.0) + 1;
        let plan_json = serde_json::to_string(plan)?;
        let plan_hash = super::checksum::hex(&<sha2::Sha256 as sha2::Digest>::digest(
            plan_json.as_bytes(),
        ));
        let now = pool.dialect().utc_now_sql();
        let sql = format!(
            "INSERT INTO {} (app, id, seq, checksum, checksum_alg, applied_body, state, unit_plan, \
             unit_plan_hash, engine_version, pos, run_id, heartbeat_at, started_at, \
             state_before_hash, state_after_hash, adopted_from_legacy) VALUES ({}, {}, {}, {}, {}, \
             {}, {}, {}, {}, {}, -1, {}, {now}, {now}, {}, {}, {})",
            self.qt(pool),
            p(pool, 1),
            p(pool, 2),
            p(pool, 3),
            p(pool, 4),
            p(pool, 5),
            p(pool, 6),
            p(pool, 7),
            p(pool, 8),
            p(pool, 9),
            p(pool, 10),
            p(pool, 11),
            p(pool, 12),
            p(pool, 13),
            p(pool, 14),
        );
        raw_execute_pool(
            &sql,
            vec![
                s(key.0),
                s(key.1),
                SqlValue::I64(seq),
                s(checksum),
                SqlValue::I32(super::checksum::CHECKSUM_ALG as i32),
                s(body),
                s(state.as_str()),
                s(plan_json),
                s(plan_hash),
                s(ENGINE),
                s(run_id),
                s(hashes.0),
                hashes.1.map_or(SqlValue::Null, s),
                SqlValue::Bool(adopted),
            ],
            pool,
        )
        .await?;
        Ok(())
    }

    /// Take over a crashed or failed run's row: fenced on its old `run_id`.
    /// A failed row runs again (`running`, its old error class gone), so its
    /// heartbeat counts; a rolling-back row stays rolling back.
    ///
    /// # Errors
    /// Driver failures, or the row moved meanwhile.
    pub(crate) async fn claim(
        &self,
        pool: &Pool,
        key: (&str, &str),
        old: &str,
        new: &str,
    ) -> Result<(), MigrateError> {
        let sql = format!(
            "UPDATE {} SET run_id = {}, heartbeat_at = {}, error_class = NULL, \
             state = CASE WHEN state = 'rolling_back' THEN state ELSE 'running' END \
             WHERE app = {} AND id = {} AND run_id = {}",
            self.qt(pool),
            p(pool, 1),
            pool.dialect().utc_now_sql(),
            p(pool, 2),
            p(pool, 3),
            p(pool, 4),
        );
        // `engine_version` names the plan's writer: a takeover keeps it.
        let binds = vec![s(new), s(key.0), s(key.1), s(old)];
        let n = raw_execute_pool(&sql, binds, pool).await?;
        fenced(n)
    }

    /// The fenced position update, with its binds: `pos = to` where the row
    /// is ours and still at `from`. Run inside a unit's transaction, or alone.
    pub(crate) fn advance(
        &self,
        pool: &Pool,
        key: (&str, &str),
        run_id: &str,
        from: i64,
        to: i64,
    ) -> (String, Vec<SqlValue>) {
        let sql = format!(
            "UPDATE {} SET pos = {}, started_unit = NULL, session = NULL, heartbeat_at = {} \
             WHERE app = {} AND id = {} AND run_id = {} AND pos = {}",
            self.qt(pool),
            p(pool, 1),
            pool.dialect().utc_now_sql(),
            p(pool, 2),
            p(pool, 3),
            p(pool, 4),
            p(pool, 5),
        );
        (
            sql,
            vec![
                SqlValue::I64(to),
                s(key.0),
                s(key.1),
                s(run_id),
                SqlValue::I64(from),
            ],
        )
    }

    /// Refresh the heartbeat of every running row. Only the lock holder
    /// calls it, so a row another run left is a dead run's that this one
    /// takes over: boot waiters must not take it for a hung holder (6.11).
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn touch(&self, pool: &Pool) -> Result<(), MigrateError> {
        // No ledger yet: no row to keep fresh.
        if !crate::migrate::try_table_exists_here(pool, &self.table).await? {
            return Ok(());
        }
        let sql = format!(
            "UPDATE {} SET heartbeat_at = {} WHERE state IN ({}, {})",
            self.qt(pool),
            pool.dialect().utc_now_sql(),
            p(pool, 1),
            p(pool, 2),
        );
        raw_execute_pool(
            &sql,
            vec![
                s(RowState::Running.as_str()),
                s(RowState::RollingBack.as_str()),
            ],
            pool,
        )
        .await?;
        Ok(())
    }

    /// A `running` or `rolling_back` row whose heartbeat is older than `stale`, by the DB clock:
    /// `(app, id, age in seconds)`.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn stale_running(
        &self,
        pool: &Pool,
        stale: std::time::Duration,
    ) -> Result<Option<(String, String, i64)>, MigrateError> {
        let age = heartbeat_age_sql(pool);
        // A rollback holds the lock too, and beats its rolling-back row.
        let sql = format!(
            "SELECT app, id, {age} FROM {} WHERE state IN ({}, {}) AND heartbeat_at IS NOT NULL",
            self.qt(pool),
            p(pool, 1),
            p(pool, 2),
        );
        let rows: Vec<(String, String, i64)> = raw_query_pool(
            &sql,
            vec![
                s(RowState::Running.as_str()),
                s(RowState::RollingBack.as_str()),
            ],
            pool,
        )
        .await?;
        let limit = i64::try_from(stale.as_secs()).unwrap_or(i64::MAX);
        Ok(rows.into_iter().find(|r| r.2 >= limit))
    }

    /// Mark autocommit unit `unit` as started (fenced on `pos = unit - 1`).
    ///
    /// # Errors
    /// Driver failures, or the lock was lost.
    pub(crate) async fn start_unit(
        &self,
        pool: &Pool,
        key: (&str, &str),
        run_id: &str,
        unit: i64,
        session: Option<&super::session::Session>,
    ) -> Result<(), MigrateError> {
        let sql = format!(
            "UPDATE {} SET started_unit = {}, session = {}, heartbeat_at = {} \
             WHERE app = {} AND id = {} AND run_id = {} AND pos = {}",
            self.qt(pool),
            p(pool, 1),
            p(pool, 2),
            pool.dialect().utc_now_sql(),
            p(pool, 3),
            p(pool, 4),
            p(pool, 5),
            p(pool, 6),
        );
        let session = match session {
            Some(x) => s(&serde_json::to_string(x)?),
            None => SqlValue::Null,
        };
        let n = raw_execute_pool(
            &sql,
            vec![
                SqlValue::I64(unit),
                session,
                s(key.0),
                s(key.1),
                s(run_id),
                SqlValue::I64(unit - 1),
            ],
            pool,
        )
        .await?;
        fenced(n)
    }

    /// Set the row's state (and, when given, its after-hash), fenced.
    ///
    /// # Errors
    /// Driver failures, or the lock was lost.
    pub(crate) async fn set_state(
        &self,
        pool: &Pool,
        key: (&str, &str),
        run_id: &str,
        state: RowState,
        error_class: Option<&str>,
    ) -> Result<(), MigrateError> {
        let finished = if state == RowState::Applied {
            format!(", finished_at = {}", pool.dialect().utc_now_sql())
        } else {
            String::new()
        };
        let sql = format!(
            "UPDATE {} SET state = {}, error_class = {}{finished} \
             WHERE app = {} AND id = {} AND run_id = {}",
            self.qt(pool),
            p(pool, 1),
            p(pool, 2),
            p(pool, 3),
            p(pool, 4),
            p(pool, 5),
        );
        let n = raw_execute_pool(
            &sql,
            vec![
                s(state.as_str()),
                error_class.map_or(SqlValue::Null, s),
                s(key.0),
                s(key.1),
                s(run_id),
            ],
            pool,
        )
        .await?;
        fenced(n)
    }

    /// Replace a row's plan for a rollback: `rolling_back`, position reset.
    ///
    /// # Errors
    /// Driver failures, or the lock was lost.
    pub(crate) async fn begin_rollback(
        &self,
        pool: &Pool,
        key: (&str, &str),
        old_run: &str,
        run_id: &str,
        plan: &[Unit],
    ) -> Result<(), MigrateError> {
        self.replan(
            pool,
            key,
            (old_run, run_id),
            RowState::RollingBack,
            plan,
            -1,
        )
        .await
    }

    /// Take the row from `runs.0` for `runs.1` with a new plan, state and
    /// position (fenced): a rollback begins, or goes forward again.
    ///
    /// # Errors
    /// Driver failures, or the lock was lost.
    pub(crate) async fn replan(
        &self,
        pool: &Pool,
        key: (&str, &str),
        runs: (&str, &str),
        state: RowState,
        plan: &[Unit],
        pos: i64,
    ) -> Result<(), MigrateError> {
        let sql = format!(
            "UPDATE {} SET state = {}, unit_plan = {}, engine_version = {}, pos = {}, \
             started_unit = NULL, session = NULL, run_id = {} WHERE app = {} AND id = {} \
             AND run_id = {}",
            self.qt(pool),
            p(pool, 1),
            p(pool, 2),
            p(pool, 3),
            p(pool, 4),
            p(pool, 5),
            p(pool, 6),
            p(pool, 7),
            p(pool, 8),
        );
        let n = raw_execute_pool(
            &sql,
            vec![
                s(state.as_str()),
                s(serde_json::to_string(plan)?),
                s(ENGINE),
                SqlValue::I64(pos),
                s(runs.1),
                s(key.0),
                s(key.1),
                s(runs.0),
            ],
            pool,
        )
        .await?;
        fenced(n)
    }
    /// The statements that forget a rolled-back row, in one transaction:
    /// its progress and undo rows, then the row itself (fenced on `run_id`,
    /// the third bind), then the `rolled_back` event. `(sql, binds, fenced)`.
    ///
    /// # Errors
    /// Driver failures reading which tables exist.
    pub(crate) async fn remove_stmts(
        &self,
        pool: &Pool,
        key: (&str, &str),
        run_id: &str,
        checksum: &str,
    ) -> Result<Vec<(String, Vec<SqlValue>, bool)>, MigrateError> {
        let d = pool.dialect();
        let mut out = Vec::new();
        if crate::migrate::try_table_exists_here(pool, &self.progress).await? {
            out.push((
                format!(
                    "DELETE FROM {} WHERE app = {} AND id = {}",
                    self.qp(pool),
                    p(pool, 1),
                    p(pool, 2),
                ),
                vec![s(key.0), s(key.1)],
                false,
            ));
        }
        if crate::migrate::try_table_exists_here(pool, &self.undo).await? {
            out.push((
                format!(
                    "DELETE FROM {} WHERE app = {} AND mig = {}",
                    d.quote_ident(&self.undo),
                    p(pool, 1),
                    p(pool, 2),
                ),
                vec![s(key.0), s(key.1)],
                false,
            ));
        }
        out.push((
            format!(
                "DELETE FROM {} WHERE app = {} AND id = {} AND run_id = {}",
                self.qt(pool),
                p(pool, 1),
                p(pool, 2),
                p(pool, 3),
            ),
            vec![s(key.0), s(key.1), s(run_id)],
            true,
        ));
        let (sql, binds) = self.event_stmt(d, ROLLED_BACK, key, Some(checksum), run_id, None);
        out.push((sql, binds, false));
        Ok(out)
    }

    /// The INSERT of one undo row; binds: app, mig, op_index, kind, tbl,
    /// key_col, key_json, key_hash, col, old_json, new_hash, row_json.
    pub(crate) fn undo_record_sql(&self, d: &dyn crate::sql::Dialect) -> String {
        let marks: Vec<String> = (1..=12).map(|n| d.placeholder(n)).collect();
        format!(
            "INSERT INTO {} (app, mig, op_index, kind, tbl, key_col, key_json, key_hash, col, \
             old_json, new_hash, row_json, at) VALUES ({}, {})",
            d.quote_ident(&self.undo),
            marks.join(", "),
            d.utc_now_sql()
        )
    }

    /// Up to `limit` undo rows of forward unit `op`, newest first.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn undo_rows_tx(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        key: (&str, &str),
        op: usize,
        limit: u32,
    ) -> Result<Vec<UndoRow>, MigrateError> {
        let d = tx.dialect();
        let sql = format!(
            "SELECT id, kind, tbl, key_col, key_json, col, old_json, new_hash, row_json FROM {} \
             WHERE app = {} AND mig = {} AND op_index = {} ORDER BY id DESC LIMIT {limit}",
            d.quote_ident(&self.undo),
            d.placeholder(1),
            d.placeholder(2),
            d.placeholder(3),
        );
        type Raw = (
            i64,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let op = i32::try_from(op).unwrap_or(i32::MAX);
        let rows: Vec<Raw> =
            crate::sql::raw_query_tx(&sql, vec![s(key.0), s(key.1), SqlValue::I32(op)], tx).await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, kind, table, key_col, key_json, col, old_json, new_hash, row_json)| UndoRow {
                    id,
                    kind,
                    table,
                    key_col,
                    key_json,
                    col,
                    old_json,
                    new_hash,
                    row_json,
                },
            )
            .collect())
    }

    /// Delete restored undo rows, in the restore's transaction.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn undo_delete_tx(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        ids: &[i64],
    ) -> Result<(), MigrateError> {
        if ids.is_empty() {
            return Ok(());
        }
        let d = tx.dialect();
        let marks: Vec<String> = (1..=ids.len()).map(|n| d.placeholder(n)).collect();
        let sql = format!(
            "DELETE FROM {} WHERE id IN ({})",
            d.quote_ident(&self.undo),
            marks.join(", ")
        );
        crate::sql::raw_execute_tx(&sql, ids.iter().map(|i| SqlValue::I64(*i)).collect(), tx)
            .await?;
        Ok(())
    }

    fn qp(&self, pool: &Pool) -> String {
        pool.dialect().quote_ident(&self.progress)
    }

    /// A batched op's progress: `(effect_hi as JSON, rows_done, batches)`.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn progress_tx(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        key: (&str, &str),
        op: usize,
    ) -> Result<Option<(Option<String>, i64, i64)>, MigrateError> {
        let d = tx.dialect();
        let sql = format!(
            "SELECT effect_hi, rows_done, batches FROM {} WHERE app = {} AND id = {} AND op_index = {}",
            d.quote_ident(&self.progress),
            d.placeholder(1),
            d.placeholder(2),
            d.placeholder(3),
        );
        let op = i32::try_from(op).unwrap_or(i32::MAX);
        let rows: Vec<(Option<String>, i64, i64)> =
            crate::sql::raw_query_tx(&sql, vec![s(key.0), s(key.1), SqlValue::I32(op)], tx).await?;
        Ok(rows.into_iter().next())
    }

    /// Replace a batched op's progress inside the batch's transaction.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn put_progress_tx(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        key: (&str, &str),
        op: usize,
        effect_hi: Option<&str>,
        rows_done: i64,
        batches: i64,
        walk: Walk,
    ) -> Result<(), MigrateError> {
        let d = tx.dialect();
        let op = i32::try_from(op).unwrap_or(i32::MAX);
        if walk == Walk::Down {
            // `done_hi` keeps the forward high-water; `effect_hi` shrinks.
            let up = format!(
                "UPDATE {} SET effect_hi = {}, rows_done = {}, batches = {}, direction = {}, \
                 updated_at = {} WHERE app = {} AND id = {} AND op_index = {}",
                d.quote_ident(&self.progress),
                d.placeholder(1),
                d.placeholder(2),
                d.placeholder(3),
                d.placeholder(4),
                d.utc_now_sql(),
                d.placeholder(5),
                d.placeholder(6),
                d.placeholder(7),
            );
            crate::sql::raw_execute_tx(
                &up,
                vec![
                    effect_hi.map_or(SqlValue::Null, s),
                    SqlValue::I64(rows_done),
                    SqlValue::I64(batches),
                    s("down"),
                    s(key.0),
                    s(key.1),
                    SqlValue::I32(op),
                ],
                tx,
            )
            .await?;
            return Ok(());
        }
        let del = format!(
            "DELETE FROM {} WHERE app = {} AND id = {} AND op_index = {}",
            d.quote_ident(&self.progress),
            d.placeholder(1),
            d.placeholder(2),
            d.placeholder(3),
        );
        crate::sql::raw_execute_tx(&del, vec![s(key.0), s(key.1), SqlValue::I32(op)], tx).await?;
        let ins = format!(
            "INSERT INTO {} (app, id, op_index, effect_hi, done_hi, rows_done, batches, direction, updated_at) \
             VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {})",
            d.quote_ident(&self.progress),
            d.placeholder(1),
            d.placeholder(2),
            d.placeholder(3),
            d.placeholder(4),
            d.placeholder(5),
            d.placeholder(6),
            d.placeholder(7),
            d.placeholder(8),
            d.utc_now_sql(),
        );
        let hi = effect_hi.map_or(SqlValue::Null, s);
        crate::sql::raw_execute_tx(
            &ins,
            vec![
                s(key.0),
                s(key.1),
                SqlValue::I32(op),
                hi.clone(),
                hi,
                SqlValue::I64(rows_done),
                SqlValue::I64(batches),
                s("up"),
            ],
            tx,
        )
        .await?;
        Ok(())
    }

    /// The fenced heartbeat of a batch that does not finish its unit.
    pub(crate) fn heartbeat(
        &self,
        pool: &Pool,
        key: (&str, &str),
        run_id: &str,
        pos: i64,
    ) -> (String, Vec<SqlValue>) {
        let sql = format!(
            "UPDATE {} SET heartbeat_at = {} WHERE app = {} AND id = {} AND run_id = {} AND pos = {}",
            self.qt(pool),
            pool.dialect().utc_now_sql(),
            p(pool, 1),
            p(pool, 2),
            p(pool, 3),
            p(pool, 4),
        );
        (sql, vec![s(key.0), s(key.1), s(run_id), SqlValue::I64(pos)])
    }

    /// Append an event (the history; rows are deleted on rollback).
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn event(
        &self,
        pool: &Pool,
        kind: &str,
        key: (&str, &str),
        checksum: Option<&str>,
        run_id: &str,
        reason: Option<&str>,
    ) -> Result<(), MigrateError> {
        let (sql, binds) = self.event_stmt(pool.dialect(), kind, key, checksum, run_id, reason);
        raw_execute_pool(&sql, binds, pool).await?;
        Ok(())
    }

    /// [`Self::event`] as a statement, to run in a batch's transaction.
    pub(crate) fn event_stmt(
        &self,
        d: &dyn crate::sql::Dialect,
        kind: &str,
        key: (&str, &str),
        checksum: Option<&str>,
        run_id: &str,
        reason: Option<&str>,
    ) -> (String, Vec<SqlValue>) {
        let ph = |n| d.placeholder(n);
        let sql = format!(
            "INSERT INTO {} (kind, app, mig, checksum, run_id, os_user, host, app_version, reason, at) \
             VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {}, {})",
            d.quote_ident(&self.events),
            ph(1),
            ph(2),
            ph(3),
            ph(4),
            ph(5),
            ph(6),
            ph(7),
            ph(8),
            ph(9),
            d.utc_now_sql(),
        );
        let env = |k: &str| std::env::var(k).ok().map_or(SqlValue::Null, s);
        (
            sql,
            vec![
                s(kind),
                s(key.0),
                s(key.1),
                checksum.map_or(SqlValue::Null, s),
                s(run_id),
                env("USER"),
                env("HOSTNAME"),
                s(env!("CARGO_PKG_VERSION")),
                reason.map_or(SqlValue::Null, s),
            ],
        )
    }

    /// The last code hash recorded per `(app, step id)`.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn step_hashes(
        &self,
        pool: &Pool,
    ) -> Result<std::collections::BTreeMap<(String, String), String>, MigrateError> {
        let mut out = std::collections::BTreeMap::new();
        if !crate::migrate::try_table_exists_here(pool, &self.events).await? {
            return Ok(out);
        }
        let sql = format!(
            "SELECT app, reason FROM {} WHERE kind = {} ORDER BY id",
            self.qe(pool),
            p(pool, 1),
        );
        let rows: Vec<(String, Option<String>)> =
            raw_query_pool(&sql, vec![s(super::run::STEP_HASH)], pool).await?;
        for (app, reason) in rows {
            if let Some((id, hash)) = reason.as_deref().and_then(|r| r.split_once(' ')) {
                out.insert((app, id.to_owned()), hash.to_owned());
            }
        }
        Ok(out)
    }

    /// The kinds of events written for `key`, oldest first.
    ///
    /// # Errors
    /// Driver failures.
    #[cfg(test)]
    pub(crate) async fn event_kinds(
        &self,
        pool: &Pool,
        key: (&str, &str),
    ) -> Result<Vec<String>, MigrateError> {
        let sql = format!(
            "SELECT kind FROM {} WHERE app = {} AND mig = {} ORDER BY id",
            self.qe(pool),
            p(pool, 1),
            p(pool, 2),
        );
        let rows: Vec<(String,)> = raw_query_pool(&sql, vec![s(key.0), s(key.1)], pool).await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }

    /// The reason of the latest `kind` event of a migration.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn last_reason(
        &self,
        pool: &Pool,
        key: (&str, &str),
        kind: &str,
    ) -> Result<Option<String>, MigrateError> {
        Ok(self
            .last_event(pool, key, kind)
            .await?
            .and_then(|(_, reason)| reason))
    }

    /// The newest `kind` event of `key`: `(event id, reason)`.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn last_event(
        &self,
        pool: &Pool,
        key: (&str, &str),
        kind: &str,
    ) -> Result<Option<(i64, Option<String>)>, MigrateError> {
        let sql = format!(
            "SELECT id, reason FROM {} WHERE app = {} AND mig = {} AND kind = {} ORDER BY id DESC",
            self.qe(pool),
            p(pool, 1),
            p(pool, 2),
            p(pool, 3),
        );
        let rows: Vec<(i64, Option<String>)> =
            raw_query_pool(&sql, vec![s(key.0), s(key.1), s(kind)], pool).await?;
        Ok(rows.into_iter().next())
    }

    /// `(app, mig)` of every row forgotten by a rollback after event `id`.
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn rolled_back_since(
        &self,
        pool: &Pool,
        id: i64,
    ) -> Result<Vec<(String, String)>, MigrateError> {
        let sql = format!(
            "SELECT app, mig FROM {} WHERE kind = {} AND id > {}",
            self.qe(pool),
            p(pool, 1),
            p(pool, 2),
        );
        Ok(raw_query_pool(&sql, vec![s(ROLLED_BACK), SqlValue::I64(id)], pool).await?)
    }
}

/// One row must have changed, or another run took the migration over.
pub(crate) fn fenced(n: u64) -> Result<(), MigrateError> {
    if n == 1 {
        Ok(())
    } else {
        Err(MigrateError::LockLost(
            "another run owns this migration now; nothing more was written".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mariadb_is_refused_with_one_typed_error() {
        for v in ["11.4.2-MariaDB-ubu2404", "5.5.5-10.6.12-MariaDB-log"] {
            let e = super::refuse_server(super::DialectKind::Mysql, v).expect_err(v);
            assert!(
                matches!(&e, super::MigrateError::UnsupportedServer { server } if server == v),
                "{e:?}"
            );
            let msg = e.to_string();
            assert!(
                msg.starts_with("migrations engine v2 needs MySQL 8.0.16+ and refuses MariaDB")
                    && msg.contains("a MariaDB project stays on engine v1 (`manage migrate`)")
                    && msg.contains("the commit before `dbmigrate adopt`"),
                "{msg}"
            );
        }
        super::refuse_server(super::DialectKind::Mysql, "8.0.46").unwrap();
    }

    #[test]
    fn a_server_below_the_floor_is_refused() {
        use super::DialectKind::{Mysql, Postgres, Sqlite};
        for (k, v, needs) in [
            (Mysql, "8.0.15", "MySQL 8.0.16"),
            (Mysql, "5.7.44-log", "MySQL 8.0.16"),
            (Postgres, "10.23 (Debian 10.23-1)", "PostgreSQL 11"),
            (Postgres, "9.6.24", "PostgreSQL 11"),
        ] {
            let e = super::refuse_server(k, v).expect_err(v);
            assert!(
                matches!(&e, super::MigrateError::ServerTooOld { server, needs: n }
                    if server == v && *n == needs),
                "{e:?}"
            );
        }
        for (k, v) in [
            (Mysql, "8.0.16"),
            (Mysql, "8.4.13"),
            (Postgres, "11.0"),
            (Postgres, "16.16 (Debian 16.16-1.pgdg13+1)"),
            (Postgres, "18beta1"),
            (Sqlite, "3.31.0"),
        ] {
            super::refuse_server(k, v).expect(v);
        }
    }

    /// A plan from a newer minor release is refused even when it decodes;
    /// this release's, a patch's and an unparsable version's are read.
    #[test]
    fn a_plan_from_a_newer_minor_release_is_refused() {
        let row = |engine: &str| super::Row {
            app: "project".into(),
            id: "0001_a".into(),
            checksum: String::new(),
            applied_body: String::new(),
            state: super::ReadState::Known(super::RowState::Running),
            unit_plan: super::Stored::plan(&[]),
            pos: 0,
            started_unit: None,
            run_id: String::new(),
            error_class: None,
            session: None,
            engine_version: engine.into(),
        };
        let (major, minor) = super::minor_of(super::ENGINE).unwrap();
        let next = format!("{major}.{}.0", minor + 1);
        let e = row(&next).units().unwrap_err().to_string();
        assert!(e.contains(&next) && e.contains("upgrade"), "{e}");
        row(&format!("{major}.{minor}.99")).units().unwrap();
        row(super::ENGINE).units().unwrap();
        row("").units().unwrap();
    }

    /// Plans 0.90.0 froze in the ledger (a MySQL run: every probe kind and
    /// a batch) still decode, and write back byte for byte.
    #[test]
    fn unit_plans_from_0_90_decode_and_round_trip() {
        use super::super::render::{Expect, Unit};
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/formats/v0.90.0/ledger");
        let mut kinds = std::collections::BTreeSet::new();
        let mut batched = false;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let units: Vec<Unit> =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert_eq!(
                serde_json::to_string(&units).unwrap(),
                text,
                "{}",
                path.display()
            );
            batched |= units.iter().any(|u| u.batch.is_some());
            for e in units.iter().flat_map(|u| u.probe.iter().flatten()) {
                let v = serde_json::to_value(e).unwrap();
                kinds.insert(v["expect"].as_str().unwrap().to_owned());
                // An old probe names no schema: the own database.
                assert!(v.get("schema").is_none(), "{v}");
                let _: Expect = serde_json::from_value(v).unwrap();
            }
        }
        assert!(batched, "no batched unit");
        for k in [
            "table",
            "column",
            "no_column",
            "index",
            "no_index",
            "check",
            "no_check",
            "fk",
            "no_fk",
            "no_table",
            "sql",
            "idempotent",
        ] {
            assert!(kinds.contains(k), "no `{k}` probe in {kinds:?}");
        }
    }
}

/// A takeover or a state change keeps the plan writer's version, so a
/// release that wrote a plan resumes it after a newer one touched the row.
#[cfg(all(test, feature = "sqlite"))]
mod plan_writer {
    use super::{Ledger, RowState};
    use crate::sql::Pool;

    #[tokio::test]
    async fn claim_and_state_keep_the_plan_writers_version() {
        let pool: Pool = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap()
            .into();
        let ledger = Ledger::default_names();
        ledger.ensure(&pool).await.unwrap();
        let key = ("project", "0001_a");
        ledger
            .insert(
                &pool,
                key,
                "c",
                "{}",
                RowState::Running,
                &[],
                "r1",
                ("h", None),
                false,
            )
            .await
            .unwrap();
        // The plan of an older release of this minor, as one that crashed left it.
        let older = "0.0.1";
        crate::sql::raw_execute_pool(
            &format!("UPDATE {} SET engine_version = '{older}'", ledger.qt(&pool)),
            Vec::new(),
            &pool,
        )
        .await
        .unwrap();
        ledger.claim(&pool, key, "r1", "r2").await.unwrap();
        ledger
            .set_state(&pool, key, "r2", RowState::Failed, Some("x"))
            .await
            .unwrap();
        let row = ledger.rows(&pool).await.unwrap().remove(0);
        assert_eq!(row.engine_version, older);
        row.units().unwrap();
    }
}

#[cfg(all(test, feature = "testkit", feature = "tenancy"))]
mod cache_runs_tests {
    use super::*;
    use crate::sql::query_counter::QueryCounter;
    use crate::testkit::matrix::OwnDatabase;
    use std::sync::atomic::AtomicBool;

    /// The scenario opens a database of its own, which has no table yet.
    async fn no_table(_: &Pool) {}

    /// The rows one read finds, and the statements it sent.
    async fn read(pool: &Pool, seen: &AtomicBool) -> (usize, usize) {
        QueryCounter::scope(async {
            let rows = cache_runs(pool, seen).await.expect("never an error");
            (rows.len(), QueryCounter::current())
        })
        .await
    }

    async fn the_cache_table_is_looked_up_until_it_is_there(pool: &Pool) {
        let db = OwnDatabase::on(pool).await;
        let (pool, seen) = (&db.pool, AtomicBool::new(false));
        assert_eq!(read(pool, &seen).await, (0, 1), "no table");
        assert_eq!(read(pool, &seen).await, (0, 1), "still no table");
        cache_put(pool, "acme", "failed", None, None, "r1")
            .await
            .unwrap();
        assert_eq!(read(pool, &seen).await, (1, 2), "created later");
        assert_eq!(read(pool, &seen).await, (1, 1), "known");
        crate::testkit::matrix::drop_table(pool, TENANT_CACHE).await;
        assert_eq!(read(pool, &seen).await, (0, 1), "dropped");
        assert_eq!(read(pool, &seen).await, (0, 1), "looked up, not read");
        cache_put(pool, "acme", "failed", None, None, "r2")
            .await
            .unwrap();
        assert_eq!(read(pool, &seen).await, (1, 2), "back again");
    }

    crate::tri_dialect_test!(
        setup: no_table,
        scenarios: [the_cache_table_is_looked_up_until_it_is_there],
    );
}
