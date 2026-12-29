//! Session auth for the bare admin: `GET`/`POST /login`, `POST /logout`
//! and the gate middleware.
//!
//! Mounted by [`crate::admin::Builder::with_session_auth`]. Every route
//! except `/login` needs a valid session cookie. A missing or expired
//! cookie redirects to `/login` under `state.config.admin_prefix`.
//!
//! Signing uses `crate::auth::signed_cookie` and password checks use
//! `crate::auth::passwords::verify`: the same primitives tenancy uses. Only
//! the user model and the cookie shape differ.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;

use super::session::{self, AdminSession, AdminSessionSecret, SESSION_COOKIE};
use super::templates::render_template;
use super::urls::AppState;
use super::user::AdminUser;
use crate::auth::signed_cookie::{sets_cookie, Idle, IdleLimit};
use crate::core::{Model, SelectQuery, SqlValue};

/// Unauthenticated routes: `/login` and `/logout`. Merged into the
/// admin router before the auth middleware, so the login form itself
/// stays reachable.
pub(crate) fn public_router(state: AppState) -> Router {
    // Logout needs no session, but a forged one must still be refused.
    let logout = Router::new()
        .route("/logout", post(logout_submit))
        .route_layer(crate::forms::csrf::layer());
    Router::new()
        .route("/login", get(login_form).post(login_submit))
        .merge(logout)
        .with_state(state)
}

/// Routes that sit behind the session middleware, so an unauthenticated
/// visitor can't reach the password-change form. Mounted from
/// [`crate::admin::Builder::build`] when `with_session_auth` is set.
pub(crate) fn protected_router(state: AppState) -> Router {
    let source = super::urls::StateSource::Fixed(state);
    let router = Router::new().route(
        "/account/password",
        get(change_password_form).post(change_password_submit),
    );
    // Self-service TOTP enrollment, behind the session gate. Only
    // mounted when the `totp` feature is on.
    #[cfg(feature = "totp")]
    let router = router
        .route(
            "/account/totp",
            get(totp_enroll_form)
                .post(totp_enroll_submit)
                .layer(axum::middleware::map_response(no_store)),
        )
        .route("/account/totp/disable", post(totp_disable_submit));
    router
        .layer(axum::middleware::from_fn_with_state(
            source.clone(),
            super::urls::mark_admin_request,
        ))
        .with_state(source)
}

/// The enroll page carries the setup key: keep it out of every cache and
/// the back/forward cache.
#[cfg(feature = "totp")]
async fn no_store(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store, max-age=0"),
    );
    resp
}

// ============================================================ Login form (GET)

async fn login_form(
    State(state): State<AppState>,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let query: std::collections::HashMap<String, String> =
        serde_urlencoded::from_str(uri.query().unwrap_or("")).unwrap_or_default();
    let next = crate::auth::decorators::extract_next(&query);
    // A fixed text for a fixed code: a crafted link puts no text here.
    let idle = state
        .config
        .idle
        .filter(|_| query.get(ENDED_KEY).is_some_and(|v| v == ENDED_IDLE))
        .map(IdleLimit::ended_message);
    let error = query
        .get("sso_error")
        .and_then(|c| sso_error_message(c))
        .or(idle.as_deref());
    login_page(
        &state,
        &extensions,
        &headers,
        error,
        false,
        (next.as_deref(), None),
    )
    .await
}

/// `?ended=idle`: the gate ended an idle session.
const ENDED_KEY: &str = "ended";
const ENDED_IDLE: &str = "idle";

/// What the login page says for an SSO redirect's `?sso_error=` code.
fn sso_error_message(code: &str) -> Option<&'static str> {
    match code {
        "noaccess" => Some("Your account has no access to the admin."),
        "callback" | "config" | "denied" | "disabled" | "expired" | "handshake" | "nouser" => {
            Some("Single sign-on did not complete. Try again or sign in with your password.")
        }
        _ => None,
    }
}

/// Render the login page and seed a double-submit CSRF token. The GET
/// sets the cookie (if it is missing) and embeds the matching token as
/// a hidden field, so [`login_submit`] can check it without relying on
/// outer middleware.
async fn login_response(
    state: &AppState,
    extensions: &axum::http::Extensions,
    headers: &axum::http::HeaderMap,
    error: Option<&str>,
    form: &LoginInput,
) -> Response {
    let typed = (form.next.as_deref(), Some(form.username.as_str()));
    login_page(state, extensions, headers, error, false, typed).await
}

/// A `next` this admin's sign-in may land on, as on the tenant admin.
pub(super) fn admin_next(state: &AppState, next: Option<&str>) -> Option<String> {
    let p = &state.config.admin_prefix;
    crate::http::local_path::login_next(next, &format!("{p}/login"), &format!("{p}/logout"))
}

/// Where a sign-in lands: a safe `next`, else the admin prefix.
pub(super) fn admin_landing(state: &AppState, next: Option<&str>) -> String {
    admin_next(state, next).unwrap_or_else(|| {
        if state.config.admin_prefix.is_empty() {
            "/".to_owned()
        } else {
            state.config.admin_prefix.clone()
        }
    })
}

/// Where this admin's landing rules send a sign-in, if one matches. The bare
/// admin has no roles, so only claim and `any` rules can.
#[cfg(feature = "sso")]
pub(super) async fn admin_rule_landing(
    state: &AppState,
    identity: Option<&crate::auth::sso::policy::Identity>,
) -> Option<String> {
    use crate::auth::sso::policy::landing::{LandingRules, Signer};
    let rules = LandingRules::load(&state.pool, state.config.tenant.as_deref()).await;
    let who = Signer {
        roles: &[],
        identity,
    };
    rules.landing(&who, |url| admin_next(state, Some(url)))
}

/// The authenticator-code step an SSO sign-in owes.
#[cfg(all(feature = "admin-sso", feature = "totp"))]
pub(super) async fn sso_totp_response(
    state: &AppState,
    extensions: &axum::http::Extensions,
    headers: &axum::http::HeaderMap,
    error: Option<&str>,
) -> Response {
    login_page(state, extensions, headers, error, true, (None, None)).await
}

