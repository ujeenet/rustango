//! One cached access token: fetched once for all waiting callers, kept
//! past a failed refresh while it still works, dropped after a 401.

use std::future::Future;
use std::time::{Duration, Instant};

/// After a failed refresh, the old token is handed out this long
/// before anyone asks the token endpoint again.
const QUIET_AFTER_FAILURE: Duration = Duration::from_secs(5);
/// The most a token reply may hold.
pub(crate) const TOKEN_BODY_MAX: usize = 64 << 10;
/// Lifetime of a token whose reply names none.
const NO_EXPIRY: Duration = Duration::from_secs(300);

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
        // Down a moment ago: the old token still works, so do not ask again yet.
        if let (Some(t), Some((at, _))) = (&slot.token, &slot.failed) {
            let now = Instant::now();
            if now < t.ends && now < *at + QUIET_AFTER_FAILURE {
                return Ok(Got {
                    value: t.value.clone(),
                    stale: None,
                });
            }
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

/// What a token endpoint answered (an OAuth2 token reply).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TokenReply {
    Granted {
        token: String,
        life: Duration,
    },
    /// A non-2xx answer. `code` is its `error` when that is a short code.
    Refused {
        status: u16,
        code: Option<String>,
    },
    /// A 2xx answer that is not a usable token: what is wrong with it.
    Malformed(&'static str),
}

/// Read a token reply. Nothing but a short error code is taken from a
/// failure: a server may echo the request, secret included, in it.
pub(crate) fn parse_token_reply(status: u16, body: &[u8]) -> TokenReply {
    let json: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    if !(200..300).contains(&status) {
        let code = json["error"]
            .as_str()
            .filter(|c| is_code(c))
            .map(str::to_owned);
        return TokenReply::Refused { status, code };
    }
    let Some(token) = json["access_token"].as_str().filter(|t| !t.is_empty()) else {
        return TokenReply::Malformed("has no access_token");
    };
    if json["token_type"]
        .as_str()
        .is_some_and(|t| !t.eq_ignore_ascii_case("bearer"))
    {
        return TokenReply::Malformed("is not a Bearer token");
    }
    TokenReply::Granted {
        token: token.to_owned(),
        life: life_of(&json),
    }
}

/// `expires_in` (seconds, a number or text) or `expires_on` (epoch seconds).
fn life_of(json: &serde_json::Value) -> Duration {
    let num = |v: &serde_json::Value| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok());
    let secs = num(&json["expires_in"]).or_else(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        Some(num(&json["expires_on"])?.saturating_sub(now))
    });
    secs.map_or(NO_EXPIRY, |s| Duration::from_secs(s.min(365 * 86_400)))
}

/// A short error code such as `invalid_client`.
fn is_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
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

    /// While the endpoint is down, callers get the old token without a
    /// new request each.
    #[tokio::test]
    async fn a_failure_quiets_fetches_while_the_old_token_works() {
        let slot = TokenSlot::<usize, &str>::default();
        let long = Duration::from_secs(60);
        let got = slot.get(|| async { Ok(token(1, Duration::ZERO, long)) });
        assert_eq!(got.await.unwrap().value, 1);
        let calls = AtomicUsize::new(0);
        for _ in 0..5 {
            let got = slot.get(|| async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err("down")
            });
            assert_eq!(got.await.unwrap().value, 1);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn token_replies_read_both_lifetimes_and_keep_only_a_code() {
        let parse = |status, body: &str| parse_token_reply(status, body.as_bytes());
        let granted = |token: &str, secs| TokenReply::Granted {
            token: token.into(),
            life: Duration::from_secs(secs),
        };
        assert_eq!(
            parse(200, r#"{"access_token":"t","expires_in":"60"}"#),
            granted("t", 60)
        );
        assert_eq!(
            parse(200, r#"{"access_token":"t","expires_in":9e99}"#),
            granted("t", 300)
        );
        let later = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 120;
        match parse(
            200,
            &format!(r#"{{"access_token":"t","expires_on":"{later}"}}"#),
        ) {
            TokenReply::Granted { life, .. } => assert!(life.as_secs().abs_diff(120) <= 2),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse(200, r#"{"token":"t"}"#),
            TokenReply::Malformed("has no access_token")
        );
        assert_eq!(
            parse(400, r#"{"error":"invalid_client"}"#),
            TokenReply::Refused {
                status: 400,
                code: Some("invalid_client".into())
            }
        );
        assert_eq!(
            parse(400, r#"{"error":"s3cr3t/x"}"#),
            TokenReply::Refused {
                status: 400,
                code: None
            }
        );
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
