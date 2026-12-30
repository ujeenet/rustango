//! What the pages say about a schedule, as values for their templates.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use jiff::tz::TimeZone;
use jiff::Timestamp;
use rustango::admin::duration_words;
use rustango::core::Column as _;
use rustango::jobs::{DatabaseJobQueue, JobError, JobId, JobRun, JobState, RunOutcome};
use rustango::orm::audit::{self, AuditFilter};
use rustango::sql::{CounterPool as _, ExecError, FetcherPool as _};
use serde_json::{json, Value};
use tera::{Context, Tera};

use super::form::{describe, Form, WEEKDAYS};
use super::{id_of, Page, TABLE};
use crate::error::store;
use crate::schedule::next_shifted;
use crate::{Error, Kind, Outcome, Schedule, ScheduleRow, ScheduleRun};

/// Past this a due schedule is late: a tenant's worker looks for new work at
/// least every five minutes.
const LATE: chrono::Duration = chrono::Duration::minutes(5);

const PAGE_SIZE: i64 = 50;
const COMING: usize = 5;
const HISTORY: i64 = 10;
/// The newest runs the page shows.
const RUNS: i64 = 20;

/// `name` filled with `values`, each escaped.
pub(super) fn template(name: &str, values: &Value) -> Result<String, tera::Error> {
    static TEMPLATES: OnceLock<Result<Tera, String>> = OnceLock::new();
    let tera = TEMPLATES.get_or_init(|| {
        let mut tera = Tera::default();
        // The `.html` names are escaped, as by default.
        tera.autoescape_on(vec![".html"]);
        tera.add_raw_templates(vec![
            ("list.html", include_str!("templates/list.html")),
            ("detail.html", include_str!("templates/detail.html")),
            ("form.html", include_str!("templates/form.html")),
        ])
        .map(|()| tera)
        .map_err(|e| format!("{e:?}"))
    });
    let tera = tera.as_ref().map_err(tera::Error::message)?;
    tera.render(name, &Context::from_serialize(values)?)
}

/// One badge for a schedule: what a person should look at first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    On,
    Off,
    Late,
    Failed,
    TaskMissing,
}

impl State {
    fn of(row: &ScheduleRow, listed: bool, job: Option<&JobState>, now: DateTime<Utc>) -> Self {
        let missing = row.last_outcome == Some(Outcome::TaskMissing);
        let refused = matches!(
            row.last_outcome,
            Some(Outcome::BadPayload | Outcome::BadSchedule)
        );
        match row.next_run_at {
            _ if !row.enabled => Self::Off,
            _ if !listed || missing => Self::TaskMissing,
            Some(next) if next < now - LATE => Self::Late,
            None => Self::Failed,
            _ if refused || matches!(job, Some(JobState::Failed { .. })) => Self::Failed,
            _ => Self::On,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::On => "On",
            Self::Off => "Off",
            Self::Late => "Late",
            Self::Failed => "Failed",
            Self::TaskMissing => "Task missing",
        }
    }

    fn badge(self) -> &'static str {
        match self {
            Self::On => "b-success",
            Self::Off => "b-neutral",
            Self::Late => "b-warning",
            Self::Failed | Self::TaskMissing => "b-error",
        }
    }

    fn why(self, row: &ScheduleRow, listed: bool) -> &'static str {
        match self {
            Self::Off => "It is switched off, so it starts nothing on its own.",
            Self::TaskMissing if !listed => {
                "The code on this server does not list its task, so it cannot start."
            }
            Self::TaskMissing => {
                "The worker that ran it last does not list its task, so nothing started."
            }
            Self::Late => {
                "Its time has passed and nothing started it. Check that the job workers run."
            }
            Self::Failed => match row.last_outcome {
                Some(Outcome::BadPayload) => {
                    "Its task could not read the payload, so nothing started."
                }
                Some(Outcome::Started) if row.next_run_at.is_some() => {
                    "The last job it started failed for good. The next one starts as planned."
                }
                _ => "Its time cannot be read, so it stands still. Edit it to set a new one.",
            },
            Self::On => match row.last_outcome {
                None => "It waits for its first run.",
                Some(Outcome::SkippedLate) => {
                    "The last run was skipped: it was more than one period late."
                }
                _ => "It runs as planned.",
            },
        }
    }
}

