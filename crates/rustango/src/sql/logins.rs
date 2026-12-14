//! Login DDL, grants and the catalog reads behind them, per backend.
//!
//! [`LoginEmitter`] has no default bodies: a backend either writes every
//! statement or has no logins at all (`Dialect::logins` is `None`, SQLite).

// Half of these wait for the login admin; tests call them all now.
#![cfg_attr(not(test), allow(dead_code))]

use super::server::{
    DatabaseName, DbIdent, Login, LoginPassword, LoginScope, Rights, ServerAccount, SiblingName,
};
use super::CompiledStatement;

/// What the server is and how it reads grants, read once per admin
/// connection ([`Self::read`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[allow(clippy::struct_excessive_bools)] // one flag per server setting
pub(crate) struct ServerCaps {
    pub(crate) version: String,
    pub(crate) is_mariadb: bool,
    /// MySQL 8.0.14+: `RETAIN CURRENT PASSWORD`.
    pub(crate) dual_passwords: bool,
    /// MySQL `partial_revokes`: `_` and `\` in a grant's database are literal.
    pub(crate) partial_revokes: bool,
    pub(crate) log_bin: bool,
    pub(crate) log_bin_trust_function_creators: bool,
}

impl ServerCaps {
    /// `pool`'s server; `None` where the backend has no logins (SQLite).
    ///
    /// # Errors
    /// Driver failures.
    pub(crate) async fn read(pool: &super::Pool) -> Result<Option<Self>, super::ExecError> {
        let Some(e) = pool.dialect().logins() else {
            return Ok(None);
        };
        let rows: Vec<(String, String)> =
            super::raw_query_pool(e.caps_sql(), Vec::new(), pool).await?;
        Ok(Some(e.caps(&rows)))
    }

    /// The setting `name` of `rows`, as `(name, value)` pairs.
    pub(super) fn setting<'a>(rows: &'a [(String, String)], name: &str) -> Option<&'a str> {
        rows.iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub(super) fn on(rows: &[(String, String)], name: &str) -> bool {
        Self::setting(rows, name).is_some_and(|v| v.eq_ignore_ascii_case("ON") || v == "1")
    }

    /// A MySQL server's caps, as its settings would read.
    #[cfg(test)]
    pub(crate) fn mysql_for_tests(version: &str, partial_revokes: bool) -> Self {
        let on = if partial_revokes { "ON" } else { "OFF" };
        super::MySql.caps(&[
            ("version".to_owned(), version.to_owned()),
            ("partial_revokes".to_owned(), on.to_owned()),
        ])
    }
}

/// `8.0.36-log` against `(8, 0, 14)`; MariaDB's old `5.5.5-` prefix is
/// skipped; an unreadable version is too old.
pub(crate) fn version_at_least(version: &str, min: (u32, u32, u32)) -> bool {
    let version = version.strip_prefix("5.5.5-").unwrap_or(version);
    let mut parts = version.split(['.', '-']).map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
            .ok()
    });
    let mut next = || parts.next().flatten();
    match (next(), next(), next()) {
        (Some(a), Some(b), Some(c)) => (a, b, c) >= min,
        _ => false,
    }
}

/// The MySQL database-level privileges `GRANT ALL ON db.*` hands out.
pub(crate) const MYSQL_DB_PRIVILEGES: &[&str] = &[
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "DROP",
    "REFERENCES",
    "INDEX",
    "ALTER",
    "CREATE TEMPORARY TABLES",
    "LOCK TABLES",
    "EXECUTE",
    "CREATE VIEW",
    "SHOW VIEW",
    "CREATE ROUTINE",
    "ALTER ROUTINE",
    "EVENT",
    "TRIGGER",
];

/// MariaDB's `ALL` on a database also holds these (10.3.4+).
pub(crate) const MARIADB_DB_PRIVILEGES: &[&str] = &["DELETE HISTORY"];

/// MariaDB 10.3.4+ has `DELETE HISTORY`, which `ALL` on a database holds.
pub(crate) fn has_delete_history(version: &str) -> bool {
    super::mysql::is_mariadb(version) && version_at_least(version, (10, 3, 4))
}

/// Where an admin statement runs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum At {
    /// The admin's own connection (schema mode: the registry's database).
    Server,
    /// A connection to this database, as the admin.
    Database(DbIdent),
}

