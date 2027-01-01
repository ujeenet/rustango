//! When a summary table is refreshed by itself: one schedule of the add-on
//! `rustango-schedules` for each table.

use chrono::Utc;
use std::time::Duration;

use rustango::core::Column as _;
use rustango::sql::FetcherPool as _;
use rustango_schedules::{Draft, Error, Home, Schedule, ScheduleRow, Schedules, When};

use super::questions::time_text;
use super::queue::Queue;
use super::*;
use crate::RefreshSummary;

/// How often: the posted word, and what the list shows.
const EVERY: [(&str, &str); 4] = [
    ("never", "Not by itself"),
    ("hour", "Every hour"),
    ("day", "Every day"),
    ("week", "Every week"),
];
const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const HOUR: Duration = Duration::from_secs(3600);

/// The key of the schedule of `t`. Its id stays when its name changes.
fn key_of(t: &DynTable) -> String {
    format!("dyn-refresh-{}", id_of(t))
}

async fn row_of(t: &DynTable, pool: &Pool) -> Result<Option<ScheduleRow>, Error> {
    let mine = ScheduleRow::objects().where_(ScheduleRow::key.eq(key_of(t)));
    Ok(mine.fetch(pool).await?.into_iter().next())
}

/// The schedules of the app, and the database they are in.
fn at(page: &Page) -> Option<(&'static Schedules, Home)> {
    let schedules = page.console.schedules.as_ref()?;
    let home = match Queue::of(page)? {
        Queue::One(queue) => Home::from(queue),
        #[cfg(feature = "tenancy")]
        Queue::Tenant(queue) => Home::from(*queue),
    };
    Some((schedules, home))
}

fn failed(page: &Page, e: &Error) -> Response {
    let (status, why) = match e {
        Error::Schedule(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "This time cannot be used. Write it like 03:00, and a time zone like Europe/Berlin."
                .to_owned(),
        ),
        Error::UnknownTask(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "The app does not let a schedule refresh a table yet: add \
             `.task::<RefreshSummary>()` to its `Schedules`."
                .to_owned(),
        ),
        e => {
            tracing::error!(target: "rustango::dynmodels", error = %e, "a timetable");
            let why = "The timetable could not be saved. The log has the reason.";
            (StatusCode::SERVICE_UNAVAILABLE, why.to_owned())
        }
    };
    alert(&page.ctx, status, &why)
}

/// The words of the form for `s`; `None` for a time the form cannot write.
fn words(s: &Schedule) -> Option<(&'static str, String, usize)> {
    let cron = match &s.when {
        When::Every(HOUR) => return Some(("hour", String::new(), 1)),
        When::Cron(cron) => cron,
        _ => return None,
    };
    let parts: Vec<&str> = cron.split(' ').collect();
    let [minute, hour, "*", "*", day] = parts[..] else {
        return None;
    };
    let (minute, hour) = (minute.parse::<u8>().ok()?, hour.parse::<u8>().ok()?);
    let time = format!("{hour:02}:{minute:02}");
    match day {
        "*" => Some(("day", time, 1)),
        day => Some(("week", time, day.parse().ok().filter(|d| *d < DAYS.len())?)),
    }
}

/// Whether the form would show both alike.
fn is_same(a: &Schedule, b: &Schedule) -> bool {
    words(a).is_some_and(|of| Some(of) == words(b)) && a.zone == b.zone
}

/// What the form asks for; `None` for no timetable.
fn posted(page: &Page) -> Option<Schedule> {
    let zone = match page.posted("zone") {
        "" => "UTC",
        zone => zone,
    };
    let (hour, minute) = page.posted("time").split_once(':').unwrap_or(("", ""));
    // What is no number, the schedule refuses.
    let plain = |t: &str| t.trim_start_matches('0').to_owned();
    let time = |t: &str| match plain(t) {
        n if n.is_empty() && !t.is_empty() => "0".to_owned(),
        n => n,
    };
    let at = format!("{} {}", time(minute), time(hour));
    let day = page.posted("day");
    let cron = match page.posted("every") {
        "hour" => return Some(Schedule::every(HOUR).zone(zone)),
        "day" => format!("{at} * * *"),
        "week" => format!("{at} * * {day}"),
        _ => return None,
    };
    Some(Schedule::cron(cron).zone(zone))
}

