//! The per-tenant login service: ensure, rotate, drop, revoke and check a
//! tenant login through one admin connection, on any server backend.
//! Backend SQL comes from the emitter only; SQLite is [`LoginError::FileOnly`].

// The pools and `ensure-tenant-roles` call this next.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use crate::core::tenant::Org;
use crate::sql::connect_diagnosis::ConnectFault;
use crate::sql::logins::{AdminStmt, At, GrantTarget, LoginEmitter, PlannedNames, ServerCaps};
use crate::sql::server::{DbIdent, Login, LoginScope, ServerAccount};
use crate::sql::{
    raw_execute_on, raw_execute_pool, raw_query_on, raw_query_pool, CompiledStatement, ExecError,
    MaybeMyFromRow, MaybePgFromRow, MaybeSqliteFromRow, Pool, PoolConn,
};
use crate::tenancy::server_admin::{ServerAdmin, TenantDbError};
use crate::tenancy::TenancyError;

use super::{GrantPlan, LoginError, LoginStep, TenantAuth, TenantLogin, TenantUrl};

/// How long a probe login and a saved server's admin get to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// One catalog row: `(kind, object, privilege)`.
type Row = (String, String, String);

/// Who makes the grants inside a tenant database: the admin, or the
/// owner of its objects (the migrator, holding them `WITH GRANT OPTION`).
#[derive(Clone, Copy)]
#[non_exhaustive]
pub(crate) enum Grantor<'p> {
    Admin,
    /// A pool inside the tenant's database, as the objects' owner.
    Owner(&'p Pool),
}

/// A login [`LoginAdmin::drop`] may drop: derived for the tenant, or a
/// pre-0.96 slug login. Never a shared one, which other tenants use.
#[derive(Debug, Clone)]
pub(crate) struct OwnLogin(Login);

impl OwnLogin {
    /// `None` for the registry, shared and file logins.
    pub(crate) fn of(
        auth: &TenantAuth,
        derived: impl FnOnce(&LoginScope) -> Login,
    ) -> Option<Self> {
        match auth {
            TenantAuth::Schema(scope) | TenantAuth::Derived(scope) => Some(Self(derived(scope))),
            TenantAuth::Stored { login } => Some(Self(Login::new(login.clone()))),
            _ => None,
        }
    }
}

/// A grant row the plan does not account for.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct Held {
    pub(crate) kind: String,
    pub(crate) object: String,
    pub(crate) privilege: String,
}

impl Held {
    fn of((kind, object, privilege): Row) -> Self {
        Self {
            kind,
            object,
            privilege,
        }
    }

    /// The database or schema a finer row sits in: `s.table`, `s:kind`.
    fn container(&self) -> &str {
        self.object.split(['.', ':']).next().unwrap_or(&self.object)
    }

    fn text(&self) -> String {
        format!("{} on {} {}", self.privilege, self.kind, self.object)
            .trim()
            .to_owned()
    }
}

/// What `check` found. `reach` is reported only: it comes through PUBLIC,
/// wildcards or anonymous accounts, which `ensure` does not change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct LoginReport {
    /// Granted to the login itself beyond the plan.
    pub(crate) extra: Vec<Held>,
    /// Plan names the login holds no grant on.
    pub(crate) missing: Vec<String>,
    /// Reached beyond the plan, not through the login's own grants.
    pub(crate) reach: Vec<Held>,
}

impl LoginReport {
    /// Isolated: nothing beyond the plan, nothing missing.
    pub(crate) fn isolated(&self) -> bool {
        self.extra.is_empty() && self.missing.is_empty() && self.reach.is_empty()
    }
}

