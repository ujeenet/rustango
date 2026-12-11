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
//! ## Effective permission resolution (single round-trip CTE)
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
use crate::core::{ConflictClause, DeleteQuery, Filter, InsertQuery, Op, SqlValue, WhereExpr};
use crate::orm::shortcuts::PkShortcuts as _;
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
/// use rustango::auth::permissions::{assign_role, RoleId, UserId};
/// async fn swapped(pool: &rustango::sql::Pool) {
///     let (user, role) = (UserId::new(1), RoleId::new(2));
///     assign_role(role, user, pool).await.unwrap();
/// }
/// ```
///
/// ```no_run
/// use rustango::auth::permissions::{assign_role, RoleId, UserId};
/// async fn in_order(pool: &rustango::sql::Pool) {
///     let (user, role) = (UserId::new(1), RoleId::new(2));
///     assign_role(user, role, pool).await.unwrap();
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
    table = "rustango_permissions", app = "tenancy", access = "open",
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
    access = "open",
    display = "name",
    admin(
        list_display = "name, description",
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
}

/// One codename granted to a role. Composite key (role_id, codename)
/// enforced by DB unique constraint; surrogate `id` for ORM compat.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_role_permissions",
    app = "tenancy",
    access = "open",
    display = "codename",
    unique_together = "role_id, codename",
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
    access = "open",
    unique_together = "user_id, role_id",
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
    access = "open",
    display = "codename",
    unique_together = "user_id, codename",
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
    Ok(())
}

// ------------------------------------------------------------------ has_perm (CTE query)

/// Whether `uid` holds `codename`, on every backend.
///
/// **One round trip**:
/// a single `SELECT` with four scalar subqueries (superuser, explicit
/// denial, explicit grant, role-via grant), portable across
/// PG/MySQL/SQLite without dialect-specific `TRUE`/`FALSE` literals or
/// array binding.
///
/// This said "three ORM queries … ≈ 3× the CTE in latency" until 0.57.7.
/// It was wrong in both halves, and it was load-bearing: `MediaPerms`
/// costs one lookup per required codename, so anyone budgeting the gate
/// from this docblock overstated it threefold. The backing tables carry
/// `unique_together (user_id, codename)`, `(user_id, role_id)` and
/// `(role_id, codename)`, so each subquery is an indexed lookup.
///
/// Resolution order:
/// 1. Superuser → true
/// 2. Explicit per-user denial (`granted = false`) → false
/// 3. Explicit per-user grant (`granted = true`) → true
/// 4. Any role the user belongs to grants `codename` → true
/// 5. Default → false
///
/// # Errors
/// Driver / SQL failures.
pub async fn has_perm(
    uid: UserId,
    codename: &str,
    pool: &crate::sql::Pool,
) -> Result<bool, TenancyError> {
    // Hand-built: four scalar subqueries in one SELECT, which the ORM cannot express.
    let dialect = pool.dialect();
    let users_t = dialect.quote_ident("rustango_users");
    let user_perms_t = dialect.quote_ident("rustango_user_permissions");
    let user_roles_t = dialect.quote_ident("rustango_user_roles");
    let role_perms_t = dialect.quote_ident("rustango_role_permissions");
    // v0.38 — bind uid 3 times + codename 2 times. PG `placeholder(n)`
    // generates `$n` which the driver reuses, but MySQL/SQLite use
    // positional `?` so each occurrence must be a distinct bind.
    // Emitting 5 distinct placeholders + binding 5 values is portable
    // across all three.
    let p_uid_a = dialect.placeholder(1);
    let p_uid_b = dialect.placeholder(2);
    let p_cn_a = dialect.placeholder(3);
    let p_uid_c = dialect.placeholder(4);
    let p_cn_b = dialect.placeholder(5);
    // Audit P3 — a 6th uid bind for the `user_active` column so a
    // deactivated user's role/explicit grants don't authorize.
    let p_uid_d = dialect.placeholder(6);
    let true_lit = dialect.bool_literal(true);
    let false_lit = dialect.bool_literal(false);
    let sql = format!(
        "SELECT \
            COALESCE((SELECT is_superuser FROM {users_t} \
                      WHERE id = {p_uid_a} AND active = {true_lit}), {false_lit}) AS is_super, \
            (SELECT granted FROM {user_perms_t} \
                WHERE user_id = {p_uid_b} AND codename = {p_cn_a}) AS explicit_grant, \
            EXISTS(SELECT 1 FROM {user_roles_t} ur \
                   JOIN {role_perms_t} rp ON rp.role_id = ur.role_id \
                   WHERE ur.user_id = {p_uid_c} AND rp.codename = {p_cn_b}) AS via_role, \
            EXISTS(SELECT 1 FROM {users_t} \
                   WHERE id = {p_uid_d} AND active = {true_lit}) AS user_active"
    );
    // #561 — was three byte-similar 5-arg-bind arms differing only
    // in how PG vs MySQL/SQLite decode BOOL vs TINYINT(1)/INTEGER.
    // Collapse onto per-backend `decode_has_perm_*_row` helpers.
    use crate::core::SqlValue;
    // Through the ORM executor, so it joins an open `atomic` block on `pool`.
    let (uid_v, cn) = (SqlValue::I64(uid.get()), || {
        SqlValue::String(codename.to_owned())
    });
    let binds = vec![
        uid_v.clone(),
        uid_v.clone(),
        cn(),
        uid_v.clone(),
        cn(),
        uid_v,
    ];
    let binds = crate::sql::BindParams::check(pool.dialect(), binds)
        .map_err(crate::sql::ExecError::from)?;
    let rows = crate::sql::run_on(pool, &sql, binds, |row| {
        Ok(match row {
            #[cfg(feature = "postgres")]
            crate::sql::RowRef::Postgres(r) => decode_has_perm_pg_row(r),
            #[cfg(feature = "mysql")]
            crate::sql::RowRef::Mysql(r) => decode_has_perm_my_row(r),
            #[cfg(feature = "sqlite")]
            crate::sql::RowRef::Sqlite(r) => decode_has_perm_sq_row(r),
        })
    })
    .await?;
    let (is_super, explicit_grant, via_role, user_active) =
        rows.into_iter().next().ok_or(sqlx::Error::RowNotFound)?;
    if is_super {
        return Ok(true);
    }
    // Audit P3 — a deactivated user holds no permissions, even with a
    // role / explicit grant on the books. (The is_super branch already
    // filters active; this extends it to the grant branches so the
    // primitive is safe even for callers that don't active-check first.)
    if !user_active {
        return Ok(false);
    }
    if let Some(granted) = explicit_grant {
        return Ok(granted);
    }
    Ok(via_role)
}

