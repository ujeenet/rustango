//! `cargo rustango new <name>`: the project scaffolder.
//!
//! Cargo invokes external subcommands by spawning a binary called
//! `cargo-rustango` and passing `rustango` as the first argv. We
//! strip that prefix and dispatch to a verb handler:
//!
//!   $ cargo rustango new myapp --template fullstack
//!   $ cargo rustango new api_demo --template api
//!   $ cargo rustango new shop --template tenant --backend sqlite --features csrf
//!
//! Run `new` with no arguments on a terminal for the wizard (`wizard.rs`),
//! which asks the same questions as numbered menus and then prints the
//! equivalent command line. It sets the same fields the flags do, so there is
//! one code path deciding what a project contains.
//!
//! Three axes, independent:
//!
//! * `--template`: which files get written.
//! * `--backend`: which database the project defaults to, shaping
//!                  `Cargo.toml`'s `default`, `.env.example`, the compose
//!                  file, and the settings tiers together.
//! * `--features`: rustango opt-ins no template turns on.
//!
//! The three templates correspond to the three rustango shapes:
//!
//! * `api`: bare ORM + axum, no admin. For JSON-only services.
//! * `fullstack`: ORM + auto-admin (the default; matches the README quickstart).
//! * `tenant`: multi-tenancy enabled, operator console wired,
//!                  apex/subdomain host dispatch via `Cli::tenancy()`.
//!
//! Each template writes a self-contained Cargo project into `<cwd>/<name>/`:
//!
//! ```text
//! <name>/
//!   Cargo.toml
//!   .env.example
//!   docker-compose.yml
//!   migrations/
//!   src/
//!     main.rs        ← Cli::new()[.tenancy()].api(...).run(), a single binary
//!     models.rs
//!     views.rs
//!     urls.rs
//! ```
//!
//! Once written, `new` prints `templates::next_steps`: cargo on the host,
//! compose for the database only.
//!
//!   $ cd `<name>` && cp .env.example .env   # DB_HOST=localhost
//!   $ docker compose up -d --no-deps postgres
//!   $ cargo run -- dbmigrate apply
//!   $ cargo run

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

mod telemetry;
mod templates;
mod wizard;

pub(crate) fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().collect();
    // Cargo passes the subcommand name as the first real argv when
    // called as `cargo rustango ...` or its alias `cargo rgo ...`. Strip
    // it so we see `["new", "myapp", ...]`. Allow direct invocation
    // `cargo-rustango new ...` too, useful in tests and for users who
    // installed the binary.
    let args: Vec<String> = match raw.get(1).map(String::as_str) {
        Some("rustango" | "rgo") => raw[2..].to_vec(),
        _ => raw.get(1..).unwrap_or_default().to_vec(),
    };

    match args.first().map(String::as_str) {
        Some("new") => match cmd_new(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {}", e.message);
                ExitCode::from(e.code)
            }
        },
        Some("--help") | Some("-h") | None => {
            print_help();
            ExitCode::SUCCESS
        }
        Some("--version") | Some("-V") => {
            println!("cargo-rustango {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("error: unknown subcommand `{other}` (run with --help)");
            ExitCode::from(2)
        }
    }
}

fn print_help() {
    println!("cargo-rustango: project scaffolder for the rustango web framework");
    println!();
    println!("USAGE:");
    println!("  cargo rustango new <name> [--template api|fullstack|tenant]");
    println!("                           [--rustango-path <dir>] [--alias rgo]");
    println!("  cargo rgo ...            the same command, shorter");
    println!();
    println!("TEMPLATES:");
    println!("  api        bare ORM + axum, no admin (JSON-only services)");
    println!("  fullstack  ORM + auto-admin (default)");
    println!("  tenant     multi-tenancy + operator console + tenant admin");
    println!();
    println!("OPTIONS:");
    println!("  -t, --template <name>    project template (default: fullstack)");
    println!("  -b, --backend <name>     postgres | sqlite | mysql | mariadb (default: postgres)");
    println!("  -F, --features <list>    extra rustango features, comma-separated");
    println!("  -i, --interactive        pick from numbered menus instead");
    println!("      --telemetry          send traces and metrics with rustango-telemetry");
    println!("      --rustango-path <d>  depend on a local rustango checkout");
    println!("                           instead of the published crate;");
    println!("                           relative to the current directory");
    println!("      --alias rgo          name the dependency `rgo`: code uses");
    println!("                           `rgo::` paths and `#[rgo(...)]`");
    println!();
    println!("INTERACTIVE:");
    println!("  `cargo rustango new` with no arguments opens a wizard that asks");
    println!("  for each of the above, then prints the equivalent command line.");
    println!();
    println!("BACKEND:");
    println!("  --backend picks what `cargo run` uses and shapes .env.example,");
    println!("  docker-compose.yml, and the settings tiers to match. The other");
    println!("  two stay one flag away:");
    println!("    cargo run --no-default-features --features sqlite");
    println!();
    println!("FEATURES:");
    let width = OPTIONAL_FEATURES
        .iter()
        .map(|(n, _)| n.len())
        .max()
        .unwrap_or(0);
    for (name, about) in OPTIONAL_FEATURES {
        println!("  {name:<width$}  {about}");
    }
    println!();
    println!("EXAMPLES:");
    println!("  cargo rustango new myblog");
    println!("  cargo rustango new api_demo --template api");
    println!("  cargo rustango new api_demo --template=api");
    println!("  cargo rustango new shop --template tenant");
    println!("  cargo rustango new edge --backend sqlite");
    println!("  cargo rustango new saas --template tenant --features csrf,sso,cache-redis");
    println!("  cargo rustango new shop --telemetry");
    println!("  cargo rustango new ex1 --rustango-path ../rustango/crates/rustango");
    println!("  cargo rgo new short --alias rgo");
}

/// The name a generated project gives its rustango dependency.
///
/// `rgo` on crates.io is another crate, so the short name is a rename:
/// `rgo = { package = "rustango", … }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DepName {
    #[default]
    Rustango,
    Rgo,
}

impl DepName {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "rustango" => Ok(Self::Rustango),
            "rgo" => Ok(Self::Rgo),
            other => Err(format!(
                "unknown alias `{other}`: `rgo` is the one alias `#[rgo(...)]` understands"
            )),
        }
    }

    /// The dependency key, and the path generated code uses.
    pub fn ident(self) -> &'static str {
        match self {
            Self::Rustango => "rustango",
            Self::Rgo => "rgo",
        }
    }

    /// Rust source written against `rustango`, moved to this name:
    /// `rustango::` paths and `#[rustango(` attributes, nothing else.
    pub fn apply(self, src: &str) -> String {
        let to = self.ident();
        if to == "rustango" {
            return src.to_owned();
        }
        let mut out = String::with_capacity(src.len());
        let mut rest = src;
        while let Some(at) = rest.find("rustango") {
            let (before, tail) = rest.split_at(at);
            let after = &tail["rustango".len()..];
            let starts_word = !before
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || "_-.".contains(c));
            let is_path = after.starts_with("::");
            let is_attr = before.ends_with("#[") && after.starts_with('(');
            out.push_str(before);
            out.push_str(if starts_word && (is_path || is_attr) {
                to
            } else {
                "rustango"
            });
            rest = after;
        }
        out.push_str(rest);
        out
    }
}

/// Database backend a generated project builds and runs with by default.
///
/// Only `default` in the project's own `[features]` changes. All three
/// forwards stay defined, so switching later is still one flag away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Postgres,
    Sqlite,
    Mysql,
    /// The `mysql` driver against a MariaDB dev server; engine v1 only.
    Mariadb,
}

/// The migrations engine of a generated project, which picks the folders
/// its image ships.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    /// MariaDB: the framework's tables live in `system/migrations/`.
    V1,
    /// The framework's tables ship in rustango; `system/` is never read.
    V2,
}

impl Engine {
    /// The project folders `manage` reads at run time, so the image copies them.
    pub fn runtime_dirs(self) -> &'static [&'static str] {
        match self {
            Self::V1 => &["migrations", "system"],
            Self::V2 => &["migrations"],
        }
    }
}

impl Backend {
    /// What `new` picks when `--backend` is absent.
    const DEFAULT: Self = Self::Postgres;

    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "postgres" | "postgresql" | "pg" => Ok(Self::Postgres),
            "sqlite" | "sqlite3" => Ok(Self::Sqlite),
            "mysql" => Ok(Self::Mysql),
            "mariadb" => Ok(Self::Mariadb),
            other => Err(format!(
                "unknown backend `{other}`: must be `postgres`, `sqlite`, `mysql` or `mariadb`"
            )),
        }
    }

    /// The project's own feature name, which forwards to `rustango/<name>`.
    pub fn feature(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Sqlite => "sqlite",
            Self::Mysql | Self::Mariadb => "mysql",
        }
    }

    /// The name the README and `new` print.
    pub fn label(self) -> &'static str {
        match self {
            Self::Mariadb => "mariadb",
            other => other.feature(),
        }
    }

    /// The separate settings of the development database on `host`, as
    /// `(key, value)`: `DB_*` in `.env.example`, `[database]` in the dev tier.
    /// SQLite is a file, so it has no server settings.
    pub fn database_parts(self, name: &str, host: &str) -> Vec<(&'static str, String)> {
        let (driver, port) = match self {
            Self::Postgres => ("postgres", "5432"),
            Self::Mysql | Self::Mariadb => ("mysql", "3306"),
            Self::Sqlite => {
                return vec![
                    ("driver", "sqlite".to_owned()),
                    ("name", format!("./{name}_dev.db")),
                    ("params", "mode=rwc".to_owned()),
                ]
            }
        };
        vec![
            ("driver", driver.to_owned()),
            ("host", host.to_owned()),
            ("port", port.to_owned()),
            ("user", "rustango".to_owned()),
            ("password", "rustango".to_owned()),
            ("name", format!("{name}_dev")),
        ]
    }

    /// Whether a new project starts on migrations engine v2. Engine v2
    /// needs MySQL 8.0.16+, so a MariaDB project stays on engine v1.
    pub fn engine_v2(self) -> bool {
        self.engine() == Engine::V2
    }

    /// The migrations engine a new project on this backend starts on.
    pub fn engine(self) -> Engine {
        match self {
            Self::Mariadb => Engine::V1,
            _ => Engine::V2,
        }
    }

    /// Compose service name, or `None` when the backend needs no server.
    pub fn service(self) -> Option<&'static str> {
        match self {
            Self::Postgres => Some("postgres"),
            Self::Mysql => Some("mysql"),
            Self::Mariadb => Some("mariadb"),
            Self::Sqlite => None,
        }
    }
}

/// Opt-in rustango features `--features` accepts on top of a template's own.
///
/// The second field is the one-line description shown by `--help`. Kept
/// curated rather than "every feature in the manifest": these are the ones
/// no template reaches, which is the whole reason the flag exists.
/// `tests/templates_name_real_features.rs` asserts the list stays both real
/// and complete.
/// `tenancy` is not here: it is the `tenant` template, whose `main.rs` serves it.
pub const OPTIONAL_FEATURES: &[(&str, &str)] = &[
    ("csrf", "CSRF protection middleware for form POSTs"),
    ("sso", "OIDC single sign-on for application users"),
    ("admin-sso", "OIDC single sign-on for the admin site"),
    ("admin-staff", "Admin logins for staff, limited by roles"),
    ("passkey", "WebAuthn / passkey authentication"),
    ("jwt-asym", "RS256 / ES256 signing and verifying for JWTs"),
    ("jwt-jwks", "JWT verification against a cached JWKS URL"),
    ("cache-redis", "Redis cache backend"),
    ("cache-page", "whole-page response caching"),
    ("jobs", "background job queue (in-process worker pool)"),
    (
        "jobs-postgres",
        "database-backed job queue, surviving restarts",
    ),
    (
        "scheduler",
        "fixed-interval background tasks (already in fullstack and tenant; for api)",
    ),
    (
        "email-smtp",
        "SMTP transport for the email framework (already in fullstack and tenant; for api)",
    ),
    (
        "mcp",
        "Model Context Protocol server for AI agents (tenant only)",
    ),
    ("http2", "serve cleartext HTTP/2 (h2c) next to HTTP/1"),
    (
        "azure-identity",
        "Microsoft Entra ID tokens for Azure services (already in fullstack and tenant; for api)",
    ),
    (
        "static-files",
        "static file serving and hashed asset names, without admin",
    ),
    (
        "security-headers",
        "security headers and CSP builder, without admin",
    ),
    ("test-client", "in-process HTTP test client, without admin"),
    ("testkit", "test-only schema builders and model factories"),
    ("test_utils", "test-only constructors for downstream crates"),
];

