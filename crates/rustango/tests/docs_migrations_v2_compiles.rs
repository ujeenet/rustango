//! Backing test for `docs/migrations-v2.md` — the embedded-migrations example.
//!
//! A compile gate: the page's `migrate_embedded_v2` call, with one folder per
//! app, must type-check against the real API.

use rustango::migrate::{migrate_embedded_v2, EmbeddedReport, MigrateError};
use rustango::sql::Pool;

#[allow(dead_code)]
async fn page_example(pool: &Pool) -> Result<EmbeddedReport, MigrateError> {
    migrate_embedded_v2(
        pool,
        &[
            rustango::embed_migrations!("./tests/migrations_fixture"),
            rustango::embed_migrations!("./tests/migrations_fixture"),
        ],
    )
    .await
}

#[test]
fn page_example_compiles() {
    let _ = page_example;
}
