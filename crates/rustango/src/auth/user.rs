//! The per-tenant user model, `rustango_users`.

use crate::Model;

/// Per-tenant user. Lives in the tenant's storage (schema or
/// dedicated DB). `is_superuser = true` elevates to org-admin inside
/// the tenant — never grants access to `/operator`.
#[derive(Model, Clone)]
#[rustango(
    table = "rustango_users",
    app = "tenancy",
    access = "open",
    display = "username",
    admin(
        list_display = "username, is_superuser, active, created_at",
        search_fields = "username",
        ordering = "username",
        readonly_fields = "created_at, password_changed_at, sessions_revoked_at",
        formfield_overrides = "password_hash: password",
    )
)]
pub struct User {
    #[rustango(primary_key)]
    pub id: rustango::sql::Auto<i64>,
    /// Login handle. Unique within this tenant.
    #[rustango(max_length = 64, unique)]
    #[rustango(help_text = "Login name, e.g. `alice`. Unique within the tenant.")]
    #[rustango(verbose_name = "Username")]
    pub username: String,
    /// PHC-format Argon2id hash.
    #[rustango(max_length = 255)]
    #[rustango(
        help_text = "Argon2id hash of the password; the password itself is never stored. Set with `create-user`, the password pages or a set-password link."
    )]
    #[rustango(verbose_name = "Password hash")]
    pub password_hash: String,
    /// Email used to link an external SSO identity (OIDC / social
    /// OAuth) to this tenant user. Both the admin/tenant-console login
    /// and the member login match the IdP's verified email against this
    /// column; `None` means the account can't sign in via SSO. Unique
    /// within the tenant, but multiple `NULL`s are allowed.
    ///
    /// `#[cfg(feature = "sso")]`-gated (the admin-independent SSO core,
    /// which `admin-sso` also enables) — enabling/disabling SSO generates
    /// an Add/DropColumn migration for this column.
    #[cfg(feature = "sso")]
    #[rustango(max_length = 254, unique)]
    #[rustango(
        help_text = "Address that links an SSO sign-in to this account: the IdP's verified email must match. Empty means the account cannot use SSO. Unique within the tenant."
    )]
    #[rustango(verbose_name = "Email")]
    pub email: Option<String>,
    /// Org-admin within this tenant. Renders write-buttons, allows
    /// edit/delete; non-superusers see read-only views (admin
    /// authorization is the v0.6.x story; slice 6 stores the flag).
    #[rustango(
        help_text = "Security: a superuser passes every permission check in this tenant, whatever their roles say."
    )]
    #[rustango(verbose_name = "Superuser")]
    pub is_superuser: bool,
    /// Soft-disable.
    #[rustango(
        help_text = "Off: the user cannot sign in and their sessions end. The account stays."
    )]
    #[rustango(verbose_name = "Active")]
    pub active: bool,
    #[rustango(help_text = "When the row was created. Set by the database.")]
    #[rustango(verbose_name = "Created at")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Flexible per-user metadata bag. Store preferences, onboarding
    /// state, app-specific attributes — anything that doesn't need its
    /// own column. Never read by the framework itself.
    #[rustango(default = "'{}'")]
    #[rustango(
        help_text = "Free-form JSON for your app, e.g. `{\"theme\": \"dark\"}`. The framework never reads it. Default `{}`."
    )]
    #[rustango(verbose_name = "Data")]
    pub data: serde_json::Value,
    /// Timestamp of the last password rotation (v0.28.4, #77).
    /// Set on every reset / change-password verb. Sessions whose
    /// `iat` is strictly less than this value are rejected by
    /// `validate_session`. `None` for accounts that haven't
    /// rotated since v0.28.4 — those sessions stay valid until
    /// they expire normally.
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

redacted_debug!(User { id, username, is_superuser, active, created_at, data, password_changed_at, sessions_revoked_at; password_hash });
