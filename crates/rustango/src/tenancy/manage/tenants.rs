//! Tenant-lifecycle verbs: `create-tenant`, `drop-tenant`,
//! `purge-tenant`, `list-tenants`. Plus their parsers + the
//! database-mode admin-DROP helper.

use super::super::{branding, decommission};
use super::{api, args};
use crate::core::TextEnum as _;
#[cfg(feature = "postgres")]
use crate::tenancy::logins::fleet::Status;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use crate::core::Column as _;

use crate::core::tenant::{BackendKind, Org, StorageMode};
use crate::sql::Pool;
use crate::tenancy::error::TenancyError;
use crate::tenancy::logins::{fleet, Discarded, Rotated};
use crate::tenancy::manage::args::{flag_error, number, parse, positional_or_ask, Spec};
use crate::tenancy::pools::TenantPools;
use crate::tenancy::provision::{self, DatabaseSource, ProvisionOutcome, TenantStorage};
use crate::tenancy::provision_store::ProvisioningRun;
use crate::tenancy::TenantDb;
use crate::tenancy::{manage_interactive, registry_audit, FirstAdminHandover, Handover};
use serde_json::Map;

// ---------- create-tenant ----------

/// The verb: turn `argv` into a [`ProvisionRequest`], run the engine,
/// print what happens.
///
/// Everything that is not about a command line lives in
/// [`crate::tenancy::provision`] — so an HTTP handler, a webhook or a
/// job can stand up a tenant without faking an `argv` and handing it a
/// `Vec<u8>` to write into.
pub(super) async fn create_tenant<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry_url: &str,
    dir: &Path,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let registry = BackendKind::of(&pools.registry_pool());
    let (request, resume) = parse_create_tenant_args(args, registry)?;
    // A name alone: make the slug, and pick the default server.
    let request = provision::complete_request(&pools.registry_pool(), &request).await?;
    // Before anything is made: a missing prod key must not strand an admin.
    let handover = match &request.first_admin {
        Some(_) => Some(cli_handover(w)?),
        None => None,
    };

    // Steps print as they happen rather than from the outcome, because
    // "created tenant …" has always appeared *before* the migrations,
    // and the summary after them.
    let progress = CreateTenantProgress {
        out: Mutex::new(w),
        slug: Mutex::new(request.slug.clone()),
        mode: request.mode(),
        database: Mutex::new(None),
    };
    // Recorded, like the console's provisioning, so the run history and
    // `list-runs` cover shell-created tenants and a CLI provision that
    // dies halfway leaves a trace. Recording is
    // best-effort inside `provision_tenant_recorded`: bookkeeping must not
    // be what fails a tenant creation.
    let made = provision::provision_tenant_recorded_or_resume(
        pools,
        registry_url,
        dir,
        &request,
        Some(&progress),
        Some("cli"),
        resume,
    )
    .await;
    let recorded = audit_create(&pools.registry_pool(), &request.slug, resume, &made).await;
    let (_run, mut outcome) = match made {
        Ok(made) => made,
        Err(e) => {
            // The create's own error is the one to show.
            if let Err(lost) = &recorded {
                tracing::error!(target: "rustango::tenancy::audit", slug = %request.slug, error = %lost, "a failed create was NOT written to the audit log");
            }
            return Err(e);
        }
    };

    let w = progress.into_inner();
    if let Some(handover) = &handover {
        let handed = handover
            .hand_over_outcome(&pools.registry_pool(), &mut outcome, None)
            .await;
        if let Some(admin) = &outcome.first_admin {
            match (&handed, &admin.handover) {
                (Ok(()), Some(link)) => {
                    print_handover(w, &admin.username, link, &handover.valid_for())?
                }
                // The tenant is made; only the link is lost.
                _ => writeln!(
                    w,
                    "  could not issue the set-password link; run `set-password-link {} {}`",
                    outcome.slug, admin.username
                )?,
            }
        }
    }
    // After the link: it is shown only once.
    recorded?;
    match &outcome.migrations {
        // The observer already printed the `--no-migrate` line; the
        // verb has never followed it with a summary.
        provision::MigrationsOutcome::Skipped => {}
        // A script must see the failure; the tenant stays inactive.
        provision::MigrationsOutcome::Failed(err) => {
            writeln!(w, "  migration failed: {err}")?;
            return Err(TenancyError::Validation(format!(
                "tenant `{0}` was left inactive because its migrations failed; \
                 fix them, then rerun `create-tenant {0} …` with the same flags and `--resume`",
                outcome.slug
            )));
        }
        provision::MigrationsOutcome::Applied(applied) => {
            writeln!(w, "  applied {} migration(s)", applied.len())?;
            for m in applied {
                writeln!(w, "    + {}", m.name)?;
            }
        }
        provision::MigrationsOutcome::NotMatched => {
            writeln!(w, "  no migrations matched this tenant")?;
        }
    }
    Ok(())
}

/// The row of a `create-tenant`. A failed one has a row too: the org may be
/// there all the same.
async fn audit_create(
    registry: &Pool,
    slug: &str,
    resume: bool,
    made: &Result<(ProvisioningRun, ProvisionOutcome), TenancyError>,
) -> Result<(), TenancyError> {
    let verb = match (resume, made.is_ok()) {
        (false, true) => "create",
        (false, false) => "create_failed",
        (true, true) => "resume",
        (true, false) => "resume_failed",
    };
    let (slug, run) = match made {
        // The run may have gone on under another slug than the one asked for.
        Ok((run, done)) => (done.slug.as_str(), run.id.get().copied()),
        Err(_) => (slug, None),
    };
    let detail = run.map_or_else(Map::new, |id| registry_audit::entry("run_id", id));
    registry_audit::tenant_cli(registry, slug, verb, detail).await
}

