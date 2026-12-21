//! Microsoft Entra ID sign-in for Azure services: access tokens for a
//! managed identity, workload identity or client secret.
//!
//! ```no_run
//! # async fn f() -> Result<(), rustango::azure::AzureAuthError> {
//! use rustango::azure::{AzureCredential, AzureIdentity};
//!
//! let cred = AzureCredential::new(AzureIdentity::from_env()?)?;
//! let token = cred.token("https://vault.azure.net/.default").await?;
//! let header = format!("Bearer {}", token.secret());
//! # Ok(()) }
//! ```
//!
//! Tokens are cached per scope until shortly before they end; clones
//! share the cache. Plain HTTP over `reqwest`, no Azure SDK.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::http::reqwest::{capped_body, BodyError};
use crate::http::url_codec::url_encode;
use crate::token_slot::{parse_token_reply, Fetched, TokenReply, TokenSlot, TOKEN_BODY_MAX};

mod identity;
pub use identity::AzureIdentity;

const IMDS_URL: &str = "http://169.254.169.254/metadata/identity/oauth2/token";
const DEFAULT_AUTHORITY: &str = "https://login.microsoftonline.com";
/// Renew a token at most this long before it ends.
const MAX_MARGIN: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The whole token request, reply included.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Why there is no token. Never holds the reply body or a secret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AzureAuthError {
    /// The identity is missing a setting, or a setting is not valid.
    #[error("Azure sign-in is not set up: {0}")]
    NotConfigured(String),
    /// The token endpoint said no. `code` is its short error code, such
    /// as `invalid_client`, when it sent one.
    #[error("Azure refused the sign-in: HTTP {status}{}", code.as_deref().map(|c| format!(" ({c})")).unwrap_or_default())]
    Rejected { status: u16, code: Option<String> },
    /// The token endpoint could not be reached, was busy, or gave a reply
    /// that is not a token. Trying again later may work.
    #[error("Azure sign-in is unavailable: {0}")]
    Unavailable(String),
}

/// An access token. `Debug` hides it; [`Self::secret`] gives the text.
#[derive(Clone)]
pub struct AccessToken {
    secret: Arc<str>,
    /// Which fetch made it, so a 401 drops only that one.
    id: u64,
}

impl AccessToken {
    /// The token text, for an `Authorization: Bearer` header.
    #[must_use]
    pub fn secret(&self) -> &str {
        &self.secret
    }
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccessToken(<redacted>)")
    }
}

/// Gets and caches Entra ID access tokens for one identity.
///
/// Each scope has its own token and lock: callers that need a new one at
/// the same time share one request, and its error. A token is renewed
/// before it ends (300 s, or a tenth of its life when that is shorter);
/// if that fails, the old one is used until it really ends.
///
/// It has its own HTTP client: no redirects, a 30 s limit, and no proxy
/// for a managed identity, whose token travels over plain HTTP.
#[derive(Clone)]
pub struct AzureCredential {
    settings: Arc<Settings>,
    http: reqwest::Client,
    cache: Arc<Cache>,
}

type Slot = TokenSlot<AccessToken, AzureAuthError>;
type Cache = std::sync::Mutex<HashMap<String, Arc<Slot>>>;

struct Settings {
    identity: AzureIdentity,
    /// Overrides the IMDS / App Service / login URL.
    token_url: Option<String>,
    /// `(IDENTITY_ENDPOINT, IDENTITY_HEADER)` on App Service.
    app_service: Option<(String, String)>,
    authority: String,
}

impl std::fmt::Debug for AzureCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AzureCredential")
            .field("identity", &self.settings.identity)
            .field("token_url", &self.settings.token_url)
            .finish_non_exhaustive()
    }
}

impl crate::http::reqwest::WithHttp for AzureCredential {
    /// Use your own client for the token requests. Turn its redirects off,
    /// and its proxy too for a managed identity. Tokens fetched so far are
    /// not shared with the new one.
    fn with_http(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self.cache = Arc::default();
        self
    }
}

