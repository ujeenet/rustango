//! Member (end-user) social SSO — OpenID Connect / social OAuth login
//! for a **tenant's own user pool** (`rustango_users`), with optional
//! auto-provisioning.
//!
//! This is the member-facing analogue of the admin/tenant-console SSO
//! (`crate::tenancy::sso`, [`crate::admin::sso`]). It reuses the exact
//! same admin-INDEPENDENT [`crate::auth::sso`] OAuth2 core and the DB-backed
//! [`SsoProvider`] rows that already live in each tenant's storage — the
//! difference is the *session it mints*. Because the core lives in the
//! `sso` feature (not `admin-sso`), member SSO builds with just
//! `tenancy + sso` — no auto-admin required. Like the admin flows it signs
//! in by `(provider, sub)` link; unlike them it can **auto-provision** (and
//! link) a new tenant user when no account has the verified IdP email.
//!
//! [`SsoProvider`]: crate::auth::sso::SsoProvider
//!
//! ## Two routes, per-slug (matches the tenant-SSO shape)
//!
//! * `GET {login_base}/sso/{slug}` — begin the handshake, redirect to
//!   the IdP.
//! * `GET {login_base}/sso/{slug}/callback` — complete the handshake,
//!   find-or-provision the member, mint the member session cookie.
//!
//! Mount the router returned by [`member_sso_router`] into a
//! [`crate::server::Builder`] stack (it reads the `TenantContext`
//! extension the builder injects — the flow is mount-agnostic, so no
//! separate `SessionSecret` extension is required).
//!
//! ## Session cookie — domain-separated from admin/tenant cookies
//!
//! The member cookie (`rustango_member_session`) is
//! **security-critically** domain-separated from the tenant-console
//! cookie: the signed message is prefixed with a per-domain tag, so a
//! member cookie can never validate as a tenant/admin cookie and
//! vice-versa even though both are signed with the same
//! `RUSTANGO_SESSION_SECRET`. Same wire format
//! (`<base64url(payload)>.<base64url(hmac)>`), same tenant-slug binding.
//!
//! ## v1 scope / trims
//!
//! * Providers resolve through [`crate::tenancy::sso::resolve_provider`]:
//!   the tenant's own [`SsoProvider`] rows, and with
//!   [`MemberAuthConfig::shared_providers`] also the registry-wide
//!   [`crate::tenancy::sso::SharedSsoProvider`] rows under the tenant's
//!   override. Only rows offered on the sign-in page
//!   ([`MemberAuthConfig::page`]) are found. A shared row links by
//!   email here only when the tenant has an override row for it.
//! * Sign-up is the built-in one in `crate::auth::sso::policy::signup`.
//! * [`MemberAuthConfig::on_sign_in`] replaces the member cookie with the
//!   app's own last step, e.g. a one-time code for its own frontend
//!   ([`SsoSignIn::redirect_with_code`]).

use axum::body::Body;
use axum::extract::{Extension, FromRequestParts, Query, Request};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde::Deserialize;

use crate::auth::signed_cookie::{secure_cookies, SessionSecret};
use crate::auth::sso::link::{Account, AccountLookup, EmailLookup, LinkSource, ProviderKey};
use crate::auth::sso::policy::{Identity, LoginPage, SignupMode, Surface};
use crate::auth::sso::{build_provider_for, open_flow, seal_flow, FlowPurpose, FlowScope};
use crate::auth::User;
use crate::sql::Pool;
use crate::tenancy::extractors::{Tenant, TenantScope};
use crate::tenancy::sso::{resolve_provider, TenantProvider};
use crate::tenancy::TenantDb;

use super::member_session::mint_cookie_at;
pub use super::member_session::{
    clear_cookie, decode, encode, logout, logout_at, mint_cookie, mint_cookie_for, CurrentMember,
    MemberSessionError, MemberSessionPayload, MEMBER_COOKIE,
};

/// Cookie the sealed [`crate::auth::sso::OAuth2Flow`] round-trips in
/// between the begin redirect and the IdP callback. Short-lived,
/// `SameSite=Lax` so it survives the top-level redirect back from the
/// IdP. Distinct from the admin/tenant flow cookies.
const FLOW_COOKIE: &str = "rustango_member_sso_flow";

/// Max lifetime of the transient SSO flow cookie (10 minutes) — matches
/// the OAuth2 core's `MAX_FLOW_AGE_SECS`.
const FLOW_TTL_SECS: i64 = 600;

// ===================================================================
// A. Config.
// ===================================================================

/// Configuration for the member SSO router.
#[derive(Clone)]
#[non_exhaustive]
pub struct MemberAuthConfig {
    /// Path the SSO routes hang off — buttons link to
    /// `{login_base}/sso/{slug}`. Default `"/auth"`.
    pub login_base: String,
    /// Post-login destination when the begin URL had no (sanitized) `?next`;
    /// a `?next` on the callback is ignored.
    /// Default `"/"`.
    pub landing_url: String,
    /// Auto-create a tenant user from a verified IdP email the first
    /// time it's seen. When `false`, an unknown email is refused.
    /// Default `false`: the provider rows are shared with the tenant console.
    /// A provider's own `signup_mode` overrides it.
    pub auto_provision: bool,
    /// Member session lifetime in seconds. Default `604800` (7 days).
    pub session_ttl: i64,
    /// The sign-in page these routes serve: a provider row not offered on
    /// it (its `pages`) is neither listed nor found. Default
    /// [`LoginPage::MEMBER`].
    pub page: LoginPage,
    /// Also offer the registry-wide shared providers, narrowed by the
    /// tenant's override; the tenant's own row wins on a slug clash. A shared
    /// row links by email only when the tenant has an override row for it.
    /// Default `false`: the tenant's own providers only.
    pub shared_providers: bool,
    /// Finish the sign-in yourself: called with the admitted user instead
    /// of minting the member session cookie. Default `None`.
    pub on_sign_in: Option<OnSignIn>,
    /// Send a failed sign-in to this path (under a tenant's path prefix)
    /// with `?sso_error=<code>` instead of the built-in error page; see
    /// [`SsoFailure::code`]. Default `None`.
    pub error_url: Option<String>,
}

with_setters!(MemberAuthConfig {
    with_login_base => login_base: String,
    with_landing_url => landing_url: String,
    with_auto_provision => auto_provision: bool,
    with_session_ttl => session_ttl: i64,
    with_page => page: LoginPage,
    with_shared_providers => shared_providers: bool,
    with_on_sign_in => on_sign_in: Option<OnSignIn>,
    with_error_url => error_url: Option<String>,
});

impl Default for MemberAuthConfig {
    fn default() -> Self {
        Self {
            login_base: "/auth".to_owned(),
            landing_url: "/".to_owned(),
            auto_provision: false,
            session_ttl: 7 * 24 * 60 * 60,
            page: LoginPage::MEMBER,
            shared_providers: false,
            on_sign_in: None,
            error_url: None,
        }
    }
}