/// Renders the engine's step events as the lines `create-tenant` has
/// always printed.
///
/// The `Mutex` bridges an observer's `&self` to the verb's `&mut W`; it
/// is uncontended, since the engine emits from one task. See
/// `CliProgress` in `manage::migrations` for the same reasoning about
/// why writing here does not violate the must-not-block contract.
struct CreateTenantProgress<'w, W> {
    out: Mutex<&'w mut W>,
    slug: Mutex<String>,
    mode: StorageMode,
    /// The new database's name, once the run picks it.
    database: Mutex<Option<String>>,
}

impl<'w, W: Write + Send> CreateTenantProgress<'w, W> {
    fn into_inner(self) -> &'w mut W {
        self.out.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

impl<W: Write + Send> provision::ProvisionObserver for CreateTenantProgress<'_, W> {
    fn on_event(&self, event: provision::ProvisionEvent) {
        use provision::{ProvisionEvent as E, ProvisionStep as S, StepStatus};

        let slug = self.slug.lock().map(|s| s.clone()).unwrap_or_default();
        let Ok(mut out) = self.out.lock() else {
            return;
        };
        // Progress is cosmetic; a broken pipe must not fail the verb.
        let _ = match event {
            E::DatabaseNamed { name } => {
                if let Ok(mut d) = self.database.lock() {
                    *d = Some(name);
                }
                Ok(())
            }
            E::SlugChanged { slug: next } => {
                let done = writeln!(out, "slug `{slug}` was just taken; using `{next}`");
                if let Ok(mut s) = self.slug.lock() {
                    *s = next;
                }
                done
            }
            E::Registered { org_id } => writeln!(
                out,
                "created tenant `{}` (id {org_id}, mode {})",
                slug, self.mode
            ),
            E::Step {
                step: S::Migrate,
                status: StepStatus::Started,
            } => writeln!(out, "  applying tenant migrations…"),
            E::Step {
                step: S::Migrate,
                status: StepStatus::Skipped(_),
            } => writeln!(out, "  --no-migrate: skipping tenant migrations"),
            E::Step {
                step: S::CreateDatabase,
                status: StepStatus::Ok,
            } => {
                let name = self
                    .database
                    .lock()
                    .ok()
                    .and_then(|d| d.clone())
                    .unwrap_or(slug);
                writeln!(out, "created database `{name}`")
            }
            E::App {
                step,
                status: StepStatus::Ok,
            } => writeln!(out, "  setup: {} done", step.trim_start_matches("app:")),
            E::App {
                step,
                status: StepStatus::Failed(why),
            } => writeln!(
                out,
                "  setup: {} failed: {why}",
                step.trim_start_matches("app:")
            ),
            E::Step {
                step: S::CreateLogin,
                status: StepStatus::Ok,
            } => writeln!(out, "  created its own login"),
            E::Step {
                step: S::Grant,
                status: StepStatus::Ok,
            } => writeln!(out, "  granted the login that database only"),
            E::Step {
                step: S::CreateAdmin,
                status: StepStatus::Ok,
            } => writeln!(out, "  created the first admin (superuser)"),
            E::Step {
                step: S::Rollback,
                status: StepStatus::Ok,
            } => writeln!(out, "rolled back: dropped the new database and login"),
            E::Step {
                step: S::Rollback,
                status: StepStatus::Failed(why),
            } => writeln!(out, "rollback failed: {why}"),
            // A rights refusal is several lines; the caller's error is one.
            E::Step {
                step: S::CheckConnection,
                status: StepStatus::Failed(why),
            } => writeln!(
                out,
                "{}",
                why.strip_prefix("tenancy validation: ").unwrap_or(&why)
            ),
            // Validation and storage failures come back as `Err` from
            // the engine and are rendered by the caller; the remaining
            // steps are detail the CLI has never printed.
            _ => Ok(()),
        };
        let _ = out.flush();
    }
}

/// The CLI signs links with the server's tenant session key.
fn cli_handover<W: Write>(w: &mut W) -> Result<FirstAdminHandover, TenancyError> {
    use crate::tenancy::session::{existing_tenant_secret, DevKeyFile, KeySource};
    let (secret, source) = existing_tenant_secret(DevKeyFile::LoadOrCreate)?;
    if source == KeySource::DevFile {
        writeln!(
            w,
            "  note: links are signed with the dev key file; they work only on a server using the same file"
        )?;
    }
    Ok(FirstAdminHandover::new(&secret))
}

/// Print the link once. It is never logged or stored.
fn print_handover<W: Write>(
    w: &mut W,
    username: &str,
    handed: &Handover,
    valid_for: &str,
) -> Result<(), TenancyError> {
    if let Handover::Mailed { to } = handed {
        writeln!(w, "  set-password link for `{username}` mailed to {to}")?;
    } else if let Some(link) = handed.link() {
        writeln!(
            w,
            "  set-password link for `{username}` (works once, expires in {valid_for}):"
        )?;
        writeln!(w, "  {}", link.expose())?;
        writeln!(w, "  give it to the admin; it won't be shown again")?;
    } else if matches!(handed, Handover::ByApp) {
        writeln!(
            w,
            "  the app set up `{username}` and sends its own invitation"
        )?;
    }
    Ok(())
}

// ---------- set-password-link ----------

/// `set-password-link <slug> <username>`: a fresh single-use link, for an
/// expired one or a mail that never arrived.
pub(super) async fn set_password_link<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    const USAGE: &str = "set-password-link <slug> <username>";
    let parsed = args::parse(
        args,
        &Spec {
            verb: "set-password-link",
            usage: USAGE,
            switches: &[],
            valued: &[],
            max_positionals: 2,
        },
    )?;
    let slug = parsed.required(0, USAGE)?;
    let username = parsed.required(1, USAGE)?;
    let org = api::find_org(pools, &slug)
        .await?
        .ok_or_else(|| TenancyError::Validation(format!("no tenant with slug `{slug}`")))?;
    let handover = cli_handover(w)?;
    let handed =
        crate::tenancy::first_admin::hand_over_user(pools, &org, &username, &handover).await?;
    print_handover(w, &username, &handed, &handover.valid_for())
}

