//! Superuser-only field locks: fields only a superuser may write through
//! the admin and the generated forms.

/// An admin form write a superuser-only field lock applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AdminWrite {
    /// The create form.
    Add,
    /// The edit form and inline rows.
    Change,
}

/// Fields only a superuser may write through the admin on `action`,
/// collected via [`crate::register_admin_superuser_fields!`]. For anyone
/// else they render locked and the write leaves them out.
#[non_exhaustive]
pub struct AdminSuperuserFields {
    /// Model table. Must equal `ModelSchema::table`.
    pub table: &'static str,
    /// Which form write.
    pub action: AdminWrite,
    /// Field names.
    pub fields: &'static [&'static str],
}

impl AdminSuperuserFields {
    /// One registration, for `inventory::submit!`.
    #[must_use]
    pub const fn new(
        table: &'static str,
        action: AdminWrite,
        fields: &'static [&'static str],
    ) -> Self {
        Self {
            table,
            action,
            fields,
        }
    }
}

inventory::collect!(AdminSuperuserFields);

/// The superuser-only fields of `(table, action)`.
pub(crate) fn superuser_fields(table: &str, action: AdminWrite) -> Vec<&'static str> {
    inventory::iter::<AdminSuperuserFields>
        .into_iter()
        .filter(|e| e.table == table && e.action == action)
        .flat_map(|e| e.fields.iter().copied())
        .collect()
}

/// The superuser-only fields of `(table, action)` this request may not write.
#[cfg(feature = "template_views")]
pub(crate) fn locked_for(
    table: &str,
    action: AdminWrite,
    parts: &axum::http::request::Parts,
) -> Vec<&'static str> {
    if crate::auth::object_permissions::is_superuser(parts) {
        Vec::new()
    } else {
        superuser_fields(table, action)
    }
}

/// Fields a write leaves out: `readonly_fields`, plus the superuser-only
/// ones for a non-superuser, and links to a table they may not view.
pub(crate) struct LockedFields {
    pub(crate) readonly: &'static [&'static str],
    pub(crate) superuser_only: Vec<&'static str>,
    /// Links to a runtime table the user may not view.
    pub(crate) hidden_links: Vec<&'static str>,
}

impl LockedFields {
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.all().any(|n| n == name)
    }

    pub(crate) fn all(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.readonly
            .iter()
            .copied()
            .chain(self.superuser_only.iter().copied())
            .chain(self.hidden_links.iter().copied())
    }
}

/// Mark fields of one model superuser-only for an admin write. The model,
/// action and field names are checked at compile time, so call it where
/// the fields are visible.
///
/// ```ignore
/// rustango::register_admin_superuser_fields!(Post, Change, [owner_id]);
/// ```
#[macro_export]
macro_rules! register_admin_superuser_fields {
    ($model:ty, $action:ident, [$($field:ident),+ $(,)?]) => {
        const _: () = {
            #[allow(dead_code)]
            fn fields_exist(m: &$model) {
                $(let _ = &m.$field;)+
            }
        };
        $crate::inventory::submit! {
            $crate::auth::object_permissions::AdminSuperuserFields::new(
                <$model as $crate::core::Model>::SCHEMA.table,
                $crate::auth::object_permissions::AdminWrite::$action,
                &[$(stringify!($field)),+],
            )
        }
    };
}

/// The superuser grant, the password and superuser rows of a user table are
/// superuser-only (#2521). Email differs per feature, so callers add it.
macro_rules! lock_user_credentials {
    ($model:ty, $table:literal) => {
        crate::register_admin_superuser_fields!($model, Add, [is_superuser]);
        crate::register_admin_superuser_fields!($model, Change, [is_superuser, password_hash]);
        crate::auth::object_permissions::register_framework_object_permission!(
            $table,
            "change",
            crate::auth::object_permissions::superuser_row_needs_superuser
        );
        crate::auth::object_permissions::register_framework_object_permission!(
            $table,
            "delete",
            crate::auth::object_permissions::superuser_row_needs_superuser
        );
    };
}
pub(crate) use lock_user_credentials;

#[cfg(all(test, feature = "tenancy", any(feature = "mcp", feature = "admin-sso")))]
mod tests {
    use super::*;

    #[cfg(all(feature = "tenancy", feature = "mcp"))]
    #[test]
    fn credential_owner_is_superuser_only() {
        for table in ["rustango_api_keys", "rustango_agents"] {
            for action in [AdminWrite::Add, AdminWrite::Change] {
                assert_eq!(
                    superuser_fields(table, action),
                    ["user_id"],
                    "{table} {action:?}"
                );
            }
        }
    }

    /// Both user tables lock the superuser grant and the login credentials.
    #[cfg(all(feature = "tenancy", feature = "admin-sso"))]
    #[test]
    fn user_credentials_are_superuser_only() {
        for table in ["rustango_users", "rustango_admin_users"] {
            let mut add = superuser_fields(table, AdminWrite::Add);
            add.sort_unstable();
            assert_eq!(add, ["email", "is_superuser"], "{table}");
            let mut change = superuser_fields(table, AdminWrite::Change);
            change.sort_unstable();
            assert_eq!(
                change,
                ["email", "is_superuser", "password_hash"],
                "{table}"
            );
            for action in ["change", "delete"] {
                assert!(
                    crate::auth::object_permissions::has_hook(table, action),
                    "{table} {action}"
                );
            }
        }
    }
}
