//! Guards for the 0.80.0 module regroup.
//!
//! * Every root alias in `src/moved_modules.rs` carries exactly the
//!   `#[cfg]` of the module it points at, so the old path exists under the
//!   same features as the new one.
//! * Docs, scaffolder templates, examples, READMEs and macro docs do not
//!   gain new uses of an old root path (ratchet against a baseline).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[path = "support/module_moves.rs"]
mod module_moves;
use module_moves::{moves, split_attrs};

const BASELINE: &str = "tests/fixtures/old_module_paths_baseline.txt";

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// `src` with `//` comments blanked.
fn code(src: &str) -> String {
    src.lines()
        .map(|l| l.find("//").map_or(l, |i| &l[..i]))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Attributes and visibility of the top-level `mod name;` in `src`.
fn declaration(src: &str, name: &str) -> Option<(Vec<String>, String)> {
    let src = code(src);
    let b = src.as_bytes();
    let needle = format!("mod {name}");
    let mut from = 0;
    while let Some(off) = src[from..].find(&needle) {
        let at = from + off;
        from = at + needle.len();
        let before_ok = at == 0 || !(b[at - 1].is_ascii_alphanumeric() || b[at - 1] == b'_');
        let after = src[from..].trim_start();
        if !before_ok || !after.starts_with(';') {
            continue;
        }
        let item_start = src[..at].rfind([';', '}', '{']).map_or(0, |i| i + 1);
        let (attrs, vis) = split_attrs(&src[item_start..at]);
        let cfgs = attrs
            .into_iter()
            .filter(|a| a.starts_with("#[cfg("))
            .collect();
        return Some((cfgs, vis.trim().to_owned()));
    }
    None
}

#[test]
fn every_alias_has_its_targets_cfg() {
    let src = crate_dir().join("src");
    let table = moves(&src);
    assert!(!table.is_empty(), "src/moved_modules.rs lists no moves");
    let mut problems = Vec::new();
    let mut seen = BTreeMap::new();
    for m in &table {
        if let Some(prev) = seen.insert(m.old.clone(), m.target()) {
            problems.push(format!(
                "{} is listed twice ({prev}, {})",
                m.old,
                m.target()
            ));
        }
        let group_mod = src.join(&m.group).join("mod.rs");
        let text = std::fs::read_to_string(&group_mod)
            .unwrap_or_else(|_| panic!("{} is missing", group_mod.display()));
        match declaration(&text, &m.new) {
            None => problems.push(format!(
                "{} => {}: no `mod {};` in src/{}/mod.rs",
                m.old,
                m.target(),
                m.new,
                m.group
            )),
            Some((cfgs, vis)) => {
                if vis != "pub" {
                    problems.push(format!(
                        "{}: target is `{vis} mod`, not `pub mod`",
                        m.target()
                    ));
                }
                if cfgs != m.cfgs {
                    problems.push(format!(
                        "{} => {}: alias cfg {:?} != target cfg {:?}",
                        m.old,
                        m.target(),
                        m.cfgs,
                        cfgs
                    ));
                }
            }
        }
    }
    let lib = code(&std::fs::read_to_string(src.join("lib.rs")).expect("lib.rs"));
    for m in &table {
        if declaration(&lib, &m.old).is_some() {
            problems.push(format!("{} is still declared in lib.rs", m.old));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn declaration_reads_cfg_and_visibility() {
    let src = "/// doc\n#[cfg(any(feature = \"a\",\n  feature = \"b\"))]\npub mod x;\n\
               pub(crate) mod y;\nfn f() {}\n#[cfg(feature = \"c\")]\nmod z;\n";
    assert_eq!(
        declaration(src, "x"),
        Some((
            vec!["#[cfg(any(feature=\"a\",feature=\"b\"))]".to_owned()],
            "pub".to_owned()
        ))
    );
    assert_eq!(
        declaration(src, "y"),
        Some((vec![], "pub(crate)".to_owned()))
    );
    assert_eq!(
        declaration(src, "z"),
        Some((vec!["#[cfg(feature=\"c\")]".to_owned()], String::new()))
    );
    assert_eq!(declaration(src, "w"), None);
}

/// Files the ratchet reads, relative to the repo root.
fn ratchet_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name();
            let name = name.to_string_lossy();
            if p.is_dir() {
                if !matches!(
                    name.as_ref(),
                    "target" | "node_modules" | ".git" | "snapshots"
                ) {
                    walk(&p, out);
                }
            } else if p.extension().is_some_and(|x| {
                ["rs", "md", "toml", "html", "tera"].contains(&&*x.to_string_lossy())
            }) {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    for dir in [
        "docs",
        "crates/cargo-rustango/src",
        "crates/rustango/examples",
        "examples",
        "crates/rustango-macros/src",
    ] {
        walk(&root.join(dir), &mut out);
    }
    for readme in [
        "README.md",
        "crates/rustango/README.md",
        "crates/cargo-rustango/README.md",
        "crates/rustango-macros/README.md",
    ] {
        out.push(root.join(readme));
    }
    out.sort();
    out.dedup();
    out
}

/// Uses of `rustango::<old>` in `text`, plain or as a `use rustango::{..}`
/// head. A path right after `"`, `=` or `,` is a tracing target or a
/// `RUST_LOG` directive, which keep the old spelling.
fn old_uses(text: &str, olds: &[&str]) -> usize {
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let b = text.as_bytes();
    let is_old_at = |i: usize| {
        olds.iter().any(|o| {
            b[i..].starts_with(o.as_bytes()) && !b.get(i + o.len()).copied().is_some_and(ident)
        })
    };
    let mut n = 0;
    let mut from = 0;
    while let Some(off) = text[from..].find("rustango") {
        let at = from + off;
        from = at + "rustango".len();
        if at > 0 && (ident(b[at - 1]) || matches!(b[at - 1], b'"' | b'=' | b',')) {
            continue;
        }
        let mut k = from;
        while k < b.len() && b[k].is_ascii_whitespace() {
            k += 1;
        }
        if !b[k..].starts_with(b"::") {
            continue;
        }
        k += 2;
        while k < b.len() && b[k].is_ascii_whitespace() {
            k += 1;
        }
        if k < b.len() && b[k] == b'{' {
            // Heads of the group at depth 1.
            let mut depth = 0;
            let mut head = true;
            while k < b.len() {
                match b[k] {
                    b'{' => {
                        depth += 1;
                        head = depth == 1;
                    }
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    b',' if depth == 1 => head = true,
                    c if c.is_ascii_whitespace() => {}
                    _ if depth == 1 && head => {
                        if is_old_at(k) {
                            n += 1;
                        }
                        head = false;
                    }
                    _ => {}
                }
                k += 1;
            }
        } else if k < b.len() && is_old_at(k) {
            n += 1;
        }
    }
    n
}

#[test]
fn old_uses_counts_paths_and_use_groups() {
    let olds = ["cors", "test_db"];
    assert_eq!(old_uses("use rustango::cors::CorsLayer;", &olds), 1);
    assert_eq!(
        old_uses("rustango :: cors::x(); ::rustango::test_db::y", &olds),
        2
    );
    assert_eq!(
        old_uses(
            "use rustango::{\n  sql::Pool,\n  cors::{A, B},\n  test_db,\n};",
            &olds
        ),
        2
    );
    assert_eq!(old_uses("use rustango::{sql::{cors}};", &olds), 0);
    assert_eq!(
        old_uses("rustango::cors_x::y; my_rustango::cors::z", &olds),
        0
    );
    assert_eq!(
        old_uses(
            "target: \"rustango::cors\"; RUST_LOG=rustango::cors=debug,rustango::cors",
            &olds
        ),
        0
    );
}

#[test]
fn docs_and_templates_gain_no_old_module_paths() {
    let dir = crate_dir();
    let root = dir.join("../..").canonicalize().expect("repo root");
    let table = moves(&dir.join("src"));
    let olds: Vec<&str> = table.iter().map(|m| m.old.as_str()).collect();

    let mut counts = BTreeMap::new();
    for f in ratchet_files(&root) {
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        let n = old_uses(&text, &olds);
        if n > 0 {
            let rel = f.strip_prefix(&root).expect("under root");
            counts.insert(rel.to_string_lossy().replace('\\', "/"), n);
        }
    }

    let baseline_text = std::fs::read_to_string(dir.join(BASELINE)).expect("baseline");
    let mut baseline = BTreeMap::new();
    for l in baseline_text.lines() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (path, n) = l.rsplit_once(' ').expect("`path count`");
        baseline.insert(path.to_owned(), n.parse::<usize>().expect("count"));
    }

    let mut gained = Vec::new();
    for (path, n) in &counts {
        let allowed = baseline.get(path).copied().unwrap_or(0);
        if *n > allowed {
            gained.push(format!("{path}: {n} (baseline {allowed})"));
        }
    }
    let mut shrunk = Vec::new();
    for (path, allowed) in &baseline {
        let n = counts.get(path).copied().unwrap_or(0);
        if n < *allowed {
            shrunk.push(format!("{path} {n}"));
        }
    }
    assert!(
        gained.is_empty(),
        "old root module paths gained (write the new `rustango::<group>::x` path; \
         see src/moved_modules.rs):\n  {}",
        gained.join("\n  ")
    );
    assert!(
        shrunk.is_empty(),
        "{BASELINE} is above the real count — lower it to:\n  {}",
        shrunk.join("\n  ")
    );
}
