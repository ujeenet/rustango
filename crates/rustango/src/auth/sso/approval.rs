//! Sign-up approval: an SSO sign-up under `signup_approval = required` waits,
//! inactive and with its roles held, until someone approves or rejects it.
//!
//! The pending row is the only source of truth: while it exists the user
//! cannot sign in, whatever `active` says. A decision first deletes that row
//! and needs exactly one deleted, so two racing decisions never both apply.

use crate::auth::permissions::UserId;
use crate::auth::sso::policy::{RoleNames, SsoPendingSignup};
use crate::auth::User;
use crate::core::tenant::TenantSlug;
use crate::core::Model as _;
use crate::sql::{FetcherTx as _, Pool};
use crate::tenancy::TenancyError;

/// The permission that approves or rejects sign-ups. Superusers always may.
pub const APPROVE_SIGNUP_CODENAME: &str = "sso.approve_signup";

/// What to do with a waiting sign-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignupDecision {
    /// Activate the user and grant the held roles.
    Approve,
    /// Delete the user and its links; the audit log keeps the record.
    Reject,
}

impl SignupDecision {
    /// `"approve"` or `"reject"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
        }
    }
}

/// Who decides.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Decider<'a> {
    /// A tenant user: a superuser, or a holder of [`APPROVE_SIGNUP_CODENAME`].
    User(&'a User),
    /// An operator impersonating the tenant: trusted.
    Operator(i64),
}

/// Who decided, for the signal and the audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecidedBy {
    User(i64),
    Operator(i64),
}

impl DecidedBy {
    fn token(self) -> String {
        match self {
            Self::User(id) => format!("user:{id}"),
            Self::Operator(id) => format!("operator:{id}"),
        }
    }
}

/// Why [`decide_signup`] did nothing.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DecideError {
    /// No sign-up of that user waits: decided already, or never pending.
    #[error("no sign-up waits for this user")]
    NotPending,
    /// The decider may not decide sign-ups.
    #[error("not allowed to decide sign-ups")]
    Forbidden,
    #[error(transparent)]
    Storage(#[from] TenancyError),
}

impl From<crate::sql::ExecError> for DecideError {
    fn from(e: crate::sql::ExecError) -> Self {
        Self::Storage(e.into())
    }
}

/// Whether `by` may decide sign-ups in `pool`'s tenant.
///
/// # Errors
/// The permission read failed.
pub async fn may_decide(pool: &Pool, by: Decider<'_>) -> Result<bool, TenancyError> {
    match by {
        Decider::Operator(_) => Ok(true),
        Decider::User(u) if !u.active => Ok(false),
        Decider::User(u) if u.is_superuser => Ok(true),
        Decider::User(u) => match u.id.get() {
            Some(&id) => {
                crate::auth::permissions::has_perm(UserId::new(id), APPROVE_SIGNUP_CODENAME, pool)
                    .await
            }
            None => Ok(false),
        },
    }
}

/// The sign-ups waiting in `pool`'s tenant, oldest first.
///
/// # Errors
/// The read failed; a table not yet migrated holds none.
pub async fn pending_signups(pool: &Pool) -> Result<Vec<SsoPendingSignup>, TenancyError> {
    use crate::sql::FetcherPool as _;
    match SsoPendingSignup::objects()
        .order_by(&[("requested_at", false), ("id", false)])
        .fetch(pool)
        .await
    {
        Ok(rows) => Ok(rows),
        Err(e) => match crate::migrate::try_table_exists_here(pool, SsoPendingSignup::SCHEMA.table)
            .await
        {
            Ok(false) => Ok(Vec::new()),
            _ => Err(e.into()),
        },
    }
}

