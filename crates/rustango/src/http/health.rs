//! Health check endpoints — `/health` (liveness) and `/ready` (readiness).
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::http::health::health_router;
//! use axum::Router;
//!
//! let app = Router::new()
//!     .merge(health_router(pool.clone()))
//!     .route("/api/posts", ...);
//! ```
//!
//! ## Endpoints
//!
//! - **`GET /health`** returns `200 OK`. It only shows that the process
//!   is alive. With [`HealthRouter::live_check`](crate::http::health::HealthRouter::live_check) it returns `503` once
//!   your check says no.
//! - **`GET /ready`** pings the database with `SELECT 1` and runs any
//!   probes you added. It returns `200 OK` only if all of them pass,
//!   and `503` otherwise. When every pool connection is busy within
//!   30 seconds of a passed ping, the database counts as up and the
//!   ping is skipped.
//!
//! Each probe has its own timeout, 5 seconds by default, so one slow
//! service cannot hold up the whole handler. Set [`HealthRouter::timeout`]
//! below your orchestrator's probe timeout. The response reports
//! each probe's latency, so you can see it getting slower over time.
//!
//! ## Custom checks
//!
//! Add additional checks (Redis, S3, external APIs) via [`HealthRouter::check`]:
//!
//! ```ignore
//! use rustango::http::health::HealthRouter;
//!
//! let app = HealthRouter::new(pool.clone())
//!     .timeout(Duration::from_secs(2))
//!     .check("redis", || async {
//!         redis_ping().await.map_err(|e| e.to_string())
//!     })
//!     .into_router();
//! ```
//!
//! ## Built-in probes
//!
//! - [`HealthRouter::tcp_probe`] opens a TCP connection.
//! - [`HealthRouter::cache_probe`] writes and reads a cache key.
//!   Needs the `cache` feature.
//! - [`HealthRouter::http_probe`] GETs a URL and wants a 2xx. Needs
//!   the `http-client` feature.
//!
//! A failing check's error text is logged, not sent: it can name
//! hosts, ports or DB users. [`HealthRouter::show_errors`] puts it in
//! the body, for an endpoint only operators reach.
//!
//! ## Sample response
//!
//! ```json
//! {
//!   "status": "ok",
//!   "checks": {
//!     "database": { "status": "ok", "latency_ms": 4 },
//!     "redis":    { "status": "ok", "latency_ms": 2 }
//!   }
//! }
//! ```
//!
//! [`HealthRouter::check`]: crate::http::health::HealthRouter::check
//! [`HealthRouter::timeout`]: crate::http::health::HealthRouter::timeout
//! [`HealthRouter::show_errors`]: crate::http::health::HealthRouter::show_errors
//! [`HealthRouter::tcp_probe`]: crate::http::health::HealthRouter::tcp_probe
//! [`HealthRouter::cache_probe`]: crate::http::health::HealthRouter::cache_probe
//! [`HealthRouter::http_probe`]: crate::http::health::HealthRouter::http_probe

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::sql::Pool;

/// A health check. It returns `Ok(())` when healthy and
/// `Err(message)` when not. Its name appears in the JSON response.
pub type CheckFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

/// Builder for the health router.
pub struct HealthRouter {
    pool: Pool,
    /// `(name, target, check)`. `target` is the address or URL the
    /// probe reaches for. A timeout is raised outside the probe, so
    /// without this the message would only say "timed out after
    /// 500ms" and never say what it was talking to.
    extra_checks: Vec<(String, Option<String>, CheckFn)>,
    per_check_timeout: Duration,
    /// Whether the built-in `database` probe runs. Turn it off to
    /// register your own with a different query.
    include_db_probe: bool,
    /// Put each failing check's error text in the body. Off: it is logged only.
    show_errors: bool,
    /// How long one `/ready` answer is reused. See [`Self::ready_cache`].
    ready_cache: Duration,
    /// Asked by `/health`; `None` is always alive.
    live: Option<LiveFn>,
    /// Leave the per-check map out of the `/ready` body.
    status_only: bool,
}

