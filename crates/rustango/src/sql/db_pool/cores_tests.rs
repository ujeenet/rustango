//! A pool used from serve cores: threads with a runtime each.

use std::sync::atomic::AtomicBool;

use futures_util::future::join_all;

use super::*;
use crate::serve_core::TestCore;
use crate::sql::Pool;

async fn no_setup(_: &Pool) {}

/// `$case(&typed_pool)` on the pool's backend.
macro_rules! scenarios {
    ($($name:ident => $case:ident),* $(,)?) => {
        $(
            async fn $name(pool: &Pool) {
                match pool {
                    #[cfg(feature = "postgres")]
                    Pool::Postgres(p) => $case(p).await,
                    #[cfg(feature = "mysql")]
                    Pool::Mysql(p) => $case(p).await,
                    #[cfg(feature = "sqlite")]
                    Pool::Sqlite(p) => $case(p).await,
                }
            }
        )*
        crate::tri_dialect_test! {
            setup: no_setup,
            sqlite: file,
            scenarios: [$($name),*],
        }
    };
}

scenarios! {
    load_never_opens_past_the_max => load,
    reaping_never_opens_past_the_max => reaping,
    a_busy_core_gets_the_idle_cores_slots => busy_core,
    a_core_at_its_share_takes_from_busy_ones => churn,
    a_full_pool_times_out_on_a_core => timeout,
    an_ended_core_leaves_no_dead_connection => ended_core,
    a_small_pool_outlives_the_core_that_opened_it => small_pool,
    close_covers_every_slice => close,
    a_core_shares_the_waiting_with_the_main_runtime => main_waits,
    a_full_slice_takes_and_gives_nothing => full_slice,
}

/// Bounds every test: a lost permit shows as a failure, not as a hang.
const SOON: Duration = Duration::from_secs(20);

fn options<DB: Database>(max: u32) -> DbPoolOptions<DB> {
    DbPoolOptions::new()
        .max_connections(max)
        .acquire_timeout(Duration::from_secs(10))
}

/// A pool like `like`, and the most connections it ever had open at once.
fn watched<DB: Database>(like: &DbPool<DB>, o: DbPoolOptions<DB>) -> (DbPool<DB>, Arc<AtomicU32>) {
    let peak = Arc::new(AtomicU32::new(0));
    let shared: Arc<OnceLock<Weak<Shared<DB>>>> = Arc::default();
    let (seen, me) = (Arc::clone(&peak), Arc::clone(&shared));
    let pool = o
        .after_connect(move |_| {
            // `size` only grows right before a connect, so this sees each peak.
            if let Some(shared) = me.get().and_then(Weak::upgrade) {
                seen.fetch_max(shared.counts.size.load(Ordering::Acquire), Ordering::AcqRel);
            }
            Box::pin(async { Ok(()) })
        })
        .connect_lazy_with((*like.connect_options()).clone());
    let _ = shared.set(Arc::downgrade(&pool.shared));
    (pool, peak)
}

async fn query<DB: Database>(conn: &mut DbConn<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    conn.run_execute("SELECT 1").await.expect("a query");
}

/// `n` connections at once, each used.
async fn hold<DB: Database>(pool: DbPool<DB>, n: usize) -> Vec<DbConn<DB>>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let mut held = Vec::new();
    for i in 0..n {
        let mut conn = pool
            .acquire()
            .await
            .unwrap_or_else(|e| panic!("connection {i} of {n}: {e}"));
        query(&mut conn).await;
        held.push(conn);
    }
    held
}

/// Every slot is back and none was made or lost.
async fn all_slots_free<DB: Database>(pool: &DbPool<DB>) {
    let max = pool.options().get_max_connections() as usize;
    let free = || -> usize {
        pool.shared
            .slices()
            .map(|s| s.permits.available_permits())
            .sum()
    };
    let t = Instant::now();
    while free() != max && t.elapsed() < Duration::from_secs(8) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(free(), max, "free slots");
    let slots: usize = pool
        .shared
        .slices()
        .map(|s| s.slots.load(Ordering::Relaxed))
        .sum();
    assert_eq!(slots, max, "slots");
    for s in pool.shared.slices() {
        assert!(s.has_room(&s.lock_idle()), "more connections than slots");
    }
}

