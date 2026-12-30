//! Taking a tenant out of service, soft or hard.
//!
//! These steps lived inside `drop-tenant` and `purge-tenant`, welded to
//! a CLI by a `pub(super)` visibility, an `args: &[String]` they parsed
//! themselves, and a `W: Write` they reported through — the same shape
//! `provision.rs` was in before it was extracted. Anything that is not
//! a terminal had to fake an `argv`.
//!
//! ## Soft and hard are different operations, not a flag
//!
//! [`Action::Deactivate`] flips `active` and preserves everything. The
//! resolver already filters on that column, so the tenant stops serving
//! immediately and can be brought back.
//!
//! [`Action::Purge`] destroys the storage and deletes the row. It is
//! unrecoverable, and `purge_database` has to be passed explicitly for
//! a database-mode tenant: dropping a whole database is a bigger act
//! than dropping a schema, and the caller should have to say so.
//!
//! [`Action::Deactivate`]: crate::tenancy::decommission::Action::Deactivate
//! [`Action::Purge`]: crate::tenancy::decommission::Action::Purge

use super::db_identity::DbIdentity;
use super::error::TenancyError;
use super::logins::{LoginAdmin, OwnLogin};
use super::operation::{OpReporter, OperationObserver, OperationStep as Step};
use super::org_host::OrgHost;
use super::pools::TenantPools;
use super::provision_store::{RunKind, RunText};
use super::server_admin::{ForeignKeys, ServerAdmin};
use super::server_tenant::ServerTenant;
use super::SchemaName;
use crate::core::tenant::{BackendKind, Org, StorageMode};
use crate::core::Column as _;
use crate::sql::server::SiblingName;
use crate::sql::DialectKind;
use crate::sql::FetcherPool as _;
use crate::tenancy::TenantDb;

/// Caches whose tenant keys a purge deletes.
static PURGE_CACHES: std::sync::RwLock<Vec<crate::cache::BoxedCache>> =
    std::sync::RwLock::new(Vec::new());

/// Make every purge delete the tenant's keys from `cache`: every
/// `tenant:#org:<id>:<slug>:` area (app, locks, idempotency, pages, rate
/// limits, sessions, flag overrides). Call at boot for each such cache.
pub fn clear_on_purge(cache: crate::cache::BoxedCache) {
    PURGE_CACHES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(cache);
}

/// Tests only: set by [`crate::testkit::skip_purge_settle`], so suites that
/// purge do not wait for other servers that are not there.
#[cfg(feature = "testkit")]
pub(crate) static SKIP_SETTLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// How long a purge waits, after switching the tenant off, for other
/// servers to see it: the org-change settle time.
fn settle_wait(config: &super::TenantPoolsConfig) -> std::time::Duration {
    #[cfg(feature = "testkit")]
    {
        if let Some(wait) = config.purge_settle() {
            return wait;
        }
        if SKIP_SETTLE.load(std::sync::atomic::Ordering::Relaxed) {
            return std::time::Duration::ZERO;
        }
    }
    #[cfg(not(feature = "testkit"))]
    let _ = config;
    super::resolver::org_change_settles_within()
}

/// Forget the tenant's cached state: its keys on every registered cache and
/// its login state. Keys carry the org id, so a tenant reusing the slug cannot
/// reach them anyway; this frees the space. Best-effort: what stays is noted
/// in the report.
async fn forget_slug(org: &Org, report: &mut Report) {
    crate::orm::contenttypes::clear_cache();
    let Some(tenant) = crate::core::tenant::TenantSlug::of(org) else {
        return;
    };
    if let Err(e) = crate::auth::login_throttle::forget_tenant(&tenant).await {
        report
            .notes
            .push(format!("the tenant's login state was not cleared: {e}"));
    }
    let caches = PURGE_CACHES
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for cache in caches {
        if let Err(e) = forget_in(&cache, &tenant).await {
            report
                .notes
                .push(format!("the tenant's cache entries were not cleared: {e}"));
        }
    }
}

/// Delete every key of `tenant` from `cache`.
async fn forget_in(
    cache: &crate::cache::BoxedCache,
    tenant: &crate::core::tenant::TenantSlug,
) -> Result<(), crate::cache::CacheError> {
    crate::cache::CacheScope::for_tenant(cache.clone(), tenant)
        .purge()
        .await
}

/// What to do to the tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// `active = false`. Reversible; nothing is destroyed.
    Deactivate,
    /// Drop the storage and the registry row. Unrecoverable.
    Purge {
        /// Required for a database-mode tenant, where purging means
        /// `DROP DATABASE` rather than `DROP SCHEMA`.
        purge_database: bool,
    },
}

/// What happened, for a caller to render.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Report {
    pub slug: String,
    /// Already inactive, so a deactivate changed nothing.
    pub no_change: bool,
    pub deactivated: bool,
    pub schema_dropped: Option<String>,
    pub database_dropped: Option<String>,
    pub login_dropped: Option<String>,
    pub row_deleted: bool,
    /// The sibling databases (Postgres: schemas) `[tenancy.schema_aliases]`
    /// gave the tenant, dropped.
    pub siblings_dropped: Vec<String>,
    /// Databases an app's setup hook made with
    /// [`ProvisionContext::create_database`](super::ProvisionContext::create_database), dropped.
    pub app_databases_dropped: Vec<String>,
    /// Media objects deleted from storage, after the database or schema went.
    pub media_deleted: usize,
    /// `(disk, key)` of each media object left in storage: no disk
    /// configured, or a failed delete. Unknowable once the rows are gone.
    pub media_left: Vec<(String, String)>,
    /// `(disk, key)` of each upload still pending at the purge: its upload
    /// URL may still put the file there after the purge.
    pub media_pending: Vec<(String, String)>,
    /// Anything the operator still has to do by hand.
    pub notes: Vec<String>,
}

impl Report {
    /// What is gone for good, in words; `None` while nothing is.
    #[must_use]
    pub fn already_gone(&self) -> Option<String> {
        let mut gone = Vec::new();
        if let Some(d) = &self.database_dropped {
            gone.push(if d.starts_with("database") {
                d.clone()
            } else {
                format!("database {d}")
            });
        }
        if let Some(s) = &self.schema_dropped {
            gone.push(format!("schema `{s}`"));
        }
        gone.extend(
            self.siblings_dropped
                .iter()
                .map(|s| format!("sibling `{s}`")),
        );
        gone.extend(
            self.app_databases_dropped
                .iter()
                .map(|d| format!("app database `{d}`")),
        );
        if let Some(l) = &self.login_dropped {
            gone.push(format!("login `{l}`"));
        }
        if self.media_deleted > 0 {
            gone.push(format!("{} media files", self.media_deleted));
        }
        if self.row_deleted {
            gone.push("the tenant's row".to_owned());
        }
        (!gone.is_empty()).then(|| gone.join(", "))
    }
}

/// Take `slug` out of service.
///
/// Confirmation is the caller's job — a CLI prompt, a typed slug in a
/// form. By the time this is called the decision is made.
///
/// A purge leaves the tenant's brand files:
/// [`delete_brand_assets`](super::branding::delete_brand_assets) removes them.
///
/// # Errors
/// No such tenant, a schema-mode tenant on a non-Postgres registry, a
/// database-mode purge without `purge_database`, or a driver failure.
pub async fn decommission<DB: TenantDb>(
    pools: &TenantPools<DB>,
    slug: &str,
    action: Action,
) -> Result<Report, TenancyError> {
    let registry = pools.registry_pool();
    let org = tenant(&registry, slug).await?;

    let mut report = Report {
        slug: slug.to_owned(),
        ..Report::default()
    };

    match action {
        Action::Deactivate => {
            if !org.active {
                report.no_change = true;
                return Ok(report);
            }
            let id = org
                .id
                .get()
                .copied()
                .ok_or_else(|| TenancyError::Validation("Org row has no PK".into()))?;
            if deactivate(&registry, id).await? == 0 {
                return Err(TenancyError::Validation(format!(
                    "no row updated for id {id} — race condition?"
                )));
            }
            super::invalidate_org_cache();
            report.deactivated = true;
        }
        // Recorded too: the run holds the media list until the files are gone.
        Action::Purge { purge_database } => {
            return purge_recorded(pools, slug, purge_database, None, None)
                .await
                .map(|(_, report)| report);
        }
    }
    Ok(report)
}