impl AzureCredential {
    /// A credential for `identity`. On App Service it reads
    /// `IDENTITY_ENDPOINT` and `IDENTITY_HEADER`; `AZURE_AUTHORITY_HOST`
    /// replaces the public cloud's login host.
    ///
    /// # Errors
    /// [`AzureAuthError::NotConfigured`] when the tenant id is not a GUID
    /// or a domain name.
    pub fn new(identity: AzureIdentity) -> Result<Self, AzureAuthError> {
        let app_service = std::env::var("IDENTITY_ENDPOINT")
            .ok()
            .zip(std::env::var("IDENTITY_HEADER").ok());
        let authority = std::env::var("AZURE_AUTHORITY_HOST")
            .ok()
            .map(|h| h.trim_end_matches('/').to_owned());
        Self::with_settings(identity, None, app_service, authority)
    }

    fn with_settings(
        identity: AzureIdentity,
        token_url: Option<String>,
        app_service: Option<(String, String)>,
        authority: Option<String>,
    ) -> Result<Self, AzureAuthError> {
        identity.validate()?;
        let http = own_client(
            identity.is_managed(),
            crate::http::reqwest::client_builder(),
        );
        Ok(Self {
            settings: Arc::new(Settings {
                identity,
                token_url,
                app_service,
                authority: authority.unwrap_or_else(|| DEFAULT_AUTHORITY.to_owned()),
            }),
            http,
            cache: Arc::default(),
        })
    }

    /// A credential that asks `token_url` and ignores the environment.
    #[cfg(test)]
    pub(crate) fn for_test(
        identity: AzureIdentity,
        token_url: &str,
        app_service: Option<(String, String)>,
    ) -> Self {
        Self::with_settings(identity, Some(token_url.to_owned()), app_service, None).unwrap()
    }

    /// Ask this URL for tokens instead of the metadata service, the App
    /// Service endpoint or the login host: a sovereign cloud or a test.
    #[must_use]
    pub fn token_url(mut self, url: impl Into<String>) -> Self {
        self.settings = Arc::new(Settings {
            identity: self.settings.identity.clone(),
            token_url: Some(url.into()),
            app_service: self.settings.app_service.clone(),
            authority: self.settings.authority.clone(),
        });
        self.cache = Arc::default();
        self
    }

    /// A token for `scope`, such as `https://vault.azure.net/.default`.
    /// A managed identity asks for the scope without `/.default`.
    ///
    /// # Errors
    /// [`AzureAuthError`] when no token could be had.
    pub async fn token(&self, scope: &str) -> Result<AccessToken, AzureAuthError> {
        let resource = scope.strip_suffix("/.default").unwrap_or(scope);
        self.token_for(scope, resource).await
    }

    /// [`Self::token`] with the managed-identity resource named.
    pub(crate) async fn token_for(
        &self,
        scope: &str,
        resource: &str,
    ) -> Result<AccessToken, AzureAuthError> {
        if scope.is_empty() {
            return Err(AzureAuthError::NotConfigured(
                "the token scope is empty".into(),
            ));
        }
        let got = self.slot(scope).get(|| self.fetch(scope, resource)).await?;
        if let Some(why) = got.stale {
            tracing::warn!(target: "rustango::azure", "Azure token refresh failed: {why}");
        }
        Ok(got.value)
    }

