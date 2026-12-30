//! One central callback for shared SSO providers.
//!
//! A shared provider's normal callback is on each tenant's own host, so the
//! identity provider must list every tenant host. With `central_callback`
//! on, every tenant sends the sign-in through one host instead
//! (`[tenancy] sso_central_host`), and the IdP lists one redirect URI:
//! `https://<central host>/sso/<slug>/callback`.
//!
//! ## The hops
//!
//! 1. **Tenant begin** (`{login}/sso/{slug}`): sets a browser-bound cookie
//!    and sends a signed *start* token to `<central>/sso/{slug}/start`.
//! 2. **Central start**: checks it, keeps the flow in a cookie named after
//!    the OAuth `state`, and redirects to the IdP.
//! 3. **Central callback**: claims `state` once on every replica, loads the
//!    org (gone or inactive refuses), re-resolves the provider in the
//!    tenant, runs the sign-in rules there, and sends a signed *finish*
//!    token back to the tenant's `{login}/sso/{slug}/handoff`.
//! 4. **Tenant handoff**: checks the token is for this tenant, origin,
//!    page and browser, spends it once, reloads the user, then finishes
//!    the sign-in as the per-host callback would.
//!
//! Tokens hold ids only, live 60 seconds (the flow cookie 600), and each
//! kind has its own signature tag. A refusal on the central host goes back
//! to the tenant's handoff with `?sso_error=<code>`.

use axum::extract::{Path, Query};
use axum::http::request::Parts;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use serde::{Deserialize, Serialize};

use super::impersonation_handoff::{
    random_id, HandoffError, JtiBlacklist, CENTRAL_FLOW_TAG, FINISH_TAG, HANDOFF_TTL_SECS,
    START_TAG,
};
use super::server::LinkApex;
use crate::auth::login_throttle::{LoginAttempt, LoginDoor};
use crate::auth::signed_cookie::{secure_cookies, PasswordFingerprint, SealedToken, SessionSecret};
use crate::auth::sso::link::LinkSource;
use crate::auth::sso::policy::Surface;
use crate::auth::sso::{
    build_provider_for, finish_handshake, CallbackParams, FlowCookie, NoCode, OAuth2Flow,
};
use crate::auth::User;
use crate::core::tenant::{Org, TenantSlug};
use crate::sql::Pool;

/// The browser-bound cookie a central sign-in starts with: `Path=/`, so a
/// path-prefix tenant gets `__Host-` too and no sibling host can plant it.
const BIND_COOKIE: &str = "rustango_sso_bind";

/// How long a central sign-in may take, start to hand-back.
const FLOW_TTL_SECS: i64 = 600;

/// Spent ids of each kind in the shared spent-token table.
const FLOW_JTI_PREFIX: &str = "sso-flow:";
const FINISH_JTI_PREFIX: &str = "sso-fin:";

/// The central SSO host, `host[:port]`: config or env only, so every host
/// writer and the dispatcher see the same value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CentralHost {
    /// `host[:port]` as configured, lowercased.
    authority: String,
    /// The host name, no port.
    host: String,
}

impl CentralHost {
    /// A bare `host[:port]`; `None` for a scheme, path or bad name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim().to_ascii_lowercase();
        crate::http::urls::HostAuthority::parse(&raw)?;
        let host = crate::http::urls::normalize_host(&raw)?;
        Some(Self {
            authority: raw,
            host,
        })
    }

    /// The host name, without the port.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// `scheme://host[:port]`, as tenant links pick the scheme.
    pub(crate) fn origin(&self) -> String {
        let port = crate::http::urls::split_host_port(&self.authority)
            .and_then(|(_, p)| p)
            .map(|p| format!(":{p}"))
            .unwrap_or_default();
        super::server::tenant_origin(&self.host, &port)
    }

    /// The IdP redirect URI for `slug`.
    pub(crate) fn callback_uri(&self, slug: &str) -> String {
        format!("{}/sso/{slug}/callback", self.origin())
    }

    /// Whether a request is for this host.
    pub(crate) fn serves(&self, headers: &axum::http::HeaderMap, uri: &axum::http::Uri) -> bool {
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| uri.authority().map(axum::http::uri::Authority::as_str));
        host.and_then(crate::http::urls::normalize_host)
            .is_some_and(|h| h == self.host)
    }
}