/// Compare catalog rows to the plan's names. Only container names are
/// compared, so this holds for every backend.
fn compare(planned: &[PlannedNames], held: Vec<Row>, reach: Vec<Row>) -> LoginReport {
    let names = |pick: fn(&PlannedNames) -> &Vec<String>| -> Vec<&str> {
        planned.iter().flat_map(pick).map(String::as_str).collect()
    };
    let (by_name, containers, by_design) = (
        names(|p| &p.held),
        names(|p| &p.containers),
        names(|p| &p.reach),
    );
    let held: Vec<Held> = held.into_iter().map(Held::of).collect();
    let is_named = |h: &Held| matches!(h.kind.as_str(), "database" | "schema");
    let in_plan = |h: &Held| match h.kind.as_str() {
        "database" | "schema" => by_name.contains(&h.object.as_str()),
        "table" | "column" | "routine" | "default" => containers.contains(&h.container()),
        // Attributes, memberships, roles, proxies, global rights.
        _ => false,
    };
    let missing = by_name
        .iter()
        .filter(|n| !held.iter().any(|h| is_named(h) && h.object == **n))
        .map(|n| (*n).to_owned())
        .collect();
    let reach = reach
        .into_iter()
        .map(Held::of)
        .filter(|h| {
            let o = h.object.as_str();
            !(by_name.contains(&o) || containers.contains(&o) || by_design.contains(&o))
        })
        .collect();
    LoginReport {
        extra: held.into_iter().filter(|h| !in_plan(h)).collect(),
        missing,
        reach,
    }
}

/// One row, `0` or `NULL` when the lock was not taken.
fn lock_taken(rows: &[(Option<String>,)]) -> bool {
    matches!(rows.first(), Some((Some(v),)) if v != "0")
}

/// What `ensure` did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct Ensured {
    pub(crate) created: bool,
    /// The login refused its derived password and was given it again.
    pub(crate) password_reset: bool,
    /// Extra grants revoked on other rustango targets.
    pub(crate) revoked: Vec<String>,
    pub(crate) report: LoginReport,
}

/// What `rotate` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Rotated {
    /// The old password works until `discard_old` (MySQL 8.0.14+).
    Retained,
    /// The old password stopped working at once.
    Replaced,
}

/// What `discard_old` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Discarded {
    Done,
    /// The server keeps one password only.
    NotApplicable,
}

/// What `revoke_target` took back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct Revoked {
    /// `user@host` (Postgres: `user`) of every account that lost grants.
    pub(crate) accounts: Vec<String>,
    /// PUBLIC holds grants there, which only the target's owner removes.
    pub(crate) public: bool,
}

/// How a probe login went.
enum Probe {
    Ok,
    WrongPassword,
}

/// A tenant's login service on one server.
pub(crate) struct LoginAdmin {
    slug: String,
    admin: ServerAdmin,
    pool: Pool,
    caps: ServerCaps,
    emitter: &'static dyn LoginEmitter,
}

impl LoginAdmin {
    /// The service for `slug` on `admin`'s server.
    ///
    /// # Errors
    /// [`LoginError::FileOnly`] for a SQLite directory.
    pub(crate) fn new(slug: &str, admin: ServerAdmin) -> Result<Self, LoginError> {
        let (Some(pool), Some(caps)) = (admin.server_pool(), admin.caps()) else {
            return Err(LoginError::FileOnly);
        };
        let emitter = pool.dialect().logins().ok_or(LoginError::FileOnly)?;
        Ok(Self {
            slug: slug.to_owned(),
            pool: pool.clone(),
            caps: caps.clone(),
            emitter,
            admin,
        })
    }

    /// The service over an open pool, such as the registry's in schema mode.
    ///
    /// # Errors
    /// [`LoginError::FileOnly`] on SQLite, or a failed caps read.
    pub(crate) async fn over(slug: &str, pool: &Pool) -> Result<Self, LoginError> {
        if pool.dialect().logins().is_none() {
            return Err(LoginError::FileOnly);
        }
        let admin = ServerAdmin::over(pool)
            .await
            .map_err(|e| db_error(LoginStep::ReadCatalog, e))?;
        Self::new(slug, admin)
    }

