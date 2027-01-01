//! Tenant-aware admin: wraps `rustango-admin` with per-request
//! resolver dispatch.
//!
//! ```ignore
//! let app = Router::new()
//!     .nest("/operator", rustango::admin::router(pools.registry().clone()))
//!     .merge(crate::tenancy::admin::TenantAdminBuilder::new(
//!         pools.clone(),
//!         registry_url,
//!         ChainResolver::standard("app.example.com"),
//!     ).read_only(["audit_log"]).with_session(secret).build());
//! ```
//!
//! Per request:
//!
//! 1. The resolver runs against the request parts and the registry.
//! 2. No tenant means 404.
//! 3. Otherwise `TenantPools::scoped_pool` gives a pool for that
//!    tenant. Database-mode tenants reuse a cached pool. Schema-mode
//!    Postgres tenants get a short-lived pool with `search_path`
//!    already set, dropped when the request ends.
//! 4. A one-shot `rustango-admin` router runs on that pool and its
//!    response is returned as-is.
//!
//! Resolution is cached (see `super::resolver_cache`), so the
//! registry lookup is not per request.
//!
//! ## Per-tenant auth
//!
//! `build()` needs an auth choice: `with_session(SessionSecret)`, or
//! `without_auth("reason")` for a demo or trusted intranet. With a session:
//!
//! * Anonymous traffic is redirected to `/__login`.
//! * `POST /__login` checks the password on the resolved
//!   tenant's pool and issues a signed cookie.
//! * Superusers get the full read/write admin.
//! * Everyone else gets a read-only admin: lists and detail pages
//!   render, mutating routes 403, write buttons are hidden.
//!
//! Keeping the operator UI off the apex is still the caller's job;
//! dispatch on host, as `multitenant_demo` does.

#[cfg(feature = "totp")]
use super::console_totp;
#[cfg(feature = "totp")]
use super::console_totp::Page;
use super::impersonation_handoff::JtiBlacklist;
#[cfg(feature = "sso")]
use super::member_auth;
use super::server::LinkApex;
#[cfg(feature = "admin-sso")]
use super::sso;
use crate::admin::session::AdminSession;
use crate::admin::{session, ActionPerm};
use crate::auth::jti_store::JtiStore;
use crate::auth::login_throttle::{ClientIp, LoginRefused, LoginScope};
#[cfg(feature = "sso")]
use crate::auth::sso::approval;
#[cfg(feature = "admin-sso")]
use crate::auth::sso::policy::TenantSettings;
use crate::auth::{password_validators, passwords, signed_cookie};
use crate::core::{Model, UserId};
use crate::forms::csrf::{self, CsrfConfig};
use crate::http::{cookies, error_pages, local_path};
use crate::middleware::csp_nonce;
use crate::orm::audit::AuditSource;
use crate::orm::signals::auth::meta_of;
use crate::styles;
use chrono::Utc;
use std::marker::PhantomData;
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, Request, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::Router;
use tera::{Context, Tera};
use tower::ServiceExt;
use tracing::warn;

use super::auth::User;
pub use super::console_access::ConsoleAccess;
use super::console_access::{session_cookie, ConsoleRefused, ConsoleSignIn};
use super::extractors::TenantRejection;
use super::operator_console::flash;
use super::pools::TenantPools;
use super::resolver::OrgResolver;
use super::routes::{RouteConfig, TenantPage};
use super::tenant_console::{self, TenantSessionPayload};
use super::{branding, console_access, first_admin, password, routes, TenancyError};
use crate::admin::access::{AccessRefused, AdminGrant, SignedIn};
use crate::auth::signed_cookie::{console_cookie, sets_cookie, Idle, IdleLimit};
use crate::core::tenant::TenantSlug;
use crate::core::tenant::{Org, RequestTenant};
use crate::http::api_errors::ApiError;
use crate::sql::Pool;
use crate::storage::BoxedStorage;

/// Builder for the tenant-aware admin router.
///
/// Generic over the backend, defaulting to Postgres so existing call
/// sites need no turbofish. `TenantAdminBuilder<sqlx::Sqlite>` and
/// `TenantAdminBuilder<sqlx::MySql>` work too.
///
/// Schema mode is Postgres-only: on another backend
/// `TenantPools::scoped_pool` rejects a schema-mode tenant, so
/// that arm is never reached.
///
/// `build()` exists only once auth is chosen, with [`Self::with_session`]
/// or [`Self::without_auth`]:
///
/// ```compile_fail
/// # use rustango::tenancy::{admin::TenantAdminBuilder, HeaderResolver, TenantPools};
/// # fn f(pools: std::sync::Arc<TenantPools<rustango::sql::sqlx::Sqlite>>) {
/// let _ = TenantAdminBuilder::new(pools, "sqlite::memory:", HeaderResolver::default()).build();
/// # }
/// ```
pub struct TenantAdminBuilder<DB: TenantDb, A = AuthUnset> {
    pools: Arc<TenantPools<DB>>,
    registry_url: String,
    resolver: Arc<dyn OrgResolver>,
    show_only: Option<Vec<String>>,
    read_only: Vec<String>,
    auth: A,
    jti_store: Option<Arc<dyn JtiStore>>,
    actions: Vec<RegisteredAction>,
    title: Option<String>,
    subtitle: Option<String>,
    brand_storage: Option<BoxedStorage>,
    /// URL prefixes. Defaults to `RouteConfig::default()`.
    routes: Arc<RouteConfig>,
    link_apex: LinkApex,
    /// Who may enter, checked at sign-in and on each request.
    console_access: ConsoleAccess,
    _phantom: PhantomData<DB>,
}

/// A [`TenantAdminBuilder`] whose auth is not chosen yet: it cannot `build()`.
#[non_exhaustive]
pub struct AuthUnset;

/// A [`TenantAdminBuilder`] whose auth is chosen: a session, or none on purpose.
pub struct AuthChosen(AuthMode);

enum AuthMode {
    Session(TenantSessionConfig),
    /// No auth, with the app's reason.
    Open(&'static str),
}

/// One registered admin action. Re-applied on every request, when the
/// inner admin router is built for the resolved tenant.
#[derive(Clone)]
struct RegisteredAction {
    table: &'static str,
    name: &'static str,
    perm: ActionPerm,
    handler: crate::admin::ActionFn,
}

struct TenantSessionConfig {
    secret: tenant_console::SessionSecret,
    tera: Tera,
    /// Used handoff tokens and ended impersonations, in the registry by default.
    jti: JtiBlacklist,
    /// Where an ended impersonation goes back to.
    link_apex: LinkApex,
    /// Who may enter, checked at sign-in and on each request.
    console_access: ConsoleAccess,
}

/// The tenant login and change-password templates, by name.
pub(crate) const TENANT_TEMPLATES: &[(&str, &str)] = &[
    styles::THEME_HEAD,
    styles::THEME_TOKENS,
    // The sign-in layout the bare admin's login uses too.
    (
        "_auth_base.html",
        include_str!("../admin/templates/_auth_base.html"),
    ),
    (
        "_icons.html",
        include_str!("../admin/templates/_icons.html"),
    ),
    (
        "_theme_toggle.html",
        include_str!("../admin/templates/_theme_toggle.html"),
    ),
    (
        "_password_field.html",
        include_str!("../admin/templates/_password_field.html"),
    ),
    (
        "_sso_buttons.html",
        include_str!("../admin/templates/_sso_buttons.html"),
    ),
    (
        "_login_error.html",
        include_str!("../admin/templates/_login_error.html"),
    ),
    (
        "_totp_attrs.html",
        include_str!("../admin/templates/_totp_attrs.html"),
    ),
    (
        "_tenant_base.html",
        include_str!("templates/_tenant_base.html"),
    ),
    (
        "_tenant_messages.html",
        include_str!("templates/_tenant_messages.html"),
    ),
    (
        "tenant_login.html",
        include_str!("templates/tenant_login.html"),
    ),
    (
        "tenant_change_password.html",
        include_str!("templates/tenant_change_password.html"),
    ),
    (
        "tenant_login_totp.html",
        include_str!("templates/tenant_login_totp.html"),
    ),
    (
        "tenant_totp.html",
        include_str!("templates/tenant_totp.html"),
    ),
    (
        "tenant_pending_signups.html",
        include_str!("templates/tenant_pending_signups.html"),
    ),
];

/// The tenant admin's login and change-password pages.
pub(crate) fn tenant_tera() -> Tera {
    // `_auth_base.html` includes `_theme_head.html`, so the partial
    // must be in the same registry or the login page comes out blank.
    crate::templates::extensions::builtin_html_tera(TENANT_TEMPLATES.iter().copied())
        .expect("tenant admin templates parse")
}

impl<DB: TenantDb> TenantAdminBuilder<DB> {
    /// Build a tenant-aware admin handler.
    ///
    /// `registry_url` is used to open short-lived schema-mode admin
    /// pools. Database-mode tenants get their pool from `TenantPools`
    /// instead, so any valid URL will do if you have only those.
    #[must_use]
    pub fn new(
        pools: Arc<TenantPools<DB>>,
        registry_url: impl Into<String>,
        resolver: impl OrgResolver,
    ) -> Self {
        Self {
            pools,
            registry_url: registry_url.into(),
            resolver: Arc::new(resolver),
            show_only: None,
            read_only: Vec::new(),
            auth: AuthUnset,
            jti_store: None,
            actions: Vec::new(),
            title: None,
            subtitle: None,
            brand_storage: None,
            routes: Arc::new(RouteConfig::default()),
            link_apex: LinkApex::default(),
            console_access: ConsoleAccess::default(),
            _phantom: PhantomData,
        }
    }
}

impl<DB: TenantDb, A> TenantAdminBuilder<DB, A> {
    /// The apex an ended impersonation goes back to, the one the server
    /// dispatches on. Default: `RUSTANGO_APEX_DOMAIN` / settings.
    #[must_use]
    pub(crate) fn link_apex(mut self, apex: LinkApex) -> Self {
        self.link_apex = apex;
        self
    }

    /// Who may enter the admin; default [`ConsoleAccess::AccessAdmin`]. Others
    /// get a 403, and no session when their sign-in lands on the admin.
    #[must_use]
    pub fn console_access(mut self, rule: ConsoleAccess) -> Self {
        self.console_access = rule;
        self
    }

    /// Shortcut for [`Self::console_access`]: `true` is [`ConsoleAccess::AccessAdmin`],
    /// `false` [`ConsoleAccess::AnyActiveUser`].
    #[must_use]
    pub fn require_access_admin(self, required: bool) -> Self {
        self.console_access(ConsoleAccess::from_required(required))
    }

    /// Override the default URL prefixes. If your app also mounts the
    /// operator console, give it the same `RouteConfig` so both sides
    /// agree on `/login`, `/admin` and the rest.
    #[must_use]
    pub fn routes(mut self, routes: RouteConfig) -> Self {
        self.routes = Arc::new(routes);
        self
    }

    /// Set the display name shown in the admin sidebar header.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set an optional subtitle shown below the title.
    #[must_use]
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    /// Choose where per-tenant brand assets are stored: any
    /// [`BoxedStorage`], such as `LocalStorage`, `S3Storage` or
    /// `InMemoryStorage` for tests.
    ///
    /// If the backend returns a URL from `Storage::url`, `<img src>`
    /// points straight at it and nothing proxies through this process.
    /// The default is [`super::branding::default_brand_storage`].
    #[must_use]
    pub fn brand_storage(mut self, storage: BoxedStorage) -> Self {
        self.brand_storage = Some(storage);
        self
    }

    /// Where used handoff tokens (impersonation, central SSO) and ended
    /// impersonations are kept. The default is [`DbJtiStore`](super::DbJtiStore) on the
    /// registry; pass another shared store such as Redis to replace it.
    /// Call it before or after [`Self::with_session`]; without a session it has no use.
    #[must_use]
    pub fn impersonation_jti_store(mut self, store: Arc<dyn JtiStore>) -> Self {
        self.jti_store = Some(store);
        self
    }

    /// Restrict the admin to these tables. Same semantics as
    /// `crate::admin::Builder::show_only`.
    #[must_use]
    pub fn show_only<I, S>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.show_only = Some(tables.into_iter().map(Into::into).collect());
        self
    }

    /// Mark these tables read-only. Same semantics as
    /// `crate::admin::Builder::read_only`.
    #[must_use]
    pub fn read_only<I, S>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.read_only.extend(tables.into_iter().map(Into::into));
        self
    }

    /// Register a custom bulk action. Same semantics as
    /// [`crate::admin::Builder::register_action`]; the handler writes in
    /// a transaction on the resolved tenant's pool, search_path already
    /// scoped to the tenant's schema, and [`ActionCtx::org`](crate::admin::ActionCtx::org)
    /// is that tenant.
    #[must_use]
    pub fn register_action<F>(
        mut self,
        model_table: &'static str,
        action_name: &'static str,
        perm: ActionPerm,
        handler: F,
    ) -> Self
    where
        F: for<'a> Fn(crate::admin::ActionCtx<'a>) -> crate::admin::AdminActionFuture<'a>
            + Send
            + Sync
            + 'static,
    {
        self.actions.push(RegisteredAction {
            table: model_table,
            name: action_name,
            perm,
            handler: Arc::new(handler),
        });
        self
    }
}

