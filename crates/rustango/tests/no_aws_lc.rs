//! TLS is rustls on ring. `aws-lc-*` builds C code and breaks distroless and
//! cross builds, and reqwest 0.13 pulls it in by default. The lockfile holds
//! every feature's graph, so this covers `--all-features`.

#[test]
fn no_aws_lc_in_the_lockfile() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut found = Vec::new();
    for lock in [
        root.join("Cargo.lock"),
        root.join("crates/rustango/examples/cookbook_blog/Cargo.lock"),
    ] {
        let Ok(text) = std::fs::read_to_string(&lock) else {
            continue;
        };
        for name in ["aws-lc-rs", "aws-lc-sys"] {
            if text.contains(&format!("name = \"{name}\"")) {
                found.push(format!("{name} in {}", lock.display()));
            }
        }
    }
    assert!(found.is_empty(), "aws-lc crept back in: {found:?}");
}
