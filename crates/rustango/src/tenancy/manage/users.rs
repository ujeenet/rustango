//! User-account verbs: `create-operator` (registry-side) and
//! `create-user` (per-tenant).
//!
//! v0.38 — generic over the tenant backend via `TenantPools<DB>`.
//! The per-tenant verbs (create-user / set-superuser / reset-password)
//! rely on `scoped_tenant_pool` which on PG dispatches through schema-
//! mode + database-mode, and on sqlite/mysql resolves to database-mode
//! only. The `_pool` ORM family (`fetch`, `save_pool`,
//! `update_pool`) drives every backend-uniform query path so the same
//! verb body runs on PG / MySQL / SQLite.

use std::io::Write;

use crate::core::Column as _;
use crate::sql::{Auto, FetcherPool, UpdaterPool as _};

use crate::tenancy::error::TenancyError;
use crate::tenancy::manage::args::{parse, Parsed, Spec};
use crate::tenancy::manage_interactive;
use crate::tenancy::pools::TenantPools;
use crate::tenancy::TenantDb;

/// Switches every new-password verb takes (#2589).
const PASSWORD_SWITCHES: [&str; 3] = ["--generate", "--password-stdin", "--skip-validation"];
const CHANGE_PASSWORD_SWITCHES: [&str; 4] = [
    "--generate",
    "--password-stdin",
    "--skip-validation",
    "--current-stdin",
];

/// The current password, kept out of argv when it comes from stdin or env.
fn current_password(verb: &str, parsed: &Parsed) -> Result<String, TenancyError> {
    let current = parsed.value("--current")?.map(str::to_owned);
    manage_interactive::read_current_password(current, parsed.has("--current-stdin"))
        .map_err(|e| password_error(verb, e))
}

/// Wrong or missing flags are usage; a refused password is not.
fn password_error(verb: &str, e: manage_interactive::NewPasswordError) -> TenancyError {
    use manage_interactive::NewPasswordError as E;
    match e {
        E::Io(e) => TenancyError::Io(e),
        e @ (E::Mismatch | E::Invalid(_)) => TenancyError::Validation(format!("{verb}: {e}")),
        e => super::args::usage_error(format!("{verb}: {e}")),
    }
}

/// A generated password, or one read and validated like the forms (#2589).
fn new_password(verb: &str, parsed: &Parsed, prompt: &str) -> Result<(String, bool), TenancyError> {
    use manage_interactive::PasswordInput;
    let password = parsed.value("--password")?.map(str::to_owned);
    let stdin = parsed.has("--password-stdin");
    if parsed.has("--generate") {
        if password.is_some() || stdin {
            return Err(super::args::usage_error(format!(
                "{verb}: --generate and --password are mutually exclusive"
            )));
        }
        return Ok((crate::tenancy::password::generate(20), true));
    }
    let err = |e| password_error(verb, e);
    let input = PasswordInput::from_flags(password, stdin).map_err(err)?;
    manage_interactive::read_new_password(input, parsed.has("--skip-validation"), prompt)
        .map(|p| (p, false))
        .map_err(err)
}

// ---------- create-operator (Slice 6) ----------

pub(super) async fn create_operator_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    const USAGE: &str = "create-operator <username> [--password <p> | --password-stdin | --generate] [--skip-validation]";
    let parsed = parse(
        args,
        &Spec {
            verb: "create-operator",
            usage: USAGE,
            switches: &PASSWORD_SWITCHES,
            valued: &["--password"],
            max_positionals: 1,
        },
    )?;
    let username_arg = parsed.positional(0).cloned();
    // Prompt for missing values when stdin is a TTY; programmatic
    // callers that pass `None` on a non-interactive stream still get
    // the original Validation error.
    let username = match username_arg {
        Some(u) => u,
        None => manage_interactive::ask("Username: ")
            .map_err(TenancyError::Io)?
            .ok_or_else(|| {
                super::args::usage_error(
                    "create-operator requires a username positional argument".into(),
                )
            })?,
    };
    let (plain, generated) = new_password("create-operator", &parsed, "Password: ")?;

    // Reject duplicate username up front.
    let registry = pools.registry_pool();
    let existing: Vec<crate::tenancy::Operator> = crate::tenancy::Operator::objects()
        .where_(crate::tenancy::Operator::username.eq(username.clone()))
        .fetch(&registry)
        .await?;
    if !existing.is_empty() {
        return Err(TenancyError::Validation(format!(
            "operator `{username}` already exists in the registry"
        )));
    }

    let mut op = crate::tenancy::Operator {
        id: Auto::default(),
        username: username.clone(),
        password_hash: crate::tenancy::password::hash_async(&plain).await?,
        active: true,
        created_at: chrono::Utc::now(),
        password_changed_at: None,
        sessions_revoked_at: None,
    };
    op.insert(&registry).await?;
    let id = op.id.require()?;
    if generated {
        writeln!(w, "created operator `{username}` (id {id})")?;
        manage_interactive::print_secret_once(w, "generated password", &plain)?;
    } else {
        writeln!(w, "created operator `{username}` (id {id})")?;
    }
    Ok(())
}

