//! OAuth2 client credentials: a service signs in as itself, with no user.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ::reqwest::header::{HeaderValue, AUTHORIZATION};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::Mutex;

use super::{HttpClient, HttpError};
use crate::http::outbound::{self, Egress};
use crate::http::url_codec::url_encode;

/// Ask for a new token this long before the old one ends.
const MARGIN: Duration = Duration::from_secs(60);
/// Lifetime of a token whose reply names none.
const NO_EXPIRY: Duration = Duration::from_secs(300);
const BODY_MAX: usize = 64 << 10;

/// Signs an [`HttpClient`]'s requests with a token from an OAuth2 token
/// endpoint (`grant_type=client_credentials`), for APIs one service calls as
/// itself. Give it to
/// [`HttpClientBuilder::client_credentials`](super::HttpClientBuilder::client_credentials).
///
/// ```no_run
/// # fn f(secret: String) -> Result<(), rustango::http::http_client::HttpError> {
/// use rustango::http::http_client::{ClientCredentials, HttpClient};
/// let login = ClientCredentials::new("https://idp.example.com/oauth2/token", "my-app", secret)
///     .scope("orders.read");
/// let orders = HttpClient::builder().client_credentials(login).build()?;
/// # Ok(()) }
/// ```
///
/// The token is kept until shortly before it ends; callers that need a new one
/// at the same time share one request. Clones share the token. `Debug` shows
/// neither the secret nor the token, and no error or log line carries them.
#[derive(Clone)]
pub struct ClientCredentials {
    token_url: String,
    client_id: String,
    secret: String,
    params: Vec<(String, String)>,
    basic: bool,
    pub(super) egress: Option<Egress>,
    slot: Arc<Mutex<Slot>>,
}

#[derive(Default)]
struct Slot {
    token: Option<Token>,
    /// The last failure, for callers that were already waiting on it.
    failed: Option<(Instant, String)>,
}

struct Token {
    /// `Bearer …`, marked sensitive.
    header: HeaderValue,
    refresh: Instant,
    ends: Instant,
}

impl std::fmt::Debug for ClientCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientCredentials").finish_non_exhaustive()
    }
}

impl ClientCredentials {
    /// The token endpoint and the app's own id and secret there. Use an
    /// `https` URL: the secret travels to it.
    #[must_use]
    pub fn new(
        token_url: impl Into<String>,
        client_id: impl Into<String>,
        secret: impl Into<String>,
    ) -> Self {
        Self {
            token_url: token_url.into(),
            client_id: client_id.into(),
            secret: secret.into(),
            params: Vec::new(),
            basic: false,
            egress: None,
            slot: Arc::default(),
        }
    }

    /// The rights to ask for; several are separated by a space.
    #[must_use]
    pub fn scope(self, scope: impl Into<String>) -> Self {
        self.param("scope", scope)
    }

    /// One more form field some servers need, such as `audience` or `resource`.
    #[must_use]
    pub fn param(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.params.push((name.into(), value.into()));
        self.with_own_token()
    }

    /// Send the id and secret as an HTTP Basic header, not in the form.
    #[must_use]
    pub fn basic_auth(mut self) -> Self {
        self.basic = true;
        self.with_own_token()
    }

    /// Which addresses the token endpoint may have. Without it the client's
    /// own [`Egress`] applies, else public addresses and the operator's
    /// `RUSTANGO_OUTBOUND_ALLOW` list. For a URL a tenant set, pass
    /// [`Egress::tenant_allowed`].
    #[must_use]
    pub fn egress(mut self, egress: Egress) -> Self {
        self.egress = Some(egress);
        self.with_own_token()
    }

    /// A clone with other settings must not read the first one's token.
    fn with_own_token(mut self) -> Self {
        self.slot = Arc::default();
        self
    }

