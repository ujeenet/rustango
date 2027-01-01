//! Operator-console and tenant-admin templates, rendered from fixed contexts.

use serde_json::{json, Map, Value};

/// `label.<k>` / `help.<k>` maps for the form pages.
fn labelled(keys: &[&str]) -> Value {
    let label: Map<String, Value> = keys
        .iter()
        .map(|k| ((*k).into(), json!(format!("{k} label"))))
        .collect();
    let help: Map<String, Value> = keys
        .iter()
        .map(|k| ((*k).into(), json!(format!("About `{k}`"))))
        .collect();
    json!({"label": label, "help": help})
}

fn merge(mut base: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().expect("object") {
        base[k] = v.clone();
    }
    base
}

/// Chrome the console views add to every page.
fn console() -> Value {
    json!({
        "csp_nonce": "NONCE", "console_prefix": "/op", "theme_url": "/op/__static__/theme.css?v=0", "console_home": "/op/",
        "csrf_input": "<input type=\"hidden\" name=\"csrf_token\" value=\"TOKEN\">",
        "operator_username": "root", "section": "orgs", "nav_db_servers": true,
        "sso_console": true, "totp_console": true,
        "brand_name": "Acme", "brand_tagline": "Ops", "brand_logo_url": "/logo.png",
        "brand_css": ":root{--x:1}",
        "password_min_length": 12,
        "total_pages": 3, "page": 2, "has_prev": true, "has_next": true,
        "page_marks": [{"number": 1}, {"ellipsis": true}, {"number": 2}, {"number": 3}],
        "pager_base": "?p=", "query_suffix": "&q=x", "total": 25, "rows": true,
    })
}

fn console_with(extra: Value) -> Value {
    merge(console(), extra)
}

fn callback() -> Value {
    json!({"pattern": "https://{tenant}.example.com/cb", "example": "https://acme.example.com/cb",
           "example_tenant": "acme", "example_error": "no tenant"})
}

fn sso_form_ctx() -> Value {
    let keys = [
        "slug",
        "label",
        "kind",
        "issuer_url",
        "client_id",
        "client_secret",
        "scopes",
        "sort_order",
        "enabled",
        "allow_email_link",
        "allowed_email_domains",
        "blocked_email_domains",
        "allowed_idp_tenants",
        "allowed_hosted_domains",
        "pages",
        "central_callback",
        "required_claims",
        "sso_only",
        "auto_deactivate_after_days",
        "session_ttl_secs",
        "superuser_session_ttl_secs",
    ];
    let f = json!({"slug": "corp", "label": "Corp", "kind": "oidc", "issuer_url": "https://idp.example.com",
        "client_id": "cid", "scopes": "openid", "sort_order": "1", "enabled": "on",
        "allow_email_link": "on", "allowed_email_domains": "a.com", "blocked_email_domains": "",
        "allowed_idp_tenants": "", "allowed_hosted_domains": "", "pages": "staff", "central_callback": "on", "required_claims": "",
        "sso_only": "on", "auto_deactivate_after_days": "30", "session_ttl_secs": "3600",
        "superuser_session_ttl_secs": "600"});
    merge(
        labelled(&keys),
        json!({"f": f, "kinds": [["oidc", "OpenID Connect"], ["google", "Google"]], "creating": false,
               "slug_mark": "*", "callback": callback()}),
    )
}

fn server_ctx() -> Value {
    let keys = [
        "name",
        "backend",
        "sqlite_dir",
        "host",
        "port",
        "admin_user",
        "admin_password",
        "tls_mode",
        "maintenance_db",
        "active",
    ];
    merge(
        labelled(&keys),
        json!({
            "tls_modes": ["require", "disable"], "backend": "postgres", "is_sqlite": false,
            "prefill": {"name": "main", "host": "db", "port": "5432", "admin_user": "pg", "tls_mode": "require",
                        "maintenance_db": "postgres", "active": true},
        }),
    )
}

fn orgs_new_ctx() -> Value {
    merge(
        console_with(
            json!({"form_token": "t0k", "slug_folds": {"ø": "o"}, "key_warning": "kw", "error": "e", "resume_run": "r1",
    "schema_mode_available": true, "backend": "sqlite", "default_source": "server", "servers": ["main"],
    "derived_url_example": "sqlite://x.db", "first_admin": "mail",
    "prefill": {"slug": "acme", "display_name": "Acme", "storage_mode": "database", "server": "main",
        "database_name": "acme", "host_pattern": "*.x.com", "path_prefix": "/t", "port": "8080",
        "admin_email": "a@x.com", "admin_username": "adm"},
    "tdb_label": {"server_name": "Server", "database_name": "Database"},
    "user_label": {"email": "Email", "username": "Username"}}),
        ),
        labelled(&[
            "slug",
            "display_name",
            "storage_mode",
            "backend_kind",
            "database_url",
            "schema_name",
            "host_pattern",
            "path_prefix",
            "port",
        ]),
    )
}