    /// The service answered 401 to `token`: the next [`Self::token`] for
    /// `scope` fetches a new one, unless one came after `token` already.
    pub async fn refused(&self, scope: &str, token: &AccessToken) {
        let slot = self.cache().get(scope).cloned();
        if let Some(slot) = slot {
            slot.refused(|t| t.id == token.id).await;
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Slot>>> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn slot(&self, scope: &str) -> Arc<Slot> {
        self.cache().entry(scope.to_owned()).or_default().clone()
    }

    async fn fetch(
        &self,
        scope: &str,
        resource: &str,
    ) -> Result<Fetched<AccessToken>, AzureAuthError> {
        let s = &*self.settings;
        let req = match &s.identity {
            AzureIdentity::ManagedIdentity { client_id } => {
                let cid = client_id
                    .as_deref()
                    .map(|c| format!("&client_id={}", url_encode(c)))
                    .unwrap_or_default();
                let res = url_encode(resource);
                let (default, version, header) = match &s.app_service {
                    Some((url, secret)) => (
                        url.as_str(),
                        "2019-08-01",
                        ("x-identity-header", secret.as_str()),
                    ),
                    None => (IMDS_URL, "2018-02-01", ("metadata", "true")),
                };
                let url = s.token_url.as_deref().unwrap_or(default);
                if !is_safe_metadata_url(url) {
                    return Err(AzureAuthError::NotConfigured(
                        "the managed identity URL must be https, or http on this machine".into(),
                    ));
                }
                let url = format!("{url}?api-version={version}&resource={res}{cid}");
                self.http.get(url).header(header.0, header.1)
            }
            AzureIdentity::ClientSecret {
                tenant_id,
                client_id,
                client_secret,
            } => self.post_form(
                tenant_id,
                &[
                    ("grant_type", "client_credentials"),
                    ("client_id", client_id),
                    ("client_secret", client_secret),
                    ("scope", scope),
                ],
            )?,
            AzureIdentity::WorkloadIdentity {
                tenant_id,
                client_id,
                token_file,
            } => {
                // The file is rotated by the platform: read it every time.
                let assertion = tokio::fs::read_to_string(token_file).await.map_err(|e| {
                    AzureAuthError::NotConfigured(format!("the federated token file: {e}"))
                })?;
                self.post_form(
                    tenant_id,
                    &[
                        ("grant_type", "client_credentials"),
                        ("client_id", client_id),
                        (
                            "client_assertion_type",
                            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
                        ),
                        ("client_assertion", assertion.trim()),
                        ("scope", scope),
                    ],
                )?
            }
        };
        // Counted from before the request, so the token never outlives the server's clock.
        let asked = Instant::now();
        let unavailable = |e: reqwest::Error| {
            AzureAuthError::Unavailable(crate::http::reqwest::chain_without_url(e))
        };
        let resp = req.send().await.map_err(unavailable)?;
        let status = resp.status().as_u16();
        let body = capped_body(resp, TOKEN_BODY_MAX)
            .await
            .map_err(|e| match e {
                BodyError::Read(e) => unavailable(e),
                BodyError::TooLarge { .. } => {
                    AzureAuthError::Unavailable("the token reply is too large".into())
                }
            })?;
        let (token, life) = match parse_token_reply(status, &body) {
            TokenReply::Granted { token, life } => (token, life),
            TokenReply::Refused { status, .. } if status >= 500 || status == 429 => {
                return Err(AzureAuthError::Unavailable(format!(
                    "the token endpoint answered HTTP {status}"
                )))
            }
            TokenReply::Refused { status, code } => {
                return Err(AzureAuthError::Rejected { status, code })
            }
            TokenReply::Malformed(what) => {
                return Err(AzureAuthError::Unavailable(format!(
                    "the token reply {what}"
                )))
            }
        };
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Ok(Fetched {
            value: AccessToken {
                secret: token.into(),
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            },
            refresh: asked + life - margin(life),
            ends: asked + life,
        })
    }

    /// A login POST. Its form holds a secret or assertion, so the URL must
    /// be `https`; plain `http` only to this machine, for tests.
    fn post_form(
        &self,
        tenant: &str,
        form: &[(&str, &str)],
    ) -> Result<reqwest::RequestBuilder, AzureAuthError> {
        let s = &*self.settings;
        let url = s
            .token_url
            .clone()
            .unwrap_or_else(|| format!("{}/{tenant}/oauth2/v2.0/token", s.authority));
        if !is_safe_login_url(&url) {
            return Err(AzureAuthError::NotConfigured(
                "the login URL must be https".into(),
            ));
        }
        let body: Vec<String> = form
            .iter()
            .map(|(k, v)| format!("{k}={}", url_encode(v)))
            .collect();
        Ok(self
            .http
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body.join("&")))
    }
}

/// `https`, or `http` to a loopback host.
fn is_safe_login_url(url: &str) -> bool {
    url.starts_with("https://")
        || plain_http_host(url).is_some_and(|h| matches!(h, "127.0.0.1" | "[::1]" | "localhost"))
}

/// Also plain `http` to a link-local address, which never leaves the machine's
/// network link: Azure's metadata service has no `https`.
fn is_safe_metadata_url(url: &str) -> bool {
    is_safe_login_url(url)
        || plain_http_host(url)
            .and_then(|h| h.parse::<std::net::Ipv4Addr>().ok())
            .is_some_and(|ip| ip.is_link_local())
}

/// The host of an `http://` URL, without its port.
fn plain_http_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("http://")?;
    let host = rest.split('/').next().unwrap_or_default();
    Some(host.rsplit_once(':').map_or(host, |(h, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            host
        }
    }))
}

