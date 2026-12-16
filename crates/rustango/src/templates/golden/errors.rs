//! Built-in error pages, rendered from fixed contexts.

use serde_json::json;

const CASES: [&str; 2] = ["error.html", "partial.html"];

/// The golden file every case renders to.
#[cfg(all(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(super) fn golden_names() -> Vec<String> {
    CASES
        .into_iter()
        .map(|case| super::golden_name("errors", case))
        .collect()
}

#[test]
fn error_templates_match_golden_files() {
    let tera = crate::http::error_pages::layer::builtin_tera();
    let page = json!({
        "theme_mode": "auto", "code": 404, "title": "Not found",
        "message": "No such page", "path": "/missing", "csp_nonce": "NONCE", "theme_inline": "/* theme */",
        "brand_name": "Acme", "brand_logo_url": "/logo.png", "brand_css": ":root{--x:1}",
    });
    for case in CASES {
        super::check_render("errors", tera, case, page.clone());
    }
}