/// The timetable of `t` for its page; null when the app has no schedules.
pub(super) async fn json(page: &Page, t: &DynTable) -> Value {
    if at(page).is_none() {
        return Value::Null;
    }
    let row = match row_of(t, page.pool()).await {
        Ok(row) => row,
        Err(e) => {
            tracing::warn!(target: "rustango::dynmodels", error = %e, "a timetable");
            return Value::Null;
        }
    };
    let schedule = row.as_ref().and_then(ScheduleRow::schedule);
    let known = schedule.as_ref().and_then(words);
    let own = row.is_some() && known.is_none();
    let (every, time, day) = known.unwrap_or(("never", String::new(), 1));
    let time = if time.is_empty() {
        "03:00".to_owned()
    } else {
        time
    };
    let id = row.as_ref().and_then(|r| r.id.get());
    json!({
        "every": every, "time": time, "day": day, "own": own,
        "zone": schedule.map_or_else(|| "UTC".to_owned(), |s| s.zone),
        "all": EVERY, "days": DAYS, "on": row.as_ref().is_some_and(|r| r.enabled),
        "next": time_text(row.as_ref().and_then(|r| r.next_run_at)),
        "url": id.filter(|_| page.ctx.holds("sched_schedule", "view"))
            .map(|id| page.ctx.url(&format!("/sched_schedule/{id}"))),
    })
}

/// Save the posted timetable of `t`.
pub(super) async fn save(page: &Page, t: &DynTable) -> Result<(), Response> {
    let Some((schedules, home)) = at(page).filter(|_| !page.posted("every").is_empty()) else {
        return Ok(());
    };
    let now = Utc::now();
    let run = async {
        let row = row_of(t, page.pool()).await?;
        let old = row.as_ref().and_then(|r| Some((r, *r.id.get()?)));
        match (posted(page), old) {
            // The form shows a time it cannot write as it is.
            _ if page.posted("every") == "own" => Ok(()),
            (None, None) => Ok(()),
            (None, Some((_, id))) => schedules.delete(&home, id, now).await,
            (Some(s), None) => schedules
                .create(&home, draft(page, t, s), now)
                .await
                .map(drop),
            (Some(s), Some((row, id))) => {
                let s = match row.schedule() {
                    Some(was) if is_same(&was, &s) => return Ok(()),
                    // The form says nothing about the rest of it.
                    Some(was) => s.spread(was.spread).catch_up(was.catch_up),
                    None => s,
                };
                let mut new = draft(page, t, s);
                new.enabled = row.enabled;
                schedules.update(&home, id, new, now).await.map(drop)
            }
        }
    };
    run.await.map_err(|e| failed(page, &e))
}

fn draft(page: &Page, t: &DynTable, schedule: Schedule) -> Draft {
    use rustango::jobs::Job as _;
    let job = json!(RefreshSummary::new(&*t.name)).to_string();
    let mut draft = Draft::new(key_of(t), RefreshSummary::NAME, job, schedule);
    draft.name = format!("Refresh {}", page.label(t))
        .chars()
        .take(200)
        .collect();
    draft
}

/// After a change of `t`: its timetable goes with it, or follows its name.
pub(super) async fn follow(page: &Page, t: &DynTable) {
    if !matches!(t.kind.as_str(), "summary") {
        return;
    }
    let Some((schedules, home)) = at(page) else {
        return;
    };
    let now = Utc::now();
    let run = async {
        let Some(row) = row_of(t, page.pool()).await? else {
            return Ok(());
        };
        let Some(id) = row.id.get().copied() else {
            return Ok(());
        };
        if t.state == DynState::Dropped {
            return schedules.delete(&home, id, now).await;
        }
        let Some(schedule) = row.schedule() else {
            return Ok(());
        };
        let mut new = draft(page, t, schedule);
        new.enabled = row.enabled;
        if new.payload == row.payload && new.name == row.name {
            return Ok(());
        }
        schedules.update(&home, id, new, now).await.map(drop)
    };
    if let Err(e) = run.await {
        tracing::error!(target: "rustango::dynmodels", table = %t.name, error = %e, "its timetable");
    }
}
