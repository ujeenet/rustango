//! `guards` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod auto_now_add_sqlite_format;
pub mod branding_urls_are_escaped;
pub mod cursor_pagination_on_a_timestamp;
pub mod database_url_one_resolver;
pub mod dialect_branches_use_kind;
pub mod docs_compile;
pub mod docs_contract;
pub mod docs_glossary;
pub mod docs_inventories;
pub mod docs_links;
pub mod docs_live_suite_counts;
pub mod docs_versions;
pub mod doctest_ignore_budget;
pub mod env_override_spelling;
pub mod every_ci_job_is_deduped;
pub mod every_example_crate_is_built;
pub mod every_live_suite_runs_in_ci;
pub mod every_matches_is_asserted;
pub mod every_migrate_path_normalises_datetimes;
pub mod every_router_builder_declares_access;
pub mod every_serve_shuts_down_gracefully;
pub mod every_serving_path_is_observable;
pub mod every_structural_guard_runs_in_ci;
pub mod every_test_suite_compiles_in_ci;
pub mod framework_tables_are_never_hand_built;
pub mod live_profile_stays_serial;
pub mod live_suites_fail_loudly;
pub mod logging_fields_agree;
pub mod macro_internals_stays_internal;
pub mod macro_no_backend_cfg;
pub mod no_orphaned_doc_comments;
pub mod one_html_escaper;
pub mod one_redirect_sanitizer;
pub mod pool_construction;
pub mod public_errors_are_non_exhaustive;
pub mod sql_writer_golden;
pub mod sqlite_datetime_ddl_is_consistent;
pub mod sqlite_datetime_normalise;
pub mod system_migration_scopes;
pub mod tenant_datetime_sweep_sqlite_file_live;
pub mod tenant_routers_serve_any_backend;
pub mod tracing_targets;
