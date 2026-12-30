//! Bare-admin SSO login wiring, behind the `admin-sso` feature.
//!
//! The reusable SSO core (types, `build_provider`, `verified_email`,
//! `SSO_FLOW_COOKIE`) lives in [`crate::auth::sso`]. This module only wires
//! it to the bare admin: it builds a
//! [`ResolvedSso`](crate::auth::sso::ResolvedSso) from an
//! [`SsoProvider`](crate::auth::sso::SsoProvider) row, runs the handshake,
//! signs in the [`AdminUser`] linked to the IdP subject, and mints the
//! admin session cookie.
//!
//! SSO never creates an admin account or links one by email: an admin
//! adds the [`SsoLink`](crate::auth::sso::SsoLink) row. The refusal log names the subject.
//!
//! The re-export below keeps the older `crate::admin::sso::…` paths
//! working for callers such as `crate::tenancy::sso`.

pub use crate::auth::sso::*;

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue},
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Router,
};

use super::session;
use super::urls::AppState;
use super::user::AdminUser;
use crate::auth::sso::link::{signal_refused, Account, AccountLookup, EmailLookup};
use crate::orm::signals::auth::{
    meta_from_parts, send_user_logged_in, AuthFailureReason, AuthRequestMeta, UserLoggedInContext,
};

/// The auth-signal `source` for a bare-admin SSO sign-in.
const SIGNAL_SOURCE: &str = "admin_sso";

/// Query params on the IdP callback (`?code=…&state=…` or `?error=…`).
#[derive(serde::Deserialize)]
struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// SSO start params: where to land after sign-in, sealed into the flow.
#[derive(serde::Deserialize, Default)]
struct BeginParams {
    next: Option<String>,
}

/// Routes for the bare-admin SSO flow, mounted next to `/login`.
/// `GET /login/sso/{slug}` starts the handshake for one configured
/// [`SsoProvider`](super::sso_provider::SsoProvider), and
/// `.../callback` completes it.
pub(crate) fn sso_router(state: AppState) -> Router {
    let router = Router::new()
        .route("/login/sso/{slug}", get(sso_begin))
        .route("/login/sso/{slug}/callback", get(sso_callback));
    // Outside `/login/sso/`, so no provider slug is shadowed.
    #[cfg(feature = "totp")]
    let router = router.route(
        "/login/sso-totp",
        axum::routing::post(second_factor::submit),
    );
    router.with_state(state)
}

fn login_path(state: &AppState) -> String {
    let p = &state.config.admin_prefix;
    if p.is_empty() {
        "/login".to_owned()
    } else {
        format!("{p}/login")
    }
}

/// Per-provider callback URL, `{origin}{login_path}/sso/{slug}/callback`, on
/// [`external_origin`](crate::middleware::real_ip::external_origin).
/// `None` for a host the admin's allowed hosts do not list.
fn derive_bare_redirect(
    headers: &HeaderMap,
    extensions: &axum::http::Extensions,
    uri: &axum::http::Uri,
    state: &AppState,
    slug: &str,
) -> Option<String> {
    redirect_for(
        headers,
        extensions,
        uri,
        &login_path(state),
        state.config.allowed_hosts.as_ref(),
        slug,
    )
}

fn redirect_for(
    headers: &HeaderMap,
    extensions: &axum::http::Extensions,
    uri: &axum::http::Uri,
    login_path: &str,
    allowed: Option<&crate::middleware::host_validation::AllowedHostsLayer>,
    slug: &str,
) -> Option<String> {
    let origin = crate::middleware::real_ip::external_origin(headers, extensions, uri)?;
    let host = origin.host;
    if allowed.is_some_and(|a| !a.permits(&host.to_string())) {
        tracing::warn!(target: "rustango::admin::sso", %host, "SSO refused: the Host is not an allowed host");
        return None;
    }
    Some(format!("{origin}{login_path}/sso/{slug}/callback"))
}

/// Redirect back to the login page with a generic `?sso_error=` marker.
/// Details are logged, never shown to the user.
fn login_error(state: &AppState, code: &str) -> Response {
    Redirect::to(&format!("{}?sso_error={code}", login_path(state))).into_response()
}

