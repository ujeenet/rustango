//! Purging a tenant with an extra host deletes the Org on every backend.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

#[cfg(feature = "postgres")]
use rustango::core::tenant::StorageMode;
use rustango::core::tenant::{BackendKind, Org};
use rustango::core::Column as _;
#[cfg(feature = "media")]
use rustango::media::{Media, MediaManager, SaveOpts};
#[cfg(feature = "postgres")]
use rustango::sql::sqlx::PgConnection;
#[cfg(feature = "postgres")]
use rustango::sql::PgPool;
#[cfg(all(feature = "media", feature = "sqlite"))]
use rustango::sql::SqlitePool;
use rustango::sql::{FetcherPool as _, Pool};
#[cfg(all(feature = "media", feature = "sqlite"))]
use rustango::storage::StorageError;
#[cfg(feature = "media")]
use rustango::storage::{BoxedStorage, InMemoryStorage, StorageRegistry};
use rustango::tenancy::decommission::{decommission, Action, Report};
#[cfg(all(feature = "media", feature = "sqlite"))]
use rustango::tenancy::provision_store::events_since;
use rustango::tenancy::provision_store::{ProvisioningRun, RunKind};
use rustango::tenancy::{OrgHost, TenancyError, TenantPools};
use rustango::{sql, testkit, tri_dialect_test};
#[cfg(feature = "media")]
use serde_json::json;
#[cfg(feature = "postgres")]
use std::future::Future;
use std::process;
#[cfg(all(feature = "media", feature = "sqlite"))]
use std::sync::atomic;
#[cfg(feature = "media")]
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "postgres")]
#[path = "support/reconnecting_pod.rs"]
mod reconnecting_pod;
#[cfg(feature = "postgres")]
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;

async fn setup(pool: &Pool) {
    // Shared registry tables: create what is missing, never drop them.
    testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
}

/// The registry URL the Postgres matrix pool connects to.
#[cfg(feature = "postgres")]
fn registry_url() -> String {
    rustango::testkit::matrix::Backend::Postgres
        .url()
        .expect("DATABASE_URL")
}

async fn purge_on(pool: &Pool, slug: &str) -> Result<Report, TenancyError> {
    let action = Action::Purge {
        purge_database: true,
    };
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => decommission(&TenantPools::new(p.clone()), slug, action).await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => decommission(&TenantPools::new(p.clone()), slug, action).await,
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => decommission(&TenantPools::new(p.clone()), slug, action).await,
        _ => unreachable!("unhandled variant"),
    }
}

async fn tenant_with_host(pool: &Pool, tag: &str) -> (String, i64) {
    let slug = format!("purge-{tag}-{}", process::id());
    let mut org = testkit::org_with(|o| {
        o.slug = slug.clone();
        o.display_name = slug.clone();
        // A database-mode org with a non-Postgres backend drops nothing;
        // the registry side is what this suite is about.
        o.backend_kind = BackendKind::Sqlite;
        o.database_url = Some("sqlite::memory:".into());
    });
    org.save(pool).await.expect("insert org");
    let id = *org.id.get().expect("org id");
    let mut host = OrgHost::new(id, format!("{slug}.example.test"));
    host.save(pool).await.expect("insert host");
    (slug, id)
}

async fn purge_deletes_org_with_extra_host(pool: &Pool) {
    let (slug, id) = tenant_with_host(pool, "host").await;
    let report = purge_on(pool, &slug).await.expect("purge");
    assert!(report.row_deleted);
    let orgs: Vec<Org> = Org::objects()
        .where_(Org::slug.eq(slug.clone()))
        .fetch(pool)
        .await
        .unwrap();
    assert!(orgs.is_empty(), "Org row survived the purge");
    let hosts: Vec<OrgHost> = OrgHost::objects()
        .where_(OrgHost::org_id.eq(id))
        .fetch(pool)
        .await
        .unwrap();
    assert!(hosts.is_empty(), "host rows survived the purge");
}

/// A purge leaves no run linked to the org, so none can resume it.
async fn purge_unlinks_its_unsucceeded_runs(pool: &Pool) {
    use rustango::tenancy::provision_store as store;
    let (slug, id) = tenant_with_host(pool, "runs").await;
    let run = store::open_run(pool, &slug, "database", "sqlite", None, None, None)
        .await
        .unwrap();
    let run_id = run.id.get().copied().unwrap();
    store::attach_org(pool, run_id, id).await.unwrap();
    purge_on(pool, &slug).await.expect("purge");
    let run = store::run_by_id(pool, run_id).await.unwrap().unwrap();
    assert_eq!(
        run.org_id, None,
        "a running run still points at the purged org"
    );
}

/// Tokens and cache keys bind to the org id, so a slug reused after a
/// purge must get a new one, on every backend.
async fn a_reused_slug_gets_a_new_org_id(pool: &Pool) {
    let (slug, old) = tenant_with_host(pool, "reuse").await;
    purge_on(pool, &slug).await.expect("purge");
    let (again, new) = tenant_with_host(pool, "reuse").await;
    assert_eq!(again, slug);
    assert_ne!(new, old, "the heir reused the purged org id");
    purge_on(pool, &slug).await.expect("cleanup");
}

