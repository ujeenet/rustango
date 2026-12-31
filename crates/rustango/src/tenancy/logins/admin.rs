//! The per-tenant login service: ensure, rotate, drop, revoke and check a
//! tenant login through one admin connection, on any server backend.
//! Backend SQL comes from the emitter only; SQLite is [`LoginError::FileOnly`].

// Only Postgres schema mode calls it until database mode does.
#![cfg_attr(not(feature = "postgres"), allow(dead_code))]

use crate::migrate::v2::ledger::Ledger;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::core::tenant::Org;
use crate::sql::connect_diagnosis::{classify, ConnectFault};
use crate::sql::logins::{
    AdminStmt, Allowed, At, Defined, Grant, GrantTarget, Grantee, Held, LoginEmitter, Object,
    Planned, Privileges, Rebuild, ServerCaps, SourceRow, SOURCE_COLUMNS,
};
use crate::sql::server::{DbIdent, Login, LoginScope, Rights, ServerAccount};
use crate::sql::{
    raw_execute_on, raw_execute_pool, raw_query_on, raw_query_pool, CompiledStatement, DialectKind,
    ExecError, MaybeMyFromRow, MaybePgFromRow, MaybeSqliteFromRow, Pool, PoolConn,
};
use crate::tenancy::server_admin::{split_account, ServerAdmin, TenantDbError};
use crate::tenancy::TenancyError;

use super::{GrantPlan, KeptGrant, LoginError, LoginStep, TenantAuth, TenantLogin, TenantUrl};

/// How long a probe login and a saved server's admin get to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a login's lock is waited for, on every backend.
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(250);

/// One catalog row: `(kind, object, privilege)`.
type Row = (String, String, String);

/// A `definer_source_sql` row, four or six text columns wide.
type Four = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);
type Six = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// One object [`LoginAdmin::definer_plan`] found, and how it is recreated.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub(crate) struct DefinerRebuild {
    pub(crate) kind: Defined,
    pub(crate) name: String,
    pub(crate) rebuild: Rebuild,
}

/// What a run keeps of one object before it is rebuilt: enough to put it
/// back as it was, by the admin, should a run stop half way.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SavedDefiner {
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) restore: Vec<String>,
}

impl From<&DefinerRebuild> for SavedDefiner {
    fn from(d: &DefinerRebuild) -> Self {
        Self {
            kind: d.kind.as_str().to_owned(),
            name: d.name.clone(),
            restore: d.rebuild.restore.clone(),
        }
    }
}

/// Who makes the grants inside a tenant database: the admin, or the
/// owner of its objects (the migrator, holding them `WITH GRANT OPTION`).
#[derive(Clone, Copy)]
#[non_exhaustive]
pub(crate) enum Grantor<'p> {
    Admin,
    /// A pool inside the tenant's database, as the objects' owner.
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
    Owner(&'p Pool),
}

/// Where `ensure` logs in as the tenant to try its password.
#[derive(Clone, Copy)]
pub(crate) enum ProbeAt<'a> {
    /// The tenant's URL (database mode).
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
    Url(&'a TenantUrl),
    /// This pool's server and database (schema mode: the registry's).
    Beside(&'a Pool),
}

/// What schema mode must do before a tenant login may use its schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    /// The login is missing or lacks the schema: [`LoginAdmin::ensure`].
    Ensure,
    /// What the running login makes would not reach it: [`LoginAdmin::cover`].
    Cover,
    Ready,
}

/// One catalog read as the running login on `pool`: cheap enough for
/// every scoped pool build, so no admin is built for it.
///
/// # Errors
/// [`LoginError::FileOnly`] on SQLite, [`LoginError::BorrowedAdmin`] for
/// a scope without a schema, or a failed read.
pub(crate) async fn readiness(
    pool: &Pool,
    login: &Login,
    scope: &LoginScope,
) -> Result<Readiness, LoginError> {
    let e = pool.dialect().logins().ok_or(LoginError::FileOnly)?;
    let (_, schema) = scope.schema_parts().ok_or(LoginError::BorrowedAdmin)?;
    let stmt = e
        .schema_readiness_sql(login, schema)
        .map_err(|_| LoginError::BorrowedAdmin)?;
    let rows: Vec<(String,)> = query(pool, &stmt, LoginStep::ReadCatalog).await?;
    Ok(match rows.first().map(|(r,)| r.as_str()) {
        Some("ready") => Readiness::Ready,
        Some("cover") => Readiness::Cover,
        _ => Readiness::Ensure,
    })
}

/// The ledger tables a login that does not migrate must never be granted
/// rows on, even for a moment: [`Harden::LedgerReadOnly`] sets their rights.
fn ledger_tables(plan: &GrantPlan) -> Vec<String> {
    ledger_tables_for(plan.own_rights())
}

/// [`ledger_tables`] for a login with `own` rights on its scope.
pub(super) fn ledger_tables_for(own: Rights) -> Vec<String> {
    if own == Rights::Migrate {
        return Vec::new();
    }
    [Ledger::default_names(), Ledger::system()]
        .into_iter()
        .flat_map(|l| [l.table, l.events, l.progress, l.undo])
        .collect()
}

/// A login [`LoginAdmin::drop`] may drop: derived for the tenant, or a
/// pre-0.96 slug login. Never a shared one, which other tenants use.
#[derive(Debug, Clone)]
pub(crate) struct OwnLogin(Login);

impl OwnLogin {
    /// The tenant's derived login.
    pub(super) fn derived(login: &TenantLogin) -> Self {
        Self(login.login().clone())
    }

    /// The login rustango made with the database `record` names.
    ///
    /// # Errors
    /// A stored name no login may have.
    pub(crate) fn of_record(
        record: &crate::tenancy::TenantDatabase,
    ) -> Result<Option<Self>, TenancyError> {
        Ok(record.login()?.map(Self))
    }

    pub(crate) fn name(&self) -> &crate::sql::server::LoginName {
        self.0.name()
    }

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

/// What [`LoginAdmin::drop`] does with what the login owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DropData {
    /// Refuse while it owns anything ([`LoginError::OwnsData`]); its grants
    /// are revoked as their grantor. `DROP OWNED` would need the login's
    /// own privileges, which a CREATEROLE admin lacks.
    Keep,
    /// Drop its objects with it (Postgres `DROP OWNED`).
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
    Purge,
}

/// Other rustango targets, whose grants `ensure` takes back from a login.
/// Only [`Self::new`] builds one, and it leaves out the plan's own targets.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fleet(Vec<GrantTarget>);

