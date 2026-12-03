//! `admin` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod admin_change_password_throttle;
pub mod admin_table_missing;
pub mod form_clean_methods;
pub mod form_derive;
pub mod serializer_carries_a_foreign_key;
pub mod serializer_cross_validate;
pub mod serializer_derive;
pub mod serializer_model_rules;
pub mod serializer_serde_attrs;
pub mod template_view;
pub mod template_views_secret_columns;
pub mod view_marker;
pub mod viewset_bulk_create_is_atomic;
pub mod viewset_derive_pool_tridialect_compile;
pub mod viewset_derive_serializer_compile;
pub mod viewset_open_writes_refused;
