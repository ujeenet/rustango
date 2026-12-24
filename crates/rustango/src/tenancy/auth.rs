//! 2-domain auth — registry-scoped [`Operator`] and per-tenant
//! [`User`].
//!
//! ## Hard wall
//!
//! These are **two distinct identity domains** with no crossover:
//!
//! * `Operator` lives in `rustango_operators` in the **registry**
//!   database. They sign in at `/operator/*` against the registry
//!   pool. They NEVER appear in any tenant table.
//! * `User` lives in `rustango_users` inside the **tenant's**
//!   storage (schema or dedicated DB). They sign in at the tenant
//!   URL against the tenant pool. The `is_superuser` flag elevates
//!   them to org-admin INSIDE that tenant — but they NEVER reach
//!   `/operator` even with that flag.
//!
//! The hard wall is enforced by middleware: operator routes call
//! [`authenticate_operator`] against the registry; tenant routes
//! call [`authenticate_user`] against the resolved tenant's pool.
//! An operator's `Authorization: Basic …` header sent to a tenant
//! URL won't authenticate (the username doesn't exist in the
//! tenant's `rustango_users`); a user's header sent to `/operator`
//! won't authenticate (the username doesn't exist in the registry's
//! `rustango_operators`). Browser cookie isolation by subdomain
//! plus this hard wall gives defense in depth.
//!
//! ## Auth mechanism
//!
//! Slice 6 ships **HTTP Basic** auth backed by argon2id-hashed
//! passwords in the database. Sessions / cookies / login forms /
//! password reset / OAuth land in v0.6.x; the model + crypto
//! foundations stay the same.
//!
//! ## Bootstrap
//!
//! Use `cargo run -- create-operator <username> --password <p>` and
//! `cargo run -- create-user <slug> <username> --password <p>
//! [--superuser]` — see [`super::manage`]. (Replace `cargo run` with
//! your project's binary name if different; the verbs route through
//! `rustango::manage::Cli`.)

use crate::auth::passwords::Upgrade;
use crate::core::Column as _;
#[cfg(feature = "postgres")]
use crate::sql::sqlx::PgConnection;
use crate::Model;
use base64::Engine;

use super::error::TenancyError;
use super::password::{self, HashLane};

pub use crate::auth::user::User;

/// Registry-scoped operator. Single identity domain for the main app
/// administrator(s); not visible to tenants.
#[derive(Model, Clone)]
#[rustango(
    table = "rustango_operators",
    app = "tenancy",
    access = "admin_only",
    display = "username",
    scope = "registry",
    admin(readonly_fields = "created_at")
)]
#[non_exhaustive]
pub struct Operator {
    #[rustango(primary_key)]
    pub id: rustango::sql::Auto<i64>,
    /// Login handle. Globally unique within the registry.
    #[rustango(max_length = 64, unique)]
    #[rustango(
        help_text = "Login for the operator console, e.g. `ops`. Unique across the registry."
    )]
    #[rustango(verbose_name = "Username")]
    pub username: String,
    /// PHC-format Argon2id hash. NEVER stored as plaintext.
    #[rustango(max_length = 255)]
    #[rustango(
        help_text = "Argon2id hash of the password; the password itself is never stored. Set by `create-operator` and the password pages."
    )]
    #[rustango(verbose_name = "Password hash")]
    pub password_hash: String,
    /// Soft-disable — `false` rejects login without dropping the row.
    #[rustango(
        help_text = "Off: the operator cannot sign in and their sessions end. The account stays."
    )]
    #[rustango(verbose_name = "Active")]
    pub active: bool,
    #[rustango(help_text = "When the row was created. Set on insert.")]
    #[rustango(verbose_name = "Created at")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Timestamp of the last password rotation (v0.28.4, #77).
    /// Set on every reset / change-password verb. Sessions whose
    /// `iat` (issued-at) is strictly less than this value are
    /// rejected by `validate_session`. `None` for accounts that
    /// haven't rotated since v0.28.4 — those sessions stay valid.
    #[rustango(
        help_text = "When the password last changed. Security: sessions issued before it are refused."
    )]
    #[rustango(verbose_name = "Password changed at")]
    pub password_changed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Stamped on logout: sessions issued at or before it are refused, on
    /// every device (#1855).
    #[rustango(
        help_text = "Set on logout. Security: sessions issued at or before it are refused on every device."
    )]
    #[rustango(verbose_name = "Sessions revoked at")]
    pub sessions_revoked_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Operator {
    /// An unsaved active operator; `password_hash` is a PHC string from
    /// `super::password::hash`.
    #[must_use]
    pub fn new(username: impl Into<String>, password_hash: impl Into<String>) -> Self {
        Self {
            id: crate::sql::Auto::Unset,
            username: username.into(),
            password_hash: password_hash.into(),
            active: true,
            created_at: chrono::Utc::now(),
            password_changed_at: None,
            sessions_revoked_at: None,
        }
    }
}

