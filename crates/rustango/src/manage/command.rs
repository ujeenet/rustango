//! Commands a crate or the app adds to `manage`, next to the built-in verbs.
//!
//! ```ignore
//! rustango::register_command!(
//!     "reset-link",
//!     "Print a password-reset link for a user",
//!     |mut ctx: rustango::manage::CommandContext, args: Vec<String>| async move {
//!         let pool = ctx.tenant_pool().ok_or("pass --tenant <slug>")?.clone();
//!         writeln!(ctx.stdout(), "user {}", args.first().ok_or("usage: reset-link <user>")?)?;
//!         Ok(())
//!     },
//! );
//! ```

use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::Arc;

use crate::sql::Pool;

/// What a command returns on failure; any error converts with `?`.
pub type CommandError = Box<dyn std::error::Error + Send + Sync>;

/// The future a command handler returns.
pub type CommandFuture = Pin<Box<dyn Future<Output = Result<(), CommandError>> + Send + 'static>>;

/// One [`register_command!`](crate::register_command) entry. Built by
/// the macro; not meant to be written by hand.
#[doc(hidden)]
pub struct CommandEntry {
    pub name: &'static str,
    pub about: &'static str,
    /// The registering crate, so `--help` groups by it.
    pub group: &'static str,
    pub handler: fn(CommandContext, Vec<String>) -> CommandFuture,
}

inventory::collect!(CommandEntry);

/// Register a `manage` command from any crate, without the host app
/// changing `main`. The handler gets a [`CommandContext`] and the
/// arguments after the verb (`--tenant <slug>` and `--all-tenants`
/// already taken out).
/// A name that clashes with a built-in verb or another command makes
/// [`Cli::run`](crate::manage::Cli::run) fail at startup.
#[macro_export]
macro_rules! register_command {
    ($name:expr, $about:expr, $handler:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::manage::CommandEntry {
                name: $name,
                about: $about,
                group: ::core::env!("CARGO_PKG_NAME"),
                handler: {
                    fn __rustango_command_handler(
                        ctx: $crate::manage::CommandContext,
                        args: ::std::vec::Vec<::std::string::String>,
                    ) -> $crate::manage::CommandFuture {
                        $crate::manage::__command_future(($handler)(ctx, args))
                    }
                    __rustango_command_handler
                },
            }
        }
    };
}

/// Boxes a handler's future; the bound fixes its error type, so a bare
/// `Ok(())` needs no annotation.
#[doc(hidden)]
pub fn __command_future<F>(fut: F) -> CommandFuture
where
    F: Future<Output = Result<(), CommandError>> + Send + 'static,
{
    Box::pin(fut)
}

type Handler = Arc<dyn Fn(CommandContext, Vec<String>) -> CommandFuture + Send + Sync>;

/// A command from the macro or from [`Cli::command`](crate::manage::Cli::command).
#[derive(Clone)]
pub(crate) struct Command {
    name: String,
    about: String,
    group: String,
    handler: Handler,
}

impl Command {
    pub(crate) fn new<F, Fut>(name: &str, about: &str, group: &str, handler: F) -> Self
    where
        F: Fn(CommandContext, Vec<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), CommandError>> + Send + 'static,
    {
        Self {
            name: name.to_owned(),
            about: about.to_owned(),
            group: group.to_owned(),
            handler: Arc::new(move |ctx, args| -> CommandFuture { Box::pin(handler(ctx, args)) }),
        }
    }

    pub(crate) async fn call(
        &self,
        ctx: CommandContext,
        args: Vec<String>,
    ) -> Result<(), CommandError> {
        match (self.handler)(ctx, args).await {
            Err(e) if is_help(&e) => {
                println!("{e}");
                Ok(())
            }
            done => done,
        }
    }
}

/// `--help` reached the command's [`ArgSpec`](crate::manage::ArgSpec).
fn is_help(e: &CommandError) -> bool {
    e.downcast_ref::<crate::cli_args::ArgError>()
        .is_some_and(crate::cli_args::ArgError::is_help)
}

/// The validated commands of one run: unique, and none a built-in verb.
#[derive(Clone, Default)]
pub(crate) struct CommandSet {
    commands: Vec<Command>,
}

