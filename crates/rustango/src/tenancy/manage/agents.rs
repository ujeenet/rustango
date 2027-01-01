//! `manage` verbs for MCP agents:
//! `create-agent`, `rotate-agent-secret`, `list-agents`. Tenant-scoped —
//! each takes a `<slug>` and operates on that tenant's pool, mirroring the
//! `create-user` verb. The generated secret is printed exactly once.

use crate::core::tenant::TenantSlug;
use crate::{manage_interactive, tenancy};
use std::io::Write;

use crate::sql::Pool;
use crate::tenancy::error::TenancyError;
use crate::tenancy::manage::args::{parse, positionals, usage_error, Spec};
use crate::tenancy::pools::TenantPools;
use crate::tenancy::{SkillChanges, TenantDb};

use super::users::scoped_tenant_pool;

const CREATE_HELP: &str = "create-agent <slug> <name>";
const ROTATE_HELP: &str = "rotate-agent-secret <slug> <name>";
const LIST_HELP: &str = "list-agents <slug>";
const CREATE_SKILL_HELP: &str =
    "create-skill <slug> <codename> [--name <s>] [--description <s>] [--tools t1,t2] [--instructions <s>]";
const UPDATE_SKILL_HELP: &str =
    "update-skill <slug> <codename> [--name <s>] [--description <s>] [--tools t1,t2] [--instructions <s>]";
const GRANT_HELP: &str = "grant-skill <slug> <agent> <skill>";
const REVOKE_HELP: &str = "revoke-skill <slug> <agent> <skill>";
const LIST_SKILLS_HELP: &str = "list-skills <slug>";
const CREATE_USER_KEY_HELP: &str =
    "create-user-key <slug> <username> [--label <l>] [--skill <codename>]…  \
     (repeat --skill to scope the key to a skillset; omit for a full key)";
const LIST_USER_KEYS_HELP: &str = "list-user-keys <slug> <username>";
const REVOKE_USER_KEY_HELP: &str = "revoke-user-key <slug> <username> <key_id>";
const MAP_SKILL_PERM_HELP: &str = "map-skill-permission <slug> <skill> <permission>";
const UNMAP_SKILL_PERM_HELP: &str = "unmap-skill-permission <slug> <skill> <permission>";

/// `create-agent <slug> <name>` — provision a new MCP agent in the tenant
/// and print its one-time `prefix.secret` credential.
pub(super) async fn create_agent_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug, name] = positionals(args, "create-agent", CREATE_HELP)?;

    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let issued = tenancy::create_agent(&scoped, &name).await?;
    let id = issued.agent.id.require()?;
    writeln!(w, "created agent `{name}` (id {id}) in tenant `{slug}`")?;
    manage_interactive::print_secret_once(w, "secret", &issued.token)?;
    Ok(())
}

/// `rotate-agent-secret <slug> <name>` — issue a fresh secret for an
/// existing agent, invalidating the old one. Prints the new credential.
pub(super) async fn rotate_agent_secret_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug, name] = positionals(args, "rotate-agent-secret", ROTATE_HELP)?;

    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let issued = tenancy::rotate_agent_secret(&scoped, &name).await?;
    writeln!(w, "rotated secret for agent `{name}` in tenant `{slug}`")?;
    writeln!(w, "  new secret: {}", issued.token)?;
    writeln!(w, "  the previous secret no longer authenticates")?;
    Ok(())
}

/// `list-agents <slug>` — print every agent in the tenant.
pub(super) async fn list_agents_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug] = positionals(args, "list-agents", LIST_HELP)?;

    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let agents = tenancy::list_agents(&scoped).await?;
    if agents.is_empty() {
        writeln!(w, "no agents in tenant `{slug}`")?;
        return Ok(());
    }
    writeln!(w, "agents in tenant `{slug}`:")?;
    for a in &agents {
        let id = a.id.require()?;
        let status = if a.active { "active" } else { "disabled" };
        writeln!(
            w,
            "  {id:>4}  {}  ({status}, prefix {})",
            a.name, a.secret_prefix
        )?;
    }
    Ok(())
}

/// What `create-skill` and `update-skill` set.
const SKILL_FLAGS: &[&str] = &["--name", "--description", "--tools", "--instructions"];