    /// The `Authorization` value for one request, from the cache or `http`.
    /// Boxed: `http` sends through the code that calls this.
    pub(super) fn header<'a>(
        &'a self,
        http: &'a HttpClient,
    ) -> BoxFuture<'a, Result<HeaderValue, HttpError>> {
        Box::pin(async move {
            let asked = Instant::now();
            // Held across the fetch, so concurrent callers share it.
            let mut slot = self.slot.lock().await;
            let now = Instant::now();
            if let Some(t) = slot.token.as_ref().filter(|t| now < t.refresh) {
                return Ok(t.header.clone());
            }
            let fetched = match &slot.failed {
                // It failed while this caller waited: the answer is the same.
                Some((at, why)) if *at >= asked => Err(why.clone()),
                _ => self.fetch(http).await,
            };
            match fetched {
                Ok(token) => {
                    let header = token.header.clone();
                    *slot = Slot {
                        token: Some(token),
                        failed: None,
                    };
                    Ok(header)
                }
                Err(why) => {
                    slot.failed = Some((Instant::now(), why.clone()));
                    // The old token still works for a moment.
                    match slot.token.as_ref().filter(|t| Instant::now() < t.ends) {
                        Some(t) => {
                            tracing::warn!(target: "rustango::http", "access token refresh failed: {why}");
                            Ok(t.header.clone())
                        }
                        None => Err(HttpError::Token(why)),
                    }
                }
            }
        })
    }

    /// The API refused `sent` with a 401: the next request gets a new token.
    pub(super) async fn refused(&self, sent: &HeaderValue) {
        let mut slot = self.slot.lock().await;
        if slot.token.as_ref().is_some_and(|t| t.header == *sent) {
            slot.token = None;
        }
    }

    /// Ask for a token. The error text never holds the reply's body.
    async fn fetch(&self, http: &HttpClient) -> Result<Token, String> {
        let mut form = vec![("grant_type", "client_credentials")];
        if !self.basic {
            form.push(("client_id", &self.client_id));
            form.push(("client_secret", &self.secret));
        }
        form.extend(self.params.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let body: Vec<String> = form
            .iter()
            .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
            .collect();
        // Safe to repeat: a second token does not undo the first.
        let mut req = http
            .post(self.token_url.as_str())
            .body(body.join("&"))
            .send_with_retry(true);
        req.content_type = Some(HeaderValue::from_static(
            "application/x-www-form-urlencoded",
        ));
        req.headers.insert(
            ::reqwest::header::ACCEPT,
            HeaderValue::from_static("application/json"),
        );
        if self.basic {
            let pair = format!(
                "{}:{}",
                url_encode(&self.client_id),
                url_encode(&self.secret)
            );
            let value = sensitive(&format!("Basic {}", STANDARD.encode(pair)))?;
            req.headers.insert(AUTHORIZATION, value);
        }

        // Counted from before the request, so the token never outlives the server's clock.
        let asked = Instant::now();
        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status();
        let body = outbound::capped_body(resp, BODY_MAX)
            .await
            .map_err(|_| "the token endpoint's reply could not be read".to_owned())?;
        let json: Value = serde_json::from_slice(&body).unwrap_or_default();
        if !status.is_success() {
            let code = json["error"].as_str().and_then(known_error);
            return Err(format!(
                "the token endpoint answered HTTP {}{}",
                status.as_u16(),
                code.map(|c| format!(" ({c})")).unwrap_or_default()
            ));
        }
        let token = json["access_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or("the token endpoint's reply has no access_token")?;
        if json["token_type"]
            .as_str()
            .is_some_and(|t| !t.eq_ignore_ascii_case("bearer"))
        {
            return Err("the token endpoint gave a token that is not a Bearer token".into());
        }
        // Some servers send the number as text.
        let life = json["expires_in"]
            .as_u64()
            .or_else(|| json["expires_in"].as_str()?.trim().parse().ok())
            .map_or(NO_EXPIRY, |s| Duration::from_secs(s.min(365 * 86_400)));
        Ok(Token {
            header: sensitive(&format!("Bearer {token}"))?,
            refresh: asked + life.saturating_sub(MARGIN.min(life / 2)),
            ends: asked + life,
        })
    }
}

/// A header value the HTTP stack leaves out of its own debug output.
fn sensitive(value: &str) -> Result<HeaderValue, String> {
    let mut value = HeaderValue::from_str(value)
        .map_err(|_| "the credentials do not fit in an HTTP header".to_owned())?;
    value.set_sensitive(true);
    Ok(value)
}

/// The error codes of RFC 6749 §5.2. Any other text stays out of the message:
/// a server may echo the request in it.
fn known_error(code: &str) -> Option<&'static str> {
    [
        "invalid_request",
        "invalid_client",
        "invalid_grant",
        "unauthorized_client",
        "unsupported_grant_type",
        "invalid_scope",
    ]
    .into_iter()
    .find(|known| *known == code)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{any, post};
    use axum::{Json, Router};
    use serde_json::json;

    use super::super::RetryPolicy;
    use super::*;
    use crate::http::outbound::{shared, Allowlist, TargetPolicy};

    const SECRET: &str = "s3cr3t/with+signs&more";

    /// One server that is both the token endpoint and the API.
    #[derive(Clone)]
    struct Srv {
        tokens: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
        /// The last token request: its Authorization header and form.
        asked: Arc<std::sync::Mutex<(Option<String>, String)>>,
        reply: Arc<dyn Fn(usize) -> Response + Send + Sync>,
        /// The API answers 401 to this token.
        revoked: &'static str,
    }

    impl Srv {
        fn new(reply: impl Fn(usize) -> Response + Send + Sync + 'static) -> Self {
            Self {
                tokens: Arc::default(),
                calls: Arc::default(),
                asked: Arc::default(),
                reply: Arc::new(reply),
                revoked: "",
            }
        }

        fn counts(&self) -> (usize, usize) {
            (
                self.tokens.load(Ordering::SeqCst),
                self.calls.load(Ordering::SeqCst),
            )
        }

        async fn start(&self) -> String {
            let auth = |h: &HeaderMap| {
                h.get("authorization")
                    .map(|v| v.to_str().unwrap().to_owned())
            };
            let app = Router::new()
                .route(
                    "/token",
                    post(
                        move |State(s): State<Srv>, h: HeaderMap, body: String| async move {
                            let n = s.tokens.fetch_add(1, Ordering::SeqCst) + 1;
                            *s.asked.lock().unwrap() = (auth(&h), body);
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            (s.reply)(n)
                        },
                    ),
                )
                .route(
                    "/api",
                    any(move |State(s): State<Srv>, h: HeaderMap| async move {
                        s.calls.fetch_add(1, Ordering::SeqCst);
                        let got = auth(&h).unwrap_or_default();
                        let status = if got == format!("Bearer {}", s.revoked) {
                            StatusCode::UNAUTHORIZED
                        } else {
                            StatusCode::OK
                        };
                        (status, got)
                    }),
                )
                .with_state(self.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            url
        }
    }

    fn grant(n: usize, expires_in: Value) -> Response {
        Json(json!({"access_token": format!("t{n}"), "token_type": "bearer", "expires_in": expires_in}))
            .into_response()
    }

    fn local() -> Egress {
        shared(TargetPolicy::Public(Allowlist::parse("127.0.0.0/8"))).unwrap()
    }

    fn login(base: &str) -> ClientCredentials {
        ClientCredentials::new(format!("{base}/token"), "my-app", SECRET).egress(local())
    }

    fn client(login: ClientCredentials) -> HttpClient {
        HttpClient::builder()
            .client_credentials(login)
            .build()
            .unwrap()
    }

    async fn call(c: &HttpClient, base: &str) -> String {
        let resp = c.get(format!("{base}/api")).send().await.unwrap();
        resp.text().await.unwrap()
    }

    #[tokio::test]
    async fn the_token_is_fetched_once_and_sent() {
        let srv = Srv::new(|n| grant(n, json!(3600)));
        let base = srv.start().await;
        let c = client(login(&base).scope("a b").param("audience", "x"));
        for _ in 0..3 {
            assert_eq!(call(&c, &base).await, "Bearer t1");
        }
        assert_eq!(srv.counts(), (1, 3));
        let (auth, form) = srv.asked.lock().unwrap().clone();
        assert_eq!(auth, None);
        assert_eq!(
            form,
            "grant_type=client_credentials&client_id=my-app\
             &client_secret=s3cr3t%2Fwith%2Bsigns%26more&scope=a%20b&audience=x"
        );
    }

    #[tokio::test]
    async fn basic_auth_keeps_the_secret_out_of_the_form() {
        let srv = Srv::new(|n| grant(n, json!(3600)));
        let base = srv.start().await;
        assert_eq!(
            call(&client(login(&base).basic_auth()), &base).await,
            "Bearer t1"
        );
        let (auth, form) = srv.asked.lock().unwrap().clone();
        assert_eq!(form, "grant_type=client_credentials");
        let pair = STANDARD
            .decode(auth.unwrap().strip_prefix("Basic ").unwrap())
            .unwrap();
        assert_eq!(pair, b"my-app:s3cr3t%2Fwith%2Bsigns%26more");
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_fetch() {
        let srv = Srv::new(|n| grant(n, json!(3600)));
        let base = srv.start().await;
        let c = client(login(&base));
        let all = (0..20).map(|_| call(&c, &base));
        let got = futures_util::future::join_all(all).await;
        assert!(got.iter().all(|t| t == "Bearer t1"), "{got:?}");
        assert_eq!(srv.counts(), (1, 20));
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_failure() {
        let srv = Srv::new(|_| StatusCode::BAD_REQUEST.into_response());
        let base = srv.start().await;
        let c = client(login(&base));
        let all = (0..20).map(|_| c.get(format!("{base}/api")).send());
        let got = futures_util::future::join_all(all).await;
        assert!(got.iter().all(|r| matches!(r, Err(HttpError::Token(_)))));
        assert_eq!(
            srv.counts(),
            (1, 0),
            "the API is never called without a token"
        );
    }

    #[tokio::test]
    async fn a_token_near_its_end_is_replaced() {
        // The number as text, as some servers send it.
        let srv = Srv::new(|n| grant(n, json!("2")));
        let base = srv.start().await;
        let c = client(login(&base));
        assert_eq!(call(&c, &base).await, "Bearer t1");
        assert_eq!(call(&c, &base).await, "Bearer t1");
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        assert_eq!(call(&c, &base).await, "Bearer t2", "half its life is over");
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_a_token_that_still_works() {
        let srv = Srv::new(|n| match n {
            1 => grant(n, json!(4)),
            _ => StatusCode::BAD_REQUEST.into_response(),
        });
        let base = srv.start().await;
        let c = client(login(&base));
        assert_eq!(call(&c, &base).await, "Bearer t1");
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        assert_eq!(call(&c, &base).await, "Bearer t1");
        assert_eq!(srv.counts().0, 2);
    }

    /// The call itself is not sent again: a POST must not run twice.
    #[tokio::test]
    async fn a_401_drops_the_token_for_the_next_call() {
        let mut srv = Srv::new(|n| grant(n, json!(3600)));
        srv.revoked = "t1";
        let base = srv.start().await;
        let c = client(login(&base));
        let first = c.post(format!("{base}/api")).send().await.unwrap();
        assert_eq!(first.status(), 401);
        assert_eq!(srv.counts(), (1, 1));
        assert_eq!(call(&c, &base).await, "Bearer t2");
        assert_eq!(call(&c, &base).await, "Bearer t2");
        assert_eq!(srv.counts(), (2, 3));
    }

    #[tokio::test]
    async fn a_retry_after_a_401_takes_the_new_token() {
        let mut srv = Srv::new(|n| grant(n, json!(3600)));
        srv.revoked = "t1";
        let base = srv.start().await;
        let c = HttpClient::builder()
            .client_credentials(login(&base))
            .retry_policy(
                RetryPolicy::default()
                    .with_initial_backoff(Duration::from_millis(1))
                    .retry_if(|status, _| status == StatusCode::UNAUTHORIZED),
            )
            .build()
            .unwrap();
        assert_eq!(call(&c, &base).await, "Bearer t2");
    }

    #[tokio::test]
    async fn the_callers_own_header_wins() {
        let srv = Srv::new(|n| grant(n, json!(3600)));
        let base = srv.start().await;
        let c = client(login(&base));
        let req = c.get(format!("{base}/api")).bearer_auth("mine").unwrap();
        assert_eq!(
            req.send().await.unwrap().text().await.unwrap(),
            "Bearer mine"
        );
        assert_eq!(srv.counts(), (0, 1));
    }

    /// The default policy refuses a private token endpoint, and so does the
    /// client's own one, before anything is sent.
    #[tokio::test]
    async fn the_token_endpoint_passes_the_egress_check() {
        let srv = Srv::new(|n| grant(n, json!(3600)));
        let base = srv.start().await;
        let open = ClientCredentials::new(format!("{base}/token"), "my-app", SECRET);
        let plain = client(open.clone());
        let own = HttpClient::builder()
            .egress(Egress::public().unwrap())
            .client_credentials(open)
            .build()
            .unwrap();
        for c in [plain, own] {
            let e = c.get("http://93.184.216.34/").send().await.unwrap_err();
            let text = e.to_string();
            assert!(
                matches!(e, HttpError::Token(_)) && text.contains("blocked"),
                "{text}"
            );
        }
        assert_eq!(srv.counts(), (0, 0));
    }

    #[tokio::test]
    async fn another_origin_never_gets_the_token() {
        let other = Srv::new(|n| grant(n, json!(3600)));
        let target = format!("{}/api", other.start().await);
        let srv = Srv::new(|n| grant(n, json!(3600)));
        let base = srv.start().await;
        let app = Router::new().route(
            "/go",
            any(move || async move { (StatusCode::FOUND, [("location", target)]) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first = format!("http://{}/go", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let c = HttpClient::builder()
            .client_credentials(login(&base))
            .redirects(1)
            .build()
            .unwrap();
        let got = c.get(first).send().await.unwrap().text().await.unwrap();
        assert_eq!(got, "", "no Authorization header arrived");
        assert_eq!(other.counts().1, 1);
    }

    #[tokio::test]
    async fn a_changed_clone_gets_its_own_token() {
        let srv = Srv::new(|n| grant(n, json!(3600)));
        let base = srv.start().await;
        let read = login(&base).scope("read");
        let (a, b) = (client(read.clone()), client(read.clone()));
        assert_eq!(call(&a, &base).await, "Bearer t1");
        assert_eq!(call(&b, &base).await, "Bearer t1", "a clone shares it");
        let c = client(read.param("resource", "y"));
        assert_eq!(call(&c, &base).await, "Bearer t2");
    }

    /// A reply that echoes the request must not reach the error text.
    #[tokio::test]
    async fn errors_never_hold_the_secret_or_the_reply() {
        let replies: [(fn() -> Response, &str); 4] = [
            (
                || {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "invalid_client"})),
                    )
                        .into_response()
                },
                "HTTP 401 (invalid_client)",
            ),
            (
                || {
                    let echo = json!({"error": SECRET, "error_description": SECRET});
                    (StatusCode::BAD_REQUEST, Json(echo)).into_response()
                },
                "HTTP 400",
            ),
            (
                || Json(json!({"token": SECRET})).into_response(),
                "no access_token",
            ),
            (
                || Json(json!({"access_token": SECRET, "token_type": "mac"})).into_response(),
                "not a Bearer token",
            ),
        ];
        for (reply, want) in replies {
            let srv = Srv::new(move |_| reply());
            let base = srv.start().await;
            let c = client(login(&base));
            let e = c.get(format!("{base}/api")).send().await.unwrap_err();
            let text = format!("{e} {e:?}");
            assert!(text.contains(want), "{text}");
            assert!(!text.contains("s3cr3t"), "{text}");
            assert_eq!(srv.counts().1, 0);
        }
    }

    /// Everything any layer logs at TRACE during a fetch and a call.
    #[cfg(feature = "runtime")] // `tracing-subscriber` comes with it.
    #[tokio::test]
    async fn debug_and_logs_never_show_the_secret_or_the_token() {
        #[derive(Clone, Default)]
        struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let writer = sink.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        let _on = tracing::subscriber::set_default(sub);

        let srv = Srv::new(|n| match n {
            1 => Json(json!({"access_token": "tok-visible", "expires_in": 2})).into_response(),
            _ => StatusCode::BAD_REQUEST.into_response(),
        });
        let base = srv.start().await;
        let creds = login(&base);
        let c = client(creds.clone());
        assert_eq!(call(&c, &base).await, "Bearer tok-visible");
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        // A failed refresh logs.
        assert_eq!(call(&c, &base).await, "Bearer tok-visible");

        let logs = String::from_utf8_lossy(&sink.0.lock().unwrap()).into_owned();
        assert!(logs.contains("access token refresh failed"), "{logs}");
        let debug = format!("{creds:?}");
        for text in [&logs, &debug] {
            for hidden in ["s3cr3t", "tok-visible"] {
                assert!(!text.contains(hidden), "{hidden} in {text}");
            }
        }
        assert!(!debug.contains("my-app"), "{debug}");
    }
}
