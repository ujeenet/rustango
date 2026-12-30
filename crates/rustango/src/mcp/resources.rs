//! Prompts and resources, the MCP skill surface beyond tools.
//!
//! **Prompts.** Every skill an agent was granted is a prompt, and its
//! `instructions` field is the prompt body. `prompts/list` and
//! `prompts/get` cover granted skills only.
//!
//! **Resources.** `resources/list` and `resources/read` return the
//! resources attached to granted skills, plus any static ones the app
//! declared with [`register_mcp_resource!`]. Static resources are
//! always available.
//!
//! [`register_mcp_resource!`]: crate::register_mcp_resource

use serde_json::{json, Value};

use super::tools::McpContext;
use super::types::{codes, JsonRpcError};

// ---------------------------------------------------------------- prompts

/// `prompts/list`: one entry per granted skill.
///
/// # Errors
/// A database failure while loading the grants.
pub async fn list_prompts(ctx: &McpContext) -> Result<Value, JsonRpcError> {
    let skills = crate::tenancy::skills_by_codenames(&ctx.pool, &ctx.agent.skills)
        .await
        .map_err(internal)?;
    let prompts: Vec<Value> = skills
        .iter()
        .map(|s| json!({ "name": s.codename, "description": s.description, "arguments": [] }))
        .collect();
    Ok(json!({ "prompts": prompts }))
}

/// `prompts/get`: return a granted skill's instructions as a prompt
/// message. A name the agent was not granted is an error.
///
/// # Errors
/// `INVALID_PARAMS` when `name` is missing, `TOOL_FORBIDDEN` when
/// the agent has no grant for it, and an internal error on a
/// database failure.
pub async fn get_prompt(ctx: &McpContext, params: Value) -> Result<Value, JsonRpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| JsonRpcError::invalid_params("prompts/get requires a string `name`"))?;
    if !ctx.agent.skills.iter().any(|s| s == name) {
        return Err(JsonRpcError::new(
            codes::TOOL_FORBIDDEN,
            format!("prompt `{name}` is not granted to this agent"),
        ));
    }
    let skill = crate::tenancy::skills_by_codenames(&ctx.pool, &[name.to_owned()])
        .await
        .map_err(internal)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            JsonRpcError::new(codes::TOOL_FORBIDDEN, format!("unknown prompt: {name}"))
        })?;
    Ok(json!({
        "description": skill.description,
        "messages": [{
            "role": "user",
            "content": { "type": "text", "text": skill.instructions },
        }],
    }))
}

// -------------------------------------------------------------- resources

/// A resource registered at compile time.
#[non_exhaustive]
pub struct McpResource {
    /// The URI, which is what `resources/read` looks up.
    pub uri: &'static str,
    /// A name for people to read.
    pub name: &'static str,
    /// MIME type.
    pub mime_type: &'static str,
    /// Builds the body.
    pub read: fn() -> String,
}

impl McpResource {
    /// One registration, for `inventory::submit!`.
    #[must_use]
    pub const fn new(
        uri: &'static str,
        name: &'static str,
        mime_type: &'static str,
        read: fn() -> String,
    ) -> Self {
        Self {
            uri,
            name,
            mime_type,
            read,
        }
    }
}

inventory::collect!(McpResource);

fn static_resource(uri: &str) -> Option<&'static McpResource> {
    inventory::iter::<McpResource>
        .into_iter()
        .find(|r| r.uri == uri)
}

/// `resources/list`: the granted skills' resources, plus the static
/// ones.
///
/// # Errors
/// A database failure while loading the skill resources.
pub async fn list_resources(ctx: &McpContext) -> Result<Value, JsonRpcError> {
    let mut out: Vec<Value> = inventory::iter::<McpResource>
        .into_iter()
        .map(|r| json!({ "uri": r.uri, "name": r.name, "mimeType": r.mime_type }))
        .collect();

    let skill_resources = crate::tenancy::resources_for_skills(&ctx.pool, &ctx.agent.skills)
        .await
        .map_err(internal)?;
    push_skill_resources(&mut out, &skill_resources);
    Ok(json!({ "resources": out }))
}

