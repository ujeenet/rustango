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

/// `true` only for `RUSTANGO_BLESS=1`, so a stray `0` or empty value
/// never rewrites the files; refused under CI, where nothing may bless.
fn blessing() -> bool {
    let bless = std::env::var("RUSTANGO_BLESS").is_ok_and(|v| v == "1");
    assert!(
        !(bless && std::env::var_os("CI").is_some()),
        "RUSTANGO_BLESS=1 under CI would pass every golden check"
    );
    bless
}

/// Compare `rendered` with the committed golden file `name`.
pub(crate) fn check(name: &str, rendered: &str) {
    let got = normalize(rendered);
    let path = golden_path(name);
    if blessing() {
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

/// `case` is `name.html`, or `name.html#variant` for another context of
/// the same template; the golden file is `group__name[__variant]`.
fn split_case(case: &str) -> (&str, Option<&str>) {
    match case.split_once('#') {
        Some((template, variant)) => (template, Some(variant)),
        None => (case, None),
    }
}

/// The golden file name for `case` in `group`.
pub(crate) fn golden_name(group: &str, case: &str) -> String {
    let (template, variant) = split_case(case);
    let stem = template.trim_end_matches(".html");
    match variant {
        Some(v) => format!("{group}__{stem}__{v}"),
        None => format!("{group}__{stem}"),
    }
}

/// Render `case`'s template with `ctx` and compare with its golden file.
pub(crate) fn check_render(group: &str, tera: &tera::Tera, case: &str, ctx: serde_json::Value) {
    let template = split_case(case).0;
    let ctx = tera::Context::from_serialize(&ctx).expect("context is an object");
    let out = tera
        .render(template, &ctx)
        .unwrap_or_else(|e| panic!("{case}: {e:?}"));
    check(&golden_name(group, case), &out);
}

/// Every golden file has a case: a removed case leaves no file pinning nothing.
#[cfg(all(feature = "admin", feature = "tenancy", feature = "template_views"))]
#[test]
fn every_golden_file_has_a_case() {
    let names: std::collections::BTreeSet<String> = admin::golden_names()
        .into_iter()
        .chain(tenancy::golden_names())
        .chain(errors::golden_names())
        .collect();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/templates");
    let orphans: Vec<String> = std::fs::read_dir(&dir)
        .expect("golden dir")
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            let stem = name.strip_suffix(".html")?.to_owned();
            (!names.contains(&stem)).then_some(name)
        })
        .collect();
    assert!(
        orphans.is_empty(),
        "golden files no case renders: {orphans:?}"
    );
}

#[cfg(feature = "admin")]
mod admin;

#[cfg(feature = "tenancy")]
mod tenancy;

#[cfg(feature = "template_views")]
mod errors;
