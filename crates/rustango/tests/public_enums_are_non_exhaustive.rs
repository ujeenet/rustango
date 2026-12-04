//! Every public enum is `#[non_exhaustive]`, so adding a variant later is
//! not a breaking change. A closed enum goes in `CLOSED` with the reason.
//!
//! The same holds for public config-like structs with all-public fields
//! (see `CONFIG_SUFFIXES`): adding a field must not break a struct literal.
//! A struct that stays literal-constructible goes in `OPEN_STRUCTS`.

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
        "src/tenancy/pools.rs:NoSchemaPool",
        "uninhabited: an empty match proves a MySQL or SQLite pool is never schema-mode",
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

/// Name endings of structs users fill in to configure the framework.
const CONFIG_SUFFIXES: &[&str] = &[
    "Config",
    "Settings",
    "Options",
    "Opts",
    "Params",
    "Policy",
    "Limits",
    "Spec",
    "Request",
    "Layer",
    "Patch",
    "Filter",
    "Perms",
    "Throttle",
    "Provider",
    "Intent",
    "Payload",
    "Session",
    // Persisted or wire structs users build by hand.
    "Email",
    "Attachment",
    "WebhookEvent",
    "OAuth2Flow",
    "Message",
];

/// `file:Name` of config-named structs that stay literal-constructible.
const OPEN_STRUCTS: &[(&str, &str)] = &[
    (
        "src/admin/list_filters.rs:AdminListFilter",
        "static registry entry built by admin macros in user crates",
    ),
    (
        "src/api/openapi/mod.rs:OAuth2Flow",
        "OpenAPI spec data users build and match on",
    ),
    (
        "src/api/openapi/mod.rs:OpenApiSpec",
        "OpenAPI spec data users build and match on",
    ),
    (
        "src/auth/sso/policy/models.rs:SsoTenantPolicy",
        "model row built by the derive",
    ),
    (
        "src/auth/sso/provider.rs:SsoProvider",
        "model row built by the derive",
    ),
    (
        "src/tenancy/sso.rs:SharedSsoProvider",
        "model row built by the derive",
    ),
    (
        "src/core/query.rs:ColumnFilter",
        "query IR the derive and users build field by field",
    ),
    (
        "src/core/query.rs:CtFilter",
        "query IR the derive and users build field by field",
    ),
    (
        "src/mcp/types.rs:JsonRpcRequest",
        "JSON-RPC wire shape, closed by the spec",
    ),
    (
        "src/templates/extensions.rs:TemplateFilter",
        "registry entry built by `register_template_filter!`",
    ),
    (
        "src/tenancy/provision_webhook.rs:ProvisionPayload",
        "webhook body the framework builds and receivers deserialize",
    ),
];

/// Every `pub struct` that all of whose fields are `pub`, whose name ends in
/// a `CONFIG_SUFFIXES` entry, lacks `#[non_exhaustive]` and is not allowed.
fn exhaustive_config_structs() -> Vec<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut found = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read source");
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let Some(rest) = line.trim_start().strip_prefix("pub struct ") else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !CONFIG_SUFFIXES.iter().any(|s| name.ends_with(s)) || !line.trim_end().ends_with('{')
            {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            let field_indent = " ".repeat(indent + 4);
            let (mut public, mut other) = (0, 0);
            for body in &lines[i + 1..] {
                if body.len() > indent
                    && body[..indent].trim().is_empty()
                    && body[indent..].starts_with('}')
                {
                    break;
                }
                let Some(f) = body.strip_prefix(field_indent.as_str()) else {
                    continue;
                };
                if f.starts_with(' ') || f.starts_with('#') || f.starts_with("//") {
                    continue;
                }
                let decl = f.strip_prefix("pub ").unwrap_or(f);
                let is_field = decl
                    .split_once(':')
                    .is_some_and(|(n, _)| n.chars().all(|c| c.is_alphanumeric() || c == '_'));
                if !is_field {
                    continue;
                }
                if f.starts_with("pub ") && !f.starts_with("pub(") {
                    public += 1;
                } else {
                    other += 1;
                }
            }
            if public == 0 || other > 0 {
                continue;
            }
            let marked = lines[..i]
                .iter()
                .rev()
                .map(|l| l.trim())
                .take_while(|l| l.starts_with("#[") || l.starts_with("//") || l.ends_with(")]"))
                .any(|l| l.contains("non_exhaustive"));
            let rel = file.strip_prefix(&src).expect("under src");
            let key = format!("src/{}:{name}", rel.to_string_lossy().replace('\\', "/"));
            if !marked && !OPEN_STRUCTS.iter().any(|(k, _)| *k == key) {
                found.push(key);
            }
        }
    }
    found.sort();
    found
}

#[test]
fn config_structs_are_non_exhaustive() {
    let found = exhaustive_config_structs();
    assert!(
        found.is_empty(),
        "add #[non_exhaustive] (plus Default/new and with_setters!) to these config structs, \
         or list them in OPEN_STRUCTS: {found:?}"
    );
}

#[test]
fn every_open_struct_entry_names_an_unmarked_struct() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (key, _why) in OPEN_STRUCTS {
        let (rel, name) = key.split_once(':').unwrap();
        let text = std::fs::read_to_string(root.join(rel))
            .unwrap_or_else(|_| panic!("OPEN_STRUCTS names a missing file `{rel}`"));
        let lines: Vec<&str> = text.lines().collect();
        let at = lines
            .iter()
            .position(|l| l.trim_start().starts_with(&format!("pub struct {name} ")))
            .unwrap_or_else(|| panic!("OPEN_STRUCTS names a missing struct `{key}`"));
        let marked = lines[..at]
            .iter()
            .rev()
            .map(|l| l.trim())
            .take_while(|l| l.starts_with("#[") || l.starts_with("//"))
            .any(|l| l.contains("non_exhaustive"));
        assert!(
            !marked,
            "`{key}` is now #[non_exhaustive]; drop it from OPEN_STRUCTS"
        );
    }
}
