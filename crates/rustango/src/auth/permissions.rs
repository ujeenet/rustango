//! Permissions: the role engine and helpers reached by model type.
//! Needs `tenancy`, which owns the tables.
//!
//! The typed helpers take `T: Model`, so you do not write the codename
//! string by hand:
//!
//! ```ignore
//! // By string, still supported:
//! rustango::auth::permissions::has_perm(uid, "post.change", &pool).await?;
//!
//! // By model type:
//! rustango::auth::permissions::has_perm_for_model::<Post>(uid, "change", &pool).await?;
//! ```
//!
//! Codenames stay `{table}.{action}`; the typed helpers just build that
//! string from `T::SCHEMA.table`.
//!
//! ## Security
//!
//! Two things defeat a check here. An active user with `is_superuser`
//! passes every one, whatever their roles say. And renaming a model's
//! table changes its codename, so old permission rows stop matching
//! and silently grant nothing; re-run `auto_create_permissions` and
//! migrate the rows after a rename.
//!
//! A check returning `false` only means "no permission". It does not
//! hide the object, so still filter your queries by tenant and owner.
//!
//! All five tables are proper [`Model`] types — you can use the full
//! queryset ORM, the auto-admin, and `make_migrations` sees them as
//! baseline (they live in the bootstrap snapshot, not user migrations).
//!
//! ## Tables (per-tenant, created via [`ensure_tables`])
//!
//! | Model | Table | Description |
//! |---|---|---|
//! | [`Permission`] | `rustango_permissions` | Known codenames, one per model action |
//! | [`Role`] | `rustango_roles` | Named groups of permissions |
//! | [`RolePermission`] | `rustango_role_permissions` | Codename → role |
//! | [`UserRole`] | `rustango_user_roles` | User → role membership |
//! | [`UserPermission`] | `rustango_user_permissions` | Per-user overrides |
//!
//! ## Codename convention
//!
//! `{model_table}.{action}` — e.g. `post.add`, `post.change`,
//! `post.delete`, `post.view`. Superusers pass every check.
//!
//! ## Effective permission resolution (one round trip, exact codenames)
//!
//! `has_perm(uid, codename, pool)`:
//! 1. Superuser short-circuit → true.
//! 2. Explicit per-user denial (`granted = false`) → false.
//! 3. Explicit per-user grant (`granted = true`) → true.
//! 4. Any role the user belongs to grants `codename` → true.
//! 5. Default → false.
//!
//! ## ORM usage
//!
//! ```ignore
//! // List all roles
//! let roles = Role::objects().order_by(Role::name, false).fetch(&pool).await?;
//!
//! // Which roles does a user belong to?
//! let memberships = UserRole::objects()
//!     .where_(UserRole::user_id.eq(alice.id))
//!     .fetch(&pool)
//!     .await?;
//!
//! // What codenames does a role grant?
//! let perms = RolePermission::objects()
//!     .where_(RolePermission::role_id.eq(editor_role.id))
//!     .fetch(&pool)
//!     .await?;
//! ```

use crate::core::Model as _;
use crate::core::{
    Assignment, DeleteQuery, Filter, InsertQuery, Op, SqlValue, UpdateQuery, WhereExpr,
};
use crate::sql::sqlx;
use crate::sql::Auto;
use crate::Model;

use crate::auth::user::User;
use crate::tenancy::TenancyError;

// ------------------------------------------------------------------ Reserved codenames (issue #311)

/// Reserved permission codename gating the framework's auto-admin
/// surface (`/__admin/`, `/admin/`). Issue #311.
///
/// Granting this codename to a user (or to a role they belong to)
/// lets them load the framework admin without `is_superuser = true`.
/// Superusers bypass this check (and every other codename check) —
/// the bypass is baked into [`has_perm`].
///
/// Downstream consuming crates (`rustango-cms`, etc.) declare their
/// own admin codenames following the same convention:
/// `auth.access_<crate>_admin`. They seed the row at their own
/// migration time and check it with
/// [`crate::auth::decorators::permission_required`].
pub const ACCESS_ADMIN_CODENAME: &str = "auth.access_admin";

/// The permission that approves or rejects SSO sign-ups. Superusers always may.
/// Here, not in `auth::sso`, because the seed below names it.
#[cfg(feature = "sso")]
pub const APPROVE_SIGNUP_CODENAME: &str = "sso.approve_signup";

/// Logical "table" prefix used when seeding non-model-bound codenames
/// into `rustango_permissions`. The auto-admin model-CRUD codenames
/// use the model's actual table name; reserved cross-cutting
/// codenames like [`ACCESS_ADMIN_CODENAME`] sit under the `auth`
/// namespace.
const AUTH_NAMESPACE: &str = "auth";

// ------------------------------------------------------------------ Typed ids

pub use crate::core::UserId;

/// A [`Role`] primary key, as the permission API takes it.
///
/// Distinct from [`UserId`] so a swapped `(role, user)` call does not compile.
///
/// ```compile_fail,E0308
/// use rustango::auth::permissions::{assign_role, Grantor, RoleId, UserId};
/// async fn swapped(pool: &rustango::sql::Pool) {
///     let (user, role) = (UserId::new(1), RoleId::new(2));
///     assign_role(Grantor::System, role, user, pool).await.unwrap();
/// }
/// ```
///
/// ```no_run
/// use rustango::auth::permissions::{assign_role, Grantor, RoleId, UserId};
/// async fn in_order(pool: &rustango::sql::Pool) {
///     let (user, role) = (UserId::new(1), RoleId::new(2));
///     assign_role(Grantor::System, user, role, pool).await.unwrap();
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoleId(i64);

impl RoleId {
    /// Wrap a raw `rustango_roles.id`.
    #[must_use]
    pub const fn new(id: i64) -> Self {
        Self(id)
    }

    /// The raw id.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for RoleId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl Role {
    /// This role's [`RoleId`]; errors when the row was never saved.
    ///
    /// # Errors
    /// [`UnsavedRow`](crate::sql::UnsavedRow) when `id` is unset.
    pub fn role_id(&self) -> Result<RoleId, crate::sql::UnsavedRow> {
        self.id.require().map(RoleId)
    }
}

impl User {
    /// This user's [`UserId`]; errors when the row was never saved.
    ///
    /// # Errors
    /// [`UnsavedRow`](crate::sql::UnsavedRow) when `id` is unset.
    pub fn user_id(&self) -> Result<UserId, crate::sql::UnsavedRow> {
        self.id.require().map(UserId::new)
    }
}

// ------------------------------------------------------------------ Models

/// A permission codename bound to a logical table.
/// Composite-unique on `(table_name, codename)`.
///
/// Historically this table was created by hand-written DDL
/// (`ENSURE_SQL`) and had no model, so it was invisible to
/// `makemigrations`. It now carries a real `#[derive(Model)]` so the
/// migration engine owns it like every other framework table.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_permissions", app = "tenancy", access = "admin_only",
    display = "codename",
    // `unique_together` values are emitted verbatim as index columns
    // (no field→column resolution in the macro), so use the DB column
    // name `table_name` here even though the Rust field is `perm_table`.
    unique_together = "table_name, codename",
    admin(
        list_display = "perm_table, codename, name",
        search_fields = "perm_table, codename, name",
        ordering = "perm_table, codename",
    )
)]
pub struct Permission {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// Logical table the codename applies to (e.g. `post`, or `auth`
    /// for framework-level codenames like `access_admin`). Mapped to the
    /// existing `table_name` column (the Rust field avoids colliding
    /// with the derived `table_name()` accessor).
    #[rustango(column = "table_name", max_length = 150)]
    #[rustango(
        help_text = "Table the permission applies to, e.g. `post`, or `auth` for framework permissions such as `access_admin`."
    )]
    #[rustango(verbose_name = "Table")]
    pub perm_table: String,
    /// Permission codename — `{table}.{action}` or a reserved name.
    #[rustango(max_length = 100)]
    #[rustango(
        help_text = "What it allows, as `<table>.<action>`, e.g. `post.change`. Roles and users are granted codenames."
    )]
    #[rustango(verbose_name = "Codename")]
    pub codename: String,
    /// Human-readable label.
    #[rustango(max_length = 255, default = "''")]
    #[rustango(help_text = "Readable name, e.g. `Can change post`.")]
    #[rustango(verbose_name = "Name")]
    pub name: String,
}

