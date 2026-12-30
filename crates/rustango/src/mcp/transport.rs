//! The Streamable HTTP transport. `POST {prefix}` carries one
//! JSON-RPC message from the client. `GET {prefix}` opens an SSE
//! stream that carries `progress` and `list_changed` notifications
//! back.

use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::Value;

use crate::core::tenant::Org;
use crate::http::api_errors::ApiError;
use crate::tenancy::jwt_lifecycle::JwtLifecycle;
use crate::text::json::{parse_max, MAX_JSON_BYTES};

use super::handlers::dispatch;
use super::router::{AuthedMcpState, McpState};
use super::types::{JsonRpcError, JsonRpcRequest, JsonRpcResponse};

/// `POST {prefix}`: parse one JSON-RPC message, run it, reply.
///
/// - Malformed JSON gives a `parse error` with a null id.
/// - Valid JSON in the wrong shape gives an `invalid request`.
/// - A notification, which has no `id`, gets `202 Accepted` and an
///   empty body.
/// - A request gets a `200` with a success or error result.
pub(crate) async fn post_handler(State(state): State<McpState>, body: Bytes) -> Response {
    // This route does not authenticate, so there is no agent and the
    // `tools/*` methods are refused.
    handle_message(&state, &body, None).await
}

/// Parse one message, dispatch it, and build the HTTP response.
/// Shared with the authenticated handler in [`super::auth`], which
/// verifies the token first and passes the agent context in.
pub(crate) async fn handle_message(
    state: &McpState,
    body: &[u8],
    ctx: Option<super::tools::McpContext>,
) -> Response {
    // Parse in two steps, so a message with valid JSON but the wrong
    // shape still yields its `id` for the error response.
    let value: Value = match parse_max(body, MAX_JSON_BYTES) {
        Ok(v) => v,
        Err(_) => return json_error(Value::Null, JsonRpcError::parse_error()),
    };
    let recovered_id = value.get("id").cloned().unwrap_or(Value::Null);
    // MCP ids are never null; serde would read one as a notification.
    let null_id = value.get("id").is_some_and(Value::is_null);
    let request: JsonRpcRequest = match serde_json::from_value(value) {
        Ok(r) => r,
        Err(e) => return json_error(recovered_id, JsonRpcError::invalid_request(e.to_string())),
    };
    if request.jsonrpc != super::types::JSONRPC_VERSION {
        return json_error(
            recovered_id,
            JsonRpcError::invalid_request("jsonrpc must be \"2.0\""),
        );
    }
    if null_id {
        return json_error(
            Value::Null,
            JsonRpcError::invalid_request("id must not be null"),
        );
    }

    if request.is_notification() {
        // `notifications/cancelled { requestId }` trips the cancel
        // token of a call in flight. It is scoped to the agent that
        // sent it, so nobody can cancel another agent's call. With no
        // authenticated agent there is nothing to cancel. Every other
        // notification, such as `initialized`, does nothing.
        if request.method == "notifications/cancelled" {
            if let (Some(ctx), Some(rid)) = (
                ctx.as_ref(),
                request
                    .params
                    .as_ref()
                    .and_then(|p| p.get("requestId"))
                    .map(jsonrpc_id_string),
            ) {
                super::progress::cancel(
                    &ctx.agent.tenant_binding(),
                    ctx.agent.agent_id.get(),
                    &rid,
                );
            }
        }
        return StatusCode::ACCEPTED.into_response();
    }

    let id = request.id.clone().unwrap_or(Value::Null);
    let request_id = jsonrpc_id_string(&id);
    match dispatch(
        state,
        &request.method,
        request.params,
        ctx,
        Some(request_id.as_str()),
    )
    .await
    {
        Ok(result) => Json(JsonRpcResponse::success(id, result)).into_response(),
        Err(err) => Json(JsonRpcResponse::failure(id, err)).into_response(),
    }
}

/// `GET {prefix}`: an SSE stream of notifications **for the
/// connected agent only**.
///
/// It needs the same agent bearer token as the JSON-RPC endpoint, and
/// then filters the shared bus, so an agent never sees another
/// agent's or another tenant's frames. It ends at the JWT's `exp`, or
/// within a minute of a revoke.
pub(crate) fn sse_handler<T: Into<crate::tenancy::extractors::TenantScope>>(
    t: T,
    State(state): State<AuthedMcpState>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: axum::http::HeaderMap,
    extensions: axum::http::Extensions,
) -> impl std::future::Future<Output = Response> + Send {
    let t = t.into();
    async move { sse_in(t, state.jwt, uri, headers, extensions).await }
}