    /// The admin of `org`'s login: the registry in schema mode, else the
    /// saved server its database was made on or its URL connects to.
    ///
    /// # Errors
    /// [`LoginError::NoAdmin`] with the `add-db-server` fix,
    /// [`LoginError::FileOnly`], or a record / connect failure.
    pub(crate) async fn for_tenant(
        registry: &Pool,
        org: &Org,
        auth: &TenantAuth,
        url: Option<&str>,
    ) -> Result<Self, TenancyError> {
        let slug = org.slug.as_str();
        match auth {
            TenantAuth::File => return Err(LoginError::FileOnly.into()),
            TenantAuth::Schema(_) | TenantAuth::Registry => {
                return Ok(Self::over(slug, registry).await?);
            }
            _ => {}
        }
        let no_admin = || {
            TenancyError::from(LoginError::NoAdmin {
                slug: slug.to_owned(),
            })
        };
        let url = url.ok_or_else(no_admin)?;
        if let Some(made) =
            crate::tenancy::server_tenant::ServerTenant::of(registry, org, url).await?
        {
            return Ok(Self::new(slug, made.connect().await?)?);
        }
        let place = match auth {
            TenantAuth::Derived(scope) => scope.server().cloned(),
            _ => TenantUrl::new(url).map_err(TenancyError::from)?.server(),
        };
        let Some(place) = place else {
            return Err(no_admin());
        };
        let server = crate::tenancy::db_server::for_place(registry, &place)
            .await?
            .ok_or_else(no_admin)?;
        Ok(Self::new(slug, server.connect(CONNECT_TIMEOUT).await?)?)
    }

    /// Close the admin connection; a pool given to [`Self::over`] stays open.
    pub(crate) async fn close(self) {
        self.admin.close().await;
    }

