//! `purge_pending` holds no database lock while it waits on storage,
//! and a finalize racing it cannot revive a row it is purging.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "media",
    feature = "testkit"
))]

use serde_json::json;
use std::sync::{atomic, Arc};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeZone as _, Utc};
use rustango::core::Column as _;
use rustango::media::{Media, MediaCollection, MediaManager, MediaTag, MediaTagLink, SaveOpts};
use rustango::sql::{Auto, FetcherPool as _, Pool, UpdaterPool as _};
use rustango::storage::{InMemoryStorage, ObjectMeta, Storage, StorageError, StorageRegistry};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::tri_dialect_test;
use tokio::sync::Notify;

async fn setup(pool: &Pool) {
    // Child-first: tag links hold FKs into the tag table.
    for t in ["rustango_media_tag_links", "rustango_media_tags"] {
        drop_table(pool, t).await;
    }
    fresh_table::<Media>(pool).await;
    fresh_table::<MediaCollection>(pool).await;
    fresh_table::<MediaTag>(pool).await;
    fresh_table::<MediaTagLink>(pool).await;
}

/// Parks a call until the test lets it go.
#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

impl Gate {
    async fn pass(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }

    async fn wait_entered(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.entered.notified())
            .await
            .expect("the call never reached storage");
    }
}

/// In-memory storage whose `delete` and `metadata` can be held open.
#[derive(Default)]
struct GatedStorage {
    inner: InMemoryStorage,
    delete: Option<Arc<Gate>>,
    metadata: Option<Arc<Gate>>,
    fail_delete: std::sync::atomic::AtomicBool,
    /// Keys whose delete fails.
    fail_key: Option<fn(&str) -> bool>,
}

#[async_trait]
impl Storage for GatedStorage {
    async fn save(&self, key: &str, data: &[u8]) -> Result<(), StorageError> {
        self.inner.save(key, data).await
    }
    async fn save_with_content_type(
        &self,
        key: &str,
        data: &[u8],
        content_type: Option<&str>,
    ) -> Result<(), StorageError> {
        self.inner
            .save_with_content_type(key, data, content_type)
            .await
    }
    async fn load(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        self.inner.load(key).await
    }
    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        if let Some(g) = &self.delete {
            g.pass().await;
        }
        if self.fail_delete.load(atomic::Ordering::SeqCst) || self.fail_key.is_some_and(|f| f(key))
        {
            return Err(StorageError::Io("bucket unreachable".into()));
        }
        self.inner.delete(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool, StorageError> {
        self.inner.exists(key).await
    }
    fn url(&self, key: &str) -> Option<String> {
        self.inner.url(key)
    }
    async fn metadata(&self, key: &str) -> Result<Option<ObjectMeta>, StorageError> {
        if let Some(g) = &self.metadata {
            g.pass().await;
        }
        self.inner.metadata(key).await
    }
}

fn manager(pool: &Pool, storage: GatedStorage) -> MediaManager {
    let registry = StorageRegistry::new()
        .set("default", Arc::new(storage))
        .with_default("default");
    MediaManager::new(pool.clone(), registry)
}

/// A `pending` upload old enough for any sweep.
async fn seed_pending(mgr: &MediaManager, pool: &Pool) -> i64 {
    let m = mgr
        .save_bytes(
            SaveOpts::new("default", b"x".to_vec(), "text/plain", "x.txt")
                .with_key_prefix("t/".into())
                .with_uploaded_by_id(None)
                .with_collection_id(None)
                .with_metadata(json!({})),
        )
        .await
        .expect("seed");
    let Auto::Set(id) = m.id else { panic!("no id") };
    Media::objects()
        .where_(Media::id.eq(id))
        .update()
        .set("status", "pending")
        .set(
            "uploaded_at",
            Utc.with_ymd_and_hms(2000, 1, 1, 0, 0, 0).unwrap(),
        )
        .execute(pool)
        .await
        .expect("age it");
    id
}

async fn row_count(pool: &Pool, id: i64) -> usize {
    Media::objects()
        .with_trashed()
        .where_(Media::id.eq(id))
        .fetch(pool)
        .await
        .expect("read back")
        .len()
}

/// Another writer gets through while the sweep waits on the bucket.
async fn storage_call_holds_no_lock(pool: &Pool) {
    let gate = Arc::new(Gate::default());
    let mgr = manager(
        pool,
        GatedStorage {
            delete: Some(gate.clone()),
            ..GatedStorage::default()
        },
    );
    let id = seed_pending(&mgr, pool).await;
    let sweep = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.purge_pending(Duration::ZERO).await }
    });
    gate.wait_entered().await;

    let write = Media::objects()
        .where_(Media::id.eq(id))
        .update()
        .set("original_filename", "renamed.txt")
        .execute(pool);
    let r = tokio::time::timeout(Duration::from_secs(3), write).await;
    gate.release.notify_one();
    assert!(
        matches!(r, Ok(Ok(_))),
        "a write blocked or failed while purge_pending waited on storage: {r:?}"
    );
    assert_eq!(sweep.await.unwrap().expect("sweep"), 1);
    assert_eq!(row_count(pool, id).await, 0, "row survived the purge");
}

