//! What a database tenant's pool logs in with: its URL, with the login its
//! [`TenantAuth`] names. The one place tenant credentials are read, and
//! [`PoolLogin::connect`] the one place a refused login is retried and typed.

use crate::core::tenant::BackendKind;
use crate::sql::connect_diagnosis::{classify, ConnectDiagnosis, ConnectFault};
use crate::sql::server::TENANT_LOGIN_PREFIX;
use crate::sql::{sqlx, PoolError};
use crate::tenancy::error::TenancyError;

use super::auth::{AuthSource, LoginSupport, TenantAuth};
use super::url::url_parts;
use super::{
    LoginDeriver, LoginError, LoginGeneration, LoginScope, OwnLogin, TenantLogin, TenantUrl,
    UrlProblem,
};
use crate::sql::connect_diagnosis::query_pairs;

/// A database tenant's URL with its login filled in. `Debug` shows no password.
#[derive(Debug, Clone)]
pub(crate) enum PoolLogin {
    /// A SQLite file: isolated by the file system, no login.
    File(String),
    /// A shared or stored login: the URL exactly as the operator wrote it.
    AsStored(StoredUrl),
    /// The tenant's derived login, its current password in `url`.
    Derived {
        url: TenantUrl,
        login: TenantLogin,
        scope: LoginScope,
    },
}

/// A shared or stored tenant URL, kept as written (sockets and query hosts
/// included). `Debug` and `Display` mask the password.
#[derive(Clone)]
pub(crate) struct StoredUrl(String);

impl std::fmt::Debug for StoredUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StoredUrl")
            .field(&crate::sql::connect_diagnosis::redact(&self.0))
            .finish()
    }
}

impl std::fmt::Display for StoredUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::sql::connect_diagnosis::redact(&self.0))
    }
}

/// A failed connect whose server refusal [`PoolLogin::connect`] can read.
pub(crate) trait ConnectFailure {
    fn fault(&self) -> Option<ConnectFault>;
}

impl ConnectFailure for sqlx::Error {
    fn fault(&self) -> Option<ConnectFault> {
        Some(classify("", self))
    }
}

impl ConnectFailure for ConnectDiagnosis {
    fn fault(&self) -> Option<ConnectFault> {
        Some(self.fault)
    }
}

impl ConnectFailure for PoolError {
    fn fault(&self) -> Option<ConnectFault> {
        match self {
            PoolError::Connect(d) => Some(d.fault),
            _ => None,
        }
    }
}

impl ConnectFailure for TenancyError {
    fn fault(&self) -> Option<ConnectFault> {
        match self {
            TenancyError::Driver(e) => e.fault(),
            _ => None,
        }
    }
}

/// Why [`PoolLogin::connect`] failed.
#[derive(Debug)]
pub(crate) enum ConnectError<E> {
    /// The server refused the tenant's derived login.
    Login(LoginError),
    /// Opening failed otherwise; the caller's own error.
    Open(E),
}

impl<E: std::fmt::Display> std::fmt::Display for ConnectError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Login(e) => e.fmt(f),
            Self::Open(e) => e.fmt(f),
        }
    }
}

impl From<ConnectError<TenancyError>> for TenancyError {
    fn from(e: ConnectError<TenancyError>) -> Self {
        match e {
            ConnectError::Login(l) => l.into(),
            ConnectError::Open(e) => e,
        }
    }
}

