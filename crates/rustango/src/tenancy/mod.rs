//! Multi-tenancy for rustango.
//!
//! v0.5 makes rustango "organizations-aware" without listing every
//! database in a settings file. Tenants are first-class
//! rows in a `rustango_orgs` table that lives in the **registry**
//! database — the only database the app boots knowing about. Every
//! other database (or Postgres schema) is discovered through that
//! table at request time.
//!
//! Adding a tenant is `INSERT INTO rustango_orgs (slug, storage_mode,
//! database_url, host_pattern, ...) VALUES (...)`. The next request
//! resolved to that slug builds the pool lazily; no restart, no config
//! change, no redeploy.
//!
//! ## Design choices (locked 2026-04-28; revisited 2026-05-12)
//!
//! 1. **Operator auth = registry-only.** Two strictly-separated
//!    identity domains. Operators never appear in tenant tables;
//!    org users (even with `is_superuser`) never reach `/operator`.
//! 2. **Slug is globally unique.** Globally — not per-host.
//! 3. **No cross-tenant aggregations.** Out of scope.
//! 4. **Migration scope default = `tenant`.** `registry` is opt-in.
//! 5. **Secrets**: `Org.database_url` is a reference your
//!    `SecretsResolver` resolves; the default passes it through as a URL.
//! 6. **Routing default = subdomain (`acme.app.com`).** Cookie
//!    isolation by subdomain is the headline win. Apex
//!    (`app.com`) routes only to `/operator/*`.
//! 7. **Two storage modes, one universal + one PG optimization**
//!    (v0.38). Database-mode (one dedicated DB/file per tenant)
//!    works on every backend — PostgreSQL, MySQL, and SQLite — and
//!    is the right default for enterprise B2B, compliance-sensitive
//!    deployments, and anything with fewer than a few hundred
//!    tenants. Schema-mode (many tenants share one PG database;
//!    isolated by `SET search_path`) is a Postgres-only
//!    optimization for high-N-low-revenue SaaS where connection
//!    counts or per-tenant DB overhead actually matter. On MySQL
//!    and SQLite, `Org.storage_mode = "schema"` returns a clear
//!    runtime validation error pointing the user at database-mode;
//!    isolation semantics are equivalent.
//!
//! See `memory/v05-multitenancy-roadmap.md` in the project memory for
//! the full design and slice plan.