/// Two purges opened at once: the second waits for the first to commit its
/// run, sees it, and refuses. Without the lock, its id check saw nothing.
async fn a_second_purge_open_waits_for_the_first(pool: &Pool) {
    use rustango::sql::FetcherTx as _;
    use rustango::tenancy::provision_store as store;
    use rustango::tenancy::provision_store::RunState;
    let (slug, id) = tenant_with_host(pool, "two-opens").await;
    let org = Org::objects()
        .where_(Org::id.eq(id))
        .first(pool)
        .await
        .unwrap()
        .unwrap();
    let run = store::open_operation_run(pool, RunKind::Purge, &org, None)
        .await
        .unwrap();
    let run_id = run.id.get().copied().unwrap();
    store::finish_run_text(pool, run_id, RunState::Failed, None)
        .await
        .unwrap();
    // The first open, half-way: the tenant locked, a running run not committed.
    let mut tx = sql::own_transaction(pool).await.unwrap();
    Org::objects()
        .where_(Org::id.eq(id))
        .select_for_update()
        .fetch_tx(&mut tx)
        .await
        .unwrap();
    let running = ProvisioningRun::objects()
        .where_(ProvisioningRun::id.eq(run_id))
        .update()
        .set("state", RunState::Running.as_str())
        .compile()
        .unwrap();
    sql::update_tx(&running, &mut tx).await.unwrap();
    let second = tokio::spawn({
        let (pool, org) = (pool.clone(), org.clone());
        async move { store::open_operation_run(&pool, RunKind::Purge, &org, None).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    tx.commit().await.unwrap();
    let err = second.await.unwrap().expect_err("the first one runs");
    assert!(err.to_string().contains("is running"), "{err}");
    store::finish_run_text(pool, run_id, RunState::Failed, None)
        .await
        .unwrap();
    purge_on(pool, &slug).await.expect("cleanup");
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        purge_deletes_org_with_extra_host,
        purge_unlinks_its_unsucceeded_runs,
        a_reused_slug_gets_a_new_org_id,
        a_second_purge_open_waits_for_the_first
    ]
);

/// Files saved while other pods still serve the tenant are deleted: the
/// purge waits for them to see it off before it lists. A pending upload's
/// key is reported, as its file may arrive later.
#[cfg(all(feature = "sqlite", feature = "media"))]
#[tokio::test]
async fn a_purge_lists_files_saved_while_other_pods_still_serve_it() {
    use rustango::sql::UpdaterPool as _;
    use rustango::storage::Storage as _;
    use rustango::tenancy::TenantPoolsConfig;
    let dir = tempfile::tempdir().unwrap();
    let url = |n: &str| format!("sqlite://{}?mode=rwc", dir.path().join(n).display());
    let registry = SqlitePool::connect(&url("reg.db")).await.unwrap();
    let reg = Pool::Sqlite(registry.clone());
    setup(&reg).await;
    let (disk, storage) = media_disk();
    // The other pod: its pool stays open on the tenant's file.
    let other = Pool::connect(&url("t.db")).await.unwrap();
    let kept = upload(&other, &storage).await;
    Media::objects()
        .where_(Media::storage_key.eq(kept[0].clone()))
        .update()
        .set("status", "pending")
        .execute(&other)
        .await
        .unwrap();
    let slug = format!("purge-drain-{}", process::id());
    let mut org = testkit::org_with(|o| {
        o.slug = slug.clone();
        o.display_name = slug.clone();
        o.backend_kind = BackendKind::Sqlite;
        o.database_url = Some(url("t.db"));
    });
    org.save(&reg).await.unwrap();
    let pools = TenantPools::new(registry.clone()).config(
        TenantPoolsConfig::default()
            .with_media_storage(Some(storage.clone()))
            // The real wait is what this proves; the suite skips it.
            .with_purge_settle(Duration::from_secs(2)),
    );
    let purge = tokio::spawn({
        let slug = slug.clone();
        async move {
            let action = Action::Purge {
                purge_database: true,
            };
            decommission(&pools, &slug, action).await
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while org_active(&reg, &slug).await {
        assert!(std::time::Instant::now() < deadline, "never deactivated");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let late = MediaManager::new(other.clone(), storage.clone())
        .save_bytes(
            SaveOpts::new("default", b"late".to_vec(), "text/plain", "late.txt")
                .with_uploaded_by_id(None)
                .with_collection_id(None)
                .with_metadata(json!({})),
        )
        .await
        .expect("the other pod saves");
    let report = purge.await.unwrap().expect("purge");
    assert!(
        !disk.exists(&late.storage_key).await.unwrap(),
        "a file saved before the list stayed: {:?}",
        report.notes
    );
    let pending: Vec<&String> = report.media_pending.iter().map(|(_, k)| k).collect();
    assert_eq!(pending, vec![&kept[0]], "{:?}", report.notes);
    other.close().await;
}

/// Purge deletes the tenant's media objects, lists what it had
/// to leave, and never touches a database it may share.
#[cfg(all(feature = "sqlite", feature = "media"))]
#[tokio::test]
async fn purge_deletes_the_tenants_media_objects() {
    use rustango::storage::Storage as _;
    use rustango::tenancy::TenantPoolsConfig;

    let dir = tempfile::tempdir().unwrap();
    let path = |n: &str| dir.path().join(n);
    let url = |n: &str| format!("sqlite://{}?mode=rwc", path(n).display());
    let registry = SqlitePool::connect(&url("reg.db")).await.unwrap();
    let reg = Pool::Sqlite(registry.clone());
    setup(&reg).await;
    let (disk, storage) = media_disk();
    let org_on = |name: &str, url: String| {
        let (reg, slug) = (reg.clone(), format!("purge-media-{name}-{}", process::id()));
        async move {
            let mut org = testkit::org_with(|o| {
                o.slug = slug.clone();
                o.display_name = slug.clone();
                o.backend_kind = BackendKind::Sqlite;
                o.database_url = Some(url);
            });
            org.save(&reg).await.unwrap();
            slug
        }
    };
    let try_purge = |slug: String, config: TenantPoolsConfig| {
        let pools = TenantPools::new(registry.clone()).config(config);
        async move {
            let action = Action::Purge {
                purge_database: true,
            };
            decommission(&pools, &slug, action).await
        }
    };
    let purge = |slug: String, config: TenantPoolsConfig| async move {
        try_purge(slug, config).await.unwrap()
    };
    // A refused purge changes nothing; its org row is removed by hand here.
    let refused = |slug: String, what: &'static str| {
        let (reg, try_purge, with) = (reg.clone(), &try_purge, storage.clone());
        async move {
            let config = TenantPoolsConfig::default().with_media_storage(Some(with));
            let err = try_purge(slug.clone(), config).await.expect_err("refused");
            assert!(err.to_string().contains(what), "{err}");
            let row = Org::objects()
                .where_(Org::slug.eq(slug))
                .compile_delete()
                .unwrap();
            sql::delete_pool(&row, &reg).await.unwrap();
        }
    };
    let with_storage = || TenantPoolsConfig::default().with_media_storage(Some(storage.clone()));
    let all_exist = |keys: Vec<String>| {
        let disk = disk.clone();
        async move {
            for key in keys {
                assert!(disk.exists(&key).await.unwrap(), "{key} was deleted");
            }
        }
    };

    // No media storage configured: the keys are listed, the objects stay.
    let kept = upload(&Pool::connect(&url("bare.db")).await.unwrap(), &storage).await;
    let report = purge(
        org_on("bare", url("bare.db")).await,
        TenantPoolsConfig::default(),
    )
    .await;
    assert_eq!(report.media_deleted, 0);
    let mut left: Vec<String> = report.media_left.iter().map(|(_, k)| k.clone()).collect();
    left.sort();
    let mut want = kept.clone();
    want.sort();
    assert_eq!(left, want);
    all_exist(kept.clone()).await;

    // Configured: this tenant's objects go, another tenant's on the same disk stay.
    let keys = upload(&Pool::connect(&url("full.db")).await.unwrap(), &storage).await;
    let report = purge(org_on("full", url("full.db")).await, with_storage()).await;
    assert_eq!((report.media_deleted, report.media_left.len()), (2, 0));
    for key in &keys {
        assert!(!disk.exists(key).await.unwrap(), "{key} survived the purge");
    }
    all_exist(kept).await;

    // The registry's own database, and one two tenants share, are refused:
    // neither the file nor its media goes.
    let reg_keys = upload(&reg, &storage).await;
    refused(org_on("onreg", url("reg.db")).await, "it is the registry's").await;
    all_exist(reg_keys).await;
    let twin_keys = upload(&Pool::connect(&url("twin.db")).await.unwrap(), &storage).await;
    org_on("twin-a", url("twin.db")).await;
    refused(org_on("twin-b", url("twin.db")).await, "uses it too").await;
    assert!(path("twin.db").exists(), "a shared file was deleted");
    all_exist(twin_keys).await;

    // A missing tenant file is not created by the purge.
    purge(org_on("gone", url("gone.db")).await, with_storage()).await;
    assert!(
        !path("gone.db").exists(),
        "the purge created the tenant file"
    );
}

/// MySQL identity is the live server, so a host alias of the
/// registry's or another tenant's database is still refused; the
/// tenant's own brought database is dropped.
#[cfg(all(feature = "mysql", feature = "media"))]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn mysql_purge_sees_through_a_host_alias() {
    use rustango::storage::Storage as _;
    use rustango::tenancy::TenantPoolsConfig;
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::MySql.pool().await else {
        eprintln!("MYSQL_TEST_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Mysql(my) = &pool else {
        unreachable!()
    };
    let base = rustango::testkit::matrix::Backend::MySql.url().unwrap();
    let alias = |url: &str| {
        if url.contains("@127.0.0.1") {
            url.replace("@127.0.0.1", "@localhost")
        } else {
            url.replace("@localhost", "@127.0.0.1")
        }
    };
    assert_ne!(
        alias(&base),
        base,
        "MYSQL_TEST_URL host is no localhost / 127.0.0.1"
    );
    let pid = process::id();
    let db_url = |db: &str| format!("{}/{db}", base.rsplit_once('/').unwrap().0);
    let (shared, own) = (
        format!("rustango_purge_tw_{pid}"),
        format!("rustango_purge_own_{pid}"),
    );
    for db in [&shared, &own] {
        rustango::testkit::sql::query(&format!("CREATE DATABASE IF NOT EXISTS `{db}`"))
            .execute(my)
            .await
            .unwrap();
    }
    let (disk, storage) = media_disk();
    let pools = TenantPools::new(my.clone())
        .config(TenantPoolsConfig::default().with_media_storage(Some(storage.clone())));
    let org_on = |tag: &str, url: String| {
        let (pool, slug) = (pool.clone(), format!("purge-my-{tag}-{pid}"));
        async move {
            let mut org = testkit::org_with(|o| {
                o.slug = slug.clone();
                o.display_name = slug.clone();
                o.backend_kind = BackendKind::MySql;
                o.database_url = Some(url);
            });
            org.save(&pool).await.unwrap();
            slug
        }
    };
    let purge = |slug: String| {
        let pools = &pools;
        async move {
            let action = Action::Purge {
                purge_database: true,
            };
            decommission(pools, &slug, action).await
        }
    };
    // A refused purge changes nothing; its org row is removed by hand here.
    let refused = |slug: String, what: &'static str| {
        let (pool, purge) = (pool.clone(), &purge);
        async move {
            let err = purge(slug.clone()).await.expect_err("refused").to_string();
            assert!(err.contains(what), "{err}");
            let row = Org::objects()
                .where_(Org::slug.eq(slug))
                .compile_delete()
                .unwrap();
            sql::delete_pool(&row, &pool).await.unwrap();
        }
    };
    let exists = |db: String| {
        let my = my.clone();
        async move {
            rustango::sql::sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
            )
            .bind(db)
            .fetch_one(&my)
            .await
            .unwrap()
                == 1
        }
    };

    let reg_keys = upload(&pool, &storage).await;
    refused(org_on("onreg", alias(&base)).await, "it is the registry's").await;
    let tenant = Pool::connect(&db_url(&shared)).await.unwrap();
    let twin_keys = upload(&tenant, &storage).await;
    tenant.close().await;
    org_on("twin-a", db_url(&shared)).await;
    refused(
        org_on("twin-b", alias(&db_url(&shared))).await,
        "uses it too",
    )
    .await;
    assert!(
        exists(shared.clone()).await,
        "a shared database was dropped"
    );
    for key in reg_keys.iter().chain(&twin_keys) {
        assert!(disk.exists(key).await.unwrap(), "{key} was deleted");
    }
    let tenant = Pool::connect(&db_url(&own)).await.unwrap();
    let keys = upload(&tenant, &storage).await;
    tenant.close().await;
    let report = purge(org_on("own", db_url(&own)).await).await.unwrap();
    assert_eq!(report.media_deleted, 2, "{:?}", report.notes);
    for key in &keys {
        assert!(!disk.exists(key).await.unwrap(), "{key} survived the purge");
    }
    // A database the operator brought is dropped, as on Postgres.
    assert!(report.database_dropped.is_some(), "{:?}", report.notes);
    assert!(!exists(own.clone()).await, "the brought database survived");

    let twin_a = format!("purge-my-twin-a-{pid}");
    decommission(
        &pools,
        &twin_a,
        Action::Purge {
            purge_database: true,
        },
    )
    .await
    .unwrap();
    let mine = Media::objects()
        .where_(Media::storage_key.is_in(reg_keys))
        .compile_delete()
        .unwrap();
    sql::delete_pool(&mine, &pool).await.unwrap();
    for db in [&shared, &own] {
        rustango::testkit::sql::query(&format!("DROP DATABASE IF EXISTS `{db}`"))
            .execute(my)
            .await
            .unwrap();
    }
}

/// A SQLite file the operator brought is deleted with its side files, as a
/// brought Postgres database is dropped; one another tenant names is kept.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_purge_deletes_a_brought_file() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let pool = rustango::testkit::matrix::Backend::Sqlite
        .pool()
        .await
        .expect("sqlite pool");
    setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("brought.db");
    let url = format!("sqlite://{}?mode=rwc", file.display());
    let tenant = Pool::connect(&url).await.unwrap();
    sql::raw_execute_pool("CREATE TABLE t (id INTEGER)", Vec::new(), &tenant)
        .await
        .unwrap();
    tenant.close().await;
    let wal = dir.path().join("brought.db-wal");
    std::fs::write(&wal, b"").unwrap();
    let pid = process::id();
    let org_on = |tag: &str| {
        let (pool, url, slug) = (pool.clone(), url.clone(), format!("purge-lite-{tag}-{pid}"));
        async move {
            let mut org = testkit::org_with(|o| {
                o.slug = slug.clone();
                o.display_name = slug.clone();
                o.backend_kind = BackendKind::Sqlite;
                o.database_url = Some(url);
            });
            org.save(&pool).await.unwrap();
            slug
        }
    };
    let (a, b) = (org_on("a").await, org_on("b").await);
    let err = purge_on(&pool, &b).await.expect_err("shared file");
    assert!(err.to_string().contains("uses it too"), "{err}");
    assert!(file.exists(), "a shared file was deleted");
    let row = Org::objects()
        .where_(Org::slug.eq(b))
        .compile_delete()
        .unwrap();
    sql::delete_pool(&row, &pool).await.unwrap();

    let report = purge_on(&pool, &a).await.expect("purge");
    assert!(report.database_dropped.is_some(), "{:?}", report.notes);
    assert!(!file.exists(), "the brought file survived");
    assert!(!wal.exists(), "its -wal file survived");
}

/// A tenant with no URL of its own opens the template's database: a purge of
/// another tenant naming that file keeps it.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_purge_keeps_a_file_a_template_tenant_uses() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let pool = rustango::testkit::matrix::Backend::Sqlite
        .pool()
        .await
        .expect("sqlite pool");
    setup(&pool).await;
    let Pool::Sqlite(registry) = &pool else {
        unreachable!()
    };
    let dir = tempfile::tempdir().unwrap();
    let template = format!("sqlite://{}/{{slug}}.db?mode=rwc", dir.path().display());
    let pid = process::id();
    let (user, old) = (format!("purge-tpl-{pid}"), format!("purge-tplold-{pid}"));
    let file = dir.path().join(format!("{user}.db"));
    let url = template.replace("{slug}", &user);
    let tenant = Pool::connect(&url).await.unwrap();
    sql::raw_execute_pool("CREATE TABLE t (id INTEGER)", Vec::new(), &tenant)
        .await
        .unwrap();
    tenant.close().await;
    for (slug, own_url) in [(&user, None), (&old, Some(url))] {
        let mut org = testkit::org_with(|o| {
            o.slug = slug.clone();
            o.display_name = slug.clone();
            o.backend_kind = BackendKind::Sqlite;
            o.database_url = own_url;
        });
        org.save(&pool).await.unwrap();
    }
    let purge = Action::Purge {
        purge_database: true,
    };
    let pools = TenantPools::new(registry.clone()).url_template(template);
    let err = decommission(&pools, &old, purge)
        .await
        .expect_err("the template tenant uses this file");
    assert!(err.to_string().contains("uses it too"), "{err}");
    assert!(file.exists(), "another tenant's file was deleted");

    // Without a template the first tenant uses no database: nothing to share.
    purge_on(&pool, &old).await.expect("purge");
    assert!(!file.exists(), "the brought file survived");
    let row = Org::objects()
        .where_(Org::slug.eq(user))
        .compile_delete()
        .unwrap();
    sql::delete_pool(&row, &pool).await.unwrap();
}

/// An in-memory media disk and a registry holding it as `default`.
#[cfg(feature = "media")]
fn media_disk() -> (Arc<InMemoryStorage>, StorageRegistry) {
    let disk = Arc::new(InMemoryStorage::new());
    let storage = StorageRegistry::new()
        .set("default", disk.clone() as BoxedStorage)
        .with_default("default");
    (disk, storage)
}

/// Two uploads into `pool`, creating the media table if needed; their keys.
#[cfg(feature = "media")]
async fn upload(pool: &Pool, storage: &StorageRegistry) -> Vec<String> {
    upload_with(pool, pool, storage).await
}

/// [`upload`], creating the table through `ddl`.
#[cfg(feature = "media")]
async fn upload_with(ddl: &Pool, pool: &Pool, storage: &StorageRegistry) -> Vec<String> {
    testkit::create_tables_for::<Media>(ddl).await.unwrap();
    let mgr = MediaManager::new(pool.clone(), storage.clone());
    let mut keys = Vec::new();
    for file in ["a.txt", "b.txt"] {
        let m = mgr
            .save_bytes(
                SaveOpts::new("default", b"secret".to_vec(), "text/plain", file)
                    .with_key_prefix("docs".into())
                    .with_uploaded_by_id(None)
                    .with_collection_id(None)
                    .with_metadata(json!({})),
            )
            .await
            .unwrap();
        keys.push(m.storage_key);
    }
    keys
}

/// Schema mode: media in the tenant's schema is deleted; with the
/// schema gone (a retried purge), `public.rustango_media` is never read.
#[cfg(all(feature = "postgres", feature = "media"))]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn schema_purge_deletes_only_the_tenant_schemas_media() {
    use rustango::storage::Storage as _;
    use rustango::tenancy::TenantPoolsConfig;
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let (disk, storage) = media_disk();
    let pools = TenantPools::new(pg.clone())
        .config(TenantPoolsConfig::default().with_media_storage(Some(storage.clone())));
    let public_keys = upload(&pool, &storage).await;
    let schema_org = |tag: &str| {
        let slug = format!("purge_media_{tag}_{}", process::id());
        testkit::org_with(|o| {
            o.slug = slug.replace('_', "-");
            o.display_name = slug.clone();
            o.storage_mode = StorageMode::Schema;
            o.schema_name = Some(slug);
        })
    };
    let action = Action::Purge {
        purge_database: false,
    };

    // The schema exists and holds the tenant's media.
    let mut org = schema_org("live");
    org.save(&pool).await.unwrap();
    testkit::migrate_schema_tenant(&pools, &org, &registry_url())
        .await
        .expect("migrate tenant");
    // The tenant role cannot create the table; the registry login can.
    let ddl = pools.ddl_pool(&org).await.unwrap();
    let scoped = pools.scoped_pool(&org).await.unwrap();
    let keys = upload_with(&ddl, &scoped, &storage).await;
    drop(scoped);
    let report = decommission(&pools, &org.slug, action)
        .await
        .expect("purge");
    assert_eq!(report.media_deleted, 2, "{:?}", report.notes);
    for key in &keys {
        assert!(!disk.exists(key).await.unwrap(), "{key} survived the purge");
    }

    // A retried purge: the schema is already gone.
    let mut org = schema_org("gone");
    org.save(&pool).await.unwrap();
    let report = decommission(&pools, &org.slug, action)
        .await
        .expect("purge");
    assert_eq!(report.media_deleted, 0, "{:?}", report.notes);
    for key in &public_keys {
        assert!(
            disk.exists(key).await.unwrap(),
            "public's {key} was deleted"
        );
    }
    let mine = Media::objects()
        .where_(Media::storage_key.is_in(public_keys))
        .compile_delete()
        .unwrap();
    sql::delete_pool(&mine, &pool).await.unwrap();
}

