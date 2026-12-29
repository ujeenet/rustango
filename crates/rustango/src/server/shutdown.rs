//! Graceful-shutdown signal handling. Every serve path uses this
//! one function, so they cannot disagree.
//!
//! ## Why `ctrl_c()` alone is not enough
//!
//! On Unix `tokio::signal::ctrl_c()` waits for SIGINT only. But
//! Kubernetes, `docker stop` and systemd all send SIGTERM, which
//! kills the process by default. A server waiting on `ctrl_c()`
//! therefore drains on a laptop and dies mid-request in
//! production, with exit code 0 and nothing in the log.

#[cfg(feature = "_axum")]
mod conn_service;
#[cfg(feature = "_axum")]
mod cores;
#[cfg(any(feature = "_axum", feature = "config"))]
pub(crate) mod options;

#[cfg(feature = "_axum")]
use options::ConnLimits;
#[cfg(feature = "_axum")]
pub(crate) use options::ServeOptions;
#[cfg(feature = "_axum")]
pub(crate) use options::ServeRuntime;

/// Waits until the process is asked to stop, by Ctrl-C (SIGINT) or
/// SIGTERM; on Windows by Ctrl-C, Ctrl-Break, a closed console or a
/// logoff / shutdown.
///
/// Pass it to `axum::serve(..).with_graceful_shutdown(..)`. The
/// server then stops accepting connections and lets the requests
/// already running finish.
pub async fn shutdown_signal() {
    stop_requested().await;
}

/// [`shutdown_signal`] with its handlers installed now, before the first
/// poll: a signal right after cannot kill the process unhandled.
pub(crate) fn stop_requested() -> impl std::future::Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        let (term, int) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        );
        async move {
            // If we cannot install the handler, fall back to Ctrl-C.
            // Hanging forever would be worse.
            let (mut term, mut int) = match (term, int) {
                (Ok(t), Ok(i)) => (t, i),
                (Err(e), _) | (_, Err(e)) => {
                    tracing::warn!(
                        target: "rustango::shutdown",
                        error = %e,
                        "could not install a SIGTERM handler; Ctrl-C only",
                    );
                    let _ = tokio::signal::ctrl_c().await;
                    tracing::info!(target: "rustango::shutdown", signal = "SIGINT", "shutting down");
                    return;
                }
            };
            let signal_name = tokio::select! {
                _ = int.recv() => "SIGINT",
                _ = term.recv() => "SIGTERM",
            };
            tracing::info!(target: "rustango::shutdown", signal = signal_name, "shutting down");
        }
    }

    #[cfg(windows)]
    {
        let listened = WindowsStop::listen();
        async move {
            let signal_name = match listened {
                Ok(mut stop) => stop.recv().await,
                Err(e) => {
                    tracing::warn!(
                        target: "rustango::shutdown",
                        error = %e,
                        "could not install the console handlers; Ctrl-C only",
                    );
                    let _ = tokio::signal::ctrl_c().await;
                    "CTRL_C"
                }
            };
            tracing::info!(target: "rustango::shutdown", signal = signal_name, "shutting down");
        }
    }

    #[cfg(not(any(unix, windows)))]
    async {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!(target: "rustango::shutdown", signal = "SIGINT", "shutting down");
    }
}

/// A flag [`shutdown_signal`] sets: a migrate run reading it stops after
/// the unit in flight (6.11). Dropping it stops listening.
pub(crate) struct StopOnSignal {
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl StopOnSignal {
    pub(crate) fn listen() -> Self {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let set = flag.clone();
        let stopped = stop_requested();
        let task = tokio::spawn(async move {
            stopped.await;
            set.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        Self { flag, task }
    }

    pub(crate) fn flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.flag.clone()
    }
}

impl Drop for StopOnSignal {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The Windows console events that ask a process to stop, installed at once
/// so one arriving before [`Self::recv`] is not lost.
#[cfg(windows)]
pub(crate) struct WindowsStop {
    c: tokio::signal::windows::CtrlC,
    brk: tokio::signal::windows::CtrlBreak,
    close: tokio::signal::windows::CtrlClose,
    shutdown: tokio::signal::windows::CtrlShutdown,
}

#[cfg(windows)]
impl WindowsStop {
    pub(crate) fn listen() -> std::io::Result<Self> {
        use tokio::signal::windows as w;
        Ok(Self {
            c: w::ctrl_c()?,
            brk: w::ctrl_break()?,
            close: w::ctrl_close()?,
            shutdown: w::ctrl_shutdown()?,
        })
    }

    /// The first event's name.
    pub(crate) async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.c.recv() => "CTRL_C",
            _ = self.brk.recv() => "CTRL_BREAK",
            _ = self.close.recv() => "CTRL_CLOSE",
            _ = self.shutdown.recv() => "CTRL_SHUTDOWN",
        }
    }
}

/// How long open connections get after the stop signal, when
/// `server.shutdown_timeout_secs` is unset.
pub const DEFAULT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// The signal a graceful server stops accepting on.
pub type StopSignal = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// The serve loop's stop signal, as a handler extractor. A WebSocket or
/// SSE stream never ends on its own, so it watches this to end at shutdown.
/// While a clone lives, the drain waits for it (up to its deadline).
/// Outside [`serve_until_drained`] it never fires.
#[cfg(feature = "_axum")]
#[derive(Clone, Debug, Default)]
pub struct Shutdown(Option<std::sync::Arc<ConnHold>>);

/// One per connection, so a request's copy costs one reference count.
#[cfg(feature = "_axum")]
#[derive(Debug)]
struct ConnHold {
    stop: tokio::sync::watch::Receiver<()>,
    /// Counts in the drain, like the connection that carried the request.
    _open: Option<tokio::sync::watch::Receiver<()>>,
    /// The connection's cap slot: an upgraded socket outlives the connection
    /// future, so it keeps the slot while it holds this.
    _slot: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
}

#[cfg(feature = "_axum")]
impl Shutdown {
    fn new(
        stop: tokio::sync::watch::Receiver<()>,
        open: tokio::sync::watch::Receiver<()>,
        slot: std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
    ) -> Self {
        Self(Some(std::sync::Arc::new(ConnHold {
            stop,
            _open: Some(open),
            _slot: Some(slot),
        })))
    }

    /// A signal fired by `stop`, outside any server.
    #[cfg(all(test, feature = "mcp", feature = "sqlite", feature = "testkit"))]
    pub(crate) fn on(stop: tokio::sync::watch::Receiver<()>) -> Self {
        Self(Some(std::sync::Arc::new(ConnHold {
            stop,
            _open: None,
            _slot: None,
        })))
    }

    /// The one in `extensions`, else one that never fires.
    #[must_use]
    pub fn from_extensions(extensions: &axum::http::Extensions) -> Self {
        extensions.get::<Self>().cloned().unwrap_or_default()
    }

    /// Resolves once the server stops accepting connections.
    pub async fn stopped(&self) {
        match &self.0 {
            // A fresh clone has not seen the stop value, so a late call fires at once.
            Some(conn) => {
                let _ = conn.stop.clone().changed().await;
            }
            None => std::future::pending().await,
        }
    }

    /// [`Self::stopped`] for a task that wakes often: it takes the lock all
    /// connections share once, not on every wake.
    async fn stopping(&self) {
        use std::future::Future as _;

        let Some(conn) = &self.0 else {
            return std::future::pending().await;
        };
        let mut stop = conn.stop.clone();
        let changed = stop.changed();
        tokio::pin!(changed);
        let mut registered: Option<std::task::Waker> = None;
        std::future::poll_fn(|cx| {
            let known = registered
                .as_ref()
                .is_some_and(|waker| waker.will_wake(cx.waker()));
            if known && matches!(conn.stop.has_changed(), Ok(false)) {
                return std::task::Poll::Pending;
            }
            // Out of budget, `changed` only yields and keeps no waker.
            registered = tokio::task::coop::has_budget_remaining().then(|| cx.waker().clone());
            changed.as_mut().poll(cx).map(|_| ())
        })
        .await;
    }

    /// `stream`, ended at shutdown: wrap an SSE body in it.
    pub fn cut<S: futures_util::Stream>(
        &self,
        stream: S,
    ) -> impl futures_util::Stream<Item = S::Item> {
        let this = self.clone();
        futures_util::StreamExt::take_until(stream, async move { this.stopped().await })
    }
}

#[cfg(feature = "_axum")]
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Shutdown {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self::from_extensions(&parts.extensions))
    }
}

