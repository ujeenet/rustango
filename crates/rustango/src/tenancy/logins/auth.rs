//! How one tenant logs in, parsed once from its org, the config and its URL.

use crate::sql::server::{DbIdent, LoginName, TENANT_LOGIN_PREFIX};
use crate::sql::DialectKind;

use super::{LoginDeriver, LoginError, LoginGeneration, LoginScope, TenantUrl, UrlProblem};

/// A tenant's login. Pools, `check` and adopt match on this; nothing
/// else compares user names.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(not(test), allow(dead_code))] // matched by the pools next
pub(crate) enum TenantAuth {
    /// Schema mode with `schema_tenant_roles` on.
    Schema(LoginScope),
    /// Schema mode with roles off: the registry login.
    Registry,
    /// The URL user is this tenant's derived login, or a template names none.
    Derived(LoginScope),
    /// A pre-0.96 `--server` tenant: its random password is in the URL.
    #[non_exhaustive]
    Stored { login: LoginName },
    /// Any other login: the operator's choice, left as it is. `None` when
    /// the URL names no user.
    #[non_exhaustive]
    Shared { user: Option<String> },
    /// A SQLite file.
    File,
}

/// Whether the backend has logins at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(not(test), allow(dead_code))] // picked by the login service next
pub(crate) enum LoginSupport {
    Logins,
    /// SQLite: a file per tenant, isolated by the file system.
    FileOnly,
}

/// What a tenant's login is parsed from.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))] // built by the pools next
pub(crate) enum AuthSource<'a> {
    Schema {
        database: &'a str,
        schema: &'a str,
        roles: bool,
    },
    Database {
        url: &'a TenantUrl,
        /// The URL came from `url_template`, not the org row.
        from_template: bool,
        /// `TenantDatabase.login_name`, for a tenant made with `--server`.
        stored_login: Option<&'a LoginName>,
        /// Which system databases [`DbIdent`] refuses.
        backend: DialectKind,
    },
}