impl MemberAuthConfig {
    /// Refuse a config that cannot run safely here: a hook hands out
    /// one-time codes bound by a cookie, which needs `Secure` cookies
    /// outside the dev tier.
    ///
    /// # Errors
    /// [`super::TenancyError::Validation`] naming the problem.
    pub fn check(&self) -> Result<(), super::TenancyError> {
        check_config(self, super::sso_central::cookies_ok())
    }
}

fn check_config(config: &MemberAuthConfig, cookies_ok: bool) -> Result<(), super::TenancyError> {
    if config.on_sign_in.is_some() && !cookies_ok {
        return Err(super::TenancyError::Validation(
            "member SSO with an on_sign_in hook needs Secure cookies outside the dev tier \
             ([security] secure_cookies = true, served over HTTPS)"
                .into(),
        ));
    }
    Ok(())
}

/// A finished member SSO sign-in, handed to [`MemberAuthConfig::on_sign_in`].
/// The sign-in rules, link and sign-up already ran, and the user is active.
#[non_exhaustive]
pub struct SsoSignIn {
    /// The signed-in user, from the tenant's `rustango_users`.
    pub user: User,
    /// Sign-up made the account in this sign-in.
    pub created: bool,
    pub org: crate::core::tenant::Org,
    pub tenant: crate::core::tenant::TenantSlug,
    /// The tenant's pool.
    pub pool: Pool,
    /// The provider's slug.
    pub provider: String,
    /// The provider's link key: its row and whether it is the tenant's or shared.
    pub key: ProviderKey,
    /// The sign-in page the flow started on.
    pub page: LoginPage,
    /// The checked `?next` given to the start URL: a path on this site,
    /// under the tenant's prefix. `None`: none, or it failed the check.
    pub next: Option<String>,
    /// The longest session the provider allows: the shortest of
    /// [`MemberAuthConfig::session_ttl`] and its limits.
    pub session_ttl: i64,
    /// What the identity provider said about the user. `None` after a
    /// sign-in through the central SSO host, which keeps the claims.
    pub identity: Option<Identity>,
    /// Signs the one-time code of [`Self::redirect_with_code`].
    pub(crate) secret: SessionSecret,
    /// `/` or the tenant's path prefix.
    pub(crate) mount_path: String,
}

/// The future [`OnSignIn`] returns.
pub type SignInFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>;

/// The last step of a member SSO sign-in, chosen by the app: e.g. redirect
/// to its frontend with a one-time code ([`SsoSignIn::redirect_with_code`]).
#[derive(Clone)]
pub struct OnSignIn(std::sync::Arc<dyn Fn(SsoSignIn) -> SignInFuture + Send + Sync>);

impl OnSignIn {
    /// Wrap an async closure.
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: Fn(SsoSignIn) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Response> + Send + 'static,
    {
        Self(std::sync::Arc::new(move |s| Box::pin(f(s))))
    }
}

// ===================================================================
// B. Router + handlers.
// ===================================================================

/// Build the member SSO router: begin + per-slug callback. Mount into a
/// [`crate::server::Builder`] stack — the handlers read the
/// `TenantContext` extension for the resolved tenant, its scoped
/// pool, and the session secret.
///
///
/// Each request is served for the backend of the tenant context mounted on
/// it, so a SQLite tenant works in a build that also enables `postgres`.
///
/// # Panics
/// At boot, when [`MemberAuthConfig::check`] refuses the config.
#[must_use]
pub fn member_sso_router(config: MemberAuthConfig) -> Router<()> {
    // `TenantScope` reads whichever tenant context is mounted, whatever its backend.
    sso_routes(
        config,
        Handlers {
            begin: get(sso_begin::<TenantScope>),
            callback: get(sso_callback::<TenantScope>),
            providers: get(sso_providers::<TenantScope>),
            handoff: get(sso_handoff::<TenantScope>),
        },
    )
}

/// The member router's handlers, for one tenant extractor.
struct Handlers {
    begin: axum::routing::MethodRouter<()>,
    callback: axum::routing::MethodRouter<()>,
    providers: axum::routing::MethodRouter<()>,
    handoff: axum::routing::MethodRouter<()>,
}

/// The member routes, plain and under a tenant's path prefix.
fn sso_routes(config: MemberAuthConfig, h: Handlers) -> Router<()> {
    if let Err(e) = config.check() {
        panic!("{e}");
    }
    let login = config.login_base.trim_end_matches('/').to_owned();
    let mut router = Router::new();
    // A path-prefix tenant reaches the same routes under its prefix (#2145).
    for mount in ["", "/{prefix}"] {
        router = router
            .route(&format!("{mount}{login}/providers"), h.providers.clone())
            .route(&format!("{mount}{login}/sso/{{slug}}"), h.begin.clone())
            .route(
                &format!("{mount}{login}/sso/{{slug}}/callback"),
                h.callback.clone(),
            )
            .route(
                &format!("{mount}{login}/sso/{{slug}}/handoff"),
                h.handoff.clone(),
            );
    }
    router.layer(Extension(config))
}

/// [`member_sso_router`] for a `Tenant<DB>` other than the default, e.g.
/// SQLite in a build that also enables `postgres` (#1741).
///
/// # Panics
/// As [`member_sso_router`].
#[must_use]
pub fn member_sso_router_for<DB>(config: MemberAuthConfig) -> Router<()>
where
    DB: TenantDb,
    Tenant<DB>: FromRequestParts<()> + Send,
{
    sso_routes(
        config,
        Handlers {
            begin: get(sso_begin::<Tenant<DB>>),
            callback: get(sso_callback::<Tenant<DB>>),
            providers: get(sso_providers::<Tenant<DB>>),
            handoff: get(sso_handoff::<Tenant<DB>>),
        },
    )
}

/// Path params; `prefix` is set on the path-prefix tenant routes.
#[derive(Deserialize)]
struct SsoPath {
    slug: String,
    prefix: Option<String>,
}

/// Path params of the provider list.
#[derive(Deserialize)]
struct ListPath {
    prefix: Option<String>,
}

/// Where this request's member routes live: `/` or the tenant's path
/// prefix. Every URL and cookie path the handlers emit goes through it (#2145).
struct Mount {
    /// `/` or the prefix (`/acme`), no trailing slash.
    path: String,
    /// `login_base` without a trailing slash.
    login: String,
    /// [`MemberAuthConfig::error_url`].
    error_url: Option<String>,
}

