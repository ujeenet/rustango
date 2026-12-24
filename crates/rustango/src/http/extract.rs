//! Request extractors that answer a bad request in the app's error
//! format: `Json`, `Form`, `Query` and `Path`, as axum's, but every
//! rejection is a tagged [`ApiError`](crate::http::api_errors::ApiError) the
//! error renderer answers like any other framework error.
//!
//! A NUL byte in any key, value or segment is a `400` before it reaches
//! a query (Postgres would answer it with a `500`).
//!
//! ```no_run
//! use axum::response::IntoResponse;
//! use rustango::http::{Json, Path};
//!
//! #[derive(serde::Deserialize)]
//! struct NewPost { title: String }
//!
//! async fn update(Path(id): Path<i64>, Json(body): Json<NewPost>) -> impl IntoResponse {
//!     format!("{id}: {}", body.title)
//! }
//! ```
//!
//! `Json` is also a response, byte for byte what `axum::Json` sends.

use std::collections::HashMap;

use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};

use super::api_errors::ApiError;
use crate::query::list_params::{reject_nul_in, reject_nul_json};

/// A form body (or, on `GET`, the query string): `axum::Form`, with
/// every rejection in the app's error format.
pub struct Form<T = HashMap<String, String>>(pub T);

impl<T: serde::de::DeserializeOwned, S: Send + Sync> FromRequest<S> for Form<T> {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let is_get = matches!(*req.method(), Method::GET | Method::HEAD);
        let axum::extract::RawForm(bytes) = axum::extract::RawForm::from_request(req, state)
            .await
            .map_err(|r| refused_body(r.status(), &r.body_text()))?;
        // A body of the wrong shape is a 422 (a query string a 400), as `axum::Form` answers it.
        let status = if is_get {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNPROCESSABLE_ENTITY
        };
        decode_urlencoded(&bytes, status).map(Self)
    }
}

/// A body that did not arrive, in the app's error format; one over the limit
/// is said in words a visitor reads.
fn refused_body(status: StatusCode, text: &str) -> Response {
    let text = match status {
        StatusCode::PAYLOAD_TOO_LARGE => "This is too large to send. Send less at once.",
        _ => text,
    };
    ApiError::rejection(status, text)
}

/// The query string: `axum::extract::Query`, with every rejection in the
/// app's error format.
pub struct Query<T>(pub T);

impl<T: serde::de::DeserializeOwned, S: Send + Sync> FromRequestParts<S> for Query<T> {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let query = parts.uri.query().unwrap_or_default();
        decode_urlencoded(query.as_bytes(), StatusCode::BAD_REQUEST).map(Self)
    }
}

/// `application/x-www-form-urlencoded` bytes as `T`; a bad shape is `status`.
fn decode_urlencoded<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    status: StatusCode,
) -> Result<T, Response> {
    // The raw pairs first: a typed form may drop or coerce a field.
    let pairs: Vec<(String, String)> = serde_urlencoded::from_bytes(bytes)
        .map_err(|e| ApiError::rejection(StatusCode::BAD_REQUEST, &e.to_string()))?;
    reject_nul_in(pairs.iter().flat_map(|(k, v)| [k, v]))
        .map_err(|e| ApiError::rejection(StatusCode::BAD_REQUEST, &e.to_string()))?;
    serde_urlencoded::from_bytes(bytes).map_err(|e| ApiError::rejection(status, &e.to_string()))
}

/// `axum::extract::Path`, with every rejection in the app's error format.
pub struct Path<T>(pub T);

impl<T: serde::de::DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Path<T> {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let raw = axum::extract::RawPathParams::from_request_parts(parts, state)
            .await
            .map_err(|r| ApiError::rejection(r.status(), &r.body_text()))?;
        reject_nul_in(raw.iter().map(|(_, v)| v))
            .map_err(|e| ApiError::rejection(StatusCode::BAD_REQUEST, &e.to_string()))?;
        let axum::extract::Path(value) = axum::extract::Path::<T>::from_request_parts(parts, state)
            .await
            .map_err(|r| ApiError::rejection(r.status(), &r.body_text()))?;
        Ok(Self(value))
    }
}

/// A JSON body: `axum::Json`, with every rejection in the app's error
/// format.
pub struct Json<T>(pub T);

impl<T: serde::de::DeserializeOwned, S: Send + Sync> FromRequest<S> for Json<T> {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let axum::Json(value) = axum::Json::<serde_json::Value>::from_request(req, state)
            .await
            .map_err(|r| refused_body(r.status(), &r.body_text()))?;
        reject_nul_json(&value)
            .map_err(|e| ApiError::rejection(StatusCode::BAD_REQUEST, &e.to_string()))?;
        // A body of the wrong shape is a 422, as `axum::Json` answers it.
        serde_json::from_value(value)
            .map(Self)
            .map_err(|e| ApiError::rejection(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string()))
    }
}

