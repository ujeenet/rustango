//! Standing up a tenant: the steps, in order, with no terminal in
//! them.
//!
//! The `create-tenant` verb keeps only what is a CLI's job: turning
//! `argv` into a [`ProvisionRequest`], and printing
//! [`ProvisionEvent`]s. An HTTP handler, a webhook or a job can drive
//! the same sequence.
//!
//! ## The steps
//!
//! 1. [`Validate`][step] — slug, mode and backend agree with each
//!    other and with this build.
//! 2. [`CheckConnection`][step] — reach the tenant's database and
//!    prove this role can create tables there, **before** anything is
//!    written. See [`preflight`](crate::tenancy::preflight). Schema
//!    mode skips it; those tenants live in the registry's own
//!    database.
//! 3. [`ProvisionStorage`][step] — `CREATE SCHEMA` for schema mode,
//!    refusing one that exists. A failed `INSERT` drops it again.
//! 4. [`RegisterOrg`][step] — the `rustango_orgs` row, written
//!    **inactive**.
//! 5. [`Migrate`][step] — this tenant's schema, via
//!    [`tenant_migrate::migrate_one_tenant`].
//! 6. [`CreateAdmin`][step] — the requested first admin, if any. See
//!    [`first_admin`](crate::tenancy::first_admin).
//! 7. [`Activate`][step] — set `active`, and the tenant starts
//!    resolving.
//!
//! ## What a failed run leaves behind
//!
//! The row is written inactive and activated last, so a
//! half-provisioned tenant serves nothing: the resolver filters on
//! `active`. No tenant ever resolves to a database with no schema.
//!
//! A run that fails at migrate leaves an inactive `Org` row and
//! whatever schema was created. The row stays on purpose: an operator
//! needs to see what was half-made, and rolling back is not always
//! possible once a schema exists.
//!
//! So `active = false` now means either "suspended" or "never
//! finished". The resolver treats both the same way. To tell them
//! apart, read [`provision_store`](crate::tenancy::provision_store).
//!
//! ## On a saved server
//!
//! [`DatabaseSource::Server`](crate::tenancy::provision::DatabaseSource::Server) makes storage three steps: create the
//! database named as the slug, create its own login, grant it that
//! database. The connection check probes the server's admin rights first.
//! The database is recorded in [`TenantDatabase`](crate::tenancy::TenantDatabase).
//! Any later failure drops what the run made and the row, so nothing is
//! left to resume. If that drop fails, the record and inactive row stay.
//!
//! [`ProvisionRequest`]: crate::tenancy::provision::ProvisionRequest
//! [`ProvisionEvent`]: crate::tenancy::provision::ProvisionEvent
//! [step]: crate::tenancy::provision::ProvisionStep
//! [`tenant_migrate::migrate_one_tenant`]: crate::tenancy::migrate::migrate_one_tenant

use crate::core::TextEnum as _;
use std::path::Path;

use crate::core::Column as _;
use crate::migrate::file::Migration;
use crate::sql::{Auto, FetcherPool};

use super::error::{TakenName, TenancyError};
use super::migrate as tenant_migrate;
use super::pools::TenantPools;
use super::preflight;
use super::provision_store::RunText;
use super::secrets::{SecretsResolver, TenantSecrets};
use super::SchemaName;
use crate::core::tenant::{BackendKind, Org, StorageMode};
use crate::tenancy::TenantDb;

/// Everything needed to stand up one tenant.
///
/// The CLI's `--no-migrate` flag is
/// [`run_migrations`](Self::run_migrations) here: a negative flag reads
/// well on a command line and badly on a field.
///
/// `Debug` is safe: [`DatabaseSource`] masks the URL's password.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ProvisionRequest {
    /// Globally unique. Also the default schema name, display name, and
    /// subdomain label.
    pub slug: String,
    pub storage: TenantStorage,
    /// `None` takes the registry's. Anything else must equal it: tenant
    /// pools open with the registry's driver.
    pub backend: Option<BackendKind>,
    /// Defaults to the slug.
    pub display_name: Option<String>,
    /// Defaults to `<slug>.<RUSTANGO_APEX_DOMAIN>` when that env var is
    /// set and no `path_prefix` is given, and to nothing otherwise.
    pub host_pattern: Option<String>,
    pub port: Option<i32>,
    pub path_prefix: Option<String>,
    /// Run the tenant's migrations once the row is in place.
    pub run_migrations: bool,
    /// How hard to check the target database before writing anything.
    /// Defaults to a full check including the write probe — see
    /// [`preflight`] for why a bare `SELECT 1` is not enough.
    pub preflight: preflight::Preflight,
    /// A superuser to create after the migrations, before the tenant goes live.
    pub first_admin: Option<super::first_admin::FirstAdmin>,
    /// The database to create on a saved server. `None` takes the app's
    /// rule (`[tenancy.provision] database_name`, or
    /// [`TenantPools::tenant_database_name`](super::TenantPools::tenant_database_name)),
    /// else the slug.
    pub database_name: Option<String>,
    /// Set when the slug was made from the display name, so a lost race
    /// makes the next one.
    pub(crate) picked: Option<super::provision_hooks::PickedSlug>,
}

with_setters!(ProvisionRequest {
    with_slug => slug: String,
    with_storage => storage: TenantStorage,
    with_backend => backend: Option<BackendKind>,
    with_display_name => display_name: Option<String>,
    with_host_pattern => host_pattern: Option<String>,
    with_port => port: Option<i32>,
    with_path_prefix => path_prefix: Option<String>,
    with_run_migrations => run_migrations: bool,
    with_preflight => preflight: preflight::Preflight,
    with_first_admin => first_admin: Option<super::first_admin::FirstAdmin>,
    with_database_name => database_name: Option<String>,
});

/// Where a tenant's tables live.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TenantStorage {
    /// A schema in the registry's database, named by the slug when `None`.
    Schema(Option<String>),
    /// A database of its own.
    Database(DatabaseSource),
}

/// Where a database-mode tenant's database comes from.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DatabaseSource {
    /// One that exists: a connection URL or a secret reference.
    Url(String),
    /// Create one, with its own login, on the saved
    /// [`DbServer`](super::DbServer) of this name. It is named by
    /// [`ProvisionRequest::database_name`], the app's rule, else the slug.
    /// An empty name means the default server: `[tenancy.provision]
    /// default_server`, or the only active one.
    Server(String),
}

impl std::fmt::Debug for DatabaseSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Url(u) => f
                .debug_tuple("Url")
                .field(&crate::sql::connect_diagnosis::redact(u))
                .finish(),
            Self::Server(s) => f.debug_tuple("Server").field(s).finish(),
        }
    }
}

impl TenantStorage {
    #[must_use]
    pub fn mode(&self) -> StorageMode {
        match self {
            Self::Schema(_) => StorageMode::Schema,
            Self::Database(_) => StorageMode::Database,
        }
    }
}

impl ProvisionRequest {
    /// A request with everything but the slug and storage defaulted.
    #[must_use]
    pub fn new(slug: impl Into<String>, storage: TenantStorage) -> Self {
        Self {
            slug: slug.into(),
            storage,
            backend: None,
            display_name: None,
            host_pattern: None,
            port: None,
            path_prefix: None,
            run_migrations: true,
            preflight: preflight::Preflight::default(),
            first_admin: None,
            database_name: None,
            picked: None,
        }
    }

    /// Whether another slug gets past `taken`: this one was made from a name
    /// and gave the taken name. A database that exists is the caller's
    /// choice, so its tenant is never tried under another slug.
    fn repick_helps(&self, taken: &TakenName) -> bool {
        let made = self
            .picked
            .as_ref()
            .is_some_and(|p| p.slug() == self.slug && p.tries_left());
        made && match (&self.storage, taken) {
            (TenantStorage::Database(DatabaseSource::Url(_)), _) => false,
            (_, TakenName::Slug(_) | TakenName::SlugInProgress { .. }) => true,
            (TenantStorage::Schema(named), TakenName::Schema(_)) => named.is_none(),
            (
                TenantStorage::Database(DatabaseSource::Server(_)),
                TakenName::Database(_)
                | TakenName::DatabaseOf { .. }
                | TakenName::DatabaseInProgress { .. }
                | TakenName::Login(_),
            ) => self.database_name.is_none(),
            _ => false,
        }
    }

    /// This request under its next slug, when `e` says another create took
    /// the one it made. `Err` gives `e` back.
    async fn after_taken(
        &self,
        registry: &crate::sql::Pool,
        e: TenancyError,
    ) -> Result<Self, TenancyError> {
        match (&e, &self.picked) {
            (TenancyError::Taken(taken), Some(picked)) if self.repick_helps(taken) => {
                picked.clone().again(registry, self).await
            }
            _ => Err(e),
        }
    }

    /// A tenant called `display_name`, with everything else filled in when
    /// it runs: a free slug made from the name ([`slug_from_name`](super::provision_hooks::slug_from_name)),
    /// a new database on the default saved server (`[tenancy.provision]
    /// default_server`, or the only active one), named by the app's rule.
    /// With no server to use, a Postgres registry gives a schema instead.
    #[must_use]
    pub fn named(display_name: impl Into<String>) -> Self {
        Self {
            display_name: Some(display_name.into()),
            ..Self::new(
                String::new(),
                TenantStorage::Database(DatabaseSource::Server(String::new())),
            )
        }
    }

    /// A tenant in a database that exists.
    #[must_use]
    pub fn database(slug: impl Into<String>, database_url: impl Into<String>) -> Self {
        Self::new(
            slug,
            TenantStorage::Database(DatabaseSource::Url(database_url.into())),
        )
    }

    /// A tenant in a new database on the saved server `server`.
    #[must_use]
    pub fn on_server(slug: impl Into<String>, server: impl Into<String>) -> Self {
        Self::new(
            slug,
            TenantStorage::Database(DatabaseSource::Server(server.into())),
        )
    }

    #[must_use]
    pub fn mode(&self) -> StorageMode {
        self.storage.mode()
    }

    /// The URL or reference of an existing database, if that is the source.
    #[must_use]
    pub fn database_url(&self) -> Option<&str> {
        match &self.storage {
            TenantStorage::Database(DatabaseSource::Url(u)) => Some(u),
            _ => None,
        }
    }

    /// The saved server to create the database on, if that is the source.
    #[must_use]
    pub fn server(&self) -> Option<&str> {
        match &self.storage {
            TenantStorage::Database(DatabaseSource::Server(s)) => Some(s),
            _ => None,
        }
    }

    /// [`Self::backend`], or `registry`'s when unset.
    #[must_use]
    pub fn backend_on(&self, registry: &crate::sql::Pool) -> BackendKind {
        self.backend.unwrap_or_else(|| BackendKind::of(registry))
    }
}

/// One stage of provisioning, reportable on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProvisionStep {
    /// Slug is free; mode, backend and build agree.
    Validate,
    /// Reach the target database, and prove this role can create
    /// tables in it, before anything is written.
    CheckConnection,
    /// `CREATE SCHEMA` for schema-mode. Nothing to do for an existing
    /// database.
    ProvisionStorage,
    /// Create the tenant's database on a saved server.
    CreateDatabase,
    /// Create its own login, with a random password.
    CreateLogin,
    /// Grant that login its database, and nothing else.
    Grant,
    /// Sign in as the new login, before anything is registered.
    CheckLogin,
    /// Insert the `rustango_orgs` row — **inactive**, so nothing routes
    /// to the tenant until its schema is in place.
    RegisterOrg,
    /// Apply the tenant's migrations.
    Migrate,
    /// Create the requested first admin, a superuser with no usable
    /// password until they set one.
    CreateAdmin,
    /// Set `active`, after which the tenant resolves. Last on purpose,
    /// so a half-provisioned tenant never serves a request.
    Activate,
    /// Undo a failed run on a saved server: drop the database and login
    /// it made, and the tenant row.
    Rollback,
    /// The app's [`on_tenant_provisioned`](super::TenantPools::on_tenant_provisioned)
    /// hooks, after the first admin and before `Activate`. Each of their
    /// own steps is logged as `app:<name>`.
    AppSetup,
    /// A database a setup hook made with
    /// [`ProvisionContext::create_database`](super::provision_hooks::ProvisionContext::create_database).
    AppDatabase,
    /// Undo what the setup hooks made, when the run fails after them.
    AppRollback,
}

/// How a step went.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StepStatus {
    Started,
    Ok,
    /// Nothing to do, and why. Separate from `Ok` so a console can grey
    /// the step out instead of claiming work that never happened.
    Skipped(String),
    /// The run stops here.
    Failed(String),
}

/// Something that happened while provisioning.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProvisionEvent {
    Step {
        step: ProvisionStep,
        status: StepStatus,
    },
    /// The row landed and the tenant now resolves. Separate from
    /// `Step { RegisterOrg, Ok }` because it carries the id, which is
    /// the one thing a caller cannot compute for itself.
    Registered { org_id: i64 },
    /// A migration event from the tenant's own run, passed straight
    /// through, so a watcher sees what `manage migrate` prints.
    Migration(tenant_migrate::TenantMigrationEvent),
    /// A step of an app's setup hook: `app:<name>`, or `app_database`.
    App { step: String, status: StepStatus },
    /// The name the new database on a saved server gets, before it is made.
    DatabaseNamed { name: String },
    /// Another create took the slug made from the name; the run goes on
    /// with this one.
    SlugChanged { slug: String },
}

/// Receives [`ProvisionEvent`]s as a run progresses.
///
/// Implemented for any `Fn(ProvisionEvent)`, so a closure works.
/// **Must not block**: migration events reach it while the tenant's
/// migrate lock is held. See [`crate::migrate::progress`].
pub trait ProvisionObserver: Send + Sync {
    /// Handle one event. Must return promptly and must not panic.
    fn on_event(&self, event: ProvisionEvent);
}

impl<F> ProvisionObserver for F
where
    F: Fn(ProvisionEvent) + Send + Sync,
{
    fn on_event(&self, event: ProvisionEvent) {
        self(event);
    }
}

/// What the tenant's migration step did.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum MigrationsOutcome {
    /// The caller asked for no migrations.
    Skipped,
    /// The batch ran but reported nothing for this tenant, usually a
    /// migrations directory with nothing tenant-scoped in it.
    NotMatched,
    Applied(Vec<Migration>),
    /// The tenant's migrations failed. Not an `Err`, because the org
    /// row exists and the caller must hear about it.
    Failed(String),
}

/// The result of a completed provisioning run.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ProvisionOutcome {
    pub org_id: i64,
    pub slug: String,
    pub mode: StorageMode,
    pub migrations: MigrationsOutcome,
    /// The first admin, when the request asked for one.
    pub first_admin: Option<super::first_admin::CreatedAdmin>,
}

/// Where a run reports: the caller's observer, and optionally the
/// durable store.
///
/// Step transitions are written as they happen, with no lock held, so
/// another pod can follow a run in progress.
///
/// Migration events are buffered instead. They arrive from inside the
/// migrate lock (see [`crate::migrate::progress`]), and awaiting a
/// registry write there would hold that lock while other pods queue
/// behind it. They are flushed when the migrate step ends.
///
/// So a watcher sees `Migrate: started`, a pause, then the whole
/// per-migration log at once.
pub(super) struct Reporter<'a> {
    observer: Option<&'a dyn ProvisionObserver>,
    store: Option<RunStore<'a>>,
    /// Pick up a tenant a failed run left inactive, instead of refusing
    /// its slug.
    resume: bool,
    /// The request being tried: a name it may still replace is no failure.
    trying: Option<ProvisionRequest>,
}

struct RunStore<'a> {
    registry: &'a crate::sql::Pool,
    run_id: i64,
    /// Names the run in the log line of a withheld failure.
    slug: String,
    log: super::provision_store::RunLog,
    /// The operator-safe text of the last failure, for the run's `error`.
    failure: std::sync::Mutex<Option<RunText>>,
    /// Next `seq`. Dense and per-run, because `Last-Event-ID` counts
    /// from it.
    seq: std::sync::atomic::AtomicI64,
    buffered: std::sync::Mutex<Vec<(&'static str, &'static str, RunText)>>,
}

/// A step transition the store may record. No `Failed`: a failure goes
/// through [`Reporter::fail`], which withholds its cause.
enum Progress {
    Started,
    Ok,
    /// `Ok`, with what was done.
    Done(RunText),
    Skipped(&'static str),
}

impl Progress {
    fn status(&self) -> StepStatus {
        match self {
            Self::Started => StepStatus::Started,
            Self::Ok | Self::Done(_) => StepStatus::Ok,
            Self::Skipped(why) => StepStatus::Skipped((*why).to_owned()),
        }
    }
}

impl<'a> Reporter<'a> {
    pub(super) fn new(observer: Option<&'a dyn ProvisionObserver>) -> Self {
        Self {
            observer,
            store: None,
            resume: false,
            trying: None,
        }
    }

    /// Go on with `request`, whose slug replaces a taken one.
    async fn renamed(&mut self, request: &ProvisionRequest) {
        if let Some(store) = &mut self.store {
            store.slug = request.slug.clone();
            if let Err(e) =
                super::provision_store::rename_run(store.registry, store.run_id, &request.slug)
                    .await
            {
                tracing::warn!(target: "rustango::tenancy::provision", error = %e, "could not record the run's new slug");
            }
        }
        self.notify(ProvisionEvent::SlugChanged {
            slug: request.slug.clone(),
        });
    }

    /// Also persist to `run_id` in the registry.
    pub(super) fn persisting(
        mut self,
        registry: &'a crate::sql::Pool,
        run_id: i64,
        slug: &str,
    ) -> Self {
        self.store = Some(RunStore {
            registry,
            run_id,
            slug: slug.to_owned(),
            log: super::provision_store::RunLog::new(run_id),
            failure: std::sync::Mutex::new(None),
            seq: std::sync::atomic::AtomicI64::new(1),
            buffered: std::sync::Mutex::new(Vec::new()),
        });
        self
    }

    /// The run these steps are recorded in.
    fn run_id(&self) -> Option<i64> {
        self.store.as_ref().map(|s| s.run_id)
    }

    /// Link the Org a resume picks up to this run, so a retry can tell which
    /// run made it. A new Org is linked as it is inserted.
    async fn registered(&self, org_id: i64) {
        let Some(store) = &self.store else {
            return;
        };
        let attach = || super::provision_store::attach_org(store.registry, store.run_id, org_id);
        // One retry: this is the run's only org link.
        if let Err(e) = match attach().await {
            Err(_) => attach().await,
            ok => ok,
        } {
            tracing::warn!(target: "rustango::tenancy::provision", error = %e, "could not attach org id to run");
        }
    }

    fn notify(&self, event: ProvisionEvent) {
        if let Some(observer) = self.observer {
            observer.on_event(event);
        }
    }

    /// Write one row now. Failures are logged, never propagated: the
    /// record of a provisioning run must not be what fails it.
    async fn write(&self, step: &str, status: &str, message: &RunText) {
        let Some(store) = &self.store else {
            return;
        };
        let seq = store.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Err(e) = super::provision_store::append_event_text(
            store.registry,
            store.run_id,
            seq,
            step,
            status,
            message,
        )
        .await
        {
            tracing::warn!(
                target: "rustango::tenancy::provision",
                run_id = store.run_id,
                error = %e,
                "could not record a provisioning event; the run continues"
            );
        }
    }

    /// Queue a migration event for the next [`flush`](Self::flush).
    fn buffer(&self, step: &'static str, status: &'static str, message: RunText) {
        let Some(store) = &self.store else {
            return;
        };
        if let Ok(mut buf) = store.buffered.lock() {
            buf.push((step, status, message));
        }
    }

    /// Write everything buffered, in order.
    async fn flush(&self) {
        let Some(store) = &self.store else {
            return;
        };
        let pending = match store.buffered.lock() {
            Ok(mut buf) => std::mem::take(&mut *buf),
            Err(_) => return,
        };
        for (step, status, message) in pending {
            self.write(step, status, &message).await;
        }
    }
}

impl Reporter<'_> {
    /// Announce a step transition — to the observer, and to the store.
    async fn step(&self, step: ProvisionStep, progress: Progress) {
        let status = progress.status();
        let text = match progress {
            Progress::Skipped(why) => RunText::fixed(why),
            Progress::Done(text) => text,
            Progress::Started | Progress::Ok => RunText::default(),
        };
        self.write(step.as_str(), status.as_str(), &text).await;
        self.notify(ProvisionEvent::Step { step, status });
    }

    /// Report a step's failure, then hand back the error.
    ///
    /// Every failure path goes through this rather than a bare `?`, so
    /// a watcher never sees a step stuck on `Started` with no
    /// explanation — which is the state the whole event stream exists
    /// to prevent.
    async fn fail<T>(&self, at: ProvisionStep, e: TenancyError) -> Result<T, TenancyError> {
        if let (TenancyError::Taken(taken), Some(request)) = (&e, &self.trying) {
            if request.repick_helps(taken) {
                let text = RunText::repicked(taken);
                self.write(at.as_str(), "skipped", &text).await;
                self.notify(ProvisionEvent::Step {
                    step: at,
                    status: StepStatus::Skipped(text.to_string()),
                });
                return Err(e);
            }
        }
        // Refusals too, so the server log always holds the reason.
        tracing::warn!(
            target: "rustango::tenancy::provision",
            step = at.as_str(),
            reason = %crate::sql::connect_diagnosis::redact(&e.to_string()).replace('\n', " "),
            "a provisioning step failed"
        );
        let text = self
            .store
            .as_ref()
            .map(|store| store.log.failure(&store.slug, "Step failed", &e));
        self.step_failed(at, e.to_string(), text).await;
        Err(e)
    }

    /// A failed migrate step: the cause was a migration, already logged once.
    async fn migrate_failed(&self, cause: &str) {
        let text = self
            .store
            .as_ref()
            .map(|store| store.log.withheld(&store.slug, "Step failed", &cause));
        self.step_failed(ProvisionStep::Migrate, cause.to_owned(), text)
            .await;
    }

    /// The observer gets `cause`; the store gets `text`.
    async fn step_failed(&self, step: ProvisionStep, cause: String, text: Option<RunText>) {
        if let (Some(store), Some(text)) = (&self.store, text) {
            self.write(step.as_str(), "failed", &text).await;
            if let Ok(mut last) = store.failure.lock() {
                *last = Some(text);
            }
        }
        self.notify(ProvisionEvent::Step {
            step,
            status: StepStatus::Failed(cause),
        });
    }

    /// A failure whose text is operator-safe already.
    async fn failed_with(&self, step: ProvisionStep, text: RunText) {
        let stored = self.store.as_ref().map(|_| text.clone());
        self.step_failed(step, text.to_string(), stored).await;
    }

    /// The run's stored `error`: the last failed step's text, else `e`'s.
    fn run_error(&self, e: Option<&TenancyError>) -> Option<RunText> {
        let store = self.store.as_ref()?;
        let last = store.failure.lock().ok().and_then(|f| f.clone());
        match e {
            Some(e) => Some(
                RunText::user_facing(e)
                    .or(last)
                    .unwrap_or_else(|| store.log.failure(&store.slug, "Provisioning failed", e)),
            ),
            None => last,
        }
    }

    /// A step an app's setup hook reported. A failure's cause is logged
    /// and withheld, as a provisioning step's is.
    pub(super) async fn app_event(&self, ev: super::provision_hooks::HookEvent) {
        let failed = matches!(ev.status, StepStatus::Failed(_));
        let text = match (&ev.cause, &self.store) {
            (Some(cause), Some(store)) => store.log.withheld(&store.slug, "App step failed", cause),
            _ => RunText::app(ev.text),
        };
        self.write(&ev.step, ev.status.as_str(), &text).await;
        if let (true, Some(store)) = (failed, &self.store) {
            if let Ok(mut last) = store.failure.lock() {
                *last = Some(text);
            }
        }
        self.notify(ProvisionEvent::App {
            step: ev.step,
            status: ev.status,
        });
    }

