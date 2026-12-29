//! What `[server]` and the environment tell the serve loop.

#[cfg(feature = "_axum")]
use std::io;
#[cfg(feature = "_axum")]
use std::time::Duration;

use serde::Deserialize;

/// Each beats its `[server]` key.
pub(crate) const RUNTIME_ENV: &str = "RUSTANGO_SERVE_RUNTIME";
pub(crate) const MAX_CONNECTIONS_ENV: &str = "RUSTANGO_MAX_CONNECTIONS";
pub(crate) const HEADER_READ_TIMEOUT_ENV: &str = "RUSTANGO_HEADER_READ_TIMEOUT_SECS";
pub(crate) const KEEP_ALIVE_TIMEOUT_ENV: &str = "RUSTANGO_KEEP_ALIVE_TIMEOUT_SECS";

/// Which threads run the server's handlers: `[server] runtime`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ServeRuntime {
    /// The runtime the server was started on.
    #[default]
    Shared,
    /// One runtime per core. Not on Windows.
    PerCore,
}

impl ServeRuntime {
    /// The setting's value as written in TOML.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::PerCore => "per-core",
        }
    }
}

#[cfg(feature = "_axum")]
impl ServeRuntime {
    /// `RUSTANGO_SERVE_RUNTIME`, else `self`. Call it before anything a
    /// typo must not start, such as migrations.
    pub(crate) fn or_env(self) -> io::Result<Self> {
        use serde::de::{value, IntoDeserializer as _};
        let named = std::env::var_os(RUNTIME_ENV).unwrap_or_default();
        let named = named.to_string_lossy();
        let runtime = match named.trim() {
            "" => self,
            name => Self::deserialize(name.into_deserializer()).map_err(|e: value::Error| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("{RUNTIME_ENV}: {e}"))
            })?,
        };
        // Cores share one listening socket. On Windows a core that loses the
        // race for a client can hang in `accept`. Not refused while the
        // settings load: the variable may still say `shared`.
        if cfg!(windows) && runtime == Self::PerCore {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "the per-core runtime does not run on Windows: set `[server] runtime` \
                     or {RUNTIME_ENV} to \"shared\""
                ),
            ));
        }
        Ok(runtime)
    }
}

/// Per-connection limits of the serve loop.
#[cfg(feature = "_axum")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnLimits {
    /// A new connection must send its first request head in this time.
    pub(super) first_head: Duration,
    /// Idle time plus head of every later request. Must exceed the
    /// proxy's idle timeout (ALB and nginx use 60 s), or it sees 502s.
    pub(super) keep_alive: Duration,
    /// Open connections at most; the next waits in the listen backlog.
    pub(super) max_connections: usize,
}

#[cfg(feature = "_axum")]
impl Default for ConnLimits {
    fn default() -> Self {
        Self {
            first_head: Duration::from_secs(30),
            keep_alive: Duration::from_secs(75),
            max_connections: 10_000,
        }
    }
}

#[cfg(feature = "_axum")]
impl ConnLimits {
    /// Each limit from its variable, else from `self`.
    fn or_env(self) -> Self {
        Self {
            first_head: secs(env_u64(HEADER_READ_TIMEOUT_ENV, self.first_head.as_secs())),
            keep_alive: secs(env_u64(KEEP_ALIVE_TIMEOUT_ENV, self.keep_alive.as_secs())),
            max_connections: usize::try_from(env_u64(
                MAX_CONNECTIONS_ENV,
                self.max_connections as u64,
            ))
            .unwrap_or(usize::MAX),
        }
    }
}

/// `n` seconds, a year at most: a deadline past the clock's range panics.
#[cfg(feature = "_axum")]
fn secs(n: u64) -> Duration {
    Duration::from_secs(n.min(365 * 24 * 60 * 60))
}

#[cfg(feature = "_axum")]
fn env_u64(name: &str, unset: u64) -> u64 {
    match std::env::var(name) {
        Err(_) => unset,
        Ok(v) => v.trim().parse::<u64>().ok().filter(|n| *n > 0).unwrap_or_else(|| {
            tracing::warn!(target: "rustango::shutdown", var = name, value = ?v, using = unset, "not a positive number; ignoring it");
            unset
        }),
    }
}

