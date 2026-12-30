//! What `ensure-tenant-roles` does to a database tenant's login: check,
//! ensure, adopt and rotate it through its saved server's admin. One path
//! for every server backend; SQLite tenants are files.

use crate::core::tenant::{BackendKind, Org};
use crate::core::Column as _;
use crate::sql::server::{DbIdent, Login, LoginName, LoginScope};
use crate::sql::{DatabaseName, FetcherPool as _, Pool, UpdaterPool as _};
use crate::tenancy::db_server::TenantDatabase;
use crate::tenancy::operation::{OpReporter, OperationObserver, OperationStep as Step};
use crate::tenancy::provision_store::{self as store, RunKind, RunText};
use crate::tenancy::{TenancyError, TenantDb, TenantPools};

use super::admin::{
    DropData, Fleet, Grantor, LoginAdmin, LoginReport, OwnLogin, ProbeAt, SavedDefiner,
};
use super::auth::{AuthSource, LoginSupport};
use super::{
    GrantPlan, LoginError, LoginGeneration, Migrates, PoolLogin, TenantAuth, TenantLogin, TenantUrl,
};

/// What one tenant's login is, as `ensure-tenant-roles` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Status {
    /// Its own login, holding and reaching only its plan.
    Isolated {
        login: String,
    },
    /// Its own login, with what is beyond or missing from its plan.
    Drift {
        login: String,
        report: LoginReport,
    },
    /// A login the operator chose: never changed by rustango.
    Shared {
        user: Option<String>,
    },
    /// A login made before 0.96, with a random stored password.
    Stored {
        login: String,
    },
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
                write!(
                    f,
                    "shared login `{u}` (operator choice; `--adopt` moves it)"
                )
            }
            Self::Shared { user: None } => f.write_str("shared login (operator choice)"),
            Self::Stored { login } => {
                write!(
                    f,
                    "stored login `{login}` (made before 0.96; `--adopt` moves it)"
                )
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
    let backend = BackendKind::of_url(url.expose())
        .map_or(crate::sql::DialectKind::Postgres, |b| b.dialect().kind());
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
    let auth = TenantAuth::parse(
        &org.slug,
        source,
        LoginSupport::Logins,
        &deriver,
        generation,
    )?;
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
    Ok(
        GrantPlan::for_tenant(&auth, &[], &[], Migrates::TenantLogin)
            .expect("a derived login has a plan"),
    )
}

/// `plan` with the app databases of `org` that are still on its server, as
/// `create_database` granted them.
async fn with_app_databases<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    plan: GrantPlan,
    admin: &LoginAdmin,
) -> Result<GrantPlan, TenancyError> {
    let Some(server) = plan.scope().server().cloned() else {
        return Ok(plan);
    };
    let mut scopes = Vec::new();
    let records = TenantDatabase::app_databases(&pools.registry_pool(), org).await?;
    for record in records.into_iter().filter(|r| r.created) {
        let name = DatabaseName::new(record.database_name)
            .map_err(|e| TenancyError::Validation(e.to_string()))?;
        if admin.server().database_exists(&name).await? {
            scopes.push(LoginScope::database(server.clone(), (&name).into()));
        }
    }
    Ok(plan.with_app_databases(scopes))
}

/// Every database tenant's scope, read once per run: the grants `ensure`
/// takes back, and two tenants on one database.
pub(crate) struct Scopes(Vec<(String, Option<LoginScope>)>);

impl Scopes {
    /// Each derived login's stored password is left out first, as `ensure` does.
    ///
    /// # Errors
    /// A tenant that cannot be read: its grants could not be taken back.
    pub(crate) async fn read<DB: TenantDb>(pools: &TenantPools<DB>) -> Result<Self, TenancyError> {
        let of_databases =
            Org::objects().where_(Org::storage_mode.eq(crate::core::tenant::StorageMode::Database));
        let (orgs, bad) = Org::fetch_reporting(of_databases, &pools.registry_pool()).await?;
        if let Some(row) = bad.first() {
            return Err(TenancyError::Validation(format!(
                "{row}; until then no login can be kept off its database"
            )));
        }
        let mut out = Vec::with_capacity(orgs.len());
        for org in orgs {
            let read = async {
                let org = strip_stored_password(pools, &org).await?;
                database_tenant(pools, &org).await
            };
            let t = match read.await {
                // It uses no database, so there is none to keep logins off.
                Err(TenancyError::MissingDatabaseUrl { .. }) => continue,
                read => read,
            }
            .map_err(|e| {
                TenancyError::Validation(format!(
                    "tenant `{}` cannot be read, so no login can be kept off its database: {e}",
                    org.slug
                ))
            })?;
            out.push((org.slug, t.scope));
        }
        Ok(Self(out))
    }

