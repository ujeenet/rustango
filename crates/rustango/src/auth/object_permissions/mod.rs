//! Per-row permission hooks: one hook per (model, add/change/delete/view)
//! pair, run by the admin and by every [`ViewSet`](crate::api::viewset::ViewSet).
//!
//! An inventory registry of `(table, action, fn(&Parts, Option<&Value>) -> bool)`
//! entries. The admin's create, detail, edit, update and delete handlers and
//! the ViewSet's create, retrieve, update and destroy all consult it: a
//! `"view"` refusal reads as a 404, any other as a 403.
//!
//! A `"view"` hook also drops denied rows from lists. A list runs it over
//! every row its filters and search match, so totals leave denied rows out;
//! past a scan cap it withholds those. A [`register_queryset_scope!`](crate::register_queryset_scope)
//! filter does the same in SQL and scales.
//!
//! `row` is `None` for a collection-level check, such as "may this
//! user reach the add form?", and `Some(&json)` for a row check: every
//! scalar field of the stored row, keyed by field name.
//!
//! ## Usage
//!
//! ```ignore
//! use axum::http::request::Parts;
//! use rustango::auth::object_permissions::Actor;
//! use serde_json::Value;
//!
//! // Only the row's owner may edit or delete it.
//! fn owner_only(parts: &Parts, row: Option<&Value>) -> bool {
//!     let Some(row) = row else { return true };
//!     let owner = row.get("owner_id").and_then(Value::as_i64);
//!     // `owner_id` is a `rustango_users` row; `Actor::AdminUser` (a bare-admin
//!     // login) counts `rustango_admin_users` rows, so it never matches here.
//!     matches!(Actor::of(parts), Actor::TenantUser { id, .. } if Some(id) == owner)
//! }
//! rustango::register_object_permission!("blog_post", "change", owner_only);
//! rustango::register_object_permission!("blog_post", "delete", owner_only);
//! ```
//!
//! ## Compose
//!
//! Every hook on the same `(table, action)` must return `true` for the
//! action to be allowed. The first `false` wins.
//!
//! ## Action names
//!
//! Plain strings, so a new action such as `"approve"` needs no change
//! here. The built-in handlers use `"add"`, `"change"`, `"delete"` and
//! `"view"`; a custom view can call [`is_allowed`](crate::auth::object_permissions::is_allowed) with a name of its own.

mod actor;
pub(crate) mod cascade;
mod fields;
mod scope;

#[cfg(feature = "tenancy")]
pub(crate) use actor::credential_tenant;
pub use actor::{is_superuser, Actor};
pub(crate) use fields::lock_user_credentials;
#[cfg(feature = "template_views")]
pub(crate) use fields::locked_for;
pub(crate) use fields::{superuser_fields, LockedFields};
pub use fields::{AdminSuperuserFields, AdminWrite};
pub use scope::{for_table as queryset_scopes_for, QuerySetScope, QuerySetScopeFn};
pub(crate) use scope::{row_pk, view_hook_rows, warn_scan_cap, ViewHookRows};

use axum::http::request::Parts;
use serde_json::Value;

/// An object-permission hook.
///
/// `row` is `Some(&json)` for a row-level action and `None` for a
/// collection-level one. Return `true` to allow, `false` to deny.
///
/// A plain `fn` pointer, not `Arc<dyn Fn>`, so the registration fits
/// in inventory's const storage, as in every other registry here.
pub type ObjectPermissionFn = fn(&Parts, Option<&Value>) -> bool;

/// Who registered a hook. A ViewSet's `skip_object_permissions()` skips
/// only [`HookOrigin::App`] hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HookOrigin {
    /// Registered through [`register_object_permission!`](crate::register_object_permission!).
    App,
    /// A framework table's own rule; nothing skips it.
    #[doc(hidden)]
    Framework,
}

/// One hook registration for a table and action, collected by
/// inventory via [`register_object_permission!`](crate::register_object_permission!).
#[non_exhaustive]
pub struct ObjectPermission {
    /// Model table. Must equal `ModelSchema::table`.
    pub table: &'static str,
    /// Action name: `"add"`, `"change"`, `"delete"`, `"view"` or your own.
    pub action: &'static str,
    /// The predicate.
    pub check: ObjectPermissionFn,
    /// Who registered it.
    pub origin: HookOrigin,
}

