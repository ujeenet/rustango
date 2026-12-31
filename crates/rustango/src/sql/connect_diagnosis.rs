//! Turning a driver's connect failure into something an operator can act
//! on.
//!
//! `sqlx` reports what went wrong at its own layer, which is often three
//! layers below the thing the reader has to change. The motivating case
//!  cost a reporter a debugging session:
//!
//! ```text
//! encountered unexpected or invalid data: Postgres protocol error
//! (reading ErrorResponse): Postgres returned a non-UTF-8 string for its
//! error message. This is most likely due to an error that occurred
//! during authentication and the default lc_messages locale is not
//! binary-compatible with UTF-8.
//! ```
//!
//! What had actually happened: a local PostgreSQL install was already on
//! 5432, so the Docker container was never reached at all. The local
//! server answered, rejected the container's credentials, and returned
//! the rejection in cp1252. Every word of that message is true and none
//! of it points at the port conflict — and it names `lc_messages`, which
//! sends the reader off configuring server locales.
//!
//! So: classify the failure into something that names the fix.
//!
//! ## Classification is on the variant, not the message
//!
//! Matching driver strings is brittle and localised. Every rule here
//! keys on an `sqlx::Error` variant or a `SQLSTATE`/errno, both of which
//! are stable and language-independent. The driver's own text is still
//! carried through as `detail` — it is genuinely useful once you know
//! which *kind* of problem you are reading about.
//!
//! ## Credentials never appear
//!
//! A connection URL has a password in it, and these strings end up in
//! terminals, logs and HTTP responses.
//! [`redact`](crate::sql::connect_diagnosis::redact) is applied to every
//! endpoint this module renders.

use crate::http::url_codec;
use std::fmt;

/// What went wrong, in terms of what the operator has to change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectFault {
    /// Nothing answered: connection refused, host not found, network
    /// unreachable, or the attempt timed out.
    Unreachable,
    /// Something answered but the conversation made no sense — the
    /// classic symptom of a *different* server on the expected port.
    UnexpectedServer,
    /// TLS could not be negotiated.
    TlsRejected,
    /// Reached the server; it refused the credentials.
    AuthFailed,
    /// Reached the server; it lets this login in from nowhere here
    /// (`pg_hba.conf`, MySQL account host). No password fixes it.
    LoginNotAllowed,
    /// Reached the server and authenticated; the named database is not
    /// there, or (MySQL 1044) this user may not see it.
    NoSuchDatabase,
    /// Connected fine, but this role may not do what a tenant needs —
    /// create tables, most importantly. The failure a naive `SELECT 1`
    /// check sails straight past and a migration then dies on.
    PermissionDenied,
    /// A SQLite file did not open before the pool's acquire timeout: busy or
    /// locked file, or a slow disk.
    FileOpenTimedOut,
    /// Nothing above matched.
    Other,
}

impl ConnectFault {
    /// One line naming what to change. Deliberately imperative: the
    /// reader is stuck, and a description of the symptom does not help
    /// them.
    #[must_use]
    pub fn advice(self) -> &'static str {
        match self {
            Self::Unreachable => {
                "nothing is listening there — check the host and port, that the server is \
                 running, and that a firewall or container network is not in the way"
            }
            // The port hint. Leading with the port conflict because on
            // a developer machine that is overwhelmingly what it is.
            Self::UnexpectedServer => {
                "something other than the expected database answered on this port — often a \
                 local PostgreSQL or MySQL install shadowing a Docker container. Check what \
                 is actually listening, and that the URL's scheme matches that server"
            }
            Self::TlsRejected => {
                "TLS could not be negotiated — check the `sslmode`/`ssl-mode` in the URL and \
                 whether the server requires (or refuses) encryption"
            }
            Self::AuthFailed => {
                "the server refused these credentials — check the username and password"
            }
            Self::LoginNotAllowed => {
                "the server does not let this login connect — allow it in pg_hba.conf, and \
                 check the role exists and has LOGIN (Postgres), or create the account for \
                 this host (MySQL)"
            }
            Self::NoSuchDatabase => {
                "the server is reachable but this user sees no such database — create it, \
                 grant this user access to it, or fix the name in the URL"
            }
            Self::PermissionDenied => {
                "connected, but this role cannot create tables — grant it schema-level CREATE, \
                 or migrations will fail partway through"
            }
            Self::FileOpenTimedOut => {
                "opening the SQLite file timed out — the file may be busy or locked by another \
                 process, or the disk is slow; raise `database.pool_acquire_timeout_secs` \
                 (`PoolOptions::acquire_timeout`) if that is expected"
            }
            Self::Other => "the connection attempt failed",
        }
    }
}

