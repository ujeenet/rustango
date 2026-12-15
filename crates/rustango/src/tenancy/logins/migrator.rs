//! A tenant's app login beside a separate migrator (8.1): the migrator owns
//! the tenant's objects and the app login keeps rows only. The migrator is
//! no admin (no CREATEROLE, no server pool), so this runs on its pool inside
//! the tenant database, with the login emitter's statements only.

use crate::sql::logins::{Grant, GrantTarget, Grantee, Held, LoginEmitter, ServerCaps};
use crate::sql::server::{DbIdent, Login, LoginName, LoginScope, Rights, ServerHost};
use crate::sql::{raw_execute_pool, raw_query_pool, CompiledStatement, Pool};

use super::{can_create, LoginError, LoginStep, PoolLogin};

/// The schemas an app login gets `USAGE` on beside a migrator.
const APP_SCHEMAS: [&str; 2] = ["extensions", "public"];

/// The tenant's own login when a migrator runs its migrations. Who else may
/// use it decides how its objects reach the migrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AppLogin {
    /// The tenant's derived login: every object it owns is this tenant's.
    Derived(Login),
    /// Any other login, which other databases may share: only what it owns
    /// in this database moves, one object at a time.
    Shared(Login),
}

impl AppLogin {
    /// `user`, the login `pool_login` connects as.
    ///
    /// # Errors
    /// [`LoginError::Name`] for a user no login may be named.
    pub(crate) fn of(pool_login: &PoolLogin, user: &str) -> Result<Self, LoginError> {
        if let PoolLogin::Derived { login, .. } = pool_login {
            return Ok(Self::Derived(login.login().clone()));
        }
        Ok(Self::Shared(Login::new(LoginName::new(user)?)))
    }

    fn login(&self) -> &Login {
        match self {
            Self::Derived(l) | Self::Shared(l) => l,
        }
    }
}

/// Make the migrator (the login of `pool`, inside the tenant database on
/// `server`) own what `app` made there, leave `app` rows only, now and on
/// what the migrator makes later, and refuse while `app` or PUBLIC can create.
///
/// # Errors
/// [`LoginError::OwnsItsDatabase`], [`LoginError::MigratorCannotOwn`],
/// [`LoginError::CanCreate`], [`LoginError::LedgerWritable`], or a failed step.
pub(crate) async fn secure_beside_migrator(
    pool: &Pool,
    app: &AppLogin,
    server: &ServerHost,
) -> Result<(), LoginError> {
    let Some(e) = pool.dialect().logins() else {
        return Ok(());
    };
    let caps = ServerCaps::read(pool)
        .await
        .map_err(|err| LoginError::at(LoginStep::ReadCatalog, &err))?
        .ok_or(LoginError::FileOnly)?;
    let login = app.login();
    let account = login.account();
    let database = take_over(e, pool, app).await?;
    let mut stmts = Vec::new();
    if let Some(db) = &database {
        let held = Held::new("database", db.as_str(), "CREATE, TEMPORARY");
        stmts.extend(e.revoke_held_sql(&caps, &held, Grantee::Account(&account)));
        stmts.extend(e.connect_grant_sql(db, &account));
    }
    for h in writable(e, pool, Grantee::Account(&account)).await? {
        if h.kind == "schema" {
            stmts.extend(e.revoke_held_sql(&caps, &h, Grantee::Account(&account)));
        }
    }
    if let Some(q) = e.schemas_named_sql(&APP_SCHEMAS) {
        let named: Vec<(String,)> = query(pool, &q).await?;
        for (schema,) in named {
            let grant = Grant::new(GrantTarget::ExtensionSchema(schema), Rights::Read);
            let usage = e
                .grant_sql(&caps, &grant, &account)
                .map_err(|_| LoginError::Step {
                    step: LoginStep::Grant,
                    code: None,
                })?;
            stmts.extend(usage.into_iter().map(|s| s.sql));
        }
    }
    if let Some(db) = database {
        // Rows on what exists in `public` and on what the migrator makes later.
        let scope = LoginScope::database(server.clone(), db);
        let rows = Grant::new(GrantTarget::Own(scope), Rights::Rows);
        let except = super::admin::ledger_tables_for(Rights::Rows);
        if let Some(q) = e.grantable_sql(&rows, &except) {
            let objects: Vec<(String, String, String)> = query(pool, &q.stmt).await?;
            stmts.extend(e.object_grants_sql(&rows, &account, &objects));
        }
        stmts.extend(e.defaults_sql(&rows, &account).into_iter().map(|s| s.sql));
    }
    for sql in &stmts {
        exec(pool, sql, LoginStep::Grant).await?;
    }
    let mut conn = pool
        .acquire()
        .await
        .map_err(|err| LoginError::at(LoginStep::Harden, &err))?;
    crate::migrate::v2::ledger::Ledger::lock_down_login(&mut conn, None, login.name().as_str())
        .await
        .map_err(super::admin::ledger_error)?;
    drop(conn);
    let public = writable(e, pool, Grantee::Public).await?;
    let own = writable(e, pool, Grantee::Account(&account)).await?;
    let who = format!("tenant role `{}`", login.name());
    can_create(e, &caps, &who, &public, &own, Some(&account))
}

