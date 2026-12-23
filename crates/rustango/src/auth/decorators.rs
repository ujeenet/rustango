//! Access gates: `login_required` middleware and `?next=` round-trip
//! helpers.
//!
//! An anonymous request is redirected to a login URL with the original
//! URL kept in `?next=`. After the user signs in, the login handler
//! reads `?next=` and sends them back where they were going.
//!
//! ## Wiring
//!
//! ```ignore
//! use rustango::auth::decorators::login_required;
//!
//! let app = Router::new()
//!     .route("/", get(home))                         // public
//!     .route("/profile", get(profile))               // gated
//!     .route("/settings", get(settings))             // gated
//!     .layer(login_required("/login"))               // protects every route below
//!     .route("/about", get(about));                  // public (added after layer)
//! ```
//!
//! Or scope the gate to a sub-router, which is usually cleaner:
//!
//! ```ignore
//! let private = Router::new()
//!     .route("/profile", get(profile))
//!     .route("/settings", get(settings))
//!     .layer(login_required("/login"));
//!
//! let app = Router::new()
//!     .route("/", get(home))
//!     .merge(private);
//! ```
//!
//! ## Login-handler side
//!
//! The login handler reads `?next=` to know where to send the user.
//! Read it with [`extract_next`], then pass it through [`safe_next`].
//! Skipping `safe_next` turns your login handler into an open
//! redirect an attacker can use for phishing.
//!
//! ```ignore
//! async fn login_post(Query(q): Query<HashMap<String, String>> /* , … */) -> Response {
//!     // … verify credentials …
//!     let next = auth_decorators::extract_next(&q)
//!         .and_then(|n| auth_decorators::safe_next(&n))
//!         .unwrap_or_else(|| "/".to_owned());
//!     Redirect::to(&next).into_response()
//! }
//! ```
//!
//! ## Scope
//!
//! Every gate here admits the user an auth layer proved (`require_auth`
//! with Basic, Bearer or your own backend), else the tenant session
//! cookie's, so they need the `tenancy` feature. A session user reaches
//! the handler as its `Principal`. Agent tokens, admin sessions and
//! impersonation cookies never pass. Hand-written gates can reuse
//! [`redirect_to_login`] and [`safe_next`].
//!
//! [`redirect_to_login`]: crate::auth::decorators::redirect_to_login
//! [`safe_next`]: crate::auth::decorators::safe_next
//! [`extract_next`]: crate::auth::decorators::extract_next

use std::collections::HashMap;
#[cfg(feature = "tenancy")]
use std::sync::Arc;

use axum::body::Body;
#[cfg(feature = "tenancy")]
use axum::extract::Request;
use axum::http::{header, HeaderValue, StatusCode};
#[cfg(feature = "tenancy")]
use axum::middleware::Next;
#[cfg(feature = "tenancy")]
use axum::response::IntoResponse as _;
use axum::response::Response;

/// Where the redirecting gates send anonymous users. Pass it, or just a
/// login URL, to [`login_required`] and its siblings. Defaults:
/// `login_url = "/login"`, `redirect_field = "next"`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LoginRequiredConfig {
    /// Where to send anonymous users. Default `"/login"`.
    pub login_url: String,
    /// Query-param name carrying the original URL. Default `"next"`.
    pub redirect_field: String,
}

with_setters!(LoginRequiredConfig {
    with_login_url => login_url: String,
    with_redirect_field => redirect_field: String,
});

impl Default for LoginRequiredConfig {
    fn default() -> Self {
        Self {
            login_url: "/login".into(),
            redirect_field: "next".into(),
        }
    }
}

/// A bare login URL, with the default `next` redirect field.
impl From<&str> for LoginRequiredConfig {
    fn from(login_url: &str) -> Self {
        Self::default().with_login_url(login_url.to_owned())
    }
}

impl From<String> for LoginRequiredConfig {
    fn from(login_url: String) -> Self {
        Self::default().with_login_url(login_url.to_owned())
    }
}

/// Middleware layer that redirects anonymous requests to `login_url`,
/// keeping the original URL in `?next=`. Pass a [`LoginRequiredConfig`]
/// to name another redirect field.
///
/// "Anonymous" means no auth-layer user and no session user: no
/// credential, or one for a different tenant.
///
/// See the module docs for wiring and login-handler examples.
#[cfg(feature = "tenancy")]
pub fn login_required(
    login_url: impl Into<LoginRequiredConfig>,
) -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone {
    let cfg = Arc::new(login_url.into());
    axum::middleware::from_fn(move |req: Request<Body>, next: Next| {
        let cfg = cfg.clone();
        async move { handle_login_required(cfg, req, next).await }
    })
}