impl<DB: TenantDb> TenantAdminBuilder<DB> {
    /// Turn on per-tenant auth. Anonymous traffic goes to `/__login`,
    /// which checks credentials against `rustango_users` in the
    /// resolved tenant. Non-superusers get a read-only admin.
    ///
    /// You can share the `SessionSecret` with the operator console;
    /// the two use different cookie names.
    ///
    /// `build()` needs this or [`Self::without_auth`].
    #[must_use]
    pub fn with_session(
        self,
        secret: tenant_console::SessionSecret,
    ) -> TenantAdminBuilder<DB, AuthChosen> {
        let session = TenantSessionConfig {
            secret,
            tera: tenant_tera(),
            // Shared and durable by default: an ended impersonation stays
            // ended on every replica and after a restart.
            jti: JtiBlacklist::with_store(super::used_jti::default_store(
                self.pools.registry_pool(),
            )),
            link_apex: LinkApex::default(),
            console_access: ConsoleAccess::default(),
        };
        self.choose(AuthMode::Session(session))
    }

    /// Serve the admin with no auth: any visitor on a tenant host can read
    /// and write that tenant's data. For demos and trusted intranets only;
    /// `reason` is logged at `build()`.
    ///
    /// # Panics
    /// If `reason` is blank.
    #[must_use]
    pub fn without_auth(self, reason: &'static str) -> TenantAdminBuilder<DB, AuthChosen> {
        assert!(
            !reason.trim().is_empty(),
            "TenantAdminBuilder::without_auth: say why the tenant admin needs no auth"
        );
        self.choose(AuthMode::Open(reason))
    }

    fn choose(self, auth: AuthMode) -> TenantAdminBuilder<DB, AuthChosen> {
        TenantAdminBuilder {
            pools: self.pools,
            registry_url: self.registry_url,
            resolver: self.resolver,
            show_only: self.show_only,
            read_only: self.read_only,
            auth: AuthChosen(auth),
            jti_store: self.jti_store,
            actions: self.actions,
            title: self.title,
            subtitle: self.subtitle,
            brand_storage: self.brand_storage,
            routes: self.routes,
            link_apex: self.link_apex,
            console_access: self.console_access,
            _phantom: PhantomData,
        }
    }
}

impl<DB: TenantDb> TenantAdminBuilder<DB, AuthChosen> {
    /// Build the tenant-aware `axum::Router`. Catches every request
    /// via a fallback handler — mount it under whatever prefix you
    /// want via `Router::nest`.
    ///
    /// # Panics
    /// On the prod tier, when the resolver is an open
    /// [`HeaderResolver`](crate::tenancy::HeaderResolver) (no allow list),
    /// or the `impersonation_jti_store` is in-memory.
    #[must_use]
    pub fn build(self) -> Router {
        super::resolver::assert_boot_safe(&*self.resolver, "TenantAdminBuilder::build");
        let pools = self.pools;
        let registry_url = Arc::new(self.registry_url);
        let resolver = self.resolver;
        let show_only = Arc::new(self.show_only);
        let read_only = Arc::new(self.read_only);
        let jti_store = self.jti_store;
        let session = match self.auth.0 {
            AuthMode::Session(s) => Some(s),
            AuthMode::Open(reason) => {
                warn!(
                    target: "rustango::tenancy::admin",
                    reason,
                    "the tenant admin has no auth: any visitor on a tenant host can read and write it",
                );
                if jti_store.is_some() {
                    warn!(
                        target: "rustango::tenancy::admin",
                        "impersonation_jti_store is unused: the tenant admin has no with_session",
                    );
                }
                None
            }
        };
        let link_apex = self.link_apex;
        let console_access = self.console_access;
        if console_access == ConsoleAccess::AnyActiveUser && session.is_some() {
            warn!(
                target: "rustango::tenancy::admin",
                "console access is AnyActiveUser: every active tenant user can enter the admin",
            );
        }
        if let Some(s) = jti_store.as_deref() {
            crate::auth::jti_store::require_shared_store(
                s,
                "TenantAdminBuilder::build: impersonation_jti_store",
            );
        }
        let session = session.map(|mut s| {
            if let Some(store) = jti_store {
                s.jti = JtiBlacklist::with_store(store);
            }
            s.link_apex = link_apex;
            s.console_access = console_access;
            Arc::new(s)
        });
        let actions = Arc::new(self.actions);
        let title = Arc::new(self.title);
        let subtitle = Arc::new(self.subtitle);
        // Brand storage: explicit injection via `brand_storage(...)`,
        // or default to a `LocalStorage` rooted at
        // `RUSTANGO_BRAND_STORAGE_DIR` (default `./var/brand`). The
        // same backend serves both the operator console and the
        // tenant admin's `<brand_url>/{slug}/{filename}` fallback.
        let brand_storage: BoxedStorage = self
            .brand_storage
            .unwrap_or_else(branding::default_brand_storage);
        let routes = self.routes;
        // Built once: each request brings its own pool, perms and branding.
        let admin_router = crate::admin::per_request_router(&routes.audit_url);

        // CSRF on every tenant admin write: tenant hosts are
        // same-site, so `SameSite=Lax` lets `t02` post to `t01`. Same
        // pair as the console: the layer checks token and Origin, and
        // inside it `csrf_context` sets the token every form renders.
        // `layer`, not `route_layer`: everything here is the fallback.
        // The sign-in forms check the token themselves, to show an expired
        // form again instead of the layer's 403.
        let mut csrf_config = CsrfConfig::default();
        if session.is_some() {
            csrf_config = csrf_config.exempt_path(TenantPage::Login.mount(&routes).path());
            #[cfg(feature = "totp")]
            {
                csrf_config = csrf_config.exempt_path(TenantPage::LoginTotp.mount(&routes).path());
            }
        }
        let router = Router::new().fallback(move |req: Request<Body>| {
            let pools = pools.clone();
            let registry_url = registry_url.clone();
            let resolver = resolver.clone();
            let show_only = show_only.clone();
            let read_only = read_only.clone();
            let session = session.clone();
            let actions = actions.clone();
            let title = title.clone();
            let subtitle = subtitle.clone();
            let brand_storage = brand_storage.clone();
            let routes = routes.clone();
            let admin_router = admin_router.clone();
            // Boxed: the full handler future is deep enough to overflow the
            // compiler's layout query when every feature is on.
            async move {
                let mut active = None;
                let mut resp = Box::pin(handle_request::<DB>(
                    req,
                    admin_router,
                    &pools,
                    &registry_url,
                    &*resolver,
                    &show_only,
                    &read_only,
                    session.as_deref(),
                    &actions,
                    title.as_deref().as_deref(),
                    subtitle.as_deref().as_deref(),
                    &brand_storage,
                    &routes,
                    &mut active,
                ))
                .await;
                if let (Some(active), Some(cfg)) = (active, session.as_deref()) {
                    active.renew(&mut resp, &cfg.secret);
                }
                resp
            }
        });
        error_pages::own_pages(
            router
                .layer(axum::middleware::from_fn(
                    crate::admin::csrf_context::csrf_context,
                ))
                .layer(csrf::layer_with_session_policy(csrf_config)),
        )
    }
}

/// The 403 for a signed-in user the console's access rule keeps out.
fn access_refusal(refused: &AccessRefused) -> Response {
    forbidden(refused.message())
}

/// A 403 with `msg` for both the HTML error page and API clients.
fn forbidden(msg: impl Into<String>) -> Response {
    let msg = msg.into();
    (
        StatusCode::FORBIDDEN,
        crate::http::error_pages::Message::new(msg.clone()),
        ApiError::forbidden(msg),
    )
        .into_response()
}

