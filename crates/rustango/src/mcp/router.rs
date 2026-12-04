//! The axum routers you can mount, and the state their handlers
//! share.
//!
//! - [`router`] for one tenant: it holds the app's
//!   [`crate::sql::Pool`].
//! - [`tenant_router`] for many: it holds no pool, because the
//!   [`crate::tenancy::extractors::Tenant`] extractor resolves one per
//!   request.
//! - [`secure_tenant_router`], and
//!   `secure_tenant_router_from_settings` behind the `config`
//!   feature, do the same but require an agent token.
//!
//! Each returns a `Router<()>` to `.merge(...)` into your API router
//! and pass to `Cli::api(...)` or the tenancy `Builder::api(...)`.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::routing::{get, post};
use axum::Router;

use crate::sql::sqlx::Database;
use crate::tenancy::extractors::{Tenant, TenantArg, TenantScope};
use crate::tenancy::jwt_lifecycle::JwtLifecycle;

use super::auth::{agent_token, default_jwt, post_authed};
use super::transport::{post_handler, sse_handler};

/// Shared state for the MCP handlers.
#[derive(Clone)]
pub(crate) struct McpState {
    /// The app's pool. `None` under [`tenant_router`], where the
    /// `Tenant` extractor supplies one per request.
    #[allow(dead_code)]
    pub(crate) pool: Option<crate::sql::Pool>,
    /// Page size for the `*/list` methods, from
    /// `[mcp].max_tools_listed`. `None` or 0 means one page with
    /// everything in it.
    pub(crate) page_size: Option<usize>,
}

impl McpState {
    fn new(pool: Option<crate::sql::Pool>) -> Self {
        Self {
            pool,
            page_size: None,
        }
    }
}

/// The mount prefix when `[mcp] prefix` is unset.
#[cfg(all(
    feature = "manage",
    any(feature = "csrf", all(test, feature = "config"))
))]
pub(crate) const DEFAULT_PREFIX: &str = "/mcp";

/// Where agents trade a credential for a token, below the mount prefix.
const TOKEN_PATH: &str = "/token";
/// The OAuth 2.1 `client_credentials` endpoint, below the mount prefix.
const OAUTH_TOKEN_PATH: &str = "/oauth/token";

/// Every path an MCP client POSTs to under `prefix`; CSRF exempts these.
/// `None` for a root prefix, whose endpoints would be `/` and `/token`.
#[cfg(all(feature = "manage", feature = "csrf"))]
pub(crate) fn post_endpoints(prefix: &str) -> Option<[String; 3]> {
    let base = prefix.trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    Some([
        base.to_owned(),
        format!("{base}{TOKEN_PATH}"),
        format!("{base}{OAUTH_TOKEN_PATH}"),
    ])
}

/// State of the routers that authenticate: the token lifecycle is
/// always there, so no handler has an "auth not configured" case.
/// `pub` in a private module, so the `*_for::<DB>` bounds can name it
/// while callers cannot.
#[derive(Clone)]
pub struct AuthedMcpState {
    pub(crate) mcp: McpState,
    pub(crate) jwt: Arc<JwtLifecycle>,
}

/// JSON-RPC only: the SSE stream needs an agent token, which these
/// routers never check (#1802).
fn routes(state: McpState) -> Router {
    Router::new()
        .route("/", post(post_handler))
        .with_state(state)
}

/// The MCP router for a single-tenant app. Mount it under the prefix
/// you want: `Router::new().nest("/mcp", rustango::mcp::router(pool))`.
#[must_use]
pub fn router(pool: crate::sql::Pool) -> Router {
    routes(McpState::new(Some(pool)))
}

/// The MCP router for a multi-tenant app, mounted through the
/// tenancy `Builder::api(...)`. Each request resolves its own pool
/// with the `Tenant` extractor.
///
/// This one does **not** authenticate. Use [`secure_tenant_router`]
/// or [`tenant_router_authed`] to require an agent token.
#[must_use]
pub fn tenant_router() -> Router {
    routes(McpState::new(None))
}

/// [`tenant_router`] **plus agent auth.** It adds
/// `POST {prefix}/token`, which trades a `{name, secret}` pair for a
/// scoped JWT, and puts the JSON-RPC endpoint behind a token pinned
/// to one tenant. Tokens are signed with `RUSTANGO_SESSION_SECRET`;
/// see [`default_jwt`].
#[must_use]
pub fn secure_tenant_router() -> Router {
    tenant_router_authed(default_jwt())
}

/// [`secure_tenant_router`] for a `Tenant<DB>` other than the default,
/// so a build without `config` keeps the same key handling.
#[must_use]
pub fn secure_tenant_router_for<DB>() -> Router
where
    DB: Database,
    Tenant<DB>: FromRequestParts<AuthedMcpState> + Send,
{
    tenant_router_authed_for::<DB>(default_jwt())
}

