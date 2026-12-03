//! Error text a client may see: the opaque bodies, and whether a
//! deployment opted in to disclosing the real cause. Reads env vars only,
//! so every layer can use it.

use std::fmt;

/// Fixed body text for a 5xx whose real cause must stay private.
///
/// Only the ViewSet and `into_response` use the 5xx helpers, so a
/// build without `admin` or `tenancy` has no caller. The item stays
/// compiled rather than `#[cfg]`-ed away, so widening a caller's gate
/// cannot turn it into a missing item; the `allow` keeps
/// `-D warnings` green in those builds.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) const OPAQUE_SERVER_ERROR: &str = "internal server error";

/// Env var that opts a deployment **in** to publishing error detail.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) const DISCLOSE_ENV: &str = "RUSTANGO_DISCLOSE_ERRORS";

/// `true` when a 5xx body may carry the real error text.
///
/// **Defaults to `false`.** Only a truthy `RUSTANGO_DISCLOSE_ERRORS`
/// turns it on.
///
/// It must stay separate from `debug_details_enabled`, which asks
/// whether to draw the dev error overlay and is on by default outside
/// prod. That is fine for a local overlay and wrong for what an
/// unauthenticated client receives.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) fn disclose_server_errors() -> bool {
    std::env::var(DISCLOSE_ENV).is_ok_and(|raw| crate::env::parse_flag(&raw) == Some(true))
}

/// `true` when this process should serve the dev template-error
/// overlay: `RUSTANGO_TEMPLATE_DEBUG` if set, else whenever
/// `RUSTANGO_ENV` is not prod.
///
/// It lives here, not in `template_debug`, because that module is
/// gated on `_tera` and this reads env vars only. It does **not**
/// decide the 5xx body; see [`disclose_server_errors`] for that.
#[cfg_attr(
    not(any(feature = "admin", feature = "tenancy", feature = "_tera")),
    allow(dead_code)
)]
pub(crate) fn debug_details_enabled() -> bool {
    // Any other value falls through to `RUSTANGO_ENV`.
    if let Some(flag) = std::env::var("RUSTANGO_TEMPLATE_DEBUG")
        .ok()
        .and_then(|raw| crate::env::parse_flag(&raw))
    {
        return flag;
    }
    !crate::env::is_prod_tier(&crate::env::tier_from_env())
}

/// Body text for a 5xx. It always logs `e`, and returns the text to
/// the client only when [`disclose_server_errors`] says so.
///
/// A driver error names tables, constraints, columns and often the
/// database host. Handing that to an unauthenticated client on every
/// 500 leaks the schema. The operator still reads the full text, in
/// the log.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) fn server_error_body(context: &str, e: &dyn fmt::Display) -> String {
    tracing::error!(target: "rustango::error", context, error = %e, "server error");
    if disclose_server_errors() {
        e.to_string()
    } else {
        OPAQUE_SERVER_ERROR.to_owned()
    }
}

/// Body text for a request the **client** got wrong. It withholds
/// the cause the same way [`server_error_body`] does.
///
/// `client_caused` picks the log level, and you must pick it
/// honestly. A constraint violation is the client's doing, so `true`
/// logs at `warn` and keeps a flood of bad requests out of the error
/// log. A pool timeout on the same path is not, and logging it at
/// `warn` would hide an outage. **When in doubt pass `false`.**
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) fn client_error_body(
    context: &str,
    e: &dyn fmt::Display,
    client_caused: bool,
) -> String {
    if client_caused {
        tracing::warn!(target: "rustango::error", context, error = %e, "rejected request");
    } else {
        tracing::error!(target: "rustango::error", context, error = %e, "server error");
    }
    if disclose_server_errors() {
        e.to_string()
    } else {
        OPAQUE_CLIENT_ERROR.to_owned()
    }
}

/// Fixed body text for a 4xx. Separate from [`OPAQUE_SERVER_ERROR`]
/// because "internal server error" on a 400 would be untrue.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) const OPAQUE_CLIENT_ERROR: &str = "request rejected";