// GET /login/sso/{slug}: start the handshake for one provider.
async fn sso_begin(
    State(state): State<AppState>,
    crate::http::Path(slug): crate::http::Path<String>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    uri: axum::http::Uri,
) -> Response {
    let Some(secret) = state.config.session_secret.as_ref() else {
        return login_error(&state, "disabled");
    };
    let scope = sso_scope(&state);
    if let Err(refused) =
        crate::auth::sso::policy::throttle_check(&scope, &extensions, &headers).await
    {
        return refused;
    }
    let Some(redirect_uri) = derive_bare_redirect(&headers, &extensions, &uri, &state, &slug)
    else {
        return login_error(&state, "config");
    };
    let cfg = match super::sso_provider::resolve_by_slug(&state.pool, &slug, redirect_uri).await {
        // Only a row offered on the bare admin login.
        Ok(Some(c)) if c.pages.serves(crate::auth::sso::policy::LoginPage::ADMIN) => c,
        Ok(_) => return login_error(&state, "disabled"),
        Err(e) => {
            tracing::error!(target: "rustango::admin::sso", "begin resolve: {e}");
            return login_error(&state, "config");
        }
    };
    let provider = match build_provider(&cfg.sso).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(target: "rustango::admin::sso", "begin: {e}");
            return login_error(&state, "config");
        }
    };
    let (url, mut flow) = provider.begin();
    let params: BeginParams =
        serde_urlencoded::from_str(uri.query().unwrap_or("")).unwrap_or_default();
    flow.next = super::login_view::admin_next(&state, params.next.as_deref());
    let sealed = seal_flow(
        &flow,
        FlowScope::new(FlowPurpose::Admin, "", &slug),
        secret.key(),
    );
    let cookie = flow_cookie(&state).set(&sealed, 600);
    let mut resp = Redirect::to(&url).into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

