//! A comment gives the reason, not an issue number: `(#123)` sends a
//! reader to another tracker or to nothing. Old ones go when a fix
//! touches the line; then lower [`BUDGET`].

use std::fs;
use std::path::Path;

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

/// Comment lines under `crates/*/src` that name an issue (2026-12-19).
const BUDGET: usize = 1_528;

/// How far the count may fall before the budget must follow.
const SLACK: usize = 25;

/// A `#` and three or more digits after the line's `//`. A hex colour such
/// as `#111827` or `#333333` is not an issue.
fn names_an_issue(line: &str) -> bool {
    let Some((_, comment)) = line.split_once("//") else {
        return false;
    };
    comment.split('#').skip(1).any(|after| {
        let word = after
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(after.len());
        (3..=5).contains(&word) && after[..word].bytes().all(|b| b.is_ascii_digit())
    })
}

#[test]
fn comments_name_no_new_issue() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in fs::read_dir(&crates).expect("crates/") {
        rust_files(&krate.expect("entry").path().join("src"), &mut files);
    }
    assert!(files.len() > 500, "walked only {} files", files.len());
    let n: usize = files
        .iter()
        .map(|p| fs::read_to_string(p).expect("readable source"))
        .map(|src| src.lines().filter(|l| names_an_issue(l)).count())
        .sum();
    assert!(
        n <= BUDGET,
        "{n} comment lines name an issue, budget {BUDGET}: write the reason instead of the number"
    );
    assert!(
        n + SLACK >= BUDGET,
        "only {n} comment lines name an issue now: lower BUDGET to {n}"
    );
}

#[test]
fn the_matcher_reads_comments_only() {
    for yes in [
        "// see #142",
        "    /// Fixed (#2010).",
        "let a = 1; // #999",
    ] {
        assert!(names_an_issue(yes), "{yes}");
    }
    for no in [
        "let colour = \"#333\";",
        "// colour #111827",
        "// item #12",
        "// #[cfg(test)]",
        "// #100a",
    ] {
        assert!(!names_an_issue(no), "{no}");
    }
}
