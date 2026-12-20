//! When a schedule runs: a spec and the arithmetic on it. Pure: the time is
//! always passed in.

use std::time::Duration;

use chrono::{DateTime, Utc};
use croner::parser::{CronParser, FixedTimeRule, Seconds, Year};
use jiff::tz::TimeZone;
use jiff::Timestamp;

/// The shortest interval: a clock job runs at most about once a minute.
pub const MIN_INTERVAL: Duration = Duration::from_secs(60);

/// The longest interval and spread: a year.
const MAX_SECS: u64 = 366 * 24 * 60 * 60;

/// When a schedule is due.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum When {
    /// Every so many seconds of real time, on a fixed grid counted from
    /// 1970-01-01 00:00 UTC: one of an hour runs on the hour.
    Every(Duration),
    /// A five-field cron expression, or a name such as `@daily`.
    Cron(String),
}

/// A schedule: when it is due, in which zone, and what happens when it is late.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Schedule {
    pub when: When,
    /// The IANA time zone a cron expression is read in. An interval ignores it.
    pub zone: String,
    /// Tenants start at a stable point of their own within this long after
    /// the due time, so a thousand of them do not start at once.
    pub spread: Duration,
    /// Whether a run more than one period late still starts, once.
    pub catch_up: bool,
}

/// Why a schedule cannot run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ScheduleError {
    #[error("an interval is 60 to {MAX_SECS} seconds, got {0}")]
    Interval(u64),
    #[error("an interval counts whole seconds")]
    Fraction,
    #[error("a spread is at most {MAX_SECS} whole seconds")]
    Spread,
    #[error("cron expression `{cron}`: {reason}")]
    Cron { cron: String, reason: String },
    #[error("unknown time zone `{0}`")]
    Zone(String),
    /// Such as `0 0 30 2 *`.
    #[error("`{0}` is never due")]
    Never(String),
}

impl Schedule {
    /// Due every `period` of real time.
    #[must_use]
    pub fn every(period: Duration) -> Self {
        Self::new(When::Every(period))
    }

    /// Due when a cron expression matches, read in UTC unless [`Self::zone`] is set.
    #[must_use]
    pub fn cron(expression: impl Into<String>) -> Self {
        Self::new(When::Cron(expression.into()))
    }

    fn new(when: When) -> Self {
        Self {
            when,
            zone: "UTC".to_owned(),
            spread: Duration::ZERO,
            catch_up: false,
        }
    }

    /// Read the cron expression in this IANA zone, such as `Europe/Berlin`.
    #[must_use]
    pub fn zone(mut self, zone: impl Into<String>) -> Self {
        self.zone = zone.into();
        self
    }

    /// Spread tenants over this long after each due time.
    #[must_use]
    pub fn spread(mut self, spread: Duration) -> Self {
        self.spread = spread;
        self
    }

    /// Start a run that is more than one period late, once, instead of skipping it.
    #[must_use]
    pub fn catch_up(mut self, catch_up: bool) -> Self {
        self.catch_up = catch_up;
        self
    }

    /// Whether this schedule can run at all.
    ///
    /// # Errors
    /// [`ScheduleError`] naming what is wrong with it.
    pub fn check(&self, now: DateTime<Utc>) -> Result<(), ScheduleError> {
        next_after(self, now).map(drop)
    }

    /// The part of [`Self::spread`] this tenant waits. The same on every
    /// server and release: it is a hash of the id alone.
    #[must_use]
    pub fn shift_for(&self, tenant_id: i64) -> Duration {
        let spread = self.spread.as_secs();
        if spread == 0 {
            return Duration::ZERO;
        }
        // FNV-1a: std's hasher may change between Rust releases.
        let hash = tenant_id
            .to_le_bytes()
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
            });
        Duration::from_secs(hash % spread)
    }
}

/// The first time `schedule` is due strictly after `now`, before any spread.
///
/// Around a change of the clocks, a cron expression that names its hours runs
/// a missing time at the next valid minute and a repeated one once; one with
/// `*` in its hour field, and an interval, follow real time.
///
/// # Errors
/// [`ScheduleError`] when the schedule is not valid or never due again.
pub fn next_after(schedule: &Schedule, now: DateTime<Utc>) -> Result<DateTime<Utc>, ScheduleError> {
    if schedule.spread.subsec_nanos() != 0 || schedule.spread.as_secs() > MAX_SECS {
        return Err(ScheduleError::Spread);
    }
    match &schedule.when {
        When::Every(period) => next_interval(*period, now),
        When::Cron(cron) => next_cron(cron, &schedule.zone, now),
    }
}