// ---------- test-tenant-connection ----------

/// Reach a candidate tenant database and report what is wrong with it,
/// without writing anything to the registry.
///
/// Takes no pools: the point is to answer "can I use this URL?" before
/// there is a tenant, so it is deliberately independent of the registry
/// the rest of the CLI is holding.
pub(super) async fn test_tenant_connection<W: Write + Send>(
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    const HELP: &str =
        "test-tenant-connection <database-url> [--no-write-probe] [--timeout <secs>]";
    let parsed = parse(
        args,
        &Spec {
            verb: "test-tenant-connection",
            usage: HELP,
            switches: &["--no-write-probe"],
            valued: &["--timeout"],
            max_positionals: 1,
        },
    )?;
    let mut opts = crate::tenancy::preflight::Preflight::default();
    if parsed.has("--no-write-probe") {
        opts.probe_writes = false;
    }
    if let Some(secs) = number(&parsed, "--timeout")? {
        opts.timeout = std::time::Duration::from_secs(secs);
    }
    // Hidden: the URL may hold a password.
    let url = match parsed.positional(0) {
        Some(url) => url.clone(),
        None => manage_interactive::ask_password("Database URL (not shown): ")
            .map_err(TenancyError::Io)?
            .ok_or_else(|| {
                args::usage_error(
                    "test-tenant-connection requires a database URL positional argument".into(),
                )
            })?,
    };

    match crate::tenancy::preflight::check(&url, &opts).await {
        Ok(ok) => {
            writeln!(w, "ok: reached {}", ok.endpoint)?;
            if ok.writes_verified {
                writeln!(w, "  this role can create tables — migrations will run")?;
            } else {
                writeln!(
                    w,
                    "  --no-write-probe: did NOT check whether this role can create tables"
                )?;
            }
            Ok(())
        }
        // A `Validation` error rather than a driver one: nothing is
        // broken in rustango, the URL the operator supplied is wrong,
        // and the diagnosis already says what to change.
        Err(d) => Err(TenancyError::Validation(d.to_string())),
    }
}

/// `argv` → [`ProvisionRequest`]. The only place that knows
/// `--no-migrate` exists: a negative flag is right for a command line
/// and wrong for a struct field, so it is inverted on the way in.
/// The `bool` is `--resume`. `registry` is the backend a tenant gets when
/// `--backend` is absent: one without schemas defaults to database mode.
fn parse_create_tenant_args(
    args: &[String],
    registry: BackendKind,
) -> Result<(provision::ProvisionRequest, bool), TenancyError> {
    const HELP: &str = "create-tenant <slug | \"Display Name\"> [--slug <s>] \
        [--mode schema|database] \
        [--backend postgres|mysql|sqlite] [--display-name <s>] \
        [--database-url <url> | --server <name>] [--schema-name <s>] [--host-pattern <s>] \
        [--port <n>] [--path-prefix <s>] [--no-migrate] \
        [--admin-email <e> [--admin-username <u>]] [--resume]\n  \
        A name that is not a slug becomes the display name, and the slug is \
        made from it. With no storage flag a name goes to the default saved \
        server, or to a schema when no server is saved. A slug goes to a schema, \
        and on a backend without schemas to the default saved server.";
    let parsed = parse(
        args,
        &Spec {
            verb: "create-tenant",
            usage: HELP,
            switches: &["--no-migrate", "--resume"],
            valued: &[
                "--mode",
                "--backend",
                "--display-name",
                "--slug",
                "--database-url",
                "--server",
                "--schema-name",
                "--host-pattern",
                "--port",
                "--path-prefix",
                "--admin-email",
                "--admin-username",
            ],
            max_positionals: 1,
        },
    )?;
    let given = |flag| Ok::<_, TenancyError>(parsed.value(flag)?.map(str::to_owned));
    let first = positional_or_ask(
        parsed.positional(0),
        "Tenant name: ",
        "create-tenant requires a name or a slug positional argument",
    )?;
    // A legal slug stays a slug; anything else is a name to make one from.
    let (slug, name) = if provision::is_legal_slug(&first) {
        (first, None)
    } else {
        (String::new(), Some(first))
    };
    let by_name = name.is_some();
    let mut out = provision::ProvisionRequest::new(slug, TenantStorage::Schema(None));
    out.display_name = given("--display-name")?.or(name);
    if let Some(slug) = given("--slug")? {
        out.slug = slug;
    }
    let mode = parsed
        .value("--mode")?
        .map(|v| StorageMode::from_db(v).map_err(|e| flag_error("--mode", &e)))
        .transpose()?;
    out.backend = parsed
        .value("--backend")?
        .map(|v| BackendKind::from_db(v).map_err(|e| flag_error("--backend", &e)))
        .transpose()?;
    out.host_pattern = given("--host-pattern")?;
    out.path_prefix = given("--path-prefix")?;
    out.port = number(&parsed, "--port")?;
    out.run_migrations = !parsed.has("--no-migrate");
    let database_url = given("--database-url")?;
    let server = given("--server")?;
    let schema_name = given("--schema-name")?;
    let admin_email = given("--admin-email")?;
    let admin_username = given("--admin-username")?;
    let resume = parsed.has("--resume");
    // A database flag alone means database mode; so does a backend without
    // schemas, and a tenant given by name, which goes to the default server.
    let schemaless = out
        .backend
        .unwrap_or(registry)
        .validate_storage_mode(StorageMode::Schema)
        .is_err();
    let defaulted = mode.is_none();
    let mode = mode.unwrap_or(
        if database_url.is_some()
            || server.is_some()
            || schemaless
            || (by_name && schema_name.is_none())
        {
            StorageMode::Database
        } else {
            StorageMode::Schema
        },
    );
    let bad = |m: &str| Err(args::usage_error(format!("create-tenant: {m}")));
    out.first_admin = match (admin_email, admin_username) {
        (Some(email), username) => Some(
            crate::tenancy::FirstAdmin::new(&email, username.as_deref())
                .map_err(|m| args::usage_error(format!("create-tenant: {m}")))?,
        ),
        (None, Some(_)) => return bad("--admin-username needs --admin-email"),
        (None, None) => None,
    };
    if mode == StorageMode::Database && schema_name.is_some() {
        return bad(
            "--schema-name needs --mode schema; a database-mode tenant uses its own database",
        );
    }
    out.storage = match (mode, database_url, server) {
        (StorageMode::Schema, None, None) => TenantStorage::Schema(schema_name),
        (StorageMode::Schema, _, _) => {
            return bad("--database-url and --server need --mode database")
        }
        (StorageMode::Database, Some(_), Some(_)) => {
            return bad("give --database-url or --server, not both")
        }
        (StorageMode::Database, Some(url), None) => {
            TenantStorage::Database(DatabaseSource::Url(url))
        }
        (StorageMode::Database, None, Some(name)) => {
            TenantStorage::Database(DatabaseSource::Server(name))
        }
        // Nothing named: the default saved server, which the run picks. With
        // none saved it falls back to a schema, or says so without schemas.
        (StorageMode::Database, None, None) if defaulted => {
            TenantStorage::Database(DatabaseSource::Server(String::new()))
        }
        (StorageMode::Database, None, None) => {
            return bad("database mode needs --database-url <url> or --server <name>")
        }
    };
    // Guard the unsupported pairs early so a clear error
    // surfaces instead of a generic schema-mode failure deep in the
    // pool layer.
    if let Some(backend) = out.backend {
        backend
            .validate_storage_mode(mode)
            .map_err(|msg| args::usage_error(msg.to_owned()))?;
    }
    if resume && out.slug.is_empty() {
        return bad("--resume needs the tenant's slug");
    }
    Ok((out, resume))
}

