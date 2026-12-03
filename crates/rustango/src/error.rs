//! `RustangoError`: one error type for handler code.
//!
//! Each module has its own error type, such as `ExecError` or
//! `CacheError`. Those tell you which layer failed, which is what you
//! want inside the framework.
//!
//! At the handler boundary you usually just want one type that `?`
//! accepts and that turns into a response. That is this one.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::{RustangoError, RustangoResult};
//! use axum::Json;
//!
//! async fn handler() -> RustangoResult<Json<Post>> {
//!     let post = Post::objects().get(&pool, 1).await?;     // ExecError → RustangoError::Sql
//!     let cached = cache.get("k").await?;                  // CacheError → RustangoError::Cache
//!     let pair = jwt.issue_pair_with(uid, claims)?;        // JwtIssueError → RustangoError::JwtIssue
//!     Ok(Json(post))
//! }
//! ```
//!
//! You write no `From` impls: every framework error already has one.
//!
//! ## Which one to use
//!
//! - **In a module or library:** the module's own error, such as
//!   `Result<T, CacheError>`. It tells the caller more.
//! - **In an HTTP handler:** `RustangoError`. `?` converts for you,
//!   and `IntoResponse` picks a status code per variant.
//! - **For a third-party error:** `RustangoError::other(msg)` or
//!   `RustangoError::other_from(e)`.

use std::fmt;

/// `e` and each error in its `source()` chain, joined by `: `, as
/// anyhow's `{:#}` prints it. A wrapper names its cause only through `source()`.
#[cfg_attr(not(all(feature = "manage", feature = "config")), allow(dead_code))]
pub(crate) fn display_chain<'a>(
    e: &'a (dyn std::error::Error + 'static),
) -> impl fmt::Display + 'a {
    struct Chain<'a>(&'a (dyn std::error::Error + 'static));
    impl fmt::Display for Chain<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.0)?;
            let mut cause = self.0.source();
            while let Some(e) = cause {
                write!(f, ": {e}")?;
                cause = e.source();
            }
            Ok(())
        }
    }
    Chain(e)
}

/// Fixed body text for a 5xx whose real cause must stay private.
///
/// Only the ViewSet and `into_response` use the 5xx helpers, so a
/// build without `admin` or `tenancy` has no caller. The item stays
/// compiled rather than `#[cfg]`-ed away, so widening a caller's gate
/// cannot turn it into a missing item; the `allow` keeps
/// `-D warnings` green in those builds.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) const OPAQUE_SERVER_ERROR: &str = "internal server error";

/// Env var that opts a deployment **in** to publishing error detail.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) const DISCLOSE_ENV: &str = "RUSTANGO_DISCLOSE_ERRORS";

/// `true` when a 5xx body may carry the real error text.
///
/// **Defaults to `false`.** Only a truthy `RUSTANGO_DISCLOSE_ERRORS`
/// turns it on.
///
/// It must stay separate from `debug_details_enabled`, which asks
/// whether to draw the dev error overlay and is on by default outside
/// prod. That is fine for a local overlay and wrong for what an
/// unauthenticated client receives.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) fn disclose_server_errors() -> bool {
    std::env::var(DISCLOSE_ENV).is_ok_and(|raw| crate::env::parse_flag(&raw) == Some(true))
}

/// `true` when this process should serve the dev template-error
/// overlay: `RUSTANGO_TEMPLATE_DEBUG` if set, else whenever
/// `RUSTANGO_ENV` is not prod.
///
/// It lives here, not in `template_debug`, because that module is
/// gated on `_tera` and this reads env vars only. It does **not**
/// decide the 5xx body; see [`disclose_server_errors`] for that.
#[cfg_attr(
    not(any(feature = "admin", feature = "tenancy", feature = "_tera")),
    allow(dead_code)
)]
pub(crate) fn debug_details_enabled() -> bool {
    // Any other value falls through to `RUSTANGO_ENV`.
    if let Some(flag) = std::env::var("RUSTANGO_TEMPLATE_DEBUG")
        .ok()
        .and_then(|raw| crate::env::parse_flag(&raw))
    {
        return flag;
    }
    !crate::env::is_prod_tier(&crate::env::tier_from_env())
}

/// Test harness for the env vars above. It lives here, ungated,
/// because `error` and `template_debug` both read them and the lib
/// tests are one binary, so a second lock elsewhere would serialize
/// nothing.
#[cfg(test)]
pub(crate) mod test_env {
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Holds the suite-wide env lock and puts every var it touched
    /// back on drop, panic included. One std mutex serves sync and
    /// async tests: `#[tokio::test]` runs on one thread, so holding
    /// it across `.await` cannot deadlock.
    pub(crate) struct EnvGuard {
        saved: Vec<(String, Option<OsString>)>,
        // Declared last so vars are restored before the lock frees.
        _lock: MutexGuard<'static, ()>,
    }

