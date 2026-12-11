//! HTTP client: a `reqwest` wrapper with sane timeouts, backoff retries
//! and a default `User-Agent`.
//!
//! Use a plain reqwest client for one-off calls. Use [`HttpClient`] when many
//! call sites need the same retry and timeout behavior.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::http::http_client::HttpClient;
//!
//! let client = HttpClient::builder()
//!     .timeout(std::time::Duration::from_secs(15))
//!     .max_retries(3)
//!     .user_agent("my-app/1.0")
//!     .build()?;
//!
//! // GET — retried automatically on transport errors / 5xx / 408 / 429.
//! let resp = client.get("https://api.example.com/users").send().await?;
//!
//! // POST — NOT retried by default (could be non-idempotent). Opt in:
//! let resp = client
//!     .post("https://api.example.com/idempotent")
//!     .send_with_retry(true)
//!     .await?;
//! ```
//!
//! ## What gets retried
//!
//! GET, HEAD and OPTIONS retry by default. Other verbs retry only when
//! you opt in with [`RequestBuilder::send_with_retry`], and only if the
//! call is safe to repeat.
//!
//! A retry happens on a transport error (connect, DNS, TLS, timeout) or
//! on HTTP 408, 429 or 5xx. A `Retry-After` header sets the wait instead
//! of the backoff, capped at `max_backoff`.
//!
//!
//! ## Redirects
//!
//! Off by default: a 3xx comes back to the caller. Opt in with
//! [`HttpClientBuilder::redirects`]. Once a chain leaves the first origin
//! (scheme, host or port), no later hop carries your headers, default or
//! per request. An https to http hop, or a 307/308 that would resend a
//! body to another origin, is not followed: its 3xx comes back. Add
//! [`HttpClientBuilder::egress`] when the URLs come from users: every URL,
//! redirects included, must then pass the [`Egress`](crate::http::outbound::Egress) address check.
//!
//! [`HttpClient`]: crate::http::http_client::HttpClient
//! [`RequestBuilder::send_with_retry`]: crate::http::http_client::RequestBuilder::send_with_retry
//! [`HttpClientBuilder::redirects`]: crate::http::http_client::HttpClientBuilder::redirects
//! [`HttpClientBuilder::egress`]: crate::http::http_client::HttpClientBuilder::egress
//! [`Egress`]: crate::http::outbound::Egress

use std::sync::Arc;
use std::time::Duration;

use ::reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, LOCATION, RETRY_AFTER};
use ::reqwest::{Method, Response, StatusCode, Url};
use serde::Serialize;

use crate::http::outbound::{Egress, TargetError};

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HttpError {
    #[error("reqwest: {0}")]
    Reqwest(String),
    #[error("invalid header: {0}")]
    Header(String),
    #[error("invalid URL: {0}")]
    Url(String),
    /// The [`Egress`] guard refused the URL or a redirect target.
    #[error("outbound: {0}")]
    Target(TargetError),
}

impl HttpError {
    fn transport(e: ::reqwest::Error) -> Self {
        // A URL can hold credentials or a token; callers name the target.
        Self::Reqwest(crate::http::reqwest::chain(&e.without_url()))
    }
}

/// The semver-exempt reqwest hooks, next to the client they adjust.
pub use super::reqwest;

/// Wraps an existing client with the default retry policy. Turn the
/// client's own redirects off: it would follow them with every header.
impl reqwest::FromReqwest for HttpClient {
    fn from_reqwest(client: ::reqwest::Client) -> Self {
        Self {
            transport: Transport::Plain(client),
            policy: Arc::new(RetryPolicy::default()),
            default_headers: Arc::new(HeaderMap::new()),
            default_content_type: None,
            redirects: 0,
        }
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// Whether to honor a `Retry-After` response header.
    pub honor_retry_after: bool,
}

with_setters!(RetryPolicy {
    with_max_retries => max_retries: u32,
    with_initial_backoff => initial_backoff: Duration,
    with_max_backoff => max_backoff: Duration,
    with_honor_retry_after => honor_retry_after: bool,
});

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(10),
            honor_retry_after: true,
        }
    }
}

impl RetryPolicy {
    /// Disable retries entirely.
    #[must_use]
    pub fn off() -> Self {
        Self {
            max_retries: 0,
            ..Self::default()
        }
    }

    fn backoff_for(&self, attempt: u32) -> Duration {
        let exp = 1u64 << attempt.min(20);
        let proposed = self
            .initial_backoff
            .saturating_mul(u32::try_from(exp).unwrap_or(u32::MAX));
        proposed.min(self.max_backoff)
    }
}