/// Predicate-based access gate.
///
/// `predicate` runs against the [`crate::auth::User`] row, so
/// it can read any field. On `true` the request continues. On `false`,
/// or when the request is anonymous, it redirects to `login_url` with
/// `?next=`, like [`login_required`].
///
/// ```ignore
/// use rustango::auth::decorators::user_passes_test;
///
/// // Superuser-only sub-router:
/// let admin_only = Router::new()
///     .route("/admin/dashboard", get(dashboard))
///     .layer(user_passes_test("/login", |u| u.is_superuser));
/// ```
///
/// Anonymous requests never reach the predicate: they redirect
/// straight away. You do not need to add [`login_required`] as well.
#[cfg(feature = "tenancy")]
pub fn user_passes_test<F>(
    login_url: impl Into<LoginRequiredConfig>,
    predicate: F,
) -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone
where
    F: Fn(&crate::auth::User) -> bool + Send + Sync + 'static,
{
    let cfg = Arc::new(login_url.into());
    let pred = Arc::new(predicate);
    axum::middleware::from_fn(move |req: Request<Body>, next: Next| {
        let cfg = cfg.clone();
        let pred = pred.clone();
        async move { handle_user_passes_test(cfg, pred, req, next).await }
    })
}

#[cfg(feature = "tenancy")]
async fn handle_user_passes_test<F>(
    cfg: Arc<LoginRequiredConfig>,
    pred: Arc<F>,
    req: Request<Body>,
    next: Next,
) -> Response
where
    F: Fn(&crate::auth::User) -> bool + Send + Sync + 'static,
{
    let (mut parts, body) = req.into_parts();
    match gate_user(&mut parts, true).await {
        Ok(Some(u)) if u.row.as_ref().is_some_and(|row| pred(row)) => {
            return next.run(Request::from_parts(parts, body)).await;
        }
        Err(refused) => return refused,
        _ => {}
    }
    // Anonymous, or the predicate said no: redirect to login.
    let original = next_target(&parts);
    redirect_to_login(&cfg.login_url, &cfg.redirect_field, &original)
}

/// Like [`user_passes_test`], but returns `403 Forbidden` instead of
/// redirecting. Use it for JSON APIs, where a 302 to an HTML login
/// page is no use to the client.
///
/// An anonymous request gets 401 so the client can tell "sign in
/// first" apart from "signed in, but not allowed".
///
/// ```ignore
/// use rustango::auth::decorators::user_passes_test_or_403;
///
/// let api = Router::new()
///     .route("/api/admin/stats", get(stats))
///     .layer(user_passes_test_or_403(|u| u.is_superuser));
/// ```
#[cfg(feature = "tenancy")]
pub fn user_passes_test_or_403<F>(
    predicate: F,
) -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone
where
    F: Fn(&crate::auth::User) -> bool + Send + Sync + 'static,
{
    let pred = Arc::new(predicate);
    axum::middleware::from_fn(move |req: Request<Body>, next: Next| {
        let pred = pred.clone();
        async move { handle_user_passes_test_or_403(pred, req, next).await }
    })
}

#[cfg(feature = "tenancy")]
async fn handle_user_passes_test_or_403<F>(pred: Arc<F>, req: Request<Body>, next: Next) -> Response
where
    F: Fn(&crate::auth::User) -> bool + Send + Sync + 'static,
{
    let (mut parts, body) = req.into_parts();
    let row = match gate_user(&mut parts, true).await {
        Ok(user) => user.and_then(|u| u.row),
        Err(refused) => return refused,
    };
    match row {
        None => unauthorized(),
        Some(u) if pred(&u) => next.run(Request::from_parts(parts, body)).await,
        Some(_) => forbidden(),
    }
}

/// Gate that returns 401 for anonymous requests instead of
/// redirecting. The API counterpart to [`login_required`].
#[cfg(feature = "tenancy")]
pub fn login_required_or_401() -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone {
    user_passes_test_or_403(|_| true)
}

/// Gate a route to active superusers only, that is
/// `is_superuser && active`. Using this instead of a hand-written
/// predicate keeps every call site agreeing that a deactivated
/// superuser is locked out.
///
/// ```ignore
/// use rustango::auth::decorators::superuser_required;
///
/// let admin_routes = Router::new()
///     .route("/admin/dashboard", get(dashboard))
///     .layer(superuser_required("/login"));
/// ```
#[cfg(feature = "tenancy")]
pub fn superuser_required(
    login_url: impl Into<LoginRequiredConfig>,
) -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone {
    user_passes_test(login_url, |u| u.is_superuser && u.active)
}