/// A finalize that read the row before the sweep claimed it does not
/// mark it ready behind the sweep's back.
async fn finalize_cannot_revive_a_claimed_row(pool: &Pool) {
    let (meta_gate, delete_gate) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let mgr = manager(
        pool,
        GatedStorage {
            delete: Some(delete_gate.clone()),
            metadata: Some(meta_gate.clone()),
            ..GatedStorage::default()
        },
    );
    let id = seed_pending(&mgr, pool).await;
    let finalize = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.finalize_upload(id).await }
    });
    meta_gate.wait_entered().await;
    let sweep = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.purge_pending(Duration::ZERO).await }
    });
    delete_gate.wait_entered().await;
    meta_gate.release.notify_one();
    let finalized = tokio::time::timeout(Duration::from_secs(10), finalize)
        .await
        .expect("finalize hung")
        .unwrap();
    delete_gate.release.notify_one();
    let purged = sweep.await.unwrap().expect("sweep");

    assert!(
        finalized.is_err(),
        "finalize confirmed a row the sweep was deleting: {finalized:?}"
    );
    assert_eq!(purged, 1);
    assert_eq!(row_count(pool, id).await, 0, "row survived the purge");
}

/// A failed object delete keeps the row, and the next sweep retries it.
async fn storage_error_keeps_the_row_for_the_next_sweep(pool: &Pool) {
    let storage = Arc::new(GatedStorage::default());
    storage.fail_delete.store(true, atomic::Ordering::SeqCst);
    let registry = StorageRegistry::new()
        .set("default", storage.clone())
        .with_default("default");
    let mgr = MediaManager::new(pool.clone(), registry);
    let id = seed_pending(&mgr, pool).await;

    assert!(mgr.purge_pending(Duration::ZERO).await.is_err());
    assert_eq!(
        row_count(pool, id).await,
        1,
        "row dropped on a storage error"
    );

    storage.fail_delete.store(false, atomic::Ordering::SeqCst);
    assert_eq!(mgr.purge_pending(Duration::ZERO).await.expect("retry"), 1);
    assert_eq!(row_count(pool, id).await, 0);
}

