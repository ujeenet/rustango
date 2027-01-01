//! Project scaffolder: lay out a new app module from a template.
//!
//! [`startapp`] writes an app module into a project's `src/` tree:
//!
//! ```text
//! src/<app>/
//!   mod.rs       re-exports models / views / urls
//!   models.rs    #[derive(Model)] structs (admin-visible automatically)
//!   views.rs     request handlers ("views")
//!   urls.rs      Router builder mapping paths → views
//! ```
//!
//! Safe to re-run: an existing file is listed in
//! [`StartAppReport::skipped`] and left alone. Parent directories are
//! created as needed.
//!
//! Set `manage_bin` to also write `src/bin/manage.rs`. Use
//! [`SINGLE_TENANT_MANAGE_BIN`] for a plain `Cli`; `crate::tenancy`
//! ships a tenancy-aware template of its own.

use super::ProjectEngine;
use std::fs;
use std::path::{Path, PathBuf};

use super::error::MigrateError;
use crate::core::{inventory, ModelEntry};

/// Options for [`startapp`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct StartAppOptions {
    /// App module name, which becomes the `<base>/<app_name>/`
    /// directory. Must be a valid Rust identifier. See
    /// [`Self::base_dir`] for `<base>`.
    pub app_name: String,
    /// When `Some`, also write `<base>/bin/manage.rs` with this body,
    /// unless that file already exists.
    pub manage_bin: Option<&'static str>,
    /// Directory the app lands in, relative to `project_root`.
    /// `None` means `src/`. Set it for an unusual layout, such as an
    /// in-tree example or a workspace member with no `src/` parent.
    pub base_dir: Option<PathBuf>,
    /// Crate name to write into the generated `use ...` lines.
    /// `None` reads Cargo.toml: a dependency renamed from `rustango`
    /// (`rgo = { package = "rustango", .. }`) moves every path to it,
    /// and `rgo` the `#[rustango(...)]` attributes too.
    ///
    /// When set, only `use` paths change.
    pub crate_root: Option<String>,
}

with_setters!(StartAppOptions {
    with_app_name => app_name: String,
    with_manage_bin => manage_bin: Option<&'static str>,
    with_base_dir => base_dir: Option<PathBuf>,
    with_crate_root => crate_root: Option<String>,
});

/// Outcome of [`startapp`]: which files were written and which were
/// skipped because they already existed.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct StartAppReport {
    /// Paths, relative to `project_root`, that were newly written.
    pub written: Vec<String>,
    /// Paths that already existed and were left alone.
    pub skipped: Vec<String>,
    /// Existing files edited in place to register the new app.
    pub patched: Vec<String>,
    /// Files the scaffolder could not patch safely, because their
    /// layout does not match the expected shape. The CLI prints
    /// these with an "add this manually" hint.
    pub manual_steps: Vec<String>,
}

/// What to run after `startapp`, in the verbs of the project's migrations
/// engine: it registers the module itself, or lists that edit as a manual
/// step. One command per line: PowerShell 5.1 has no `&&`.
/// On engine v2 the app's tables go into `migrations/`, the folder a
/// scaffolded image ships.
pub(crate) fn startapp_next(project_root: &Path) -> Vec<String> {
    let migrations = project_root.join("migrations");
    match ProjectEngine::of_project(&migrations) {
        Ok(ProjectEngine::V2 { .. }) => vec![
            "cargo run -- dbmigrate make".to_owned(),
            "cargo run -- dbmigrate apply".to_owned(),
        ],
        _ => vec![
            "cargo run -- makemigrations".to_owned(),
            "cargo run -- migrate".to_owned(),
        ],
    }
}

/// Write an app module into `project_root/src/<app>/`.
///
/// `project_root` is usually the directory holding `Cargo.toml`. This
/// function never reads or edits `Cargo.toml`.
///
/// # Errors
/// Returns [`MigrateError::Validation`] for an invalid app name,
/// or [`MigrateError::Io`] for any filesystem failure.
pub fn startapp(
    project_root: &Path,
    opts: &StartAppOptions,
) -> Result<StartAppReport, MigrateError> {
    validate_app_name(&opts.app_name)?;

    let mut report = StartAppReport::default();
    let base_dir = opts
        .base_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("src"));
    let base_label = slash_path(&base_dir);
    let app_dir = project_root.join(&base_dir).join(&opts.app_name);
    if !app_dir.exists() {
        fs::create_dir_all(&app_dir)?;
    }

    let mod_body = render_mod_template(&opts.app_name);
    // Crate root for the generated `use ...` paths.
    let crate_root = opts.crate_root.as_deref().unwrap_or("rustango");
    // Unset, a renamed dependency in Cargo.toml moves every file to its name.
    let alias = match opts.crate_root {
        Some(_) => None,
        None => renamed_dep(project_root),
    };
    let fit = |body: String| match alias.as_deref() {
        Some(to) => rename_dep(&body, to),
        None => body,
    };
    let entries: [(&str, String); 5] = [
        ("mod.rs", mod_body),
        (
            "models.rs",
            render_models_template(&starter_table(&opts.app_name, is_registered), crate_root),
        ),
        ("views.rs", VIEWS_TEMPLATE.into()),
        ("urls.rs", URLS_TEMPLATE.into()),
        ("tests.rs", render_tests_template(crate_root)),
    ];
    for (filename, body) in entries {
        let path = app_dir.join(filename);
        let rel = format!("{base_label}/{}/{}", opts.app_name, filename);
        write_or_skip(&path, &rel, &fit(body), &mut report)?;
    }

    // `src/apps` is a module of the crate in `src/`, not a crate root.
    let is_root = |d: &Path| {
        ["lib.rs", "main.rs"]
            .iter()
            .any(|f| project_root.join(d).join(f).exists())
    };
    let crate_src = match parent_module(&base_dir).filter(|_| !is_root(&base_dir)) {
        Some(parent) => {
            push_nested_steps(
                project_root,
                &base_dir,
                &parent,
                &opts.app_name,
                &mut report,
            );
            PathBuf::from("src")
        }
        None => {
            register_in_crate_root(project_root, &base_dir, &opts.app_name, &mut report)?;
            base_dir.clone()
        }
    };

    if let Some(template) = opts.manage_bin {
        let bin_dir = project_root.join(&crate_src).join("bin");
        if !bin_dir.exists() {
            fs::create_dir_all(&bin_dir)?;
        }
        let path = bin_dir.join("manage.rs");
        let rel = format!("{}/bin/manage.rs", slash_path(&crate_src));
        write_or_skip(&path, &rel, &fit(template.to_owned()), &mut report)?;
    }

    Ok(report)
}

