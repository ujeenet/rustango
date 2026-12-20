//! The database queues started in this process, so a job the admin puts
//! back runs now instead of at the next poll. Holds wake handles only: a
//! wake names a tenant by id and makes a worker look, nothing more.

use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::{mpsc, Notify};

enum Wake {
    /// A tenant supervisor; it probes the tenant a wake names.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    Tenants(mpsc::UnboundedSender<i64>),
    /// A single-database queue's workers.
    Queue(Weak<Notify>),
}

impl Wake {
    fn alive(&self) -> bool {
        match self {
            Self::Tenants(tx) => !tx.is_closed(),
            Self::Queue(n) => n.strong_count() > 0,
        }
    }
}

static WAKES: Mutex<Vec<Wake>> = Mutex::new(Vec::new());

fn add(wake: Wake) {
    let mut wakes = WAKES.lock().unwrap_or_else(PoisonError::into_inner);
    wakes.retain(Wake::alive);
    wakes.push(wake);
}

/// A tenant supervisor started.
#[cfg(feature = "tenancy")]
pub(crate) fn add_tenants(tx: mpsc::UnboundedSender<i64>) {
    add(Wake::Tenants(tx));
}

/// A single-database queue started.
pub(crate) fn add_queue(notify: &Arc<Notify>) {
    add(Wake::Queue(Arc::downgrade(notify)));
}

/// Wake the workers of `tenant` (its org id), or every single-database
/// queue for `None`. `true` when one runs in this process.
#[cfg(feature = "admin")]
pub(crate) fn wake(tenant: Option<i64>) -> bool {
    let wakes = WAKES.lock().unwrap_or_else(PoisonError::into_inner);
    let mut woke = false;
    for w in wakes.iter() {
        match (w, tenant) {
            (Wake::Tenants(tx), Some(org)) => woke |= tx.send(org).is_ok(),
            (Wake::Queue(n), None) => {
                if let Some(n) = n.upgrade() {
                    n.notify_one();
                    woke = true;
                }
            }
            _ => {}
        }
    }
    woke
}