/// API variant of [`superuser_required`]: 401 for anonymous, 403 for
/// anyone who is not an active superuser.
#[cfg(feature = "tenancy")]
pub fn superuser_required_or_403() -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone {
    user_passes_test_or_403(|u| u.is_superuser && u.active)
}

/// Gate a route to active users only. Anonymous sessions and
/// deactivated accounts (`active = false`) are redirected to
/// `login_url`.
///
/// The `SessionUser` extractor already drops inactive accounts, so
/// this is a second layer. Use it when a route must state the
/// active-only rule at the call site.
#[cfg(feature = "tenancy")]
pub fn active_required(
    login_url: impl Into<LoginRequiredConfig>,
) -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone {
    user_passes_test(login_url, |u| u.active)
}

/// API variant of [`active_required`]: 401 for anonymous, 403 for a
/// deactivated account.
#[cfg(feature = "tenancy")]
pub fn active_required_or_403() -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone {
    user_passes_test_or_403(|u| u.active)
}

/// Permission-codename access gate.
///
/// Like [`user_passes_test`], but the check is a permission lookup in
/// the tenant's perm engine instead of a closure over the `User` row.
/// Anonymous requests redirect to `login_url` with `?next=`. A signed-in
/// user without the codename gets `403 Forbidden`. Superusers skip the
/// codename check: the bypass lives in
/// [`crate::auth::permissions::has_perm`].
///
/// ```ignore
/// use rustango::auth::decorators::permission_required;
/// use rustango::auth::permissions::ACCESS_ADMIN_CODENAME;
///
/// // Gate the framework admin behind the reserved codename. Existing
/// // superusers keep working (bypass is automatic); non-superusers
/// // need an explicit grant via `set_user_perm(Grantor::System, uid,
/// // ACCESS_ADMIN_CODENAME, true, ...)`.
/// let admin = Router::new()
///     .route("/admin", get(dashboard))
///     .layer(permission_required("/login", ACCESS_ADMIN_CODENAME));
/// ```
///
/// **Tenant resolution**: the gate extracts [`crate::tenancy::extractors::TenantScope`]
/// for the pool that `has_perm` queries, on any backend. Routes using this
/// middleware MUST be mounted under the tenant context. A route
/// without one gets a 500, never an allow.
///
/// `rule` is one codename, or a [`PermRule`](crate::auth::permissions::PermRule)
/// for any or all of several: `PermRule::any(&["post.view", "post.edit"])`.
///
/// **Cost**: one codename read per request, shared with the other gates
/// and the handler's [`CallerPerms`](crate::auth::permissions::CallerPerms).
#[cfg(feature = "tenancy")]
pub fn permission_required(
    login_url: impl Into<LoginRequiredConfig>,
    rule: impl Into<crate::auth::permissions::PermRule>,
) -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone {
    let cfg = Arc::new(login_url.into());
    let rule = Arc::new(rule.into());
    axum::middleware::from_fn(move |req: Request<Body>, next: Next| {
        let (cfg, rule) = (cfg.clone(), rule.clone());
        async move { handle_permission_required(cfg, rule, req, next).await }
    })
}

/// API variant of [`permission_required`]: 401 for anonymous, 403 for
/// a signed-in user without the codename. Same rules, `PermRule`
/// included, and superuser bypass.
///
/// ```ignore
/// use rustango::auth::decorators::permission_required_or_403;
///
/// let api = Router::new()
///     .route("/api/admin/stats", get(stats))
///     .layer(permission_required_or_403("auth.access_admin"));
/// ```
#[cfg(feature = "tenancy")]
pub fn permission_required_or_403(
    rule: impl Into<crate::auth::permissions::PermRule>,
) -> impl tower::Layer<
    axum::routing::Route,
    Service = impl tower::Service<
        Request<Body>,
        Response = Response,
        Error = std::convert::Infallible,
        Future = impl Send + 'static,
    > + Clone
                  + Send
                  + Sync
                  + 'static,
> + Clone {
    let rule = Arc::new(rule.into());
    axum::middleware::from_fn(move |req: Request<Body>, next: Next| {
        let rule = rule.clone();
        async move { handle_permission_required_or_403(rule, req, next).await }
    })
}

