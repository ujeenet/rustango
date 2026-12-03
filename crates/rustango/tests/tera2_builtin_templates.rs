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

fn render(src: &str, ctx: &tera::Context) -> Result<String, String> {
    let mut t = engine();
    rustango::default_filters::register_filters(&mut t);
    t.add_raw_template("p", src).map_err(|e| e.to_string())?;
    t.render("p", ctx).map_err(|e| e.to_string())
}

/// Prints each behaviour so the spike report can quote it.
#[test]
fn tera2_behaviour_probes() {
    let mut ctx = tera::Context::new();
    ctx.insert("obj", &serde_json::json!({"a": 1}));
    ctx.insert("html", "<b>x</b>");
    ctx.insert("n", &2);
    #[derive(serde::Serialize)]
    struct Ordered {
        zeta: i32,
        alpha: i32,
        mid: i32,
    }
    ctx.insert(
        "st",
        &Ordered {
            zeta: 1,
            alpha: 2,
            mid: 3,
        },
    );
    ctx.insert("js", &serde_json::json!({"zeta": 1, "alpha": 2, "mid": 3}));
    let cases = [
        (
            "default on undefined",
            r#"{{ missing | default(value="d") }}"#,
        ),
        (
            "default on undefined attr",
            r#"{{ obj.missing | default(value="d") }}"#,
        ),
        (
            "default on attr of undefined",
            r#"{{ missing.x | default(value="d") }}"#,
        ),
        ("bare undefined", r#"{{ missing }}"#),
        ("bare undefined attr", r#"{{ obj.missing }}"#),
        ("if undefined", r#"{% if missing %}y{% else %}n{% endif %}"#),
        (
            "if undefined attr",
            r#"{% if obj.missing %}y{% else %}n{% endif %}"#,
        ),
        (
            "if attr of undefined",
            r#"{% if missing.x %}y{% else %}n{% endif %}"#,
        ),
        (
            "struct order",
            r#"{% for k, v in st %}{{ k }} {% endfor %}"#,
        ),
        (
            "serde_json obj order",
            r#"{% for k, v in js %}{{ k }} {% endfor %}"#,
        ),
        ("autoescape", r#"{{ html }}"#),
        ("safe last", r#"{{ html | safe }}"#),
        ("safe then upper", r#"{{ html | safe | upper }}"#),
        (
            "safe then adapter filter",
            r#"{{ html | safe | capfirst }}"#,
        ),
        (
            "adapter html filter, no safe",
            r#"{{ "a\nb" | linebreaks }}"#,
        ),
        ("help_html, no safe", r#"{{ "use `<x>`" | help_html }}"#),
        (
            "pluralize ours",
            r#"{{ n | pluralize }}|{{ n | pluralize(suffix="es") }}"#,
        ),
        (
            "pluralize tera2 kwargs",
            r#"{{ n | pluralize(singular="", plural="s") }}"#,
        ),
        ("wordcount ours", r#"{{ "a b  c" | wordcount }}"#),
        ("json_encode", r#"{{ obj | json_encode | safe }}"#),
        ("dot index", r#"{% set a = [1,2] %}{{ a.0 }}"#),
        ("bracket index", r#"{% set a = [1,2] %}{{ a[0] }}"#),
        ("truncate no length", r#"{{ "abcdef" | truncate }}"#),
        ("date filter", r#"{{ "2024-01-01" | date }}"#),
        ("default positional", r#"{{ missing | default("d") }}"#),
    ];
    for (name, src) in cases {
        eprintln!("PROBE {name:32} {src:60} => {:?}", render(src, &ctx));
    }
}

/// Rough cost of the JSON adapter vs a native filter (debug build, ratio only).
#[test]
fn adapter_cost_probe() {
    fn capfirst_json(
        v: &serde_json::Value,
        _: &std::collections::HashMap<String, serde_json::Value>,
    ) -> rustango::template_extensions::Result<serde_json::Value> {
        let s = v.as_str().unwrap_or_default();
        let mut c = s.chars();
        Ok(c.next()
            .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
            .unwrap_or_default()
            .into())
    }
    let mut t = engine();
    t.register_filter(
        "cap_json",
        rustango::template_extensions::adapt_filter(capfirst_json),
    );
    t.register_filter("cap_native", |s: &str, _: tera::Kwargs, _: &tera::State| {
        let mut c = s.chars();
        c.next()
            .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
            .unwrap_or_default()
    });
    for f in ["cap_json", "cap_native"] {
        let src = format!(
            r#"{{% for i in range(end=20000) %}}{{{{ "hello world" | {f} }}}}{{% endfor %}}"#
        );
        t.add_raw_template(f, &src).unwrap();
        let start = std::time::Instant::now();
        t.render(f, &tera::Context::new()).unwrap();
        eprintln!("PROBE cost {f}: {:?} per call", start.elapsed() / 20000);
    }
}
