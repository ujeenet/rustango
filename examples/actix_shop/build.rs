//! Joins the Rust blocks of `docs/actix-web.md` into one file, in page order,
//! as the page tells its reader to do.

use std::path::Path;

const PAGE: &str = "../../docs/actix-web.md";

fn main() {
    println!("cargo:rerun-if-changed={PAGE}");
    let page = std::fs::read_to_string(PAGE).expect("read docs/actix-web.md");

    let mut code = String::new();
    let mut blocks = 0;
    let mut rest = page.as_str();
    while let Some(start) = rest.find("\n```rust\n") {
        let body = &rest[start + "\n```rust\n".len()..];
        let end = body.find("\n```").expect("a closed code block");
        // Step 3 shows the first lines of `main` early; Step 6 has them again.
        if !body.starts_with("// The first lines of `main`") {
            code.push_str(&body[..=end]);
            blocks += 1;
        }
        rest = &body[end..];
    }
    assert!(blocks >= 5, "found only {blocks} Rust blocks in {PAGE}");

    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    std::fs::write(Path::new(&out).join("shop.rs"), code).expect("write shop.rs");
}
