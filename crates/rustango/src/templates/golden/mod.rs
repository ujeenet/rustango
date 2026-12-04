//! Golden HTML for every built-in template that renders from a small
//! fixed context. Bless with `RUSTANGO_BLESS=1`. `&#x2F;` is compared as
//! `/` so the files survive the Tera 2 switch, which stops escaping `/`.

use std::path::PathBuf;

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/templates")
        .join(format!("{name}.html"))
}

fn normalize(html: &str) -> String {
    html.replace("&#x2F;", "/")
}

/// Compare `rendered` with the committed golden file `name`.
pub(crate) fn check(name: &str, rendered: &str) {
    let got = normalize(rendered);
    let path = golden_path(name);
    if std::env::var_os("RUSTANGO_BLESS").is_some() {
        std::fs::write(&path, &got).expect("write golden file");
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "no golden file {}; run with RUSTANGO_BLESS=1 to create it",
            path.display()
        )
    });
    assert!(
        normalize(&want) == got,
        "template output changed for `{name}`; review the diff of {} after RUSTANGO_BLESS=1",
        path.display()
    );
}

/// Render `template` with `ctx` and compare with its golden file.
pub(crate) fn check_render(group: &str, tera: &tera::Tera, template: &str, ctx: serde_json::Value) {
    let ctx = tera::Context::from_value(ctx).expect("context is an object");
    let out = tera
        .render(template, &ctx)
        .unwrap_or_else(|e| panic!("{template}: {e:?}"));
    check(
        &format!("{group}__{}", template.trim_end_matches(".html")),
        &out,
    );
}

#[cfg(feature = "admin")]
mod admin;

#[cfg(feature = "tenancy")]
mod tenancy;

#[cfg(feature = "template_views")]
mod errors;