async fn handle_request<DB: TenantDb>(
    req: Request<Body>,
    admin_router: Router,
    pools: &Arc<TenantPools<DB>>,
    registry_url: &str,
    resolver: &dyn OrgResolver,
    show_only: &Option<Vec<String>>,
    read_only: &[String],
    session: Option<&TenantSessionConfig>,
    actions: &[RegisteredAction],
    title: Option<&str>,
    subtitle: Option<&str>,
    brand_storage: &BoxedStorage,
    routes: &RouteConfig,
    // Set when the answer must carry a renewed session cookie.
    active: &mut Option<ActiveSession>,
) -> Response {
    // `registry_url` is unused now that schema-mode pool
    // construction lives on `TenantPools<Postgres>::scoped_pool`.
    // Kept in the signature so the published `TenantAdminBuilder::new`
    // contract is unchanged.
    let _ = registry_url;
    // Public brand assets at `<brand_url>/{slug}/{filename}`, served before
    // the resolver so any host reaches them; a path-prefix tenant's
    // `<prefix><brand_url>` is served after it resolves (below).
    if let Some(resp) = brand_response(req.uri().path(), routes, brand_storage).await {
        return resp;
    }
    if let Some(resp) = admin_asset_response(req.uri().path(), routes) {
        return resp;
    }

    let (mut parts, body) = req.into_parts();
    let registry = super::TenantRegistry::new(pools.registry_pool());
    let org = match resolver.resolve_in(&parts, &registry).await {
        Ok(Some(o)) => o,
        Ok(None) => return (StatusCode::NOT_FOUND, "tenant not found").into_response(),
        Err(e) => return TenantRejection::page("tenancy::admin::resolve", e),
    };

    // A path-prefix tenant's admin lives under its prefix.
    // Cookies are scoped the same way, so they keep apart too.
    let cookie_path = routes::cookie_path(&org, parts.uri.path());
    let prefixed;
    let routes = if cookie_path == "/" {
        routes
    } else {
        prefixed = routes.under_prefix(cookie_path);
        // On the apex only the prefix reaches the tenant, so its brand URL carries it.
        if let Some(resp) = brand_response(parts.uri.path(), &prefixed, brand_storage).await {
            return resp;
        }
        if let Some(resp) = admin_asset_response(parts.uri.path(), &prefixed) {
            return resp;
        }
        &prefixed
    };

    // A schema-mode PG tenant gets a short-lived pool with
    // `search_path` already set; a database-mode tenant gets a cheap
    // clone of its cached pool. Schema mode on another backend errors.
    // The request's stored pool when the dispatcher resolved this org.
    let lookup = pools.scoped_pool(&org);
    let pool = match crate::core::tenant::RequestPool::get_or_lookup(
        &parts.extensions,
        &org,
        lookup,
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return TenantRejection::page("tenancy::admin::pool", e),
    };

    // What this request may do: the rule's verdict, or `Ungated` under `without_auth`.
    let grant: AdminGrant;
    // Who the session acts as: the chrome, the audit source and the
    // impersonation banner all come from it.
    let mut actor: Option<SessionActor> = None;
    #[cfg(feature = "totp")]
    let session_iat: i64;
    if let Some(cfg) = session {
        let path = parts.uri.path().to_owned();
        let method = parts.method.clone();

        // The only way to a page outside `admin_url`: the server mounts
        // every `TenantPage`, and an app's router hides any other address.
        let page = TenantPage::at(routes, &path);
        let is = |p: TenantPage| page.is_some_and(|(at, _)| at == p);
        // Public surface: login, logout, static assets.
        if page == Some((TenantPage::Static, "rustango.png")) {
            return rustango_png_response();
        }
        // Favicon. A square `icon.png`, not `.ico`: the shipped .ico
        // wraps a non-square image and renders poorly.
        if page == Some((TenantPage::Static, "icon.png")) {
            return crate::server::welcome::icon_png_response();
        }
        // Impersonation handoff. Redeem the console's signed token,
        // set a host-scoped cookie, and redirect to the admin index.
        // `JtiBlacklist` makes the token single use.
        if is(TenantPage::ImpersonationHandoff) && method == Method::GET {
            return redeem_impersonation_handoff(
                &org,
                cfg,
                routes,
                cookie_path,
                parts.uri.query(),
                &pools.registry_pool(),
            )
            .await
            .into_response();
        }
        // SSO (admin-sso) — multi-provider OpenID Connect / social OAuth.
        // `{login}/sso/{slug}` starts the handshake for one provider;
        // `{login}/sso/{slug}/callback` completes it. Both GET. The slug
        // resolves against the tenant's own `SsoProvider` rows first, then
        // the registry-wide `SharedSsoProvider` set.
        #[cfg(feature = "admin-sso")]
        if method == Method::GET {
            if let Some((TenantPage::Sso, rest)) = page {
                let registry_pool = pools.registry_pool();
                if let Some(slug) = rest.strip_suffix("/handoff") {
                    return sso::tenant_sso_handoff(
                        &org,
                        slug,
                        &cfg.secret,
                        &cfg.jti,
                        cfg.console_access,
                        &pool,
                        &registry_pool,
                        routes,
                        cookie_path,
                        &parts,
                    )
                    .await;
                }
                if let Some(slug) = rest.strip_suffix("/callback") {
                    return sso::tenant_sso_callback(
                        &org,
                        slug,
                        &cfg.secret,
                        cfg.console_access,
                        &pool,
                        &registry_pool,
                        routes,
                        cookie_path,
                        &parts,
                    )
                    .await;
                }
                if !rest.is_empty() && !rest.contains('/') {
                    return sso::tenant_sso_begin(
                        &org,
                        rest,
                        &cfg.secret,
                        &pool,
                        &registry_pool,
                        routes,
                        cookie_path,
                        &parts,
                    )
                    .await;
                }
            }
        }
        // A first admin's set-password link: anonymous, the link is the credential.
        if is(TenantPage::ChangePassword) {
            if let Some(query) = parts.uri.query().filter(|q| first_admin::is_link_query(q)) {
                let link = first_admin::signed_link(query);
                let form_action = format!("{path}?{query}");
                return set_password(
                    &org,
                    cfg,
                    &pool,
                    &pools.registry_pool(),
                    brand_storage,
                    routes,
                    &method,
                    &link,
                    &form_action,
                    &parts.headers,
                    &parts.extensions,
                    body,
                )
                .await;
            }
        }
        if is(TenantPage::Login) {
            return match method {
                Method::GET | Method::HEAD => {
                    #[cfg(feature = "admin-sso")]
                    let resp = {
                        let registry_pool = pools.registry_pool();
                        login_form(
                            &org,
                            cfg,
                            brand_storage,
                            routes,
                            cookie_path,
                            parts.uri.query(),
                            &parts.headers,
                            &parts.extensions,
                            &pool,
                            &registry_pool,
                        )
                        .await
                        .into_response()
                    };
                    #[cfg(not(feature = "admin-sso"))]
                    let resp = login_form(
                        &org,
                        cfg,
                        brand_storage,
                        routes,
                        cookie_path,
                        parts.uri.query(),
                        &parts.headers,
                        &parts.extensions,
                    )
                    .await
                    .into_response();
                    resp
                }
                Method::POST => {
                    login_submit(
                        &org,
                        cfg,
                        &pool,
                        &pools.registry_pool(),
                        routes,
                        cookie_path,
                        (&parts.uri, &parts.extensions),
                        parts.headers,
                        body,
                    )
                    .await
                }
                _ => wrong_method(PAGE_AND_FORM),
            };
        }
        #[cfg(feature = "totp")]
        if is(TenantPage::LoginTotp) {
            return match totp_page(
                &org,
                cfg,
                &pool,
                &pools.registry_pool(),
                routes,
                cookie_path,
                brand_storage,
            ) {
                Ok(page) => console_totp::code_step(page, &parts, body).await,
                Err(resp) => resp,
            };
        }
        if is(TenantPage::Logout) && method == Method::POST {
            use crate::orm::signals::auth::send_user_logged_out;
            use crate::orm::signals::auth::UserLoggedOutContext;
            // For the signal; a dead cookie still names its user's id.
            let uid = decode_session_user(&parts.headers, cfg, &org);
            let mut username = None;
            let meta = meta_of(&parts.uri, &parts.extensions, &parts.headers);
            // End the user's sessions everywhere. An impersonation logout
            // ends only that impersonation.
            end_impersonation_session(&parts.headers, cfg, &org).await;
            let revoked =
                match validate_session(&parts.headers, cfg, &org, &pool, &pools.registry_pool())
                    .await
                {
                    SessionCheck::Authenticated {
                        actor:
                            SessionActor::User {
                                id,
                                username: name,
                                sessions_revoked_at,
                                ..
                            },
                        payload,
                    } => {
                        username = Some(name);
                        signed_cookie::revoke_sessions::<User>(
                            &pool,
                            id,
                            sessions_revoked_at,
                            payload.iat,
                        )
                        .await
                        .map_err(TenancyError::from)
                    }
                    // Never report a logout that did not happen.
                    SessionCheck::Error(e) => Err(e),
                    _ => Ok(()),
                };
            if let Err(e) = revoked {
                warn!(target: "rustango::tenancy::admin", slug = %org.slug, error = %e, "logout revoke failed");
                return TenantRejection::page("tenancy::admin::logout", e);
            }
            send_user_logged_out(UserLoggedOutContext {
                source: "tenant_admin",
                user_id: uid,
                username,
                request: meta,
                tenant: Some(org.slug.clone()),
            })
            .await;
            return logout_response(routes, cookie_path);
        }
        // End-impersonation routes. Recognized
        // both with and without the configurable admin prefix
        // because the form action template emits the full path
        // (`{{ admin_prefix }}/__end-impersonation`) but a
        // direct API caller might POST to `/__end-impersonation`.
        let end_imp_full = format!("{}/__end-impersonation", routes.admin_url);
        if (path == end_imp_full || is(TenantPage::EndImpersonation)) && method == Method::POST {
            end_impersonation_session(&parts.headers, cfg, &org).await;
            return end_impersonation_response(cookie_path, &cfg.link_apex);
        }

        // Private surface — require a valid session cookie.
        match validate_session(&parts.headers, cfg, &org, &pool, &pools.registry_pool()).await {
            SessionCheck::Authenticated {
                actor: who,
                payload,
            } => {
                #[cfg(feature = "totp")]
                {
                    session_iat = payload.iat;
                }
                if let Some(limit) = routes.idle_limit() {
                    match limit.check(payload.seen, Utc::now().timestamp()) {
                        Idle::Ended => {
                            let to = tenant_login_url(&parts, routes, cookie_path);
                            return idle_sign_out(
                                limit,
                                &to,
                                &parts.headers,
                                &flash::Signer::tenant(&cfg.secret, &org),
                                cookie_path,
                            );
                        }
                        Idle::Stale => {
                            *active = Some(ActiveSession {
                                payload,
                                limit,
                                cookie_path: cookie_path.to_owned(),
                            });
                        }
                        Idle::Fresh => {}
                    }
                }
                actor = Some(who);
            }
            SessionCheck::Anonymous => {
                return Redirect::to(&tenant_login_url(&parts, routes, cookie_path))
                    .into_response();
            }
            SessionCheck::Error(e) => {
                return TenantRejection::page("tenancy::admin::session", e);
            }
        }

        // Self-serve change-password page. Lives
        // outside `admin_url` so the prefix-strip logic below
        // doesn't rewrite the path before we get here. Requires
        // an authenticated session (handled above) — anonymous
        // visitors are bounced to the login page.
        if is(TenantPage::ChangePassword) {
            // An impersonation has no tenant user; 0 matches no row.
            let (user_id, session_exp) = match &actor {
                Some(SessionActor::User { id, exp, .. }) => (*id, *exp),
                _ => (0, 0),
            };
            return match parts.method {
                Method::GET | Method::HEAD => {
                    change_password_form(&org, cfg, brand_storage, routes, parts.uri.query())
                        .into_response()
                }
                Method::POST => {
                    let ip = ClientIp::from_parts(&parts.extensions, &parts.headers);
                    change_password_submit(
                        &org,
                        cfg,
                        &pool,
                        routes,
                        cookie_path,
                        user_id,
                        session_exp,
                        &ip,
                        body,
                    )
                    .await
                }
                _ => wrong_method(PAGE_AND_FORM),
            };
        }
        // Before the access check, like the password page: a user who signs
        // in for app pages still enrols here.
        #[cfg(feature = "totp")]
        if is(TenantPage::AccountTotp) || is(TenantPage::AccountTotpDisable) {
            let (user_id, exp) = match &actor {
                Some(SessionActor::User { id, exp, .. }) => (*id, *exp),
                _ => (0, 0),
            };
            let session = super::console_totp::Session {
                user_id,
                exp,
                iat: session_iat,
            };
            return match totp_page(
                &org,
                cfg,
                &pool,
                &pools.registry_pool(),
                routes,
                cookie_path,
                brand_storage,
            ) {
                Ok(page) => console_totp::account(page, session, &parts, body).await,
                Err(resp) => resp,
            };
        }
        // Set by the session check above; fail closed should it not be.
        let Some(who) = actor.as_ref().map(SessionActor::signed_in) else {
            return access_refusal(&AccessRefused::by_rule(cfg.console_access));
        };
        grant = match crate::admin::access::resolve(
            cfg.console_access,
            who,
            &mut parts.extensions,
            &pool,
        )
        .await
        {
            Ok(g) => g,
            Err(AccessRefused::Unavailable(e)) => {
                let context = format!("tenant `{}`: permission lookup", org.slug);
                return ApiError::page_outage(&context, e);
            }
            Err(refused) => return access_refusal(&refused),
        };
        #[cfg(feature = "sso")]
        if path == pending_signups_url(routes) {
            let query = parts.uri.query().map(str::to_owned);
            return pending_signups(
                &org,
                cfg,
                brand_storage,
                routes,
                &pool,
                actor.as_ref(),
                &parts.method,
                query.as_deref(),
                body,
            )
            .await;
        }
    } else {
        grant = AdminGrant::Ungated;
    }

    // Someone signed in who may decide them: a superuser or an operator,
    // else the codename. A console without auth has no actor.
    #[cfg(feature = "sso")]
    let signups_link = actor.is_some() && grant.has(approval::APPROVE_SIGNUP_CODENAME);
    #[cfg(not(feature = "sso"))]
    let signups_link = false;
    let admin_state = inner_admin_state(
        pool.clone(),
        show_only,
        read_only,
        actions,
        title,
        subtitle,
        &org,
        brand_storage,
        actor.as_ref().and_then(SessionActor::impersonated_by),
        routes,
        signups_link,
    );

    // Strip the admin mount prefix so the inner router sees plain
    // `/{table}` paths. Login and logout go through the fallback and
    // carry no prefix.
    if let Some(stripped) = parts.uri.path().strip_prefix(routes.admin_url.as_str()) {
        let new_path = if stripped.is_empty() { "/" } else { stripped };
        let new_pq = if let Some(q) = parts.uri.query() {
            format!("{new_path}?{q}")
        } else {
            new_path.to_owned()
        };
        if let Ok(new_uri) = new_pq.parse::<Uri>() {
            parts.uri = new_uri;
        }
    }

    // Same two places the bare admin's `require_session` puts it:
    // request extensions (handlers, custom views) and the task-local
    // (chrome).
    let admin_session = actor.as_ref().map(SessionActor::admin_session);
    if let Some(sess) = &admin_session {
        parts.extensions.insert(sess.clone());
    }
    #[cfg(feature = "_dynmodels")]
    crate::__dynmodels::DdlTarget::offer(&mut parts.extensions, pools, &org, &pool);
    parts.extensions.insert(admin_state);
    parts.extensions.insert(grant);
    // Hooks bind the session, and an impersonation, to this tenant.
    parts
        .extensions
        .insert(TenantSlug::of(&org).map_or(RequestTenant::Unknown, RequestTenant::Tenant));
    let inner_req = Request::from_parts(parts, body);
    // Dispatch inside an `audit::with_source` scope so audited writes
    // pick up the signed-in user. With no session the source stays
    // `AuditSource::System`.
    let dispatch = async {
        match admin_router.oneshot(inner_req).await {
            Ok(r) => r,
            Err(_infallible) => unreachable!("axum::Router service is Infallible"),
        }
    };
    let audited = async {
        if let Some(who) = &actor {
            // Bound to this tenant, so work this request hands off does
            // not stamp it on other tenants' rows.
            crate::orm::audit::with_tenant_source(who.audit_source(), org.slug.clone(), dispatch)
                .await
        } else {
            dispatch.await
        }
    };
    let response = match admin_session {
        Some(sess) => session::CURRENT_SESSION.scope(sess, audited).await,
        None => audited.await,
    };

    // Schema-mode pool is dropped here when `pool` falls out of
    // scope; database-mode pools are reference-counted and stay
    // cached.
    drop(pool);
    response
}

// ----------------------------- session helpers

enum SessionCheck {
    Authenticated {
        actor: SessionActor,
        /// What the cookie says: its issued-at, so logout's cut-off covers
        /// it, and its last activity.
        payload: TenantSessionPayload,
    },
    Anonymous,
    Error(TenancyError),
}

/// Who a live session acts as. An impersonating operator is named by id
/// only: a tenant user can take any username.
#[derive(Debug)]
enum SessionActor {
    User {
        /// This tenant's `rustango_users.id`.
        id: i64,
        username: String,
        is_superuser: bool,
        /// The user's cut-off, for logout.
        sessions_revoked_at: Option<chrono::DateTime<Utc>>,
        /// When this session expires, Unix seconds.
        exp: i64,
    },
    /// An operator from the console's "Open admin as superuser".
    Operator { id: i64 },
}

