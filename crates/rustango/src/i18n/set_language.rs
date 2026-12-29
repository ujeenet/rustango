//! The language switch: a `POST` that remembers the visitor's choice in the
//! cookie [`LocaleMiddleware`] reads, then sends the browser back.
//!
//! ```
//! use axum::{routing::get, Router};
//! use rustango::i18n::{middleware::LocaleMiddleware, set_language_router};
//!
//! let app: Router = Router::new()
//!     .route("/", get(|| async { "hello" }))
//!     .merge(set_language_router(&["en", "fr"]))
//!     .layer(LocaleMiddleware::new(&["en", "fr"]));
//! ```
//!
//! ```html
//! <form method="post" action="/set-language">
//!   {{ csrf_input | safe }}
//!   <input type="hidden" name="next" value="/about">
//!   <button name="lang" value="fr">français</button>
//! </form>
//! ```

use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::post;
use axum::{Extension, Router};

use super::middleware::LocaleMiddleware;
use super::Locale;

/// Where [`set_language_router`] answers.
pub const SET_LANGUAGE_PATH: &str = "/set-language";

/// The choice lasts a year.
const COOKIE_TTL_SECS: i64 = 365 * 24 * 60 * 60;

/// `POST /set-language` with `lang` and `next`: set the language cookie, then
/// `303` to `next`.
///
/// - `lang` must be one of `languages` (`pt_BR` and `pt-br` are the same);
///   anything else is a `400`.
/// - `next` must be a path of this site; anything else, or none, goes to `/`.
/// - The cookie has the name of the [`LocaleMiddleware`] around this router, so
///   merge it before you add that layer. It is `HttpOnly`, `SameSite=Lax`, and
///   `Secure` as [`secure_cookies`](crate::auth::signed_cookie::secure_cookies) says.
///
/// Your app's CSRF layer checks it like any other form.
///
/// # Panics
/// When a language is no tag of letters, digits, `-` and `_`.
#[must_use]
pub fn set_language_router(languages: &[&str]) -> Router {
    for code in languages {
        assert!(
            is_tag(code),
            "set_language_router: `{code}` is no language code"
        );
    }
    let languages: Arc<[Locale]> = languages.iter().map(|l| Locale::new(*l)).collect();
    Router::new()
        .route(SET_LANGUAGE_PATH, post(set_language))
        .with_state(languages)
}

/// Safe in a cookie as it is.
fn is_tag(code: &str) -> bool {
    !code.is_empty()
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[derive(serde::Deserialize)]
struct Choice {
    lang: String,
    #[serde(default)]
    next: String,
}

async fn set_language(
    State(languages): State<Arc<[Locale]>>,
    middleware: Option<Extension<LocaleMiddleware>>,
    crate::http::Form(choice): crate::http::Form<Choice>,
) -> Response {
    let lang = Locale::new(choice.lang.trim());
    let middleware = middleware.map_or_else(|| LocaleMiddleware::new(&[]), |Extension(m)| m);
    if !languages.contains(&lang) {
        let refused =
            crate::http::api_errors::ApiError::bad_request("this language is not offered");
        return crate::http::error_pages::with_page_words(refused.into_response());
    }
    let Some(cookie_name) = middleware.cookie() else {
        let body = crate::error::body::server_error_body(
            "i18n::set_language",
            &"LocaleMiddleware reads no cookie, so the choice cannot be kept",
        );
        return (StatusCode::INTERNAL_SERVER_ERROR, body).into_response();
    };
    let cookie = crate::auth::signed_cookie::console_cookie(
        cookie_name,
        lang.as_str(),
        "/",
        COOKIE_TTL_SECS,
    );
    let next = crate::http::local_path::safe_next(&choice.next).unwrap_or_else(|| "/".to_owned());
    ([(header::SET_COOKIE, cookie)], Redirect::to(&next)).into_response()
}
