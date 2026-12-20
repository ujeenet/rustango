//! The one jittered retry pause, for work that lost a conflict.

use std::time::Duration;

/// `first` doubled for each earlier try and capped at `max`, then a random
/// half of it taken off, so callers that collided do not meet again.
/// `tries` is 1-based.
pub(crate) fn jittered(first: Duration, max: Duration, tries: u32) -> Duration {
    use std::hash::{BuildHasher as _, Hasher as _};
    let base = first
        .saturating_mul(1 << tries.saturating_sub(1).min(16))
        .min(max);
    let rand = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let half = base / 2;
    let spread = u64::try_from(half.as_nanos()).unwrap_or(u64::MAX);
    half + Duration::from_nanos(rand % spread.saturating_add(1).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_doubles_to_the_cap_and_keeps_half() {
        let (first, max) = (Duration::from_millis(100), Duration::from_secs(1));
        for (tries, full) in [(1, 100), (2, 200), (4, 800), (5, 1_000), (u32::MAX, 1_000)] {
            let full = Duration::from_millis(full);
            for _ in 0..50 {
                let wait = jittered(first, max, tries);
                assert!(wait >= full / 2 && wait <= full, "{tries}: {wait:?}");
            }
        }
        assert_eq!(jittered(Duration::ZERO, max, 3), Duration::ZERO);
    }

    #[test]
    fn it_is_random() {
        let one = Duration::from_secs(1);
        let first = jittered(one, one, 1);
        assert!((0..20).any(|_| jittered(one, one, 1) != first));
    }
}
