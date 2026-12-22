//! After `migrate` + `migrate-tenants`, every model an admin lists has its
//! table, on every backend and tenant storage mode (#2360).

#![cfg(all(feature = "admin", feature = "tenancy", feature = "testkit"))]

use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use rustango::sql::Pool;
use tower::ServiceExt as _;

#[derive(Clone, Copy)]
enum Backend {
    #[cfg(feature = "postgres")]
    Postgres,
    #[cfg(feature = "mysql")]
    Mysql,
    #[cfg(feature = "sqlite")]
    Sqlite,
}

impl Backend {
    fn kind(self) -> &'static str {
        match self {
            #[cfg(feature = "postgres")]
            Self::Postgres => "postgres",
            #[cfg(feature = "mysql")]
            Self::Mysql => "mysql",
            #[cfg(feature = "sqlite")]
            Self::Sqlite => "sqlite",
        }
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

#[cfg(any(feature = "postgres", feature = "mysql"))]
type DbGuard = Option<scratch_db::ScratchDb>;
#[cfg(not(any(feature = "postgres", feature = "mysql")))]
type DbGuard = Option<()>;

/// A fresh database, its URL and its guard; `None` when the URL is unset.
async fn fresh(backend: Backend, tmp: &Path, tag: &str) -> Option<(Pool, String, DbGuard)> {
    let prefix = format!("rustango_t2360_{tag}");
    let (url, guard): (String, DbGuard) = match backend {
        #[cfg(feature = "sqlite")]
        Backend::Sqlite => {
            let db = tmp.join(format!("{prefix}.db"));
            (format!("sqlite:{}?mode=rwc", db.display()), None)
        }
        #[cfg(feature = "postgres")]
        Backend::Postgres => {
            let db =
                scratch_db::ScratchDb::create(&std::env::var("DATABASE_URL").ok()?, &prefix).await;
            (db.url().to_owned(), Some(db))
        }
        #[cfg(feature = "mysql")]
        Backend::Mysql => {
            let db = scratch_db::ScratchDb::create(&std::env::var("MYSQL_TEST_URL").ok()?, &prefix)
                .await;
            (db.url().to_owned(), Some(db))
        }
    };
    let _ = tmp;
    Some((Pool::connect(&url).await.expect("connect"), url, guard))
}

async fn send(router: &axum::Router, req: Request<Body>) -> (StatusCode, String) {
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

async fn get(router: &axum::Router, uri: &str) -> (StatusCode, String) {
    send(
        router,
        Request::builder().uri(uri).body(Body::empty()).unwrap(),
    )
    .await
}

/// A tenant admin over `pool`, mounted at `/a`.
fn tenant_admin(pool: Pool) -> axum::Router {
    rustango::admin::Builder::new(pool)
        .tenant_mode()
        .admin_prefix("/a")
        .build()
}

/// The tables the admin index links to.
fn listed_tables(index: &str) -> Vec<String> {
    // Tera escapes `/` in attribute values.
    let index = index.replace("&#x2F;", "/");
    let mut out: Vec<String> = index
        .split("href=\"/a/")
        .skip(1)
        .filter_map(|s| s.split('"').next())
        // `__audit` and `__docs` are admin pages, not tables.
        .filter(|t| !t.is_empty() && !t.contains('/') && !t.starts_with("__"))
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Every table the admin lists opens with a 200.
async fn assert_listed_tables_exist(router: &axum::Router, what: &str) -> Vec<String> {
    let (status, index) = get(router, "/").await;
    assert_eq!(status, StatusCode::OK, "{what}: index");
    let tables = listed_tables(&index);
    assert!(!tables.is_empty(), "{what}: the index lists no model");
    let mut missing = Vec::new();
    for t in &tables {
        let (status, _) = get(router, &format!("/{t}")).await;
        if status != StatusCode::OK {
            missing.push(format!("{t}: {status}"));
        }
    }
    assert!(
        missing.is_empty(),
        "{what}: listed tables that do not open: {missing:?}"
    );
    tables
}

/// Registry tables stay out of a tenant admin, also where a schema-mode
/// `search_path` would reach the registry's copy.
fn assert_no_registry_tables(listed: &[String]) {
    for t in [
        "rustango_translations",
        "rustango_admin_totp",
        "rustango_operator_totp",
    ] {
        assert!(!listed.iter().any(|l| l == t), "tenant admin lists {t}");
    }
}

/// The translations editor and export are registry-only: a 404 on a
/// tenant admin, and nothing reaches the registry's table.
async fn assert_no_translations_editor(router: &axum::Router, registry: &Pool) {
    let post = Request::post("/rustango_translations/editor")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("tr:en:greeting=pwned"))
        .unwrap();
    let (status, body) = send(router, post).await;
    let rows = rustango::i18n::db::all(registry).await.unwrap();
    assert!(rows.is_empty(), "registry translations written: {rows:?}");
    assert_eq!(status, StatusCode::NOT_FOUND, "POST editor: {body}");
    for uri in [
        "/rustango_translations/editor",
        "/rustango_translations/export.json",
    ] {
        let (status, body) = get(router, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "GET {uri}: {body}");
    }
}

/// The documented setup: registry `migrate`, an org, `migrate-tenants`.
async fn database_mode_tenant_admin(backend: Backend) {
    let tmp = tempfile::tempdir().unwrap();
    let Some((registry, _, _reg)) = fresh(backend, tmp.path(), "reg").await else {
        eprintln!("skipping — backend URL unset");
        return;
    };
    let (_, tenant_url, _ten) = fresh(backend, tmp.path(), "ten").await.unwrap();
    let dir = tmp.path().join("app/migrations");
    std::fs::create_dir_all(&dir).unwrap();
    rustango::tenancy::migrate_registry_pool(&registry, &dir)
        .await
        .expect("registry migrate");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = "t1".into();
        o.display_name = "t1".into();
        o.backend_kind = backend.kind().parse().unwrap();
        o.database_url = Some(tenant_url);
    });
    org.insert(&registry).await.unwrap();
    let tenant = match &registry {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => {
            let pools = rustango::tenancy::TenantPools::new(pg.clone());
            let r = rustango::tenancy::migrate_tenants_db(&pools, &dir, "").await;
            assert!(r.expect("tenants").all_ok());
            pools.scoped_pool(&org).await.unwrap()
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            let pools = rustango::tenancy::TenantPools::new(my.clone());
            let r = rustango::tenancy::migrate_tenants_db(&pools, &dir, "").await;
            assert!(r.expect("tenants").all_ok());
            pools.scoped_pool(&org).await.unwrap()
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => {
            let pools = rustango::tenancy::TenantPools::new(sq.clone());
            let r = rustango::tenancy::migrate_tenants_db(&pools, &dir, "").await;
            assert!(r.expect("tenants").all_ok());
            pools.scoped_pool(&org).await.unwrap()
        }
        _ => unreachable!("unhandled variant"),
    };
    assert_passkeys_on_tenant_only(&tenant, &registry).await;
    assert_jobs_on_tenant_only(&tenant, &registry).await;
    let router = tenant_admin(tenant);
    let listed = assert_listed_tables_exist(&router, "tenant admin").await;
    assert!(listed.iter().any(|t| t == "rustango_users"), "{listed:?}");
    assert_no_registry_tables(&listed);
    assert_no_passkey_admin(&router).await;
    assert_no_translations_editor(&router, &registry).await;

    // The registry holds the translations the tenant admin no longer lists.
    let registry_admin = rustango::admin::Builder::new(registry.clone())
        .registry_mode()
        .admin_prefix("/a")
        .build();
    let listed = assert_listed_tables_exist(&registry_admin, "registry admin").await;
    assert!(!listed.iter().any(|t| t == "rustango_users"), "{listed:?}");
    let (status, _) = get(&registry_admin, "/rustango_translations").await;
    assert_eq!(status, StatusCode::OK, "registry rustango_translations");
    let (status, _) = get(&registry_admin, "/rustango_orgs").await;
    assert_eq!(status, StatusCode::OK, "registry rustango_orgs");
    assert_no_passkey_admin(&registry_admin).await;
    // ...and serves the editor the tenant admin 404s.
    let (status, body) = get(&registry_admin, "/rustango_translations/editor").await;
    assert_eq!(status, StatusCode::OK, "registry editor: {body}");
}

/// A single-database `migrate` creates what its admin lists.
async fn single_database_admin(backend: Backend) {
    let tmp = tempfile::tempdir().unwrap();
    let Some((pool, _, _db)) = fresh(backend, tmp.path(), "one").await else {
        eprintln!("skipping — backend URL unset");
        return;
    };
    let dir = tmp.path().join("app/migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let mut out = Vec::new();
    rustango::manage::migrate::run_with_writer(&pool, &dir, ["migrate".to_owned()], &mut out)
        .await
        .expect("migrate");
    let router = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("/a")
        .build();
    // Registry-only tables are not created here, so not listed (#2365).
    let listed = assert_listed_tables_exist(&router, "single-database admin").await;
    // Shared system tables stay listed (#2365).
    for t in [
        "rustango_translations",
        "rustango_audit_log",
        "rustango_content_types",
    ] {
        assert!(listed.iter().any(|l| l == t), "{t} missing: {listed:?}");
    }
    assert!(!listed.iter().any(|t| t == "rustango_orgs"), "{listed:?}");
    let (status, _) = get(&router, "/rustango_orgs").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "rustango_orgs");
    assert_no_passkey_admin(&router).await;
    // `migrate` creates the passkey store sign-in reads (#2364).
    #[cfg(feature = "passkey")]
    rustango::auth::passkey::for_user(&pool, 1)
        .await
        .expect("passkey table");
    // ...and the job tables, so a queue needs no `ensure_table`.
    #[cfg(feature = "jobs-postgres")]
    rustango::jobs::DatabaseJobQueue::reclaim_stuck_jobs(&pool, std::time::Duration::ZERO)
        .await
        .expect("rustango_jobs");
}

/// Tenancy `migrate` creates the passkey store on the tenant, never the registry (#2364).
#[allow(unused_variables)]
async fn assert_passkeys_on_tenant_only(tenant: &Pool, registry: &Pool) {
    #[cfg(feature = "passkey")]
    {
        rustango::auth::passkey::for_user(tenant, 1)
            .await
            .expect("tenant passkey table");
        assert!(
            rustango::auth::passkey::for_user(registry, 1)
                .await
                .is_err(),
            "the registry holds a passkey table"
        );
    }
}

/// `migrate` creates the job tables on the tenant, never the registry.
#[allow(unused_variables)]
async fn assert_jobs_on_tenant_only(tenant: &Pool, registry: &Pool) {
    #[cfg(feature = "jobs-postgres")]
    {
        use rustango::jobs::DatabaseJobQueue;
        let zero = std::time::Duration::ZERO;
        DatabaseJobQueue::reclaim_stuck_jobs(tenant, zero)
            .await
            .expect("tenant rustango_jobs");
        DatabaseJobQueue::purge_failed_jobs(tenant, zero)
            .await
            .expect("tenant rustango_jobs_failed");
        assert!(
            matches!(
                DatabaseJobQueue::reclaim_stuck_jobs(registry, zero).await,
                Err(rustango::jobs::JobError::TableMissing { .. })
            ),
            "the registry holds a jobs table"
        );
    }
}

/// No admin serves passkeys: a row signs in as its `user_id` (#2364).
async fn assert_no_passkey_admin(router: &axum::Router) {
    let (status, _) = get(router, "/rustango_webauthn_credentials").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "rustango_webauthn_credentials"
    );
}