/// The configured central host.
///
/// # Errors
/// [`super::TenancyError::Validation`] when the value is not a bare `host[:port]`.
pub fn sso_central_host() -> Result<Option<CentralHost>, super::TenancyError> {
    match super::server::configured_sso_central_host() {
        None => Ok(None),
        Some(raw) => CentralHost::parse(&raw).map(Some).ok_or_else(|| {
            super::TenancyError::Validation(format!(
                "sso_central_host `{raw}` is not a bare host[:port]"
            ))
        }),
    }
}

/// Whether `host` (normalized) is the central SSO host, which no tenant
/// may claim. An unparsable setting reserves nothing; boot refuses it.
pub(crate) fn is_central_host(host: &str) -> bool {
    matches!(sso_central_host(), Ok(Some(c)) if c.host().eq_ignore_ascii_case(host))
}

/// Plain (non-`Secure`) cookies only on a dev tier: without `Secure`
/// the `__Host-` prefix is lost and a sibling host could plant a cookie.
pub(crate) fn cookies_ok() -> bool {
    secure_cookies() || crate::env::is_dev_tier(&crate::env::tier_from_env())
}

/// Boot checks for central sign-in: a usable host that is not the apex,
/// and `Secure` cookies outside the dev tier.
///
/// # Errors
/// [`super::TenancyError::Validation`] naming the problem.
pub(crate) fn check_boot(apex: &str) -> Result<(), super::TenancyError> {
    check_boot_with(sso_central_host()?.as_ref(), apex, cookies_ok())
}

fn check_boot_with(
    central: Option<&CentralHost>,
    apex: &str,
    cookies_ok: bool,
) -> Result<(), super::TenancyError> {
    let Some(central) = central else {
        return Ok(());
    };
    if central
        .host()
        .eq_ignore_ascii_case(apex.strip_suffix('.').unwrap_or(apex))
    {
        return Err(super::TenancyError::Validation(format!(
            "sso_central_host `{}` is the apex; pick a host of its own",
            central.host()
        )));
    }
    if !cookies_ok {
        return Err(super::TenancyError::Validation(
            "sso_central_host needs Secure cookies outside the dev tier \
             ([security] secure_cookies = true, served over HTTPS)"
                .into(),
        ));
    }
    Ok(())
}

/// Boot check against the registry: no tenant holds the central host.
///
/// # Errors
/// [`super::TenancyError::Validation`] when a tenant claims it, or a read error.
pub(crate) async fn check_unclaimed(registry: &Pool) -> Result<(), super::TenancyError> {
    let Some(central) = sso_central_host()? else {
        return Ok(());
    };
    if super::org_host::host_claimed(registry, central.host(), None).await? {
        return Err(super::TenancyError::Validation(format!(
            "sso_central_host `{}` is a tenant's host; remove it from that tenant",
            central.host()
        )));
    }
    Ok(())
}

/// Which sign-in a central flow finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Purpose {
    TenantAdmin,
    Member,
}

impl Purpose {
    fn surface(self) -> Surface {
        match self {
            Self::TenantAdmin => Surface::TenantAdmin,
            Self::Member => Surface::Member,
        }
    }

    fn signal_source(self) -> &'static str {
        match self {
            Self::TenantAdmin => "tenant_admin_sso",
            Self::Member => "member_sso",
        }
    }
}

/// Why the central host gave up; each maps to the page's own error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bounce {
    Denied,
    Expired,
    Disabled,
    Config,
    Refused,
    Handshake,
    /// A new account waits for approval.
    Pending,
}

impl Bounce {
    /// The `?sso_error=` the tenant's own error page knows.
    pub(crate) fn code(self, purpose: Purpose) -> &'static str {
        match purpose {
            Purpose::TenantAdmin => match self {
                Self::Denied => "denied",
                Self::Expired => "expired",
                Self::Disabled => "disabled",
                Self::Config => "config",
                Self::Refused => super::sso::REFUSED,
                Self::Handshake => "handshake",
                Self::Pending => super::sso::PENDING,
            },
            Purpose::Member => self.member().code(),
        }
    }

    /// The member page's failure for it.
    pub(crate) fn member(self) -> super::member_auth::SsoFailure {
        use super::member_auth::SsoFailure as F;
        match self {
            Self::Denied => F::Denied,
            Self::Expired => F::Expired,
            Self::Disabled => F::UnknownProvider,
            Self::Config => F::Unavailable,
            Self::Refused => F::Refused,
            Self::Handshake => F::Upstream,
            Self::Pending => F::Pending,
        }
    }
}

