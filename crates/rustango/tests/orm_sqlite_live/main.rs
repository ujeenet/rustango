//! `orm_sqlite_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod access_admin_codename_sqlite_live;
pub mod access_log_tenant_sqlite_live;
pub mod all_pool_sqlite_live;
pub mod assert_num_queries_sqlite_live;
pub mod audit_cleanup_sqlite_live;
pub mod audit_pool_sqlite_live;
pub mod bulk_insert_chunking_sqlite_live;
pub mod bulk_update_api_sqlite_live;
pub mod casts_encrypted_sqlite_live;
pub mod clear_cache_sqlite_live;
pub mod createcachetable_sqlite_live;
pub mod databases_using_sqlite_live;
pub mod default_uuid_v7_sqlite_live;
pub mod find_or_fail_pool_sqlite_live;
pub mod find_pool_sqlite_live;
pub mod fixtures_sqlite_live;
pub mod fk_ambiguous_on_sqlite_live;
pub mod foreign_key_sqlite_live;
pub mod generic_m2m_sqlite_live;
pub mod get_or_create_sqlite_live;
pub mod m2m_changed_signal_sqlite_live;
pub mod m2m_sqlite_live;
pub mod macro_field_shortcut_collision_sqlite_live;
pub mod orm_advanced_sqlite_live;
pub mod owned_by_bearer_sqlite_live;
pub mod per_fk_related_name_sqlite_live;
pub mod prefetch_filtered_sqlite_live;
pub mod prunable_sqlite_live;
pub mod refresh_replicate_sqlite_live;
pub mod reverse_relation_sqlite_live;
pub mod row_copies_sqlite_live;
pub mod row_to_json_pool_sqlite_live;
pub mod soft_delete_pool_instance_sqlite_live;
pub mod soft_delete_queryset_sqlite_live;
pub mod tx_methods_sqlite_live;