/// Each bootstrap table's `--dry-run` DDL creates it, and `migrate` then
/// takes the table as it is.
async fn bootstrap_previews_create_their_tables(backend: Backend) {
    let tmp = tempfile::tempdir().unwrap();
    let Some((pool, _, _db)) = fresh(backend, tmp.path(), "boot").await else {
        eprintln!("skipping — backend URL unset");
        return;
    };
    let dir = tmp.path().join("app/migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let manage = |args: &'static [&'static str]| {
        let (pool, dir) = (pool.clone(), dir.clone());
        async move {
            let mut out = Vec::new();
            let args = args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            rustango::manage::migrate::run_with_writer(&pool, &dir, args, &mut out)
                .await
                .map(|()| String::from_utf8(out).unwrap())
        }
    };
    let has_table = |t: &str| {
        let (pool, sql) = (pool.clone(), format!("SELECT 1 FROM {t} WHERE 1 = 0"));
        async move {
            rustango::sql::raw_execute_pool(&sql, Vec::new(), &pool)
                .await
                .is_ok()
        }
    };
    manage(&["migrate"]).await.expect("migrate");
    #[allow(unused_mut)]
    let mut tables = vec!["rustango_audit_log", "rustango_translations"];
    #[cfg(feature = "totp")]
    tables.extend(["rustango_admin_totp", "rustango_operator_totp"]);
    #[cfg(feature = "passkey")]
    tables.push("rustango_webauthn_credentials");
    #[cfg(feature = "jobs-postgres")]
    tables.extend([
        "rustango_jobs",
        "rustango_jobs_failed",
        "rustango_job_gate",
        "rustango_job_runs",
    ]);
    for t in &tables {
        rustango::sql::raw_execute_pool(&format!("DROP TABLE {t}"), Vec::new(), &pool)
            .await
            .expect("drop");
    }
    let out = manage(&["migrate", "--dry-run"]).await.expect("dry run");
    for t in &tables {
        assert!(!has_table(t).await, "the dry run created {t}");
        let header = format!("-- bootstrap {t} (idempotent)");
        let section = out
            .split(&header)
            .nth(1)
            .unwrap_or_else(|| panic!("no {header}:\n{out}"));
        let section = section.split("\n\n").next().unwrap();
        for stmt in section.split(";\n").map(|s| s.trim().trim_end_matches(';')) {
            if !stmt.is_empty() {
                rustango::sql::raw_execute_pool(stmt, Vec::new(), &pool)
                    .await
                    .unwrap_or_else(|e| panic!("{t}: {stmt}: {e}"));
            }
        }
        assert!(has_table(t).await, "the previewed DDL made no {t}");
    }
    manage(&["migrate"])
        .await
        .expect("migrate over the previewed tables");
    let out = manage(&["migrate", "--dry-run"]).await.expect("dry run");
    assert!(!out.contains("-- bootstrap"), "{out}");
}

