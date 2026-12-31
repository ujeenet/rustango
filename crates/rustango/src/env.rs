//! Typed readers for environment variables.
//!
//! Each reader parses `std::env::var` into the type you ask for and
//! returns a `Result`, so a missing or bad value fails at startup
//! instead of quietly defaulting inside a handler.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::env;
//! use std::time::Duration;
//!
//! struct AppConfig {
//!     database_url: String,
//!     port: u16,
//!     debug: bool,
//!     allowed_hosts: Vec<String>,
//!     session_ttl: Duration,
//! }
//!
//! fn load_config() -> Result<AppConfig, env::EnvError> {
//!     Ok(AppConfig {
//!         database_url:  env::database_url_from_env()?,
//!         port:          env::with_default("PORT", 8080)?,
//!         debug:         env::with_default("DEBUG", false)?,
//!         allowed_hosts: env::list("ALLOWED_HOSTS").unwrap_or_default(),
//!         session_ttl:   env::duration_secs("SESSION_TTL_SECS").unwrap_or(Duration::from_secs(3600)),
//!     })
//! }
//! ```

#[cfg(feature = "config")]
use crate::config::DatabaseSettings;
use crate::sql::connect_diagnosis;
use crate::text_file;
use std::collections::BTreeSet;
use std::env::VarError;
use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;
use std::{any, env, fmt};

use crate::http::url_codec::url_encode;
use crate::sql::connect_diagnosis::{query_pairs, TLS_QUERY_KEYS};

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EnvError {
    #[error("environment variable `{0}` is not set")]
    Missing(String),
    #[error("environment variable `{name}` is not valid {ty}: {detail}")]
    Parse {
        name: String,
        ty: &'static str,
        detail: String,
    },
    /// A variable or `[database]` key needed to assemble a value (see
    /// [`database_url_from_env`]) is unset. The `hint` tells the
    /// operator what to set.
    #[error("`{name}` is not set: {hint}")]
    MissingRequired { name: String, hint: String },
    /// `DB_DRIVER`, or the scheme read from `DATABASE_URL`, is not a
    /// backend we support.
    #[error("unsupported DB driver `{0}` — expected one of: postgres, postgresql, mysql, mariadb, sqlite")]
    UnsupportedDriver(String),
}

fn lookup(name: &str) -> Option<String> {
    match env::var(name) {
        Ok(v) => Some(v),
        Err(VarError::NotPresent) => None,
        Err(VarError::NotUnicode(_)) => None,
    }
}

/// The names [`load_dotenv`] set. A variable the process was started with is
/// never one of them, so a command line can win over the file.
static FROM_DOTENV: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn is_from_dotenv(name: &str) -> bool {
    FROM_DOTENV
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(name)
}

/// Load the `.env` file of this folder, or of the nearest folder above it.
/// A variable that is already set keeps its value, and a missing file is
/// fine. A line it cannot read is named on stderr by number, never shown,
/// and the lines after it are not loaded.
///
/// Rustango remembers which names came from the file, so a database address
/// given on the command line wins over one in `.env`: see
/// [`database_url_from_env`]. Call it first in `main`.
///
/// ```no_run
/// rustango::env::load_dotenv();
/// ```
#[cfg(feature = "runtime")]
pub fn load_dotenv() {
    let Ok(cwd) = env::current_dir() else {
        return;
    };
    let Some(path) = cwd
        .ancestors()
        .map(|d| d.join(".env"))
        .find(|p| p.is_file())
    else {
        return;
    };
    let loaded = text_file::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|text| set_from_dotenv(&text));
    if let Err(why) = loaded {
        eprintln!("rustango: {}: {why}", path.display());
    }
}

/// Set every variable of `text` that is not set yet, and record its name.
#[cfg(feature = "runtime")]
fn set_from_dotenv(text: &str) -> Result<(), String> {
    for item in dotenv_items(text) {
        let (name, value) = item?;
        if env::var_os(&name).is_none() {
            env::set_var(&name, value);
            FROM_DOTENV
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(name);
        }
    }
    Ok(())
}

/// The variables of a `.env` text. An error names the bad line by number:
/// dotenvy's own message quotes the line, which may hold a password.
#[cfg(feature = "runtime")]
pub(crate) fn dotenv_items(
    text: &str,
) -> impl Iterator<Item = Result<(String, String), String>> + '_ {
    dotenvy::from_read_iter(std::io::Cursor::new(text)).map(move |item| {
        item.map_err(|e| match e {
            dotenvy::Error::LineParse(line, _) => {
                let at = text
                    .find(&line)
                    .map_or(0, |i| text[..i].matches('\n').count());
                format!("cannot parse line {}", at + 1)
            }
            _ => "cannot read the file".to_owned(),
        })
    })
}

/// Read a required env var and parse it into `T`.
///
/// # Errors
/// [`EnvError::Missing`] if the variable is unset.
/// [`EnvError::Parse`] if the value can't be parsed into `T`.
pub fn required<T>(name: &str) -> Result<T, EnvError>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    let raw = lookup(name).ok_or_else(|| EnvError::Missing(name.to_owned()))?;
    raw.parse::<T>().map_err(|e| EnvError::Parse {
        name: name.to_owned(),
        ty: any::type_name::<T>(),
        detail: e.to_string(),
    })
}

/// Read an env var, returning `default` when unset.
///
/// # Errors
/// [`EnvError::Parse`] if the variable is set but does not parse into
/// `T`. A typo is reported rather than replaced by the default,
/// because a wrong value is more dangerous than a missing one.
pub fn with_default<T>(name: &str, default: T) -> Result<T, EnvError>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    let Some(raw) = lookup(name) else {
        return Ok(default);
    };
    raw.parse::<T>().map_err(|e| EnvError::Parse {
        name: name.to_owned(),
        ty: any::type_name::<T>(),
        detail: e.to_string(),
    })
}

/// Read an optional env var. Returns `None` if unset, `Some(parsed)` if set.
///
/// # Errors
/// [`EnvError::Parse`] if the variable IS set but can't be parsed.
pub fn optional<T>(name: &str) -> Result<Option<T>, EnvError>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    let Some(raw) = lookup(name) else {
        return Ok(None);
    };
    raw.parse::<T>().map(Some).map_err(|e| EnvError::Parse {
        name: name.to_owned(),
        ty: any::type_name::<T>(),
        detail: e.to_string(),
    })
}

/// Read a comma-separated env var into a `Vec<T>`. Empty entries,
/// such as the one a trailing comma makes, are dropped. Gives `None`
/// when the variable is unset.
///
/// # Errors
/// [`EnvError::Parse`] if any entry can't be parsed into `T`.
pub fn list<T>(name: &str) -> Result<Option<Vec<T>>, EnvError>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    let Some(raw) = lookup(name) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let v = part.parse::<T>().map_err(|e| EnvError::Parse {
            name: name.to_owned(),
            ty: any::type_name::<T>(),
            detail: format!("entry `{part}`: {e}"),
        })?;
        out.push(v);
    }
    Ok(Some(out))
}

/// Read an env var as a `Duration`, reading the value as seconds.
///
/// # Errors
/// [`EnvError::Missing`] when unset.
/// [`EnvError::Parse`] when the value isn't a non-negative integer.
pub fn duration_secs(name: &str) -> Result<Duration, EnvError> {
    let secs: u64 = required(name)?;
    Ok(Duration::from_secs(secs))
}

/// Read an env var as a `Duration`, reading the value as milliseconds.
///
/// # Errors
/// As [`duration_secs`].
pub fn duration_millis(name: &str) -> Result<Duration, EnvError> {
    let ms: u64 = required(name)?;
    Ok(Duration::from_millis(ms))
}

/// Whether the yes/no variable `name` is on. Unset or blank is off, and so is
/// a word [`parse_flag`] does not know, with a warning.
#[cfg(feature = "tenancy")]
pub(crate) fn flag(name: &str) -> bool {
    let Ok(raw) = env::var(name) else {
        return false;
    };
    parse_flag(&raw).unwrap_or_else(|| {
        if !raw.trim().is_empty() {
            tracing::warn!(target: "rustango::env", name, "not a yes/no value, so it counts as off: use 1 or 0");
        }
        false
    })
}

/// The one yes/no set rustango reads flags with, any case: `1`/`true`/
/// `yes`/`on` and `0`/`false`/`no`/`off`. `None` for anything else.
pub(crate) fn parse_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The one tier parser: trimmed, lowercase, `production` as `prod`,
/// `dev` when blank. Config files, cookies, logging and the audit all use it.
pub(crate) fn canonical_tier(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => "dev".to_owned(),
        "production" => "prod".to_owned(),
        other => other.to_owned(),
    }
}

/// `RUSTANGO_ENV` through [`canonical_tier`].
pub(crate) fn tier_from_env() -> String {
    canonical_tier(&env::var("RUSTANGO_ENV").unwrap_or_default())
}

/// `true` when `raw` names the production tier.
pub(crate) fn is_prod_tier(raw: &str) -> bool {
    canonical_tier(raw) == "prod"
}

/// `true` on a development tier, `dev` or `test`. Callers that read an unset
/// `RUSTANGO_ENV` as `dev` pass [`tier_from_env`]; a default that must stay
/// safe there asks [`names_dev_tier`].
pub(crate) fn is_dev_tier(raw: &str) -> bool {
    matches!(canonical_tier(raw).as_str(), "dev" | "test")
}

/// `true` when `RUSTANGO_ENV`, read as `env`, itself names a development
/// tier. Unset or blank does not: nobody said this is development.
pub(crate) fn names_dev_tier(env: Option<&str>) -> bool {
    env.is_some_and(|raw| !raw.trim().is_empty() && is_dev_tier(raw))
}

/// The deployment tier, from `RUSTANGO_ENV`: `dev` when unset, and
/// `production` read as `prod`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Tier(String);

impl Tier {
    /// The tier `RUSTANGO_ENV` names.
    #[must_use]
    pub fn current() -> Self {
        Self(tier_from_env())
    }

    /// The tier `raw` names, read like `RUSTANGO_ENV`.
    #[must_use]
    pub fn new(raw: &str) -> Self {
        Self(canonical_tier(raw))
    }

