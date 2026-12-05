//! `check --templates`: load every template the app would load and
//! report each syntax error and unknown name with its file and line.

use std::io::Write;
#[cfg(feature = "_tera")]
use std::path::Path;
use std::path::PathBuf;

use crate::migrate::MigrateError;

const USAGE: &str = "usage: check --templates [--dir <path>]...";

/// `manage check --templates [--dir <path>]...`. No database needed.
/// Without `--dir` it checks `templates/` and the `[errors] templates`
/// dir, whichever exist.
pub(super) fn check_templates_cmd<W: Write>(
    args: &[String],
    w: &mut W,
) -> Result<(), MigrateError> {
    let dirs = parse_dirs(args)?;
    #[cfg(feature = "_tera")]
    {
        let dirs = if dirs.is_empty() {
            default_dirs()
        } else {
            dirs
        };
        run(&dirs, w)
    }
    #[cfg(not(feature = "_tera"))]
    {
        let _ = (dirs, w);
        Err(MigrateError::Validation(
            "check --templates needs template support (the `template_views` feature)".into(),
        ))
    }
}

/// The `--dir` paths in `args` (which hold `--templates` itself).
fn parse_dirs(args: &[String]) -> Result<Vec<PathBuf>, MigrateError> {
    let mut dirs = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--templates" => {}
            "--dir" => match it.next() {
                Some(d) if !d.starts_with("--") => dirs.push(PathBuf::from(d)),
                _ => {
                    return Err(MigrateError::Validation(format!(
                        "--dir needs a path ({USAGE})"
                    )))
                }
            },
            other => match other.strip_prefix("--dir=") {
                Some(d) if !d.is_empty() => dirs.push(PathBuf::from(d)),
                _ => {
                    return Err(MigrateError::Validation(format!(
                        "check: unknown argument `{other}` ({USAGE})"
                    )))
                }
            },
        }
    }
    Ok(dirs)
}

/// `templates/` and the `[errors] templates` dir, those that exist.
#[cfg(feature = "_tera")]
fn default_dirs() -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut dirs = vec![PathBuf::from("templates")];
    #[cfg(feature = "config")]
    if let Some(d) = crate::config::Settings::load_from_env()
        .ok()
        .and_then(|s| s.errors.templates)
    {
        let d = PathBuf::from(d.trim_end_matches('/'));
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs.retain(|d| d.is_dir());
    dirs
}

#[cfg(feature = "_tera")]
fn run<W: Write>(dirs: &[PathBuf], w: &mut W) -> Result<(), MigrateError> {
    writeln!(w, "checking templates...")?;
    let mut failed = 0usize;
    for (set, sources) in builtin_sets() {
        match crate::templates::extensions::builtin_html_tera(sources.iter().copied()) {
            Ok(t) => writeln!(
                w,
                "  ok    built-in {set}: {} template(s)",
                t.get_template_names().count()
            )?,
            Err(e) => {
                failed += 1;
                writeln!(w, "  ERROR built-in {set}:\n{e}")?;
            }
        }
    }
    if dirs.is_empty() {
        writeln!(
            w,
            "  no template dir found (templates/); name one with --dir <path>"
        )?;
    }
    for dir in dirs {
        if !dir.is_dir() {
            failed += 1;
            writeln!(w, "  ERROR {}: not a directory", dir.display())?;
            continue;
        }
        match load_dir(dir) {
            Ok(n) => writeln!(w, "  ok    {}: {n} template(s)", dir.display())?,
            Err(report) => {
                failed += 1;
                writeln!(w, "  ERROR {}:\n{report}", dir.display())?;
            }
        }
    }
    if failed > 0 {
        return Err(MigrateError::Validation(format!(
            "check --templates: {failed} template set(s) failed to load"
        )));
    }
    writeln!(w, "all templates load")?;
    Ok(())
}

/// The framework's bundled template sets this build serves.
#[cfg(feature = "_tera")]
fn builtin_sets() -> Vec<(&'static str, &'static [(&'static str, &'static str)])> {
    #[allow(unused_mut)]
    let mut sets: Vec<(&str, &[(&str, &str)])> = Vec::new();
    #[cfg(feature = "admin")]
    sets.push(("admin", crate::admin::templates::TEMPLATES));
    #[cfg(all(feature = "tenancy", feature = "admin"))]
    sets.push(("tenant admin", crate::tenancy::admin::TENANT_TEMPLATES));
    #[cfg(feature = "tenancy")]
    sets.push((
        "operator console",
        crate::tenancy::operator_console::OPERATOR_TEMPLATES,
    ));
    #[cfg(feature = "template_views")]
    sets.push((
        "error pages",
        crate::http::error_pages::layer::BUILTIN_TEMPLATES,
    ));
    sets
}