redacted_debug!(Operator { id, username, active, created_at, password_changed_at, sessions_revoked_at; password_hash });

// The admin form's password is hashed here; a change also stamps
// `password_changed_at`, which ends the user's older sessions.
#[cfg(feature = "admin")]
fn admin_hash_password<'a>(
    ctx: crate::admin::derived_fields::DeriveContext<'a>,
) -> crate::admin::derived_fields::DeriveFuture<'a> {
    let crate::admin::derived_fields::DeriveContext { values, before, .. } = ctx;
    use crate::core::SqlValue;
    Box::pin(async move {
        let Some(plain) =
            crate::admin::derived_fields::take_new_password(values, before, "password_hash")?
        else {
            return Ok(());
        };
        let hash = password::hash_async(&plain)
            .await
            .map_err(|e| e.to_string())?;
        values.push(("password_hash", SqlValue::String(hash)));
        if before.is_some() {
            values.retain(|(c, _)| *c != "password_changed_at");
            values.push((
                "password_changed_at",
                SqlValue::DateTime(chrono::Utc::now()),
            ));
        }
        Ok::<(), String>(())
    })
}

#[cfg(feature = "admin")]
inventory::submit! {
    crate::admin::derived_fields::AdminDerivedField::new("rustango_users", admin_hash_password)
}

// The registry admin serves operators too; never store their password raw.
#[cfg(feature = "admin")]
inventory::submit! {
    crate::admin::derived_fields::AdminDerivedField::new("rustango_operators", admin_hash_password)
}

// A deactivation in the admin ends the account's sessions.
#[cfg(feature = "admin")]
inventory::submit! {
    crate::admin::derived_fields::AdminDerivedField::new(
        "rustango_operators",
        crate::admin::derived_fields::revoke_on_deactivate,
    )
}

// Tenant users too.
#[cfg(feature = "admin")]
inventory::submit! {
    crate::admin::derived_fields::AdminDerivedField::new(
        "rustango_users",
        crate::admin::derived_fields::revoke_on_deactivate,
    )
}

// One role must not grant superuser or take another account (#2521).
// Ungated: `tenancy` implies `admin`, so a tenancy build always locks these.
crate::auth::object_permissions::lock_user_credentials!(User, "rustango_users");
crate::register_admin_superuser_fields!(User, Add, [email]);
crate::register_admin_superuser_fields!(User, Change, [email]);

/// A tenant user to insert. `create-user`, the typed API and the first
/// admin of a new tenant all write the row through this.
pub(crate) struct NewUser<'a> {
    pub(crate) username: &'a str,
    pub(crate) password_hash: String,
    pub(crate) is_superuser: bool,
    pub(crate) email: Option<&'a str>,
}

impl NewUser<'_> {
    pub(crate) async fn insert(self, pool: &crate::sql::Pool) -> Result<User, TenancyError> {
        let mut user = User::new(self.username, self.password_hash);
        user.email = self.email.map(str::to_owned);
        user.is_superuser = self.is_superuser;
        user.save(pool).await?;
        Ok(user)
    }
}

