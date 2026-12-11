//! A framework router serves whichever tenant backend is mounted.
//!
//! A router whose handler takes `Tenant<Postgres>` answers 500 to a SQLite
//! or MySQL tenant in a multi-backend build. Handlers take
//! `TenantScope` (any backend) or a `TenantArg` the router picks; the
//! `_for::<DB>` variants name their backend. A real exception goes in
//! `ALLOWED` with its reason.

use std::path::Path;

/// `(file, line text, why)` allowed to name a fixed backend.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "tenancy/extractors/tenant.rs",
        "impl Tenant<sqlx::Postgres> {",
        "per-backend impl; the SQLite and MySQL twins sit beside it",
    ),
    (
        "tenancy/extractors/tenant.rs",
        "FromRequestParts<S> for Tenant<sqlx::Postgres>",
        "per-backend extractor; the SQLite and MySQL twins sit beside it",
    ),
    (
        "tenancy/extractors/mounted.rs",
        "Pg(&'a Arc<TenantContext<sqlx::Postgres>>),",
        "the Postgres variant of the any-backend dispatcher",
    ),
    (
        "tenancy/extractors/mounted.rs",
        "pick!(Pg, TenantContext<sqlx::Postgres>);",
        "the Postgres arm of the any-backend dispatcher",
    ),
    (
        "tenancy/extractors/mounted.rs",
        "copy!(TenantContext<sqlx::Postgres>);",
        "the Postgres arm of the any-backend context copy",
    ),
];

/// Code that pins a handler or router to one backend.
const PINNED: &[&str] = &[
    "_for::<sqlx::Postgres>",
    "Tenant<sqlx::Postgres>",
    "TenantContext<sqlx::Postgres>",
    "Tenant<Postgres>",
    "TenantContext<Postgres>",
];

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

#[test]
fn no_framework_router_is_pinned_to_one_backend() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 100, "walked {} files", files.len());
    let mut found = Vec::new();
    for file in files {
        let rel = file.strip_prefix(&src).unwrap().display().to_string();
        let text = std::fs::read_to_string(&file).unwrap();
        for (n, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") || !PINNED.iter().any(|p| code.contains(p)) {
                continue;
            }
            let allowed = ALLOWED
                .iter()
                .any(|(f, l, _)| *f == rel && code.contains(l));
            if !allowed {
                found.push(format!("src/{rel}:{}: {code}", n + 1));
            }
        }
    }
    assert!(
        found.is_empty(),
        "these pin a handler to the fixed tenant backend; take `TenantScope` \
         (or a `TenantArg` the router picks) so SQLite and MySQL tenants work in a \
         build that also has postgres, or add them to ALLOWED with a reason:\n{}",
        found.join("\n")
    );
}