/// The token client: no redirects, a short limit, and no proxy when the
/// token comes over plain HTTP.
fn own_client(managed: bool, builder: reqwest::ClientBuilder) -> reqwest::Client {
    let builder = builder
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TIMEOUT);
    let builder = if managed { builder.no_proxy() } else { builder };
    builder.build().expect("reqwest client builds")
}

/// How long before its end a token of `life` is renewed.
fn margin(life: Duration) -> Duration {
    MAX_MARGIN.min(life / 10)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    const SECRET: &str = "s3cr3t-value";

    type Reply = (u16, String, String);
    type Log = Arc<Mutex<Vec<String>>>;

    /// An HTTP server that answers `respond(n, request)` for the n-th
    /// request (1-based) and logs each request's line and body.
    async fn serve(
        respond: impl Fn(usize, &str) -> Reply + Send + Sync + 'static,
    ) -> (String, Log) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let log: Log = Arc::default();
        let (seen, respond, n) = (
            log.clone(),
            Arc::new(respond),
            Arc::new(AtomicUsize::new(0)),
        );
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (seen, respond, n) = (seen.clone(), respond.clone(), n.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i;
                        }
                        let read = sock.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    let len: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().to_owned())
                        })
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    while buf.len() < head_end + 4 + len {
                        let read = sock.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                    }
                    let body = String::from_utf8_lossy(&buf[head_end + 4..]).into_owned();
                    let request = format!("{}\n{body}", head.lines().next().unwrap_or(""));
                    let i = n.fetch_add(1, Ordering::SeqCst) + 1;
                    let (status, extra, reply) = respond(i, &request);
                    seen.lock().unwrap().push(request);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let out = format!(
                        "HTTP/1.1 {status} X\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = sock.write_all(out.as_bytes()).await;
                });
            }
        });
        (url, log)
    }

    fn grant(n: usize, expires_in: u64) -> Reply {
        let body = format!("{{\"access_token\":\"tok{n}\",\"token_type\":\"Bearer\",\"expires_in\":\"{expires_in}\"}}");
        (200, String::new(), body)
    }

    fn managed(url: &str) -> AzureCredential {
        AzureCredential::for_test(
            AzureIdentity::managed_identity(),
            &format!("{url}/token"),
            None,
        )
    }

    fn lines(log: &Log) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .map(|r| r.lines().next().unwrap_or("").to_owned())
            .collect()
    }

    #[tokio::test]
    async fn each_scope_has_its_own_token() {
        let (url, log) = serve(|n, _| grant(n, 3600)).await;
        let cred = managed(&url);
        let clone = cred.clone();
        let vault = "https://vault.azure.net/.default";
        assert_eq!(cred.token(vault).await.unwrap().secret(), "tok1");
        assert_eq!(
            cred.token("https://x.example/.default")
                .await
                .unwrap()
                .secret(),
            "tok2"
        );
        assert_eq!(
            clone.token(vault).await.unwrap().secret(),
            "tok1",
            "clones share it"
        );
        assert_eq!(
            lines(&log),
            [
                "GET /token?api-version=2018-02-01&resource=https%3A%2F%2Fvault.azure.net HTTP/1.1",
                "GET /token?api-version=2018-02-01&resource=https%3A%2F%2Fx.example HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn a_client_secret_posts_the_scope_as_given() {
        let (url, log) = serve(|n, _| grant(n, 3600)).await;
        let cred = AzureCredential::for_test(
            AzureIdentity::ClientSecret {
                tenant_id: "t-1".into(),
                client_id: "app".into(),
                client_secret: SECRET.into(),
            },
            &format!("{url}/token"),
            None,
        );
        cred.token("https://vault.azure.net/.default")
            .await
            .unwrap();
        let req = log.lock().unwrap()[0].clone();
        assert_eq!(
            req,
            "POST /token HTTP/1.1\ngrant_type=client_credentials&client_id=app\
             &client_secret=s3cr3t-value&scope=https%3A%2F%2Fvault.azure.net%2F.default"
        );
    }

    /// Two callers sent the same token and both got a 401: one new token.
    #[tokio::test]
    async fn a_401_seen_twice_fetches_once() {
        let (url, log) = serve(|n, _| grant(n, 3600)).await;
        let cred = managed(&url);
        let scope = "https://vault.azure.net/.default";
        let (a, b) = (
            cred.token(scope).await.unwrap(),
            cred.token(scope).await.unwrap(),
        );
        cred.refused(scope, &a).await;
        assert_eq!(cred.token(scope).await.unwrap().secret(), "tok2");
        cred.refused(scope, &b).await;
        assert_eq!(cred.token(scope).await.unwrap().secret(), "tok2");
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    /// A 60 s token is renewed 6 s before its end, not on every call.
    #[tokio::test]
    async fn a_short_lived_token_is_cached() {
        let (url, log) = serve(|n, _| grant(n, 60)).await;
        let cred = managed(&url);
        for _ in 0..3 {
            assert_eq!(
                cred.token("https://a.example/.default")
                    .await
                    .unwrap()
                    .secret(),
                "tok1"
            );
        }
        assert_eq!(log.lock().unwrap().len(), 1);
        assert_eq!(margin(Duration::from_secs(60)), Duration::from_secs(6));
        assert_eq!(margin(Duration::from_secs(86_400)), MAX_MARGIN);
    }

    #[tokio::test]
    async fn waiters_share_one_failure() {
        let (url, log) = serve(|_, _| (503, String::new(), String::new())).await;
        let cred = managed(&url);
        let all = (0..10).map(|_| cred.token("https://a.example/.default"));
        let got = futures_util::future::join_all(all).await;
        assert!(
            got.iter()
                .all(|r| matches!(r, Err(AzureAuthError::Unavailable(_)))),
            "{got:?}"
        );
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    /// A managed identity's token goes over plain HTTP: never via a proxy.
    #[tokio::test]
    async fn a_managed_identity_never_uses_a_proxy() {
        let (proxy, proxied) = serve(|n, _| grant(n, 3600)).await;
        let (url, direct) = serve(|n, _| grant(n, 3600)).await;
        for managed_id in [true, false] {
            let builder =
                crate::http::reqwest::client_builder().proxy(reqwest::Proxy::http(&proxy).unwrap());
            let mut cred = managed(&url);
            cred.http = own_client(managed_id, builder);
            cred.token("https://a.example/.default").await.unwrap();
        }
        assert_eq!(
            direct.lock().unwrap().len(),
            1,
            "the managed identity went direct"
        );
        assert_eq!(
            proxied.lock().unwrap().len(),
            1,
            "the other one took the proxy"
        );
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let (other, hit) = serve(|n, _| grant(n, 3600)).await;
        let (url, _) =
            serve(move |_, _| (302, format!("location: {other}/token\r\n"), String::new())).await;
        let err = managed(&url)
            .token("https://a.example/.default")
            .await
            .unwrap_err();
        assert_eq!(
            err,
            AzureAuthError::Rejected {
                status: 302,
                code: None
            }
        );
        assert!(hit.lock().unwrap().is_empty());
    }

    /// A reply that echoes the request must not reach the error text.
    #[tokio::test]
    async fn errors_and_debug_never_hold_a_secret() {
        let replies: [(Reply, AzureAuthError); 3] = [
            (
                (
                    400,
                    String::new(),
                    format!("{{\"error\":\"invalid_client\",\"error_description\":\"{SECRET}\"}}"),
                ),
                AzureAuthError::Rejected {
                    status: 400,
                    code: Some("invalid_client".into()),
                },
            ),
            (
                (401, String::new(), format!("{{\"error\":\"{SECRET}\"}}")),
                AzureAuthError::Rejected {
                    status: 401,
                    code: None,
                },
            ),
            (
                (200, String::new(), format!("{{\"token\":\"{SECRET}\"}}")),
                AzureAuthError::Unavailable("the token reply has no access_token".into()),
            ),
        ];
        let id = AzureIdentity::ClientSecret {
            tenant_id: "t-1".into(),
            client_id: "app".into(),
            client_secret: SECRET.into(),
        };
        for (reply, want) in replies {
            let (url, _) = serve(move |_, _| reply.clone()).await;
            let cred = AzureCredential::for_test(id.clone(), &format!("{url}/token"), None);
            let err = cred.token("https://a.example/.default").await.unwrap_err();
            assert_eq!(err, want);
            let text = format!("{err} {err:?} {cred:?}");
            assert!(!text.contains(SECRET), "{text}");
        }
        let (url, _) = serve(|_, _| grant(1, 3600)).await;
        let token = managed(&url)
            .token("https://a.example/.default")
            .await
            .unwrap();
        assert_eq!(format!("{token:?}"), "AccessToken(<redacted>)");
    }

    /// The URL is not in the error: a token endpoint's query may name a client.
    #[tokio::test]
    async fn a_connection_error_has_no_url() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let err = managed(&url)
            .token("https://a.example/.default")
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, AzureAuthError::Unavailable(_)), "{text}");
        assert!(
            !text.contains("127.0.0.1") && !text.contains("/token"),
            "{text}"
        );
    }

    /// A client secret or assertion never goes over plain HTTP to another host.
    #[tokio::test]
    async fn a_login_url_must_be_https() {
        let id = AzureIdentity::ClientSecret {
            tenant_id: "t-1".into(),
            client_id: "app".into(),
            client_secret: SECRET.into(),
        };
        let cred = AzureCredential::for_test(id.clone(), "http://login.example/token", None);
        let err = cred.token("https://a.example/.default").await.unwrap_err();
        assert!(matches!(err, AzureAuthError::NotConfigured(_)), "{err}");
        let authority =
            AzureCredential::with_settings(id, None, None, Some("http://login.example".into()))
                .unwrap();
        let err = authority
            .token("https://a.example/.default")
            .await
            .unwrap_err();
        assert!(matches!(err, AzureAuthError::NotConfigured(_)), "{err}");
        assert!(is_safe_login_url("https://login.microsoftonline.us/t/x"));
        assert!(is_safe_login_url("http://127.0.0.1:8080/token"));
        assert!(!is_safe_login_url("http://127.0.0.1.evil.example/token"));
    }

    /// Hand-built identities use the constructors, as the variants are
    /// non-exhaustive outside the crate.
    #[test]
    fn identities_have_constructors() {
        assert!(matches!(
            AzureIdentity::user_assigned("cid"),
            AzureIdentity::ManagedIdentity { client_id: Some(c) } if c == "cid"
        ));
        assert!(matches!(
            AzureIdentity::client_secret("t", "c", "s"),
            AzureIdentity::ClientSecret { .. }
        ));
        assert!(matches!(
            AzureIdentity::workload_identity("t", "c", "/f"),
            AzureIdentity::WorkloadIdentity { .. }
        ));
    }

    #[test]
    fn a_tenant_id_cannot_inject_a_path() {
        let bad = AzureIdentity::ClientSecret {
            tenant_id: "x/../y".into(),
            client_id: "c".into(),
            client_secret: "s".into(),
        };
        assert!(matches!(
            AzureCredential::new(bad),
            Err(AzureAuthError::NotConfigured(_))
        ));
    }
}
