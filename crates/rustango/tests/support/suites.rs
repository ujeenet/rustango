//! Test binaries and their suites. Each `tests/<binary>/main.rs` declares one
//! `pub mod <suite>;` per file beside it, and CI selects suites by binary + filter.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// One suite: a file `tests/<binary>/<name>.rs`, compiled as module `<name>`.
pub struct Suite {
    pub binary: String,
    pub name: String,
    pub path: PathBuf,
}

/// Every suite of every test binary under `tests`, sorted by name.
pub fn all(tests: &Path) -> Vec<Suite> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(tests)
        .expect("tests/ is readable")
        .flatten()
    {
        let dir = entry.path();
        let Ok(main) = std::fs::read_to_string(dir.join("main.rs")) else {
            continue;
        };
        let binary = dir.file_name().unwrap().to_string_lossy().into_owned();
        for name in main.lines().filter_map(|l| {
            l.trim()
                .trim_start_matches("pub ")
                .strip_prefix("mod ")
                .and_then(|r| r.strip_suffix(';'))
        }) {
            out.push(Suite {
                binary: binary.clone(),
                name: name.to_owned(),
                path: dir.join(format!("{name}.rs")),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Binary name → the suites it holds.
pub type Binaries = BTreeMap<String, BTreeSet<String>>;

pub fn binaries(tests: &Path) -> Binaries {
    let mut out = Binaries::new();
    for s in all(tests) {
        out.entry(s.binary).or_default().insert(s.name);
    }
    out
}

/// `--test` takes a glob; only `*` is used.
fn glob(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !name.starts_with(first) || !name[first.len()..].ends_with(last) {
        return false;
    }
    let mut rest = &name[first.len()..name.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// The suite names in a `/^suite::/` or `/^(a|b)::/` regex body, which
/// starts right after `/^`. Empty for any other shape.
fn anchored_names(rest: &str) -> Vec<String> {
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if let Some(inner) = rest.strip_prefix('(') {
        let Some(close) = inner.find(')') else {
            return Vec::new();
        };
        if !inner[close + 1..].starts_with("::/") {
            return Vec::new();
        }
        let names: Vec<&str> = inner[..close].split('|').collect();
        if names.iter().all(|n| word(n)) {
            return names.into_iter().map(str::to_owned).collect();
        }
        return Vec::new();
    }
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    if rest[end..].starts_with("::/") && word(&rest[..end]) {
        vec![rest[..end].to_owned()]
    } else {
        Vec::new()
    }
}

/// What one `cargo test` / `cargo nextest` command names.
#[derive(Default, Debug)]
pub struct Selection {
    /// `--test <binary>` values, globs as written.
    pub binaries: Vec<String>,
    /// `binary(=x)` clauses with the suites a `& test(/^…::/)` beside them
    /// narrows to (empty: the whole binary).
    pub clauses: Vec<(String, Vec<String>)>,
    /// Suites a top-level `test(/^…::/)` or a `suite::` name filter keeps.
    pub only: Vec<String>,
}

pub fn parse(cmd: &str) -> Selection {
    let mut sel = Selection::default();
    let words: Vec<String> = cmd
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c| matches!(c, '"' | '\'' | '\\'))
                .to_owned()
        })
        .collect();
    for w in words.windows(2) {
        if w[0] == "--test" {
            sel.binaries.push(w[1].clone());
        }
    }
    // libtest / nextest name filters: `suite::`.
    for w in &words {
        if let Some(n) = w.strip_suffix("::") {
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                sel.only.push(n.to_owned());
            }
        }
    }
    let Some(i) = cmd.find("-E '") else {
        return sel;
    };
    let filter = &cmd[i + 4..];
    let filter = &filter[..filter.find('\'').unwrap_or(filter.len())];
    let mut attached = BTreeSet::new();
    for (at, m) in filter.match_indices("binary(=") {
        let rest = &filter[at + m.len()..];
        let Some(close) = rest.find(')') else {
            continue;
        };
        let name = rest[..close].to_owned();
        let after = &rest[close + 1..];
        let mut names = Vec::new();
        if let Some(t) = after.strip_prefix(" & test(/^") {
            names = anchored_names(t);
            attached.insert(at + m.len() + close + 1 + " & ".len());
        }
        sel.clauses.push((name, names));
    }
    for (at, m) in filter.match_indices("test(/^") {
        if !attached.contains(&at) {
            sel.only.extend(anchored_names(&filter[at + m.len()..]));
        }
    }
    sel
}

/// The suites one command runs.
pub fn selected(cmd: &str, bins: &Binaries) -> BTreeSet<String> {
    let sel = parse(cmd);
    let mut out = BTreeSet::new();
    for pattern in &sel.binaries {
        for (bin, suites) in bins {
            if glob(pattern, bin) {
                out.extend(
                    suites
                        .iter()
                        .filter(|s| sel.only.is_empty() || sel.only.contains(*s))
                        .cloned(),
                );
            }
        }
    }
    for (bin, names) in &sel.clauses {
        if let Some(suites) = bins.get(bin) {
            out.extend(
                suites
                    .iter()
                    .filter(|s| names.is_empty() || names.contains(*s))
                    .cloned(),
            );
        }
    }
    out
}

/// Names a command uses that match no binary or suite: a rename or a typo.
/// `rustango` is the lib's own test binary.
pub fn unknown(cmd: &str, bins: &Binaries) -> Vec<String> {
    let sel = parse(cmd);
    let suites: BTreeSet<&String> = bins.values().flatten().collect();
    let mut out = Vec::new();
    for b in &sel.binaries {
        if !bins.keys().any(|k| glob(b, k)) {
            out.push(b.clone());
        }
    }
    for (b, names) in &sel.clauses {
        if b != "rustango" {
            if !bins.contains_key(b) {
                out.push(b.clone());
            }
            out.extend(names.iter().filter(|n| !suites.contains(n)).cloned());
        }
    }
    out.extend(sel.only.iter().filter(|n| !suites.contains(n)).cloned());
    out
}