/// HTTP client with built-in retry behavior. Cheap to clone.
#[derive(Clone)]
pub struct HttpClient {
    transport: Transport,
    policy: Arc<RetryPolicy>,
    /// Sent only to the origin of the URL a request starts at.
    default_headers: Arc<HeaderMap>,
    /// Kept out of `default_headers`: it describes a body and goes with it.
    default_content_type: Option<HeaderValue>,
    redirects: u32,
}

/// Neither client follows redirects; [`RequestBuilder::send`] does.
#[derive(Clone)]
enum Transport {
    Plain(::reqwest::Client),
    /// Every URL passes the egress check, bounded by `lookup`, before it is sent.
    Checked {
        egress: Egress,
        lookup: Duration,
    },
}

impl Transport {
    async fn request(
        &self,
        method: Method,
        url: &Url,
    ) -> Result<::reqwest::RequestBuilder, HttpError> {
        match self {
            Self::Plain(client) => Ok(client.request(method, url.clone())),
            Self::Checked { egress, lookup } => {
                Ok(tokio::time::timeout(*lookup, egress.check(url.as_str()))
                    .await
                    .map_err(|_| HttpError::Target(TargetError::Dns("lookup timed out".into())))?
                    .map_err(HttpError::Target)?
                    .request(method))
            }
        }
    }
}

impl HttpClient {
    #[must_use]
    pub fn builder() -> HttpClientBuilder {
        HttpClientBuilder::default()
    }

    #[must_use]
    pub fn with_policy(mut self, policy: RetryPolicy) -> Self {
        self.policy = Arc::new(policy);
        self
    }

    pub fn get(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::GET, url)
    }
    pub fn post(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::POST, url)
    }
    pub fn put(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::PUT, url)
    }
    pub fn patch(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::PATCH, url)
    }
    pub fn delete(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::DELETE, url)
    }
    pub fn head(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::HEAD, url)
    }
    /// Build a `QUERY` request (RFC 10008): a safe read that carries a
    /// body. Retried by default, like GET.
    pub fn query(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(
            Method::from_bytes(b"QUERY").expect("QUERY is a valid method token"),
            url,
        )
    }

    pub fn request(&self, method: Method, url: impl IntoUrl) -> RequestBuilder {
        RequestBuilder {
            client: self.clone(),
            method,
            url: url.into_url(),
            headers: HeaderMap::new(),
            body: None,
            content_type: self.default_content_type.clone(),
            retry_override: None,
        }
    }
}

/// Lets callers pass either a `Url` or a string.
pub trait IntoUrl {
    fn into_url(self) -> Result<Url, HttpError>;
}

impl IntoUrl for String {
    fn into_url(self) -> Result<Url, HttpError> {
        Url::parse(&self).map_err(|e| HttpError::Url(e.to_string()))
    }
}
impl IntoUrl for &str {
    fn into_url(self) -> Result<Url, HttpError> {
        Url::parse(self).map_err(|e| HttpError::Url(e.to_string()))
    }
}
impl IntoUrl for Url {
    fn into_url(self) -> Result<Url, HttpError> {
        Ok(self)
    }
}

// =====================================================================
// Builder
// =====================================================================

#[derive(Default)]
pub struct HttpClientBuilder {
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    user_agent: Option<String>,
    default_headers: HeaderMap,
    policy: Option<RetryPolicy>,
    redirects: u32,
    egress: Option<Egress>,
}