/// `totp_step` renders only the code field, posting to the SSO step. A
/// refused sign-in shows the `username` typed again, never the password.
async fn login_page(
    state: &AppState,
    extensions: &axum::http::Extensions,
    headers: &axum::http::HeaderMap,
    error: Option<&str>,
    totp_step: bool,
    (next, username): (Option<&str>, Option<&str>),
) -> Response {
    use crate::forms::csrf;
    // Under `protect_with_csrf` the outer layer already chose the token.
    let (token, set_cookie) = match super::session::current_csrf_token() {
        Some(token) => (token, None),
        None => csrf::ensure_token_under_layer(headers, extensions),
    };
    let csrf_input = csrf::csrf_input_html(&token);
    let html = render_login_form(state, error, &csrf_input, totp_step, (next, username)).await;
    let mut resp = Html(html).into_response();
    if let Some(cookie) = set_cookie {
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

async fn render_login_form(
    state: &AppState,
    error: Option<&str>,
    csrf_input: &str,
    totp_step: bool,
    (next, username): (Option<&str>, Option<&str>),
) -> String {
    let admin_prefix = &state.config.admin_prefix;
    // One SSO button per enabled `SsoProvider` row.
    #[cfg(feature = "admin-sso")]
    let mut sso_providers =
        super::sso_provider::list_enabled(&state.pool, &format!("{admin_prefix}/login")).await;
    // The SSO start seals the landing; pass on only one it accepts.
    #[cfg(feature = "admin-sso")]
    if let Some(n) = admin_next(state, next) {
        let q = format!("?next={}", crate::http::url_codec::url_encode(&n));
        for b in &mut sso_providers {
            b.login_url.push_str(&q);
        }
    }
    #[cfg(feature = "admin-sso")]
    let sso_enabled = !sso_providers.is_empty();
    #[cfg(feature = "admin-sso")]
    let sso_providers_json = serde_json::to_value(&sso_providers).unwrap_or_default();
    #[cfg(not(feature = "admin-sso"))]
    let sso_enabled = false;
    #[cfg(not(feature = "admin-sso"))]
    let sso_providers_json = serde_json::Value::Array(Vec::new());
    let login_facts = super::login_facts::LoginFacts {
        two_factor: Some(cfg!(feature = "totp")),
        sso_providers: sso_providers_json.as_array().map_or(0, Vec::len),
        secure_cookie: state.config.secure_cookies(),
    };
    let mut ctx = serde_json::json!({
        "title": "Sign in",
        "action": if totp_step {
            format!("{admin_prefix}/login/sso-totp")
        } else {
            format!("{admin_prefix}/login")
        },
        "totp_step": totp_step,
        "next": admin_next(state, next),
        "error": error,
        "username": username,
        "csrf_input": csrf_input,
        "sso_enabled": sso_enabled,
        "sso_providers": sso_providers_json,
        "admin_title": state
            .config
            .title
            .as_deref()
            .unwrap_or("Rustango Admin"),
        "admin_prefix": admin_prefix,
        "brand_name": state.config.title.as_deref().unwrap_or("Rustango Admin"),
        "static_url": &state.config.static_url,
        "brand_favicon_url": state.config.brand_favicon_url.as_deref(),
        "brand_logo_url": state.config.brand_logo_url.as_deref(),
        "brand_tagline": state.config.brand_tagline.as_deref().or(state.config.subtitle.as_deref()),
        "theme_mode": state.config.theme_mode.as_deref().unwrap_or("auto"),
        "tenant_brand_css": state.config.tenant_brand_css.as_deref(),
        "login_facts": login_facts.rows(),
        // Show the authenticator-code field when `totp` is compiled in.
        // Users who are not enrolled just leave it blank, so a
        // build-time flag is enough and the login GET needs no lookup.
        "totp_enabled": cfg!(feature = "totp"),
    });
    crate::styles::insert_vars(
        &mut ctx,
        crate::styles::linked_vars(&state.config.static_url),
    );
    render_template("login.html", ctx)
}

// ============================================================ Login form (POST)

#[derive(serde::Deserialize)]
struct LoginInput {
    username: String,
    password: String,
    /// Double-submit CSRF token. Optional, so a missing field re-renders
    /// the form instead of failing the whole POST with a 422.
    #[serde(rename = "_csrf", default)]
    csrf_token: Option<String>,
    /// Authenticator (TOTP) code. Only enrolled users need it. The form
    /// always carries the field, so a 2FA user sends username, password
    /// and code in one step, and turning the feature on does not change
    /// the wire format. Ignored without the `totp` feature or without a
    /// confirmed device.
    #[cfg_attr(not(feature = "totp"), allow(dead_code))]
    #[serde(default)]
    totp_code: Option<String>,
    /// Where to land after sign-in; carried by the form's hidden field.
    #[serde(default)]
    next: Option<String>,
}

async fn login_submit(
    State(state): State<AppState>,
    ip: crate::auth::login_throttle::ClientIp,
    uri: axum::http::Uri,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    crate::http::Form(form): crate::http::Form<LoginInput>,
) -> Response {
    use crate::auth::login_throttle::{LoginDoor, LoginRefused, LoginScope};
    use crate::orm::signals::auth::{
        meta_from_parts, send_user_logged_in, AuthFailureReason, UserLoggedInContext,
    };
    let door = LoginDoor {
        source: "admin",
        request: meta_from_parts(&extensions, &headers, Some("/login")),
        tenant: state.config.tenant.clone(),
    };

    let Some(secret) = state.config.session_secret.clone() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "session auth not configured",
        )
            .into_response();
    };

    // Check the double-submit CSRF token before any database work or
    // password check. A cross-site POST cannot read the SameSite=Lax
    // cookie to echo the token back, so it fails here.
    if !crate::forms::csrf::verify_form_token_under_layer(
        (&uri, &headers),
        &extensions,
        form.csrf_token.as_deref(),
    ) {
        return login_response(
            &state,
            &extensions,
            &headers,
            Some("Your session expired or the form was invalid. Please try again."),
            &form,
        )
        .await;
    }

    // Rate limits and the account lock, before the lookup, so the
    // answer is the same whether or not the username exists.
    let mut attempt = match door.begin(&LoginScope::Admin, &ip, &form.username).await {
        Ok(a) => a,
        Err(refused) => return refused,
    };

    // Schema-driven lookup: the bare admin compiles without `tenancy`,
    // so it cannot use tenancy's typed query helpers.
    let fields: Vec<&'static crate::core::FieldSchema> = AdminUser::SCHEMA.fields.iter().collect();
    let select = SelectQuery::by_pk(
        AdminUser::SCHEMA,
        "username",
        SqlValue::String(form.username.clone()),
    );
    // A failed lookup (e.g. schema not migrated yet) checked nothing:
    // 503, and the dropped attempt is given back, not counted.
    let row = match crate::sql::select_one_row_as_json(&select, &fields, &state.pool).await {
        Ok(row) => row,
        Err(e) => {
            tracing::error!(target: "rustango::admin", error = %e, "admin login: user lookup failed");
            drop(attempt);
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "login temporarily unavailable",
            )
                .into_response();
        }
    };

    let Some(row) = row else {
        // Spend a verify's worth of work on the unknown-user path, so
        // timing does not reveal whether the username exists.
        if crate::auth::passwords::verify_dummy_async(&form.password)
            .await
            .is_err()
        {
            return LoginRefused::Busy.into_response();
        }
        attempt.failed().await;
        door.failed(&form.username, AuthFailureReason::InvalidCredentials)
            .await;
        return login_response(
            &state,
            &extensions,
            &headers,
            Some("Invalid credentials."),
            &form,
        )
        .await;
    };
    let stored_name = row
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or(form.username.as_str());
    if let Err(refused) = door
        .resolve(&mut attempt, &form.username, stored_name)
        .await
    {
        return refused;
    }
    let id = row.get("id").and_then(|v| v.as_i64()).unwrap_or_default();
    let stored_hash = row
        .get("password_hash")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let is_active = row.get("active").and_then(|v| v.as_bool()).unwrap_or(true);
    let is_superuser = row
        .get("is_superuser")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Verify before the active check, so active and inactive accounts
    // take the same time.
    let (password_ok, upgrade) =
        match crate::auth::passwords::verify_login(&form.password, stored_hash).await {
            Ok(outcome) => (
                outcome.is_match(),
                crate::auth::passwords::Upgrade::of(&outcome, &form.password),
            ),
            Err(crate::auth::passwords::PasswordError::Busy) => {
                return LoginRefused::Busy.into_response()
            }
            Err(_) => (false, None),
        };
    // Only after a right password, so the refusal reads as a wrong one.
    #[cfg(feature = "sso")]
    let password_ok = match password_ok {
        false => false,
        true => {
            use crate::auth::sso::lifecycle::admin_password_rules;
            match admin_password_rules(&state.pool, id, is_superuser).await {
                Ok(allowed) => allowed,
                Err(e) => {
                    return crate::http::api_errors::ApiError::page_outage(
                        "admin sign-in rules",
                        &e,
                    )
                }
            }
        }
    };

    if !is_active {
        attempt.failed().await;
        door.failed(&form.username, AuthFailureReason::Inactive)
            .await;
        // Do **not** reveal that the account exists but is disabled.
        // Use the same generic message as unknown user or wrong
        // password, so the form cannot be used to enumerate accounts.
        // The signal above still records the real reason.
        return login_response(
            &state,
            &extensions,
            &headers,
            Some("Invalid credentials."),
            &form,
        )
        .await;
    }
    if !password_ok {
        attempt.failed().await;
        door.failed(&form.username, AuthFailureReason::InvalidCredentials)
            .await;
        return login_response(
            &state,
            &extensions,
            &headers,
            Some("Invalid credentials."),
            &form,
        )
        .await;
    }

    // Two-factor challenge. A user with a confirmed TOTP device must
    // send a valid code before the session is granted. The password is
    // already verified here; a missing or wrong code re-renders the
    // login form.
    #[cfg(feature = "totp")]
    {
        // Fail closed. `device()` cannot tell "no device" from
        // "could not read", and reading the second as the first grants
        // the session on the password alone.
        let enrolled = match super::totp_store::confirmed_secret_checked(&state.pool, id).await {
            Ok(secret) => secret,
            Err(e) => {
                attempt.prompted().await;
                return crate::http::api_errors::ApiError::page_outage(
                    "reading the TOTP device",
                    &e,
                );
            }
        };
        if let Some(totp_secret) = enrolled {
            let code = form.totp_code.as_deref().unwrap_or("").trim();
            // Single use: a replayed code fails like a wrong one.
            let redeem = super::totp_store::redeem_code(&state.pool, id, &totp_secret, code);
            let accepted;
            (attempt, accepted) = match attempt.check_code(code, redeem).await {
                Ok(checked) => checked,
                Err(e) => {
                    return crate::http::api_errors::ApiError::page_outage(
                        "redeeming a sign-in code",
                        &e,
                    )
                }
            };
            if !accepted {
                // A wrong code counts; a missing one is just the prompt
                // and spends no limit tokens.
                if code.is_empty() {
                    attempt.prompted().await;
                } else {
                    attempt.failed().await;
                    let source = crate::orm::audit::AuditSource::User { id: id.to_string() };
                    account_audit_as(&state, id, source, "totp_failed").await;
                    door.failed(&form.username, AuthFailureReason::InvalidCredentials)
                        .await;
                }
                return login_response(
                    &state,
                    &extensions,
                    &headers,
                    Some("Enter the 6-digit code from your authenticator app."),
                    &form,
                )
                .await;
            }
        }
    }

    // The right credential: the counter clears, but no cookie without access.
    attempt.succeeded().await;
    if let Err(refused) = sign_in_access(&state, id, is_superuser).await {
        door.failed(&form.username, AuthFailureReason::NoAccess)
            .await;
        return login_response(
            &state,
            &extensions,
            &headers,
            Some(&refused.message()),
            &form,
        )
        .await;
    }
    let stored_hash = &crate::auth::passwords::store_upgrade(
        &state.pool,
        AdminUser::SCHEMA,
        id,
        stored_hash,
        upgrade,
    )
    .await;

    // Bind the cookie to a fingerprint of the current password hash, so
    // a password change or reset invalidates it.
    let auth_hash = crate::auth::signed_cookie::PasswordFingerprint::of(&secret, stored_hash);
    let cookie_value = session::encode(
        &secret,
        session::CookieUser::new(id, form.username.clone(), is_superuser),
        &auth_hash,
        sessions_revoked_at(&row).unwrap_or_default(),
        state.config.idle,
    );
    // An explicit `next` wins; then the landing rules (`any` only here).
    let next = admin_next(&state, form.next.as_deref());
    #[cfg(feature = "sso")]
    let next = match next {
        Some(n) => Some(n),
        None => admin_rule_landing(&state, None).await,
    };
    let redirect_to = admin_landing(&state, next.as_deref());
    let mut resp = Redirect::to(&redirect_to).into_response();
    if let Some(v) = session::set_cookie(&cookie_value, state.config.secure_cookies()) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    send_user_logged_in(UserLoggedInContext {
        source: "admin",
        user_id: id,
        username: form.username.clone(),
        is_superuser,
        request: door.request,
        tenant: state.config.tenant.clone(),
    })
    .await;
    resp
}