// GET /login/sso/{slug}/callback: finish the handshake, link the
// account, mint the session.
async fn sso_callback(
    State(state): State<AppState>,
    crate::http::Path(slug): crate::http::Path<String>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    uri: axum::http::Uri,
    Query(params): Query<CallbackParams>,
) -> Response {
    let Some(secret) = state.config.session_secret.as_ref() else {
        return login_error(&state, "disabled");
    };
    if params.error.is_some() {
        return login_error(&state, "denied");
    }
    let (Some(code), Some(cb_state)) = (params.code, params.state) else {
        return login_error(&state, "callback");
    };
    // Recover + verify the sealed flow from its cookie.
    let Some(sealed) = flow_cookie(&state).read(&headers) else {
        return login_error(&state, "expired");
    };
    let flow = match open_flow(
        sealed,
        FlowScope::new(FlowPurpose::Admin, "", &slug),
        secret.key(),
    ) {
        Ok(f) => f,
        Err(_) => return login_error(&state, "expired"),
    };
    let scope = sso_scope(&state);
    let path = format!("/login/sso/{slug}");
    let door = login_door(&state, meta_from_parts(&extensions, &headers, Some(&path)));
    let attempt = match crate::auth::sso::policy::throttle_begin(
        &scope,
        &door,
        &extensions,
        &headers,
    )
    .await
    {
        Ok(a) => a,
        Err(refused) => return refused,
    };
    // Claimed only past the throttle, so a throttled callback can be retried.
    if !crate::auth::sso::claim_flow(&flow) {
        return login_error(&state, "expired");
    }
    let Some(redirect_uri) = derive_bare_redirect(&headers, &extensions, &uri, &state, &slug)
    else {
        return login_error(&state, "config");
    };
    let cfg = match super::sso_provider::resolve_by_slug(&state.pool, &slug, redirect_uri).await {
        // Only a row offered on the bare admin login.
        Ok(Some(c)) if c.pages.serves(crate::auth::sso::policy::LoginPage::ADMIN) => c,
        Ok(_) => return login_error(&state, "disabled"),
        Err(e) => {
            tracing::error!(target: "rustango::admin::sso", "callback resolve: {e}");
            return login_error(&state, "config");
        }
    };
    let provider = match build_provider(&cfg.sso).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(target: "rustango::admin::sso", "callback build: {e}");
            return login_error(&state, "config");
        }
    };
    let identity = match provider.complete(&flow, &code, &cb_state).await {
        Ok((u, tokens)) => {
            crate::auth::sso::policy::Identity::from_handshake(&provider, u, &tokens, &flow).await
        }
        Err(e) => {
            tracing::warn!(target: "rustango::admin::sso", "handshake: {e}");
            attempt.failed().await;
            door.handshake_failed(&e).await;
            return login_error(&state, "handshake");
        }
    };
    let normalized = &identity.profile;
    // Sign in by (provider, sub) link only: every admin account is staff,
    // so a verified email never creates a link here.
    let key = cfg.key(LinkSource::Admin);
    let accounts = AdminAccounts(&state.pool);
    let meta = || meta_from_parts(&extensions, &headers, Some(&path));
    let policy = crate::auth::sso::policy::EffectivePolicy::new(cfg.policy.clone(), false)
        .with_lifecycle(cfg.lifecycle.clone());
    let request = crate::auth::sso::policy::AdmitRequest::new(
        &state.pool,
        crate::auth::sso::policy::Surface::BareAdmin,
        &key,
        &policy,
        &identity,
    )
    .provider(&slug);
    #[cfg(feature = "tenancy")]
    let tenant = state
        .config
        .org
        .as_ref()
        .and_then(crate::core::tenant::TenantSlug::of);
    #[cfg(feature = "tenancy")]
    let request = match &tenant {
        Some(t) => request.tenant(t),
        None => request,
    };
    let uid = match crate::auth::sso::policy::admit(request, &accounts).await {
        Ok(a) => a.user_id,
        Err(crate::auth::sso::policy::Denied::Refused(r)) => {
            let ctx = crate::auth::sso::policy::RefusalContext {
                pool: &state.pool,
                surface: crate::auth::sso::policy::Surface::BareAdmin,
                signal_source: SIGNAL_SOURCE,
                provider: &slug,
                key: &key,
                identity: &identity,
                tenant: state.config.tenant.clone(),
                extensions: &extensions,
                headers: &headers,
                path: &path,
            };
            crate::auth::sso::policy::refuse(&ctx, &r).await;
            attempt.failed().await;
            return login_error(&state, "nouser");
        }
        Err(e) => {
            tracing::error!(target: "rustango::admin::sso", slug, "sso sign-in failed: {e}");
            return login_error(&state, "nouser");
        }
    };
    let user = match accounts.user(uid).await {
        Ok(Some(user)) => user,
        Ok(None) => return login_error(&state, "nouser"),
        Err(e) => {
            return crate::http::api_errors::ApiError::page_outage(
                "admin SSO: reading the user",
                &e,
            )
        }
    };
    if !user.active {
        signal_refused(
            SIGNAL_SOURCE,
            normalized,
            AuthFailureReason::Inactive,
            meta(),
            state.config.tenant.clone(),
        )
        .await;
        return login_error(&state, "nouser");
    }
    attempt.succeeded().await;
    // Chosen now: the TOTP step no longer has the identity, so it carries the landing.
    let next = match flow.next.clone() {
        Some(n) => Some(n),
        None => {
            let scoped = policy.scope(&identity);
            super::login_view::admin_rule_landing(&state, Some(&scoped)).await
        }
    };
    let ttl = policy.session_ttl(session::DEFAULT_TTL_SECS, user.is_superuser);
    // A confirmed device owes its code first, as on the password login.
    #[cfg(feature = "totp")]
    match super::totp_store::confirmed_secret_checked(&state.pool, uid).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            return second_factor::prompt(&state, &extensions, &headers, secret, &user, ttl, next)
                .await;
        }
        Err(e) => {
            // Fail closed: an unreadable device is not "no second factor".
            tracing::error!(target: "rustango::admin::sso", user_id = uid, error = %e, "cannot read the TOTP device");
            return login_error(&state, "config");
        }
    }
    mint_session(&state, secret, &user, meta(), ttl, next.as_deref()).await
}

