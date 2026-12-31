//! The audit row of an act on the registry: a tenant made, set up, edited,
//! switched off or purged, a hostname, a saved server. Every door writes it
//! here, so all of them leave the same trail.

use serde_json::{Map, Value};

use super::error::TenancyError;
use crate::auth::account_audit;
use crate::core::tenant::Org;
use crate::core::Model as _;
use crate::orm::audit::{self, AuditOp, AuditSource, PendingEntry};
use crate::sql::{ExecError, Pool};

/// Where an act came in. It names the row's source, and never a user who
/// did not sign in.
#[derive(Debug, Clone, Copy)]
pub(super) enum Door {
    /// The operator console, by this operator.
    Operator(i64),
    /// The registry admin: the user of the session, as its other rows.
    Admin,
    /// A `manage` command.
    Cli,
    /// The provisioning webhook.
    #[cfg(feature = "webhook")]
    Webhook,
}

impl Door {
    fn source(self, verb: &str) -> AuditSource {
        match self {
            Self::Operator(id) => AuditSource::Custom(format!("operator:{id}:{verb}")),
            Self::Admin => audit::current_source(),
            Self::Cli => AuditSource::Custom("cli".into()),
            #[cfg(feature = "webhook")]
            Self::Webhook => AuditSource::Custom("webhook".into()),
        }
    }
}

/// `verb` on row `pk` of `table`. `detail` holds names and flags, never a
/// password or a database URL.
///
/// # Errors
/// Driver failures.
pub(super) async fn record(
    registry: &Pool,
    door: Door,
    table: &'static str,
    pk: &str,
    verb: &str,
    mut detail: Map<String, Value>,
) -> Result<(), ExecError> {
    if let Door::Operator(id) = door {
        detail.insert("operator_id".into(), id.into());
    } else {
        // An operator's source ends with the verb; the others do not say it.
        detail.entry("action").or_insert_with(|| verb.into());
    }
    let entry = PendingEntry::new(
        table,
        pk.to_owned(),
        AuditOp::Action,
        door.source(verb),
        Value::Object(detail),
    );
    audit::emit_security(registry, &entry).await
}

/// [`record`] for a request: the act is done, so a failed row is logged and
/// the request goes on.
pub(super) async fn record_or_log(
    registry: &Pool,
    door: Door,
    table: &'static str,
    pk: &str,
    verb: &str,
    detail: Map<String, Value>,
) {
    if let Err(e) = record(registry, door, table, pk, verb, detail).await {
        tracing::error!(
            target: "rustango::tenancy::audit",
            action = verb,
            entity = table,
            entity_id = pk,
            error = %e,
            "action was NOT written to the audit log",
        );
    }
}

/// [`record`] for a `manage` verb; a failure fails the verb.
///
/// # Errors
/// Driver failures.
pub(super) async fn record_cli(
    registry: &Pool,
    table: &'static str,
    pk: &str,
    verb: &str,
    detail: Map<String, Value>,
) -> Result<(), TenancyError> {
    account_audit::ensure_log(registry).await?;
    record(registry, Door::Cli, table, pk, verb, detail).await?;
    Ok(())
}

/// [`record_or_log`] on tenant `slug`.
pub(super) async fn tenant_or_log(
    registry: &Pool,
    door: Door,
    slug: &str,
    verb: &str,
    detail: Map<String, Value>,
) {
    let detail = tenant_detail(slug, detail);
    record_or_log(registry, door, Org::SCHEMA.table, slug, verb, detail).await;
}

/// [`record_cli`] on tenant `slug`.
///
/// # Errors
/// As [`record_cli`].
pub(super) async fn tenant_cli(
    registry: &Pool,
    slug: &str,
    verb: &str,
    detail: Map<String, Value>,
) -> Result<(), TenancyError> {
    let detail = tenant_detail(slug, detail);
    record_cli(registry, Org::SCHEMA.table, slug, verb, detail).await
}

/// `detail` with the tenant it is about.
pub(super) fn tenant_detail(slug: &str, mut detail: Map<String, Value>) -> Map<String, Value> {
    detail.insert("tenant_slug".into(), slug.into());
    detail
}

/// One key of a row's detail.
pub(super) fn entry(key: &str, value: impl Into<Value>) -> Map<String, Value> {
    Map::from_iter([(key.to_owned(), value.into())])
}

/// Changed fields by name, without their values.
pub(super) fn names(fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .map(|f| ((*f).to_owned(), true.into()))
        .collect()
}