// ---------- create-user (Slice 6) ----------

/// The error of a refused new user: a taken name or email in words, by the key
/// that refused it; any other error as it came.
fn refused_user(
    e: crate::sql::ExecError,
    slug: &str,
    username: &str,
    email: Option<&str>,
) -> TenancyError {
    let model = <crate::auth::User as crate::core::Model>::SCHEMA;
    let clash = if e.is_unique_violation() {
        e.clashing_columns(model)
    } else {
        Vec::new()
    };
    let what = match (clash.as_slice(), email) {
        (["username"], _) => format!("user `{username}`"),
        (["email"], Some(email)) => format!("a user with the email `{email}`"),
        _ => return e.into(),
    };
    TenancyError::Validation(format!("{what} already exists in tenant `{slug}`"))
}

pub(super) async fn create_user_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    // Flags may sit anywhere: `create-user acme --superuser` once made a
    // user named `--superuser` (#1910).
    let parsed = parse(
        args,
        &Spec {
            verb: "create-user",
            usage: "create-user <slug> <username> [--email <e>] [--password <p> | --password-stdin | --generate] [--skip-validation] [--superuser]",
            switches: &["--generate", "--password-stdin", "--skip-validation", "--superuser"],
            valued: &["--password", "--email"],
            max_positionals: 2,
        },
    )?;
    let slug_arg = parsed.positional(0).cloned();
    let username_arg = parsed.positional(1).cloned();
    let email = parsed
        .value("--email")?
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_owned);
    let mut is_superuser = parsed.has("--superuser");
    let slug = match slug_arg {
        Some(s) => s,
        None => manage_interactive::ask("Tenant slug: ")
            .map_err(TenancyError::Io)?
            .ok_or_else(|| {
                super::args::usage_error(
                    "create-user requires a tenant slug as the first positional argument".into(),
                )
            })?,
    };
    let username = match username_arg {
        Some(u) => u,
        None => manage_interactive::ask("Username: ")
            .map_err(TenancyError::Io)?
            .ok_or_else(|| {
                super::args::usage_error(
                    "create-user requires a username as the second positional argument".into(),
                )
            })?,
    };
    let (plain, generated) = new_password("create-user", &parsed, "Password: ")?;

    // Look up the tenant.
    let registry = pools.registry_pool();
    let orgs: Vec<crate::core::tenant::Org> = crate::core::tenant::Org::objects()
        .where_(crate::core::tenant::Org::slug.eq(slug.clone()))
        .fetch(&registry)
        .await?;
    orgs.into_iter().next().ok_or_else(|| {
        TenancyError::Validation(format!("create-user: no tenant with slug `{slug}`"))
    })?;

    let hash = crate::tenancy::password::hash_async(&plain).await?;

    // v0.38 — open a tenant-scoped Pool enum (handles schema-mode on
    // PG, database-mode on any backend). Then drive the read/write
    // through the tri-dialect ORM (FetcherPool::fetch +
    // Model::save_pool) so the same code runs on PG / MySQL / SQLite.
    use crate::sql::FetcherPool as _;
    let scoped = scoped_tenant_pool(pools, registry_url, &slug).await?;

    // v0.27.6 — first-user-auto-superuser. When a tenant has zero
    // existing rows in `rustango_users`, the first user is implicitly
    // promoted to superuser even if `--superuser` wasn't passed.
    let mut auto_promoted = false;
    if !is_superuser {
        // `?`, not a default: a failed read is not "no users" (#1910).
        let existing: Vec<crate::auth::User> =
            crate::auth::User::objects().limit(1).fetch(&scoped).await?;
        if existing.is_empty() {
            is_superuser = true;
            auto_promoted = true;
        }
    }

    let user = crate::tenancy::auth::NewUser {
        username: &username,
        password_hash: hash,
        is_superuser,
        email: email.as_deref(),
    }
    .insert(&scoped)
    .await;
    let user = match user {
        Err(TenancyError::Exec(e)) => {
            return Err(refused_user(e, &slug, &username, email.as_deref()));
        }
        user => user?,
    };
    let row_id: i64 = user.id.require()?;
    if auto_promoted {
        writeln!(
            w,
            "created user `{username}` in tenant `{slug}` (id {row_id}, superuser=true) — \
             auto-promoted because they're the first user of the tenant; pass `--superuser` \
             explicitly to silence this notice on subsequent setups"
        )?;
    } else {
        writeln!(
            w,
            "created user `{username}` in tenant `{slug}` (id {row_id}, superuser={is_superuser})"
        )?;
    }
    let field = crate::tenancy::login_field();
    writeln!(w, "  signs in with: {}", field.label().to_lowercase())?;
    #[cfg(feature = "sso")]
    if field == crate::auth::login_field::LoginField::Email && email.is_none() {
        writeln!(
            w,
            "  note: no --email given, so this user cannot sign in while login_field = \"email\""
        )?;
    }
    if generated {
        manage_interactive::print_secret_once(w, "generated password", &plain)?;
    }
    Ok(())
}