async fn sse_in(
    t: crate::tenancy::extractors::TenantScope,
    jwt: std::sync::Arc<JwtLifecycle>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    extensions: axum::http::Extensions,
) -> Response {
    let Some(token) = super::auth::bearer(&headers) else {
        return super::auth::unauthorized(&headers, &extensions, &uri);
    };
    // Accept both bearer shapes the JSON-RPC POST accepts. See
    // `auth::authenticate_bearer` for why this stream must not be
    // stricter than the endpoint next to it.
    let ip = crate::auth::login_throttle::ClientIp::from_parts(&extensions, &headers);
    let Some(tenant) = crate::core::tenant::TenantSlug::of(&t.org) else {
        return super::auth::rpc_fault("tenant has no id");
    };
    jwt.bind_registry(t.registry());
    let authed = super::auth::authenticate_bearer_until(&jwt, t.pool(), &tenant, token, &ip);
    let (agent, exp) = match authed.await {
        Ok(v) => v,
        Err(e) => return e.into_response(&headers, &extensions, &uri),
    };
    open_capped(
        Liveness::of(t.pool(), &t.org, &extensions),
        agent,
        exp.map(|exp| JwtBound { jwt, exp }),
        StreamCaps::from_env(),
        crate::server::shutdown::Shutdown::from_extensions(&extensions),
    )
    .await
}

/// Where a stream re-checks that its agent and its tenant still exist.
#[derive(Clone)]
struct Liveness {
    /// The tenant's pool, holding the agent row.
    pool: crate::sql::Pool,
    /// The registry, and the org as the stream was opened on it; `None`
    /// outside a tenant context.
    home: Option<(crate::sql::Pool, Org)>,
}

impl Liveness {
    /// `org`'s `pool`, and the registry of the tenant context mounted in
    /// `extensions`.
    fn of(pool: &crate::sql::Pool, org: &Org, extensions: &axum::http::Extensions) -> Self {
        Self {
            pool: pool.clone(),
            home: crate::tenancy::middleware::session_keys(extensions)
                .map(|k| (k.registry, org.clone())),
        }
    }

    /// `Ok(false)` once the agent is revoked, or the org is deactivated, gone
    /// or moved: `pool` is its old database, where no revoke arrives.
    async fn check(&self, agent: &super::McpAgent) -> Result<bool, String> {
        if let Some((registry, opened)) = &self.home {
            // The resolver's cache: one query per tenant per TTL, not per stream.
            let org = crate::tenancy::active_org_by_id(registry, agent.org_id)
                .await
                .map_err(|e| e.to_string())?;
            if !org.is_some_and(|org| org.same_storage(opened)) {
                return Ok(false);
            }
        }
        crate::tenancy::agent_token_still_valid(
            &self.pool,
            agent.agent_id.get(),
            agent.user_id.map(crate::core::UserId::get),
            &agent.secret_prefix,
        )
        .await
        .map_err(|e| e.to_string())
    }
}

/// The agent's stream, or `429` when it or its tenant has too many open.
async fn open_capped(
    live: Liveness,
    agent: super::McpAgent,
    token: Option<JwtBound>,
    caps: StreamCaps,
    shutdown: crate::server::shutdown::Shutdown,
) -> Response {
    let scope = agent.tenant_binding().namespace();
    // Open streams are checked again once a minute.
    let full = || ApiError::rate_limited_response("too many open notification streams", 60);
    let Some(slot) = StreamSlot::acquire(&scope, agent.agent_id.get(), caps) else {
        return full();
    };
    let mut seat = ClusterSeat::of(&agent, caps.per_agent_cluster);
    if !seat.hold().await {
        return full();
    }
    agent_sse(
        live,
        agent,
        token,
        KEEP_ALIVE * RECHECK_EVERY_KEEP_ALIVES,
        (slot, seat),
        shutdown,
    )
}

/// How many streams may be open at once; `0` is no cap.
#[derive(Clone, Copy, Debug)]
struct StreamCaps {
    per_agent: usize,
    per_tenant: usize,
    /// Per agent over every process; `0`, the default, asks no cache.
    per_agent_cluster: u32,
}

impl StreamCaps {
    const PER_AGENT_CLUSTER_VAR: &'static str = "RUSTANGO_MCP_SSE_PER_AGENT_CLUSTER";
    const PER_AGENT_VAR: &'static str = "RUSTANGO_MCP_SSE_PER_AGENT";
    const PER_TENANT_VAR: &'static str = "RUSTANGO_MCP_SSE_PER_TENANT";

    /// The env overrides, else 8 per agent and 256 per tenant in this process.
    fn from_env() -> Self {
        fn read<N: std::str::FromStr>(var: &str, default: N) -> N {
            std::env::var(var)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(default)
        }
        Self {
            per_agent: read(Self::PER_AGENT_VAR, 8),
            per_tenant: read(Self::PER_TENANT_VAR, 256),
            per_agent_cluster: read(Self::PER_AGENT_CLUSTER_VAR, 0),
        }
    }
}

/// Open streams by `(tenant, agent)` and by tenant, the tenant being its
/// [`crate::core::tenant::TenantSlug::namespace`], so one tenant's count, or a
/// purged tenant's with the same slug, never touches another's.
#[derive(Default)]
struct OpenStreams {
    by_agent: std::collections::HashMap<(String, i64), usize>,
    by_tenant: std::collections::HashMap<String, usize>,
}

