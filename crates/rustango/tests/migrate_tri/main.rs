//! `migrate_tri` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod apply_all_index_tri;
pub mod manage_commands_tri;
pub mod manage_data_verbs_tri;
pub mod migrate_autodetect_tri;
pub mod migrate_ddl_tri;
pub mod migrate_engine_v2_refusal_tri;
pub mod migrate_runner_tri;
pub mod migrate_v2_hist_tri;
pub mod system_chain_order_tri;
pub mod test_db_tri;
