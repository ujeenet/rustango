//! The audit row of an act on an account: its password, second factor or
//! active flag. Every door writes it here, the CLI and the web alike.

use crate::migrate::MigrateError;
use crate::orm::audit;
use crate::orm::audit::{AuditOp, AuditSource, PendingEntry};
use crate::sql::{ExecError, Pool};

/// `action` on account `id` of `table`, done by `source`.
///
/// # Errors
/// Driver failures.
pub(crate) async fn record(
    pool: &Pool,
    table: &'static str,
    id: i64,
    source: AuditSource,
    action: &str,
) -> Result<(), ExecError> {
    let changes = serde_json::json!({ "action": action });
    let entry = PendingEntry::new(table, id.to_string(), AuditOp::Action, source, changes);
    audit::emit_security(pool, &entry).await
}

/// [`record`] for a web request: the act is done, so a failed row is logged
/// and the request goes on.
pub(crate) async fn record_or_log(
    pool: &Pool,
    table: &'static str,
    id: i64,
    source: AuditSource,
    action: &str,
) {
    if let Err(e) = record(pool, table, id, source, action).await {
        tracing::error!(
            target: "rustango::auth",
            table,
            id,
            action,
            error = %e,
            "account action was NOT written to the audit log"
        );
    }
}

/// [`record`] for a `manage` verb, as `source = cli`; a failure fails it.
///
/// # Errors
/// Driver failures.
pub(crate) async fn record_cli(
    pool: &Pool,
    table: &'static str,
    id: i64,
    action: &str,
) -> Result<(), MigrateError> {
    ensure_log(pool).await?;
    record(pool, table, id, AuditSource::Custom("cli".into()), action).await?;
    Ok(())
}

/// Makes the audit log where it is missing: a verb may run before the server
/// did.
///
/// # Errors
/// Driver failures.
pub(crate) async fn ensure_log(pool: &Pool) -> Result<(), MigrateError> {
    use crate::core::Model as _;
    // A tenant's own login may not create tables, so only a missing one is made.
    let log = crate::orm::audit::AuditLog::SCHEMA.table;
    if !crate::migrate::try_table_exists_here(pool, log).await? {
        audit::ensure_table(pool).await?;
    }
    Ok(())
}