// ---------- drop-tenant ----------

const DROP_HELP: &str = "drop-tenant <slug> [--confirm <slug>]\n  \
     Soft-delete: sets active=false. Data is preserved.\n  \
     `--confirm` must repeat the slug verbatim — interactive\n  \
     terminals can omit it and answer the prompt instead.";

pub(super) async fn drop_tenant<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
) -> Result<(), TenancyError> {
    let parsed = parse(
        args,
        &Spec {
            verb: "drop-tenant",
            usage: DROP_HELP,
            switches: &[],
            valued: &["--confirm"],
            max_positionals: 1,
        },
    )?;
    let confirm = parsed.value("--confirm")?.map(str::to_owned);
    let slug = positional_or_ask(
        parsed.positional(0),
        "Tenant slug to drop: ",
        "drop-tenant requires a slug positional argument",
    )?;
    let confirm = match confirm {
        Some(c) => c,
        None => {
            // Interactive confirmation — make the user retype the
            // slug to prove they meant THIS tenant.
            let prompt = format!("Type `{slug}` to confirm soft-delete: ");
            manage_interactive::ask(&prompt)
                .map_err(TenancyError::Io)?
                .ok_or_else(|| {
                    args::usage_error(format!(
                        "drop-tenant requires `--confirm {slug}` (repeat the slug verbatim)"
                    ))
                })?
        }
    };
    if confirm != slug {
        return Err(TenancyError::Validation(format!(
            "drop-tenant: confirmation `{confirm}` does not match slug `{slug}` — aborted"
        )));
    }

    // The steps live in `tenancy::decommission` so the console runs
    // exactly these; this verb keeps what is a CLI's job — argv, the
    // confirmation prompt, and rendering.
    let report =
        decommission::decommission(pools, &slug, super::super::decommission::Action::Deactivate)
            .await
            .map_err(|e| TenancyError::Validation(format!("drop-tenant: {e}")))?;
    let registry = pools.registry_pool();
    registry_audit::tenant_cli(&registry, &slug, "tenant_deactivate", Map::new()).await?;
    if report.no_change {
        writeln!(w, "tenant `{slug}` already inactive — no change")?;
        return Ok(());
    }
    writeln!(
        w,
        "soft-deleted tenant `{slug}` (active=false). Data preserved."
    )?;
    writeln!(
        w,
        "  to hard-delete (drop schema or DB), use `purge-tenant`."
    )?;
    Ok(())
}

// ---------- purge-tenant ----------

const PURGE_HELP: &str = "purge-tenant <slug> [--confirm <slug>] [--purge-database]\n  \
     HARD-DELETE. There is no undo and no backup is made: take one first.\n  \
     It deletes the tenant's schema or database, also a database you made\n  \
     yourself and only gave the URL of, its sibling databases or schemas,\n  \
     its media files, and its Org row.\n  \
     Database-mode: refuses unless `--purge-database` is also passed.\n  \
     To keep the data use `drop-tenant`: it only switches the tenant off.\n  \
     `--confirm` must repeat the slug verbatim — interactive\n  \
     terminals can omit it and answer the prompt instead.";