// ------------------------------------------------------------------ Role management (ORM-backed)

/// Create a role and return its id, on every backend.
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
    };
    role.save(pool).await?;
    Ok(role.role_id()?)
}

/// Get an existing role by name or create one, on any backend. Returns the id.
///
/// Safe under concurrent callers: insert-or-ignore on the unique `name`,
/// then a separate read, so the loser sees the winner's committed row.
/// The insert skips `Role` save hooks.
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
    if let Some(id) = role_id_by_name(name, pool).await? {
        return Ok(id);
    }
    let mut role = Role {
        id: Auto::default(),
        name: name.to_owned(),
        description: description.to_owned(),
        data: serde_json::Value::Object(serde_json::Map::new()),
    };
    role.insert_or_ignore(pool).await?;
    // A new statement, so a fresh snapshot sees a racing winner's row.
    role_id_by_name(name, pool).await?.ok_or_else(|| {
        TenancyError::Validation(format!("role `{name}` was not created and is not there"))
    })
}

async fn role_id_by_name(
    name: &str,
    pool: &crate::sql::Pool,
) -> Result<Option<RoleId>, TenancyError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    let existing: Vec<Role> = Role::objects()
        .where_(Role::name.eq(name.to_owned()))
        .limit(1)
        .fetch(pool)
        .await?;
    Ok(existing
        .into_iter()
        .next()
        .and_then(|r| r.id.get().copied().map(RoleId)))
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

/// Grant `codename` to a role, on every backend.
///
/// # Errors
/// A database error.
pub async fn grant_role_perm(
    role_id: RoleId,
    codename: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    let query = InsertQuery {
        model: RolePermission::SCHEMA,
        columns: vec!["role_id", "codename"],
        values: vec![
            SqlValue::from(role_id.get()),
            SqlValue::from(codename.to_owned()),
        ],
        returning: vec![],
        on_conflict: Some(ConflictClause::DoNothing),
        generated: vec![],
    };
    crate::sql::insert_pool(&query, pool).await?;
    Ok(())
}

/// Revoke `codename` from a role, on every backend.
///
/// # Errors
/// A database error.
pub async fn revoke_role_perm(
    role_id: RoleId,
    codename: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    crate::sql::delete_pool(
        &DeleteQuery {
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
                    value: SqlValue::from(codename),
                },
            ]),
        },
        pool,
    )
    .await?;
    Ok(())
}

/// Add a user to a role, on every backend.
pub async fn assign_role(
    user_id: UserId,
    role_id: RoleId,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    crate::sql::insert_pool(&assign_role_query(user_id, role_id), pool).await?;
    Ok(())
}

fn assign_role_query(user_id: UserId, role_id: RoleId) -> InsertQuery {
    InsertQuery {
        model: UserRole::SCHEMA,
        columns: vec!["user_id", "role_id"],
        values: vec![SqlValue::from(user_id.get()), SqlValue::from(role_id.get())],
        returning: vec![],
        on_conflict: Some(ConflictClause::DoNothing),
        generated: vec![],
    }
}