impl HttpClientBuilder {
    #[must_use]
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }
    #[must_use]
    pub fn connect_timeout(mut self, t: Duration) -> Self {
        self.connect_timeout = Some(t);
        self
    }
    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = Some(ua.into());
        self
    }
    #[must_use]
    pub fn max_retries(mut self, n: u32) -> Self {
        let mut p = self.policy.take().unwrap_or_default();
        p.max_retries = n;
        self.policy = Some(p);
        self
    }
    #[must_use]
    pub fn retry_policy(mut self, p: RetryPolicy) -> Self {
        self.policy = Some(p);
        self
    }
    /// Add a header that's sent on every request from this client.
    ///
    /// # Errors
    /// Returns `HttpError::Header` when the name or value isn't valid.
    pub fn default_header(
        mut self,
        name: &'static str,
        value: impl AsRef<str>,
    ) -> Result<Self, HttpError> {
        let name = HeaderName::from_static(name);
        let value =
            HeaderValue::from_str(value.as_ref()).map_err(|e| HttpError::Header(e.to_string()))?;
        self.default_headers.insert(name, value);
        Ok(self)
    }

    /// Follow up to `n` redirects (default 0: a 3xx is returned). A hop
    /// to another origin drops every header you set.
    #[must_use]
    pub fn redirects(mut self, n: u32) -> Self {
        self.redirects = n;
        self
    }

    /// Send only to targets `egress` allows, redirect targets included,
    /// e.g. [`Egress::public`] for user-supplied URLs.
    #[must_use]
    pub fn egress(mut self, egress: Egress) -> Self {
        self.egress = Some(egress);
        self
    }

    /// Build the client. Defaults: 30s timeout per attempt (each retry and
    /// redirect hop gets its own), 10s connect timeout (also bounds the
    /// egress lookup), `rustango-http/<crate version>` User-Agent, no redirects.
    ///
    /// # Errors
    /// Returns the reqwest builder error when the TLS or runtime config
    /// is unusable, `HttpError::Target` when the egress client is.
    pub fn build(self) -> Result<HttpClient, HttpError> {
        let timeout = self.timeout.unwrap_or(Duration::from_secs(30));
        let connect = self.connect_timeout.unwrap_or(Duration::from_secs(10));
        let ua = self
            .user_agent
            .unwrap_or_else(|| concat!("rustango-http/", env!("CARGO_PKG_VERSION")).to_owned());
        let ua = HeaderValue::from_str(&ua).map_err(|e| HttpError::Header(e.to_string()))?;

        // The User-Agent is ours, so it stays on the client across origins.
        let mut default_headers = self.default_headers;
        default_headers.remove(::reqwest::header::USER_AGENT);
        let default_content_type = default_headers.remove(CONTENT_TYPE);
        let builder = reqwest::client_builder()
            .timeout(timeout)
            .connect_timeout(connect)
            .user_agent(ua);
        let transport = match self.egress {
            Some(egress) => Transport::Checked {
                egress: egress.rebuild(builder).map_err(HttpError::Target)?,
                lookup: connect,
            },
            None => Transport::Plain(
                builder
                    .redirect(::reqwest::redirect::Policy::none())
                    .build()
                    .map_err(HttpError::transport)?,
            ),
        };
        Ok(HttpClient {
            transport,
            policy: Arc::new(self.policy.unwrap_or_default()),
            default_headers: Arc::new(default_headers),
            default_content_type,
            redirects: self.redirects,
        })
    }
}

// =====================================================================
// RequestBuilder
// =====================================================================

pub struct RequestBuilder {
    client: HttpClient,
    method: Method,
    url: Result<Url, HttpError>,
    headers: HeaderMap,
    body: Option<Vec<u8>>,
    /// Describes `body`, so it travels with it across origins.
    content_type: Option<HeaderValue>,
    retry_override: Option<bool>,
}

impl RequestBuilder {
    /// Override the per-method default. `true` retries any verb, so use
    /// it only when repeating the call is safe. `false` turns retries
    /// off, even for GET.
    #[must_use]
    pub fn send_with_retry(mut self, on: bool) -> Self {
        self.retry_override = Some(on);
        self
    }

    /// Add a header to this request. `content-type` describes the body
    /// and is dropped with it.
    ///
    /// # Errors
    /// Returns `HttpError::Header` when the value isn't valid.
    pub fn header(mut self, name: &'static str, value: impl AsRef<str>) -> Result<Self, HttpError> {
        let name = HeaderName::from_static(name);
        let value =
            HeaderValue::from_str(value.as_ref()).map_err(|e| HttpError::Header(e.to_string()))?;
        if name == CONTENT_TYPE {
            self.content_type = Some(value);
        } else {
            self.headers.insert(name, value);
        }
        Ok(self)
    }

    pub fn bearer_auth(self, token: impl AsRef<str>) -> Result<Self, HttpError> {
        self.header("authorization", format!("Bearer {}", token.as_ref()))
    }