pub(super) async fn purge_tenant<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    w: &mut W,
    brand_storage: Option<crate::storage::BoxedStorage>,
) -> Result<(), TenancyError> {
    let parsed = parse(
        args,
        &Spec {
            verb: "purge-tenant",
            usage: PURGE_HELP,
            switches: &["--purge-database"],
            valued: &["--confirm"],
            max_positionals: 1,
        },
    )?;
    let confirm = parsed.value("--confirm")?.map(str::to_owned);
    let purge_database = parsed.has("--purge-database");
    let slug = positional_or_ask(
        parsed.positional(0),
        "Tenant slug to PURGE: ",
        "purge-tenant requires a slug positional argument",
    )?;
    let confirm = match confirm {
        Some(c) => c,
        None => {
            // Interactive confirmation — make the operator retype the
            // slug to prove they meant THIS tenant. Mirrors drop-tenant
            // but the consequence is hard-delete, so the message is louder.
            let prompt = format!("HARD-DELETE: type `{slug}` to confirm permanent deletion: ");
            manage_interactive::ask(&prompt)
                .map_err(TenancyError::Io)?
                .ok_or_else(|| {
                    args::usage_error(format!(
                        "purge-tenant requires `--confirm {slug}` (repeat the slug verbatim)"
                    ))
                })?
        }
    };
    if confirm != slug {
        return Err(TenancyError::Validation(format!(
            "purge-tenant: confirmation `{confirm}` does not match slug `{slug}` — aborted"
        )));
    }

    // Everything destructive lives in `tenancy::decommission` so the
    // console runs exactly these steps. This verb keeps argv, the
    // confirmation prompt, and rendering.
    //
    // The flag check is here rather than there because `--purge-database`
    // is this CLI's vocabulary; the engine enforces the same rule in its
    // own words for every other caller.
    let Some(org) = api::find_org(pools, &slug).await? else {
        return Err(TenancyError::Validation(format!(
            "purge-tenant: no tenant with slug `{slug}`"
        )));
    };
    let mode = org.storage_mode;
    if mode == StorageMode::Database && !purge_database {
        return Err(TenancyError::Validation(format!(
            "tenant `{slug}` is database-mode — `DROP DATABASE` is unrecoverable. \
             Pass `--purge-database` to confirm you want the DB dropped, or use \
             `drop-tenant` for soft-delete."
        )));
    }

    // Before the outcome: a purge that stops half-way has destroyed something too.
    let registry = pools.registry_pool();
    registry_audit::tenant_cli(&registry, &slug, "tenant_purge", Map::new()).await?;
    let progress = OperationProgress::new(w);
    let purged =
        decommission::purge_recorded(pools, &slug, purge_database, Some(&progress), Some("cli"))
            .await;
    let w = progress.into_inner();
    let (_run, report) = purged.map_err(|e| match e {
        // Kept as they are, so a caller can tell "try again" from a refusal.
        e @ (TenancyError::InUse { .. } | TenancyError::PurgeStopped { .. }) => e,
        e => TenancyError::Validation(format!("purge-tenant: {e}")),
    })?;

    if let Some(schema) = &report.schema_dropped {
        writeln!(w, "purged tenant `{slug}` (dropped schema `{schema}`)")?;
    }
    if report.database_dropped.is_some() {
        writeln!(w, "purged tenant `{slug}` (dropped dedicated database)")?;
    }
    if report.media_deleted > 0 {
        writeln!(w, "  deleted {} media objects", report.media_deleted)?;
    }
    for note in &report.notes {
        writeln!(w, "  {note}")?;
    }
    for (disk, key) in &report.media_left {
        writeln!(w, "  media left in storage: disk `{disk}`, key `{key}`")?;
    }
    for (disk, key) in &report.media_pending {
        writeln!(w, "  upload may still arrive: disk `{disk}`, key `{key}`")?;
    }
    if report.row_deleted {
        writeln!(w, "  removed Org row")?;
    }
    // `Cli::brand_storage` when the app set one, else the local default.
    let custom = brand_storage.is_some();
    let brand = brand_storage.unwrap_or_else(branding::default_brand_storage);
    match branding::delete_brand_assets(&slug, &brand).await {
        Ok(()) if custom => writeln!(
            w,
            "  removed brand files under `{slug}/` in the brand store"
        )?,
        Ok(()) => writeln!(
            w,
            "  removed brand files under `{}`",
            branding::brand_storage_root().display()
        )?,
        Err(e) => writeln!(w, "  brand files left in place: {e}")?,
    }
    Ok(())
}

/// Prints each step of a purge or rotation as it ends, as the console's
/// run page shows it. Never prints a password: events carry none.
struct OperationProgress<'w, W> {
    out: Mutex<&'w mut W>,
}

impl<'w, W: Write + Send> OperationProgress<'w, W> {
    fn new(out: &'w mut W) -> Self {
        Self {
            out: Mutex::new(out),
        }
    }

    fn into_inner(self) -> &'w mut W {
        self.out.into_inner().unwrap_or_else(|e| e.into_inner())
    }
}

impl<W: Write + Send> crate::tenancy::operation::OperationObserver for OperationProgress<'_, W> {
    fn on_event(&self, event: crate::tenancy::operation::OperationEvent) {
        use provision::StepStatus;
        let Ok(mut out) = self.out.lock() else {
            return;
        };
        let step = event.step.as_str();
        // Progress is cosmetic; a broken pipe must not fail the verb.
        let _ = match &event.status {
            StepStatus::Started => Ok(()),
            StepStatus::Ok => writeln!(out, "  {step} ... ok"),
            StepStatus::Skipped(why) => writeln!(out, "  {step} ... skipped ({why})"),
            StepStatus::Failed(why) => writeln!(out, "  {step} ... failed: {why}"),
        };
        let _ = out.flush();
    }
}

// ---------- list-tenants ----------

pub(super) async fn list_tenants<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    w: &mut W,
) -> Result<(), TenancyError> {
    let (orgs, bad) = Org::fetch_reporting(Org::objects(), &pools.registry_pool()).await?;
    for row in &bad {
        writeln!(w, "unreadable: {row}")?;
    }
    if orgs.is_empty() {
        writeln!(w, "(no tenants)")?;
        return Ok(());
    }
    writeln!(
        w,
        "{:<24} {:<10} {:<32} {:<8} created_at",
        "slug", "mode", "host_pattern", "active"
    )?;
    writeln!(w, "{}", "-".repeat(80))?;
    for o in &orgs {
        writeln!(
            w,
            "{:<24} {:<10} {:<32} {:<8} {}",
            truncate(&o.slug, 24),
            o.storage_mode,
            o.host_pattern.as_deref().unwrap_or("-"),
            o.active,
            o.created_at.format("%Y-%m-%d %H:%M:%SZ"),
        )?;
    }
    Ok(())
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_owned()
    } else {
        format!("{}…", &s[..n.saturating_sub(1)])
    }
}

