//! A purged tenant's media files: listed before its storage goes, deleted
//! after. The list waits in the purge run's events until the files are gone,
//! so a purge that stopped in between finds it again (#2569).

use super::db_identity::DbIdentity;
use super::decommission::{refuse_twins, Report};
use super::error::TenancyError;
use super::operation::{OpReporter, OperationStep as Step};
use super::pools::TenantPools;
use super::provision_store::{self as store, Fate, KeptList, MediaList, RunText};
use crate::core::tenant::{Org, StorageMode};
use crate::media::Media;
use crate::sql::{DialectKind, Pool};
use crate::storage::StorageRegistry;
use crate::tenancy::TenantDb;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// A media object: its disk and its key there.
type File = (String, String);

/// Bytes of keys in one event, so no event grows past a few dozen KB.
const PART: usize = 24_000;

/// Why the files could not be listed.
enum Unlisted {
    /// Another session holds the media table past the wait.
    Locked,
    Other(String),
}

impl From<String> for Unlisted {
    fn from(e: String) -> Self {
        Self::Other(e)
    }
}

impl From<crate::sql::ExecError> for Unlisted {
    fn from(e: crate::sql::ExecError) -> Self {
        if e.is_lock_wait() {
            Self::Locked
        } else {
            Self::Other(e.to_string())
        }
    }
}

/// Files deleted, or time gone by, between two signs that a purge still
/// runs: far below [`store::STALE_RUN_AFTER`].
const SIGN_EVERY: (usize, Duration) = (500, Duration::from_secs(60));

/// How long one delete may take.
const DELETE_WAIT: Duration = Duration::from_secs(60);

/// Failures in a row after which a disk counts as down.
const DISK_DOWN: usize = 5;

/// What the rows say.
enum Found {
    /// Every file, and those of them whose upload was still pending.
    Files {
        files: Vec<File>,
        pending: Vec<File>,
    },
    NoTable,
}

/// The files to delete once the storage is gone.
pub(super) struct Doomed {
    /// The storage that named them.
    place: Option<String>,
    /// These are all it had.
    complete: bool,
    files: BTreeSet<File>,
    /// Files of a storage the tenant no longer has: another tenant may use
    /// them by now, so they are only reported.
    foreign: BTreeSet<File>,
    /// The events that list `files`.
    lists: Vec<i64>,
    /// Files of uploads still pending: their object may arrive later.
    pending: BTreeSet<File>,
}

/// What becomes of an earlier purge's list.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Delete,
    Report,
    Forget,
}

/// `same`: the list is of the storage the tenant has now. `read`: that
/// storage was there and has just been listed anew.
fn verdict(fate: Fate, same: bool, read: bool) -> Verdict {
    match (fate, same, read) {
        (Fate::Dropped | Fate::Unknown, true, false) => Verdict::Delete,
        // Its storage lives on: listed anew, or maybe another tenant's now.
        (Fate::Stayed | Fate::Unknown, true, true) | (Fate::Stayed, false, _) => Verdict::Forget,
        _ => Verdict::Report,
    }
}

/// Write down every file `org`'s `rustango_media` rows name: a key can't be
/// found once they are gone. Fails, before anything is dropped, when the
/// table is locked or the list can't be kept; else what can't be listed
/// stays in storage and the report says so.
pub(super) async fn list<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    org: &Org,
    pg_exclusive: bool,
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<Doomed, TenancyError> {
    rep.started(Step::ListMedia).await;
    match list_all(pools, registry, org, pg_exclusive, report, rep).await {
        Ok(doomed) => Ok(doomed),
        Err(e) => rep.fail(Step::ListMedia, e).await,
    }
}