/// A classified connect failure, ready to show someone.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ConnectDiagnosis {
    pub fault: ConnectFault,
    /// Where we tried, with any password removed.
    pub endpoint: String,
    /// The driver's own message. Kept because it is the detail that
    /// distinguishes two failures of the same kind.
    pub detail: String,
}

impl ConnectDiagnosis {
    /// Classify `err`, which came from trying to connect to `url`.
    #[must_use]
    pub fn of(url: &str, err: &sqlx::Error) -> Self {
        Self {
            fault: classify(url, err),
            endpoint: redact(url),
            detail: err.to_string(),
        }
    }

    /// Build one directly — for a fault detected by a probe rather than
    /// raised by the driver, such as a `CREATE TABLE` that came back
    /// denied.
    #[must_use]
    pub fn new(fault: ConnectFault, url: &str, detail: impl Into<String>) -> Self {
        Self {
            fault,
            endpoint: redact(url),
            detail: detail.into(),
        }
    }
}

impl ConnectDiagnosis {
    /// The advice and the endpoint, without the driver's text: for
    /// anything stored or shown past the person probing.
    #[must_use]
    pub fn summary(&self) -> String {
        format!("{} (tried {})", self.fault.advice(), self.endpoint)
    }
}

impl fmt::Display for ConnectDiagnosis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Advice first: it is the part that is actionable, and the part
        // a reader skimming a wall of output needs to land on.
        write!(
            f,
            "{} (tried {}) — driver said: {}",
            self.fault.advice(),
            self.endpoint,
            self.detail
        )
    }
}

/// Classify an `sqlx::Error` raised while connecting to `url` (only a
/// SQLite URL changes the answer).
pub(crate) fn classify(url: &str, err: &sqlx::Error) -> ConnectFault {
    match err {
        // A file has no host to be unreachable: the pool timed out opening it.
        sqlx::Error::PoolTimedOut if is_sqlite_url(url) => ConnectFault::FileOpenTimedOut,
        // A protocol error *at connect time* means the bytes coming back
        // were not what this driver speaks. On a dev machine that is
        // nearly always another server on the port. (A non-UTF-8
        // `ErrorResponse` lands here, as does pointing a `postgres://`
        // URL at a MySQL server.)
        sqlx::Error::Protocol(_) => ConnectFault::UnexpectedServer,
        sqlx::Error::Tls(_) => ConnectFault::TlsRejected,
        // MySQL's caching_sha2 full login without TLS needs RSA, which is not
        // built in: sqlx names it only in the text. TLS is the cure.
        sqlx::Error::Configuration(e) if e.to_string().contains("RSA auth backend disabled") => {
            ConnectFault::TlsRejected
        }
        // Every I/O failure at connect time — refused, no such host,
        // network unreachable, timed out — is one story to the reader:
        // nothing answered. `PoolTimedOut` is the same story told by
        // the pool rather than the socket.
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut => ConnectFault::Unreachable,
        sqlx::Error::Database(db) => classify_db(db.as_ref()),
        _ => ConnectFault::Other,
    }
}

fn is_sqlite_url(url: &str) -> bool {
    url.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("sqlite:"))
}