// ---------- create-superuser (v0.27.6, #77 partial) ----------

/// `create-superuser <slug> <username> [--password <s>]`.
/// Convenience entrypoint that always sets `is_superuser = true` —
/// equivalent to `create-user <slug> <username> --superuser` but
/// with a clearer name and prompts when args are missing.
pub(super) async fn create_superuser_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    // Forward to `create_user_cmd` with `--superuser` injected; the
    // parser there takes flags anywhere, so no args still prompts.
    let mut forwarded: Vec<String> = args.to_vec();
    if !forwarded.iter().any(|s| s == "--superuser") {
        forwarded.push("--superuser".into());
    }
    create_user_cmd(pools, registry_url, &forwarded, w).await
}

// ---------- set-superuser (v0.27.6) ----------

/// `set-superuser <slug> <username> [--on|--off]` toggles
/// `rustango_users.is_superuser` on an existing tenant user. The
/// non-superuser-can't-see-anything failure mode is the most common
/// reason for this verb existing — a freshly-onboarded user lacks
/// any granted CRUD codenames and the admin sidebar appears empty.
/// Promoting them to superuser bypasses the per-codename check.
pub(super) async fn set_superuser_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    const USAGE: &str = "set-superuser <slug> <username> [--on|--off]";
    let parsed = parse(
        args,
        &Spec {
            verb: "set-superuser",
            usage: USAGE,
            switches: &["--on", "--off"],
            valued: &[],
            max_positionals: 2,
        },
    )?;
    let slug = parsed.required(0, USAGE)?;
    let username = parsed.required(1, USAGE)?;
    // `--on --off` was last-wins; refused now, like every on/off verb.
    let on = parsed.on_off()?.unwrap_or(true);
    let pool = scoped_tenant_pool(pools, registry_url, &slug).await?;
    use crate::auth::User;
    let affected = User::objects()
        .where_(User::username.eq(username.clone()))
        .update()
        .set_typed(User::is_superuser.set(on))
        .execute(&pool)
        .await
        .map_err(|e| TenancyError::Validation(format!("set-superuser: {e}")))?;
    if affected == 0 {
        return Err(TenancyError::Validation(format!(
            "set-superuser: no user `{username}` in tenant `{slug}`"
        )));
    }
    writeln!(
        w,
        "set is_superuser={on} on user `{username}` in tenant `{slug}`"
    )?;
    Ok(())
}

// ---------- revoke-passkey ----------

/// `revoke-passkey <slug> <username> [--credential <id>]`: delete one of a
/// tenant user's passkeys, or all of them. The admin does not serve the table.
#[cfg(feature = "passkey")]
pub(super) async fn revoke_passkey_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    const USAGE: &str = "revoke-passkey <slug> <username> [--credential <id>]";
    let parsed = parse(
        args,
        &Spec {
            verb: "revoke-passkey",
            usage: USAGE,
            switches: &[],
            valued: &["--credential"],
            max_positionals: 2,
        },
    )?;
    let slug = parsed.required(0, USAGE)?;
    let username = parsed.required(1, USAGE)?;
    let pool = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let fail = |e: crate::sql::ExecError| TenancyError::Validation(format!("revoke-passkey: {e}"));
    use crate::auth::User;
    let user = User::objects()
        .where_(User::username.eq(username.clone()))
        .fetch(&pool)
        .await
        .map_err(fail)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            TenancyError::Validation(format!(
                "revoke-passkey: no user `{username}` in tenant `{slug}`"
            ))
        })?;
    let uid = user.id.require()?;
    match parsed.value("--credential")? {
        Some(cred) => {
            if !crate::auth::passkey::revoke::<User>(&pool, uid, cred)
                .await
                .map_err(fail)?
            {
                return Err(TenancyError::Validation(format!(
                    "revoke-passkey: user `{username}` has no passkey `{cred}`"
                )));
            }
            writeln!(w, "revoked passkey `{cred}` of user `{username}` in tenant `{slug}` and ended their sessions")?;
        }
        None => {
            let n = crate::auth::passkey::revoke_all::<User>(&pool, uid)
                .await
                .map_err(fail)?;
            writeln!(w, "revoked {n} passkey(s) of user `{username}` in tenant `{slug}` and ended their sessions")?;
        }
    }
    Ok(())
}