// ============================================================ Change password (GET + POST)

async fn change_password_form(state: AppState) -> Html<String> {
    Html(render_change_password_form(&state, None, None))
}

#[derive(serde::Deserialize)]
struct ChangePasswordInput {
    current_password: String,
    new_password: String,
    new_password_confirm: String,
}

async fn change_password_submit(
    state: AppState,
    ip: crate::auth::login_throttle::ClientIp,
    headers: axum::http::HeaderMap,
    crate::http::Form(form): crate::http::Form<ChangePasswordInput>,
) -> Response {
    // The middleware guarantees a session here. Reaching this handler
    // without one is a bug, so bail loudly.
    // An impersonation has no user row to act on.
    let Some((session, user_id)) =
        super::session::current().and_then(|s| s.user_id.map(|id| (s, id)))
    else {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    };

    if form.new_password != form.new_password_confirm {
        return Html(render_change_password_form(
            &state,
            None,
            Some("Confirmation password did not match."),
        ))
        .into_response();
    }
    if form.new_password == form.current_password {
        return Html(render_change_password_form(
            &state,
            None,
            Some("New password must differ from the current password."),
        ))
        .into_response();
    }
    if let Err(e) =
        crate::auth::password_validators::check_builtin_form_password(&form.new_password)
    {
        return Html(render_change_password_form(&state, None, Some(&e.message))).into_response();
    }

    // Load the row by the session's user_id, so the current password
    // can be verified before the hash is replaced.
    let fields: Vec<&'static crate::core::FieldSchema> = AdminUser::SCHEMA.fields.iter().collect();
    let select = SelectQuery::by_pk(AdminUser::SCHEMA, "id", SqlValue::I64(user_id));
    let row = match crate::sql::select_one_row_as_json(&select, &fields, &state.pool).await {
        Ok(Some(row)) => row,
        Ok(None) => return (StatusCode::UNAUTHORIZED, "user not found").into_response(),
        Err(e) => return crate::http::api_errors::ApiError::page_fault("change password", &e),
    };
    let stored_hash = row
        .get("password_hash")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let username = row
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let verify = async {
        match crate::auth::passwords::verify_async(&form.current_password, stored_hash).await {
            Ok(ok) => Ok(ok),
            Err(crate::auth::passwords::PasswordError::Busy) => {
                Err(crate::auth::login_throttle::LoginRefused::Busy)
            }
            Err(_) => Ok(false),
        }
    };
    let ok = match crate::auth::login_throttle::shared()
        .verify_current_password(
            &crate::auth::login_throttle::LoginScope::Admin,
            &ip,
            username,
            verify,
        )
        .await
    {
        Ok(ok) => ok,
        Err(refused) => return refused.into_response(),
    };
    if !ok {
        return Html(render_change_password_form(
            &state,
            None,
            Some("Current password is incorrect."),
        ))
        .into_response();
    }

    let new_hash = match crate::auth::passwords::hash_async(&form.new_password).await {
        Ok(h) => h,
        Err(crate::auth::passwords::PasswordError::Busy) => {
            return crate::auth::login_throttle::LoginRefused::Busy.into_response()
        }
        Err(_) => {
            return Html(render_change_password_form(
                &state,
                None,
                Some("Internal hashing error."),
            ))
            .into_response();
        }
    };

    // Only over the hash just verified: a reset or another change that
    // landed during the verify is not overwritten.
    let q = crate::auth::passwords::rehash_update(
        AdminUser::SCHEMA,
        user_id,
        stored_hash,
        &new_hash,
        None,
    );
    match crate::sql::update_pool(&q, &state.pool).await {
        Ok(1) => {}
        Ok(_) => {
            return Html(render_change_password_form(
                &state,
                None,
                Some("Your password changed meanwhile; please try again."),
            ))
            .into_response()
        }
        Err(e) => {
            // The driver error names tables and constraints: log it only.
            tracing::warn!(target: "rustango::admin", error = %e, "change-password update");
            return Html(render_change_password_form(
                &state,
                None,
                Some("Could not save — please try again."),
            ))
            .into_response();
        }
    }

    // This request's cookie holds the OLD password fingerprint, so the
    // gate would sign it out on the next request. Re-issue the cookie
    // with the new fingerprint: this device stays signed in, and every
    // other device's pre-change cookie stops working.
    let mut resp = Html(render_change_password_form(
        &state,
        Some("Password updated."),
        None,
    ))
    .into_response();
    // The same session, re-bound to the new hash: it keeps its expiry (an
    // SSO sign-in may have minted a shorter one).
    let minted = state.config.session_secret.as_ref().and_then(|secret| {
        let val = crate::http::cookies::cookie_from_headers(&headers, SESSION_COOKIE)?;
        Some((secret, session::decode_full(secret, val)?.1.exp))
    });
    if let Some((secret, exp)) = minted {
        let auth_hash = crate::auth::signed_cookie::PasswordFingerprint::of(secret, &new_hash);
        let cookie_value = session::encode_until(
            secret,
            session::CookieUser::new(user_id, session.username.clone(), session.is_superuser),
            &auth_hash,
            sessions_revoked_at(&row).unwrap_or_default(),
            exp,
            state.config.idle,
        );
        if let Some(v) = session::set_cookie(&cookie_value, state.config.secure_cookies()) {
            resp.headers_mut().insert(header::SET_COOKIE, v);
        }
    }
    resp
}