    /// A migration event from the tenant's own run. Buffered rather
    /// than written — see the type docs.
    fn migration(&self, event: tenant_migrate::TenantMigrationEvent) {
        if let Some(store) = &self.store {
            let (step, status, text) = store.log.migration(&event);
            self.buffer(step, status, text);
        }
        self.notify(ProvisionEvent::Migration(event));
    }
}

impl ProvisionStep {
    /// Stable wire name, stored in `rustango_provisioning_events.step`
    /// and matched on by a console. Written out rather than derived
    /// from `Debug`, which is not a stable format.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Validate => "validate",
            Self::CheckConnection => "check_connection",
            Self::ProvisionStorage => "provision_storage",
            Self::CreateDatabase => "create_database",
            Self::CreateLogin => "create_login",
            Self::Grant => "grant",
            Self::CheckLogin => "check_login",
            Self::RegisterOrg => "register_org",
            Self::Migrate => "migrate",
            Self::CreateAdmin => "create_admin",
            Self::Activate => "activate",
            Self::Rollback => "rollback",
            Self::AppSetup => "app_setup",
            Self::AppDatabase => "app_database",
            Self::AppRollback => "app_rollback",
        }
    }
}

impl StepStatus {
    /// Stable wire name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Ok => "ok",
            Self::Skipped(_) => "skipped",
            Self::Failed(_) => "failed",
        }
    }

    /// The reason carried by `Skipped` / `Failed`, or empty.
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Started | Self::Ok => "",
            Self::Skipped(why) | Self::Failed(why) => why,
        }
    }
}

/// Stand up a tenant: validate, provision its storage, register it, and
/// migrate it.
///
/// The CLI verb is a thin wrapper over this, as is anything else that
/// creates a tenant.
///
/// # Errors
/// `Err` if the slug is taken, the request contradicts itself (database
/// mode with no URL, schema mode on a non-PG build), the schema could
/// not be created, or the row could not be inserted.
///
/// A migration failure is not an error: the tenant already exists, so
/// it comes back as [`MigrationsOutcome::Failed`] in
/// [`ProvisionOutcome::migrations`].
pub async fn provision_tenant<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    request: &ProvisionRequest,
    observer: Option<&dyn ProvisionObserver>,
) -> Result<ProvisionOutcome, TenancyError> {
    let mut rep = Reporter::new(observer);
    let request = complete_request(&pools.registry_pool(), request).await?;
    provision_repicking(pools, registry_url, dir, request, &mut rep).await
}

/// [`provision_reported`], again under the next slug while another create
/// takes the one made from the tenant's name.
async fn provision_repicking<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    mut request: ProvisionRequest,
    rep: &mut Reporter<'_>,
) -> Result<ProvisionOutcome, TenancyError> {
    loop {
        rep.trying = Some(request.clone());
        // Boxed: the create's future is big, and callers' stacks are not.
        match Box::pin(provision_reported(pools, registry_url, dir, &request, rep)).await {
            Err(e) => request = request.after_taken(&pools.registry_pool(), e).await?,
            done => return done,
        }
        rep.renamed(&request).await;
    }
}

/// [`provision_tenant`], with the run persisted to
/// [`super::provision_store`] as it goes.
///
/// Step transitions are written as they happen, so another pod can
/// read a run, or replay it from the start.
///
/// # Errors
/// As [`provision_tenant`]. A failure to *record* the run is only
/// logged: bookkeeping must not fail a tenant creation.
pub async fn provision_tenant_recorded<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    request: &ProvisionRequest,
    observer: Option<&dyn ProvisionObserver>,
    requested_by: Option<&str>,
    idempotency_key: Option<&str>,
) -> Result<(super::provision_store::ProvisioningRun, ProvisionOutcome), TenancyError> {
    let by = RunBy {
        requested_by,
        idempotency_key,
    };
    recorded(pools, registry_url, dir, request, observer, by, false).await
}

/// [`provision_tenant_recorded`] that, with `resume`, finishes a tenant
/// an earlier failed run left inactive, as `create-tenant --resume` does.
pub(crate) async fn provision_tenant_recorded_or_resume<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    request: &ProvisionRequest,
    observer: Option<&dyn ProvisionObserver>,
    requested_by: Option<&str>,
    resume: bool,
) -> Result<(super::provision_store::ProvisioningRun, ProvisionOutcome), TenancyError> {
    let by = RunBy {
        requested_by,
        idempotency_key: None,
    };
    recorded(pools, registry_url, dir, request, observer, by, resume).await
}

/// `request` with what a name-only request leaves out filled in: a free
/// slug made from its display name, and the default saved server for an
/// empty server name. A request with a slug and a named server comes back
/// unchanged.
///
/// # Errors
/// No slug and no display name; or no default server to use on a
/// registry without schemas.
pub async fn complete_request(
    registry: &crate::sql::Pool,
    request: &ProvisionRequest,
) -> Result<ProvisionRequest, TenancyError> {
    let mut out = request.clone();
    if out.slug.trim().is_empty() {
        let name = out
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .ok_or(super::error::NamingError::NoName)?;
        let host = super::provision_hooks::HostFrom::of(&out.host_pattern, &out.path_prefix);
        let picked = super::provision_hooks::PickedSlug::first(registry, name, host).await?;
        out.slug = picked.slug().to_owned();
        out.picked = Some(picked);
    }
    if out.server() == Some("") {
        out.storage = match default_server(registry).await? {
            DefaultServer::One(name) => TenantStorage::Database(DatabaseSource::Server(name)),
            DefaultServer::NoneSaved if BackendKind::of(registry) == BackendKind::Postgres => {
                TenantStorage::Schema(None)
            }
            DefaultServer::NoneSaved => return Err(super::error::NamingError::NoServer.into()),
            DefaultServer::Ambiguous { saved } => {
                return Err(super::error::NamingError::NoDefaultServer { saved }.into())
            }
        };
    }
    Ok(out)
}

/// The saved server a name-only tenant goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DefaultServer {
    /// `[tenancy.provision] default_server`, else the only active one.
    One(String),
    /// No server on the registry's backend is saved: a Postgres registry
    /// uses a schema.
    NoneSaved,
    /// Servers are saved, but none or several are active and none is the
    /// default. Never a silent schema.
    Ambiguous { saved: usize },
}

impl DefaultServer {
    /// The server, when there is one.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::One(n) => Some(n),
            _ => None,
        }
    }
}

/// [`DefaultServer`] for `registry`.
///
/// # Errors
/// The setting names a server that is not saved, or the registry failed.
pub async fn default_server(registry: &crate::sql::Pool) -> Result<DefaultServer, TenancyError> {
    if let Some(name) = super::provision_hooks::default_server_setting() {
        super::db_server::get(registry, &name).await?;
        return Ok(DefaultServer::One(name));
    }
    let backend = BackendKind::of(registry);
    let saved: Vec<super::DbServer> = super::db_server::list(registry)
        .await?
        .into_iter()
        .filter(|s| s.backend == backend)
        .collect();
    let active: Vec<&super::DbServer> = saved.iter().filter(|s| s.active).collect();
    Ok(match (saved.len(), active.as_slice()) {
        (0, _) => DefaultServer::NoneSaved,
        (_, [only]) => DefaultServer::One(only.name.clone()),
        (n, _) => DefaultServer::Ambiguous { saved: n },
    })
}

/// Who asked for a recorded run.
struct RunBy<'a> {
    requested_by: Option<&'a str>,
    idempotency_key: Option<&'a str>,
}

async fn recorded<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    request: &ProvisionRequest,
    observer: Option<&dyn ProvisionObserver>,
    by: RunBy<'_>,
    resume: bool,
) -> Result<(super::provision_store::ProvisioningRun, ProvisionOutcome), TenancyError> {
    use super::provision_store as store;
    let RunBy {
        requested_by,
        idempotency_key,
    } = by;

    let registry = pools.registry_pool();
    let mut completed = complete_request(&registry, request).await?;
    // A taken slug leaves no failed run behind. A lookup error falls
    // through, so Validate records it; Validate also checks again.
    // Resuming, an inactive row goes on to Validate, which decides.
    loop {
        let taken = Org::objects()
            .where_(Org::slug.eq(completed.slug.clone()))
            .first(&registry)
            .await;
        if !matches!(&taken, Ok(Some(org)) if !resume || org.active) {
            break;
        }
        let e = TakenName::Slug(completed.slug.clone()).into();
        completed = completed.after_taken(&registry, e).await?;
        if let Some(observer) = observer {
            observer.on_event(ProvisionEvent::SlugChanged {
                slug: completed.slug.clone(),
            });
        }
    }
    let request = &completed;
    let run = store::open_run(
        &registry,
        &request.slug,
        request.mode().as_str(),
        request.backend_on(&registry).as_str(),
        request.database_url(),
        requested_by,
        idempotency_key,
    )
    .await?;
    let run_id = run.id.require()?;

    let outcome = in_run(pools, registry_url, dir, request, observer, run_id, resume)
        .await
        // A pre-row failure still closed the run inside
        // `provision_tenant_in_run`; propagate the reason unchanged.
        ?;
    // Re-read so the caller sees the closed run, not the one that was
    // handed back at `open_run` time.
    let refreshed = store::run_by_id(&registry, run_id).await?.unwrap_or(run);
    Ok((refreshed, outcome))
}

/// [`provision_tenant_recorded`] against a run somebody else already
/// opened.
///
/// The inbound webhook needs this. It opens the run first, so the
/// response can carry the id and any `idempotency_key` conflict, then
/// hands the slow part to a task. Without this the task would open a
/// second run for the same tenant.
///
/// A retry resumes: if the slug's Org was made by a provision run that
/// failed and is still inactive, it is migrated and activated instead of
/// refused as taken.
///
/// # Errors
/// As [`provision_tenant`]. The run is closed either way.
pub async fn provision_tenant_in_run<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    request: &ProvisionRequest,
    observer: Option<&dyn ProvisionObserver>,
    run_id: i64,
) -> Result<ProvisionOutcome, TenancyError> {
    let registry = pools.registry_pool();
    let request = match complete_request(&registry, request).await {
        Ok(r) => r,
        Err(e) => {
            let text = RunText::user_facing(&e);
            let state = super::provision_store::RunState::Failed;
            if let Err(e) =
                super::provision_store::finish_run_text(&registry, run_id, state, text.as_ref())
                    .await
            {
                tracing::warn!(target: "rustango::tenancy::provision", error = %e, "could not close provisioning run");
            }
            return Err(e);
        }
    };
    in_run(pools, registry_url, dir, &request, observer, run_id, true).await
}

async fn in_run<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    request: &ProvisionRequest,
    observer: Option<&dyn ProvisionObserver>,
    run_id: i64,
    resume: bool,
) -> Result<ProvisionOutcome, TenancyError> {
    use super::provision_store::{self as store, RunState};

    let registry = pools.registry_pool();
    let mut rep = Reporter::new(observer).persisting(&registry, run_id, &request.slug);
    rep.resume = resume;
    let retried = provision_repicking(pools, registry_url, dir, request.clone(), &mut rep);
    let result = Box::pin(retried).await;

    // Close the run whatever happened, error paths included. A run
    // stuck at `running` is the ambiguity this table removes.
    // The stored error is operator-safe; the failed step logged the cause.
    let (state, error) = match &result {
        Ok(outcome) => match &outcome.migrations {
            MigrationsOutcome::Failed(_) => (RunState::Failed, rep.run_error(None)),
            _ => (RunState::Succeeded, None),
        },
        Err(e) => (RunState::Failed, rep.run_error(Some(e))),
    };
    // No `attach_org` here: `Reporter::registered` linked the org already.
    if let Err(e) = store::finish_run_text(&registry, run_id, state, error.as_ref()).await {
        tracing::warn!(target: "rustango::tenancy::provision", error = %e, "could not close provisioning run");
    }

    result
}

/// `org` already has the requested slug: refused unless this is a resume of
/// a tenant its failed create left inactive, in the same storage mode.
async fn refuse_unless_resumable(
    registry: &crate::sql::Pool,
    org: &Org,
    request: &ProvisionRequest,
    resume: bool,
) -> Result<(), TenancyError> {
    use super::provision_store::{unfinished_creator, UnfinishedCreator};
    let creator = if resume && !org.active && org.storage_mode == request.mode() {
        unfinished_creator(registry, org.id.require()?).await?
    } else {
        None
    };
    let slug = request.slug.clone();
    Err(match creator {
        Some(UnfinishedCreator::Failed(_)) => return Ok(()),
        Some(UnfinishedCreator::Running(why)) => TakenName::SlugInProgress { slug, why },
        None => TakenName::Slug(slug),
    }
    .into())
}

/// The slug as [`TakenName::Slug`] when a tenant has it by now, else `e`.
pub(crate) async fn slug_or(
    registry: &crate::sql::Pool,
    slug: &str,
    e: TenancyError,
) -> TenancyError {
    let org = Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .first(registry)
        .await;
    match org {
        Ok(Some(_)) => TakenName::Slug(slug.to_owned()).into(),
        _ => e,
    }
}

async fn provision_reported<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    request: &ProvisionRequest,
    rep: &Reporter<'_>,
) -> Result<ProvisionOutcome, TenancyError> {
    // ---- 1. Validate ----
    rep.step(ProvisionStep::Validate, Progress::Started).await;
    let registry = pools.registry_pool();

    // Reject a duplicate slug up front — it saves a partial-state mess
    // where `CREATE SCHEMA` succeeds and the `INSERT` then fails.
    let existing: Vec<Org> = match Org::objects()
        .where_(Org::slug.eq(request.slug.clone()))
        .fetch(&registry)
        .await
    {
        Ok(rows) => rows,
        Err(e) => return rep.fail(ProvisionStep::Validate, e.into()).await,
    };
    if let Some(org) = existing.into_iter().next() {
        // A slug just made from a name is never a resume: the tenant is another's.
        let resume = rep.resume && request.picked.is_none();
        if let Err(e) = refuse_unless_resumable(&registry, &org, request, resume).await {
            return rep.fail(ProvisionStep::Validate, e).await;
        }
        if let Err(e) = resumed_on_registry(pools, registry_url, &org).await {
            return rep.fail(ProvisionStep::Validate, e).await;
        }
        rep.step(ProvisionStep::Validate, Progress::Ok).await;
        rep.step(
            ProvisionStep::RegisterOrg,
            Progress::Skipped("resuming the tenant an earlier run left inactive"),
        )
        .await;
        let org_id = org.id.require()?;
        rep.registered(org_id).await;
        return migrate_and_activate(pools, registry_url, dir, request, &org, true, rep).await;
    }

    // A database on a saved server gets its name now, so every check sees it.
    let (named, redraw) = named_on_server(pools.provision_hooks(), request);
    let checked = match checked_request(&pools.tenant_urls(), registry_url, &named).await {
        Ok(r) => r,
        Err(e) => {
            // A racing create's row may be what clashed.
            let e = slug_or(&registry, &request.slug, e).await;
            return rep.fail(ProvisionStep::Validate, e).await;
        }
    };
    let request = &checked.request;

    rep.step(ProvisionStep::Validate, Progress::Ok).await;

    if let Some(server) = checked.server() {
        return provision_on_server(pools, registry_url, dir, &checked, server, redraw, rep).await;
    }

    // ---- 2. Check the connection ----
    //
    // Before anything is written: a wrong database-mode URL found *after*
    // the `Org` row lands would leave a tenant the resolver matches in
    // front of a database with no schema.
    check_connection(&checked, &registry, rep).await?;

    let schema = match schema_name_for(request)
        .map(|s| SchemaName::parse(&s))
        .transpose()
    {
        Ok(schema) => schema,
        Err(e) => return rep.fail(ProvisionStep::ProvisionStorage, e).await,
    };

    // ---- 3. Provision storage ----
    //
    // Before the row, not after: a failed `INSERT` must not leave an
    // orphan schema behind. An existing schema is refused.
    provision_storage(pools, schema.as_ref(), rep).await?;

    // ---- 4. Register the org ----
    rep.step(ProvisionStep::RegisterOrg, Progress::Started)
        .await;
    let schema_name = schema.as_ref().map(|s| s.as_str().to_owned());
    let mut org = new_org_row(&checked, schema_name, checked.stored_database_url());
    let org_id = match super::org_host::insert_org(&registry, &mut org, rep.run_id()).await {
        Ok(id) => id,
        Err(e) => {
            if let Some(schema) = &schema {
                release_schema(pools, schema).await;
            }
            return rep.fail(ProvisionStep::RegisterOrg, e).await;
        }
    };
    registered(org_id, rep).await;

    migrate_and_activate(pools, registry_url, dir, request, &org, false, rep).await
}

/// `request` with the name of its saved server's new database filled in,
/// and whether a taken name may be drawn again. Other sources pass as
/// they are.
pub(crate) fn named_on_server(
    hooks: &super::provision_hooks::ProvisionHooks,
    request: &ProvisionRequest,
) -> (ProvisionRequest, bool) {
    if request.server().is_none() || request.database_name.is_some() {
        return (request.clone(), false);
    }
    let (name, redraw) = hooks.database_name_for(request);
    (
        ProvisionRequest {
            database_name: Some(name),
            ..request.clone()
        },
        redraw,
    )
}

/// A name for the new database that is free on `admin`'s server and in the
/// registry, drawing again from the app's rule while one is taken.
async fn free_database_name<DB: TenantDb>(
    pools: &TenantPools<DB>,
    admin: &super::server_admin::ServerAdmin,
    server: &super::DbServer,
    request: &ProvisionRequest,
    first: &str,
) -> Result<String, TenancyError> {
    let registry = pools.registry_pool();
    let deriver = || pools.login_deriver().cloned();
    let mut name = first.to_owned();
    for _ in 0..super::provision_hooks::NAME_TRIES {
        let db =
            super::provision_hooks::check_database_name(&name).map_err(TenancyError::Validation)?;
        let recorded = super::TenantDatabase::objects()
            .where_(super::TenantDatabase::server_name.eq(server.name.clone()))
            .where_(super::TenantDatabase::database_name.eq(name.clone()))
            .first(&registry)
            .await?
            .is_some();
        if !recorded {
            use super::server_admin::TenantDbError as E;
            let login = match derived_login(admin, &db, &deriver)? {
                Some((l, _, _)) => l.login().clone(),
                None => crate::sql::Login::new(super::server_admin::tenant_login_name(&db)),
            };
            match admin.names_free(&db, &login).await {
                Ok(()) => return Ok(name),
                Err(E::DatabaseExists(_) | E::LoginExists(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        name = pools.provision_hooks().database_name_for(request).0;
    }
    Err(super::error::NamingError::DatabaseNamesTaken {
        server: server.name.clone(),
        tries: super::provision_hooks::NAME_TRIES,
    }
    .into())
}

/// Announce a new `Org` row.
async fn registered(org_id: i64, rep: &Reporter<'_>) {
    // This pod sees the new tenant immediately; others converge on the
    // registry fingerprint (see `resolver::sync_org_generation`).
    super::invalidate_org_cache();
    rep.step(ProvisionStep::RegisterOrg, Progress::Ok).await;
    rep.notify(ProvisionEvent::Registered { org_id });
}

/// Steps 2–6 when the database is created on a saved server. Any failure
/// after the create drops what this run made, row included.
async fn provision_on_server<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    checked: &CheckedRequest,
    server: &super::DbServer,
    redraw: bool,
    rep: &Reporter<'_>,
) -> Result<ProvisionOutcome, TenancyError> {
    let request = &checked.request;
    let registry = pools.registry_pool();

    rep.step(ProvisionStep::CheckConnection, Progress::Started)
        .await;
    let admin = match ServerDatabase::open(server, &registry).await {
        Ok((admin, warning)) => {
            let done = warning.map_or(Progress::Ok, |w| Progress::Done(RunText::fixed(w)));
            rep.step(ProvisionStep::CheckConnection, done).await;
            admin
        }
        Err(e) => return rep.fail(ProvisionStep::CheckConnection, e).await,
    };

    // A random name that is taken is drawn again, before anything is made.
    let mut database = checked.database_name().to_owned();
    if redraw {
        match free_database_name(pools, &admin, server, request, &database).await {
            Ok(free) => database = free,
            Err(e) => {
                admin.close().await;
                return rep.fail(ProvisionStep::CreateDatabase, e).await;
            }
        }
    }
    rep.notify(ProvisionEvent::DatabaseNamed {
        name: database.clone(),
    });

    let mut db = ServerDatabase::create(
        admin,
        server,
        &request.slug,
        &database,
        &pools.tenant_urls(),
        &|| pools.login_deriver().cloned(),
        rep,
    )
    .await?;
    if let Err(e) = db.check_login(rep).await {
        let undone = db.roll_back(pools, None, rep).await;
        return Err(with_undone(e, &undone));
    }

    rep.step(ProvisionStep::RegisterOrg, Progress::Started)
        .await;
    let stored = match db
        .stored_url(&registry, pools.secrets(), registry_url)
        .await
    {
        Ok(s) => s,
        Err(e) => {
            let failed: Result<ProvisionOutcome, _> = rep.fail(ProvisionStep::RegisterOrg, e).await;
            let undone = db.roll_back(pools, None, rep).await;
            return failed.map_err(|e| with_undone(e, &undone));
        }
    };
    let mut org = new_org_row(checked, None, Some(stored));
    let org_id = match super::org_host::insert_org(&registry, &mut org, rep.run_id()).await {
        Ok(id) => id,
        Err(e) => {
            let failed: Result<ProvisionOutcome, _> = rep.fail(ProvisionStep::RegisterOrg, e).await;
            let undone = db.roll_back(pools, None, rep).await;
            return failed.map_err(|e| with_undone(e, &undone));
        }
    };
    db.attach(&registry, org_id).await;
    registered(org_id, rep).await;

    if let Err(e) = db.prepare_siblings(&registry, pools.secrets(), &org).await {
        let failed: Result<ProvisionOutcome, _> = rep.fail(ProvisionStep::Grant, e).await;
        let undone = db.roll_back(pools, Some(&org), rep).await;
        return failed.map_err(|e| with_undone(e, &undone));
    }

    match migrate_and_activate(pools, registry_url, dir, request, &org, false, rep).await {
        Ok(outcome) if !matches!(outcome.migrations, MigrationsOutcome::Failed(_)) => {
            db.keep().await;
            Ok(outcome)
        }
        // The tenant is gone again, so this is an error, not an outcome.
        Ok(_) => {
            let undone = db.roll_back(pools, Some(&org), rep).await;
            Err(TenancyError::Validation(format!(
                "the tenant's migrations failed; {}. The cause is in the run log",
                undone.describe()
            )))
        }
        Err(e) => {
            let undone = db.roll_back(pools, Some(&org), rep).await;
            Err(with_undone(e, &undone))
        }
    }
}

/// Steps 5 to 7, shared by a fresh tenant and a resumed one.
async fn migrate_and_activate<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    request: &ProvisionRequest,
    org: &Org,
    rerun: bool,
    rep: &Reporter<'_>,
) -> Result<ProvisionOutcome, TenancyError> {
    let registry = pools.registry_pool();
    let org_id = org.id.require()?;

    // ---- 5. Migrate ----
    let migrations = if request.run_migrations {
        rep.step(ProvisionStep::Migrate, Progress::Started).await;
        let outcome = migrate_new_tenant(pools, registry_url, dir, org, rep).await;
        // The migration events arrived synchronously while the migrate
        // lock was held, so they were buffered. The lock is released by
        // now — write them before reporting the step's own outcome, so
        // the stored log reads in the order things happened.
        rep.flush().await;
        match &outcome {
            MigrationsOutcome::Failed(e) => rep.migrate_failed(e).await,
            _ => rep.step(ProvisionStep::Migrate, Progress::Ok).await,
        }
        outcome
    } else {
        rep.step(
            ProvisionStep::Migrate,
            Progress::Skipped("caller asked for no migrations"),
        )
        .await;
        MigrationsOutcome::Skipped
    };

    // ---- 6. First admin ----
    //
    // Before activation, so a failure here rolls back like any other
    // step and a live tenant always has the admin it was asked for.
    let first_admin = match &request.first_admin {
        None => None,
        Some(_) if matches!(migrations, MigrationsOutcome::Failed(_)) => {
            rep.step(
                ProvisionStep::CreateAdmin,
                Progress::Skipped("migrations failed"),
            )
            .await;
            None
        }
        Some(admin) => {
            rep.step(ProvisionStep::CreateAdmin, Progress::Started)
                .await;
            let created = if pools.provision_hooks().has_first_admin() {
                app_first_admin(pools, org, admin, rerun).await
            } else {
                super::first_admin::create(pools, org, admin).await
            };
            match created {
                Ok(created) => {
                    rep.step(ProvisionStep::CreateAdmin, Progress::Ok).await;
                    Some(created)
                }
                Err(e) => return rep.fail(ProvisionStep::CreateAdmin, e).await,
            }
        }
    };

    // ---- 6b. The app's own setup ----
    //
    // After the first admin, so a hook can see it, and before activation,
    // so a failure rolls back like any other step.
    let failed = matches!(migrations, MigrationsOutcome::Failed(_));
    let setup = if !pools.provision_hooks().has_setup() {
        None
    } else if failed {
        rep.step(
            ProvisionStep::AppSetup,
            Progress::Skipped("migrations failed"),
        )
        .await;
        None
    } else {
        rep.step(ProvisionStep::AppSetup, Progress::Started).await;
        match run_setup(pools, org, request.first_admin.clone(), rerun, rep).await {
            Ok(ctx) => {
                rep.step(ProvisionStep::AppSetup, Progress::Ok).await;
                Some(ctx)
            }
            Err(e) => return rep.fail(ProvisionStep::AppSetup, e).await,
        }
    };

    // ---- 7. Activate ----
    //
    // The row went in inactive, so until now the tenant does not
    // resolve. A migration failure leaves it that way on purpose: the
    // row stays so an operator can see what was half-made, but nothing
    // routes to it.
    if failed {
        rep.step(
            ProvisionStep::Activate,
            Progress::Skipped("migrations failed; the tenant stays inactive"),
        )
        .await;
    } else {
        rep.step(ProvisionStep::Activate, Progress::Started).await;
        let activated = match injected_failure(ProvisionStep::Activate) {
            Ok(()) => activate(&registry, org_id).await,
            Err(e) => Err(e),
        };
        if let Err(e) = activated {
            let failed = rep.fail(ProvisionStep::Activate, e).await;
            if let Some(ctx) = &setup {
                undo_setup(&org.slug, ctx, rep).await;
            }
            return failed;
        }
        super::invalidate_org_cache();
        rep.step(ProvisionStep::Activate, Progress::Ok).await;
    }
    if let Some(ctx) = &setup {
        ctx.keep().await;
    }

    Ok(ProvisionOutcome {
        org_id,
        slug: request.slug.clone(),
        mode: request.mode(),
        migrations,
        first_admin,
    })
}

/// The first admin, made by the app's [`on_first_admin`](super::TenantPools::on_first_admin) hook.
async fn app_first_admin<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    admin: &super::first_admin::FirstAdmin,
    rerun: bool,
) -> Result<super::first_admin::CreatedAdmin, TenancyError> {
    use super::provision_hooks::FirstAdminRequest;
    let pool = pools.operator_pool_dyn(org).await?.0;
    let request = FirstAdminRequest::new(org.clone(), pool.clone(), admin.clone(), rerun);
    let hooks = pools.provision_hooks();
    let made = super::sweep::tenant_scope(org.slug.clone(), &pool, hooks.first_admin(request))
        .await
        .unwrap_or_else(|| Err("no first admin hook".to_owned()));
    match made {
        Ok(app) => {
            let created = super::first_admin::CreatedAdmin::by_app(admin, app);
            super::first_admin::audit(&pools.registry_pool(), org, &created).await;
            Ok(created)
        }
        Err(reason) => Err(TenancyError::ProvisionHook {
            slug: org.slug.clone(),
            hook: "on_first_admin",
            reason,
        }),
    }
}

/// The saved server `org`'s database was made on, with its login, for a
/// setup hook; `None` when there is none or it cannot be read.
async fn server_access(
    registry: &crate::sql::Pool,
    org: &Org,
) -> Option<super::provision_hooks::ServerAccess> {
    let record = match super::TenantDatabase::of_org(registry, org).await {
        Ok(Some(r)) => r,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::provision", org = %org.slug, error = %e, "could not read the tenant's database record");
            return None;
        }
    };
    let server = match super::db_server::get(registry, &record.server_name).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::provision", org = %org.slug, error = %e, "could not read the tenant's saved server");
            return None;
        }
    };
    let login = record.login().ok().flatten();
    Some(super::provision_hooks::ServerAccess {
        server,
        login,
        own: record.database_name,
    })
}