impl ObjectPermission {
    /// One registration, for `inventory::submit!`.
    #[must_use]
    pub const fn new(table: &'static str, action: &'static str, check: ObjectPermissionFn) -> Self {
        Self {
            table,
            action,
            check,
            origin: HookOrigin::App,
        }
    }

    /// Mark it as the framework's own.
    #[must_use]
    pub(crate) const fn framework(mut self) -> Self {
        self.origin = HookOrigin::Framework;
        self
    }
}

inventory::collect!(ObjectPermission);

/// Which hooks a request runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hooks {
    /// Every hook and queryset scope.
    All,
    /// Only the framework's own hooks; no queryset scope.
    FrameworkOnly,
}

impl Hooks {
    fn runs(self, entry: &ObjectPermission) -> bool {
        self == Self::All || entry.origin == HookOrigin::Framework
    }

    /// `true` when every hook of `(table, action)` in this set allows.
    pub(crate) fn allows(
        self,
        table: &str,
        action: &str,
        parts: &Parts,
        row: Option<&Value>,
    ) -> bool {
        inventory::iter::<ObjectPermission>
            .into_iter()
            .filter(|e| e.table == table && e.action == action && self.runs(e))
            .all(|e| (e.check)(parts, row))
    }

    /// `true` when this set holds a hook for `(table, action)`.
    pub(crate) fn any(self, table: &str, action: &str) -> bool {
        inventory::iter::<ObjectPermission>
            .into_iter()
            .any(|e| e.table == table && e.action == action && self.runs(e))
    }

    /// Whether this set holds no queryset scope for `table`.
    pub(crate) fn scope_filters_empty(self, table: &str) -> bool {
        self == Self::FrameworkOnly || scope::for_table(table).is_empty()
    }

    /// The queryset scopes' filters for `table`, ANDed by the caller.
    pub(crate) fn scope_filters(self, table: &str, parts: &Parts) -> Vec<crate::core::Filter> {
        match self {
            Self::All => scope::for_table(table)
                .iter()
                .flat_map(|h| (h.hook)(parts))
                .collect(),
            Self::FrameworkOnly => Vec::new(),
        }
    }

    /// [`Self::scope_filters`] as `WHERE` terms.
    pub(crate) fn scope_where(self, table: &str, parts: &Parts) -> Vec<crate::core::WhereExpr> {
        let filters = self.scope_filters(table, parts);
        filters
            .into_iter()
            .map(crate::core::WhereExpr::Predicate)
            .collect()
    }

    /// The rows of `model` this request reaches: its global scopes, live
    /// rows, and the queryset scopes, ANDed by the caller.
    pub(crate) fn row_scope(
        self,
        model: &'static crate::core::ModelSchema,
        parts: &Parts,
    ) -> Vec<crate::core::WhereExpr> {
        let mut all = model.global_scope_exprs(&[]);
        let scopes = self.scope_filters(model.table, parts);
        all.extend(scopes.into_iter().map(crate::core::WhereExpr::Predicate));
        all
    }

    /// Whether [`Self::judge`] needs the row: "view" or `action` is hooked.
    pub(crate) fn judges(self, table: &str, action: Option<&str>) -> bool {
        std::iter::once("view")
            .chain(action)
            .any(|a| self.any(table, a))
    }

    /// Whether a bulk write judged by `perm`, and by the action's own hook
    /// `named` when it has one, needs the rows.
    #[cfg(feature = "template_views")]
    pub(crate) fn judges_bulk(self, table: &str, (perm, named): (&str, Option<&str>)) -> bool {
        self.judges(table, Some(perm)) || named.is_some_and(|a| self.any(table, a))
    }

    /// The judged rows a bulk write may change: hidden ones drop out, and one
    /// that `perm`'s hook (its verdict) or the action's own `named` refuses
    /// refuses all.
    pub(crate) fn admit_rows(
        self,
        table: &str,
        parts: &Parts,
        judged: impl IntoIterator<Item = (Value, Verdict)>,
        named: Option<&str>,
    ) -> Result<Vec<Value>, Refused> {
        let mut admitted = Vec::new();
        for (row, verdict) in judged {
            let refused = verdict == Verdict::Refused
                || named.is_some_and(|a| !self.allows(table, a, parts, Some(&row)));
            match verdict {
                Verdict::Hidden => {}
                _ if refused => return Err(Refused),
                _ => admitted.push(row),
            }
        }
        Ok(admitted)
    }