fn render_change_password_form(
    state: &AppState,
    success: Option<&str>,
    error: Option<&str>,
) -> String {
    let admin_prefix = &state.config.admin_prefix;
    let ctx = serde_json::json!({
        "title": "Change password",
        "action": format!("{admin_prefix}/account/password"),
        "success": success,
        "error": error,
        "password_min_length": crate::auth::password_validators::BUILTIN_FORM_MIN_LENGTH,
    });
    super::templates::render_with_chrome(
        "change_password.html",
        ctx,
        super::helpers::chrome_context(state, None),
    )
}

// ========================================================== TOTP 2FA enrollment

#[cfg(feature = "totp")]
#[derive(serde::Deserialize)]
struct TotpEnrollInput {
    #[serde(default)]
    totp_code: Option<String>,
    /// Set to `reset=1` with `totp_code` from the current device to
    /// re-enroll; the current device stays active until the new one is confirmed.
    #[serde(default)]
    reset: Option<String>,
}

#[cfg(feature = "totp")]
fn render_totp_enroll(
    state: &AppState,
    already_enabled: bool,
    secret_base32: &str,
    otpauth_url: &str,
    error: Option<&str>,
    success: Option<&str>,
) -> String {
    let admin_prefix = &state.config.admin_prefix;
    let ctx = serde_json::json!({
        "title": "Two-factor authentication",
        "action": format!("{admin_prefix}/account/totp"),
        "admin_title": state.config.title.as_deref().unwrap_or("Rustango Admin"),
        "admin_prefix": admin_prefix,
        "admin_home": super::helpers::admin_home(admin_prefix),
        "already_enabled": already_enabled,
        "secret_base32": secret_base32,
        "otpauth_url": otpauth_url,
        "error": error,
        "success": success,
        "csrf_input": super::helpers::current_csrf_input(),
    });
    super::templates::render_with_chrome(
        "totp_enroll.html",
        ctx,
        super::helpers::chrome_context(state, None),
    )
}

/// Build an `otpauth://` URI for the session user against `secret`.
#[cfg(feature = "totp")]
fn enroll_otpauth(
    state: &AppState,
    account: &str,
    secret: &crate::auth::totp::TotpSecret,
) -> String {
    let issuer = state.config.title.as_deref().unwrap_or("Rustango Admin");
    crate::auth::totp::otpauth_url(issuer, account, secret, Default::default())
}

#[cfg(feature = "totp")]
async fn totp_enroll_form(state: AppState) -> Response {
    // An impersonation has no user row to act on.
    let Some((session, user_id)) =
        super::session::current().and_then(|s| s.user_id.map(|id| (s, id)))
    else {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    };
    let _ = super::totp_store::ensure_table(&state.pool).await;
    let device = match super::totp_store::device_checked(&state.pool, user_id).await {
        Ok(device) => device,
        Err(e) => {
            return crate::http::api_errors::ApiError::page_outage("reading the TOTP device", &e)
        }
    };
    // A re-enroll's pending key is shown only in the reset response, so
    // a session alone cannot read it back.
    if device.as_ref().is_some_and(|d| d.confirmed) {
        return Html(render_totp_enroll(&state, true, "", "", None, None)).into_response();
    }
    // Reuse a pending secret if there is one, else store a fresh
    // unconfirmed one, so a page reload shows the same setup.
    let pending = device
        .as_ref()
        .and_then(super::totp_store::AdminTotp::pending_secret);
    let secret = match pending {
        Some(s) => s,
        None => {
            let s = crate::auth::totp::TotpSecret::generate();
            if let Err(e) = super::totp_store::start_enrollment(&state.pool, user_id, &s).await {
                return crate::http::api_errors::ApiError::page_fault("TOTP enrolment", &e);
            }
            s
        }
    };
    let otpauth = enroll_otpauth(&state, &session.username, &secret);
    Html(render_totp_enroll(
        &state,
        false,
        &secret.to_base32(),
        &otpauth,
        None,
        None,
    ))
    .into_response()
}

/// Report an account page's code check: it never clears password failures.
#[cfg(feature = "totp")]
async fn settle_code(
    attempt: crate::auth::login_throttle::LoginAttempt,
    ok: Option<bool>,
    code: &str,
) {
    use crate::auth::login_throttle::CodeStep;
    attempt.settle_code(ok, code, CodeStep::Account).await;
}

/// Re-enroll: a current code first, then stage a fresh secret.
#[cfg(feature = "totp")]
async fn totp_reenroll(
    state: &AppState,
    session: &super::session::AdminSession,
    user_id: i64,
    attempt: crate::auth::login_throttle::LoginAttempt,
    code: &str,
) -> Response {
    use super::totp_store::Reenroll;
    let s = crate::auth::totp::TotpSecret::generate();
    let started = super::totp_store::start_reenrollment(&state.pool, user_id, code, &s).await;
    let ok = match &started {
        Ok(Reenroll::Verified) => Some(true),
        Ok(Reenroll::Refused) => Some(false),
        _ => None,
    };
    settle_code(attempt, ok, code).await;
    match started {
        Ok(Reenroll::Refused) => {
            let msg = "Enter a current code from your authenticator to re-enroll.";
            return Html(render_totp_enroll(state, true, "", "", Some(msg), None)).into_response();
        }
        Ok(_) => {}
        Err(e) => return crate::http::api_errors::ApiError::page_outage("TOTP re-enrolment", &e),
    }
    let otpauth = enroll_otpauth(state, &session.username, &s);
    Html(render_totp_enroll(
        state,
        false,
        &s.to_base32(),
        &otpauth,
        None,
        None,
    ))
    .into_response()
}