/// A pending row younger than the longest upload URL is kept: its URL
/// may still land an object, which nothing would then track.
async fn a_pending_row_outlives_its_upload_url(pool: &Pool) {
    let mgr = manager(pool, GatedStorage::default());
    // Ten minutes in, and just past the 1 h URL (a slow PUT, a skewed clock).
    for age in [10, 70] {
        let id = seed_pending(&mgr, pool).await;
        Media::objects()
            .where_(Media::id.eq(id))
            .update()
            .set("uploaded_at", Utc::now() - chrono::Duration::minutes(age))
            .execute(pool)
            .await
            .expect("make it recent");
        assert_eq!(mgr.purge_pending(Duration::ZERO).await.expect("sweep"), 0);
        assert_eq!(row_count(pool, id).await, 1, "purged {age} min in");
    }

    let old = seed_pending(&mgr, pool).await;
    assert_eq!(mgr.purge_pending(Duration::ZERO).await.expect("sweep"), 1);
    assert_eq!(row_count(pool, old).await, 0);
}

/// The orphan sweep waits for the upload URL too: a file sent after the row
/// is gone is one nothing finds.
async fn a_deleted_pending_row_outlives_its_upload_url(pool: &Pool) {
    let mgr = manager(pool, GatedStorage::default());
    let id = seed_pending(&mgr, pool).await;
    let uploaded = |at: chrono::DateTime<Utc>| async move {
        Media::objects()
            .with_trashed()
            .where_(Media::id.eq(id))
            .update()
            .set("uploaded_at", at)
            .set("deleted_at", Utc::now() - chrono::Duration::minutes(1))
            .execute(pool)
            .await
            .expect("age the row");
    };
    uploaded(Utc::now() - chrono::Duration::minutes(5)).await;
    assert_eq!(mgr.purge_orphans(Duration::ZERO).await.unwrap(), 0);
    assert_eq!(row_count(pool, id).await, 1, "its upload URL still works");
    uploaded(Utc::now() - chrono::Duration::hours(2)).await;
    assert_eq!(mgr.purge_orphans(Duration::ZERO).await.unwrap(), 1);
}

/// `total` soft-deleted rows with generated-shape keys numbered `0`.. in id order.
async fn seed_orphans(pool: &Pool, total: usize) {
    use rustango::core::{BulkInsertQuery, Model as _, SqlValue};
    let gone = Utc.with_ymd_and_hms(2000, 1, 1, 0, 0, 0).unwrap();
    for start in (0..total).step_by(1_000) {
        let rows = (start..(start + 1_000).min(total))
            .map(|i| {
                vec![
                    SqlValue::String("default".into()),
                    SqlValue::String(format!("o/00000000-0000-4000-8000-{i:012}-x")),
                    SqlValue::String("text/plain".into()),
                    SqlValue::I64(1),
                    SqlValue::String("o.txt".into()),
                    SqlValue::String("ready".into()),
                    SqlValue::Json(json!({})),
                    SqlValue::DateTime(gone),
                ]
            })
            .collect();
        let q = BulkInsertQuery::new(
            Media::SCHEMA,
            vec![
                "disk",
                "storage_key",
                "mime",
                "size_bytes",
                "original_filename",
                "status",
                "metadata",
                "deleted_at",
            ],
            rows,
        );
        rustango::sql::bulk_insert_pool(&q, pool)
            .await
            .expect("seed orphans");
    }
}

/// One orphan sweep reads a bounded page, not every soft-deleted row.
async fn the_orphan_sweep_reads_a_bounded_page(pool: &Pool) {
    seed_orphans(pool, 10_050).await;
    let mgr = manager(pool, GatedStorage::default());
    let page = mgr
        .purge_orphans_dry_run(Duration::ZERO)
        .await
        .expect("dry run");
    assert_eq!(page.len(), 10_000);
}

/// A full page of rows the sweep fails on does not starve the rows after it.
async fn failed_orphans_do_not_starve_the_rest(pool: &Pool) {
    seed_orphans(pool, 10_050).await;
    let fail_first_page = |key: &str| {
        key.strip_prefix("o/00000000-0000-4000-8000-")
            .and_then(|n| n.get(..12)?.parse::<usize>().ok())
            .is_some_and(|n| n < 10_000)
    };
    let mgr = manager(
        pool,
        GatedStorage {
            fail_key: Some(fail_first_page),
            ..GatedStorage::default()
        },
    );
    assert!(mgr.purge_orphans(Duration::ZERO).await.is_err());
    use rustango::sql::CounterPool as _;
    let left = Media::objects().with_trashed().count(pool);
    let left = left.await.expect("count");
    assert_eq!(left, 10_000, "rows past the failed page were not purged");
}

