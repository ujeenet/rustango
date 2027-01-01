//! Tenant-scoped **MCP agent** identity.
//!
//! An `Agent` is a first-class machine identity that lives in a tenant's
//! database (modeled like [`crate::auth::User`], not owned by one).
//! It authenticates with a `prefix.secret` credential — generated +
//! verified by [`crate::auth::api_keys`] — and exchanges it for a short-lived
//! scoped JWT (see [`crate::mcp::auth`]).
//!
//! Every model here is `#[derive(Model)]`, `managed`, and lives on a
//! `rustango_*` table, so all its tables are emitted as ordinary **system
//! migrations** (and, in tests, materialized by
//! [`crate::testkit::migrate_framework`]). There is no lazy `ensure_*`
//! creation layer — the tables exist because migrations ran, exactly like
//! the rest of the framework's own tables.

use super::error::TenancyError;
use super::password;
use crate::core::tenant::TenantSlug;
use crate::crypto::random::os_fill;
use crate::mcp::cluster::{changed, Kind};
use crate::{hex, sql};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::HashSet;

use super::password::HashLane;
use crate::auth::User;
use crate::orm::shortcuts::PkShortcuts as _;
use crate::sql::{Auto, ExecError, Pool, UnsavedRow};

/// A tenant-scoped MCP agent. Authenticates with a `prefix.secret`
/// credential; the secret half is argon2id-hashed in `secret_hash` and
/// never stored or returned in the clear.
#[derive(crate::Model, Clone)]
#[rustango(
    table = "rustango_agents", app = "tenancy", access = "admin_only",
    display = "name",
    admin(
        list_display = "name, user_id, active, secret_prefix, created_at",
        search_fields = "name",
        ordering = "name",
        // `data` holds a user key's scope.
        readonly_fields = "secret_prefix, secret_hash, created_at, secret_rotated_at, data",
    )
)]
#[non_exhaustive]
pub struct Agent {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// Login handle. Unique within this tenant.
    #[rustango(max_length = 150, unique)]
    #[rustango(
        help_text = "The agent's login name, e.g. `support-bot`. Unique within the tenant."
    )]
    #[rustango(verbose_name = "Name")]
    pub name: String,
    /// 8-char public prefix — the lookup half of the credential, stored
    /// in plaintext by design (mirrors `ApiKey.key_prefix`).
    #[rustango(max_length = 16, unique)]
    #[rustango(
        help_text = "First 8 characters of the agent's credential, used to find it. Public by design."
    )]
    #[rustango(verbose_name = "Secret prefix")]
    pub secret_prefix: String,
    /// argon2id hash of the 32-char secret half. Never returned.
    #[rustango(secret, max_length = 255)]
    #[rustango(
        help_text = "Argon2id hash of the secret part; the secret is shown once at creation and never stored."
    )]
    #[rustango(verbose_name = "Secret hash")]
    pub secret_hash: String,
    /// Soft-disable — `false` rejects auth without dropping the row.
    #[rustango(help_text = "Off: the agent cannot get a token. The row stays.")]
    #[rustango(verbose_name = "Active")]
    pub active: bool,
    /// Set on INSERT via the per-dialect `DEFAULT NOW()`.
    #[rustango(auto_now_add)]
    #[rustango(help_text = "When the row was created. Set by the database.")]
    #[rustango(verbose_name = "Created at")]
    pub created_at: Auto<DateTime<Utc>>,
    /// Timestamp of the last secret rotation. `None` until first rotated.
    #[rustango(help_text = "When the secret last changed. Empty until the first rotation.")]
    #[rustango(verbose_name = "Secret rotated at")]
    pub secret_rotated_at: Option<DateTime<Utc>>,
    /// Optional owning `rustango_users.id`. `None` for a standalone machine
    /// agent; `Some(uid)` for a **user-owned key** — a personal credential a
    /// member generates so an LLM can act on their behalf. The owner rides
    /// into the agent's scoped JWT (`uid` claim) so tool handlers can scope
    /// work to the member (`ctx.agent.user_id`). Logically references
    /// `rustango_users`, but no hard FK is declared — that would couple the
    /// `mcp` feature to `tenancy` and break mcp-without-tenancy builds. Orphan
    /// cleanup on user deletion is explicit via [`delete_user_keys`].
    #[rustango(
        help_text = "Empty for a machine agent. Set for a user's personal key: the agent then acts as that user, with their permissions."
    )]
    #[rustango(verbose_name = "Owner")]
    pub user_id: Option<i64>,
    /// Flexible per-agent metadata. The framework reads only `"scoped"`
    /// (see [`Agent::is_scoped_key`]).
    #[rustango(default = "'{}'")]
    #[rustango(
        help_text = "JSON metadata. The framework reads only `scoped`: a key minted with pinned skills, which gets nothing once its last grant goes. Default `{}`."
    )]
    #[rustango(verbose_name = "Data")]
    pub data: Value,
}

redacted_debug!(Agent { id, name, secret_prefix, active, created_at, secret_rotated_at, user_id, data; secret_hash });

impl Agent {
    /// Whether this user key was minted with pinned skills. A scoped key
    /// keeps its scope when its last grant goes, so it gets nothing.
    #[must_use]
    pub fn is_scoped_key(&self) -> bool {
        self.data.get("scoped").and_then(Value::as_bool) == Some(true)
    }
}

// An agent is minted by `create_agent`, which shows the secret once;
// an admin form could only store a row nobody can use.
#[cfg(feature = "admin")]
crate::auth::object_permissions::register_framework_object_permission!(
    "rustango_agents",
    "add",
    |_, _| false
);
// The owner decides who the credential signs in as.
#[cfg(feature = "admin")]
crate::register_admin_superuser_fields!(Agent, Add, [user_id]);
#[cfg(feature = "admin")]
crate::register_admin_superuser_fields!(Agent, Change, [user_id]);

// ------------------------------------------------------------- operations

/// Outcome of [`create_agent`] / [`rotate_agent_secret`] — the
/// stored row plus the **one-time** full `prefix.secret` token to show the
/// operator once (never recoverable afterward).
#[non_exhaustive]
pub struct AgentSecret {
    pub agent: Agent,
    /// `prefix.secret` — present this to the operator a single time.
    pub token: String,
}