impl Mount {
    /// `None` when a prefixed route matched a path outside the prefix.
    fn of(
        t: &TenantScope,
        prefixed: bool,
        parts: &Parts,
        config: &MemberAuthConfig,
    ) -> Option<Self> {
        // The full path: the dispatcher may have cut the tenant's prefix off.
        let full = crate::http::urls::original_uri(&parts.uri, &parts.extensions).path();
        let mut mount = Self::at(&t.org, full, &config.login_base);
        mount.error_url.clone_from(&config.error_url);
        (!prefixed || mount.path != "/").then_some(mount)
    }

    /// The mount `org` is served under at `request_path` (#2098).
    fn at(org: &crate::core::tenant::Org, request_path: &str, login_base: &str) -> Self {
        Self {
            path: super::routes::cookie_path(org, request_path).to_owned(),
            login: login_base.trim_end_matches('/').to_owned(),
            error_url: None,
        }
    }

    /// Mint `user`'s member cookie under this mount.
    fn mint_cookie(
        &self,
        secret: &SessionSecret,
        user: &User,
        tenant: &crate::core::tenant::TenantSlug,
        ttl: i64,
    ) -> Result<String, crate::sql::UnsavedRow> {
        mint_cookie_at(secret, user, tenant, ttl, &self.path)
    }

    /// A site-absolute path as seen under this mount.
    fn url(&self, site_path: &str) -> String {
        if self.path == "/" {
            site_path.to_owned()
        } else {
            format!("{}{site_path}", self.path)
        }
    }

    /// A post-login `?next` this mount may land on: same-origin, and under
    /// the prefix on a path-prefix tenant (another tenant shares the origin).
    fn next(&self, raw: &str) -> Option<String> {
        crate::auth::decorators::safe_next(raw)
            .filter(|n| super::routes::stays_under(n, &self.path))
    }

    fn login_url(&self) -> String {
        match self.url(&self.login) {
            u if u.is_empty() => "/".to_owned(),
            u => u,
        }
    }

    /// The absolute callback URL for a slug — must match at begin + callback.
    /// `None` when the host is not plain `host[:port]` (#2173).
    fn callback_uri(&self, parts: &Parts, slug: &str) -> Option<String> {
        Some(format!(
            "{}{}/sso/{slug}/callback",
            external_base(parts)?.trim_end_matches('/'),
            self.url(&self.login),
        ))
    }
}

/// Query params on the IdP callback (`?code=…&state=…` or `?error=…`).
/// A `?next` here is ignored: the landing was sealed into the flow at begin.
#[derive(Deserialize)]
struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// The post-login `?next` on the begin URL (honored only when same-origin).
#[derive(Deserialize, Default)]
struct BeginParams {
    next: Option<String>,
}

/// Best-effort external scheme+host for building absolute redirect URIs:
/// the request scheme + `Host`. `X-Forwarded-Proto` / `X-Forwarded-Host`
/// count only from a proxy named in `RealIpLayer::trust_proxies` (#1842).
/// Default scheme is `https` for non-local hosts, `http` for
/// `localhost` / `127.` so local plain-HTTP dev works.
///
/// The result MUST be byte-identical at begin and callback — the
/// `redirect_uri` is part of the OAuth2 signature the IdP validates.
/// `None` when the host is not plain `host[:port]` (#2173).
#[must_use]
pub(crate) fn external_base(parts: &Parts) -> Option<String> {
    let headers = &parts.headers;
    fn first(v: &str) -> &str {
        v.split(',').next().unwrap_or(v).trim()
    }
    let forwarded = |name: &str| {
        crate::middleware::real_ip::trusted_forwarded(headers, &parts.extensions, name)
    };

    let proto = forwarded("x-forwarded-proto").map(str::to_owned);

    let raw = forwarded("x-forwarded-host")
        .or_else(|| {
            headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(first)
        })
        .unwrap_or("localhost");
    let host = crate::http::urls::HostAuthority::parse(raw)?.to_string();

    let scheme = proto.unwrap_or_else(|| {
        if let Some(s) = parts.uri.scheme_str() {
            s.to_owned()
        } else if crate::http::urls::is_loopback_host(&host) {
            "http".to_owned()
        } else {
            "https".to_owned()
        }
    });

    Some(format!("{scheme}://{host}"))
}

/// `GET {login_base}/providers` — the buttons for this router's page, as
/// JSON: the same rows begin and callback resolve, so the list and the
/// sign-in never disagree.
fn sso_providers<T: Into<TenantScope>>(
    t: T,
    crate::http::Path(path): crate::http::Path<ListPath>,
    Extension(config): Extension<MemberAuthConfig>,
    req: Request,
) -> impl std::future::Future<Output = Response> + Send {
    sso_providers_in(t.into(), path, config, req)
}

async fn sso_providers_in(
    t: TenantScope,
    path: ListPath,
    config: MemberAuthConfig,
    req: Request,
) -> Response {
    let (parts, _body) = req.into_parts();
    let Some(mount) = Mount::of(&t, path.prefix.is_some(), &parts, &config) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let registry = config.shared_providers.then(|| t.registry());
    let listed = super::sso::list_providers(
        t.pool(),
        registry,
        Some(config.page),
        &mount.url(&mount.login),
    )
    .await;
    let mut resp = match listed {
        Ok(buttons) => axum::Json(buttons).into_response(),
        Err(e) => crate::http::api_errors::ApiError::outage("SSO provider list", e).into_response(),
    };
    let h = resp.headers_mut();
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::VARY,
        header::HeaderValue::from_static("Host, Cookie"),
    );
    resp
}

/// `GET {login_base}/sso/{slug}` — begin the OAuth2 flow, redirect to
/// the IdP, seal the flow into the transient flow cookie.
fn sso_begin<T: Into<TenantScope>>(
    t: T,
    crate::http::Path(sso): crate::http::Path<SsoPath>,
    Extension(config): Extension<MemberAuthConfig>,
    req: Request,
) -> impl std::future::Future<Output = Response> + Send {
    sso_begin_in(t.into(), sso, config, req)
}

