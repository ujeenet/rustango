//! Which database a URL or pool lands on, read from the server or the
//! file itself, so a host alias, a link or a mount cannot hide a twin.

use crate::core::tenant::BackendKind;

/// An existing file: `(dev, ino)` on unix; elsewhere its canonical path,
/// case-folded (see [`folded_canonical`]).
#[cfg(unix)]
type FileKey = (u64, u64);
#[cfg(not(unix))]
type FileKey = std::path::PathBuf;

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) enum DbIdentity {
    File(FileKey),
    Server {
        backend: BackendKind,
        key: String,
        database: String,
    },
}

/// How long a probe waits for a server: it only adds a check, so it is short.
pub(crate) const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Where a table is: its server, database and, on Postgres, schema. Two pools
/// with other logins or host names still compare equal.
#[cfg(all(any(feature = "cache", feature = "sse"), feature = "manage"))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TablePlace {
    db: DbIdentity,
    schema: Option<String>,
}

#[cfg(all(any(feature = "cache", feature = "sse"), feature = "manage"))]
impl TablePlace {
    /// The place of a table `pool` creates, `schema`-qualified (a database on
    /// MySQL) or not. `Ok(None)` for an in-memory SQLite database.
    pub(crate) async fn of(
        pool: &crate::sql::Pool,
        schema: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let backend = BackendKind::of(pool);
        let db = match schema {
            Some(name) if backend == BackendKind::MySql => DbIdentity::on_server(pool, name).await,
            _ => DbIdentity::of_pool(pool).await,
        }?;
        let schema = match schema {
            Some(s) if backend == BackendKind::Postgres => Some(s.to_owned()),
            _ => crate::migrate::ensure::creation_schema(pool)
                .await
                .map_err(|e| e.to_string())?,
        };
        Ok(db.map(|db| Self { db, schema }))
    }
}

impl DbIdentity {
    /// Database `name` on the server behind an admin `pool`: known
    /// without the tenant's login, which a retried purge may have dropped.
    #[cfg_attr(not(feature = "mysql"), allow(dead_code))]
    pub(crate) async fn on_server(
        pool: &crate::sql::Pool,
        name: &str,
    ) -> Result<Option<Self>, String> {
        Self::server(pool, Some(name)).await
    }

    /// `Ok(None)` for an unknown scheme or a missing / in-memory SQLite file.
    pub(crate) async fn of_url(url: &str) -> Result<Option<Self>, String> {
        match BackendKind::of_url(url) {
            #[cfg(feature = "sqlite")]
            Some(BackendKind::Sqlite) => {
                let o = <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(url)
                    .map_err(|e| e.to_string())?;
                Ok(Self::file(o.get_filename()))
            }
            #[allow(unreachable_patterns)]
            Some(BackendKind::Sqlite) | None => Ok(None),
            Some(_) => {
                let pool = crate::sql::Pool::connect_with_timeout(url, PROBE_TIMEOUT)
                    .await
                    .map_err(|e| e.to_string())?;
                let id = Self::of_pool(&pool).await;
                pool.close().await;
                id
            }
        }
    }

    /// [`Self::of_url`] for a tenant's login: a derived one falls back to the
    /// previous secret, and a refused one says what to run.
    pub(crate) async fn of_login(
        slug: &str,
        login: &super::logins::PoolLogin,
    ) -> Result<Option<Self>, String> {
        if !matches!(
            BackendKind::of_url(login.url()),
            Some(BackendKind::Postgres | BackendKind::MySql)
        ) {
            return Self::of_url(login.url()).await;
        }
        let pool = probe_login(slug, login).await?;
        let id = Self::of_pool(&pool).await;
        pool.close().await;
        id
    }

    pub(crate) async fn of_pool(pool: &crate::sql::Pool) -> Result<Option<Self>, String> {
        #[allow(unreachable_patterns)]
        match pool {
            #[cfg(feature = "sqlite")]
            crate::sql::Pool::Sqlite(p) => Ok(Self::file(p.connect_options().get_filename())),
            _ => Self::server(pool, None).await,
        }
    }

    /// Whether `url` may land on this database, read from its text: only a
    /// probe can tell an alias, but another database name rules one out.
    pub(crate) fn may_be(&self, url: &str) -> bool {
        match self {
            Self::File(_) => self.same_backend(url),
            Self::Server { database, .. } => {
                self.same_backend(url)
                    && url_database(url).is_none_or(|d| d.eq_ignore_ascii_case(database))
            }
        }
    }

    pub(crate) fn same_backend(&self, url: &str) -> bool {
        let kind = BackendKind::of_url(url);
        match self {
            Self::File(_) => kind == Some(BackendKind::Sqlite),
            Self::Server { backend, .. } => kind == Some(*backend),
        }
    }

    /// The file SQLite opens for `name`, if it exists.
    #[cfg(feature = "sqlite")]
    pub(crate) fn file(name: &std::path::Path) -> Option<Self> {
        let path = super::provision::sqlite_file(name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            std::fs::metadata(path)
                .ok()
                .map(|m| Self::File((m.dev(), m.ino())))
        }
        #[cfg(not(unix))]
        folded_canonical(&path).map(Self::File)
    }