    /// Take the suite-wide lock. Env vars are process-global, so every
    /// lib test that sets or removes one starts here.
    pub(crate) fn lock() -> EnvGuard {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let g = LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        EnvGuard {
            saved: Vec::new(),
            _lock: g,
        }
    }

    impl EnvGuard {
        fn remember(&mut self, key: &str) {
            if !self.saved.iter().any(|(k, _)| k == key) {
                self.saved.push((key.to_owned(), std::env::var_os(key)));
            }
        }

        /// Set `key` until the guard drops. The calls stay bare
        /// because the workspace forbids `unsafe`, which the
        /// edition-2024 form needs: this is the one place to change.
        pub(crate) fn set(&mut self, key: &str, val: impl AsRef<std::ffi::OsStr>) {
            self.remember(key);
            std::env::set_var(key, val);
        }

        /// Unset `key` until the guard drops.
        pub(crate) fn remove(&mut self, key: &str) {
            self.remember(key);
            std::env::remove_var(key);
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in self.saved.drain(..).rev() {
                match v {
                    Some(v) => std::env::set_var(&k, v),
                    None => std::env::remove_var(&k),
                }
            }
        }
    }

    /// Set `key` while `f` runs, then put it back (panic included).
    /// Takes no lock: hold [`lock`] around it.
    pub(crate) fn with<F: FnOnce()>(key: &str, val: Option<&str>, f: F) {
        // Own guard without the mutex: reuse the restore logic.
        struct Restore(String, Option<OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match self.1.take() {
                    Some(v) => std::env::set_var(&self.0, v),
                    None => std::env::remove_var(&self.0),
                }
            }
        }
        let _r = Restore(key.to_owned(), std::env::var_os(key));
        match val {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        f();
    }
}

/// Body text for a 5xx. It always logs `e`, and returns the text to
/// the client only when [`disclose_server_errors`] says so.
///
/// A driver error names tables, constraints, columns and often the
/// database host. Handing that to an unauthenticated client on every
/// 500 leaks the schema. The operator still reads the full text, in
/// the log.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) fn server_error_body(context: &str, e: &dyn fmt::Display) -> String {
    tracing::error!(target: "rustango::error", context, error = %e, "server error");
    if disclose_server_errors() {
        e.to_string()
    } else {
        OPAQUE_SERVER_ERROR.to_owned()
    }
}

/// A logged `500` that withholds the cause, for handlers that return
/// `(StatusCode, String)`: `.map_err(rustango::server_error)?` (#2032).
#[cfg(feature = "_axum")]
pub fn server_error(e: impl fmt::Display) -> (axum::http::StatusCode, String) {
    let body = server_error_body("handler", &e);
    (axum::http::StatusCode::INTERNAL_SERVER_ERROR, body)
}

/// Body text for a request the **client** got wrong. It withholds
/// the cause the same way [`server_error_body`] does.
///
/// `client_caused` picks the log level, and you must pick it
/// honestly. A constraint violation is the client's doing, so `true`
/// logs at `warn` and keeps a flood of bad requests out of the error
/// log. A pool timeout on the same path is not, and logging it at
/// `warn` would hide an outage. **When in doubt pass `false`.**
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) fn client_error_body(
    context: &str,
    e: &dyn fmt::Display,
    client_caused: bool,
) -> String {
    if client_caused {
        tracing::warn!(target: "rustango::error", context, error = %e, "rejected request");
    } else {
        tracing::error!(target: "rustango::error", context, error = %e, "server error");
    }
    if disclose_server_errors() {
        e.to_string()
    } else {
        OPAQUE_CLIENT_ERROR.to_owned()
    }
}

/// Fixed body text for a 4xx. Separate from [`OPAQUE_SERVER_ERROR`]
/// because "internal server error" on a 400 would be untrue.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) const OPAQUE_CLIENT_ERROR: &str = "request rejected";

// ------------------------------------------------------------------ enum

/// One error type for app code. Every framework error has a `From`
/// impl into it, so `?` works in a handler.
#[derive(Debug)]
#[non_exhaustive]
pub enum RustangoError {
    /// SQL execution or driver error.
    Sql(crate::sql::ExecError),

    /// Migration runner, file or diff error.
    Migrate(crate::migrate::MigrateError),

    /// Form parsing or validation error.
    #[cfg(feature = "forms")]
    Forms(crate::forms::FormErrors),