/// Clients on every core and on the main runtime, more than there are
/// connections, while the pool's own state changes under them.
async fn traffic<DB: Database>(pool: &DbPool<DB>, cores: &[TestCore], lasts: Duration)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let client = |n: u64| {
        let pool = pool.clone();
        async move {
            let end = Instant::now() + lasts;
            let mut i = n;
            while Instant::now() < end {
                i += 1;
                let mut conn = pool.acquire().await.expect("a waiter is served");
                query(&mut conn).await;
                match i % 7 {
                    // A long hold, a discard, a release that needs a ping.
                    0 => tokio::time::sleep(Duration::from_millis(5)).await,
                    1 => conn.close_on_drop(),
                    2 => _ = conn.deref_mut(),
                    _ => {}
                }
                drop(conn);
                if i % 5 == 0 {
                    tokio::time::sleep(Duration::from_millis(i % 40)).await;
                }
            }
        }
    };
    let on_cores: Vec<_> = cores
        .iter()
        .enumerate()
        .flat_map(|(c, core)| {
            // Uneven on purpose, so that slots move both ways.
            (0..4 + 12 * c as u64).map(move |n| core.run(client(n)))
        })
        .collect();
    let on_main: Vec<_> = (0..6).map(|n| tokio::spawn(client(n))).collect();
    let all = async {
        join_all(on_cores).await;
        for r in join_all(on_main).await {
            r.unwrap();
        }
    };
    tokio::time::timeout(lasts + SOON, all)
        .await
        .expect("every client finished");
}

/// The pool is in use, with idle connections, when the first core comes.
async fn load<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let (pool, peak) = watched(like, options(12).min_connections(9));
    let mut held = hold(pool.clone(), 9).await;
    held.truncate(3);
    let cores: Vec<_> = (0..3).map(|i| TestCore::start(i, 3)).collect();
    traffic(&pool, &cores, Duration::from_millis(1500)).await;
    drop(held);
    assert!(pool.shared.is_sliced());
    all_slots_free(&pool).await;
    let peak = peak.load(Ordering::Acquire);
    assert!((9..=12).contains(&peak), "{peak} connections open at once");
    pool.close().await;
}

/// The same with connections reaped, replaced and topped up all the time.
async fn reaping<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let o = options(9)
        .min_connections(9)
        .idle_timeout(Duration::from_millis(60))
        .max_lifetime(Duration::from_millis(200));
    let (pool, peak) = watched(like, o);
    drop(hold(pool.clone(), 9).await);
    let cores: Vec<_> = (0..2).map(|i| TestCore::start(i, 2)).collect();
    // Until a core splits the pool, a discarded connection closes without a
    // slot and may pass the max: count from when none of those is left.
    drop(cores[0].run(hold(pool.clone(), 1)).await);
    assert!(pool.shared.is_sliced());
    let t = Instant::now();
    while pool.size() as usize != pool.num_idle() {
        assert!(t.elapsed() < SOON, "discarded connections never closed");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    peak.store(0, Ordering::Release);
    // Longer than two ticks of the reaper.
    traffic(&pool, &cores, Duration::from_millis(3500)).await;
    all_slots_free(&pool).await;
    let peak = peak.load(Ordering::Acquire);
    assert!((1..=9).contains(&peak), "{peak} connections open at once");
    pool.close().await;
}

