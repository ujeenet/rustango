//! Admin templates, rendered from fixed contexts.

use serde_json::{json, Value};

/// Chrome every admin page needs, as the views add it.
fn chrome() -> Value {
    json!({
        "admin_home": "/",
        "admin_title": "Admin",
        "admin_prefix": "/admin",
        "static_url": "/static",
        "theme_url": "/static/theme.css?v=0",
        "theme_override_url": "/static/theme-override.css?v=0",
        "csp_nonce": "NONCE",
        "csrf_input": "<input type=\"hidden\" name=\"csrf_token\" value=\"TOKEN\">",
        "sidebar_groups": [
            {"app": "blog", "framework": false, "fold_start": false, "models": [{"table": "post", "name": "Post", "active": true}]},
            {"app": "audit", "framework": true, "fold_start": true, "models": [{"table": "rustango_audit_log", "name": "AuditLog", "active": false}]}],
        "sidebar_framework_open": false,
        "active_table": "post",
        "can_view_audit": true,
        "audit_url": "/admin/__audit",
        "session_user": {"username": "alice", "is_superuser": true},
        "change_password_url": "/admin/__change-password",
    })
}

fn with(extra: Value) -> Value {
    let mut base = chrome();
    for (k, v) in extra.as_object().expect("object") {
        base[k] = v.clone();
    }
    base
}

fn model() -> Value {
    json!({"name": "Post", "label": "Post", "label_plural": "Posts", "table": "post"})
}

