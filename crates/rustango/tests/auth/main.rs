//! `auth` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod api_key_cli_loads_secret;
pub mod auth_decorators_non_pg_build;
pub mod auth_flow_links_tenant_bound;
pub mod auth_signals;
pub mod csrf_layer;
pub mod csrf_trusted_origins;
pub mod database_functions;
pub mod jwt_lifecycle_is_a_real_jwt;
pub mod jwt_logout_actually_revokes;
pub mod login_settings;
pub mod operator_branding_env;
pub mod password_reset_confirm;
pub mod password_reset_ends_existing_sessions;
pub mod password_reset_policy_and_replay;
pub mod session_secret_means_one_thing;
pub mod sso_provider_ddl;
pub mod tenancy_help_matches_behaviour;
pub mod tenancy_prune_sqlite;
pub mod tenant_pool_config_is_reachable;