/// A row whose password matched, before any second factor. A weak stored
/// hash is replaced only by `complete`, so a password alone cannot change
/// the fingerprint that ends the user's other sessions (#2093).
/// Fingerprint a session from the hash `complete` returns, not this one.
#[must_use = "call `complete` once every factor has passed"]
pub struct PasswordVerified<T> {
    row: T,
    /// A current-cost hash of the same password, stored by `complete`.
    upgrade: Option<Upgrade>,
}

/// The upgrade is a fresh hash of the password: only whether there is one shows.
impl<T: std::fmt::Debug> std::fmt::Debug for PasswordVerified<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordVerified")
            .field("row", &self.row)
            .field("upgrades", &self.upgrade.is_some())
            .finish()
    }
}

impl<T> std::ops::Deref for PasswordVerified<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.row
    }
}

impl<T> PasswordVerified<T> {
    /// The stronger hash `complete` would store, to carry across a code step.
    #[cfg(feature = "totp")]
    pub(crate) fn upgrade(&self) -> Option<&str> {
        self.upgrade.as_ref().map(Upgrade::hash)
    }

    /// Resume after a second factor, with the upgrade carried across it.
    #[cfg(feature = "totp")]
    pub(crate) fn resume(row: T, upgrade: Option<String>) -> Self {
        let upgrade = upgrade.map(Upgrade::carried);
        Self { row, upgrade }
    }
}

impl PasswordVerified<User> {
    /// The user, its weak hash upgraded. Call after the second factor.
    #[must_use]
    pub async fn complete(self, pool: &crate::sql::Pool) -> User {
        let Self { mut row, upgrade } = self;
        if upgrade.is_some() {
            match row.id.require() {
                Ok(id) => {
                    row.password_hash = crate::auth::passwords::store_upgrade(
                        pool,
                        <User as crate::core::Model>::SCHEMA,
                        id,
                        &row.password_hash,
                        upgrade,
                    )
                    .await;
                }
                Err(e) => crate::auth::passwords::rehash_unsaved(e),
            }
        }
        row
    }

    /// [`Self::complete`] on a schema-scoped connection.
    #[cfg(feature = "postgres")]
    #[must_use]
    pub async fn complete_on(self, conn: &mut PgConnection) -> User {
        use crate::auth::passwords::{rehash_applied, rehash_update, stored_hash};
        let Self { mut row, upgrade } = self;
        if let Some(up) = upgrade {
            let model = <User as crate::core::Model>::SCHEMA;
            match row.id.require() {
                Ok(id) => {
                    let old = row.password_hash.as_str();
                    let q = rehash_update(model, id, old, up.hash(), None);
                    let applied = crate::sql::update_on(&q, &mut *conn).await;
                    let now = stored_hash(&mut *conn, model, id);
                    row.password_hash = rehash_applied(applied, now, model, id, old, up).await;
                }
                Err(e) => crate::auth::passwords::rehash_unsaved(e),
            }
        }
        row
    }
}

impl PasswordVerified<Operator> {
    /// The operator, its weak hash upgraded. Call after the second factor.
    #[must_use]
    pub async fn complete(self, registry: &crate::sql::Pool) -> Operator {
        let Self { mut row, upgrade } = self;
        if upgrade.is_some() {
            match row.id.require() {
                Ok(id) => {
                    row.password_hash = crate::auth::passwords::store_upgrade(
                        registry,
                        <Operator as crate::core::Model>::SCHEMA,
                        id,
                        &row.password_hash,
                        upgrade,
                    )
                    .await;
                }
                Err(e) => crate::auth::passwords::rehash_unsaved(e),
            }
        }
        row
    }
}

/// Check an operator's username and password, on every backend.
///
/// Routes the Operator lookup through [`crate::sql::FetcherPool`] so the same
/// auth path works against `Pool::Postgres` / `Pool::Mysql` /
/// `Pool::Sqlite`.
///
/// # Errors
/// A database error.
pub async fn authenticate_operator(
    registry: &crate::sql::Pool,
    username: &str,
    password: &str,
) -> Result<Option<PasswordVerified<Operator>>, TenancyError> {
    let op = find_operator(registry, username).await?;
    check_operator_password(op, password).await
}

