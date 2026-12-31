//! One JSON shape for every API error, so clients can parse them all
//! the same way. It follows RFC 7807 "Problem Details" loosely:
//!
//! ```json
//! {
//!   "error":   "validation_failed",
//!   "message": "title cannot be empty",
//!   "status":  422,
//!   "details": {"field": "title"}
//! }
//! ```
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::http::api_errors::ApiError;
//!
//! async fn create_post(body: Json<NewPost>) -> Result<Json<Post>, ApiError> {
//!     if body.title.is_empty() {
//!         return Err(ApiError::validation("title cannot be empty")
//!             .with_field("title"));
//!     }
//!     // ...
//! }
//! ```
//!
//! `ApiError` implements `IntoResponse`, so a handler returning
//! `Result<T, ApiError>` sends this shape on its own.
//!
//! The `message` and `details` go straight to the client. Keep
//! internal detail out of them: no SQL, stack traces, file paths or
//! secrets.

use crate::error::body;
#[cfg(any(feature = "admin", feature = "tenancy"))]
use crate::forms::FormErrors;
use crate::sql;
use crate::sql::{ExecError, RetryError};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::fmt;

macro_rules! error_codes {
    ($($(#[$doc:meta])+ $name:ident = $code:literal, $status:ident;)+) => {
        /// The `error` codes the framework sends, one status each. They are
        /// frozen for 1.x; new ones can be added. Any other 4xx has the code
        /// `error`. An app may send codes of its own with [`ApiError::new`].
        ///
        /// ```
        /// use rustango::http::api_errors::ErrorCode;
        ///
        /// let retry = match ErrorCode::parse("rate_limited") {
        ///     Some(ErrorCode::RateLimited | ErrorCode::ServiceUnavailable) => true,
        ///     _ => false,
        /// };
        /// assert!(retry);
        /// ```
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        pub enum ErrorCode { $($(#[$doc])+ $name,)+ }

        impl ErrorCode {
            /// Every code, ordered by status.
            pub const ALL: &'static [Self] = &[$(Self::$name,)+];

            /// The code as sent, such as `"not_found"`.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$name => $code,)+ }
            }

            /// The status the framework sends it with.
            #[must_use]
            pub const fn status(self) -> StatusCode {
                match self { $(Self::$name => StatusCode::$status,)+ }
            }
        }
    };
}

// The first code of a status is the one `ErrorCode::of_status` gives.
error_codes! {
    /// The request is malformed.
    BadRequest = "bad_request", BAD_REQUEST;
    /// No sign-in, or a credential that is not valid.
    Unauthorized = "unauthorized", UNAUTHORIZED;
    /// The sign-in needs a two-factor code.
    TotpRequired = "totp_required", UNAUTHORIZED;
    /// The two-factor code is wrong or was used before.
    TotpInvalid = "totp_invalid", UNAUTHORIZED;
    /// The caller may not do this.
    Forbidden = "forbidden", FORBIDDEN;
    /// The CSRF token or the `Origin` is wrong.
    CsrfFailed = "csrf_failed", FORBIDDEN;
    /// Nothing there, or nothing the caller may see.
    NotFound = "not_found", NOT_FOUND;
    /// The path exists, the method does not.
    MethodNotAllowed = "method_not_allowed", METHOD_NOT_ALLOWED;
    /// It clashes with a row that exists.
    Conflict = "conflict", CONFLICT;
    /// The first request with this idempotency key still runs.
    IdempotencyKeyInUse = "idempotency_key_in_use", CONFLICT;
    /// The body is over a limit.
    PayloadTooLarge = "payload_too_large", PAYLOAD_TOO_LARGE;
    /// The endpoint does not read this `Content-Type`.
    UnsupportedMediaType = "unsupported_media_type", UNSUPPORTED_MEDIA_TYPE;
    /// A field is missing or wrong; `details` names the fields.
    ValidationFailed = "validation_failed", UNPROCESSABLE_ENTITY;
    /// The idempotency key was used with another body.
    IdempotencyKeyReused = "idempotency_key_reused", UNPROCESSABLE_ENTITY;
    /// Too many requests; `Retry-After` says when to try again.
    RateLimited = "rate_limited", TOO_MANY_REQUESTS;
    /// The server failed; the cause is in its log.
    InternalError = "internal_error", INTERNAL_SERVER_ERROR;
    /// A service behind the server failed.
    BadGateway = "bad_gateway", BAD_GATEWAY;
    /// An outage or a lost conflict: the same request can work later.
    ServiceUnavailable = "service_unavailable", SERVICE_UNAVAILABLE;
    /// The request ran past its time limit.
    GatewayTimeout = "gateway_timeout", GATEWAY_TIMEOUT;
}

/// The code of a 4xx no [`ErrorCode`] names; read the status.
const OTHER_CLIENT_ERROR: &str = "error";

impl ErrorCode {
    /// The code `s` names, or `None` for one the framework does not send.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.as_str() == s)
    }

    /// The general code of `status`; `InternalError` for a 5xx without its
    /// own, `None` for any other status.
    #[must_use]
    pub fn of_status(status: StatusCode) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|c| c.status() == status)
            .or_else(|| status.is_server_error().then_some(Self::InternalError))
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An API error. Every field is sent to the client, except a 5xx
/// message, which is logged and replaced unless disclosure is on.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ApiError {
    status: StatusCode,
    code: String,
    message: String,
    details: Option<Value>,
    /// The message was written for the client: a 5xx sends it too.
    fixed: bool,
    /// Seconds for the `Retry-After` header.
    retry_after: Option<u64>,
}

impl ApiError {
    /// Build an error from a status, a code and a message.
    #[must_use]
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            details: None,
            fixed: false,
            retry_after: None,
        }
    }

    /// Build an error from one of the framework's codes, with its status.
    #[must_use]
    pub fn from_code(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::new(code.status(), code.as_str(), message)
    }

    /// A framework error whose constant message a client may see, 5xx
    /// included.
    #[must_use]
    pub(crate) fn fixed(status: StatusCode, message: &'static str) -> Self {
        Self {
            fixed: true,
            ..Self::from_status(status, message)
        }
    }

    /// A `503` with `Retry-After`, such as a maintenance note. `message` **is
    /// sent to the client**, so never put an error's text in it; for that, see
    /// [`logged`](Self::logged).
    ///
    /// ```
    /// use rustango::http::api_errors::ApiError;
    /// let e = ApiError::unavailable("back at 10:00", 600);
    /// assert_eq!(e.message(), "back at 10:00");
    /// ```
    #[must_use]
    pub fn unavailable(message: impl Into<String>, retry_after_secs: u64) -> Self {
        Self {
            fixed: true,
            ..Self::from_status(StatusCode::SERVICE_UNAVAILABLE, message)
        }
        .with_retry_after(retry_after_secs)
    }

    /// A failed read of something the request needs: a [`logged`](Self::logged)
    /// `503` with `Retry-After: 1`.
    #[cfg(any(
        feature = "admin",
        feature = "template_views",
        feature = "tenancy",
        feature = "sessions"
    ))]
    #[must_use]
    pub(crate) fn outage(context: &str, cause: impl fmt::Display) -> Self {
        Self::logged(StatusCode::SERVICE_UNAVAILABLE, context, cause).with_retry_after(1)
    }

    /// The same for a page, such as a sign-in whose user or second factor
    /// cannot be read: "try again", never a refusal.
    #[cfg(any(feature = "tenancy", feature = "admin"))]
    pub(crate) fn page_outage(context: &str, cause: impl fmt::Display) -> Response {
        crate::http::error_pages::with_page_words(Self::outage(context, cause).into_response())
    }

    /// The `413` for a body over a cap of `limit` bytes, where it is known.
    #[cfg(feature = "_axum")]
    #[must_use]
    pub(crate) fn too_large(limit: Option<usize>) -> Self {
        let e = Self::from_status(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
        match limit {
            Some(bytes) => e.with_details(json!({ "limit_bytes": bytes })),
            None => e,
        }
    }

    /// A failed database call: a lost conflict (deadlock, lock timeout,
    /// serialization failure, `SQLITE_BUSY`, no free connection) or a database
    /// that is away is a `503`, a
    /// duplicate key a `409`, any other value or constraint the database
    /// refuses `rejected`, the rest a `500`. Driver text is logged, not sent.
    #[must_use]
    pub(crate) fn database(context: &str, e: &ExecError, rejected: StatusCode) -> Self {
        if let Some(later) = Self::try_later(context, e) {
            return later;
        }
        let status = if e.is_unique_violation() {
            StatusCode::CONFLICT
        } else if e.is_refused_value() {
            rejected
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        if status.is_server_error() {
            return Self::logged(status, context, e);
        }
        let logged = body::client_error_body(context, e, true);
        #[cfg(all(feature = "_dynmodels", any(feature = "admin", feature = "tenancy")))]
        if let Some(rule) = sql::broken_rule_here(e) {
            return Self::broken_rule(&rule.columns, rule.message(), status);
        }
        Self::from_status(status, logged)
    }

    /// A value the client sent breaks a rule of the table. A rule of one column
    /// is that field's error, as a refused choice is; else `status`.
    #[cfg(all(feature = "_dynmodels", any(feature = "admin", feature = "tenancy")))]
    pub(crate) fn broken_rule(columns: &[String], message: String, status: StatusCode) -> Self {
        let [column] = columns else {
            return Self::from_status(status, message);
        };
        Self::field(column, message)
    }

    /// The `422` for the errors of a form, by field.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn invalid(errs: &FormErrors) -> Self {
        Self::validation("invalid input").with_details(errs.to_details())
    }

    /// [`Self::invalid`] with one error.
    #[cfg(all(feature = "_dynmodels", any(feature = "admin", feature = "tenancy")))]
    pub(crate) fn field(name: &str, message: String) -> Self {
        let mut errs = FormErrors::default();
        errs.add(name, message);
        Self::invalid(&errs)
    }

    /// The `503` for an error that carries a lost conflict or a database that
    /// is away; `None` for any other.
    pub(crate) fn try_later<E>(context: &str, e: &E) -> Option<Self>
    where
        E: RetryError + fmt::Display,
    {
        let exec = e.exec_error();
        if let Some(exec) = exec {
            sql::note_stale(exec);
        }
        if e.is_transient() || exec.is_some_and(ExecError::is_lock_wait) {
            tracing::warn!(target: "rustango::error", context, error = %e, "lost a conflict; answered 503");
            return Some(Self::unavailable("conflict, try again", 1));
        }
        if e.__is_outage() {
            tracing::error!(target: "rustango::error", context, error = %e, "database away; answered 503");
            return Some(Self::unavailable(
                "the database is not available, try again",
                1,
            ));
        }
        None
    }

    /// A failure the client did not cause: [`Self::try_later`], else a logged `500`.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn fault<E>(context: &str, e: &E) -> Self
    where
        E: RetryError + fmt::Display,
    {
        Self::try_later(context, e)
            .unwrap_or_else(|| Self::logged(StatusCode::INTERNAL_SERVER_ERROR, context, e))
    }

    /// The same for a page: its `500` is plain text.
    #[cfg(any(feature = "admin", feature = "template_views", feature = "tenancy"))]
    pub(crate) fn page_fault<E>(context: &str, e: &E) -> Response
    where
        E: RetryError + fmt::Display,
    {
        match Self::try_later(context, e) {
            Some(later) => crate::http::error_pages::with_page_words(later.into_response()),
            None => (
                StatusCode::INTERNAL_SERVER_ERROR,
                body::server_error_body(context, e),
            )
                .into_response(),
        }
    }

    /// Reword the message, such as to name the bulk entry it is about.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[must_use]
    pub(crate) fn map_message(mut self, f: impl FnOnce(&str) -> String) -> Self {
        self.message = f(&self.message);
        self
    }

    /// Send `Retry-After: secs` with the error.
    #[must_use]
    pub fn with_retry_after(mut self, secs: u64) -> Self {
        self.retry_after = Some(secs);
        self
    }

    /// The HTTP status.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The machine-readable code, such as `"validation_failed"`.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// The human-readable message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The `details` payload, if any.
    #[must_use]
    pub fn details(&self) -> Option<&Value> {
        self.details.as_ref()
    }

    /// Attach a `details` payload, such as a map of field errors.
    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Shorthand for details of `{"field": "..."}`.
    #[must_use]
    pub fn with_field(self, field: impl Into<String>) -> Self {
        self.with_details(json!({"field": field.into()}))
    }

    /// Build an error with the canonical code for `status`, so every
    /// framework surface names the same status the same way.
    #[must_use]
    pub fn from_status(status: StatusCode, message: impl Into<String>) -> Self {
        let code = ErrorCode::of_status(status).map_or(OTHER_CLIENT_ERROR, ErrorCode::as_str);
        Self::new(status, code, message)
    }

    /// [`from_status`](Self::from_status), except a 5xx goes through
    /// `error::server_error_body`: logged under `context`, and sent only
    /// when `RUSTANGO_DISCLOSE_ERRORS` allows it.
    #[must_use]
    pub fn logged(status: StatusCode, context: &str, message: impl fmt::Display) -> Self {
        if status.is_server_error() {
            Self::from_status(status, body::server_error_body(context, &message))
        } else {
            Self::from_status(status, message.to_string())
        }
    }

    // ---------------------------------------------------------------- presets

    /// `400 Bad Request` — `code = "bad_request"`.
    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::BAD_REQUEST, message)
    }

    /// `401 Unauthorized` — `code = "unauthorized"`.
    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::UNAUTHORIZED, message)
    }

    /// `403 Forbidden` — `code = "forbidden"`.
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::FORBIDDEN, message)
    }

    /// `404 Not Found` — `code = "not_found"`.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::NOT_FOUND, message)
    }

    /// `409 Conflict` — `code = "conflict"`.
    #[must_use]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::CONFLICT, message)
    }

    /// `422 Unprocessable Entity` — `code = "validation_failed"`.
    #[must_use]
    pub fn validation(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    /// `429 Too Many Requests` — `code = "rate_limited"`.
    #[must_use]
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::TOO_MANY_REQUESTS, message)
    }

    /// A finished `429` response with `Retry-After`, as every rate
    /// limiter sends it.
    #[must_use]
    pub fn rate_limited_response(message: impl Into<String>, retry_after_secs: u64) -> Response {
        let message = message.into();
        // The words let an error page dress this JSON for a browser.
        let words = crate::http::error_pages::Message::new(message.clone());
        (
            words,
            Self::rate_limited(message)
                .with_details(json!({ "retry_after": retry_after_secs }))
                .with_retry_after(retry_after_secs),
        )
            .into_response()
    }

    /// `500 Internal Server Error` — `code = "internal_error"`.
    /// The client gets a generic text and the log gets `message`.
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::INTERNAL_SERVER_ERROR, message)
    }

    /// `503 Service Unavailable` — `code = "service_unavailable"`.
    /// The client gets a generic text and the log gets `message`; to send
    /// your own text, use [`unavailable`](Self::unavailable).
    #[must_use]
    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self::from_status(StatusCode::SERVICE_UNAVAILABLE, message)
    }

    /// The `503` with `Retry-After: 1` a check set to `OnStoreError::Deny`
    /// sends while its cache is down.
    #[cfg(all(feature = "cache", any(feature = "hmac-auth", feature = "admin")))]
    pub(crate) fn store_unavailable_response() -> Response {
        Self::unavailable("temporarily unavailable, try again", 1).into_response()
    }

    /// What a client may see: an app's 5xx message is logged and becomes fixed
    /// text unless disclosure is on. `details` is kept; code puts it there on
    /// purpose. A second call changes nothing.
    pub(crate) fn for_client(mut self) -> Self {
        if self.status.is_server_error() && !self.fixed && !body::disclose_server_errors() {
            let opaque = body::OPAQUE_SERVER_ERROR;
            let sent = self
                .status
                .canonical_reason()
                .map_or_else(|| opaque.to_owned(), str::to_ascii_lowercase);
            // `logged` wrote its cause already and left the opaque text.
            if self.message != sent && !self.message.ends_with(opaque) {
                tracing::error!(
                    target: "rustango::error",
                    status = self.status.as_u16(),
                    error = %self.message,
                    "server error"
                );
            }
            self.message = sent;
        }
        self
    }

    /// A refusal in plain text, tagged so the app's error format renders it.
    /// The tag's message is capped, since it can quote the request.
    #[cfg(any(
        feature = "admin",
        feature = "template_views",
        feature = "csrf",
        feature = "_http_layers"
    ))]
    pub(crate) fn rejection(status: StatusCode, text: &str) -> Response {
        let cap = crate::http::error_pages::MAX_MESSAGE_BYTES;
        let short = match text.char_indices().find(|(i, _)| *i >= cap) {
            Some((i, _)) => &text[..i],
            None => text,
        };
        crate::http::error_format::tagged(
            (status, text.to_owned()).into_response(),
            Self::from_status(status, short.trim()),
        )
    }

    /// A request body that did not arrive; one over the limit is said in words
    /// a visitor reads.
    #[cfg(any(feature = "admin", feature = "template_views", feature = "csrf"))]
    pub(crate) fn refused_body(status: StatusCode, text: &str) -> Response {
        let text = match status {
            StatusCode::PAYLOAD_TOO_LARGE => "This is too large to send. Send less at once.",
            _ => text,
        };
        Self::rejection(status, text)
    }

    /// Render the error as JSON, without building a response.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut body = json!({
            "error":   self.code,
            "message": self.message,
            "status":  self.status.as_u16(),
        });
        if let Some(details) = &self.details {
            body.as_object_mut()
                .unwrap()
                .insert("details".into(), details.clone());
        }
        body
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}: {}", self.status, self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