/// Where the address being bound came from, so a failure names the knob
/// that changes it.
#[cfg_attr(
    not(all(feature = "manage", any(feature = "runserver", feature = "tenancy"))),
    allow(dead_code)
)]
#[cfg(feature = "_axum")]
#[derive(Debug, Clone, Copy)]
pub(crate) enum AddrFrom {
    /// `run-server`: the `--bind` flag, `RUSTANGO_BIND` or `[server] bind`.
    RunServer,
    /// The address passed to `serve(addr)` in code.
    Code,
    /// `run-workers`: `--probe-addr`, `RUSTANGO_PROBE_ADDR` or `[workers] probe_addr`.
    Probes,
}

/// A failed bind, worded for the operator: which address, why, and how to
/// pick another. `Debug` prints the same text so a `main` returning it
/// shows no struct dump.
#[cfg(feature = "_axum")]
pub struct BindError {
    pub(super) addr: String,
    pub(super) from: AddrFrom,
    pub(super) source: std::io::Error,
}

#[cfg(feature = "_axum")]
impl BindError {
    /// The underlying failure, e.g. `AddrInUse`.
    #[must_use]
    pub fn kind(&self) -> std::io::ErrorKind {
        self.source.kind()
    }
}

#[cfg(feature = "_axum")]
impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let addr = &self.addr;
        match self.source.kind() {
            std::io::ErrorKind::AddrInUse => write!(
                f,
                "{addr} is already in use by another program.\n\
                 Stop that program, or pick another address"
            )?,
            std::io::ErrorKind::PermissionDenied => write!(
                f,
                "not allowed to listen on {addr} (low ports need privileges).\n\
                 Pick a port of 1024 or above"
            )?,
            _ => write!(
                f,
                "cannot listen on {addr}: {}.\nPick a valid host:port",
                self.source
            )?,
        }
        match self.from {
            AddrFrom::RunServer => write!(
                f,
                ", e.g.:\n    run-server --bind 127.0.0.1:8081\n    \
                 RUSTANGO_BIND=127.0.0.1:8081 (PowerShell: $env:RUSTANGO_BIND = \"127.0.0.1:8081\")\n    \
                 or set [server] bind in config/<env>_settings.toml"
            ),
            AddrFrom::Code => write!(f, " for serve(), e.g. serve(\"127.0.0.1:8081\")"),
            AddrFrom::Probes => write!(
                f,
                ", e.g.:\n    run-workers --probe-addr 0.0.0.0:8081\n    \
                 RUSTANGO_PROBE_ADDR=0.0.0.0:8081\n    \
                 or set [workers] probe_addr in config/<env>_settings.toml"
            ),
        }
    }
}

#[cfg(feature = "_axum")]
impl std::fmt::Debug for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

#[cfg(feature = "_axum")]
impl std::error::Error for BindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// A router with its routes built: a bare `Router<()>` called as a service
/// rebuilds each handler and its layers per request, so a layer's state
/// (a concurrency limit) would not be shared. Call routers through this.
#[cfg(feature = "_axum")]
#[derive(Clone)]
pub(crate) struct BuiltRouter(axum::Router);

#[cfg(feature = "_axum")]
impl BuiltRouter {
    pub(crate) fn new(app: axum::Router) -> Self {
        Self(app.with_state(()))
    }
}

#[cfg(feature = "_axum")]
impl<B> tower::Service<axum::http::Request<B>> for BuiltRouter
where
    B: http_body::Body<Data = axum::body::Bytes> + Send + 'static,
    B::Error: Into<axum::BoxError>,
{
    type Response = axum::response::Response;
    type Error = std::convert::Infallible;
    type Future = axum::routing::future::RouteFuture<std::convert::Infallible>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        tower::Service::<axum::http::Request<B>>::poll_ready(&mut self.0, cx)
    }

    fn call(&mut self, req: axum::http::Request<B>) -> Self::Future {
        tower::Service::call(&mut self.0, req)
    }
}

/// Serve `app` until [`shutdown_signal`], then give open connections
/// `drain` to finish. SSE and long-poll never finish on their own, so
/// without a deadline SIGTERM waited for SIGKILL. This is the
/// crate's only `axum::serve`, so no serve path can skip the drain.
///
/// ```ignore
/// serve_until_drained(listener, app, drain).await?;
/// ```
///
/// # Errors
/// What the server returns, and an unknown `RUSTANGO_SERVE_RUNTIME`.
#[cfg(feature = "_axum")]
pub async fn serve_until_drained(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    drain: std::time::Duration,
) -> std::io::Result<()> {
    let options = ServeOptions::from_env()?;
    serve_app(options, listener, BuiltRouter::new(app), drain).await
}

/// What the serve loop can serve: a router, or one with typed layers around
/// it, which saves the boxed copy `Router::layer` makes per request. Pass a
/// router as [`BuiltRouter`]: a bare one fits too, but rebuilds its routes.
#[cfg(feature = "_axum")]
pub(crate) trait App:
    tower::Service<
        axum::http::Request<axum::body::Body>,
        Response = axum::response::Response,
        Error = std::convert::Infallible,
        Future: Send,
    > + Clone
    + Send
    + Sync
    + 'static
{
}

#[cfg(feature = "_axum")]
impl<S> App for S where
    S: tower::Service<
            axum::http::Request<axum::body::Body>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
            Future: Send,
        > + Clone
        + Send
        + Sync
        + 'static
{
}

/// [`serve_until_drained`] for any [`App`], with the `options` the caller
/// read before it bound or migrated.
#[cfg(feature = "_axum")]
pub(crate) async fn serve_app(
    options: ServeOptions,
    listener: tokio::net::TcpListener,
    app: impl App,
    drain: std::time::Duration,
) -> std::io::Result<()> {
    tracing::info!(
        target: "rustango::server",
        cores = main_workers(),
        "serving on the {} runtime",
        options.runtime.as_str()
    );
    serve_with(Box::pin(shutdown_signal()), options, listener, app, drain).await
}

/// Serve `app` until the task is aborted, through a drain too: a worker's
/// probes answer while its last jobs finish.
#[cfg(feature = "manage")]
pub(crate) async fn serve_probes(
    listener: tokio::net::TcpListener,
    app: impl App,
) -> std::io::Result<()> {
    serve_with(
        Box::pin(std::future::pending()),
        ServeOptions::probes(),
        listener,
        app,
        std::time::Duration::ZERO,
    )
    .await
}

/// HTTP/1, plus h2c with the `http2` feature. hyper's header timeout
/// also runs while idle, so it carries the keep-alive limit.
#[cfg(feature = "_axum")]
fn conn_builder(
    limits: ConnLimits,
    clock: std::sync::Arc<ConnClock>,
) -> hyper_util::server::conn::auto::Builder<hyper_util::rt::TokioExecutor> {
    let mut builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    builder
        .http1()
        .timer(ConnTimer(clock))
        .header_read_timeout(limits.keep_alive);
    // Pings find a dead HTTP/2 peer; the timer makes them run.
    #[cfg(feature = "http2")]
    builder
        .http2()
        .enable_connect_protocol()
        .timer(hyper_util::rt::TokioTimer::new())
        .keep_alive_interval(Some(std::time::Duration::from_secs(20)))
        .keep_alive_timeout(std::time::Duration::from_secs(20));
    builder
}

/// What one connection waits for. hyper starts a header timeout for every
/// request; a tokio timer each time takes the runtime's timer lock twice per
/// request. Here a request only writes its deadline, and the connection's
/// one timer looks at it when it fires.
#[cfg(feature = "_axum")]
#[derive(Debug)]
struct ConnClock {
    opened: tokio::time::Instant,
    /// hyper's deadline in microseconds after `opened`; [`Self::NONE`] while
    /// no head is awaited.
    head_due: std::sync::atomic::AtomicU64,
    /// `head_due` passed, seen by the connection's timer.
    overdue: std::sync::atomic::AtomicBool,
    /// The first request head arrived.
    served: std::sync::atomic::AtomicBool,
}

#[cfg(feature = "_axum")]
impl ConnClock {
    const NONE: u64 = u64::MAX;

