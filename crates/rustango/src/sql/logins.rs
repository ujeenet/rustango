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
    /// MySQL 8.0.16+ `SYSTEM_USER`: what such an account defined only its
    /// peers may change. MariaDB has none.
    pub(crate) system_user: bool,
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

pub(crate) use super::server::{MARIADB_DB_PRIVILEGES, MYSQL_DB_PRIVILEGES};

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
    /// Postgres schema mode: a schema holding extensions on the tenant's
    /// `search_path`, `USAGE` only so their types resolve. Any name, as
    /// the catalog spells it.
    ExtensionSchema(String),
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

/// One catalog grant row: `(kind, object, privilege)`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct Held {
    pub(crate) kind: String,
    pub(crate) object: String,
    pub(crate) privilege: String,
}

impl Held {
    pub(crate) fn new(kind: &str, object: &str, privilege: &str) -> Self {
        Self {
            kind: kind.to_owned(),
            object: object.to_owned(),
            privilege: privilege.to_owned(),
        }
    }

    /// The database or schema a finer row sits in: `s.table`, `s:kind`.
    pub(crate) fn container(&self) -> &str {
        self.object.split(['.', ':']).next().unwrap_or(&self.object)
    }

    pub(crate) fn text(&self) -> String {
        format!("{} on {} {}", self.privilege, self.kind, self.object)
            .trim()
            .to_owned()
    }
}

impl From<(String, String, String)> for Held {
    fn from((kind, object, privilege): (String, String, String)) -> Self {
        Self {
            kind,
            object,
            privilege,
        }
    }
}

/// Who a revoke takes from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Grantee<'a> {
    /// Postgres' PUBLIC; MySQL has none.
    Public,
    Account(&'a ServerAccount),
}

/// The rows a rule covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Object {
    /// The row's object is this name.
    Named(String),
    /// The row sits in this container ([`Held::container`]).
    Inside(String),
}

/// The privileges a rule allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Privileges {
    /// The login owns or makes these objects.
    Any,
    Only(Vec<&'static str>),
}

/// One rule of a plan: rows of `kinds` on `object` with `privileges`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct Allowed {
    pub(crate) kinds: &'static [&'static str],
    pub(crate) object: Object,
    pub(crate) privileges: Privileges,
    /// The login must hold a row here, or `check` reports it missing.
    pub(crate) required: bool,
}

impl Allowed {
    pub(crate) fn new(
        kinds: &'static [&'static str],
        object: Object,
        privileges: Privileges,
    ) -> Self {
        Self {
            kinds,
            object,
            privileges,
            required: false,
        }
    }

    #[must_use]
    pub(crate) fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Kind and object match, whatever the privilege.
    pub(crate) fn covers(&self, h: &Held) -> bool {
        self.kinds.contains(&h.kind.as_str())
            && match &self.object {
                Object::Named(n) => *n == h.object,
                Object::Inside(c) => c == h.container(),
            }
    }

    pub(crate) fn allows(&self, privilege: &str) -> bool {
        match &self.privileges {
            Privileges::Any => true,
            Privileges::Only(list) => list.iter().any(|p| p.eq_ignore_ascii_case(privilege)),
        }
    }
}

/// What one grant lets the login hold, as the catalog rows spell it, so
/// `check` compares rows to a plan without knowing the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct Planned {
    /// First match wins.
    pub(crate) allowed: Vec<Allowed>,
    /// More names the login reaches by design (Postgres schema mode: its
    /// database, through PUBLIC; MySQL: the plain database name).
    pub(crate) reach: Vec<String>,
    /// Where the target's tables live, as table rows name it.
    pub(crate) tables_in: Option<String>,
    /// Where its finer rows are read: the server for MySQL, a database
    /// (or the admin's own, schema mode) for Postgres.
    pub(crate) home: At,
}

impl Default for Planned {
    fn default() -> Self {
        Self {
            allowed: Vec::new(),
            reach: Vec::new(),
            tables_in: None,
            home: At::Server,
        }
    }
}

/// An object that runs as its definer (MySQL) or owner (Postgres), as
/// [`LoginEmitter::foreign_definers_sql`] rows name its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Defined {
    View,
    Procedure,
    Function,
    Trigger,
    Event,
    /// A Postgres routine: an owner change moves it, never a rebuild.
    Routine,
}

impl Defined {
    pub(crate) fn parse(kind: &str) -> Option<Self> {
        Some(match kind {
            "view" => Self::View,
            "procedure" => Self::Procedure,
            "function" => Self::Function,
            "trigger" => Self::Trigger,
            "event" => Self::Event,
            "routine" => Self::Routine,
            _ => return None,
        })
    }

    /// The name [`Self::parse`] reads back.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Procedure => "procedure",
            Self::Function => "function",
            Self::Trigger => "trigger",
            Self::Event => "event",
            Self::Routine => "routine",
        }
    }

    /// MySQL refuses these from a login without SUPER while binary
    /// logging is on and function creators are not trusted (1419).
    pub(crate) fn needs_trusted_creator(self) -> bool {
        matches!(self, Self::Trigger | Self::Function)
    }
}