impl Fleet {
    pub(crate) fn new(plan: &GrantPlan, targets: impl IntoIterator<Item = GrantTarget>) -> Self {
        let mut out: Vec<GrantTarget> = Vec::new();
        for t in targets {
            if !plan.grants().iter().any(|g| g.on == t) && !out.contains(&t) {
                out.push(t);
            }
        }
        Self(out)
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
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
    pub(crate) fn isolated(&self) -> bool {
        self.extra.is_empty() && self.missing.is_empty() && self.reach.is_empty()
    }
}

/// The ledgers a tenant login reads but never writes under a migrator
/// (8.1): before the plan's rules, as the first match wins.
fn ledger_rules(container: &str) -> Vec<Allowed> {
    let table = |t: &str| Object::Named(format!("{container}.{t}"));
    let mut out = Vec::new();
    for l in [Ledger::default_names(), Ledger::system()] {
        out.push(Allowed::new(
            &["table"],
            table(&l.table),
            Privileges::Only(vec!["SELECT"]),
        ));
        for t in [&l.events, &l.progress, &l.undo] {
            out.push(Allowed::new(
                &["table"],
                table(t),
                Privileges::Only(Vec::new()),
            ));
        }
    }
    out
}

/// `plan` as catalog rules, one [`Planned`] per grant.
fn plan_rules(emitter: &dyn LoginEmitter, caps: &ServerCaps, plan: &GrantPlan) -> Vec<Planned> {
    let ledgers = plan.own_rights() != Rights::Migrate;
    plan.grants()
        .iter()
        .map(|g| {
            let mut p = emitter.planned(caps, g);
            if let (true, GrantTarget::Own(_), Some(c)) = (ledgers, &g.on, p.tables_in.clone()) {
                let mut first = ledger_rules(&c);
                first.append(&mut p.allowed);
                p.allowed = first;
            }
            p
        })
        .collect()
}

/// Compare catalog rows to the plan: kind, object and privilege.
fn compare(planned: &[Planned], held: Vec<Held>, reach: Vec<Held>) -> LoginReport {
    let rules = || planned.iter().flat_map(|p| &p.allowed);
    let fits = |h: &Held| {
        rules()
            .find(|a| a.covers(h))
            .is_some_and(|a| a.allows(&h.privilege))
    };
    let missing = rules()
        .filter(|a| a.required && !held.iter().any(|h| a.covers(h)))
        .filter_map(|a| match &a.object {
            Object::Named(n) => Some(n.clone()),
            Object::Inside(_) => None,
        })
        .collect();
    let by_design = |h: &Held| planned.iter().any(|p| p.reach.contains(&h.object));
    let reach = reach
        .into_iter()
        .filter(|h| !(fits(h) || by_design(h)))
        .collect();
    LoginReport {
        extra: held.into_iter().filter(|h| !fits(h)).collect(),
        missing,
        reach,
    }
}

/// A `database` row is the same wherever it is read; finer rows only
/// where they live.
fn same_place(kind: &str, a: &At, b: &At) -> bool {
    kind == "database" || a == b
}

/// Whether `target` names an object the plan grants on.
fn meets(plan: &[Planned], target: &Planned) -> bool {
    target.allowed.iter().any(|a| {
        plan.iter().any(|p| {
            p.allowed.iter().any(|b| {
                matches!((&a.object, &b.object), (Object::Named(x), Object::Named(y)) if x == y)
                    && a.kinds
                        .iter()
                        .any(|k| b.kinds.contains(k) && same_place(k, &target.home, &p.home))
            })
        })
    })
}

/// The `extra` rows that sit on a fleet target, never one meeting the plan.
fn fleet_hits<'h>(plan: &[Planned], fleet: &[Planned], extra: &'h [Held]) -> Vec<&'h Held> {
    let Some(home) = plan.first().map(|p| &p.home) else {
        return Vec::new();
    };
    let others: Vec<&Planned> = fleet.iter().filter(|t| !meets(plan, t)).collect();
    extra
        .iter()
        .filter(|h| {
            others.iter().any(|t| {
                same_place(&h.kind, &t.home, home) && t.allowed.iter().any(|a| a.covers(h))
            })
        })
        .collect()
}

/// One row, `0`, `false` or `NULL` when the lock was not taken.
fn lock_taken(rows: &[(Option<String>,)]) -> bool {
    matches!(rows.first(), Some((Some(v),)) if v != "0" && v != "false")
}

/// A private step of `ensure`, chosen by backend and rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Harden {
    /// The ledgers stay read-only (MySQL: row rights per table instead).
    LedgerReadOnly,
    /// Postgres: PUBLIC loses TEMP and schema CREATE where the admin may.
    RevokePublicWrites,
    /// Refuse while the login or PUBLIC can still create objects.
    RefuseWritable,
}

/// None when the tenant login migrates: it creates what it uses.
fn hardening(kind: DialectKind, own: Rights) -> &'static [Harden] {
    match (kind, own) {
        (_, Rights::Migrate) | (DialectKind::Sqlite, _) => &[],
        (DialectKind::Postgres, _) => &[
            Harden::LedgerReadOnly,
            Harden::RevokePublicWrites,
            Harden::RefuseWritable,
        ],
        (DialectKind::Mysql, _) => &[Harden::LedgerReadOnly],
    }
}

/// Where `who` may create objects in `on`'s database.
pub(super) async fn writable(
    e: &dyn LoginEmitter,
    on: &mut On<'_>,
    who: Grantee<'_>,
) -> Result<Vec<Held>, LoginError> {
    let Some(q) = e.writable_by_sql(who) else {
        return Ok(Vec::new());
    };
    let rows: Vec<Row> = on.query(&q, LoginStep::Harden).await?;
    Ok(rows.into_iter().map(Held::from).collect())
}

/// PUBLIC's TEMP and schema CREATE taken back where `on`'s login may. A
/// tenant beside this one may revoke the same grant at once: its `XX000`
/// means it went first.
pub(super) async fn revoke_public_writes(
    e: &dyn LoginEmitter,
    caps: &ServerCaps,
    on: &mut On<'_>,
) -> Result<(), LoginError> {
    let mut tries = 0;
    loop {
        let mut done = Ok(());
        for h in writable(e, on, Grantee::Public).await? {
            for sql in e.revoke_held_sql(caps, &h, Grantee::Public) {
                done = on.exec(&sql, LoginStep::Harden).await;
                if done.is_err() {
                    break;
                }
            }
        }
        tries += 1;
        match done {
            Err(LoginError::Step { code: Some(c), .. }) if c == "XX000" && tries < 3 => {}
            other => return other,
        }
    }
}

/// Refuse when PUBLIC (`public`) or the login (`own`) may create objects.
pub(crate) fn can_create(
    emitter: &dyn LoginEmitter,
    caps: &ServerCaps,
    who: &str,
    public: &[Held],
    own: &[Held],
    account: Option<&ServerAccount>,
) -> Result<(), LoginError> {
    let mut objects = Vec::new();
    let mut fix_sql = Vec::new();
    for h in public {
        objects.push(h.text());
        fix_sql.extend(emitter.revoke_held_sql(caps, h, Grantee::Public));
    }
    for h in own.iter().filter(|h| !public.contains(h)) {
        objects.push(h.text());
        if let Some(a) = account {
            fix_sql.extend(emitter.revoke_held_sql(caps, h, Grantee::Account(a)));
        }
    }
    if objects.is_empty() {
        return Ok(());
    }
    Err(LoginError::CanCreate {
        who: who.to_owned(),
        objects,
        fix_sql,
    })
}

/// `definers_of_sql` rows, sorted by what each means for a drop.
#[derive(Debug, Default, PartialEq, Eq)]
struct Blockers {
    /// Other databases to `DROP OWNED` in; the current one is left out.
    elsewhere: Vec<String>,
    /// Databases the login owns.
    owns: Vec<String>,
    /// Objects that run as the login (`kind object`).
    defines: Vec<String>,
}

fn blockers(rows: Vec<Row>) -> Blockers {
    let mut b = Blockers::default();
    for (kind, object, extra) in rows {
        match kind.as_str() {
            "database" if extra == "here" => {}
            "database" => b.elsewhere.push(object),
            "owner" => b.owns.push(object),
            _ => b.defines.push(format!("{kind} {object}")),
        }
    }
    b
}

/// What [`DropData::Keep`] revokes of `held_grants_sql` rows: grants
/// only. Attributes and memberships go with the login itself.
fn drop_revokes(
    emitter: &dyn LoginEmitter,
    caps: &ServerCaps,
    login: &Login,
    rows: Vec<Row>,
) -> Vec<String> {
    let account = login.account();
    rows.into_iter()
        .map(Held::from)
        .filter(|h| !matches!(h.kind.as_str(), "attribute" | "member"))
        .flat_map(|h| emitter.revoke_held_sql(caps, &h, Grantee::Account(&account)))
        .collect()
}

/// What `revoke_target` runs for `rows` of `(grantee, kind, object,
/// privilege)`: GRANT OPTION last, PUBLIC and `me` left out.
fn revoke_plan(
    emitter: &dyn LoginEmitter,
    caps: &ServerCaps,
    me: &ServerAccount,
    rows: Vec<(String, String, String, String)>,
) -> (Revoked, Vec<String>) {
    let mut revoked = Revoked::default();
    let mut rows: Vec<(ServerAccount, Held)> = rows
        .into_iter()
        .filter_map(|(grantee, kind, object, privilege)| {
            let Some(account) = emitter.account_of(&grantee) else {
                revoked.public = true;
                return None;
            };
            let mine = account.user == me.user && (me.host.is_none() || account.host == me.host);
            (!mine).then(|| (account, Held::new(&kind, &object, &privilege)))
        })
        .collect();
    rows.sort_by_key(|(_, h)| h.privilege == "GRANT OPTION");
    let mut stmts = Vec::new();
    for (account, held) in &rows {
        stmts.extend(emitter.revoke_held_sql(caps, held, Grantee::Account(account)));
        let name = match &account.host {
            Some(host) => format!("{}@{host}", account.user),
            None => account.user.clone(),
        };
        if !revoked.accounts.contains(&name) {
            revoked.accounts.push(name);
        }
    }
    (revoked, stmts)
}

