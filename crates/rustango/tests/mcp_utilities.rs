//! MCP utilities: logging/setLevel + completion/complete.
#![cfg(all(feature = "sqlite", feature = "mcp", feature = "testkit"))]
#![allow(irrefutable_let_patterns)]

use rustango::mcp::utilities::{complete, set_log_level};
use rustango::mcp::{McpAgent, McpContext};
use rustango::sql::Pool;
use rustango::tenancy::{add_skill_resource, create_skill};
use serde_json::json;

async fn ctx(skills: &[&str]) -> McpContext {
    let pool = Pool::Sqlite(
        rustango::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("sqlite"),
    );
    // Skill/resource tables now come from system migrations, not a lazy ensure layer.
    rustango::testkit::migrate_framework(&pool)
        .await
        .expect("migrate framework");
    McpContext {
        pool,
        agent: McpAgent {
            org_id: 1,
            agent_id: rustango::auth::AgentId::new(1),
            tenant: "acme".into(),
            skills: skills.iter().map(|s| s.to_string()).collect(),
            tools: vec![],
            user_id: None,
            jti: "t".into(),
            secret_prefix: String::new(),
        },
        progress: rustango::mcp::ProgressReporter::disabled(),
        cancel: rustango::mcp::CancelToken::never(),
    }
}

#[test]
fn set_log_level_validates() {
    assert_eq!(
        set_log_level(json!({ "level": "info" })).unwrap(),
        json!({})
    );
    let bad = set_log_level(json!({ "level": "loud" })).unwrap_err();
    assert_eq!(bad.code, rustango::mcp::codes::INVALID_PARAMS);
    let missing = set_log_level(json!({})).unwrap_err();
    assert_eq!(missing.code, rustango::mcp::codes::INVALID_PARAMS);
}

rustango::register_mcp_resource!("rustango://about", "About", "text/plain", || {
    "a test server".to_string()
});

/// A static resource needs no grant to be listed or read, nor to be completed.
#[tokio::test]
async fn completion_suggests_static_resources() {
    let c = ctx(&[]).await;
    let out = complete(&c, json!({ "argument": { "value": "rustango://a" } }))
        .await
        .expect("complete");
    assert_eq!(out["completion"]["values"], json!(["rustango://about"]));
}

#[tokio::test]
async fn completion_suggests_granted_prompts_and_resources_by_prefix() {
    let c = ctx(&["greeter"]).await;
    create_skill(&c.pool, "greeter", "G", "", "", &[])
        .await
        .unwrap();
    add_skill_resource(&c.pool, "greeter", "greet://welcome", "text/plain", "hi")
        .await
        .unwrap();

    // Prefix "gr" matches both the "greeter" prompt and "greet://welcome".
    let out = complete(&c, json!({ "argument": { "name": "x", "value": "gr" } }))
        .await
        .expect("complete");
    let values: Vec<&str> = out["completion"]["values"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(values.contains(&"greeter"));
    assert!(values.contains(&"greet://welcome"));
    assert_eq!(out["completion"]["hasMore"], false);

    // A non-matching prefix yields nothing.
    let none = complete(&c, json!({ "argument": { "value": "zzz" } }))
        .await
        .unwrap();
    assert_eq!(none["completion"]["values"].as_array().unwrap().len(), 0);
}
