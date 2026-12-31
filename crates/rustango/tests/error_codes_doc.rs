//! The error codes have one home, `ErrorCode`, and one table in
//! `docs/api-conventions.md`. Clients match on them, so both stay complete.

#[cfg(feature = "_axum")]
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(feature = "_axum")]
use rustango::http::api_errors::ErrorCode;

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// `code -> status` of the table rows under "### Error codes".
#[cfg(feature = "_axum")]
fn documented() -> BTreeMap<String, String> {
    let page = fs::read_to_string(crate_dir().join("../../docs/api-conventions.md")).unwrap();
    let section = page
        .split("\n### Error codes\n")
        .nth(1)
        .expect("the section exists");
    let section = section.split("\n### ").next().unwrap();
    section
        .lines()
        .filter_map(|l| l.strip_prefix("| `"))
        .map(|l| {
            let mut cells = l.split('|').map(|c| c.trim().trim_end_matches('`'));
            let code = cells.next().unwrap().to_owned();
            (code, cells.next().expect("a status").to_owned())
        })
        .collect()
}

#[cfg(feature = "_axum")]
#[test]
fn the_docs_table_lists_every_code_with_its_status() {
    let mut want: BTreeMap<String, String> = ErrorCode::ALL
        .iter()
        .map(|c| (c.to_string(), c.status().as_u16().to_string()))
        .collect();
    // The fallback, which is no `ErrorCode`.
    want.insert("error".into(), "other 4xx".into());
    assert_eq!(documented(), want);
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// `ApiError::new` takes any text as the code, for apps. The framework names
/// one with `from_code` or a preset, so a new code cannot skip the enum.
#[test]
fn the_framework_makes_no_code_of_its_own() {
    let mut files = Vec::new();
    sources(&crate_dir().join("src"), &mut files);
    let mut bad = Vec::new();
    for f in &files {
        if f.ends_with("http/api_errors.rs") {
            continue;
        }
        let text = fs::read_to_string(f).unwrap();
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap();
            if code.contains("ApiError::new(") {
                bad.push(format!("{}:{}", f.display(), n + 1));
            }
        }
    }
    assert!(files.len() > 100, "the source tree moved");
    assert!(
        bad.is_empty(),
        "use ApiError::from_code:\n{}",
        bad.join("\n")
    );
}