    /// The other tenants' scopes on `scope`'s server. Refuses another tenant
    /// on this one's database.
    fn others(&self, org: &Org, scope: &LoginScope) -> Result<Vec<LoginScope>, LoginError> {
        let mut out = Vec::new();
        for (slug, theirs) in self.0.iter().filter(|(s, _)| *s != org.slug) {
            let Some(theirs) = theirs else { continue };
            if theirs == scope {
                return Err(LoginError::ScopeShared {
                    slug: org.slug.clone(),
                    other: slug.clone(),
                });
            }
            if theirs.server() == scope.server() {
                out.push(theirs.clone());
            }
        }
        Ok(out)
    }
}

/// The fleet `ensure` revokes on: the other tenants' databases.
fn fleet(plan: &GrantPlan, others: Vec<LoginScope>) -> Fleet {
    Fleet::new(
        plan,
        others.into_iter().map(crate::sql::logins::GrantTarget::Own),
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

/// Where a create reads the derivation secrets: its pools', on first use.
pub(crate) type Deriver<'a> = dyn Fn() -> Result<super::LoginDeriver, LoginError> + Sync + 'a;

/// A new `--server` database's derived login at generation 0 from
/// `deriver`, its scope, and the admin URL inside the database, where the
/// login is probed.
///
/// # Errors
/// A URL with no host, a name no database may have, or no secret.
pub(crate) fn new_tenant_login(
    admin_url: &str,
    db: &DatabaseName,
    backend: crate::sql::DialectKind,
    deriver: &Deriver<'_>,
) -> Result<(TenantLogin, LoginScope, TenantUrl), LoginError> {
    let admin = TenantUrl::new(admin_url.to_owned())?;
    let server = admin.server().ok_or(super::UrlProblem::NoHost)?;
    let scope = LoginScope::database(server, DbIdent::new(db.as_str(), backend)?);
    let login = deriver()?.login_for(&scope, LoginGeneration::ZERO);
    Ok((login, scope, admin.with_database(db.as_str())))
}

/// Create a new tenant's derived login and bring it to its plan, as
/// `admin`, which is closed after.
///
/// # Errors
/// As [`LoginAdmin::ensure`].
pub(crate) async fn create_tenant_login(
    admin: crate::tenancy::server_admin::ServerAdmin,
    slug: &str,
    login: &TenantLogin,
    scope: &LoginScope,
    url: &TenantUrl,
) -> Result<(), LoginError> {
    let admin = LoginAdmin::new(slug, admin)?;
    let auth = TenantAuth::Derived(scope.clone());
    let plan = GrantPlan::for_tenant(&auth, &[], &[], Migrates::TenantLogin)
        .expect("a derived login has a plan");
    let done = admin
        .ensure(
            login,
            &plan,
            Grantor::Admin,
            ProbeAt::Url(url),
            &Fleet::new(&plan, []),
        )
        .await;
    admin.close().await;
    done.map(drop)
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
    let done = async {
        let plan = with_app_databases(pools, org, plan, &admin).await?;
        Ok::<_, TenancyError>(admin.check(login, &plan, ProbeAt::Url(url)).await?)
    }
    .await;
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
    scopes: &Scopes,
) -> Result<Status, TenancyError> {
    let org = &strip_stored_password(pools, org).await?;
    let t = database_tenant(pools, org).await?;
    let (TenantAuth::Derived(scope), Some(login), Some(url)) = (&t.auth, &t.login, &t.url) else {
        return Ok(t.status());
    };
    let plan = database_plan(&org.slug, scope)?;
    let others = scopes.others(org, scope)?;
    let admin = admin_for(pools, org, &t).await?;
    let done = async {
        let plan = with_app_databases(pools, org, plan, &admin).await?;
        let fleet = fleet(&plan, others);
        Ok::<_, TenancyError>(
            admin
                .ensure(login, &plan, Grantor::Admin, ProbeAt::Url(url), &fleet)
                .await?,
        )
    }
    .await;
    admin.close().await;
    let ensured = done?;
    pools.invalidate(&org.slug).await;
    Ok(status_of(login, ensured.report))
}

/// Give database tenant `org`'s own login its current derived password
/// (fleet secret rotation); MySQL keeps the old one until `discard_old`,
/// however often this runs.
/// `None` for a tenant without one.
///
/// # Errors
/// [`LoginError::NotEnsured`] for a missing login, or a failed step.
pub(crate) async fn rotate<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
) -> Result<Option<super::admin::Rotated>, TenancyError> {
    let t = database_tenant(pools, org).await?;
    let (Some(login), Some(url)) = (&t.login, &t.url) else {
        return Ok(None);
    };
    let admin = admin_for(pools, org, &t).await?;
    let old = login.on_previous();
    let done = admin
        .rotate_from(old.as_ref(), login, ProbeAt::Url(url))
        .await;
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

/// A step that drops the old password waits for the previous secret to be
/// unset everywhere.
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
/// a reference holding a password, [`LoginError::PreviousSecretSet`], or a
/// failed step.
pub(crate) async fn rotate_generation<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    observer: Option<&dyn OperationObserver>,
) -> Result<(), TenancyError> {
    let t = database_tenant(pools, org).await?;
    let (TenantAuth::Derived(scope), Some(old), Some(at)) = (&t.auth, &t.login, &t.url) else {
        return Err(LoginError::NotDerived {
            slug: org.slug.clone(),
        }
        .into());
    };
    let generation = LoginGeneration::of(org)?;
    let next = generation.next(org)?;
    let new = pools.login_deriver()?.login_for(scope, next);
    let url = match &org.database_url {
        Some(raw) => rewritten_url(pools, org, raw).await?,
        None => None,
    };
    let admin = admin_for(pools, org, &t).await?;
    let logins = (old, &new, next);
    let done = bump(pools, org, &admin, logins, ProbeAt::Url(at), url, observer).await;
    admin.close().await;
    done
}

/// The stored URL after a generation bump: a password it held left out,
/// as pods derive it. `None` when it holds none.
async fn rewritten_url<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    raw: &str,
) -> Result<Option<(String, String)>, TenancyError> {
    match stored_password(pools, raw).await? {
        StoredPassword::None => Ok(None),
        StoredPassword::Literal(bare) => Ok(Some((raw.to_owned(), bare))),
        StoredPassword::Reference => Err(LoginError::UrlIsReference {
            slug: org.slug.clone(),
        }
        .into()),
    }
}

