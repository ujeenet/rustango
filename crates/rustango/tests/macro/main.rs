//! `macro` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod derive_model;
pub mod derive_optional_fields;
pub mod field_types_decimal_binary_time;
pub mod macro_blank;
pub mod macro_choices;
pub mod macro_citext;
pub mod macro_db_comment;
pub mod macro_db_table_comment;
pub mod macro_decimal_time_binary;
pub mod macro_editable;
pub mod macro_filepath_field;
pub mod macro_fk_no_postgres;
pub mod macro_ipaddress_field;
pub mod macro_managed;
pub mod macro_meta_verbose_name;
pub mod macro_validators;
pub mod macro_verbose_name;
pub mod model_help_text;
pub mod model_missing_docs;
pub mod model_query_alias;