async fn sso_begin_in(
    t: TenantScope,
    sso: SsoPath,
    config: MemberAuthConfig,
    req: Request,
) -> Response {
    let (parts, _body) = req.into_parts();
    let Some(mount) = Mount::of(&t, sso.prefix.is_some(), &parts, &config) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let slug = sso.slug.as_str();
    let scope = crate::auth::sso::policy::org_throttle_scope(&t.org);
    if let Err(refused) =
        crate::auth::sso::policy::throttle_check(&scope, &parts.extensions, &parts.headers).await
    {
        return refused;
    }
    let secret = t.session_secret().clone();
    let begin: BeginParams =
        serde_urlencoded::from_str(parts.uri.query().unwrap_or("")).unwrap_or_default();
    let Some(redirect_uri) = mount.callback_uri(&parts, slug) else {
        return sso_error(SsoFailure::Unavailable, &mount);
    };
    let found = match member_provider(&t, &config, slug, redirect_uri).await {
        Ok(f) => f,
        Err(failure) => return sso_error(failure, &mount),
    };
    use super::sso_central::{self as central, Purpose};
    match central::uses_central(t.registry(), found.key.source(), found.resolved.id).await {
        Ok(false) => {}
        Ok(true) => {
            return central::begin(central::Begin {
                org: &t.org,
                slug,
                row: found.resolved.id,
                purpose: Purpose::Member,
                page: config.page.as_str(),
                login_path: mount.url(&mount.login),
                open_signup: config.auto_provision,
                shared: config.shared_providers,
                ttl_cap: config.session_ttl,
                next: begin.next.as_deref().and_then(|n| mount.next(n)),
                secret: &secret,
                parts: &parts,
            })
            .unwrap_or_else(|why| sso_error(why.member(), &mount));
        }
        Err(()) => return sso_error(SsoFailure::Unavailable, &mount),
    }
    let provider = match build_provider_for(&found.resolved.sso, found.key.source()).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::member_auth", error = %e, slug, "build_provider failed");
            return sso_error(SsoFailure::Unavailable, &mount);
        }
    };

    let (authorize_url, mut flow) = provider.begin();
    // Sealed with the flow, so the unauthenticated callback cannot choose them.
    flow.next = begin.next.as_deref().and_then(|n| mount.next(n));
    flow.page = Some(config.page.as_str().to_owned());
    let Some(tenant) = crate::core::tenant::TenantSlug::of(&t.org) else {
        return sso_error(SsoFailure::Incomplete, &mount);
    };
    let sealed = seal_flow(
        &flow,
        FlowScope::for_tenant(FlowPurpose::Member, &tenant, slug),
        secret.key(),
    );
    let flow_cookie = flow_cookie(&mount.path).set(&sealed, FLOW_TTL_SECS);
    redirect_with_cookie(&authorize_url, &flow_cookie)
}

/// The provider `slug` on the router's page for this tenant: its own row, or with
/// [`MemberAuthConfig::shared_providers`] a shared one. A shared row with no
/// tenant override never links by email here.
async fn member_provider(
    t: &TenantScope,
    config: &MemberAuthConfig,
    slug: &str,
    redirect_uri: String,
) -> Result<TenantProvider, SsoFailure> {
    let page = config.page;
    let registry = config.shared_providers.then(|| t.registry());
    match resolve_provider(t.pool(), registry, slug, Some(page), redirect_uri).await {
        Ok(Some(f)) => Ok(f.for_member()),
        Ok(None) => {
            tracing::warn!(target: "rustango::tenancy::member_auth", slug, %page, "SSO provider not found, disabled or not on this page");
            Err(SsoFailure::UnknownProvider)
        }
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::member_auth", error = %e, slug, "SSO provider resolve failed");
            Err(SsoFailure::Unavailable)
        }
    }
}

/// `GET {login_base}/sso/{slug}/callback` — exchange the code,
/// find-or-provision the member, mint the member session cookie.
fn sso_callback<T: Into<TenantScope>>(
    t: T,
    crate::http::Path(sso): crate::http::Path<SsoPath>,
    Extension(config): Extension<MemberAuthConfig>,
    Query(params): Query<CallbackParams>,
    req: Request,
) -> impl std::future::Future<Output = Response> + Send {
    sso_callback_in(t.into(), sso, config, params, req)
}

async fn sso_callback_in(
    t: TenantScope,
    sso: SsoPath,
    config: MemberAuthConfig,
    params: CallbackParams,
    req: Request,
) -> Response {
    let (parts, _body) = req.into_parts();
    let Some(mount) = Mount::of(&t, sso.prefix.is_some(), &parts, &config) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let slug = sso.slug.as_str();
    let clear_flow = |resp: Response| clear_flow(resp, &mount.path);
    let secret = t.session_secret().clone();

    if let Some(err) = params.error {
        tracing::warn!(target: "rustango::tenancy::member_auth", slug, error = %err, "IdP returned an error");
        return sso_error(SsoFailure::Denied, &mount);
    }
    let (Some(code), Some(state)) = (params.code, params.state) else {
        return sso_error(SsoFailure::Malformed, &mount);
    };

    let Some(sealed) = flow_cookie(&mount.path).read(&parts.headers) else {
        return sso_error(SsoFailure::Expired, &mount);
    };
    let Some(tenant) = crate::core::tenant::TenantSlug::of(&t.org) else {
        return sso_error(SsoFailure::Incomplete, &mount);
    };
    let flow = match open_flow(
        sealed,
        FlowScope::for_tenant(FlowPurpose::Member, &tenant, slug),
        secret.key(),
    ) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::member_auth", error = %e, "open_flow failed");
            return sso_error(SsoFailure::Expired, &mount);
        }
    };
    // Sealed for this router's page: another router's flow never finishes here.
    if flow.page.as_deref() != Some(config.page.as_str()) {
        return clear_flow(sso_error(SsoFailure::UnknownProvider, &mount));
    }

    let pool = t.pool();
    let scope = crate::auth::sso::policy::org_throttle_scope(&t.org);
    let door = super::sso::login_door(&t.org, MEMBER_SIGNAL_SOURCE, &parts);
    let attempt = match crate::auth::sso::policy::throttle_begin(
        &scope,
        &door,
        &parts.extensions,
        &parts.headers,
    )
    .await
    {
        Ok(a) => a,
        Err(refused) => return clear_flow(refused),
    };
    // Claimed only past the throttle, so a throttled callback can be retried.
    if !crate::auth::sso::claim_flow(&flow) {
        tracing::warn!(target: "rustango::tenancy::member_auth", slug, "SSO flow already used");
        return clear_flow(sso_error(SsoFailure::Expired, &mount));
    }

    let Some(redirect_uri) = mount.callback_uri(&parts, slug) else {
        return clear_flow(sso_error(SsoFailure::Unavailable, &mount));
    };
    let found = match member_provider(&t, &config, slug, redirect_uri).await {
        Ok(f) => f,
        Err(failure) => return clear_flow(sso_error(failure, &mount)),
    };
    let key = &found.key;
    let provider = match build_provider_for(&found.resolved.sso, key.source()).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::member_auth", error = %e, "build_provider failed on callback");
            return clear_flow(sso_error(SsoFailure::Unavailable, &mount));
        }
    };

    let identity = match provider.complete(&flow, &code, &state).await {
        Ok((user, tokens)) => Identity::from_handshake(&provider, user, &tokens, &flow).await,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::member_auth", error = %e, "oauth2 complete failed");
            door.handshake_failed(&e).await;
            let failure = match e {
                crate::auth::oauth2::OAuthError::StateMismatch
                | crate::auth::oauth2::OAuthError::FlowExpired => SsoFailure::Expired,
                _ => SsoFailure::Upstream,
            };
            attempt.failed().await;
            return clear_flow(sso_error(failure, &mount));
        }
    };

    let policy = found
        .policy
        .clone()
        .default_signup(default_signup(config.auto_provision));
    let outcome = super::sso::admit_on(super::sso::AdmitOn {
        org: &t.org,
        pool,
        surface: Surface::Member,
        signal_source: MEMBER_SIGNAL_SOURCE,
        slug,
        key,
        policy: &policy,
        identity: &identity,
        parts: &parts,
    })
    .await;
    let admitted = match outcome {
        Ok(a) => a,
        // A finished sign-in that waits for approval: not a failed login.
        Err(super::sso::NotAdmitted::Pending) => {
            attempt.prompted().await;
            return clear_flow(sso_error(SsoFailure::Pending, &mount));
        }
        Err(super::sso::NotAdmitted::Refused) => {
            attempt.failed().await;
            // One answer for every refusal: the rule stays in the log and audit.
            return clear_flow(sso_error(SsoFailure::Refused, &mount));
        }
        Err(super::sso::NotAdmitted::Failed) => {
            return clear_flow(sso_error(SsoFailure::Incomplete, &mount));
        }
    };
    let member_id = admitted.user_id;

    let member = match tenant_user(pool, member_id).await {
        Some(u) if u.active => u,
        Some(_) => {
            tracing::warn!(target: "rustango::tenancy::member_auth", member_id, "member deactivated during sign-in");
            return clear_flow(sso_error(SsoFailure::Refused, &mount));
        }
        None => {
            tracing::warn!(target: "rustango::tenancy::member_auth", member_id, "member missing after sign-in");
            return clear_flow(sso_error(SsoFailure::Incomplete, &mount));
        }
    };
    attempt.succeeded().await;
    let ttl = policy.session_ttl(config.session_ttl, member.is_superuser);
    let signed = Signed {
        user: member,
        created: admitted.created,
        tenant,
        key: key.clone(),
        next: flow.next.as_deref().and_then(|n| mount.next(n)),
        ttl,
        identity: Some(identity),
    };
    clear_flow(finish_member(&t, &config, &mount, slug, secret, signed, &parts).await)
}

