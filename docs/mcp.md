# MCP server

The **Model Context Protocol (MCP)** is the open standard for letting an AI agent
(Claude, an IDE assistant, your own LLM app) securely call *your* application's
**tools**, read its **resources**, and use its **prompts**. **Rustango** ships a
production MCP server: register a tool with one macro, mount a router, and any
MCP client can discover and call it over the standard JSON-RPC transport, with
per-agent, **fail-closed** authorization and OAuth 2.1 built in.

This page lets agents **use** your running app. To help an agent **write** the
app, see [Using AI agents with Rustango](ai-agents.md).

[![MCP server in Rustango: an LLM agent connects over JSON-RPC + SSE; the server authenticates the agent's JWT, lists only the tools its granted skills allow, and runs the tool handler against your app's pool](img/mcp.png)](img/mcp.png)

> **New to a term here?** *MCP*, *JSON-RPC*, *tool/resource/prompt*, *agent*,
> *JWT*, *OAuth*? See the [glossary](glossary.md).

> **Source:** `rustango::mcp` (`router`, `tenant_router`, `secure_tenant_router`,
> `secure_tenant_router_from_settings`, `register_mcp_tool!`,
> `register_mcp_resource!`, `McpContext`, `McpAgent`, `McpAuth`, `UnauthedMcpRouter`,
> `issue_agent_token`) and the
> `rustango::tenancy` agent/skill helpers, behind the **`mcp` feature** (OFF by
> default; pulls `tenancy, sse, serializer, openapi, jwt`).
>
> **Runnable version:** every snippet is copied from
> [`mcp_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/mcp_doc.rs)
> (`cargo test -p rustango --features sqlite,mcp --test mcp_doc`); the full
> protocol surface is dogfooded by the `crates/rustango/tests/mcp_*.rs` suite,
> and a runnable server lives in
> [`examples/mcp_demo`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/mcp_demo).

## Table of contents

- [What MCP gives you](#what-mcp-gives-you)
- [Step 1 — Enable the feature](#step-1--enable-the-feature)
- [Step 2 — Define a tool](#step-2--define-a-tool)
- [Step 3 — Mount the server](#step-3--mount-the-server)
- [Step 4 — Authorize agents](#step-4--authorize-agents)
- [The protocol](#the-protocol)
- [Settings](#settings)
- [How to test](#how-to-test) — [the suite](#a-the-test-suite) · [curl](#b-curl-the-json-rpc) · [the visual MCP Inspector](#c-test-it-visually-with-the-mcp-inspector) · [a real client](#d-connect-a-real-mcp-client)
- [Optional vs default build](#optional-vs-default-build)
- [See also](#see-also)

---

## What MCP gives you

A **Rustango** MCP server exposes three things an agent can use, all **hand-registered
for explicit control** (nothing is auto-exposed):

| Primitive | What it is | How it's declared |
|---|---|---|
| **Tool** | a function the agent calls (with typed JSON args) | `register_mcp_tool!` |
| **Resource** | readable content the agent fetches by URI | `register_mcp_resource!` + skill-attached |
| **Prompt** | a reusable instruction template | derived from a granted **skill** |

Every call is **authorized per agent**: an agent's JWT carries the **skills**
(and the tools they unlock) it was granted, and `tools/list` / `tools/call`
**fail closed**: an agent never sees or runs a tool it wasn't granted.

---

## Step 1 — Enable the feature

MCP is the optional `mcp` feature (off by default). Turn it on:

```toml
# Cargo.toml
rustango = { version = "0.99", features = ["mcp"] }
```

It pulls in `tenancy` (agents/skills), `sse` (the notification stream),
`serializer` + `openapi` (tool input schemas), and `jwt` (agent tokens). A build
**without** the feature compiles none of the MCP module. See
[Optional vs default build](#optional-vs-default-build).

---

## Step 2 — Define a tool

A tool is a typed input struct + an async handler, registered at compile time
with `register_mcp_tool!`. The input type derives `serde::Deserialize` and
implements `OpenApiSchema` (which becomes the tool's published JSON Schema):

```rust
use rustango::mcp::{McpContext, McpError};
use serde_json::json;

rustango::register_mcp_tool!(
    "add",
    "Add two integers",
    AddInput,
    |_ctx: McpContext, input: AddInput| async move {
        Ok::<_, McpError>(json!({ "sum": input.a + input.b }))
    },
);

#[derive(serde::Deserialize)]
struct AddInput { a: i64, b: i64 }

impl rustango::api::openapi::OpenApiSchema for AddInput {
    fn openapi_schema() -> rustango::api::openapi::Schema {
        rustango::api::openapi::Schema::object()
            .property("a", rustango::api::openapi::Schema::integer())
            .property("b", rustango::api::openapi::Schema::integer())
            .required(["a", "b"])
    }
}
```

The handler gets an `McpContext { pool, agent, progress, cancel }`: the tenant
DB pool, the authenticated agent, a progress reporter, and a cancellation token.
With these a tool can query your models, report progress on long work, and bail on
cancel. Return any `serde_json::Value` (it's surfaced as the tool's
`structuredContent`) or an `McpError`.

**Resources** are static content registered the same way:

```rust
rustango::register_mcp_resource!(
    "rustango://about", "About", "text/plain",
    || "This server exposes the demo tools.".to_string(),
);
```

**Prompts** come from **skills** (next step): a skill's instructions become a
prompt the agent can fetch.

---

## Step 3 — Mount the server

Pick a mount to match your deployment; each ends in an `axum::Router` you nest
under a prefix (conventionally `/mcp`):

| Mount | Tenancy | Auth | Use for |
|---|---|---|---|
| `mcp::secure_tenant_router()` | multi-tenant | **agent JWT** | the real thing |
| `mcp::secure_tenant_router_from_settings(&s)` | multi-tenant | agent JWT | production (CORS, rate-limit, SSE, body cap from `[mcp]`) |
| `mcp::router(pool)` | single-tenant | your auth layer, or none on purpose | transport only (`initialize`/`ping`) |
| `mcp::tenant_router()` | multi-tenant | your auth layer, or none on purpose | transport only (per-request pool) |

`mcp::router(pool)` and `mcp::tenant_router()` check no agent token, so they return an `UnauthedMcpRouter`, not a `Router`. `.with_auth(..)`, `.with_custom_auth(..)` and `.allow_unauthenticated(..)` each turn it into the `Router`; nothing else mounts it. To mount one: mount one with `.with_auth(McpAuth::signed_in())` (or `McpAuth::superuser()`, `McpAuth::permission("codename")`), with `.with_custom_auth(layer, "what it checks")` for your own auth layer, or with `.allow_unauthenticated("reason")`. The last two log the reason. Either way only `initialize` and `ping` answer without an agent. `McpAuth` looks up the user of the request's tenant, so use it with `tenant_router()`. With `router(pool)` there is no tenant and it always answers `401`: use your own layer there.

Tools require the **authed** path (an agent context), so production servers use
`secure_tenant_router*`:

```rust
use rustango::mcp;

let api = axum::Router::new()
    .nest("/mcp", mcp::secure_tenant_router_from_settings(&settings.mcp));
// hand `api` to your tenancy Cli/Builder as usual
```

With several backends compiled in, the default tenant type is Postgres. For a
SQLite or MySQL tenancy use `secure_tenant_router_from_settings_for::<sqlx::Sqlite>`
(or `tenant_router_authed_for`). Without `config`,
`secure_tenant_router_for::<sqlx::Sqlite>()` is `secure_tenant_router()` for that backend.

The authed router mounts: `POST {prefix}` (JSON-RPC), `GET {prefix}` (SSE
notifications), `POST {prefix}/token` (credential → JWT), `POST {prefix}/oauth/token`
(OAuth 2.1), and the two `.well-known/*` discovery documents. It signs agent
tokens with `RUSTANGO_SESSION_SECRET`. If that is unset, or is not base64 that
decodes to at least 32 bytes,
off the prod tier it uses the tenant session key saved in `./var/`; on prod it
logs a warning and uses a random per-process key, so tokens die on restart.
Each process keeps at most 8 open SSE streams per agent and 256 per tenant; past
that `GET {prefix}` answers `429`. Set `RUSTANGO_MCP_SSE_PER_AGENT` /
`RUSTANGO_MCP_SSE_PER_TENANT` to change them (`0` is no cap).
With several replicas, see [Several processes](#several-processes).

Some OAuth clients look for the authorization server's document at the root of
the host, with the prefix at the end:
`/.well-known/oauth-authorization-server/mcp`. A router nested under `/mcp`
cannot answer there. If your client needs it, send that path to the document:

```rust
use axum::{response::Redirect, routing::get};
use rustango::mcp;

let api = axum::Router::new()
    .nest("/mcp", mcp::secure_tenant_router_from_settings(&settings.mcp))
    .route(
        "/.well-known/oauth-authorization-server/mcp",
        get(|| async { Redirect::temporary("/mcp/.well-known/oauth-authorization-server") }),
    );
```

The document names the host of the request, so one route serves every tenant.

### Several processes

A client's stream is open on one pod. A grant may happen on another, or in
`manage grant-skill`. By default the client is not told. Turn on shared events
and it is:

```rust
use rustango::{manage::Cli, mcp::McpEvents};

Cli::new().tenancy().mcp_events(McpEvents::new()).run().await?;
```

- `grant_skill`, `revoke_skill` and `add_skill_tools` then write one row to the
  tenant's `rustango_events` table, in the same transaction as the change. The
  change and its news are saved together or not at all: if the row cannot be
  written, the grant fails. Run `migrate` first, it creates the table.
- The row holds the agent's id and what changed. The client lists its tools
  again under its own token.
- Each process looks once a second, only at tenants with an open stream here. A
  tenant without one costs no query.
- Events are signed with `RUSTANGO_SESSION_SECRET`. On prod `runserver` and
  `run-workers` do not start without it. Other verbs, like `migrate`, need it
  only when they change a grant, like `grant-skill`. While you change the secret, add
  `.previous_secret(old)`; `.secret(key)` uses another key.
- An app without `Cli` calls `McpEvents::new().install()?` at boot. It gives
  `McpEventsError::Secret` on prod without a valid secret, and
  `McpEventsError::AlreadyInstalled` when events are already on with other
  secrets. The same settings twice are fine.
- `Cli::mcp_events` without `.tenancy()` is refused at start.

| `McpEvents` option | Default | Meaning |
|---|---|---|
| `.secret(key)` | `RUSTANGO_SESSION_SECRET`; off prod, else the key file in `./var/` | Signs events; the same in every process |
| `.previous_secret(key)` | none | Also accepted while you change the secret |

`notify_tools_list_changed` and its sisters, progress frames and
`notifications/cancelled` still work inside one process only.

| Stream cap | Default | Counts |
|---|---|---|
| `RUSTANGO_MCP_SSE_PER_AGENT` | 8 | one agent, in one process |
| `RUSTANGO_MCP_SSE_PER_TENANT` | 256 | one tenant, in one process |
| `RUSTANGO_MCP_SSE_PER_AGENT_CLUSTER` | off | one agent, over all processes |

Past a cap the client gets `429`. The first two count one process. To cap an agent over all of them, set
`RUSTANGO_MCP_SSE_PER_AGENT_CLUSTER` (off by default, 256 at most) and give the
app a [shared cache](caching.md). Each open stream holds one place there and
renews it every 30 seconds; a crashed pod's places come free after 90. The
per-process caps stay on too. While the cache is down, streams still open under
the per-process caps, with a warning in the log, and are counted again within a
minute of its return.

The `initialize` handshake is a plain JSON-RPC POST. On the authed mount every
POST needs a Bearer token, `initialize` and `ping` included; an unauthed call
gets `401`.

```json
// → POST /mcp
{ "jsonrpc": "2.0", "id": 1, "method": "initialize",
  "params": { "protocolVersion": "2025-06-18", "capabilities": {},
              "clientInfo": { "name": "my-client", "version": "0" } } }

// ← 200
{ "jsonrpc": "2.0", "id": 1, "result": {
    "protocolVersion": "2025-06-18",
    "serverInfo": { "name": "rustango", "version": "0.99.6" },
    "capabilities": { "tools": { "listChanged": true }, "prompts": { "listChanged": true },
                      "resources": { "listChanged": true, "subscribe": false },
                      "logging": {}, "completions": {} } } }
```

To give agents server-wide guidance, call
`rustango::mcp::register_instructions("…")` at startup. The text is sent as
`instructions` in the `initialize` reply; without a call the field is left out.
Several calls (a library and its app, say) are joined with a blank line in call
order; a blank or repeated text is skipped.

---

## Step 4 — Authorize agents

Authorization is **skill-based and fail-closed**. You provision an **agent**
(which gets a one-time secret), define a **skill** that bundles tools (and
resources/prompt), then **grant** the skill to the agent in a tenant:

```rust
use rustango::tenancy::{create_agent, create_skill, grant_skill};

// 1. Provision an agent — returns a one-time `name`.`secret` credential.
let issued = create_agent(&pool, "calc-bot").await?;

// 2. A skill bundles tools (here, the `add` tool) + a prompt body.
create_skill(&pool, "calculator", "Calculator", "does arithmetic",
                  "You are a precise calculator.", &["add".into()]).await?;

// 3. Grant it to the agent in tenant "acme".
grant_skill(&pool, &rustango::core::tenant::TenantSlug::new(1, "acme"), "calc-bot", "calculator").await?;
```

**Add tools to a skill later.** `create_skill` makes a skill once, with all its
tools or not at all. To give an
existing skill more tools, call `add_skill_tools`. `tenant` is the request's
`TenantSlug`.

```rust
use rustango::tenancy::add_skill_tools;

let added = add_skill_tools(&pool, &tenant, "calculator",
                            &["add".into(), "subtract".into()]).await?;
// added == 1: `add` was already there.
```

It adds only the names the skill does not have yet, so you can call it at every
start. All names are saved, or none. If something was new, the agents connected
to this process are told that the tool list changed, and with
[`McpEvents`](#several-processes) those on every other process too. Every agent can
use the new tool with its next request. A name that no tool is registered under is saved
too, with a warning in the log: check your spelling.

**Change a skill later.** `update_skill` sets only what you name. Its tool list is
the whole new one: a tool that is not in it is taken away.

```rust
use rustango::tenancy::{update_skill, SkillChanges};

let changes = SkillChanges::new()
    .instructions("You are a precise calculator. Show each step.")
    .tools(["add", "subtract"]);
let changed = update_skill(&pool, &tenant, "calculator", changes).await?;
// changed == false when the skill was like this already.
```

`upsert_skill` takes the same values and creates the skill when it is missing. Call it
at each start, for each tenant, and a new release of your app brings its skills up to
date. Both save everything or nothing and tell connected agents, like
`add_skill_tools`. Agents and user keys keep the skill, so they have the new tools, and
lose the old ones, with their next request.

The client exchanges its credential for a **tenant-pinned, scoped JWT** at
`POST /mcp/token` (or the OAuth `client_credentials` flow at `/mcp/oauth/token`).
The server resolves the grant into the token's `skills` + `tools` claims; every
request re-verifies it.

**Or skip the exchange entirely:** the raw `prefix.secret` credential
itself is accepted as the Bearer token. Paste the show-once key straight into
any MCP client:

```bash
claude mcp add --transport http my-app https://acme.example/mcp \
  --header "Authorization: Bearer 3f9c1a2b.7d…"
```

On the raw-key path the server verifies the secret (argon2, with a short
process-local cache so the hash isn't recomputed per request), re-checks
liveness, and resolves grants **on every request**: a user-owned key always
reflects its owner's live RBAC. The JWT path does the same: each request
re-checks that the agent (and its owner) is active and its secret not rotated,
and reads grants from the rows, not the claims. So revocation applies at once on
both paths. Set `[mcp] rate_limit_per_minute` in production to
bound verification work. The effect, verified end to end:

```rust
// tools/list returns ONLY the granted tool, with its JSON Schema:
let listed = list_tools(&agent);                       // → { "tools": [ { "name": "add", … } ] }

// tools/call runs the handler and returns a structured result:
let out = call_tool(ctx, json!({ "name": "add", "arguments": { "a": 2, "b": 3 } })).await?;
assert_eq!(out["structuredContent"]["sum"], 5);

// An agent WITHOUT the grant sees an empty list and is refused:
//   list_tools(&ungranted) → { "tools": [] }
//   call_tool(ungranted, "add") → Err(code = TOOL_FORBIDDEN)
```

Tokens are tenant-pinned: a token minted for `acme` is rejected against any other
tenant (cross-tenant replay → 401). Rotating the secret or deactivating the agent
refuses its tokens on the next request; a JTI revoked through the
`JwtLifecycle` is refused too.

An agent token's subject is a `core::AgentId` (a `rustango_agents.id`), never a user id. Read it from verified claims
with `claims.agent_id_in(&tenant)`: it returns the `AgentId` only for an agent token pinned to that tenant, and a
`ClaimsError` otherwise (`NotAnAgentToken` for a user token, a tenant error for another tenant's). `user_id_in` is its
counterpart and refuses an agent token with `NotAUserToken`.

### Who the handler sees

A tool handler gets the verified agent as `ctx.agent`, a `McpAgent`:
`agent_id` (an `AgentId`), `tenant`, `org_id`, `skills`, `tools`, `jti`, and
`user_id`, an `Option<UserId>`: `Some` for a user-owned key, `None` for a machine
agent. Scope a handler's queries to `user_id` so a personal key never reads
another member's rows. `.get()` on either id gives the raw `i64`.
`mcp::auth::issue_agent_token` takes the same typed ids.

The skill tables (`rustango_agent_skills`, `rustango_agent_skill_tools`,
`rustango_agent_skill_permissions`, `rustango_agent_skill_resources`) are
admin-only: `ViewSet::for_model` and the template views panic at mount on them.
The admin still serves them. Skill and permission codenames match exactly on every
backend, so `POST.VIEW` does not grant what `post.view` does.

### User-owned keys (permission-driven capabilities)

The agents above are standalone machine identities. A member can instead
generate a **personal key** (a user-owned agent), so an LLM acts *on their
behalf*, with capabilities that follow the tenant's existing **RBAC** instead
of a list pinned onto the key.

Two pieces wire it up:

```rust
use rustango::tenancy::{create_user_key, create_skill, map_skill_to_permission};

// 1. Map a skill to a permission codename. Any user-owned key whose owner
//    holds `mcp.coach` is then granted this skill's tools + prompt + resources.
create_skill(&pool, "coach", "Coach", "logs workouts",
                  "You are the member's coach.", &["log_set".into()]).await?;
map_skill_to_permission(&pool, "coach", "mcp.coach").await?;

// 2. The member generates a key — a one-time `name`.`secret`, shown once.
//    `&[]` = a FULL key: everything the owner is entitled to. Pass skill
//    codenames to SCOPE the key to a single skill or a skillset instead —
//    always bounded by the owner's entitlement (you can't exceed your perms):
let issued = create_user_key(&pool, user_id, "Alice's phone", &[]).await?;
// scoped: create_user_key(&pool, user_id, "coach bot", &["coach".into()]).await?;
println!("copy once: {}", issued.token);
```

At token-issue the server calls
[`resolve_user_agent_grants`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/src/tenancy/agents.rs),
the owner's effective permissions (`user_permissions`, i.e. roles + direct
grants − denials) select the mapped skills, whose tools/prompts/resources are
flattened into the JWT's `skills`/`tools` claims. So `tools/list`,
`tools/call`, `prompts/get`, and `resources/read` are **all** gated by RBAC,
with no change to those handlers. The owning user rides in the token's `uid`
claim; a tool handler reads it as `ctx.agent.user_id` to scope work to that
member. Revoke fresh capabilities by changing the user's permissions (they
re-resolve on the next request); revoke the key itself with
`revoke_user_key(&pool, user_id, agent_id)`. List a member's keys with
`list_user_keys(&pool, user_id)`. Deleting the user in the admin deletes the keys
too; code that deletes users itself calls `delete_user_keys(&pool, user_id)`.

**Per-key scope vs per-user entitlement.** Skills reach a key along two axes:
the owner's **entitlement** (superuser → every skill; otherwise the skills
mapped to a permission they hold) and the key's **scope** (skills pinned at
creation). An unscoped key (`skills = &[]`) gets the owner's full entitlement;
a scoped key (`skills = &["coach", …]`) is limited to those, and gets nothing
once its last pinned skill is revoked. Resolution always
re-intersects scope with the *current* entitlement. So a key can never exceed
the owner's permissions, and losing a permission narrows every key on the next
request. Scoping to a skill the owner isn't entitled to is refused at creation.

Standalone agents are unaffected: a machine agent (`user_id = None`) still
uses only its explicit `grant_skill` grants.

### From the CLI (`manage` verbs)

Everything above is also available out of the box through the tenancy-aware
`manage` dispatcher (these verbs compile in with the `mcp` feature). Each is
tenant-scoped and takes a `<slug>`:

| Verb | What it does |
|---|---|
| `create-agent <slug> <name>` | Provision a machine agent; prints its `prefix.secret` **once**. |
| `rotate-agent-secret <slug> <name>` | Issue a fresh secret, invalidating the old one. |
| `list-agents <slug>` | List a tenant's agents (id, name, status, prefix). |
| `create-skill <slug> <codename> [--name ..] [--description ..] [--tools a,b] [--instructions ..]` | Define a skill (a bundle of tools + prompt). |
| `update-skill <slug> <codename> [--name ..] [--description ..] [--tools a,b] [--instructions ..]` | Change a skill. Only the flags you give change; `--tools` is the whole new list. |
| `grant-skill <slug> <agent> <skill>` | Grant a skill to an agent. |
| `revoke-skill <slug> <agent> <skill>` | Revoke a skill from an agent. |
| `list-skills <slug>` | List a tenant's skills. |
| `create-user-key <slug> <username> [--label <l>] [--skill <codename>]…` | Issue a **user-owned key**; prints its token **once**. Repeat `--skill` to scope the key to a single skill or a skillset; omit for a full key (default label = username). |
| `list-user-keys <slug> <username>` | List a user's personal keys (id, label, created-at). |
| `revoke-user-key <slug> <username> <key_id>` | Revoke one of a user's personal keys by id (ownership-verified). |
| `map-skill-permission <slug> <skill> <permission>` | Map a skill to a permission codename. Idempotent. Any user key whose owner holds `<permission>` gains the skill. |
| `unmap-skill-permission <slug> <skill> <permission>` | Remove a skill↔permission mapping. |

The **permission → skill → tools** flow end to end:

```console
# 1. Define the skill and map it to a permission codename.
$ cargo run -- create-skill acme coach --tools log_set --instructions "You are the member's coach."
$ cargo run -- map-skill-permission acme coach mcp.coach

# 2. Grant the permission to the member (roles or direct — see grant-perm),
#    then issue their personal key.
$ cargo run -- grant-perm acme alice mcp.coach
$ cargo run -- create-user-key acme alice --label "Alice's phone"
created key #7 for user `alice` in tenant `acme` (label `Alice's phone`, scope full (owner's permissions))
  token: 3f9c1a2b.7d…            # copy once — never shown again
  store this safely — it won't be shown again

# …or scope the key to a single skill / skillset (repeat --skill):
$ cargo run -- create-user-key acme alice --label "coach bot" --skill coach
```

Alice's key now resolves the `coach` skill's tools on every request because
she holds `mcp.coach`. Change her permissions and the capabilities re-resolve on
her next request; revoke the key itself with `revoke-user-key`. The same key id is
distinguishable from machine agents in the tenant admin (the `Agent` list shows
`user_id`).

The auto-admin surfaces these too: `Agent`, `AgentSkill`, `AgentSkillPermission`
(and `AgentGrant`) each render an auto-CRUD table in the tenant admin, so the
skill↔permission mappings can be reviewed and edited without the CLI.

---

## The protocol

JSON-RPC 2.0 (protocol version `2025-06-18`) over HTTP POST, with an optional SSE
stream (`GET {prefix}`) for server→client notifications. Methods:

| Method | Auth | Purpose |
|---|---|---|
| `initialize` · `ping` | on the authed mount | handshake + liveness |
| `tools/list` · `tools/call` | yes | discover + invoke tools (granted only) |
| `prompts/list` · `prompts/get` | yes | skill-derived prompts |
| `resources/list` · `resources/read` · `resources/templates/list` | yes | static + skill resources |
| `logging/setLevel` · `completion/complete` | yes | log level + prefix completion |
| `notifications/progress` · `notifications/*/list_changed` | — | server→client over SSE |
| `notifications/cancelled` | — | client cancels an in-flight call |

A failed tool *handler* returns a normal result with `isError: true` (the agent
can react); protocol-level problems (unknown/forbidden tool, bad params) return a
JSON-RPC `error` with codes like `-32002` (`TOOL_NOT_FOUND`), `-32003`
(`TOOL_FORBIDDEN`), `-32602` (`INVALID_PARAMS`). Long tools report progress and
honor cancellation via the `McpContext`.

Each `tools/call` writes an audit-log entry with the tool name and its arguments.
Values under sensitive keys (`password`, `token`, `secret`, …) are redacted.
An audit failure only logs a warning; the call still runs.
Rows the tool changes are logged under the same agent, as `mcp:agent:<id>`.

---

## Settings

The `[mcp]` section (read by `secure_tenant_router_from_settings`):

```toml
[mcp]
prefix                = "/mcp"   # not applied by the router: pass
                                 # settings.mcp.prefix() to .nest() yourself
token_ttl_secs        = 900      # agent access-token lifetime (15 min)
enable_sse            = true     # serve the GET {prefix} SSE stream
allowed_origins       = []       # CORS allow-list (empty = same-origin only)
rate_limit_per_minute = 0        # per-IP cap (0/unset = unlimited)
max_tools_listed      = 0        # page size of every */list (0/unset = unlimited)
max_body_bytes        = 1048576  # JSON-RPC body cap — raise for tools that
                                 # accept inline payloads (base64 uploads)
```

---

## How to test

### (a) The test suite

The whole protocol is covered by `crates/rustango/tests/mcp_*.rs` + the doc's
backing test. Run them with the feature on:

```bash
# The doc's headline flow (register → initialize → grant → list → call → fail-closed):
cargo test -p rustango --features sqlite,mcp --test mcp_doc

# Slices + end-to-end + OAuth + settings:
cargo test -p rustango --features sqlite,mcp,config --test 'mcp_*'
```

### (b) curl the JSON-RPC

Boot the demo (next section) and talk to it directly. The demo guards **every**
method behind an agent token (an unauthed call returns `401` with a JSON-RPC error body, code `-32001`), so mint one first
(the demo prints the agent secret on boot):

```bash
TOKEN=$(curl -sX POST http://localhost:8090/mcp/token \
  -H 'content-type: application/json' -d '{"name":"demo-bot","secret":"<printed-secret>"}' \
  | jq -r .access_token)

# initialize:
curl -sX POST http://localhost:8090/mcp -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"curl","version":"0"}}}'

# tools/call — only the granted `add` tool is callable:
curl -sX POST http://localhost:8090/mcp -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add","arguments":{"a":2,"b":3}}}'
# → { ... "result": { "structuredContent": { "sum": 5 }, "isError": false } }
```

### (c) Test it visually with the MCP Inspector

The [MCP Inspector](https://github.com/modelcontextprotocol/inspector) is the
official visual client. Connect it to your server and click through tools,
resources, and prompts. Run the demo, then the Inspector:

```bash
# 1. Start the demo MCP server (seeds an `acme` tenant + `demo-bot` agent + the `add` tool):
cd crates/rustango/examples/mcp_demo && cargo run   # serves on http://localhost:8090/mcp

# 2. Launch the Inspector (opens a browser UI on http://localhost:6274):
npx @modelcontextprotocol/inspector
```

In the Inspector: set the transport to **Streamable HTTP** and the URL to
`http://localhost:8090/mcp`. Open **Authentication → Custom Headers**, add a
header `Authorization` with value `Bearer <token>` (mint the token with the
`/mcp/token` call above), flip the row on, then **Connect**.

Switch to the **Tools** tab and click **List Tools**. You'll see *only* the
`add` tool the agent's skill grants, with its JSON Schema. Select it, enter
`a = 2`, `b = 3`, and **Run Tool**:

[![The MCP Inspector connected to the Rustango demo over Streamable HTTP, showing the granted `add` tool and its a/b input schema](img/mcp-inspector-tools.png)](img/mcp-inspector-tools.png)

The call returns a structured result, `{ "sum": 5 }`, and the request shows up
in the History pane (`initialize` → `tools/list` → `tools/call`):

[![The same Inspector after running the tool: Tool Result Success with structured content { sum: 5 }, and the JSON-RPC call history](img/mcp-inspector-call.png)](img/mcp-inspector-call.png)

### (d) Connect a real MCP client

Point Claude Code (or any MCP client) at the running server, passing the agent
token as a header (mint it with the `/mcp/token` call above):

```bash
claude mcp add --transport http rustango-demo http://localhost:8090/mcp \
  --header "Authorization: Bearer $TOKEN"
```

Then ask the agent to add two numbers. It discovers and calls the `add` tool
over the same protocol the Inspector used.

---

## Optional vs default build

The feature is fully gated: the entire `rustango::mcp` module is behind
`#[cfg(feature = "mcp")]`, so it never affects apps that don't opt in:

```bash
cargo build -p rustango                 # default — MCP module NOT compiled
cargo build -p rustango --features mcp  # MCP server compiled + linked
```

A default app carries zero MCP code, dependencies, or routes; enabling the
feature is the only thing that turns it on.

---

## See also

- [OpenAPI](openapi.md): the JSON Schema machinery a tool's input reuses.
- [JWT auth API](auth-jwt-api.md) · [Auth backends](auth-backends.md): the token
  lifecycle agent auth is built on.
- [Security guide](security.md): fail-closed authorization, secrets, rate limits.
- [Background jobs](jobs.md): run a long tool's work off the request.
