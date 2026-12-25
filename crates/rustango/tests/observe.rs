//! What rustango tells an observer, and what it never tells one. The job link
//! on a real table is in `observe_jobs_tri.rs`.

#![cfg(all(
    feature = "admin",
    feature = "cache",
    feature = "config",
    feature = "email",
    feature = "hmac-auth",
    feature = "jobs-postgres",
    feature = "manage",
    feature = "runtime",
    feature = "scheduler",
    feature = "sqlite",
    feature = "storage",
    feature = "testkit"
))]

#[path = "support/observer.rs"]
mod observer;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use observer::{heard, listen, over, routers, until};
use rustango::cache::{self, BoxedCache, DatabaseCache, InMemoryCache, ScopedCache};
use rustango::email::{self, BoxedMailer, Email, InMemoryMailer};
use rustango::jobs::{
    InMemoryJobQueue, Job, JobCtx, JobError, JobQueue as _, JobRegistry as _, JobSink as _,
};
use rustango::observe::{self, End, InstallError};
use rustango::sql::Pool;
use rustango::storage::{self, BoxedStorage, InMemoryStorage, StorageRegistry};
use serde::{Deserialize, Serialize};
use tracing::Instrument as _;

const NOTHING: [&str; 0] = [];

fn ends() -> Vec<End> {
    heard().into_iter().filter_map(|h| h.end).collect()
}

#[tokio::test]
async fn the_first_observer_stays() {
    let _one = listen().await;
    assert_eq!(
        observe::install(observer::Recorder),
        Err(InstallError::AlreadyInstalled)
    );
}

// ------------------------------------------------------------------ Jobs, tasks

/// Fails, panics, fails for good; the good one sends the next.
#[derive(Serialize, Deserialize)]
struct Step(u32);

impl Job for Step {
    const NAME: &'static str = "step";
    fn retry_backoff(_: u32) -> Duration {
        Duration::from_millis(1)
    }
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("the queue calls run_with".into()))
    }
    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        assert_eq!(
            tracing::Span::current().metadata().map(|m| m.name()),
            Some("work"),
            "the run is inside its span"
        );
        match (self.0, ctx.attempt()) {
            (0, 1) => Err(JobError::Retryable("zzsecret".into())),
            (0, 2) => panic!("zzsecret"),
            (0, _) => Err(JobError::Fatal("zzsecret".into())),
            (1, _) => ctx
                .enqueue(&Self(2), rustango::jobs::Dispatch::now())
                .await
                .map(drop),
            _ => Ok(()),
        }
    }
}

#[tokio::test]
async fn each_run_of_a_job_is_told_with_its_sender_and_its_end() {
    let _one = listen().await;
    let queue = InMemoryJobQueue::with_workers(1);
    queue.register::<Step>().await;
    queue.start().await;
    async { queue.dispatch(&Step(0)).await.unwrap() }
        .instrument(tracing::info_span!("request"))
        .await;
    until("three tries", || over().len() == 3).await;
    // Nobody to link to, then a job that sends a job.
    queue.dispatch(&Step(1)).await.unwrap();
    until("two more", || over().len() == 5).await;
    queue.shutdown().await;

    let runs = heard();
    let what: Vec<&str> = runs.iter().map(|r| r.what.as_str()).collect();
    let tries = ["job step #1", "job step #2", "job step #3"];
    assert_eq!(what[..3], tries);
    assert_eq!(what[3..], ["job step #1"; 2]);
    let senders: Vec<_> = runs.iter().map(|r| r.sender.as_deref()).collect();
    let from_request = Some("request");
    assert_eq!(
        senders,
        [from_request, from_request, from_request, None, Some("work")]
    );
    assert_eq!(
        ends()[..3],
        [
            End::Failed("retryable"),
            End::Panicked,
            End::Failed("fatal")
        ]
    );
    assert!(matches!(ends()[3..], [End::Done(_), End::Done(_)]));
    assert!(runs.iter().all(|r| r.tenant.is_none()));
    assert!(!format!("{runs:?}").contains("zzsecret"));
}

/// A run the shutdown cuts off.
#[derive(Serialize, Deserialize)]
struct Endless;

