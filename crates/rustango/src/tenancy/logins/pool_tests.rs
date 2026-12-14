use super::*;
use crate::auth::signed_cookie::SessionSecret;
use crate::sql::server::{DbIdent, ServerHost};
use crate::sql::DialectKind;
use crate::tenancy::logins::{LoginScope, SecretError};

fn deriver(previous: bool) -> LoginDeriver {
    LoginDeriver::new(
        SessionSecret::from_bytes(vec![7; 32]),
        previous.then(|| SessionSecret::from_bytes(vec![8; 32])),
    )
}

fn own(d: &LoginDeriver) -> TenantLogin {
    let scope = LoginScope::database(
        ServerHost::new("h", 5432).unwrap(),
        DbIdent::new("acme", DialectKind::Postgres).unwrap(),
    );
    d.login_for(&scope, LoginGeneration::ZERO)
}

fn resolve(url: &str, from_template: bool, d: &LoginDeriver) -> Result<PoolLogin, LoginError> {
    PoolLogin::resolve(
        "acme",
        url.to_owned(),
        from_template,
        LoginGeneration::ZERO,
        &|| Ok(d),
    )
}

/// Reading the secret here fails the test: only derived logins may.
fn unset() -> Result<&'static LoginDeriver, LoginError> {
    Err(LoginError::Secret(SecretError::Missing))
}

fn resolve_unset(url: &str, from_template: bool) -> Result<PoolLogin, LoginError> {
    PoolLogin::resolve(
        "acme",
        url.to_owned(),
        from_template,
        LoginGeneration::ZERO,
        &unset,
    )
}

#[test]
fn files_and_shared_logins_never_read_the_secret() {
    for url in ["sqlite://./t/acme.db?mode=rwc", "sqlite:file:a?mode=memory"] {
        let PoolLogin::File(got) = resolve_unset(url, true).unwrap() else {
            panic!("{url}")
        };
        assert_eq!(got, url);
    }
    for url in [
        "postgres://app:pw@h/acme?sslmode=require",
        "mysql://app@h:3306/acme",
    ] {
        let login = resolve_unset(url, false).unwrap();
        assert!(matches!(login, PoolLogin::AsStored(_)), "{url}");
        assert_eq!(login.url(), url, "used exactly as stored");
        assert!(login.on_previous().is_none() && !login.rotating());
    }
}

#[test]
fn a_derived_login_gets_its_password_filled_in() {
    let d = deriver(false);
    let me = own(&d);
    for (url, template) in [
        ("postgres://h/acme?sslmode=require", true),
        (&*format!("postgres://{}@h/acme?sslmode=require", me.name()), false),
        (
            &*format!(
                "postgres://{}:{}@h/acme?sslmode=require",
                me.name(),
                me.current().expose()
            ),
            false,
        ),
    ] {
        let login = resolve(url, template, &d).unwrap();
        let PoolLogin::Derived { url: got, .. } = &login else {
            panic!("{url}: {login:?}")
        };
        assert_eq!(got.user().as_deref(), Some(me.name()), "{url}");
        assert_eq!(got.password().as_deref(), Some(me.current().expose()));
        assert!(login.url().ends_with("@h/acme?sslmode=require"));
        assert!(!login.rotating() && login.on_previous().is_none());
        assert!(!format!("{login:?}").contains(me.current().expose()));
    }
    // Without a secret it is typed, never a login with no password.
    assert!(matches!(
        resolve_unset("postgres://h/acme", true),
        Err(LoginError::Secret(_))
    ));
}

#[test]
fn the_previous_secret_is_the_fallback_and_makes_the_pool_expire() {
    let d = deriver(true);
    let me = own(&d);
    let login = resolve("postgres://h/acme", true, &d).unwrap();
    assert!(login.rotating());
    let previous = login.on_previous().expect("previous secret set");
    assert_eq!(previous.user().as_deref(), Some(me.name()));
    assert_eq!(
        previous.password().as_deref(),
        Some(me.previous().unwrap().expose())
    );
    assert_ne!(previous.expose(), login.url());
}

#[test]
fn urls_a_pool_may_not_open_are_refused() {
    let d = deriver(false);
    for (url, why) in [
        ("env://TENANT_URL", "a reference left unresolved"),
        ("postgres://app:pw@h/acme?user=rgo_t_x", "a re-routed login"),
        ("postgres:///acme", "no host"),
    ] {
        assert!(
            matches!(resolve(url, false, &d), Err(LoginError::BadUrl(_))),
            "{why}"
        );
    }
    let other = d.login_for(
        &LoginScope::database(
            ServerHost::new("h", 5432).unwrap(),
            DbIdent::new("beta", DialectKind::Postgres).unwrap(),
        ),
        LoginGeneration::ZERO,
    );
    let foreign = format!("postgres://{}@h/acme", other.name());
    assert!(matches!(
        resolve(&foreign, false, &d),
        Err(LoginError::ForeignLogin { .. })
    ));
}

#[derive(Debug)]
struct Refused(&'static str);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("refused")
    }
}
impl std::error::Error for Refused {}
impl sqlx::error::DatabaseError for Refused {
    fn message(&self) -> &str {
        "refused"
    }
    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(self.0.into())
    }
    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }
    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

/// The running app has no admin: a derived login the server refuses is
/// `NotEnsured`; pg_hba is `LoginRefused`; other logins keep the driver error.
#[test]
fn a_refused_derived_login_is_typed() {
    let err = |code| sqlx::Error::Database(Box::new(Refused(code)));
    assert!(wrong_password(&err("28P01")));
    assert!(!wrong_password(&err("28000")));
    let d = deriver(false);
    let derived = resolve("postgres://h/acme", true, &d).unwrap();
    assert!(matches!(
        derived.refused("acme", &err("28P01")),
        Some(LoginError::NotEnsured { slug }) if slug == "acme"
    ));
    assert!(matches!(
        derived.refused("acme", &err("28000")),
        Some(LoginError::LoginRefused { .. })
    ));
    assert!(derived.refused("acme", &err("3D000")).is_none());
    let shared = resolve("postgres://app:pw@h/acme", false, &d).unwrap();
    assert!(shared.refused("acme", &err("28P01")).is_none());
}
