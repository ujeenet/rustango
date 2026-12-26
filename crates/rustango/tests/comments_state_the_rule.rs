//! A comment gives the rule and its reason. An issue number sends the
//! reader to another tracker, and how the code came to be is in git.

use std::fs;
use std::path::Path;

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

/// The comment on a line, if it has one. A `//` inside a URL is not one.
fn comment(line: &str) -> Option<&str> {
    let at = line.find("//")?;
    (!line[..at].ends_with(':')).then(|| &line[at + 2..])
}

/// `#123`, but not another project's `axum#3799`, a quoted `` `#123` `` or a
/// colour such as `#111827`.
fn names_an_issue(line: &str) -> bool {
    let Some(text) = comment(line) else {
        return false;
    };
    text.match_indices('#').any(|(at, _)| {
        let after = &text[at + 1..];
        let word = after
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(after.len());
        let before = text[..at].chars().next_back();
        (3..=5).contains(&word)
            && after[..word].bytes().all(|b| b.is_ascii_digit())
            && !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '`' || c == '&')
    })
}

/// A step of a work plan, or a story about the comment itself.
fn tells_history(line: &str) -> bool {
    let Some(text) = comment(line).map(str::to_lowercase) else {
        return false;
    };
    let step = text
        .match_indices("slice ")
        .any(|(at, word)| text[at + word.len()..].starts_with(|c: char| c.is_ascii_digit()));
    step || [
        "first draft of this",
        "earlier version of this",
        "this comment used to",
        "review round",
    ]
    .iter()
    .any(|p| text.contains(p))
}

#[test]
fn comments_name_no_issue_and_tell_no_history() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in fs::read_dir(&crates).expect("crates/") {
        let krate = krate.expect("entry").path();
        for dir in ["src", "tests"] {
            rust_files(&krate.join(dir), &mut files);
        }
    }
    assert!(files.len() > 1000, "walked only {} files", files.len());
    let mut found = Vec::new();
    for path in files {
        // This file spells out what it looks for.
        if path.ends_with("comments_state_the_rule.rs") {
            continue;
        }
        let src = fs::read_to_string(&path).expect("readable source");
        for (i, line) in src.lines().enumerate() {
            if names_an_issue(line) || tells_history(line) {
                found.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "write the rule and its reason instead:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_matchers_read_comments_only() {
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
        "// tokio-rs/axum#3799",
        "// the text `#253`",
        "// an apostrophe is &#039;",
    ] {
        assert!(!names_an_issue(no), "{no}");
    }
    assert!(tells_history("/// Slice 9.0d adds this."));
    assert!(tells_history("// an earlier version of this comment said"));
    assert!(!tells_history("// a slice of 3 rows"));
    assert!(!tells_history("let slice = 1;"));
}
