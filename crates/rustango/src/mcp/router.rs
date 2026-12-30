//! The axum routers you can mount, and the state their handlers
//! share.
//!
//! - [`secure_tenant_router`], and
//!   `secure_tenant_router_from_settings` behind the `config`
//!   feature: many tenants, every request needs an agent token.
//! - [`router`] for one tenant and [`tenant_router`] for many check no
//!   token. They return an [`UnauthedMcpRouter`], which is not a `Router`
//!   until you put the framework's auth in front with
//!   [`UnauthedMcpRouter::with_auth`], your own with
//!   [`UnauthedMcpRouter::with_custom_auth`], or say why none is needed
//!   with [`UnauthedMcpRouter::allow_unauthenticated`].
//!
//! Each ends in a `Router<()>` to `.merge(...)` into your API router
//! and pass to `Cli::api(...)` or the tenancy `Builder::api(...)`.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::routing::{get, post};
use axum::Router;

use crate::tenancy::extractors::{Tenant, TenantArg, TenantScope};
use crate::tenancy::jwt_lifecycle::JwtLifecycle;
use crate::tenancy::TenantDb;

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
/// routers never check.
fn routes(state: McpState) -> Router {
    Router::new()
        .route("/", post(post_handler))
        .with_state(state)
}

/// An MCP router that checks no agent token. It is not a `Router` yet:
/// choose [`Self::with_auth`], [`Self::with_custom_auth`] or
/// [`Self::allow_unauthenticated`].
///
/// ```compile_fail
/// let api = axum::Router::new().nest("/mcp", rustango::mcp::tenant_router());
/// ```
///
/// Any other layer is no auth, so `with_auth` refuses it:
///
/// ```compile_fail
/// let api = rustango::mcp::tenant_router().with_auth(tower::layer::util::Identity::new());
/// ```
#[must_use = "mount it with `.with_auth(McpAuth::...)` or `.allow_unauthenticated(reason)`"]
pub struct UnauthedMcpRouter(Router);

/// The framework auth an [`UnauthedMcpRouter`] can sit behind. Each needs
/// the tenancy auth middleware in front, which puts the user on the request.
#[derive(Clone, Debug)]
#[must_use]
pub struct McpAuth(Gate);

#[derive(Clone, Debug)]
enum Gate {
    SignedIn,
    Superuser,
    Permission(&'static str),
}

impl McpAuth {
    /// Any signed-in user: `401` without one.
    pub fn signed_in() -> Self {
        Self(Gate::SignedIn)
    }

    /// An active superuser: `401` without a user, `403` for anyone else.
    pub fn superuser() -> Self {
        Self(Gate::Superuser)
    }

    /// A user holding `codename`; superusers pass. `401` without a user,
    /// `403` without the codename.
    pub fn permission(codename: &'static str) -> Self {
        Self(Gate::Permission(codename))
    }

    fn guard(self, router: Router) -> Router {
        use crate::auth::decorators as d;
        match self.0 {
            Gate::SignedIn => router.layer(d::login_required_or_401()),
            Gate::Superuser => router.layer(d::superuser_required_or_403()),
            Gate::Permission(codename) => router.layer(d::permission_required_or_403(codename)),
        }
    }
}

impl UnauthedMcpRouter {
    /// The router behind the framework's `auth`, e.g. [`McpAuth::signed_in`].
    #[must_use]
    pub fn with_auth(self, auth: McpAuth) -> Router {
        auth.guard(self.0)
    }

    /// The router behind your own auth `layer`. The type cannot tell an auth
    /// layer from any other, so say what it checks; `reason` is logged.
    ///
    /// # Panics
    /// If `reason` is blank.
    #[must_use]
    pub fn with_custom_auth<L>(self, layer: L, reason: &'static str) -> Router
    where
        L: tower::Layer<axum::routing::Route> + Clone + Send + Sync + 'static,
        L::Service: tower::Service<axum::extract::Request, Error = std::convert::Infallible>
            + Clone
            + Send
            + Sync
            + 'static,
        <L::Service as tower::Service<axum::extract::Request>>::Response:
            axum::response::IntoResponse + 'static,
        <L::Service as tower::Service<axum::extract::Request>>::Future: Send + 'static,
    {
        assert!(
            !reason.trim().is_empty(),
            "UnauthedMcpRouter::with_custom_auth: say what the layer checks"
        );
        tracing::info!(
            target: "rustango::mcp::router",
            reason,
            "an MCP router is mounted behind a custom auth layer",
        );
        self.0.layer(layer)
    }

    /// The router with no auth: anyone can call `initialize` and `ping`;
    /// every other method still needs an agent. `reason` is logged.
    ///
    /// # Panics
    /// If `reason` is blank.
    #[must_use]
    pub fn allow_unauthenticated(self, reason: &'static str) -> Router {
        assert!(
            !reason.trim().is_empty(),
            "UnauthedMcpRouter::allow_unauthenticated: say why the MCP router needs no auth"
        );
        tracing::warn!(
            target: "rustango::mcp::router",
            reason,
            "an MCP router is mounted with no auth",
        );
        self.0
    }
}

/// The MCP router for a single-tenant app, with no auth of its own. It is
/// transport only (`initialize`, `ping`): tools need an agent token.
/// An [`McpAuth`] needs a tenant and answers `401` here; use your own layer:
/// `Router::new().nest("/mcp", rustango::mcp::router(pool).with_custom_auth(layer, "what it checks"))`.
pub fn router(pool: crate::sql::Pool) -> UnauthedMcpRouter {
    UnauthedMcpRouter(routes(McpState::new(Some(pool))))
}

/// The MCP router for a multi-tenant app with no agent auth; each
/// request resolves its pool with the `Tenant` extractor. Prefer
/// [`secure_tenant_router`], which requires an agent token.
pub fn tenant_router() -> UnauthedMcpRouter {
    UnauthedMcpRouter(routes(McpState::new(None)))
}

/// [`tenant_router`] **plus agent auth.** It adds
/// `POST {prefix}/token`, which trades a `{name, secret}` pair for a
/// scoped JWT, and puts the JSON-RPC endpoint behind a token pinned
/// to one tenant. Tokens are signed with `RUSTANGO_SESSION_SECRET`;
/// see `default_jwt`.
#[must_use]
pub fn secure_tenant_router() -> Router {
    tenant_router_authed(default_jwt())
}

/// [`secure_tenant_router`] for a `Tenant<DB>` other than the default,
/// so a build without `config` keeps the same key handling.
#[must_use]
pub fn secure_tenant_router_for<DB>() -> Router
where
    DB: TenantDb,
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
    DB: TenantDb,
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
    // An empty allow-list means no CORS layer, so same-origin only.
    // Outermost: a browser must be able to read a 413 or a 429 too.
    if !settings.allowed_origins.is_empty() {
        use crate::middleware::cors::{CorsLayer, CorsRouterExt};
        router = router.cors(
            CorsLayer::new()
                .allow_origins(settings.allowed_origins.clone())
                .expose_headers(["Retry-After", "WWW-Authenticate"]),
        );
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
/// e.g. SQLite in a build that also enables `postgres`.
#[must_use]
pub fn tenant_router_authed_for<DB>(jwt: Arc<JwtLifecycle>) -> Router
where
    DB: TenantDb,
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