    fn new() -> Self {
        Self {
            opened: tokio::time::Instant::now(),
            head_due: std::sync::atomic::AtomicU64::new(Self::NONE),
            overdue: std::sync::atomic::AtomicBool::new(false),
            served: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// `at`, rounded up so the timer never fires before the deadline.
    fn micros(&self, at: tokio::time::Instant) -> u64 {
        let nanos = at.saturating_duration_since(self.opened).as_nanos();
        u64::try_from(nanos.div_ceil(1_000)).unwrap_or(Self::NONE - 1)
    }

    /// hyper waits for a request head until `deadline`.
    fn await_head(&self, deadline: tokio::time::Instant) {
        use std::sync::atomic::Ordering::Relaxed;
        self.overdue.store(false, Relaxed);
        self.head_due.store(self.micros(deadline), Relaxed);
    }

    fn mark_served(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.served.load(Relaxed) {
            self.served.store(true, Relaxed);
        }
    }

    /// When to look again. A head awaited from now on is due no earlier than
    /// `keep_alive` from now, so looking then is never late. `None`: the
    /// first head did not come in time.
    fn next_look(&self, limits: ConnLimits) -> Option<tokio::time::Instant> {
        use std::sync::atomic::Ordering::Relaxed;
        let now = tokio::time::Instant::now();
        let mut next = match self.head_due.load(Relaxed) {
            Self::NONE => now + limits.keep_alive,
            due => match self.opened + std::time::Duration::from_micros(due) {
                due if due > now => due,
                // The poll that follows ends the connection. A blocked write
                // can put that off, so do not spin.
                _ => {
                    self.overdue.store(true, Relaxed);
                    now + std::time::Duration::from_secs(1)
                }
            },
        };
        if !self.served.load(Relaxed) {
            let first = self.opened + limits.first_head;
            if first <= now {
                return None;
            }
            next = next.min(first);
        }
        Some(next)
    }
}

/// hyper's timer for one connection, over its [`ConnClock`].
#[cfg(feature = "_axum")]
#[derive(Debug)]
struct ConnTimer(std::sync::Arc<ConnClock>);

#[cfg(feature = "_axum")]
impl hyper::rt::Timer for ConnTimer {
    fn sleep(&self, duration: std::time::Duration) -> std::pin::Pin<Box<dyn hyper::rt::Sleep>> {
        self.sleep_until(self.now() + duration)
    }

    fn sleep_until(
        &self,
        deadline: std::time::Instant,
    ) -> std::pin::Pin<Box<dyn hyper::rt::Sleep>> {
        self.0.await_head(deadline.into());
        Box::pin(HeadDue(self.0.clone()))
    }

    /// In place: the default builds the new sleep first, and dropping the old
    /// one would then clear the new deadline.
    fn reset(
        &self,
        _sleep: &mut std::pin::Pin<Box<dyn hyper::rt::Sleep>>,
        deadline: std::time::Instant,
    ) {
        self.0.await_head(deadline.into());
    }

    fn now(&self) -> std::time::Instant {
        tokio::time::Instant::now().into()
    }
}

/// Ready once the deadline passed. It wakes nobody: the connection's own
/// timer polls the connection again.
#[cfg(feature = "_axum")]
#[derive(Debug)]
struct HeadDue(std::sync::Arc<ConnClock>);

#[cfg(feature = "_axum")]
impl std::future::Future for HeadDue {
    type Output = ();

    fn poll(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0.overdue.load(std::sync::atomic::Ordering::Relaxed) {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }
}

#[cfg(feature = "_axum")]
impl hyper::rt::Sleep for HeadDue {}

#[cfg(feature = "_axum")]
impl Drop for HeadDue {
    fn drop(&mut self) {
        self.0
            .head_due
            .store(ConnClock::NONE, std::sync::atomic::Ordering::Relaxed);
    }
}

/// How many tasks accept connections: one per four worker threads, at most
/// 16. One task cannot keep up on a large machine when clients reconnect often.
/// They share one listener, so a taken port still fails to bind.
#[cfg(feature = "_axum")]
fn acceptors(workers: usize) -> usize {
    (workers / 4).clamp(1, 16)
}

/// The worker threads of the runtime the server starts on.
#[cfg(feature = "_axum")]
fn main_workers() -> usize {
    tokio::runtime::Handle::current().metrics().num_workers()
}

/// `axum::serve` gives hyper no timer, which turns its header timeout
/// off; a slow client then held a connection forever.
#[cfg(feature = "_axum")]
async fn serve_with(
    signal: StopSignal,
    ServeOptions { runtime, limits }: ServeOptions,
    listener: tokio::net::TcpListener,
    app: impl App,
    drain: std::time::Duration,
) -> std::io::Result<()> {
    let own_core = runtime == ServeRuntime::PerCore;
    let cores = if own_core {
        Some(cores::Cores::start(main_workers()).await?)
    } else {
        None
    };
    // Where each accept loop runs, and what it accepts from.
    let loops: Vec<_> = match &cores {
        None => {
            let main = tokio::runtime::Handle::current();
            let listener = std::sync::Arc::new(listener);
            vec![(main, listener); acceptors(main_workers())]
        }
        Some(cores) => cores
            .share(listener)?
            .into_iter()
            .map(|(core, listener)| (core, std::sync::Arc::new(listener)))
            .collect(),
    };
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(());
    // Each connection holds a receiver; all dropped means all closed.
    let (open_tx, open_rx) = tokio::sync::watch::channel(());
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(
        limits
            .max_connections
            .clamp(1, tokio::sync::Semaphore::MAX_PERMITS),
    ));
    // All loops are built before the first one serves.
    let loops: Vec<_> = loops
        .into_iter()
        .map(|(on, listener)| {
            let accept = Acceptor {
                listener,
                app: app.clone(),
                slots: slots.clone(),
                stop: stop_rx.clone(),
                open: open_rx.clone(),
                limits,
                own_core,
            };
            (on, accept)
        })
        .collect();
    drop((app, stop_rx, open_rx));
    let mut accepting = tokio::task::JoinSet::new();
    for (on, accept) in loops {
        accepting.spawn_on(accept.run(), &on);
    }
    let died = tokio::select! {
        () = signal => None,
        ended = accepting.join_next(), if own_core => Some(match ended {
            Some(Err(e)) => format!("a serve core stopped early: {e}"),
            _ => "a serve core stopped early".to_owned(),
        }),
    };
    if let Some(why) = &died {
        tracing::error!(target: "rustango::shutdown", "{why}; stopping the server");
    }
    let _ = stop_tx.send(());
    let stopped = tokio::time::Instant::now();
    // The listener closes with its last acceptor. A core stuck in a handler
    // cannot end its own, so this wait has a limit too.
    let loops_end = drain.max(std::time::Duration::from_secs(1));
    let _ = tokio::time::timeout(loops_end, async {
        while accepting.join_next().await.is_some() {}
    })
    .await;
    tokio::select! {
        () = open_tx.closed() => {}
        () = tokio::time::sleep(drain.saturating_sub(stopped.elapsed())) => {
            tracing::warn!(
                target: "rustango::shutdown",
                drain_secs = drain.as_secs(),
                "drain deadline passed; closing the connections still open",
            );
        }
    }
    // The permits of the streams that just closed.
    #[cfg(feature = "cache")]
    ReleaseRegistry::process().drain(RELEASE_WAIT).await;
    if let Some(cores) = cores {
        cores.keep_until_main_ends();
    }
    died.map_or(Ok(()), |why| Err(std::io::Error::other(why)))
}

/// One accept loop of the server; all share the cap.
#[cfg(feature = "_axum")]
struct Acceptor<A> {
    listener: std::sync::Arc<tokio::net::TcpListener>,
    app: A,
    slots: std::sync::Arc<tokio::sync::Semaphore>,
    stop: tokio::sync::watch::Receiver<()>,
    open: tokio::sync::watch::Receiver<()>,
    limits: ConnLimits,
    /// The loop shares its thread with the handlers of its connections.
    own_core: bool,
}

#[cfg(feature = "_axum")]
impl<A: App> Acceptor<A> {
    async fn run(self) {
        let mut stop = self.stop.clone();
        let stopped = stop.changed();
        tokio::pin!(stopped);
        loop {
            let (slot, io, addr) = tokio::select! {
                conn = self.accept() => conn,
                _ = &mut stopped => break,
            };
            let shutdown = Shutdown::new(
                self.stop.clone(),
                self.open.clone(),
                std::sync::Arc::new(slot),
            );
            tokio::spawn(serve_conn(
                self.app.clone(),
                io,
                addr,
                shutdown,
                self.limits,
            ));
        }
    }

    /// The next connection and its slot. A client that left is skipped; out
    /// of file descriptors, it waits a second.
    async fn accept(
        &self,
    ) -> (
        tokio::sync::OwnedSemaphorePermit,
        tokio::net::TcpStream,
        std::net::SocketAddr,
    ) {
        use std::io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset};
        loop {
            // At the cap, stop accepting: the kernel backlog queues the rest.
            let Ok(slot) = self.slots.clone().acquire_owned().await else {
                return std::future::pending().await;
            };
            match self.accept_with(slot).await {
                Some((slot, Ok((io, addr)))) => return (slot, io, addr),
                Some((_, Err(e)))
                    if matches!(
                        e.kind(),
                        ConnectionRefused | ConnectionAborted | ConnectionReset
                    ) => {}
                Some((_, Err(e))) => {
                    tracing::error!(target: "rustango::shutdown", error = %e, "accept failed");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                None => {}
            }
        }
    }

    /// Accept for `slot`. A core gives the slot back while no client waits:
    /// it may get stuck in a handler, and the others need every free slot.
    /// `None`: a client came, but the slots are taken by now.
    async fn accept_with(
        &self,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) -> Option<(
        tokio::sync::OwnedSemaphorePermit,
        std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>,
    )> {
        use std::future::Future as _;
        use std::task::Poll;

        let accept = self.listener.accept();
        tokio::pin!(accept);
        let mut kept = Some(slot);
        std::future::poll_fn(|cx| {
            let slot = kept
                .take()
                .or_else(|| self.slots.clone().try_acquire_owned().ok());
            let Some(slot) = slot else {
                return Poll::Ready(None);
            };
            match accept.as_mut().poll(cx) {
                Poll::Ready(conn) => Poll::Ready(Some((slot, conn))),
                Poll::Pending => {
                    kept = (!self.own_core).then_some(slot);
                    Poll::Pending
                }
            }
        })
        .await
    }
}

/// Serve one connection. `shutdown` holds its slot and its place in the
/// drain; an upgraded socket outlives this future and keeps its own copy.
#[cfg(feature = "_axum")]
async fn serve_conn(
    app: impl App,
    io: tokio::net::TcpStream,
    addr: std::net::SocketAddr,
    shutdown: Shutdown,
    limits: ConnLimits,
) {
    let clock = std::sync::Arc::new(ConnClock::new());
    let hold = shutdown.clone();
    let svc = conn_service::ConnService::new(app, addr, shutdown, clock.clone());
    let builder = conn_builder(limits, clock.clone());
    let conn = builder.serve_connection_with_upgrades(hyper_util::rt::TokioIo::new(io), svc);
    tokio::pin!(conn);
    let look = tokio::time::sleep(limits.first_head.min(limits.keep_alive));
    tokio::pin!(look);
    let stopping = hold.stopping();
    tokio::pin!(stopping);
    let mut stopped = false;
    loop {
        tokio::select! {
            biased;
            _ = conn.as_mut() => break,
            () = &mut stopping, if !stopped => {
                stopped = true;
                conn.as_mut().graceful_shutdown();
            }
            // An overdue head ends `conn` when the loop polls it again.
            () = &mut look => match clock.next_look(limits) {
                Some(at) => look.as_mut().reset(at),
                None => break,
            },
        }
    }
}

/// How long a stopping process waits for its last releases.
#[cfg(feature = "cache")]
#[cfg_attr(not(feature = "_axum"), allow(dead_code))]
pub(crate) const RELEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Lock and permit releases still running in the background. Cut off by the
/// exit, a permit stays taken until its TTL. One per scheduler, so two never
/// wait on each other's, and one for the rest of the process.
#[cfg(feature = "cache")]
#[derive(Clone, Default)]
pub(crate) struct ReleaseRegistry(
    std::sync::Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
);

#[cfg(feature = "cache")]
impl ReleaseRegistry {
    /// Releases of guards dropped outside a scheduler's job.
    pub(crate) fn process() -> &'static Self {
        static REST: std::sync::OnceLock<ReleaseRegistry> = std::sync::OnceLock::new();
        REST.get_or_init(Self::default)
    }

    pub(crate) fn push(&self, task: tokio::task::JoinHandle<()>) {
        let mut tasks = self.0.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|t| !t.is_finished());
        tasks.push(task);
    }

