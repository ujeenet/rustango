//! OAuth2 / OIDC swiss-knife — one type, every provider.
//!
//! [`OAuth2Provider`] handles **both** pure OAuth2 (GitHub, Discord, Slack)
//! and OpenID Connect (Google, Microsoft, Apple, Keycloak, Auth0, Okta) by
//! treating the provider's `/userinfo` endpoint as the identity source.
//! TLS to a discovered `userinfo_endpoint` is the trust anchor for the
//! profile. This module never trusts the `id_token`; the `sso` feature
//! reads claims only the id_token carries (Microsoft `tid`, `iss`) after
//! checking its signature against the issuer's JWKS, its `aud`, `exp` and `iss`.
//!
//! ## Security notes (audit L2)
//!
//! * **CSRF is covered by the `state` parameter** (CSPRNG-generated,
//!   sealed into the flow cookie, constant-time compared on callback).
//! * **An OIDC `nonce`** is sent when the scopes include `openid` and kept
//!   in the flow; the `sso` feature refuses a verified id_token that does
//!   not echo it. `state` carries the CSRF guarantee.
//! * **`redirect_uri` is not re-validated locally** — it's fixed per
//!   provider at registration and enforced by the provider's allowlist.
//!   Keep the registered `redirect_uri` exact (no open wildcards) on the
//!   provider side.
//!
//! ## Quick start (built-in provider)
//!
//! ```ignore
//! use rustango::auth::oauth2::{providers, OAuth2Provider};
//!
//! let google = providers::google(
//!     std::env::var("GOOGLE_CLIENT_ID").unwrap(),
//!     std::env::var("GOOGLE_CLIENT_SECRET").unwrap(),
//!     "https://app.example.com/auth/google/callback".to_owned(),
//! );
//!
//! // 1. Login route — redirect the browser to `auth_url` and stash `flow`
//! //    in the session (cookie / cache / DB) keyed by `flow.state`.
//! let (auth_url, flow) = google.begin();
//!
//! // 2. Callback route — exchange the code, fetch userinfo:
//! let (user, tokens) = google.complete(&flow, code, state).await?;
//! //    user.email is the canonical identity; persist it however you like.
//! ```
//!
//! ## Per-tenant configuration
//!
//! [`OAuth2Registry`] maps `(tenant_id, provider_name)` to a configured
//! [`OAuth2Provider`]. Build it from config at startup, OR back it with the
//! DB so tenants can rotate keys from the admin without redeploys.
//!
//! ## OIDC discovery
//!
//! [`OAuth2Provider::from_discovery`] fetches `.well-known/openid-configuration`
//! and populates `auth_url`, `token_url`, `userinfo_url` automatically. Use it
//! for any conformant OIDC provider — Keycloak, Auth0, Okta, etc.
//! A doc with no `issuer`, or naming another, is refused. A doc with no
//! `jwks_uri` is accepted, but then no id_token is verified: identity comes
//! from the userinfo endpoint only.
//!
//! [`OAuth2Registry`]: crate::auth::oauth2::OAuth2Registry
//! [`OAuth2Provider`]: crate::auth::oauth2::OAuth2Provider
//! [`OAuth2Provider::from_discovery`]: crate::auth::oauth2::OAuth2Provider::from_discovery

use crate::crypto::sealed::{Expiring, SealedToken};
use crate::http::url_codec;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::http::outbound::{self, bounded_text, EgressCache, TargetPolicy};
use crate::http::reqwest::{capped_body, BodyError, ClientConfig};

pub mod providers;
pub mod registry;
// The router only needs axum, which arrives via `manage` (and `admin`
// implies `manage`, so existing admin builds keep it). Gating on `admin`
// was a stale proxy for "axum present" that made `oauth2_router`
// unreachable for non-admin apps that enable just `oauth2` + `manage`.
#[cfg(any(
    feature = "manage",
    feature = "admin-sso",
    all(feature = "tenancy", feature = "sso")
))]
pub(crate) mod flow_cookie;
#[cfg(feature = "manage")]
pub mod router;

pub use registry::OAuth2Registry;

// --------------------------------------------------------------------- errors

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OAuthError {
    #[error("HTTP transport error: {0}")]
    Http(String),
    /// `body` is only the response's OAuth `error` code, or empty.
    #[error("provider returned non-success status {status}: {body}")]
    BadStatus { status: u16, body: String },
    #[error("response body did not deserialize: {0}")]
    BadResponse(String),
    #[error("CSRF state mismatch")]
    StateMismatch,
    #[error("login flow expired — restart at /login")]
    FlowExpired,
    #[error("PKCE verifier missing — flow not initialized")]
    MissingPkce,
    #[error("missing required field `{0}` in userinfo response")]
    MissingField(&'static str),
    #[error("provider config invalid: {0}")]
    BadConfig(&'static str),
    #[error("OIDC discovery failed: {0}")]
    Discovery(String),
}

#[cfg(feature = "oauth2")]
impl OAuthError {
    /// The sign-in itself was bad, not the provider or its settings.
    #[cfg(all(
        feature = "admin",
        any(
            feature = "manage",
            feature = "admin-sso",
            all(feature = "tenancy", feature = "sso")
        )
    ))]
    pub(crate) fn is_refusal(&self) -> bool {
        match self {
            Self::StateMismatch | Self::FlowExpired | Self::MissingField(_) => true,
            Self::BadStatus { status, .. } => matches!(status, 400..=499) && *status != 429,
            _ => false,
        }
    }

    fn transport(e: &reqwest::Error) -> Self {
        Self::Http(crate::http::reqwest::chain(e))
    }
}

// --------------------------------------------------------------------- types

/// Output of `/userinfo` (or equivalent) normalized across providers.
///
/// `provider_user_id` is the stable key — email can change, names get
/// edited, but the provider's user id is forever.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct NormalizedUser {
    pub provider: String,
    pub provider_user_id: String,
    pub email: Option<String>,
    pub email_verified: bool,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
    /// Raw provider response for fields we didn't normalize.
    pub raw: Value,
}

impl NormalizedUser {
    /// A user known only by `provider` and its stable `provider_user_id`;
    /// set the profile fields after.
    #[must_use]
    pub fn new(provider: impl Into<String>, provider_user_id: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            provider_user_id: provider_user_id.into(),
            email: None,
            email_verified: false,
            name: None,
            avatar_url: None,
            raw: Value::Null,
        }
    }
}

/// Token bag returned by the provider's `/token` endpoint.
#[derive(Clone, Deserialize, Serialize)]
#[non_exhaustive]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub token_type: Option<String>,
    /// Present on OIDC providers; we don't verify it (we use /userinfo).
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

impl TokenResponse {
    /// A response carrying only `access_token`.
    #[must_use]
    pub fn new(access_token: impl Into<String>) -> Self {
        Self {
            access_token: access_token.into(),
            refresh_token: None,
            expires_in: None,
            token_type: None,
            id_token: None,
            scope: None,
        }
    }
}

/// Redacted: the tokens are bearer credentials.
impl fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hide = |v: &Option<String>| v.as_ref().map(|_| "<redacted>");
        f.debug_struct("TokenResponse")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &hide(&self.refresh_token))
            .field("expires_in", &self.expires_in)
            .field("token_type", &self.token_type)
            .field("id_token", &hide(&self.id_token))
            .field("scope", &self.scope)
            .finish()
    }
}

/// Maximum age of an OAuth2 login flow (audit N7). `complete()` rejects
/// a flow whose sealed `created_at` is older than this, bounding replay
/// of a captured sealed-flow value. 10 minutes gives headroom over the
/// 5-minute cookie `Max-Age` for slow logins while still being short.
pub(crate) const MAX_FLOW_AGE_SECS: u64 = 600;

/// Per-flow secret state — must be persisted between `begin()` and
/// `complete()`. Round-trip via signed cookie, server-side cache, or DB.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OAuth2Flow {
    pub state: String,
    pub pkce_verifier: String,
    pub created_at: u64,
    /// The OIDC `nonce` sent (scope `openid`); a verified id_token must echo it.
    #[serde(default)]
    pub nonce: Option<String>,
    /// Where to land after the callback, set by the caller before sealing.
    #[serde(default)]
    pub next: Option<String>,
    /// The sign-in page the flow started on, set by the caller before sealing.
    #[serde(default)]
    pub page: Option<String>,
}

