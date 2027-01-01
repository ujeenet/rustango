//! Multi-tenancy for rustango.
//!
//! Rustango is "organizations-aware" without listing every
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
//! 7. **Two storage modes, one universal + one PG optimization**.
//! Database-mode (one dedicated DB/file per tenant)
//!    works on every backend — PostgreSQL, MySQL, and SQLite — and
//!    is the right default for enterprise B2B, compliance-sensitive
//!    deployments, and anything with fewer than a few hundred
//!    tenants. Schema-mode (many tenants share one PG database;
//!    each tenant logs in as its own role) is a Postgres-only
//!    optimization for high-N-low-revenue SaaS where connection
//!    counts or per-tenant DB overhead actually matter. On MySQL
//!    and SQLite, `Org.storage_mode = "schema"` returns a clear
//!    runtime validation error pointing the user at database-mode;
//!    isolation semantics are equivalent.

// `tenancy::admin` is tri-dialect: handler bodies route
// through the ORM `_pool` family + the unified `crate::sql::Pool`
// enum. Tenants in database-mode work on PG / MySQL / SQLite. The
// schema-mode dispatch (where many tenants share one PG database
// via `SET search_path`) is a Postgres-only optimization; on non-PG
// backends, a schema-mode org returns `TenancyError::SchemaModeUnsupported`
// from `TenantPools<DB>::scoped_pool` with a message pointing
// the user at database-mode.
#[cfg(feature = "admin")]
/// Seals the erased tenant handles; not public API.
#[doc(hidden)]
pub mod __sealed {
    /// Only the framework's own handles, and test doubles, implement it.
    pub trait Sealed {}
}

