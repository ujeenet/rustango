//! Backing test for `docs/coming-from-laravel.md` — the Laravel-to-Rustango
//! map. Checks the page exists in all four locales, is listed in
//! `docs/index.toml`, and that every Rustango API name it cites is defined
//! in the crate source. No DB.
//!
//! Run: `cargo test -p rustango --test coming_from_laravel_doc`

#[path = "support/coming_from.rs"]
mod coming_from;

use coming_from::FrameworkMap;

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

const MAP: FrameworkMap = FrameworkMap {
    crate_dir: env!("CARGO_MANIFEST_DIR"),
    page: "coming-from-laravel.md",
    locales: &["", "de", "es", "fr"],
    cited: CITED,
    verbs: VERBS,
};

#[test]
fn page_is_published() {
    MAP.assert_published();
}

#[test]
fn every_locale_cites_the_same_api_names() {
    MAP.assert_every_locale_cites_the_names();
}

#[test]
fn every_cited_api_name_exists_in_the_source() {
    MAP.assert_every_name_exists();
}
