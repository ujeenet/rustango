//! An app registers through a struct that `inventory` collects. A new field
//! on one must not break that app, so each is `#[non_exhaustive]` and built
//! by a constructor. Types an app can't name, or is told not to, are exempt.

use std::fs;
use std::path::Path;

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

const COLLECT: &str = "inventory::collect!(";

/// The collected types of one file.
fn collected(src: &str) -> Vec<&str> {
    src.lines()
        .filter_map(|l| l.strip_prefix(COLLECT)?.split(')').next())
        .collect()
}

/// Whether `name`, declared in `src`, may gain a field; `None` when the
/// declaration is not there.
fn can_grow(src: &str, name: &str) -> Option<bool> {
    let lines: Vec<&str> = src.lines().collect();
    let at = lines.iter().position(|l| {
        l.split_once("struct ").is_some_and(|(vis, rest)| {
            (vis.is_empty() || vis.starts_with("pub"))
                && rest.split(|c: char| !c.is_alphanumeric()).next() == Some(name)
        })
    })?;
    let attributes = lines[..at]
        .iter()
        .rev()
        .take_while(|l| l.starts_with("///") || l.starts_with("#["));
    Some(
        !lines[at].starts_with("pub struct")
            || attributes
                .into_iter()
                .any(|l| matches!(*l, "#[non_exhaustive]" | "#[doc(hidden)]")),
    )
}

#[test]
fn every_registration_struct_can_gain_a_field() {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let mut seen = 0;
    let mut fixed = Vec::new();
    for path in &files {
        let src = fs::read_to_string(path).expect("readable source");
        for name in collected(&src) {
            seen += 1;
            match can_grow(&src, name) {
                Some(true) => {}
                Some(false) => fixed.push(format!("{name} in {}", path.display())),
                None => panic!("{name} is not declared in {}", path.display()),
            }
        }
    }
    assert!(seen >= 25, "found only {seen} registration structs");
    assert!(
        fixed.is_empty(),
        "add #[non_exhaustive] and a `const fn new`: {fixed:#?}"
    );
}

#[test]
fn the_matcher_reads_the_attributes() {
    let grows = |head: &str| can_grow(&format!("{head}pub struct Hook {{\n"), "Hook");
    assert_eq!(grows("/// A hook.\n"), Some(false));
    assert_eq!(grows("#[non_exhaustive]\npub struct Other;\n"), Some(false));
    assert_eq!(grows("#[non_exhaustive]\n/// A hook.\n"), Some(true));
    assert_eq!(grows("#[doc(hidden)]\n"), Some(true));
    assert_eq!(
        can_grow("pub(crate) struct Hook(fn());", "Hook"),
        Some(true)
    );
    assert_eq!(can_grow("pub struct Hooks;", "Hook"), None);
    assert_eq!(collected("inventory::collect!(Hook);\n"), ["Hook"]);
}
