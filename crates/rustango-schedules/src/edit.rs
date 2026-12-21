//! Changes to the schedules: seeds, edits, on and off, delete, run now. Each
//! holds the clock's row lock, so it never crosses a running clock.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rustango::core::{Column as _, Model as _, TextEnum as _};
use rustango::jobs::JobId;
use rustango::orm::audit::{
    current_source, diff_changes, emit_one, snapshot_changes, with_source, AuditOp, PendingEntry,
};
use rustango::sql::{ExecError, Pool, UpdaterPool as _};
use rustango::Auto;
use serde_json::{json, Value};

use crate::clock::{epoch, lock, queue_clock, take_over};
use crate::error::{block, Error};
use crate::home::Home;
use crate::models::{Kind, Outcome, ScheduleRow, ScheduleRun};
use crate::schedule::{next_shifted, Schedule};
use crate::task::NotStarted;
use crate::{Declared, Schedules};

/// The key an audit entry names its action under, as the admin reads it.
pub(crate) const ACTION: &str = "__action";

/// What a person, or a seed, says about a schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Draft {
    /// 1 to 100 of `a-z`, `0-9`, `.`, `_` and `-`; fixed once saved.
    pub key: String,
    pub name: String,
    /// The `NAME` of a listed job.
    pub task: String,
    /// Its payload, as JSON.
    pub payload: String,
    pub schedule: Schedule,
    pub enabled: bool,
}

/// A schedule the code declares.
#[derive(Clone)]
pub(crate) struct Seed {
    pub(crate) draft: Draft,
    pub(crate) renamed_from: Vec<String>,
}

impl Draft {
    /// A schedule that is on, named as its key.
    #[must_use]
    pub fn new(
        key: impl Into<String>,
        task: impl Into<String>,
        payload: impl Into<String>,
        schedule: Schedule,
    ) -> Self {
        let key = key.into();
        Self {
            name: key.clone(),
            key,
            task: task.into(),
            payload: payload.into(),
            schedule,
            enabled: true,
        }
    }

    pub(crate) fn check(&self, declared: &Declared, now: DateTime<Utc>) -> Result<(), Error> {
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b);
        if self.key.is_empty() || self.key.len() > 100 || !self.key.bytes().all(plain) {
            return Err(Error::Key(self.key.clone()));
        }
        let task = declared
            .task(&self.task)
            .ok_or_else(|| Error::UnknownTask(self.task.clone()))?;
        task.check(&self.payload).map_err(|reason| Error::Payload {
            task: self.task.clone(),
            reason,
        })?;
        Ok(self.schedule.check(now)?)
    }

    /// Put this draft on `row`; the next run stays when its time did not change.
    fn apply(
        &self,
        row: &mut ScheduleRow,
        tenant: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<(), Error> {
        let same_time =
            row.enabled == self.enabled && row.schedule().as_ref() == Some(&self.schedule);
        row.key.clone_from(&self.key);
        row.name.clone_from(&self.name);
        row.task.clone_from(&self.task);
        row.payload.clone_from(&self.payload);
        row.enabled = self.enabled;
        row.set_schedule(&self.schedule);
        if !(same_time && row.next_run_at.is_some()) {
            row.next_run_at = first_run(&self.schedule, self.enabled, tenant, now)?;
        }
        Ok(())
    }

    /// A row with nothing on it yet.
    fn blank() -> ScheduleRow {
        ScheduleRow {
            id: Auto::default(),
            key: String::new(),
            name: String::new(),
            task: String::new(),
            payload: String::new(),
            kind: Kind::Cron,
            every_secs: None,
            cron: None,
            zone: String::new(),
            spread_secs: 0,
            catch_up: false,
            enabled: false,
            seeded: false,
            edited: false,
            next_run_at: None,
            last_due_at: None,
            last_started_at: None,
            last_job_id: None,
            run_count: 0,
            last_outcome: None,
            last_error: None,
            created_at: Auto::default(),
            updated_at: Auto::default(),
        }
    }
}

