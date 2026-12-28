//! Auto-generated CRUD admin for rustango models.
//!
//! Reads the `inventory` registry that every `#[derive(Model)]` fills
//! and serves an axum [`axum::Router`] over it. No per-model code.
//!
//! ```ignore
//! use rustango::{migrate, admin};
//! use rustango::sql::Pool;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let pool = Pool::connect_from_env().await?;
//!     migrate::apply_all(&pool).await?;
//!
//!     let app = admin::router(pool);
//!     let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
//!     axum::serve(listener, app).await?;
//!     Ok(())
//! }
//! ```
//!
//! Routes, all under the configured admin prefix:
//! * `GET  /`                    list every registered model
//! * `GET  /<table>`             list rows
//! * `GET  /<table>/new`         create form
//! * `POST /<table>`             submit create
//! * `GET  /<table>/<pk>`        detail view
//! * `GET  /<table>/<pk>/edit`   edit form, with a read-only PK
//! * `POST /<table>/<pk>`        submit edit
//! * `POST /<table>/<pk>/delete` submit delete
//!
//! ## Module layout
//!
//! - `urls`: `router(pool)`, `Builder`, `Config`, `AppState`.
//! - `views`: one async fn per route.
//! - `helpers`: model lookup, FK joins, cell and form rendering, pager.
//! - `templates`: the bundled Tera registry and the render entry point.
//! - `errors`: `AdminError` and its `IntoResponse` impl.
//! - `forms`, `render`, `auth`: value parsing, HTML rendering, HTTP
//!   Basic auth middleware.

pub mod access;
mod account_guard;
mod action;
mod app_heading;
pub(crate) mod audit;
mod auth;
pub mod computed_fields;
pub(crate) mod csrf_context;
pub mod custom_views;
mod date_hierarchy;
pub mod derived_fields;
mod docs;
mod errors;
mod fk_choices;
mod form_refusal;
mod forms;
pub mod frame;
mod helpers;
pub mod inlines;
/// `{admin_prefix}/__jobs`: the database queue's jobs.
#[cfg(feature = "jobs-postgres")]
mod jobs_page;
pub mod list_filters;
pub(crate) mod login_facts;
mod login_view;
mod manage_admin;
mod notice;
pub mod queryset_hooks;
#[cfg(feature = "_dynmodels")]
mod runtime;
mod runtime_links;
pub mod session;
/// OpenID Connect and social-OAuth login for the admin. The core is
/// shared with the tenant admin. It signs in by `(provider, sub)` link and
/// never creates an account.
#[cfg(feature = "admin-sso")]
pub mod sso;
/// `SsoProvider` model: one OIDC or social provider per row, managed
/// from the admin UI.
#[cfg(feature = "admin-sso")]
pub mod sso_provider;
/// Staff logins: roles and codenames for non-superuser admin users.
#[cfg(feature = "admin-staff")]
pub mod staff;
/// Storage for admin TOTP (two-factor) devices. Without the `totp`
/// feature there is no 2FA challenge.
#[cfg(feature = "totp")]
pub mod totp_store;
pub mod user;
// `pub(crate)` so the operator console can reuse `render_input` and
// `render_value_for_input` for its `/orgs/{slug}/edit` form. The
// signatures stay internal to the crate.
pub(crate) mod render;
pub(crate) mod shown;
pub(crate) mod templates;
pub(crate) mod urls;
pub(crate) mod views;

pub use crate::auth::object_permissions::{AdminSuperuserFields, AdminWrite, ObjectPermissionFn};
pub use action::{ActionCtx, ActionFn};
pub use app_heading::AdminAppHeading;
pub use auth::{protect_with_basic_auth, protect_with_csrf};
pub use computed_fields::{ComputedField, ComputedFieldLinkFn, ComputedFieldRenderFn};
pub use custom_views::{AdminCustomView, CustomViewFuture, CustomViewHandler};
pub use errors::AdminError;
pub use frame::{duration_words, AdminCrumb, AdminHtml, AdminPage, AdminViewCtx};
pub(crate) use helpers::current_csrf_input;
pub use inlines::{InlineAdmin, InlineAdminGeneric, InlineFormPanel, InlineKind, InlinePanel};
#[cfg(feature = "totp")]
pub use manage_admin::reset_admin_totp_cmd;
pub use manage_admin::{
    change_password_cmd, create_admin_cmd, reset_password_cmd, set_admin_active_cmd,
};
#[cfg(feature = "admin-staff")]
pub use manage_admin::{
    create_admin_role_cmd, grant_admin_role_cmd, list_admin_roles_cmd, revoke_admin_role_cmd,
};
pub use queryset_hooks::QuerySetHookFn;
pub use session::{AdminSession, AdminSessionSecret};
#[cfg(feature = "admin-sso")]
pub use sso_provider::SsoProvider;
#[doc(hidden)]
pub use urls::__router_builds;
pub(crate) use urls::ungated_admin_built;
#[cfg(feature = "sso")]
pub(crate) use urls::AdminDatabase;
#[cfg(feature = "tenancy")]
pub(crate) use urls::{per_request_router, RequestState};
#[cfg(all(test, feature = "sqlite"))]
pub(crate) use urls::{reset_ungated_admin_built, ungated_flag_lock};
pub use urls::{router, ActionPerm, AdminActionFuture, Builder};
pub use user::AdminUser;