impl CommandSet {
    /// Registered commands plus `extra` from the builder.
    ///
    /// # Errors
    /// A bad name, a built-in verb, or one name registered twice.
    pub(crate) fn build(extra: &[Command]) -> Result<Self, String> {
        let registered = crate::core::inventory::iter::<CommandEntry>
            .into_iter()
            .map(|e| {
                let handler = e.handler;
                Command {
                    name: e.name.to_owned(),
                    about: e.about.to_owned(),
                    group: e.group.to_owned(),
                    handler: Arc::new(handler),
                }
            });
        let mut commands: Vec<Command> = Vec::new();
        for c in registered.chain(extra.iter().cloned()) {
            if c.name.is_empty() || c.name.starts_with('-') || c.name.contains(char::is_whitespace)
            {
                return Err(format!(
                    "manage command `{}` ({}): not a valid verb",
                    c.name, c.group
                ));
            }
            // Every built-in verb in either mode, even one this build's features drop.
            if crate::cli_verbs::SINGLE_DB_VERBS
                .iter()
                .chain(crate::cli_verbs::TENANCY_VERBS)
                .any(|v| *v == c.name)
            {
                return Err(format!(
                    "manage command `{}` ({}) clashes with a built-in verb; rename it",
                    c.name, c.group
                ));
            }
            if let Some(prev) = commands.iter().find(|p| p.name == c.name) {
                return Err(format!(
                    "manage command `{}` is registered twice ({} and {})",
                    c.name, prev.group, c.group
                ));
            }
            commands.push(c);
        }
        commands.sort_by(|a, b| (&a.group, &a.name).cmp(&(&b.group, &b.name)));
        Ok(Self { commands })
    }

    pub(crate) fn get(&self, verb: &str) -> Option<&Command> {
        self.commands.iter().find(|c| c.name == verb)
    }

    /// The `--help` section, grouped by crate; nothing when empty.
    pub(crate) fn write_help<W: Write>(&self, w: &mut W) -> std::io::Result<()> {
        let mut group: Option<&str> = None;
        for c in &self.commands {
            if group != Some(c.group.as_str()) {
                writeln!(w, "\nCOMMANDS FROM {}:", c.group)?;
                group = Some(c.group.as_str());
            }
            writeln!(w, "  {:<24} {}", c.name, c.about)?;
        }
        Ok(())
    }
}

/// What a command runs with.
pub struct CommandContext {
    run: RunContext,
    #[cfg(feature = "tenancy")]
    tenant: Option<(crate::core::tenant::Org, Pool)>,
    stdout: Box<dyn Write + Send>,
}

/// What every call of one run shares.
#[derive(Clone)]
struct RunContext {
    pool: Pool,
    #[cfg(feature = "tenancy")]
    tenants: Option<Arc<dyn TenantLookup>>,
    #[cfg(feature = "config")]
    settings: Option<crate::config::Settings>,
}

impl RunContext {
    fn call(self) -> CommandContext {
        CommandContext {
            run: self,
            #[cfg(feature = "tenancy")]
            tenant: None,
            stdout: Box::new(std::io::stdout()),
        }
    }
}

impl CommandContext {
    pub(crate) fn new(pool: Pool) -> Self {
        RunContext {
            pool,
            #[cfg(feature = "tenancy")]
            tenants: None,
            #[cfg(feature = "config")]
            settings: None,
        }
        .call()
    }

    #[cfg(feature = "config")]
    pub(crate) fn with_settings(mut self, settings: Option<crate::config::Settings>) -> Self {
        self.run.settings = settings;
        self
    }

    /// The app's database; in a tenancy project, the registry.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.run.pool
    }

    /// The org of `--tenant <slug>`, or this call's one under `--all-tenants`.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant(&self) -> Option<&crate::core::tenant::Org> {
        self.tenant.as_ref().map(|(org, _)| org)
    }

    /// [`tenant`](Self::tenant)'s pool: its schema or its own database.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_pool(&self) -> Option<&Pool> {
        self.tenant.as_ref().map(|(_, pool)| pool)
    }

    /// Any tenant's org and pool, by slug.
    ///
    /// # Errors
    /// Not a tenancy project, no such tenant, or its pool fails to open.
    #[cfg(feature = "tenancy")]
    pub async fn tenant_by_slug(
        &self,
        slug: &str,
    ) -> Result<(crate::core::tenant::Org, Pool), CommandError> {
        let lookup = self
            .run
            .tenants
            .as_ref()
            .ok_or("tenants need `Cli::tenancy()`")?;
        Ok(lookup.resolve(slug).await?)
    }

    /// The loaded settings, when the `Cli` was given them.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn settings(&self) -> Option<&crate::config::Settings> {
        self.run.settings.as_ref()
    }

    /// Where the command's output goes.
    pub fn stdout(&mut self) -> &mut (dyn Write + Send) {
        &mut *self.stdout
    }
}

