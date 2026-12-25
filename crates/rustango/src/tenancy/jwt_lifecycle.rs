//! Full JWT lifecycle — access + refresh tokens with revocation.
//!
//! Builds on [`super::auth_backends::JwtBackend`] (which only verifies a
//! single token type) by adding:
//!
//! - **Token pairs**: short-lived access + long-lived refresh
//! - **Token type claim** (`"typ": "access"` or `"typ": "refresh"`)
//! - **JWT ID** (`"jti"`) for individual token revocation
//! - **Issued-at** (`"iat"`), so `JwtBackend` ends a token on logout-all and on a password change
//! - **Sliding refresh**: each `refresh()` issues a new pair (rotates jti)
//! - **Revocations in the registry database** by default, shared by every replica
//!
//! ## Quick start
//!
//! ```no_run
//! use std::sync::Arc;
//! use rustango::auth::signed_cookie::SessionSecret;
//! use rustango::tenancy::jwt_lifecycle::{JwtLifecycle, UserTokenScope};
//! use rustango::tenancy::DbJtiStore;
//!
//! # async fn demo(registry: rustango::sql::Pool, key_b64: &str, user_id: rustango::auth::UserId)
//! #     -> Result<(), Box<dyn std::error::Error>> {
//! // Outside `auth_routes` / the MCP router, give it a store.
//! // `SessionSecret::from_b64` refuses a key under 32 bytes.
//! let jwt = JwtLifecycle::new(SessionSecret::from_b64(key_b64)?)
//!     .with_jti_store(Arc::new(DbJtiStore::new(registry)));
//!
//! // Login: send `pair.access` in the Authorization header (short TTL),
//! // `pair.refresh` in an HttpOnly cookie or secure storage (long TTL).
//! let pair = jwt.issue_pair(user_id);
//!
//! // Authenticated request: `None` is a 401.
//! if let Some(claims) = jwt.verify_access(&pair.access).await {
//!     let _user_id = claims.user_id_in(UserTokenScope::Unscoped)?;
//! }
//!
//! // Refresh endpoint: `None` means expired or revoked.
//! let pair = jwt.refresh(&pair.refresh).await.ok_or("refresh refused")?;
//!
//! // Logout: an `Err` means the store did not record it; say so.
//! jwt.try_revoke(&pair.access).await?;
//! jwt.try_revoke(&pair.refresh).await?;
//! # Ok(())
//! # }
//! ```

use std::sync::Arc;

use base64::Engine;

use crate::auth::jti_store::{or_closed, JtiFuture, JtiStore, JtiStoreError};

/// One issued access+refresh pair. `Debug` hides both.
#[derive(Clone)]
#[non_exhaustive]
pub struct JwtTokenPair {
    pub access: String,
    pub refresh: String,
}

impl std::fmt::Debug for JwtTokenPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwtTokenPair")
            .field("access", &"<redacted>")
            .field("refresh", &"<redacted>")
            .finish()
    }
}

/// Which half of a pair a token is: the `typ` claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TokenType {
    /// Short-lived; authenticates requests.
    Access,
    /// Long-lived; only exchanged for a new pair.
    Refresh,
}

impl TokenType {
    /// The claim value: `"access"` or `"refresh"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Access => "access",
            Self::Refresh => "refresh",
        }
    }

    /// `None` for any other value, which no token signed here carries.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        [Self::Access, Self::Refresh]
            .into_iter()
            .find(|t| t.as_str() == raw)
    }
}

/// Claims extracted from a verified token.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JwtClaims {
    /// Subject: a user id, or an agent id on a `kind` token. Read it as a
    /// typed id through [`Self::user_id_in`] or [`Self::agent_id_in`].
    pub sub: i64,
    /// Expiry — unix seconds.
    pub exp: i64,
    /// Issued at — unix seconds; a token without one is refused.
    pub iat: i64,
    /// JWT ID — unique per-token identifier (used for revocation).
    pub jti: String,
    /// Token type.
    pub typ: TokenType,
    /// Custom claims set via [`JwtLifecycle::issue_pair_with`] or
    /// [`JwtLifecycle::issue_access_with`]. Empty for tokens issued
    /// via the no-custom variants.
    pub custom: serde_json::Map<String, serde_json::Value>,
}

impl JwtClaims {
    /// Test hook; real claims come from verifying a token.
    #[doc(hidden)]
    #[must_use]
    pub fn __new(
        sub: i64,
        exp: i64,
        iat: i64,
        jti: String,
        typ: TokenType,
        custom: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        Self {
            sub,
            exp,
            iat,
            jti,
            typ,
            custom,
        }
    }

    /// Look up a custom claim by name. Returns `None` when absent or when
    /// the value can't be decoded into `T`.
    ///
    /// ```ignore
    /// let roles: Option<Vec<String>> = claims.get_custom("roles");
    /// let tenant: Option<String> = claims.get_custom("tenant");
    /// ```
    #[must_use]
    pub fn get_custom<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let v = self.custom.get(key)?;
        T::deserialize(v).ok()
    }

    /// Borrow a custom claim's raw JSON value without decoding.
    #[must_use]
    pub fn custom_value(&self, key: &str) -> Option<&serde_json::Value> {
        self.custom.get(key)
    }

    /// The user id, if this token may act as a user in `scope` (#1848).
    ///
    /// # Errors
    /// The reason it may not; see [`UserTokenScope`].
    pub fn user_id_in(
        &self,
        scope: UserTokenScope<'_>,
    ) -> Result<crate::core::UserId, ClaimsError> {
        scope
            .admits(&self.custom)
            .map(|()| crate::core::UserId::new(self.sub))
    }

    /// The agent id, if this is an agent token pinned to `tenant`.
    ///
    /// # Errors
    /// The reason it is not: a user token, or one bound to another tenant.
    pub fn agent_id_in(
        &self,
        tenant: &crate::core::tenant::TenantSlug,
    ) -> Result<crate::core::AgentId, ClaimsError> {
        if self
            .custom
            .get(CLAIM_KIND)
            .and_then(serde_json::Value::as_str)
            != Some(KIND_AGENT)
        {
            return Err(ClaimsError::NotAnAgentToken);
        }
        check_tenant_claims(&self.custom, tenant).map(|()| crate::core::AgentId::new(self.sub))
    }
}

/// Why a token's claims do not name the identity asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ClaimsError {
    /// A `kind` token, e.g. an agent's: its `sub` is not a user id.
    #[error("token is not a user token")]
    NotAUserToken,
    /// A user token where an agent token was asked for.
    #[error("token is not an agent token")]
    NotAnAgentToken,
    /// A tenant-bound token presented where no tenant resolved.
    #[error("tenant token presented without a tenant")]
    TenantWithoutScope,
    /// Bound to another tenant's slug.
    #[error("token issued for different tenant")]
    OtherTenant,
    /// The slug matches, the org id does not: a purged tenant's token.
    #[error("token issued for a purged tenant")]
    PurgedTenant,
    /// No `tenant` claim where one is required.
    #[error("token missing tenant binding")]
    MissingTenant,
    /// No `org_id` claim beside the `tenant` claim.
    #[error("token missing org binding")]
    MissingOrg,
}

/// Claim that marks a non-user principal, e.g. an MCP agent (`"agent"`).
pub const CLAIM_KIND: &str = "kind";
/// The [`CLAIM_KIND`] value an agent token carries.
pub const KIND_AGENT: &str = "agent";
/// Claim pinning a token to one tenant slug.
pub const CLAIM_TENANT: &str = "tenant";
/// Claim pinning a token to one org id, so a tenant that reuses a purged slug refuses it.
pub const CLAIM_ORG_ID: &str = "org_id";

/// Write the `tenant` and `org_id` claims that bind a user token to `tenant`.
pub(crate) fn write_tenant_claims(
    claims: &mut serde_json::Map<String, serde_json::Value>,
    tenant: &crate::core::tenant::TenantSlug,
) {
    claims.insert(CLAIM_TENANT.to_owned(), tenant.slug.clone().into());
    claims.insert(CLAIM_ORG_ID.to_owned(), tenant.org_id.into());
}

/// Where a user access token is presented. The one check that decides
/// whether its `sub` names a user there (#1848).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UserTokenScope<'a> {
    /// A resolved tenant: the `tenant` and `org_id` claims must equal its own.
    Tenant(&'a crate::core::tenant::TenantSlug),
    /// No tenant resolved: only a token with no `tenant` claim.
    Unscoped,
}

