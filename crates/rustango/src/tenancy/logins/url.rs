//! A tenant's resolved connection URL: the one place its credentials are read.

use super::{LoginError, TenantLogin};

/// A resolved tenant URL (no secret reference). `Debug` and `Display`
/// mask the password.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TenantUrl(String);

impl TenantUrl {
    /// Refuses a URL whose userinfo a driver could read two ways.
    ///
    /// # Errors
    /// [`LoginError::AmbiguousUrl`].
    pub fn new(url: impl Into<String>) -> Result<Self, LoginError> {
        let url = url.into();
        crate::sql::connect_diagnosis::split_userinfo_exact(&url)
            .map_err(|_| LoginError::AmbiguousUrl)?;
        Ok(Self(url))
    }

    /// The URL's user, decoded; `None` when it names none.
    #[must_use]
    pub fn user(&self) -> Option<String> {
        url_parts(&self.0).user
    }

    /// The database the URL's path names, decoded.
    #[must_use]
    pub fn database(&self) -> Option<String> {
        url_parts(&self.0).database
    }

    pub(crate) fn password(&self) -> Option<String> {
        url_parts(&self.0).password
    }

    /// This URL logging in as `login` with its current password.
    #[cfg_attr(not(test), allow(dead_code))] // filled in by the pools next
    pub(crate) fn with_login(&self, login: &TenantLogin) -> Self {
        use crate::http::url_codec::url_encode;
        let rest = match crate::sql::connect_diagnosis::split_userinfo(&self.0) {
            Some((scheme, _, rest)) => (scheme, rest),
            None => match self.0.split_once("://") {
                Some(parts) => parts,
                None => return self.clone(),
            },
        };
        Self(format!(
            "{}://{}:{}@{}",
            rest.0,
            url_encode(login.name()),
            url_encode(login.current().expose()),
            rest.1
        ))
    }

    /// The text with the password, for the driver only.
    #[cfg_attr(not(test), allow(dead_code))] // read by the pools next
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

/// The user, password and database a server URL names, URL-decoded.
pub(crate) struct UrlParts {
    pub(crate) user: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) database: Option<String>,
}

/// [`UrlParts`] of `url`; empty parts are `None`.
pub(crate) fn url_parts(url: &str) -> UrlParts {
    use crate::http::url_codec::percent_decode_path as decode;
    let (user, password, rest) = match crate::sql::connect_diagnosis::split_userinfo(url) {
        Some((_, userinfo, rest)) => {
            let (user, password) = match userinfo.split_once(':') {
                Some((u, p)) => (u, Some(decode(p))),
                None => (userinfo, None),
            };
            (Some(decode(user)), password, rest)
        }
        None => (None, None, url.split_once("://").map_or(url, |(_, r)| r)),
    };
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    let database = path
        .split_once('/')
        .map(|(_, d)| decode(d))
        .filter(|d| !d.is_empty());
    let some = |s: Option<String>| s.filter(|s| !s.is_empty());
    UrlParts {
        user: some(user),
        password: some(password),
        database,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::signed_cookie::SessionSecret;
    use crate::tenancy::logins::{LoginDeriver, LoginGeneration, LoginScope};

    #[test]
    fn parts_are_decoded_and_the_password_is_masked() {
        let u = TenantUrl::new("postgres://u%40x:p%3Aw@h:5432/acme%2Ddb?sslmode=require").unwrap();
        assert_eq!(u.user().as_deref(), Some("u@x"));
        assert_eq!(u.password().as_deref(), Some("p:w"));
        assert_eq!(u.database().as_deref(), Some("acme-db"));
        assert!(!format!("{u:?} {u}").contains("p%3Aw"));
        let bare = TenantUrl::new("mysql://h/acme").unwrap();
        assert_eq!((bare.user(), bare.password()), (None, None));
        assert!(matches!(
            TenantUrl::new("postgres://u:p@h/db?x=a@b"),
            Err(LoginError::AmbiguousUrl)
        ));
    }

    #[test]
    fn with_login_replaces_or_adds_the_userinfo() {
        let d = LoginDeriver::new(SessionSecret::from_bytes(vec![7; 32]), None);
        let login = d.login_for(
            &LoginScope::schema("app", "acme").unwrap(),
            LoginGeneration::ZERO,
        );
        for raw in ["postgres://old:pw@h/acme", "postgres://h/acme"] {
            let u = TenantUrl::new(raw).unwrap().with_login(&login);
            assert_eq!(u.user().as_deref(), Some(login.name()));
            assert_eq!(u.password().as_deref(), Some(login.current().expose()));
            assert_eq!(u.database().as_deref(), Some("acme"));
            assert!(u.expose().ends_with("@h/acme"), "{}", u.expose());
        }
    }
}