/// The [`OPTIONAL_FEATURES`] only the tenant template can serve.
const TENANT_ONLY_FEATURES: &[&str] = &["mcp"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Template {
    Api,
    Fullstack,
    Tenant,
}

impl Template {
    /// What `new` picks when `--template` is absent.
    const DEFAULT: Self = Self::Fullstack;

    /// Whether `--features` may name `feature` here. MCP agents and their
    /// credentials live in tenant databases; elsewhere `/mcp` could only refuse.
    fn offers(self, feature: &str) -> bool {
        self == Self::Tenant || !TENANT_ONLY_FEATURES.contains(&feature)
    }

    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "api" => Ok(Self::Api),
            "fullstack" => Ok(Self::Fullstack),
            "tenant" => Ok(Self::Tenant),
            other => Err(format!(
                "unknown template `{other}`: must be `api`, `fullstack`, or `tenant`"
            )),
        }
    }

    /// The `--template` spelling, for echoing a choice back as a command.
    pub fn name(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Fullstack => "fullstack",
            Self::Tenant => "tenant",
        }
    }

    /// Whether its `main.rs` loads `config/*.toml`; the bare api one does not,
    /// so it gets no tier files to mislead.
    pub fn reads_settings(self) -> bool {
        !matches!(self, Self::Api)
    }

    /// rustango features this template needs, before `--features` extras.
    ///
    /// The backend is absent on purpose. See [`Template::rustango_dep`].
    pub fn base_features(self) -> &'static [&'static str] {
        match self {
            // Bare ORM + axum + manage dispatcher; no auto-admin UI.
            Self::Api => &["manage"],
            // `batteries` is every optional battery, minus the backend (not `default`).
            Self::Fullstack => &["batteries"],
            Self::Tenant => &["batteries", "tenancy"],
        }
    }

    /// The full `rustango = …` dependency value for a generated `Cargo.toml`.
    ///
    /// `path` is `--rustango-path`: it swaps the crates.io source for a local
    /// checkout while keeping the same feature selection, so an in-repo example
    /// needs no hand edit and the generate-and-check test can validate the
    /// working tree rather than the last release.
    ///
    /// RELEASE ORDER IS LOAD-BEARING. A version-pinned project resolves
    /// against the *published* rustango, while this list is written against the
    /// tree in this repo; naming a feature the release lacks fails at
    /// resolution, before anything compiles. Two things prevent that: all four
    /// crates publish from one version with `rustango` first, and
    /// `tests/templates_name_real_features.rs` asserts every name here is
    /// defined in `crates/rustango/Cargo.toml`.
    ///
    /// The backend is NOT named here: the generated `[features]` block forwards
    /// it, so `--no-default-features --features sqlite` can switch it.
    fn rustango_dep(self, path: Option<&str>, extras: &[String], dep: DepName) -> String {
        let feats = feature_list(self.base_features(), extras);
        // A renamed dependency names the real package first.
        let package = match dep {
            DepName::Rustango => "",
            DepName::Rgo => r#"package = "rustango", "#,
        };
        match path {
            Some(p) => {
                let p = templates::toml_string(p);
                format!(
                    r#"{{ {package}path = {p}, default-features = false, features = [{feats}] }}"#
                )
            }
            // Track our own version, bumped in lockstep with rustango, so a
            // published scaffolder always pins a real, current release. A
            // hardcoded literal would go stale.
            None => format!(
                r#"{{ {package}version = "{}", default-features = false, features = [{feats}] }}"#,
                mm_version()
            ),
        }
    }
}

/// `"a", "b"`: a template's own features plus `--features` extras, deduped,
/// order preserved so the emitted manifest is stable.
fn feature_list(base: &[&str], extras: &[String]) -> String {
    let mut all: Vec<&str> = base.to_vec();
    for e in extras {
        if !all.contains(&e.as_str()) {
            all.push(e);
        }
    }
    all.iter()
        .map(|f| format!("\"{f}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reject typos and misdirected backends before a project is written.
///
/// A bad feature name is otherwise invisible until `cargo build` fails at
/// dependency resolution, with an error about the framework rather than the
/// flag that caused it.
fn validate_features(extras: &[String], template: Template) -> Result<(), String> {
    for f in extras {
        if ["postgres", "sqlite", "mysql"].contains(&f.as_str()) {
            return Err(format!(
                "`{f}` is a database backend. Pass `--backend {f}` instead. \
                 The project switches its backend through its own feature; \
                 naming it here would pin it on for good."
            ));
        }
        if template.base_features().contains(&f.as_str()) {
            continue;
        }
        if f == "tenancy" {
            return Err(format!(
                "`tenancy` needs the tenant `main.rs` (tenant routing, operator console). \
                 Pass `--template tenant` instead of `--template {}`",
                template.name()
            ));
        }
        if !template.offers(f) {
            return Err(format!(
                "`{f}` needs the tenant template: MCP agents live in tenant databases \
                 (`create-agent <slug> <name>`). Pass `--template tenant` instead of \
                 `--template {}`",
                template.name()
            ));
        }
        if !OPTIONAL_FEATURES.iter().any(|(n, _)| n == f) {
            let known: Vec<&str> = OPTIONAL_FEATURES.iter().map(|(n, _)| *n).collect();
            return Err(format!(
                "unknown feature `{f}`. Available: {}.\n\
                 Anything else can be added to the generated Cargo.toml by hand.",
                known.join(", ")
            ));
        }
    }
    Ok(())
}

/// Major.minor of the current `cargo-rustango` build, e.g.
/// `"0.28.4"` → `"0.28"`. Cargo's caret semantics pin the same
/// way (`"0.28"` = `"^0.28.0"`), so newly scaffolded projects
/// resolve to whatever 0.28.x is current on crates.io.
fn mm_version() -> String {
    let full = env!("CARGO_PKG_VERSION");
    full.rsplit_once('.')
        .map(|(mm, _patch)| mm.to_owned())
        .unwrap_or_else(|| full.to_owned())
}

#[derive(Debug)]
struct NewArgs {
    name: String,
    template: Template,
    /// `--backend <name>`: which backend the project defaults to. All three
    /// stay switchable; this picks the one `cargo run` uses and shapes the
    /// generated `.env`, compose file, and settings tiers to match.
    backend: Backend,
    /// `--features a,b`: rustango opt-ins on top of the template's own.
    features: Vec<String>,
    /// `--rustango-path <dir>`: emit a path dependency instead of the crates.io
    /// version. For in-repo examples and for testing the working tree.
    rustango_path: Option<String>,
    /// `--alias rgo`: what the project calls the dependency.
    dep: DepName,
    /// `--telemetry`: set up with `rustango-telemetry`.
    telemetry: bool,
}

/// `new`'s command line before defaults. `None` = the flag was absent, so the
/// wizard asks rather than overriding a given flag.
#[derive(Debug)]
struct NewFlags {
    name: String,
    template: Option<Template>,
    backend: Option<Backend>,
    features: Vec<String>,
    rustango_path: Option<String>,
    dep: DepName,
    telemetry: bool,
    /// `-i` / `--interactive`, or a bare `new` on a terminal: ask the rest.
    interactive: bool,
}

impl NewFlags {
    fn resolve(self) -> NewArgs {
        NewArgs {
            name: self.name,
            template: self.template.unwrap_or(Template::DEFAULT),
            backend: self.backend.unwrap_or(Backend::DEFAULT),
            features: self.features,
            rustango_path: self.rustango_path,
            dep: self.dep,
            telemetry: self.telemetry,
        }
    }
}

/// Why `new` stopped: exit 2 for wrong arguments, 1 for a failure.
struct NewError {
    code: u8,
    message: String,
}

impl NewError {
    fn usage(message: String) -> Self {
        Self { code: 2, message }
    }
}

impl From<String> for NewError {
    fn from(message: String) -> Self {
        Self { code: 1, message }
    }
}

fn cmd_new(args: &[String]) -> Result<(), NewError> {
    // A bare `new` on a terminal is a request for the wizard; piped or in CI
    // it stays the old "missing project name" error, so scripts don't hang on
    // a prompt nobody can answer.
    let asked = args.iter().any(|a| a == "-i" || a == "--interactive");
    let bare = args.is_empty() && std::io::IsTerminal::is_terminal(&std::io::stdin());
    let flags = parse_new_flags(args, asked || bare).map_err(NewError::usage)?;
    if let Some(raw) = &flags.rustango_path {
        check_checkout(raw).map_err(NewError::usage)?;
    }
    let mut parsed = if flags.interactive {
        let named = !flags.name.is_empty();
        wizard::run(flags, named)?
    } else {
        flags.resolve()
    };
    validate_features(&parsed.features, parsed.template)
        .and_then(|()| validate_name(&parsed.name))
        .and_then(|()| validate_alias(&parsed.name, parsed.dep))
        .map_err(NewError::usage)?;
    if let (true, Some(path)) = (parsed.telemetry, &parsed.rustango_path) {
        telemetry::check_beside(path).map_err(NewError::usage)?;
    }
    // Only now: the wizard echoes the path as it was typed.
    parsed.rustango_path = parsed.rustango_path.map(|p| from_project(&p));

    let root = PathBuf::from(&parsed.name);
    if root.exists() {
        return Err(format!(
            "destination directory `{}` already exists. Pick a new name or remove it first",
            root.display()
        )
        .into());
    }

    println!(
        "scaffolding `{}` (template: {}, backend: {}) at {}",
        parsed.name,
        parsed.template.name(),
        parsed.backend.label(),
        root.display()
    );

    fs::create_dir_all(&root).map_err(|e| format!("create_dir_all({}): {e}", root.display()))?;
    write_project(&root, &parsed)?;

    println!();
    println!("done. next:");
    for line in templates::next_steps(&parsed.name, parsed.template, parsed.backend).lines() {
        println!("  {line}");
    }
    println!();
    println!("{}", templates::STAR_NOTE);
    Ok(())
}

/// Refuse a `--rustango-path` that holds no crate, before anything is written.
fn check_checkout(raw: &str) -> Result<(), String> {
    if Path::new(raw).join("Cargo.toml").is_file() {
        return Ok(());
    }
    Err(format!("--rustango-path `{raw}`: no Cargo.toml there"))
}

/// `--rustango-path` as the new project reads it. A relative one is typed
/// from the shell, one folder above the project.
fn from_project(raw: &str) -> String {
    match Path::new(raw).components().next() {
        // A Windows `C:x` or `\x` is not absolute, yet `..` cannot lead to it.
        Some(Component::Prefix(_) | Component::RootDir) => raw.to_owned(),
        _ => format!("../{raw}"),
    }
}

#[cfg(test)]
fn parse_new_args(args: &[String], interactive: bool) -> Result<NewArgs, String> {
    let args = parse_new_flags(args, interactive)?.resolve();
    validate_features(&args.features, args.template)?;
    Ok(args)
}

/// Parse `new`'s arguments.
///
/// `interactive` relaxes the one requirement the flags impose, a project
/// name, because the wizard asks for it. Absent flags stay `None`;
/// [`NewFlags::resolve`] or the wizard fills them in.
fn parse_new_flags(args: &[String], interactive: bool) -> Result<NewFlags, String> {
    let mut name: Option<String> = None;
    let mut template: Option<Template> = None;
    let mut backend: Option<Backend> = None;
    let mut features: Vec<String> = Vec::new();
    let mut rustango_path: Option<String> = None;
    let mut dep = DepName::default();
    let mut telemetry = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--backend" | "-b" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "--backend requires a value".to_owned())?;
                backend = Some(Backend::parse(v)?);
            }
            _ if arg.starts_with("--backend=") => {
                backend = Some(Backend::parse(&arg["--backend=".len()..])?);
            }
            _ if arg.starts_with("-b=") => {
                backend = Some(Backend::parse(&arg["-b=".len()..])?);
            }
            // Repeatable and comma-separated both work, matching cargo's own
            // `--features` so muscle memory carries over.
            "--features" | "-F" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "--features requires a value".to_owned())?;
                features.extend(split_features(v));
            }
            _ if arg.starts_with("--features=") => {
                features.extend(split_features(&arg["--features=".len()..]));
            }
            _ if arg.starts_with("-F=") => {
                features.extend(split_features(&arg["-F=".len()..]));
            }
            "--template" | "-t" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "--template requires a value".to_owned())?;
                template = Some(Template::parse(v)?);
            }
            // The equals form is universal CLI convention (cargo's own
            // flags take it).
            _ if arg.starts_with("--template=") => {
                template = Some(Template::parse(&arg["--template=".len()..])?);
            }
            _ if arg.starts_with("-t=") => {
                template = Some(Template::parse(&arg["-t=".len()..])?);
            }
            // Generate against a local checkout instead of crates.io.
            // Every in-repo example has to hand-rewrite the dependency line
            // otherwise, and without this the "does a generated project
            // compile?" test can only ever validate the last *release*, not
            // the working tree.
            "--rustango-path" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "--rustango-path requires a value".to_owned())?;
                rustango_path = Some(v.clone());
            }
            _ if arg.starts_with("--rustango-path=") => {
                rustango_path = Some(arg["--rustango-path=".len()..].to_owned());
            }
            "--alias" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "--alias requires a value".to_owned())?;
                dep = DepName::parse(v)?;
            }
            _ if arg.starts_with("--alias=") => {
                dep = DepName::parse(&arg["--alias=".len()..])?;
            }
            "--telemetry" => telemetry = true,
            // Consumed by the caller, which decides before parsing whether a
            // terminal is available; accepted here so it isn't "unknown".
            "--interactive" | "-i" => {}
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown flag `{other}` (run --help)"));
            }
            other => {
                if name.is_some() {
                    return Err(format!("unexpected positional argument `{other}`"));
                }
                name = Some(other.to_owned());
            }
        }
    }
    let name = match name {
        Some(n) => n,
        None if interactive => String::new(),
        None => {
            return Err(
                "missing project name (e.g. `cargo rustango new myapp`, or `new` alone \
                 for the interactive wizard)"
                    .to_owned(),
            )
        }
    };
    // Repeated flags can name the same feature twice; keep first mention.
    let mut seen = Vec::new();
    features.retain(|f| {
        let fresh = !seen.contains(f);
        seen.push(f.clone());
        fresh
    });
    // Only the tenant template's `main.rs` serves tenancy.
    if template.is_none() && features.iter().any(|f| f == "tenancy") {
        template = Some(Template::Tenant);
    }
    // Early when the template is known; the wizard's pick is checked in
    // `cmd_new`.
    if template.is_some() || !interactive {
        validate_features(&features, template.unwrap_or(Template::DEFAULT))?;
    }
    Ok(NewFlags {
        name,
        template,
        backend,
        features,
        rustango_path,
        dep,
        telemetry,
        interactive,
    })
}

