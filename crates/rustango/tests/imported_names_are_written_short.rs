//! A path used more than once in a file is imported at its top: a full
//! `crate::sql::Pool` on every line is noise. Functions and constants go
//! through their module: `use crate::server::shutdown;`, `shutdown::wait()`.

use std::collections::{BTreeMap, HashMap};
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

/// `path (times)` for each path written out twice or more that a plain import
/// could shorten. A short name the file uses for anything else, feature-only
/// lines, inline modules, macros and strings are skipped.
fn repeated(src: &str) -> Vec<String> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut words: HashMap<&str, usize> = HashMap::new();
    let mut skip_to = None;
    let mut gated = false;
    for line in src.lines() {
        let text = line.trim_start();
        if text.starts_with("//") {
            continue;
        }
        let word = |c: char| !(c.is_alphanumeric() || c == '_');
        for w in text.split(word).filter(|w| !w.is_empty()) {
            *words.entry(w).or_default() += 1;
        }
        if let Some(end) = &skip_to {
            if line == end {
                skip_to = None;
            }
            continue;
        }
        let indent = &line[..line.len() - text.len()];
        if gated || text.starts_with("macro_rules!") || opens_module(text) {
            gated = text.starts_with("#[");
            if !gated && text.ends_with('{') {
                skip_to = Some(format!("{indent}}}"));
            } else if !gated && !text.ends_with([';', ',', '}']) {
                gated = true;
            }
            continue;
        }
        if text.starts_with("#[cfg") {
            gated = true;
            continue;
        }
        if text.starts_with('#') || text.contains('"') || is_use(text) {
            continue;
        }
        for path in paths(text) {
            *seen.entry(path).or_default() += 1;
        }
    }
    seen.into_iter()
        .filter(|(path, n)| {
            let name = path.rsplit("::").next().unwrap_or(path);
            *n > 1 && words.get(name) == Some(n)
        })
        .map(|(path, n)| format!("`{path}` ({n} times)"))
        .collect()
}

fn is_use(text: &str) -> bool {
    text.starts_with("use ") || text.starts_with("pub use ") || text.starts_with("pub(crate) use ")
}

fn opens_module(text: &str) -> bool {
    text.ends_with('{')
        && text.split_once("mod ").is_some_and(|(vis, _)| {
            vis.is_empty() || (vis.starts_with("pub") && vis.ends_with(' '))
        })
}

/// What an import could name in `line`: a type, or the module of a function.
fn paths(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    for root in ["crate::", "std::"] {
        for (at, _) in line.match_indices(root) {
            let before = line[..at].chars().next_back();
            if before.is_some_and(|c| c.is_alphanumeric() || "_:$".contains(c)) {
                continue;
            }
            let end = line[at..]
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                .map_or(line.len(), |n| at + n);
            let parts: Vec<&str> = line[at..end].split("::").collect();
            let is_type =
                |p: &&str| p.starts_with(char::is_uppercase) && p.contains(char::is_lowercase);
            match parts.iter().position(is_type) {
                Some(n) => out.push(parts[..=n].join("::")),
                None if parts.len() > 3 => out.push(parts[..parts.len() - 1].join("::")),
                None => {}
            }
        }
    }
    out
}

/// The old migration engine, which is no longer edited.
const FROZEN: &[&str] = &[
    "src/migrate/chains.rs",
    "src/migrate/ddl.rs",
    "src/migrate/diff.rs",
    "src/migrate/ensure.rs",
    "src/migrate/file.rs",
    "src/migrate/invert.rs",
    "src/migrate/make.rs",
    "src/migrate/places.rs",
    "src/migrate/progress.rs",
    "src/migrate/rebuild.rs",
    "src/migrate/runner.rs",
    "src/migrate/snapshot.rs",
    "src/manage/migrate/makemigrations.rs",
    "src/manage/migrate/migrate.rs",
    "src/manage/migrate/showmigrations.rs",
    "src/tenancy/manage/migrations.rs",
    "src/tenancy/migrate.rs",
];

/// Repeated paths that stay written out: file, path, reason.
const KEPT: &[(&str, &str, &str)] = &[
    (
        "src/admin/runtime.rs",
        "std::collections::BTreeSet",
        "one use is behind `admin-staff`",
    ),
    (
        "src/middleware/access_log.rs",
        "crate::middleware::tracing_layer::TracingLayer",
        "both uses are behind features",
    ),
    (
        "src/migrate/scaffold.rs",
        "std::process::ExitCode",
        "part of a generated file",
    ),
    (
        "src/orm/audit.rs",
        "crate::sql::temp",
        "one use for each backend, behind its feature",
    ),
    (
        "src/templates/views.rs",
        "crate::auth::access::Outcome",
        "its two functions are behind opposite features",
    ),
];

fn is_kept(file: &Path, said: &str) -> bool {
    KEPT.iter()
        .any(|(f, path, _)| file.ends_with(f) && said.starts_with(&format!("`{path}` ")))
}

#[test]
fn a_repeated_path_is_imported_once() {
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
                    .chain(repeated(&src).into_iter().filter(|o| !is_kept(&path, o)))
                    .map(|o| format!("{} {o}", path.display())),
            );
        }
    }
    assert!(seen > 500, "only {seen} files read");
    assert!(
        offenders.is_empty(),
        "import it at the top and use the short name:\n  {}",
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

#[test]
fn the_guard_sees_a_repeated_path() {
    let src = "fn a(p: &crate::sql::Pool) {}\nfn b(p: &crate::sql::Pool) {}\n\
               fn c() { crate::a::waits::go(); }\nfn d() { crate::a::waits::stop(); }\n\
               fn e(o: crate::x::Once) {}\n\
               fn f(e: crate::x::Error) {}\nfn g(e: crate::x::Error, f: std::io::Error) {}\n\
               #[cfg(feature = \"x\")]\nfn h(m: crate::x::Mail) {\n    crate::x::Mail::new();\n}\n";
    assert_eq!(
        repeated(src),
        [
            "`crate::a::waits` (2 times)",
            "`crate::sql::Pool` (2 times)"
        ]
    );
}