/// `reset-user-totp <slug> <username>`: end the user's sessions and drop
/// their two-factor device, for a lost one. Audited with `source = cli`.
#[cfg(feature = "totp")]
pub(super) async fn reset_user_totp_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    use crate::auth::User;
    use crate::orm::audit::{AuditOp, AuditSource, PendingEntry};
    const USAGE: &str = "reset-user-totp <slug> <username>";
    let parsed = parse(
        args,
        &Spec {
            verb: "reset-user-totp",
            usage: USAGE,
            switches: &[],
            valued: &[],
            max_positionals: 2,
        },
    )?;
    let slug = parsed.required(0, USAGE)?;
    let username = parsed.required(1, USAGE)?;
    let pool = scoped_tenant_pool(pools, registry_url, &slug).await?;
    let fail = |e: crate::sql::ExecError| TenancyError::Validation(format!("reset-user-totp: {e}"));
    let user = User::objects()
        .where_(User::username.eq(username.clone()))
        .fetch(&pool)
        .await
        .map_err(fail)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            TenancyError::Validation(format!(
                "reset-user-totp: no user `{username}` in tenant `{slug}`"
            ))
        })?;
    if crate::tenancy::reset_user_totp(&pool, &user)
        .await
        .map_err(fail)?
        == 0
    {
        writeln!(
            w,
            "`{username}` in tenant `{slug}` has no two-factor device; their sessions are ended"
        )?;
        return Ok(());
    }
    let entry = PendingEntry::new(
        "rustango_users",
        user.id.require()?.to_string(),
        AuditOp::Action,
        AuditSource::Custom("cli".into()),
        serde_json::json!({ "action": "totp_reset" }),
    );
    crate::orm::audit::emit_one(&pool, &entry)
        .await
        .map_err(fail)?;
    writeln!(
        w,
        "two-factor device removed for `{username}` in tenant `{slug}`; their sessions are ended"
    )?;
    Ok(())
}

// ---------- reset-password (v0.27.6, #77 partial) ----------

/// `reset-password <slug> <username> [--password <s>]` updates a
/// tenant user's password hash without requiring the current
/// password. Use this from the admin's perspective to recover a
/// locked-out user; tenant users themselves should change their
/// password via the (still-pending #77) self-serve UI.
pub(super) async fn reset_password_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    const USAGE: &str = "reset-password <slug> <username> [--password <s> | --password-stdin | --generate] [--skip-validation]";
    let parsed = parse(
        args,
        &Spec {
            verb: "reset-password",
            usage: USAGE,
            switches: &PASSWORD_SWITCHES,
            valued: &["--password"],
            max_positionals: 2,
        },
    )?;
    let slug = parsed.required(0, USAGE)?;
    let username = parsed.required(1, USAGE)?;
    let (plain, generated) = new_password("reset-password", &parsed, "New password: ")?;
    let hash = crate::tenancy::password::hash_async(&plain).await?;
    let pool = scoped_tenant_pool(pools, registry_url, &slug).await?;
    use crate::auth::User;
    let affected = User::objects()
        .where_(User::username.eq(username.clone()))
        .update()
        .set_typed(User::password_hash.set(hash))
        .set_typed(User::password_changed_at.set(Some(chrono::Utc::now())))
        .execute(&pool)
        .await
        .map_err(|e| TenancyError::Validation(format!("reset-password: {e}")))?;
    if affected == 0 {
        return Err(TenancyError::Validation(format!(
            "reset-password: no user `{username}` in tenant `{slug}`"
        )));
    }
    writeln!(w, "password reset for user `{username}` in tenant `{slug}`")?;
    if generated {
        manage_interactive::print_secret_once(w, "generated password", &plain)?;
    }
    Ok(())
}

