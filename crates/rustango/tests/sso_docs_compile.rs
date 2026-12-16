//! Backing test for `docs/sso.md`: its Rust examples, compiled against the
//! real API. Compile gate only; the behaviour is covered by the SSO tri suites.

#![cfg(all(feature = "tenancy", feature = "sso", feature = "signals"))]
#![allow(dead_code, clippy::unused_async)]

use axum::response::IntoResponse as _;
use rustango::auth::sso::policy::LoginPage;
use rustango::sql::Pool;

type Res = Result<(), Box<dyn std::error::Error>>;

// "Member (end-user) SSO": the router.
fn member_router() -> axum::Router {
    use rustango::tenancy::member_auth::{member_sso_router, MemberAuthConfig};

    member_sso_router(
        MemberAuthConfig::default()
            .with_login_base("/auth".into())
            .with_landing_url("/".into())
            .with_auto_provision(true)
            .with_session_ttl(7 * 24 * 60 * 60),
    )
}

// "Member (end-user) SSO": the extractor.
use rustango::tenancy::member_auth::CurrentMember;

async fn dashboard(CurrentMember(member): CurrentMember) -> impl axum::response::IntoResponse {
    match member {
        Some(user) => format!("Hi, {}", user.username),
        None => "Please sign in".to_owned(),
    }
}

// "Apps with their own frontend": the buttons.
async fn buttons(tenant_pool: &Pool, registry_pool: &Pool) -> Res {
    use rustango::tenancy::sso::list_providers;

    let staff = LoginPage::new("staff")?;
    let _buttons =
        list_providers(tenant_pool, Some(registry_pool), Some(staff), "/api/auth").await?;
    Ok(())
}

// "Apps with their own frontend": the router with a sign-in hook.
fn app_router() -> Res {
    use rustango::tenancy::member_auth::{member_sso_router, MemberAuthConfig, OnSignIn};

    let hook = OnSignIn::new(|s| async move {
        s.redirect_with_code("/login/sso-complete")
            .unwrap_or_else(|_| axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response())
    });
    let _sso = member_sso_router(
        MemberAuthConfig::default()
            .with_login_base("/api/auth".into())
            .with_page(LoginPage::new("staff")?)
            .with_shared_providers(true)
            .with_on_sign_in(Some(hook))
            .with_error_url(Some("/login".into())),
    );
    Ok(())
}

// "Apps with their own frontend": redeeming the code.
async fn complete(parts: &axum::http::request::Parts, code: String) -> Res {
    use rustango::tenancy::sso_handoff::redeem_app_code;

    let signed_in = redeem_app_code(parts, &code, LoginPage::new("staff")?).await?;
    let _ = (&signed_in.user, signed_in.clear_browser_cookie());
    Ok(())
}

// "Signals and the sign-up hook": the welcome mail.
async fn send_welcome(_to: &str, _tenant: Option<&str>, _waiting: bool) -> Result<(), String> {
    Ok(())
}

fn welcome() {
    use rustango::auth::sso::signals::{connect_sso_signed_up, SignupRoles, SsoSignedUpContext};

    connect_sso_signed_up(|ctx: SsoSignedUpContext| async move {
        let Some(to) = ctx.verified_email.clone() else {
            return;
        };
        let waiting = matches!(ctx.roles, SignupRoles::Held(_));
        if let Err(e) = send_welcome(&to, ctx.tenant.as_deref(), waiting).await {
            tracing::warn!(user_id = ctx.user_id, "welcome mail not sent: {e}");
        }
    });
}

// "Signals and the sign-up hook": the veto.
fn veto() -> Res {
    use rustango::auth::sso::hooks::{
        pre_sign_up_hook, set_pre_sign_up, SignUpVeto, DEFAULT_TIMEOUT,
    };

    const BLOCKED: SignUpVeto = SignUpVeto::new("blocked_domain");

    set_pre_sign_up(
        pre_sign_up_hook(|p| {
            Box::pin(async move {
                if p.email.as_str().ends_with("@example.net") {
                    return Err(BLOCKED);
                }
                Ok(())
            })
        }),
        DEFAULT_TIMEOUT,
    )?;
    Ok(())
}

#[test]
fn the_sso_page_examples_compile() {}
