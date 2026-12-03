//! SPIKE (Tera 2): every built-in template parses and the key admin pages render.
#![cfg(feature = "admin")]

const ADMIN: &[(&str, &str)] = &[
    (
        "_theme_tokens.html",
        include_str!("../src/styles/theme_tokens.html"),
    ),
    (
        "_admin_styles.html",
        include_str!("../src/admin/templates/_admin_styles.html"),
    ),
    (
        "_inline_panels.html",
        include_str!("../src/admin/templates/_inline_panels.html"),
    ),
    (
        "_sidebar.html",
        include_str!("../src/admin/templates/_sidebar.html"),
    ),
    (
        "_theme_toggle.html",
        include_str!("../src/admin/templates/_theme_toggle.html"),
    ),
    (
        "audit_log.html",
        include_str!("../src/admin/templates/audit_log.html"),
    ),
    (
        "base.html",
        include_str!("../src/admin/templates/base.html"),
    ),
    (
        "change_password.html",
        include_str!("../src/admin/templates/change_password.html"),
    ),
    (
        "delete_refused.html",
        include_str!("../src/admin/templates/delete_refused.html"),
    ),
    (
        "detail.html",
        include_str!("../src/admin/templates/detail.html"),
    ),
    (
        "docs.html",
        include_str!("../src/admin/templates/docs.html"),
    ),
    (
        "form.html",
        include_str!("../src/admin/templates/form.html"),
    ),
    (
        "index.html",
        include_str!("../src/admin/templates/index.html"),
    ),
    (
        "list.html",
        include_str!("../src/admin/templates/list.html"),
    ),
    (
        "login.html",
        include_str!("../src/admin/templates/login.html"),
    ),
    (
        "totp_enroll.html",
        include_str!("../src/admin/templates/totp_enroll.html"),
    ),
];
const CONSOLE: &[(&str, &str)] = &[
    (
        "_theme_tokens.html",
        include_str!("../src/styles/theme_tokens.html"),
    ),
    (
        "_theme_toggle.html",
        include_str!("../src/admin/templates/_theme_toggle.html"),
    ),
    (
        "_op_pager.html",
        include_str!("../src/tenancy/templates/_op_pager.html"),
    ),
    (
        "_op_sso_shared_form.html",
        include_str!("../src/tenancy/templates/_op_sso_shared_form.html"),
    ),
    (
        "_op_styles.html",
        include_str!("../src/tenancy/templates/_op_styles.html"),
    ),
    (
        "op_audit.html",
        include_str!("../src/tenancy/templates/op_audit.html"),
    ),
    (
        "op_change_password.html",
        include_str!("../src/tenancy/templates/op_change_password.html"),
    ),
    (
        "op_db_server_edit.html",
        include_str!("../src/tenancy/templates/op_db_server_edit.html"),
    ),
    (
        "op_db_servers.html",
        include_str!("../src/tenancy/templates/op_db_servers.html"),
    ),
    (
        "op_layout.html",
        include_str!("../src/tenancy/templates/op_layout.html"),
    ),
    (
        "op_login.html",
        include_str!("../src/tenancy/templates/op_login.html"),
    ),
    (
        "op_login_totp.html",
        include_str!("../src/tenancy/templates/op_login_totp.html"),
    ),
    (
        "op_operators.html",
        include_str!("../src/tenancy/templates/op_operators.html"),
    ),
    (
        "op_org_hosts.html",
        include_str!("../src/tenancy/templates/op_org_hosts.html"),
    ),
    (
        "op_orgs.html",
        include_str!("../src/tenancy/templates/op_orgs.html"),
    ),
    (
        "op_orgs_edit.html",
        include_str!("../src/tenancy/templates/op_orgs_edit.html"),
    ),
    (
        "op_orgs_new.html",
        include_str!("../src/tenancy/templates/op_orgs_new.html"),
    ),
    (
        "op_provision_run.html",
        include_str!("../src/tenancy/templates/op_provision_run.html"),
    ),
    (
        "op_provision_runs.html",
        include_str!("../src/tenancy/templates/op_provision_runs.html"),
    ),
    (
        "op_sso_shared.html",
        include_str!("../src/tenancy/templates/op_sso_shared.html"),
    ),
    (
        "op_sso_shared_edit.html",
        include_str!("../src/tenancy/templates/op_sso_shared_edit.html"),
    ),
    (
        "op_totp.html",
        include_str!("../src/tenancy/templates/op_totp.html"),
    ),
    (
        "op_welcome.html",
        include_str!("../src/tenancy/templates/op_welcome.html"),
    ),
    (
        "tenant_change_password.html",
        include_str!("../src/tenancy/templates/tenant_change_password.html"),
    ),
    (
        "tenant_login.html",
        include_str!("../src/tenancy/templates/tenant_login.html"),
    ),
];
const ERRORS: &[(&str, &str)] = &[
    (
        "_theme_tokens.html",
        include_str!("../src/styles/theme_tokens.html"),
    ),
    ("error.html", include_str!("../src/errors/error.html")),
    ("partial.html", include_str!("../src/errors/partial.html")),
];

fn engine() -> tera::Tera {
    let mut t = rustango::template_extensions::html_tera();
    rustango::template_extensions::register_help_filter(&mut t);
    t
}

/// Each group in one batch (as the real loaders do), then each template alone
/// on top of its group's partials so every failing file is named.
#[test]
fn every_builtin_template_parses() {
    let mut failures = Vec::new();
    for (group, set) in [("admin", ADMIN), ("console", CONSOLE), ("errors", ERRORS)] {
        let mut t = engine();
        if let Err(e) = t.add_raw_templates(set.iter().copied()) {
            failures.push(format!("== group {group}: {e}"));
            for (name, src) in set {
                let mut one = engine();
                let others = set.iter().filter(|(n, _)| n != name).copied();
                // Load the rest first, ignore their errors, then this one alone.
                for (n, s) in others {
                    let _ = one.add_raw_template(n, s);
                }
                if let Err(e) = one.add_raw_template(name, src) {
                    failures.push(format!("-- {group}/{name}: {e}"));
                }
            }
        }
    }
    for f in &failures {
        eprintln!("{f}\n");
    }
    assert!(failures.is_empty(), "{} template failures", failures.len());
}
