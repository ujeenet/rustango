//! `model_sqlite_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod model_aggregate_shortcuts_sqlite_live;
pub mod model_bulk_update_delete_sqlite_live;
pub mod model_chunk_sqlite_live;
pub mod model_compare_take_page_sqlite_live;
pub mod model_contains_pk_sqlite_live;
pub mod model_count_exists_sqlite_live;
pub mod model_destroy_pool_sqlite_live;
pub mod model_find_many_or_fail_sqlite_live;
pub mod model_find_many_sqlite_live;
pub mod model_find_or_first_or_sole_sqlite_live;
pub mod model_find_or_insert_sqlite_live;
pub mod model_find_or_new_sqlite_live;
pub mod model_first_pool_sqlite_live;
pub mod model_first_where_sqlite_live;
pub mod model_fresh_pool_sqlite_live;
pub mod model_global_scope_sqlite_live;
pub mod model_increment_decrement_sqlite_live;
pub mod model_increment_each_sqlite_live;
pub mod model_insert_or_ignore_sqlite_live;
pub mod model_is_value_pool_sqlite_live;
pub mod model_last_sqlite_live;
pub mod model_latest_earliest_sqlite_live;
pub mod model_not_filter_and_meta_sqlite_live;
pub mod model_paginate_sqlite_live;
pub mod model_pluck_pool_sqlite_live;
pub mod model_random_oldest_newest_sqlite_live;
pub mod model_reverse_has_sqlite_live;
pub mod model_soft_delete_scope_pool_sqlite_live;
pub mod model_through_relation_sqlite_live;
pub mod model_trashed_predicate_sqlite_live;
pub mod model_truncate_pool_sqlite_live;
pub mod model_where_any_all_sqlite_live;
pub mod model_where_date_part_shortcuts_sqlite_live;
pub mod model_where_like_shortcuts_sqlite_live;
pub mod model_where_pool_sqlite_live;
pub mod model_where_predicate_shortcuts_sqlite_live;
