//! The tenant console's second factor: the code step after a password or
//! SSO sign-in, and the page where a user sets up or turns off a device.
//!
//! An enrolled user gets only a short-lived pending cookie, sealed under a
//! tag bound to the org id and slug, so it never opens on another tenant or
//! as a session. The code POST re-reads everything a mint checks.

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse as _, Redirect, Response};
use cookie::time::Duration as CookieDuration;
use cookie::{Cookie, SameSite};
use tera::{Context, Tera};
use tracing::warn;

use super::auth::User;
use super::console_access::{ConsoleAccess, ConsoleRefused, ConsoleSignIn, Via};
use super::operator_console::flash;
use super::routes::RouteConfig;
use super::session::SessionSecret;
use super::user_totp::{self, Owner};
use crate::auth::login_throttle::{CodeStep, LoginAttempt, LoginScope};
use crate::auth::signed_cookie::PendingSecondFactor;
use crate::auth::totp::TotpSecret;
use crate::core::tenant::{Org, TenantSlug};
use crate::crypto::sealed::{Expiring, SealedToken};
use crate::sql::Pool;

const PENDING_COOKIE: &str = "rustango_tenant_totp";
const LOG: &str = "rustango::tenancy::totp";

/// What the code step and the account page need from the request's tenant.
pub(super) struct Page<'a> {
    pub(super) org: &'a Org,
    pub(super) tenant: TenantSlug,
    pub(super) secret: &'a SessionSecret,
    pub(super) tera: &'a Tera,
    pub(super) rule: ConsoleAccess,
    /// The tenant's pool, never the registry.
    pub(super) pool: &'a Pool,
    pub(super) registry: &'a Pool,
    pub(super) routes: &'a RouteConfig,
    pub(super) cookie_path: &'a str,
    /// The brand and route keys every tenant auth page renders.
    pub(super) ctx: Context,
}

/// The sealed state between the first factor and the code.
#[derive(serde::Serialize, serde::Deserialize)]
struct Pending {
    #[serde(flatten)]
    factor: PendingSecondFactor,
    /// Checked against `sessions_revoked_at`, which an SSO user's
    /// unchanging password hash cannot stand in for.
    iat: i64,
    via: Via,
}

impl Expiring for Pending {
    fn is_expired_at(&self, now: i64) -> bool {
        self.factor.is_expired_at(now)
    }
}

/// The tag binds a pending cookie to one org and slug.
fn tag(tenant: &TenantSlug) -> Vec<u8> {
    format!("rustango-tenant-totp-v1:{}:{}", tenant.org_id, tenant.slug).into_bytes()
}

fn seal(secret: &SessionSecret, tenant: &TenantSlug, p: &Pending) -> String {
    SealedToken::seal(secret.key(), &tag(tenant), p)
}

fn open(secret: &SessionSecret, tenant: &TenantSlug, value: &str) -> Option<Pending> {
    SealedToken::open(secret.key(), &tag(tenant), value).ok()
}

/// `{login_url}/totp`: the code form and its POST.
pub(super) fn code_url(routes: &RouteConfig) -> String {
    format!("{}/totp", routes.login_url)
}

fn pending_cookie(cookie_path: &str, value: &str, max_age: i64) -> HeaderValue {
    let cookie = Cookie::build((PENDING_COOKIE, value.to_owned()))
        .path(cookie_path.to_owned())
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(crate::auth::signed_cookie::secure_cookies())
        .max_age(CookieDuration::seconds(max_age))
        .build();
    HeaderValue::from_str(&cookie.to_string()).expect("cookie is ascii")
}

fn clear_pending(mut resp: Response, cookie_path: &str) -> Response {
    resp.headers_mut()
        .append(header::SET_COOKIE, pending_cookie(cookie_path, "", 0));
    resp
}