/// `a, b` as its names.
fn tool_names(list: &str) -> Vec<String> {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `create-skill <slug> <codename> [--name ..] [--description ..] [--tools a,b] [--instructions ..]`
pub(super) async fn create_skill_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let parsed = parse(
        args,
        &Spec {
            verb: "create-skill",
            usage: CREATE_SKILL_HELP,
            switches: &[],
            valued: SKILL_FLAGS,
            max_positionals: 2,
        },
    )?;
    let slug = parsed.required(0, CREATE_SKILL_HELP)?;
    let codename = parsed.required(1, CREATE_SKILL_HELP)?;
    let text = |flag| Ok::<_, TenancyError>(parsed.value(flag)?.unwrap_or_default());
    let tools = tool_names(text("--tools")?);

    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let skill = tenancy::create_skill(
        &scoped,
        &codename,
        text("--name")?,
        text("--description")?,
        text("--instructions")?,
        &tools,
    )
    .await?;
    let id = skill.id.require()?;
    writeln!(
        w,
        "created skill `{codename}` (id {id}) in tenant `{slug}` with {} tool(s)",
        tools.len()
    )?;
    Ok(())
}

/// `update-skill <slug> <codename> [--name ..] [--description ..] [--tools a,b] [--instructions ..]`:
/// only the given flags change; `--tools` is the whole new list.
pub(super) async fn update_skill_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let parsed = parse(
        args,
        &Spec {
            verb: "update-skill",
            usage: UPDATE_SKILL_HELP,
            switches: &[],
            valued: SKILL_FLAGS,
            max_positionals: 2,
        },
    )?;
    let slug = parsed.required(0, UPDATE_SKILL_HELP)?;
    let codename = parsed.required(1, UPDATE_SKILL_HELP)?;
    let text = |flag| Ok::<_, TenancyError>(parsed.value(flag)?.map(ToString::to_string));
    let mut changes = SkillChanges::new();
    changes.name = text("--name")?;
    changes.description = text("--description")?;
    changes.instructions = text("--instructions")?;
    changes.tools = text("--tools")?.map(|list| tool_names(&list));
    if changes == SkillChanges::new() {
        return Err(usage_error(format!(
            "update-skill: nothing to change; usage: {UPDATE_SKILL_HELP}"
        )));
    }

    let (scoped, tenant) = scoped_with_binding(pools, registry_url, &slug).await?;
    let done = match tenancy::update_skill(&scoped, &tenant, &codename, changes).await? {
        true => "updated",
        false => "nothing to change in",
    };
    writeln!(w, "{done} skill `{codename}` in tenant `{slug}`")?;
    Ok(())
}

/// `slug`'s tenant pool and its [`crate::core::tenant::TenantSlug`], for notifications.
async fn scoped_with_binding<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    slug: &str,
) -> Result<(Pool, TenantSlug), TenancyError> {
    let (pool, org) = super::users::scoped_tenant(pools, registry_url, slug).await?;
    let tenant = TenantSlug::of(&org)
        .ok_or_else(|| TenancyError::Validation(format!("tenant `{slug}` has no id")))?;
    Ok((pool, tenant))
}

/// `grant-skill <slug> <agent> <skill>`
pub(super) async fn grant_skill_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug, agent, skill] = positionals(args, "grant-skill", GRANT_HELP)?;
    let (scoped, tenant) = scoped_with_binding(pools, registry_url, &slug).await?;
    tenancy::grant_skill(&scoped, &tenant, &agent, &skill).await?;
    writeln!(
        w,
        "granted skill `{skill}` to agent `{agent}` in tenant `{slug}`"
    )?;
    Ok(())
}

/// `revoke-skill <slug> <agent> <skill>`
pub(super) async fn revoke_skill_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug, agent, skill] = positionals(args, "revoke-skill", REVOKE_HELP)?;
    let (scoped, tenant) = scoped_with_binding(pools, registry_url, &slug).await?;
    tenancy::revoke_skill(&scoped, &tenant, &agent, &skill).await?;
    writeln!(
        w,
        "revoked skill `{skill}` from agent `{agent}` in tenant `{slug}`"
    )?;
    Ok(())
}

/// `list-skills <slug>`
pub(super) async fn list_skills_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug] = positionals(args, "list-skills", LIST_SKILLS_HELP)?;
    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let skills = tenancy::list_skills(&scoped).await?;
    if skills.is_empty() {
        writeln!(w, "no skills in tenant `{slug}`")?;
        return Ok(());
    }
    writeln!(w, "skills in tenant `{slug}`:")?;
    for s in &skills {
        writeln!(w, "  {}  {}", s.codename, s.name)?;
    }
    Ok(())
}