impl PoolLogin {
    /// `slug`'s resolved `url`, parsed once. `deriver` is called only for a
    /// derived login, so a fleet of shared logins never reads the secret.
    /// A URL that would log in as a derived login must be a strict
    /// [`TenantUrl`]; any other is kept exactly as written.
    ///
    /// # Errors
    /// [`LoginError::BadUrl`] for a derived login's URL [`TenantUrl::new`]
    /// refuses, the refusals of [`TenantAuth::parse`], or the deriver's error.
    pub(crate) fn resolve<'d>(
        slug: &str,
        url: String,
        from_template: bool,
        generation: LoginGeneration,
        deriver: &dyn Fn() -> Result<&'d LoginDeriver, LoginError>,
    ) -> Result<Self, LoginError> {
        let Some(dialect) = BackendKind::of_url(&url).map(BackendKind::dialect) else {
            return Err(UrlProblem::NotAServer.into());
        };
        let support = LoginSupport::of(dialect);
        if support == LoginSupport::FileOnly {
            return Ok(Self::File(url));
        }
        let strict = match TenantUrl::new(url.clone()) {
            Ok(strict) => strict,
            Err(e) if may_be_derived(&url, from_template) => return Err(e),
            Err(_) => return Ok(Self::AsStored(StoredUrl(url))),
        };
        // Stored and shared logins both log in as written, so the record is
        // not read here; [`Self::check_record`] holds a derived login to it.
        let source = AuthSource::Database {
            url: &strict,
            from_template,
            stored_login: None,
            backend: dialect.kind(),
        };
        match TenantAuth::parse(slug, source, support, deriver, generation)? {
            TenantAuth::Derived(scope) => {
                let login = deriver()?.login_for(&scope, generation);
                Ok(Self::Derived {
                    url: strict.with_login(&login),
                    login,
                    scope,
                })
            }
            TenantAuth::Shared { .. } | TenantAuth::Stored { .. } => {
                Ok(Self::AsStored(StoredUrl(url)))
            }
            TenantAuth::Schema(_) | TenantAuth::Registry | TenantAuth::File => {
                unreachable!("a server URL parses to a derived, stored or shared login")
            }
        }
    }

    /// A derived login must be the one `TenantDatabase.login_name` records,
    /// when a record names one: another means an unfinished adopt.
    ///
    /// # Errors
    /// [`LoginError::RecordMismatch`].
    pub(crate) fn check_record(
        &self,
        slug: &str,
        recorded: Option<&str>,
    ) -> Result<(), LoginError> {
        let (Self::Derived { login, .. }, Some(recorded)) = (self, recorded) else {
            return Ok(());
        };
        if recorded == login.name() {
            return Ok(());
        }
        Err(LoginError::RecordMismatch {
            slug: slug.to_owned(),
            login: login.login().name().clone(),
            recorded: recorded.to_owned(),
        })
    }

    /// How the tenant logs in, for its login service: `Shared` for any
    /// login it does not derive, which is never dropped or re-owned.
    pub(crate) fn auth(&self) -> TenantAuth {
        match self {
            Self::File(_) => TenantAuth::File,
            Self::AsStored(_) => TenantAuth::Shared { user: None },
            Self::Derived { scope, .. } => TenantAuth::Derived(scope.clone()),
        }
    }

    /// The derived login, which [`super::LoginAdmin::drop`] may drop.
    pub(crate) fn own_login(&self) -> Option<OwnLogin> {
        match self {
            Self::Derived { login, .. } => Some(OwnLogin::derived(login)),
            _ => None,
        }
    }

    /// Whether the URL logs in as the tenant's derived login.
    pub(crate) fn is_derived(&self) -> bool {
        matches!(self, Self::Derived { .. })
    }

    /// The URL to open, with its current password. For the driver only.
    pub(crate) fn url(&self) -> &str {
        match self {
            Self::File(url) | Self::AsStored(StoredUrl(url)) => url,
            Self::Derived { url, .. } => url.expose(),
        }
    }

    /// The URL on the previous secret's password, while one is set.
    pub(crate) fn on_previous(&self) -> Option<TenantUrl> {
        let Self::Derived { url, login, .. } = self else {
            return None;
        };
        let previous = login.previous()?;
        Some(url.with_userinfo(login.name(), Some(previous.expose())))
    }

    /// Logs in with a derived password while a previous secret is set, so
    /// its pool expires and a rotation reaches it.
    pub(crate) fn rotating(&self) -> bool {
        matches!(self, Self::Derived { login, .. } if login.previous().is_some())
    }

    /// Run `open` on the current URL; when the server refuses the password
    /// (PG 28P01, MySQL 1045), on the previous secret's. A derived login the
    /// server still refuses is typed by [`Self::refused`].
    ///
    /// # Errors
    /// [`ConnectError::Login`] for a refused derived login, else `open`'s.
    pub(crate) async fn connect<T, E, F, Fut>(
        &self,
        slug: &str,
        mut open: F,
    ) -> Result<T, ConnectError<E>>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
        E: ConnectFailure,
    {
        let err = match open(self.url().to_owned()).await {
            Ok(done) => return Ok(done),
            Err(e) => e,
        };
        let fault = err.fault();
        if wrong_password(&err) {
            if let Some(previous) = self.on_previous() {
                if let Ok(done) = open(previous.expose().to_owned()).await {
                    tracing::info!(
                        target: "rustango::tenancy::pools",
                        slug,
                        "tenant login refused the current secret; logged in on the previous one",
                    );
                    return Ok(done);
                }
            }
        }
        match fault.and_then(|f| self.refused(slug, f)) {
            Some(refused) => Err(ConnectError::Login(refused)),
            None => Err(ConnectError::Open(err)),
        }
    }

    /// The URL that logs in now: the current one, or mid-rotation the
    /// previous secret's. For tools that hand a URL on (`pg_dump`).
    #[cfg(feature = "postgres")]
    ///
    /// # Errors
    /// A refused derived login, typed; any other connect failure as its
    /// diagnosis, which names no password.
    pub(crate) async fn live_url(
        &self,
        slug: &str,
        timeout: std::time::Duration,
    ) -> Result<String, TenancyError> {
        let probe = |url: String| async move {
            crate::sql::Pool::connect_with_timeout(&url, timeout)
                .await?
                .close()
                .await;
            Ok::<_, PoolError>(url)
        };
        self.connect(slug, probe).await.map_err(|e| match e {
            ConnectError::Login(l) => l.into(),
            ConnectError::Open(e) => TenancyError::Validation(e.to_string()),
        })
    }

    /// A refused connect as a derived login, typed: the running app has no
    /// admin, so a login that is missing, on another password or (MySQL
    /// 1044) without rights on its database is [`LoginError::NotEnsured`].
    /// `None` for any other login or failure.
    pub(crate) fn refused(&self, slug: &str, fault: ConnectFault) -> Option<LoginError> {
        let Self::Derived { url, login, .. } = self else {
            return None;
        };
        let not_ensured = || LoginError::NotEnsured {
            slug: slug.to_owned(),
        };
        match fault {
            // MySQL answers 1044 alike for a missing database and one the
            // login has no rights on; a derived login's database is its own.
            ConnectFault::NoSuchDatabase
                if BackendKind::of_url(url.expose()) == Some(BackendKind::MySql) =>
            {
                Some(not_ensured())
            }
            fault => refused_login(login, fault, not_ensured),
        }
    }
}