#[cfg(feature = "totp")]
async fn totp_enroll_submit(
    state: AppState,
    ip: crate::auth::login_throttle::ClientIp,
    crate::http::Form(form): crate::http::Form<TotpEnrollInput>,
) -> Response {
    // An impersonation has no user row to act on.
    let Some((session, user_id)) =
        super::session::current().and_then(|s| s.user_id.map(|id| (s, id)))
    else {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    };
    let _ = super::totp_store::ensure_table(&state.pool).await;

    // Every code here goes through the login gate, so none can be brute-forced.
    let attempt = match crate::auth::login_throttle::shared()
        .begin(
            &crate::auth::login_throttle::LoginScope::Admin,
            &ip,
            &session.username,
        )
        .await
    {
        Ok(a) => a,
        Err(refused) => return refused.into_response(),
    };

    let code = form.totp_code.as_deref().unwrap_or("").trim();
    if form.reset.is_some() {
        return totp_reenroll(&state, &session, user_id, attempt, code).await;
    }

    // Confirm: verify the submitted code against the pending secret.
    let device = match super::totp_store::device_checked(&state.pool, user_id).await {
        Ok(device) => device,
        Err(e) => {
            attempt.prompted().await;
            return crate::http::api_errors::ApiError::page_outage("reading the TOTP device", &e);
        }
    };
    let reenroll = device.as_ref().is_some_and(|d| d.confirmed);
    let pending = device
        .as_ref()
        .and_then(super::totp_store::AdminTotp::pending_secret);
    let Some(secret) = pending else {
        settle_code(attempt, None, code).await;
        return Html(render_totp_enroll(
            &state,
            false,
            "",
            "",
            Some("No enrollment in progress — reload the page."),
            None,
        ))
        .into_response();
    };
    // Confirms and redeems in one write, so the confirming code cannot
    // sign in again and a failed write does not burn it.
    let confirm = super::totp_store::confirm_with_code(&state.pool, user_id, &secret, code);
    let (attempt, confirmed) = match attempt.check_code(code, confirm).await {
        Ok(checked) => checked,
        Err(e) => {
            return crate::http::api_errors::ApiError::page_outage(
                "confirming a TOTP enrolment",
                &e,
            )
        }
    };
    settle_code(attempt, Some(confirmed), code).await;
    if !confirmed && !code.is_empty() {
        totp_audit(&state, &session, user_id, "totp_failed").await;
    }
    if !confirmed {
        // Never echo a re-enroll's key: that would hand it to any session.
        let (key, otpauth) = if reenroll {
            (String::new(), String::new())
        } else {
            let url = enroll_otpauth(&state, &session.username, &secret);
            (secret.to_base32(), url)
        };
        return Html(render_totp_enroll(
            &state,
            false,
            &key,
            &otpauth,
            Some("That code didn't match. Try again."),
            None,
        ))
        .into_response();
    }
    totp_audit(&state, &session, user_id, "totp_enroll").await;
    Html(render_totp_enroll(
        &state,
        true,
        "",
        "",
        None,
        Some("Two-factor authentication is now enabled."),
    ))
    .into_response()
}

/// An audit row for a TOTP change on the signed-in user's own entry.
#[cfg(feature = "totp")]
async fn totp_audit(state: &AppState, session: &AdminSession, user_id: i64, action: &str) {
    account_audit_as(state, user_id, session.actor(), action).await;
}

/// An action row on admin user `user_id`'s entry, before a session exists.
pub(super) async fn account_audit_as(
    state: &AppState,
    user_id: i64,
    source: crate::orm::audit::AuditSource,
    action: &str,
) {
    let entry = crate::orm::audit::PendingEntry::new(
        AdminUser::SCHEMA.table,
        user_id.to_string(),
        crate::orm::audit::AuditOp::Action,
        source,
        serde_json::json!({ "action": action }),
    );
    if let Err(e) = crate::orm::audit::emit_security(&state.pool, &entry).await {
        tracing::warn!(target: "rustango::admin", error = %e, action, "account audit entry");
    }
}

/// `POST /account/totp/disable`: a current code turns the device off.
#[cfg(feature = "totp")]
async fn totp_disable_submit(
    state: AppState,
    ip: crate::auth::login_throttle::ClientIp,
    crate::http::Form(form): crate::http::Form<TotpEnrollInput>,
) -> Response {
    use super::totp_store::{confirmed_in, redeem_in, remove_in, AdminTotp};
    // An impersonation has no user row to act on.
    let Some((session, user_id)) =
        super::session::current().and_then(|s| s.user_id.map(|id| (s, id)))
    else {
        return (StatusCode::UNAUTHORIZED, "session required").into_response();
    };
    let attempt = match crate::auth::login_throttle::shared()
        .begin(
            &crate::auth::login_throttle::LoginScope::Admin,
            &ip,
            &session.username,
        )
        .await
    {
        Ok(a) => a,
        Err(refused) => return refused.into_response(),
    };
    let code = form.totp_code.as_deref().unwrap_or("").trim();
    let page = |error: Option<&str>, success: Option<&str>, on: bool| {
        Html(render_totp_enroll(&state, on, "", "", error, success)).into_response()
    };
    let device = match confirmed_in::<AdminTotp>(&state.pool, user_id).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            settle_code(attempt, None, code).await;
            return page(Some("Two-factor authentication is not on."), None, false);
        }
        Err(e) => {
            settle_code(attempt, None, code).await;
            return crate::http::api_errors::ApiError::page_outage("reading the TOTP device", &e);
        }
    };
    let redeem = redeem_in::<AdminTotp>(&state.pool, user_id, &device, code, false);
    let (attempt, ok) = match attempt.check_code(code, redeem).await {
        Ok(checked) => checked,
        Err(e) => {
            return crate::http::api_errors::ApiError::page_outage("redeeming a TOTP code", &e)
        }
    };
    settle_code(attempt, Some(ok), code).await;
    if !ok {
        if !code.is_empty() {
            totp_audit(&state, &session, user_id, "totp_failed").await;
        }
        return page(
            Some("Enter a current code from your authenticator to turn it off."),
            None,
            true,
        );
    }
    match remove_in::<AdminTotp>(&state.pool, user_id, &device).await {
        Ok(true) => {}
        Ok(false) => {
            return page(
                Some("Your device changed meanwhile. Please try again."),
                None,
                true,
            )
        }
        Err(e) => {
            return crate::http::api_errors::ApiError::page_outage("removing a TOTP device", &e)
        }
    }
    totp_audit(&state, &session, user_id, "totp_disable").await;
    page(None, Some("Two-factor authentication is off."), false)
}

// ============================================================ Logout (POST)