/// A job table an older `ensure_table` made, without the later columns,
/// indexes or the dead-job table: `migrate` (engine v1) and `dbmigrate
/// apply` (engine v2) bring it up to date and keep its rows.
#[allow(unused_variables)]
async fn migrate_adopts_an_older_jobs_table(backend: Backend) {
    #[cfg(feature = "jobs-postgres")]
    for verb in [&["migrate"][..], &["dbmigrate", "apply"]] {
        use rustango::jobs::DatabaseJobQueue;
        let tmp = tempfile::tempdir().unwrap();
        let Some((pool, _, _db)) = fresh(backend, tmp.path(), "jobs").await else {
            eprintln!("skipping — backend URL unset");
            return;
        };
        // Engine v1 still runs where the server refuses engine v2 (MariaDB).
        if verb[0] == "dbmigrate"
            && rustango::testkit::matrix::Needs::EngineV2
                .unmet(&pool, "migrate_adopts_an_older_jobs_table (dbmigrate)")
                .await
        {
            continue;
        }
        let dir = tmp.path().join("app/migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let (id, json, now) = match pool.dialect().kind() {
            rustango::sql::DialectKind::Postgres => {
                ("BIGSERIAL PRIMARY KEY", "JSONB", "TIMESTAMPTZ")
            }
            rustango::sql::DialectKind::Mysql => (
                "BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY",
                "JSON",
                "DATETIME(6)",
            ),
            _ => ("INTEGER PRIMARY KEY AUTOINCREMENT", "TEXT", "TEXT"),
        };
        let name = if pool.dialect().kind() == rustango::sql::DialectKind::Mysql {
            "VARCHAR(255)"
        } else {
            "TEXT"
        };
        for sql in [
            format!(
                "CREATE TABLE rustango_jobs (id {id}, name {name} NOT NULL, payload {json} NOT NULL, \
                 attempt INTEGER NOT NULL DEFAULT 0, max_attempts INTEGER NOT NULL, \
                 run_at {now} NOT NULL, locked_at {now}, locked_by {name}, last_error TEXT, \
                 created_at {now} NOT NULL)"
            ),
            format!(
                "CREATE TABLE rustango_jobs_failed (id {id}, job_id BIGINT NOT NULL, \
                 name {name} NOT NULL, payload {json} NOT NULL, attempts INTEGER NOT NULL, \
                 error TEXT NOT NULL, failed_at {now} NOT NULL)"
            ),
            "INSERT INTO rustango_jobs (name, payload, max_attempts, run_at, created_at) \
             VALUES ('old', '{}', 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00')"
                .to_owned(),
        ] {
            rustango::sql::raw_execute_pool(&sql, Vec::new(), &pool)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let mut out = Vec::new();
        let args = verb.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        rustango::manage::migrate::run_with_writer(&pool, &dir, args, &mut out)
            .await
            .unwrap_or_else(|e| panic!("{verb:?}: {e}"));
        type Old = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i32>,
            Option<i32>,
        );
        let rows: Vec<Old> = rustango::sql::raw_query_pool(
            "SELECT name, queue_name, unique_key, limit_key, limit_max, budget FROM rustango_jobs",
            Vec::new(),
            &pool,
        )
        .await
        .unwrap_or_else(|e| panic!("{verb:?}: the columns were not added: {e}"));
        assert_eq!(
            rows,
            [("old".to_owned(), None, None, None, None, None)],
            "{verb:?}"
        );
        let gate: Vec<(i64,)> = rustango::sql::raw_query_pool(
            "SELECT COUNT(*) FROM rustango_job_gate WHERE id = 1",
            Vec::new(),
            &pool,
        )
        .await
        .unwrap_or_else(|e| panic!("{verb:?}: no rustango_job_gate: {e}"));
        assert_eq!(gate, [(1,)], "{verb:?}: the gate has no row");
        let unstarted: Vec<(i64,)> = rustango::sql::raw_query_pool(
            "SELECT COUNT(*) FROM rustango_jobs WHERE started_at IS NULL",
            Vec::new(),
            &pool,
        )
        .await
        .unwrap_or_else(|e| panic!("{verb:?}: no started_at: {e}"));
        assert_eq!(unstarted, [(1,)], "{verb:?}");
        DatabaseJobQueue::purge_runs(&pool, &rustango::jobs::RunHistory::new())
            .await
            .unwrap_or_else(|e| panic!("{verb:?}: no rustango_job_runs: {e}"));
        DatabaseJobQueue::purge_failed_jobs(&pool, std::time::Duration::ZERO)
            .await
            .unwrap_or_else(|e| panic!("{verb:?}: no rustango_jobs_failed: {e}"));
        type Dead = (Option<String>, Option<i32>, Option<i32>, Option<i32>);
        let dead: Vec<Dead> = rustango::sql::raw_query_pool(
            "SELECT limit_key, limit_max, max_attempts, budget FROM rustango_jobs_failed",
            Vec::new(),
            &pool,
        )
        .await
        .unwrap_or_else(|e| panic!("{verb:?}: no 0.98 columns on the dead jobs: {e}"));
        assert!(dead.is_empty());
    }
}