/// Map a backend's own error code.
///
/// Three vocabularies with one meaning each — and one trap. `code()` on
/// the `DatabaseError` trait is the `SQLSTATE`, which `MySQL` also
/// reports, but its `SQLSTATE`s are far coarser than its error numbers:
/// a missing database is `42000`, the same generic class as a syntax
/// error. So `MySQL` is classified on `number()`, reached by downcast,
/// with `SQLSTATE` only as a fallback.
fn classify_db(db: &dyn sqlx::error::DatabaseError) -> ConnectFault {
    #[cfg(feature = "mysql")]
    if let Some(my) = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return match my.number() {
            // 1045 access denied for user
            1045 => ConnectFault::AuthFailed,
            // 1130 host not allowed to connect
            1130 => ConnectFault::LoginNotAllowed,
            // 1049 unknown database. 1044 "access denied to database" too:
            // MySQL sends it for a missing database the user has no global
            // rights to see, so the two cannot be told apart.
            1049 | 1044 => ConnectFault::NoSuchDatabase,
            _ if super::is_permission_denied(db) => ConnectFault::PermissionDenied,
            _ => ConnectFault::Other,
        };
    }
    if super::is_permission_denied(db) {
        return ConnectFault::PermissionDenied;
    }

    let Some(code) = db.code() else {
        return ConnectFault::Other;
    };
    // Two dialects' codes share a couple of meanings, so some arms have
    // identical bodies. Merging them is what clippy wants and would
    // make this unreadable: the grouping by dialect is the only thing
    // that makes a five-character SQLSTATE and a bare `8` legible side
    // by side, and the next person adding a code needs to see where it
    // goes.
    #[allow(clippy::match_same_arms)]
    match code.as_ref() {
        // ---- PostgreSQL (SQLSTATE) ----
        // 28P01 invalid_password
        "28P01" => ConnectFault::AuthFailed,
        // 28000 invalid_authorization_specification: pg_hba.conf, NOLOGIN,
        // or a missing role under trust/peer
        "28000" => ConnectFault::LoginNotAllowed,
        // 3D000 invalid_catalog_name
        "3D000" => ConnectFault::NoSuchDatabase,

        // ---- SQLite (extended result codes, as strings) ----
        // 14 SQLITE_CANTOPEN — the file (or its directory) is not there
        "14" => ConnectFault::Unreachable,

        _ => ConnectFault::Other,
    }
}

/// Prefix of a sealed secret (`enc:v1:<base64>`). Here, not in tenancy,
/// so [`redact`] knows it in every build.
pub(crate) const SEALED_SCHEME: &str = "enc:";

/// What [`redact`] shows for a sealed secret.
pub(crate) const ENCRYPTED_LABEL: &str = "<encrypted>";

/// A connection URL with its password replaced.
///
/// These strings reach terminals, log files and — once the operator
/// console lands — HTTP responses. A URL is the single most likely place
/// for a credential to escape into one of those, so redaction happens
/// here rather than at each call site, where it would eventually be
/// forgotten.
///
/// Everything else is kept: the host, the port and the database name are
/// exactly what the reader needs to see.
#[must_use]
pub fn redact(url: &str) -> String {
    if url.starts_with(SEALED_SCHEME) {
        return ENCRYPTED_LABEL.to_owned();
    }
    let url = redact_userinfo(url);
    // sqlx also reads `password=` from the query, a Redis client `pass=`. Every `?`/`&` chunk is
    // checked, so it is masked even if the userinfo pass ate the `?`.
    url.split_inclusive(['?', '&'])
        .map(|piece| {
            let chunk = piece.trim_end_matches(['?', '&']);
            let delim = &piece[chunk.len()..];
            match chunk.split_once('=') {
                Some((k, _)) if matches!(&*url_codec::url_decode(k), "password" | "pass") => {
                    format!("{k}=***{delim}")
                }
                _ => piece.to_owned(),
            }
        })
        .collect()
}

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

/// Each `key=value` chunk of `query` with its decoded key.
pub(crate) fn query_pairs(query: &str) -> impl Iterator<Item = (String, &str)> {
    query.split('&').filter(|c| !c.is_empty()).map(|chunk| {
        let key = chunk.split_once('=').map_or(chunk, |(k, _)| k);
        (url_codec::url_decode(key), chunk)
    })
}

/// `url` as scheme, userinfo and the rest after the `@`, when it has a userinfo.
pub(crate) fn split_userinfo(url: &str) -> Option<(&str, &str, &str)> {
    // `scheme://user:password@host:port/db?params`. Userinfo runs to the last
    // `@` before any `?`/`#`: a password may hold a raw `@` or `/`.
    // `sqlite:path` and friends carry no credentials.
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['?', '#']).next().unwrap_or(rest);
    let at = authority.rfind('@').or_else(|| raw_query_char_at(rest))?;
    Some((scheme, &rest[..at], &rest[at + 1..]))
}

/// [`split_userinfo`] for a URL handed to a client, where a wrong guess
/// sends the password to the wrong host: an `@` after a raw `?`/`#` is refused.
pub(crate) fn split_userinfo_exact(url: &str) -> Result<Option<(&str, &str, &str)>, String> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Ok(None);
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    if rest[end..].contains('@') {
        return Err(
            "the URL has an `@` after a `?` or `#`, so its userinfo is ambiguous: \
             percent-encode `@`, `?` and `#` in the password and query (`%40`, `%3F`, `%23`)"
                .to_owned(),
        );
    }
    Ok(rest[..end]
        .rfind('@')
        .map(|at| (scheme, &rest[..at], &rest[at + 1..])))
}