/// Purge `slug`, reporting each step to `observer` and recording a run of
/// kind [`RunKind::Purge`], as the console's run page and `purge-tenant` show.
/// The tenant's brand files stay, as with [`decommission`].
///
/// # Errors
/// As [`decommission`] with [`Action::Purge`]; the run is closed either way.
pub async fn purge_recorded<DB: TenantDb>(
    pools: &TenantPools<DB>,
    slug: &str,
    purge_database: bool,
    observer: Option<&dyn OperationObserver>,
    requested_by: Option<&str>,
) -> Result<(super::provision_store::ProvisioningRun, Report), TenancyError> {
    use super::provision_store as store;
    let registry = pools.registry_pool();
    let org = tenant(&registry, slug).await?;
    let run = store::open_operation_run(&registry, RunKind::Purge, &org, requested_by).await?;
    let run_id = run.id.require()?;
    // Read again: a storage move may have ended just before the run opened.
    let report = purge_in_run(pools, slug, purge_database, observer, run_id).await;
    let run = store::run_by_id(&registry, run_id).await?.unwrap_or(run);
    report.map(|r| (run, r))
}

/// [`purge_recorded`] into a run the caller opened.
///
/// # Errors
/// As [`purge_recorded`].
pub async fn purge_in_run<DB: TenantDb>(
    pools: &TenantPools<DB>,
    slug: &str,
    purge_database: bool,
    observer: Option<&dyn OperationObserver>,
    run_id: i64,
) -> Result<Report, TenancyError> {
    let registry = pools.registry_pool();
    match tenant(&registry, slug).await {
        Ok(org) => purge_org_in_run(pools, &org, purge_database, observer, run_id).await,
        Err(e) => {
            let rep = OpReporter::new(observer).persisting(&registry, run_id, slug);
            let failed = rep.fail(Step::Check, e).await;
            rep.finish(failed.as_ref().err()).await;
            failed
        }
    }
}

/// Purge `slug` into open run `run_id`, then delete its brand files from
/// `brand`. A task of its own: a client that goes away does not stop it.
pub(crate) fn spawn_purge(
    provisioner: std::sync::Arc<dyn super::provision::TenantProvisioner>,
    run_id: i64,
    slug: String,
    purge_database: bool,
    brand: crate::storage::BoxedStorage,
) -> tokio::task::JoinHandle<Result<Report, TenancyError>> {
    crate::serve_core::spawn_on_main(async move {
        let report = provisioner
            .purge_in_run(run_id, &slug, purge_database)
            .await?;
        if let Err(e) = super::branding::delete_brand_assets(&slug, &brand).await {
            tracing::warn!(target: "rustango::tenancy::decommission", tenant = %slug, error = %e, "brand files left in place");
        }
        Ok(report)
    })
}

async fn purge_org_in_run<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    purge_database: bool,
    observer: Option<&dyn OperationObserver>,
    run_id: i64,
) -> Result<Report, TenancyError> {
    let registry = pools.registry_pool();
    let rep = OpReporter::new(observer).persisting(&registry, run_id, &org.slug);
    let mut report = Report {
        slug: org.slug.clone(),
        ..Report::default()
    };
    // A panic must still close the run, or the next purge waits an hour for it.
    // Boxed: a large future, on a caller's 2 MiB stack.
    let purged = crate::panic_guard::catch_unwind(Box::pin(purge(
        pools,
        &registry,
        org,
        purge_database,
        &mut report,
        &rep,
    )))
    .await
    .unwrap_or_else(|panic| {
        let why = crate::panic_guard::panic_message(&*panic);
        tracing::error!(target: "rustango::tenancy::decommission", tenant = %org.slug, run_id, panic = why, "a purge panicked");
        Err(TenancyError::Validation(
            "the purge stopped on an internal error; see the server log".to_owned(),
        ))
    });
    // Nothing gone: the plain reason. Else it names what the retry won't find.
    let result = purged.map_err(|e| match report.already_gone() {
        Some(_) => TenancyError::PurgeStopped {
            report: Box::new(report.clone()),
            source: Box::new(e),
        },
        None => e,
    });
    rep.finish(result.as_ref().err()).await;
    result.map(|()| report)
}

/// The tenant named `slug`, or the error every verb shows for none.
pub(crate) async fn tenant(registry: &crate::sql::Pool, slug: &str) -> Result<Org, TenancyError> {
    Org::by_slug(registry, slug)
        .await?
        .ok_or_else(|| TenancyError::Validation(format!("no tenant with slug `{slug}`")))
}

/// `active = false` and unlink its unsucceeded runs, in one transaction:
/// it was activated, so no provisioning retry may revive it.
async fn deactivate(registry: &crate::sql::Pool, id: i64) -> Result<u64, TenancyError> {
    let update = Org::objects()
        .where_(Org::id.eq(id))
        .update()
        .set("active", false)
        .compile()
        .map_err(crate::sql::ExecError::from)?;
    // Deactivation commits on its own, never with a caller's block.
    let mut tx = crate::sql::own_transaction(registry).await?;
    let updated = crate::sql::update_tx(&update, &mut tx).await?;
    if updated > 0 {
        let forget = super::provision_store::forget_unsucceeded_runs(id)?;
        crate::sql::update_tx(&forget, &mut tx).await?;
    }
    tx.commit().await?;
    Ok(updated)
}

/// `Ok` when neither the registry nor another tenant uses database `me`.
/// `lenient` only logs what cannot be read.
pub(super) async fn refuse_twins<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    me: &DbIdentity,
    lenient: bool,
) -> Result<(), String> {
    let shared = |why: String| format!("the database may be shared: {why}");
    let unread = |who: &str, e: String| {
        tracing::warn!(target: "rustango::tenancy", slug = %org.slug, error = %e, "{who}'s database identity is unknown; not compared");
    };
    match DbIdentity::of_pool(registry).await {
        Ok(id) if id.as_ref() == Some(me) => return Err(shared("it is the registry's".into())),
        Ok(_) => {}
        Err(e) if lenient => unread("the registry", e),
        Err(e) => return Err(e),
    }
    let others: Vec<Org> = Org::objects()
        .where_(Org::storage_mode.eq(StorageMode::Database))
        .fetch(registry)
        .await
        .map_err(|e| e.to_string())?;
    // A few at a time: each probe may wait for its connect timeout.
    use futures_util::StreamExt as _;
    let checks = others
        .iter()
        .filter(|o| o.id.get() != org.id.get())
        .map(|other| identity_of(pools, me, other))
        .collect::<Vec<_>>();
    let mut checks = futures_util::stream::iter(checks).buffer_unordered(8);
    while let Some((other, id)) = checks.next().await {
        match id {
            Ok(id) if id.as_ref() == Some(me) => {
                return Err(shared(format!("tenant `{}` uses it too", other.slug)));
            }
            Ok(_) => {}
            Err(e) if lenient => unread(&format!("tenant `{}`", other.slug), e),
            Err(e) => {
                return Err(shared(format!(
                    "tenant `{}` can't be checked: {e}",
                    other.slug
                )));
            }
        }
    }
    Ok(())
}

/// `other`'s database identity, unless its URL text already rules out `me`.
async fn identity_of<'a, DB: TenantDb>(
    pools: &TenantPools<DB>,
    me: &DbIdentity,
    other: &'a Org,
) -> (&'a Org, Result<Option<DbIdentity>, String>) {
    let login = match pools.pool_login(other).await {
        Ok(login) => login,
        // Neither its own URL nor a template: it uses no database.
        Err(TenancyError::MissingDatabaseUrl { .. }) => return (other, Ok(None)),
        Err(e) => return (other, Err(e.to_string())),
    };
    if !me.may_be(login.url()) {
        return (other, Ok(None));
    }
    (other, DbIdentity::of_login(&other.slug, &login).await)
}

/// How a database-mode tenant's database goes, decided before anything
/// changes.
enum DropPlan {
    /// No database to drop (schema mode): the checked schema goes instead.
    None(SchemaName),
    /// Made by rustango on a saved server: dropped by that server's admin.
    Server(ServerDrop),
    /// Brought by the operator, on Postgres: dropped through its own URL.
    #[cfg(feature = "postgres")]
    Brought(PgDropTarget),
    /// Brought by the operator, on MySQL or SQLite: dropped the same way.
    #[cfg(any(feature = "mysql", feature = "sqlite"))]
    BroughtElsewhere(BroughtDrop),
    /// Brought, with nothing to drop: an in-memory or missing SQLite file.
    Left,
}

