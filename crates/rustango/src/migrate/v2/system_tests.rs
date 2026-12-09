//! The shipped system files match today's models. `RUSTANGO_WRITE_SYSTEM=1`
//! rewrites them (and `files.rs`); a build with every feature checks them.

use super::*;

#[cfg(all(
    feature = "tenancy",
    feature = "admin",
    feature = "sso",
    feature = "admin-sso",
    feature = "media",
    feature = "passkey",
    feature = "mcp",
    feature = "totp"
))]
#[test]
fn shipped_system_files_match_the_models() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/migrate/v2/system");
    let generated = super::gen::generate().unwrap();
    if std::env::var_os("RUSTANGO_WRITE_SYSTEM").is_some() {
        let mut index = String::from("&[\n");
        for (app, stem, text) in &generated {
            std::fs::create_dir_all(dir.join(app)).unwrap();
            std::fs::write(dir.join(app).join(format!("{stem}.json")), text).unwrap();
            index.push_str(&format!(
                "    (\"{app}\", \"{stem}\", include_str!(\"{app}/{stem}.json\")),\n"
            ));
        }
        index.push_str("]\n");
        std::fs::write(dir.join("files.rs"), index).unwrap();
        return;
    }
    let shipped: Vec<(String, String, String)> = FILES
        .iter()
        .map(|(a, s, t)| ((*a).to_owned(), (*s).to_owned(), (*t).to_owned()))
        .collect();
    assert_eq!(
        shipped.len(),
        generated.len(),
        "run with RUSTANGO_WRITE_SYSTEM=1 to regenerate"
    );
    for (s, g) in shipped.iter().zip(&generated) {
        assert_eq!(s, g, "run with RUSTANGO_WRITE_SYSTEM=1 to regenerate");
    }
}

/// Deployed ledgers store these ids: a rename here is a new app.
const SHIPPED_APPS: &[&str] = &[
    "rustango_admin_sso",
    "rustango_admin_user",
    "rustango_audit",
    "rustango_contenttypes",
    "rustango_contenttypes_natural_key",
    "rustango_media",
    "rustango_media_collection",
    "rustango_media_tag",
    "rustango_sso",
    "rustango_sso_link",
    "rustango_sso_policy_models",
    "rustango_sso_provider",
    "rustango_tenancy_agents",
    "rustango_tenancy_auth",
    "rustango_tenancy_auth_backends",
    "rustango_tenancy_auth_registry",
    "rustango_tenancy_db_server_registry",
    "rustango_tenancy_org_host_registry",
    "rustango_tenancy_org_registry",
    "rustango_tenancy_permissions",
    "rustango_tenancy_provision_store_registry",
    "rustango_tenancy_sso_registry",
    "rustango_tenancy_used_jti_registry",
];

#[test]
fn shipped_system_app_ids_never_change() {
    let shipped: std::collections::BTreeSet<&str> = FILES.iter().map(|(a, _, _)| *a).collect();
    let frozen: std::collections::BTreeSet<&str> = SHIPPED_APPS.iter().copied().collect();
    assert_eq!(shipped, frozen);
}

/// A new framework model needs a frozen app id, not one from its module.
#[cfg(all(
    feature = "tenancy",
    feature = "admin",
    feature = "sso",
    feature = "admin-sso",
    feature = "media",
    feature = "passkey",
    feature = "mcp",
    feature = "totp"
))]
#[test]
fn every_framework_table_has_a_system_app_id() {
    let missing: Vec<&str> = inventory::iter::<crate::core::ModelEntry>
        .into_iter()
        .map(|e| e.schema)
        .filter(|s| {
            s.table.starts_with(super::super::make::FRAMEWORK_PREFIX) && s.managed && !s.is_view
        })
        .map(|s| s.table)
        .filter(|t| super::gen::app_id(t).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "add these tables to APP_IDS: {missing:?}"
    );
}

/// Every shipped file loads and the whole system project replays.
#[test]
fn shipped_system_files_load() {
    let files = files().unwrap();
    let _ = files.len();
}

/// The SSO email columns exist in every build, so a dependency turning
/// `sso` on never changes which system apps run.
#[cfg(feature = "tenancy")]
#[test]
fn email_column_apps_run_without_the_sso_features() {
    let apps: std::collections::BTreeSet<String> =
        files().unwrap().into_iter().map(|l| l.file.app).collect();
    assert!(apps.contains("rustango_sso"), "{apps:?}");
    assert!(apps.contains("rustango_admin_sso"), "{apps:?}");
}