/// A moment in the schedule's zone, with UTC beside it when that differs.
fn moment(zone: &str, at: DateTime<Utc>) -> Value {
    let utc = at.format("%Y-%m-%d %H:%M UTC").to_string();
    let local = TimeZone::get(zone)
        .ok()
        .filter(|tz| *tz != TimeZone::UTC && zone != "UTC")
        .zip(Timestamp::from_second(at.timestamp()).ok())
        .map(|(tz, t)| {
            t.to_zoned_datetime(tz)
                .strftime("%Y-%m-%d %H:%M %Z")
                .to_string()
        });
    match local {
        Some(local) => json!({ "at": local, "utc": utc }),
        None => json!({ "at": utc }),
    }
}

/// What became of the job a schedule started last.
fn job_words(job: Option<&JobState>) -> &'static str {
    match job {
        Some(JobState::Running) => "Running",
        Some(JobState::Waiting { attempts: 0, .. }) => "Waiting for a worker",
        Some(JobState::Waiting { .. }) => "Failed, will try again",
        Some(JobState::Failed { .. }) => "Failed",
        Some(_) => "Finished",
        // Cancelled, removed, or ended with no history kept.
        None => "Not recorded",
    }
}

/// How one due time went.
struct Went<'a> {
    word: &'static str,
    badge: &'static str,
    /// The job's run that says so; `None` when its newest stored one is not
    /// the end of the story.
    run: Option<&'a JobRun>,
    /// The job is gone, and the history cannot say how it ended.
    unknown: bool,
}

fn went<'a>(run: &ScheduleRun, job: Option<&'a JobRun>, state: Option<&JobState>) -> Went<'a> {
    let said = |word, badge, run| Went {
        word,
        badge,
        run,
        unknown: false,
    };
    let unknown = |word| Went {
        word,
        badge: "b-neutral",
        run: None,
        unknown: true,
    };
    match (run.outcome, state) {
        (Outcome::SkippedLate, _) => said("Skipped: too late", "b-warning", None),
        (Outcome::TaskMissing, _) => said("Task missing", "b-error", None),
        (Outcome::BadPayload, _) => said("Payload not read", "b-error", None),
        (Outcome::BadSchedule, _) => said("Time not read", "b-error", None),
        // A job still there says more than its last run.
        (Outcome::Started, Some(JobState::Running)) => said("Running", "b-info", None),
        (Outcome::Started, Some(JobState::Waiting { attempts: 0, .. })) => {
            said("Waiting for a worker", "b-info", None)
        }
        (Outcome::Started, Some(JobState::Waiting { .. })) => {
            said("Will try again", "b-warning", job)
        }
        (Outcome::Started, Some(JobState::Failed { .. })) => said("Failed", "b-error", job),
        (Outcome::Started, _) => match job.map(|j| j.outcome) {
            Some(RunOutcome::Ok) => said("OK", "b-success", job),
            Some(RunOutcome::Failed) => said("Failed", "b-error", job),
            // Another try or a cancel followed it, of which no run is kept.
            Some(_) => unknown("Ended, result not recorded"),
            None => unknown("Not recorded"),
        },
    }
}

/// The newest runs of `row`, with what the job history knows of each.
async fn runs(page: &Page, row: &ScheduleRow) -> Result<Value, Error> {
    let pool = page.home.pool();
    let runs: Vec<ScheduleRun> = ScheduleRun::objects()
        .where_(ScheduleRun::schedule_id.eq(id_of(row)))
        .order_by(&[("id", true)])
        .limit(RUNS)
        .fetch(pool)
        .await?;
    let ids: Vec<JobId> = runs
        .iter()
        .filter_map(|r| r.job_id.clone().map(JobId::from))
        .collect();
    let states = DatabaseJobQueue::states(pool, &ids).await;
    let states = states.map_err(|e| Error::Store(store(e)))?;
    let last = match DatabaseJobQueue::last_runs(pool, &ids).await {
        Ok(last) => last,
        Err(JobError::TableMissing { .. }) => HashMap::new(),
        Err(e) => return Err(Error::Store(store(e))),
    };
    let mut unrecorded = false;
    let shown: Vec<Value> = runs
        .iter()
        .map(|run| {
            let id = run.job_id.clone().map(JobId::from);
            let job = id.as_ref().and_then(|id| last.get(id));
            let state = id.as_ref().and_then(|id| states.get(id));
            let Went {
                word,
                badge,
                run: job,
                unknown,
            } = went(run, job, state);
            unrecorded |= unknown;
            let error = match run.outcome {
                Outcome::Started => page.may.job_error(job.and_then(|j| j.error.as_ref())),
                _ => page.may.start_error(run.error.as_ref()),
            };
            json!({
                "due": moment(&row.zone, run.due_at),
                "by_hand": run.by_hand,
                "started": job.map(|j| moment(&row.zone, j.started_at)),
                "finished": job.map(|j| moment(&row.zone, j.finished_at)),
                "took": job.map(|j| duration_words(j.duration)),
                "tries": job.map(|j| j.attempt).filter(|n| *n > 1),
                "result": word,
                "badge": badge,
                "url": run.job_id.as_deref().and_then(|id| page.ctx.job_url(id)),
                "error": error,
            })
        })
        .collect();
    Ok(json!({ "rows": shown, "unrecorded": unrecorded }))
}