impl At {
    /// Where `scope`'s schemas live: the admin's own database in schema
    /// mode, the tenant's database otherwise.
    pub(crate) fn home_of(scope: &LoginScope) -> Self {
        scope
            .db()
            .map_or(Self::Server, |db| Self::Database(db.clone()))
    }
}

/// One statement and where it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct AdminStmt {
    pub(crate) at: At,
    pub(crate) sql: String,
}

impl AdminStmt {
    pub(super) fn server_stmt(sql: String) -> Self {
        Self {
            at: At::Server,
            sql,
        }
    }

    pub(super) fn at(at: &At, sql: String) -> Self {
        Self {
            at: at.clone(),
            sql,
        }
    }
}

/// A catalog read and where it runs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub(crate) struct AdminQuery {
    pub(crate) at: At,
    pub(crate) stmt: CompiledStatement,
}

/// What a grant is on: the tenant's own schema or database, or a sibling
/// of it (a schema beside it on Postgres, a database on MySQL).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum GrantTarget {
    Own(LoginScope),
    /// `home`: where a Postgres sibling schema lives; MySQL ignores it.
    Sibling {
        name: SiblingName,
        home: At,
    },
}

/// One grant. Built by the tenant's grant plan.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct Grant {
    pub(crate) on: GrantTarget,
    pub(crate) rights: Rights,
}

impl Grant {
    pub(crate) fn new(on: GrantTarget, rights: Rights) -> Self {
        Self { on, rights }
    }
}

/// The names a target's grant rows carry, so `check` compares rows to a
/// plan without knowing the backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct PlannedNames {
    /// `database` / `schema` rows, spelt as the grant stores them.
    pub(crate) held: Vec<String>,
    /// Containers of finer rows (`schema.table`, `db.routine`, `schema:kind`).
    pub(crate) containers: Vec<String>,
    /// More names the login reaches by design (Postgres schema mode: its
    /// database, through PUBLIC).
    pub(crate) reach: Vec<String>,
}

/// A grant the backend cannot express.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("MySQL has no schema tenants: a schema scope has no MySQL grant")]
pub(crate) struct NoSchemaScope;

/// Every login statement a backend writes. Rows a catalog read returns are
/// documented per method; text columns only, so one decoder reads them all.
pub(crate) trait LoginEmitter: Send + Sync {
    // ---- the server ----

    /// Rows of `(setting, value)` that [`Self::caps`] reads.
    fn caps_sql(&self) -> &'static str;

    /// The caps the rows of [`Self::caps_sql`] describe.
    fn caps(&self, settings: &[(String, String)]) -> ServerCaps;

    // ---- login lifecycle ----

    /// One row, one count: whether `login` exists.
    fn login_exists_sql(&self, login: &Login) -> CompiledStatement;

    /// Create `login`; fails when it exists, so a create never takes one over.
    fn create_login_sql(&self, login: &Login, password: &LoginPassword) -> String;

    /// Create `login` unless it exists (Postgres has no `IF NOT EXISTS`:
    /// the caller checks under [`Self::login_lock_sql`]).
    fn ensure_login_sql(&self, login: &Login, password: &LoginPassword) -> String;

    /// Give `login` `password`; `retain` keeps the old one too where the
    /// server has dual passwords (MySQL 8.0.14+, never MariaDB).
    fn alter_login_password_sql(
        &self,
        caps: &ServerCaps,
        login: &Login,
        password: &LoginPassword,
        retain: bool,
    ) -> String;

    /// Forget a retained password; `None` where none can be retained.
    fn discard_old_password_sql(&self, caps: &ServerCaps, login: &Login) -> Option<String>;

    /// Drop `login` if it exists.
    fn drop_login_sql(&self, login: &Login) -> String;

    /// The account options every tenant login gets.
    fn login_options_sql(&self, caps: &ServerCaps, login: &Login) -> Vec<String>;

    /// One row: may the current login drop `db`, alter and drop `login`,
    /// and end `login`'s sessions (`NULL` for an absent object). `None`
    /// where the server-wide rights decide it.
    fn tenant_rights_sql(&self, db: &DatabaseName, login: &Login) -> Option<CompiledStatement>;

    /// Wait for the per-login lock, so two processes never set one login
    /// up at once. A session lock: take, use and release it on one pinned
    /// connection. One row: `0` or `NULL` when it was not taken.
    fn login_lock_sql(&self, login: &Login) -> CompiledStatement;

    /// Release [`Self::login_lock_sql`] on the same connection.
    fn login_unlock_sql(&self, login: &Login) -> CompiledStatement;