/// A database the operator brought on MySQL or SQLite, checked before the
/// org is touched.
#[cfg(any(feature = "mysql", feature = "sqlite"))]
enum BroughtDrop {
    /// Dropped through a connection on the tenant's own URL.
    #[cfg(feature = "mysql")]
    Server {
        pool: crate::sql::Pool,
        database: crate::sql::server::BroughtDatabase,
    },
    /// The file, with its `-wal`, `-shm` and `-journal` files.
    #[cfg(feature = "sqlite")]
    File(std::path::PathBuf),
}

/// A database a saved server's admin drops, checked and connected: one
/// rustango made (its record), or one a derived login uses but does not own.
pub(super) struct ServerDrop {
    pub(super) admin: DropAdmin,
    database: crate::sql::DatabaseName,
    /// The saved server, as messages name it.
    server: String,
    /// The tenant's own login, dropped after its database.
    login: Option<OwnLogin>,
    /// What rustango keeps of a database it made: deleted last.
    record: Option<super::TenantDatabase>,
    /// The `application_name` this tenant's pools connect with.
    tag: String,
}

impl ServerDrop {
    /// Whether rustango made this database on the saved server `name`.
    pub(super) fn made_on(&self, name: &str) -> bool {
        self.record.as_ref().is_some_and(|r| r.server_name == name)
    }

    /// What [`check_admin`] looks at.
    fn doomed(&self) -> Doomed<'_> {
        Doomed {
            admin: self.admin.server(),
            server: &self.server,
            database: &self.database,
            login: self.plain_login(),
            tag: &self.tag,
        }
    }

    /// The tenant's login, as a rights check names it.
    pub(super) fn plain_login(&self) -> Option<crate::sql::Login> {
        self.login
            .as_ref()
            .map(|l| crate::sql::Login::new(l.name().clone()))
    }
}

/// A database about to be dropped, as [`check_admin`] looks at it.
pub(super) struct Doomed<'a> {
    pub(super) admin: &'a ServerAdmin,
    /// The saved server, as messages name it.
    pub(super) server: &'a str,
    pub(super) database: &'a crate::sql::DatabaseName,
    pub(super) login: Option<crate::sql::Login>,
    pub(super) tag: &'a str,
}

/// A [`ServerDrop`]'s admin: with the login service where logins exist.
pub(super) enum DropAdmin {
    Logins(LoginAdmin),
    Files(ServerAdmin),
}

impl DropAdmin {
    pub(super) fn of(slug: &str, admin: ServerAdmin) -> Result<Self, TenancyError> {
        if admin.server_pool().is_none() {
            return Ok(Self::Files(admin));
        }
        Ok(Self::Logins(LoginAdmin::new(slug, admin)?))
    }

    pub(super) fn server(&self) -> &ServerAdmin {
        match self {
            Self::Logins(a) => a.server(),
            Self::Files(a) => a,
        }
    }

    /// Drop database `name` an app's setup made, ending the sessions tagged
    /// `tag`, then every grant on it: MySQL keeps them, so whoever takes the
    /// name next would inherit them. Rerunnable.
    pub(super) async fn drop_app_database(
        &self,
        name: &crate::sql::DatabaseName,
        tag: &str,
    ) -> Result<(), TenancyError> {
        use crate::sql::logins::GrantTarget;
        use crate::sql::server::{LoginScope, ServerHost};
        // Its tables may point at the tenant's own database.
        self.server()
            .drop_database_with(name, Some(tag), ForeignKeys::Ignored)
            .await?;
        let Self::Logins(admin) = self else {
            return Ok(());
        };
        let mysql = |p: &crate::sql::Pool| p.dialect().kind() == DialectKind::Mysql;
        let host = admin.server().admin_url().and_then(ServerHost::of_url);
        if let (true, Some(host)) = (admin.server().server_pool().is_some_and(mysql), host) {
            let target = GrantTarget::Own(LoginScope::database(host, name.into()));
            admin.revoke_target(&target).await?;
        }
        Ok(())
    }

    pub(super) async fn close(self) {
        match self {
            Self::Logins(a) => a.close().await,
            Self::Files(a) => a.close().await,
        }
    }
}

async fn purge<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    purge_database: bool,
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    // Every refusal before the org is touched, so a refused purge leaves it active.
    rep.started(Step::Check).await;
    let (id, plan) = match check_purge(pools, registry, org, purge_database).await {
        Ok(checked) => checked,
        Err(e) => return rep.fail(Step::Check, e).await,
    };
    let checked = async {
        // The app's first: the siblings' check claims them. A schema tenant
        // has none: they need a database of its own beside them.
        let apps = match &plan {
            DropPlan::None(_) => Vec::new(),
            plan => super::app_databases::check(pools, registry, org, plan.on_server()).await?,
        };
        let siblings = check_siblings(pools, registry, org, id).await?;
        Ok::<_, TenancyError>((apps, siblings))
    };
    let (apps, siblings) = match Box::pin(checked).await {
        Ok(c) => c,
        Err(e) => {
            close_plan(plan).await;
            return rep.fail(Step::Check, e).await;
        }
    };
    rep.ok(Step::Check).await;
    let mut plan = plan;
    // Boxed: a large future, on a caller's 2 MiB stack.
    let result = Box::pin(destroy(
        pools, registry, org, id, &mut plan, &siblings, &apps, report, rep,
    ))
    .await;
    close_plan(plan).await;
    result
}

impl DropPlan {
    fn on_server(&self) -> Option<&ServerDrop> {
        match self {
            Self::Server(s) => Some(s),
            _ => None,
        }
    }
}

/// Close the connections a drop plan holds.
async fn close_plan(plan: DropPlan) {
    match plan {
        DropPlan::Server(s) => s.admin.close().await,
        #[cfg(feature = "mysql")]
        DropPlan::BroughtElsewhere(BroughtDrop::Server { pool, .. }) => pool.close().await,
        #[cfg(feature = "postgres")]
        DropPlan::Brought(target) => target.admin.close().await,
        _ => {}
    }
}

/// The siblings `org` claimed, checked for a drop and then claimed in
/// full. Postgres schemas get the same refusals as the tenant's own
/// schema, before anything is claimed.
async fn check_siblings<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    id: i64,
) -> Result<Vec<SiblingName>, TenancyError> {
    let siblings = super::siblings::for_purge(pools, registry, org).await?;
    if org.storage_mode == StorageMode::Schema {
        for s in siblings.names() {
            refuse_shared_schema(registry, s.as_str(), id).await?;
        }
    }
    siblings.claim(registry).await
}

