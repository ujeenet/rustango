//! `auth_sqlite_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod database_pools_sqlite_live;
pub mod database_routers_sqlite_live;
pub mod database_tenant_sqlite_live;
pub mod login_hash_queue_sqlite_live;
pub mod login_limits_tenancy_sqlite_live;
pub mod login_throttle_sqlite_live;
pub mod operator_console_access_log_sqlite_live;
pub mod operator_console_audit_sqlite_live;
pub mod operator_console_decommission_sqlite_live;
pub mod operator_console_errors_sqlite_live;
pub mod operator_console_hosts_sqlite_live;
pub mod operator_console_migrate_sqlite_live;
pub mod operator_console_mount_sqlite_live;
pub mod operator_console_operators_sqlite_live;
pub mod operator_console_prewarm_sqlite_live;
pub mod operator_console_provisioning_sqlite_live;
pub mod org_cache_sqlite_live;
pub mod org_hosts_sqlite_live;
pub mod passkey_store_sqlite_live;
pub mod permissions_sqlite_live;
pub mod provision_sqlite_live;
pub mod provision_store_sqlite_live;
pub mod provision_webhook_sqlite_live;
pub mod resolver_registry_breaker_sqlite_live;
pub mod session_user_sqlite_live;
pub mod sso_link_tenancy_sqlite_live;
pub mod tenancy_manage_sqlite_live;
pub mod tenancy_security_headers_sqlite_live;
pub mod tenant_admin_security_sqlite_live;
pub mod tenant_admin_session_sqlite_live;
pub mod tenant_auth_sqlite_live;
pub mod tenant_extractor_sqlite_live;
pub mod tenant_first_admin_sqlite_live;
pub mod tenant_pools_sqlite_live;
pub mod tenant_sign_in_page_sqlite_live;
pub mod tenant_sweep_sqlite_live;
pub mod tenant_unreadable_org_sqlite_live;
