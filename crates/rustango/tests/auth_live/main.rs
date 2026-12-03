//! `auth_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod auth_live;
pub mod database_functions_live;
pub mod operator_console_orgs_edit_live;
pub mod org_live;
pub mod permissions_upsert_live;
pub mod resolver_live;
pub mod tenant_admin_live;
pub mod tenant_auth_live;
pub mod tenant_fk_schema_live;
pub mod tenant_migrate_live;
pub mod tenant_request_scope_live;