/// Errors from the agent operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AgentError {
    #[error("agent `{0}` already exists in this tenant")]
    Duplicate(String),
    #[error("agent `{0}` not found in this tenant")]
    NotFound(String),
    #[error("secret generation failed: {0}")]
    Secret(String),
    #[error(transparent)]
    Db(#[from] ExecError),
    #[error("{}", crate::sql::driver_message(.0))]
    Driver(sqlx::Error),
    #[error(transparent)]
    Tenancy(#[from] TenancyError),
}
crate::sql::from_driver!(AgentError, Driver);
/// Keeps the class: only a refusal becomes a validation error.
impl From<AgentError> for TenancyError {
    fn from(e: AgentError) -> Self {
        match e {
            AgentError::Db(e) => Self::Exec(e),
            AgentError::Driver(e) => Self::Driver(e),
            AgentError::Tenancy(e) => e,
            e => Self::Validation(e.to_string()),
        }
    }
}
crate::sql::retry_error!(AgentError, [Db, Tenancy], driver Driver);

/// Generate a fresh `prefix.secret` credential: returns
/// `(full_token, prefix, secret_hash)`. Mirrors
/// `tenancy::auth_backends::create_api_key`'s OS-CSPRNG + argon2id path —
/// 4-byte hex prefix (lookup half) + 16-byte hex secret (bearer half),
/// hashed with [`crate::tenancy::password::hash_async`]. No `api_keys` feature
/// needed (the framework's own argon2id is always on with `tenancy`).
async fn generate_credential() -> Result<(String, String, String), AgentError> {
    let mut prefix_bytes = [0u8; 4];
    os_fill(&mut prefix_bytes);
    let prefix = hex::hex_encode(&prefix_bytes);
    let mut secret_bytes = [0u8; 16];
    os_fill(&mut secret_bytes);
    let secret = hex::hex_encode(&secret_bytes);
    let hash = password::hash_async(&secret)
        .await
        .map_err(|e| AgentError::Secret(e.to_string()))?;
    Ok((format!("{prefix}.{secret}"), prefix, hash))
}

/// Create a new agent with a freshly generated credential. The returned
/// [`AgentSecret::token`] is the only time the secret is available.
///
/// # Errors
/// [`AgentError::Duplicate`] if the name is taken; otherwise a DB / secret
/// generation error.
pub async fn create_agent(pool: &Pool, name: &str) -> Result<AgentSecret, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let existing: Vec<Agent> = Agent::objects()
        .where_(Agent::name.eq(name))
        .limit(1)
        .fetch(pool)
        .await?;
    if !existing.is_empty() {
        return Err(AgentError::Duplicate(name.to_owned()));
    }

    let (token, prefix, hash) = generate_credential().await?;

    let mut agent = Agent {
        id: Auto::default(),
        name: name.to_owned(),
        secret_prefix: prefix,
        secret_hash: hash,
        active: true,
        created_at: Auto::default(),
        secret_rotated_at: None,
        user_id: None,
        data: json!({}),
    };
    // A call that took the name since the check, not a database fault.
    agent
        .insert(pool)
        .await
        .map_err(|e| or_duplicate(e, name))?;
    Ok(AgentSecret { agent, token })
}

/// The error of an insert that may have lost the race for `name`.
fn or_duplicate(e: ExecError, name: &str) -> AgentError {
    if e.is_unique_violation() {
        AgentError::Duplicate(name.to_owned())
    } else {
        e.into()
    }
}

/// Rotate an existing agent's secret — issues a new credential, invalidating
/// the old one. Returns the new one-time token.
///
/// # Errors
/// [`AgentError::NotFound`] if no agent with that name exists.
pub async fn rotate_agent_secret(pool: &Pool, name: &str) -> Result<AgentSecret, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let mut agent: Agent = Agent::objects()
        .where_(Agent::name.eq(name))
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| AgentError::NotFound(name.to_owned()))?;

    let (token, prefix, hash) = generate_credential().await?;
    agent.secret_prefix = prefix;
    agent.secret_hash = hash;
    agent.secret_rotated_at = Some(Utc::now());
    // Only the secret: `data` (the scoped flag) has its own writers.
    agent
        .save_partial_typed(
            (
                Agent::secret_prefix,
                Agent::secret_hash,
                Agent::secret_rotated_at,
            ),
            pool,
        )
        .await?;
    Ok(AgentSecret { agent, token })
}

/// List all agents in the tenant, ordered by name.
///
/// # Errors
/// Propagates DB errors.
pub async fn list_agents(pool: &Pool) -> Result<Vec<Agent>, AgentError> {
    use crate::sql::FetcherPool as _;
    let agents = Agent::objects()
        .order_by(&[("name", false)])
        .fetch(pool)
        .await?;
    Ok(agents)
}

/// Verify a `{name, secret}` credential against the tenant's agents.
/// `secret` may be either the full `prefix.secret` token or the bare
/// secret half. Returns the active matching agent, or `None` on any
/// mismatch (unknown name, inactive, or bad secret) — fail-closed.
///
/// # Errors
/// DB errors, and [`super::TenancyError::Busy`] when no hashing slot frees
/// up; an unverifiable secret is `Ok(None)`, so callers can return a uniform `401`.
pub async fn authenticate_agent(
    pool: &Pool,
    name: &str,
    secret: &str,
) -> Result<Option<Agent>, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    // Accept either `prefix.secret` or the bare secret half (secrets are
    // hex, so the part after the last `.` is the secret).
    let secret_half = secret.rsplit('.').next().unwrap_or(secret);

    let Some(agent) = Agent::objects()
        .where_(Agent::name.eq(name))
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next()
        .filter(|a| a.active)
    else {
        // Unknown / inactive agent: still spend an argon2 verification against a
        // fixed dummy hash so the response time doesn't reveal whether the agent
        // name exists (timing oracle → agent enumeration).
        password::verify_dummy_async_in(HashLane::Credential, secret_half).await?;
        return Ok(None);
    };
    check_agent_secret(agent, secret_half).await
}

/// `Some(agent)` when `secret` matches; hashing busy is an error.
async fn check_agent_secret(agent: Agent, secret: &str) -> Result<Option<Agent>, AgentError> {
    match password::verify_async_in(HashLane::Credential, secret, &agent.secret_hash).await {
        Ok(true) => Ok(Some(agent)),
        Err(super::TenancyError::Busy) => Err(super::TenancyError::Busy.into()),
        _ => Ok(None),
    }
}

/// Authenticate a full `prefix.secret` credential by its **secret prefix**
/// (the lookup half) rather than the agent name — the shape a bearer token
/// carries when the raw credential itself is presented, where the
/// client never knows the agent's name. Same fail-closed + timing-neutral
/// contract as [`authenticate_agent`].
///
/// # Errors
/// As [`authenticate_agent`].
pub async fn authenticate_agent_by_prefix(
    pool: &Pool,
    prefix: &str,
    secret: &str,
) -> Result<Option<Agent>, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let Some(agent) = Agent::objects()
        .where_(Agent::secret_prefix.eq(prefix))
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next()
        .filter(|a| a.active)
    else {
        // Timing-neutral for unknown prefixes.
        password::verify_dummy_async_in(HashLane::Credential, secret).await?;
        return Ok(None);
    };
    check_agent_secret(agent, secret).await
}

// ============================================================= skills
// Skills are the grant unit: a skill bundles a
// set of tools (+ a prompt + resources). Granting a skill to an agent
// flattens its tools into the agent's JWT `tools` claim at token-issue time,
// which is what the `tools/list` / `tools/call` authorization reads.

/// A named bundle of tools (+ an instruction prompt). The grant unit.
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "rustango_agent_skills",
    app = "tenancy",
    access = "admin_only",
    display = "codename",
    admin(
        list_display = "codename, name, description",
        search_fields = "codename, name",
        ordering = "codename",
    )
)]
#[non_exhaustive]
pub struct AgentSkill {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// Stable identifier referenced by grants. Unique within the tenant.
    #[rustango(max_length = 100, unique)]
    #[rustango(
        help_text = "Stable id that grants name, e.g. `support.read`. Unique within the tenant."
    )]
    #[rustango(verbose_name = "Codename")]
    pub codename: String,
    #[rustango(max_length = 150)]
    #[rustango(help_text = "Readable name of the skill.")]
    #[rustango(verbose_name = "Name")]
    pub name: String,
    #[rustango(max_length = 500)]
    #[rustango(help_text = "What the skill lets an agent do.")]
    #[rustango(verbose_name = "Description")]
    pub description: String,
    /// MCP prompt body surfaced via `prompts/get`.
    #[rustango(help_text = "Prompt text agents get from `prompts/get` for this skill.")]
    #[rustango(verbose_name = "Instructions")]
    pub instructions: String,
    #[rustango(default = "'{}'")]
    #[rustango(
        help_text = "Free-form JSON for your app, e.g. `{\"theme\": \"dark\"}`. The framework never reads it. Default `{}`."
    )]
    #[rustango(verbose_name = "Data")]
    pub data: Value,
}

impl AgentSkill {
    /// An unsaved skill `codename` titled `name`; the text fields empty.
    #[must_use]
    pub fn new(codename: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: Auto::Unset,
            codename: codename.into(),
            name: name.into(),
            description: String::new(),
            instructions: String::new(),
            data: json!({}),
        }
    }
}

