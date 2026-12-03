//! `misc_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod cache_db_backend_add_live;
pub mod cache_delete_prefix_live;
pub mod i18n_settings_live;
pub mod inspectdb_live;
pub mod jobs_pg_live;
pub mod logging_file_appender_live;
pub mod logging_file_sink_live;
pub mod manage_change_password_live;
pub mod manage_live;
pub mod mcp_user_keys_pg_live;
pub mod migrate_builder_live;
pub mod migrate_live;
pub mod migrate_makemigrations_merge_live;
pub mod migrate_progress_live;
pub mod migrate_reconcile_pg_live;
pub mod migrate_tenant_storage_live;
pub mod schema_tenant_roles_live;
pub mod sse_pg_live;
pub mod template_context_processors_live;
pub mod template_extensions_live;
pub mod test_db_rollback_live;
