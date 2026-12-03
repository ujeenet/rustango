//! `extra_sqlite_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod admin_totp_2fa_e2e;
pub mod auth_binds_to_the_request_tenant;
pub mod database_pools_sqlite_file_live;
pub mod lock_sqlite_warning;
pub mod orm_aggregation;
pub mod orm_delta;
pub mod orm_joins;
pub mod orm_json_dates;
pub mod orm_setops;
pub mod orm_subquery;
pub mod orm_window;
pub mod orm_writes;
pub mod soft_delete_without_postgres;
pub mod sqlite_pragmas_live;