/// An admitted member, about to get the session or the app's hook.
struct Signed {
    user: User,
    created: bool,
    tenant: crate::core::tenant::TenantSlug,
    key: ProviderKey,
    next: Option<String>,
    ttl: i64,
    identity: Option<Identity>,
}

/// The last step of every member sign-in: `user_logged_in`, then the app's
/// hook, else the member cookie and the landing.
async fn finish_member(
    t: &TenantScope,
    config: &MemberAuthConfig,
    mount: &Mount,
    slug: &str,
    secret: SessionSecret,
    s: Signed,
    parts: &Parts,
) -> Response {
    let Some(member_id) = s.user.id.get().copied() else {
        return sso_error(SsoFailure::Incomplete, mount);
    };
    crate::orm::signals::auth::send_user_logged_in(
        crate::orm::signals::auth::UserLoggedInContext {
            source: MEMBER_SIGNAL_SOURCE,
            user_id: member_id,
            username: s.user.username.clone(),
            is_superuser: s.user.is_superuser,
            request: crate::orm::signals::auth::meta_from_parts(
                &parts.extensions,
                &parts.headers,
                Some(parts.uri.path()),
            ),
            tenant: Some(t.org.slug.clone()),
        },
    )
    .await;
    if let Some(hook) = &config.on_sign_in {
        let sign_in = SsoSignIn {
            user: s.user,
            created: s.created,
            org: t.org.clone(),
            tenant: s.tenant,
            pool: t.pool().clone(),
            provider: slug.to_owned(),
            key: s.key,
            page: config.page,
            next: s.next,
            session_ttl: s.ttl,
            identity: s.identity,
            secret,
            mount_path: mount.path.clone(),
        };
        return (hook.0)(sign_in).await;
    }
    let Ok(cookie) = mount.mint_cookie(&secret, &s.user, &s.tenant, s.ttl) else {
        return sso_error(SsoFailure::Incomplete, mount);
    };
    let landing = safe_landing(s.next.as_deref(), &mount.url(&config.landing_url));
    redirect_with_cookie(&landing, &cookie)
}

/// `GET {login_base}/sso/{slug}/handoff` — finish a sign-in the central
/// SSO host ran: check the hand-back, then the session or the app's hook.
fn sso_handoff<T: Into<TenantScope>>(
    t: T,
    crate::http::Path(sso): crate::http::Path<SsoPath>,
    Extension(config): Extension<MemberAuthConfig>,
    req: Request,
) -> impl std::future::Future<Output = Response> + Send {
    sso_handoff_in(t.into(), sso, config, req)
}

async fn sso_handoff_in(
    t: TenantScope,
    sso: SsoPath,
    config: MemberAuthConfig,
    req: Request,
) -> Response {
    use super::sso_central as central;
    let (parts, _body) = req.into_parts();
    let Some(mount) = Mount::of(&t, sso.prefix.is_some(), &parts, &config) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let slug = sso.slug.as_str();
    let params: central::HandoffParams =
        serde_urlencoded::from_str(parts.uri.query().unwrap_or("")).unwrap_or_default();
    let mut resp = match (params.sso_error, params.t) {
        (Some(code), _) => sso_error(
            SsoFailure::from_code(&code).unwrap_or(SsoFailure::Expired),
            &mount,
        ),
        (None, None) => sso_error(SsoFailure::Expired, &mount),
        (None, Some(token)) => handoff_member(&t, &config, &mount, slug, &token, &parts).await,
    };
    for c in central::clear_bind_cookie() {
        if let Ok(v) = header::HeaderValue::from_str(&c) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    super::sso_handoff::no_leak(resp.headers_mut());
    resp
}

async fn handoff_member(
    t: &TenantScope,
    config: &MemberAuthConfig,
    mount: &Mount,
    slug: &str,
    token: &str,
    parts: &Parts,
) -> Response {
    use super::sso_central::{self as central, Purpose};
    let Some(tenant) = crate::core::tenant::TenantSlug::of(&t.org) else {
        return sso_error(SsoFailure::Incomplete, mount);
    };
    let secret = t.session_secret().clone();
    let login_path = mount.url(&mount.login);
    let expect = central::Expect {
        purpose: Purpose::Member,
        page: config.page.as_str(),
        login_path: &login_path,
        slug,
        tenant: &tenant,
    };
    let handed = match central::redeem_finish(
        parts,
        token,
        &expect,
        &secret,
        t.registry(),
        t.pool(),
    )
    .await
    {
        Ok(h) => h,
        Err(super::impersonation_handoff::HandoffError::StoreUnavailable) => {
            return sso_error(SsoFailure::Unavailable, mount);
        }
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::member_auth", slug, "SSO hand-back refused: {e}");
            return sso_error(SsoFailure::Expired, mount);
        }
    };
    // Still the same shared row on this router's page.
    let key = match member_provider(t, config, slug, String::new()).await {
        Ok(f) if f.key.source() == LinkSource::Shared && f.resolved.id == handed.row => f.key,
        Ok(_) => return sso_error(SsoFailure::UnknownProvider, mount),
        Err(failure) => return sso_error(failure, mount),
    };
    let signed = Signed {
        user: handed.user,
        created: handed.created,
        tenant,
        key,
        next: handed.next.as_deref().and_then(|n| mount.next(n)),
        ttl: handed.ttl,
        identity: None,
    };
    finish_member(t, config, mount, slug, secret, signed, parts).await
}