/// The operator row for `username`, active or not.
pub(crate) async fn find_operator(
    registry: &crate::sql::Pool,
    username: &str,
) -> Result<Option<Operator>, TenancyError> {
    use crate::sql::FetcherPool as _;
    let rows: Vec<Operator> = Operator::objects()
        .where_(Operator::username.eq(username.to_owned()))
        .fetch(registry)
        .await?;
    Ok(rows.into_iter().next())
}

/// `Some(op)` when `op` is active and `password` matches; the same work
/// for a missing row.
pub(crate) async fn check_operator_password(
    op: Option<Operator>,
    password: &str,
) -> Result<Option<PasswordVerified<Operator>>, TenancyError> {
    let Some(op) = op else {
        // H1: spend a verify's worth of work on the unknown-user path
        // so timing doesn't reveal whether the account exists.
        password::verify_dummy_async(password).await?;
        return Ok(None);
    };
    // Verify before the active check so active vs inactive accounts
    // take the same time (audit H1).
    let outcome = password::verify_login_in(HashLane::Login, password, &op.password_hash).await?;
    if !op.active || !outcome.is_match() {
        return Ok(None);
    }
    let upgrade = Upgrade::of(&outcome, password);
    Ok(Some(PasswordVerified { row: op, upgrade }))
}

/// Tri-dialect tenant user login, with the SSO password rules (v0.38). Takes the
/// unified [`crate::sql::Pool`] enum so the same body runs on PG,
/// SQLite, and MySQL — the underlying ORM `_pool` helper picks the
/// right placeholder + identifier-quoting rules per dialect.
///
/// `pool` must point at the tenant's storage:
/// * Database-mode (any backend): a cached `rustango::sql::DbPool<DB>` for the
///   tenant DB.
/// * Schema-mode (PG-only by language): a short-lived `PgPool` whose
///   `after_connect` set `search_path` to the tenant's schema —
///   typically built via
///   [`super::TenantPools::scoped_pool`].
///
/// `Ok(None)` for an unknown user, wrong password, or inactive row. A match
/// is [`Authenticated`]: a user with a confirmed TOTP device comes back as
/// [`Authenticated::NeedsCode`], which yields the user only for a valid code.
/// `tenant` is the org the pool belongs to; devices are bound to it.
///
/// `identifier` is matched by the active
/// [`login_field`](super::login_field): a username, or an email ignoring case.
///
/// With `sso`, the tenant's SSO password rules apply too. It has no
/// registry, so a user linked through a shared provider is refused here;
/// the built-in logins pass the registry and are not.
///
/// # Errors
/// As [`authenticate_operator`].
pub async fn authenticate_user(
    pool: &crate::sql::Pool,
    tenant: &crate::core::tenant::TenantSlug,
    identifier: &str,
    password: &str,
) -> Result<Option<Authenticated>, TenancyError> {
    let user = super::login::find_login_user(pool, super::login_field(), identifier).await?;
    let Some(verified) = check_user_password(Some(pool), user, password).await? else {
        return Ok(None);
    };
    #[cfg(feature = "totp")]
    {
        use super::user_totp::{owed, Owner};
        let owner = Owner::new(tenant, verified.id.require()?);
        if let Some(device) = owed(pool, owner).await? {
            return Ok(Some(Authenticated::NeedsCode(CodeOwed {
                verified,
                tenant: tenant.clone(),
                owner,
                device,
            })));
        }
    }
    #[cfg(not(feature = "totp"))]
    let _ = tenant;
    Ok(Some(Authenticated::Done(verified)))
}

/// A tenant user's password matched. Only [`Self::Done`] holds a user ready
/// for a session; a code owed must be redeemed first.
#[must_use = "a matched password is not a sign-in until every factor passed"]
#[non_exhaustive]
#[derive(Debug)]
pub enum Authenticated {
    /// No second factor owed: [`PasswordVerified::complete`] it.
    Done(PasswordVerified<User>),
    /// The user has a confirmed TOTP device.
    #[cfg(feature = "totp")]
    NeedsCode(CodeOwed),
}

