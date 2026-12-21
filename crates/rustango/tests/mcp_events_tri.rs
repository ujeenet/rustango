//! `McpEvents`: a grant reaches the agent's open stream through the
//! tenant's event table, in the grant's own transaction. Every dialect,
//! both tenant modes.

#![cfg(all(feature = "mcp", feature = "testkit"))]

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use futures_util::StreamExt as _;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::core::tenant::TenantSlug;
use rustango::http::sse::{ClusterEventBus, EventChannel, EventScope};
use rustango::mcp::{McpEvents, McpEventsError};
use rustango::sql::{atomic, raw_query_pool, ExecError, Pool};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::jwt_lifecycle::JwtLifecycle;
use rustango::tenancy::{
    add_skill_tools, create_agent, create_skill, grant_skill, revoke_skill, ChainResolver,
    HeaderResolver, TenantDb,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::two_tenants_test;
use tower::ServiceExt as _;

/// Install `McpEvents` once: the setting is the process's.
fn on() {
    let secret = SessionSecret::from_bytes(b"mcp-events-tri-secret-32-bytes!!".to_vec());
    McpEvents::new()
        .secret(secret)
        .previous_secret(old_secret())
        .install()
        .unwrap();
}

fn old_secret() -> SessionSecret {
    SessionSecret::from_bytes(b"mcp-events-tri-old-32-bytes!!!!!".to_vec())
}

/// The same secrets twice are fine; others are an error, not ignored.
#[test]
fn a_second_configuration_is_an_error() {
    on();
    on();
    let other = McpEvents::new().secret(old_secret()).install();
    assert!(matches!(other, Err(McpEventsError::AlreadyInstalled)));
}

fn app<DB: TenantDb>(tt: &TwoTenants<DB>) -> Router {
    let key = SessionSecret::from_bytes(b"mcp-events-tri-session-32-bytes!".to_vec());
    let ctx = Arc::new(TenantContext::<DB>::new(
        Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        key.clone(),
        key.clone(),
    ));
    Router::new()
        .nest(
            "/mcp",
            rustango::mcp::tenant_router_authed(Arc::new(JwtLifecycle::new(key))),
        )
        .layer(axum::middleware::from_fn(
            move |mut req: Request<Body>, next: axum::middleware::Next| {
                let ctx = Arc::clone(&ctx);
                async move {
                    req.extensions_mut().insert(ctx);
                    next.run(req).await
                }
            },
        ))
}

struct World {
    pool: Pool,
    tenant: TenantSlug,
    /// The agent's credential.
    token: String,
}

async fn world<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> World {
    on();
    let pool = tt.pool(side).await.unwrap();
    let token = create_agent(&pool, "bot").await.unwrap().token;
    create_skill(&pool, "reader", "Reader", "", "", &["a".to_owned()])
        .await
        .unwrap();
    World {
        pool,
        tenant: tt.tenant_slug(side),
        token,
    }
}

/// Open `side`'s stream and wait out its first poll.
async fn open<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, token: &str) -> BodyDataStream {
    let req = Request::get("/mcp")
        .header("x-org", tt.slug(side))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app(tt).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.into_body().into_data_stream();
    assert_eq!(heard(&mut stream, 1500).await, Vec::<String>::new());
    stream
}

/// The list changes heard within `ms`: `tools`, `prompts`, `resources`.
async fn heard(stream: &mut BodyDataStream, ms: u64) -> Vec<String> {
    let mut text = String::new();
    let until = tokio::time::Instant::now() + Duration::from_millis(ms);
    while let Ok(Some(chunk)) = tokio::time::timeout_at(until, stream.next()).await {
        text.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
    }
    text.lines()
        .filter_map(|l| l.split("notifications/").nth(1))
        .filter_map(|l| l.split('/').next())
        .map(str::to_owned)
        .collect()
}

async fn events(pool: &Pool) -> i64 {
    let sql = "SELECT COUNT(*) FROM rustango_events";
    let rows: Vec<(i64,)> = raw_query_pool(sql, vec![], pool).await.unwrap();
    rows[0].0
}

