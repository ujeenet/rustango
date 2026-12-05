//! Backing test for `docs/html-views.md` — the "Filters and template checks"
//! section on Tera 2, and every Tera snippet in the web guides loads with
//! the names `manage check --templates` knows.
//!
//! Run: `cargo test -p rustango --test html_views_templates_doc`

#![cfg(all(feature = "template_views", feature = "manage"))]

use std::collections::HashMap;
use std::sync::Arc;

use rustango::templates::extensions::html_tera;
use rustango::templates::tera::{Context, Tera};
use serde_json::Value;

// The section's example, as published.
fn shout(
    value: &Value,
    _args: &HashMap<String, Value>,
) -> rustango::templates::extensions::Result<Value> {
    Ok(Value::String(value.as_str().unwrap_or("").to_uppercase()))
}
rustango::register_template_filter!("shout", shout);

fn page(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The Tera `check --templates` loads app templates into.
fn check_tera() -> Tera {
    let mut tera = html_tera();
    let translator = Arc::new(rustango::i18n::Translator::new(
        rustango::i18n::Locale::new("en"),
    ));
    rustango::i18n::tera_tags::register(&mut tera, translator);
    rustango::http::static_files::AssetManifest::default().register_tera(&mut tera);
    tera
}

fn loads(src: &str) -> Result<(), String> {
    html_tera()
        .add_raw_template("t", src)
        .map_err(|e| format!("{e:?}"))
}

fn render(src: &str, ctx: &Context) -> String {
    let mut tera = html_tera();
    tera.add_raw_template("t", src).unwrap();
    tera.render("t", ctx).unwrap()
}

/// Each ```html / ```jinja fence holding Tera syntax: `(page:line, body)`.
fn template_fences(name: &str) -> Vec<(String, String)> {
    let text = page(name);
    let mut out = Vec::new();
    let mut lines = text.lines().enumerate();
    while let Some((i, line)) = lines.next() {
        let lang = line.trim_start().strip_prefix("```").unwrap_or("-");
        if !matches!(lang, "html" | "jinja") {
            continue;
        }
        let mut body = String::new();
        for (_, l) in lines.by_ref() {
            if l.trim_start().starts_with("```") {
                break;
            }
            body.push_str(l);
            body.push('\n');
        }
        if body.contains("{{") || body.contains("{%") {
            out.push((format!("{name}:{}", i + 1), body));
        }
    }
    out
}

#[test]
fn every_template_snippet_in_the_web_guides_loads() {
    let pages = [
        "html-views.md",
        "email.md",
        "i18n.md",
        "urls.md",
        "middleware.md",
        "files.md",
        "caching.md",
        "websockets.md",
    ];
    let mut tera = check_tera();
    tera.add_raw_template("base.html", "{% block content %}{% endblock content %}")
        .unwrap();
    let mut seen = 0;
    let mut failed = Vec::new();
    for name in pages {
        for (at, body) in template_fences(name) {
            seen += 1;
            if let Err(e) = tera.add_raw_template(&at, &body) {
                failed.push(format!("{at}: {e:?}"));
            }
        }
    }
    assert!(seen >= 9, "found only {seen} template snippets");
    assert!(
        failed.is_empty(),
        "snippets that do not load:\n{}",
        failed.join("\n")
    );
}

#[test]
fn the_filters_section_matches_tera_2() {
    let doc = page("html-views.md");
    let start = doc
        .find("### Filters and template checks")
        .expect("html-views.md has the Filters section");
    let rest = &doc[start + 3..];
    let section = &rest[..rest.find("\n## ").unwrap_or(rest.len())];

    // The example filter is in every html_tera().
    assert!(section.contains("rustango::register_template_filter!(\"shout\", shout);"));
    assert!(section.contains("-> rustango::templates::extensions::Result<Value>"));
    assert_eq!(render("{{ \"hi\" | shout }}", &Context::new()), "HI");

    // The names it says html_tera() holds.
    for (name, src) in [
        ("`url`", "{{ url(name='x') }}"),
        ("`querystring`", "{{ q | querystring(page=2) }}"),
        ("`localtime`", "{{ t | localtime }}"),
        ("`json_encode`", "{{ d | json_encode }}"),
        ("`filesizeformat`", "{{ n | filesizeformat }}"),
        ("`striptags`", "{{ s | striptags }}"),
        ("`pluralize`", "{{ n | pluralize }}"),
        ("`newlines_to_br`", "{{ s | newlines_to_br }}"),
        ("`default(value=\"\")`", "{{ s | default(value=\"\") }}"),
        ("`truncate(length=20)`", "{{ s | truncate(length=20) }}"),
    ] {
        assert!(section.contains(name), "the section no longer names {name}");
        loads(src).unwrap_or_else(|e| panic!("{name} does not load: {e}"));
    }

    // The Tera 1 built-ins it says are gone.
    for name in ["date", "slice", "urlencode", "slugify", "linebreaksbr"] {
        assert!(
            section.contains(&format!("`{name}`")),
            "section lost `{name}`"
        );
        assert!(
            loads(&format!("{{{{ s | {name} }}}}")).is_err(),
            "`{name}` loads: the section says Tera 2 dropped it"
        );
    }

    // json_encode | safe cannot close a <script>.
    assert!(section.contains("{{ data | json_encode | safe }}"));
    let mut ctx = Context::new();
    ctx.insert("data", "</script><b>&");
    let out = render("<script>{{ data | json_encode | safe }}</script>", &ctx);
    let esc = |hex: &str| format!("{}u00{hex}", '\\');
    let want = format!(
        "<script>\"{}/script{}{}b{}{}\"</script>",
        esc("3C"),
        esc("3E"),
        esc("3C"),
        esc("3E"),
        esc("26")
    );
    assert_eq!(out, want);
}

/// "The Tera context": a SQL `NULL` column renders as documented (Tera 1
/// printed `null`; Tera 2 prints nothing).
#[test]
fn a_null_column_renders_as_documented() {
    let doc = page("html-views.md");
    assert!(doc.contains("SQL `NULL` as `null`, which renders as empty text"));
    let mut ctx = Context::new();
    ctx.insert("post", &serde_json::json!({ "title": null }));
    assert_eq!(render("[{{ post.title }}]", &ctx), "[]");
    assert_eq!(
        render("{% if post.title is none %}none{% endif %}", &ctx),
        "none"
    );
}