    /// The canonical name: `dev`, `prod`, `staging`, …
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `true` on the production tier.
    #[must_use]
    pub fn is_prod(&self) -> bool {
        self.0 == "prod"
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `RUSTANGO_BIND`; blank (an unset compose variable) counts as not set.
#[cfg_attr(not(any(feature = "manage", feature = "tenancy")), allow(dead_code))]
pub(crate) fn bind_from_env() -> Option<String> {
    non_blank("RUSTANGO_BIND")
}

/// `name`, unless it is unset or blank (an unset compose variable).
#[cfg_attr(not(any(feature = "manage", feature = "tenancy")), allow(dead_code))]
pub(crate) fn non_blank(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Listener address when neither `RUSTANGO_BIND` nor `[server] bind` is set:
/// all interfaces on prod and staging, like their scaffolded tiers; loopback elsewhere.
#[cfg_attr(not(any(feature = "manage", feature = "tenancy")), allow(dead_code))]
pub(crate) fn default_bind(tier: &str) -> &'static str {
    match canonical_tier(tier).as_str() {
        "prod" | "staging" => "0.0.0.0:8080",
        _ => "127.0.0.1:8080",
    }
}

// ------------------------------------------------------------------ Startup validation

/// One declared environment-variable requirement.
#[derive(Debug, Clone)]
pub struct EnvRequirement {
    pub name: String,
    pub description: String,
    pub required: bool,
}

/// Collects the env vars an app needs and reports every missing one
/// at once.
///
/// Run it at startup so a bad config gives one clear message instead
/// of a crash on the first DB call.
///
/// ## Quick start
///
/// ```ignore
/// use rustango::env::Validator;
///
/// Validator::new()
///     .require("DB_NAME", "The database name")
///     .require("SECRET_KEY", "32+ byte secret for cookie signing")
///     .optional("REDIS_URL", "Redis connection string (defaults to in-memory cache)")
///     .check_or_panic();
/// ```
#[derive(Default)]
pub struct Validator {
    reqs: Vec<EnvRequirement>,
}

impl Validator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a required env var.
    #[must_use]
    pub fn require(mut self, name: impl Into<String>, description: impl Into<String>) -> Self {
        self.reqs.push(EnvRequirement {
            name: name.into(),
            description: description.into(),
            required: true,
        });
        self
    }

    /// Add an optional env var. Missing ones are listed as a hint,
    /// not a failure.
    #[must_use]
    pub fn optional(mut self, name: impl Into<String>, description: impl Into<String>) -> Self {
        self.reqs.push(EnvRequirement {
            name: name.into(),
            description: description.into(),
            required: false,
        });
        self
    }

    /// Return the required vars that are unset. Optional ones are
    /// never included.
    #[must_use]
    pub fn check(&self) -> Vec<&EnvRequirement> {
        self.reqs
            .iter()
            .filter(|r| r.required && lookup(&r.name).is_none())
            .collect()
    }

    /// Like [`Self::check`], but returns a ready-to-print message
    /// listing each missing var and an `export` line for it.
    ///
    /// # Errors
    /// The formatted message, when a required var is missing.
    pub fn check_or_error(&self) -> Result<(), String> {
        let missing = self.check();
        if missing.is_empty() {
            return Ok(());
        }
        let mut out = String::from("Missing required environment variables:\n");
        for req in &missing {
            out.push_str(&format!("  - {} — {}\n", req.name, req.description));
        }
        out.push_str("\nSet them and re-run, e.g.:\n");
        for req in &missing {
            out.push_str(&format!("  export {}=...\n", req.name));
        }
        Err(out)
    }

    /// Like [`Self::check_or_error`], but panics with the message.
    /// Meant for startup.
    ///
    /// # Panics
    /// When a required var is missing.
    pub fn check_or_panic(&self) {
        if let Err(msg) = self.check_or_error() {
            panic!("{msg}");
        }
    }

    /// Number of declared requirements.
    #[must_use]
    pub fn len(&self) -> usize {
        self.reqs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reqs.is_empty()
    }
}

// ------------------------------------------------------------------ Database URL assembly

/// Backends recognized by [`DatabaseUrlBuilder`] and
/// [`database_url_from_env`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DbDriver {
    Postgres,
    Mysql,
    Sqlite,
}

impl DbDriver {
    /// The scheme as it appears in the URL: `"postgres"`, `"mysql"` or
    /// `"sqlite"`. `postgresql` parses, but comes back as `postgres`.
    #[must_use]
    pub fn scheme(self) -> &'static str {
        match self {
            DbDriver::Postgres => "postgres",
            DbDriver::Mysql => "mysql",
            DbDriver::Sqlite => "sqlite",
        }
    }

    /// Default TCP port of the server; `None` for SQLite, which has none.
    #[must_use]
    pub fn default_port(self) -> Option<u16> {
        match self {
            DbDriver::Postgres => Some(5432),
            DbDriver::Mysql => Some(3306),
            DbDriver::Sqlite => None,
        }
    }

    /// The driver a name or a URL scheme stands for.
    pub(crate) fn parse(s: &str) -> Result<Self, EnvError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" | "pg" => Ok(DbDriver::Postgres),
            "mysql" | "mariadb" => Ok(DbDriver::Mysql),
            "sqlite" | "sqlite3" => Ok(DbDriver::Sqlite),
            other => Err(EnvError::UnsupportedDriver(
                // A URL pasted here carries its password; never echo one.
                if other.contains([':', '@', '/']) {
                    "(a URL, not a driver name)".to_owned()
                } else {
                    other.to_owned()
                },
            )),
        }
    }
}

/// Builds a database URL from separate fields.
///
/// [`database_url_from_env`] uses it when the details come from
/// `DB_HOST`, `DB_USER` and friends. The user and password are
/// percent-encoded, so `@`, `:`, `/`, `#`, `?`, `%` and other
/// URL-special characters in a password cannot break the URL apart.
/// For SQLite, [`Self::database`] is the file path.
///
/// ```
/// use rustango::env::{DatabaseUrlBuilder, DbDriver};
///
/// let url = DatabaseUrlBuilder::new(DbDriver::Postgres)
///     .host("db.internal")
///     .user("svc")
///     .password("p@ss/word")  // auto-encoded
///     .database("app")
///     .build();
/// assert_eq!(url, "postgres://svc:p%40ss%2Fword@db.internal:5432/app");
/// ```
#[derive(Clone)]
pub struct DatabaseUrlBuilder {
    driver: DbDriver,
    host: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    password: Option<String>,
    database: Option<String>,
    params: Option<String>,
}

// `params` can hold `password=`.
redacted_debug!(DatabaseUrlBuilder { driver, host, port, user, database; password, params });

impl DatabaseUrlBuilder {
    #[must_use]
    pub fn new(driver: DbDriver) -> Self {
        Self {
            driver,
            host: None,
            port: None,
            user: None,
            password: None,
            database: None,
            params: None,
        }
    }

    #[must_use]
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = Some(host.into());
        self
    }
    #[must_use]
    pub fn port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }
    #[must_use]
    pub fn user(mut self, user: impl Into<String>) -> Self {
        self.user = Some(user.into());
        self
    }
    #[must_use]
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }
    #[must_use]
    pub fn database(mut self, database: impl Into<String>) -> Self {
        self.database = Some(database.into());
        self
    }
    /// Raw query string put after `?`, such as
    /// `"sslmode=require&application_name=app"`. You must
    /// percent-encode it yourself; this builder does not.
    #[must_use]
    pub fn params(mut self, params: impl Into<String>) -> Self {
        self.params = Some(params.into());
        self
    }

    /// Build `scheme://[user[:pw]@]host:port[/db][?params]`. Host
    /// falls back to `localhost` and port to the driver's default; an
    /// IPv6 host such as `::1` is bracketed, and a host that starts with
    /// `/` is a Unix socket: its directory on PostgreSQL, the socket file
    /// on MySQL. SQLite gives `sqlite:path[?params]`.
    #[must_use]
    pub fn build(&self) -> String {
        let scheme = self.driver.scheme();
        let mut query = self.params.clone().unwrap_or_default();
        let Some(default_port) = self.driver.default_port() else {
            // sqlx decodes the path, and splits it from the options at `?`.
            let path = self.database.as_deref().unwrap_or(":memory:");
            let path = path
                .replace('%', "%25")
                .replace('?', "%3F")
                .replace('#', "%23");
            return with_query(format!("{scheme}:{path}"), &query);
        };
        let mut host = self.host.as_deref().unwrap_or("localhost").to_owned();
        if host.starts_with('/') {
            let socket = url_encode(&host);
            if self.driver == DbDriver::Mysql {
                // sqlx reads a MySQL socket only from the query.
                query = match query.as_str() {
                    "" => format!("socket={socket}"),
                    rest => format!("socket={socket}&{rest}"),
                };
                host = "localhost".to_owned();
            } else {
                host = socket;
            }
        } else if host.contains(':') && !host.starts_with('[') {
            // An IPv6 literal needs brackets; a zone id's `%` is `%25` in a URL.
            host = format!("[{}]", host.replace('%', "%25"));
        }
        let mut out = format!("{scheme}://");
        if let Some(user) = &self.user {
            out.push_str(&url_encode(user));
            if let Some(pw) = &self.password {
                out.push(':');
                out.push_str(&url_encode(pw));
            }
            out.push('@');
        }
        out.push_str(&format!("{host}:{}", self.port.unwrap_or(default_port)));
        if let Some(db) = &self.database {
            out.push('/');
            out.push_str(&url_encode(db));
        }
        with_query(out, &query)
    }
}

fn with_query(url: String, query: &str) -> String {
    if query.is_empty() {
        url
    } else {
        format!("{url}?{query}")
    }
}

/// Every plain variable that names a database, for the settings registry.
pub(crate) const DATABASE_ENV_VARS: &[&str] = &[
    "DATABASE_URL",
    "DB_DRIVER",
    "DB_HOST",
    "DB_PORT",
    "DB_USER",
    "DB_PASSWORD",
    "DB_PASSWORD_FILE",
    "DB_NAME",
    "DB_PARAMS",
];

/// One separate piece of a database address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Driver,
    Host,
    Port,
    User,
    Password,
    PasswordFile,
    Name,
    Params,
}

impl Part {
    /// In the order messages list them.
    const ALL: [Self; 8] = [
        Self::Driver,
        Self::Host,
        Self::Port,
        Self::User,
        Self::Password,
        Self::PasswordFile,
        Self::Name,
        Self::Params,
    ];

    /// The plain variable, e.g. `DB_HOST`.
    fn env_var(self) -> &'static str {
        DATABASE_ENV_VARS[1 + self as usize]
    }

    /// The `[database]` key, e.g. `host`.
    fn key(self) -> String {
        self.env_var()["DB_".len()..].to_ascii_lowercase()
    }
}

/// `true` for a `[database]` key that is one of the separate parts.
#[cfg(feature = "config")]
pub(crate) fn is_database_part_key(key: &str) -> bool {
    Part::ALL.iter().any(|p| p.key() == key)
}

/// Where an address is written. In each place the separate parts win over
/// the URL; a place earlier in this list wins over the later ones.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place<'a> {
    /// `DB_*` and `DATABASE_URL`, with a prefix for a tenant's own.
    Env(&'a str),
    /// `RUSTANGO__DATABASE__*`.
    Override,
    /// `[database]` in a settings file.
    File,
}

impl Place<'_> {
    fn part(self, part: Part) -> String {
        match self {
            Self::Env(prefix) => format!("{prefix}{}", part.env_var()),
            Self::Override => format!("{OVERRIDE_PREFIX}{}", part.key().to_ascii_uppercase()),
            Self::File => format!("[database] {}", part.key()),
        }
    }

    fn url(self) -> String {
        match self {
            Self::Env(prefix) => format!("{prefix}DATABASE_URL"),
            Self::Override => DATABASE_URL_OVERRIDE.to_owned(),
            Self::File => "[database] url".to_owned(),
        }
    }

    fn list(self, parts: impl IntoIterator<Item = Part>) -> String {
        let names: Vec<String> = parts.into_iter().map(|p| self.part(p)).collect();
        names.join(", ")
    }
}

/// The separate parts one place sets; a blank one counts as unset.
/// No `Debug`: it holds the password.
#[derive(Clone, Default)]
struct Parts([Option<String>; 8]);

impl Parts {
    fn read(get: impl Fn(Part) -> Option<String>) -> Self {
        Self(Part::ALL.map(|p| get(p).filter(|v| !v.trim().is_empty())))
    }

    fn get(&self, part: Part) -> Option<&str> {
        self.0[part as usize].as_deref()
    }

    fn has(&self, part: Part) -> bool {
        self.get(part).is_some()
    }

