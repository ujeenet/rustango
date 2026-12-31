//! The wall clock in unix seconds, and the one answer for a broken one.
//!
//! A clock that reads before 1970, or before [`CLOCK_FLOOR`](crate::core::clock::CLOCK_FLOOR)
//! (an unset RTC boots near the epoch), is an error. Verifiers treat it as
//! "expired"; signers pick their fallback explicitly with
//! [`unix_now_or`](crate::core::clock::unix_now_or).

#[cfg(test)]
use std::cell::Cell;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Earliest believable time, 2024-01-01: anything earlier is an unset clock.
pub const CLOCK_FLOOR: u64 = 1_704_067_200;

/// `d` in whole seconds, rounded up: a limit or a wait never gets shorter.
pub(crate) fn ceil_secs(d: Duration) -> u64 {
    d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0))
}

/// The system clock reads before [`CLOCK_FLOOR`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the system clock is not set (it reads before 2024-01-01)")]
#[non_exhaustive]
pub struct ClockError;

/// Now, in unix seconds.
///
/// # Errors
/// [`ClockError`] when the clock reads before [`CLOCK_FLOOR`].
pub fn unix_now() -> Result<u64, ClockError> {
    #[cfg(test)]
    if BROKEN.with(Cell::get) {
        return Err(ClockError);
    }
    checked(SystemTime::now().duration_since(UNIX_EPOCH))
}

/// [`unix_now`], or `fallback` on a broken clock. A verifier passes
/// `u64::MAX` (everything expired), a signer `0` (born expired).
#[must_use]
pub fn unix_now_or(fallback: u64) -> u64 {
    unix_now().unwrap_or(fallback)
}

/// [`unix_now`] as `i64`, for `chrono`-style timestamps.
///
/// # Errors
/// As [`unix_now`].
pub fn unix_now_i64() -> Result<i64, ClockError> {
    unix_now().map(|n| i64::try_from(n).unwrap_or(i64::MAX))
}

/// [`unix_now_i64`] for expiry checks: a broken clock answers `i64::MAX`,
/// so every `exp` has passed.
#[must_use]
pub fn unix_now_for_expiry() -> i64 {
    unix_now_i64().unwrap_or(i64::MAX)
}

/// Whether unix second `at` is at most `max_age` from now, either way: a
/// signed message's replay window. Nothing is on a broken clock.
#[cfg(any(feature = "webhook", feature = "hmac-auth"))]
pub(crate) fn within_age(at: i64, max_age: Duration) -> bool {
    unix_now_i64().is_ok_and(|now| now.abs_diff(at) <= max_age.as_secs())
}

fn checked<E>(elapsed: Result<Duration, E>) -> Result<u64, ClockError> {
    elapsed
        .ok()
        .map(|d| d.as_secs())
        .filter(|s| *s >= CLOCK_FLOOR)
        .ok_or(ClockError)
}

#[cfg(test)]
thread_local! {
    static BROKEN: Cell<bool> = const { Cell::new(false) };
}

/// Run `f` with this thread's clock broken.
#[cfg(test)]
pub(crate) fn with_broken_clock<T>(f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BROKEN.with(|b| b.set(false));
        }
    }
    BROKEN.with(|b| b.set(true));
    let _reset = Reset;
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn before_the_floor_or_1970_is_an_error() {
        assert_eq!(checked::<()>(Ok(Duration::from_secs(5))), Err(ClockError));
        assert_eq!(checked(Err(())), Err(ClockError));
        assert_eq!(
            checked::<()>(Ok(Duration::from_secs(CLOCK_FLOOR))),
            Ok(CLOCK_FLOOR)
        );
        assert!(unix_now().is_ok());
    }

    #[cfg(any(feature = "webhook", feature = "hmac-auth"))]
    #[test]
    fn a_replay_window_is_closed_on_both_sides() {
        let minute = Duration::from_secs(60);
        let now = unix_now_i64().unwrap();
        assert!(within_age(now - 30, minute) && within_age(now + 30, minute));
        for at in [now - 90, now + 90, i64::MIN, i64::MAX] {
            assert!(!within_age(at, minute), "{at}");
        }
        assert!(!with_broken_clock(|| within_age(now, Duration::MAX)));
    }

    #[test]
    fn a_broken_clock_reads_as_far_future_for_expiry() {
        with_broken_clock(|| {
            assert_eq!(unix_now_for_expiry(), i64::MAX);
            assert_eq!(unix_now_or(7), 7);
        });
        assert!(unix_now_for_expiry() < i64::MAX);
    }
}