    /// Cache backend error.
    #[cfg(feature = "cache")]
    Cache(crate::cache::CacheError),

    /// Email send failure.
    #[cfg(feature = "email")]
    Mail(crate::email::MailError),

    /// File storage error.
    #[cfg(feature = "storage")]
    Storage(crate::storage::StorageError),

    /// Auth backend or login failure.
    #[cfg(feature = "tenancy")]
    Auth(crate::tenancy::auth_backends::AuthError),

    /// JWT issuance failed, such as a reserved claim.
    #[cfg(feature = "tenancy")]
    JwtIssue(crate::tenancy::jwt_lifecycle::JwtIssueError),

    /// Generic password helper error.
    #[cfg(feature = "passwords")]
    Password(crate::auth::passwords::PasswordError),

    /// API key could not be made or verified.
    #[cfg(feature = "api_keys")]
    ApiKey(crate::auth::api_keys::ApiKeyError),

    /// Signed URL could not be parsed or verified.
    #[cfg(feature = "signed_url")]
    SignedUrl(crate::crypto::signed_url::SignedUrlError),

    /// Auth flow error: password reset, email verify, magic link.
    #[cfg(feature = "auth_flows")]
    AuthFlow(crate::auth::flows::AuthFlowError),

    /// IP filter could not be parsed, such as a bad CIDR.
    #[cfg(feature = "admin")]
    IpFilter(crate::middleware::ip_filter::IpFilterError),

    /// Job queue error.
    #[cfg(feature = "jobs")]
    Job(crate::jobs::JobError),

    /// Fixture loader error.
    Fixture(crate::orm::fixtures::FixtureError),

    /// Translation loader error.
    I18n(crate::i18n::I18nError),

    /// Env variable missing or unparseable.
    Env(crate::env::EnvError),

    /// Secrets backend error.
    #[cfg(feature = "secrets")]
    Secrets(crate::crypto::secrets::SecretsError),

    /// File, network or other I/O.
    Io(std::io::Error),

    /// JSON encode or decode.
    Serde(serde_json::Error),

    /// Anything else: a third-party error or an ad-hoc bail-out.
    Other(Box<dyn std::error::Error + Send + Sync + 'static>),
}

impl RustangoError {
    /// Wrap any `std::error::Error + Send + Sync + 'static`.
    pub fn other_from<E: std::error::Error + Send + Sync + 'static>(e: E) -> Self {
        Self::Other(Box::new(e))
    }

    /// Build one from a message, for an ad-hoc bail-out.
    pub fn other(msg: impl Into<String>) -> Self {
        let s: Box<dyn std::error::Error + Send + Sync + 'static> =
            Box::<dyn std::error::Error + Send + Sync + 'static>::from(msg.into());
        Self::Other(s)
    }
}

// ------------------------------------------------------------------ Display

impl fmt::Display for RustangoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(e) => fmt::Display::fmt(e, f),
            Self::Migrate(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "forms")]
            Self::Forms(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "cache")]
            Self::Cache(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "email")]
            Self::Mail(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "storage")]
            Self::Storage(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "tenancy")]
            Self::Auth(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "tenancy")]
            Self::JwtIssue(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "passwords")]
            Self::Password(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "api_keys")]
            Self::ApiKey(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "signed_url")]
            Self::SignedUrl(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "auth_flows")]
            Self::AuthFlow(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "admin")]
            Self::IpFilter(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "jobs")]
            Self::Job(e) => fmt::Display::fmt(e, f),
            Self::Fixture(e) => fmt::Display::fmt(e, f),
            Self::I18n(e) => fmt::Display::fmt(e, f),
            Self::Env(e) => fmt::Display::fmt(e, f),
            #[cfg(feature = "secrets")]
            Self::Secrets(e) => fmt::Display::fmt(e, f),
            Self::Io(e) => fmt::Display::fmt(e, f),
            Self::Serde(e) => fmt::Display::fmt(e, f),
            // The wrapped error alone, so a chain prints each cause once (`source()` skips it).
            Self::Other(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for RustangoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(e) => e.source(),
            Self::Migrate(e) => e.source(),
            #[cfg(feature = "forms")]
            Self::Forms(e) => e.source(),
            #[cfg(feature = "cache")]
            Self::Cache(e) => e.source(),
            #[cfg(feature = "email")]
            Self::Mail(e) => e.source(),
            #[cfg(feature = "storage")]
            Self::Storage(e) => e.source(),
            #[cfg(feature = "tenancy")]
            Self::Auth(e) => e.source(),
            #[cfg(feature = "tenancy")]
            Self::JwtIssue(e) => e.source(),
            #[cfg(feature = "passwords")]
            Self::Password(e) => e.source(),
            #[cfg(feature = "api_keys")]
            Self::ApiKey(e) => e.source(),
            #[cfg(feature = "signed_url")]
            Self::SignedUrl(e) => e.source(),
            #[cfg(feature = "auth_flows")]
            Self::AuthFlow(e) => e.source(),
            #[cfg(feature = "admin")]
            Self::IpFilter(e) => e.source(),
            #[cfg(feature = "jobs")]
            Self::Job(e) => e.source(),
            Self::Fixture(e) => e.source(),
            Self::I18n(e) => e.source(),
            Self::Env(e) => e.source(),
            #[cfg(feature = "secrets")]
            Self::Secrets(e) => e.source(),
            Self::Io(e) => e.source(),
            Self::Serde(e) => e.source(),
            Self::Other(e) => e.source(),
        }
    }
}