/// Database mode on Postgres deletes the tenant database's media.
#[cfg(all(feature = "postgres", feature = "media"))]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_deletes_the_tenants_media() {
    use rustango::storage::Storage as _;
    use rustango::tenancy::TenantPoolsConfig;
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let (disk, storage) = media_disk();
    let (org, db) = org_with_database(&pool, "media").await;
    let tenant = Pool::connect(org.database_url.as_deref().unwrap())
        .await
        .unwrap();
    let keys = upload(&tenant, &storage).await;
    tenant.close().await;
    let pools = TenantPools::new(pg.clone())
        .config(TenantPoolsConfig::default().with_media_storage(Some(storage)));
    let action = Action::Purge {
        purge_database: true,
    };
    let report = decommission(&pools, &org.slug, action)
        .await
        .expect("purge");
    assert_eq!(report.media_deleted, 2, "{:?}", report.notes);
    for key in &keys {
        assert!(!disk.exists(key).await.unwrap(), "{key} survived the purge");
    }
    assert!(!database_exists(&pool, &db).await);
}

/// Schema-mode purge drops the cached scoped pool too. PG-only.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn schema_purge_evicts_the_scoped_pool() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let slug = format!("purge-schema-{}", process::id());
    let mut org = testkit::org_with(|o| {
        o.slug = slug.clone();
        o.display_name = slug.clone();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = Some(slug.clone());
    });
    org.save(&pool).await.expect("insert org");
    let pools = TenantPools::new(pg.clone());
    testkit::migrate_schema_tenant(&pools, &org, &registry_url())
        .await
        .expect("migrate tenant");
    pools.scoped_pool(&org).await.expect("scoped pool");
    assert_eq!(pools.cached_scoped_pool_count().await, 1);

    let report = decommission(
        &pools,
        &slug,
        Action::Purge {
            purge_database: false,
        },
    )
    .await
    .expect("purge");
    assert_eq!(report.schema_dropped.as_deref(), Some(slug.as_str()));
    assert_eq!(
        pools.cached_scoped_pool_count().await,
        0,
        "scoped pool kept after purge"
    );
}

/// A fresh PG database and a database-mode org pointing at it.
#[cfg(feature = "postgres")]
async fn org_with_database(pool: &Pool, tag: &str) -> (Org, String) {
    let pg = pool.as_postgres().expect("a Postgres pool");
    let slug = format!("purge-{tag}-{}", process::id());
    let db = format!("rustango_purge_{tag}_{}", process::id());
    let _ =
        rustango::testkit::sql::query(&format!("DROP DATABASE IF EXISTS \"{db}\" WITH (FORCE)"))
            .execute(pg)
            .await;
    rustango::testkit::sql::query(&format!("CREATE DATABASE \"{db}\""))
        .execute(pg)
        .await
        .unwrap();
    let url = rustango::testkit::matrix::Backend::Postgres.url().unwrap();
    let mut org = testkit::org_with(|o| {
        o.slug = slug;
        o.display_name = tag.into();
        o.backend_kind = BackendKind::Postgres;
        o.database_url = Some(format!("{}/{db}", url.rsplit_once('/').unwrap().0));
    });
    org.save(pool).await.expect("insert org");
    (org, db)
}

#[cfg(feature = "postgres")]
async fn database_exists(pool: &Pool, db: &str) -> bool {
    let pg = pool.as_postgres().expect("a Postgres pool");
    rustango::sql::sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_database WHERE datname = $1",
    )
    .bind(db)
    .fetch_one(pg)
    .await
    .unwrap()
        == 1
}