/// Run the app's setup hooks on `org`, streaming their steps into the run.
/// On failure what they made is undone, and the error names the hook.
pub(super) async fn run_setup<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    first_admin: Option<super::first_admin::FirstAdmin>,
    rerun: bool,
    rep: &Reporter<'_>,
) -> Result<super::provision_hooks::ProvisionContext, TenancyError> {
    use super::provision_hooks::{ContextParts, ProvisionContext};
    let registry = pools.registry_pool();
    let pool = pools.operator_pool_dyn(org).await?.0;
    let tenant_url = match org.storage_mode {
        StorageMode::Database => pools.pool_login(org).await.ok().map(|l| l.url().to_owned()),
        StorageMode::Schema => None,
    };
    let (ctx, mut events) = ProvisionContext::new(ContextParts {
        org: org.clone(),
        pool: pool.clone(),
        registry: registry.clone(),
        urls: pools.tenant_urls(),
        first_admin,
        rerun,
        server: server_access(&registry, org).await,
        tenant_url,
    });
    let hooks = pools.provision_hooks();
    let result = {
        let run = super::sweep::tenant_scope(org.slug.clone(), &pool, hooks.run_provisioned(&ctx));
        tokio::pin!(run);
        loop {
            tokio::select! {
                biased;
                Some(ev) = events.recv() => rep.app_event(ev).await,
                r = &mut run => break r,
            }
        }
    };
    while let Ok(ev) = events.try_recv() {
        rep.app_event(ev).await;
    }
    match result {
        Ok(()) => Ok(ctx),
        Err(reason) => {
            undo_setup(&org.slug, &ctx, rep).await;
            Err(TenancyError::ProvisionHook {
                slug: org.slug.clone(),
                hook: "on_tenant_provisioned",
                reason,
            })
        }
    }
}

/// Undo what the setup hooks registered, newest first, as one step.
async fn undo_setup(
    slug: &str,
    ctx: &super::provision_hooks::ProvisionContext,
    rep: &Reporter<'_>,
) {
    let undos = ctx.take_undos().await;
    if undos.is_empty() {
        return;
    }
    rep.step(ProvisionStep::AppRollback, Progress::Started)
        .await;
    match super::provision_hooks::run_undos(slug, undos).await {
        0 => {
            rep.step(
                ProvisionStep::AppRollback,
                Progress::Done(RunText::fixed("undid what the app's setup made")),
            )
            .await;
        }
        _ => {
            rep.failed_with(
                ProvisionStep::AppRollback,
                RunText::fixed(
                    "some of what the app's setup made could not be undone; see the server log",
                ),
            )
            .await;
        }
    }
}

/// Reach the tenant's own database before anything is written.
///
/// Only database-mode has a separate database to reach; a schema-mode
/// tenant lives in the registry's, which is already connected.
async fn check_connection(
    checked: &CheckedRequest,
    registry: &crate::sql::Pool,
    rep: &Reporter<'_>,
) -> Result<(), TenancyError> {
    if checked.probe_target().is_none() {
        // Schema mode: the registry's own login makes the schema.
        rep.step(ProvisionStep::CheckConnection, Progress::Started)
            .await;
        return match schema_rights_refusal(registry).await {
            None => {
                rep.step(ProvisionStep::CheckConnection, Progress::Ok).await;
                Ok(())
            }
            Some(e) => rep.fail(ProvisionStep::CheckConnection, e).await,
        };
    }

    rep.step(ProvisionStep::CheckConnection, Progress::Started)
        .await;
    match checked.preflight().await {
        Ok(()) => {
            let url = checked.probe_target().unwrap_or_default();
            if let Err(e) = registry_alias(url, registry).await {
                return rep.fail(ProvisionStep::CheckConnection, e).await;
            }
            rep.step(ProvisionStep::CheckConnection, Progress::Ok).await;
            Ok(())
        }
        Err(e) => rep.fail(ProvisionStep::CheckConnection, e).await,
    }
}

/// Refuse the registry's own database under another host name, link or
/// mount, which the endpoint check cannot see: compared by server
/// identity. Passes when it differs or cannot be read.
pub(crate) async fn registry_alias(
    url: &str,
    registry: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    use super::db_identity::DbIdentity;
    let theirs = DbIdentity::of_pool(registry).await.ok().flatten();
    let ours = DbIdentity::of_url(url).await.ok().flatten();
    match (theirs, ours) {
        (Some(theirs), Some(ours)) if theirs == ours => Err(TenancyError::Validation(
            "this URL reaches the registry's own database under another name; give the \
             tenant a database of its own"
                .into(),
        )),
        _ => Ok(()),
    }
}

/// A resumed tenant skips [`checked_request`], and its secret may resolve
/// elsewhere since: the same registry checks, on the URL as it resolves now.
async fn resumed_on_registry<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    org: &Org,
) -> Result<(), TenancyError> {
    let Some(reference) = org.database_url.as_deref() else {
        if org.storage_mode == StorageMode::Schema || pools.has_url_template() {
            return Ok(());
        }
        return Err(TenancyError::Validation(format!(
            "tenant `{}` has no database: its failed create was undone. Purge the tenant, then \
             create it again",
            org.slug
        )));
    };
    // An unresolvable URL fails at migrate, with its own error.
    let Ok(url) = pools.resolve_secret(reference).await else {
        return Ok(());
    };
    let registry = pools.registry_pool();
    let (kind, pooled) = Endpoint::of_pool(&registry);
    let named = Endpoint::scheme_kind(registry_url)
        .and_then(|k| Some((k, Endpoint::parse(registry_url, k).ok()?)));
    let reaches = |kind, registry: &Endpoint| {
        Endpoint::of_url(&url, kind).ok().flatten().as_ref() == Some(registry)
    };
    if reaches(kind, &pooled) || named.is_some_and(|(k, e)| reaches(k, &e)) {
        return Err(TenancyError::Validation(format!(
            "tenant `{}`'s database URL now reaches the registry's own database; \
             give it a database of its own before resuming",
            org.slug
        )));
    }
    registry_alias(&url, &registry).await
}

/// Why the registry's login may not create a tenant schema; `None` when
/// it may, or when the server would not say.
pub(crate) async fn schema_rights_refusal(registry: &crate::sql::Pool) -> Option<TenancyError> {
    let rights = super::rights::RightsReport::for_new_schema(registry).await;
    (!rights.is_ready())
        .then(|| TenancyError::Validation(rights.refusal("schema-mode tenants cannot be created")))
}

/// Make the tenant's storage, if it needs making.
///
/// Schema-mode gets a `CREATE SCHEMA`; database-mode brings its own
/// database, already reached by the connection check. Deliberately
/// before the `Org` row lands, so a failed `INSERT` leaves no orphan
/// schema.
async fn provision_storage<DB: TenantDb>(
    pools: &TenantPools<DB>,
    schema_name: Option<&SchemaName>,
    rep: &Reporter<'_>,
) -> Result<(), TenancyError> {
    // `schema_name_for` is `Some` exactly in schema mode.
    let Some(schema) = schema_name else {
        rep.step(
            ProvisionStep::ProvisionStorage,
            Progress::Skipped("database-mode tenants bring their own database"),
        )
        .await;
        return Ok(());
    };

    rep.step(ProvisionStep::ProvisionStorage, Progress::Started)
        .await;
    // A new org row starts at generation 0.
    let generation = super::logins::LoginGeneration::ZERO;
    if let Err(e) = provision_schema(pools, schema, generation).await {
        return rep.fail(ProvisionStep::ProvisionStorage, e).await;
    }
    rep.step(ProvisionStep::ProvisionStorage, Progress::Ok)
        .await;
    Ok(())
}

/// A slug becomes a database name, a schema name and a hostname label
/// (`<slug>.<apex>`), so it must be legal as all three.
///
/// The hostname label is strictest: RFC 1123 allows lowercase letters,
/// digits and hyphens only, and no hyphen at either end. A slug with a
/// space would give a live tenant nobody can reach.
pub(crate) fn validate_slug(slug: &str) -> Result<(), String> {
    if slug.is_empty() {
        return Err("a slug is required".into());
    }
    if slug.len() > 63 {
        // The hostname-label limit; the database-name limits are
        // higher, so this is the binding one.
        return Err(format!(
            "slug `{slug}` is {} characters; a hostname label allows at most 63",
            slug.len()
        ));
    }
    let legal = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    if let Some(bad) = slug.bytes().find(|b| !legal(*b)) {
        return Err(format!(
            "slug `{slug}` contains `{}` — only lowercase letters, digits and hyphens are \
             allowed, because the slug becomes a database name, a schema name and a \
             hostname label",
            bad as char
        ));
    }
    if slug.starts_with('-') || slug.ends_with('-') {
        return Err(format!(
            "slug `{slug}` may not start or end with a hyphen — a hostname label cannot"
        ));
    }
    Ok(())
}

/// The slug rule, plus what the schema and database checks refuse
/// (`public`, `postgres`, …), so a slug made from a name works in any mode.
pub(crate) fn validate_slug_for_new(slug: &str) -> Result<(), String> {
    validate_slug(slug)?;
    validate_schema_name(slug)?;
    crate::sql::DatabaseName::new(slug).map_err(|e| e.to_string())?;
    Ok(())
}

/// Whether `s` passes the slug rule.
pub(crate) fn is_legal_slug(s: &str) -> bool {
    validate_slug(s).is_ok()
}

/// Check every operator-supplied field and return the request with the
/// host pattern normalized.
///
/// One function, called from the `Validate` step, so the console, the
/// webhook and `manage create-tenant` agree on what a legal tenant is.
///
/// Each field feeds an exact matcher or identifier. A value the matcher
/// can never produce gives a tenant that is registered, active and
/// unreachable, so it is refused here.
fn validate_fields(request: &ProvisionRequest) -> Result<ProvisionRequest, String> {
    validate_slug(&request.slug)?;

    // The effective name, so the slug-derived default is checked by the
    // same rule as an explicit one.
    if let Some(schema) = schema_name_for(request) {
        validate_schema_name(&schema)?;
    }
    if let Some(prefix) = &request.path_prefix {
        validate_new_path_prefix(prefix)?;
    }
    if let Some(port) = request.port {
        validate_port(port)?;
    }
    if request.first_admin.is_some() && !request.run_migrations {
        return Err("a first admin needs the tenant's migrations; do not skip them".into());
    }

    // Before a database is made: the row they go in is the last thing written.
    fits_its_column("display_name", request.display_name.as_deref())?;
    fits_its_column("path_prefix", request.path_prefix.as_deref())?;

    let mut out = request.clone();
    // The `<slug>.<APEX>` default is filled in here so it is validated too.
    out.host_pattern = effective_host(request)
        .as_deref()
        .map(validate_new_host)
        .transpose()?;
    if !is_routable(
        out.host_pattern.as_deref(),
        out.path_prefix.as_deref(),
        out.port,
    ) {
        return Err(unroutable(&out.slug));
    }
    Ok(out)
}

/// Refuse a value longer than its `rustango_orgs` column.
fn fits_its_column(column: &str, value: Option<&str>) -> Result<(), String> {
    let schema = <Org as crate::core::Model>::SCHEMA;
    let (Some(field), Some(value)) = (schema.field(column), value) else {
        return Ok(());
    };
    crate::core::validate_value(schema.name, field, &value.to_owned().into()).map_err(|e| {
        e.value_rejection().map_or_else(
            || format!("the {column} is not valid"),
            |(_, why)| format!("the {} {why}", column.replace('_', " ")),
        )
    })
}

/// Whether a resolver can reach a tenant with these routing keys.
pub(crate) fn is_routable(host: Option<&str>, prefix: Option<&str>, port: Option<i32>) -> bool {
    routable(
        host,
        prefix,
        port,
        crate::tenancy::server::port_routing_setting(),
    )
}

/// A port alone counts only when the app routes ports: the built-in chain has no
/// `PortResolver`, as its one listener would hand every unmatched request to that tenant.
fn routable(host: Option<&str>, prefix: Option<&str>, port: Option<i32>, ports: bool) -> bool {
    let set = |v: Option<&str>| v.is_some_and(|s| !s.trim().is_empty());
    set(host) || set(prefix) || (ports && port.is_some())
}

/// Why a tenant with no host or path prefix is refused.
pub(crate) fn unroutable(slug: &str) -> String {
    format!(
        "tenant `{slug}` needs a host or a path prefix: no resolver routes `<slug>.<apex>`, \
         and the built-in server does not route by port (an app that mounts `PortResolver` \
         on its own listeners sets RUSTANGO_TENANT_PORT_ROUTING=1)"
    )
}

/// The host a create gives the tenant: its own, else `<slug>.<apex>`.
fn effective_host(request: &ProvisionRequest) -> Option<String> {
    request
        .host_pattern
        .clone()
        .or_else(|| default_host_pattern(request, crate::tenancy::server::configured_apex_domain()))
}

/// The host a tenant created without one answers to: `<slug>.<apex>`.
/// A path-prefix tenant lives on the apex itself, so it gets none.
fn default_host_pattern(request: &ProvisionRequest, apex: Option<String>) -> Option<String> {
    // No slug yet: the host waits for the one a name gives.
    if request.path_prefix.is_some() || request.slug.is_empty() {
        return None;
    }
    apex.map(|apex| host_on_apex(&request.slug, &apex))
}

/// The default host of a tenant with `slug`.
pub(crate) fn host_on_apex(slug: &str, apex: &str) -> String {
    format!("{slug}.{apex}")
}

/// The schema a schema-mode tenant is created in.
///
/// The name reaches `CREATE SCHEMA` and `SET search_path` as an
/// identifier. [`crate::sql::Dialect::quote_ident`] quotes it, so odd
/// characters cannot execute, but a schema nobody can name again
/// without quoting is a tenant nobody can operate. So reject it here.
///
/// The rule is the slug's, plus underscores: a schema name is not a
/// hostname label, and Postgres is happy with `_`.
pub(crate) fn validate_schema_name(name: &str) -> Result<(), String> {
    validate_stored_schema_name(name)?;
    let legal = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    if let Some(bad) = name.bytes().find(|b| !legal(*b)) {
        return Err(format!(
            "schema name `{name}` contains `{}` — only lowercase letters, digits, underscores \
             and hyphens are allowed",
            bad as char
        ));
    }
    // A leading digit is fine, because the default schema name is the
    // slug and a slug may start with one. Only a leading hyphen is
    // refused, since it reads as a flag.
    if name.starts_with('-') {
        return Err(format!("schema name `{name}` may not start with a hyphen"));
    }
    Ok(())
}

/// What an existing row's schema must still pass to be purged or moved:
/// older rows may hold any name, used quoted, but never a reserved one.
pub(crate) fn validate_stored_schema_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("a schema name is required".into());
    }
    if name.len() > 63 {
        // Postgres truncates identifiers at NAMEDATALEN-1 silently,
        // which would make the stored name and the real schema differ.
        return Err(format!(
            "schema name `{name}` is {} characters; Postgres allows at most 63",
            name.len()
        ));
    }
    // `pg_*` is reserved. Catch it here so it reads as a validation
    // error rather than a failed run.
    if name.starts_with("pg_") || name == "information_schema" {
        return Err(format!(
            "schema name `{name}` is reserved by Postgres — choose another"
        ));
    }
    // `public` holds the registry tables and ends every tenant's
    // `search_path`, so a tenant there would share both.
    if name == "public" {
        return Err(format!(
            "schema name `{name}` is the registry's schema — choose another"
        ));
    }
    if super::migrate_v2::ENGINE_SCHEMAS.contains(&name) {
        return Err(format!(
            "schema name `{name}` is owned by the migration engine — choose another"
        ));
    }
    Ok(())
}

/// The `Host` header this tenant answers to.
///
/// The resolver lowercases the header and strips the port, then
/// compares exactly. So uppercase, a `:port` suffix or a wildcard all
/// give a tenant that can never be reached.
///
/// Uppercase is lowercased here, since that is what the resolver does
/// anyway. A port or a wildcard is refused: the operator wants
/// something this matcher cannot do.
pub(crate) fn validate_host_pattern(pattern: &str) -> Result<String, String> {
    if pattern.contains(':') {
        return Err(format!(
            "host pattern `{pattern}` carries a port — the `Host` header is matched with the \
             port stripped, so this could never match. Put the port in the port field"
        ));
    }
    if pattern.contains('*') {
        return Err(format!(
            "host pattern `{pattern}` uses a wildcard — patterns are matched exactly, so this \
             could never match. Register one tenant per hostname"
        ));
    }
    if pattern.len() > 253 {
        return Err(format!(
            "host pattern `{pattern}` is {} characters; a hostname allows at most 253",
            pattern.len()
        ));
    }
    let normalized = pattern.to_ascii_lowercase();
    for label in normalized.split('.') {
        if label.is_empty() {
            return Err(format!(
                "host pattern `{pattern}` has an empty label — check for a doubled or trailing dot"
            ));
        }
        if label.len() > 63 {
            return Err(format!(
                "host pattern `{pattern}` has a label longer than the 63 characters a hostname \
                 allows"
            ));
        }
        let legal = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if let Some(bad) = label.bytes().find(|b| !legal(*b)) {
            return Err(format!(
                "host pattern `{pattern}` contains `{}` — a hostname allows only letters, \
                 digits, hyphens and dots",
                bad as char
            ));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(format!(
                "host pattern `{pattern}` has a label starting or ending with a hyphen, which a \
                 hostname cannot"
            ));
        }
    }
    Ok(normalized)
}

/// [`validate_host_pattern`] for a host a tenant gets now: not the apex,
/// where the operator console and path-prefix tenants live.
pub(crate) fn validate_new_host(pattern: &str) -> Result<String, String> {
    let host = validate_host_pattern(pattern)?;
    match crate::tenancy::server::configured_apex_domain() {
        Some(apex) if super::org_host::is_apex(&host, &apex) => {
            Err(super::org_host::HostError::IsApex(host).to_string())
        }
        _ => Ok(host),
    }
}

/// The URL path segment this tenant answers to.
///
/// `PathPrefixResolver` takes the **first** path segment and looks up
/// `"/<segment>"`. So a stored prefix that is not exactly one
/// leading-slash segment — no slash, a second segment, a trailing slash
/// — cannot be produced by that lookup and never matches.
pub(crate) fn validate_path_prefix(prefix: &str) -> Result<(), String> {
    let Some(segment) = prefix.strip_prefix('/') else {
        return Err(format!(
            "path prefix `{prefix}` must start with `/` — the resolver looks up `/<segment>`"
        ));
    };
    if segment.is_empty() {
        return Err("path prefix `/` is the apex, which resolves to no tenant".into());
    }
    if segment.contains('/') {
        return Err(format!(
            "path prefix `{prefix}` has more than one segment — only the first segment of the \
             URL is matched, so this could never match"
        ));
    }
    if segment.bytes().all(|b| b == b'.') {
        return Err(format!(
            "path prefix `{prefix}` is a relative-path segment, not a tenant prefix"
        ));
    }
    let legal = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
    if let Some(bad) = segment.bytes().find(|b| !legal(*b)) {
        return Err(format!(
            "path prefix `{prefix}` contains `{}` — a path segment that needs escaping would \
             not match the decoded path",
            bad as char
        ));
    }
    Ok(())
}