/// Whether the process still does its work. See [`HealthRouter::live_check`].
type LiveFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// One `/ready` answer and when it was made.
type ReadyAnswer = Option<(Instant, StatusCode, Value)>;

#[derive(Clone)]
struct HealthState {
    pool: Pool,
    extra_checks: Arc<Vec<(String, Option<String>, CheckFn)>>,
    per_check_timeout: Duration,
    include_db_probe: bool,
    show_errors: bool,
    /// When the last `SELECT 1` passed: a busy pool counts as up only shortly after.
    last_ping_ok: Arc<std::sync::Mutex<Option<Instant>>>,
    ready_cache: Duration,
    /// Held while the checks run, so concurrent probes share one run.
    last_ready: Arc<tokio::sync::Mutex<ReadyAnswer>>,
    live: Option<LiveFn>,
    status_only: bool,
}

/// How long a passed ping lets a fully busy pool count as up.
const BUSY_POOL_GRACE: Duration = Duration::from_secs(30);

impl HealthRouter {
    /// Health router with the default `/health` and `/ready` routes.
    /// `/ready` pings the pool with `SELECT 1`, which every backend
    /// accepts. Each check may take up to 5 seconds.
    #[must_use]
    pub fn new(pool: impl Into<Pool>) -> Self {
        Self {
            pool: pool.into(),
            extra_checks: Vec::new(),
            per_check_timeout: Duration::from_secs(5),
            include_db_probe: true,
            show_errors: false,
            ready_cache: Duration::from_secs(1),
            live: None,
            status_only: false,
        }
    }

    /// Make `/health` answer `503` while `alive` returns `false`, so the
    /// orchestrator restarts a process that answers but no longer works.
    /// It runs on every probe: read a flag or a clock, no I/O. Never ask a
    /// database here, or one outage restarts every replica.
    #[must_use]
    pub fn live_check(mut self, alive: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.live = Some(Arc::new(alive));
        self
    }

    /// Answer `/ready` with the overall status only: no check names.
    #[cfg_attr(not(feature = "manage"), allow(dead_code))]
    pub(crate) fn status_only(mut self) -> Self {
        self.status_only = true;
        self
    }

    /// Reuse one `/ready` answer for `d` (default 1 second), so a flood of
    /// probes runs the checks once per `d`. `Duration::ZERO` runs them every time.
    #[must_use]
    pub fn ready_cache(mut self, d: Duration) -> Self {
        self.ready_cache = d;
        self
    }

    /// Put each failing check's error in the `/ready` body. Errors can
    /// name hosts, ports and DB users, so only for a private endpoint.
    #[must_use]
    pub fn show_errors(mut self) -> Self {
        self.show_errors = true;
        self
    }

    /// Change the per-check timeout. A lower value reports failure
    /// sooner; a higher one tolerates a slow service. Keep the total
    /// below the probe timeout, which is 1 second on Kubernetes by default.
    #[must_use]
    pub fn timeout(mut self, t: Duration) -> Self {
        self.per_check_timeout = t;
        self
    }

    /// Turn off the built-in `database` probe. Use it when you have
    /// your own, or when the pool is not meant to be ready, as in a
    /// test.
    #[must_use]
    pub fn skip_db_probe(mut self) -> Self {
        self.include_db_probe = false;
        self
    }

    /// Add a check that `/ready` runs.
    ///
    /// `name` appears in the JSON. `check` returns `Ok(())` or
    /// `Err(message)`. A message over 200 characters is cut short.
    #[must_use]
    pub fn check<F, Fut>(mut self, name: &str, check: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        let boxed: CheckFn = Arc::new(move || Box::pin(check()));
        self.extra_checks.push((name.to_owned(), None, boxed));
        self
    }

    /// Like [`Self::check`], but also names what the probe reaches
    /// for, so a timeout message can say where it was going.
    fn check_with_target<F, Fut>(mut self, name: &str, target: String, check: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        let boxed: CheckFn = Arc::new(move || Box::pin(check()));
        self.extra_checks
            .push((name.to_owned(), Some(target), boxed));
        self
    }