    /// Wait, up to `timeout`, for the registered releases to finish.
    #[cfg_attr(not(feature = "_axum"), allow(dead_code))]
    pub(crate) async fn drain(&self, timeout: std::time::Duration) {
        let tasks = std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()));
        let _ = tokio::time::timeout(timeout, async {
            for t in tasks {
                let _ = t.await;
            }
        })
        .await;
    }
}

/// A layer that counts how often it wraps a service, so a test can see
/// a router rebuilding its routes per request.
#[cfg(all(test, feature = "_axum"))]
#[derive(Clone, Default)]
pub(crate) struct CountBuilds(std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[cfg(all(test, feature = "_axum"))]
impl CountBuilds {
    pub(crate) fn count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(all(test, feature = "_axum"))]
impl<S> tower::Layer<S> for CountBuilds {
    type Service = S;
    fn layer(&self, inner: S) -> S {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        inner
    }
}

#[cfg(all(test, feature = "_axum"))]
mod tests {
    use super::*;
    #[cfg(any(feature = "runtime", target_os = "linux"))]
    use crate::server::bind_announced;

    /// Runs each body on both serve runtimes, `per_core` with four cores.
    macro_rules! on_both_runtimes {
        ($($(#[$cfg:meta])* $name:ident,)+) => {
            mod shared {
                $($(#[$cfg])* #[tokio::test]
                async fn $name() {
                    super::$name(super::ServeRuntime::Shared).await;
                })+
            }
            #[cfg(not(windows))]
            mod per_core {
                $($(#[$cfg])* #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
                async fn $name() {
                    super::$name(super::ServeRuntime::PerCore).await;
                })+
            }
        };
    }

    on_both_runtimes! {
        an_endless_request_does_not_outlive_the_drain_deadline,
        route_layers_are_built_once_not_per_request,
        requests_on_a_connection_do_not_copy_the_app,
        an_app_that_must_wait_is_still_served,
        connections_past_the_cap_wait_for_a_slot,
        #[cfg(feature = "websocket")]
        an_open_websocket_holds_a_connection_slot,
        the_handler_gets_the_peer_address,
        an_in_flight_request_finishes_after_the_stop_signal,
        an_sse_stream_ends_at_the_stop_signal,
        #[cfg(all(feature = "cache", feature = "tenancy"))]
        a_streams_permit_is_freed_before_the_server_returns,
        #[cfg(feature = "websocket")]
        a_websocket_gets_going_away_at_the_stop_signal,
        the_drain_waits_for_a_held_signal,
        shutdown_with_no_connections_is_immediate,
        #[cfg(feature = "http2")]
        h2c_prior_knowledge_is_served,
        #[cfg(feature = "http2")]
        an_http2_request_has_a_host_header,
        a_slow_header_is_cut_off,
        an_idle_keep_alive_connection_lives_to_its_own_limit,
        a_slow_second_header_is_cut_off,
        a_request_longer_than_every_limit_finishes,
    }

    /// A developer sees where the server listens, and the console URL with tenancy.
    #[cfg(feature = "runtime")]
    #[tokio::test]
    async fn binding_logs_the_address() {
        use tracing::instrument::WithSubscriber as _;
        for apex in [None, Some("shop.localhost")] {
            let out = crate::testkit::CaptureWriter::default();
            let sub = tracing_subscriber::fmt()
                .with_writer(out.clone())
                .with_ansi(false)
                .finish();
            let listener = bind_announced("127.0.0.1:0", apex, AddrFrom::Code)
                .with_subscriber(sub)
                .await
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            let logs = out.contents();
            assert!(logs.contains(" INFO "), "{logs}");
            assert!(logs.contains(&format!("http://127.0.0.1:{port}")), "{logs}");
            if let Some(apex) = apex {
                assert!(logs.contains(&format!("http://{apex}:{port}/")), "{logs}");
            }
        }
    }

    /// Clients that connect at once wait in line; none is turned away. Linux
    /// alone: macOS allows a line of 128.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn many_clients_may_wait_to_be_accepted() {
        let listener = bind_announced("127.0.0.1:0", None, AddrFrom::Code)
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let mut waiting = Vec::new();
        for n in 0..400 {
            // A client turned away tries again after a second.
            let client = tokio::time::timeout(
                std::time::Duration::from_millis(900),
                tokio::net::TcpStream::connect(addr),
            );
            waiting.push(
                client
                    .await
                    .unwrap_or_else(|_| panic!("client {n}"))
                    .unwrap(),
            );
        }
    }

    /// A taken port names the address and every way to change it.
    #[cfg(feature = "runtime")]
    #[tokio::test]
    async fn bind_in_use_says_how_to_pick_another() {
        let first = bind_announced("127.0.0.1:0", None, AddrFrom::Code)
            .await
            .unwrap();
        let addr = first.local_addr().unwrap().to_string();
        let err = bind_announced(&addr, None, AddrFrom::RunServer)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        let msg = err.to_string();
        for want in [
            format!("{addr} is already in use"),
            "--bind".into(),
            "RUSTANGO_BIND".into(),
            "$env:RUSTANGO_BIND".into(),
            "[server] bind".into(),
        ] {
            assert!(msg.contains(&want), "{want} missing: {msg}");
        }
        assert_eq!(format!("{err:?}"), msg);
        let bad = bind_announced("not-an-address", None, AddrFrom::RunServer)
            .await
            .unwrap_err();
        assert!(bad.to_string().contains("not-an-address"), "{bad}");
        assert!(bad.to_string().contains("valid host:port, e.g.:"), "{bad}");

        // An address from code: no CLI or config hints.
        let code = bind_announced(&addr, None, AddrFrom::Code)
            .await
            .unwrap_err()
            .to_string();
        assert!(code.contains("serve(\"127.0.0.1:8081\")"), "{code}");
        for cli in ["--bind", "RUSTANGO_BIND", "[server] bind"] {
            assert!(!code.contains(cli), "{cli} in: {code}");
        }
    }

    /// A low port says which ports work.
    #[test]
    fn denied_port_names_1024_or_above() {
        let err = BindError {
            addr: "0.0.0.0:80".into(),
            from: AddrFrom::Code,
            source: std::io::ErrorKind::PermissionDenied.into(),
        };
        let msg = err.to_string();
        assert!(msg.contains("port of 1024 or above for serve()"), "{msg}");
    }

    /// A request that never ends (long-poll, SSE) must not hold
    /// shutdown past the deadline.
    async fn an_endless_request_does_not_outlive_the_drain_deadline(runtime: ServeRuntime) {
        use tokio::io::AsyncWriteExt as _;
        let app = axum::Router::new().route(
            "/poll",
            axum::routing::get(|| async {
                std::future::pending::<()>().await;
                ""
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, on_stop) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_with(
            Box::pin(async move {
                let _ = on_stop.await;
            }),
            ServeOptions::on(runtime),
            listener,
            BuiltRouter::new(app),
            std::time::Duration::from_millis(200),
        ));

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /poll HTTP/1.1\r\nhost: x\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        stop.send(()).unwrap();
        let done = tokio::time::timeout(std::time::Duration::from_secs(3), server).await;
        assert!(
            done.is_ok(),
            "shutdown waited on the open request past its deadline"
        );
        drop(client);
    }

    /// Serve `/` with a 300 ms first-head and 1.5 s keep-alive limit; the stop sender keeps it up.
    async fn slow_client_server(
        runtime: ServeRuntime,
    ) -> (std::net::SocketAddr, tokio::sync::oneshot::Sender<()>) {
        capped_server(runtime, 10_000).await
    }

    /// [`slow_client_server`] with at most `max_connections` open.
    async fn capped_server(
        runtime: ServeRuntime,
        max_connections: usize,
    ) -> (std::net::SocketAddr, tokio::sync::oneshot::Sender<()>) {
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        serve_app(runtime, app, max_connections).await
    }

    /// Serve `app` like [`capped_server`].
    async fn serve_app(
        runtime: ServeRuntime,
        app: axum::Router,
        max_connections: usize,
    ) -> (std::net::SocketAddr, tokio::sync::oneshot::Sender<()>) {
        serve_any(runtime, BuiltRouter::new(app), max_connections).await
    }

    async fn serve_any(
        runtime: ServeRuntime,
        app: impl App,
        max_connections: usize,
    ) -> (std::net::SocketAddr, tokio::sync::oneshot::Sender<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, on_stop) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(serve_with(
            Box::pin(async move {
                let _ = on_stop.await;
            }),
            ServeOptions {
                runtime,
                limits: ConnLimits {
                    first_head: std::time::Duration::from_millis(300),
                    keep_alive: std::time::Duration::from_millis(1500),
                    max_connections,
                },
            },
            listener,
            app,
            std::time::Duration::from_millis(200),
        ));
        (addr, stop)
    }

    /// The served router builds its routes once, not again per request.
    async fn route_layers_are_built_once_not_per_request(runtime: ServeRuntime) {
        let built = CountBuilds::default();
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .layer(built.clone());
        let (addr, _stop) = serve_app(runtime, app, 10_000).await;
        assert!(get(addr, "/").await.starts_with("HTTP/1.1 200"));
        let once = built.count();
        for _ in 0..3 {
            assert!(get(addr, "/").await.starts_with("HTTP/1.1 200"));
        }
        assert_eq!(built.count(), once, "layers rebuilt per request");
    }

    /// Counts its copies; with `waits`, not ready the first time it is asked.
    struct Probe {
        copies: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        waits: bool,
        asked: bool,
        ready: bool,
    }

    impl Probe {
        fn new(copies: std::sync::Arc<std::sync::atomic::AtomicUsize>, waits: bool) -> Self {
            Self {
                copies,
                waits,
                asked: false,
                ready: false,
            }
        }
    }

    impl Clone for Probe {
        fn clone(&self) -> Self {
            self.copies
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Self::new(self.copies.clone(), self.waits)
        }
    }

    impl tower::Service<axum::http::Request<axum::body::Body>> for Probe {
        type Response = axum::response::Response;
        type Error = std::convert::Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(
            &mut self,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            if self.waits && !std::mem::replace(&mut self.asked, true) {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            self.ready = true;
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: axum::http::Request<axum::body::Body>) -> Self::Future {
            assert!(self.ready, "called before it was ready");
            std::future::ready(Ok(axum::response::Response::new("ok".into())))
        }
    }

    /// A connection keeps one copy of the app: a copy per request writes to
    /// counters all cores share.
    async fn requests_on_a_connection_do_not_copy_the_app(runtime: ServeRuntime) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let copies = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = Probe::new(copies.clone(), false);
        let (addr, _stop) = serve_any(runtime, app, 10_000).await;
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 256];
        let mut after_first = None;
        for _ in 0..3 {
            client
                .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n")
                .await
                .unwrap();
            assert!(client.read(&mut buf).await.unwrap() > 0);
            let now = copies.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(*after_first.get_or_insert(now), now, "copied per request");
        }
    }

    /// An app that is not ready at once still answers.
    async fn an_app_that_must_wait_is_still_served(runtime: ServeRuntime) {
        let app = Probe::new(std::sync::Arc::default(), true);
        let (addr, _stop) = serve_any(runtime, app, 10_000).await;
        let resp = tokio::time::timeout(std::time::Duration::from_secs(3), get(addr, "/")).await;
        assert!(resp.unwrap().starts_with("HTTP/1.1 200"));
    }

    /// A task that spent its budget before the first look still sees the stop.
    #[tokio::test]
    async fn a_yielding_task_still_registers_for_the_stop() {
        use std::future::Future as _;
        let (stop, on_stop) = tokio::sync::watch::channel(());
        let shutdown = Shutdown(Some(std::sync::Arc::new(ConnHold {
            stop: on_stop,
            _open: None,
            _slot: None,
        })));
        let task = tokio::spawn(async move {
            let stopping = shutdown.stopping();
            tokio::pin!(stopping);
            let mut first = true;
            std::future::poll_fn(|cx| {
                let spend = std::mem::take(&mut first);
                while spend
                    && std::pin::pin!(tokio::task::coop::consume_budget())
                        .poll(cx)
                        .is_ready()
                {}
                stopping.as_mut().poll(cx)
            })
            .await;
        });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        stop.send(()).unwrap();
        let done = tokio::time::timeout(std::time::Duration::from_secs(3), task).await;
        assert!(done.is_ok(), "the stop never woke the task");
    }

    /// Past `max_connections` a new connection waits until one closes; under it, none waits.
    async fn connections_past_the_cap_wait_for_a_slot(runtime: ServeRuntime) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        for (cap, waits) in [(1, true), (2, false)] {
            let (addr, _stop) = capped_server(runtime, cap).await;
            let mut first = tokio::net::TcpStream::connect(addr).await.unwrap();
            first
                .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n")
                .await
                .unwrap();
            let mut buf = [0u8; 256];
            assert!(first.read(&mut buf).await.unwrap() > 0, "first served");
            let mut second = tokio::spawn(get(addr, "/"));
            let early =
                tokio::time::timeout(std::time::Duration::from_millis(300), &mut second).await;
            assert_eq!(early.is_err(), waits, "cap {cap}");
            drop(first);
            if waits {
                let resp = tokio::time::timeout(std::time::Duration::from_secs(3), second)
                    .await
                    .expect("served once a slot frees")
                    .unwrap();
                assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
            }
        }
    }

    /// An open WebSocket keeps its connection slot after the connection future ends.
    #[cfg(feature = "websocket")]
    async fn an_open_websocket_holds_a_connection_slot(runtime: ServeRuntime) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let hub = crate::http::ws::WsHub::new(crate::http::sse::EventBus::<String>::new(4));
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .route(
                "/ws",
                axum::routing::get(
                    move |ws: axum::extract::WebSocketUpgrade,
                          shutdown: Shutdown,
                          headers: axum::http::HeaderMap| {
                        let hub = hub.clone();
                        async move { hub.upgrade(ws, shutdown, &headers) }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, on_stop) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(serve_with(
            Box::pin(async move {
                let _ = on_stop.await;
            }),
            ServeOptions {
                runtime,
                limits: ConnLimits {
                    first_head: std::time::Duration::from_secs(30),
                    keep_alive: std::time::Duration::from_secs(30),
                    max_connections: 1,
                },
            },
            listener,
            BuiltRouter::new(app),
            std::time::Duration::from_millis(200),
        ));
        let mut ws = tokio::net::TcpStream::connect(addr).await.unwrap();
        ws.write_all(
            b"GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            ws.read_exact(&mut b).await.unwrap();
            head.push(b[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 101"));
        let mut second = tokio::spawn(get(addr, "/"));
        let early = tokio::time::timeout(std::time::Duration::from_millis(400), &mut second).await;
        assert!(early.is_err(), "an open socket left the connection cap");
        drop(ws);
        let resp = tokio::time::timeout(std::time::Duration::from_secs(3), second)
            .await
            .expect("served once the socket closed")
            .unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        drop(stop);
    }

    /// `serve_with` serving `app` until the returned sender fires.
    async fn spawn_drained(
        runtime: ServeRuntime,
        app: axum::Router,
        drain: std::time::Duration,
    ) -> (
        std::net::SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, on_stop) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_with(
            Box::pin(async move {
                let _ = on_stop.await;
            }),
            ServeOptions::on(runtime),
            listener,
            BuiltRouter::new(app),
            drain,
        ));
        (addr, stop, server)
    }

    /// Send one request, return the whole response text.
    async fn get(addr: std::net::SocketAddr, path: &str) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
        client.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        client.read_to_string(&mut out).await.unwrap();
        out
    }

    /// The handler sees the peer address through `ConnectInfo`.
    async fn the_handler_gets_the_peer_address(runtime: ServeRuntime) {
        use axum::extract::ConnectInfo;
        let app =
            axum::Router::new().route(
                "/ip",
                axum::routing::get(
                    |ConnectInfo(a): ConnectInfo<std::net::SocketAddr>| async move {
                        a.ip().to_string()
                    },
                ),
            );
        let (addr, _stop, _server) =
            spawn_drained(runtime, app, std::time::Duration::from_secs(1)).await;
        let resp = get(addr, "/ip").await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.ends_with("127.0.0.1"), "{resp}");
    }

    /// A request running at the stop signal finishes; then the server returns.
    async fn an_in_flight_request_finishes_after_the_stop_signal(runtime: ServeRuntime) {
        let app = axum::Router::new().route(
            "/slow",
            axum::routing::get(|| async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                "done"
            }),
        );
        let (addr, stop, server) =
            spawn_drained(runtime, app, std::time::Duration::from_secs(10)).await;
        let client = tokio::spawn(async move { get(addr, "/slow").await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let started = std::time::Instant::now();
        stop.send(()).unwrap();
        let resp = client.await.unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 200") && resp.ends_with("done"),
            "{resp}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .expect("server returned once the request was done")
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    /// An open SSE stream ends at the stop signal, not at the drain deadline.
    async fn an_sse_stream_ends_at_the_stop_signal(runtime: ServeRuntime) {
        use axum::response::sse::{Event, Sse};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let app = axum::Router::new().route(
            "/events",
            axum::routing::get(|shutdown: Shutdown| async move {
                let endless =
                    futures_util::stream::pending::<Result<Event, std::convert::Infallible>>();
                Sse::new(shutdown.cut(endless))
            }),
        );
        let (addr, stop, server) =
            spawn_drained(runtime, app, std::time::Duration::from_secs(60)).await;
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /events HTTP/1.1\r\nhost: x\r\n\r\n")
            .await
            .unwrap();
        // The head arrives once the stream is open.
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            client.read_exact(&mut b).await.unwrap();
            head.push(b[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 200"));
        stop.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("shutdown waited out the drain deadline for an SSE stream")
            .unwrap()
            .unwrap();
        assert!(closed_by_server(&mut client).await);
    }

    /// The server returns after the release of the permit its last stream
    /// held: cut off, the permit would stay taken until its TTL.
    #[cfg(all(feature = "cache", feature = "tenancy"))]
    async fn a_streams_permit_is_freed_before_the_server_returns(runtime: ServeRuntime) {
        use crate::cache::{BoxedCache, CacheScope};
        use axum::response::sse::{Event, Sse};
        use futures_util::StreamExt as _;
        let cache: BoxedCache = std::sync::Arc::new(crate::cache::testing::SharedMemory::default());
        let ttl = std::time::Duration::from_secs(90);
        let one = std::num::NonZeroU32::MIN;
        let seats = CacheScope::global(cache).semaphore("s", one, ttl).unwrap();
        let held = seats.clone();
        let app = axum::Router::new().route(
            "/events",
            axum::routing::get(move |shutdown: Shutdown| async move {
                let permit = held.try_acquire().await.unwrap();
                let first = futures_util::stream::iter([Ok::<_, std::convert::Infallible>(
                    Event::default().data("open"),
                )]);
                let endless = first.chain(futures_util::stream::pending()).map(move |e| {
                    let _ = &permit;
                    e
                });
                Sse::new(shutdown.cut(endless))
            }),
        );
        let (addr, stop, server) =
            spawn_drained(runtime, app, std::time::Duration::from_secs(60)).await;
        let client = tokio::spawn(async move { get(addr, "/events").await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(seats.try_acquire().await.is_err(), "the stream holds it");
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
        assert!(
            seats.try_acquire().await.is_ok(),
            "still held after the server"
        );
        drop(client);
    }

    /// A WebSocket gets Close 1001 at the stop signal, and the drain waits for it.
    #[cfg(feature = "websocket")]
    async fn a_websocket_gets_going_away_at_the_stop_signal(runtime: ServeRuntime) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let hub = crate::http::ws::WsHub::new(crate::http::sse::EventBus::<String>::new(4));
        let app = axum::Router::new().route(
            "/ws",
            axum::routing::get({
                let hub = hub.clone();
                move |ws: axum::extract::WebSocketUpgrade,
                      shutdown: Shutdown,
                      headers: axum::http::HeaderMap| {
                    let hub = hub.clone();
                    async move { hub.upgrade(ws, shutdown, &headers) }
                }
            }),
        );
        let (addr, stop, server) =
            spawn_drained(runtime, app, std::time::Duration::from_secs(60)).await;
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            tcp.read_exact(&mut b).await.unwrap();
            head.push(b[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 101"));
        // The handler subscribes once it runs.
        while hub.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        stop.send(()).unwrap();
        let close = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut h = [0u8; 2];
            tcp.read_exact(&mut h).await.unwrap();
            let mut body = vec![0u8; usize::from(h[1] & 0x7f)];
            tcp.read_exact(&mut body).await.unwrap();
            (h[0], body)
        })
        .await
        .expect("no close frame at shutdown");
        assert_eq!(close.0, 0x88, "a final Close frame");
        assert_eq!(&close.1[..2], &1001u16.to_be_bytes(), "going away");
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("the drain outlived the closed socket")
            .unwrap()
            .unwrap();
    }

    /// While a handler holds the signal, the drain waits for it.
    async fn the_drain_waits_for_a_held_signal(runtime: ServeRuntime) {
        let (held, on_held) = tokio::sync::oneshot::channel::<Shutdown>();
        let held = std::sync::Arc::new(std::sync::Mutex::new(Some(held)));
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |shutdown: Shutdown| {
                if let Some(tx) = held.lock().unwrap().take() {
                    let _ = tx.send(shutdown);
                }
                async { "ok" }
            }),
        );
        let (addr, stop, server) =
            spawn_drained(runtime, app, std::time::Duration::from_secs(60)).await;
        assert!(get(addr, "/").await.starts_with("HTTP/1.1 200"));
        let shutdown = on_held.await.unwrap();
        stop.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), shutdown.stopped())
            .await
            .expect("the handler's signal never fired");
        assert!(!server.is_finished(), "the drain ended under a held signal");
        drop(shutdown);
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("the drain outlived the dropped signal")
            .unwrap()
            .unwrap();
    }

    /// With nothing open, shutdown does not wait for the drain deadline.
    async fn shutdown_with_no_connections_is_immediate(runtime: ServeRuntime) {
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let (addr, stop, server) =
            spawn_drained(runtime, app, std::time::Duration::from_secs(10)).await;
        assert!(get(addr, "/").await.starts_with("HTTP/1.1 200"));
        stop.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), server)
            .await
            .expect("shutdown waited for the drain deadline")
            .unwrap()
            .unwrap();
    }

    /// An h2c prior-knowledge client gets HTTP/2 SETTINGS back.
    #[cfg(feature = "http2")]
    async fn h2c_prior_knowledge_is_served(runtime: ServeRuntime) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let (addr, _stop, _server) =
            spawn_drained(runtime, app, std::time::Duration::from_secs(1)).await;
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        // Preface, then an empty SETTINGS frame.
        client
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
            .await
            .unwrap();
        let mut head = [0u8; 9];
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.read_exact(&mut head),
        )
        .await
        .expect("no reply")
        .unwrap();
        assert_eq!(head[3], 0x4, "first frame is SETTINGS: {head:?}");
    }

    /// HTTP/2 clients send `:authority`; same-origin checks read `Host`.
    #[cfg(feature = "http2")]
    async fn an_http2_request_has_a_host_header(runtime: ServeRuntime) {
        use http_body_util::BodyExt as _;
        use hyper_util::rt::{TokioExecutor, TokioIo};
        let echo = |headers: axum::http::HeaderMap| async move {
            let hosts = headers.get_all(axum::http::header::HOST);
            let hosts: Vec<_> = hosts.iter().map(|h| h.to_str().unwrap()).collect();
            hosts.join(" ")
        };
        let app = axum::Router::new().route("/", axum::routing::get(echo));
        let (addr, _stop, _server) =
            spawn_drained(runtime, app, std::time::Duration::from_secs(1)).await;
        let io = TokioIo::new(tokio::net::TcpStream::connect(addr).await.unwrap());
        let (mut client, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
            .await
            .unwrap();
        tokio::spawn(conn);
        for host in [None, Some("sent.test")] {
            let mut req = axum::http::Request::get("http://app.test:8080/");
            if let Some(host) = host {
                req = req.header("host", host);
            }
            let req = req.body(axum::body::Body::empty()).unwrap();
            let answer = client.send_request(req).await.unwrap();
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body, host.unwrap_or("app.test:8080"));
        }
    }

    /// Reads until the server closes; `false` if it is still open at 3 s.
    async fn closed_by_server(client: &mut tokio::net::TcpStream) -> bool {
        use tokio::io::AsyncReadExt as _;
        let mut buf = [0u8; 1024];
        let read_to_end = async {
            loop {
                match client.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), read_to_end)
            .await
            .is_ok()
    }

    /// A client that never finishes its headers is cut off.
    async fn a_slow_header_is_cut_off(runtime: ServeRuntime) {
        use tokio::io::AsyncWriteExt as _;
        let (addr, _stop) = slow_client_server(runtime).await;
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n")
            .await
            .unwrap();
        assert!(
            closed_by_server(&mut client).await,
            "slow header held the connection"
        );
    }

    /// An idle keep-alive connection outlives the head limit and serves
    /// again, then closes at the keep-alive limit.
    async fn an_idle_keep_alive_connection_lives_to_its_own_limit(runtime: ServeRuntime) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (addr, _stop) = slow_client_server(runtime).await;
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 256];
        for _ in 0..2 {
            client
                .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n")
                .await
                .unwrap();
            let n = client.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"HTTP/1.1 200"), "request is served");
            // Idle past the 300 ms first-head limit.
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        }
        assert!(
            closed_by_server(&mut client).await,
            "idle keep-alive stayed open"
        );
    }

    /// A later head sent drop by drop is cut off too: a byte is no new start.
    async fn a_slow_second_header_is_cut_off(runtime: ServeRuntime) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (addr, _stop) = slow_client_server(runtime).await;
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 256];
        assert!(client.read(&mut buf).await.unwrap() > 0, "first served");
        let started = std::time::Instant::now();
        let (mut read, mut write) = client.into_split();
        let drip = tokio::spawn(async move {
            let _ = write.write_all(b"GET / HTTP/1.1\r\nx: ").await;
            while write.write_all(b"a").await.is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });
        let closed = tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while matches!(read.read(&mut buf).await, Ok(n) if n > 0) {}
        })
        .await;
        drip.abort();
        assert!(closed.is_ok(), "the dripped head held the connection");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(1400),
            "cut before the 1.5 s limit: {:?}",
            started.elapsed()
        );
    }

    /// The limits count waiting for a head, not the handler's own time.
    async fn a_request_longer_than_every_limit_finishes(runtime: ServeRuntime) {
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|| async {
                tokio::time::sleep(std::time::Duration::from_millis(2_000)).await;
                "done"
            }),
        );
        let (addr, _stop) = serve_app(runtime, app, 10_000).await;
        let resp = get(addr, "/").await;
        assert!(resp.ends_with("done"), "{resp}");
    }

    #[test]
    fn accept_loops_follow_the_worker_threads() {
        for (workers, loops) in [(1, 1), (4, 1), (8, 2), (64, 16), (256, 16)] {
            assert_eq!(acceptors(workers), loops, "{workers} workers");
        }
    }

    /// Several accept loops share one cap, and all end at the stop signal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 12)]
    async fn accept_loops_share_the_cap_and_the_stop() {
        for runtime in [
            ServeRuntime::Shared,
            #[cfg(not(windows))]
            ServeRuntime::PerCore,
        ] {
            share_the_cap_and_the_stop(runtime).await;
        }
    }

    async fn share_the_cap_and_the_stop(runtime: ServeRuntime) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (addr, stop) = capped_server(runtime, 2).await;
        let mut held = Vec::new();
        for _ in 0..2 {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            client
                .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n")
                .await
                .unwrap();
            let mut buf = [0u8; 256];
            assert!(client.read(&mut buf).await.unwrap() > 0, "under the cap");
            held.push(client);
        }
        let third = tokio::time::timeout(std::time::Duration::from_millis(300), get(addr, "/"));
        assert!(third.await.is_err(), "served past the cap");
        stop.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while tokio::net::TcpStream::connect(addr).await.is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a loop still accepts after the stop signal");
    }

    /// The per-core mode alone; it does not run on Windows.
    #[cfg(not(windows))]
    mod cores_only {
        use super::*;

        /// Sets its flag when dropped.
        struct OnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        async fn soon(what: &str, done: impl Fn() -> bool) {
            for _ in 0..150 {
                if done() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            panic!("not in 3 s: {what}");
        }

        /// `/` leaves a task behind on its core that never ends; `dropped` is
        /// set when its runtime is gone.
        fn leaves_a_task(dropped: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> axum::Router {
            let dropped = dropped.clone();
            axum::Router::new().route(
                "/",
                axum::routing::get(move || {
                    let held = OnDrop(dropped.clone());
                    async move {
                        tokio::spawn(async move {
                            let _held = held;
                            std::future::pending::<()>().await;
                        });
                        "ok"
                    }
                }),
            )
        }

        /// Handlers run on several cores, each knowing its own, and the port
        /// stays exclusive.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn handlers_run_on_different_cores() {
            use std::sync::{Arc, Condvar, Mutex};
            type Seen = Arc<(Mutex<std::collections::BTreeSet<usize>>, Condvar)>;
            let seen = Seen::default();
            let on_request = seen.clone();
            let app = axum::Router::new().route(
                "/",
                axum::routing::get(move || async move {
                    let core = crate::serve_core::current().expect("not on a core");
                    assert_eq!(core.count, 4);
                    // Blocks this core until another one has a client too.
                    {
                        let (cores, changed) = &*on_request;
                        let mut cores = cores.lock().unwrap();
                        cores.insert(core.index);
                        changed.notify_all();
                        let limit = std::time::Duration::from_secs(10);
                        drop(changed.wait_timeout_while(cores, limit, |c| c.len() < 2));
                    }
                    let blocking = tokio::task::spawn_blocking(crate::serve_core::current);
                    assert_eq!(blocking.await.unwrap().unwrap().index, core.index);
                    core.index.to_string()
                }),
            );
            let minute = std::time::Duration::from_secs(60);
            let (addr, stop, server) = spawn_drained(ServeRuntime::PerCore, app, minute).await;
            let first = tokio::spawn(get(addr, "/"));
            soon("the first client is served", || {
                !seen.0.lock().unwrap().is_empty()
            })
            .await;
            let second = get(addr, "/").await;
            for resp in [first.await.unwrap(), second] {
                assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
            }
            assert_eq!(seen.0.lock().unwrap().len(), 2, "one core served both");
            let taken = tokio::net::TcpListener::bind(addr).await.unwrap_err();
            assert_eq!(taken.kind(), std::io::ErrorKind::AddrInUse);
            stop.send(()).unwrap();
            server.await.unwrap().unwrap();
        }

        /// Aborting the server closes the port and ends the cores.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_aborted_server_leaves_no_core_behind() {
            let dropped = std::sync::Arc::default();
            let minute = std::time::Duration::from_secs(60);
            let app = leaves_a_task(&dropped);
            let (addr, _stop, server) = spawn_drained(ServeRuntime::PerCore, app, minute).await;
            assert!(get(addr, "/").await.starts_with("HTTP/1.1 200"));
            assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
            server.abort();
            soon("the core ends", || {
                dropped.load(std::sync::atomic::Ordering::SeqCst)
            })
            .await;
            soon("the port closes", || {
                std::net::TcpStream::connect(addr).is_err()
            })
            .await;
        }

        /// Jobs and hooks run after the server: what a handler started on a core
        /// still works then, and ends with the main runtime.
        #[test]
        fn cores_outlive_the_server_but_not_the_main_runtime() {
            use std::sync::atomic::Ordering::SeqCst;
            let main = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let dropped = std::sync::Arc::default();
            let (done, on_done) = tokio::sync::oneshot::channel();
            let (go, on_go) = tokio::sync::oneshot::channel::<()>();
            let once = std::sync::Arc::new(std::sync::Mutex::new(Some((on_go, done))));
            let app = leaves_a_task(&dropped).route(
                "/later",
                axum::routing::get(move || {
                    let (go, done) = once.lock().unwrap().take().unwrap();
                    async move {
                        tokio::spawn(async move {
                            let _ = go.await;
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            let _ = done.send(crate::serve_core::current().is_some());
                        });
                        "ok"
                    }
                }),
            );
            main.block_on(async {
                let minute = std::time::Duration::from_secs(60);
                let (addr, stop, server) = spawn_drained(ServeRuntime::PerCore, app, minute).await;
                assert!(get(addr, "/").await.starts_with("HTTP/1.1 200"));
                assert!(get(addr, "/later").await.starts_with("HTTP/1.1 200"));
                stop.send(()).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(3), server)
                    .await
                    .expect("a detached task held the drain")
                    .unwrap()
                    .unwrap();
                go.send(()).unwrap();
                let on_core = tokio::time::timeout(std::time::Duration::from_secs(3), on_done)
                    .await
                    .expect("the core stopped with the server")
                    .unwrap();
                assert!(on_core);
            });
            assert!(!dropped.load(SeqCst));
            drop(main);
            assert!(dropped.load(SeqCst), "the main runtime left a core running");
        }

        /// Its clone panics on demand, which kills the accept loop that takes a client.
        struct Brittle(std::sync::Arc<std::sync::atomic::AtomicBool>);

        impl Clone for Brittle {
            fn clone(&self) -> Self {
                assert!(!self.0.load(std::sync::atomic::Ordering::SeqCst), "brittle");
                Self(self.0.clone())
            }
        }

        impl tower::Service<axum::http::Request<axum::body::Body>> for Brittle {
            type Response = axum::response::Response;
            type Error = std::convert::Infallible;
            type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

            fn poll_ready(
                &mut self,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }

            fn call(&mut self, _req: axum::http::Request<axum::body::Body>) -> Self::Future {
                std::future::ready(Ok(axum::response::Response::default()))
            }
        }

        /// A core that stops accepting stops the server with an error.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_dead_core_stops_the_server() {
            let breaks = std::sync::Arc::<std::sync::atomic::AtomicBool>::default();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(serve_with(
                Box::pin(std::future::pending()),
                ServeOptions::on(ServeRuntime::PerCore),
                listener,
                Brittle(breaks.clone()),
                std::time::Duration::from_secs(1),
            ));
            assert!(get(addr, "/").await.starts_with("HTTP/1.1 200"));
            breaks.store(true, std::sync::atomic::Ordering::SeqCst);
            let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
            let err = tokio::time::timeout(std::time::Duration::from_secs(3), server)
                .await
                .expect("the server went on without the core")
                .unwrap()
                .unwrap_err();
            assert!(err.to_string().contains("core stopped early"), "{err}");
            assert!(tokio::net::TcpStream::connect(addr).await.is_err());
        }

        /// `/block` holds its core for `time`; `/` answers at once.
        fn blocking_app(time: std::time::Duration) -> axum::Router {
            axum::Router::new()
                .route("/", axum::routing::get(|| async { "ok" }))
                .route(
                    "/block",
                    axum::routing::get(move || async move {
                        std::thread::sleep(time);
                        "ok"
                    }),
                )
        }

        /// A core busy in a handler keeps no free slot from the other core.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_busy_core_holds_no_free_slot() {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let app = blocking_app(std::time::Duration::from_secs(4));
            let (addr, _stop) = serve_app(ServeRuntime::PerCore, app, 3).await;
            let busy = tokio::spawn(get(addr, "/block"));
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let mut open = Vec::new();
            for left in [1, 0] {
                let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
                client
                    .write_all(b"GET / HTTP/1.1\r\nhost: x\r\n\r\n")
                    .await
                    .unwrap();
                let mut buf = [0u8; 256];
                let read = client.read(&mut buf);
                tokio::time::timeout(std::time::Duration::from_secs(1), read)
                    .await
                    .unwrap_or_else(|_| panic!("waited with {} slots free", left + 1))
                    .unwrap();
                open.push(client);
            }
            assert!(!busy.is_finished());
            busy.abort();
        }

        /// A core stuck in a handler does not hold the stop past its limit.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_stuck_core_does_not_hold_the_stop() {
            let app = blocking_app(std::time::Duration::from_secs(6));
            let drain = std::time::Duration::from_millis(200);
            let (addr, stop, server) = spawn_drained(ServeRuntime::PerCore, app, drain).await;
            let busy = tokio::spawn(get(addr, "/block"));
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            stop.send(()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(3), server)
                .await
                .expect("the stop waited for the stuck core")
                .unwrap()
                .unwrap();
            busy.abort();
        }
    }
}