/// What the tenant host that began asks the central host to do. Sealed,
/// so the central host never trusts a query parameter for any of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Start {
    org: i64,
    slug: String,
    provider: String,
    /// The shared row's id: a changed row refuses.
    row: i64,
    purpose: Purpose,
    page: String,
    /// The tenant's login path, prefix included.
    login_path: String,
    /// Member sign-up when the provider sets none (`auto_provision`).
    open_signup: bool,
    /// The member router offers shared providers.
    shared: bool,
    /// The session cap before the provider's own limits.
    ttl_cap: i64,
    next: Option<String>,
    /// `scheme://host[:port]` the sign-in began on.
    begin: String,
    /// SHA-256 (hex) of the bind cookie.
    bind: String,
    exp: i64,
}

impl crate::crypto::sealed::Expiring for Start {
    fn is_expired_at(&self, now: i64) -> bool {
        now >= self.exp
    }
}

/// The central flow cookie: the OAuth flow and what started it.
#[derive(Serialize, Deserialize)]
struct CentralFlow {
    flow: OAuth2Flow,
    start: Start,
}

impl crate::crypto::sealed::Expiring for CentralFlow {
    fn is_expired_at(&self, now: i64) -> bool {
        self.flow.is_expired_at(now)
    }
}

/// The central host's hand-back. Ids only.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Finish {
    org: i64,
    slug: String,
    provider: String,
    row: i64,
    uid: i64,
    created: bool,
    ttl: i64,
    next: Option<String>,
    purpose: Purpose,
    page: String,
    login_path: String,
    /// The tenant origin this token is for.
    aud: String,
    bind: String,
    jti: String,
    exp: i64,
    iat: i64,
    pwf: PasswordFingerprint,
}

impl crate::crypto::sealed::Expiring for Finish {
    fn is_expired_at(&self, now: i64) -> bool {
        now >= self.exp
    }
}

/// The bind cookie: `__Host-` over HTTPS.
fn bind_cookie() -> FlowCookie<'static> {
    FlowCookie::new(BIND_COOKIE, "/", secure_cookies())
}

fn sha256(s: &str) -> String {
    crate::crypto::internal::sha256_hex(s.as_bytes())
}

/// A tenant sign-in about to go through the central host.
pub(crate) struct Begin<'a> {
    pub org: &'a Org,
    pub slug: &'a str,
    /// The shared row's id.
    pub row: i64,
    pub purpose: Purpose,
    pub page: &'a str,
    /// The login path, prefix included.
    pub login_path: String,
    pub open_signup: bool,
    pub shared: bool,
    pub ttl_cap: i64,
    pub next: Option<String>,
    pub secret: &'a SessionSecret,
    pub parts: &'a Parts,
}

/// Whether a resolved shared row sends its sign-ins through the central
/// host. A row whose flag cannot be read does not: its begin answers
/// `config` rather than a wrong redirect URI.
pub(crate) async fn uses_central(
    registry: &Pool,
    source: LinkSource,
    row: i64,
) -> Result<bool, ()> {
    if source != LinkSource::Shared {
        return Ok(false);
    }
    match crate::auth::sso::provider::read_columns::<super::sso::SharedSsoProvider>(
        registry,
        row,
        crate::auth::sso::provider::LATER_SHARED,
    )
    .await
    {
        Ok(None) => Ok(false),
        Ok(Some(r)) => Ok(crate::auth::sso::provider::flag(&r, "central_callback") == Some(true)),
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", row, "central_callback unreadable: {e}");
            Err(())
        }
    }
}

/// Step 1: bind the browser and send it to the central start.
///
/// # Errors
/// [`Bounce::Config`] with no usable central host, unsafe cookies, or a
/// tenant no host routes to.
pub(crate) fn begin(b: Begin<'_>) -> Result<Response, Bounce> {
    let central = match sso_central_host() {
        Ok(Some(c)) => c,
        _ => {
            tracing::error!(target: "rustango::tenancy::sso", slug = b.slug, "central_callback provider without a usable sso_central_host");
            return Err(Bounce::Config);
        }
    };
    if !cookies_ok() {
        tracing::error!(target: "rustango::tenancy::sso", "central sign-in needs Secure cookies outside dev");
        return Err(Bounce::Config);
    }
    // The hand-back goes to a host the registry routes; a header-only tenant has none.
    if !super::provision::is_routable(
        b.org.host_pattern.as_deref(),
        b.org.path_prefix.as_deref(),
        b.org.port,
    ) {
        tracing::error!(target: "rustango::tenancy::sso", tenant = %b.org.slug, "central sign-in for a tenant no host routes");
        return Err(Bounce::Config);
    }
    let Some(begin_origin) = super::member_auth::external_base(b.parts) else {
        return Err(Bounce::Config);
    };
    let Some(tenant) = TenantSlug::of(b.org) else {
        return Err(Bounce::Config);
    };
    let bind = random_id::<32>();
    let start = Start {
        org: tenant.org_id,
        slug: tenant.slug.clone(),
        provider: b.slug.to_owned(),
        row: b.row,
        purpose: b.purpose,
        page: b.page.to_owned(),
        login_path: b.login_path,
        open_signup: b.open_signup,
        shared: b.shared,
        ttl_cap: b.ttl_cap,
        next: b.next,
        begin: begin_origin,
        bind: sha256(&bind),
        exp: chrono::Utc::now().timestamp() + HANDOFF_TTL_SECS,
    };
    let token = SealedToken::seal(b.secret.key(), START_TAG, &start);
    let to = format!("{}/sso/{}/start?t={token}", central.origin(), b.slug);
    let mut resp = redirect(&to);
    append_cookie(&mut resp, &bind_cookie().set(&bind, FLOW_TTL_SECS));
    Ok(resp)
}