/// The `--into <dir>` of both `startapp` CLIs: a directory under `src/`.
/// A leading `src/` is accepted, so `apps` and `src/apps` both mean `src/apps`.
pub(crate) fn into_base_dir(dir: &str) -> PathBuf {
    let dir = Path::new(dir);
    if dir.starts_with("src") {
        dir.to_path_buf()
    } else {
        Path::new("src").join(dir)
    }
}

/// `p` with `/` separators, so a report reads the same on Windows.
pub(crate) fn slash_path(p: &Path) -> String {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// `apps` for `src/apps`: the module path of a base dir nested in `src/`.
fn parent_module(base_dir: &Path) -> Option<String> {
    let rest = base_dir.strip_prefix("src").ok()?;
    let parts: Vec<String> = rest
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("::"))
}

/// An app in a nested module (`src/apps/shop`): its parent module file and
/// the root `urls.rs` are left to the user, who owns their layout.
fn push_nested_steps(
    project_root: &Path,
    base_dir: &Path,
    parent: &str,
    app: &str,
    report: &mut StartAppReport,
) {
    let flat = base_dir.with_extension("rs");
    let mod_file = if project_root.join(&flat).exists() {
        flat
    } else {
        base_dir.join("mod.rs")
    };
    let top = parent.split("::").next().unwrap_or(parent);
    let binary_only =
        project_root.join("src/main.rs").exists() && !project_root.join("src/lib.rs").exists();
    let root = if binary_only {
        format!("`mod {top};` to src/main.rs")
    } else {
        format!("`pub mod {top};` to src/lib.rs")
    };
    report.manual_steps.push(format!(
        "{}: add `pub mod {app};` (and {root})",
        slash_path(&mod_file)
    ));
    if project_root.join("src/urls.rs").exists() {
        report.manual_steps.push(format!(
            "src/urls.rs: add `.merge(crate::{parent}::{app}::urls::api())` to your aggregator router"
        ));
    }
}

/// Declare the app in the crate root at `base_dir` and merge its routes
/// into `base_dir/urls.rs`, or list either edit as a manual step.
fn register_in_crate_root(
    project_root: &Path,
    base_dir: &Path,
    app: &str,
    report: &mut StartAppReport,
) -> Result<(), MigrateError> {
    // Register the new app in the project's entry file. If the file
    // does not have the expected shape, skip the edit and add an
    // "add this manually" hint to `report.manual_steps`.
    //
    // `lib.rs` is tried first on purpose. The app's modules must live
    // in the library so binaries under `src/bin/` can reach them; a
    // `mod <app>;` in `main.rs` is invisible to the library's
    // `urls.rs`. Older projects with only a `main.rs` still work.
    let base_label = slash_path(base_dir);
    let main_path = project_root.join(base_dir).join("main.rs");
    let lib_path = project_root.join(base_dir).join("lib.rs");
    let entry_path = if lib_path.exists() {
        Some(lib_path)
    } else if main_path.exists() {
        Some(main_path)
    } else {
        None
    };
    if let Some(path) = entry_path {
        let rel = path
            .strip_prefix(project_root)
            .unwrap_or(&path)
            .display()
            .to_string();
        match try_register_app_in_entry(&path, app)? {
            EntryEditOutcome::Patched => report.patched.push(rel),
            EntryEditOutcome::AlreadyRegistered => {} // already there, nothing to do
            EntryEditOutcome::CouldNotFindAnchor => {
                // Suggest the same spelling the patcher would use, so
                // the manual edit lands where urls.rs can see it.
                let vis = if path.file_name().is_some_and(|f| f == "lib.rs") {
                    "pub mod"
                } else {
                    "mod"
                };
                report.manual_steps.push(format!(
                    "{rel}: add `{vis} {app};` near the other `mod` declarations"
                ));
            }
        }
    } else {
        // Nothing to patch, but the module still has to be compiled in.
        report.manual_steps.push(format!(
            "{base_label}/lib.rs: add `pub mod {app};` so its models register"
        ));
    }

    let urls_path = project_root.join(base_dir).join("urls.rs");
    if urls_path.exists() {
        let rel = urls_path
            .strip_prefix(project_root)
            .unwrap_or(&urls_path)
            .display()
            .to_string();
        match try_merge_into_urls(&urls_path, &format!("crate::{app}::urls::api()"))? {
            EntryEditOutcome::Patched => report.patched.push(rel),
            EntryEditOutcome::AlreadyRegistered => {}
            EntryEditOutcome::CouldNotFindAnchor => {
                report.manual_steps.push(format!(
                    "{rel}: add `.merge(crate::{app}::urls::api())` to your aggregator router"
                ));
            }
        }
    }

    Ok(())
}

/// The name `root`'s Cargo.toml gives a renamed rustango dependency
/// (`rgo = { package = "rustango", .. }`), as a path segment.
/// A member's `rgo = { workspace = true }` takes the rename from the
/// workspace root's `[workspace.dependencies]`.
pub(crate) fn renamed_dep(root: &Path) -> Option<String> {
    let toml = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    renamed_dep_in(&toml)
        .or_else(|| {
            let ws = root
                .ancestors()
                .skip(1)
                .filter_map(|d| fs::read_to_string(d.join("Cargo.toml")).ok())
                .find(|t| t.lines().any(|l| l.trim() == "[workspace]"))?;
            renamed_dep_in(&ws).filter(|k| inherits_dep(&toml, k))
        })
        .map(|k| k.replace('-', "_"))
}

/// Whether `root`'s Cargo.toml turns `feature` on for its rustango dependency,
/// under any key, in any layout.
pub(crate) fn dep_has_feature(root: &Path, feature: &str) -> bool {
    let Ok(toml) = fs::read_to_string(root.join("Cargo.toml")) else {
        return false;
    };
    let dep = renamed_dep(root).unwrap_or_else(|| "rustango".to_owned());
    let feature = format!("\"{feature}\"");
    let (mut table, mut entry) = (String::new(), String::new());
    for line in toml.lines() {
        let line = line.split('#').next().unwrap_or_default();
        entry.extend(line.chars().filter(|c| !c.is_whitespace()));
        // An array over several lines is one entry.
        if entry.contains('=') && entry.matches('[').count() > entry.matches(']').count() {
            continue;
        }
        let e = std::mem::take(&mut entry);
        if e.starts_with('[') {
            table = e.replace(['[', ']'], "").replace('-', "_");
        } else if let Some((key, value)) = e.split_once('=') {
            let key = format!("{table}.{}", key.replace('-', "_"));
            let ours = [
                format!("dependencies.{dep}"),
                format!("dependencies.{dep}.features"),
            ];
            if value.contains(&feature) && ours.iter().any(|o| key.ends_with(o)) {
                return true;
            }
        }
    }
    false
}