fn cases() -> Vec<(&'static str, Value)> {
    vec![
        (
            "op_login.html",
            console_with(json!({"theme_mode": "auto", "error": "Bad", "next": "/op/",
                "tenant_apex": "example.com:8080"})),
        ),
        (
            "op_login_totp.html",
            console_with(
                json!({"theme_mode": "auto", "enroll": true, "error": "Bad code",
            "secret_base32": "ABCDEF", "otpauth_url": "otpauth://totp/x?secret=ABCDEF", "next": "/op/"}),
            ),
        ),
        (
            "op_login_totp.html#verify",
            console_with(json!({"theme_mode": "auto", "enroll": false, "next": "/op/"})),
        ),
        (
            "op_welcome.html",
            console_with(json!({"section": "home", "docs_url": "https://docs.example/?a=1&b=2"})),
        ),
        (
            "op_totp.html",
            console_with(
                json!({"section": "totp", "error": "e", "success": "s", "enabled": false,
            "required": false, "secret_base32": "ABCDEF", "otpauth_url": "otpauth://totp/x"}),
            ),
        ),
        (
            "op_totp.html#enabled",
            console_with(json!({"section": "totp", "enabled": true, "required": true})),
        ),
        (
            "op_totp.html#key_missing",
            console_with(json!({"section": "totp", "enabled": false, "key_missing": true})),
        ),
        (
            "op_change_password.html",
            console_with(json!({"section": "change_password", "error": "e", "success": "s"})),
        ),
        (
            "op_audit.html",
            console_with(json!({"section": "audit", "filter_entity_table": "org",
            "filter_entity_pk": "1", "filter_operation": "update",
            "entries": [{"occurred_at": "2026-01-02", "who": "root", "what": "update", "entity_table": "org",
                         "record_query": "?pk=1", "entity_pk": "1", "changes": "name",
                         "lines": [{"field": "name", "before": {"text": "a", "note": false}, "after": {"text": "b", "note": false}}], "more_lines": 0}]})),
        ),
        (
            "op_orgs.html",
            console_with(json!({"error": "e", "notice": "n", "maintenance": ["acme"],
            "bad_orgs": [{"slug": "bad", "column": "host", "value": "x"}],
            "provisioning_enabled": true, "edit_enabled": true,
            "orgs": [{"slug": "acme", "display_name": "Acme", "storage_mode": "database", "host_pattern": "*.x.com",
                      "active": true, "created_at": "2026-01-02"}]})),
        ),
        (
            "op_orgs_edit.html",
            merge(
                console_with(json!({"slug": "acme", "error": "e", "notice": "n",
            "resume_run": "r1", "provisioning_enabled": true,
            "managed": {"server_name": "main", "database_name": "acme_db", "login_name": "acme", "created": true},
            "locked_rows": [{"label": "Slug", "value": "acme"}],
            "editable_rows": [{"name": "display_name", "label": "Name", "input": "<input name=\"display_name\">",
                               "help": "A `name`", "helper": "Shown"}],
            "logo_url": "/l.png", "favicon_url": "/f.ico", "impersonate_enabled": true})),
                json!({}),
            ),
        ),
        (
            "op_org_hosts.html",
            merge(
                console_with(json!({"slug": "acme", "error": "e", "notice": "n",
            "hosts": [{"hostname": "acme.x.com", "is_base": true, "enabled": true},
                      {"hostname": "app.acme.com", "is_base": false, "enabled": false}]})),
                labelled(&["hostname", "enabled"]),
            ),
        ),
        (
            "op_operators.html",
            merge(
                console_with(json!({"section": "operators", "error": "e", "notice": "n",
            "new_password": "pw123", "new_username": "bob", "manage_enabled": true, "totp_reset": true,
            "operators": [{"id": 1, "username": "root", "is_self": true, "active": true, "created_at": "2026-01-02",
                           "password_changed_at": "2026-01-03", "last_active": false},
                          {"id": 2, "username": "bob", "is_self": false, "active": true, "created_at": "2026-01-02",
                           "last_active": true}]})),
                labelled(&["username"]),
            ),
        ),
        (
            "op_sso_shared.html",
            merge(
                console_with(json!({"section": "sso", "error": "e", "notice": "n",
            "edit_enabled": true,
            "providers": [{"id": 1, "slug": "corp", "label": "Corp", "kind": "oidc", "issuer_url": "https://idp",
                           "client_id": "cid", "unreadable": false, "enabled": true, "allow_email_link": true,
                           "sort_order": 1, "callback": callback()}]})),
                sso_form_ctx(),
            ),
        ),
        (
            "op_sso_shared_edit.html",
            merge(
                console_with(json!({"section": "sso", "error": "e", "id": 1})),
                sso_form_ctx(),
            ),
        ),
        (
            "op_db_servers.html",
            merge(
                merge(
                    console_with(json!({"section": "db_servers", "key_warning": "kw",
            "error": "e", "notice": "n",
            "servers": [{"name": "main", "host": "db", "port": 5432, "sqlite_dir": "", "admin_user": "pg",
                         "tls_mode": "require", "has_password": true, "active": true}]})),
                    server_ctx(),
                ),
                json!({}),
            ),
        ),
        (
            "op_db_server_edit.html",
            merge(
                merge(
                    console_with(json!({"section": "db_servers", "key_warning": "kw",
            "error": "e", "notice": "n", "prefill": Value::Null,
            "server": {"name": "main", "backend": "postgres", "has_password": true, "tls_mode": "require"}})),
                    server_ctx(),
                ),
                json!({"prefill": {"host": "db", "port": "5432", "admin_user": "pg",
            "tls_mode": "require", "maintenance_db": "postgres", "active": true, "version": "3"}}),
            ),
        ),
        (
            "op_db_server_edit.html#sqlite",
            merge(
                merge(
                    console_with(json!({"section": "db_servers",
            "server": {"name": "local", "backend": "sqlite", "has_password": false, "tls_mode": ""}})),
                    server_ctx(),
                ),
                json!({"is_sqlite": true, "backend": "sqlite", "prefill": Value::Null}),
            ),
        ),
        ("op_orgs_new.html", orgs_new_ctx()),
        (
            "op_orgs_new.html#schema",
            merge(
                orgs_new_ctx(),
                json!({"key_warning": "", "error": "", "resume_run": "",
            "schema_mode_available": false, "backend": "postgres", "default_source": "url",
            "servers": [], "derived_url_example": "", "first_admin": "",
            "prefill": {"slug": "acme", "storage_mode": "schema", "no_migrate": true}}),
            ),
        ),
        (
            "op_provision_run.html",
            console_with(
                json!({"verb": "Provisioning", "slug": "acme", "run_id": "r1",
            "state": "failed", "terminal": false, "error": "e", "first_admin": "mail",
            "user_label": {"email": "Email", "username": "Username"},
            "handover": {"mailed_to": "a@x.com", "username": "adm", "hours": 24, "valid_for": "24 hours", "link": "https://x/set", "mail_failed": true},
            "events": [{"seq": 1, "step": "create", "status": "ok", "parts": [{"code": true, "text": "CREATE"}, {"code": false, "text": "done"}]}],
            "resume_error": "re", "resume": true}),
            ),
        ),
        (
            "op_provision_run.html#done",
            console_with(
                json!({"verb": "Provisioning", "slug": "acme", "run_id": "r1",
            "state": "done", "terminal": true, "first_admin": "",
            "handover": {"username": "adm", "hours": 24, "valid_for": "24 hours", "link": "https://x/set", "mail_failed": false},
            "events": [{"seq": 1, "step": "create", "status": "info", "parts": [{"code": false, "text": "done"}]}]}),
            ),
        ),
        (
            "op_provision_runs.html",
            console_with(json!({"page": 2, "query_suffix": "",
            "runs": [{"id": "r1", "slug": "acme", "is_migrate": false, "failed": true, "state": "failed",
                      "took": "3s", "storage_mode": "database", "backend_kind": "sqlite", "requested_by": "root",
                      "started_at": "2026-01-02", "error": "boom"}]})),
        ),
    ]
}