with_setters!(OAuth2Flow {
    with_state => state: String,
    with_pkce_verifier => pkce_verifier: String,
    with_created_at => created_at: u64,
    with_nonce => nonce: Option<String>,
    with_next => next: Option<String>,
    with_page => page: Option<String>,
});

impl OAuth2Flow {
    /// A flow with no nonce and no post-login redirect.
    #[must_use]
    pub fn new(
        state: impl Into<String>,
        pkce_verifier: impl Into<String>,
        created_at: u64,
    ) -> Self {
        Self {
            state: state.into(),
            pkce_verifier: pkce_verifier.into(),
            created_at,
            nonce: None,
            next: None,
            page: None,
        }
    }
}

/// Redacted: state and verifier are what a callback replay needs.
impl fmt::Debug for OAuth2Flow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2Flow")
            .field("state", &"<redacted>")
            .field("pkce_verifier", &"<redacted>")
            .field("created_at", &self.created_at)
            .field("next", &self.next)
            .field("page", &self.page)
            .finish()
    }
}

/// User mapper — pluggable so providers with weird shapes (GitHub puts
/// email at a different endpoint, Discord uses `id` as a string, ...)
/// can normalize their userinfo into [`NormalizedUser`].
pub type UserMapper =
    Arc<dyn Fn(&str, Value, &TokenResponse) -> Result<NormalizedUser, OAuthError> + Send + Sync>;

/// Configuration for one OAuth2/OIDC provider.
///
/// Construct via [`OAuth2Provider::new`], a built-in preset
/// (e.g. [`providers::google`]), or [`OAuth2Provider::from_discovery`] for
/// any conformant OIDC issuer.
pub struct OAuth2Provider {
    pub name: String,
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub auth_url: String,
    pub token_url: String,
    pub userinfo_url: Option<String>,
    pub scopes: Vec<String>,
    /// Extra parameters appended to the authorization URL (e.g. `prompt=consent`).
    pub extra_auth_params: Vec<(String, String)>,
    pub use_pkce: bool,
    /// Custom mapper. Defaults to [`default_user_mapper`] (works for OIDC
    /// providers where userinfo follows OIDC claims spec).
    pub user_mapper: UserMapper,
    /// Fetched after userinfo into `raw["emails"]` (GitHub `/user/emails`).
    emails_url: Option<String>,
    client_config: Option<ClientConfig>,
    http: EgressCache,
    /// Fixed egress policy; `None` reads the operator allowlist per call.
    egress: Option<TargetPolicy>,
    /// Where the id_token's signing keys are, and its expected issuer.
    id_token_keys: Option<(String, IssuerRule)>,
}

/// The `iss` an id_token must carry.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IssuerRule {
    /// One of these, exactly.
    AnyOf(Vec<String>),
    /// `https://login.microsoftonline.com/{tid}/v2.0` for the token's own `tid`.
    MicrosoftTenant,
}

impl IssuerRule {
    /// Whether `claims` carry an accepted `iss`.
    #[must_use]
    pub fn accepts(&self, claims: &serde_json::Map<String, Value>) -> bool {
        let Some(iss) = claims.get("iss").and_then(Value::as_str) else {
            return false;
        };
        match self {
            Self::AnyOf(list) => list.iter().any(|i| i == iss),
            Self::MicrosoftTenant => claims
                .get("tid")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .is_some_and(|tid| iss == format!("https://login.microsoftonline.com/{tid}/v2.0")),
        }
    }
}

/// Microsoft's multi-tenant endpoints: any Entra directory signs in.
const MICROSOFT_MULTI_TENANT: &[&str] = &[
    "https://login.microsoftonline.com/common/v2.0",
    "https://login.microsoftonline.com/organizations/v2.0",
];

/// Whether `issuer` is a Microsoft endpoint any directory signs in through.
#[must_use]
pub fn is_microsoft_multi_tenant(issuer: &str) -> bool {
    let issuer = issuer.trim_end_matches('/');
    MICROSOFT_MULTI_TENANT
        .iter()
        .any(|m| m.eq_ignore_ascii_case(issuer))
}

/// The id_token issuer rule for a discovery doc of `issuer` naming `doc_iss`.
/// It must be `issuer` itself, or Microsoft's `{tenantid}` template for a
/// multi-tenant endpoint, which then matches each token's signed `tid`.
fn discovered_issuer_rule(issuer: &str, doc_iss: Option<&str>) -> Result<IssuerRule, String> {
    const MICROSOFT_TEMPLATE: &str = "https://login.microsoftonline.com/{tenantid}/v2.0";
    match doc_iss {
        Some(iss) if iss.trim_end_matches('/') == issuer => {
            Ok(IssuerRule::AnyOf(vec![iss.to_owned()]))
        }
        Some(iss) if iss == MICROSOFT_TEMPLATE && is_microsoft_multi_tenant(issuer) => {
            Ok(IssuerRule::MicrosoftTenant)
        }
        Some(iss) => Err(format!("discovery doc issuer `{iss}` is not `{issuer}`")),
        None => Err("discovery doc has no `issuer`".to_owned()),
    }
}

impl fmt::Debug for OAuth2Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2Provider")
            .field("name", &self.name)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("redirect_uri", &self.redirect_uri)
            .field("auth_url", &self.auth_url)
            .field("token_url", &self.token_url)
            .field("userinfo_url", &self.userinfo_url)
            .field("emails_url", &self.emails_url)
            .field("scopes", &self.scopes)
            .field("use_pkce", &self.use_pkce)
            .field("client_config", &self.client_config.is_some())
            .finish()
    }
}