/// Give the migrator what `app` owns here: all of it (other databases
/// included) for a derived login, else object by object. The current
/// database, `None` where nothing has an owner.
async fn take_over(
    e: &dyn LoginEmitter,
    pool: &Pool,
    app: &AppLogin,
) -> Result<Option<DbIdent>, LoginError> {
    let login = app.login();
    let Some(q) = e.takeover_sql(login) else {
        return Ok(None);
    };
    let rows: Vec<(String, String, String)> = query(pool, &q).await?;
    let Some((db, owned, can_take)) = rows.into_iter().next() else {
        return Ok(None);
    };
    if owned == "true" && can_take != "true" {
        return Err(LoginError::OwnsItsDatabase {
            login: login.name().clone(),
            database: db,
        });
    }
    let refused = |fix_sql: Vec<String>| LoginError::MigratorCannotOwn {
        login: login.name().clone(),
        fix_sql,
    };
    match app {
        AppLogin::Derived(_) => {
            if let Some(sql) = e.reassign_owned_sql(login) {
                exec(pool, &sql, LoginStep::Grant)
                    .await
                    .map_err(|_| refused(vec![sql.clone()]))?;
            }
        }
        AppLogin::Shared(_) => {
            let mut stmts: Vec<String> = Vec::new();
            if let Some(q) = e.foreign_owners_sql(&[]) {
                let rows: Vec<(String, String, String)> = query(pool, &q).await?;
                stmts.extend(
                    rows.iter()
                        .filter(|(_, _, owner)| owner == login.name().as_str())
                        .filter_map(|(k, o, _)| e.reown_sql(k, o, None)),
                );
            }
            if owned == "true" {
                stmts.extend(e.reown_database_sql(&DbIdent::new(&db, pool.dialect().kind())?));
            }
            for (n, sql) in stmts.iter().enumerate() {
                if exec(pool, sql, LoginStep::Grant).await.is_err() {
                    return Err(refused(stmts[n..].to_vec()));
                }
            }
        }
    }
    Ok(Some(DbIdent::new(&db, pool.dialect().kind())?))
}

/// Where `who` may create objects in the current database.
async fn writable(
    e: &dyn LoginEmitter,
    pool: &Pool,
    who: Grantee<'_>,
) -> Result<Vec<Held>, LoginError> {
    let Some(q) = e.writable_by_sql(who) else {
        return Ok(Vec::new());
    };
    let rows: Vec<(String, String, String)> = query(pool, &q).await?;
    Ok(rows.into_iter().map(Held::from).collect())
}

async fn query<T>(pool: &Pool, stmt: &CompiledStatement) -> Result<Vec<T>, LoginError>
where
    T: crate::sql::MaybePgFromRow
        + crate::sql::MaybeMyFromRow
        + crate::sql::MaybeSqliteFromRow
        + Send
        + Unpin,
{
    raw_query_pool(&stmt.sql, stmt.params().to_vec(), pool)
        .await
        .map_err(|err| LoginError::at(LoginStep::ReadCatalog, &err))
}

async fn exec(pool: &Pool, sql: &str, step: LoginStep) -> Result<(), LoginError> {
    raw_execute_pool(sql, Vec::new(), pool)
        .await
        .map(drop)
        .map_err(|err| LoginError::at(step, &err))
}
