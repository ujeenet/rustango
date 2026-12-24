//! The `{table}.…` codenames people hold: they go with the table and move
//! with its name, in the transaction that records the change. Every row is audited.

use rustango::sql::Pool;

use crate::DynModelError;

/// The grant tables that are on one database.
pub(super) struct Held {
    #[cfg(feature = "tenancy")]
    tenant: bool,
    #[cfg(feature = "admin-staff")]
    staff: bool,
}

/// Whether `pool`'s database has `table`: a tenant has no staff logins, and
/// an app may have neither.
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
async fn is_there(table: &str, pool: &Pool) -> Result<bool, DynModelError> {
    let place = rustango::__dynmodels::TablePlace::of(table, None, pool)?;
    Ok(place.read().await?.is_some())
}

/// `change` for each row of `$model` whose codename is one of `$table`'s.
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
macro_rules! each {
    ($model:ty, $table:expr, $pool:expr, |$row:ident, $action:ident| $change:block) => {{
        use rustango::core::Column as _;
        use rustango::sql::FetcherPool as _;
        let prefix = format!("{}.", $table);
        let rows = <$model>::objects().where_(<$model>::codename.istartswith(&prefix));
        for mut $row in rows.fetch($pool).await? {
            let $action = $row.codename[prefix.len()..].to_owned();
            // A row is read, then used one way or the other.
            let _ = (&mut $row, &$action);
            $change
        }
    }};
}

impl Held {
    /// Looked up before the transaction: a missing table would end it.
    #[cfg_attr(
        not(any(feature = "tenancy", feature = "admin-staff")),
        allow(unused_variables, clippy::unused_async)
    )]
    pub(super) async fn on(pool: &Pool) -> Result<Self, DynModelError> {
        #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
        use rustango::core::Model as _;
        Ok(Self {
            #[cfg(feature = "tenancy")]
            tenant: is_there(
                rustango::auth::permissions::UserPermission::SCHEMA.table,
                pool,
            )
            .await?,
            #[cfg(feature = "admin-staff")]
            staff: is_there(
                rustango::admin::staff::AdminUserPermission::SCHEMA.table,
                pool,
            )
            .await?,
        })
    }

    /// Delete every grant and denial of `table`, for users and roles.
    #[cfg_attr(
        not(any(feature = "tenancy", feature = "admin-staff")),
        allow(unused_variables, clippy::unused_async)
    )]
    pub(super) async fn forget(&self, table: &str, pool: &Pool) -> Result<(), DynModelError> {
        #[cfg(feature = "tenancy")]
        if self.tenant {
            use rustango::auth::permissions::{Permission, RolePermission, UserPermission};
            each!(UserPermission, table, pool, |r, _a| {
                r.delete(pool).await?;
            });
            each!(RolePermission, table, pool, |r, _a| {
                r.delete(pool).await?;
            });
            each!(Permission, table, pool, |r, _a| {
                r.delete(pool).await?;
            });
        }
        #[cfg(feature = "admin-staff")]
        if self.staff {
            use rustango::admin::staff::{AdminRolePermission, AdminUserPermission};
            each!(AdminUserPermission, table, pool, |r, _a| {
                r.delete(pool).await?;
            });
            each!(AdminRolePermission, table, pool, |r, _a| {
                r.delete(pool).await?;
            });
        }
        Ok(())
    }

    /// Whoever may open `from` may open it as `to`; what `to` had is gone first.
    #[cfg_attr(
        not(any(feature = "tenancy", feature = "admin-staff")),
        allow(unused_variables, clippy::unused_async)
    )]
    pub(super) async fn rename(
        &self,
        from: &str,
        to: &str,
        pool: &Pool,
    ) -> Result<(), DynModelError> {
        self.forget(to, pool).await?;
        #[cfg(feature = "tenancy")]
        if self.tenant {
            use rustango::auth::permissions::{Permission, RolePermission, UserPermission};
            each!(UserPermission, from, pool, |r, action| {
                r.codename = format!("{to}.{action}");
                r.save(pool).await?;
            });
            each!(RolePermission, from, pool, |r, action| {
                r.codename = format!("{to}.{action}");
                r.save(pool).await?;
            });
            each!(Permission, from, pool, |r, action| {
                r.codename = format!("{to}.{action}");
                r.name = format!("Can {action} {to}");
                to.clone_into(&mut r.perm_table);
                r.save(pool).await?;
            });
        }
        #[cfg(feature = "admin-staff")]
        if self.staff {
            use rustango::admin::staff::{AdminRolePermission, AdminUserPermission};
            each!(AdminUserPermission, from, pool, |r, action| {
                r.codename = format!("{to}.{action}");
                r.save(pool).await?;
            });
            each!(AdminRolePermission, from, pool, |r, action| {
                r.codename = format!("{to}.{action}");
                r.save(pool).await?;
            });
        }
        Ok(())
    }
}
