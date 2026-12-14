//! What a database tenant's pool logs in with: its URL, with the login its
//! [`TenantAuth`] names. The one place pools read tenant credentials.

use crate::core::tenant::BackendKind;
use crate::sql::connect_diagnosis::{classify, ConnectFault};
use crate::sql::sqlx;

use super::auth::{AuthSource, LoginSupport, TenantAuth};
use super::{LoginDeriver, LoginError, LoginGeneration, TenantLogin, TenantUrl, UrlProblem};

/// A database tenant's URL with its login filled in. `Debug` shows no password.
#[derive(Debug, Clone)]
pub(crate) enum PoolLogin {
    /// A SQLite file: isolated by the file system, no login.
    File(String),
    /// A shared or stored login: the URL as the operator wrote it.
    AsStored(TenantUrl),
    /// The tenant's derived login, its current password in `url`.
    Derived { url: TenantUrl, login: TenantLogin },
}

impl PoolLogin {
    /// `slug`'s resolved `url`, parsed once. `deriver` is called only for a
    /// derived login, so a fleet of shared logins never reads the secret.
    ///
    /// # Errors
    /// [`LoginError::BadUrl`] for a URL [`TenantUrl::new`] refuses, the
    /// refusals of [`TenantAuth::parse`], or the deriver's error.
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
        let url = TenantUrl::new(url)?;
        // `TenantDatabase.login_name` is not read here: a stored login and a
        // shared one both log in as written; `check` and adopt tell them apart.
        let source = AuthSource::Database {
            url: &url,
            from_template,
            stored_login: None,
            backend: dialect.kind(),
        };
        match TenantAuth::parse(slug, source, support, deriver, generation)? {
            TenantAuth::Derived(scope) => {
                let login = deriver()?.login_for(&scope, generation);
                Ok(Self::Derived {
                    url: url.with_login(&login),
                    login,
                })
            }
            TenantAuth::Shared { .. } | TenantAuth::Stored { .. } => Ok(Self::AsStored(url)),
            TenantAuth::Schema(_) | TenantAuth::Registry | TenantAuth::File => {
                unreachable!("a server URL parses to a derived, stored or shared login")
            }
        }
    }

    /// The URL to open, with its current password. For the driver only.
    pub(crate) fn url(&self) -> &str {
        match self {
            Self::File(url) => url,
            Self::AsStored(url) | Self::Derived { url, .. } => url.expose(),
        }
    }

    /// The URL on the previous secret's password, while one is set.
    pub(crate) fn on_previous(&self) -> Option<TenantUrl> {
        let Self::Derived { url, login } = self else {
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

    /// A refused connect as a derived login, typed: the running app has no
    /// admin, so a login that is missing or on another password is
    /// [`LoginError::NotEnsured`]. `None` for any other login or failure.
    pub(crate) fn refused(&self, slug: &str, e: &sqlx::Error) -> Option<LoginError> {
        let Self::Derived { login, .. } = self else {
            return None;
        };
        match classify("", e) {
            ConnectFault::AuthFailed => Some(LoginError::NotEnsured {
                slug: slug.to_owned(),
            }),
            ConnectFault::LoginNotAllowed => Some(LoginError::LoginRefused {
                login: login.login().name().clone(),
            }),
            _ => None,
        }
    }
}

/// The server refused the password (PG 28P01, MySQL 1045), as after a
/// secret change. Not PG 28000: pg_hba or NOLOGIN, which no password fixes.
pub(crate) fn wrong_password(e: &sqlx::Error) -> bool {
    classify("", e) == ConnectFault::AuthFailed
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;
