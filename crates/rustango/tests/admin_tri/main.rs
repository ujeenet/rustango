//! `admin_tri` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod admin_audit_scope_tri;
pub mod admin_audit_writes_tri;
pub mod admin_authz_edges_tri;
pub mod admin_create_defaults_tri;
pub mod admin_create_users_tri;
pub mod admin_edit_tri;
pub mod admin_inline_blank_rows_tri;
pub mod admin_list_state_tri;
pub mod admin_row_scope_tri;
pub mod admin_self_deactivate_tri;
pub mod admin_totp_replay_tri;
pub mod admin_write_errors_tri;
pub mod admin_write_targets_tri;
pub mod crud_refusals_tri;
pub mod i18n_admin_editor_tri;
pub mod single_db_admin_tri;
pub mod template_views_fk_targets_tri;
pub mod template_views_object_permissions_tri;
pub mod template_views_typed_binds_tri;
pub mod view_global_scopes_tri;
pub mod viewset_filters_tri;
pub mod viewset_json_values_tri;
pub mod viewset_natural_pk_tri;
pub mod viewset_object_permissions_tri;
pub mod viewset_serializer_patch_tri;
pub mod viewset_superuser_fields_tri;
pub mod viewset_write_allowlist_tri;