/// A target as an operator names it.
fn target_name(t: &GrantTarget) -> String {
    match t {
        GrantTarget::Sibling { name, .. } => name.as_str().to_owned(),
        GrantTarget::ExtensionSchema(schema) => schema.clone(),
        GrantTarget::Own(scope) => match (scope.schema_parts(), scope.db()) {
            (Some((_, schema)), _) => schema.to_owned(),
            (None, Some(db)) => db.as_str().to_owned(),
            (None, None) => String::new(),
        },
    }
}

/// What `ensure` did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct Ensured {
    pub(crate) created: bool,
    /// The login refused its derived password and was given it again.
    pub(crate) password_reset: bool,
    /// Revokes of grants on other rustango targets.
    pub(crate) revoked: Vec<String>,
    pub(crate) report: LoginReport,
}

/// What `rotate` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
pub(crate) enum Rotated {
    /// The old password works until `discard_old` (MySQL 8.0.14+).
    Retained,
    /// The old password stopped working at once.
    Replaced,
}

/// What `discard_old` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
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
    /// It logged in but could not create and drop a table.
    CannotCreate,
}

/// A table name the create probe may use once.
fn probe_table() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!("rgo_login_probe_{:x}{nanos:x}", std::process::id())
}

/// Admin pools inside tenant databases, opened once per operation.
type Inside = BTreeMap<String, Pool>;

async fn close_all(inside: Inside) {
    for pool in inside.into_values() {
        pool.close().await;
    }
}

/// A tenant's login service on one server.
pub(crate) struct LoginAdmin {
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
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