/// The sign-in owes a code: the pending cookie and a redirect to the form,
/// or `None` when the user has no confirmed device.
pub(super) async fn prompt(
    s: &ConsoleSignIn<'_>,
) -> Result<Option<Response>, crate::sql::ExecError> {
    let uid = s.user.id.require()?;
    if user_totp::owed(s.pool, Owner::new(s.tenant, uid))
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let mut factor = PendingSecondFactor::new(s.secret, uid, &s.user.password_hash);
    factor.session_ttl = Some(s.ttl_secs);
    factor.next = Some(s.landing.clone());
    let pending = Pending {
        factor,
        iat: crate::auth::signed_cookie::issued_at(s.user.sessions_revoked_at),
        via: s.via.clone(),
    };
    let mut resp = Redirect::to(&code_url(s.routes)).into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        pending_cookie(
            s.cookie_path,
            &seal(s.secret, s.tenant, &pending),
            PendingSecondFactor::TTL_SECS,
        ),
    );
    Ok(Some(resp))
}

/// Back to the password form: the pending step is gone or no longer holds.
fn restart(p: &Page<'_>) -> Response {
    clear_pending(
        flash::signed_redirect(
            p.secret,
            &p.routes.login_url,
            flash::Flash::Error("Your sign-in expired. Please sign in again."),
        ),
        p.cookie_path,
    )
}

fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "login temporarily unavailable",
    )
        .into_response()
}

async fn user_by_id(pool: &Pool, id: i64) -> Result<Option<User>, crate::sql::ExecError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    Ok(User::objects()
        .where_(User::id.eq(id))
        .fetch(pool)
        .await?
        .into_iter()
        .next())
}

/// The user behind a valid pending cookie, if every check a mint makes
/// still holds: active, same password, no logout or device reset since,
/// and (for a password) the tenant's SSO rules still allow one.
async fn pending_user(p: &Page<'_>, parts: &Parts) -> Option<(Pending, User)> {
    let pending = crate::http::cookies::cookie_from_headers(&parts.headers, PENDING_COOKIE)
        .and_then(|v| open(p.secret, &p.tenant, v))?;
    let user = user_by_id(p.pool, pending.factor.uid)
        .await
        .ok()
        .flatten()?;
    let holds = user.active
        && super::session::session_survives(
            p.secret,
            &pending.factor.pwf,
            pending.iat,
            &user.password_hash,
            user.password_changed_at,
            user.sessions_revoked_at,
        );
    if !holds {
        return None;
    }
    if matches!(pending.via, Via::Password)
        && !super::auth::password_login_allowed(p.pool, Some(p.registry), &user).await
    {
        return None;
    }
    Some((pending, user))
}