/// A prefix a tenant may be given: legal, and not a segment the apex
/// serves first (operator console, health probes), which would hide it.
pub(crate) fn validate_new_path_prefix(prefix: &str) -> Result<(), String> {
    validate_path_prefix(prefix)?;
    let console = super::operator_console::CONSOLE_SEGMENTS
        .iter()
        .any(|seg| prefix.strip_prefix('/') == Some(seg));
    if console || crate::http::health::PROBE_PATHS.contains(&prefix) {
        return Err(format!(
            "path prefix `{prefix}` is an operator console route on the apex, which would \
             hide the tenant — choose another"
        ));
    }
    Ok(())
}

/// The TCP port this tenant answers on.
///
/// `i32` is the column's type, not the range of a port. `-1` and
/// `999999` both parsed and both stored, producing a tenant matched
/// against a port no listener can ever have.
pub(crate) fn validate_port(port: i32) -> Result<(), String> {
    if !(1..=65535).contains(&port) {
        return Err(format!(
            "port {port} is outside the 1–65535 a TCP port can be"
        ));
    }
    Ok(())
}

/// A request that passed [`checked_request`]. The only source of a new
/// tenant's stored `database_url` and of the URL its preflight probes.
pub(crate) struct CheckedRequest {
    /// `host_pattern` normalized.
    pub(crate) request: ProvisionRequest,
    /// The registry's; the request's, if it named one, equals it.
    pub(crate) backend: BackendKind,
    source: CheckedSource,
}

/// Where the database comes from, checked.
enum CheckedSource {
    Schema,
    Url(VettedUrl),
    /// Active, and on the registry's backend.
    Server(Box<super::DbServer>),
}

impl CheckedRequest {
    /// The database a saved server creates: the name filled in before the
    /// checks, else the slug.
    pub(crate) fn database_name(&self) -> &str {
        self.request
            .database_name
            .as_deref()
            .unwrap_or(&self.request.slug)
    }

    /// What goes in `Org.database_url` for an existing database.
    pub(crate) fn stored_database_url(&self) -> Option<String> {
        match &self.source {
            CheckedSource::Url(u) => Some(u.stored.clone()),
            CheckedSource::Schema | CheckedSource::Server(_) => None,
        }
    }

    /// The saved server to create the database on.
    pub(crate) fn server(&self) -> Option<&super::DbServer> {
        match &self.source {
            CheckedSource::Server(s) => Some(s),
            CheckedSource::Schema | CheckedSource::Url(_) => None,
        }
    }

    /// The resolved URL of an existing database, to probe.
    fn probe_target(&self) -> Option<&str> {
        match &self.source {
            CheckedSource::Url(u) => Some(&u.resolved),
            CheckedSource::Schema | CheckedSource::Server(_) => None,
        }
    }

    /// Where the new tenant's own and sibling names go, for the collision
    /// check; `None` on SQLite or for a URL naming no database.
    fn names(&self, registry: &crate::sql::Pool) -> Option<super::siblings::NewTenant> {
        use super::siblings::{NewTenant, ServerPlace};
        let slug = self.request.slug.clone();
        let mysql = self.backend == BackendKind::MySql;
        let (place, own, schema_mode) = match &self.source {
            CheckedSource::Schema => (
                ServerPlace::of_pool(registry)?,
                schema_name_for(&self.request)?,
                true,
            ),
            CheckedSource::Url(u) => (
                ServerPlace::of_url(&u.resolved)?,
                super::db_identity::url_database(&u.resolved)?,
                false,
            ),
            CheckedSource::Server(s) => {
                let own = self.database_name().to_owned();
                (ServerPlace::of_server(s, &own)?, own, false)
            }
        };
        Some(NewTenant {
            slug,
            place,
            own,
            claim_own: mysql || schema_mode,
            schema_mode,
        })
    }

    /// Reach the tenant's own database before anything is written. `Ok`
    /// when there is none. Shared by every create path.
    pub(crate) async fn preflight(&self) -> Result<(), TenancyError> {
        let Some(url) = self.probe_target() else {
            return Ok(());
        };
        preflight::check(url, &self.request.preflight)
            .await
            .map(|_| ())
            // `Validation`: the URL is wrong and the summary says what to
            // change. The driver's own words are logged, not shown.
            .map_err(|d| {
                tracing::warn!(
                    target: "rustango::tenancy::provision",
                    org = %self.request.slug,
                    detail = %d.detail,
                    "tenant connection check failed"
                );
                TenancyError::Validation(d.summary())
            })?;
        if !self.request.preflight.probe_writes {
            return Ok(());
        }
        // Migrations create and migrate the sibling databases with this login.
        let rights = preflight::sibling_rights(url, self.request.preflight.timeout).await?;
        rights.require("the tenant's login cannot use its sibling databases")
    }
}

/// Every free-text field, the database URL, then the routing clash check.
/// Shared with `api::create_tenant`.
pub(crate) async fn checked_request(
    urls: &super::pools::TenantUrls,
    registry_url: &str,
    request: &ProvisionRequest,
) -> Result<CheckedRequest, TenancyError> {
    let (registry, secrets) = (urls.registry(), urls.secrets());
    let normalized = validate_fields(request).map_err(TenancyError::Validation)?;
    let backend = BackendKind::of(registry);
    if let Some(asked) = normalized.backend.filter(|b| *b != backend) {
        return Err(TenancyError::Validation(format!(
            "the registry runs on {backend}, so a {asked} tenant cannot be opened; a tenant uses \
             the registry's backend"
        )));
    }
    backend
        .validate_storage_mode(normalized.mode())
        .map_err(|m| TenancyError::Validation(m.to_owned()))?;
    let source = match &normalized.storage {
        TenantStorage::Schema(_) => CheckedSource::Schema,
        TenantStorage::Database(DatabaseSource::Url(reference)) => CheckedSource::Url(
            vet_database_url(reference, secrets, registry, Some(registry_url)).await?,
        ),
        TenantStorage::Database(DatabaseSource::Server(name)) => CheckedSource::Server(Box::new(
            checked_server(
                registry,
                secrets,
                name,
                normalized
                    .database_name
                    .as_deref()
                    .unwrap_or(&normalized.slug),
                backend,
            )
            .await?,
        )),
    };
    if let Some(clash) = routing_clash(registry, &normalized).await? {
        return Err(TenancyError::Validation(format!(
            "{clash} is already used by another tenant"
        )));
    }
    let checked = CheckedRequest {
        request: normalized,
        backend,
        source,
    };
    if let Some(new) = checked.names(registry) {
        super::siblings::check_unique(urls, &new).await?;
    }
    Ok(checked)
}

/// The saved server `name`, refused unless it is active, on `backend`,
/// and a URL with a password could be stored for a tenant on it.
async fn checked_server(
    registry: &crate::sql::Pool,
    secrets: &TenantSecrets,
    name: &str,
    database: &str,
    backend: BackendKind,
) -> Result<super::DbServer, TenancyError> {
    let server = super::db_server::get(registry, name).await?;
    if !server.active {
        return Err(TenancyError::Validation(format!(
            "database server `{}` is inactive",
            server.name
        )));
    }
    if server.backend != backend {
        return Err(TenancyError::Validation(format!(
            "database server `{}` is a {} server, but the registry runs on {backend}",
            server.name, server.backend
        )));
    }
    super::provision_hooks::check_database_name(database).map_err(TenancyError::Validation)?;
    // Before any DDL: the login rustango mints is stored only sealed,
    // whatever the registry's strictness.
    if backend != BackendKind::Sqlite {
        if crate::crypto::aead::env_key().is_none() {
            return Err(TenancyError::Validation(format!(
                "{} is not set: the login rustango creates for a tenant is stored only sealed",
                crate::crypto::aead::KEY_VAR
            )));
        }
        let probe = format!("{backend}://tenant:password@localhost/{database}");
        super::secrets::stored_form(&probe, &probe, &secrets.clone().require_sealed())
            .await
            .map_err(TenancyError::Validation)?;
    }
    Ok(server)
}

/// A tenant database URL that passed [`vet_database_url`].
pub(crate) struct VettedUrl {
    /// The literal URL, secret opened. For probing only: never stored or shown.
    pub(crate) resolved: String,
    /// What goes in `Org.database_url`: the reference, or the literal sealed.
    pub(crate) stored: String,
}

/// [`check_database_url`], then the form to store: what create, edit and
/// storage moves write.
pub(crate) async fn vet_database_url(
    reference: &str,
    secrets: &TenantSecrets,
    registry: &crate::sql::Pool,
    registry_url: Option<&str>,
) -> Result<VettedUrl, TenancyError> {
    let resolved = check_database_url(reference, secrets, registry, registry_url).await?;
    let stored = super::secrets::stored_form(reference, &resolved, secrets)
        .await
        .map_err(TenancyError::Validation)?;
    Ok(VettedUrl { resolved, stored })
}

/// Resolve `reference`, then refuse a URL this registry's pools cannot
/// open or that names the registry itself, so a reference is checked like
/// a literal. Returns the resolved URL. Errors never echo it: it may be a
/// bare secret.
pub(crate) async fn check_database_url(
    reference: &str,
    secrets: &dyn SecretsResolver,
    registry: &crate::sql::Pool,
    registry_url: Option<&str>,
) -> Result<String, TenancyError> {
    let resolved = secrets
        .resolve(reference)
        .await
        .map_err(|e| TenancyError::Validation(format!("cannot resolve the database URL: {e}")))?;
    refuse_other_backend(&resolved, reference, registry).map_err(TenancyError::Validation)?;
    refuse_registry_pool_as(&resolved, reference, registry).map_err(TenancyError::Validation)?;
    if let Some(url) = registry_url {
        refuse_registry_url_as(&resolved, reference, url).map_err(TenancyError::Validation)?;
    }
    Ok(resolved)
}

/// `TenantPools<DB>` opens every tenant with the registry's driver, which
/// reads any URL as its own: a MySQL URL on a Postgres registry passes the
/// probe and then fails at pool build. Names `reference`, never `url`.
fn refuse_other_backend(
    url: &str,
    reference: &str,
    registry: &crate::sql::Pool,
) -> Result<(), String> {
    let want = BackendKind::of(registry);
    let shown = crate::sql::connect_diagnosis::redact(reference);
    match Endpoint::scheme_kind(url) {
        Some(got) if got == want => Ok(()),
        Some(got) => Err(format!(
            "{shown} is a {got} URL, but the registry runs on {want}; a tenant database must \
             use the registry's backend"
        )),
        // The text has no known scheme, so `redact` cannot mask it.
        None if reference == url => Err(format!("the database URL is not a {want} URL")),
        None => Err(format!("{shown} does not resolve to a {want} URL")),
    }
}

/// The schema, host, path prefix or port of `request` another tenant uses.
async fn routing_clash(
    registry: &crate::sql::Pool,
    request: &ProvisionRequest,
) -> Result<Option<String>, crate::sql::ExecError> {
    use super::org_host::{host_claimed, port_claimed, prefix_claimed, schema_claimed};
    if let Some(schema) = schema_name_for(request) {
        if schema_claimed(registry, &schema, None).await? {
            return Ok(Some(format!("schema `{schema}`")));
        }
    }
    if let Some(host) = &request.host_pattern {
        if host_claimed(registry, host, None).await? {
            return Ok(Some(format!("host `{host}`")));
        }
    }
    if let Some(prefix) = &request.path_prefix {
        if prefix_claimed(registry, prefix, None).await? {
            return Ok(Some(format!("path prefix `{prefix}`")));
        }
    }
    if let Some(port) = request.port {
        if port_claimed(registry, port, None).await? {
            return Ok(Some(format!("port {port}")));
        }
    }
    Ok(None)
}

/// Refuse a tenant URL that points at the registry's own database.
///
/// Otherwise provisioning runs the *tenant* migration chain into the
/// *registry*, creating tenant tables there and writing entries into
/// the registry's own ledger. Any destructive tenant migration would
/// then run against the registry.
///
/// Compares the [`Endpoint`] only, because two URLs may name the same
/// database with different credentials.
#[cfg(test)]
fn refuse_registry_url(tenant_url: &str, registry_url: &str) -> Result<(), String> {
    refuse_registry_url_as(tenant_url, tenant_url, registry_url)
}

/// [`refuse_registry_url`], naming `reference` (what the operator gave)
/// in errors instead of the resolved `tenant_url`.
fn refuse_registry_url_as(
    tenant_url: &str,
    reference: &str,
    registry_url: &str,
) -> Result<(), String> {
    let Some(kind) = Endpoint::scheme_kind(registry_url) else {
        return Ok(());
    };
    match Endpoint::parse(registry_url, kind) {
        Ok(registry) => refuse_endpoint(tenant_url, reference, kind, &registry),
        Err(_) => Ok(()),
    }
}

/// [`refuse_registry_url`] against the database the registry pool is
/// connected to.
#[cfg(test)]
fn refuse_registry_pool(tenant_url: &str, registry: &crate::sql::Pool) -> Result<(), String> {
    refuse_registry_pool_as(tenant_url, tenant_url, registry)
}

fn refuse_registry_pool_as(
    tenant_url: &str,
    reference: &str,
    registry: &crate::sql::Pool,
) -> Result<(), String> {
    let (kind, endpoint) = Endpoint::of_pool(registry);
    refuse_endpoint(tenant_url, reference, kind, &endpoint)
}

/// Errors name `reference`, password masked; the parse detail only when
/// it describes that same text.
fn refuse_endpoint(
    tenant_url: &str,
    reference: &str,
    kind: BackendKind,
    registry: &Endpoint,
) -> Result<(), String> {
    let shown = crate::sql::connect_diagnosis::redact(reference);
    let tenant = Endpoint::of_url(tenant_url, kind).map_err(|e| {
        if reference == tenant_url {
            format!("cannot read {shown} ({e}), so cannot tell it from the registry's own database")
        } else {
            format!(
                "cannot read what {shown} resolves to, so cannot tell it from the registry's \
                 own database"
            )
        }
    })?;
    if tenant.as_ref() == Some(registry) {
        return Err(format!(
            "this is the registry's own database ({shown}). A tenant needs its own — pointing one \
             here would run the tenant migrations over the registry"
        ));
    }
    Ok(())
}

/// Where a connection lands, as the backend's sqlx options read it, so
/// `?host=`, sockets, `PG*` env and default ports resolve as the pool did.
#[derive(Debug, PartialEq, Eq)]
enum Endpoint {
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    Server {
        place: Place,
        port: u16,
        database: Option<String>,
    },
    #[cfg(feature = "sqlite")]
    Sqlite(std::path::PathBuf),
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[derive(Debug, PartialEq, Eq)]
enum Place {
    /// Lowercased.
    Host(String),
    Socket(std::path::PathBuf),
}

impl Endpoint {
    fn scheme_kind(url: &str) -> Option<BackendKind> {
        BackendKind::of_url(url)
    }

    /// Read as the registry's backend connects it: sqlx ignores a PG/MySQL scheme and SQLite
    /// takes a bare path. `Ok(None)` when another scheme fails to parse, e.g. a secret reference.
    fn of_url(url: &str, kind: BackendKind) -> Result<Option<Self>, String> {
        match Self::parse(url, kind) {
            Ok(endpoint) => Ok(Some(endpoint)),
            Err(e) if Self::scheme_kind(url) == Some(kind) => Err(e),
            Err(_) => Ok(None),
        }
    }

    fn parse(url: &str, kind: BackendKind) -> Result<Self, String> {
        match kind {
            #[cfg(feature = "postgres")]
            BackendKind::Postgres => url
                .parse::<sqlx::postgres::PgConnectOptions>()
                .map(|o| Self::of_pg(&o))
                .map_err(|e| e.to_string()),
            #[cfg(feature = "mysql")]
            BackendKind::MySql => url
                .parse::<sqlx::mysql::MySqlConnectOptions>()
                .map(|o| Self::of_mysql(&o))
                .map_err(|e| e.to_string()),
            #[cfg(feature = "sqlite")]
            BackendKind::Sqlite => url
                .parse::<sqlx::sqlite::SqliteConnectOptions>()
                .map(|o| Self::Sqlite(sqlite_file(o.get_filename())))
                .map_err(|e| e.to_string()),
            #[allow(unreachable_patterns)]
            other => Err(format!("this build has no {} backend", other.as_str())),
        }
    }

    fn of_pool(pool: &crate::sql::Pool) -> (BackendKind, Self) {
        match pool {
            #[cfg(feature = "postgres")]
            crate::sql::Pool::Postgres(p) => {
                (BackendKind::Postgres, Self::of_pg(&p.connect_options()))
            }
            #[cfg(feature = "mysql")]
            crate::sql::Pool::Mysql(p) => {
                (BackendKind::MySql, Self::of_mysql(&p.connect_options()))
            }
            #[cfg(feature = "sqlite")]
            crate::sql::Pool::Sqlite(p) => (
                BackendKind::Sqlite,
                Self::Sqlite(sqlite_file(p.connect_options().get_filename())),
            ),
        }
    }

    /// No database means the server picks the user's name.
    #[cfg(feature = "postgres")]
    fn of_pg(o: &sqlx::postgres::PgConnectOptions) -> Self {
        Self::Server {
            place: Place::of(o.get_socket(), &crate::sql::pg_dial_host(o)),
            port: o.get_port(),
            database: Some(o.get_database().unwrap_or(o.get_username()).to_owned()),
        }
    }

    /// A MySQL socket is the whole address; the port is unused.
    #[cfg(feature = "mysql")]
    fn of_mysql(o: &sqlx::mysql::MySqlConnectOptions) -> Self {
        Self::Server {
            port: if o.get_socket().is_some() {
                0
            } else {
                o.get_port()
            },
            place: Place::of(o.get_socket(), o.get_host()),
            database: o.get_database().map(str::to_owned),
        }
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
impl Place {
    /// sqlx keeps a default or `PGHOST` socket dir in `host`, a `?host=/dir` one in `socket`.
    fn of(socket: Option<&std::path::PathBuf>, host: &str) -> Self {
        match socket {
            Some(s) => Self::Socket(file_identity(s)),
            None if host.starts_with('/') => Self::Socket(file_identity(Path::new(host))),
            None => Self::Host(crate::sql::server::normalized_host(host)),
        }
    }
}

/// The file SQLite opens: a `file:` URI names its path, percent-encoded, before `?`.
#[cfg(feature = "sqlite")]
pub(crate) fn sqlite_file(name: &Path) -> std::path::PathBuf {
    let name = name.to_string_lossy();
    let Some(uri) = name.strip_prefix("file:") else {
        return file_identity(Path::new(&*name));
    };
    let uri = uri.split(['?', '#']).next().unwrap_or_default();
    // `file://host/path`: only an empty or `localhost` authority is legal.
    let path = match uri.strip_prefix("//") {
        Some(rest) => rest.find('/').map_or("", |i| &rest[i..]),
        None => uri,
    };
    file_identity(Path::new(&crate::http::url_codec::percent_decode_path(
        path,
    )))
}

/// The file `path` opens, walked as SQLite's unix VFS does: `..` pops by
/// text, and each symlink is spliced in where it stands, up to 200 hops.
#[cfg(unix)]
fn file_identity(path: &Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::from("/");
    let mut hops = 0;
    if path.is_relative() {
        if let Ok(cwd) = std::env::current_dir() {
            walk_sqlite_path(&mut out, &cwd, &mut hops);
        }
    }
    walk_sqlite_path(&mut out, path, &mut hops);
    out
}

/// `appendAllPathElements` of `os_unix.c`.
#[cfg(unix)]
fn walk_sqlite_path(out: &mut std::path::PathBuf, path: &Path, hops: &mut u32) {
    use std::path::Component;
    const SQLITE_MAX_SYMLINK: u32 = 200;
    for part in path.components() {
        match part {
            Component::RootDir => *out = std::path::PathBuf::from("/"),
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir | Component::Prefix(_) => {}
            Component::Normal(name) => {
                out.push(name);
                let is_link = std::fs::symlink_metadata(&*out).is_ok_and(|m| m.is_symlink());
                if !is_link {
                    continue;
                }
                // SQLite refuses to open past the cap; the text is as good as any.
                *hops += 1;
                if *hops > SQLITE_MAX_SYMLINK {
                    return;
                }
                let Ok(target) = std::fs::read_link(&*out) else {
                    continue;
                };
                out.pop();
                walk_sqlite_path(out, &target, hops);
            }
        }
    }
}

/// `GetFullPathNameW`, as SQLite's Windows VFS: absolute, `..` popped by
/// text, links left alone.
#[cfg(not(unix))]
fn file_identity(path: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let abs = std::env::current_dir().map_or_else(|_| path.to_owned(), |d| d.join(path));
    let mut out = std::path::PathBuf::new();
    for part in abs.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Build a tenant URL on the same server as the registry, naming
/// `database`.
///
/// For the common "one Postgres, one database per tenant" setup. The
/// caller supplies a database *name*, not a URL, so the registry
/// password never reaches a page or a form post.
///
/// Returns `None` when the registry URL has no database segment to
/// replace, or names its server in the query, as a MySQL socket does; the
/// operator should then supply a full URL.
#[must_use]
pub fn tenant_url_on_registry_server(registry_url: &str, database: &str) -> Option<String> {
    // sqlite is a file path, not a server: "same server, other
    // database" means a sibling file.
    if let Some(rest) = registry_url.strip_prefix("sqlite:") {
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        // An in-memory registry has no directory to put a sibling in.
        let in_memory =
            path.starts_with(":memory:") || query.split('&').any(|q| q == "mode=memory");
        if path.is_empty() || in_memory {
            return None;
        }
        // A bare filename is relative to the working directory, which
        // is where the sibling belongs. Either separator: `C:\data\reg.db`
        // is a Windows path whichever OS reads the URL.
        let (dir, sep) = match path.rfind(['/', '\\']) {
            Some(i) => (&path[..i], &path[i..=i]),
            None => (".", "/"),
        };
        // A sqlite database is a file, so `acme` becomes `acme.db` and
        // `acme.db` is left as-is. The check ignores case: `acme.DB` is
        // the same file on a case-insensitive filesystem.
        let file = if std::path::Path::new(database)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("db"))
        {
            database.to_owned()
        } else {
            format!("{database}.db")
        };
        return Some(format!("sqlite://{dir}{sep}{file}?mode=rwc"));
    }

    let (scheme, rest) = registry_url.split_once("://")?;
    // Split the query off first: it can hold a `/` (`sslrootcert=/ca.pem`)
    // and its TLS options must carry over to the tenant.
    let (rest, query) = match rest.split_once('?') {
        Some((path, q)) => (path, Some(q)),
        None => (rest, None),
    };
    // These take the place of the host in the URL, and a tenant's URL may
    // not have them: what is left would point at another server.
    let elsewhere = |key: &str| matches!(key, "socket" | "host" | "hostaddr" | "port");
    if crate::sql::connect_diagnosis::query_pairs(query.unwrap_or_default())
        .any(|(key, _)| elsewhere(&key))
    {
        return None;
    }
    // Keep userinfo and authority; replace only the path segment.
    let (authority, _old_db) = rest.rsplit_once('/')?;
    if authority.is_empty() {
        return None;
    }
    Some(format!(
        "{scheme}://{authority}/{database}{}",
        super::logins::tls_query_suffix(query)
    ))
}

/// The schema a schema-mode tenant lives in: whatever the request
/// named, or the slug. `None` in database-mode, which has no schema.
pub(crate) fn schema_name_for(request: &ProvisionRequest) -> Option<String> {
    match &request.storage {
        TenantStorage::Schema(name) => {
            Some(crate::core::tenant::effective_schema(name.as_deref(), &request.slug).to_owned())
        }
        TenantStorage::Database(_) => None,
    }
}

/// The registry row for a validated request, slug-derived defaults
/// filled in.
fn new_org_row(
    checked: &CheckedRequest,
    schema_name: Option<String>,
    database_url: Option<String>,
) -> Org {
    let request = &checked.request;
    let mut o = Org::new(request.slug.clone());
    o.display_name = request
        .display_name
        .clone()
        .unwrap_or_else(|| request.slug.clone());
    o.storage_mode = request.mode();
    o.backend_kind = checked.backend;
    o.database_url = database_url;
    o.schema_name = schema_name;
    // `validate_fields` already filled in the `<slug>.<APEX>` default.
    o.host_pattern = request.host_pattern.clone();
    o.port = request.port;
    o.path_prefix = request.path_prefix.clone();
    // Inactive until the schema is in place. The resolver already
    // filters on this column, so it costs nothing on the hot path
    // and is the only signal that keeps a half-provisioned tenant
    // from serving. `ProvisionStep::Activate` flips it.
    o.active = false;
    o
}

/// `CREATE SCHEMA` on the registry. An existing schema is refused, not
/// adopted: it may hold another app's data, and `purge-tenant` drops it.
/// A resumed run never gets here; its schema is already in place.
///
/// Schema mode is Postgres-only: `CREATE SCHEMA` and `SET search_path`
/// do not exist on SQLite or MySQL. There are two separate refusals:
/// the build has no `postgres` feature, or it does but these pools are
/// not Postgres, which only a runtime downcast can tell.
pub(crate) async fn provision_schema<DB: TenantDb>(
    pools: &TenantPools<DB>,
    schema: &SchemaName,
    generation: super::logins::LoginGeneration,
) -> Result<(), TenancyError> {
    #[cfg(feature = "postgres")]
    {
        let pg_pools = (pools as &dyn std::any::Any)
            .downcast_ref::<TenantPools<sqlx::Postgres>>()
            .ok_or_else(|| {
                TenancyError::Validation(
                    "schema mode needs a Postgres registry — choose the database storage mode"
                        .into(),
                )
            })?;
        // Name checks and the clash test live with the other schema checks.
        let timeout = pg_pools.pool_config().database_pool_acquire_timeout;
        if crate::tenancy::pools::create_tenant_schema(
            pg_pools.pg_registry(schema.as_str())?,
            schema,
            timeout,
        )
        .await?
        {
            // Before migrate creates tables, so default privileges cover them.
            if let Err(e) = pg_pools
                .ensure_tenant_role(generation, schema.as_str())
                .await
            {
                release_schema(pools, schema).await;
                return Err(e);
            }
            return Ok(());
        }
        Err(TakenName::Schema(schema.to_string()).into())
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = (pools, schema, generation);
        Err(TenancyError::Validation(
            "schema mode is not available on this server — choose the database storage mode".into(),
        ))
    }
}

/// Drop the schema [`provision_schema`] just made when its `Org` row failed,
/// so a retry is not refused as taken. `RESTRICT`: an empty schema only.
pub(crate) async fn release_schema<DB: TenantDb>(pools: &TenantPools<DB>, schema: &SchemaName) {
    #[cfg(feature = "postgres")]
    if let Some(pg_pools) =
        (pools as &dyn std::any::Any).downcast_ref::<TenantPools<sqlx::Postgres>>()
    {
        if let Err(e) = drop_empty_schema(pg_pools, schema).await {
            tracing::warn!(target: "rustango::tenancy::provision", schema = %schema, error = %e, "could not drop the new schema or its role");
        }
    }
    #[cfg(not(feature = "postgres"))]
    let _ = (pools, schema);
}

/// [`release_schema`], telling the caller when it could not.
#[cfg(feature = "postgres")]
pub(crate) async fn drop_empty_schema(
    pools: &TenantPools<sqlx::Postgres>,
    schema: &SchemaName,
) -> Result<(), TenancyError> {
    let sql = schema.drop_sql(super::SchemaDrop::Restrict);
    crate::sql::audited::query(sql)
        .execute(pools.pg_registry(schema.as_str())?)
        .await?;
    pools.drop_tenant_role(schema.as_str()).await
}

/// Flip the tenant live.
pub(crate) async fn activate(registry: &crate::sql::Pool, org_id: i64) -> Result<(), TenancyError> {
    use crate::sql::UpdaterPool as _;
    let updated = Org::objects()
        .where_(Org::id.eq(org_id))
        .update()
        .set("active", true)
        .execute(registry)
        .await?;
    if updated == 0 {
        return Err(TenancyError::Validation(format!(
            "activate: no row updated for org {org_id} — was it deleted mid-provision?"
        )));
    }
    Ok(())
}

/// A record with no tenant this young may belong to a run in progress, so
/// it is not reclaimed.
pub(crate) const RECORD_IN_PROGRESS: std::time::Duration = std::time::Duration::from_secs(600);

/// A database this run created on a saved server, and its record. Dropped
/// again by [`Self::roll_back`] unless [`Self::keep`] is called.
pub(super) struct ServerDatabase {
    admin: super::server_admin::ServerAdmin,
    created: super::server_admin::Created,
    record: super::TenantDatabase,
    /// The sibling databases this run created, not ones already there.
    siblings: super::siblings::Prepared,
}

/// Fail the named step on purpose, so tests reach rollback paths no live
/// server can be made to hit (`RUSTANGO_PROVISION_FAIL_AT=<step>`).
#[cfg(feature = "testkit")]
fn injected_failure(step: ProvisionStep) -> Result<(), TenancyError> {
    if std::env::var("RUSTANGO_PROVISION_FAIL_AT").is_ok_and(|s| s == step.as_str()) {
        return Err(TenancyError::Validation(format!(
            "injected failure at {}",
            step.as_str()
        )));
    }
    Ok(())
}

#[cfg(not(feature = "testkit"))]
fn injected_failure(_: ProvisionStep) -> Result<(), TenancyError> {
    Ok(())
}

/// What [`ServerDatabase::roll_back`] managed.
pub(super) struct RolledBack {
    database: crate::sql::DatabaseName,
    login: Option<crate::sql::LoginName>,
    /// The sibling databases the run created and dropped again.
    siblings_dropped: Vec<String>,
    /// The ones it created and could not drop.
    siblings_left: Vec<String>,
    left: Left,
}

/// What of a failed run is still there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    Nothing,
    /// The tenant row, without a URL.
    Row,
    /// The login, recorded: the database is gone. `row`: the tenant row
    /// stays too, without a URL.
    Login {
        row: bool,
    },
    /// The database and login, recorded.
    Database,
}

impl RolledBack {
    /// Nothing of `created` dropped yet.
    fn none(created: &super::server_admin::Created) -> Self {
        Self {
            database: created.database.clone(),
            login: created.login.as_ref().map(|l| l.name().clone()),
            siblings_dropped: Vec::new(),
            siblings_left: Vec::new(),
            left: Left::Database,
        }
    }

