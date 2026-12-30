//! Where a provisioning run lives while it happens, and after.
//!
//! Provisioning produces a stream of events. Holding them
//! only in memory fails two ways that matter:
//!
//! **Replay.** [`crate::http::sse::EventBus`] is a `tokio::sync::broadcast`
//! wrapper, so a subscriber sees only what is sent *after* it connects.
//! Provisioning starts on a POST and the browser connects on the *next*
//! request — the opening steps are gone before anyone is listening, and
//! a mid-run reload loses the rest.
//!
//! **Two pods.** Behind a load balancer the operator watching the
//! stream may not be on the pod doing the work. In-process state means
//! they watch an empty page while provisioning runs fine elsewhere.
//! This is the same problem the resolver solved with a registry
//! fingerprint rather than a shared cache: put it in the database both
//! pods already have.
//!
//! ## Credentials are never stored
//!
//! A run records the URL it was asked to provision, and a connection
//! URL has a password in it. [`crate::sql::connect_diagnosis::redact`]
//! is applied on the way in — not on the way out, so there is no
//! reading path that can forget it. The same goes for event messages,
//! which carry connection diagnoses.

use crate::core::TextEnum as _;
use serde::Serialize;
use std::time::Duration;

use crate::core::Column as _;
use crate::sql::{Auto, ExecError, FetcherPool, Pool, UpdaterPool};

use super::error::TenancyError;

/// Where a provisioning run has got to.
///
/// Stored as a short string rather than an enum column so a state can
/// be added without a migration, and so a human reading the table with
/// `psql` can see what it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunState {
    /// Accepted, not started. The state a webhook returns on.
    Pending,
    Running,
    Succeeded,
    /// Stopped at some step. `ProvisioningRun::error` says which.
    Failed,
}

impl RunState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }

    /// Parse a stored value. Unknown strings read as `Failed` rather
    /// than panicking: a row written by a newer build should not take
    /// down an older one, and "something went wrong" is the safe
    /// reading of a state this binary does not know.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            _ => Self::Failed,
        }
    }

    /// Nothing more will happen to this run.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }
}

/// One attempt to stand up a tenant.
/// What a run was for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunKind {
    Provision,
    Migrate,
    /// Destroying a tenant's storage and row.
    Purge,
    /// A new password for a server-made tenant's login. Runs before
    /// 0.96.0 only; kept so their history still reads.
    RotatePassword,
    /// A tenant moved to its own derived login.
    AdoptLogin,
    /// A tenant's `login_generation` raised: a new password for its login.
    RotateLogin,
    /// The app's setup hooks run again on a live tenant.
    Setup,
    /// A tenant's storage moved between a schema and a database.
    MoveStorage,
}

impl RunKind {
    pub const ALL: [Self; 8] = [
        Self::Provision,
        Self::Migrate,
        Self::Purge,
        Self::RotatePassword,
        Self::AdoptLogin,
        Self::RotateLogin,
        Self::Setup,
        Self::MoveStorage,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provision => "provision",
            Self::Migrate => "migrate",
            Self::Purge => "purge",
            Self::RotatePassword => "rotate_password",
            Self::AdoptLogin => "adopt_login",
            Self::RotateLogin => "rotate_login",
            Self::Setup => "setup",
            Self::MoveStorage => "move_storage",
        }
    }

    /// Unknown values read as `Provision`: every row written before the
    /// column existed was one.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "migrate" => Self::Migrate,
            "purge" => Self::Purge,
            "rotate_password" => Self::RotatePassword,
            "adopt_login" => Self::AdoptLogin,
            "rotate_login" => Self::RotateLogin,
            "setup" => Self::Setup,
            "move_storage" => Self::MoveStorage,
            _ => Self::Provision,
        }
    }

    /// What a run page calls the work, before the tenant's slug.
    #[must_use]
    pub const fn verb(self) -> &'static str {
        match self {
            Self::Provision => "Provisioning",
            Self::Migrate => "Migrating",
            Self::Purge => "Purging",
            Self::RotatePassword => "Rotating the database password of",
            Self::AdoptLogin => "Moving to its own login",
            Self::RotateLogin => "Rotating the login of",
            Self::Setup => "Rerunning the setup of",
            Self::MoveStorage => "Moving the storage of",
        }
    }
}

#[derive(crate::Model, Debug, Clone, Serialize)]
#[rustango(
    table = "rustango_provisioning_runs",
    app = "tenancy",
    access = "open",
    scope = "registry",
    display = "slug",
    admin(
        list_display = "slug, state, started_at, finished_at",
        ordering = "-started_at",
    )
)]
#[non_exhaustive]
pub struct ProvisioningRun {
    #[rustango(primary_key)]
    pub id: Auto<i64>,

    /// What the run was: standing a tenant up, or migrating one.
    ///
    /// Both produce the same stream of steps and both are worth keeping,
    /// so they share a table; without this a migrate run reads as a
    /// provisioning run that skipped most of its steps.
    #[rustango(max_length = 16, index, default = "'provision'")]
    #[rustango(help_text = "What the run did: create a tenant, or migrate one.")]
    #[rustango(verbose_name = "Kind")]
    pub kind: String,

    /// The tenant this run is for. Not a foreign key: the row is
    /// written *before* the `Org` exists, and must survive the tenant
    /// later being purged — a run is a record of what happened, and an
    /// `ON DELETE CASCADE` would erase exactly the history someone
    /// comes looking for.
    #[rustango(max_length = 100, index)]
    #[rustango(help_text = "The tenant the run is for. Kept after the tenant is purged.")]
    #[rustango(verbose_name = "Tenant slug")]
    pub slug: String,

    /// Set once the `Org` row lands. `None` while a run is still before
    /// that step, or if it failed before reaching it.
    #[rustango(help_text = "The tenant, once its row was created.")]
    #[rustango(verbose_name = "Tenant")]
    pub org_id: Option<i64>,

