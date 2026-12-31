//! The agent cards in `agents/` and the root `llms.txt` stay complete.
//!
//! An AI agent that does not find a feature writes its own version of it. So
//! `llms.txt` lists every English page and every card, every card has the same
//! short form, and every cargo feature is named by a card. The examples of the
//! cards run as doctests (`src/agent_cards.rs`, or the add-on crate, all features on).
//!
//! Backing test for `docs/ai-agents.md`: the commands it tells an agent to run
//! exist.
//!
//! Run: `cargo test -p rustango --test docs_agent_cards`

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// A card is read in one go. Say less, or link the guide.
const MAX_LINES: usize = 80;

/// Every card has exactly these headings, in this order.
const HEADINGS: [&str; 7] = [
    "## When to use",
    "## Cargo feature",
    "## Example",
    "## Options",
    "## Errors",
    "## Traps",
    "## Full guide",
];

/// Features no card names, each with the reason. Features that start with `_`
/// are internal and left out already.
const WITHOUT_CARD: [(&str, &str); 1] = [("default", "the bundle itself, described in the README")];

const BLOB: &str = "https://github.com/ujeenet/rustango/blob/main/";

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn root() -> PathBuf {
    crate_dir().ancestors().nth(2).expect("repo root").into()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// `(file name, text)` of the Markdown files directly in `dir`.
fn pages(dir: &Path) -> Vec<(String, String)> {
    let mut out: Vec<_> = fs::read_dir(dir)
        .expect("the folder exists")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .map(|p| (p.file_name().unwrap().to_string_lossy().into(), read(&p)))
        .collect();
    out.sort();
    assert!(!out.is_empty(), "{} has no pages", dir.display());
    out
}

fn cards() -> Vec<(String, String)> {
    pages(&crate_dir().join("agents"))
}

/// The targets of the `[text](target)` links.
fn links(text: &str) -> Vec<&str> {
    text.split("](")
        .skip(1)
        .filter_map(|rest| rest.split(')').next())
        .collect()
}

/// The `#anchor` GitHub gives a heading.
fn slug(heading: &str) -> String {
    heading
        .trim_start_matches('#')
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// Why `link` leads nowhere, or `None`. Outside links are not checked.
fn dead(link: &str, dir: &Path) -> Option<String> {
    let (target, anchor) = link.split_once('#').unwrap_or((link, ""));
    let file = match target.strip_prefix(BLOB) {
        Some(path) => root().join(path),
        None if target.starts_with("https://") => return None,
        None => dir.join(target),
    };
    if !file.exists() {
        return Some(format!("{link}: no such file"));
    }
    let found = anchor.is_empty()
        || read(&file)
            .lines()
            .any(|l| l.starts_with('#') && slug(l) == anchor);
    (!found).then(|| format!("{link}: no such heading"))
}

fn fail_on(problems: &[String]) {
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn llms_txt_lists_every_page_and_every_card() {
    let index = read(&root().join("llms.txt"));
    let listed: BTreeSet<&str> = links(&index).into_iter().collect();
    let docs = pages(&root().join("docs"))
        .into_iter()
        .map(|(f, _)| format!("{BLOB}docs/{f}"));
    let cards = cards()
        .into_iter()
        .map(|(f, _)| format!("{BLOB}crates/rustango/agents/{f}"));
    let missing: Vec<String> = docs
        .chain(cards)
        .filter(|url| !listed.contains(url.as_str()))
        .map(|url| format!("llms.txt does not list {url}"))
        .collect();
    fail_on(&missing);
}

#[test]
fn llms_txt_has_the_llmstxt_org_form() {
    let index = read(&root().join("llms.txt"));
    let mut lines = index.lines().filter(|l| !l.is_empty());
    assert!(lines.next().unwrap().starts_with("# "), "a title first");
    assert!(lines.next().unwrap().starts_with("> "), "then a summary");
    let bad: Vec<String> = index
        .lines()
        .filter(|l| l.starts_with("- [") && !l.contains("): "))
        .map(|l| format!("no plain line about it: {l}"))
        .collect();
    fail_on(&bad);
}

#[test]
fn every_link_of_the_index_and_the_cards_resolves() {
    let mut texts = vec![("llms.txt".to_owned(), read(&root().join("llms.txt")))];
    texts.extend(cards());
    let agents = crate_dir().join("agents");
    let problems: Vec<String> = texts
        .iter()
        .flat_map(|(file, text)| {
            links(text)
                .into_iter()
                .filter_map(|l| dead(l, &agents))
                .map(move |why| format!("{file}: {why}"))
        })
        .collect();
    fail_on(&problems);
}

#[test]
fn every_card_has_the_fixed_short_form() {
    let mut problems = Vec::new();
    for (file, text) in cards() {
        let lines = text.lines().count();
        if lines > MAX_LINES {
            problems.push(format!("{file}: {lines} lines, the limit is {MAX_LINES}"));
        }
        // A `#` line inside a fence is code, not a heading.
        let prose: String = text.split("```").step_by(2).collect();
        let heads: Vec<&str> = prose.lines().filter(|l| l.starts_with("##")).collect();
        if heads != HEADINGS {
            problems.push(format!("{file}: headings are {heads:?}"));
        }
        // An agent may read only the start: what it is, its feature, its names.
        let intro = prose.split("\n## ").next().unwrap_or_default();
        for word in ["argo feature", "other names: "] {
            if !intro.contains(word) {
                problems.push(format!("{file}: the first lines lack \"{word}\""));
            }
        }
    }
    fail_on(&problems);
}

#[test]
fn every_card_example_is_compiled() {
    let list = read(&crate_dir().join("src/agent_cards.rs"));
    // The card of an add-on crate runs in that crate.
    let addon = read(&crate_dir().join("../rustango-dynmodels/src/lib.rs"));
    let mut problems = Vec::new();
    for (file, text) in cards() {
        if !list.contains(&format!("\"{file}\"")) && !addon.contains(&format!("/agents/{file}\"")) {
            problems.push(format!("src/agent_cards.rs does not list {file}"));
        }
        let fences = text.lines().filter(|l| l.starts_with("```rust"));
        if fences.clone().count() == 0 {
            problems.push(format!("{file}: no Rust example"));
        }
        problems.extend(
            fences
                .filter(|l| !matches!(*l, "```rust" | "```rust,no_run"))
                .map(|l| format!("{file}: `{l}` is not compiled")),
        );
    }
    fail_on(&problems);
}

#[test]
fn every_cargo_feature_is_named_by_a_card() {
    let manifest = read(&crate_dir().join("Cargo.toml"));
    let features: Vec<&str> = manifest
        .lines()
        .skip_while(|l| *l != "[features]")
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter_map(|l| l.split_once('=').map(|(name, _)| name.trim()))
        .filter(|name| !name.starts_with(['#', '_', ' ', '"']))
        .collect();
    assert!(features.len() > 50, "parsed only {features:?}");

    let all: String = cards().into_iter().map(|(_, text)| text).collect();
    let mut problems = Vec::new();
    for feature in &features {
        let named = all.contains(&format!("`{feature}`"));
        let excused = WITHOUT_CARD.iter().any(|(f, _)| f == feature);
        if named == excused {
            problems.push(format!(
                "{feature}: named by a card = {named}, in WITHOUT_CARD = {excused}"
            ));
        }
    }
    fail_on(&problems);
}

#[test]
fn every_manage_command_exists() {
    let verbs = read(&crate_dir().join("src/cli_verbs.rs"));
    let mut texts = cards();
    texts.push((
        "docs/ai-agents.md".to_owned(),
        read(&root().join("docs/ai-agents.md")),
    ));
    let mut seen = 0;
    let mut problems = Vec::new();
    for (file, text) in &texts {
        for rest in text.split("cargo run -- ").skip(1) {
            let verb = rest.split([' ', '`', '\n']).next().unwrap_or_default();
            seen += 1;
            // `remind` is the command the manage card itself writes.
            if verb != "remind" && !verbs.contains(&format!("\"{verb}\"")) {
                problems.push(format!("{file}: no command `{verb}`"));
            }
        }
    }
    assert!(seen > 10, "found only {seen} commands");
    fail_on(&problems);
}

#[test]
fn readers_are_led_to_the_cards() {
    for (file, needle) in [
        ("README.md", "crates/rustango/agents"),
        ("README.md", "llms.txt"),
        ("crates/rustango/src/lib.rs", "crates/rustango/agents"),
        ("docs/ai-agents.md", "llms.txt"),
    ] {
        let text = read(&root().join(file));
        assert!(text.contains(needle), "{file} does not link {needle}");
    }
}