async fn logout_submit(
    State(state): State<AppState>,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
) -> Response {
    use crate::orm::signals::auth::{meta_from_parts, send_user_logged_out, UserLoggedOutContext};
    let meta = meta_from_parts(&extensions, &headers, Some("/logout"));

    let decoded = state.config.session_secret.as_ref().and_then(|secret| {
        let val = crate::http::cookies::cookie_from_headers(&headers, SESSION_COOKIE)?;
        Some((secret, session::decode_full(secret, val)?))
    });
    // Best-effort, so the signal carries the user id and username when
    // the cookie is still valid.
    let (user_id, username) = decoded.as_ref().map_or((None, None), |(_, (s, auth))| {
        (Some(auth.user_id), Some(s.username.clone()))
    });
    // End the user's sessions everywhere; only a live cookie may.
    if let Some((secret, (_, auth))) = &decoded {
        let revoked = match live_check(&state.pool, secret, auth.user_id, auth).await {
            GateCheck::Live {
                sessions_revoked_at,
                ..
            } => {
                crate::auth::signed_cookie::revoke_sessions::<AdminUser>(
                    &state.pool,
                    auth.user_id,
                    sessions_revoked_at,
                    auth.iat,
                )
                .await
            }
            GateCheck::Reject => Ok(()),
            // Never report a logout that did not happen.
            GateCheck::DbError(e) => Err(e),
        };
        if let Err(e) = revoked {
            return crate::http::api_errors::ApiError::page_fault("logout", &e);
        }
    }

    let mut resp = Redirect::to(&format!("{}/login", state.config.admin_prefix)).into_response();
    if let Some(v) = session::set_cookie("", state.config.secure_cookies()) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    send_user_logged_out(UserLoggedOutContext {
        source: "admin",
        user_id,
        username,
        request: meta,
        tenant: state.config.tenant.clone(),
    })
    .await;
    resp
}

// ============================================================ Middleware

/// State for the auth middleware: the signing secret and the login URL
/// to redirect to. Cloned per request; the key stays behind an `Arc` so
/// it is not copied.
#[derive(Clone)]
pub(crate) struct SessionGate {
    pub(crate) secret: Arc<AdminSessionSecret>,
    pub(crate) login_path: String,
    /// The 403 page's sign-out target, under the admin prefix.
    pub(crate) logout_path: String,
    /// Where the 403 page loads the stylesheet from.
    pub(crate) static_url: String,
    /// Who may enter; the bare admin admits superusers only.
    pub(crate) access: super::access::ConsoleAccess,
    /// How long a session may go without a request; `None` is no limit.
    pub(crate) idle: Option<IdleLimit>,
    /// The app's own choice of `Secure`; `None` follows the process policy.
    pub(crate) secure_cookies: Option<bool>,
    /// Pool for the per-request password-fingerprint check that rejects
    /// cookies minted before a password change.
    pub(crate) pool: crate::sql::Pool,
}

/// Require a valid session cookie on every admin request but `/login`.
/// The favicon is served outside this gate.
///
/// A valid session is inserted as `Extension<AdminSession>` so handlers
/// can read the current user, and the [`AdminGrant`](super::access::AdminGrant)
/// `gate.access` resolved. A refused session gets a 403 page.
pub(crate) async fn require_session(
    State(gate): State<SessionGate>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path == gate.login_path || path == "/login" {
        return next.run(request).await;
    }

    let (session, renewal) = match live_session(&gate, cookie_value(&request)).await {
        Ok(Visitor::SignedIn(session, renewal)) => (session, renewal),
        // No valid session: bounce to the login form with a 303 See Other,
        // so the browser follows with a GET.
        Ok(Visitor::SignedOut(why)) => {
            let prefix = gate.login_path.strip_suffix("/login").unwrap_or_default();
            let wanted = nested_target(prefix, request.uri());
            return gate.login_redirect(&request, &wanted, why);
        }
        Err(outage) => return outage,
    };
    let grant = admin_access(
        gate.access,
        session.is_superuser,
        session.user_id,
        request.extensions_mut(),
        &gate.pool,
    )
    .await;
    let grant = match grant {
        Ok(g) => g,
        #[cfg(feature = "admin-staff")]
        Err(super::access::AccessRefused::Unavailable(e)) => return unavailable(&e),
        // Render a 403 here instead of redirecting to /login. A
        // redirect would loop: login, 403, login again.
        Err(refused) => {
            return forbidden_page(&session, &refused, &gate.logout_path, &gate.static_url)
        }
    };
    request.extensions_mut().insert(grant);
    run_as(&gate, session, renewal, request, next).await
}

/// Who a request's session cookie stands for.
enum Visitor {
    /// The user, with the live `is_superuser`.
    SignedIn(AdminSession, Option<Renewal>),
    /// To the login page, which gives the reason if there is one.
    SignedOut(Option<Ended>),
}

/// Why a session that was valid is over.
#[derive(Clone, Copy)]
enum Ended {
    Idle,
}

/// The session cookie to stamp again once the answer is ready.
struct Renewal {
    limit: IdleLimit,
    cookie: String,
}

/// Check the session cookie `cookie` against the user's row and the idle limit.
///
/// # Errors
/// The response when the database cannot say: fail closed, but keep the
/// cookie for a retry.
async fn live_session(gate: &SessionGate, cookie: Option<&str>) -> Result<Visitor, Response> {
    let opened = cookie.and_then(|c| Some((c, session::decode_full(&gate.secret, c)?)));
    let Some((cookie, (mut session, cookie_auth))) = opened else {
        return Ok(Visitor::SignedOut(None));
    };
    // One lookup per request re-reads the user's live state. It
    // rejects cookies minted before a password change, and re-reads
    // `active` and `is_superuser` from the database instead of
    // trusting the cookie. A deactivated or demoted admin loses
    // access at once, not at cookie expiry.
    match live_check(&gate.pool, &gate.secret, cookie_auth.user_id, &cookie_auth).await {
        // Password changed / logged out / user deleted / deactivated → force re-login.
        GateCheck::Reject => return Ok(Visitor::SignedOut(None)),
        // Row found + fingerprint matches: trust the LIVE flag.
        GateCheck::Live { is_superuser, .. } => session.is_superuser = is_superuser,
        GateCheck::DbError(e) => {
            return Err(crate::http::error_pages::with_page_words(
                crate::http::api_errors::ApiError::outage("admin session check", e).into_response(),
            ))
        }
    }
    let Some(limit) = gate.idle else {
        return Ok(Visitor::SignedIn(session, None));
    };
    Ok(
        match limit.check(cookie_auth.seen, chrono::Utc::now().timestamp()) {
            Idle::Ended => Visitor::SignedOut(Some(Ended::Idle)),
            Idle::Fresh => Visitor::SignedIn(session, None),
            Idle::Stale => {
                let cookie = cookie.to_owned();
                Visitor::SignedIn(session, Some(Renewal { limit, cookie }))
            }
        },
    )
}

/// Run the handler as `session`'s user, then renew the cookie when due.
async fn run_as(
    gate: &SessionGate,
    session: AdminSession,
    renewal: Option<Renewal>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    request.extensions_mut().insert(session.clone());
    // Audited writes record the signed-in user, not `system`.
    let source = session.actor();
    // Scope the task-local so `chrome_context`, deep in the render
    // stack, can read the session without every handler passing it
    // down as an argument.
    let run = super::session::CURRENT_SESSION.scope(session, next.run(request));
    let mut resp = crate::orm::audit::with_source(source, run).await;
    if let Some(renewal) = renewal {
        gate.renew(&mut resp, &renewal);
    }
    resp
}

/// The gate of [`Builder::protect`](crate::admin::Builder::protect): the app's
/// own pages, for a signed-in superuser. Staff are refused: these pages check
/// no codename.
pub(crate) async fn require_superuser(
    State(gate): State<SessionGate>,
    request: Request<Body>,
    next: Next,
) -> Response {
    match live_session(&gate, cookie_value(&request)).await {
        Ok(Visitor::SignedIn(session, renewal)) if session.is_superuser => {
            run_as(&gate, session, renewal, request, next).await
        }
        Ok(Visitor::SignedIn(..)) => crate::http::error_pages::with_page_words(
            crate::http::api_errors::ApiError::forbidden("permission denied").into_response(),
        ),
        Ok(Visitor::SignedOut(why)) => {
            let uri = crate::http::urls::original_uri(request.uri(), request.extensions());
            let wanted = uri.path_and_query().map_or("/", |p| p.as_str());
            gate.login_redirect(&request, wanted, why)
        }
        Err(outage) => outage,
    }
}

