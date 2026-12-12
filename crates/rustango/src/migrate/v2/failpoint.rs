//! Pause points for the multi-process harness, built only with the
//! `_failpoints` feature. `RUSTANGO_MV2_PAUSE=mid_batch:<n>` pauses the first
//! process to reach its batch `n` (from 0, counted per process), with the
//! batch's transaction open: it writes its pid to `RUSTANGO_MV2_PAUSE_FILE`
//! and waits until that file is removed. A `<file>.claimed` beside it makes
//! the point fire once across every process.

use std::sync::atomic::{AtomicUsize, Ordering};

/// The point and the count to pause at, `<point>:<n>`.
pub(crate) const PAUSE: &str = "RUSTANGO_MV2_PAUSE";
/// The marker file the paused process writes and waits on.
pub(crate) const PAUSE_FILE: &str = "RUSTANGO_MV2_PAUSE_FILE";

/// Where a run can pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Point {
    /// After a batch's statement, before its commit (as `Crash::MidBatch`).
    MidBatch,
}

impl Point {
    fn name(self) -> &'static str {
        match self {
            Self::MidBatch => "mid_batch",
        }
    }
}

static MID_BATCH: AtomicUsize = AtomicUsize::new(0);

/// Count `point` and, when the env names this count and no process claimed
/// it yet, pause until the harness removes the marker.
pub(crate) async fn reached(point: Point) {
    let n = match point {
        Point::MidBatch => MID_BATCH.fetch_add(1, Ordering::SeqCst),
    };
    let (Ok(spec), Ok(file)) = (std::env::var(PAUSE), std::env::var(PAUSE_FILE)) else {
        return;
    };
    if spec != format!("{}:{n}", point.name()) {
        return;
    }
    let claim = format!("{file}.claimed");
    if std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&claim)
        .is_err()
    {
        return;
    }
    // Written whole, then renamed: the harness never reads half a pid.
    let tmp = format!("{file}.tmp");
    let marker = std::path::Path::new(&file);
    if std::fs::write(&tmp, std::process::id().to_string())
        .and_then(|()| std::fs::rename(&tmp, marker))
        .is_err()
    {
        return;
    }
    tracing::warn!(target: "rustango::migrate", point = %spec, "failpoint: paused");
    while marker.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}
