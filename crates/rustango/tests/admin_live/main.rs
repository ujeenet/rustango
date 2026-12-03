//! `admin_live` test binary: one module per suite file in this directory.
//! `pub`, so a suite's public items stay exempt from dead-code as when
//! each file was its own crate root.

pub mod admin_change_password_ui_live;
pub mod admin_gfk_list_render_live;
pub mod admin_gfk_picker_live;
pub mod admin_inline_datetime_local_live;
pub mod admin_inline_generic_edit_live;
pub mod admin_inline_generic_live;
pub mod admin_inlines_edit_live;
pub mod admin_inlines_live;
pub mod admin_live;
pub mod admin_user_roles_panel_live;
pub mod branding_live;
pub mod template_views_bulk_actions_live;
pub mod viewset_tenant_router_live;
pub mod viewset_typed_form_pg_live;
