#![cfg(all(feature = "sqlite", feature = "media", feature = "testkit"))]
//! The media surface must not contradict itself about what is deleted.
//!
//! Every read of "is this row gone?" must agree:
//!
//! - `popular_tags` and `list_with_tag` both leave out soft-deleted
//!   media, so `GET /tags/popular` and `GET /tags/{slug}/media` agree.
//! - `purge` removes a row's tag links with it, or the nightly sweep
//!   would inflate tag counts.
//! - `delete_collection` takes the children with it: a child pointing at a
//!   deleted parent makes `collection_path` on the subtree a permanent
//!   error.
//! - `purge` keeps the row when the storage delete fails. The row is the
//!   only record of the key, so dropping it would leak the object while
//!   `purge` says `Ok(())`, which a caller reads as "access revoked".

use rustango::core::SqlValue;
use rustango::{sql, testkit};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

use rustango::media::{Media, MediaManager, SaveOpts};
use rustango::sql::{Auto, Pool, SqlitePoolOptions};
use rustango::storage::{InMemoryStorage, StorageError, StorageRegistry};

async fn manager() -> MediaManager {
    manager_with_pool().await.0
}

/// Same, but hands back the pool so a test can reach the database
/// directly — needed to install a trigger that fails one statement.
async fn manager_with_pool() -> (MediaManager, Pool) {
    // `min_connections(2)` is load-bearing, not arbitrary: it opens both
    // connections eagerly, so a seed on one and a read on the other
    // would fail loudly if `sqlite::memory:` did not share a single
    // database across the pool. Every test here seeds then reads back,
    // which is the control. Dropping it to 1 would make the suite pass
    // for a reason it does not intend.
    let pool = SqlitePoolOptions::new()
        .min_connections(2)
        .max_connections(2)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite connect");
    let pool_enum = Pool::Sqlite(pool);
    testkit::migrate_framework(&pool_enum)
        .await
        .expect("migrate framework media tables");
    let registry = StorageRegistry::new()
        .set("default", Arc::new(InMemoryStorage::new()))
        .with_default("default");
    (MediaManager::new(pool_enum.clone(), registry), pool_enum)
}

async fn seed(mgr: &MediaManager, collection_id: Option<i64>) -> Media {
    mgr.save_bytes(
        SaveOpts::new("default", b"x".to_vec(), "text/plain", "x.txt")
            .with_key_prefix("t/".into())
            .with_uploaded_by_id(Some(1))
            .with_collection_id(collection_id)
            .with_metadata(json!({})),
    )
    .await
    .expect("seed")
}

fn id_of(m: &Media) -> i64 {
    match m.id {
        Auto::Set(v) => v,
        _ => panic!("no id"),
    }
}

async fn use_count(mgr: &MediaManager, slug: &str) -> i64 {
    mgr.popular_tags(100)
        .await
        .expect("popular_tags")
        .into_iter()
        .find(|(t, _)| t.slug == slug)
        .map(|(_, n)| n)
        .unwrap_or(0)
}

/// `popular_tags` and `list_with_tag` must agree about what exists.
#[tokio::test]
async fn a_soft_deleted_row_is_not_counted_as_a_tag_use() {
    let mgr = manager().await;
    let a = seed(&mgr, None).await;
    let b = seed(&mgr, None).await;
    mgr.tag(id_of(&a), &["featured"]).await.expect("tag a");
    mgr.tag(id_of(&b), &["featured"]).await.expect("tag b");

    assert_eq!(
        use_count(&mgr, "featured").await,
        2,
        "control: both counted"
    );

    mgr.delete(&a).await.expect("soft delete a");
    mgr.delete(&b).await.expect("soft delete b");

    let listed = mgr
        .list_with_tag("featured", 100, 0)
        .await
        .expect("list_with_tag")
        .len();
    let counted = use_count(&mgr, "featured").await;

    assert_eq!(listed, 0, "control: list_with_tag excludes soft-deleted");
    assert_eq!(
        counted, 0,
        "popular_tags reported {counted} uses of `featured` while list_with_tag \
         returned {listed} rows. Both are API-reachable (GET /tags/popular and \
         GET /tags/{{slug}}/media), so the surface contradicts itself — and the \
         count of soft-deleted rows leaks through a listing grant."
    );
}