    fn set(&self) -> impl Iterator<Item = Part> + '_ {
        Part::ALL.into_iter().filter(|p| self.has(*p))
    }

    fn is_empty(&self) -> bool {
        self.set().next().is_none()
    }

    /// These parts, with `lower` filling the unset ones.
    fn over(&self, lower: &Self) -> Self {
        // One secret: a password here replaces a password file below.
        let own_secret = self.has(Part::Password) || self.has(Part::PasswordFile);
        Self(Part::ALL.map(|p| {
            let secret = matches!(p, Part::Password | Part::PasswordFile);
            let below = lower.get(p).filter(|_| !(secret && own_secret));
            self.get(p).or(below).map(str::to_owned)
        }))
    }

    fn driver(&self) -> Option<DbDriver> {
        self.get(Part::Driver).and_then(|d| DbDriver::parse(d).ok())
    }

    fn is_sqlite(&self) -> bool {
        self.driver() == Some(DbDriver::Sqlite)
    }

    /// Whether these parts alone say which database it is, with no guess.
    fn names_address(&self) -> bool {
        self.has(Part::Name) && (self.is_sqlite() || (self.has(Part::Host) && self.has(Part::User)))
    }

    /// Whether `lower` describes another kind of database, so its port,
    /// password or options must not be mixed into this address.
    fn is_other_kind(&self, lower: &Self) -> bool {
        self.is_sqlite() != lower.is_sqlite()
            || matches!((self.driver(), lower.driver()), (Some(a), Some(b)) if a != b)
    }

    /// What these parts lack to win over `url`, each with the reason when
    /// it is `url` that asks for it. The host may not be guessed here, nor
    /// the driver when `url` is for another one: a stray variable must never
    /// move an app to a different database. Nor may the parts lose the
    /// password or the TLS that `url` has.
    fn missing_beside(&self, url: &str) -> Vec<(Part, &'static str)> {
        let lacks = |parts: &[Part]| {
            let gone = parts.iter().copied().filter(|p| !self.has(*p));
            gone.map(|p| (p, "")).collect::<Vec<_>>()
        };
        if self.is_sqlite() {
            return lacks(&[Part::Name]);
        }
        let mut missing = if is_postgres(url) {
            lacks(&[Part::Host, Part::User, Part::Name])
        } else {
            lacks(&[Part::Driver, Part::Host, Part::User, Part::Name])
        };
        let secret = self.has(Part::Password) || self.has(Part::PasswordFile);
        if !secret && url_has_password(url) {
            missing.push((Part::Password, "the URL has a password"));
        }
        let own_tls = query_pairs(self.get(Part::Params).unwrap_or_default())
            .any(|(k, _)| TLS_MODE_KEYS.contains(&k.as_str()));
        if !own_tls && url_requires_tls(url) {
            missing.push((Part::Params, "the URL requires TLS"));
        }
        missing
    }

    /// The URL these parts make. `place` only names them in errors.
    fn assemble(&self, place: Place<'_>) -> Result<String, EnvError> {
        let need = |part: Part| {
            self.get(part).ok_or_else(|| EnvError::MissingRequired {
                name: place.part(part),
                hint: format!(
                    "the separate database settings are used ({}), and they need it; \
                     or set {} instead",
                    place.list(self.set()),
                    place.url(),
                ),
            })
        };
        let invalid = |part: Part, ty: &'static str, detail: String| EnvError::Parse {
            name: place.part(part),
            ty,
            detail,
        };
        let driver = match self.get(Part::Driver) {
            Some(s) => DbDriver::parse(s)?,
            None => DbDriver::Postgres,
        };
        let mut b = DatabaseUrlBuilder::new(driver);
        if driver != DbDriver::Sqlite {
            b = b.user(need(Part::User)?);
        }
        b = b.database(need(Part::Name)?);
        // A tenant's own address is never guessed: `localhost` may hold another.
        let guess = driver == DbDriver::Sqlite || matches!(place, Place::Env("") | Place::File);
        if !guess {
            need(Part::Host)?;
        }
        if let Some(host) = self.get(Part::Host) {
            check_host(host).map_err(|why| {
                invalid(Part::Host, "a host name, IP address or socket path", why)
            })?;
            b = b.host(host);
        }
        if let Some(port) = self.get(Part::Port) {
            b =
                b.port(port.trim().parse().map_err(|e: std::num::ParseIntError| {
                    invalid(Part::Port, "u16", e.to_string())
                })?);
        }
        let file_error = |why: String| invalid(Part::PasswordFile, "readable file path", why);
        match (self.get(Part::Password), self.get(Part::PasswordFile)) {
            (Some(_), Some(_)) => {
                return Err(file_error(format!(
                    "set {} or {}, not both",
                    place.part(Part::Password),
                    place.part(Part::PasswordFile),
                )))
            }
            (Some(pw), None) => b = b.password(pw),
            (None, Some(path)) => {
                // A BOM must not become part of the password. The path is not
                // shown: a password set here by mistake would be.
                let raw = text_file::read(std::path::Path::new(path)).map_err(|e| {
                    file_error(format!("the file it names cannot be read ({})", e.kind()))
                })?;
                let pw = raw.trim_end_matches(['\n', '\r']);
                if pw.is_empty() {
                    return Err(file_error("the file it names is empty".to_owned()));
                }
                b = b.password(pw);
            }
            (None, None) => {}
        }
        if let Some(params) = self.get(Part::Params) {
            b = b.params(params);
        }
        Ok(b.build())
    }
}

/// The query keys that hold the TLS mode; the other TLS keys name a file.
const TLS_MODE_KEYS: &[&str] = &["sslmode", "ssl-mode"];

/// The decoded value of a `key=value` chunk.
fn query_value(chunk: &str) -> String {
    crate::http::url_codec::url_decode(chunk.split_once('=').map_or("", |(_, v)| v))
}

/// `url` as its userinfo and its query, either one empty when absent.
fn userinfo_and_query(url: &str) -> (&str, &str) {
    let (userinfo, rest) = match connect_diagnosis::split_userinfo(url) {
        Some((_, userinfo, rest)) => (userinfo, rest),
        None => ("", url),
    };
    (userinfo, rest.split_once('?').map_or("", |(_, q)| q))
}

fn url_has_password(url: &str) -> bool {
    let (userinfo, query) = userinfo_and_query(url);
    userinfo
        .split_once(':')
        .is_some_and(|(_, pw)| !pw.is_empty())
        || query_pairs(query).any(|(k, kv)| k == "password" && !query_value(kv).is_empty())
}

/// Whether the driver would refuse a plain connection, or was given a
/// certificate: a mode that only prefers TLS does not count.
fn url_requires_tls(url: &str) -> bool {
    let (_, query) = userinfo_and_query(url);
    let mode = query_pairs(query)
        .filter(|(k, _)| TLS_MODE_KEYS.contains(&k.as_str()))
        .last();
    match mode {
        Some((_, mode)) => {
            let mode = query_value(mode).to_ascii_lowercase();
            mode.starts_with("require") || mode.starts_with("verify")
        }
        None => query_pairs(query).any(|(k, _)| TLS_QUERY_KEYS.contains(&k.as_str())),
    }
}

/// Refuse a host the URL would read as something else. The value is not
/// in the message: a whole URL pasted here carries its password.
fn check_host(host: &str) -> Result<(), String> {
    if host.starts_with('/') {
        return Ok(());
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if bare.contains("://") {
        return Err("it holds a whole URL".into());
    }
    if bare.contains(':') {
        let addr = bare.split('%').next().unwrap_or(bare);
        return addr
            .parse::<std::net::Ipv6Addr>()
            .map(|_| ())
            .map_err(|_| "it is not an IPv6 address; a port has its own setting".into());
    }
    let bad = |c: char| c.is_whitespace() || c.is_control() || "/\\@?#%[]".contains(c);
    if host.contains(bad) {
        return Err("it has a character a host cannot have".into());
    }
    Ok(())
}

/// What to tell an operator who set no connection style.
const DB_UNSET_HINT: &str = "set DB_USER + DB_NAME \
     (with DB_HOST, DB_PORT, DB_PASSWORD or DB_PASSWORD_FILE, DB_DRIVER), or DATABASE_URL; \
     for SQLite, DB_DRIVER=sqlite + DB_NAME=<file path>; \
     or RUSTANGO__DATABASE__URL, or [database] url or its separate keys in the settings file";

/// Why the prod tier ignores a `[database]` address.
const DB_PROD_FILE_HINT: &str = "on the prod tier the database address must come from \
     the environment (the DB_* vars, DATABASE_URL, RUSTANGO__DATABASE__URL or \
     RUSTANGO__DATABASE__HOST, __USER and __NAME); one in a settings file is refused there";

/// The variables that override `[database]` in the settings file.
const OVERRIDE_PREFIX: &str = "RUSTANGO__DATABASE__";
const DATABASE_URL_OVERRIDE: &str = "RUSTANGO__DATABASE__URL";

/// Where a setting's value came from, highest precedence first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SettingSource {
    /// A bare environment variable, such as `DATABASE_URL`.
    Env(&'static str),
    /// A `RUSTANGO__SECTION__KEY` variable.
    Override(String),
    /// A settings file.
    File(String),
    /// Set nowhere.
    #[cfg(feature = "config")]
    Default,
}

impl SettingSource {
    /// The variable or file, without what kind it is.
    fn name(&self) -> &str {
        match self {
            Self::Env(var) => var,
            Self::Override(name) | Self::File(name) => name,
            #[cfg(feature = "config")]
            Self::Default => "default",
        }
    }
}

impl fmt::Display for SettingSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env(var) => write!(f, "env {var}"),
            Self::Override(var) => write!(f, "env {var}"),
            Self::File(file) => f.write_str(file),
            #[cfg(feature = "config")]
            Self::Default => f.write_str("default"),
        }
    }
}

/// The address in `[database]`, below every env var. No `Debug`: it holds
/// the password.
#[derive(Clone, Default)]
pub(crate) struct FileDatabase {
    url: Option<String>,
    parts: Parts,
    /// `[database] backend`, the driver of parts that name none.
    backend: Option<String>,
}

#[cfg(feature = "config")]
impl From<&DatabaseSettings> for FileDatabase {
    fn from(s: &DatabaseSettings) -> Self {
        Self {
            url: s.url.clone().filter(|u| !u.trim().is_empty()),
            parts: Parts::read(|p| match p {
                Part::Driver => s.driver.clone(),
                Part::Host => s.host.clone(),
                Part::Port => s.port.map(|n| n.to_string()),
                Part::User => s.user.clone(),
                Part::Password => s.password.clone(),
                Part::PasswordFile => s.password_file.clone(),
                Part::Name => s.name.clone(),
                Part::Params => s.params.clone(),
            }),
            backend: s.backend.clone(),
        }
    }
}

/// `[database]` as `Cli::with_settings` loaded it; first call wins.
static SETTINGS_DATABASE: OnceLock<FileDatabase> = OnceLock::new();

/// The URL [`set_settings_database`] recorded.
#[cfg(all(test, feature = "manage", feature = "config"))]
pub(crate) fn settings_database_url() -> Option<&'static str> {
    SETTINGS_DATABASE.get().and_then(|f| f.url.as_deref())
}

/// Hand the settings' `[database]` address to the resolver, below every env var.
#[cfg(all(feature = "manage", feature = "config"))]
pub(crate) fn set_settings_database(s: &DatabaseSettings) {
    let file = FileDatabase::from(s);
    if file.url.is_some() || !file.parts.is_empty() {
        let _ = SETTINGS_DATABASE.set(file);
    }
}

/// Resolve the database URL, from separate variables or a whole URL.
///
/// It looks in three places and stops at the first that names a database:
///
/// 1. The plain variables: `DB_*`, or `DATABASE_URL`.
/// 2. `RUSTANGO__DATABASE__HOST` and the like, or `RUSTANGO__DATABASE__URL`.
/// 3. `[database]` in the settings file, once `Cli::with_settings` has
///    loaded it: `host`, `user`, `name` and the like, or `url`. The prod
///    tier refuses this place.
///
/// The separate variables:
/// - `DB_DRIVER` (default `postgres`): one of `postgres`, `postgresql`,
///   `mysql`, `mariadb`, `sqlite`.
/// - `DB_HOST` (default `localhost`): a name, an IP address, or a path that
///   starts with `/` for a Unix socket.
/// - `DB_PORT` (default `5432` for postgres, `3306` for mysql)
/// - `DB_USER` (**required**, except for SQLite)
/// - `DB_PASSWORD`, or `DB_PASSWORD_FILE` naming a file that holds it
///   (Docker / Kubernetes secrets); optional, auto percent-encoded
/// - `DB_NAME` (**required**; the file path for SQLite)
/// - `DB_PARAMS` (optional raw query string)
///
/// **In one place the separate variables win over the URL**, when they are
/// complete: `DB_HOST`, `DB_USER` and `DB_NAME`, plus `DB_DRIVER` when
/// `DATABASE_URL` is not a PostgreSQL one; for SQLite, `DB_DRIVER=sqlite`
/// and `DB_NAME`. When the URL has a password or requires TLS, they need
/// `DB_PASSWORD` or `DB_PASSWORD_FILE`, or an `sslmode` in `DB_PARAMS`. An
/// incomplete set beside a URL is ignored, so one stray variable cannot move
/// the app to another database. Both ways one warning per process names the
/// winner, without the password.
///
/// **The process environment wins over the `.env` file** when it names a
/// whole address, in either style: `DATABASE_URL=… myapp migrate` does what
/// it says. A single `DB_*` variable from the process replaces that one in
/// the file. This needs [`load_dotenv`], which knows what the file set.
///
/// A blank value counts as unset. `postgresql://` becomes `postgres://`.
///
/// # Errors
/// - [`EnvError::MissingRequired`] when no place names a database, or when
///   the separate variables lack one and there is no URL beside them.
/// - [`EnvError::UnsupportedDriver`] for an unknown `DB_DRIVER`.
/// - [`EnvError::Parse`] when `DB_PORT` is not a number, `DB_HOST` is not a
///   host, or `DB_PASSWORD_FILE` can't be read or is set with `DB_PASSWORD`.
pub fn database_url_from_env() -> Result<String, EnvError> {
    let resolved = resolve_database()?;
    note_database_url_source(&DATABASE_URL_NOTED, &resolved.source);
    if let Some(msg) = &resolved.warning {
        warn_once("", msg);
    }
    Ok(resolved.url)
}