/// The central host's routes: start and the one IdP callback. The server
/// builder mounts them on the central host; a hand-built app routes that host here.
#[must_use]
pub fn router() -> Router<()> {
    Router::new()
        .route("/sso/{slug}/start", get(central_start))
        .route("/sso/{slug}/callback", get(central_callback))
}

#[derive(Deserialize)]
struct StartParams {
    t: Option<String>,
}

/// A plain page for a refusal with nowhere safe to send the browser.
fn dead_end(status: StatusCode) -> Response {
    let mut resp = (
        status,
        "This sign-in link is not valid. Start again from your sign-in page.",
    )
        .into_response();
    super::sso_handoff::no_leak(resp.headers_mut());
    resp
}

fn redirect(to: &str) -> Response {
    let mut resp = StatusCode::SEE_OTHER.into_response();
    if let Ok(v) = HeaderValue::from_str(to) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    super::sso_handoff::no_leak(resp.headers_mut());
    resp
}

fn append_cookie(resp: &mut Response, cookie: &str) {
    if let Ok(v) = HeaderValue::from_str(cookie) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
}

/// `scheme://authority` of an absolute URL.
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    Some(format!("{scheme}://{authority}"))
}

/// Where the hand-back goes: the host the sign-in began on when the
/// registry lists it for this org, or the apex when it began under the
/// org's path prefix; else the org's own link. Never the central `Host`,
/// never a host another tenant routes.
async fn hand_back_origin(
    registry: &Pool,
    org: &Org,
    start: &Start,
    apex: &LinkApex,
) -> Option<String> {
    let authority = start.begin.split_once("://")?.1;
    let host = crate::http::urls::normalize_host(authority)?;
    if let Ok(hosts) = super::org_host::list_for_org(registry, &org.slug).await {
        if hosts
            .iter()
            .any(|h| h.enabled && h.hostname.eq_ignore_ascii_case(&host))
        {
            return Some(start.begin.clone());
        }
    }
    let prefix = super::server::tenant_path_prefix(org.path_prefix.as_deref());
    if !prefix.is_empty()
        && crate::http::local_path::path_is_under(&start.login_path, prefix)
        && crate::http::urls::normalize_host(&apex.get()).is_some_and(|a| a == host)
    {
        return Some(start.begin.clone());
    }
    let link = super::server::tenant_link(org, "", Some(authority), apex).ok()?;
    origin_of(&link)
}

/// Back to the tenant's handoff with an error code.
fn bounce(origin: &str, start: &Start, why: Bounce) -> Response {
    redirect(&format!(
        "{origin}{}/sso/{}/handoff?sso_error={}",
        start.login_path,
        start.provider,
        why.code(start.purpose)
    ))
}

/// The org a token names, if active and still the same tenant.
async fn token_org(registry: &Pool, start: &Start) -> Result<Option<Org>, super::TenancyError> {
    Ok(super::active_org_by_id(registry, start.org)
        .await?
        .filter(|o| TenantSlug::of(o).is_some_and(|t| t.binds(&start.slug, start.org))))
}