    /// The drop failed with `e`: find what is left and fail the step with it.
    /// `row`: the tenant row is there too.
    async fn not_dropped(
        &mut self,
        admin: &super::server_admin::ServerAdmin,
        e: &TenancyError,
        row: bool,
        rep: &Reporter<'_>,
    ) {
        tracing::error!(
            target: "rustango::tenancy::provision",
            database = %self.database,
            error = %e,
            "could not drop the tenant database a failed run created, or its login"
        );
        // Asked, not guessed: unsure counts as still there.
        let gone = self.login.is_some()
            && matches!(admin.database_exists(&self.database).await, Ok(false));
        if gone {
            self.left = Left::Login { row };
        }
        let text = RunText::about_database(
            if gone {
                "the database is gone, but its login could not be dropped and remains"
            } else {
                "could not drop what this run created; it remains"
            },
            &self.database,
            self.login.as_ref(),
        );
        rep.failed_with(ProvisionStep::Rollback, text).await;
    }

    /// For an error message. Names only, never the URL.
    pub(super) fn describe(&self) -> String {
        let mut what = match &self.login {
            Some(l) => format!("database `{}` and login `{l}`", self.database),
            None => format!("database `{}`", self.database),
        };
        if !self.siblings_dropped.is_empty() {
            what.push_str(&format!(
                " (with siblings `{}`)",
                self.siblings_dropped.join("`, `")
            ));
        }
        let what = match self.siblings_left.as_slice() {
            [] => what,
            left => format!("{what} (siblings `{}` remain)", left.join("`, `")),
        };
        let database = &self.database;
        let login = self
            .login
            .as_ref()
            .map_or_else(String::new, |l| format!(" `{l}`"));
        match self.left {
            Left::Nothing => format!("the new {what} were dropped and the tenant removed"),
            Left::Row => format!(
                "the new {what} were dropped, but the tenant row could not be removed; it \
                 was left inactive without a database URL"
            ),
            Left::Login { row: true } => format!(
                "the new database `{database}` is gone, but its login{login} could not be \
                 dropped and remains; the tenant cannot be resumed: purge it, then create it again"
            ),
            Left::Login { row: false } => format!(
                "the new database `{database}` is gone, but its login{login} could not be \
                 dropped and remains, recorded in rustango_tenant_databases; a retry reclaims it"
            ),
            Left::Database => format!(
                "the new {what} could not be dropped and remain, recorded in \
                 rustango_tenant_databases; a retry reclaims them"
            ),
        }
    }
}

/// The checks a create runs before any DDL, and no DDL: slug free, fields
/// and routing, the URL vetted, or server rights and names free. Returns
/// an existing database's resolved URL, to probe; never show it.
pub(crate) async fn dry_run(
    urls: &super::pools::TenantUrls,
    deriver: &super::logins::fleet::Deriver<'_>,
    registry_url: &str,
    request: &ProvisionRequest,
) -> Result<Option<String>, TenancyError> {
    let registry = urls.registry();
    let taken = Org::objects()
        .where_(Org::slug.eq(request.slug.clone()))
        .first(registry)
        .await?;
    if taken.is_some() {
        return Err(TakenName::Slug(request.slug.clone()).into());
    }
    let checked = checked_request(urls, registry_url, request).await?;
    let Some(server) = checked.server() else {
        return Ok(checked.probe_target().map(ToOwned::to_owned));
    };
    let (admin, _) = ServerDatabase::open(server, registry).await?;
    let name = match crate::sql::DatabaseName::new(checked.database_name()) {
        Ok(n) => n,
        Err(e) => {
            admin.close().await;
            return Err(TenancyError::Validation(e.to_string()));
        }
    };
    let login = match derived_login(&admin, &name, deriver) {
        Ok(Some((l, _, _))) => l.login().clone(),
        Ok(None) => crate::sql::Login::new(super::server_admin::tenant_login_name(&name)),
        Err(e) => {
            admin.close().await;
            return Err(e.into());
        }
    };
    let free = admin.names_free(&name, &login).await;
    admin.close().await;
    free?;
    Ok(None)
}

/// The derived login a new database on `admin`'s server gets from
/// `deriver`; `None` for a SQLite directory, whose tenants have no login.
fn derived_login(
    admin: &super::server_admin::ServerAdmin,
    name: &crate::sql::DatabaseName,
    deriver: &super::logins::fleet::Deriver<'_>,
) -> Result<
    Option<(
        super::logins::TenantLogin,
        crate::sql::server::LoginScope,
        super::logins::TenantUrl,
    )>,
    super::logins::LoginError,
> {
    let (Some(url), Some(pool)) = (admin.admin_url(), admin.server_pool()) else {
        return Ok(None);
    };
    super::logins::fleet::new_tenant_login(url, name, pool.dialect().kind(), deriver).map(Some)
}

/// The registry database's utf8mb4 collation, which tenant databases copy:
/// the app was built against it. `Err` when it cannot be read.
async fn registry_collation(
    registry: &crate::sql::Pool,
) -> Result<Option<crate::sql::Collation>, crate::sql::ExecError> {
    let Some(sql) = registry.dialect().default_collation_sql() else {
        return Ok(None);
    };
    let rows: Vec<(String,)> = crate::sql::raw_query_pool(sql, Vec::new(), registry).await?;
    Ok(rows
        .into_iter()
        .next()
        .and_then(|(c,)| crate::sql::Collation::new(c).ok()))
}

/// The collation `admin` should create databases with, and a warning when
/// it falls back to the server's own utf8mb4 default.
pub(super) async fn collation_for(
    admin: &super::server_admin::ServerAdmin,
    registry: &crate::sql::Pool,
    server: &str,
) -> (Option<crate::sql::Collation>, Option<&'static str>) {
    match registry_collation(registry).await {
        Ok(Some(c)) if admin.supports_collation(&c).await == Some(false) => {
            tracing::warn!(target: "rustango::tenancy::provision", server, collation = c.as_str(), "the server lacks the registry's collation; using its utf8mb4 default");
            (
                None,
                Some("the server lacks the registry's collation, so its utf8mb4 default is used"),
            )
        }
        Ok(c) => (c, None),
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::provision", server, error = %e, "could not read the registry's collation");
            (None, Some("could not read the registry's collation, so the server's utf8mb4 default is used"))
        }
    }
}

/// `e`, with what the rollback did added. A cause that is not
/// operator-facing is logged and replaced, so the leftovers always show.
pub(super) fn with_undone(e: TenancyError, undone: &RolledBack) -> TenancyError {
    // Nothing of this run is left, so it may go on under another slug.
    if matches!(e, TenancyError::Taken(_))
        && matches!(undone.left, Left::Nothing | Left::Row)
        && undone.siblings_left.is_empty()
    {
        return e;
    }
    match e.refusal() {
        Some(m) => TenancyError::Validation(format!("{m} So {}.", undone.describe())),
        None => {
            let other = e;
            tracing::error!(target: "rustango::tenancy::provision", error = %other, "provisioning on a saved server failed");
            TenancyError::Validation(format!(
                "provisioning failed (the cause is in the server log), so {}.",
                undone.describe()
            ))
        }
    }
}

/// Empty `org`'s database URL and keep it inactive. An `org` never saved
/// is an error, not an update of id 0.
async fn forget_database(
    registry: &crate::sql::Pool,
    org: &Org,
) -> Result<(), crate::sql::ExecError> {
    use crate::sql::UpdaterPool as _;
    Org::objects()
        .where_(Org::id.eq(org.id.require()?))
        .update()
        .set("database_url", None::<String>)
        .set("active", false)
        .execute(registry)
        .await?;
    Ok(())
}

/// [`forget_database`] for a rollback: never leave a row pointing at a
/// dropped database.
async fn forget_dropped(registry: &crate::sql::Pool, org: &Org) {
    if let Err(e) = forget_database(registry, org).await {
        tracing::error!(target: "rustango::tenancy::provision", org = %org.slug, error = %e, "could not empty the database URL of a rolled-back tenant");
    }
}

/// Note that the database now exists. A failure leaves `created = false`,
/// which a retry treats with care.
async fn mark_created(record: &mut super::TenantDatabase, registry: &crate::sql::Pool) {
    use crate::sql::UpdaterPool as _;
    let id = match record.id.require() {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::provision", error = %e, "could not mark the tenant database created");
            return;
        }
    };
    let marked = super::TenantDatabase::objects()
        .where_(super::TenantDatabase::id.eq(id))
        .update()
        .set("created", true)
        .execute(registry)
        .await;
    match marked {
        Ok(_) => record.created = true,
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::provision", error = %e, "could not mark the tenant database created");
        }
    }
}

/// What [`reclaim_record`] did.
pub(super) enum Reclaimed {
    /// The database and the record are gone.
    Dropped(Option<crate::sql::LoginName>),
    /// There was no database: only the record went.
    Nothing,
    /// A database of that name exists that rustango may not have made.
    /// Nothing was touched.
    Unsure,
}

impl Reclaimed {
    /// Refuse to go on with `name` when what is there may not be ours.
    pub(super) fn or_refuse(self, name: &crate::sql::DatabaseName) -> Result<Self, TenancyError> {
        match self {
            Self::Unsure => Err(TenancyError::Validation(format!(
                "a run was interrupted while creating database `{name}`, and a database of that \
                 name exists that may not be rustango's; choose another slug, or drop it on the \
                 server and retry"
            ))),
            done => Ok(done),
        }
    }
}

/// Clear what interrupted runs left for `name` on `server`, and for `slug`
/// under other names (a random name differs on each try), before creating
/// `name` again.
async fn reclaim(
    admin: &super::server_admin::ServerAdmin,
    server: &super::DbServer,
    slug: &str,
    name: &crate::sql::DatabaseName,
    urls: &super::pools::TenantUrls,
    rep: &Reporter<'_>,
) -> Result<(), TenancyError> {
    type T = super::TenantDatabase;
    let registry = urls.registry();
    let mut left: Vec<T> = T::objects()
        .where_(T::server_name.eq(server.name.clone()))
        .where_(T::database_name.eq(name.to_string()))
        .fetch(registry)
        .await?;
    let of_slug: Vec<T> = T::objects()
        .where_(T::org_slug.eq(slug.to_owned()))
        .where_(T::org_id.is_null())
        .where_(T::made_by_app.eq(false))
        .fetch(registry)
        .await?;
    left.extend(
        of_slug
            .into_iter()
            .filter(|r| r.server_name != server.name || r.database_name != name.as_str()),
    );
    for record in left {
        let bad = |e: crate::sql::InvalidName| TenancyError::Validation(e.to_string());
        let old = crate::sql::DatabaseName::new(record.database_name.clone()).map_err(bad)?;
        let same = record.server_name == server.name;
        let own_name = same && old == *name;
        let done = if same {
            reclaim_record(admin, server, record, urls).await
        } else {
            let other = super::db_server::get(registry, &record.server_name).await?;
            let admin = other
                .connect(super::db_server::ADMIN_CONNECT_TIMEOUT)
                .await?;
            let done = reclaim_record(&admin, &other, record, urls).await;
            admin.close().await;
            done
        };
        let done = match done {
            // Another name for the same slug: its run has the slug.
            Err(e @ TenancyError::Taken(_)) if !own_name => {
                return Err(TakenName::SlugInProgress {
                    slug: slug.to_owned(),
                    why: e.refusal().unwrap_or_default(),
                }
                .into())
            }
            done => done?,
        };
        // Only the name this run is about to take blocks it.
        let done = if own_name {
            done.or_refuse(name)?
        } else {
            done
        };
        let text = match &done {
            Reclaimed::Nothing => continue,
            Reclaimed::Dropped(login) => RunText::about_database(
                "dropped what an interrupted run left",
                &old,
                login.as_ref(),
            ),
            Reclaimed::Unsure => RunText::about_database(
                "left alone, as an interrupted run may not have made it",
                &old,
                None,
            ),
        };
        rep.step(ProvisionStep::Rollback, Progress::Started).await;
        rep.step(ProvisionStep::Rollback, Progress::Done(text))
            .await;
    }
    Ok(())
}

/// Deal with a `record` an interrupted run left on `admin`'s server. A
/// database the record says rustango created is dropped; one it may not
/// have created is never dropped. Refused while its tenant or run lives, or
/// while any tenant's URL may name it: a failed link and a changed slug
/// leave a live tenant's record looking dead.
pub(super) async fn reclaim_record(
    admin: &super::server_admin::ServerAdmin,
    saved: &super::DbServer,
    record: super::TenantDatabase,
    urls: &super::pools::TenantUrls,
) -> Result<Reclaimed, TenancyError> {
    let registry = urls.registry();
    let name = crate::sql::DatabaseName::new(record.database_name.clone())
        .map_err(|e| TenancyError::Validation(e.to_string()))?;
    let server = &record.server_name;
    if let Some(org) = record.live_org(registry).await? {
        // As when a racing create made it since this run looked.
        return Err(TakenName::DatabaseOf {
            name: name.to_string(),
            server: server.clone(),
            tenant: org.slug,
        }
        .into());
    }
    let cutoff =
        chrono::Utc::now() - chrono::Duration::from_std(RECORD_IN_PROGRESS).unwrap_or_default();
    if record.org_id.is_none() && record.created_at.get().is_some_and(|t| *t > cutoff) {
        return Err(TakenName::DatabaseInProgress {
            name: name.to_string(),
            server: server.clone(),
        }
        .into());
    }
    if !record.created {
        // The run stopped around its `CREATE`: it may be someone else's.
        if admin.database_exists(&name).await? {
            return Ok(Reclaimed::Unsure);
        }
        record.delete(registry).await?;
        return Ok(Reclaimed::Nothing);
    }
    let what = format!("database `{name}` on server `{server}`");
    super::decommission::refuse_named_elsewhere(urls, None, saved, &name, &what).await?;
    // The login the record names; a SQLite registry records none, so the
    // one this run would have made. An app's database has no login of its own.
    let login = match record.login()? {
        Some(l) => Some(l),
        None if record.made_by_app => None,
        None => Some(crate::sql::Login::new(
            super::server_admin::tenant_login_name(&name),
        )),
    };
    let dropped = match (&login, record.org_id) {
        (Some(login), _) => admin.drop_tenant_database(&name, login).await,
        (None, Some(org)) => {
            let tag = super::pools::tenant_session_tag(org);
            admin.drop_database(&name, Some(&tag)).await
        }
        (None, None) => admin.drop_database(&name, None).await,
    };
    if let Err(e) = dropped {
        tracing::error!(target: "rustango::tenancy::provision", database = %name, error = %e, "could not drop what an interrupted run left");
        let login = login.map_or_else(String::new, |l| format!(" and login `{}`", l.name()));
        return Err(TenancyError::Validation(format!(
            "an interrupted run left database `{name}`{login}, which could not be dropped; drop \
             it on the server, then retry"
        )));
    }
    record.delete(registry).await?;
    Ok(Reclaimed::Dropped(login.map(|l| l.name().clone())))
}

/// Why the new login could not sign in, and where to look.
fn login_refused(
    login: &crate::sql::LoginName,
    db: &crate::sql::DatabaseName,
    d: &crate::sql::connect_diagnosis::ConnectDiagnosis,
) -> String {
    use crate::sql::connect_diagnosis::ConnectFault;
    let hint = match d.fault {
        ConnectFault::AuthFailed | ConnectFault::LoginNotAllowed => {
            " Check that pg_hba.conf admits it (rules can name users), and on MySQL or \
             MariaDB that no more specific account of that name, or an anonymous \
             ''@'localhost' account, shadows it."
        }
        _ => "",
    };
    format!(
        "the new login `{login}` cannot sign in to database `{db}`: {}.{hint}",
        d.summary()
    )
}

impl ServerDatabase {
    /// Log in to `server` and refuse it unless its admin may provision.
    /// Nothing is created yet. Also returns a collation warning, if any.
    pub(super) async fn open(
        server: &super::DbServer,
        registry: &crate::sql::Pool,
    ) -> Result<(super::server_admin::ServerAdmin, Option<&'static str>), TenancyError> {
        let admin = server
            .connect(super::db_server::ADMIN_CONNECT_TIMEOUT)
            .await?;
        let (collation, warning) = collation_for(&admin, registry, &server.name).await;
        let admin = admin.with_collation(collation);
        let report = match admin.probe().await {
            Ok(r) => r,
            Err(e) => {
                admin.close().await;
                return Err(e.into());
            }
        };
        let rights = report.rights();
        if !rights.is_ready() {
            admin.close().await;
            return Err(TenancyError::Validation(rights.refusal(&format!(
                "database server `{}` cannot create tenant databases",
                server.name
            ))));
        }
        Ok((admin, warning))
    }

    /// Create database `database` for tenant `slug` and its own login with
    /// a random password, reporting each stage. The record is written first, so an
    /// interrupted run leaves a database that is always findable. An
    /// existing database or login is refused; a failed create leaves
    /// nothing behind.
    pub(super) async fn create(
        admin: super::server_admin::ServerAdmin,
        server: &super::DbServer,
        slug: &str,
        database: &str,
        urls: &super::pools::TenantUrls,
        deriver: &super::logins::fleet::Deriver<'_>,
        rep: &Reporter<'_>,
    ) -> Result<Self, TenancyError> {
        match Self::create_inner(&admin, server, slug, database, urls, deriver, rep).await {
            Ok((created, record)) => Ok(Self {
                admin,
                created,
                record,
                siblings: super::siblings::Prepared::default(),
            }),
            Err(e) => {
                admin.close().await;
                Err(e)
            }
        }
    }

