//! `atomic()` + `on_commit()` — a closure-scoped transaction and its
//! after-commit hooks, rolled into one helper.
//!
//! The outermost block owns the transaction; a nested block on the same
//! pool runs in a savepoint on it. Each block's future carries its
//! own context in a task-local, so `join!`ed blocks cannot see each other's.

use crate::core::task_context::Inherited;
use crate::panic_guard;
use std::future::Future;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
#[cfg(feature = "_dynmodels")]
use std::time::Instant;
use std::{fmt, iter, mem, panic, ptr};

use tokio::sync::OwnedMutexGuard;

use super::tx::TxStatus;
use super::{ExecError, PoolTx};
use crate::sql::{DialectKind, Pool, PoolId};

/// What runs after the commit: a callback, or work the commit waits for.
enum Callback {
    Sync(Box<dyn FnOnce() + Send>),
    Async(AfterCommit),
}

/// Async work for after a commit; it logs its own failure.
pub(crate) type AfterCommit = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The transaction of one outermost block.
struct Slot {
    state: Arc<tokio::sync::Mutex<TxState>>,
    /// Shallowest savepoint whose block was dropped mid-flight (0 = none).
    cancelled: AtomicUsize,
    /// Earliest [`RetryPoint`] dropped before its end: its number and depth.
    cancelled_point: Mutex<Option<(usize, usize)>>,
    /// Live [`TxGuard`]s.
    guards: AtomicUsize,
    /// Background savepoint work whose caller still waits for it.
    claims: AtomicUsize,
    /// A statement error (MySQL) or an automatic rollback (SQLite) ended
    /// the transaction on the server.
    fatal: Arc<AtomicBool>,
    /// A statement lost a conflict a retry can win ([`ExecError::is_transient`]).
    transient: AtomicBool,
    /// Address of the `PoolTx` inside `state`, so ORM statements find it.
    tx_key: usize,
    /// SQLite `BEGIN IMMEDIATE`: the block holds the one write lock until it ends.
    sqlite_write_lock: bool,
}

/// Counts a caller waiting on background savepoint work, for its lifetime.
struct Claim<'a>(&'a Slot);

impl<'a> Claim<'a> {
    fn new(slot: &'a Slot) -> Self {
        slot.claims.fetch_add(1, Ordering::SeqCst);
        Self(slot)
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.claims.fetch_sub(1, Ordering::SeqCst);
    }
}

struct TxState {
    tx: Option<PoolTx<'static>>,
    /// Savepoints currently open.
    depth: usize,
    /// A savepoint statement failed; the transaction can only roll back.
    poisoned: bool,
    /// The server ended the transaction without a failed statement.
    ended: bool,
    /// [`RetryPoint`]s opened so far, so each gets its own name.
    retry_points: usize,
    /// Open [`RetryPoint`]s: number and depth.
    points: Vec<(usize, usize)>,
}

impl TxState {
    fn tx(&mut self) -> &mut PoolTx<'static> {
        self.tx.as_mut().expect("atomic transaction is open")
    }

    async fn savepoint(&mut self, verb: &str, depth: usize) -> Result<(), ExecError> {
        self.named_savepoint(verb, &format!("rustango_sp_{depth}"))
            .await
    }

    async fn named_savepoint(&mut self, verb: &str, name: &str) -> Result<(), ExecError> {
        let tx = self.tx();
        let name = tx.dialect().quote_ident(name);
        let r = tx.execute_unprepared(&format!("{verb} {name}")).await;
        if r.is_err() {
            self.poisoned = true;
        }
        Ok(r?)
    }

    async fn rollback_to(&mut self, depth: usize) -> Result<(), ExecError> {
        self.savepoint("ROLLBACK TO SAVEPOINT", depth).await?;
        self.savepoint("RELEASE SAVEPOINT", depth).await?;
        self.left(depth);
        Ok(())
    }

    /// Savepoint `depth` is gone: the retry points inside it went with it.
    fn left(&mut self, depth: usize) {
        self.depth = depth - 1;
        self.points.retain(|&(_, d)| d < depth);
    }

    /// Retry point `n` is gone, and every point opened after it.
    fn point_gone(&mut self, n: usize) {
        self.points.retain(|&(m, _)| m < n);
    }

    /// No savepoint could undo a failed statement now: PG aborts the block.
    fn unguarded(&self) -> bool {
        self.depth == 0 && self.points.is_empty()
    }

    /// Poison the transaction if the server already ended it.
    async fn check_open(&mut self, slot: &Slot) -> Result<(), ExecError> {
        let status = self.tx().status().await;
        if status == TxStatus::Open {
            return Ok(());
        }
        self.poisoned = true;
        // No failed statement seen: the server ended it on its own, e.g.
        // a MySQL DDL implicit commit, so some writes may be committed.
        if status == TxStatus::Ended && !slot.fatal.load(Ordering::SeqCst) {
            self.ended = true;
            return Err(ExecError::AtomicEndedEarly);
        }
        Err(ExecError::AtomicAborted)
    }

    /// Refuse a poisoned transaction; roll back a cancelled block first.
    async fn settle(&mut self, slot: &Slot) -> Result<(), ExecError> {
        if self.ended {
            return Err(ExecError::AtomicEndedEarly);
        }
        if self.poisoned || slot.fatal.load(Ordering::SeqCst) {
            return Err(ExecError::AtomicAborted);
        }
        let d = slot.cancelled.swap(0, Ordering::SeqCst);
        if d != 0 && d <= self.depth {
            self.rollback_to(d).await?;
        }
        let point = {
            let mut cp = slot
                .cancelled_point
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match *cp {
                // Rolled back or released with its enclosing savepoint.
                Some((_, depth)) if depth > self.depth => {
                    *cp = None;
                    None
                }
                Some((_, depth)) if depth == self.depth => cp.take(),
                // A savepoint opened after it is still open: wait for it.
                _ => None,
            }
        };
        if let Some((n, _)) = point {
            let name = retry_point_name(n);
            self.named_savepoint("ROLLBACK TO SAVEPOINT", &name).await?;
            self.named_savepoint("RELEASE SAVEPOINT", &name).await?;
            self.point_gone(n);
        }
        Ok(())
    }
}

/// Run `fut` on its own task, so dropping the caller does not cut it off;
/// `None` if the runtime cancelled it.
async fn kept<T: Send + 'static>(fut: impl Future<Output = T> + Send + 'static) -> Option<T> {
    use tracing::instrument::{Instrument as _, WithSubscriber as _};
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return Some(fut.await);
    };
    // The caller's span and subscriber follow, so the work logs as its own.
    match rt
        .spawn(fut.in_current_span().with_current_subscriber())
        .await
    {
        Ok(v) => Some(v),
        Err(e) if e.is_panic() => panic::resume_unwind(e.into_panic()),
        Err(_) => None,
    }
}

/// Run `fut` to completion even if the caller is dropped, so a savepoint
/// statement is never cut off halfway.
async fn in_background<T: Send + 'static>(
    fut: impl Future<Output = Result<T, ExecError>> + Send + 'static,
) -> Result<T, ExecError> {
    kept(fut).await.unwrap_or(Err(ExecError::AtomicAborted))
}