/// A named group of permissions.
///
/// Assign a user to a role via [`UserRole`]; grant codenames to a role
/// via [`RolePermission`].
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_roles",
    app = "tenancy",
    access = "admin_only",
    display = "name",
    audit(track = "name, description, managed"),
    admin(
        list_display = "name, description, managed",
        search_fields = "name, description",
        ordering = "name",
    )
)]
pub struct Role {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// Human-readable name. Unique within the tenant.
    #[rustango(max_length = 150, unique)]
    #[rustango(help_text = "Role name, e.g. `editor`. Unique within the tenant.")]
    #[rustango(verbose_name = "Name")]
    pub name: String,
    #[rustango(max_length = 500)]
    #[rustango(help_text = "What the role is for. Shown in the admin only.")]
    #[rustango(verbose_name = "Description")]
    pub description: String,
    /// Flexible role metadata — display config, feature flags, UI
    /// hints. Never read by the permission engine.
    #[rustango(default = "'{}'")]
    #[rustango(
        help_text = "Free-form JSON for your app, e.g. `{\"theme\": \"dark\"}`. The framework never reads it. Default `{}`."
    )]
    #[rustango(verbose_name = "Data")]
    pub data: serde_json::Value,
    /// Made or adopted by the framework: seeds and SSO role maps find a role
    /// by name only when this is set, and only a superuser may change it.
    #[rustango(default = "false")]
    #[rustango(
        help_text = "On: seeds and SSO role maps may use this role by name. Only a superuser can rename, delete or change it."
    )]
    #[rustango(verbose_name = "Managed")]
    pub managed: bool,
}

/// One codename granted to a role. Composite key (role_id, codename)
/// enforced by DB unique constraint; surrogate `id` for ORM compat.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_role_permissions",
    app = "tenancy",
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
pub struct RolePermission {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// The role this permission belongs to.
    #[rustango(fk = "rustango_roles", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The role that gets the permission.")]
    #[rustango(verbose_name = "Role")]
    pub role_id: i64,
    /// Permission codename — `{table}.{action}`, e.g. `post.change`.
    #[rustango(max_length = 100)]
    #[rustango(
        help_text = "The permission granted, e.g. `post.change`. Every member of the role gets it."
    )]
    #[rustango(verbose_name = "Codename")]
    pub codename: String,
}

/// Membership row linking a user to a role.
/// Surrogate `id` for ORM compat; unique constraint on `(user_id, role_id)`.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_user_roles",
    app = "tenancy",
    access = "admin_only",
    unique_together = "user_id, role_id",
    audit(track = "user_id, role_id"),
    admin(list_display = "user_id, role_id", ordering = "user_id, role_id",)
)]
pub struct UserRole {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// `rustango_users.id`
    #[rustango(fk = "rustango_users", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The user who belongs to the role.")]
    #[rustango(verbose_name = "User")]
    pub user_id: i64,
    /// `rustango_roles.id`
    #[rustango(fk = "rustango_roles", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The role. The user gets each of its permissions.")]
    #[rustango(verbose_name = "Role")]
    pub role_id: i64,
}

/// Per-user permission override. `granted = true` adds a codename
/// explicitly; `granted = false` denies it even if a role would grant it.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_user_permissions",
    app = "tenancy",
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
pub struct UserPermission {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// `rustango_users.id`
    #[rustango(fk = "rustango_users", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The user this override is for.")]
    #[rustango(verbose_name = "User")]
    pub user_id: i64,
    /// Permission codename — `{table}.{action}`.
    #[rustango(max_length = 100)]
    #[rustango(help_text = "The permission, e.g. `post.delete`.")]
    #[rustango(verbose_name = "Codename")]
    pub codename: String,
    /// `true` = explicit grant; `false` = explicit denial.
    #[rustango(default = "true")]
    #[rustango(
        help_text = "On: the user has the permission. Off: an explicit denial, which wins over any role that grants it."
    )]
    #[rustango(verbose_name = "Granted")]
    pub granted: bool,
    /// Extra context on this override — reason, granted-by, expiry
    /// hints. Never read by `has_perm`.
    #[rustango(default = "'{}'")]
    #[rustango(
        help_text = "Free-form JSON about the override, e.g. `{\"reason\": \"audit\"}`. Permission checks never read it. Default `{}`."
    )]
    #[rustango(verbose_name = "Data")]
    pub data: serde_json::Value,
}

// ------------------------------------------------------------------ ensure_tables (DDL)

/// Create the five permission tables (`Permission`, `Role`, `RolePermission`,
/// `UserRole`, `UserPermission`) and the audit log on `pool` if they are
/// missing; safe to repeat.
///
/// # Errors
/// Driver failures other than "already exists".
pub async fn ensure_tables(pool: &crate::sql::Pool) -> Result<(), crate::sql::ExecError> {
    // Drift-free (v0.47): emit the permission tables straight from their
    // `Model::SCHEMA` via the migration engine's render path — tables +
    // FK constraints + the composite-unique indexes — instead of the old
    // hand-written per-dialect `ENSURE_SQL` strings. Idempotent: `render`
    // emits plain CREATE, so "already exists" is swallowed.
    let snapshot = crate::migrate::SchemaSnapshot::from_models(&[
        Permission::SCHEMA,
        Role::SCHEMA,
        RolePermission::SCHEMA,
        UserRole::SCHEMA,
        UserPermission::SCHEMA,
    ]);
    crate::migrate::apply_idempotent(pool, &snapshot).await?;
    // Every grant change leaves an audit row.
    crate::orm::audit::ensure_table(pool).await?;
    Ok(())
}

// ------------------------------------------------------------------ has_perm

/// Whether `uid` holds `codename`, on every backend.
///
/// One round trip, the same read as [`user_permissions`] and every
/// request-scoped check, so they cannot disagree. It returns the user's
/// grant and denial rows, a handful for a typical user.
///
/// Codenames compare exactly, case included, on every backend: MySQL's
/// case-insensitive collation is not consulted.
///
/// Resolution order:
/// 1. Inactive or missing user → false
/// 2. Superuser → true
/// 3. Explicit per-user denial (`granted = false`) → false
/// 4. Explicit per-user grant (`granted = true`) → true
/// 5. Any role the user belongs to grants `codename` → true
/// 6. Default → false
///
/// # Errors
/// Driver / SQL failures.
pub async fn has_perm(
    uid: UserId,
    codename: &str,
    pool: &crate::sql::Pool,
) -> Result<bool, TenancyError> {
    Ok(Effective::read(uid, pool).await?.has(codename))
}

// ------------------------------------------------------------------ Role management (ORM-backed)

/// Create a managed role and return its id, on every backend. For app code,
/// seeds and the CLI: the role is the one [`get_or_create_role`] finds.
///
/// # Errors
/// A database error.
pub async fn create_role(
    name: &str,
    description: &str,
    pool: &crate::sql::Pool,
) -> Result<RoleId, TenancyError> {
    let mut role = Role {
        id: Auto::default(),
        name: name.to_owned(),
        description: description.to_owned(),
        data: serde_json::Value::Object(serde_json::Map::new()),
        managed: true,
    };
    role.save(pool).await?;
    Ok(role.role_id()?)
}

/// Get an existing role by name or create one, on any backend. Returns the id.
///
/// Safe under concurrent callers: insert-or-ignore on the unique `name`,
/// then a separate read, so the loser sees the winner's committed row.
/// The insert skips `Role` save hooks; only the call that created the
/// role leaves an audit row.
///
/// # Errors
/// * [`TenancyError::Exec`] on a failed read or insert.
/// * [`TenancyError::Validation`] when the insert was ignored yet no role has
///   the name, e.g. a unique-key clash on another column.
pub async fn get_or_create_role(
    name: &str,
    description: &str,
    pool: &crate::sql::Pool,
) -> Result<RoleId, TenancyError> {
    if let Some(id) = managed_role_by_name(name, pool).await? {
        return Ok(id);
    }
    let (name_s, description) = (name.to_owned(), description.to_owned());
    in_write_tx(pool, move |tx| {
        Box::pin(async move {
            let query = InsertQuery {
                model: Role::SCHEMA,
                columns: vec!["name", "description", "data", "managed"],
                values: vec![
                    SqlValue::from(name_s.clone()),
                    SqlValue::from(description.clone()),
                    SqlValue::Json(serde_json::json!({})),
                    SqlValue::from(true),
                ],
                returning: vec![],
                on_conflict: None,
                generated: vec![],
            };
            // Audited only when this call made the row, not a racing one.
            if !crate::sql::insert_or_ignore_tx(tx, &query).await? {
                return Ok(());
            }
            // The audited create, as `Role::save` writes it.
            let rows = roles_named(&[name_s.clone()]).fetch_on(&mut *tx).await?;
            let entries = rows
                .iter()
                .filter(|r| r.name == name_s)
                .map(|r| {
                    let op = crate::orm::audit::AuditOp::Create;
                    let changes = crate::orm::audit::snapshot_changes(&role_fields(r));
                    grant_entry(Role::SCHEMA.table, &r.id, op, Grantor::System, changes)
                })
                .collect();
            emit_grants(tx, entries).await
        })
    })
    .await?;
    // A new statement, so a fresh snapshot sees a racing winner's row.
    managed_role_by_name(name, pool).await?.ok_or_else(|| {
        TenancyError::Validation(format!("role `{name}` was not created and is not there"))
    })
}

