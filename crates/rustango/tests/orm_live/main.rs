//! `orm_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod adhoc_joins_live;
pub mod audit_live;
pub mod casts_encrypted_pg_live;
pub mod contenttypes_live;
pub mod contenttypes_pool_live;
pub mod default_permissions_live;
pub mod extra_permissions_live;
pub mod fk_on_delete_live;
pub mod foreign_key_live;
pub mod generated_columns_live;
pub mod generic_m2m_pg_live;
pub mod get_latest_by_live;
pub mod host_validation_live;
pub mod mixins_live;
pub mod non_superuser_admin_visibility_live;
pub mod pools_live;
pub mod prefetch_non_i64_pk_live;
pub mod prefetch_related_live;
pub mod preflight_live;
pub mod pure_sqlite_stack_live;
pub mod registry_role_schema_shadow_live;
pub mod save_live;
pub mod save_partial_live;
pub mod self_fk_live;
pub mod shortcuts_live;
pub mod smtp_mailer_live;
pub mod sqlite_bulk_update_live;
pub mod sqlite_live;
pub mod sqlite_registry_proof_live;
pub mod ssl_redirect_live;
pub mod upsert_unique_together_live;
pub mod wizard_live;
