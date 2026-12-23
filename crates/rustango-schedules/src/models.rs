//! The tables: the schedules, what became of each due time, and the one row
//! that says which clock is live.

use std::time::Duration;

use chrono::{DateTime, Utc};
use rustango::{Auto, Model, TextEnum};

use crate::schedule::{Schedule, When};

/// How a schedule's time is written.
#[derive(TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Kind {
    Interval,
    Cron,
}

/// What became of a schedule's last due time.
#[derive(TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Outcome {
    /// Its job was queued.
    Started,
    /// It was more than one period late, and the schedule does not catch up.
    SkippedLate,
    /// The worker that ran the clock knows no such task.
    TaskMissing,
    /// The task does not read the stored payload.
    BadPayload,
    /// The stored time or zone cannot be read: the schedule stands still.
    BadSchedule,
}

/// One schedule.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "sched_schedule",
    app = "sched",
    display = "name",
    verbose_name = "schedule",
    verbose_name_plural = "Schedules",
    access = "own_pages",
    permissions,
    extra_permissions = "edit_task:Can edit task and payload, run:Can run now, view_payload:Can view payload"
)]
#[allow(clippy::struct_excessive_bools)] // Four independent columns.
pub struct ScheduleRow {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// Its fixed name, in the audit source `schedule:<key>` of its jobs.
    #[rustango(max_length = 100, unique)]
    pub key: String,
    #[rustango(max_length = 200)]
    pub name: String,
    /// The `NAME` of the job it starts.
    #[rustango(max_length = 200)]
    pub task: String,
    /// The job's payload, as JSON.
    #[rustango(secret)]
    pub payload: String,
    #[rustango(text_enum, max_length = 16)]
    pub kind: Kind,
    /// Seconds between two runs, for [`Kind::Interval`].
    pub every_secs: Option<i64>,
    /// The expression, for [`Kind::Cron`].
    #[rustango(max_length = 200)]
    pub cron: Option<String>,
    #[rustango(max_length = 64)]
    pub zone: String,
    pub spread_secs: i64,
    pub catch_up: bool,
    pub enabled: bool,
    /// Kept in step with a seed in the code, until [`Self::edited`].
    pub seeded: bool,
    /// Changed by hand, so its seed no longer changes it.
    pub edited: bool,
    /// `None` while it is off, or its time cannot be read.
    #[rustango(index)]
    pub next_run_at: Option<DateTime<Utc>>,
    /// The due time of the last job the clock queued.
    pub last_due_at: Option<DateTime<Utc>>,
    /// When the last job was queued, by the clock or by hand.
    pub last_started_at: Option<DateTime<Utc>>,
    /// That job's id in the job tables.
    #[rustango(max_length = 64)]
    pub last_job_id: Option<String>,
    /// Jobs queued so far.
    pub run_count: i64,
    #[rustango(text_enum, max_length = 16)]
    pub last_outcome: Option<Outcome>,
    /// Why, when it was not [`Outcome::Started`].
    #[rustango(secret)]
    pub last_error: Option<String>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

impl ScheduleRow {
    /// Its time as a [`Schedule`]; `None` when the columns do not fit its kind.
    #[must_use]
    pub fn schedule(&self) -> Option<Schedule> {
        let secs = |n: i64| u64::try_from(n).ok().map(Duration::from_secs);
        let base = match self.kind {
            Kind::Interval => Schedule::every(secs(self.every_secs?)?),
            Kind::Cron => Schedule::cron(self.cron.clone()?),
        };
        Some(
            base.zone(self.zone.clone())
                .spread(secs(self.spread_secs)?)
                .catch_up(self.catch_up),
        )
    }

    /// Store `schedule`'s time.
    pub(crate) fn set_schedule(&mut self, schedule: &Schedule) {
        let secs = |d: Duration| i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
        (self.kind, self.every_secs, self.cron) = match &schedule.when {
            When::Every(period) => (Kind::Interval, Some(secs(*period)), None),
            When::Cron(cron) => (Kind::Cron, None, Some(cron.clone())),
        };
        self.zone.clone_from(&schedule.zone);
        self.spread_secs = secs(schedule.spread);
        self.catch_up = schedule.catch_up;
    }
}

/// One due time of a schedule, or one "Run now", and what became of it. The
/// job's own times are in the job history, under [`Self::job_id`].
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "sched_run",
    app = "sched",
    access = "never",
    index("schedule_id, id")
)]
#[non_exhaustive]
pub struct ScheduleRun {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// The [`ScheduleRow::id`]; kept when its key is renamed.
    pub schedule_id: i64,
    /// When it was due; for "Run now", when that was asked.
    pub due_at: DateTime<Utc>,
    /// When it was handled, and its job queued.
    #[rustango(index)]
    pub queued_at: DateTime<Utc>,
    /// Asked for by a person, not due by the clock.
    pub by_hand: bool,
    #[rustango(text_enum, max_length = 16)]
    pub outcome: Outcome,
    /// Why, when it was not [`Outcome::Started`].
    #[rustango(secret)]
    pub error: Option<String>,
    /// The queued job's id in the job tables.
    #[rustango(max_length = 64)]
    pub job_id: Option<String>,
}

impl ScheduleRun {
    /// A job of `schedule` due and queued by the clock at `now`.
    #[must_use]
    pub fn at(schedule: i64, now: DateTime<Utc>) -> Self {
        Self {
            id: Auto::default(),
            schedule_id: schedule,
            due_at: now,
            queued_at: now,
            by_hand: false,
            outcome: Outcome::Started,
            error: None,
            job_id: None,
        }
    }
}

/// A waiting job, in rustango's own table. Not exported: `Model` wants it `pub`.
#[cfg(feature = "admin")]
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_jobs",
    app = "sched",
    access = "never",
    managed = false
)]
pub struct JobRow {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub queue_name: Option<String>,
    pub unique_key: Option<String>,
}

/// The clock's row: a clock job runs only while it holds this epoch.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sched_clock", app = "sched", access = "never")]
pub struct ClockRow {
    /// Always [`Self::ID`].
    #[rustango(primary_key)]
    pub id: i64,
    pub epoch: i64,
}

impl ClockRow {
    pub const ID: i64 = 1;
}