/// A hard delete must not leave tag links behind.
#[tokio::test]
async fn purging_a_row_reclaims_its_tag_links() {
    let mgr = manager().await;
    let m = seed(&mgr, None).await;
    let id = id_of(&m);
    mgr.tag(id, &["archived"]).await.expect("tag");

    assert_eq!(
        use_count(&mgr, "archived").await,
        1,
        "control: counted once"
    );

    mgr.purge(&m).await.expect("purge");

    assert!(
        mgr.tags_for(id).await.expect("tags_for").is_empty(),
        "the media row is gone but its tag links survive — `media_id` carries no \
         foreign key, so nothing reclaims them"
    );
    let after = use_count(&mgr, "archived").await;
    assert_eq!(
        after, 0,
        "`archived` still reports {after} uses after the only row carrying it was \
         purged — a permanent phantom, manufactured by the nightly sweep itself"
    );
}

/// `purge` keeps the row on error, so it must keep its links too.
#[tokio::test]
async fn a_failed_purge_keeps_the_tag_links() {
    let (mgr, pool) = manager_with_pool().await;
    let m = seed(&mgr, None).await;
    mgr.tag(id_of(&m), &["kept"]).await.expect("tag");
    sql::raw_execute_pool(
        "CREATE TRIGGER fail_media_delete BEFORE DELETE ON rustango_media \
         BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
        Vec::new(),
        &pool,
    )
    .await
    .expect("install trigger");
    assert!(mgr.purge(&m).await.is_err(), "control: the purge must fail");
    assert_eq!(use_count(&mgr, "kept").await, 1, "links gone, row kept");
}

/// Deleting a collection must not leave its children dangling.
#[tokio::test]
async fn deleting_a_collection_takes_its_subtree_with_it() {
    let mgr = manager().await;
    let parent = mgr
        .create_collection("Parent", "parent", None, "")
        .await
        .expect("parent");
    let pid = match parent.id {
        Auto::Set(v) => v,
        _ => panic!("no id"),
    };
    let child = mgr
        .create_collection("Child", "child", Some(pid), "")
        .await
        .expect("child");
    let cid = match child.id {
        Auto::Set(v) => v,
        _ => panic!("no id"),
    };
    let inside = seed(&mgr, Some(cid)).await;

    mgr.delete_collection(pid).await.expect("delete parent");

    // The collection the caller *named*, asserted first and separately.
    //
    // The original version of this test checked only that the child was
    // gone and the media orphaned — so when a bind-order bug put the
    // first id into `deleted_at` and the timestamp into the `IN` list,
    // the named collection silently survived on SQLite and MySQL and
    // this suite stayed green. `collect_descendant_ids` returns the root
    // first, so the named row is precisely the one that broke.
    assert!(
        mgr.get_collection(pid).await.expect("get parent").is_none(),
        "the collection that was named is still live after delete_collection —          the one row the caller explicitly asked to delete"
    );

    let visible: Vec<String> = mgr
        .list_collections_paged(1000, 0)
        .await
        .expect("list")
        .into_iter()
        .map(|c| c.slug)
        .collect();
    assert!(
        !visible.contains(&"child".to_owned()),
        "the child collection is still listed after its parent was deleted, pointing \
         at a parent that no longer resolves — a tree renderer gets a dangling edge, \
         and `collection_path` on the subtree is a permanent error. Listed: {visible:?}"
    );

    // The documented contract: media inside is orphaned, not deleted.
    // That must hold for the whole subtree, not just the top level.
    let still_there = mgr.get(id_of(&inside)).await.expect("get");
    assert!(
        still_there.is_some(),
        "media inside a descendant collection was deleted — the contract is that it \
         is orphaned, not destroyed"
    );
    assert_eq!(
        still_there.and_then(|m| m.collection_id),
        None,
        "media inside a descendant collection kept a collection_id pointing at a \
         deleted collection"
    );
}