/// Step 2: `GET <central>/sso/{slug}/start?t=` — on to the IdP.
async fn central_start(
    Path(slug): Path<String>,
    Query(q): Query<StartParams>,
    apex: Option<Extension<LinkApex>>,
    parts: Parts,
) -> Response {
    let apex = apex.map(|Extension(a)| a).unwrap_or_default();
    let Some(keys) = super::middleware::session_keys(&parts.extensions) else {
        return dead_end(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Ok(start) =
        SealedToken::<Start>::open(keys.session.key(), START_TAG, q.t.as_deref().unwrap_or(""))
    else {
        return dead_end(StatusCode::BAD_REQUEST);
    };
    if start.provider != slug {
        return dead_end(StatusCode::BAD_REQUEST);
    }
    let registry = keys.registry.clone();
    let org = match token_org(&registry, &start).await {
        Ok(Some(org)) => org,
        Ok(None) => return dead_end(StatusCode::FORBIDDEN),
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", error = %e, "central start: org lookup");
            return dead_end(StatusCode::SERVICE_UNAVAILABLE);
        }
    };
    let Some(origin) = hand_back_origin(&registry, &org, &start, &apex).await else {
        return dead_end(StatusCode::FORBIDDEN);
    };
    let scope = crate::auth::sso::policy::org_throttle_scope(&org);
    if let Err(refused) =
        crate::auth::sso::policy::throttle_check(&scope, &parts.extensions, &parts.headers).await
    {
        return refused;
    }
    // A member page offers shared rows only when the app opted in.
    if start.purpose == Purpose::Member && !start.shared {
        return bounce(&origin, &start, Bounce::Disabled);
    }
    let central = match sso_central_host() {
        Ok(Some(c)) if c.serves(&parts.headers, &parts.uri) => c,
        _ => return bounce(&origin, &start, Bounce::Config),
    };
    let found = crate::auth::sso::provider::resolve_row::<super::sso::SharedSsoProvider>(
        &registry,
        &slug,
        central.callback_uri(&slug),
    )
    .await;
    let resolved = match found {
        Ok(Some(p)) if p.id == start.row => p,
        Ok(_) => return bounce(&origin, &start, Bounce::Disabled),
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", "central start resolve: {e}");
            return bounce(&origin, &start, Bounce::Config);
        }
    };
    if uses_central(&registry, LinkSource::Shared, resolved.id).await != Ok(true) {
        return bounce(&origin, &start, Bounce::Config);
    }
    let provider = match build_provider_for(&resolved.sso, LinkSource::Shared).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", "central start build: {e}");
            return bounce(&origin, &start, Bounce::Config);
        }
    };
    let (authorize_url, flow) = provider.begin();
    let cookie_name = flow_cookie_name(&flow.state);
    let sealed = SealedToken::seal(
        keys.session.key(),
        CENTRAL_FLOW_TAG,
        &CentralFlow { flow, start },
    );
    let mut resp = redirect(&authorize_url);
    // One flow per browser: older starts' cookies go, so repeated starts
    // cannot grow the Cookie header until the host refuses it.
    for old in older_flow_cookies(&parts.headers, &cookie_name) {
        for c in FlowCookie::new(&old, "/", secure_cookies()).clear() {
            append_cookie(&mut resp, &c);
        }
    }
    append_cookie(
        &mut resp,
        &FlowCookie::new(&cookie_name, "/", secure_cookies()).set(&sealed, FLOW_TTL_SECS),
    );
    resp
}

/// The flow cookies the request carries other than `keep`, by bare name.
fn older_flow_cookies(headers: &axum::http::HeaderMap, keep: &str) -> Vec<String> {
    let mut out: Vec<String> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('=').map(|(n, _)| n))
        .map(|n| n.strip_prefix("__Host-").unwrap_or(n))
        .filter(|n| n.starts_with(FLOW_COOKIE_PREFIX) && *n != keep)
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    out
}

const FLOW_COOKIE_PREFIX: &str = "rustango_sso_c_";

/// Named by the flow, so a callback can only open its own start's cookie.
fn flow_cookie_name(state: &str) -> String {
    format!("{FLOW_COOKIE_PREFIX}{}", &sha256(state)[..16])
}

