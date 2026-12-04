//! Admin templates, rendered from fixed contexts.

use serde_json::{json, Value};

/// Chrome every admin page needs, as the views add it.
fn chrome() -> Value {
    json!({
        "admin_home": "/",
        "admin_title": "Admin",
        "admin_prefix": "/admin",
        "static_url": "/static",
        "csp_nonce": "NONCE",
        "csrf_input": "<input type=\"hidden\" name=\"csrf_token\" value=\"TOKEN\">",
        "sidebar_groups": [{"app": "blog", "models": [{"table": "post", "name": "Post", "active": true}]}],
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
                "error": "Bad credentials", "totp_enabled": true, "totp_step": false,
                "sso_enabled": true,
                "sso_providers": [{"login_url": "/sso/x", "label": "Corp SSO"}],
            })),
        ),
        (
            "index.html",
            with(json!({
                "models": [{"table": "post"}],
                "groups": [{"app": "blog", "models": [{"table": "post", "name": "Post", "field_count": 3}]}],
                "recent_actions": [{"operation": "create", "url": "/admin/post/1", "table": "post", "pk": "1", "occurred_at": "2026-01-02 03:04", "source": "alice"}],
            })),
        ),
        (
            "list.html",
            with(json!({
                "model": model(), "count_skipped": false, "total": 2, "plural": "s",
                "read_only": false, "can_add": true, "trashed": false,
                "has_searchable": true, "q": "hello", "hidden_params": [{"key": "o", "value": "1"}],
                "search_help_text": "Search titles",
                "active_filters": [{"key": "status", "value": "draft"}],
                "actions": [{"name": "delete_selected", "label": "Delete selected"}],
                "actions_on_top": true, "actions_on_bottom": true,
                "columns": [{"label": "Title"}, {"label": "Status"}],
                "rows": [{"pk": "1", "pk_path": "1", "cells": ["First", "draft"]}, {"pk": "2", "pk_path": "2", "cells": ["Second", "live"]}],
                "page": 2, "last_page": 3, "has_next": true, "pager_suffix": "&amp;q=hello",
                "facets": [{"field": "status", "is_fk": false, "values": [{"toggle_url": "?status=draft", "active": true, "display": "draft", "count": 1}], "more_count": 0}],
                "custom_filters": [{"title": "Mine", "clear_url": "?", "values": [{"url": "?mine=1", "active": false, "label": "Yes"}]}],
                "date_hierarchy": {"crumbs": [{"active": false, "label": "2026", "url": "?y=2026"}, {"active": true, "label": "May"}], "buckets": [{"url": "?d=1", "label": "1", "count": 2}]},
                "trash_toggle_url": "?trash=1",
            })),
        ),
        (
            "detail.html",
            with(json!({
                "model": model(), "pk": "1", "pk_path": "1", "read_only": false,
                "cells": [{"label": "Title", "value": "First"}],
                "inline_panels": [{"kind": "tabular", "child_table": "comment", "label": "Comments", "empty": false,
                    "field_labels": ["Body"], "rows": [{"pk": "7", "pk_path": "7", "cells": [{"label": "Body", "value": "Hi"}]}]}],
                "user_roles_panel": {"roles": [{"id": 1, "name": "editor", "description": "Edits"}], "permissions": ["post.change"]},
                "audit_entries": [{"operation": "update", "source": "alice", "occurred_at": "2026-01-02", "changes": "title"}],
            })),
        ),
        (
            "form.html",
            with(json!({
                "model": model(), "title": "Add post", "action": "/admin/post/new", "edit_pk": "1", "edit_pk_path": "1",
                "error": "Fix the errors",
                "fieldsets": [{"title": "Main", "rows": [{"name": "title", "label": "Title", "extra": "", "input": "<input name=\"title\">", "help_text": "A `slug` here"}]}],
                "inline_form_panels": [],
                "prepopulated_active": true, "prepopulated_fields": {"slug": ["title"]},
            })),
        ),
        (
            "delete_refused.html",
            with(json!({"model": model(), "message": "Referenced by 2 comments"})),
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
                "total": 1, "active_filters": [{"key": "table", "value": "post"}], "can_clean_audit": true,
                "entries": [{"operation": "create", "detail_url": "/admin/post/1", "entity_table": "post", "entity_pk": "1", "source": "alice", "occurred_at": "2026-01-02", "changes": "x"}],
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
    ]
}

#[test]
fn admin_templates_match_golden_files() {
    let tera = crate::admin::templates::templates();
    for (name, ctx) in cases() {
        super::check_render("admin", tera, name, ctx);
    }
}
