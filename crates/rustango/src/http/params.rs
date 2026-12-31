//! Method-adaptive params extractor: one handler serves `GET /x?a=1` and
//! `QUERY /x` with body `a=1`.
//!
//! [`Params<T>`] reads `T` from the querystring on GET/HEAD and from the
//! body on QUERY (RFC 10008), so a search or filter endpoint takes either
//! transport with no branching in the handler:
//!
//! ```ignore
//! use rustango::http::params::Params;
//! use rustango::http::query_string::QueryRouterExt;
//! use axum::routing::get;
//! use serde::Deserialize;
//!
//! #[derive(Deserialize)]
//! struct Search { q: String, page: Option<u32> }
//!
//! async fn search(Params(s): Params<Search>) -> String {
//!     format!("q={} page={:?}", s.q, s.page)
//! }
//!
//! // One handler, both transports.
//! let app = axum::Router::new().route("/search", get(search).query(search));
//! ```
//!
//! On QUERY the body is parsed by `Content-Type`:
//! - `application/x-www-form-urlencoded`, or no `Content-Type` → the same
//!   `serde_urlencoded` path as the querystring, so `T` deserializes the
//!   same way on both transports.
//! - `application/json`, or any `…+json` suffix → `serde_json`.
//! - anything else → `415 Unsupported Media Type`.
//!
//! A NUL byte in a key or value is a `400` on either transport. Any other
//! method gets `405`. Body size is capped upstream by the
//! body-limit layer.
//!
//! ## Arrays and nested criteria
//!
//! The urlencoded path is flat and single-value, like axum's
//! [`Query`](axum::extract::Query) and [`Form`](axum::extract::Form): it
//! cannot express nesting, and a repeated key (`?tag=a&tag=b`) is a
//! `duplicate field` error, not a `Vec`. For arrays or nesting, send a
//! JSON body on QUERY.
//!
//! [`Params<T>`]: crate::http::params::Params

use crate::http::content_negotiation;
use crate::query::list_params::{self, NulInValue};
use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use std::fmt;

use crate::http::api_errors::{ApiError, ErrorCode};

/// Extractor that reads `T` from the querystring on GET/HEAD and from the
/// request body on QUERY. See the [module docs](self).
pub struct Params<T>(pub T);

impl<T, S> FromRequest<S> for Params<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ParamsRejection;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let method = req.method().clone();

        if method == Method::GET || method == Method::HEAD {
            let query = req.uri().query().unwrap_or_default();
            list_params::reject_nul_urlencoded(query.as_bytes())?;
            // Querystring parse failure → 400, matching axum's `Query`.
            let value = serde_urlencoded::from_str(query)
                .map_err(|e| ParamsRejection::DeserializeQuery(e.to_string()))?;
            return Ok(Params(value));
        }

        if method == *crate::http::query_string::QUERY {
            // Read Content-Type first: `Bytes::from_request` consumes `req`.
            let kind = BodyKind::of(req.headers())?;
            let bytes = Bytes::from_request(req, state)
                .await
                .map_err(|e| ParamsRejection::BodyRead(Box::new(e.into_response())))?;
            return kind.parse(&bytes).map(Params);
        }

        Err(ParamsRejection::MethodNotAllowed)
    }
}

/// How a QUERY request body should be parsed, resolved from `Content-Type`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyKind {
    UrlEncoded,
    Json,
}

impl BodyKind {
    /// Classify a QUERY body by its `Content-Type`; unsupported types get
    /// `415`. A missing header means urlencoded, like an HTML form post. A
    /// header that is present but unreadable is a 415, never a silent
    /// downgrade to urlencoded.
    pub(crate) fn of(headers: &HeaderMap) -> Result<Self, ParamsRejection> {
        let Some(ct) = headers.get(CONTENT_TYPE) else {
            return Ok(Self::UrlEncoded);
        };
        let Ok(ct_str) = ct.to_str() else {
            return Err(ParamsRejection::UnsupportedMediaType(
                "<non-ascii Content-Type>".to_owned(),
            ));
        };
        let essence = content_negotiation::media_type(ct_str);
        match essence.as_str() {
            "" | "application/x-www-form-urlencoded" => Ok(Self::UrlEncoded),
            json if content_negotiation::is_json(json) => Ok(Self::Json),
            other => Err(ParamsRejection::UnsupportedMediaType(other.to_owned())),
        }
    }