/// Whether `toml` declares dependency `key` with `workspace = true`.
fn inherits_dep(toml: &str, key: &str) -> bool {
    let mut in_table = false;
    for line in toml.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_table = t
                .trim_matches(|c| c == '[' || c == ']')
                .rsplit_once('.')
                .is_some_and(|(head, k)| head.ends_with("dependencies") && k.trim() == key);
            continue;
        }
        let Some((k, value)) = t.split_once('=') else {
            continue;
        };
        let k = k.trim().trim_matches('"');
        let value: String = value.chars().filter(|c| !c.is_whitespace()).collect();
        if (in_table && k == "workspace" && value == "true")
            || (k == key && value.starts_with('{') && value.contains("workspace=true"))
        {
            return true;
        }
    }
    false
}

fn renamed_dep_in(toml: &str) -> Option<String> {
    // The key of the `[...dependencies.<key>]` table being read.
    let mut table: Option<&str> = None;
    for line in toml.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            table = t
                .trim_matches(|c| c == '[' || c == ']')
                .rsplit_once('.')
                .filter(|(head, _)| head.ends_with("dependencies"))
                .map(|(_, key)| key.trim());
            continue;
        }
        let Some((key, value)) = t.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches('"');
        let value: String = value.chars().filter(|c| !c.is_whitespace()).collect();
        if key == "package" && value == "\"rustango\"" {
            if let Some(k) = table {
                return Some(k.to_owned());
            }
        }
        if value.starts_with('{') && value.contains("package=\"rustango\"") {
            return Some(key.to_owned());
        }
    }
    None
}

/// Generated source moved to a renamed dependency: `rustango::` paths, and
/// for `rgo` the `#[rustango(` attributes. `cargo-rustango` keeps a copy.
pub(crate) fn rename_dep(src: &str, to: &str) -> String {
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
        let is_attr = to == "rgo" && before.ends_with("#[") && after.starts_with('(');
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

fn write_or_skip(
    path: &PathBuf,
    rel: &str,
    body: &str,
    report: &mut StartAppReport,
) -> Result<(), MigrateError> {
    if path.exists() {
        report.skipped.push(rel.to_owned());
        return Ok(());
    }
    fs::write(path, body)?;
    report.written.push(rel.to_owned());
    Ok(())
}

/// Outcome of a single auto-edit attempt.
enum EntryEditOutcome {
    Patched,
    AlreadyRegistered,
    CouldNotFindAnchor,
}

/// Declare `module` in `src/lib.rs`, else `src/main.rs`. The file it is
/// declared in, or `None` when neither exists or has a place for it.
pub(crate) fn register_module(
    project_root: &Path,
    module: &str,
) -> Result<Option<&'static str>, MigrateError> {
    let Some(rel) = ["src/lib.rs", "src/main.rs"]
        .into_iter()
        .find(|f| project_root.join(f).exists())
    else {
        return Ok(None);
    };
    Ok(
        match try_register_app_in_entry(&project_root.join(rel), module)? {
            EntryEditOutcome::Patched | EntryEditOutcome::AlreadyRegistered => Some(rel),
            EntryEditOutcome::CouldNotFindAnchor => None,
        },
    )
}

/// Merge `path` (`crate::x::router()`) into the router `src/urls.rs` builds.
/// `false` when there is no such file or router.
pub(crate) fn merge_into_urls(project_root: &Path, path: &str) -> Result<bool, MigrateError> {
    let urls = project_root.join("src/urls.rs");
    Ok(urls.exists()
        && !matches!(
            try_merge_into_urls(&urls, path)?,
            EntryEditOutcome::CouldNotFindAnchor
        ))
}