/// What a stored URL on a derived login holds besides its user.
enum StoredPassword {
    None,
    /// A literal or sealed URL with a password: this, without it.
    Literal(String),
    /// A reference (`env://`, …) with a password, which rustango cannot rewrite.
    Reference,
}

async fn stored_password<DB: TenantDb>(
    pools: &TenantPools<DB>,
    raw: &str,
) -> Result<StoredPassword, TenancyError> {
    let resolved = pools.resolve_secret(raw).await?;
    let Ok(url) = TenantUrl::new(resolved.clone()) else {
        return Ok(StoredPassword::None);
    };
    let (Some(user), Some(_)) = (url.user(), url.password()) else {
        return Ok(StoredPassword::None);
    };
    if !(raw == resolved || raw.starts_with("enc:")) {
        return Ok(StoredPassword::Reference);
    }
    Ok(StoredPassword::Literal(
        url.stored_for(&user).expose().to_owned(),
    ))
}

/// A derived login's URL stored with its password (as an earlier adopt or
/// bump wrote it) rewritten without it: once the secret rotates, the
/// parse refuses that password. A changed row is left alone.
async fn strip_stored_password<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
) -> Result<Org, TenancyError> {
    let Some(raw) = org.database_url.as_deref() else {
        return Ok(org.clone());
    };
    let StoredPassword::Literal(bare) = stored_password(pools, raw).await? else {
        return Ok(org.clone());
    };
    let derived = TenantUrl::new(bare.clone())
        .ok()
        .and_then(|u| u.user())
        .is_some_and(|u| u.starts_with(crate::sql::server::TENANT_LOGIN_PREFIX));
    if !derived {
        return Ok(org.clone());
    }
    Org::objects()
        .where_(Org::id.eq(org.id.require()?))
        .where_(Org::database_url.eq(Some(raw.to_owned())))
        .update()
        .set("database_url", Some(bare.clone()))
        .execute(&pools.registry_pool())
        .await?;
    crate::tenancy::invalidate_org_cache();
    pools.invalidate(&org.slug).await;
    let mut org = org.clone();
    org.database_url = Some(bare);
    Ok(org)
}