impl UserTokenScope<'_> {
    /// Refuses a `kind` token (its `sub` is not a user id) and a tenant
    /// binding that does not match this scope.
    pub(crate) fn admits(
        self,
        claims: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), ClaimsError> {
        if claims.contains_key(CLAIM_KIND) {
            return Err(ClaimsError::NotAUserToken);
        }
        match (self, claims.get(CLAIM_TENANT)) {
            (Self::Tenant(t), _) => check_tenant_claims(claims, t),
            (Self::Unscoped, None) => Ok(()),
            (Self::Unscoped, Some(_)) => Err(ClaimsError::TenantWithoutScope),
        }
    }
}

/// The `tenant` and `org_id` claims [`write_tenant_claims`] wrote must name
/// `tenant`: the one tenant-binding check for user and agent tokens alike.
pub(crate) fn check_tenant_claims(
    claims: &serde_json::Map<String, serde_json::Value>,
    tenant: &crate::core::tenant::TenantSlug,
) -> Result<(), ClaimsError> {
    match claims.get(CLAIM_TENANT).map(serde_json::Value::as_str) {
        Some(Some(slug)) if slug == tenant.slug => {
            match claims.get(CLAIM_ORG_ID).and_then(serde_json::Value::as_i64) {
                Some(id) if id == tenant.org_id => Ok(()),
                Some(_) => Err(ClaimsError::PurgedTenant),
                None => Err(ClaimsError::MissingOrg),
            }
        }
        Some(_) => Err(ClaimsError::OtherTenant),
        None => Err(ClaimsError::MissingTenant),
    }
}

/// Login-session claims `auth_routes` writes: password fingerprint, session start, family.
pub(crate) const CLAIM_PWF: &str = "pwf";
pub(crate) const CLAIM_SAT: &str = "sat";
pub(crate) const CLAIM_FAM: &str = "fam";
/// When the session ends, for a login with a limit of its own (SSO).
/// No token that carries it lives longer.
pub(crate) const CLAIM_SXP: &str = "sxp";

/// The claims every lifecycle token carries; [`JwtClaims`] holds them as fields.
const STANDARD_CLAIMS: [&str; 5] = ["sub", "exp", "iat", "jti", "typ"];

/// Reserved claim names — caller-supplied custom payloads cannot use
/// these: the framework writes them and verifiers trust them.
pub const RESERVED_CLAIM_NAMES: &[&str] = &[
    "sub",
    "exp",
    "iat",
    "jti",
    "typ",
    "iss",
    "aud",
    CLAIM_TENANT,
    CLAIM_ORG_ID,
    CLAIM_KIND,
    CLAIM_PWF,
    CLAIM_SAT,
    CLAIM_FAM,
    CLAIM_SXP,
];

/// A token's custom payload: an app's, checked against
/// [`RESERVED_CLAIM_NAMES`], or the framework's own, which may use them.
pub(crate) struct CustomClaims(serde_json::Map<String, serde_json::Value>);

impl CustomClaims {
    /// An app's claims; a reserved name is refused.
    pub(crate) fn checked(
        custom: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Self, JwtIssueError> {
        check_reserved(&custom, &[])?;
        Ok(Self(custom))
    }

    /// Claims the framework wrote, or read back from a token it signed.
    pub(crate) fn trusted(custom: serde_json::Map<String, serde_json::Value>) -> Self {
        Self(custom)
    }

    /// Bind to `tenant`: its slug and org id.
    fn for_tenant(mut self, tenant: &crate::core::tenant::TenantSlug) -> Self {
        write_tenant_claims(&mut self.0, tenant);
        self
    }

    /// Carry `from`'s framework claims (tenant binding, session) onto these.
    fn keeping_framework_claims(
        mut self,
        from: &serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        for name in RESERVED_CLAIM_NAMES {
            if let (false, Some(value)) = (STANDARD_CLAIMS.contains(name), from.get(*name)) {
                self.0.insert((*name).to_owned(), value.clone());
            }
        }
        self
    }

    #[cfg(all(test, feature = "sqlite"))]
    pub(crate) fn into_map(self) -> serde_json::Map<String, serde_json::Value> {
        self.0
    }
}

/// The JTI store did not record a revocation: the token stays valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the JTI store did not record the revocation")]
pub struct RevokeFailed;

/// Returned by [`JwtLifecycle::issue_pair_with`] when the custom payload
/// tries to overwrite a reserved framework claim.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JwtIssueError {
    #[error("reserved claim `{0}` cannot be set in custom payload")]
    ReservedClaim(String),
    /// The user was never saved, so it has no id to put in `sub`.
    #[error(transparent)]
    Unsaved(#[from] crate::sql::UnsavedRow),
}

/// Default access token TTL — 15 minutes.
pub const DEFAULT_ACCESS_TTL_SECS: i64 = 900;
/// Default refresh token TTL — 7 days.
pub const DEFAULT_REFRESH_TTL_SECS: i64 = 7 * 24 * 3600;

/// JWT manager with access + refresh tokens and a pluggable JTI
/// revocation store. By default revocations go to the registry database
/// of the tenant context a framework router serves it under; see
/// [`Self::with_jti_store`].
pub struct JwtLifecycle {
    secret: SigningKey,
    pub access_ttl_secs: i64,
    pub refresh_ttl_secs: i64,
    revocations: Revocations,
    identity: crate::auth::jwt::TokenIdentity,
}

/// Where a lifecycle's or `JwtBackend`'s spent token ids live.
pub(crate) enum Revocations {
    /// The registry of the first request's tenant context; every token is
    /// refused until a request binds it.
    Registry(std::sync::OnceLock<Arc<dyn JtiStore>>, Holder),
    /// Set with [`JwtLifecycle::with_jti_store`].
    Given(Arc<dyn JtiStore>),
}

/// Which side holds a [`Revocations`]: the one that revokes or the one that checks.
#[derive(Clone, Copy)]
pub(crate) enum Holder {
    Lifecycle = 0,
    Backend = 1,
}

impl Holder {
    fn entry_point(self) -> &'static str {
        match self {
            Self::Lifecycle => "JwtLifecycle::with_jti_store",
            Self::Backend => "JwtBackend::with_jti_store",
        }
    }
}

/// Set once a side is given its own store, so the other side's default can warn.
static GIVEN: [std::sync::atomic::AtomicBool; 2] = [
    std::sync::atomic::AtomicBool::new(false),
    std::sync::atomic::AtomicBool::new(false),
];

impl Revocations {
    /// The registry default, unbound until a request binds it.
    pub(crate) fn registry(holder: Holder) -> Self {
        Self::Registry(std::sync::OnceLock::new(), holder)
    }

    /// A store set by the app for `holder`'s side.
    pub(crate) fn given(store: Arc<dyn JtiStore>, holder: Holder) -> Self {
        crate::auth::jti_store::require_shared_store(store.as_ref(), holder.entry_point());
        GIVEN[holder as usize].store(true, std::sync::atomic::Ordering::Relaxed);
        Self::Given(store)
    }

    /// Bind the default store to `registry`. The first binding wins; a
    /// given store is kept.
    pub(crate) fn bind_registry(&self, registry: &crate::sql::Pool) {
        if let Self::Registry(cell, _) = self {
            if self.is_split() {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    tracing::warn!(
                        target: "rustango::tenancy",
                        "a JwtLifecycle or JwtBackend has its own JTI store while the other \
                         uses the registry default: revocations written to one are unseen by \
                         the other. Pass the same store to both `with_jti_store`"
                    );
                });
            }
            cell.get_or_init(|| super::used_jti::default_store(registry.clone()));
        }
    }

    /// `true` for a default while the other side was given its own store.
    fn is_split(&self) -> bool {
        let Self::Registry(_, holder) = self else {
            return false;
        };
        let other = match holder {
            Holder::Lifecycle => Holder::Backend,
            Holder::Backend => Holder::Lifecycle,
        };
        GIVEN[other as usize].load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The store; an unbound default refuses every token.
    pub(crate) fn store(&self) -> &dyn JtiStore {
        self.bound().unwrap_or(&Unbound)
    }

    /// The store a write can land in; `None` while the default is unbound.
    pub(crate) fn bound(&self) -> Option<&dyn JtiStore> {
        match self {
            Self::Given(store) => Some(&**store),
            Self::Registry(cell, _) => cell.get().map(|store| &**store),
        }
    }
}

/// The store of a lifecycle no request has bound: refuses every token.
struct Unbound;