/// A user whose password matched and who owes a TOTP code.
#[cfg(feature = "totp")]
#[must_use = "redeem a code with `verify` to get the user"]
pub struct CodeOwed {
    verified: PasswordVerified<User>,
    tenant: crate::core::tenant::TenantSlug,
    owner: super::user_totp::Owner,
    device: crate::admin::totp_store::Stored,
}

#[cfg(feature = "totp")]
impl std::fmt::Debug for CodeOwed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeOwed")
            .field("user_id", &self.verified.id)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "totp")]
impl CodeOwed {
    /// The user the code is for, to show on the code form.
    #[must_use]
    pub fn user(&self) -> &User {
        &self.verified
    }

    /// The user, once `code` is accepted (each code works once); `None` otherwise.
    /// Wrong codes count toward the tenant login's lock, shared with the
    /// built-in code form and JWT login; `ip` is the request's client.
    ///
    /// # Errors
    /// [`CodeError::Refused`] while the account or `ip` is locked out;
    /// [`CodeError::Tenancy`] on a database error.
    pub async fn verify(
        self,
        pool: &crate::sql::Pool,
        ip: &crate::auth::login_throttle::ClientIp,
        code: &str,
    ) -> Result<Option<PasswordVerified<User>>, CodeError> {
        use crate::auth::login_throttle::{shared, CodeStep, LoginScope};
        let login = super::login_key(super::login_field(), &self.verified);
        let attempt = shared()
            .begin(&LoginScope::Tenant(self.tenant.clone()), ip, login)
            .await
            .map_err(CodeError::Refused)?;
        let code = code.trim();
        let ok = !code.is_empty()
            && match super::user_totp::redeem(pool, self.owner, &self.device, code).await {
                Ok(ok) => ok,
                Err(e) => {
                    drop(attempt);
                    return Err(CodeError::Tenancy(e.into()));
                }
            };
        attempt.settle_code(Some(ok), code, CodeStep::SignIn).await;
        Ok(ok.then_some(self.verified))
    }
}

/// Why [`CodeOwed::verify`] checked no code.
#[cfg(feature = "totp")]
#[derive(Debug)]
#[non_exhaustive]
pub enum CodeError {
    /// Too many attempts, or no slot free: answer with its response.
    Refused(crate::auth::login_throttle::LoginRefused),
    /// The device could not be read or updated.
    Tenancy(TenancyError),
}

#[cfg(feature = "totp")]
impl std::fmt::Display for CodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(_) => f.write_str("too many sign-in attempts"),
            Self::Tenancy(e) => e.fmt(f),
        }
    }
}

#[cfg(feature = "totp")]
impl std::error::Error for CodeError {}

/// Whether the tenant's SSO rules let `user` use a password (always without
/// `sso`). An error is no answer: say "try again" and count no failure.
pub(crate) async fn password_login_allowed(
    pool: &crate::sql::Pool,
    registry: Option<&crate::sql::Pool>,
    user: &User,
) -> Result<bool, crate::sql::ExecError> {
    #[cfg(feature = "sso")]
    {
        crate::auth::sso::lifecycle::password_rules(pool, registry, user).await
    }
    #[cfg(not(feature = "sso"))]
    {
        let _ = (pool, registry, user);
        Ok(true)
    }
}

/// [`check_operator_password`] for a tenant user. With `pool`, the
/// tenant's SSO rules may refuse the password too.
async fn check_user_password(
    pool: Option<&crate::sql::Pool>,
    user: Option<User>,
    password: &str,
) -> Result<Option<PasswordVerified<User>>, TenancyError> {
    let Some(user) = user else {
        // H1: equalize timing for the unknown-user path.
        password::verify_dummy_async(password).await?;
        return Ok(None);
    };
    let outcome = password::verify_login_in(HashLane::Login, password, &user.password_hash).await?;
    if !user.active || !outcome.is_match() {
        return Ok(None);
    }
    if let Some(pool) = pool {
        if !password_login_allowed(pool, None, &user).await? {
            return Ok(None);
        }
    }
    let upgrade = Upgrade::of(&outcome, password);
    Ok(Some(PasswordVerified { row: user, upgrade }))
}

// ---------- Swappable user model ----------