/// Step 3: `GET <central>/sso/{slug}/callback` — the one IdP callback.
async fn central_callback(
    Path(slug): Path<String>,
    Query(q): Query<CallbackParams>,
    apex: Option<Extension<LinkApex>>,
    parts: Parts,
) -> Response {
    let apex = apex.map(|Extension(a)| a).unwrap_or_default();
    let Some(keys) = super::middleware::session_keys(&parts.extensions) else {
        return dead_end(StatusCode::SERVICE_UNAVAILABLE);
    };
    let session = keys.session.clone();
    let registry = keys.registry.clone();
    let Some(state) = q.state.as_deref() else {
        return dead_end(StatusCode::BAD_REQUEST);
    };
    let spent = keys.spent();
    let cookie_name = flow_cookie_name(state);
    let cookie = FlowCookie::new(&cookie_name, "/", secure_cookies());
    let Some(Ok(cf)) = cookie
        .read(&parts.headers)
        .map(|v| SealedToken::<CentralFlow>::open(session.key(), CENTRAL_FLOW_TAG, v))
    else {
        return dead_end(StatusCode::BAD_REQUEST);
    };
    let CentralFlow { flow, start } = cf;
    if start.provider != slug {
        return dead_end(StatusCode::BAD_REQUEST);
    }
    let org = match token_org(&registry, &start).await {
        Ok(Some(org)) => org,
        Ok(None) => return dead_end(StatusCode::FORBIDDEN),
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", error = %e, "central callback: org lookup");
            return dead_end(StatusCode::SERVICE_UNAVAILABLE);
        }
    };
    let Some(origin) = hand_back_origin(&registry, &org, &start, &apex).await else {
        return dead_end(StatusCode::FORBIDDEN);
    };
    let finished = match q.code_and_state(&slug) {
        Ok(got) => {
            let scope = crate::auth::sso::policy::org_throttle_scope(&org);
            let door = super::sso::login_door(&org, start.purpose.signal_source(), &parts);
            let begun = crate::auth::sso::policy::throttle_begin(
                &scope,
                &door,
                &parts.extensions,
                &parts.headers,
            )
            .await;
            let throttled = match begun {
                Ok(attempt) => (attempt, door),
                // The flow cookie stays, so a throttled callback can be retried.
                Err(refused) => return refused,
            };
            finish_central(
                &org, &start, flow, got, &parts, &session, &registry, &spent, &slug, throttled,
            )
            .await
        }
        Err(NoCode::Denied) => Err(Bounce::Denied),
        Err(NoCode::Incomplete) => Err(Bounce::Expired),
    };
    let mut resp = match finished {
        Ok(mut fin) => {
            fin.aud.clone_from(&origin);
            let token = SealedToken::seal(session.key(), FINISH_TAG, &fin);
            redirect(&format!(
                "{origin}{}/sso/{slug}/handoff?t={token}",
                start.login_path
            ))
        }
        Err(why) => bounce(&origin, &start, why),
    };
    for c in cookie.clear() {
        append_cookie(&mut resp, &c);
    }
    resp
}

/// The sign-in itself, inside the tenant's schema scope.
#[allow(clippy::too_many_arguments)]
async fn finish_central(
    org: &Org,
    start: &Start,
    flow: OAuth2Flow,
    (code, state): (String, String),
    parts: &Parts,
    session: &SessionSecret,
    registry: &Pool,
    spent: &JtiBlacklist,
    slug: &str,
    (attempt, door): (LoginAttempt, LoginDoor),
) -> Result<Finish, Bounce> {
    // One callback per flow on every replica.
    let flow_exp = i64::try_from(flow.created_at).unwrap_or(0) + FLOW_TTL_SECS;
    spent
        .mark_used(&format!("{FLOW_JTI_PREFIX}{}", sha256(&state)), flow_exp)
        .await
        .map_err(|e| match e {
            HandoffError::AlreadyUsed => Bounce::Expired,
            _ => Bounce::Config,
        })?;
    let pool = match super::middleware::request_pool(&parts.extensions, org).await {
        Some(Ok(p)) => p,
        _ => return Err(Bounce::Config),
    };
    let seed = org_seed(org, &pool);
    crate::sql::schema_alias::request_scope(
        seed,
        admit_central(
            org, start, flow, &code, &state, parts, session, registry, &pool, slug, attempt, &door,
        ),
    )
    .await
}