/// Mark the role named `name` managed, so [`get_or_create_role`] and SSO role
/// maps may use it. An operator's step, e.g. after upgrading: a seed that
/// calls it on a name users can create gives up what `managed` protects.
///
/// # Errors
/// [`TenancyError::Validation`] when no role has the name, or a database error.
pub async fn adopt_role(name: &str, pool: &crate::sql::Pool) -> Result<RoleId, TenancyError> {
    let name_s = name.to_owned();
    in_write_tx(pool, move |tx| {
        Box::pin(async move {
            let rows = roles_named(&[name_s.clone()]).fetch_on(&mut *tx).await?;
            let Some(role) = rows.into_iter().find(|r| r.name == name_s) else {
                return Err(TenancyError::Validation(format!(
                    "no role is named `{name_s}`"
                )));
            };
            let Some(id) = role.id.get().copied().filter(|_| !role.managed) else {
                return Ok(());
            };
            let adopt = UpdateQuery {
                model: Role::SCHEMA,
                set: vec![Assignment::new("managed", SqlValue::from(true))],
                where_clause: WhereExpr::Predicate(Filter::new("id", Op::Eq, SqlValue::I64(id))),
            };
            crate::sql::update_tx(&adopt, tx).await?;
            let now = Role {
                managed: true,
                ..role.clone()
            };
            let diff = crate::orm::audit::diff_changes(&role_fields(&role), &role_fields(&now));
            let op = crate::orm::audit::AuditOp::Update;
            emit_grants(
                tx,
                vec![grant_entry(
                    Role::SCHEMA.table,
                    &role.id,
                    op,
                    Grantor::System,
                    diff,
                )],
            )
            .await
        })
    })
    .await?;
    managed_role_by_name(name, pool)
        .await?
        .ok_or_else(|| TenancyError::Validation(format!("role `{name}` was not adopted")))
}

fn role_fields(r: &Role) -> [(&'static str, serde_json::Value); 3] {
    [
        ("name", serde_json::json!(r.name)),
        ("description", serde_json::json!(r.description)),
        ("managed", serde_json::json!(r.managed)),
    ]
}

/// The roles named `names`; the column may compare case-blind, so callers
/// keep only exact names.
fn roles_named(names: &[String]) -> crate::query::QuerySet<Role> {
    let list = SqlValue::List(names.iter().cloned().map(SqlValue::String).collect());
    Role::objects().filter("name__in", list)
}

/// Of `rows`, the roles named exactly `names`; refused when one is not managed,
/// so a role a user made never stands in for one the framework looks up.
fn only_managed(rows: Vec<Role>, names: &[String]) -> Result<Vec<Role>, GrantRefusal> {
    let named: Vec<Role> = rows
        .into_iter()
        .filter(|r| names.contains(&r.name))
        .collect();
    match named.iter().find(|r| !r.managed) {
        Some(r) => Err(GrantRefusal::Unmanaged {
            name: r.name.clone(),
        }),
        None => Ok(named),
    }
}

/// The managed roles named exactly `names`, in `tx`: the lookup seeds and
/// SSO role maps use.
///
/// # Errors
/// [`GrantRefusal::Unmanaged`] when a role with one of the names is not
/// managed, or a database error.
#[cfg(feature = "sso")]
pub(crate) async fn managed_roles_named_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    names: &[String],
) -> Result<Vec<Role>, TenancyError> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let rows = roles_named(names).fetch_on(&mut *tx).await?;
    Ok(only_managed(rows, names)?)
}

async fn managed_role_by_name(
    name: &str,
    pool: &crate::sql::Pool,
) -> Result<Option<RoleId>, TenancyError> {
    use crate::sql::FetcherPool as _;
    let names = [name.to_owned()];
    let rows = roles_named(&names).fetch(pool).await?;
    match only_managed(rows, &names)?.first() {
        Some(r) => Ok(Some(r.role_id()?)),
        None => Ok(None),
    }
}

/// Whether `uid` holds any of `codenames`, on every backend, in one
/// read of the user's effective permissions.
///
/// # Errors
/// As [`has_perm`].
pub async fn has_any_perm(
    uid: UserId,
    codenames: &[&str],
    pool: &crate::sql::Pool,
) -> Result<bool, TenancyError> {
    if codenames.is_empty() {
        return Ok(false);
    }
    let held = Effective::read(uid, pool).await?;
    Ok(codenames.iter().any(|c| held.has(c)))
}

/// Whether `uid` holds all of `codenames`, on every backend, in one
/// read of the user's effective permissions.
/// An empty list grants nothing: requiring no codename is a mistake.
///
/// # Errors
/// As [`has_perm`].
pub async fn has_all_perms(
    uid: UserId,
    codenames: &[&str],
    pool: &crate::sql::Pool,
) -> Result<bool, TenancyError> {
    if codenames.is_empty() {
        return Ok(false);
    }
    let held = Effective::read(uid, pool).await?;
    Ok(codenames.iter().all(|c| held.has(c)))
}

/// The `(id, name)` of each role `uid` belongs to, on every backend.
///
/// Reuses
/// [`user_roles_qs`] and projects to `(id, name)` pairs.
///
/// # Errors
/// As [`user_roles_qs`].
pub async fn user_roles(
    uid: UserId,
    pool: &crate::sql::Pool,
) -> Result<Vec<(RoleId, String)>, TenancyError> {
    let roles = user_roles_qs(uid, pool).await?;
    Ok(roles
        .into_iter()
        .map(|r| Ok((r.role_id()?, r.name)))
        .collect::<Result<_, crate::sql::UnsavedRow>>()?)
}

// ------------------------------------------------------------------ Grant changes

/// Who changes roles and grants. Every grant write names one, so the
/// anti-escalation rule in one place can judge it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Grantor {
    /// App code, a migration, the CLI or SSO role sync: trusted, not checked.
    System,
    /// A signed-in user. A superuser passes; anyone else may only grant or
    /// revoke codenames they hold, and never touch their own roles or grants.
    User(UserId),
}

/// Why a role or grant change was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum GrantRefusal {
    /// The grantor does not hold this codename.
    #[error("you can only grant or revoke permissions you hold; you do not hold `{codename}`")]
    NotHeld {
        /// The codename the grantor lacks.
        codename: String,
    },
    /// The change is to the grantor's own roles or permissions.
    #[error("you cannot change your own roles or permissions")]
    OwnGrants,
    /// No user stands behind the change, so the rule cannot judge it.
    #[error("only a superuser can change roles or permissions here")]
    Unidentified,
    /// The change renames, deletes, or sets or clears `managed` on a managed role.
    #[error("only a superuser can rename, delete or change the managed role `{name}`")]
    Managed {
        /// The role's name.
        name: String,
    },
    /// A seed or SSO role map looked up a role by name, and the role with
    /// that name is not managed: it is not used in the framework's stead.
    #[error(
        "the role `{name}` is not managed, so it is not used by name; a superuser can mark it managed"
    )]
    Unmanaged {
        /// The role's name.
        name: String,
    },
}

/// One change to who holds what, as the rule judges it.
#[derive(Debug, Clone)]
pub(crate) enum GrantChange {
    /// A codename granted to or revoked from a role.
    RolePerm { role: RoleId, codename: String },
    /// A user added to or removed from a role.
    Membership { user: UserId, role: RoleId },
    /// A user's own grant or denial of a codename.
    UserPerm { user: UserId, codename: String },
    /// A role deleted or renamed, as it stood before the write: either
    /// moves its codenames off its members or onto whoever its name means.
    WholeRole {
        codenames: Vec<String>,
        members: Vec<UserId>,
    },
    /// A managed role renamed or deleted, or `managed` set or cleared.
    ManagedRole { name: String },
}

/// A grant check that did not pass: refused, or its reads failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GrantCheckError {
    #[error(transparent)]
    Refused(#[from] GrantRefusal),
    #[error(transparent)]
    Exec(#[from] crate::sql::ExecError),
}

impl From<GrantCheckError> for TenancyError {
    fn from(e: GrantCheckError) -> Self {
        match e {
            GrantCheckError::Refused(r) => r.into(),
            GrantCheckError::Exec(e) => e.into(),
        }
    }
}

/// The anti-escalation rule, the one check every grant write goes through:
/// the helpers here and the admin. Reads in `tx`, so it sees the write's state.
///
/// # Errors
/// [`GrantCheckError::Refused`], or a driver error.
pub(crate) async fn check_grants(
    tx: &mut crate::sql::PoolTx<'_>,
    by: Grantor,
    changes: &[GrantChange],
) -> Result<(), GrantCheckError> {
    let Grantor::User(uid) = by else {
        return Ok(());
    };
    if changes.is_empty() {
        return Ok(());
    }
    let held = Effective::read_on(uid, &mut *tx).await?;
    if held.superuser {
        return Ok(());
    }
    for change in changes {
        let (own, needed) = match change {
            GrantChange::ManagedRole { name } => {
                return Err(GrantRefusal::Managed { name: name.clone() }.into());
            }
            GrantChange::RolePerm { role, codename } => {
                (is_member(tx, uid, *role).await?, vec![codename.clone()])
            }
            GrantChange::Membership { user, role } => {
                (*user == uid, role_codenames(tx, *role).await?)
            }
            GrantChange::UserPerm { user, codename } => (*user == uid, vec![codename.clone()]),
            GrantChange::WholeRole { codenames, members } => {
                (members.contains(&uid), codenames.clone())
            }
        };
        if own {
            return Err(GrantRefusal::OwnGrants.into());
        }
        if let Some(codename) = needed.into_iter().find(|c| !held.has(c)) {
            return Err(GrantRefusal::NotHeld { codename }.into());
        }
    }
    Ok(())
}

async fn is_member(
    tx: &mut crate::sql::PoolTx<'_>,
    user: UserId,
    role: RoleId,
) -> Result<bool, crate::sql::ExecError> {
    UserRole::objects()
        .filter("user_id", user.get())
        .filter("role_id", role.get())
        .exists_on(&mut *tx)
        .await
}

async fn role_codenames(
    tx: &mut crate::sql::PoolTx<'_>,
    role: RoleId,
) -> Result<Vec<String>, crate::sql::ExecError> {
    let rows = RolePermission::objects()
        .filter("role_id", role.get())
        .fetch_on(&mut *tx)
        .await?;
    Ok(rows.into_iter().map(|r| r.codename).collect())
}

/// Run `write` in a write transaction on `pool`: committed on success.
async fn in_write_tx<F>(pool: &crate::sql::Pool, write: F) -> Result<(), TenancyError>
where
    F: for<'t> FnOnce(
        &'t mut crate::sql::PoolTx<'static>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), TenancyError>> + Send + 't>,
    >,
{
    let mut tx = crate::sql::write_tx(pool).await?;
    match write(&mut tx).await {
        Ok(()) => Ok(tx.commit().await?),
        Err(e) => {
            // The write's error is the one to report.
            let _ = tx.rollback().await;
            Err(e)
        }
    }
}

