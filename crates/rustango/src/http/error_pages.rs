//! HTML error pages: one layer that dresses every 4xx/5xx of an app.
//!
//! ```ignore
//! use rustango::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _, PageError};
//!
//! async fn edit() -> Result<String, PageError> {
//!     Err(PageError::forbidden("Ask an admin for the editor role."))
//! }
//!
//! let app = Router::new()
//!     .route("/edit", get(edit))
//!     .fallback(rustango::http::error_pages::not_found)
//!     .error_pages(ErrorPagesLayer::new().templates(tera.clone()));
//! ```
//!
//! Who asked decides the body:
//!
//! - a browser navigating (`Accept: text/html`) gets a full page;
//! - htmx (`HX-Request`) gets a fragment, with `HX-Retarget` / `HX-Reswap`;
//! - any other client gets the body unchanged, or the [`Message`](crate::http::error_pages::Message) as plain
//!   text when the body is empty.
//!
//! JSON bodies pass through unless they carry a [`Message`](crate::http::error_pages::Message) and a browser
//! asked. `HEAD`, non-text bodies and responses marked [`KeepBody`](crate::http::error_pages::KeepBody) always
//! pass through. A 5xx shows generic text unless `RUSTANGO_DISCLOSE_ERRORS`
//! is set, the same policy as every other 5xx body.
//!
//! Templates come from the Tera you pass; the first that exists wins:
//! `errors/{code}.html`, `errors/{4|5}xx.html`, `errors/default.html`, then
//! the built-in page. htmx fragments use `errors/partial.html`, then the
//! built-in one. Context: `code`, `title`, `message`, `path`, `user`
//! (`{username, is_superuser}` or null, with `tenancy`), `username`,
//! `is_superuser`, `csrf_token`, `csrf_input`, `csp_nonce` and the
//! `brand_*` keys. A template that fails to render falls back to the
//! built-in page.

use axum::response::{IntoResponse, IntoResponseParts, Response, ResponseParts};

/// A message for the user on an error response, for the error page to
/// show. On a 5xx it is shown only when error disclosure is on.
///
/// ```ignore
/// (StatusCode::FORBIDDEN, rustango::http::error_pages::Message::new("Ask Bob for access."))
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message(pub String);

impl Message {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl IntoResponseParts for Message {
    type Error = std::convert::Infallible;

    fn into_response_parts(self, mut res: ResponseParts) -> Result<ResponseParts, Self::Error> {
        res.extensions_mut().insert(self);
        Ok(res)
    }
}

/// An empty body carrying the message: `(StatusCode::GONE, Message::new("…"))`.
impl IntoResponse for Message {
    fn into_response(self) -> Response {
        let mut res = ().into_response();
        res.extensions_mut().insert(self);
        res
    }
}

/// Largest error message read from a body or kept from a rejection.
#[cfg(any(
    feature = "admin",
    feature = "template_views",
    feature = "tenancy",
    feature = "admin-sso",
    feature = "csrf"
))]
pub(crate) const MAX_MESSAGE_BYTES: usize = 2048;

/// Drop the old body's length, encoding, validators and range, for a
/// layer that swaps the body.
pub(crate) fn strip_body_headers(headers: &mut axum::http::HeaderMap) {
    use axum::http::header;
    for h in [
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
        header::CONTENT_TYPE,
        header::ETAG,
        header::LAST_MODIFIED,
        header::CONTENT_RANGE,
    ] {
        headers.remove(h);
    }
}

/// Marks a response whose error body the handler made on purpose; the
/// error-pages layer leaves it as it is.
#[derive(Debug, Clone, Copy, Default)]
pub struct KeepBody;

impl IntoResponseParts for KeepBody {
    type Error = std::convert::Infallible;

    fn into_response_parts(self, mut res: ResponseParts) -> Result<ResponseParts, Self::Error> {
        res.extensions_mut().insert(self);
        Ok(res)
    }
}

/// Give a framework JSON error a [`Message`], so a browser that loads it as
/// a page sees an error page. For routes that serve pages, not for an API.
/// A response with its own words, or that is no JSON error, stays as it is.
#[cfg(any(
    feature = "admin",
    feature = "template_views",
    feature = "tenancy",
    feature = "_http_layers"
))]
pub(crate) fn with_page_words(mut res: Response) -> Response {
    let json = res
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .is_some_and(|ct| ct.as_bytes().starts_with(b"application/json"));
    if !json || res.extensions().get::<Message>().is_some() {
        return res;
    }
    let Some(crate::http::error_format::FrameworkError(err)) = res.extensions().get() else {
        return res;
    };
    // "not found" and "permission denied" say less than the status's words.
    let words = match err.status().as_u16() {
        401 | 403 | 404 => error_words(err.status()).1,
        _ => err.message(),
    };
    let words = Message::new(words);
    res.extensions_mut().insert(words);
    res
}

/// Marks every HTML 4xx/5xx of a framework router as [`KeepBody`]: such a
/// page (a form re-shown with its error) is rendered on purpose. Its JSON
/// errors get [`with_page_words`].
#[cfg(feature = "admin")]
pub(crate) fn own_pages<S: Clone + Send + Sync + 'static>(
    router: axum::Router<S>,
) -> axum::Router<S> {
    router.layer(axum::middleware::map_response(
        |mut res: Response| async move {
            keep_own_page(&mut res);
            with_page_words(res)
        },
    ))
}

