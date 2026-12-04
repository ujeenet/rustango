//! Built-in error pages, rendered from fixed contexts.

use serde_json::json;

#[test]
fn error_templates_match_golden_files() {
    let tera = crate::http::error_pages::layer::builtin_tera();
    let page = json!({
        "theme_mode": "auto", "code": 404, "title": "Not found",
        "message": "No such page", "path": "/missing", "csp_nonce": "NONCE",
        "brand_name": "Acme", "brand_logo_url": "/logo.png", "brand_css": ":root{--x:1}",
    });
    super::check_render("errors", tera, "error.html", page.clone());
    super::check_render("errors", tera, "partial.html", page);
}
