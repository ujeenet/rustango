//! Date buckets: the first day of the week, month, … a time falls in.
//! Built by [`bucket`](crate::core::funcs::bucket).

use super::expr::{Expr, ScalarFn};
use chrono::FixedOffset;

/// The size of a date bucket, for [`bucket`](crate::core::funcs::bucket)
/// and [`QuerySet::dates`](crate::query::QuerySet::dates).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DateKind {
    Year,
    /// Quarters start on 1 January, 1 April, 1 July and 1 October.
    Quarter,
    Month,
    /// Weeks start on the day given, also over a new year.
    Week(WeekStart),
    Day,
}

/// The first day of a week.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WeekStart {
    /// ISO 8601.
    Monday,
    Sunday,
}

/// Whose calendar a bucket follows. A fixed offset has no summer time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Zone {
    Utc,
    Fixed(FixedOffset),
}

impl Zone {
    /// Seconds to add to a UTC time.
    pub(crate) fn offset_secs(self) -> i32 {
        match self {
            Self::Utc => 0,
            Self::Fixed(offset) => offset.local_minus_utc(),
        }
    }
}

impl From<FixedOffset> for Zone {
    fn from(offset: FixedOffset) -> Self {
        Self::Fixed(offset)
    }
}

/// A date bucket, UTC unless [`Self::zone`] says otherwise. Goes wherever an
/// [`Expr`] goes.
#[derive(Debug, Clone)]
#[must_use]
pub struct Bucket {
    source: Expr,
    unit: DateKind,
    zone: Zone,
}

impl Bucket {
    pub(crate) fn new(source: Expr, unit: DateKind) -> Self {
        let zone = Zone::Utc;
        Self { source, unit, zone }
    }

    /// Cut the days in `zone`, such as a `chrono::FixedOffset`. Only for a
    /// `DateTime` source: a plain date has no zone, so the query is refused.
    pub fn zone(mut self, zone: impl Into<Zone>) -> Self {
        self.zone = zone.into();
        self
    }
}

impl From<Bucket> for Expr {
    fn from(b: Bucket) -> Self {
        let (unit, zone) = (b.unit, b.zone);
        Self::Function {
            kind: ScalarFn::DateBucket { unit, zone },
            args: vec![b.source],
        }
    }
}