/// A grant, a new tool and a revoke reach the agent's stream; the other
/// tenant's agent, with the same id, hears nothing.
async fn changes_reach_the_agents_stream<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let a = world(tt, Side::A).await;
    let b = world(tt, Side::B).await;
    let mut mine = open(tt, Side::A, &a.token).await;
    let mut theirs = open(tt, Side::B, &b.token).await;
    let all = ["tools", "prompts", "resources"];

    grant_skill(&a.pool, &a.tenant, "bot", "reader")
        .await
        .unwrap();
    assert_eq!(heard(&mut mine, 2500).await, all);
    assert_eq!(events(&a.pool).await, 1, "one row per change");
    // Granted already: no change, no event.
    grant_skill(&a.pool, &a.tenant, "bot", "reader")
        .await
        .unwrap();
    assert_eq!(events(&a.pool).await, 1);

    let b_tool = ["b".to_owned()];
    add_skill_tools(&a.pool, &a.tenant, "reader", &b_tool)
        .await
        .unwrap();
    assert_eq!(heard(&mut mine, 2500).await, ["tools"]);

    revoke_skill(&a.pool, &a.tenant, "bot", "reader")
        .await
        .unwrap();
    assert_eq!(heard(&mut mine, 2500).await, all);

    assert_eq!(heard(&mut theirs, 100).await, Vec::<String>::new());
    assert_eq!(events(&b.pool).await, 0);
}

/// A process still on the old secret reaches the streams of one on the new.
async fn the_previous_secret_is_heard<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let a = world(tt, Side::A).await;
    let mut mine = open(tt, Side::A, &a.token).await;
    let scope = EventScope::tenant("mcp", &a.tenant);
    let old: ClusterEventBus<(), serde_json::Value> = ClusterEventBus::table(
        &a.pool,
        EventChannel::new(scope, "list_changed", &old_secret()),
    )
    .unwrap();
    let change = serde_json::json!({"agent": null, "kind": "tools"});
    old.publish(&(), &change).await.unwrap();
    assert_eq!(heard(&mut mine, 2500).await, ["tools"]);
}

/// Another agent of the tenant does not hear of this one's grant.
async fn a_grant_is_for_its_agent_only<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let a = world(tt, Side::A).await;
    let other = create_agent(&a.pool, "other").await.unwrap().token;
    let mut others = open(tt, Side::A, &other).await;
    grant_skill(&a.pool, &a.tenant, "bot", "reader")
        .await
        .unwrap();
    assert_eq!(heard(&mut others, 2500).await, Vec::<String>::new());
}

/// The event is part of the grant's transaction, both ways: a rolled back
/// grant tells nobody, and a grant whose event fails is not made.
async fn a_grant_and_its_event_are_one<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let a = world(tt, Side::A).await;
    let (pool, tenant) = (a.pool.clone(), a.tenant.clone());
    let r: Result<(), ExecError> = atomic(&a.pool, |_tx| {
        Box::pin(async move {
            grant_skill(&pool, &tenant, "bot", "reader").await.unwrap();
            assert_eq!(events(&pool).await, 1);
            Err(ExecError::AtomicAborted)
        })
    })
    .await;
    assert!(r.is_err());
    assert_eq!(events(&a.pool).await, 0, "an event without its grant");

    // A schema tenant's own login does not own the table.
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    rustango::sql::raw_execute_pool("DROP TABLE rustango_events", vec![], &ddl)
        .await
        .unwrap();
    grant_skill(&a.pool, &a.tenant, "bot", "reader")
        .await
        .unwrap_err();
    let sql = "SELECT COUNT(*) FROM rustango_agent_grants";
    let rows: Vec<(i64,)> = raw_query_pool(sql, vec![], &a.pool).await.unwrap();
    assert_eq!(rows[0].0, 0, "a grant nobody was told of");
}

two_tenants_test! {
    scenarios: [
        changes_reach_the_agents_stream,
        the_previous_secret_is_heard,
        a_grant_is_for_its_agent_only,
        a_grant_and_its_event_are_one,
    ],
}
