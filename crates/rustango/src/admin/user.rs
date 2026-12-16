//! `AdminUser`: the credential store for the bare admin's session
//! auth.
//!
//! One small table: username, password hash, superuser flag, active
//! flag and a created-at timestamp. Just enough for `POST /login` via
//! [`crate::auth::passwords::verify`] and the sidebar's visibility check.
//!
//! An app that needs roles, permissions or profile data adds its own
//! tables, or moves to the `tenancy` feature and its `auth::user::User`.

use crate::sql::Auto;
use crate::Model;

/// Admin operator account. [`crate::admin::Builder::with_session_auth`]
/// creates the table at bootstrap if it is missing.
///
/// `username` is the login key and a UNIQUE index keeps it unique.
/// `password_hash` is the argon2id PHC string from
/// [`crate::auth::passwords::hash`]. Build one with [`AdminUser::new`];
/// the struct may gain fields.
#[derive(Model, Clone)]
#[rustango(
    table = "rustango_admin_users",
    access = "admin_only",
    app = "admin",
    display = "username",
    admin(
        list_display = "username, is_superuser, active, created_at",
        search_fields = "username",
        ordering = "username",
        readonly_fields = "created_at, joined_at, sessions_revoked_at",
        formfield_overrides = "password_hash: password",
    )
)]
#[non_exhaustive]
pub struct AdminUser {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 150, unique)]
    #[rustango(help_text = "Login for the admin, e.g. `admin`. Unique.")]
    #[rustango(verbose_name = "Username")]
    pub username: String,
    /// argon2id PHC string from [`crate::auth::passwords::hash`].
    #[rustango(max_length = 200)]
    #[rustango(
        help_text = "Argon2id hash of the password; the password itself is never stored. Set with `create-admin` or the password pages."
    )]
    #[rustango(verbose_name = "Password hash")]
    pub password_hash: String,
    /// Email that links an external SSO identity to this account. The
    /// `admin-sso` login matches the IdP's **verified** email against
    /// this column. `None` means the account cannot use SSO. Unique,
    /// though several rows may be `NULL`.
    ///
    /// In every build, so turning `admin-sso` on never changes the schema.
    #[rustango(max_length = 254, unique)]
    #[rustango(
        help_text = "Address that links an admin SSO sign-in to this account: the IdP's verified email must match. Empty means no SSO. Unique."
    )]
    #[rustango(verbose_name = "Email")]
    pub email: Option<String>,
    /// `true` grants full admin access. The bare admin's gate is set
    /// to superuser-only by default, so a `false` session gets a 403.
    #[rustango(default = "false")]
    #[rustango(
        help_text = "Security: full admin access. The admin lets only superusers in by default, so a non-superuser gets a 403."
    )]
    #[rustango(verbose_name = "Superuser")]
    pub is_superuser: bool,
    /// Soft-disable flag. Set it to `false` to lock the account out
    /// without deleting it. The login handler rejects inactive users.
    #[rustango(default = "true")]
    #[rustango(help_text = "Off: the account cannot sign in and its sessions end. The row stays.")]
    #[rustango(verbose_name = "Active")]
    pub active: bool,
    #[rustango(
        help_text = "When the account was made, as the app tells it. Imports and edits may change it."
    )]
    #[rustango(verbose_name = "Created at")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Set on insert and never rewritten by `save`: SSO drops a link older
    /// than this, so editing `created_at` cannot strand an account's links.
    #[rustango(auto_now_add)]
    #[rustango(
        help_text = "When the row was inserted. Set by the framework; SSO links older than it are dropped."
    )]
    #[rustango(verbose_name = "Joined at")]
    pub(crate) joined_at: Auto<chrono::DateTime<chrono::Utc>>,
    /// Stamped on logout: sessions issued at or before it are refused, on
    /// every device (#1855).
    #[rustango(
        help_text = "Set on logout. Security: sessions issued at or before it are refused on every device."
    )]
    #[rustango(verbose_name = "Sessions revoked at")]
    pub sessions_revoked_at: Option<chrono::DateTime<chrono::Utc>>,
}

redacted_debug!(AdminUser { id, username, is_superuser, active, created_at, joined_at, sessions_revoked_at; password_hash });

// The admin form's password is hashed here, off the runtime.
fn admin_hash_password<'a>(
    values: &'a mut Vec<(&'static str, crate::core::SqlValue)>,
    before: Option<&'a serde_json::Value>,
) -> super::derived_fields::DeriveFuture<'a> {
    Box::pin(async move {
        let Some(plain) =
            super::derived_fields::take_new_password(values, before, "password_hash")?
        else {
            return Ok(());
        };
        let hash = crate::auth::passwords::hash_async(&plain)
            .await
            .map_err(|e| e.to_string())?;
        values.push(("password_hash", crate::core::SqlValue::String(hash)));
        Ok::<(), String>(())
    })
}

inventory::submit! {
    super::derived_fields::AdminDerivedField {
        table: "rustango_admin_users",
        derive: admin_hash_password,
    }
}

// A deactivation ends the account's sessions, so reactivating revives none.
inventory::submit! {
    super::derived_fields::AdminDerivedField {
        table: "rustango_admin_users",
        derive: super::derived_fields::revoke_on_deactivate,
    }
}

crate::auth::object_permissions::lock_user_credentials!(AdminUser, "rustango_admin_users");
crate::register_admin_superuser_fields!(AdminUser, Add, [email]);
crate::register_admin_superuser_fields!(AdminUser, Change, [email]);

impl AdminUser {
    /// An active, non-superuser account to insert. `password_hash` is a PHC
    /// string from [`crate::auth::passwords::hash`], never the password.
    #[must_use]
    pub fn new(username: impl Into<String>, password_hash: impl Into<String>) -> Self {
        Self {
            id: Auto::Unset,
            username: username.into(),
            password_hash: password_hash.into(),
            email: None,
            is_superuser: false,
            active: true,
            created_at: chrono::Utc::now(),
            joined_at: Auto::Unset,
            sessions_revoked_at: None,
        }
    }

    /// When the row was inserted; `None` until it is read back.
    #[must_use]
    pub fn joined(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.joined_at.get().copied()
    }

    /// Keep an imported account's original insert time, so its SSO links stay.
    /// For trusted import code; `save` never rewrites it.
    #[must_use]
    pub fn with_joined_at(mut self, at: chrono::DateTime<chrono::Utc>) -> Self {
        self.joined_at = Auto::Set(at);
        self
    }

    /// Hash the password and build an `AdminUser` ready to insert.
    /// Sync: in a request handler, hash with `passwords::hash_async` instead.
    ///
    /// # Errors
    /// [`crate::auth::passwords::PasswordError`] from `passwords::hash`.
    #[allow(clippy::disallowed_methods)]
    pub fn new_with_password(
        username: impl Into<String>,
        password: &str,
        is_superuser: bool,
    ) -> Result<Self, crate::auth::passwords::PasswordError> {
        Ok(Self {
            is_superuser,
            ..Self::new(username, crate::auth::passwords::hash(password)?)
        })
    }
}