impl Unbound {
    fn refuse<'a>() -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::error!(
                target: "rustango::tenancy",
                "JWT revocation store used outside a tenant request is unbound; \
                 refusing tokens. Call `with_jti_store`"
            );
        });
        Box::pin(std::future::ready(Err(JtiStoreError::new(
            "JWT revocation store is unbound",
        ))))
    }
}

impl JtiStore for Unbound {
    fn is_used<'a>(&'a self, _: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Self::refuse()
    }

    fn mark_used<'a>(&'a self, _: &'a str, _: i64) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Self::refuse()
    }
}

/// The HMAC key: given, or resolved on the first token so building a
/// router reads no secret (and warns about none) on a verb that never serves.
enum SigningKey {
    Ready(crate::auth::signed_cookie::SessionSecret),
    #[cfg(feature = "mcp")]
    Lazy(std::sync::OnceLock<Vec<u8>>, fn() -> Vec<u8>),
}

impl SigningKey {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Ready(k) => k.key(),
            #[cfg(feature = "mcp")]
            Self::Lazy(cell, load) => cell.get_or_init(|| {
                let key = load();
                assert!(
                    key.len() >= 32,
                    "JwtLifecycle signing key is too short; need >= 32 bytes"
                );
                key
            }),
        }
    }
}

impl JwtLifecycle {
    /// [`Self::new`] with the key read by `load` on first use.
    #[cfg(feature = "mcp")]
    pub(crate) fn lazy(load: fn() -> Vec<u8>) -> Self {
        Self {
            secret: SigningKey::Lazy(std::sync::OnceLock::new(), load),
            access_ttl_secs: DEFAULT_ACCESS_TTL_SECS,
            refresh_ttl_secs: DEFAULT_REFRESH_TTL_SECS,
            revocations: Revocations::registry(Holder::Lifecycle),
            identity: crate::auth::jwt::TokenIdentity::default(),
        }
    }

    /// Build a new lifecycle with default TTLs (15 min access / 7 day
    /// refresh) on a validated key: `SessionSecret::try_from(bytes)`
    /// refuses one under 32 bytes, which would let anyone mint tokens.
    #[must_use]
    pub fn new(secret: crate::auth::signed_cookie::SessionSecret) -> Self {
        Self {
            secret: SigningKey::Ready(secret),
            access_ttl_secs: DEFAULT_ACCESS_TTL_SECS,
            refresh_ttl_secs: DEFAULT_REFRESH_TTL_SECS,
            revocations: Revocations::registry(Holder::Lifecycle),
            identity: crate::auth::jwt::TokenIdentity::default(),
        }
    }

    /// Swap the JTI store.
    ///
    /// The default is a [`DbJtiStore`](crate::tenancy::DbJtiStore) on the
    /// registry of the tenant context `auth_routes` or the MCP router
    /// serves this lifecycle under, bound on its first request; until then
    /// every token is refused and every revoke fails. The first binding is
    /// kept for the lifecycle's life, so it serves one registry: an app with
    /// several registries passes a store here. Used anywhere else, pass one too:
    /// [`InMemoryJtiStore`](crate::auth::jti_store::InMemoryJtiStore) only for a
    /// single process, as a revocation there is unseen by other replicas.
    #[must_use]
    pub fn with_jti_store(mut self, store: Arc<dyn JtiStore>) -> Self {
        self.revocations = Revocations::given(store, Holder::Lifecycle);
        self
    }

    /// [`Self::new`] with an in-memory store, for unit tests.
    #[cfg(test)]
    pub(crate) fn for_test(secret: Vec<u8>) -> Self {
        Self::new(crate::auth::signed_cookie::SessionSecret::from_bytes(
            secret,
        ))
        .with_jti_store(Arc::new(crate::auth::jti_store::InMemoryJtiStore::new()))
    }

    /// Bind the default store to `registry`. The first binding wins; a
    /// store set with [`Self::with_jti_store`] is kept.
    pub(crate) fn bind_registry(&self, registry: &crate::sql::Pool) {
        self.revocations.bind_registry(registry);
    }

    /// `true` when revocations live in this process only.
    #[must_use]
    pub fn jti_store_is_process_local(&self) -> bool {
        self.jti_store().is_process_local()
    }