impl SessionActor {
    /// Who this session is to the access rule.
    fn signed_in(&self) -> SignedIn {
        match self {
            Self::User {
                is_superuser: true, ..
            } => SignedIn::Superuser,
            Self::User { id, .. } => {
                SignedIn::Staff(crate::auth::grants::Holder::TenantUser(UserId::new(*id)))
            }
            Self::Operator { .. } => SignedIn::Operator,
        }
    }

    fn impersonated_by(&self) -> Option<i64> {
        match self {
            Self::User { .. } => None,
            Self::Operator { id } => Some(*id),
        }
    }

    /// The `source` audited writes record; the same as `updated_by`.
    fn audit_source(&self) -> AuditSource {
        self.admin_session().actor()
    }

    fn admin_session(&self) -> AdminSession {
        match self {
            Self::User {
                id,
                username,
                is_superuser,
                ..
            } => AdminSession::new(*id, username.clone(), *is_superuser),
            Self::Operator { id } => AdminSession::impersonation(*id),
        }
    }
}

/// The user id in a session cookie, for the logout signal; `None` for a
/// cookie this tenant did not sign or that expired.
fn decode_session_user(headers: &HeaderMap, cfg: &TenantSessionConfig, org: &Org) -> Option<i64> {
    let cookie_value = read_cookie(headers, tenant_console::COOKIE_NAME)?;
    let tenant = TenantSlug::of(org)?;
    tenant_console::decode(&cfg.secret, &tenant, &cookie_value)
        .ok()?
        .user_id()
        .map(UserId::get)
}

async fn validate_session(
    headers: &HeaderMap,
    cfg: &TenantSessionConfig,
    org: &Org,
    tenant_pool: &Pool,
    registry_pool: &Pool,
) -> SessionCheck {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let Some(cookie_value) = read_cookie(headers, tenant_console::COOKIE_NAME) else {
        return SessionCheck::Anonymous;
    };
    let Some(tenant) = TenantSlug::of(org) else {
        return SessionCheck::Anonymous;
    };
    let payload = match tenant_console::decode(&cfg.secret, &tenant, &cookie_value) {
        Ok(p) => p,
        Err(_) => return SessionCheck::Anonymous,
    };
    // An impersonation cookie from the operator console grants tenant
    // superuser. Re-check on every request that the operator still
    // exists, is active and has the same password.
    if let Some(operator_id) = payload.impersonated_by() {
        // No `sid` means an older cookie that no logout can revoke.
        let Some(sid) = payload.sid.as_deref() else {
            return SessionCheck::Anonymous;
        };
        match cfg.jti.session_ended(sid).await {
            Ok(false) => {}
            Ok(true) => return SessionCheck::Anonymous,
            // Not "ended": the cookie may still be good, so it is not dropped.
            Err(e) => {
                return SessionCheck::Error(TenancyError::Driver(sqlx::Error::Io(
                    std::io::Error::other(e),
                )))
            }
        }
        let ops: Vec<super::auth::Operator> = match super::auth::Operator::objects()
            .where_(super::auth::Operator::id.eq(operator_id))
            .fetch(registry_pool)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    target: "rustango::tenancy::admin",
                    operator_id,
                    error = %e,
                    "operator re-check failed during impersonation session validation",
                );
                return SessionCheck::Error(e.into());
            }
        };
        return match ops.into_iter().next() {
            Some(op)
                if op.active
                    && super::session::session_survives(
                        &cfg.secret,
                        &payload.pwf,
                        payload.iat,
                        &op.password_hash,
                        op.password_changed_at,
                        op.sessions_revoked_at,
                    ) =>
            {
                SessionCheck::Authenticated {
                    actor: SessionActor::Operator { id: operator_id },
                    payload,
                }
            }
            // Operator gone, deactivated, changed password or logged out → drop it.
            _ => SessionCheck::Anonymous,
        };
    }
    let Some(uid) = payload.user_id() else {
        return SessionCheck::Anonymous;
    };
    let users: Vec<User> = match User::objects()
        .where_(User::id.eq(uid.get()))
        .fetch(tenant_pool)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            warn!(
                target: "rustango::tenancy::admin",
                slug = %org.slug,
                error = %e,
                "tenant user lookup failed during session validation",
            );
            return SessionCheck::Error(e.into());
        }
    };
    let Some(user) = users.into_iter().next() else {
        return SessionCheck::Anonymous;
    };
    if !user.active {
        return SessionCheck::Anonymous;
    }
    // Invalidate sessions minted before the latest password change or logout.
    if !super::session::session_survives(
        &cfg.secret,
        &payload.pwf,
        payload.iat,
        &user.password_hash,
        user.password_changed_at,
        user.sessions_revoked_at,
    ) {
        return SessionCheck::Anonymous;
    }
    SessionCheck::Authenticated {
        actor: SessionActor::User {
            id: uid.get(),
            username: user.username,
            is_superuser: user.is_superuser,
            sessions_revoked_at: user.sessions_revoked_at,
            exp: payload.exp,
        },
        payload,
    }
}

/// A session whose cookie needs a new last-activity time.
struct ActiveSession {
    payload: TenantSessionPayload,
    limit: IdleLimit,
    cookie_path: String,
}

impl ActiveSession {
    /// Stamp activity now on the session cookie of `resp`, unless the page
    /// set its own. Sign-in time and expiry stay, so the session lives no
    /// longer and a logout still ends it.
    fn renew(mut self, resp: &mut Response, secret: &tenant_console::SessionSecret) {
        if sets_cookie(resp.headers(), tenant_console::COOKIE_NAME) {
            return;
        }
        self.payload.seen = IdleLimit::stamp(Some(self.limit));
        let left = self.payload.exp - Utc::now().timestamp();
        let value = tenant_console::encode(secret, &self.payload);
        let cookie = console_cookie(tenant_console::COOKIE_NAME, &value, &self.cookie_path, left);
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
}

/// To the sign-in page `to`, which says why. A script's request keeps the dead
/// cookie, so the next page load still learns the reason.
fn idle_sign_out(
    limit: IdleLimit,
    to: &str,
    headers: &HeaderMap,
    signer: &flash::Signer<'_>,
    cookie_path: &str,
) -> Response {
    let mut resp = signer.redirect(to, flash::Flash::Error(&limit.ended_message()));
    if error_pages::is_page_load(headers) {
        resp.headers_mut().append(
            header::SET_COOKIE,
            console_cookie(tenant_console::COOKIE_NAME, "", cookie_path, 0),
        );
    }
    resp
}

/// What a page with a form answers.
pub(super) const PAGE_AND_FORM: &str = "GET,HEAD,POST";

/// `405` with `allow`, the methods the page answers.
pub(super) fn wrong_method(allow: &'static str) -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, allow)],
        "method not allowed",
    )
        .into_response()
}

/// Read a small console form. These pages take a raw body, which axum's own
/// limit does not cover, and some answer before sign-in.
pub(super) async fn read_form<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    const MAX: usize = 64 * 1024;
    let bytes =
        match http_body_util::BodyExt::collect(http_body_util::Limited::new(body, MAX)).await {
            Ok(b) => b.to_bytes(),
            Err(e) if e.is::<http_body_util::LengthLimitError>() => {
                return Err(error_pages::with_page_words(
                    ApiError::too_large(Some(MAX)).into_response(),
                ))
            }
            Err(_) => return Err((StatusCode::BAD_REQUEST, "could not read body").into_response()),
        };
    serde_urlencoded::from_bytes(&bytes)
        .map_err(|_| (StatusCode::BAD_REQUEST, "malformed form").into_response())
}

/// The sign-in page that comes back to what `parts` asked for. With no page
/// to come back to it names none, so the landing rules decide.
fn tenant_login_url(parts: &Parts, routes: &RouteConfig, cookie_path: &str) -> String {
    let asked = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    match local_path::wanted_page(&parts.method, asked) {
        Some(page) => {
            let next = tenant_next(Some(page), routes, cookie_path)
                .unwrap_or_else(|| tenant_home(cookie_path));
            login_url_to(Some(&next), routes)
        }
        None => login_url_to(None, routes),
    }
}

