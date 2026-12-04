//! `embed_migrations!` and `embed_static!`: compile-time file embedding.

use crate::rustango_root;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::LitStr;

pub(crate) fn expand_embed_static(input: TokenStream2) -> syn::Result<TokenStream2> {
    let lit: LitStr = syn::parse2(input)?;
    let manifest = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| {
        syn::Error::new(
            lit.span(),
            "embed_static! needs a Cargo build (CARGO_MANIFEST_DIR not set)",
        )
    })?;
    let root = std::path::Path::new(&manifest).join(lit.value());
    if !root.is_dir() {
        return Err(syn::Error::new(
            lit.span(),
            format!("embed_static!: {} is not a directory", root.display()),
        ));
    }
    let mut files = Vec::new();
    walk_static(&root, "", &mut files)
        .map_err(|e| syn::Error::new(lit.span(), format!("embed_static!: {e}")))?;
    files.sort();
    let entries = files.iter().map(|(rel, abs)| {
        quote! { (#rel, ::core::include_bytes!(#abs) as &'static [u8]) }
    });
    let root_path = rustango_root();
    Ok(quote! {
        #root_path::__rt::static_files::EmbeddedDir::__new(&[ #( #entries ),* ])
    })
}

/// `(relative path, absolute path)` of every non-hidden file under `dir`.
pub(crate) fn walk_static(
    dir: &std::path::Path,
    rel: &str,
    out: &mut Vec<(String, String)>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') {
            continue;
        }
        let path = if rel.is_empty() {
            name.to_owned()
        } else {
            format!("{rel}/{name}")
        };
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk_static(&entry.path(), &path, out)?;
        } else if kind.is_file() {
            let abs = entry.path().to_str().map(str::to_owned).ok_or_else(|| {
                std::io::Error::other(format!("{} is not UTF-8", entry.path().display()))
            })?;
            out.push((path, abs));
        }
    }
    Ok(())
}

/// An engine v2 file: a non-null top-level `engine` or `format`. Kept in
/// step with `rustango::migrate::engine` by `engine_marker_cases.json`.
pub(crate) fn is_engine_v2_file(json: &serde_json::Value) -> bool {
    ["engine", "format"]
        .iter()
        .any(|k| json.get(*k).is_some_and(|v| !v.is_null()))
}

/// An engine v2 entry: `id` is the file stem and `format` a positive integer.
pub(crate) fn check_v2_entry(
    json: &serde_json::Value,
    stem: &str,
    path: &std::path::Path,
) -> syn::Result<()> {
    let fail = |why: String| {
        Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            format!("embed_migrations!: {}: {why}", path.display()),
        ))
    };
    if json
        .get("format")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        == 0
    {
        return fail("`format` must be a positive integer".to_owned());
    }
    match json.get("id").and_then(|v| v.as_str()) {
        Some(id) if id == stem => Ok(()),
        Some(id) => fail(format!("`id` is `{id}` but the file stem is `{stem}`")),
        None => fail("an engine v2 file needs `id`".to_owned()),
    }
}

