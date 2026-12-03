//! `mysql_only_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod audit_mysql_live;
pub mod database_pools_mysql_live;
pub mod fixtures_mysql_live;
pub mod funcs_batch1_mysql_live;
pub mod inspectdb_mysql_live;
pub mod jobs_mysql_live;
pub mod login_throttle_mysql_live;
pub mod mcp_user_keys_mysql_live;
pub mod media_tags_mysql_live;
pub mod migrate_drop_index_mysql_live;
pub mod migrate_fake_initial_mysql_live;
pub mod migrate_partial_apply_mysql_live;
pub mod migrate_reconcile_mysql_live;
pub mod mysql_live;
pub mod permissions_mysql_live;
pub mod tenancy_manage_mysql_live;