    /// Set the body to a JSON value.
    ///
    /// # Errors
    /// Returns `HttpError::Header` when serialization fails.
    pub fn json(mut self, value: &impl Serialize) -> Result<Self, HttpError> {
        let body = serde_json::to_vec(value).map_err(|e| HttpError::Header(e.to_string()))?;
        self.content_type = Some(HeaderValue::from_static("application/json"));
        self.body = Some(body);
        Ok(self)
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// Send the request under the configured retry policy, following
    /// redirects only as far as [`HttpClientBuilder::redirects`] allows.
    ///
    /// # Errors
    /// The last `HttpError::Reqwest` once retries run out, or
    /// `HttpError::Target` when the egress guard refuses a URL.
    pub async fn send(self) -> Result<Response, HttpError> {
        let start = self.url?;
        let mut caller = (*self.client.default_headers).clone();
        caller.extend(self.headers);
        let mut hop = Hop {
            url: start.clone(),
            method: self.method,
            body: self.body,
            content_type: self.content_type,
        };
        let mut hops = 0;
        // Sticky: a hop back to the first origin went where another one chose.
        let mut crossed = false;
        loop {
            crossed |= hop.url.origin() != start.origin();
            // Caller headers (API keys, tokens) never leave the first origin.
            let headers = (!crossed).then_some(&caller);
            let retry_on = self
                .retry_override
                .unwrap_or_else(|| is_method_idempotent(&hop.method));
            let resp = self.client.send_hop(&hop, headers, retry_on).await?;
            if hops >= self.client.redirects {
                return Ok(resp);
            }
            match hop.redirected(&resp, &start) {
                Some(next) => hop = next,
                None => return Ok(resp),
            }
            hops += 1;
        }
    }
}

/// One request of a redirect chain.
struct Hop {
    url: Url,
    method: Method,
    body: Option<Vec<u8>>,
    content_type: Option<HeaderValue>,
}

impl Hop {
    /// The request `resp` redirects to, or `None` to hand `resp` back.
    /// 301-303 turn into a bodyless GET (HEAD stays HEAD); 307/308 resend
    /// the same request, but a body only to `start`'s origin. Never https to http.
    fn redirected(&self, resp: &Response, start: &Url) -> Option<Self> {
        let keep = match resp.status().as_u16() {
            301..=303 => false,
            307 | 308 => true,
            _ => return None,
        };
        let location = resp.headers().get(LOCATION)?.to_str().ok()?;
        let url = self.url.join(location).ok()?;
        let downgrade = self.url.scheme() == "https" && url.scheme() == "http";
        if downgrade || !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        if keep {
            if self.body.is_some() && url.origin() != start.origin() {
                return None;
            }
            return Some(Self {
                url,
                method: self.method.clone(),
                body: self.body.clone(),
                content_type: self.content_type.clone(),
            });
        }
        let method = if self.method == Method::HEAD {
            Method::HEAD
        } else {
            Method::GET
        };
        Some(Self {
            url,
            method,
            body: None,
            content_type: None,
        })
    }
}

impl HttpClient {
    /// Send one hop, retrying it under the policy when `retry_on`.
    async fn send_hop(
        &self,
        hop: &Hop,
        headers: Option<&HeaderMap>,
        retry_on: bool,
    ) -> Result<Response, HttpError> {
        let policy = &self.policy;
        let mut attempt: u32 = 0;
        loop {
            let mut req = self.transport.request(hop.method.clone(), &hop.url).await?;
            if let Some(ct) = &hop.content_type {
                req = req.header(CONTENT_TYPE, ct.clone());
            }
            if let Some(h) = headers {
                req = req.headers(h.clone());
            }
            if let Some(b) = &hop.body {
                req = req.body(b.clone());
            }
            match req.send().await {
                Ok(resp) => {
                    if retry_on
                        && attempt < policy.max_retries
                        && is_status_retryable(resp.status())
                    {
                        let backoff = retry_after(&resp, policy)
                            .unwrap_or_else(|| policy.backoff_for(attempt));
                        attempt += 1;
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Ok(resp);
                }
                Err(e) => {
                    if retry_on && attempt < policy.max_retries && is_transport_retryable(&e) {
                        let backoff = policy.backoff_for(attempt);
                        attempt += 1;
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(HttpError::transport(e));
                }
            }
        }
    }
}

/// A safe method is safe to repeat.
fn is_method_idempotent(m: &Method) -> bool {
    crate::http::urls::is_safe_method(m.as_str())
}

fn is_status_retryable(s: StatusCode) -> bool {
    matches!(s.as_u16(), 408 | 429) || s.is_server_error()
}

fn is_transport_retryable(e: &::reqwest::Error) -> bool {
    e.is_timeout() || e.is_connect() || e.is_request()
}

fn retry_after(resp: &Response, policy: &RetryPolicy) -> Option<Duration> {
    if !policy.honor_retry_after {
        return None;
    }
    let raw = resp.headers().get(RETRY_AFTER)?.to_str().ok()?;
    // RFC 7231 allows seconds or an HTTP-date. Only seconds are supported.
    let secs: u64 = raw.trim().parse().ok()?;
    Some(Duration::from_secs(secs).min(policy.max_backoff))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc as StdArc;
    use tokio::net::TcpListener;

    async fn start(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let h = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(20)).await;
        (url, h)
    }

    #[test]
    fn idempotent_methods_classified() {
        assert!(is_method_idempotent(&Method::GET));
        assert!(is_method_idempotent(&Method::HEAD));
        assert!(is_method_idempotent(&Method::OPTIONS));
        assert!(!is_method_idempotent(&Method::POST));
        assert!(!is_method_idempotent(&Method::PUT));
        assert!(!is_method_idempotent(&Method::PATCH));
        assert!(!is_method_idempotent(&Method::DELETE));
        // QUERY (RFC 10008) is safe + idempotent → retry-safe.
        assert!(is_method_idempotent(&Method::from_bytes(b"QUERY").unwrap()));
    }

    #[test]
    fn retryable_statuses() {
        assert!(is_status_retryable(StatusCode::REQUEST_TIMEOUT));
        assert!(is_status_retryable(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_status_retryable(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(is_status_retryable(StatusCode::BAD_GATEWAY));
        assert!(is_status_retryable(StatusCode::GATEWAY_TIMEOUT));
        assert!(!is_status_retryable(StatusCode::OK));
        assert!(!is_status_retryable(StatusCode::NOT_FOUND));
        assert!(!is_status_retryable(StatusCode::UNAUTHORIZED));
    }

    #[test]
    fn backoff_grows_exponentially_until_cap() {
        let p = RetryPolicy {
            max_retries: 5,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(2),
            honor_retry_after: true,
        };
        assert_eq!(p.backoff_for(0), Duration::from_millis(100));
        assert_eq!(p.backoff_for(1), Duration::from_millis(200));
        assert_eq!(p.backoff_for(2), Duration::from_millis(400));
        assert_eq!(p.backoff_for(3), Duration::from_millis(800));
        assert_eq!(p.backoff_for(4), Duration::from_millis(1600));
        // 100 * 2^5 = 3200 ms > 2 s cap → returns 2 s
        assert_eq!(p.backoff_for(5), Duration::from_secs(2));
        assert_eq!(p.backoff_for(20), Duration::from_secs(2));
    }

    #[test]
    fn retry_policy_off_disables_retries() {
        let p = RetryPolicy::off();
        assert_eq!(p.max_retries, 0);
    }

    #[tokio::test]
    async fn get_request_succeeds_on_first_try() {
        let app = Router::new().route("/", get(|| async { "hello" }));
        let (url, srv) = start(app).await;

        let client = HttpClient::builder().build().unwrap();
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "hello");
        srv.abort();
    }

    #[tokio::test]
    async fn query_method_and_body_go_over_the_wire() {
        // `any` accepts the extension method; the handler echoes method and
        // body, proving QUERY went out with its body.
        let app = Router::new().route(
            "/",
            axum::routing::any(|m: Method, body: String| async move { format!("{m}:{body}") }),
        );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder().build().unwrap();
        let resp = client
            .query(url)
            .body(b"q=x".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "QUERY:q=x");
        srv.abort();
    }

    #[tokio::test]
    async fn get_retries_on_5xx_then_succeeds() {
        let counter = StdArc::new(AtomicUsize::new(0));
        let c = counter.clone();
        let app = Router::new().route(
            "/",
            get(move || {
                let c = c.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        (axum::http::StatusCode::SERVICE_UNAVAILABLE, "down")
                    } else {
                        (axum::http::StatusCode::OK, "ok")
                    }
                }
            }),
        );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder()
            .retry_policy(RetryPolicy {
                max_retries: 4,
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(100),
                honor_retry_after: true,
            })
            .build()
            .unwrap();
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(counter.load(Ordering::SeqCst), 3);
        srv.abort();
    }

    #[tokio::test]
    async fn post_does_not_retry_by_default() {
        let counter = StdArc::new(AtomicUsize::new(0));
        let c = counter.clone();
        let app = Router::new().route(
            "/",
            post(move || {
                let c = c.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    (axum::http::StatusCode::SERVICE_UNAVAILABLE, "down")
                }
            }),
        );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder()
            .retry_policy(RetryPolicy {
                max_retries: 3,
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(100),
                honor_retry_after: true,
            })
            .build()
            .unwrap();
        let resp = client.post(url).body(b"x".to_vec()).send().await.unwrap();
        assert_eq!(resp.status(), 503);
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "POST is not retried by default"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn post_retries_when_send_with_retry_true() {
        let counter = StdArc::new(AtomicUsize::new(0));
        let c = counter.clone();
        let app = Router::new().route(
            "/",
            post(move || {
                let c = c.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n < 1 {
                        (axum::http::StatusCode::SERVICE_UNAVAILABLE, "down")
                    } else {
                        (axum::http::StatusCode::CREATED, "ok")
                    }
                }
            }),
        );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder()
            .retry_policy(RetryPolicy {
                max_retries: 3,
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(100),
                honor_retry_after: true,
            })
            .build()
            .unwrap();
        let resp = client
            .post(url)
            .body(b"x".to_vec())
            .send_with_retry(true)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        srv.abort();
    }

