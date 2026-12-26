//! `cache::observed`, `storage::observed` and `email::observed` pass on every
//! item of the trait they wrap, also one that has a default. A default is wrong
//! in a wrapper and no compiler says so: a counter stops being atomic, a store
//! in memory looks shared. It reads the sources, so a method added later fails
//! it too.

use std::path::Path;

fn read(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// What stands between the braces of the block that starts with `head`.
fn block<'a>(source: &'a str, head: &str) -> &'a str {
    let mut found = source.match_indices(head);
    let (at, _) = found.next().unwrap_or_else(|| panic!("no `{head}`"));
    assert!(found.next().is_none(), "two of `{head}`");
    source[at..].split("\n}\n").next().unwrap()
}

/// The items of a block, each with its text: `fn` and `const` one level in.
fn items(block: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in block.lines() {
        let item = line
            .strip_prefix("    ")
            .filter(|l| !l.starts_with([' ', '/', '#', '}']))
            .and_then(|l| {
                let l = l.strip_prefix("async ").unwrap_or(l);
                l.strip_prefix("fn ").or_else(|| l.strip_prefix("const "))
            });
        if let Some(item) = item {
            let name = item.split(|c: char| !c.is_alphanumeric() && c != '_');
            out.push((name.into_iter().next().unwrap().to_owned(), String::new()));
        }
        if let Some((_, text)) = out.last_mut() {
            text.push_str(line);
            text.push('\n');
        }
    }
    out
}

/// The items of the trait that the wrapper leaves out, or does not pass to the
/// same item of what is inside.
fn missing(the_trait: &str, wrapper: &str, inner: &[&str]) -> Vec<String> {
    let wrapped = items(wrapper);
    items(the_trait)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| {
            let own = wrapped.iter().find(|(n, _)| n == name);
            !own.is_some_and(|(_, text)| {
                inner.iter().any(|i| {
                    ["(", "::<", ";"]
                        .iter()
                        .any(|end| text.contains(&format!("{i}{name}{end}")))
                })
            })
        })
        .collect()
}

/// The trait, its folder, and how many items it has at least, so an empty
/// reading fails.
const WRAPPERS: [(&str, &str, usize); 3] = [
    ("Cache", "cache", 28),
    ("Storage", "storage", 16),
    ("Mailer", "email", 3),
];

const INNER: &[&str] = &["self.inner."];

/// What the wrapper answers itself: these are about the wrapper.
const ITS_OWN: [&str; 3] = ["as_observed", "without_observer", "is_observed"];

fn sources(name: &str, folder: &str) -> (String, String) {
    let core = read(&format!("src/{folder}/mod.rs"));
    let ours = read(&format!("src/{folder}/observed.rs"));
    let the_trait = block(&core, &format!("pub trait {name}:"));
    let wrapper = block(&ours, &format!("impl {name} for Observed"));
    (the_trait.to_owned(), wrapper.to_owned())
}

fn left_out(the_trait: &str, wrapper: &str) -> Vec<String> {
    let mut out = missing(the_trait, wrapper, INNER);
    out.retain(|name| !ITS_OWN.contains(&name.as_str()));
    out
}

#[test]
fn every_trait_item_is_passed_on() {
    for (name, folder, at_least) in WRAPPERS {
        let (the_trait, wrapper) = sources(name, folder);
        let found = items(&the_trait).len();
        assert!(found >= at_least, "{name}: read only {found} items");
        let left_out = left_out(&the_trait, &wrapper);
        assert!(left_out.is_empty(), "{name} not passed on: {left_out:?}");
        // Its own answers are written out too.
        let ours: Vec<String> = items(&wrapper).into_iter().map(|(n, _)| n).collect();
        for (item, _) in items(&the_trait) {
            assert!(ours.contains(&item), "{name}: no `{item}`");
        }
    }
}

/// The check above can fail: with any one item gone, or sent elsewhere.
#[test]
fn a_forgotten_item_is_found() {
    for (name, folder, _) in WRAPPERS {
        let (the_trait, wrapper) = sources(name, folder);
        let whole = items(&wrapper);
        for (item, text) in &whole {
            if ITS_OWN.contains(&item.as_str()) {
                continue;
            }
            let rest = |changed: &str| -> String {
                whole
                    .iter()
                    .map(|(n, t)| if n == item { changed } else { t.as_str() })
                    .collect()
            };
            assert_eq!(left_out(&the_trait, &rest("")), [item.as_str()]);
            let elsewhere = text.replace(&format!("inner.{item}("), "inner.other(");
            assert_eq!(left_out(&the_trait, &rest(&elsewhere)), [item.as_str()]);
        }
    }
}