/// `Result` with [`RustangoError`] as the error type.
pub type RustangoResult<T> = Result<T, RustangoError>;

// ------------------------------------------------------------------ From impls

impl From<crate::sql::ExecError> for RustangoError {
    fn from(e: crate::sql::ExecError) -> Self {
        Self::Sql(e)
    }
}

impl From<crate::migrate::MigrateError> for RustangoError {
    fn from(e: crate::migrate::MigrateError) -> Self {
        Self::Migrate(e)
    }
}

#[cfg(feature = "forms")]
impl From<crate::forms::FormErrors> for RustangoError {
    fn from(e: crate::forms::FormErrors) -> Self {
        Self::Forms(e)
    }
}

#[cfg(feature = "cache")]
impl From<crate::cache::CacheError> for RustangoError {
    fn from(e: crate::cache::CacheError) -> Self {
        Self::Cache(e)
    }
}

#[cfg(feature = "email")]
impl From<crate::email::MailError> for RustangoError {
    fn from(e: crate::email::MailError) -> Self {
        Self::Mail(e)
    }
}

#[cfg(feature = "storage")]
impl From<crate::storage::StorageError> for RustangoError {
    fn from(e: crate::storage::StorageError) -> Self {
        Self::Storage(e)
    }
}

#[cfg(feature = "tenancy")]
impl From<crate::tenancy::auth_backends::AuthError> for RustangoError {
    fn from(e: crate::tenancy::auth_backends::AuthError) -> Self {
        Self::Auth(e)
    }
}

#[cfg(feature = "tenancy")]
impl From<crate::tenancy::jwt_lifecycle::JwtIssueError> for RustangoError {
    fn from(e: crate::tenancy::jwt_lifecycle::JwtIssueError) -> Self {
        Self::JwtIssue(e)
    }
}

#[cfg(feature = "passwords")]
impl From<crate::auth::passwords::PasswordError> for RustangoError {
    fn from(e: crate::auth::passwords::PasswordError) -> Self {
        Self::Password(e)
    }
}

#[cfg(feature = "api_keys")]
impl From<crate::auth::api_keys::ApiKeyError> for RustangoError {
    fn from(e: crate::auth::api_keys::ApiKeyError) -> Self {
        Self::ApiKey(e)
    }
}

#[cfg(feature = "signed_url")]
impl From<crate::crypto::signed_url::SignedUrlError> for RustangoError {
    fn from(e: crate::crypto::signed_url::SignedUrlError) -> Self {
        Self::SignedUrl(e)
    }
}

#[cfg(feature = "auth_flows")]
impl From<crate::auth::flows::AuthFlowError> for RustangoError {
    fn from(e: crate::auth::flows::AuthFlowError) -> Self {
        Self::AuthFlow(e)
    }
}

#[cfg(feature = "admin")]
impl From<crate::middleware::ip_filter::IpFilterError> for RustangoError {
    fn from(e: crate::middleware::ip_filter::IpFilterError) -> Self {
        Self::IpFilter(e)
    }
}

#[cfg(feature = "jobs")]
impl From<crate::jobs::JobError> for RustangoError {
    fn from(e: crate::jobs::JobError) -> Self {
        Self::Job(e)
    }
}

impl From<crate::orm::fixtures::FixtureError> for RustangoError {
    fn from(e: crate::orm::fixtures::FixtureError) -> Self {
        Self::Fixture(e)
    }
}

impl From<crate::i18n::I18nError> for RustangoError {
    fn from(e: crate::i18n::I18nError) -> Self {
        Self::I18n(e)
    }
}

impl From<crate::env::EnvError> for RustangoError {
    fn from(e: crate::env::EnvError) -> Self {
        Self::Env(e)
    }
}