#[cfg(feature = "tenancy")]
async fn handle_permission_required(
    cfg: Arc<LoginRequiredConfig>,
    rule: Arc<crate::auth::permissions::PermRule>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let (mut parts, body) = req.into_parts();
    let uid = match gate_user(&mut parts, false).await {
        Ok(Some(u)) => u.caller.id,
        Ok(None) => {
            // Anonymous: redirect to login with ?next=.
            let original = next_target(&parts);
            return redirect_to_login(&cfg.login_url, &cfg.redirect_field, &original);
        }
        Err(refused) => return refused,
    };
    let tenant = match tenant_scope(&mut parts).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let perms = match crate::auth::permissions::CallerPerms::read(
        &mut parts.extensions,
        uid,
        tenant.pool(),
    )
    .await
    {
        Ok(perms) => perms,
        Err(e) => return perm_read_failed(&e),
    };
    let has = perms.satisfies(&rule);
    if has {
        let req = Request::from_parts(parts, body);
        return next.run(req).await;
    }
    forbidden()
}

/// The gate's signed-in user, with its active `User` row when `row` asks
/// for it. `Ok(None)` is nobody signed in; `Err` refuses a credential bound
/// to another tenant, and a failed tenant, session or user read is a `503`
/// (never a `401`, which a client takes for "signed out").
#[cfg(feature = "tenancy")]
async fn gate_user(
    parts: &mut axum::http::request::Parts,
    row: bool,
) -> Result<Option<crate::auth::access::SignedIn>, Response> {
    use crate::auth::access::Caller;
    let org = match crate::tenancy::middleware::request_org(parts, &parts.extensions).await {
        Some(Ok(Some(org))) => org,
        Some(Err(e)) => return Err(tenant_refusal(e.into())),
        Some(Ok(None)) | None => return Ok(None),
    };
    let mut user = match Caller::signed_in(parts, &org).await {
        Ok(Some(user)) => user,
        Ok(None) => return Ok(None),
        Err(outcome) => return Err(refused(outcome)),
    };
    if row && user.row.is_none() {
        user.row = user_row(parts, &org, user.caller.id).await?;
        if user.row.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(user))
}

/// `id`'s row in `org`, if it is active; a failed read is a `503`.
#[cfg(feature = "tenancy")]
async fn user_row(
    parts: &axum::http::request::Parts,
    org: &crate::core::tenant::Org,
    id: crate::core::UserId,
) -> Result<Option<crate::auth::User>, Response> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    let pool = match crate::tenancy::middleware::request_pool(&parts.extensions, org).await {
        Some(Ok(pool)) => pool,
        Some(Err(e)) => return Err(tenant_refusal(e.into())),
        None => return Ok(None),
    };
    let rows = crate::auth::User::objects()
        .where_(crate::auth::User::id.eq(id.get()))
        .fetch(&pool)
        .await
        .map_err(|e| refused(crate::auth::access::Outcome::Unavailable(e.to_string())))?;
    Ok(rows.into_iter().next().filter(|u| u.active))
}

/// The tenant pool the perm engine reads, on any backend. An unresolved
/// tenant cannot be authorised, so it is refused.
#[cfg(feature = "tenancy")]
async fn tenant_scope(
    parts: &mut axum::http::request::Parts,
) -> Result<crate::tenancy::extractors::TenantScope, Response> {
    use axum::extract::FromRequestParts as _;
    crate::tenancy::extractors::TenantScope::from_request_parts(parts, &())
        .await
        .map_err(tenant_refusal)
}

/// A tenant the gate cannot use, in the app's format; a browser gets a page.
#[cfg(feature = "tenancy")]
fn tenant_refusal(r: crate::tenancy::extractors::TenantRejection) -> Response {
    crate::http::error_pages::with_page_words(r.into_response())
}

/// A failed permission read is an outage, not a missing permission:
/// a logged `503`, never a `403`.
#[cfg(feature = "tenancy")]
fn perm_read_failed(e: &crate::tenancy::TenancyError) -> Response {
    refused(crate::auth::access::Outcome::Unavailable(e.to_string()))
}

/// The gates' `401`, in the app's error format.
#[cfg(feature = "tenancy")]
fn unauthorized() -> Response {
    refused(crate::auth::access::Outcome::Unauthenticated)
}

/// The gates' `403`, in the app's error format.
#[cfg(feature = "tenancy")]
fn forbidden() -> Response {
    refused(crate::auth::access::Outcome::Forbidden)
}

/// The one refusal every gate sends, shared with `RouteAccess`; a browser
/// gets it as an error page.
#[cfg(feature = "tenancy")]
fn refused(outcome: crate::auth::access::Outcome) -> Response {
    crate::http::error_pages::with_page_words(outcome.refusal().expect("a refusal, not Allow"))
}