/// Alter the password, store the new generation (and URL) only while the
/// row still holds the old, then let pods move and drop the old password.
/// Refused while the previous secret is set: pods still on it would be cut off.
pub(crate) async fn bump<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    admin: &LoginAdmin,
    logins: (&TenantLogin, &TenantLogin, LoginGeneration),
    at: ProbeAt<'_>,
    url: Option<(String, String)>,
    observer: Option<&dyn OperationObserver>,
) -> Result<(), TenancyError> {
    refuse_previous(logins.0)?;
    let registry = pools.registry_pool();
    let run = store::open_operation_run(&registry, RunKind::RotateLogin, org, Some("cli")).await?;
    let rep = OpReporter::new(observer).persisting(&registry, run.id.require()?, &org.slug);
    let done = bump_reported(pools, org, admin, logins, at, url, &rep).await;
    rep.finish(done.as_ref().err()).await;
    done
}

async fn bump_reported<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    admin: &LoginAdmin,
    (old, new, next): (&TenantLogin, &TenantLogin, LoginGeneration),
    at: ProbeAt<'_>,
    url: Option<(String, String)>,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    let registry = pools.registry_pool();
    // `LoginGeneration` never passes the column's range.
    let next = i32::try_from(next.get()).unwrap_or(i32::MAX);
    rep.started(Step::AlterPassword).await;
    // A run that stopped before it stored the generation left both passwords.
    if let Err(e) = admin.rotate_from(Some(old), new, at).await {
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
/// the old login's objects over after the switch. A re-run first puts back
/// what a stopped run dropped, and after a switch finishes its hand-over.
///
/// # Errors
/// Each refusal before anything changes ([`LoginError::UrlIsReference`],
/// [`LoginError::FromTemplate`], [`LoginError::ScopeShared`],
/// [`LoginError::UntrustedFunctionCreators`], …), then the failed step.
pub(crate) async fn adopt<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    scopes: &Scopes,
    observer: Option<&dyn OperationObserver>,
) -> Result<Vec<String>, TenancyError> {
    let org = &strip_stored_password(pools, org).await?;
    let registry = pools.registry_pool();
    let run = store::open_operation_run(&registry, RunKind::AdoptLogin, org, Some("cli")).await?;
    let id = run.id.require()?;
    let rep = OpReporter::new(observer).persisting(&registry, id, &org.slug);
    let done = adopt_reported(pools, org, scopes, id, &rep).await;
    rep.finish(done.as_ref().err()).await;
    done
}

/// Tags of what an adopt keeps in its run for a re-run.
const FROM_TAG: &str = "adopting from";
const DEFINER_TAG: &str = "definer source";

/// The login an adopt moves a tenant off, kept in its run so a re-run can
/// hand it over after the switch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "auth", content = "login", rename_all = "lowercase")]
enum Previous {
    /// A pre-0.96 slug login: dropped at the hand-over.
    Stored(String),
    /// The operator's login: its grants here are taken back, never dropped.
    Shared(String),
}

impl Previous {
    fn of(auth: &TenantAuth) -> Option<Self> {
        match auth {
            TenantAuth::Stored { login } => Some(Self::Stored(login.as_str().to_owned())),
            TenantAuth::Shared { user: Some(u) } => Some(Self::Shared(u.clone())),
            _ => None,
        }
    }

    fn login(&self) -> Result<Login, LoginError> {
        let (Self::Stored(n) | Self::Shared(n)) = self;
        Ok(Login::new(LoginName::new(n)?))
    }
}

/// What unfinished adopt runs of a tenant kept: the login it moves off and
/// the objects they rebuilt.
#[derive(Debug, Default, PartialEq, Eq)]
struct Pending {
    from: Option<Previous>,
    definers: Vec<SavedDefiner>,
}