/// [`next_after`] for one tenant, whose times are all `shift` later.
pub(crate) fn next_shifted(
    schedule: &Schedule,
    shift: Duration,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, ScheduleError> {
    let shift = chrono::Duration::from_std(shift).map_err(|_| ScheduleError::Spread)?;
    Ok(next_after(schedule, now - shift)? + shift)
}

fn next_interval(period: Duration, now: DateTime<Utc>) -> Result<DateTime<Utc>, ScheduleError> {
    if period.subsec_nanos() != 0 {
        return Err(ScheduleError::Fraction);
    }
    let secs = period.as_secs();
    let bad = || ScheduleError::Interval(secs);
    if period < MIN_INTERVAL || secs > MAX_SECS {
        return Err(bad());
    }
    let step = i64::try_from(secs).map_err(|_| bad())?;
    let slot = (now.timestamp().div_euclid(step) + 1) * step;
    DateTime::from_timestamp(slot, 0).ok_or_else(bad)
}

fn next_cron(cron: &str, zone: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, ScheduleError> {
    let bad = |reason: String| ScheduleError::Cron {
        cron: cron.to_owned(),
        reason,
    };
    let never = || ScheduleError::Never(cron.to_owned());
    let tz = TimeZone::get(zone).map_err(|_| ScheduleError::Zone(zone.to_owned()))?;
    let parsed = CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .fixed_time_rule(rule_of(cron))
        .build()
        .parse(cron)
        .map_err(|e| bad(e.to_string()))?;
    let from = Timestamp::from_second(now.timestamp())
        .map_err(|e| bad(e.to_string()))?
        .to_zoned_datetime(tz);
    let next = parsed
        .find_next_occurrence(&from, false)
        .map_err(|_| never())?;
    DateTime::from_timestamp(next.timestamp().as_second(), 0).ok_or_else(never)
}

/// Named hours are fixed times; `*` in the hour field follows real time.
fn rule_of(cron: &str) -> FixedTimeRule {
    match cron.split_whitespace().nth(1) {
        Some(hours) if !hours.contains('*') => FixedTimeRule::All,
        _ => FixedTimeRule::SingleValue,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// The next `n` due times after `from`, as UTC.
    fn run(s: &Schedule, from: &str, n: usize) -> Vec<String> {
        let mut now = at(from);
        (0..n)
            .map(|_| {
                now = next_after(s, now).unwrap();
                now.format("%m-%d %H:%M").to_string()
            })
            .collect()
    }

    fn berlin(cron: &str) -> Schedule {
        Schedule::cron(cron).zone("Europe/Berlin")
    }

    #[test]
    fn a_due_time_is_strictly_after_now() {
        let s = Schedule::cron("0 3 * * *");
        assert_eq!(
            next_after(&s, at("2026-01-01T03:00:00Z")).unwrap(),
            at("2026-01-02T03:00:00Z")
        );
        assert_eq!(
            next_after(&s, at("2026-01-01T02:59:59.999Z")).unwrap(),
            at("2026-01-01T03:00:00Z")
        );
    }

    #[test]
    fn an_interval_keeps_its_grid() {
        let s = Schedule::every(Duration::from_secs(15 * 60));
        for now in ["2026-01-01T10:00:00Z", "2026-01-01T10:14:59.5Z"] {
            assert_eq!(
                next_after(&s, at(now)).unwrap(),
                at("2026-01-01T10:15:00Z"),
                "{now}"
            );
        }
        assert_eq!(
            next_after(&s, at("1969-12-31T23:59:00Z")).unwrap(),
            at("1970-01-01T00:00:00Z")
        );
    }

    #[test]
    fn a_zone_moves_the_hour_with_its_clocks() {
        let s = berlin("0 3 * * *");
        assert_eq!(run(&s, "2026-01-10T12:00:00Z", 1), ["01-11 02:00"]);
        assert_eq!(run(&s, "2026-07-10T12:00:00Z", 1), ["07-11 01:00"]);
    }

    /// Berlin skips 02:00-03:00 on 2026-03-29: 03:00 there is 01:00 UTC.
    #[test]
    fn a_missing_time_runs_at_the_next_valid_minute() {
        for cron in ["30 2 * * *", "*/30 2 * * *", "30 2,14 * * *"] {
            assert_eq!(
                run(&berlin(cron), "2026-03-28T20:00:00Z", 1),
                ["03-29 01:00"],
                "{cron}"
            );
        }
        assert_eq!(
            run(&berlin("30 2 * * *"), "2026-03-28T20:00:00Z", 2),
            ["03-29 01:00", "03-30 00:30"]
        );
    }

    /// Berlin repeats 02:00-03:00 on 2026-10-25: at 00:00 and at 01:00 UTC.
    #[test]
    fn a_repeated_time_runs_once() {
        assert_eq!(
            run(&berlin("30 2 * * *"), "2026-10-24T20:00:00Z", 2),
            ["10-25 00:30", "10-26 01:30"]
        );
        assert_eq!(
            run(&berlin("30 2,14 * * *"), "2026-10-24T20:00:00Z", 3),
            ["10-25 00:30", "10-25 13:30", "10-26 01:30"]
        );
    }

    #[test]
    fn wildcard_hours_and_intervals_follow_real_time() {
        let every = Schedule::every(Duration::from_secs(1800));
        for (from, want) in [
            (
                "2026-03-29T00:10:00Z",
                ["03-29 00:30", "03-29 01:00", "03-29 01:30"],
            ),
            (
                "2026-10-25T00:10:00Z",
                ["10-25 00:30", "10-25 01:00", "10-25 01:30"],
            ),
        ] {
            assert_eq!(run(&berlin("*/30 * * * *"), from, 3), want);
            assert_eq!(run(&every, from, 3), want);
        }
    }

    #[test]
    fn a_bad_schedule_says_what_is_wrong() {
        let now = at("2026-01-01T00:00:00Z");
        let err = |s: Schedule| s.check(now).unwrap_err();
        let every = |secs| Schedule::every(Duration::from_secs(secs));
        assert_eq!(err(every(59)), ScheduleError::Interval(59));
        assert_eq!(
            err(every(MAX_SECS + 1)),
            ScheduleError::Interval(MAX_SECS + 1)
        );
        assert_eq!(
            err(Schedule::every(Duration::from_millis(60_500))),
            ScheduleError::Fraction
        );
        assert_eq!(
            err(Schedule::cron("0 3 * * *").zone("Mars/Base")),
            ScheduleError::Zone("Mars/Base".into())
        );
        assert_eq!(
            err(Schedule::cron("0 0 30 2 *")),
            ScheduleError::Never("0 0 30 2 *".into())
        );
        // Five fields only: a sixth would be seconds, under the minimum.
        for cron in ["* * * * * *", "61 * * * *", "", "tomorrow"] {
            assert!(
                matches!(err(Schedule::cron(cron)), ScheduleError::Cron { .. }),
                "{cron}"
            );
        }
        assert_eq!(
            err(every(60).spread(Duration::from_millis(1))),
            ScheduleError::Spread
        );
    }

    #[test]
    fn a_spread_is_stable_and_inside_its_window() {
        let s = Schedule::cron("0 3 * * *").spread(Duration::from_secs(600));
        let shifts: Vec<u64> = (1..=200).map(|t| s.shift_for(t).as_secs()).collect();
        assert!(shifts.iter().all(|s| *s < 600));
        let distinct: std::collections::HashSet<_> = shifts.iter().collect();
        assert!(distinct.len() > 100, "{}", distinct.len());
        assert_eq!(Schedule::cron("0 3 * * *").shift_for(7), Duration::ZERO);

        let shift = Duration::from_secs(300);
        let first = next_shifted(&s, shift, at("2026-01-01T03:01:00Z")).unwrap();
        assert_eq!(first, at("2026-01-01T03:05:00Z"), "03:00 still to come");
        let second = next_shifted(&s, shift, first).unwrap();
        assert_eq!(second, at("2026-01-02T03:05:00Z"));
    }
}