    /// Lock `login` on one pinned admin connection.
    async fn lock(&self, login: &Login) -> Result<Locked, LoginError> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| LoginError::at(LoginStep::Lock, &e))?;
        // Closed when dropped: a run stopped half way never hands a held
        // lock, or session state, to the next borrower.
        conn.close_on_drop();
        let mut locked = Locked {
            conn,
            emitter: self.emitter,
            login: login.clone(),
        };
        let taken: Vec<(Option<String>,)> = locked
            .query(&self.emitter.login_lock_sql(login), LoginStep::Lock)
            .await?;
        if !lock_taken(&taken) {
            return Err(LoginError::LockBusy {
                login: login.name().clone(),
            });
        }
        Ok(locked)
    }

    /// Create the login if needed, give it its derived password when it
    /// refuses it, grant exactly `plan`, then check. Extra grants on
    /// `fleet` (other rustango targets) are revoked; other extras refuse.
    ///
    /// # Errors
    /// [`LoginError::ExtraRights`] / [`LoginError::MissingRights`] with
    /// their fix, [`LoginError::LockBusy`], [`LoginError::LoginRefused`],
    /// or a failed [`LoginError::Step`].
    pub(crate) async fn ensure(
        &self,
        login: &TenantLogin,
        plan: &GrantPlan,
        grantor: Grantor<'_>,
        probe_url: &TenantUrl,
        fleet: &[GrantTarget],
    ) -> Result<Ensured, LoginError> {
        let mut locked = self.lock(login.login()).await?;
        let made = self
            .ensure_locked(&mut locked, login, plan, grantor, probe_url)
            .await;
        let unlocked = locked.unlock().await;
        let (created, password_reset) = made?;
        unlocked?;
        let mut revoked = Vec::new();
        let mut report = self.check(login.login(), plan).await?;
        let fleet_names: Vec<(String, &GrantTarget)> = fleet
            .iter()
            .flat_map(|t| {
                let n = self.emitter.planned_names(&self.caps, t);
                n.held.into_iter().chain(n.containers).map(move |x| (x, t))
            })
            .collect();
        let ours = |h: &Held| {
            fleet_names
                .iter()
                .find(|(n, _)| n == &h.object || n == h.container())
                .map(|(_, t)| *t)
        };
        let targets: Vec<&GrantTarget> = report.extra.iter().filter_map(ours).collect();
        if !targets.is_empty() {
            let account = login.login().account();
            for target in targets {
                let stmts = self
                    .emitter
                    .revoke_sql(&self.caps, target, &account)
                    .map_err(|_| LoginError::Step {
                        step: LoginStep::Revoke,
                        code: None,
                    })?;
                self.run(&stmts, Grantor::Admin, None, LoginStep::Revoke)
                    .await?;
                revoked.extend(stmts.into_iter().map(|s| s.sql));
            }
            report = self.check(login.login(), plan).await?;
        }
        if !report.missing.is_empty() {
            return Err(LoginError::MissingRights {
                login: login.login().name().clone(),
                missing: report.missing,
                fix_sql: Vec::new(),
            });
        }
        if !report.extra.is_empty() {
            return Err(LoginError::ExtraRights {
                login: login.login().name().clone(),
                extra: report.extra.iter().map(Held::text).collect(),
                fix_sql: self.fix_sql(&report.extra, plan, &login.login().account()),
            });
        }
        Ok(Ensured {
            created,
            password_reset,
            revoked,
            report,
        })
    }

    /// The steps of [`Self::ensure`] that run under the lock.
    async fn ensure_locked(
        &self,
        locked: &mut Locked,
        login: &TenantLogin,
        plan: &GrantPlan,
        grantor: Grantor<'_>,
        probe_url: &TenantUrl,
    ) -> Result<(bool, bool), LoginError> {
        let e = self.emitter;
        let l = login.login();
        let exists: Vec<(i64,)> = locked
            .query(&e.login_exists_sql(l), LoginStep::CreateLogin)
            .await?;
        let created = exists.first().is_none_or(|(n,)| *n == 0);
        if created {
            locked
                .exec(
                    &e.ensure_login_sql(l, login.current()),
                    LoginStep::CreateLogin,
                )
                .await?;
        }
        for sql in e.login_options_sql(&self.caps, l) {
            locked.exec(&sql, LoginStep::LoginOptions).await?;
        }
        let account = l.account();
        for grant in plan.grants() {
            let stmts = e
                .grant_sql(&self.caps, grant, &account)
                .map_err(|_| LoginError::Step {
                    step: LoginStep::Grant,
                    code: None,
                })?;
            self.run(&stmts, grantor, Some(locked), LoginStep::Grant)
                .await?;
        }
        // Altered only when refused: RETAIN belongs to `rotate`, never here.
        let mut password_reset = false;
        if let Probe::WrongPassword = self.probe(login, probe_url).await? {
            let sql = e.alter_login_password_sql(&self.caps, l, login.current(), false);
            locked.exec(&sql, LoginStep::SetPassword).await?;
            password_reset = true;
            if let Probe::WrongPassword = self.probe(login, probe_url).await? {
                return Err(LoginError::SecretMismatch {
                    login: l.name().clone(),
                });
            }
        }
        Ok((created, password_reset))
    }

    /// Log in as `login` and run one query.
    async fn probe(&self, login: &TenantLogin, url: &TenantUrl) -> Result<Probe, LoginError> {
        let url = url.with_login(login);
        let pool = match Pool::connect_diagnosed(url.expose(), CONNECT_TIMEOUT).await {
            Ok(pool) => pool,
            Err(d) if d.fault == ConnectFault::AuthFailed => return Ok(Probe::WrongPassword),
            Err(d) if d.fault == ConnectFault::LoginNotAllowed => {
                return Err(LoginError::LoginRefused {
                    login: login.login().name().clone(),
                })
            }
            Err(_) => {
                return Err(LoginError::Step {
                    step: LoginStep::Connect,
                    code: None,
                })
            }
        };
        let one: Result<Vec<(i64,)>, ExecError> =
            raw_query_pool("SELECT 1", Vec::new(), &pool).await;
        pool.close().await;
        one.map_err(|e| LoginError::at(LoginStep::Connect, &e))?;
        Ok(Probe::Ok)
    }

    /// Run `stmts` where each says: `Server` on the pinned connection when
    /// there is one, else the admin pool; `Database` on the grantor.
    async fn run(
        &self,
        stmts: &[AdminStmt],
        grantor: Grantor<'_>,
        mut locked: Option<&mut Locked>,
        step: LoginStep,
    ) -> Result<(), LoginError> {
        let mut inside: BTreeMap<String, Pool> = BTreeMap::new();
        let mut out = Ok(());
        for s in stmts {
            let done = match (&s.at, grantor, locked.as_deref_mut()) {
                (At::Server, _, Some(l)) => l.exec(&s.sql, step).await,
                (At::Server, _, None) => exec(&self.pool, &s.sql, step).await,
                (At::Database(_), Grantor::Owner(pool), _) => exec(pool, &s.sql, step).await,
                (At::Database(db), Grantor::Admin, _) => match self.inside(&mut inside, db).await {
                    Ok(pool) => exec(pool, &s.sql, step).await,
                    Err(e) => Err(e),
                },
            };
            if let Err(e) = done {
                out = Err(e);
                break;
            }
        }
        for pool in inside.into_values() {
            pool.close().await;
        }
        out
    }

    /// The admin pool inside `db`, opened once per operation.
    async fn inside<'m>(
        &self,
        open: &'m mut BTreeMap<String, Pool>,
        db: &DbIdent,
    ) -> Result<&'m Pool, LoginError> {
        if !open.contains_key(db.as_str()) {
            let pool = self
                .admin
                .connect_inside(db)
                .await
                .map_err(|e| db_error(LoginStep::Connect, e))?;
            open.insert(db.as_str().to_owned(), pool);
        }
        Ok(&open[db.as_str()])
    }

    /// Give `login` its current password; the old one stays valid until
    /// [`Self::discard_old`] where the server keeps two (MySQL 8.0.14+).
    ///
    /// # Errors
    /// [`LoginError::NotEnsured`] for a missing login, or a failed step.
    pub(crate) async fn rotate(&self, login: &TenantLogin) -> Result<Rotated, LoginError> {
        let l = login.login();
        let mut locked = self.lock(l).await?;
        let done = async {
            let exists: Vec<(i64,)> = locked
                .query(&self.emitter.login_exists_sql(l), LoginStep::SetPassword)
                .await?;
            if exists.first().is_none_or(|(n,)| *n == 0) {
                return Err(LoginError::NotEnsured {
                    slug: self.slug.clone(),
                });
            }
            let sql = self
                .emitter
                .alter_login_password_sql(&self.caps, l, login.current(), true);
            locked.exec(&sql, LoginStep::SetPassword).await
        }
        .await;
        let unlocked = locked.unlock().await;
        done?;
        unlocked?;
        Ok(match self.emitter.discard_old_password_sql(&self.caps, l) {
            Some(_) => Rotated::Retained,
            None => Rotated::Replaced,
        })
    }

    /// Forget the password [`Self::rotate`] retained.
    ///
    /// # Errors
    /// A failed step.
    pub(crate) async fn discard_old(&self, login: &Login) -> Result<Discarded, LoginError> {
        match self.emitter.discard_old_password_sql(&self.caps, login) {
            Some(sql) => {
                exec(&self.pool, &sql, LoginStep::DiscardOldPassword).await?;
                Ok(Discarded::Done)
            }
            None => Ok(Discarded::NotApplicable),
        }
    }

    /// Revoke every login's grants on `target`, the admin's own excepted:
    /// at a sibling's purge and claim, so a reclaimed name inherits none
    /// (MySQL keeps grants after `DROP DATABASE`).
    ///
    /// # Errors
    /// A failed step.
    pub(crate) async fn revoke_target(&self, target: &GrantTarget) -> Result<Revoked, LoginError> {
        let refused = |step| LoginError::Step { step, code: None };
        let q = self
            .emitter
            .grants_on_sql(&self.caps, target)
            .map_err(|_| refused(LoginStep::ReadCatalog))?;
        let me: Vec<(String, String)> =
            raw_query_pool(self.emitter.current_account_sql(), Vec::new(), &self.pool)
                .await
                .map_err(|e| LoginError::at(LoginStep::ReadCatalog, &e))?;
        let me = me.into_iter().next();
        let mut inside = BTreeMap::new();
        let read_on = match &q.at {
            At::Server => &self.pool,
            At::Database(db) => self.inside(&mut inside, db).await?,
        };
        let rows: Result<Vec<(String, String)>, LoginError> =
            query(read_on, &q.stmt, LoginStep::ReadCatalog).await;
        for pool in inside.into_values() {
            pool.close().await;
        }
        let mut revoked = Revoked::default();
        for (user, host) in rows? {
            if user == "PUBLIC" {
                revoked.public = true;
                continue;
            }
            if me.as_ref().is_some_and(|(u, h)| *u == user && *h == host) {
                continue;
            }
            let account = ServerAccount {
                host: (!host.is_empty()).then(|| host.clone()),
                user: user.clone(),
            };
            let stmts = self
                .emitter
                .revoke_sql(&self.caps, target, &account)
                .map_err(|_| refused(LoginStep::Revoke))?;
            self.run(&stmts, Grantor::Admin, None, LoginStep::Revoke)
                .await?;
            revoked.accounts.push(if host.is_empty() {
                user
            } else {
                format!("{user}@{host}")
            });
        }
        Ok(revoked)
    }

    /// Drop `login` with what it owns (Postgres: `DROP OWNED` in each
    /// database it has objects or grants in). Refused while it defines
    /// views, routines, triggers or events, or owns a database: those
    /// would be orphaned (MySQL only warns, 4005).
    ///
    /// # Errors
    /// [`LoginError::DefinerRemains`], [`LoginError::CannotSetRole`] when
    /// the admin may not act for it, or a failed step.
    pub(crate) async fn drop(&self, login: &OwnLogin) -> Result<(), LoginError> {
        let l = &login.0;
        let mut locked = self.lock(l).await?;
        let done = self.drop_locked(&mut locked, l).await;
        let unlocked = locked.unlock().await;
        done?;
        unlocked
    }

    async fn drop_locked(&self, locked: &mut Locked, l: &Login) -> Result<(), LoginError> {
        let e = self.emitter;
        let (databases, remains) = split_definers(
            locked
                .query(&e.definers_of_sql(l), LoginStep::ReadCatalog)
                .await?,
        );
        if !remains.is_empty() {
            return Err(LoginError::DefinerRemains {
                login: l.name().clone(),
                objects: remains,
            });
        }
        if let Some(drop_owned) = e.drop_owned_sql(l) {
            let refused = |err: LoginError| match err {
                LoginError::Step {
                    step: LoginStep::DropOwned,
                    ..
                } => LoginError::CannotSetRole {
                    role: l.name().clone(),
                },
                other => other,
            };
            // Here too: grants on shared objects (databases) go with any one.
            locked
                .exec(&drop_owned, LoginStep::DropOwned)
                .await
                .map_err(refused)?;
            let kind = self.pool.dialect().kind();
            for name in databases {
                let db = DbIdent::new(&name, kind)?;
                let pool = self
                    .admin
                    .connect_inside(&db)
                    .await
                    .map_err(|e| db_error(LoginStep::Connect, e))?;
                let done = exec(&pool, &drop_owned, LoginStep::DropOwned).await;
                pool.close().await;
                done.map_err(refused)?;
            }
        }
        locked
            .exec(&e.drop_login_sql(l), LoginStep::DropLogin)
            .await?;
        // A definer made after the read is orphaned now: report it.
        let (_, orphaned) = split_definers(
            locked
                .query(&e.definers_of_sql(l), LoginStep::ReadCatalog)
                .await?,
        );
        if orphaned.is_empty() {
            Ok(())
        } else {
            Err(LoginError::DefinerRemains {
                login: l.name().clone(),
                objects: orphaned,
            })
        }
    }

    /// Read-only: what `login` holds and reaches against `plan`.
    ///
    /// # Errors
    /// A failed catalog read (the admin needs SELECT on the catalogs).
    pub(crate) async fn check(
        &self,
        login: &Login,
        plan: &GrantPlan,
    ) -> Result<LoginReport, LoginError> {
        let mut inside = BTreeMap::new();
        let pool = match At::home_of(plan.scope()) {
            At::Server => &self.pool,
            At::Database(db) => self.inside(&mut inside, &db).await?,
        };
        let held = query(
            pool,
            &self.emitter.held_grants_sql(&self.caps, login),
            LoginStep::ReadCatalog,
        )
        .await;
        let reach = query(
            pool,
            &self.emitter.effective_reach_sql(&self.caps, login),
            LoginStep::ReadCatalog,
        )
        .await;
        for pool in inside.into_values() {
            pool.close().await;
        }
        let planned: Vec<PlannedNames> = plan
            .grants()
            .iter()
            .map(|g| self.emitter.planned_names(&self.caps, &g.on))
            .collect();
        Ok(compare(&planned, held?, reach?))
    }

    /// Revokes for extras on names a sibling grant can target.
    fn fix_sql(&self, extra: &[Held], plan: &GrantPlan, from: &ServerAccount) -> Vec<String> {
        let home = At::home_of(plan.scope());
        let mut out: Vec<String> = extra
            .iter()
            .filter_map(|h| crate::sql::server::SiblingName::new(h.container()).ok())
            .map(|name| GrantTarget::Sibling {
                name,
                home: home.clone(),
            })
            .filter_map(|t| self.emitter.revoke_sql(&self.caps, &t, from).ok())
            .flatten()
            .map(|s| s.sql)
            .collect();
        out.dedup();
        out
    }
}