/// The audit entry of one grant row write, attributed to `by`.
fn grant_entry(
    table: &'static str,
    id: &Auto<i64>,
    op: crate::orm::audit::AuditOp,
    by: Grantor,
    changes: serde_json::Value,
) -> crate::orm::audit::PendingEntry {
    use crate::orm::audit::{current_source, AuditSource, PendingEntry};
    let source = match by {
        Grantor::User(u) => AuditSource::User { id: u.to_string() },
        Grantor::System => current_source(),
    };
    let pk = id.get().map(ToString::to_string).unwrap_or_default();
    PendingEntry::new(table, pk, op, source, changes)
}

async fn emit_grants(
    tx: &mut crate::sql::PoolTx<'_>,
    entries: Vec<crate::orm::audit::PendingEntry>,
) -> Result<(), TenancyError> {
    if !entries.is_empty() {
        crate::orm::audit::__emit_many_tx(tx, &entries).await?;
    }
    Ok(())
}

fn role_perm_snapshot(r: &RolePermission) -> serde_json::Value {
    crate::orm::audit::snapshot_changes(&[
        ("role_id", serde_json::json!(r.role_id)),
        ("codename", serde_json::json!(r.codename)),
    ])
}

fn user_role_snapshot(r: &UserRole) -> serde_json::Value {
    crate::orm::audit::snapshot_changes(&[
        ("user_id", serde_json::json!(r.user_id)),
        ("role_id", serde_json::json!(r.role_id)),
    ])
}

fn user_perm_fields(r: &UserPermission) -> [(&'static str, serde_json::Value); 3] {
    [
        ("user_id", serde_json::json!(r.user_id)),
        ("codename", serde_json::json!(r.codename)),
        ("granted", serde_json::json!(r.granted)),
    ]
}

/// The rows of `role` granting `codename`, by the column's collation.
async fn role_perm_rows(
    tx: &mut crate::sql::PoolTx<'_>,
    role: RoleId,
    codename: &str,
) -> Result<Vec<RolePermission>, crate::sql::ExecError> {
    RolePermission::objects()
        .filter("role_id", role.get())
        .filter("codename", codename.to_owned())
        .fetch_on(&mut *tx)
        .await
}

async fn user_role_rows(
    tx: &mut crate::sql::PoolTx<'_>,
    user: UserId,
    role: RoleId,
) -> Result<Vec<UserRole>, crate::sql::ExecError> {
    UserRole::objects()
        .filter("user_id", user.get())
        .filter("role_id", role.get())
        .fetch_on(&mut *tx)
        .await
}

async fn user_perm_rows(
    tx: &mut crate::sql::PoolTx<'_>,
    user: UserId,
    codename: &str,
) -> Result<Vec<UserPermission>, crate::sql::ExecError> {
    UserPermission::objects()
        .filter("user_id", user.get())
        .filter("codename", codename.to_owned())
        .fetch_on(&mut *tx)
        .await
}

/// Grant `codename` to a role, on every backend. `by` is judged by the
/// anti-escalation rule; the grant leaves an audit row.
///
/// # Errors
/// [`TenancyError::GrantRefused`], or a database error.
pub async fn grant_role_perm(
    by: Grantor,
    role_id: RoleId,
    codename: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    let codename = codename.to_owned();
    in_write_tx(pool, move |tx| {
        Box::pin(async move {
            let change = GrantChange::RolePerm {
                role: role_id,
                codename: codename.clone(),
            };
            check_grants(tx, by, &[change]).await?;
            let query = InsertQuery {
                model: RolePermission::SCHEMA,
                columns: vec!["role_id", "codename"],
                values: vec![
                    SqlValue::from(role_id.get()),
                    SqlValue::from(codename.clone()),
                ],
                returning: vec![],
                on_conflict: None,
                generated: vec![],
            };
            // A racing call that made the row audits it, not this one.
            if !crate::sql::insert_or_ignore_tx(tx, &query).await? {
                return Ok(());
            }
            let created = role_perm_rows(tx, role_id, &codename).await?;
            let entries = created
                .iter()
                .map(|r| {
                    let op = crate::orm::audit::AuditOp::Create;
                    grant_entry(
                        RolePermission::SCHEMA.table,
                        &r.id,
                        op,
                        by,
                        role_perm_snapshot(r),
                    )
                })
                .collect();
            emit_grants(tx, entries).await
        })
    })
    .await
}

/// Revoke `codename` from a role, on every backend. Judged and audited
/// as [`grant_role_perm`].
///
/// # Errors
/// [`TenancyError::GrantRefused`], or a database error.
pub async fn revoke_role_perm(
    by: Grantor,
    role_id: RoleId,
    codename: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    let codename = codename.to_owned();
    in_write_tx(pool, move |tx| {
        Box::pin(async move {
            let change = GrantChange::RolePerm {
                role: role_id,
                codename: codename.clone(),
            };
            check_grants(tx, by, &[change]).await?;
            let gone = role_perm_rows(tx, role_id, &codename).await?;
            let query = DeleteQuery {
                model: RolePermission::SCHEMA,
                where_clause: WhereExpr::and_predicates(vec![
                    Filter {
                        column: "role_id",
                        op: Op::Eq,
                        value: SqlValue::from(role_id.get()),
                    },
                    Filter {
                        column: "codename",
                        op: Op::Eq,
                        value: SqlValue::from(codename.as_str()),
                    },
                ]),
            };
            crate::sql::delete_tx(&query, tx).await?;
            let entries = gone
                .iter()
                .map(|r| {
                    let op = crate::orm::audit::AuditOp::Delete;
                    grant_entry(
                        RolePermission::SCHEMA.table,
                        &r.id,
                        op,
                        by,
                        role_perm_snapshot(r),
                    )
                })
                .collect();
            emit_grants(tx, entries).await
        })
    })
    .await
}

/// Add a user to a role, on every backend. Judged and audited as
/// [`grant_role_perm`]: a non-superuser must hold every codename of the role.
///
/// # Errors
/// [`TenancyError::GrantRefused`], or a database error.
pub async fn assign_role(
    by: Grantor,
    user_id: UserId,
    role_id: RoleId,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    in_write_tx(pool, move |tx| {
        Box::pin(assign_role_tx(tx, by, user_id, role_id))
    })
    .await
}

/// [`assign_role`] inside an open transaction.
///
/// # Errors
/// As [`assign_role`].
pub async fn assign_role_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    by: Grantor,
    user_id: UserId,
    role_id: RoleId,
) -> Result<(), TenancyError> {
    let change = GrantChange::Membership {
        user: user_id,
        role: role_id,
    };
    check_grants(tx, by, &[change]).await?;
    let query = InsertQuery {
        model: UserRole::SCHEMA,
        columns: vec!["user_id", "role_id"],
        values: vec![SqlValue::from(user_id.get()), SqlValue::from(role_id.get())],
        returning: vec![],
        on_conflict: None,
        generated: vec![],
    };
    // A racing call that made the row audits it, not this one.
    if !crate::sql::insert_or_ignore_tx(tx, &query).await? {
        return Ok(());
    }
    let created = user_role_rows(tx, user_id, role_id).await?;
    let entries = created
        .iter()
        .map(|r| {
            let op = crate::orm::audit::AuditOp::Create;
            grant_entry(UserRole::SCHEMA.table, &r.id, op, by, user_role_snapshot(r))
        })
        .collect();
    emit_grants(tx, entries).await
}