/// The tenant-admin pages, on their own Tera.
fn tenant_cases() -> Vec<(&'static str, Value)> {
    let base = json!({
        "theme_mode": "auto", "csp_nonce": "NONCE", "tenant_name": "Acme", "tenant_slug": "acme",
        "brand_name": "Acme", "brand_favicon_url": "/f.ico", "brand_css": ":root{--x:1}",
        "brand_logo_url": "/l.png", "brand_tagline": "Hi", "static_url": "/__static__", "theme_url": "/__static__/theme.css?v=0",
        "csrf_token": "TOKEN", "error": "e", "next": "/", "password_min_length": 12,
    });
    // The second arms: no brand, error or CSRF token.
    let bare = json!({
        "theme_mode": "auto", "csp_nonce": "NONCE", "tenant_name": "Acme", "tenant_slug": "acme",
        "static_url": "/__static__", "theme_url": "/__static__/theme.css?v=0", "next": "/", "password_min_length": 12,
    });
    vec![
        (
            "tenant_login.html",
            merge(
                base.clone(),
                json!({
                    "login_url": "/__login", "sso_notice": "n", "sso_denied_note": "d", "password_form": true,
                    "sso_enabled": true, "sso_providers": [{"login_url": "/sso/x", "label": "Corp"}],
                }),
            ),
        ),
        (
            "tenant_login.html#no_access",
            merge(
                bare.clone(),
                json!({
                    "login_url": "/__login", "password_form": true, "csrf_token": "TOKEN",
                    "error": crate::tenancy::console_access::NO_ACCESS,
                }),
            ),
        ),
        (
            "tenant_login.html#sso_only",
            merge(
                bare.clone(),
                json!({
                    "login_url": "/__login", "password_form": false,
                    "sso_enabled": true, "sso_providers": [{"login_url": "/sso/x", "label": "Corp"}],
                }),
            ),
        ),
        (
            "tenant_change_password.html",
            merge(
                base.clone(),
                json!({
                    "set_password": false, "form_action": "/__change-password", "success": "s", "done": false,
                    "dead": false, "login_url": "/login", "admin_url": "/__admin",
                    "account_totp_url": "/__account/totp",
                }),
            ),
        ),
        (
            "tenant_login_totp.html",
            merge(
                base.clone(),
                json!({"code_url": "/__login/totp", "login_url": "/__login"}),
            ),
        ),
        (
            "tenant_totp.html",
            merge(
                base.clone(),
                json!({
                    "username": "alice", "enabled": false, "secret_base32": "JBSWY3DPEHPK3PXP",
                    "otpauth_url": "otpauth://totp/Acme:alice?secret=JBSWY3DPEHPK3PXP",
                    "account_totp_url": "/__account/totp", "disable_url": "/__account/totp/disable",
                    "admin_url": "/__admin", "success": "s",
                }),
            ),
        ),
        (
            "tenant_totp.html#enabled",
            merge(
                bare.clone(),
                json!({
                    "username": "alice", "enabled": true, "csrf_token": "TOKEN",
                    "account_totp_url": "/__account/totp", "disable_url": "/__account/totp/disable",
                    "admin_url": "/__admin",
                }),
            ),
        ),
        (
            "tenant_change_password.html#set_done",
            merge(
                bare.clone(),
                json!({
                    "set_password": true, "form_action": "/__set-password", "done": true,
                    "login_url": "/login", "admin_url": "/__admin",
                }),
            ),
        ),
        (
            "tenant_login.html#pending",
            merge(
                bare.clone(),
                json!({
                    "login_url": "/__login", "password_form": false,
                    "sso_notice": "Your account is waiting for approval. You can sign in once it is approved.",
                    "sso_enabled": true, "sso_providers": [{"login_url": "/sso/x", "label": "Corp"}],
                }),
            ),
        ),
        (
            "tenant_pending_signups.html",
            merge(
                base.clone(),
                json!({
                    "form_action": "/__admin/__pending-signups", "admin_url": "/__admin", "success": "s",
                    "rows": [{"user_id": 7, "username": "ann", "email": "ann@client.org",
                              "provider": "corp", "roles": "Viewer", "requested_at": "2026-12-15 10:00 UTC"}],
                }),
            ),
        ),
        (
            "tenant_pending_signups.html#empty",
            merge(
                bare.clone(),
                json!({"form_action": "/__admin/__pending-signups", "admin_url": "/__admin", "rows": []}),
            ),
        ),
        (
            "tenant_change_password.html#dead",
            merge(
                bare,
                json!({
                    "set_password": true, "form_action": "/__set-password", "dead": true,
                    "login_url": "/login", "admin_url": "/__admin",
                }),
            ),
        ),
    ]
}

/// The golden file every case renders to.
#[cfg(all(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(super) fn golden_names() -> Vec<String> {
    let op = cases()
        .into_iter()
        .map(|(case, _)| super::golden_name("op", case));
    let tenant = tenant_cases()
        .into_iter()
        .map(|(case, _)| super::golden_name("tenant", case));
    op.chain(tenant).collect()
}

#[test]
fn operator_console_templates_match_golden_files() {
    let tera = crate::tenancy::operator_console::operator_tera();
    for (case, ctx) in cases() {
        super::check_render("op", &tera, case, ctx);
    }
}

#[test]
fn tenant_admin_templates_match_golden_files() {
    let tera = crate::tenancy::admin::tenant_tera();
    for (case, ctx) in tenant_cases() {
        super::check_render("tenant", &tera, case, ctx);
    }
}