/// The states of the last jobs of `rows`, by job id.
async fn jobs_of(page: &Page, rows: &[ScheduleRow]) -> Result<HashMap<JobId, JobState>, Error> {
    let ids: Vec<JobId> = rows
        .iter()
        .filter_map(|r| r.last_job_id.clone().map(JobId::from))
        .collect();
    let states = DatabaseJobQueue::states(page.home.pool(), &ids).await;
    states.map_err(|e| Error::Store(store(e)))
}

fn summary(page: &Page, row: &ScheduleRow, job: Option<&JobState>, now: DateTime<Utc>) -> Value {
    let listed = page.schedules.lists(&row.task);
    let state = State::of(row, listed, job, now);
    json!({
        "id": id_of(row),
        "key": row.key,
        "name": row.name,
        "task": row.task,
        "enabled": row.enabled,
        "state": state.label(),
        "badge": state.badge(),
        "why": state.why(row, listed),
        "when": describe(row),
        "zone": (row.kind == Kind::Cron).then_some(&row.zone),
        "next": row.next_run_at.map(|at| moment(&row.zone, at)),
        "last": row.last_started_at.map(|at| moment(&row.zone, at)),
        "job": row.last_job_id.as_ref().map(|_| job_words(job)),
        "differs": row.edited && page.schedules.declares(&row.key),
        "seeded": page.schedules.declares(&row.key),
        "run_count": row.run_count,
    })
}

pub(super) async fn list(page: &Page, number: i64) -> Result<Value, Error> {
    let (pool, now) = (page.home.pool(), Utc::now());
    let late = ScheduleRow::objects()
        .where_(ScheduleRow::enabled.eq(true))
        .where_(ScheduleRow::next_run_at.lt(now - LATE))
        .count(pool)
        .await?;
    let total = ScheduleRow::objects().count(pool).await?;
    let pages = (total + PAGE_SIZE - 1).div_euclid(PAGE_SIZE).max(1);
    let number = number.clamp(1, pages);
    let rows: Vec<ScheduleRow> = ScheduleRow::objects()
        .order_by(&[("name", false), ("id", false)])
        .limit(PAGE_SIZE)
        .offset((number - 1) * PAGE_SIZE)
        .fetch(pool)
        .await?;
    let jobs = jobs_of(page, &rows).await?;
    let shown: Vec<Value> = rows
        .iter()
        .map(|row| summary(page, row, job_of(row, &jobs), now))
        .collect();
    Ok(json!({
        "rows": shown, "total": total, "late": late, "page": number, "pages": pages,
    }))
}

fn job_of<'a>(row: &ScheduleRow, jobs: &'a HashMap<JobId, JobState>) -> Option<&'a JobState> {
    jobs.get(&JobId::from(row.last_job_id.clone()?))
}

pub(super) async fn detail(page: &Page, row: &ScheduleRow) -> Result<Value, Error> {
    let now = Utc::now();
    let jobs = jobs_of(page, std::slice::from_ref(row)).await?;
    let job = job_of(row, &jobs);
    let mut values = json!({ "s": summary(page, row, job, now), "payload": Value::Null });
    values["last_job"] = json!(row.last_job_id);
    // Retry keeps the id, so the link stays good.
    values["last_job_url"] = json!(row
        .last_job_id
        .as_deref()
        .and_then(|id| page.ctx.job_url(id)));
    values["catch_up"] = json!(row.catch_up);
    values["spread"] = json!((row.spread_secs > 0).then_some(row.spread_secs));
    if page.may.view_payload {
        values["payload"] = json!(row.payload);
    }
    let job_error = match job {
        Some(JobState::Failed { error, .. }) => Some(error),
        Some(JobState::Waiting { last_error, .. }) => last_error.as_ref(),
        _ => None,
    };
    let own = page.may.start_error(row.last_error.as_ref());
    values["why_not"] = json!(own.or(page.may.job_error(job_error)));
    values["runs"] = runs(page, row).await?;
    if let Some(schedule) = row.schedule() {
        values["coming"] = match coming(page, &schedule, row.next_run_at, now) {
            Ok(times) => json!(times),
            Err(_) => json!([]),
        };
    }
    values["history"] = match history(page, row).await {
        Ok(entries) => json!(entries),
        // The log is an extra; without its table the page still helps.
        Err(e) => {
            tracing::warn!(target: "rustango::schedules", error = %e, "schedule history");
            Value::Null
        }
    };
    Ok(values)
}

