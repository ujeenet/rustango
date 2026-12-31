//! Staff logins for the bare admin: roles and codenames for non-superuser
//! [`AdminUser`](crate::admin::AdminUser)s, in four tables of their own.
//!
//! [`Builder::console_access`](crate::admin::Builder::console_access) lets them in;
//! each then sees only the models their codenames name. Admin-only tables
//! (admin users, SSO setup) stay superuser-only unless listed in
//! [`Builder::staff_tables`](crate::admin::Builder::staff_tables).

use crate::core::Model as _;
use crate::core::SqlValue;
#[cfg(feature = "jobs-postgres")]
use crate::jobs::admin_ops::JobsPerm;
use crate::sql::{atomic, Auto, ExecError, FetcherPool as _, Pool};
use crate::Model;

pub use crate::admin::access::{ConsoleAccess, ACCESS_ADMIN_CODENAME};
pub use crate::auth::grants::GrantRefusal;

/// The managed role the system migration seeds: `auth.access_admin` only.
pub const STAFF_ROLE: &str = "staff";

/// A named group of codenames for admin users.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_admin_roles",
    app = "admin",
    access = "admin_only",
    display = "name",
    audit(track = "name, description, managed"),
    admin(
        list_display = "name, description, managed",
        search_fields = "name, description",
        ordering = "name",
    )
)]
#[non_exhaustive]
pub struct AdminRole {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 150, unique)]
    #[rustango(help_text = "Role name, e.g. `editors`. Unique.")]
    #[rustango(verbose_name = "Name")]
    pub name: String,
    #[rustango(max_length = 500, blank)]
    #[rustango(help_text = "What the role is for. Shown in the admin only.")]
    #[rustango(verbose_name = "Description")]
    pub description: String,
    /// Made by the framework or the CLI: found by name, changed only by a superuser.
    #[rustango(default = "false")]
    #[rustango(
        help_text = "On: the CLI may use this role by name. Only a superuser can rename, delete or unmark it."
    )]
    #[rustango(verbose_name = "Managed")]
    pub managed: bool,
}

impl AdminRole {
    /// An unmanaged role to insert.
    #[must_use]
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            id: Auto::default(),
            name: name.into(),
            description: description.into(),
            managed: false,
        }
    }
}

/// One codename granted to an [`AdminRole`].
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_admin_role_permissions",
    app = "admin",
    access = "admin_only",
    display = "codename",
    unique_together = "role_id, codename",
    audit(track = "role_id, codename"),
    admin(
        list_display = "role_id, codename",
        search_fields = "codename",
        ordering = "role_id, codename",
    )
)]
#[non_exhaustive]
pub struct AdminRolePermission {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "rustango_admin_roles", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The role that gets the permission.")]
    #[rustango(verbose_name = "Role")]
    pub role_id: i64,
    #[rustango(max_length = 100)]
    #[rustango(
        help_text = "The permission granted, e.g. `post.change`. Every member of the role gets it."
    )]
    #[rustango(verbose_name = "Codename")]
    pub codename: String,
}

impl AdminRolePermission {
    /// `codename` for role `role_id`, to insert.
    #[must_use]
    pub fn new(role_id: i64, codename: impl Into<String>) -> Self {
        Self {
            id: Auto::default(),
            role_id,
            codename: codename.into(),
        }
    }
}

/// An admin user's membership in an [`AdminRole`].
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_admin_user_roles",
    app = "admin",
    access = "admin_only",
    unique_together = "user_id, role_id",
    audit(track = "user_id, role_id"),
    admin(list_display = "user_id, role_id", ordering = "user_id, role_id",)
)]
#[non_exhaustive]
pub struct AdminUserRole {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "rustango_admin_users", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The admin user who belongs to the role.")]
    #[rustango(verbose_name = "User")]
    pub user_id: i64,
    #[rustango(fk = "rustango_admin_roles", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The role. The user gets each of its permissions.")]
    #[rustango(verbose_name = "Role")]
    pub role_id: i64,
}

impl AdminUserRole {
    /// Admin user `user_id` in role `role_id`, to insert.
    #[must_use]
    pub fn new(user_id: i64, role_id: i64) -> Self {
        Self {
            id: Auto::default(),
            user_id,
            role_id,
        }
    }
}

/// One admin user's own grant (or denial) of a codename. A denial wins
/// over any role that grants it.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_admin_user_permissions",
    app = "admin",
    access = "admin_only",
    display = "codename",
    unique_together = "user_id, codename",
    audit(track = "user_id, codename, granted"),
    admin(
        list_display = "user_id, codename, granted",
        search_fields = "codename",
        ordering = "user_id, codename",
    )
)]
#[non_exhaustive]
pub struct AdminUserPermission {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "rustango_admin_users", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The admin user this grant is for.")]
    #[rustango(verbose_name = "User")]
    pub user_id: i64,
    #[rustango(max_length = 100)]
    #[rustango(help_text = "The permission, e.g. `post.delete`.")]
    #[rustango(verbose_name = "Codename")]
    pub codename: String,
    #[rustango(default = "true")]
    #[rustango(
        help_text = "On: the user has the permission. Off: an explicit denial, which wins over any role that grants it."
    )]
    #[rustango(verbose_name = "Granted")]
    pub granted: bool,
}