/// One core may use the whole pool while the others are idle, and gives a
/// share back when they are not.
async fn busy_core<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let (pool, peak) = watched(like, options(9));
    let cores: Vec<_> = (0..2).map(|i| TestCore::start(i, 2)).collect();
    // The others have used theirs, a moment ago.
    drop(cores[1].run(hold(pool.clone(), 3)).await);
    drop(hold(pool.clone(), 3).await);
    let work = cores[0].run(hold(pool.clone(), 9));
    let mut held = tokio::time::timeout(Duration::from_secs(5), work)
        .await
        .expect("all nine on one core");
    assert_eq!(pool.size(), 9);
    // Everything is taken: the other core gets what the first gives back.
    let work = cores[1].run(hold(pool.clone(), 2));
    tokio::time::sleep(Duration::from_millis(50)).await;
    held.truncate(6);
    let got = tokio::time::timeout(Duration::from_secs(5), work)
        .await
        .expect("the other core is served");
    assert_eq!(got.len(), 2);
    drop((held, got));
    all_slots_free(&pool).await;
    assert!(peak.load(Ordering::Acquire) <= 9);
    pool.close().await;
}

/// The other slices use every connection all the time, but only briefly: a
/// core whose own are held still gets one soon.
async fn churn<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let (pool, _) = watched(like, options(9));
    let cores: Vec<_> = (0..2).map(|i| TestCore::start(i, 2)).collect();
    let held = cores[0].run(hold(pool.clone(), 3)).await;
    let stop = Arc::new(AtomicBool::new(false));
    let brief = |pool: DbPool<DB>| {
        let stop = Arc::clone(&stop);
        async move {
            while !stop.load(Ordering::Acquire) {
                drop(hold(pool.clone(), 3).await);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    let other = cores[1].run(brief(pool.clone()));
    let main = tokio::spawn(brief(pool.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut slowest = Duration::ZERO;
    for _ in 0..3 {
        let t = Instant::now();
        let more = cores[0].run(hold(pool.clone(), 1)).await;
        slowest = slowest.max(t.elapsed());
        drop(more);
    }
    stop.store(true, Ordering::Release);
    other.await;
    main.await.unwrap();
    assert!(slowest < Duration::from_secs(2), "{slowest:?}");
    drop(held);
    all_slots_free(&pool).await;
    pool.close().await;
}

async fn timeout<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let o = options(6).acquire_timeout(Duration::from_millis(1500));
    let (pool, _) = watched(like, o);
    let core = TestCore::start(0, 2);
    let held = hold(pool.clone(), 6).await;
    let late = pool.clone();
    let (r, took) = core
        .run(async move {
            let t = Instant::now();
            (late.acquire().await.map(drop), t.elapsed())
        })
        .await;
    assert!(matches!(r, Err(Error::PoolTimedOut)), "{r:?}");
    assert!(
        took >= Duration::from_millis(1400) && took < Duration::from_secs(4),
        "{took:?}"
    );
    drop(held);
    all_slots_free(&pool).await;
    drop(core.run(hold(pool.clone(), 6)).await);
    pool.close().await;
}

/// The slots and connections of a core whose runtime ended, in the middle of
/// its work, serve the others again.
async fn ended_core<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let (pool, peak) = watched(like, options(9));
    let (first, second) = (TestCore::start(0, 2), TestCore::start(1, 2));
    drop(first.run(hold(pool.clone(), 4)).await);
    let mut held = first.run(hold(pool.clone(), 2)).await;
    // One comes back unchecked, as its core goes away.
    let _ = held[0].deref_mut();
    let cut = first.run(async move {
        let _held = held;
        std::future::pending::<()>().await;
    });
    first.end().await;
    drop(cut);
    let on_core = second.run(hold(pool.clone(), 9));
    drop(
        tokio::time::timeout(SOON, on_core)
            .await
            .expect("all nine on the other core"),
    );
    second.end().await;
    let on_main = hold(pool.clone(), 9);
    drop(
        tokio::time::timeout(SOON, on_main)
            .await
            .expect("all nine on the main runtime"),
    );
    assert!(peak.load(Ordering::Acquire) <= 9);
    all_slots_free(&pool).await;
    pool.close().await;
}

/// Too small to slice: its connection is opened on the main runtime, so it
/// goes on working when the core is gone. So does the pool's reaper.
async fn small_pool<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let (first, second) = (TestCore::start(0, 2), TestCore::start(1, 2));
    let opened = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&opened);
    let pool: DbPool<DB> = options(5)
        .idle_timeout(Duration::from_secs(2))
        .after_connect(move |_| {
            count.fetch_add(1, Ordering::AcqRel);
            Box::pin(async { Ok(()) })
        })
        .connect_lazy_with((*like.connect_options()).clone());
    drop(first.run(hold(pool.clone(), 1)).await);
    assert!(!pool.shared.is_sliced());
    first.end().await;
    drop(second.run(hold(pool.clone(), 1)).await);
    drop(hold(pool.clone(), 1).await);
    assert_eq!(opened.load(Ordering::Acquire), 1, "the connection was lost");
    let t = Instant::now();
    while pool.size() > 0 && t.elapsed() < Duration::from_secs(8) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(pool.size(), 0, "the reaper ended with the core");
    pool.close().await;
}