/// The sign-in page carrying `next`.
fn login_url_to(next: Option<&str>, routes: &RouteConfig) -> String {
    match next {
        Some(n) => format!("{}?next={}", routes.login_url, urlencoding_lite(n)),
        None => routes.login_url.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn login_form(
    org: &Org,
    cfg: &TenantSessionConfig,
    brand_storage: &BoxedStorage,
    routes: &RouteConfig,
    cookie_path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    extensions: &Extensions,
    #[cfg(feature = "admin-sso")] tenant_pool: &Pool,
    #[cfg(feature = "admin-sso")] registry_pool: &Pool,
) -> Response {
    let mut next: Option<String> = None;
    let signer = flash::Signer::tenant(&cfg.secret, org);
    // Only a message this admin signed shows: a crafted link puts no text here.
    let error = query.and_then(|q| signer.read(&routes.login_url, q).error);
    if let Some(q) = query {
        for pair in q.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            if k == "next" {
                next = Some(url_decode_lite(v));
            }
        }
    }
    let mut ctx = Context::new();
    ctx.insert("tenant_slug", &org.slug);
    ctx.insert("tenant_name", org.display_label());
    // Empty without a `next`: the landing rules decide, not a made-up one.
    let next = tenant_next(next.as_deref(), routes, cookie_path);
    ctx.insert("next", next.as_deref().unwrap_or_default());
    ctx.insert("error", &error);
    // Only beside the refusal: a fresh sign-in starts empty.
    let username = error.as_ref().and_then(|_| flash::kept_username(headers));
    ctx.insert("username", &username);
    let field = super::login_field();
    ctx.insert("login_label", field.label());
    ctx.insert("login_input_type", field.input_type());
    ctx.insert("login_autocomplete", field.autocomplete());
    // Per-tenant brand, so even the login page shows the org's logo,
    // favicon, color, theme and name.
    ctx.insert("brand_name", org.brand_label());
    ctx.insert("brand_tagline", &org.brand_tagline);
    let brand_logo_url = routes.brand_asset_url(&org.slug, org.logo_path.as_deref(), brand_storage);
    ctx.insert("brand_logo_url", &brand_logo_url);
    let brand_favicon_url =
        routes.brand_asset_url(&org.slug, org.favicon_path.as_deref(), brand_storage);
    ctx.insert("brand_favicon_url", &brand_favicon_url);
    let theme_mode = org
        .theme_mode
        .as_deref()
        .and_then(branding::validate_theme_mode)
        .unwrap_or("auto");
    ctx.insert("theme_mode", theme_mode);
    let brand_css = branding::build_brand_css(org);
    ctx.insert("brand_css", &brand_css);
    // Login form action / static asset paths
    // come from RouteConfig so apps can flip to /login etc.
    ctx.insert("login_url", &routes.login_url);
    ctx.insert("static_url", &routes.static_url);
    for (k, v) in crate::styles::linked_vars(&routes.static_url) {
        ctx.insert(k, &v);
    }
    #[cfg(not(feature = "admin-sso"))]
    ctx.insert("login_facts", &tenant_login_facts(0));
    // SSO (admin-sso) — one button per enabled provider (the tenant's own
    // `SsoProvider` rows merged with the registry-wide shared set).
    #[cfg(feature = "admin-sso")]
    {
        // Unreadable: the server lets only superusers use a password, so
        // show the form as for `superusers_only`, and never auto-redirect.
        let settings = TenantSettings::load(tenant_pool)
            .await
            .unwrap_or_else(|_| TenantSettings::break_glass());
        let local = query.is_some_and(|q| q.split('&').any(|p| p == "local=1"));
        ctx.insert("password_form", &settings.shows_password_form(local));
        let mut providers = sso::list_enabled(tenant_pool, registry_pool, routes).await;
        // The SSO start seals the landing; pass on only one this tenant accepts.
        if let Some(n) = &next {
            let q = format!("?next={}", crate::http::url_codec::url_encode(n));
            for b in &mut providers {
                b.login_url.push_str(&q);
            }
        }
        let marked = cookies::cookie_from_headers(headers, sso::AUTO_COOKIE).is_some();
        if let Some(to) =
            sso::auto_redirect(&settings, &providers, query, error.is_some() || marked)
        {
            let mut resp = Redirect::to(&to).into_response();
            if let Ok(v) = HeaderValue::from_str(&sso::auto_cookie(cookie_path)) {
                resp.headers_mut().append(header::SET_COOKIE, v);
            }
            return resp;
        }
        ctx.insert("sso_enabled", &!providers.is_empty());
        ctx.insert("sso_providers", &providers);
        ctx.insert("login_facts", &tenant_login_facts(providers.len()));
        if let Some((notice, note)) = sso::login_notice(tenant_pool, query).await {
            ctx.insert("sso_notice", notice);
            ctx.insert("sso_denied_note", &note);
        }
    }
    // Seed the double-submit CSRF token so the first GET already
    // carries one; without it the first POST would always fail.
    // The cookie rides on this response.
    // Under `build()` the request's token (and its cookie) comes from
    // `csrf_context`; minting a second one here would not match.
    #[cfg(feature = "csrf")]
    let set_cookie = seed_csrf(&mut ctx, headers, extensions);

    // Log render errors instead of silently rendering an
    // empty body. The previous `unwrap_or_default()` hid a real
    // template-include resolution bug from the operator.
    ctx.insert("csp_nonce", &csp_nonce::current().unwrap_or_default());
    let html = Html(match cfg.tera.render("tenant_login.html", &ctx) {
        Ok(html) => html,
        Err(e) => {
            tracing::error!(
                target: "rustango::tenancy::admin",
                slug = %org.slug,
                error = %e,
                "tenant_login.html render failed",
            );
            "<!doctype html><html><body><h1>Login page unavailable</h1>\
             <p>The tenant login template failed to render. Check the \
             server logs for the underlying Tera error.</p></body></html>"
                .to_owned()
        }
    });

    let mut resp = html.into_response();
    #[cfg(feature = "csrf")]
    if let Some(cookie) = set_cookie {
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// Shown on the form again when its token is gone, instead of a bare 403.
#[cfg(feature = "csrf")]
pub(super) const FORM_EXPIRED: &str =
    "Your session expired or the form was invalid. Please try again.";

#[derive(serde::Deserialize)]
struct LoginSubmitForm {
    username: String,
    password: String,
    #[serde(default)]
    next: Option<String>,
    #[serde(default, rename = "_csrf")]
    csrf: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn login_submit(
    org: &Org,
    cfg: &TenantSessionConfig,
    tenant_pool: &Pool,
    registry_pool: &Pool,
    routes: &RouteConfig,
    cookie_path: &str,
    (uri, extensions): (&Uri, &Extensions),
    headers: HeaderMap,
    body: Body,
) -> Response {
    use crate::auth::login_throttle::LoginDoor;
    use crate::orm::signals::auth::AuthFailureReason;

    let ip = ClientIp::from_parts(extensions, &headers);
    let door = LoginDoor {
        source: "tenant_admin",
        request: meta_of(uri, extensions, &headers),
        tenant: Some(org.slug.clone()),
    };

    let form: LoginSubmitForm = match read_form(body).await {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    let next = tenant_next(form.next.as_deref(), routes, cookie_path);
    let signer = flash::Signer::tenant(&cfg.secret, org);
    let back_with = |msg: &str| -> Response {
        let to = login_url_to(next.as_deref(), routes);
        signer.redirect(&to, flash::Flash::Error(msg))
    };

    // Login CSRF: reject before the user lookup, so a forged
    // POST costs nothing and cannot probe usernames by timing.
    // `SameSite=Lax` does not cover this — login CSRF sets a *new*
    // session rather than replaying an existing one, which is what
    // makes "the victim is now inside the attacker's account" possible.
    #[cfg(feature = "csrf")]
    if !csrf::verify_form_token_under_layer((uri, &headers), extensions, form.csrf.as_deref()) {
        return back_with(FORM_EXPIRED);
    }

    // Locks bind to the org id: a registry org always has one.
    let Some(tenant) = TenantSlug::of(org) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "tenant has no id").into_response();
    };
    // Rate limits and the account lock, before the lookup.
    let scope = LoginScope::Tenant(tenant);
    let mut attempt = match door.begin(&scope, &ip, &form.username).await {
        Ok(a) => a,
        Err(refused) => return refused,
    };

    // The form's `username` carries whatever `[auth] login_field` names.
    let field = super::login_field();
    let found = match super::find_login_user(tenant_pool, field, &form.username).await {
        Ok(v) => v,
        Err(e) => {
            return TenantRejection::page("tenancy::admin::login", e.into());
        }
    };
    let bad_creds = || {
        let resp = back_with("Invalid credentials");
        flash::keep_username(resp, &form.username, cookie_path)
    };
    let fire_failed = |reason: AuthFailureReason| door.failed(&form.username, reason);
    let Some(user) = found else {
        // Audit H1 — this handler does its own lookup+verify (so it
        // wasn't covered by the authenticate_*_pool timing fix); spend a
        // verify's worth of work on the unknown-user path so timing
        // doesn't reveal whether the username exists.
        if password::verify_dummy_async(&form.password).await.is_err() {
            return LoginRefused::Busy.into_response();
        }
        attempt.failed().await;
        fire_failed(AuthFailureReason::InvalidCredentials).await;
        return bad_creds();
    };
    let stored = super::login_key(field, &user);
    if let Err(refused) = door.resolve(&mut attempt, &form.username, stored).await {
        return refused;
    }
    let Ok(uid) = user.id.require() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "user has no id").into_response();
    };

    // Verify before the active check so active vs inactive accounts take
    // the same time (audit H1).
    let (ok, upgrade) = match password::check_login_in::<User>(
        password::HashLane::Login,
        &form.password,
        &user.password_hash,
        &user.id,
    )
    .await
    {
        Ok(outcome) => (
            outcome.is_match(),
            passwords::Upgrade::of(&outcome, &form.password),
        ),
        Err(_) => return LoginRefused::Busy.into_response(),
    };

    // Only after a right password, so the refusal reads as a wrong one.
    // Its extra reads are not timing-hidden; the caller knew the password.
    let ok = match ok {
        false => false,
        true => {
            match super::auth::password_login_allowed(tenant_pool, Some(registry_pool), &user).await
            {
                Ok(allowed) => allowed,
                Err(e) => return ApiError::page_outage("tenant sign-in rules", &e),
            }
        }
    };
    if !user.active || !ok || uid == 0 {
        attempt.failed().await;
        let reason = if !user.active {
            AuthFailureReason::Inactive
        } else {
            AuthFailureReason::InvalidCredentials
        };
        fire_failed(reason).await;
        return bad_creds();
    }

    // An explicit `next` wins; then the landing rules (role and `any`).
    #[cfg(feature = "sso")]
    let next = match next {
        Some(n) => Some(n),
        None => rule_landing(tenant_pool, org, uid, None, routes, cookie_path).await,
    };
    let landing = next.unwrap_or_else(|| tenant_home(cookie_path));
    let Some(tenant) = TenantSlug::of(org) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "tenant has no id").into_response();
    };
    let signed_in = console_access::finish_tenant_admin(
        ConsoleSignIn {
            org,
            tenant: &tenant,
            secret: &cfg.secret,
            pool: tenant_pool,
            routes,
            cookie_path,
            rule: cfg.console_access,
            user: &user,
            upgrade,
            ttl_secs: route_ttl(routes),
            landing,
            via: super::console_access::Via::Password,
            request: door.request.clone(),
        },
        attempt,
    )
    .await;
    match signed_in {
        Ok(resp) => resp,
        Err(ConsoleRefused::NoAccess) => {
            fire_failed(AuthFailureReason::NoAccess).await;
            let text = console_access::refusal_text(tenant_pool).await;
            signer.redirect(&routes.login_url, flash::Flash::Error(&text))
        }
        Err(e) => {
            warn!(target: "rustango::tenancy::admin", slug = %org.slug, error = %e, "console sign-in");
            e.unreadable_response()
        }
    }
}

/// What the two-factor pages need from this request's tenant.
#[cfg(feature = "totp")]
fn totp_page<'a>(
    org: &'a Org,
    cfg: &'a TenantSessionConfig,
    pool: &'a Pool,
    registry: &'a Pool,
    routes: &'a RouteConfig,
    cookie_path: &'a str,
    brand_storage: &BoxedStorage,
) -> Result<Page<'a>, Response> {
    let Some(tenant) = TenantSlug::of(org) else {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "tenant has no id").into_response());
    };
    Ok(Page {
        org,
        tenant,
        secret: &cfg.secret,
        tera: &cfg.tera,
        rule: cfg.console_access,
        pool,
        registry,
        routes,
        cookie_path,
        ctx: password_page_ctx(org, brand_storage, routes),
    })
}

/// The route's tenant session lifetime, in seconds.
pub(super) fn route_ttl(routes: &RouteConfig) -> i64 {
    i64::try_from(routes.tenant_session_ttl.as_secs()).unwrap_or(tenant_console::SESSION_TTL_SECS)
}

fn logout_response(routes: &RouteConfig, cookie_path: &str) -> Response {
    // `?local=1`: a live IdP session must not sign the user straight back in.
    let mut resp = Redirect::to(&format!("{}?local=1", routes.login_url)).into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        console_cookie(tenant_console::COOKIE_NAME, "", cookie_path, 0),
    );
    resp
}

/// Redeem an impersonation handoff token from the operator console.
/// Checks the signature, expiry, slug and single use, then sets the
/// host-scoped impersonation cookie and redirects to the admin index.
///
/// Every failure returns a plain 401. Detail here would help an
/// attacker probe the token format; the mint side logs the specifics.
async fn redeem_impersonation_handoff(
    org: &Org,
    cfg: &TenantSessionConfig,
    routes: &RouteConfig,
    cookie_path: &str,
    query: Option<&str>,
    registry: &Pool,
) -> Response {
    use super::impersonation_handoff::decode;
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let token = match query.and_then(extract_token_param) {
        Some(t) => t,
        None => return (StatusCode::UNAUTHORIZED, "missing token").into_response(),
    };
    let Some(tenant) = TenantSlug::of(org) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "tenant has no id").into_response();
    };
    let payload = match decode(&cfg.secret, &tenant, &token) {
        Ok(p) => p,
        Err(e) => {
            tracing::info!(
                target: "rustango::tenancy::admin",
                slug = %org.slug,
                error = %e,
                "handoff token rejected",
            );
            return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
        }
    };
    // A token minted before the operator logged out or changed password is dead.
    let op = match super::auth::Operator::objects()
        .where_(super::auth::Operator::id.eq(payload.op))
        .fetch(registry)
        .await
    {
        Ok(rows) => rows.into_iter().next(),
        Err(e) => {
            return TenantRejection::page("tenancy::admin::handoff", e.into());
        }
    };
    if !op.is_some_and(|op| {
        op.active
            && super::session::session_survives(
                &cfg.secret,
                &payload.pwf,
                payload.iat,
                &op.password_hash,
                op.password_changed_at,
                op.sessions_revoked_at,
            )
    }) {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    if let Err(e) = cfg.jti.mark_used(&payload.jti, payload.exp).await {
        if e == super::impersonation_handoff::HandoffError::StoreUnavailable {
            return ApiError::page_outage("impersonation handoff: token store", e);
        }
        tracing::warn!(
            target: "rustango::tenancy::admin",
            slug = %org.slug,
            jti = %payload.jti,
            error = %e,
            "handoff token jti reuse rejected",
        );
        return (StatusCode::UNAUTHORIZED, "token already used").into_response();
    }

    // Token is good. Set the cookie host-scoped, with no `Domain=`,
    // so browsers accept it on localhost too.
    let ttl_secs = i64::try_from(routes.impersonation_ttl.as_secs())
        .unwrap_or(tenant_console::IMPERSONATION_TTL_SECS);
    let mut session = TenantSessionPayload::impersonation(
        payload.op,
        &tenant,
        ttl_secs,
        payload.pwf,
        payload.jti,
    );
    // The session dates from the handoff's mint, on the console's clock.
    session.iat = payload.iat;
    session.seen = IdleLimit::stamp(routes.idle_limit());
    let cookie_value = tenant_console::encode(&cfg.secret, &session);
    let cookie = console_cookie(
        tenant_console::COOKIE_NAME,
        &cookie_value,
        cookie_path,
        ttl_secs,
    );

    // 302 to the admin index. Trailing slash so the path matches
    // the inner admin's "/" route under the configured prefix.
    let admin_path = routes.admin_url.trim_end_matches('/');
    let target = format!("{admin_path}/");
    let mut resp = Redirect::to(&target).into_response();
    resp.headers_mut().append(header::SET_COOKIE, cookie);
    // Keep the still-fresh URL out of `Referer`. The token is single
    // use, but a third-party script on the admin index would
    // otherwise see it in its access logs.
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    tracing::info!(
        target: "rustango::tenancy::admin",
        slug = %org.slug,
        operator_id = payload.op,
        ttl_secs,
        "redeemed impersonation handoff token",
    );
    resp
}

/// Pull the `token` value out of a raw query string. `token` is the
/// only parameter that matters here, so this avoids a parser
/// dependency.
fn extract_token_param(query: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("token=") {
            return Some(value.to_owned());
        }
    }
    None
}

/// Revoke the request's impersonation cookie, if it is one; the
/// operator stays signed in to the console.
async fn end_impersonation_session(headers: &HeaderMap, cfg: &TenantSessionConfig, org: &Org) {
    let (Some(value), Some(tenant)) = (
        read_cookie(headers, tenant_console::COOKIE_NAME),
        TenantSlug::of(org),
    ) else {
        return;
    };
    if let Ok(TenantSessionPayload {
        sid: Some(sid),
        exp,
        ..
    }) = tenant_console::decode(&cfg.secret, &tenant, &value)
        .ok()
        .filter(TenantSessionPayload::is_impersonation)
        .ok_or(())
    {
        if !cfg.jti.end_session(&sid, exp).await {
            // The cookie is still cleared, but a copy works until `exp`.
            tracing::error!(
                target: "rustango::tenancy::admin",
                slug = %org.slug,
                "could not revoke the impersonation session; a copied cookie stays valid until it expires",
            );
        }
    }
}