/// Add `call`, a `Cli` builder call, before `.with_health()` in
/// `src/main.rs`. `false` when the file has no such line, or nests `prefix`
/// already: a second nest of one prefix is the user's to join.
pub(crate) fn add_cli_nest(
    project_root: &Path,
    prefix: &str,
    call: &str,
) -> Result<bool, MigrateError> {
    let path = project_root.join("src/main.rs");
    let Ok(body) = fs::read_to_string(&path) else {
        return Ok(false);
    };
    let is_code = |l: &&str| !l.trim_start().starts_with("//");
    let nested = format!("nest_with(\"{prefix}\"");
    if body.lines().filter(is_code).any(|l| l.contains(&nested)) {
        return Ok(false);
    }
    let Some(at) = body
        .lines()
        .position(|l| l.trim_start().starts_with(".with_health()"))
    else {
        return Ok(false);
    };
    let mut out = String::with_capacity(body.len() + call.len() + 64);
    for (i, line) in body.lines().enumerate() {
        if i == at {
            let indent = &line[..line.len() - line.trim_start().len()];
            for l in call.lines() {
                out.push_str(indent);
                out.push_str(l);
                out.push('\n');
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    fs::write(path, out)?;
    Ok(true)
}

/// What [`copy_dir_in_dockerfile`] found or did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DockerCopy {
    Added,
    AlreadyThere,
    NoPlace,
    NoDockerfile,
}

/// Copy `dir` into the runtime stage of a generated `Dockerfile`, after the
/// `COPY migrations` line that stage has.
pub(crate) fn copy_dir_in_dockerfile(
    project_root: &Path,
    dir: &str,
) -> Result<DockerCopy, MigrateError> {
    let path = project_root.join("Dockerfile");
    let Ok(body) = fs::read_to_string(&path) else {
        return Ok(DockerCopy::NoDockerfile);
    };
    let line = format!("COPY {dir} /app/{dir}");
    if body.lines().any(|l| l.trim() == line) {
        return Ok(DockerCopy::AlreadyThere);
    }
    let anchor = "COPY migrations /app/migrations\n";
    if !body.contains(anchor) {
        return Ok(DockerCopy::NoPlace);
    }
    fs::write(path, body.replacen(anchor, &format!("{anchor}{line}\n"), 1))?;
    Ok(DockerCopy::Added)
}

/// Add `mod <app_name>;` to `src/main.rs` or `src/lib.rs`. Returns
/// `AlreadyRegistered` and rewrites nothing if the line is there.
///
/// The new line goes after the last `mod ...;` declaration, or after
/// the leading `//!` block if there is none. With neither anchor the
/// file is left untouched and the caller prints a manual-step hint.
fn try_register_app_in_entry(
    path: &Path,
    app_name: &str,
) -> Result<EntryEditOutcome, MigrateError> {
    let body = fs::read_to_string(path)?;
    // In a library the module must be `pub`, or the binaries that
    // reach it as `my_app::<name>` cannot see it. A binary-only
    // layout wants a plain `mod`.
    let is_lib = path.file_name().is_some_and(|f| f == "lib.rs");
    let needle = if is_lib {
        format!("pub mod {app_name};")
    } else {
        format!("mod {app_name};")
    };
    if body.contains(&format!("mod {app_name};")) {
        return Ok(EntryEditOutcome::AlreadyRegistered);
    }

    let lines: Vec<&str> = body.lines().collect();
    // Insert after the last `mod foo;` or `pub mod foo;` line. Both
    // spellings matter: a generated `lib.rs` uses `pub mod`
    // throughout, and matching only `mod ` would miss every line.
    let mod_anchor = lines.iter().rposition(|l| {
        let t = l.trim_start();
        (t.starts_with("mod ") || t.starts_with("pub mod ")) && l.trim_end().ends_with(';')
    });
    let insert_at = if let Some(idx) = mod_anchor {
        idx + 1
    } else {
        // Fall back to just after the leading `//!` block.
        let mut i = 0;
        while i < lines.len() && lines[i].trim_start().starts_with("//!") {
            i += 1;
        }
        if i == 0 {
            return Ok(EntryEditOutcome::CouldNotFindAnchor);
        }
        // Skip a single blank line if present.
        if lines.get(i).is_some_and(|l| l.trim().is_empty()) {
            i + 1
        } else {
            i
        }
    };

    let mut out = String::with_capacity(body.len() + needle.len() + 1);
    for (i, line) in lines.iter().enumerate() {
        if i == insert_at {
            out.push_str(&needle);
            out.push('\n');
        }
        out.push_str(line);
        out.push('\n');
    }
    if insert_at >= lines.len() {
        out.push_str(&needle);
        out.push('\n');
    }
    fs::write(path, out)?;
    Ok(EntryEditOutcome::Patched)
}

/// Add `.merge(<router>)` to the root router in
/// `src/urls.rs`, just after the `Router::new()` line. Safe to
/// re-run.
///
/// Without a `Router::new()` call, returns `CouldNotFindAnchor` and
/// the caller prints a manual-step hint.
fn try_merge_into_urls(path: &Path, router: &str) -> Result<EntryEditOutcome, MigrateError> {
    let body = fs::read_to_string(path)?;
    let merge_call = format!(".merge({router})");
    if body.contains(&merge_call) {
        return Ok(EntryEditOutcome::AlreadyRegistered);
    }

    // Append the `.merge` right after the line that builds the
    // Router. It is a valid continuation of the call chain; the user
    // can re-indent it to taste.
    let lines: Vec<&str> = body.lines().collect();
    let anchor = lines.iter().rposition(|l| l.contains("Router::new()"));
    let Some(idx) = anchor else {
        return Ok(EntryEditOutcome::CouldNotFindAnchor);
    };

    // Match the anchor line's indentation.
    let indent: String = lines[idx]
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect();
    let inserted_indent = format!("{indent}    ");
    let inserted = format!("{inserted_indent}{merge_call}");

    let mut out = String::with_capacity(body.len() + inserted.len() + 1);
    for (i, line) in lines.iter().enumerate() {
        out.push_str(line);
        out.push('\n');
        if i == idx {
            out.push_str(&inserted);
            out.push('\n');
        }
    }
    fs::write(path, out)?;
    Ok(EntryEditOutcome::Patched)
}

fn validate_app_name(name: &str) -> Result<(), MigrateError> {
    if !crate::core::is_plain_identifier(name) || name == "_" {
        return Err(MigrateError::Validation(format!(
            "app name `{name}` is not a valid Rust identifier: it \
             must match [A-Za-z_][A-Za-z0-9_]*"
        )));
    }
    // `startapp type` once wrote `mod type;`, which does not compile.
    if name == "Self" || is_reserved_module_name(name) {
        return Err(MigrateError::Validation(format!(
            "app name `{name}` is a Rust keyword or shadows a built-in crate. Pick another name"
        )));
    }
    Ok(())
}

/// Rust keywords, 2015–2024, strict and reserved. `cargo-rustango` keeps its
/// own copy; it links no rustango.
pub(crate) const RUST_KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate",
    "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl",
    "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
    "return", "self", "static", "struct", "super", "trait", "true", "try", "type", "typeof",
    "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// A keyword, or a crate name a module may not shadow.
pub(crate) fn is_reserved_module_name(name: &str) -> bool {
    RUST_KEYWORDS.contains(&name) || matches!(name, "alloc" | "core" | "proc_macro" | "std")
}

fn render_mod_template(app_name: &str) -> String {
    format!(
        "//! `{app_name}`: an app module.\n\
         //!\n\
         //! Its models register in the `inventory` registry once\n\
         //! `src/lib.rs` (or `main.rs`) declares this module; `startapp`\n\
         //! adds that line when it finds one of those files.\n\
         \n\
         pub mod models;\n\
         pub mod urls;\n\
         pub mod views;\n\
         \n\
         #[cfg(test)]\n\
         mod tests;\n",
    )
}

/// Default `models.rs` body: one starter model named after the
/// singular form of the app name, so `startapp posts` gives
/// `pub struct Post` on table `"post"`. Naming it after the app keeps
/// it from clashing with another app's starter model.
///
/// The model is admin-visible right away. `permissions = true` is the
/// default, so `migrate` seeds its four CRUD codenames and a new
/// superuser sees it in the admin sidebar with no extra step.
///
/// See [`starter_table`] for how the name is picked.
fn render_models_template(singular: &str, crate_root: &str) -> String {
    let struct_name = free_type_name(crate::text::snake_to_pascal(singular));
    format!(
        "//! App models. Every `#[derive(Model)]` lives here.
//!
//! Adding a struct here makes it admin-visible automatically: the
//! macro populates the `inventory` registry that
//! `{crate_root}::admin::router(pool)` walks. The four standard CRUD
//! permission codenames (`{singular}.add`, `.change`, `.delete`,
//! `.view`) are seeded by `auto_create_permissions` during the
//! first `migrate`, so non-superuser tenant users see this model
//! once granted an appropriate role.
//!
//! Rename `{struct_name}` / `\"{singular}\"` to suit your domain;
//! the table name and struct identifier are independent.

use {crate_root}::sql::Auto;
use {crate_root}::Model;

#[derive(Model, Debug, Clone)]
#[rustango(
    table = \"{singular}\",
    display = \"name\",
    admin(
        list_display = \"name, active, created_at\",
        search_fields = \"name\",
        ordering = \"-created_at\",
    )
)]
pub struct {struct_name} {{
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 120)]
    pub name: String,
    pub active: bool,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
}}
"
    )
}