async fn check_purge<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    purge_database: bool,
) -> Result<(i64, DropPlan), TenancyError> {
    let slug = &org.slug;
    let mode = org.storage_mode;
    if mode == StorageMode::Database && !purge_database {
        return Err(TenancyError::Validation(format!(
            "tenant `{slug}` is database-mode — dropping its database is \
             unrecoverable. Ask for the database to be purged explicitly, or \
             deactivate instead."
        )));
    }
    let id = org
        .id
        .get()
        .copied()
        .ok_or_else(|| TenancyError::Validation("Org row has no PK".into()))?;
    if mode == StorageMode::Schema {
        let schema = refuse_shared_schema(registry, org.effective_schema(), id).await?;
        return Ok((id, DropPlan::None(schema)));
    }
    // A failed create dropped the database, but not its login.
    if let Some(tenant) = ServerTenant::forgotten(registry, org).await? {
        let plan = check_server_drop(pools, registry, org, tenant).await?;
        // Nothing says that one of that name is the tenant's.
        return match plan.admin.server().database_exists(&plan.database).await {
            Ok(false) => Ok((id, DropPlan::Server(plan))),
            there => {
                let (database, server) = (plan.database.clone(), plan.server.clone());
                plan.admin.close().await;
                there?;
                Err(refused(format!(
                    "its row has no database URL, but server `{server}` has a database \
                     `{database}`, which may be someone else's; rename it or drop it by hand"
                )))
            }
        };
    }
    let login = match pools.pool_login(org).await {
        // A failed create dropped the database and emptied the URL, but could
        // not remove the row: only the rest is left to purge.
        Err(TenancyError::MissingDatabaseUrl { .. })
            if !org.active
                && super::TenantDatabase::of_org(registry, org)
                    .await?
                    .is_none() =>
        {
            return Ok((id, DropPlan::Left));
        }
        login => login?,
    };
    let url = login.url();
    // A record never makes the registry's own database droppable.
    #[cfg(feature = "postgres")]
    if org.backend_kind == BackendKind::Postgres {
        refuse_registry_database(pools, &parse_pg_url(org, url)?)?;
    }
    if let Some(tenant) = ServerTenant::of(registry, org, url).await? {
        let plan = check_server_drop(pools, registry, org, tenant).await?;
        return Ok((id, DropPlan::Server(plan)));
    }
    // The derived login does not own its database: the saved server's admin drops it.
    if login.is_derived() {
        let plan = check_derived_drop(pools, registry, org, &login).await?;
        return Ok((id, DropPlan::Server(plan)));
    }
    #[cfg(feature = "postgres")]
    if org.backend_kind == BackendKind::Postgres {
        let opts = parse_pg_url(org, url)?;
        if let Some(other) = database_claimed(pools, registry, id, &opts).await? {
            return Err(TenancyError::Validation(format!(
                "refusing to drop this tenant's database — tenant `{other}` uses it too"
            )));
        }
        let target =
            PgDropTarget::connect(url, &opts, super::pools::tenant_session_tag(id)).await?;
        target.refuse_foreign_sessions().await?;
        // An idle alias holds no session and spells the host its own way.
        if let Ok(Some(me)) = DbIdentity::of_login(&org.slug, &login).await {
            refuse_twins(pools, registry, org, &me, true)
                .await
                .map_err(|why| {
                    TenancyError::Validation(format!(
                        "refusing to drop this tenant's database — {why}"
                    ))
                })?;
        }
        return Ok((id, DropPlan::Brought(target)));
    }
    check_brought(pools, registry, org, &login)
        .await
        .map(|plan| (id, plan))
}

/// A brought MySQL database or SQLite file: refused when the registry or
/// another tenant may use it, as identified by the live server or file.
async fn check_brought<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    login: &super::logins::PoolLogin,
) -> Result<DropPlan, TenancyError> {
    #[cfg(feature = "mysql")]
    if org.backend_kind == BackendKind::MySql {
        return check_brought_mysql(pools, registry, org, login).await;
    }
    let me = DbIdentity::of_login(&org.slug, login)
        .await
        .map_err(|e| unidentified(&e))?;
    let Some(me) = me else {
        return Ok(DropPlan::Left);
    };
    refuse_twins(pools, registry, org, &me, false)
        .await
        .map_err(refused)?;
    #[allow(unreachable_patterns)]
    match org.backend_kind {
        #[cfg(feature = "sqlite")]
        BackendKind::Sqlite => {
            let opts =
                <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(login.url())
                    .map_err(|e| refused(e.to_string()))?;
            let path = super::provision::sqlite_file(opts.get_filename());
            Ok(DropPlan::BroughtElsewhere(BroughtDrop::File(path)))
        }
        _ => Ok(DropPlan::Left),
    }
}

/// [`check_brought`] for MySQL, asking the server, not the database: a purge
/// that stopped after the drop still finds which one it was, and finishes.
#[cfg(feature = "mysql")]
async fn check_brought_mysql<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    login: &super::logins::PoolLogin,
) -> Result<DropPlan, TenancyError> {
    let name = super::db_identity::url_database(login.url())
        .ok_or_else(|| refused("its URL names no database".to_owned()))?;
    let database = crate::sql::server::BroughtDatabase::new(&name, DialectKind::Mysql)
        .map_err(|e| refused(e.to_string()))?;
    let pool = crate::sql::Pool::connect_admin(login.url(), None, BROUGHT_CONNECT_TIMEOUT)
        .await
        .map_err(|d| refused(d.summary()))?;
    match refuse_server_twins(pools, registry, org, &pool, &name).await {
        Ok(_) => Ok(DropPlan::BroughtElsewhere(BroughtDrop::Server {
            pool,
            database,
        })),
        Err(e) => {
            pool.close().await;
            Err(e)
        }
    }
}

/// The refusal of a database that may not be this tenant's alone.
fn refused(why: String) -> TenancyError {
    TenancyError::Validation(format!("refusing to drop this tenant's database — {why}"))
}

/// Database `name` as the server behind the admin `pool` knows it, there or
/// already dropped; refused when the registry or another tenant uses it.
async fn refuse_server_twins<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    pool: &crate::sql::Pool,
    name: &str,
) -> Result<DbIdentity, TenancyError> {
    let me = DbIdentity::on_server(pool, name)
        .await
        .map_err(|e| unidentified(&e))?
        .ok_or_else(|| refused("its server cannot be identified".to_owned()))?;
    refuse_twins(pools, registry, org, &me, false)
        .await
        .map_err(refused)?;
    Ok(me)
}

fn unidentified(e: &str) -> TenancyError {
    refused(format!(
        "it cannot be identified ({})",
        crate::sql::connect_diagnosis::redact(e)
    ))
}

/// How long the drop of a brought server database waits to connect.
#[cfg(any(feature = "postgres", feature = "mysql"))]
const BROUGHT_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Tenant `other`'s login, to compare its database; `None` for one with no
/// database URL, which uses none.
async fn other_login(
    urls: &super::pools::TenantUrls,
    other: &Org,
) -> Result<Option<super::logins::PoolLogin>, TenancyError> {
    match urls.pool_login(other).await {
        Ok(login) => Ok(Some(login)),
        Err(TenancyError::MissingDatabaseUrl { .. }) => Ok(None),
        Err(_) => Err(TenancyError::Validation(format!(
            "cannot resolve tenant `{}`'s database URL to rule out a shared database",
            other.slug
        ))),
    }
}

/// Refuse database `database` on `server`, called `what`, when a tenant
/// other than `id` (`None`: any tenant) may be using it, going by the URLs.
pub(super) async fn refuse_named_elsewhere(
    urls: &super::pools::TenantUrls,
    id: Option<i64>,
    server: &super::DbServer,
    database: &crate::sql::DatabaseName,
    what: &str,
) -> Result<(), TenancyError> {
    let others: Vec<Org> = Org::objects()
        .where_(Org::storage_mode.eq(StorageMode::Database))
        .fetch(urls.registry())
        .await?;
    for other in others.iter().filter(|o| o.id.get().copied() != id) {
        let Some(url) = other_login(urls, other).await? else {
            continue;
        };
        match server.may_name_database(server.backend, url.url(), database.as_str()) {
            Ok(false) => {}
            Ok(true) => {
                return Err(TenancyError::Validation(format!(
                    "refusing to drop {what} — tenant `{}` uses it too",
                    other.slug
                )));
            }
            Err(why) => {
                return Err(TenancyError::Validation(format!(
                    "refusing to drop {what} — tenant `{}` may use it ({why})",
                    other.slug
                )));
            }
        }
    }
    Ok(())
}

/// The refusals for a database rustango made: no other tenant names it,
/// the admin may drop it and its login, and no foreign session is open.
async fn check_server_drop<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    tenant: ServerTenant,
) -> Result<ServerDrop, TenancyError> {
    let id = org.id.require()?;
    let backend = tenant.server.backend;
    refuse_named_elsewhere(
        &pools.tenant_urls(),
        Some(id),
        &tenant.server,
        &tenant.database,
        "this tenant's database",
    )
    .await?;
    let login = OwnLogin::of_record(&tenant.record)?;
    let admin = DropAdmin::of(&org.slug, tenant.connect().await?)?;
    let plan = ServerDrop {
        admin,
        database: tenant.database.clone(),
        server: tenant.server.name.clone(),
        login,
        record: Some(tenant.record.clone()),
        tag: super::pools::tenant_session_tag(id),
    };
    let twins = backend != BackendKind::Postgres;
    match check_admin(pools, registry, org, &plan.doomed(), twins).await {
        Ok(()) => Ok(plan),
        Err(e) => {
            plan.admin.close().await;
            Err(e)
        }
    }
}

