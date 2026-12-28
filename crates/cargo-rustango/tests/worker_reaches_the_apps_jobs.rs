//! A scaffolded worker must be able to name a scaffolded job.
//!
//! `manage make:worker` emits `src/bin/<name>.rs`, and the register
//! example inside it said:
//!
//! ```text
//!   queue.register::<crate::jobs::WelcomeEmail>().await;
//! ```
//!
//! Two things were wrong with that, and together they made the verb
//! produce a worker that could not be finished:
//!
//! 1. A file under `src/bin/` **is its own crate**. `crate::` there
//!    means the worker binary, so the path could never resolve to the
//!    project's code no matter what the project contained.
//! 2. `cargo rustango new` wrote no `src/lib.rs` at all, so there was
//!    no library for a binary to reach into even with the right path.
//!    Both committed examples had hand-written a `lib.rs` to get past
//!    this, which is precisely the tell.
//!
//! The property is end-to-end and cannot be asserted on template
//! strings: generate a project, scaffold a job and a worker with the
//! project's own verbs, follow the advice each verb prints, and
//! compile.
//!
//! `#[ignore]` because it compiles rustango twice over.
//!
//! `scaffolded_projects` in `ci.yml` names this suite explicitly, since an
//! `--ignored` run scoped to another `--test` does not reach it.

use std::path::{Path, PathBuf};
use std::process::Command;

fn rustango_crate() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .join("rustango")
}

/// Only meaningful inside the repo — the published tarball carries this
/// file but not `crates/rustango`.
fn in_repo() -> bool {
    rustango_crate().join("Cargo.toml").is_file()
}

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustango-worker-jobs-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    ));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

/// One target dir for the whole file, so rustango compiles once.
fn shared_target() -> PathBuf {
    std::env::temp_dir().join("rustango-scaffold-target")
}