    /// Probe that opens a TCP connection to `addr`, then closes it.
    /// `addr` is anything `tokio::net::TcpStream::connect` takes, such
    /// as `"redis.svc:6379"`. Use it for a service with no HTTP
    /// health endpoint.
    #[must_use]
    pub fn tcp_probe(self, name: &str, addr: impl Into<String>) -> Self {
        let addr = addr.into();
        let target = addr.clone();
        self.check_with_target(name, target, move || {
            let addr = addr.clone();
            async move {
                tokio::net::TcpStream::connect(&addr)
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("{addr}: {e}"))
            }
        })
    }

    /// Probe that writes a value to the
    /// [`Cache`](crate::cache::Cache) and reads it back. It catches
    /// both a dead connection and a bad read-after-write.
    #[cfg(feature = "cache")]
    #[must_use]
    pub fn cache_probe(self, name: &str, cache: crate::cache::BoxedCache) -> Self {
        let probe_name = name.to_owned();
        self.check(name, move || {
            let cache = cache.clone();
            let probe_name = probe_name.clone();
            async move {
                // One key per probe run: overlapping probes on a shared
                // cache (replicas, k8s + LB) must not read each other's.
                let value = uuid::Uuid::new_v4().simple().to_string();
                let key = format!("rustango:health:{probe_name}:{value}");
                cache
                    .set(&key, &value, Some(Duration::from_secs(10)))
                    .await
                    .map_err(|e| format!("set: {e}"))?;
                let got = cache
                    .get(&key)
                    .await
                    .map_err(|e| format!("get: {e}"))?
                    .ok_or_else(|| "set succeeded but get returned None".to_owned())?;
                if got != value {
                    return Err(format!(
                        "read-after-write mismatch: wrote {value}, read {got}"
                    ));
                }
                let _ = cache.delete(&key).await;
                Ok(())
            }
        })
    }

    /// Probe that sends a GET with
    /// [`HttpClient`](crate::http::http_client::HttpClient) and wants a 2xx
    /// or 3xx: a redirect (e.g. to a login page) still means the target is up.
    #[cfg(feature = "http-client")]
    #[must_use]
    pub fn http_probe(
        self,
        name: &str,
        client: crate::http::http_client::HttpClient,
        url: impl Into<String>,
    ) -> Self {
        let url = url.into();
        let label = probe_label(&url);
        self.check(name, move || {
            let client = client.clone();
            let url = url.clone();
            let label = label.clone();
            async move {
                let resp = client
                    .get(url.as_str())
                    .send()
                    .await
                    .map_err(|e| format!("{label}: {e}"))?;
                let status = resp.status();
                if status.is_success() || status.is_redirection() {
                    Ok(())
                } else {
                    Err(format!("{label}: status {status}"))
                }
            }
        })
    }

    /// Build the axum router.
    #[must_use]
    pub fn into_router(self) -> Router {
        let state = HealthState {
            pool: self.pool,
            extra_checks: Arc::new(self.extra_checks),
            per_check_timeout: self.per_check_timeout,
            include_db_probe: self.include_db_probe,
            show_errors: self.show_errors,
            last_ping_ok: Arc::default(),
            ready_cache: self.ready_cache,
            last_ready: Arc::default(),
            live: self.live,
            status_only: self.status_only,
        };
        Router::new()
            .route(PROBE_PATHS[0], get(handle_live))
            .route(PROBE_PATHS[1], get(handle_ready))
            .with_state(state)
    }
}

/// Where [`HealthRouter::into_router`] mounts liveness and readiness.
pub(crate) const PROBE_PATHS: [&str; 2] = ["/health", "/ready"];

/// `true` for exactly the paths the health router serves, so the outer
/// layers can let probes through without exempting a subtree.
pub(crate) fn is_probe_path(path: &str) -> bool {
    PROBE_PATHS.contains(&path)
}

