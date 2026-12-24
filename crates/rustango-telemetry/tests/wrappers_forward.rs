//! Every wrapper passes on every item of the trait it wraps, also one that has
//! a default. A default is wrong in a wrapper and no compiler says so: a counter
//! stops being atomic, a store in memory looks shared, a sealed job is stored in
//! clear. It reads the sources, so a method rustango adds later fails it too.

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

/// The trait, its file in rustango, ours, our `impl`, what is inside, and how
/// many items the trait has at least, so an empty reading fails.
const WRAPPERS: [(&str, &str, &str, &str, &[&str], usize); 7] = [
    (
        "pub trait Cache:",
        "cache/mod.rs",
        "cache.rs",
        "impl<C: Cache + ?Sized> Cache for",
        &["self.inner."],
        26,
    ),
    (
        "pub trait Storage:",
        "storage/mod.rs",
        "storage.rs",
        "impl<S: Storage + ?Sized> Storage for",
        &["self.inner."],
        15,
    ),
    (
        "pub trait Mailer:",
        "email/mod.rs",
        "email.rs",
        "impl<M: Mailer + ?Sized> Mailer for",
        &["self.inner."],
        2,
    ),
    (
        "pub trait Job:",
        "jobs/mod.rs",
        "jobs.rs",
        "impl<T: Job> Job for",
        &["T::", "job."],
        10,
    ),
    (
        "pub trait JobRegistry:",
        "jobs/mod.rs",
        "jobs.rs",
        "impl<Q: JobRegistry> JobRegistry for",
        &["self.inner.", "."],
        2,
    ),
    (
        "pub trait JobSink:",
        "jobs/mod.rs",
        "jobs.rs",
        "impl<Q: JobSink> JobSink for",
        &["self.inner."],
        4,
    ),
    (
        "pub trait JobQueue:",
        "jobs/mod.rs",
        "jobs.rs",
        "impl<Q: JobQueue> JobQueue for",
        &["self.inner."],
        3,
    ),
];

#[test]
fn every_trait_item_is_passed_on() {
    for (head, file, ours, wrapper, inner, at_least) in WRAPPERS {
        let core = read(&format!("../rustango/src/{file}"));
        let the_trait = block(&core, head);
        let found = items(the_trait).len();
        assert!(found >= at_least, "{head} read only {found} items");
        let source = read(&format!("src/wrap/{ours}"));
        let left_out = missing(the_trait, block(&source, wrapper), inner);
        assert!(left_out.is_empty(), "{head} not passed on: {left_out:?}");
    }
}

/// The check above can fail: with any one item gone, or sent elsewhere.
#[test]
fn a_forgotten_item_is_found() {
    for (head, file, ours, wrapper, inner, _) in WRAPPERS {
        let core = read(&format!("../rustango/src/{file}"));
        let the_trait = block(&core, head);
        let source = read(&format!("src/wrap/{ours}"));
        let whole = items(block(&source, wrapper));
        for (name, text) in &whole {
            let rest = |changed: &str| -> String {
                whole
                    .iter()
                    .map(|(n, t)| if n == name { changed } else { t.as_str() })
                    .collect()
            };
            assert_eq!(missing(the_trait, &rest(""), inner), [name.as_str()]);
            let mut elsewhere = text.clone();
            for i in inner {
                for end in ["(", "::<", ";"] {
                    elsewhere =
                        elsewhere.replace(&format!("{i}{name}{end}"), &format!("{i}other{end}"));
                }
            }
            assert_eq!(
                missing(the_trait, &rest(&elsewhere), inner),
                [name.as_str()]
            );
        }
    }
}