fn first_run(
    schedule: &Schedule,
    enabled: bool,
    tenant: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, Error> {
    if !enabled {
        return Ok(None);
    }
    let shift = tenant.map_or(Duration::ZERO, |t| schedule.shift_for(t));
    Ok(Some(next_shifted(schedule, shift, now)?))
}

async fn by_id(pool: &Pool, id: i64) -> Result<ScheduleRow, Error> {
    let found = ScheduleRow::objects().where_(ScheduleRow::id.eq(id));
    found.first(pool).await?.ok_or(Error::NotFound)
}

/// What an edit can change, for the audit log, which masks the payload.
fn facts(row: &ScheduleRow) -> [(&'static str, Value); 12] {
    [
        ("key", json!(row.key)),
        ("name", json!(row.name)),
        ("task", json!(row.task)),
        ("payload", json!(row.payload)),
        ("kind", json!(row.kind.as_str())),
        ("every_secs", json!(row.every_secs)),
        ("cron", json!(row.cron)),
        ("zone", json!(row.zone)),
        ("spread_secs", json!(row.spread_secs)),
        ("catch_up", json!(row.catch_up)),
        ("enabled", json!(row.enabled)),
        ("edited", json!(row.edited)),
    ]
}

/// Write the one audit row of a change, in its block: no change without it.
async fn record(pool: &Pool, row: &ScheduleRow, op: AuditOp, changes: Value) -> Result<(), Error> {
    let id = row.id.require().map_err(ExecError::from)?;
    let table = ScheduleRow::SCHEMA.table;
    let entry = PendingEntry::new(table, id.to_string(), op, current_source(), changes);
    Ok(emit_one(pool, &entry).await?)
}

async fn by_key(pool: &Pool, key: &str) -> Result<Option<ScheduleRow>, Error> {
    let found = ScheduleRow::objects().where_(ScheduleRow::key.eq(key.to_owned()));
    Ok(found.first(pool).await?)
}

impl Schedules {
    /// Write the seeds and raise the epoch if that changed a row; the caller
    /// queues the clock.
    pub(crate) async fn write_seeds(
        &self,
        pool: &Pool,
        tenant: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<(), Error> {
        epoch(pool).await?;
        if self.declared.seeds.is_empty() {
            return Ok(());
        }
        let (declared, on) = (Arc::clone(&self.declared), pool.clone());
        block(pool, move || async move {
            lock(&on).await?;
            let mut changed = false;
            for seed in &declared.seeds {
                changed |= write_seed(&on, seed, tenant, now).await?;
            }
            if changed {
                take_over(&on).await?;
            }
            Ok(())
        })
        .await
    }

    /// Change the rows in `change` under the clock's lock, then hand over to
    /// a new clock, in one transaction.
    async fn change<T, F, Fut>(
        &self,
        home: &Home,
        now: DateTime<Utc>,
        change: F,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(Home) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, Error>> + Send + 'static,
    {
        epoch(home.pool()).await?;
        let on = home.clone();
        block(home.pool(), move || async move {
            let epoch = take_over(on.pool()).await?;
            let done = change(on.clone()).await?;
            queue_clock(on.pool(), &on, epoch, now).await?;
            Ok(done)
        })
        .await
    }

    /// Add a schedule.
    ///
    /// # Errors
    /// What is wrong with `draft`, or [`Error::Taken`] for its key.
    pub async fn create(
        &self,
        home: &Home,
        draft: Draft,
        now: DateTime<Utc>,
    ) -> Result<ScheduleRow, Error> {
        draft.check(&self.declared, now)?;
        self.change(home, now, move |on| async move {
            if by_key(on.pool(), &draft.key).await?.is_some() {
                return Err(Error::Taken(draft.key));
            }
            let mut row = Draft::blank();
            draft.apply(&mut row, on.tenant_id(), now)?;
            row.insert(on.pool()).await?;
            let made = snapshot_changes(&facts(&row));
            record(on.pool(), &row, AuditOp::Create, made).await?;
            Ok(row)
        })
        .await
    }

    /// Change a schedule; its key stays. A seeded one stops following the code.
    ///
    /// # Errors
    /// What is wrong with `draft`, or [`Error::NotFound`].
    pub async fn update(
        &self,
        home: &Home,
        id: i64,
        mut draft: Draft,
        now: DateTime<Utc>,
    ) -> Result<ScheduleRow, Error> {
        draft.check(&self.declared, now)?;
        self.change(home, now, move |on| async move {
            let mut row = by_id(on.pool(), id).await?;
            let before = facts(&row);
            draft.key.clone_from(&row.key);
            draft.apply(&mut row, on.tenant_id(), now)?;
            row.edited = true;
            row.save(on.pool()).await?;
            let changes = diff_changes(&before, &facts(&row));
            record(on.pool(), &row, AuditOp::Update, changes).await?;
            Ok(row)
        })
        .await
    }

    /// Switch a schedule on or off. Not an edit: a seeded one still follows the code.
    ///
    /// # Errors
    /// [`Error::NotFound`], or why it can never run.
    pub async fn set_enabled(
        &self,
        home: &Home,
        id: i64,
        enabled: bool,
        now: DateTime<Utc>,
    ) -> Result<ScheduleRow, Error> {
        self.change(home, now, move |on| async move {
            let mut row = by_id(on.pool(), id).await?;
            if row.enabled != enabled {
                let schedule = row.schedule().ok_or_else(|| {
                    Error::Setup("its time columns do not fit its kind".to_owned())
                })?;
                let before = facts(&row);
                row.enabled = enabled;
                row.next_run_at = first_run(&schedule, enabled, on.tenant_id(), now)?;
                row.save(on.pool()).await?;
                let changes = diff_changes(&before, &facts(&row));
                record(on.pool(), &row, AuditOp::Update, changes).await?;
            }
            Ok(row)
        })
        .await
    }

    /// Put a seeded schedule back to what the code says, switched as it is.
    ///
    /// # Errors
    /// [`Error::NotFound`], or [`Error::NotSeeded`].
    pub async fn reset(
        &self,
        home: &Home,
        id: i64,
        now: DateTime<Utc>,
    ) -> Result<ScheduleRow, Error> {
        let declared = Arc::clone(&self.declared);
        self.change(home, now, move |on| async move {
            let mut row = by_id(on.pool(), id).await?;
            let seed = declared.seeds.iter().find(|s| s.draft.key == row.key);
            let mut draft = seed.ok_or(Error::NotSeeded)?.draft.clone();
            let before = facts(&row);
            draft.enabled = row.enabled;
            draft.apply(&mut row, on.tenant_id(), now)?;
            row.edited = false;
            row.save(on.pool()).await?;
            let mut changes = diff_changes(&before, &facts(&row));
            changes[ACTION] = json!("reset_to_code");
            record(on.pool(), &row, AuditOp::Action, changes).await?;
            Ok(row)
        })
        .await
    }

    /// Delete a schedule. Jobs it already queued still run.
    ///
    /// # Errors
    /// [`Error::NotFound`], or [`Error::Seeded`] for one the code declares.
    pub async fn delete(&self, home: &Home, id: i64, now: DateTime<Utc>) -> Result<(), Error> {
        let declared = Arc::clone(&self.declared);
        self.change(home, now, move |on| async move {
            let row = by_id(on.pool(), id).await?;
            if declared.seeds.iter().any(|s| s.draft.key == row.key) {
                return Err(Error::Seeded);
            }
            row.delete(on.pool()).await?;
            let gone = snapshot_changes(&facts(&row));
            record(on.pool(), &row, AuditOp::Delete, gone).await
        })
        .await
    }

    /// Start a schedule's job now, also while it is off. Its next run stays.
    ///
    /// `seen` is the `run_count` the caller was shown, so a double click
    /// starts one job. The audit source is the caller's, not the schedule's.
    ///
    /// # Errors
    /// [`Error::AlreadyStarted`] when `seen` is out of date, else why the job
    /// did not start.
    pub async fn run_now(
        &self,
        home: &Home,
        id: i64,
        seen: i64,
        now: DateTime<Utc>,
    ) -> Result<JobId, Error> {
        let (declared, on) = (Arc::clone(&self.declared), home.clone());
        let source = rustango::orm::audit::current_source();
        block(home.pool(), move || async move {
            lock(on.pool()).await?;
            let row = by_id(on.pool(), id).await?;
            if row.run_count != seen {
                return Err(Error::AlreadyStarted);
            }
            let task = row.task.clone();
            let found = declared
                .task(&task)
                .ok_or_else(|| Error::UnknownTask(task.clone()))?;
            let started = with_source(source, found.start(&on, &row.payload)).await;
            let job = started.map_err(|e| match e {
                NotStarted::Payload(reason) => Error::Payload { task, reason },
                NotStarted::Refused(reason) => Error::Refused { task, reason },
                NotStarted::Store(e) => Error::Store(e),
            })?;
            ScheduleRow::objects()
                .where_(ScheduleRow::id.eq(id))
                .update()
                .set("last_outcome", Outcome::Started.as_str())
                .set("last_error", None::<String>)
                .set("last_started_at", now)
                .set("last_job_id", job.as_str())
                .set("run_count", row.run_count + 1)
                .execute(on.pool())
                .await?;
            let mut run = ScheduleRun {
                by_hand: true,
                job_id: Some(job.as_str().to_owned()),
                ..ScheduleRun::at(id, now)
            };
            run.insert(on.pool()).await?;
            let changes = json!({ ACTION: "run_now", "job": job.as_str() });
            record(on.pool(), &row, AuditOp::Action, changes).await?;
            Ok(job)
        })
        .await
    }
}

/// Bring one seed's row in step with the code; whether a row was written.
async fn write_seed(
    pool: &Pool,
    seed: &Seed,
    tenant: Option<i64>,
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    let draft = &seed.draft;
    let mut found = by_key(pool, &draft.key).await?;
    for old in &seed.renamed_from {
        if found.is_none() {
            found = by_key(pool, old).await?;
        }
    }
    let Some(mut row) = found else {
        let mut row = Draft::blank();
        draft.apply(&mut row, tenant, now)?;
        row.seeded = true;
        row.insert(pool).await?;
        return Ok(true);
    };
    let before = (row.key.clone(), row.seeded);
    row.key.clone_from(&draft.key);
    row.seeded = true;
    let stale = !row.edited
        && (row.name != draft.name
            || row.task != draft.task
            || row.payload != draft.payload
            || row.schedule().as_ref() != Some(&draft.schedule));
    if stale {
        let mut draft = draft.clone();
        draft.enabled = row.enabled;
        draft.apply(&mut row, tenant, now)?;
    }
    if !stale && before == (row.key.clone(), row.seeded) {
        return Ok(false);
    }
    row.save(pool).await?;
    Ok(true)
}
