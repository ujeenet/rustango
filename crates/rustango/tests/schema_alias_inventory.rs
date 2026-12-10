//! Refusals over the whole model inventory: one table name takes one
//! schema, and engine v2 refuses a managed model in another database on
//! every database verb and at boot.

#![cfg(all(feature = "sqlite", feature = "tenancy"))]

use rustango::sql::{Auto, SchemaAliasError};
use rustango::Model;

/// Managed, in the tenant's `warehouse` sibling: engine v2 cannot place it.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sai_far", schema = "warehouse")]
pub struct Far {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

/// `sai_kinds` in `warehouse` here ...
#[derive(Model, Debug, Clone)]
#[rustango(table = "sai_kinds", schema = "warehouse", managed = false)]
pub struct Kind {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

/// ... and in the own database here: two places under one name.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sai_kinds", managed = false)]
pub struct KindLocal {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

#[test]
fn install_refuses_one_table_in_two_schemas() {
    let rule = rustango::tenancy::SchemaAliasRule::new(
        r"(?P<prefix>deep_[0-9a-f]{12})_web",
        rustango::tenancy::NoTenant::Error,
        [("warehouse", "{prefix}_dw")],
    )
    .unwrap();
    let e = rustango::tenancy::install_schema_aliases(rule).unwrap_err();
    assert!(
        matches!(&e, SchemaAliasError::TwoSchemas { table, model, other, .. }
            if table == "sai_kinds" && model == "Kind" && other == "KindLocal"),
        "{e:?}"
    );
}

/// A v2 project: one empty migration.
fn v2_project(root: &std::path::Path) -> std::path::PathBuf {
    let dir = root.join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("0001_initial.json"),
        r#"{"app": "project", "engine": 2, "format": 1, "id": "0001_initial", "target": "tenant",
            "operations": []}"#,
    )
    .unwrap();
    dir
}

#[tokio::test]
async fn engine_v2_apply_refuses_a_model_in_another_database() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path());
    let url = format!("sqlite:{}?mode=rwc", tmp.path().join("db.sqlite").display());
    let pool = rustango::sql::Pool::connect(&url).await.unwrap();
    for verb in ["apply", "status"] {
        let e = rustango::manage::migrate::run_with_writer(
            &pool,
            &dir,
            ["dbmigrate".to_owned(), verb.to_owned()],
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("schema aliases need engine v1") && e.contains("sai_far"),
            "{verb}: {e}"
        );
    }
}

#[cfg(all(feature = "runserver", feature = "config"))]
#[test]
fn engine_v2_boot_refuses_a_model_in_another_database() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path());
    let mut s = rustango::config::Settings::default();
    s.database.url = Some(format!(
        "sqlite:{}?mode=rwc",
        tmp.path().join("db.sqlite").display()
    ));
    // `Cli`'s serve future is not `Send`: a runtime of its own.
    let e = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                rustango::manage::Cli::new()
                    .with_settings(&s)
                    .bind("127.0.0.1:0")
                    .migrations_dir(dir)
                    .run_with_args(vec!["runserver".into()]),
            )
            .await
        })
        .expect("boot must refuse, not serve")
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("schema aliases need engine v1") && e.contains("sai_far"),
        "{e}"
    );
}

/// Fleet boot runs the registry and every tenant without the verb router.
#[tokio::test]
async fn engine_v2_fleet_refuses_a_model_in_another_database() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = v2_project(tmp.path());
    let url = format!(
        "sqlite:{}?mode=rwc",
        tmp.path().join("reg.sqlite").display()
    );
    let pool = rustango::sql::sqlx::SqlitePool::connect(&url)
        .await
        .unwrap();
    let e =
        rustango::server::Builder::<rustango::sql::sqlx::Sqlite>::from_pool(pool, url, "localhost")
            .migrate(&dir)
            .await
            .err()
            .expect("the fleet run must refuse")
            .to_string();
    assert!(
        e.contains("schema aliases need engine v1") && e.contains("sai_far"),
        "{e}"
    );
}
