//! The reqwest surface, **exempt from semver**: it changes whenever the
//! reqwest version this crate builds against does.
//!
//! Every other rustango API is free of reqwest types, so a reqwest bump
//! is not a breaking change there. The hooks that take a reqwest client
//! or builder live here and may break in any release.

#[cfg(any(
    feature = "oauth2",
    feature = "http-client",
    feature = "azure-identity"
))]
use std::fmt;
use std::sync::{Arc, LazyLock, Once};
#[cfg(any(feature = "http-client", feature = "webhook-delivery"))]
use std::time::Duration;

pub use ::reqwest::{Client, ClientBuilder, Method, StatusCode, Url};

/// Changes the HTTP client builder, e.g. to add a root CA or an mTLS
/// identity. Redirect, proxy and address checks are set after it runs.
pub type ClientConfig = Arc<dyn Fn(ClientBuilder) -> ClientBuilder + Send + Sync>;

/// The `User-Agent` of [`client_builder`]; some APIs refuse a call without one.
const USER_AGENT: &str = concat!("rustango/", env!("CARGO_PKG_VERSION"));

/// A client builder on rustls with the ring provider and the pinned
/// webpki roots, the same on every host (a distroless image has no OS
/// trust store). Roots added with `tls_certs_merge` join the pinned ones.
/// It sends `rustango/<version>` as the `User-Agent` unless you set your own.
#[must_use]
pub fn client_builder() -> ClientBuilder {
    install_provider();
    Client::builder()
        .user_agent(USER_AGENT)
        .tls_certs_only(roots().iter().cloned())
}

fn roots() -> &'static [::reqwest::Certificate] {
    static ROOTS: LazyLock<Vec<::reqwest::Certificate>> = LazyLock::new(|| {
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|der| ::reqwest::Certificate::from_der(der.as_ref()).ok())
            .collect()
    });
    &ROOTS
}

/// How many pinned roots [`client_builder`] trusts.
#[doc(hidden)]
#[must_use]
pub fn pinned_root_count() -> usize {
    roots().len()
}

/// A default client from [`client_builder`].
///
/// # Panics
/// When the TLS setup is unusable, which no input can cause.
#[must_use]
pub fn client() -> Client {
    client_builder().build().expect("reqwest client builds")
}

/// A `Retry-After` in seconds or as an HTTP date; a past date is zero.
/// The caller sets the cap.
#[cfg(any(feature = "http-client", feature = "webhook-delivery"))]
pub(crate) fn retry_after(
    headers: &::reqwest::header::HeaderMap,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<Duration> {
    let v = headers.get(::reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs = v.trim().parse::<u64>().ok().or_else(|| {
        let now = u64::try_from(now.timestamp()).unwrap_or(0);
        crate::text::http_date::parse_http_date(v).map(|at| at.saturating_sub(now))
    })?;
    Some(Duration::from_secs(secs))
}

/// reqwest 0.13 builds no client until a rustls crypto provider is the
/// process default. Ours is ring; one an app installed first is kept.
fn install_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // ring on purpose (no aws-lc in the tree); rustls 0.23.48 deprecates it for lacking post-quantum kx.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Builds a rustango type around your own client.
#[cfg(feature = "http-client")]
pub trait FromReqwest: Sized {
    /// Wrap `client`; use it when it has custom TLS or proxy settings.
    fn from_reqwest(client: Client) -> Self;
}

/// Swaps the HTTP client of a storage backend or an Azure credential.
#[cfg(any(feature = "storage-s3", feature = "azure-identity"))]
pub trait WithHttp: Sized {
    /// Use your own client for custom timeouts, proxies or TLS roots.
    /// Turn its redirects off, as the default client does. Its own
    /// timeouts replace the defaults.
    #[must_use]
    fn with_http(self, http: Client) -> Self;
}

/// Adjusts the HTTP client of an OAuth2/OIDC provider.
#[cfg(feature = "oauth2")]
pub trait WithClientConfig: Sized {
    /// Adjust the token and userinfo client, e.g. a private root CA. It
    /// runs once per provider and the client is reused; call it again to
    /// pick up a rotated cert. Any proxy it sets is dropped (use
    /// `RUSTANGO_OUTBOUND_PROXY`); a `.resolve` override skips the
    /// connect-time address check.
    #[must_use]
    fn with_client_config(
        self,
        f: impl Fn(ClientBuilder) -> ClientBuilder + Send + Sync + 'static,
    ) -> Self;
}

/// An error and its sources on one line, so no reqwest type crosses our API.
#[cfg(any(
    feature = "http-client",
    feature = "oauth2",
    feature = "webhook-delivery",
    feature = "azure-identity",
    feature = "storage-s3"
))]
pub(crate) fn chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let m = s.to_string();
        if !out.ends_with(&m) {
            out.push_str(": ");
            out.push_str(&m);
        }
        source = s.source();
    }
    out
}

/// [`chain`] without the URL, which may carry a signature or token.
#[cfg(any(
    feature = "http-client",
    feature = "webhook-delivery",
    feature = "azure-identity",
    feature = "storage-s3"
))]
pub(crate) fn chain_without_url(e: ::reqwest::Error) -> String {
    chain(&e.without_url())
}

/// Read `resp`'s whole body, or fail once it passes `max` bytes, so a
/// hostile server cannot make us buffer an unbounded answer.
#[cfg(any(
    feature = "oauth2",
    feature = "http-client",
    feature = "azure-identity"
))]
pub(crate) async fn capped_body(
    mut resp: ::reqwest::Response,
    max: usize,
) -> Result<Vec<u8>, BodyError> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(BodyError::Read)? {
        if buf.len() + chunk.len() > max {
            return Err(BodyError::TooLarge { max });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Why [`capped_body`] failed.
#[cfg(any(
    feature = "oauth2",
    feature = "http-client",
    feature = "azure-identity"
))]
#[derive(Debug)]
pub(crate) enum BodyError {
    TooLarge { max: usize },
    Read(::reqwest::Error),
}

#[cfg(any(
    feature = "oauth2",
    feature = "http-client",
    feature = "azure-identity"
))]
impl fmt::Display for BodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { max } => write!(f, "response body exceeds {max} bytes"),
            Self::Read(e) => write!(f, "read body: {e}"),
        }
    }
}
