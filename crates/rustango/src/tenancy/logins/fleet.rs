//! What `ensure-tenant-roles` does to a database tenant's login: check,
//! ensure, adopt and rotate it through its saved server's admin. One path
//! for every server backend; SQLite tenants are files.

use crate::core::tenant::{BackendKind, Org};
use crate::core::Column as _;
use crate::sql::server::{DbIdent, Login, LoginName, LoginScope};
use crate::sql::{FetcherPool as _, Pool, UpdaterPool as _};
use crate::tenancy::db_server::TenantDatabase;
use crate::tenancy::operation::{OpReporter, OperationObserver, OperationStep as Step};
use crate::tenancy::provision_store::{self as store, RunKind, RunText};
use crate::tenancy::{TenancyError, TenantDb, TenantPools};

use super::admin::{DropData, Fleet, Grantor, LoginAdmin, LoginReport, OwnLogin, ProbeAt};
use super::auth::{AuthSource, LoginSupport};
use super::{
    GrantPlan, LoginError, LoginGeneration, Migrates, PoolLogin, TenantAuth, TenantLogin, TenantUrl,
};

/// What one tenant's login is, as `ensure-tenant-roles` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Status {
    /// Its own login, holding and reaching only its plan.
    Isolated { login: String },
    /// Its own login, with what is beyond or missing from its plan.
    Drift { login: String, report: LoginReport },
    /// A login the operator chose: never changed by rustango.
    Shared { user: Option<String> },
    /// A login made before 0.96, with a random stored password.
    Stored { login: String },
    /// Schema mode with roles off: the registry login.
    Registry,
    File,
}

impl Status {
    /// Whether `--check` passes it: nothing else reaches the tenant's data.
    pub(crate) fn isolated(&self) -> bool {
        matches!(self, Self::Isolated { .. } | Self::File)
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Isolated { login } => write!(f, "own login `{login}`: isolated"),
            Self::Drift { login, report } => {
                write!(f, "own login `{login}`:")?;
                let held = |h: &[crate::sql::logins::Held]| {
                    h.iter().map(|h| h.text()).collect::<Vec<_>>().join(", ")
                };
                if !report.extra.is_empty() {
                    write!(f, " holds beyond its plan ({})", held(&report.extra))?;
                }
                if !report.missing.is_empty() {
                    write!(f, " lacks {}", report.missing.join(", "))?;
                }
                if !report.reach.is_empty() {
                    write!(f, " reachable through {}", held(&report.reach))?;
                }
                Ok(())
            }
            Self::Shared { user: Some(u) } => {
                write!(f, "shared login `{u}` (operator choice; `--adopt` moves it)")
            }
            Self::Shared { user: None } => f.write_str("shared login (operator choice)"),
            Self::Stored { login } => {
                write!(f, "stored login `{login}` (made before 0.96; `--adopt` moves it)")
            }
            Self::Registry => f.write_str("registry login (schema_tenant_roles off)"),
            Self::File => f.write_str("file isolation"),
        }
    }
}

/// A database tenant's login as parsed once from its URL and record.
struct DbTenant {
    auth: TenantAuth,
    /// The URL as resolved, a derived login's password filled in; `None`
    /// for one the strict parser refuses, which logs in as written.
    url: Option<TenantUrl>,
    /// The database and server the URL names.
    scope: Option<LoginScope>,
    login: Option<TenantLogin>,
}

impl DbTenant {
    fn status(&self) -> Status {
        match &self.auth {
            TenantAuth::Stored { login } => Status::Stored {
                login: login.as_str().to_owned(),
            },
            TenantAuth::Shared { user } => Status::Shared { user: user.clone() },
            TenantAuth::Registry => Status::Registry,
            _ => Status::File,
        }
    }
}

