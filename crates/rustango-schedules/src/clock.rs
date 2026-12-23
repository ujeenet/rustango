//! The clock: one waiting job per database that starts what is due and
//! queues its own successor.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rustango::core::{Column as _, Model as _, TextEnum as _};
use rustango::jobs::{
    exponential_backoff, Dispatch, HistoryMode, Job, JobError, JobSink, UniqueKey,
};
use rustango::orm::audit::{with_source, AuditSource};
use rustango::sql::{ExecError, FetcherPool as _, Pool, UpdaterPool as _};
use serde::{Deserialize, Serialize};

use crate::error::{block, store, Error};
use crate::home::Home;
#[cfg(feature = "admin")]
use crate::models::JobRow;
use crate::models::{ClockRow, Outcome, ScheduleRow, ScheduleRun};
use crate::schedule::next_shifted;
use crate::task::NotStarted;
use crate::Declared;

/// A clock waits at most this long, also with nothing due.
const MAX_WAIT: chrono::Duration = chrono::Duration::hours(1);

/// Most schedules one clock starts; the rest are due for its successor.
const BATCH: i64 = 100;

/// Most time one clock deletes old runs.
const CLEAN_UP: Duration = Duration::from_secs(5);

/// The clock job. Its key holds the epoch, as a running job still holds its own.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Clock {
    pub(crate) epoch: i64,
    /// When it was due: never earlier than this is "now", so a worker whose
    /// clock is slow does not run it over and over.
    pub(crate) due: DateTime<Utc>,
}

impl Job for Clock {
    const NAME: &'static str = "sched:clock";
    /// Never dead: every error is worth another try.
    const MAX_ATTEMPTS: u32 = u32::MAX;
    /// Its good runs say nothing: each due time has its own record.
    const HISTORY: HistoryMode = HistoryMode::FailuresOnly;

    fn retry_backoff(failed_attempt: u32) -> Duration {
        exponential_backoff(Duration::from_secs(1), failed_attempt).min(Duration::from_secs(60))
    }

    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Retryable(
            "schedules are not installed on this queue".into(),
        ))
    }
}

// The Jobs page may retry the clock but never cancel or delete it.
#[cfg(feature = "admin")]
rustango::inventory::submit! { rustango::jobs::ProtectedJob::new(Clock::NAME) }

/// What one clock did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Tick {
    /// Another clock or an edit took over: nothing was done.
    Stale,
    /// It handled the due schedules and queued the next clock.
    Ran {
        /// Jobs queued.
        started: usize,
        /// When the next clock is due.
        next: DateTime<Utc>,
    },
}

/// One run of the clock holding `epoch`, at `now`. All or nothing.
pub(crate) async fn tick(
    declared: &Arc<Declared>,
    home: &Home,
    epoch: i64,
    now: DateTime<Utc>,
) -> Result<Tick, Error> {
    let (declared, on) = (Arc::clone(declared), home.clone());
    block(home.pool(), move || async move {
        let pool = on.pool();
        let claimed = ClockRow::objects()
            .where_(ClockRow::id.eq(ClockRow::ID))
            .where_(ClockRow::epoch.eq(epoch))
            .update()
            .set("epoch", epoch + 1)
            .execute(pool)
            .await?;
        if claimed == 0 {
            return Ok(Tick::Stale);
        }
        let due: Vec<ScheduleRow> = ScheduleRow::objects()
            .where_(ScheduleRow::enabled.eq(true))
            .where_(ScheduleRow::next_run_at.lte(now))
            .order_by(&[("next_run_at", false), ("id", false)])
            .limit(BATCH)
            .fetch(pool)
            .await?;
        let mut started = 0;
        for row in &due {
            if fire(&declared, &on, row, now).await? == Outcome::Started {
                started += 1;
            }
        }
        let next = queue_clock(pool, &on, epoch + 1, now).await?;
        Ok(Tick::Ran { started, next })
    })
    .await
}

/// Handle one due row: start its job or say why not, and store its next time.
async fn fire(
    declared: &Declared,
    home: &Home,
    row: &ScheduleRow,
    now: DateTime<Utc>,
) -> Result<Outcome, Error> {
    let due = row.next_run_at.unwrap_or(now);
    let next = |from| {
        let schedule = row
            .schedule()
            .ok_or("its time columns do not fit its kind".to_owned())?;
        let shift = home
            .tenant_id()
            .map_or(Duration::ZERO, |t| schedule.shift_for(t));
        next_shifted(&schedule, shift, from).map_err(|e| e.to_string())
    };
    // A due row has `due <= now`: late when a slot lies between them.
    let (outcome, error, job, following) = match (next(due), next(now)) {
        (Err(why), _) | (_, Err(why)) => (Outcome::BadSchedule, Some(why), None, None),
        (Ok(after), Ok(following)) if now > after && !row.catch_up => {
            (Outcome::SkippedLate, None, None, Some(following))
        }
        (Ok(_), Ok(following)) => match declared.task(&row.task) {
            None => (Outcome::TaskMissing, None, None, Some(following)),
            Some(task) => {
                let source = AuditSource::Custom(format!("schedule:{}", row.key));
                match with_source(source, task.start(home, &row.payload)).await {
                    Ok(id) => (Outcome::Started, None, Some(id), Some(following)),
                    Err(NotStarted::Store(e)) => return Err(Error::Store(e)),
                    Err(NotStarted::Payload(why)) => {
                        (Outcome::BadPayload, Some(why), None, Some(following))
                    }
                    Err(NotStarted::Refused(why)) => {
                        (Outcome::TaskMissing, Some(why), None, Some(following))
                    }
                }
            }
        },
    };
    let id = row.id.require().map_err(ExecError::from)?;
    let mut run = ScheduleRun {
        due_at: due,
        outcome,
        error: error.clone(),
        job_id: job.as_ref().map(|id| id.as_str().to_owned()),
        ..ScheduleRun::at(id, now)
    };
    run.insert(home.pool()).await?;
    let mut change = ScheduleRow::objects()
        .where_(ScheduleRow::id.eq(id))
        .update()
        .set("next_run_at", following)
        .set("last_outcome", outcome.as_str())
        .set("last_error", error);
    if let Some(id) = job {
        change = change
            .set("last_due_at", due)
            .set("last_started_at", now)
            .set("last_job_id", id.as_str())
            .set("run_count", row.run_count + 1);
    }
    change.execute(home.pool()).await?;
    Ok(outcome)
}