/// [`remove_role`] inside an open transaction.
///
/// # Errors
/// As [`remove_role`].
pub async fn remove_role_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    by: Grantor,
    user_id: UserId,
    role_id: RoleId,
) -> Result<(), TenancyError> {
    let change = GrantChange::Membership {
        user: user_id,
        role: role_id,
    };
    check_grants(tx, by, &[change]).await?;
    let gone = user_role_rows(tx, user_id, role_id).await?;
    let query = DeleteQuery {
        model: UserRole::SCHEMA,
        where_clause: WhereExpr::and_predicates(vec![
            Filter {
                column: "user_id",
                op: Op::Eq,
                value: SqlValue::from(user_id.get()),
            },
            Filter {
                column: "role_id",
                op: Op::Eq,
                value: SqlValue::from(role_id.get()),
            },
        ]),
    };
    crate::sql::delete_tx(&query, tx).await?;
    let entries = gone
        .iter()
        .map(|r| {
            let op = crate::orm::audit::AuditOp::Delete;
            grant_entry(UserRole::SCHEMA.table, &r.id, op, by, user_role_snapshot(r))
        })
        .collect();
    emit_grants(tx, entries).await
}

/// Remove a user from a role, on every backend. Judged and audited as
/// [`assign_role`].
///
/// # Errors
/// [`TenancyError::GrantRefused`], or a database error.
pub async fn remove_role(
    by: Grantor,
    user_id: UserId,
    role_id: RoleId,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    in_write_tx(pool, move |tx| {
        Box::pin(remove_role_tx(tx, by, user_id, role_id))
    })
    .await
}

/// Grant or deny `codename` to one user, on every backend. Judged and
/// audited as [`grant_role_perm`]; a denial counts as a change too.
///
/// # Errors
/// [`TenancyError::GrantRefused`], or a database error.
pub async fn set_user_perm(
    by: Grantor,
    user_id: UserId,
    codename: &str,
    granted: bool,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    let codename = codename.to_owned();
    in_write_tx(pool, move |tx| {
        Box::pin(async move {
            let change = GrantChange::UserPerm {
                user: user_id,
                codename: codename.clone(),
            };
            check_grants(tx, by, &[change]).await?;
            let query = InsertQuery {
                model: UserPermission::SCHEMA,
                columns: vec!["user_id", "codename", "granted", "data"],
                values: vec![
                    SqlValue::from(user_id.get()),
                    SqlValue::from(codename.clone()),
                    SqlValue::from(granted),
                    SqlValue::Json(serde_json::json!({})),
                ],
                returning: vec![],
                on_conflict: None,
                generated: vec![],
            };
            let table = UserPermission::SCHEMA.table;
            // Only the call that made the row audits its create; any
            // other call updates the row it then reads.
            if crate::sql::insert_or_ignore_tx(tx, &query).await? {
                let entries = user_perm_rows(tx, user_id, &codename)
                    .await?
                    .iter()
                    .map(|r| {
                        let now = crate::orm::audit::snapshot_changes(&user_perm_fields(r));
                        grant_entry(table, &r.id, crate::orm::audit::AuditOp::Create, by, now)
                    })
                    .collect();
                return emit_grants(tx, entries).await;
            }
            let mut entries = Vec::new();
            for row in user_perm_rows(tx, user_id, &codename).await? {
                if row.granted == granted {
                    continue;
                }
                let Some(id) = row.id.get().copied() else {
                    continue;
                };
                let flip = UpdateQuery {
                    model: UserPermission::SCHEMA,
                    set: vec![Assignment::new("granted", SqlValue::from(granted))],
                    where_clause: WhereExpr::Predicate(Filter::new(
                        "id",
                        Op::Eq,
                        SqlValue::I64(id),
                    )),
                };
                crate::sql::update_tx(&flip, tx).await?;
                let was = user_perm_fields(&row);
                let now = UserPermission { granted, ..row };
                let diff = crate::orm::audit::diff_changes(&was, &user_perm_fields(&now));
                let op = crate::orm::audit::AuditOp::Update;
                entries.push(grant_entry(table, &now.id, op, by, diff));
            }
            emit_grants(tx, entries).await
        })
    })
    .await
}

/// Drop a user's own grant or denial of `codename`, on every backend.
/// Judged and audited as [`set_user_perm`].
///
/// # Errors
/// [`TenancyError::GrantRefused`], or a database error.
pub async fn clear_user_perm(
    by: Grantor,
    user_id: UserId,
    codename: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    let codename = codename.to_owned();
    in_write_tx(pool, move |tx| {
        Box::pin(async move {
            let change = GrantChange::UserPerm {
                user: user_id,
                codename: codename.clone(),
            };
            check_grants(tx, by, &[change]).await?;
            let gone = user_perm_rows(tx, user_id, &codename).await?;
            let query = DeleteQuery {
                model: UserPermission::SCHEMA,
                where_clause: WhereExpr::and_predicates(vec![
                    Filter {
                        column: "user_id",
                        op: Op::Eq,
                        value: SqlValue::from(user_id.get()),
                    },
                    Filter {
                        column: "codename",
                        op: Op::Eq,
                        value: SqlValue::from(codename.as_str()),
                    },
                ]),
            };
            crate::sql::delete_tx(&query, tx).await?;
            let entries = gone
                .iter()
                .map(|r| {
                    grant_entry(
                        UserPermission::SCHEMA.table,
                        &r.id,
                        crate::orm::audit::AuditOp::Delete,
                        by,
                        crate::orm::audit::snapshot_changes(&user_perm_fields(r)),
                    )
                })
                .collect();
            emit_grants(tx, entries).await
        })
    })
    .await
}

/// The anti-escalation rule for one admin write on a grant table, in its
/// transaction: [`Self::before`] reads the rows the write changes,
/// [`Self::check`] judges them with the rows it leaves.
pub(crate) struct AdminGrantWrite {
    /// `None` when the table holds no grants.
    model: Option<&'static crate::core::ModelSchema>,
    before: Vec<serde_json::Value>,
    /// Of the roles written: their codenames and members, read before an FK
    /// cascade can take them.
    role_perms: Vec<RolePermission>,
    user_roles: Vec<UserRole>,
}

impl AdminGrantWrite {
    /// The rows `pks` of `model` before the write, and a role's codenames
    /// and members; nothing off the grant tables.
    ///
    /// # Errors
    /// Driver errors.
    pub(crate) async fn before(
        tx: &mut crate::sql::PoolTx<'_>,
        model: &'static crate::core::ModelSchema,
        pks: &[SqlValue],
    ) -> Result<Self, crate::sql::ExecError> {
        let mut write = Self {
            model: None,
            before: Vec::new(),
            role_perms: Vec::new(),
            user_roles: Vec::new(),
        };
        if !is_grant_table(model.table) {
            return Ok(write);
        }
        write.model = Some(model);
        write.before = grant_rows(tx, model, pks).await?;
        if model.table == Role::SCHEMA.table && !pks.is_empty() {
            let ids = SqlValue::List(pks.to_vec());
            write.role_perms = RolePermission::objects()
                .filter_op("role_id", Op::In, ids.clone())
                .fetch_on(&mut *tx)
                .await?;
            write.user_roles = UserRole::objects()
                .filter_op("role_id", Op::In, ids)
                .fetch_on(&mut *tx)
                .await?;
        }
        Ok(write)
    }

    /// Judge the write: the rows it removed or changed, and `after_pks` as
    /// written. `by` is `None` when no user stands behind the request.
    ///
    /// # Errors
    /// [`GrantCheckError::Refused`], or a driver error.
    pub(crate) async fn check(
        self,
        tx: &mut crate::sql::PoolTx<'_>,
        by: Option<Grantor>,
        after_pks: &[SqlValue],
    ) -> Result<(), GrantCheckError> {
        let Some(model) = self.model else {
            return Ok(());
        };
        let after = grant_rows(tx, model, after_pks).await?;
        let changes = self.changes(model, &after);
        match by {
            Some(by) => check_grants(tx, by, &changes).await,
            None if changes.is_empty() => Ok(()),
            None => Err(GrantRefusal::Unidentified.into()),
        }
    }

    /// What the write changes, as the rule judges it.
    fn changes(
        &self,
        model: &crate::core::ModelSchema,
        after: &[serde_json::Value],
    ) -> Vec<GrantChange> {
        if model.table != Role::SCHEMA.table {
            let rows = self.before.iter().chain(after);
            return rows
                .filter_map(|row| row_change(model.table, row))
                .collect();
        }
        // A deleted role revokes its codenames from its members; a renamed
        // one hands them to whoever looks the role up by its new name.
        let id_of = |row: &serde_json::Value| row.get("id").and_then(serde_json::Value::as_i64);
        let name_of = |row: &serde_json::Value| {
            let name = row.get("name").and_then(serde_json::Value::as_str);
            name.unwrap_or_default().to_owned()
        };
        let mut changes = Vec::new();
        for row in &self.before {
            let Some(id) = id_of(row) else {
                continue;
            };
            let kept = after.iter().find(|a| id_of(a) == Some(id));
            let renamed = kept.is_none_or(|a| a.get("name") != row.get("name"));
            // Seeds and SSO role maps find a managed role by its name.
            if managed(row) && (renamed || kept.is_some_and(|a| !managed(a))) {
                changes.push(GrantChange::ManagedRole { name: name_of(row) });
            }
            if renamed {
                changes.push(GrantChange::WholeRole {
                    codenames: (self.role_perms.iter())
                        .filter(|r| r.role_id == id)
                        .map(|r| r.codename.clone())
                        .collect(),
                    members: (self.user_roles.iter())
                        .filter(|r| r.role_id == id)
                        .map(|r| UserId::new(r.user_id))
                        .collect(),
                });
            }
        }
        for row in after.iter().filter(|a| managed(a)) {
            let was = self.before.iter().find(|b| id_of(b) == id_of(row));
            if !was.is_some_and(managed) {
                changes.push(GrantChange::ManagedRole { name: name_of(row) });
            }
        }
        changes
    }
}