/// The refusals for a database a derived login uses: neither the registry
/// nor another tenant uses it, and the saved server's admin may drop it
/// and the login.
async fn check_derived_drop<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    login: &super::logins::PoolLogin,
) -> Result<ServerDrop, TenancyError> {
    let auth = login.auth();
    let connect = || LoginAdmin::for_tenant(registry, org, &auth, Some(login.url()));
    let (me, admin) = match DbIdentity::of_login(&org.slug, login).await {
        Ok(me) => {
            let me = me.ok_or_else(|| refused("its URL names no database".to_owned()))?;
            refuse_twins(pools, registry, org, &me, false)
                .await
                .map_err(refused)?;
            (me, connect().await?)
        }
        // A purge that stopped half-way left the tenant inactive and its
        // database or login gone: the admin says which database it was.
        Err(e) if !org.active => {
            let name =
                super::db_identity::url_database(login.url()).ok_or_else(|| unidentified(&e))?;
            let admin = connect().await?;
            let me = match admin.server().server_pool() {
                Some(pool) => refuse_server_twins(pools, registry, org, pool, &name).await,
                None => Err(unidentified(&e)),
            };
            match me {
                Ok(me) => (me, admin),
                Err(e) => {
                    admin.close().await;
                    return Err(e);
                }
            }
        }
        Err(e) => return Err(unidentified(&e)),
    };
    let DbIdentity::Server { database, .. } = &me else {
        admin.close().await;
        return Err(refused("its URL names no server database".to_owned()));
    };
    let database = crate::sql::DatabaseName::new(database.as_str())
        .map_err(|e| TenancyError::Validation(e.to_string()))?;
    let plan = ServerDrop {
        database,
        server: crate::sql::server::ServerHost::of_url(login.url())
            .map_or_else(|| org.slug.clone(), |h| h.as_str().to_owned()),
        login: login.own_login(),
        record: None,
        tag: super::pools::tenant_session_tag(org.id.require()?),
        admin: DropAdmin::Logins(admin),
    };
    match check_admin(pools, registry, org, &plan.doomed(), false).await {
        Ok(()) => Ok(plan),
        Err(e) => {
            plan.admin.close().await;
            Err(e)
        }
    }
}

/// What a saved server's admin must be allowed before it drops `plan`'s
/// database and login; `twins` compares identities where names cannot tell.
pub(super) async fn check_admin<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    plan: &Doomed<'_>,
    twins: bool,
) -> Result<(), TenancyError> {
    let (admin, server) = (plan.admin, plan.server);
    let report = admin.probe().await?;
    if let Some(why) = report.login_error.as_ref().map(|d| d.summary()) {
        return Err(TenancyError::Validation(format!(
            "the admin login of server `{server}` is refused: {why}"
        )));
    }
    // MySQL has no per-object check: the global rights decide, before media goes.
    if report.backend == DialectKind::Mysql
        && !(report.can_create_database && report.can_create_user)
    {
        return Err(TenancyError::Validation(format!(
            "the admin login of server `{server}` may not drop databases and logins (it needs \
             global DROP and CREATE USER); grant them and purge again"
        )));
    }
    // An alias, a twin or the registry: names alone can't tell on these backends.
    if twins {
        let me = server_identity(admin, plan.database)
            .await
            .map_err(TenancyError::Validation)?;
        if let Some(me) = me {
            refuse_twins(pools, registry, org, &me, false)
                .await
                .map_err(|why| {
                    TenancyError::Validation(format!(
                        "refusing to drop this tenant's database — {why}"
                    ))
                })?;
        }
    }
    let login = plan.login.as_ref();
    let rights = admin.tenant_rights(plan.database, login).await?;
    if !rights.drop_database {
        return Err(TenancyError::Validation(format!(
            "the admin login of server `{server}` does not own database `{}` and is not a \
             superuser, so it may not drop it; drop it as its owner or a superuser",
            plan.database
        )));
    }
    if let (false, Some(login)) = (rights.alter_login, login) {
        return Err(super::server_tenant::admin_option_refusal(
            login.name(),
            server,
        ));
    }
    let sessions = admin.sessions(plan.database, plan.tag).await?;
    if sessions.foreign > 0 {
        return Err(TenancyError::Validation(format!(
            "database `{}` has sessions this tenant's pools did not open (an operator, a \
             backup or another app); close them and purge again",
            plan.database
        )));
    }
    if sessions.own > 0 && !rights.end_sessions {
        return Err(TenancyError::Validation(format!(
            "the admin login of server `{server}` may not end this tenant's open sessions; grant \
             it pg_signal_backend, or stop the app, and purge again"
        )));
    }
    Ok(())
}

/// The identity of database `database`, read through its server's admin:
/// `None` once a SQLite file is gone, or on Postgres.
async fn server_identity(
    admin: &ServerAdmin,
    database: &crate::sql::DatabaseName,
) -> Result<Option<DbIdentity>, String> {
    #[cfg(feature = "sqlite")]
    if let Some(path) = admin.sqlite_path(database) {
        return Ok(DbIdentity::file(&path));
    }
    #[cfg(feature = "mysql")]
    if let Some(pool) = admin.server_pool() {
        return DbIdentity::on_server(pool, database.as_str()).await;
    }
    let _ = (admin, database);
    Ok(None)
}

/// Everything after the checks. Each drop is `IF EXISTS`, so a retry
/// after a partial purge is safe.
#[allow(clippy::too_many_arguments)]
async fn destroy<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    id: i64,
    plan: &mut DropPlan,
    siblings: &[SiblingName],
    apps: &[super::TenantDatabase],
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    let slug = &org.slug;
    // Out of service before anything is destroyed: if a later
    // step fails, the tenant is inactive and a retry finishes the job.
    rep.begin(Step::Deactivate).await?;
    if let Err(e) = deactivate(registry, id).await {
        return rep.fail(Step::Deactivate, e).await;
    }
    super::invalidate_org_cache();
    // Closed, not just evicted: the database is about to be dropped.
    if !pools.close_tenant(slug).await {
        report.notes.push(
            "a tenant connection was still in use; the drop goes on without waiting for it".into(),
        );
    }
    // Other pods serve it until they see `active = false`: their writes
    // must land before the media list, or their files stay unlisted.
    tokio::time::sleep(settle_wait(pools.pool_config())).await;
    rep.ok(Step::Deactivate).await;

    // The app's own cleanup, while the tenant's storage is still there.
    if pools.provision_hooks().has_purged() {
        rep.begin(Step::AppCleanup).await?;
        if let Err(e) = app_cleanup(pools, registry, org, plan).await {
            return rep.fail(Step::AppCleanup, e).await;
        }
        rep.ok(Step::AppCleanup).await;
    }

    #[cfg(feature = "media")]
    let media = {
        #[cfg(feature = "postgres")]
        let brought_pg = matches!(plan, DropPlan::Brought(_));
        #[cfg(not(feature = "postgres"))]
        let brought_pg = false;
        let exclusive = brought_pg || matches!(plan, DropPlan::Server(_));
        super::purge_media::list(pools, registry, org, exclusive, report, rep).await?
    };
    #[cfg(not(feature = "media"))]
    rep.skipped(Step::ListMedia, "this build has no media feature")
        .await;

    // The tenant's own storage before its siblings: another session most
    // likely holds that one, and then nothing is gone yet.
    match plan {
        DropPlan::None(schema) => {
            rep.begin(Step::DropSchema).await?;
            // One transaction: all of them go, or none.
            let mut drops = vec![(
                schema.drop_sql(super::SchemaDrop::IfExistsCascade),
                format!("schema `{schema}`"),
            )];
            for s in siblings {
                if let Some(sql) = s.drop_sql(registry.dialect()) {
                    drops.push((sql, format!("sibling schema `{s}`")));
                }
            }
            if let Err(e) = super::server_admin::drop_together(registry, &drops).await {
                return rep.fail(Step::DropSchema, e).await;
            }
            report.schema_dropped = Some(schema.as_str().to_owned());
            report.siblings_dropped = siblings.iter().map(|s| s.as_str().to_owned()).collect();
            rep.storage_gone(Step::DropSchema).await;
            // A rerun finds the schema gone and drops the role again.
            #[cfg(feature = "postgres")]
            if let Err(e) = super::pools::drop_schema_role(pools, schema.as_str()).await {
                return rep.fail(Step::DropSchema, e).await;
            }
            rep.ok(Step::DropSchema).await;
        }
        DropPlan::Server(s) => {
            drop_server_database(registry, org, s, siblings, apps, report, rep).await?;
        }
        #[cfg(feature = "postgres")]
        DropPlan::Brought(target) => {
            rep.begin(Step::DropDatabase).await?;
            if let Err(e) = target.drop().await {
                return rep.fail(Step::DropDatabase, e).await;
            }
            let url = pools
                .pool_login(org)
                .await
                .map(|l| l.url().to_owned())
                .unwrap_or_default();
            report.database_dropped = Some(crate::sql::connect_diagnosis::redact(&url));
            rep.storage_gone(Step::DropDatabase).await;
            rep.ok(Step::DropDatabase).await;
            leave_login_and_record(rep).await;
        }
        #[cfg(any(feature = "mysql", feature = "sqlite"))]
        DropPlan::BroughtElsewhere(target) => {
            rep.begin(Step::DropDatabase).await?;
            if let Err(e) = target.drop(fk_checks(siblings, apps)).await {
                return rep.fail(Step::DropDatabase, e).await;
            }
            let url = pools
                .pool_login(org)
                .await
                .map(|l| l.url().to_owned())
                .unwrap_or_default();
            report.database_dropped = Some(crate::sql::connect_diagnosis::redact(&url));
            rep.storage_gone(Step::DropDatabase).await;
            // The tenant's own login drops what the rule made for it.
            #[cfg(feature = "mysql")]
            if let (false, BroughtDrop::Server { pool, .. }) = (siblings.is_empty(), &*target) {
                let dropped = &mut report.siblings_dropped;
                if let Err(e) = super::siblings::drop_all(pool, siblings, dropped).await {
                    return rep.fail(Step::DropDatabase, e).await;
                }
            }
            rep.ok(Step::DropDatabase).await;
            leave_login_and_record(rep).await;
        }
        DropPlan::Left => {
            rep.skipped(
                Step::DropDatabase,
                "the tenant's database is not found (in-memory SQLite, or a file already gone); \
                 nothing to drop",
            )
            .await;
            leave_login_and_record(rep).await;
        }
    }
    if plan.on_server().is_none() {
        super::app_databases::drop_all(registry, org, None, apps, report, rep).await?;
    }
    // Now that no row names them any more.
    #[cfg(feature = "media")]
    super::purge_media::delete(pools, registry, media, report, rep).await?;
    #[cfg(not(feature = "media"))]
    rep.skipped(Step::PurgeMedia, "this build has no media feature")
        .await;

    rep.begin(Step::RemoveOrg).await?;
    if let Err(e) = remove_org_row(registry, org).await {
        return rep.fail(Step::RemoveOrg, e).await;
    }
    report.row_deleted = true;
    forget_slug(org, report).await;
    rep.ok(Step::RemoveOrg).await;

    // Last: while the org stays, a retry finds the record and goes by the
    // server's admin, not the tenant login it already dropped.
    if let DropPlan::Server(s) = plan {
        match &s.record {
            Some(record) => {
                rep.begin(Step::DeleteRecord).await?;
                if let Err(e) = record.clone().delete(registry).await {
                    return rep.fail(Step::DeleteRecord, e.into()).await;
                }
                rep.ok(Step::DeleteRecord).await;
            }
            None => {
                rep.skipped(Step::DeleteRecord, "rustango did not create this database")
                    .await;
            }
        }
    }
    Ok(())
}