/// Delete the runs handled at `cutoff` or before; `true` when some are left.
pub(crate) async fn delete_runs(pool: &Pool, cutoff: DateTime<Utc>) -> Result<bool, Error> {
    rustango::jobs::delete_older(pool, ScheduleRun::SCHEMA, "queued_at", cutoff, CLEAN_UP)
        .await
        .map_err(|e| Error::Store(store(e)))
}

/// Queue the clock of `epoch` for the earliest due time. A duplicate, and
/// so nothing, while that clock waits or runs.
pub(crate) async fn queue_clock(
    pool: &Pool,
    queue: &impl JobSink,
    epoch: i64,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, Error> {
    let first: Option<ScheduleRow> = ScheduleRow::objects()
        .where_(ScheduleRow::enabled.eq(true))
        .where_(ScheduleRow::next_run_at.is_not_null())
        .order_by(&[("next_run_at", false)])
        .first(pool)
        .await?;
    let due = first
        .and_then(|r| r.next_run_at)
        .map_or(now + MAX_WAIT, |at| at.clamp(now, now + MAX_WAIT));
    let key = UniqueKey::new(format!("{}:{epoch}", Clock::NAME)).map_err(store)?;
    queue
        .enqueue(&Clock { epoch, due }, Dispatch::at(due).unique(key))
        .await
        .map_err(store)?;
    Ok(due)
}

/// The name of `queue`, which only its rows tell: read off a clock that is not
/// due and holds no epoch, so one left behind by a crash does nothing.
#[cfg(feature = "admin")]
pub(crate) async fn queue_name(
    queue: &rustango::jobs::DatabaseJobQueue,
) -> Result<Option<String>, Error> {
    let due = Utc::now() + MAX_WAIT;
    let nanos = due.timestamp_nanos_opt().unwrap_or_default();
    let key = format!("{}:name:{}:{nanos}", Clock::NAME, std::process::id());
    let probe = Dispatch::at(due).unique(UniqueKey::new(key.clone()).map_err(store)?);
    let sent = queue.enqueue(&Clock { epoch: -1, due }, probe).await;
    let id = sent.map_err(store)?.into_id();
    let row = JobRow::objects()
        .where_(JobRow::unique_key.eq(Some(key)))
        .first(queue.pool())
        .await;
    queue.cancel(&id).await.map_err(store)?;
    Ok(row?.and_then(|row| row.queue_name))
}

/// Take the clock's row lock, which every change of a schedule holds, and
/// raise the epoch: a waiting clock is stale from this block's commit on.
pub(crate) async fn take_over(pool: &Pool) -> Result<i64, Error> {
    let epoch = lock(pool).await? + 1;
    ClockRow::objects()
        .where_(ClockRow::id.eq(ClockRow::ID))
        .update()
        .set("epoch", epoch)
        .execute(pool)
        .await?;
    Ok(epoch)
}

/// Lock the clock's row to the end of the block and read its epoch.
pub(crate) async fn lock(pool: &Pool) -> Result<i64, Error> {
    let rows: Vec<ClockRow> = ClockRow::objects()
        .where_(ClockRow::id.eq(ClockRow::ID))
        .select_for_update()
        // Its write block already locks the whole database.
        .silent_on_sqlite()
        .fetch(pool)
        .await?;
    let row = rows
        .first()
        .ok_or_else(|| Error::Setup("schedules are not installed in this database".to_owned()))?;
    Ok(row.epoch)
}

/// The clock's epoch, with its row made on the first call.
pub(crate) async fn epoch(pool: &Pool) -> Result<i64, Error> {
    let (row, _) = ClockRow::objects()
        .where_(ClockRow::id.eq(ClockRow::ID))
        .get_or_create(
            |pool| async move {
                let row = ClockRow {
                    id: ClockRow::ID,
                    epoch: 0,
                };
                row.insert(&pool).await?;
                Ok(row)
            },
            pool,
        )
        .await?;
    Ok(row.epoch)
}