/// What `rule` lets a bare-admin user do: a superuser everything; anyone
/// else their staff grants (`admin-staff`), else nothing.
pub(crate) async fn admin_access(
    rule: super::access::ConsoleAccess,
    is_superuser: bool,
    user_id: Option<i64>,
    ext: &mut axum::http::Extensions,
    pool: &crate::sql::Pool,
) -> Result<super::access::AdminGrant, super::access::AccessRefused> {
    use super::access::{resolve, AccessRefused, SignedIn};
    let who = if is_superuser {
        Some(SignedIn::Superuser)
    } else {
        staff_login(user_id)
    };
    match who {
        Some(who) => resolve(rule, who, ext, pool).await,
        None => Err(AccessRefused::by_rule(rule)),
    }
}

/// Whether the access rule lets `id` sign in, asked after the password and
/// the code; a refusal leaves an audit row on the account.
pub(crate) async fn sign_in_access(
    state: &AppState,
    id: i64,
    is_superuser: bool,
) -> Result<(), super::access::AccessRefused> {
    let rule = state.config.access.rule();
    let mut ext = axum::http::Extensions::new();
    let refused = match admin_access(rule, is_superuser, Some(id), &mut ext, &state.pool).await {
        Ok(_) => return Ok(()),
        Err(refused) => refused,
    };
    let source = crate::orm::audit::AuditSource::User { id: id.to_string() };
    account_audit_as(state, id, source, "sign_in_refused").await;
    Err(refused)
}

/// A non-superuser admin user, held to their staff grants.
#[cfg(feature = "admin-staff")]
fn staff_login(user_id: Option<i64>) -> Option<super::access::SignedIn> {
    let id = crate::core::UserId::new(user_id?);
    Some(super::access::SignedIn::Staff(
        crate::auth::grants::Holder::AdminUser(id),
    ))
}

/// Without `admin-staff` only superusers sign in.
#[cfg(not(feature = "admin-staff"))]
fn staff_login(_: Option<i64>) -> Option<super::access::SignedIn> {
    None
}

/// A grant read that failed: 503, naming the migration when the staff tables are missing.
#[cfg(feature = "admin-staff")]
fn unavailable(e: &crate::auth::grants::ReadError) -> Response {
    let missing = match e {
        crate::auth::grants::ReadError::Exec(e) => super::errors::missing_table(e),
        #[allow(unreachable_patterns)]
        _ => None,
    };
    match missing {
        Some(table) => tracing::error!(
            target: "rustango::admin",
            table = %table,
            "the admin-staff tables are missing: run `migrate` (system app `rustango_admin_staff`)",
        ),
        None => tracing::error!(target: "rustango::admin", error = %e, "admin access unreadable"),
    }
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "admin temporarily unavailable",
    )
        .into_response()
}

/// The browser-facing URL of an inner `uri` under `prefix`. The inner root
/// `/` maps to the bare prefix: the router has no `{prefix}/` route.
fn nested_target(prefix: &str, uri: &axum::http::Uri) -> String {
    let tail = uri.path_and_query().map_or(uri.path(), |pq| pq.as_str());
    match tail.strip_prefix('/') {
        Some(rest) if !prefix.is_empty() && (rest.is_empty() || rest.starts_with('?')) => {
            format!("{prefix}{rest}")
        }
        _ => format!("{prefix}{tail}"),
    }
}

impl SessionGate {
    /// Whether the cookies carry `Secure`, asked per request like
    /// `Config::secure_cookies`.
    fn secure_cookies(&self) -> bool {
        self.secure_cookies
            .unwrap_or_else(crate::auth::signed_cookie::secure_cookies)
    }

    /// The login page. A GET of `wanted`, the path as the browser sees it, goes
    /// along as `?next` when a sign-in may land there; `why` is told to the user.
    /// A script's request keeps the dead cookie, so the next page load still
    /// learns the reason.
    fn login_redirect(
        &self,
        request: &Request<Body>,
        wanted: &str,
        why: Option<Ended>,
    ) -> Response {
        let next = (request.method() == axum::http::Method::GET)
            .then(|| {
                crate::http::local_path::login_next(
                    Some(wanted),
                    &self.login_path,
                    &self.logout_path,
                )
            })
            .flatten();
        let query: Vec<String> = next
            .iter()
            .map(|n| format!("next={}", crate::http::url_codec::url_encode(n)))
            .chain(why.map(|Ended::Idle| format!("{ENDED_KEY}={ENDED_IDLE}")))
            .collect();
        let to = if query.is_empty() {
            self.login_path.clone()
        } else {
            format!("{}?{}", self.login_path, query.join("&"))
        };
        let mut resp = Redirect::to(&to).into_response();
        if why.is_some() && crate::http::error_pages::is_page_load(request.headers()) {
            if let Some(gone) = session::set_cookie("", self.secure_cookies()) {
                resp.headers_mut().append(header::SET_COOKIE, gone);
            }
        }
        resp
    }

    /// Stamp activity now on the session cookie, unless the handler set its own.
    fn renew(&self, resp: &mut Response, renewal: &Renewal) {
        if sets_cookie(resp.headers(), SESSION_COOKIE) {
            return;
        }
        let renewed = session::touched(&self.secret, &renewal.cookie, renewal.limit)
            .and_then(|v| session::set_cookie(&v, self.secure_cookies()));
        if let Some(cookie) = renewed {
            resp.headers_mut().append(header::SET_COOKIE, cookie);
        }
    }
}

/// 403 page for a session the access rule refused. No sidebar: rendering
/// the chrome needs this same gate to have passed. The body offers a sign-out.
fn forbidden_page(
    session: &AdminSession,
    refused: &super::access::AccessRefused,
    logout_path: &str,
    static_url: &str,
) -> Response {
    // `/logout` sits behind the CSRF layer.
    let mut ctx = serde_json::json!({
        "username": session.username,
        "reason": refused.message(),
        "logout_path": logout_path,
        "static_url": static_url,
        "csrf_input": super::helpers::current_csrf_input(),
    });
    crate::styles::insert_vars(&mut ctx, crate::styles::linked_vars(static_url));
    // Its sign-out form beats a generic error page.
    (
        StatusCode::FORBIDDEN,
        crate::http::error_pages::KeepBody,
        Html(render_template("forbidden.html", ctx)),
    )
        .into_response()
}

fn cookie_value(req: &Request<Body>) -> Option<&str> {
    crate::http::cookies::cookie_from_headers(req.headers(), SESSION_COOKIE)
}

/// Outcome of the gate's per-request liveness lookup.
enum GateCheck {
    /// Row found and the session survives. Carries the live `is_superuser`,
    /// so the gate does not trust the cookie's copy, and the logout cut-off.
    Live {
        is_superuser: bool,
        sessions_revoked_at: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// Force a re-login: password changed, logged out, user deleted, or
    /// account deactivated.
    Reject,
    /// The live state could not be read; the caller fails closed.
    DbError(crate::sql::ExecError),
}

/// The row's logout cut-off; `Err` when it is set but unreadable.
fn sessions_revoked_at(
    row: &serde_json::Value,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, ()> {
    match row.get(crate::auth::signed_cookie::SESSIONS_REVOKED_AT) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| Some(d.with_timezone(&chrono::Utc)))
            .ok_or(()),
    }
}