/// Clear the impersonation cookie and send the browser back to the
/// operator console. The operator's own apex session cookie is left
/// alone, so they stay signed in there.
///
/// The apex URL comes from `RUSTANGO_APEX_DOMAIN`,
/// `RUSTANGO_TENANT_SCHEME` and `RUSTANGO_TENANT_PORT`. With none of
/// them set it falls back to `/`, which still clears the cookie.
fn end_impersonation_response(cookie_path: &str, apex: &LinkApex) -> Response {
    // Also the legacy `Path=/` one, from before the cookie was path-scoped.
    let mut paths = vec![cookie_path];
    if cookie_path != "/" {
        paths.push("/");
    }
    let apex = apex.get();
    let port_suffix = server::tenant_port_suffix(None, None);
    let target = format!("{}/orgs", server::tenant_origin(&apex, &port_suffix));
    let mut resp = Redirect::to(&target).into_response();
    for path in paths {
        resp.headers_mut().append(
            header::SET_COOKIE,
            console_cookie(tenant_console::COOKIE_NAME, "", path, 0),
        );
    }
    resp
}

// ---------- self-serve change password ----------

#[derive(serde::Deserialize)]
struct ChangePasswordSubmitForm {
    current_password: String,
    new_password: String,
    #[serde(default)]
    confirm_password: String,
}

fn change_password_form(
    org: &Org,
    cfg: &TenantSessionConfig,
    brand_storage: &BoxedStorage,
    routes: &RouteConfig,
    query: Option<&str>,
) -> Html<String> {
    let messages = query
        .map(|q| flash::Signer::tenant(&cfg.secret, org).read(&routes.change_password_url, q))
        .unwrap_or_default();
    let mut ctx = password_page_ctx(org, brand_storage, routes);
    ctx.insert("error", &messages.error);
    ctx.insert("success", &messages.ok);
    if let Some(token) = session::current_csrf_token() {
        ctx.insert("csrf_token", &token);
    }
    render_password_page(org, cfg, &ctx)
}

/// The form's CSRF token in `ctx`: the request's own under `build()`, else a
/// new one whose cookie the caller sets.
#[cfg(feature = "csrf")]
pub(super) fn seed_csrf(
    ctx: &mut Context,
    headers: &HeaderMap,
    extensions: &Extensions,
) -> Option<String> {
    match session::current_csrf_token() {
        Some(token) => {
            ctx.insert("csrf_token", &token);
            None
        }
        None => {
            let (token, cookie) = csrf::ensure_token_under_layer(headers, extensions);
            ctx.insert("csrf_token", &token);
            cookie
        }
    }
}

/// The console page that lists, approves and rejects waiting SSO sign-ups.
#[cfg(feature = "sso")]
pub(crate) fn pending_signups_url(routes: &RouteConfig) -> String {
    format!("{}/__pending-signups", routes.admin_url)
}

/// `{admin}/__pending-signups`: GET lists, POST decides one. The permission
/// is checked here on every request, and again by `decide_signup`.
#[cfg(feature = "sso")]
#[allow(clippy::too_many_arguments)]
async fn pending_signups(
    org: &Org,
    cfg: &TenantSessionConfig,
    brand_storage: &BoxedStorage,
    routes: &RouteConfig,
    pool: &Pool,
    actor: Option<&SessionActor>,
    method: &Method,
    query: Option<&str>,
    body: Body,
) -> Response {
    use crate::auth::sso::approval::DecideError;
    use crate::auth::sso::approval::Decider;
    use crate::auth::sso::approval::SignupDecision;
    let url = pending_signups_url(routes);
    let signer = flash::Signer::tenant(&cfg.secret, org);
    let user = match actor {
        Some(SessionActor::User { id, .. }) => member_auth::tenant_user(pool, *id).await,
        _ => None,
    };
    let decider = match (actor, &user) {
        (Some(SessionActor::Operator { id }), _) => Decider::Operator(*id),
        (Some(SessionActor::User { .. }), Some(u)) => Decider::User(u),
        _ => return access_refusal(&AccessRefused::by_rule(cfg.console_access)),
    };
    match approval::may_decide(pool, decider).await {
        Ok(true) => {}
        Ok(false) => {
            return forbidden("You need the `sso.approve_signup` permission to decide sign-ups.")
        }
        Err(e) => {
            return ApiError::page_fault("pending sign-ups", &e);
        }
    }
    if *method == Method::POST {
        #[derive(serde::Deserialize)]
        struct DecideForm {
            user_id: i64,
            decision: String,
        }
        let form = match read_form::<DecideForm>(body).await {
            Ok(f) => f,
            Err(refused) => return refused,
        };
        let decision = match form.decision.as_str() {
            "approve" => SignupDecision::Approve,
            "reject" => SignupDecision::Reject,
            _ => return StatusCode::BAD_REQUEST.into_response(),
        };
        let tenant = TenantSlug::of(org);
        let flash =
            match approval::decide_signup(pool, tenant.as_ref(), decider, form.user_id, decision)
                .await
            {
                Ok(()) if decision == SignupDecision::Approve => {
                    flash::Flash::Ok("Sign-up approved.")
                }
                Ok(()) => flash::Flash::Ok("Sign-up rejected; the account is deleted."),
                Err(DecideError::NotPending) => {
                    flash::Flash::Error("That sign-up was already decided.")
                }
                Err(DecideError::Forbidden) => {
                    return forbidden("No one decides their own sign-up.")
                }
                Err(e) => {
                    return ApiError::page_fault("decide sign-up", &e);
                }
            };
        return signer.redirect(&url, flash);
    }
    if !matches!(*method, Method::GET | Method::HEAD) {
        return wrong_method("GET,HEAD");
    }
    let rows = match approval::pending_signups(pool).await {
        Ok(r) => r,
        Err(e) => {
            return ApiError::page_fault("pending sign-ups", &e);
        }
    };
    let mut listed = Vec::with_capacity(rows.len());
    for r in &rows {
        let username = member_auth::tenant_user(pool, r.user_id)
            .await
            .map(|u| u.username)
            .unwrap_or_default();
        listed.push(serde_json::json!({
            "user_id": r.user_id,
            "username": username,
            "email": r.email,
            "provider": r.provider_slug,
            "roles": r.held_roles.clone().unwrap_or_default(),
            "requested_at": r.requested_at.get().map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string()),
        }));
    }
    let messages = query.map(|q| signer.read(&url, q)).unwrap_or_default();
    let mut ctx = password_page_ctx(org, brand_storage, routes);
    ctx.insert("rows", &listed);
    ctx.insert("error", &messages.error);
    ctx.insert("success", &messages.ok);
    ctx.insert("form_action", &url);
    if let Some(token) = session::current_csrf_token() {
        ctx.insert("csrf_token", &token);
    }
    match cfg.tera.render("tenant_pending_signups.html", &ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::admin", slug = %org.slug, error = %e, "tenant_pending_signups.html render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "page unavailable").into_response()
        }
    }
}

/// What the change- and set-password pages share: the tenant's brand and routes.
pub(super) fn password_page_ctx(
    org: &Org,
    brand_storage: &BoxedStorage,
    routes: &RouteConfig,
) -> Context {
    let mut ctx = Context::new();
    ctx.insert("tenant_slug", &org.slug);
    ctx.insert("tenant_name", org.display_label());
    ctx.insert("brand_name", org.brand_label());
    ctx.insert("brand_tagline", &org.brand_tagline);
    let brand_logo_url = routes.brand_asset_url(&org.slug, org.logo_path.as_deref(), brand_storage);
    ctx.insert("brand_logo_url", &brand_logo_url);
    let brand_favicon_url =
        routes.brand_asset_url(&org.slug, org.favicon_path.as_deref(), brand_storage);
    ctx.insert("brand_favicon_url", &brand_favicon_url);
    let theme_mode = org
        .theme_mode
        .as_deref()
        .and_then(branding::validate_theme_mode)
        .unwrap_or("auto");
    ctx.insert("theme_mode", theme_mode);
    let brand_css = branding::build_brand_css(org);
    ctx.insert("brand_css", &brand_css);
    ctx.insert("change_password_url", &routes.change_password_url);
    #[cfg(feature = "totp")]
    ctx.insert("account_totp_url", &routes.account_totp_url);
    // Always set: a `default(value=<var>)` fallback in Tera escapes twice.
    ctx.insert("form_action", &routes.change_password_url);
    ctx.insert("admin_url", &routes.admin_url);
    ctx.insert("logout_url", &routes.logout_url);
    ctx.insert("login_url", &routes.login_url);
    ctx.insert("static_url", &routes.static_url);
    for (k, v) in crate::styles::linked_vars(&routes.static_url) {
        ctx.insert(k, &v);
    }
    ctx.insert(
        "password_min_length",
        &password_validators::BUILTIN_FORM_MIN_LENGTH,
    );
    ctx.insert("csp_nonce", &csp_nonce::current().unwrap_or_default());
    ctx
}

fn render_password_page(org: &Org, cfg: &TenantSessionConfig, ctx: &Context) -> Html<String> {
    Html(match cfg.tera.render("tenant_change_password.html", ctx) {
        Ok(html) => html,
        Err(e) => {
            tracing::error!(
                target: "rustango::tenancy::admin",
                slug = %org.slug,
                error = %e,
                "tenant_change_password.html render failed",
            );
            "<!doctype html><html><body><h1>Change-password page unavailable</h1>\
             <p>The tenant change-password template failed to render. Check the \
             server logs for the underlying Tera error.</p></body></html>"
                .to_owned()
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn change_password_submit(
    org: &Org,
    cfg: &TenantSessionConfig,
    tenant_pool: &Pool,
    routes: &RouteConfig,
    cookie_path: &str,
    user_id: i64,
    session_exp: i64,
    ip: &ClientIp,
    body: Body,
) -> Response {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let secret = &cfg.secret;
    let form: ChangePasswordSubmitForm = match read_form(body).await {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    let signer = flash::Signer::tenant(secret, org);
    let redir = |msg: flash::Flash<'_>| signer.redirect(&routes.change_password_url, msg);
    let redir_err = |msg: &str| redir(flash::Flash::Error(msg));
    if let Err(msg) = password::check_change(
        &form.current_password,
        &form.new_password,
        &form.confirm_password,
    ) {
        return redir_err(&msg);
    }
    if user_id <= 0 {
        return redir_err("Session is missing a user id; please log in again.");
    }
    // Verify the current password, then write only the password columns.
    let users: Vec<User> = match User::objects()
        .where_(User::id.eq(user_id))
        .fetch(tenant_pool)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            return TenantRejection::page("tenancy::admin::change_password", e.into());
        }
    };
    let Some(mut user) = users.into_iter().next() else {
        return redir_err("Your account no longer exists; please log in again.");
    };
    let stored = &user.password_hash;
    let verify = passwords::verify_current(&form.current_password, stored, User::SCHEMA, user_id);
    let Some(tenant) = TenantSlug::of(org) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "tenant has no id").into_response();
    };
    let ok = match crate::auth::login_throttle::shared()
        .verify_current_password(
            &LoginScope::Tenant(tenant),
            ip,
            super::login_key(super::login_field(), &user),
            verify,
        )
        .await
    {
        Ok(ok) => ok,
        Err(refused) => return refused.into_response(),
    };
    if !ok {
        return redir_err("Current password did not match.");
    }
    let new_hash = match password::hash_async(&form.new_password).await {
        Ok(h) => h,
        Err(TenancyError::Busy) => {
            return LoginRefused::Busy.into_response();
        }
        Err(e) => {
            // The hasher's text stays in the log, not the redirect URL.
            warn!(target: "rustango::tenancy::admin", error = %e, "change-password hash");
            return redir_err("Could not update the password; please try again.");
        }
    };
    match passwords::store_password_change(
        tenant_pool,
        User::SCHEMA,
        &user.id,
        &user.password_hash,
        &new_hash,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return redir_err("Your password changed meanwhile; please try again."),
        Err(e) => {
            return ApiError::page_fault("tenant admin: change-password update", &e);
        }
    }
    audit_password(tenant_pool, user_id, "password_change").await;
    // The old cookie no longer matches the hash: re-issue this one, so only
    // the other sessions end.
    user.password_hash = new_hash;
    let Some(tenant) = TenantSlug::of(org) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "tenant has no id").into_response();
    };
    let mut resp = redir(flash::Flash::Ok("Password updated"));
    resp.headers_mut().append(
        header::SET_COOKIE,
        // The same session, re-bound to the new hash: it keeps its expiry.
        session_cookie(
            secret,
            &tenant,
            user_id,
            cookie_path,
            &user,
            route_ttl(routes)
                .min(session_exp - Utc::now().timestamp())
                .max(1),
            routes.idle_limit(),
        ),
    );
    resp
}