/// `"a, b,,c"` → `["a", "b", "c"]`. Cargo accepts commas or spaces in one
/// `--features` value; so do we.
fn split_features(raw: &str) -> Vec<String> {
    raw.split([',', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Names cargo refuses as a **binary target**, which every template emits.
///
/// These pass the identifier check but produce a project whose manifest
/// cargo will not even load: "the binary target name `build` is forbidden,
/// it conflicts with cargo's build directory names". Better to refuse before
/// writing fifteen files the user then has to delete.
const RESERVED_TARGET_NAMES: &[&str] = &["build", "deps", "examples", "incremental"];

fn validate_name(name: &str) -> Result<(), String> {
    if RESERVED_TARGET_NAMES.contains(&name) {
        return Err(format!(
            "`{name}` cannot be a project name: cargo forbids it as a binary target \
             because it conflicts with its own build directory names"
        ));
    }
    let valid = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid {
        return Err(format!(
            "`{name}` is not a valid Cargo crate name: use [A-Za-z_][A-Za-z0-9_-]*"
        ));
    }
    // The templates write `use <crate>::urls` and `mod <name>`: a keyword
    // does not parse and `std` shadows the real one.
    let ident = name.replace('-', "_");
    if RESERVED_IDENTS.contains(&ident.as_str()) {
        return Err(format!(
            "`{name}` cannot be a project name: `{ident}` is a Rust keyword or a \
             built-in crate name, so the generated code would not compile"
        ));
    }
    // The library would share its name with a dependency.
    if let Some(dep) = templates::dependency_names().find(|d| d.replace('-', "_") == ident) {
        return Err(format!(
            "`{name}` cannot be a project name: the generated project depends on \
             `{dep}`, and a crate cannot share a name with its own dependency"
        ));
    }
    Ok(())
}

/// The project cannot share a name with its renamed dependency either.
fn validate_alias(name: &str, dep: DepName) -> Result<(), String> {
    if templates::crate_name(name) == dep.ident() {
        return Err(format!(
            "`{name}` cannot be a project name with `--alias {}`: a crate cannot share \
             a name with its own dependency",
            dep.ident()
        ));
    }
    Ok(())
}

/// Keywords (2015–2024, strict and reserved) plus built-in crate names.
/// Same list as `rustango::manage::migrate`; this crate links no rustango.
const RESERVED_IDENTS: &[&str] = &[
    "abstract",
    "alloc",
    "as",
    "async",
    "await",
    "become",
    "box",
    "break",
    "const",
    "continue",
    "core",
    "crate",
    "do",
    "dyn",
    "else",
    "enum",
    "extern",
    "false",
    "final",
    "fn",
    "for",
    "gen",
    "if",
    "impl",
    "in",
    "let",
    "loop",
    "macro",
    "match",
    "mod",
    "move",
    "mut",
    "override",
    "priv",
    "proc_macro",
    "pub",
    "ref",
    "return",
    "self",
    "static",
    "std",
    "struct",
    "super",
    "trait",
    "true",
    "try",
    "type",
    "typeof",
    "unsafe",
    "unsized",
    "use",
    "virtual",
    "where",
    "while",
    "yield",
];

fn write_project(root: &Path, args: &NewArgs) -> Result<(), String> {
    let name = &args.name;
    let template = args.template;
    let backend = args.backend;
    // `--telemetry` edits the files the templates give.
    let with = |text: String, edit: &dyn Fn(&str) -> String| {
        if args.telemetry {
            edit(&text)
        } else {
            text
        }
    };

    write(
        root,
        "Cargo.toml",
        &with(
            templates::cargo_toml(
                name,
                template,
                backend,
                &args.features,
                args.rustango_path.as_deref(),
                args.dep,
            ),
            &|t| telemetry::cargo_toml(t, args.rustango_path.as_deref()),
        ),
    )?;
    write(
        root,
        ".env.example",
        &with(templates::env_example(name, template, backend), &|t| {
            telemetry::env_example(name, t)
        }),
    )?;
    write(root, ".gitignore", templates::GITIGNORE)?;
    write(root, "rust-toolchain.toml", templates::RUST_TOOLCHAIN)?;
    write(
        root,
        "docker-compose.yml",
        &with(
            templates::docker_compose(name, backend),
            &telemetry::docker_compose,
        ),
    )?;
    // Two images, because they answer different questions: `Dockerfile`
    // is the one you deploy (multi-stage, release, non-root),
    // `Dockerfile.dev` is the cargo-watch one docker-compose.yml builds.
    write(
        root,
        "Dockerfile",
        &templates::dockerfile_prod(name, template, backend, backend.engine()),
    )?;
    write(root, "Dockerfile.dev", templates::dockerfile_dev())?;
    write(root, ".dockerignore", templates::DOCKERIGNORE)?;
    write(
        root,
        "README.md",
        &with(
            templates::readme(name, template, backend),
            &telemetry::readme,
        ),
    )?;

    // Tiered settings: config/default.toml for shared values and
    // one <env>_settings.toml per tier. Runtime picks the tier from
    // RUSTANGO_ENV (default `dev`), so a fresh `cargo run` works
    // without any TOML edits.
    if template.reads_settings() {
        write(
            root,
            "config/default.toml",
            &with(
                templates::config_default_toml(name, backend),
                &telemetry::config_default_toml,
            ),
        )?;
        write(
            root,
            "config/dev_settings.toml",
            &templates::config_dev_settings_toml(name, backend),
        )?;
        write(
            root,
            "config/staging_settings.toml",
            &templates::config_staging_settings_toml(name, backend),
        )?;
        write(
            root,
            "config/prod_settings.toml",
            &with(
                templates::config_prod_settings_toml(name),
                &telemetry::config_prod_settings_toml,
            ),
        )?;
    }

    // An engine v2 project starts with the migration `dbmigrate make` writes
    // for the starter model; git drops an empty dir, and the image copies it.
    if backend.engine_v2() {
        write(
            root,
            templates::FIRST_MIGRATION_PATH,
            templates::FIRST_MIGRATION,
        )?;
    } else {
        write(root, "migrations/.gitkeep", "")?;
    }

    // The library target is where the app lives; the binary uses it.
    // A `src/bin/*.rs` (a worker from `manage make:worker`, say) is its
    // own crate and can reach the app only through this.
    write(root, "src/lib.rs", &templates::lib_rs(name))?;
    // Rust sources name the dependency; `--alias` moves them to its name.
    let dep = args.dep;
    write(
        root,
        "src/main.rs",
        &dep.apply(&with(
            templates::main_rs_for(template, name, &args.features),
            &|t| telemetry::main_rs(t, backend),
        )),
    )?;
    write(
        root,
        "src/models.rs",
        &dep.apply(&templates::models_rs(template)),
    )?;
    write(
        root,
        "src/views.rs",
        &dep.apply(&templates::views_rs(template)),
    )?;
    write(
        root,
        "src/urls.rs",
        &dep.apply(&templates::urls_rs_for(template, &args.features)),
    )?;

    // Every project gets a `system/migrations/` folder. Engine v1 (MariaDB)
    // generates the framework's tables there and the image copies it; engine
    // v2 ships them in rustango, leaves it empty and the image skips it.
    write(root, "system/migrations/.gitkeep", "")?;

    Ok(())
}

fn write(root: &Path, rel: &str, body: &str) -> Result<(), String> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all({}): {e}", parent.display()))?;
    }
    fs::write(&path, body).map_err(|e| format!("write {}: {e}", path.display()))?;
    println!("  + {rel}");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_star_note_names_both_repositories() {
        let note = super::templates::STAR_NOTE;
        assert!(
            note.contains("https://github.com/ujeenet/rustango\n"),
            "{note}"
        );
        assert!(
            note.contains("https://github.com/ujeenet/rustango-cms"),
            "{note}"
        );
    }

    use super::*;
    use std::{env, process};

    #[test]
    fn mm_version_strips_patch() {
        let v = mm_version();
        // Must look like "MAJOR.MINOR", with no trailing ".PATCH" component.
        assert!(
            v.matches('.').count() == 1 || (v.matches('.').count() == 0 && !v.is_empty()),
            "expected `major.minor` shape, got `{v}`"
        );
        // Sanity: matches the leading dotted prefix of CARGO_PKG_VERSION.
        let full = env!("CARGO_PKG_VERSION");
        assert!(
            full.starts_with(&v),
            "expected `{full}` to start with `{v}`"
        );
    }

    /// The templates that ship `config/*.toml` load them, or the
    /// `[security]` headers (and every other setting) never apply.
    #[test]
    fn templates_with_config_files_load_them() {
        for template in [Template::Fullstack, Template::Tenant] {
            let main = templates::main_rs(template, "demo");
            assert!(
                main.contains(".with_settings_from_env()")
                    || main.contains(".with_loaded_settings(loaded)"),
                "{template:?} main.rs does not load its settings"
            );
        }
        // Once loaded: dev serves plain HTTP, so its cookies must not be
        // `Secure`; the release image must not fall back to the dev tier.
        let dev = templates::config_dev_settings_toml("demo", Backend::Postgres);
        assert!(dev.contains("secure_cookies    = false"), "{dev}");
        let image =
            templates::dockerfile_prod("demo", Template::Fullstack, Backend::Postgres, Engine::V2);
        assert!(image.contains("ENV RUSTANGO_ENV=prod"), "{image}");
    }

    /// `--telemetry` reaches every file that needs it, for every template and
    /// backend, and the default project never hears of it.
    #[test]
    fn telemetry_changes_every_project_the_same_way() {
        for backend in ["postgres", "mysql", "sqlite", "mariadb"] {
            for template in ["api", "fullstack", "tenant"] {
                for (on, alias) in [(true, "rustango"), (true, "rgo"), (false, "rustango")] {
                    let what = format!("{template} {backend} {alias} {on}");
                    let root = env::temp_dir().join(format!(
                        "cargo_rustango_tel_{}_{}",
                        what.replace(' ', "_"),
                        process::id()
                    ));
                    let _ = fs::remove_dir_all(&root);
                    let mut argv = vec![
                        "demo",
                        "--template",
                        template,
                        "--backend",
                        backend,
                        "--alias",
                        alias,
                    ];
                    if on {
                        argv.push("--telemetry");
                    }
                    write_project(&root, &parse(&argv).expect("args")).expect("scaffold");
                    let read = |file: &str| fs::read_to_string(root.join(file)).expect(file);
                    let manifest: toml::Table = toml::from_str(&read("Cargo.toml")).expect("toml");
                    let main = read("src/main.rs");
                    let dep = manifest["dependencies"].get("rustango-telemetry");
                    if !on {
                        assert!(dep.is_none(), "{what}");
                        for file in [
                            "Cargo.toml",
                            "src/main.rs",
                            ".env.example",
                            "docker-compose.yml",
                            "README.md",
                        ] {
                            let text = read(file).to_lowercase();
                            assert!(
                                !text.contains("telemetry") && !text.contains("otel_"),
                                "{what}: {file}"
                            );
                        }
                        let _ = fs::remove_dir_all(&root);
                        continue;
                    }
                    assert_eq!(
                        dep.and_then(|d| d.as_str()),
                        Some(telemetry::VERSION),
                        "{what}"
                    );
                    // One owner of the logs, after `.env` and before the app.
                    assert!(
                        main.contains(&format!("#[{alias}::main(logging = false)]")),
                        "{what}: {main}"
                    );
                    let init = main
                        .find("let _telemetry = rustango_telemetry::")
                        .expect(&what);
                    assert!(main.find("load_dotenv();").expect(&what) < init, "{what}");
                    assert!(init < main.rfind("Cli::new()").expect(&what), "{what}");
                    assert_eq!(
                        main.contains(".database_system(\"mariadb\")"),
                        backend == "mariadb",
                        "{what}"
                    );
                    assert!(!main.contains("configures logging:"), "{what}");
                    // Jaeger, which the README starts, takes no metrics.
                    for line in [
                        "# OTEL_EXPORTER_OTLP_ENDPOINT=",
                        "# OTEL_METRICS_EXPORTER=none",
                    ] {
                        assert!(read(".env.example").contains(line), "{what}: {line}");
                    }
                    assert!(
                        read("docker-compose.yml").contains("host.docker.internal:host-gateway"),
                        "{what}"
                    );
                    assert!(read("README.md").contains("## Telemetry"), "{what}");
                    if template != "api" {
                        for tier in ["default", "prod_settings"] {
                            let config = read(&format!("config/{tier}.toml"));
                            assert!(!config.contains("with_logging"), "{what}: {config}");
                            assert!(
                                config.contains("rustango_telemetry::init()"),
                                "{what}: {config}"
                            );
                        }
                    }
                    let _ = fs::remove_dir_all(&root);
                }
            }
        }
    }

    /// The add-on has its own version, so a bump there must reach here, and
    /// it must accept the rustango a new project gets.
    #[test]
    fn telemetry_version_is_the_crates_own() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../rustango-telemetry/Cargo.toml");
        let Ok(text) = fs::read_to_string(path) else {
            return; // the published tarball has no sibling crates
        };
        let manifest: toml::Table = toml::from_str(&text).expect("toml");
        let version = manifest["package"]["version"].as_str().expect("version");
        assert_eq!(
            version.rsplit_once('.').expect("x.y.z").0,
            telemetry::VERSION
        );
        let wants = manifest["dependencies"]["rustango"]["version"]
            .as_str()
            .expect("rustango version");
        assert_eq!(wants.rsplit_once('.').expect("x.y.z").0, mm_version());
    }

    #[test]
    fn telemetry_needs_the_crate_beside_a_local_rustango() {
        assert_eq!(
            telemetry::beside("../rustango/crates/rustango/"),
            "../rustango/crates/rustango-telemetry"
        );
        assert_eq!(telemetry::beside("rustango"), "rustango-telemetry");
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let crates = here.parent().expect("crates/");
        if crates.join("rustango-telemetry").is_dir() {
            let rustango = crates.join("rustango");
            telemetry::check_beside(rustango.to_str().unwrap()).expect("both crates are here");
        }
        let alone = env::temp_dir().join(format!("rgo_alone_{}/rustango", process::id()));
        fs::create_dir_all(&alone).unwrap();
        let err = telemetry::check_beside(alone.to_str().unwrap()).unwrap_err();
        assert!(err.contains("rustango-telemetry"), "{err}");
        let _ = fs::remove_dir_all(alone.parent().unwrap());
    }

    /// The api `main.rs` loads no settings, so it gets no `config/` and no
    /// text claiming a tier's `[server] bind` applies.
    #[test]
    fn api_template_writes_no_inert_config() {
        let root = env::temp_dir().join(format!("cargo_rustango_api_cfg_{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        let args = parse(&["demo", "--template", "api"]).expect("args");
        write_project(&root, &args).expect("scaffold");
        assert!(
            !root.join("config").exists(),
            "api project got an unread config/"
        );
        let env = fs::read_to_string(root.join(".env.example")).expect(".env.example");
        assert!(!env.contains("[server] bind"), "{env}");
        assert!(env.contains("127.0.0.1:8080"), "{env}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Every scaffold template must pin
    /// rustango to the same major.minor as the scaffolder build,
    /// not a hardcoded literal that rots silently as the framework
    /// version moves forward.
    #[test]
    fn every_template_pins_current_version() {
        let mm = mm_version();
        let needle = format!("\"{mm}\"");
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let dep = template.rustango_dep(None, &[], DepName::Rustango);
            assert!(
                dep.contains(&needle),
                "template {template:?} dep `{dep}` does not pin v{mm}"
            );
        }
    }

    /// Tiered settings: every new project must
    /// ship `default.toml` + the three `<env>_settings.toml` tiers.
    /// The runtime auto-selects via `RUSTANGO_ENV`, defaulting to
    /// `dev`, so `cargo run` Just Works without explicit env vars.
    #[test]
    fn config_templates_emit_default_plus_three_tiers() {
        // Test the rendered bodies, not the files on disk, so no
        // tempdir is needed.
        for name in ["acme", "demo_app"] {
            let default_body = templates::config_default_toml(name, Backend::Postgres);
            assert!(
                default_body.contains(name),
                "config_default_toml({name}) must mention the project name; got: {default_body}"
            );
            let dev = templates::config_dev_settings_toml(name, Backend::Postgres);
            // Plain words: the tagline renders as a badge.
            assert!(
                dev.contains("tagline = \"dev\""),
                "dev tier should be visually distinguishable; got: {dev}"
            );
            assert!(
                default_body.contains("# logo_url") && default_body.contains("# logo_path"),
                "default.toml [brand] example names both logo keys; got: {default_body}"
            );
            let staging = templates::config_staging_settings_toml(name, Backend::Postgres);
            assert!(
                staging.contains("staging") && staging.contains("retention_days"),
                "staging tier missing retention_days; got: {staging}"
            );
            assert!(
                staging.contains("tagline = \"staging\""),
                "staging tier tagline; got: {staging}"
            );
            let prod = templates::config_prod_settings_toml(name);
            assert!(
                prod.contains("strict") && prod.contains("hsts_max_age_secs"),
                "prod tier should default to strict security headers; got: {prod}"
            );
        }
    }

    /// Every scaffolded example (one with a `config/`) holds what
    /// `cargo rustango new` emits today for one backend; regenerate,
    /// don't hand-edit. `cookbook_blog` is hand-written; only the
    /// apps in `PROD_TUNED` tune `prod_settings.toml`, and no tier has root keys.
    #[test]
    fn example_configs_match_the_templates() {
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../rustango/examples");
        const PROD_TUNED: &[&str] = &["platform_commerce", "platform_commerce_saas"];
        let mut checked = 0;
        let mut drifted = Vec::new();
        let mut rooted = Vec::new();
        for entry in std::fs::read_dir(&examples).expect("read examples/") {
            let root = entry.expect("examples/ entry").path();
            let name = root.file_name().unwrap().to_str().unwrap().to_owned();
            if name == "cookbook_blog" || !root.join("config").is_dir() {
                continue;
            }
            checked += 1;
            for tier in [
                "default",
                "dev_settings",
                "staging_settings",
                "prod_settings",
            ] {
                let file = root.join(format!("config/{tier}.toml"));
                let body = fs::read_to_string(&file).unwrap_or_default();
                let tree: toml::Table = toml::from_str(&body).expect("example tier parses");
                if tree.values().any(|v| !v.is_table()) {
                    rooted.push(format!("{name}/{tier}"));
                }
            }
            let tuned = PROD_TUNED.contains(&name.as_str());
            // An engine v1 project's first `makemigrations` fills `system/migrations/`.
            let system_json = fs::read_dir(root.join("system/migrations"))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|e| e.path().extension().is_some_and(|x| x == "json"));
            let engine = if system_json { Engine::V1 } else { Engine::V2 };
            let rendered = |(backend, template)| {
                let mut files = vec![
                    (
                        ".env.example",
                        templates::env_example(&name, template, backend),
                    ),
                    (
                        "config/default.toml",
                        templates::config_default_toml(&name, backend),
                    ),
                    (
                        "config/dev_settings.toml",
                        templates::config_dev_settings_toml(&name, backend),
                    ),
                    (
                        "config/staging_settings.toml",
                        templates::config_staging_settings_toml(&name, backend),
                    ),
                    (
                        "docker-compose.yml",
                        templates::docker_compose(&name, backend),
                    ),
                    (
                        "Dockerfile",
                        templates::dockerfile_prod(&name, template, backend, engine),
                    ),
                    ("Dockerfile.dev", templates::dockerfile_dev().to_owned()),
                    (".dockerignore", templates::DOCKERIGNORE.to_owned()),
                    (".gitignore", templates::GITIGNORE.to_owned()),
                    ("rust-toolchain.toml", templates::RUST_TOOLCHAIN.to_owned()),
                ];
                if !tuned {
                    files.push((
                        "config/prod_settings.toml",
                        templates::config_prod_settings_toml(&name),
                    ));
                }
                files
            };
            let mismatches = |pick| -> Vec<&str> {
                rendered(pick)
                    .into_iter()
                    .filter(|(file, want)| {
                        fs::read_to_string(root.join(file)).ok().as_ref() != Some(want)
                    })
                    .map(|(file, _)| file)
                    .collect()
            };
            // Only a tenancy example gets the tenant `.env.example`.
            let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
            let template = if manifest.contains("tenancy") {
                Template::Tenant
            } else {
                Template::Fullstack
            };
            let closest = [Backend::Postgres, Backend::Sqlite, Backend::Mysql]
                .into_iter()
                .map(|b| (b, template))
                .map(mismatches)
                .min_by_key(Vec::len)
                .unwrap();
            if !closest.is_empty() {
                drifted.push(format!("{name}: {closest:?}"));
            }
        }
        assert!(checked >= 3, "found only {checked} scaffolded examples");
        assert!(
            drifted.is_empty(),
            "drifted from the scaffolder: {drifted:?}"
        );
        assert!(rooted.is_empty(), "root keys are ignored: {rooted:?}");
    }

    /// A new project serves styled error pages without any TOML edits.
    #[test]
    fn new_projects_turn_error_pages_on() {
        for backend in [Backend::Postgres, Backend::Sqlite, Backend::Mysql] {
            let body = templates::config_default_toml("acme", backend);
            let tree: toml::Table = toml::from_str(&body).expect("default.toml parses");
            assert_eq!(
                tree.get("errors")
                    .and_then(|e| e.get("enabled"))
                    .and_then(toml::Value::as_bool),
                Some(true),
                "{body}"
            );
        }
    }

    /// The tenant pool caps are in `default.toml`, off until uncommented.
    #[test]
    fn default_toml_offers_the_tenant_pool_caps() {
        let body = templates::config_default_toml("acme", Backend::Postgres);
        let tree: toml::Table = toml::from_str(&body).expect("default.toml parses");
        assert!(!tree.contains_key("tenancy"), "{body}");
        let on: String = body
            .lines()
            .skip_while(|l| !l.starts_with("# [tenancy]"))
            .take_while(|l| !l.is_empty())
            .map(|l| format!("{}\n", l.trim_start_matches("# ")))
            .collect();
        let tree: toml::Table = toml::from_str(&on).expect("the block parses");
        let caps = [
            ("max_cached_database_pools", 64),
            ("database_pool_max_connections", 16),
            ("max_cached_scoped_pools", 16),
            ("scoped_pool_max_connections", 3),
        ];
        for (key, default) in caps {
            assert_eq!(tree["tenancy"][key].as_integer(), Some(default), "{on}");
        }
    }

    /// The serve loop's keys are in the files, off until uncommented; a
    /// project that reads no settings gets the variables instead.
    #[test]
    fn new_projects_show_the_serve_runtime_switched_off() {
        let on = |body: &str| -> toml::Table {
            let block: String = body
                .lines()
                .skip_while(|l| !l.ends_with("[server]"))
                .take_while(|l| !l.is_empty())
                .map(|l| l.trim_start_matches("# "))
                .filter(|l| l.starts_with('[') || l.contains(" = "))
                .map(|l| format!("{l}\n"))
                .collect();
            toml::from_str(&block).expect("the uncommented block parses")
        };
        let default = templates::config_default_toml("acme", Backend::Postgres);
        let server = &on(&default)["server"];
        assert_eq!(server["runtime"].as_str(), Some("shared"));
        assert_eq!(server["max_connections"].as_integer(), Some(10_000));
        assert_eq!(server["header_read_timeout_secs"].as_integer(), Some(30));
        assert_eq!(server["keep_alive_timeout_secs"].as_integer(), Some(75));
        let prod = templates::config_prod_settings_toml("acme");
        assert_eq!(on(&prod)["server"]["runtime"].as_str(), Some("per-core"));
        let live: toml::Table = toml::from_str(&prod).expect("prod parses");
        assert!(live["server"].get("runtime").is_none(), "{prod}");
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let env = templates::env_example("acme", template, Backend::Postgres);
            for var in ["TOKIO_WORKER_THREADS=", "RUSTANGO_SERVE_RUNTIME="] {
                let line = env.contains(&format!("\n# {var}"));
                assert_eq!(line, !template.reads_settings(), "{var}: {env}");
                assert!(!env.contains(&format!("\n{var}")), "{var} is on: {env}");
            }
        }
    }

    /// Settings has no root keys, so a rendered tier with one fails to
    /// load under `RUSTANGO_CONFIG_STRICT`.
    #[test]
    fn config_templates_have_no_root_keys() {
        for backend in [Backend::Postgres, Backend::Sqlite, Backend::Mysql] {
            for (file, body) in [
                (
                    "default.toml",
                    templates::config_default_toml("acme", backend),
                ),
                ("dev", templates::config_dev_settings_toml("acme", backend)),
                (
                    "staging",
                    templates::config_staging_settings_toml("acme", backend),
                ),
                ("prod", templates::config_prod_settings_toml("acme")),
            ] {
                let tree: toml::Table = toml::from_str(&body).expect("rendered tier parses");
                let loose: Vec<_> = tree
                    .iter()
                    .filter(|(_, v)| !v.is_table())
                    .map(|(k, _)| k)
                    .collect();
                assert!(loose.is_empty(), "{backend:?} {file}: root keys {loose:?}");
            }
        }
    }

    /// No
    /// scaffold template may emit a yanked version literal.
    #[test]
    fn no_template_pins_yanked_version() {
        // Versions known to be yanked on crates.io (rustango-macros
        // ^0.23.0 was yanked, breaking `rustango = "0.23"` resolution).
        const YANKED: &[&str] = &["0.23"];
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let dep = template.rustango_dep(None, &[], DepName::Rustango);
            for ver in YANKED {
                let needle = format!("\"{ver}\"");
                assert!(
                    !dep.contains(&needle),
                    "template {template:?} pins yanked rustango v{ver}: `{dep}`"
                );
            }
        }
    }

    // ---- Dockerfile + cargo-watch rust service in scaffolder ----

    /// `Dockerfile.dev` emits a working rust toolchain image with
    /// `cargo-watch` preinstalled, the base of the hot-reload
    /// dev loop the docker-compose.yml expects.
    #[test]
    fn dockerfile_dev_emits_rust_toolchain_with_cargo_watch() {
        let body = templates::dockerfile_dev();
        assert!(
            body.contains("FROM rust:"),
            "Dockerfile.dev must base on a rust image, got `{body}`"
        );
        assert!(
            body.contains("cargo install cargo-watch"),
            "Dockerfile.dev must preinstall cargo-watch (powers the docker-compose.yml \
             hot-reload command), got `{body}`"
        );
        assert!(
            body.contains("WORKDIR /app"),
            "Dockerfile.dev must set WORKDIR /app to match docker-compose.yml's bind \
             mount target, got `{body}`"
        );
        assert!(
            body.contains("\n    && chown -R app:app /app /usr/local/cargo\nUSER app\n"),
            "Dockerfile.dev must not run as root, got `{body}`"
        );
    }

    /// Fullstack generates the admin helper and mounts it, names
    /// no driver pool, and puts it behind a login.
    #[test]
    fn fullstack_mounts_a_gated_driver_neutral_admin() {
        let urls = templates::urls_rs_for(Template::Fullstack, &[]);
        let main = templates::main_rs(Template::Fullstack, "demo");
        assert!(
            urls.contains("pub fn admin_router(pool: Pool, settings: &Settings)"),
            "{urls}"
        );
        assert!(urls.contains(".with_session_auth("), "{urls}");
        // `[admin] url_prefix` moves both the mount and the admin's links.
        assert!(
            urls.contains("admin::Builder::from_settings(pool, settings)"),
            "{urls}"
        );
        assert!(
            urls.contains("admin::Builder::settings_prefix(settings)"),
            "{urls}"
        );
        // One settings load per boot, shared by the server and the admin.
        assert_eq!(
            main.matches("Settings::load_from_env()").count(),
            1,
            "{main}"
        );
        assert!(!main.contains("with_settings_from_env"), "{main}");
        // A missing config/ warns and boots, as `with_settings_from_env` does.
        assert!(!main.contains("load_from_env()?"), "{main}");
        assert!(main.contains(".with_loaded_settings(loaded)"), "{main}");
        // The admin key survives a restart and fails closed on prod.
        // A missing prod key reaches main's `Error:` path, not a panic.
        assert!(urls.contains("try_load_session_secret_for_tier("), "{urls}");
        assert!(
            main.contains(".try_nest_with(urls::admin_prefix(&settings)"),
            "{main}"
        );
        assert!(!urls.contains("from_env_or_random"), "{urls}");
        // No verb may need DATABASE_URL before `Cli::run`.
        assert!(!main.contains("DATABASE_URL"), "{main}");
        for body in [&urls, &main] {
            for driver in ["PgPool", "SqlitePool", "MySqlPool"] {
                assert!(!body.contains(driver), "names {driver}: {body}");
            }
        }
    }

    fn holds_a_file(path: &Path) -> bool {
        if path.is_file() {
            return true;
        }
        fs::read_dir(path)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|e| holds_a_file(&e.path()))
    }

    /// The image carries the folders its engine reads, and
    /// every path it copies exists in a fresh project, or `docker build`
    /// fails. Only engine v1 (MariaDB) reads `system/migrations/`; the
    /// README says the same.
    #[test]
    fn image_ships_the_folders_of_its_engine() {
        for backend in ["postgres", "mysql", "sqlite", "mariadb"] {
            for template in ["api", "fullstack", "tenant"] {
                let root = env::temp_dir().join(format!(
                    "cargo_rustango_image_{backend}_{template}_{}",
                    process::id()
                ));
                let _ = fs::remove_dir_all(&root);
                let args =
                    parse(&["demo", "--template", template, "--backend", backend]).expect("args");
                write_project(&root, &args).expect("scaffold");
                let image = fs::read_to_string(root.join("Dockerfile")).expect("Dockerfile");
                let sources: Vec<&str> = image
                    .lines()
                    .filter_map(|l| l.strip_prefix("COPY "))
                    .filter(|l| !l.starts_with("--from") && !l.starts_with(". "))
                    .filter_map(|l| l.split_whitespace().next())
                    .collect();
                // git keeps no empty dir, so a fresh clone has only what holds a file.
                for src in &sources {
                    assert!(
                        holds_a_file(&root.join(src)),
                        "{backend} {template}: COPY {src} is missing from a clone"
                    );
                }
                let v1 = !args.backend.engine_v2();
                assert!(sources.contains(&"migrations"), "{backend}: {sources:?}");
                assert_eq!(
                    sources.contains(&"system"),
                    v1,
                    "{backend} {template}: system/ in the image: {sources:?}"
                );
                // Only engine v1 has a `migrate` that reads `system/`.
                assert_eq!(image.contains("`migrate`"), v1, "{backend}: {image}");
                let readme = fs::read_to_string(root.join("README.md")).expect("README");
                assert_eq!(
                    readme.contains("the image ships them"),
                    v1,
                    "{backend}: {readme}"
                );
                let _ = fs::remove_dir_all(&root);
            }
        }
    }

    /// The `Dockerfile` used to deploy, as opposed to `Dockerfile.dev`.
    /// The deploy image probes `/health`, so every template must mount it.
    #[test]
    fn every_template_mounts_the_dockerfile_health_path() {
        assert!(templates::dockerfile_prod(
            "myapp",
            Template::Fullstack,
            Backend::Postgres,
            Engine::V2
        )
        .contains("8080/health "));
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let main = templates::main_rs(template, "myapp");
            assert!(main.contains(".with_health()"), "{template:?}: {main}");
        }
    }

    /// The `docker run` line is for the project's own database.
    #[test]
    fn the_dockerfile_hint_fits_the_backend() {
        let hint = |b| templates::dockerfile_prod("myapp", Template::Fullstack, b, b.engine());
        let sqlite = hint(Backend::Sqlite);
        assert!(!sqlite.contains("DB_HOST"), "{sqlite}");
        assert!(
            sqlite.contains("-e DATABASE_URL='sqlite:///home/app/myapp.db?mode=rwc' \\\n"),
            "{sqlite}"
        );
        assert!(sqlite.contains("FEATURES=postgres,mimalloc"), "{sqlite}");
        assert!(hint(Backend::Mysql).contains("-e DB_DRIVER=mysql -e DB_HOST=..."));
        assert!(hint(Backend::Postgres).contains("8080:8080 -e DB_HOST=... -e DB_USER=... \\\n"));
    }

    #[test]
    fn dockerfile_builds_a_release_binary_and_drops_root() {
        let body =
            templates::dockerfile_prod("myapp", Template::Fullstack, Backend::Postgres, Engine::V2);
        assert!(
            body.contains("AS builder") && body.matches("FROM ").count() >= 2,
            "the deploy image must be multi-stage, or the toolchain ships with it: {body}"
        );
        assert!(
            body.contains("--release"),
            "a deploy image built at the debug profile is not a deploy image: {body}"
        );
        assert!(
            body.contains("--locked"),
            "a deploy image is exactly where an unnoticed dependency bump should fail \
             the build rather than ship: {body}"
        );
        assert!(
            body.contains("USER 10001"),
            "the runtime stage must drop root: {body}"
        );
        assert!(
            body.contains(r#"CMD ["myapp"]"#),
            "CMD must name the generated binary, got: {body}"
        );
        // Both stages must agree on libc: a bookworm-built binary will
        // not start on bullseye, and the failure is at run time.
        assert!(
            body.contains("rust:1-bookworm") && body.contains("debian:bookworm-slim"),
            "builder and runtime must share a Debian release: {body}"
        );
    }

    /// Examples made by `cargo rustango new` keep the scaffolder's current
    /// ignore files; regenerate them when a template changes.
    #[test]
    fn generated_examples_carry_the_current_ignore_files() {
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../rustango/examples");
        let mut checked = 0;
        for entry in std::fs::read_dir(&examples).expect("read examples") {
            let dir = entry.expect("entry").path();
            let readme = fs::read_to_string(dir.join("README.md")).unwrap_or_default();
            if !readme.contains("Generated with `cargo rustango new") {
                continue;
            }
            for (file, want) in [
                (".gitignore", templates::GITIGNORE),
                (".dockerignore", templates::DOCKERIGNORE),
            ] {
                let got = fs::read_to_string(dir.join(file)).unwrap_or_default();
                assert_eq!(got, want, "{} is stale", dir.join(file).display());
            }
            checked += 1;
        }
        assert!(checked > 0, "no generated example found");
    }

    /// Every `.env` variant holds secrets; only the template is committed.
    #[test]
    fn gitignore_excludes_env_variants_but_keeps_the_example() {
        let lines: Vec<&str> = templates::GITIGNORE.lines().collect();
        for needle in ["/.env", "/.env.*", "!/.env.example"] {
            assert!(
                lines.contains(&needle),
                "missing `{needle}`:\n{}",
                templates::GITIGNORE
            );
        }
    }

    /// `.dockerignore` decides what reaches the daemon at all. Without
    /// it `target/` (gigabytes) and `.env` (secrets) are uploaded on
    /// every build and land in the image.
    #[test]
    fn dockerignore_excludes_target_and_secrets() {
        let body = templates::DOCKERIGNORE;
        // `var/` holds the generated session keys and the MCP agent secret.
        for needle in ["target/", ".env", "*.db", ".git/", "\nvar/"] {
            assert!(
                body.contains(needle),
                "`.dockerignore` must exclude `{needle}`, got: {body}"
            );
        }
        assert!(
            body.contains("!.env.example"),
            "`.env.example` is the committed template and must survive the `.env` \
             exclusion, got: {body}"
        );
    }

    /// `docker-compose.yml` ships both postgres AND a rust service
    /// running `cargo watch -x run`, plus the three named cargo
    /// volumes that preserve incremental build state.
    #[test]
    fn docker_compose_bundles_rust_service_with_cargo_watch() {
        let body = templates::docker_compose("myapp", Backend::Postgres);
        // The Postgres service stays next to the rust one.
        assert!(body.contains("image: postgres:"), "{body}");
        assert!(body.contains("POSTGRES_DB: myapp_dev"), "{body}");
        // Rust half.
        assert!(body.contains("rust:"), "rust service block missing: {body}");
        assert!(
            body.contains("cargo watch -x run"),
            "rust service must run cargo-watch, got: {body}"
        );
        // Must be the DEV image specifically: the plain `Dockerfile` is
        // now the deployable one, which copies the source in and would
        // defeat the bind mount this service depends on.
        assert!(
            body.contains("dockerfile: Dockerfile.dev"),
            "rust service must build from Dockerfile.dev, got: {body}"
        );
        // Cargo cache volumes: without them every `up` rebuilds
        // from scratch.
        for vol in ["cargo-target", "cargo-registry", "cargo-git"] {
            assert!(
                body.contains(vol),
                "expected cargo cache volume `{vol}` in compose, got: {body}"
            );
        }
        // depends_on healthy postgres so rust doesn't start before DB.
        assert!(
            body.contains("depends_on:"),
            "rust service must depend on postgres being healthy, got: {body}"
        );
    }

    /// The welcome page is skipped, with a warning on every start, when
    /// the project's own router already routes `GET /`.
    #[test]
    fn no_main_template_mounts_welcome_over_its_own_root() {
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let main = templates::main_rs(template, "my_app");
            let routes_root = templates::urls_rs_for(template, &[]).contains(".route(\"/\",");
            assert!(
                !(routes_root && main.contains(".with_welcome()")),
                "template {template:?} routes `/` and also chains `.with_welcome()`"
            );
        }
    }

    /// Every template ships mimalloc on by default, behind a feature that
    /// drops it, and installs it only under that feature.
    #[test]
    fn templates_ship_mimalloc_behind_a_default_feature() {
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let main = templates::main_rs(template, "my_app");
            let gate = "#[cfg(feature = \"mimalloc\")]\n#[global_allocator]\nstatic GLOBAL: mimalloc::MiMalloc";
            assert!(main.contains(gate), "template {template:?}:\n{main}");
            assert!(main.find(gate) < main.find("fn main"), "{template:?}");
            let toml = templates::cargo_toml(
                "app",
                template,
                Backend::Postgres,
                &[],
                None,
                DepName::Rustango,
            );
            assert!(
                toml.contains(r#"mimalloc = { version = "0.1", optional = true }"#),
                "{toml}"
            );
            assert!(toml.contains(r#"mimalloc = ["dep:mimalloc"]"#), "{toml}");
        }
    }

    // ---- `--backend` and `--features` ----

    fn parse(argv: &[&str]) -> Result<NewArgs, String> {
        let owned: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
        parse_new_args(&owned, false)
    }

    /// `--backend` moves `default`, and only `default`. All three forwards
    /// stay so the project can still be built the other two ways.
    #[test]
    fn backend_picks_the_default_feature_only() {
        for (flag, feature) in [
            ("postgres", "postgres"),
            ("sqlite", "sqlite"),
            ("mysql", "mysql"),
            ("pg", "postgres"),
            ("mariadb", "mysql"),
        ] {
            let args = parse(&["app", "--backend", flag]).expect(flag);
            let toml = templates::cargo_toml(
                "app",
                args.template,
                args.backend,
                &[],
                None,
                DepName::Rustango,
            );
            assert!(
                toml.contains(&format!(r#"default = ["{feature}", "mimalloc"]"#)),
                "--backend {flag} should default to {feature}:\n{toml}"
            );
            for other in ["postgres", "sqlite", "mysql"] {
                assert!(
                    toml.contains(&format!(r#"{other} = ["rustango/{other}"]"#)),
                    "the `{other}` forward must survive --backend {flag}:\n{toml}"
                );
            }
        }
    }

    /// A project that gets `uploads` names axum's `multipart` itself, so its
    /// `Multipart` handlers do not build only through rustango's features.
    #[test]
    fn axum_gets_multipart_only_with_uploads() {
        let axum_features = |template: &str, extra: &[&str]| {
            let args = parse(&["app", "--template", template]).expect(template);
            let extra: Vec<String> = extra.iter().map(|f| (*f).to_owned()).collect();
            let toml =
                templates::cargo_toml("app", args.template, args.backend, &extra, None, args.dep);
            let parsed: toml::Table = toml.parse().expect("valid TOML");
            parsed["dependencies"]["axum"]["features"]
                .as_array()
                .expect("features")
                .iter()
                .filter_map(|f| f.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let has = |f: Vec<String>| f.iter().any(|f| f == "multipart");
        assert!(has(axum_features("fullstack", &[])));
        assert!(has(axum_features("tenant", &[])));
        assert!(has(axum_features("api", &["uploads"])));
        assert!(!has(axum_features("api", &[])));
    }

    #[test]
    fn backend_accepts_both_flag_forms() {
        for argv in [
            vec!["app", "--backend", "sqlite"],
            vec!["app", "--backend=sqlite"],
            vec!["app", "-b", "sqlite"],
            vec!["app", "-b=sqlite"],
        ] {
            let args = parse(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(args.backend, Backend::Sqlite, "{argv:?}");
        }
        assert!(parse(&["app", "--backend", "oracle"]).is_err());
    }

    /// Comma-separated, space-separated, and repeated all mean the same thing
    /// and a feature named twice lands once.
    #[test]
    fn features_accumulate_without_duplicates() {
        for argv in [
            vec!["app", "--features", "csrf,sso"],
            vec!["app", "--features=csrf,sso"],
            vec!["app", "--features", "csrf sso"],
            vec!["app", "-F", "csrf", "-F", "sso"],
            vec!["app", "--features", "csrf,sso,csrf"],
        ] {
            let args = parse(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(args.features, vec!["csrf", "sso"], "{argv:?}");
        }
    }

    /// Extras join the template's own list rather than replacing it.
    #[test]
    fn features_extend_the_template_list() {
        let args = parse(&["app", "--template", "tenant", "--features", "csrf"]).expect("parse");
        let dep = args.template.rustango_dep(None, &args.features, args.dep);
        assert!(
            dep.contains(r#"features = ["batteries", "tenancy", "csrf"]"#),
            "extras must append to the template's own: {dep}"
        );
    }

    /// `--features tenancy` alone gets the tenant `main.rs`, which serves it.
    #[test]
    fn tenancy_feature_picks_the_tenant_template() {
        let args = parse(&["app", "--features", "tenancy"]).expect("parse");
        assert_eq!(args.template, Template::Tenant);
        let main = templates::main_rs_for(args.template, "app", &args.features);
        assert!(main.contains(".tenancy()"), "{main}");
    }

    /// Another template's `main.rs` never calls `.tenancy()`: refuse, name the fix.
    #[test]
    fn tenancy_feature_refuses_other_templates() {
        for template in ["fullstack", "api"] {
            let err = parse(&["app", "-t", template, "--features", "tenancy"]).expect_err(template);
            assert!(err.contains("--template tenant"), "{template}: {err}");
        }
        parse(&["app", "-t", "tenant", "--features", "tenancy"]).expect("tenant has it");
    }

    /// A backend named in `--features` would pin `rustango/<backend>` past
    /// the project's own `[features]` switch.
    #[test]
    fn features_rejects_backends_and_points_at_the_flag() {
        for backend in ["postgres", "sqlite", "mysql"] {
            let err = parse(&["app", "--features", backend]).expect_err(backend);
            assert!(
                err.contains(&format!("--backend {backend}")),
                "should redirect to --backend: {err}"
            );
        }
    }

    /// With no `--template`, the wizard picks it later; a feature only that
    /// template has must not be refused against the default first.
    #[test]
    fn features_wait_for_the_wizards_template() {
        let argv: Vec<String> = ["shop", "-i", "--features", "manage"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let mut flags = parse_new_flags(&argv, true).expect("not checked yet");
        flags.template = Some(Template::Api);
        let args = flags.resolve();
        validate_features(&args.features, args.template).expect("api has manage");
    }

    /// Caught at parse time, where the message can name the flag, not at
    /// dependency resolution, where it names the framework.
    #[test]
    fn features_rejects_unknown_names() {
        let err = parse(&["app", "--features", "cache-redis,nosuchthing"]).expect_err("unknown");
        assert!(err.contains("nosuchthing"), "{err}");
        assert!(
            err.contains("cache-redis"),
            "should list what is valid: {err}"
        );
        // A feature the template already turns on is a harmless no-op.
        assert!(parse(&["app", "--features", "batteries"]).is_ok());
    }

    /// Four names pass the identifier check and then produce a manifest
    /// cargo refuses to load: "the binary target name `build` is
    /// forbidden". Refused before anything is written.
    #[test]
    fn names_cargo_forbids_as_a_binary_target_are_refused() {
        for n in ["build", "deps", "examples", "incremental"] {
            let err = validate_name(n).expect_err(n);
            assert!(err.contains(n), "should name it: {err}");
            assert!(
                err.contains("binary target"),
                "should say why cargo objects: {err}"
            );
        }
        // Not reserved: these load fine, so they stay accepted.
        for n in ["myblog", "test", "crate_thing", "my-type"] {
            validate_name(n).unwrap_or_else(|e| panic!("{n} should be allowed: {e}"));
        }
    }

    /// `use type::urls` does not parse and a crate named `std` breaks the
    /// prelude, so the generated project would not build.
    #[test]
    fn keywords_and_builtin_crate_names_are_refused() {
        for n in [
            "type", "match", "self", "super", "crate", "std", "core", "async",
        ] {
            let err = validate_name(n).expect_err(n);
            assert!(err.contains("keyword"), "{n}: {err}");
        }
    }

    /// `--alias rgo` renames the dependency and every path and attribute the
    /// generated Rust names it by, and nothing that only spells the word.
    #[test]
    fn alias_rgo_renames_the_dependency_and_the_code() {
        let args = parse(&["app", "--template", "tenant", "--alias", "rgo"]).expect("parse");
        assert_eq!(args.dep, DepName::Rgo);
        let toml = templates::cargo_toml("app", args.template, args.backend, &[], None, args.dep);
        let parsed: toml::Table = toml.parse().expect("valid TOML");
        let dep = &parsed["dependencies"]["rgo"];
        assert_eq!(dep["package"].as_str(), Some("rustango"), "{toml}");
        assert!(parsed["dependencies"].get("rustango").is_none(), "{toml}");
        assert_eq!(
            parsed["features"]["postgres"][0].as_str(),
            Some("rgo/postgres")
        );

        let models = args.dep.apply(&templates::models_rs(args.template));
        assert!(models.contains("#[rgo(table = \"item\""), "{models}");
        assert!(models.contains("#[rgo(primary_key)]"), "{models}");
        assert!(models.contains("use rgo::prelude::*;"), "{models}");
        let main = args
            .dep
            .apply(&templates::main_rs_for(args.template, "app", &[]));
        assert!(
            main.contains("#[rgo::main]") && main.contains("rgo::manage::Cli"),
            "{main}"
        );
        let urls = args
            .dep
            .apply(&templates::urls_rs_for(Template::Fullstack, &[]));
        for src in [&models, &main, &urls] {
            assert!(
                !src.contains("rustango::") && !src.contains("#[rustango("),
                "{src}"
            );
        }
        // A file name and prose keep the word.
        assert!(urls.contains("./var/.rustango_session.key"), "{urls}");
        assert_eq!(
            DepName::Rgo.apply("cargo-rustango new"),
            "cargo-rustango new"
        );
        // The default changes nothing.
        let plain = templates::models_rs(Template::Fullstack);
        assert_eq!(DepName::Rustango.apply(&plain), plain);
    }

    #[test]
    fn alias_takes_only_rgo_and_refuses_a_clashing_name() {
        assert_eq!(
            parse(&["app", "--alias=rgo"]).expect("equals form").dep,
            DepName::Rgo
        );
        assert!(parse(&["app", "--alias", "orm"]).is_err());
        assert!(parse(&["app", "--alias"]).is_err());
        assert!(validate_alias("rgo", DepName::Rgo).is_err());
        assert!(validate_alias("rgo", DepName::Rustango).is_ok());
    }

    /// A `#123` means nothing in the user's project. A colour such as
    /// `#2c6fb0` or `#333` in CSS is no reference.
    #[test]
    fn generated_files_name_no_issue_of_ours() {
        fn issue_refs(body: &str) -> Vec<&str> {
            body.lines()
                .filter(|l| {
                    l.split('#').skip(1).any(|rest| {
                        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                        let after = rest[digits..].chars().next();
                        (3..=5).contains(&digits)
                            && !after.is_some_and(|c| c.is_alphanumeric() || c == ';')
                    })
                })
                .collect()
        }
        assert_eq!(issue_refs("ok (#1309).\n#2c6fb0 #333; # 123\n#77").len(), 1);

        let work = env::temp_dir().join(format!("rustango-refs-{}", process::id()));
        let _ = fs::remove_dir_all(&work);
        for (label, template, _) in wizard::TEMPLATES {
            for (backend_label, backend, _) in wizard::BACKENDS {
                let root = work.join(format!("{label}-{backend_label}"));
                fs::create_dir_all(&root).unwrap();
                let args = ["app".to_owned()];
                let mut args = parse_new_args(&args, false).unwrap();
                (args.template, args.backend) = (*template, *backend);
                write_project(&root, &args).unwrap();
                let mut dirs = vec![root];
                while let Some(dir) = dirs.pop() {
                    for entry in fs::read_dir(dir).unwrap() {
                        let path = entry.unwrap().path();
                        if path.is_dir() {
                            dirs.push(path);
                        } else if let Ok(body) = fs::read_to_string(&path) {
                            let refs = issue_refs(&body);
                            assert!(refs.is_empty(), "{}: {refs:?}", path.display());
                        }
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&work);
    }

    /// `--rustango-path` is data, not TOML: backslashes and quotes must
    /// survive into a manifest cargo can read.
    #[test]
    fn rustango_path_round_trips_through_cargo_toml() {
        for path in [
            r"..\a\b",
            r"C:\Users\dev\rustango",
            r#"dir "q"/x"#,
            "tab\there",
            "new\nline",
            "del\u{7f}ete",
        ] {
            let toml = templates::cargo_toml(
                "app",
                Template::Api,
                Backend::Sqlite,
                &[],
                Some(path),
                DepName::Rustango,
            );
            let doc: toml::Table = toml::from_str(&toml)
                .unwrap_or_else(|e| panic!("{path:?} broke Cargo.toml: {e}\n{toml}"));
            assert_eq!(doc["dependencies"]["rustango"]["path"].as_str(), Some(path));
        }
    }

    /// A project named like one of its own dependencies does not build, so
    /// every name the generated manifest depends on is refused.
    #[test]
    fn names_of_template_dependencies_are_refused() {
        let jobs = vec!["jobs".to_owned()];
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let toml = templates::cargo_toml(
                "app",
                template,
                Backend::Postgres,
                &jobs,
                None,
                DepName::Rustango,
            );
            let doc: toml::Table = toml::from_str(&toml).expect("Cargo.toml parses");
            for table in ["dependencies", "dev-dependencies"] {
                for dep in doc[table].as_table().expect(table).keys() {
                    for n in [dep.clone(), dep.replace('-', "_")] {
                        let err = validate_name(&n).expect_err(&n);
                        assert!(err.contains("depends on"), "{n}: {err}");
                    }
                }
            }
        }
    }

    /// The compose DB uses a published password, so its port stays on
    /// loopback.
    #[test]
    fn compose_binds_the_database_to_loopback() {
        for (backend, port) in [(Backend::Postgres, "5432"), (Backend::Mysql, "3306")] {
            let compose = templates::docker_compose("app", backend);
            let published: Vec<&str> = compose
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with("- \"") && l.ends_with(&format!(":{port}\"")))
                .collect();
            assert!(!published.is_empty(), "{backend:?}:\n{compose}");
            for line in published {
                assert!(line.starts_with("- \"127.0.0.1:"), "{backend:?}: {line}");
            }
        }
    }

    /// `.env.example` must not ship a `RUSTANGO_SESSION_SECRET` value: a
    /// placeholder is not valid base64, so outside prod it falls back to
    /// the ./var key and the project looks configured when it is not.
    #[test]
    fn the_env_template_ships_no_live_session_secret() {
        let env = templates::env_example("app", Template::Tenant, Backend::Postgres);
        for line in env.lines() {
            let t = line.trim();
            assert!(
                !(t.starts_with("RUSTANGO_SESSION_SECRET=")
                    && t.len() > "RUSTANGO_SESSION_SECRET=".len()),
                "an uncommented placeholder secret would not be used: {t}"
            );
        }
        assert!(
            env.contains("openssl rand -base64 32"),
            "it should still say how to make a real one:\n{env}"
        );
    }

    /// The prod image's header names the two keys the prod tier needs.
    #[test]
    fn the_prod_dockerfile_names_the_required_keys() {
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let docker = templates::dockerfile_prod("app", template, Backend::Postgres, Engine::V2);
            // The api template mounts no session.
            let sessions = template != Template::Api;
            assert_eq!(
                docker.contains("RUSTANGO_SESSION_SECRET"),
                sessions,
                "{docker}"
            );
            assert!(docker.contains("-e RUSTANGO_SECRET_KEY="), "{docker}");
            assert_eq!(
                docker.contains("RUSTANGO_TENANT_ROLE_SECRET"),
                template == Template::Tenant,
                "{docker}"
            );
        }
    }

    /// Only a tenant project's `.env.example` names the apex and the reseal command.
    #[test]
    fn only_the_tenant_env_template_carries_tenancy_vars() {
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let env = templates::env_example("app", template, Backend::Postgres);
            let tenant = template == Template::Tenant;
            assert_eq!(env.contains("RUSTANGO_APEX_DOMAIN"), tenant, "{env}");
            assert_eq!(env.contains("reseal-tenant-secrets"), tenant, "{env}");
            assert_eq!(env.contains("RUSTANGO_TENANT_ROLE_SECRET"), tenant, "{env}");
            // Tenant links name the dev server's port.
            assert_eq!(env.contains("RUSTANGO_TENANT_PORT=8080"), tenant, "{env}");
        }
    }

    /// The flags shape more than `Cargo.toml`: a project generated for one
    /// backend must not tell the user to connect to another.
    #[test]
    fn backend_reaches_env_compose_and_settings() {
        let name = "app";
        for (backend, needle) in [
            (Backend::Postgres, "postgres"),
            (Backend::Mysql, "mysql"),
            (Backend::Sqlite, "sqlite"),
        ] {
            let env = templates::env_example(name, Template::DEFAULT, backend);
            let driver = format!("\nDB_DRIVER={needle}\n");
            assert!(env.contains(&driver), "{backend:?} .env.example: {env}");
            assert!(!env.contains("\nDATABASE_URL="), "one style only: {env}");
            let dev = templates::config_dev_settings_toml(name, backend);
            let tree: toml::Table = toml::from_str(&dev).expect("dev tier parses");
            assert_eq!(tree["database"]["driver"].as_str(), Some(needle), "{dev}");
            assert!(tree["database"].get("url").is_none(), "{dev}");
            assert_eq!(
                tree["database"].get("host").and_then(toml::Value::as_str),
                backend.service().map(|_| "localhost"),
                "{dev}"
            );
        }
        // SQLite is a file: compose must not invent a server for it.
        let lite = templates::docker_compose(name, Backend::Sqlite);
        assert!(!lite.contains("image: "), "no db image for sqlite:\n{lite}");
        assert!(
            !lite.contains("depends_on:"),
            "nothing to depend on:\n{lite}"
        );
        assert!(lite.contains("rust:"), "the dev container stays:\n{lite}");

        let my = templates::docker_compose(name, Backend::Mysql);
        assert!(my.contains("image: mysql:8"), "{my}");
        assert!(my.contains("MYSQL_DATABASE: app_dev"), "{my}");
        // The stock `_ai_ci` default ignores case.
        assert!(my.contains("--collation-server=utf8mb4_0900_as_cs"), "{my}");
        assert!(my.contains("depends_on:"), "{my}");
    }

    /// `--backend mariadb` runs MariaDB in dev, not MySQL 8, and the README
    /// says the project stays on engine v1.
    #[test]
    fn mariadb_gets_its_own_dev_stack() {
        let b = Backend::parse("mariadb").unwrap();
        assert_eq!(b.feature(), "mysql");
        let compose = templates::docker_compose("app", b);
        assert!(compose.contains("image: mariadb:11.4"), "{compose}");
        assert!(compose.contains("utf8mb4_uca1400_as_cs"), "{compose}");
        assert!(
            !compose.contains("mysql:8") && !compose.contains("0900"),
            "{compose}"
        );
        let env = templates::env_example("app", Template::DEFAULT, b);
        assert!(
            env.contains("\nDB_DRIVER=mysql\nDB_HOST=mariadb\nDB_PORT=3306\n"),
            "{env}"
        );
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let readme = templates::readme("app", template, b);
            assert!(readme.contains("backend `mariadb`"), "{readme}");
            assert!(readme.contains("engine v1"), "{readme}");
        }
    }

    /// `.env.example` defaults must work out-of-box for `docker
    /// compose up -d` (host = `postgres`). Users running cargo on the
    /// host set `DB_HOST=localhost`.
    #[test]
    fn env_example_defaults_to_docker_friendly_values() {
        let body = templates::env_example("myapp", Template::DEFAULT, Backend::Postgres);
        assert!(
            body.contains("\nDB_HOST=postgres\nDB_PORT=5432\n"),
            "DB_HOST must default to `postgres` (compose service name), \
             got: {body}"
        );
    }

    /// `.env` must not set `RUSTANGO_BIND`: it beats the dev tier's
    /// `127.0.0.1`. Only the container binds all interfaces, and compose
    /// publishes it on loopback.
    #[test]
    fn only_the_container_binds_all_interfaces() {
        for backend in [Backend::Postgres, Backend::Mysql, Backend::Sqlite] {
            let env = templates::env_example("myapp", Template::DEFAULT, backend);
            assert!(
                !env.lines().any(|l| l.starts_with("RUSTANGO_BIND=")),
                "{env}"
            );
            let compose = templates::docker_compose("myapp", backend);
            assert!(compose.contains("RUSTANGO_BIND: 0.0.0.0:8080"), "{compose}");
            assert!(compose.contains("\"127.0.0.1:8080:8080\""), "{compose}");
            assert!(!compose.contains("- \"8080:8080\""), "{compose}");
        }
    }

    /// `[admin]` and `[brand]` reach the generated admin.
    #[test]
    fn fullstack_admin_reads_settings() {
        let urls = templates::urls_rs_for(Template::Fullstack, &[]);
        assert!(
            urls.contains("admin::Builder::from_settings(pool, settings)"),
            "{urls}"
        );
        // A config that fails to load must not drop `[admin]` restrictions:
        // `with_loaded_settings` makes `run` refuse it before the admin is built.
        let main = templates::main_rs(Template::Fullstack, "demo");
        assert!(main.contains(".with_loaded_settings(loaded)"), "{main}");
    }

    /// `--features csrf` mounts the layer; every template shows where the
    /// proxy list goes.
    #[test]
    fn main_rs_wires_csrf_and_shows_trusted_proxies() {
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            let plain = templates::main_rs_for(template, "myapp", &[]);
            assert!(!plain.contains(".with_csrf()"), "{template:?}: {plain}");
            assert!(
                plain.contains(".with_trusted_proxies("),
                "{template:?}: {plain}"
            );
            let csrf = templates::main_rs_for(template, "myapp", &["csrf".to_owned()]);
            assert!(
                csrf.contains("\n        .with_csrf()"),
                "{template:?}: {csrf}"
            );
        }
    }

    /// `--features mcp` mounts the settings-aware, agent-authed router on
    /// the tenant template, inside `urls::api()`.
    #[test]
    fn mcp_feature_mounts_the_router() {
        let mcp = ["mcp".to_owned()];
        let tenant = templates::urls_rs_for(Template::Tenant, &mcp);
        assert!(
            tenant.contains("rustango::mcp::secure_tenant_router_from_settings(&mcp)"),
            "{tenant}"
        );
        // `startapp` merges after the last `Router::new()`: it must stay in `api()`.
        assert_eq!(tenant.matches("Router::new()").count(), 1, "{tenant}");
        let main = templates::main_rs_for(Template::Tenant, "myapp", &mcp);
        assert!(!main.contains("mcp"), "{main}");
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            assert!(!templates::urls_rs_for(template, &[]).contains("mcp"));
            assert!(!templates::main_rs_for(template, "myapp", &[]).contains("mcp"));
        }
    }

    /// A single-database `/mcp` could only refuse tool calls: agents live
    /// in tenant databases. So `mcp` is offered on the tenant template only.
    #[test]
    fn mcp_is_refused_off_the_tenant_template() {
        let mcp = ["mcp".to_owned()];
        for template in [Template::Api, Template::Fullstack] {
            let err = validate_features(&mcp, template).unwrap_err();
            assert!(err.contains("--template tenant"), "{err}");
            assert!(!template.offers("mcp"));
        }
        validate_features(&mcp, Template::Tenant).unwrap();
        assert!(Template::Tenant.offers("mcp") && Template::Api.offers("csrf"));
    }

    /// The index links the admin only where one is mounted, at the prefix
    /// `main.rs` nests it under rather than a fixed `/admin`.
    #[test]
    fn the_index_links_the_admin_where_it_is_mounted() {
        let views = templates::views_rs(Template::Fullstack);
        assert!(views.contains(".admin(ADMIN_PREFIX.as_str())"), "{views}");
        assert!(views.contains("crate::urls::admin_prefix("), "{views}");
        assert!(!views.contains("\"/admin\""), "{views}");
        let api = templates::views_rs(Template::Api);
        assert!(!api.contains("admin"), "{api}");
        let tenant = templates::views_rs(Template::Tenant);
        assert!(tenant.contains(".admin(\"/admin\")"), "{tenant}");
    }

    /// The next steps paste into PowerShell 5.1: no `<placeholder>`, no `&&`.
    #[test]
    fn next_steps_are_shell_neutral() {
        for template in [Template::Api, Template::Fullstack, Template::Tenant] {
            for backend in [Backend::Postgres, Backend::Sqlite, Backend::Mysql] {
                let steps = templates::next_steps("myapp", template, backend);
                assert!(!steps.contains('<') && !steps.contains("&&"), "{steps}");
            }
        }
    }

    /// The tenant README says where the dev secret key comes from.
    #[test]
    fn tenant_readme_names_the_dev_key_file() {
        let readme = templates::readme("myapp", Template::Tenant, Backend::Sqlite);
        assert!(readme.contains("var/.rustango_secret.key"), "{readme}");
        assert!(
            !readme.contains("needs `RUSTANGO_SECRET_KEY` in `.env`"),
            "{readme}"
        );
    }

    /// The printed steps run cargo on the host: `DB_HOST` is `localhost`,
    /// and compose starts only the database, so 8080 stays free.
    #[test]
    fn next_steps_run_cargo_on_the_host() {
        for backend in [Backend::Postgres, Backend::Mysql, Backend::Sqlite] {
            let steps = templates::next_steps("myapp", Template::Fullstack, backend);
            assert!(steps.contains("cp .env.example .env"), "{steps}");
            assert!(
                !steps.lines().any(|l| l.trim_end() == "docker compose up -d"
                    || l.contains("docker compose up -d ") && !l.contains("--no-deps")),
                "compose would start the rust service on 8080:\n{steps}"
            );
            match backend.service() {
                Some(svc) => {
                    assert!(
                        steps.contains(&format!("docker compose up -d --no-deps {svc}")),
                        "{steps}"
                    );
                    assert!(steps.contains("set `DB_HOST=localhost`"), "{steps}");
                }
                None => assert!(!steps.contains("docker compose"), "{steps}"),
            }
            let readme = templates::readme("myapp", Template::Fullstack, backend);
            let host = steps.strip_prefix("cd myapp\n").expect("starts with cd");
            assert!(readme.contains(host), "README path B drifted:\n{readme}");
        }
    }

    /// The bare admin lets only superusers in, so every hint that makes the
    /// first account must make a superuser.
    #[test]
    fn create_admin_hints_make_a_superuser() {
        let main = templates::main_rs(Template::Fullstack, "myapp");
        let urls = templates::urls_rs_for(Template::Fullstack, &[]);
        let readme = templates::readme("myapp", Template::Fullstack, Backend::Postgres);
        let steps = templates::next_steps("myapp", Template::Fullstack, Backend::Postgres);
        for (file, body) in [
            ("main", &main),
            ("urls", &urls),
            ("readme", &readme),
            ("steps", &steps),
        ] {
            let hints: Vec<&str> = body
                .lines()
                .filter(|l| l.contains("create-admin"))
                .collect();
            assert!(
                !hints.is_empty(),
                "{file} names no create-admin step:\n{body}"
            );
            for line in hints {
                assert!(line.contains("--superuser"), "{file}: `{line}`");
            }
        }
        for template in [Template::Api, Template::Tenant] {
            let steps = templates::next_steps("myapp", template, Backend::Postgres);
            assert!(!steps.contains("create-admin"), "{template:?}: {steps}");
        }
    }

    /// The tenant console lets only operators in: both paths make one.
    #[test]
    fn tenant_template_steps_create_an_operator() {
        for backend in [Backend::Postgres, Backend::Sqlite, Backend::Mysql] {
            let steps = templates::next_steps("myapp", Template::Tenant, backend);
            assert!(
                steps.contains("cargo run -- create-operator ops"),
                "{steps}"
            );
            let readme = templates::readme("myapp", Template::Tenant, backend);
            assert!(
                readme.contains("docker compose run --rm rust cargo run -- create-operator"),
                "{readme}"
            );
            assert!(
                readme.contains("cargo run -- create-operator ops"),
                "{readme}"
            );
        }
    }

    /// The SQLite server dir must be absolute and exist, and SQLite
    /// tenants need database mode: the README's steps must work as typed.
    #[test]
    fn tenant_sqlite_readme_server_steps_work_as_typed() {
        let readme = templates::readme("myapp", Template::Tenant, Backend::Sqlite);
        for step in [
            "mkdir -p var/tenants",
            "cargo run -- add-db-server files --sqlite-dir \"$PWD/var/tenants\"",
            "cargo run -- create-tenant <slug> --mode database --server files",
        ] {
            assert!(readme.contains(step), "missing `{step}`:\n{readme}");
        }
    }

    /// `rust-toolchain.toml` names `stable`, which the `rust:1` images do not
    /// install under that name; pin both images to their own toolchain.
    #[test]
    fn images_use_their_own_toolchain() {
        for body in [
            templates::dockerfile_dev().to_owned(),
            templates::dockerfile_prod("myapp", Template::Fullstack, Backend::Postgres, Engine::V2),
        ] {
            assert!(
                body.contains("ENV RUSTUP_TOOLCHAIN=$RUST_VERSION"),
                "{body}"
            );
        }
    }

    /// A fresh project has no `Cargo.lock` until cargo runs once.
    #[test]
    fn dockerfile_locks_only_when_a_lockfile_exists() {
        let body =
            templates::dockerfile_prod("myapp", Template::Fullstack, Backend::Postgres, Engine::V2);
        assert!(!body.contains("flags=\"--release --locked\""), "{body}");
        assert!(
            body.contains("if [ -f Cargo.lock ]; then flags=\"$flags --locked\"; fi"),
            "{body}"
        );
    }

    /// The steps use the verbs of the project's engine: v2, which ships its
    /// first migration, or v1 on MariaDB, which makes it before applying it.
    #[test]
    fn readme_applies_migrations_with_its_engines_verbs() {
        for backend in [
            Backend::Postgres,
            Backend::Sqlite,
            Backend::Mysql,
            Backend::Mariadb,
        ] {
            let (make, apply, other) = if backend.engine_v2() {
                ("dbmigrate make", "dbmigrate apply", "makemigrations")
            } else {
                ("makemigrations", "migrate", "dbmigrate")
            };
            for template in [Template::Fullstack, Template::Tenant] {
                let readme = templates::readme("myapp", template, backend);
                let steps = templates::next_steps("myapp", template, backend);
                for text in [&readme, &steps] {
                    let applies: Vec<&str> = text
                        .lines()
                        .filter(|l| l.contains(&format!("cargo run -- {apply}")))
                        .collect();
                    assert!(!applies.is_empty(), "{backend:?}: no `{apply}`:\n{text}");
                    if backend.engine_v2() {
                        let made = steps.contains(make);
                        assert!(!made, "nothing to make yet:\n{steps}");
                    }
                    // A prose line naming both, in order, counts.
                    for line in applies
                        .into_iter()
                        .filter(|l| !backend.engine_v2() && !l.contains(make))
                    {
                        let at = text.find(line).unwrap();
                        assert!(
                            text[..at].lines().last().unwrap_or("").contains(make),
                            "`{line}` must follow `{make}`:\n{text}"
                        );
                    }
                    let wrong = text.lines().find(|l| {
                        l.contains(&format!("cargo run -- {other}"))
                            || (backend.engine_v2() && l.contains("cargo run -- migrate"))
                    });
                    assert!(wrong.is_none(), "{backend:?}: {wrong:?}\n{text}");
                }
            }
        }
    }

    /// A new project starts on engine v2 with its first migration in
    /// `migrations/`; a MariaDB one stays on engine v1 with none.
    #[test]
    fn new_projects_start_on_engine_v2_except_mariadb() {
        let first = templates::FIRST_MIGRATION;
        assert!(first.contains(r#""engine": 2"#), "{first}");
        assert!(first.contains(r#""id": "0001_initial""#), "{first}");
        for (backend, v2) in [
            ("postgres", true),
            ("sqlite", true),
            ("mysql", true),
            ("mariadb", false),
        ] {
            for template in ["api", "fullstack", "tenant"] {
                let root = env::temp_dir().join(format!(
                    "cargo_rustango_v2_{backend}_{template}_{}",
                    process::id()
                ));
                let _ = fs::remove_dir_all(&root);
                let args =
                    parse(&["demo", "--template", template, "--backend", backend]).expect("args");
                write_project(&root, &args).expect("scaffold");
                let shipped = fs::read_to_string(root.join(templates::FIRST_MIGRATION_PATH));
                assert_eq!(shipped.is_ok(), v2, "{backend} {template}");
                if let Ok(body) = shipped {
                    assert_eq!(body, templates::FIRST_MIGRATION);
                } else {
                    assert!(root.join("migrations/.gitkeep").is_file());
                }
                let _ = fs::remove_dir_all(&root);
            }
        }
    }
}