// v0.38 — `tenancy::admin` is tri-dialect: handler bodies route
// through the ORM `_pool` family + the unified `crate::sql::Pool`
// enum. Tenants in database-mode work on PG / MySQL / SQLite. The
// schema-mode dispatch (where many tenants share one PG database
// via `SET search_path`) is a Postgres-only optimization; on non-PG
// backends, a schema-mode org returns `TenancyError::Validation`
// from `TenantPools<DB>::scoped_pool_dyn` with a message pointing
// the user at database-mode.
#[cfg(feature = "admin")]
pub mod admin;
// Agents + skills are an MCP-only concept (the grant unit for tool
// authorization). Gated behind `mcp` so non-MCP tenancy projects don't
// compile the models, register them for `makemigrations`, or carry their
// tables in the bootstrap. Enabling `mcp` makes `makemigrations` emit the
// `CreateModel`; disabling it emits the `DropModel`.
#[cfg(feature = "mcp")]
pub mod agents;
pub mod auth;
pub mod auth_backends;
pub mod auth_routes;
pub mod bootstrap;
pub mod branding;
pub mod database_pools;
mod db_identity;
/// Saved database servers that tenant databases are provisioned on.
pub mod db_server;
/// Taking a tenant out of service — the steps `drop-tenant` and
/// `purge-tenant` run, callable from anything that is not a terminal.
pub mod decommission;
mod error;
/// A new tenant's first admin and their set-password link.
pub mod first_admin;
pub mod impersonation_handoff;
pub mod jwt_lifecycle;
pub mod login;
pub mod manage;
/// Member (end-user) social SSO — OpenID Connect / social OAuth login
/// for a tenant's own user pool, with optional auto-provisioning.
/// Reuses the admin-independent `crate::auth::sso` core + the DB-backed
/// `SsoProvider` rows — builds with `tenancy + sso`, no admin required.
#[cfg(all(feature = "tenancy", feature = "sso"))]
pub mod member_auth;
// v0.45 (#253) — `manage_interactive` was promoted to the crate
// root so the bare admin's `create-admin` verb (slice B) can reuse
// the same TTY-gated prompt helpers. Re-export keeps existing
// tenancy callers (`tenants.rs`, `users.rs`) working.
pub(crate) use crate::manage_interactive;
pub mod middleware;
pub mod migrate;
/// Tenant migrations against a recorded, streamable run.
pub mod migrate_run;
/// Engine v2 under tenancy: the registry chain, then every tenant's.
pub(crate) mod migrate_v2;
/// Purges and password rotations, reported step by step and recorded.
pub mod operation;
pub mod operator_console;
/// Operator TOTP devices, the console's optional second factor.
#[cfg(feature = "totp")]
pub mod operator_totp;
pub mod operators;
pub mod org_edit;
pub mod org_host;
pub mod password;
/// Moved to [`crate::auth::permissions`] in 0.80.0.
#[doc(hidden)]
#[deprecated(
    since = "0.80.0",
    note = "moved to rustango::auth::permissions; the old path is removed in 1.0.0"
)]
pub mod permissions {
    pub use crate::auth::permissions::*;
}
mod pools;
#[cfg(feature = "postgres")]
pub(crate) mod schema_role;
#[cfg(feature = "postgres")]
pub use schema_role::{ROLE_SECRET_ENV, ROLE_SECRET_PREVIOUS_ENV};
/// Reaching a tenant's database before anything is written to the
/// registry, so a bad URL cannot leave a half-provisioned tenant.
pub mod preflight;
/// Moved to [`crate::auth::principal`] in 0.80.0.
#[doc(hidden)]
#[deprecated(
    since = "0.80.0",
    note = "moved to rustango::auth::principal; the old path is removed in 1.0.0"
)]
pub mod principal {
    pub use crate::auth::principal::*;
}
/// Standing up a tenant — the steps the `create-tenant` verb runs,
/// callable from anything that is not a terminal.
pub mod provision;
/// Durable record of provisioning runs and their events, so a run
/// survives a reconnect and is readable from a second pod.
pub mod provision_store;
/// Inbound webhook that creates a tenant from a billing event.
///
/// Gated on `webhook`, which is where HMAC verification lives: a
/// tenancy deployment that does not expose this endpoint has no reason
/// to compile signature machinery for it.
#[cfg(feature = "webhook")]
pub mod provision_webhook;
/// Moved to [`crate::core::tenant`] in 0.80.0.
#[doc(hidden)]
#[deprecated(
    since = "0.80.0",
    note = "moved to rustango::core::tenant; the old path is removed in 1.0.0"
)]
pub mod request_tenant {
    pub use crate::core::tenant::{RequestTenant, TenantPathPrefix};
}
mod resolver;
mod resolver_cache;
#[cfg(feature = "mcp")]
pub(crate) use resolver::active_org_by_id;
pub mod routes;
mod schema_name;
mod secrets;
pub mod session;
/// Per-`Org` SSO (OpenID Connect / social OAuth) login for the tenant
/// admin — the `admin-sso` feature. Reuses `crate::admin::sso`.
#[cfg(feature = "admin-sso")]
pub(crate) mod sso;
pub mod sweep;
// v0.38 slice 24 — the operator console is tri-dialect: it runs on whichever backend `TenantPools<DB>` was
// built with, schema-mode dispatch only fires on PG (by language),
// and the inner admin uses the unified `crate::sql::Pool` enum.
/// The database rights each storage mode needs, and what a login has.
pub mod rights;
pub mod server;
/// Creating and dropping a database-mode tenant's database and login.
pub mod server_admin;
/// A tenant whose database rustango made on a saved server: rotating its
/// login's password.
pub mod server_tenant;
#[cfg(test)]
mod table_policy_tests;
pub mod tenant_console;
mod unresolved;
pub mod used_jti;