impl Pending {
    /// Read one event's message; anything else is skipped.
    fn read(&mut self, message: &str) {
        let body = |tag: &str| message.strip_prefix(tag)?.strip_prefix(' ');
        if let Some(from) = body(FROM_TAG).and_then(|j| serde_json::from_str(j).ok()) {
            self.from = Some(from);
        } else if let Some(d) = body(DEFINER_TAG).and_then(|j| serde_json::from_str(j).ok()) {
            self.definers.push(d);
        }
    }
}

fn record<T: serde::Serialize>(tag: &'static str, value: &T) -> RunText {
    let json = serde_json::to_string(value).unwrap_or_default();
    RunText::adopt_record(tag, &json)
}

/// The adopt runs of `org` before run `before` and since its last
/// successful one, read back.
async fn pending(registry: &Pool, org: &Org, before: i64) -> Result<Pending, TenancyError> {
    use crate::tenancy::provision_store::{ProvisioningEvent, ProvisioningRun, RunState};
    let runs: Vec<ProvisioningRun> = ProvisioningRun::objects()
        .where_(ProvisioningRun::org_id.eq(org.id.get().copied()))
        .where_(ProvisioningRun::kind.eq(RunKind::AdoptLogin.as_str().to_owned()))
        .where_(ProvisioningRun::id.lt(before))
        .order_by(&[("id", true)])
        .fetch(registry)
        .await?;
    let ids: Vec<i64> = runs
        .iter()
        .take_while(|r| RunState::parse(&r.state) != RunState::Succeeded)
        .filter_map(|r| r.id.get().copied())
        .collect();
    let mut out = Pending::default();
    if ids.is_empty() {
        return Ok(out);
    }
    let events: Vec<ProvisioningEvent> = ProvisioningEvent::objects()
        .where_(ProvisioningEvent::run_id.is_in(ids))
        .order_by(&[("id", false)])
        .fetch(registry)
        .await?;
    for e in &events {
        out.read(&e.message);
    }
    Ok(out)
}

/// What adopt checked before changing anything.
struct Adoption {
    t: DbTenant,
    raw: String,
    url: TenantUrl,
    scope: LoginScope,
    login: TenantLogin,
    from: Option<Previous>,
    plan: GrantPlan,
    fleet: Fleet,
}

async fn adoption<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    scopes: &Scopes,
    t: DbTenant,
    admin: &LoginAdmin,
) -> Result<Adoption, TenancyError> {
    let slug = org.slug.clone();
    match &t.auth {
        TenantAuth::Stored { .. } | TenantAuth::Shared { .. } => {}
        TenantAuth::Derived(_) => return Err(LoginError::AlreadyDerived { slug }.into()),
        _ => return Err(LoginError::FileOnly.into()),
    }
    let from = Previous::of(&t.auth);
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
    let plan = with_app_databases(pools, org, database_plan(&slug, &scope)?, admin).await?;
    let fleet = fleet(&plan, scopes.others(org, &scope)?);
    let login = pools
        .login_deriver()?
        .login_for(&scope, LoginGeneration::of(org)?);
    Ok(Adoption {
        t,
        raw,
        url,
        scope,
        login,
        from,
        plan,
        fleet,
    })
}

async fn adopt_reported<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    scopes: &Scopes,
    run: i64,
    rep: &OpReporter<'_>,
) -> Result<Vec<String>, TenancyError> {
    rep.started(Step::Check).await;
    let ready = async {
        let pending = pending(&pools.registry_pool(), org, run).await?;
        let t = database_tenant(pools, org).await?;
        let admin = admin_for(pools, org, &t).await?;
        Ok::<_, TenancyError>((pending, t, admin))
    }
    .await;
    let (pending, t, admin) = match ready {
        Ok(r) => r,
        Err(e) => return rep.fail(Step::Check, e).await,
    };
    let done = adopt_on(pools, org, scopes, pending, t, &admin, rep).await;
    admin.close().await;
    done
}