impl OAuth2Provider {
    /// Bare-bones constructor. Most callers want a preset from
    /// [`providers`] or [`OAuth2Provider::from_discovery`].
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        redirect_uri: impl Into<String>,
        auth_url: impl Into<String>,
        token_url: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            redirect_uri: redirect_uri.into(),
            auth_url: auth_url.into(),
            token_url: token_url.into(),
            userinfo_url: None,
            scopes: vec!["openid".into(), "email".into(), "profile".into()],
            extra_auth_params: Vec::new(),
            use_pkce: true,
            user_mapper: Arc::new(default_user_mapper),
            emails_url: None,
            client_config: None,
            http: EgressCache::default(),
            egress: None,
            id_token_keys: None,
        }
    }

    /// Verify id_tokens against the JWKS at `jwks_uri`, issued by `issuer`.
    #[must_use]
    pub fn with_id_token_keys(mut self, jwks_uri: impl Into<String>, issuer: IssuerRule) -> Self {
        self.id_token_keys = Some((jwks_uri.into(), issuer));
        self
    }

    /// The JWKS URL and issuer rule, when id_tokens can be verified.
    #[must_use]
    pub fn id_token_keys(&self) -> Option<(&str, &IssuerRule)> {
        self.id_token_keys.as_ref().map(|(u, i)| (u.as_str(), i))
    }

    #[must_use]
    pub fn with_userinfo_url(mut self, url: impl Into<String>) -> Self {
        self.userinfo_url = Some(url.into());
        self
    }

    /// Also GET `url` with the access token and put the JSON in
    /// `raw["emails"]`, for a mapper that reads the verified flag there.
    #[must_use]
    pub fn with_emails_url(mut self, url: impl Into<String>) -> Self {
        self.emails_url = Some(url.into());
        self
    }

    #[must_use]
    pub fn with_scopes<I, S>(mut self, scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn with_extra_auth_params<I, K, V>(mut self, params: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.extra_auth_params = params
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self
    }

    #[must_use]
    pub fn with_user_mapper(mut self, mapper: UserMapper) -> Self {
        self.user_mapper = mapper;
        self
    }

    #[must_use]
    pub fn with_pkce(mut self, on: bool) -> Self {
        self.use_pkce = on;
        self
    }

    /// Load endpoints from `.well-known/openid-configuration` and return
    /// a configured provider. Pass the **issuer** URL — the discovery URL
    /// is appended for you (with or without a trailing slash).
    pub async fn from_discovery(
        name: impl Into<String>,
        issuer: impl AsRef<str>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        redirect_uri: impl Into<String>,
    ) -> Result<Self, OAuthError> {
        let p = Self::new(name, client_id, client_secret, redirect_uri, "", "");
        p.discover(issuer.as_ref(), &TargetPolicy::from_env()).await
    }

    /// [`Self::from_discovery`] with a [`crate::http::reqwest::ClientConfig`] used for discovery
    /// and every later call.
    pub async fn from_discovery_with(
        name: impl Into<String>,
        issuer: impl AsRef<str>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        redirect_uri: impl Into<String>,
        config: ClientConfig,
    ) -> Result<Self, OAuthError> {
        let mut p = Self::new(name, client_id, client_secret, redirect_uri, "", "");
        p.client_config = Some(config);
        p.discover(issuer.as_ref(), &TargetPolicy::from_env()).await
    }

    /// The egress policy calls run under.
    #[cfg(feature = "sso")]
    pub(crate) fn egress_policy(&self) -> TargetPolicy {
        self.egress.clone().unwrap_or_else(TargetPolicy::from_env)
    }

    /// Whether a client hook builds this provider's HTTP client.
    #[cfg(feature = "sso")]
    pub(crate) fn has_client_hook(&self) -> bool {
        self.client_config.is_some()
    }

    /// Pin the egress policy for every later call.
    #[cfg(feature = "sso")]
    pub(crate) fn with_egress(mut self, policy: TargetPolicy) -> Self {
        self.egress = Some(policy);
        self
    }

    /// Fill the endpoints from `issuer`'s discovery document.
    pub(crate) async fn discover(
        mut self,
        issuer: &str,
        policy: &TargetPolicy,
    ) -> Result<Self, OAuthError> {
        let issuer = issuer.trim_end_matches('/');
        let url = format!("{issuer}/.well-known/openid-configuration");
        let resp = self
            .checked(&url, reqwest::Method::GET, policy)
            .await?
            .send()
            .await
            .map_err(|e| OAuthError::Discovery(format!("GET {url}: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let code = error_code(resp).await;
            return Err(OAuthError::Discovery(format!(
                "GET {url} -> {status}: {code}"
            )));
        }
        let bytes = capped_body(resp, SUCCESS_BODY_MAX)
            .await
            .map_err(|e| OAuthError::Discovery(format!("GET {url}: {e}")))?;
        let doc: DiscoveryDoc = serde_json::from_slice(&bytes)
            .map_err(|e| OAuthError::Discovery(format!("decode discovery doc: {e}")))?;
        // A doc for another issuer would pin its keys and endpoints to ours.
        let rule =
            discovered_issuer_rule(issuer, doc.issuer.as_deref()).map_err(OAuthError::Discovery)?;
        self.auth_url = doc.authorization_endpoint;
        self.token_url = doc.token_endpoint;
        self.userinfo_url = doc.userinfo_endpoint;
        if let Some(jwks) = doc.jwks_uri {
            self.id_token_keys = Some((jwks, rule));
        }
        Ok(self)
    }

    /// Build the authorization URL the user's browser should be redirected to,
    /// plus the per-flow secret state to persist between this call and
    /// [`OAuth2Provider::complete`].
    #[must_use]
    pub fn begin(&self) -> (String, OAuth2Flow) {
        let state = random_token(32);
        let pkce_verifier = random_token(64);
        let pkce_challenge = pkce_s256_challenge(&pkce_verifier);
        // A broken clock makes a flow that is already stale.
        let now = crate::core::clock::unix_now_or(0);

        let mut params: Vec<(&str, String)> = vec![
            ("response_type", "code".into()),
            ("client_id", self.client_id.clone()),
            ("redirect_uri", self.redirect_uri.clone()),
            ("scope", self.scopes.join(" ")),
            ("state", state.clone()),
        ];
        if self.use_pkce {
            params.push(("code_challenge", pkce_challenge));
            params.push(("code_challenge_method", "S256".into()));
        }
        // OIDC: the id_token must name this very sign-in.
        let nonce = self
            .scopes
            .iter()
            .any(|s| s == "openid")
            .then(|| random_token(32));
        if let Some(n) = &nonce {
            params.push(("nonce", n.clone()));
        }
        let mut url = self.auth_url.clone();
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(&encode_form(params.iter().map(|(k, v)| (*k, v.as_str()))));
        for (k, v) in &self.extra_auth_params {
            url.push('&');
            url.push_str(&url_codec::url_encode(k));
            url.push('=');
            url.push_str(&url_codec::url_encode(v));
        }

        let flow = OAuth2Flow {
            state,
            pkce_verifier,
            created_at: now,
            nonce,
            next: None,
            page: None,
        };
        (url, flow)
    }

    /// Exchange the auth code for tokens, then fetch `/userinfo` and
    /// return both. `flow` must be the value returned from the matching
    /// [`OAuth2Provider::begin`] call.
    pub async fn complete(
        &self,
        flow: &OAuth2Flow,
        code: &str,
        callback_state: &str,
    ) -> Result<(NormalizedUser, TokenResponse), OAuthError> {
        let policy = self.egress.clone().unwrap_or_else(TargetPolicy::from_env);
        self.complete_with(flow, code, callback_state, &policy)
            .await
    }

    async fn complete_with(
        &self,
        flow: &OAuth2Flow,
        code: &str,
        callback_state: &str,
        policy: &TargetPolicy,
    ) -> Result<(NormalizedUser, TokenResponse), OAuthError> {
        if flow
            .state
            .as_bytes()
            .ct_eq(callback_state.as_bytes())
            .unwrap_u8()
            == 0
        {
            return Err(OAuthError::StateMismatch);
        }

        // Audit N7 — enforce flow freshness server-side. `created_at` is
        // inside the HMAC-sealed flow, so it can't be forged; without this
        // a captured sealed flow would be replayable indefinitely (the
        // 5-minute cookie Max-Age is client-side and outside the MAC).
        // saturating_sub tolerates a created_at slightly in the future
        // (clock skew) by treating the age as 0.
        if flow.is_stale() {
            return Err(OAuthError::FlowExpired);
        }

        let mut body: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &self.redirect_uri),
            ("client_id", &self.client_id),
            ("client_secret", &self.client_secret),
        ];
        if self.use_pkce {
            body.push(("code_verifier", &flow.pkce_verifier));
        }
        let resp = self
            .checked(&self.token_url, reqwest::Method::POST, policy)
            .await?
            .header("Accept", "application/json")
            .form(&body)
            .send()
            .await
            .map_err(|e| OAuthError::transport(&e))?;
        let tokens = decode_or_error::<TokenResponse>(resp).await?;

        let userinfo_url = self
            .userinfo_url
            .as_deref()
            .ok_or(OAuthError::BadConfig("userinfo_url not set"))?;

        let resp = self
            .checked(userinfo_url, reqwest::Method::GET, policy)
            .await?
            .bearer_auth(&tokens.access_token)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| OAuthError::transport(&e))?;
        let mut raw: Value = decode_or_error(resp).await?;
        if let Some(url) = self.emails_url.as_deref() {
            let resp = self
                .checked(url, reqwest::Method::GET, policy)
                .await?
                .bearer_auth(&tokens.access_token)
                .header("Accept", "application/json")
                .send()
                .await
                .map_err(|e| OAuthError::transport(&e))?;
            // No `user:email` grant (403) or endpoint (404): no verified email, not a failure.
            let denied = matches!(
                resp.status(),
                reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::NOT_FOUND
            );
            if !denied {
                let emails: Value = decode_or_error(resp).await?;
                if let Some(obj) = raw.as_object_mut() {
                    obj.insert("emails".to_owned(), emails);
                }
            }
        }

        let user = (self.user_mapper)(&self.name, raw, &tokens)?;
        Ok((user, tokens))
    }
}

// --------------------------------------------------------------------- helpers

/// Most bytes of a failed response body read for its error code.
const ERROR_BODY_MAX: usize = 256;

/// A failed response's RFC 6749 `error` code, or `""`. The rest of the
/// body is dropped: a description can echo the code or a token into logs.
async fn error_code(resp: reqwest::Response) -> String {
    error_code_of(&bounded_text(resp, ERROR_BODY_MAX).await)
}