/// Run the app's purge hooks on `org`, then close the pool they used. The
/// hooks get no pool once the tenant's own storage is gone: a retry after a
/// later step failed.
async fn app_cleanup<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
    plan: &DropPlan,
) -> Result<(), TenancyError> {
    let opened = if storage_there(registry, plan).await? {
        pools.operator_pool_dyn(org).await.ok()
    } else {
        None
    };
    // A pool may open lazily: ask it once, so a hook never gets a dead one.
    let opened = match opened {
        Some((p, own)) if p.acquire().await.is_ok() => Some((p, own)),
        _ => None,
    };
    let pool = opened.as_ref().map(|(p, _)| p.clone());
    let purged = super::TenantPurged::new(org.clone(), pool.clone());
    let hooks = pools.provision_hooks();
    let ran = match &pool {
        Some(p) => super::sweep::tenant_scope(org.slug.clone(), p, hooks.run_purged(&purged)).await,
        None => hooks.run_purged(&purged).await,
    };
    drop(purged);
    if let Some((p, true)) = opened {
        p.close().await;
    }
    pools.close_tenant(&org.slug).await;
    ran.map_err(|reason| TenancyError::ProvisionHook {
        slug: org.slug.clone(),
        hook: "on_tenant_purged",
        reason,
    })
}

/// `false` when an earlier purge already dropped the tenant's schema. A gone
/// database shows itself: its pool does not open.
async fn storage_there(registry: &crate::sql::Pool, plan: &DropPlan) -> Result<bool, TenancyError> {
    #[allow(unreachable_patterns)]
    match (plan, registry) {
        #[cfg(feature = "postgres")]
        (DropPlan::None(schema), crate::sql::Pool::Postgres(pg)) => {
            super::migrate::schema_exists(pg, schema.as_str()).await
        }
        _ => Ok(true),
    }
}

async fn leave_login_and_record(rep: &OpReporter<'_>) {
    rep.skipped(
        Step::DropLogin,
        "rustango did not create the login; it is left alone",
    )
    .await;
    rep.skipped(Step::DeleteRecord, "rustango did not create this database")
        .await;
}

/// MySQL: tables of the tenant's database, its siblings and the app's
/// databases may point at each other, so no drop order passes the checks.
fn fk_checks(siblings: &[SiblingName], apps: &[super::TenantDatabase]) -> ForeignKeys {
    if siblings.is_empty() && !apps.iter().any(|a| a.created) {
        ForeignKeys::Checked
    } else {
        ForeignKeys::Ignored
    }
}

/// Drop a saved server's database, its siblings, the databases the app made,
/// then the tenant's login: sessions tagged as this tenant's pools, on any pod, are ended first. A
/// record goes last.
async fn drop_server_database(
    registry: &crate::sql::Pool,
    org: &Org,
    s: &ServerDrop,
    siblings: &[SiblingName],
    apps: &[super::TenantDatabase],
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    rep.begin(Step::DropDatabase).await?;
    if let Err(e) = s
        .admin
        .server()
        .drop_database_with(&s.database, Some(&s.tag), fk_checks(siblings, apps))
        .await
    {
        return rep.fail(Step::DropDatabase, e.into()).await;
    }
    report.database_dropped = Some(format!(
        "database `{}` on server `{}`",
        s.database, s.server
    ));
    rep.storage_gone(Step::DropDatabase).await;
    if let (false, Some(pool)) = (siblings.is_empty(), s.admin.server().server_pool()) {
        let dropped = &mut report.siblings_dropped;
        if let Err(e) = super::siblings::drop_all(pool, siblings, dropped).await {
            return rep.fail(Step::DropDatabase, e).await;
        }
        if let DropAdmin::Logins(admin) = &s.admin {
            if let Err(e) = revoke_on_siblings(admin, siblings).await {
                return rep.fail(Step::DropDatabase, e).await;
            }
        }
    }
    rep.done(
        Step::DropDatabase,
        RunText::about_database("dropped", &s.database, None),
    )
    .await;

    // Before the login: a Postgres role that still holds grants can't go.
    super::app_databases::drop_all(registry, org, Some(s), apps, report, rep).await?;

    match (&s.admin, &s.login) {
        (DropAdmin::Logins(admin), Some(login)) => {
            rep.begin(Step::DropLogin).await?;
            // Its database is gone: anything it still owns elsewhere refuses.
            if let Err(e) = admin.retire(login).await {
                return rep.fail(Step::DropLogin, e.into()).await;
            }
            report.login_dropped = Some(login.name().to_string());
            rep.done(
                Step::DropLogin,
                RunText::about_database("dropped", &s.database, Some(login.name())),
            )
            .await;
        }
        _ => {
            rep.skipped(Step::DropLogin, "a SQLite tenant has no login")
                .await
        }
    }
    Ok(())
}

/// Every login's grants on the dropped `siblings`: MySQL keeps grants
/// after `DROP DATABASE`, so a tenant reclaiming a name would inherit them.
async fn revoke_on_siblings(
    admin: &LoginAdmin,
    siblings: &[SiblingName],
) -> Result<(), TenancyError> {
    use crate::sql::logins::{At, GrantTarget};
    for name in siblings {
        let target = GrantTarget::Sibling {
            name: name.clone(),
            home: At::Server,
        };
        admin.revoke_target(&target).await?;
    }
    Ok(())
}