/// How the serve loop runs. Read once, before the server migrates or binds.
#[cfg(feature = "_axum")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ServeOptions {
    pub(super) runtime: ServeRuntime,
    pub(super) limits: ConnLimits,
}

#[cfg(feature = "_axum")]
impl ServeOptions {
    /// The environment over the defaults.
    ///
    /// # Errors
    /// As [`ServeRuntime::or_env`].
    pub(crate) fn from_env() -> io::Result<Self> {
        Self::default().or_env()
    }

    /// The environment over `[server]`.
    ///
    /// # Errors
    /// As [`ServeRuntime::or_env`].
    #[cfg(all(feature = "config", feature = "manage"))]
    pub(crate) fn from_settings(s: &crate::config::ServerSettings) -> io::Result<Self> {
        let unset = ConnLimits::default();
        Self {
            runtime: s.runtime.unwrap_or_default(),
            limits: ConnLimits {
                first_head: s
                    .header_read_timeout_secs
                    .map_or(unset.first_head, |n| secs(n.get())),
                keep_alive: s
                    .keep_alive_timeout_secs
                    .map_or(unset.keep_alive, |n| secs(n.get())),
                max_connections: s.max_connections.map_or(unset.max_connections, |n| n.get()),
            },
        }
        .or_env()
    }

    fn or_env(self) -> io::Result<Self> {
        Ok(Self {
            runtime: self.runtime.or_env()?,
            limits: self.limits.or_env(),
        })
    }

    /// These options on the main runtime, for a worker's probes.
    #[cfg(feature = "manage")]
    pub(super) fn probes() -> Self {
        Self {
            runtime: ServeRuntime::Shared,
            limits: ConnLimits::default().or_env(),
        }
    }
}

/// A pool the cores cannot split makes `per-core` slower without a sign of it.
#[cfg(any(feature = "manage", feature = "tenancy", feature = "runserver"))]
impl ServeOptions {
    /// Why `pool` does not fit the per-core runtime, and what to set.
    pub(crate) fn small_pool(self, pool: &crate::sql::Pool) -> Option<String> {
        if self.runtime != ServeRuntime::PerCore {
            return None;
        }
        let cores = super::main_workers();
        let (max, needed) = pool.too_small_for(cores)?;
        Some(format!(
            "the per-core runtime needs a bigger database pool: {max} connections cannot be \
             split between {cores} cores, so all cores share them and database requests can be \
             slower than on the shared runtime. Set `[database] pool_max_size` (or {}) to at \
             least {needed}, or `[server] runtime` to \"shared\"",
            crate::sql::MAX_CONNECTIONS_ENV
        ))
    }

    /// Log [`Self::small_pool`], once per start.
    pub(crate) fn warn_small_pool(self, pool: &crate::sql::Pool) {
        if let Some(why) = self.small_pool(pool) {
            tracing::warn!(target: "rustango::server", "{why}");
        }
    }

    /// The same rule for the tenants' pools. No warning: they are many, and
    /// small ones can be the right choice.
    #[cfg(feature = "tenancy")]
    pub(crate) fn note_small_tenant_pools(self, pools: &crate::tenancy::TenantPoolsConfig) {
        let needed = crate::sql::smallest_split_pool(super::main_workers());
        let (database, scoped) = (
            pools.database_pool_max_connections,
            pools.scoped_pool_max_connections,
        );
        if self.runtime == ServeRuntime::PerCore && (database.min(scoped) as usize) < needed {
            tracing::info!(
                target: "rustango::server",
                database_pool_max_connections = database,
                scoped_pool_max_connections = scoped,
                "a tenant's pool is split between the cores from {needed} connections on; all \
                 cores share a smaller one, which can be slower than on the shared runtime",
            );
        }
    }
}