/// The `error` member if it is a short code in the RFC 6749 error
/// charset (%x20-21 / %x23-5B / %x5D-7E), else `""`.
fn error_code_of(body: &str) -> String {
    #[derive(Deserialize)]
    struct Body {
        error: String,
    }
    serde_json::from_str::<Body>(body)
        .map(|b| b.error)
        .ok()
        .filter(|e| e.len() <= 64)
        .filter(|e| {
            e.bytes()
                .all(|c| matches!(c, 0x20..=0x21 | 0x23..=0x5b | 0x5d..=0x7e))
        })
        .unwrap_or_default()
}
/// Cap on a success body: discovery, token and userinfo JSON.
const SUCCESS_BODY_MAX: usize = 1 << 20;
/// Timeout for discovery, token and userinfo calls.
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

impl crate::http::reqwest::WithClientConfig for OAuth2Provider {
    fn with_client_config(
        mut self,
        f: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send + Sync + 'static,
    ) -> Self {
        self.client_config = Some(Arc::new(f));
        self.http = EgressCache::default();
        self
    }
}

impl OAuth2Provider {
    /// Check `url`: a tenant can set the issuer, so discovered endpoints
    /// may point anywhere. Clients are reused across calls.
    async fn checked(
        &self,
        url: &str,
        method: reqwest::Method,
        policy: &TargetPolicy,
    ) -> Result<reqwest::RequestBuilder, OAuthError> {
        // The hook may set its own timeout, so only the shared client gets one per request.
        let (egress, timeout) = match &self.client_config {
            Some(config) => (
                self.http
                    .get(policy.clone(), || {
                        config(crate::http::reqwest::client_builder().timeout(HTTP_TIMEOUT))
                    })
                    .map_err(|e| OAuthError::Http(e.to_string()))?,
                None,
            ),
            None => (
                outbound::shared(policy.clone()).map_err(|e| OAuthError::Http(e.to_string()))?,
                Some(HTTP_TIMEOUT),
            ),
        };
        let target = egress
            .check(url)
            .await
            .map_err(|e| OAuthError::Http(e.to_string()))?;
        let req = target.request(method);
        Ok(match timeout {
            Some(t) => req.timeout(t),
            None => req,
        })
    }
}

impl OAuth2Provider {
    /// GET `url` under this provider's egress policy: the capped body and
    /// the response's `Cache-Control: max-age`, if any.
    #[cfg(feature = "sso")]
    pub(crate) async fn get_document(
        &self,
        url: &str,
    ) -> Result<(Vec<u8>, Option<u64>), OAuthError> {
        let policy = self.egress_policy();
        let resp = self
            .checked(url, reqwest::Method::GET, &policy)
            .await?
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| OAuthError::transport(&e))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(OAuthError::BadStatus {
                status: status.as_u16(),
                body: error_code(resp).await,
            });
        }
        let max_age = outbound::max_age(resp.headers());
        let body = capped_body(resp, SUCCESS_BODY_MAX)
            .await
            .map_err(|e| OAuthError::Http(format!("GET {url}: {e}")))?;
        Ok((body, max_age))
    }
}

#[derive(Deserialize)]
struct DiscoveryDoc {
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    jwks_uri: Option<String>,
}

async fn decode_or_error<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
) -> Result<T, OAuthError> {
    let status = resp.status();
    if !status.is_success() {
        return Err(OAuthError::BadStatus {
            status: status.as_u16(),
            body: error_code(resp).await,
        });
    }
    let bytes = capped_body(resp, SUCCESS_BODY_MAX)
        .await
        .map_err(|e| match e {
            BodyError::Read(e) => OAuthError::transport(&e),
            too_large => OAuthError::BadResponse(too_large.to_string()),
        })?;
    // Neither the body nor serde's message (it quotes values): both can hold tokens.
    serde_json::from_slice(&bytes).map_err(|e| {
        OAuthError::BadResponse(format!(
            "undecodable response body ({:?} error at line {} column {})",
            e.classify(),
            e.line(),
            e.column()
        ))
    })
}

/// Default mapper — assumes the provider returns OIDC-style claims:
/// `sub`, `email`, `email_verified`, `name`, `picture`. Works as-is for
/// Google, Microsoft, Apple, Keycloak, Auth0, Okta, and most "OIDC-conformant"
/// providers. For pure OAuth2 (GitHub, Discord) use the per-provider mappers
/// in [`providers`].
pub fn default_user_mapper(
    provider: &str,
    raw: Value,
    _tokens: &TokenResponse,
) -> Result<NormalizedUser, OAuthError> {
    let sub = raw
        .get("sub")
        .and_then(|v| v.as_str())
        .ok_or(OAuthError::MissingField("sub"))?
        .to_owned();
    let email = raw.get("email").and_then(|v| v.as_str()).map(str::to_owned);
    let email_verified = raw
        .get("email_verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let name = raw.get("name").and_then(|v| v.as_str()).map(str::to_owned);
    let avatar_url = raw
        .get("picture")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    Ok(NormalizedUser {
        provider: provider.to_owned(),
        provider_user_id: sub,
        email,
        email_verified,
        name,
        avatar_url,
        raw,
    })
}

/// Random URL-safe token of `byte_len` bytes (output is ~`byte_len * 4 / 3`
/// chars). Used for OAuth2 `state` (CSRF) and PKCE verifiers — both
/// must be unpredictable to attackers, so we source from the OS CSPRNG.
fn random_token(byte_len: usize) -> String {
    use rand::{rngs::OsRng, RngCore};
    let mut buf = vec![0u8; byte_len];
    OsRng.fill_bytes(&mut buf[..]);
    URL_SAFE_NO_PAD.encode(&buf)
}

/// PKCE S256 challenge — `BASE64URL(SHA256(verifier))`.
fn pkce_s256_challenge(verifier: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hasher.finalize())
}

fn encode_form<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let mut out = String::new();
    let mut first = true;
    for (k, v) in pairs {
        if !first {
            out.push('&');
        }
        first = false;
        out.push_str(&url_codec::url_encode(k));
        out.push('=');
        out.push_str(&url_codec::url_encode(v));
    }
    out
}

// --------------------------------------------------------------------- flow signing
//
// Stateless flow round-trip — sign the OAuth2Flow with HMAC so the callback
// can be validated without any server-side store. Useful when the request
// hits a different process than `begin()` did (multi-replica, no sticky
// sessions).

/// The sign-in surface a sealed flow belongs to; one never opens on another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FlowPurpose {
    /// The operator admin (`admin::sso`).
    Admin,
    /// A tenant's admin login (`tenancy::sso`).
    TenantAdmin,
    /// A tenant's member login (`tenancy::member_auth`).
    Member,
    /// The standalone [`router::oauth2_router`].
    OAuth2,
}

impl FlowPurpose {
    fn tag(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::TenantAdmin => "tenant-admin",
            Self::Member => "member",
            Self::OAuth2 => "oauth2",
        }
    }
}

/// The one provider of one tenant, on one surface, a sealed flow is good
/// for. Use `""` as the tenant when single-tenant; a tenancy org
/// uses [`Self::for_tenant`], which binds its org id too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowScope<'a> {
    purpose: FlowPurpose,
    tenant: &'a str,
    /// The tenancy org id, so a tenant that reuses a purged slug refuses its flows.
    org: Option<i64>,
    provider: &'a str,
}

impl<'a> FlowScope<'a> {
    /// `tenant` is an app-chosen key, such as an [`OAuth2Registry`] tenant.
    #[must_use]
    pub fn new(purpose: FlowPurpose, tenant: &'a str, provider: &'a str) -> Self {
        Self {
            purpose,
            tenant,
            org: None,
            provider,
        }
    }

    /// A tenancy org's flow: its slug and org id.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn for_tenant(
        purpose: FlowPurpose,
        tenant: &'a crate::core::tenant::TenantSlug,
        provider: &'a str,
    ) -> Self {
        Self {
            purpose,
            tenant: &tenant.slug,
            org: Some(tenant.org_id),
            provider,
        }
    }

    /// The seal tag: the scope's parts, length-prefixed so no two scopes share one.
    fn tag(self) -> Vec<u8> {
        let org = self.org.map(|id| id.to_string()).unwrap_or_default();
        let mut tag = b"rustango-oauth2-flow-v2".to_vec();
        for part in [self.purpose.tag(), self.tenant, &org, self.provider] {
            tag.extend_from_slice(&(part.len() as u64).to_be_bytes());
            tag.extend_from_slice(part.as_bytes());
        }
        tag
    }
}