/// Run one of the project's own management verbs via `cargo run`.
///
/// Deliberately the real path a user takes, not a direct call into
/// `rustango::migrate`: it also proves the verb dispatches without a
/// database, which a fresh project has no way to provide yet.
fn manage(root: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["run", "--quiet", "--"])
        .args(args)
        .env("CARGO_TARGET_DIR", shared_target())
        .env("CARGO_INCREMENTAL", "0")
        // Pick deps the running toolchain supports; the repo pins 1.94.
        .env("CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS", "fallback")
        .output()
        .unwrap_or_else(|e| panic!("run manage {args:?}: {e}"));
    assert!(
        out.status.success(),
        "`cargo run -- {}` failed:\n{}{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `cargo check --all-targets`, returning (compiled, probe warnings, log).
fn check(root: &Path) -> (bool, usize, String) {
    let out = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "check",
            "--all-targets",
            "--message-format=json-diagnostic-rendered-ansi",
        ])
        .env("CARGO_TARGET_DIR", shared_target())
        .env("CARGO_INCREMENTAL", "0")
        // Pick deps the running toolchain supports; the repo pins 1.94.
        .env("CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS", "fallback")
        .output()
        .expect("run cargo check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let warnings = stdout
        .lines()
        .filter(|l| l.contains(r#""reason":"compiler-message""#))
        .filter(|l| l.contains("probe"))
        .filter(|l| l.contains(r#""level":"warning""#))
        .count();
    let log = format!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
    (out.status.success(), warnings, log)
}

/// Uncomment the `queue.register::<..>()` line the worker ships as an
/// example and the trait import it needs, exactly as a user would.
fn uncomment_register(src: &str) -> String {
    src.lines()
        .map(|line| match line.find("//") {
            Some(i)
                if line.contains("queue.register::<")
                    || line.contains("jobs::JobRegistry as _;") =>
            {
                let indent = &line[..i];
                let code = line[i + 2..].trim_start();
                format!("{indent}{code}")
            }
            _ => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
#[ignore = "compiles rustango; run with --ignored"]
fn a_generated_worker_compiles_against_a_generated_job() {
    if !in_repo() {
        eprintln!("skipping: crates/rustango not alongside — not a repo checkout");
        return;
    }
    let work = scratch();

    let out = Command::new(env!("CARGO_BIN_EXE_cargo-rustango"))
        .current_dir(&work)
        .args(["rustango", "new", "probe", "--template", "fullstack"])
        .arg("--rustango-path")
        .arg(rustango_crate())
        .output()
        .expect("run the scaffolder");
    assert!(
        out.status.success(),
        "scaffolding failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let root = work.join("probe");

    // The library target is the whole precondition: without it a binary
    // under `src/bin/` has nothing to import.
    let lib_rs = root.join("src/lib.rs");
    assert!(
        lib_rs.is_file(),
        "`cargo rustango new` wrote no src/lib.rs, so a worker binary has no \
         library to reach into and `make:worker` cannot be completed"
    );

    // `make:job` before `make:worker`: the second binary makes plain
    // `cargo run` ambiguous, which is what the verb warns about.
    let job_out = manage(&root, &["make:job", "WelcomeEmail"]);
    assert!(
        root.join("src/welcome_email.rs").is_file(),
        "make:job wrote no src/welcome_email.rs; got:\n{job_out}"
    );
    assert!(
        job_out.contains("pub mod welcome_email;") && job_out.contains("src/lib.rs"),
        "with a library target present, make:job must add `pub mod ...;` in \
         src/lib.rs — `mod` in main.rs would hide the job from src/bin/. Got:\n{job_out}"
    );

    let worker_out = manage(&root, &["make:worker", "Drain"]);
    let worker_path = root.join("src/bin/drain.rs");
    assert!(
        worker_path.is_file(),
        "make:worker wrote no src/bin/drain.rs; got:\n{worker_out}"
    );

    let worker_src = std::fs::read_to_string(&worker_path).expect("read the worker");
    assert!(
        worker_src.contains("probe::welcome_email::WelcomeEmail"),
        "the worker's register example must name the project crate. `crate::` \
         inside src/bin/ is the worker's own crate and can never resolve. Got:\n{worker_src}"
    );

    let lib_src = std::fs::read_to_string(&lib_rs).expect("read lib.rs");
    assert!(lib_src.contains("pub mod welcome_email;"), "{lib_src}");
    std::fs::write(&worker_path, uncomment_register(&worker_src)).expect("patch the worker");

    let (ok, warnings, log) = check(&root);
    let _ = std::fs::remove_dir_all(&work);
    assert!(
        ok,
        "a generated worker registering a generated job did not compile:\n{log}"
    );
    assert_eq!(
        warnings, 0,
        "it compiled but emitted {warnings} warning(s); a freshly generated \
         project must be clean:\n{log}"
    );
}

/// The helper above must actually uncomment, or the test would compile
/// a worker that registers nothing and still pass.
#[test]
fn uncomment_register_produces_code() {
    let src = concat!(
        "// use rustango::jobs::JobRegistry as _;\n",
        "    //   queue.register::<probe::welcome_email::WelcomeEmail>().await;\n",
        "    // an ordinary comment\n",
        "    queue.start().await;",
    );
    let out = uncomment_register(src);
    assert!(
        out.contains("    queue.register::<probe::welcome_email::WelcomeEmail>().await;"),
        "the register line must come back as code, indentation intact: {out:?}"
    );
    assert!(
        out.contains("\nuse rustango::jobs::JobRegistry as _;")
            || out.starts_with("use rustango::jobs::JobRegistry as _;"),
        "the trait import must come back too: {out:?}"
    );
    assert!(
        out.contains("    // an ordinary comment"),
        "only the register line may be uncommented: {out:?}"
    );
}

/// The code `make:api_routes`, `make:form` and `make:scheduled` write, wired
/// in exactly as their hints say, compiles with no warning.
#[test]
#[ignore = "compiles rustango; run with --ignored"]
fn generator_hints_compile_as_printed() {
    if !in_repo() {
        eprintln!("skipping: crates/rustango not alongside — not a repo checkout");
        return;
    }
    let work = scratch();
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-rustango"))
        .current_dir(&work)
        .args(["rustango", "new", "probe", "--template", "fullstack"])
        .arg("--rustango-path")
        .arg(rustango_crate())
        .output()
        .expect("run the scaffolder");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let root = work.join("probe");
    let append = |rel: &str, line: &str| {
        let path = root.join(rel);
        let src = std::fs::read_to_string(&path).expect(rel);
        std::fs::write(&path, format!("{src}\n{line}\n")).expect(rel);
    };

    manage(&root, &["startapp", "blog"]);
    let hint = manage(&root, &["make:api_routes", "blog"]);
    append("src/blog/mod.rs", "pub mod api_routes;");
    let mount = hint
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with(".nest_with("))
        .unwrap_or_else(|| panic!("no mount line in:\n{hint}"));
    let main = root.join("src/main.rs");
    let src = std::fs::read_to_string(&main).expect("main.rs");
    let anchor = "        .api(urls::api())\n";
    assert!(src.contains(anchor), "{src}");
    let src = src.replacen(anchor, &format!("{anchor}        {mount}\n"), 1);
    std::fs::write(&main, src).expect("main.rs");

    manage(&root, &["make:form", "PostForm"]);

    manage(&root, &["make:scheduled", "Tick"]);
    // Last: a second binary makes plain `cargo run` ambiguous.
    manage(&root, &["make:worker", "Drain"]);
    let tick = std::fs::read_to_string(root.join("src/tick.rs")).expect("tick.rs");
    let snippet: String = tick
        .lines()
        .filter_map(|l| l.strip_prefix("//   "))
        .map(|l| format!("    {l}\n"))
        .collect();
    assert!(snippet.contains("Scheduler::new()"), "{tick}");
    let worker = root.join("src/bin/drain.rs");
    let src = std::fs::read_to_string(&worker).expect("drain.rs");
    let anchor = "    let pool = Pool::connect(&url).await?;\n";
    assert!(src.contains(anchor), "{src}");
    std::fs::write(
        &worker,
        src.replacen(anchor, &format!("{anchor}{snippet}"), 1),
    )
    .expect("drain.rs");

    let (ok, warnings, log) = check(&root);
    let _ = std::fs::remove_dir_all(&work);
    assert!(
        ok,
        "following the generators' hints did not compile:\n{log}"
    );
    assert_eq!(warnings, 0, "{warnings} warning(s):\n{log}");
}

/// A tenant project's `make:viewset` mounts itself and compiles clean; its router carries the auth layer its permission check needs.
#[test]
#[ignore = "compiles rustango; run with --ignored"]
fn tenant_viewset_mounts_as_printed() {
    if !in_repo() {
        eprintln!("skipping: crates/rustango not alongside — not a repo checkout");
        return;
    }
    let work = scratch();
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-rustango"))
        .current_dir(&work)
        .args(["rustango", "new", "probe", "--template", "tenant"])
        .arg("--rustango-path")
        .arg(rustango_crate())
        .output()
        .expect("run the scaffolder");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let root = work.join("probe");

    manage(&root, &["make:viewset", "ItemViewSet", "--model", "Item"]);
    let body = std::fs::read_to_string(root.join("src/item_view_set.rs")).expect("viewset");
    assert!(body.contains(".require_auth("), "{body}");
    let mount = body
        .lines()
        .filter_map(|l| l.strip_prefix("//   "))
        .find(|l| l.starts_with(".merge("))
        .unwrap_or_else(|| panic!("no mount line in:\n{body}"));
    let urls = std::fs::read_to_string(root.join("src/urls.rs")).expect("urls.rs");
    assert!(urls.contains(mount), "not mounted:\n{urls}");

    let (ok, warnings, log) = check(&root);
    let _ = std::fs::remove_dir_all(&work);
    assert!(ok, "the mounted tenant viewset did not compile:\n{log}");
    assert_eq!(warnings, 0, "{warnings} warning(s):\n{log}");
}

/// `make:views` writes pages that compile clean and load, in both templates
/// with HTML; the api one refuses and stays as it was.
#[test]
#[ignore = "compiles rustango; run with --ignored"]
fn make_views_compiles_in_both_html_templates() {
    if !in_repo() {
        eprintln!("skipping: crates/rustango not alongside — not a repo checkout");
        return;
    }
    let work = scratch();
    for template in ["fullstack", "tenant", "api"] {
        // `check` counts the warnings of a package named `probe`.
        let name = format!("probe_{template}");
        let out = Command::new(env!("CARGO_BIN_EXE_cargo-rustango"))
            .current_dir(&work)
            .args(["rustango", "new", &name, "--template", template])
            .arg("--rustango-path")
            .arg(rustango_crate())
            .output()
            .expect("run the scaffolder");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let root = work.join(&name);
        let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap_or_default();
        if template == "api" {
            let out = Command::new(env!("CARGO"))
                .current_dir(&root)
                .args(["run", "-q", "--", "make:views", "Item"])
                .env("CARGO_TARGET_DIR", shared_target())
                .env("CARGO_INCREMENTAL", "0")
                .env("CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS", "fallback")
                .output()
                .expect("run make:views");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{err}");
            assert!(err.contains("has no HTML"), "{err}");
            assert!(!root.join("templates").exists());
            continue;
        }
        manage(&root, &["make:views", "Item"]);
        let (file, mount) = match template {
            "tenant" => ("src/urls.rs", ".merge(crate::item_views::router())"),
            _ => (
                "src/main.rs",
                ".try_nest_with(\"/item\", probe_fullstack::item_views::router)",
            ),
        };
        assert!(read(file).contains(mount), "{file}:\n{}", read(file));
        assert!(read("Dockerfile").contains("COPY templates /app/templates"));
        let loaded = manage(&root, &["check", "--templates"]);
        assert!(loaded.contains("5 template(s)"), "{loaded}");
        let (ok, warnings, log) = check(&root);
        assert!(ok, "{template}: the pages did not compile:\n{log}");
        assert_eq!(warnings, 0, "{template}: {warnings} warning(s):\n{log}");
    }
    let _ = std::fs::remove_dir_all(&work);
}