fn open_streams() -> std::sync::MutexGuard<'static, OpenStreams> {
    static OPEN: std::sync::OnceLock<std::sync::Mutex<OpenStreams>> = std::sync::OnceLock::new();
    OPEN.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One open stream's place under the caps; dropping it frees the place.
struct StreamSlot {
    tenant: String,
    agent_id: i64,
}

impl StreamSlot {
    fn acquire(tenant: &str, agent_id: i64, caps: StreamCaps) -> Option<Self> {
        let mut open = open_streams();
        let key = (tenant.to_owned(), agent_id);
        let agent_n = open.by_agent.get(&key).copied().unwrap_or(0);
        let tenant_n = open.by_tenant.get(tenant).copied().unwrap_or(0);
        let full = |n: usize, cap: usize| cap != 0 && n >= cap;
        if full(agent_n, caps.per_agent) || full(tenant_n, caps.per_tenant) {
            return None;
        }
        open.by_agent.insert(key, agent_n + 1);
        open.by_tenant.insert(tenant.to_owned(), tenant_n + 1);
        Some(Self {
            tenant: tenant.to_owned(),
            agent_id,
        })
    }
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        let mut open = open_streams();
        let key = (std::mem::take(&mut self.tenant), self.agent_id);
        if let Some(n) = open.by_agent.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                open.by_agent.remove(&key);
            }
        }
        if let Some(n) = open.by_tenant.get_mut(&key.0) {
            *n -= 1;
            if *n == 0 {
                open.by_tenant.remove(&key.0);
            }
        }
    }
}

/// A stream's place under its agent's cap over every process: one permit in
/// the shared cache. While the cache is down the stream runs without one,
/// under the caps of this process only.
struct ClusterSeat {
    #[cfg(feature = "cache")]
    seats: Option<crate::cache::semaphore::Semaphore>,
    #[cfg(feature = "cache")]
    permit: Option<crate::cache::semaphore::Permit>,
}

/// How long a crashed process keeps a seat; a live stream renews at a third.
#[cfg(feature = "cache")]
const SEAT_TTL: Duration = Duration::from_secs(90);

impl ClusterSeat {
    #[cfg(all(test, feature = "sqlite", feature = "testkit"))]
    fn none() -> Self {
        Self {
            #[cfg(feature = "cache")]
            seats: None,
            #[cfg(feature = "cache")]
            permit: None,
        }
    }

    #[cfg(not(feature = "cache"))]
    fn of(_: &super::McpAgent, cap: u32) -> Self {
        if cap > 0 {
            warn_no_shared_cap("this build has no `cache` feature");
        }
        Self {}
    }

    #[cfg(feature = "cache")]
    fn of(agent: &super::McpAgent, cap: u32) -> Self {
        // Over what a semaphore holds: the most it holds is the stricter cap.
        let cap = cap.min(crate::cache::semaphore::MAX_PERMITS);
        let seats = std::num::NonZeroU32::new(cap).and_then(|cap| {
            let Some(cache) = crate::cache::shared_store() else {
                warn_no_shared_cap("no shared cache is configured");
                return None;
            };
            crate::cache::CacheScope::for_tenant(cache, &agent.tenant_binding())
                .semaphore(
                    format!("mcp-streams:{}", agent.agent_id.get()),
                    cap,
                    SEAT_TTL,
                )
                .map_err(|e| warn_no_shared_cap(&e.to_string()))
                .ok()
        });
        Self {
            seats,
            permit: None,
        }
    }

    /// Hold a good permit, taking one when it is missing or was lost.
    /// `false` when every place is taken.
    #[allow(clippy::unused_async)]
    async fn hold(&mut self) -> bool {
        #[cfg(feature = "cache")]
        if let Some(seats) = &self.seats {
            use crate::cache::semaphore::SemaphoreError;
            if self.permit.as_ref().is_some_and(|p| !p.is_lost()) {
                return true;
            }
            // Its key may outlive the permit: it must not count against us.
            if let Some(lost) = self.permit.take() {
                lost.release().await;
            }
            match seats.try_acquire().await {
                Ok(permit) => self.permit = Some(permit),
                Err(SemaphoreError::Full) => return false,
                Err(error) => tracing::warn!(
                    target: "rustango::mcp::transport", %error,
                    "mcp stream not counted over every process; this process's caps apply"
                ),
            }
        }
        true
    }
}

fn warn_no_shared_cap(why: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            target: "rustango::mcp::transport",
            why,
            "{} is not applied; this process's caps apply",
            StreamCaps::PER_AGENT_CLUSTER_VAR
        );
    });
}

/// What an open stream waits for.
enum Got {
    Frame(Result<super::notifications::ScopedFrame, tokio::sync::broadcast::error::RecvError>),
    /// A change from any process: these notifications.
    Lists(&'static [&'static str]),
}

