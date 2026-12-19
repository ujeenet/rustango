//! The guide's Step 14 code, in every language, is the code this example
//! compiles and `auth_flow.rs` runs. No database needed.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn read(p: impl AsRef<Path>) -> String {
    std::fs::read_to_string(p.as_ref()).unwrap_or_else(|e| panic!("{}: {e}", p.as_ref().display()))
}

/// The ```rust fences between `from` and the next `## ` heading.
fn rust_blocks(page: &str, from: &str) -> Vec<String> {
    let start = page.find(from).unwrap_or_else(|| panic!("no `{from}`"));
    let rest = &page[start + from.len()..];
    let section = &rest[..rest.find("\n## ").unwrap_or(rest.len())];
    section
        .split("```rust\n")
        .skip(1)
        .map(|b| b[..b.find("\n```").expect("closed fence")].to_owned())
        .collect()
}

/// `block`'s non-empty lines appear in `file`, in order.
fn contained(block: &str, file: &str) -> bool {
    let mut lines = file.lines().map(str::trim);
    block
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .all(|want| lines.any(|have| have == want))
}

fn sources() -> Vec<(String, String)> {
    ["src/blog/auth.rs", "src/blog/models.rs", "src/blog/urls.rs", "src/urls.rs", "src/main.rs", "src/post_view_set.rs"]
        .iter()
        .map(|f| (f.to_string(), read(root().join(f))))
        .collect()
}

fn assert_in_sources(blocks: &[String], what: &str) {
    let sources = sources();
    for block in blocks {
        assert!(
            sources.iter().any(|(_, text)| contained(block, text)),
            "{what}: this block matches no example source file:\n{block}"
        );
    }
}

const PAGES: [(&str, &str); 4] = [
    ("", "## Step 14:"),
    ("de/", "## Schritt 14:"),
    ("es/", "## Paso 14:"),
    ("fr/", "## Étape 14 :"),
];

#[test]
fn step_14_code_is_the_example_code_in_every_language() {
    let docs = root().join("../../../../docs");
    let en = rust_blocks(&read(docs.join("getting-started.md")), PAGES[0].1);
    assert!(en.len() >= 8, "found only {} Step 14 blocks", en.len());
    assert_in_sources(&en, "docs/getting-started.md");
    for (dir, heading) in &PAGES[1..] {
        let page = read(docs.join(format!("{dir}getting-started.md")));
        assert_eq!(rust_blocks(&page, heading), en, "docs/{dir}getting-started.md Step 14 code differs from English");
    }
}

#[test]
fn the_login_handler_on_the_passwords_page_is_the_example_one() {
    let docs = root().join("../../../../docs");
    for (dir, _) in PAGES {
        let page = read(docs.join(format!("{dir}auth-passwords.md")));
        let block: Vec<String> = page
            .split("```rust\n")
            .skip(1)
            .map(|b| b[..b.find("```").expect("closed fence")].trim_end().to_owned())
            .filter(|b| b.contains("pub async fn login("))
            .collect();
        assert_eq!(block.len(), 1, "docs/{dir}auth-passwords.md");
        // Its imports are a subset of `auth.rs`'s; the handler itself is verbatim.
        let body = block[0][block[0].find("/// `POST /api/login`").unwrap()..].to_owned();
        assert_in_sources(&[body], &format!("docs/{dir}auth-passwords.md"));
    }
}

const STEP_15: [(&str, &str); 4] = [
    ("", "## Step 15:"),
    ("de/", "## Schritt 15:"),
    ("es/", "## Paso 15:"),
    ("fr/", "## Étape 15 :"),
];

const STEP_16: [(&str, &str); 4] = [
    ("", "## Step 16:"),
    ("de/", "## Schritt 16:"),
    ("es/", "## Paso 16:"),
    ("fr/", "## Étape 16 :"),
];

const STEP_18: [(&str, &str); 4] = [
    ("", "## Step 18:"),
    ("de/", "## Schritt 18:"),
    ("es/", "## Paso 18:"),
    ("fr/", "## Étape 18 :"),
];

/// Step 15 shows the whole `main.rs`; apart from the middleware it is the
/// example's, including the commented `with_trusted_proxies` line.
#[test]
fn step_15_main_rs_is_the_same_in_every_language_and_keeps_the_proxy_line() {
    let docs = root().join("../../../../docs");
    let en = rust_blocks(&read(docs.join("getting-started.md")), STEP_15[0].1);
    assert_eq!(en.len(), 1, "Step 15 has one Rust block: the whole main.rs");
    let proxy = r#"// .with_trusted_proxies(["10.0.0.0/8"])?"#;
    assert!(en[0].contains(proxy));
    assert!(read(root().join("src/main.rs")).contains(proxy));
    for (dir, heading) in &STEP_15[1..] {
        let page = read(docs.join(format!("{dir}getting-started.md")));
        assert_eq!(rust_blocks(&page, heading), en, "docs/{dir}getting-started.md Step 15 code differs from English");
    }
}

/// Step 16's tests build their own in-memory database the way `auth_flow.rs` does.
#[test]
fn step_16_tests_open_a_private_database_in_every_language() {
    let docs = root().join("../../../../docs");
    let en = rust_blocks(&read(docs.join("getting-started.md")), STEP_16[0].1);
    assert_eq!(en.len(), 1, "Step 16 has one Rust block");
    let flow = read(root().join("tests/auth_flow.rs"));
    for want in [
        r#"Pool::connect("sqlite::memory:")"#,
        "rustango::migrate::apply_all(&pool)",
    ] {
        assert!(en[0].contains(want), "Step 16 lacks `{want}`");
        assert!(flow.contains(want), "auth_flow.rs lacks `{want}`");
    }
    for (dir, heading) in &STEP_16[1..] {
        let page = read(docs.join(format!("{dir}getting-started.md")));
        assert_eq!(rust_blocks(&page, heading), en, "docs/{dir}getting-started.md Step 16 code differs from English");
    }
}

/// What Step 18 says the generated Dockerfile does, the example's Dockerfile does.
#[test]
fn step_18_describes_the_dockerfile_it_ships() {
    let dockerfile = read(root().join("Dockerfile"));
    for want in [
        "FROM rust:1-bookworm AS builder",
        "FROM debian:bookworm-slim",
        "COPY migrations /app/migrations",
        "COPY config /app/config",
        "USER 10001",
        "ENV RUSTANGO_ENV=prod",
        "EXPOSE 8080",
        "http://127.0.0.1:8080/health",
    ] {
        assert!(dockerfile.contains(want), "Dockerfile lacks `{want}`");
    }
    assert!(!dockerfile.contains("COPY templates"), "the guide says the image does not copy templates/");
    let docs = root().join("../../../../docs");
    for (dir, _) in STEP_18 {
        let page = read(docs.join(format!("{dir}getting-started.md")));
        for want in ["rust:1-bookworm", "debian:bookworm-slim", "COPY templates /app/templates", "EnvironmentFile=/etc/myblog.env", "ExecStart=/opt/myblog/myblog"] {
            assert!(page.contains(want), "docs/{dir}getting-started.md Step 18 lacks `{want}`");
        }
    }
}
