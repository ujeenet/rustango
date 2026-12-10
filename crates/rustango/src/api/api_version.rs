//! Read the requested API version from the URL, a header or a query
//! parameter.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::api::api_version::{ApiVersion, VersionStrategy};
//!
//! // Inject the strategy as router extension
//! let app = Router::new()
//!     .route("/me", get(me))
//!     .layer(VersionStrategy::Header("X-API-Version").as_layer());
//!
//! // In your handler:
//! async fn me(version: ApiVersion) -> impl IntoResponse {
//!     match version.as_str() {
//!         Some("v1") => json!({"id": 1, "name": "Alice"}),
//!         Some("v2") => json!({"id": 1, "displayName": "Alice"}),
//!         Some(_) => json!({"error": "unsupported version"}),
//!         None => json!({"error": "no version sent"}),
//!     }
//! }
//! ```

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{FromRequestParts, Request};
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::Router;

/// Where to look for the API version.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum VersionStrategy {
    /// A request header, such as `"X-API-Version"`.
    Header(&'static str),
    /// A query parameter, such as `"version"`.
    Query(&'static str),
    /// The first path segment, so `/v1/users` gives `"v1"`.
    UrlPrefix,
    /// A fixed version. Handy in tests.
    Fixed(&'static str),
}

impl VersionStrategy {
    /// Read the version from a request, or `None` if it is absent.
    pub fn extract(&self, parts: &Parts) -> Option<String> {
        match self {
            Self::Header(name) => parts
                .headers
                .get(*name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            Self::Query(name) => parts.uri.query().and_then(|q| {
                q.split('&').find_map(|pair| {
                    let (k, v) = pair.split_once('=')?;
                    if k == *name {
                        Some(v.to_owned())
                    } else {
                        None
                    }
                })
            }),
            Self::UrlPrefix => {
                let path = parts.uri.path();
                let first = path.trim_start_matches('/').split('/').next()?;
                if first.is_empty() {
                    None
                } else {
                    Some(first.to_owned())
                }
            }
            Self::Fixed(v) => Some((*v).to_owned()),
        }
    }

    /// Middleware that puts [`ApiVersion`] on the request.
    #[must_use]
    pub fn as_layer<S: Clone + Send + Sync + 'static>(
        self,
    ) -> impl tower::Layer<Router<S>> + Clone {
        VersionLayerBuilder {
            strategy: Arc::new(self),
        }
    }
}

#[derive(Clone)]
struct VersionLayerBuilder {
    strategy: Arc<VersionStrategy>,
}

impl<S: Clone + Send + Sync + 'static> tower::Layer<Router<S>> for VersionLayerBuilder {
    type Service = Router<S>;

    fn layer(&self, inner: Router<S>) -> Self::Service {
        let strategy = self.strategy.clone();
        inner.layer(axum::middleware::from_fn(
            move |req: Request<Body>, next: Next| {
                let strategy = strategy.clone();
                async move {
                    let (mut parts, body) = req.into_parts();
                    if let Some(v) = strategy.extract(&parts) {
                        parts.extensions.insert(ApiVersion(Some(v)));
                    }
                    let req = Request::from_parts(parts, body);
                    next.run(req).await
                }
            },
        ))
    }
}

/// The API version for this request, read by the mounted [`VersionStrategy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiVersion(Option<String>);

impl ApiVersion {
    /// The version sent, or `None` when the strategy found nothing or
    /// no strategy is mounted.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ApiVersion {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<ApiVersion>()
            .cloned()
            .unwrap_or(ApiVersion(None)))
    }
}

/// Check `requested` against the versions you support.
///
/// # Errors
/// Returns the rejected version string, so you can put it in a 400
/// or 406 response.
pub fn require_supported<'a>(requested: &str, supported: &'a [&'a str]) -> Result<&'a str, String> {
    supported
        .iter()
        .find(|s| **s == requested)
        .copied()
        .ok_or_else(|| requested.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;

    fn parts_with_header(name: &str, value: &str) -> Parts {
        let req = Request::builder()
            .header(name, value)
            .uri("/anything")
            .body(())
            .unwrap();
        req.into_parts().0
    }

    fn parts_with_uri(uri: &str) -> Parts {
        Request::builder().uri(uri).body(()).unwrap().into_parts().0
    }

    #[test]
    fn header_strategy_reads_header() {
        let s = VersionStrategy::Header("X-API-Version");
        let p = parts_with_header("X-API-Version", "v2");
        assert_eq!(s.extract(&p).as_deref(), Some("v2"));
    }

    #[test]
    fn header_strategy_returns_none_when_missing() {
        let s = VersionStrategy::Header("X-API-Version");
        let p = parts_with_uri("/x");
        assert_eq!(s.extract(&p), None);
    }

    #[test]
    fn query_strategy_reads_param() {
        let s = VersionStrategy::Query("version");
        let p = parts_with_uri("/api/users?version=v3&other=foo");
        assert_eq!(s.extract(&p).as_deref(), Some("v3"));
    }

    #[test]
    fn url_prefix_strategy_reads_first_segment() {
        let s = VersionStrategy::UrlPrefix;
        let p = parts_with_uri("/v1/users/42");
        assert_eq!(s.extract(&p).as_deref(), Some("v1"));
    }

    #[test]
    fn url_prefix_strategy_with_root_returns_none() {
        let s = VersionStrategy::UrlPrefix;
        let p = parts_with_uri("/");
        assert_eq!(s.extract(&p), None);
    }

    #[test]
    fn fixed_strategy_always_returns_value() {
        let s = VersionStrategy::Fixed("v1");
        let p = parts_with_uri("/anything");
        assert_eq!(s.extract(&p).as_deref(), Some("v1"));
    }

    #[tokio::test]
    async fn extractor_is_none_without_a_version_and_keeps_an_empty_one() {
        let mut p = parts_with_uri("/x");
        let v = ApiVersion::from_request_parts(&mut p, &()).await.unwrap();
        assert_eq!(v.as_str(), None);
        p.extensions.insert(ApiVersion(Some(String::new())));
        let v = ApiVersion::from_request_parts(&mut p, &()).await.unwrap();
        assert_eq!(v.as_str(), Some(""));
    }

    #[test]
    fn require_supported_accepts_known_version() {
        assert_eq!(require_supported("v2", &["v1", "v2", "v3"]), Ok("v2"));
    }

    #[test]
    fn require_supported_rejects_unknown_version() {
        let r = require_supported("v9", &["v1", "v2"]);
        assert_eq!(r, Err("v9".to_owned()));
    }
}