    async fn create_inner(
        admin: &super::server_admin::ServerAdmin,
        server: &super::DbServer,
        slug: &str,
        database: &str,
        urls: &super::pools::TenantUrls,
        deriver: &super::logins::fleet::Deriver<'_>,
        rep: &Reporter<'_>,
    ) -> Result<(super::server_admin::Created, super::TenantDatabase), TenancyError> {
        use super::server_admin::CreateStage;
        let registry = urls.registry();
        let stage_step = |s: CreateStage| match s {
            CreateStage::Login => ProvisionStep::CreateLogin,
            CreateStage::Grant => ProvisionStep::Grant,
            _ => ProvisionStep::CreateDatabase,
        };
        let name = match crate::sql::DatabaseName::new(database) {
            Ok(n) => n,
            Err(e) => {
                return rep
                    .fail(
                        ProvisionStep::CreateDatabase,
                        TenancyError::Validation(e.to_string()),
                    )
                    .await;
            }
        };
        // A server tenant logs in as its derived login; a SQLite one has none.
        let derived = match derived_login(admin, &name, deriver) {
            Ok(d) => d,
            Err(e) => return rep.fail(ProvisionStep::CreateLogin, e.into()).await,
        };
        let login = derived.as_ref().map_or_else(
            || crate::sql::Login::new(super::server_admin::tenant_login_name(&name)),
            |(l, _, _)| l.login().clone(),
        );
        if let Err(e) = reclaim(admin, server, slug, &name, urls, rep).await {
            return rep.fail(ProvisionStep::CreateDatabase, e).await;
        }
        let mut record = super::TenantDatabase {
            id: Auto::default(),
            org_slug: slug.to_owned(),
            org_id: None,
            server_name: server.name.clone(),
            database_name: name.to_string(),
            login_name: derived.as_ref().map(|(l, _, _)| l.name().to_owned()),
            created: false,
            made_by_app: false,
            created_at: Auto::default(),
        };
        if let Err(e) = record.insert(registry).await {
            let e = if e.is_unique_violation() {
                TakenName::DatabaseInProgress {
                    name: name.to_string(),
                    server: server.name.clone(),
                }
                .into()
            } else {
                e.into()
            };
            return rep.fail(ProvisionStep::CreateDatabase, e).await;
        }
        if let Some((tenant, scope, url)) = &derived {
            let created = Self::create_derived(
                admin,
                server,
                slug,
                &name,
                tenant,
                scope,
                url,
                &mut record,
                registry,
                rep,
            )
            .await?;
            return Ok((created, record));
        }
        let password = crate::sql::LoginPassword::generate();
        let current = std::sync::Mutex::new(None::<ProvisionStep>);
        let result = admin
            .create_tenant_database_with(&name, &login, &password, |stage| {
                let step = stage_step(stage);
                let prev = current
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace(step);
                async move {
                    if let Some(prev) = prev {
                        rep.step(prev, Progress::Ok).await;
                    }
                    rep.step(step, Progress::Started).await;
                }
            })
            .await;
        let last = current
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unwrap_or(ProvisionStep::CreateDatabase);
        let created = match result {
            Ok(c) => c,
            // The create made a database it could not undo: ours, so a
            // retry may reclaim it.
            Err(e @ super::server_admin::TenantDbError::RollbackFailed { .. }) => {
                mark_created(&mut record, registry).await;
                return rep.fail(last, e.into()).await;
            }
            Err(e) => {
                // Nothing of ours exists: the create made nothing or undid it,
                // or found someone else's database.
                if let Err(d) = record.clone().delete(registry).await {
                    tracing::warn!(target: "rustango::tenancy::provision", error = %d, "could not delete the record of a failed create");
                }
                return rep.fail(last, e.into()).await;
            }
        };
        mark_created(&mut record, registry).await;
        rep.step(last, Progress::Ok).await;
        if created.login.is_none() {
            for step in [
                ProvisionStep::CreateLogin,
                ProvisionStep::Grant,
                ProvisionStep::CheckLogin,
            ] {
                rep.step(step, Progress::Skipped("a SQLite tenant has no login"))
                    .await;
            }
        }
        Ok((created, record))
    }

    /// The database alone, then its derived login through the login
    /// service. A failure drops both; the record goes with them.
    #[allow(clippy::too_many_arguments)]
    async fn create_derived(
        admin: &super::server_admin::ServerAdmin,
        server: &super::DbServer,
        slug: &str,
        name: &crate::sql::DatabaseName,
        tenant: &super::logins::TenantLogin,
        scope: &crate::sql::server::LoginScope,
        url: &super::logins::TenantUrl,
        record: &mut super::TenantDatabase,
        registry: &crate::sql::Pool,
        rep: &Reporter<'_>,
    ) -> Result<super::server_admin::Created, TenancyError> {
        let forget = |record: super::TenantDatabase| async move {
            if let Err(d) = record.delete(registry).await {
                tracing::warn!(target: "rustango::tenancy::provision", error = %d, "could not delete the record of a failed create");
            }
        };
        rep.step(ProvisionStep::CreateDatabase, Progress::Started)
            .await;
        // An existing login is refused, never taken over.
        let made = async {
            admin.names_free(name, tenant.login()).await?;
            admin.create_database_alone(name).await
        }
        .await;
        if let Err(e) = made {
            forget(record.clone()).await;
            return rep.fail(ProvisionStep::CreateDatabase, e.into()).await;
        }
        mark_created(record, registry).await;
        rep.step(ProvisionStep::CreateDatabase, Progress::Ok).await;
        rep.step(ProvisionStep::CreateLogin, Progress::Started)
            .await;
        let created = super::server_admin::Created::on_server(
            name.clone(),
            tenant.login().clone(),
            url.with_login(tenant).expose().to_owned(),
        );
        let ensured = async {
            let own = server
                .connect(super::db_server::ADMIN_CONNECT_TIMEOUT)
                .await?;
            super::logins::fleet::create_tenant_login(own, slug, tenant, scope, url).await?;
            injected_failure(ProvisionStep::CreateLogin)
        }
        .await;
        if let Err(e) = ensured {
            // A login the server will not let sign in: say why, as a check would.
            let e = match e {
                TenancyError::Login(
                    super::logins::LoginError::SecretMismatch { .. }
                    | super::logins::LoginError::LoginRefused { .. }
                    | super::logins::LoginError::ProbeFailed { .. },
                ) => match crate::sql::Pool::connect_diagnosed(
                    url.with_login(tenant).expose(),
                    super::db_server::ADMIN_CONNECT_TIMEOUT,
                )
                .await
                {
                    Err(d) => {
                        TenancyError::Validation(login_refused(tenant.login().name(), name, &d))
                    }
                    Ok(pool) => {
                        pool.close().await;
                        e
                    }
                },
                e => e,
            };
            rep.step(ProvisionStep::Rollback, Progress::Started).await;
            let mut undone = RolledBack::none(&created);
            // Both names were free before this run, so a forced drop hits only its own.
            let e = match admin.roll_back(created).await {
                Ok(()) => {
                    forget(record.clone()).await;
                    let text = RunText::about_database(
                        "dropped what the failed create made",
                        name,
                        Some(tenant.login().name()),
                    );
                    rep.step(ProvisionStep::Rollback, Progress::Done(text))
                        .await;
                    e
                }
                // Marked created: a retry reclaims them.
                Err(u) => {
                    undone.not_dropped(admin, &u.into(), false, rep).await;
                    with_undone(e, &undone)
                }
            };
            return rep.fail(ProvisionStep::CreateLogin, e).await;
        }
        rep.step(ProvisionStep::CreateLogin, Progress::Ok).await;
        // The login service granted the plan with the login.
        rep.step(ProvisionStep::Grant, Progress::Started).await;
        rep.step(ProvisionStep::Grant, Progress::Ok).await;
        Ok(created)
    }

    /// Sign in as the new login. A server rule can refuse a login the
    /// create accepted, and the migrate step would then fail obscurely.
    pub(super) async fn check_login(&self, rep: &Reporter<'_>) -> Result<(), TenancyError> {
        let Some(login) = &self.created.login else {
            return Ok(());
        };
        rep.step(ProvisionStep::CheckLogin, Progress::Started).await;
        if let Err(e) = injected_failure(ProvisionStep::CheckLogin) {
            return rep.fail(ProvisionStep::CheckLogin, e).await;
        }
        match crate::sql::Pool::connect_diagnosed(
            self.created.url(),
            super::db_server::ADMIN_CONNECT_TIMEOUT,
        )
        .await
        {
            Ok(pool) => {
                pool.close().await;
                rep.step(ProvisionStep::CheckLogin, Progress::Ok).await;
                Ok(())
            }
            Err(d) => {
                tracing::warn!(target: "rustango::tenancy::provision", detail = %d.detail, "the new tenant login cannot sign in");
                let e = TenancyError::Validation(login_refused(
                    login.name(),
                    &self.created.database,
                    &d,
                ));
                rep.fail(ProvisionStep::CheckLogin, e).await
            }
        }
    }

    /// What goes in `Org.database_url`: the tenant URL, always sealed. A
    /// login rustango minted is never stored in plain text.
    pub(super) async fn stored_url(
        &self,
        registry: &crate::sql::Pool,
        secrets: &TenantSecrets,
        registry_url: &str,
    ) -> Result<String, TenancyError> {
        let strict = secrets.clone().require_sealed();
        // A derived login's password is filled in by every pod: never stored.
        let url = match &self.created.login {
            Some(login) => super::logins::TenantUrl::new(self.created.url().to_owned())?
                .stored_for(login.name().as_str())
                .expose()
                .to_owned(),
            None => self.created.url().to_owned(),
        };
        let vetted = vet_database_url(&url, &strict, registry, Some(registry_url)).await?;
        Ok(vetted.stored)
    }

    /// Link the record to the new tenant row. A failure only loses the
    /// link; the slug still names it.
    pub(super) async fn attach(&mut self, registry: &crate::sql::Pool, org_id: i64) {
        use crate::sql::UpdaterPool as _;
        let Some(id) = self.record.id.get().copied() else {
            return;
        };
        self.record.org_id = Some(org_id);
        let res = super::TenantDatabase::objects()
            .where_(super::TenantDatabase::id.eq(id))
            .update()
            .set("org_id", Some(org_id))
            .execute(registry)
            .await;
        if let Err(e) = res {
            tracing::warn!(target: "rustango::tenancy::provision", error = %e, "could not link the tenant database record");
        }
    }

    /// MySQL: the rule's siblings for the new database, claimed for `org`,
    /// created with the admin login and granted to the tenant login, which
    /// migrates them. The tenant login could not create them itself.
    pub(super) async fn prepare_siblings(
        &mut self,
        registry: &crate::sql::Pool,
        secrets: &TenantSecrets,
        org: &Org,
    ) -> Result<(), TenancyError> {
        use super::siblings::{self, SiblingGrant};
        let Some(login) = &self.created.login else {
            return Ok(());
        };
        // Postgres: the tenant login creates its own schemas when it migrates.
        let mysql = self
            .admin
            .server_pool()
            .is_some_and(|p| p.dialect().kind() == crate::sql::DialectKind::Mysql);
        if !mysql
            || crate::sql::schema_alias::schema_alias_rule().is_none()
            || !siblings::separate(org)
        {
            return Ok(());
        }
        let Some(pool) = self.admin.connect_to(&self.created.database).await? else {
            return Ok(());
        };
        crate::sql::tag_tenant_database(&pool);
        let grant = SiblingGrant {
            to: login.account(),
            rights: crate::sql::server::Rights::Migrate,
        };
        let done = &mut self.siblings;
        let r = async {
            let placement = crate::migrate::places::Placement::for_run(&pool).await?;
            let taken = siblings::Taken::build(registry, secrets).await?;
            // A new tenant's sibling that exists is not its own.
            let existing = siblings::Existing::Refuse;
            siblings::prepare(
                registry,
                org,
                &pool,
                &placement,
                &taken,
                existing,
                Some(grant),
                done,
            )
            .await?;
            injected_failure(ProvisionStep::Grant)
        }
        .await;
        pool.close().await;
        r
    }

    /// The run succeeded: keep everything.
    pub(super) async fn keep(self) {
        self.admin.close().await;
    }

    /// Drop the database and login, then the record and `org` if given.
    /// When the drop fails both rows stay, so a resuming retry or a purge
    /// still finds the database. When only the login is left, the row loses
    /// its URL: a purge drops the login, and nothing opens a gone database.
    pub(super) async fn roll_back<DB: TenantDb>(
        self,
        pools: &TenantPools<DB>,
        org: Option<&Org>,
        rep: &Reporter<'_>,
    ) -> RolledBack {
        rep.step(ProvisionStep::Rollback, Progress::Started).await;
        let registry = pools.registry_pool();
        let mut undone = RolledBack::none(&self.created);
        if let Some(org) = org {
            // Its pool holds sessions in the database about to go.
            pools.close_tenant(&org.slug).await;
        }
        // Only what this run made: a sibling that was there stays.
        let created = &self.siblings.created;
        let siblings = match self.admin.server_pool() {
            Some(pool) if !created.is_empty() => {
                super::siblings::drop_all(pool, created, &mut undone.siblings_dropped).await
            }
            _ => Ok(()),
        };
        undone.siblings_left = created
            .iter()
            .map(ToString::to_string)
            .filter(|s| !undone.siblings_dropped.contains(s))
            .collect();
        let dropped = match siblings {
            Ok(()) => self.admin.roll_back(self.created).await.map_err(Into::into),
            Err(e) => Err(e),
        };
        if let Err(e) = dropped {
            undone
                .not_dropped(&self.admin, &e, org.is_some(), rep)
                .await;
            self.admin.close().await;
            if let (Left::Login { .. }, Some(org)) = (undone.left, org) {
                forget_dropped(&registry, org).await;
            }
            return undone;
        }
        self.admin.close().await;
        undone.left = Left::Row;
        let tenant_row = match org {
            Some(org) => match super::decommission::remove_org_row(&registry, org).await {
                Ok(()) => Ok(()),
                Err(e) => {
                    forget_dropped(&registry, org).await;
                    Err(e)
                }
            },
            None => Ok(()),
        };
        // The database is gone either way. A record left behind still says
        // `created`, and a retry reclaims it with a no-op drop.
        let record = self.record.delete(&registry).await.map(drop);
        let rows = tenant_row.and(record.map_err(TenancyError::from));
        match rows {
            Ok(()) => {
                undone.left = Left::Nothing;
                let text = RunText::about_database(
                    "dropped and the tenant removed",
                    &undone.database,
                    undone.login.as_ref(),
                );
                rep.step(ProvisionStep::Rollback, Progress::Done(text))
                    .await;
            }
            Err(e) => {
                tracing::error!(target: "rustango::tenancy::provision", error = %e, "could not remove the rows of a rolled-back tenant");
                let text = RunText::about_database(
                    "dropped, but the registry rows could not be removed",
                    &undone.database,
                    undone.login.as_ref(),
                );
                rep.failed_with(ProvisionStep::Rollback, text).await;
            }
        }
        undone
    }
}

/// Migrate the tenant that was just created, and only that one.
///
/// Uses [`tenant_migrate::migrate_one_tenant`], not the batch. The new
/// tenant is still inactive, so the batch would skip it; and the batch
/// would also migrate every other tenant, dragging an unrelated broken
/// chain into this run.
///
/// Never returns `Err`: the `Org` row already exists, and an error
/// return would hide that. A failure comes back as
/// [`MigrationsOutcome::Failed`].
async fn migrate_new_tenant<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    org: &Org,
    rep: &Reporter<'_>,
) -> MigrationsOutcome {
    // Forward every migration event to the reporter, so a caller
    // watching a provisioning run sees the same per-migration detail
    // `manage migrate` prints. The reporter decides what to do
    // with them — the observer gets them now, the store when the lock
    // is released.
    let forward = move |event: tenant_migrate::TenantMigrationEvent| rep.migration(event);
    let forward: Option<&dyn tenant_migrate::TenantMigrationObserver> = Some(&forward);

    // No backend branch: `migrate_one_tenant` owns the
    // schema-mode-is-PG-only dispatch,
    // and walks the app folders.
    match tenant_migrate::migrate_one_tenant(pools, org, dir, registry_url, forward).await {
        Ok(applied) => MigrationsOutcome::Applied(applied),
        Err(e) => MigrationsOutcome::Failed(e.to_string()),
    }
}

/// What a create would use, from [`TenantProvisioner::dry_run`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DryRun {
    /// An existing database's resolved URL, to probe. It may hold a
    /// password: never show it.
    pub url: Option<String>,
    /// The slug, made from the name when the request had none.
    pub slug: String,
    /// The saved server a new database goes on.
    pub server: Option<String>,
    /// The new database's name, for a saved server. A random rule draws a
    /// fresh one at create time.
    pub database_name: Option<String>,
    /// The host the tenant answers on.
    pub host: Option<String>,
}

/// Provisioning for surfaces that have erased the backend type.
///
/// The operator console holds its pools as
/// `Arc<dyn TenantPoolInvalidator>` — deliberately, so `<DB>` does not
/// cascade through every handler — while [`provision_tenant`] is
/// generic over `DB`. This is the bridge, following the same
/// boxed-future shape [`super::TenantPoolInvalidator`] already uses.
///
/// It also closes over the registry URL and migrations directory, which
/// a request handler has no business carrying around.
///
/// Note what is **not** here: an observer. A caller watching a run
/// reads it back from [`super::provision_store`] instead, which is what
/// makes a console work when the pod serving the stream is not the pod
/// doing the work.
///
/// Sealed: only `Provisioner` implements it, so it can grow without a break.
pub trait TenantProvisioner: Send + Sync + super::__sealed::Sealed {
    /// Stand up a tenant, recording the run.
    fn provision<'a>(
        &'a self,
        request: &'a ProvisionRequest,
        requested_by: Option<&'a str>,
        idempotency_key: Option<&'a str>,
    ) -> BoxFuture<'a, (super::provision_store::ProvisioningRun, ProvisionOutcome)>;

    /// Stand up a tenant into a run the caller already opened.
    ///
    /// The inbound webhook opens its run synchronously — so the
    /// response can carry an id, and so the `idempotency_key` unique
    /// constraint fires where an HTTP status can report it — and then
    /// hands the slow part to a task. Without this the task would open
    /// a *second* run for the same tenant.
    fn provision_in_run<'a>(
        &'a self,
        run_id: i64,
        request: &'a ProvisionRequest,
    ) -> BoxFuture<'a, ProvisionOutcome>;

    /// Finish a tenant a failed create left inactive, in a new run. The
    /// default refuses, so older implementors still build.
    fn resume<'a>(
        &'a self,
        request: &'a ProvisionRequest,
        requested_by: Option<&'a str>,
    ) -> BoxFuture<'a, (super::provision_store::ProvisioningRun, ProvisionOutcome)> {
        let _ = (request, requested_by);
        Box::pin(async {
            Err(TenancyError::Validation(
                "this provisioner cannot resume a tenant".into(),
            ))
        })
    }

    /// Migrate one tenant, or every active one when `slug` is `None`,
    /// recording into an already-open run.
    ///
    /// It lives here, not on its own trait, for the same reason as the
    /// rest: the console holds `Arc<dyn TenantProvisioner>` and has no
    /// `DB` to name.
    fn migrate_in_run<'a>(&'a self, run_id: i64, slug: Option<&'a str>) -> BoxFuture<'a, ()>;

    /// Purge a tenant into an open run of kind `purge`. The default
    /// refuses and closes the run, so older implementors still build.
    fn purge_in_run<'a>(
        &'a self,
        run_id: i64,
        slug: &'a str,
        purge_database: bool,
    ) -> BoxFuture<'a, super::decommission::Report> {
        let _ = (slug, purge_database);
        Box::pin(async move { Err(unsupported_run(&self.registry(), run_id).await) })
    }

    /// Where the tenants' logo and favicon files are; the admin's Purge
    /// deletes them there.
    fn brand_storage(&self) -> crate::storage::BoxedStorage {
        super::branding::default_brand_storage()
    }

    /// The registry's own connection URL, for deriving a tenant URL on
    /// the same server. **Never render it**: it carries credentials.
    /// Derive first, then redact for display.
    fn registry_url(&self) -> String;

    /// The registry pool, so a caller can read runs and events back.
    fn registry(&self) -> crate::sql::Pool;

    /// How a first admin is handed over; `None` refuses first admins.
    fn first_admin_handover(&self) -> Option<&super::first_admin::FirstAdminHandover> {
        None
    }

    /// `request` with a name-only request's slug and default server filled
    /// in, as a run would: see [`complete_request`].
    fn complete<'a>(&'a self, request: &'a ProvisionRequest) -> BoxFuture<'a, ProvisionRequest> {
        Box::pin(async move { complete_request(&self.registry(), request).await })
    }

    /// Every check a create runs before it makes anything, making nothing,
    /// and the names the create would use. The default refuses.
    fn dry_run<'a>(&'a self, request: &'a ProvisionRequest) -> BoxFuture<'a, DryRun> {
        let _ = request;
        Box::pin(async {
            Err(TenancyError::Validation(
                "this provisioner cannot check a request".into(),
            ))
        })
    }

    /// Run the app's setup hooks again on tenant `slug`, into an open run of
    /// kind [`RunKind::Setup`](super::provision_store::RunKind::Setup). The
    /// default refuses and closes the run.
    fn setup_in_run<'a>(&'a self, run_id: i64, slug: &'a str) -> BoxFuture<'a, ()> {
        let _ = slug;
        Box::pin(async move { Err(unsupported_run(&self.registry(), run_id).await) })
    }

    /// Whether the app has setup hooks, so "Rerun setup" has work to do.
    fn has_setup(&self) -> bool {
        false
    }

    /// The lines of tenant `slug`'s status panel; `None` when the app
    /// fills none.
    fn tenant_status<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, Option<Vec<super::provision_hooks::StatusLine>>> {
        let _ = slug;
        Box::pin(async { Ok(None) })
    }

    /// The rule new databases on a saved server are named by, as text for
    /// a form; `None` when they take the slug.
    fn database_name_rule(&self) -> Option<String> {
        None
    }
}

/// The provisioner the admin's tenant pages use.
static ADMIN_PROVISIONER: std::sync::RwLock<Option<std::sync::Arc<dyn TenantProvisioner>>> =
    std::sync::RwLock::new(None);

/// Let the admin's tenant pages (New tenant, Rerun setup, Purge) use
/// `provisioner`. The server does this when tenant provisioning is on; an
/// app that mounts its own registry admin calls it once at boot. A later
/// call replaces the earlier one.
pub fn set_admin_provisioner(provisioner: std::sync::Arc<dyn TenantProvisioner>) {
    *ADMIN_PROVISIONER
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(provisioner);
}

