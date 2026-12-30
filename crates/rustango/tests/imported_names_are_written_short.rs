//! A type the file imports at its top is written by its short name: a full
//! `crate::sql::Pool` beside `use crate::sql::Pool` is noise.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

/// `name -> path` of the types imported at column 0 with no `#[cfg]`:
/// a gated import is missing in some builds, so the full path may be needed.
fn imports(src: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut lines = src.lines();
    let mut gated = false;
    while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix("use ") else {
            gated = line.starts_with("#[cfg(");
            continue;
        };
        let mut tree = rest.to_owned();
        while !tree.trim_end().ends_with(';') {
            let Some(next) = lines.next() else { break };
            tree.push_str(next.trim());
        }
        if !gated {
            leaves("", tree.trim_end().trim_end_matches(';'), &mut out);
        }
        gated = false;
    }
    out
}

/// Every plain `Type` leaf of a `use` tree; `as` names are left out.
fn leaves(prefix: &str, tree: &str, out: &mut HashMap<String, String>) {
    let tree = tree.trim();
    if let Some((head, group)) = tree.split_once('{') {
        let prefix = format!("{prefix}{}", head.trim());
        let group = group.strip_suffix('}').unwrap_or(group);
        let (mut depth, mut from) = (0, 0);
        for (at, c) in group.char_indices().chain([(group.len(), ',')]) {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                ',' if depth == 0 => {
                    leaves(&prefix, &group[from..at], out);
                    from = (at + 1).min(group.len());
                }
                _ => {}
            }
        }
        return;
    }
    let name = tree.rsplit("::").next().unwrap_or(tree);
    if name.starts_with(char::is_uppercase) && !name.contains(' ') {
        out.insert(name.to_owned(), format!("{prefix}{tree}"));
    }
}

/// `line N: path` for each written-out path the file already imports. Reads
/// up to the first inline test module; comments, attributes, strings, macros
/// and inline modules are skipped: the last two may not see the file's imports.
fn written_out(src: &str) -> Vec<String> {
    let known = imports(src);
    let mut out = Vec::new();
    let mut module_end = None;
    for (at, line) in src.lines().enumerate() {
        if module_end.is_some() {
            if module_end.as_deref() == Some(line) {
                module_end = None;
            }
            continue;
        }
        if line.starts_with("#[cfg(test)]") || line.starts_with("#[cfg(all(test") {
            break;
        }
        let text = line.trim_start();
        let item = text
            .split_once("mod ")
            .filter(|(vis, _)| vis.is_empty() || (vis.starts_with("pub") && vis.ends_with(' ')));
        if (item.is_some() || text.starts_with("macro_rules!")) && text.ends_with('{') {
            module_end = Some(format!("{}}}", &line[..line.len() - text.len()]));
            continue;
        }
        if text.starts_with("//")
            || text.starts_with("#[")
            || text.starts_with("use ")
            || text.contains('"')
        {
            continue;
        }
        for (name, path) in &known {
            if !path.contains("::") {
                continue;
            }
            let hit = text.match_indices(path.as_str()).any(|(i, _)| {
                let word = |c: char| c.is_alphanumeric() || c == '_' || c == ':' || c == '$';
                let before = text[..i].chars().next_back();
                let after = text[i + path.len()..].chars().next();
                !before.is_some_and(word) && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
            });
            if hit {
                out.push(format!("line {}: `{path}` is imported as `{name}`", at + 1));
            }
        }
    }
    out
}

/// The old migration engine, which is no longer edited.
const FROZEN: &[&str] = &[
    "src/migrate/places.rs",
    "src/migrate/runner.rs",
    "src/tenancy/migrate.rs",
];

#[test]
fn an_imported_type_is_written_short() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut offenders = Vec::new();
    let mut seen = 0;
    for krate in [
        "rustango",
        "rustango-dynmodels",
        "rustango-schedules",
        "rustango-telemetry",
    ] {
        let mut files = Vec::new();
        rust_files(&crates.join(krate).join("src"), &mut files);
        files.retain(|p| !FROZEN.iter().any(|f| p.ends_with(f)));
        for path in files {
            let src = fs::read_to_string(&path).expect("readable source");
            seen += 1;
            offenders.extend(
                written_out(&src)
                    .into_iter()
                    .map(|o| format!("{} {o}", path.display())),
            );
        }
    }
    assert!(seen > 500, "only {seen} files read");
    assert!(
        offenders.is_empty(),
        "use the short name:\n  {}",
        offenders.join("\n  ")
    );
}

#[test]
fn the_guard_sees_a_written_out_import() {
    let src = "use crate::sql::{Pool, sub::{Auto}, Row as _};\n\
               #[cfg(feature = \"x\")]\nuse crate::sql::Gated;\n\
               fn a(p: &crate::sql::Pool) {}\nfn b(p: &crate::sql::PoolTx, g: crate::sql::Gated) {}\n\
               pub(crate) mod inner {\n    fn d(p: &crate::sql::Pool) {}\n}\n\
               // crate::sql::Pool\nfn c(p: crate::sql::sub::Auto<i64>) {}\n";
    let said = written_out(src);
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(
        said[0].starts_with("line 4: `crate::sql::Pool`"),
        "{said:?}"
    );
    assert!(
        said[1].starts_with("line 10: `crate::sql::sub::Auto`"),
        "{said:?}"
    );
}
