//! Validated names for server-level DDL: a tenant's database and its
//! login. The `Dialect` emitters take these types, so a system database
//! or an unquotable name never reaches `CREATE DATABASE` / `CREATE USER`.

use std::fmt;

/// Postgres databases no tenant operation may create, drop or own.
pub(crate) const PG_SYSTEM_DATABASES: &[&str] = &["postgres", "template0", "template1"];

/// MySQL / MariaDB schemas no tenant operation may create, drop or own.
pub(crate) const MYSQL_SYSTEM_DATABASES: &[&str] =
    &["mysql", "information_schema", "performance_schema", "sys"];

/// A system database of either server, as stored (lowercase).
fn is_system_database(name: &str) -> bool {
    PG_SYSTEM_DATABASES
        .iter()
        .chain(MYSQL_SYSTEM_DATABASES)
        .any(|s| *s == name)
}

/// A Postgres schema no tenant may own: `pg_*`, `information_schema`, the
/// registry's `public` and the engine's own schemas.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
fn is_reserved_schema(name: &str) -> bool {
    name.starts_with("pg_")
        || name == "information_schema"
        || name == "public"
        || crate::migrate::v2::render::ENGINE_SCHEMAS.contains(&name)
}

/// Refuse a sibling name a server or the framework keeps for itself, in
/// any case: MySQL may fold names to lowercase.
///
/// # Errors
/// [`SchemaAliasError::Reserved`](super::SchemaAliasError::Reserved).
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
pub(crate) fn refuse_reserved(name: &str) -> Result<(), super::SchemaAliasError> {
    let lower = name.to_ascii_lowercase();
    if is_system_database(&lower) || is_reserved_schema(&lower) {
        return Err(super::SchemaAliasError::Reserved {
            name: name.to_owned(),
        });
    }
    Ok(())
}

/// The Postgres database an admin connects to for server-level DDL:
/// `CREATE`/`DROP DATABASE` cannot run inside the target database.
#[cfg(feature = "postgres")]
pub(crate) const PG_MAINTENANCE_DATABASE: &str = "postgres";

/// MySQL caps user names at 32 characters; the strictest backend wins.
const LOGIN_MAX_LEN: usize = 32;

/// A name refused by [`DatabaseName`], [`LoginName`], [`Login`] or
/// [`LoginPassword`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidName(String);

/// A database an operator named in a tenant URL, to drop on purge: any
/// name but a system database's. Unlike [`DatabaseName`] it need not be a
/// slug; it is only ever quoted, so it never reaches a grant.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(feature = "tenancy")]
pub(crate) struct BroughtDatabase(String);

#[cfg(feature = "tenancy")]
impl BroughtDatabase {
    /// Refuses only `backend`'s own system databases: `sys` is a fine
    /// Postgres database name.
    pub(crate) fn new(name: &str, backend: super::DialectKind) -> Result<Self, InvalidName> {
        let lower = name.to_ascii_lowercase();
        if name.is_empty() {
            return Err(InvalidName(
                "the tenant's database URL names no database".into(),
            ));
        }
        let system = match backend {
            super::DialectKind::Postgres => PG_SYSTEM_DATABASES,
            super::DialectKind::Mysql => MYSQL_SYSTEM_DATABASES,
            _ => &[],
        };
        if system.contains(&lower.as_str()) {
            return Err(InvalidName(format!("`{name}` is a system database")));
        }
        Ok(Self(name.to_owned()))
    }

