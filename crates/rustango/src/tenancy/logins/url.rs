//! A tenant's resolved connection URL: the one place its credentials are read.

use crate::core::tenant::BackendKind;
use crate::http::url_codec::{percent_decode_path as decode, url_encode};
use crate::sql::server::ServerHost;

use super::{LoginError, TenantLogin};

/// The TLS query keys sqlx reads for Postgres and MySQL: the only ones a
/// URL rewritten for another database keeps.
pub(crate) const TLS_QUERY_KEYS: &[&str] = &[
    "sslmode",
    "ssl-mode",
    "sslrootcert",
    "ssl-root-cert",
    "sslca",
    "ssl-ca",
    "sslcert",
    "ssl-cert",
    "sslkey",
    "ssl-key",
];

/// Query keys sqlx 0.9 lets override the URL's login, database or server.
const ROUTING_QUERY_KEYS: &[&str] = &[
    "user", "password", "dbname", "host", "hostaddr", "port", "socket",
];

/// Each `key=value` chunk of `query` with its decoded key.
pub(crate) fn query_pairs(query: &str) -> impl Iterator<Item = (String, &str)> {
    query.split('&').filter(|c| !c.is_empty()).map(|chunk| {
        let key = chunk.split_once('=').map_or(chunk, |(k, _)| k);
        (crate::http::url_codec::url_decode(key), chunk)
    })
}

/// Why a URL is not a usable tenant URL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum UrlProblem {
    #[error(
        "it has an `@` after a `?` or `#`, so its login is ambiguous: percent-encode `@`, `?` \
         and `#` in the password and query (`%40`, `%3F`, `%23`)"
    )]
    Ambiguous,
    #[error("it is not a postgres:// or mysql:// URL: resolve a secret reference first")]
    NotAServer,
    #[error("it names no host: put `scheme://host/database`")]
    NoHost,
    #[error("its query sets `{key}`, which overrides its login, database or server: drop it")]
    RoutingKey { key: String },
}

/// A resolved server URL for one tenant: `scheme://[userinfo@]host/db`.
/// `Debug` and `Display` mask the password.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TenantUrl(String);

/// The pieces of a URL [`TenantUrl::new`] accepted, split once, exactly.
struct Parts<'a> {
    scheme: &'a str,
    userinfo: Option<&'a str>,
    host: &'a str,
    /// The path without its `/`.
    path: Option<&'a str>,
    /// `?…` / `#…`, as written.
    tail: &'a str,
}

fn split(url: &str) -> Result<Parts<'_>, UrlProblem> {
    let (scheme, userinfo, rest) = match crate::sql::connect_diagnosis::split_userinfo_exact(url)
        .map_err(|_| UrlProblem::Ambiguous)?
    {
        Some((scheme, userinfo, rest)) => (scheme, Some(userinfo), rest),
        None => {
            let (scheme, rest) = url.split_once("://").ok_or(UrlProblem::NotAServer)?;
            (scheme, None, rest)
        }
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, after) = rest.split_at(end);
    let (path, tail) = match after.strip_prefix('/') {
        Some(p) => {
            let q = p.find(['?', '#']).unwrap_or(p.len());
            (Some(&p[..q]), &p[q..])
        }
        None => (None, after),
    };
    Ok(Parts {
        scheme,
        userinfo,
        host,
        path,
        tail,
    })
}

impl TenantUrl {
    /// Refuses anything but `postgres://` / `mysql://` with a host, a
    /// userinfo a driver could read two ways, and a query that re-routes it.
    ///
    /// # Errors
    /// [`LoginError::BadUrl`].
    pub fn new(url: impl Into<String>) -> Result<Self, LoginError> {
        let url = url.into();
        if !matches!(
            BackendKind::of_url(&url),
            Some(BackendKind::Postgres | BackendKind::MySql)
        ) {
            return Err(UrlProblem::NotAServer.into());
        }
        let parts = split(&url)?;
        if parts.host.is_empty() {
            return Err(UrlProblem::NoHost.into());
        }
        let query = parts.tail.split('#').next().unwrap_or("");
        if let Some((key, _)) = query_pairs(query.trim_start_matches('?'))
            .find(|(k, _)| ROUTING_QUERY_KEYS.contains(&k.as_str()))
        {
            return Err(UrlProblem::RoutingKey { key }.into());
        }
        Ok(Self(url))
    }

