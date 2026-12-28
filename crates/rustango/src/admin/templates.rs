//! Tera template registry, baked into the binary.
//!
//! Every admin template is pulled in with `include_str!`, so the admin
//! needs no files at runtime. The registry is built on first render
//! and held in a `OnceLock`.

use std::sync::OnceLock;

/// The bundled admin templates, by name.
pub(crate) const TEMPLATES: &[(&str, &str)] = &[
    crate::styles::THEME_HEAD,
    crate::styles::THEME_TOKENS,
    (
        "_admin_styles.html",
        include_str!("templates/_admin_styles.html"),
    ),
    (
        "_theme_toggle.html",
        include_str!("templates/_theme_toggle.html"),
    ),
    ("_icons.html", include_str!("templates/_icons.html")),
    ("_auth_base.html", include_str!("templates/_auth_base.html")),
    ("base.html", include_str!("templates/base.html")),
    ("_sidebar.html", include_str!("templates/_sidebar.html")),
    (
        "_model_tile.html",
        include_str!("templates/_model_tile.html"),
    ),
    ("index.html", include_str!("templates/index.html")),
    ("list.html", include_str!("templates/list.html")),
    ("detail.html", include_str!("templates/detail.html")),
    (
        "_inline_panels.html",
        include_str!("templates/_inline_panels.html"),
    ),
    ("form.html", include_str!("templates/form.html")),
    (
        "delete_refused.html",
        include_str!("templates/delete_refused.html"),
    ),
    (
        "delete_selected.html",
        include_str!("templates/delete_selected.html"),
    ),
    ("login.html", include_str!("templates/login.html")),
    ("forbidden.html", include_str!("templates/forbidden.html")),
    (
        "table_missing.html",
        include_str!("templates/table_missing.html"),
    ),
    (
        "change_password.html",
        include_str!("templates/change_password.html"),
    ),
    (
        "_audit_changes.html",
        include_str!("templates/_audit_changes.html"),
    ),
    ("audit_log.html", include_str!("templates/audit_log.html")),
    ("docs.html", include_str!("templates/docs.html")),
    (
        "custom_page.html",
        include_str!("templates/custom_page.html"),
    ),
    ("jobs_list.html", include_str!("templates/jobs_list.html")),
    (
        "jobs_detail.html",
        include_str!("templates/jobs_detail.html"),
    ),
    // Always here: the two pages above include it by name.
    ("jobs_runs.html", include_str!("templates/jobs_runs.html")),
    (
        "totp_enroll.html",
        include_str!("templates/totp_enroll.html"),
    ),
];

/// The bundled templates, built on first use.
pub(crate) fn templates() -> &'static tera::Tera {
    static T: OnceLock<tera::Tera> = OnceLock::new();
    T.get_or_init(|| {
        crate::templates::extensions::builtin_html_tera(TEMPLATES.iter().copied())
            .expect("admin templates compile")
    })
}

/// Render a bundled template with a serializable context.
///
/// # Panics
/// If the template is missing or the context is not an object. Both
/// are bugs the tests catch.
pub(crate) fn render_template(template: &str, ctx: serde_json::Value) -> String {
    let ctx = ctx.as_object().expect("admin context is an object");
    let mut tera_ctx = crate::text::tera_adapter::context_of(ctx);
    // Inline tags carry it so a strict `[security] csp` runs them.
    tera_ctx.insert(
        "csp_nonce",
        &crate::middleware::csp_nonce::current().unwrap_or_default(),
    );
    templates()
        .render(template, &tera_ctx)
        .expect("admin template renders")
}

/// Render with extra chrome variables merged into `ctx` just before
/// the render. Views use it to add the sidebar and chrome data without
/// having to know the keys. An existing key in `ctx` wins.
pub(crate) fn render_with_chrome(
    template: &str,
    mut ctx: serde_json::Value,
    chrome: serde_json::Value,
) -> String {
    if let (Some(map), serde_json::Value::Object(extra)) = (ctx.as_object_mut(), chrome) {
        for (k, v) in extra {
            map.entry(k).or_insert(v);
        }
    }
    render_template(template, ctx)
}