    /// `pending` / `running` / `succeeded` / `failed`. See [`RunState`].
    #[rustango(max_length = 16, index)]
    #[rustango(help_text = "`pending`, `running`, `succeeded` or `failed`.")]
    #[rustango(verbose_name = "State")]
    pub state: String,

    #[rustango(max_length = 16)]
    #[rustango(help_text = "The tenant's storage mode.")]
    #[rustango(verbose_name = "Storage mode")]
    pub storage_mode: String,

    #[rustango(max_length = 16)]
    #[rustango(help_text = "The tenant's backend.")]
    #[rustango(verbose_name = "Backend")]
    pub backend_kind: String,

    /// **Redacted.** The password is replaced before this is stored;
    /// see the module docs.
    #[rustango(max_length = 500)]
    #[rustango(help_text = "The tenant's database URL, with the password removed.")]
    #[rustango(verbose_name = "Database URL")]
    pub database_url: Option<String>,

    /// Who asked for this run — an operator username, a webhook's
    /// caller id, or `cli`. Free text on purpose: the sources are not
    /// one namespace.
    #[rustango(max_length = 150)]
    #[rustango(help_text = "Who asked for it: an operator, a webhook caller or `cli`.")]
    #[rustango(verbose_name = "Requested by")]
    pub requested_by: Option<String>,

    /// The caller-supplied key that makes a retried request return this
    /// run instead of creating a second tenant. Unique so the database,
    /// not the handler, is what wins a race between two simultaneous
    /// deliveries of one event.
    #[rustango(max_length = 200, unique)]
    #[rustango(help_text = "The caller's key; a retry with it returns this run.")]
    #[rustango(verbose_name = "Idempotency key")]
    pub idempotency_key: Option<String>,

    /// Why it failed, if it did. Already rendered for display.
    #[rustango(help_text = "Why the run failed, if it did.")]
    #[rustango(verbose_name = "Error")]
    pub error: Option<String>,

    #[rustango(auto_now_add)]
    #[rustango(help_text = "When the run started.")]
    #[rustango(verbose_name = "Started at")]
    pub started_at: Auto<chrono::DateTime<chrono::Utc>>,

    #[rustango(help_text = "When the run ended.")]
    #[rustango(verbose_name = "Finished at")]
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// One thing that happened during a run.
///
/// The stream a console replays. Deliberately append-only: an event is
/// a fact about the past, and the value of the log is that it is what
/// actually happened rather than a summary someone kept up to date.
#[derive(crate::Model, Debug, Clone, Serialize)]
#[rustango(
    table = "rustango_provisioning_events",
    app = "tenancy",
    access = "open",
    scope = "registry",
    display = "message",
    admin(list_display = "run_id, seq, step, status", ordering = "run_id, seq")
)]
#[non_exhaustive]
pub struct ProvisioningEvent {
    #[rustango(primary_key)]
    pub id: Auto<i64>,

    #[rustango(fk = "rustango_provisioning_runs", on = "id", index)]
    #[rustango(help_text = "The run this step belongs to.")]
    #[rustango(verbose_name = "Run")]
    pub run_id: i64,

    /// Monotonic within a run, from 1. **This is what `Last-Event-ID`
    /// resumes from**, so it has to be dense and ordered — an
    /// autoincrement `id` would be globally ordered but not per-run,
    /// and a reconnecting client would have nothing to count from.
    #[rustango(help_text = "Step number within the run, from 1.")]
    #[rustango(verbose_name = "Sequence")]
    pub seq: i64,

    /// Which provisioning step, or `migration` for a forwarded
    /// migration event.
    #[rustango(max_length = 32)]
    #[rustango(help_text = "The step, or `migration` for a migration event.")]
    #[rustango(verbose_name = "Step")]
    pub step: String,

    /// `started` / `ok` / `skipped` / `failed` / `info`.
    #[rustango(max_length = 16)]
    #[rustango(help_text = "`started`, `ok`, `skipped`, `failed` or `info`.")]
    #[rustango(verbose_name = "Status")]
    pub status: String,

    /// Human-readable detail. Empty for a bare transition.
    #[rustango(help_text = "Detail of the step.")]
    #[rustango(verbose_name = "Message")]
    pub message: String,

    #[rustango(auto_now_add)]
    #[rustango(help_text = "When the step was recorded.")]
    #[rustango(verbose_name = "At")]
    pub at: Auto<chrono::DateTime<chrono::Utc>>,
}

/// Open a run, before any work starts.
///
/// `database_url` is redacted here rather than by the caller: this is
/// the only way into the table, so redacting on the way in means there
/// is no path that can forget.
///
/// # Errors
/// A registry write failure — or a unique-constraint violation on
/// `idempotency_key`, which is the intended way two simultaneous
/// deliveries of one event resolve to one run.
pub async fn open_run(
    registry: &Pool,
    slug: &str,
    storage_mode: &str,
    backend_kind: &str,
    database_url: Option<&str>,
    requested_by: Option<&str>,
    idempotency_key: Option<&str>,
) -> Result<ProvisioningRun, TenancyError> {
    let mut run = ProvisioningRun {
        id: Auto::default(),
        kind: RunKind::Provision.as_str().to_owned(),
        slug: slug.to_owned(),
        org_id: None,
        state: RunState::Running.as_str().to_owned(),
        storage_mode: storage_mode.to_owned(),
        backend_kind: backend_kind.to_owned(),
        database_url: database_url.map(crate::sql::connect_diagnosis::redact),
        requested_by: requested_by.map(ToOwned::to_owned),
        idempotency_key: idempotency_key.map(ToOwned::to_owned),
        error: None,
        started_at: Auto::default(),
        finished_at: None,
    };
    run.insert(registry).await?;
    Ok(run)
}