#[cfg(feature = "tenancy")]
type TenancyFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, crate::tenancy::TenancyError>> + Send + 'a>>;

/// What an `--all-tenants` run does on one tenant.
#[cfg(feature = "tenancy")]
type OnTenant<'a> = &'a (dyn Fn(crate::core::tenant::Org, Pool) -> CommandFuture + Send + Sync);

/// `TenantPools<DB>` with the backend erased, so the context is not generic.
#[cfg(feature = "tenancy")]
pub(crate) trait TenantLookup: Send + Sync {
    fn resolve<'a>(&'a self, slug: &'a str) -> TenancyFuture<'a, (crate::core::tenant::Org, Pool)>;

    /// [`for_each_tenant`](crate::tenancy::sweep::for_each_tenant).
    fn each<'a>(
        &'a self,
        f: OnTenant<'a>,
    ) -> TenancyFuture<'a, crate::tenancy::sweep::TenantSweep<(), CommandError>>;
}

#[cfg(feature = "tenancy")]
impl<DB: crate::tenancy::TenantDb> TenantLookup for crate::tenancy::TenantPools<DB> {
    fn resolve<'a>(&'a self, slug: &'a str) -> TenancyFuture<'a, (crate::core::tenant::Org, Pool)> {
        Box::pin(async move {
            let org = crate::tenancy::manage::api::find_org(self, slug)
                .await?
                .ok_or_else(|| {
                    crate::tenancy::TenancyError::Validation(format!("tenant `{slug}` not found"))
                })?;
            let pool = self.operator_pool_dyn(&org).await?.0;
            Ok((org, pool))
        })
    }

    fn each<'a>(
        &'a self,
        f: OnTenant<'a>,
    ) -> TenancyFuture<'a, crate::tenancy::sweep::TenantSweep<(), CommandError>> {
        Box::pin(crate::tenancy::sweep::for_each_tenant(self, f))
    }
}

/// Run `cmd` in a tenancy project. `--tenant <slug>` opens that tenant's
/// pool first; `--all-tenants` calls the handler once per active tenant.
#[cfg(feature = "tenancy")]
pub(crate) async fn run_tenancy(
    cmd: &Command,
    mut ctx: CommandContext,
    tenants: Arc<dyn TenantLookup>,
    args: Vec<String>,
) -> Result<(), CommandError> {
    let (on, rest) = take_tenant_flags(args)?;
    ctx.run.tenants = Some(Arc::clone(&tenants));
    match on {
        OnTenants::None => {}
        OnTenants::One(slug) => ctx.tenant = Some(tenants.resolve(&slug).await?),
        OnTenants::All => {
            let run = ctx.run;
            let one = |org, pool| {
                let mut ctx = run.clone().call();
                ctx.tenant = Some((org, pool));
                (cmd.handler)(ctx, rest.clone())
            };
            let sweep = tenants.each(&one).await?;
            return sweep_result(&cmd.name, &sweep);
        }
    }
    cmd.call(ctx, rest).await
}

/// An error naming every failed tenant and why, so the exit code is not 0.
#[cfg(feature = "tenancy")]
fn sweep_result(
    verb: &str,
    sweep: &crate::tenancy::sweep::TenantSweep<(), CommandError>,
) -> Result<(), CommandError> {
    if sweep.outcomes.is_empty() {
        tracing::warn!(
            target: "rustango::tenancy::sweep",
            verb, "--all-tenants: no active tenant, nothing ran"
        );
    }
    if sweep.failed() == 0 {
        return Ok(());
    }
    let help = sweep.errors().find_map(|(_, e)| match e {
        crate::tenancy::sweep::SweepError::Sweep(e) if is_help(e) => Some(e),
        _ => None,
    });
    // Asked once, not once per tenant.
    if let Some(usage) = help {
        println!("{usage}");
        return Ok(());
    }
    let mut msg = format!(
        "{verb} failed for {} of {} tenant(s):",
        sweep.failed(),
        sweep.outcomes.len()
    );
    for (slug, e) in sweep.errors() {
        msg.push_str(&format!("\n  {slug}: {e}"));
    }
    Err(msg.into())
}

/// Which tenants a command runs on.
#[cfg(feature = "tenancy")]
#[derive(Debug, PartialEq, Eq)]
enum OnTenants {
    None,
    One(String),
    All,
}