/// A JWT stream's token: it ends at `exp` or when its JTI is revoked.
struct JwtBound {
    jwt: std::sync::Arc<JwtLifecycle>,
    exp: i64,
}

const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// The stream re-checks the agent row every 4 keep-alives (once a minute):
/// one indexed lookup per open stream, and a revoke ends it within 60s.
const RECHECK_EVERY_KEEP_ALIVES: u32 = 4;
/// Failed re-checks in a row that end a stream: a blip is retried, a gone
/// tenant (its pool errors forever) is not.
const MAX_RECHECK_ERRORS: u32 = 5;

/// The agent's frames until the JWT's `exp`, a re-check that finds the agent
/// revoked, deactivated or rotated or the JWT revoked, the bus closing, or shutdown.
fn agent_sse(
    live: Liveness,
    agent: super::McpAgent,
    token: Option<JwtBound>,
    recheck_every: Duration,
    (slot, mut seat): (StreamSlot, ClusterSeat),
    shutdown: crate::server::shutdown::Shutdown,
) -> Response {
    use tokio::sync::broadcast::error::RecvError;
    // Own tenant's channel: another tenant's burst cannot make it lag.
    let tenant = agent.tenant_binding();
    let mut rx = super::notifications::subscribe(&tenant);
    let mut lists = super::cluster::feed(&live.pool, &tenant);
    let exp = token.as_ref().map(|t| t.exp);
    let stream = async_stream::stream! {
        // Held while the stream lives; the client going away frees it.
        let _slot = slot;
        let expired = async move {
            match exp {
                Some(exp) => {
                    let left = exp.saturating_mul(1000) - chrono::Utc::now().timestamp_millis();
                    tokio::time::sleep(Duration::from_millis(u64::try_from(left).unwrap_or(0))).await;
                }
                None => std::future::pending().await,
            }
        };
        tokio::pin!(expired);
        let start = tokio::time::Instant::now() + recheck_every;
        let mut recheck = tokio::time::interval_at(start, recheck_every);
        let mut failed = 0;
        loop {
            let received = tokio::select! {
                () = &mut expired => break,
                _ = recheck.tick() => {
                    let mut checked = Ok(true);
                    if let Some(t) = &token {
                        match t.jwt.is_blacklisted(&agent.jti).await {
                            Ok(true) => break,
                            Ok(false) => {}
                            Err(e) => checked = Err(e.to_string()),
                        }
                    }
                    if checked.is_ok() {
                        checked = live.check(&agent).await.map_err(|e| e.to_string());
                    }
                    match checked {
                        Ok(true) => failed = 0,
                        Ok(false) => break,
                        // A DB blip must not drop every open stream: retry next tick.
                        Err(e) => {
                            failed += 1;
                            tracing::warn!(target: "rustango::mcp::transport", error = %e, failed, "mcp sse liveness re-check failed");
                            if failed >= MAX_RECHECK_ERRORS {
                                break;
                            }
                        }
                    }
                    // Lost in a cache outage, and the others are all in use.
                    if !seat.hold().await {
                        break;
                    }
                    continue;
                }
                r = rx.recv() => Got::Frame(r),
                m = super::cluster::next(&mut lists, agent.agent_id.get()) => Got::Lists(m),
            };
            match received {
                Got::Lists(methods) => {
                    for method in methods {
                        let body = super::notifications::bare_body(method);
                        yield Ok::<Event, std::convert::Infallible>(Event::default().data(body));
                    }
                }
                Got::Frame(Ok(frame)) => {
                    if super::notifications::frame_visible(&frame, &tenant, agent.agent_id.get()) {
                        yield Ok::<Event, std::convert::Infallible>(Event::default().data(frame.body));
                    }
                    // Frames for anyone else are dropped.
                }
                // This client fell behind the buffer. Skip what it
                // missed rather than closing the connection.
                Got::Frame(Err(RecvError::Lagged(_))) => continue,
                // Every sender is gone, so end the stream.
                Got::Frame(Err(RecvError::Closed)) => break,
            }
        }
    };
    Sse::new(shutdown.cut(stream))
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response()
}

fn json_error(id: Value, error: JsonRpcError) -> Response {
    Json(JsonRpcResponse::failure(id, error)).into_response()
}

/// Turn a JSON-RPC id, which may be a string or a number, into one
/// stable key, so a `cancelled` notification finds its call.
fn jsonrpc_id_string(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(all(test, feature = "sqlite", feature = "testkit"))]
mod tests {
    use super::*;
    use crate::server::shutdown::Shutdown;
    use crate::tenancy::{create_agent, rotate_agent_secret};

    type World = (
        crate::sql::Pool,
        super::super::McpAgent,
        Option<JwtBound>,
        String,
    );

