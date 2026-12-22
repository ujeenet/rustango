use std::sync::Once;

use opentelemetry::trace::TraceContextExt as _;
use rustango::orm::signals::auth::{
    connect_user_logged_in, connect_user_login_failed, AuthFailureReason,
};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use super::part_span;

/// Send a short `login` span for each sign-in, good or refused, on every login
/// page rustango has. Call it once, after [`init`](crate::init); a second call
/// does nothing.
///
/// It holds `login.result` (`ok` or `failed`), `login.reason` and
/// `login.source`, such as `admin`. Never the name, the address or the path.
pub fn trace_logins() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        connect_user_logged_in(|ctx| async move { login(ctx.source, None) });
        connect_user_login_failed(|ctx| async move { login(ctx.source, Some(ctx.reason)) });
    });
}

/// rustango calls it inside the login's request, so that is the parent.
fn login(source: &'static str, refused: Option<AuthFailureReason>) {
    let span = part_span!("login", "internal", "login");
    span.set_attribute("login.source", source);
    span.set_attribute("login.result", refused.map_or("ok", |_| "failed"));
    if let Some(reason) = refused {
        span.set_attribute("login.reason", word(reason));
    }
    // Here, not on close: closing would add the layer's own timings.
    span.context().span().end();
}

fn word(reason: AuthFailureReason) -> &'static str {
    match reason {
        AuthFailureReason::InvalidCredentials => "invalid_credentials",
        AuthFailureReason::Inactive => "inactive",
        AuthFailureReason::Locked => "locked",
        AuthFailureReason::NoAccess => "no_access",
        _ => "other",
    }
}
