//! A Model Context Protocol server, so an outside agent can use your
//! app over JSON-RPC 2.0 and Streamable HTTP.
//!
//! What is here: the JSON-RPC envelope, the transport (`POST` for
//! requests, `GET` for an SSE notification stream), the
//! `initialize` and `ping` methods, agent authentication with scoped
//! JWTs, [`tools`], [`resources`]
//! and prompts, [`progress`] reporting with
//! cancellation, signed cursor pagination for `*/list`,
//! [`oauth`] discovery, and the
//! [`utilities`] methods.
//!
//! Behind the `mcp` Cargo feature.
//!
//! ## Mounting
//!
//! ```ignore
//! // Many tenants, every request with an agent token:
//! let api = axum::Router::new().nest("/mcp", rustango::mcp::secure_tenant_router());
//!
//! // One tenant, transport only (`initialize`, `ping`): tools need an
//! // agent token.
//! let mcp = rustango::mcp::router(pool).allow_unauthenticated("no tools here");
//! let api = axum::Router::new().nest("/mcp", mcp);
//! rustango::manage::Cli::new().api(api).run().await?;
//! ```
//!
//! [`router`] and [`tenant_router`] check no token, so they mount only
//! behind an [`McpAuth`] (it needs a tenant, so not with [`router`]), a `.with_custom_auth(layer, "what it checks")`,
//! or with `.allow_unauthenticated("reason")`.
//! Either way, the client starts with `initialize` to agree on
//! capabilities, acks with `notifications/initialized`, and can then
//! `ping` to check the server is alive.

pub mod auth;
pub(crate) mod cluster;
mod handlers;
pub mod notifications;
pub mod oauth;
mod pagination;
pub mod progress;
pub mod resources;
mod router;
#[cfg(all(feature = "manage", feature = "csrf"))]
pub(crate) use router::post_endpoints;
// Read by the manage CSRF layer and its settings test.
#[cfg(all(
    feature = "manage",
    any(feature = "csrf", all(test, feature = "config"))
))]
pub(crate) use router::DEFAULT_PREFIX;
pub mod tools;
mod transport;
mod types;
pub mod utilities;

pub use auth::{issue_agent_token, verify_agent_token, verify_raw_agent_credential, McpAgent};
pub use cluster::{McpEvents, McpEventsError};
pub use handlers::register_instructions;
pub use notifications::{
    notify_prompts_list_changed, notify_resources_list_changed, notify_tools_list_changed,
};
pub use oauth::{authorization_server_metadata, protected_resource_metadata};
pub use progress::{cancel, CancelToken, ProgressReporter};
pub use resources::{get_prompt, list_prompts, list_resources, read_resource, McpResource};
pub use router::{
    router, secure_tenant_router, secure_tenant_router_for, tenant_router, tenant_router_authed,
    tenant_router_authed_for, McpAuth, UnauthedMcpRouter,
};
#[cfg(feature = "config")]
pub use router::{secure_tenant_router_from_settings, secure_tenant_router_from_settings_for};
pub use tools::{
    call_tool, list_tools, McpContext, McpError, McpTool, McpToolFuture, McpToolHandler,
};
// Hidden, but `pub` because `register_mcp_tool!` expands to it.
#[doc(hidden)]
pub use tools::{JsonValue, __deserialize_args, __schema_of};
pub use types::{
    codes, Implementation, InitializeResult, JsonRpcError, JsonRpcRequest, JsonRpcResponse,
    ServerCapabilities, JSONRPC_VERSION, PROTOCOL_VERSION,
};
