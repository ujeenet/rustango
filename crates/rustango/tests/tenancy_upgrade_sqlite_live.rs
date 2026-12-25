#![cfg(all(feature = "sqlite", feature = "tenancy", feature = "testkit"))]
//! A registry made by an older rustango: the app says what to run, and
//! migrating brings the registry and its tenants up to date.
//! SQLite only: `tenancy::upgrade` tests the reads on every database.

use rustango::core::tenant::{BackendKind, Org};
use rustango::sql::{sqlx, Pool};
use rustango::tenancy::TenantPools;

struct Site {
    dir: tempfile::TempDir,
    url: String,
    raw: rustango::sql::SqlitePool,
}

impl Site {
    /// A registry with the database-mode tenant `acme`, on `engine`.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("reg.db").display());
        let raw = rustango::sql::SqlitePool::connect(&url).await.unwrap();
        std::fs::create_dir_all(dir.path().join("migrations")).unwrap();
        let site = Self { dir, url, raw };
        site.run(&["dbmigrate", "apply"]).await.expect("registry");
        let db = site.tenant_url();
        site.run(&[
            "create-tenant",
            "acme",
            "--mode",
            "database",
            "--database-url",
            &db,
        ])
        .await
        .expect("create the tenant");
        site
    }

    fn tenant_url(&self) -> String {
        format!(
            "sqlite://{}?mode=rwc",
            self.dir.path().join("acme.db").display()
        )
    }

    async fn run(&self, args: &[&str]) -> Result<String, String> {
        let mut buf: Vec<u8> = Vec::new();
        let pools = TenantPools::<sqlx::Sqlite>::new(self.raw.clone());
        let done = rustango::tenancy::manage::run_with_writer(
            &pools,
            &self.url,
            &self.dir.path().join("migrations"),
            rustango::testkit::routed_args(args),
            &mut buf,
        )
        .await;
        let out = String::from_utf8_lossy(&buf).into_owned();
        done.map(|()| out.clone())
            .map_err(|e| format!("{e}\n{out}"))
    }

    async fn sql(&self, sql: &'static str) {
        sqlx::query(sql).execute(&self.raw).await.unwrap();
    }

    /// The registry as a rustango before 0.96 left it.
    async fn age(&self) {
        self.sql("ALTER TABLE rustango_orgs DROP COLUMN login_generation")
            .await;
        self.sql(
            "DELETE FROM __rustango_system_v2 WHERE app = 'rustango_tenancy_org_login_generation'",
        )
        .await;
    }

    async fn acme(&self) -> Org {
        use rustango::sql::FetcherPool as _;
        Org::objects()
            .fetch(&Pool::Sqlite(self.raw.clone()))
            .await
            .expect("orgs")
            .remove(0)
    }
}

/// The fleet reads the tenants before it migrates the registry.
#[tokio::test]
async fn an_old_registry_migrates_with_its_tenants() {
    let site = Site::new().await;
    site.age().await;
    site.run(&["dbmigrate", "apply"]).await.expect("upgrade");
    assert_eq!(site.acme().await.login_generation, 0);
}

/// An old row can say `postgres`, the column's default, on a SQLite registry.
#[tokio::test]
async fn a_tenant_row_takes_the_backend_of_its_database() {
    let site = Site::new().await;
    site.sql("UPDATE rustango_orgs SET backend_kind = 'postgres'")
        .await;
    site.run(&["dbmigrate", "apply"]).await.expect("upgrade");
    assert_eq!(site.acme().await.backend_kind, BackendKind::Sqlite);
}

/// The same on engine v1, whose tenants have their own runner.
#[tokio::test]
async fn engine_v1_takes_the_backend_of_the_database_too() {
    let site = Site::new().await;
    site.sql("UPDATE rustango_orgs SET backend_kind = 'postgres'")
        .await;
    let pools = TenantPools::<sqlx::Sqlite>::new(site.raw.clone());
    let dir = tempfile::tempdir().unwrap();
    rustango::tenancy::migrate::migrate_tenants_dyn(&pools, dir.path(), &site.url)
        .await
        .expect("migrate the tenants");
    assert_eq!(site.acme().await.backend_kind, BackendKind::Sqlite);
}

#[tokio::test]
async fn repair_tenant_corrects_a_wrong_backend() {
    for args in [
        &["repair-tenant", "acme"][..],
        &["repair-tenant", "acme", "--backend", "sqlite"],
    ] {
        let site = Site::new().await;
        site.sql("UPDATE rustango_orgs SET backend_kind = 'postgres'")
            .await;
        let out = site.run(args).await.expect("repair");
        assert!(out.contains("backend_kind is now `sqlite`"), "{out}");
        assert_eq!(site.acme().await.backend_kind, BackendKind::Sqlite);
        // A right row is never moved to another backend.
        let err = site
            .run(&["repair-tenant", "acme", "--backend", "mysql"])
            .await
            .unwrap_err();
        assert!(err.contains("reads as `sqlite`"), "{err}");
    }
}

/// A tenant whose database really is another backend is not touched.
#[tokio::test]
async fn a_tenant_on_another_backend_stays_refused() {
    let site = Site::new().await;
    site.sql(
        "UPDATE rustango_orgs SET backend_kind = 'postgres', \
         database_url = 'postgres://u:p@127.0.0.1:1/acme'",
    )
    .await;
    let err = site.run(&["dbmigrate", "apply"]).await.unwrap_err();
    assert!(err.contains("tenant acme: failed"), "{err}");
    assert_eq!(site.acme().await.backend_kind, BackendKind::Postgres);
}

/// Starting on an old registry names the command to run, not a column.
#[tokio::test]
async fn starting_on_an_old_registry_says_to_migrate() {
    let site = Site::new().await;
    site.age().await;
    let started =
        rustango::server::Builder::from_pool(site.raw.clone(), site.url.clone(), "app.test")
            .into_router()
            .await;
    let err = started.err().expect("must not start").to_string();
    assert!(
        err.contains("run `migrate`") && err.contains("login_generation"),
        "{err}"
    );
}