/// [`assign_role`] inside an open transaction.
///
/// # Errors
/// Driver failures.
pub async fn assign_role_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    user_id: UserId,
    role_id: RoleId,
) -> Result<(), crate::sql::ExecError> {
    crate::sql::insert_tx(&assign_role_query(user_id, role_id), tx).await
}

/// [`remove_role`] inside an open transaction.
///
/// # Errors
/// Driver failures.
pub async fn remove_role_tx(
    tx: &mut crate::sql::PoolTx<'_>,
    user_id: UserId,
    role_id: RoleId,
) -> Result<(), crate::sql::ExecError> {
    crate::sql::delete_tx(&remove_role_query(user_id, role_id), tx)
        .await
        .map(|_| ())
}

/// Remove a user from a role, on every backend.
pub async fn remove_role(
    user_id: UserId,
    role_id: RoleId,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    crate::sql::delete_pool(&remove_role_query(user_id, role_id), pool).await?;
    Ok(())
}

fn remove_role_query(user_id: UserId, role_id: RoleId) -> DeleteQuery {
    DeleteQuery {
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
    }
}

/// Grant or deny `codename` to one user, on every backend.
pub async fn set_user_perm(
    user_id: UserId,
    codename: &str,
    granted: bool,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    let query = InsertQuery {
        model: UserPermission::SCHEMA,
        columns: vec!["user_id", "codename", "granted", "data"],
        values: vec![
            SqlValue::from(user_id.get()),
            SqlValue::from(codename.to_owned()),
            SqlValue::from(granted),
            SqlValue::Json(serde_json::json!({})),
        ],
        returning: vec![],
        on_conflict: Some(ConflictClause::DoUpdate {
            target: vec!["user_id", "codename"],
            update_columns: vec!["granted"],
        }),
        generated: vec![],
    };
    crate::sql::insert_pool(&query, pool).await?;
    Ok(())
}

/// Drop a user's own grant or denial of `codename`, on every backend.
pub async fn clear_user_perm(
    user_id: UserId,
    codename: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    crate::sql::delete_pool(
        &DeleteQuery {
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
                    value: SqlValue::from(codename),
                },
            ]),
        },
        pool,
    )
    .await?;
    Ok(())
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

/// Per-backend decoder for `has_perm`'s 3-column SELECT.
/// Returns `(is_super, explicit_grant, via_role)`.
/// PG decodes the columns as native `bool`; MySQL TINYINT(1) /
/// SQLite INTEGER come back as `i64` 0/1, normalize.
#[cfg(feature = "postgres")]
fn decode_has_perm_pg_row(row: &sqlx::postgres::PgRow) -> (bool, Option<bool>, bool, bool) {
    use sqlx::Row as _;
    (
        row.try_get::<bool, _>("is_super").unwrap_or(false),
        row.try_get::<Option<bool>, _>("explicit_grant")
            .unwrap_or(None),
        row.try_get::<bool, _>("via_role").unwrap_or(false),
        // Audit P3 — user_active; default true so a decode hiccup doesn't
        // wrongly strip a live user's perms (the is_super branch and the
        // gates upstream remain the primary active enforcement).
        row.try_get::<bool, _>("user_active").unwrap_or(true),
    )
}

#[cfg(feature = "mysql")]
fn decode_has_perm_my_row(row: &sqlx::mysql::MySqlRow) -> (bool, Option<bool>, bool, bool) {
    use sqlx::Row as _;
    let is_super: i64 = row.try_get("is_super").unwrap_or(0);
    let explicit: Option<i64> = row.try_get("explicit_grant").unwrap_or(None);
    let via_role: i64 = row.try_get("via_role").unwrap_or(0);
    let user_active: i64 = row.try_get("user_active").unwrap_or(1);
    (
        is_super != 0,
        explicit.map(|v| v != 0),
        via_role != 0,
        user_active != 0,
    )
}