#[cfg(feature = "tenancy")]
async fn handle_permission_required_or_403(
    rule: Arc<crate::auth::permissions::PermRule>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let (mut parts, body) = req.into_parts();
    let uid = match gate_user(&mut parts, false).await {
        Ok(Some(u)) => u.caller.id,
        Ok(None) => {
            // Anonymous: 401 means "sign in first".
            return unauthorized();
        }
        Err(refused) => return refused,
    };
    let tenant = match tenant_scope(&mut parts).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let perms = match crate::auth::permissions::CallerPerms::read(
        &mut parts.extensions,
        uid,
        tenant.pool(),
    )
    .await
    {
        Ok(perms) => perms,
        Err(e) => return perm_read_failed(&e),
    };
    let has = perms.satisfies(&rule);
    if has {
        let req = Request::from_parts(parts, body);
        return next.run(req).await;
    }
    forbidden()
}

#[cfg(feature = "tenancy")]
async fn handle_login_required(
    cfg: Arc<LoginRequiredConfig>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let (mut parts, body) = req.into_parts();
    match gate_user(&mut parts, false).await {
        Ok(Some(_)) => return next.run(Request::from_parts(parts, body)).await,
        Err(refused) => return refused,
        Ok(None) => {}
    }
    // Anonymous: build the 302 target from the original URL.
    let original = next_target(&parts);
    redirect_to_login(&cfg.login_url, &cfg.redirect_field, &original)
}

/// The `?next=` target: the path and query as sent, nest prefix included.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
fn next_target(parts: &axum::http::request::Parts) -> String {
    crate::http::urls::original_uri(&parts.uri, &parts.extensions)
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |p| p.as_str().to_owned())
}

/// Build the 302 to `login_url` with the URL-encoded `original` path
/// in `?next=`. Public so hand-written gates can reuse it.
#[must_use]
pub fn redirect_to_login(login_url: &str, redirect_field: &str, original: &str) -> Response {
    let target = build_login_url(login_url, redirect_field, original);
    let mut res = Response::builder()
        .status(StatusCode::FOUND)
        .body(Body::empty())
        .expect("302 + empty body is always valid");
    if let Ok(v) = HeaderValue::from_str(&target) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    res
}

fn build_login_url(login_url: &str, redirect_field: &str, original: &str) -> String {
    let encoded = crate::http::url_codec::url_encode(original);
    let sep = if login_url.contains('?') { '&' } else { '?' };
    format!("{login_url}{sep}{redirect_field}={encoded}")
}

// ------------------------------------------------------------------ login-handler helpers

/// Read the `next` query parameter from a query map. Returns `None`
/// when it is missing or empty, so the caller can fall back to `"/"`.
#[must_use]
pub fn extract_next(query: &HashMap<String, String>) -> Option<String> {
    extract_next_named(query, "next")
}