/// The auth-signal `source` for a member SSO sign-in.
const MEMBER_SIGNAL_SOURCE: &str = "member_sso";

/// The member flow's sign-up mode when the provider sets none.
pub(crate) fn default_signup(auto_provision: bool) -> SignupMode {
    if auto_provision {
        SignupMode::Open
    } else {
        SignupMode::Closed
    }
}

/// A tenant's users. Privileged = superuser, or holds any role or admin
/// permission; a read error counts as privileged.
pub struct TenantAccounts<'a>(pub &'a Pool);

impl TenantAccounts<'_> {
    async fn account(&self, user: &User) -> Result<Option<Account>, String> {
        let Some(user_id) = user.id.get().copied() else {
            return Ok(None);
        };
        let privileged = user.is_superuser || holds_permissions(self.0, user_id).await;
        let a = Account::new(user_id, privileged, user.active)
            .with_superuser(user.is_superuser)
            .with_created_at(user.created_at);
        Ok(Some(match user.joined() {
            Some(at) => a.with_joined_at(at),
            None => a,
        }))
    }
}

/// Whether `user_id` holds any role (even one with no permission yet) or
/// permission; a read error counts as yes. Under an app source that replaces
/// the framework tables, only its codenames count: leftover roles mean nothing.
async fn holds_permissions(pool: &Pool, user_id: i64) -> bool {
    use crate::sql::ExistsPool as _;
    let roles_count = !crate::auth::grants::replaced(crate::auth::grants::HolderKind::TenantUser);
    let has_role = if roles_count {
        crate::auth::permissions::UserRole::objects()
            .filter("user_id", user_id)
            .exists(pool)
            .await
    } else {
        Ok(false)
    };
    if !matches!(has_role, Ok(false)) {
        return true;
    }
    crate::auth::permissions::user_permissions(crate::auth::permissions::UserId::new(user_id), pool)
        .await
        .map_or(true, |perms| !perms.is_empty())
}

/// Whether some active user with an email is not privileged, so email
/// linking could sign them in (#2359).
pub(crate) async fn any_email_linkable(pool: &Pool) -> Result<bool, crate::sql::ExecError> {
    let ids = crate::query::QuerySet::<User>::new()
        .filter("active", true)
        .filter("is_superuser", false)
        .filter("email__isnull", false)
        .exclude("email", "")
        .values_list_flat("id")
        .fetch::<i64>(pool)
        .await?;
    // Sign-in's own rule; stops at the first user without permissions.
    for id in ids {
        if !holds_permissions(pool, id).await {
            return Ok(true);
        }
    }
    Ok(false)
}

impl AccountLookup for TenantAccounts<'_> {
    const TENANT_USERS: bool = true;

    async fn by_id(&self, id: i64) -> Result<Option<Account>, String> {
        match find_tenant_user(self.0, id)
            .await
            .map_err(|e| e.to_string())?
        {
            Some(u) => self.account(&u).await,
            None => Ok(None),
        }
    }

    async fn by_email(&self, email: &str) -> Result<EmailLookup, String> {
        use crate::sql::FetcherPool as _;
        let rows = User::objects()
            .filter("email__iexact", email.to_owned())
            .fetch(self.0)
            .await
            .map_err(|e| format!("lookup: {e}"))?;
        match EmailLookup::pick(&rows, email, |u| u.email.as_deref()) {
            Ok(Some(u)) => Ok(self
                .account(u)
                .await?
                .map_or(EmailLookup::Missing, EmailLookup::Found)),
            Ok(None) => Ok(EmailLookup::Missing),
            Err(()) => Ok(EmailLookup::Collides),
        }
    }
}

/// The tenant user with this id; a driver error is an error, not "missing".
pub(crate) async fn find_tenant_user(
    pool: &Pool,
    id: i64,
) -> Result<Option<User>, crate::sql::ExecError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    Ok(User::objects()
        .where_(User::id.eq(id))
        .fetch(pool)
        .await?
        .into_iter()
        .next())
}

/// The tenant user with this id, if it can be read.
pub(crate) async fn tenant_user(pool: &Pool, id: i64) -> Option<User> {
    find_tenant_user(pool, id).await.ok().flatten()
}

/// Sanitize a `?next` redirect target: only a same-origin absolute
/// path is honored, else fall back to `landing`.
///
/// Delegates to `auth_decorators::safe_next`, the one hardened copy of
/// this rule. The hand-rolled version here checked `starts_with('/')`
/// and `!starts_with("//")` and accepted `/\evil.example/x`, which a
/// browser rewrites to `//evil.example/x` — and the result goes
/// straight into `LOCATION` via `redirect_with_cookie`. Found by the
/// ratchet added with the #1526 re-fix; the review of PR #1604 caught
/// the two sibling copies and missed this one.
fn safe_landing(next: Option<&str>, landing: &str) -> String {
    next.and_then(crate::auth::decorators::safe_next)
        .unwrap_or_else(|| landing.to_owned())
}