/// The starter model's table: the singular of the app's name, or another name
/// when a model of the project has that table already.
fn starter_table(app_name: &str, taken: impl Fn(&str) -> bool) -> String {
    let singular = singularize(app_name);
    let names = [singular, app_name.to_owned()];
    let free = names.into_iter().find(|n| !taken(n));
    free.unwrap_or_else(|| format!("{app_name}_entry"))
}

/// Whether a model of the project has `table`. The framework's are left out:
/// all of theirs start with `rustango_`.
fn is_registered(table: &str) -> bool {
    inventory::iter::<ModelEntry>
        .into_iter()
        .any(|e| e.schema.table == table && !e.module_path.starts_with("rustango::"))
}

/// `name` for a generated struct, with a `_` when the file it goes in means
/// something else by that name.
pub(super) fn free_type_name(mut name: String) -> String {
    if matches!(
        name.as_str(),
        "Self" | "Model" | "Auto" | "Option" | "String" | "Vec"
    ) {
        name.push('_');
    }
    name
}

/// Strip a trailing `s` from a plural app name: `posts` gives
/// `post`. Deliberately simple, so a name under 5 characters or one
/// that does not end in `s` is left alone. It guesses wrong on words
/// like `categories`; rename the struct and table by hand then.
fn singularize(name: &str) -> String {
    if name.len() >= 5 && name.ends_with('s') && !name.ends_with("ss") && !name.ends_with("us") {
        name[..name.len() - 1].to_owned()
    } else {
        name.to_owned()
    }
}

/// Default `views.rs` body: one stub handler.
///
/// The project root already serves `GET /` and `GET /healthz`, so a
/// new app starts with no real routes. Adding them here would panic
/// on a duplicate route when the scaffolder merges the app's router.
const VIEWS_TEMPLATE: &str = "//! App views: request handlers (\"views\").
//!
//! Each handler is a stateless async fn; `urls.rs` mounts them
//! under their HTTP paths. For pure-CRUD admin needs you don't
//! need any custom views: `rustango::admin::router(pool)` covers
//! that. Replace the stub below with your own handlers and add
//! corresponding `.route(...)` lines in `urls.rs`.

use axum::response::Html;

/// `GET /<app-prefix>/hello`: a placeholder. Wire the actual path
/// in `urls.rs` once you decide on the app's URL prefix.
///
/// `dead_code` is allowed because the matching `.route(...)` line in
/// `urls.rs` is commented out on purpose. The stub is there to be
/// wired up, and until you do that nothing references it. Without this a
/// freshly generated app warns before you have written a line.
#[allow(dead_code)]
pub async fn hello() -> Html<&'static str> {
    Html(\"<h1>hello from your new app</h1>\")
}
";

/// Default `urls.rs` body: a `pub fn api() -> Router<()>` the
/// project's root `urls.rs` can `.merge(...)`. Admin and tenant
/// dispatch are mounted elsewhere, so this router holds only the
/// app's own routes.
const URLS_TEMPLATE: &str = "//! App URL routing.
//!
//! `pub fn api() -> Router<()>`: every route this app exposes.
//! The project-root `src/urls.rs` aggregator calls
//! `.merge(crate::<this_app>::urls::api())` so these routes show up
//! at the project's root. Handlers can take
//! `rustango::tenancy::extractors::Tenant` (in tenancy projects) or extract
//! state via axum's normal `State<...>` mechanism.
//!
//! Starts empty. Uncomment the example or add your own routes.
//! Defining `/` or `/healthz` here would clash with the project-
//! root router, so prefer an app-specific prefix like `/blog/...`.

use axum::Router;

#[allow(unused_imports)]
use axum::routing::get;
#[allow(unused_imports)]
use super::views;

pub fn api() -> Router<()> {
    Router::new()
        // .route(\"/blog/hello\", get(views::hello))
}
";