async fn adopt_on<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    scopes: &Scopes,
    pending: Pending,
    t: DbTenant,
    admin: &LoginAdmin,
    rep: &OpReporter<'_>,
) -> Result<Vec<String>, TenancyError> {
    // What a stopped run dropped comes back before anything else.
    if let Some(db) = t.scope.as_ref().and_then(LoginScope::db) {
        match admin.restore_missing(db, &pending.definers).await {
            Ok(back) => {
                for name in back {
                    rep.done(
                        Step::Check,
                        RunText::adopt_record("put back", &format!("`{name}`")),
                    )
                    .await;
                }
            }
            Err(e) => return rep.fail(Step::Check, e.into()).await,
        }
    }
    if let (TenantAuth::Derived(scope), Some(login), Some(from)) =
        (&t.auth, &t.login, &pending.from)
    {
        return resume_hand_over(admin, org, scope, login, from, rep).await;
    }
    let a = match adoption(pools, org, scopes, t, admin).await {
        Ok(a) => a,
        Err(e) => return rep.fail(Step::Check, e).await,
    };
    adopt_with(pools, org, &a, admin, rep).await
}

/// A run stopped after the switch: the tenant is on its own login, so only
/// the hand-over of the login it left is still to do.
async fn resume_hand_over(
    admin: &LoginAdmin,
    org: &Org,
    scope: &LoginScope,
    login: &TenantLogin,
    from: &Previous,
    rep: &OpReporter<'_>,
) -> Result<Vec<String>, TenancyError> {
    let ready = async {
        let plan = database_plan(&org.slug, scope)?;
        rep.kept(Step::Check, record(FROM_TAG, from)).await?;
        Ok::<_, TenancyError>(plan)
    }
    .await;
    let plan = match ready {
        Ok(p) => p,
        Err(e) => return rep.fail(Step::Check, e).await,
    };
    rep.ok(Step::Check).await;
    for step in [Step::EnsureLogin, Step::RebuildDefiners, Step::SwitchLogin] {
        rep.skipped(step, "done by an earlier run").await;
    }
    // That run may have stopped before the other servers switched.
    settle_switch(rep).await;
    let db = scope.db().expect("a database scope");
    rep.started(Step::HandOver).await;
    match hand_over(admin, from, login.login(), &plan, db).await {
        Ok(moved) => {
            rep.ok(Step::HandOver).await;
            Ok(moved)
        }
        Err(e) => rep.fail(Step::HandOver, e.into()).await,
    }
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
    // A re-run after the switch reads the login it moved off back.
    if let Some(from) = &a.from {
        if let Err(e) = rep.kept(Step::Check, record(FROM_TAG, from)).await {
            return rep.fail(Step::Check, e).await;
        }
    }
    rep.ok(Step::Check).await;

    rep.started(Step::EnsureLogin).await;
    let old = match a.from.as_ref().map(Previous::login).transpose() {
        Ok(old) => old,
        Err(e) => return rep.fail(Step::EnsureLogin, e.into()).await,
    };
    let beside = admin
        .ensure_beside(
            &a.login,
            &a.plan,
            &a.url,
            &a.fleet,
            old.as_ref().map(|o| (o, &db)),
        )
        .await;
    if let Err(e) = beside {
        return rep.fail(Step::EnsureLogin, e.into()).await;
    }
    rep.ok(Step::EnsureLogin).await;

    rep.started(Step::RebuildDefiners).await;
    // Kept before any drop: a re-run puts back what a stopped one dropped.
    for d in &definers {
        let saved = SavedDefiner::from(d);
        if let Err(e) = rep
            .kept(Step::RebuildDefiners, record(DEFINER_TAG, &saved))
            .await
        {
            return rep.fail(Step::RebuildDefiners, e).await;
        }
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
        let rebuilt = admin
            .rebuild_definers(&session, &db, &keep, &definers)
            .await;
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

    settle_switch(rep).await;

    rep.started(Step::HandOver).await;
    let Some(from) = &a.from else {
        rep.ok(Step::HandOver).await;
        return Ok(Vec::new());
    };
    match hand_over(admin, from, a.login.login(), &a.plan, &db).await {
        Ok(moved) => {
            rep.ok(Step::HandOver).await;
            Ok(moved)
        }
        Err(e) => rep.fail(Step::HandOver, e.into()).await,
    }
}

/// Wait until no server opens the tenant with the URL [`switch`] replaced.
async fn settle_switch(rep: &OpReporter<'_>) {
    rep.started(Step::Settle).await;
    tokio::time::sleep(crate::tenancy::resolver::org_edit_settles_within()).await;
    rep.ok(Step::Settle).await;
}

/// The URL on the derived login, and for a stored login its record, in one
/// write that holds only while both are unchanged. Its password is left
/// out: pods derive it.
async fn switch<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    a: &Adoption,
) -> Result<(), TenancyError> {
    let bare = a.url.stored_for(a.login.name()).expose().to_owned();
    let registry = pools.registry_pool();
    let (id, raw, slug) = (org.id.require()?, a.raw.clone(), org.slug.clone());
    let stored = match &a.t.auth {
        TenantAuth::Stored { login } => Some(login.as_str().to_owned()),
        _ => None,
    };
    let derived = a.login.name().to_owned();
    let pool = registry.clone();
    use crate::sql::Cancel;
    /// Someone else wrote the tenant's URL or record first.
    struct Changed;
    let switched = crate::sql::atomic(&registry, move |_| {
        Box::pin(async move {
            let n = Org::objects()
                .where_(Org::id.eq(id))
                .where_(Org::database_url.eq(Some(raw)))
                .update()
                .set("database_url", Some(bare))
                .execute(&pool)
                .await?;
            if n != 1 {
                return Err(Cancel::With(Changed));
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
                    return Err(Cancel::With(Changed));
                }
            }
            Ok(())
        })
    })
    .await;
    match switched {
        Ok(()) => {}
        Err(Cancel::With(Changed)) => {
            return Err(TenancyError::Validation(format!(
                "tenant `{}`'s URL or database record changed meanwhile, so it was not switched; \
                 run the adopt again",
                org.slug
            )))
        }
        Err(Cancel::Db(e)) => return Err(e.into()),
    }
    crate::tenancy::invalidate_org_cache();
    pools.invalidate(&org.slug).await;
    Ok(())
}