impl AdminUserPermission {
    /// A grant (`granted`) or denial of `codename` for admin user `user_id`.
    #[must_use]
    pub fn new(user_id: i64, codename: impl Into<String>, granted: bool) -> Self {
        Self {
            id: Auto::default(),
            user_id,
            codename: codename.into(),
            granted,
        }
    }
}

macro_rules! insert_new {
    ($($row:ty),+) => {$(
        impl $row {
            /// `insert`, but `false` when the same row is there already, even
            /// one another session saved just now. The caller's block goes on.
            ///
            /// # Errors
            /// As `insert`.
            pub async fn insert_new(&mut self, pool: &Pool) -> Result<bool, ExecError> {
                let (mut row, on) = (self.clone(), pool.clone());
                let saved = atomic(pool, move |_tx| {
                    Box::pin(async move {
                        row.insert(&on).await?;
                        Ok::<_, ExecError>(row)
                    })
                });
                match saved.await {
                    Ok(row) => {
                        *self = row;
                        Ok(true)
                    }
                    Err(e) if e.is_unique_violation() => Ok(false),
                    Err(e) => Err(e),
                }
            }
        }
    )+};
}
insert_new!(AdminRolePermission, AdminUserRole, AdminUserPermission);

/// Why a staff helper refused.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StaffError {
    /// No admin role has this name.
    #[error("no admin role `{0}`")]
    NoRole(String),
    /// The role is not managed, so it is not used by name.
    #[error(transparent)]
    Refused(#[from] GrantRefusal),
    #[error(transparent)]
    Exec(#[from] ExecError),
}
crate::sql::retry_error!(StaffError, [Exec]);

/// The managed role named exactly `name`: names compare exactly, and a
/// role staff could have made is refused, not used.
///
/// # Errors
/// [`StaffError::NoRole`], [`StaffError::Refused`] for an unmanaged role,
/// or a database error.
pub async fn managed_role(name: &str, pool: &Pool) -> Result<AdminRole, StaffError> {
    use crate::core::Column as _;
    let rows = AdminRole::objects()
        .where_(AdminRole::name.eq(name.to_owned()))
        .fetch(pool)
        .await?;
    crate::auth::grants::only_managed(rows, &[name.to_owned()])?
        .into_iter()
        .next()
        .ok_or_else(|| StaffError::NoRole(name.to_owned()))
}

/// The role named exactly `name`, managed or not: for taking members out.
///
/// # Errors
/// [`StaffError::NoRole`] or a database error.
pub async fn role_named(name: &str, pool: &Pool) -> Result<AdminRole, StaffError> {
    use crate::core::Column as _;
    AdminRole::objects()
        .where_(AdminRole::name.eq(name.to_owned()))
        .fetch(pool)
        .await?
        .into_iter()
        .find(|r| r.name == name)
        .ok_or_else(|| StaffError::NoRole(name.to_owned()))
}

impl crate::auth::grants::NamedRole for AdminRole {
    fn role_name(&self) -> &str {
        &self.name
    }
    fn is_managed(&self) -> bool {
        self.managed
    }
}

/// The roles admin user `user_id` belongs to, by name.
///
/// # Errors
/// A database error.
pub async fn roles_of(user_id: i64, pool: &Pool) -> Result<Vec<AdminRole>, ExecError> {
    let ids: Vec<SqlValue> = AdminUserRole::objects()
        .filter("user_id", user_id)
        .fetch(pool)
        .await?
        .into_iter()
        .map(|m| m.role_id.into())
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    AdminRole::objects()
        .filter_op("id", crate::core::Op::In, SqlValue::List(ids))
        .order_by(&[("name", false)])
        .fetch(pool)
        .await
}

/// The codenames of role `role_id`.
///
/// # Errors
/// A database error.
pub async fn role_codenames(role_id: i64, pool: &Pool) -> Result<Vec<String>, ExecError> {
    let mut out: Vec<String> = AdminRolePermission::objects()
        .filter("role_id", role_id)
        .fetch(pool)
        .await?
        .into_iter()
        .map(|p| p.codename)
        .collect();
    out.sort();
    Ok(out)
}

/// Every codename a staff user could hold in an admin that serves the
/// tables `serves` admits: each served model's permissions, its custom
/// views' codenames, the audit feed's view and `auth.access_admin`.
#[must_use]
pub fn admin_codenames(serves: impl Fn(&str) -> bool) -> std::collections::BTreeSet<String> {
    let mut out = super::access::table_codenames(serves);
    out.extend([
        ACCESS_ADMIN_CODENAME.to_owned(),
        // No audit cleanup: that stays superuser-only for staff.
        crate::orm::audit::VIEW_CODENAME.to_owned(),
    ]);
    // The Jobs page, whatever the allow list; no delete or payloads for staff.
    #[cfg(feature = "jobs-postgres")]
    out.extend(
        JobsPerm::ALL
            .into_iter()
            .filter(|p| p.staff_may())
            .map(JobsPerm::codename),
    );
    out
}

/// The four staff tables, created if missing, for the CLI on a fresh project.
pub(crate) async fn ensure_tables(pool: &Pool) -> Result<(), ExecError> {
    let snapshot = crate::migrate::SchemaSnapshot::from_models_forced(&[
        super::AdminUser::SCHEMA,
        AdminRole::SCHEMA,
        AdminRolePermission::SCHEMA,
        AdminUserRole::SCHEMA,
        AdminUserPermission::SCHEMA,
    ]);
    crate::migrate::apply_idempotent(pool, &snapshot).await?;
    Ok(())
}