macro_rules! per_backend {
    ($($scenario:ident),* $(,)?) => {
        $(
            mod $scenario {
                #[cfg(feature = "postgres")]
                #[tokio::test]
                async fn postgres() {
                    super::$scenario(super::Backend::Postgres).await;
                }
                #[cfg(feature = "mysql")]
                #[tokio::test]
                async fn mysql() {
                    super::$scenario(super::Backend::Mysql).await;
                }
                #[cfg(feature = "sqlite")]
                #[tokio::test]
                async fn sqlite() {
                    super::$scenario(super::Backend::Sqlite).await;
                }
            }
        )*
    };
}

per_backend!(
    database_mode_tenant_admin,
    single_database_admin,
    bootstrap_previews_create_their_tables,
    migrate_adopts_an_older_jobs_table
);

/// The same on a schema-mode tenant, whose `search_path` also reaches `public`.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_mode_tenant_admin() {
    let tmp = tempfile::tempdir().unwrap();
    let Some((registry, registry_url, _db)) = fresh(Backend::Postgres, tmp.path(), "schema").await
    else {
        eprintln!("skipping — DATABASE_URL unset");
        return;
    };
    let dir = tmp.path().join("app/migrations");
    std::fs::create_dir_all(&dir).unwrap();
    rustango::tenancy::migrate_registry_pool(&registry, &dir)
        .await
        .expect("registry migrate");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = "t1".into();
        o.display_name = "t1".into();
        o.storage_mode = rustango::core::tenant::StorageMode::Schema;
        o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
        o.schema_name = Some("t1".into());
        o.database_url = None;
    });
    org.insert(&registry).await.unwrap();
    let pg = registry.as_postgres().expect("a Postgres pool");
    let pools = rustango::tenancy::TenantPools::new(pg.clone());
    let report = rustango::tenancy::migrate_tenants_pg(&pools, &dir, &registry_url)
        .await
        .expect("tenants");
    assert!(report.all_ok(), "{report:?}");
    let tenant = pools.scoped_pool(&org).await.unwrap();
    assert_passkeys_on_tenant_only(&tenant, &registry).await;
    assert_jobs_on_tenant_only(&tenant, &registry).await;
    let router = tenant_admin(tenant);
    let listed = assert_listed_tables_exist(&router, "schema-mode tenant admin").await;
    assert_no_registry_tables(&listed);
    assert_no_passkey_admin(&router).await;
    assert_no_translations_editor(&router, &registry).await;

    // `search_path` falls back to `public`, so a 200 alone can't show
    // the table is the tenant's own. No public introspection API exists.
    let in_t1: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 't1'",
    )
    .fetch_all(pg)
    .await
    .unwrap();
    let foreign: Vec<&String> = listed.iter().filter(|t| !in_t1.contains(t)).collect();
    assert!(
        foreign.is_empty(),
        "listed but not in schema t1: {foreign:?}"
    );
}

