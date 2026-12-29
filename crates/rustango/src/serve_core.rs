//! The serve core the running thread belongs to. In the per-core serve mode
//! each core thread has its own runtime; what must outlive a request, or is
//! shared by all cores, runs on the main runtime through this module. Off a
//! core thread everything stays on the current runtime.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use tokio::runtime::Handle;
use tokio::task::JoinHandle;

/// One serve core: `index` of `count`, and the runtime the server started on.
#[derive(Clone, Debug)]
pub(crate) struct Core {
    pub(crate) index: usize,
    pub(crate) count: usize,
    pub(crate) main: Handle,
}

/// Stack of the threads `#[rustango::main]` starts, unless it names one.
pub(crate) const MAIN_STACK_SIZE: usize = 8 * 1024 * 1024;

/// What the main runtime's threads got: a handler needs the same on a core.
static STACK_SIZE: AtomicUsize = AtomicUsize::new(MAIN_STACK_SIZE);

pub(crate) fn set_stack_size(bytes: usize) {
    STACK_SIZE.store(bytes, Ordering::Relaxed);
}

pub(crate) fn stack_size() -> usize {
    STACK_SIZE.load(Ordering::Relaxed)
}

thread_local! {
    static CORE: RefCell<Option<Core>> = const { RefCell::new(None) };
}

/// Make the running thread part of `core`, until the thread ends. For the
/// core thread itself and the blocking threads of its runtime.
pub(crate) fn join(core: Core) {
    CORE.set(Some(core));
}

/// The core of the running thread; `None` outside the per-core mode, and in
/// a drop that runs while the thread ends.
pub(crate) fn current() -> Option<Core> {
    CORE.try_with(|core| core.borrow().clone()).ok().flatten()
}

/// `index` and `count` of [`current`], without the cost of cloning a handle.
pub(crate) fn place() -> Option<(usize, usize)> {
    CORE.try_with(|core| core.borrow().as_ref().map(|c| (c.index, c.count)))
        .ok()
        .flatten()
}

/// The main runtime on a core thread, else the current one; `None` outside
/// any runtime.
pub(crate) fn main_handle() -> Option<Handle> {
    current()
        .map(|core| core.main)
        .or_else(|| Handle::try_current().ok())
}

/// [`tokio::spawn`] on the main runtime, for work that outlives its request.
///
/// # Panics
/// Outside any runtime, as [`tokio::spawn`].
#[track_caller]
pub(crate) fn spawn_on_main<F>(work: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match current() {
        Some(core) => core.main.spawn(work),
        None => tokio::spawn(work),
    }
}

/// `work`, polled here with its sockets and timers on the main runtime.
/// Unlike a spawn it may borrow, keeps task-locals and stops when dropped.
pub(crate) fn on_main<F: Future>(work: F) -> OnMain<F> {
    OnMain {
        main: current().map(|core| core.main),
        work: Box::pin(work),
    }
}

/// See [`on_main`].
pub(crate) struct OnMain<F> {
    main: Option<Handle>,
    work: Pin<Box<F>>,
}

impl<F: Future> Future for OnMain<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let main = self.main.clone();
        let _entered = main.as_ref().map(Handle::enter);
        self.work.as_mut().poll(cx)
    }
}

/// A serve core for tests: a thread with its own runtime.
#[cfg(test)]
pub(crate) struct TestCore {
    jobs: Option<tokio::sync::mpsc::UnboundedSender<Pin<Box<dyn Future<Output = ()> + Send>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(test)]
impl TestCore {
    /// Core `index` of `count`; the running runtime is the main one.
    pub(crate) fn start(index: usize, count: usize) -> Self {
        let main = Handle::current();
        let (jobs, mut queue) = tokio::sync::mpsc::unbounded_channel();
        let thread = std::thread::spawn(move || {
            join(Core { index, count, main });
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    while let Some(job) = queue.recv().await {
                        tokio::spawn(job);
                    }
                });
        });
        Self {
            jobs: Some(jobs),
            thread: Some(thread),
        }
    }

    /// Run `work` on this core from now on; the result is its answer.
    pub(crate) fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> impl Future<Output = T> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        let job = async move { drop(answer.send(work.await)) };
        self.jobs.as_ref().unwrap().send(Box::pin(job)).unwrap();
        async { answered.await.expect("the work ran to its end") }
    }

    /// End the core's runtime and thread, cutting off what still runs there.
    pub(crate) async fn end(mut self) {
        drop(self.jobs.take());
        let thread = self.thread.take().unwrap();
        tokio::task::spawn_blocking(|| thread.join().unwrap())
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `on_core` saw: the runtime ids of the core, of a spawn and of `on_main`.
    fn on_core(main: Handle) -> [tokio::runtime::Id; 3] {
        std::thread::spawn(move || {
            join(Core {
                index: 1,
                count: 2,
                main,
            });
            let own = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            own.block_on(async {
                let here = Handle::current().id();
                let spawned = spawn_on_main(async { Handle::current().id() })
                    .await
                    .unwrap();
                let wrapped = on_main(async {
                    tokio::task::yield_now().await;
                    Handle::current().id()
                })
                .await;
                assert_eq!(Handle::current().id(), here, "left the main runtime again");
                [here, spawned, wrapped]
            })
        })
        .join()
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_core_reaches_the_main_runtime() {
        let main = Handle::current();
        let id = main.id();
        let [own, spawned, wrapped] = tokio::task::spawn_blocking(move || on_core(main))
            .await
            .unwrap();
        assert_ne!(own, id);
        assert_eq!([spawned, wrapped], [id, id]);
    }

    #[tokio::test]
    async fn off_a_core_everything_stays_here() {
        let id = Handle::current().id();
        assert!(current().is_none());
        assert_eq!(main_handle().unwrap().id(), id);
        assert_eq!(on_main(async { Handle::current().id() }).await, id);
        assert_eq!(
            spawn_on_main(async { Handle::current().id() })
                .await
                .unwrap(),
            id
        );
    }
}
