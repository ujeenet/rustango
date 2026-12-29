//! The per-core serve mode: one single-threaded runtime per worker of the
//! main runtime, all accepting from the same port.

use std::io;
use std::sync::mpsc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::runtime::{Handle, Runtime};
use tokio::sync::{oneshot, watch};

use crate::serve_core::{self, Core};

/// Which threads run the server's handlers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ServeRuntime {
    /// The runtime the server was started on.
    #[default]
    Shared,
    /// One runtime per core.
    PerCore,
}

impl ServeRuntime {
    const VAR: &'static str = "RUSTANGO_SERVE_RUNTIME";

    /// The mode `RUSTANGO_SERVE_RUNTIME` names; `shared` when unset or empty.
    /// Call it before anything a typo must not start, such as migrations.
    pub(crate) fn from_env() -> io::Result<Self> {
        let value = std::env::var_os(Self::VAR).unwrap_or_default();
        Self::parse(&value.to_string_lossy())
    }

    fn parse(value: &str) -> io::Result<Self> {
        match value.trim() {
            "" | "shared" => Ok(Self::Shared),
            // Cores share one listening socket. On Windows a core that loses the
            // race for a client can hang in `accept`.
            "per-core" if cfg!(windows) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "{}=per-core does not run on Windows: use \"shared\"",
                    Self::VAR
                ),
            )),
            "per-core" => Ok(Self::PerCore),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}={other:?}: give \"shared\" or \"per-core\"", Self::VAR),
            )),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::PerCore => "per-core",
        }
    }
}

/// How long an ending core waits for its blocking threads.
const CORE_STOP: Duration = Duration::from_secs(1);

/// The running core threads. Dropping it ends them without waiting, so an
/// aborted server leaves none behind.
pub(super) struct Cores {
    handles: Vec<Handle>,
    /// The threads run until this is dropped.
    end: Option<watch::Sender<()>>,
    /// Disconnects once every thread has ended.
    ended: mpsc::Receiver<()>,
}

impl Cores {
    /// Start `count` cores for the current runtime. Each thread builds and
    /// drops its own runtime: neither may happen inside async code.
    pub(super) async fn start(count: usize) -> io::Result<Self> {
        let (end, on_end) = watch::channel(());
        let (alive, ended) = mpsc::channel();
        let mut cores = Self {
            handles: Vec::with_capacity(count),
            end: Some(end),
            ended,
        };
        let mut starting = Vec::with_capacity(count);
        for index in 0..count {
            let core = Core {
                index,
                count,
                main: Handle::current(),
            };
            let (built, on_built) = oneshot::channel();
            let (mut on_end, alive) = (on_end.clone(), alive.clone());
            std::thread::Builder::new()
                .name(format!("rustango-core-{index}"))
                .stack_size(serve_core::stack_size())
                .spawn(move || {
                    let _alive = alive;
                    let runtime = match build(&core) {
                        Ok(runtime) => runtime,
                        Err(e) => return drop(built.send(Err(e))),
                    };
                    serve_core::join(core);
                    let _ = built.send(Ok(runtime.handle().clone()));
                    let _ = runtime.block_on(on_end.changed());
                    runtime.shutdown_timeout(CORE_STOP);
                })?;
            starting.push(on_built);
        }
        for on_built in starting {
            let handle = on_built.await.map_err(io::Error::other)??;
            cores.handles.push(handle);
        }
        Ok(cores)
    }

    /// `listener` once per core. They are one socket, so a taken port still
    /// fails to bind and any free core takes the next client.
    pub(super) fn share(&self, listener: TcpListener) -> io::Result<Vec<(Handle, TcpListener)>> {
        let listener = listener.into_std()?;
        self.handles
            .iter()
            .map(|core| {
                let copy = listener.try_clone()?;
                let _on_core = core.enter();
                Ok((core.clone(), TcpListener::from_std(copy)?))
            })
            .collect()
    }

    /// Keep the cores until the main runtime ends, as it keeps its own tasks:
    /// jobs and shutdown hooks may still use what a handler opened on a core.
    pub(super) fn keep_until_main_ends(self) {
        let kept = Kept(self);
        tokio::spawn(async move {
            let _kept = kept;
            std::future::pending::<()>().await;
        });
    }
}

/// Cores that end with the main runtime, which waits for them for a while.
struct Kept(Cores);

impl Drop for Kept {
    fn drop(&mut self) {
        self.0.end = None;
        let _ = self.0.ended.recv_timeout(CORE_STOP * 2);
    }
}

/// The runtime of `core`; its blocking threads belong to the core too.
fn build(core: &Core) -> io::Result<Runtime> {
    /// Tokio's own limit, which the cores split.
    const BLOCKING_THREADS: usize = 512;
    let on_blocking = core.clone();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_name(format!("rustango-core-{}-blocking", core.index))
        .thread_stack_size(serve_core::stack_size())
        .max_blocking_threads((BLOCKING_THREADS / core.count).max(16))
        .on_thread_start(move || serve_core::join(on_blocking.clone()))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_runtime_is_refused() {
        for (value, want) in [
            ("", ServeRuntime::Shared),
            ("shared", ServeRuntime::Shared),
            #[cfg(not(windows))]
            (" per-core ", ServeRuntime::PerCore),
        ] {
            assert_eq!(ServeRuntime::parse(value).unwrap(), want, "{value:?}");
            if !value.is_empty() {
                assert_eq!(want.as_str(), value.trim());
            }
        }
        #[cfg(windows)]
        {
            let refused = ServeRuntime::parse("per-core").unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::Unsupported);
        }
        for value in ["percore", "Per-Core", "1"] {
            let msg = ServeRuntime::parse(value).unwrap_err().to_string();
            assert!(msg.contains("RUSTANGO_SERVE_RUNTIME"), "{msg}");
            assert!(msg.contains("\"shared\" or \"per-core\""), "{msg}");
        }
    }
}