/// `org`'s login, parsed once.
async fn database_tenant<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
) -> Result<DbTenant, TenancyError> {
    let file = || DbTenant {
        auth: TenantAuth::File,
        url: None,
        scope: None,
        login: None,
    };
    let pool_login = pools.pool_login(org).await?;
    if let PoolLogin::File(_) = pool_login {
        return Ok(file());
    }
    let Ok(url) = TenantUrl::new(pool_login.url().to_owned()) else {
        return Ok(DbTenant {
            auth: TenantAuth::Shared { user: None },
            url: None,
            scope: None,
            login: None,
        });
    };
    let backend = BackendKind::of_url(url.expose()).map_or(crate::sql::DialectKind::Postgres, |b| {
        b.dialect().kind()
    });
    let record = TenantDatabase::of_org(&pools.registry_pool(), org).await?;
    let stored = record
        .and_then(|r| r.login_name)
        .and_then(|n| LoginName::new(n).ok());
    let generation = LoginGeneration::of(org)?;
    let source = AuthSource::Database {
        url: &url,
        from_template: org.database_url.is_none(),
        stored_login: stored.as_ref(),
        backend,
    };
    let deriver = || pools.login_deriver();
    let auth = TenantAuth::parse(&org.slug, source, LoginSupport::Logins, &deriver, generation)?;
    let scope = match (url.server(), url.database()) {
        (Some(server), Some(db)) => DbIdent::new(&db, backend)
            .ok()
            .map(|db| LoginScope::database(server, db)),
        _ => None,
    };
    let login = match &auth {
        TenantAuth::Derived(scope) => Some(pools.login_deriver()?.login_for(scope, generation)),
        _ => None,
    };
    Ok(DbTenant {
        auth,
        url: Some(url),
        scope,
        login,
    })
}

/// The plan of a tenant on its own derived login. Its siblings' grants are
/// not planned here yet, so a tenant with siblings is refused.
fn database_plan(slug: &str, scope: &LoginScope) -> Result<GrantPlan, LoginError> {
    if let Some(db) = scope.db() {
        let siblings = crate::tenancy::siblings::per_tenant_siblings(db.as_str());
        let shared = crate::sql::schema_alias::schema_alias_rule()
            .is_some_and(|r| r.shared().next().is_some());
        if !siblings.is_empty() || shared {
            return Err(LoginError::HasSiblings {
                slug: slug.to_owned(),
            });
        }
    }
    let auth = TenantAuth::Derived(scope.clone());
    Ok(GrantPlan::for_tenant(&auth, &[], &[], Migrates::TenantLogin)
        .expect("a derived login has a plan"))
}

/// Every other database tenant's scope on the same server: the grants
/// `ensure` takes back. Refuses another tenant on this one's database.
async fn others<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    scope: &LoginScope,
) -> Result<Vec<LoginScope>, TenancyError> {
    let orgs: Vec<Org> = Org::objects()
        .where_(Org::storage_mode.eq(crate::core::tenant::StorageMode::Database))
        .fetch(&pools.registry_pool())
        .await?;
    let mut out = Vec::new();
    for other in orgs.iter().filter(|o| o.slug != org.slug) {
        // One unreadable tenant never stops another's set-up.
        let Ok(t) = database_tenant(pools, other).await else {
            continue;
        };
        let Some(theirs) = t.scope else { continue };
        if &theirs == scope {
            return Err(LoginError::ScopeShared {
                slug: org.slug.clone(),
                other: other.slug.clone(),
            }
            .into());
        }
        if theirs.server() == scope.server() {
            out.push(theirs);
        }
    }
    Ok(out)
}

/// The fleet `ensure` revokes on: the other tenants' databases.
fn fleet(plan: &GrantPlan, others: Vec<LoginScope>) -> Fleet {
    Fleet::new(
        plan,
        others
            .into_iter()
            .map(crate::sql::logins::GrantTarget::Own),
    )
}

/// `org`'s login admin; closed by the caller.
async fn admin_for<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    t: &DbTenant,
) -> Result<LoginAdmin, TenancyError> {
    let url = t.url.as_ref().map(TenantUrl::expose);
    LoginAdmin::for_tenant(&pools.registry_pool(), org, &t.auth, url).await
}

