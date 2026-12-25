//! What SSO decides outside the sign-in itself: whether a user may use a
//! password, and when an idle SSO-made tenant account is switched off.
//!
//! `sso_only` covers password logins only. API keys and MCP agent secrets
//! are separate credentials and keep working.

use std::collections::HashMap;

use crate::core::SqlValue;
use crate::query::QuerySet;
use crate::sql::{sqlx, ExecError, Pool};

use super::link::{LinkSource, SsoLink};
use super::policy::Lifecycle;
use super::provider::{load_rows, read_lifecycle, SsoProvider};

/// The rules of a link whose provider row is gone: `sso_only`, until an
/// admin removes the link.
const GONE: Lifecycle = Lifecycle {
    sso_only: true,
    auto_deactivate_after_days: None,
    session_ttl_secs: None,
    superuser_session_ttl_secs: None,
};

/// Whether this tenant's SSO rules let `user` sign in with a password, or
/// reset or set one. Call it only after a right password, so the refusal
/// reads as a wrong one; its reads are not timing-hidden.
///
/// A superuser follows only `password_login`, and when the settings cannot
/// be read still gets in (break-glass); for anyone else `sso_only`
/// (tenant-wide, or on a provider they are linked through, even a disabled
/// or deleted one) refuses. `registry` reads shared providers; without it a
/// user linked through one is refused. Any other unreadable rule refuses.
#[cfg(feature = "tenancy")]
pub async fn password_login_allowed(
    pool: &Pool,
    registry: Option<&Pool>,
    user: &crate::auth::User,
) -> bool {
    // Already logged by `unread`.
    password_rules(pool, registry, user).await.unwrap_or(false)
}

/// [`password_login_allowed`], with rules that cannot be read as an error: a
/// login answers "try again" for it and counts no failure.
#[cfg(feature = "tenancy")]
pub(crate) async fn password_rules(
    pool: &Pool,
    registry: Option<&Pool>,
    user: &crate::auth::User,
) -> Result<bool, ExecError> {
    let settings = match super::policy::TenantSettings::load(pool).await {
        Ok(s) => s,
        Err(e) if user.is_superuser => {
            tracing::error!(target: "rustango::sso", "tenant SSO settings unreadable, only superusers use a password: {e}");
            return Ok(true);
        }
        Err(e) => return Err(unread("tenant SSO settings", &e)),
    };
    if !settings.password_allowed(user.is_superuser) {
        return Ok(false);
    }
    if user.is_superuser {
        return Ok(true);
    }
    let Some(&user_id) = user.id.get() else {
        return Ok(false);
    };
    // A sign-up waiting for approval stays out whatever `active` says.
    if super::policy::signup::is_pending(pool, user_id)
        .await
        .map_err(|e| unread("pending sign-ups", &e))?
    {
        return Ok(false);
    }
    let sources = [LinkSource::Tenant, LinkSource::Shared];
    let only = sso_only(pool, registry, user_id, &sources)
        .await
        .map_err(|e| unread("SSO rules", &e))?;
    Ok(!only)
}

/// [`password_rules`] for a bare-admin user: a non-superuser linked
/// through an `sso_only` provider is refused.
#[cfg(feature = "admin")]
pub(crate) async fn admin_password_rules(
    pool: &Pool,
    user_id: i64,
    superuser: bool,
) -> Result<bool, ExecError> {
    if superuser {
        return Ok(true);
    }
    let only = sso_only(pool, None, user_id, &[LinkSource::Admin])
        .await
        .map_err(|e| unread("SSO rules", &e))?;
    Ok(!only)
}

/// Rules that could not be read, as an outage: the caller answers `503`.
fn unread(what: &str, e: &dyn std::fmt::Display) -> ExecError {
    tracing::error!(target: "rustango::sso", "{what} unreadable, password refused: {e}");
    ExecError::Driver(sqlx::Error::Io(std::io::Error::other(format!(
        "{what} unreadable: {e}"
    ))))
}

/// `(source, provider id)` of each of `user_id`'s links. A missing table holds none.
async fn links_of(pool: &Pool, user_id: i64) -> Result<Vec<(String, i64)>, String> {
    let rows = match QuerySet::<SsoLink>::new()
        .filter("user_id", user_id)
        .only(&["provider_source", "provider_id"])
        .fetch(pool)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            return match crate::migrate::try_table_exists_here(pool, "rustango_sso_links").await {
                Ok(false) => Ok(Vec::new()),
                _ => Err(format!("links: {e}")),
            }
        }
    };
    Ok(rows
        .iter()
        .map(|r| (text(r, "provider_source"), int(r, "provider_id")))
        .collect())
}