/// Another pod's own tenant pool does not block a database-mode purge.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_ends_the_tenants_own_sessions_on_other_pods() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let (org, db) = org_with_database(&pool, "ownpod").await;
    let other_pod = TenantPools::new(pg.clone());
    let _held = other_pod
        .acquire(&org)
        .await
        .expect("other pod's connection");

    let report = purge_on(&pool, &org.slug).await.expect("purge");
    assert!(report.database_dropped.is_some());
    assert!(
        !database_exists(&pool, &db).await,
        "the tenant database survived the purge"
    );
}

/// A pod that reconnects as soon as its session ends cannot slip in between
/// the end of the tenant's sessions and the drop.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_wins_against_a_pod_that_reconnects() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let (org, db) = org_with_database(&pool, "repod").await;
    let pod =
        reconnecting_pod::ReconnectingPod::start(TenantPools::new(pg.clone()), org.clone()).await;

    let purged =
        reconnecting_pod::race_the_drop(&registry_url(), &db, purge_on(&pool, &org.slug)).await;
    pod.stop().await;
    let left = database_exists(&pool, &db).await;
    if left {
        rustango::testkit::sql::query(&format!("DROP DATABASE \"{db}\" WITH (FORCE)"))
            .execute(pg)
            .await
            .unwrap();
        let _ = org.delete(&pool).await;
    }
    purged.expect("purge beside a reconnecting pod");
    assert!(!left, "the tenant database survived the purge");
}

/// An autovacuum worker in the tenant database is no foreign session: the
/// drop ends it itself.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_ignores_an_autovacuum_worker() {
    use rustango::sql::sqlx::Connection as _;
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let autovacuum: String = rustango::sql::sqlx::query_scalar("SHOW autovacuum")
        .fetch_one(pg)
        .await
        .unwrap();
    if autovacuum != "on" {
        eprintln!("autovacuum is off on this server — skipping");
        return;
    }
    let (org, db) = org_with_database(&pool, "autovac").await;
    // Dead rows and a tiny cost budget: once a worker starts, it stays.
    let mut tenant = PgConnection::connect(org.database_url.as_deref().unwrap())
        .await
        .unwrap();
    rustango::sql::sqlx::raw_sql(
        "CREATE TABLE t (id INT, pad TEXT) WITH (autovacuum_vacuum_threshold = 0, \
         autovacuum_vacuum_scale_factor = 0, autovacuum_vacuum_cost_delay = 100, \
         autovacuum_vacuum_cost_limit = 1); \
         INSERT INTO t SELECT g, repeat('x', 200) FROM generate_series(1, 200000) g; \
         DELETE FROM t WHERE id % 2 = 0",
    )
    .execute(&mut tenant)
    .await
    .unwrap();
    tenant.close().await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        let workers: i64 = rustango::sql::sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = $1 AND backend_type = 'autovacuum worker'",
        )
        .bind(&db)
        .fetch_one(pg)
        .await
        .unwrap();
        if workers > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "autovacuum never visited {db}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let report = purge_on(&pool, &org.slug).await.expect("purge");
    assert!(report.database_dropped.is_some());
    assert!(
        !database_exists(&pool, &db).await,
        "the tenant database survived the purge"
    );
}

/// A login that may not read which database it is on: nobody can tell that no
/// other tenant uses it, so the purge refuses and drops nothing.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn database_purge_refuses_a_database_it_cannot_identify() {
    let _guard = testkit::matrix::live_lock().lock().await;
    let Some(pool) = testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let (mut org, db) = org_with_database(&pool, "noident").await;
    let url = org.database_url.clone().unwrap();
    let role = format!("purge_noident_{}", process::id());
    let password = secrets::password("noident");
    let run = |on: Pool, sql: String| async move {
        let pg = on.as_postgres().expect("a Postgres pool");
        testkit::sql::query(&sql).execute(pg).await.expect("setup")
    };
    let create = format!("CREATE ROLE \"{role}\" LOGIN PASSWORD '{password}'");
    run(pool.clone(), create).await;
    run(
        pool.clone(),
        format!("ALTER DATABASE \"{db}\" OWNER TO \"{role}\""),
    )
    .await;
    // The catalog of this database alone.
    let inside: Pool = PgPool::connect(&url).await.unwrap().into();
    let revoke = "REVOKE EXECUTE ON FUNCTION pg_control_system() FROM PUBLIC";
    run(inside.clone(), revoke.into()).await;
    inside.as_postgres().unwrap().close().await;
    let host = url.rsplit_once('@').unwrap().1;
    org.database_url = Some(format!("postgres://{role}:{password}@{host}"));
    org.save(&pool).await.unwrap();

    let err = purge_on(&pool, &org.slug)
        .await
        .expect_err("a database nobody can identify must stay");
    assert!(err.to_string().contains("cannot be identified"), "{err}");
    assert!(database_exists(&pool, &db).await, "the database is gone");
    assert!(org_active(&pool, &org.slug).await, "the tenant is off");

    // Told apart again, it goes.
    org.database_url = Some(url);
    org.save(&pool).await.unwrap();
    purge_on(&pool, &org.slug).await.expect("purge");
    run(pool.clone(), format!("DROP ROLE \"{role}\"")).await;
}

/// A session the tenant's pools did not open blocks the drop, as before.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_refuses_while_a_foreign_session_is_open() {
    use rustango::sql::sqlx::Connection as _;
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let (org, db) = org_with_database(&pool, "foreign").await;
    let url = org.database_url.clone().unwrap();
    let mut foreign = PgConnection::connect(&url).await.unwrap();

    let err = purge_on(&pool, &org.slug)
        .await
        .expect_err("a foreign session must block the drop");
    assert!(err.to_string().contains("did not open"), "{err}");
    assert!(
        database_exists(&pool, &db).await,
        "the database was dropped"
    );
    foreign
        .ping()
        .await
        .expect("the foreign session was killed");

    foreign.close().await.unwrap();
    purge_on(&pool, &org.slug)
        .await
        .expect("purge once it closed");
}

/// Tenant B on A's database, its backend stored as the `pg` alias, still
/// blocks A's purge at the registry check, before the identity probe.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_sees_a_tenant_stored_under_a_backend_alias() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let (a, db) = org_with_database(&pool, "alias").await;
    let mut b = testkit::org_with(|o| {
        o.slug = format!("purge-alias-b-{}", process::id());
        o.display_name = "alias b".into();
        o.database_url = a.database_url.clone();
    });
    b.save(&pool).await.expect("insert org b");
    let b_id = *b.id.get().unwrap();
    // The ORM writes only stored names: an older row, behind it.
    sql::raw_execute_pool(
        "UPDATE rustango_orgs SET backend_kind = 'pg' WHERE id = $1",
        vec![b_id.into()],
        &pool,
    )
    .await
    .unwrap();

    let err = purge_on(&pool, &a.slug)
        .await
        .expect_err("a shared database must not be dropped");
    // The registry guard, not the identity probe behind it ("may be shared").
    let msg = err.to_string();
    assert!(
        msg.ends_with(&format!("database — tenant `{}` uses it too", b.slug)),
        "{msg}"
    );
    assert!(
        database_exists(&pool, &db).await,
        "the database was dropped"
    );

    let others = Org::objects()
        .where_(Org::id.eq(b_id))
        .compile_delete()
        .unwrap();
    sql::delete_pool(&others, &pool).await.unwrap();
    purge_on(&pool, &a.slug)
        .await
        .expect("purge once it is alone");
}

/// A row pointing at the registry's own database is refused before anything changes.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_refuses_the_registry_database() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let slug = format!("purge-registry-{}", process::id());
    let mut org = testkit::org_with(|o| {
        o.slug = slug.clone();
        o.display_name = slug.clone();
        o.backend_kind = BackendKind::Postgres;
        o.database_url = Some(rustango::testkit::matrix::Backend::Postgres.url().unwrap());
    });
    org.save(&pool).await.expect("insert org");

    let err = purge_on(&pool, &slug)
        .await
        .expect_err("registry drop must be refused");
    assert!(err.to_string().contains("registry"), "{err}");
    let one: i32 = rustango::sql::sqlx::query_scalar("SELECT 1")
        .fetch_one(pg)
        .await
        .expect("the registry database survived");
    assert_eq!(one, 1);
    let rows: Vec<Org> = Org::objects()
        .where_(Org::slug.eq(slug.clone()))
        .fetch(&pool)
        .await
        .unwrap();
    assert!(
        rows[0].active,
        "the refused purge still deactivated the org"
    );
    org.delete(&pool).await.unwrap();
}

/// A schema another tenant shares, or a reserved one, is never dropped.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn schema_purge_refuses_a_shared_or_reserved_schema() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let shared = format!("purge_shared_{}", process::id());
    // A legacy pair: one by slug default, one by explicit name.
    let mut owner = testkit::org_with(|o| {
        o.slug = shared.replace('_', "-");
        o.display_name = "owner".into();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = Some(shared.clone());
    });
    owner.save(&pool).await.unwrap();
    testkit::migrate_schema_tenant(&TenantPools::new(pg.clone()), &owner, &registry_url())
        .await
        .expect("migrate tenant");
    rustango::testkit::sql::query(&format!("CREATE TABLE \"{shared}\".marker (id INT)"))
        .execute(pg)
        .await
        .unwrap();
    let mut legacy = testkit::org_with(|o| {
        o.slug = format!("{}-legacy", owner.slug);
        o.display_name = "legacy".into();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = Some(shared.clone());
    });
    legacy.save(&pool).await.unwrap();

    let err = purge_on(&pool, &legacy.slug)
        .await
        .expect_err("shared schema");
    assert!(err.to_string().contains("another tenant"), "{err}");
    let left: i64 =
        rustango::testkit::sql::query_scalar(&format!("SELECT count(*) FROM \"{shared}\".marker"))
            .fetch_one(pg)
            .await
            .expect("the shared schema survived");
    assert_eq!(left, 0);
    let rows: Vec<Org> = Org::objects()
        .where_(Org::slug.eq(legacy.slug.clone()))
        .fetch(&pool)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "the refused purge deleted the org");
    assert!(rows[0].active, "the refused purge deactivated the org");

    for org in [owner, legacy] {
        org.delete(&pool).await.unwrap();
    }
    rustango::testkit::sql::query(&format!("DROP SCHEMA \"{shared}\" CASCADE"))
        .execute(pg)
        .await
        .unwrap();
}

