//! Backing test for `docs/stability.md` — the facts the promise names must match the code.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repo root")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

#[test]
fn the_msrv_on_the_page_is_the_workspace_rust_version() {
    let manifest = read("Cargo.toml");
    let msrv = manifest
        .lines()
        .find_map(|l| l.trim().strip_prefix("rust-version = \""))
        .and_then(|r| r.strip_suffix('"'))
        .expect("workspace rust-version");
    let page = read("docs/stability.md");
    assert!(
        page.contains(&format!("**Rust {msrv}**")),
        "docs/stability.md must state the MSRV as **Rust {msrv}**"
    );
}

#[test]
fn every_named_escape_hatch_exists() {
    let pool = read("crates/rustango/src/sql/pool.rs");
    for f in ["as_postgres", "as_mysql", "as_sqlite"] {
        assert!(
            pool.contains(&format!("pub fn {f}(")),
            "Pool::{f} is gone; update docs/stability.md"
        );
    }
    assert!(read("crates/rustango/src/sql/mod.rs").contains("pub use sqlx;"));
    let lib = read("crates/rustango/src/lib.rs");
    assert!(
        lib.contains("#[doc(hidden)]\npub mod __rt"),
        "`__rt` must stay hidden"
    );
}

#[test]
fn the_internal_features_named_on_the_page_exist() {
    let features = read("crates/rustango/Cargo.toml");
    for f in ["_axum", "_tera"] {
        assert!(
            features.contains(&format!("\n{f} ")),
            "feature {f} is gone; update docs/stability.md"
        );
    }
}