/// A passkey enrolled on one schema-mode tenant is not found on another (#2364).
#[cfg(all(feature = "postgres", feature = "passkey"))]
#[tokio::test]
async fn schema_mode_passkeys_stay_per_tenant() {
    let tmp = tempfile::tempdir().unwrap();
    let Some((registry, registry_url, _db)) = fresh(Backend::Postgres, tmp.path(), "pk").await
    else {
        eprintln!("skipping — DATABASE_URL unset");
        return;
    };
    let dir = tmp.path().join("app/migrations");
    std::fs::create_dir_all(&dir).unwrap();
    rustango::tenancy::migrate_registry_pool(&registry, &dir)
        .await
        .expect("registry migrate");
    let mut orgs = Vec::new();
    for slug in ["pa", "pb"] {
        let mut org = rustango::testkit::org_with(|o| {
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = rustango::core::tenant::StorageMode::Schema;
            o.backend_kind = rustango::core::tenant::BackendKind::Postgres;
            o.schema_name = Some(slug.into());
            o.database_url = None;
        });
        org.insert(&registry).await.unwrap();
        orgs.push(org);
    }
    let pools = rustango::tenancy::TenantPools::new(registry.as_postgres().unwrap().clone());
    let report = rustango::tenancy::migrate_tenants_pg(&pools, &dir, &registry_url)
        .await
        .expect("tenants");
    assert!(report.all_ok(), "{report:?}");
    let a = pools.scoped_pool(&orgs[0]).await.unwrap();
    let b = pools.scoped_pool(&orgs[1]).await.unwrap();
    rustango::auth::passkey::register(&a, 7, "cred-a", vec![1, 2, 3], 0, "laptop")
        .await
        .expect("enroll on tenant a");
    assert!(rustango::auth::passkey::by_credential_id(&a, "cred-a")
        .await
        .unwrap()
        .is_some());
    let on_b = rustango::auth::passkey::by_credential_id(&b, "cred-a").await;
    assert!(
        matches!(on_b, Ok(None)),
        "tenant b sees a's passkey: {on_b:?}"
    );
    assert!(
        rustango::auth::passkey::for_user(&registry, 7)
            .await
            .is_err(),
        "the registry holds a passkey table"
    );
}