// ---------- ensure-tenant-roles ----------

const ENSURE_ROLES_USAGE: &str = "ensure-tenant-roles [--tenant <slug>] \
    [--check | --adopt | --rotate | --rotate-generation | --discard-old]";

/// What one `ensure-tenant-roles` run does to each tenant's login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RolesAction {
    /// Create or bring each own login to its plan.
    Ensure,
    /// Read-only; fails while a tenant is not isolated.
    Check,
    /// Move one tenant to its own derived login.
    Adopt,
    /// Every own login onto the current secret's password.
    Rotate,
    /// One tenant's `login_generation` raised.
    RotateGeneration,
    /// Forget the passwords `--rotate` kept (MySQL).
    DiscardOld,
}

fn parse_roles_args(args: &[String]) -> Result<(RolesAction, Option<String>), TenancyError> {
    const ACTIONS: [(&str, RolesAction); 5] = [
        ("--check", RolesAction::Check),
        ("--adopt", RolesAction::Adopt),
        ("--rotate", RolesAction::Rotate),
        ("--rotate-generation", RolesAction::RotateGeneration),
        ("--discard-old", RolesAction::DiscardOld),
    ];
    let parsed = args::parse(
        args,
        &Spec {
            verb: "ensure-tenant-roles",
            usage: ENSURE_ROLES_USAGE,
            switches: &[
                "--check",
                "--adopt",
                "--rotate",
                "--rotate-generation",
                "--discard-old",
            ],
            valued: &["--tenant"],
            max_positionals: 0,
        },
    )?;
    let picked: Vec<RolesAction> = ACTIONS
        .iter()
        .filter(|(flag, _)| parsed.has(flag))
        .map(|(_, a)| *a)
        .collect();
    let action = match picked.as_slice() {
        [] => RolesAction::Ensure,
        [one] => *one,
        _ => {
            return Err(args::usage_error(format!(
                "pick one action: {ENSURE_ROLES_USAGE}"
            )))
        }
    };
    let tenant = parsed.value("--tenant")?.map(str::to_owned);
    if tenant.is_none() && matches!(action, RolesAction::Adopt | RolesAction::RotateGeneration) {
        return Err(args::usage_error(
            "--adopt and --rotate-generation change one tenant: add --tenant <slug>".into(),
        ));
    }
    Ok((action, tenant))
}

/// `ensure-tenant-roles`: each tenant's own login, on every backend. Schema
/// tenants get their role; database tenants on a derived login get it
/// ensured through their saved server; shared logins are listed, never changed.
pub(crate) async fn ensure_tenant_roles<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    args: &[String],
    writer: &mut W,
) -> Result<(), TenancyError> {
    let (action, tenant) = parse_roles_args(args)?;
    let mut wanted = Org::objects();
    if let Some(slug) = &tenant {
        wanted = wanted.where_(Org::slug.eq(slug.clone()));
    }
    let (orgs, bad) = Org::fetch_reporting(wanted, &pools.registry_pool()).await?;
    for row in &bad {
        writeln!(writer, "  unreadable: {row}")?;
    }
    if let Some(slug) = &tenant {
        if orgs.is_empty() && bad.is_empty() {
            return Err(TenancyError::Validation(format!(
                "no tenant with slug `{slug}`"
            )));
        }
    }
    let schema: Vec<&Org> = orgs
        .iter()
        .filter(|o| o.storage_mode == StorageMode::Schema)
        .collect();
    let mut sweep = RolesSweep {
        named: tenant.is_some(),
        not_isolated: bad.iter().map(|b| b.slug.clone()).collect(),
        failed: Vec::new(),
    };
    if !schema.is_empty() {
        schema_roles(pools, action, &schema, writer, &mut sweep).await?;
    }
    let database = orgs
        .iter()
        .filter(|o| o.storage_mode == StorageMode::Database);
    let mut count = 0;
    // One read of every tenant's scope, for the grants each takes back.
    let scopes = match action {
        RolesAction::Ensure | RolesAction::Adopt => Some(fleet::Scopes::read(pools).await?),
        _ => None,
    };
    for org in database {
        count += 1;
        let slug = &org.slug;
        let one = matches!(action, RolesAction::Adopt | RolesAction::RotateGeneration);
        if !one && org.database_url.is_none() && !pools.has_url_template() {
            writeln!(writer, "  {slug}: no database URL, skipped")?;
            continue;
        }
        let done = database_role(pools, action, org, scopes.as_ref(), writer).await;
        sweep.note(action, slug, done, writer)?;
    }
    writeln!(
        writer,
        "ensure-tenant-roles: {} schema tenant(s), {count} database tenant(s)",
        schema.len()
    )?;
    if action == RolesAction::Check && !sweep.not_isolated.is_empty() {
        return Err(TenancyError::Validation(format!(
            "ensure-tenant-roles --check: not isolated: {}",
            sweep.not_isolated.join(", ")
        )));
    }
    if !sweep.failed.is_empty() {
        return Err(TenancyError::Validation(format!(
            "ensure-tenant-roles: failed for: {}",
            sweep.failed.join(", ")
        )));
    }
    if !bad.is_empty() {
        return Err(TenancyError::Validation(format!(
            "ensure-tenant-roles: {} tenant value(s) cannot be read, so those tenants were skipped; fix them \
             with `repair-tenant` and run it again",
            bad.len()
        )));
    }
    Ok(())
}

/// What a run over many tenants found; one that fails never stops the rest.
struct RolesSweep {
    /// `--tenant` was given: its failure is the answer, returned as it came.
    named: bool,
    /// For `--check`.
    not_isolated: Vec<String>,
    failed: Vec<String>,
}