    fn parts(&self) -> Parts<'_> {
        split(&self.0).expect("checked by new")
    }

    /// The URL's user, decoded; `None` when it names none.
    #[must_use]
    pub fn user(&self) -> Option<String> {
        let userinfo = self.parts().userinfo?;
        Some(decode(
            userinfo.split_once(':').map_or(userinfo, |(u, _)| u),
        ))
        .filter(|u| !u.is_empty())
    }

    /// The database the URL's path names, decoded.
    #[must_use]
    pub fn database(&self) -> Option<String> {
        self.parts().path.map(decode).filter(|d| !d.is_empty())
    }

    pub(crate) fn password(&self) -> Option<String> {
        let (_, pw) = self.parts().userinfo?.split_once(':')?;
        Some(decode(pw)).filter(|p| !p.is_empty())
    }

    /// The server it connects to; `None` when the driver cannot read it.
    #[must_use]
    pub fn server(&self) -> Option<ServerHost> {
        ServerHost::of_url(&self.0)
    }

    /// A URL on `admin_url`'s server naming `db` and no user. Only its TLS
    /// query keys carry over: any other could re-route the login.
    ///
    /// # Errors
    /// [`LoginError::BadUrl`] when `admin_url` names no host.
    pub(crate) fn on_server(admin_url: &str, db: &str) -> Result<Self, LoginError> {
        // Lenient: the admin's userinfo is dropped, only its host is kept.
        let (scheme, rest) = match crate::sql::connect_diagnosis::split_userinfo(admin_url) {
            Some((scheme, _, rest)) => (scheme, rest),
            None => admin_url.split_once("://").ok_or(UrlProblem::NotAServer)?,
        };
        let (path, query) = match rest.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (rest, None),
        };
        let host = path.split(['/', '#']).next().unwrap_or(path);
        if host.is_empty() {
            return Err(UrlProblem::NoHost.into());
        }
        Self::new(format!(
            "{scheme}://{host}/{}{}",
            url_encode(db),
            tls_query_suffix(query)
        ))
    }

    /// This URL logging in as `user` with `password`.
    #[must_use]
    pub fn with_userinfo(&self, user: &str, password: Option<&str>) -> Self {
        let p = self.parts();
        let userinfo = match password {
            Some(pw) => format!("{}:{}", url_encode(user), url_encode(pw)),
            None => url_encode(user),
        };
        Self(format!(
            "{}://{userinfo}@{}{}{}",
            p.scheme,
            p.host,
            p.path.map_or_else(String::new, |d| format!("/{d}")),
            p.tail
        ))
    }

    /// This URL as `Org.database_url` keeps it for derived login `user`: no
    /// password, which every pod derives, so a secret rotation never strands it.
    #[must_use]
    pub(crate) fn stored_for(&self, user: &str) -> Self {
        self.with_userinfo(user, None)
    }

    /// This URL on database `db`.
    #[must_use]
    pub fn with_database(&self, db: &str) -> Self {
        let p = self.parts();
        let userinfo = p.userinfo.map_or_else(String::new, |u| format!("{u}@"));
        Self(format!(
            "{}://{userinfo}{}/{}{}",
            p.scheme,
            p.host,
            url_encode(db),
            p.tail
        ))
    }

    /// This URL logging in as `login` with its current password.
    #[must_use]
    pub fn with_login(&self, login: &TenantLogin) -> Self {
        self.with_userinfo(login.name(), Some(login.current().expose()))
    }

    /// The text with the password, for the driver only.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for TenantUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TenantUrl")
            .field(&crate::sql::connect_diagnosis::redact(&self.0))
            .finish()
    }
}

impl std::fmt::Display for TenantUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::sql::connect_diagnosis::redact(&self.0))
    }
}

/// `?<tls keys>` from `query`, or empty. Only TLS keys carry over: sqlx
/// lets `dbname`/`host`/`user` in the query override the URL, so keeping
/// them could point at the registry.
pub(crate) fn tls_query_suffix(query: Option<&str>) -> String {
    let tls: Vec<&str> = query_pairs(query.unwrap_or(""))
        .filter(|(key, _)| TLS_QUERY_KEYS.contains(&key.as_str()))
        .map(|(_, chunk)| chunk)
        .collect();
    if tls.is_empty() {
        String::new()
    } else {
        format!("?{}", tls.join("&"))
    }
}

/// The user and database an admin URL names, URL-decoded.
pub(crate) struct UrlParts {
    pub(crate) user: Option<String>,
    pub(crate) database: Option<String>,
}