/// The user's own act on their password, once it is stored.
async fn audit_password(tenant_pool: &Pool, user_id: i64, action: &str) {
    crate::auth::account_audit::record_or_log(
        tenant_pool,
        User::SCHEMA.table,
        user_id,
        AuditSource::User {
            id: user_id.to_string(),
        },
        action,
    )
    .await;
}

#[derive(serde::Deserialize)]
struct SetPasswordForm {
    new_password: String,
    #[serde(default)]
    confirm_password: String,
}

/// A first admin's set-password link: GET shows the form, POST sets the
/// password. The write lands only while the password is unchanged since
/// the link was issued, so the link works once.
#[allow(clippy::too_many_arguments)]
async fn set_password(
    org: &Org,
    cfg: &TenantSessionConfig,
    tenant_pool: &Pool,
    registry_pool: &Pool,
    brand_storage: &BoxedStorage,
    routes: &RouteConfig,
    method: &Method,
    link: &str,
    form_action: &str,
    headers: &HeaderMap,
    extensions: &Extensions,
    body: Body,
) -> Response {
    use crate::auth::flows::{AuthFlowError, LinkScope, LinkTarget, PasswordReset};

    const DEAD: &str = "This link is invalid, used or expired. Ask for a new one.";
    let key = first_admin::link_key(&cfg.secret);
    let mut ctx = password_page_ctx(org, brand_storage, routes);
    ctx.insert("set_password", &true);
    ctx.insert("form_action", form_action);
    let outcome: Result<bool, String> = match *method {
        Method::GET | Method::HEAD => {
            match PasswordReset::verify_issued(&LinkScope::from(org), link, &key) {
                Ok((user_id, iat)) if link_unused(tenant_pool, user_id, iat).await => Ok(false),
                _ => Err(DEAD.to_owned()),
            }
        }
        Method::POST => {
            let form = match read_form::<SetPasswordForm>(body).await {
                Ok(f) => Some(f),
                Err(refused) if refused.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                    return refused;
                }
                Err(_) => None,
            };
            match form {
                None => Err("All fields are required.".to_owned()),
                Some(f)
                    if !f.confirm_password.is_empty() && f.confirm_password != f.new_password =>
                {
                    Err("The password and its confirmation did not match.".to_owned())
                }
                Some(f) => {
                    match password_validators::check_builtin_form_password(&f.new_password) {
                        // The same rule as the change-password form.
                        Err(e) => Err(e.message),
                        Ok(()) => match crate::auth::flows::confirm_password_reset(
                            LinkTarget::tenant(tenant_pool, org).with_registry(registry_pool),
                            link,
                            &f.new_password,
                            &key,
                        )
                        .await
                        {
                            Ok(user_id) => {
                                audit_password(tenant_pool, user_id, "password_set").await;
                                Ok(true)
                            }
                            Err(AuthFlowError::WeakPassword(m)) => Err(m),
                            // The link is unused and stays good.
                            Err(AuthFlowError::Database(e)) => {
                                return error_pages::with_page_words(
                                    e.answer("set-password write").into_response(),
                                )
                            }
                            Err(_) => Err(DEAD.to_owned()),
                        },
                    }
                }
            }
        }
        _ => return wrong_method(PAGE_AND_FORM),
    };
    match outcome {
        Ok(done) => ctx.insert("done", &done),
        Err(msg) => {
            ctx.insert("dead", &(msg == DEAD));
            ctx.insert("error", &msg);
        }
    }
    // Same token seeding as the login page: the visitor has no session yet.
    #[cfg(feature = "csrf")]
    let set_cookie = seed_csrf(&mut ctx, headers, extensions);
    #[cfg(not(feature = "csrf"))]
    let _ = (headers, extensions);
    let mut resp = render_password_page(org, cfg, &ctx).into_response();
    let h = resp.headers_mut();
    // The URL is a credential until used: keep it out of caches and referrers.
    first_admin::guard_link_page(h);
    #[cfg(feature = "csrf")]
    if let Some(v) = set_cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
        h.append(header::SET_COOKIE, v);
    }
    resp
}

/// Whether the password is unchanged since the link was issued, so the
/// form is worth showing. The write checks this again.
async fn link_unused(tenant_pool: &Pool, user_id: i64, issued_micros: i64) -> bool {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    let users: Vec<User> = match User::objects()
        .where_(User::id.eq(user_id))
        .fetch(tenant_pool)
        .await
    {
        Ok(v) => v,
        // Show the form; the POST answers for real.
        Err(_) => return true,
    };
    users.first().is_some_and(|u| {
        u.password_changed_at
            .is_none_or(|at| at.timestamp_micros() < issued_micros)
    })
}

fn rustango_png_response() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(tenant_console::RUSTANGO_PNG))
        .expect("response builds")
}

fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    cookies::cookie_from_headers(headers, name).map(str::to_owned)
}

// The crate's one query-value encoder; it also escapes `/`.
use crate::http::url_codec::url_encode as urlencoding_lite;

// Percent-decoder consolidated into [`crate::http::url_codec`] — same
// behavior the local `url_decode_lite` had (lossy UTF-8 conversion).
use crate::http::url_codec::url_decode as url_decode_lite;
use crate::tenancy::{server, TenantDb};

/// Where a login lands by default: a path-prefix tenant's root, else `/`.
fn tenant_home(cookie_path: &str) -> String {
    if cookie_path == "/" {
        "/".to_owned()
    } else {
        format!("{cookie_path}/")
    }
}

/// A post-login `next` this tenant may land on (password or SSO sign-in).
pub(super) fn tenant_next(
    next: Option<&str>,
    routes: &RouteConfig,
    cookie_path: &str,
) -> Option<String> {
    // `local_path::login_next` owns the shape check (`safe_next`)
    // and the login/logout loop guard. Do not hand-roll them here.
    let s = local_path::login_next(next, &routes.login_url, &routes.logout_url)?;
    // A prefix tenant shares its host: `/` is the console, `/t2/` another tenant.
    routes::stays_under(&s, cookie_path).then_some(s)
}

/// A landing rule's path, joined under the tenant's prefix and checked like a `next`.
#[cfg(feature = "sso")]
pub(super) fn tenant_landing(url: &str, routes: &RouteConfig, cookie_path: &str) -> Option<String> {
    // Host routing has no prefix: joining `/` would make `//admin`.
    let joined = match cookie_path.trim_end_matches('/') {
        "" => url.to_owned(),
        prefix => format!("{prefix}{url}"),
    };
    tenant_next(Some(&joined), routes, cookie_path)
}

/// Where this tenant's landing rules send admitted user `uid`, if any rule
/// matches. `identity` is the policy-scoped SSO identity; `None` for a password.
#[cfg(feature = "sso")]
pub(super) async fn rule_landing(
    pool: &Pool,
    org: &Org,
    uid: i64,
    identity: Option<&crate::auth::sso::policy::Identity>,
    routes: &RouteConfig,
    cookie_path: &str,
) -> Option<String> {
    use crate::auth::sso::policy::landing::{LandingRules, Signer};
    let rules = LandingRules::load(pool, Some(&org.slug)).await;
    if rules.is_empty() {
        return None;
    }
    let roles: Vec<String> = if rules.needs_roles() {
        match crate::auth::permissions::user_roles(crate::auth::permissions::UserId::new(uid), pool)
            .await
        {
            Ok(roles) => roles.into_iter().map(|(_, name)| name).collect(),
            Err(e) => {
                warn!(target: "rustango::sso::landing", tenant = %org.slug, "roles unreadable: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let who = Signer {
        roles: &roles,
        identity,
    };
    rules.landing(&who, |url| tenant_landing(url, routes, cookie_path))
}

/// This request's admin state: its pool, user perms and tenant branding.
fn inner_admin_state(
    pool: Pool,
    show_only: &Option<Vec<String>>,
    read_only: &[String],
    actions: &[RegisteredAction],
    title: Option<&str>,
    subtitle: Option<&str>,
    org: &Org,
    brand_storage: &BoxedStorage,
    impersonated_by: Option<i64>,
    routes: &RouteConfig,
    // Link the pending sign-ups page.
    #[cfg_attr(not(feature = "sso"), allow(unused_variables))] signups_link: bool,
) -> crate::admin::RequestState {
    let admin_url_prefix = routes.admin_url.as_str();
    let change_password_url = routes.change_password_url.as_str();
    let logout_url = routes.logout_url.as_str();
    let audit_url = routes.audit_url.as_str();
    let static_url = routes.static_url.as_str();
    // `tenant_mode()` filters registry-scoped models
    // (Org / Operator) out of the sidebar / index so the tenant
    // admin can't surface cross-tenant data.
    let mut builder = crate::admin::Builder::new(pool)
        .tenant_mode()
        .tenant(org)
        // The tenancy session layer gates every route of this admin.
        .gated_upstream()
        // Pass the configurable admin prefix
        // through to the inner admin's chrome_context so
        // template hrefs resolve correctly under any mount.
        .admin_prefix(admin_url_prefix)
        // Configurable audit suffix — drives both route
        // registration and template hrefs. Friendly default
        // (`/audit`); legacy (`/__audit`)
        // available via `RouteConfig::legacy()`.
        .audit_url(audit_url)
        // Pass the framework's static-asset URL so
        // admin templates can resolve the favicon link.
        .static_url(static_url)
        // Surface the self-serve change-password
        // page in the sidebar.
        .change_password_url(change_password_url)
        // Sidebar Logout posts here (the tenancy-layer logout route),
        // not the bare admin's `{prefix}/logout` which isn't mounted.
        .logout_url(logout_url)
        .docs_link(routes.docs_link.clone());
    // Propagate the impersonation flag so chrome
    // renders the banner + audit-log emit picks it up.
    if let Some(operator_id) = impersonated_by {
        builder = builder.impersonated_by(operator_id);
    }
    if let Some(allow) = show_only {
        builder = builder.show_only(allow.iter().cloned());
    }
    if !read_only.is_empty() {
        builder = builder.read_only(read_only.iter().cloned());
    }
    #[cfg(feature = "sso")]
    if signups_link {
        builder = builder.pending_signups_url(pending_signups_url(routes));
    }
    if let Some(s) = subtitle {
        builder = builder.subtitle(s);
    }

    // One name for the sidebar, the `<title>` and the index heading.
    if let Some(name) = tenant_admin_name(org, title) {
        builder = builder.title(name).brand_name(name);
    }
    if let Some(tag) = org.brand_tagline.as_deref() {
        builder = builder.brand_tagline(tag);
    }
    // No upload: the framework logo, as on the tenant's sign-in page.
    let logo_url = routes
        .brand_asset_url(&org.slug, org.logo_path.as_deref(), brand_storage)
        .unwrap_or_else(|| format!("{static_url}/rustango.png"));
    builder = builder.brand_logo_url(logo_url);
    if let Some(url) = routes.brand_asset_url(&org.slug, org.favicon_path.as_deref(), brand_storage)
    {
        builder = builder.brand_favicon_url(url);
    }
    if let Some(mode) = org
        .theme_mode
        .as_deref()
        .and_then(branding::validate_theme_mode)
    {
        builder = builder.theme_mode(mode);
    }
    if let Some(css) = branding::build_brand_css(org) {
        builder = builder.tenant_brand_css(css);
    }

    for action in actions {
        builder = builder.insert_action(
            action.table,
            action.name,
            action.perm,
            action.handler.clone(),
        );
    }
    builder.into_request_state()
}

/// The org's brand name, then the configured title (`[admin] title`, else
/// `[brand] name`), then the org's display name.
fn tenant_admin_name<'a>(org: &'a Org, title: Option<&'a str>) -> Option<&'a str> {
    let set = |s: &&str| !s.is_empty();
    org.brand_name
        .as_deref()
        .filter(set)
        .or(title.filter(set))
        .or(Some(org.display_name.as_str()).filter(set))
}

/// The sign-in page's side panel. Tenant logins have no second factor
/// to report, so that row is left out.
fn tenant_login_facts(sso_providers: usize) -> serde_json::Value {
    crate::admin::login_facts::LoginFacts {
        two_factor: None,
        sso_providers,
        secure_cookie: signed_cookie::secure_cookies(),
    }
    .rows()
}

/// The admin stylesheet and fonts under `static_url`: public, the same
/// for every tenant, so served before any tenant or session check.
fn admin_asset_response(path: &str, routes: &RouteConfig) -> Option<Response> {
    match TenantPage::at(routes, path)? {
        (TenantPage::Static, rel) => crate::styles::assets::response(rel),
        _ => None,
    }
}

/// The brand asset at `path` when it is under `routes.brand_url`, else `None`.
async fn brand_response(
    path: &str,
    routes: &RouteConfig,
    brand_storage: &BoxedStorage,
) -> Option<Response> {
    let Some((TenantPage::Brand, rest)) = TenantPage::at(routes, path) else {
        return None;
    };
    Some(match rest.split_once('/') {
        Some((slug, filename)) => serve_brand_asset(slug, filename, brand_storage).await,
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    })
}

/// Serve a per-tenant brand asset from the shared brand storage.
/// The slug + filename are validated by the branding module — any
/// path-traversal attempt comes back as a 404.
async fn serve_brand_asset(slug: &str, filename: &str, brand_storage: &BoxedStorage) -> Response {
    branding::brand_asset_response(slug, filename, brand_storage, "tenancy::admin::brand_asset")
        .await
}

/// A resolver failure is a 500 whose body withholds the driver text.
#[cfg(all(test, feature = "sqlite"))]
mod resolver_error_tests {
    use super::*;
    use crate::error::test_env;
    use crate::sql::SqlitePool;
    use crate::tenancy::{HeaderResolver, TenancyError};
    use std::panic::{catch_unwind, AssertUnwindSafe};

    struct Failing;

    #[async_trait::async_trait]
    impl OrgResolver for Failing {
        async fn resolve(
            &self,
            _parts: &Parts,
            _registry: &Pool,
        ) -> Result<Option<Org>, TenancyError> {
            Err(TenancyError::Resolution(
                "could not reach registry-db:5432".into(),
            ))
        }
    }

    /// Overrides only `resolve_in`, which the tenant admin calls.
    struct FailingIn;

    #[async_trait::async_trait]
    impl OrgResolver for FailingIn {
        async fn resolve(
            &self,
            _parts: &Parts,
            _registry: &Pool,
        ) -> Result<Option<Org>, TenancyError> {
            unreachable!("the tenant admin calls resolve_in")
        }

        async fn resolve_in(
            &self,
            _parts: &Parts,
            _registry: &crate::tenancy::TenantRegistry,
        ) -> Result<Option<Org>, TenancyError> {
            Err(TenancyError::Resolution(
                "could not reach registry-db:5432".into(),
            ))
        }
    }

    #[tokio::test]
    async fn the_500_withholds_the_resolver_text() {
        for resolver in [&Failing as &dyn OrgResolver, &FailingIn] {
            the_500_withholds_the_text_of(resolver).await;
        }
    }

    async fn the_500_withholds_the_text_of(resolver: &dyn OrgResolver) {
        let (status, text) = answer_of(resolver).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!text.contains("registry-db"), "{text}");
    }

    async fn answer_of(resolver: &dyn OrgResolver) -> (StatusCode, String) {
        let _env = test_env::lock();
        let registry = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(registry));
        let storage: BoxedStorage = Arc::new(crate::storage::InMemoryStorage::new());
        let req = Request::builder().uri("/").body(Body::empty()).unwrap();
        let resp = handle_request(
            req,
            crate::admin::per_request_router("/__audit"),
            &pools,
            "",
            resolver,
            &None,
            &[],
            None,
            &[],
            None,
            None,
            &storage,
            &RouteConfig::default(),
            &mut None,
        )
        .await;
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// The database does not answer.
    struct Unreachable;

    #[async_trait::async_trait]
    impl OrgResolver for Unreachable {
        async fn resolve(
            &self,
            _parts: &Parts,
            _registry: &Pool,
        ) -> Result<Option<Org>, TenancyError> {
            Err(TenancyError::Driver(sqlx::Error::Protocol(
                "could not reach registry-db:5432".into(),
            )))
        }
    }

    /// A database that is down is a `503`, not our bug.
    #[tokio::test]
    async fn an_unreachable_database_is_a_503() {
        let (status, text) = answer_of(&Unreachable).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
        assert!(!text.contains("registry-db"), "{text}");
    }

    /// On prod an in-memory impersonation store builds no tenant admin.
    #[tokio::test]
    async fn an_in_memory_impersonation_store_does_not_build_on_prod() {
        let mut env = test_env::lock();
        let registry = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(registry));
        let build = || {
            let r = HeaderResolver::default().allow_only(["acme"]);
            let b = TenantAdminBuilder::new(pools.clone(), "", r)
                .without_auth("test")
                .impersonation_jti_store(Arc::new(crate::auth::jti_store::InMemoryJtiStore::new()));
            catch_unwind(AssertUnwindSafe(|| b.build())).is_ok()
        };
        env.set("RUSTANGO_ENV", "prod");
        let on_prod = build();
        env.set("RUSTANGO_ENV", "dev");
        assert!(!on_prod, "an in-memory impersonation store built on prod");
        assert!(build());
    }

    /// An admin with no auth must say why.
    #[tokio::test]
    #[should_panic(expected = "say why the tenant admin needs no auth")]
    async fn without_auth_refuses_a_blank_reason() {
        let registry = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(registry));
        let resolver = HeaderResolver::default();
        let _ = TenantAdminBuilder::new(pools, "", resolver).without_auth(" ");
    }

    /// On prod, an open header resolver builds no tenant admin and joins no
    /// chain; with an allow list it does.
    #[tokio::test]
    async fn an_open_header_resolver_does_not_build_on_prod() {
        use crate::tenancy::ChainResolver;
        let mut env = test_env::lock();
        env.set("RUSTANGO_ENV", "prod");
        let registry = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(registry));
        let admin = |r: HeaderResolver| {
            let b = TenantAdminBuilder::new(pools.clone(), "", r).without_auth("test");
            catch_unwind(AssertUnwindSafe(|| b.build())).is_ok()
        };
        let open = admin(HeaderResolver::default());
        let listed = admin(HeaderResolver::default().allow_only(["acme"]));
        let chain = catch_unwind(|| ChainResolver::new().push(HeaderResolver::default())).is_ok();
        env.remove("RUSTANGO_ENV");
        assert!(
            !open,
            "an open header resolver built a tenant admin on prod"
        );
        assert!(listed);
        assert!(!chain, "an open header resolver joined a chain on prod");
    }
}