/// Lock the slot, settled. A lock held or claimed by a live caller is
/// misuse (`join!`), not a wait; only an orphaned finisher is waited for.
async fn acquire(slot: &Arc<Slot>) -> Result<OwnedMutexGuard<TxState>, ExecError> {
    let busy =
        |s: &Slot| s.guards.load(Ordering::SeqCst) > 0 || s.claims.load(Ordering::SeqCst) > 0;
    // Poll rather than queue: a queued waiter could not be refused if a
    // live caller takes the lock first, and would wait on it forever.
    let guard = loop {
        match Arc::clone(&slot.state).try_lock_owned() {
            Ok(g) => break g,
            Err(_) if busy(slot) => return Err(ExecError::NestedAtomic),
            Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    };
    if !guard.poisoned
        && !slot.fatal.load(Ordering::SeqCst)
        && slot.cancelled.load(Ordering::SeqCst) == 0
        && slot
            .cancelled_point
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    {
        return Ok(guard);
    }
    let _claim = Claim::new(slot);
    let task_slot = Arc::clone(slot);
    in_background(async move {
        let mut g = guard;
        g.settle(&task_slot).await?;
        Ok(g)
    })
    .await
}

/// Refuses ORM statements on a transaction a statement error ended.
pub(crate) struct Gate(Option<Arc<Slot>>);

impl Gate {
    /// No transaction to guard: a pool or a held connection.
    pub(crate) const OPEN: Self = Self(None);
}

/// Look up the `atomic` transaction `tx` belongs to, and refuse to run on it
/// once the server ended it. Called by every `_tx` statement helper.
pub(crate) fn gate(tx: &PoolTx<'_>) -> Result<Gate, ExecError> {
    let key = ptr::from_ref::<PoolTx<'_>>(tx) as usize;
    let slot = iter::successors(current(), |b| b.enclosing.clone())
        .map(|b| Arc::clone(&b.slot))
        .find(|s| s.tx_key == key);
    if slot
        .as_ref()
        .is_some_and(|s| s.fatal.load(Ordering::SeqCst))
    {
        return Err(ExecError::AtomicAborted);
    }
    Ok(Gate(slot))
}

impl Gate {
    /// Record a statement error that ended the whole transaction, or that a
    /// retry can win.
    pub(crate) fn check<T>(&self, r: Result<T, ExecError>) -> Result<T, ExecError> {
        if let (Some(slot), Err(e)) = (&self.0, &r) {
            if e.is_transient() {
                slot.transient.store(true, Ordering::SeqCst);
            }
            if matches!(e, ExecError::Driver(d) if ends_transaction(d)) {
                slot.fatal.store(true, Ordering::SeqCst);
            }
        }
        r
    }
}

/// MySQL's lock-wait timeout (1205).
#[allow(unused_variables)]
fn is_lock_wait_timeout<T>(r: &Result<T, ExecError>) -> bool {
    #[cfg(feature = "mysql")]
    if let Err(ExecError::Driver(sqlx::Error::Database(db))) = r {
        return db
            .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
            .is_some_and(|m| m.number() == 1205);
    }
    false
}

/// MySQL rolls the whole transaction back on a deadlock (1213) and may on a
/// lock-wait timeout (1205). MariaDB does so when a row changed since its
/// snapshot (1020). A lost connection ends it everywhere. A PG
/// FATAL or PANIC (e.g. 57P01, terminated backend) ends the session.
fn ends_transaction(e: &sqlx::Error) -> bool {
    match e {
        sqlx::Error::Io(_) | sqlx::Error::PoolClosed | sqlx::Error::WorkerCrashed => true,
        #[allow(unused_variables)]
        sqlx::Error::Database(db) => {
            #[cfg(feature = "mysql")]
            if db
                .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                .is_some_and(|m| matches!(m.number(), 1213 | 1205 | 1020))
            {
                return true;
            }
            crate::sql::db_pool::ends_session(e)
        }
        _ => false,
    }
}

/// One `atomic` call, as seen by the code inside it.
struct Block {
    pool: PoolId,
    slot: Arc<Slot>,
    /// Savepoint depth this block writes at (0 = the transaction itself).
    depth: usize,
    /// The block this one was called from, on any pool.
    enclosing: Option<Arc<Block>>,
    callbacks: Mutex<Vec<Callback>>,
    /// Set after the outermost commit: `on_commit` then runs at once.
    committed: AtomicBool,
    /// [`outside_atomic`] work, queued on the root block only.
    survivors: Mutex<Vec<Survivor>>,
}

type Survivor = Pin<Box<dyn Future<Output = ()> + Send>>;

impl Block {
    fn new(pool: PoolId, slot: Arc<Slot>, depth: usize, enclosing: Option<Arc<Block>>) -> Self {
        Self {
            pool,
            slot,
            depth,
            enclosing,
            callbacks: Mutex::new(Vec::new()),
            committed: AtomicBool::new(false),
            survivors: Mutex::new(Vec::new()),
        }
    }

    fn take_callbacks(&self) -> Vec<Callback> {
        mem::take(
            &mut self
                .callbacks
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Queue `work` for after the commit.
    fn queue(&self, work: impl IntoIterator<Item = AfterCommit>) {
        let work = work.into_iter().map(|w| Callback::Async(carrying(w)));
        self.callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(work);
    }

    fn take_survivors(&self) -> Vec<Survivor> {
        mem::take(
            &mut self
                .survivors
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

/// Run queued [`outside_atomic`] work in order, each failure or panic logged.
async fn run_survivors(work: Vec<Survivor>) {
    use futures_util::FutureExt as _;
    for w in work {
        if let Err(panic) = AssertUnwindSafe(w).catch_unwind().await {
            tracing::error!(
                target: "rustango::error",
                panic = panic_guard::panic_message(&*panic),
                "outside_atomic work panicked"
            );
        }
    }
}

/// Runs the root block's queued work when the block ends: awaited on the
/// normal path, spawned if the block's future is dropped first.
struct Survivors(Arc<Block>);

impl Survivors {
    /// Run the work now the block's connection is released.
    async fn run(&self) {
        let work = self.0.take_survivors();
        if !work.is_empty() {
            kept(run_survivors(work)).await;
        }
    }
}

impl Drop for Survivors {
    fn drop(&mut self) {
        let work = self.0.take_survivors();
        if work.is_empty() {
            return;
        }
        match crate::serve_core::main_handle() {
            Some(rt) => drop(rt.spawn(run_survivors(work))),
            None => tracing::error!(
                target: "rustango::error",
                "outside_atomic work dropped: no runtime to finish it"
            ),
        }
    }
}

tokio::task_local! {
    /// The innermost block around the running future; `None` in [`outside_atomic`].
    static BLOCK: Option<Arc<Block>>;
}

/// The innermost block around the running future.
fn current() -> Option<Arc<Block>> {
    BLOCK.try_with(Clone::clone).ok().flatten()
}

/// Run `work` so it commits on its own and survives the rollback of any
/// [`atomic`] block around the caller: a security audit row, a logout.
///
/// Outside a block it runs at once: `Ok(Some(value))`. Inside one it is
/// queued and `Ok(None)` is returned; it runs when the outermost block ends,
/// after its COMMIT or ROLLBACK, so it never waits on the block's locks or
/// needs a second connection while the block holds one. A queued failure is
/// logged at error. Either way it runs on its own task with the caller's
/// task-locals (audit source, timezone), and finishes if the caller is dropped.
///
/// # Errors
/// `work`'s error, when it ran at once.
pub async fn outside_atomic<F, T, E>(work: F) -> Result<Option<T>, E>
where
    F: Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: fmt::Display + Send + 'static,
{
    // Boxed before and after the scopes, so no layer copies a large future.
    let work = Box::pin(Inherited::capture().scope(Box::pin(work)));
    let Some(block) = current() else {
        return match kept(work).await {
            Some(r) => r.map(Some),
            None => {
                tracing::error!(target: "rustango::error", "outside_atomic work cancelled by the runtime");
                Ok(None)
            }
        };
    };
    let root = iter::successors(Some(block), |b| b.enclosing.clone())
        .last()
        .expect("a block");
    let queued: Survivor = Box::pin(async move {
        if let Err(e) = work.await {
            tracing::error!(
                target: "rustango::error",
                error = %e,
                "outside_atomic work queued in a block failed"
            );
        }
    });
    root.survivors
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(queued);
    Ok(None)
}

/// Handle an [`atomic`] block gets. Lock it for each statement; drop
/// the guard before a nested `atomic()`.
pub struct AtomicTx {
    block: Arc<Block>,
}

impl AtomicTx {
    /// Lock the transaction. The guard derefs to [`PoolTx`], so the
    /// `_tx` helpers take `&mut *guard`.
    ///
    /// # Errors
    /// [`ExecError::NestedAtomic`] while a guard is held or a nested block
    /// is open; [`ExecError::AtomicAborted`] after a failed savepoint.
    pub async fn lock(&self) -> Result<TxGuard<'_>, ExecError> {
        lock_block(&self.block).await
    }

    /// Whether a statement in the block lost a conflict a retry can win.
    #[cfg(feature = "_axum")]
    pub(crate) fn lost_a_conflict(&self) -> bool {
        self.block.slot.transient.load(Ordering::SeqCst)
    }
}

async fn lock_block(block: &Block) -> Result<TxGuard<'static>, ExecError> {
    let slot = &block.slot;
    let guard = acquire(slot).await?;
    if guard.depth != block.depth {
        return Err(ExecError::NestedAtomic);
    }
    slot.guards.fetch_add(1, Ordering::SeqCst);
    Ok(TxGuard {
        guard,
        slot: Arc::clone(slot),
        _handle: PhantomData,
    })
}

/// The transaction of the innermost [`atomic`] block on `pool`, locked as
/// [`AtomicTx::lock`] does; `None` outside one. `Tenant::conn` lends it.
#[cfg(feature = "tenancy")]
pub(crate) async fn lock_on(pool: &Pool) -> Option<Result<TxGuard<'static>, ExecError>> {
    let block = block_on(pool)?;
    Some(lock_block(&block).await)
}

/// Exclusive use of an [`atomic`] block's transaction, from [`AtomicTx::lock`].
pub struct TxGuard<'a> {
    guard: OwnedMutexGuard<TxState>,
    slot: Arc<Slot>,
    _handle: PhantomData<&'a AtomicTx>,
}

impl Drop for TxGuard<'_> {
    fn drop(&mut self) {
        self.slot.guards.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Deref for TxGuard<'_> {
    type Target = PoolTx<'static>;
    fn deref(&self) -> &PoolTx<'static> {
        self.guard.tx.as_ref().expect("atomic transaction is open")
    }
}

impl DerefMut for TxGuard<'_> {
    fn deref_mut(&mut self) -> &mut PoolTx<'static> {
        self.guard.tx()
    }
}