    /// `DROP DATABASE IF EXISTS`, the name quoted by `dialect`.
    pub(crate) fn drop_sql(&self, dialect: &dyn super::Dialect) -> String {
        format!("DROP DATABASE IF EXISTS {}", dialect.quote_ident(&self.0))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A tenant database name is always one a purge may drop.
#[cfg(feature = "tenancy")]
impl From<&DatabaseName> for BroughtDatabase {
    fn from(name: &DatabaseName) -> Self {
        Self(name.0.clone())
    }
}

/// A database a tenant login is granted, as the URL names it. Unlike
/// [`DatabaseName`] it may hold `_`; how a MySQL grant escapes that depends
/// on the server, so the emitter decides.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg(feature = "tenancy")]
#[non_exhaustive]
pub struct DbIdent(String);

#[cfg(feature = "tenancy")]
impl DbIdent {
    /// `BroughtDatabase`'s refusals, plus `%`, `\`, `'`, a backtick or
    /// NUL, which a grant could misread: fail closed, rename it.
    ///
    /// # Errors
    /// [`InvalidName`] naming the refusal.
    pub fn new(name: &str, backend: super::DialectKind) -> Result<Self, InvalidName> {
        BroughtDatabase::new(name, backend)?;
        if name.contains(['%', '\\', '\'', '`', '\0']) {
            return Err(InvalidName(format!(
                "database `{}` holds `%`, `\\`, `'`, a backtick or NUL, which a grant could \
                 misread: rename it",
                name.escape_debug()
            )));
        }
        Ok(Self(name.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A tenant database name holds none of the refused characters.
#[cfg(feature = "tenancy")]
impl From<&DatabaseName> for DbIdent {
    fn from(name: &DatabaseName) -> Self {
        Self(name.0.clone())
    }
}

/// The server a login lives on: `host:port` (or a socket path), lowercase,
/// with the backend's default port filled in. Login names are per server.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg(feature = "tenancy")]
#[non_exhaustive]
pub struct ServerHost(String);

#[cfg(feature = "tenancy")]
impl ServerHost {
    /// # Errors
    /// [`InvalidName`] for an empty host or one holding NUL.
    pub fn new(host: &str, port: u16) -> Result<Self, InvalidName> {
        if host.is_empty() || host.contains('\0') {
            return Err(InvalidName(
                "a server host must be non-empty and hold no NUL".into(),
            ));
        }
        Ok(Self(format!("{}:{port}", host.to_ascii_lowercase())))
    }

    /// A Postgres pool's server, as it dials it.
    #[cfg(feature = "postgres")]
    pub(crate) fn of_pg(o: &sqlx::postgres::PgConnectOptions) -> Self {
        Self(format!(
            "{}:{}",
            super::pg_dial_host(o).to_ascii_lowercase(),
            o.get_port()
        ))
    }

    /// A MySQL pool's server: its socket, else `host:port`.
    #[cfg(feature = "mysql")]
    pub(crate) fn of_mysql(o: &sqlx::mysql::MySqlConnectOptions) -> Self {
        match o.get_socket() {
            Some(socket) => Self(socket.to_string_lossy().into_owned()),
            None => Self(format!(
                "{}:{}",
                o.get_host().to_ascii_lowercase(),
                o.get_port()
            )),
        }
    }

    /// Whether both name one server, however the host is spelled. The stored
    /// text stays as written: login names are derived from it.
    pub(crate) fn same_server(&self, other: &Self) -> bool {
        let split = |s: &'_ Self| match s.0.rsplit_once(':') {
            Some((host, port)) => (normalized_host(host), port.to_owned()),
            None => (s.0.clone(), String::new()),
        };
        split(self) == split(other)
    }

    /// The server a URL connects to; `None` when unreadable or SQLite.
    pub(crate) fn of_url(url: &str) -> Option<Self> {
        use crate::core::tenant::BackendKind;
        match BackendKind::of_url(url)? {
            #[cfg(feature = "postgres")]
            BackendKind::Postgres => url
                .parse::<sqlx::postgres::PgConnectOptions>()
                .ok()
                .map(|o| Self::of_pg(&o)),
            #[cfg(feature = "mysql")]
            BackendKind::MySql => url
                .parse::<sqlx::mysql::MySqlConnectOptions>()
                .ok()
                .map(|o| Self::of_mysql(&o)),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// `[::1]` → `::1`, `DB.Example.` → `db.example`.
#[cfg(feature = "tenancy")]
pub(crate) fn normalized_host(h: &str) -> String {
    let h = h.trim();
    let h = h
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(h);
    h.strip_suffix('.').unwrap_or(h).to_ascii_lowercase()
}

/// Every tenant login's name starts with this; no other login may.
#[cfg(feature = "tenancy")]
pub(crate) const TENANT_LOGIN_PREFIX: &str = "rgo_t_";

/// What a tenant login is derived for. Login names are global to the
/// server, so a schema's scope names its database and a database's its server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg(feature = "tenancy")]
#[non_exhaustive]
pub struct LoginScope(Scope);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg(feature = "tenancy")]
enum Scope {
    Schema { database: String, schema: String },
    Database { server: ServerHost, db: DbIdent },
}

#[cfg(feature = "tenancy")]
impl LoginScope {
    /// A schema tenant: hashes `database\0schema`, as schema roles always have.
    ///
    /// # Errors
    /// [`InvalidName`] for an empty name or one holding NUL, which could
    /// make two scopes hash alike.
    pub fn schema(database: &str, schema: &str) -> Result<Self, InvalidName> {
        if [database, schema]
            .iter()
            .any(|n| n.is_empty() || n.contains('\0'))
        {
            return Err(InvalidName(
                "a schema tenant's database and schema must be non-empty and hold no NUL".into(),
            ));
        }
        Ok(Self(Scope::Schema {
            database: database.to_owned(),
            schema: schema.to_owned(),
        }))
    }

    /// A database tenant: hashes `"\0database\0" + server + "\0" + name`.
    /// No database name starts with NUL, so it never equals a schema scope.
    #[must_use]
    pub fn database(server: ServerHost, db: DbIdent) -> Self {
        Self(Scope::Database { server, db })
    }

    /// `(database, schema)` of a schema scope.
    #[must_use]
    pub fn schema_parts(&self) -> Option<(&str, &str)> {
        match &self.0 {
            Scope::Schema { database, schema } => Some((database, schema)),
            Scope::Database { .. } => None,
        }
    }

    /// The database of a database scope.
    #[must_use]
    pub fn db(&self) -> Option<&DbIdent> {
        match &self.0 {
            Scope::Database { db, .. } => Some(db),
            Scope::Schema { .. } => None,
        }
    }

    /// The server of a database scope.
    #[must_use]
    pub fn server(&self) -> Option<&ServerHost> {
        match &self.0 {
            Scope::Database { server, .. } => Some(server),
            Scope::Schema { .. } => None,
        }
    }

    /// `rgo_t_` and 24 hex digits of the scope's SHA-256.
    #[must_use]
    pub fn login_name(&self) -> LoginName {
        use sha2::{Digest, Sha256};
        let input = match &self.0 {
            Scope::Schema { database, schema } => format!("{database}\0{schema}"),
            Scope::Database { server, db } => {
                format!("\0database\0{}\0{}", server.as_str(), db.as_str())
            }
        };
        let digest = Sha256::digest(input.as_bytes());
        let name = format!(
            "{TENANT_LOGIN_PREFIX}{}",
            &crate::hex::hex_encode(&digest)[..24]
        );
        LoginName(name)
    }
}

/// A tenant database name: `[a-z0-9_-]`, at most 63 characters, a letter
/// or digit at either end, never a system database.
///
/// No `%`. A `_` is a wildcard in MySQL's `GRANT … ON db.*`, so every grant
/// on a database escapes it (see the MySQL login dialect).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DatabaseName(String);

impl DatabaseName {
    /// # Errors
    /// [`InvalidName`] when `name` is not a slug or names a system database.
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidName> {
        let name = name.into();
        if name.is_empty() || name.len() > 63 {
            return Err(InvalidName(format!(
                "database name `{name}` must be 1 to 63 characters"
            )));
        }
        let legal = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_';
        let ends = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if !name.bytes().all(legal)
            || !ends(name.as_bytes().first())
            || !ends(name.as_bytes().last())
        {
            return Err(InvalidName(format!(
                "database name `{name}` may hold only lowercase letters, digits, `_` and `-`, \
                 with a letter or digit at each end"
            )));
        }
        if is_system_database(&name) {
            return Err(InvalidName(format!(
                "`{name}` is a system database and cannot belong to a tenant"
            )));
        }
        Ok(Self(name))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DatabaseName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A sibling database (Postgres: schema) a schema-alias rule names:
/// `[a-z0-9_]`, starting with a letter, at most 63 bytes, never a system
/// or reserved name. Lowercase only, so `=` agrees on every MySQL
/// `lower_case_table_names`. Unlike [`DatabaseName`] it may hold `_`,
/// which a MySQL grant's emitter escapes as the server reads it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct SiblingName(String);

impl SiblingName {
    /// # Errors
    /// [`SchemaAliasError::BadSiblingName`](super::SchemaAliasError::BadSiblingName)
    /// or [`SchemaAliasError::Reserved`](super::SchemaAliasError::Reserved).
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) fn new(name: &str) -> Result<Self, super::SchemaAliasError> {
        let legal = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        let first = name.as_bytes().first().copied();
        if name.len() > 63
            || !first.is_some_and(|b| b.is_ascii_lowercase())
            || !name.bytes().all(legal)
        {
            return Err(super::SchemaAliasError::BadSiblingName {
                name: name.to_owned(),
            });
        }
        refuse_reserved(name)?;
        Ok(Self(name.to_owned()))
    }

    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// `CREATE DATABASE IF NOT EXISTS` in utf8mb4 (MySQL) or `CREATE SCHEMA
    /// IF NOT EXISTS` (Postgres); `None` on SQLite.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) fn create_sql(
        &self,
        d: &dyn super::Dialect,
        collation: Option<&Collation>,
    ) -> Option<String> {
        let q = d.quote_ident(&self.0);
        match d.kind() {
            super::DialectKind::Mysql => {
                let collate =
                    collation.map_or_else(String::new, |c| format!(" COLLATE {}", c.as_str()));
                Some(format!(
                    "CREATE DATABASE IF NOT EXISTS {q} CHARACTER SET utf8mb4{collate}"
                ))
            }
            super::DialectKind::Postgres => Some(format!("CREATE SCHEMA IF NOT EXISTS {q}")),
            super::DialectKind::Sqlite => None,
        }
    }

    /// `DROP DATABASE IF EXISTS` (MySQL) or `DROP SCHEMA IF EXISTS … CASCADE`
    /// (Postgres); `None` on SQLite.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) fn drop_sql(&self, d: &dyn super::Dialect) -> Option<String> {
        let q = d.quote_ident(&self.0);
        match d.kind() {
            super::DialectKind::Mysql => Some(format!("DROP DATABASE IF EXISTS {q}")),
            super::DialectKind::Postgres => Some(format!("DROP SCHEMA IF EXISTS {q} CASCADE")),
            super::DialectKind::Sqlite => None,
        }
    }

    /// One row, one count: whether the database (Postgres: schema) exists.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) fn exists_sql(&self, d: &dyn super::Dialect) -> Option<super::CompiledStatement> {
        let sql = match d.kind() {
            super::DialectKind::Mysql => {
                "SELECT count(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?"
            }
            super::DialectKind::Postgres => {
                "SELECT count(*) FROM pg_catalog.pg_namespace WHERE nspname = $1"
            }
            super::DialectKind::Sqlite => return None,
        };
        Some(super::CompiledStatement::with_text(
            sql.to_owned(),
            [self.0.clone()],
        ))
    }
}

impl fmt::Display for SiblingName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a login may do in a database, schema or sibling. A grant hands out
/// these privileges and a rights check asks for the same ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
#[non_exhaustive]
pub enum Rights {
    /// Create it and migrate its tables: the login that runs migrations.
    Migrate,
    /// Read and write rows: a per-tenant sibling, when another login migrates.
    Rows,
    /// Read rows: a shared sibling.
    Read,
}

impl Rights {
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) fn privileges(self) -> &'static [&'static str] {
        match self {
            Self::Migrate => &[
                "SELECT",
                "INSERT",
                "UPDATE",
                "DELETE",
                "CREATE",
                "DROP",
                "ALTER",
                "INDEX",
                "REFERENCES",
            ],
            Self::Rows => &["SELECT", "INSERT", "UPDATE", "DELETE"],
            Self::Read => &["SELECT"],
        }
    }
}

/// A database login name: `[a-z0-9_-]`, at most 32 characters, starting
/// with a letter or digit. Built-in and reserved role names are refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LoginName(String);

impl LoginName {
    /// # Errors
    /// [`InvalidName`] when `name` breaks the rule above.
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidName> {
        let name = name.into();
        if name.is_empty() || name.len() > LOGIN_MAX_LEN {
            return Err(InvalidName(format!(
                "login name `{name}` must be 1 to {LOGIN_MAX_LEN} characters"
            )));
        }
        let legal = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_';
        if !name.bytes().all(legal) || !name.as_bytes()[0].is_ascii_alphanumeric() {
            return Err(InvalidName(format!(
                "login name `{name}` may hold only lowercase letters, digits, `_` and `-`, \
                 and must start with a letter or digit"
            )));
        }
        let reserved = [
            "postgres",
            "public",
            "none",
            "current_user",
            "current_role",
            "session_user",
            "root",
            "mysql",
            "sys",
        ];
        if reserved.contains(&name.as_str()) || name.starts_with("pg_") {
            return Err(InvalidName(format!("login name `{name}` is reserved")));
        }
        Ok(Self(name))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LoginName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A login and, on MySQL, the host it may connect from (`%` by default).
/// Postgres ignores the host.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Login {
    name: LoginName,
    host: String,
}

impl Login {
    #[must_use]
    pub fn new(name: LoginName) -> Self {
        Self {
            name,
            host: "%".to_owned(),
        }
    }

    /// Limit a MySQL login to `host` (`10.0.%`, `app.internal`, …).
    ///
    /// # Errors
    /// [`InvalidName`] for an empty, over-long or control-character host.
    pub fn with_host(mut self, host: impl Into<String>) -> Result<Self, InvalidName> {
        let host = host.into();
        if host.is_empty() || host.len() > 255 || host.chars().any(char::is_control) {
            return Err(InvalidName(format!("login host `{host}` is not valid")));
        }
        self.host = host;
        Ok(self)
    }

    #[must_use]
    pub fn name(&self) -> &LoginName {
        &self.name
    }

    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The account as a server names it.
    #[cfg(feature = "tenancy")]
    pub(crate) fn account(&self) -> ServerAccount {
        ServerAccount {
            user: self.name.as_str().to_owned(),
            host: Some(self.host.clone()),
        }
    }
}

/// A login's password. Never printed: `Debug` shows `***`.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginPassword(String);

impl LoginPassword {
    /// Any non-empty text without NUL; the emitters escape the rest.
    ///
    /// # Errors
    /// [`InvalidName`] for an empty password or one holding NUL.
    pub fn new(password: impl Into<String>) -> Result<Self, InvalidName> {
        let password = password.into();
        if password.is_empty() || password.contains('\0') || password.len() > 255 {
            return Err(InvalidName(
                "a password must be 1 to 255 bytes and hold no NUL".to_owned(),
            ));
        }
        Ok(Self(password))
    }

    /// 32 URL-safe characters from the OS CSPRNG: 192 bits, and safe in a
    /// connection URL without escaping.
    #[cfg(feature = "_rand")]
    #[must_use]
    pub fn generate() -> Self {
        Self(crate::crypto::random::get_random_token_urlsafe(32))
    }

    /// The plain text, for the one place that needs it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// What Postgres' `PASSWORD` gets: a SCRAM-SHA-256 verifier for
    /// printable ASCII (SASLprep leaves it unchanged, so clients agree),
    /// else the text. Only the login emitters send one.
    #[cfg(feature = "tenancy")]
    pub(crate) fn pg_secret(&self) -> std::borrow::Cow<'_, str> {
        if self.0.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            use rand::Rng as _;
            let salt: [u8; 16] = rand::rngs::OsRng.gen();
            return scram_sha256_verifier(&self.0, &salt, 4096).into();
        }
        std::borrow::Cow::Borrowed(&self.0)
    }
}

/// The verifier Postgres stores for SCRAM-SHA-256 (RFC 5802 / 7677).
#[cfg(feature = "tenancy")]
pub(crate) fn scram_sha256_verifier(password: &str, salt: &[u8], iterations: u32) -> String {
    use hmac::{Hmac, Mac};
    use sha2::{Digest, Sha256};
    let hmac = |key: &[u8], parts: &[&[u8]]| {
        let mut m = <Hmac<Sha256>>::new_from_slice(key).expect("HMAC accepts any key length");
        for p in parts {
            m.update(p);
        }
        m.finalize().into_bytes()
    };
    // Hi(): PBKDF2-HMAC-SHA-256 with one output block.
    let mut u = hmac(password.as_bytes(), &[salt, &1u32.to_be_bytes()]);
    let mut salted = u;
    for _ in 1..iterations {
        u = hmac(password.as_bytes(), &[&u]);
        for (s, b) in salted.iter_mut().zip(u.iter()) {
            *s ^= b;
        }
    }
    let stored = Sha256::digest(hmac(&salted, &[b"Client Key"]));
    let server = hmac(&salted, &[b"Server Key"]);
    format!(
        "SCRAM-SHA-256${iterations}:{}${}:{}",
        base64_std(salt),
        base64_std(&stored),
        base64_std(&server)
    )
}

/// Standard, padded base64; `tenancy` does not pull the base64 crate.
#[cfg(feature = "tenancy")]
fn base64_std(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A collation for a new MySQL tenant database: `utf8mb4_` and then
/// `[a-z0-9_]`, so it is safe unquoted and fits the utf8mb4 character set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collation(String);

impl Collation {
    /// # Errors
    /// [`InvalidName`] for anything but a utf8mb4 collation name.
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidName> {
        let name = name.into();
        let rest = name.strip_prefix("utf8mb4_").unwrap_or_default();
        let legal = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        if rest.is_empty() || name.len() > 64 || !rest.bytes().all(legal) {
            return Err(InvalidName(format!("`{name}` is not a utf8mb4 collation")));
        }
        Ok(Self(name))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for LoginPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LoginPassword(***)")
    }
}

/// A server-level right a tenant create needs from the login doing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AdminRight {
    /// Create and drop databases. SQLite: write files in the directory.
    CreateDatabase,
    /// Create and drop logins.
    CreateLogin,
    /// Grant a new login all rights on its database.
    Grant,
    /// Create a schema in the current database.
    CreateSchema,
    /// Create and migrate one sibling database of a schema-alias rule.
    Sibling,
}

/// A login as its server names it. `host` is MySQL's account host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerAccount {
    pub user: String,
    pub host: Option<String>,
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

/// What one `SHOW GRANTS` line grants on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GrantScope {
    /// `ON *.*`.
    Global,
    /// `ON <pattern>.*`: the pattern unquoted, its `\_` / `\%` kept.
    Database(String),
}

/// `(scope, privilege, grantable)` for each privilege of the server-wide
/// and database-wide lines of `SHOW GRANTS`. Table, routine and role lines
/// are skipped; `ALL` expands to every right probed. The lines can hold a
/// password hash, so they are never shown.
fn mysql_grants(lines: &[String]) -> Vec<(GrantScope, String, bool)> {
    let mut out = Vec::new();
    for line in lines {
        let Some((privs, rest)) = line
            .strip_prefix("GRANT ")
            .and_then(|r| r.split_once(" ON "))
        else {
            continue;
        };
        let Some((scope, to)) = grant_scope(rest) else {
            continue;
        };
        let grantable = to.contains(" WITH GRANT OPTION");
        for p in privs.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if p.eq_ignore_ascii_case("ALL") || p.eq_ignore_ascii_case("ALL PRIVILEGES") {
                let all = MYSQL_DB_PRIVILEGES
                    .iter()
                    .chain(MARIADB_DB_PRIVILEGES)
                    .chain(&["CREATE USER"]);
                out.extend(all.map(|a| (scope.clone(), (*a).to_owned(), grantable)));
                // Server-wide `ALL` also holds SUPER (MariaDB root, 5.7 short form).
                if scope == GrantScope::Global {
                    out.push((scope.clone(), "SUPER".to_owned(), grantable));
                }
            } else {
                out.push((scope.clone(), p.to_owned(), grantable));
            }
        }
    }
    out
}

