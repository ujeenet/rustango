//! `auth_tri` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod agent_grants_unique_tri;
pub mod api_key_hmac_tri;
pub mod basic_auth_cache_tri;
pub mod boot_races_tri;
pub mod db_servers_tri;
pub mod login_throttle_cache_tri;
pub mod logout_revokes_sessions_tri;
pub mod operator_console_totp_tri;
pub mod operator_last_active_tri;
pub mod org_admin_claims_tri;
pub mod org_host_claims_tri;
pub mod password_reset_links_tri;
pub mod permissions_inactive_tri;
pub mod resolver_per_registry_tri;
pub mod server_tenant_tri;
pub mod sso_link_tri;
pub mod sso_policy_tri;
pub mod sso_shared_console_tri;
pub mod tenancy_manage_tri;
pub mod tenant_admin_state_tri;
pub mod tenant_admin_tables_tri;
pub mod tenant_cache_keys_tri;
pub mod tenant_database_tri;
pub mod tenant_login_field_tri;
pub mod tenant_provision_tri;
pub mod tenant_purge_tri;
pub mod tenant_registry_cache_tri;
pub mod used_jti_store_tri;