/// `url` for errors and logs: no userinfo, query or fragment.
#[cfg(feature = "http-client")]
fn probe_label(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => {
            let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
            format!(
                "{}://{}{port}{}",
                u.scheme(),
                u.host_str().unwrap_or(""),
                u.path()
            )
        }
        Err(_) => "<invalid url>".to_owned(),
    }
}

/// Shorthand for `HealthRouter::new(pool).into_router()`.
#[must_use]
pub fn health_router(pool: impl Into<Pool>) -> Router {
    HealthRouter::new(pool).into_router()
}

async fn handle_live(State(state): State<HealthState>) -> Response {
    let (code, status) = if state.live.as_ref().is_none_or(|alive| alive()) {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "error")
    };
    (code, Json(json!({ "status": status }))).into_response()
}

async fn handle_ready(State(state): State<HealthState>) -> Response {
    if state.ready_cache.is_zero() {
        let (status, body) = run_ready(&state).await;
        return (status, Json(body)).into_response();
    }
    let mut last = state.last_ready.lock().await;
    if let Some((at, status, body)) = last.as_ref() {
        if at.elapsed() < state.ready_cache {
            return (*status, Json(body.clone())).into_response();
        }
    }
    let (status, body) = run_ready(&state).await;
    *last = Some((Instant::now(), status, body.clone()));
    (status, Json(body)).into_response()
}

/// Run every readiness check: the status and the JSON body.
async fn run_ready(state: &HealthState) -> (StatusCode, Value) {
    let mut checks = serde_json::Map::new();
    let mut all_ok = true;

    if state.include_db_probe {
        let pool = state.pool.clone();
        let last_ok = state.last_ping_ok.clone();
        let outcome = run_with_timeout(state.per_check_timeout, None, async move {
            // Every connection busy right after a passed ping: queuing
            // behind them would fail every replica in a spike. Later, a
            // hung database could look the same, so ping.
            let recent = last_ok
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some_and(|at| at.elapsed() < BUSY_POOL_GRACE);
            if recent && pool.is_saturated() {
                return Ok(());
            }
            // Postgres, MySQL and SQLite all accept `SELECT 1`, and
            // the Pool enum dispatches it, so no per-dialect SQL.
            crate::sql::raw_execute_pool("SELECT 1", Vec::new(), &pool)
                .await
                .map_err(|e| e.to_string())?;
            *last_ok
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
            Ok(())
        })
        .await;
        if record(&mut checks, "database", outcome, state.show_errors) {
            all_ok = false;
        }
    }

    for (name, target, check) in state.extra_checks.iter() {
        let outcome = run_with_timeout(state.per_check_timeout, target.as_deref(), check()).await;
        if record(&mut checks, name, outcome, state.show_errors) {
            all_ok = false;
        }
    }

    let mut body = json!({ "status": if all_ok { "ok" } else { "error" } });
    if !state.status_only {
        body["checks"] = Value::Object(checks);
    }
    let status = if all_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, body)
}

/// Run `fut` under `timeout` and record how long it took.
///
/// `target` goes into the timeout message. A probe's own error names
/// its target already, but the timeout is raised out here, where only
/// the future is in scope. Without `target` an operator would read
/// "timed out after 500ms" and learn nothing about where.
///
/// This matters in practice: connecting to a closed port is refused
/// on Linux and macOS but times out on Windows.
async fn run_with_timeout<F>(
    timeout: Duration,
    target: Option<&str>,
    fut: F,
) -> (Result<(), String>, Duration)
where
    F: Future<Output = Result<(), String>>,
{
    let start = Instant::now();
    let outcome = match tokio::time::timeout(timeout, fut).await {
        Ok(r) => r,
        Err(_) => Err(match target {
            Some(t) => format!("{t}: timed out after {}ms", timeout.as_millis()),
            None => format!("timed out after {}ms", timeout.as_millis()),
        }),
    };
    (outcome, start.elapsed())
}

