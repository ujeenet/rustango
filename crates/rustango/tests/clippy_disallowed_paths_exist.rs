//! Every `disallowed-methods` path in `clippy.toml` names a real function.
//! Clippy ignores a path that resolves to nothing, so a moved module
//! would silently switch the lint off.

use std::path::Path;

/// `rustango::a::b::f` → the source of module `a::b` and `f`.
fn module_source(src: &Path, path: &str) -> Option<(String, String)> {
    let mut parts: Vec<&str> = path.split("::").collect();
    let name = parts.pop()?.to_owned();
    if parts.first() != Some(&"rustango") {
        return None;
    }
    let rel = parts[1..].join("/");
    let candidates = if rel.is_empty() {
        vec![src.join("lib.rs")]
    } else {
        vec![src.join(format!("{rel}.rs")), src.join(&rel).join("mod.rs")]
    };
    let text = candidates
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())?;
    Some((text, name))
}

#[test]
fn every_disallowed_method_path_exists() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let toml = std::fs::read_to_string(root.join("clippy.toml")).expect("read clippy.toml");
    let paths: Vec<&str> = toml
        .split("path = \"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert!(!paths.is_empty(), "found no `path = \"…\"` in clippy.toml");
    let src = root.join("src");
    let missing: Vec<&str> = paths
        .iter()
        .copied()
        .filter(|p| {
            module_source(&src, p).is_none_or(|(text, name)| {
                !text.contains(&format!("pub fn {name}("))
                    && !text.contains(&format!("pub fn {name}<"))
            })
        })
        .collect();
    assert!(
        missing.is_empty(),
        "clippy.toml names functions that do not exist: {missing:?}"
    );
}