/// [`UrlParts`] of an admin URL, read leniently; empty parts are `None`.
/// Tenant URLs go through [`TenantUrl`].
pub(crate) fn url_parts(url: &str) -> UrlParts {
    let (user, rest) = match crate::sql::connect_diagnosis::split_userinfo(url) {
        Some((_, userinfo, rest)) => {
            let user = userinfo.split_once(':').map_or(userinfo, |(u, _)| u);
            (Some(decode(user)), rest)
        }
        None => (None, url.split_once("://").map_or(url, |(_, r)| r)),
    };
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    let database = path
        .split_once('/')
        .map(|(_, d)| decode(d))
        .filter(|d| !d.is_empty());
    let some = |s: Option<String>| s.filter(|s| !s.is_empty());
    UrlParts {
        user: some(user),
        database,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::signed_cookie::SessionSecret;
    use crate::tenancy::logins::{LoginDeriver, LoginGeneration, LoginScope};

    fn problem(url: &str) -> UrlProblem {
        match TenantUrl::new(url) {
            Err(LoginError::BadUrl(p)) => p,
            other => panic!("{url}: {other:?}"),
        }
    }

    #[test]
    fn parts_are_decoded_and_the_password_is_masked() {
        let u = TenantUrl::new("postgres://u%40x:p%3Aw@h:5432/acme%2Ddb?sslmode=require").unwrap();
        assert_eq!(u.user().as_deref(), Some("u@x"));
        assert_eq!(u.password().as_deref(), Some("p:w"));
        assert_eq!(u.database().as_deref(), Some("acme-db"));
        assert!(!format!("{u:?} {u}").contains("p%3Aw"));
        let bare = TenantUrl::new("mysql://h/acme").unwrap();
        assert_eq!((bare.user(), bare.password()), (None, None));
        assert_eq!(problem("postgres://u:p@h/db?x=a@b"), UrlProblem::Ambiguous);
    }

    /// A tenant URL is built on the admin's host only; a socket admin URL has none.
    #[test]
    fn on_server_keeps_the_host_and_tls_only() {
        let u = TenantUrl::on_server(
            "postgres://admin:pw@db:5433/postgres?sslmode=require",
            "acme",
        )
        .unwrap();
        assert_eq!(u.expose(), "postgres://db:5433/acme?sslmode=require");
        for admin in [
            "postgres://admin:pw@/postgres?host=/tmp",
            "postgres:///postgres",
        ] {
            assert!(
                matches!(
                    TenantUrl::on_server(admin, "acme"),
                    Err(LoginError::BadUrl(UrlProblem::NoHost))
                ),
                "{admin}"
            );
        }
    }

    /// sqlx reads these from the query over the URL's own login and path.
    #[test]
    fn a_query_that_reroutes_the_login_is_refused() {
        for key in ["user", "password", "dbname", "host", "hostaddr", "port"] {
            let url = format!("postgres://h/acme?sslmode=disable&{key}=x");
            assert_eq!(
                problem(&url),
                UrlProblem::RoutingKey { key: key.into() },
                "{url}"
            );
        }
        assert_eq!(
            problem("mysql://h/acme?socket=/tmp/other.sock"),
            UrlProblem::RoutingKey {
                key: "socket".into()
            }
        );
        assert_eq!(
            problem("postgres://h/acme?%75ser=rgo_t_x"),
            UrlProblem::RoutingKey { key: "user".into() }
        );
        assert!(TenantUrl::new("postgres://h/acme?sslmode=require&application_name=a").is_ok());
    }

    #[test]
    fn only_a_server_url_with_a_host_is_a_tenant_url() {
        for url in ["env://TENANT_URL", "sqlite://a.db", "acme", "postgres:acme"] {
            assert_eq!(problem(url), UrlProblem::NotAServer, "{url}");
        }
        assert_eq!(problem("postgres:///acme"), UrlProblem::NoHost);
        assert_eq!(problem("mysql://u:p@/acme"), UrlProblem::NoHost);
    }

    #[test]
    fn with_login_replaces_or_adds_the_userinfo() {
        let d = LoginDeriver::new(SessionSecret::from_bytes(vec![7; 32]), None);
        let login = d.login_for(
            &LoginScope::schema("app", "acme").unwrap(),
            LoginGeneration::ZERO,
        );
        for raw in [
            "postgres://old:pw@h/acme?sslmode=require",
            "postgres://h/acme?sslmode=require",
        ] {
            let u = TenantUrl::new(raw).unwrap().with_login(&login);
            assert_eq!(u.user().as_deref(), Some(login.name()));
            assert_eq!(u.password().as_deref(), Some(login.current().expose()));
            assert_eq!(u.database().as_deref(), Some("acme"));
            assert!(
                u.expose().ends_with("@h/acme?sslmode=require"),
                "{}",
                u.expose()
            );
        }
        let moved = TenantUrl::new("mysql://u:p@h:3306?ssl-mode=required")
            .unwrap()
            .with_database("beta db");
        assert_eq!(
            moved.expose(),
            "mysql://u:p@h:3306/beta%20db?ssl-mode=required"
        );
        assert_eq!(moved.database().as_deref(), Some("beta db"));
    }
}