/// One tool name belonging to a skill.
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "rustango_agent_skill_tools",
    app = "tenancy",
    access = "admin_only"
)]
#[non_exhaustive]
pub struct AgentSkillTool {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "rustango_agent_skills", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The skill the tool belongs to.")]
    #[rustango(verbose_name = "Skill")]
    pub skill_id: i64,
    #[rustango(max_length = 150)]
    #[rustango(
        help_text = "Name of an MCP tool, e.g. `list_posts`. An agent granted the skill may call it."
    )]
    #[rustango(verbose_name = "Tool")]
    pub tool_name: String,
}

impl AgentSkillTool {
    /// An unsaved link from skill `skill_id` to the tool `tool_name`.
    #[must_use]
    pub fn new(skill_id: i64, tool_name: impl Into<String>) -> Self {
        Self {
            id: Auto::Unset,
            skill_id,
            tool_name: tool_name.into(),
        }
    }
}

/// A skill granted to an agent. `UNIQUE(agent_id, skill_id)`.
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "rustango_agent_grants",
    app = "tenancy",
    access = "admin_only",
    unique_together = "agent_id, skill_id",
    admin(list_display = "agent_id, skill_id", ordering = "agent_id")
)]
#[non_exhaustive]
pub struct AgentGrant {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "rustango_agents", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The agent that gets the skill.")]
    #[rustango(verbose_name = "Agent")]
    pub agent_id: i64,
    #[rustango(fk = "rustango_agent_skills", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The skill granted. Its tools join the agent's next token.")]
    #[rustango(verbose_name = "Skill")]
    pub skill_id: i64,
    #[rustango(default = "'{}'")]
    #[rustango(
        help_text = "Free-form JSON for your app, e.g. `{\"theme\": \"dark\"}`. The framework never reads it. Default `{}`."
    )]
    #[rustango(verbose_name = "Data")]
    pub data: Value,
}

impl AgentGrant {
    /// An unsaved grant of skill `skill_id` to agent `agent_id`.
    #[must_use]
    pub fn new(agent_id: i64, skill_id: i64) -> Self {
        Self {
            id: Auto::Unset,
            agent_id,
            skill_id,
            data: json!({}),
        }
    }
}

/// Maps a skill to a user **permission codename**. A user-owned key is
/// granted the skill (its tools + prompt + resources) when the owning user
/// holds any mapped permission — so MCP capabilities follow the tenant's
/// existing RBAC. Standalone (machine) agents ignore this; they use explicit
/// [`AgentGrant`]s only.
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "rustango_agent_skill_permissions",
    app = "tenancy",
    access = "admin_only",
    unique_together = "skill_id, permission_codename",
    admin(list_display = "skill_id, permission_codename", ordering = "skill_id")
)]
#[non_exhaustive]
pub struct AgentSkillPermission {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "rustango_agent_skills", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The skill a user's key gets.")]
    #[rustango(verbose_name = "Skill")]
    pub skill_id: i64,
    /// A `rustango_permissions` codename (e.g. `ib_member_profile.change`).
    #[rustango(max_length = 150)]
    #[rustango(
        help_text = "A permission codename, e.g. `post.change`. A user's personal key gets the skill while its owner holds this permission. Machine agents ignore it."
    )]
    #[rustango(verbose_name = "Permission")]
    pub permission_codename: String,
}

impl AgentSkillPermission {
    /// An unsaved permission `permission_codename` for skill `skill_id`.
    #[must_use]
    pub fn new(skill_id: i64, permission_codename: impl Into<String>) -> Self {
        Self {
            id: Auto::Unset,
            skill_id,
            permission_codename: permission_codename.into(),
        }
    }
}

/// Create a skill bundling `tools` (by name, a repeated one once).
/// `name`/`description`/`instructions` are optional metadata. The skill and
/// its tools are added together, or not at all. A name no tool is registered
/// under is added with a warning.
///
/// # Errors
/// [`AgentError::Duplicate`] if the codename is taken.
pub async fn create_skill(
    pool: &Pool,
    codename: &str,
    name: &str,
    description: &str,
    instructions: &str,
    tools: &[String],
) -> Result<AgentSkill, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let existing: Vec<AgentSkill> = AgentSkill::objects()
        .where_(AgentSkill::codename.eq(codename))
        .limit(1)
        .fetch(pool)
        .await?;
    if !existing.is_empty() {
        return Err(AgentError::Duplicate(codename.to_owned()));
    }

    let mut skill = AgentSkill {
        id: Auto::default(),
        codename: codename.to_owned(),
        name: name.to_owned(),
        description: description.to_owned(),
        instructions: instructions.to_owned(),
        data: json!({}),
    };
    let (inner, wanted) = (pool.clone(), tools.to_vec());
    let skill = sql::atomic(pool, |_tx| {
        Box::pin(async move {
            skill
                .insert(&inner)
                .await
                .map_err(|e| or_duplicate(e, &skill.codename))?;
            let skill_id = skill.id.require()?;
            insert_tools(&inner, skill_id, HashSet::new(), wanted).await?;
            Ok::<_, AgentError>(skill)
        })
    })
    .await?;
    warn_unregistered(codename, tools);
    Ok(skill)
}

/// Insert the names of `wanted` not in `have`, each once; how many.
async fn insert_tools(
    pool: &Pool,
    skill_id: i64,
    mut have: HashSet<String>,
    wanted: Vec<String>,
) -> Result<usize, ExecError> {
    let mut added = 0;
    for tool_name in wanted {
        if have.insert(tool_name.clone()) {
            AgentSkillTool {
                id: Auto::default(),
                skill_id,
                tool_name,
            }
            .insert(pool)
            .await?;
            added += 1;
        }
    }
    Ok(added)
}

/// Log each name of `tools` this process has registered no tool under.
fn warn_unregistered(skill: &str, tools: &[String]) {
    for name in tools {
        if crate::mcp::tools::find_tool(name).is_none() {
            tracing::warn!(
                target: "rustango::mcp",
                skill,
                tool = %name,
                "skill names a tool this process has not registered"
            );
        }
    }
}

/// List all skills in the tenant, ordered by codename.
///
/// # Errors
/// Propagates DB errors.
pub async fn list_skills(pool: &Pool) -> Result<Vec<AgentSkill>, AgentError> {
    use crate::sql::FetcherPool as _;
    Ok(AgentSkill::objects()
        .order_by(&[("codename", false)])
        .fetch(pool)
        .await?)
}

/// Grant `skill_codename` to the agent named `agent_name`. Idempotent — a
/// duplicate grant is a no-op.
///
/// # Errors
/// [`AgentError::NotFound`] if the agent or skill doesn't exist.
pub async fn grant_skill(
    pool: &Pool,
    tenant: &TenantSlug,
    agent_name: &str,
    skill_codename: &str,
) -> Result<(), AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let (agent_id, skill_id) = resolve_ids(pool, agent_name, skill_codename).await?;
    let (inner, tenant) = (pool.clone(), tenant.clone());
    sql::atomic(pool, |_tx| {
        Box::pin(async move {
            let pool = &inner;
            let existing: Vec<AgentGrant> = AgentGrant::objects()
                .where_(AgentGrant::agent_id.eq(agent_id))
                .where_(AgentGrant::skill_id.eq(skill_id))
                .limit(1)
                .fetch(pool)
                .await?;
            if !existing.is_empty() {
                return Ok(());
            }
            pin_user_key(pool, agent_id).await?;
            let mut grant = AgentGrant {
                id: Auto::default(),
                agent_id,
                skill_id,
                data: json!({}),
            };
            // A concurrent grant may have won the race; the unique key makes this a no-op.
            if grant.insert_or_ignore(pool).await? {
                grants_changed(pool, &tenant, agent_id).await?;
            }
            Ok::<_, ExecError>(())
        })
    })
    .await?;
    Ok(())
}