/// `create-user-key <slug> <username> [label]` — provision a personal,
/// user-owned MCP key for `<username>` and print its one-time credential.
/// The default label is the username.
pub(super) async fn create_user_key_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    // Repeat --skill for a skillset; none = a full-permission key.
    let parsed = parse(
        args,
        &Spec {
            verb: "create-user-key",
            usage: CREATE_USER_KEY_HELP,
            switches: &[],
            valued: &["--label", "--skill"],
            max_positionals: 2,
        },
    )?;
    let slug = parsed.required(0, CREATE_USER_KEY_HELP)?;
    let username = parsed.required(1, CREATE_USER_KEY_HELP)?;
    let label = parsed.value("--label")?.unwrap_or(&username).to_owned();
    let skills: Vec<String> = parsed
        .values("--skill")
        .into_iter()
        .map(str::to_owned)
        .collect();

    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let uid = resolve_user_id(&scoped, &username).await?;
    let issued = tenancy::create_user_key(&scoped, uid, &label, &skills).await?;
    let id = issued.agent.id.require()?;
    let scope = if skills.is_empty() {
        "full (owner's permissions)".to_owned()
    } else {
        format!("skills: {}", skills.join(", "))
    };
    writeln!(
        w,
        "created key #{id} for user `{username}` in tenant `{slug}` (label `{label}`, scope {scope})"
    )?;
    manage_interactive::print_secret_once(w, "token", &issued.token)?;
    Ok(())
}

/// `list-user-keys <slug> <username>` — print every personal key owned by
/// `<username>`, newest first.
pub(super) async fn list_user_keys_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug, username] = positionals(args, "list-user-keys", LIST_USER_KEYS_HELP)?;

    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let uid = resolve_user_id(&scoped, &username).await?;
    let keys = tenancy::list_user_keys(&scoped, uid).await?;
    if keys.is_empty() {
        writeln!(w, "no keys for user `{username}`")?;
        return Ok(());
    }
    writeln!(w, "keys for user `{username}` in tenant `{slug}`:")?;
    for k in &keys {
        let id = k.id.require()?;
        let label = k
            .data
            .get("label")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let created = k
            .created_at
            .get()
            .map(chrono::DateTime::to_rfc3339)
            .unwrap_or_default();
        writeln!(w, "  #{id}  {label}  {created}")?;
    }
    Ok(())
}

/// `revoke-user-key <slug> <username> <key_id>` — delete one of
/// `<username>`'s personal keys by its id (ownership-verified).
pub(super) async fn revoke_user_key_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug, username, key_id] = positionals(args, "revoke-user-key", REVOKE_USER_KEY_HELP)?;
    let key_id: i64 = key_id.parse().map_err(|_| {
        super::args::usage_error("revoke-user-key: <key_id> must be an integer".into())
    })?;

    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let uid = resolve_user_id(&scoped, &username).await?;
    tenancy::revoke_user_key(&scoped, uid, key_id).await?;
    writeln!(w, "revoked key #{key_id} for user `{username}`")?;
    Ok(())
}

/// `map-skill-permission <slug> <skill> <permission>` — grant everyone
/// holding `<permission>` the `<skill>`'s tools on their user-owned keys.
/// Idempotent.
pub(super) async fn map_skill_permission_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug, skill, permission] = positionals(args, "map-skill-permission", MAP_SKILL_PERM_HELP)?;
    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    tenancy::map_skill_to_permission(&scoped, &skill, &permission).await?;
    writeln!(
        w,
        "mapped skill `{skill}` → permission `{permission}` in tenant `{slug}`"
    )?;
    Ok(())
}

/// `unmap-skill-permission <slug> <skill> <permission>` — remove a
/// skill↔permission mapping. No-op if absent.
pub(super) async fn unmap_skill_permission_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let [slug, skill, permission] =
        positionals(args, "unmap-skill-permission", UNMAP_SKILL_PERM_HELP)?;
    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;
    tenancy::unmap_skill_from_permission(&scoped, &skill, &permission).await?;
    writeln!(w, "unmapped skill `{skill}` ✗ permission `{permission}`")?;
    Ok(())
}

/// Resolve `username` to a `rustango_users.id` on the scoped tenant pool.
/// Returns a `Validation` error naming the unknown user.
async fn resolve_user_id(pool: &Pool, username: &str) -> Result<i64, TenancyError> {
    use crate::sql::FetcherPool as _;
    let user = crate::auth::User::objects()
        .filter("username", username.to_owned())
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| TenancyError::Validation(format!("unknown user `{username}`")))?;
    Ok(user.id.require()?)
}
