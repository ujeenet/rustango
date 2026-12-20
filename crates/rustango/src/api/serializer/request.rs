//! The request a [`SerializerContext`] can be asked about.

use std::collections::HashMap;
use std::sync::Arc;

use axum::http::{header, request::Parts, Extensions, HeaderMap};

use super::SerializerContext;

/// What a serializer may read of the request it renders for.
#[derive(Default)]
pub(super) struct RequestView {
    headers: HeaderMap,
    query: HashMap<String, String>,
    extensions: Extensions,
}

impl SerializerContext {
    /// This context with the headers, query string and extensions of
    /// `parts`, as a ViewSet builds it. Use it to test a `context` method.
    #[must_use]
    pub fn with_request(self, parts: &Parts) -> Self {
        let query = serde_urlencoded::from_str(parts.uri.query().unwrap_or_default());
        self.with_request_params(parts, query.unwrap_or_default())
    }

    /// [`Self::with_request`] with criteria already read: a `QUERY` request
    /// carries them in its body.
    pub(crate) fn with_request_params(
        mut self,
        parts: &Parts,
        query: HashMap<String, String>,
    ) -> Self {
        let mut headers = parts.headers.clone();
        for name in [
            header::AUTHORIZATION,
            header::PROXY_AUTHORIZATION,
            header::COOKIE,
        ] {
            headers.remove(name);
        }
        self.request = Some(Arc::new(RequestView {
            headers,
            query,
            extensions: parts.extensions.clone(),
        }));
        self
    }

    /// A request header as text. `Authorization`, `Proxy-Authorization` and
    /// `Cookie` are never returned: they hold the caller's credentials.
    /// `None` without a request, or for a value that is not plain text.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.request.as_ref()?.headers.get(name)?.to_str().ok()
    }

    /// A query parameter, decoded; the last one when it was sent twice. A
    /// list read with `QUERY` finds its body's criteria here too.
    #[must_use]
    pub fn query(&self, name: &str) -> Option<&str> {
        self.request.as_ref()?.query.get(name).map(String::as_str)
    }

    /// A value a layer put in the request's extensions.
    #[must_use]
    pub fn extension<T: Clone + Send + Sync + 'static>(&self) -> Option<&T> {
        self.request.as_ref()?.extensions.get::<T>()
    }
}
