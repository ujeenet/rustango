//! One "New tenant" form makes one tenant, however often it is sent: the
//! page's hidden token becomes the run's idempotency key.

use std::collections::HashMap;

use crate::sql::Pool;

use super::provision_store::{self as store, RunState};
use super::TenancyError;

/// The hidden input's name.
pub(crate) const FIELD: &str = "form_token";

/// A new token, one per rendered form.
pub(crate) fn token() -> String {
    crate::crypto::random::token_b64url(16)
}

/// The idempotency key of a submit; `None` for a post without a token. The
/// name and the slug count, so Back and another name is a new tenant.
pub(crate) fn key(form: &HashMap<String, String>, name: &str) -> Option<String> {
    let field = |k: &str| form.get(k).map_or("", |v| v.trim());
    let token = Some(field(FIELD)).filter(|t| !t.is_empty())?;
    let sent = serde_json::json!([token, field(name), field("slug")]).to_string();
    Some(format!(
        "form:{}",
        crate::crypto::internal::sha256_hex(sent.as_bytes())
    ))
}

/// The run an earlier send of this form opened. `None` when there is none,
/// or it failed or died, so this send may start over.
///
/// # Errors
/// A registry read or write failure.
pub(crate) async fn earlier(
    registry: &Pool,
    key: Option<&str>,
) -> Result<Option<i64>, TenancyError> {
    let Some(key) = key else { return Ok(None) };
    let Some(run) = store::run_by_idempotency_key(registry, key).await? else {
        return Ok(None);
    };
    if store::release_for_retry(registry, &run, store::STALE_RUN_AFTER).await? {
        return Ok(None);
    }
    Ok(Some(run.id.require()?))
}

/// After a failed create: the run of a twin send that came first. Its key
/// is why this one could not open a run.
pub(crate) async fn twin(registry: &Pool, key: Option<&str>) -> Option<i64> {
    let run = store::run_by_idempotency_key(registry, key?).await.ok()??;
    (RunState::parse(&run.state) != RunState::Failed)
        .then(|| run.id.get().copied())
        .flatten()
}