fn render(p: &Page<'_>, template: &str, ctx: &Context) -> Response {
    let mut resp = match p.tera.render(template, ctx) {
        Ok(html) => axum::response::Html(html).into_response(),
        Err(e) => {
            tracing::error!(target: LOG, slug = %p.org.slug, error = %e, "{template} render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "page unavailable").into_response()
        }
    };
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    resp
}

#[derive(serde::Deserialize)]
struct CodeForm {
    #[serde(default)]
    totp_code: Option<String>,
    #[serde(default, rename = "_csrf")]
    csrf: Option<String>,
}

async fn read_form(body: Body) -> Option<CodeForm> {
    let bytes = http_body_util::BodyExt::collect(body)
        .await
        .ok()?
        .to_bytes();
    serde_urlencoded::from_bytes(&bytes).ok()
}

/// `GET/POST {login_url}/totp`.
pub(super) async fn code_step(mut p: Page<'_>, parts: &Parts, body: Body) -> Response {
    match parts.method {
        Method::GET => {
            let Some(_) = pending_user(&p, parts).await else {
                return restart(&p);
            };
            let url = code_url(p.routes);
            let error = parts
                .uri
                .query()
                .and_then(|q| flash::read(p.secret, &url, q).error);
            let set_cookie = super::admin::seed_csrf(&mut p.ctx, &parts.headers, &parts.extensions);
            p.ctx.insert("code_url", &url);
            p.ctx.insert("error", &error);
            let mut resp = render(&p, "tenant_login_totp.html", &p.ctx);
            if let Some(v) = set_cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
                resp.headers_mut().append(header::SET_COOKIE, v);
            }
            resp
        }
        Method::POST => code_submit(&p, parts, body).await,
        _ => (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response(),
    }
}

async fn code_submit(p: &Page<'_>, parts: &Parts, body: Body) -> Response {
    use crate::orm::signals::auth::{
        meta_from_parts, send_user_login_failed, AuthFailureReason, UserLoginFailedContext,
    };
    let Some(form) = read_form(body).await else {
        return (StatusCode::BAD_REQUEST, "malformed form").into_response();
    };
    if !crate::forms::csrf::verify_form_token_under_layer(
        (&parts.uri, &parts.headers),
        &parts.extensions,
        form.csrf.as_deref(),
    ) {
        return (StatusCode::FORBIDDEN, "CSRF token missing or mismatched").into_response();
    }
    let Some((pending, user)) = pending_user(p, parts).await else {
        return restart(p);
    };
    let uid = pending.factor.uid;
    let owner = Owner::new(&p.tenant, uid);
    let ip = crate::auth::login_throttle::ClientIp::from_parts(&parts.extensions, &parts.headers);
    let attempt = match begin(&p.tenant, &ip, &user).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    // Read strictly: a device gone since the prompt restarts the sign-in,
    // and a missing table here is an error, never "no device".
    let device = match user_totp::confirmed(p.pool, owner).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            attempt.prompted().await;
            return restart(p);
        }
        Err(e) => {
            warn!(target: LOG, slug = %p.org.slug, error = %e, "cannot read the user's TOTP device");
            drop(attempt);
            return unavailable();
        }
    };
    let code = form.totp_code.as_deref().unwrap_or("").trim();
    let accepted = !code.is_empty()
        && user_totp::redeem(p.pool, owner, &device, code)
            .await
            .unwrap_or(false);
    let url = code_url(p.routes);
    let meta = meta_from_parts(&parts.extensions, &parts.headers, Some(url.as_str()));
    if !accepted {
        attempt
            .settle_code(Some(false), code, CodeStep::SignIn)
            .await;
        if !code.is_empty() {
            send_user_login_failed(UserLoginFailedContext {
                source: pending.via.signal_source(),
                attempted_username: Some(user.username.clone()),
                reason: AuthFailureReason::InvalidCredentials,
                request: meta,
                tenant: Some(p.org.slug.clone()),
            })
            .await;
        }
        let message = if code.is_empty() {
            "Enter the 6-digit code from your authenticator app."
        } else {
            "That code was not accepted: it is wrong or was already used. Enter the current code from your authenticator app."
        };
        return flash::signed_redirect(p.secret, &url, flash::Flash::Error(message));
    }
    let landing = pending
        .factor
        .next
        .clone()
        .unwrap_or_else(|| p.routes.admin_url.clone());
    let signed_in = super::console_access::enter(
        ConsoleSignIn {
            org: p.org,
            tenant: &p.tenant,
            secret: p.secret,
            pool: p.pool,
            routes: p.routes,
            cookie_path: p.cookie_path,
            rule: p.rule,
            user: &user,
            ttl_secs: pending
                .factor
                .session_ttl
                .unwrap_or_else(|| super::admin::route_ttl(p.routes)),
            landing,
            via: pending.via.clone(),
            request: meta.clone(),
        },
        attempt,
    )
    .await;
    let resp = match signed_in {
        Ok(resp) => resp,
        Err(ConsoleRefused::NoAccess) => match &pending.via {
            // Audited as the SSO callback's refusal, against the user's link.
            #[cfg(feature = "admin-sso")]
            Via::Sso { provider } => {
                let key = super::sso::resolve_provider(
                    p.pool,
                    Some(p.registry),
                    provider,
                    Some(crate::auth::sso::policy::LoginPage::TENANT_ADMIN),
                    String::new(),
                )
                .await
                .ok()
                .flatten()
                .map(|f| f.key);
                super::sso::refuse_console_linked(
                    p.pool,
                    p.org,
                    &user,
                    provider,
                    key.as_ref(),
                    parts,
                    p.routes,
                )
                .await
            }
            _ => {
                send_user_login_failed(UserLoginFailedContext {
                    source: pending.via.signal_source(),
                    attempted_username: Some(user.username.clone()),
                    reason: AuthFailureReason::NoAccess,
                    request: meta,
                    tenant: Some(p.org.slug.clone()),
                })
                .await;
                let text = super::console_access::refusal_text(p.pool).await;
                flash::signed_redirect(p.secret, &p.routes.login_url, flash::Flash::Error(&text))
            }
        },
        Err(e) => {
            warn!(target: LOG, slug = %p.org.slug, error = %e, "console sign-in");
            (StatusCode::INTERNAL_SERVER_ERROR, "login failed").into_response()
        }
    };
    clear_pending(resp, p.cookie_path)
}