/// Hand-off between a nested block and its background SAVEPOINT task, so
/// a block dropped while its savepoint opens is still rolled back.
#[derive(Default)]
struct Opening {
    opened: AtomicBool,
    abandoned: AtomicBool,
}

/// An open savepoint. Dropped before its end starts, it is rolled back on next use.
struct OpenSavepoint {
    slot: Arc<Slot>,
    depth: usize,
    opening: Arc<Opening>,
    ending: bool,
}

fn mark_cancelled(slot: &Slot, depth: usize) {
    // A CAS loop: `fetch_update` is deprecated on newer toolchains, `try_update` is past the MSRV.
    let mut c = slot.cancelled.load(Ordering::SeqCst);
    loop {
        let next = if c == 0 { depth } else { c.min(depth) };
        match slot
            .cancelled
            .compare_exchange_weak(c, next, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => break,
            Err(now) => c = now,
        }
    }
}

impl Drop for OpenSavepoint {
    fn drop(&mut self) {
        if !self.ending {
            // Either side that sees both flags marks it; a refused open never does.
            self.opening.abandoned.store(true, Ordering::SeqCst);
            if self.opening.opened.load(Ordering::SeqCst) {
                mark_cancelled(&self.slot, self.depth);
            }
        }
    }
}

/// The innermost [`atomic`] block on `pool` around the running task.
/// No pool clone: outside a block this is a task-local probe only.
fn block_on(pool: &Pool) -> Option<Arc<Block>> {
    iter::successors(current(), |b| b.enclosing.clone()).find(|b| b.pool.is(pool))
}

/// Whether the running task is inside an [`atomic`] block on `pool`.
pub(crate) fn in_block(pool: &Pool) -> bool {
    block_on(pool).is_some()
}

/// Whether a block on `pool` holds SQLite's write lock from its `BEGIN`, so
/// a second transaction on the same database cannot write until it ends.
pub(crate) fn holds_sqlite_write_lock(pool: &Pool) -> bool {
    block_on(pool).is_some_and(|b| b.slot.sqlite_write_lock)
}

/// How a statement joins a block.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stmt {
    /// A read or raw SQL: one statement, no savepoint. On PG its failure
    /// aborts the block.
    Plain,
    /// An ORM write: in a savepoint, so a failed one leaves the block usable.
    Write,
}

/// One statement's share of the open block on its pool. Holds the block's
/// lock, so a second statement or a [`TxGuard`] meanwhile is refused. A
/// write's savepoint, dropped unreleased, rolls back on the next use.
pub(crate) struct Joined {
    guard: OwnedMutexGuard<TxState>,
    slot: Arc<Slot>,
    phase: Phase,
}

/// Where a joined write's savepoint is, so a drop at any await leaves the
/// block's state right without a background task.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// A plain statement, or a write done with its savepoint.
    Done,
    /// SAVEPOINT sent: if it landed, the orphan nests harmlessly and goes
    /// with the next release or the commit; nothing to undo yet.
    Opening(usize),
    /// The savepoint is open: a drop rolls back to it on the next use.
    Open(usize),
    /// RELEASE sent: the write is kept either way.
    Releasing(usize),
}

/// `stmt`'s share of the [`atomic`] block on `pool`; `None` outside one.
/// Refused with [`ExecError::NestedAtomic`] while the block's guard is
/// held or another statement runs on it.
pub(crate) async fn join(pool: &Pool, stmt: Stmt) -> Option<Result<Joined, ExecError>> {
    let block = block_on(pool)?;
    Some(Joined::open(&block, stmt).await)
}

impl Joined {
    async fn open(block: &Block, stmt: Stmt) -> Result<Self, ExecError> {
        let slot = Arc::clone(&block.slot);
        if slot.fatal.load(Ordering::SeqCst) {
            return Err(ExecError::AtomicAborted);
        }
        let guard = acquire(&slot).await?;
        if guard.depth != block.depth {
            return Err(ExecError::NestedAtomic);
        }
        slot.guards.fetch_add(1, Ordering::SeqCst);
        let mut j = Self {
            guard,
            slot,
            phase: Phase::Done,
        };
        if stmt == Stmt::Write {
            let depth = block.depth + 1;
            j.phase = Phase::Opening(depth);
            j.guard.savepoint("SAVEPOINT", depth).await?;
            j.guard.depth = depth;
            j.phase = Phase::Open(depth);
        }
        Ok(j)
    }

    /// End the statement with its result `r`: record an error that ended the
    /// transaction, else release the write's savepoint. A failed write's
    /// savepoint rolls back on the block's next use.
    pub(crate) async fn finish<T>(mut self, r: Result<T, ExecError>) -> Result<T, ExecError> {
        let r = Gate(Some(Arc::clone(&self.slot))).check(r);
        // A lock-wait timeout (MariaDB reports a `NOWAIT` miss as one too)
        // undoes only the statement unless the server rolls back on it.
        if is_lock_wait_timeout(&r) && self.guard.tx().status().await == TxStatus::Open {
            self.slot.fatal.store(false, Ordering::SeqCst);
        }
        if let Err(ExecError::Driver(sqlx::Error::Database(_))) = &r {
            // No savepoint to undo it: PG has aborted the whole block.
            if self.guard.unguarded()
                && self
                    .guard
                    .tx
                    .as_ref()
                    .is_some_and(|t| t.dialect().kind() == DialectKind::Postgres)
            {
                self.slot.fatal.store(true, Ordering::SeqCst);
            }
        }
        let v = r?;
        self.release().await?;
        Ok(v)
    }

    /// Keep the statement's writes: release its savepoint.
    pub(crate) async fn release(mut self) -> Result<(), ExecError> {
        let Phase::Open(depth) = self.phase else {
            return Ok(());
        };
        self.phase = Phase::Releasing(depth);
        self.guard.savepoint("RELEASE SAVEPOINT", depth).await?;
        self.guard.left(depth);
        self.phase = Phase::Done;
        Ok(())
    }
}

impl Drop for Joined {
    fn drop(&mut self) {
        match self.phase {
            Phase::Open(depth) => mark_cancelled(&self.slot, depth),
            // Kept whether or not the RELEASE ran; a failed one poisoned the block.
            Phase::Releasing(depth) => self.guard.left(depth),
            Phase::Done | Phase::Opening(_) => {}
        }
        self.slot.guards.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Deref for Joined {
    type Target = PoolTx<'static>;
    fn deref(&self) -> &PoolTx<'static> {
        self.guard.tx.as_ref().expect("atomic transaction is open")
    }
}

impl DerefMut for Joined {
    fn deref_mut(&mut self) -> &mut PoolTx<'static> {
        self.guard.tx()
    }
}

/// Refuse `op` inside an [`atomic`] block on `pool`.
pub(crate) fn refuse_in_block(
    pool: &Pool,
    op: &'static str,
    reason: &'static str,
) -> Result<(), ExecError> {
    if in_block(pool) {
        return Err(ExecError::InAtomic { op, reason });
    }
    Ok(())
}

/// A savepoint that undoes one step of the block on `pool` if it fails, so
/// a PostgreSQL error inside it does not abort the block. Unlike
/// [`JoinedWrite`] it holds no lock and opens no depth: the step may lock
/// the block's guard or join writes to it. `None` outside a block, or while
/// a guard or nested block is live there: the step then runs as is.
pub(crate) async fn retry_point(pool: &Pool) -> Result<Option<RetryPoint>, ExecError> {
    match block_on(pool) {
        Some(block) => RetryPoint::open(&block).await,
        None => Ok(None),
    }
}

/// Run `step` in a savepoint of the block on `pool`, if any, for a caller
/// that catches its error and goes on: a failure then undoes only the step,
/// so PG does not abort the block. The step's own error wins.
pub(crate) async fn caught<T>(
    pool: &Pool,
    step: impl Future<Output = Result<T, ExecError>>,
) -> Result<T, ExecError> {
    let Some(point) = retry_point(pool).await? else {
        return step.await;
    };
    let r = step.await;
    let ended = point.end(r.is_ok()).await;
    r.and_then(|v| ended.map(|()| v))
}

fn retry_point_name(n: usize) -> String {
    format!("rustango_rp_{n}")
}

/// An open [`retry_point`]; finish it with [`RetryPoint::end`]. Dropped
/// unfinished, it is rolled back on the block's next use.
pub(crate) struct RetryPoint {
    slot: Arc<Slot>,
    depth: usize,
    n: usize,
    done: bool,
}