impl RolesSweep {
    /// Record how one tenant went: `Ok(false)` is a login that is not isolated.
    fn note<W: Write>(
        &mut self,
        action: RolesAction,
        slug: &str,
        done: Result<bool, TenancyError>,
        writer: &mut W,
    ) -> Result<(), TenancyError> {
        match done {
            Ok(true) => {}
            Ok(false) => self.not_isolated.push(slug.to_owned()),
            Err(e) if action == RolesAction::Check => {
                writeln!(writer, "  {slug}: not checked: {e}")?;
                self.not_isolated.push(slug.to_owned());
            }
            Err(e) if self.named => return Err(e),
            Err(e) => {
                writeln!(writer, "  {slug}: failed: {e}")?;
                self.failed.push(slug.to_owned());
            }
        }
        Ok(())
    }
}

/// `action` on one database tenant's login; `false` when it is not isolated.
async fn database_role<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    action: RolesAction,
    org: &Org,
    scopes: Option<&fleet::Scopes>,
    writer: &mut W,
) -> Result<bool, TenancyError> {
    let slug = &org.slug;
    match action {
        RolesAction::Ensure => {
            let scopes = scopes.expect("read for ensure");
            let status = fleet::ensure(pools, org, scopes).await?;
            writeln!(writer, "  {slug}: {status}")?;
        }
        RolesAction::Check => {
            let status = fleet::check(pools, org).await?;
            writeln!(writer, "  {slug}: {status}")?;
            return Ok(status.isolated());
        }
        RolesAction::Rotate => {
            if let Some(r) = fleet::rotate(pools, org).await? {
                writeln!(writer, "  {slug}: {}", rotated_text(r))?;
            }
        }
        RolesAction::DiscardOld => {
            if let Some(d) = fleet::discard_old(pools, org).await? {
                writeln!(writer, "  {slug}: {}", discarded_text(d))?;
            }
        }
        RolesAction::Adopt => {
            let progress = OperationProgress::new(writer);
            let scopes = scopes.expect("read for adopt");
            let moved = fleet::adopt(pools, org, scopes, Some(&progress)).await;
            let w = progress.into_inner();
            let moved = moved?;
            writeln!(w, "  {slug}: now logs in as its own login")?;
            for object in moved {
                writeln!(w, "    handed over: {object}")?;
            }
        }
        RolesAction::RotateGeneration => {
            let progress = OperationProgress::new(writer);
            let done = fleet::rotate_generation(pools, org, Some(&progress)).await;
            let w = progress.into_inner();
            done?;
            writeln!(w, "  {slug}: login_generation raised; new password set")?;
        }
    }
    Ok(true)
}

fn rotated_text(r: Rotated) -> &'static str {
    match r {
        Rotated::Retained => "new password set; the old one works until `--discard-old`",
        _ => "new password set; the old one stopped working",
    }
}

fn discarded_text(d: Discarded) -> &'static str {
    match d {
        Discarded::Done => "old password discarded",
        _ => "keeps one password only",
    }
}

/// The schema tenants' part: Postgres registries only, where schema mode lives.
#[cfg(feature = "postgres")]
async fn schema_roles<W: Write + Send, DB: TenantDb>(
    pools: &TenantPools<DB>,
    action: RolesAction,
    orgs: &[&Org],
    writer: &mut W,
    sweep: &mut RolesSweep,
) -> Result<(), TenancyError> {
    let Some(pg) = (pools as &dyn std::any::Any).downcast_ref::<TenantPools<sqlx::Postgres>>()
    else {
        return Ok(());
    };
    if !pg.pool_config().schema_tenant_roles {
        for org in orgs {
            writeln!(writer, "  {}: {}", org.slug, Status::Registry)?;
            sweep.not_isolated.push(org.slug.clone());
        }
        return Ok(());
    }
    // What a role holds on another tenant's schema is taken back.
    let schemas = if action == RolesAction::Ensure {
        crate::tenancy::pools::check_can_create_roles(pg.pg_registry("registry")?).await?;
        pg.schema_tenant_schemas().await?
    } else {
        Vec::new()
    };
    for org in orgs {
        let done = schema_role(pg, action, org, &schemas, writer).await;
        sweep.note(action, &org.slug, done, writer)?;
    }
    Ok(())
}

/// `action` on one schema tenant's role; `false` when it is not isolated.
#[cfg(feature = "postgres")]
async fn schema_role<W: Write + Send>(
    pg: &TenantPools<sqlx::Postgres>,
    action: RolesAction,
    org: &Org,
    schemas: &[String],
    writer: &mut W,
) -> Result<bool, TenancyError> {
    use crate::tenancy::logins::LoginAdmin;
    use crate::tenancy::logins::LoginError;
    use crate::tenancy::logins::LoginGeneration;
    use crate::tenancy::logins::ProbeAt;
    let (slug, schema) = (&org.slug, org.effective_schema());
    let role_of = |generation| pg.tenant_role(generation, schema);
    match action {
        RolesAction::Ensure => {
            let generation = LoginGeneration::of(org)?;
            if let Some(role) = pg
                .ensure_tenant_role_beside(generation, schema, schemas)
                .await?
            {
                writeln!(writer, "  {slug}: schema `{schema}` -> role `{role}`")?;
            }
            // Pools built as the registry login, or with an old password, reconnect.
            pg.invalidate(slug).await;
        }
        RolesAction::Check => {
            let status = match pg.check_tenant_role(org).await? {
                Some((login, r)) if r.isolated() => Status::Isolated { login },
                Some((login, report)) => Status::Drift { login, report },
                None => Status::Registry,
            };
            writeln!(writer, "  {slug}: {status}")?;
            return Ok(status.isolated());
        }
        RolesAction::Rotate => {
            if let Some(role) = role_of(LoginGeneration::of(org)?).await? {
                let admin = LoginAdmin::over(slug, &pg.registry_pool()).await?;
                let done = admin.rotate(&role).await;
                admin.close().await;
                writeln!(writer, "  {slug}: {}", rotated_text(done?))?;
            }
        }
        RolesAction::DiscardOld => {
            if let Some(role) = role_of(LoginGeneration::of(org)?).await? {
                fleet::refuse_previous(&role)?;
            }
        }
        RolesAction::RotateGeneration => {
            let generation = LoginGeneration::of(org)?;
            let next = generation.next(org)?;
            let (Some(role), Some(new)) = (role_of(generation).await?, role_of(next).await?) else {
                return Ok(true);
            };
            let registry = pg.registry_pool();
            let admin = LoginAdmin::over(slug, &registry).await?;
            let progress = OperationProgress::new(&mut *writer);
            let (roles, at) = ((&role, &new, next), ProbeAt::Beside(&registry));
            let done = fleet::bump(pg, org, &admin, roles, at, None, Some(&progress)).await;
            let w = progress.into_inner();
            admin.close().await;
            done?;
            writeln!(w, "  {slug}: login_generation raised")?;
        }
        RolesAction::Adopt => return Err(LoginError::AlreadyDerived { slug: slug.clone() }.into()),
    }
    Ok(true)
}