/// [`KeepBody`] on `res` when it is an HTML error page.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn keep_own_page(res: &mut Response) {
    let status = res.status();
    let html = res
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.trim_start()
                .to_ascii_lowercase()
                .starts_with("text/html")
        });
    if html && (status.is_client_error() || status.is_server_error()) {
        res.extensions_mut().insert(KeepBody);
    }
}

/// Whether the client takes an HTML page (`Accept: text/html`).
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn accepts_html(headers: &axum::http::HeaderMap) -> bool {
    accept_mentions(headers, "text/html")
}

/// Whether an `Accept` header holds `text`, in any case. Runs on every
/// request, so it copies nothing.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn accept_mentions(headers: &axum::http::HeaderMap, text: &str) -> bool {
    headers.get_all(axum::http::header::ACCEPT).iter().any(|v| {
        v.as_bytes()
            .windows(text.len())
            .any(|w| w.eq_ignore_ascii_case(text.as_bytes()))
    })
}

/// Whether a browser loads this as a page: a link, the address bar, a form
/// or a frame. Browsers say so in `Sec-Fetch-*`; without them (plain HTTP,
/// old browsers) `Accept` has to do.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn is_page_load(headers: &axum::http::HeaderMap) -> bool {
    let is = |name: &str, wanted: &[&str]| {
        headers.get(name).is_none_or(|v| {
            v.to_str()
                .is_ok_and(|v| wanted.iter().any(|w| v.eq_ignore_ascii_case(w)))
        })
    };
    accepts_html(headers)
        && !accept_mentions(headers, "json")
        && !headers.contains_key("hx-request")
        && !headers.contains_key("x-requested-with")
        && is("sec-fetch-mode", &["navigate"])
        && is("sec-fetch-dest", &["document", "iframe", "frame"])
}

/// A handler error for the error page: a 4xx carries its message, a
/// 5xx logs its cause and keeps it out of the body (unless disclosed).
#[derive(Debug)]
pub struct PageError {
    status: axum::http::StatusCode,
    message: String,
}

impl PageError {
    /// `status` with a user-facing `message`. A 5xx goes through
    /// [`Self::server`], so its text is logged and withheld.
    #[must_use]
    pub fn new(status: axum::http::StatusCode, message: impl Into<String>) -> Self {
        let message = message.into();
        if status.is_server_error() {
            let mut e = Self::server(message);
            e.status = status;
            return e;
        }
        Self { status, message }
    }

    /// A logged `500`; the body is the opaque server-error text.
    #[must_use]
    pub fn server(cause: impl std::fmt::Display) -> Self {
        Self {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            message: crate::error::body::server_error_body("errors::PageError", &cause),
        }
    }

    /// `404` with a message.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(axum::http::StatusCode::NOT_FOUND, message)
    }

    /// `403` with a message.
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(axum::http::StatusCode::FORBIDDEN, message)
    }

    /// The status this error renders with.
    #[must_use]
    pub fn status(&self) -> axum::http::StatusCode {
        self.status
    }
}

impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl IntoResponse for PageError {
    /// The message as a plain-text body, and as [`Message`] for the page.
    fn into_response(self) -> Response {
        let body = self.message.clone();
        (self.status, Message(self.message), body).into_response()
    }
}

/// Unknown paths, as a 404 for the layer to dress:
/// `.fallback(rustango::http::error_pages::not_found)`.
pub async fn not_found() -> axum::http::StatusCode {
    axum::http::StatusCode::NOT_FOUND
}

/// Title, and the message when there is no better one, for a status.
#[must_use]
pub fn error_words(status: axum::http::StatusCode) -> (&'static str, &'static str) {
    match status.as_u16() {
        401 => (
            "Please sign in",
            "Your session has ended. Sign in again to continue.",
        ),
        403 => (
            "Not allowed",
            "You don't have permission for this. Ask an admin for a role that includes it.",
        ),
        404 => (
            "Not found",
            "This page doesn't exist, or it was moved or deleted.",
        ),
        405 => (
            "Not supported",
            "This address doesn't accept that kind of request.",
        ),
        408 | 504 => (
            "Took too long",
            "The request timed out. Try again in a moment.",
        ),
        413 => (
            "Too large",
            "That upload is bigger than the server accepts.",
        ),
        422 => (
            "Can't do that",
            "The request couldn't be processed. Check what you entered.",
        ),
        429 => (
            "Slow down",
            "Too many requests. Wait a moment and try again.",
        ),
        503 => (
            "Not available",
            "This is not available right now. Try again in a moment.",
        ),
        s if s >= 500 => (
            "Something went wrong",
            "That failed on our side. It has been logged; try again in a moment.",
        ),
        _ => ("Request failed", "The request couldn't be completed."),
    }
}

#[cfg(feature = "template_views")]
pub(crate) mod layer;
#[cfg(feature = "template_views")]
pub use layer::{ErrorPagesLayer, ErrorPagesRouterExt};