/// Add one check result to the response map. Returns `true` when the
/// check failed, so the caller can clear the overall status.
fn record(
    checks: &mut serde_json::Map<String, Value>,
    name: &str,
    (outcome, elapsed): (Result<(), String>, Duration),
    show_errors: bool,
) -> bool {
    let latency_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let (status_str, error_field) = match outcome {
        Ok(()) => ("ok", None),
        Err(e) => {
            tracing::warn!(target: "rustango::error", check = name, error = %e, "readiness check failed");
            ("error", show_errors.then(|| truncate(&e, 200)))
        }
    };
    let mut entry = serde_json::Map::new();
    entry.insert("status".into(), Value::String(status_str.into()));
    entry.insert("latency_ms".into(), Value::Number(latency_ms.into()));
    if let Some(err) = error_field {
        entry.insert("error".into(), Value::String(err));
    }
    checks.insert(name.to_owned(), Value::Object(entry));
    matches!(status_str, "error")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn lazy_pool() -> Pool {
        // Gate on whichever backend the test profile picked. The
        // health router itself works on all three.
        #[cfg(feature = "postgres")]
        {
            return Pool::Postgres(
                crate::sql::PgPoolOptions::new()
                    .max_connections(1)
                    .connect_lazy("postgres://localhost:1/none")
                    .unwrap(),
            );
        }
        #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
        {
            return Pool::Sqlite(
                crate::sql::SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect_lazy("sqlite::memory:")
                    .unwrap(),
            );
        }
        #[cfg(all(feature = "mysql", not(feature = "postgres"), not(feature = "sqlite")))]
        {
            return Pool::Mysql(
                crate::sql::MySqlPoolOptions::new()
                    .max_connections(1)
                    .connect_lazy("mysql://root@localhost:1/none")
                    .unwrap(),
            );
        }
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn health_endpoint_always_returns_ok() {
        let app = HealthRouter::new(lazy_pool()).skip_db_probe().into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let v = body_json(resp).await;
        assert_eq!(v["status"], "ok");
    }

    #[tokio::test]
    async fn ready_passes_with_only_passing_extra_checks() {
        let app = HealthRouter::new(lazy_pool())
            .skip_db_probe()
            .show_errors()
            .check("always_ok", || async { Ok(()) })
            .into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let v = body_json(resp).await;
        assert_eq!(v["status"], "ok");
        assert_eq!(v["checks"]["always_ok"]["status"], "ok");
        // latency_ms must be present + numeric.
        assert!(v["checks"]["always_ok"]["latency_ms"].is_number());
    }

    /// Probes inside `ready_cache` reuse one run; `ZERO` runs every time.
    #[tokio::test]
    async fn ready_answers_are_cached_briefly() {
        for (cache, runs) in [(Duration::from_secs(60), 1), (Duration::ZERO, 3)] {
            let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = Arc::clone(&count);
            let app = HealthRouter::new(lazy_pool())
                .skip_db_probe()
                .ready_cache(cache)
                .check("counted", move || {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { Ok(()) }
                })
                .into_router();
            for _ in 0..3 {
                let req = Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap();
                assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 200);
            }
            assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), runs);
        }
    }

    #[tokio::test]
    async fn ready_returns_503_when_one_check_fails() {
        let app = HealthRouter::new(lazy_pool())
            .skip_db_probe()
            .show_errors()
            .check("ok", || async { Ok(()) })
            .check("broken", || async { Err("nope".into()) })
            .into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 503);
        let v = body_json(resp).await;
        assert_eq!(v["status"], "error");
        assert_eq!(v["checks"]["broken"]["status"], "error");
        assert_eq!(v["checks"]["broken"]["error"], "nope");
        assert_eq!(v["checks"]["ok"]["status"], "ok");
    }

    #[tokio::test]
    async fn slow_check_is_killed_by_timeout() {
        let app = HealthRouter::new(lazy_pool())
            .skip_db_probe()
            .show_errors()
            .timeout(Duration::from_millis(50))
            .check("slow", || async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(())
            })
            .into_router();
        let start = std::time::Instant::now();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(resp.status(), 503);
        assert!(
            elapsed < Duration::from_millis(500),
            "timeout didn't fire — took {elapsed:?}"
        );
        let v = body_json(resp).await;
        assert_eq!(v["checks"]["slow"]["status"], "error");
        assert!(v["checks"]["slow"]["error"]
            .as_str()
            .unwrap()
            .contains("timed out"));
    }

    #[tokio::test]
    async fn skip_db_probe_omits_database_check() {
        let app = HealthRouter::new(lazy_pool()).skip_db_probe().into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v = body_json(resp).await;
        assert!(v["checks"].get("database").is_none());
    }

    /// Every connection busy serving is ready, not a probe queued past its timeout.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn ready_when_every_connection_is_busy() {
        let sqlite = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let app = HealthRouter::new(Pool::Sqlite(sqlite.clone()))
            .timeout(Duration::from_millis(200))
            .ready_cache(Duration::ZERO)
            .into_router();
        let ready = || {
            app.clone().oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(ready().await.unwrap().status(), StatusCode::OK);
        let _busy = sqlite.acquire().await.unwrap();
        let resp = ready().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// A busy pool with no recent passed ping is pinged, so hung queries are 503.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn busy_pool_without_a_recent_ping_is_not_ready() {
        let sqlite = crate::sql::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let app = HealthRouter::new(Pool::Sqlite(sqlite.clone()))
            .timeout(Duration::from_millis(200))
            .into_router();
        let _busy = sqlite.acquire().await.unwrap();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn long_error_message_is_truncated() {
        let huge = "x".repeat(500);
        let app = HealthRouter::new(lazy_pool())
            .skip_db_probe()
            .show_errors()
            .check("verbose", move || {
                let huge = huge.clone();
                async move { Err(huge) }
            })
            .into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v = body_json(resp).await;
        let err = v["checks"]["verbose"]["error"].as_str().unwrap();
        assert!(
            err.chars().count() <= 201,
            "got {} chars",
            err.chars().count()
        );
        assert!(err.ends_with('…'));
    }

    /// A public `/ready` withholds probe errors and targets by default (#1840).
    #[tokio::test]
    async fn ready_withholds_errors_and_targets_by_default() {
        let app = HealthRouter::new(lazy_pool())
            .tcp_probe("redis", "127.0.0.1:1")
            .check("db2", || async {
                Err("password authentication failed for user app".into())
            })
            .timeout(Duration::from_millis(500))
            .into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v = body_json(resp).await;
        assert_eq!(v["status"], "error");
        for name in ["redis", "db2"] {
            assert_eq!(v["checks"][name]["status"], "error", "{v}");
            assert!(v["checks"][name].get("error").is_none(), "{v}");
        }
        let text = v.to_string();
        assert!(
            !text.contains("127.0.0.1") && !text.contains("password"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn tcp_probe_failure_reports_addr_in_error() {
        // 127.0.0.1:1 should reliably refuse on every CI machine.
        let app = HealthRouter::new(lazy_pool())
            .skip_db_probe()
            .show_errors()
            .tcp_probe("nothing-listening", "127.0.0.1:1")
            .timeout(Duration::from_millis(500))
            .into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 503);
        let v = body_json(resp).await;
        assert_eq!(v["checks"]["nothing-listening"]["status"], "error");
        let err = v["checks"]["nothing-listening"]["error"].as_str().unwrap();
        assert!(err.contains("127.0.0.1:1"), "expected addr in error: {err}");
    }

    /// Credentials and tokens in a probe URL stay out of the error.
    #[cfg(feature = "http-client")]
    #[tokio::test]
    async fn http_probe_error_hides_url_secrets() {
        let client = crate::http::http_client::HttpClient::builder()
            .retry_policy(crate::http::http_client::RetryPolicy::off())
            .build()
            .unwrap();
        let app = HealthRouter::new(lazy_pool())
            .skip_db_probe()
            .show_errors()
            .http_probe(
                "upstream",
                client,
                "http://admin:PASSWD@127.0.0.1:1/ping?token=SECRETTOKEN",
            )
            .timeout(Duration::from_secs(5))
            .into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v = body_json(resp).await;
        let err = v["checks"]["upstream"]["error"].as_str().unwrap();
        assert!(err.contains("http://127.0.0.1:1/ping"), "{err}");
        assert!(
            !err.contains("PASSWD") && !err.contains("SECRETTOKEN"),
            "{err}"
        );
    }

    /// A target that redirects (e.g. to a login page) is up.
    #[cfg(feature = "http-client")]
    #[tokio::test]
    async fn http_probe_counts_a_redirect_as_up() {
        let target = axum::Router::new().route(
            "/",
            get(|| async { (StatusCode::FOUND, [("location", "/login")]) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move { axum::serve(listener, target).await.unwrap() });
        let client = crate::http::http_client::HttpClient::builder()
            .retry_policy(crate::http::http_client::RetryPolicy::off())
            .build()
            .unwrap();
        let app = HealthRouter::new(lazy_pool())
            .skip_db_probe()
            .show_errors()
            .http_probe("upstream", client, url)
            .into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v = body_json(resp).await;
        assert_eq!(v["checks"]["upstream"]["status"], "ok", "{v}");
        srv.abort();
    }

    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn cache_probe_succeeds_with_in_memory_cache() {
        use crate::cache::{BoxedCache, InMemoryCache};
        let cache: BoxedCache = Arc::new(InMemoryCache::new());
        let app = HealthRouter::new(lazy_pool())
            .skip_db_probe()
            .show_errors()
            .cache_probe("memory", cache)
            .into_router();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let v = body_json(resp).await;
        assert_eq!(v["checks"]["memory"]["status"], "ok");
    }

    /// An `InMemoryCache` that yields inside `get`, so probes interleave.
    #[cfg(feature = "cache")]
    struct Yielding(crate::cache::InMemoryCache);

    #[cfg(feature = "cache")]
    #[async_trait::async_trait]
    impl crate::cache::Cache for Yielding {
        async fn touch(
            &self,
            _: &str,
            _: Option<std::time::Duration>,
        ) -> Result<bool, crate::cache::CacheError> {
            Ok(false)
        }
        async fn get(&self, key: &str) -> Result<Option<String>, crate::cache::CacheError> {
            tokio::task::yield_now().await;
            self.0.get(key).await
        }
        async fn set(
            &self,
            key: &str,
            value: &str,
            ttl: Option<Duration>,
        ) -> Result<(), crate::cache::CacheError> {
            self.0.set(key, value, ttl).await
        }
        async fn delete(&self, key: &str) -> Result<(), crate::cache::CacheError> {
            self.0.delete(key).await
        }
        async fn exists(&self, key: &str) -> Result<bool, crate::cache::CacheError> {
            self.0.exists(key).await
        }
        async fn clear(&self) -> Result<(), crate::cache::CacheError> {
            self.0.clear().await
        }
    }

    /// Overlapping probes on one cache do not read each other's value.
    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn concurrent_cache_probes_do_not_collide() {
        let cache: crate::cache::BoxedCache =
            Arc::new(Yielding(crate::cache::InMemoryCache::new()));
        let app = HealthRouter::new(lazy_pool())
            .skip_db_probe()
            .show_errors()
            .cache_probe("shared", cache)
            .ready_cache(Duration::ZERO)
            .into_router();
        let ready = || {
            app.clone()
                .oneshot(Request::get("/ready").body(Body::empty()).unwrap())
        };
        let (a, b, c) = tokio::join!(ready(), ready(), ready());
        for resp in [a, b, c] {
            let resp = resp.unwrap();
            assert_eq!(resp.status(), 200, "{}", body_json(resp).await);
        }
    }

    #[test]
    fn truncate_preserves_short_strings() {
        assert_eq!(truncate("hi", 10), "hi");
    }

    #[test]
    fn truncate_appends_ellipsis_when_over_max() {
        let t = truncate(&"a".repeat(300), 50);
        assert_eq!(t.chars().count(), 51);
        assert!(t.ends_with('…'));
    }
}