/// After every pod switched: the old login's objects to the new one, its
/// grants on the tenant back, and a stored login dropped. A shared login
/// keeps everything it has elsewhere.
async fn hand_over(
    admin: &LoginAdmin,
    from: &Previous,
    new: &Login,
    plan: &GrantPlan,
    db: &DbIdent,
) -> Result<Vec<String>, LoginError> {
    let old = from.login()?;
    let moved = admin.reown(db, &old, new).await?;
    match from {
        Previous::Stored(_) => {
            let auth = TenantAuth::Stored {
                login: old.name().clone(),
            };
            let own = OwnLogin::of(&auth, |_| old.clone()).expect("a stored login");
            admin.drop(&own, DropData::Keep).await?;
        }
        Previous::Shared(_) => admin.revoke_own(&old, plan).await?,
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::signed_cookie::SessionSecret;
    use crate::sql::server::ServerHost;

    /// Other servers keep the old URL for a whole cache TTL after the switch,
    /// so the old login is handed over no sooner.
    #[tokio::test(start_paused = true)]
    async fn the_hand_over_waits_out_the_tenant_cache() {
        #[cfg(feature = "testkit")]
        crate::tenancy::decommission::SKIP_SETTLE
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let start = tokio::time::Instant::now();
        settle_switch(&OpReporter::new(None)).await;
        assert!(start.elapsed() >= crate::tenancy::resolver::CACHE_TTL);
    }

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

    /// What a run keeps reads back, and nothing else does.
    #[test]
    fn an_adopt_reads_back_what_its_runs_kept() {
        let from = Previous::Stored("acme".into());
        let saved = SavedDefiner {
            kind: "procedure".into(),
            name: "p".into(),
            restore: vec!["CREATE DEFINER=`acme`@`%` PROCEDURE `p`() SELECT 1".into()],
        };
        let mut pending = Pending::default();
        for text in [
            record(FROM_TAG, &from),
            record(DEFINER_TAG, &saved),
            RunText::adopt_record("put back", "`p`"),
            RunText::fixed("adopting from nowhere"),
        ] {
            pending.read(text.as_str());
        }
        assert_eq!(
            pending,
            Pending {
                from: Some(from),
                definers: vec![saved],
            }
        );
        assert_eq!(
            Previous::Shared("app".into())
                .login()
                .unwrap()
                .name()
                .as_str(),
            "app"
        );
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
        assert!(
            drift.to_string().contains("lacks CREATE in acme"),
            "{drift}"
        );
    }
}