    #[tokio::test]
    async fn retry_after_header_overrides_backoff() {
        let counter = StdArc::new(AtomicUsize::new(0));
        let c = counter.clone();
        let app = Router::new().route(
            "/",
            get(move || {
                let c = c.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "1")],
                            "slow down",
                        )
                            .into_response()
                    } else {
                        axum::response::Response::new("ok".into())
                    }
                }
            }),
        );
        use axum::response::IntoResponse;
        let (url, srv) = start(app).await;

        let client = HttpClient::builder()
            .retry_policy(RetryPolicy {
                max_retries: 2,
                initial_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_secs(5),
                honor_retry_after: true,
            })
            .build()
            .unwrap();

        let start_t = std::time::Instant::now();
        let resp = client.get(url).send().await.unwrap();
        let elapsed = start_t.elapsed();
        assert_eq!(resp.status(), 200);
        // The retry waited ~1 second (Retry-After), not the 10 ms initial backoff.
        assert!(
            elapsed >= Duration::from_millis(900),
            "expected ~1s wait, got {elapsed:?}"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn json_body_sets_content_type_and_serializes() {
        // Echo back the body so we can verify both are right.
        let app = Router::new().route(
            "/",
            post(|req: axum::http::Request<axum::body::Body>| async move {
                let ct = req
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let body = axum::body::to_bytes(req.into_body(), 1 << 16)
                    .await
                    .unwrap();
                axum::Json(serde_json::json!({"ct": ct, "body": String::from_utf8_lossy(&body)}))
            }),
        );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder().build().unwrap();
        let resp = client
            .post(url)
            .json(&serde_json::json!({"k": "v"}))
            .unwrap()
            .send()
            .await
            .unwrap();
        let v: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(v["ct"], "application/json");
        assert!(v["body"].as_str().unwrap().contains("\"k\":\"v\""));
        srv.abort();
    }

    #[tokio::test]
    async fn user_agent_default_includes_crate_version() {
        let app = Router::new().route(
            "/",
            get(|req: axum::http::Request<axum::body::Body>| async move {
                req.headers()
                    .get("user-agent")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned()
            }),
        );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder().build().unwrap();
        let resp = client.get(url).send().await.unwrap();
        let ua = resp.text().await.unwrap();
        assert!(ua.starts_with("rustango-http/"));
        srv.abort();
    }

    #[tokio::test]
    async fn user_agent_override_takes_precedence() {
        let app = Router::new().route(
            "/",
            get(|req: axum::http::Request<axum::body::Body>| async move {
                req.headers()
                    .get("user-agent")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned()
            }),
        );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder()
            .user_agent("acme/1.0")
            .build()
            .unwrap();
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.text().await.unwrap(), "acme/1.0");
        srv.abort();
    }

    /// A handler that answers `status` with `Location: to`, counting hits.
    fn redirect_to(
        status: axum::http::StatusCode,
        to: String,
        hits: StdArc<AtomicUsize>,
    ) -> axum::routing::MethodRouter {
        axum::routing::any(move || {
            let (to, hits) = (to.clone(), hits.clone());
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (status, [("location", to)])
            }
        })
    }

    /// Echoes the named request header, or "" when absent.
    fn echo(name: &'static str) -> axum::routing::MethodRouter {
        axum::routing::any(
            move |req: axum::http::Request<axum::body::Body>| async move {
                req.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned()
            },
        )
    }

    #[tokio::test]
    async fn redirects_are_not_followed_by_default() {
        let landed = StdArc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/",
                redirect_to(
                    axum::http::StatusCode::FOUND,
                    "/next".into(),
                    StdArc::default(),
                ),
            )
            .route(
                "/next",
                redirect_to(axum::http::StatusCode::OK, String::new(), landed.clone()),
            );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder().build().unwrap();
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.status(), 302);
        assert_eq!(resp.headers()["location"], "/next");
        assert_eq!(landed.load(Ordering::SeqCst), 0);
        srv.abort();
    }

    #[tokio::test]
    async fn same_origin_redirect_keeps_headers_and_stops_at_the_limit() {
        let app = Router::new()
            .route(
                "/",
                redirect_to(
                    axum::http::StatusCode::FOUND,
                    "/key".into(),
                    StdArc::default(),
                ),
            )
            .route("/key", echo("x-api-key"))
            .route(
                "/loop",
                redirect_to(
                    axum::http::StatusCode::FOUND,
                    "/loop".into(),
                    StdArc::default(),
                ),
            );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder().redirects(2).build().unwrap();
        let resp = client
            .get(&*url)
            .header("x-api-key", "k1")
            .unwrap()
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "k1");
        // Out of hops: the last 3xx comes back instead of an error.
        let resp = client.get(format!("{url}/loop")).send().await.unwrap();
        assert_eq!(resp.status(), 302);
        srv.abort();
    }

    #[tokio::test]
    async fn cross_origin_redirect_drops_every_caller_header() {
        let other = Router::new()
            .route("/key", echo("x-api-key"))
            .route("/tenant", echo("x-tenant"))
            .route("/ua", echo("user-agent"));
        let (other_url, other_srv) = start(other).await;
        let app = Router::new().route(
            "/{to}",
            axum::routing::get(
                move |axum::extract::Path(to): axum::extract::Path<String>| {
                    let loc = format!("{other_url}/{to}");
                    async move { (axum::http::StatusCode::FOUND, [("location", loc)]) }
                },
            ),
        );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder()
            .redirects(3)
            .default_header("x-tenant", "t1")
            .unwrap()
            .build()
            .unwrap();
        let fetch = |path: &'static str| {
            let req = client
                .get(format!("{url}/{path}"))
                .header("x-api-key", "k1")
                .unwrap();
            async move { req.send().await.unwrap().text().await.unwrap() }
        };
        assert_eq!(fetch("key").await, "", "per-request header crossed origins");
        assert_eq!(fetch("tenant").await, "", "default header crossed origins");
        assert!(fetch("ua").await.starts_with("rustango-http/"));
        srv.abort();
        other_srv.abort();
    }

    /// Echoes method, Content-Type and body.
    fn echo_request() -> axum::routing::MethodRouter {
        axum::routing::any(
            |m: Method, req: axum::http::Request<axum::body::Body>| async move {
                let ct = req
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let body = axum::body::to_bytes(req.into_body(), 1 << 16)
                    .await
                    .unwrap();
                format!("{m} {ct} {}", String::from_utf8_lossy(&body))
            },
        )
    }

    #[tokio::test]
    async fn redirect_307_resends_the_body_and_303_drops_it_with_its_type() {
        let app = Router::new()
            .route("/echo", echo_request())
            .route(
                "/307",
                redirect_to(
                    axum::http::StatusCode::TEMPORARY_REDIRECT,
                    "/echo".into(),
                    StdArc::default(),
                ),
            )
            .route(
                "/303",
                redirect_to(
                    axum::http::StatusCode::SEE_OTHER,
                    "/echo".into(),
                    StdArc::default(),
                ),
            );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder().redirects(1).build().unwrap();
        let send =
            |req: RequestBuilder| async move { req.send().await.unwrap().text().await.unwrap() };
        let json = |path: &str| {
            client
                .post(format!("{url}{path}"))
                .json(&serde_json::json!({"k": 1}))
                .unwrap()
        };
        assert_eq!(send(json("/307")).await, r#"POST application/json {"k":1}"#);
        assert_eq!(send(json("/303")).await, "GET  ");
        // A Content-Type set by hand goes with the body too.
        let typed = client
            .post(format!("{url}/303"))
            .header("content-type", "text/plain")
            .unwrap()
            .body(b"x".to_vec());
        assert_eq!(send(typed).await, "GET  ");
        let typed_client = HttpClient::builder()
            .redirects(1)
            .default_header("content-type", "text/plain")
            .unwrap()
            .build()
            .unwrap();
        let typed = typed_client.post(format!("{url}/303")).body(b"x".to_vec());
        assert_eq!(send(typed).await, "GET  ");
        srv.abort();
    }

    #[tokio::test]
    async fn redirect_307_does_not_resend_a_body_to_another_origin() {
        let hits = StdArc::new(AtomicUsize::new(0));
        let other = Router::new().route(
            "/",
            redirect_to(axum::http::StatusCode::OK, String::new(), hits.clone()),
        );
        let (other_url, other_srv) = start(other).await;
        let app = Router::new().route(
            "/",
            redirect_to(
                axum::http::StatusCode::TEMPORARY_REDIRECT,
                format!("{other_url}/"),
                StdArc::default(),
            ),
        );
        let (url, srv) = start(app).await;

        let client = HttpClient::builder().redirects(2).build().unwrap();
        let resp = client
            .post(url)
            .body(b"secret".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 307);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        srv.abort();
        other_srv.abort();
    }

    #[tokio::test]
    async fn headers_stay_off_after_the_chain_returns_to_the_first_origin() {
        let other = Router::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/key", echo("x-api-key")).route(
            "/",
            redirect_to(
                axum::http::StatusCode::FOUND,
                format!("{other_url}/back"),
                StdArc::default(),
            ),
        );
        let (url, srv) = start(app).await;
        // The other origin sends the chain back to the first one.
        let other = other.route(
            "/back",
            redirect_to(
                axum::http::StatusCode::FOUND,
                format!("{url}/key"),
                StdArc::default(),
            ),
        );
        let other_srv = tokio::spawn(async move { axum::serve(listener, other).await.unwrap() });

        let client = HttpClient::builder()
            .redirects(3)
            .default_header("x-api-key", "k1")
            .unwrap()
            .build()
            .unwrap();
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "");
        srv.abort();
        other_srv.abort();
    }

    #[test]
    fn an_https_to_http_hop_is_not_followed() {
        let start: Url = "https://a.test/".parse().unwrap();
        let hop = Hop {
            url: start.clone(),
            method: Method::GET,
            body: None,
            content_type: None,
        };
        let to = |loc: &str| -> Response {
            axum::http::Response::builder()
                .status(301)
                .header("location", loc)
                .body(Vec::<u8>::new())
                .unwrap()
                .into()
        };
        assert!(hop.redirected(&to("http://a.test/x"), &start).is_none());
        assert!(hop.redirected(&to("https://a.test/x"), &start).is_some());
    }

    #[tokio::test]
    async fn egress_guard_refuses_a_loopback_first_hop() {
        let hits = StdArc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/",
            redirect_to(axum::http::StatusCode::OK, String::new(), hits.clone()),
        );
        let (url, srv) = start(app).await;

        let egress = crate::http::outbound::Egress::public().unwrap();
        let client = HttpClient::builder().egress(egress).build().unwrap();
        let err = client.get(url).send().await.unwrap_err();
        assert!(
            matches!(err, HttpError::Target(TargetError::Blocked)),
            "{err:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        srv.abort();
    }

    #[tokio::test]
    async fn egress_guard_refuses_a_redirect_to_loopback() {
        use crate::http::outbound::{self, Allowlist, TargetPolicy};

        let (first, second) = (
            StdArc::new(AtomicUsize::new(0)),
            StdArc::new(AtomicUsize::new(0)),
        );
        let inner = Router::new().route(
            "/",
            redirect_to(axum::http::StatusCode::OK, String::new(), second.clone()),
        );
        let (inner_url, inner_srv) = start(inner).await;
        let app = Router::new().route(
            "/",
            redirect_to(
                axum::http::StatusCode::FOUND,
                format!("{inner_url}/"),
                first.clone(),
            ),
        );
        let (url, srv) = start(app).await;
        let port = url.rsplit(':').next().unwrap();

        // `localhost` is allowed by name; the 127.0.0.1 literal is not.
        let egress = outbound::shared(TargetPolicy::Public(Allowlist::parse("localhost"))).unwrap();
        let client = HttpClient::builder()
            .redirects(3)
            .egress(egress)
            .build()
            .unwrap();
        let err = client
            .get(format!("http://localhost:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(
            matches!(err, HttpError::Target(TargetError::Blocked)),
            "{err:?}"
        );
        assert_eq!(
            first.load(Ordering::SeqCst),
            1,
            "the allowed first hop went out"
        );
        assert_eq!(
            second.load(Ordering::SeqCst),
            0,
            "the loopback hop was refused"
        );
        srv.abort();
        inner_srv.abort();
    }

    #[tokio::test]
    async fn invalid_url_returns_url_error() {
        let client = HttpClient::builder().build().unwrap();
        let err = client.get("not a url").send().await.unwrap_err();
        assert!(matches!(err, HttpError::Url(_)));
    }
}