#[cfg(feature = "sqlite")]
fn decode_has_perm_sq_row(row: &sqlx::sqlite::SqliteRow) -> (bool, Option<bool>, bool, bool) {
    use sqlx::Row as _;
    let is_super: i64 = row.try_get("is_super").unwrap_or(0);
    let explicit: Option<i64> = row.try_get("explicit_grant").unwrap_or(None);
    let via_role: i64 = row.try_get("via_role").unwrap_or(0);
    let user_active: i64 = row.try_get("user_active").unwrap_or(1);
    (
        is_super != 0,
        explicit.map(|v| v != 0),
        via_role != 0,
        user_active != 0,
    )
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
    /// One statement: the active user's row joined to its granted, not
    /// denied codenames. No row means inactive or gone, so nothing held.
    pub(crate) async fn read(uid: UserId, pool: &crate::sql::Pool) -> Result<Self, TenancyError> {
        use crate::core::SqlValue;
        // Hand-built: a CTE and a UNION the ORM cannot express.
        let dialect = pool.dialect();
        let users_t = dialect.quote_ident("rustango_users");
        let user_perms_t = dialect.quote_ident("rustango_user_permissions");
        let user_roles_t = dialect.quote_ident("rustango_user_roles");
        let role_perms_t = dialect.quote_ident("rustango_role_permissions");
        let [p1, p2, p3, p4] = [1, 2, 3, 4].map(|n| dialect.placeholder(n));
        let true_lit = dialect.bool_literal(true);
        let false_lit = dialect.bool_literal(false);
        let sql = format!(
            "WITH denied AS ( \
                SELECT codename FROM {user_perms_t} \
                WHERE user_id = {p1} AND granted = {false_lit} \
             ) \
             SELECT u.is_superuser AS is_super, e.codename AS codename \
             FROM {users_t} u \
             LEFT JOIN ( \
                SELECT rp.codename AS codename \
                FROM {user_roles_t} ur \
                JOIN {role_perms_t} rp ON rp.role_id = ur.role_id \
                WHERE ur.user_id = {p2} \
                  AND rp.codename NOT IN (SELECT codename FROM denied) \
                UNION ALL \
                SELECT codename FROM {user_perms_t} \
                WHERE user_id = {p3} AND granted = {true_lit} \
                  AND codename NOT IN (SELECT codename FROM denied) \
             ) e ON 1 = 1 \
             WHERE u.id = {p4} AND u.active = {true_lit} \
             ORDER BY e.codename"
        );
        let uid_v = SqlValue::I64(uid.get());
        let binds = crate::sql::BindParams::check(dialect, vec![uid_v.clone(); 4])
            .map_err(crate::sql::ExecError::from)?;
        let rows = crate::sql::run_on(pool, &sql, binds, decode_effective_row).await?;
        let mut held = Self::default();
        // Deduplicated here: MySQL's case-insensitive UNION would keep one spelling only.
        let mut seen = std::collections::HashSet::new();
        for (is_super, codename) in rows {
            held.superuser |= is_super;
            held.codenames
                .extend(codename.filter(|c| seen.insert(c.clone())));
        }
        Ok(held)
    }

    /// Whether `codename` is held; a superuser holds every one.
    pub(crate) fn has(&self, codename: &str) -> bool {
        self.superuser || self.codenames.iter().any(|c| c == codename)
    }
}

/// `(is_super, codename)`; MySQL and SQLite store the flag as an integer.
fn decode_effective_row(
    row: crate::sql::RowRef<'_>,
) -> Result<(bool, Option<String>), sqlx::Error> {
    use sqlx::Row as _;
    Ok(match row {
        #[cfg(feature = "postgres")]
        crate::sql::RowRef::Postgres(r) => (r.try_get("is_super")?, r.try_get("codename")?),
        #[cfg(feature = "mysql")]
        crate::sql::RowRef::Mysql(r) => (
            r.try_get::<i64, _>("is_super")? != 0,
            r.try_get("codename")?,
        ),
        #[cfg(feature = "sqlite")]
        crate::sql::RowRef::Sqlite(r) => (
            r.try_get::<i64, _>("is_super")? != 0,
            r.try_get("codename")?,
        ),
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

    /// [`has_perm`] through the cache.
    pub(crate) async fn has(
        &self,
        uid: UserId,
        codename: &str,
        pool: &crate::sql::Pool,
    ) -> Result<bool, TenancyError> {
        Ok(self.get(uid, pool).await?.has(codename))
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
    role_id: RoleId,
    action: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    grant_role_perm(role_id, &codename_for::<T>(action), pool).await
}

/// Revoke a role's `action` on `T`, on any backend.
///
/// # Errors
/// As [`revoke_role_perm`].
pub async fn revoke_role_perm_for_model<T: crate::core::Model>(
    role_id: RoleId,
    action: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    revoke_role_perm(role_id, &codename_for::<T>(action), pool).await
}

/// Set a user's own grant or denial of `action` on `T`, on any backend.
///
/// # Errors
/// As [`set_user_perm`].
pub async fn set_user_perm_for_model<T: crate::core::Model>(
    uid: UserId,
    action: &str,
    granted: bool,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    set_user_perm(uid, &codename_for::<T>(action), granted, pool).await
}

/// Clear a user's own grant or denial of `action` on `T`, on any backend.
///
/// # Errors
/// As [`clear_user_perm`].
pub async fn clear_user_perm_for_model<T: crate::core::Model>(
    uid: UserId,
    action: &str,
    pool: &crate::sql::Pool,
) -> Result<(), TenancyError> {
    clear_user_perm(uid, &codename_for::<T>(action), pool).await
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
