//! Reads the root alias table in `src/moved_modules.rs`: one
//! `#[cfg(..)] old => group::new;` entry per module that moved into a group.

use std::path::Path;

/// One moved module.
#[derive(Debug)]
pub struct Move {
    pub old: String,
    pub group: String,
    pub new: String,
    /// `#[cfg(..)]` attributes on the alias, whitespace removed.
    pub cfgs: Vec<String>,
}

impl Move {
    pub fn target(&self) -> String {
        format!("{}::{}", self.group, self.new)
    }
}

/// Drop `//` comments and all whitespace inside each attribute.
pub fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn without_line_comments(s: &str) -> String {
    s.lines()
        .map(|l| l.find("//").map_or(l, |i| &l[..i]))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Split leading `#[..]` attributes off `s`; returns them and the rest.
pub fn split_attrs(s: &str) -> (Vec<String>, &str) {
    let mut attrs = Vec::new();
    let mut rest = s.trim_start();
    while rest.starts_with("#[") {
        let mut depth = 0;
        let mut end = rest.len();
        for (i, c) in rest.char_indices() {
            match c {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        attrs.push(squash(&rest[..end]));
        rest = rest[end..].trim_start();
    }
    (attrs, rest)
}

/// Every entry of the `moved_modules!` table.
pub fn moves(src: &Path) -> Vec<Move> {
    let text = std::fs::read_to_string(src.join("moved_modules.rs")).expect("src/moved_modules.rs");
    let text = without_line_comments(&text);
    let start = text
        .find("moved_modules! {")
        .expect("a `moved_modules! {` invocation")
        + "moved_modules! {".len();
    let end = text[start..].rfind('}').expect("closing brace") + start;
    let mut out = Vec::new();
    for entry in text[start..end].split(';') {
        if entry.trim().is_empty() {
            continue;
        }
        let (attrs, rest) = split_attrs(entry);
        let (old, new) = rest
            .split_once("=>")
            .unwrap_or_else(|| panic!("entry without `=>`: {rest:?}"));
        let new = squash(new);
        let (group, name) = new
            .split_once("::")
            .unwrap_or_else(|| panic!("target is not `group::name`: {new}"));
        out.push(Move {
            old: old.trim().to_owned(),
            group: group.to_owned(),
            new: name.to_owned(),
            cfgs: attrs
                .into_iter()
                .filter(|a| a.starts_with("#[cfg("))
                .collect(),
        });
    }
    out
}