/// Mint the normal admin session, bound to the user's stored password
/// hash, exactly as a successful password login does.
async fn mint_session(
    state: &AppState,
    secret: &session::AdminSessionSecret,
    user: &AdminUser,
    request: AuthRequestMeta,
    ttl_secs: i64,
    next: Option<&str>,
) -> Response {
    let Ok(uid) = user.id.require() else {
        tracing::error!(target: "rustango::admin::sso", "signed-in user has no id");
        return login_error(state, "config");
    };
    // After the IdP and the code, as on the password login: no access, no cookie.
    if super::login_view::sign_in_access(state, uid, user.is_superuser)
        .await
        .is_err()
    {
        signal_refused_user(&user.username, request, state).await;
        let mut resp = login_error(state, "noaccess");
        clear_flow(&mut resp, state);
        return resp;
    }
    let auth_hash =
        crate::auth::signed_cookie::PasswordFingerprint::of(secret, &user.password_hash);
    let cookie_value = session::encode_for(
        secret,
        session::CookieUser::new(uid, user.username.clone(), user.is_superuser),
        &auth_hash,
        user.sessions_revoked_at,
        ttl_secs,
        state.config.idle,
    );
    let redirect_to = super::login_view::admin_landing(state, next);
    let mut resp = Redirect::to(&redirect_to).into_response();
    if let Some(v) = session::set_cookie(&cookie_value, state.config.secure_cookies()) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    clear_flow(&mut resp, state);
    send_user_logged_in(UserLoggedInContext {
        source: SIGNAL_SOURCE,
        user_id: uid,
        username: user.username.clone(),
        is_superuser: user.is_superuser,
        request,
        tenant: state.config.tenant.clone(),
    })
    .await;
    resp
}

/// The door of every SSO sign-in to the bare admin.
fn login_door(
    state: &AppState,
    request: AuthRequestMeta,
) -> crate::auth::login_throttle::LoginDoor {
    crate::auth::login_throttle::LoginDoor {
        source: SIGNAL_SOURCE,
        request,
        tenant: state.config.tenant.clone(),
    }
}

/// `user_login_failed` for a signed-in account the access rule refused.
async fn signal_refused_user(username: &str, request: AuthRequestMeta, state: &AppState) {
    let reason = crate::orm::signals::auth::AuthFailureReason::NoAccess;
    login_door(state, request).failed(username, reason).await;
}

/// The bare admin's flow cookie: at `/`, so `__Host-` over HTTPS.
fn flow_cookie(state: &AppState) -> crate::auth::sso::FlowCookie<'static> {
    crate::auth::sso::FlowCookie::new(SSO_FLOW_COOKIE, "/", state.config.secure_cookies())
}

