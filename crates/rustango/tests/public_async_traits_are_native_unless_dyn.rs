//! A public trait keeps `#[async_trait]` only when it is used as `dyn`.
//! Generic-only traits declare `fn .. -> impl Future + Send`: no Box per call.

use std::path::Path;

#[path = "support/rust_files.rs"]
mod rust_files;
use rust_files::rust_files;

/// `file:Trait` of public traits that keep `#[async_trait]`, with the `dyn` use.
const DYN_TRAITS: &[(&str, &str)] = &[
    (
        "src/auth/grants/source.rs:PermissionSource",
        "`GrantSource` holds `Arc<dyn PermissionSource>`, picked at runtime",
    ),
    (
        "src/cache/mod.rs:Cache",
        "shared as `BoxedCache` (`Arc<dyn Cache>`)",
    ),
    (
        "src/crypto/secrets.rs:Secrets",
        "shared as `BoxedSecrets` (`Arc<dyn Secrets>`)",
    ),
    (
        "src/dynmodel/router.rs:DynResolve",
        "`DynRouter` holds `Arc<dyn DynResolve>`",
    ),
    (
        "src/email/mod.rs:Mailer",
        "`Email::send` takes `&dyn Mailer`; apps hold `Arc<dyn Mailer>`",
    ),
    (
        "src/media/router.rs:MediaAuthorizer",
        "the router accepts `Arc<dyn MediaAuthorizer>` for a policy picked at runtime",
    ),
    (
        "src/storage/mod.rs:Storage",
        "shared as `BoxedStorage` (`Arc<dyn Storage>`)",
    ),
    (
        "src/storage/s3.rs:S3CredentialProvider",
        "`S3Storage` holds `Arc<dyn S3CredentialProvider>`",
    ),
    (
        "src/tenancy/auth_backends.rs:AuthBackend",
        "a backend chain is `Vec<BoxedBackend>` (`Arc<dyn AuthBackend>`)",
    ),
    (
        "src/tenancy/resolver.rs:OrgResolver",
        "`ChainResolver` and the tenant admin hold `dyn OrgResolver`",
    ),
    (
        "src/tenancy/secrets.rs:SecretsResolver",
        "the database pools and `ChainSecretsResolver` hold `dyn SecretsResolver`",
    ),
];

fn src_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// `file:Trait` for every `pub trait` under an `async_trait` attribute.
fn async_trait_public_traits() -> Vec<String> {
    let src = src_root();
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut found = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read source");
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let Some(rest) = line.trim_start().strip_prefix("pub trait ") else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            // Walk up over the doc comments and attributes above the trait.
            let marked = lines[..i]
                .iter()
                .rev()
                .map(|l| l.trim())
                .take_while(|l| l.starts_with("#[") || l.starts_with("//") || l.ends_with(")]"))
                .any(|l| l.starts_with("#[") && l.contains("async_trait"));
            if marked {
                let rel = file.strip_prefix(&src).expect("under src");
                found.push(format!(
                    "src/{}:{name}",
                    rel.to_string_lossy().replace('\\', "/")
                ));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn async_trait_only_on_dyn_used_public_traits() {
    let stray: Vec<String> = async_trait_public_traits()
        .into_iter()
        .filter(|k| !DYN_TRAITS.iter().any(|(d, _)| d == k))
        .collect();
    assert!(
        stray.is_empty(),
        "declare these with `fn .. -> impl Future<Output = T> + Send`, or list them \
         in DYN_TRAITS with their `dyn` use: {stray:?}"
    );
}

#[test]
fn every_dyn_entry_is_async_trait_and_used_as_dyn() {
    let marked = async_trait_public_traits();
    let mut files = Vec::new();
    rust_files(&src_root(), &mut files);
    let code: String = files
        .iter()
        .map(|f| std::fs::read_to_string(f).expect("read source"))
        .flat_map(|t| {
            t.lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .map(|l| format!("{l}\n"))
                .collect::<Vec<_>>()
        })
        .collect();
    for (key, _why) in DYN_TRAITS {
        assert!(
            marked.iter().any(|m| m == key),
            "`{key}` no longer carries #[async_trait]; drop it from DYN_TRAITS"
        );
        let name = key.split_once(':').unwrap().1;
        assert!(
            code.contains(&format!("dyn {name}>"))
                || code.contains(&format!("dyn {name},"))
                || code.contains(&format!("dyn {name})"))
                || code.contains(&format!("dyn {name};"))
                || code.contains(&format!("{name} + ?Sized")),
            "`{key}` is in DYN_TRAITS but no code uses it as `dyn`; make it native"
        );
    }
}
