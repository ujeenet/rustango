//! One cached access token: fetched once for all waiting callers, kept
//! past a failed refresh while it still works, dropped after a 401.

use std::future::Future;
use std::time::Instant;

/// A token and when to replace it.
pub(crate) struct Fetched<T> {
    pub value: T,
    /// Ask for a new one from here on.
    pub refresh: Instant,
    /// It no longer works from here on.
    pub ends: Instant,
}

/// What [`TokenSlot::get`] hands out: the token, and the refresh error
/// when it is an old one kept past a failed refresh.
pub(crate) struct Got<T, E> {
    pub value: T,
    pub stale: Option<E>,
}

/// The lock is held across the fetch, so concurrent callers share it.
pub(crate) struct TokenSlot<T, E> {
    slot: tokio::sync::Mutex<Slot<T, E>>,
}

struct Slot<T, E> {
    token: Option<Fetched<T>>,
    /// The last failure, for callers that were already waiting on it.
    failed: Option<(Instant, E)>,
}

impl<T, E> Default for TokenSlot<T, E> {
    fn default() -> Self {
        Self {
            slot: tokio::sync::Mutex::new(Slot {
                token: None,
                failed: None,
            }),
        }
    }
}

impl<T: Clone, E: Clone> TokenSlot<T, E> {
    /// The cached token, or a new one from `fetch`.
    pub(crate) async fn get<F, Fut>(&self, fetch: F) -> Result<Got<T, E>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Fetched<T>, E>>,
    {
        let asked = Instant::now();
        let mut slot = self.slot.lock().await;
        if let Some(t) = slot.token.as_ref().filter(|t| Instant::now() < t.refresh) {
            return Ok(Got {
                value: t.value.clone(),
                stale: None,
            });
        }
        let fetched = match &slot.failed {
            // It failed while this caller waited: the answer is the same.
            Some((at, why)) if *at >= asked => Err(why.clone()),
            _ => fetch().await,
        };
        match fetched {
            Ok(token) => {
                let value = token.value.clone();
                *slot = Slot {
                    token: Some(token),
                    failed: None,
                };
                Ok(Got { value, stale: None })
            }
            Err(why) => {
                slot.failed = Some((Instant::now(), why.clone()));
                // The old token still works for a moment.
                match slot.token.as_ref().filter(|t| Instant::now() < t.ends) {
                    Some(t) => Ok(Got {
                        value: t.value.clone(),
                        stale: Some(why),
                    }),
                    None => Err(why),
                }
            }
        }
    }

    /// The server refused a token: the next caller fetches, unless the
    /// cached one is no longer the one `sent` matches.
    pub(crate) async fn refused(&self, sent: impl Fn(&T) -> bool) {
        let mut slot = self.slot.lock().await;
        if slot.token.as_ref().is_some_and(|t| sent(&t.value)) {
            slot.token = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    fn token(n: usize, refresh: Duration, ends: Duration) -> Fetched<usize> {
        let now = Instant::now();
        Fetched {
            value: n,
            refresh: now + refresh,
            ends: now + ends,
        }
    }

    #[tokio::test]
    async fn a_failed_refresh_hands_out_the_old_token_until_it_ends() {
        let slot = TokenSlot::<usize, &str>::default();
        let long = Duration::from_secs(60);
        let got = slot.get(|| async { Ok(token(1, Duration::ZERO, long)) });
        assert_eq!(got.await.unwrap().value, 1);
        let got = slot.get(|| async { Err("down") }).await.unwrap();
        assert_eq!((got.value, got.stale), (1, Some("down")));

        let slot = TokenSlot::<usize, &str>::default();
        let got = slot.get(|| async { Ok(token(1, Duration::ZERO, Duration::ZERO)) });
        assert_eq!(got.await.unwrap().value, 1);
        assert_eq!(slot.get(|| async { Err("down") }).await.err(), Some("down"));
    }

    #[tokio::test]
    async fn waiters_share_one_fetch_and_one_failure() {
        for outcome in [Err("down"), Ok(7)] {
            let slot = std::sync::Arc::new(TokenSlot::<usize, &str>::default());
            let calls = std::sync::Arc::new(AtomicUsize::new(0));
            let all = (0..10).map(|_| {
                let (slot, calls) = (slot.clone(), calls.clone());
                async move {
                    slot.get(|| async {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        outcome.map(|n| token(n, Duration::from_secs(60), Duration::from_secs(60)))
                    })
                    .await
                    .map(|g| g.value)
                }
            });
            let got = futures_util::future::join_all(all).await;
            assert!(got.iter().all(|g| *g == outcome), "{got:?}");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn refused_drops_only_the_token_that_was_sent() {
        let slot = TokenSlot::<usize, &str>::default();
        let long = Duration::from_secs(60);
        let fresh = |n| move || async move { Ok(token(n, long, long)) };
        assert_eq!(slot.get(fresh(1)).await.unwrap().value, 1);
        slot.refused(|t| *t == 2).await;
        assert_eq!(slot.get(fresh(9)).await.unwrap().value, 1, "kept");
        slot.refused(|t| *t == 1).await;
        assert_eq!(slot.get(fresh(2)).await.unwrap().value, 2, "fetched");
    }
}