async fn list_all<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    org: &Org,
    pg_exclusive: bool,
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<Doomed, TenancyError> {
    let place = place(pools, org).await;
    let run = rep.run_id().unwrap_or_default();
    let earlier = store::media_lists(registry, org.id.require()?, run).await?;
    let found = read(pools, registry, org, pg_exclusive).await;
    // The listing may have opened a tenant pool; don't keep it past the drop.
    pools.close_tenant(&org.slug).await;

    let same = |l: &KeptList| place.is_some() && l.list.place == place;
    let mut pending = BTreeSet::new();
    let (listed, unlisted) = match found {
        Ok(Found::Files { files, pending: p }) => {
            pending.extend(p);
            (Some(files), None)
        }
        Err(Unlisted::Locked) => {
            let what = "the tenant's media table".to_owned();
            return Err(TenancyError::InUse { what });
        }
        // Never had one, unless an earlier purge read it.
        Ok(Found::NoTable) if !earlier.iter().any(same) => (Some(Vec::new()), None),
        Ok(Found::NoTable) => (None, Some("its media table is gone".to_owned())),
        Err(Unlisted::Other(e)) => (None, Some(e)),
    };
    let read = listed.is_some();
    let mut doomed = Doomed {
        place: place.clone(),
        complete: read,
        files: listed.unwrap_or_default().into_iter().collect(),
        foreign: BTreeSet::new(),
        lists: Vec::new(),
        pending,
    };
    if read {
        let files: Vec<File> = doomed.files.iter().cloned().collect();
        doomed.lists = keep(&doomed, &files, rep).await?;
        rep.done(Step::ListMedia, RunText::media_listed(files.len()))
            .await;
    } else if earlier
        .iter()
        .any(|l| same(l) && l.fate == Fate::Dropped && l.list.complete)
    {
        // Its storage went in an earlier purge, which listed them all.
        doomed.complete = true;
        rep.skipped(Step::ListMedia, "an earlier purge listed the media files")
            .await;
    } else {
        let e = unlisted.unwrap_or_default();
        tracing::warn!(target: "rustango::tenancy::decommission", tenant = %org.slug, error = %e, "the media files could not be listed; any not listed before stay in storage");
        report.notes.push(format!(
            "the media files could not be listed, any not listed before stay in storage: {e}"
        ));
        rep.skipped(
            Step::ListMedia,
            "the media files could not be listed (the log says why); any not listed before stay in storage",
        )
        .await;
    }

    let mut forget = Vec::new();
    for l in earlier {
        match verdict(l.fate, same(&l), read) {
            Verdict::Delete => {
                doomed.files.extend(l.list.files);
                doomed.lists.push(l.id);
            }
            Verdict::Report => doomed.foreign.extend(l.list.files),
            Verdict::Forget => forget.push(l.id),
        }
    }
    store::forget_media_lists(registry, forget).await?;
    doomed.foreign.retain(|f| !doomed.files.contains(f));
    Ok(doomed)
}

/// The storage `org`'s rows are in, by name; it outlives the storage.
async fn place<DB: TenantDb>(pools: &TenantPools<DB>, org: &Org) -> Option<String> {
    match org.storage_mode {
        StorageMode::Schema => Some(format!("schema {}", org.effective_schema())),
        StorageMode::Database => {
            let login = pools.pool_login(org).await.ok()?;
            super::db_identity::url_place(login.url())
        }
    }
}

/// Keep `files`, of `doomed`'s storage, in the run; an empty list too, as
/// the word that nothing is left. The events' ids.
async fn keep(
    doomed: &Doomed,
    files: &[File],
    rep: &OpReporter<'_>,
) -> Result<Vec<i64>, TenancyError> {
    let list = |files: &[File]| MediaList {
        place: doomed.place.clone(),
        complete: doomed.complete,
        files: files.to_vec(),
    };
    let mut ids = Vec::new();
    let (mut from, mut bytes) = (0, 0);
    for (i, (disk, key)) in files.iter().enumerate() {
        let size = disk.len() + key.len();
        if bytes + size > PART && i > from {
            ids.push(rep.media_list(&list(&files[from..i])).await?);
            (from, bytes) = (i, 0);
        }
        bytes += size;
    }
    ids.push(rep.media_list(&list(&files[from..])).await?);
    Ok(ids)
}