impl RetryPoint {
    async fn open(block: &Block) -> Result<Option<Self>, ExecError> {
        let slot = Arc::clone(&block.slot);
        let mut guard = match acquire(&slot).await {
            Ok(g) => g,
            Err(ExecError::NestedAtomic) => return Ok(None),
            Err(e) => return Err(e),
        };
        if guard.depth != block.depth {
            return Ok(None);
        }
        // Its own name: a nested retry point must not replace it (MySQL).
        guard.retry_points += 1;
        let n = guard.retry_points;
        // Finished even if the caller is dropped; an orphan is released
        // with its enclosing savepoint or the commit.
        let claim = Claim::new(&slot);
        let depth = block.depth;
        let opened = in_background(async move {
            let mut g = guard;
            g.named_savepoint("SAVEPOINT", &retry_point_name(n)).await?;
            g.points.push((n, depth));
            Ok(())
        })
        .await;
        drop(claim);
        opened?;
        Ok(Some(Self {
            slot,
            depth: block.depth,
            n,
            done: false,
        }))
    }

    /// Keep the step's writes, or roll them back.
    pub(crate) async fn end(mut self, keep: bool) -> Result<(), ExecError> {
        // Settles the step's cancelled savepoints first.
        let guard = match acquire(&self.slot).await {
            Ok(g) => g,
            // A guard is live: a kept point stays open and commits with the
            // block; a rollback is left to the next settle (`Drop`).
            Err(ExecError::NestedAtomic) => {
                self.done = keep;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if guard.depth != self.depth {
            self.done = keep;
            return Ok(());
        }
        let (n, name) = (self.n, retry_point_name(self.n));
        // Finished in the background even if the caller is dropped, so a
        // later settle never rolls back to a released point.
        self.done = true;
        let _claim = Claim::new(&self.slot);
        in_background(async move {
            let mut g = guard;
            if !keep {
                g.named_savepoint("ROLLBACK TO SAVEPOINT", &name).await?;
            }
            g.named_savepoint("RELEASE SAVEPOINT", &name).await?;
            g.point_gone(n);
            Ok(())
        })
        .await
    }
}

impl Drop for RetryPoint {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut cp = self
            .slot
            .cancelled_point
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Rolling back to the earliest point undoes the later ones too.
        if cp.is_none_or(|(n, _)| self.n < n) {
            *cp = Some((self.n, self.depth));
        }
    }
}

/// Whether the running task is inside an [`atomic`] block whose commit
/// is still ahead, on any pool.
pub(crate) fn in_any_block() -> bool {
    current().is_some_and(|b| !b.committed.load(Ordering::SeqCst))
}

/// Closure-scoped transaction with after-commit hooks.
/// Auto-commits when `f` returns `Ok`,
/// auto-rolls-back when `f` returns `Err`. Callbacks queued via
/// [`on_commit`] inside `f` fire **only on the commit path** —
/// never on rollback.
///
/// The error is the app's own: any `E: From<ExecError>`. When nothing names
/// it (`Ok(())` inside, `.await?` outside), write `Ok::<_, ExecError>(())`.
///
/// Without this guarantee, side effects like "send the welcome
/// email" after an `INSERT` can leak: the email goes out, the
/// transaction rolls back, the user record never lands, the email
/// references a phantom user.
///
/// ```no_run
/// # async fn demo(pool: &rustango::sql::Pool, q: &rustango::core::InsertQuery)
/// # -> Result<(), rustango::sql::ExecError> {
/// use rustango::sql::{atomic, insert_tx, on_commit};
///
/// // The closures capture owned values: they must not borrow the caller.
/// let (p, q1, q2) = (pool.clone(), q.clone(), q.clone());
/// atomic(pool, move |tx| Box::pin(async move {
///     insert_tx(&q1, &mut *tx.lock().await?).await?;
///     // Nested: a savepoint on the same connection.
///     let _ = atomic(&p, move |sp| Box::pin(async move {
///         insert_tx(&q2, &mut *sp.lock().await?).await
///     }))
///     .await; // its failure keeps the first row
///     on_commit(|| println!("committed"));
///     Ok(())
/// }))
/// .await
/// # }
/// ```
///
/// The [`atomic!`](crate::atomic) macro hides the `Box::pin` ceremony.
///
/// **Inside the closure** `tx` is an [`AtomicTx`]: lock it per
/// statement and pass `&mut *guard` to the `_tx` helpers, or match
/// [`PoolTx::conn`] for raw sqlx.
///
/// **Nesting** is per pool object: `atomic` on the same `Pool` (or a
/// clone) inside the block runs in a savepoint on the same connection.
/// Pass the request's pool down rather than looking it up again. Its
/// `Err` rolls back only its own writes; its callbacks wait for the
/// outermost commit. A different pool gets its own transaction. A
/// dropped (cancelled) or panicking nested block is rolled back. Two
/// nested blocks on one transaction at once (`join!`), or a
/// [`TxGuard`] held across a nested call, return
/// [`ExecError::NestedAtomic`]. If a savepoint statement fails, the
/// whole transaction rolls back and [`ExecError::AtomicAborted`] is
/// returned.
///
/// **ORM calls on the pool** (reads, writes, raw SQL and DDL given the same
/// `&Pool`) run on the block's transaction, so they see its uncommitted rows
/// and its rollback undoes them. ORM writes run in a savepoint, so a failed
/// one (an ignored duplicate) leaves the block usable. Reads and raw SQL are
/// one plain statement: on PG a failed one (a caught `nowait` read) aborts the
/// block, and later statements and `atomic` return [`ExecError::AtomicAborted`];
/// wrap such a step in a nested `atomic` to keep going. One statement at a time: with a
/// [`TxGuard`] held, or two statements at once (`join!`), they return
/// [`ExecError::NestedAtomic`]. MySQL and SQLite reads see one snapshot for
/// the whole block. On MySQL, [`run_ddl_idempotent`](crate::sql::run_ddl_idempotent)
/// refuses DDL with an `sqlx::Error::Protocol`; raw DDL commits the block.
///
/// **Separate connections** ([`Pool::acquire`], the job claim) run outside
/// the block's transaction: they do not see its writes and can deadlock on
/// locks it holds. On SQLite every block holds the
/// write lock from `BEGIN`, so their writes wait `busy_timeout` and then fail
/// with `SQLITE_BUSY` (file databases too); in-memory ones wait forever.
/// `Tenant::conn` inside a block on the tenant's pool lends the block's own
/// connection instead; `Tenant::into_conn` is then refused. Writes that must
/// survive a rollback go through [`outside_atomic`], which queues them until
/// the block ends.
///
/// **Raw SQL** that ends the transaction (`COMMIT`, `ROLLBACK`, an implicit
/// commit) is found at the outermost commit, which then returns
/// [`ExecError::AtomicEndedEarly`]; statements after it ran in autocommit.
///
/// **Server-ended transactions:** after a statement error that ends the
/// whole transaction (MySQL deadlock 1213 / timeout 1205, SQLite automatic
/// rollback, a PG FATAL such as a terminated backend, a lost connection)
/// every later ORM statement in the block
/// returns [`ExecError::AtomicAborted`], and so does `atomic`. Before the
/// outermost COMMIT the block also checks the transaction is still open
/// (one round trip on PG and SQLite, two on MySQL): a PG error the closure ignored
/// returns `AtomicAborted` instead of a silent rollback. Raw sqlx on the
/// guard bypasses the per-statement check.
///
/// **MySQL implicit commits:** DDL, `TRUNCATE` and `LOCK TABLES` commit
/// the transaction. `atomic` then returns [`ExecError::AtomicEndedEarly`]
/// with some writes already committed; do not blindly retry.
///
/// **Failed statements differ by backend:** PG aborts the transaction,
/// but MySQL and SQLite undo only the failed statement (duplicate key
/// 1062, `SQLITE_BUSY`). If the closure ignores that error and returns
/// `Ok`, the other writes commit. A MySQL lock-wait timeout (1205, also
/// MariaDB's `NOWAIT` miss) aborts the block when the server rolled the
/// transaction back; ORM calls on the pool check, statements on a guard
/// always abort.
///
/// **SQLite** begins the outermost block with `BEGIN IMMEDIATE`, so a
/// read-then-write block waits for the write lock instead of failing with
/// `SQLITE_BUSY`; other writers wait for the block.
/// [`AtomicOptions::deferred`] opts out.
///
/// **Costs:** a read or raw statement costs one round trip; an ORM write
/// three (its savepoint). Past 64 subtransactions in one transaction
/// PostgreSQL spills its subtransaction cache, and every ORM write in a block
/// is one, so keep blocks with many writes or nested blocks short. On
/// MySQL a deadlock inside a nested block rolls back the whole outer
/// transaction.
///
/// **Spawned tasks** do not inherit the block: `atomic` inside
/// `tokio::spawn` opens a separate transaction (a real, independent
/// commit), and `on_commit` there panics.
///
/// **Callbacks fire in registration order**, serially, after the
/// `COMMIT` returns OK, on the commit's own task with the task-locals each
/// had when queued. A panicking callback is logged and the rest still run.
///
/// # Errors
/// The error `f` returns, as it is, or an [`ExecError`] from `BEGIN` /
/// `SAVEPOINT` / `COMMIT` / `ROLLBACK` turned into `E`.
pub async fn atomic<F, T, E>(pool: &Pool, f: F) -> Result<T, E>
where
    E: From<ExecError>,
    F: for<'tx> FnOnce(&'tx AtomicTx) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'tx>>,
{
    atomic_with(pool, AtomicOptions::new(), f).await
}

