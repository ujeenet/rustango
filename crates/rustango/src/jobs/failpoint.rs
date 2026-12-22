//! One in-process pause point: a tenant turn that passed the cheap
//! running count stops before its gated claim until the test releases it.

use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// An armed pause: the first turn to reach it waits for [`Pause::release`].
#[derive(Default)]
pub struct Pause {
    reached: Notify,
    released: Notify,
}

impl Pause {
    /// Wait until a turn stops here.
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    /// Let the stopped turn go on.
    pub fn release(&self) {
        self.released.notify_one();
    }
}

static ARMED: Mutex<Option<Arc<Pause>>> = Mutex::new(None);

/// Arm the pause before a gated claim; it fires once.
#[must_use]
pub fn arm_before_gated_claim() -> Arc<Pause> {
    let pause = Arc::new(Pause::default());
    *ARMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&pause));
    pause
}

/// Stop here when armed; the first caller disarms it.
pub(crate) async fn before_gated_claim() {
    let armed = ARMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(pause) = armed {
        pause.reached.notify_one();
        pause.released.notified().await;
    }
}