/// A row naming `public` is refused. In a private database, so a
/// missing guard would drop that database's `public`, not the suite's.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn schema_purge_refuses_a_reserved_schema() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let db = format!("rustango_purge_reserved_{}", process::id());
    let _ =
        rustango::testkit::sql::query(&format!("DROP DATABASE IF EXISTS \"{db}\" WITH (FORCE)"))
            .execute(pg)
            .await;
    rustango::testkit::sql::query(&format!("CREATE DATABASE \"{db}\""))
        .execute(pg)
        .await
        .unwrap();
    let url = rustango::testkit::matrix::Backend::Postgres.url().unwrap();
    let private = PgPool::connect(&format!("{}/{db}", url.rsplit_once('/').unwrap().0))
        .await
        .unwrap();
    let registry = Pool::from(private.clone());
    setup(&registry).await;
    let mut reserved = testkit::org_with(|o| {
        o.slug = "reserved".into();
        o.display_name = "public".into();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = Some("public".into());
    });
    reserved.save(&registry).await.unwrap();

    let err = purge_on(&registry, "reserved").await.expect_err("public");
    assert!(err.to_string().contains("public"), "{err}");
    let rows: Vec<Org> = Org::objects()
        .fetch(&registry)
        .await
        .expect("public survived");
    assert!(rows[0].active, "the refused purge deactivated the org");

    private.close().await;
    rustango::testkit::sql::query(&format!("DROP DATABASE \"{db}\" WITH (FORCE)"))
        .execute(pg)
        .await
        .unwrap();
}

/// Tenants `ext-a` / `ext-b` on schemas `ext_a` / `ext_b` of a private
/// database (extensions are database-wide); runs `sql`, then purges `ext-a`.
/// `check` gets the result and the private pool; the database is dropped after.
#[cfg(feature = "postgres")]
async fn purge_ext_a_after<F, Fut>(tag: &str, sql: &str, check: F)
where
    F: FnOnce(Result<Report, TenancyError>, Pool) -> Fut,
    Fut: Future<Output = ()>,
{
    purge_first_of(tag, ["ext_a", "ext_b"], sql, check).await;
}

/// [`purge_ext_a_after`] with the two schema names chosen by the caller.
#[cfg(feature = "postgres")]
#[allow(irrefutable_let_patterns)]
async fn purge_first_of<F, Fut>(tag: &str, schemas: [&str; 2], sql: &str, check: F)
where
    F: FnOnce(Result<Report, TenancyError>, Pool) -> Fut,
    Fut: Future<Output = ()>,
{
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let db = format!("rustango_purge_{tag}_{}", process::id());
    let _ =
        rustango::testkit::sql::query(&format!("DROP DATABASE IF EXISTS \"{db}\" WITH (FORCE)"))
            .execute(pg)
            .await;
    rustango::testkit::sql::query(&format!("CREATE DATABASE \"{db}\""))
        .execute(pg)
        .await
        .unwrap();
    let url = rustango::testkit::matrix::Backend::Postgres.url().unwrap();
    let private = PgPool::connect(&format!("{}/{db}", url.rsplit_once('/').unwrap().0))
        .await
        .unwrap();
    let registry = Pool::from(private.clone());
    setup(&registry).await;
    let [a, b] = schemas;
    let private_url = format!("{}/{db}", url.rsplit_once('/').unwrap().0);
    let pools = TenantPools::new(private.clone());
    for (slug, name) in [("ext-a", a), ("ext-b", b)] {
        let mut org = testkit::org_with(|o| {
            o.slug = slug.into();
            o.display_name = name.into();
            o.storage_mode = StorageMode::Schema;
            o.schema_name = Some(name.into());
        });
        org.save(&registry).await.unwrap();
        testkit::migrate_schema_tenant(&pools, &org, &private_url)
            .await
            .expect("migrate tenant");
    }
    drop(pools);
    rustango::testkit::sql::raw_sql(sql)
        .execute(&private)
        .await
        .unwrap();

    check(purge_on(&registry, "ext-a").await, registry).await;

    private.close().await;
    rustango::testkit::sql::query(&format!("DROP DATABASE \"{db}\" WITH (FORCE)"))
        .execute(pg)
        .await
        .unwrap();
}

/// Columns named `column` of `ext_b.table` (a view's columns count too).
#[cfg(feature = "postgres")]
async fn ext_b_columns(registry: &Pool, table: &str, column: &str) -> i64 {
    rustango::sql::sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.columns \
         WHERE table_schema = 'ext_b' AND table_name = $1 AND column_name = $2",
    )
    .bind(table)
    .bind(column)
    .fetch_one(registry.as_postgres().unwrap())
    .await
    .unwrap()
}

/// An extension in the schema that another tenant's column uses: refused.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_purge_refuses_an_extension_used_outside() {
    purge_ext_a_after(
        "ext",
        "CREATE EXTENSION citext SCHEMA ext_a; \
         CREATE TABLE ext_b.users (id INT, email ext_a.citext)",
        |res, registry| async move {
            let err = res.expect_err("another tenant's column uses the extension");
            let msg = err.to_string();
            assert!(msg.contains("ext_b.users"), "{msg}");
            assert!(msg.contains("ALTER EXTENSION citext SET SCHEMA"), "{msg}");
            assert_eq!(ext_b_columns(&registry, "users", "email").await, 1);
            assert!(
                org_active(&registry, "ext-a").await,
                "the refused purge deactivated the org"
            );
        },
    )
    .await;
}

/// A non-relocatable extension (xml2) gets no `SET SCHEMA` advice.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_purge_advice_fits_a_fixed_extension() {
    purge_ext_a_after(
        "fixed_ext",
        "CREATE EXTENSION xml2 SCHEMA ext_a; \
         CREATE TABLE ext_b.t (x TEXT DEFAULT ext_a.xpath_string('<a>1</a>', '/a'))",
        |res, registry| async move {
            let msg = res
                .expect_err("another tenant's default calls it")
                .to_string();
            assert!(msg.contains("xml2 cannot move"), "{msg}");
            assert!(!msg.contains("SET SCHEMA"), "{msg}");
            assert_eq!(ext_b_columns(&registry, "t", "x").await, 1);
        },
    )
    .await;
}

/// Another tenant's view over the schema's table: refused, nothing dropped.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_purge_refuses_a_view_in_another_schema() {
    purge_ext_a_after(
        "view",
        "CREATE TABLE ext_a.orders (id INT PRIMARY KEY); \
         CREATE VIEW ext_b.report AS SELECT id FROM ext_a.orders",
        |res, registry| async move {
            let err = res.expect_err("another tenant's view reads the schema");
            assert!(err.to_string().contains("view ext_b.report"), "{err}");
            assert_eq!(ext_b_columns(&registry, "report", "id").await, 1);
            assert!(
                org_active(&registry, "ext-a").await,
                "the refused purge deactivated the org"
            );
        },
    )
    .await;
}

/// Hyphenated schemas: the own table is not "outside", the other's view is.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_purge_compares_hyphenated_schemas_by_oid() {
    purge_first_of(
        "hyphen",
        ["ext-a", "ext-b"],
        r#"CREATE TABLE "ext-a".orders (id INT PRIMARY KEY);
           CREATE VIEW "ext-b".report AS SELECT id FROM "ext-a".orders"#,
        |res, registry| async move {
            let msg = res
                .expect_err("another tenant's view reads the schema")
                .to_string();
            assert!(msg.contains(r#"view "ext-b".report"#), "{msg}");
            assert!(!msg.contains("table \"ext-a\".orders ("), "{msg}");
            assert!(org_active(&registry, "ext-a").await);
        },
    )
    .await;
}

/// An extension only this tenant uses goes with its schema.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_purge_drops_an_extension_only_it_uses() {
    purge_ext_a_after(
        "own_ext",
        "CREATE EXTENSION citext SCHEMA ext_a; \
         CREATE TABLE ext_a.users (id INT, email ext_a.citext); \
         CREATE TABLE ext_b.users (id INT, email TEXT)",
        |res, registry| async move {
            res.expect("nothing outside the schema depends on it");
            assert_eq!(ext_b_columns(&registry, "users", "email").await, 1);
        },
    )
    .await;
}

/// Two tenants on one database, the other idle (no session): refused.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_refuses_a_database_another_tenant_shares() {
    use rustango::sql::sqlx::Connection as _;
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let (a, db) = org_with_database(&pool, "sharea").await;
    let url = a.database_url.clone().unwrap();
    let mut b = testkit::org_with(|o| {
        o.slug = format!("{}-b", a.slug);
        o.display_name = "b".into();
        o.backend_kind = BackendKind::Postgres;
        o.database_url = Some(url.clone());
    });
    b.save(&pool).await.unwrap();
    let mut seed = PgConnection::connect(&url).await.unwrap();
    rustango::sql::sqlx::raw_sql("CREATE TABLE b_data (id INT); INSERT INTO b_data VALUES (1)")
        .execute(&mut seed)
        .await
        .unwrap();
    seed.close().await.unwrap();

    let err = purge_on(&pool, &a.slug).await.expect_err("shared database");
    assert!(err.to_string().contains(&b.slug), "{err}");
    let mut check = PgConnection::connect(&url)
        .await
        .expect("the database survived");
    let n: i64 = rustango::sql::sqlx::query_scalar("SELECT count(*) FROM b_data")
        .fetch_one(&mut check)
        .await
        .unwrap();
    assert_eq!(n, 1, "B's data was touched");
    check.close().await.unwrap();
    assert!(
        org_active(&pool, &a.slug).await,
        "the refused purge deactivated A"
    );

    b.delete(&pool).await.unwrap();
    purge_on(&pool, &a.slug)
        .await
        .expect("purge once A is alone");
    assert!(!database_exists(&pool, &db).await);
}