fn cases() -> Vec<(&'static str, Value)> {
    vec![
        (
            "login.html",
            with(json!({
                "title": "Sign in", "action": "/admin/login", "next": "/admin/",
                "error": "Bad credentials", "username": "ann", "totp_enabled": true, "totp_step": false,
                "sso_enabled": true,
                "sso_providers": [{"login_url": "/sso/x", "label": "Corp SSO"}],
            })),
        ),
        (
            "index.html",
            with(json!({
                "models": [{"table": "post"}],
                "groups": [
                    {"app": "blog", "framework": false, "models": [{"table": "post", "name": "Post", "label": "Posts", "can_add": true, "field_count": 3}]},
                    {"app": "audit", "framework": true, "models": [{"table": "rustango_audit_log", "name": "AuditLog", "label": "Audit logs", "can_add": false, "field_count": 9}]}],
                "docs_url": "https://docs.example/?a=1&b=2",
                "framework_models": 1, "rustango_version": "0.0.0", "backend": "sqlite", "audit_on": true,
                "recent_actions": [{"operation": "create", "url": "/admin/post/1", "table": "post", "pk": "1", "occurred_at": "2026-01-02 03:04", "source": "alice"}],
            })),
        ),
        (
            "list.html",
            with(json!({
                "model": model(), "count_skipped": false, "count_capped": false, "total": 2, "total_label": "2 rows", "plural": "s",
                "read_only": false, "can_add": true, "trashed": false,
                "has_searchable": true, "q": "hello", "hidden_params": [{"key": "o", "value": "1"}],
                "search_help_text": "Search titles",
                "active_filters": [{"key": "status", "value": "draft", "label": "Status", "remove_url": "?q=hello"}],
                "q_remove_url": "?status=draft", "filters_reset_url": "?q=hello", "clear_url": "?sort=-title",
                "first_row": 51, "last_row": 52,
                "pages": [{"n": 1, "url": "?page=1", "current": false}, {"n": 2, "url": "?page=2", "current": true}, {"gap": true}, {"n": 3, "url": "?page=3", "current": false}],
                "actions": [{"name": "delete_selected", "label": "Delete selected"}],
                "actions_on_top": true, "actions_on_bottom": true,
                "sort_options": [{"label": "Title, ascending", "url": "?sort=title", "active": true}, {"label": "Title, descending", "url": "?sort=-title", "active": false}],
                "sort_default_url": "?q=hello",
                "columns": [{"label": "Title", "text": "Title", "num": false, "id": false, "sort": {"dir": "ascending", "url": "?sort=-title", "hint": "Sort descending"}}, {"label": "Views", "text": "Views", "num": true, "id": false, "sort": {"dir": null, "url": "?sort=views", "hint": "Sort ascending"}}, {"label": "Status", "text": "Status", "num": false, "id": false}],
                "rows": [{"pk": "1", "pk_path": "1", "cells": ["First", "3", "draft"]}, {"pk": "2", "pk_path": "2", "cells": ["Second", "4", "live"]}],
                "page": 2, "last_page": 3, "has_next": true, "pager_suffix": "&amp;q=hello", "list_query": "&amp;q=hello",
                "facets": [{"field": "status", "is_fk": false, "counted": true, "more_exact": true, "values": [{"toggle_url": "?status=draft", "active": true, "display": "draft", "count": 1}], "more_count": 0}],
                "custom_filters": [{"title": "Mine", "clear_url": "?", "values": [{"url": "?mine=1", "active": false, "label": "Yes"}]}],
                "date_hierarchy": {"field": "created_at", "title": "Created at", "crumbs": [{"active": false, "label": "2026", "url": "?y=2026"}, {"active": true, "label": "May"}], "buckets": [{"url": "?d=1", "label": "1", "count": 2}]},
                "trash_toggle_url": "?trash=1",
            })),
        ),
        (
            "detail.html",
            with(json!({
                "model": model(), "pk": "1", "pk_path": "1", "read_only": false, "can_delete": true, "delete_question": "Delete this row?", "audit_tracked": true,
                "cells": [{"label": "Title", "value": "First"}],
                "inline_panels": [{"kind": "tabular", "child_table": "comment", "label": "Comments", "empty": false,
                    "field_labels": ["Body"], "rows": [{"pk": "7", "pk_path": "7", "cells": [{"label": "Body", "value": "Hi"}]}]}],
                "user_roles_panel": {"roles": [{"id": 1, "name": "editor", "description": "Edits"}], "permissions": ["post.change"]},
                "audit_entries": [{"operation": "update", "source": "alice", "occurred_at": "2026-01-02", "changes": "{\"title\": {}}",
                    "lines": [{"field": "title", "before": {"text": "First", "note": false}, "after": {"text": "none", "note": true}}], "more_lines": 3}],
            })),
        ),
        (
            "form.html",
            with(json!({
                "model": model(), "title": "Add post", "action": "/admin/post/new", "edit_pk": "1", "edit_pk_path": "1",
                "error": "Fix the errors",
                "can_delete": true, "delete_question": "Delete this row?", "can_add": true, "audit_tracked": true,
                "fieldsets": [{"title": "Main", "rows": [
                    {"name": "title", "label": "Title", "extra": "", "note": "", "optional": false, "span": 4, "input": "<input name=\"title\">", "help_text": "A `slug` here"},
                    {"name": "views", "label": "Views", "extra": "", "note": "", "optional": true, "span": 2, "bool": false, "input": "<input name=\"views\">", "help_text": ""},
                    {"name": "live", "label": "Live", "extra": "", "note": "", "optional": false, "span": 2, "bool": true, "input": "<input type=\"checkbox\" name=\"live\">", "help_text": ""},
                    {"name": "created", "label": "Created", "extra": "", "note": "Read-only", "readonly": true, "span": 2, "input": "<input name=\"created\" readonly>", "help_text": ""}]}],
                "inline_form_panels": [],
                "prepopulated_active": true, "prepopulated_fields": {"slug": ["title"]}, "slug_folds": {"ø": "o"},
            })),
        ),
        (
            "delete_refused.html",
            with(json!({"model": model(), "message": "Referenced by 2 comments"})),
        ),
        (
            "delete_selected.html",
            with(json!({
                "model": model(), "count": 2, "selected": ["1", "2"], "soft": false,
                "list_url": "/admin/post?q=x&page=2", "list_query": "&q=x&page=2",
            })),
        ),
        (
            "change_password.html",
            with(json!({
                "title": "Change password", "action": "/admin/__change-password",
                "success": "Saved", "error": "Too short", "password_min_length": 12,
            })),
        ),
        (
            "audit_log.html",
            with(json!({
                "total": 1, "total_label": "1 audit entry", "count_capped": false, "has_next": false, "active_filters": [{"key": "table", "value": "post"}], "can_clean_audit": true,
                "entries": [{"operation": "create", "detail_url": "/admin/post/1", "entity_table": "post", "entity_pk": "1", "source": "alice", "occurred_at": "2026-01-02", "changes": "x",
                    "lines": [{"field": "title", "before": null, "after": {"text": "First", "note": false}}, {"field": "", "before": null, "after": {"text": "empty", "note": true}}], "more_lines": 0}],
                "last_page": 2, "page": 1, "pager_extras": "&amp;table=post",
            })),
        ),
        (
            "docs.html",
            with(json!({
                "apps": [{"app": "blog", "models": [{"model": "Post", "table": "post",
                    "fields": [{"name": "id", "column": "id", "type": "i64", "pk": true, "unique": true, "nullable": false, "relation": ""}]}]}],
            })),
        ),
        (
            "totp_enroll.html",
            with(json!({
                "title": "Two-factor", "action": "/admin/__totp", "already_enabled": false,
                "secret_base32": "ABCDEF", "otpauth_url": "otpauth://totp/x?secret=ABCDEF",
                "error": "Bad code", "success": "Enabled",
            })),
        ),
        // The other arms of the templates with large conditionals.
        (
            "login.html#totp",
            with(json!({
                "title": "Sign in", "action": "/admin/login", "next": "",
                "totp_enabled": true, "totp_step": true, "sso_enabled": true,
                "sso_providers": [{"login_url": "/sso/x", "label": "Corp SSO"}],
                "brand_favicon_url": "/f.ico",
            })),
        ),
        (
            "list.html#read_only",
            with(json!({
                "model": model(), "count_skipped": false, "count_capped": true, "total": 10000, "total_label": "10,000+ rows", "plural": "s",
                "read_only": true, "can_add": true, "trashed": true,
                "has_searchable": false, "q": "", "active_filters": [],
                "actions": [{"name": "delete_selected", "label": "Delete selected"}],
                "actions_on_top": true, "actions_on_bottom": true,
                "q_remove_url": "?", "filters_reset_url": "?", "clear_url": "?sort=-title", "first_row": 1, "last_row": 2, "pages": [],
                "columns": [{"label": "Title", "text": "Title", "num": false, "id": false}],
                "rows": [{"pk": "1", "pk_path": "1", "cells": ["First"]}, {"pk": "", "pk_path": "", "cells": ["Gone"]}],
                "page": 1, "last_page": 1, "has_next": false, "pager_suffix": "", "list_query": "",
                "facets": [{"field": "author", "is_fk": true, "counted": false, "more_exact": false, "values": [{"toggle_url": "?author=1", "active": false, "display": "alice", "count": null}],
                            "more_count": 4, "show_all_url": "?author__all=1", "clear_url": "?"},
                           {"field": "status", "is_fk": false, "counted": false, "more_exact": true, "values": [{"toggle_url": "?status=live", "active": false, "display": "live", "count": null}],
                            "more_count": 2, "clear_url": "?"}],
                "trash_toggle_url": "?trash=0",
            })),
        ),
        (
            "list.html#empty",
            with(json!({
                "model": model(), "count_skipped": true, "count_capped": false, "total": 0, "total_label": "", "plural": "s",
                "read_only": false, "can_add": false, "trashed": false,
                "has_searchable": false, "q": "", "active_filters": [], "actions": [],
                "q_remove_url": "?", "filters_reset_url": "?", "clear_url": "?sort=-title", "first_row": 0, "last_row": 0, "pages": [],
                "columns": [{"label": "Title", "text": "Title", "num": false, "id": false}], "rows": [],
                "page": 2, "last_page": 1, "has_next": true, "pager_suffix": "", "list_query": "",
            })),
        ),
        (
            "detail.html#read_only",
            with(json!({
                "model": model(), "pk": "1", "pk_path": "1", "read_only": true,
                "can_view_audit": false,
                "cells": [{"label": "Title", "value": "First"}],
                "inline_panels": [],
                "user_roles_panel": {"roles": [], "permissions": []},
                "audit_entries": [{"action_name": "publish", "operation": "action", "source": "bob", "occurred_at": "2026-01-03", "changes": ""}],
            })),
        ),
        (
            "form.html#inline",
            with(json!({
                "model": model(), "title": "Edit post", "action": "/admin/post/1/edit",
                "fieldsets": [{"title": "", "rows": [{"name": "title", "label": "Title", "extra": "", "input": "<input name=\"title\">", "help_text": ""}]}],
                "inline_form_panels": [
                    {"kind": "tabular", "child_table": "comment", "label": "Comments", "prefix": "comment",
                     "total_forms": 3, "initial_forms": 2, "max_num": 10, "more_rows_filter": "post=1",
                     "field_labels": ["Body"],
                     "rows": [
                        {"pk": "7", "cells": [{"label": "Body", "input_html": "<input name=\"comment-0-body\">"}],
                         "delete_input_html": "<input type=\"checkbox\" name=\"comment-0-DELETE\">", "hidden_pk": "<input type=\"hidden\" name=\"comment-0-id\" value=\"7\">"},
                        {"pk": "8", "error": "This row was deleted meanwhile"},
                        {"pk": "", "cells": [{"label": "Body", "input_html": "<input name=\"comment-2-body\">"}]}]},
                    {"kind": "stacked", "child_table": "tag", "label": "Tags", "prefix": "tag",
                     "total_forms": 2, "initial_forms": 1, "max_num": null,
                     "field_labels": ["Name"],
                     "rows": [
                        {"pk": "3", "cells": [{"label": "Name", "input_html": "<input name=\"tag-0-name\">"}],
                         "delete_input_html": "<input type=\"checkbox\" name=\"tag-0-DELETE\">", "hidden_pk": "<input type=\"hidden\" name=\"tag-0-id\" value=\"3\">"},
                        {"pk": "4", "error": "Gone"},
                        {"pk": "", "cells": [{"label": "Name", "input_html": "<input name=\"tag-1-name\">"}]}]}],
                "prepopulated_active": false,
            })),
        ),
        (
            "totp_enroll.html#enabled",
            with(
                json!({"title": "Two-factor", "action": "/admin/__totp", "already_enabled": true}),
            ),
        ),
        (
            "totp_enroll.html#confirm",
            with(
                json!({"title": "Two-factor", "action": "/admin/__totp", "already_enabled": false}),
            ),
        ),
    ]
}

/// The golden file every case renders to.
#[cfg(all(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(super) fn golden_names() -> Vec<String> {
    cases()
        .into_iter()
        .map(|(case, _)| super::golden_name("admin", case))
        .collect()
}

#[test]
fn admin_templates_match_golden_files() {
    let tera = crate::admin::templates::templates();
    for (case, ctx) in cases() {
        super::check_render("admin", tera, case, ctx);
    }
}
