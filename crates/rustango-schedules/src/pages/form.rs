//! The schedule form: what was typed, kept as text so a refused form shows it
//! again, and its presets.

use std::time::Duration;

use serde::Serialize;

use crate::schedule::{Schedule, When};
use crate::{Draft, ScheduleRow};

/// The fields that need `change`.
pub(super) const TIME: &[&str] = &[
    "name", "enabled", "preset", "every", "unit", "at", "weekday", "monthday", "cron", "zone",
    "spread", "catch_up",
];

/// The fields that need `edit_task`.
pub(super) const TASK: &[&str] = &["task", "payload"];

pub(super) const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const UNITS: [(&str, u64); 3] = [("days", 86_400), ("hours", 3_600), ("minutes", 60)];

/// A posted form.
pub(super) struct Posted(Vec<(String, String)>);

impl Posted {
    pub(super) fn new(pairs: Vec<(String, String)>) -> Self {
        Self(pairs)
    }

    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| &**v)
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub(super) fn has_any(&self, names: &[&str]) -> bool {
        names.iter().any(|n| self.has(n))
    }

    fn text(&self, name: &str) -> String {
        self.get(name).unwrap_or_default().trim().to_owned()
    }
}

#[derive(Clone, Serialize)]
pub(super) struct Form {
    pub(super) key: String,
    pub(super) name: String,
    pub(super) enabled: bool,
    /// `every`, `daily`, `weekly`, `monthly` or `cron`.
    pub(super) preset: String,
    every: String,
    unit: String,
    at: String,
    weekday: String,
    monthday: String,
    cron: String,
    zone: String,
    spread: String,
    catch_up: bool,
    pub(super) task: String,
    pub(super) payload: String,
}

impl Form {
    /// A new schedule: every day at 03:00, switched on.
    pub(super) fn blank() -> Self {
        Self {
            key: String::new(),
            name: String::new(),
            enabled: true,
            preset: "daily".into(),
            every: "1".into(),
            unit: "hours".into(),
            at: "03:00".into(),
            weekday: "1".into(),
            monthday: "1".into(),
            cron: String::new(),
            zone: "UTC".into(),
            spread: "0".into(),
            catch_up: false,
            task: String::new(),
            payload: "{}".into(),
        }
    }

    /// `row` as a form, its payload only for someone who may see it.
    pub(super) fn of(row: &ScheduleRow, with_payload: bool) -> Self {
        let mut form = Self {
            key: row.key.clone(),
            name: row.name.clone(),
            enabled: row.enabled,
            zone: row.zone.clone(),
            spread: row.spread_secs.to_string(),
            catch_up: row.catch_up,
            task: row.task.clone(),
            payload: if with_payload {
                row.payload.clone()
            } else {
                String::new()
            },
            ..Self::blank()
        };
        match row.schedule().map(|s| s.when) {
            Some(When::Every(period)) => form.show_interval(period.as_secs()),
            Some(When::Cron(cron)) => form.show_cron(&cron),
            None => form.preset = "cron".into(),
        }
        form
    }

    fn show_interval(&mut self, secs: u64) {
        self.preset = "every".into();
        let fits = UNITS.iter().find(|(_, size)| secs.is_multiple_of(*size));
        let (unit, size) = fits.copied().unwrap_or(("seconds", 1));
        self.unit = unit.into();
        self.every = (secs / size).to_string();
    }

    /// The simplest preset that writes exactly `cron`.
    fn show_cron(&mut self, cron: &str) {
        self.cron = cron.to_owned();
        self.preset = "cron".into();
        let fields: Vec<&str> = cron.split_whitespace().collect();
        let [minute, hour, monthday, month, weekday] = fields[..] else {
            return;
        };
        let (Some(minute), Some(hour)) = (number(minute, 0, 59), number(hour, 0, 23)) else {
            return;
        };
        let day = number(monthday, 1, 31);
        let week = number(weekday, 0, 7);
        self.preset = match (day, month, week) {
            (None, "*", None) if monthday == "*" && weekday == "*" => "daily",
            (None, "*", Some(week)) if monthday == "*" => {
                self.weekday = (week % 7).to_string();
                "weekly"
            }
            (Some(day), "*", None) if weekday == "*" => {
                self.monthday = day.to_string();
                "monthly"
            }
            _ => return,
        }
        .into();
        self.at = format!("{hour:02}:{minute:02}");
    }