/// `definers_of_sql` rows: databases to `DROP OWNED` in, and what blocks
/// the drop (`kind object`).
fn split_definers(rows: Vec<Row>) -> (Vec<String>, Vec<String>) {
    let mut databases = Vec::new();
    let mut remains = Vec::new();
    for (kind, object, _) in rows {
        if kind == "database" {
            databases.push(object);
        } else {
            remains.push(format!("{kind} {object}"));
        }
    }
    (databases, remains)
}

/// The admin's pinned connection, holding one login's lock.
struct Locked {
    conn: PoolConn,
    emitter: &'static dyn LoginEmitter,
    login: Login,
}

impl Locked {
    async fn exec(&mut self, sql: &str, step: LoginStep) -> Result<(), LoginError> {
        raw_execute_on(sql, Vec::new(), &mut self.conn)
            .await
            .map(drop)
            .map_err(|e| LoginError::at(step, &e))
    }

    async fn query<T>(
        &mut self,
        stmt: &CompiledStatement,
        step: LoginStep,
    ) -> Result<Vec<T>, LoginError>
    where
        T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
    {
        raw_query_on(&stmt.sql, stmt.params().to_vec(), &mut self.conn)
            .await
            .map_err(|e| LoginError::at(step, &e))
    }

    /// Release the lock; the connection closes as it drops.
    async fn unlock(mut self) -> Result<(), LoginError> {
        let stmt = self.emitter.login_unlock_sql(&self.login);
        let _: Vec<(Option<String>,)> = self.query(&stmt, LoginStep::Lock).await?;
        Ok(())
    }
}

async fn exec(pool: &Pool, sql: &str, step: LoginStep) -> Result<(), LoginError> {
    raw_execute_pool(sql, Vec::new(), pool)
        .await
        .map(drop)
        .map_err(|e| LoginError::at(step, &e))
}

async fn query<T>(
    pool: &Pool,
    stmt: &CompiledStatement,
    step: LoginStep,
) -> Result<Vec<T>, LoginError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    raw_query_pool(&stmt.sql, stmt.params().to_vec(), pool)
        .await
        .map_err(|e| LoginError::at(step, &e))
}

/// A server-admin failure at `step`, keeping only the driver's code.
fn db_error(step: LoginStep, e: TenantDbError) -> LoginError {
    match e {
        TenantDbError::Exec(e) => LoginError::at(step, &e),
        _ => LoginError::Step { step, code: None },
    }
}

#[cfg(test)]
#[path = "admin_tests.rs"]
mod tests;

#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
#[path = "admin_live_tests.rs"]
mod live_tests;