/// `disk` and `storage_key` are the server's: a REST edit of a row leaves
/// them, so the row cannot be pointed at another object.
#[cfg_attr(not(feature = "admin"), allow(unused_variables))]
async fn generic_writes_cannot_repoint_a_row(pool: &Pool) {
    #[cfg(feature = "admin")]
    viewset_cannot_repoint(pool).await;
}

#[cfg(feature = "admin")]
async fn viewset_cannot_repoint(pool: &Pool) {
    use rustango::core::Model as _;
    let mgr = manager(pool, GatedStorage::default());
    let id = seed_pending(&mgr, pool).await;
    let before = Media::objects()
        .where_(Media::id.eq(id))
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    let fields: Vec<&str> = Media::SCHEMA.scalar_fields().map(|f| f.name).collect();
    let app = rustango::api::viewset::ViewSet::for_model(Media::SCHEMA, &fields)
        .allow_anonymous()
        .router("/media", pool.clone());
    let body = json!({
        "disk": "other-tenant", "storage_key": "victim/secret.png",
        "original_filename": "renamed.txt",
    });
    let resp = tower::ServiceExt::oneshot(
        app,
        axum::http::Request::builder()
            .method(axum::http::Method::PATCH)
            .uri(format!("/media/{id}"))
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    let row = Media::objects()
        .where_(Media::id.eq(id))
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(row.original_filename, "renamed.txt");
    assert_eq!(
        (row.disk, row.storage_key),
        (before.disk, before.storage_key)
    );
}

/// A row whose key the manager did not generate is never purged: the
/// object it names stays, and so does the row.
async fn purge_deletes_only_a_generated_key(pool: &Pool) {
    let storage = Arc::new(GatedStorage::default());
    storage.inner.save("victim/secret.png", b"x").await.unwrap();
    let registry = StorageRegistry::new()
        .set("default", storage.clone())
        .with_default("default");
    let mgr = MediaManager::new(pool.clone(), registry);
    let id = seed_pending(&mgr, pool).await;
    Media::objects()
        .where_(Media::id.eq(id))
        .update()
        .set("storage_key", "victim/secret.png")
        .execute(pool)
        .await
        .unwrap();
    let row = Media::objects()
        .where_(Media::id.eq(id))
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    let e = mgr.purge(&row).await.expect_err("a foreign key was purged");
    assert!(
        e.to_string()
            .contains("not one the media manager generated"),
        "{e}"
    );
    assert!(storage.inner.exists("victim/secret.png").await.unwrap());
    assert_eq!(row_count(pool, id).await, 1);
}

/// A file and a folder deleted in the admin go to the trash, can come back,
/// and the sweep removes the row with its object.
#[cfg_attr(not(feature = "admin"), allow(unused_variables))]
async fn an_admin_delete_goes_to_the_trash(pool: &Pool) {
    #[cfg(feature = "admin")]
    admin_trash(pool).await;
}

#[cfg(feature = "admin")]
async fn admin_post(pool: &Pool, uri: String, form: String) {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build();
    let req = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri(&uri)
        .header(
            axum::http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(axum::body::Body::from(form))
        .unwrap();
    let status = tower::ServiceExt::oneshot(app, req).await.unwrap().status();
    assert!(
        status.is_success() || status.is_redirection(),
        "{uri}: {status}"
    );
}

#[cfg(feature = "admin")]
async fn admin_trash(pool: &Pool) {
    use rustango::core::Model as _;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
    let storage = Arc::new(GatedStorage::default());
    let registry = StorageRegistry::new()
        .set("default", storage.clone())
        .with_default("default");
    let mgr = MediaManager::new(pool.clone(), registry);
    let folder = mgr.create_collection("F", "f", None, "").await.unwrap();
    let Auto::Set(folder) = folder.id else {
        panic!("no id")
    };
    let opts =
        SaveOpts::new("default", b"x".to_vec(), "text/plain", "x.txt").with_key_prefix("t/".into());
    let m = mgr.save_bytes(opts).await.unwrap();
    let Auto::Set(id) = m.id else { panic!("no id") };
    let (media, folders) = (Media::SCHEMA.table, MediaCollection::SCHEMA.table);

    admin_post(pool, format!("/{media}/{id}/delete"), String::new()).await;
    let trashed = mgr.get_including_deleted(id).await.unwrap();
    assert!(trashed.expect("the row is gone").deleted_at.is_some());
    assert!(mgr.get(id).await.unwrap().is_none());
    let seen = Media::objects().where_(Media::id.eq(id)).fetch(pool).await;
    assert!(seen.unwrap().is_empty(), "`objects()` shows a trashed file");
    admin_post(
        pool,
        format!("/{media}/__action"),
        format!("action=restore_selected&_selected={id}&trashed=1"),
    )
    .await;
    assert!(mgr.get(id).await.unwrap().is_some(), "not restored");

    admin_post(pool, format!("/{media}/{id}/delete"), String::new()).await;
    assert!(storage.inner.exists(&m.storage_key).await.unwrap());
    let old = Utc::now() - chrono::Duration::days(2);
    Media::objects()
        .only_trashed()
        .where_(Media::id.eq(id))
        .update()
        .set("deleted_at", old)
        .execute(pool)
        .await
        .unwrap();
    let day = Duration::from_secs(86_400);
    assert_eq!(mgr.purge_orphans(day).await.unwrap(), 1);
    assert_eq!(row_count(pool, id).await, 0);
    assert!(
        !storage.inner.exists(&m.storage_key).await.unwrap(),
        "the file outlived its row"
    );

    admin_post(pool, format!("/{folders}/{folder}/delete"), String::new()).await;
    assert!(mgr.get_collection(folder).await.unwrap().is_none());
    let kept = MediaCollection::objects().only_trashed().fetch(pool).await;
    assert_eq!(kept.unwrap().len(), 1, "the folder is not in the trash");
    // Its slug is free for the manager.
    mgr.create_collection("F", "f", None, "").await.unwrap();
}

/// The soft-delete mark is no schema change: a project needs no migration.
#[test]
fn the_trash_needs_no_migration() {
    use rustango::core::{Model as _, ModelSchema};
    use rustango::migrate::{detect_changes, SchemaSnapshot};
    for now in [Media::SCHEMA, MediaCollection::SCHEMA] {
        assert_eq!(now.soft_delete_column, Some("deleted_at"));
        let mut plain: ModelSchema = *now;
        plain.soft_delete_column = None;
        let was = SchemaSnapshot::from_models_forced(&[&plain]);
        let now = SchemaSnapshot::from_models_forced(&[now]);
        assert!(detect_changes(&was, &now).is_empty());
    }
}

tri_dialect_test!(
    setup: setup,
    sqlite: file,
    scenarios: [
        storage_call_holds_no_lock,
        finalize_cannot_revive_a_claimed_row,
        storage_error_keeps_the_row_for_the_next_sweep,
        a_pending_row_outlives_its_upload_url,
        a_deleted_pending_row_outlives_its_upload_url,
        the_orphan_sweep_reads_a_bounded_page,
        failed_orphans_do_not_starve_the_rest,
        generic_writes_cannot_repoint_a_row,
        purge_deletes_only_a_generated_key,
        an_admin_delete_goes_to_the_trash,
    ]
);