/// A connect refused to `login`, typed: `auth_failed` for a refused password
/// (what that means depends on who set the login up), [`LoginError::LoginRefused`]
/// when the server refuses the login itself. `None` for any other fault.
pub(crate) fn refused_login(
    login: &TenantLogin,
    fault: ConnectFault,
    auth_failed: impl FnOnce() -> LoginError,
) -> Option<LoginError> {
    match fault {
        ConnectFault::AuthFailed => Some(auth_failed()),
        // PG under trust/peer reports a missing role as 28000 too.
        ConnectFault::LoginNotAllowed => Some(LoginError::LoginRefused {
            login: login.login().name().clone(),
        }),
        _ => None,
    }
}

/// `url` may log in as a derived login: it names an `rgo_t_` user (in the
/// userinfo or the query), or comes from a template naming none.
fn may_be_derived(url: &str, from_template: bool) -> bool {
    let named = url_parts(url)
        .user
        .map_or(from_template, |u| u.starts_with(TENANT_LOGIN_PREFIX));
    let query = url.split_once('?').map_or("", |(_, q)| q);
    let query = query.split('#').next().unwrap_or(query);
    named
        || query_pairs(query).any(|(key, chunk)| {
            let value = chunk.split_once('=').map_or("", |(_, v)| v);
            key == "user"
                && crate::http::url_codec::url_decode(value).starts_with(TENANT_LOGIN_PREFIX)
        })
}

/// The server refused the password (PG 28P01, MySQL 1045), as after a
/// secret change. Not PG 28000: pg_hba or NOLOGIN, which no password fixes.
pub(crate) fn wrong_password(e: &impl ConnectFailure) -> bool {
    e.fault() == Some(ConnectFault::AuthFailed)
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;