/// The next runs, beginning with `first` when one is planned.
fn coming(
    page: &Page,
    schedule: &Schedule,
    first: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<Vec<Value>, crate::ScheduleError> {
    let tenant = page.home.tenant_id();
    let shift = tenant.map_or(Duration::ZERO, |t| schedule.shift_for(t));
    let mut times: Vec<DateTime<Utc>> = first.filter(|at| *at > now).into_iter().collect();
    while times.len() < COMING {
        let from = times.last().copied().unwrap_or(now);
        match next_shifted(schedule, shift, from) {
            Ok(at) => times.push(at),
            Err(e) if times.is_empty() => return Err(e),
            Err(_) => break,
        }
    }
    let shown = times.into_iter().map(|at| moment(&schedule.zone, at));
    Ok(shown.collect())
}

async fn history(page: &Page, row: &ScheduleRow) -> Result<Vec<Value>, ExecError> {
    if !page.may.view_audit {
        return Ok(Vec::new());
    }
    let filter = AuditFilter::default()
        .with_entity_table(Some(TABLE.to_owned()))
        .with_entity_pk(Some(id_of(row).to_string()));
    let entries = audit::list(page.home.pool(), &filter, HISTORY, 0).await?;
    Ok(entries
        .into_iter()
        .map(|e| {
            let mut changes = e.changes;
            let action = changes
                .as_object_mut()
                .and_then(|c| c.remove(crate::edit::ACTION));
            let what = action.and_then(|a| a.as_str().map(|a| a.replace('_', " ")));
            let empty = changes.as_object().is_none_or(serde_json::Map::is_empty);
            json!({
                "what": what.unwrap_or(e.operation),
                "who": e.source,
                "at": moment(&row.zone, e.occurred_at),
                "changes": (!empty).then(|| changed_words(&changes)),
            })
        })
        .collect())
}

/// An audit entry's changes, one line each: `name: "a" to "b"`.
fn changed_words(changes: &Value) -> Vec<String> {
    let Some(fields) = changes.as_object() else {
        return vec![changes.to_string()];
    };
    let line = |(field, value): (&String, &Value)| match (value.get("before"), value.get("after")) {
        (Some(before), Some(after)) => format!("{field}: {before} to {after}"),
        _ => format!("{field}: {value}"),
    };
    fields.iter().map(line).collect()
}

pub(super) fn form(page: &Page, row: Option<&ScheduleRow>, form: &Form) -> Value {
    let time = form.schedule();
    let preview = time.and_then(|s| {
        // The stored next run counts only while the time is the stored one.
        let first = row
            .filter(|r| r.schedule().as_ref() == Some(&s))
            .and_then(|r| r.next_run_at);
        coming(page, &s, first, Utc::now()).map_err(|e| e.to_string())
    });
    let (coming, preview_error) = match preview {
        Ok(times) => (json!(times), Value::Null),
        Err(why) => (json!([]), json!(why)),
    };
    let mut tasks = page.schedules.tasks();
    if !form.task.is_empty() && !tasks.contains(&&*form.task) {
        tasks.push(&form.task);
    }
    let zones: Vec<String> = jiff::tz::db().available().map(|z| z.to_string()).collect();
    json!({
        "f": form,
        "id": row.map(id_of),
        "seeded": row.is_some_and(|r| !r.edited && page.schedules.declares(&r.key)),
        "tenant": page.home.tenant_id().is_some(),
        "tasks": tasks,
        "zones": zones,
        "weekdays": WEEKDAYS,
        "coming": coming,
        "preview_error": preview_error,
        // Time fields for `change`, task fields for `edit_task`.
        "time": row.is_none() || page.may.change,
        "job": row.is_none() || page.may.edit_task,
        "hidden_payload": row.is_some() && !page.may.view_payload,
    })
}