    /// Everything a new schedule takes from `posted`.
    pub(super) fn with(self, posted: &Posted) -> Self {
        let mut form = self.with_time(posted).with_task(posted);
        form.key = posted.text("key");
        form
    }

    pub(super) fn with_time(mut self, posted: &Posted) -> Self {
        // The page sends no field its preset does not read; those stay.
        for (field, name) in [
            (&mut self.name, "name"),
            (&mut self.preset, "preset"),
            (&mut self.every, "every"),
            (&mut self.unit, "unit"),
            (&mut self.at, "at"),
            (&mut self.weekday, "weekday"),
            (&mut self.monthday, "monthday"),
            (&mut self.cron, "cron"),
            (&mut self.zone, "zone"),
            (&mut self.spread, "spread"),
        ] {
            if posted.has(name) {
                *field = posted.text(name);
            }
        }
        // A browser sends nothing for an empty checkbox.
        self.enabled = posted.has("enabled");
        self.catch_up = posted.has("catch_up");
        self
    }

    pub(super) fn with_task(mut self, posted: &Posted) -> Self {
        self.task = posted.text("task");
        self.payload = posted.text("payload");
        self
    }

    /// The typed time; the crate checks what only it knows.
    ///
    /// # Errors
    /// Which field cannot be read.
    pub(super) fn schedule(&self) -> Result<Schedule, String> {
        let base = match &*self.preset {
            "every" => {
                let size = match &*self.unit {
                    "seconds" => 1,
                    unit => {
                        UNITS
                            .iter()
                            .find(|(name, _)| *name == unit)
                            .ok_or("Choose minutes, hours or days.")?
                            .1
                    }
                };
                let count: u64 = self
                    .every
                    .parse()
                    .map_err(|_| "\"Every\" takes a whole number.")?;
                Schedule::every(Duration::from_secs(count.saturating_mul(size)))
            }
            "cron" => Schedule::cron(self.cron.clone()),
            preset => {
                let (hour, minute) = self.time()?;
                let days = match preset {
                    "daily" => "* * *".to_owned(),
                    "weekly" => {
                        let day = number(&self.weekday, 0, 6).ok_or("Choose a day of the week.")?;
                        format!("* * {day}")
                    }
                    "monthly" => {
                        let day = number(&self.monthday, 1, 31)
                            .ok_or("The day of the month is 1 to 31.")?;
                        format!("{day} * *")
                    }
                    _ => return Err("Choose how often it runs.".into()),
                };
                Schedule::cron(format!("{minute} {hour} {days}"))
            }
        };
        let spread = self
            .spread
            .parse()
            .map_err(|_| "\"Spread\" takes whole seconds.")?;
        Ok(base
            .zone(self.zone.clone())
            .spread(Duration::from_secs(spread))
            .catch_up(self.catch_up))
    }

    fn time(&self) -> Result<(u32, u32), &'static str> {
        self.at
            .split_once(':')
            .and_then(|(h, m)| Some((number(h, 0, 23)?, number(m, 0, 59)?)))
            .ok_or("The time is written like 03:00.")
    }

    /// The form as a draft.
    ///
    /// # Errors
    /// Which field cannot be read.
    pub(super) fn draft(&self) -> Result<Draft, String> {
        let schedule = self.schedule()?;
        let limit = |what: &str, text: &str, max: usize| {
            if text.chars().count() > max {
                return Err(format!("The {what} has more than {max} characters."));
            }
            Ok(())
        };
        limit("name", &self.name, 200)?;
        limit("cron expression", &self.cron, 200)?;
        let mut draft = Draft::new(
            self.key.clone(),
            self.task.clone(),
            self.payload.clone(),
            schedule,
        );
        if !self.name.is_empty() {
            draft.name.clone_from(&self.name);
        }
        draft.enabled = self.enabled;
        Ok(draft)
    }
}