/// The tenant login's lock and limits, keyed by the stored login, so the
/// form, the JWT login and the account page count one account's codes together.
async fn begin(
    tenant: &TenantSlug,
    ip: &crate::auth::login_throttle::ClientIp,
    user: &User,
) -> Result<LoginAttempt, Response> {
    crate::auth::login_throttle::shared()
        .begin(
            &LoginScope::Tenant(tenant.clone()),
            ip,
            super::login_key(super::login_field(), user),
        )
        .await
        .map_err(crate::auth::login_throttle::LoginRefused::into_response)
}

// ----------------------------- {account_totp_url}

/// The signed-in user the account page is for.
pub(super) struct Session {
    /// `0` for an impersonation, which has no tenant user.
    pub(super) user_id: i64,
    /// The cookie's expiry and issued-at, Unix seconds.
    pub(super) exp: i64,
    pub(super) iat: i64,
}

/// Whether `path` is the account page or its `/disable` POST.
pub(super) fn is_account_path(routes: &RouteConfig, path: &str) -> bool {
    path == routes.account_totp_url || path == disable_url(routes)
}

fn disable_url(routes: &RouteConfig) -> String {
    format!("{}/disable", routes.account_totp_url)
}

fn otpauth(p: &Page<'_>, user: &User, secret: &TotpSecret) -> String {
    crate::auth::totp::otpauth_url(
        p.org.brand_label(),
        &user.username,
        secret,
        Default::default(),
    )
}

/// What a write on the account page leaves for the next GET.
fn back(p: &Page<'_>, flash: flash::Flash<'_>) -> Response {
    flash::signed_redirect(p.secret, &p.routes.account_totp_url, flash)
}