impl OAuth2Flow {
    /// Older than [`MAX_FLOW_AGE_SECS`]; a `created_at` slightly in the future
    /// (clock skew) counts as age 0.
    fn is_stale(&self) -> bool {
        Expiring::is_expired(self)
    }
}

impl Expiring for OAuth2Flow {
    fn is_expired_at(&self, now: i64) -> bool {
        u64::try_from(now)
            .unwrap_or(0)
            .saturating_sub(self.created_at)
            > MAX_FLOW_AGE_SECS
    }
}

/// Sign `flow` for `scope` with `secret`. Embed the result in a cookie or query param.
#[must_use]
pub fn seal_flow(flow: &OAuth2Flow, scope: FlowScope<'_>, secret: &[u8]) -> String {
    SealedToken::seal(secret, &scope.tag(), flow)
}

/// Verify and decode a flow sealed with [`seal_flow`]; a flow sealed for
/// another `scope`, or older than 600 s, is refused.
pub fn open_flow(
    sealed: &str,
    scope: FlowScope<'_>,
    secret: &[u8],
) -> Result<OAuth2Flow, OAuthError> {
    use crate::crypto::sealed::SealError;
    SealedToken::open(secret, &scope.tag(), sealed).map_err(|e| match e {
        SealError::BadSignature => OAuthError::StateMismatch,
        SealError::Expired => OAuthError::FlowExpired,
        _ => OAuthError::BadResponse("malformed sealed flow".into()),
    })
}

// --------------------------------------------------------------------- key

/// Composite registry key — `(tenant_id, provider_name)`. Use the empty
/// string for tenant when running single-tenant.
pub type ProviderKey = (String, String);

/// Convenience: build the key from any pair of `Into<String>`.
pub fn provider_key(tenant: impl Into<String>, name: impl Into<String>) -> ProviderKey {
    (tenant.into(), name.into())
}

