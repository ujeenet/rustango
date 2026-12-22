//! No production function may pass [`CAP`] lines: a giant one cannot be
//! reviewed. The long ones we already have are listed in [`EXEMPT`];
//! split them when a fix touches them, and drop the entry.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

const CAP: usize = 300;

/// `(file under crates/, function, why it is long)`.
const EXEMPT: &[(&str, &str, &str)] = &[
    (
        "rustango-macros/src/model/attrs/container.rs",
        "parse_container_attrs",
        "one arm per container attribute",
    ),
    (
        "rustango-macros/src/model/attrs/field.rs",
        "parse_field_attrs",
        "one arm per field attribute",
    ),
    (
        "rustango-macros/src/model/fields.rs",
        "collect_fields",
        "one pass that fills every field list",
    ),
    (
        "rustango-macros/src/model/fields.rs",
        "process_field",
        "all checks of one field",
    ),
    (
        "rustango-macros/src/model/mod.rs",
        "expand",
        "joins every generated impl",
    ),
    (
        "rustango-macros/src/model/schema.rs",
        "model_impl_tokens",
        "one quoted impl",
    ),
    (
        "rustango-macros/src/serializer.rs",
        "expand_serializer",
        "joins every generated impl",
    ),
    (
        "rustango/src/admin/helpers.rs",
        "render_form_with_inlines_and_picker",
        "builds one form context",
    ),
    (
        "rustango/src/admin/inlines.rs",
        "plan_target",
        "all checks of one inline target",
    ),
    (
        "rustango/src/admin/login_view.rs",
        "login_submit",
        "the login steps, in order",
    ),
    (
        "rustango/src/admin/views.rs",
        "action_submit",
        "one arm per bulk action",
    ),
    (
        "rustango/src/admin/views.rs",
        "table_view",
        "filters, page and context of the list",
    ),
    (
        "rustango/src/admin/views.rs",
        "update_submit",
        "the save steps, in order",
    ),
    (
        "rustango/src/api/viewset/mod.rs",
        "run_list",
        "filters, page and body of the list",
    ),
    (
        "rustango/src/manage/migrate/fixtures.rs",
        "loaddata_cmd",
        "the load steps, in order",
    ),
    (
        "rustango/src/manage/migrate/mod.rs",
        "print_help",
        "help text",
    ),
    (
        "rustango/src/migrate/diff.rs",
        "render_changes_split_inner",
        "one arm per schema change; engine v1 is frozen",
    ),
    (
        "rustango/src/migrate/runner.rs",
        "render_step",
        "one arm per step; engine v1 is frozen",
    ),
    (
        "rustango/src/migrate/v2/invert.rs",
        "invert",
        "one arm per operation",
    ),
    (
        "rustango/src/migrate/v2/make.rs",
        "diff",
        "compares two states, kind by kind",
    ),
    (
        "rustango/src/migrate/v2/render.rs",
        "op_plain",
        "one arm per operation",
    ),
    (
        "rustango/src/migrate/v2/replay.rs",
        "apply",
        "one arm per operation",
    ),
    (
        "rustango/src/server/builder.rs",
        "into_router",
        "stacks the layers, in order",
    ),
    (
        "rustango/src/sql/writers.rs",
        "write_function",
        "one arm per SQL function",
    ),
    (
        "rustango/src/tenancy/admin.rs",
        "handle_request",
        "the steps of one admin request, in order",
    ),
    (
        "rustango/src/tenancy/manage/mod.rs",
        "dispatch_with",
        "one arm per command",
    ),
    (
        "rustango/src/tenancy/manage/mod.rs",
        "write_help",
        "help text",
    ),
];

/// The name in a line that starts a function, if it starts one.
fn fn_name(line: &str) -> Option<&str> {
    let mut rest = line.trim_start();
    loop {
        if let Some(after) = rest.strip_prefix("fn ") {
            let end = after
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(after.len());
            return (end > 0).then(|| &after[..end]);
        }
        let (word, after) = rest.split_once(' ')?;
        let qualifier = matches!(word, "const" | "async" | "unsafe" | "extern" | "default")
            || word.starts_with("pub")
            || (word.starts_with('"') && word.ends_with('"'));
        if !qualifier {
            return None;
        }
        rest = after;
    }
}

/// `(name, lines)` of every function with a body. rustfmt puts the
/// closing `}` in the column where the function starts.
fn functions(src: &str) -> Vec<(&str, usize)> {
    let lines: Vec<&str> = src.lines().collect();
    let mut out = Vec::new();
    for (start, line) in lines.iter().enumerate() {
        let Some(name) = fn_name(line) else { continue };
        let indent = &line[..line.len() - line.trim_start().len()];
        let mut open = false;
        for (at, l) in lines.iter().enumerate().skip(start) {
            let Some(text) = l.strip_prefix(indent) else {
                continue;
            };
            if open {
                if text == "}" {
                    out.push((name, at - start + 1));
                    break;
                }
            } else if !text.starts_with(char::is_whitespace) {
                if text.ends_with('{') {
                    open = true;
                } else if text.ends_with(';') || text.ends_with('}') {
                    break;
                }
            }
        }
    }
    out
}

/// Test tables and fixtures may be as long as they like.
fn is_test_file(path: &str) -> bool {
    path.ends_with("tests.rs") || path.contains("/tests/")
}

#[test]
fn no_function_passes_the_cap() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut seen = 0;
    let mut long = BTreeSet::new();
    let mut offenders = Vec::new();
    for krate in ["rustango", "rustango-macros"] {
        let mut files = Vec::new();
        rust_files(&crates.join(krate).join("src"), &mut files);
        for path in files {
            let rel = path.strip_prefix(&crates).expect("under crates/");
            let rel = rel.to_string_lossy().replace('\\', "/");
            if is_test_file(&rel) {
                continue;
            }
            let src = fs::read_to_string(&path).expect("readable source");
            for (name, lines) in functions(&src) {
                seen += 1;
                if lines <= CAP {
                    continue;
                }
                long.insert((rel.clone(), name.to_owned()));
                if !EXEMPT.iter().any(|(f, n, _)| *f == rel && *n == name) {
                    offenders.push(format!("{rel}: `{name}` has {lines} lines"));
                }
            }
        }
    }
    assert!(seen > 5_000, "saw only {seen} functions");
    assert!(
        offenders.is_empty(),
        "over {CAP} lines; split the function into named steps:\n  {}",
        offenders.join("\n  ")
    );
    let stale: Vec<_> = EXEMPT
        .iter()
        .filter(|(f, n, _)| !long.contains(&((*f).to_owned(), (*n).to_owned())))
        .map(|(f, n, _)| format!("{f}: `{n}`"))
        .collect();
    assert!(
        stale.is_empty(),
        "no longer over {CAP} lines; remove from EXEMPT:\n  {}",
        stale.join("\n  ")
    );
}

#[test]
fn the_scanner_measures_bodies() {
    let src = "\
trait T {
    fn decl(&self);
    fn wrapped(
        &self,
    ) -> u8;
    pub(crate) async fn body(
        &self,
    ) {
        if x {
        }
    }
}
fn one() {}
pub const unsafe extern \"C\" fn two() {
}
// fn comment() {
let fn_name = 1;
";
    assert_eq!(functions(src), [("body", 6), ("two", 2)]);
}