/// [`atomic`] with an isolation level or transaction settings, applied when
/// the outermost block begins:
///
/// ```no_run
/// # async fn demo(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
/// use rustango::sql::{atomic_with, AtomicOptions, Isolation, TxSetting};
/// let opts = AtomicOptions::new()
///     .isolation(Isolation::Serializable)
///     .setting(TxSetting::new("app.account_id", "42")?);
/// atomic_with(pool, opts, |_tx| Box::pin(async move { Ok(()) })).await
/// # }
/// ```
///
/// PG begins `BEGIN ISOLATION LEVEL …` and sets each setting with
/// `set_config(name, value, true)`, gone at the end of the block. MySQL sets
/// the level for this transaction only. SQLite is always serializable, so
/// any level is accepted. Settings are PG-only. A block with neither sends
/// what [`atomic`] sends.
///
/// # Errors
/// As [`atomic`]; settings on MySQL or SQLite are
/// [`SqlError::FeatureNotSupportedInDialect`](crate::sql::SqlError::FeatureNotSupportedInDialect),
/// and options on a nested block (it cannot change them) [`ExecError::InAtomic`].
pub async fn atomic_with<F, T, E>(pool: &Pool, opts: AtomicOptions, f: F) -> Result<T, E>
where
    E: From<ExecError>,
    F: for<'tx> FnOnce(&'tx AtomicTx) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'tx>>,
{
    run(pool, Begin::Immediate, opts, f, |_| End::Commit)
        .await
        .map_err(Failed::into_app)
}

/// [`atomic_with`] for one request: rolls back unless `keep(&value)`, and
/// then still returns the value, whatever state the block is in. SQLite
/// begins deferred unless `opts` say otherwise.
#[cfg(feature = "_axum")]
pub(crate) async fn atomic_request<F, T>(
    pool: &Pool,
    opts: AtomicOptions,
    f: F,
    keep: fn(&T) -> bool,
) -> Result<T, ExecError>
where
    F: for<'tx> FnOnce(
        &'tx AtomicTx,
    ) -> Pin<Box<dyn Future<Output = Result<T, ExecError>> + Send + 'tx>>,
{
    let decide = move |v: &T| if keep(v) { End::Commit } else { End::Abandon };
    run(pool, Begin::Deferred, opts, f, decide)
        .await
        .map_err(Failed::into_app)
}

/// How [`atomic_retry`] repeats a block.
///
/// ```
/// use rustango::sql::{AtomicOptions, Isolation, RetryOptions};
/// use std::time::Duration;
/// let retry = RetryOptions::new(5)
///     .backoff(Duration::from_millis(20), Duration::from_secs(1))
///     .atomic(AtomicOptions::new().isolation(Isolation::Serializable));
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct RetryOptions {
    attempts: u32,
    first_wait: Duration,
    max_wait: Duration,
    atomic: AtomicOptions,
}

impl RetryOptions {
    /// The most attempts [`Self::new`] takes.
    pub const MAX_ATTEMPTS: u32 = 20;

    /// Run the block at most `attempts` times, the first run included: from 1
    /// to [`Self::MAX_ATTEMPTS`], anything else is moved into that range.
    pub fn new(attempts: u32) -> Self {
        Self {
            attempts: attempts.clamp(1, Self::MAX_ATTEMPTS),
            first_wait: Duration::from_millis(50),
            max_wait: Duration::from_secs(2),
            atomic: AtomicOptions::new(),
        }
    }

    /// Wait about `first` before the second attempt and double it each time,
    /// up to `max` (default 50 ms and 2 s). A random half is taken off, so
    /// two blocks that collided do not meet again.
    pub fn backoff(mut self, first: Duration, max: Duration) -> Self {
        self.first_wait = first;
        self.max_wait = max;
        self
    }

    /// How each attempt begins, as for [`atomic_with`].
    pub fn atomic(mut self, options: AtomicOptions) -> Self {
        self.atomic = options;
        self
    }
}

/// [`atomic`] that runs the whole block again when it lost a conflict another
/// try can win: a deadlock, a serialization failure, a lock-wait timeout, a
/// busy SQLite file ([`ExecError::is_transient`]). Any other error returns at
/// once; an app error tells which it is through [`RetryError`].
///
/// ```no_run
/// # async fn demo(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
/// use rustango::sql::{atomic_retry, raw_execute_pool, RetryOptions};
/// atomic_retry(pool, RetryOptions::new(3), |_tx| {
///     let p = pool.clone();
///     Box::pin(async move {
///         raw_execute_pool("UPDATE stock SET n = n - 1 WHERE id = 1", vec![], &p).await
///     })
/// })
/// .await?;
/// # Ok(()) }
/// ```
///
/// The closure can run several times, and each failed run is rolled back. Keep
/// work the database cannot undo (mail, HTTP calls) in [`on_commit`], which
/// fires for the run that commits only.
///
/// **Inside an open [`atomic`] block**, on any pool, the block runs once and is
/// never repeated: the conflict belongs to the outer transaction, which may
/// already be gone. The error returns; retry the outermost block.
///
/// On MySQL keep DDL out: it commits, and a later conflict would repeat what
/// is already stored.
///
/// # Errors
/// As [`atomic_with`]; the last attempt's error when all of them lost.
pub async fn atomic_retry<F, T, E>(pool: &Pool, retry: RetryOptions, mut f: F) -> Result<T, E>
where
    E: RetryError,
    F: for<'tx> FnMut(&'tx AtomicTx) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'tx>>,
{
    let attempts = if in_any_block() { 1 } else { retry.attempts };
    let mut tries = 1;
    loop {
        let mut slot = None;
        let r = run(
            pool,
            Begin::Immediate,
            retry.atomic.clone(),
            |tx| {
                slot = Some(Arc::clone(&tx.block.slot));
                f(tx)
            },
            |_| End::Commit,
        )
        .await;
        let failed = match r {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        // The closure may have swallowed the conflict; what follows it, or
        // the commit, then only says the block was aborted.
        let hidden = matches!(failed.exec_error(), Some(ExecError::AtomicAborted))
            && slot.is_some_and(|s| s.transient.load(Ordering::SeqCst));
        if tries >= attempts || !(hidden || failed.is_transient()) {
            return Err(failed.into_app());
        }
        let wait = crate::backoff::jittered(retry.first_wait, retry.max_wait, tries);
        tracing::debug!(
            target: "rustango::sql",
            error = failed.exec_error().map(tracing::field::display),
            attempt = tries, attempts, ?wait,
            "atomic block lost a conflict; running it again"
        );
        // Not held across the wait: `E` need not be `Sync`.
        drop(failed);
        tokio::time::sleep(wait).await;
        tries += 1;
    }
}

/// Whether the running task is inside an [`atomic`] block on `pool`, so
/// ORM calls given `pool` run on its transaction. Also `true` for a block
/// that failed or ended early: calls there return
/// [`ExecError::AtomicAborted`] or [`ExecError::AtomicEndedEarly`].
#[must_use]
pub fn in_atomic(pool: &Pool) -> bool {
    in_block(pool)
}

/// How [`atomic_with`] begins a block. Built with its methods; the default
/// is what [`atomic`] does.
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct AtomicOptions {
    isolation: Option<Isolation>,
    settings: Vec<TxSetting>,
    /// Only a begin the caller asked for; `None` is the caller's default.
    begin: Option<Begin>,
    /// SQLite: when its running statement is interrupted.
    #[cfg(feature = "_dynmodels")]
    interrupt_at: Option<Instant>,
}

impl AtomicOptions {
    /// The options [`atomic`] uses.
    pub fn new() -> Self {
        Self::default()
    }

    /// The outermost transaction's isolation level.
    pub fn isolation(mut self, level: Isolation) -> Self {
        self.isolation = Some(level);
        self
    }

    /// A PG setting for the block's transaction only. The same name again
    /// replaces it: one statement sets them all, in no set order.
    pub fn setting(mut self, setting: TxSetting) -> Self {
        self.settings.retain(|s| s.name != setting.name);
        self.settings.push(setting);
        self
    }

    /// PG: a read-only transaction whose statements each stop after `limit`.
    /// MySQL and MariaDB take the limit in the query, `run_time_limit`.
    #[cfg(any(
        feature = "_dynmodels",
        all(feature = "admin", feature = "jobs-postgres")
    ))]
    pub(crate) fn read_only_within(mut self, limit: Duration) -> Self {
        self.settings.push(TxSetting {
            name: "transaction_read_only".to_owned(),
            value: "on".to_owned(),
        });
        self.each_within(limit)
    }

    /// PG: a transaction whose statements each stop after `limit`.
    #[cfg(any(
        feature = "_dynmodels",
        all(feature = "admin", feature = "jobs-postgres")
    ))]
    pub(crate) fn each_within(mut self, limit: Duration) -> Self {
        self.settings.push(TxSetting {
            name: "statement_timeout".to_owned(),
            value: limit.as_millis().to_string(),
        });
        self
    }

    /// SQLite: interrupt what runs in the block at `end`, also when its caller
    /// is gone. No effect on PG and MySQL.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn interrupt_at(mut self, end: Instant) -> Self {
        self.interrupt_at = Some(end);
        self
    }

    /// SQLite: begin with a plain `BEGIN`, so a block that only reads takes
    /// no write lock. Its first write after a read then fails at once with
    /// `SQLITE_BUSY` if another connection wrote meanwhile. No effect on PG
    /// and MySQL, whose `BEGIN` is always deferred.
    pub fn deferred(mut self) -> Self {
        self.begin = Some(Begin::Deferred);
        self
    }

    fn changes_the_begin(&self) -> bool {
        #[cfg(feature = "_dynmodels")]
        if self.interrupt_at.is_some() {
            return true;
        }
        self.isolation.is_some() || !self.settings.is_empty() || self.begin.is_some()
    }
}