/// A role row's `managed`, as a JSON bool or a 0/1 integer.
fn managed(row: &serde_json::Value) -> bool {
    match row.get("managed") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(v) => v.as_i64().is_some_and(|n| n != 0),
        None => false,
    }
}

/// The tables that say who holds what.
pub(crate) const GRANT_TABLES: [&str; 4] = [
    Role::SCHEMA.table,
    RolePermission::SCHEMA.table,
    UserRole::SCHEMA.table,
    UserPermission::SCHEMA.table,
];

fn is_grant_table(table: &str) -> bool {
    GRANT_TABLES.contains(&table)
}

/// The rows `pks` of `model`, in one read.
async fn grant_rows(
    tx: &mut crate::sql::PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    pks: &[SqlValue],
) -> Result<Vec<serde_json::Value>, crate::sql::ExecError> {
    if pks.is_empty() {
        return Ok(Vec::new());
    }
    let fields: Vec<_> = model.scalar_fields().collect();
    let q = crate::core::SelectQuery::by_pk_in(model, "id", pks.to_vec());
    crate::sql::select_rows_as_json_tx(tx, &q, &fields).await
}

/// The change one stored or written grant row stands for.
fn row_change(table: &str, row: &serde_json::Value) -> Option<GrantChange> {
    let int = |k: &str| row.get(k).and_then(serde_json::Value::as_i64);
    let text = |k: &str| {
        row.get(k)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    if table == RolePermission::SCHEMA.table {
        Some(GrantChange::RolePerm {
            role: RoleId(int("role_id")?),
            codename: text("codename")?,
        })
    } else if table == UserRole::SCHEMA.table {
        Some(GrantChange::Membership {
            user: UserId::new(int("user_id")?),
            role: RoleId(int("role_id")?),
        })
    } else if table == UserPermission::SCHEMA.table {
        Some(GrantChange::UserPerm {
            user: UserId::new(int("user_id")?),
            codename: text("codename")?,
        })
    } else {
        None
    }
}

/// The roles `user_id` belongs to, by name, on every backend.
///
/// # Errors
/// Driver / SQL failures from the SELECT.
pub async fn user_roles_qs(
    user_id: UserId,
    pool: &crate::sql::Pool,
) -> Result<Vec<Role>, crate::sql::ExecError> {
    use crate::sql::FetcherPool as _;
    let role_ids = UserRole::objects()
        .filter("user_id", user_id.get())
        .values_list_flat("role_id")
        .compile()?;
    Role::objects()
        .where_in_subquery("id", role_ids)
        .order_by(&[("name", false)])
        .fetch(pool)
        .await
}

/// Every codename granted to `uid` by roles or per-user rows, on every
/// backend. A superuser gets only those explicit grants here, though
/// [`has_perm`] passes them on every codename. An inactive user holds none.
///
/// # Errors
/// Driver / SQL failures.
pub async fn user_permissions(
    uid: UserId,
    pool: &crate::sql::Pool,
) -> Result<Vec<String>, TenancyError> {
    Ok(Effective::read(uid, pool).await?.codenames)
}

/// What [`has_perm`] answers for `uid`, for every codename at once.
#[derive(Debug, Default)]
pub(crate) struct Effective {
    superuser: bool,
    /// Sorted by the database's collation.
    codenames: Vec<String>,
}

impl Effective {
    /// One statement: the active user's row, its role grants and its
    /// per-user rows. No user row means inactive or gone, so nothing held.
    pub(crate) async fn read(uid: UserId, pool: &crate::sql::Pool) -> Result<Self, TenancyError> {
        Ok(Self::read_on(uid, pool).await?)
    }

    /// [`Self::read`] on any executor, a write transaction included.
    pub(crate) async fn read_on<'c, E: crate::sql::SqlExecutor<'c>>(
        uid: UserId,
        exec: E,
    ) -> Result<Self, crate::sql::ExecError> {
        use crate::core::SqlValue;
        // Raw SQL because the ORM's `union_all` combines one model, and this reads three tables in one round trip.
        let dialect = exec.dialect();
        let users_t = dialect.quote_ident("rustango_users");
        let user_perms_t = dialect.quote_ident("rustango_user_permissions");
        let user_roles_t = dialect.quote_ident("rustango_user_roles");
        let role_perms_t = dialect.quote_ident("rustango_role_permissions");
        let [p1, p2, p3] = [1, 2, 3].map(|n| dialect.placeholder(n));
        let true_lit = dialect.bool_literal(true);
        let sql = format!(
            "SELECT NULL AS codename, u.is_superuser AS flag FROM {users_t} u \
             WHERE u.id = {p1} AND u.active = {true_lit} \
             UNION ALL \
             SELECT rp.codename, {true_lit} FROM {user_roles_t} ur \
             JOIN {role_perms_t} rp ON rp.role_id = ur.role_id \
             WHERE ur.user_id = {p2} \
             UNION ALL \
             SELECT codename, granted FROM {user_perms_t} WHERE user_id = {p3} \
             ORDER BY codename"
        );
        let uid_v = SqlValue::I64(uid.get());
        let binds = crate::sql::BindParams::check(dialect, vec![uid_v.clone(); 3])
            .map_err(crate::sql::ExecError::from)?;
        let rows = crate::sql::run_on(exec, &sql, binds, decode_effective_row).await?;
        Ok(Self::resolve(rows))
    }

    /// `(codename, flag)` rows to what is held. Codenames compare here,
    /// exactly: in SQL, MySQL's collation would fold case for a denial.
    fn resolve(rows: Vec<(Option<String>, bool)>) -> Self {
        let (mut active, mut superuser) = (false, false);
        let (mut granted, mut denied) = (Vec::new(), std::collections::HashSet::new());
        for (codename, flag) in rows {
            match codename {
                None => (active, superuser) = (true, flag),
                Some(c) if flag => granted.push(c),
                Some(c) => {
                    denied.insert(c);
                }
            }
        }
        if !active {
            return Self::default();
        }
        // A codename granted by a role and directly is listed once.
        let mut seen = std::collections::HashSet::new();
        let codenames = granted
            .into_iter()
            .filter(|c| !denied.contains(c) && seen.insert(c.clone()))
            .collect();
        Self {
            superuser,
            codenames,
        }
    }

    /// Whether `codename` is held; a superuser holds every one.
    pub(crate) fn has(&self, codename: &str) -> bool {
        self.superuser || self.codenames.iter().any(|c| c == codename)
    }

    /// The flag and codenames, for a serializer's caller context.
    #[cfg(feature = "serializer")]
    pub(crate) fn parts(&self) -> (bool, &[String]) {
        (self.superuser, &self.codenames)
    }
}

/// `(codename, flag)`; MySQL and SQLite store the flag as an integer.
fn decode_effective_row(
    row: crate::sql::RowRef<'_>,
) -> Result<(Option<String>, bool), sqlx::Error> {
    use sqlx::Row as _;
    Ok(match row {
        #[cfg(feature = "postgres")]
        crate::sql::RowRef::Postgres(r) => (r.try_get("codename")?, r.try_get("flag")?),
        #[cfg(feature = "mysql")]
        crate::sql::RowRef::Mysql(r) => (r.try_get("codename")?, r.try_get::<i64, _>("flag")? != 0),
        #[cfg(feature = "sqlite")]
        crate::sql::RowRef::Sqlite(r) => {
            (r.try_get("codename")?, r.try_get::<i64, _>("flag")? != 0)
        }
    })
}

/// The caller's [`Effective`] permissions, read once per request: a
/// request extension, so nothing outlives the request or crosses tenants.
/// Keyed by user and pool, so a check on another database reads afresh.
#[derive(Clone, Default)]
pub(crate) struct RequestPerms(
    std::sync::Arc<std::sync::Mutex<Vec<(UserId, crate::sql::PoolId, std::sync::Arc<Effective>)>>>,
);

impl RequestPerms {
    /// The request's cache, put into `ext` when missing.
    pub(crate) fn install(ext: &mut axum::http::Extensions) -> Self {
        if let Some(cache) = ext.get::<Self>() {
            return cache.clone();
        }
        let cache = Self::default();
        ext.insert(cache.clone());
        cache
    }

    /// The request's cache, or one for this check alone when no gate installed it.
    pub(crate) fn of(ext: &axum::http::Extensions) -> Self {
        ext.get::<Self>().cloned().unwrap_or_default()
    }

    /// `uid`'s permissions on `pool`, read on first use.
    pub(crate) async fn get(
        &self,
        uid: UserId,
        pool: &crate::sql::Pool,
    ) -> Result<std::sync::Arc<Effective>, TenancyError> {
        if let Some(held) = self.cached(uid, pool) {
            return Ok(held);
        }
        let held = std::sync::Arc::new(Effective::read(uid, pool).await?);
        self.lock()
            .push((uid, crate::sql::PoolId::of(pool), held.clone()));
        Ok(held)
    }

    fn cached(&self, uid: UserId, pool: &crate::sql::Pool) -> Option<std::sync::Arc<Effective>> {
        self.lock()
            .iter()
            .find(|(u, p, _)| *u == uid && p.is(pool))
            .map(|(_, _, held)| held.clone())
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, Vec<(UserId, crate::sql::PoolId, std::sync::Arc<Effective>)>>
    {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The caller's codenames, read at most once per request and shared with
/// the request's permission gates. As an extractor it reads the auth
/// layer's user, else the tenant session's, on the request's tenant:
/// `401` without one, `403` for a credential of another tenant.
///
/// ```no_run
/// use rustango::auth::permissions::CallerPerms;
///
/// // A handler takes `perms: CallerPerms` as an argument.
/// fn may_report(perms: &CallerPerms) -> bool {
///     perms.has_any(&["report.view", "report.edit"])
/// }
/// ```
#[derive(Clone, Debug)]
pub struct CallerPerms(std::sync::Arc<Effective>);

impl CallerPerms {
    /// `uid`'s codenames on `pool`, through the request's cache in `ext`:
    /// for a route whose pool is not the tenant context's.
    ///
    /// # Errors
    /// Driver / SQL failures.
    pub async fn read(
        ext: &mut axum::http::Extensions,
        uid: UserId,
        pool: &crate::sql::Pool,
    ) -> Result<Self, TenancyError> {
        Ok(Self(RequestPerms::install(ext).get(uid, pool).await?))
    }

    /// Whether `codename` is held; a superuser holds every one.
    #[must_use]
    pub fn has(&self, codename: &str) -> bool {
        self.0.has(codename)
    }

    /// Whether one of `codenames` is held; `false` for an empty list.
    #[must_use]
    pub fn has_any(&self, codenames: &[&str]) -> bool {
        codenames.iter().any(|c| self.0.has(c))
    }

    /// Whether every one of `codenames` is held; `false` for an empty list.
    #[must_use]
    pub fn has_all(&self, codenames: &[&str]) -> bool {
        !codenames.is_empty() && codenames.iter().all(|c| self.0.has(c))
    }

    /// Whether the caller is an active superuser.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.0.superuser
    }

    /// Whether `rule` passes.
    #[must_use]
    pub fn satisfies(&self, rule: &PermRule) -> bool {
        match &rule.0 {
            Need::All(c) => !c.is_empty() && c.iter().all(|c| self.0.has(c)),
            Need::Any(c) => c.iter().any(|c| self.0.has(c)),
        }
    }
}

/// The codenames a permission gate requires: one, all of a list, or any
/// of a list. An empty list admits nobody. A `&str` or `String` is one
/// codename; an array is all of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermRule(Need);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Need {
    All(Box<[String]>),
    Any(Box<[String]>),
}

impl PermRule {
    /// Every one of `codenames`.
    #[must_use]
    pub fn all(codenames: &[&str]) -> Self {
        Self(Need::All(codenames.iter().map(|&c| c.to_owned()).collect()))
    }

    /// At least one of `codenames`.
    #[must_use]
    pub fn any(codenames: &[&str]) -> Self {
        Self(Need::Any(codenames.iter().map(|&c| c.to_owned()).collect()))
    }
}

impl From<&str> for PermRule {
    fn from(codename: &str) -> Self {
        Self::all(&[codename])
    }
}

impl From<String> for PermRule {
    fn from(codename: String) -> Self {
        Self(Need::All(Box::new([codename])))
    }
}

/// Every one of the codenames.
impl<const N: usize> From<[&str; N]> for PermRule {
    fn from(codenames: [&str; N]) -> Self {
        Self::all(&codenames)
    }
}

impl std::fmt::Display for PermRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Need::All(c) => f.write_str(&c.join(", ")),
            Need::Any(c) => write!(f, "one of {}", c.join(", ")),
        }
    }
}