    /// The service over the registry's pool, for Postgres schema tenants.
    /// Other backends need an admin pool of their own, whose statement
    /// logging is off: login statements there carry the password.
    ///
    /// # Errors
    /// [`LoginError::FileOnly`] on SQLite, [`LoginError::BorrowedAdmin`]
    /// on MySQL, or a failed caps read.
    pub(crate) async fn over(slug: &str, pool: &Pool) -> Result<Self, LoginError> {
        if pool.dialect().logins().is_none() {
            return Err(LoginError::FileOnly);
        }
        if pool.dialect().kind() != DialectKind::Postgres {
            return Err(LoginError::BorrowedAdmin);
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

    /// The server admin this service runs on.
    pub(crate) fn server(&self) -> &ServerAdmin {
        &self.admin
    }

    /// Close the admin connection; a pool given to [`Self::over`] stays open.
    pub(crate) async fn close(self) {
        self.admin.close().await;
    }

    /// Lock `login` on one pinned admin connection, trying until
    /// [`LOCK_WAIT`] has passed.
    async fn lock(&self, login: &Login) -> Result<Locked, LoginError> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| LoginError::at(LoginStep::Lock, &e))?;
        // Closed when dropped: a run stopped half way never hands a held
        // lock, or session state, to the next borrower.
        conn.close_on_drop();
        conn.end_when_silent().await;
        let mut locked = Locked {
            conn,
            emitter: self.emitter,
            login: login.clone(),
        };
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            let taken: Vec<(Option<String>,)> = locked
                .query(&self.emitter.login_lock_sql(login), LoginStep::Lock)
                .await?;
            if lock_taken(&taken) {
                return Ok(locked);
            }
            if Instant::now() >= deadline {
                return Err(LoginError::LockBusy {
                    login: login.name().clone(),
                });
            }
            tokio::time::sleep(LOCK_POLL).await;
        }
    }

    /// Create the login if needed, grant exactly `plan`, lock it down for
    /// its rights, give it its derived password when it refuses it, then
    /// check. Grants on `fleet` targets are revoked; other extras refuse.
    /// The lock is held throughout.
    ///
    /// # Errors
    /// [`LoginError::ExtraRights`] / [`LoginError::MissingRights`] with
    /// their fix, [`LoginError::CanCreate`], [`LoginError::LockBusy`],
    /// [`LoginError::LoginRefused`], or a failed [`LoginError::Step`].
    pub(crate) async fn ensure(
        &self,
        login: &TenantLogin,
        plan: &GrantPlan,
        grantor: Grantor<'_>,
        probe: ProbeAt<'_>,
        fleet: &Fleet,
    ) -> Result<Ensured, LoginError> {
        let mut locked = self.lock(login.login()).await?;
        // Boxed, as in `cover` and `drop`: pool builds would else pass the
        // type depth limit.
        let done =
            Box::pin(self.ensure_locked(&mut locked, login, plan, grantor, probe, fleet)).await;
        let unlocked = locked.unlock().await;
        let ensured = done?;
        unlocked?;
        Ok(ensured)
    }

    /// [`Self::ensure`] under the lock.
    async fn ensure_locked(
        &self,
        locked: &mut Locked,
        login: &TenantLogin,
        plan: &GrantPlan,
        grantor: Grantor<'_>,
        probe: ProbeAt<'_>,
        fleet: &Fleet,
    ) -> Result<Ensured, LoginError> {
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
        let except = ledger_tables(plan);
        // The own grant last: its schema USAGE is what `readiness` reads.
        for grant in plan.grants().iter().rev() {
            self.grant_objects(grant, &account, grantor, &except, locked)
                .await?;
            let stmts = e
                .grant_sql(&self.caps, grant, &account)
                .map_err(|_| LoginError::Step {
                    step: LoginStep::Grant,
                    code: None,
                })?;
            self.run(&stmts, grantor, locked, LoginStep::Grant).await?;
        }
        let steps = hardening(self.pool.dialect().kind(), plan.own_rights());
        if !steps.is_empty() {
            let mut inside = Inside::new();
            let done = async {
                let mut on = self.home(plan, grantor, locked, &mut inside).await?;
                self.harden(steps, l, plan, &mut on).await
            }
            .await;
            close_all(inside).await;
            done?;
        }
        // Altered only when refused.
        let mut password_reset = false;
        let create = plan.own_rights() == Rights::Migrate;
        let mut probed = self.probe(login, probe, create).await?;
        if let Probe::WrongPassword = probed {
            // Servers still on the previous secret keep their password, as in
            // `rotate_from`. An unknown password is never kept.
            let keep = match login.on_previous() {
                Some(old) if self.rotated(l) == Rotated::Retained => {
                    self.logs_in(&old, probe).await?
                }
                _ => false,
            };
            self.alter_password(locked, login, keep).await?;
            password_reset = true;
            probed = self.probe(login, probe, create).await?;
            if let Probe::WrongPassword = probed {
                return Err(LoginError::SecretMismatch {
                    login: l.name().clone(),
                });
            }
        }
        let rules = plan_rules(e, &self.caps, plan);
        if let Probe::CannotCreate = probed {
            return Err(self.cannot_create(l, plan));
        }
        let fleet: Vec<Planned> = fleet
            .0
            .iter()
            .map(|t| e.planned(&self.caps, &Grant::new(t.clone(), Rights::Migrate)))
            .collect();
        let mut inside = Inside::new();
        let done = async {
            let mut on = self.home(plan, Grantor::Admin, locked, &mut inside).await?;
            let report = self.read_report(&mut on, l, plan).await?;
            let revoked: Vec<String> = fleet_hits(&rules, &fleet, &report.extra)
                .into_iter()
                .flat_map(|h| e.revoke_held_sql(&self.caps, h, Grantee::Account(&account)))
                .collect();
            if revoked.is_empty() {
                return Ok::<_, LoginError>((report, revoked));
            }
            for sql in &revoked {
                on.exec(sql, LoginStep::Revoke).await?;
            }
            Ok((self.read_report(&mut on, l, plan).await?, revoked))
        }
        .await;
        close_all(inside).await;
        let (report, revoked) = done?;
        if !report.missing.is_empty() {
            let fix_sql = self.grant_fix(plan, &rules, &report.missing, &account);
            return Err(LoginError::MissingRights {
                login: l.name().clone(),
                missing: report.missing,
                fix_sql,
            });
        }
        if !report.extra.is_empty() {
            return Err(LoginError::ExtraRights {
                login: l.name().clone(),
                extra: report.extra.iter().map(Held::text).collect(),
                fix_sql: report
                    .extra
                    .iter()
                    .flat_map(|h| e.revoke_held_sql(&self.caps, h, Grantee::Account(&account)))
                    .collect(),
            });
        }
        Ok(Ensured {
            created,
            password_reset,
            revoked,
            report,
        })
    }

    /// The grants that give the `missing` names.
    fn grant_fix(
        &self,
        plan: &GrantPlan,
        rules: &[Planned],
        missing: &[String],
        to: &ServerAccount,
    ) -> Vec<String> {
        plan.grants()
            .iter()
            .zip(rules)
            .filter(|(_, p)| {
                p.allowed.iter().any(|a| {
                    a.required && matches!(&a.object, Object::Named(n) if missing.contains(n))
                })
            })
            .filter_map(|(g, _)| self.emitter.grant_sql(&self.caps, g, to).ok())
            .flatten()
            .map(|s| s.sql)
            .collect()
    }

    /// Grants on the existing objects `grant` covers that the grantor may
    /// grant, made where it runs.
    async fn grant_objects(
        &self,
        grant: &Grant,
        to: &ServerAccount,
        grantor: Grantor<'_>,
        except: &[String],
        locked: &mut Locked,
    ) -> Result<(), LoginError> {
        let Some(q) = self.emitter.grantable_sql(grant, except) else {
            return Ok(());
        };
        let mut inside = Inside::new();
        let done = async {
            let mut on = self.at(&q.at, grantor, locked, &mut inside).await?;
            let rows: Vec<Row> = on.query(&q.stmt, LoginStep::Grant).await?;
            for sql in self.emitter.object_grants_sql(grant, to, &rows) {
                on.exec(&sql, LoginStep::Grant).await?;
            }
            Ok::<_, LoginError>(())
        }
        .await;
        close_all(inside).await;
        done
    }

    /// Let `login` reach what this admin's login makes in the plan's
    /// schemas, now and later, beside the login that ran [`Self::ensure`]
    /// (an app login beside a migrator): default privileges hold per
    /// creating login. No login DDL, so no CREATEROLE.
    ///
    /// # Errors
    /// [`LoginError::LockBusy`], or a failed [`LoginError::Step`].
    pub(crate) async fn cover(&self, login: &Login, plan: &GrantPlan) -> Result<(), LoginError> {
        let mut locked = self.lock(login).await?;
        let account = login.account();
        let except = ledger_tables(plan);
        let done = Box::pin(async {
            for grant in plan.grants() {
                self.grant_objects(grant, &account, Grantor::Admin, &except, &mut locked)
                    .await?;
                let stmts = self.emitter.defaults_sql(grant, &account);
                self.run(&stmts, Grantor::Admin, &mut locked, LoginStep::Grant)
                    .await?;
            }
            Ok::<_, LoginError>(())
        })
        .await;
        let unlocked = locked.unlock().await;
        done?;
        unlocked
    }

    /// Take TEMP and schema CREATE from PUBLIC where this login may, then
    /// refuse while PUBLIC can still create anything. Replicas booting at
    /// once revoke the same grants; one that went first is no failure.
    ///
    /// # Errors
    /// [`LoginError::CanCreate`] with the owner's fix, or a failed step.
    pub(crate) async fn harden_public(&self) -> Result<(), LoginError> {
        let mut on = On::Pool(&self.pool);
        Box::pin(revoke_public_writes(self.emitter, &self.caps, &mut on)).await?;
        let public = writable(self.emitter, &mut on, Grantee::Public).await?;
        can_create(self.emitter, &self.caps, "every role", &public, &[], None)
    }

    /// Where a statement placed `at` runs while `locked` is held: on the
    /// server, its pinned connection, as a pool of one would else wait on
    /// itself; in a database, the grantor's pool there.
    async fn at<'a>(
        &'a self,
        at: &At,
        grantor: Grantor<'a>,
        locked: &'a mut Locked,
        inside: &'a mut Inside,
    ) -> Result<On<'a>, LoginError> {
        Ok(match (at, grantor) {
            (At::Server, _) => On::Locked(locked),
            (At::Database(_), Grantor::Owner(pool)) => On::Pool(pool),
            (At::Database(db), Grantor::Admin) => On::Pool(self.inside(inside, db).await?),
        })
    }

    /// Where the tenant's schemas live, as `grantor`.
    async fn home<'a>(
        &'a self,
        plan: &GrantPlan,
        grantor: Grantor<'a>,
        locked: &'a mut Locked,
        inside: &'a mut Inside,
    ) -> Result<On<'a>, LoginError> {
        self.at(&At::home_of(plan.scope()), grantor, locked, inside)
            .await
    }

    /// The private steps of `ensure` for the plan's rights, on `on`.
    async fn harden(
        &self,
        steps: &[Harden],
        login: &Login,
        plan: &GrantPlan,
        on: &mut On<'_>,
    ) -> Result<(), LoginError> {
        for step in steps {
            match step {
                Harden::LedgerReadOnly => {
                    let schema = plan.scope().schema_parts().map(|(_, s)| s);
                    on.lock_down_ledgers(schema, login.name().as_str()).await?;
                }
                Harden::RevokePublicWrites => {
                    revoke_public_writes(self.emitter, &self.caps, on).await?
                }
                Harden::RefuseWritable => {
                    let account = login.account();
                    let public = writable(self.emitter, on, Grantee::Public).await?;
                    let own = writable(self.emitter, on, Grantee::Account(&account)).await?;
                    can_create(
                        self.emitter,
                        &self.caps,
                        &format!("login `{}` or PUBLIC", login.name()),
                        &public,
                        &own,
                        Some(&account),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Log in as `login` and run one query; with `create`, also create and
    /// drop a table. A database the login may not open yet (MySQL 1044
    /// before the migrator's first table) still proves the password.
    async fn probe(
        &self,
        login: &TenantLogin,
        at: ProbeAt<'_>,
        create: bool,
    ) -> Result<Probe, LoginError> {
        let connected = match at {
            ProbeAt::Url(url) => {
                let url = url.with_login(login);
                Pool::connect_diagnosed(url.expose(), CONNECT_TIMEOUT)
                    .await
                    .map_err(|d| d.fault)
            }
            ProbeAt::Beside(pool) => pool
                .connect_as(login.name(), login.current().expose(), CONNECT_TIMEOUT)
                .await
                .map_err(|e| classify("", &e)),
        };
        let pool = match connected {
            Ok(pool) => pool,
            Err(ConnectFault::AuthFailed) => return Ok(Probe::WrongPassword),
            Err(ConnectFault::NoSuchDatabase) => return Ok(Probe::Ok),
            Err(ConnectFault::LoginNotAllowed) => {
                return Err(LoginError::LoginRefused {
                    login: login.login().name().clone(),
                })
            }
            // The fault only: the driver's text may echo the URL.
            Err(fault) => {
                return Err(LoginError::ProbeFailed {
                    login: login.login().name().clone(),
                    fault,
                })
            }
        };
        // Run, not decoded: `SELECT 1` is INT4 on Postgres, BIGINT on MySQL.
        let one = raw_execute_pool("SELECT 1", Vec::new(), &pool).await;
        let made = match (&one, create) {
            (Ok(_), true) => {
                let [make, drop] = self.emitter.probe_table_sql(&probe_table());
                match raw_execute_pool(&make, Vec::new(), &pool).await {
                    Ok(_) => raw_execute_pool(&drop, Vec::new(), &pool).await.is_ok(),
                    Err(_) => false,
                }
            }
            _ => true,
        };
        pool.close().await;
        one.map_err(|e| LoginError::at(LoginStep::Connect, &e))?;
        Ok(if made { Probe::Ok } else { Probe::CannotCreate })
    }

    /// The login cannot create in its own database: the own grant fixes it.
    fn cannot_create(&self, login: &Login, plan: &GrantPlan) -> LoginError {
        let own = target_name(&plan.grants()[0].on);
        let fix_sql = self
            .emitter
            .grant_sql(&self.caps, &plan.grants()[0], &login.account())
            .map(|stmts| stmts.into_iter().map(|s| s.sql).collect())
            .unwrap_or_default();
        LoginError::MissingRights {
            login: login.name().clone(),
            missing: vec![format!("CREATE in {own}")],
            fix_sql,
        }
    }

    /// Run `stmts` where each says ([`Self::at`]).
    async fn run(
        &self,
        stmts: &[AdminStmt],
        grantor: Grantor<'_>,
        locked: &mut Locked,
        step: LoginStep,
    ) -> Result<(), LoginError> {
        let mut inside = Inside::new();
        let mut out = Ok(());
        for s in stmts {
            let done = match self.at(&s.at, grantor, locked, &mut inside).await {
                Ok(mut on) => on.exec(&s.sql, step).await,
                Err(e) => Err(e),
            };
            if let Err(e) = done {
                out = Err(e);
                break;
            }
        }
        close_all(inside).await;
        out
    }

    /// The admin pool inside `db`, opened once per operation.
    async fn inside<'m>(&self, open: &'m mut Inside, db: &DbIdent) -> Result<&'m Pool, LoginError> {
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

    /// The account this admin runs as.
    async fn me(&self) -> Result<ServerAccount, LoginError> {
        let d = self.pool.dialect();
        let refused = LoginError::Step {
            step: LoginStep::ReadCatalog,
            code: None,
        };
        let Some(sql) = d.current_account_sql() else {
            return Err(refused);
        };
        let rows: Vec<(String,)> = raw_query_pool(sql, Vec::new(), &self.pool)
            .await
            .map_err(|e| LoginError::at(LoginStep::ReadCatalog, &e))?;
        let (account,) = rows.into_iter().next().ok_or(refused)?;
        Ok(split_account(&account, d.kind() == DialectKind::Mysql))
    }

    /// Give `login` its current password; the old one stays valid until
    /// [`Self::discard_old`] where the server keeps two (MySQL 8.0.14+).
    /// Not to be repeated there: a second run keeps the new password as the
    /// old one. [`Self::rotate_from`] may be.
    ///
    /// # Errors
    /// [`LoginError::NotEnsured`] for a missing login, or a failed step.
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
    pub(crate) async fn rotate(&self, login: &TenantLogin) -> Result<Rotated, LoginError> {
        let mut locked = self.lock(login.login()).await?;
        let done = async {
            self.refuse_missing(&mut locked, login.login()).await?;
            self.alter_password(&mut locked, login, true).await
        }
        .await;
        let unlocked = locked.unlock().await;
        done?;
        unlocked?;
        Ok(self.rotated(login.login()))
    }

    /// [`Self::rotate`] that a run repeated after a failure may call again:
    /// `old`, the same login on the password pods may still use, keeps working.
    ///
    /// # Errors
    /// As [`Self::rotate`], or a failed probe login.
    pub(crate) async fn rotate_from(
        &self,
        old: Option<&TenantLogin>,
        login: &TenantLogin,
        at: ProbeAt<'_>,
    ) -> Result<Rotated, LoginError> {
        let rotated = self.rotated(login.login());
        if rotated == Rotated::Replaced {
            return self.rotate(login).await;
        }
        let mut locked = self.lock(login.login()).await?;
        let done = Box::pin(async {
            self.refuse_missing(&mut locked, login.login()).await?;
            if !self.logs_in(login, at).await? {
                return self.alter_password(&mut locked, login, true).await;
            }
            let old = match old {
                Some(old) if self.logs_in(old, at).await? => Some(old),
                _ => None,
            };
            // Main or kept, the server does not say: made the main one, and
            // without RETAIN the kept one stays as it is.
            self.alter_password(&mut locked, login, false).await?;
            match old {
                // It was the kept one, and `old` the main: both back, swapped.
                Some(old) if !self.logs_in(old, at).await? => {
                    self.alter_password(&mut locked, old, true).await?;
                    self.alter_password(&mut locked, login, true).await
                }
                _ => Ok(()),
            }
        })
        .await;
        let unlocked = locked.unlock().await;
        done?;
        unlocked?;
        Ok(rotated)
    }

    /// Whether the server takes `login`'s password, main or kept.
    async fn logs_in(&self, login: &TenantLogin, at: ProbeAt<'_>) -> Result<bool, LoginError> {
        let probe = self.probe(login, at, false).await?;
        Ok(!matches!(probe, Probe::WrongPassword))
    }

    async fn refuse_missing(&self, locked: &mut Locked, login: &Login) -> Result<(), LoginError> {
        let exists: Vec<(i64,)> = locked
            .query(
                &self.emitter.login_exists_sql(login),
                LoginStep::SetPassword,
            )
            .await?;
        if exists.first().is_none_or(|(n,)| *n == 0) {
            return Err(LoginError::NotEnsured {
                slug: self.slug.clone(),
            });
        }
        Ok(())
    }

    /// Set `login`'s password; `retain` keeps the main one it replaces.
    async fn alter_password(
        &self,
        locked: &mut Locked,
        login: &TenantLogin,
        retain: bool,
    ) -> Result<(), LoginError> {
        let (l, password) = (login.login(), login.current());
        let sql = self
            .emitter
            .alter_login_password_sql(&self.caps, l, password, retain);
        locked.exec(&sql, LoginStep::SetPassword).await
    }

    /// What a rotation does with the old password on this server.
    fn rotated(&self, login: &Login) -> Rotated {
        match self.emitter.discard_old_password_sql(&self.caps, login) {
            Some(_) => Rotated::Retained,
            None => Rotated::Replaced,
        }
    }

    /// Forget the password [`Self::rotate`] retained.
    ///
    /// # Errors
    /// A failed step.
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
    pub(crate) async fn discard_old(&self, login: &Login) -> Result<Discarded, LoginError> {
        match self.emitter.discard_old_password_sql(&self.caps, login) {
            Some(sql) => {
                exec(&self.pool, &sql, LoginStep::DiscardOldPassword).await?;
                Ok(Discarded::Done)
            }
            None => Ok(Discarded::NotApplicable),
        }
    }

    /// Revoke every login's grants on `target`, the admin's own and the
    /// owner's excepted, then read again: at a sibling's purge and claim,
    /// so a reclaimed name inherits none (MySQL keeps grants after `DROP
    /// DATABASE`).
    ///
    /// # Errors
    /// [`LoginError::GrantsRemain`] when a grant outlives its revoke, or a
    /// failed step.
    pub(crate) async fn revoke_target(&self, target: &GrantTarget) -> Result<Revoked, LoginError> {
        let q = self
            .emitter
            .grants_on_sql(&self.caps, target)
            .map_err(|_| LoginError::Step {
                step: LoginStep::ReadCatalog,
                code: None,
            })?;
        let me = self.me().await?;
        let mut inside = Inside::new();
        let done = async {
            let on = match &q.at {
                At::Server => &self.pool,
                At::Database(db) => self.inside(&mut inside, db).await?,
            };
            let rows = query(on, &q.stmt, LoginStep::ReadCatalog).await?;
            let (revoked, stmts) = revoke_plan(self.emitter, &self.caps, &me, rows);
            for sql in &stmts {
                exec(on, sql, LoginStep::Revoke).await?;
            }
            let left = query(on, &q.stmt, LoginStep::ReadCatalog).await?;
            let (_, still) = revoke_plan(self.emitter, &self.caps, &me, left);
            if !still.is_empty() {
                return Err(LoginError::GrantsRemain {
                    target: target_name(target),
                    grants: still,
                });
            }
            Ok(revoked)
        }
        .await;
        close_all(inside).await;
        done
    }

    /// Drop `login`. Refused while it defines views, routines, triggers or
    /// events (MySQL only warns, 4005), owns a database, or, unless
    /// [`DropData::Purge`], owns objects (Postgres). Every check runs
    /// before the first `DROP OWNED`.
    ///
    /// # Errors
    /// [`LoginError::Protected`], [`LoginError::DefinerRemains`],
    /// [`LoginError::OwnsDatabase`], [`LoginError::OwnsData`],
    /// [`LoginError::GrantedByOthers`] for rights this admin may not revoke,
    /// [`LoginError::CannotSetRole`] when the admin may not act for it, or
    /// a failed step.
    pub(crate) async fn drop(&self, login: &OwnLogin, data: DropData) -> Result<(), LoginError> {
        let l = &login.0;
        let me = self.me().await?;
        if me.user == l.name().as_str() || self.admin.is_protected(l.name().as_str()) {
            return Err(LoginError::Protected {
                login: l.name().clone(),
            });
        }
        let mut locked = self.lock(l).await?;
        let mut inside = Inside::new();
        let done = Box::pin(self.drop_locked(&mut locked, l, data, &mut inside)).await;
        close_all(inside).await;
        let unlocked = locked.unlock().await;
        done?;
        unlocked
    }

    async fn drop_locked(
        &self,
        locked: &mut Locked,
        l: &Login,
        data: DropData,
        inside: &mut Inside,
    ) -> Result<(), LoginError> {
        let e = self.emitter;
        // Postgres checks its rights over the role before IF EXISTS: with
        // no login, touch nothing.
        let exists: Vec<(i64,)> = locked
            .query(&e.login_exists_sql(l), LoginStep::ReadCatalog)
            .await?;
        if exists.first().is_none_or(|(n,)| *n == 0) {
            return Ok(());
        }
        let b = blockers(
            locked
                .query(&e.definers_of_sql(l), LoginStep::ReadCatalog)
                .await?,
        );
        if !b.defines.is_empty() {
            return Err(LoginError::DefinerRemains {
                login: l.name().clone(),
                objects: b.defines,
            });
        }
        if !b.owns.is_empty() {
            return Err(LoginError::OwnsDatabase {
                login: l.name().clone(),
                databases: b.owns,
            });
        }
        let kind = self.pool.dialect().kind();
        let elsewhere = b
            .elsewhere
            .iter()
            .map(|n| DbIdent::new(n, kind))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(drop_owned) = e.drop_owned_sql(l) {
            // Every database opened and read before anything is dropped.
            for db in &elsewhere {
                self.inside(inside, db).await?;
            }
            if let (DropData::Keep, Some(owned)) = (data, e.owned_by_sql(l)) {
                let mut rows: Vec<Row> = locked.query(&owned, LoginStep::ReadCatalog).await?;
                for db in &elsewhere {
                    rows.extend(
                        query::<Row>(&inside[db.as_str()], &owned, LoginStep::ReadCatalog).await?,
                    );
                }
                if !rows.is_empty() {
                    return Err(LoginError::OwnsData {
                        login: l.name().clone(),
                        objects: rows
                            .into_iter()
                            .map(|(k, o, _)| format!("{k} {o}"))
                            .collect(),
                    });
                }
            }
            let refused = |err: LoginError| match err {
                LoginError::Step {
                    step: LoginStep::DropOwned,
                    ..
                } => LoginError::CannotSetRole {
                    role: l.name().clone(),
                },
                other => other,
            };
            if data == DropData::Keep {
                let mut kept = self.take_back(&mut On::Locked(locked), l).await?;
                for db in &elsewhere {
                    let on = &mut On::Pool(&inside[db.as_str()]);
                    for (on_server, grant) in self.take_back(on, l).await? {
                        if !kept.iter().any(|(s, k)| *s && k.sql == grant.sql) {
                            kept.push((on_server, grant));
                        }
                    }
                }
                if !kept.is_empty() {
                    return Err(LoginError::GrantedByOthers {
                        login: l.name().clone(),
                        grants: kept.into_iter().map(|(_, grant)| grant).collect(),
                    });
                }
            } else {
                // Here too: grants on shared objects (databases) go with any one.
                locked
                    .exec(&drop_owned, LoginStep::DropOwned)
                    .await
                    .map_err(refused)?;
                for db in &elsewhere {
                    exec(&inside[db.as_str()], &drop_owned, LoginStep::DropOwned)
                        .await
                        .map_err(refused)?;
                }
            }
        }
        locked
            .exec(&e.drop_login_sql(l), LoginStep::DropLogin)
            .await?;
        // A definer made after the read is orphaned now: report it.
        let after = blockers(
            locked
                .query(&e.definers_of_sql(l), LoginStep::ReadCatalog)
                .await?,
        );
        if after.defines.is_empty() {
            Ok(())
        } else {
            Err(LoginError::DefinerRemains {
                login: l.name().clone(),
                objects: after.defines,
            })
        }
    }

    /// Revoke what `l` holds where `on` runs. Returns the grants that stay:
    /// only the login that made a grant, or whose default privileges name
    /// `l`, may take it back. `true` for one on a database itself, which
    /// every database lists.
    async fn take_back(
        &self,
        on: &mut On<'_>,
        l: &Login,
    ) -> Result<Vec<(bool, KeptGrant)>, LoginError> {
        let e = self.emitter;
        let held = e.held_grants_sql(&self.caps, l);
        let rows: Vec<Row> = on.query(&held, LoginStep::ReadCatalog).await?;
        let revokes = drop_revokes(e, &self.caps, l, rows);
        if revokes.is_empty() {
            return Ok(Vec::new());
        }
        for sql in &revokes {
            // Go on past a refusal; the second read has the last word.
            if let Err(e) = on.exec(sql, LoginStep::Revoke).await {
                tracing::debug!(target: "rustango::tenancy", login = %l.name(), error = %e, "revoke refused");
            }
        }
        let Some(grantors) = e.held_grantors_sql(l) else {
            return Ok(Vec::new());
        };
        let rows: Vec<(String, String, String, String, String)> =
            on.query(&grantors, LoginStep::ReadCatalog).await?;
        let mut kept = Vec::new();
        for (kind, object, privilege, grantor, database) in rows {
            let on_server = kind == "database";
            for sql in drop_revokes(e, &self.caps, l, vec![(kind, object, privilege)]) {
                let grant = KeptGrant {
                    database: database.clone(),
                    sql: e.as_role_sql(&grantor, &sql).unwrap_or(sql),
                    grantor: grantor.clone(),
                };
                kept.push((on_server, grant));
            }
        }
        Ok(kept)
    }

    /// [`Self::drop`] for a login nobody uses any more. One that has to
    /// stay may not log in with its old password: [`LoginError::Kept`]. One
    /// that owns something is left on: it may serve another database.
    ///
    /// # Errors
    /// [`LoginError::Kept`] with the reason [`Self::drop`] gave.
    pub(crate) async fn retire(&self, login: &OwnLogin) -> Result<(), LoginError> {
        let Err(source) = self.drop(login, DropData::Keep).await else {
            return Ok(());
        };
        // The admin's own login, which must keep working.
        if matches!(source, LoginError::Protected { .. }) {
            return Err(source);
        }
        let sql = self.emitter.disable_login_sql(&login.0);
        let off = if source.may_serve_others() {
            false
        } else {
            let off = exec(&self.pool, &sql, LoginStep::DisableLogin).await;
            if let Err(e) = &off {
                tracing::warn!(target: "rustango::tenancy", login = %login.0.name(), error = %e, "could not turn a kept login off");
            }
            off.is_ok()
        };
        Err(LoginError::Kept {
            login: login.0.name().clone(),
            off,
            off_sql: sql,
            source: Box::new(source),
        })
    }

    /// Read-only: what `login` holds and reaches against `plan`, then a log
    /// in as it (and, when it migrates, a table created and dropped).
    ///
    /// # Errors
    /// [`LoginError::SecretMismatch`] when it refuses its derived password,
    /// [`LoginError::LoginRefused`], or a failed catalog read.
    pub(crate) async fn check(
        &self,
        login: &TenantLogin,
        plan: &GrantPlan,
        probe: ProbeAt<'_>,
    ) -> Result<LoginReport, LoginError> {
        let mut inside = Inside::new();
        let read = async {
            let mut on = match At::home_of(plan.scope()) {
                At::Server => On::Pool(&self.pool),
                At::Database(db) => On::Pool(self.inside(&mut inside, &db).await?),
            };
            self.read_report(&mut on, login.login(), plan).await
        }
        .await;
        close_all(inside).await;
        let mut report = read?;
        match self
            .probe(login, probe, plan.own_rights() == Rights::Migrate)
            .await?
        {
            Probe::Ok => {}
            Probe::WrongPassword => {
                return Err(LoginError::SecretMismatch {
                    login: login.login().name().clone(),
                })
            }
            Probe::CannotCreate => report
                .missing
                .push(format!("CREATE in {}", target_name(&plan.grants()[0].on))),
        }
        Ok(report)
    }

    /// Let `login` reach rows of objects the admin may grant on, in the
    /// plan's own database: at adopt, while another login still owns them.
    ///
    /// # Errors
    /// [`LoginError::LockBusy`], or a failed step.
    pub(crate) async fn bridge(&self, login: &Login, plan: &GrantPlan) -> Result<(), LoginError> {
        let rows = Grant::new(GrantTarget::Own(plan.scope().clone()), Rights::Rows);
        let mut locked = self.lock(login).await?;
        let except = ledger_tables(plan);
        let done = Box::pin(self.grant_objects(
            &rows,
            &login.account(),
            Grantor::Admin,
            &except,
            &mut locked,
        ))
        .await;
        let unlocked = locked.unlock().await;
        done?;
        unlocked
    }

    /// Make the admin act for `role`'s objects (see
    /// [`LoginEmitter::act_for_sql`]). Returns the revoke to run after,
    /// `None` when it already could or the backend has no owners.
    ///
    /// # Errors
    /// [`LoginError::CannotSetRole`] when the grant is refused.
    pub(crate) async fn act_for(
        &self,
        role: &Login,
        inherit: bool,
    ) -> Result<Option<String>, LoginError> {
        let Some(act) = self.emitter.act_for_sql(&self.caps, role, inherit) else {
            return Ok(None);
        };
        let held: Vec<(String,)> = query(&self.pool, &act.held, LoginStep::ReadCatalog).await?;
        if held.first().is_some_and(|(h,)| h == "yes") {
            return Ok(None);
        }
        // Mapped by step: Postgres reuses 42501 for every refusal.
        exec(&self.pool, &act.grant, LoginStep::Grant)
            .await
            .map_err(|_| LoginError::CannotSetRole {
                role: role.name().clone(),
            })?;
        Ok(Some(act.revoke))
    }

    /// Undo [`Self::act_for`]; a failure is the admin's own membership
    /// left behind, so it is reported, never fatal.
    pub(crate) async fn stop_acting(&self, revokes: Vec<String>) -> Vec<String> {
        let mut left = Vec::new();
        for sql in revokes {
            if exec(&self.pool, &sql, LoginStep::Revoke).await.is_err() {
                left.push(sql);
            }
        }
        left
    }

    /// Ensure `login` next to `old`, the login the tenant uses now. The
    /// admin acts for `old` to grant on its objects, and `old` holds its
    /// own CONNECT on `db`, as the plan takes it from PUBLIC; the hand-over
    /// takes it back.
    ///
    /// # Errors
    /// As [`Self::ensure`], [`LoginError::CannotSetRole`], or
    /// [`LoginError::MissingRights`] when the new login still lacks some.
    pub(crate) async fn ensure_beside(
        &self,
        login: &TenantLogin,
        plan: &GrantPlan,
        url: &TenantUrl,
        fleet: &Fleet,
        old: Option<(&Login, &DbIdent)>,
    ) -> Result<(), LoginError> {
        let mut revokes = Vec::new();
        let done = async {
            if let Some((old, db)) = old {
                self.keep_connected(old, db).await?;
                revokes.extend(self.act_for(old, true).await?);
            }
            self.ensure(login, plan, Grantor::Admin, ProbeAt::Url(url), fleet)
                .await?;
            self.bridge(login.login(), plan).await?;
            let report = self.check(login, plan, ProbeAt::Url(url)).await?;
            if !report.missing.is_empty() {
                return Err(LoginError::MissingRights {
                    login: login.login().name().clone(),
                    missing: report.missing,
                    fix_sql: Vec::new(),
                });
            }
            Ok(())
        }
        .await;
        let left = self.stop_acting(revokes).await;
        done?;
        if left.is_empty() {
            Ok(())
        } else {
            Err(LoginError::Step {
                step: LoginStep::Revoke,
                code: None,
            })
        }
    }

    /// Grant `old` CONNECT on `db` in its own name, where the backend has a
    /// database CONNECT that PUBLIC may hold.
    pub(crate) async fn keep_connected(&self, old: &Login, db: &DbIdent) -> Result<(), LoginError> {
        match self.emitter.connect_grant_sql(db, &old.account()) {
            Some(sql) => exec(&self.pool, &sql, LoginStep::Grant).await,
            None => Ok(()),
        }
    }

    /// Every object in `db` that runs as a login other than `keep`, with
    /// how to recreate it: read before anything changes.
    ///
    /// # Errors
    /// [`LoginError::UntrustedFunctionCreators`] when a trigger or function
    /// could not be recreated, [`LoginError::DefinerRebuild`] for a text
    /// that does not parse, or a failed read.
    pub(crate) async fn definer_plan(
        &self,
        db: &DbIdent,
        keep: &[Login],
    ) -> Result<Vec<DefinerRebuild>, LoginError> {
        let e = self.emitter;
        let q = e.foreign_definers_sql(db, keep);
        let mut inside = Inside::new();
        let done = async {
            let on = match &q.at {
                At::Server => &self.pool,
                At::Database(db) => self.inside(&mut inside, db).await?,
            };
            let rows: Vec<Row> = query(on, &q.stmt, LoginStep::ReadCatalog).await?;
            let found: Vec<(Defined, String)> = rows
                .into_iter()
                .filter_map(|(kind, name, _)| Defined::parse(&kind).map(|k| (k, name)))
                .collect();
            let untrusted = self.caps.log_bin && !self.caps.log_bin_trust_function_creators;
            if untrusted && found.iter().any(|(k, _)| k.needs_trusted_creator()) {
                return Err(LoginError::UntrustedFunctionCreators);
            }
            let mut out = Vec::new();
            for (kind, name) in found {
                let Some(source) = e.definer_source_sql(db, kind, &name) else {
                    continue;
                };
                let row: Option<SourceRow> = if source.columns > 4 {
                    let rows: Vec<Six> = query(on, &source.stmt, LoginStep::ReadCatalog).await?;
                    rows.into_iter()
                        .next()
                        .map(|(a, b, c, d, e, f)| [a, b, c, d, e, f])
                } else {
                    let rows: Vec<Four> = query(on, &source.stmt, LoginStep::ReadCatalog).await?;
                    rows.into_iter().next().map(|(a, b, c, d)| {
                        let mut row: SourceRow = Default::default();
                        for (i, v) in [a, b, c, d].into_iter().enumerate().take(SOURCE_COLUMNS) {
                            row[i] = v;
                        }
                        row
                    })
                };
                // Gone since the list was read: nothing to rebuild.
                let Some(row) = row else {
                    continue;
                };
                let rebuild = e.rebuild_definer_sql(kind, &name, &row).ok_or_else(|| {
                    LoginError::DefinerRebuild {
                        object: name.clone(),
                        original_sql: row.iter().flatten().cloned().collect::<Vec<_>>().join(" "),
                    }
                })?;
                out.push(DefinerRebuild {
                    kind,
                    name,
                    rebuild,
                });
            }
            Ok(out)
        }
        .await;
        close_all(inside).await;
        done
    }

    /// Recreate each of `plan` on one connection of `session`, the new
    /// definer's, then confirm none still runs as another login.
    ///
    /// # Errors
    /// [`LoginError::DefinerRebuild`] naming the object, with its original SQL.
    pub(crate) async fn rebuild_definers(
        &self,
        session: &Pool,
        db: &DbIdent,
        keep: &[Login],
        plan: &[DefinerRebuild],
    ) -> Result<(), LoginError> {
        let failed = |d: &DefinerRebuild| LoginError::DefinerRebuild {
            object: d.name.clone(),
            original_sql: d.rebuild.original.clone(),
        };
        for d in plan {
            let Ok(mut conn) = session.acquire().await else {
                return Err(failed(d));
            };
            // A lock or session mode left by a failed step dies with it.
            conn.close_on_drop();
            // MySQL refuses CREATE TRIGGER/EVENT and LOCK TABLES prepared.
            let mut ran = true;
            for sql in &d.rebuild.stmts {
                if conn.execute_unprepared(sql).await.is_err() {
                    ran = false;
                    break;
                }
            }
            if !ran {
                // The table lock goes first: the admin's create waits on it.
                for sql in &d.rebuild.cleanup {
                    let _ = conn.execute_unprepared(sql).await;
                }
                drop(conn);
                // Dropped but not made again: put the original straight back.
                if let Err(e) = self.restore_missing(db, &[SavedDefiner::from(d)]).await {
                    tracing::error!(target: "rustango::tenancy::logins", object = %d.name, error = %e, "a definer object could not be put back; its original SQL is in the run record");
                }
                return Err(failed(d));
            }
        }
        let q = self.emitter.foreign_definers_sql(db, keep);
        let mut inside = Inside::new();
        let left = async {
            let on = match &q.at {
                At::Server => &self.pool,
                At::Database(db) => self.inside(&mut inside, db).await?,
            };
            query::<Row>(on, &q.stmt, LoginStep::ReadCatalog).await
        }
        .await;
        close_all(inside).await;
        let left = left?;
        match plan
            .iter()
            .find(|d| left.iter().any(|(_, n, _)| *n == d.name))
        {
            Some(d) => Err(failed(d)),
            None => Ok(()),
        }
    }

    /// Put back, as the admin, each of `saved` that `db` no longer has.
    /// Returns the names put back.
    ///
    /// # Errors
    /// [`LoginError::DefinerRebuild`] for one that could not be.
    pub(crate) async fn restore_missing(
        &self,
        db: &DbIdent,
        saved: &[SavedDefiner],
    ) -> Result<Vec<String>, LoginError> {
        if saved.is_empty() {
            return Ok(Vec::new());
        }
        let q = self.emitter.foreign_definers_sql(db, &[]);
        let mut inside = Inside::new();
        let done = async {
            let on = match &q.at {
                At::Server => &self.pool,
                At::Database(db) => self.inside(&mut inside, db).await?,
            };
            let present: Vec<Row> = query(on, &q.stmt, LoginStep::ReadCatalog).await?;
            let mut back = Vec::new();
            for s in saved {
                if present.iter().any(|(k, n, _)| *k == s.kind && *n == s.name) {
                    continue;
                }
                let lost = || LoginError::DefinerRebuild {
                    object: s.name.clone(),
                    original_sql: s.restore.join(";\n"),
                };
                let pool = self.inside(&mut inside, db).await?;
                let mut conn = pool.acquire().await.map_err(|_| lost())?;
                conn.close_on_drop();
                for sql in &s.restore {
                    conn.execute_unprepared(sql).await.map_err(|_| lost())?;
                }
                back.push(s.name.clone());
            }
            Ok(back)
        }
        .await;
        close_all(inside).await;
        done
    }

    /// Give what `old` owns in `db` to `new`, and `db` itself to the
    /// admin. Returns what moved.
    ///
    /// # Errors
    /// [`LoginError::CannotSetRole`] when the admin may not act for `old`
    /// or `new`, or a failed step.
    pub(crate) async fn reown(
        &self,
        db: &DbIdent,
        old: &Login,
        new: &Login,
    ) -> Result<Vec<String>, LoginError> {
        let e = self.emitter;
        let Some(owners) = e.foreign_owners_sql(std::slice::from_ref(new)) else {
            return Ok(Vec::new());
        };
        let mut revokes = Vec::new();
        let mut inside = Inside::new();
        let done = async {
            revokes.extend(self.act_for(old, true).await?);
            revokes.extend(self.act_for(new, false).await?);
            let pool = self.inside(&mut inside, db).await?;
            let mut rows: Vec<Row> = query(pool, &owners, LoginStep::ReadCatalog).await?;
            rows.retain(|(_, _, owner)| owner == old.name().as_str());
            // Schemas first: the new owner needs CREATE on a schema to own in it.
            rows.sort_by_key(|(kind, _, _)| kind != "schema");
            let mut moved = Vec::new();
            for (kind, object, _) in &rows {
                if let Some(sql) = e.reown_sql(kind, object, Some(new)) {
                    exec(pool, &sql, LoginStep::Reown).await?;
                    moved.push(format!("{kind} {object}"));
                }
            }
            let owns: Vec<Row> =
                query(&self.pool, &e.definers_of_sql(old), LoginStep::ReadCatalog).await?;
            if owns
                .iter()
                .any(|(k, o, _)| k == "owner" && o == db.as_str())
            {
                if let Some(sql) = e.reown_database_sql(db) {
                    exec(&self.pool, &sql, LoginStep::Reown).await?;
                    moved.push(format!("database {}", db.as_str()));
                }
            }
            Ok::<_, LoginError>(moved)
        }
        .await;
        close_all(inside).await;
        // Never kept: the admin acting for a tenant login past adopt.
        let left = self.stop_acting(revokes).await;
        let moved = done?;
        if !left.is_empty() {
            return Err(LoginError::Step {
                step: LoginStep::Revoke,
                code: None,
            });
        }
        Ok(moved)
    }

    /// Take `old`'s grants on `plan`'s own target back, exactly: a
    /// wildcard or server-wide grant that also covers it stays, and
    /// `check` reports it.
    ///
    /// # Errors
    /// [`LoginError::LockBusy`], or a failed step.
    pub(crate) async fn revoke_own(&self, old: &Login, plan: &GrantPlan) -> Result<(), LoginError> {
        let target = &plan.grants()[0].on;
        let stmts = self
            .emitter
            .revoke_sql(&self.caps, target, &old.account())
            .map_err(|_| LoginError::Step {
                step: LoginStep::Revoke,
                code: None,
            })?;
        let mut locked = self.lock(old).await?;
        let done = Box::pin(self.run(&stmts, Grantor::Admin, &mut locked, LoginStep::Revoke)).await;
        let unlocked = locked.unlock().await;
        done?;
        unlocked
    }

    /// Read-only: what `login` holds and reaches against `plan`, read on
    /// `on`. The admin needs SELECT on the catalogs.
    async fn read_report(
        &self,
        on: &mut On<'_>,
        login: &Login,
        plan: &GrantPlan,
    ) -> Result<LoginReport, LoginError> {
        let e = self.emitter;
        let held: Vec<Row> = on
            .query(
                &e.held_grants_sql(&self.caps, login),
                LoginStep::ReadCatalog,
            )
            .await?;
        let reach: Vec<Row> = on
            .query(
                &e.effective_reach_sql(&self.caps, login),
                LoginStep::ReadCatalog,
            )
            .await?;
        Ok(compare(
            &plan_rules(e, &self.caps, plan),
            held.into_iter().map(Held::from).collect(),
            reach.into_iter().map(Held::from).collect(),
        ))
    }
}

/// The admin's pinned connection, holding one login's lock.
pub(super) struct Locked {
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

/// Where a step runs: the connection holding the login's lock, or a pool
/// apart from the admin's (inside a tenant database, or the owner's).
pub(super) enum On<'a> {
    Locked(&'a mut Locked),
    Pool(&'a Pool),
}

impl On<'_> {
    async fn exec(&mut self, sql: &str, step: LoginStep) -> Result<(), LoginError> {
        match self {
            On::Locked(l) => l.exec(sql, step).await,
            On::Pool(p) => exec(p, sql, step).await,
        }
    }

    async fn query<T>(
        &mut self,
        stmt: &CompiledStatement,
        step: LoginStep,
    ) -> Result<Vec<T>, LoginError>
    where
        T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
    {
        match self {
            On::Locked(l) => l.query(stmt, step).await,
            On::Pool(p) => query(p, stmt, step).await,
        }
    }

    /// The ledgers read-only to `login` ([`Harden::LedgerReadOnly`]).
    async fn lock_down_ledgers(
        &mut self,
        schema: Option<&str>,
        login: &str,
    ) -> Result<(), LoginError> {
        let done = match self {
            On::Locked(l) => Ledger::lock_down_login(&mut l.conn, schema, login).await,
            On::Pool(p) => match p.acquire().await {
                Ok(mut conn) => Ledger::lock_down_login(&mut conn, schema, login).await,
                Err(e) => Err(e.into()),
            },
        };
        done.map_err(ledger_error)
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

/// A ledger lock-down failure: its refusal says what to change; a driver
/// failure keeps only its code.
pub(super) fn ledger_error(e: crate::migrate::MigrateError) -> LoginError {
    use crate::migrate::MigrateError as M;
    match e {
        M::Validation(reason) => LoginError::LedgerWritable { reason },
        M::Exec(e) => LoginError::at(LoginStep::Harden, &e),
        M::Driver(e) => LoginError::at(LoginStep::Harden, &ExecError::Driver(e)),
        _ => LoginError::Step {
            step: LoginStep::Harden,
            code: None,
        },
    }
}

#[cfg(test)]
#[path = "admin_tests.rs"]
mod tests;

#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
#[path = "admin_live_tests.rs"]
pub(super) mod live_tests;