// ---------- reset-operator-password (v0.27.6) ----------

/// `reset-operator-password <username> [--password <s>]` updates an
/// operator's password hash on the registry pool. Recovery path
/// when an operator forgets their password and there's no other
/// admin who can reset via the (pending #77) UI.
pub(super) async fn reset_operator_password_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    const USAGE: &str = "reset-operator-password <username> [--password <s> | --password-stdin | --generate] [--skip-validation]";
    let parsed = parse(
        args,
        &Spec {
            verb: "reset-operator-password",
            usage: USAGE,
            switches: &PASSWORD_SWITCHES,
            valued: &["--password"],
            max_positionals: 1,
        },
    )?;
    let username = parsed.required(0, USAGE)?;
    let (plain, generated) = new_password("reset-operator-password", &parsed, "New password: ")?;
    let hash = crate::tenancy::password::hash_async(&plain).await?;
    // Route the operator-password rotate through the ORM so the SQL
    // gets per-dialect placeholders + identifier quoting + `NOW()` is
    // a value we set on the Rust side (chrono::Utc::now()) instead of
    // a PG-only SQL function.
    let registry = pools.registry_pool();
    let existing: Vec<crate::tenancy::Operator> = crate::tenancy::Operator::objects()
        .where_(crate::tenancy::Operator::username.eq(username.clone()))
        .fetch(&registry)
        .await?;
    let op = existing.into_iter().next().ok_or_else(|| {
        TenancyError::Validation(format!(
            "reset-operator-password: no operator named `{username}`"
        ))
    })?;
    if !crate::auth::passwords::store_password_change(
        &registry,
        <crate::tenancy::Operator as crate::core::Model>::SCHEMA,
        &op.id,
        &op.password_hash,
        &hash,
    )
    .await?
    {
        return Err(TenancyError::Validation(format!(
            "reset-operator-password: `{username}`'s password changed meanwhile; try again"
        )));
    }
    writeln!(w, "password reset for operator `{username}`")?;
    if generated {
        manage_interactive::print_secret_once(w, "generated password", &plain)?;
    }
    Ok(())
}

// ---------- change-password (v0.28.2, #77) ----------

/// `change-password <slug> <username>` rotates a tenant user's
/// password by first verifying the current password. Use this when
/// the user remembers their current password — it's the symmetric
/// CLI counterpart to the self-serve change-password UI. Operators
/// recovering a locked-out user should use `reset-password` instead.
///
/// Off the command line, both passwords come from stdin, the env, or
/// an echo-suppressed TTY prompt.
pub(super) async fn change_password_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    const USAGE: &str =
        "change-password <slug> <username> [--current <s> | --current-stdin] [--password <s> | --password-stdin | --generate] [--skip-validation]";
    let parsed = parse(
        args,
        &Spec {
            verb: "change-password",
            usage: USAGE,
            switches: &CHANGE_PASSWORD_SWITCHES,
            valued: &["--current", "--password"],
            max_positionals: 2,
        },
    )?;
    let slug = parsed.required(0, USAGE)?;
    let username = parsed.required(1, USAGE)?;
    let cur_plain = current_password("change-password", &parsed)?;
    let (new_plain, generated) = new_password("change-password", &parsed, "New password: ")?;

    let pool = scoped_tenant_pool(pools, registry_url, &slug).await?;
    // v0.38 — read the existing user row via the tri-dialect ORM.
    use crate::sql::FetcherPool as _;
    let users: Vec<crate::auth::User> = crate::auth::User::objects()
        .where_(crate::auth::User::username.eq(username.clone()))
        .fetch(&pool)
        .await?;
    let Some(user) = users.into_iter().next() else {
        return Err(TenancyError::Validation(format!(
            "change-password: no user `{username}` in tenant `{slug}`"
        )));
    };
    if !crate::tenancy::password::verify_async(&cur_plain, &user.password_hash).await? {
        return Err(TenancyError::Validation(
            "change-password: current password did not match".into(),
        ));
    }
    let hash = crate::tenancy::password::hash_async(&new_plain).await?;
    if !crate::auth::passwords::store_password_change(
        &pool,
        <crate::auth::User as crate::core::Model>::SCHEMA,
        &user.id,
        &user.password_hash,
        &hash,
    )
    .await?
    {
        return Err(TenancyError::Validation(format!(
            "change-password: `{username}`'s password changed meanwhile; try again"
        )));
    }
    writeln!(
        w,
        "password changed for user `{username}` in tenant `{slug}`"
    )?;
    if generated {
        manage_interactive::print_secret_once(w, "generated password", &new_plain)?;
    }
    Ok(())
}