    /// Put `iss` in every token and refuse a token without it.
    #[must_use]
    pub fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.identity.set_issuer(issuer);
        self
    }

    /// Put `aud` in every token and refuse a token not for it.
    #[must_use]
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.identity.set_audience(audience);
        self
    }

    /// Override the access token TTL (in seconds).
    #[must_use]
    pub fn with_access_ttl(mut self, secs: i64) -> Self {
        self.access_ttl_secs = secs;
        self
    }

    /// Override the refresh token TTL (in seconds).
    #[must_use]
    pub fn with_refresh_ttl(mut self, secs: i64) -> Self {
        self.refresh_ttl_secs = secs;
        self
    }

    /// Issue an access+refresh pair for `user_id` with no custom claims.
    pub fn issue_pair(&self, user_id: crate::core::UserId) -> JwtTokenPair {
        // Safe to unwrap — empty custom payload can't trigger ReservedClaim.
        self.issue_pair_with(user_id, serde_json::Map::new())
            .expect("empty custom map cannot trigger ReservedClaim")
    }

    /// Issue an access+refresh pair with a custom claim payload embedded
    /// in both tokens. Useful for putting `roles`, `scope`, `email`, etc.
    /// directly in the JWT so verification doesn't need a DB lookup.
    ///
    /// # Errors
    /// [`JwtIssueError::ReservedClaim`] if `custom` uses a name in
    /// [`RESERVED_CLAIM_NAMES`]; bind a tenant with [`Self::issue_pair_for_tenant`].
    ///
    /// # Example
    ///
    /// ```ignore
    /// use serde_json::json;
    /// let pair = jwt.issue_pair_with(user_id, json!({
    ///     "roles": ["admin", "editor"],
    ///     "plan": "pro",
    /// }).as_object().unwrap().clone())?;
    /// ```
    pub fn issue_pair_with(
        &self,
        user_id: crate::core::UserId,
        custom: serde_json::Map<String, serde_json::Value>,
    ) -> Result<JwtTokenPair, JwtIssueError> {
        Ok(self.issue_pair_claims(user_id.get(), &CustomClaims::checked(custom)?))
    }

    /// [`Self::issue_pair_with`] bound to `tenant`'s slug and org id, as
    /// `JwtBackend` and `JwtAuth` require on a tenant route.
    ///
    /// # Errors
    /// [`JwtIssueError::ReservedClaim`] as [`Self::issue_pair_with`].
    pub fn issue_pair_for_tenant(
        &self,
        user_id: crate::core::UserId,
        tenant: &crate::core::tenant::TenantSlug,
        custom: serde_json::Map<String, serde_json::Value>,
    ) -> Result<JwtTokenPair, JwtIssueError> {
        let claims = CustomClaims::checked(custom)?.for_tenant(tenant);
        Ok(self.issue_pair_claims(user_id.get(), &claims))
    }

    /// [`Self::issue_pair_with`] for `user`. `iat` lands after its last
    /// logout-all, so `JwtBackend` accepts a pair minted in that second.
    ///
    /// # Errors
    /// [`JwtIssueError::ReservedClaim`] as [`Self::issue_pair_with`];
    /// [`JwtIssueError::Unsaved`] for a user never saved.
    pub fn issue_pair_for_user(
        &self,
        user: &crate::auth::User,
        custom: serde_json::Map<String, serde_json::Value>,
    ) -> Result<JwtTokenPair, JwtIssueError> {
        self.issue_pair_user(user, &CustomClaims::checked(custom)?)
    }

    /// [`Self::issue_pair_for_tenant`] for `user`, as [`Self::issue_pair_for_user`].
    ///
    /// # Errors
    /// As [`Self::issue_pair_for_user`].
    pub fn issue_pair_for_tenant_user(
        &self,
        user: &crate::auth::User,
        tenant: &crate::core::tenant::TenantSlug,
        custom: serde_json::Map<String, serde_json::Value>,
    ) -> Result<JwtTokenPair, JwtIssueError> {
        self.issue_pair_user(user, &CustomClaims::checked(custom)?.for_tenant(tenant))
    }

    fn issue_pair_user(
        &self,
        user: &crate::auth::User,
        custom: &CustomClaims,
    ) -> Result<JwtTokenPair, JwtIssueError> {
        let iat = crate::auth::signed_cookie::issued_at(user.sessions_revoked_at);
        Ok(self.issue_pair_at(user.id.require()?, iat, custom))
    }

    /// A pair for subject `sub` carrying `custom` as given.
    pub(crate) fn issue_pair_claims(&self, sub: i64, custom: &CustomClaims) -> JwtTokenPair {
        self.issue_pair_at(sub, chrono::Utc::now().timestamp(), custom)
    }

    /// The pair that replaces a redeemed refresh token. It keeps the login's
    /// `iat`, so logout-all and a password change still end the chain.
    fn reissue(&self, redeemed: &JwtClaims, custom: &CustomClaims) -> JwtTokenPair {
        self.issue_pair_at(redeemed.sub, redeemed.iat, custom)
    }

    fn issue_pair_at(&self, sub: i64, iat: i64, custom: &CustomClaims) -> JwtTokenPair {
        JwtTokenPair {
            access: self.issue_token_inner(
                sub,
                TokenType::Access,
                self.access_ttl_secs,
                iat,
                custom,
            ),
            refresh: self.issue_token_inner(
                sub,
                TokenType::Refresh,
                self.refresh_ttl_secs,
                iat,
                custom,
            ),
        }
    }

    /// Issue a single access token with custom claims. Useful for
    /// short-lived API tokens where the refresh side isn't needed.
    ///
    /// # Errors
    /// [`JwtIssueError::ReservedClaim`] if `custom` overlaps reserved names.
    pub fn issue_access_with(
        &self,
        user_id: crate::core::UserId,
        custom: serde_json::Map<String, serde_json::Value>,
    ) -> Result<String, JwtIssueError> {
        Ok(self.issue_access_claims(user_id.get(), &CustomClaims::checked(custom)?))
    }

    /// [`Self::issue_access_with`] bound to `tenant`'s slug and org id.
    ///
    /// # Errors
    /// [`JwtIssueError::ReservedClaim`] if `custom` overlaps reserved names.
    pub fn issue_access_for_tenant(
        &self,
        user_id: crate::core::UserId,
        tenant: &crate::core::tenant::TenantSlug,
        custom: serde_json::Map<String, serde_json::Value>,
    ) -> Result<String, JwtIssueError> {
        let claims = CustomClaims::checked(custom)?.for_tenant(tenant);
        Ok(self.issue_access_claims(user_id.get(), &claims))
    }

    /// An access token for subject `sub` carrying `custom` as given.
    pub(crate) fn issue_access_claims(&self, sub: i64, custom: &CustomClaims) -> String {
        let now = chrono::Utc::now().timestamp();
        self.issue_token_inner(sub, TokenType::Access, self.access_ttl_secs, now, custom)
    }

    /// Verify an access token. Returns the claims on success, `None` if
    /// invalid, expired, blacklisted, or wrong type.
    ///
    /// Async since v0.52 — the revocation check consults the
    /// [`crate::auth::jti_store::JtiStore`], which may be a durable backend (#1191).
    #[must_use]
    pub async fn verify_access(&self, token: &str) -> Option<JwtClaims> {
        refused_on_store_error(self.check_access(token).await)
    }

    /// [`Self::verify_access`] that tells a store failure from a bad token:
    /// the first is a `503`, since a `401` makes a client drop a good token.
    pub(crate) async fn check_access(
        &self,
        token: &str,
    ) -> Result<Option<JwtClaims>, JtiStoreError> {
        let claims = self.verify_token(token).await?;
        Ok(claims.filter(|c| c.typ == TokenType::Access))
    }

    /// Verify a refresh token. Returns the claims on success, `None` if
    /// invalid, expired, blacklisted, or wrong type.
    ///
    /// Async since v0.52 — see [`Self::verify_access`].
    #[must_use]
    pub async fn verify_refresh(&self, token: &str) -> Option<JwtClaims> {
        let claims = refused_on_store_error(self.verify_token(token).await)?;
        (claims.typ == TokenType::Refresh).then_some(claims)
    }

    /// Exchange a refresh token for a new access+refresh pair (sliding
    /// expiry). The old refresh token's JTI is blacklisted to prevent reuse.
    ///
    /// **Custom claims (scope, roles, tenant, etc.) are preserved** —
    /// the new pair carries the exact same custom payload as the refresh
    /// token. This means `roles` granted at login persist across refresh
    /// boundaries; if you need to re-evaluate them on every refresh, call
    /// [`Self::refresh_with`] instead and supply fresh claims.
    ///
    /// Returns `None` if the refresh token is invalid, expired, or already
    /// blacklisted. A refresh token is single use: of two refreshes of
    /// one token, even concurrent ones, the second returns `None`.
    pub async fn refresh(&self, refresh_token: &str) -> Option<JwtTokenPair> {
        // Rotate: redeem the old refresh, issue a new pair carrying the
        // same custom payload (preserves `scope` / `roles` / `tenant`).
        let mut claims = refused_on_store_error(self.redeem_refresh(refresh_token).await)?;
        // Signed here, so whatever it carries was checked or framework-written.
        let custom = CustomClaims::trusted(std::mem::take(&mut claims.custom));
        Some(self.reissue(&claims, &custom))
    }

    /// Like [`Self::refresh`] but lets the caller substitute a fresh
    /// custom payload — useful when permissions may have changed since
    /// the refresh token was issued (e.g. role revoked, scope downgraded).
    /// The framework's claims (tenant binding, session) carry over.
    ///
    /// The old refresh token is single use here too: a second refresh
    /// of it returns `Ok(None)`.
    ///
    /// # Errors
    /// [`JwtIssueError::ReservedClaim`] if `new_custom` overlaps reserved names.
    /// Returns `Ok(None)` if the refresh token is invalid / expired / blacklisted.
    pub async fn refresh_with(
        &self,
        refresh_token: &str,
        new_custom: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Option<JwtTokenPair>, JwtIssueError> {
        // Checked before the old token is redeemed, so a refusal keeps it.
        let custom = CustomClaims::checked(new_custom)?;
        let Some(claims) = refused_on_store_error(self.redeem_refresh(refresh_token).await) else {
            return Ok(None);
        };
        let custom = custom.keeping_framework_claims(&claims.custom);
        Ok(Some(self.reissue(&claims, &custom)))
    }

    /// [`Self::refresh_with`] for claims the framework built; `Ok(None)` for
    /// a token already redeemed, a store error kept apart.
    pub(crate) async fn refresh_with_claims(
        &self,
        refresh_token: &str,
        custom: &CustomClaims,
    ) -> Result<Option<JwtTokenPair>, JtiStoreError> {
        let claims = self.redeem_refresh(refresh_token).await?;
        Ok(claims.map(|c| self.reissue(&c, custom)))
    }

    /// Revoke a token by adding its JTI to the blacklist. Subsequent
    /// `verify_*` calls for this token will return `None` until the
    /// token's natural expiry passes.
    ///
    /// `false` when `token` is not signed here or the store did not record
    /// it; [`Self::try_revoke`] tells the two apart.
    pub async fn revoke(&self, token: &str) -> bool {
        matches!(self.try_revoke(token).await, Ok(true))
    }

    /// [`Self::revoke`]: `Ok(false)` for a token not signed here.
    ///
    /// # Errors
    /// [`RevokeFailed`] when the JTI store did not record the revocation.
    pub async fn try_revoke(&self, token: &str) -> Result<bool, RevokeFailed> {
        let Some(claims) = self.decode_signed(token) else {
            return Ok(false);
        };
        self.record_revoked(&claims.jti, claims.exp).await?;
        Ok(true)
    }

    /// The one write of a revocation: `false` from `mark_used` is "already
    /// there", so the key must read back; a store error fails. An `exp`
    /// already past needs no entry: the token is dead,
    /// and a TTL store refuses a TTL of zero or less. An unbound default
    /// stores nothing, so it fails.
    async fn record_revoked(&self, key: &str, exp: i64) -> Result<(), RevokeFailed> {
        if exp <= chrono::Utc::now().timestamp() {
            return Ok(());
        }
        let Some(store) = self.revocations.bound() else {
            tracing::error!(
                target: "rustango::tenancy",
                "JWT revocation store is unbound outside a tenant request; nothing \
                 was revoked. Call `with_jti_store`"
            );
            return Err(RevokeFailed);
        };
        let recorded = match store.mark_used(key, exp).await {
            Ok(true) => true,
            Ok(false) => or_closed(store.is_used(key).await, false),
            Err(e) => {
                tracing::error!(target: "rustango::tenancy", error = %e, "could not record a revocation");
                false
            }
        };
        if recorded {
            Ok(())
        } else {
            Err(RevokeFailed)
        }
    }

    /// Approximate number of currently blacklisted JTIs (for tests
    /// / monitoring). Stores that don't cheaply expose a count
    /// (e.g. a Redis-backed [`JtiStore`]) return 0. v0.48.
    #[must_use]
    pub async fn blacklist_size(&self) -> usize {
        self.jti_store().approx_size().await.unwrap_or(0)
    }

    // ------------------------------------------------------------------ internals

    /// Build + sign a token with the given reserved claims and an optional
    /// custom payload merged in.
    fn issue_token_inner(
        &self,
        sub: i64,
        typ: TokenType,
        ttl_secs: i64,
        iat: i64,
        custom: &CustomClaims,
    ) -> String {
        let now = chrono::Utc::now().timestamp();
        let jti = random_jti();
        // Custom claims first — the standard claims set below CANNOT be overridden.
        let mut payload = custom.0.clone();
        payload.insert("sub".into(), serde_json::Value::from(sub));
        let session_end = payload.get(CLAIM_SXP).and_then(serde_json::Value::as_i64);
        let exp = session_end.map_or(now + ttl_secs, |end| end.min(now + ttl_secs));
        payload.insert("exp".into(), serde_json::Value::from(exp));
        payload.insert("iat".into(), serde_json::Value::from(iat));
        payload.insert("jti".into(), serde_json::Value::String(jti));
        payload.insert("typ".into(), typ.as_str().into());
        self.identity.stamp(&mut payload);

        // The one HS256 codec; the key length is asserted at construction.
        crate::auth::jwt::encode(
            &crate::auth::jwt::Claims::from_map(payload),
            self.secret.bytes(),
        )
        .expect("JwtLifecycle signing key is >= 32 bytes")
    }

    async fn verify_token(&self, token: &str) -> Result<Option<JwtClaims>, JtiStoreError> {
        let Some(claims) = self.decode_unexpired(token) else {
            return Ok(None);
        };
        Ok((!self.is_blacklisted(&claims.jti).await?).then_some(claims))
    }

    /// Single-use redemption of a refresh token: `mark_used` is the one
    /// atomic check, so of two concurrent redemptions only one wins. A
    /// store error is not "already redeemed": the token may still be good.
    async fn redeem_refresh(&self, token: &str) -> Result<Option<JwtClaims>, JtiStoreError> {
        let Some(claims) = self.decode_refresh(token) else {
            return Ok(None);
        };
        let won = self.jti_store().mark_used(&claims.jti, claims.exp).await?;
        Ok(won.then_some(claims))
    }

    /// A refresh token's claims by signature, expiry and `typ`, ignoring
    /// revocation, so a replayed token can be told from a forged one (#1854).
    pub(crate) fn decode_refresh(&self, token: &str) -> Option<JwtClaims> {
        self.decode_unexpired(token)
            .filter(|c| c.typ == TokenType::Refresh)
    }

    /// An access token's claims by signature, expiry and `typ`, with no
    /// store lookup: the caller checks revocation with [`revoked_in`].
    pub(crate) fn decode_access(&self, token: &str) -> Option<JwtClaims> {
        self.decode_unexpired(token)
            .filter(|c| c.typ == TokenType::Access)
    }

    /// Mark a refresh-token family dead until `exp` (#1854). Only as
    /// strong as the JTI store: a process-local one forgets on restart.
    pub(crate) async fn revoke_family(&self, fam: &str, exp: i64) -> Result<(), RevokeFailed> {
        let r = self.record_revoked(&family_key(fam), exp).await;
        if r.is_err() {
            tracing::warn!(
                target: "rustango::tenancy",
                "JTI store did not record a refresh-family revocation; the chain stays live"
            );
        }
        r
    }

    /// Record a refresh attempt on a token not yet redeemed, in a
    /// `grace`-second time bucket (#1854).
    pub(crate) async fn note_refresh_attempt(&self, jti: &str, grace: i64) {
        if grace <= 0 || or_closed(self.jti_store().is_used(jti).await, true) {
            return;
        }
        let now = chrono::Utc::now().timestamp();
        let key = grace_key(jti, now / grace);
        let _ = self.jti_store().mark_used(&key, now + 2 * grace).await;
    }

    /// `true` when a refresh of `jti` began while it was still unredeemed,
    /// within the last `grace` to `2 × grace` seconds: a retry, not a theft.
    pub(crate) async fn recently_attempted(&self, jti: &str, grace: i64) -> bool {
        if grace <= 0 {
            return false;
        }
        let bucket = chrono::Utc::now().timestamp() / grace;
        // A store error reads as a retry: an outage never ends the chain.
        let keys = [grace_key(jti, bucket), grace_key(jti, bucket - 1)];
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        or_closed(self.jti_store().any_used(&keys).await, true)
    }

    /// The store revocations and refresh families live in.
    pub(crate) fn jti_store(&self) -> &dyn JtiStore {
        self.revocations.store()
    }

    /// Signature and expiry, no store lookup. Expiry comes first, so an
    /// expired token never costs a round trip to a durable backend.
    fn decode_unexpired(&self, token: &str) -> Option<JwtClaims> {
        let claims = self.decode_signed(token)?;
        (crate::core::clock::unix_now_for_expiry() < claims.exp).then_some(claims)
    }

    /// Decode + verify signature only — does NOT check expiry or blacklist.
    /// Used for `revoke` so we can blacklist even an already-expired token's
    /// JTI, and at logout to end its family (#2419).
    pub(crate) fn decode_signed(&self, token: &str) -> Option<JwtClaims> {
        // Three segments only: the older two-part shape is gone.
        let mut payload = self
            .identity
            .verify(token, self.secret.bytes())
            .ok()?
            .into_map();

        // Extract reserved claims first
        let sub = payload.get("sub")?.as_i64()?;
        let exp = payload.get("exp")?.as_i64()?;
        // No `iat`, no tie to a session: logout-all could not end it.
        let iat = payload.get("iat")?.as_i64()?;
        let jti = payload.get("jti")?.as_str()?.to_owned();
        let typ = TokenType::parse(payload.get("typ")?.as_str()?)?;

        // Whatever's left is the custom payload, framework claims included.
        for standard in STANDARD_CLAIMS {
            payload.remove(standard);
        }

        Some(JwtClaims {
            sub,
            exp,
            iat,
            jti,
            typ,
            custom: payload,
        })
    }

    pub(crate) async fn is_blacklisted(&self, jti: &str) -> Result<bool, JtiStoreError> {
        // v0.48 — `JtiStore::is_used` doesn't filter by the entry's
        // expiry the way the pre-v0.48 in-line map did. That's a
        // tighter behaviour (a revoked-but-not-yet-pruned JTI stays
        // unusable for slightly longer), and harmless: the token
        // verify path rejects expired tokens before this check is
        // ever consulted.
        self.jti_store().is_used(jti).await
    }
}

