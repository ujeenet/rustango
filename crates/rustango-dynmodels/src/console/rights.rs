//! The four rights of a table made in the admin, and its audit entry.

use rustango::admin::{AdminSession, AdminViewCtx};
use rustango::core::Model as _;
use rustango::orm::audit::{self, AuditOp, PendingEntry};
use rustango::sql::{atomic, ExecError, Pool};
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

/// The permission tables of this admin.
#[derive(Clone, Copy)]
pub(super) enum Store {
    #[cfg(feature = "tenancy")]
    Tenant,
    #[cfg(feature = "admin-staff")]
    Staff,
}

impl Store {
    #[cfg_attr(
        not(all(feature = "tenancy", feature = "admin-staff")),
        allow(unused_variables)
    )]
    pub(super) fn of(ctx: &AdminViewCtx, who: Option<&AdminSession>) -> Option<Self> {
        #[cfg(feature = "tenancy")]
        if ctx.is_tenant_admin() {
            return Some(Self::Tenant);
        }
        #[cfg(feature = "admin-staff")]
        if who.is_some() {
            return Some(Self::Staff);
        }
        None
    }
}

/// One right given to a role, or taken.
#[cfg_attr(
    not(any(feature = "tenancy", feature = "admin-staff")),
    allow(dead_code)
)]
pub(super) struct Change {
    pub(super) role: i64,
    pub(super) codename: String,
    pub(super) give: bool,
}

/// What a page changes about the rights on `table`, saved all or none.
#[cfg_attr(
    not(any(feature = "tenancy", feature = "admin-staff")),
    allow(dead_code)
)]
pub(super) struct Grants {
    pub(super) table: String,
    pub(super) who: Option<AdminSession>,
    /// `who` made the table just now. They have its four rights and nobody
    /// else has any, so they may pass them on, also to a role they are in.
    pub(super) made: bool,
    pub(super) roles: Vec<Change>,
}

#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
pub(super) enum Failed {
    /// The rule of the permission pages says no.
    Refused(String),
    Broke(String),
}

impl From<ExecError> for Failed {
    fn from(e: ExecError) -> Self {
        Self::Broke(e.to_string())
    }
}

#[cfg(feature = "tenancy")]
impl From<rustango::tenancy::TenancyError> for Failed {
    fn from(e: rustango::tenancy::TenancyError) -> Self {
        match e {
            rustango::tenancy::TenancyError::GrantRefused(why) => {
                Self::Refused(format!("No right was changed: {why}."))
            }
            e => Self::Broke(e.to_string()),
        }
    }
}

#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
pub(super) const SUPERUSER: &str =
    "No right was changed. You can only share rights you have, and not with a role you are in. \
     Ask a superuser.";

impl Grants {
    /// Save them in one transaction.
    ///
    /// # Errors
    /// Why nothing was saved.
    #[cfg_attr(
        not(any(feature = "tenancy", feature = "admin-staff")),
        allow(unused_variables)
    )]
    pub(super) async fn save(self, store: Store, pool: &Pool) -> Result<(), Failed> {
        let on = pool.clone();
        atomic(pool, move |_tx| {
            Box::pin(async move {
                match store {
                    #[cfg(feature = "tenancy")]
                    Store::Tenant => self.in_tenant(&on).await,
                    #[cfg(feature = "admin-staff")]
                    Store::Staff => self.in_staff(&on).await,
                }
            })
        })
        .await
    }

    /// The maker who needs rights: a superuser has them all.
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    fn maker(&self) -> Option<i64> {
        let who = self.who.as_ref().filter(|w| self.made && !w.is_superuser);
        who.and_then(|w| w.user_id)
    }

    #[cfg(feature = "tenancy")]
    async fn in_tenant(&self, pool: &Pool) -> Result<(), Failed> {
        use rustango::auth::permissions::{
            grant_role_perm, revoke_role_perm, set_user_perm, Grantor, RoleId,
        };
        use rustango::core::UserId;
        if let Some(user) = self.maker() {
            for action in ACTIONS {
                let codename = format!("{}.{action}", self.table);
                // The maker holds none yet, so no one could pass them on.
                set_user_perm(Grantor::System, UserId::new(user), &codename, true, pool).await?;
            }
        }
        let by = match &self.who {
            // No login at all, or an operator who may do everything here.
            None => Grantor::System,
            Some(w) if self.made || (w.is_superuser && w.user_id.is_none()) => Grantor::System,
            // The rule of the permission pages: only what they hold, never
            // through a role of their own.
            Some(w) => match w.user_id {
                Some(id) => Grantor::User(UserId::new(id)),
                None => return Err(Failed::Refused(SUPERUSER.to_owned())),
            },
        };
        for c in &self.roles {
            let role = RoleId::new(c.role);
            if c.give {
                grant_role_perm(by, role, &c.codename, pool).await?;
            } else {
                revoke_role_perm(by, role, &c.codename, pool).await?;
            }
        }
        if self.made {
            list(&self.table, pool).await?;
        }
        Ok(())
    }

    /// The page checks the rule of [`Self::in_tenant`] before.
    #[cfg(feature = "admin-staff")]
    async fn in_staff(&self, pool: &Pool) -> Result<(), Failed> {
        use rustango::admin::staff::{AdminRolePermission, AdminUserPermission};
        use rustango::core::Column as _;
        use rustango::sql::FetcherPool as _;
        if let Some(user) = self.maker() {
            for action in ACTIONS {
                let codename = format!("{}.{action}", self.table);
                let mut row = AdminUserPermission::new(user, codename, true);
                row.insert(pool).await?;
            }
        }
        for c in &self.roles {
            if c.give {
                let mut row = AdminRolePermission::new(c.role, &*c.codename);
                row.insert(pool).await?;
                continue;
            }
            let rows = AdminRolePermission::objects()
                .where_(AdminRolePermission::codename.eq(c.codename.clone()))
                .filter("role_id", c.role);
            for row in rows.fetch(pool).await? {
                row.delete(pool).await?;
            }
        }
        Ok(())
    }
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