/// Delete `org`'s row with its sibling claims and extra hosts, and unlink
/// its runs, in one transaction: a claim never outlives its tenant.
pub(crate) async fn remove_org_row(
    registry: &crate::sql::Pool,
    org: &Org,
) -> Result<(), TenancyError> {
    let id = org
        .id
        .get()
        .copied()
        .ok_or_else(|| TenancyError::Validation("Org row has no PK".into()))?;
    let claims = super::siblings::forget_claims(&org.slug)?;
    // Extra hosts first: their FK has no ON DELETE, so the Org delete
    // fails while any remain.
    let hosts = OrgHost::objects()
        .where_(OrgHost::org_id.eq(id))
        .compile_delete()
        .map_err(crate::sql::ExecError::from)?;
    // Runs keep their history but forget the Org, so a later Org that
    // reuses the id cannot look like the one they left half-made.
    let runs = super::provision_store::ProvisioningRun::objects()
        .where_(super::provision_store::ProvisioningRun::org_id.eq(Some(id)))
        .update()
        .set("org_id", None::<i64>)
        .compile()
        .map_err(crate::sql::ExecError::from)?;
    let row = Org::objects()
        .where_(Org::id.eq(id))
        .compile_delete()
        .map_err(crate::sql::ExecError::from)?;
    let mut tx = crate::sql::own_transaction(registry).await?;
    crate::sql::delete_tx(&claims, &mut tx).await?;
    crate::sql::delete_tx(&hosts, &mut tx).await?;
    crate::sql::update_tx(&runs, &mut tx).await?;
    if crate::sql::delete_tx(&row, &mut tx).await? == 0 {
        tx.rollback().await?;
        return Err(TenancyError::Validation(format!(
            "no Org row deleted for id {id} — race condition?"
        )));
    }
    tx.commit().await?;
    super::invalidate_host_cache();
    super::invalidate_org_cache();
    Ok(())
}

/// Never `DROP SCHEMA … CASCADE` a reserved schema or one another tenant
/// still uses: older rows may share one. The checked name is
/// what the drop takes.
async fn refuse_shared_schema(
    registry: &crate::sql::Pool,
    schema: &str,
    org_id: i64,
) -> Result<SchemaName, TenancyError> {
    let checked = SchemaName::existing(schema).map_err(|e| match e {
        TenancyError::Validation(why) => {
            TenancyError::Validation(format!("refusing to drop schema `{schema}`: {why}"))
        }
        other => other,
    })?;
    if super::org_host::schema_claimed(registry, schema, Some(org_id)).await? {
        return Err(TenancyError::Validation(format!(
            "refusing to drop schema `{schema}` — another tenant uses it too"
        )));
    }
    let outside = outside_dependents(registry, schema).await?;
    if outside.is_empty() {
        return Ok(checked);
    }
    let mut extensions: Vec<String> = Vec::new();
    for (_, _, ext, relocatable) in &outside {
        let Some(ext) = ext else { continue };
        let advice = if *relocatable == Some(true) {
            format!("move extension {ext} with `ALTER EXTENSION {ext} SET SCHEMA public`")
        } else {
            format!("extension {ext} cannot move: drop it and reinstall it in another schema")
        };
        if !extensions.contains(&advice) {
            extensions.push(advice);
        }
    }
    let listed: Vec<String> = outside
        .iter()
        .map(|(dep, uses, _, _)| format!("{dep} (uses {uses})"))
        .collect();
    let mut msg = format!(
        "refusing to drop schema `{schema}` — the CASCADE would drop objects outside it: {}; \
         drop or move them first",
        listed.join(", ")
    );
    for advice in extensions {
        msg.push_str("; ");
        msg.push_str(&advice);
    }
    Err(TenancyError::Validation(msg))
}

/// Objects outside `$1` that `DROP SCHEMA $1 CASCADE` would drop, each with
/// the object inside it uses and that object's extension, if any.
/// Namespaces compare by OID: catalog names come back quoted (`"a-b"`).
#[cfg(feature = "postgres")]
const OUTSIDE_DEPENDENTS: &str = "WITH RECURSIVE target AS ( \
        SELECT n.oid FROM pg_namespace n WHERE n.nspname = $1::text \
    ), dropped(classid, objid, objsubid, pclassid, pobjid, psubid) AS ( \
        SELECT 'pg_namespace'::regclass::oid, t.oid, 0, 0::oid, 0::oid, 0 FROM target t \
      UNION \
        SELECT d.classid, d.objid, d.objsubid, d.refclassid, d.refobjid, d.refobjsubid \
          FROM pg_depend d JOIN dropped p ON d.refclassid = p.classid \
           AND d.refobjid = p.objid AND (p.objsubid = 0 OR d.refobjsubid = p.objsubid) \
         WHERE d.deptype IN ('n', 'a', 'i', 'e') \
    ), placed AS ( \
        SELECT x.*, COALESCE(to_regnamespace(i.schema)::oid, (SELECT c.relnamespace \
            FROM pg_class c WHERE c.oid = CASE x.classid \
              WHEN 'pg_rewrite'::regclass THEN (SELECT ev_class FROM pg_rewrite WHERE oid = x.objid) \
              WHEN 'pg_attrdef'::regclass THEN (SELECT adrelid FROM pg_attrdef WHERE oid = x.objid) \
              WHEN 'pg_trigger'::regclass THEN (SELECT tgrelid FROM pg_trigger WHERE oid = x.objid) \
              WHEN 'pg_policy'::regclass THEN (SELECT polrelid FROM pg_policy WHERE oid = x.objid) \
            END)) AS nsp \
          FROM dropped x, LATERAL pg_identify_object(x.classid, x.objid, x.objsubid) i \
    ) \
    SELECT DISTINCT pg_describe_object(o.classid, o.objid, o.objsubid), \
           pg_describe_object(o.pclassid, o.pobjid, o.psubid), e.extname::text, e.extrelocatable \
      FROM placed o \
      JOIN placed p ON p.classid = o.pclassid AND p.objid = o.pobjid \
       AND p.objsubid IN (0, o.psubid) \
      LEFT JOIN pg_depend m ON m.classid = o.pclassid AND m.objid = o.pobjid AND m.deptype = 'e' \
      LEFT JOIN pg_extension e ON e.oid = m.refobjid \
     CROSS JOIN target t \
     WHERE o.nsp NOT IN (t.oid, 'pg_toast'::regnamespace) AND (p.nsp IS NULL OR p.nsp = t.oid) \
     ORDER BY 1, 2";

/// Catalog query: schema mode is Postgres-only.
async fn outside_dependents(
    registry: &crate::sql::Pool,
    schema: &str,
) -> Result<Vec<(String, String, Option<String>, Option<bool>)>, TenancyError> {
    #[allow(unreachable_patterns)]
    match registry {
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(pg) => Ok(crate::sql::sqlx::query_as(OUTSIDE_DEPENDENTS)
            .bind(schema)
            .fetch_all(pg)
            .await?),
        _ => {
            let _ = schema;
            Err(TenancyError::Validation(
                "schema mode needs a Postgres registry".into(),
            ))
        }
    }
}

/// Same Postgres database: host (case-insensitive), port and name.
/// Text-level, so `localhost` and `127.0.0.1` differ; the session check covers that.
#[cfg(feature = "postgres")]
fn same_pg_database(
    a: &crate::sql::sqlx::postgres::PgConnectOptions,
    b: &crate::sql::sqlx::postgres::PgConnectOptions,
) -> bool {
    use crate::sql::pg_dial_host;
    pg_dial_host(a).eq_ignore_ascii_case(&pg_dial_host(b))
        && a.get_port() == b.get_port()
        && a.get_database() == b.get_database()
}

#[cfg(feature = "postgres")]
/// `url` is `org`'s resolved URL. The error names the stored reference:
/// a resolved secret need not look like a URL, so `redact` cannot mask it.
fn parse_pg_url(
    org: &Org,
    url: &str,
) -> Result<crate::sql::sqlx::postgres::PgConnectOptions, TenancyError> {
    use std::str::FromStr;
    crate::sql::sqlx::postgres::PgConnectOptions::from_str(url).map_err(|_| {
        TenancyError::Validation(format!(
            "cannot parse tenant `{}`'s database URL ({})",
            org.slug,
            super::secrets::shown_reference(org.database_url.as_deref().unwrap_or_default())
        ))
    })
}