/// `--tenant <slug>` / `--tenant=<slug>` or `--all-tenants` out of `args`,
/// the rest kept in order.
#[cfg(feature = "tenancy")]
fn take_tenant_flags(args: Vec<String>) -> Result<(OnTenants, Vec<String>), CommandError> {
    let mut on = OnTenants::None;
    let mut rest = Vec::with_capacity(args.len());
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let asked = if arg == "--tenant" {
            OnTenants::One(it.next().ok_or("--tenant needs a slug")?)
        } else if let Some(slug) = arg.strip_prefix("--tenant=") {
            OnTenants::One(slug.to_owned())
        } else if arg == "--all-tenants" {
            OnTenants::All
        } else if arg.starts_with("--all-tenants=") {
            return Err("--all-tenants takes no value".into());
        } else {
            rest.push(arg);
            continue;
        };
        on = match (on, asked) {
            (OnTenants::None, asked) => asked,
            (OnTenants::All, OnTenants::All) => OnTenants::All,
            (OnTenants::One(_), OnTenants::One(v)) => {
                return Err(format!("--tenant given twice (`{v}`)").into())
            }
            _ => return Err("--tenant and --all-tenants: pick one".into()),
        };
    }
    Ok((on, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop(name: &str) -> Command {
        Command::new(name, "about", "app", |_, _| async { Ok(()) })
    }

    #[test]
    fn a_builtin_verb_or_a_duplicate_is_refused() {
        for verb in ["migrate", "create-tenant", "runserver", "make:job"] {
            let err = CommandSet::build(&[noop(verb)]).err().expect(verb);
            assert!(err.contains("built-in"), "{err}");
        }
        let err = CommandSet::build(&[noop("x-dup"), noop("x-dup")])
            .err()
            .unwrap();
        assert!(err.contains("twice"), "{err}");
        assert!(CommandSet::build(&[noop("--flag")]).is_err());
        assert!(CommandSet::build(&[noop("x-ok")])
            .unwrap()
            .get("x-ok")
            .is_some());
    }

    #[test]
    fn help_lists_commands_by_crate() {
        let set = CommandSet::build(&[noop("x-zeta"), noop("x-alpha")]).unwrap();
        let mut out = Vec::new();
        set.write_help(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let (a, z) = (out.find("x-alpha").unwrap(), out.find("x-zeta").unwrap());
        assert!(out.contains("COMMANDS FROM app:") && a < z, "{out}");
    }

    /// `--help` ends well, a wrong flag does not, and neither does any work.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn help_from_an_arg_spec_is_not_a_failure() {
        let cmd = Command::new("x-spec", "", "app", |_, args| async move {
            crate::manage::ArgSpec::new("x-spec [--go]")
                .switch("--go")
                .parse(&args)?;
            Err("worked".into())
        });
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let run = |arg: &str| cmd.call(CommandContext::new(pool.clone()), vec![arg.to_owned()]);
        run("--help").await.unwrap();
        run("-h").await.unwrap();
        let e = run("--og").await.unwrap_err().to_string();
        assert!(e.contains("unknown flag `--og`"), "{e}");
        assert_eq!(run("--go").await.unwrap_err().to_string(), "worked");
    }

    #[cfg(feature = "tenancy")]
    #[test]
    fn the_tenant_flags_come_out_of_the_args() {
        let args = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let take = |v: &[&str]| take_tenant_flags(args(v));
        let one = || OnTenants::One("acme".into());
        let ab = args(&["a", "b"]);
        assert_eq!(take(&["a", "b"]).unwrap(), (OnTenants::None, ab.clone()));
        assert_eq!(
            take(&["a", "--tenant", "acme", "b"]).unwrap(),
            (one(), ab.clone())
        );
        assert_eq!(take(&["--tenant=acme"]).unwrap().0, one());
        assert_eq!(
            take(&["a", "--all-tenants", "b"]).unwrap(),
            (OnTenants::All, ab)
        );
        for (bad, why) in [
            (&["--tenant"][..], "needs a slug"),
            (&["--tenant", "a", "--tenant", "b"], "twice"),
            (&["--tenant", "a", "--all-tenants"], "pick one"),
            (&["--all-tenants", "--tenant=a"], "pick one"),
            (&["--all-tenants=yes"], "no value"),
        ] {
            let e = take(bad).unwrap_err().to_string();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
    }
}