/// The scope a line's `ON …` names, and the rest from ` TO `.
fn grant_scope(on: &str) -> Option<(GrantScope, &str)> {
    if let Some(to) = on.strip_prefix("*.* TO ") {
        return Some((GrantScope::Global, to));
    }
    // A backtick-quoted name, `` doubling a backtick inside it.
    let body = on.strip_prefix('`')?;
    let mut name = String::new();
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        if c != '`' {
            name.push(c);
            continue;
        }
        if body[i + 1..].starts_with('`') {
            name.push('`');
            chars.next();
            continue;
        }
        let to = body[i + 1..].strip_prefix(".* TO ")?;
        return Some((GrantScope::Database(name), to));
    }
    None
}

/// Whether a database grant's `pattern` covers database `name`: `_` and
/// `%` are wildcards, `\` makes the next character literal.
fn grant_pattern_covers(pattern: &[u8], name: &[u8]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some((b'\\', rest)) => match rest.split_first() {
            Some((c, r)) => name.first() == Some(c) && grant_pattern_covers(r, &name[1..]),
            None => false,
        },
        Some((b'_', rest)) => !name.is_empty() && grant_pattern_covers(rest, &name[1..]),
        Some((b'%', rest)) => (0..=name.len()).any(|i| grant_pattern_covers(rest, &name[i..])),
        Some((c, rest)) => name.first() == Some(c) && grant_pattern_covers(rest, &name[1..]),
    }
}

