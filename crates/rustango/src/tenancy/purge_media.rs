//! A purged tenant's media files: listed before its storage goes, deleted
//! after. The list waits in the purge run's events until the files are gone,
//! so a purge that stopped in between finds it again (#2569).

use super::db_identity::DbIdentity;
use super::decommission::{refuse_twins, Report};
use super::error::TenancyError;
use super::operation::{OpReporter, OperationStep as Step};
use super::pools::TenantPools;
use super::provision_store::{self as store, RunText};
use crate::core::tenant::{Org, StorageMode};
use crate::media::Media;
use crate::sql::Pool;
use crate::tenancy::TenantDb;

/// A media object: its disk and its key there.
type File = (String, String);

/// Bytes of keys in one event: MySQL's `TEXT` holds 64 KB, JSON may escape.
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
) -> Result<(), TenancyError> {
    rep.started(Step::ListMedia).await;
    let files = read(pools, registry, org, pg_exclusive).await;
    // The listing may have opened a tenant pool; don't keep it past the drop.
    pools.close_tenant(&org.slug).await;
    match files {
        Ok(files) => {
            if let Err(e) = keep(&files, rep).await {
                return rep.fail(Step::ListMedia, e).await;
            }
            rep.done(Step::ListMedia, RunText::media_listed(files.len()))
                .await;
        }
        Err(Unlisted::Locked) => {
            let what = "the tenant's media table".to_owned();
            return rep
                .fail(Step::ListMedia, TenancyError::InUse { what })
                .await;
        }
        Err(Unlisted::Other(e)) => {
            // Its database went in an earlier purge, which listed them.
            let before = store::media_listed_before(registry, org.id.require()?).await;
            if matches!(before, Ok(true)) {
                rep.skipped(Step::ListMedia, "an earlier purge listed the media files")
                    .await;
                return Ok(());
            }
            tracing::warn!(target: "rustango::tenancy::decommission", tenant = %org.slug, error = %e, "the media files could not be listed; any stay in storage");
            report.notes.push(format!(
                "media objects not deleted, any stay in storage: {e}"
            ));
            rep.skipped(
                Step::ListMedia,
                "the media files could not be listed (the log says why); any stay in storage",
            )
            .await;
        }
    }
    Ok(())
}

/// Keep `files` in the run.
async fn keep(files: &[File], rep: &OpReporter<'_>) -> Result<(), TenancyError> {
    let (mut from, mut bytes) = (0, 0);
    for (i, (disk, key)) in files.iter().enumerate() {
        let size = disk.len() + key.len();
        if bytes + size > PART && i > from {
            rep.media_list(&files[from..i]).await?;
            (from, bytes) = (i, 0);
        }
        bytes += size;
    }
    if from < files.len() {
        rep.media_list(&files[from..]).await?;
    }
    Ok(())
}

/// The files of `org`'s media rows. Only from storage proven to be the
/// tenant's own.
async fn read<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    org: &Org,
    pg_exclusive: bool,
) -> Result<Vec<File>, Unlisted> {
    use crate::core::Model as _;
    let table = Media::SCHEMA.table;
    let mode = org.storage_mode;
    match mode {
        // By name: with the schema gone, the search path reaches `public`.
        StorageMode::Schema => {
            if !schema_has_table(registry, org.effective_schema(), table).await? {
                return Ok(Vec::new());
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
                return Ok(Vec::new());
            }
        }
        let mut conn = pool.acquire().await?;
        super::server_admin::bound_lock_waits(&mut conn).await?;
        let rows: Vec<Media> = Media::objects().fetch_on(&mut conn).await?;
        Ok(rows.into_iter().map(|m| (m.disk, m.storage_key)).collect())
    }
    .await;
    if own {
        pool.close().await;
    }
    files
}

/// Delete every file the tenant's purges listed, then the lists. What stays
/// in storage is in the report and, as a new list, in the run.
pub(super) async fn delete<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    org: &Org,
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    rep.started(Step::PurgeMedia).await;
    if let Err(e) = delete_listed(pools, registry, org, report, rep).await {
        return rep.fail(Step::PurgeMedia, e).await;
    }
    let done = RunText::media_purged(report.media_deleted, report.media_left.len());
    rep.done(Step::PurgeMedia, done).await;
    Ok(())
}

async fn delete_listed<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    org: &Org,
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    let lists = store::media_lists(registry, org.id.require()?).await?;
    let files: std::collections::BTreeSet<File> =
        lists.iter().flat_map(|(_, files)| files.clone()).collect();
    let storage = pools.pool_config().media_storage.as_ref();
    let mut first_error = None;
    for (disk, key) in files {
        let deleted = match storage.map(|s| s.disk(&disk)) {
            Some(Some(d)) => match crate::media::generated_key(&key) {
                Ok(key) => d.delete(key).await.map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            },
            Some(None) => Err(format!("unknown disk `{disk}`")),
            None => Err("no `TenantPoolsConfig::media_storage` set".to_owned()),
        };
        match deleted {
            Ok(()) => report.media_deleted += 1,
            Err(e) => {
                report.media_left.push((disk, key));
                first_error.get_or_insert(e);
            }
        }
    }
    if let Some(e) = first_error {
        report.notes.push(format!(
            "{} media objects left in storage ({e}); their keys are listed",
            report.media_left.len()
        ));
        // Before the old lists go: a stop in between loses no key.
        keep(&report.media_left, rep).await?;
    }
    store::forget_media_lists(registry, lists.into_iter().map(|(id, _)| id).collect()).await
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