/// Mark a user key scoped before its grants change: a pinned key that
/// loses its last grant must get nothing, not widen.
async fn pin_user_key(pool: &Pool, agent_id: i64) -> Result<(), ExecError> {
    use crate::core::Column as _;
    use crate::sql::{FetcherPool as _, UpdaterPool as _};
    let Some(agent) = Agent::objects()
        .filter("id", agent_id)
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next()
    else {
        return Ok(());
    };
    if agent.user_id.is_none() || agent.is_scoped_key() {
        return Ok(());
    }
    let mut data = agent.data;
    if !data.is_object() {
        data = json!({});
    }
    data["scoped"] = Value::Bool(true);
    Agent::objects()
        .where_(Agent::id.eq(agent_id))
        .update()
        .set("data", data)
        .execute(pool)
        .await?;
    Ok(())
}

/// Revoke `skill_codename` from `agent_name`. No-op if not granted.
///
/// # Errors
/// [`AgentError::NotFound`] if the agent or skill doesn't exist.
pub async fn revoke_skill(
    pool: &Pool,
    tenant: &TenantSlug,
    agent_name: &str,
    skill_codename: &str,
) -> Result<(), AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let (agent_id, skill_id) = resolve_ids(pool, agent_name, skill_codename).await?;
    let (inner, tenant) = (pool.clone(), tenant.clone());
    sql::atomic(pool, |_tx| {
        Box::pin(async move {
            let pool = &inner;
            let grants: Vec<AgentGrant> = AgentGrant::objects()
                .where_(AgentGrant::agent_id.eq(agent_id))
                .where_(AgentGrant::skill_id.eq(skill_id))
                .fetch(pool)
                .await?;
            if grants.is_empty() {
                return Ok(());
            }
            pin_user_key(pool, agent_id).await?;
            for grant in grants {
                grant.delete(pool).await?;
            }
            grants_changed(pool, &tenant, agent_id).await
        })
    })
    .await?;
    Ok(())
}

/// Tell the agent's open MCP streams that its tools, prompts and resources
/// changed. Part of the grant's block: the news commits or rolls back with it.
#[allow(unused_variables, clippy::unused_async)]
async fn grants_changed(pool: &Pool, tenant: &TenantSlug, agent_id: i64) -> Result<(), ExecError> {
    #[cfg(feature = "mcp")]
    {
        changed(pool, tenant, Some(agent_id), Kind::Grants).await?;
    }
    Ok(())
}

// There is no in-process revoke hook for the MCP raw-key cache. The
// rotate/revoke functions are called by `manage` subcommands, a
// separate process whose cache is empty, so a hook would never reach
// the serving replica. Deletion and deactivation are caught by the
// per-request liveness check, which runs on the cache-hit path too.
// Rotation goes through `AgentAuthState::secret_rotated_at`, which
// works across processes because it is read from the row.

/// Resolve `(agent_id, skill_id)` from human identifiers, erroring if either
/// is missing.
async fn resolve_ids(
    pool: &Pool,
    agent_name: &str,
    skill_codename: &str,
) -> Result<(i64, i64), AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let agent = Agent::objects()
        .where_(Agent::name.eq(agent_name))
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| AgentError::NotFound(agent_name.to_owned()))?;
    let skill = skill_named(pool, skill_codename)
        .await?
        .ok_or_else(|| AgentError::NotFound(skill_codename.to_owned()))?;
    Ok((agent.id.require()?, skill.id.require()?))
}

/// Resolve an agent's granted skills → `(skill codenames, flattened+deduped
/// tool names)`. Called at token-issue so the JWT carries the agent's
/// effective tool set. An agent with no grants gets empty vecs (fail-closed).
///
/// # Errors
/// Propagates DB errors.
pub async fn resolve_agent_grants(
    pool: &Pool,
    agent_id: i64,
) -> Result<(Vec<String>, Vec<String>), AgentError> {
    let granted = granted_skill_ids(pool, agent_id).await?;
    skills_and_tools(pool, Skills::Only(granted)).await
}

/// The skill ids granted to `agent_id`, deduplicated.
async fn granted_skill_ids(pool: &Pool, agent_id: i64) -> Result<Vec<i64>, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let mut ids = Vec::new();
    for g in AgentGrant::objects()
        .where_(AgentGrant::agent_id.eq(agent_id))
        .fetch(pool)
        .await?
    {
        if !ids.contains(&g.skill_id) {
            ids.push(g.skill_id);
        }
    }
    Ok(ids)
}

/// Which skills [`skills_and_tools`] reads.
enum Skills {
    All,
    Only(Vec<i64>),
}

/// `(skill codenames, deduped tool names)` for `which`, in one query:
/// skills LEFT JOIN their tools, so a skill with no tools still counts.
async fn skills_and_tools(
    pool: &Pool,
    which: Skills,
) -> Result<(Vec<String>, Vec<String>), AgentError> {
    use crate::core::{
        joins::aliased, Column as _, Join, JoinKind, Model as _, Op, SqlValue, WhereExpr,
    };

    let mut qs = AgentSkill::objects().join(Join {
        target: AgentSkillTool::SCHEMA,
        alias: "t",
        kind: JoinKind::Left,
        on: WhereExpr::ExprCompare {
            lhs: aliased("t", "skill_id"),
            op: Op::Eq,
            rhs: aliased(AgentSkill::SCHEMA.table, "id"),
        },
        project: vec!["tool_name"],
    });
    if let Skills::Only(ids) = which {
        if ids.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        qs = qs.where_(AgentSkill::id.is_in(ids));
    }
    let rows = qs
        .order_by(&[("id", false)])
        .values_list(&["codename"])
        .fetch(pool)
        .await?;
    let (mut skills, mut tools) = (Vec::new(), Vec::new());
    for row in rows {
        let mut cells = row.into_iter();
        if let Some(SqlValue::String(codename)) = cells.next() {
            if !skills.contains(&codename) {
                skills.push(codename);
            }
        }
        if let Some(SqlValue::String(tool)) = cells.next() {
            if !tools.contains(&tool) {
                tools.push(tool);
            }
        }
    }
    Ok((skills, tools))
}

// =========================================== permission-driven capabilities
// User-owned keys derive their MCP capabilities from the tenant's RBAC: a
// skill is mapped to one or more permission codenames, and the key's owning
// user is granted that skill (its tools + prompt + resources) when they hold
// any mapped permission. Resolved fresh at token-mint so the JWT reflects the
// user's current entitlements.

/// Map `skill_codename` to a `permission_codename`. Idempotent — a duplicate
/// mapping is a no-op. A user-owned key whose owner holds this permission is
/// then granted the skill at token-issue.
///
/// # Errors
/// [`AgentError::NotFound`] if the skill codename doesn't exist.
pub async fn map_skill_to_permission(
    pool: &Pool,
    skill_codename: &str,
    permission_codename: &str,
) -> Result<(), AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let skill_id = skill_named(pool, skill_codename)
        .await?
        .ok_or_else(|| AgentError::NotFound(skill_codename.to_owned()))?
        .id
        .get()
        .copied()
        .unwrap_or_default();

    let existing: Vec<AgentSkillPermission> = AgentSkillPermission::objects()
        .where_(AgentSkillPermission::skill_id.eq(skill_id))
        .where_(AgentSkillPermission::permission_codename.eq(permission_codename))
        .fetch(pool)
        .await?;
    if !existing
        .iter()
        .any(|r| r.permission_codename == permission_codename)
    {
        let mut row = AgentSkillPermission {
            id: Auto::default(),
            skill_id,
            permission_codename: permission_codename.to_owned(),
        };
        row.insert_or_ignore(pool).await?;
    }
    Ok(())
}

