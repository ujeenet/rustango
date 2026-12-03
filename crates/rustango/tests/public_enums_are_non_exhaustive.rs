//! Every public enum is `#[non_exhaustive]`, so adding a variant later is
//! not a breaking change. A closed enum goes in `CLOSED` with the reason.

use std::path::Path;

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

/// `file:Name` of enums that stay exhaustive, with the reason.
const CLOSED: &[(&str, &str)] = &[
    (
        "src/sql/auto.rs:Auto",
        "two-state value wrapper users and the derive match on",
    ),
    (
        "src/sql/foreign_key.rs:ForeignKey",
        "value wrapper the derive and users match on",
    ),
    (
        "src/orm/casts/encrypted.rs:EncryptedString",
        "uninhabited marker type",
    ),
    (
        "src/sql/backend.rs:PgReturningRow",
        "uninhabited marker type",
    ),
    (
        "src/sql/backend.rs:MyReturningRow",
        "uninhabited marker type",
    ),
    (
        "src/sql/backend.rs:SqliteReturningRow",
        "uninhabited marker type",
    ),
    (
        "src/migrate/v2/norm.rs:Tok",
        "crate-private module's token type",
    ),
    (
        "src/sql/executor/on.rs:RowRef",
        "hidden derive plumbing, matched exhaustively by generated code",
    ),
    (
        "src/sql/executor/mod.rs:InsertReturningPool",
        "hidden derive plumbing, matched exhaustively by generated code",
    ),
    (
        "src/api/viewset/openapi.rs:Stage",
        "enum inside a test module",
    ),
    ("src/http/cookies.rs:SameSite", "closed by the cookie spec"),
    (
        "src/api/pagination.rs:CursorDirection",
        "forward or backward",
    ),
    (
        "src/templates/sitemaps.rs:ChangeFreq",
        "closed by the sitemap spec",
    ),
    ("src/core/fts.rs:Weight", "A to D, closed by Postgres"),
    (
        "src/api/openapi/mod.rs:ParameterIn",
        "closed by the OpenAPI spec",
    ),
    (
        "src/core/query.rs:NullsOrder",
        "first or last, closed by SQL",
    ),
];

/// `file:EnumName` for every `pub enum` lacking `#[non_exhaustive]` that is
/// not in `CLOSED`.
fn exhaustive_public_enums() -> Vec<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut found = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read source");
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let Some(rest) = line.trim_start().strip_prefix("pub enum ") else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            // Walk up over the doc comments and attributes above the enum.
            let marked = lines[..i]
                .iter()
                .rev()
                .map(|l| l.trim())
                .take_while(|l| l.starts_with("#[") || l.starts_with("//") || l.ends_with(")]"))
                .any(|l| l.contains("non_exhaustive"));
            let rel = file.strip_prefix(&src).expect("under src");
            let rel = format!("src/{}", rel.to_string_lossy().replace('\\', "/"));
            let key = format!("{rel}:{name}");
            if !marked && !CLOSED.iter().any(|(k, _)| *k == key) {
                found.push(key);
            }
        }
    }
    found.sort();
    found
}

#[test]
fn public_enums_are_non_exhaustive() {
    let found = exhaustive_public_enums();
    assert!(
        found.is_empty(),
        "add #[non_exhaustive] to these public enums, or list them in CLOSED: {found:?}"
    );
}

#[test]
fn every_closed_entry_names_an_unmarked_enum() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (key, _why) in CLOSED {
        let (rel, name) = key.split_once(':').unwrap();
        let text = std::fs::read_to_string(root.join(rel))
            .unwrap_or_else(|_| panic!("CLOSED names a missing file `{rel}`"));
        let line = text
            .lines()
            .position(|l| l.trim_start().starts_with(&format!("pub enum {name}")))
            .unwrap_or_else(|| panic!("CLOSED names a missing enum `{key}`"));
        let marked = text
            .lines()
            .take(line)
            .collect::<Vec<_>>()
            .iter()
            .rev()
            .map(|l| l.trim())
            .take_while(|l| l.starts_with("#[") || l.starts_with("//"))
            .any(|l| l.contains("non_exhaustive"));
        assert!(
            !marked,
            "`{key}` is now #[non_exhaustive]; drop it from CLOSED"
        );
    }
}