/// Put `slug` on an open run whose first one another create took.
pub(crate) async fn rename_run(
    registry: &Pool,
    run_id: i64,
    slug: &str,
) -> Result<(), TenancyError> {
    use crate::sql::UpdaterPool as _;
    ProvisioningRun::objects()
        .where_(ProvisioningRun::id.eq(run_id))
        .update()
        .set("slug", slug.to_owned())
        .execute(registry)
        .await?;
    Ok(())
}

/// Text an operator may read in a run log: the `message` of an event or
/// a run's `error`.
///
/// Built only from fixed text, an operator-facing [`TenancyError`], or a
/// cause `RunLog` logged and withheld, so driver text cannot be stored.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunText(String);

impl RunText {
    /// Fixed text, such as a step's reason for skipping.
    #[must_use]
    pub fn fixed(text: &'static str) -> Self {
        Self(text.to_owned())
    }

    /// A name another create took, and that this run goes on without it.
    #[must_use]
    pub(crate) fn repicked(taken: &super::error::TakenName) -> Self {
        Self(format!("{taken}. Trying another slug"))
    }

    /// `what` about a database and its login. Validated names only, so
    /// nothing else can ride along.
    #[must_use]
    pub(crate) fn about_database(
        what: &'static str,
        database: &crate::sql::DatabaseName,
        login: Option<&crate::sql::LoginName>,
    ) -> Self {
        Self(match login {
            Some(l) => format!("{what}: database `{database}`, login `{l}`"),
            None => format!("{what}: database `{database}`"),
        })
    }

    /// What an adopt keeps for a re-run: `tag`, then JSON of names and
    /// object SQL. Holds no password.
    #[must_use]
    pub(crate) fn adopt_record(tag: &'static str, json: &str) -> Self {
        Self(format!("{tag} {json}"))
    }

    /// How many media files a purge found.
    #[cfg(feature = "media")]
    pub(crate) fn media_listed(files: usize) -> Self {
        Self(format!("{files} media files to delete"))
    }

    /// How far a purge is with the media files.
    #[cfg(feature = "media")]
    pub(crate) fn media_progress(done: usize, all: usize) -> Self {
        Self(format!("{done} of {all} media files done"))
    }

    /// How many media files a purge deleted and had to leave.
    #[cfg(feature = "media")]
    pub(crate) fn media_purged(deleted: usize, left: usize) -> Self {
        Self(match left {
            0 => format!("deleted {deleted} media files"),
            _ => format!("deleted {deleted} media files, {left} left in storage"),
        })
    }

    /// With what a stopped purge had already removed, unless it says so.
    #[must_use]
    pub(crate) fn with_gone(self, e: &TenancyError) -> Self {
        match e.already_gone() {
            Some(gone) if !self.0.contains(&gone) => Self(format!("{self}. Already gone: {gone}")),
            _ => self,
        }
    }

    /// A first admin's link that never went out. Validated names only.
    #[cfg(feature = "webhook")]
    pub(crate) fn handover_lost(slug: &str, username: &str) -> Self {
        Self(format!(
            "the set-password link was not mailed; run `set-password-link {slug} {username}`"
        ))
    }

    /// Text an app's step reported: validated names only.
    pub(crate) fn app(text: String) -> Self {
        Self(text)
    }

