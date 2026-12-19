//! Backing test for `docs/coming-from-laravel.md` — the Laravel-to-Rustango
//! map. Checks the page exists in all four locales, is listed in
//! `docs/index.toml`, and that every Rustango API name it cites is defined
//! in the crate source. No DB.
//!
//! Run: `cargo test -p rustango --test coming_from_laravel_doc`

use std::path::{Path, PathBuf};

const PAGE: &str = "coming-from-laravel.md";

/// Every Rustango API name the page cites, with the keyword that defines it.
const CITED: &[(&str, &str)] = &[
    ("find_or_fail", "fn"),
    ("paginate", "fn"),
    ("chunk", "fn"),
    ("pluck", "fn"),
    ("increment", "fn"),
    ("replicate", "fn"),
    ("fresh", "fn"),
    ("refresh_from_db", "fn"),
    ("upsert_on", "fn"),
    ("bulk_upsert", "fn"),
    ("get_or_create", "fn"),
    ("first_or_create", "fn"),
    ("update_or_create", "fn"),
    ("soft_delete", "fn"),
    ("restore", "fn"),
    ("force_delete", "fn"),
    ("with_trashed", "fn"),
    ("only_trashed", "fn"),
    ("select_related", "fn"),
    ("atomic", "fn"),
    ("seed", "fn"),
    ("html_tera_from_glob", "fn"),
    ("login_required", "fn"),
    ("login_required_or_401", "fn"),
    ("permission_required", "fn"),
    ("permissions_for_model", "fn"),
    ("reverse", "fn"),
    ("register_url", "macro_rules!"),
    ("every", "fn"),
    ("send_mail", "fn"),
    ("get_or_set", "fn"),
    ("with_rollback", "fn"),
    ("ModelShortcuts", "trait"),
    ("PkShortcuts", "trait"),
    ("SoftDeleteShortcuts", "trait"),
    ("Storage", "trait"),
    ("Job", "trait"),
    ("Scheduler", "struct"),
    ("Email", "struct"),
    ("TestClient", "struct"),
    ("ViewSet", "struct"),
    ("DatabaseJobQueue", "type"),
];

/// Verbs the page names, each a string literal in the CLI sources.
const VERBS: &[&str] = &[
    "runserver",
    "showurls",
    "dbshell",
    "dbmigrate",
    "make:job",
    "make:middleware",
    "make:notification",
    "make:test",
    "make:serializer",
    "make:form",
];

fn docs_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs")
}

fn rust_sources(dir: &Path, out: &mut String) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push_str(&std::fs::read_to_string(&path).unwrap());
            out.push('\n');
        }
    }
}

fn defines(src: &str, keyword: &str, name: &str) -> bool {
    src.lines().any(|l| {
        let t = l.trim_start();
        let t = t
            .strip_prefix("pub(crate) ")
            .or_else(|| t.strip_prefix("pub "))
            .unwrap_or(t);
        let t = t.strip_prefix("async ").unwrap_or(t);
        t.strip_prefix(keyword)
            .and_then(|r| r.trim_start().strip_prefix(name))
            .is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

#[test]
fn page_is_in_every_locale_and_the_index() {
    for dir in ["", "de", "es", "fr"] {
        let path = docs_dir().join(dir).join(PAGE);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{} is missing: {e}", path.display()));
        assert!(text.starts_with("# "), "{} has no title", path.display());
    }
    let index = std::fs::read_to_string(docs_dir().join("index.toml")).unwrap();
    assert!(
        index.contains(&format!("\"{PAGE}\"")),
        "docs/index.toml does not list {PAGE}"
    );
}

#[test]
fn every_locale_cites_the_same_api_names() {
    for dir in ["", "de", "es", "fr"] {
        let text = std::fs::read_to_string(docs_dir().join(dir).join(PAGE)).unwrap();
        for (name, _) in CITED {
            assert!(
                text.contains(name),
                "docs/{dir}/{PAGE} does not cite `{name}`"
            );
        }
        for verb in VERBS {
            assert!(
                text.contains(verb),
                "docs/{dir}/{PAGE} does not cite `{verb}`"
            );
        }
    }
}

#[test]
fn every_cited_api_name_exists_in_the_source() {
    let mut src = String::new();
    rust_sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut src);
    for (name, keyword) in CITED {
        assert!(
            defines(&src, keyword, name),
            "`{keyword} {name}` is not defined under crates/rustango/src"
        );
    }
    for verb in VERBS {
        assert!(
            src.contains(&format!("\"{verb}\"")),
            "CLI verb `{verb}` is not in crates/rustango/src"
        );
    }
}