/// Remove a skill↔permission mapping. No-op if absent.
///
/// # Errors
/// [`AgentError::NotFound`] if the skill codename doesn't exist.
pub async fn unmap_skill_from_permission(
    pool: &Pool,
    skill_codename: &str,
    permission_codename: &str,
) -> Result<(), AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    let Some(skill_id) = skill_named(pool, skill_codename)
        .await?
        .and_then(|s| s.id.get().copied())
    else {
        return Err(AgentError::NotFound(skill_codename.to_owned()));
    };
    let rows: Vec<AgentSkillPermission> = AgentSkillPermission::objects()
        .where_(AgentSkillPermission::skill_id.eq(skill_id))
        .where_(AgentSkillPermission::permission_codename.eq(permission_codename))
        .fetch(pool)
        .await?;
    for row in rows
        .into_iter()
        .filter(|r| r.permission_codename == permission_codename)
    {
        row.delete(pool).await?;
    }
    Ok(())
}

/// The skill named exactly `codename`: MySQL's collation also matches other
/// cases, so the candidates are filtered in Rust.
async fn skill_named(pool: &Pool, codename: &str) -> Result<Option<AgentSkill>, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    Ok(AgentSkill::objects()
        .where_(AgentSkill::codename.eq(codename))
        .fetch(pool)
        .await?
        .into_iter()
        .find(|s| s.codename == codename))
}

/// The skill ids `owner` is **entitled** to. `Ok(None)` means a superuser
/// (entitled to every skill); `Ok(Some(ids))` is the set of skills mapped
/// to a permission the owner currently holds (may be empty; none when inactive).
///
/// # Errors
/// Propagates DB / permission-lookup errors.
async fn user_entitled_skill_ids(
    pool: &Pool,
    owner: &User,
) -> Result<Option<Vec<i64>>, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    if owner.is_superuser {
        return Ok(None);
    }
    let uid = owner.user_id()?;
    let perms = crate::auth::permissions::user_permissions(uid, pool).await?;
    if perms.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let mapped: Vec<AgentSkillPermission> = AgentSkillPermission::objects()
        .where_(AgentSkillPermission::permission_codename.is_in(perms.clone()))
        .fetch(pool)
        .await?;
    let mut ids: Vec<i64> = Vec::new();
    for m in mapped
        .into_iter()
        .filter(|m| perms.contains(&m.permission_codename))
    {
        if !ids.contains(&m.skill_id) {
            ids.push(m.skill_id);
        }
    }
    Ok(Some(ids))
}

/// Resolve a **user-owned** agent's effective `(skill codenames, tools)`,
/// along two axes and always bounded by the owner's entitlement:
///
/// * **Entitlement** — which skills the owner may use: *every* skill for a
///   superuser, otherwise the skills mapped (via [`AgentSkillPermission`]) to a
///   permission the owner currently holds.
/// * **Scope** — if the key was created with pinned skills ([`AgentGrant`]s via
///   [`create_user_key`]) it is limited to those, and to nothing once the
///   last one is revoked; an unscoped key gets the owner's full entitlement.
///
/// Effective skills = `pinned ∩ entitled` for a scoped key, or the full
/// entitlement for an unscoped one. A key can therefore never exceed the
/// owner's permissions, and revoking a permission narrows every key at the next
/// mint. [`crate::mcp`] bakes the resulting `tools` into the scoped JWT.
///
/// # Errors
/// Propagates DB / permission-lookup errors.
pub async fn resolve_user_agent_grants(
    pool: &Pool,
    agent_id: i64,
    user_id: i64,
) -> Result<(Vec<String>, Vec<String>), AgentError> {
    let Some(agent) = fetch_agent(pool, agent_id).await? else {
        return Ok((Vec::new(), Vec::new()));
    };
    let Some(owner) = fetch_user(pool, user_id).await? else {
        return Ok((Vec::new(), Vec::new()));
    };
    user_key_grants(pool, &agent, &owner).await
}

/// [`resolve_user_agent_grants`] on rows the caller already read.
/// An inactive owner gets nothing.
async fn user_key_grants(
    pool: &Pool,
    agent: &Agent,
    owner: &User,
) -> Result<(Vec<String>, Vec<String>), AgentError> {
    if !owner.active {
        return Ok((Vec::new(), Vec::new()));
    }
    let agent_id = agent.id.require()?;
    let entitled = user_entitled_skill_ids(pool, owner).await?;
    // Skills pinned onto THIS key at creation (the per-key scope).
    let pinned = granted_skill_ids(pool, agent_id).await?;

    // Effective skill ids: pinned∩entitled (scoped) or the full entitlement.
    // A key with grants is scoped; one without the flag gets it here.
    if !pinned.is_empty() && !agent.is_scoped_key() {
        pin_user_key(pool, agent_id).await?;
    }
    let unscoped = pinned.is_empty() && !agent.is_scoped_key();
    let which = match (entitled, unscoped) {
        (None, true) => Skills::All, // superuser, unscoped → every skill
        (None, false) => Skills::Only(pinned), // superuser, scoped → the pinned skills
        (Some(ent), true) => Skills::Only(ent), // non-superuser, unscoped → entitled
        (Some(ent), false) => {
            Skills::Only(pinned.into_iter().filter(|id| ent.contains(id)).collect())
        }
    };
    skills_and_tools(pool, which).await
}

async fn fetch_agent(pool: &Pool, agent_id: i64) -> Result<Option<Agent>, AgentError> {
    use crate::sql::FetcherPool as _;
    Ok(Agent::objects()
        .filter("id", agent_id)
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next())
}

async fn fetch_user(pool: &Pool, user_id: i64) -> Result<Option<User>, AgentError> {
    use crate::sql::FetcherPool as _;
    Ok(User::objects()
        .filter("id", user_id)
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next())
}

// ================================================================ user keys
// A "user key" is a personal, user-owned [`Agent`]: a member generates one so
// an LLM/MCP client can act on their behalf. Its capabilities are entirely
// permission-driven (see [`resolve_user_agent_grants`]); the app never
// pins tools onto it.

/// Allocate a per-tenant-unique agent name for `user_id`'s new key.
async fn unique_key_name(pool: &Pool, user_id: i64) -> Result<String, AgentError> {
    use crate::sql::FetcherPool as _;

    for _ in 0..6 {
        let mut b = [0u8; 5];
        os_fill(&mut b);
        let name = format!("uk_{user_id}_{}", hex::hex_encode(&b));
        let taken: Vec<Agent> = Agent::objects()
            .filter("name", name.clone())
            .limit(1)
            .fetch(pool)
            .await?;
        if taken.is_empty() {
            return Ok(name);
        }
    }
    Err(AgentError::Secret(
        "could not allocate a unique key name".to_owned(),
    ))
}