/// `close` reaches the idle connections of every slice, its waiters, and
/// waits for what is checked out.
async fn close<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let (pool, _) = watched(like, options(9));
    let cores: Vec<_> = (0..2).map(|i| TestCore::start(i, 2)).collect();
    drop(cores[0].run(hold(pool.clone(), 3)).await);
    drop(hold(pool.clone(), 2).await);
    assert_eq!((pool.num_idle(), pool.size()), (5, 5), "sums of the slices");
    let mut held = cores[1].run(hold(pool.clone(), 9)).await;
    let waits = pool.clone();
    let waiter = cores[0].run(async move { waits.acquire().await.map(drop) });
    tokio::time::sleep(Duration::from_millis(30)).await;
    held.truncate(1);
    let done = Arc::new(AtomicBool::new(false));
    let closing = tokio::spawn({
        let (pool, done) = (pool.clone(), Arc::clone(&done));
        async move {
            pool.close().await;
            done.store(true, Ordering::Release);
        }
    });
    let r = tokio::time::timeout(SOON, waiter).await.expect("answered");
    assert!(matches!(r, Ok(()) | Err(Error::PoolClosed)), "{r:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!done.load(Ordering::Acquire), "closed under a borrower");
    cores[1].run(async move { drop(held) }).await;
    tokio::time::timeout(SOON, closing)
        .await
        .expect("closed")
        .unwrap();
    assert_eq!((pool.num_idle(), pool.size()), (0, 0));
    let late = pool.clone();
    let r = cores[0]
        .run(async move { late.acquire().await.map(drop) })
        .await;
    assert!(matches!(r, Err(Error::PoolClosed)), "{r:?}");
}

