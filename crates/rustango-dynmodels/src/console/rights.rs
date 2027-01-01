//! The four rights of a table made in the admin, and its audit entry.

#[cfg(feature = "tenancy")]
use rustango::tenancy::TenancyError;
use std::future::Future;
use std::pin::Pin;

use axum::http::request::Parts;
use rustango::__dynmodels::held_now;
use rustango::admin::{AdminSession, AdminViewCtx};
use rustango::auth::object_permissions::Actor;
use rustango::core::Model as _;
use rustango::orm::audit::{self, AuditOp, PendingEntry};
use rustango::sql::{atomic, ExecError, Pool};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::words::{step_text, what_is};
use crate::{DynChange, DynModelError, DynStep, DynTable};

pub(super) const ACTIONS: [&str; 4] = ["view", "add", "change", "delete"];

/// List `table`'s codenames on the permission pages of `pool`.
#[cfg(feature = "tenancy")]
pub(super) async fn list(table: &str, pool: &Pool) -> Result<(), TenancyError> {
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
impl From<TenancyError> for Failed {
    fn from(e: TenancyError) -> Self {
        match e {
            TenancyError::GrantRefused(why) => {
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
                row.insert_new(pool).await?;
            }
        }
        for c in &self.roles {
            if c.give {
                // Someone else may have given it since the page was read.
                let mut row = AdminRolePermission::new(c.role, &*c.codename);
                row.insert_new(pool).await?;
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

/// Who asked for work that a job does later, kept with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Person {
    /// A user of this tenant.
    User(i64),
    /// A user of the admin's own login.
    Admin(i64),
    /// An operator in a tenant's admin. Its row is not in the tenant's
    /// database, so only the page asked for its rights.
    Operator(i64),
    /// An admin without a login that this crate knows: the page let them in.
    App,
}

impl Person {
    pub(super) fn of(parts: &Parts) -> Self {
        match Actor::of(parts) {
            Actor::TenantUser {
                id,
                tenant: Some(_),
                ..
            } => Self::User(id),
            Actor::AdminUser { id, .. } => Self::Admin(id),
            Actor::Operator { id, .. } => Self::Operator(id),
            _ => Self::App,
        }
    }

    /// The first of `needed` this person does not hold any more.
    ///
    /// # Errors
    /// The rights cannot be read; the reason is for the log.
    pub(super) async fn lacks(
        self,
        needed: &[String],
        pool: &Pool,
    ) -> Result<Option<String>, String> {
        // Nothing but the id counts.
        let who = match self {
            Self::User(id) => Actor::TenantUser {
                id,
                is_superuser: false,
                tenant: None,
            },
            Self::Admin(id) => Actor::AdminUser {
                id,
                is_superuser: false,
            },
            Self::Operator(_) | Self::App => return Ok(None),
        };
        let Some(held) = held_now(&who, pool).await? else {
            return Err("this build does not know the users of that kind".to_owned());
        };
        Ok(needed.iter().find(|c| !held.has(c)).cloned())
    }
}

/// The audit entry of `op` on `row`, with `what` was done, by the user of this request.
pub(super) fn entry(row: &DynTable, op: AuditOp, what: &str) -> PendingEntry {
    let id = row.id.get().map(ToString::to_string).unwrap_or_default();
    let what = audit::snapshot_changes(&[
        ("change", json!(what)),
        ("name", json!(row.name)),
        ("label", json!(row.label)),
        ("version", json!(row.version)),
    ]);
    let source = audit::current_source();
    PendingEntry::new(DynTable::SCHEMA.table, id, op, source, what)
}

/// Write a change of a table to the audit log, in the transaction that ends it.
pub(super) fn changed<'a>(
    row: &'a DynTable,
    change: &'a DynChange,
    steps: &'a [DynStep],
    pool: &'a Pool,
) -> Pin<Box<dyn Future<Output = Result<(), DynModelError>> + Send + 'a>> {
    let op = match (&change.before, &change.after) {
        (None, _) => AuditOp::Create,
        (_, None) => AuditOp::Delete,
        _ => AuditOp::Update,
    };
    let say = |s| step_text(s, what_is(&row.kind));
    let said: Vec<String> = told(steps).iter().map(say).collect();
    let entry = entry(row, op, &said.join(", "));
    Box::pin(async move { Ok(audit::emit_one(pool, &entry).await?) })
}

/// The steps people asked for: a rename changes more than its name.
pub(super) fn told(steps: &[DynStep]) -> &[DynStep] {
    match steps.first() {
        Some(DynStep::RenameTable { .. } | DynStep::RenameColumn { .. }) => &steps[..1],
        _ => steps,
    }
}
