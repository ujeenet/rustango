//! The four rights of a table made in the admin, and its audit entry.

use rustango::admin::{AdminSession, AdminViewCtx};
use rustango::core::Model as _;
use rustango::orm::audit::{self, AuditOp, PendingEntry};
use rustango::sql::Pool;
use serde_json::json;

use crate::DynTable;

pub(super) const ACTIONS: [&str; 4] = ["view", "add", "change", "delete"];

/// List `table`'s codenames on the permission pages of `pool`.
#[cfg(feature = "tenancy")]
pub(super) async fn list(table: &str, pool: &Pool) -> Result<(), rustango::tenancy::TenancyError> {
    for action in ACTIONS {
        let codename = format!("{table}.{action}");
        let label = format!("Can {action} {table}");
        rustango::auth::permissions::seed_reserved_codename(pool, table, &codename, &label).await?;
    }
    Ok(())
}

/// Give `who` made `table` its four rights: nobody else has them yet. A
/// superuser needs none.
///
/// # Errors
/// Why they were not given; the table is there all the same.
#[cfg_attr(
    not(all(feature = "tenancy", feature = "admin-staff")),
    allow(unused_variables, clippy::unused_async)
)]
pub(super) async fn give_maker(
    ctx: &AdminViewCtx,
    who: Option<&AdminSession>,
    table: &str,
    pool: &Pool,
) -> Result<(), String> {
    let user = who.filter(|w| !w.is_superuser).and_then(|w| w.user_id);
    #[cfg(feature = "tenancy")]
    if ctx.is_tenant_admin() {
        use rustango::auth::permissions::{set_user_perm, Grantor};
        use rustango::core::UserId;
        list(table, pool).await.map_err(|e| e.to_string())?;
        let Some(user) = user else { return Ok(()) };
        for action in ACTIONS {
            let codename = format!("{table}.{action}");
            // The maker holds none yet, so no one could pass them on.
            let given =
                set_user_perm(Grantor::System, UserId::new(user), &codename, true, pool).await;
            given.map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    #[cfg(feature = "admin-staff")]
    if let Some(user) = user {
        use rustango::admin::staff::AdminUserPermission;
        for action in ACTIONS {
            let mut row = AdminUserPermission::new(user, format!("{table}.{action}"), true);
            row.insert(pool).await.map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Write `op` on `row` to the audit log, with `what` was done, as the user of this request.
pub(super) async fn record(row: &DynTable, op: AuditOp, what: &str, pool: &Pool) {
    let id = row.id.get().map(ToString::to_string).unwrap_or_default();
    let what = audit::snapshot_changes(&[
        ("change", json!(what)),
        ("name", json!(row.name)),
        ("label", json!(row.label)),
        ("version", json!(row.version)),
    ]);
    let source = audit::current_source();
    let entry = PendingEntry::new(DynTable::SCHEMA.table, id, op, source, what);
    // The table is changed already, so a lost entry can only be logged.
    if let Err(e) = audit::emit_one(pool, &entry).await {
        tracing::error!(target: "rustango::dynmodels", table = %row.name, error = %e, "audit entry");
    }
}