/// Check database tenant `org`'s login, read-only.
///
/// # Errors
/// Refusals of its URL, a missing admin for its own login, or a failed read.
pub(crate) async fn check<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
) -> Result<Status, TenancyError> {
    let t = database_tenant(pools, org).await?;
    let (TenantAuth::Derived(scope), Some(login), Some(url)) = (&t.auth, &t.login, &t.url) else {
        return Ok(t.status());
    };
    let plan = database_plan(&org.slug, scope)?;
    let admin = admin_for(pools, org, &t).await?;
    let done = admin.check(login, &plan, ProbeAt::Url(url)).await;
    admin.close().await;
    Ok(status_of(login, done?))
}

fn status_of(login: &TenantLogin, report: LoginReport) -> Status {
    let login = login.name().to_owned();
    if report.isolated() {
        Status::Isolated { login }
    } else {
        Status::Drift { login, report }
    }
}

/// Create or bring database tenant `org`'s own login to its plan; any
/// other login is left as it is.
///
/// # Errors
/// As [`LoginAdmin::ensure`], [`LoginError::ScopeShared`], or a missing admin.
pub(crate) async fn ensure<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
) -> Result<Status, TenancyError> {
    let t = database_tenant(pools, org).await?;
    let (TenantAuth::Derived(scope), Some(login), Some(url)) = (&t.auth, &t.login, &t.url) else {
        return Ok(t.status());
    };
    let plan = database_plan(&org.slug, scope)?;
    let fleet = fleet(&plan, others(pools, org, scope).await?);
    let admin = admin_for(pools, org, &t).await?;
    let done = admin
        .ensure(login, &plan, Grantor::Admin, ProbeAt::Url(url), &fleet)
        .await;
    admin.close().await;
    let ensured = done?;
    pools.invalidate(&org.slug).await;
    Ok(status_of(login, ensured.report))
}

/// Give database tenant `org`'s own login its current derived password
/// (fleet secret rotation); MySQL keeps the old one until `discard_old`.
/// `None` for a tenant without one.
///
/// # Errors
/// [`LoginError::NotEnsured`] for a missing login, or a failed step.
pub(crate) async fn rotate<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
) -> Result<Option<super::admin::Rotated>, TenancyError> {
    let t = database_tenant(pools, org).await?;
    let Some(login) = &t.login else {
        return Ok(None);
    };
    let admin = admin_for(pools, org, &t).await?;
    let done = admin.rotate(login).await;
    admin.close().await;
    Ok(Some(done?))
}

/// Forget the password `rotate` kept. Refused while the previous secret
/// is set: pods still on it would lose their connections.
///
/// # Errors
/// [`LoginError::PreviousSecretSet`], or a failed step.
pub(crate) async fn discard_old<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
) -> Result<Option<super::admin::Discarded>, TenancyError> {
    let t = database_tenant(pools, org).await?;
    let Some(login) = &t.login else {
        return Ok(None);
    };
    refuse_previous(login)?;
    let admin = admin_for(pools, org, &t).await?;
    let done = admin.discard_old(login.login()).await;
    admin.close().await;
    Ok(Some(done?))
}

/// `--discard-old` waits for the previous secret to be unset everywhere.
pub(crate) fn refuse_previous(login: &TenantLogin) -> Result<(), LoginError> {
    match login.previous() {
        Some(_) => Err(LoginError::PreviousSecretSet),
        None => Ok(()),
    }
}

