//! The shipped system files match today's models. `RUSTANGO_WRITE_SYSTEM=1`
//! rewrites them (and `files.rs`); a build with every feature checks them.

#[cfg(all(
    feature = "admin",
    feature = "admin-sso",
    feature = "admin-staff",
    feature = "mcp",
    feature = "media",
    feature = "passkey",
    feature = "sso",
    feature = "tenancy",
    feature = "totp"
))]
use super::gen;
use super::*;
use serde_json::Value;
use std::collections::BTreeSet;
#[cfg(all(
    feature = "admin",
    feature = "admin-sso",
    feature = "admin-staff",
    feature = "mcp",
    feature = "media",
    feature = "passkey",
    feature = "sso",
    feature = "tenancy",
    feature = "totp"
))]
use std::fs;
use std::path::Path;

#[cfg(all(
    feature = "tenancy",
    feature = "admin",
    feature = "sso",
    feature = "admin-sso",
    feature = "admin-staff",
    feature = "media",
    feature = "passkey",
    feature = "mcp",
    feature = "totp"
))]
#[test]
fn shipped_system_files_match_the_models() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/migrate/v2/system");
    let generated = gen::generate().unwrap();
    if std::env::var_os("RUSTANGO_WRITE_SYSTEM").is_some() {
        let mut index = String::from("&[\n");
        for (app, stem, text) in &generated {
            fs::create_dir_all(dir.join(app)).unwrap();
            fs::write(dir.join(app).join(format!("{stem}.json")), text).unwrap();
            index.push_str(&format!(
                "    (\"{app}\", \"{stem}\", include_str!(\"{app}/{stem}.json\")),\n"
            ));
        }
        index.push_str("]\n");
        fs::write(dir.join("files.rs"), index).unwrap();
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

/// A backfilled column ships as adopt (no default, nullable), default, copy,
/// NOT NULL: SQLite refuses the default on ADD, PG/MySQL would stamp every
/// old row, and a row an old writer inserts after the copy needs the default.
#[cfg(all(feature = "tenancy", feature = "admin"))]
#[test]
fn backfilled_columns_add_bare_then_default_then_copy_then_not_null() {
    for (app, table) in [
        ("rustango_auth_joined", "rustango_users"),
        ("rustango_admin_joined", "rustango_admin_users"),
    ] {
        let (_, _, text) = FILES.iter().find(|(a, _, _)| *a == app).expect(app);
        let v: Value = serde_json::from_str(text).unwrap();
        let ops = v["operations"].as_array().unwrap();
        let kinds: Vec<&str> = ops.iter().map(|o| o["op"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            ["adopt_column", "alter_column", "data_sql", "alter_column"],
            "{app}"
        );
        let add = &ops[0]["column"];
        assert_eq!(add["column"], "joined_at", "{app}");
        assert_eq!(add["nullable"], true, "{app}: {add}");
        assert!(
            add.get("default").is_none() && add.get("portable_default").is_none(),
            "{app}: the add carries a default: {add}"
        );
        assert_eq!(ops[1]["changes"]["portable_default"]["to"], "now", "{app}");
        assert!(ops[1]["changes"].get("nullable").is_none(), "{app}");
        let up = ops[2]["up"]["any"].as_str().unwrap();
        assert!(
            up.contains("{{c:created_at}}") && up.contains(table),
            "{app}: {up}"
        );
        assert_eq!(
            ops[3]["changes"],
            serde_json::json!({"nullable": {"from": true, "to": false}}),
            "{app}"
        );
    }
}

/// The staff chain makes its four tables after the admin users, then seeds
/// the managed `staff` role: one statement per op, after every table.
#[cfg(feature = "admin-staff")]
#[test]
fn the_staff_chain_seeds_its_role_after_its_tables() {
    let (_, _, text) = FILES
        .iter()
        .find(|(a, _, _)| *a == "rustango_admin_staff")
        .expect("rustango_admin_staff");
    let v: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        v["depends_on"],
        serde_json::json!(["rustango_admin_user:0001_initial"])
    );
    let ops = v["operations"].as_array().unwrap();
    let kinds: Vec<&str> = ops.iter().map(|o| o["op"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "adopt_table",
            "adopt_table",
            "adopt_table",
            "adopt_table",
            "data_sql",
            "data_sql"
        ]
    );
    let role = ops[4]["up"]["any"].as_str().unwrap();
    assert!(
        !role.contains(';') && role.contains("WHERE NOT EXISTS"),
        "{role}"
    );
    {
        let op = &ops[5];
        for b in ["postgres", "mysql", "sqlite"] {
            let up = op["up"][b].as_str().unwrap();
            assert!(!up.contains(';'), "one statement per op: {up}");
            assert!(
                up.contains("WHERE NOT EXISTS") || up.contains("AND NOT EXISTS"),
                "{up}"
            );
            // MySQL's collation folds case: the name compares byte for byte.
            assert_eq!(b == "mysql", up.contains("AS BINARY"), "{b}: {up}");
        }
    }
    let access = ops[5]["up"]["postgres"].as_str().unwrap();
    assert!(access.contains("= TRUE"), "only the managed role: {access}");
}

/// Deployed ledgers store these ids: a rename here is a new app.
const SHIPPED_APPS: &[&str] = &[
    "rustango_admin_joined",
    "rustango_admin_sso",
    "rustango_admin_staff",
    "rustango_admin_user",
    "rustango_audit",
    "rustango_auth_joined",
    "rustango_contenttypes",
    "rustango_contenttypes_natural_key",
    "rustango_media",
    "rustango_media_collection",
    "rustango_media_tag",
    "rustango_sso",
    "rustango_sso_link",
    "rustango_sso_policy_models",
    "rustango_sso_policy_pages",
    "rustango_sso_provider",
    "rustango_sso_provider_pages",
    "rustango_sso_signup_approval",
    "rustango_tenancy_agents",
    "rustango_tenancy_auth",
    "rustango_tenancy_auth_backends",
    "rustango_tenancy_auth_registry",
    "rustango_tenancy_db_server_registry",
    "rustango_tenancy_org_host_registry",
    "rustango_tenancy_org_login_generation",
    "rustango_tenancy_org_registry",
    "rustango_tenancy_permissions",
    "rustango_tenancy_provision_store_registry",
    "rustango_tenancy_role_managed",
    "rustango_tenancy_siblings_registry",
    "rustango_tenancy_sso_pending_signups",
    "rustango_tenancy_sso_registry",
    "rustango_tenancy_sso_registry_central",
    "rustango_tenancy_sso_registry_pages",
    "rustango_tenancy_sso_signup_approval_registry",
    "rustango_tenancy_tenant_database_app",
    "rustango_tenancy_used_jti_registry",
    "rustango_tenancy_user_totp",
];

/// Checksums deployed ledgers hold for each `0001_initial`: a shipped file
/// never changes; a model change ships a new file or app.
const SHIPPED_CHECKSUMS: &[(&str, &str)] = &[
    (
        "rustango_admin_joined",
        "f9df7f2c1c86bb3ce185675773a70a7ec9b7ca195f03106a09209c98db2df8f3",
    ),
    (
        "rustango_admin_sso",
        "1964a19e3e3ca653651c14eeab056ee2b12ec8029caed592805f9209b841643f",
    ),
    (
        "rustango_admin_staff",
        "ff564dfc65d1859188652ce43918c992fc895b7fc48a3482f4281cd2342349ef",
    ),
    (
        "rustango_admin_user",
        "ca28f716778999bd43bc16554539fcab78c1a5833ea78ca651c27cb9e25f3831",
    ),
    (
        "rustango_audit",
        "384a670612f8bee9aaafd08f97d833543a29df1094da417ba7dcf56b4bfa98f1",
    ),
    (
        "rustango_auth_joined",
        "46de3993ed07165de254f30e823b9c4a1304885e75a4e8689ac0ac3b290b55ed",
    ),
    (
        "rustango_contenttypes",
        "f34bf4dc8a253ca710d3b6816495902397b1ee06ccfd8482a59ef0aeaafd8d16",
    ),
    (
        "rustango_contenttypes_natural_key",
        "9f088e024fb1e99b9be7e7de7c10945e3109f8d6494533543d7ec31f39743f94",
    ),
    (
        "rustango_media",
        "09a874bf44599bb5f527ab6b62f39036dca209cb4c152ae0ed4d31785b82cea8",
    ),
    (
        "rustango_media_collection",
        "24425e8cd3711546a10076df3e99995b642f31d09338a446261fee544044da5c",
    ),
    (
        "rustango_media_tag",
        "3e71fecc3892174957085773771bf79064617592808c69c48df856a2c0437038",
    ),
    (
        "rustango_sso",
        "547ec9cf7601c350fa67e41d5e5c40b9391d881bc9eed589ac2aa4596d0721e4",
    ),
    (
        "rustango_sso_link",
        "ccff9d601fd18630b302b45499fc8bda35ab03fb0662971d1da4b11f4d867306",
    ),
    (
        "rustango_sso_policy_models",
        "022e6ed208a1ba587ed04a21f5aca3c31b1b504f99df66bebcbbc3433ff52a0f",
    ),
    (
        "rustango_sso_policy_pages",
        "94e12e5b09e2613a79eaea536776e617b2d6dbe1b234f042f5decd77bee6c156",
    ),
    (
        "rustango_sso_provider",
        "1db8da9e3f194f12c05d00106de707bf3e30f331d7fe7e0883619d126b8317e0",
    ),
    (
        "rustango_sso_provider_pages",
        "21c6e4dc8e98dde01d2e0b6101d20afb9fae2cc95dd34cf8f4c00685031fb5de",
    ),
    (
        "rustango_sso_signup_approval",
        "7dc404058c49e314aa5a9f9a7e47c21c13f6ca29fafe71be925f947a76a81a3e",
    ),
    (
        "rustango_tenancy_agents",
        "70dad37b4da604d885e66061a4867b9a3adc546962501d9df86a7d73ece1036b",
    ),
    (
        "rustango_tenancy_auth",
        "07a454a9198c8301ca17d9a89b77e018c765f7d4f50eabfb01877c16850c539f",
    ),
    (
        "rustango_tenancy_auth_backends",
        "8ede0a54c3377b2a2d07bb4f5a6a424d043b33d3b914cebde2e71e4e206b9c46",
    ),
    (
        "rustango_tenancy_auth_registry",
        "4c225ff82130ec5451a31876a13a8afd7f2cc7a8b47a479cd494b5da08793467",
    ),
    (
        "rustango_tenancy_db_server_registry",
        "9ceac04e701bc4ccd9068d699ddee97b3489b4f9726b89ffd66ecda2ef4a4f23",
    ),
    (
        "rustango_tenancy_org_host_registry",
        "32ed641d6f0cba923c7aef68eea87a115f4a5cbf7a44f6a85dc574f294447177",
    ),
    (
        "rustango_tenancy_org_login_generation",
        "d84f090d5f213d63bfaa4db061bb3d6b457a82fec55a3b5e5fbfea0f646be13b",
    ),
    (
        "rustango_tenancy_org_registry",
        "b938529d874b4d66bf3925d69b1521ffc2c434d94485510305afe29a3749b9d3",
    ),
    (
        "rustango_tenancy_permissions",
        "4d93e54cc3be07464d9fe5ee9d41fa9b43893c4606e1392cc121c15d2a0f5852",
    ),
    (
        "rustango_tenancy_provision_store_registry",
        "ec946c6de93fdcb7aae6628d6473d53d07909bbe5e728d3a16542542afeec1fc",
    ),
    (
        "rustango_tenancy_role_managed",
        "4f520256798370e92b24b93d2929988830b7ca02b61bee766cdbcb29ce1f536f",
    ),
    (
        "rustango_tenancy_sso_pending_signups",
        "d8bb6162facd72b47b392a5dc85a3e39d9fa3860baba32367f354723114faeab",
    ),
    (
        "rustango_tenancy_sso_registry",
        "9b913ceb13ba27e56439f1ad71b5f226aa6c185a3c55e97318c6f8087c194f79",
    ),
    (
        "rustango_tenancy_sso_registry_central",
        "90e9633012524bb4ab8ee18e7f07cdbe5843c5fda9fa71f4f091734c25dd35c4",
    ),
    (
        "rustango_tenancy_sso_registry_pages",
        "b33ef72315a03ee2ca4f560c2a6e5ccfbccb8905df04f5e38f3e1cdf4c992c5b",
    ),
    (
        "rustango_tenancy_sso_signup_approval_registry",
        "099977280a2085ae378c0ab06adc1fdf476e4ffc4c795e861973fab8e28451e6",
    ),
    (
        "rustango_tenancy_used_jti_registry",
        "1343371b5bc704ff224fa859083957bd7fdd3d02bd9d2bc8f5350ee9d216e69d",
    ),
    (
        "rustango_tenancy_user_totp",
        "672b92534eee8380eee9352a263da0804cc754c704d915aec6a637074e2b650f",
    ),
];

#[test]
fn shipped_system_files_never_change() {
    let mut drift = Vec::new();
    for (app, stem, text) in FILES {
        let path = Path::new("system").join(app).join(format!("{stem}.json"));
        let sum = super::super::load::load_file(&path, text).unwrap().checksum;
        let frozen = SHIPPED_CHECKSUMS.iter().find(|(a, _)| a == app);
        if frozen.is_some_and(|(_, s)| *s != sum) {
            drift.push(format!("(\"{app}\", \"{sum}\"),"));
        }
    }
    let missing: Vec<&str> = SHIPPED_CHECKSUMS
        .iter()
        .map(|(a, _)| *a)
        .filter(|a| !FILES.iter().any(|(f, _, _)| f == a))
        .collect();
    assert!(
        drift.is_empty() && missing.is_empty(),
        "changed: {drift:#?}; gone: {missing:?}"
    );
}

#[test]
fn shipped_system_app_ids_never_change() {
    let shipped: BTreeSet<&str> = FILES.iter().map(|(a, _, _)| *a).collect();
    let frozen: BTreeSet<&str> = SHIPPED_APPS.iter().copied().collect();
    assert_eq!(shipped, frozen);
}

/// A new framework model needs a frozen app id, not one from its module.
#[cfg(all(
    feature = "tenancy",
    feature = "admin",
    feature = "sso",
    feature = "admin-sso",
    feature = "admin-staff",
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
            crate::migrate::library::TableOwner::is_framework(s.table) && s.managed && !s.is_view
        })
        .map(|s| s.table)
        .filter(|t| gen::app_id(t).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "add these tables to APP_IDS: {missing:?}"
    );
}

/// No framework table is placed, so every shipped file stays format 1 and
/// op v 1: an older release in a rolling deploy reads them all.
#[test]
fn shipped_system_files_are_format_1() {
    for (app, _, text) in FILES {
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!(v["format"], 1, "{app}");
        for op in v["operations"].as_array().unwrap() {
            assert_eq!(op["v"], 1, "{app}: {op}");
        }
    }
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
    let apps: BTreeSet<String> = files().unwrap().into_iter().map(|l| l.file.app).collect();
    assert!(apps.contains("rustango_sso"), "{apps:?}");
    assert!(apps.contains("rustango_admin_sso"), "{apps:?}");
}