/// A `303 See Other` redirect carrying a single `Set-Cookie`.
/// IdP discovery can yield bytes a header rejects: a 500, not a panic.
fn redirect_with_cookie(location: &str, cookie: &str) -> Response {
    let (Ok(location), Ok(cookie)) = (
        header::HeaderValue::from_str(location),
        header::HeaderValue::from_str(cookie),
    ) else {
        tracing::error!(target: "rustango::error", "member sso: redirect URL or cookie is not a valid header value");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut resp = StatusCode::SEE_OTHER.into_response();
    resp.headers_mut().insert(header::LOCATION, location);
    resp.headers_mut().insert(header::SET_COOKIE, cookie);
    resp
}

/// Append a flow-cookie-clearing `Set-Cookie` to a response.
fn clear_flow(mut resp: Response, path: &str) -> Response {
    for c in flow_cookie(path).clear() {
        if let Ok(v) = c.parse() {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// The member flow cookie under `path`: `__Host-` at `/` over HTTPS.
fn flow_cookie(path: &str) -> crate::auth::sso::FlowCookie<'_> {
    crate::auth::sso::FlowCookie::new(FLOW_COOKIE, path, secure_cookies())
}

/// Why a member sign-in stopped: picks the error page's status and text,
/// or the `?sso_error=` code sent to [`MemberAuthConfig::error_url`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SsoFailure {
    /// Missing secret, bad config, provider discovery down.
    Unavailable,
    UnknownProvider,
    /// The IdP said no.
    Denied,
    Malformed,
    /// No, stale or mismatched flow state.
    Expired,
    /// The code exchange or userinfo call failed.
    Upstream,
    /// Any refused sign-in; which rule refused it is never shown.
    Refused,
    /// Our own read or write failed after the IdP answered.
    Incomplete,
    /// The account waits for approval; told only to the one who signed in.
    Pending,
}

impl SsoFailure {
    /// The `?sso_error=` value: `unavailable`, `unknown_provider`, `denied`
    /// (the identity provider said no), `invalid`, `expired`, `upstream`,
    /// `refused` (any sign-in rule; which one stays in the server log),
    /// `incomplete` or `pending` (the account waits for approval).
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::UnknownProvider => "unknown_provider",
            Self::Denied => "denied",
            Self::Malformed => "invalid",
            Self::Expired => "expired",
            Self::Upstream => "upstream",
            Self::Refused => "refused",
            Self::Incomplete => "incomplete",
            Self::Pending => "pending",
        }
    }

    /// The failure a [`Self::code`] names.
    pub(crate) fn from_code(code: &str) -> Option<Self> {
        [
            Self::Unavailable,
            Self::UnknownProvider,
            Self::Denied,
            Self::Malformed,
            Self::Expired,
            Self::Upstream,
            Self::Refused,
            Self::Incomplete,
            Self::Pending,
        ]
        .into_iter()
        .find(|f| f.code() == code)
    }

    fn status(self) -> StatusCode {
        match self {
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::UnknownProvider => StatusCode::NOT_FOUND,
            Self::Malformed | Self::Expired => StatusCode::BAD_REQUEST,
            Self::Upstream => StatusCode::BAD_GATEWAY,
            Self::Denied | Self::Refused | Self::Pending => StatusCode::FORBIDDEN,
            Self::Incomplete => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "Sign-in is temporarily unavailable.",
            Self::UnknownProvider => "That sign-in method is not available.",
            Self::Denied => "Sign-in was cancelled or denied.",
            Self::Malformed => "Malformed sign-in response.",
            Self::Expired => "Your sign-in session expired. Please try again.",
            Self::Upstream => "Sign-in failed. Please try again.",
            Self::Refused => {
                "You can't sign in with this account. Please contact your administrator."
            }
            Self::Incomplete => "Could not complete sign-in.",
            Self::Pending => {
                "Your account is waiting for approval. You can sign in once it is approved."
            }
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Pending => "Waiting for approval",
            _ => "Sign-in error",
        }
    }
}

/// The failure page: its own status, never cached, kept by the error-page
/// layer. With [`MemberAuthConfig::error_url`], a redirect there instead.
fn sso_error(failure: SsoFailure, mount: &Mount) -> Response {
    if let Some(url) = &mount.error_url {
        let sep = if url.contains('?') { '&' } else { '?' };
        let to = format!("{}{sep}sso_error={}", mount.url(url), failure.code());
        let mut resp = match header::HeaderValue::from_str(&to) {
            Ok(v) => {
                let mut r = StatusCode::SEE_OTHER.into_response();
                r.headers_mut().insert(header::LOCATION, v);
                r
            }
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        return resp;
    }
    let back = crate::text::html_escape(&mount.login_url());
    let message = crate::text::html_escape(failure.message());
    let title = failure.title();
    // The inlined theme carries the request's nonce: strict CSP (#2144).
    let style = crate::styles::inline_style();
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title}</title>{style}\
         <body class=\"rg-standalone rg-error\"><main><h1>{title}</h1><p class=\"message\">{message}</p>\
         <p class=\"actions\"><a class=\"btn btn-primary\" href=\"{back}\">Back to sign-in</a></p></main></body>"
    );
    let mut resp = Response::builder()
        .status(failure.status())
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(html))
        .expect("valid response");
    resp.extensions_mut()
        .insert(crate::http::error_pages::KeepBody);
    resp
}

#[cfg(test)]
mod tests {
    /// A hook needs Secure cookies outside dev; the plain member cookie does not.
    #[test]
    fn a_hook_needs_secure_cookies_outside_dev() {
        use axum::response::IntoResponse as _;
        let plain = super::MemberAuthConfig::default();
        assert!(super::check_config(&plain, false).is_ok());
        let hook = plain.with_on_sign_in(Some(super::OnSignIn::new(|_| async {
            axum::http::StatusCode::OK.into_response()
        })));
        assert!(super::check_config(&hook, true).is_ok());
        assert!(super::check_config(&hook, false).is_err());
    }

    use super::*;

    #[cfg(feature = "sqlite")]
    fn secret() -> SessionSecret {
        SessionSecret::from_bytes(b"a-test-secret-thirty-two-bytes-x".to_vec())
    }

    /// #2560 — provisioning a user from any verified email is opt-in.
    #[test]
    fn member_sso_does_not_auto_provision_by_default() {
        assert!(!MemberAuthConfig::default().auto_provision);
    }