/// Bump database tenant `org`'s `login_generation`: a new password for its
/// login alone. The URL keeps a password only where it held one.
///
/// # Errors
/// [`LoginError::GenerationExhausted`], [`LoginError::UrlIsReference`] for
/// a reference holding a password, or a failed step.
pub(crate) async fn rotate_generation<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    observer: Option<&dyn OperationObserver>,
) -> Result<(), TenancyError> {
    let t = database_tenant(pools, org).await?;
    let (TenantAuth::Derived(scope), Some(old)) = (&t.auth, &t.login) else {
        return Err(LoginError::NotDerived {
            slug: org.slug.clone(),
        }
        .into());
    };
    let generation = LoginGeneration::of(org)?;
    let next = generation.next(org)?;
    let new = pools.login_deriver()?.login_for(scope, next);
    let url = match &org.database_url {
        Some(raw) => rewritten_url(pools, org, raw, &new).await?,
        None => None,
    };
    let admin = admin_for(pools, org, &t).await?;
    let done = bump(pools, org, &admin, (old, &new, next), url, observer).await;
    admin.close().await;
    done
}

/// The stored URL after a generation bump: its derived password replaced,
/// never dropped, so a pod on the old binary keeps working. `None` when it
/// holds no password.
async fn rewritten_url<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    raw: &str,
    new: &TenantLogin,
) -> Result<Option<(String, String)>, TenancyError> {
    let resolved = pools.resolve_secret(raw).await?;
    let url = TenantUrl::new(resolved.clone())?;
    if url.password().is_none() {
        return Ok(None);
    }
    if !(raw == resolved || raw.starts_with("enc:")) {
        return Err(LoginError::UrlIsReference {
            slug: org.slug.clone(),
        }
        .into());
    }
    let next = url.with_login(new);
    let sealed = crate::tenancy::secrets::stored_form(next.expose(), next.expose(), pools.secrets())
        .await
        .map_err(TenancyError::Validation)?;
    Ok(Some((raw.to_owned(), sealed)))
}

/// Alter the password, store the new generation (and URL) only while the
/// row still holds the old, then let pods move and drop the old password.
pub(crate) async fn bump<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    admin: &LoginAdmin,
    logins: (&TenantLogin, &TenantLogin, LoginGeneration),
    url: Option<(String, String)>,
    observer: Option<&dyn OperationObserver>,
) -> Result<(), TenancyError> {
    let registry = pools.registry_pool();
    let run = store::open_operation_run(&registry, RunKind::RotateLogin, org, Some("cli")).await?;
    let rep = OpReporter::new(observer).persisting(&registry, run.id.require()?, &org.slug);
    let done = bump_reported(pools, org, admin, logins, url, &rep).await;
    rep.finish(done.as_ref().err()).await;
    done
}

async fn bump_reported<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    admin: &LoginAdmin,
    (old, new, next): (&TenantLogin, &TenantLogin, LoginGeneration),
    url: Option<(String, String)>,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    let registry = pools.registry_pool();
    // `LoginGeneration` never passes the column's range.
    let next = i32::try_from(next.get()).unwrap_or(i32::MAX);
    rep.started(Step::AlterPassword).await;
    if let Err(e) = admin.rotate(new).await {
        return rep.fail(Step::AlterPassword, e.into()).await;
    }
    rep.ok(Step::AlterPassword).await;

    rep.started(Step::StoreGeneration).await;
    let id = org.id.require()?;
    let rows = Org::objects()
        .where_(Org::id.eq(id))
        .where_(Org::login_generation.eq(org.login_generation));
    let stored = match url {
        Some((expected, url)) => {
            rows.where_(Org::database_url.eq(Some(expected)))
                .update()
                .set("login_generation", next)
                .set("database_url", Some(url))
                .execute(&registry)
                .await
        }
        None => {
            rows.update()
                .set("login_generation", next)
                .execute(&registry)
                .await
        }
    };
    if !matches!(stored, Ok(1)) {
        // The login is back on the stored generation's password.
        let _ = admin.rotate(old).await;
        let e = match stored {
            Err(e) => e.into(),
            Ok(_) => TenancyError::Validation(format!(
                "tenant `{}` changed meanwhile, so its new login generation was not stored; \
                 run it again",
                org.slug
            )),
        };
        return rep.fail(Step::StoreGeneration, e).await;
    }
    crate::tenancy::invalidate_org_cache();
    pools.invalidate(&org.slug).await;
    rep.ok(Step::StoreGeneration).await;

    rep.started(Step::DiscardOldPassword).await;
    // Pods on the old generation keep the kept password until they move.
    tokio::time::sleep(crate::tenancy::resolver::org_change_settles_within()).await;
    match admin.discard_old(new.login()).await {
        Ok(_) => rep.ok(Step::DiscardOldPassword).await,
        Err(e) => return rep.fail(Step::DiscardOldPassword, e.into()).await,
    }
    Ok(())
}