/// Expire the flow cookie.
fn clear_flow(resp: &mut Response, state: &AppState) {
    for c in flow_cookie(state).clear() {
        if let Ok(v) = HeaderValue::from_str(&c) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
}

/// Expire the transient cookie `name`.
#[cfg(feature = "totp")]
fn clear_cookie(resp: &mut Response, name: &str) {
    if let Ok(v) = HeaderValue::from_str(&format!("{name}=; Path=/; HttpOnly; Max-Age=0")) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
}

/// The TOTP step after an SSO sign-in. The IdP proved who the
/// user is; a signed, short-lived cookie carries that to the code form.
#[cfg(feature = "totp")]
mod second_factor {
    use super::*;
    use crate::auth::signed_cookie::PendingSecondFactor as Pending;

    const PENDING_COOKIE: &str = "rustango_admin_sso_totp";
    /// Domain tag: a pending cookie is never a valid MAC of a session.
    const TAG: &[u8] = b"rustango-admin-sso-totp-v1";
    const TTL_SECS: i64 = Pending::TTL_SECS;

    fn seal(secret: &session::AdminSessionSecret, p: &Pending) -> String {
        p.seal(secret, TAG)
    }

    fn open(secret: &session::AdminSessionSecret, value: &str) -> Option<Pending> {
        Pending::open(secret, TAG, value)
    }

    /// Ask for the code: the TOTP-only login form plus the pending cookie.
    pub(super) async fn prompt(
        state: &AppState,
        extensions: &axum::http::Extensions,
        headers: &HeaderMap,
        secret: &session::AdminSessionSecret,
        user: &AdminUser,
        session_ttl: i64,
        next: Option<String>,
    ) -> Response {
        let Ok(uid) = user.id.require() else {
            tracing::error!(target: "rustango::admin::sso", "signed-in user has no id");
            return login_error(state, "config");
        };
        let mut pending = Pending::new(secret, uid, &user.password_hash);
        // Signed with the rest, so the code step keeps the provider's lifetime.
        pending.session_ttl = Some(session_ttl);
        pending.next = next;
        let secure = if state.config.secure_cookies() {
            "; Secure"
        } else {
            ""
        };
        let cookie = format!(
            "{PENDING_COOKIE}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={TTL_SECS}{secure}",
            seal(secret, &pending),
        );
        let mut resp =
            crate::admin::login_view::sso_totp_response(state, extensions, headers, None).await;
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
        clear_flow(&mut resp, state);
        resp
    }

    #[derive(serde::Deserialize)]
    pub(super) struct CodeInput {
        #[serde(rename = "_csrf", default)]
        csrf_token: Option<String>,
        #[serde(default)]
        totp_code: Option<String>,
    }

    // POST /login/sso-totp: redeem the code, then mint the session.
    pub(super) async fn submit(
        State(state): State<AppState>,
        ip: crate::auth::login_throttle::ClientIp,
        uri: axum::http::Uri,
        extensions: axum::http::Extensions,
        headers: HeaderMap,
        crate::http::Form(form): crate::http::Form<CodeInput>,
    ) -> Response {
        use crate::auth::login_throttle::LoginScope;
        let Some(secret) = state.config.session_secret.as_ref() else {
            return login_error(&state, "disabled");
        };
        if !crate::forms::csrf::verify_form_token_under_layer(
            (&uri, &headers),
            &extensions,
            form.csrf_token.as_deref(),
        ) {
            return crate::admin::login_view::sso_totp_response(
                &state,
                &extensions,
                &headers,
                Some("Your session expired or the form was invalid. Please try again."),
            )
            .await;
        }
        let Some(pending) = crate::http::cookies::cookie_from_headers(&headers, PENDING_COOKIE)
            .and_then(|v| open(secret, v))
        else {
            return login_error(&state, "expired");
        };
        let user = match AdminAccounts(&state.pool).user(pending.uid).await {
            Ok(Some(user)) => user,
            Ok(None) => return login_error(&state, "nouser"),
            Err(e) => {
                return crate::http::api_errors::ApiError::page_outage(
                    "admin SSO: reading the user",
                    &e,
                )
            }
        };
        if !user.active || !pending.pwf.matches(secret, &user.password_hash) {
            return login_error(&state, "expired");
        }
        // Same lock and limits as the password login's code check.
        let meta = meta_from_parts(&extensions, &headers, Some("/login/sso-totp"));
        let door = super::login_door(&state, meta);
        let attempt = match door.begin(&LoginScope::Admin, &ip, &user.username).await {
            Ok(a) => a,
            Err(refused) => return refused,
        };
        let device = match super::super::totp_store::confirmed_secret_checked(
            &state.pool,
            pending.uid,
        )
        .await
        {
            Ok(Some(device)) => device,
            Ok(None) => {
                attempt.prompted().await;
                return login_error(&state, "expired");
            }
            Err(e) => {
                attempt.prompted().await;
                return crate::http::api_errors::ApiError::page_outage(
                    "admin SSO: reading the TOTP device",
                    &e,
                );
            }
        };
        let code = form.totp_code.as_deref().unwrap_or("").trim();
        let redeem = super::super::totp_store::redeem_code(&state.pool, pending.uid, &device, code);
        let (attempt, accepted) = match attempt.check_code(code, redeem).await {
            Ok(checked) => checked,
            Err(e) => {
                return crate::http::api_errors::ApiError::page_outage(
                    "admin SSO: redeeming a code",
                    &e,
                )
            }
        };
        if !accepted {
            if code.is_empty() {
                attempt.prompted().await;
            } else {
                attempt.failed().await;
                let source = crate::orm::audit::AuditSource::User {
                    id: pending.uid.to_string(),
                };
                crate::admin::login_view::account_audit_as(
                    &state,
                    pending.uid,
                    source,
                    "totp_failed",
                )
                .await;
                let reason = crate::orm::signals::auth::AuthFailureReason::InvalidCredentials;
                door.failed(&user.username, reason).await;
            }
            return crate::admin::login_view::sso_totp_response(
                &state,
                &extensions,
                &headers,
                Some("Enter the 6-digit code from your authenticator app."),
            )
            .await;
        }
        attempt.succeeded().await;
        let meta = door.request;
        let ttl = pending.session_ttl.map_or(session::DEFAULT_TTL_SECS, |t| {
            t.min(session::DEFAULT_TTL_SECS)
        });
        let mut resp =
            mint_session(&state, secret, &user, meta, ttl, pending.next.as_deref()).await;
        clear_cookie(&mut resp, PENDING_COOKIE);
        resp
    }
}

/// The bare admin's accounts. Every one is staff, so none links by email.
struct AdminAccounts<'a>(&'a crate::sql::Pool);