/// Approve or reject `user_id`'s waiting sign-up, in one transaction.
///
/// Approve activates the user and grants the held roles that still exist.
/// Reject deletes the user and its SSO links. Either way the pending row
/// goes first, and only one of two racing decisions finds it.
///
/// # Errors
/// [`DecideError::Forbidden`] when `by` may not decide (checked here, on
/// every call); [`DecideError::NotPending`] when nothing waits;
/// [`DecideError::Storage`] on a driver error.
pub async fn decide_signup(
    pool: &Pool,
    tenant: Option<&TenantSlug>,
    by: Decider<'_>,
    user_id: i64,
    decision: SignupDecision,
) -> Result<(), DecideError> {
    if !may_decide(pool, by).await? {
        return Err(DecideError::Forbidden);
    }
    let by = match by {
        Decider::User(u) => DecidedBy::User(u.id.get().copied().unwrap_or(0)),
        Decider::Operator(id) => DecidedBy::Operator(id),
    };
    if by == DecidedBy::User(user_id) {
        return Err(DecideError::Forbidden);
    }
    let mut tx = crate::sql::write_tx(pool).await?;
    let Some(row) = SsoPendingSignup::objects()
        .filter("user_id", user_id)
        .fetch_tx(&mut tx)
        .await?
        .into_iter()
        .next()
    else {
        return Err(DecideError::NotPending);
    };
    // The guard: the row is ours only if this delete removed it.
    let gone = SsoPendingSignup::objects()
        .filter("user_id", user_id)
        .compile_delete()
        .map_err(crate::sql::ExecError::from)?;
    if crate::sql::delete_tx(&gone, &mut tx).await? != 1 {
        return Err(DecideError::NotPending);
    }
    let mut unknown = Vec::new();
    match decision {
        SignupDecision::Approve => {
            let on = User::objects()
                .filter("id", user_id)
                .update()
                .set("active", true)
                .compile()
                .map_err(crate::sql::ExecError::from)?;
            crate::sql::update_tx(&on, &mut tx).await?;
            let held = RoleNames::parse_opt(row.held_roles.as_deref()).unwrap_or_default();
            unknown = super::policy::signup::grant_held_tx(&mut tx, user_id, held.names()).await?;
        }
        SignupDecision::Reject => {
            let links = crate::auth::sso::SsoLink::objects()
                .filter("user_id", user_id)
                .exclude(
                    "provider_source",
                    crate::auth::sso::LinkSource::Admin.as_str(),
                )
                .compile_delete()
                .map_err(crate::sql::ExecError::from)?;
            crate::sql::delete_tx(&links, &mut tx).await?;
            let user = User::objects()
                .filter("id", user_id)
                .compile_delete()
                .map_err(crate::sql::ExecError::from)?;
            crate::sql::delete_tx(&user, &mut tx).await?;
        }
    }
    tx.commit().await?;
    audit(pool, &row, decision, by, &unknown).await;
    #[cfg(feature = "signals")]
    crate::orm::signals::sso::send_signup_decided(
        crate::orm::signals::sso::SsoSignupDecidedContext {
            tenant: tenant.map(|t| t.slug.clone()),
            user_id,
            decision,
            by,
            pool: pool.clone(),
        },
    );
    #[cfg(not(feature = "signals"))]
    let _ = tenant;
    Ok(())
}

/// One audit row per decision. A rejection is a `delete` of the pending row:
/// the sign-up limit counts those, so a rejected account frees no slot.
async fn audit(
    pool: &Pool,
    row: &SsoPendingSignup,
    decision: SignupDecision,
    by: DecidedBy,
    unknown_roles: &[String],
) {
    use crate::orm::audit::{AuditOp, AuditSource, PendingEntry};
    let op = match decision {
        SignupDecision::Approve => AuditOp::Action,
        SignupDecision::Reject => AuditOp::Delete,
    };
    let entry = PendingEntry::new(
        SsoPendingSignup::SCHEMA.table,
        row.user_id.to_string(),
        op,
        AuditSource::Custom(by.token()),
        serde_json::json!({
            "event": match decision {
                SignupDecision::Approve => "sso_signup_approved",
                SignupDecision::Reject => "sso_signup_rejected",
            },
            "user_id": row.user_id,
            "email": row.email,
            "provider": row.provider_slug,
            "held_roles": row.held_roles,
            "unknown_roles": unknown_roles,
        }),
    );
    if let Err(e) = crate::orm::audit::emit_security(pool, &entry).await {
        tracing::error!(target: "rustango::sso", error = %e, "an SSO sign-up decision was NOT written to the audit log");
    }
}
