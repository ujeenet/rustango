//! `query_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod aggregate_fetch_on_pg_live;
pub mod aggregate_filter_live;
pub mod array_field_pg_live;
pub mod case_expressions_live;
pub mod date_functions_live;
pub mod defer_only_live;
pub mod explain_live;
pub mod f_expressions_live;
pub mod filter_lookup_live;
pub mod gis_geometry_postgis_live;
pub mod gis_spatial_queries_postgis_live;
pub mod groupby_inference_live;
pub mod having_auto_routing_live;
pub mod hstore_field_pg_live;
pub mod in_bulk_live;
pub mod iterator_live;
pub mod like_escape_live;
pub mod order_by_annotate_live;
pub mod order_by_enhancements_live;
pub mod order_random_live;
pub mod pg_aggregates_live;
pub mod q_xor_live;
pub mod queryset_annotate_relation_live;
pub mod queryset_rel_m2m_gfk_live;
pub mod range_field_pg_live;
pub mod select_for_update_live;
pub mod select_related_live;
pub mod set_algebra_live;
pub mod subquery_expressions_live;
pub mod subquery_join_lateral_pg_live;
pub mod vector_pgvector_pg_live;
pub mod where_expr_live;
pub mod window_functions_live;