    /// A validation (or busy) error's own text; `None` for a cause to withhold.
    #[must_use]
    pub fn user_facing(e: &TenancyError) -> Option<Self> {
        e.user_facing().map(Self)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RunText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Renders a run's log lines and withholds failure causes. A cause is
/// logged once per tenant, under a reference the stored text repeats.
pub(crate) struct RunLog {
    run_id: i64,
    next_ref: std::sync::atomic::AtomicU32,
    /// Tenant slug to the reference its first failure was logged under.
    refs: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

impl RunLog {
    pub(crate) fn new(run_id: i64) -> Self {
        Self {
            run_id,
            next_ref: std::sync::atomic::AtomicU32::new(1),
            refs: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// `e`'s own text if the operator can act on it, else `what` with the cause withheld.
    pub(crate) fn failure(&self, slug: &str, what: &'static str, e: &TenancyError) -> RunText {
        RunText::user_facing(e).unwrap_or_else(|| self.withhold(slug, what.to_owned(), e))
    }

    /// `what` and a reference; `cause` is logged under it, once per tenant.
    pub(crate) fn withheld(
        &self,
        slug: &str,
        what: &'static str,
        cause: &dyn std::fmt::Display,
    ) -> RunText {
        self.withhold(slug, what.to_owned(), cause)
    }

    fn withhold(&self, slug: &str, what: String, cause: &dyn std::fmt::Display) -> RunText {
        let mut refs = self
            .refs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reference) = refs.get(slug) {
            return RunText(format!("{what} (ref {reference})"));
        }
        let n = self
            .next_ref
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let reference = format!("{}.{n}", self.run_id);
        let body = tracing::error_span!(
            target: "rustango::tenancy::provision_store", "provisioning_run",
            org = slug,
            run_id = self.run_id,
            reference = %reference
        )
        .in_scope(|| crate::error::body::server_error_body("tenancy::provisioning_run", cause));
        refs.insert(slug.to_owned(), reference.clone());
        RunText(format!("{what} ({body}; ref {reference})"))
    }

    /// The one renderer of a migration event: `(step, status, text)`.
    /// Error text never reaches `text`; it goes through [`Self::withhold`].
    pub(crate) fn migration(
        &self,
        event: &super::migrate::TenantMigrationEvent,
    ) -> (&'static str, &'static str, RunText) {
        use super::migrate::{Chain, TenantMigrationEvent as T};
        use crate::migrate::{MigrationEvent as M, Outcome};
        let chain_name = |c: Chain| match c {
            Chain::System => "system",
            Chain::Project => "app",
        };
        match event {
            T::Planned { tenants } => (
                "plan",
                "info",
                RunText(format!("{tenants} tenant(s) to migrate")),
            ),
            T::TenantStarted { slug, index, total } => (
                "tenant",
                "started",
                RunText(format!("{slug} ({index}/{total})")),
            ),
            T::Migration { slug, chain, event } => {
                let chain = chain_name(*chain);
                match event {
                    M::Planned { total } => (
                        "migration",
                        "info",
                        RunText(format!("{slug} {chain}: {total} pending")),
                    ),
                    M::Started { name, .. } => (
                        "migration",
                        "info",
                        RunText(format!("{slug} {chain}: {name} started")),
                    ),
                    M::Finished {
                        name,
                        outcome,
                        elapsed,
                        ..
                    } => {
                        let verb = match outcome {
                            Outcome::Ran => "applied",
                            Outcome::RanPartial { .. } => "applied (partial)",
                            Outcome::Faked => "faked",
                        };
                        (
                            "migration",
                            "info",
                            RunText(format!(
                                "{slug} {chain}: {verb} {name} ({:.1}s)",
                                elapsed.as_secs_f64()
                            )),
                        )
                    }
                    M::Failed { name, error, .. } => (
                        "migration",
                        "failed",
                        self.withhold(slug, format!("{slug} {chain}: {name} failed"), error),
                    ),
                }
            }
            T::TenantFinished {
                slug,
                applied,
                error,
                ..
            } => match error {
                None => (
                    "tenant",
                    "ok",
                    RunText(format!("{slug}: {applied} applied")),
                ),
                Some(e) => (
                    "tenant",
                    "failed",
                    self.withhold(slug, format!("{slug} failed"), e),
                ),
            },
        }
    }
}

/// Append an event to a run.
///
/// `seq` is supplied by the caller rather than computed here: the
/// caller is emitting a known sequence and a `SELECT MAX(seq)` per
/// event would be a round-trip per line of a progress stream, plus a
/// race between two writers.
///
/// # Errors
/// A registry write failure.
pub async fn append_event_text(
    registry: &Pool,
    run_id: i64,
    seq: i64,
    step: &str,
    status: &str,
    message: &RunText,
) -> Result<(), TenancyError> {
    insert_event(registry, run_id, seq, step, status, message)
        .await
        .map(|_| ())
}

async fn insert_event(
    registry: &Pool,
    run_id: i64,
    seq: i64,
    step: &str,
    status: &str,
    message: &RunText,
) -> Result<i64, TenancyError> {
    let mut event = ProvisioningEvent {
        id: Auto::default(),
        run_id,
        seq,
        step: step.to_owned(),
        status: status.to_owned(),
        message: message.as_str().to_owned(),
        at: Auto::default(),
    };
    event.insert(registry).await?;
    Ok(event.id.require()?)
}

/// The step of an event that holds media files a purge has to delete: a
/// [`MediaList`] as JSON. Not shown in the console: it can be long.
pub(crate) const MEDIA_LIST: &str = "media_list";

/// Media files a purge wrote down.
#[cfg(feature = "media")]
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub(crate) struct MediaList {
    /// The storage whose rows named them; `None` when it can't be told.
    pub(crate) place: Option<String>,
    /// With the run's other lists, these are all the storage had.
    pub(crate) complete: bool,
    /// `(disk, key)` of each file.
    pub(crate) files: Vec<(String, String)>,
}

/// What an earlier purge did to the storage it listed.
#[cfg(feature = "media")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fate {
    /// It never tried, or the drop failed: the storage stayed.
    Stayed,
    /// It dropped it.
    Dropped,
    /// It died in the drop.
    Unknown,
}

#[cfg(feature = "media")]
impl Fate {
    /// Read from the events of one run, in order.
    fn of(events: &[ProvisioningEvent]) -> Self {
        use super::operation::OperationStep as Step;
        let mut fate = Self::Stayed;
        for e in events {
            // Files are only deleted once the drop is through.
            if e.step == Step::PurgeMedia.as_str() {
                return Self::Dropped;
            }
            if e.step != Step::DropDatabase.as_str() && e.step != Step::DropSchema.as_str() {
                continue;
            }
            match e.status.as_str() {
                "ok" | STORAGE_GONE => return Self::Dropped,
                "started" => fate = Self::Unknown,
                _ => fate = Self::Stayed,
            }
        }
        fate
    }
}

/// The status of a drop step whose main storage is gone, while its siblings
/// or its login may still be there.
pub(crate) const STORAGE_GONE: &str = "info";

/// A list an earlier purge kept, by its event's id.
#[cfg(feature = "media")]
#[derive(Debug)]
pub(crate) struct KeptList {
    pub(crate) id: i64,
    pub(crate) fate: Fate,
    pub(crate) list: MediaList,
}

/// Keep `list` in run `run_id`; the event's id.
#[cfg(feature = "media")]
pub(crate) async fn append_media_list(
    registry: &Pool,
    run_id: i64,
    seq: i64,
    list: &MediaList,
) -> Result<i64, TenancyError> {
    let json = serde_json::to_string(list).map_err(|e| TenancyError::Validation(e.to_string()))?;
    insert_event(registry, run_id, seq, MEDIA_LIST, "info", &RunText(json)).await
}

/// The media lists the purges of `org_id` other than `run_id` kept.
#[cfg(feature = "media")]
pub(crate) async fn media_lists(
    registry: &Pool,
    org_id: i64,
    run_id: i64,
) -> Result<Vec<KeptList>, TenancyError> {
    let runs: Vec<i64> = ProvisioningRun::objects()
        .where_(ProvisioningRun::org_id.eq(Some(org_id)))
        .where_(ProvisioningRun::kind.eq(RunKind::Purge.as_str().to_owned()))
        .where_(ProvisioningRun::id.ne(run_id))
        .values_list_flat("id")
        .fetch_on::<i64>(registry)
        .await?;
    let mut out = Vec::new();
    for run in runs {
        let events = events_since(registry, run, 0).await?;
        let fate = Fate::of(&events);
        for e in events.iter().filter(|e| e.step == MEDIA_LIST) {
            let list = serde_json::from_str(&e.message).map_err(|why| {
                TenancyError::Validation(format!("a purge's media list is unreadable: {why}"))
            })?;
            let id = e.id.require()?;
            out.push(KeptList { id, fate, list });
        }
    }
    Ok(out)
}

/// Forget the lists `ids`: their files are gone, or listed anew.
#[cfg(feature = "media")]
pub(crate) async fn forget_media_lists(registry: &Pool, ids: Vec<i64>) -> Result<(), TenancyError> {
    for ids in ids.chunks(500) {
        let gone = ProvisioningEvent::objects()
            .where_(ProvisioningEvent::id.is_in(ids.to_vec()))
            .compile_delete()
            .map_err(ExecError::from)?;
        crate::sql::delete_pool(&gone, registry).await?;
    }
    Ok(())
}

/// Append one event after the run's last, for a note made once it closed.
///
/// # Errors
/// A registry read or write failure.
#[cfg(feature = "webhook")]
pub(crate) async fn append_note(
    registry: &Pool,
    run_id: i64,
    step: &str,
    status: &str,
    message: &RunText,
) -> Result<(), TenancyError> {
    let next = events_since(registry, run_id, 0)
        .await?
        .last()
        .map_or(0, |e| e.seq + 1);
    append_event_text(registry, run_id, next, step, status, message).await
}

/// Record that the `Org` row now exists, so a run that fails later
/// still says which tenant it half-made.
///
/// # Errors
/// A registry write failure.
pub async fn attach_org(registry: &Pool, run_id: i64, org_id: i64) -> Result<(), TenancyError> {
    crate::sql::update_pool(&attach_query(run_id, org_id)?, registry).await?;
    Ok(())
}

/// [`attach_org`] in the transaction that inserts the tenant, so a process
/// killed between the two leaves neither.
pub(crate) async fn attach_org_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    run_id: i64,
    org_id: i64,
) -> Result<(), ExecError> {
    crate::sql::update_tx(&attach_query(run_id, org_id)?, tx).await?;
    Ok(())
}

fn attach_query(run_id: i64, org_id: i64) -> Result<crate::core::UpdateQuery, ExecError> {
    ProvisioningRun::objects()
        .where_(ProvisioningRun::id.eq(run_id))
        .update()
        .set("org_id", org_id)
        .compile()
        .map_err(ExecError::from)
}

impl ProvisioningEvent {
    /// Whether a page lists it as a step: a media list is raw data, for a
    /// later purge only.
    pub(crate) fn is_step(&self) -> bool {
        self.step != MEDIA_LIST
    }
}

/// Close a run. Only a `running` run changes, so one already closed as
/// interrupted keeps that result.
///
/// # Errors
/// A registry write failure.
pub async fn finish_run_text(
    registry: &Pool,
    run_id: i64,
    state: RunState,
    error: Option<&RunText>,
) -> Result<(), TenancyError> {
    ProvisioningRun::objects()
        .where_(ProvisioningRun::id.eq(run_id))
        .where_(ProvisioningRun::state.eq(RunState::Running.as_str().to_owned()))
        .update()
        .set("state", state.as_str())
        .set("error", error.map(RunText::as_str))
        .set("finished_at", chrono::Utc::now())
        .execute(registry)
        .await?;
    Ok(())
}

/// Read a run by id.
///
/// # Errors
/// A registry read failure.
pub async fn run_by_id(
    registry: &Pool,
    run_id: i64,
) -> Result<Option<ProvisioningRun>, TenancyError> {
    Ok(ProvisioningRun::objects()
        .where_(ProvisioningRun::id.eq(run_id))
        .fetch(registry)
        .await?
        .into_iter()
        .next())
}

/// Find the run a caller's idempotency key already opened.
///
/// # Errors
/// A registry read failure.
pub async fn run_by_idempotency_key(
    registry: &Pool,
    key: &str,
) -> Result<Option<ProvisioningRun>, TenancyError> {
    Ok(ProvisioningRun::objects()
        .where_(ProvisioningRun::idempotency_key.eq(Some(key.to_owned())))
        .fetch(registry)
        .await?
        .into_iter()
        .next())
}

/// Replay a run's events, in order, from `after_seq` exclusive.
///
/// `after_seq` of 0 is the whole log — what a fresh subscriber wants.
/// A reconnecting one passes the last `seq` it saw (its
/// `Last-Event-ID`) and gets only what it missed.
///
/// # Errors
/// A registry read failure.
pub async fn events_since(
    registry: &Pool,
    run_id: i64,
    after_seq: i64,
) -> Result<Vec<ProvisioningEvent>, TenancyError> {
    Ok(ProvisioningEvent::objects()
        .where_(ProvisioningEvent::run_id.eq(run_id))
        .where_(ProvisioningEvent::seq.gt(after_seq))
        // Ascending — the bool is `desc`. A replay handed back newest
        // first is not a replay.
        .order_by(&[("seq", false)])
        .fetch(registry)
        .await?)
}

/// Open a run for a migration.
///
/// `slug` names one tenant, or `None` for every active tenant — a batch
/// stores an empty slug, and the events name each tenant as they go.
/// The storage/backend columns stay empty for the same reason: a batch
/// spans tenants that do not agree on either.
///
/// # Errors
/// Driver / insert failures.
pub async fn open_migrate_run(
    registry: &Pool,
    slug: Option<&str>,
    requested_by: Option<&str>,
) -> Result<ProvisioningRun, TenancyError> {
    let mut run = ProvisioningRun {
        id: Auto::default(),
        kind: RunKind::Migrate.as_str().to_owned(),
        slug: slug.unwrap_or_default().to_owned(),
        org_id: None,
        state: RunState::Running.as_str().to_owned(),
        storage_mode: String::new(),
        backend_kind: String::new(),
        database_url: None,
        requested_by: requested_by.map(ToOwned::to_owned),
        idempotency_key: None,
        error: None,
        started_at: Auto::default(),
        finished_at: None,
    };
    run.insert(registry).await?;
    Ok(run)
}

/// Open a run of `kind` for work on an existing tenant: a purge or a
/// password rotation. Refused while another one runs for the same tenant.
///
/// # Errors
/// Driver / insert failures, or a refusal naming the running run.
pub async fn open_operation_run(
    registry: &Pool,
    kind: RunKind,
    org: &crate::core::tenant::Org,
    requested_by: Option<&str>,
) -> Result<ProvisioningRun, TenancyError> {
    use crate::sql::FetcherTx as _;
    // One open at a time per tenant: the Org row's lock (SQLite: the write
    // lock) makes a second open wait, then see the first one's run.
    let mut tx = crate::sql::own_transaction(registry).await?;
    crate::core::tenant::Org::objects()
        .where_(crate::core::tenant::Org::id.eq(org.id.require()?))
        .select_for_update()
        .fetch_tx(&mut tx)
        .await?;
    let run = insert_operation_run(&mut tx, kind, org, requested_by).await?;
    let id = run.id.require()?;
    let earlier: Vec<ProvisioningRun> = ProvisioningRun::objects()
        .where_(ProvisioningRun::org_id.eq(org.id.get().copied()))
        .where_(ProvisioningRun::state.eq(RunState::Running.as_str().to_owned()))
        .where_(ProvisioningRun::id.lt(id))
        .fetch_tx(&mut tx)
        .await?;
    tx.commit().await?;
    for other in earlier {
        let operation = matches!(
            RunKind::parse(&other.kind),
            RunKind::Purge
                | RunKind::RotatePassword
                | RunKind::AdoptLogin
                | RunKind::RotateLogin
                | RunKind::Setup
                | RunKind::MoveStorage
        );
        if operation && !close_if_stale(registry, &other).await? {
            let run = other.id.require()?;
            let mut why = format!(
                "another purge, password change, setup or storage move (run {run}) is running for \
                 this tenant; wait for it"
            );
            why.push_str(&retry_hint(registry, &other).await?);
            let why = RunText(why);
            finish_run_text(registry, id, RunState::Failed, Some(&why)).await?;
            return Err(TenancyError::Validation(why.0));
        }
    }
    Ok(run)
}

async fn insert_operation_run(
    tx: &mut crate::sql::PoolTx<'_>,
    kind: RunKind,
    org: &crate::core::tenant::Org,
    requested_by: Option<&str>,
) -> Result<ProvisioningRun, TenancyError> {
    let mut run = ProvisioningRun {
        id: Auto::default(),
        kind: kind.as_str().to_owned(),
        slug: org.slug.clone(),
        org_id: org.id.get().copied(),
        state: RunState::Running.as_str().to_owned(),
        storage_mode: org.storage_mode.as_str().to_owned(),
        backend_kind: org.backend_kind.as_str().to_owned(),
        database_url: None,
        requested_by: requested_by.map(ToOwned::to_owned),
        idempotency_key: None,
        error: None,
        started_at: Auto::default(),
        finished_at: None,
    };
    run.insert_tx(tx).await?;
    Ok(run)
}

/// The most recent runs, newest first.
///
/// A run is reachable by id and nothing enumerated them, so a console
/// could show a run only while its redirect was still in the address
/// bar — navigate away and the record survived in the table but not in
/// anybody's reach. That is the opposite of why the table is persisted.
///
/// `limit` is a page size rather than a promise to return everything:
/// the table grows with provisioning activity and a console asking for
/// "recent" wants a screenful.
///
/// # Errors
/// Driver / query failures.
pub async fn recent_runs(
    registry: &Pool,
    limit: i64,
    offset: i64,
) -> Result<Vec<ProvisioningRun>, TenancyError> {
    recent_runs_filtered(registry, None, None, limit, offset).await
}

/// As [`recent_runs`], narrowed to one `kind` and/or `state`.
///
/// The filter belongs in the query, not in a `.filter()` on the result:
/// filtering a page of the newest N reports "none" whenever the newest N
/// happen to be a different kind, which is exactly the answer nobody wants
/// while looking for the migration run that failed last week.
///
/// # Errors
/// Driver / query failures.
pub async fn recent_runs_filtered(
    registry: &Pool,
    kind: Option<&str>,
    state: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<ProvisioningRun>, TenancyError> {
    let mut q = ProvisioningRun::objects();
    if let Some(k) = kind {
        q = q.where_(ProvisioningRun::kind.eq(k.to_owned()));
    }
    if let Some(s) = state {
        q = q.where_(ProvisioningRun::state.eq(s.to_owned()));
    }
    Ok(q
        // Descending — the bool is `desc`, and "recent" means the run
        // somebody just started is the one at the top.
        .order_by(&[("id", true)])
        .limit(limit)
        .offset(offset)
        .fetch(registry)
        .await?)
}

/// A `running` run with no event for this long is taken to be dead:
/// runs are detached tasks, so a deploy kills them mid-way.
pub const STALE_RUN_AFTER: Duration = Duration::from_secs(3600);

/// The run is `running` and nothing has happened to it for `after`.
async fn is_stale(
    registry: &Pool,
    run: &ProvisioningRun,
    after: Duration,
) -> Result<bool, TenancyError> {
    if RunState::parse(&run.state) != RunState::Running {
        return Ok(false);
    }
    let Some(last) = last_sign_of(registry, run).await? else {
        return Ok(false);
    };
    Ok(chrono::Utc::now() - last > stale_after(after))
}

fn stale_after(after: Duration) -> chrono::Duration {
    chrono::Duration::from_std(after).unwrap_or(chrono::Duration::MAX)
}

/// When `run` last recorded something, or started.
async fn last_sign_of(
    registry: &Pool,
    run: &ProvisioningRun,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, TenancyError> {
    let last_event = ProvisioningEvent::objects()
        .where_(ProvisioningEvent::run_id.eq(run.id.require()?))
        .order_by(&[("seq", true)])
        .limit(1)
        .fetch(registry)
        .await?
        .into_iter()
        .next()
        .and_then(|e| e.at.get().copied());
    Ok(last_event.or_else(|| run.started_at.get().copied()))
}

/// The end of a refusal because of a `running` run: its last step, and when
/// to try again. Empty when the run recorded no time.
async fn retry_hint(registry: &Pool, run: &ProvisioningRun) -> Result<String, TenancyError> {
    let Some(last) = last_sign_of(registry, run).await? else {
        return Ok(String::new());
    };
    let retry = last + stale_after(STALE_RUN_AFTER);
    let at = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%d %H:%M:%S UTC");
    Ok(format!(
        ". Its last step was at {}. If its process has stopped, try again after {}",
        at(last),
        // Shown without its fraction, which still counts.
        at(retry + chrono::Duration::seconds(1)),
    ))
}

/// Close `run` as failed if it is still `running`, and free its
/// idempotency key so a retry can open a new run. Guarded on the state,
/// so a run that finished meanwhile keeps its result.
async fn close_interrupted(registry: &Pool, id: i64) -> Result<bool, TenancyError> {
    let n = ProvisioningRun::objects()
        .where_(ProvisioningRun::id.eq(id))
        .where_(ProvisioningRun::state.eq(RunState::Running.as_str().to_owned()))
        .update()
        .set("state", RunState::Failed.as_str())
        .set(
            "error",
            Some("interrupted: the process running it stopped before it finished"),
        )
        .set("finished_at", chrono::Utc::now())
        .set("idempotency_key", None::<String>)
        .execute(registry)
        .await?;
    Ok(n > 0)
}

/// Close `run` as interrupted if it is stale, so a viewer is not shown a
/// dead run as `running`. `true` when it was closed.
///
/// # Errors
/// A registry read or write failure.
pub(crate) async fn close_if_stale(
    registry: &Pool,
    run: &ProvisioningRun,
) -> Result<bool, TenancyError> {
    if !is_stale(registry, run, STALE_RUN_AFTER).await? {
        return Ok(false);
    }
    close_interrupted(registry, run.id.require()?).await
}

/// Close every `running` run with no progress for `after` (see
/// [`STALE_RUN_AFTER`]). Called at boot. Returns how many were closed.
///
/// # Errors
/// A registry read or write failure.
pub async fn reap_stale_runs(registry: &Pool, after: Duration) -> Result<usize, TenancyError> {
    let running: Vec<ProvisioningRun> = ProvisioningRun::objects()
        .where_(ProvisioningRun::state.eq(RunState::Running.as_str().to_owned()))
        .fetch(registry)
        .await?;
    let mut closed = 0;
    for run in running {
        if is_stale(registry, &run, after).await?
            && close_interrupted(registry, run.id.require()?).await?
        {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Whether a provision run for `slug` is still running, so a name-only
/// create must not pick that slug too.
///
/// # Errors
/// A registry read failure.
pub(crate) async fn slug_has_open_run(registry: &Pool, slug: &str) -> Result<bool, TenancyError> {
    Ok(ProvisioningRun::objects()
        .where_(ProvisioningRun::slug.eq(slug.to_owned()))
        .where_(ProvisioningRun::kind.eq(RunKind::Provision.as_str().to_owned()))
        .where_(ProvisioningRun::state.eq(RunState::Running.as_str().to_owned()))
        .first(registry)
        .await?
        .is_some())
}

/// Whether a delivery carrying `run`'s idempotency key may start over:
/// the run failed, or has been `running` with no event for `stale_after`
/// (closed here). Frees the key.
///
/// # Errors
/// A registry read or write failure.
pub async fn release_for_retry(
    registry: &Pool,
    run: &ProvisioningRun,
    stale_after: Duration,
) -> Result<bool, TenancyError> {
    let Some(id) = run.id.get().copied() else {
        return Ok(false);
    };
    if is_stale(registry, run, stale_after).await? {
        return close_interrupted(registry, id).await;
    }
    if RunState::parse(&run.state) != RunState::Failed {
        return Ok(false);
    }
    let n = ProvisioningRun::objects()
        .where_(ProvisioningRun::id.eq(id))
        .where_(ProvisioningRun::state.eq(RunState::Failed.as_str().to_owned()))
        .update()
        .set("idempotency_key", None::<String>)
        .execute(registry)
        .await?;
    Ok(n > 0)
}

/// The provision run that created `org_id` did not finish, so a retry
/// may pick the tenant up where it stopped. An operator edit of an active org,
/// an activation or a deactivation unlinks the run.
///
/// # Errors
/// A registry read failure.
pub async fn org_left_by_failed_run(registry: &Pool, org_id: i64) -> Result<bool, TenancyError> {
    Ok(failed_creator_run(registry, org_id).await?.is_some())
}

/// The failed run [`org_left_by_failed_run`] means, for a link to it.
pub(crate) async fn failed_creator_run(
    registry: &Pool,
    org_id: i64,
) -> Result<Option<ProvisioningRun>, TenancyError> {
    Ok(match unfinished_creator(registry, org_id).await? {
        Some(UnfinishedCreator::Failed(run)) => Some(run),
        _ => None,
    })
}

/// The run that created a tenant and did not finish it.
pub(crate) enum UnfinishedCreator {
    /// It ended: a resume may finish the tenant.
    Failed(ProvisioningRun),
    /// It works, or its process was killed less than [`STALE_RUN_AFTER`]
    /// ago; holds the refusal to show.
    Running(String),
}

/// The provision run that created `org_id`, unless it succeeded or was
/// unlinked. A dead one is closed as failed first, so nobody has to wait
/// for the next boot.
pub(crate) async fn unfinished_creator(
    registry: &Pool,
    org_id: i64,
) -> Result<Option<UnfinishedCreator>, TenancyError> {
    let creator = creator_run(org_id)
        .fetch(registry)
        .await?
        .into_iter()
        .next();
    let Some(run) = creator else {
        return Ok(None);
    };
    Ok(match RunState::parse(&run.state) {
        RunState::Failed => Some(UnfinishedCreator::Failed(run)),
        RunState::Running if close_if_stale(registry, &run).await? => {
            Some(UnfinishedCreator::Failed(run))
        }
        RunState::Running => Some(UnfinishedCreator::Running(format!(
            "provision run #{} of tenant `{}` may still be running{}",
            run.id.require()?,
            run.slug,
            retry_hint(registry, &run).await?
        ))),
        RunState::Pending | RunState::Succeeded => None,
    })
}

/// The provision run that created `org_id`: its first one.
fn creator_run(org_id: i64) -> crate::query::QuerySet<ProvisioningRun> {
    ProvisioningRun::objects()
        .where_(ProvisioningRun::org_id.eq(Some(org_id)))
        .where_(ProvisioningRun::kind.eq(RunKind::Provision.as_str().to_owned()))
        .order_by(&[("id", false)])
        .limit(1)
}

/// Why `run`, which failed, keeps its tenant from being activated.
pub(crate) fn left_inactive(run: &ProvisioningRun) -> String {
    let (slug, id) = (&run.slug, run.id.get().copied().unwrap_or_default());
    format!(
        "tenant `{slug}` was left inactive by failed provision run #{id}; resume that run \
         (console run page, or `create-tenant {slug} --resume`) instead of activating it"
    )
}

/// Inside the write that activates `org_id`: why it may not go live, if its
/// create did not finish. It closes no dead run, as [`unfinished_creator`]
/// does, since the write's transaction may still roll back.
#[cfg(feature = "admin")]
pub(crate) async fn activation_refused_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    org_id: i64,
) -> Result<Option<String>, ExecError> {
    use crate::sql::FetcherTx as _;
    let run = creator_run(org_id).fetch_tx(tx).await?.into_iter().next();
    Ok(run.and_then(|run| match RunState::parse(&run.state) {
        RunState::Failed => Some(left_inactive(&run)),
        RunState::Running => Some(format!(
            "provision run #{} of tenant `{}` has not finished; its run page says when it can \
             be resumed",
            run.id.get().copied().unwrap_or_default(),
            run.slug
        )),
        RunState::Pending | RunState::Succeeded => None,
    }))
}

/// Unlink `org_id` from every provision run that did not succeed: a running
/// one can still end failed. Called once the org is live, or was until now, so
/// a retry never resumes it and an old failure never keeps it off.
pub(crate) fn forget_unsucceeded_runs(org_id: i64) -> Result<crate::core::UpdateQuery, ExecError> {
    ProvisioningRun::objects()
        .where_(ProvisioningRun::org_id.eq(Some(org_id)))
        .where_(ProvisioningRun::kind.eq(RunKind::Provision.as_str().to_owned()))
        .where_(ProvisioningRun::state.ne(RunState::Succeeded.as_str().to_owned()))
        .update()
        .set("org_id", None::<i64>)
        .compile()
        .map_err(ExecError::from)
}

/// [`forget_unsucceeded_runs`], run on its own.
pub(crate) async fn unlink_unsucceeded_runs(registry: &Pool, org_id: i64) -> Result<(), ExecError> {
    crate::sql::update_pool(&forget_unsucceeded_runs(org_id)?, registry).await?;
    Ok(())
}

/// Delete finished runs older than `cutoff`, and their events. A failed run
/// linked to a tenant stays: a create that keeps it switched off, or what a
/// later purge or adopt still has to finish.
///
/// Runs are append-only and one per tenant creation, so the table grows
/// with provisioning activity and nothing removes it. Unfinished runs
/// are never pruned regardless of age — one stuck in `running` is
/// evidence of a pod that died mid-provision, which is exactly what
/// someone will come looking for.
///
/// Returns how many runs were removed.
///
/// # Errors
/// A registry write failure.
pub async fn prune_runs(
    registry: &Pool,
    cutoff: chrono::DateTime<chrono::Utc>,
) -> Result<usize, TenancyError> {
    let stale: Vec<ProvisioningRun> = ProvisioningRun::objects()
        .where_(ProvisioningRun::finished_at.lt(Some(cutoff)))
        .fetch(registry)
        .await?;

    let mut removed = 0;
    for run in stale {
        let Some(id) = run.id.get().copied() else {
            continue;
        };
        if run.org_id.is_some() && RunState::parse(&run.state) == RunState::Failed {
            continue;
        }
        // Children first: the FK points this way, and a database with
        // it enforced would refuse the parent delete otherwise.
        //
        // Row at a time because the ORM has no queryset-level delete
        // through a `Pool`. Acceptable here — this is a maintenance
        // verb over a couple of dozen events per run, not a request
        // path — but it is why `prune_runs` is not something to call
        // in a loop.
        let events: Vec<ProvisioningEvent> = ProvisioningEvent::objects()
            .where_(ProvisioningEvent::run_id.eq(id))
            .fetch(registry)
            .await?;
        for event in events {
            event.delete(registry).await?;
        }
        run.delete(registry).await?;
        removed += 1;
    }
    Ok(removed)
}

#[cfg(test)]
mod run_kind_tests {
    use super::RunKind;

    /// Every kind reads back as itself; pre-0.96 rotation rows still parse.
    #[test]
    fn every_kind_round_trips() {
        for k in RunKind::ALL {
            assert_eq!(RunKind::parse(k.as_str()), k);
        }
        assert_eq!(RunKind::parse("rotate_password"), RunKind::RotatePassword);
        assert_eq!(RunKind::parse("adopt_login"), RunKind::AdoptLogin);
        assert_eq!(RunKind::parse("rotate_login"), RunKind::RotateLogin);
    }
}