    /// The body as `T`: a NUL byte is a `400`, a wrong shape a `422`, matching
    /// axum's `Form`.
    pub(crate) fn parse<T: DeserializeOwned>(self, bytes: &[u8]) -> Result<T, ParamsRejection> {
        let bad = |e: &dyn fmt::Display| ParamsRejection::DeserializeBody(e.to_string());
        match self {
            Self::UrlEncoded => {
                list_params::reject_nul_urlencoded(bytes)?;
                serde_urlencoded::from_bytes(bytes).map_err(|e| bad(&e))
            }
            Self::Json => {
                // JSON spells NUL only as this escape; most bodies are parsed once.
                if bytes.windows(6).any(|w| w == b"\\u0000") {
                    let value = serde_json::from_slice(bytes).map_err(|e| bad(&e))?;
                    list_params::reject_nul_json(&value)?;
                }
                serde_json::from_slice(bytes).map_err(|e| bad(&e))
            }
        }
    }
}

/// Why a [`Params`] extraction failed. Renders to a JSON [`ApiError`].
#[non_exhaustive]
pub enum ParamsRejection {
    /// The querystring didn't deserialize into `T` (`400`, matching axum's
    /// [`Query`](axum::extract::Query)).
    DeserializeQuery(String),
    /// The QUERY body didn't deserialize into `T` (`422`, matching axum's
    /// [`Form`](axum::extract::Form): the request is well-formed but its
    /// content is unprocessable).
    DeserializeBody(String),
    /// A QUERY body arrived with an unsupported `Content-Type` (`415`).
    UnsupportedMediaType(String),
    /// The request used a method other than GET / HEAD / QUERY (`405`).
    MethodNotAllowed,
    /// A key or value holds a NUL byte (`400`): Postgres refuses it in text.
    NulInValue,
    /// The body could not be read (size limit, IO). Carries the `Bytes`
    /// rejection response as-is. Boxed to keep the enum small.
    BodyRead(Box<Response>),
}

impl From<NulInValue> for ParamsRejection {
    fn from(_: NulInValue) -> Self {
        Self::NulInValue
    }
}

// Hand-written because the `BodyRead` payload is an axum `Response`,
// which is not `Debug`.
impl fmt::Debug for ParamsRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParamsRejection::DeserializeQuery(m) => {
                f.debug_tuple("DeserializeQuery").field(m).finish()
            }
            ParamsRejection::DeserializeBody(m) => {
                f.debug_tuple("DeserializeBody").field(m).finish()
            }
            ParamsRejection::UnsupportedMediaType(m) => {
                f.debug_tuple("UnsupportedMediaType").field(m).finish()
            }
            ParamsRejection::MethodNotAllowed => f.write_str("MethodNotAllowed"),
            ParamsRejection::NulInValue => f.write_str("NulInValue"),
            ParamsRejection::BodyRead(r) => f.debug_tuple("BodyRead").field(&r.status()).finish(),
        }
    }
}

