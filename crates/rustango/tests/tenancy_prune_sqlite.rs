#![cfg(all(feature = "sqlite", feature = "tenancy"))]
//! `prune` in a tenancy project runs tenant prunables on the tenants, never
//! on the registry, and takes `--tenant` / `--registry`.

use rustango::orm::prunable::Prunable;
use rustango::query::QuerySet;
use rustango::sql::{sqlx, Auto};
use rustango::tenancy::TenantPools;
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "tpr_note")]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub age: i64,
}

impl Prunable for Note {
    fn prune_queryset() -> QuerySet<Self> {
        QuerySet::<Self>::default().filter("age__gt", 10_i64)
    }
}
rustango::register_prunable!(Note);

async fn run(
    pools: &TenantPools<sqlx::Sqlite>,
    url: &str,
    dir: &std::path::Path,
    args: &[&str],
) -> Result<String, String> {
    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools,
        url,
        dir,
        rustango::testkit::routed_args(args),
        &mut buf,
    )
    .await
    .map(|()| String::from_utf8_lossy(&buf).into_owned())
    .map_err(|e| e.to_string())
}

#[tokio::test]
async fn prune_runs_tenant_models_on_the_tenants() {
    let tmp = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let raw = rustango::sql::SqlitePool::connect(&url).await.unwrap();
    let pools = TenantPools::<sqlx::Sqlite>::new(raw.clone());
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let run = |args: &'static [&'static str]| run(&pools, &url, &dir, args);
    run(&["migrate-registry"]).await.expect("registry");
    let db = tmp.path().join("acme.db");
    let db_url = format!("sqlite://{}?mode=rwc", db.display());
    let mut buf = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        &pools,
        &url,
        &dir,
        rustango::testkit::routed_args(&[
            "create-tenant",
            "acme",
            "--mode",
            "database",
            "--backend",
            "sqlite",
            "--database-url",
            &db_url,
        ]),
        &mut buf,
    )
    .await
    .expect("create the tenant");
    let tenant = rustango::sql::SqlitePool::connect(&db_url).await.unwrap();
    for sql in [
        "CREATE TABLE tpr_note (id INTEGER PRIMARY KEY, age INTEGER NOT NULL)",
        "INSERT INTO tpr_note (age) VALUES (1), (20), (30)",
    ] {
        sqlx::query(sql).execute(&tenant).await.unwrap();
    }
    let left = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tpr_note")
            .fetch_one(&tenant)
            .await
            .unwrap()
    };

    let out = run(&["prune", "--pretend"]).await.expect("pretend");
    assert!(
        out.contains("tenant acme:") && out.contains("tpr_note: 2 row(s)"),
        "{out}"
    );
    assert_eq!(left().await, 3, "--pretend deleted");
    let out = run(&["prune", "--registry"]).await.expect("registry only");
    assert!(!out.contains("tpr_note"), "{out}");

    for (args, want) in [
        (&["prune", "--tenant", "nope"][..], "not found"),
        (&["prune", "--registry", "--tenant", "acme"], "pass one"),
        (&["prune", "--bogus"], "--bogus"),
        (&["prune", "--except", "tpr_nte"], "tpr_nte"),
    ] {
        let err = run(args).await.expect_err(&args.join(" "));
        assert!(err.contains(want), "{args:?}: {err}");
    }
    assert_eq!(left().await, 3);

    let out = run(&["prune", "--tenant", "acme", "--batch", "1"])
        .await
        .expect("one tenant");
    assert!(out.contains("deleted 2 row(s)"), "{out}");
    assert_eq!(left().await, 1);
    run(&["prune"]).await.expect("every tenant");
    tenant.close().await;
    raw.close().await;
}