/// How the running login comes to act for a role's objects.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub(crate) struct ActFor {
    /// One row, `yes` or `no`: whether it already may.
    pub(crate) held: CompiledStatement,
    pub(crate) grant: String,
    pub(crate) revoke: String,
}

/// A defined object recreated as the running login.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct Rebuild {
    /// The object's CREATE text as read, kept before anything is dropped.
    pub(crate) original: String,
    /// Run in order on one connection of the new definer.
    pub(crate) stmts: Vec<String>,
    /// Run on that connection after a failed step: locks and modes off.
    pub(crate) cleanup: Vec<String>,
    /// Recreate the object as it was, definer included, by the admin.
    pub(crate) restore: Vec<String>,
}

/// The text columns [`LoginEmitter::definer_source_sql`] returns.
pub(crate) type SourceRow = [Option<String>; SOURCE_COLUMNS];

/// Up to six columns per object.
pub(crate) const SOURCE_COLUMNS: usize = 6;

/// A [`LoginEmitter::definer_source_sql`] read: `columns` wide, at most
/// [`SOURCE_COLUMNS`]; missing columns read as `NULL`.
#[derive(Debug, Clone)]
pub(crate) struct Source {
    pub(crate) stmt: CompiledStatement,
    pub(crate) columns: usize,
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

    /// Refuse new sessions of `login`, whatever its password;
    /// [`Self::login_options_sql`] lets them in again.
    fn disable_login_sql(&self, login: &Login) -> String;

    /// The account options every tenant login gets; it may log in.
    fn login_options_sql(&self, caps: &ServerCaps, login: &Login) -> Vec<String>;

    /// One row: may the current login drop `db`, alter and drop `login`,
    /// and end `login`'s sessions (`NULL` for an absent object). `None`
    /// where the server-wide rights decide it.
    fn tenant_rights_sql(&self, db: &DatabaseName, login: &Login) -> Option<CompiledStatement>;

    /// Try once for the per-login lock, so two processes never set one
    /// login up at once; the caller retries until its deadline. A session
    /// lock: take, use and release it on one pinned connection. One row:
    /// `0`, `false` or `NULL` when it was not taken.
    fn login_lock_sql(&self, login: &Login) -> CompiledStatement;

    /// Release [`Self::login_lock_sql`] on the same connection.
    fn login_unlock_sql(&self, login: &Login) -> CompiledStatement;

    /// How [`Self::held_grants_sql`] and [`Self::effective_reach_sql`]
    /// rows show what `grant` gives.
    fn planned(&self, caps: &ServerCaps, grant: &Grant) -> Planned;