    /// The "view" hook, then `action`'s, on a stored `row`.
    pub(crate) fn judge(
        self,
        table: &str,
        parts: &Parts,
        row: &Value,
        action: Option<&str>,
    ) -> Verdict {
        if !self.allows(table, "view", parts, Some(row)) {
            Verdict::Hidden
        } else if action.is_some_and(|a| !self.allows(table, a, parts, Some(row))) {
            Verdict::Refused
        } else {
            Verdict::Allowed
        }
    }

    /// The row `q` selects, locked in `tx`, then [`Self::judge`]d: `None` when
    /// none matches. A write in `tx` then changes the row the hooks saw.
    pub(crate) async fn judge_locked(
        self,
        tx: &mut crate::sql::PoolTx<'_>,
        parts: &Parts,
        q: crate::core::SelectQuery,
        action: Option<&str>,
    ) -> Result<Option<Verdict>, crate::sql::ExecError> {
        let rows = self.judge_locked_rows(tx, parts, q, action).await?;
        Ok(rows.into_iter().next().map(|(_, v)| v))
    }

    /// Every row `q` selects, locked in `tx` by one read, each [`Self::judge`]d.
    pub(crate) async fn judge_locked_rows(
        self,
        tx: &mut crate::sql::PoolTx<'_>,
        parts: &Parts,
        mut q: crate::core::SelectQuery,
        action: Option<&str>,
    ) -> Result<Vec<(Value, Verdict)>, crate::sql::ExecError> {
        q.lock_mode = Some(crate::core::LockMode {
            silent_on_sqlite: true,
            ..crate::core::LockMode::default()
        });
        let fields: Vec<_> = q.model.scalar_fields().collect();
        let rows = crate::sql::select_rows_as_json_tx(tx, &q, &fields).await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let v = self.judge(q.model.table, parts, &row, action);
                (row, v)
            })
            .collect())
    }

    /// Whether an update of `table` has a row to judge or re-check (a queryset
    /// scope, the "view" or "change" hook), so it must run locked in a transaction.
    pub(crate) fn update_rechecks(self, table: &str) -> bool {
        !self.scope_filters_empty(table) || self.judges(table, Some("change"))
    }

    /// Whether [`Self::admits_written`] has anything to check.
    pub(crate) fn checks_written(
        self,
        table: &str,
        scope: &[crate::core::WhereExpr],
        action: Option<&str>,
    ) -> bool {
        !scope.is_empty() || self.judges(table, action)
    }

    /// Whether the row `pk`, as just written in `tx`, is inside `scope` and
    /// [`Self::judge`] allows it: a write may not put a row out of sight.
    pub(crate) async fn admits_written(
        self,
        tx: &mut crate::sql::PoolTx<'_>,
        parts: &Parts,
        (model, pk_field, pk): (
            &'static crate::core::ModelSchema,
            &'static crate::core::FieldSchema,
            crate::core::SqlValue,
        ),
        scope: &[crate::core::WhereExpr],
        action: Option<&str>,
    ) -> Result<bool, crate::sql::ExecError> {
        if !self.checks_written(model.table, scope, action) {
            return Ok(true);
        }
        let mut q = crate::core::SelectQuery::by_pk(model, pk_field.column, pk);
        for s in scope {
            q.where_clause.push_and(s.clone());
        }
        let fields: Vec<_> = model.scalar_fields().collect();
        let row = crate::sql::select_one_row_as_json_tx(tx, &q, &fields).await?;
        Ok(row.is_some_and(|row| self.judge(model.table, parts, &row, action) == Verdict::Allowed))
    }
}

/// A hook refused one of the rows a write would change: a 403.
#[derive(Debug)]
pub(crate) struct Refused;

/// What the hooks decide for one stored row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allowed,
    /// The "view" hook hides it: it reads as absent, a 404.
    Hidden,
    /// Visible, but the action's hook refuses it: a 403.
    Refused,
}

/// `true` when every hook for `(table, action)` returns `true`, or
/// when none is registered. The first `false` wins.
#[must_use]
pub fn is_allowed(table: &str, action: &str, parts: &Parts, row: Option<&Value>) -> bool {
    Hooks::All.allows(table, action, parts, row)
}