/// A transaction isolation level for [`AtomicOptions::isolation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Isolation {
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl Isolation {
    /// The statement a PG transaction at this level begins with.
    #[cfg(feature = "postgres")]
    fn pg_begin(self) -> &'static str {
        match self {
            Self::ReadCommitted => "BEGIN ISOLATION LEVEL READ COMMITTED",
            Self::RepeatableRead => "BEGIN ISOLATION LEVEL REPEATABLE READ",
            Self::Serializable => "BEGIN ISOLATION LEVEL SERIALIZABLE",
        }
    }

    /// The same for MySQL: one statement, so a cancel cannot leave the level
    /// for the next borrower.
    #[cfg(feature = "mysql")]
    fn mysql_begin(self) -> &'static str {
        match self {
            Self::ReadCommitted => {
                "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; START TRANSACTION"
            }
            Self::RepeatableRead => {
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION"
            }
            Self::Serializable => "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; START TRANSACTION",
        }
    }
}

/// A PG setting set for one transaction, such as `app.account_id` for row
/// security policies. The name must be dotted (`prefix.name`, more dots
/// allowed), every part a plain identifier: that excludes the server's
/// undotted settings such as `search_path` and `role`, not extension ones.
#[derive(Clone)]
pub struct TxSetting {
    name: String,
    value: String,
}

/// The value may be an account id or a token: never logged.
impl fmt::Debug for TxSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TxSetting")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .finish()
    }
}

impl TxSetting {
    /// `name = value` for the block's transaction. The value is bound.
    ///
    /// # Errors
    /// [`ExecError::InvalidTxSetting`] unless `name` is dotted with every
    /// part a plain identifier.
    pub fn new(name: &str, value: impl Into<String>) -> Result<Self, ExecError> {
        let plain = name.contains('.') && name.split('.').all(crate::core::is_plain_identifier);
        if !plain {
            return Err(ExecError::InvalidTxSetting {
                name: name.to_owned(),
            });
        }
        Ok(Self {
            name: name.to_owned(),
            value: value.into(),
        })
    }
}

/// How a top-level SQLite block begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Begin {
    Deferred,
    Immediate,
}

/// Why a block failed. Kept apart until the caller gets it, so
/// [`atomic_retry`] sees the block's own error, such as a lost `COMMIT`.
enum Failed<E> {
    /// The closure's error.
    App(E),
    /// `BEGIN`, a savepoint, the state check or `COMMIT`.
    Block(ExecError),
}

impl<E> From<ExecError> for Failed<E> {
    fn from(e: ExecError) -> Self {
        Self::Block(e)
    }
}

impl<E: From<ExecError>> Failed<E> {
    fn into_app(self) -> E {
        match self {
            Self::App(e) => e,
            Self::Block(e) => e.into(),
        }
    }
}

impl<E: RetryError> Failed<E> {
    fn exec_error(&self) -> Option<&ExecError> {
        match self {
            Self::App(e) => e.exec_error(),
            Self::Block(e) => Some(e),
        }
    }

    fn is_transient(&self) -> bool {
        match self {
            Self::App(e) => e.is_transient(),
            Self::Block(e) => e.is_transient(),
        }
    }
}

/// The error of a framework block that may cancel itself: its reason, or
/// the database's error.
#[cfg(any(feature = "tenancy", feature = "jobs-postgres"))]
pub(crate) enum Cancel<R> {
    With(R),
    Db(ExecError),
}

#[cfg(any(feature = "tenancy", feature = "jobs-postgres"))]
impl<R> From<ExecError> for Cancel<R> {
    fn from(e: ExecError) -> Self {
        Self::Db(e)
    }
}

/// An app error [`atomic_retry`] can look into: it repeats a block only for
/// the database's conflict, so it must find the [`ExecError`] inside.
///
/// ```
/// use rustango::sql::{ExecError, RetryError};
///
/// enum OrderError {
///     OutOfStock,
///     Db(ExecError),
/// }
///
/// impl From<ExecError> for OrderError {
///     fn from(e: ExecError) -> Self {
///         Self::Db(e)
///     }
/// }
///
/// impl RetryError for OrderError {
///     fn exec_error(&self) -> Option<&ExecError> {
///         match self {
///             Self::Db(e) => Some(e),
///             Self::OutOfStock => None, // never run again
///         }
///     }
/// }
/// ```
pub trait RetryError: From<ExecError> {
    /// The database error this one carries; `None` is never retried.
    fn exec_error(&self) -> Option<&ExecError>;

    /// Whether another try can win. The default asks [`Self::exec_error`],
    /// and is right when every database error you hold is an [`ExecError`].
    ///
    /// Override it when a variant holds a database error in another type, for
    /// which `exec_error` answers `None`: a bare `sqlx::Error`, or an error
    /// that wraps one, such as `TenancyError`. Without it that deadlock is
    /// not retried. For an error with this trait, call its `is_transient`.
    fn is_transient(&self) -> bool {
        self.exec_error().is_some_and(ExecError::is_transient)
    }

    /// Whether the database is away. For the framework's error answers; not public API.
    #[doc(hidden)]
    fn __is_outage(&self) -> bool {
        self.exec_error().is_some_and(ExecError::is_outage)
    }

    /// Whether the database is busy or away, so a page answers `503`. For the
    /// add-on crates; not public API.
    #[cfg(any(feature = "_axum", feature = "_dynmodels", feature = "jobs"))]
    #[doc(hidden)]
    fn __is_try_later(&self) -> bool {
        let waits = self.exec_error().is_some_and(ExecError::is_lock_wait);
        waits || self.is_transient() || self.__is_outage()
    }
}

impl RetryError for ExecError {
    fn exec_error(&self) -> Option<&ExecError> {
        Some(self)
    }
}

/// How a block ends when its closure returns `Ok`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Commit,
    /// `testkit::db::with_rollback`: undo the writes, keep the value.
    Rollback,
    /// A failed request: undo the writes and keep the response, even when
    /// the block failed too.
    #[cfg_attr(not(feature = "_axum"), allow(dead_code))]
    Abandon,
}

/// An [`atomic`] block that always rolls back, so a nested `atomic` on
/// `pool` runs in a savepoint of it.
pub(crate) async fn rolled_back<F, T>(pool: &Pool, f: F) -> Result<T, ExecError>
where
    F: for<'tx> FnOnce(
        &'tx AtomicTx,
    ) -> Pin<Box<dyn Future<Output = Result<T, ExecError>> + Send + 'tx>>,
{
    run(pool, Begin::Deferred, AtomicOptions::new(), f, |_| {
        End::Rollback
    })
    .await
    .map_err(Failed::into_app)
}