/// A collection with no children is the case that broke.
///
/// With one id in the list, a bind-order error is total: the single id
/// goes into `deleted_at` and the timestamp into `IN (…)`, so the
/// `UPDATE` matches nothing. On SQLite that is a silent no-op — the row
/// stays live while its media has already been orphaned, which is worse
/// than either outcome alone. On MySQL it is `ERROR 1292, Incorrect
/// datetime value: '1' for column 'deleted_at'`.
#[tokio::test]
async fn deleting_a_childless_collection_deletes_it() {
    let mgr = manager().await;
    let c = mgr
        .create_collection("Leaf", "leaf", None, "")
        .await
        .expect("leaf");
    let cid = match c.id {
        Auto::Set(v) => v,
        _ => panic!("no id"),
    };
    let inside = seed(&mgr, Some(cid)).await;

    mgr.delete_collection(cid).await.expect("delete leaf");

    assert!(
        mgr.get_collection(cid).await.expect("get").is_none(),
        "a childless collection was not deleted"
    );
    let live: Vec<String> = mgr
        .list_collections_paged(1000, 0)
        .await
        .expect("list")
        .into_iter()
        .map(|c| c.slug)
        .collect();
    assert!(
        !live.contains(&"leaf".to_owned()),
        "a childless collection is still listed after deletion: {live:?}"
    );
    // And the media it held was still orphaned, so the two halves agree.
    assert_eq!(
        mgr.get(id_of(&inside))
            .await
            .expect("get media")
            .and_then(|m| m.collection_id),
        None,
        "media was not orphaned"
    );
}

/// Deep tree: every level goes, and the root is not special-cased away.
#[tokio::test]
async fn a_deep_subtree_is_deleted_at_every_level() {
    let mgr = manager().await;
    let mut parent: Option<i64> = None;
    let mut ids = Vec::new();
    for i in 0..6 {
        let c = mgr
            .create_collection(format!("L{i}"), format!("l{i}"), parent, "")
            .await
            .expect("level");
        let id = match c.id {
            Auto::Set(v) => v,
            _ => panic!("no id"),
        };
        ids.push(id);
        parent = Some(id);
    }
    let deepest = seed(&mgr, Some(*ids.last().unwrap())).await;

    mgr.delete_collection(ids[0]).await.expect("delete root");

    let live: Vec<String> = mgr
        .list_collections_paged(1000, 0)
        .await
        .expect("list")
        .into_iter()
        .map(|c| c.slug)
        .collect();
    assert!(
        live.is_empty(),
        "levels survived a subtree delete: {live:?} — the root is the CTE anchor and \
         is the level most likely to be mishandled"
    );
    assert!(
        mgr.get(id_of(&deepest)).await.expect("get").is_some(),
        "media five levels down was destroyed; the contract is that it is orphaned"
    );
}

// `purge_pending` needs a presigning backend; `media_sqlite_live.rs` covers it.

/// A failed collection delete must not leave the media orphaned.
///
/// `delete_collection` is orphan-then-soft-delete. Run as two separate
/// statements, a failure of the second left the first committed: the
/// collection still live, every media row under it orphaned, and the
/// previous `collection_id` recorded nowhere. No undo, no log line, and
/// nothing in the error saying the orphaning had already happened — so
/// a retry "succeeds" with the association permanently gone. Any
/// mid-request blip does it: a failover, a lock timeout, a reset
/// connection.
///
/// The trigger fires on `UPDATE OF deleted_at` specifically. A cruder
/// break — renaming the collections table — makes the call fail at
/// `collect_descendant_ids`, which reads that same table, so the
/// orphaning never runs and the test passes while proving nothing.
#[tokio::test]
async fn a_failed_collection_delete_orphans_nothing() {
    let (mgr, pool) = manager_with_pool().await;
    let c = mgr
        .create_collection("Doomed", "doomed", None, "")
        .await
        .expect("collection");
    let cid = match c.id {
        Auto::Set(v) => v,
        _ => panic!("no id"),
    };
    let inside = seed(&mgr, Some(cid)).await;

    sql::raw_execute_pool(
        "CREATE TRIGGER fail_soft_delete \
         BEFORE UPDATE OF deleted_at ON rustango_media_collections \
         BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
        Vec::new(),
        &pool,
    )
    .await
    .expect("install trigger");

    let err = mgr.delete_collection(cid).await;
    assert!(
        err.is_err(),
        "control: the delete must fail, or this test proves nothing"
    );

    // The orphaning is the first statement. Without a transaction it has
    // already committed by the time the second one fails.
    let after = mgr
        .get(id_of(&inside))
        .await
        .expect("get media")
        .expect("media row still exists");
    assert_eq!(
        after.collection_id,
        Some(cid),
        "the delete failed but the media was already orphaned — its previous \
         collection_id is recorded nowhere, so this is unrecoverable and a retry \
         cannot restore it"
    );
    assert!(
        mgr.get_collection(cid).await.expect("get").is_some(),
        "control: the collection should still be live after a failed delete"
    );
}