/// The schema scope a request dispatched to `org` would run in.
fn org_seed(org: &Org, pool: &Pool) -> crate::sql::schema_alias::Seed {
    use crate::sql::schema_alias::Seed;
    if !crate::sql::schema_alias::schema_aliases_configured() {
        return Seed::NoTenant;
    }
    match org.own_schema() {
        Some(schema) => Seed::Schema(schema.to_owned()),
        None => Seed::Tenant(std::sync::Arc::new(tokio::sync::OnceCell::new_with(Some(
            pool.clone(),
        )))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn admit_central(
    org: &Org,
    start: &Start,
    flow: OAuth2Flow,
    code: &str,
    state: &str,
    parts: &Parts,
    session: &SessionSecret,
    registry: &Pool,
    pool: &Pool,
    slug: &str,
    attempt: LoginAttempt,
    door: &LoginDoor,
) -> Result<Finish, Bounce> {
    let central = match sso_central_host() {
        Ok(Some(c)) => c,
        _ => return Err(Bounce::Config),
    };
    // A tenant row with this slug now, or another shared row: refused.
    let found = super::sso::resolve_on_page(
        pool,
        Some(registry),
        slug,
        Some(&start.page),
        central.callback_uri(slug),
    )
    .await;
    let found = match found {
        Ok(Some(f)) if f.key.source() == LinkSource::Shared && f.resolved.id == start.row => f,
        Ok(_) => return Err(Bounce::Disabled),
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", "central callback resolve: {e}");
            return Err(Bounce::Config);
        }
    };
    let found = match start.purpose {
        Purpose::Member => found.for_member(),
        Purpose::TenantAdmin => found,
    };
    let provider = build_provider_for(&found.resolved.sso, LinkSource::Shared)
        .await
        .map_err(|e| {
            tracing::error!(target: "rustango::tenancy::sso", "central callback build: {e}");
            Bounce::Config
        })?;
    let (identity, attempt) = finish_handshake(&provider, &flow, code, state, attempt, door)
        .await
        .map_err(|e| {
            tracing::warn!(target: "rustango::tenancy::sso", "central handshake: {e}");
            Bounce::Handshake
        })?;
    let policy = match start.purpose {
        Purpose::Member => found
            .policy
            .clone()
            .default_signup(super::member_auth::default_signup(start.open_signup)),
        Purpose::TenantAdmin => found.policy.clone(),
    };
    let admitted = super::sso::admit_on(super::sso::AdmitOn {
        org,
        pool,
        surface: start.purpose.surface(),
        signal_source: start.purpose.signal_source(),
        slug,
        key: &found.key,
        policy: &policy,
        identity: &identity,
        parts,
    })
    .await;
    let admitted = match admitted {
        Ok(a) => a,
        Err(super::sso::NotAdmitted::Pending) => {
            attempt.prompted().await;
            return Err(Bounce::Pending);
        }
        Err(super::sso::NotAdmitted::Refused) => {
            attempt.failed().await;
            return Err(Bounce::Refused);
        }
        Err(super::sso::NotAdmitted::Failed) => return Err(Bounce::Config),
    };
    let user = match super::member_auth::admitted_user(pool, admitted.user_id).await {
        Ok(Some(u)) if u.active => u,
        Ok(_) => return Err(Bounce::Refused),
        Err(()) => return Err(Bounce::Config),
    };
    attempt.succeeded().await;
    let now = chrono::Utc::now().timestamp();
    Ok(Finish {
        org: start.org,
        slug: start.slug.clone(),
        provider: slug.to_owned(),
        row: start.row,
        uid: admitted.user_id,
        created: admitted.created,
        ttl: policy.session_ttl(start.ttl_cap, user.is_superuser),
        next: start.next.clone(),
        purpose: start.purpose,
        page: start.page.clone(),
        login_path: start.login_path.clone(),
        aud: String::new(),
        bind: start.bind.clone(),
        jti: random_id::<16>(),
        exp: now + HANDOFF_TTL_SECS,
        iat: crate::auth::signed_cookie::issued_at(user.sessions_revoked_at),
        pwf: PasswordFingerprint::of(session, &user.password_hash),
    })
}

/// What one tenant handoff route accepts: its own purpose, page and login path.
pub(crate) struct Expect<'a> {
    pub purpose: Purpose,
    pub page: &'a str,
    pub login_path: &'a str,
    pub slug: &'a str,
    pub tenant: &'a TenantSlug,
}

/// A checked hand-back.
pub(crate) struct Handed {
    pub user: User,
    pub created: bool,
    pub ttl: i64,
    pub next: Option<String>,
    pub row: i64,
}

/// Step 4: check a hand-back for this tenant, origin, page and browser,
/// spend it once, and reload the user.
///
/// # Errors
/// The [`HandoffError`] of the first check that fails.
pub(crate) async fn redeem_finish(
    parts: &Parts,
    token: &str,
    expect: &Expect<'_>,
    secret: &SessionSecret,
    spent: &JtiBlacklist,
    pool: &Pool,
) -> Result<Handed, HandoffError> {
    let fin: Finish = SealedToken::open(secret.key(), FINISH_TAG, token)
        .map_err(super::session::SessionError::from)?;
    if !expect.tenant.binds(&fin.slug, fin.org) {
        return Err(HandoffError::WrongTenant);
    }
    if fin.purpose != expect.purpose
        || fin.page != expect.page
        || fin.login_path != expect.login_path
        || fin.provider != expect.slug
    {
        return Err(HandoffError::WrongPage);
    }
    let here = super::member_auth::external_base(parts).ok_or(HandoffError::WrongTenant)?;
    if here != fin.aud {
        return Err(HandoffError::WrongTenant);
    }
    let sent = bind_cookie()
        .read(&parts.headers)
        .filter(|b| !b.is_empty())
        .ok_or(HandoffError::WrongBrowser)?;
    let sent = sha256(sent);
    if !crate::crypto::internal::constant_time_compare(sent.as_bytes(), fin.bind.as_bytes()) {
        return Err(HandoffError::WrongBrowser);
    }
    spent
        .mark_used(&format!("{FINISH_JTI_PREFIX}{}", fin.jti), fin.exp)
        .await?;
    let user = super::member_auth::find_tenant_user(pool, fin.uid)
        .await
        .map_err(|_| HandoffError::StoreUnavailable)?
        .filter(|u| {
            u.active
                && super::session::session_survives(
                    secret,
                    &fin.pwf,
                    fin.iat,
                    &u.password_hash,
                    u.password_changed_at,
                    u.sessions_revoked_at,
                )
        })
        .ok_or(HandoffError::UserGone)?;
    Ok(Handed {
        user,
        created: fin.created,
        ttl: fin.ttl,
        next: fin.next,
        row: fin.row,
    })
}

/// `Set-Cookie` values that remove the bind cookie.
pub(crate) fn clear_bind_cookie() -> Vec<String> {
    bind_cookie().clear()
}

/// The `?t=` and `?sso_error=` of a handoff request.
#[derive(Deserialize, Default)]
pub(crate) struct HandoffParams {
    pub t: Option<String>,
    pub sso_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every kind's tag is its own: a token of one never opens as another.
    #[test]
    fn each_kind_opens_only_as_itself() {
        let secret = SessionSecret::from_bytes(b"a-test-secret-thirty-two-bytes-x".to_vec());
        let start = Start {
            org: 1,
            slug: "acme".into(),
            provider: "corp".into(),
            row: 3,
            purpose: Purpose::Member,
            page: "member".into(),
            login_path: "/auth".into(),
            open_signup: false,
            shared: true,
            ttl_cap: 60,
            next: None,
            begin: "https://acme.example.com".into(),
            bind: String::new(),
            exp: chrono::Utc::now().timestamp() + 60,
        };
        let tags = [START_TAG, CENTRAL_FLOW_TAG, FINISH_TAG];
        for (i, tag) in tags.iter().enumerate() {
            let sealed = SealedToken::seal(secret.key(), tag, &start);
            for (j, other) in tags.iter().enumerate() {
                let opened = SealedToken::<Start>::open(secret.key(), other, &sealed);
                assert_eq!(opened.is_ok(), i == j, "tag {i} opened as {j}");
            }
            let imp = super::super::impersonation_handoff::decode(
                &secret,
                &TenantSlug::new(1, "acme"),
                &sealed,
            );
            assert_eq!(imp.unwrap_err(), HandoffError::BadSignature);
        }
    }

    /// Boot refuses a central host on the apex, and plain cookies outside dev.
    #[test]
    fn boot_refuses_the_apex_and_plain_cookies() {
        let c = CentralHost::parse("sso.example.com").unwrap();
        assert!(check_boot_with(None, "example.com", false).is_ok());
        assert!(check_boot_with(Some(&c), "example.com", true).is_ok());
        assert!(check_boot_with(Some(&c), "sso.example.com.", true).is_err());
        assert!(check_boot_with(Some(&c), "example.com", false).is_err());
    }

    /// The central host is a bare host, and only its own `Host` matches.
    #[test]
    fn the_central_host_parses_and_matches() {
        let c = CentralHost::parse("SSO.Example.com:8443").unwrap();
        assert_eq!(c.host(), "sso.example.com");
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            header::HOST,
            HeaderValue::from_static("sso.example.com:8443"),
        );
        assert!(c.serves(&h, &axum::http::Uri::from_static("/")));
        h.insert(header::HOST, HeaderValue::from_static("acme.example.com"));
        assert!(!c.serves(&h, &axum::http::Uri::from_static("/")));
        for bad in ["https://sso.example.com", "sso.example.com/x", "", "a b"] {
            assert!(CentralHost::parse(bad).is_none(), "{bad}");
        }
    }
}