// ------------------------------------------------------------------ Codename helpers

/// Standard four codenames for a model table (`add`, `change`, `delete`, `view`).
#[must_use]
pub fn model_codenames(table: &str) -> [String; 4] {
    [
        format!("{table}.add"),
        format!("{table}.change"),
        format!("{table}.delete"),
        format!("{table}.view"),
    ]
}

/// Create the permission rows of every registered model, on every backend.
///
/// Unlike [`ensure_tables`], this is *not* redundant with the
/// bootstrap migration: the migration creates the `rustango_permissions`
/// table but cannot know which models the binary has compiled in.
/// This walks the runtime `inventory::<ModelEntry>` and seeds one row
/// per `(model_table, action)` for every model carrying
/// `#[rustango(permissions)]`. Idempotent via `ON CONFLICT DO NOTHING`
/// (supported on PG, SQLite ≥ 3.24, MySQL via the IGNORE-style
/// `INSERT ... ON CONFLICT(...) DO NOTHING` which sqlx routes through
/// the `insert_pool` IR emitter).
///
/// PG path used a single `UNNEST($1::text[], $2::text[], $3::text[])`
/// to insert every row in one round-trip. SQLite + MySQL have no
/// `UNNEST` of parallel arrays, so the `_pool` variant builds one
/// `InsertQuery` per (table, action) and dispatches via `insert_pool`
/// — N round-trips for N codenames, where N ≤ `(model_count × 4)`.
/// Typical projects have <50 models, so this is <200 short
/// INSERTs at boot, well under a second.
///
/// # Errors
/// Driver / SQL failures from any of the per-row inserts.
pub async fn auto_create_permissions(pool: &crate::sql::Pool) -> Result<(), TenancyError> {
    use crate::core::{inventory, ModelEntry};

    // Seed the framework-reserved codenames first — they aren't
    // model-bound so the inventory loop below doesn't cover them.
    // Issue #311.
    seed_reserved_codename(
        pool,
        AUTH_NAMESPACE,
        ACCESS_ADMIN_CODENAME,
        "Can access framework admin",
    )
    .await?;
    #[cfg(feature = "sso")]
    seed_reserved_codename(
        pool,
        "rustango_sso_pending_signups",
        APPROVE_SIGNUP_CODENAME,
        "Can approve SSO sign-ups",
    )
    .await?;
    for (codename, name) in [
        (crate::orm::audit::VIEW_CODENAME, "Can view the audit log"),
        (
            crate::orm::audit::DELETE_CODENAME,
            "Can clean up the audit log",
        ),
    ] {
        // Listed under the audit table; `AuditLog` seeds no CRUD rows.
        seed_reserved_codename(pool, "rustango_audit_log", codename, name).await?;
    }

    let action_names = [
        ("add", "Can add"),
        ("change", "Can change"),
        ("delete", "Can delete"),
        ("view", "Can view"),
    ];

    for entry in inventory::iter::<ModelEntry> {
        if !entry.schema.permissions {
            continue;
        }
        let table = entry.schema.table;
        let model_name = entry.schema.name;
        // `default_permissions` — the model's chosen subset of the CRUD
        // codename set. An empty slice (the default) means all four.
        // When non-empty, the seeder only emits codenames whose action
        // appears in the list.
        let allowed_actions = entry.schema.default_permissions;
        let action_allowed = |action: &str| -> bool {
            allowed_actions.is_empty() || allowed_actions.contains(&action)
        };
        // `permissions` — extra (codename, name) pairs seeded
        // alongside the auto CRUD codenames so apps can declare custom
        // authorization buckets (`("approve", "Can approve posts")`).
        // The codename is stored as `<table>.<codename>` for consistency
        // with the CRUD codenames the loop below seeds.
        for (codename, display) in entry.schema.extra_permissions {
            let dialect = pool.dialect();
            let perm_t = dialect.quote_ident("rustango_permissions");
            let table_col = dialect.quote_ident("table_name");
            let codename_col = dialect.quote_ident("codename");
            let name_col = dialect.quote_ident("name");
            let p1 = dialect.placeholder(1);
            let p2 = dialect.placeholder(2);
            let p3 = dialect.placeholder(3);
            let conflict_tail = dialect.insert_on_conflict_skip(&[&table_col, &codename_col]);
            let sql = format!(
                "INSERT INTO {perm_t} ({table_col}, {codename_col}, {name_col}) \
                 VALUES ({p1}, {p2}, {p3}) \
                 {conflict_tail}"
            );
            let full_codename = format!("{table}.{codename}");
            crate::sql::raw_execute_pool(
                &sql,
                vec![
                    SqlValue::from(table.to_owned()),
                    SqlValue::from(full_codename),
                    SqlValue::from((*display).to_owned()),
                ],
                pool,
            )
            .await
            .map_err(|e| {
                TenancyError::Validation(format!(
                    "auto_create_permissions: INSERT for `{table}.{codename}` failed: {e}"
                ))
            })?;
        }
        for (action, verb) in &action_names {
            if !action_allowed(action) {
                continue;
            }
            // Hand-rolled `INSERT … ON CONFLICT (...) DO NOTHING`
            // via the dialect emitter — `rustango_permissions` isn't
            // a `#[derive(Model)]` so we can't go through the ORM
            // IR (`InsertQuery` needs a `&'static ModelSchema`).
            // Pattern mirrors `audit::audit_select_sql` from v0.37.
            let dialect = pool.dialect();
            let perm_t = dialect.quote_ident("rustango_permissions");
            let table_col = dialect.quote_ident("table_name");
            let codename_col = dialect.quote_ident("codename");
            let name_col = dialect.quote_ident("name");
            let p1 = dialect.placeholder(1);
            let p2 = dialect.placeholder(2);
            let p3 = dialect.placeholder(3);
            // PG / SQLite emit `ON CONFLICT (col1, col2) DO NOTHING`;
            // MySQL emits `ON DUPLICATE KEY UPDATE <pivot> = <pivot>`.
            // The dialect picks the right tail; the unique index on
            // (`table_name`, `codename`) is what both forms target.
            let conflict_tail = dialect.insert_on_conflict_skip(&[&table_col, &codename_col]);
            let sql = format!(
                "INSERT INTO {perm_t} ({table_col}, {codename_col}, {name_col}) \
                 VALUES ({p1}, {p2}, {p3}) \
                 {conflict_tail}"
            );
            let codename = format!("{table}.{action}");
            let display = format!("{verb} {model_name}");
            crate::sql::raw_execute_pool(
                &sql,
                vec![
                    SqlValue::from(table.to_owned()),
                    SqlValue::from(codename),
                    SqlValue::from(display),
                ],
                pool,
            )
            .await
            .map_err(|e| {
                TenancyError::Validation(format!(
                    "auto_create_permissions: INSERT for `{table}.{action}` failed: {e}"
                ))
            })?;
        }
    }
    Ok(())
}