/// `text` as a plain number in `min..=max`.
fn number(text: &str, min: u32, max: u32) -> Option<u32> {
    let plain = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let n = plain.then(|| text.parse().ok())??;
    (min..=max).contains(&n).then_some(n)
}

/// A schedule's time in words, such as `Every Monday at 03:00`.
pub(super) fn describe(row: &ScheduleRow) -> String {
    let form = Form::of(row, false);
    let at = &form.at;
    match &*form.preset {
        "every" if form.every == "1" => {
            format!("Every {}", form.unit.trim_end_matches('s'))
        }
        "every" => format!("Every {} {}", form.every, form.unit),
        "daily" => format!("Every day at {at}"),
        "weekly" => {
            let day = form
                .weekday
                .parse()
                .ok()
                .and_then(|d: usize| WEEKDAYS.get(d));
            format!("Every {} at {at}", day.unwrap_or(&"week"))
        }
        "monthly" => format!("Day {} of each month at {at}", form.monthday),
        _ => format!("Cron {}", form.cron),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posted(pairs: &[(&str, &str)]) -> Posted {
        let own = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
        Posted::new(pairs.iter().map(own).collect())
    }

    /// Each preset writes the time it says, and reads its own back.
    #[test]
    fn a_preset_round_trips() {
        let cases: [(&[(&str, &str)], When); 5] = [
            (
                &[("preset", "every"), ("every", "90"), ("unit", "minutes")],
                When::Every(Duration::from_secs(5400)),
            ),
            (
                &[("preset", "daily"), ("at", "03:05")],
                When::Cron("5 3 * * *".into()),
            ),
            (
                &[("preset", "weekly"), ("at", "23:59"), ("weekday", "0")],
                When::Cron("59 23 * * 0".into()),
            ),
            (
                &[("preset", "monthly"), ("at", "00:00"), ("monthday", "31")],
                When::Cron("0 0 31 * *".into()),
            ),
            (
                &[("preset", "cron"), ("cron", "*/5 * * * *")],
                When::Cron("*/5 * * * *".into()),
            ),
        ];
        for (fields, when) in cases {
            let mut fields = fields.to_vec();
            fields.extend([("zone", "UTC"), ("spread", "0")]);
            let form = Form::blank().with_time(&posted(&fields));
            let schedule = form.schedule().expect("a time");
            assert_eq!(schedule.when, when);
            let mut again = Form::blank();
            match &schedule.when {
                When::Every(p) => again.show_interval(p.as_secs()),
                When::Cron(c) => again.show_cron(c),
            }
            assert_eq!(again.preset, form.preset);
            again.zone = "UTC".into();
            assert_eq!(again.schedule().expect("a time").when, when);
        }
    }

    /// An expression no preset writes stays an expression.
    #[test]
    fn another_expression_stays_cron() {
        for cron in [
            "0 3 1 * 1",
            "0 3 1 1 *",
            "*/5 3 * * *",
            "0 3 * * 1-5",
            "@daily",
            "0 25 * * *",
            "0 3 * *",
        ] {
            let mut form = Form::blank();
            form.show_cron(cron);
            assert_eq!(form.preset, "cron", "{cron}");
            assert_eq!(form.cron, cron);
        }
    }

    #[test]
    fn a_bad_field_is_named() {
        for (fields, word) in [
            (
                &[("preset", "every"), ("every", "x"), ("unit", "hours")][..],
                "Every",
            ),
            (
                &[("preset", "every"), ("every", "1"), ("unit", "eons")],
                "days",
            ),
            (&[("preset", "daily"), ("at", "25:00")], "03:00"),
            (
                &[("preset", "weekly"), ("at", "01:00"), ("weekday", "9")],
                "week",
            ),
            (
                &[("preset", "monthly"), ("at", "01:00"), ("monthday", "0")],
                "month",
            ),
            (&[("preset", "often")], "how often"),
            (
                &[("preset", "cron"), ("cron", "* * * * *"), ("spread", "-1")],
                "Spread",
            ),
        ] {
            let why = Form::blank()
                .with_time(&posted(fields))
                .schedule()
                .unwrap_err();
            assert!(why.contains(word), "{why}");
        }
    }
}