    /// A sign-up waiting for approval gets its own page, not a refusal.
    #[tokio::test]
    async fn a_pending_signup_gets_the_waiting_page() {
        let mount = Mount {
            path: "/".into(),
            login: "/login".into(),
            error_url: None,
        };
        let resp = sso_error(SsoFailure::Pending, &mount);
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("<h1>Waiting for approval</h1>"), "{html}");
        assert!(
            html.contains("waiting for approval. You can sign in once"),
            "{html}"
        );
    }

    /// #2144: the SSO error page passes a strict CSP: no style attribute,
    /// and its `<style>` carries the request's nonce.
    #[tokio::test]
    async fn sso_error_page_passes_a_strict_csp() {
        use crate::middleware::csp_nonce::{CspNonceLayer, CspNonceRouterExt as _, Nonce};
        use tower::ServiceExt as _;
        let app = axum::Router::new()
            .route(
                "/",
                axum::routing::get(|axum::Extension(n): axum::Extension<Nonce>| async move {
                    let mount = Mount {
                        path: "/".into(),
                        login: "/login".into(),
                        error_url: None,
                    };
                    let mut resp = sso_error(SsoFailure::Malformed, &mount);
                    resp.headers_mut()
                        .insert("x-nonce", n.value().parse().unwrap());
                    resp
                }),
            )
            .csp_nonce(CspNonceLayer::default());
        let req = axum::http::Request::new(Body::empty());
        let resp = app.oneshot(req).await.unwrap();
        let nonce = resp.headers()["x-nonce"].to_str().unwrap().to_owned();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(!html.contains(" style="), "{html}");
        assert!(
            html.contains(&format!(r#"<style nonce="{nonce}">"#)),
            "{html}"
        );
    }

    // ---- external_base (pure) ---------------------------------------

    fn parts_with(headers: &[(&str, &str)]) -> Parts {
        let mut b = axum::http::Request::builder().uri("/auth/sso/google/callback");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(()).unwrap().into_parts().0
    }

    /// A client can't pick the `redirect_uri` host with forwarded headers (#1842).
    #[test]
    fn external_base_ignores_forwarded_headers_from_an_untrusted_peer() {
        let parts = parts_with(&[
            ("x-forwarded-proto", "http"),
            ("x-forwarded-host", "evil.example.com"),
            ("host", "gym.example.com"),
        ]);
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("https://gym.example.com")
        );
    }

    #[test]
    fn external_base_honors_forwarded_headers_from_a_trusted_proxy() {
        let mut parts = parts_with(&[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "g.example.com"),
            ("host", "internal:8080"),
        ]);
        parts
            .extensions
            .insert(crate::middleware::real_ip::TrustedRealIp(
                [203, 0, 113, 9].into(),
            ));
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("https://g.example.com")
        );
    }

    #[test]
    fn external_base_localhost_defaults_to_http() {
        let parts = parts_with(&[("host", "downtown.localhost:8080")]);
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("http://downtown.localhost:8080")
        );
    }

    /// A public host that only contains `localhost` stays https.
    #[test]
    fn external_base_localhost_lookalike_stays_https() {
        for host in [
            "localhost.evil.com",
            "notlocalhost.com:8443",
            "127.evil.com",
        ] {
            assert_eq!(
                external_base(&parts_with(&[("host", host)])).as_deref(),
                Some(format!("https://{host}").as_str()),
                "{host}"
            );
        }
        let parts = parts_with(&[("host", "127.0.0.1:8080")]);
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("http://127.0.0.1:8080")
        );
    }

    #[test]
    fn external_base_public_host_defaults_to_https() {
        let parts = parts_with(&[("host", "gym.example.com")]);
        assert_eq!(
            external_base(&parts).as_deref(),
            Some("https://gym.example.com")
        );
    }

    /// The `redirect_uri` never takes userinfo from the Host (#2173).
    #[test]
    fn external_base_refuses_a_host_with_userinfo() {
        for host in ["good.com:1@evil.com:2", "good.com@evil.com"] {
            assert_eq!(
                external_base(&parts_with(&[("host", host)])),
                None,
                "{host}"
            );
        }
        let mut parts = parts_with(&[("x-forwarded-host", "a@evil.com"), ("host", "gym.test")]);
        parts
            .extensions
            .insert(crate::middleware::real_ip::TrustedRealIp(
                [203, 0, 113, 9].into(),
            ));
        assert_eq!(external_base(&parts), None);
    }

    /// #2251 — logout clears the member cookie at the path SSO minted it with.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn logout_clears_the_cookie_where_it_was_minted() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<User>(&pool)
            .await
            .unwrap();
        let mut user = crate::testkit::user();
        user.insert(&pool).await.unwrap();
        let org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::Set(1);
            o.path_prefix = Some("/acme".into());
        });
        let path_of = |cookie: &str| {
            cookie
                .split("; ")
                .find_map(|a| a.strip_prefix("Path="))
                .map(str::to_owned)
        };
        let minted = Mount::at(&org, "/acme/auth/sso/corp/callback", "/auth")
            .mint_cookie(
                &secret(),
                &user,
                &crate::core::tenant::TenantSlug::new(1, "acme"),
                60,
            )
            .unwrap();
        let cleared = logout_at(&pool, &user, &org, "/acme/logout").await.unwrap();
        assert_eq!(path_of(&minted).as_deref(), Some("/acme"));
        assert_eq!(path_of(&cleared), path_of(&minted));
        // An app's own sign-in page mints on the same path, bound to the org.
        let own = mint_cookie_for(&secret(), &user, &org, "/acme/login", 60).unwrap();
        assert_eq!(path_of(&own), path_of(&cleared));
        let value = own.split(['=', ';']).nth(1).unwrap();
        let tenant = crate::core::tenant::TenantSlug::of(&org).unwrap();
        assert!(decode(&secret(), &tenant, value).is_ok());
        let by_host = mint_cookie_for(&secret(), &user, &org, "/login", 60).unwrap();
        assert_eq!(path_of(&by_host).as_deref(), Some("/"));
    }

    /// Under a path prefix, `?next` must stay under it.
    #[test]
    fn a_prefix_mount_lands_only_under_its_prefix() {
        let at = |path: &str| Mount {
            path: path.into(),
            login: "/auth".into(),
            error_url: None,
        };
        assert_eq!(
            at("/acme").next("/acme/dash").as_deref(),
            Some("/acme/dash")
        );
        assert_eq!(at("/acme").next("/acme").as_deref(), Some("/acme"));
        assert_eq!(at("/acme").next("/globex/dash"), None);
        assert_eq!(at("/acme").next("/acmex"), None);
        // What a browser resolves to another tenant's page.
        for out in [
            "/acme/../globex/x",
            "/acme/%2e%2e/globex/x",
            "/acme/..\\globex/x",
            "/acme/%2E./globex",
        ] {
            assert_eq!(at("/acme").next(out), None, "{out}");
        }
        assert_eq!(
            at("/").next("/globex/dash").as_deref(),
            Some("/globex/dash")
        );
        assert_eq!(at("/").next("//evil.example"), None);
    }

    // ---- safe_landing -----------------------------------------------

    #[test]
    fn safe_landing_only_allows_same_origin_paths() {
        assert_eq!(safe_landing(Some("/dashboard"), "/"), "/dashboard");
        assert_eq!(safe_landing(Some("//evil.com"), "/"), "/");
        assert_eq!(safe_landing(Some("https://evil.com"), "/"), "/");
        assert_eq!(safe_landing(None, "/home"), "/home");
        // The case the hand-rolled version accepted: starts with `/`,
        // is not `//`, and the browser rewrites `\` to `/` so it
        // leaves as protocol-relative `//evil.com/x` (#1526).
        assert_eq!(safe_landing(Some("/\\evil.com/x"), "/"), "/");
        assert_eq!(safe_landing(Some("/%5Cevil.com/x"), "/"), "/");
    }

    #[test]
    fn redirect_with_cookie_rejects_bad_header_bytes_without_panicking() {
        let resp = redirect_with_cookie("https://idp.test/auth\n?x=1", "f=1; Path=/");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(resp.headers().get(header::LOCATION).is_none());
        let ok = redirect_with_cookie("https://idp.test/auth", "f=1; Path=/");
        assert_eq!(ok.status(), StatusCode::SEE_OTHER);
    }
}