/// `bytes` read the way [`Json`] reads a body: through a `Value`, so a
/// repeated key keeps its last value. A gate that reads a body ahead of
/// a `Json` handler must use this, or the two can see different fields.
#[cfg(all(feature = "media", feature = "admin"))]
pub(crate) fn json_body_as<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    serde_json::from_value(value).ok()
}

/// The same body and `Content-Type` as `axum::Json`, written into one `Vec`
/// rather than many small `BytesMut` writes; a serialize error is a tagged 500.
impl<T: serde::Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        match serde_json::to_vec(&self.0) {
            Ok(body) => (
                [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                axum::body::Bytes::from(body),
            )
                .into_response(),
            Err(e) => {
                ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "http::Json", e).into_response()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::error_format::FrameworkError;
    use axum::body::Body;

    fn tag(res: &Response) -> &ApiError {
        &res.extensions().get::<FrameworkError>().expect("tagged").0
    }

    fn post(content_type: &str, body: &str) -> Request {
        axum::http::Request::post("/")
            .header(CONTENT_TYPE, content_type)
            .body(Body::from(body.to_owned()))
            .unwrap()
    }

    async fn form(content_type: &str, body: &str) -> Response {
        match Form::<HashMap<String, String>>::from_request(post(content_type, body), &()).await {
            Ok(_) => panic!("accepted"),
            Err(res) => res,
        }
    }

    #[tokio::test]
    async fn a_wrong_content_type_is_a_tagged_415() {
        let res = form("application/json", "{}").await;
        assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(tag(&res).code(), "unsupported_media_type");
    }

    /// Not "Failed to buffer the request body: length limit exceeded".
    #[tokio::test]
    async fn a_too_large_body_is_said_in_plain_words() {
        let mut req = post("application/x-www-form-urlencoded", "k=a");
        *req.body_mut() = Body::new(http_body_util::Limited::new(Body::from("k=a"), 1));
        let Err(res) = Form::<HashMap<String, String>>::from_request(req, &()).await else {
            panic!("accepted");
        };
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(tag(&res).code(), "payload_too_large");
        let (_, body) = sent(res).await;
        assert_eq!(body, "This is too large to send. Send less at once.");
    }

    #[tokio::test]
    async fn a_nul_byte_is_a_tagged_400() {
        let res = form("application/x-www-form-urlencoded", "k=a%00b").await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(tag(&res).code(), "bad_request");
    }

    #[tokio::test]
    async fn a_bad_json_body_is_tagged() {
        #[derive(serde::Deserialize)]
        struct Body {
            #[allow(dead_code)]
            n: i64,
        }
        let res =
            match Json::<Body>::from_request(post("application/json", r#"{"n":"x"}"#), &()).await {
                Ok(_) => panic!("accepted"),
                Err(res) => res,
            };
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(tag(&res).code(), "validation_failed");
    }

    async fn sent(res: Response) -> (Option<HeaderValue>, axum::body::Bytes) {
        let ct = res.headers().get(CONTENT_TYPE).cloned();
        (
            ct,
            axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn a_json_response_is_byte_identical_to_axums() {
        #[derive(serde::Serialize, Clone)]
        struct Item {
            id: i64,
            name: String,
            at: chrono::DateTime<chrono::Utc>,
            tags: Vec<Vec<String>>,
            score: Option<f64>,
        }
        let at = chrono::DateTime::from_timestamp(1_700_000_000, 123_456_789).unwrap();
        let items: Vec<Item> = (0..50)
            .map(|i| Item {
                id: i,
                name: format!("q\"uo\\te\n\t\u{1}é💡</script>{i}"),
                at: at + chrono::Duration::milliseconds(i * 7),
                tags: vec![vec![], vec!["a".into(), "\u{7f}\r".into()]],
                score: (i % 2 == 0).then_some(i as f64 / 3.0),
            })
            .collect();
        let ours = sent(Json(items.clone()).into_response()).await;
        let axums = sent(axum::Json(items).into_response()).await;
        assert_eq!(ours.0, axums.0);
        assert_eq!(ours.1, axums.1);
    }

    #[tokio::test]
    async fn a_json_response_that_cannot_serialize_is_a_tagged_500() {
        let bad = std::collections::BTreeMap::from([(vec![1_u8], 1)]);
        let res = Json(bad).into_response();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(tag(&res).code(), "internal_error");
    }

    #[tokio::test]
    async fn a_bad_query_is_a_tagged_400() {
        let req = axum::http::Request::get("/?n=x")
            .body(Body::empty())
            .unwrap();
        let (mut parts, _) = req.into_parts();
        let res = match Query::<HashMap<String, i64>>::from_request_parts(&mut parts, &()).await {
            Ok(_) => panic!("accepted"),
            Err(res) => res,
        };
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(tag(&res).code(), "bad_request");
    }
}