/// The userinfo `@` of `user:pa#ss@host/db`, whose raw `?`/`#` hid it: no
/// path before the `?`/`#`, and a plain host after the `@`.
fn raw_query_char_at(rest: &str) -> Option<usize> {
    let at = rest.rfind('@')?;
    let (userinfo, host) = (&rest[..at], &rest[at + 1..]);
    let before_query = userinfo.split(['?', '#']).next().unwrap_or(userinfo);
    let host = host.split('/').next().unwrap_or(host);
    let plain_host = !host.contains(['?', '#', '&', '=']);
    (before_query.contains(':') && !before_query.contains('/') && plain_host).then_some(at)
}

fn redact_userinfo(url: &str) -> String {
    let Some((scheme, userinfo, hostpart)) = split_userinfo(url) else {
        return url.to_owned();
    };
    let user = userinfo.split_once(':').map_or(userinfo, |(u, _)| u);
    if userinfo.contains(':') {
        format!("{scheme}://{user}:***@{hostpart}")
    } else {
        format!("{scheme}://{userinfo}@{hostpart}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{error, io};

    #[derive(Debug)]
    struct Coded(&'static str);
    impl fmt::Display for Coded {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("refused")
        }
    }
    impl error::Error for Coded {}
    impl sqlx::error::DatabaseError for Coded {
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

    /// Redis names the password `pass` in a query.
    #[test]
    fn a_redis_query_password_is_hidden() {
        let shown = redact("redis://h/0?pass=s3cret&protocol=3");
        assert!(
            !shown.contains("s3cret") && shown.contains("protocol=3"),
            "{shown}"
        );
    }

    /// pg_hba refusals are not a password problem, so no secret fallback fires.
    #[test]
    fn pg_28000_is_login_not_allowed_and_28p01_auth_failed() {
        let fault = |code| {
            classify(
                "postgres://h/x",
                &sqlx::Error::Database(Box::new(Coded(code))),
            )
        };
        assert_eq!(fault("28000"), ConnectFault::LoginNotAllowed);
        assert_eq!(fault("28P01"), ConnectFault::AuthFailed);
    }

    /// A MySQL login refused for want of TLS gets the TLS advice.
    #[test]
    fn a_login_needing_rsa_is_told_to_use_tls() {
        let e = sqlx::Error::Configuration(
            "RSA auth backend disabled; enable feature `mysql-rsa` (or `rsa` if using \
             sqlx-mysql directly) or use TLS."
                .into(),
        );
        assert_eq!(classify("mysql://h/x", &e), ConnectFault::TlsRejected);
        let other = sqlx::Error::Configuration("bad port".into());
        assert_eq!(classify("mysql://h/x", &other), ConnectFault::Other);
    }

    #[test]
    fn redact_removes_the_password_and_keeps_everything_useful() {
        assert_eq!(
            redact("postgres://app:s3cret@db.internal:5432/acme"),
            "postgres://app:***@db.internal:5432/acme"
        );
    }

    #[test]
    fn redact_leaves_a_url_with_no_password_alone() {
        assert_eq!(
            redact("postgres://app@localhost:5432/acme"),
            "postgres://app@localhost:5432/acme"
        );
        assert_eq!(
            redact("postgres://localhost:5432/acme"),
            "postgres://localhost:5432/acme"
        );
    }

    /// A sealed secret shows as a word, never its ciphertext.
    #[test]
    fn redact_shows_a_sealed_secret_only_as_encrypted() {
        assert_eq!(redact("enc:v1:QUJDREVG"), ENCRYPTED_LABEL);
        assert_eq!(redact("enc:v9:anything"), ENCRYPTED_LABEL);
    }

    #[test]
    fn redact_leaves_sqlite_paths_alone() {
        assert_eq!(
            redact("sqlite:./dev.db?mode=rwc"),
            "sqlite:./dev.db?mode=rwc"
        );
        assert_eq!(redact("sqlite://./dev.db"), "sqlite://./dev.db");
    }

    #[test]
    fn redact_masks_a_password_in_the_query() {
        assert_eq!(
            redact("postgres://db:5432/acme?sslmode=require&password=s3cret"),
            "postgres://db:5432/acme?sslmode=require&password=***"
        );
        let out = redact("postgres://app:pw@db/acme?pass%77ord=s3cret");
        assert!(!out.contains("s3cret") && !out.contains(":pw@"), "{out}");
    }

    /// An `@` inside the password must not be mistaken for the userinfo
    /// separator in a way that leaks the rest of it.
    #[test]
    fn redact_handles_an_at_sign_in_the_password() {
        assert_eq!(
            redact("mysql://root:p@ss@127.0.0.1:3306/app"),
            "mysql://root:***@127.0.0.1:3306/app"
        );
        assert_eq!(
            redact("postgres://u:a@b@c@db/acme?application_name=x@y"),
            "postgres://u:***@db/acme?application_name=x@y"
        );
    }

    /// An `@` after the path is not userinfo; it must not hide a `password=`.
    #[test]
    fn redact_ignores_an_at_sign_in_the_query() {
        assert_eq!(
            redact("postgres://db:5432/app?user=a@b&password=s3cret"),
            "postgres://db:5432/app?user=a@b&password=***"
        );
        let out = redact("postgres://db:5432?user=a@b&password=s3cret");
        assert!(!out.contains("s3cret"), "{out}");
    }

    #[test]
    fn redact_handles_a_slash_in_the_password() {
        assert_eq!(
            redact("postgres://u:pa/ss@host/db"),
            "postgres://u:***@host/db"
        );
        assert_eq!(
            redact("postgres://u:p@ss@host/db"),
            "postgres://u:***@host/db"
        );
    }

    #[test]
    fn a_protocol_error_reads_as_a_port_conflict_not_a_locale_problem() {
        // The exact class of error a shadowing local server
        // produces.
        let err = sqlx::Error::Protocol(
            "Postgres returned a non-UTF-8 string for its error message. This is most likely \
             due to an error that occurred during authentication and the default lc_messages \
             locale is not binary-compatible with UTF-8."
                .into(),
        );
        let d = ConnectDiagnosis::of(
            "postgres://rustango:rustango@localhost:5432/backend_dev",
            &err,
        );

        assert_eq!(d.fault, ConnectFault::UnexpectedServer);
        let rendered = d.to_string();
        assert!(
            rendered.contains("something other than the expected database answered"),
            "{rendered}"
        );
        assert!(rendered.contains("localhost:5432"), "{rendered}");
        assert!(
            !rendered.contains("rustango:rustango"),
            "credentials leaked: {rendered}"
        );
        // The driver's own text is still there for anyone who wants it,
        // but not as the headline.
        assert!(rendered.contains("lc_messages"), "{rendered}");
    }

    #[test]
    fn a_refused_connection_reads_as_unreachable() {
        let err = sqlx::Error::Io(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "Connection refused (os error 61)",
        ));
        let d = ConnectDiagnosis::of("postgres://app:pw@127.0.0.1:5999/x", &err);
        assert_eq!(d.fault, ConnectFault::Unreachable);
        assert!(d.to_string().contains("nothing is listening"), "{d}");
    }

    #[test]
    fn a_pool_timeout_differs_for_a_file_and_a_server() {
        let file = ConnectDiagnosis::of("sqlite:///tmp/x.db", &sqlx::Error::PoolTimedOut);
        assert_eq!(file.fault, ConnectFault::FileOpenTimedOut);
        let text = file.to_string();
        assert!(text.contains("pool_acquire_timeout_secs"), "{text}");
        assert!(!text.contains("listening"), "{text}");
        let server = ConnectDiagnosis::of("postgres://h/x", &sqlx::Error::PoolTimedOut);
        assert_eq!(server.fault, ConnectFault::Unreachable);
    }

    #[test]
    fn advice_is_distinct_for_every_fault() {
        let all = [
            ConnectFault::Unreachable,
            ConnectFault::UnexpectedServer,
            ConnectFault::TlsRejected,
            ConnectFault::AuthFailed,
            ConnectFault::LoginNotAllowed,
            ConnectFault::NoSuchDatabase,
            ConnectFault::PermissionDenied,
            ConnectFault::FileOpenTimedOut,
            ConnectFault::Other,
        ];
        let mut seen: Vec<&str> = all.iter().map(|f| f.advice()).collect();
        seen.sort_unstable();
        let before = seen.len();
        seen.dedup();
        assert_eq!(before, seen.len(), "two faults share advice text");
    }
}
