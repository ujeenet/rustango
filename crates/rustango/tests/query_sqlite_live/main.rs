//! `query_sqlite_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod count_distinct_sqlite_live;
pub mod filter_date_lookup_sqlite_live;
pub mod first_last_sqlite_live;
pub mod funcs_batch1_sqlite_live;
pub mod funcs_batch2_sqlite_live;
pub mod json_array_length_sqlite_live;
pub mod queryset_aggregates_sqlite_live;
pub mod queryset_clone_sqlite_live;
pub mod queryset_doesnt_exist_sqlite_live;
pub mod queryset_exclude_sqlite_live;
pub mod queryset_find_sqlite_live;
pub mod queryset_get_or_create_method_sqlite_live;
pub mod queryset_in_random_order_sqlite_live;
pub mod queryset_increment_decrement_sqlite_live;
pub mod queryset_is_empty_sqlite_live;
pub mod queryset_or_fail_sqlite_live;
pub mod queryset_order_by_desc_asc_sqlite_live;
pub mod queryset_paginate_sqlite_live;
pub mod queryset_pks_sqlite_live;
pub mod queryset_pluck_pairs_sqlite_live;
pub mod queryset_pluck_sqlite_live;
pub mod queryset_reorder_sqlite_live;
pub mod queryset_skip_take_sqlite_live;
pub mod queryset_sole_sqlite_live;
pub mod queryset_to_sql_sqlite_live;
pub mod queryset_value_sqlite_live;
pub mod queryset_where_column_sqlite_live;
pub mod queryset_where_exists_sqlite_live;
pub mod queryset_where_has_count_sqlite_live;
pub mod queryset_where_has_filter_sqlite_live;
pub mod queryset_where_has_sqlite_live;
pub mod queryset_where_in_subquery_sqlite_live;
pub mod queryset_where_key_sqlite_live;
pub mod subquery_join_sqlite_live;
pub mod unique_when_sqlite_live;
pub mod values_flat_first_pool_sqlite_live;