/// Move database tenant `org` from a shared or stored login to its own
/// derived one, without downtime: the old login keeps working until every
/// pod has switched. Rebuilds objects that run as another login and hands
/// the old login's objects over after the switch.
///
/// # Errors
/// Each refusal before anything changes ([`LoginError::UrlIsReference`],
/// [`LoginError::FromTemplate`], [`LoginError::ScopeShared`],
/// [`LoginError::UntrustedFunctionCreators`], …), then the failed step.
pub(crate) async fn adopt<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    observer: Option<&dyn OperationObserver>,
) -> Result<Vec<String>, TenancyError> {
    let registry = pools.registry_pool();
    let run = store::open_operation_run(&registry, RunKind::AdoptLogin, org, Some("cli")).await?;
    let rep = OpReporter::new(observer).persisting(&registry, run.id.require()?, &org.slug);
    let done = adopt_reported(pools, org, &rep).await;
    rep.finish(done.as_ref().err()).await;
    done
}

/// What adopt checked before changing anything.
struct Adoption {
    t: DbTenant,
    raw: String,
    url: TenantUrl,
    scope: LoginScope,
    login: TenantLogin,
    old: Option<Login>,
    plan: GrantPlan,
    fleet: Fleet,
}

async fn adoption<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
) -> Result<Adoption, TenancyError> {
    let slug = org.slug.clone();
    let t = database_tenant(pools, org).await?;
    let old = match &t.auth {
        TenantAuth::Stored { login } => Some(Login::new(login.clone())),
        TenantAuth::Shared { user } => user.as_deref().and_then(|u| LoginName::new(u).ok()).map(Login::new),
        TenantAuth::Derived(_) => return Err(LoginError::AlreadyDerived { slug }.into()),
        _ => return Err(LoginError::FileOnly.into()),
    };
    let raw = org
        .database_url
        .clone()
        .ok_or_else(|| LoginError::FromTemplate { slug: slug.clone() })?;
    let (Some(url), Some(scope)) = (t.url.clone(), t.scope.clone()) else {
        return Err(LoginError::BadUrl(super::UrlProblem::NoHost).into());
    };
    if !(raw == url.expose() || raw.starts_with("enc:")) {
        return Err(LoginError::UrlIsReference { slug }.into());
    }
    let plan = database_plan(&slug, &scope)?;
    let fleet = fleet(&plan, others(pools, org, &scope).await?);
    let login = pools
        .login_deriver()?
        .login_for(&scope, LoginGeneration::of(org)?);
    Ok(Adoption {
        t,
        raw,
        url,
        scope,
        login,
        old,
        plan,
        fleet,
    })
}

async fn adopt_reported<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    rep: &OpReporter<'_>,
) -> Result<Vec<String>, TenancyError> {
    rep.started(Step::Check).await;
    let a = match adoption(pools, org).await {
        Ok(a) => a,
        Err(e) => return rep.fail(Step::Check, e).await,
    };
    let admin = match admin_for(pools, org, &a.t).await {
        Ok(admin) => admin,
        Err(e) => return rep.fail(Step::Check, e).await,
    };
    let done = adopt_with(pools, org, &a, &admin, rep).await;
    admin.close().await;
    done
}