/// `GET/POST {account_totp_url}` and `POST {account_totp_url}/disable`.
pub(super) async fn account(
    mut p: Page<'_>,
    session: Session,
    parts: &Parts,
    body: Body,
) -> Response {
    let path = parts.uri.path();
    let user = match user_by_id(p.pool, session.user_id).await {
        Ok(Some(u)) if session.user_id > 0 => u,
        Ok(_) => {
            return (
                StatusCode::FORBIDDEN,
                "two-factor sign-in belongs to a user account; this session has none",
            )
                .into_response();
        }
        Err(e) => {
            warn!(target: LOG, slug = %p.org.slug, error = %e, "account lookup");
            return unavailable();
        }
    };
    let owner = Owner::new(&p.tenant, session.user_id);
    match (&parts.method, path == p.routes.account_totp_url) {
        (&Method::GET, true) => {}
        (&Method::POST, true) => return confirm_submit(&p, &session, &user, parts, body).await,
        (&Method::POST, false) => return disable_submit(&p, &user, parts, body).await,
        _ => return (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response(),
    }
    let messages = parts
        .uri
        .query()
        .map(|q| flash::read(p.secret, &p.routes.account_totp_url, q))
        .unwrap_or_default();
    p.ctx.insert("error", &messages.error);
    p.ctx.insert("success", &messages.ok);
    p.ctx.insert("account_totp_url", &p.routes.account_totp_url);
    p.ctx.insert("disable_url", &disable_url(p.routes));
    p.ctx.insert("username", &user.username);
    let set_cookie = super::admin::seed_csrf(&mut p.ctx, &parts.headers, &parts.extensions);
    let key_missing = crate::crypto::aead::key_status() == crate::crypto::aead::KeyStatus::Missing;
    p.ctx.insert("key_missing", &key_missing);
    match user_totp::confirmed(p.pool, owner).await {
        Ok(Some(_)) => p.ctx.insert("enabled", &true),
        Ok(None) => {
            p.ctx.insert("enabled", &false);
            if !key_missing {
                match enrolment_secret(&p, owner).await {
                    Ok(secret) => {
                        p.ctx.insert("secret_base32", &secret.to_base32());
                        p.ctx.insert("otpauth_url", &otpauth(&p, &user, &secret));
                    }
                    Err(e) => {
                        warn!(target: LOG, slug = %p.org.slug, error = %e, "TOTP enrolment start");
                        p.ctx
                            .insert("error", "Could not start the setup. Please try again.");
                    }
                }
            }
        }
        Err(e) => {
            warn!(target: LOG, slug = %p.org.slug, error = %e, "cannot read the user's TOTP device");
            return unavailable();
        }
    }
    let mut resp = render(&p, "tenant_totp.html", &p.ctx);
    if let Some(v) = set_cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

/// The secret the page shows: the enrolment in progress, else a new one.
async fn enrolment_secret(p: &Page<'_>, owner: Owner) -> Result<TotpSecret, crate::sql::ExecError> {
    if let Some(s) = user_totp::pending(p.pool, owner).await? {
        return Ok(s.secret);
    }
    let secret = TotpSecret::generate();
    user_totp::start(p.pool, owner, &secret).await?;
    Ok(secret)
}

/// Every code entered here is audited as failed or not; never the code itself.
async fn audit(p: &Page<'_>, user: &User, action: &str) {
    use crate::orm::audit::{AuditOp, AuditSource, PendingEntry};
    let Ok(id) = user.id.require() else {
        return;
    };
    let entry = PendingEntry::new(
        "rustango_users",
        id.to_string(),
        AuditOp::Action,
        AuditSource::User { id: id.to_string() },
        serde_json::json!({ "action": action }),
    );
    if let Err(e) = crate::orm::audit::emit_one(p.pool, &entry).await {
        warn!(target: LOG, slug = %p.org.slug, error = %e, action, "TOTP audit row");
    }
}

/// `POST {account_totp_url}`: confirm the enrolment with a code. Other
/// sessions end, so one opened before the factor does not outlive it.
async fn confirm_submit(
    p: &Page<'_>,
    session: &Session,
    user: &User,
    parts: &Parts,
    body: Body,
) -> Response {
    let Some(form) = read_form(body).await else {
        return (StatusCode::BAD_REQUEST, "malformed form").into_response();
    };
    let owner = Owner::new(&p.tenant, session.user_id);
    let ip = crate::auth::login_throttle::ClientIp::from_parts(&parts.extensions, &parts.headers);
    let attempt = match begin(&p.tenant, &ip, user).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let code = form.totp_code.as_deref().unwrap_or("").trim();
    let Ok(Some(pending)) = user_totp::pending(p.pool, owner).await else {
        attempt.prompted().await;
        return back(p, flash::Flash::Error("Start the setup again."));
    };
    let ok = !code.is_empty()
        && user_totp::confirm(p.pool, owner, &pending, code)
            .await
            .unwrap_or(false);
    attempt.settle_code(Some(ok), code, CodeStep::Account).await;
    if !ok {
        if !code.is_empty() {
            audit(p, user, "totp_failed").await;
        }
        return back(p, flash::Flash::Error("That code didn't match. Try again."));
    }
    audit(p, user, "totp_enroll").await;
    if let Err(e) = crate::auth::signed_cookie::revoke_sessions::<User>(
        p.pool,
        session.user_id,
        user.sessions_revoked_at,
        session.iat,
    )
    .await
    {
        warn!(target: LOG, slug = %p.org.slug, error = %e, "ending sessions after TOTP enrolment");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not end other sessions",
        )
            .into_response();
    }
    let mut resp = back(p, flash::Flash::Ok("Two-factor sign-in is now on."));
    // This session lives on, re-issued past the cut-off; it keeps its expiry.
    match user_by_id(p.pool, session.user_id).await {
        Ok(Some(fresh)) => resp.headers_mut().append(
            header::SET_COOKIE,
            super::console_access::session_cookie(
                p.secret,
                &p.tenant,
                session.user_id,
                p.cookie_path,
                &fresh,
                super::admin::route_ttl(p.routes)
                    .min(session.exp - chrono::Utc::now().timestamp())
                    .max(1),
            ),
        ),
        // The stamp stands; this browser signs in again with the code.
        _ => {
            return Redirect::to(&p.routes.login_url).into_response();
        }
    };
    resp
}

/// `POST {account_totp_url}/disable`: a current code turns the device off.
async fn disable_submit(p: &Page<'_>, user: &User, parts: &Parts, body: Body) -> Response {
    let Some(form) = read_form(body).await else {
        return (StatusCode::BAD_REQUEST, "malformed form").into_response();
    };
    let Ok(uid) = user.id.require() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "user has no id").into_response();
    };
    let owner = Owner::new(&p.tenant, uid);
    let ip = crate::auth::login_throttle::ClientIp::from_parts(&parts.extensions, &parts.headers);
    let attempt = match begin(&p.tenant, &ip, user).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let device = match user_totp::confirmed(p.pool, owner).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            attempt.prompted().await;
            return back(p, flash::Flash::Error("Two-factor sign-in is already off."));
        }
        Err(e) => {
            drop(attempt);
            warn!(target: LOG, slug = %p.org.slug, error = %e, "cannot read the user's TOTP device");
            return unavailable();
        }
    };
    let code = form.totp_code.as_deref().unwrap_or("").trim();
    let ok = !code.is_empty()
        && user_totp::redeem(p.pool, owner, &device, code)
            .await
            .unwrap_or(false);
    attempt.settle_code(Some(ok), code, CodeStep::Account).await;
    if !ok {
        if !code.is_empty() {
            audit(p, user, "totp_failed").await;
        }
        return back(
            p,
            flash::Flash::Error("Enter a current code from your authenticator app to turn it off."),
        );
    }
    match user_totp::remove(p.pool, owner, &device).await {
        Ok(true) => {}
        Ok(false) => {
            return back(
                p,
                flash::Flash::Error("Your device changed meanwhile. Please try again."),
            )
        }
        Err(e) => {
            warn!(target: LOG, slug = %p.org.slug, error = %e, "TOTP device removal");
            return unavailable();
        }
    }
    audit(p, user, "totp_disable").await;
    back(p, flash::Flash::Ok("Two-factor sign-in is off."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret() -> SessionSecret {
        SessionSecret::from_bytes(b"tenant-totp-test-secret-32-bytes".to_vec())
    }

    fn pending() -> Pending {
        Pending {
            factor: PendingSecondFactor::new(&secret(), 7, "hash"),
            iat: 1,
            via: Via::Password,
        }
    }

    /// A pending cookie opens only for its own org and slug, and never as a session.
    #[test]
    fn a_pending_cookie_opens_only_on_its_tenant() {
        let s = secret();
        let a = TenantSlug::new(1, "acme");
        let value = seal(&s, &a, &pending());
        assert!(open(&s, &a, &value).is_some());
        assert!(open(&s, &TenantSlug::new(2, "acme"), &value).is_none());
        assert!(open(&s, &TenantSlug::new(1, "globex"), &value).is_none());
        assert!(super::super::tenant_console::decode(&s, &a, &value).is_err());
    }
}