// Old paths of items that moved in 0.80.0: hidden, removed in 1.0.0.
// UPGRADING's module-moves table lists them; `module_moves.rs` keeps them hidden.
#[doc(hidden)]
pub use crate::auth::permissions::{
    auto_create_permissions_pool, clear_user_perm_pool, create_role_pool, ensure_tables_pool,
    get_or_create_role_pool, grant_role_perm_pool, has_all_perms_pool, has_any_perm_pool,
    has_perm_pool, model_codenames, revoke_role_perm_pool, set_user_perm_pool,
    user_permissions_pool, user_roles_pool, user_roles_qs_pool, RoleId, UserId,
};
#[doc(hidden)]
pub use crate::auth::principal::{
    AuthenticatedUser, CurrentUser, OptionalPrincipal, Principal, PrincipalKind,
};
#[doc(hidden)]
pub use crate::auth::user::User;
#[doc(hidden)]
pub use crate::core::tenant::{
    org_generation, BackendKind, Org, OrgGeneration, RequestTenant, StorageMode, TenantPathPrefix,
    TenantSlug,
};
#[cfg(feature = "mcp")]
pub use agents::{
    add_skill_resource_pool, agent_auth_state_pool, agent_owner_is_active_pool,
    agent_token_still_valid_pool, authenticate_agent_by_prefix_pool, authenticate_agent_pool,
    create_agent_pool, create_skill_pool, create_user_key_pool, delete_user_keys_pool,
    grant_skill_pool, list_agents_pool, list_skills_pool, list_user_keys_pool,
    map_skill_to_permission_pool, resolve_agent_grants_pool, resolve_user_agent_grants_pool,
    resources_for_skills_pool, revoke_skill_pool, revoke_user_key_pool, rotate_agent_secret_pool,
    skills_by_codenames_pool, unmap_skill_from_permission_pool, Agent, AgentError, AgentGrant,
    AgentSecret, AgentSkill, AgentSkillPermission, AgentSkillResource, AgentSkillTool,
};
pub use auth::{
    authenticate_operator_pool, authenticate_user_pool, validate_tenant_user_schema, Operator,
    PasswordVerified, TenantUserModel, REQUIRED_USER_COLUMNS,
};
pub use auth_backends::{
    create_api_key, ensure_api_keys_table_pool, set_api_key_secret, ApiKeyBackend, AuthBackend,
    AuthError, AuthUser, BoxedBackend, JwtBackend, ModelBackend,
};
pub use bootstrap::{init_tenancy, init_tenancy_with, InitTenancyReport};
pub use database_pools::{DatabaseConn, DatabasePool, DatabasePools};
pub use db_server::{
    DbServer, DbServerError, DbServerSpec, PasswordChange, TenantDatabase, TlsMode,
};
pub use error::TenancyError;
pub use first_admin::{CreatedAdmin, FirstAdmin, FirstAdminHandover, Handover, SetPasswordLink};
pub use login::{configure_login_field, find_login_user, login_field, login_key};
#[cfg(feature = "sso")]
pub use login::{email_gaps, EmailGaps};
#[cfg(all(feature = "tenancy", feature = "sso"))]
pub use member_auth::{member_sso_router, CurrentMember, MemberAuthConfig, MEMBER_COOKIE};
pub use middleware::RouterAuthExt;
pub use migrate::{
    migrate_one_tenant, migrate_registry, migrate_registry_pool, migrate_tenants_db,
    migrate_tenants_db_with_progress, migrate_tenants_dyn, migrate_tenants_dyn_with_progress,
    Chain, TenantMigrationEvent, TenantMigrationObserver, TenantMigrationOutcome,
    TenantMigrationReport,
};
#[cfg(feature = "postgres")]
pub use migrate::{migrate_tenants, migrate_tenants_with_progress};
#[cfg(feature = "totp")]
pub use operator_totp::OperatorTotp;
pub use org_host::{
    add_host, list_for_org, normalize_hostname, remove_host, set_host_enabled, HostError, OrgHost,
    TenantHost,
};
#[cfg(feature = "postgres")]
pub(crate) use pools::boot_checks;
#[cfg(all(test, feature = "sqlite"))]
pub(crate) use pools::build_database_pool;
#[cfg(all(test, feature = "postgres"))]
pub(crate) use pools::scoped_pool_options;
#[cfg(any(feature = "postgres", feature = "manage"))]
pub(crate) use pools::RegistryConnect;
pub use pools::{
    DefaultTenantDb, PrewarmReport, TenantConn, TenantPool, TenantPoolInvalidator, TenantPools,
    TenantPoolsConfig,
};
#[cfg(all(test, feature = "sqlite"))]
pub(crate) use resolver::prefix_looked_up;
pub(crate) use resolver::{host_is_apex, ApexPathPrefixResolver};
pub use resolver::{
    invalidate_host_cache, invalidate_org_cache, ChainResolver, HeaderResolver, ListenerPort,
    OrgResolver, PathPrefixResolver, PortResolver, RegisteredHostResolver, SubdomainResolver,
};
pub(crate) use schema_name::SchemaDrop;
pub use schema_name::SchemaName;
// The resolver's process-global test hooks are deliberately NOT public
// API of `tenancy` — they live in `crate::testkit`, so the name says
// what they are and they are not permanent semver surface a caller
// could use to defeat the fingerprint or the breaker in production.
// Gated to match `testkit`'s own gate, so a production build neither
// compiles them in nor warns about an unused re-export.
#[cfg(all(test, feature = "sqlite"))]
pub(crate) use resolver::isolated as isolated_resolver;
#[cfg(any(test, feature = "testkit"))]
pub(crate) use resolver::{
    expire_generation, reset_generation, reset_org_cache, reset_registry_breaker,
};
pub use routes::RouteConfig;
pub use secrets::{
    seal, ChainSecretsResolver, EnvSecretsResolver, LiteralSecretsResolver, SealedSecretsResolver,
    SecretsError, SecretsResolver, TenantSecrets, PREVIOUS_KEY_VAR, REQUIRE_SEALED_VAR,
};
pub use sweep::{
    active_tenants, for_each_tenant, with_tenant, SweepError, TenantOutcome, TenantSweep,
};
pub use unresolved::TenantRegistry;
pub use used_jti::{DbJtiStore, UsedJti};

/// Per-request extractors for handlers — tenancy-aware DI. Ships
/// [`extractors::Tenant`], [`extractors::SessionUser`], and
/// [`extractors::SessionOperator`].
#[cfg(feature = "tenancy")]
pub mod extractors;