async fn adopt_with<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    a: &Adoption,
    admin: &LoginAdmin,
    rep: &OpReporter<'_>,
) -> Result<Vec<String>, TenancyError> {
    let db = a.scope.db().expect("a database scope").clone();
    let keep = [a.login.login().clone()];
    // Read and refused (untrusted creators) before anything changes.
    let definers = match admin.definer_plan(&db, &keep).await {
        Ok(d) => d,
        Err(e) => return rep.fail(Step::Check, e.into()).await,
    };
    rep.ok(Step::Check).await;

    rep.started(Step::EnsureLogin).await;
    if let Err(e) = ensure_beside(admin, a).await {
        return rep.fail(Step::EnsureLogin, e.into()).await;
    }
    rep.ok(Step::EnsureLogin).await;

    rep.started(Step::RebuildDefiners).await;
    for d in &definers {
        rep.done(
            Step::RebuildDefiners,
            RunText::definer_source(&d.name, &d.rebuild.original),
        )
        .await;
    }
    if !definers.is_empty() {
        let session = match Pool::connect_diagnosed(
            a.url.with_login(&a.login).expose(),
            std::time::Duration::from_secs(10),
        )
        .await
        {
            Ok(p) => p,
            Err(d) => {
                let e = LoginError::ProbeFailed {
                    login: a.login.login().name().clone(),
                    fault: d.fault,
                };
                return rep.fail(Step::RebuildDefiners, e.into()).await;
            }
        };
        let rebuilt = admin.rebuild_definers(&session, &db, &keep, &definers).await;
        session.close().await;
        if let Err(e) = rebuilt {
            return rep.fail(Step::RebuildDefiners, e.into()).await;
        }
    }
    rep.ok(Step::RebuildDefiners).await;

    rep.started(Step::SwitchLogin).await;
    if let Err(e) = switch(pools, org, a).await {
        return rep.fail(Step::SwitchLogin, e).await;
    }
    rep.ok(Step::SwitchLogin).await;

    rep.started(Step::Settle).await;
    tokio::time::sleep(crate::tenancy::resolver::org_change_settles_within()).await;
    rep.ok(Step::Settle).await;

    rep.started(Step::HandOver).await;
    let moved = match hand_over(admin, a, &db).await {
        Ok(m) => m,
        Err(e) => return rep.fail(Step::HandOver, e.into()).await,
    };
    rep.ok(Step::HandOver).await;
    Ok(moved)
}

/// Ensure the new login while the admin acts for the old one, so it may
/// grant on the old login's objects.
async fn ensure_beside(admin: &LoginAdmin, a: &Adoption) -> Result<(), LoginError> {
    let mut revokes = Vec::new();
    let done = async {
        if let Some(old) = &a.old {
            revokes.extend(admin.act_for(old, true).await?);
        }
        admin
            .ensure(
                &a.login,
                &a.plan,
                Grantor::Admin,
                ProbeAt::Url(&a.url),
                &a.fleet,
            )
            .await?;
        admin.bridge(a.login.login(), &a.plan).await?;
        let report = admin.check(&a.login, &a.plan, ProbeAt::Url(&a.url)).await?;
        if !report.missing.is_empty() {
            return Err(LoginError::MissingRights {
                login: a.login.login().name().clone(),
                missing: report.missing,
                fix_sql: Vec::new(),
            });
        }
        Ok(())
    }
    .await;
    let left = admin.stop_acting(revokes).await;
    done?;
    if left.is_empty() {
        Ok(())
    } else {
        Err(LoginError::Step {
            step: super::LoginStep::Revoke,
            code: None,
        })
    }
}