/// An early, friendly refusal when the URL names the registry pool's database.
#[cfg(feature = "postgres")]
fn refuse_registry_database<DB: TenantDb>(
    pools: &TenantPools<DB>,
    tenant: &crate::sql::sqlx::postgres::PgConnectOptions,
) -> Result<(), TenancyError> {
    let Some(pg) = (pools as &dyn std::any::Any).downcast_ref::<TenantPools<sqlx::Postgres>>()
    else {
        return Ok(());
    };
    let Some(registry) = pg.registry().as_postgres() else {
        return Ok(());
    };
    if same_pg_database(tenant, &registry.connect_options()) {
        return Err(TenancyError::Validation(
            "refusing to drop this tenant's database — it is the registry's own".into(),
        ));
    }
    Ok(())
}

/// Another Postgres database-mode tenant points at the same database. An idle
/// one holds no session, so only the registry rows can tell.
#[cfg(feature = "postgres")]
async fn database_claimed<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org_id: i64,
    tenant: &crate::sql::sqlx::postgres::PgConnectOptions,
) -> Result<Option<String>, TenancyError> {
    let others: Vec<Org> = Org::objects()
        .where_(Org::storage_mode.eq(StorageMode::Database))
        .where_(Org::backend_kind.eq_any_spelling(BackendKind::Postgres))
        .fetch(registry)
        .await?;
    for other in others
        .iter()
        .filter(|o| o.id.get().copied() != Some(org_id))
    {
        // An unresolvable or unparsable URL may well be this database.
        let Some(url) = other_login(&pools.tenant_urls(), other).await? else {
            continue;
        };
        if same_pg_database(tenant, &parse_pg_url(other, url.url())?) {
            return Ok(Some(other.slug.clone()));
        }
    }
    Ok(None)
}

/// An admin connection to the server holding a tenant database about to be
/// dropped. Built and checked before the org is touched.
#[cfg(feature = "postgres")]
struct PgDropTarget {
    admin: crate::sql::Pool,
    database: crate::sql::server::BroughtDatabase,
    /// The `application_name` this tenant's pools connect with.
    tag: String,
}

#[cfg(feature = "postgres")]
impl PgDropTarget {
    async fn connect(
        url: &str,
        opts: &crate::sql::sqlx::postgres::PgConnectOptions,
        tag: String,
    ) -> Result<Self, TenancyError> {
        let dbname = opts.get_database().ok_or_else(|| {
            TenancyError::Validation(
                "the tenant's database URL names no database — nothing to drop".into(),
            )
        })?;
        let database =
            crate::sql::server::BroughtDatabase::new(dbname, crate::sql::DialectKind::Postgres)
                .map_err(|e| {
                    TenancyError::Validation(format!(
                        "refusing to drop this tenant's database — {e}"
                    ))
                })?;
        // `DROP DATABASE` cannot run from inside the database being
        // dropped, so this connects to `postgres` on the same server.
        let admin = crate::sql::Pool::connect_admin(url, None, BROUGHT_CONNECT_TIMEOUT)
            .await
            .map_err(|d| {
                TenancyError::Validation(format!(
                    "refusing to drop this tenant's database — {}",
                    d.summary()
                ))
            })?;
        Ok(Self {
            admin,
            database,
            tag,
        })
    }

    fn in_use(&self) -> TenancyError {
        TenancyError::Validation(format!(
            "database `{}` has sessions this tenant's pools did not open \
             (another tenant, the registry or an operator); close them and purge again",
            self.database.as_str()
        ))
    }

    /// Refuse while any session not tagged as this tenant is open. Not an
    /// autovacuum worker: the drop ends that one itself.
    async fn refuse_foreign_sessions(&self) -> Result<(), TenancyError> {
        let open = super::server_admin::sessions_in(&self.admin, self.database.as_str(), &self.tag)
            .await?;
        if open.foreign > 0 {
            return Err(self.in_use());
        }
        Ok(())
    }

    /// Refuse new sessions, end this tenant's own on any pod, then drop: no
    /// pod can reconnect in between.
    async fn drop(&self) -> Result<(), TenancyError> {
        super::server_admin::drop_closed(
            &self.admin,
            &self.database,
            &self.tag,
            ForeignKeys::Checked,
        )
        .await
        .map_err(|e| self.refusal(e))
    }

    fn refusal(&self, e: super::server_admin::ClosedDropError) -> TenancyError {
        use super::server_admin::ClosedDropError;
        let db = self.database.as_str();
        match e {
            ClosedDropError::Foreign => self.in_use(),
            ClosedDropError::Locked => TenancyError::InUse {
                what: format!("database `{db}`"),
            },
            ClosedDropError::Busy => TenancyError::Validation(format!(
                "database `{db}` still had this tenant's sessions after they were ended; \
                 purge again"
            )),
            ClosedDropError::Db(e) => e.into(),
            ClosedDropError::LeftClosed { cause, reopen } => TenancyError::Validation(format!(
                "{}; letting new sessions in again also failed ({reopen}), so database `{db}` \
                 refuses connections until the purge is run again",
                self.refusal(*cause)
            )),
        }
    }
}

#[cfg(any(feature = "mysql", feature = "sqlite"))]
impl BroughtDrop {
    async fn drop(&self, fks: ForeignKeys) -> Result<(), TenancyError> {
        #[cfg(not(feature = "mysql"))]
        let _ = fks;
        match self {
            #[cfg(feature = "mysql")]
            Self::Server { pool, database } => {
                let sql = database.drop_sql(pool.dialect());
                super::server_admin::execute_bounded(pool, &sql, fks)
                    .await
                    .map_err(|e| {
                        TenancyError::of_drop(e, || format!("database `{}`", database.as_str()))
                    })
            }
            #[cfg(feature = "sqlite")]
            Self::File(path) => super::server_admin::drop_sqlite_file(path)
                .await
                .map_err(Into::into),
        }
    }
}

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use super::*;

    /// A reference that resolves to a bare secret is named, never echoed.
    #[test]
    fn an_unparsable_url_names_the_reference_not_the_secret() {
        let org = crate::testkit::org_with(|o| {
            o.slug = "acme".into();
            o.database_url = Some("env://ACME_DB".into());
        });
        let err = parse_pg_url(&org, "hunter2-leak").unwrap_err().to_string();
        assert!(!err.contains("hunter2"), "{err}");
        assert!(
            err.contains("env://ACME_DB") && err.contains("acme"),
            "{err}"
        );
    }
}

#[cfg(all(test, feature = "sessions"))]
mod forget_tests {
    use super::*;
    use crate::cache::{BoxedCache, InMemoryCache};

    /// The purge deletes the tenant's scoped keys (sessions, flag overrides)
    /// and its locks; the tenant reusing the slug keeps its own.
    #[tokio::test]
    async fn forget_in_deletes_the_tenants_keys_and_locks_only() {
        use crate::core::tenant::TenantSlug;
        let cache: BoxedCache = std::sync::Arc::new(InMemoryCache::new());
        let (old, heir) = (TenantSlug::new(1, "acme"), TenantSlug::new(2, "acme"));
        for t in [&old, &heir] {
            let sid = crate::auth::session_store::SessionStore::new(cache.clone())
                .for_tenant(t)
                .save(&crate::auth::session_store::Session::new())
                .await
                .unwrap();
            assert!(!sid.is_empty());
            crate::cache::feature_flags::FeatureFlags::new(cache.clone())
                .for_tenant(t)
                .enable_for_user("beta", "5")
                .await
                .unwrap();
            let lock = crate::cache::CacheScope::for_tenant(cache.clone(), t).locks();
            let held = lock
                .try_acquire("job", std::time::Duration::from_secs(60))
                .await;
            assert!(held.is_some());
        }
        forget_in(&cache, &old).await.unwrap();
        let lock = |t| crate::cache::CacheScope::for_tenant(cache.clone(), t).locks();
        assert!(
            lock(&old)
                .try_acquire("job", std::time::Duration::from_secs(1))
                .await
                .is_some(),
            "the purged tenant's lock survived"
        );
        assert!(lock(&heir)
            .try_acquire("job", std::time::Duration::from_secs(1))
            .await
            .is_none());
        let flags = |t| crate::cache::feature_flags::FeatureFlags::new(cache.clone()).for_tenant(t);
        assert!(!flags(&old).is_enabled_for("beta", "5").await);
        assert!(flags(&heir).is_enabled_for("beta", "5").await);
    }
}