/// A job on the main runtime gets a connection while the cores keep the
/// whole pool busy.
async fn main_waits<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let (pool, _) = watched(like, options(6));
    let cores: Vec<_> = (0..2).map(|i| TestCore::start(i, 2)).collect();
    let stop = Arc::new(AtomicBool::new(false));
    let busy: Vec<_> = (0..40)
        .map(|n| {
            let (pool, stop) = (pool.clone(), Arc::clone(&stop));
            cores[n % 2].run(async move {
                while !stop.load(Ordering::Acquire) {
                    let mut conn = pool.acquire().await.expect("a core's waiter is served");
                    query(&mut conn).await;
                }
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(400)).await;
    for _ in 0..5 {
        let job = hold(pool.clone(), 1);
        let held = tokio::time::timeout(Duration::from_secs(5), job).await;
        drop(held.expect("a job on the main runtime starved"));
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    stop.store(true, Ordering::Release);
    join_all(busy).await;
    all_slots_free(&pool).await;
    pool.close().await;
}

/// Every slot of the main slice has an idle connection: the top-up opens no
/// more there, and a slot that goes back unused is not given away.
async fn full_slice<DB: Database>(like: &DbPool<DB>)
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
{
    let o = options(9)
        .min_connections(9)
        .idle_ping_after(Duration::ZERO);
    let (pool, _) = watched(like, o);
    let core = TestCore::start(0, 2);
    let mut held = core.run(hold(pool.clone(), 2)).await;
    held.iter_mut().for_each(DbConn::close_on_drop);
    drop(held);
    all_slots_free(&pool).await;
    drop(hold(pool.clone(), 7).await);
    assert_eq!((pool.num_idle(), pool.size()), (7, 7));
    pool.shared.reap().await;
    all_slots_free(&pool).await;
    // A core waits, under its share.
    let waiter = Wanting::new(&pool.shared.cores.get().unwrap().wanting[1]);
    assert!(pool.try_acquire().is_none(), "handed out without its ping");
    drop(waiter);
    all_slots_free(&pool).await;
    pool.close().await;
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;
    use crate::sql::SqlitePool;
    use std::thread;

    /// An in-memory database is one database on every core, and outlives them.
    #[tokio::test]
    async fn an_in_memory_database_is_never_sliced() {
        let pool: SqlitePool = options(20).connect("sqlite::memory:").await.unwrap();
        let core = TestCore::start(0, 2);
        let on = pool.clone();
        core.run(async move {
            on.execute("CREATE TABLE t (v INT)").await.unwrap();
            let held = hold(on.clone(), 5).await;
            on.execute("INSERT INTO t VALUES (7)").await.unwrap();
            drop(held);
        })
        .await;
        assert!(!pool.shared.is_sliced());
        core.end().await;
        let v: i64 = sqlx::query_scalar("SELECT v FROM t")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(v, 7);
        pool.close().await;
    }

    /// A pool first used on a core: its checkpointer goes on without it.
    #[tokio::test]
    async fn the_checkpointer_outlives_the_core() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("w.db").display());
        let pool: SqlitePool = options(9)
            .checkpoint_plan(CheckpointPlan {
                period: Duration::from_millis(20),
                skip_below: 0,
                truncate_above: u64::MAX,
                idle_ticks: 1000,
            })
            .connect_lazy_with(crate::sql::pool::sqlite_connect_options(&url).unwrap());
        let core = TestCore::start(0, 2);
        drop(core.run(hold(pool.clone(), 1)).await);
        core.end().await;
        let stats = &pool.shared.wal.as_ref().unwrap().stats;
        let before = stats.passive.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(stats.passive.load(Ordering::Relaxed) > before);
        pool.close().await;
    }

    /// A reset that never ran, because the runtime is gone: the connection
    /// is closed, whatever its last query left it as.
    #[tokio::test]
    async fn a_reset_that_did_not_run_closes_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("r.db").display());
        let pool: SqlitePool = options(1).connect(&url).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        conn.run_execute("CREATE TEMP TABLE of_a_tenant (v INT)")
            .await
            .unwrap();
        let gone = thread::spawn(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.handle().clone()
        })
        .join()
        .unwrap();
        thread::spawn(move || {
            serve_core::join(serve_core::Core {
                index: 0,
                count: 1,
                main: gone,
            });
            #[cfg(feature = "tenancy")]
            drop(crate::sql::tenant_conn::TenantConn {
                pool: crate::sql::PoolId::of(
                    &DbPool {
                        shared: Arc::clone(&conn.pool),
                    }
                    .into(),
                ),
                inner: Some(conn),
                schema: None,
                reset: Some(|_| Box::pin(async { true })),
            });
            #[cfg(not(feature = "tenancy"))]
            reset_then_release(conn, |_| Box::pin(async { true }));
        })
        .join()
        .unwrap();
        assert!(
            pool.execute("SELECT v FROM of_a_tenant").await.is_err(),
            "the next borrower got the tenant's session"
        );
        pool.close().await;
    }
}