/// Marker trait for the model backing `rustango_users` in a tenant's
/// storage. The framework's [`User`] implements it as the default.
///
/// Implement it on your own `#[derive(Model)]` struct when you want the
/// tenant `rustango_users` table to carry **extra columns** beyond the
/// framework's defaults (display name, timezone, avatar URL, …).
///
/// ## Contract
///
/// The implementing struct's [`crate::core::ModelSchema`] MUST:
/// * have `table = "rustango_users"`,
/// * include every column in [`REQUIRED_USER_COLUMNS`] with a compatible
///   Rust type (the framework's auth path reads these by name).
///
/// Extras must be NULL-able or carry a `default = "…"` so existing
/// tenants can run the bootstrap migration without per-row backfill.
///
/// Declaring the model on `rustango_users` is what makes it the user
/// table: `makemigrations` builds the table from it. Register it instead
/// of the framework [`User`], never beside it.
/// [`crate::manage::Cli::user_model`] checks this contract at startup (#1203).
///
/// ```ignore
/// #[derive(rustango::Model)]
/// #[rustango(table = "rustango_users")]
/// pub struct AppUser {
///     #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>,
///     #[rustango(max_length = 64, unique)] pub username: String,
///     #[rustango(max_length = 255)] pub password_hash: String,
///     pub is_superuser: bool,
///     pub active: bool,
///     pub created_at: chrono::DateTime<chrono::Utc>,
///     #[rustango(default = "'{}'")] pub data: serde_json::Value,
///     pub password_changed_at: Option<chrono::DateTime<chrono::Utc>>,
///     pub sessions_revoked_at: Option<chrono::DateTime<chrono::Utc>>,
///     // extras —
///     #[rustango(max_length = 128, default = "''")] pub display_name: String,
///     #[rustango(max_length = 64, default = "'UTC'")] pub timezone: String,
/// }
/// impl rustango::tenancy::TenantUserModel for AppUser {}
/// ```
pub trait TenantUserModel: crate::core::Model {}

impl TenantUserModel for User {}

/// Column names the framework's auth/admin paths read directly from
/// `rustango_users`. A [`TenantUserModel`] schema must contain every
/// one of these.
pub const REQUIRED_USER_COLUMNS: &[&str] = &[
    "id",
    "username",
    "password_hash",
    "is_superuser",
    "active",
    "created_at",
    "data",
    // Read by every session check (#1338, #2036).
    "password_changed_at",
    "sessions_revoked_at",
];

/// Validate that `schema` is a viable `rustango_users` model — same
/// table name and all [`REQUIRED_USER_COLUMNS`] present. `user_model`
/// calls it, so a bad override fails at startup, not at first login.
///
/// # Errors
/// Returns [`TenancyError::Validation`] when the table name is wrong
/// or a required column is missing.
pub fn validate_tenant_user_schema(schema: &crate::core::ModelSchema) -> Result<(), TenancyError> {
    if schema.table != "rustango_users" {
        return Err(TenancyError::Validation(format!(
            "TenantUserModel must point at table \"rustango_users\", got \"{}\"",
            schema.table
        )));
    }
    for required in REQUIRED_USER_COLUMNS {
        if !schema.fields.iter().any(|f| f.column == *required) {
            return Err(TenancyError::Validation(format!(
                "TenantUserModel \"{}\" is missing required column \"{}\"",
                schema.name, required
            )));
        }
    }
    Ok(())
}

// ---------- HTTP Basic helpers ----------

