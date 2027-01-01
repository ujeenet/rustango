# MCP server

MCP (Model Context Protocol) lets an AI agent call functions of your app as tools; rustango serves them over HTTP with a login and rights for each agent. Cargo feature: `mcp`; other names: AI tools, agent API, tool calling, function calling.

## When to use

- Use it when AI agents should use your running app.
- Don't use it to help an agent write the app: for that read the card index, `llms.txt`.
- For normal clients use a [ViewSet](viewsets.md).

## Cargo feature

`mcp` (not in `batteries`). It turns on `tenancy`, because agents log in to a tenant.

## Example

```rust
use rustango::api::openapi::{OpenApiSchema, Schema};
use rustango::mcp::{McpContext, McpError};
use serde_json::json;

#[derive(serde::Deserialize)]
struct AddInput {
    a: i64,
    b: i64,
}

// The description of the input that the agent gets.
impl OpenApiSchema for AddInput {
    fn openapi_schema() -> Schema {
        Schema::object()
            .property("a", Schema::integer())
            .property("b", Schema::integer())
            .required(["a", "b"])
    }
}

rustango::register_mcp_tool!(
    "add",
    "Add two whole numbers",
    AddInput,
    |_ctx: McpContext, input: AddInput| async move {
        Ok::<_, McpError>(json!({ "sum": input.a + input.b }))
    },
);

fn main() {
    // Every request needs an agent token. Hand this router to the tenancy app.
    let _api: axum::Router =
        axum::Router::new().nest("/mcp", rustango::mcp::secure_tenant_router());
}
```

Then give an agent the right to call it: `create_agent`, `create_skill` with `&["add".into()]`, `grant_skill` (all in `rustango::tenancy`). To keep a skill's tools in step with the app, call `upsert_skill` with `SkillChanges::new().tools(["add"])` at each start.

## Options

- `ctx.pool` is the tenant's database, `ctx.agent` the caller, `ctx.progress` and `ctx.cancel` are for long work.
- `[mcp]` settings with `secure_tenant_router_from_settings(&settings.mcp)`: `rate_limit_per_minute`, `allowed_origins`, `max_body_bytes` (1 MiB).
- `Cli::mcp_events(McpEvents::new())`: open streams on every server hear at once that a skill was granted or changed. Needs `migrate` and the same `RUSTANGO_SESSION_SECRET` everywhere.
- `RUSTANGO_MCP_SSE_PER_AGENT_CLUSTER=4`: at most 4 open streams per agent over all servers. Needs a shared cache.

## Errors

- `McpEventsError::AlreadyInstalled`: `McpEvents` was turned on twice with different secrets.
- 401: no token, or a token of another tenant. `TOOL_FORBIDDEN`: the agent has no skill with this tool.

## Traps

- An agent without a granted skill sees an empty tool list. That is on purpose.
- `secure_tenant_router()` is for the default database type; on SQLite or MySQL use `secure_tenant_router_for::<sqlx::Sqlite>()`.
- Tools can be tricked by the text an agent reads. Check rights and values inside the tool.
- Set `RUSTANGO_SESSION_SECRET` in production, or tokens die at every restart.

## Full guide

[MCP](https://github.com/ujeenet/rustango/blob/main/docs/mcp.md)