impl AdminAccounts<'_> {
    /// The admin user with this id; a driver error is an error, not "missing".
    async fn user(&self, id: i64) -> Result<Option<AdminUser>, String> {
        use crate::sql::FetcherPool as _;
        Ok(AdminUser::objects()
            .filter("id", id)
            .fetch(self.0)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .next())
    }
}

fn admin_account(u: &AdminUser) -> Option<Account> {
    let a = Account::new(u.id.get().copied()?, true, u.active)
        .with_superuser(u.is_superuser)
        .with_created_at(u.created_at);
    Some(match u.joined() {
        Some(at) => a.with_joined_at(at),
        None => a,
    })
}

impl AccountLookup for AdminAccounts<'_> {
    async fn by_id(&self, id: i64) -> Result<Option<Account>, String> {
        Ok(self.user(id).await?.as_ref().and_then(admin_account))
    }

    async fn by_email(&self, email: &str) -> Result<EmailLookup, String> {
        use crate::sql::FetcherPool as _;
        let rows = AdminUser::objects()
            .filter("email__iexact", email.to_owned())
            .fetch(self.0)
            .await
            .map_err(|e| e.to_string())?;
        Ok(
            match EmailLookup::pick(&rows, email, |u| u.email.as_deref()) {
                Ok(Some(u)) => admin_account(u).map_or(EmailLookup::Missing, EmailLookup::Found),
                Ok(None) => EmailLookup::Missing,
                Err(()) => EmailLookup::Collides,
            },
        )
    }
}

#[cfg(test)]
mod redirect_tests {
    /// The redirect URI uses only a Host the allowed hosts list.
    #[test]
    fn the_redirect_uri_needs_an_allowed_host() {
        let headers = |host: &str| {
            let mut h = axum::http::HeaderMap::new();
            h.insert(axum::http::header::HOST, host.parse().unwrap());
            h
        };
        let ext = axum::http::Extensions::new();
        let allowed =
            crate::middleware::host_validation::AllowedHostsLayer::new(["admin.example.com"]);
        let uri = axum::http::Uri::from_static("/login/sso/g");
        let go = |host: &str, a| super::redirect_for(&headers(host), &ext, &uri, "/login", a, "g");
        assert_eq!(
            go("admin.example.com:8443", Some(&allowed)).as_deref(),
            Some("https://admin.example.com:8443/login/sso/g/callback")
        );
        assert_eq!(go("evil.example", Some(&allowed)), None);
        // No list: any plain host, as before.
        assert!(go("evil.example", None).is_some());
        // Local work has no TLS.
        assert_eq!(
            go("localhost:8000", None).as_deref(),
            Some("http://localhost:8000/login/sso/g/callback")
        );
        // The public host is the one checked, not the proxy's own.
        let mut behind = headers("app-internal");
        behind.insert("x-forwarded-host", "admin.example.com".parse().unwrap());
        let mut trusted = axum::http::Extensions::new();
        trusted.insert(crate::middleware::real_ip::TrustedRealIp(
            [10, 0, 0, 2].into(),
        ));
        assert_eq!(
            super::redirect_for(&behind, &trusted, &uri, "/login", Some(&allowed), "g").as_deref(),
            Some("https://admin.example.com/login/sso/g/callback")
        );
    }
}

#[cfg(all(test, feature = "testkit"))]
mod tests {
    use super::AdminUser;

    /// The admin account carries its creation and insert times, so stale links are noticed.
    #[test]
    fn admin_account_carries_created_at_and_joined_at() {
        let at = chrono::Utc::now() - chrono::TimeDelta::days(3);
        let joined = at - chrono::TimeDelta::days(1);
        let u = AdminUser {
            id: crate::sql::Auto::Set(7),
            created_at: at,
            ..crate::testkit::admin_user()
        }
        .with_joined_at(joined);
        let a = super::admin_account(&u).unwrap();
        assert_eq!((a.created_at, a.joined_at), (Some(at), Some(joined)));
    }
}

/// This admin's SSO throttle scope: its tenant by org id, else its slug, else the bare admin.
fn sso_scope(state: &AppState) -> crate::auth::login_throttle::LoginScope {
    #[cfg(feature = "tenancy")]
    if let Some(org) = &state.config.org {
        return crate::auth::sso::policy::org_throttle_scope(org);
    }
    crate::auth::sso::policy::throttle_scope(state.config.tenant.as_deref())
}
