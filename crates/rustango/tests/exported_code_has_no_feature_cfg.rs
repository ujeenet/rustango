//! Code a derive or an exported macro writes is compiled in the calling crate,
//! so a `cfg(feature = ..)` in it reads the app's features, not rustango's.
//! Backend gates go through rustango's own `__if_pg!` / `__if_my!` /
//! `__if_sqlite!` instead.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Length of the string or char literal at `i`, or 0 when there is none
/// (a lifetime, or not a quote at all).
fn literal_len(b: &[u8], i: usize) -> usize {
    let mut j = i;
    if b[j] == b'r' && matches!(b.get(j + 1), Some(b'"' | b'#')) {
        j += 1;
        let hashes = b[j..].iter().take_while(|c| **c == b'#').count();
        j += hashes;
        if b.get(j) != Some(&b'"') {
            return 0;
        }
        j += 1;
        while j < b.len() {
            if b[j] == b'"' && b[j + 1..].iter().take(hashes).all(|c| *c == b'#') {
                return j + 1 + hashes - i;
            }
            j += 1;
        }
        return b.len() - i;
    }
    match b[j] {
        b'"' => {
            j += 1;
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            j + 1 - i
        }
        b'\'' if b.get(j + 1) == Some(&b'\\') => {
            j += 2;
            while j < b.len() && b[j] != b'\'' {
                j += 1;
            }
            j + 1 - i
        }
        b'\'' if b.get(j + 2) == Some(&b'\'') => 3,
        _ => 0,
    }
}

/// The source with `//` comments removed, so prose never counts.
fn strip_comments(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let n = literal_len(b, i);
        if n > 0 {
            out.extend_from_slice(&b[i..(i + n).min(b.len())]);
            i += n;
        } else if b[i] == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// The delimited group opening at or after `from`, delimiters included.
fn group_at(src: &str, from: usize) -> Option<&str> {
    let b = src.as_bytes();
    let start = from + src[from..].find(['{', '(', '['])?;
    let mut depth = 0usize;
    let mut i = start;
    while i < b.len() {
        let n = literal_len(b, i);
        if n > 0 {
            i += n;
            continue;
        }
        match b[i] {
            b'{' | b'(' | b'[' => depth += 1,
            b'}' | b')' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&src[start..=i]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Every group following `marker` (for `#[macro_export]`, the body after
/// the next `macro_rules!`), named `file:line`.
fn groups_after<'a>(src: &'a str, marker: &str, file: &Path) -> Vec<(String, &'a str)> {
    src.match_indices(marker)
        .filter_map(|(at, _)| {
            let line = src[..at].lines().count();
            let mut from = at + marker.len();
            if marker == "#[macro_export]" {
                from += src[from..].find("macro_rules!")? + "macro_rules!".len();
            }
            group_at(src, from).map(|g| (format!("{}:{line}", file.display()), g))
        })
        .collect()
}

fn offenders(dir: &str, marker: &str) -> Vec<String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(dir);
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut bad = Vec::new();
    for file in files {
        let src = strip_comments(&std::fs::read_to_string(&file).unwrap());
        for (at, body) in groups_after(&src, marker, &file) {
            if body.contains("feature =") {
                bad.push(at);
            }
        }
    }
    bad
}

#[test]
fn derive_quotes_carry_no_feature_cfg() {
    let mut bad = offenders("../rustango-macros/src", "quote!");
    bad.extend(offenders("../rustango-macros/src", "quote_spanned!"));
    assert!(bad.is_empty(), "`feature =` inside quote!: {bad:#?}");
}

#[test]
fn exported_macros_carry_no_feature_cfg() {
    let bad = offenders("src", "#[macro_export]");
    assert!(bad.is_empty(), "`feature =` in an exported macro: {bad:#?}");
}

/// The scanner sees a cfg where one is; a guard that finds nothing proves nothing.
#[test]
fn the_scanner_finds_a_planted_cfg() {
    let src = strip_comments(
        "#[macro_export]\n#[doc(hidden)]\nmacro_rules! m { () => { #[cfg(feature = \"x\")] fn f() {} }; }\n\
         // feature = \"y\" in prose\n#[macro_export]\nmacro_rules! n { () => { '{'; \"}\" }; }",
    );
    let groups = groups_after(&src, "#[macro_export]", Path::new("t"));
    assert_eq!(groups.len(), 2);
    assert!(groups[0].1.contains("feature ="));
    assert!(!groups[1].1.contains("feature ="));
}