/// The other tenant names the same database by another host and is idle:
/// neither the text check nor the session check sees it; the identity does.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_refuses_an_idle_tenant_on_a_host_alias() {
    use rustango::sql::sqlx::Connection as _;
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let (a, db) = org_with_database(&pool, "aliasa").await;
    let url = a.database_url.clone().unwrap();
    let alias = if url.contains("127.0.0.1") {
        url.replace("127.0.0.1", "localhost")
    } else {
        url.replace("localhost", "127.0.0.1")
    };
    assert_ne!(
        alias, url,
        "DATABASE_URL names neither localhost nor 127.0.0.1"
    );
    let mut b = testkit::org_with(|o| {
        o.slug = format!("{}-b", a.slug);
        o.display_name = "b".into();
        o.backend_kind = BackendKind::Postgres;
        o.database_url = Some(alias);
    });
    b.save(&pool).await.unwrap();

    let err = purge_on(&pool, &a.slug)
        .await
        .expect_err("an alias of A's database");
    let twin = format!("tenant `{}` uses it too", b.slug);
    assert!(err.to_string().contains(&twin), "{err}");
    let check = PgConnection::connect(&url)
        .await
        .expect("the database survived");
    check.close().await.unwrap();
    assert!(
        org_active(&pool, &a.slug).await,
        "the refused purge deactivated A"
    );

    b.delete(&pool).await.unwrap();
    purge_on(&pool, &a.slug)
        .await
        .expect("purge once A is alone");
    assert!(!database_exists(&pool, &db).await);
}

/// The other tenant's URL names no database, so it opens the one called
/// like its login. It cannot sign in now, so only the text tells.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_refuses_a_tenant_whose_url_names_no_database() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let (a, db) = org_with_database(&pool, "nodb").await;
    let url = a.database_url.clone().unwrap();
    let (_, server) = url.rsplit_once('@').unwrap();
    let server = server.split('/').next().unwrap();
    let mut b = testkit::org_with(|o| {
        o.slug = format!("{}-b", a.slug);
        o.display_name = "b".into();
        o.backend_kind = BackendKind::Postgres;
        o.database_url = Some(format!("postgres://{db}:wrong@{server}"));
    });
    b.save(&pool).await.unwrap();

    let refused = purge_on(&pool, &a.slug).await;
    let kept = database_exists(&pool, &db).await;
    b.delete(&pool).await.unwrap();
    let err = refused.expect_err("B's database");
    assert!(err.to_string().contains(&b.slug), "{err}");
    assert!(kept, "B's database was dropped");
    purge_on(&pool, &a.slug)
        .await
        .expect("purge once A is alone");
    assert!(!database_exists(&pool, &db).await);
}

/// Another tenant whose URL no longer resolves (a rotated key, an unset
/// variable) is logged, not a reason to keep A's database.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_skips_a_tenant_whose_url_does_not_resolve() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let (a, db) = org_with_database(&pool, "unres").await;
    let mut b = testkit::org_with(|o| {
        o.slug = format!("{}-b", a.slug);
        o.display_name = "b".into();
        o.backend_kind = BackendKind::MySql;
        o.database_url = Some("env://RUSTANGO_PURGE_TEST_UNSET_URL".into());
    });
    b.save(&pool).await.unwrap();
    let purged = purge_on(&pool, &a.slug).await;
    b.delete(&pool).await.unwrap();
    purged.expect("an unresolvable other tenant does not block the purge");
    assert!(!database_exists(&pool, &db).await);
}

/// The registry spelled `localhost` instead of `127.0.0.1` slips past the text
/// guard; its own open sessions refuse it, before the org changes.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_refuses_the_registry_under_another_host_name() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let url = rustango::testkit::matrix::Backend::Postgres.url().unwrap();
    let alias = if url.contains("127.0.0.1") {
        url.replace("127.0.0.1", "localhost")
    } else {
        url.replace("localhost", "127.0.0.1")
    };
    assert_ne!(
        alias, url,
        "DATABASE_URL names neither localhost nor 127.0.0.1"
    );
    let slug = format!("purge-alias-{}", process::id());
    let mut org = testkit::org_with(|o| {
        o.slug = slug.clone();
        o.display_name = slug.clone();
        o.backend_kind = BackendKind::Postgres;
        o.database_url = Some(alias);
    });
    org.save(&pool).await.unwrap();

    let err = purge_on(&pool, &slug).await.expect_err("registry by alias");
    assert!(err.to_string().contains("did not open"), "{err}");
    assert!(
        org_active(&pool, &slug).await,
        "the refused purge deactivated the org"
    );
    org.delete(&pool).await.unwrap();
}

/// The org id is in the tag: another tenant's tagged session is foreign.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_does_not_end_another_tenants_tagged_session() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let (a, db) = org_with_database(&pool, "tagged").await;
    // Not in this registry, so only its session can speak for it.
    let b = {
        let mut o = a.clone();
        o.id = rustango::sql::Auto::Set(i64::from(i32::MAX) + i64::from(process::id()));
        o.slug = format!("{}-b", a.slug);
        o.database_url = a.database_url.clone();
        o
    };
    let other_pod = TenantPools::new(pg.clone());
    let mut held = other_pod.acquire(&b).await.unwrap();

    let err = purge_on(&pool, &a.slug)
        .await
        .expect_err("B's session is foreign");
    assert!(err.to_string().contains("did not open"), "{err}");
    let one: i32 = rustango::sql::sqlx::query_scalar("SELECT 1")
        .fetch_one(&mut **held)
        .await
        .expect("B's session was killed");
    assert_eq!(one, 1);

    drop(held);
    other_pod.invalidate(&b.slug).await;
    a.delete(&pool).await.unwrap();
    rustango::testkit::sql::query(&format!("DROP DATABASE \"{db}\" WITH (FORCE)"))
        .execute(pg)
        .await
        .unwrap();
}

#[cfg(any(feature = "postgres", feature = "media"))]
async fn org_active(pool: &Pool, slug: &str) -> bool {
    let rows: Vec<Org> = Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .fetch(pool)
        .await
        .unwrap();
    rows[0].active
}

/// The media lists the runs of `slug` hold, as stored.
#[cfg(all(feature = "sqlite", feature = "media"))]
async fn media_lists(pool: &Pool, slug: &str) -> Vec<String> {
    let runs: Vec<ProvisioningRun> = ProvisioningRun::objects()
        .where_(ProvisioningRun::slug.eq(slug.to_owned()))
        .fetch(pool)
        .await
        .unwrap();
    let mut out = Vec::new();
    for run in runs {
        let id = run.id.get().copied().unwrap();
        let events = events_since(pool, id, 0).await.unwrap();
        out.extend(
            events
                .into_iter()
                .filter(|e| e.step == "media_list")
                .map(|e| e.message),
        );
    }
    out
}

/// A SQLite registry, and the URL of a database beside it.
#[cfg(all(feature = "sqlite", feature = "media"))]
struct Shelf {
    dir: tempfile::TempDir,
    raw: SqlitePool,
    reg: Pool,
}

/// How an earlier purge's drop went.
#[cfg(all(feature = "sqlite", feature = "media"))]
const DROPPED: &[(&str, &str)] = &[("drop_database", "started"), ("drop_database", "info")];
#[cfg(all(feature = "sqlite", feature = "media"))]
const DROP_FAILED: &[(&str, &str)] = &[("drop_database", "started"), ("drop_database", "failed")];
#[cfg(all(feature = "sqlite", feature = "media"))]
const DIED_IN_DROP: &[(&str, &str)] = &[("drop_database", "started")];

#[cfg(all(feature = "sqlite", feature = "media"))]
impl Shelf {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("reg.db").display());
        let raw = SqlitePool::connect(&url).await.unwrap();
        let reg = Pool::Sqlite(raw.clone());
        setup(&reg).await;
        Self { dir, raw, reg }
    }

    fn url(&self, name: &str) -> String {
        format!("sqlite://{}?mode=rwc", self.dir.path().join(name).display())
    }

    async fn tenant(&self, tag: &str, database: &str) -> Org {
        let slug = format!("purge-{tag}-{}", process::id());
        let mut org = testkit::org_with(|o| {
            o.slug = slug.clone();
            o.display_name = slug;
            o.active = false;
            o.backend_kind = BackendKind::Sqlite;
            o.database_url = Some(self.url(database));
        });
        org.save(&self.reg).await.unwrap();
        org
    }

    /// A purge of `org` that listed `keys` of `database` and then ended, its
    /// drop as `drop` says.
    async fn earlier_purge(
        &self,
        org: &Org,
        database: &str,
        keys: &[String],
        drop: &[(&str, &str)],
    ) {
        use rustango::sql::UpdaterPool as _;
        use rustango::tenancy::provision_store as store;
        use rustango::tenancy::provision_store::ProvisioningEvent;
        let run = store::open_operation_run(&self.reg, RunKind::Purge, org, None)
            .await
            .unwrap();
        let run_id = run.id.get().copied().unwrap();
        let steps = [("media_list", "info"), ("list_media", "ok")];
        for (seq, (step, status)) in (1..).zip(steps.iter().chain(drop)) {
            let none = store::RunText::fixed("");
            store::append_event_text(&self.reg, run_id, seq, step, status, &none)
                .await
                .unwrap();
        }
        let path = self.dir.path().canonicalize().unwrap().join(database);
        let list = json!({
            "place": format!("sqlite {}", path.display()),
            "complete": true,
            "files": keys.iter().map(|k| ("default", k)).collect::<Vec<_>>(),
        });
        ProvisioningEvent::objects()
            .where_(ProvisioningEvent::run_id.eq(run_id))
            .where_(ProvisioningEvent::step.eq("media_list".to_owned()))
            .update()
            .set("message", list.to_string())
            .execute(&self.reg)
            .await
            .unwrap();
        store::finish_run_text(&self.reg, run_id, store::RunState::Failed, None)
            .await
            .unwrap();
    }

    async fn purge(
        &self,
        org: &Org,
        storage: Option<StorageRegistry>,
    ) -> Result<Report, TenancyError> {
        let config = rustango::tenancy::TenantPoolsConfig::default().with_media_storage(storage);
        let pools = TenantPools::new(self.raw.clone()).config(config);
        let action = Action::Purge {
            purge_database: true,
        };
        decommission(&pools, &org.slug, action).await
    }
}