/// `begin` is the SQLite begin when `opts` name none; `end` decides how a
/// block whose closure returned `Ok` ends.
async fn run<F, T, E>(
    pool: &Pool,
    begin: Begin,
    opts: AtomicOptions,
    f: F,
    end: impl FnOnce(&T) -> End,
) -> Result<T, Failed<E>>
where
    F: for<'tx> FnOnce(&'tx AtomicTx) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'tx>>,
{
    let id = PoolId::of(pool);
    let enclosing = current();
    let same_pool =
        iter::successors(enclosing.clone(), |b| b.enclosing.clone()).find(|b| b.pool.same(&id));
    match same_pool {
        // PG keeps a nested `set_config` past RELEASE; levels are refused.
        Some(_) if opts.changes_the_begin() => Err(ExecError::InAtomic {
            op: "an isolation level, setting or begin mode",
            reason: "it applies only when the outermost block begins",
        }
        .into()),
        Some(parent) => nested(parent, enclosing, f, end).await,
        None => {
            let begin = opts.begin.unwrap_or(begin);
            outermost(pool, id, enclosing, (begin, &opts), f, end).await
        }
    }
}

/// A write transaction at READ COMMITTED, outside any block.
#[cfg(feature = "tenancy")]
pub(super) async fn begin_read_committed(pool: &Pool) -> Result<PoolTx<'static>, ExecError> {
    let opts = AtomicOptions::new().isolation(Isolation::ReadCommitted);
    begin_block(pool, &opts, true).await
}

/// Begin the outermost block's transaction as `opts` say. Without a level or
/// settings it sends what it always did.
pub(super) async fn begin_block(
    pool: &Pool,
    opts: &AtomicOptions,
    immediate: bool,
) -> Result<PoolTx<'static>, ExecError> {
    super::refuse_in_migration_step()?;
    let settings = match opts.settings.len() {
        0 => None,
        n => Some(settings_sql(pool, n)?),
    };
    let mut tx = match (pool, opts.isolation) {
        #[cfg(feature = "postgres")]
        (Pool::Postgres(pg), Some(level)) => PoolTx::new(
            super::TxConn::Postgres(pg.begin_with(level.pg_begin()).await?),
            PoolId::of(pool),
        ),
        #[cfg(feature = "mysql")]
        (Pool::Mysql(my), Some(level)) => PoolTx::new(
            super::TxConn::Mysql(my.begin_with(level.mysql_begin()).await?),
            PoolId::of(pool),
        ),
        // SQLite is always serializable.
        // `run` found no block on `pool`: this is its outermost transaction.
        _ => super::tx::begin(pool, immediate).await?,
    };
    // `tx::begin` counts its own.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    if opts.isolation.is_some() && !matches!(pool.dialect().kind(), DialectKind::Sqlite) {
        crate::sql::query_counter::bump_begin();
    }
    if let Some(sql) = settings {
        super::raw_execute_tx(&sql, setting_binds(&opts.settings), &mut tx).await?;
    }
    Ok(tx)
}

/// The one statement setting `n` settings, or the dialect's refusal.
fn settings_sql(pool: &Pool, n: usize) -> Result<String, ExecError> {
    pool.dialect().set_tx_settings_sql(n).ok_or_else(|| {
        ExecError::Sql(crate::sql::SqlError::FeatureNotSupportedInDialect {
            feature: "set_config",
            dialect: pool.dialect().name(),
        })
    })
}

fn setting_binds(settings: &[TxSetting]) -> Vec<crate::core::SqlValue> {
    settings
        .iter()
        .flat_map(|s| [s.name.clone().into(), s.value.clone().into()])
        .collect()
}

async fn outermost<F, T, E>(
    pool: &Pool,
    id: PoolId,
    enclosing: Option<Arc<Block>>,
    begin: (Begin, &AtomicOptions),
    f: F,
    end: impl FnOnce(&T) -> End,
) -> Result<T, Failed<E>>
where
    F: for<'tx> FnOnce(&'tx AtomicTx) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'tx>>,
{
    let fatal = Arc::new(AtomicBool::new(false));
    // Only the outermost block on any pool takes SQLite's write lock at `BEGIN`.
    let immediate = begin.0 == Begin::Immediate && enclosing.is_none();
    let mut tx = begin_block(pool, begin.1, immediate).await?;
    let hook = Arc::clone(&fatal);
    tx.on_sqlite_rollback(move || hook.store(true, Ordering::SeqCst))
        .await
        .map_err(ExecError::from)?;
    #[cfg(feature = "_dynmodels")]
    if let Some(end) = begin.1.interrupt_at {
        tx.interrupt_sqlite_at(end, Arc::clone(&fatal))
            .await
            .map_err(ExecError::from)?;
    }
    let state = Arc::new(tokio::sync::Mutex::new(TxState {
        tx: Some(tx),
        depth: 0,
        poisoned: false,
        ended: false,
        retry_points: 0,
        points: Vec::new(),
    }));
    // The `PoolTx` never moves inside `state`, so its address identifies it.
    let tx_key = state
        .try_lock()
        .ok()
        .and_then(|g| g.tx.as_ref().map(|t| ptr::from_ref(t) as usize))
        .unwrap_or(0);
    let slot = Arc::new(Slot {
        state,
        cancelled: AtomicUsize::new(0),
        cancelled_point: Mutex::new(None),
        guards: AtomicUsize::new(0),
        claims: AtomicUsize::new(0),
        fatal,
        transient: AtomicBool::new(false),
        tx_key,
        sqlite_write_lock: immediate && pool.dialect().kind() == DialectKind::Sqlite,
    });
    let root = enclosing.is_none();
    let block = Arc::new(Block::new(id, Arc::clone(&slot), 0, enclosing));
    // Only the root block queues `outside_atomic` work.
    let survivors = root.then(|| Survivors(Arc::clone(&block)));
    let (out, released) = outermost_body(&block, &slot, f, end).await;
    // A guard carried out still holds the connection: `Drop` spawns the work.
    if let Some(s) = survivors.as_ref().filter(|_| released) {
        s.run().await;
    }
    out
}

async fn outermost_body<F, T, E>(
    block: &Arc<Block>,
    slot: &Arc<Slot>,
    f: F,
    end: impl FnOnce(&T) -> End,
) -> (Result<T, Failed<E>>, bool)
where
    F: for<'tx> FnOnce(&'tx AtomicTx) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'tx>>,
{
    let handle = AtomicTx {
        block: Arc::clone(block),
    };
    let res = BLOCK
        .scope(Some(Arc::clone(&block)), async { f(&handle).await })
        .await;
    let end = res.as_ref().ok().map(end);
    // A guard still held now was carried out of the block, e.g. by a
    // `Tenant` lending its connection: refuse; the drop rolls back.
    if slot.guards.load(Ordering::SeqCst) > 0 {
        let e = res
            .err()
            .map_or(ExecError::NestedAtomic.into(), Failed::App);
        return (Err(e), false);
    }
    // Waits for any background savepoint work, then rolls back a
    // cancelled nested block before deciding.
    let mut st = slot.state.lock().await;
    let settled = match end {
        // Everything rolls back: the block's state does not matter.
        Some(End::Abandon) => Ok(()),
        _ => match st.settle(&slot).await {
            Ok(()) if st.depth != 0 => Err(ExecError::AtomicAborted),
            // PG turns a COMMIT after a failed statement into a silent ROLLBACK.
            Ok(()) if end == Some(End::Commit) => st.check_open(&slot).await,
            other => other,
        },
    };
    let mut tx = st.tx.take().expect("atomic transaction is open");
    drop(st);
    tx.clear_sqlite_rollback().await;
    let block = Arc::clone(block);
    let res = res.map_err(Failed::App);
    let out = match res.and_then(|v| settled.map(|()| v).map_err(Failed::Block)) {
        Ok(v) if end == Some(End::Abandon) => {
            let _ = tx.rollback().await;
            Ok(v)
        }
        Ok(v) if end == Some(End::Rollback) => match tx.rollback().await {
            Ok(()) => Ok(v),
            Err(e) => Err(ExecError::from(e).into()),
        },
        Ok(v) => {
            // On its own task, so a caller dropped mid-COMMIT (a client
            // disconnect) cannot commit the data and skip the callbacks.
            in_background(async move {
                tx.commit().await?;
                block.committed.store(true, Ordering::SeqCst);
                let callbacks = block.take_callbacks();
                let work = BLOCK.sync_scope(Some(block), || run_callbacks(callbacks));
                run_after_commit(work).await;
                Ok(())
            })
            .await
            .map(|()| v)
            .map_err(Failed::Block)
        }
        Err(e) => {
            // Callbacks drop with `block`.
            let _ = tx.rollback().await;
            Err(e)
        }
    };
    (out, true)
}

/// Run the sync callbacks and hand back the async work.
fn run_callbacks(callbacks: Vec<Callback>) -> Vec<AfterCommit> {
    let mut work = Vec::new();
    for cb in callbacks {
        let cb = match cb {
            Callback::Sync(cb) => cb,
            Callback::Async(fut) => {
                work.push(fut);
                continue;
            }
        };
        // The data is committed: one panicking hook must not skip the rest.
        let run = panic::catch_unwind(AssertUnwindSafe(cb));
        if let Err(panic) = run {
            tracing::error!(
                target: "rustango::error",
                panic = panic_guard::panic_message(&*panic),
                "on_commit callback panicked"
            );
        }
    }
    work
}