/// `true` when any hook is registered for `(table, action)`.
#[must_use]
pub(crate) fn has_hook(table: &str, action: &str) -> bool {
    Hooks::All.any(table, action)
}

/// Register a permission predicate for one model.
///
/// `$action` is usually `"add"`, `"change"`, `"delete"` or `"view"`,
/// which the admin and ViewSets check. Any other name works too: call
/// [`is_allowed`] with it from your own code.
///
/// ```ignore
/// fn allowed(_parts: &axum::http::request::Parts, _row: Option<&serde_json::Value>) -> bool {
///     true
/// }
/// rustango::register_object_permission!("blog_post", "change", allowed);
/// ```
#[macro_export]
macro_rules! register_object_permission {
    ($table:expr, $action:expr, $check:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::auth::object_permissions::ObjectPermission::new(
                $table,
                $action,
                {
                    const _CHECK: $crate::auth::object_permissions::ObjectPermissionFn = $check;
                    _CHECK
                },
            )
        }
    };
}

/// A framework table's hook: `skip_object_permissions()` does not skip it.
macro_rules! register_framework_object_permission {
    ($table:expr, $action:expr, $check:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::auth::object_permissions::ObjectPermission::new(
                $table,
                $action,
                {
                    const _CHECK: $crate::auth::object_permissions::ObjectPermissionFn = $check;
                    _CHECK
                },
            )
            .framework()
        }
    };
}
pub(crate) use register_framework_object_permission;

/// Framework hook: only a superuser, never an API agent or anonymous caller.
#[cfg(feature = "sso")]
pub(crate) fn superuser_only(parts: &Parts, _: Option<&Value>) -> bool {
    is_superuser(parts)
}

/// Framework hook: a superuser's row needs a superuser.
pub(crate) fn superuser_row_needs_superuser(parts: &Parts, row: Option<&Value>) -> bool {
    let row_is_superuser = row.and_then(|r| r.get("is_superuser")).is_some_and(|v| {
        v.as_bool()
            .unwrap_or_else(|| v.as_i64().is_some_and(|n| n != 0))
    });
    !row_is_superuser || is_superuser(parts)
}

/// A locked NOT NULL flag with no column default stores `false`, as an
/// unticked box would; anything else is left to the column default.
pub(crate) fn default_locked_flags(
    model: &'static crate::core::ModelSchema,
    locked: &[&'static str],
    values: &mut Vec<(&'static str, crate::core::SqlValue)>,
) {
    for f in model.scalar_fields() {
        if f.ty == crate::core::FieldType::Bool
            && !f.nullable
            && f.default.is_none()
            && locked.contains(&f.name)
            && !values.iter().any(|(c, _)| *c == f.column)
        {
            values.push((f.column, crate::core::SqlValue::Bool(false)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> Parts {
        axum::http::Request::builder()
            .uri("/")
            .body(())
            .unwrap()
            .into_parts()
            .0
    }

    fn deny(_: &Parts, _: Option<&Value>) -> bool {
        false
    }
    crate::register_object_permission!("op_unit_app", "view", deny);
    register_framework_object_permission!("op_unit_fw", "view", deny);

    #[test]
    fn no_hook_allows() {
        assert!(is_allowed("nonexistent", "change", &parts(), None));
    }

    /// The opt-out drops app hooks and keeps the framework's.
    #[test]
    fn framework_only_skips_app_hooks() {
        let p = parts();
        assert!(!Hooks::All.allows("op_unit_app", "view", &p, None));
        assert!(Hooks::FrameworkOnly.allows("op_unit_app", "view", &p, None));
        assert!(!Hooks::FrameworkOnly.any("op_unit_app", "view"));
        assert!(!Hooks::FrameworkOnly.allows("op_unit_fw", "view", &p, None));
        assert!(Hooks::FrameworkOnly.any("op_unit_fw", "view"));
    }

    #[test]
    fn a_superuser_row_needs_a_superuser() {
        let su = serde_json::json!({"is_superuser": true});
        let su_int = serde_json::json!({"is_superuser": 1});
        let member = serde_json::json!({"is_superuser": false});
        let anon = parts();
        assert!(!superuser_row_needs_superuser(&anon, Some(&su)));
        assert!(!superuser_row_needs_superuser(&anon, Some(&su_int)));
        assert!(superuser_row_needs_superuser(&anon, Some(&member)));
        assert!(superuser_row_needs_superuser(&anon, None));
    }
}