/// The provisioner [`set_admin_provisioner`] installed.
pub(crate) fn admin_provisioner() -> Option<std::sync::Arc<dyn TenantProvisioner>> {
    ADMIN_PROVISIONER
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Run the app's setup hooks again on tenant `slug`, recording into the
/// open run `run_id`. What a failed rerun made is undone; the tenant stays
/// as it was.
///
/// # Errors
/// No such tenant, no setup hooks, or a hook failed. The run is closed
/// either way.
pub async fn rerun_setup_in_run<DB: TenantDb>(
    pools: &TenantPools<DB>,
    run_id: i64,
    slug: &str,
) -> Result<(), TenancyError> {
    use super::provision_store::{self as store, RunState};
    let registry = pools.registry_pool();
    let rep = Reporter::new(None).persisting(&registry, run_id, slug);
    let result = async {
        let org = super::decommission::tenant(&registry, slug).await?;
        if !pools.provision_hooks().has_setup() {
            return Err(TenancyError::Validation(
                "this app has no setup hooks to run".to_owned(),
            ));
        }
        rep.step(ProvisionStep::AppSetup, Progress::Started).await;
        match run_setup(pools, &org, None, true, &rep).await {
            Ok(ctx) => {
                ctx.keep().await;
                rep.step(ProvisionStep::AppSetup, Progress::Ok).await;
                Ok(())
            }
            Err(e) => rep.fail(ProvisionStep::AppSetup, e).await,
        }
    }
    .await;
    let (state, error) = match &result {
        Ok(()) => (RunState::Succeeded, None),
        Err(e) => (RunState::Failed, rep.run_error(Some(e))),
    };
    if let Err(e) = store::finish_run_text(&registry, run_id, state, error.as_ref()).await {
        tracing::warn!(target: "rustango::tenancy::provision", error = %e, "could not close the setup run");
    }
    result
}

/// [`rerun_setup_in_run`] in a new run of kind
/// [`RunKind::Setup`](super::provision_store::RunKind::Setup).
///
/// # Errors
/// As [`rerun_setup_in_run`], or the run could not be opened.
pub async fn rerun_setup<DB: TenantDb>(
    pools: &TenantPools<DB>,
    slug: &str,
    requested_by: Option<&str>,
) -> Result<super::provision_store::ProvisioningRun, TenancyError> {
    use super::provision_store as store;
    let registry = pools.registry_pool();
    let org = super::decommission::tenant(&registry, slug).await?;
    let run =
        store::open_operation_run(&registry, store::RunKind::Setup, &org, requested_by).await?;
    let run_id = run.id.require()?;
    rerun_setup_in_run(pools, run_id, slug).await?;
    Ok(store::run_by_id(&registry, run_id).await?.unwrap_or(run))
}

/// The status lines the app's [`tenant_status`](super::TenantPools::tenant_status)
/// hook gives for `slug`; `None` without one. Waits five seconds at most.
///
/// # Errors
/// No such tenant, or the hook failed, panicked or took too long.
pub async fn tenant_status<DB: TenantDb>(
    pools: &TenantPools<DB>,
    slug: &str,
) -> Result<Option<Vec<super::provision_hooks::StatusLine>>, TenancyError> {
    if !pools.provision_hooks().has_status() {
        return Ok(None);
    }
    let registry = pools.registry_pool();
    let org = super::decommission::tenant(&registry, slug).await?;
    let pool = pools.operator_pool_dyn(&org).await.ok().map(|(p, _)| p);
    let request = super::provision_hooks::StatusRequest::new(org.clone(), pool);
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        pools.provision_hooks().status(request),
    )
    .await
    .unwrap_or_else(|_| Some(Err("it took longer than five seconds".to_owned())));
    match read {
        None => Ok(None),
        Some(Ok(lines)) => Ok(Some(lines)),
        Some(Err(reason)) => Err(TenancyError::ProvisionHook {
            slug: org.slug,
            hook: "tenant_status",
            reason,
        }),
    }
}

/// Close `run_id` as failed: this provisioner cannot do that work.
async fn unsupported_run(registry: &crate::sql::Pool, run_id: i64) -> TenancyError {
    const WHY: &str = "this provisioner cannot run that operation";
    let text = RunText::fixed(WHY);
    let state = super::provision_store::RunState::Failed;
    if let Err(e) =
        super::provision_store::finish_run_text(registry, run_id, state, Some(&text)).await
    {
        tracing::warn!(target: "rustango::tenancy::provision", error = %e, "could not close provisioning run");
    }
    TenancyError::Validation(WHY.to_owned())
}

/// The boxed-future shape an object-safe async method has to return.
///
/// Spelled once: written out inline it is four lines of angle brackets
/// per method, which buries what each one actually does.
pub type BoxFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, TenancyError>> + Send + 'a>>;

/// A [`TenantProvisioner`] over concrete pools.
pub struct Provisioner<DB: TenantDb> {
    pools: std::sync::Arc<TenantPools<DB>>,
    registry_url: String,
    migrations_dir: std::path::PathBuf,
    first_admin: Option<super::first_admin::FirstAdminHandover>,
    brand_storage: Option<crate::storage::BoxedStorage>,
}

impl<DB: TenantDb> Provisioner<DB> {
    pub fn new(
        pools: std::sync::Arc<TenantPools<DB>>,
        registry_url: impl Into<String>,
        migrations_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self {
            pools,
            registry_url: registry_url.into(),
            migrations_dir: migrations_dir.into(),
            first_admin: None,
            brand_storage: None,
        }
    }

    /// Where the tenants' logo and favicon files are, so the admin's Purge
    /// deletes them. The server passes its own; the default is
    /// [`default_brand_storage`](super::branding::default_brand_storage).
    #[must_use]
    pub fn with_brand_storage(mut self, storage: crate::storage::BoxedStorage) -> Self {
        self.brand_storage = Some(storage);
        self
    }
}

impl<DB: TenantDb> Provisioner<DB> {
    /// Let callers ask for a first admin, handed over by `handover`.
    #[must_use]
    pub fn with_first_admin_handover(
        mut self,
        handover: super::first_admin::FirstAdminHandover,
    ) -> Self {
        self.first_admin = Some(handover);
        self
    }

    /// Type-erase for the console and anything else that does not want
    /// `<DB>` in its state.
    #[must_use]
    pub fn erased(self) -> std::sync::Arc<dyn TenantProvisioner> {
        std::sync::Arc::new(self)
    }
}

impl<DB: TenantDb> super::__sealed::Sealed for Provisioner<DB> {}

/// Run `work` to its end even when the caller goes away: on the main runtime,
/// with the caller's migration timeouts. `what` names it when it panics.
async fn detached<T: Send + 'static>(
    what: &str,
    work: impl std::future::Future<Output = Result<T, TenancyError>> + Send + 'static,
) -> Result<T, TenancyError> {
    crate::serve_core::spawn_on_main(crate::migrate::carry_timeouts(work))
        .await
        .map_err(|e| TenancyError::Validation(format!("the {what} task stopped: {e}")))?
}

impl<DB: TenantDb> TenantProvisioner for Provisioner<DB> {
    fn provision<'a>(
        &'a self,
        request: &'a ProvisionRequest,
        requested_by: Option<&'a str>,
        idempotency_key: Option<&'a str>,
    ) -> BoxFuture<'a, (super::provision_store::ProvisioningRun, ProvisionOutcome)> {
        // Detached: a dropped request must not stop a run between its DDL
        // and the rows that record it. The caller still waits for it.
        let pools = self.pools.clone();
        let (url, dir) = (self.registry_url.clone(), self.migrations_dir.clone());
        let request = request.clone();
        let requested_by = requested_by.map(ToOwned::to_owned);
        let idempotency_key = idempotency_key.map(ToOwned::to_owned);
        Box::pin(async move {
            detached("provisioning", async move {
                let request = complete_request(&pools.registry_pool(), &request).await?;
                provision_tenant_recorded(
                    pools.as_ref(),
                    &url,
                    &dir,
                    &request,
                    None,
                    requested_by.as_deref(),
                    idempotency_key.as_deref(),
                )
                .await
            })
            .await
        })
    }

    fn resume<'a>(
        &'a self,
        request: &'a ProvisionRequest,
        requested_by: Option<&'a str>,
    ) -> BoxFuture<'a, (super::provision_store::ProvisioningRun, ProvisionOutcome)> {
        // Detached, as `provision` is.
        let pools = self.pools.clone();
        let (url, dir) = (self.registry_url.clone(), self.migrations_dir.clone());
        let request = request.clone();
        let requested_by = requested_by.map(ToOwned::to_owned);
        Box::pin(async move {
            detached("provisioning", async move {
                provision_tenant_recorded_or_resume(
                    pools.as_ref(),
                    &url,
                    &dir,
                    &request,
                    None,
                    requested_by.as_deref(),
                    true,
                )
                .await
            })
            .await
        })
    }

    fn provision_in_run<'a>(
        &'a self,
        run_id: i64,
        request: &'a ProvisionRequest,
    ) -> BoxFuture<'a, ProvisionOutcome> {
        Box::pin(async move {
            provision_tenant_in_run(
                self.pools.as_ref(),
                &self.registry_url,
                &self.migrations_dir,
                request,
                None,
                run_id,
            )
            .await
        })
    }

    fn migrate_in_run<'a>(&'a self, run_id: i64, slug: Option<&'a str>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            super::migrate_run::migrate_in_run(
                self.pools.as_ref(),
                &self.migrations_dir,
                &self.registry_url,
                run_id,
                slug,
            )
            .await
        })
    }

    fn purge_in_run<'a>(
        &'a self,
        run_id: i64,
        slug: &'a str,
        purge_database: bool,
    ) -> BoxFuture<'a, super::decommission::Report> {
        // Detached, as `provision` is: a purge stopped halfway leaves the
        // tenant off and its run open.
        let pools = self.pools.clone();
        let slug = slug.to_owned();
        Box::pin(async move {
            detached("purge", async move {
                super::decommission::purge_in_run(
                    pools.as_ref(),
                    &slug,
                    purge_database,
                    None,
                    run_id,
                )
                .await
            })
            .await
        })
    }

    fn brand_storage(&self) -> crate::storage::BoxedStorage {
        self.brand_storage
            .clone()
            .unwrap_or_else(super::branding::default_brand_storage)
    }

    fn registry_url(&self) -> String {
        self.registry_url.clone()
    }

    fn registry(&self) -> crate::sql::Pool {
        self.pools.registry_pool()
    }

    fn first_admin_handover(&self) -> Option<&super::first_admin::FirstAdminHandover> {
        self.first_admin.as_ref()
    }

    fn complete<'a>(&'a self, request: &'a ProvisionRequest) -> BoxFuture<'a, ProvisionRequest> {
        Box::pin(async move { complete_request(&self.pools.registry_pool(), request).await })
    }

    fn dry_run<'a>(&'a self, request: &'a ProvisionRequest) -> BoxFuture<'a, DryRun> {
        Box::pin(async move {
            let registry = self.pools.registry_pool();
            let completed = complete_request(&registry, request).await?;
            let (named, _) = named_on_server(self.pools.provision_hooks(), &completed);
            let url = dry_run(
                &self.pools.tenant_urls(),
                &|| self.pools.login_deriver().cloned(),
                &self.registry_url,
                &named,
            )
            .await?;
            Ok(DryRun {
                url,
                slug: named.slug.clone(),
                server: named.server().map(ToOwned::to_owned),
                database_name: named.database_name.clone(),
                host: effective_host(&named),
            })
        })
    }

    fn setup_in_run<'a>(&'a self, run_id: i64, slug: &'a str) -> BoxFuture<'a, ()> {
        // Detached, as `provision` is: undo must not stop halfway.
        let pools = self.pools.clone();
        let slug = slug.to_owned();
        Box::pin(async move {
            detached("setup", async move {
                rerun_setup_in_run(pools.as_ref(), run_id, &slug).await
            })
            .await
        })
    }

    fn has_setup(&self) -> bool {
        self.pools.provision_hooks().has_setup()
    }

    fn tenant_status<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, Option<Vec<super::provision_hooks::StatusLine>>> {
        Box::pin(async move { tenant_status(self.pools.as_ref(), slug).await })
    }

    fn database_name_rule(&self) -> Option<String> {
        self.pools.provision_hooks().template_text()
    }
}

#[cfg(test)]
mod validation_tests {
    use super::*;

    #[test]
    fn request_debug_masks_the_database_password() {
        let r = ProvisionRequest::database("acme", "postgres://u:db-pw-123@h/acme");
        let s = format!("{r:?}");
        assert!(s.contains("acme") && !s.contains("db-pw-123"), "{s}");
    }

    /// The exact input that created a live, unreachable tenant during
    /// QA: a space in the slug, accepted by the console, producing
    /// `host_pattern = "tennant 1.localhost"`.
    #[test]
    fn a_slug_with_a_space_is_refused() {
        let err = validate_slug("tennant 1").expect_err("a space is not a hostname character");
        assert!(err.contains("tennant 1"), "{err}");
        assert!(err.contains("hostname"), "should say why: {err}");
    }

    /// A Windows registry path, whichever OS parses it: the sibling lands
    /// beside it, not in `.`.
    #[test]
    fn a_sibling_of_a_windows_registry_path_lands_beside_it() {
        let url = |reg: &str| tenant_url_on_registry_server(reg, "acme").unwrap();
        assert_eq!(
            url("sqlite://C:\\Data\\REG.DB?mode=rwc"),
            "sqlite://C:\\Data\\acme.db?mode=rwc"
        );
        assert_eq!(
            url("sqlite://C:/data\\sub\\reg.db"),
            "sqlite://C:/data\\sub\\acme.db?mode=rwc"
        );
        assert_eq!(
            url("sqlite:///srv/reg.db"),
            "sqlite:///srv/acme.db?mode=rwc"
        );
        assert_eq!(url("sqlite://reg.db"), "sqlite://./acme.db?mode=rwc");
    }

    /// A request that leaves the tenant with no host, path prefix or port
    /// is refused: nothing would route to it.
    #[test]
    fn an_unroutable_request_is_refused() {
        let mut r = ProvisionRequest::database("acme", "postgres://u:p@h/acme");
        r.host_pattern = None;
        r.path_prefix = None;
        r.port = None;
        let routable = |r: &ProvisionRequest| {
            is_routable(r.host_pattern.as_deref(), r.path_prefix.as_deref(), r.port)
        };
        assert!(!routable(&r));
        assert!(unroutable("acme").contains("acme"));
        r.path_prefix = Some("acme".into());
        assert!(routable(&r));
        r.path_prefix = Some("  ".into());
        assert!(!routable(&r), "a blank prefix routes nothing");
    }

    /// A port alone routes only when the app opted in to port routing.
    #[test]
    fn a_port_alone_routes_only_with_port_routing() {
        assert!(!routable(None, None, Some(8443), false));
        assert!(routable(None, None, Some(8443), true));
        assert!(routable(Some("a.example.com"), None, Some(8443), false));
    }

    #[test]
    fn a_slug_is_restricted_to_what_is_legal_in_all_three_uses() {
        for bad in [
            "",          // empty
            "Acme",      // uppercase — not a hostname label
            "ac me",     // space
            "acme_corp", // underscore is legal in a DB name, not a hostname
            "acme.corp", // dot would make it two labels
            "acme;DROP", // punctuation
            "../etc",    // traversal
            "-acme",     // leading hyphen
            "acme-",     // trailing hyphen
        ] {
            assert!(
                validate_slug(bad).is_err(),
                "slug `{bad}` should have been refused"
            );
        }
        for good in ["acme", "acme-2", "a", "tenant-42"] {
            assert!(
                validate_slug(good).is_ok(),
                "slug `{good}` should be allowed"
            );
        }
    }

    /// The two schema names that were actually posted through the
    /// console during QA. Both were accepted, and both became real
    /// Postgres schemas behind live, active tenants.
    ///
    /// `quote_ident` did hold — no `pwned_a` table was created and
    /// `rustango_operators` was still there — so this is not a fix for
    /// an injection that worked. It is a fix for the schema name being
    /// unchecked, which is how an operator ends up with a tenant whose
    /// identifier they cannot type again.
    #[test]
    fn the_schema_names_that_got_through_qa_are_refused() {
        for injected in [
            r#"x"; CREATE TABLE public.pwned_a(i int); --"#,
            r#"y"; DROP TABLE public.rustango_operators; --"#,
        ] {
            let err =
                validate_schema_name(injected).expect_err("an SQL fragment is not a schema name");
            assert!(err.contains("only lowercase"), "{err}");
        }
    }

    #[test]
    fn a_schema_name_is_a_postgres_identifier() {
        for bad in [
            "",                   // empty
            "Acme",               // uppercase would be a *different* schema
            "ac me",              // space
            "acme;DROP",          // punctuation
            "acme.other",         // a dot is schema-qualification
            "-acme",              // leading hyphen
            "pg_toast",           // reserved
            "pg_anything",        // the whole `pg_` namespace is reserved
            "information_schema", // reserved
            "public",             // the registry's schema
            "extensions",         // the migration engine's
        ] {
            assert!(
                validate_schema_name(bad).is_err(),
                "schema name `{bad}` should have been refused"
            );
        }
        // Underscores are the difference from the slug rule: legal in
        // an identifier, illegal in a hostname label.
        for good in ["acme", "acme_corp", "tenant-42", "a", "2acme"] {
            assert!(
                validate_schema_name(good).is_ok(),
                "schema name `{good}` should be allowed"
            );
        }
        assert!(validate_schema_name(&"a".repeat(63)).is_ok());
        assert!(
            validate_schema_name(&"a".repeat(64)).is_err(),
            "Postgres would silently truncate it"
        );
    }

    /// The resolver lowercases the `Host` header and strips `:port`
    /// before comparing. Anything that cannot come out of that
    /// normalization can never match.
    #[test]
    fn a_host_pattern_that_could_never_match_is_refused() {
        let err = validate_host_pattern("acme.example.com:8080")
            .expect_err("the port is stripped before matching");
        assert!(
            err.contains("port field"),
            "should say where it goes: {err}"
        );

        let err = validate_host_pattern("*.example.com").expect_err("patterns are matched exactly");
        assert!(err.contains("wildcard"), "{err}");

        for bad in [
            "not a hostname",  // spaces
            "acme..com",       // empty label
            "acme.com.",       // trailing dot leaves an empty label
            "-acme.com",       // leading hyphen in a label
            "acme-.com",       // trailing hyphen in a label
            r#"acme";DROP--"#, // punctuation
        ] {
            assert!(
                validate_host_pattern(bad).is_err(),
                "host pattern `{bad}` should have been refused"
            );
        }
    }

    /// Uppercase is the one case that is normalized instead: the
    /// resolver lowercases the header anyway, so the operator's intent
    /// is not in doubt and refusing would be pedantry.
    #[test]
    fn an_uppercase_host_pattern_is_lowercased_not_refused() {
        assert_eq!(
            validate_host_pattern("Acme.Example.COM").as_deref(),
            Ok("acme.example.com")
        );
    }

    /// `PathPrefixResolver` looks up `"/<first segment>"`. Nothing else
    /// is ever the lookup key.
    #[test]
    fn a_path_prefix_must_be_one_leading_slash_segment() {
        for bad in [
            "acme",             // no leading slash
            "/",                // the apex resolves to no tenant
            "/acme/",           // trailing slash is a second, empty segment
            "/acme/dashboard",  // only the first segment is matched
            "../../etc/passwd", // the traversal string tried in QA
            "/..",              // a relative segment
            "/ac me",           // a space would arrive percent-encoded
        ] {
            assert!(
                validate_path_prefix(bad).is_err(),
                "path prefix `{bad}` should have been refused"
            );
        }
        for good in ["/acme", "/tenant-42", "/a_b", "/v1.0"] {
            assert!(
                validate_path_prefix(good).is_ok(),
                "path prefix `{good}` should be allowed"
            );
        }
    }

    /// `i32` is the column's type, not a port's range. Both of these
    /// parsed and were stored during QA.
    #[test]
    fn a_port_outside_the_tcp_range_is_refused() {
        assert!(validate_port(-1).is_err());
        assert!(validate_port(0).is_err());
        assert!(validate_port(999_999).is_err());
        assert!(validate_port(1).is_ok());
        assert!(validate_port(8080).is_ok());
        assert!(validate_port(65_535).is_ok());
    }

    /// The rules have to be reachable from the one place every caller
    /// goes through, or they are only the console's rules again.
    #[test]
    fn validate_fields_checks_the_slug_derived_schema_name_too() {
        // A slug legal as a hostname label is legal as a schema name,
        // so the default never trips its own rule.
        let mut req =
            crate::testkit::routed(ProvisionRequest::new("acme-2", TenantStorage::Schema(None)));
        assert!(validate_fields(&req).is_ok());

        // An explicit one is checked by the same rule.
        req.storage = TenantStorage::Schema(Some(r#"x"; DROP TABLE t; --"#.into()));
        assert!(validate_fields(&req).is_err());
    }

    /// Aliases `Pool::connect` refuses name no backend, so a URL using
    /// one is refused at validation, not at the connection check.
    #[test]
    fn alias_schemes_name_no_backend() {
        for alias in ["pg://u@h/db", "sqlite3:///tmp/a.db", "mariadb://u@h/db"] {
            assert_eq!(Endpoint::scheme_kind(alias), None, "{alias}");
        }
        assert_eq!(
            Endpoint::scheme_kind("PostgreSQL://u@h/db"),
            Some(BackendKind::Postgres)
        );
        assert_eq!(
            Endpoint::scheme_kind("sqlite::memory:"),
            Some(BackendKind::Sqlite)
        );
    }

    #[test]
    fn validate_fields_hands_back_a_normalized_host_pattern() {
        let mut req = ProvisionRequest::database("acme", "postgres://h/tenant");
        req.host_pattern = Some("ACME.Example.com".into());
        let out = validate_fields(&req).expect("a legal hostname");
        assert_eq!(out.host_pattern.as_deref(), Some("acme.example.com"));
    }

    /// The default host pattern uses `[tenancy] apex_domain` too.
    #[test]
    fn the_default_host_pattern_reads_the_apex_setting() {
        // Under the lock: another test sets RUSTANGO_APEX_DOMAIN while holding it.
        let _g = crate::tenancy::server::APEX_TEST_LOCK.blocking_lock();
        let mut env = crate::error::test_env::lock();
        env.remove("RUSTANGO_APEX_DOMAIN"); // env wins over the setting
        crate::tenancy::server::reset_apex_domain_setting();
        crate::tenancy::server::set_apex_domain_setting("apex.test");
        let req = ProvisionRequest::database("acme", "postgres://h/tenant");
        let out = validate_fields(&req);
        crate::tenancy::server::reset_apex_domain_setting();
        assert_eq!(
            out.expect("legal").host_pattern.as_deref(),
            Some("acme.apex.test")
        );
    }

    /// A path-prefix tenant lives on the apex, so it gets no default host.
    #[test]
    fn a_path_prefix_tenant_gets_no_default_host() {
        let mut req = ProvisionRequest::database("acme", "postgres://h/tenant");
        assert_eq!(
            default_host_pattern(&req, Some("apex.test".into())).as_deref(),
            Some("acme.apex.test")
        );
        req.path_prefix = Some("/acme".into());
        assert_eq!(default_host_pattern(&req, Some("apex.test".into())), None);
    }

    /// A prefix the console serves on the apex is refused, naming the clash.
    #[test]
    fn a_prefix_shadowed_by_a_console_route_is_refused() {
        for clash in ["/orgs", "/login", "/__static__", "/db-servers"] {
            let mut req = ProvisionRequest::database("acme", "postgres://h/tenant");
            req.path_prefix = Some(clash.into());
            let err = validate_fields(&req).expect_err(clash);
            assert!(err.contains(clash) && err.contains("console"), "{err}");
        }
        let mut req = ProvisionRequest::database("acme", "postgres://h/tenant");
        req.path_prefix = Some("/t1".into());
        validate_fields(&req).expect("an ordinary prefix");
    }

    #[test]
    fn an_over_long_slug_is_refused_at_the_hostname_limit() {
        assert!(validate_slug(&"a".repeat(63)).is_ok());
        let err = validate_slug(&"a".repeat(64)).expect_err("too long for a hostname label");
        assert!(err.contains("63"), "{err}");
    }

    /// The critical QA finding: a tenant pointed at the registry's own
    /// database ran the tenant migration chain over the registry.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_tenant_url_naming_the_registry_database_is_refused() {
        let registry = "postgres://rustango:rustango@localhost:5432/orgdemo_dev";
        let err = refuse_registry_url(registry, registry).expect_err("same database");
        assert!(err.contains("registry's own database"), "{err}");
        // And it must not echo the password while saying so.
        assert!(!err.contains("rustango:rustango"), "password leaked: {err}");
    }

    /// Different credentials, same database, is still the same
    /// database — which is the case a naive string compare misses.
    #[cfg(feature = "postgres")]
    #[test]
    fn different_credentials_for_the_same_database_are_still_refused() {
        assert!(refuse_registry_url(
            "postgres://someone_else:other@localhost:5432/orgdemo_dev",
            "postgres://rustango:rustango@localhost:5432/orgdemo_dev",
        )
        .is_err());
    }

    /// And a query string does not make it a different database —
    /// sqlite's `?mode=rwc` in particular.
    #[cfg(feature = "sqlite")]
    #[test]
    fn a_query_string_does_not_disguise_the_same_database() {
        assert!(refuse_registry_url(
            "sqlite:///var/app/reg.db?mode=rwc",
            "sqlite:///var/app/reg.db",
        )
        .is_err());
    }

    #[test]
    fn a_genuinely_separate_database_is_allowed() {
        let registry = "postgres://rustango:rustango@localhost:5432/orgdemo_dev";
        for ok in [
            "postgres://rustango:rustango@localhost:5432/acme_tenant", // other db
            "postgres://rustango:rustango@otherhost:5432/orgdemo_dev", // other host
            "postgres://rustango:rustango@localhost:5433/orgdemo_dev", // other port
        ] {
            assert!(
                refuse_registry_url(ok, registry).is_ok(),
                "`{ok}` is a different database and should be allowed"
            );
        }
    }

    /// The derivation is exercised on every dialect,
    /// because "same server, another database" is a different shape in
    /// each: a path segment on a server, a sibling file on sqlite.
    #[test]
    fn a_server_url_keeps_everything_but_the_database() {
        assert_eq!(
            tenant_url_on_registry_server(
                "postgres://app:pw@db.internal:5432/orgdemo_dev",
                "tenant_acme"
            )
            .as_deref(),
            Some("postgres://app:pw@db.internal:5432/tenant_acme")
        );
        assert_eq!(
            tenant_url_on_registry_server("mysql://app:pw@db.internal:3306/orgdemo_dev", "t_acme")
                .as_deref(),
            Some("mysql://app:pw@db.internal:3306/t_acme")
        );
    }

    /// The query is split off before the path, so a `/` inside it
    /// is not the database segment and TLS options carry over.
    #[test]
    fn a_server_url_keeps_its_query_string() {
        for (registry, want) in [
            (
                "postgres://app@db:5432/reg?sslmode=verify-full&sslrootcert=/etc/ssl/ca.pem",
                "postgres://app@db:5432/tenant_acme?sslmode=verify-full&sslrootcert=/etc/ssl/ca.pem",
            ),
            (
                "postgres://app@db:5432/reg?sslmode=require",
                "postgres://app@db:5432/tenant_acme?sslmode=require",
            ),
            (
                "mysql://app@db:3306/reg?ssl-mode=REQUIRED",
                "mysql://app@db:3306/tenant_acme?ssl-mode=REQUIRED",
            ),
        ] {
            assert_eq!(
                tenant_url_on_registry_server(registry, "tenant_acme").as_deref(),
                Some(want),
                "registry `{registry}`"
            );
        }
        assert!(tenant_url_on_registry_server("postgres://db?sslrootcert=/ca.pem", "t").is_none());
    }

    /// sqlx reads `dbname`/`password`/`host` from the query and lets it
    /// win, so a kept non-TLS key would aim tenant migrations elsewhere.
    #[test]
    fn a_server_url_drops_every_non_tls_query_key() {
        for (registry, want) in [
            (
                "postgres://app@db:5432/reg?dbname=reg",
                "postgres://app@db:5432/tenant_acme",
            ),
            (
                "postgres://app@db:5432/reg?password=s3cret&sslmode=require",
                "postgres://app@db:5432/tenant_acme?sslmode=require",
            ),
            (
                "mysql://app@db:3306/reg?ssl-ca=/ca.pem&charset=utf8mb4",
                "mysql://app@db:3306/tenant_acme?ssl-ca=/ca.pem",
            ),
        ] {
            let derived = tenant_url_on_registry_server(registry, "tenant_acme");
            assert_eq!(derived.as_deref(), Some(want), "registry `{registry}`");
            assert!(refuse_registry_url(&derived.unwrap(), registry).is_ok());
        }
    }

    /// A tenant URL whose `dbname=` names the registry is the registry.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_dbname_query_naming_the_registry_is_refused() {
        let registry = "postgres://app:pw@db:5432/reg";
        for tenant in [
            "postgres://other@db:5432/tenant_acme?dbname=reg",
            "postgres://db:5432?dbname=reg",
            "postgresql://db:5432/x?dbname=t&dbname=reg",
        ] {
            assert!(
                refuse_registry_url(tenant, registry).is_err(),
                "`{tenant}` names the registry"
            );
        }
        assert!(refuse_registry_url("postgres://db:5432/reg?dbname=t", registry).is_ok());
    }