impl Job for Endless {
    const NAME: &'static str = "endless";
    async fn run(&self) -> Result<(), JobError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_run_that_is_cut_off_says_so() {
    let _one = listen().await;
    let queue = InMemoryJobQueue::with_workers(1).shutdown_grace(Duration::from_millis(1));
    queue.register::<Endless>().await;
    queue.start().await;
    queue.dispatch(&Endless).await.unwrap();
    until("the start", || heard().len() == 1).await;
    queue.shutdown().await;
    assert_eq!(ends(), [End::Cancelled]);
}

#[tokio::test]
async fn each_tick_of_the_scheduler_is_a_task() {
    static BOOM: AtomicBool = AtomicBool::new(true);
    let _one = listen().await;
    let scheduler = rustango::scheduler::Scheduler::new();
    scheduler.every("sweep", Duration::from_millis(20), || async {
        assert!(!BOOM.swap(false, Ordering::SeqCst), "the first one");
    });
    let running = scheduler.start();
    until("two ticks", || over().len() >= 2).await;
    running.shutdown().await;
    assert!(over().iter().all(|w| w == "task sweep"));
    assert_eq!(ends()[0], End::Panicked);
    assert!(matches!(ends()[1], End::Done(_)));
}

// ------------------------------------------------------------------ Cache

async fn database_cache() -> BoxedCache {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let cache = DatabaseCache::new(pool, "observed_cache");
    cache.ensure_table().await.unwrap();
    Arc::new(cache)
}

#[tokio::test]
async fn one_cache_call_is_told_once_however_often_it_is_wrapped() {
    let _one = listen().await;
    let once = cache::observed(Arc::new(InMemoryCache::new()));
    let twice = cache::observed(once.clone());
    assert!(Arc::ptr_eq(&once, &twice));
    // A scope around an observed cache is observed already.
    let scoped = ScopedCache::new(once, "acme").boxed();
    let scoped = cache::observed(scoped);
    scoped.set("zzkey", "zzvalue", None).await.unwrap();
    assert_eq!(scoped.get("zzkey").await.unwrap().unwrap(), "zzvalue");
    assert!(scoped.get("zznone").await.unwrap().is_none());
    assert!(scoped.set("zzkey", "a\0b", None).await.is_err());
    assert_eq!(over(), ["cache set", "cache get", "cache get", "cache set"]);
    let facts: Vec<_> = ends()
        .into_iter()
        .map(|end| match end {
            End::Done(facts) => (facts.hit, facts.bytes),
            other => {
                assert_eq!(other, End::Failed("serialization"));
                (None, None)
            }
        })
        .collect();
    assert_eq!(
        facts,
        [
            (None, Some(7)),
            (Some(true), Some(7)),
            (Some(false), None),
            (None, None)
        ]
    );
    assert!(!format!("{:?}", heard()).contains("zz"));
}

/// What rustango's own checks ask a cache before they trust it.
#[tokio::test]
async fn an_observed_cache_still_says_what_it_is() {
    let _one = listen().await;
    assert!(cache::observed(Arc::new(InMemoryCache::new())).is_process_local());
    assert!(cache::observed(Arc::new(cache::NullCache)).stores_nothing());
    let database = cache::observed(database_cache().await);
    assert!(!database.is_process_local());
    assert!(database.as_database().is_some());
}

/// A cache is the same root with and without an observer: a stamp written
/// through one is seen through the other, and both share the kept values.
#[tokio::test]
async fn a_stamped_cache_knows_its_root_in_the_wrapper() {
    static LOADS: AtomicUsize = AtomicUsize::new(0);
    let _one = listen().await;
    for raw in [database_cache().await, Arc::new(InMemoryCache::new()) as _] {
        LOADS.store(0, Ordering::SeqCst);
        for root in [
            raw.clone(),
            cache::observed(raw.clone()),
            cache::observed(raw),
        ] {
            let values =
                cache::StampedCache::<u32>::new(root, "answers", 5, Duration::from_secs(60));
            let load = || async {
                LOADS.fetch_add(1, Ordering::SeqCst);
                Ok::<_, std::io::Error>(42)
            };
            assert_eq!(values.get_or_load("life", load).await.unwrap(), 42);
        }
        assert_eq!(LOADS.load(Ordering::SeqCst), 1, "loaded once for all three");
    }
}

/// A limit, a lockout, a nonce or a used token in a trace would tell who was
/// here, and an attacker would fill the traces.
#[tokio::test]
async fn the_security_stores_are_never_told() {
    use rustango::auth::account_lockout::{self, Lockout};
    use rustango::auth::hmac_auth::{sign_now, HmacAuthLayer};
    use rustango::auth::jti_store::{CacheJtiStore, JtiStore as _};
    use rustango::auth::login_throttle::{LoginLimits, LoginThrottle};
    use rustango::middleware::rate_limit_cache::{
        CacheRateLimitLayer, CacheRateLimitRouterExt as _,
    };
    use tower::ServiceExt as _;

    let _one = listen().await;
    let raw = cache::observed(database_cache().await);
    let cache = ScopedCache::new(raw, "app").boxed();
    let app = || Router::new().route("/", get(|| async { "ok" }));
    let ask = |app: Router, headers: Vec<(&'static str, String)>| async move {
        let mut request = axum::http::Request::get("/").header("host", "localhost");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let request = request.body(axum::body::Body::empty()).unwrap();
        app.oneshot(request).await.unwrap().status()
    };

    // For those that pick the app's cache themselves.
    assert!(cache::configure_shared(cache.clone()));
    account_lockout::shared().record_failure("eve").await;
    assert_eq!(over(), NOTHING, "the default lockout");

    let lockout = Lockout::new(cache.clone());
    lockout.record_failure("bob").await;
    assert_eq!(lockout.attempt_count("bob").await, 1, "it counted");
    assert_eq!(over(), NOTHING, "the lockout");

    let limits = CacheRateLimitLayer::new(cache.clone(), 1, Duration::from_secs(60))
        .key_by(rustango::middleware::rate_limit::KeyBy::Global);
    let limited = app().cache_rate_limit(limits);
    assert_eq!(ask(limited.clone(), vec![]).await, 200);
    assert_eq!(ask(limited, vec![]).await, 429);
    assert_eq!(over(), NOTHING, "the limit");

    let used = CacheJtiStore::new(cache.clone()).unwrap();
    let later = chrono::Utc::now().timestamp() + 600;
    assert!(used.mark_used("token", later).await.unwrap());
    assert!(used.is_used("token").await.unwrap());
    assert_eq!(over(), NOTHING, "the used tokens");

    let keys: rustango::auth::hmac_auth::KeyResolver =
        Arc::new(|id: &str| (id == "k").then(|| b"secret".to_vec()));
    let signed = app().layer(HmacAuthLayer::new(keys).nonce_store(cache.clone()));
    let (date, auth) = sign_now("k", b"secret", "GET", "localhost", "/", "", b"");
    let headers = || vec![("x-date", date.clone()), ("authorization", auth.clone())];
    assert_eq!(ask(signed.clone(), headers()).await, 200);
    assert_eq!(ask(signed, headers()).await, 401, "a replay");
    assert_eq!(over(), NOTHING, "the nonces");

    let throttle = LoginThrottle::with_cache(LoginLimits::default(), cache.clone());
    assert!(!throttle.is_process_local());
    let scope = rustango::auth::login_throttle::LoginScope::Admin;
    // With an address, so a good sign-in is remembered in the cache.
    let mut from = axum::http::Extensions::new();
    let address = std::net::SocketAddr::from(([203, 0, 113, 9], 1));
    from.insert(axum::extract::ConnectInfo(address));
    let headers = axum::http::HeaderMap::new();
    let client = rustango::auth::login_throttle::ClientIp::from_parts(&from, &headers);
    let attempt = throttle.begin(&scope, &client, "eve").await;
    attempt.expect("the first try").failed().await;
    let attempt = throttle.begin(&scope, &client, "eve").await;
    attempt.expect("the second try").succeeded().await;
    assert_eq!(over(), NOTHING, "the login limits");

    #[cfg(feature = "auth_flows")]
    {
        use rustango::auth::flows::{
            EmailVerification, LinkScope, MagicLink, PasswordReset, SingleDb,
        };
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let link = LinkScope::audience(SingleDb::new(&pool), "app");
        let (at, key, hour) = (
            "https://app.example.com/x",
            b"key",
            Duration::from_secs(3600),
        );
        let url = PasswordReset::issue(&link, at, 42, key, hour);
        let used = || PasswordReset::verify_single_use(&link, &url, key, &cache);
        assert_eq!(used().await.unwrap(), 42);
        assert!(used().await.is_err(), "used");
        let url = EmailVerification::issue(&link, at, 42, "zz@example.com", key, hour);
        let done = EmailVerification::verify_single_use(&link, &url, key, &cache).await;
        done.unwrap();
        let url = MagicLink::issue(&link, at, "zz@example.com", key, hour);
        let done = MagicLink::verify_single_use(&link, &url, key, &cache).await;
        done.unwrap();
        assert_eq!(over(), NOTHING, "the links that work once");
    }

    #[cfg(feature = "passkey")]
    {
        use rustango::auth::passkey::{open_challenge, seal_challenge, CeremonyPurpose};
        let purpose = CeremonyPurpose::Registration;
        let sealed = seal_challenge(b"challenge", purpose, b"eve", b"key");
        let open = || open_challenge(&sealed, purpose, b"key", &*cache);
        assert!(open().await.is_some());
        assert!(open().await.is_none(), "used");
        assert_eq!(over(), NOTHING, "the passkey challenges");
    }

    #[cfg(feature = "sessions")]
    {
        use rustango::auth::session_store::{Session, SessionStore};
        let sessions = SessionStore::new(cache.clone());
        let id = sessions.save(&Session::new()).await.unwrap();
        assert!(sessions.load(&id).await.unwrap().is_some());
        assert_eq!(over(), NOTHING, "the sessions");
    }

    // The control: the same cache in the app's own hands.
    let app_cache = cache::shared().unwrap();
    app_cache.get("anything").await.unwrap();
    assert_eq!(over(), ["cache get"]);
}

#[tokio::test]
async fn a_cache_of_the_settings_is_observed() {
    let _one = listen().await;
    let settings = rustango::config::CacheSettings::default();
    let caches = [
        cache::from_settings(&settings),
        cache::from_settings_async(&settings).await.unwrap(),
    ];
    for cache in caches {
        cache.exists("k").await.unwrap();
    }
    assert_eq!(over(), ["cache exists"; 2], "each once");
}

// ------------------------------------------------------------------ Files, mail

#[tokio::test]
async fn a_disk_of_a_registry_is_observed_once() {
    let _one = listen().await;
    let raw: BoxedStorage = Arc::new(InMemoryStorage::new());
    let disks = StorageRegistry::new()
        .set("a", raw.clone())
        .set("b", storage::observed(raw));
    let disk = disks.disk("a").unwrap();
    disk.save("zzname", b"12345").await.unwrap();
    assert_eq!(
        disks.disk("b").unwrap().load("zzname").await.unwrap(),
        b"12345"
    );
    // A missing file is an answer.
    assert!(disk.load("zznone").await.is_err());
    assert!(disk.save("../zzup", b"x").await.is_err());
    assert_eq!(
        over(),
        [
            "storage save",
            "storage load",
            "storage load",
            "storage save"
        ]
    );
    let ends = ends();
    assert!(matches!(ends[1], End::Done(f) if f.hit == Some(true) && f.bytes == Some(5)));
    assert!(matches!(ends[2], End::Done(f) if f.hit == Some(false)));
    assert_eq!(ends[3], End::Failed("invalid_path"));
    assert!(!format!("{:?}", heard()).contains("zz"));
}

#[tokio::test]
async fn a_mail_is_told_once_also_one_the_allow_list_refuses() {
    let _one = listen().await;
    let raw: BoxedMailer = Arc::new(InMemoryMailer::new());
    let once = email::observed(raw);
    assert!(Arc::ptr_eq(&once, &email::observed(once.clone())));
    assert!(once.is_process_local());
    let settings: rustango::config::MailSettings = serde_json::from_value(serde_json::json!({
        "backend": "memory", "allow_recipients": ["*@example.com"]
    }))
    .unwrap();
    let mailer = email::from_settings(&settings).unwrap();
    let mail = |to: &str| {
        let mail = Email::new().subject("zzsubject").body("12345");
        mail.from("shop@example.com").to(to)
    };
    mailer.send(&mail("zzann@example.com")).await.unwrap();
    assert!(mailer.send(&mail("zzeve@elsewhere.org")).await.is_err());
    assert_eq!(over(), ["email 5", "email 5"]);
    assert_eq!(ends()[1], End::Failed("recipient_not_allowed"));
    assert!(!format!("{:?}", heard()).contains("zz"));
}

// ------------------------------------------------------------------ Routes

/// The app's own routers, each once, and not the admin.
#[tokio::test]
async fn each_router_of_the_app_is_observed_once_and_the_admin_is_not() {
    let _one = listen().await;
    let router = || Router::new().route("/x", get(|| async { "ok" }));
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let cli = || {
        rustango::manage::Cli::new()
            .api(router())
            .nest_with("/admin/", move |_| router())
            .nest_with("/office", move |_| router())
    };
    drop(cli().__served_router(pool.clone()).unwrap());
    assert_eq!(routers(), 2, "the api and /office");

    let _one = {
        drop(_one);
        listen().await
    };
    let mut settings = rustango::config::Settings::default();
    settings.admin.url_prefix = Some("/office/".into());
    let moved = cli().with_settings(&settings);
    drop(moved.__served_router(pool.clone()).unwrap());
    assert_eq!(routers(), 2, "the api and /admin");

    let _one = {
        drop(_one);
        listen().await
    };
    drop(rustango::server::AppBuilder::from_pool(pool).api(router()));
    assert_eq!(routers(), 1);
}

#[cfg(feature = "tenancy")]
#[tokio::test]
async fn each_router_of_a_tenancy_server_is_observed() {
    use rustango::sql::sqlx::Sqlite;
    let _one = listen().await;
    let router = || Router::new().route("/x", get(|| async { "ok" }));
    let url = "sqlite::memory:";
    let registry = rustango::sql::SqlitePool::connect(url).await.unwrap();
    let server = rustango::server::Builder::<Sqlite>::from_pool(registry, url, "localhost");
    let server = server.api(router());
    assert_eq!(routers(), 1, "the api");
    let server = server.auth_routes(router());
    assert_eq!(routers(), 2, "the login pages of the app");
    drop(server.unresolved_tenant(router()));
    assert_eq!(routers(), 3, "the pages without a tenant");
}