pub mod admin;
/// Tenant pages in the registry admin: new tenant, rerun setup, purge.
mod admin_tenants;
/// The databases an app's setup made, as a purge checks and drops them.
mod app_databases;
/// Who may enter the tenant console, and where its sessions are minted.
pub(crate) mod console_access;
/// The tenant console's two-factor steps: the code after sign-in, and enrolment.
#[cfg(feature = "totp")]
mod console_totp;
/// Tenant users' TOTP devices.
#[cfg(feature = "totp")]
pub(crate) mod user_totp;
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
pub(crate) mod db_identity;
/// Saved database servers that tenant databases are provisioned on.
pub mod db_server;
/// Taking a tenant out of service — the steps `drop-tenant` and
/// `purge-tenant` run, callable from anything that is not a terminal.
pub mod decommission;
mod error;
/// A new tenant's first admin and their set-password link.
pub mod first_admin;
mod form_once;
pub mod impersonation_handoff;
pub mod jwt_lifecycle;
pub mod login;
/// Tenant logins on every backend: derived names and passwords, how each
/// tenant logs in, and the grants it gets.
pub mod logins;
pub mod manage;
/// Member (end-user) social SSO — OpenID Connect / social OAuth login
/// for a tenant's own user pool, with optional auto-provisioning.
/// Reuses the admin-independent `crate::auth::sso` core + the DB-backed
/// `SsoProvider` rows — builds with `tenancy + sso`, no admin required.
#[cfg(all(feature = "tenancy", feature = "sso"))]
pub mod member_auth;
pub mod member_session;
// The next two carry their docs inside: outer docs would make rustdoc
// resolve the inner links from this module.
#[cfg(all(feature = "tenancy", feature = "sso"))]
pub mod sso_central;
#[cfg(all(feature = "tenancy", feature = "sso"))]
pub mod sso_handoff;
// `manage_interactive` lives at the crate
// root so the bare admin's `create-admin` verb can reuse
// the same TTY-gated prompt helpers. Re-export keeps existing
// tenancy callers (`tenants.rs`, `users.rs`) working.
pub(crate) use crate::manage_interactive;
pub mod middleware;
pub mod migrate;
/// Tenant migrations against a recorded, streamable run.
pub mod migrate_run;
/// Engine v2 under tenancy: the registry chain, then every tenant's.
pub(crate) mod migrate_v2;
mod migrated;
/// Purges and password rotations, reported step by step and recorded.
pub mod operation;
pub mod operator_console;
/// Operator TOTP devices, the console's optional second factor.
#[cfg(feature = "totp")]
pub mod operator_totp;
pub mod operators;
pub mod org_edit;
pub mod org_host;
pub(crate) mod password;
mod pools;
pub(crate) mod pools_handle;
pub use logins::{ROLE_SECRET_ENV, ROLE_SECRET_PREVIOUS_ENV};
/// Reaching a tenant's database before anything is written to the
/// registry, so a bad URL cannot leave a half-provisioned tenant.
pub mod preflight;
/// Standing up a tenant — the steps the `create-tenant` verb runs,
/// callable from anything that is not a terminal.
pub mod provision;
/// What an app adds to provisioning: a slug from a name, the database-name
/// template, and hooks that run inside the run.
pub mod provision_hooks;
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
#[cfg(feature = "media")]
mod purge_media;
mod registry_audit;
pub(crate) mod resolver;
mod resolver_cache;
#[cfg(any(feature = "mcp", feature = "sso"))]
pub(crate) use resolver::active_org_by_id;
pub mod routes;
mod schema_name;
mod secrets;
pub mod session;
mod siblings;
// Documented inside, for the same reason.
#[cfg(feature = "sso")]
pub mod sso;
pub mod sweep;
// The operator console is tri-dialect: it runs on whichever backend `TenantPools<DB>` was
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
pub(crate) mod upgrade;
pub mod used_jti;
pub use crate::sql::schema_alias::{install_schema_aliases, NoTenant, SchemaAliasRule};
#[cfg(feature = "mcp")]
pub use agents::{
    add_skill_resource, add_skill_tools, agent_auth_state, agent_owner_is_active,
    agent_token_still_valid, authenticate_agent, authenticate_agent_by_prefix, create_agent,
    create_skill, create_user_key, delete_user_keys, grant_skill, list_agents, list_skills,
    list_user_keys, map_skill_to_permission, resolve_agent_grants, resolve_user_agent_grants,
    resources_for_skills, revoke_skill, revoke_user_key, rotate_agent_secret, skills_by_codenames,
    unmap_skill_from_permission, update_skill, upsert_skill, Agent, AgentError, AgentGrant,
    AgentSecret, AgentSkill, AgentSkillPermission, AgentSkillResource, AgentSkillTool,
    SkillChanges,
};
pub use auth::{
    authenticate_operator, authenticate_user, validate_tenant_user_schema, Authenticated, Operator,
    PasswordVerified, TenantUserModel, REQUIRED_USER_COLUMNS,
};
#[cfg(feature = "totp")]
pub use auth::{CodeError, CodeOwed};
pub use auth_backends::{
    create_api_key, ensure_api_keys_table, set_api_key_secret, ApiKeyBackend, AuthBackend,
    AuthError, BoxedBackend, JwtBackend, ModelBackend,
};
pub use bootstrap::{init_tenancy, init_tenancy_with, InitTenancyReport};
pub use db_server::{
    DbServer, DbServerError, DbServerSpec, PasswordChange, TenantDatabase, TlsMode,
};
pub use error::{NamingError, TenancyError};
pub use first_admin::{CreatedAdmin, FirstAdmin, FirstAdminHandover, Handover, SetPasswordLink};
pub use login::{configure_login_field, find_login_user, login_field, login_key};
#[cfg(feature = "sso")]
pub use login::{email_gaps, EmailGaps};
#[cfg(all(feature = "tenancy", feature = "sso"))]
pub use member_auth::{member_sso_router, MemberAuthConfig, OnSignIn, SsoSignIn};
pub use member_session::{CurrentMember, MEMBER_COOKIE};
pub use middleware::RouterAuthExt;
pub use migrate::{
    migrate_one_tenant, migrate_tenants, Chain, MigrateOptions, TenantMigrationEvent,
    TenantMigrationObserver, TenantMigrationOutcome, TenantMigrationReport,
};
// Engine v1 runners: `migrate_tenants` picks the engine.
#[doc(hidden)]
pub use migrate::{
    migrate_registry, migrate_registry_pool, migrate_tenants_db, migrate_tenants_db_with_progress,
    migrate_tenants_dyn, migrate_tenants_dyn_with_progress,
};
#[doc(hidden)]
#[cfg(feature = "postgres")]
pub use migrate::{migrate_tenants_pg, migrate_tenants_with_progress};
pub(crate) use migrated::MigratedHooks;
pub use migrated::TenantMigrated;
#[cfg(feature = "totp")]
pub use operator_totp::OperatorTotp;
pub use org_host::{
    add_host, list_for_org, normalize_hostname, remove_host, set_host_enabled, HostError, OrgHost,
    TenantHost,
};
pub(crate) use pools::boot_checks;
#[cfg(feature = "manage")]
pub(crate) use pools::boot_checks_read_only;
#[cfg(all(test, feature = "sqlite"))]
pub(crate) use pools::build_database_pool;
#[cfg(all(test, feature = "postgres"))]
pub(crate) use pools::scoped_pool_options;
pub use pools::{
    PrewarmReport, TenantConn, TenantDb, TenantPoolInvalidator, TenantPools, TenantPoolsConfig,
};
pub use pools_handle::TenantPoolsHandle;
pub use provision_hooks::{
    slug_from_name, AppAdmin, DatabaseNameTemplate, FirstAdminRequest, ProvisionContext,
    StatusLine, StatusRequest, TemplateError, TemplateFault, TenantPurged,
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
#[cfg(feature = "totp")]
pub use user_totp::reset_user_totp;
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