/// Create a personal, user-owned MCP key. The returned [`AgentSecret::token`]
/// (`prefix.secret`) is shown once and never recoverable.
///
/// `skills` sets the key's scope:
/// * **empty** → an *unscoped* key that can use everything the owner is
///   entitled to (their full permission-derived skill set, or all skills for a
///   superuser).
/// * **non-empty** → a *scoped* key limited to exactly those skill codenames
///   (a single skill or a skillset). Each must be a real skill the owner is
///   entitled to; otherwise this fails — you can't mint a key more capable than
///   yourself. Scoping pins [`AgentGrant`]s, and resolution always re-intersects
///   with the owner's current entitlement at mint
///   ([`resolve_user_agent_grants`]).
///
/// # Errors
/// [`AgentError::NotFound`] for an unknown skill codename;
/// [`AgentError::Tenancy`] if the owner isn't entitled to a requested skill;
/// a DB / secret-generation error otherwise.
pub async fn create_user_key(
    pool: &Pool,
    user_id: i64,
    label: &str,
    skills: &[String],
) -> Result<AgentSecret, AgentError> {
    // Resolve + entitlement-check every requested skill up front, so an invalid
    // request fails before any key row is written.
    let mut skill_ids: Vec<i64> = Vec::new();
    if !skills.is_empty() {
        // A missing or inactive owner is entitled to nothing.
        let entitled = match fetch_user(pool, user_id).await?.filter(|u| u.active) {
            Some(owner) => user_entitled_skill_ids(pool, &owner).await?,
            None => Some(Vec::new()),
        };
        for codename in skills {
            let skill = skill_named(pool, codename)
                .await?
                .ok_or_else(|| AgentError::NotFound(codename.clone()))?;
            let sid = skill.id.require()?;
            let entitled_to_it = match &entitled {
                None => true, // superuser
                Some(ids) => ids.contains(&sid),
            };
            if !entitled_to_it {
                return Err(AgentError::Tenancy(TenancyError::Validation(format!(
                    "owner is not entitled to skill `{codename}`"
                ))));
            }
            if !skill_ids.contains(&sid) {
                skill_ids.push(sid);
            }
        }
    }

    let name = unique_key_name(pool, user_id).await?;
    let (token, prefix, hash) = generate_credential().await?;
    let mut agent = Agent {
        id: Auto::default(),
        name,
        secret_prefix: prefix,
        secret_hash: hash,
        active: true,
        created_at: Auto::default(),
        secret_rotated_at: None,
        user_id: Some(user_id),
        data: json!({
            "kind": "user_key",
            "label": label,
            "scoped": !skill_ids.is_empty(),
        }),
    };
    // The key and its grants together: a key left alone by a failed grant
    // would stay in the user's list, its secret never shown.
    let inner = pool.clone();
    let agent = sql::atomic(pool, |_tx| {
        Box::pin(async move {
            agent.insert(&inner).await?;
            let agent_id = agent.id.require()?;
            // Pin the scoped skills as grants (the per-key scope).
            for skill_id in skill_ids {
                let mut grant = AgentGrant {
                    id: Auto::default(),
                    agent_id,
                    skill_id,
                    data: json!({}),
                };
                grant.insert(&inner).await?;
            }
            Ok::<_, AgentError>(agent)
        })
    })
    .await?;
    Ok(AgentSecret { agent, token })
}

/// List a user's personal keys, newest first.
///
/// # Errors
/// Propagates DB errors.
pub async fn list_user_keys(pool: &Pool, user_id: i64) -> Result<Vec<Agent>, AgentError> {
    use crate::sql::FetcherPool as _;
    Ok(Agent::objects()
        .filter("user_id", user_id)
        .order_by(&[("created_at", true)])
        .fetch(pool)
        .await?)
}

/// Revoke (delete) one of `user_id`'s keys by agent id. Verifies ownership —
/// a key that isn't the user's is reported as [`AgentError::NotFound`], not
/// deleted. Explicit grants are removed first (not relying on FK cascade,
/// which some SQLite connections don't enforce).
///
/// # Errors
/// [`AgentError::NotFound`] if the key doesn't exist or isn't owned by
/// `user_id`.
pub async fn revoke_user_key(pool: &Pool, user_id: i64, agent_id: i64) -> Result<(), AgentError> {
    use crate::sql::FetcherPool as _;

    let agent = Agent::objects()
        .filter("id", agent_id)
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next()
        .filter(|a| a.user_id == Some(user_id))
        .ok_or_else(|| AgentError::NotFound(format!("key #{agent_id}")))?;

    let grants: Vec<AgentGrant> = AgentGrant::objects()
        .filter("agent_id", agent_id)
        .fetch(pool)
        .await?;
    for g in grants {
        g.delete(pool).await?;
    }
    agent.delete(pool).await?;
    Ok(())
}

/// Delete **every** user-owned key belonging to `user_id` — all [`Agent`]
/// rows with `user_id == Some(user_id)` — removing each agent's
/// [`AgentGrant`]s first (not relying on FK cascade, which some SQLite
/// connections don't enforce). Call this from a tenant user-deletion path so a
/// departed member's personal MCP keys can't outlive them. There is no hard FK
/// from `rustango_agents.user_id` to `rustango_users` (it would couple `mcp` →
/// `tenancy`), so orphan cleanup is explicit.
///
/// # Errors
/// Propagates DB errors.
pub async fn delete_user_keys(pool: &Pool, user_id: i64) -> Result<(), AgentError> {
    use crate::sql::FetcherPool as _;

    let agents: Vec<Agent> = Agent::objects()
        .filter("user_id", user_id)
        .fetch(pool)
        .await?;
    for agent in agents {
        let agent_id = agent.id.require()?;
        let grants: Vec<AgentGrant> = AgentGrant::objects()
            .filter("agent_id", agent_id)
            .fetch(pool)
            .await?;
        for g in grants {
            g.delete(pool).await?;
        }
        agent.delete(pool).await?;
    }
    Ok(())
}

/// [`delete_user_keys`] for `users`, in the transaction that deletes them.
#[cfg(feature = "admin")]
pub(crate) async fn delete_user_keys_tx(
    tx: &mut sql::PoolTx<'_>,
    users: &[i64],
) -> Result<(), ExecError> {
    use crate::core::Column as _;
    use crate::sql::FetcherTx as _;

    let owned = || Agent::objects().where_(Agent::user_id.is_in(users.to_vec()));
    let agents: Vec<i64> = owned()
        .fetch_tx(tx)
        .await?
        .iter()
        .map(|a| a.id.require())
        .collect::<Result<_, _>>()?;
    if agents.is_empty() {
        return Ok(());
    }
    let grants = AgentGrant::objects()
        .where_(AgentGrant::agent_id.is_in(agents))
        .compile_delete()?;
    sql::delete_tx(&grants, tx).await?;
    sql::delete_tx(&owned().compile_delete()?, tx).await?;
    Ok(())
}

/// The authorization-relevant state of an agent, as the database has
/// it right now.
///
/// Returned by [`agent_auth_state`] so a caller holding a cached
/// verification can check it against the live row instead of trusting
/// what it cached. Nothing here may be cached across requests: the
/// owner can change and the secret can rotate, and both decide what
/// the request is allowed to do.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AgentAuthState {
    /// `false` once the key is deactivated — refuse.
    pub active: bool,
    /// Current owner. Selects the grant resolver, so a stale value
    /// picks the wrong one.
    pub user_id: Option<i64>,
    /// The credential this row currently accepts, identified by its
    /// public prefix.
    ///
    /// This is what makes a cached verification falsifiable. It is
    /// regenerated on every rotation and is random per credential, so
    /// comparing it against the prefix of the token in hand answers
    /// both "has this been rotated since?" and "does this row even
    /// belong to the credential presented?" — without a clock.
    pub secret_prefix: String,
}

/// Read an agent's current authorization state.
///
/// One indexed lookup, the same one [`agent_token_still_valid`]
/// already performs on every request — so a caller that needs the
/// owner or the rotation stamp pays nothing extra for them.
///
/// # Errors
/// Propagates DB errors.
pub async fn agent_auth_state(
    pool: &Pool,
    agent_id: i64,
) -> Result<Option<AgentAuthState>, AgentError> {
    use crate::sql::FetcherPool as _;

    Ok(Agent::objects()
        .filter("id", agent_id)
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next()
        .map(|a| AgentAuthState {
            active: a.active,
            user_id: a.user_id,
            secret_prefix: a.secret_prefix,
        }))
}

/// `true` when the tenant user owning a personal key is still active.
///
/// Split out so a caller that already read [`AgentAuthState`] can run
/// the owner half without re-reading the agent row.
///
/// # Errors
/// Propagates DB errors.
pub async fn agent_owner_is_active(pool: &Pool, user_id: i64) -> Result<bool, AgentError> {
    use crate::sql::FetcherPool as _;

    Ok(User::objects()
        .filter("id", user_id)
        .limit(1)
        .fetch(pool)
        .await?
        .into_iter()
        .next()
        .is_some_and(|u| u.active))
}