impl IntoResponse for ParamsRejection {
    fn into_response(self) -> Response {
        match self {
            ParamsRejection::DeserializeQuery(msg) => {
                ApiError::bad_request(format!("could not parse query params: {msg}"))
                    .into_response()
            }
            ParamsRejection::DeserializeBody(msg) => {
                ApiError::validation(format!("could not parse QUERY body: {msg}")).into_response()
            }
            ParamsRejection::UnsupportedMediaType(ct) => ApiError::from_code(
                ErrorCode::UnsupportedMediaType,
                format!(
                    "QUERY body Content-Type `{ct}` is not supported; \
                     use application/x-www-form-urlencoded or application/json"
                ),
            )
            .into_response(),
            ParamsRejection::MethodNotAllowed => {
                let mut resp = ApiError::from_code(
                    ErrorCode::MethodNotAllowed,
                    "the Params extractor accepts GET, HEAD, and QUERY only",
                )
                .into_response();
                // RFC 9110 §15.5.6 — a 405 MUST carry `Allow`.
                resp.headers_mut().insert(
                    axum::http::header::ALLOW,
                    axum::http::HeaderValue::from_static("GET,HEAD,QUERY"),
                );
                resp
            }
            ParamsRejection::NulInValue => {
                ApiError::bad_request(NulInValue.to_string()).into_response()
            }
            ParamsRejection::BodyRead(resp) => *resp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::query_string::QueryRouterExt;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::Router;
    use serde::Deserialize;
    use tower::ServiceExt;

    // Flat struct — the shape the urlencoded/GET transport supports.
    #[derive(Deserialize)]
    struct Search {
        q: String,
        page: Option<u32>,
    }

    async fn show(Params(s): Params<Search>) -> String {
        format!("q={};page={:?}", s.q, s.page)
    }

    // Nested/array struct — only expressible via a JSON body on QUERY.
    #[derive(Deserialize)]
    struct RichSearch {
        q: String,
        #[serde(default)]
        tags: Vec<String>,
    }

    async fn show_rich(Params(s): Params<RichSearch>) -> String {
        format!("q={};tags={:?}", s.q, s.tags)
    }

    fn app() -> Router {
        Router::new().route("/s", get(show).query(show))
    }

    async fn send(app: Router, method: &str, uri: &str, ct: Option<&str>, body: &str) -> Response {
        let mut b = Request::builder()
            .method(Method::from_bytes(method.as_bytes()).unwrap())
            .uri(uri);
        if let Some(ct) = ct {
            b = b.header(CONTENT_TYPE, ct);
        }
        app.oneshot(b.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    async fn text(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn get_and_query_urlencoded_are_identical() {
        let qs = "q=hi&page=2";
        let (gs, gb) = text(send(app(), "GET", &format!("/s?{qs}"), None, "").await).await;
        let (qsx, qb) = text(
            send(
                app(),
                "QUERY",
                "/s",
                Some("application/x-www-form-urlencoded"),
                qs,
            )
            .await,
        )
        .await;
        assert_eq!(gs, StatusCode::OK);
        assert_eq!(qsx, StatusCode::OK);
        assert_eq!(
            gb, qb,
            "GET querystring and QUERY body must deserialize the same"
        );
        assert_eq!(gb, "q=hi;page=Some(2)");
    }

    #[tokio::test]
    async fn query_json_body_supports_arrays() {
        let app = Router::new().route("/r", get(show_rich).query(show_rich));
        let (s, b) = text(
            send(
                app,
                "QUERY",
                "/r",
                Some("application/json"),
                r#"{"q":"hi","tags":["x","y"]}"#,
            )
            .await,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, "q=hi;tags=[\"x\", \"y\"]");
    }

    #[tokio::test]
    async fn query_json_suffix_content_type() {
        let app = Router::new().route("/r", get(show_rich).query(show_rich));
        let (s, _) = text(
            send(
                app,
                "QUERY",
                "/r",
                Some("application/vnd.api+json"),
                r#"{"q":"hi","tags":[]}"#,
            )
            .await,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn query_missing_content_type_is_urlencoded() {
        let (s, b) = text(send(app(), "QUERY", "/s", None, "q=hi").await).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, "q=hi;page=None");
    }

    /// Postgres refuses NUL in text, so it never reaches the handler.
    #[tokio::test]
    async fn a_nul_byte_is_a_400_on_both_transports() {
        let form = Some("application/x-www-form-urlencoded");
        let json = Some("application/json");
        for (method, uri, ct, body) in [
            ("GET", "/s?q=a%00b", None, ""),
            ("GET", "/s?q=a&unknown=%00", None, ""),
            ("QUERY", "/s", form, "q=a%00b"),
            ("QUERY", "/s", json, r#"{"q":"a\u0000b"}"#),
        ] {
            let (s, b) = text(send(app(), method, uri, ct, body).await).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{method} {uri} {body}: {b}");
        }
        // An escaped backslash before `u0000` is plain text.
        let (s, _) = text(send(app(), "QUERY", "/s", json, r#"{"q":"\\u0000"}"#).await).await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn query_unsupported_content_type_is_415() {
        let (s, _) = text(send(app(), "QUERY", "/s", Some("text/plain"), "q=hi").await).await;
        assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn missing_required_field_in_querystring_is_400() {
        let (s, _) = text(send(app(), "GET", "/s?page=1", None, "").await).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn invalid_query_body_is_422() {
        // `page` is not a u32: well-formed request, bad content → 422.
        let (s, _) = text(
            send(
                app(),
                "QUERY",
                "/s",
                Some("application/x-www-form-urlencoded"),
                "q=hi&page=abc",
            )
            .await,
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn method_other_than_get_head_query_is_405_with_allow() {
        // Mount on POST so the request reaches the extractor; otherwise
        // routing would 405 first.
        let app = Router::new().route("/p", post(show));
        let resp = send(
            app,
            "POST",
            "/p",
            Some("application/x-www-form-urlencoded"),
            "q=hi",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::ALLOW)
                .and_then(|v| v.to_str().ok()),
            Some("GET,HEAD,QUERY"),
            "405 must advertise the allowed methods (RFC 9110)"
        );
    }
}