pub(crate) fn expand_embed_migrations(input: TokenStream2) -> syn::Result<TokenStream2> {
    // Default to "./migrations" if invoked without args.
    let path_str = if input.is_empty() {
        "./migrations".to_string()
    } else {
        let lit: LitStr = syn::parse2(input)?;
        lit.value()
    };

    let manifest = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| {
        syn::Error::new(
            proc_macro2::Span::call_site(),
            "embed_migrations! must be invoked during a Cargo build (CARGO_MANIFEST_DIR not set)",
        )
    })?;
    let abs = std::path::Path::new(&manifest).join(&path_str);

    let mut entries: Vec<(String, std::path::PathBuf)> = Vec::new();
    if abs.is_dir() {
        let read = std::fs::read_dir(&abs).map_err(|e| {
            syn::Error::new(
                proc_macro2::Span::call_site(),
                format!("embed_migrations!: cannot read {}: {e}", abs.display()),
            )
        })?;
        for entry in read.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            entries.push((stem.to_owned(), path));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    // Compile-time chain validation: read each migration's JSON,
    // pull `name` and `prev` (file-stem-keyed for the chain check),
    // and verify every `prev` points to another migration in the
    // slice. Mismatches between the file stem and the embedded
    // `name` field — and broken `prev` chains — fail at MACRO
    // EXPANSION time so a misshapen migration set never compiles.
    //
    // This is the v0.4 Slice 5 distinguisher: rustango's JSON
    // migrations + a Rust proc-macro that reads them is a combo no
    // other Rust web framework matches (Cot's are imperative Rust
    // code, Loco's are SeaORM up/down, Rwf's are raw SQL — none have
    // a static chain to validate).
    let mut chain_names: Vec<String> = Vec::with_capacity(entries.len());
    let mut prev_refs: Vec<(String, Option<String>)> = Vec::with_capacity(entries.len());
    let mut texts: Vec<String> = Vec::with_capacity(entries.len());
    let mut v2_files: Vec<String> = Vec::new();
    let mut v2_refs: Vec<(String, Vec<String>)> = Vec::new();
    for (stem, path) in &entries {
        let raw = std::fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(decode_text)
            .map_err(|e| {
                syn::Error::new(
                    proc_macro2::Span::call_site(),
                    format!(
                        "embed_migrations!: cannot read {} for chain validation: {e}",
                        path.display()
                    ),
                )
            })?;
        let json: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
            syn::Error::new(
                proc_macro2::Span::call_site(),
                format!(
                    "embed_migrations!: {} is not valid JSON: {e}",
                    path.display()
                ),
            )
        })?;
        if is_engine_v2_file(&json) {
            check_v2_entry(&json, stem, path)?;
            v2_files.push(path.display().to_string());
            v2_refs.push((
                stem.clone(),
                json.get("parents")
                    .and_then(|p| p.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
            ));
            texts.push(raw);
            continue;
        }
        let name = json
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                syn::Error::new(
                    proc_macro2::Span::call_site(),
                    format!(
                        "embed_migrations!: {} is missing the `name` field",
                        path.display()
                    ),
                )
            })?
            .to_owned();
        if name != *stem {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                format!(
                    "embed_migrations!: file stem `{stem}` does not match the migration's \
                     `name` field `{name}` — rename the file or fix the JSON",
                ),
            ));
        }
        let prev = json.get("prev").and_then(|v| v.as_str()).map(str::to_owned);
        chain_names.push(name.clone());
        prev_refs.push((name, prev));
        texts.push(raw);
    }

    if !v2_files.is_empty() && !chain_names.is_empty() {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            format!(
                "embed_migrations!: {} mixes engine v1 and engine v2 migration files; a project \
                 runs one engine (v2: {})",
                abs.display(),
                v2_files.join(", ")
            ),
        ));
    }
    // Engine v2: every parent is in the folder (the runtime loader checks the rest).
    let ids: std::collections::HashSet<&str> = v2_refs.iter().map(|(id, _)| id.as_str()).collect();
    for (id, parents) in &v2_refs {
        if let Some(p) = parents.iter().find(|p| !ids.contains(p.as_str())) {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                format!(
                    "embed_migrations!: `{id}` names parent `{p}`, which is not in {}",
                    abs.display()
                ),
            ));
        }
    }

    let name_set: std::collections::HashSet<&str> =
        chain_names.iter().map(String::as_str).collect();
    for (name, prev) in &prev_refs {
        if let Some(p) = prev {
            if !name_set.contains(p.as_str()) {
                return Err(syn::Error::new(
                    proc_macro2::Span::call_site(),
                    format!(
                        "embed_migrations!: broken migration chain — `{name}` declares \
                         prev=`{p}` but no migration with that name exists in {}",
                        abs.display()
                    ),
                ));
            }
        }
    }

    // The decoded text, so a BOM or UTF-16 file embeds as UTF-8;
    // `include_bytes!` keeps the file a rebuild input.
    let pairs: Vec<TokenStream2> = entries
        .iter()
        .zip(&texts)
        .map(|((name, path), text)| {
            let path_lit = path.display().to_string();
            quote! { (#name, {
                const _: &[u8] = ::core::include_bytes!(#path_lit);
                #text
            }) }
        })
        .collect();

    // A wrong path used to embed nothing silently; a deprecation use is
    // the only stable way for a proc macro to warn without breaking builds.
    let missing_warning = if abs.is_dir() {
        quote! {}
    } else {
        let note = format!(
            "embed_migrations!: directory {} does not exist; no migrations are embedded",
            abs.display()
        );
        quote! {
            #[deprecated(note = #note)]
            const __RUSTANGO_MIGRATIONS_DIR_MISSING: () = ();
            #[allow(clippy::let_unit_value)]
            let _ = __RUSTANGO_MIGRATIONS_DIR_MISSING;
        }
    };

    Ok(quote! {
        {
            #missing_warning
            const __RUSTANGO_EMBEDDED: &[(&'static str, &'static str)] = &[#(#pairs),*];
            __RUSTANGO_EMBEDDED
        }
    })
}

#[cfg(test)]
mod embed_migrations_tests {
    use super::*;