/// Without Postgres there is no schema mode.
#[cfg(not(feature = "postgres"))]
async fn schema_roles<W: Write + Send, DB: TenantDb>(
    _pools: &TenantPools<DB>,
    _action: RolesAction,
    _orgs: &[&Org],
    _writer: &mut W,
    _sweep: &mut RolesSweep,
) -> Result<(), TenancyError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    /// One action at a time; the ones that change one tenant name it.
    #[test]
    fn ensure_tenant_roles_takes_one_action() {
        assert_eq!(
            parse_roles_args(&args(&[])).unwrap(),
            (RolesAction::Ensure, None)
        );
        assert_eq!(
            parse_roles_args(&args(&["--check", "--tenant", "acme"])).unwrap(),
            (RolesAction::Check, Some("acme".into()))
        );
        assert_eq!(
            parse_roles_args(&args(&["--discard-old"])).unwrap().0,
            RolesAction::DiscardOld
        );
        for bad in [
            &["--check", "--rotate"][..],
            &["--adopt"],
            &["--rotate-generation"],
            &["--rotate-password"],
            &["acme"],
        ] {
            assert!(parse_roles_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    /// No `--mode` on a backend without schemas means database mode on
    /// the default saved server.
    #[test]
    fn create_tenant_defaults_to_database_mode_without_schemas() {
        let (req, _) = parse_create_tenant_args(&args(&["acme"]), BackendKind::Sqlite).unwrap();
        assert_eq!(req.mode(), StorageMode::Database);
        assert_eq!(req.server(), Some(""));
        let (req, _) = parse_create_tenant_args(&args(&["acme"]), BackendKind::Postgres).unwrap();
        assert_eq!(req.mode(), StorageMode::Schema);
        let (req, _) =
            parse_create_tenant_args(&args(&["acme", "--server", "files"]), BackendKind::Sqlite)
                .unwrap();
        assert_eq!(req.mode(), StorageMode::Database);
        // A MySQL tenant on a Postgres registry has no schemas either.
        let (req, _) = parse_create_tenant_args(
            &args(&["acme", "--backend", "mysql"]),
            BackendKind::Postgres,
        )
        .unwrap();
        assert_eq!(req.server(), Some(""));
    }

    /// Flags may come first, as the menu writes them; a flag is no value.
    #[test]
    fn create_tenant_takes_flags_anywhere() {
        let parse = |a: &[&str]| parse_create_tenant_args(&args(a), BackendKind::Postgres);
        let (req, _) = parse(&["--mode=database", "--server", "main", "acme"]).unwrap();
        assert_eq!((req.slug.as_str(), req.server()), ("acme", Some("main")));
        parse(&["acme", "--display-name", "--no-migrate"]).expect_err("no name given");
        let (req, _) = parse(&["acme", "--display-name=--no-migrate"]).unwrap();
        assert_eq!(req.display_name.as_deref(), Some("--no-migrate"));
        assert!(req.run_migrations);
    }

    /// A positional that is not a slug is the display name; the slug is
    /// made later, unless `--slug` names it.
    #[test]
    fn create_tenant_takes_a_display_name() {
        let (req, _) = parse_create_tenant_args(&args(&["Acme Corp"]), BackendKind::MySql).unwrap();
        assert_eq!(req.slug, "");
        assert_eq!(req.display_name.as_deref(), Some("Acme Corp"));
        let (req, _) =
            parse_create_tenant_args(&args(&["Acme Corp", "--slug", "acme"]), BackendKind::MySql)
                .unwrap();
        assert_eq!(req.slug, "acme");
        let e = parse_create_tenant_args(&args(&["Acme Corp", "--resume"]), BackendKind::MySql)
            .expect_err("resume needs a slug")
            .to_string();
        assert!(e.contains("--resume needs"), "{e}");
        // By name: the default server, unless a flag says where. By slug: a schema.
        let on = |a: &[&str]| {
            parse_create_tenant_args(&args(a), BackendKind::Postgres)
                .unwrap()
                .0
        };
        assert_eq!(on(&["Acme Corp"]).server(), Some(""));
        assert_eq!(on(&["Acme Corp", "--slug", "acme"]).server(), Some(""));
        assert_eq!(on(&["acme"]).mode(), StorageMode::Schema);
        let schema = on(&["Acme Corp", "--mode", "schema"]);
        assert_eq!(schema.mode(), StorageMode::Schema);
        let schema = on(&["Acme Corp", "--schema-name", "corp"]);
        assert_eq!(schema.mode(), StorageMode::Schema);
    }
}