#[cfg(all(test, feature = "_axum"))]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_runtime_is_refused() {
        let mut env = crate::error::test_env::lock();
        for (value, want) in [
            ("", ServeRuntime::Shared),
            ("shared", ServeRuntime::Shared),
            #[cfg(not(windows))]
            (" per-core ", ServeRuntime::PerCore),
        ] {
            env.set(RUNTIME_ENV, value);
            let got = ServeOptions::from_env().unwrap().runtime;
            assert_eq!(got, want, "{value:?}");
            if !value.is_empty() {
                assert_eq!(want.as_str(), value.trim());
            }
        }
        #[cfg(windows)]
        {
            env.set(RUNTIME_ENV, "per-core");
            let refused = ServeOptions::from_env().unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::Unsupported);
        }
        for value in ["percore", "Per-Core", "1"] {
            env.set(RUNTIME_ENV, value);
            let msg = ServeOptions::from_env().unwrap_err().to_string();
            assert!(msg.contains("RUSTANGO_SERVE_RUNTIME"), "{msg}");
            assert!(msg.contains("`shared` or `per-core`"), "{msg}");
        }
    }

    /// Every variable beats its key; `0` and junk do not.
    #[cfg(all(feature = "config", feature = "manage", not(windows)))]
    #[test]
    fn the_environment_beats_the_settings() {
        let vars = [
            RUNTIME_ENV,
            MAX_CONNECTIONS_ENV,
            HEADER_READ_TIMEOUT_ENV,
            KEEP_ALIVE_TIMEOUT_ENV,
        ];
        let options = |runtime, max_connections, first_head, keep_alive| ServeOptions {
            runtime,
            limits: ConnLimits {
                first_head: Duration::from_secs(first_head),
                keep_alive: Duration::from_secs(keep_alive),
                max_connections,
            },
        };
        let mut env = crate::error::test_env::lock();
        vars.iter().for_each(|v| env.remove(v));
        let unset = crate::config::ServerSettings::default();
        assert_eq!(
            ServeOptions::from_settings(&unset).unwrap(),
            options(ServeRuntime::Shared, 10_000, 30, 75)
        );
        let set: crate::config::ServerSettings = toml::from_str(
            "runtime = \"per-core\"\nmax_connections = 7\n\
             header_read_timeout_secs = 8\nkeep_alive_timeout_secs = 9",
        )
        .unwrap();
        let from_file = options(ServeRuntime::PerCore, 7, 8, 9);
        assert_eq!(ServeOptions::from_settings(&set).unwrap(), from_file);
        for (var, v) in vars.into_iter().zip(["shared", "17", "18", "19"]) {
            env.set(var, v);
        }
        let from_env = options(ServeRuntime::Shared, 17, 18, 19);
        assert_eq!(ServeOptions::from_settings(&set).unwrap(), from_env);
        assert_eq!(ServeOptions::from_env().unwrap(), from_env);
        for bad in ["0", "many", ""] {
            env.set(RUNTIME_ENV, "");
            vars[1..].iter().for_each(|v| env.set(v, bad));
            assert_eq!(ServeOptions::from_settings(&set).unwrap(), from_file);
        }
    }

    /// A timeout meant as "never" must not overflow the clock.
    #[test]
    fn a_huge_timeout_stays_in_range() {
        let mut env = crate::error::test_env::lock();
        env.set(KEEP_ALIVE_TIMEOUT_ENV, u64::MAX.to_string());
        let limits = ConnLimits::default().or_env();
        assert!(tokio::time::Instant::now()
            .checked_add(limits.keep_alive)
            .is_some());
    }

    /// The rule of `small_pool`, at its edge and with nothing to say.
    #[cfg(all(feature = "manage", feature = "sqlite", not(windows)))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pool_too_small_to_split_is_reported_with_the_size_to_set() {
        let tmp = tempfile::tempdir().unwrap();
        let file = format!("sqlite:{}?mode=rwc", tmp.path().join("a.db").display());
        let pool = |url: &str, max| {
            let pool = crate::sql::SqlitePoolOptions::new()
                .max_connections(max)
                .connect_lazy(url)
                .unwrap();
            crate::sql::Pool::from(pool)
        };
        let on = |runtime| ServeOptions {
            runtime,
            ..Default::default()
        };
        let per_core = on(ServeRuntime::PerCore);
        let said = per_core.small_pool(&pool(&file, 9)).expect("9 < 10");
        for part in ["9 connections", "4 cores", "at least 10", "pool_max_size"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert_eq!(per_core.small_pool(&pool(&file, 10)), None);
        // Never split, so no size helps.
        assert_eq!(per_core.small_pool(&pool("sqlite::memory:", 1)), None);
        assert_eq!(on(ServeRuntime::Shared).small_pool(&pool(&file, 1)), None);
    }
}