    /// A pool with agent `bot`, authenticated by a JWT from `jwt`, or by its raw key.
    async fn world(jwt: JwtLifecycle, raw_key: bool) -> World {
        let jwt = std::sync::Arc::new(jwt);
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::migrate_framework(&pool).await.unwrap();
        let bot = create_agent(&pool, "bot").await.unwrap();
        let ip = crate::auth::login_throttle::ClientIp::default();
        let bearer = if raw_key {
            bot.token
        } else {
            let Ok(minted) = super::super::auth::mint_agent_jwt(
                &jwt,
                &pool,
                &crate::core::tenant::TenantSlug::new(1, "acme"),
                "bot",
                &bot.token,
                &ip,
            )
            .await
            else {
                panic!("mint");
            };
            minted.token
        };
        let Ok((agent, exp)) = super::super::auth::authenticate_bearer_until(
            &jwt,
            &pool,
            &crate::core::tenant::TenantSlug::new(1, "acme"),
            &bearer,
            &ip,
        )
        .await
        else {
            panic!("authenticate");
        };
        (pool, agent, exp.map(|exp| JwtBound { jwt, exp }), bearer)
    }

    fn jwt() -> JwtLifecycle {
        JwtLifecycle::for_test(b"unit-secret-at-least-32-bytes-long!!".to_vec())
    }

    const NO_CAP: StreamCaps = StreamCaps {
        per_agent: 0,
        per_tenant: 0,
        per_agent_cluster: 0,
    };

    /// `agent_sse` with an uncapped slot.
    fn open(
        pool: crate::sql::Pool,
        agent: super::super::McpAgent,
        token: Option<JwtBound>,
        recheck: Duration,
    ) -> Response {
        open_with(Liveness { pool, home: None }, agent, token, recheck)
    }

    /// [`open`] re-checking against `live`.
    fn open_with(
        live: Liveness,
        agent: super::super::McpAgent,
        token: Option<JwtBound>,
        recheck: Duration,
    ) -> Response {
        let scope = agent.tenant_binding().namespace();
        let slot = StreamSlot::acquire(&scope, agent.agent_id.get(), NO_CAP).unwrap();
        agent_sse(
            live,
            agent,
            token,
            recheck,
            (slot, ClusterSeat::none()),
            Shutdown::default(),
        )
    }

    /// No token for a user key whose owner is switched off or gone.
    #[tokio::test]
    async fn no_token_for_a_key_without_a_live_owner() {
        use super::super::auth::{mint_agent_jwt, MintError};
        let (pool, ..) = world(jwt(), false).await;
        let mut owner = crate::testkit::user();
        owner.insert(&pool).await.unwrap();
        let id = owner.id.get().copied().unwrap();
        let key = crate::tenancy::create_user_key(&pool, id, "laptop", &[])
            .await
            .unwrap();
        let mint = || async {
            let tenant = crate::core::tenant::TenantSlug::new(1, "acme");
            let ip = crate::auth::login_throttle::ClientIp::default();
            mint_agent_jwt(&jwt(), &pool, &tenant, &key.agent.name, &key.token, &ip)
                .await
                .map(|_| ())
        };
        assert!(mint().await.is_ok(), "a live owner's key");
        owner.active = false;
        owner.save(&pool).await.unwrap();
        let off = mint().await;
        assert!(matches!(off, Err(MintError::Unauthorized)), "switched off");
        owner.delete(&pool).await.unwrap();
        let gone = mint().await;
        assert!(matches!(gone, Err(MintError::Unauthorized)), "gone");
    }

    /// Past either cap a stream is refused; a closed stream frees its place.
    #[test]
    fn open_streams_are_capped_per_agent_and_per_tenant() {
        let tenant = format!("cap-{}", std::process::id());
        let caps = StreamCaps {
            per_agent: 2,
            per_tenant: 3,
            per_agent_cluster: 0,
        };
        let a1 = StreamSlot::acquire(&tenant, 1, caps).unwrap();
        let a2 = StreamSlot::acquire(&tenant, 1, caps).unwrap();
        assert!(StreamSlot::acquire(&tenant, 1, caps).is_none(), "per agent");
        let b1 = StreamSlot::acquire(&tenant, 2, caps).unwrap();
        assert!(
            StreamSlot::acquire(&tenant, 3, caps).is_none(),
            "per tenant"
        );
        assert!(
            StreamSlot::acquire(&format!("{tenant}-other"), 1, caps).is_some(),
            "another tenant has its own count"
        );
        drop(a1);
        let again = StreamSlot::acquire(&tenant, 1, caps);
        assert!(again.is_some(), "a dropped stream frees its place");
        drop((a2, b1, again));
    }