/// The database URL the variables named `{prefix}DB_*` or
/// `{prefix}DATABASE_URL` make, by the rules of [`database_url_from_env`].
#[cfg(feature = "tenancy")]
pub(crate) fn database_url_from_prefixed_env(prefix: &str) -> Result<String, EnvError> {
    let vars = Vars {
        get: &lookup,
        from_dotenv: &is_from_dotenv,
    };
    let (url, warning) = resolve_prefixed(&vars, prefix)?;
    if let Some(msg) = &warning {
        warn_once(prefix, msg);
    }
    Ok(url)
}

/// [`database_url_from_prefixed_env`] on the given lookup, with its warning.
#[cfg(feature = "tenancy")]
fn resolve_prefixed(vars: &Vars<'_>, prefix: &str) -> Result<(String, Option<String>), EnvError> {
    if prefix.is_empty() {
        return Err(EnvError::Parse {
            name: "DB_*".into(),
            ty: "tenant variable group",
            detail: "the plain variables name the registry; put a name before them, \
                     such as ACME_DB_*"
                .into(),
        });
    }
    let place = Place::Env(prefix);
    match vars.given(place).choose(place)? {
        Some(c) => Ok((c.url, c.warning)),
        None => Err(EnvError::MissingRequired {
            name: place.part(Part::Name),
            hint: format!(
                "set {} (and {} on a server), or {}",
                place.part(Part::Name),
                place.list([Part::Host, Part::User, Part::Password]),
                place.url(),
            ),
        }),
    }
}

/// A resolved address. No `Debug`: the URL holds the password.
pub(crate) struct ResolvedDatabase {
    pub(crate) url: String,
    pub(crate) source: SettingSource,
    /// Both styles are set in one place; says which one is used.
    pub(crate) warning: Option<String>,
}

/// [`database_url_from_env`] plus where the URL came from; logs nothing.
pub(crate) fn resolve_database() -> Result<ResolvedDatabase, EnvError> {
    let none = FileDatabase::default();
    resolve_database_from(&lookup, SETTINGS_DATABASE.get().unwrap_or(&none))
}

/// [`database_url_from_env`] with the CLI's advice on where to set it.
#[cfg(feature = "manage")]
pub(crate) fn database_url_or_advice() -> Result<String, String> {
    database_url_from_env()
        .map_err(|e| format!("{e}. Set it in your shell, or copy `.env.example` to `.env`."))
}

static DATABASE_URL_NOTED: AtomicBool = AtomicBool::new(false);

/// Log once per `noted` flag where the database URL came from, never the
/// URL itself. `true` when this call logged; tests pass their own flag.
fn note_database_url_source(noted: &AtomicBool, source: &SettingSource) -> bool {
    if noted.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    tracing::info!(target: "rustango::server", "database URL from {source}");
    true
}

/// One warning per process and variable prefix: every pool open resolves
/// the URL again.
fn warn_once(prefix: &str, msg: &str) {
    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let first = WARNED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(prefix.to_owned());
    if !first {
        return;
    }
    // CLI verbs often run with no subscriber; stderr then.
    if tracing::dispatcher::has_been_set() {
        tracing::warn!(target: "rustango::sql", "{msg}");
    } else {
        eprintln!("warning: {msg}");
    }
}

/// The environment the resolver reads: a value, and whether it is there
/// only because [`load_dotenv`] put it there.
struct Vars<'a> {
    get: &'a dyn Fn(&str) -> Option<String>,
    from_dotenv: &'a dyn Fn(&str) -> bool,
}

impl Vars<'_> {
    /// A blank value reads as unset: `.env` templates ship `DATABASE_URL=`
    /// and `DB_HOST=`, which mean "not set", not "empty".
    fn read(&self, name: &str) -> Option<String> {
        (self.get)(name).filter(|v| !v.trim().is_empty())
    }

    /// What `place` sets, the process environment over the `.env` file.
    fn given(&self, place: Place<'_>) -> Given {
        let level = |dotenv: bool| {
            Parts::read(|p| {
                let name = place.part(p);
                self.read(&name)
                    .filter(|_| (self.from_dotenv)(&name) == dotenv)
            })
        };
        let (process, dotenv) = (level(false), level(true));
        let url = self.read(&place.url());
        if url.is_some() && !(self.from_dotenv)(&place.url()) {
            // This URL is an address of its own: the file's parts are no
            // part of it, and cannot win over it.
            let unused = dotenv.names_address().then(|| place.list(dotenv.set()));
            return Given {
                parts: process,
                url,
                by_process: true,
                needs_dotenv: false,
                unused,
            };
        }
        let by_process = process.names_address();
        // Beside a URL the parts must be complete; alone they may leave the
        // host out, as `choose` and `assemble` have it.
        let own_address = match &url {
            Some(url) => process.missing_beside(url).is_empty(),
            None => process.has(Part::Name) && (process.is_sqlite() || process.has(Part::User)),
        };
        let needs_dotenv = !own_address && (url.is_some() || !dotenv.is_empty());
        let parts = if by_process && process.is_other_kind(&dotenv) {
            process
        } else {
            process.over(&dotenv)
        };
        Given {
            parts,
            url,
            by_process,
            needs_dotenv,
            unused: None,
        }
    }
}

/// What one place sets, its two levels already put together.
struct Given {
    parts: Parts,
    url: Option<String>,
    /// The process environment names a whole address by itself.
    by_process: bool,
    /// The address is not whole without the `.env` file.
    needs_dotenv: bool,
    /// The parts of a whole address in `.env` that a URL from the process
    /// environment left out.
    unused: Option<String>,
}

impl Given {
    fn choose(self, place: Place<'_>) -> Result<Option<Chosen>, EnvError> {
        let mut chosen = choose(place, &self.parts, self.url)?;
        if let (Some(c), Some(unused)) = (&mut chosen, self.unused) {
            c.warning.get_or_insert_with(|| {
                format!(
                    "using {} ({}) from the process environment, not {unused} from the .env file",
                    place.url(),
                    shown(&c.url),
                )
            });
        }
        Ok(chosen)
    }
}

/// A URL for a log line. Text that is no database URL may be a bare
/// secret, which `redact` cannot mask.
fn shown(url: &str) -> String {
    let scheme = url.split(':').next().unwrap_or_default();
    match DbDriver::parse(scheme) {
        Ok(d) if url.contains(if d == DbDriver::Sqlite { ":" } else { "://" }) => {
            connect_diagnosis::redact(url)
        }
        _ => "not a database URL".to_owned(),
    }
}

fn is_postgres(url: &str) -> bool {
    crate::sql::scheme_kind(url) == Some(crate::sql::DialectKind::Postgres)
}

/// What [`choose`] took from one place.
struct Chosen {
    url: String,
    /// The separate parts won, not the URL.
    from_parts: bool,
    warning: Option<String>,
}

/// The one rule between the two styles of `place`: complete parts win over
/// the URL, incomplete ones are ignored beside it. `None` when the place
/// names no database.
fn choose(
    place: Place<'_>,
    parts: &Parts,
    url: Option<String>,
) -> Result<Option<Chosen>, EnvError> {
    let chosen = |url, from_parts, warning| {
        Ok(Some(Chosen {
            url,
            from_parts,
            warning,
        }))
    };
    let Some(url) = url else {
        if parts.is_empty() {
            return Ok(None);
        }
        return chosen(parts.assemble(place)?, true, None);
    };
    // One scheme downstream, so callers match on `postgres://`.
    let url = match url.split_once("://") {
        Some((_, rest)) if is_postgres(&url) => format!("postgres://{rest}"),
        _ => url,
    };
    if parts.is_empty() {
        return chosen(url, false, None);
    }
    let (name, set) = (place.url(), place.list(parts.set()));
    let missing = parts.missing_beside(&url);
    if missing.is_empty() {
        let built = parts.assemble(place)?;
        let warning = format!(
            "both {name} and {set} are set; using the separate settings ({}), not {name} ({}). \
             Unset one of the two styles",
            shown(&built),
            shown(&url),
        );
        return chosen(built, true, Some(warning));
    }
    let warning = format!(
        "both {name} and {set} are set; using {name} ({}): the separate settings are \
         incomplete without {}. Unset one of the two styles",
        shown(&url),
        missing
            .into_iter()
            .map(|(part, why)| match why {
                "" => place.part(part),
                why => format!("{} ({why})", place.part(part)),
            })
            .collect::<Vec<_>>()
            .join(", "),
    );
    chosen(url, false, Some(warning))
}

/// The one database URL resolver; [`database_url_from_env`] has the rules.
pub(crate) fn resolve_database_from(
    get: &dyn Fn(&str) -> Option<String>,
    file: &FileDatabase,
) -> Result<ResolvedDatabase, EnvError> {
    let vars = Vars {
        get,
        from_dotenv: &is_from_dotenv,
    };
    resolve_with(&vars, file)
}