/// Keys of the shape the media manager makes.
#[cfg(all(feature = "sqlite", feature = "media"))]
fn made_up_keys(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| format!("docs/00000000-0000-4000-8000-{i:012}-a.txt"))
        .collect()
}

/// A purge that died in or after its drop: the rows naming the files are
/// gone, but its run lists them, so the next purge deletes them. One that may
/// not delete them leaves the list in its run.
#[cfg(all(feature = "sqlite", feature = "media"))]
#[tokio::test]
async fn a_purge_that_stopped_after_the_drop_still_deletes_the_media() {
    use rustango::storage::Storage as _;
    use rustango::tenancy::provision_store as store;

    let shelf = Shelf::new().await;
    let (disk, storage) = media_disk();
    for (tag, with_storage, drop) in [
        ("dead", true, DROPPED),
        ("killed", true, DIED_IN_DROP),
        ("bare", false, DROPPED),
    ] {
        // The rows live in a database the tenant's URL no longer finds.
        let elsewhere = Pool::connect(&shelf.url(&format!("{tag}-src.db")))
            .await
            .unwrap();
        let keys = upload(&elsewhere, &storage).await;
        let gone = format!("{tag}-gone.db");
        let org = shelf.tenant(tag, &gone).await;
        shelf.earlier_purge(&org, &gone, &keys, drop).await;
        // Its list is still needed, whatever its age.
        let later = chrono::Utc::now() + chrono::Duration::days(1);
        store::prune_runs(&shelf.reg, later).await.unwrap();

        let report = shelf
            .purge(&org, with_storage.then(|| storage.clone()))
            .await
            .expect("purge");
        assert!(report.row_deleted);
        let lists = media_lists(&shelf.reg, &org.slug).await;
        if with_storage {
            assert_eq!((report.media_deleted, report.media_left.len()), (2, 0));
        } else {
            assert_eq!((report.media_deleted, report.media_left.len()), (0, 2));
        }
        // Died in the drop: it can't tell that nothing came after its list.
        let unlisted = report.notes.iter().any(|n| n.contains("not be listed"));
        assert_eq!(unlisted, tag == "killed", "{:?}", report.notes);
        for key in &keys {
            assert_eq!(disk.exists(key).await.unwrap(), !with_storage, "{key}");
            assert_eq!(
                lists.iter().filter(|l| l.contains(key)).count(),
                usize::from(!with_storage),
                "{lists:?}"
            );
        }
    }
}

/// A list names the files of one storage. When the tenant has another one by
/// now, those files may be another tenant's: they stay, and only files of a
/// storage a purge did drop are reported.
#[cfg(all(feature = "sqlite", feature = "media"))]
#[tokio::test]
async fn a_moved_tenants_purge_leaves_the_files_of_its_old_storage() {
    use rustango::storage::Storage as _;

    let shelf = Shelf::new().await;
    let (disk, storage) = media_disk();
    for (tag, drop, new_is_there, reported) in [
        ("held", DROP_FAILED, true, 0),
        ("held-gone", DROP_FAILED, false, 0),
        ("dropped", DROPPED, true, 2),
        ("dropped-gone", DROPPED, false, 2),
    ] {
        let (old, new) = (format!("{tag}-old.db"), format!("{tag}-new.db"));
        let theirs = Pool::connect(&shelf.url(&old)).await.unwrap();
        let old_keys = upload(&theirs, &storage).await;
        theirs.close().await;
        let org = shelf.tenant(tag, &new).await;
        shelf.earlier_purge(&org, &old, &old_keys, drop).await;
        // The database it could not drop went to another tenant.
        shelf.tenant(&format!("{tag}-b"), &old).await;
        let mut new_keys = Vec::new();
        if new_is_there {
            let mine = Pool::connect(&shelf.url(&new)).await.unwrap();
            new_keys = upload(&mine, &storage).await;
            mine.close().await;
        }

        let report = shelf
            .purge(&org, Some(storage.clone()))
            .await
            .expect("purge");
        assert_eq!(report.media_deleted, new_keys.len(), "{tag}");
        assert_eq!(report.media_left.len(), reported, "{tag}");
        for key in &new_keys {
            assert!(!disk.exists(key).await.unwrap(), "{tag}: {key} survived");
        }
        for key in &old_keys {
            assert!(
                disk.exists(key).await.unwrap(),
                "{tag}: {key} of another tenant was deleted"
            );
        }
    }
}

/// A list from a purge that dropped nothing is no word on the files that came
/// after it: a listing that fails is reported.
#[cfg(all(feature = "sqlite", feature = "media"))]
#[tokio::test]
async fn an_old_list_does_not_hide_a_failed_listing() {
    let shelf = Shelf::new().await;
    let (_disk, storage) = media_disk();
    let keys = made_up_keys(2);
    for (tag, drop, told) in [("kept", DROP_FAILED, true), ("gone", DROPPED, false)] {
        let database = format!("list-{tag}.db");
        let org = shelf.tenant(&format!("list-{tag}"), &database).await;
        shelf.earlier_purge(&org, &database, &keys, drop).await;
        let report = shelf
            .purge(&org, Some(storage.clone()))
            .await
            .expect("purge");
        let unlisted = report.notes.iter().any(|n| n.contains("not be listed"));
        assert_eq!(unlisted, told, "{tag}: {:?}", report.notes);
        assert_eq!(report.media_left.len(), if told { 2 } else { 0 }, "{tag}");
    }
}

/// A disk that never deletes; counts the tries.
#[cfg(all(feature = "sqlite", feature = "media"))]
struct DeadDisk(std::sync::atomic::AtomicUsize);

#[cfg(all(feature = "sqlite", feature = "media"))]
#[async_trait::async_trait]
impl rustango::storage::Storage for DeadDisk {
    async fn save(&self, _: &str, _: &[u8]) -> Result<(), StorageError> {
        Ok(())
    }
    async fn load(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        Err(StorageError::NotFound(key.to_owned()))
    }
    async fn delete(&self, _: &str) -> Result<(), StorageError> {
        self.0.fetch_add(1, atomic::Ordering::Relaxed);
        Err(StorageError::Io("disk is down".into()))
    }
    async fn exists(&self, _: &str) -> Result<bool, StorageError> {
        Ok(true)
    }
    fn url(&self, _: &str) -> Option<String> {
        None
    }
}

/// A long delete shows in the run that it is alive, and a disk that is down
/// is not asked for every file; what is left is reported and listed.
#[cfg(all(feature = "sqlite", feature = "media"))]
#[tokio::test]
async fn a_long_media_delete_shows_progress_and_gives_up_on_a_dead_disk() {
    let shelf = Shelf::new().await;

    let (_disk, storage) = media_disk();
    let org = shelf.tenant("long", "long.db").await;
    let keys = made_up_keys(501);
    shelf.earlier_purge(&org, "long.db", &keys, DROPPED).await;
    let report = shelf.purge(&org, Some(storage)).await.expect("purge");
    assert_eq!(report.media_deleted, 501, "{:?}", report.notes);
    let runs: Vec<ProvisioningRun> = ProvisioningRun::objects()
        .where_(ProvisioningRun::slug.eq(org.slug.clone()))
        .fetch(&shelf.reg)
        .await
        .unwrap();
    let last = runs
        .iter()
        .filter_map(|r| r.id.get().copied())
        .max()
        .unwrap();
    let events = events_since(&shelf.reg, last, 0).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.step == "purge_media" && e.message.contains("500 of 501")),
        "{events:?}"
    );

    let dead = Arc::new(DeadDisk(0.into()));
    let storage = StorageRegistry::new()
        .set("default", dead.clone() as BoxedStorage)
        .with_default("default");
    let org = shelf.tenant("dead-disk", "dead-disk.db").await;
    let keys = made_up_keys(20);
    shelf
        .earlier_purge(&org, "dead-disk.db", &keys, DROPPED)
        .await;
    let report = shelf.purge(&org, Some(storage)).await.expect("purge");
    assert_eq!(dead.0.load(atomic::Ordering::Relaxed), 5);
    assert_eq!((report.media_deleted, report.media_left.len()), (0, 20));
    assert!(
        report.notes.iter().any(|n| n.contains("in a row")),
        "{:?}",
        report.notes
    );
    let lists = media_lists(&shelf.reg, &org.slug).await;
    for key in &keys {
        assert!(lists.iter().any(|l| l.contains(key)), "{key} is not listed");
    }
}

/// A purge refused by another run says when that one was last seen and when
/// a retry works, as its process may be dead.
#[cfg(all(feature = "sqlite", feature = "media"))]
#[tokio::test]
async fn a_purge_beside_a_running_one_says_when_to_try_again() {
    use rustango::tenancy::provision_store as store;
    let shelf = Shelf::new().await;
    let org = shelf.tenant("twice", "twice.db").await;
    let run = store::open_operation_run(&shelf.reg, RunKind::Purge, &org, None)
        .await
        .unwrap();
    let run_id = run.id.get().copied().unwrap();
    let none = store::RunText::fixed("");
    store::append_event_text(&shelf.reg, run_id, 1, "deactivate", "ok", &none)
        .await
        .unwrap();
    let events = store::events_since(&shelf.reg, run_id, 0).await.unwrap();
    let last = events[0].at.get().copied().unwrap();
    let retry = last + chrono::Duration::from_std(store::STALE_RUN_AFTER).unwrap();

    let err = shelf.purge(&org, None).await.expect_err("one is running");
    let text = err.to_string();
    let last = last.format("last step was at %Y-%m-%d %H:%M:%S UTC");
    assert!(text.contains(&last.to_string()), "{text}");
    let retry = retry + chrono::Duration::seconds(1);
    let retry = retry.format("try again after %Y-%m-%d %H:%M:%S UTC");
    assert!(text.contains(&retry.to_string()), "{text}");
}