/// Request-time liveness re-check for a verified agent token. MCP agent JWTs
/// are stateless — [`crate::mcp::verify_agent_token`] proves the token is
/// well-formed and tenant-pinned but not that the agent still exists. Call
/// this right after verification (where the tenant [`Pool`] is available) so
/// that revoking / deactivating a key takes effect immediately instead of
/// lingering until the token expires.
///
/// Returns `false` (reject) when the agent row is absent, inactive, owned by
/// another user, or its secret was rotated since `secret_prefix`, and
/// — for a user-owned key — when the owning user is missing or inactive.
///
/// # Errors
/// Propagates DB errors.
pub async fn agent_token_still_valid(
    pool: &Pool,
    agent_id: i64,
    user_id: Option<i64>,
    secret_prefix: &str,
) -> Result<bool, AgentError> {
    Ok(LiveAgent::load(pool, agent_id).await?.is_some_and(|live| {
        live.agent.user_id == user_id && live.agent.secret_prefix == secret_prefix
    }))
}

/// An agent that passed the request-time checks, with its owner's row.
///
/// Only [`LiveAgent::load`] builds one: the agent row is active and, for
/// a user-owned key, its owner exists and is active. Grants resolve from
/// these rows, so a request reads each of them once. Never cache one.
pub(crate) struct LiveAgent {
    pub(crate) agent: Agent,
    owner: Option<User>,
}

impl LiveAgent {
    /// Read the agent and its owner; `None` when either check fails.
    ///
    /// # Errors
    /// Propagates DB errors.
    pub(crate) async fn load(pool: &Pool, agent_id: i64) -> Result<Option<Self>, AgentError> {
        match fetch_agent(pool, agent_id).await? {
            Some(agent) => Self::of(pool, agent).await,
            None => Ok(None),
        }
    }

    /// [`Self::load`] for an agent row just read.
    ///
    /// # Errors
    /// Propagates DB errors.
    pub(crate) async fn of(pool: &Pool, agent: Agent) -> Result<Option<Self>, AgentError> {
        if !agent.active {
            return Ok(None);
        }
        let owner = match agent.user_id {
            None => None,
            Some(uid) => match fetch_user(pool, uid).await? {
                Some(user) if user.active => Some(user),
                _ => return Ok(None),
            },
        };
        Ok(Some(Self { agent, owner }))
    }

    pub(crate) fn id(&self) -> Result<i64, UnsavedRow> {
        self.agent.id.require()
    }

    /// `(skill codenames, tools)`: the owner's entitlement for a user
    /// key, the agent's own grants for a machine agent.
    ///
    /// # Errors
    /// Propagates DB / permission-lookup errors.
    pub(crate) async fn grants(
        &self,
        pool: &Pool,
    ) -> Result<(Vec<String>, Vec<String>), AgentError> {
        match &self.owner {
            Some(owner) => user_key_grants(pool, &self.agent, owner).await,
            None => resolve_agent_grants(pool, self.id()?).await,
        }
    }
}

// ====================================================== resources

/// A resource attached to a skill. The body is
/// carried in `data.text`; `mime` is the advertised MIME type.
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "rustango_agent_skill_resources",
    app = "tenancy",
    access = "admin_only"
)]
#[non_exhaustive]
pub struct AgentSkillResource {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "rustango_agent_skills", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The skill the resource belongs to.")]
    #[rustango(verbose_name = "Skill")]
    pub skill_id: i64,
    #[rustango(max_length = 500)]
    #[rustango(help_text = "The resource's MCP URI, e.g. `docs://support/faq`.")]
    #[rustango(verbose_name = "URI")]
    pub resource_uri: String,
    #[rustango(max_length = 100)]
    #[rustango(help_text = "The type agents are told, e.g. `text/markdown`.")]
    #[rustango(verbose_name = "MIME type")]
    pub mime: String,
    #[rustango(default = "'{}'")]
    #[rustango(help_text = "The resource body in `text`, e.g. `{\"text\": \"...\"}`.")]
    #[rustango(verbose_name = "Data")]
    pub data: Value,
}

impl AgentSkillResource {
    /// An unsaved resource `resource_uri` of type `mime` for skill `skill_id`.
    #[must_use]
    pub fn new(skill_id: i64, resource_uri: impl Into<String>, mime: impl Into<String>) -> Self {
        Self {
            id: Auto::Unset,
            skill_id,
            resource_uri: resource_uri.into(),
            mime: mime.into(),
            data: json!({}),
        }
    }
}

/// Attach a resource (uri + mime + text body) to a skill.
///
/// # Errors
/// [`AgentError::NotFound`] if the skill codename doesn't exist.
pub async fn add_skill_resource(
    pool: &Pool,
    skill_codename: &str,
    uri: &str,
    mime: &str,
    body: &str,
) -> Result<AgentSkillResource, AgentError> {
    let skill_id = skill_named(pool, skill_codename)
        .await?
        .ok_or_else(|| AgentError::NotFound(skill_codename.to_owned()))?
        .id
        .get()
        .copied()
        .unwrap_or_default();

    let mut res = AgentSkillResource {
        id: Auto::default(),
        skill_id,
        resource_uri: uri.to_owned(),
        mime: mime.to_owned(),
        data: json!({ "text": body }),
    };
    res.insert(pool).await?;
    Ok(res)
}

/// Add `tools` (by name) to a skill that already exists, and return how many
/// were new. Tools the skill already has are left alone, so calling it again
/// is safe. All tools are added, or none.
///
/// When something was new, the tenant's open MCP streams are told that the
/// tool list changed, after the commit: on this process, or on every one
/// with [`McpEvents`](crate::mcp::McpEvents) on. A name no tool is
/// registered under is added with a warning, as [`create_skill`] accepts it.
///
/// # Errors
/// [`AgentError::NotFound`] if the skill codename doesn't exist.
pub async fn add_skill_tools(
    pool: &Pool,
    tenant: &TenantSlug,
    skill_codename: &str,
    tools: &[String],
) -> Result<usize, AgentError> {
    let (codename, wanted) = (skill_codename.to_owned(), tools.to_vec());
    let (tenant, inner) = (tenant.clone(), pool.clone());
    let added = sql::atomic(pool, |_tx| {
        Box::pin(async move {
            let added = insert_missing_tools(&inner, &codename, wanted).await?;
            if added.is_some_and(|n| n > 0) {
                changed(&inner, &tenant, None, Kind::Tools).await?;
            }
            Ok::<_, ExecError>(added)
        })
    })
    .await?
    .ok_or_else(|| AgentError::NotFound(skill_codename.to_owned()))?;
    if added > 0 {
        warn_unregistered(skill_codename, tools);
    }
    Ok(added)
}

/// [`add_skill_tools`] in the caller's transaction; `None`: no such skill.
async fn insert_missing_tools(
    pool: &Pool,
    codename: &str,
    wanted: Vec<String>,
) -> Result<Option<usize>, ExecError> {
    let Some((skill, rows)) = lock_skill(pool, codename).await? else {
        return Ok(None);
    };
    let have = rows.into_iter().map(|t| t.tool_name).collect();
    insert_tools(pool, skill.id.require()?, have, wanted)
        .await
        .map(Some)
}