#[cfg(test)]
mod sanitize_next_tests {
    use crate::tenancy::routes::RouteConfig;
    use axum::http::{Method, Request};

    /// Where a password sign-in with this `next` and no landing rule lands.
    fn sanitize_next_with_routes(s: Option<&str>, routes: &RouteConfig, cp: &str) -> String {
        super::tenant_next(s, routes, cp).unwrap_or_else(|| super::tenant_home(cp))
    }

    fn nxt(s: Option<&str>) -> String {
        sanitize_next_with_routes(s, &RouteConfig::default(), "/")
    }

    #[test]
    fn a_backslash_the_browser_rewrites_is_refused() {
        // Each leaves as protocol-relative `//evil…` once the browser
        // applies its `\` → `/` rewrite, while starting with `/` in
        // the source text — which is what the old hand-rolled check
        // accepted.
        for hostile in [
            "/\\evil.example/x",
            "/\\\\evil.example/x",
            "\\/evil.example/x",
            "/%5Cevil.example/x",
        ] {
            assert_eq!(
                nxt(Some(hostile)),
                "/",
                "`{hostile}` must not reach Location"
            );
        }
    }

    #[test]
    fn the_classic_shapes_are_still_refused() {
        for hostile in [
            "//evil.example/x",
            "https://evil.example",
            "javascript:1",
            // The browser strips TAB, CR and LF while parsing a URL
            // (WHATWG URL 4.1), so each of these leaves as the
            // protocol-relative `//evil.example`.
            "/\x09/evil.example/x",
            "/\x0d/evil.example/x",
            "/\x0a/evil.example/x",
        ] {
            assert_eq!(nxt(Some(hostile)), "/", "{hostile}");
        }
        assert_eq!(nxt(None), "/");
    }

    #[test]
    fn an_ordinary_path_still_survives() {
        // The control. Without it, a sanitizer that returned "/" for
        // everything would satisfy both assertions above and quietly
        // break every post-login redirect.
        for ok in ["/admin/posts", "/admin/posts?page=2"] {
            assert_eq!(nxt(Some(ok)), ok, "{ok} should survive");
        }
    }

    #[test]
    fn the_login_loop_guard_still_applies() {
        // Not a safety check — it stops a redirect loop — but it is
        // the behaviour the old hand-rolled version also provided, so
        // delegating must not drop it.
        let routes = RouteConfig::default();
        assert_eq!(
            sanitize_next_with_routes(Some(&routes.login_url), &routes, "/"),
            "/",
        );
    }

    #[test]
    fn a_prefix_tenant_stays_under_its_prefix() {
        let routes = RouteConfig::default().under_prefix("/t1");
        let nxt = |s| sanitize_next_with_routes(s, &routes, "/t1");
        for away in [
            None,
            Some("/"),
            Some("/t2/x"),
            Some("/t1x/y"),
            Some("/t1/login"),
            Some("/t1/logout"),
            Some("/t1/../t2/x"),
            Some("/t1/%2e%2e/t2/x"),
            Some("/t1/..\\t2/x"),
            Some("//evil.example"),
        ] {
            assert_eq!(nxt(away), "/t1/", "{away:?}");
        }
        for ok in ["/t1", "/t1/", "/t1/p/abc", "/t1/admin?page=2"] {
            assert_eq!(nxt(Some(ok)), ok, "{ok} should survive");
        }
    }

    /// The gate keeps every requested path as `next`; only login and logout,
    /// which would loop, become the tenant home.
    #[test]
    fn the_gate_keeps_next_but_for_login_and_logout() {
        let to = |method: Method, path: &str, routes: &RouteConfig, cp: &str| {
            let req = Request::builder().method(method).uri(path);
            let (parts, ()) = req.body(()).unwrap().into_parts();
            super::tenant_login_url(&parts, routes, cp)
        };
        let loc = |path: &str, routes: &RouteConfig, cp: &str| to(Method::GET, path, routes, cp);
        let host = RouteConfig::default();
        for (p, next) in [
            ("/", "%2F"),
            ("/admin", "%2Fadmin"),
            ("/admin/posts", "%2Fadmin%2Fposts"),
            ("/admin/posts?page=2", "%2Fadmin%2Fposts%3Fpage%3D2"),
        ] {
            assert_eq!(loc(p, &host, "/"), format!("/login?next={next}"), "{p}");
        }
        for p in ["/login", "/logout"] {
            assert_eq!(loc(p, &host, "/"), "/login?next=%2F", "{p}");
        }
        let pre = RouteConfig::default().under_prefix("/t1");
        for (p, next) in [("/t1/", "%2Ft1%2F"), ("/t1/admin", "%2Ft1%2Fadmin")] {
            assert_eq!(loc(p, &pre, "/t1"), format!("/t1/login?next={next}"), "{p}");
        }
        assert_eq!(loc("/t1/login", &pre, "/t1"), "/t1/login?next=%2Ft1%2F");
        // A POST has no page to come back to: its path would answer 405.
        let posted = to(Method::POST, "/admin/posts/1/delete", &host, "/");
        assert_eq!(posted, "/login");
    }

    /// A rule path joins under a prefix, and never as `//` on a host.
    #[cfg(feature = "sso")]
    #[test]
    fn a_rule_path_joins_under_the_prefix_only() {
        let host = RouteConfig::default();
        assert_eq!(
            super::tenant_landing("/admin/reports", &host, "/").as_deref(),
            Some("/admin/reports")
        );
        let pre = RouteConfig::default().under_prefix("/t1");
        assert_eq!(
            super::tenant_landing("/admin/reports", &pre, "/t1").as_deref(),
            Some("/t1/admin/reports")
        );
        for bad in ["/login", "/logout"] {
            assert_eq!(super::tenant_landing(bad, &host, "/"), None, "{bad}");
        }
        for bad in ["/login", "/logout", "/../t2/x"] {
            assert_eq!(super::tenant_landing(bad, &pre, "/t1"), None, "{bad}");
        }
    }
}

/// The tenant admin is gated by the tenancy session layer, so
/// building it must not raise `check --deploy`'s ungated warning.
#[cfg(all(test, feature = "sqlite"))]
mod ungated_flag_tests {
    use crate::admin;

    #[tokio::test]
    async fn the_tenant_admin_is_not_flagged_ungated() {
        let _g = admin::ungated_flag_lock().lock().await;
        admin::reset_ungated_admin_built();
        let pool = crate::sql::Pool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let storage: super::BoxedStorage =
            std::sync::Arc::new(crate::storage::InMemoryStorage::new());
        let _router = admin::per_request_router("/__audit");
        let _state = super::inner_admin_state(
            pool,
            &None,
            &[],
            &[],
            None,
            None,
            &crate::testkit::org(),
            &storage,
            None,
            &crate::tenancy::RouteConfig::default(),
            false,
        );
        let flagged = admin::ungated_admin_built();
        admin::reset_ungated_admin_built();
        assert!(!flagged, "the tenancy-gated admin was flagged ungated");
    }
}