    /// The server's key and database through the dialect's emitter;
    /// `Ok(None)` where it has none.
    async fn server(pool: &crate::sql::Pool, db: Option<&str>) -> Result<Option<Self>, String> {
        let d = pool.dialect();
        let Some(version_sql) = d.server_version_sql() else {
            return Ok(None);
        };
        let version: Vec<(String,)> = crate::sql::raw_query_pool(version_sql, Vec::new(), pool)
            .await
            .map_err(|e| e.to_string())?;
        let version = version.into_iter().next().map(|(v,)| v).unwrap_or_default();
        let Some(stmt) = d.database_identity_sql(&version, db) else {
            return Ok(None);
        };
        let rows: Vec<(String, Option<String>)> = crate::sql::raw_query_stmt(stmt, pool)
            .await
            .map_err(|e| e.to_string())?;
        let (key, database) = rows
            .into_iter()
            .next()
            .ok_or("the server sent no identity")?;
        let database = database.ok_or("the connection selects no database")?;
        Ok(Some(Self::Server {
            backend: BackendKind::of(pool),
            key,
            database,
        }))
    }
}

/// A short-lived pool on a tenant's server login.
pub(crate) async fn probe_login(
    slug: &str,
    login: &super::logins::PoolLogin,
) -> Result<crate::sql::Pool, String> {
    login
        .connect(slug, |url| async move {
            crate::sql::Pool::connect_with_timeout(&url, PROBE_TIMEOUT).await
        })
        .await
        .map_err(|e| e.to_string())
}

/// Whether both pools are proven to be on one server database. Two MySQL
/// servers can share a [`DbIdentity`] (a copied data directory, twin host
/// names), so there one pool must also see a lock the other holds.
pub(crate) async fn same_database(
    a: &crate::sql::Pool,
    b: &crate::sql::Pool,
) -> Result<bool, String> {
    let (one, two) = (DbIdentity::of_pool(a).await?, DbIdentity::of_pool(b).await?);
    if one.is_none() || one != two {
        return Ok(false);
    }
    if a.dialect().kind() != crate::sql::DialectKind::Mysql {
        return Ok(true);
    }
    sees_lock(a, b).await.map_err(|e| e.to_string())
}

/// Whether a lock held through `a` is refused through `b`. Both connections
/// close as they drop, which frees the lock.
async fn sees_lock(
    a: &crate::sql::Pool,
    b: &crate::sql::Pool,
) -> Result<bool, crate::sql::ExecError> {
    use crate::sql::{raw_query_on, Login, LoginName};
    let Some(emitter) = a.dialect().logins() else {
        return Ok(false);
    };
    let Ok(name) = LoginName::new(format!("same-{}", crate::crypto::random::random_hex(24))) else {
        return Ok(false);
    };
    let lock = emitter.login_lock_sql(&Login::new(name));
    let (mut held, mut other) = (a.acquire().await?, b.acquire().await?);
    held.close_on_drop();
    other.close_on_drop();
    let taken: Vec<(Option<String>,)> =
        raw_query_on(&lock.sql, lock.params().to_vec(), &mut held).await?;
    let again: Vec<(Option<String>,)> =
        raw_query_on(&lock.sql, lock.params().to_vec(), &mut other).await?;
    let answer = |rows: &[(Option<String>,)]| rows.first().and_then(|(v,)| v.clone());
    Ok(answer(&taken).as_deref() == Some("1") && answer(&again).as_deref() == Some("0"))
}

/// `path`'s canonical form, case-folded: Windows paths ignore case, and
/// canonicalizing resolves junctions, links and 8.3 short names. `None`
/// when the file does not exist.
#[cfg(not(unix))]
fn folded_canonical(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let canonical = std::fs::canonicalize(path).ok()?;
    canonical
        .is_file()
        .then(|| canonical.to_string_lossy().to_lowercase().into())
}

/// The database a server URL names, as its driver reads it; `None` when
/// unreadable or another backend.
pub(crate) fn url_database(url: &str) -> Option<String> {
    match BackendKind::of_url(url)? {
        #[cfg(feature = "postgres")]
        BackendKind::Postgres => url
            .parse::<sqlx::postgres::PgConnectOptions>()
            .ok()
            .map(|o| o.get_database().unwrap_or(o.get_username()).to_owned()),
        #[cfg(feature = "mysql")]
        BackendKind::MySql => url
            .parse::<sqlx::mysql::MySqlConnectOptions>()
            .ok()?
            .get_database()
            .map(str::to_owned),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// Where a URL points, by its text and without its login: host, port and
/// database, or the SQLite file. It outlives the database itself.
#[cfg(feature = "media")]
pub(crate) fn url_place(url: &str) -> Option<String> {
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    let server = |scheme: &str, host: &str, port: u16| {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        url_database(url).map(|db| format!("{scheme} {host}:{port}/{db}"))
    };
    match BackendKind::of_url(url)? {
        #[cfg(feature = "postgres")]
        BackendKind::Postgres => {
            let o = url.parse::<sqlx::postgres::PgConnectOptions>().ok()?;
            server("postgres", o.get_host(), o.get_port())
        }
        #[cfg(feature = "mysql")]
        BackendKind::MySql => {
            let o = url.parse::<sqlx::mysql::MySqlConnectOptions>().ok()?;
            server("mysql", o.get_host(), o.get_port())
        }
        #[cfg(feature = "sqlite")]
        BackendKind::Sqlite => {
            let o = url.parse::<sqlx::sqlite::SqliteConnectOptions>().ok()?;
            let path = super::provision::sqlite_file(o.get_filename());
            Some(format!("sqlite {}", path.display()))
        }
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

#[cfg(all(test, windows, feature = "sqlite"))]
mod tests {
    /// `REG.DB` and `reg.db` are one file on Windows: one identity.
    #[test]
    fn case_is_ignored_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("reg.db"), b"").unwrap();
        let lower = super::DbIdentity::file(&dir.path().join("reg.db"));
        assert!(lower.is_some());
        assert_eq!(super::DbIdentity::file(&dir.path().join("REG.DB")), lower);
    }
}
