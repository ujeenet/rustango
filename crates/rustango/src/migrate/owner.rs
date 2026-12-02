//! The login migrations run as when it is not the serving one
//! (`DATABASE_MIGRATE_URL`): it owns the schema; the app login only reads
//! and writes rows.

use std::future::Future;

use crate::env::{EnvError, MigrateUrlError};
use crate::migrate::MigrateError;
use crate::sql::Pool;

/// How long the owner login may take to connect or hand out a connection.
const OWNER_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A migration URL checked against the serving URL: same backend and
/// database, never SQLite. `Debug` hides the password.
pub(crate) struct OwnerUrl(String);

impl std::fmt::Debug for OwnerUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("OwnerUrl")
            .field(&crate::sql::connect_diagnosis::redact(&self.0))
            .finish()
    }
}

/// Which backend a URL names, by its scheme.
fn backend(url: &str) -> Option<&'static str> {
    match url.split(':').next()?.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" => Some("postgres"),
        "mysql" | "mariadb" => Some("mysql"),
        "sqlite" => Some("sqlite"),
        _ => None,
    }
}

/// Query keys that set session state for every statement.
fn session_param(url: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next()?;
    query
        .split('&')
        .map(|kv| crate::url_codec::url_decode(kv.split('=').next().unwrap_or("")))
        .find(|k| matches!(k.as_str(), "options" | "search_path"))
}

/// `(user, database)` as the driver will connect, defaults applied.
fn login(url: &str, backend: &'static str) -> Result<(String, String), MigrateUrlError> {
    let bad = || MigrateUrlError::Invalid(backend);
    match backend {
        #[cfg(feature = "postgres")]
        "postgres" => {
            let o: sqlx::postgres::PgConnectOptions = url.parse().map_err(|_| bad())?;
            let user = o.get_username().to_owned();
            // PG connects to the database named like the user when none is given.
            let db = o.get_database().map_or_else(|| user.clone(), str::to_owned);
            Ok((user, db))
        }
        #[cfg(feature = "mysql")]
        "mysql" => {
            let o: sqlx::mysql::MySqlConnectOptions = url.parse().map_err(|_| bad())?;
            Ok((
                o.get_username().to_owned(),
                o.get_database().unwrap_or_default().to_owned(),
            ))
        }
        _ => Err(bad()),
    }
}

impl OwnerUrl {
    /// `migrate` as the schema owner's URL for the app served from `app`.
    /// The same login on both is accepted with a warning.
    ///
    /// # Errors
    /// [`MigrateUrlError`] naming the backend or database, never the URL.
    pub(crate) fn check(app: &str, migrate: &str) -> Result<Self, MigrateUrlError> {
        let (Some(a), Some(m)) = (backend(app), backend(migrate)) else {
            return Err(MigrateUrlError::Invalid("database"));
        };
        if a == "sqlite" || m == "sqlite" {
            return Err(MigrateUrlError::NoLogins);
        }
        if a != m {
            return Err(MigrateUrlError::OtherBackend { app: a, migrate: m });
        }
        if let Some(p) = session_param(migrate) {
            return Err(MigrateUrlError::Param(p));
        }
        let (app_user, app_db) = login(app, a)?;
        let (owner, db) = login(migrate, m)?;
        if db != app_db {
            return Err(MigrateUrlError::OtherDatabase {
                app: app_db,
                migrate: db,
            });
        }
        if owner == app_user {
            tracing::warn!(
                target: "rustango::migrate",
                "DATABASE_MIGRATE_URL logs in as the serving user `{owner}`: migrations gain nothing"
            );
        }
        Ok(Self(migrate.to_owned()))
    }

    /// The checked `DATABASE_MIGRATE_URL` (or its settings) for `app`; `None` when unset.
    ///
    /// # Errors
    /// A settings-file value on the prod tier, or [`EnvError::MigrateUrl`].
    pub(crate) fn from_env(app: &str) -> Result<Option<Self>, EnvError> {
        crate::env::migrate_database_url_from_env()?
            .map(|m| Self::check(app, &m).map_err(EnvError::MigrateUrl))
            .transpose()
    }

    /// A pool on the owner login, closed when it drops.
    ///
    /// # Errors
    /// The connect failure, with the password removed.
    pub(crate) async fn connect(&self) -> Result<OwnerPool, MigrateError> {
        // Sized like the app pool, which ran boot migrate before this login existed.
        let pool = Pool::connect_diagnosed(&self.0, OWNER_CONNECT_TIMEOUT)
            .await
            .map_err(|d| MigrateError::Validation(format!("the migration login: {d}")))?;
        Ok(OwnerPool(Some(pool)))
    }
}

/// The owner login's pool. Not `Clone`, never registered anywhere: dropped,
/// it closes every clone a migration step took.
pub(crate) struct OwnerPool(Option<Pool>);

impl OwnerPool {
    fn pool(&self) -> &Pool {
        self.0.as_ref().expect("owner pool is open")
    }

    /// Close every connection before the caller goes on.
    pub(crate) async fn finish(mut self) {
        if let Some(p) = self.0.take() {
            p.close().await;
        }
    }
}

impl Drop for OwnerPool {
    fn drop(&mut self) {
        let Some(p) = self.0.take() else { return };
        // A cancelled or failed run: close on the runtime, else drop the sockets.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            drop(rt.spawn(async move { p.close().await }));
        }
    }
}