    /// Take back the one grant `held` names from `from`; empty where no
    /// statement does it (PUBLIC on MySQL, an unknown kind). Runs where
    /// the row was read.
    fn revoke_held_sql(&self, caps: &ServerCaps, held: &Held, from: Grantee<'_>) -> Vec<String>;

    /// The account a [`Self::grants_on_sql`] grantee names; `None` for PUBLIC.
    fn account_of(&self, grantee: &str) -> Option<ServerAccount>;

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

    /// What `to` gets on the objects the running login makes later in
    /// `grant`'s schemas; empty where grants are not per creator (MySQL).
    /// [`Self::grant_sql`] holds these too.
    fn defaults_sql(&self, grant: &Grant, to: &ServerAccount) -> Vec<AdminStmt>;

    /// Rows of `(kind, name, '')`: the objects in `grant`'s schemas the
    /// running login may grant its rights on, `name` quoted. Tables named
    /// in `except` are left out. `None` where grants name no objects.
    fn grantable_sql(&self, grant: &Grant, except: &[String]) -> Option<AdminQuery>;

    /// Grants on the objects [`Self::grantable_sql`] listed.
    fn object_grants_sql(
        &self,
        grant: &Grant,
        to: &ServerAccount,
        rows: &[(String, String, String)],
    ) -> Vec<String>;

    /// One row, one text cell for schema mode: `ensure` while `login` is
    /// missing or lacks `USAGE` on `schema`, `cover` while what the
    /// running login makes there would not reach it, else `ready`.
    ///
    /// # Errors
    /// [`NoSchemaScope`] on MySQL.
    fn schema_readiness_sql(
        &self,
        login: &Login,
        schema: &str,
    ) -> Result<CompiledStatement, NoSchemaScope>;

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

    /// Rows of `(grantee, kind, object, privilege)`: every grant on `on`
    /// and what it holds, the objects' owners left out. Grantee as
    /// [`Self::account_of`] reads it.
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

    /// [`Self::held_grants_sql`] with two more columns: who may take the
    /// grant back, and the database read. `None` where any admin may (MySQL).
    fn held_grantors_sql(&self, login: &Login) -> Option<CompiledStatement>;

    /// `sql` as run by `role`, in one text to paste; `None` where no
    /// session can act for another login.
    fn as_role_sql(&self, role: &str, sql: &str) -> Option<String>;

    /// Rows of `(kind, object, privilege)`: what `login` reaches, through
    /// PUBLIC, wildcards and anonymous accounts too.
    fn effective_reach_sql(&self, caps: &ServerCaps, login: &Login) -> CompiledStatement;

    // ---- ownership ----

    /// Rows of `(kind, object, definer)`: views, routines, triggers and
    /// events in `db` (Postgres: `SECURITY DEFINER` functions) that run as
    /// a login other than `logins`.
    fn foreign_definers_sql(&self, db: &DbIdent, logins: &[Login]) -> AdminQuery;

    /// Rows of `(kind, object, extra)` that keep `login` from being
    /// dropped: objects it defines (MySQL), databases it owns (`owner`), and
    /// databases holding its objects or grants (Postgres: `database`, extra
    /// `here` for the current one).
    fn definers_of_sql(&self, login: &Login) -> CompiledStatement;

    /// Rows of `(kind, object, '')`: what `login` owns in the current
    /// database, which `DROP OWNED` would drop; `None` where logins own nothing.
    fn owned_by_sql(&self, login: &Login) -> Option<CompiledStatement>;

    /// Rows of `(kind, object, privilege)`: where `who` may create objects
    /// in the current database (temp objects, schemas); `None` where only
    /// the plan's grants let it.
    fn writable_by_sql(&self, who: Grantee<'_>) -> Option<CompiledStatement>;

    /// Rows of `(kind, object, owner)`: objects in the current database
    /// owned by a login other than `logins`; `None` where nothing has an owner.
    fn foreign_owners_sql(&self, logins: &[Login]) -> Option<CompiledStatement>;

    /// Drop what `login` owns in the current database and its grants
    /// there; `None` where dropping the login does it.
    fn drop_owned_sql(&self, login: &Login) -> Option<String>;

    /// One row of `(database, owned, can_take)`, `true` / `false` as text:
    /// the current database, whether `login` owns it, and whether the
    /// running login may take a database over. `None` where nothing has an owner.
    fn takeover_sql(&self, login: &Login) -> Option<CompiledStatement>;

    /// Give everything `login` owns, here and elsewhere (other databases
    /// included), to the running login: for a login of one tenant only.
    fn reassign_owned_sql(&self, login: &Login) -> Option<String>;

    /// `CONNECT` on `db` for `to`; `None` where a database grant gives it.
    fn connect_grant_sql(&self, db: &DbIdent, to: &ServerAccount) -> Option<String>;

    /// Rows of `(name,)`: which of `names` exist as schemas in the current
    /// database; `None` where schemas are databases.
    fn schemas_named_sql(&self, names: &[&str]) -> Option<CompiledStatement>;

    // ---- adopt ----

    /// How the running login comes to act for `role`'s objects: with
    /// `inherit`, using its rights (grants and owner changes on its
    /// objects); without, only SET to it (an owner change to it). `None`
    /// where objects have no owner.
    fn act_for_sql(&self, caps: &ServerCaps, role: &Login, inherit: bool) -> Option<ActFor>;

    /// Give an object a [`Self::foreign_owners_sql`] row names to `to`, or
    /// to the running login for `None`; `None` for a kind that follows another object.
    fn reown_sql(&self, kind: &str, object: &str, to: Option<&Login>) -> Option<String>;

    /// Give database `db` to the running login; `None` where databases
    /// have no owner.
    fn reown_database_sql(&self, db: &DbIdent) -> Option<String>;

    /// Up to six text columns: what [`Self::rebuild_definer_sql`] reads
    /// to recreate `name` in `db`. `None` where an owner change moves it.
    fn definer_source_sql(&self, db: &DbIdent, kind: Defined, name: &str) -> Option<Source>;

    /// The statements that recreate `name` as the running login from a
    /// [`Self::definer_source_sql`] row, run in its database; `None` for
    /// a text whose header does not parse.
    fn rebuild_definer_sql(&self, kind: Defined, name: &str, row: &SourceRow) -> Option<Rebuild>;

    /// Create, then drop, table `name`: a login that migrates may.
    fn probe_table_sql(&self, name: &str) -> [String; 2];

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

/// The privileges in a catalog cell (`Execute,Alter Routine`), upper case;
/// MySQL's `Grant` is `GRANT OPTION`. `None` unless letters and spaces only.
pub(super) fn privilege_words(cell: &str) -> Option<Vec<String>> {
    let words: Vec<String> = cell
        .split(',')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|w| {
            if w.eq_ignore_ascii_case("grant") {
                "GRANT OPTION".to_owned()
            } else {
                w.to_uppercase()
            }
        })
        .collect();
    let plain = |w: &String| w.chars().all(|c| c.is_ascii_alphabetic() || c == ' ');
    (!words.is_empty() && words.iter().all(plain)).then_some(words)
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