/// Default `tests.rs` body. The inventory smoke test looks for any model
/// of this app's `models` module, so renaming the starter model keeps it green.
fn render_tests_template(crate_root: &str) -> String {
    // `mod.rs` already declares this file as the `tests` module, so
    // the body sits at module scope. Wrapping it in another
    // `mod tests { }` would nest to `<app>::tests::tests` and break
    // the `super::` paths.
    format!(
        "//! App-level integration tests.
//!
//! Run with `cargo test`. Uses `{crate_root}::testkit::client::TestClient` to
//! exercise the app's router in-process, with no network and no real socket.

use super::urls::api;

/// Smoke test: the empty router builds without panicking.
/// Replace with real route assertions once you add `.route(...)`
/// lines in `urls.rs`.
#[tokio::test]
async fn router_builds() {{
    let _router = api();
}}

/// Smoke test: every `#[derive(Model)]` in `models.rs` registers
/// itself in `inventory` at link time. The auto-admin walks that
/// registry, so seeing a model here is the canonical confirmation
/// that the admin will pick it up.
#[test]
fn starter_model_registered_in_inventory() {{
    use {crate_root}::core::ModelEntry;
    // `<crate>::<app>::tests` -> `<crate>::<app>::models`.
    let app = module_path!().rsplit_once(\"::\").map_or(\"\", |(app, _)| app);
    let models = format!(\"{{app}}::models\");
    let found: Vec<&'static str> = {crate_root}::inventory::iter::<ModelEntry>
        .into_iter()
        .filter(|e| e.module_path == models)
        .map(|e| e.schema.table)
        .collect();
    assert!(!found.is_empty(), \"no model of `{{models}}` in inventory\");
}}
"
    )
}

/// `manage.rs` template for a single-tenant project: a bare
/// `rustango::manage::Cli`. Pass it as [`StartAppOptions::manage_bin`].
pub const SINGLE_TENANT_MANAGE_BIN: &str =
    "//! Generated by `manage startapp --with-manage-bin`. Edit freely.
//!
//! UX: `cargo run --bin manage -- migrate`, `-- makemigrations`, etc.
//! `Cli` resolves the database URL (`DATABASE_URL` or `DB_*`) and serves
//! every verb, `register_command!` ones included.

// A bin is its own crate: name your library so `inventory` sees its models.
//   use my_app as _;

// Errors print with Display, so a multi-line CLI error reads as lines.
// `rustango::main` runs on an 8 MiB stack: Windows' main thread has 1 MiB.
#[rustango::main]
async fn main() -> std::process::ExitCode {
    rustango::env::load_dotenv();
    if let Err(e) = rustango::manage::Cli::new().run().await {
        eprintln!(\"Error: {e}\");
        // 75: a migrate run stopped and resumes; 69: its lock; 65: refused.
        return rustango::manage::exit_code(&*e);
    }
    std::process::ExitCode::SUCCESS
}
";

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn fresh_root(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let pid = std::process::id();
        let mut p = std::env::temp_dir();
        p.push(format!("rustango_scaffold_{label}_{pid}_{n}"));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// A library's app module must be `pub`, or `src/urls.rs` and the
    /// binaries under `src/bin/` cannot see it.
    #[test]
    fn registering_into_lib_rs_uses_pub_mod() {
        let root = fresh_root("reg_lib");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "//! probe\n\npub mod settings;\npub mod urls;\n",
        )
        .unwrap();

        startapp(
            &root,
            &StartAppOptions {
                app_name: "blog".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let body = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            body.contains("pub mod blog;"),
            "a private `mod blog;` in lib.rs is invisible to src/bin/: {body}"
        );
        // The anchor must be the existing `pub mod` run, not the
        // docstring fallback, which would put it above them.
        assert!(
            body.find("pub mod blog;") > body.find("pub mod settings;"),
            "the new module should join the existing `pub mod` run: {body}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A binary-only project (no lib.rs) keeps the plain `mod`.
    #[test]
    fn registering_into_main_rs_uses_plain_mod() {
        let root = fresh_root("reg_main");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/main.rs"),
            "//! probe\n\nmod urls;\n\nfn main() {}\n",
        )
        .unwrap();

        startapp(
            &root,
            &StartAppOptions {
                app_name: "blog".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let body = fs::read_to_string(root.join("src/main.rs")).unwrap();
        assert!(body.contains("mod blog;"), "{body}");
        assert!(
            !body.contains("pub mod blog;"),
            "a binary crate has nothing to export to: {body}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Re-running must not add a second declaration, whichever
    /// spelling is already there.
    #[test]
    fn registering_twice_is_idempotent_across_both_spellings() {
        for (entry, existing) in [
            ("src/lib.rs", "//! probe\n\npub mod blog;\n"),
            ("src/main.rs", "//! probe\n\nmod blog;\n\nfn main() {}\n"),
        ] {
            let root = fresh_root("reg_idem");
            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(root.join(entry), existing).unwrap();

            startapp(
                &root,
                &StartAppOptions {
                    app_name: "blog".into(),
                    ..Default::default()
                },
            )
            .unwrap();

            let body = fs::read_to_string(root.join(entry)).unwrap();
            assert_eq!(
                body.matches("mod blog;").count(),
                1,
                "{entry} gained a duplicate declaration: {body}"
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn writes_app_files_into_src_subdir() {
        let root = fresh_root("writes_app");
        let report = startapp(
            &root,
            &StartAppOptions {
                app_name: "blog".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.skipped, Vec::<String>::new());
        assert_eq!(
            report.written,
            vec![
                "src/blog/mod.rs",
                "src/blog/models.rs",
                "src/blog/views.rs",
                "src/blog/urls.rs",
                "src/blog/tests.rs",
            ]
        );
        for f in ["mod.rs", "models.rs", "views.rs", "urls.rs", "tests.rs"] {
            let p = root.join("src").join("blog").join(f);
            assert!(p.exists(), "{}", p.display());
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A project whose Cargo.toml renames the dependency to `rgo` gets
    /// `rgo::` paths and `#[rgo(...)]` in every file, the manage bin too.
    #[test]
    fn renamed_dependency_reaches_every_file() {
        let root = fresh_root("alias");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"short\"\n\n[dependencies]\n\
             rgo = { package = \"rustango\", version = \"0.61\" }\n",
        )
        .unwrap();
        startapp(
            &root,
            &StartAppOptions {
                app_name: "blog".into(),
                manage_bin: Some(SINGLE_TENANT_MANAGE_BIN),
                ..Default::default()
            },
        )
        .unwrap();
        let blog = root.join("src").join("blog");
        let files = ["mod.rs", "models.rs", "views.rs", "urls.rs", "tests.rs"]
            .map(|f| blog.join(f))
            .into_iter()
            .chain([root.join("src").join("bin").join("manage.rs")]);
        for p in files {
            let body = fs::read_to_string(&p).unwrap();
            assert!(!body.contains("rustango::"), "{}: {body}", p.display());
            assert!(!body.contains("#[rustango("), "{}: {body}", p.display());
        }
        let models = fs::read_to_string(blog.join("models.rs")).unwrap();
        assert!(
            models.contains("use rgo::Model;") && models.contains("#[rgo("),
            "{models}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// `rgo = { workspace = true }` reads the rename from the workspace root.
    #[test]
    fn renamed_dep_follows_a_workspace_dependency() {
        let ws = fresh_root("alias_ws");
        let member = ws.join("crates").join("app");
        fs::create_dir_all(&member).unwrap();
        fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/app\"]\n\n[workspace.dependencies]\n\
             rgo = { package = \"rustango\", version = \"0.61\" }\n",
        )
        .unwrap();
        fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"app\"\n\n[dependencies]\nrgo = { workspace = true }\n",
        )
        .unwrap();
        assert_eq!(renamed_dep(&member).as_deref(), Some("rgo"));
        fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"app\"\n\n[dependencies.rgo]\nworkspace = true\n",
        )
        .unwrap();
        assert_eq!(renamed_dep(&member).as_deref(), Some("rgo"));
        fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"app\"\n\n[dependencies]\nrustango = \"0.61\"\n",
        )
        .unwrap();
        assert_eq!(renamed_dep(&member), None);
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn renamed_dep_reads_both_cargo_shapes() {
        let inline = "[dependencies]\nrgo = { package = \"rustango\", path = \"..\" }\n";
        assert_eq!(renamed_dep_in(inline).as_deref(), Some("rgo"));
        let table = "[dependencies.rgo]\nversion = \"0.61\"\npackage = \"rustango\"\n";
        assert_eq!(renamed_dep_in(table).as_deref(), Some("rgo"));
        let plain = "[dependencies]\nrustango = { version = \"0.61\" }\n";
        assert_eq!(renamed_dep_in(plain), None);
        assert_eq!(
            rename_dep(
                "use rustango::Model;\n#[rustango(table = \"t\")]\nrustango_orm::x",
                "rgo"
            ),
            "use rgo::Model;\n#[rgo(table = \"t\")]\nrustango_orm::x"
        );
    }

    #[test]
    fn second_run_skips_existing_files() {
        let root = fresh_root("idempotent");
        let _ = startapp(
            &root,
            &StartAppOptions {
                app_name: "blog".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let second = startapp(
            &root,
            &StartAppOptions {
                app_name: "blog".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(second.written.is_empty());
        assert_eq!(second.skipped.len(), 5);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manage_bin_template_writes_src_bin_manage_rs() {
        let root = fresh_root("manage_bin");
        let report = startapp(
            &root,
            &StartAppOptions {
                app_name: "blog".into(),
                manage_bin: Some(SINGLE_TENANT_MANAGE_BIN),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(report.written.contains(&"src/bin/manage.rs".to_owned()));
        let body = fs::read_to_string(root.join("src/bin/manage.rs")).unwrap();
        assert!(body.contains("rustango::manage::Cli::new()"), "{body}");
        let _ = fs::remove_dir_all(&root);
    }

    /// The bin resolves the URL like `Cli` (DB_* too) and serves
    /// `register_command!` verbs, so it goes through `Cli`.
    #[test]
    fn manage_bin_goes_through_cli() {
        let bin = SINGLE_TENANT_MANAGE_BIN;
        assert!(bin.contains("rustango::manage::Cli::new()"), "{bin}");
        // Else its verbs find no database where `main.rs` does.
        assert!(bin.contains("rustango::env::load_dotenv();"), "{bin}");
        assert!(!bin.contains("env::var("), "{bin}");
        assert!(!bin.contains("manage::migrate::run"), "{bin}");
    }

    #[test]
    fn invalid_app_name_is_rejected() {
        let root = fresh_root("invalid");
        let err = startapp(
            &root,
            &StartAppOptions {
                app_name: "1bad-name".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, MigrateError::Validation(_)));
        let _ = fs::remove_dir_all(&root);
    }

    /// `mod type;` does not compile, so `startapp type` must refuse.
    #[test]
    fn keyword_app_names_are_rejected() {
        for name in ["type", "match", "async", "Self", "std", "_"] {
            assert!(validate_app_name(name).is_err(), "{name} accepted");
        }
        assert!(validate_app_name("types").is_ok());
    }

    #[test]
    fn rendered_mod_template_pulls_in_three_submodules() {
        let body = render_mod_template("shop");
        assert!(body.contains("`shop`"));
        assert!(body.contains("pub mod models;"));
        assert!(body.contains("pub mod urls;"));
        assert!(body.contains("pub mod views;"));
        // tests.rs is cfg-gated
        assert!(body.contains("#[cfg(test)]"));
        assert!(body.contains("mod tests;"));
    }

    #[test]
    fn singularize_strips_trailing_s_only_for_long_words() {
        assert_eq!(singularize("posts"), "post");
        assert_eq!(singularize("comments"), "comment");
        assert_eq!(singularize("users"), "user");
        // Words under 5 characters stay as they are.
        assert_eq!(singularize("dms"), "dms");
        // So do words ending in `ss`, `us`, or not in `s` at all.
        assert_eq!(singularize("address"), "address");
        assert_eq!(singularize("bus"), "bus");
        assert_eq!(singularize("blog"), "blog");
        assert_eq!(singularize("news"), "news");
    }

    #[test]
    fn a_starter_model_takes_a_free_name() {
        assert_eq!(starter_table("items", |_| false), "item");
        assert_eq!(starter_table("items", |t| t == "item"), "items");
        assert_eq!(starter_table("item", |t| t == "item"), "item_entry");
        let body = render_models_template(&starter_table("options", |_| false), "rustango");
        assert!(body.contains("pub struct Option_ {"), "{body}");
        assert!(body.contains("table = \"option\""), "{body}");
    }

    #[test]
    fn rendered_models_template_singularizes_app_name() {
        let body = render_models_template("post", "rustango");
        assert!(
            body.contains("pub struct Post {"),
            "expected singular `Post` struct, got: {body}"
        );
        assert!(
            body.contains("table = \"post\""),
            "expected singular table name, got: {body}"
        );
    }

    #[test]
    fn rendered_models_template_includes_admin_config_and_created_at() {
        let body = render_models_template("blog", "rustango");
        assert!(
            body.contains("admin("),
            "expected admin(...) config block, got: {body}"
        );
        assert!(
            body.contains("list_display = \"name, active, created_at\""),
            "expected list_display, got: {body}"
        );
        assert!(
            body.contains("created_at: Auto<chrono::DateTime<chrono::Utc>>"),
            "expected created_at field wrapped in Auto<...>, got: {body}"
        );
        assert!(
            body.contains("auto_now_add"),
            "expected auto_now_add, got: {body}"
        );
    }

    /// Renaming the starter model (`Blog` to `Post`, table `posts`) keeps the
    /// smoke test green: it names the app's module, not a table.
    #[test]
    fn rendered_tests_template_names_no_table() {
        let body = render_tests_template("rustango");
        assert!(
            body.contains("starter_model_registered_in_inventory"),
            "expected inventory smoke test, got: {body}"
        );
        assert!(body.contains("e.module_path == models"), "{body}");
        let models = render_models_template("blog", "rustango");
        assert!(models.contains("table = \"blog\""), "{models}");
        assert!(!body.contains("\"blog\""), "{body}");
    }

    #[test]
    fn rendered_models_template_threads_default_crate_root() {
        // With no override the template must still say `rustango::`.
        let body = render_models_template("post", "rustango");
        assert!(
            body.contains("use rustango::sql::Auto;"),
            "default crate root must emit `use rustango::sql::Auto;`, got: {body}"
        );
        assert!(
            body.contains("use rustango::Model;"),
            "default crate root must emit `use rustango::Model;`, got: {body}"
        );
    }

    #[test]
    fn rendered_models_template_threads_renamed_crate_root() {
        // A renamed crate root must reach the `use` lines, while the
        // `#[rustango(...)]` attribute name stays as it is: the
        // proc-macro expects that token whatever the crate is called.
        let body = render_models_template("post", "rustango_orm");
        assert!(
            body.contains("use rustango_orm::sql::Auto;"),
            "renamed crate root must propagate, got: {body}"
        );
        assert!(
            body.contains("use rustango_orm::Model;"),
            "renamed crate root must propagate, got: {body}"
        );
        assert!(
            !body.contains("use rustango::"),
            "after rename no bare `use rustango::` should remain, got: {body}"
        );
        assert!(
            body.contains("#[rustango("),
            "derive attribute name stays literal across renames, got: {body}"
        );
    }

    #[test]
    fn rendered_tests_template_threads_crate_root() {
        // Default root.
        let default_body = render_tests_template("rustango");
        assert!(default_body.contains("use rustango::core::ModelEntry;"));

        // Renamed root.
        let renamed_body = render_tests_template("rustango_orm");
        assert!(renamed_body.contains("use rustango_orm::core::ModelEntry;"));
        assert!(!renamed_body.contains("use rustango::"));
    }

    #[test]
    fn startapp_threads_crate_root_through_models() {
        // End to end: `startapp` must carry `crate_root` all the way
        // into the written `models.rs`, so a renderer refactor
        // cannot quietly drop the override.
        let root = fresh_root("crate_root_e2e");
        startapp(
            &root,
            &StartAppOptions {
                app_name: "blog".into(),
                crate_root: Some("rustango_orm".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let body = fs::read_to_string(root.join("src").join("blog").join("models.rs")).unwrap();
        assert!(body.contains("use rustango_orm::sql::Auto;"));
        assert!(body.contains("use rustango_orm::Model;"));
        // Per-app `tests.rs` also picks up the rename.
        let tests_body =
            fs::read_to_string(root.join("src").join("blog").join("tests.rs")).unwrap();
        assert!(tests_body.contains("use rustango_orm::core::ModelEntry;"));
    }

    #[test]
    fn full_startapp_produces_singularized_polished_model() {
        // End to end: run `startapp` on a temp project and check the
        // written `models.rs` and `tests.rs` for the singular name,
        // the admin config, and a smoke test on the same table.
        let root = fresh_root("polished_e2e");
        let _ = startapp(
            &root,
            &StartAppOptions {
                app_name: "posts".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let models = fs::read_to_string(root.join("src").join("posts").join("models.rs")).unwrap();
        assert!(models.contains("pub struct Post {"), "models: {models}");
        assert!(models.contains("table = \"post\""), "models: {models}");
        assert!(models.contains("admin("), "models: {models}");
        assert!(models.contains("auto_now_add"), "models: {models}");
        let tests = fs::read_to_string(root.join("src").join("posts").join("tests.rs")).unwrap();
        assert!(
            tests.contains("starter_model_registered_in_inventory"),
            "tests: {tests}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_mount_inserts_mod_after_existing_mods() {
        let root = fresh_root("automount_main");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        let main = src.join("main.rs");
        fs::write(
            &main,
            "//! example main.rs\n\
             \n\
             mod blog;\n\
             mod views;\n\
             \n\
             fn main() {}\n",
        )
        .unwrap();
        let report = startapp(
            &root,
            &StartAppOptions {
                app_name: "shop".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let body = fs::read_to_string(&main).unwrap();
        assert!(body.contains("mod shop;"), "body was {body}");
        assert!(report.patched.iter().any(|p| p.contains("main.rs")));
        // Re-running is idempotent; no double-add.
        let report2 = startapp(
            &root,
            &StartAppOptions {
                app_name: "shop".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report2.patched.len(), 0, "second run should not patch");
        let body2 = fs::read_to_string(&main).unwrap();
        assert_eq!(body2.matches("mod shop;").count(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// With no entry file to patch, the `mod` step is a manual one; the
    /// written `mod.rs` repeats no stale "add `mod`" advice either.
    #[test]
    fn no_entry_file_leaves_a_manual_mod_step() {
        let root = fresh_root("automount_no_entry");
        fs::create_dir_all(root.join("src")).unwrap();
        let report = startapp(
            &root,
            &StartAppOptions {
                app_name: "shop".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            report
                .manual_steps
                .iter()
                .any(|s| s.contains("`pub mod shop;`")),
            "{:?}",
            report.manual_steps
        );
        let mod_rs = fs::read_to_string(root.join("src/shop/mod.rs")).unwrap();
        assert!(!mod_rs.contains("Add `mod shop;`"), "{mod_rs}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_mount_appends_merge_call_to_urls_router() {
        let root = fresh_root("automount_urls");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("main.rs"), "fn main() {}\n").unwrap();
        fs::write(
            src.join("urls.rs"),
            "use axum::Router;\n\
             pub fn api() -> Router<()> {\n    \
                 Router::new()\n\
             }\n",
        )
        .unwrap();
        let report = startapp(
            &root,
            &StartAppOptions {
                app_name: "shop".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let body = fs::read_to_string(src.join("urls.rs")).unwrap();
        assert!(
            body.contains(".merge(crate::shop::urls::api())"),
            "urls.rs was: {body}"
        );
        assert!(report.patched.iter().any(|p| p.contains("urls.rs")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_mount_emits_manual_step_when_no_anchor() {
        let root = fresh_root("automount_bail");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        // A urls.rs with no router-construction anchor must be left
        // alone, with a manual-step hint instead.
        fs::write(
            src.join("urls.rs"),
            "// hand-rolled aggregator with no recognisable anchor\npub fn api() {}\n",
        )
        .unwrap();
        fs::write(src.join("main.rs"), "fn main() {}\n").unwrap();
        let report = startapp(
            &root,
            &StartAppOptions {
                app_name: "shop".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            report.manual_steps.iter().any(|h| h.contains("urls.rs")),
            "expected a manual-step hint for urls.rs, got: {:?}",
            report.manual_steps
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// `--into apps` lands in `src/apps/`, and the hint names its mod file.
    #[test]
    fn into_a_nested_dir_writes_under_src() {
        assert_eq!(into_base_dir("apps"), PathBuf::from("src/apps"));
        assert_eq!(into_base_dir("src/apps"), PathBuf::from("src/apps"));
        let root = fresh_root("into_nested");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub mod urls;\n").unwrap();
        fs::write(
            root.join("src/urls.rs"),
            "pub fn api() -> axum::Router<()> {\n    Router::new()\n}\n",
        )
        .unwrap();
        let report = startapp(
            &root,
            &StartAppOptions {
                app_name: "shop".into(),
                manage_bin: Some(SINGLE_TENANT_MANAGE_BIN),
                base_dir: Some(into_base_dir("apps")),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(root.join("src/apps/shop/models.rs").exists());
        assert!(!root.join("apps").exists());
        assert!(
            report.written.iter().any(|p| p == "src/apps/shop/mod.rs"),
            "{:?}",
            report.written
        );
        assert!(
            root.join("src/bin/manage.rs").exists(),
            "{:?}",
            report.written
        );
        assert_eq!(
            report.manual_steps,
            [
                "src/apps/mod.rs: add `pub mod shop;` (and `pub mod apps;` to src/lib.rs)",
                "src/urls.rs: add `.merge(crate::apps::shop::urls::api())` to your aggregator router",
            ],
        );
        // Nothing patched: lib.rs and urls.rs name `apps`, which the user owns.
        assert!(report.patched.is_empty(), "{:?}", report.patched);
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert_eq!(lib, "pub mod urls;\n");
        let _ = fs::remove_dir_all(&root);
    }
}