/// Run `work` in order. The data is committed: a panic is logged and must
/// not skip the rest.
async fn run_after_commit(work: Vec<AfterCommit>) {
    for fut in work {
        let Err(e) = tokio::spawn(fut).await else {
            continue;
        };
        if let Ok(panic) = e.try_into_panic() {
            tracing::error!(
                target: "rustango::error",
                panic = panic_guard::panic_message(&*panic),
                "after-commit work panicked"
            );
        }
    }
}

/// Commit `tx`, then run `after` and wait for it, also when the caller is
/// dropped meanwhile. Inside an open [`atomic`] block on `pool` the work
/// waits for that block's commit.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) async fn commit_then(
    pool: &Pool,
    tx: super::WriteTx,
    after: Vec<AfterCommit>,
) -> Result<(), ExecError> {
    if after.is_empty() {
        return tx.commit().await;
    }
    match open_block_on(pool) {
        Some(block) => {
            tx.commit().await?;
            block.queue(after);
            Ok(())
        }
        None => {
            let after = after.into_iter().map(carrying).collect();
            in_background(async move {
                tx.commit().await?;
                run_after_commit(after).await;
                Ok(())
            })
            .await
        }
    }
}

/// Run `work` once the open [`atomic`] block on `pool` commits; with none
/// open, now.
#[cfg(feature = "signals")]
pub(crate) async fn run_when_committed(pool: &Pool, work: AfterCommit) {
    match open_block_on(pool) {
        Some(block) => block.queue([work]),
        None => work.await,
    }
}

/// `work` with the caller's task-locals: it runs on another task.
fn carrying(work: AfterCommit) -> AfterCommit {
    Box::pin(Inherited::capture().scope(work))
}

/// The innermost block on `pool` that has not committed yet.
fn open_block_on(pool: &Pool) -> Option<Arc<Block>> {
    block_on(pool).filter(|b| !b.committed.load(Ordering::SeqCst))
}

async fn nested<F, T, E>(
    parent: Arc<Block>,
    enclosing: Option<Arc<Block>>,
    f: F,
    end: impl FnOnce(&T) -> End,
) -> Result<T, Failed<E>>
where
    F: for<'tx> FnOnce(&'tx AtomicTx) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'tx>>,
{
    let slot = Arc::clone(&parent.slot);
    let guard = acquire(&slot).await?;
    let parent_depth = parent.depth;
    let depth = parent_depth + 1;
    let opening = Arc::new(Opening::default());
    // Armed before the SAVEPOINT is sent: a drop from here on is a cancel.
    let mut open = OpenSavepoint {
        slot: Arc::clone(&slot),
        depth,
        opening: Arc::clone(&opening),
        ending: false,
    };
    let (task_slot, task_opening) = (Arc::clone(&slot), Arc::clone(&opening));
    let claim = Claim::new(&slot);
    let opened = in_background(async move {
        let mut g = guard;
        // Only the innermost open block may open a child.
        if g.depth != parent_depth {
            return Err(ExecError::NestedAtomic);
        }
        g.savepoint("SAVEPOINT", depth).await?;
        g.depth = depth;
        task_opening.opened.store(true, Ordering::SeqCst);
        if task_opening.abandoned.load(Ordering::SeqCst) {
            mark_cancelled(&task_slot, depth);
        }
        Ok(())
    })
    .await;
    drop(claim);
    if let Err(e) = opened {
        open.ending = true;
        return Err(e.into());
    }
    let block = Arc::new(Block::new(
        parent.pool.clone(),
        Arc::clone(&slot),
        depth,
        enclosing,
    ));
    let handle = AtomicTx {
        block: Arc::clone(&block),
    };
    let res = BLOCK
        .scope(Some(Arc::clone(&block)), async { f(&handle).await })
        .await;
    let guard = match acquire(&slot).await {
        Ok(g) => g,
        // `open` is still armed: the next use rolls this savepoint back.
        Err(e) => return Err(res.err().map_or(e.into(), Failed::App)),
    };
    // From here the background task finishes the savepoint, callbacks
    // included, even if this future is dropped.
    open.ending = true;
    let end = res.as_ref().ok().map(end);
    let release = end == Some(End::Commit);
    let claim = Claim::new(&slot);
    let ended = in_background(async move {
        let mut g = guard;
        if g.depth != depth {
            g.poisoned = true;
            return Err(ExecError::AtomicAborted);
        }
        if release {
            g.savepoint("RELEASE SAVEPOINT", depth).await?;
            g.left(depth);
            let callbacks = block.take_callbacks();
            parent
                .callbacks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(callbacks);
            Ok(())
        } else {
            g.rollback_to(depth).await
        }
    })
    .await;
    drop(claim);
    // A block's own error wins over a failure to end its savepoint.
    let v = res.map_err(Failed::App)?;
    if end != Some(End::Abandon) {
        ended?;
    }
    Ok(v)
}

/// Sugar over [`atomic`] that wraps the body in `Box::pin(async move { … })`
/// so callers don't have to. Identical semantics:
///
/// ```ignore
/// rustango::atomic!(&pool, |tx| {
///     insert_tx(&q, &mut *tx.lock().await?).await?;
///     on_commit(|| spawn_email());
///     Ok::<_, ExecError>(())
/// })
/// .await?;
/// ```
#[macro_export]
macro_rules! atomic {
    ($pool:expr, |$tx:ident| $body:block) => {
        async {
            // Clone the pool into a local so it stays alive for the
            // full future, even when nested inside an outer `async
            // move` block (which would otherwise try to move the
            // caller's `pool` binding through this scope). `Pool` is
            // cheap-clone (Arc-based) so this is a zero-cost
            // ergonomic shim.
            let __rustango_atomic_pool = ::core::clone::Clone::clone($pool);
            $crate::sql::atomic(&__rustango_atomic_pool, |$tx| {
                ::std::boxed::Box::pin(async move { $body })
            })
            .await
        }
    };
}

/// Queue `f` to run after the outermost [`atomic`] block commits. If
/// that transaction, or an enclosing nested block, rolls back instead,
/// `f` is dropped unfired.
///
/// `f` is sync (`FnOnce() + Send + 'static`). For async work, spawn
/// from inside:
///
/// ```ignore
/// on_commit(|| {
///     tokio::spawn(async move { send_email().await });
/// });
/// ```
///
/// Calling `on_commit` **outside** an `atomic` scope is a programmer
/// error and panics with a clear message — flash-fail beats silently
/// dropping the callback into the void. Called from a callback after
/// the commit, it runs at once.
pub fn on_commit<F>(f: F)
where
    F: FnOnce() + Send + 'static,
{
    let block = current().unwrap_or_else(|| {
        panic!(
            "rustango::sql::on_commit called outside an `atomic` block — \
             the callback would never fire. Wrap the caller in \
             `atomic(&pool, |tx| async move {{ ... on_commit(...) ... }})`."
        );
    });
    queue_on(&block, f);
}

/// Run `f` once the open [`atomic`] block on `pool` commits, or now when
/// none is open: a write joined to that block is not committed before.
#[cfg(any(
    all(feature = "signals", feature = "sso"),
    feature = "jobs-postgres",
    feature = "cache",
    feature = "sse"
))]
pub(crate) fn after_commit_on<F>(pool: &Pool, f: F)
where
    F: FnOnce() + Send + 'static,
{
    match block_on(pool) {
        Some(block) => queue_on(&block, f),
        None => f(),
    }
}

/// [`on_commit`] on `block`: at once when it has committed.
fn queue_on<F>(block: &Block, f: F)
where
    F: FnOnce() + Send + 'static,
{
    if block.committed.load(Ordering::SeqCst) {
        f();
    } else {
        // It runs on the commit's own task: carry the caller's task-locals.
        let carried = Inherited::capture();
        block
            .callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Callback::Sync(Box::new(move || carried.sync_scope(f))));
    }
}

/// Returns the number of callbacks queued in the current `atomic`
/// block and the blocks around it. Useful for tests. Returns 0 when
/// called outside an `atomic` block.
#[must_use]
pub fn on_commit_pending() -> usize {
    iter::successors(current(), |b| b.enclosing.clone())
        .map(|b| {
            b.callbacks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len()
        })
        .sum()
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use crate::sql::pool::POOL_IDS_TAKEN;
    use std::cell::Cell;

    /// Outside a block a statement's route probes the task-local only.
    #[tokio::test]
    async fn no_block_takes_no_pool_clone() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let before = POOL_IDS_TAKEN.with(Cell::get);
        assert!(!super::in_block(&pool));
        assert!(super::join(&pool, super::Stmt::Plain).await.is_none());
        assert_eq!(POOL_IDS_TAKEN.with(Cell::get), before);
    }
}