/// Parse an `Authorization: Basic <base64>` header value into
/// `(username, password)`. Returns `None` for missing or malformed
/// headers; the caller surfaces a 401 in that case.
#[must_use]
pub fn parse_basic_auth(header_value: Option<&str>) -> Option<(String, String)> {
    let raw = header_value?;
    let encoded = raw.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let s = String::from_utf8(decoded).ok()?;
    let (user, pass) = s.split_once(':')?;
    Some((user.to_owned(), pass.to_owned()))
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "totp")]
    #[test]
    fn password_verified_debug_hides_the_upgrade_hash() {
        let v = super::PasswordVerified {
            row: 7,
            upgrade: Some(Upgrade::carried("$argon2id$v=19$fresh-hash".to_owned())),
        };
        let shown = format!("{v:?}");
        assert!(!shown.contains("argon2id"), "{shown}");
        assert!(shown.contains("upgrades: true"), "{shown}");
    }

    use super::*;

    /// A tenancy build locks the tenant user's superuser grant and password.
    #[test]
    fn tenancy_registers_user_field_locks() {
        use crate::auth::object_permissions::{superuser_fields, AdminWrite};
        let add = superuser_fields("rustango_users", AdminWrite::Add);
        assert!(add.contains(&"is_superuser"), "{add:?}");
        let change = superuser_fields("rustango_users", AdminWrite::Change);
        assert!(change.contains(&"password_hash"), "{change:?}");
    }

    /// An operator password typed into the registry admin is hashed.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn the_admin_hashes_an_operator_password() {
        use crate::core::SqlValue;
        let mut values = vec![("password_hash", SqlValue::String("typed-pw-1158".into()))];
        crate::admin::derived_fields::apply("rustango_operators", &mut values, None)
            .await
            .unwrap();
        let Some((_, SqlValue::String(hash))) = values.iter().find(|(c, _)| *c == "password_hash")
        else {
            panic!("no password_hash: {values:?}");
        };
        let ok = password::verify_async("typed-pw-1158", hash).await;
        assert!(ok.unwrap(), "{hash}");
    }

    #[test]
    fn parse_basic_auth_decodes_standard_format() {
        // base64 of "alice:hunter2" → "YWxpY2U6aHVudGVyMg=="
        let v = "Basic YWxpY2U6aHVudGVyMg==";
        let (u, p) = parse_basic_auth(Some(v)).unwrap();
        assert_eq!(u, "alice");
        assert_eq!(p, "hunter2");
    }

    #[test]
    fn parse_basic_auth_rejects_non_basic_scheme() {
        assert!(parse_basic_auth(Some("Bearer tokenhere")).is_none());
        assert!(parse_basic_auth(Some("Digest qop=auth")).is_none());
    }

    #[test]
    fn parse_basic_auth_rejects_missing_colon() {
        // base64 of "no-colon-here"
        let v = "Basic bm8tY29sb24taGVyZQ==";
        assert!(parse_basic_auth(Some(v)).is_none());
    }

    #[test]
    fn parse_basic_auth_handles_none_header() {
        assert!(parse_basic_auth(None).is_none());
    }

    #[test]
    fn validate_accepts_default_user() {
        use crate::core::Model as _;
        validate_tenant_user_schema(&User::SCHEMA).unwrap();
    }

    #[test]
    fn validate_rejects_wrong_table() {
        use crate::core::Model as _;
        // Use Operator's schema — same shape-ish but wrong table name.
        let err = validate_tenant_user_schema(&Operator::SCHEMA).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("rustango_users"), "{msg}");
    }

    #[derive(crate::Model, Debug, Clone)]
    // Unmanaged: no helper may build the shared table from this shape.
    #[rustango(table = "rustango_users", managed = false)]
    #[allow(dead_code)]
    pub struct MissingDataColumn {
        #[rustango(primary_key)]
        pub id: rustango::sql::Auto<i64>,
        #[rustango(max_length = 64, unique)]
        pub username: String,
        #[rustango(max_length = 255)]
        pub password_hash: String,
        pub is_superuser: bool,
        pub active: bool,
        pub created_at: chrono::DateTime<chrono::Utc>,
        // `data` deliberately omitted
    }

    impl TenantUserModel for MissingDataColumn {}

    /// #1203 — `user_model` is a startup check, not a no-op.
    #[cfg(feature = "manage")]
    #[test]
    #[should_panic(expected = "missing required column")]
    fn user_model_refuses_a_model_missing_a_column() {
        let _ = crate::manage::Cli::new().user_model::<MissingDataColumn>();
    }

    #[test]
    fn validate_rejects_missing_required_column() {
        use crate::core::Model as _;
        let err = validate_tenant_user_schema(&MissingDataColumn::SCHEMA).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("data"), "{msg}");
    }
}
