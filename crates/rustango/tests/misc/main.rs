//! `misc` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod app_label_inference;
pub mod cache_backends;
pub mod cache_page;
pub mod cache_page_tenant;
pub mod debug_redaction;
pub mod email_attachments;
pub mod email_bad_header;
pub mod email_self_send;
pub mod email_send_helpers;
pub mod file_backed_sessions;
pub mod file_cache_backend;
pub mod file_cache_scoped_clear;
pub mod file_email_backend;
pub mod files_doc_media;
pub mod framework_writers_bind_their_timestamps;
pub mod locale_middleware;
pub mod logging_first_installer_wins;
pub mod mail_admins_managers;
pub mod mcp_instructions;
pub mod mcp_oauth;
pub mod mcp_raw_key;
pub mod mcp_settings_wiring;
pub mod mcp_slice1;
pub mod mcp_slice2;
pub mod mcp_slice3;
pub mod mcp_slice4;
pub mod mcp_slice5;
pub mod mcp_slice_progress;
pub mod mcp_slice_utilities;
pub mod media_perms_default_policy;
pub mod media_router_requires_authorization;
pub mod media_soft_delete_consistency;
pub mod rate_limit_bucket_store_is_bounded;
pub mod setting_changed_signal;
pub mod settings_security_audit;
pub mod settings_security_runtime_wiring;
pub mod signals;
pub mod signals_observer_quiet;
pub mod slack_notification;