/// `true` when refresh family `fam` was revoked in `store` (#1854).
pub(crate) async fn family_revoked_in(
    store: &dyn JtiStore,
    fam: &str,
) -> Result<bool, JtiStoreError> {
    store.is_used(&family_key(fam)).await
}

/// `true` when token `jti` or refresh family `fam` was revoked in `store`,
/// in one lookup.
pub(crate) async fn revoked_in(
    store: &dyn JtiStore,
    jti: Option<&str>,
    fam: Option<&str>,
) -> Result<bool, JtiStoreError> {
    let fam = fam.map(family_key);
    let keys: Vec<&str> = jti.into_iter().chain(fam.as_deref()).collect();
    if keys.is_empty() {
        return Ok(false);
    }
    store.any_used(&keys).await
}

/// The public API refuses on a store error, logged.
fn refused_on_store_error(r: Result<Option<JwtClaims>, JtiStoreError>) -> Option<JwtClaims> {
    r.unwrap_or_else(|e| {
        tracing::error!(target: "rustango::jti_store", error = %e, "refusing the token");
        None
    })
}

/// `:` never occurs in a base64url JTI, so the two key spaces cannot meet.
fn family_key(fam: &str) -> String {
    format!("fam:{fam}")
}

/// Bucketed, so the window holds even where `is_used` ignores expiry.
fn grace_key(jti: &str, bucket: i64) -> String {
    format!("grace:{jti}:{bucket}")
}