    /// sqlite has no server, so the sibling is a file in the registry
    /// file's own directory — including the `./` form the scaffolder
    /// writes into every generated `.env.example`.
    #[test]
    fn a_sqlite_url_derives_a_sibling_file() {
        for (registry, want) in [
            (
                "sqlite://./demo_dev.db?mode=rwc",
                "sqlite://./tenant_acme.db?mode=rwc",
            ),
            (
                "sqlite:///var/app/reg.db",
                "sqlite:///var/app/tenant_acme.db?mode=rwc",
            ),
            // A bare filename is relative to the working directory.
            // This derived nothing at all before, so a registry
            // configured that way fell back to "type a URL yourself".
            ("sqlite://reg.db", "sqlite://./tenant_acme.db?mode=rwc"),
            // What `DB_DRIVER=sqlite` and `DB_NAME` make.
            (
                "sqlite:./demo_dev.db?mode=rwc",
                "sqlite://./tenant_acme.db?mode=rwc",
            ),
            (
                "sqlite:/var/app/reg.db",
                "sqlite:///var/app/tenant_acme.db?mode=rwc",
            ),
            ("sqlite:reg.db", "sqlite://./tenant_acme.db?mode=rwc"),
        ] {
            assert_eq!(
                tenant_url_on_registry_server(registry, "tenant_acme").as_deref(),
                Some(want),
                "registry `{registry}`"
            );
        }
    }

    /// An operator naming the database `acme.db` means the file
    /// `acme.db`, not `acme.db.db`.
    #[test]
    fn a_sqlite_database_name_is_not_given_two_extensions() {
        for named in ["acme.db", "acme.DB"] {
            assert_eq!(
                tenant_url_on_registry_server("sqlite://./reg.db", named).as_deref(),
                Some(format!("sqlite://./{named}?mode=rwc")).as_deref(),
                "database name `{named}`"
            );
        }
        // A dot that is not the extension still gets one.
        assert_eq!(
            tenant_url_on_registry_server("sqlite://./reg.db", "acme.v2").as_deref(),
            Some("sqlite://./acme.v2.db?mode=rwc")
        );
    }

    /// Shapes with nowhere to put a tenant. The caller renders the
    /// "supply a full URL instead" escape hatch for these rather than
    /// guessing.
    #[test]
    fn a_url_with_no_database_to_replace_derives_nothing() {
        for undrivable in [
            "sqlite://:memory:", // no directory to be a sibling of
            "sqlite::memory:",
            "sqlite:reg?mode=memory",
            // The server is in the query: a socket, or another host.
            "mysql://app@localhost:3306/reg?socket=%2Frun%2Fmysqld.sock",
            "postgres://app@localhost/reg?host=/run/postgresql",
            "sqlite://",            // no path at all
            "postgres://localhost", // no database segment
            "not a url",            // no scheme
            "postgres:///orgdemo",  // no authority
        ] {
            assert!(
                tenant_url_on_registry_server(undrivable, "tenant_acme").is_none(),
                "`{undrivable}` should not derive a URL"
            );
        }
    }

    /// The derivation and the registry-collision guard have to agree:
    /// a derived URL must never be the one it was derived from.
    #[test]
    fn a_derived_url_is_never_the_registry_itself() {
        for registry in [
            "postgres://app:pw@db.internal:5432/orgdemo_dev",
            "sqlite://./demo_dev.db?mode=rwc",
            "sqlite:./demo_dev.db?mode=rwc",
        ] {
            let derived =
                tenant_url_on_registry_server(registry, "tenant_acme").expect("derivable registry");
            assert!(
                refuse_registry_url(&derived, registry).is_ok(),
                "derived `{derived}` collided with registry `{registry}`"
            );
        }
    }
}

/// The registry refusal reads a tenant URL the way the pool did.
/// Every URL names its port or shares the pool's default, so `PG*` env can't skew it.
#[cfg(test)]
mod registry_endpoint_tests {
    use super::*;

    /// The registry's driver reads any URL as its own, so another
    /// backend's URL (or none) is refused by scheme.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_url_of_another_backend_is_refused() {
        let pool = crate::sql::Pool::Sqlite(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
        );
        for other in ["postgres://u:pw@h/db", "mysql://u:pw@h/db", "/tmp/bare.db"] {
            let err = refuse_other_backend(other, other, &pool).expect_err(other);
            assert!(err.contains("sqlite"), "{err}");
            assert!(!err.contains(":pw@"), "{err}");
        }
        for same in [
            "sqlite:///tmp/t.db?mode=rwc",
            "sqlite::memory:",
            "SQLite:t.db",
        ] {
            assert!(refuse_other_backend(same, same, &pool).is_ok(), "{same}");
        }
    }

    /// A reference resolving to a bare secret: `redact` cannot mask a
    /// value with no scheme, so no error may echo the resolved text.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_resolved_value_is_never_echoed() {
        let pool = crate::sql::Pool::Sqlite(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
        );
        for (resolved, reference) in [("hunter2", "env://X"), ("hunter2", "hunter2")] {
            let err = refuse_other_backend(resolved, reference, &pool).expect_err(resolved);
            assert!(!err.contains("hunter2"), "{err}");
        }
        let err = refuse_registry_pool_as("sqlite:/x?mode=hunter2", "env://X", &pool)
            .expect_err("unreadable");
        assert!(!err.contains("hunter2") && err.contains("env://X"), "{err}");
    }

    /// An `env://` reference is checked as the URL it names.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn vet_checks_the_resolved_url() {
        struct To(&'static str);
        #[async_trait::async_trait]
        impl SecretsResolver for To {
            async fn resolve(&self, _: &str) -> Result<String, super::super::SecretsError> {
                Ok(self.0.into())
            }
        }
        let pool = crate::sql::Pool::Sqlite(
            crate::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy"),
        );
        let to = |url| TenantSecrets::new(To(url));
        let err = vet_database_url("env://T", &to("postgres://u:pw@h/db"), &pool, None)
            .await
            .err()
            .expect("another backend");
        assert!(err.to_string().contains("registry runs on sqlite"), "{err}");
        let ok = vet_database_url("env://T", &to("sqlite:///tmp/t.db"), &pool, None)
            .await
            .expect("same backend");
        assert_eq!(ok.stored, "env://T");
        assert_eq!(ok.resolved, "sqlite:///tmp/t.db");
    }

    #[cfg(feature = "postgres")]
    fn pg(url: &str) -> crate::sql::Pool {
        crate::sql::Pool::Postgres(crate::sql::PgPool::connect_lazy(url).expect("lazy"))
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn an_empty_host_is_the_same_default_host() {
        let pool = pg("postgres:///reg?user=app");
        assert!(refuse_registry_pool("postgres:///reg", &pool).is_err());
        assert!(refuse_registry_pool("postgres:///reg?user=other&password=pw", &pool).is_err());
        assert!(refuse_registry_pool("postgres:///tenant", &pool).is_ok());
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn query_host_port_and_socket_overrides_are_read() {
        let pool = pg("postgres://app@db.internal:5432/reg");
        for same in [
            "postgres://elsewhere:5432/x?host=db.internal&dbname=reg",
            "postgres://db.internal:6000/reg?port=5432",
            "postgres://DB.internal:5432/reg",
        ] {
            assert!(refuse_registry_pool(same, &pool).is_err(), "{same}");
        }
        for other in [
            "postgres://db.internal:5433/reg",
            "postgres://db.internal:5432/tenant",
            "postgres://db.internal:5432/reg?host=elsewhere",
            "mysql://db.internal:3306/reg",
        ] {
            assert!(refuse_registry_pool(other, &pool).is_ok(), "{other}");
        }
        // A PG tenant pool ignores the scheme, so these connect to the registry.
        for same in ["mysql://db.internal:5432/reg", "x://db.internal:5432/reg"] {
            assert!(refuse_registry_pool(same, &pool).is_err(), "{same}");
        }
        let socket = pg("postgres://app@%2Fcloudsql%2Fp:5432/reg");
        assert!(refuse_registry_pool("postgres://x:5432/reg?host=/cloudsql/p", &socket).is_err());
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn mariadb_is_mysql() {
        let pool = crate::sql::Pool::Mysql(
            crate::sql::MySqlPool::connect_lazy("mysql://app:pw@db:3306/reg").expect("lazy"),
        );
        assert!(refuse_registry_pool("mariadb://x@db:3306/reg", &pool).is_err());
        assert!(refuse_registry_pool("mysql://x@db/reg", &pool).is_err());
        assert!(refuse_registry_pool("mysql://x@db:3306/tenant", &pool).is_ok());
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn an_unreadable_url_is_refused() {
        let pool = pg("postgres://app@db.internal:5432/reg");
        for bad in [
            "postgres://db.internal:notaport/reg",
            "postgres://db.internal:5432/reg?port=x",
        ] {
            let err = refuse_registry_pool(bad, &pool).expect_err(bad);
            assert!(err.contains("cannot read"), "{err}");
        }
        assert!(refuse_registry_url("postgres://h:x/reg", "postgres://h:5432/reg").is_err());
    }

    /// `vet_database_url` resolves first; an unresolved reference is not
    /// this check's to refuse.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_secret_reference_is_not_refused() {
        let pool = pg("postgres://app@db.internal:5432/reg");
        for reference in [
            "acme-db",
            "env://TENANT_DB",
            "aws-sm://arn:aws:secretsmanager:eu:1:secret:db",
        ] {
            assert!(
                refuse_registry_pool(reference, &pool).is_ok(),
                "{reference}"
            );
        }
    }

    /// A default or `PGHOST` socket dir sits in `host`; `?host=/dir` in `socket`.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_socket_dir_matches_in_either_spelling() {
        let opts = sqlx::postgres::PgConnectOptions::new_without_pgpass()
            .host("/tmp")
            .port(5432)
            .database("reg");
        let pool = crate::sql::Pool::Postgres(crate::sql::PgPool::connect_lazy_with(opts));
        assert!(refuse_registry_pool("postgres://x:5432/reg?host=/tmp", &pool).is_err());
        assert!(refuse_registry_pool("postgres://x:5432/reg?host=/tmp/", &pool).is_err());
        assert!(refuse_registry_pool("postgres://x:5432/t?host=/tmp", &pool).is_ok());
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_trailing_dot_or_brackets_name_the_same_host() {
        let pool = pg("postgres://app@db.internal:5432/reg");
        assert!(refuse_registry_pool("postgres://db.internal.:5432/reg", &pool).is_err());
        let v6 = pg("postgres://app@[::1]:5432/reg");
        assert!(refuse_registry_pool("postgres://x:5432/reg?host=::1", &v6).is_err());
    }

    /// Not canonicalized: a Windows canonical path starts `\\?\`, which a URL reads as a query.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_relative_sqlite_path_is_the_same_file() {
        let dir = tempfile::tempdir_in(".").expect("tempdir");
        let cwd = std::env::current_dir().unwrap();
        let abs = cwd.join(dir.path().file_name().unwrap()).join("reg.db");
        std::fs::write(&abs, b"").unwrap();
        let pool = crate::sql::Pool::Sqlite(
            crate::sql::SqlitePool::connect_lazy(&format!("sqlite://{}", abs.display()))
                .expect("lazy"),
        );
        let rel = std::path::Path::new(".").join(abs.strip_prefix(&cwd).unwrap());
        let rel = rel.display();
        for same in [format!("sqlite:{rel}"), format!("sqlite://{rel}?mode=rwc")] {
            assert!(refuse_registry_pool(&same, &pool).is_err(), "{same}");
            assert!(refuse_registry_url(&same, &format!("sqlite://{}", abs.display())).is_err());
        }
        let abs_s = abs.display();
        let mut uris = vec![
            format!("sqlite:file:{rel}"),
            format!("sqlite:file:{abs_s}?mode=rwc"),
        ];
        // A Windows path has no leading `/` to follow the authority.
        if cfg!(unix) {
            uris.push(format!("sqlite://file://{abs_s}"));
        }
        for uri in uris {
            assert!(refuse_registry_pool(&uri, &pool).is_err(), "{uri}");
        }
        let sibling = format!("sqlite:{}", dir.path().join("t.db").display());
        assert!(refuse_registry_pool(&sibling, &pool).is_ok());
        // The tenant pool is SQLite too, so a bare path or a foreign scheme opens the file.
        let parent = abs.parent().unwrap().display();
        for same in [
            format!("{abs_s}"),
            format!("{rel}"),
            format!("{parent}/nope/../reg.db"),
            format!("sqlite:{parent}/nope/./../reg.db"),
        ] {
            assert!(refuse_registry_pool(&same, &pool).is_err(), "{same}");
        }
    }

    /// SQLite pops `..` by text, then follows a symlink in any later component.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn a_symlink_after_a_missing_dir_is_followed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("reg.db"), b"").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        let pool = crate::sql::Pool::Sqlite(
            crate::sql::SqlitePool::connect_lazy(&format!(
                "sqlite://{}",
                real.join("reg.db").display()
            ))
            .expect("lazy"),
        );
        let d = dir.path().display();
        for same in [
            format!("sqlite:{d}/nope/../link/reg.db"),
            format!("sqlite:{d}/link/nope/../reg.db"),
        ] {
            assert!(refuse_registry_pool(&same, &pool).is_err(), "{same}");
        }
        let other = format!("sqlite:{d}/nope/../link/t.db");
        assert!(refuse_registry_pool(&other, &pool).is_ok());
    }

    /// A link through a missing dir, and a chain past the kernel's limit,
    /// resolve as SQLite resolves them, not by text.
    #[cfg(all(feature = "sqlite", unix))]
    #[tokio::test]
    async fn symlinks_resolve_where_canonicalize_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("reg.db"), b"").unwrap();
        std::os::unix::fs::symlink("nope/../real", dir.path().join("skip")).unwrap();
        let hops = 60;
        for i in 0..hops {
            let next = if i + 1 == hops {
                "real".to_owned()
            } else {
                format!("l{}", i + 1)
            };
            std::os::unix::fs::symlink(next, dir.path().join(format!("l{i}"))).unwrap();
        }
        let pool = crate::sql::Pool::Sqlite(
            crate::sql::SqlitePool::connect_lazy(&format!(
                "sqlite://{}",
                real.join("reg.db").display()
            ))
            .expect("lazy"),
        );
        let d = dir.path().display();
        for same in [
            format!("sqlite:{d}/skip/reg.db"),
            format!("sqlite:{d}/l0/reg.db"),
        ] {
            assert!(refuse_registry_pool(&same, &pool).is_err(), "{same}");
        }
        assert!(refuse_registry_pool(&format!("sqlite:{d}/l0/t.db"), &pool).is_ok());
    }
}

#[cfg(test)]
mod detached_tests {
    use super::*;

    /// The migrations of a detached run wait as long as its caller asked.
    #[tokio::test]
    async fn a_detached_run_keeps_the_callers_lock_timeout() {
        use crate::migrate::{with_table_lock_timeout, TableLockTimeout};
        let asked = TableLockTimeout::from_secs(77).unwrap();
        let run = detached("test", async { Ok(TableLockTimeout::current()) });
        let seen = with_table_lock_timeout(asked, run).await.unwrap();
        assert_eq!(seen, asked);
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod apex_tests {
    use super::*;

    /// A blank host under `run-server --apex` is `<slug>.<apex>`, whatever
    /// the env var says; an explicit host stays.
    #[tokio::test]
    async fn the_run_server_apex_names_a_blank_host() {
        let _g = crate::tenancy::server::APEX_TEST_LOCK.lock().await;
        let mut env = crate::error::test_env::lock();
        env.set("RUSTANGO_APEX_DOMAIN", "localhost");
        crate::tenancy::server::set_apex_domain_flag("shop.test".into());
        let tmp = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
        let pool = crate::sql::SqlitePool::connect(&url).await.unwrap();
        let pools = std::sync::Arc::new(TenantPools::<sqlx::Sqlite>::new(pool));
        let migrations = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        super::super::manage::run_with_writer(
            pools.as_ref(),
            &url,
            migrations.path(),
            vec!["migrate-registry".to_owned()],
            &mut out,
        )
        .await
        .unwrap();
        let p = Provisioner::new(pools.clone(), url.clone(), migrations.path()).erased();
        let tenant = |slug: &str| {
            let db = tmp.path().join(format!("{slug}.db"));
            ProvisionRequest::new(
                slug,
                TenantStorage::Database(DatabaseSource::Url(format!(
                    "sqlite://{}?mode=rwc",
                    db.display()
                ))),
            )
        };
        let mut own = tenant("own");
        own.host_pattern = Some("own.example.com".into());
        let mut pre = tenant("pre");
        pre.path_prefix = Some("/pre".into());
        for req in [tenant("acme"), own, pre] {
            p.provision(&req, None, None).await.unwrap();
        }
        // The apex itself is the console's, and a name whose host is taken gets another.
        let mut apex = tenant("apex");
        apex.host_pattern = Some("shop.test".into());
        let refused = p.provision(&apex, None, None).await;
        let taken = super::super::provision_hooks::HostFrom::Slug;
        let mut own = tenant("holder");
        own.host_pattern = Some("beta.shop.test".into());
        p.provision(&own, None, None).await.unwrap();
        let slug =
            super::super::provision_hooks::PickedSlug::first(&pools.registry_pool(), "Beta", taken)
                .await;
        env.remove("RUSTANGO_APEX_DOMAIN");
        crate::tenancy::server::reset_apex_domain_setting();
        assert!(refused.is_err(), "a tenant took the console's host");
        assert_eq!(slug.unwrap().slug(), "beta-2");
        let hosts: Vec<Option<String>> = crate::query::QuerySet::<crate::core::tenant::Org>::new()
            .order_by(&[("slug", false)])
            .values_list_flat("host_pattern")
            .fetch(&pools.registry_pool())
            .await
            .unwrap();
        assert_eq!(
            hosts,
            [
                Some("acme.shop.test".to_owned()),
                Some("beta.shop.test".to_owned()),
                Some("own.example.com".to_owned()),
                None
            ]
        );
    }
}

#[cfg(all(test, feature = "sqlite", unix))]
mod registry_alias_tests {
    /// The registry's file reached through a symlink is refused; a
    /// database of its own is not.
    #[tokio::test]
    async fn a_url_onto_the_registry_by_another_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let reg_path = dir.path().join("reg.db");
        let registry =
            crate::sql::Pool::connect(&format!("sqlite://{}?mode=rwc", reg_path.display()))
                .await
                .unwrap();
        let link = dir.path().join("alias.db");
        std::os::unix::fs::symlink(&reg_path, &link).unwrap();
        let alias = format!("sqlite://{}", link.display());
        assert!(matches!(
            super::registry_alias(&alias, &registry).await,
            Err(crate::tenancy::TenancyError::Validation(_))
        ));
        let own = dir.path().join("own.db");
        let own_url = format!("sqlite://{}?mode=rwc", own.display());
        let _ = crate::sql::Pool::connect(&own_url).await.unwrap();
        assert!(super::registry_alias(&own_url, &registry).await.is_ok());
    }
}

#[cfg(all(test, feature = "sqlite", feature = "testkit"))]
mod unsaved_org_tests {
    use super::*;

    /// A rolled-back `Org` never saved is an error, not an update of id 0.
    #[tokio::test]
    async fn forgetting_the_database_of_an_unsaved_org_errors() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<Org>(&pool)
            .await
            .unwrap();
        let unsaved = crate::testkit::org();
        assert!(matches!(
            forget_database(&pool, &unsaved).await,
            Err(crate::sql::ExecError::UnsavedRow { .. })
        ));
    }
}