/// Every URI `resources/list` shows this agent; one may come twice.
pub(super) async fn visible_uris(ctx: &McpContext) -> Result<Vec<String>, JsonRpcError> {
    let skill_resources = crate::tenancy::resources_for_skills(&ctx.pool, &ctx.agent.skills)
        .await
        .map_err(internal)?;
    let fixed = inventory::iter::<McpResource>
        .into_iter()
        .map(|r| r.uri.to_owned());
    Ok(fixed
        .chain(skill_resources.into_iter().map(|r| r.resource_uri))
        .collect())
}

/// Add each skill resource once per URI, after any static one of that URI.
/// `name` is required: `data.name`, else the URI's last segment.
fn push_skill_resources(out: &mut Vec<Value>, skill: &[crate::tenancy::AgentSkillResource]) {
    for r in skill {
        if out.iter().any(|e| e["uri"] == r.resource_uri.as_str()) {
            continue;
        }
        let uri = r.resource_uri.as_str();
        let name = r
            .data
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .or_else(|| {
                uri.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .filter(|n| !n.is_empty())
            })
            .unwrap_or(uri);
        out.push(json!({ "uri": uri, "name": name, "mimeType": r.mime }));
    }
}

/// `resources/read`: read a static resource, or a skill resource,
/// by URI. A skill resource reads only when its skill was granted.
///
/// # Errors
/// `INVALID_PARAMS` when `uri` is missing, and `TOOL_FORBIDDEN` when
/// the URI is neither static nor reachable through a granted skill.
pub async fn read_resource(ctx: &McpContext, params: Value) -> Result<Value, JsonRpcError> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or_else(|| JsonRpcError::invalid_params("resources/read requires a string `uri`"))?;

    // A static resource is always readable.
    if let Some(r) = static_resource(uri) {
        return Ok(contents(uri, r.mime_type, (r.read)()));
    }

    // Otherwise it must belong to a skill the agent was granted.
    let skill_resources = crate::tenancy::resources_for_skills(&ctx.pool, &ctx.agent.skills)
        .await
        .map_err(internal)?;
    let res = skill_resources
        .into_iter()
        .find(|r| r.resource_uri == uri)
        .ok_or_else(|| {
            JsonRpcError::new(
                codes::TOOL_FORBIDDEN,
                format!("resource `{uri}` is not available to this agent"),
            )
        })?;
    let text = res
        .data
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| res.data.to_string());
    Ok(contents(uri, &res.mime, text))
}

fn contents(uri: &str, mime: &str, text: String) -> Value {
    json!({ "contents": [{ "uri": uri, "mimeType": mime, "text": text }] })
}

fn internal(e: crate::tenancy::AgentError) -> JsonRpcError {
    JsonRpcError::internal_logged(e)
}

/// Register a resource that every authenticated agent can read, with
/// no skill grant needed.
///
/// ```ignore
/// rustango::register_mcp_resource!(
///     "rustango://about", "About", "text/plain",
///     || "rustango MCP server".to_string(),
/// );
/// ```
#[macro_export]
macro_rules! register_mcp_resource {
    ($uri:expr, $name:expr, $mime:expr, $read:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::mcp::McpResource::new(
                $uri,
                $name,
                $mime,
                {
                    fn __rustango_mcp_resource_read() -> ::std::string::String {
                        ($read)()
                    }
                    __rustango_mcp_resource_read
                },
            )
        }
    };
}

#[cfg(test)]
mod list_tests {
    use super::*;
    use crate::tenancy::AgentSkillResource;

    fn res(uri: &str, data: Value) -> AgentSkillResource {
        AgentSkillResource {
            id: crate::sql::Auto::default(),
            skill_id: 1,
            resource_uri: uri.to_owned(),
            mime: "text/plain".to_owned(),
            data,
        }
    }

    /// Every entry has a `name`, and a URI shows once.
    #[test]
    fn skill_resources_are_named_and_deduped() {
        let mut out = vec![json!({ "uri": "app://static", "name": "s", "mimeType": "text/plain" })];
        push_skill_resources(
            &mut out,
            &[
                res("skill://docs/guide.md", json!({ "text": "x" })),
                res("skill://docs/guide.md", json!({ "text": "y" })),
                res("skill://named", json!({ "name": "Named one" })),
                res("app://static", json!({})),
            ],
        );
        let uris: Vec<&str> = out.iter().map(|e| e["uri"].as_str().unwrap()).collect();
        assert_eq!(
            uris,
            ["app://static", "skill://docs/guide.md", "skill://named"]
        );
        assert_eq!(out[1]["name"], "guide.md");
        assert_eq!(out[2]["name"], "Named one");
    }
}
