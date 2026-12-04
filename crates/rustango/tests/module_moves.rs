//! Guards for the 0.80.0 module regroup.
//!
//! * Every root alias in `src/moved_modules.rs` carries exactly the
//!   `#[cfg]` of the module it points at, so the old path exists under the
//!   same features as the new one, and its features turn on the group's.
//! * The tenancy root's re-exports of moved items stay hidden.
//! * Docs, scaffolder templates, examples, READMEs and macro docs do not
//!   gain new uses of an old root path (ratchet against a baseline).

use std::collections::{BTreeMap, BTreeSet};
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
    let features = cargo_features(&crate_dir().join("Cargo.toml"));
    for m in &table {
        if declaration(&lib, &m.old).is_some() {
            problems.push(format!("{} is still declared in lib.rs", m.old));
        }
        // The alias builds only where the group module exists.
        let group_cfgs = declaration(&lib, &m.group)
            .map(|(c, _)| c)
            .unwrap_or_default();
        if !implies(&m.cfgs, &group_cfgs, &features) {
            problems.push(format!(
                "{} => {}: alias cfg {:?} does not turn on group cfg {:?}",
                m.old,
                m.target(),
                m.cfgs,
                group_cfgs
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// `[features]` of a manifest: each feature's direct feature dependencies.
fn cargo_features(manifest: &Path) -> BTreeMap<String, Vec<String>> {
    let text = std::fs::read_to_string(manifest).expect("Cargo.toml");
    let start = text.find("\n[features]\n").expect("[features]") + "\n[features]\n".len();
    let body = &text[start..];
    let body = &body[..body.find("\n[").unwrap_or(body.len())];
    let mut out = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in body.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let rest = match line.split_once('=') {
            Some((name, rest)) if current.is_none() => {
                current = Some(name.trim().to_owned());
                rest
            }
            _ => line,
        };
        let name = current.clone().expect("a feature line");
        let deps: &mut Vec<String> = out.entry(name).or_default();
        for dep in rest.split(|c| matches!(c, '[' | ']' | ',')) {
            let dep = dep.trim().trim_matches('"');
            // `dep:x` and `x/y` name dependencies, not features of this crate.
            if !dep.is_empty() && !dep.contains(':') && !dep.contains('/') {
                deps.push(dep.to_owned());
            }
        }
        if rest.contains(']') {
            current = None;
        }
    }
    out
}

/// Features `on` turns on, itself included.
fn closure(on: &BTreeSet<String>, features: &BTreeMap<String, Vec<String>>) -> BTreeSet<String> {
    let mut out = on.clone();
    let mut todo: Vec<String> = on.iter().cloned().collect();
    while let Some(f) = todo.pop() {
        for d in features.get(&f).into_iter().flatten() {
            if out.insert(d.clone()) {
                todo.push(d.clone());
            }
        }
    }
    out
}

/// Evaluate a squashed cfg predicate (`feature="x"`, `all(..)`, `any(..)`, `not(..)`).
fn eval(expr: &str, on: &BTreeSet<String>) -> bool {
    fn args(inner: &str) -> Vec<&str> {
        let (mut depth, mut from, mut out) = (0, 0, Vec::new());
        for (i, c) in inner.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(&inner[from..i]);
                    from = i + 1;
                }
                _ => {}
            }
        }
        if from < inner.len() {
            out.push(&inner[from..]);
        }
        out
    }
    let call = |name: &str| {
        expr.strip_prefix(name)
            .and_then(|r| r.strip_prefix('('))
            .and_then(|r| r.strip_suffix(')'))
    };
    if let Some(f) = expr.strip_prefix("feature=") {
        on.contains(f.trim_matches('"'))
    } else if let Some(inner) = call("all") {
        args(inner).iter().all(|a| eval(a, on))
    } else if let Some(inner) = call("any") {
        args(inner).iter().any(|a| eval(a, on))
    } else if let Some(inner) = call("not") {
        !eval(inner, on)
    } else {
        panic!("unknown cfg predicate {expr:?}")
    }
}

