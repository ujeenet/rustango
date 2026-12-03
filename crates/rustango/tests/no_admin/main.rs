//! `no_admin` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod http_without_admin;
pub mod oauth2_router_standalone;