// =====================================================================
// `purge` claimed to revoke access and threw the failure away
// =====================================================================

/// `InMemoryStorage`, except `delete` fails for keys under `boom/`.
///
/// A double rather than a real backend because the failure being
/// guarded is the one a real backend only produces on a bad day —
/// expired credentials, a bucket policy change, a network partition.
struct FlakyDelete(InMemoryStorage);

#[rustango::storage::async_trait]
impl rustango::storage::Storage for FlakyDelete {
    async fn save(&self, key: &str, data: &[u8]) -> Result<(), StorageError> {
        self.0.save(key, data).await
    }
    async fn load(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        self.0.load(key).await
    }
    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        if key.starts_with("boom/") {
            return Err(StorageError::Io("simulated delete failure".into()));
        }
        self.0.delete(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool, StorageError> {
        self.0.exists(key).await
    }
    fn url(&self, key: &str) -> Option<String> {
        self.0.url(key)
    }
}

async fn flaky_manager() -> MediaManager {
    let pool = SqlitePoolOptions::new()
        .min_connections(2)
        .max_connections(2)
        .connect("sqlite::memory:")
        .await
        .expect("sqlite connect");
    let pool = Pool::Sqlite(pool);
    testkit::migrate_framework(&pool)
        .await
        .expect("migrate framework media tables");
    let registry = StorageRegistry::new()
        .set("default", Arc::new(FlakyDelete(InMemoryStorage::new())))
        .with_default("default");
    MediaManager::new(pool, registry)
}

async fn seed_under(mgr: &MediaManager, prefix: &str) -> Media {
    mgr.save_bytes(
        SaveOpts::new("default", b"x".to_vec(), "text/plain", "x.txt")
            .with_key_prefix(prefix.into())
            .with_uploaded_by_id(Some(1))
            .with_collection_id(None)
            .with_metadata(json!({})),
    )
    .await
    .expect("seed")
}

/// The row is the only record that the storage object exists. Dropping
/// it after a failed delete leaks the object permanently and leaves
/// every presigned URL for it resolving until its TTL — while `purge`
/// returns `Ok(())`, the one answer that means "revoked".
#[tokio::test]
async fn a_failed_storage_delete_does_not_take_the_row_with_it() {
    let mgr = flaky_manager().await;
    let doomed = seed_under(&mgr, "boom/").await;
    let id = id_of(&doomed);
    mgr.delete(&doomed).await.expect("soft delete");

    let err = mgr.purge(&doomed).await;
    assert!(
        err.is_err(),
        "purge reported success while the storage object survived — a presigned \
         URL minted before it keeps resolving, and `Ok(())` is what a caller \
         reads as `revoked`"
    );

    let row = sql::raw_query_pool::<(i64,)>(
        "SELECT id FROM rustango_media WHERE id = ?",
        vec![SqlValue::I64(id)],
        mgr.pool(),
    )
    .await
    .expect("read back");
    assert_eq!(
        row.len(),
        1,
        "the storage delete failed and the row was deleted anyway. The row is \
         how `orphans_older_than` finds the key, so nothing will ever look for \
         that object again"
    );
}

/// One unreachable object must not strand every other orphan forever.
#[tokio::test]
async fn one_unreachable_object_does_not_stop_the_sweep() {
    let mgr = flaky_manager().await;
    let ok_a = seed_under(&mgr, "fine/").await;
    let bad = seed_under(&mgr, "boom/").await;
    let ok_b = seed_under(&mgr, "fine/").await;
    for m in [&ok_a, &bad, &ok_b] {
        mgr.delete(m).await.expect("soft delete");
    }

    assert_eq!(
        mgr.purge_orphans_dry_run(Duration::ZERO)
            .await
            .expect("dry run")
            .len(),
        3,
        "control: all three must be in scope for the sweep, or the assertions \
         below are measuring an empty set"
    );

    let result = mgr.purge_orphans(Duration::ZERO).await;
    assert!(
        result.is_err(),
        "a row was left in place and the sweep reported success — a scheduler \
         logging a clean run cannot tell that from one that purged everything"
    );

    let left = mgr
        .purge_orphans_dry_run(Duration::ZERO)
        .await
        .expect("dry run");
    let keys: Vec<&str> = left.iter().map(|m| m.storage_key.as_str()).collect();
    assert_eq!(
        keys.len(),
        1,
        "the sweep stopped at the first failure and left {keys:?} unpurged. \
         One bad object then blocks every other orphan on every future run, \
         because the sweep meets it again each time"
    );
    assert!(
        keys[0].starts_with("boom/"),
        "the wrong row survived: {keys:?}"
    );
}

/// An unregistered disk must not skip the storage delete silently and then
/// drop the row: the same leak, without any backend failing at all.
#[tokio::test]
async fn purging_from_an_unregistered_disk_is_not_a_silent_success() {
    let mgr = manager().await;
    let m = seed(&mgr, None).await;
    let id = id_of(&m);
    mgr.delete(&m).await.expect("soft delete");

    let mut orphaned = m.clone();
    orphaned.disk = "retired-bucket".into();

    let err = mgr.purge(&orphaned).await;
    assert!(
        matches!(err, Err(rustango::media::MediaError::UnknownDisk(ref d)) if d == "retired-bucket"),
        "purging from a disk the registry does not know reported {err:?}; the \
         object cannot have been deleted, so this is not a success"
    );

    let row = sql::raw_query_pool::<(i64,)>(
        "SELECT id FROM rustango_media WHERE id = ?",
        vec![SqlValue::I64(id)],
        mgr.pool(),
    )
    .await
    .expect("read back");
    assert_eq!(row.len(), 1, "the row went with the unreachable disk");
}

// =====================================================================
// A failed `set_tags` left the row with neither tag set
// =====================================================================

/// `set_tags` was a bare `DELETE` followed by `tag()`. Anything failing
/// in between stripped every tag and put none back — and
/// `POST /media/{id}/tags` is the API-reachable caller, so a driver
/// blip mid-request destroyed a tag set nobody asked to clear.
///
/// Same shape as `a_failed_collection_delete_orphans_nothing` above:
/// the first statement had already committed when the second failed.
#[tokio::test]
async fn a_failed_set_tags_leaves_the_old_tags_in_place() {
    let (mgr, pool) = manager_with_pool().await;
    let m = seed(&mgr, None).await;
    let id = id_of(&m);
    mgr.tag(id, &["alpha", "beta"]).await.expect("seed tags");

    let before = {
        let mut v: Vec<String> = mgr
            .tags_for(id)
            .await
            .expect("tags_for")
            .into_iter()
            .map(|t| t.slug)
            .collect();
        v.sort();
        v
    };
    assert_eq!(
        before,
        vec!["alpha".to_owned(), "beta".to_owned()],
        "control: both tags must be set before the failure is simulated"
    );

    // Fail the *insert* half specifically. `ensure_tag` writes to
    // `rustango_media_tags`, a different table, so it still succeeds —
    // which is the realistic shape: the new tag exists, the link does
    // not.
    sql::raw_execute_pool(
        "CREATE TRIGGER fail_link_insert \
         BEFORE INSERT ON rustango_media_tag_links \
         BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
        Vec::new(),
        &pool,
    )
    .await
    .expect("install trigger");

    let err = mgr.set_tags(id, &["gamma"]).await;
    assert!(
        err.is_err(),
        "control: the insert must fail, or this test proves nothing"
    );

    let after = {
        let mut v: Vec<String> = mgr
            .tags_for(id)
            .await
            .expect("tags_for")
            .into_iter()
            .map(|t| t.slug)
            .collect();
        v.sort();
        v
    };
    assert_eq!(
        after, before,
        "a failed `set_tags` left the row with {after:?} — neither the old set nor \
         the new one. The delete had already committed when the insert failed, so \
         a tag set nobody asked to clear was destroyed by a driver error"
    );
}

/// …and it still replaces the set when nothing fails.
#[tokio::test]
async fn set_tags_still_replaces_the_whole_set() {
    let mgr = manager().await;
    let m = seed(&mgr, None).await;
    let id = id_of(&m);
    mgr.tag(id, &["old-one", "old-two"]).await.expect("seed");

    mgr.set_tags(id, &["new-one"]).await.expect("set_tags");

    let after: Vec<String> = mgr
        .tags_for(id)
        .await
        .expect("tags_for")
        .into_iter()
        .map(|t| t.slug)
        .collect();
    assert_eq!(
        after,
        vec!["new-one".to_owned()],
        "the transaction made `set_tags` a wall rather than a replace: {after:?}"
    );
}

// =====================================================================
// `purge_pending`: predicated per-row deletes, bounded
// =====================================================================
//
// It reads keys first, to delete the objects too, so each DELETE carries
// the status it was read with. These guards pin that it is predicated,
// keeps a surviving row's tags, and is bounded on every backend.

/// The predicate is on the destructive statement, so a row that is not
/// `pending` when the DELETE runs is not deleted — whatever it was when
/// the sweep started.
///
/// The guard gives the sweep a Ready row it would otherwise match on
/// age alone.
#[tokio::test]
async fn purge_pending_leaves_a_finalized_row_alone() {
    let (mgr, pool) = manager_with_pool().await;
    let pending = seed(&mgr, None).await;
    let ready = seed(&mgr, None).await;
    let pending_id = id_of(&pending);
    let ready_id = id_of(&ready);

    // Both old enough for a zero cutoff; one has finalized.
    sql::raw_execute_pool(
        "UPDATE rustango_media SET status = 'pending', uploaded_at = '2000-01-01 00:00:00'",
        Vec::new(),
        &pool,
    )
    .await
    .expect("age both rows");
    sql::raw_execute_pool(
        "UPDATE rustango_media SET status = 'ready' WHERE id = ?",
        vec![SqlValue::I64(ready_id)],
        &pool,
    )
    .await
    .expect("finalize one");

    let purged = mgr.purge_pending(Duration::ZERO).await.expect("sweep");
    assert_eq!(
        purged, 1,
        "control: exactly the one pending row should be purged, not {purged}"
    );

    let left: Vec<(i64,)> = sql::raw_query_pool(
        "SELECT id FROM rustango_media ORDER BY id",
        Vec::new(),
        &pool,
    )
    .await
    .expect("read back");
    assert_eq!(
        left.iter().map(|(id,)| *id).collect::<Vec<_>>(),
        vec![ready_id],
        "the finalized row was deleted. It is a Ready row with a real storage \
         object, and its client holds a 200 naming that id — nothing else records \
         the storage key, so the object leaks permanently"
    );
    assert_ne!(pending_id, ready_id, "control: two distinct rows");
}

/// A surviving row keeps its tags.
///
/// The unlink keys on "the media row is gone", not on a captured id
/// list, so it cannot strip a row the delete spared. The previous
/// version deleted links for every id it had captured, which stripped
/// exactly the row the predicate had just protected.
#[tokio::test]
async fn purge_pending_does_not_strip_tags_from_a_surviving_row() {
    let (mgr, pool) = manager_with_pool().await;
    let ready = seed(&mgr, None).await;
    let ready_id = id_of(&ready);
    mgr.tag(ready_id, &["keep-me"]).await.expect("tag");

    sql::raw_execute_pool(
        "UPDATE rustango_media SET status = 'ready', uploaded_at = '2000-01-01 00:00:00'",
        Vec::new(),
        &pool,
    )
    .await
    .expect("age and finalize");

    mgr.purge_pending(Duration::ZERO).await.expect("sweep");

    let tags: Vec<String> = mgr
        .tags_for(ready_id)
        .await
        .expect("tags_for")
        .into_iter()
        .map(|t| t.slug)
        .collect();
    assert_eq!(
        tags,
        vec!["keep-me".to_owned()],
        "a row the sweep correctly spared lost its tags anyway — the unlink and the \
         delete disagreed about which rows they meant"
    );
}

/// …and a purged row's links are reclaimed, including orphans older
/// versions of this function left behind.
#[tokio::test]
async fn purge_pending_reclaims_links_of_rows_it_deletes() {
    let (mgr, pool) = manager_with_pool().await;
    let doomed = seed(&mgr, None).await;
    let id = id_of(&doomed);
    mgr.tag(id, &["going"]).await.expect("tag");

    sql::raw_execute_pool(
        "UPDATE rustango_media SET status = 'pending', uploaded_at = '2000-01-01 00:00:00'",
        Vec::new(),
        &pool,
    )
    .await
    .expect("age");

    assert_eq!(
        mgr.purge_pending(Duration::ZERO).await.expect("sweep"),
        1,
        "control: the row is purged"
    );

    let links: Vec<(i64,)> = sql::raw_query_pool(
        "SELECT media_id FROM rustango_media_tag_links",
        Vec::new(),
        &pool,
    )
    .await
    .expect("read links");
    assert!(
        links.is_empty(),
        "the media row is gone and its tag links survive: {links:?}. `media_id` \
         carries no foreign key, so nothing else reclaims them and `popular_tags` \
         counts them forever"
    );
}

/// The sweep is bounded, and the bound is the same on every backend.
///
/// `PURGE_PENDING_BATCH` is 10 000. Seeding one more than that and
/// asserting the sweep stops at the batch proves the `LIMIT` is applied
/// — on PostgreSQL, MySQL and SQLite alike, because the number is the
/// framework's own constant rather than one backend's parameter
/// ceiling. The guard it replaces used SQLite's 32 766 and so could not
/// fail on the other two.
#[tokio::test]
async fn purge_pending_stops_at_one_batch() {
    let (mgr, pool) = manager_with_pool().await;

    let n = 10_001;
    let mut sql = String::from(
        "INSERT INTO rustango_media \
         (disk, storage_key, mime, size_bytes, original_filename, status, uploaded_at, metadata) \
         VALUES ",
    );
    for i in 0..n {
        if i > 0 {
            sql.push(',');
        }
        sql.push_str(
            "('default','00000000-0000-4000-8000-000000000000-k','text/plain',1,'x.txt',\
             'pending','2000-01-01 00:00:00','{}')",
        );
    }
    sql::raw_execute_pool(&sql, Vec::new(), &pool)
        .await
        .expect("seed a backlog");

    let first = mgr
        .purge_pending(Duration::ZERO)
        .await
        .expect("first sweep");
    assert_eq!(
        first, 10_000,
        "the sweep purged {first} of {n} in one call. It must stop at \
         PURGE_PENDING_BATCH: an unbounded DELETE holds write locks for the length \
         of the backlog, which measured 847 ms of blocking on MySQL and 1.25 s on \
         SQLite against unrelated tables"
    );

    let second = mgr
        .purge_pending(Duration::ZERO)
        .await
        .expect("second sweep");
    assert_eq!(
        second, 1,
        "the remainder must drain on the next run, not be stranded — a bounded \
         sweep that never finishes is the wedge this shape exists to avoid"
    );
}

/// A deleted collection kept its `unique` slug, so recreating
/// the folder failed forever.
#[tokio::test]
async fn a_deleted_collections_slug_can_be_reused() {
    let mgr = manager().await;
    let old = mgr
        .create_collection("Docs", "docs", None, "")
        .await
        .expect("create");
    let Auto::Set(old_id) = old.id else {
        panic!("no id")
    };
    mgr.delete_collection(old_id).await.expect("delete");
    let new = mgr
        .create_collection("Docs", "docs", None, "")
        .await
        .expect("recreate");
    assert_ne!(new.id, old.id);
    let live = mgr
        .get_collection_by_slug("docs")
        .await
        .expect("get")
        .expect("live");
    assert_eq!(live.id, new.id);
    // A live slug still collides.
    assert!(mgr
        .create_collection("Again", "docs", None, "")
        .await
        .is_err());
}

/// A deleted subtree frees every slug in it, and the new folders resolve.
#[tokio::test]
async fn a_deleted_subtrees_slugs_can_be_reused() {
    let mgr = manager().await;
    let id = |c: rustango::media::MediaCollection| match c.id {
        Auto::Set(v) => v,
        _ => panic!("no id"),
    };
    let root = id(mgr.create_collection("R", "root", None, "").await.unwrap());
    id(mgr
        .create_collection("C", "child", Some(root), "")
        .await
        .unwrap());
    mgr.delete_collection(root).await.expect("delete subtree");

    let root = id(mgr
        .create_collection("R", "root", None, "")
        .await
        .expect("root"));
    let child = id(mgr
        .create_collection("C", "child", Some(root), "")
        .await
        .expect("child"));
    assert_eq!(mgr.collection_path(child).await.unwrap(), "root/child");
}

/// The trash time is the first delete's: a second one must not keep the file
/// past the purge.
#[tokio::test]
async fn a_second_delete_keeps_the_first_time() {
    let (mgr, _pool) = manager_with_pool().await;
    let media = seed(&mgr, None).await;
    let id = id_of(&media);
    let mut times = Vec::new();
    for _ in 0..2 {
        mgr.delete(&media).await.expect("delete");
        let row = mgr
            .get_including_deleted(id)
            .await
            .expect("get")
            .expect("row");
        times.push(row.deleted_at.expect("deleted"));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(times[0], times[1]);
}
