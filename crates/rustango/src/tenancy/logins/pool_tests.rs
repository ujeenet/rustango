// Driver-less builds keep only the tests that need no URL parsing.
#![cfg_attr(not(feature = "postgres"), allow(dead_code, unused_imports))]
use super::*;
use crate::auth::signed_cookie::SessionSecret;
use crate::sql::server::{DbIdent, ServerHost};
use crate::sql::DialectKind;
use crate::tenancy::logins::{LoginScope, SecretError};
#[cfg(feature = "postgres")]
use std::sync::Mutex;
use std::{error, fmt};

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

#[cfg(feature = "postgres")]
#[test]
fn a_derived_login_gets_its_password_filled_in() {
    let d = deriver(false);
    let me = own(&d);
    for (url, template) in [
        ("postgres://h/acme?sslmode=require", true),
        (
            &*format!("postgres://{}@h/acme?sslmode=require", me.name()),
            false,
        ),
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

#[cfg(feature = "postgres")]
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

#[cfg(feature = "postgres")]
#[test]
fn urls_a_derived_login_may_not_open_are_refused() {
    let d = deriver(false);
    for (url, template, why) in [
        ("env://TENANT_URL", false, "a reference left unresolved"),
        (
            "postgres://app:pw@h/acme?user=rgo_t_x",
            false,
            "re-routed to a derived login",
        ),
        (
            "mysql://app:pw@h/acme?user=rgo_t_x",
            false,
            "re-routed to a derived login",
        ),
        (
            "postgres://h/acme?host=other",
            true,
            "a template re-routed by host",
        ),
        (
            "mysql://h/acme?socket=/tmp/x.sock",
            true,
            "a template on a socket",
        ),
        ("postgres:///acme", true, "a template with no host"),
        (
            "postgres://rgo_t_x@/acme?host=/tmp",
            false,
            "a derived login on a socket",
        ),
    ] {
        assert!(
            matches!(resolve(url, template, &d), Err(LoginError::BadUrl(_))),
            "{why}: {url}"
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

/// Shared logins keep sockets and query hosts: the strict URL rules are a
/// derived login's, so no working shared URL stops resolving.
#[test]
fn shared_urls_on_sockets_resolve_as_written() {
    for url in [
        "mysql://app:pw@localhost/acme?socket=/tmp/x.sock",
        "postgres://app:pw@/acme?host=/var/run/postgresql",
        "postgres:///acme",
        "postgres://app@h/acme?host=replica",
    ] {
        let login = resolve_unset(url, false).unwrap_or_else(|e| panic!("{url}: {e}"));
        assert!(matches!(login, PoolLogin::AsStored(_)), "{url}");
        assert_eq!(login.url(), url, "used exactly as stored");
    }
}

/// M2: no URL holder shows a password, current or previous.
#[cfg(feature = "postgres")]
#[test]
fn url_holders_show_no_password() {
    let d = deriver(true);
    let me = own(&d);
    let derived = resolve("postgres://h/acme", true, &d).unwrap();
    let stored = resolve_unset("postgres://app:s3cr3t@h/acme?host=x", false).unwrap();
    let PoolLogin::AsStored(raw) = &stored else {
        panic!("{stored:?}")
    };
    let PoolLogin::Derived { url, .. } = &derived else {
        panic!("{derived:?}")
    };
    let previous = derived.on_previous().unwrap();
    let err: ConnectError<String> = ConnectError::Login(LoginError::NotEnsured {
        slug: "acme".into(),
    });
    let shown = [
        format!("{derived:?}"),
        format!("{stored:?}"),
        format!("{raw:?}"),
        format!("{raw}"),
        format!("{url:?}"),
        format!("{url}"),
        format!("{previous:?}"),
        format!("{previous}"),
        format!("{err}"),
        format!("{err:?}"),
    ];
    for text in shown {
        for secret in [
            me.current().expose(),
            me.previous().unwrap().expose(),
            "s3cr3t",
        ] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

/// A recorded login other than the derived one is an unfinished adopt.
#[cfg(feature = "postgres")]
#[test]
fn a_derived_login_must_match_its_record() {
    let d = deriver(false);
    let me = own(&d);
    let derived = resolve("postgres://h/acme", true, &d).unwrap();
    assert!(derived.check_record("acme", None).is_ok());
    assert!(derived.check_record("acme", Some(me.name())).is_ok());
    assert!(matches!(
        derived.check_record("acme", Some("rgo_t_old")),
        Err(LoginError::RecordMismatch { recorded, .. }) if recorded == "rgo_t_old"
    ));
    let shared = resolve("postgres://app:pw@h/acme", false, &d).unwrap();
    assert!(shared.check_record("acme", Some("rgo_t_old")).is_ok());
}

/// Mid-rotation the current secret's password is refused; the previous
/// one logs in. Any other failure is not retried.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn connect_falls_back_to_the_previous_secret_on_a_wrong_password() {
    let d = deriver(true);
    let me = own(&d);
    let login = resolve("postgres://h/acme", true, &d).unwrap();
    let old = me.previous().unwrap().expose().to_owned();
    let tried = Mutex::new(Vec::new());
    let got = login
        .connect("acme", |url| {
            tried.lock().unwrap().push(url.clone());
            let old = old.clone();
            async move {
                if url.contains(&old) {
                    Ok(url)
                } else {
                    Err(sqlx::Error::Database(Box::new(Refused("28P01"))))
                }
            }
        })
        .await
        .unwrap();
    assert!(got.contains(&old));
    assert_eq!(tried.lock().unwrap().len(), 2);

    let tried = Mutex::new(0);
    let refused = login
        .connect("acme", |_| {
            *tried.lock().unwrap() += 1;
            async { Err::<(), _>(sqlx::Error::Database(Box::new(Refused("28000")))) }
        })
        .await;
    assert!(matches!(
        refused,
        Err(ConnectError::Login(LoginError::LoginRefused { .. }))
    ));
    assert_eq!(
        *tried.lock().unwrap(),
        1,
        "pg_hba is not a password problem"
    );
}

#[derive(Debug)]
struct Refused(&'static str);
impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("refused")
    }
}
impl error::Error for Refused {}
impl sqlx::error::DatabaseError for Refused {
    fn message(&self) -> &str {
        "refused"
    }
    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(self.0.into())
    }
    fn as_error(&self) -> &(dyn error::Error + Send + Sync + 'static) {
        self
    }
    fn as_error_mut(&mut self) -> &mut (dyn error::Error + Send + Sync + 'static) {
        self
    }
    fn into_error(self: Box<Self>) -> Box<dyn error::Error + Send + Sync + 'static> {
        self
    }
    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

/// The running app has no admin: a derived login the server refuses is
/// `NotEnsured`; pg_hba is `LoginRefused`; other logins keep the driver error.
#[cfg(feature = "postgres")]
#[test]
fn a_refused_derived_login_is_typed() {
    let err = |code| sqlx::Error::Database(Box::new(Refused(code)));
    assert!(wrong_password(&err("28P01")));
    assert!(!wrong_password(&err("28000")));
    let d = deriver(false);
    let derived = resolve("postgres://h/acme", true, &d).unwrap();
    assert!(matches!(
        derived.refused("acme", ConnectFault::AuthFailed),
        Some(LoginError::NotEnsured { slug }) if slug == "acme"
    ));
    assert!(matches!(
        derived.refused("acme", ConnectFault::LoginNotAllowed),
        Some(LoginError::LoginRefused { .. })
    ));
    // A Postgres database that is gone is not the login's fault.
    assert!(derived
        .refused("acme", ConnectFault::NoSuchDatabase)
        .is_none());
    let shared = resolve("postgres://app:pw@h/acme", false, &d).unwrap();
    assert!(shared.refused("acme", ConnectFault::AuthFailed).is_none());
}

/// MySQL 1044: no rights on its own database, so not ensured.
#[cfg(feature = "mysql")]
#[test]
fn a_mysql_login_refused_its_database_is_not_ensured() {
    let d = deriver(false);
    let mysql = resolve("mysql://h:3306/acme", true, &d).unwrap();
    assert!(matches!(
        mysql.refused("acme", ConnectFault::NoSuchDatabase),
        Some(LoginError::NotEnsured { .. })
    ));
}