    /// The handler answers 429 past the per-agent cap.
    #[tokio::test]
    async fn the_handler_refuses_past_the_cap() {
        let (pool, mut agent, _, _) = world(jwt(), false).await;
        // Its own agent id: parallel tests hold streams for the shared one.
        agent.agent_id = crate::core::AgentId::new(i64::MAX - 443);
        let caps = StreamCaps {
            per_agent: 1,
            per_tenant: 0,
            per_agent_cluster: 0,
        };
        let scope = agent.tenant_binding().namespace();
        let held = StreamSlot::acquire(&scope, agent.agent_id.get(), caps).unwrap();
        let live = Liveness { pool, home: None };
        let resp = open_capped(live, agent, None, caps, Shutdown::default()).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers()["retry-after"], "60");
        drop(held);
    }

    /// Two processes share the agent's cap; with the cache down each keeps
    /// its own caps, and the stream is counted again once it is back.
    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn the_cluster_cap_counts_every_process() {
        use crate::cache::{with_test_shared, BoxedCache};
        let (pool, agent, _, _) = world(jwt(), false).await;
        let mut other_agent = agent.clone();
        other_agent.agent_id = crate::core::AgentId::new(i64::MAX - 444);
        let mut other_tenant = agent.clone();
        other_tenant.org_id += 1;
        let shared: BoxedCache =
            std::sync::Arc::new(crate::cache::testing::SharedMemory::default());
        let down: BoxedCache = std::sync::Arc::new(crate::cache::testing::Down);
        let mut late = with_test_shared(Some(down), async {
            let mut one = ClusterSeat::of(&agent, 1);
            let mut two = ClusterSeat::of(&agent, 1);
            assert!(one.hold().await && two.hold().await, "cache down");
            assert!(one.seats.is_some() && one.permit.is_none());
            two
        })
        .await;
        with_test_shared(Some(shared), async {
            // Each seat is another process's: no count here is involved.
            let mut one = ClusterSeat::of(&agent, 1);
            assert!(one.hold().await && one.hold().await);
            late.seats = ClusterSeat::of(&agent, 1).seats;
            assert!(!late.hold().await, "counted once the cache is back");
            assert!(ClusterSeat::of(&other_agent, 1).hold().await);
            assert!(ClusterSeat::of(&other_tenant, 1).hold().await);

            let caps = StreamCaps {
                per_agent: 0,
                per_tenant: 0,
                per_agent_cluster: 1,
            };
            let live = Liveness {
                pool: pool.clone(),
                home: None,
            };
            let resp = open_capped(live, agent.clone(), None, caps, Shutdown::default()).await;
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            one.permit.take().unwrap().release().await;
            assert!(late.hold().await, "a closed stream frees its place");
        })
        .await;
    }

    /// An open stream asks for its place again at each re-check: it takes one
    /// once the cache is back, and ends when the others have them all.
    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn an_open_stream_is_counted_again() {
        use crate::cache::{with_test_shared, BoxedCache};
        let (pool, agent, _, _) = world(jwt(), false).await;
        let shared: BoxedCache =
            std::sync::Arc::new(crate::cache::testing::SharedMemory::default());
        with_test_shared(Some(shared), async {
            // Opened while the cache was down: no permit yet.
            let open = |pool: crate::sql::Pool| {
                let scope = agent.tenant_binding().namespace();
                let slot = StreamSlot::acquire(&scope, agent.agent_id.get(), NO_CAP).unwrap();
                let live = Liveness { pool, home: None };
                let seat = ClusterSeat::of(&agent, 1);
                let every = Duration::from_millis(50);
                drain(agent_sse(
                    live,
                    agent.clone(),
                    None,
                    every,
                    (slot, seat),
                    Shutdown::default(),
                ))
            };
            let first = open(pool.clone());
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(!first.is_finished());
            assert!(
                !ClusterSeat::of(&agent, 1).hold().await,
                "the open stream is not counted"
            );
            let second = open(pool.clone());
            tokio::time::timeout(Duration::from_secs(5), second)
                .await
                .expect("a stream over the cap stayed open")
                .unwrap();
            assert!(!first.is_finished());
            first.abort();
        })
        .await;
    }

    /// Open a stream re-checking every 50ms, check it stays open, revoke, expect it to end.
    async fn assert_ends_on_revoke(
        pool: crate::sql::Pool,
        agent: super::super::McpAgent,
        token: Option<JwtBound>,
    ) {
        let body = drain(open(pool.clone(), agent, token, Duration::from_millis(50)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!body.is_finished(), "a live agent's stream must stay open");
        rotate_agent_secret(&pool, "bot").await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), body).await;
        assert!(ended.is_ok(), "the stream outlived the revoke");
    }

    fn drain(resp: Response) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let _ = axum::body::to_bytes(resp.into_body(), usize::MAX).await;
        })
    }

    /// The stream ends at the JWT's `exp`.
    #[tokio::test]
    async fn the_stream_ends_when_the_jwt_expires() {
        let (pool, agent, token, _) = world(jwt().with_access_ttl(2), false).await;
        assert!(token.is_some());
        let body = drain(open(pool, agent, token, Duration::from_secs(3600)));
        let ended = tokio::time::timeout(Duration::from_secs(6), body).await;
        assert!(ended.is_ok(), "the stream outlived its token");
    }

    /// A rotated (revoked) agent's stream ends at the next re-check.
    #[tokio::test]
    async fn the_stream_ends_when_the_agent_is_revoked() {
        let (pool, agent, token, _) = world(jwt(), false).await;
        assert_ends_on_revoke(pool, agent, token).await;
    }

    /// Revoking the JWT itself ends its stream at the next re-check.
    #[tokio::test]
    async fn the_stream_ends_when_the_jwt_is_revoked() {
        let (pool, agent, token, bearer) = world(jwt(), false).await;
        let jwt = token.as_ref().map(|t| t.jwt.clone()).unwrap();
        let body = drain(open(pool, agent, token, Duration::from_millis(50)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!body.is_finished(), "a live token's stream must stay open");
        assert!(jwt.revoke(&bearer).await);
        let ended = tokio::time::timeout(Duration::from_secs(5), body).await;
        assert!(ended.is_ok(), "the stream outlived the JWT revoke");
    }

    /// The stream ends at the server's stop signal, not at the drain deadline.
    #[tokio::test]
    async fn the_stream_ends_at_shutdown() {
        let (pool, agent, token, _) = world(jwt(), false).await;
        let (stop, on_stop) = tokio::sync::watch::channel(());
        let scope = agent.tenant_binding().namespace();
        let slot = StreamSlot::acquire(&scope, agent.agent_id.get(), NO_CAP).unwrap();
        let resp = agent_sse(
            Liveness { pool, home: None },
            agent,
            token,
            Duration::from_secs(3600),
            (slot, ClusterSeat::none()),
            Shutdown::on(on_stop),
        );
        let body = drain(resp);
        stop.send(()).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), body).await;
        assert!(ended.is_ok(), "the stream outlived the stop signal");
    }

    /// A raw-key stream has no `exp`; the re-check alone ends it.
    #[tokio::test]
    async fn a_raw_key_stream_ends_when_the_agent_is_revoked() {
        // The raw-key path writes the shared verify cache.
        let _g = super::super::auth::raw_key_cache_test_lock().lock().await;
        let (pool, agent, token, _) = world(jwt(), true).await;
        assert!(token.is_none());
        assert_ends_on_revoke(pool, agent, token).await;
    }

    /// A tenant that reuses a purged tenant's slug (a new org id, agent ids
    /// restarting at 1) sends nothing to the old tenant's stream.
    #[tokio::test]
    async fn a_reused_slugs_frames_do_not_reach_the_purged_tenants_stream() {
        use http_body_util::BodyExt as _;
        let (pool, agent, token, _) = world(jwt(), false).await;
        let own = agent.tenant_binding();
        let heir = crate::core::tenant::TenantSlug::new(own.org_id + 1, own.slug.clone());
        let agent_id = agent.agent_id.get();
        let mut body = open(pool, agent, token, Duration::from_secs(3600)).into_body();
        super::super::notifications::notify_tools_list_changed(&heir, Some(agent_id));
        super::super::notifications::notify_resources_list_changed(&own, None);
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(frame)) = body.frame().await {
                let data = frame.into_data().unwrap_or_default();
                let text = String::from_utf8_lossy(&data).into_owned();
                if text.contains("list_changed") {
                    return text;
                }
            }
            String::new()
        })
        .await
        .unwrap();
        assert!(
            first.contains("resources/list_changed"),
            "got the heir's frame: {first}"
        );
    }

    /// Org `id` as a stream was opened on it.
    fn org_row(id: i64) -> Org {
        crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::Set(id);
            o.slug = format!("live-{id}");
        })
    }

    /// Org `id`'s registry row in `pool`, `active` or not.
    async fn seed_org(pool: &crate::sql::Pool, id: i64, active: bool) {
        let mut org = org_row(id);
        org.active = active;
        org.insert(pool).await.unwrap();
    }

    /// Re-check `agent`'s stream against `registry` every 300ms; whether it
    /// ended within one second, before five failed re-checks could end it.
    async fn ends_within_a_second(
        pool: crate::sql::Pool,
        registry: crate::sql::Pool,
        agent: super::super::McpAgent,
        token: Option<JwtBound>,
    ) -> bool {
        let live = Liveness {
            pool,
            home: Some((registry, org_row(agent.org_id))),
        };
        let body = drain(open_with(live, agent, token, Duration::from_millis(300)));
        tokio::time::timeout(Duration::from_secs(1), body)
            .await
            .is_ok()
    }

    /// A stream whose org row is gone, as after a purge, ends at the next
    /// re-check, not after the error limit.
    #[tokio::test]
    async fn the_stream_ends_when_the_org_is_gone() {
        let (pool, agent, token, _) = world(jwt(), false).await;
        // The framework tables include the registry's; this org has no row.
        assert!(ends_within_a_second(pool.clone(), pool, agent, token).await);
    }

    /// A deactivated org ends its streams too: deactivate keeps the row.
    #[tokio::test]
    async fn the_stream_ends_when_the_org_is_deactivated() {
        let (pool, agent, token, _) = world(jwt(), false).await;
        seed_org(&pool, agent.org_id, false).await;
        assert!(ends_within_a_second(pool.clone(), pool, agent, token).await);
    }

    /// A live, active org keeps its stream open across re-checks.
    #[tokio::test]
    async fn a_live_orgs_stream_stays_open() {
        let (pool, agent, token, _) = world(jwt(), false).await;
        seed_org(&pool, agent.org_id, true).await;
        assert!(!ends_within_a_second(pool.clone(), pool, agent, token).await);
    }

    /// A moved org ends its streams: they hold a pool on its old database.
    #[tokio::test]
    async fn the_stream_ends_when_the_org_moves() {
        let (pool, agent, token, _) = world(jwt(), false).await;
        let mut org = org_row(agent.org_id);
        org.active = true;
        org.database_url = Some("sqlite:moved.db".into());
        org.insert(&pool).await.unwrap();
        assert!(ends_within_a_second(pool.clone(), pool, agent, token).await);
    }

    /// The handler re-checks against the mounted tenant context's registry.
    #[tokio::test]
    async fn the_handler_wires_the_registry_from_the_tenant_context() {
        use crate::tenancy::extractors::TenantContext;
        use crate::tenancy::{session::SessionSecret, ChainResolver, TenantPools};
        let (pool, _, _, _) = world(jwt(), false).await;
        let org = org_row(1);
        assert!(Liveness::of(&pool, &org, &axum::http::Extensions::new())
            .home
            .is_none());
        let mut ext = axum::http::Extensions::new();
        ext.insert(std::sync::Arc::new(TenantContext::new(
            std::sync::Arc::new(TenantPools::new(pool.as_sqlite().unwrap().clone())),
            ChainResolver::new(),
            SessionSecret::from_bytes(vec![1; 32]),
            SessionSecret::from_bytes(vec![2; 32]),
        )));
        assert!(Liveness::of(&pool, &org, &ext).home.is_some());
    }

    /// Another tenant's burst, past the buffer, does not drop this tenant's frame.
    #[tokio::test]
    async fn another_tenants_burst_does_not_drop_this_tenants_frames() {
        use http_body_util::BodyExt as _;
        let (pool, agent, token, _) = world(jwt(), false).await;
        let tenant = agent.tenant_binding();
        let mut body = open(pool, agent, token, Duration::from_secs(3600)).into_body();
        super::super::notifications::notify_resources_list_changed(&tenant, None);
        let other = crate::core::tenant::TenantSlug::new(99, "other-tenant");
        for _ in 0..1000 {
            super::super::notifications::notify_tools_list_changed(&other, None);
        }
        let found = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(frame)) = body.frame().await {
                let data = frame.into_data().unwrap_or_default();
                if String::from_utf8_lossy(&data).contains("resources/list_changed") {
                    return true;
                }
            }
            false
        })
        .await;
        assert_eq!(found, Ok(true), "this tenant's frame was lost");
    }

    /// A failing re-check keeps the stream open; a later revoke still ends it.
    #[tokio::test]
    async fn a_failing_recheck_keeps_the_stream_open() {
        let (pool, agent, token, _) = world(jwt(), false).await;
        // Fault injection: hide the agents table so the re-check errors.
        let rename = |from: &'static str, to: &'static str| {
            let pool = pool.clone();
            async move {
                crate::sql::raw_execute_pool(
                    &format!("ALTER TABLE {from} RENAME TO {to}"),
                    vec![],
                    &pool,
                )
                .await
                .unwrap();
            }
        };
        rename("rustango_agents", "rustango_agents_off").await;
        let body = drain(open(pool.clone(), agent, token, Duration::from_millis(100)));
        // About two failed re-checks, fewer than `MAX_RECHECK_ERRORS`.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!body.is_finished(), "a DB error must not end the stream");
        rename("rustango_agents_off", "rustango_agents").await;
        rotate_agent_secret(&pool, "bot").await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), body).await;
        assert!(ended.is_ok(), "the stream outlived the revoke");
    }

    /// A re-check that keeps failing, as on a purged tenant's pool, ends the
    /// stream, raw-key streams included, which have no `exp`.
    #[tokio::test]
    async fn the_stream_ends_after_repeated_recheck_errors() {
        let _g = super::super::auth::raw_key_cache_test_lock().lock().await;
        let (pool, agent, token, _) = world(jwt(), true).await;
        assert!(token.is_none());
        crate::sql::raw_execute_pool(
            "ALTER TABLE rustango_agents RENAME TO rustango_agents_gone",
            vec![],
            &pool,
        )
        .await
        .unwrap();
        let body = drain(open(pool, agent, token, Duration::from_millis(50)));
        let ended = tokio::time::timeout(Duration::from_secs(5), body).await;
        assert!(
            ended.is_ok(),
            "the stream outlived a tenant whose pool always errors"
        );
    }
}