/// The skill `codename` and its tool rows, locked for the caller's transaction.
async fn lock_skill(
    pool: &Pool,
    codename: &str,
) -> Result<Option<(AgentSkill, Vec<AgentSkillTool>)>, ExecError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;

    // The row lock makes two callers take turns: no unique key stops a double.
    let skill = AgentSkill::objects()
        .where_(AgentSkill::codename.eq(codename))
        .select_for_update()
        .fetch(pool)
        .await?
        .into_iter()
        .find(|s| s.codename == codename);
    let Some(skill) = skill else {
        return Ok(None);
    };
    let skill_id = skill.id.require()?;
    // Locked too: on MySQL a plain read could show a snapshot from before the wait.
    let tools = AgentSkillTool::objects()
        .where_(AgentSkillTool::skill_id.eq(skill_id))
        .select_for_update()
        .fetch(pool)
        .await?;
    Ok(Some((skill, tools)))
}

/// What [`update_skill`] and [`upsert_skill`] set. A field left `None` stays as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SkillChanges {
    pub name: Option<String>,
    pub description: Option<String>,
    /// The MCP prompt body.
    pub instructions: Option<String>,
    /// The whole new tool list: a tool that is not in it is taken away.
    pub tools: Option<Vec<String>>,
}

impl SkillChanges {
    /// Changes nothing yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the readable name.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Set the description.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the instructions, the MCP prompt body.
    #[must_use]
    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// Set the whole tool list: a tool that is not in it is taken away.
    #[must_use]
    pub fn tools<S: Into<String>>(mut self, tools: impl IntoIterator<Item = S>) -> Self {
        self.tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }
}

/// Change a skill that already exists; `true` when something was different.
/// Everything is saved, or nothing. Grants stay, so every agent and user key
/// that has the skill gets the new tools with its next request.
///
/// Open MCP streams are told as in [`add_skill_tools`], and a name no tool is
/// registered under is saved with a warning.
///
/// # Errors
/// [`AgentError::NotFound`] if the skill codename doesn't exist.
pub async fn update_skill(
    pool: &Pool,
    tenant: &TenantSlug,
    skill_codename: &str,
    changes: SkillChanges,
) -> Result<bool, AgentError> {
    let (codename, wanted) = (skill_codename.to_owned(), changes.clone());
    let (tenant, inner) = (tenant.clone(), pool.clone());
    let changed = sql::atomic(pool, |_tx| {
        Box::pin(async move {
            let Some((skill, rows)) = lock_skill(&inner, &codename).await? else {
                return Ok(None);
            };
            let skill_id = skill.id.require()?;
            let texts = set_texts(&inner, skill, &wanted).await?;
            let tools = match wanted.tools {
                Some(tools) => set_tools(&inner, skill_id, rows, tools).await?,
                None => false,
            };
            // The texts are in the prompt list: `Grants` covers every list.
            let kind = match (texts, tools) {
                (true, _) => Some(Kind::Grants),
                (false, true) => Some(Kind::Tools),
                (false, false) => None,
            };
            if let Some(kind) = kind {
                changed(&inner, &tenant, None, kind).await?;
            }
            Ok::<_, ExecError>(Some(kind.is_some()))
        })
    })
    .await?
    .ok_or_else(|| AgentError::NotFound(skill_codename.to_owned()))?;
    if changed {
        warn_unregistered(skill_codename, &changes.tools.unwrap_or_default());
    }
    Ok(changed)
}

/// Save the texts of `changes` that differ from `skill`'s; whether any did.
async fn set_texts(
    pool: &Pool,
    mut skill: AgentSkill,
    changes: &SkillChanges,
) -> Result<bool, ExecError> {
    let mut changed = false;
    for (field, new) in [
        (&mut skill.name, &changes.name),
        (&mut skill.description, &changes.description),
        (&mut skill.instructions, &changes.instructions),
    ] {
        if let Some(new) = new.as_ref().filter(|new| *new != field) {
            field.clone_from(new);
            changed = true;
        }
    }
    if changed {
        let texts = (
            AgentSkill::name,
            AgentSkill::description,
            AgentSkill::instructions,
        );
        skill.save_partial_typed(texts, pool).await?;
    }
    Ok(changed)
}

/// Make `wanted` the skill's tools, each once; whether a row came or went.
async fn set_tools(
    pool: &Pool,
    skill_id: i64,
    rows: Vec<AgentSkillTool>,
    wanted: Vec<String>,
) -> Result<bool, ExecError> {
    let mut have = HashSet::new();
    let mut gone = false;
    for row in rows {
        // `insert` is false for a double: that row goes too.
        if !wanted.contains(&row.tool_name) || !have.insert(row.tool_name.clone()) {
            row.delete(pool).await?;
            gone = true;
        }
    }
    Ok(insert_tools(pool, skill_id, have, wanted).await? > 0 || gone)
}

/// [`update_skill`], or [`create_skill`] when there is no such skill yet;
/// `true` when something was created or different. Call it at each start for
/// each tenant to bring a skill up to date with the app.
///
/// A new skill without a name is named like its codename.
///
/// # Errors
/// As [`update_skill`], without `NotFound`. [`AgentError::Duplicate`] when
/// the database takes the codename for the one of another skill, as MySQL does
/// with `reader` and `Reader`.
pub async fn upsert_skill(
    pool: &Pool,
    tenant: &TenantSlug,
    skill_codename: &str,
    changes: SkillChanges,
) -> Result<bool, AgentError> {
    match update_skill(pool, tenant, skill_codename, changes.clone()).await {
        Err(AgentError::NotFound(_)) => {}
        done => return done,
    }
    let created = create_skill(
        pool,
        skill_codename,
        changes.name.as_deref().unwrap_or(skill_codename),
        changes.description.as_deref().unwrap_or_default(),
        changes.instructions.as_deref().unwrap_or_default(),
        changes.tools.as_deref().unwrap_or_default(),
    )
    .await;
    match created {
        Ok(_) => Ok(true),
        // Another process created it in between.
        Err(AgentError::Duplicate(_)) => {
            match update_skill(pool, tenant, skill_codename, changes).await {
                Err(AgentError::NotFound(name)) => Err(AgentError::Duplicate(name)),
                done => done,
            }
        }
        Err(e) => Err(e),
    }
}

/// Fetch the granted skills (by codename) — each is an MCP prompt source
/// (its `instructions` is the prompt body).
///
/// # Errors
/// Propagates DB errors.
pub async fn skills_by_codenames(
    pool: &Pool,
    codenames: &[String],
) -> Result<Vec<AgentSkill>, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    if codenames.is_empty() {
        return Ok(vec![]);
    }
    Ok(AgentSkill::objects()
        .where_(AgentSkill::codename.is_in(codenames.to_vec()))
        .order_by(&[("codename", false)])
        .fetch(pool)
        .await?
        .into_iter()
        .filter(|s| codenames.contains(&s.codename))
        .collect())
}

/// Fetch the resources of the agent's granted skills (by skill codename).
///
/// # Errors
/// Propagates DB errors.
pub async fn resources_for_skills(
    pool: &Pool,
    codenames: &[String],
) -> Result<Vec<AgentSkillResource>, AgentError> {
    use crate::core::Column as _;
    use crate::sql::FetcherPool as _;
    if codenames.is_empty() {
        return Ok(vec![]);
    }
    let skill_ids: Vec<i64> = AgentSkill::objects()
        .where_(AgentSkill::codename.is_in(codenames.to_vec()))
        .fetch(pool)
        .await?
        .into_iter()
        .filter(|s| codenames.contains(&s.codename))
        .map(|s| s.id.require())
        .collect::<Result<_, _>>()?;
    if skill_ids.is_empty() {
        return Ok(vec![]);
    }
    // A fixed order: `resources/list` pages by offset, and a bare scan may reorder.
    Ok(AgentSkillResource::objects()
        .where_(AgentSkillResource::skill_id.is_in(skill_ids))
        .order_by(&[("id", false)])
        .fetch(pool)
        .await?)
}

impl From<UnsavedRow> for AgentError {
    fn from(e: UnsavedRow) -> Self {
        Self::Db(e.into())
    }
}