/// The predicate inside each `#[cfg(..)]`.
fn predicates(cfgs: &[String]) -> Vec<&str> {
    cfgs.iter()
        .map(|c| {
            c.strip_prefix("#[cfg(")
                .and_then(|r| r.strip_suffix(")]"))
                .unwrap_or_else(|| panic!("not a cfg: {c}"))
        })
        .collect()
}

/// Whether every feature set `alias` admits, with what Cargo turns on,
/// satisfies `group`. Tries each subset of the features `alias` names.
fn implies(alias: &[String], group: &[String], features: &BTreeMap<String, Vec<String>>) -> bool {
    let (alias, group) = (predicates(alias), predicates(group));
    let named: Vec<String> = alias
        .iter()
        .flat_map(|p| p.split("feature=\"").skip(1))
        .filter_map(|r| r.split('"').next())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    (0..1u32 << named.len()).all(|mask| {
        let on: BTreeSet<String> = named
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, f)| f.clone())
            .collect();
        if !alias.iter().all(|p| eval(p, &on)) {
            return true;
        }
        let on = closure(&on, features);
        group.iter().all(|p| eval(p, &on))
    })
}

#[test]
fn group_cfg_implication_follows_cargo_features() {
    let features: BTreeMap<String, Vec<String>> = [
        ("cache-page", vec!["cache", "admin"]),
        ("cache", vec![]),
        ("admin", vec![]),
        ("jobs", vec![]),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.into_iter().map(str::to_owned).collect()))
    .collect();
    let cfg = |s: &str| vec![format!("#[cfg({s})]")];
    let cache = cfg("feature=\"cache\"");
    assert!(implies(&cfg("feature=\"cache-page\""), &cache, &features));
    assert!(implies(
        &cfg("all(feature=\"cache\",feature=\"jobs\")"),
        &cache,
        &features
    ));
    assert!(!implies(&cfg("feature=\"jobs\""), &cache, &features));
    assert!(!implies(
        &cfg("any(feature=\"cache\",feature=\"jobs\")"),
        &cache,
        &features
    ));
    assert!(implies(&cfg("feature=\"jobs\""), &[], &features));
}

/// Top-level `pub use` items in `src` whose path starts with one of
/// `from`, and whether each carries `#[doc(hidden)]`.
fn reexports<'a>(src: &'a str, from: &[&str]) -> Vec<(&'a str, bool)> {
    let mut out = Vec::new();
    let mut rest = src;
    let mut depth = 0i32;
    while let Some(at) = rest.find("pub use ") {
        let head = &rest[..at];
        depth += head.matches('{').count() as i32 - head.matches('}').count() as i32;
        let item = &rest[at..];
        let end = item.find(';').map_or(item.len(), |i| i + 1);
        let stmt = &item[..end];
        depth += stmt.matches('{').count() as i32 - stmt.matches('}').count() as i32;
        let top = depth == 0;
        if top
            && from
                .iter()
                .any(|f| stmt["pub use ".len()..].trim_start().starts_with(f))
        {
            let attrs_start = head.rfind([';', '}', '{']).map_or(0, |i| i + 1);
            let (attrs, _) = split_attrs(&head[attrs_start..]);
            out.push((stmt, attrs.iter().any(|a| a == "#[doc(hidden)]")));
        }
        rest = &item[end..];
    }
    out
}

/// The tenancy root's re-exports of items that moved to `auth` or
/// `core::tenant` are old paths (UPGRADING's table), so they stay hidden.
#[test]
fn moved_tenancy_items_are_hidden_reexports() {
    let text = code(
        &std::fs::read_to_string(crate_dir().join("src/tenancy/mod.rs")).expect("tenancy/mod.rs"),
    );
    let found = reexports(&text, &["crate::auth::", "crate::core::tenant::"]);
    assert!(!found.is_empty(), "no re-exports of moved items found");
    let visible: Vec<&str> = found
        .into_iter()
        .filter(|(_, hidden)| !hidden)
        .map(|(s, _)| s)
        .collect();
    assert!(
        visible.is_empty(),
        "visible old paths in tenancy (add #[doc(hidden)]):\n{}",
        visible.join("\n")
    );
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