/// Tagged, so the error renderer can answer it in the app's format. The
/// body is the same with and without the renderer.
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let err = self.for_client();
        let mut resp = (err.status, Json(err.to_json())).into_response();
        if let Some(secs) = err.retry_after {
            resp.headers_mut()
                .insert(axum::http::header::RETRY_AFTER, secs.into());
        }
        resp.extensions_mut()
            .insert(crate::http::error_format::FrameworkError(err));
        resp
    }
}

/// Read `body` whole, or the answer to send instead: `413` past `cap`, `400`
/// when the stream broke.
#[cfg_attr(not(any(feature = "admin", feature = "hmac-auth")), allow(dead_code))]
pub(crate) async fn read_or_refuse(
    body: axum::body::Body,
    cap: usize,
) -> Result<axum::body::Bytes, Response> {
    axum::body::to_bytes(body, cap).await.map_err(|e| {
        if crate::http::body::over_cap(&e) {
            return too_large();
        }
        ApiError::bad_request("request body could not be read").into_response()
    })
}

/// The `413` of [`read_or_refuse`], for a body that says its size up front.
#[cfg_attr(not(any(feature = "admin", feature = "hmac-auth")), allow(dead_code))]
pub(crate) fn too_large() -> Response {
    ApiError::from_code(ErrorCode::PayloadTooLarge, "request body too large").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::test_env;
    use axum::http::header;

    #[test]
    fn json_shape_includes_required_fields() {
        let e = ApiError::not_found("post not found");
        let j = e.to_json();
        assert_eq!(j["error"], "not_found");
        assert_eq!(j["message"], "post not found");
        assert_eq!(j["status"], 404);
        assert!(j.get("details").is_none());
    }

    #[test]
    fn details_field_when_provided() {
        let e = ApiError::validation("invalid").with_field("email");
        let j = e.to_json();
        assert_eq!(j["details"]["field"], "email");
    }

    #[test]
    fn presets_carry_correct_status() {
        assert_eq!(ApiError::bad_request("x").status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            ApiError::unauthorized("x").status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(ApiError::forbidden("x").status(), StatusCode::FORBIDDEN);
        assert_eq!(ApiError::not_found("x").status(), StatusCode::NOT_FOUND);
        assert_eq!(ApiError::conflict("x").status(), StatusCode::CONFLICT);
        assert_eq!(
            ApiError::validation("x").status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            ApiError::rate_limited("x").status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            ApiError::internal("x").status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            ApiError::service_unavailable("x").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn presets_use_canonical_codes() {
        assert_eq!(ApiError::bad_request("x").code(), "bad_request");
        assert_eq!(ApiError::not_found("x").code(), "not_found");
        assert_eq!(ApiError::validation("x").code(), "validation_failed");
        assert_eq!(ApiError::rate_limited("x").code(), "rate_limited");
        assert_eq!(ApiError::internal("x").code(), "internal_error");
    }

    #[test]
    fn display_format_is_human_readable() {
        let e = ApiError::not_found("user 42 not found");
        let s = format!("{e}");
        assert!(s.contains("404"));
        assert!(s.contains("not_found"));
        assert!(s.contains("user 42 not found"));
    }

    #[test]
    fn with_details_overrides_field() {
        let e = ApiError::validation("invalid")
            .with_field("title") // sets details
            .with_details(json!({"custom": true})); // overrides
        assert!(e.details().unwrap().get("custom").is_some());
    }

    /// A driver message names the schema; a 5xx must not send it.
    #[test]
    fn logged_hides_a_server_errors_cause_but_not_a_client_errors() {
        let _env = test_env::lock();
        test_env::with("RUSTANGO_DISCLOSE_ERRORS", None, || {
            let e = ApiError::logged(
                StatusCode::INTERNAL_SERVER_ERROR,
                "test",
                "relation \"users\" missing",
            );
            assert_eq!(e.code(), "internal_error");
            assert!(!e.message().contains("users"), "{e}");
        });

        let e = ApiError::logged(StatusCode::BAD_REQUEST, "test", "invalid cursor");
        assert_eq!(e.code(), "bad_request");
        assert_eq!(e.message(), "invalid cursor");
    }

    #[test]
    fn too_many_requests_sets_retry_after() {
        let r = ApiError::rate_limited_response("slow down", 7);
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(r.headers()[header::RETRY_AFTER], "7");
    }

    /// A 5xx text is the log's, on a router without the renderer too; a
    /// constant of the framework and its `Retry-After` are kept.
    #[tokio::test]
    async fn a_5xx_text_never_leaves_a_bare_router() {
        let _env = test_env::lock();
        let sent = |e: ApiError| async {
            let r = e.into_response();
            let retry = r.headers().get(header::RETRY_AFTER).cloned();
            let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
            let v: Value = serde_json::from_slice(&b).unwrap();
            (v["message"].as_str().unwrap().to_owned(), retry)
        };
        let (text, retry) = sent(ApiError::internal("db: password=hunter2")).await;
        assert_eq!((text.as_str(), retry), ("internal server error", None));
        let (text, retry) = sent(ApiError::unavailable("busy, try again", 3)).await;
        assert_eq!(text, "busy, try again");
        assert_eq!(retry.unwrap(), "3");
        let note = format!("back at {}", "10:00");
        let (text, _) = sent(ApiError::unavailable(note, 600)).await;
        assert_eq!(text, "back at 10:00");
        let (text, _) = sent(ApiError::bad_request("no such filter")).await;
        assert_eq!(text, "no such filter");
    }

    #[test]
    fn every_status_has_one_general_code() {
        let code = |s: u16| ApiError::from_status(StatusCode::from_u16(s).unwrap(), "x").code;
        for (status, want) in [
            (401, "unauthorized"),
            (403, "forbidden"),
            (409, "conflict"),
            (422, "validation_failed"),
            (410, "error"),
            (501, "internal_error"),
            (504, "gateway_timeout"),
        ] {
            assert_eq!(code(status), want, "{status}");
        }
        for c in ErrorCode::ALL {
            assert_eq!(ErrorCode::parse(c.as_str()), Some(*c));
        }
    }

    /// A rejection can quote the request; its message is capped on a
    /// char boundary.
    #[cfg(any(feature = "admin", feature = "template_views", feature = "tenancy"))]
    #[test]
    fn a_rejection_message_is_capped() {
        let r = ApiError::rejection(StatusCode::BAD_REQUEST, &"é".repeat(5000));
        let tag = r
            .extensions()
            .get::<crate::http::error_format::FrameworkError>()
            .expect("tagged");
        assert!(tag.0.message().len() <= crate::http::error_pages::MAX_MESSAGE_BYTES);
        assert!(tag.0.message().starts_with('é'));
    }

    #[test]
    fn into_response_has_correct_status() {
        let e = ApiError::forbidden("nope");
        let r = e.into_response();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }
}