/// A purge that found its database in use, after which that database went to
/// another tenant: purging the first one leaves the files the second uses.
#[cfg(all(feature = "mysql", feature = "media"))]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn mysql_purge_leaves_the_files_of_a_database_that_changed_hands() {
    use rustango::sql::UpdaterPool as _;
    use rustango::storage::Storage as _;
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::MySql.pool().await else {
        eprintln!("MYSQL_TEST_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Mysql(my) = &pool else {
        unreachable!()
    };
    let pid = process::id();
    let (x, y) = (
        format!("rustango_purge_hand_x_{pid}"),
        format!("rustango_purge_hand_y_{pid}"),
    );
    rustango::testkit::sql::raw_sql(&format!(
        "DROP DATABASE IF EXISTS `{x}`; CREATE DATABASE `{x}`; CREATE TABLE `{x}`.held (id INT); \
         DROP DATABASE IF EXISTS `{y}`; CREATE DATABASE `{y}`"
    ))
    .execute(my)
    .await
    .unwrap();
    let base = rustango::testkit::matrix::Backend::MySql.url().unwrap();
    let url = |db: &str| format!("{}/{db}", base.rsplit_once('/').unwrap().0);
    let org = |tag: &str| {
        testkit::org_with(|o| {
            o.slug = format!("purge-hand-{tag}-{pid}");
            o.display_name = o.slug.clone();
            o.backend_kind = BackendKind::MySql;
            o.database_url = Some(url(&x));
        })
    };
    let (mut a, mut b) = (org("a"), org("b"));
    a.save(&pool).await.unwrap();
    let (disk, storage) = media_disk();
    let mut keys = Vec::new();
    for db in [&x, &y] {
        let tenant = Pool::connect(&url(db)).await.unwrap();
        keys.push(upload(&tenant, &storage).await);
        tenant.close().await;
    }
    let pools = TenantPools::new(my.clone())
        .config(rustango::tenancy::TenantPoolsConfig::default().with_media_storage(Some(storage)));
    let purge = |slug: String| {
        let pools = &pools;
        async move {
            let action = Action::Purge {
                purge_database: true,
            };
            decommission(pools, &slug, action).await
        }
    };

    let mut held = my.begin().await.unwrap();
    rustango::testkit::sql::query(&format!("SELECT * FROM `{x}`.held"))
        .execute(&mut *held)
        .await
        .unwrap();
    let err = purge(a.slug.clone()).await.expect_err("locked");
    assert!(matches!(err, TenancyError::InUse { .. }), "{err:?}");
    held.rollback().await.unwrap();

    Org::objects()
        .where_(Org::slug.eq(a.slug.clone()))
        .update()
        .set("database_url", Some(url(&y)))
        .execute(&pool)
        .await
        .unwrap();
    b.save(&pool).await.unwrap();
    let report = purge(a.slug.clone()).await.expect("purge the first");
    assert_eq!(report.media_deleted, 2, "{:?}", report.notes);
    for key in &keys[0] {
        assert!(disk.exists(key).await.unwrap(), "{key} is the second's");
    }
    for key in &keys[1] {
        assert!(!disk.exists(key).await.unwrap(), "{key} survived");
    }
    let report = purge(b.slug.clone()).await.expect("purge the second");
    assert_eq!(report.media_deleted, 2, "{:?}", report.notes);
}

/// Another session's lock ends the purge with "in use" after a bounded wait,
/// with everything still there, the media files too; the same purge works
/// once it is free.
#[cfg(all(feature = "mysql", feature = "media"))]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn mysql_purge_reports_a_locked_database_and_runs_again() {
    use rustango::storage::Storage as _;
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::MySql.pool().await else {
        eprintln!("MYSQL_TEST_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Mysql(my) = &pool else {
        unreachable!()
    };
    let pid = process::id();
    let (db, slug) = (
        format!("rustango_purge_lock_{pid}"),
        format!("purge-my-lock-{pid}"),
    );
    rustango::testkit::sql::raw_sql(&format!(
        "DROP DATABASE IF EXISTS `{db}`; CREATE DATABASE `{db}`; \
         CREATE TABLE `{db}`.a (id INT); CREATE TABLE `{db}`.b (id INT)"
    ))
    .execute(my)
    .await
    .unwrap();
    let base = rustango::testkit::matrix::Backend::MySql.url().unwrap();
    let org = |active: bool| {
        testkit::org_with(|o| {
            o.slug = slug.clone();
            o.display_name = slug.clone();
            o.active = active;
            o.backend_kind = BackendKind::MySql;
            o.database_url = Some(format!("{}/{db}", base.rsplit_once('/').unwrap().0));
        })
    };
    org(true).save(&pool).await.unwrap();
    let (disk, storage) = media_disk();
    let tenant = Pool::connect(&format!("{}/{db}", base.rsplit_once('/').unwrap().0))
        .await
        .unwrap();
    let keys = upload(&tenant, &storage).await;
    tenant.close().await;
    let pools = TenantPools::new(my.clone())
        .config(rustango::tenancy::TenantPoolsConfig::default().with_media_storage(Some(storage)));
    let purge = || {
        let action = Action::Purge {
            purge_database: true,
        };
        decommission(&pools, &slug, action)
    };
    let tables = || async {
        rustango::sql::sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?",
        )
        .bind(&db)
        .fetch_one(my)
        .await
        .unwrap()
    };

    let before = tables().await;
    let mut held = my.begin().await.unwrap();
    rustango::testkit::sql::query(&format!("SELECT * FROM `{db}`.b"))
        .execute(&mut *held)
        .await
        .unwrap();
    let err = purge().await.expect_err("locked");
    assert!(matches!(err, TenancyError::InUse { .. }), "{err:?}");
    assert!(err.to_string().contains(&db), "{err}");
    assert_eq!(tables().await, before, "a failed drop took a table");
    for key in &keys {
        assert!(
            disk.exists(key).await.unwrap(),
            "{key} went before the drop"
        );
    }
    assert!(
        !org_active(&pool, &slug).await,
        "a stopped purge left the tenant in service"
    );
    held.rollback().await.unwrap();

    let report = purge().await.expect("purge again");
    assert_eq!(report.media_deleted, 2, "{:?}", report.notes);
    for key in &keys {
        assert!(!disk.exists(key).await.unwrap(), "{key} survived");
    }
    assert!(report.database_dropped.is_some(), "{:?}", report.notes);
    assert_eq!(tables().await, 0);

    // One that stopped after the drop: the database is gone, the row is not.
    org(false).save(&pool).await.unwrap();
    purge().await.expect("purge with no database");
    let left: Vec<Org> = Org::objects()
        .where_(Org::slug.eq(slug.clone()))
        .fetch(&pool)
        .await
        .unwrap();
    assert!(left.is_empty(), "the tenant row survived");
}

/// The Postgres twin for a schema; the registry pool keeps its own setting.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn schema_purge_reports_a_locked_schema_and_runs_again() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let slug = format!("purge-lock-{}", process::id());
    let mut org = testkit::org_with(|o| {
        o.slug = slug.clone();
        o.display_name = slug.clone();
        o.storage_mode = StorageMode::Schema;
        o.schema_name = Some(slug.clone());
    });
    org.save(&pool).await.expect("insert org");
    testkit::migrate_schema_tenant(&TenantPools::new(pg.clone()), &org, &registry_url())
        .await
        .expect("migrate tenant");
    rustango::testkit::sql::raw_sql(&format!("CREATE TABLE \"{slug}\".held (id INT)"))
        .execute(pg)
        .await
        .unwrap();
    let tables = || async {
        rustango::sql::sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_tables WHERE schemaname = $1",
        )
        .bind(&slug)
        .fetch_one(pg)
        .await
        .unwrap()
    };
    let lock_timeout = || async {
        rustango::sql::sqlx::query_scalar::<_, String>("SHOW lock_timeout")
            .fetch_one(pg)
            .await
            .unwrap()
    };
    let (before, waits) = (tables().await, lock_timeout().await);

    // Its own pool: one free connection is then left to show the setting.
    let other = PgPool::connect(&registry_url()).await.unwrap();
    let mut held = other.begin().await.unwrap();
    rustango::testkit::sql::query(&format!("SELECT * FROM \"{slug}\".held"))
        .execute(&mut *held)
        .await
        .unwrap();
    let err = purge_on(&pool, &slug).await.expect_err("locked");
    assert!(matches!(err, TenancyError::InUse { .. }), "{err:?}");
    assert!(err.to_string().contains(&slug), "{err}");
    assert_eq!(tables().await, before, "a failed drop took a table");
    assert_eq!(lock_timeout().await, waits, "the purge's wait leaked");
    assert!(!org_active(&pool, &slug).await);
    held.rollback().await.unwrap();
    other.close().await;

    let report = purge_on(&pool, &slug).await.expect("purge again");
    assert_eq!(report.schema_dropped.as_deref(), Some(slug.as_str()));
    assert_eq!(tables().await, 0);
}

/// A lock on the database itself, held by a session outside it: "in use",
/// and the database takes connections again.
#[cfg(feature = "postgres")]
#[tokio::test]
#[allow(irrefutable_let_patterns)]
async fn database_purge_reports_a_locked_database_and_runs_again() {
    let _guard = rustango::testkit::matrix::live_lock().lock().await;
    let Some(pool) = rustango::testkit::matrix::Backend::Postgres.pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    setup(&pool).await;
    let Pool::Postgres(pg) = &pool else {
        unreachable!()
    };
    let (org, db) = org_with_database(&pool, "lock").await;
    let mut held = pg.begin().await.unwrap();
    rustango::testkit::sql::query(&format!("COMMENT ON DATABASE \"{db}\" IS 'held'"))
        .execute(&mut *held)
        .await
        .unwrap();

    let err = purge_on(&pool, &org.slug).await.expect_err("locked");
    assert!(matches!(err, TenancyError::InUse { .. }), "{err:?}");
    assert!(err.to_string().contains(&db), "{err}");
    assert!(database_exists(&pool, &db).await);
    let open = PgPool::connect(org.database_url.as_deref().unwrap())
        .await
        .expect("the database still refuses connections");
    open.close().await;
    held.rollback().await.unwrap();

    let report = purge_on(&pool, &org.slug).await.expect("purge again");
    assert!(report.database_dropped.is_some());
    assert!(!database_exists(&pool, &db).await);
}