#[cfg(feature = "secrets")]
impl From<crate::crypto::secrets::SecretsError> for RustangoError {
    fn from(e: crate::crypto::secrets::SecretsError) -> Self {
        Self::Secrets(e)
    }
}

impl From<std::io::Error> for RustangoError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for RustangoError {
    fn from(e: serde_json::Error) -> Self {
        Self::Serde(e)
    }
}

// ------------------------------------------------------------------ IntoResponse

#[cfg(feature = "admin")]
mod into_response {
    use super::RustangoError;
    use crate::http::api_errors::ApiError;
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};

    impl IntoResponse for RustangoError {
        fn into_response(self) -> Response {
            // Lockout and busy keep their own `429` / `503` + `Retry-After`.
            #[cfg(feature = "tenancy")]
            if let RustangoError::Auth(crate::tenancy::auth_backends::AuthError::Refused(r)) = self
            {
                return r.into_response();
            }
            map_to_api_error(self).into_response()
        }
    }

    /// A server fault: logged, and its text withheld from the body.
    fn server_fault(status: StatusCode, err: &RustangoError) -> ApiError {
        let code = if status == StatusCode::SERVICE_UNAVAILABLE {
            "service_unavailable"
        } else {
            "internal_error"
        };
        ApiError::new(status, code, super::server_error_body("RustangoError", err))
    }

    /// Pick an HTTP status and JSON body for an error: 422 for
    /// validation, 401 for auth, 400 for bad input, 5xx for server faults.
    fn map_to_api_error(err: RustangoError) -> ApiError {
        let msg = err.to_string();
        match err {
            // Server faults first, so a client arm below never shows their text.
            #[cfg(feature = "tenancy")]
            RustangoError::Auth(
                crate::tenancy::auth_backends::AuthError::Database(_)
                | crate::tenancy::auth_backends::AuthError::Exec(_),
            ) => server_fault(StatusCode::INTERNAL_SERVER_ERROR, &err),
            #[cfg(feature = "auth_flows")]
            RustangoError::AuthFlow(crate::auth::flows::AuthFlowError::Database(_)) => {
                server_fault(StatusCode::INTERNAL_SERVER_ERROR, &err)
            }
            #[cfg(feature = "passwords")]
            RustangoError::Password(crate::auth::passwords::PasswordError::Busy) => {
                server_fault(StatusCode::SERVICE_UNAVAILABLE, &err)
            }
            #[cfg(feature = "api_keys")]
            RustangoError::ApiKey(crate::auth::api_keys::ApiKeyError::Busy) => {
                server_fault(StatusCode::SERVICE_UNAVAILABLE, &err)
            }

            // Validation: 422
            #[cfg(feature = "forms")]
            RustangoError::Forms(_) => ApiError::validation(msg),
            #[cfg(feature = "auth_flows")]
            RustangoError::AuthFlow(_) => ApiError::bad_request(msg),
            #[cfg(feature = "signed_url")]
            RustangoError::SignedUrl(_) => ApiError::bad_request(msg),

            // Auth: 401
            #[cfg(feature = "tenancy")]
            RustangoError::Auth(_) => ApiError::unauthorized(msg),

            // Bad input: 400
            #[cfg(feature = "admin")]
            RustangoError::IpFilter(_) => ApiError::bad_request(msg),

            // Server-side: 500. Hashing, JWT issue and env errors are the server's.
            other => server_fault(StatusCode::INTERNAL_SERVER_ERROR, &other),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A refused login keeps its own status and `Retry-After`, not a 401.
        #[cfg(feature = "tenancy")]
        #[test]
        fn a_refused_login_keeps_its_status_and_retry_after() {
            use crate::auth::login_throttle::LoginRefused;
            for (refused, status, retry) in [
                (
                    LoginRefused::Throttled {
                        retry_after_secs: 7,
                    },
                    StatusCode::TOO_MANY_REQUESTS,
                    "7",
                ),
                (LoginRefused::Busy, StatusCode::SERVICE_UNAVAILABLE, "1"),
            ] {
                let err: RustangoError =
                    crate::tenancy::auth_backends::AuthError::Refused(refused).into();
                let resp = err.into_response();
                assert_eq!(resp.status(), status, "{refused:?}");
                let got = resp.headers().get(axum::http::header::RETRY_AFTER);
                assert_eq!(
                    got.and_then(|v| v.to_str().ok()),
                    Some(retry),
                    "{refused:?}"
                );
            }
        }

        /// Server faults are 5xx and withhold their text (#1955).
        #[test]
        fn server_faults_are_5xx_and_opaque() {
            const LEAK: &str = "pg-prod-01.internal:5432 STRIPE_SECRET_KEY";
            let mut cases: Vec<(RustangoError, StatusCode)> = vec![(
                crate::env::EnvError::Missing("STRIPE_SECRET_KEY".into()).into(),
                StatusCode::INTERNAL_SERVER_ERROR,
            )];
            #[cfg(feature = "tenancy")]
            cases.extend([
                (
                    crate::tenancy::auth_backends::AuthError::Database(sqlx::Error::Protocol(
                        LEAK.into(),
                    ))
                    .into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                ),
                (
                    crate::tenancy::auth_backends::AuthError::Exec(crate::sql::ExecError::Driver(
                        sqlx::Error::Protocol(LEAK.into()),
                    ))
                    .into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                ),
                (
                    crate::tenancy::jwt_lifecycle::JwtIssueError::ReservedClaim(LEAK.into()).into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                ),
            ]);
            #[cfg(feature = "auth_flows")]
            cases.push((
                crate::auth::flows::AuthFlowError::Database(LEAK.into()).into(),
                StatusCode::INTERNAL_SERVER_ERROR,
            ));
            #[cfg(feature = "passwords")]
            cases.extend([
                (
                    crate::auth::passwords::PasswordError::Hash(LEAK.into()).into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                ),
                (
                    crate::auth::passwords::PasswordError::Busy.into(),
                    StatusCode::SERVICE_UNAVAILABLE,
                ),
            ]);
            #[cfg(feature = "api_keys")]
            cases.extend([
                (
                    crate::auth::api_keys::ApiKeyError::Hash(LEAK.into()).into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                ),
                (
                    crate::auth::api_keys::ApiKeyError::Busy.into(),
                    StatusCode::SERVICE_UNAVAILABLE,
                ),
            ]);
            let _g = crate::error::test_env::lock();
            crate::error::test_env::with(crate::error::DISCLOSE_ENV, None, || {
                for (err, want) in cases {
                    let what = format!("{err:?}");
                    let api = map_to_api_error(err);
                    assert_eq!(api.status, want, "{what}");
                    for marker in ["pg-prod-01", "5432", "STRIPE_SECRET_KEY"] {
                        assert!(!api.message.contains(marker), "{what}: {}", api.message);
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    /// No error repeats its `source()`'s text, so a chain prints each cause once.
    fn assert_each_cause_once(e: &(dyn std::error::Error + 'static)) {
        let mut level: &dyn std::error::Error = e;
        while let Some(src) = level.source() {
            let (outer, inner) = (level.to_string(), src.to_string());
            assert!(
                !outer.contains(&inner),
                "`{outer}` repeats its source `{inner}`"
            );
            level = src;
        }
    }

    #[test]
    fn a_chain_prints_each_cause_once() {
        let io = || std::io::Error::new(std::io::ErrorKind::NotFound, "gone away");
        let json = || serde_json::from_str::<i64>("x").unwrap_err();
        let exec = || crate::sql::ExecError::Driver(sqlx::Error::RowNotFound);
        let migrate = crate::migrate::MigrateError::Io(io());
        assert_eq!(display_chain(&migrate).to_string(), "gone away");
        assert_each_cause_once(&migrate);
        assert_each_cause_once(&crate::migrate::MigrateError::Json(json()));
        let audit = crate::sql::ExecError::AuditWrite {
            table: "t",
            source: Box::new(exec()),
        };
        assert_each_cause_once(&audit);
        assert_eq!(
            display_chain(&audit).to_string(),
            format!("`t` audit write failed: {}", exec())
        );
        assert_each_cause_once(&RustangoError::other_from(io()));
        assert_each_cause_once(&RustangoError::Sql(audit));
        assert_each_cause_once(&RustangoError::Migrate(crate::migrate::MigrateError::Io(
            io(),
        )));
        assert_each_cause_once(&RustangoError::Io(io()));
        #[cfg(feature = "config")]
        {
            let cfg = crate::config::ConfigError::Io {
                path: "config/default.toml".into(),
                source: io(),
            };
            assert_each_cause_once(&cfg);
            assert!(cfg.to_string().contains("config/default.toml"), "{cfg}");
        }
        #[cfg(feature = "template_views")]
        assert_each_cause_once(&crate::http::shortcuts::ShortcutError::Database(exec()));
        #[cfg(feature = "media")]
        assert_each_cause_once(&crate::media::MediaError::Db(sqlx::Error::RowNotFound));
        #[cfg(feature = "sessions")]
        assert_each_cause_once(&crate::auth::session_store::SessionError::Cache(
            crate::cache::CacheError::Connection("down".into()),
        ));
        #[cfg(feature = "tenancy")]
        {
            use crate::tenancy::SecretsError;
            assert_each_cause_once(&crate::tenancy::TenancyError::Secrets(
                SecretsError::Backend(Box::new(io())),
            ));
            assert_each_cause_once(&crate::tenancy::auth_backends::AuthError::Exec(exec()));
            assert_each_cause_once(&crate::tenancy::branding::BrandError::Storage(
                crate::storage::StorageError::NotFound("logo".into()),
            ));
        }
        #[cfg(feature = "uploads")]
        assert_each_cause_once(&crate::storage::uploads::UploadError::Storage(
            crate::storage::StorageError::NotFound("f".into()),
        ));
        #[cfg(feature = "_signing")]
        assert_each_cause_once(&crate::crypto::signing::LoadsError::Sign(
            crate::crypto::signing::SignError::BadSignature,
        ));
    }

    #[test]
    fn from_io_error_works() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        let e: RustangoError = io.into();
        assert!(matches!(e, RustangoError::Io(_)));
        assert_eq!(e.to_string(), "missing");
    }

    #[test]
    fn from_serde_error_works() {
        let res: Result<i64, _> = serde_json::from_str("not-json");
        let serde_err = res.unwrap_err();
        let e: RustangoError = serde_err.into();
        assert!(matches!(e, RustangoError::Serde(_)));
    }

    #[cfg(feature = "cache")]
    #[test]
    fn from_cache_error_works() {
        let e: RustangoError = crate::cache::CacheError::Connection("nope".into()).into();
        assert!(matches!(e, RustangoError::Cache(_)));
    }

    #[test]
    fn other_from_wraps_external() {
        #[derive(Debug)]
        struct Custom;
        impl std::fmt::Display for Custom {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "custom")
            }
        }
        impl std::error::Error for Custom {}

        let e = RustangoError::other_from(Custom);
        assert!(matches!(e, RustangoError::Other(_)));
        assert!(e.to_string().contains("custom"));
    }

    #[test]
    fn other_with_string_works() {
        let e = RustangoError::other("ad-hoc message");
        assert!(matches!(e, RustangoError::Other(_)));
        assert!(e.to_string().contains("ad-hoc message"));
    }

    #[test]
    fn source_chain_for_serde() {
        let res: Result<i64, _> = serde_json::from_str("not-json");
        let serde_err = res.unwrap_err();
        let e: RustangoError = serde_err.into();
        assert!(e.source().is_none(), "serde_json::Error has no cause");
        // A labelled variant hands out the wrapped error's cause, not the wrapped error.
        let inner = crate::sql::ExecError::AuditWrite {
            table: "t",
            source: Box::new(crate::sql::ExecError::Driver(sqlx::Error::RowNotFound)),
        };
        let wrapped_text = inner.to_string();
        let e = RustangoError::Sql(inner);
        assert_eq!(e.to_string(), wrapped_text);
        assert!(
            e.source().is_some(),
            "the wrapped error's cause stays reachable"
        );
    }

    #[test]
    fn rustango_result_alias_works() {
        fn returns() -> RustangoResult<i32> {
            Ok(42)
        }
        assert_eq!(returns().unwrap(), 42);
    }

    #[test]
    fn question_mark_propagates_io_error() {
        fn inner() -> RustangoResult<()> {
            std::fs::read_to_string("/no/such/file/exists/at/all/promise/12345").map(|_| ())?;
            Ok(())
        }
        let r = inner();
        assert!(matches!(r, Err(RustangoError::Io(_))));
    }

    #[cfg(feature = "admin")]
    #[test]
    fn into_response_maps_io_to_500() {
        use axum::response::IntoResponse;
        let io = std::io::Error::new(std::io::ErrorKind::Other, "boom");
        let e: RustangoError = io.into();
        let r = e.into_response();
        assert_eq!(r.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[cfg(all(feature = "admin", feature = "forms"))]
    #[test]
    fn into_response_maps_form_errors_to_422() {
        use axum::response::IntoResponse;
        let mut errs = crate::forms::FormErrors::default();
        errs.add("title", "required");
        let e: RustangoError = errs.into();
        let r = e.into_response();
        assert_eq!(r.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[cfg(all(feature = "admin", feature = "tenancy"))]
    #[test]
    fn into_response_maps_jwt_to_500() {
        use axum::response::IntoResponse;
        let jwt_err = crate::tenancy::jwt_lifecycle::JwtIssueError::ReservedClaim("sub".into());
        let e: RustangoError = jwt_err.into();
        let r = e.into_response();
        assert_eq!(r.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// A driver error of the shape sqlx actually produces.
    const DRIVER_ERROR: &str = "error returned from database: relation \
         \"tenant_billing_accounts\" violates unique constraint \
         \"uq_billing_stripe_customer\" (db=pg-prod-01.internal:5432)";

    /// Check `body` leaks none of the four details in `DRIVER_ERROR`.
    /// Each is checked on its own, because a body that leaked only
    /// the host would still differ from the whole string.
    ///
    /// The loop variable must stay named `marker`, not `secret`:
    /// CodeQL's `rust/cleartext-logging` keys on the name and flagged
    /// the assertion message. These are invented fixture fragments
    /// asserted absent, and nothing here is logged.
    fn assert_withholds(body: &str, what: &str) {
        for marker in [
            "tenant_billing_accounts",
            "uq_billing_stripe_customer",
            "pg-prod-01.internal",
            "5432",
        ] {
            assert!(!body.contains(marker), "{what} leaked `{marker}`: {body}");
        }
    }

    /// The case that matters: **no env var set**. That is what most
    /// deployments run, and it must withhold. Do not pin
    /// `RUSTANGO_ENV` here; that would test a different state.
    #[test]
    fn server_error_body_withholds_by_default_with_no_env_set() {
        let _g = test_env::lock();
        test_env::with(DISCLOSE_ENV, None, || {
            test_env::with("RUSTANGO_TEMPLATE_DEBUG", None, || {
                test_env::with("RUSTANGO_ENV", None, || {
                    let body = server_error_body("test", &DRIVER_ERROR);
                    assert_withholds(&body, "default 500 body");
                    assert_eq!(body, OPAQUE_SERVER_ERROR);
                });
            });
        });
    }

    /// #2032: the public helper withholds the driver text too.
    #[cfg(feature = "_axum")]
    #[test]
    fn public_server_error_withholds_the_cause() {
        let _g = test_env::lock();
        test_env::with(DISCLOSE_ENV, None, || {
            let (status, body) = server_error(DRIVER_ERROR);
            assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body, OPAQUE_SERVER_ERROR);
        });
    }

    /// The dev-overlay switch must not open the 5xx body. Unset
    /// `RUSTANGO_ENV` with `RUSTANGO_TEMPLATE_DEBUG=1` is the state
    /// where that mistake would show.
    #[test]
    fn the_template_debug_tier_does_not_open_the_5xx_body() {
        let _g = test_env::lock();
        test_env::with(DISCLOSE_ENV, None, || {
            test_env::with("RUSTANGO_TEMPLATE_DEBUG", Some("1"), || {
                test_env::with("RUSTANGO_ENV", None, || {
                    assert!(
                        debug_details_enabled(),
                        "precondition: the overlay tier is on in this state",
                    );
                    let body = server_error_body("test", &DRIVER_ERROR);
                    assert_withholds(&body, "body with the overlay tier on");
                });
            });
        });
    }

    #[test]
    fn server_error_body_withholds_driver_text_in_prod() {
        let _g = test_env::lock();
        test_env::with(DISCLOSE_ENV, None, || {
            test_env::with("RUSTANGO_TEMPLATE_DEBUG", None, || {
                test_env::with("RUSTANGO_ENV", Some("prod"), || {
                    let body = server_error_body("test", &DRIVER_ERROR);
                    assert_withholds(&body, "prod 500 body");
                    assert_eq!(body, OPAQUE_SERVER_ERROR);
                });
            });
        });
    }

    #[test]
    fn a_client_caused_4xx_does_not_claim_a_server_fault() {
        let _g = test_env::lock();
        test_env::with(DISCLOSE_ENV, None, || {
            let body = client_error_body("test", &DRIVER_ERROR, true);
            assert_withholds(&body, "default 400 body");
            assert_eq!(body, OPAQUE_CLIENT_ERROR);
            assert!(
                !body.contains("internal server error"),
                "a 400 must not report a server fault: {body}",
            );
        });
    }

    #[test]
    fn an_explicit_opt_in_still_shows_the_cause() {
        // The control: a `server_error_body` that always returned
        // the fixed string would pass every test above, and leave an
        // operator who opted in with nothing to debug.
        let _g = test_env::lock();
        test_env::with(DISCLOSE_ENV, Some("1"), || {
            test_env::with("RUSTANGO_TEMPLATE_DEBUG", None, || {
                test_env::with("RUSTANGO_ENV", Some("prod"), || {
                    let body = server_error_body("test", &DRIVER_ERROR);
                    assert!(
                        body.contains("uq_billing_stripe_customer"),
                        "an explicit opt-in must still show the cause: {body}",
                    );
                });
            });
        });
    }
}