/// Idempotently insert one row into `rustango_permissions` for a
/// non-model-bound (cross-cutting) codename. Used by
/// [`auto_create_permissions`] to seed reserved codenames like
/// [`ACCESS_ADMIN_CODENAME`]. Downstream consuming crates can call
/// this directly at their own migration time to register their own
/// reserved codenames (e.g. `auth.access_cms_admin`).
///
/// # Errors
/// Driver / SQL failures from the INSERT.
pub async fn seed_reserved_codename(
    pool: &crate::sql::Pool,
    namespace: &str,
    codename: &str,
    display_name: &str,
) -> Result<(), TenancyError> {
    let dialect = pool.dialect();
    let perm_t = dialect.quote_ident("rustango_permissions");
    let table_col = dialect.quote_ident("table_name");
    let codename_col = dialect.quote_ident("codename");
    let name_col = dialect.quote_ident("name");
    let p1 = dialect.placeholder(1);
    let p2 = dialect.placeholder(2);
    let p3 = dialect.placeholder(3);
    let conflict_tail = dialect.insert_on_conflict_skip(&[&table_col, &codename_col]);
    let sql = format!(
        "INSERT INTO {perm_t} ({table_col}, {codename_col}, {name_col}) \
         VALUES ({p1}, {p2}, {p3}) \
         {conflict_tail}"
    );
    crate::sql::raw_execute_pool(
        &sql,
        vec![
            SqlValue::from(namespace.to_owned()),
            SqlValue::from(codename.to_owned()),
            SqlValue::from(display_name.to_owned()),
        ],
        pool,
    )
    .await
    .map_err(|e| {
        TenancyError::Validation(format!(
            "seed_reserved_codename: INSERT for `{codename}` failed: {e}"
        ))
    })?;
    Ok(())
}

#[cfg(test)]
mod admin_config_tests {
    use super::*;
    use crate::core::Model;

    /// v0.28 — every model in this module participates in the auto-admin.
    /// Without admin config, list views render every column raw — usable
    /// but noisy. The configs below pick sensible `list_display` so
    /// operators see role/user IDs + codenames at a glance.
    #[test]
    fn perm_models_carry_admin_config() {
        for (label, schema) in [
            ("Role", Role::SCHEMA),
            ("RolePermission", RolePermission::SCHEMA),
            ("UserRole", UserRole::SCHEMA),
            ("UserPermission", UserPermission::SCHEMA),
        ] {
            assert!(schema.admin.is_some(), "expected admin config on {label}");
        }
    }

    #[test]
    fn perm_models_keep_tenant_scope() {
        // None of these are registry-scoped — they live in each
        // tenant's storage. The scope filter on the admin sidebar
        // must therefore include them when the admin is mounted in
        // tenant mode (which it is by default in `server::Builder`).
        for schema in [
            Role::SCHEMA,
            RolePermission::SCHEMA,
            UserRole::SCHEMA,
            UserPermission::SCHEMA,
        ] {
            assert_eq!(schema.scope, crate::core::ModelScope::Tenant);
        }
    }
}

#[cfg(test)]
mod typed_id_tests {
    use super::*;

    /// An unsaved row has no id to hand out; a saved one round-trips.
    #[test]
    fn row_ids_need_a_saved_row() {
        let mut role = Role {
            id: Auto::default(),
            name: "r".into(),
            description: String::new(),
            data: serde_json::json!({}),
            managed: false,
        };
        assert!(role.role_id().is_err());
        role.id = Auto::Set(7);
        assert_eq!(role.role_id().unwrap(), RoleId::new(7));
        assert_eq!(RoleId::new(7).get(), 7);
        assert_eq!(UserId::new(3).to_string(), "3");
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod empty_list_tests {
    /// An empty codename list grants nothing, even before any lookup.
    #[tokio::test]
    async fn an_empty_list_grants_nothing() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        assert!(!super::has_all_perms(super::UserId::new(1), &[], &pool)
            .await
            .unwrap());
    }
}

// ----- typed entry points -----

/// The four CRUD codenames for `T`: `add`, `change`, `delete`, `view`,
/// each prefixed with `T::SCHEMA.table`. Typed form of
/// [`model_codenames`].
#[must_use]
pub fn model_codenames_for<T: crate::core::Model>() -> [String; 4] {
    model_codenames(T::SCHEMA.table)
}

/// One codename for `T`: `<table>.<action>`. `action` is usually
/// `add`, `change`, `delete` or `view`, but any string works.
#[must_use]
pub fn codename_for<T: crate::core::Model>(action: &str) -> String {
    format!("{}.{action}", T::SCHEMA.table)
}

/// Whether `uid` may do `action` on `T`, on Postgres, SQLite and MySQL.
///
/// # Errors
/// As [`has_perm`].
pub async fn has_perm_for_model<T: crate::core::Model>(
    uid: UserId,
    action: &str,
    pool: &crate::sql::Pool,
) -> Result<bool, TenancyError> {
    has_perm(uid, &codename_for::<T>(action), pool).await
}

/// Grant a role `action` on `T`, on any backend.
///
/// # Errors
/// As [`grant_role_perm`].
pub async fn grant_role_perm_for_model<T: crate::core::Model>(
    by: Grantor,
    role_id: RoleId,
    action: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    grant_role_perm(by, role_id, &codename_for::<T>(action), pool).await
}

/// Revoke a role's `action` on `T`, on any backend.
///
/// # Errors
/// As [`revoke_role_perm`].
pub async fn revoke_role_perm_for_model<T: crate::core::Model>(
    by: Grantor,
    role_id: RoleId,
    action: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    revoke_role_perm(by, role_id, &codename_for::<T>(action), pool).await
}

/// Set a user's own grant or denial of `action` on `T`, on any backend.
///
/// # Errors
/// As [`set_user_perm`].
pub async fn set_user_perm_for_model<T: crate::core::Model>(
    by: Grantor,
    uid: UserId,
    action: &str,
    granted: bool,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    set_user_perm(by, uid, &codename_for::<T>(action), granted, pool).await
}

/// Clear a user's own grant or denial of `action` on `T`, on any backend.
///
/// # Errors
/// As [`clear_user_perm`].
pub async fn clear_user_perm_for_model<T: crate::core::Model>(
    by: Grantor,
    uid: UserId,
    action: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    clear_user_perm(by, uid, &codename_for::<T>(action), pool).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(crate::Model)]
    #[rustango(table = "perm_t_blog_post")]
    #[allow(dead_code)]
    pub struct Post {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 200)]
        pub title: String,
    }

    #[test]
    fn model_codenames_for_resolves_through_schema() {
        let codenames = model_codenames_for::<Post>();
        assert_eq!(codenames[0], "perm_t_blog_post.add");
        assert_eq!(codenames[1], "perm_t_blog_post.change");
        assert_eq!(codenames[2], "perm_t_blog_post.delete");
        assert_eq!(codenames[3], "perm_t_blog_post.view");
    }

    #[test]
    fn codename_for_builds_table_dot_action() {
        assert_eq!(codename_for::<Post>("publish"), "perm_t_blog_post.publish");
    }
}