/// The files of `org`'s media rows. Only from storage proven to be the
/// tenant's own.
async fn read<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    org: &Org,
    pg_exclusive: bool,
) -> Result<Found, Unlisted> {
    use crate::core::Model as _;
    let table = Media::SCHEMA.table;
    let mode = org.storage_mode;
    match mode {
        // By name: with the schema gone, the search path reaches `public`.
        StorageMode::Schema => {
            if !schema_has_table(registry, org.effective_schema(), table).await? {
                return Ok(Found::NoTable);
            }
        }
        // The Postgres guards of the purge already proved it exclusive.
        StorageMode::Database if pg_exclusive => {}
        StorageMode::Database => exclusive_database(pools, registry, org).await?,
    }
    let (pool, own) = pools
        .operator_pool_dyn(org)
        .await
        .map_err(|e| e.to_string())?;
    let files = async {
        let exists = |table: &'static str| {
            let pool = &pool;
            async move {
                crate::migrate::try_table_exists_here(pool, table)
                    .await
                    .map_err(|e| Unlisted::Other(e.to_string()))
            }
        };
        if mode == StorageMode::Database {
            // Defence in depth: the registry's own table catches a twin the identity missed.
            if !pg_exclusive && exists(Org::SCHEMA.table).await? {
                return Err(Unlisted::Other(
                    "the database may be shared: it holds the registry's tables".into(),
                ));
            }
            if !exists(table).await? {
                return Ok(Found::NoTable);
            }
        }
        let mut conn = pool.acquire().await?;
        let rows: Vec<Media> = if conn.dialect().kind() == DialectKind::Postgres {
            // The wait ends with the transaction, also behind a pooler.
            let mut tx = super::server_admin::drop_lock_wait()
                .begin(&mut conn)
                .await?;
            let rows = Media::objects().fetch_on(&mut tx).await?;
            tx.commit().await?;
            rows
        } else {
            super::server_admin::bound_lock_waits(&mut conn).await?;
            Media::objects().fetch_on(&mut conn).await?
        };
        let pending = rows
            .iter()
            .filter(|m| m.status_enum() == Some(crate::media::MediaStatus::Pending))
            .map(|m| (m.disk.clone(), m.storage_key.clone()))
            .collect();
        Ok(Found::Files {
            files: rows.into_iter().map(|m| (m.disk, m.storage_key)).collect(),
            pending,
        })
    }
    .await;
    if own {
        pool.close().await;
    }
    files
}

/// Delete the `doomed` files, then their lists. What stays in storage is in
/// the report and, as a new list, in the run.
pub(super) async fn delete<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    doomed: Doomed,
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    rep.started(Step::PurgeMedia).await;
    let storage = pools.pool_config().media_storage.as_ref();
    if let Err(e) = delete_all(storage, registry, doomed, report, rep).await {
        return rep.fail(Step::PurgeMedia, e).await;
    }
    let done = RunText::media_purged(report.media_deleted, report.media_left.len());
    rep.done(Step::PurgeMedia, done).await;
    Ok(())
}

/// Why a file was not deleted.
enum Failed {
    /// The disk did not do it, and may be down.
    Disk(String),
    /// It was never asked.
    Unasked(String),
}

async fn delete_file(
    storage: Option<&StorageRegistry>,
    disk: &str,
    key: &str,
) -> Result<(), Failed> {
    let Some(storage) = storage else {
        let why = "no `TenantPoolsConfig::media_storage` set".to_owned();
        return Err(Failed::Unasked(why));
    };
    let Some(d) = storage.disk(disk) else {
        return Err(Failed::Unasked(format!("unknown disk `{disk}`")));
    };
    let key = crate::media::generated_key(key).map_err(|e| Failed::Unasked(e.to_string()))?;
    match tokio::time::timeout(DELETE_WAIT, d.delete(key)).await {
        Ok(done) => done.map_err(|e| Failed::Disk(e.to_string())),
        Err(_) => Err(Failed::Disk(format!(
            "disk `{disk}` gave no answer in {} seconds",
            DELETE_WAIT.as_secs()
        ))),
    }
}

