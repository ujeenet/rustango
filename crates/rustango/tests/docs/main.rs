//! `docs` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod auth_api_keys_doc;
pub mod auth_backends_doc;
pub mod auth_flows_doc;
pub mod auth_hmac_doc;
pub mod cache_doc;
pub mod docs_compile_cookbook;
pub mod docs_compile_orm;
pub mod email_doc;
pub mod files_doc;
pub mod html_views_create_doc;
pub mod html_views_errors_doc;
pub mod i18n_doc;
pub mod jobs_doc;
pub mod logging_doc;
pub mod mcp_doc;
pub mod models_doc;
pub mod tenancy_guide_doc;
pub mod testing_doc;
pub mod transactions_doc;
pub mod webhook_stripe_doc;
pub mod websockets_doc;

// The published avatar snippets name `crate::blog`, as in an app crate.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use files_doc::blog;