/// When a loop last showed it still turns. `/health` of `run-workers` reads
/// it, so a hung loop restarts the pod; reading it is no I/O.
#[cfg(any(
    feature = "manage",
    all(feature = "jobs-postgres", feature = "tenancy")
))]
#[derive(Clone)]
pub(crate) struct Pulse(std::sync::Arc<std::sync::Mutex<std::time::Instant>>);

#[cfg(any(
    feature = "manage",
    all(feature = "jobs-postgres", feature = "tenancy")
))]
#[cfg_attr(not(feature = "manage"), allow(dead_code))]
impl Pulse {
    pub(crate) fn new() -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(
            std::time::Instant::now(),
        )))
    }

    pub(crate) fn beat(&self) {
        *self.last() = std::time::Instant::now();
    }

    pub(crate) fn beat_within(&self, limit: std::time::Duration) -> bool {
        self.last().elapsed() <= limit
    }

    /// Pretend the last beat was `ago`, for tests.
    #[cfg(all(test, feature = "manage", feature = "sqlite"))]
    pub(crate) fn stop_for(&self, ago: std::time::Duration) {
        if let Some(at) = std::time::Instant::now().checked_sub(ago) {
            *self.last() = at;
        }
    }

    fn last(&self) -> std::sync::MutexGuard<'_, std::time::Instant> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