/// Helper that builds a `HashMap<String, OAuth2Provider>` from `(name, provider)`
/// tuples. Used by single-tenant apps that don't want a registry.
pub fn map_providers<I>(providers: I) -> HashMap<String, OAuth2Provider>
where
    I: IntoIterator<Item = (String, OAuth2Provider)>,
{
    providers.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::outbound::Allowlist;
    use crate::http::reqwest::WithClientConfig;
    use axum::http::{HeaderMap, StatusCode};
    use axum::{routing, Router};
    use serde_json::json;
    use std::collections::HashSet;
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{atomic, Mutex};
    use tokio::net::TcpListener;

    /// Microsoft's /common and /organizations docs name a `{tenantid}`
    /// template; only those accept it, and then the token's `tid` decides.
    #[test]
    fn microsoft_multi_tenant_discovery_issuer_is_a_template() {
        const TEMPLATE: &str = "https://login.microsoftonline.com/{tenantid}/v2.0";
        for issuer in [
            "https://login.microsoftonline.com/common/v2.0",
            "https://login.microsoftonline.com/organizations/v2.0",
        ] {
            let rule = discovered_issuer_rule(issuer, Some(TEMPLATE)).unwrap();
            assert_eq!(rule, IssuerRule::MicrosoftTenant, "{issuer}");
            let claims =
                |iss: &str, tid: &str| json!({"iss": iss, "tid": tid}).as_object().unwrap().clone();
            assert!(rule.accepts(&claims("https://login.microsoftonline.com/t1/v2.0", "t1")));
            assert!(!rule.accepts(&claims("https://login.microsoftonline.com/t2/v2.0", "t1")));
            assert!(!rule.accepts(&claims(TEMPLATE, "t1")));
        }
        for issuer in [
            "https://login.microsoftonline.com/0000-tenant/v2.0",
            "https://idp.example.com",
        ] {
            assert!(
                discovered_issuer_rule(issuer, Some(TEMPLATE)).is_err(),
                "{issuer}"
            );
        }
        assert_eq!(
            discovered_issuer_rule("https://idp.example.com", Some("https://idp.example.com/")),
            Ok(IssuerRule::AnyOf(vec!["https://idp.example.com/".into()]))
        );
        assert!(discovered_issuer_rule("https://idp.example.com", Some("https://evil")).is_err());
        assert!(discovered_issuer_rule("https://idp.example.com", None).is_err());
    }

    #[test]
    fn pkce_challenge_matches_rfc_7636_appendix_b_test_vector() {
        // RFC 7636, Appendix B
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256_challenge(verifier), expected);
    }

    #[test]
    fn random_token_is_distinct_each_call() {
        let a = random_token(32);
        let b = random_token(32);
        assert_ne!(a, b);
        assert!(!a.is_empty());
    }

    #[test]
    fn random_token_is_url_safe() {
        let t = random_token(32);
        assert!(t
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn begin_includes_state_and_pkce() {
        let p = OAuth2Provider::new(
            "test",
            "cid",
            "csec",
            "https://app.test/callback",
            "https://idp.test/auth",
            "https://idp.test/token",
        );
        let (url, flow) = p.begin();
        assert!(url.starts_with("https://idp.test/auth?"));
        assert!(url.contains(&format!("state={}", flow.state)));
        assert!(url.contains("code_challenge="));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("client_id=cid"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains(&format!("scope=openid{}email{}profile", "%20", "%20")));
    }

    /// An `openid` scope sends a fresh nonce and keeps it in the flow; plain OAuth2 sends none.
    #[test]
    fn begin_sends_a_nonce_for_oidc_only() {
        let p = OAuth2Provider::new(
            "t",
            "cid",
            "s",
            "https://a/cb",
            "https://i/auth",
            "https://i/t",
        );
        let (url, flow) = p.begin();
        let nonce = flow.nonce.clone().expect("an openid flow has a nonce");
        assert!(url.contains(&format!("&nonce={nonce}")), "{url}");
        assert_ne!(p.begin().1.nonce, Some(nonce));
        let plain = OAuth2Provider::new(
            "t",
            "cid",
            "s",
            "https://a/cb",
            "https://i/auth",
            "https://i/t",
        )
        .with_scopes(["read:user"]);
        let (url, flow) = plain.begin();
        assert!(flow.nonce.is_none() && !url.contains("nonce="));
    }

    #[test]
    fn begin_without_pkce_omits_challenge() {
        let p = OAuth2Provider::new(
            "test",
            "cid",
            "csec",
            "https://app.test/cb",
            "https://idp.test/auth",
            "https://idp.test/token",
        )
        .with_pkce(false);
        let (url, _flow) = p.begin();
        assert!(!url.contains("code_challenge"));
    }

    #[test]
    fn begin_appends_extra_params() {
        let p = OAuth2Provider::new(
            "test",
            "cid",
            "csec",
            "https://app.test/cb",
            "https://idp.test/auth",
            "https://idp.test/token",
        )
        .with_extra_auth_params([("prompt", "consent"), ("access_type", "offline")]);
        let (url, _flow) = p.begin();
        assert!(url.contains("prompt=consent"));
        assert!(url.contains("access_type=offline"));
    }

    async fn serve(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    fn loopback() -> TargetPolicy {
        TargetPolicy::Public(Allowlist::parse("127.0.0.1"))
    }

    #[tokio::test]
    async fn discovery_refuses_a_private_issuer() {
        let issuer = serve(Router::new()).await;
        let err = OAuth2Provider::new("x", "c", "s", "https://app/cb", "", "")
            .discover(&issuer, &TargetPolicy::public_only())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("blocked address"), "{err}");
    }

    /// A discovery doc naming another issuer, or none, is refused; a trailing
    /// `/` is not a difference, and `jwks_uri` may be missing.
    #[tokio::test]
    async fn discovery_refuses_another_issuer() {
        async fn doc_for(iss: Option<&'static str>) -> Result<OAuth2Provider, OAuthError> {
            doc_with(iss, true).await
        }
        async fn doc_with(
            iss: Option<&'static str>,
            jwks: bool,
        ) -> Result<OAuth2Provider, OAuthError> {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let iss = iss.map(|i| i.replace("{base}", &base));
            let mut doc = json!({
                "authorization_endpoint": format!("{base}/auth"),
                "token_endpoint": format!("{base}/token"),
            });
            if let Some(i) = iss {
                doc["issuer"] = i.into();
            }
            if jwks {
                doc["jwks_uri"] = format!("{base}/jwks").into();
            }
            let app = Router::new().route(
                "/.well-known/openid-configuration",
                routing::get(move || async move { axum::Json(doc) }),
            );
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            OAuth2Provider::new("x", "c", "s", "https://app/cb", "", "")
                .discover(&format!("{base}/"), &loopback())
                .await
        }
        let err = doc_for(Some("https://evil.example")).await.err().unwrap();
        assert!(err.to_string().contains("is not"), "{err}");
        let err = doc_for(Some("{base}/other")).await.err().unwrap();
        assert!(err.to_string().contains("is not"), "{err}");
        assert!(doc_for(Some("{base}")).await.is_ok());
        assert!(doc_for(Some("{base}/")).await.is_ok());
        let err = doc_for(None).await.err().unwrap();
        assert!(err.to_string().contains("no `issuer`"), "{err}");
        assert!(doc_with(Some("{base}"), false).await.is_ok());
    }

    /// A provider whose token URL redirects to `/internal`; returns the hit count.
    async fn redirecting_provider() -> (OAuth2Provider, Arc<AtomicUsize>) {
        use std::sync::atomic::Ordering;
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app = Router::new()
            .route(
                "/token",
                routing::post(|| async {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(axum::http::header::LOCATION, "/internal")],
                    )
                }),
            )
            .route(
                "/internal",
                routing::post(move || {
                    h.fetch_add(1, Ordering::SeqCst);
                    async { "{}" }
                }),
            );
        let base = serve(app).await;
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", format!("{base}/token"));
        (p, hits)
    }

    #[tokio::test]
    async fn token_redirect_is_not_followed() {
        let (p, hits) = redirecting_provider().await;
        let (_, flow) = p.begin();
        let err = p
            .complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap_err();
        assert!(
            matches!(err, OAuthError::BadStatus { status: 307, .. }),
            "{err}"
        );
        assert_eq!(hits.load(atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn client_config_cannot_turn_redirects_back_on() {
        let (p, hits) = redirecting_provider().await;
        let p = p.with_client_config(|b| b.redirect(reqwest::redirect::Policy::limited(5)));
        let (_, flow) = p.begin();
        let err = p
            .complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap_err();
        assert!(
            matches!(err, OAuthError::BadStatus { status: 307, .. }),
            "{err}"
        );
        assert_eq!(hits.load(atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn client_config_is_applied() {
        let app = Router::new().route(
            "/token",
            routing::post(|h: HeaderMap| async move {
                let ok = h.get("x-hook").is_some_and(|v| v == "1");
                (
                    StatusCode::from_u16(if ok { 418 } else { 400 }).unwrap(),
                    "",
                )
            }),
        );
        let base = serve(app).await;
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", format!("{base}/token"))
            .with_client_config(|b| {
                let mut h = reqwest::header::HeaderMap::new();
                h.insert("x-hook", reqwest::header::HeaderValue::from_static("1"));
                b.default_headers(h)
            });
        let (_, flow) = p.begin();
        let err = p
            .complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap_err();
        assert!(
            matches!(err, OAuthError::BadStatus { status: 418, .. }),
            "{err}"
        );
    }

    /// Serves `/token` and `/userinfo`; the set holds each caller's peer address.
    async fn peer_recording_provider() -> (OAuth2Provider, Arc<Mutex<HashSet<SocketAddr>>>) {
        use axum::extract::ConnectInfo;
        let peers = Arc::new(Mutex::new(HashSet::new()));
        let (p1, p2) = (peers.clone(), peers.clone());
        let app = Router::new()
            .route(
                "/token",
                routing::post(move |ConnectInfo(a): ConnectInfo<SocketAddr>| {
                    p1.lock().unwrap().insert(a);
                    async { r#"{"access_token":"t"}"# }
                }),
            )
            .route(
                "/userinfo",
                routing::get(move |ConnectInfo(a): ConnectInfo<SocketAddr>| {
                    p2.lock().unwrap().insert(a);
                    async { r#"{"sub":"u1"}"# }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let svc = app.into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, svc).await.unwrap() });
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", format!("{base}/token"))
            .with_userinfo_url(format!("{base}/userinfo"));
        (p, peers)
    }

    /// GitHub's API refuses a request without a `User-Agent`.
    #[tokio::test]
    async fn provider_calls_send_a_user_agent() {
        use axum::http::HeaderMap;
        let agents = Arc::new(Mutex::new(Vec::new()));
        let seen = |reply: &'static str| {
            let agents = agents.clone();
            move |h: HeaderMap| {
                let agent = h.get("user-agent").map(|v| v.to_str().unwrap().to_owned());
                agents.lock().unwrap().push(agent.unwrap_or_default());
                async move { reply }
            }
        };
        let app = Router::new()
            .route("/token", routing::post(seen(r#"{"access_token":"t"}"#)))
            .route("/user", routing::get(seen(r#"{"id":7}"#)))
            .route("/user/emails", routing::get(seen("[]")));
        let base = serve(app).await;
        let mut p = providers::github("c", "s", "https://app/cb")
            .with_userinfo_url(format!("{base}/user"))
            .with_emails_url(format!("{base}/user/emails"));
        p.token_url = format!("{base}/token");
        let (_, flow) = p.begin();
        p.complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap();
        let ours = concat!("rustango/", env!("CARGO_PKG_VERSION"));
        assert_eq!(*agents.lock().unwrap(), [ours; 3]);
    }

    /// The GitHub preset reads the verified flag from `/user/emails`.
    #[tokio::test]
    async fn github_flow_fetches_user_emails() {
        let app = Router::new()
            .route(
                "/token",
                routing::post(|| async { r#"{"access_token":"t"}"# }),
            )
            .route(
                "/user",
                routing::get(|| async { r#"{"id":7,"email":"pub@example.com"}"# }),
            )
            .route(
                "/user/emails",
                routing::get(|| async {
                    r#"[{"email":"primary@example.com","primary":true,"verified":true}]"#
                }),
            );
        let base = serve(app).await;
        let mut p = providers::github("c", "s", "https://app/cb")
            .with_userinfo_url(format!("{base}/user"))
            .with_emails_url(format!("{base}/user/emails"));
        p.token_url = format!("{base}/token");
        let (_, flow) = p.begin();
        let (user, _) = p
            .complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap();
        // Only `/user/emails` knows this address, so it was fetched.
        assert_eq!(user.email.as_deref(), Some("primary@example.com"));
        assert!(user.email_verified);
    }

    /// `/user/emails` refused (no `user:email` grant): the login goes on
    /// with an unverified email instead of a 502.
    #[tokio::test]
    async fn github_emails_403_or_404_means_unverified() {
        for status in [StatusCode::FORBIDDEN, StatusCode::NOT_FOUND] {
            let app = Router::new()
                .route(
                    "/token",
                    routing::post(|| async { r#"{"access_token":"t"}"# }),
                )
                .route(
                    "/user",
                    routing::get(|| async { r#"{"id":7,"email":"pub@example.com"}"# }),
                )
                .route(
                    "/user/emails",
                    routing::get(move || async move { (status, "denied") }),
                );
            let base = serve(app).await;
            let mut p = providers::github("c", "s", "https://app/cb")
                .with_userinfo_url(format!("{base}/user"))
                .with_emails_url(format!("{base}/user/emails"));
            p.token_url = format!("{base}/token");
            let (_, flow) = p.begin();
            let (user, _) = p
                .complete_with(&flow, "code", &flow.state, &loopback())
                .await
                .unwrap();
            assert_eq!(user.email.as_deref(), Some("pub@example.com"));
            assert!(!user.email_verified, "{status}");
        }
    }

    /// Token and userinfo calls reuse one pooled connection.
    #[tokio::test]
    async fn calls_reuse_one_connection() {
        let (p, peers) = peer_recording_provider().await;
        let (_, flow) = p.begin();
        p.complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap();
        assert_eq!(peers.lock().unwrap().len(), 1);

        let (p, peers) = peer_recording_provider().await;
        let p = p.with_client_config(|b| b);
        let (_, flow) = p.begin();
        p.complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap();
        assert_eq!(peers.lock().unwrap().len(), 1);
    }

    /// The shared client gets the 15 s timeout per request; a hook's
    /// client keeps its own.
    #[tokio::test]
    async fn timeouts_follow_the_client_kind() {
        const URL: &str = "http://127.0.0.1:9/token";
        async fn timeout(p: &OAuth2Provider) -> Option<Duration> {
            let req = p.checked(URL, reqwest::Method::POST, &loopback()).await;
            req.unwrap().build().unwrap().timeout().copied()
        }
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", URL);
        assert_eq!(timeout(&p).await, Some(HTTP_TIMEOUT));
        let p = p.with_client_config(|b| b);
        assert_eq!(timeout(&p).await, None);
    }

    /// Calling `with_client_config` again replaces the cached client.
    #[tokio::test]
    async fn new_client_config_resets_the_cache() {
        let app = Router::new().route(
            "/token",
            routing::post(|h: HeaderMap| async move {
                let v = h
                    .get("x-hook")
                    .map_or(0, |v| v.to_str().unwrap().parse().unwrap());
                (StatusCode::from_u16(400 + v).unwrap(), "")
            }),
        );
        let base = serve(app).await;
        let hook = |v: &'static str| {
            move |b: reqwest::ClientBuilder| {
                let mut h = reqwest::header::HeaderMap::new();
                h.insert("x-hook", reqwest::header::HeaderValue::from_static(v));
                b.default_headers(h)
            }
        };
        async fn status(p: &OAuth2Provider) -> u16 {
            let (_, flow) = p.begin();
            match p.complete_with(&flow, "c", &flow.state, &loopback()).await {
                Err(OAuthError::BadStatus { status, .. }) => status,
                other => panic!("{other:?}"),
            }
        }
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", format!("{base}/token"))
            .with_client_config(hook("1"));
        assert_eq!(status(&p).await, 401);
        let p = p.with_client_config(hook("2"));
        assert_eq!(status(&p).await, 402);
    }

    #[tokio::test]
    async fn token_error_body_is_bounded() {
        let app = Router::new().route(
            "/token",
            routing::post(|| async { (StatusCode::BAD_REQUEST, "x".repeat(1_000_000)) }),
        );
        let base = serve(app).await;
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", format!("{base}/token"));
        let (_, flow) = p.begin();
        let err = p
            .complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap_err();
        match err {
            OAuthError::BadStatus { status: 400, body } => assert_eq!(body, ""),
            other => panic!("{other}"),
        }
    }

    #[test]
    fn error_code_outside_the_rfc_charset_or_length_is_dropped() {
        assert_eq!(
            error_code_of(r#"{"error":"invalid_grant"}"#),
            "invalid_grant"
        );
        let long = format!(r#"{{"error":"{}"}}"#, "a".repeat(65));
        assert_eq!(error_code_of(&long), "");
        assert_eq!(error_code_of(r#"{"error":"bad\"quote"}"#), "");
        assert_eq!(error_code_of(r#"{"error":"tab\there"}"#), "");
        assert_eq!(error_code_of("not json"), "");
    }

    /// Only the RFC 6749 `error` code is kept; a description may echo secrets.
    #[tokio::test]
    async fn token_error_keeps_only_the_error_code() {
        let app = Router::new().route(
            "/token",
            routing::post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":"invalid_grant","error_description":"code s3cr3t-code expired"}"#,
                )
            }),
        );
        let base = serve(app).await;
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", format!("{base}/token"));
        let (_, flow) = p.begin();
        let err = p
            .complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("s3cr3t"), "{err}");
        match err {
            OAuthError::BadStatus { status: 400, body } => assert_eq!(body, "invalid_grant"),
            other => panic!("{other}"),
        }
    }

    /// A token body that fails to decode never lands in the (logged) error.
    #[tokio::test]
    async fn a_bad_token_body_is_not_echoed() {
        let app = Router::new().route(
            "/token",
            routing::post(|| async {
                r#"{"access_token":"SECRET_A","refresh_token":"SECRET_R","expires_in":"SECRET_E"}"#
            }),
        );
        let base = serve(app).await;
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", format!("{base}/token"));
        let (_, flow) = p.begin();
        let err = p
            .complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap_err();
        assert!(matches!(err, OAuthError::BadResponse(_)), "{err}");
        assert!(!err.to_string().contains("SECRET"), "{err}");
    }

    /// Valid JSON padded past [`SUCCESS_BODY_MAX`].
    fn huge_json(fields: &str) -> String {
        format!(r#"{{{fields},"pad":"{}"}}"#, "x".repeat(SUCCESS_BODY_MAX))
    }

    /// Success bodies are capped too, even when they are valid JSON.
    #[tokio::test]
    async fn success_bodies_are_bounded() {
        let token = huge_json(r#""access_token":"a","token_type":"bearer""#);
        let doc = huge_json(r#""authorization_endpoint":"a","token_endpoint":"t""#);
        let app = Router::new()
            .route("/token", routing::post(move || async move { token }))
            .route(
                "/.well-known/openid-configuration",
                routing::get(move || async move { doc }),
            );
        let base = serve(app).await;
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", format!("{base}/token"));
        let (_, flow) = p.begin();
        let err = p
            .complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, OAuthError::BadResponse(m) if m.contains("exceeds")),
            "{err}"
        );
        let err = OAuth2Provider::new("x", "c", "s", "https://app/cb", "", "")
            .discover(&base, &loopback())
            .await
            .err()
            .expect("discovery must fail");
        assert!(err.to_string().contains("exceeds"), "{err}");
    }

    /// A chunked body with no Content-Length is capped as it streams.
    #[tokio::test]
    async fn streamed_success_bodies_are_bounded() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = sock.read(&mut [0; 4096]).await;
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                                transfer-encoding: chunked\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes()).await;
                    let chunk = format!("10000\r\n{}\r\n", " ".repeat(0x10000));
                    for _ in 0..=SUCCESS_BODY_MAX / 0x10000 {
                        if sock.write_all(chunk.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    let _ = sock.write_all(b"0\r\n\r\n").await;
                });
            }
        });
        let resp = crate::http::reqwest::client()
            .get(format!("{base}/x"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.content_length(), None, "the body must be streamed");
        let p = OAuth2Provider::new("t", "c", "s", "https://app/cb", "", format!("{base}/token"));
        let (_, flow) = p.begin();
        let err = p
            .complete_with(&flow, "code", &flow.state, &loopback())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
    }

    #[tokio::test]
    async fn complete_refuses_a_metadata_token_url() {
        let p = OAuth2Provider::new(
            "t",
            "cid",
            "csec",
            "https://app.test/cb",
            "https://idp.test/auth",
            "http://169.254.169.254/token",
        );
        let (_, flow) = p.begin();
        let allow = Allowlist::parse("10.0.5.0/24,idp.internal");
        let err = p
            .complete_with(&flow, "code", &flow.state, &TargetPolicy::Public(allow))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("blocked address"), "{err}");
    }

    #[tokio::test]
    async fn complete_rejects_state_mismatch() {
        let p = OAuth2Provider::new(
            "test",
            "cid",
            "csec",
            "https://app.test/cb",
            "https://idp.test/auth",
            "https://idp.test/token",
        );
        let flow = OAuth2Flow {
            state: "expected".into(),
            pkce_verifier: "v".into(),
            created_at: 0,
            nonce: None,
            next: None,
            page: None,
        };
        let err = p.complete(&flow, "code", "wrong-state").await.unwrap_err();
        assert!(matches!(err, OAuthError::StateMismatch));
    }

    #[tokio::test]
    async fn complete_rejects_stale_flow() {
        // Audit N7 — a matching state but an ancient `created_at` is
        // rejected as FlowExpired *before* any token-exchange HTTP call.
        let p = OAuth2Provider::new(
            "test",
            "cid",
            "csec",
            "https://app.test/cb",
            "https://idp.test/auth",
            "https://idp.test/token",
        );
        let flow = OAuth2Flow {
            state: "expected".into(),
            pkce_verifier: "v".into(),
            created_at: 1, // ~1970 — far older than MAX_FLOW_AGE_SECS
            nonce: None,
            next: None,
            page: None,
        };
        // State matches, so we get past the CSRF check and hit the
        // freshness gate (no network).
        let err = p.complete(&flow, "code", "expected").await.unwrap_err();
        assert!(matches!(err, OAuthError::FlowExpired), "got {err:?}");
    }

    #[test]
    fn default_user_mapper_extracts_oidc_claims() {
        let raw = json!({
            "sub": "12345",
            "email": "alice@example.com",
            "email_verified": true,
            "name": "Alice",
            "picture": "https://example.com/a.png",
        });
        let tokens = TokenResponse {
            access_token: "x".into(),
            refresh_token: None,
            expires_in: None,
            token_type: None,
            id_token: None,
            scope: None,
        };
        let u = default_user_mapper("google", raw, &tokens).unwrap();
        assert_eq!(u.provider, "google");
        assert_eq!(u.provider_user_id, "12345");
        assert_eq!(u.email.as_deref(), Some("alice@example.com"));
        assert!(u.email_verified);
        assert_eq!(u.name.as_deref(), Some("Alice"));
        assert_eq!(u.avatar_url.as_deref(), Some("https://example.com/a.png"));
    }

    #[test]
    fn default_user_mapper_errors_without_sub() {
        let raw = json!({"email": "x@y.z"});
        let tokens = TokenResponse {
            access_token: "x".into(),
            refresh_token: None,
            expires_in: None,
            token_type: None,
            id_token: None,
            scope: None,
        };
        let err = default_user_mapper("p", raw, &tokens).unwrap_err();
        assert!(matches!(err, OAuthError::MissingField("sub")));
    }

    #[test]
    fn seal_and_open_round_trip() {
        let secret = b"shared-secret-key";
        let flow = OAuth2Flow {
            state: "s".into(),
            pkce_verifier: "v".into(),
            created_at: fresh(),
            nonce: None,
            next: None,
            page: None,
        };
        let sealed = seal_flow(&flow, SCOPE, secret);
        let opened = open_flow(&sealed, SCOPE, secret).unwrap();
        assert_eq!(opened.state, "s");
        assert_eq!(opened.pkce_verifier, "v");
        assert_eq!(opened.created_at, flow.created_at);
    }

    #[test]
    fn open_flow_rejects_tampering() {
        let secret = b"k";
        let flow = OAuth2Flow {
            state: "s".into(),
            pkce_verifier: "v".into(),
            created_at: fresh(),
            nonce: None,
            next: None,
            page: None,
        };
        let mut sealed = seal_flow(&flow, SCOPE, secret);
        // Flip a payload character (before the `.`) — sig should mismatch.
        let dot = sealed.find('.').unwrap();
        let tampered: String = sealed
            .char_indices()
            .map(|(i, c)| if i == dot - 1 { 'A' } else { c })
            .collect();
        sealed = tampered;
        let err = open_flow(&sealed, SCOPE, secret).unwrap_err();
        assert!(matches!(err, OAuthError::StateMismatch));
    }

    /// A `created_at` inside the flow's age limit.
    fn fresh() -> u64 {
        crate::core::clock::unix_now().unwrap()
    }

    /// A sealed flow past its age limit does not open.
    #[test]
    fn open_flow_refuses_a_stale_flow() {
        let flow = OAuth2Flow {
            state: "s".into(),
            pkce_verifier: "v".into(),
            created_at: 1,
            nonce: None,
            next: None,
            page: None,
        };
        let sealed = seal_flow(&flow, SCOPE, b"k");
        assert!(matches!(
            open_flow(&sealed, SCOPE, b"k"),
            Err(OAuthError::FlowExpired)
        ));
    }

    const SCOPE: FlowScope<'static> = FlowScope {
        purpose: FlowPurpose::Member,
        tenant: "acme",
        org: None,
        provider: "google",
    };

    /// A flow begun on a purged tenant does not open on a new tenant that
    /// reuses its slug.
    #[cfg(feature = "tenancy")]
    #[test]
    fn open_flow_rejects_a_purged_tenants_flow() {
        use crate::core::tenant::TenantSlug;
        let flow = OAuth2Flow {
            state: "s".into(),
            pkce_verifier: "v".into(),
            created_at: fresh(),
            nonce: None,
            next: None,
            page: None,
        };
        let (old, heir) = (TenantSlug::new(1, "acme"), TenantSlug::new(2, "acme"));
        let sealed = seal_flow(
            &flow,
            FlowScope::for_tenant(FlowPurpose::Member, &old, "g"),
            b"k",
        );
        let own = FlowScope::for_tenant(FlowPurpose::Member, &old, "g");
        assert!(open_flow(&sealed, own, b"k").is_ok());
        let other = FlowScope::for_tenant(FlowPurpose::Member, &heir, "g");
        assert!(open_flow(&sealed, other, b"k").is_err());
    }

    /// A flow begun for one tenant's provider opens for no other.
    #[test]
    fn open_flow_rejects_another_scope() {
        let flow = OAuth2Flow {
            state: "s".into(),
            pkce_verifier: "v".into(),
            created_at: fresh(),
            nonce: None,
            next: None,
            page: None,
        };
        let sealed = seal_flow(&flow, SCOPE, b"k");
        for (tenant, provider) in [("acme", "okta"), ("globex", "google"), ("acmeg", "oogle")] {
            let other = FlowScope::new(FlowPurpose::Member, tenant, provider);
            assert!(
                open_flow(&sealed, other, b"k").is_err(),
                "{tenant}/{provider}"
            );
        }
        let same = FlowScope::new(FlowPurpose::Member, "acme", "google");
        assert!(open_flow(&sealed, same, b"k").is_ok());
    }

    /// A flow from one sign-in surface never opens on another.
    #[test]
    fn open_flow_rejects_another_purpose() {
        let flow = OAuth2Flow {
            state: "s".into(),
            pkce_verifier: "v".into(),
            created_at: fresh(),
            nonce: None,
            next: None,
            page: None,
        };
        let sealed = seal_flow(&flow, SCOPE, b"k");
        for purpose in [
            FlowPurpose::Admin,
            FlowPurpose::TenantAdmin,
            FlowPurpose::OAuth2,
        ] {
            let other = FlowScope::new(purpose, "acme", "google");
            assert!(open_flow(&sealed, other, b"k").is_err(), "{purpose:?}");
        }
    }

    #[test]
    fn open_flow_rejects_wrong_secret() {
        let flow = OAuth2Flow {
            state: "s".into(),
            pkce_verifier: "v".into(),
            created_at: fresh(),
            nonce: None,
            next: None,
            page: None,
        };
        let sealed = seal_flow(&flow, SCOPE, b"key-a");
        let err = open_flow(&sealed, SCOPE, b"key-b").unwrap_err();
        assert!(matches!(err, OAuthError::StateMismatch));
    }

    #[test]
    fn debug_redacts_secret() {
        let p = OAuth2Provider::new(
            "test",
            "cid",
            "supersecret",
            "https://app.test/cb",
            "https://idp.test/auth",
            "https://idp.test/token",
        );
        let dbg = format!("{p:?}");
        assert!(!dbg.contains("supersecret"));
        assert!(dbg.contains("<redacted>"));
    }

    /// Tokens and flow secrets stay out of `{:?}`.
    #[test]
    fn token_and_flow_debug_redact() {
        let t = TokenResponse {
            access_token: "acc-tok".into(),
            refresh_token: Some("ref-tok".into()),
            expires_in: Some(60),
            token_type: Some("Bearer".into()),
            id_token: Some("id-tok".into()),
            scope: None,
        };
        let s = format!("{t:?}");
        assert!(s.contains("Bearer"), "{s}");
        for secret in ["acc-tok", "ref-tok", "id-tok"] {
            assert!(!s.contains(secret), "{s}");
        }
        let flow = OAuth2Flow {
            state: "st-secret".into(),
            pkce_verifier: "pkce-secret".into(),
            created_at: 7,
            nonce: None,
            next: None,
            page: None,
        };
        let s = format!("{flow:?}");
        assert!(
            !s.contains("st-secret") && !s.contains("pkce-secret"),
            "{s}"
        );
    }

    #[test]
    fn provider_key_helper() {
        let k = provider_key("acme", "google");
        assert_eq!(k, ("acme".to_owned(), "google".to_owned()));
    }
}