/// The URL on the derived login, and for a stored login its record, in one
/// write that holds only while both are unchanged. Its password is written
/// sealed, for pods still on an older binary.
async fn switch<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    a: &Adoption,
) -> Result<(), TenancyError> {
    let next = a.url.with_login(&a.login);
    let sealed = crate::tenancy::secrets::stored_form(next.expose(), next.expose(), pools.secrets())
        .await
        .map_err(TenancyError::Validation)?;
    let registry = pools.registry_pool();
    let (id, raw, slug) = (org.id.require()?, a.raw.clone(), org.slug.clone());
    let stored = match &a.t.auth {
        TenantAuth::Stored { login } => Some(login.as_str().to_owned()),
        _ => None,
    };
    let derived = a.login.name().to_owned();
    let pool = registry.clone();
    let switched = crate::sql::atomic(&registry, move |_| {
        Box::pin(async move {
            let n = Org::objects()
                .where_(Org::id.eq(id))
                .where_(Org::database_url.eq(Some(raw)))
                .update()
                .set("database_url", Some(sealed))
                .execute(&pool)
                .await?;
            if n != 1 {
                return Ok(false);
            }
            if let Some(old) = stored {
                let m = TenantDatabase::objects()
                    .where_(TenantDatabase::org_slug.eq(slug))
                    .where_(TenantDatabase::login_name.eq(Some(old)))
                    .update()
                    .set("login_name", Some(derived))
                    .execute(&pool)
                    .await?;
                if m != 1 {
                    // The URL write goes back with it.
                    return Err(crate::sql::ExecError::AtomicAborted);
                }
            }
            Ok(true)
        })
    })
    .await;
    match switched {
        Ok(true) => {}
        Ok(false) | Err(crate::sql::ExecError::AtomicAborted) => {
            return Err(TenancyError::Validation(format!(
                "tenant `{}`'s URL or database record changed meanwhile, so it was not switched; \
                 run the adopt again",
                org.slug
            )))
        }
        Err(e) => return Err(e.into()),
    }
    crate::tenancy::invalidate_org_cache();
    pools.invalidate(&org.slug).await;
    Ok(())
}

/// After every pod switched: the old login's objects to the new one, its
/// grants on the tenant back, and a stored login dropped. A shared login
/// keeps everything it has elsewhere.
async fn hand_over(admin: &LoginAdmin, a: &Adoption, db: &DbIdent) -> Result<Vec<String>, LoginError> {
    let Some(old) = &a.old else {
        return Ok(Vec::new());
    };
    let moved = admin.reown(db, old, a.login.login()).await?;
    match OwnLogin::of(&a.t.auth, |_| old.clone()) {
        Some(own) => admin.drop(&own, DropData::Keep).await?,
        None => admin.revoke_own(old, &a.plan).await?,
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::signed_cookie::SessionSecret;
    use crate::sql::server::ServerHost;

    fn login(previous: bool) -> TenantLogin {
        let deriver = super::super::LoginDeriver::new(
            SessionSecret::from_bytes(vec![7; 32]),
            previous.then(|| SessionSecret::from_bytes(vec![8; 32])),
        );
        let scope = LoginScope::database(
            ServerHost::new("h", 5432).unwrap(),
            DbIdent::new("acme", crate::sql::DialectKind::Postgres).unwrap(),
        );
        deriver.login_for(&scope, LoginGeneration::ZERO)
    }

    /// Pods may still log in with the old password while `_PREVIOUS` is set.
    #[test]
    fn discard_old_waits_for_the_previous_secret_to_go() {
        assert!(matches!(
            refuse_previous(&login(true)),
            Err(LoginError::PreviousSecretSet)
        ));
        assert!(refuse_previous(&login(false)).is_ok());
    }

    /// Only a login of its own, holding its plan alone, or a file passes.
    #[test]
    fn only_an_isolated_tenant_passes_the_check() {
        let shared = Status::Shared {
            user: Some("app".into()),
        };
        assert!(!shared.isolated());
        assert!(shared.to_string().contains("operator choice"));
        assert!(!Status::Registry.isolated());
        assert!(Status::File.isolated());
        let drift = Status::Drift {
            login: "rgo_t_x".into(),
            report: LoginReport {
                missing: vec!["CREATE in acme".into()],
                ..LoginReport::default()
            },
        };
        assert!(!drift.isolated());
        assert!(drift.to_string().contains("lacks CREATE in acme"), "{drift}");
    }
}