impl TenantAuth {
    /// Parse `slug`'s login. Refuses a URL that logs in as another
    /// tenant's login, or as its own with a password not derived for it.
    ///
    /// # Errors
    /// [`LoginError::ForeignLogin`], [`LoginError::WrongPassword`], or
    /// [`LoginError::Name`] for a URL naming no usable database.
    #[cfg_attr(not(test), allow(dead_code))] // called by the pools next
    pub(crate) fn parse(
        slug: &str,
        source: AuthSource<'_>,
        support: LoginSupport,
        deriver: &LoginDeriver,
        generation: LoginGeneration,
    ) -> Result<Self, LoginError> {
        if support == LoginSupport::FileOnly {
            return Ok(Self::File);
        }
        let (url, from_template, stored_login, backend) = match source {
            AuthSource::Schema { roles: false, .. } => return Ok(Self::Registry),
            AuthSource::Schema {
                database, schema, ..
            } => return Ok(Self::Schema(LoginScope::schema(database, schema)?)),
            AuthSource::Database {
                url,
                from_template,
                stored_login,
                backend,
            } => (url, from_template, stored_login, backend),
        };
        let scope = || -> Result<LoginScope, LoginError> {
            let name = url.database().unwrap_or_default();
            let server = url.server().ok_or(UrlProblem::NoHost)?;
            Ok(LoginScope::database(server, DbIdent::new(&name, backend)?))
        };
        let Some(user) = url.user() else {
            return Ok(if from_template {
                Self::Derived(scope()?)
            } else {
                Self::Shared { user: None }
            });
        };
        if user.starts_with(TENANT_LOGIN_PREFIX) {
            let scope = scope()?;
            let own = deriver.login_for(&scope, generation);
            if user != own.name() {
                return Err(LoginError::ForeignLogin {
                    slug: slug.to_owned(),
                    login: user,
                });
            }
            if url.password().is_some_and(|p| !own.accepts(&p)) {
                return Err(LoginError::WrongPassword {
                    slug: slug.to_owned(),
                    login: own.login().name().clone(),
                });
            }
            return Ok(Self::Derived(scope));
        }
        if let Some(login) = stored_login.filter(|l| l.as_str() == user) {
            return Ok(Self::Stored {
                login: login.clone(),
            });
        }
        Ok(Self::Shared { user: Some(user) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::signed_cookie::SessionSecret;
    use crate::sql::server::ServerHost;

    fn deriver() -> LoginDeriver {
        LoginDeriver::new(
            SessionSecret::from_bytes(vec![7; 32]),
            Some(SessionSecret::from_bytes(vec![8; 32])),
        )
    }

    fn on_h(db: &str) -> LoginScope {
        LoginScope::database(
            ServerHost::new("h", 5432).unwrap(),
            DbIdent::new(db, DialectKind::Postgres).unwrap(),
        )
    }

    fn acme() -> LoginScope {
        on_h("acme")
    }

    fn parse(
        url: &str,
        from_template: bool,
        stored: Option<&str>,
    ) -> Result<TenantAuth, LoginError> {
        let url = TenantUrl::new(url).unwrap();
        let stored = stored.map(|s| LoginName::new(s).unwrap());
        TenantAuth::parse(
            "acme",
            AuthSource::Database {
                url: &url,
                from_template,
                stored_login: stored.as_ref(),
                backend: DialectKind::Postgres,
            },
            LoginSupport::Logins,
            &deriver(),
            LoginGeneration::ZERO,
        )
    }

    #[test]
    fn parse_table() {
        let own = deriver().login_for(&acme(), LoginGeneration::ZERO);
        let (name, pw) = (own.name(), own.current().expose());
        let prev = own.previous().unwrap().expose();
        let derived = TenantAuth::Derived(acme());
        // Template without userinfo, own login with no / current / previous password.
        assert_eq!(parse("postgres://h/acme", true, None).unwrap(), derived);
        assert_eq!(
            parse(&format!("postgres://{name}@h/acme"), false, None).unwrap(),
            derived
        );
        assert_eq!(
            parse(&format!("postgres://{name}:{pw}@h/acme"), false, None).unwrap(),
            derived
        );
        assert_eq!(
            parse(&format!("postgres://{name}:{prev}@h/acme"), false, None).unwrap(),
            derived
        );
        assert!(matches!(
            parse(&format!("postgres://{name}:guess@h/acme"), false, None),
            Err(LoginError::WrongPassword { .. })
        ));
        // Another tenant's derived login, or any `rgo_t_` name, is never used.
        let other = deriver().login_for(&on_h("beta"), LoginGeneration::ZERO);
        // The same database name on another server is another tenant's login.
        let elsewhere = deriver().login_for(
            &LoginScope::database(
                ServerHost::new("h2", 5432).unwrap(),
                DbIdent::new("acme", DialectKind::Postgres).unwrap(),
            ),
            LoginGeneration::ZERO,
        );
        for user in [other.name(), elsewhere.name(), "rgo_t_x"] {
            assert!(matches!(
                parse(&format!("postgres://{user}:p@h/acme"), false, None),
                Err(LoginError::ForeignLogin { .. })
            ));
        }
        assert_eq!(
            parse("postgres://acme:rand@h/acme", false, Some("acme")).unwrap(),
            TenantAuth::Stored {
                login: LoginName::new("acme").unwrap()
            }
        );
        assert_eq!(
            parse("postgres://app:pw@h/acme", false, Some("acme")).unwrap(),
            TenantAuth::Shared {
                user: Some("app".into())
            }
        );
        assert_eq!(
            parse("postgres://app:pw@h/acme", true, None).unwrap(),
            TenantAuth::Shared {
                user: Some("app".into())
            }
        );
        assert_eq!(
            parse("postgres://h/acme", false, None).unwrap(),
            TenantAuth::Shared { user: None }
        );
        assert!(matches!(
            parse("postgres://h/postgres", true, None),
            Err(LoginError::Name(_))
        ));
    }

    #[test]
    fn schema_mode_and_files() {
        let d = deriver();
        let schema = |roles| AuthSource::Schema {
            database: "app",
            schema: "acme",
            roles,
        };
        let p = |source, support| {
            TenantAuth::parse("acme", source, support, &d, LoginGeneration::ZERO).unwrap()
        };
        assert_eq!(
            p(schema(true), LoginSupport::Logins),
            TenantAuth::Schema(LoginScope::schema("app", "acme").unwrap())
        );
        assert_eq!(p(schema(false), LoginSupport::Logins), TenantAuth::Registry);
        assert_eq!(p(schema(true), LoginSupport::FileOnly), TenantAuth::File);
    }
}