/// Load `dir/**/*` the way the app does; the error names each file as
/// `dir/name:line:col`.
#[cfg(feature = "_tera")]
fn load_dir(dir: &Path) -> Result<usize, String> {
    let mut tera = check_tera();
    let glob = format!("{}/**/*", dir.display().to_string().trim_end_matches('/'));
    match crate::templates::extensions::load_glob(&mut tera, &glob) {
        Ok(()) => Ok(tera.get_template_names().count()),
        Err(e) => Err(e
            .to_string()
            .replace("--> ", &format!("--> {}/", dir.display()))),
    }
}

/// [`html_tera`](crate::templates::extensions::html_tera) plus the names
/// apps register with runtime input (translator, asset manifest), empty:
/// the check loads, it does not render.
#[cfg(feature = "_tera")]
fn check_tera() -> tera::Tera {
    let mut tera = crate::templates::extensions::html_tera();
    let translator =
        std::sync::Arc::new(crate::i18n::Translator::new(crate::i18n::Locale::new("en")));
    crate::i18n::tera_tags::register(&mut tera, translator);
    #[cfg(feature = "_http_layers")]
    crate::http::static_files::AssetManifest::default().register_tera(&mut tera);
    tera
}

#[cfg(all(test, feature = "template_views"))]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    fn run_on(dir: &Path) -> (Result<(), MigrateError>, String) {
        let mut out = Vec::new();
        let dir = dir.display().to_string();
        let r = check_templates_cmd(&args(&["--templates", "--dir", &dir]), &mut out);
        (r, String::from_utf8(out).unwrap())
    }

    #[test]
    fn good_templates_pass() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("base.html"),
            "<b>{% block c %}{% endblock %}</b>",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("blog")).unwrap();
        std::fs::write(
            dir.path().join("blog/post.html"),
            r#"{% extends "base.html" %}{% block c %}{{ n | intcomma }} {{ t | truncatewords(count=3) }}{% endblock %}"#,
        )
        .unwrap();
        let (r, out) = run_on(dir.path());
        assert!(r.is_ok(), "{out}");
        assert!(out.contains(": 2 template(s)"), "{out}");
        assert!(out.contains("all templates load"), "{out}");
    }

    /// Every broken file is named with its line, and the check fails.
    #[test]
    fn syntax_errors_in_every_file_are_reported_with_file_and_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.html"), "ok\n{% if x %}\nno end").unwrap();
        std::fs::write(dir.path().join("b.html"), "line1\nline2 {{ x | }}").unwrap();
        std::fs::write(dir.path().join("c.html"), "fine").unwrap();
        let (r, out) = run_on(dir.path());
        assert!(r.is_err(), "{out}");
        let d = dir.path().display();
        assert!(out.contains(&format!("--> {d}/a.html:")), "{out}");
        assert!(out.contains(&format!("--> {d}/b.html:2:")), "{out}");
    }

    #[test]
    fn unknown_filters_functions_and_includes_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("p.html"),
            "{{ x | no_such_filter }}\n{{ no_such_fn() }}\n{% include \"missing.html\" %}",
        )
        .unwrap();
        let (r, out) = run_on(dir.path());
        assert!(r.is_err(), "{out}");
        assert!(out.contains("Unknown filter `no_such_filter`"), "{out}");
        assert!(out.contains("Unknown function `no_such_fn`"), "{out}");
        assert!(out.contains("Unknown template `missing.html`"), "{out}");
        assert!(
            out.contains(&format!("--> {}/p.html:1:", dir.path().display())),
            "{out}"
        );
    }

    /// Names apps register with runtime input don't fail the check.
    #[test]
    fn translator_and_asset_names_are_known() {
        let dir = tempfile::tempdir().unwrap();
        let mut src = r#"{{ translate(key="hi") }} {{ "hi" | translate }}"#.to_owned();
        // The asset manifest names exist only with the HTTP layers.
        if cfg!(feature = "_http_layers") {
            src.push_str(r#" {{ asset_url(name="a.css") }}"#);
        }
        std::fs::write(dir.path().join("p.html"), src).unwrap();
        let (r, out) = run_on(dir.path());
        assert!(r.is_ok(), "{out}");
    }

    #[test]
    fn a_missing_dir_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (r, out) = run_on(&dir.path().join("nope"));
        assert!(r.is_err(), "{out}");
        assert!(out.contains("not a directory"), "{out}");
    }

    #[test]
    fn bad_arguments_are_refused() {
        let mut out = Vec::new();
        for a in [&["--templates", "--dir"][..], &["--templates", "--bogus"]] {
            assert!(check_templates_cmd(&args(a), &mut out).is_err(), "{a:?}");
        }
    }
}