/// Run `step` as the schema owner when `owner` is set, else on `app`. The
/// step gets its own handle; after an owner run every clone of the owner pool
/// is closed and the app login's missing row rights are logged, before any
/// seed or hook runs on `app`.
///
/// # Errors
/// The owner connect failure, or `step`'s error.
pub(crate) async fn as_owner<T, E, F, Fut>(
    app: &Pool,
    owner: Option<&OwnerUrl>,
    step: F,
) -> Result<T, E>
where
    E: From<MigrateError>,
    F: FnOnce(Pool) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let Some(owner) = owner else {
        return step(app.clone()).await;
    };
    let pool = owner.connect().await?;
    let out = step(pool.pool().clone()).await;
    pool.finish().await;
    if out.is_ok() {
        warn_missing_dml(app).await;
    }
    out
}

/// Log the tables and sequences the app login cannot use, with the grant
/// that fixes them. One query; PostgreSQL only. A failed check is logged too.
pub(crate) async fn warn_missing_dml(app: &Pool) -> Vec<String> {
    let Some(sql) = app.dialect().missing_dml_privileges_sql() else {
        return Vec::new();
    };
    let missing: Vec<String> = match crate::sql::raw_query_pool::<(String,)>(sql, vec![], app).await
    {
        Ok(rows) => rows.into_iter().map(|(n,)| n).collect(),
        Err(e) => {
            tracing::warn!(target: "rustango::migrate", error = %e, "could not check the app login's table rights");
            return Vec::new();
        }
    };
    if !missing.is_empty() {
        tracing::warn!(
            target: "rustango::migrate",
            missing = %missing.join(", "),
            "the serving login cannot read or write these; as the owner run \
             `ALTER DEFAULT PRIVILEGES IN SCHEMA <schema> GRANT SELECT, INSERT, UPDATE, DELETE \
             ON TABLES TO <app>` and `... GRANT USAGE ON SEQUENCES TO <app>`, then GRANT on the existing ones"
        );
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "postgres")]
    #[test]
    fn pg_pairs_on_the_database_not_the_host() {
        let app = "postgres://app:APPSECRET@pgbouncer:6432/shop";
        assert!(OwnerUrl::check(app, "postgres://owner:S3CRET@db:5432/shop").is_ok());
        assert!(OwnerUrl::check(app, "postgresql://owner:S3CRET@db/shop").is_ok());
        // `?dbname=` counts, not just the path.
        assert_eq!(
            OwnerUrl::check(app, "postgres://owner:S3CRET@db/other?dbname=x").unwrap_err(),
            MigrateUrlError::OtherDatabase {
                app: "shop".into(),
                migrate: "x".into()
            }
        );
        // No database: PG uses the user's name.
        assert!(matches!(
            OwnerUrl::check(app, "postgres://owner:S3CRET@db"),
            Err(MigrateUrlError::OtherDatabase { .. })
        ));
        for p in ["options=-csearch_path%3Dx", "search_path=x"] {
            let e = OwnerUrl::check(app, &format!("postgres://owner:S3CRET@db/shop?{p}"));
            assert!(matches!(e, Err(MigrateUrlError::Param(_))), "{p}: {e:?}");
        }
        assert!(OwnerUrl::check(app, "postgres://app:APPSECRET@db/shop").is_ok());
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_pairs_on_the_database() {
        let app = "mysql://app:APPSECRET@db/shop";
        assert!(OwnerUrl::check(app, "mysql://owner:S3CRET@db:3307/shop").is_ok());
        assert!(matches!(
            OwnerUrl::check(app, "mysql://owner:S3CRET@db/other"),
            Err(MigrateUrlError::OtherDatabase { .. })
        ));
    }

    #[test]
    fn other_backends_and_sqlite_are_refused() {
        assert_eq!(
            OwnerUrl::check("postgres://a@db/x", "mysql://o:S3CRET@db/x").unwrap_err(),
            MigrateUrlError::OtherBackend {
                app: "postgres",
                migrate: "mysql"
            }
        );
        assert_eq!(
            OwnerUrl::check("sqlite:app.db", "sqlite:app.db").unwrap_err(),
            MigrateUrlError::NoLogins
        );
    }

    /// Neither `Debug` nor any refusal prints a password.
    #[test]
    fn no_password_in_debug_or_errors() {
        let urls = [
            (
                "postgres://app:APPSECRET@db/shop",
                "postgres://o:S3CRET@db/other",
            ),
            (
                "postgres://app:APPSECRET@db/shop",
                "mysql://o:S3CRET@db/shop",
            ),
            (
                "postgres://app:APPSECRET@db/shop",
                "postgres://o:S3CRET@db/shop?search_path=x",
            ),
            (
                "postgres://app:APPSECRET@db/shop",
                "nope://o:S3CRET@db/shop",
            ),
        ];
        for (app, m) in urls {
            if let Err(e) = OwnerUrl::check(app, m) {
                let shown = format!("{e} {:?}", EnvError::MigrateUrl(e.clone()));
                assert!(
                    !shown.contains("S3CRET") && !shown.contains("APPSECRET"),
                    "{shown}"
                );
            }
        }
        #[cfg(feature = "postgres")]
        {
            let ok = OwnerUrl::check(urls[0].0, "postgres://o:S3CRET@db/shop").unwrap();
            let shown = format!("{ok:?}");
            assert!(
                !shown.contains("S3CRET") && shown.contains("db/shop"),
                "{shown}"
            );
        }
    }
}