// ---------- change-operator-password (v0.28.2, #77) ----------

/// `change-operator-password <username>` rotates an operator's
/// password by first verifying the current password. Symmetric
/// counterpart to `reset-operator-password` for the case where the
/// operator still remembers their current credentials.
pub(super) async fn change_operator_password_cmd<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    const USAGE: &str =
        "change-operator-password <username> [--current <s> | --current-stdin] [--password <s> | --password-stdin | --generate] [--skip-validation]";
    let parsed = parse(
        args,
        &Spec {
            verb: "change-operator-password",
            usage: USAGE,
            switches: &CHANGE_PASSWORD_SWITCHES,
            valued: &["--current", "--password"],
            max_positionals: 1,
        },
    )?;
    let username = parsed.required(0, USAGE)?;
    let cur_plain = current_password("change-operator-password", &parsed)?;
    let (new_plain, generated) =
        new_password("change-operator-password", &parsed, "New password: ")?;

    // ORM lookup + save path so the change-password verb works on any
    // backend the registry runs on.
    let registry = pools.registry_pool();
    let existing: Vec<crate::tenancy::Operator> = crate::tenancy::Operator::objects()
        .where_(crate::tenancy::Operator::username.eq(username.clone()))
        .fetch(&registry)
        .await?;
    let op = existing.into_iter().next().ok_or_else(|| {
        TenancyError::Validation(format!(
            "change-operator-password: no operator named `{username}`"
        ))
    })?;
    if !crate::tenancy::password::verify_async(&cur_plain, &op.password_hash).await? {
        return Err(TenancyError::Validation(
            "change-operator-password: current password did not match".into(),
        ));
    }
    let hash = crate::tenancy::password::hash_async(&new_plain).await?;
    if !crate::auth::passwords::store_password_change(
        &registry,
        <crate::tenancy::Operator as crate::core::Model>::SCHEMA,
        &op.id,
        &op.password_hash,
        &hash,
    )
    .await?
    {
        return Err(TenancyError::Validation(format!(
            "change-operator-password: `{username}`'s password changed meanwhile; try again"
        )));
    }
    writeln!(w, "password changed for operator `{username}`")?;
    if generated {
        manage_interactive::print_secret_once(w, "generated password", &new_plain)?;
    }
    Ok(())
}

/// Open a short-lived `PgPool` scoped to `slug`'s tenant — schema
/// mode pre-sets `search_path`; database mode reuses the cached
/// per-tenant pool. Shared by `set-superuser` / `reset-password`.
pub(super) async fn scoped_tenant_pool<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    slug: &str,
) -> Result<rustango::sql::Pool, TenancyError> {
    scoped_tenant(pools, registry_url, slug)
        .await
        .map(|(pool, _)| pool)
}

/// [`scoped_tenant_pool`] plus the org row it resolved.
pub(super) async fn scoped_tenant<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    slug: &str,
) -> Result<(rustango::sql::Pool, crate::core::tenant::Org), TenancyError> {
    let orgs: Vec<crate::core::tenant::Org> = crate::core::tenant::Org::objects()
        .where_(crate::core::tenant::Org::slug.eq(slug.to_owned()))
        .fetch(&pools.registry_pool())
        .await?;
    let org = orgs
        .into_iter()
        .next()
        .ok_or_else(|| TenancyError::Validation(format!("no tenant with slug `{slug}`")))?;
    use crate::core::tenant::StorageMode;
    let mode = org.storage_mode;
    match mode {
        StorageMode::Schema => {
            #[cfg(feature = "postgres")]
            {
                let pg = crate::tenancy::pools::connect_schema_scoped(
                    registry_url,
                    org.effective_schema(),
                    1,
                    crate::tenancy::pools::FallThrough::OpenPool,
                    pools.pool_config().database_pool_acquire_timeout,
                )
                .await?;
                Ok((rustango::sql::Pool::Postgres(pg), org))
            }
            #[cfg(not(feature = "postgres"))]
            {
                let _ = registry_url;
                Err(TenancyError::SchemaModeUnsupported {
                    slug: slug.to_owned(),
                })
            }
        }
        StorageMode::Database => {
            let pool = pools.database_pool_for_org(&org).await?;
            Ok((DB::into_pool((*pool).clone()), org))
        }
    }
}