async fn delete_all(
    storage: Option<&StorageRegistry>,
    registry: &Pool,
    mut doomed: Doomed,
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    let files = std::mem::take(&mut doomed.files);
    let all = files.len();
    let mut left = Vec::new();
    let mut first_error = None;
    // Files come disk by disk: failures in a row on the current one.
    let mut failing = (String::new(), 0);
    let mut signed = (0, Instant::now());
    for (done, (disk, key)) in files.into_iter().enumerate() {
        if done - signed.0 >= SIGN_EVERY.0 || signed.1.elapsed() >= SIGN_EVERY.1 {
            rep.progress(Step::PurgeMedia, RunText::media_progress(done, all))
                .await;
            signed = (done, Instant::now());
        }
        if failing.0 != disk {
            failing = (disk.clone(), 0);
        }
        if failing.1 >= DISK_DOWN {
            left.push((disk, key));
            continue;
        }
        match delete_file(storage, &disk, &key).await {
            Ok(()) => {
                report.media_deleted += 1;
                failing.1 = 0;
                continue;
            }
            Err(Failed::Unasked(e)) => {
                first_error.get_or_insert(e);
            }
            Err(Failed::Disk(e)) => {
                first_error.get_or_insert(e);
                failing.1 += 1;
                if failing.1 == DISK_DOWN {
                    report.notes.push(format!(
                        "disk `{disk}` failed {DISK_DOWN} times in a row, so its other files were \
                         not tried"
                    ));
                }
            }
        }
        left.push((disk, key));
    }
    if let Some(e) = first_error {
        report.notes.push(format!(
            "{} media objects left in storage ({e}); their keys are listed",
            left.len()
        ));
    }
    report.media_left = left;
    // Before the old lists go: a stop in between loses no key.
    keep(&doomed, &report.media_left, rep).await?;
    store::forget_media_lists(registry, doomed.lists).await?;
    if !doomed.foreign.is_empty() {
        report.notes.push(format!(
            "{} media objects of a storage this tenant had before were left: another tenant may \
             use them; their keys are listed, delete by hand what nobody uses",
            doomed.foreign.len()
        ));
    }
    report.media_left.extend(doomed.foreign);
    if !doomed.pending.is_empty() {
        report.notes.push(format!(
            "{} uploads were still pending: their files may still arrive for {} minutes; their \
             keys are listed, delete them after that",
            doomed.pending.len(),
            crate::media::UPLOAD_URL_MAX_TTL.as_secs() / 60
        ));
    }
    report.media_pending = doomed.pending.into_iter().collect();
    Ok(())
}

/// Whether `schema.table` exists, asked by name.
async fn schema_has_table(registry: &Pool, schema: &str, table: &str) -> Result<bool, String> {
    #[allow(unreachable_patterns)]
    match registry {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => crate::migrate::try_table_exists_in_schema(pg, schema, table)
            .await
            .map_err(|e| e.to_string()),
        _ => {
            let _ = (schema, table);
            Err("schema mode needs a Postgres registry".to_owned())
        }
    }
}

/// `Ok` when no other tenant and not the registry use this database-mode
/// tenant's database. The purge refuses that before a drop; media checks again.
async fn exclusive_database<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    org: &Org,
) -> Result<(), String> {
    let login = pools.pool_login(org).await.map_err(|e| e.to_string())?;
    let me = DbIdentity::of_login(&org.slug, &login)
        .await?
        .ok_or_else(|| {
            "the database may be shared: its URL names no existing file or server database"
                .to_owned()
        })?;
    refuse_twins(pools, registry, org, &me, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a list of the tenant's own storage, now gone, is deleted from;
    /// one that names a storage somebody else may have never is.
    #[test]
    fn a_list_is_used_only_while_its_storage_can_be_nobody_elses() {
        use Verdict::{Delete, Forget, Report};
        for (fate, same, read, want) in [
            (Fate::Dropped, true, false, Delete),
            (Fate::Unknown, true, false, Delete),
            (Fate::Stayed, true, false, Report),
            (Fate::Stayed, true, true, Forget),
            (Fate::Unknown, true, true, Forget),
            (Fate::Dropped, true, true, Report),
            (Fate::Stayed, false, true, Forget),
            (Fate::Stayed, false, false, Forget),
            (Fate::Unknown, false, true, Report),
            (Fate::Unknown, false, false, Report),
            (Fate::Dropped, false, true, Report),
            (Fate::Dropped, false, false, Report),
        ] {
            assert_eq!(verdict(fate, same, read), want, "{fate:?} {same} {read}");
        }
    }
}