fn resolve_with(vars: &Vars<'_>, file: &FileDatabase) -> Result<ResolvedDatabase, EnvError> {
    let resolved = |c: Chosen, source| ResolvedDatabase {
        url: c.url,
        source,
        warning: c.warning,
    };
    let prod = is_prod_tier(&vars.read("RUSTANGO_ENV").unwrap_or_default());
    let plain = vars.given(Place::Env(""));
    let mut over = vars.given(Place::Override);
    let own = over.parts.clone();

    // Each override replaces one `[database]` key, so the other keys still
    // count; but only a full address from the environment ranks above the
    // file. On prod a committed file gives no more than the driver.
    let mut lower = file.parts.clone();
    if prod {
        lower = Parts::default();
        lower.0[Part::Driver as usize] = file.parts.get(Part::Driver).map(str::to_owned);
    }
    let mut merged = own.over(&lower);
    if !merged.is_empty() && !merged.has(Part::Driver) {
        merged.0[Part::Driver as usize].clone_from(&file.backend);
    }
    let whole = own.names_address() || (own.has(Part::Name) && merged.is_sqlite());
    let over_names = whole || over.url.is_some();
    if whole {
        over.parts = merged.clone();
    }
    // The process environment ranks above `.env` here too. An address the
    // plain variables of the process make alone still comes first.
    let over_first = over_names && over.by_process && plain.needs_dotenv;
    let plain_names = plain.parts.names_address() || plain.url.is_some();
    let plain_set = Place::Env("").list(plain.parts.set());
    let plain_url = plain.url.is_some();

    let from_over = |over: Given| -> Result<Option<ResolvedDatabase>, EnvError> {
        let Some(c) = over.choose(Place::Override)? else {
            return Ok(None);
        };
        let var = match own.set().next().filter(|_| c.from_parts) {
            Some(part) => Place::Override.part(part),
            None => Place::Override.url(),
        };
        Ok(Some(resolved(c, SettingSource::Override(var))))
    };
    if over_first {
        if let Some(mut r) = from_over(over)? {
            if plain_names && r.warning.is_none() {
                let unused = if plain_url {
                    "DATABASE_URL"
                } else {
                    &plain_set
                };
                r.warning = Some(format!(
                    "using {} ({}) from the process environment, not {unused} from the .env file",
                    r.source.name(),
                    shown(&r.url),
                ));
            }
            return Ok(r);
        }
        unreachable!("an override that names an address was chosen");
    }

    let first = plain.parts.set().next();
    if let Some(mut c) = plain.choose(Place::Env(""))? {
        let var = match first.filter(|_| c.from_parts) {
            Some(part) => part.env_var(),
            None => "DATABASE_URL",
        };
        if whole && c.warning.is_none() {
            c.warning = Some(format!(
                "both {var} and {} are set; using {var} ({}). Unset one of the two",
                Place::Override.list(own.set()),
                shown(&c.url),
            ));
        }
        return Ok(resolved(c, SettingSource::Env(var)));
    }
    if over_names {
        if let Some(r) = from_over(over)? {
            return Ok(r);
        }
    }

    // A committed dev address must never reach prod when its secret fails to mount.
    if (file.url.is_some() || !file.parts.is_empty()) && prod {
        return Err(EnvError::MissingRequired {
            name: "DATABASE_URL".into(),
            hint: DB_PROD_FILE_HINT.into(),
        });
    }
    if let Some(c) = choose(Place::File, &merged, file.url.clone())? {
        let what = if c.from_parts {
            "settings file [database] keys"
        } else {
            "settings file [database] url"
        };
        return Ok(resolved(c, SettingSource::File(what.into())));
    }
    Err(EnvError::MissingRequired {
        name: "DATABASE_URL".into(),
        hint: DB_UNSET_HINT.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::test_env;
    use std::fs;

    /// Every on/off variable takes the same words, in any case.
    #[cfg(feature = "tenancy")]
    #[test]
    fn a_flag_reads_every_yes_word() {
        const NAME: &str = "RUSTANGO_TEST_FLAG_WORDS";
        assert!(!flag(NAME), "unset is off");
        for (raw, on) in [
            ("1", true),
            ("true", true),
            (" YES ", true),
            ("on", true),
            ("0", false),
            ("off", false),
            ("", false),
            ("maybe", false),
        ] {
            env::set_var(NAME, raw);
            assert_eq!(flag(NAME), on, "{raw:?}");
        }
        env::remove_var(NAME);
    }

    /// An unset compose variable arrives as an empty one: not an address.
    #[test]
    fn a_blank_bind_is_no_bind() {
        with_env("RUSTANGO_BIND", " ", || assert_eq!(bind_from_env(), None));
        with_env("RUSTANGO_BIND", "0.0.0.0:80", || {
            assert_eq!(bind_from_env().as_deref(), Some("0.0.0.0:80"));
        });
    }

    fn with_env<F: FnOnce()>(name: &str, value: &str, f: F) {
        let mut g = test_env::lock();
        g.set(name, value);
        f();
    }

    fn without_env<F: FnOnce()>(name: &str, f: F) {
        let mut g = test_env::lock();
        g.remove(name);
        f();
    }

    /// Lock, then clear the DB vars: the developer's shell may export
    /// `DATABASE_URL`. Restored on drop.
    fn db_env() -> crate::error::test_env::EnvGuard {
        let mut g = test_env::lock();
        for n in DATABASE_ENV_VARS {
            g.remove(n);
        }
        g.remove("RUSTANGO__DATABASE__URL");
        g
    }

    /// With no bind configured, only the deployed tiers listen on every interface.
    #[test]
    fn fallback_bind_is_loopback_off_the_deployed_tiers() {
        for tier in ["", "dev", "test", "qa"] {
            assert_eq!(default_bind(tier), "127.0.0.1:8080", "tier {tier:?}");
        }
        for tier in ["prod", "PRODUCTION", "staging"] {
            assert_eq!(default_bind(tier), "0.0.0.0:8080", "tier {tier:?}");
        }
    }

    #[test]
    fn required_returns_parsed_value() {
        with_env("RUSTANGO_TEST_PORT", "8080", || {
            let v: u16 = required("RUSTANGO_TEST_PORT").unwrap();
            assert_eq!(v, 8080);
        });
    }

    #[test]
    fn required_errors_when_missing() {
        without_env("RUSTANGO_TEST_MISSING_PORT", || {
            let r = required::<u16>("RUSTANGO_TEST_MISSING_PORT");
            assert!(matches!(r, Err(EnvError::Missing(_))));
        });
    }

    #[test]
    fn required_errors_on_parse_failure() {
        with_env("RUSTANGO_TEST_BAD_PORT", "not-a-number", || {
            let r = required::<u16>("RUSTANGO_TEST_BAD_PORT");
            assert!(matches!(r, Err(EnvError::Parse { .. })));
        });
    }

    #[test]
    fn with_default_returns_default_when_missing() {
        without_env("RUSTANGO_TEST_DEFAULT_PORT", || {
            let v = with_default("RUSTANGO_TEST_DEFAULT_PORT", 9090u16).unwrap();
            assert_eq!(v, 9090);
        });
    }

    #[test]
    fn with_default_returns_set_value() {
        with_env("RUSTANGO_TEST_SET_PORT", "1234", || {
            let v = with_default("RUSTANGO_TEST_SET_PORT", 9090u16).unwrap();
            assert_eq!(v, 1234);
        });
    }

    #[test]
    fn with_default_errors_on_bad_value() {
        with_env("RUSTANGO_TEST_BAD_DEFAULT", "garbage", || {
            let r = with_default("RUSTANGO_TEST_BAD_DEFAULT", 1u16);
            assert!(matches!(r, Err(EnvError::Parse { .. })));
        });
    }

    #[test]
    fn optional_returns_none_when_missing() {
        without_env("RUSTANGO_TEST_OPT_MISSING", || {
            let v: Option<i32> = optional("RUSTANGO_TEST_OPT_MISSING").unwrap();
            assert_eq!(v, None);
        });
    }

    #[test]
    fn optional_returns_some_when_set() {
        with_env("RUSTANGO_TEST_OPT_SET", "42", || {
            let v: Option<i32> = optional("RUSTANGO_TEST_OPT_SET").unwrap();
            assert_eq!(v, Some(42));
        });
    }

    #[test]
    fn list_parses_comma_separated() {
        with_env(
            "RUSTANGO_TEST_HOSTS",
            "a.example.com, b.example.com,c.example.com",
            || {
                let v: Vec<String> = list("RUSTANGO_TEST_HOSTS").unwrap().unwrap();
                assert_eq!(v, vec!["a.example.com", "b.example.com", "c.example.com"]);
            },
        );
    }

    #[test]
    fn list_drops_empty_entries() {
        with_env("RUSTANGO_TEST_LIST_TRAILING", "a,b,,", || {
            let v: Vec<String> = list("RUSTANGO_TEST_LIST_TRAILING").unwrap().unwrap();
            assert_eq!(v, vec!["a", "b"]);
        });
    }

    #[test]
    fn list_returns_none_when_missing() {
        without_env("RUSTANGO_TEST_LIST_MISSING", || {
            let v: Option<Vec<String>> = list("RUSTANGO_TEST_LIST_MISSING").unwrap();
            assert_eq!(v, None);
        });
    }

    #[test]
    fn list_parses_typed_values() {
        with_env("RUSTANGO_TEST_PORTS", "8080, 8081, 8082", || {
            let v: Vec<u16> = list("RUSTANGO_TEST_PORTS").unwrap().unwrap();
            assert_eq!(v, vec![8080, 8081, 8082]);
        });
    }

    #[test]
    fn duration_secs_parses() {
        with_env("RUSTANGO_TEST_TTL", "60", || {
            let d = duration_secs("RUSTANGO_TEST_TTL").unwrap();
            assert_eq!(d, Duration::from_secs(60));
        });
    }

    // -------------------------------------------------------------- Validator tests

    #[test]
    fn validator_check_passes_when_all_required_set() {
        // Set both vars inline: nesting `with_env` would deadlock.
        let mut g = test_env::lock();
        g.set("RUSTANGO_TEST_VALID_DB", "x");
        g.set("RUSTANGO_TEST_VALID_KEY", "y");
        let v = Validator::new()
            .require("RUSTANGO_TEST_VALID_DB", "db url")
            .require("RUSTANGO_TEST_VALID_KEY", "key");
        assert!(v.check().is_empty());
        assert!(v.check_or_error().is_ok());
    }

    #[test]
    fn validator_check_lists_missing_required() {
        without_env("RUSTANGO_TEST_MISSING_REQ", || {
            let v = Validator::new().require("RUSTANGO_TEST_MISSING_REQ", "needed for X");
            let missing = v.check();
            assert_eq!(missing.len(), 1);
            assert_eq!(missing[0].name, "RUSTANGO_TEST_MISSING_REQ");
        });
    }

    #[test]
    fn validator_optional_not_in_missing_list() {
        without_env("RUSTANGO_TEST_OPT", || {
            let v = Validator::new().optional("RUSTANGO_TEST_OPT", "fallback OK");
            assert!(v.check().is_empty());
        });
    }

    #[test]
    fn validator_check_or_error_returns_formatted_message() {
        without_env("RUSTANGO_TEST_FORMAT_REQ", || {
            let v = Validator::new().require("RUSTANGO_TEST_FORMAT_REQ", "Postgres URL");
            let err = v.check_or_error().unwrap_err();
            assert!(err.contains("RUSTANGO_TEST_FORMAT_REQ"));
            assert!(err.contains("Postgres URL"));
            assert!(err.contains("export RUSTANGO_TEST_FORMAT_REQ=..."));
        });
    }

    #[test]
    fn validator_len_and_is_empty() {
        let v = Validator::new();
        assert!(v.is_empty());
        assert_eq!(v.len(), 0);
        let v = v.require("X", "x").optional("Y", "y");
        assert_eq!(v.len(), 2);
        assert!(!v.is_empty());
    }

    // -------------------------------------------------------------- DatabaseUrlBuilder tests

    #[test]
    fn builder_assembles_minimal_postgres_url() {
        let url = DatabaseUrlBuilder::new(DbDriver::Postgres)
            .user("app")
            .database("appdb")
            .build();
        assert_eq!(url, "postgres://app@localhost:5432/appdb");
    }

    #[test]
    fn builder_assembles_full_postgres_url() {
        let password = crate::testkit::secrets::password("user");
        let url = DatabaseUrlBuilder::new(DbDriver::Postgres)
            .host("db.internal")
            .port(6543)
            .user("svc")
            .password(&password)
            .database("app")
            .params("sslmode=require")
            .build();
        assert_eq!(
            url,
            format!("postgres://svc:{password}@db.internal:6543/app?sslmode=require")
        );
    }

    #[test]
    fn builder_percent_encodes_password_specials() {
        // `@`, `:`, `/`, `#`, `?`, `%` must all be encoded inside the password.
        let url = DatabaseUrlBuilder::new(DbDriver::Postgres)
            .user("u")
            .password("p@ss:/word#?%")
            .database("db")
            .build();
        assert_eq!(
            url,
            "postgres://u:p%40ss%3A%2Fword%23%3F%25@localhost:5432/db"
        );
    }

    #[test]
    fn builder_uses_mysql_default_port() {
        let url = DatabaseUrlBuilder::new(DbDriver::Mysql)
            .user("u")
            .database("d")
            .build();
        assert_eq!(url, "mysql://u@localhost:3306/d");
    }

    #[test]
    fn db_driver_parses_aliases() {
        assert_eq!(DbDriver::parse("postgres").unwrap(), DbDriver::Postgres);
        assert_eq!(DbDriver::parse("PostgreSQL").unwrap(), DbDriver::Postgres);
        assert_eq!(DbDriver::parse("pg").unwrap(), DbDriver::Postgres);
        assert_eq!(DbDriver::parse("mysql").unwrap(), DbDriver::Mysql);
        assert_eq!(DbDriver::parse("MariaDB").unwrap(), DbDriver::Mysql);
        assert!(matches!(
            DbDriver::parse("oracle"),
            Err(EnvError::UnsupportedDriver(_))
        ));
    }

    /// The resolver on `get`, with no settings file.
    fn resolve_database_url(get: &dyn Fn(&str) -> Option<String>) -> Result<String, EnvError> {
        resolve_from(get, &FileDatabase::default()).map(|(url, _)| url)
    }

    fn resolve_from(
        get: &dyn Fn(&str) -> Option<String>,
        file: &FileDatabase,
    ) -> Result<(String, SettingSource), EnvError> {
        resolve_database_from(get, file).map(|r| (r.url, r.source))
    }

    /// The warning about two styles in one place, if any.
    fn conflict(get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        resolve_database_from(get, &FileDatabase::default())
            .ok()
            .and_then(|r| r.warning)
    }

    fn file_url(url: &str) -> FileDatabase {
        FileDatabase {
            url: Some(url.to_owned()).filter(|u| !u.is_empty()),
            ..FileDatabase::default()
        }
    }

    #[test]
    fn database_url_from_env_reads_database_url() {
        let mut g = db_env();
        g.set("DATABASE_URL", "postgres://x@y:1/z");
        let url = database_url_from_env().unwrap();
        assert_eq!(url, "postgres://x@y:1/z");
    }

    #[test]
    fn database_url_normalizes_postgresql_scheme() {
        let mut g = db_env();
        for url in ["postgresql://x@y:1/z", "POSTGRES://x@y:1/z"] {
            g.set("DATABASE_URL", url);
            assert_eq!(database_url_from_env().unwrap(), "postgres://x@y:1/z");
        }
    }

    #[test]
    fn database_url_assembles_from_split_vars() {
        let mut g = db_env();
        g.set("DB_HOST", "db.example.com");
        g.set("DB_PORT", "6543");
        g.set("DB_USER", "app");
        g.set("DB_PASSWORD", "p@ss");
        g.set("DB_NAME", "appdb");
        let url = database_url_from_env().unwrap();
        assert_eq!(url, "postgres://app:p%40ss@db.example.com:6543/appdb");
    }

    #[test]
    fn database_url_assembles_mysql_when_driver_set() {
        let mut g = db_env();
        g.set("DB_DRIVER", "mysql");
        g.set("DB_USER", "u");
        g.set("DB_NAME", "d");
        let url = database_url_from_env().unwrap();
        assert_eq!(url, "mysql://u@localhost:3306/d");
    }

    #[test]
    fn database_url_errors_when_required_missing() {
        let mut g = db_env();
        g.set("DB_NAME", "x");
        // DB_USER missing
        let err = database_url_from_env().unwrap_err();
        match err {
            EnvError::MissingRequired { name, .. } => assert_eq!(name, "DB_USER"),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// A lookup over fixed pairs, so these need no process env.
    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn database_url_assembles_sqlite_from_db_name() {
        let get = vars(&[("DB_DRIVER", "SQLite"), ("DB_NAME", "./var/app.db")]);
        assert_eq!(resolve_database_url(&get).unwrap(), "sqlite:./var/app.db");
        let get = vars(&[("DB_DRIVER", "sqlite"), ("DB_NAME", ":memory:")]);
        assert_eq!(resolve_database_url(&get).unwrap(), "sqlite::memory:");
        let get = vars(&[
            ("DB_DRIVER", "sqlite"),
            ("DB_NAME", "/abs/x.db"),
            ("DB_PARAMS", "mode=rwc"),
        ]);
        assert_eq!(
            resolve_database_url(&get).unwrap(),
            "sqlite:/abs/x.db?mode=rwc"
        );
        let get = vars(&[("DB_DRIVER", "sqlite")]);
        match resolve_database_url(&get).unwrap_err() {
            EnvError::MissingRequired { name, .. } => assert_eq!(name, "DB_NAME"),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn a_bom_in_the_password_file_is_not_part_of_the_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pw");
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("secret\r\n".encode_utf16().flat_map(u16::to_le_bytes));
        for bytes in [b"\xEF\xBB\xBFsecret\n".to_vec(), utf16] {
            fs::write(&path, bytes).unwrap();
            let path = path.to_string_lossy().into_owned();
            let get = vars(&[
                ("DB_USER", "u"),
                ("DB_NAME", "d"),
                ("DB_PASSWORD_FILE", path.as_str()),
            ]);
            assert_eq!(
                resolve_database_url(&get).unwrap(),
                "postgres://u:secret@localhost:5432/d"
            );
        }
    }

    #[test]
    fn database_url_reads_the_password_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pw");
        fs::write(&path, "p@ss word\n").unwrap();
        let path = path.to_string_lossy().into_owned();
        let get = vars(&[
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
            ("DB_PASSWORD_FILE", path.as_str()),
        ]);
        assert_eq!(
            resolve_database_url(&get).unwrap(),
            "postgres://u:p%40ss%20word@localhost:5432/d"
        );
        let both = vars(&[
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
            ("DB_PASSWORD", "x"),
            ("DB_PASSWORD_FILE", path.as_str()),
        ]);
        assert!(matches!(
            resolve_database_url(&both),
            Err(EnvError::Parse { ref name, .. }) if name == "DB_PASSWORD_FILE"
        ));
        let missing = vars(&[
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
            ("DB_PASSWORD_FILE", "/nonexistent/rustango-pw"),
        ]);
        assert!(resolve_database_url(&missing).is_err());
        for empty in ["", "\r\n\n"] {
            let file = tempfile::NamedTempFile::new().unwrap();
            fs::write(file.path(), empty).unwrap();
            let path = file.path().to_str().unwrap();
            let get = vars(&[
                ("DB_USER", "u"),
                ("DB_NAME", "d"),
                ("DB_PASSWORD_FILE", path),
            ]);
            let err = resolve_database_url(&get).unwrap_err().to_string();
            assert!(err.contains("the file it names is empty"), "{err}");
        }
    }

    /// A blank var (a `.env` template's `DATABASE_URL=`) counts as unset.
    #[test]
    fn database_url_treats_blank_vars_as_unset() {
        let get = vars(&[
            ("DATABASE_URL", " "),
            ("DB_DRIVER", ""),
            ("DB_HOST", ""),
            ("DB_PORT", ""),
            ("DB_PASSWORD", ""),
            ("DB_PARAMS", ""),
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
        ]);
        assert_eq!(
            resolve_database_url(&get).unwrap(),
            "postgres://u@localhost:5432/d"
        );
        assert!(conflict(&get).is_none());
        match resolve_database_url(&vars(&[("DB_USER", ""), ("DB_NAME", "d")])).unwrap_err() {
            EnvError::MissingRequired { name, .. } => assert_eq!(name, "DB_USER"),
            other => panic!("wrong variant: {other:?}"),
        }
        assert!(matches!(
            resolve_database_url(&vars(&[("DATABASE_URL", ""), ("DB_HOST", "")])),
            Err(EnvError::MissingRequired { ref name, .. }) if name == "DATABASE_URL"
        ));
    }

    #[test]
    fn database_url_brackets_an_ipv6_host() {
        let get = vars(&[("DB_HOST", "::1"), ("DB_USER", "u"), ("DB_NAME", "d")]);
        assert_eq!(
            resolve_database_url(&get).unwrap(),
            "postgres://u@[::1]:5432/d"
        );
        let b = DatabaseUrlBuilder::new(DbDriver::Mysql).host("[fe80::1]");
        assert_eq!(b.build(), "mysql://[fe80::1]:3306");
        let b = DatabaseUrlBuilder::new(DbDriver::Mysql).host("fe80::1%eth0");
        assert_eq!(b.build(), "mysql://[fe80::1%25eth0]:3306");
    }

    #[test]
    fn database_url_unset_error_names_both_styles() {
        let err = resolve_database_url(&vars(&[])).unwrap_err().to_string();
        for needle in [
            "DATABASE_URL",
            "DB_USER",
            "DB_NAME",
            "DB_PASSWORD_FILE",
            "RUSTANGO__DATABASE__URL",
            "[database] url",
        ] {
            assert!(err.contains(needle), "{needle} missing from: {err}");
        }
    }

    const PG_URL: (&str, &str) = ("DATABASE_URL", "postgres://app:s3cret@old/app");

    /// A complete set wins; the warning names the winner, never a password.
    #[test]
    fn separate_vars_win_over_database_url() {
        let get = vars(&[
            PG_URL,
            ("DB_HOST", "new"),
            ("DB_USER", "other"),
            ("DB_PASSWORD", "hunter2"),
            ("DB_NAME", "otherdb"),
        ]);
        assert_eq!(
            resolve_from(&get, &FileDatabase::default()).unwrap(),
            (
                "postgres://other:hunter2@new:5432/otherdb".to_owned(),
                SettingSource::Env("DB_HOST")
            )
        );
        let msg = conflict(&get).expect("a warning");
        assert!(!msg.contains("s3cret") && !msg.contains("hunter2"), "{msg}");
        assert!(
            msg.contains("using the separate settings (postgres://other:***@new:5432/otherdb)")
                && msg.contains("not DATABASE_URL (postgres://app:***@old/app)"),
            "{msg}"
        );
        // Neither the password nor the TLS of the URL is asked of SQLite, which
        // needs only its driver and file.
        let get = vars(&[PG_URL, ("DB_DRIVER", "sqlite"), ("DB_NAME", "app.db")]);
        assert_eq!(resolve_database_url(&get).unwrap(), "sqlite:app.db");
    }

    /// One stray variable of another tool never moves the app elsewhere.
    #[test]
    fn an_incomplete_set_leaves_database_url_in_use() {
        let full = [
            ("DB_DRIVER", "postgres"),
            ("DB_HOST", "h"),
            ("DB_PORT", "1"),
            ("DB_USER", "u"),
            ("DB_PASSWORD", "hunter2"),
            ("DB_PASSWORD_FILE", "/nonexistent"),
            ("DB_NAME", "n"),
            ("DB_PARAMS", "x=y"),
        ];
        let without = |gone: &str| -> Vec<(&str, &str)> {
            let kept = full
                .iter()
                .filter(|(k, _)| *k != gone && *k != "DB_PASSWORD_FILE");
            std::iter::once(PG_URL).chain(kept.copied()).collect()
        };
        let mut cases: Vec<(Vec<(&str, &str)>, &str)> =
            full.iter().map(|one| (vec![PG_URL, *one], "DB_")).collect();
        for gone in ["DB_HOST", "DB_USER", "DB_NAME", "DB_PASSWORD"] {
            cases.push((without(gone), gone));
        }
        cases.push((vec![PG_URL, ("DB_DRIVER", "sqlite")], "DB_NAME"));
        for (pairs, lacks) in cases {
            let get = vars(&pairs);
            assert_eq!(resolve_database_url(&get).unwrap(), PG_URL.1, "{pairs:?}");
            let msg = conflict(&get).expect("a warning");
            assert!(
                msg.contains("using DATABASE_URL") && msg.contains("incomplete without"),
                "{msg}"
            );
            let missing = msg.split("incomplete without").nth(1).unwrap();
            assert!(missing.contains(lacks), "{lacks}: {msg}");
            assert!(!msg.contains("s3cret") && !msg.contains("hunter2"), "{msg}");
        }
        assert!(conflict(&vars(&[("DATABASE_URL", "sqlite::memory:")])).is_none());
        assert!(conflict(&vars(&[("DB_USER", "u"), ("DB_NAME", "d")])).is_none());
    }

    /// Without `DB_DRIVER` the parts mean PostgreSQL. A MySQL app keeps its
    /// URL until they say which database they are for.
    #[test]
    fn the_driver_is_needed_beside_a_url_of_another_database() {
        let parts = [("DB_HOST", "h"), ("DB_USER", "u"), ("DB_NAME", "d")];
        for url in ["mysql://u@h/d", "mariadb://u@h/d", "sqlite:app.db"] {
            let mut pairs = parts.to_vec();
            pairs.push(("DATABASE_URL", url));
            let get = vars(&pairs);
            assert_eq!(resolve_database_url(&get).unwrap(), url);
            let msg = conflict(&get).unwrap();
            assert!(msg.contains("without DB_DRIVER"), "{msg}");
            pairs.push(("DB_DRIVER", "mysql"));
            assert_eq!(
                resolve_database_url(&vars(&pairs)).unwrap(),
                "mysql://u@h:3306/d"
            );
        }
        // `postgresql://` is PostgreSQL too, in any case.
        for url in ["postgresql://u@old/d", "Postgres://u@old/d"] {
            let mut pairs = parts.to_vec();
            pairs.push(("DATABASE_URL", url));
            assert_eq!(
                resolve_database_url(&vars(&pairs)).unwrap(),
                "postgres://u@h:5432/d"
            );
        }
    }

    /// Chosen parts with a mistake stop the start; they never fall back.
    #[test]
    fn a_complete_but_broken_set_is_an_error() {
        let base = [
            ("DATABASE_URL", "postgres://app@old/app"),
            ("DB_HOST", "h"),
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
        ];
        for (bad, name) in [
            (("DB_PORT", "nope"), "DB_PORT"),
            (
                ("DB_PASSWORD_FILE", "/nonexistent/hunter2"),
                "DB_PASSWORD_FILE",
            ),
            (("DB_DRIVER", "oracle"), "oracle"),
            (
                ("DB_DRIVER", "postgres://u:hunter2@h/d"),
                "not a driver name",
            ),
        ] {
            let mut pairs = base.to_vec();
            pairs.push(bad);
            let err = resolve_database_url(&vars(&pairs)).unwrap_err();
            let (text, debug) = (err.to_string(), format!("{err:?}"));
            assert!(text.contains(name), "{text}");
            assert!(
                !text.contains("hunter2") && !debug.contains("hunter2"),
                "{debug}"
            );
        }
    }

    /// The parts must not lose what the URL has: its password, or its TLS.
    #[test]
    fn the_password_and_the_tls_of_the_url_are_needed() {
        let resolve = |url: &str, driver: &str, extra: &[(&str, &str)]| {
            let mut pairs = vec![
                ("DATABASE_URL", url),
                ("DB_DRIVER", driver),
                ("DB_HOST", "new"),
                ("DB_USER", "u"),
                ("DB_NAME", "d"),
            ];
            pairs.extend_from_slice(extra);
            let r = resolve_database_from(&vars(&pairs), &FileDatabase::default());
            let r = r.ok().expect("an address");
            (r.url, r.warning.expect("a warning"))
        };
        for driver in ["postgres", "mysql"] {
            let password = [
                format!("{driver}://app:s3cret@old/app"),
                format!("{driver}://old/app?user=app&password=s3cret"),
            ];
            for url in &password {
                let (used, msg) = resolve(url, driver, &[]);
                assert_eq!(&used, url);
                assert!(msg.contains("without DB_PASSWORD (the URL has"), "{msg}");
                assert!(!msg.contains("s3cret"), "{msg}");
                let (used, _) = resolve(url, driver, &[("DB_PASSWORD", "pw")]);
                assert!(used.contains("u:pw@new"), "{used}");
            }
        }
        for (driver, tls) in [
            ("postgres", "sslmode=require"),
            ("postgres", "sslmode=verify-full&sslrootcert=/ca.pem"),
            ("postgres", "sslrootcert=/ca.pem"),
            ("mysql", "ssl-mode=REQUIRED"),
            ("mysql", "sslmode=verify_identity"),
            ("mysql", "ssl-ca=/ca.pem"),
        ] {
            let url = format!("{driver}://app@old/app?{tls}");
            for extra in [&[][..], &[("DB_PARAMS", "application_name=x")]] {
                let (used, msg) = resolve(&url, driver, extra);
                assert_eq!(used, url);
                assert!(msg.contains("DB_PARAMS (the URL requires TLS)"), "{msg}");
            }
            let (used, _) = resolve(&url, driver, &[("DB_PARAMS", "sslmode=require")]);
            assert!(used.contains("@new:"), "{used}");
        }
        // Preferring TLS is no requirement, and SQLite has neither.
        for (driver, url) in [
            ("postgres", "postgres://app@old/app?sslmode=prefer"),
            ("mysql", "mysql://app:@old/app?ssl-mode=PREFERRED"),
        ] {
            assert!(resolve(url, driver, &[]).0.contains("@new:"), "{url}");
        }
        let url = "postgres://app:s3cret@old/app?sslmode=require";
        assert_eq!(resolve(url, "sqlite", &[]).0, "sqlite:d");
    }

    /// `process` and `dotenv` as the two levels, for an app with no file settings.
    fn levels(
        process: &[(&str, &str)],
        dotenv: &[(&str, &str)],
    ) -> Result<ResolvedDatabase, EnvError> {
        let all: Vec<_> = dotenv.iter().chain(process).copied().collect();
        let from_dotenv = |name: &str| !process.iter().any(|(k, _)| *k == name);
        let vars = Vars {
            get: &vars(&all),
            from_dotenv: &from_dotenv,
        };
        resolve_with(&vars, &FileDatabase::default())
    }

    const DOTENV: [(&str, &str); 6] = [
        ("DB_DRIVER", "postgres"),
        ("DB_HOST", "dev"),
        ("DB_PORT", "6000"),
        ("DB_USER", "dev"),
        ("DB_PASSWORD", "devpw"),
        ("DB_NAME", "devdb"),
    ];
    const FROM_DOTENV_PARTS: &str = "postgres://dev:devpw@dev:6000/devdb";

    /// An address on the command line wins over one in `.env`.
    #[test]
    fn a_process_address_wins_over_the_dotenv_file() {
        let url = [("DATABASE_URL", "postgres://a:s3cret@ci/x")];
        let r = levels(&url, &DOTENV).ok().unwrap();
        assert_eq!(r.url, url[0].1);
        let msg = r.warning.expect("a warning");
        assert!(
            msg.contains("process environment") && msg.contains("DB_HOST"),
            "{msg}"
        );
        assert!(!msg.contains("s3cret") && !msg.contains("devpw"), "{msg}");

        let over = [("RUSTANGO__DATABASE__URL", "postgres://a:s3cret@ci/x")];
        for dotenv in [
            &DOTENV[..],
            &[("DATABASE_URL", "postgres://dev:devpw@dev/d")],
        ] {
            let r = levels(&over, dotenv).ok().unwrap();
            assert_eq!(r.url, over[0].1);
            let msg = r.warning.expect("a warning");
            assert!(!msg.contains("s3cret") && !msg.contains("devpw"), "{msg}");
        }

        // The plain variables of the process still rank above an override.
        for own in [
            &[("DB_USER", "u"), ("DB_NAME", "d")][..],
            &[("DB_DRIVER", "sqlite"), ("DB_NAME", "x.db")],
            &[("DATABASE_URL", "postgres://u@h/d")],
        ] {
            let mut process = over.to_vec();
            process.extend_from_slice(own);
            for dotenv in [&[][..], &DOTENV] {
                let r = levels(&process, dotenv).ok().unwrap();
                assert!(matches!(r.source, SettingSource::Env(_)), "{own:?}");
            }
        }

        // Complete parts from the process win over a URL in the file.
        let parts = [("DB_HOST", "ci"), ("DB_USER", "a"), ("DB_NAME", "x")];
        let r = levels(&parts, &[("DATABASE_URL", "postgres://dev@dev/d")]);
        assert_eq!(r.ok().unwrap().url, "postgres://a@ci:5432/x");
        // With both in the process the parts still win over its URL.
        let mut both = parts.to_vec();
        both.push(("DATABASE_URL", "postgres://a@old/x"));
        assert_eq!(
            levels(&both, &DOTENV).ok().unwrap().url,
            "postgres://a@ci:5432/x"
        );
    }

    /// Single variables from the process fill or replace the file's.
    #[test]
    fn the_parts_of_both_levels_make_one_address() {
        let url = |process: &[(&str, &str)], dotenv: &[(&str, &str)]| {
            levels(process, dotenv).ok().expect("an address").url
        };
        // The password from a secret, the rest from `.env`.
        let pw = [("DB_PASSWORD", "real")];
        assert_eq!(url(&pw, &DOTENV), "postgres://dev:real@dev:6000/devdb");
        // A secret file from the process replaces a password in the file.
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), "mounted\n").unwrap();
        let mounted = [("DB_PASSWORD_FILE", file.path().to_str().unwrap())];
        assert_eq!(
            url(&mounted, &DOTENV),
            "postgres://dev:mounted@dev:6000/devdb"
        );
        // One part changed on the command line.
        assert_eq!(
            url(&[("DB_NAME", "other")], &DOTENV),
            "postgres://dev:devpw@dev:6000/other"
        );
        // Half here, half there.
        assert_eq!(
            url(&DOTENV[..2], &DOTENV[2..]),
            FROM_DOTENV_PARTS,
            "together they are whole"
        );
        // A stray one beside a URL in the file changes nothing.
        let dev = [("DATABASE_URL", "postgres://dev:devpw@dev/d")];
        assert_eq!(url(&[("DB_HOST", "stray")], &dev), dev[0].1);
        // Whole parts for another kind of database take nothing from the file.
        let sqlite = [("DB_DRIVER", "sqlite"), ("DB_NAME", "x.db")];
        let mut dotenv = DOTENV.to_vec();
        dotenv.push(("DB_PARAMS", "sslmode=require"));
        assert_eq!(url(&sqlite, &dotenv), "sqlite:x.db");
        let server = [("DB_HOST", "ci"), ("DB_USER", "a"), ("DB_NAME", "x")];
        let file = [
            ("DB_DRIVER", "sqlite"),
            ("DB_NAME", "dev.db"),
            ("DB_PARAMS", "mode=rwc"),
        ];
        assert_eq!(url(&server, &file), "postgres://a@ci:5432/x");
        // The driver of the same address may come from the file.
        assert_eq!(
            url(&server, &[("DB_DRIVER", "mysql")]),
            "mysql://a@ci:3306/x"
        );
        assert_eq!(url(&[], &DOTENV), FROM_DOTENV_PARTS);
    }

    /// The loader keeps what is set, and remembers only what it set itself.
    #[cfg(feature = "runtime")]
    #[test]
    fn load_dotenv_records_the_names_it_set() {
        const NEW: &str = "RUSTANGO_T_DOTENV_NEW";
        const OLD: &str = "RUSTANGO_T_DOTENV_OLD";
        let mut g = test_env::lock();
        g.remove(NEW);
        g.set(OLD, "process");
        let text = format!("{NEW}=file\n{OLD}=file\nBAD LINE hunter2 '\n");
        let why = set_from_dotenv(&text).unwrap_err();
        assert!(why.contains("line 3") && !why.contains("hunter2"), "{why}");
        assert_eq!(lookup(NEW).as_deref(), Some("file"));
        assert_eq!(lookup(OLD).as_deref(), Some("process"));
        assert!(is_from_dotenv(NEW) && !is_from_dotenv(OLD));
    }

    /// A URL that is no URL may be a bare secret: it is not shown.
    #[test]
    fn a_warning_never_shows_an_unreadable_url() {
        for secret in ["hunter2", "postgres:hunter2", "pg://u:hunter2@h/d"] {
            let get = vars(&[("DATABASE_URL", secret), ("DB_USER", "u")]);
            let msg = conflict(&get).unwrap();
            assert!(!msg.contains("hunter2"), "{msg}");
        }
    }

    /// `DB_HOST` is a name, an address or a socket; anything else is refused
    /// without repeating it.
    #[test]
    fn the_host_is_checked() {
        let resolve = |driver, host| {
            let get = vars(&[
                ("DB_DRIVER", driver),
                ("DB_HOST", host),
                ("DB_USER", "u"),
                ("DB_NAME", "d"),
                ("DB_PARAMS", "a=b"),
            ]);
            resolve_database_url(&get)
        };
        for (host, url) in [
            ("db_1.internal", "postgres://u@db_1.internal:5432/d?a=b"),
            ("[::1]", "postgres://u@[::1]:5432/d?a=b"),
            (
                "/var/run/postgresql",
                "postgres://u@%2Fvar%2Frun%2Fpostgresql:5432/d?a=b",
            ),
        ] {
            assert_eq!(resolve("postgres", host).unwrap(), url);
        }
        assert_eq!(
            resolve("mysql", "/run/mysqld/mysqld.sock").unwrap(),
            "mysql://u@localhost:3306/d?socket=%2Frun%2Fmysqld%2Fmysqld.sock&a=b"
        );
        for bad in [
            "db:5432",
            "u:hunter2@db",
            "postgres://u:hunter2@db",
            "a b",
            "db/x",
        ] {
            let err = resolve("postgres", bad).unwrap_err().to_string();
            assert!(err.contains("DB_HOST") && !err.contains("hunter2"), "{err}");
        }
    }

    /// `%`, `?` and `#` are part of a SQLite file name, not of the URL.
    #[test]
    fn a_sqlite_path_is_taken_as_it_is() {
        let url = DatabaseUrlBuilder::new(DbDriver::Sqlite)
            .database("/data/100%?#.db")
            .params("mode=rwc")
            .build();
        assert_eq!(url, "sqlite:/data/100%25%3F%23.db?mode=rwc");
        assert_eq!(DbDriver::Sqlite.default_port(), None);
    }

    /// What the drivers read back is what the parts said.
    #[cfg(feature = "postgres")]
    #[test]
    fn the_postgres_driver_reads_the_parts_back() {
        let opts = |host: &str| -> sqlx::postgres::PgConnectOptions {
            DatabaseUrlBuilder::new(DbDriver::Postgres)
                .host(host)
                .port(6543)
                .user("us er@")
                .password("p@ss:/word#?%")
                .database("d b")
                .build()
                .parse()
                .expect("the driver reads the URL")
        };
        let o = opts("/var/run/postgresql");
        assert_eq!(
            o.get_socket().map(|p| p.display().to_string()).as_deref(),
            Some("/var/run/postgresql")
        );
        assert_eq!(
            (o.get_port(), o.get_username(), o.get_database()),
            (6543, "us er@", Some("d b"))
        );
        assert_eq!(opts("db.internal").get_host(), "db.internal");
        assert!(opts("::1").get_host().contains("::1"));
    }

    /// The same for the file the SQLite driver opens.
    #[cfg(feature = "sqlite")]
    #[test]
    fn the_sqlite_driver_reads_the_path_back() {
        let o: sqlx::sqlite::SqliteConnectOptions = DatabaseUrlBuilder::new(DbDriver::Sqlite)
            .database("/data/100%?#.db")
            .params("mode=rwc")
            .build()
            .parse()
            .expect("the driver reads the URL");
        assert_eq!(o.get_filename(), std::path::Path::new("/data/100%?#.db"));
    }

    /// Bare env, then `RUSTANGO__DATABASE__URL`, then the settings file.
    #[test]
    fn database_url_precedence_puts_the_environment_over_the_file() {
        let file = file_url("postgres://from-file/dev");
        let resolve = |pairs: &[(&str, &str)]| resolve_from(&vars(pairs), &file);
        assert_eq!(
            resolve(&[]).unwrap(),
            (
                "postgres://from-file/dev".to_owned(),
                SettingSource::File("settings file [database] url".into())
            )
        );
        let over = [("RUSTANGO__DATABASE__URL", "postgresql://over/x")];
        assert_eq!(
            resolve(&over).unwrap(),
            (
                "postgres://over/x".to_owned(),
                SettingSource::Override("RUSTANGO__DATABASE__URL".into())
            )
        );
        let parts = [
            ("RUSTANGO__DATABASE__URL", "postgres://over/x"),
            ("DB_USER", "u"),
            ("DB_NAME", "d"),
        ];
        assert_eq!(resolve(&parts).unwrap().1, SettingSource::Env("DB_USER"));
        let bare = [
            ("RUSTANGO__DATABASE__URL", "postgres://over/x"),
            ("DATABASE_URL", "postgres://env/prod"),
        ];
        assert_eq!(
            resolve(&bare).unwrap(),
            (
                "postgres://env/prod".to_owned(),
                SettingSource::Env("DATABASE_URL")
            )
        );
        // A blank override and a blank file value count as unset.
        let blank = resolve_from(&vars(&[("RUSTANGO__DATABASE__URL", " ")]), &file_url(""));
        assert!(matches!(blank, Err(EnvError::MissingRequired { .. })));
    }

    /// On prod a settings-file URL is refused; env channels still work.
    #[test]
    fn prod_refuses_a_database_url_from_the_settings_file() {
        let file = file_url("postgres://dev-host/dev");
        let prod = |extra: &[(&str, &str)]| {
            let mut pairs = vec![("RUSTANGO_ENV", "Production")];
            pairs.extend_from_slice(extra);
            resolve_from(&vars(&pairs), &file)
        };
        let err = prod(&[]).unwrap_err().to_string();
        assert!(
            err.contains("RUSTANGO__DATABASE__URL") && err.contains("DATABASE_URL"),
            "{err}"
        );
        assert!(!err.contains("dev-host"), "{err}");
        let over = [("RUSTANGO__DATABASE__URL", "postgres://p/x")];
        assert_eq!(prod(&over).unwrap().0, "postgres://p/x");
        let bare = [("DATABASE_URL", "postgres://p/y")];
        assert_eq!(prod(&bare).unwrap().0, "postgres://p/y");
        let staging = vars(&[("RUSTANGO_ENV", "staging")]);
        assert!(resolve_from(&staging, &file).is_ok());
    }

    #[cfg(feature = "config")]
    fn file_parts() -> FileDatabase {
        let mut s = crate::config::DatabaseSettings::default();
        s.host = Some("file-host".into());
        s.user = Some("file-user".into());
        s.password = Some("file-pw".into());
        s.name = Some("file-db".into());
        FileDatabase::from(&s)
    }

    /// `[database]` follows the same rule: its complete parts win over its
    /// `url`, and any address from the environment wins over the file.
    #[cfg(feature = "config")]
    #[test]
    fn settings_file_parts_follow_the_same_rule() {
        let mut file = file_parts();
        let resolve =
            |file: &FileDatabase, pairs: &[(&str, &str)]| resolve_from(&vars(pairs), file).unwrap();
        let from_file = "postgres://file-user:file-pw@file-host:5432/file-db";
        assert_eq!(resolve(&file, &[]).0, from_file);
        file.url = Some("postgres://file-url/x".into());
        let (url, source) = resolve(&file, &[]);
        assert_eq!(url, from_file);
        assert!(matches!(source, SettingSource::File(_)), "{source:?}");
        for env in [
            ("DATABASE_URL", "postgres://env/x"),
            ("RUSTANGO__DATABASE__URL", "postgres://env/x"),
        ] {
            assert_eq!(resolve(&file, &[env]).0, "postgres://env/x");
        }
        // Without a host the file's own url stays.
        file.parts.0[Part::Host as usize] = None;
        assert_eq!(resolve(&file, &[]).0, "postgres://file-url/x");
    }

    /// `RUSTANGO__DATABASE__*` replaces single `[database]` keys, and a full
    /// address there ranks as the environment.
    #[cfg(feature = "config")]
    #[test]
    fn overrides_replace_single_settings_keys() {
        let mut file = file_parts();
        file.backend = Some("mysql".into());
        file.parts.0[Part::PasswordFile as usize] = Some("/nonexistent".into());
        file.parts.0[Part::Password as usize] = None;
        let pw = [("RUSTANGO__DATABASE__PASSWORD", "env-pw")];
        let (url, source) = resolve_from(&vars(&pw), &file).unwrap();
        assert_eq!(url, "mysql://file-user:env-pw@file-host:3306/file-db");
        assert!(matches!(source, SettingSource::File(_)), "{source:?}");

        let whole = [
            ("RUSTANGO_ENV", "prod"),
            ("RUSTANGO__DATABASE__HOST", "env-host"),
            ("RUSTANGO__DATABASE__USER", "env-user"),
            ("RUSTANGO__DATABASE__PASSWORD", "env-pw"),
            ("RUSTANGO__DATABASE__NAME", "env-db"),
        ];
        let (url, source) = resolve_from(&vars(&whole), &file).unwrap();
        assert_eq!(url, "mysql://env-user:env-pw@env-host:3306/env-db");
        assert_eq!(
            source,
            SettingSource::Override("RUSTANGO__DATABASE__HOST".into())
        );
        // On prod nothing but the driver comes from the file.
        file.parts.0[Part::Port as usize] = Some("6000".into());
        file.parts.0[Part::Params as usize] = Some("ssl-mode=DISABLED".into());
        let no_pw: Vec<_> = whole
            .iter()
            .copied()
            .filter(|(k, _)| !k.ends_with("PASSWORD"))
            .collect();
        for (pairs, want) in [
            (&whole[..], "mysql://env-user:env-pw@env-host:3306/env-db"),
            (&no_pw[..], "mysql://env-user@env-host:3306/env-db"),
        ] {
            assert_eq!(resolve_from(&vars(pairs), &file).unwrap().0, want);
        }
        assert_eq!(
            resolve_from(&vars(&whole[1..]), &file).unwrap().0,
            "mysql://env-user:env-pw@env-host:6000/env-db?ssl-mode=DISABLED",
            "off prod the file fills the rest"
        );
        // On prod the file's address is refused, also with its password from the env.
        let prod = [whole[0], pw[0]];
        let err = resolve_from(&vars(&prod), &file).unwrap_err().to_string();
        assert!(err.contains("refused") && !err.contains("env-pw"), "{err}");
        // A plain DATABASE_URL still ranks first, and says so.
        let mut both = whole.to_vec();
        both.push(PG_URL);
        let r = resolve_database_from(&vars(&both), &file).ok().unwrap();
        assert_eq!(r.url, PG_URL.1);
        let msg = r.warning.expect("a warning");
        assert!(
            msg.contains("using DATABASE_URL") && msg.contains("RUSTANGO__DATABASE__HOST"),
            "{msg}"
        );
        assert!(!msg.contains("s3cret") && !msg.contains("env-pw"), "{msg}");
    }

    /// A tenant's own variables follow the same rule under their prefix.
    #[cfg(feature = "tenancy")]
    #[test]
    fn prefixed_vars_name_a_tenant_database() {
        let own = [
            ("ACME_DATABASE_URL", "postgres://u:s3cret@old/acme"),
            ("ACME_DB_HOST", "h"),
            ("ACME_DB_USER", "u"),
            ("ACME_DB_PASSWORD", "pw"),
            ("ACME_DB_NAME", "acme"),
            ("DB_NAME", "registry"),
        ];
        let resolve = |pairs: &[(&str, &str)], prefix| {
            resolve_prefixed(
                &Vars {
                    get: &vars(pairs),
                    from_dotenv: &|_| false,
                },
                prefix,
            )
        };
        let (url, warning) = resolve(&own, "ACME_").unwrap();
        assert_eq!(url, "postgres://u:pw@h:5432/acme");
        let msg = warning.expect("a warning");
        assert!(
            msg.contains("ACME_DATABASE_URL") && !msg.contains("s3cret"),
            "{msg}"
        );
        // The registry's variables are never a tenant's.
        let err = resolve(&own, "OTHER_").unwrap_err();
        assert!(err.to_string().contains("OTHER_DB_NAME"), "{err}");
        let err = resolve(&[("DB_USER", "u"), ("DB_HOST", "h"), ("DB_NAME", "d")], "").unwrap_err();
        assert!(err.to_string().contains("registry"), "{err}");
        // A tenant's server is never guessed; a SQLite file has none.
        let no_host = [("ACME_DB_USER", "u"), ("ACME_DB_NAME", "acme")];
        let err = resolve(&no_host, "ACME_").unwrap_err();
        assert!(
            matches!(&err, EnvError::MissingRequired { name, .. } if name == "ACME_DB_HOST"),
            "{err}"
        );
        let file = [("ACME_DB_DRIVER", "sqlite"), ("ACME_DB_NAME", "acme.db")];
        assert_eq!(resolve(&file, "ACME_").unwrap().0, "sqlite:acme.db");
    }

    /// The source is logged once per flag, and the line has no URL. A
    /// fresh flag, so tests resolving the URL first can't burn it.
    #[test]
    fn the_database_url_source_is_noted_once() {
        let noted = AtomicBool::new(false);
        let src = SettingSource::File("settings file [database] url".into());
        assert_eq!(src.to_string(), "settings file [database] url");
        assert!(note_database_url_source(&noted, &src));
        assert!(!note_database_url_source(
            &noted,
            &SettingSource::Env("DATABASE_URL")
        ));
    }

    #[test]
    fn the_url_builder_never_prints_the_password() {
        let mut b = DatabaseUrlBuilder::new(DbDriver::Postgres);
        b = b
            .user("app")
            .password("s3cret-pw")
            .params("password=s3cret-param");
        let shown = format!("{b:?}");
        assert!(
            shown.contains("app") && !shown.contains("s3cret"),
            "{shown}"
        );
    }

    #[test]
    fn database_url_errors_on_bad_driver() {
        let mut g = db_env();
        g.set("DB_DRIVER", "oracle");
        g.set("DB_USER", "u");
        g.set("DB_NAME", "d");
        let err = database_url_from_env().unwrap_err();
        assert!(matches!(err, EnvError::UnsupportedDriver(_)));
    }
}