/// The global privileges in `SHOW GRANTS` lines, as (privilege,
/// grantable).
pub(crate) fn mysql_global_privileges(lines: &[String]) -> Vec<(String, bool)> {
    mysql_grants(lines)
        .into_iter()
        .filter(|(scope, ..)| *scope == GrantScope::Global)
        .map(|(_, p, g)| (p, g))
        .collect()
}

/// The privileges `SHOW GRANTS` lines give on database `name`: the global
/// ones and those of each database grant whose pattern covers it.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
pub(crate) fn mysql_privileges_on(lines: &[String], name: &str) -> Vec<String> {
    mysql_grants(lines)
        .into_iter()
        .filter(|(scope, ..)| match scope {
            GrantScope::Global => true,
            GrantScope::Database(p) => grant_pattern_covers(p.as_bytes(), name.as_bytes()),
        })
        .map(|(_, p, _)| p)
        .collect()
}

/// Whether `SHOW GRANTS` lines give the server-wide `SUPER` (`ALL` holds it).
pub(crate) fn mysql_holds_super(lines: &[String]) -> bool {
    mysql_global_privileges(lines)
        .iter()
        .any(|(p, _)| p.eq_ignore_ascii_case("SUPER"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::{Dialect, MySql, Postgres, Sqlite};

    #[test]
    fn global_all_privileges_holds_super() {
        let g = |l: &str| vec![l.to_owned()];
        assert!(mysql_holds_super(&g(
            "GRANT ALL PRIVILEGES ON *.* TO `root`@`localhost` WITH GRANT OPTION"
        )));
        assert!(mysql_holds_super(&g("GRANT ALL ON *.* TO 'u'@'%'")));
        assert!(!mysql_holds_super(&g(
            "GRANT ALL PRIVILEGES ON `d`.* TO `u`@`%`"
        )));
        assert!(!mysql_holds_super(&g("GRANT SELECT ON *.* TO `u`@`%`")));
    }

    fn db(s: &str) -> DatabaseName {
        DatabaseName::new(s).unwrap()
    }

    #[test]
    fn database_name_is_a_slug_and_not_a_system_database() {
        assert_eq!(db("acme-shop").as_str(), "acme-shop");
        assert_eq!(db("app_0a1b2c3d4e5f_web").as_str(), "app_0a1b2c3d4e5f_web");
        for bad in [
            "",
            "-a",
            "a-",
            "_a",
            "a_",
            "Acme",
            "a%b",
            "a\"b",
            "a`b",
            "postgres",
            "template1",
            "mysql",
            "sys",
        ] {
            assert!(DatabaseName::new(bad).is_err(), "{bad:?} accepted");
        }
        assert!(DatabaseName::new("a".repeat(64)).is_err());
    }

    #[test]
    fn sibling_name_is_lowercase_and_never_reserved() {
        for ok in ["acme_dw", "d1", "app_0123456789ab_dw"] {
            assert_eq!(SiblingName::new(ok).unwrap().as_str(), ok);
        }
        for bad in [
            "",
            "Acme_dw",
            "1dw",
            "_dw",
            "a-b",
            "a`b",
            "a%b",
            &"a".repeat(64),
        ] {
            assert!(
                matches!(
                    SiblingName::new(bad),
                    Err(crate::sql::SchemaAliasError::BadSiblingName { .. })
                ),
                "{bad:?} accepted"
            );
        }
        for reserved in [
            "public",
            "pg_temp",
            "information_schema",
            "extensions",
            "mysql",
            "postgres",
        ] {
            assert!(
                matches!(
                    SiblingName::new(reserved),
                    Err(crate::sql::SchemaAliasError::Reserved { .. })
                ),
                "{reserved:?} accepted"
            );
        }
    }

    #[test]
    fn sibling_emitters_per_dialect() {
        let s = SiblingName::new("acme_dw").unwrap();
        let c = Collation::new("utf8mb4_0900_ai_ci").unwrap();
        assert_eq!(
            s.create_sql(&MySql, Some(&c)).unwrap(),
            "CREATE DATABASE IF NOT EXISTS `acme_dw` CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci"
        );
        assert_eq!(
            s.create_sql(&Postgres, None).unwrap(),
            r#"CREATE SCHEMA IF NOT EXISTS "acme_dw""#
        );
        assert_eq!(
            s.drop_sql(&MySql).unwrap(),
            "DROP DATABASE IF EXISTS `acme_dw`"
        );
        assert_eq!(
            s.drop_sql(&Postgres).unwrap(),
            r#"DROP SCHEMA IF EXISTS "acme_dw" CASCADE"#
        );
        assert!(s.create_sql(&Sqlite, None).is_none());
        assert!(s.drop_sql(&Sqlite).is_none());
        assert!(s.exists_sql(&Sqlite).is_none());
    }

    #[test]
    fn login_name_rule() {
        assert!(LoginName::new("acme-shop").is_ok());
        assert!(LoginName::new("a_b").is_ok());
        for bad in [
            "", "_a", "-a", "A", "root", "postgres", "pg_x", "a'b", "a b",
        ] {
            assert!(LoginName::new(bad).is_err(), "{bad:?} accepted");
        }
        assert!(LoginName::new("a".repeat(33)).is_err());
    }

    #[test]
    fn password_debug_hides_it() {
        let secret = crate::testkit::secrets::password("login");
        let pw = LoginPassword::new(secret.as_str()).unwrap();
        assert!(!format!("{pw:?}").contains(&secret));
        assert!(LoginPassword::new("").is_err());
        assert!(LoginPassword::new("a\0b").is_err());
    }

    #[test]
    fn postgres_database_ddl_quotes_names() {
        let d = Postgres;
        assert_eq!(
            d.create_database_sql(&db("acme-shop"), None).unwrap(),
            r#"CREATE DATABASE "acme-shop""#
        );
        assert_eq!(
            d.drop_database_sql(&db("acme-shop")).unwrap(),
            r#"DROP DATABASE IF EXISTS "acme-shop""#
        );
        assert_eq!(
            d.force_drop_database_sql(&db("acme-shop")).unwrap(),
            r#"DROP DATABASE IF EXISTS "acme-shop" WITH (FORCE)"#
        );
        let sessions = d.database_sessions_sql("a", "rustango-tenant:7").unwrap();
        assert!(
            sessions.sql.contains("IS DISTINCT FROM $2"),
            "{}",
            sessions.sql
        );
        let end = d.end_sessions_sql("a", "rustango-tenant:7").unwrap();
        assert!(end.sql.contains("pg_terminate_backend") && end.sql.contains("= $2"));
        assert_eq!(
            d.allow_connections_sql("a\"b", false).unwrap(),
            r#"ALTER DATABASE "a""b" ALLOW_CONNECTIONS false"#
        );
    }

    #[test]
    fn mysql_has_no_session_control() {
        let d = MySql;
        assert!(d.end_sessions_sql("a", "t").is_none());
        assert!(d.allow_connections_sql("a", false).is_none());
        assert!(d.database_allows_connections_sql("a").is_none());
    }

    #[test]
    fn mysql_database_ddl_quotes_names() {
        let d = MySql;
        assert_eq!(
            d.create_database_sql(&db("acme-shop"), None).unwrap(),
            "CREATE DATABASE `acme-shop` CHARACTER SET utf8mb4"
        );
        let cs = Collation::new("utf8mb4_0900_as_cs").unwrap();
        assert_eq!(
            d.create_database_sql(&db("a"), Some(&cs)).unwrap(),
            "CREATE DATABASE `a` CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_as_cs"
        );
        for bad in [
            "latin1_swedish_ci",
            "utf8mb4_x; DROP",
            "utf8mb4_",
            "UTF8MB4_BIN",
        ] {
            assert!(Collation::new(bad).is_err(), "{bad}");
        }
        assert!(d.force_drop_database_sql(&db("a")).is_none());
    }

    /// Expected value from Python's `hashlib.pbkdf2_hmac` + `hmac`.
    #[cfg(feature = "tenancy")]
    #[test]
    fn scram_verifier_matches_an_independent_implementation() {
        let salt: Vec<u8> = (0..16).collect();
        assert_eq!(
            scram_sha256_verifier("pencil", &salt, 4096),
            "SCRAM-SHA-256$4096:AAECAwQFBgcICQoLDA0ODw==\
             $zHCdol2044/ZyWzPLi7oxApCkamKw9Z+E4U/QApd/5Y=\
             :dd5peBOitVnLNFu7VmwP+HiDaaw4OUCv396eVCWhYiE="
        );
    }

    #[test]
    fn sqlite_has_no_server_ddl() {
        let d = Sqlite;
        assert!(d.create_database_sql(&db("a"), None).is_none());
        assert!(d.database_sessions_sql("a", "t").is_none());
    }
}