    /// One row of `(user, host)`: the account running it; host empty on Postgres.
    fn current_account_sql(&self) -> &'static str;

    /// How [`Self::held_grants_sql`] and [`Self::effective_reach_sql`]
    /// rows name what `on` covers.
    fn planned_names(&self, caps: &ServerCaps, on: &GrantTarget) -> PlannedNames;

    // ---- grants ----

    /// The statements that give `to` the `grant`.
    ///
    /// # Errors
    /// [`NoSchemaScope`] for a schema scope on MySQL.
    fn grant_sql(
        &self,
        caps: &ServerCaps,
        grant: &Grant,
        to: &ServerAccount,
    ) -> Result<Vec<AdminStmt>, NoSchemaScope>;

    /// Take back what [`Self::grant_sql`] gives on `on`, whatever the rights.
    ///
    /// # Errors
    /// [`NoSchemaScope`] for a schema scope on MySQL.
    fn revoke_sql(
        &self,
        caps: &ServerCaps,
        on: &GrantTarget,
        from: &ServerAccount,
    ) -> Result<Vec<AdminStmt>, NoSchemaScope>;

    /// Rows of `(user, host)`: every account holding a grant on `on`;
    /// `PUBLIC` for Postgres' PUBLIC, host empty on Postgres.
    ///
    /// # Errors
    /// [`NoSchemaScope`] for a schema scope on MySQL.
    fn grants_on_sql(
        &self,
        caps: &ServerCaps,
        on: &GrantTarget,
    ) -> Result<AdminQuery, NoSchemaScope>;

    // ---- catalog ----

    /// Rows of `(kind, object, privilege)`: everything granted to `login`
    /// itself, role memberships and server-wide attributes included.
    /// Postgres reads the current database's catalogs.
    fn held_grants_sql(&self, caps: &ServerCaps, login: &Login) -> CompiledStatement;

    /// Rows of `(kind, object, privilege)`: what `login` reaches, through
    /// PUBLIC, wildcards and anonymous accounts too.
    fn effective_reach_sql(&self, caps: &ServerCaps, login: &Login) -> CompiledStatement;

    // ---- ownership ----

    /// Rows of `(kind, object, definer)`: views, routines, triggers and
    /// events in `db` (Postgres: `SECURITY DEFINER` functions) that run as
    /// a login other than `logins`.
    fn foreign_definers_sql(&self, db: &DbIdent, logins: &[Login]) -> AdminQuery;

    /// Rows of `(kind, object, extra)` that keep `login` from being
    /// dropped: objects it defines (MySQL), databases holding its objects
    /// or grants (Postgres).
    fn definers_of_sql(&self, login: &Login) -> CompiledStatement;

    /// Rows of `(kind, object, owner)`: objects in the current database
    /// owned by a login other than `logins`; `None` where nothing has an owner.
    fn foreign_owners_sql(&self, logins: &[Login]) -> Option<CompiledStatement>;

    /// Drop what `login` owns in the current database and its grants
    /// there; `None` where dropping the login does it.
    fn drop_owned_sql(&self, login: &Login) -> Option<String>;

    // ---- table rights (the migration ledger) ----

    /// Grant `privileges` on `tables` (quoted names) to `to`.
    fn table_grant_sql(
        &self,
        privileges: &[&str],
        tables: &[String],
        to: &ServerAccount,
    ) -> Vec<String>;

    /// Revoke `privileges` (all, when empty) on `tables` from `from`.
    fn table_revoke_sql(
        &self,
        privileges: &[&str],
        tables: &[String],
        from: &ServerAccount,
    ) -> Vec<String>;
}

/// `'user'@'host'` as `information_schema` and `QUOTE()` print it.
pub(crate) fn parse_grantee(grantee: &str) -> Option<ServerAccount> {
    let (user, host) = grantee
        .strip_prefix('\'')?
        .strip_suffix('\'')?
        .split_once("'@'")?;
    Some(ServerAccount {
        user: user.to_owned(),
        host: Some(host.to_owned()),
    })
}

/// `$1, $2, …` from `first` for Postgres, `?` for MySQL: one per name.
pub(super) fn placeholders(n: usize, numbered_from: Option<usize>) -> String {
    (0..n)
        .map(|i| numbered_from.map_or_else(|| "?".to_owned(), |f| format!("${}", f + i)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
#[path = "logins_tests.rs"]
mod tests;

#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
#[path = "logins_live_tests.rs"]
mod live_tests;