    fn expand(path: &str) -> String {
        expand_embed_migrations(quote! { #path })
            .expect("expansion failed")
            .to_string()
    }

    #[test]
    fn missing_dir_warns() {
        let out = expand("./no_such_migrations_dir");
        assert!(out.contains("deprecated"), "missing dir must warn:\n{out}");
        assert!(out.contains("no_such_migrations_dir"), "{out}");
    }

    #[test]
    fn existing_dir_does_not_warn() {
        let out = expand("./src");
        assert!(!out.contains("deprecated"), "{out}");
    }

    /// The cases `rustango::migrate::engine` is tested on too.
    #[test]
    fn engine_marker_matches_the_shared_cases() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../engine_marker_cases.json")).unwrap();
        for case in cases {
            let want = case["v2"].as_bool().unwrap();
            assert_eq!(is_engine_v2_file(&case["file"]), want, "{}", case["case"]);
        }
    }

    /// A temp folder holding `files`, for `expand_err`.
    fn folder(tag: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rustango_embed_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, body) in files {
            std::fs::write(dir.join(name), body).unwrap();
        }
        dir
    }

    const V1: &str =
        r#"{"name": "0001_initial", "created_at": "", "snapshot": {"tables": []}, "forward": []}"#;
    const V2: &str = r#"{"engine": 2, "format": 1, "id": "0002_add_bio", "operations": []}"#;

    fn expand_err(dir: &std::path::Path) -> String {
        let path = dir.display().to_string();
        let err = expand_embed_migrations(quote! { #path })
            .expect_err("must not compile")
            .to_string();
        let _ = std::fs::remove_dir_all(dir);
        err
    }

    #[test]
    fn embed_migrations_embeds_a_v2_folder() {
        let parent =
            r#"{"engine": 2, "format": 1, "id": "0001_initial", "parents": [], "operations": []}"#;
        let child = r#"{"engine": 2, "format": 1, "id": "0002_add_bio", "parents": ["0001_initial"], "operations": []}"#;
        let dir = folder(
            "v2",
            &[("0001_initial.json", parent), ("0002_add_bio.json", child)],
        );
        let out = expand(&dir.display().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.contains("\"0001_initial\"") && out.contains("\"0002_add_bio\""),
            "{out}"
        );
    }

    #[test]
    fn embed_migrations_checks_v2_id_and_parents() {
        let dir = folder("v2id", &[("0003_other.json", V2)]);
        let err = expand_err(&dir);
        assert!(err.contains("`id` is `0002_add_bio`"), "{err}");
        let orphan = r#"{"engine": 2, "format": 1, "id": "0002_add_bio", "parents": ["0001_gone"], "operations": []}"#;
        let dir = folder("v2parent", &[("0002_add_bio.json", orphan)]);
        let err = expand_err(&dir);
        assert!(err.contains("parent `0001_gone`"), "{err}");
    }

    #[test]
    fn embed_migrations_refuses_mixed_dir() {
        let dir = folder(
            "mixed",
            &[("0001_initial.json", V1), ("0002_add_bio.json", V2)],
        );
        let err = expand_err(&dir);
        assert!(err.contains("mixes engine v1 and engine v2"), "{err}");
    }
}

/// A migration file's text: a UTF-8 BOM dropped, UTF-16 LE / BE decoded by
/// its BOM. A copy of `rustango::text_file`'s decoder, which this crate
/// cannot depend on.
pub(crate) fn decode_text(bytes: Vec<u8>) -> Result<String, String> {
    fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Result<String, String> {
        if !bytes.len().is_multiple_of(2) {
            return Err("odd-length UTF-16".into());
        }
        let units = bytes.chunks_exact(2).map(|c| unit([c[0], c[1]]));
        char::decode_utf16(units)
            .collect::<Result<String, _>>()
            .map_err(|e| e.to_string())
    }
    match bytes.as_slice() {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => {
            let mut bytes = bytes;
            if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
                bytes.drain(..3);
            }
            String::from_utf8(bytes).map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
mod decode_text_tests {
    use super::decode_text;

    #[test]
    fn a_bom_or_utf16_migration_decodes() {
        let text = r#"{"name": "0001_é"}"#;
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend(text.bytes());
        let mut le = vec![0xFF, 0xFE];
        le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let mut be = vec![0xFE, 0xFF];
        be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        for bytes in [text.as_bytes().to_vec(), bom, le, be] {
            assert_eq!(decode_text(bytes).unwrap(), text);
        }
        assert!(decode_text(vec![0xFF, 0xFE, 0x41]).is_err());
    }
}
