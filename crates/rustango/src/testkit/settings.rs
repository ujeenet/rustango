//! Override [`Settings`] for the span of one test.
//!
//! [`with_overridden`](crate::testkit::settings::with_overridden) runs a
//! future with a task-local overlay. Inside it, `Settings::load` and
//! `Settings::load_from_env` return the overlay instead of reading
//! `config/`, and [`current`] returns it. `Settings::load_from(dir, _)`
//! and code holding its own `&Settings` do not see it.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::testkit::settings::with_overridden;
//! use rustango::config::Settings;
//!
//! #[tokio::test]
//! async fn uses_the_test_database() {
//!     let mut s = Settings::default();
//!     s.database.url = Some("sqlite::memory:".into());
//!     with_overridden(s, async {
//!         let cfg = Settings::load_from_env().unwrap();
//!         assert_eq!(cfg.database.url.as_deref(), Some("sqlite::memory:"));
//!         // ... run code that loads settings itself ...
//!     })
//!     .await;
//! }
//! ```
//!
//! ## Scope
//!
//! The overlay is task-local. A task started with `tokio::spawn`
//! inside the scope does not inherit it.
//!
//! ## When to use it
//!
//! Most handlers take a `&Settings` argument, so a test should build
//! its own and pass it in. Reach for the overlay only when the code
//! under test loads settings itself and gives you no place to hand
//! one in.
//!
//! [`Settings`]: crate::config::Settings
//! [`current`]: crate::testkit::settings::current

use std::panic::resume_unwind;
use std::sync::OnceLock;

use crate::config::Settings;
use crate::panic_guard;

tokio::task_local! {
    pub(crate) static OVERLAY: Settings;
}

/// What [`current`] returns when no overlay is active. Set it with
/// [`install_fallback`], or get `Settings::default()`.
static FALLBACK: OnceLock<Settings> = OnceLock::new();

/// Run `future` with `overlay` as the active Settings. Inside the
/// scope [`current`] returns `overlay`; outside it, the fallback.
///
/// A `setting_changed` signal fires on entry and on exit, so code
/// that caches config can refresh. When `future` panics the exit signal
/// fires first, then the panic goes on.
pub async fn with_overridden<F>(overlay: Settings, future: F) -> F::Output
where
    F: std::future::Future,
{
    use crate::orm::signals::setting::{send_setting_changed, SettingChangedContext};
    // Let receivers flush cached config before the overlay applies.
    send_setting_changed(SettingChangedContext { enter: true }).await;
    let result = OVERLAY
        .scope(overlay, panic_guard::catch_unwind(future))
        .await;
    // And again, so they refresh against the restored settings.
    send_setting_changed(SettingChangedContext { enter: false }).await;
    result.unwrap_or_else(|panic| resume_unwind(panic))
}

/// The active Settings: the task's overlay, else the fallback, else
/// `Settings::default()`. Never panics.
#[must_use]
pub fn current() -> Settings {
    if let Ok(overlay) = OVERLAY.try_with(Clone::clone) {
        return overlay;
    }
    FALLBACK.get().cloned().unwrap_or_default()
}

/// The overlay alone, for `Settings::load` / `load_from_env`.
pub(crate) fn overlay() -> Option<Settings> {
    OVERLAY.try_with(Clone::clone).ok()
}

/// Set the Settings [`current`] returns outside any overlay. Call it
/// once at startup. Only the first call takes effect.
///
/// Returns `true` if this call installed the fallback, `false` if one
/// was already there.
pub fn install_fallback(fallback: Settings) -> bool {
    FALLBACK.set(fallback).is_ok()
}

/// `true` when this task has an overlay. For assertions only; do not
/// branch on it in production code.
#[must_use]
pub fn has_overlay() -> bool {
    OVERLAY.try_with(|_| ()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn current_outside_overlay_returns_default() {
        // A sibling test may already have installed FALLBACK for the
        // whole binary, so only check that current() does not panic
        // and that no overlay is active.
        let _ = current();
        assert!(!has_overlay());
    }

    #[tokio::test]
    async fn with_overridden_swaps_in_overlay() {
        let mut overlay = Settings::default();
        overlay.database.url = Some("test-override-secret".into());

        with_overridden(overlay.clone(), async move {
            assert!(has_overlay());
            let active = current();
            assert_eq!(active.database.url.as_deref(), Some("test-override-secret"));
        })
        .await;

        // Outside the scope, no overlay.
        assert!(!has_overlay());
        let outside = current();
        assert_ne!(
            outside.database.url.as_deref(),
            Some("test-override-secret")
        );
    }

    #[tokio::test]
    async fn overlay_is_scoped_per_task() {
        // Two tasks, two overlays; neither sees the other's.
        let mut a = Settings::default();
        a.database.url = Some("alpha".into());
        let mut b = Settings::default();
        b.database.url = Some("beta".into());

        let ta = tokio::spawn(with_overridden(a, async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            current().database.url
        }));
        let tb = tokio::spawn(with_overridden(b, async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            current().database.url
        }));
        let (got_a, got_b) = (ta.await.unwrap(), tb.await.unwrap());
        assert_eq!(got_a.as_deref(), Some("alpha"));
        assert_eq!(got_b.as_deref(), Some("beta"));
    }

    #[tokio::test]
    async fn nested_overlay_replaces_outer() {
        let mut outer = Settings::default();
        outer.database.url = Some("outer".into());
        let mut inner = Settings::default();
        inner.database.url = Some("inner".into());

        with_overridden(outer.clone(), async move {
            assert_eq!(current().database.url.as_deref(), Some("outer"));
            with_overridden(inner, async {
                assert_eq!(current().database.url.as_deref(), Some("inner"));
            })
            .await;
            // The outer overlay is back.
            assert_eq!(current().database.url.as_deref(), Some("outer"));
        })
        .await;
    }

    #[tokio::test]
    async fn framework_loads_see_the_overlay() {
        let mut overlay = Settings::default();
        overlay.database.url = Some("from-overlay".into());
        with_overridden(overlay, async {
            for loaded in [Settings::load("prod"), Settings::load_from_env()] {
                assert_eq!(
                    loaded.unwrap().database.url.as_deref(),
                    Some("from-overlay")
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn install_fallback_first_caller_wins() {
        // FALLBACK is process-global and cannot be reset, and test
        // order is not fixed, so check only that at most one call
        // returns true.
        let mut a = Settings::default();
        a.database.url = Some("fallback-a".into());
        let mut b = Settings::default();
        b.database.url = Some("fallback-b".into());
        let result_a = install_fallback(a);
        let result_b = install_fallback(b);
        assert!(
            !(result_a && result_b),
            "install_fallback returned true twice; OnceLock contract broken"
        );
    }
}