fn text(r: &HashMap<String, SqlValue>, c: &str) -> String {
    match r.get(c) {
        Some(SqlValue::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn int(r: &HashMap<String, SqlValue>, c: &str) -> i64 {
    match r.get(c) {
        Some(SqlValue::I64(n)) => *n,
        Some(SqlValue::I32(n)) => i64::from(*n),
        _ => 0,
    }
}

/// The rules of the provider a link points at, enabled or not, with a
/// tenant override of a shared one. A deleted provider is [`GONE`].
/// `None`: the link names no provider (app links).
async fn provider_rules(
    pool: &Pool,
    registry: Option<&Pool>,
    source: &str,
    id: i64,
) -> Result<Option<Lifecycle>, String> {
    if source == LinkSource::Tenant.as_str() || source == LinkSource::Admin.as_str() {
        let rows = load_rows(QuerySet::<SsoProvider>::new().filter("id", id), pool)
            .await
            .map_err(|e| e.to_string())?;
        if rows.is_empty() {
            return Ok(Some(GONE));
        }
        return read_lifecycle::<SsoProvider>(pool, id)
            .await
            .map(Some)
            .map_err(|e| e.0);
    }
    if source == LinkSource::Shared.as_str() {
        return shared_rules(pool, registry, id).await;
    }
    Ok(None)
}

#[cfg(feature = "tenancy")]
async fn shared_rules(
    pool: &Pool,
    registry: Option<&Pool>,
    id: i64,
) -> Result<Option<Lifecycle>, String> {
    use crate::tenancy::sso::SharedSsoProvider;
    let registry = registry.ok_or("a shared provider needs the registry to read")?;
    let rows = load_rows(
        QuerySet::<SharedSsoProvider>::new().filter("id", id),
        registry,
    )
    .await
    .map_err(|e| e.to_string())?;
    let Some(row) = rows.first() else {
        return Ok(Some(GONE));
    };
    let own = read_lifecycle::<SharedSsoProvider>(registry, id)
        .await
        .map_err(|e| e.0)?;
    let key = super::link::ProviderKey::for_row(
        LinkSource::Shared,
        row.id,
        &row.kind,
        row.issuer_url.as_deref(),
    );
    let tenant = super::policy::SharedOverride::load(pool, &key, &row.slug)
        .await
        .map_err(|e| e.0)?;
    Ok(Some(match tenant {
        Some(ov) => own.tighten(ov.lifecycle),
        None => own,
    }))
}

#[cfg(not(feature = "tenancy"))]
async fn shared_rules(_: &Pool, _: Option<&Pool>, _: i64) -> Result<Option<Lifecycle>, String> {
    // No shared provider signs anyone in in this build.
    Ok(None)
}

/// Whether `user_id` is linked, through one of `sources`, to an `sso_only` provider.
async fn sso_only(
    pool: &Pool,
    registry: Option<&Pool>,
    user_id: i64,
    sources: &[LinkSource],
) -> Result<bool, String> {
    for (source, id) in links_of(pool, user_id).await? {
        if !sources.iter().any(|s| s.as_str() == source) {
            continue;
        }
        // Without the registry a shared provider's rule is unknown: refuse.
        if cfg!(feature = "tenancy") && registry.is_none() && source == LinkSource::Shared.as_str()
        {
            return Ok(true);
        }
        if provider_rules(pool, registry, &source, id)
            .await?
            .is_some_and(|l| l.sso_only)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What one [`deactivate_idle`] run did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct IdleSweep {
    /// The users switched off.
    pub deactivated: Vec<i64>,
    /// Users skipped on a read or write error; the next run retries them.
    pub failed: usize,
}

/// `days` before `now`; `None` when that falls outside the calendar.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
fn idle_cutoff(
    now: chrono::DateTime<chrono::Utc>,
    days: i32,
) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::TimeDelta::try_days(i64::from(days)).and_then(|d| now.checked_sub_signed(d))
}

/// Switch off tenant users whose every link was made by SSO sign-up and
/// has not been used for its provider's `auto_deactivate_after_days`, and
/// who cannot use a password here ([`password_login_allowed`]): `active`
/// goes false and their sessions end. Never a superuser, nor a user with a
/// link an admin made. The write re-checks that no link was used since.
/// A link through a shared provider is read through `registry`; without it
/// that user is left alone. One user's error skips only that user.
///
/// # Errors
/// The links or the tenant settings could not be read.
#[cfg(feature = "tenancy")]
pub async fn deactivate_idle(pool: &Pool, registry: Option<&Pool>) -> Result<IdleSweep, String> {
    use crate::auth::User;
    use crate::sql::FetcherPool as _;
    let links = match SsoLink::objects().fetch(pool).await {
        Ok(l) => l,
        Err(e) => {
            return match crate::migrate::try_table_exists_here(pool, "rustango_sso_links").await {
                Ok(false) => Ok(IdleSweep::default()),
                _ => Err(format!("links: {e}")),
            }
        }
    };
    // An unreadable settings row would read as "no passwords": stop instead.
    let settings = super::policy::TenantSettings::load(pool)
        .await
        .map_err(|e| format!("settings: {e}"))?;
    let mut by_user: HashMap<i64, Vec<&SsoLink>> = HashMap::new();
    for l in &links {
        by_user.entry(l.user_id).or_default().push(l);
    }
    let now = chrono::Utc::now();
    let mut rules: HashMap<(String, i64), Option<Lifecycle>> = HashMap::new();
    // Each idle user with the earliest cutoff among its links, and whether
    // a provider it is linked through is `sso_only`.
    let mut idle: HashMap<i64, (chrono::DateTime<chrono::Utc>, bool)> = HashMap::new();
    'users: for (user_id, links) in by_user {
        let mut earliest = now;
        let mut sso_only = false;
        for l in &links {
            if !l.provisioned {
                continue 'users;
            }
            let key = (l.provider_source.clone(), l.provider_id);
            let rule = match rules.get(&key) {
                Some(r) => *r,
                None => {
                    let r = provider_rules(pool, registry, &key.0, key.1)
                        .await
                        .unwrap_or_else(|e| {
                            tracing::warn!(target: "rustango::sso", user_id, "idle check skipped: {e}");
                            None
                        });
                    rules.insert(key, r);
                    r
                }
            };
            let Some(days) = rule.and_then(|r| r.auto_deactivate_after_days) else {
                continue 'users;
            };
            let Some(cutoff) = idle_cutoff(now, days) else {
                // Past the calendar: never idle. Validation caps the days.
                tracing::warn!(target: "rustango::sso", user_id, days, "idle check skipped: days out of range");
                continue 'users;
            };
            let last = l.last_used_at.or_else(|| l.created_at.get().copied());
            if last.is_none_or(|at| at >= cutoff) {
                continue 'users;
            }
            earliest = earliest.min(cutoff);
            // As `password_login_allowed`: only tenant and shared links count.
            sso_only |= rule.is_some_and(|r| r.sso_only)
                && [LinkSource::Tenant, LinkSource::Shared]
                    .iter()
                    .any(|s| s.as_str() == l.provider_source);
        }
        idle.insert(user_id, (earliest, sso_only));
    }
    let mut out = IdleSweep::default();
    let ids: Vec<i64> = idle.keys().copied().collect();
    for chunk in ids.chunks(crate::query::list_params::MAX_IN_VALUES) {
        let list = chunk.iter().copied().map(SqlValue::I64).collect();
        let users = match User::objects()
            .filter("id__in", SqlValue::List(list))
            .filter("is_superuser", false)
            .filter("active", true)
            .fetch(pool)
            .await
        {
            Ok(u) => u,
            Err(e) => {
                tracing::error!(target: "rustango::sso", error = %e, "idle users unreadable, skipped");
                out.failed += chunk.len();
                continue;
            }
        };
        for user in users {
            let Some(&user_id) = user.id.get() else {
                continue;
            };
            let Some(&(cutoff, sso_only)) = idle.get(&user_id) else {
                continue;
            };
            // A user who may still use a password is not SSO-only: leave it.
            if settings.password_allowed(false) && !sso_only {
                continue;
            }
            match deactivate(pool, user_id, cutoff, now).await {
                Ok(true) => out.deactivated.push(user_id),
                Ok(false) => {}
                Err(e) => {
                    tracing::error!(target: "rustango::sso", user_id, "idle deactivation failed: {e}");
                    out.failed += 1;
                }
            }
        }
    }
    Ok(out)
}

/// Switch off `user_id` unless one of its links was used since `cutoff`;
/// audit it. `false`: nothing changed. Inside an `atomic` block both run
/// when the block ends, and the user counts as changed.
#[cfg(feature = "tenancy")]
async fn deactivate(
    pool: &Pool,
    user_id: i64,
    cutoff: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool, String> {
    use crate::auth::User;
    use crate::sql::UpdaterPool as _;
    let used_since = SsoLink::objects()
        .filter("user_id", user_id)
        .filter("last_used_at__gte", cutoff)
        .values_list_flat("user_id")
        .compile()
        .map_err(|e| e.to_string())?;
    let deactivate = User::objects()
        .filter("id", user_id)
        .filter("is_superuser", false)
        .filter("active", true)
        .where_not_in_subquery("id", used_since)
        .update()
        .set("active", false)
        .set("sessions_revoked_at", now);
    // Commits with its audit row, whatever block the caller runs.
    let pool = pool.clone();
    let step = async move {
        let n = deactivate
            .execute(&pool)
            .await
            .map_err(|e| format!("deactivate user {user_id}: {e}"))?;
        if n == 0 {
            return Ok::<_, String>(false);
        }
        let entry = crate::orm::audit::PendingEntry::new(
            "rustango_users",
            user_id.to_string(),
            crate::orm::audit::AuditOp::Action,
            crate::orm::audit::AuditSource::Custom("sso".into()),
            serde_json::json!({"event": "sso_deactivated_idle", "active": false}),
        );
        if let Err(e) = crate::orm::audit::emit_security(&pool, &entry).await {
            tracing::error!(target: "rustango::sso", user_id, error = %e, "an idle deactivation was NOT written to the audit log");
        }
        Ok(true)
    };
    Ok(crate::sql::outside_atomic(step).await?.unwrap_or(true))
}

#[cfg(test)]
mod tests {
    /// A huge day count is no cutoff, not a panic that stops the sweep.
    #[test]
    fn an_out_of_range_day_count_has_no_cutoff() {
        let now = chrono::Utc::now();
        assert_eq!(super::idle_cutoff(now, i32::MAX), None);
        let month = super::idle_cutoff(now, 30).unwrap();
        assert_eq!(now - month, chrono::TimeDelta::days(30));
    }

    /// A shared `sso_only` provider refuses passwords in every build that signs
    /// members in through one, `admin-sso` or not.
    #[cfg(all(feature = "tenancy", feature = "sqlite"))]
    #[tokio::test]
    async fn a_shared_sso_only_provider_refuses_passwords() {
        use super::{password_login_allowed, Pool, SsoLink};
        use crate::auth::sso::link::{create_link, ProviderKey};
        use crate::auth::sso::LinkSource;
        use crate::tenancy::sso::SharedSsoProvider;
        use crate::testkit::create_tables_for;
        std::env::set_var("RUSTANGO_SECRET_KEY", "sso-lifecycle-test-key");
        let (dir, pools) = (tempfile::tempdir().unwrap(), ["tenant", "registry"]);
        let [tenant, registry] =
            pools.map(|name| format!("sqlite://{}?mode=rwc", dir.path().join(name).display()));
        let tenant = Pool::connect(&tenant).await.unwrap();
        let registry = Pool::connect(&registry).await.unwrap();
        create_tables_for::<crate::auth::User>(&tenant)
            .await
            .unwrap();
        create_tables_for::<SsoLink>(&tenant).await.unwrap();
        create_tables_for::<SharedSsoProvider>(&registry)
            .await
            .unwrap();
        let mut user = crate::testkit::user();
        user.insert(&tenant).await.unwrap();
        let mut shared = SharedSsoProvider::new("corp", "oidc", "cid", "s3cret");
        shared.issuer_url = Some("https://idp.example".into());
        shared.sso_only = true;
        shared.insert(&registry).await.unwrap();
        let key = ProviderKey::for_row(
            LinkSource::Shared,
            *shared.id.get().unwrap(),
            &shared.kind,
            shared.issuer_url.as_deref(),
        );
        assert!(password_login_allowed(&tenant, Some(&registry), &user).await);
        create_link(&tenant, &key, "sub-1", *user.id.get().unwrap())
            .await
            .unwrap();
        assert!(!password_login_allowed(&tenant, Some(&registry), &user).await);
        // Without the registry the rule is unknown.
        assert!(!password_login_allowed(&tenant, None, &user).await);
    }
}