pub(crate) fn random_jti() -> String {
    // v0.42 — OsRng (OS CSPRNG) for JWT identifier material. A
    // predictable JTI lets an attacker pre-mint blacklist entries
    // and bypass token revocation.
    use rand::{rngs::OsRng, RngCore};
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Reject custom payloads that set a reserved claim name other than `owned`,
/// the names the caller writes itself.
pub(crate) fn check_reserved(
    custom: &serde_json::Map<String, serde_json::Value>,
    owned: &[&str],
) -> Result<(), JwtIssueError> {
    for reserved in RESERVED_CLAIM_NAMES.iter().filter(|n| !owned.contains(n)) {
        if custom.contains_key(*reserved) {
            return Err(JwtIssueError::ReservedClaim((*reserved).to_owned()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uid(id: i64) -> crate::core::UserId {
        crate::core::UserId::new(id)
    }

    /// The prod refusal sits where the store is taken, so both `with_jti_store` are covered.
    #[test]
    fn prod_refuses_a_process_local_store_given_to_either_side() {
        use crate::auth::jti_store::InMemoryJtiStore;
        let mut env = crate::error::test_env::lock();
        env.set("RUSTANGO_ENV", "prod");
        let local = || -> Arc<dyn JtiStore> { Arc::new(InMemoryJtiStore::new()) };
        let lifecycle = std::panic::catch_unwind(|| {
            JwtLifecycle::new(key(vec![7; 32])).with_jti_store(local())
        });
        assert!(lifecycle.is_err(), "JwtLifecycle::with_jti_store");
        let backend = std::panic::catch_unwind(|| {
            crate::tenancy::auth_backends::JwtBackend::new(key(vec![7; 32])).with_jti_store(local())
        });
        assert!(backend.is_err(), "JwtBackend::with_jti_store");
        env.set("RUSTANGO_ENV", "dev");
        let _ = JwtLifecycle::new(key(vec![7; 32])).with_jti_store(local());
    }

    fn key(bytes: Vec<u8>) -> crate::auth::signed_cookie::SessionSecret {
        crate::auth::signed_cookie::SessionSecret::try_from(bytes).unwrap()
    }

    /// 32 bytes, because that is the floor `new` enforces.
    ///
    /// This helper signed with an 11-byte `b"test-secret"` — a key the
    /// framework's own verifier-side constructors have refused since
    /// audit N5. The module's tests were the reason nobody noticed the
    /// issuing path had no floor: they exercised it exclusively with a
    /// key it should never have accepted.
    fn jwt() -> JwtLifecycle {
        JwtLifecycle::for_test(b"test-secret-at-least-32-bytes-ok!".to_vec())
    }

    /// No store given: revocations go to the registry, never this process.
    #[test]
    fn the_default_store_is_not_process_local() {
        assert!(!JwtLifecycle::new(key(vec![7u8; 32])).jti_store_is_process_local());
    }

    /// Before a request binds the registry, every token is refused.
    #[tokio::test]
    async fn an_unbound_lifecycle_refuses_tokens() {
        let j = JwtLifecycle::new(key(vec![7u8; 32]));
        let pair = j.issue_pair(uid(1));
        assert!(j.verify_access(&pair.access).await.is_none());
        assert!(j.refresh(&pair.refresh).await.is_none());
    }

    /// A store given to one side only makes the other side's default warn.
    #[test]
    fn a_store_on_one_side_only_is_flagged() {
        let given = || Arc::new(crate::auth::jti_store::InMemoryJtiStore::new());
        let _lifecycle = Revocations::given(given(), Holder::Lifecycle);
        assert!(Revocations::registry(Holder::Backend).is_split());
        let _backend = Revocations::given(given(), Holder::Backend);
        assert!(Revocations::registry(Holder::Lifecycle).is_split());
        assert!(!Revocations::given(given(), Holder::Lifecycle).is_split());
    }

    /// An unbound default stores nothing, so a revoke there must not report success.
    #[tokio::test]
    async fn an_unbound_lifecycle_fails_to_revoke() {
        let j = JwtLifecycle::new(key(vec![7u8; 32]));
        let pair = j.issue_pair(uid(1));
        assert_eq!(j.try_revoke(&pair.access).await, Err(RevokeFailed));
        assert!(!j.revoke(&pair.access).await);
        let fam = j.decode_refresh(&pair.refresh).expect("refresh decodes");
        assert_eq!(j.revoke_family(&fam.jti, fam.exp).await, Err(RevokeFailed));
    }

    #[test]
    fn token_pair_debug_hides_the_tokens() {
        let pair = jwt().issue_pair(uid(42));
        let s = format!("{pair:?}");
        assert!(
            !s.contains(&pair.access) && !s.contains(&pair.refresh),
            "{s}"
        );
    }

    #[tokio::test]
    async fn issue_and_verify_access() {
        let j = jwt();
        let pair = j.issue_pair(uid(42));
        let claims = j
            .verify_access(&pair.access)
            .await
            .expect("access verifies");
        assert_eq!(claims.sub, 42);
        assert_eq!(claims.typ, TokenType::Access);
        assert!(!claims.jti.is_empty());
    }

    #[tokio::test]
    async fn issue_and_verify_refresh() {
        let j = jwt();
        let pair = j.issue_pair(uid(42));
        let claims = j
            .verify_refresh(&pair.refresh)
            .await
            .expect("refresh verifies");
        assert_eq!(claims.sub, 42);
        assert_eq!(claims.typ, TokenType::Refresh);
    }

    #[tokio::test]
    async fn access_token_rejected_as_refresh() {
        let j = jwt();
        let pair = j.issue_pair(uid(1));
        assert!(j.verify_refresh(&pair.access).await.is_none());
    }

    #[tokio::test]
    async fn refresh_token_rejected_as_access() {
        let j = jwt();
        let pair = j.issue_pair(uid(1));
        assert!(j.verify_access(&pair.refresh).await.is_none());
    }

    #[tokio::test]
    async fn refresh_returns_new_pair() {
        let j = jwt();
        let pair = j.issue_pair(uid(7));
        let new_pair = j.refresh(&pair.refresh).await.expect("refresh succeeds");
        assert_ne!(pair.access, new_pair.access);
        assert_ne!(pair.refresh, new_pair.refresh);

        let claims = j.verify_access(&new_pair.access).await.unwrap();
        assert_eq!(claims.sub, 7);
    }

    #[tokio::test]
    async fn refresh_blacklists_old_refresh_token() {
        let j = jwt();
        let pair = j.issue_pair(uid(7));
        let _new = j.refresh(&pair.refresh).await.unwrap();
        // The old refresh token can no longer be used.
        assert!(j.refresh(&pair.refresh).await.is_none());
        assert!(j.verify_refresh(&pair.refresh).await.is_none());
    }

    /// A store whose calls yield, like a database. The in-memory store
    /// never yields, which hides the check-then-mark race.
    struct YieldingStore(std::sync::Mutex<std::collections::HashSet<String>>);
    impl JtiStore for YieldingStore {
        fn is_used<'a>(
            &'a self,
            jti: &'a str,
        ) -> crate::auth::jti_store::JtiFuture<'a, Result<bool, JtiStoreError>> {
            Box::pin(async move {
                tokio::task::yield_now().await;
                Ok(self.0.lock().unwrap().contains(jti))
            })
        }
        fn mark_used<'a>(
            &'a self,
            jti: &'a str,
            _: i64,
        ) -> crate::auth::jti_store::JtiFuture<'a, Result<bool, JtiStoreError>> {
            Box::pin(async move {
                tokio::task::yield_now().await;
                Ok(self.0.lock().unwrap().insert(jti.to_owned()))
            })
        }
    }

    #[tokio::test]
    async fn concurrent_refreshes_of_one_token_yield_one_pair() {
        let j = jwt().with_jti_store(Arc::new(YieldingStore(Default::default())));
        let pair = j.issue_pair(uid(7));
        let (a, b) = tokio::join!(j.refresh(&pair.refresh), j.refresh(&pair.refresh));
        assert!(a.is_some() ^ b.is_some(), "a refresh token redeemed twice");
        let pair = j.issue_pair(uid(7));
        let (a, b) = tokio::join!(
            j.refresh_with(&pair.refresh, serde_json::Map::new()),
            j.refresh_with(&pair.refresh, serde_json::Map::new()),
        );
        assert!(
            a.unwrap().is_some() ^ b.unwrap().is_some(),
            "refresh_with redeemed twice"
        );
    }

    #[tokio::test]
    async fn revoked_refresh_token_cannot_be_redeemed() {
        let j = jwt();
        let pair = j.issue_pair(uid(7));
        assert!(j.revoke(&pair.refresh).await);
        assert!(j.refresh(&pair.refresh).await.is_none());
        assert!(
            j.refresh(&pair.access).await.is_none(),
            "an access token is not a refresh token"
        );
    }

    #[tokio::test]
    async fn revoke_invalidates_access_token() {
        let j = jwt();
        let pair = j.issue_pair(uid(1));
        assert!(j.verify_access(&pair.access).await.is_some());
        assert!(j.revoke(&pair.access).await);
        assert!(j.verify_access(&pair.access).await.is_none());
    }

    #[tokio::test]
    async fn revoke_invalid_token_returns_false() {
        let j = jwt();
        assert!(!j.revoke("not-a-valid-token").await);
    }

    #[tokio::test]
    async fn tampered_signature_fails_verification() {
        let j = jwt();
        let pair = j.issue_pair(uid(1));
        let mut bytes = pair.access.into_bytes();
        // Flip a byte in the signature
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        let tampered = String::from_utf8(bytes).unwrap();
        assert!(j.verify_access(&tampered).await.is_none());
    }

    #[tokio::test]
    async fn wrong_secret_fails_verification() {
        let j1 = jwt();
        let j2 = JwtLifecycle::new(key(b"a-different-secret-32-bytes-long!".to_vec()));
        let pair = j1.issue_pair(uid(5));
        assert!(j2.verify_access(&pair.access).await.is_none());
    }

    #[tokio::test]
    async fn unique_jti_per_issuance() {
        let j = jwt();
        let pair1 = j.issue_pair(uid(1));
        let pair2 = j.issue_pair(uid(1));
        let c1 = j.verify_access(&pair1.access).await.unwrap();
        let c2 = j.verify_access(&pair2.access).await.unwrap();
        assert_ne!(c1.jti, c2.jti);
    }

    #[test]
    fn custom_ttls() {
        let j = JwtLifecycle::new(key(b"custom-ttl-secret-32-bytes-long!!".to_vec()))
            .with_access_ttl(60)
            .with_refresh_ttl(3600);
        assert_eq!(j.access_ttl_secs, 60);
        assert_eq!(j.refresh_ttl_secs, 3600);
    }

    // -------------------------------------------------------------- custom payload tests

    fn map(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn issue_pair_with_embeds_custom_claims() {
        let j = jwt();
        let pair = j
            .issue_pair_with(
                uid(42),
                map(serde_json::json!({"roles": ["admin", "editor"], "plan": "pro"})),
            )
            .unwrap();
        let claims = j.verify_access(&pair.access).await.unwrap();
        assert_eq!(claims.sub, 42);
        let roles: Vec<String> = claims.get_custom("roles").unwrap();
        assert_eq!(roles, vec!["admin", "editor"]);
        let plan: String = claims.get_custom("plan").unwrap();
        assert_eq!(plan, "pro");
    }

    #[tokio::test]
    async fn issue_pair_no_custom_returns_empty_custom_map() {
        let j = jwt();
        let pair = j.issue_pair(uid(7));
        let claims = j.verify_access(&pair.access).await.unwrap();
        assert!(claims.custom.is_empty());
        let missing: Option<String> = claims.get_custom("anything");
        assert!(missing.is_none());
    }

    #[test]
    fn issue_pair_with_rejects_reserved_claims() {
        let j = jwt();
        for reserved in RESERVED_CLAIM_NAMES {
            let custom = map(serde_json::json!({ *reserved: "evil" }));
            let r = j.issue_pair_with(uid(1), custom);
            assert!(
                matches!(r, Err(JwtIssueError::ReservedClaim(_))),
                "should reject {reserved}"
            );
        }
    }

    /// Every name a verifier trusts is refused from an app's payload, on every issuing path.
    #[tokio::test]
    async fn claims_a_verifier_trusts_are_reserved() {
        let j = jwt();
        for name in [
            "iat", "iss", "aud", "tenant", "org_id", "kind", "pwf", "sat", "fam",
        ] {
            let custom = || map(serde_json::json!({ name: "x" }));
            let refused = |r: Result<(), JwtIssueError>| matches!(r, Err(JwtIssueError::ReservedClaim(n)) if n == name);
            assert!(
                refused(j.issue_pair_with(uid(1), custom()).map(drop)),
                "{name}"
            );
            assert!(
                refused(j.issue_access_with(uid(1), custom()).map(drop)),
                "{name}"
            );
            let pair = j.issue_pair(uid(1));
            assert!(
                refused(j.refresh_with(&pair.refresh, custom()).await.map(drop)),
                "{name}"
            );
        }
    }

    /// Both tokens carry `iat`, the second they were signed, so logout-all can end them.
    #[test]
    fn issued_tokens_carry_iat() {
        let j = jwt();
        let before = chrono::Utc::now().timestamp();
        let pair = j.issue_pair(uid(1));
        let after = chrono::Utc::now().timestamp();
        for token in [&pair.access, &pair.refresh] {
            let iat = crate::auth::jwt::verify(token, j.secret.bytes())
                .unwrap()
                .into_map()
                .get("iat")
                .and_then(serde_json::Value::as_i64);
            assert!(
                iat.is_some_and(|t| (before..=after).contains(&t)),
                "{iat:?}"
            );
        }
    }

    /// A token signed with no `iat` cannot be tied to a session: refused, refresh included.
    #[tokio::test]
    async fn a_token_without_iat_is_refused() {
        let j = jwt();
        let exp = chrono::Utc::now().timestamp() + 600;
        let sign = |typ: &str| {
            let payload = map(serde_json::json!({
                "sub": 7, "exp": exp, "jti": random_jti(), "typ": typ,
            }));
            crate::auth::jwt::encode(
                &crate::auth::jwt::Claims::from_map(payload),
                j.secret.bytes(),
            )
            .unwrap()
        };
        assert!(j.verify_access(&sign("access")).await.is_none());
        assert!(j.verify_refresh(&sign("refresh")).await.is_none());
        assert!(j.refresh(&sign("refresh")).await.is_none());
    }

    #[tokio::test]
    async fn refresh_preserves_custom_claims() {
        let j = jwt();
        let pair = j
            .issue_pair_with(
                uid(7),
                map(serde_json::json!({"scope": "read:posts write:posts"})),
            )
            .unwrap();
        let new_pair = j.refresh(&pair.refresh).await.unwrap();

        let new_access_claims = j.verify_access(&new_pair.access).await.unwrap();
        let new_refresh_claims = j.verify_refresh(&new_pair.refresh).await.unwrap();

        assert_eq!(new_access_claims.sub, 7);
        let scope: String = new_access_claims.get_custom("scope").unwrap();
        assert_eq!(scope, "read:posts write:posts");

        // Refresh side carries the same payload
        let scope_r: String = new_refresh_claims.get_custom("scope").unwrap();
        assert_eq!(scope_r, "read:posts write:posts");
    }

    #[tokio::test]
    async fn refresh_with_substitutes_new_custom_claims() {
        let j = jwt();
        let pair = j
            .issue_pair_with(uid(7), map(serde_json::json!({"roles": ["admin"]})))
            .unwrap();
        // Role got revoked since login — issue new pair with downgraded scope
        let new_pair = j
            .refresh_with(&pair.refresh, map(serde_json::json!({"roles": ["viewer"]})))
            .await
            .unwrap()
            .unwrap();

        let claims = j.verify_access(&new_pair.access).await.unwrap();
        let roles: Vec<String> = claims.get_custom("roles").unwrap();
        assert_eq!(roles, vec!["viewer"]);
    }

    /// Fresh app claims on refresh keep the tenant the pair was issued for.
    #[tokio::test]
    async fn refresh_with_keeps_the_tenant_binding() {
        let j = jwt();
        let acme = crate::core::tenant::TenantSlug::new(1, "acme");
        let roles = |r: &str| map(serde_json::json!({ "roles": [r] }));
        let pair = j
            .issue_pair_for_tenant(uid(7), &acme, roles("admin"))
            .unwrap();
        let pair = j
            .refresh_with(&pair.refresh, roles("viewer"))
            .await
            .unwrap()
            .unwrap();
        let claims = j.verify_access(&pair.access).await.unwrap();
        assert_eq!(claims.user_id_in(UserTokenScope::Tenant(&acme)), Ok(uid(7)));
        let roles: Vec<String> = claims.get_custom("roles").unwrap();
        assert_eq!(roles, vec!["viewer"]);
    }

    #[tokio::test]
    async fn refresh_with_invalid_token_returns_ok_none() {
        let j = jwt();
        let r = j
            .refresh_with("not-a-token", map(serde_json::json!({})))
            .await
            .unwrap();
        assert!(r.is_none());
    }

    #[tokio::test]
    async fn refresh_with_rejects_reserved_claims() {
        let j = jwt();
        let pair = j.issue_pair(uid(1));
        let r = j
            .refresh_with(&pair.refresh, map(serde_json::json!({"sub": 999})))
            .await;
        assert!(matches!(r, Err(JwtIssueError::ReservedClaim(_))));
    }

    #[tokio::test]
    async fn issue_access_with_returns_single_token() {
        let j = jwt();
        let token = j
            .issue_access_with(uid(42), map(serde_json::json!({"key_id": "abc"})))
            .unwrap();
        let claims = j.verify_access(&token).await.unwrap();
        assert_eq!(claims.sub, 42);
        assert_eq!(claims.typ, TokenType::Access);
        let key_id: String = claims.get_custom("key_id").unwrap();
        assert_eq!(key_id, "abc");
    }

    /// A user token never yields an agent id, nor an agent token a user id.
    #[test]
    fn typed_exits_keep_user_and_agent_tokens_apart() {
        let j = jwt();
        let acme = crate::core::tenant::TenantSlug::new(1, "acme");
        let pair = j
            .issue_pair_for_tenant(uid(7), &acme, serde_json::Map::new())
            .unwrap();
        let user = j.decode_access(&pair.access).unwrap();
        assert_eq!(user.user_id_in(UserTokenScope::Tenant(&acme)), Ok(uid(7)));
        assert_eq!(
            user.agent_id_in(&acme),
            Err(ClaimsError::NotAnAgentToken),
            "user sub read as an agent"
        );

        let mut custom = serde_json::Map::new();
        custom.insert(CLAIM_KIND.into(), KIND_AGENT.into());
        write_tenant_claims(&mut custom, &acme);
        let token = j.issue_access_claims(3, &CustomClaims::trusted(custom));
        let agent = j.decode_access(&token).unwrap();
        assert_eq!(agent.agent_id_in(&acme), Ok(crate::core::AgentId::new(3)));
        assert_eq!(
            agent.user_id_in(UserTokenScope::Tenant(&acme)),
            Err(ClaimsError::NotAUserToken),
            "agent sub read as a user"
        );
        let heir = crate::core::tenant::TenantSlug::new(2, "acme");
        assert_eq!(
            agent.agent_id_in(&heir),
            Err(ClaimsError::PurgedTenant),
            "purged tenant's agent"
        );
    }

    /// `typ` outside the two kinds is not a token signed here.
    #[test]
    fn an_unknown_typ_is_refused() {
        assert_eq!(TokenType::parse("access"), Some(TokenType::Access));
        assert_eq!(TokenType::parse("refresh"), Some(TokenType::Refresh));
        assert_eq!(TokenType::parse("Access"), None);
    }

    #[tokio::test]
    async fn custom_value_returns_raw_json() {
        let j = jwt();
        let token = j
            .issue_access_with(uid(1), map(serde_json::json!({"nested": {"x": 1}})))
            .unwrap();
        let claims = j.verify_access(&token).await.unwrap();
        let raw = claims.custom_value("nested").unwrap();
        assert_eq!(raw["x"], 1);
    }

    #[tokio::test]
    async fn refresh_blacklists_old_refresh_even_with_custom_claims() {
        let j = jwt();
        let pair = j
            .issue_pair_with(uid(7), map(serde_json::json!({"role": "admin"})))
            .unwrap();
        let _new = j.refresh(&pair.refresh).await.unwrap();
        // Original refresh token can no longer be used
        assert!(j.refresh(&pair.refresh).await.is_none());
    }

    // v0.48 — `with_jti_store` lets two JwtLifecycle handles share
    // revocation state. This is the multi-instance hook: in a
    // horizontally-scaled deployment process A revokes a token,
    // process B sees the revocation. The default in-memory store
    // can't span processes, but this test uses an `Arc<dyn JtiStore>`
    // shared between two in-process handles to prove the wire is
    // wired. A Redis-backed JtiStore in production gives the same
    // semantics across actual replicas.

    #[tokio::test]
    async fn shared_jti_store_makes_revoke_visible_across_handles() {
        use crate::auth::jti_store::{InMemoryJtiStore, JtiStore};
        let secret = b"shared-test-secret-32-bytes-long".to_vec();
        let shared: std::sync::Arc<dyn JtiStore> = std::sync::Arc::new(InMemoryJtiStore::new());

        let j_a =
            JwtLifecycle::new(key(secret.clone())).with_jti_store(std::sync::Arc::clone(&shared));
        let j_b = JwtLifecycle::new(key(secret)).with_jti_store(std::sync::Arc::clone(&shared));

        let pair = j_a.issue_pair(uid(7));
        // Both instances accept the token before revocation.
        assert!(j_a.verify_access(&pair.access).await.is_some());
        assert!(j_b.verify_access(&pair.access).await.is_some());

        // Revoke on A.
        assert!(j_a.revoke(&pair.access).await);

        // B must now reject the token even though revocation
        // happened on A. The shared store is the single source of
        // truth.
        assert!(
            j_a.verify_access(&pair.access).await.is_none(),
            "instance A must reject its own revoked token"
        );
        assert!(
            j_b.verify_access(&pair.access).await.is_none(),
            "instance B must see the revocation from A via the shared store"
        );
    }

    #[tokio::test]
    async fn blacklist_size_uses_jti_store_approx_size() {
        // Confirms blacklist_size delegates to JtiStore::approx_size
        // rather than peeking at a private map.
        let j = jwt();
        assert_eq!(j.blacklist_size().await, 0);
        let pair = j.issue_pair(uid(1));
        j.revoke(&pair.access).await;
        assert_eq!(j.blacklist_size().await, 1);
        j.revoke(&pair.refresh).await;
        assert_eq!(j.blacklist_size().await, 2);
    }

    /// A short signing key cannot reach `new`: the key type refuses it.
    #[test]
    fn a_short_signing_key_is_refused() {
        assert!(matches!(
            crate::auth::signed_cookie::SessionSecret::try_from(b"too-short".to_vec()),
            Err(crate::auth::signed_cookie::SessionSecretError::TooShort { actual: 9 })
        ));
    }

    /// And exactly 32 bytes is accepted, so the boundary is `>=` rather
    /// than `>`. A test that only checked the panic would pass with the
    /// comparison inverted.
    #[test]
    fn a_thirty_two_byte_key_is_accepted() {
        let life = JwtLifecycle::new(key(vec![7u8; 32]));
        assert_eq!(life.access_ttl_secs, DEFAULT_ACCESS_TTL_SECS);
    }

    /// A configured `iss` / `aud` is written and required: another one, or none, is refused.
    #[tokio::test]
    async fn issuer_and_audience_are_written_and_required() {
        let plain = jwt();
        let strict = || jwt().with_issuer("acme").with_audience("api");
        let (a, b) = (strict(), strict().with_audience("other"));
        let token = a.issue_pair(uid(1)).access;
        assert_eq!(a.verify_access(&token).await.map(|c| c.sub), Some(1));
        assert!(b.verify_access(&token).await.is_none(), "wrong aud");
        let wrong_iss = jwt().with_issuer("evil").with_audience("api");
        assert!(wrong_iss.verify_access(&token).await.is_none(), "wrong iss");
        assert!(a
            .verify_access(&plain.issue_pair(uid(1)).access)
            .await
            .is_none());
        // Refresh keeps them: the new pair still verifies.
        let pair = a.issue_pair(uid(1));
        let next = a.refresh(&pair.refresh).await.expect("refreshes");
        assert!(a.verify_access(&next.access).await.is_some());
    }

    /// An empty issuer or audience is no value: tokens stay plain.
    #[tokio::test]
    async fn an_empty_issuer_or_audience_is_unset() {
        let blank = jwt().with_issuer("").with_audience("");
        let token = blank.issue_pair(uid(1)).access;
        assert!(jwt().verify_access(&token).await.is_some());
        assert!(blank
            .verify_access(&jwt().issue_pair(uid(1)).access)
            .await
            .is_some());
    }
}