/// [`secure_tenant_router`], configured from the `[mcp]` settings
/// section. Every field there applies: `token_ttl_secs` sets the
/// token lifetime, `max_tools_listed` the `*/list` page size,
/// `enable_sse` whether the notification stream is mounted,
/// `allowed_origins` a CORS layer, `rate_limit_per_minute` a per-IP
/// limit, and `max_body_bytes` a body cap, which defaults to 1 MiB.
#[cfg(feature = "config")]
#[must_use]
pub fn secure_tenant_router_from_settings(settings: &crate::config::McpSettings) -> Router {
    secure_router_from_settings::<TenantScope>(settings)
}

/// [`secure_tenant_router_from_settings`] for a `Tenant<DB>` other than
/// the default, e.g. SQLite in a build that also enables `postgres`.
#[cfg(feature = "config")]
#[must_use]
pub fn secure_tenant_router_from_settings_for<DB>(settings: &crate::config::McpSettings) -> Router
where
    DB: Database,
    Tenant<DB>: FromRequestParts<AuthedMcpState> + Send,
{
    secure_router_from_settings::<Tenant<DB>>(settings)
}

#[cfg(feature = "config")]
fn secure_router_from_settings<T: TenantArg<AuthedMcpState>>(
    settings: &crate::config::McpSettings,
) -> Router {
    let jwt = Arc::new(
        JwtLifecycle::lazy(super::auth::jwt_secret).with_access_ttl(settings.token_ttl_secs()),
    );
    let state = AuthedMcpState {
        mcp: McpState {
            page_size: settings.max_tools_listed,
            ..McpState::new(None)
        },
        jwt,
    };
    let mut router = authed_routes::<T>(state, settings.sse_enabled());

    // An empty allow-list means no CORS layer, so same-origin only.
    if !settings.allowed_origins.is_empty() {
        use crate::middleware::cors::{CorsLayer, CorsRouterExt};
        router = router.cors(CorsLayer::new().allow_origins(settings.allowed_origins.clone()));
    }
    // Per-IP limit, counted over a 60-second window.
    if let Some(rpm) = settings.rate_limit() {
        use crate::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt};
        router = router.rate_limit(RateLimitLayer::per_ip(
            rpm.get(),
            std::time::Duration::from_secs(60),
        ));
    }
    // Body cap on every MCP route.
    {
        use crate::middleware::body_limit::{BodyLimitLayer, BodyLimitRouterExt};
        router = router.body_limit(BodyLimitLayer::new(settings.max_body_bytes()));
    }
    router
}

/// [`secure_tenant_router`] with a [`JwtLifecycle`] you supply, for a
/// stable secret, your own TTLs, or your own `JtiStore`; by default
/// revocations live in the registry. Tests issue and revoke through this.
///
/// The notification stream is always mounted here. Use the settings
/// variant to gate it.
#[must_use]
pub fn tenant_router_authed(jwt: Arc<JwtLifecycle>) -> Router {
    authed_routes::<TenantScope>(authed_state(jwt), true)
}

/// [`tenant_router_authed`] for a `Tenant<DB>` other than the default,
/// e.g. SQLite in a build that also enables `postgres` (#1787).
#[must_use]
pub fn tenant_router_authed_for<DB>(jwt: Arc<JwtLifecycle>) -> Router
where
    DB: Database,
    Tenant<DB>: FromRequestParts<AuthedMcpState> + Send,
{
    authed_routes::<Tenant<DB>>(authed_state(jwt), true)
}

fn authed_state(jwt: Arc<JwtLifecycle>) -> AuthedMcpState {
    AuthedMcpState {
        mcp: McpState::new(None),
        jwt,
    }
}

/// The authenticated route set: JSON-RPC on `/`, the notification
/// stream when `enable_sse`, `/token`, and the OAuth 2.1 discovery
/// and `client_credentials` endpoints.
/// The authed MCP routes, taking the tenant as `T` (see [`TenantArg`]).
fn authed_routes<T: TenantArg<AuthedMcpState>>(state: AuthedMcpState, enable_sse: bool) -> Router {
    use super::oauth;
    use axum::middleware::map_response;
    let root = if enable_sse {
        post(post_authed::<T>).get(sse_handler::<T>)
    } else {
        post(post_authed::<T>)
    };
    Router::new()
        .route("/", root)
        // Tokens, and refusals of them: no cache keeps either.
        .route(
            TOKEN_PATH,
            post(agent_token::<T>).layer(map_response(crate::http::vary::token_reply)),
        )
        .route(
            OAUTH_TOKEN_PATH,
            post(oauth::oauth_token::<T>).layer(map_response(crate::http::vary::token_reply)),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::well_known_protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::well_known_authorization_server),
        )
        .with_state(state)
}