/// Re-read the user's live state in one lookup: the password
/// fingerprint and logout cut-off, which reject cookies minted before a
/// password change or logout, plus live `active` and `is_superuser`.
async fn live_check(
    pool: &crate::sql::Pool,
    secret: &AdminSessionSecret,
    user_id: i64,
    cookie: &session::CookieAuth,
) -> GateCheck {
    let fields: Vec<&'static crate::core::FieldSchema> = AdminUser::SCHEMA.fields.iter().collect();
    let select = SelectQuery::by_pk(AdminUser::SCHEMA, "id", SqlValue::I64(user_id));
    match crate::sql::select_one_row_as_json(&select, &fields, pool).await {
        Ok(Some(row)) => {
            let current = row
                .get("password_hash")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let Ok(revoked_at) = sessions_revoked_at(&row) else {
                return GateCheck::Reject;
            };
            if !crate::auth::signed_cookie::session_survives(
                secret,
                &cookie.auth_hash,
                cookie.iat,
                current,
                None,
                revoked_at,
            ) {
                return GateCheck::Reject; // password changed or logged out since login
            }
            // `active` defaults to true, as in the login check, so a
            // missing or null column does not lock everyone out. A real
            // `false` revokes the session.
            let active = row.get("active").and_then(|v| v.as_bool()).unwrap_or(true);
            if !active {
                return GateCheck::Reject;
            }
            let is_superuser = row
                .get("is_superuser")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            GateCheck::Live {
                is_superuser,
                sessions_revoked_at: revoked_at,
            }
        }
        Ok(None) => GateCheck::Reject, // user deleted
        Err(e) => GateCheck::DbError(e),
    }
}

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use super::*;
    use crate::sql::PgPool;
    use crate::sql::Pool;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    #[test]
    fn nested_root_target_has_no_trailing_slash() {
        let t = |p: &str, u: &str| nested_target(p, &u.parse().unwrap());
        assert_eq!(t("/admin", "/"), "/admin");
        assert_eq!(t("/admin", "/?page=2"), "/admin?page=2");
        assert_eq!(t("/admin", "/posts/"), "/admin/posts/");
        assert_eq!(t("/admin", "/posts?x=1"), "/admin/posts?x=1");
        assert_eq!(t("", "/"), "/");
    }

    // A lazily-connected pool. These tests exercise the CSRF gate,
    // which runs before any DB access, so the pool is never queried.
    fn test_state() -> AppState {
        let pool = Pool::Postgres(
            PgPool::connect_lazy("postgres://_:_@127.0.0.1:1/_unused")
                .expect("connect_lazy never fails"),
        );
        let mut config = super::super::urls::Config::default();
        config.session_secret = Some(crate::auth::signed_cookie::SessionSecret::from_bytes(
            vec![7u8; 32],
        ));
        AppState::new(
            pool,
            Arc::new(config),
            super::super::access::AdminGrant::none(),
        )
    }

    /// The TOTP page links only the stylesheet the admin serves.
    #[cfg(feature = "totp")]
    #[tokio::test]
    async fn totp_page_links_the_served_stylesheet() {
        let state = test_state();
        let html = render_totp_enroll(&state, false, "S", "otpauth://x", None, None);
        assert!(html.contains("Two-factor"), "{html}");
        let link = format!(
            r#"<link rel="stylesheet" href="{}/theme.css?v={}">"#,
            state.config.static_url,
            crate::styles::assets::version()
        );
        assert!(html.contains(&link), "{html}");
        assert_eq!(html.matches(r#"rel="stylesheet""#).count(), 1, "{html}");
    }

    #[tokio::test]
    async fn get_login_seeds_csrf_cookie_and_form_token() {
        let resp = public_router(test_state())
            .oneshot(
                Request::builder()
                    .uri("/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .expect("GET should seed a CSRF cookie")
            .to_str()
            .unwrap();
        assert!(set_cookie.contains("rustango_csrf="), "{set_cookie}");
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(
            body.contains(r#"name="_csrf""#),
            "form must carry the token"
        );
    }

    #[tokio::test]
    async fn post_login_without_csrf_token_is_rejected() {
        let resp = public_router(test_state())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("username=alice&password=secret"))
                    .unwrap(),
            )
            .await
            .unwrap();
        // Re-render (200), not a 303 redirect, and no session cookie.
        assert_eq!(resp.status(), StatusCode::OK);
        let issued_session = resp.headers().get_all(header::SET_COOKIE).iter().any(|c| {
            c.to_str()
                .map(|s| s.contains(SESSION_COOKIE))
                .unwrap_or(false)
        });
        assert!(
            !issued_session,
            "a CSRF-less POST must not establish a session"
        );
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("try again"));
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod outer_csrf_tests {
    use super::*;
    use crate::forms::csrf::{with_config, CsrfConfig};
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    /// Under a custom cookie name the GET seeds that cookie and
    /// the POST passes both the outer layer and the login check.
    #[tokio::test]
    async fn login_round_trip_uses_the_outer_layers_cookie() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        // The lookup must find no row, not fail: a DB error is a 503.
        crate::testkit::create_tables_for::<AdminUser>(&pool)
            .await
            .unwrap();
        let mut config = super::super::urls::Config::default();
        config.session_secret = Some(crate::auth::signed_cookie::SessionSecret::from_bytes(
            vec![7u8; 32],
        ));
        let state = AppState::new(
            pool,
            Arc::new(config),
            super::super::access::AdminGrant::none(),
        );
        let app = public_router(state).layer(with_config(CsrfConfig {
            cookie_name: "outer_csrf".into(),
            ..CsrfConfig::default()
        }));

        let get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookies: Vec<String> = get
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|c| c.to_str().unwrap().split(';').next().unwrap().to_owned())
            .collect();
        assert_eq!(cookies.len(), 1, "{cookies:?}");
        assert!(cookies[0].starts_with("outer_csrf="), "{cookies:?}");
        let body = axum::body::to_bytes(get.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        let token = body
            .split(r#"name="_csrf" value=""#)
            .nth(1)
            .and_then(|r| r.split('"').next())
            .expect("form token")
            .to_owned();

        let post = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::COOKIE, cookies.join("; "))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "username=nobody&password=wrong&_csrf={token}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post.status(), StatusCode::OK);
        let body = axum::body::to_bytes(post.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("Invalid credentials."), "{body}");
        assert!(body.contains(r#"value="nobody""#), "{body}");
        assert!(!body.contains(r#"value="wrong""#), "{body}");
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::*;

    /// The 403 page signs out under the admin prefix.
    #[tokio::test]
    async fn forbidden_page_signs_out_under_the_prefix() {
        let session = AdminSession::new(1, "u", false);
        let refused = super::super::access::AccessRefused::by_rule(
            super::super::access::ConsoleAccess::SuperusersOnly,
        );
        let res = forbidden_page(&session, &refused, "/adm/logout", "/adm/__static__");
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains(r#"action="/adm/logout""#), "{body}");
    }

    /// Its inline style carries the request's CSP nonce.
    #[tokio::test]
    async fn forbidden_page_style_carries_the_nonce() {
        let session = AdminSession::new(1, "u", false);
        let nonce = crate::testkit::secrets::password("nonce");
        let res = crate::middleware::csp_nonce::scoped(&nonce, async {
            forbidden_page(
                &session,
                &super::super::access::AccessRefused::by_rule(
                    super::super::access::ConsoleAccess::SuperusersOnly,
                ),
                "/logout",
                "/__static__",
            )
        })
        .await;
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        crate::testkit::assert_strict_csp_html(&String::from_utf8_lossy(&body), &nonce, "403 page");
    }
}
