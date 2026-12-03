//! `misc_sqlite_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod app_signin_helpers_sqlite_live;
pub mod cache_db_backend_sqlite_live;
pub mod i18n_db_overrides_sqlite_live;
pub mod inspectdb_sqlite_live;
pub mod inspectdb_views_sqlite_live;
pub mod jobs_sqlite_live;
pub mod manage_edit_tenant_sqlite_live;
pub mod manage_hosts_sqlite_live;
pub mod manage_inspect_sqlite_live;
pub mod manage_operators_sqlite_live;
pub mod manage_tenancy_cli_sqlite_live;
pub mod mcp_e2e_sqlite_live;
pub mod mcp_manage_verbs_sqlite_live;
pub mod mcp_user_keys_sqlite_live;
pub mod media_sqlite_live;
pub mod migrate_fake_initial_sqlite_live;
pub mod migrate_reconcile_sqlite_live;
pub mod migrate_registry_pool_sqlite_live;
pub mod migrate_runpython_sqlite_live;
pub mod migrate_signals_sqlite_live;