/// Like [`extract_next`], but with a custom field name matching
/// [`LoginRequiredConfig::redirect_field`].
#[must_use]
pub fn extract_next_named(query: &HashMap<String, String>, field: &str) -> Option<String> {
    query
        .get(field)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Open-redirect defence. Returns `Some(next)` only for a
/// same-origin, root-relative path. Rejects:
///
/// - URLs with a scheme (`http://evil.example/`, `//evil.example/x`)
/// - Backslash forms a browser turns into a host (`/\evil.example/x`)
/// - Percent-encoded forms of those
///   (`%2F%2Fevil.example/x` decodes to `//evil.example/x`)
/// - Control characters, empty and whitespace-only values
///
/// ```rust
/// use rustango::auth::decorators::safe_next;
/// assert_eq!(safe_next("/profile"), Some("/profile".to_owned()));
/// assert_eq!(safe_next("http://evil.example/x"), None);
/// assert_eq!(safe_next("//evil.example/x"), None);
/// assert_eq!(safe_next("/\\evil.example/x"), None);
/// assert_eq!(safe_next("%2F%2Fevil.example/x"), None);  // decoded → //evil
/// assert_eq!(safe_next(""), None);
/// ```
///
/// It does **not** check that the path is a real route. That is
/// intended: a 404 after login is far better than a phishing
/// redirect.
#[must_use]
pub fn safe_next(next: &str) -> Option<String> {
    let trimmed = next.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Raw control characters are the dangerous form. A browser strips
    // a raw TAB while parsing, so `/<TAB>/evil` leaves as the
    // protocol-relative `//evil`; a raw CR or LF breaks `HeaderValue`.
    // An encoded one is inert, since this returns the still-encoded
    // value.
    if trimmed.chars().any(char::is_control) {
        return None;
    }
    // Only the first two bytes decide the shape, so decode a bounded
    // prefix. Decoding the whole caller-supplied value to read two
    // bytes is costly on a pre-auth path.
    const SHAPE_PREFIX: usize = 24;
    let head: String = trimmed.chars().take(SHAPE_PREFIX).collect();
    if !is_safe_path(&crate::http::url_codec::url_decode(&head)) {
        return None;
    }
    // The raw form must be path-shaped too: decoding can only reveal
    // a `//`, never hide one.
    if !is_safe_path(trimmed) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// A post-login `next` to land on: [`safe_next`], and not back on the
/// login or logout page, which would loop.
#[cfg(any(feature = "tenancy", feature = "admin"))]
pub(crate) fn login_next(next: Option<&str>, login_url: &str, logout_url: &str) -> Option<String> {
    next.and_then(safe_next)
        .filter(|s| !s.starts_with(login_url) && !s.starts_with(logout_url))
}

/// The path of `next` as a browser resolves it: query and fragment cut,
/// percent-decoded, `\` read as `/`.
#[cfg(any(feature = "tenancy", all(feature = "admin", feature = "sso")))]
pub(crate) fn resolved_path(next: &str) -> String {
    let raw = next.split(['?', '#']).next().unwrap_or_default();
    crate::http::url_codec::url_decode(raw).replace('\\', "/")
}

/// Whether a resolved path has a `.` or `..` segment a browser would collapse.
#[cfg(any(feature = "tenancy", all(feature = "admin", feature = "sso")))]
pub(crate) fn has_dot_segment(resolved: &str) -> bool {
    resolved.split('/').any(|seg| seg == "." || seg == "..")
}

/// Shared check for the raw and the decoded form of `next`. The path
/// must start with `/` and must NOT start with `//` (scheme-relative)
/// or `/\` (backslash host).
fn is_safe_path(s: &str) -> bool {
    // Control characters first. A browser strips TAB, CR and LF while
    // parsing a URL, so `/<TAB>/evil.example/x` looks path-shaped here
    // and leaves as the protocol-relative `//evil.example/x`.
    // `HeaderValue` accepts TAB, so nothing downstream catches it.
    // Other callers rely on this check, so do not move it.
    if s.chars().any(char::is_control) {
        return false;
    }
    // Compare bytes instead of normalising a copy: the decision needs
    // only two bytes. A browser rewrites `\` to `/`, so `//` and `/\`
    // are both protocol-relative once the request leaves.
    let b = s.as_bytes();
    if b.first() != Some(&b'/') {
        return false;
    }
    !matches!(b.get(1), Some(b'/' | b'\\'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A config passed to the gate names the redirect field it uses.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn login_required_takes_a_config_with_its_redirect_field() {
        use tower::ServiceExt as _;
        let gate = |cfg: LoginRequiredConfig| {
            axum::Router::new()
                .route("/x", axum::routing::get(|| async { "in" }))
                .route_layer(login_required(cfg))
        };
        let location = |res: Response| res.headers()[header::LOCATION].to_str().unwrap().to_owned();
        let req = || axum::http::Request::get("/x").body(Body::empty()).unwrap();
        let cfg = LoginRequiredConfig::default()
            .with_login_url("/signin".into())
            .with_redirect_field("return_to".into());
        let res = gate(cfg).oneshot(req()).await.unwrap();
        assert_eq!(location(res), "/signin?return_to=%2Fx");
        let res = gate("/login".into()).oneshot(req()).await.unwrap();
        assert_eq!(location(res), "/login?next=%2Fx");
    }

    #[test]
    fn build_login_url_appends_next_as_query() {
        let url = build_login_url("/login", "next", "/protected");
        assert_eq!(url, "/login?next=%2Fprotected");
    }

    #[test]
    fn build_login_url_uses_ampersand_when_login_already_has_query() {
        let url = build_login_url("/login?foo=1", "next", "/protected");
        assert_eq!(url, "/login?foo=1&next=%2Fprotected");
    }

    #[test]
    fn build_login_url_url_encodes_path_with_special_chars() {
        let url = build_login_url("/login", "next", "/posts/hello world?page=2");
        // Space → %20, `?` → %3F, `=` → %3D so the inner query is
        // safely captured as a single `next` value.
        assert!(url.contains("%20"));
        assert!(url.contains("%3F") || url.contains("%26") || url.contains("page%3D2"));
    }

    /// `&` and `?` inside `next` must not end the value early.
    #[test]
    fn build_login_url_escapes_ampersand_and_question_mark() {
        let url = build_login_url("/login", "next", "/p?a=1&b=2");
        assert_eq!(url, "/login?next=%2Fp%3Fa%3D1%26b%3D2");
    }

    #[test]
    fn redirect_to_login_returns_302_with_location() {
        let res = redirect_to_login("/login", "next", "/profile");
        assert_eq!(res.status(), StatusCode::FOUND);
        let loc = res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert_eq!(loc, "/login?next=%2Fprofile");
    }

    #[test]
    fn redirect_to_login_joins_with_ampersand_after_a_query() {
        let res = redirect_to_login("/login?lang=fr", "next", "/profile");
        let loc = res.headers().get(header::LOCATION).unwrap();
        assert_eq!(loc, "/login?lang=fr&next=%2Fprofile");
    }

    #[test]
    fn redirect_to_login_drops_location_on_crlf_attempt() {
        // CRLF in the original URL is a response-splitting vector.
        // The value is percent-encoded first, so no raw CRLF reaches
        // the header. That invariant is what is asserted, not the
        // exact encoded form.
        let res = redirect_to_login("/login", "next", "/profile\r\nSet-Cookie: pwned=1");
        assert_eq!(res.status(), StatusCode::FOUND);
        let loc = res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(!loc.contains('\r'), "raw \\r in Location header: {loc}");
        assert!(!loc.contains('\n'), "raw \\n in Location header: {loc}");
    }

    #[test]
    fn extract_next_returns_value_when_present() {
        let mut q = HashMap::new();
        q.insert("next".to_owned(), "/profile".to_owned());
        assert_eq!(extract_next(&q), Some("/profile".to_owned()));
    }

    #[test]
    fn extract_next_returns_none_when_absent_or_empty() {
        assert_eq!(extract_next(&HashMap::new()), None);
        let mut q = HashMap::new();
        q.insert("next".to_owned(), "".to_owned());
        assert_eq!(extract_next(&q), None);
        q.insert("next".to_owned(), "   ".to_owned());
        assert_eq!(extract_next(&q), None);
    }

    #[test]
    fn extract_next_named_uses_custom_field() {
        let mut q = HashMap::new();
        q.insert("redirect_to".to_owned(), "/profile".to_owned());
        assert_eq!(extract_next(&q), None);
        assert_eq!(
            extract_next_named(&q, "redirect_to"),
            Some("/profile".to_owned())
        );
    }

    #[test]
    fn safe_next_accepts_root_relative_paths() {
        assert_eq!(safe_next("/profile"), Some("/profile".to_owned()));
        assert_eq!(safe_next("/posts/42"), Some("/posts/42".to_owned()));
        assert_eq!(
            safe_next("/search?q=hello"),
            Some("/search?q=hello".to_owned())
        );
    }

    #[test]
    fn safe_next_rejects_absolute_urls() {
        assert_eq!(safe_next("http://evil.example/x"), None);
        assert_eq!(safe_next("https://evil.example/x"), None);
        assert_eq!(safe_next("ftp://evil.example/"), None);
        // Scheme-relative is a phishing vector: a browser routes
        // this to <host>/x.
        assert_eq!(safe_next("//evil.example/x"), None);
    }

    #[test]
    fn safe_next_rejects_backslash_variant() {
        // A browser rewrites the backslash to `/`, giving
        // `//evil.example/x`, which routes to the attacker's host.
        assert_eq!(safe_next("/\\evil.example/x"), None);
    }

    #[test]
    fn safe_next_rejects_percent_encoded_bypass() {
        // These start with `/` but decode to `//evil.example/x`, a
        // phishing redirect. The fix is to decode before checking.
        assert_eq!(safe_next("%2F%2Fevil.example/x"), None);
        assert_eq!(safe_next("%2f%2fevil.example/x"), None);
        // Double-slash with the second slash encoded.
        assert_eq!(safe_next("/%2Fevil.example/x"), None);
        // Backslash variant percent-encoded.
        assert_eq!(safe_next("/%5Cevil.example/x"), None);
    }

    #[test]
    fn safe_next_accepts_legitimate_percent_encodes_in_path() {
        // Only percent-encodes that decode to a host pattern are
        // rejected. A literal `%20` in the path stays valid.
        assert_eq!(
            safe_next("/profile/hello%20world"),
            Some("/profile/hello%20world".to_owned())
        );
    }

    #[test]
    fn safe_next_rejects_empty_and_whitespace() {
        assert_eq!(safe_next(""), None);
        assert_eq!(safe_next("   "), None);
        assert_eq!(safe_next("\t\n"), None);
    }

    #[test]
    fn safe_next_strips_surrounding_whitespace() {
        assert_eq!(safe_next("  /profile  "), Some("/profile".to_owned()));
    }

    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn login_required_layer_redirects_anonymous_to_login_url() {
        use axum::body::Body;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt as _;

        async fn protected() -> &'static str {
            "secret"
        }

        let app = Router::new()
            .route("/profile", get(protected))
            .layer(login_required("/login"));

        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/profile")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // No TenantContext, so SessionUser is None and the gate
        // redirects to /login?next=/profile.
        assert_eq!(res.status(), StatusCode::FOUND);
        let loc = res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert_eq!(loc, "/login?next=%2Fprofile");
    }

    /// Under `nest`, `next=` is the path the browser asked for.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn a_nested_gate_keeps_the_prefix_in_next() {
        use axum::body::Body;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt as _;

        let inner = Router::new()
            .route("/orders", get(|| async { "secret" }))
            .layer(login_required("/login"));
        let res = Router::new()
            .nest("/app", inner)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/app/orders?page=2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
        assert_eq!(
            res.headers()[header::LOCATION],
            "/login?next=%2Fapp%2Forders%3Fpage%3D2"
        );
    }

    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn user_passes_test_redirects_anonymous_to_login_url() {
        use axum::body::Body;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt as _;

        async fn staff_only() -> &'static str {
            "staff zone"
        }

        // The predicate never runs for an anonymous request.
        let app = Router::new()
            .route("/admin/dashboard", get(staff_only))
            .layer(user_passes_test("/login", |u| u.is_superuser));

        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/admin/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::FOUND);
        let loc = res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert_eq!(loc, "/login?next=%2Fadmin%2Fdashboard");
    }

    #[cfg(feature = "tenancy")]
    #[test]
    fn user_passes_test_signature_compiles_with_closure_predicate() {
        // Compile-only: pin the signature so the predicate can be a
        // closure over locals. The body never runs.
        let _ = || {
            let _layer =
                user_passes_test("/login", |u: &crate::auth::User| u.is_superuser && u.active);
        };
    }

    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn user_passes_test_or_403_returns_401_for_anonymous() {
        use axum::body::Body;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt as _;

        async fn admin_only() -> &'static str {
            "ok"
        }

        let app = Router::new()
            .route("/api/admin/stats", get(admin_only))
            .layer(user_passes_test_or_403(|u| u.is_superuser));

        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/admin/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // No SessionUser means 401, not the 403 a signed-in but
        // unauthorised user would get.
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    /// The gates' refusals come out in the app's error format.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn the_gates_answer_in_the_error_format() {
        use crate::http::error_format::{ErrorFormat, ErrorFormatRouterExt as _};
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt as _;

        let gated = [
            Router::new()
                .route("/x", get(|| async { "ok" }))
                .layer(user_passes_test_or_403(|u| u.is_superuser)),
            Router::new()
                .route("/x", get(|| async { "ok" }))
                .layer(permission_required_or_403("auth.access_admin")),
        ];
        for app in gated {
            let res = app
                .error_format(ErrorFormat::ProblemDetails)
                .oneshot(axum::http::Request::get("/x").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                res.headers()[header::CONTENT_TYPE],
                "application/problem+json"
            );
        }
    }

    #[cfg(feature = "tenancy")]
    #[test]
    fn login_required_or_401_signature_compiles() {
        // Compile-only: pin the no-arg variant's signature.
        let _ = || {
            let _layer = login_required_or_401();
        };
    }

    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn superuser_required_redirects_anonymous_to_login() {
        use axum::body::Body;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt as _;

        async fn admin_only() -> &'static str {
            "admin zone"
        }

        let app = Router::new()
            .route("/admin/dashboard", get(admin_only))
            .layer(superuser_required("/login"));

        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/admin/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::FOUND);
        let loc = res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert_eq!(loc, "/login?next=%2Fadmin%2Fdashboard");
    }

    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn superuser_required_or_403_returns_401_for_anonymous() {
        use axum::body::Body;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt as _;

        async fn admin_api() -> &'static str {
            "ok"
        }

        let app = Router::new()
            .route("/api/admin", get(admin_api))
            .layer(superuser_required_or_403());

        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/admin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn active_required_redirects_anonymous_to_login() {
        use axum::body::Body;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt as _;

        async fn dashboard() -> &'static str {
            "dashboard"
        }

        let app = Router::new()
            .route("/dashboard", get(dashboard))
            .layer(active_required("/login"));

        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/dashboard")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::FOUND);
        let loc = res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert_eq!(loc, "/login?next=%2Fdashboard");
    }

    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn active_required_or_403_returns_401_for_anonymous() {
        use axum::body::Body;
        use axum::routing::get;
        use axum::Router;
        use tower::ServiceExt as _;

        async fn me_api() -> &'static str {
            "ok"
        }

        let app = Router::new()
            .route("/api/me", get(me_api))
            .layer(active_required_or_403());

        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/me")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }
}
