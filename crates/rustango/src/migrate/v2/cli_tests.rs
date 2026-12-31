use super::*;
use crate::manage::migrate;
use crate::migrate::v2::check::Finding;
use crate::migrate::v2::run::Options;
use crate::migrate::v2::{check, run};
use serde_json::json;
use std::fs;

async fn sqlite(tmp: &Path) -> Pool {
    let url = format!("sqlite:{}?mode=rwc", tmp.join("cli.db").display());
    // A loaded CI disk can stall the first open past the 5 s default.
    Pool::connect_diagnosed(&url, std::time::Duration::from_secs(30))
        .await
        .unwrap()
}

async fn cli(pool: &Pool, dir: &Path, args: &[&str]) -> Result<String, MigrateError> {
    let mut out = Vec::new();
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    migrate::run_with_writer(pool, dir, args, &mut out).await?;
    Ok(String::from_utf8(out).unwrap())
}

fn v2_project(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let create = json!({"op": "create_table", "v": 1, "table": {"name": "cl_t", "scope": "tenant",
        "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}});
    let add = json!({"op": "add_column", "v": 1, "table": "cl_t",
        "column": {"column": "n", "ty": "i32", "nullable": true}});
    for (id, parents, op) in [
        ("0001_t", json!([]), create),
        ("0002_n", json!(["0001_t"]), add),
    ] {
        let f = json!({"engine": 2, "format": 1, "id": id, "app": "project",
            "parents": parents, "target": "tenant", "operations": [op]});
        fs::write(dir.join(format!("{id}.json")), f.to_string()).unwrap();
    }
}

#[tokio::test]
async fn every_dbmigrate_verb_refuses_a_v1_project() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("0001_initial.json"),
        r#"{"name": "0001_initial", "created_at": "", "snapshot": {"tables": []}, "forward": []}"#,
    )
    .unwrap();
    let pool = sqlite(tmp.path()).await;
    for verb in [
        &["dbmigrate", "make"][..],
        &["dbmigrate", "apply"],
        &["dbmigrate", "down"],
        &["dbmigrate", "status"],
        &["dbmigrate", "check", "--offline"],
        &["dbmigrate", "sql", "0001_initial"],
    ] {
        let e = cli(&pool, &dir, verb).await.unwrap_err().to_string();
        assert!(
            e.contains("`manage migrate`") && e.contains("`manage dbmigrate adopt`"),
            "{verb:?}: {e}"
        );
    }
}

#[tokio::test]
async fn the_verbs_run_a_v2_project() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let pool = sqlite(tmp.path()).await;
    let sql = cli(
        &pool,
        &dir,
        &["dbmigrate", "sql", "0002_n", "--dialect", "all"],
    )
    .await
    .unwrap();
    assert!(
        sql.contains("on postgres") && sql.contains("on mysql"),
        "{sql}"
    );
    assert!(sql.contains("ADD COLUMN"), "{sql}");
    let out = cli(&pool, &dir, &["dbmigrate", "apply", "--plan"])
        .await
        .unwrap();
    assert!(out.contains("CREATE TABLE"), "{out}");
    let out = cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    assert!(out.contains("Applied 0002_n"), "{out}");
    let out = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert_eq!(out, "[X] project:0001_t\n[X] project:0002_n\n");
    // QA B4: a typo is refused and `--plan` runs nothing.
    let e = cli(&pool, &dir, &["dbmigrate", "down", "--plna"])
        .await
        .unwrap_err();
    assert!(e.to_string().contains("unknown flag `--plna`"), "{e}");
    let out = cli(&pool, &dir, &["dbmigrate", "down", "--plan"])
        .await
        .unwrap();
    assert!(
        out.starts_with("-- 0002_n\n") && out.lines().count() > 1,
        "{out}"
    );
    let out = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert_eq!(out, "[X] project:0001_t\n[X] project:0002_n\n");
    let out = cli(&pool, &dir, &["dbmigrate", "down", "--to", "0001_t"])
        .await
        .unwrap();
    assert_eq!(out, "Rolled back 0002_n\n");
    let out = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert_eq!(out, "[X] project:0001_t\n[ ] project:0002_n\n");
    let e = cli(&pool, &dir, &["dbmigrate", "nope"]).await.unwrap_err();
    assert!(e.to_string().contains("unknown verb"), "{e}");
    // The v1 group refuses this project and points here.
    let e = cli(&pool, &dir, &["migrate"]).await.unwrap_err();
    assert!(e.to_string().contains("manage dbmigrate"), "{e}");
}

/// A planned stop shows in status as stopped, resuming on the next run.
#[tokio::test]
async fn status_names_a_planned_stop() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let pool = sqlite(tmp.path()).await;
    let stopping = Options {
        stop: Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            true,
        ))),
        ..Options::default()
    };
    let rep = run::migrate(&pool, &dir, &stopping).await.unwrap();
    assert!(rep.stopped.is_some(), "{rep:?}");
    let out = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert_eq!(
        out,
        "[X] project:0001_t\n[!] project:0002_n (stopped, resumes on the next run)\n"
    );
    let out = cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    assert!(out.contains("Applied 0002_n"), "{out}");
}

/// `apply <earlier id>` rolls back only with --allow-rollback; a pending
/// target applies up to it (decision 6).
#[tokio::test]
async fn apply_to_an_earlier_target_needs_allow_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let pool = sqlite(tmp.path()).await;
    let out = cli(&pool, &dir, &["dbmigrate", "apply", "0001_t"])
        .await
        .unwrap();
    assert_eq!(out, "Applied 0001_t\n");
    cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    let e = cli(&pool, &dir, &["dbmigrate", "apply", "0001_t"])
        .await
        .unwrap_err();
    assert!(e.to_string().contains("--allow-rollback"), "{e}");
    let out = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert_eq!(out, "[X] project:0001_t\n[X] project:0002_n\n");
    let out = cli(
        &pool,
        &dir,
        &["dbmigrate", "apply", "0001_t", "--allow-rollback"],
    )
    .await
    .unwrap();
    assert_eq!(out, "Rolled back 0002_n\n");
}

/// `check --drift` compares the catalog with the state at the applied set:
/// clean after apply, a hand-added column is a difference.
#[tokio::test]
async fn check_drift_reports_a_hand_added_column() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let pool = sqlite(tmp.path()).await;
    cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    let out = cli(&pool, &dir, &["dbmigrate", "check", "--drift"])
        .await
        .unwrap();
    assert!(out.contains("No drift."), "{out}");
    crate::sql::raw_execute_pool(
        "ALTER TABLE cl_t ADD COLUMN stray INTEGER",
        Vec::new(),
        &pool,
    )
    .await
    .unwrap();
    let e = cli(&pool, &dir, &["dbmigrate", "check", "--drift"])
        .await
        .unwrap_err();
    assert!(e.to_string().contains("1 difference"), "{e}");
}

/// Two leaves: `make --merge` writes the merge node over them; `make
/// --rebase` moves one leaf on top of the other instead.
#[tokio::test]
async fn merge_and_rebase_join_two_leaves() {
    let leaf = |id: &str, c: &str| {
        json!({"engine": 2, "format": 1, "id": id, "app": "project", "parents": ["0002_n"],
            "target": "tenant", "operations": [{"op": "add_column", "v": 1, "table": "cl_t",
            "column": {"column": c, "ty": "i32", "nullable": true}}]})
    };
    for verb in ["--merge", "--rebase"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        v2_project(&dir);
        for (id, c) in [("0003_a", "a"), ("0003_b", "b")] {
            fs::write(dir.join(format!("{id}.json")), leaf(id, c).to_string()).unwrap();
        }
        let pool = sqlite(tmp.path()).await;
        assert!(
            cli(&pool, &dir, &["dbmigrate", "apply"]).await.is_err(),
            "two leaves"
        );
        let args: &[&str] = if verb == "--merge" {
            &["dbmigrate", "make", "--merge"]
        } else {
            &["dbmigrate", "make", "--rebase", "0003_b"]
        };
        cli(&pool, &dir, args).await.unwrap();
        let expect = if verb == "--merge" {
            "0004_merge.json"
        } else {
            "0004_b.json"
        };
        assert!(dir.join(expect).exists(), "{verb}");
        cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    }
}

/// `MV2-W012` (6.8): a pending contract file whose expand file is pending
/// too; once the expand file ran, no warning. A batched data op next to a
/// contract op in one file is an error.
#[tokio::test]
async fn a_contract_file_shipped_with_its_expand_file_warns() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let pool = sqlite(tmp.path()).await;
    cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    let write = |id: &str, v: serde_json::Value| {
        fs::write(dir.join(format!("{id}.json")), v.to_string()).unwrap();
    };
    write(
        "0003_m",
        json!({"engine": 2, "format": 1, "id": "0003_m", "app": "project", "parents": ["0002_n"],
            "target": "tenant", "operations": [{"op": "add_column", "v": 1, "table": "cl_t",
            "column": {"column": "m", "ty": "i32", "nullable": true}}]}),
    );
    write(
        "0004_drop_n",
        json!({"engine": 2, "format": 1, "id": "0004_drop_n", "app": "project",
            "parents": ["0003_m"], "target": "tenant", "phase": "contract",
            "operations": [{"op": "drop_column", "v": 1, "table": "cl_t", "column": "n",
            "was": {"column": "n", "ty": "i32", "nullable": true}}]}),
    );
    let w012 = |found: &[Finding]| found.iter().any(|f| f.msg.contains("MV2-W012"));
    let found = check::check(&dir, &[Backend::Sqlite], None, Some(&pool))
        .await
        .unwrap();
    assert!(w012(&found), "{found:?}");
    let up_to = Options {
        up_to: Some("0003_m".into()),
        ..Options::default()
    };
    run::migrate(&pool, &dir, &up_to).await.unwrap();
    let found = check::check(&dir, &[Backend::Sqlite], None, Some(&pool))
        .await
        .unwrap();
    assert!(!w012(&found), "{found:?}");
    // A batched data op with a contract op in one file.
    write(
        "0005_mix",
        json!({"engine": 2, "format": 1, "id": "0005_mix", "app": "project",
            "parents": ["0004_drop_n"], "target": "tenant", "operations": [
            {"op": "data_sql", "v": 1, "id": "b_v1", "tables": {"read": ["cl_t"], "write": ["cl_t.m"]},
             "up": {"any": "UPDATE {{t:cl_t}} SET {{c:m}} = 1 WHERE {{batch_range}}"},
             "batch": {"table": "cl_t", "key": "id", "size": 10},
             "down": {"noop": "x"}, "allow": [{"code": "MV2-E028", "reason": "x"}]},
            {"op": "drop_column", "v": 1, "table": "cl_t", "column": "m",
             "was": {"column": "m", "ty": "i32", "nullable": true}}]}),
    );
    let found = check::check(&dir, &[Backend::Sqlite], None, Some(&pool))
        .await
        .unwrap();
    assert!(
        found
            .iter()
            .any(|f| f.msg.contains("batched data op and a contract op")),
        "{found:?}"
    );
}

/// `MV2-W010` warns for a pending batched file only, not one already applied.
#[tokio::test]
async fn the_inline_move_warning_skips_applied_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let pool = sqlite(tmp.path()).await;
    cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    let batched = json!({"engine": 2, "format": 1, "id": "0003_mark", "app": "project",
        "parents": ["0002_n"], "target": "tenant", "operations": [
        {"op": "data_sql", "v": 1, "id": "b_v1", "tables": {"read": ["cl_t"], "write": ["cl_t.n"]},
         "up": {"any": "UPDATE {{t:cl_t}} SET {{c:n}} = 1 WHERE {{batch_range}}"},
         "batch": {"table": "cl_t", "key": "id", "size": 10},
         "down": {"noop": "x"}, "allow": [{"code": "MV2-E028", "reason": "x"}]}]});
    fs::write(dir.join("0003_mark.json"), batched.to_string()).unwrap();
    let w010 = |found: &[Finding]| found.iter().filter(|f| f.msg.contains("MV2-W010")).count();
    let check = || check::check(&dir, &[Backend::Sqlite], None, Some(&pool));
    assert_eq!(w010(&check().await.unwrap()), 1);
    cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    assert_eq!(w010(&check().await.unwrap()), 0);
}

/// `dbmigrate --help` needs no database and names each verb; `manage
/// --help` lists the group.
#[cfg(feature = "manage")]
#[test]
fn help_lists_the_dbmigrate_verbs() {
    for h in ["help", "--help", "-h"] {
        assert!(pool_free(&[h.to_owned()]), "{h}");
    }
    for v in VERBS {
        assert!(HELP.contains(&format!("\n  {v} ")), "{v}");
    }
    let tmp = tempfile::tempdir().unwrap();
    let mut out = Vec::new();
    migrate::run_pool_free(&["--help".to_owned()], tmp.path(), &mut out)
        .unwrap()
        .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("dbmigrate <verb>"));
}

/// `apply --plan` prints SQL and never "Applied"; `apply <id>` with an id
/// no file has runs nothing.
#[tokio::test]
async fn a_plan_applies_nothing_and_an_unknown_id_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let pool = sqlite(tmp.path()).await;
    let out = cli(&pool, &dir, &["dbmigrate", "apply", "--plan"])
        .await
        .unwrap();
    assert!(
        out.contains("CREATE TABLE") && !out.contains("Applied"),
        "{out}"
    );
    let e = cli(&pool, &dir, &["dbmigrate", "apply", "0009_typo"])
        .await
        .unwrap_err();
    assert!(e.to_string().contains("no migration `0009_typo`"), "{e}");
    let status = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert!(!status.contains("[X]"), "nothing ran: {status}");
}

/// The two-leaf error names both fixes as commands; a rebase that does
/// not replay is refused and the original file stays.
#[tokio::test]
async fn two_leaves_name_the_fixes_and_a_bad_rebase_keeps_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    // Both leaves add the same column: either order fails to replay.
    let leaf = |id: &str| {
        json!({"engine": 2, "format": 1, "id": id, "app": "project", "parents": ["0002_n"],
            "target": "tenant", "operations": [{"op": "add_column", "v": 1, "table": "cl_t",
            "column": {"column": "same", "ty": "i32", "nullable": true}}]})
    };
    for id in ["0003_a", "0003_b"] {
        fs::write(dir.join(format!("{id}.json")), leaf(id).to_string()).unwrap();
    }
    let pool = sqlite(tmp.path()).await;
    let e = cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap_err();
    let msg = e.to_string();
    assert!(
        msg.contains("make --merge") && msg.contains("make --rebase 0003_b"),
        "{msg}"
    );
    cli(&pool, &dir, &["dbmigrate", "make", "--rebase", "0003_b"])
        .await
        .unwrap_err();
    assert!(dir.join("0003_b.json").exists(), "the original stays");
    assert!(!dir.join("0004_b.json").exists());
}

/// Every verb refuses an unknown flag instead of running without it.
#[tokio::test]
async fn every_verb_refuses_an_unknown_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let pool = sqlite(tmp.path()).await;
    for verb in [
        &["dbmigrate", "make", "--bogus"][..],
        &["dbmigrate", "status", "--bogus"],
        &["dbmigrate", "check", "--bogus"],
        &["dbmigrate", "check", "--offline", "--bogus"],
        &["dbmigrate", "check", "--drift", "--bogus"],
        &["dbmigrate", "sql", "0002_n", "--bogus"],
        &["dbmigrate", "adopt", "--bogus"],
        &[
            "dbmigrate",
            "squash",
            "project",
            "0001_t..0002_n",
            "--bogus",
        ],
        &["dbmigrate", "squash", "--prune", "0002_squash", "--bogus"],
    ] {
        let e = cli(&pool, &dir, verb).await.unwrap_err().to_string();
        assert!(e.contains("unknown flag `--bogus`"), "{verb:?}: {e}");
    }
    // Nothing ran: no squash file, nothing applied.
    assert!(!dir.join("0002_squash.json").exists());
    let out = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert_eq!(out, "[ ] project:0001_t\n[ ] project:0002_n\n");
}

/// `apply <applied id>` rolls back only its descendants: an unrelated later
/// row in another app is no rollback; with `--plan --allow-rollback` the
/// plan is printed.
#[tokio::test]
async fn apply_an_applied_id_counts_only_its_descendants() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    for (app, id, table) in [("blog", "0001_b", "ap_b"), ("shop", "0001_s", "ap_s")] {
        let folder = tmp.path().join(app).join("migrations");
        fs::create_dir_all(&folder).unwrap();
        let f = json!({"engine": 2, "format": 1, "id": id, "app": app, "parents": [],
            "target": "tenant", "operations": [{"op": "create_table", "v": 1,
            "table": {"name": table, "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
        fs::write(folder.join(format!("{id}.json")), f.to_string()).unwrap();
    }
    let pool = sqlite(tmp.path()).await;
    cli(&pool, &dir, &["dbmigrate", "apply", "blog:0001_b"])
        .await
        .unwrap();
    cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    let out = cli(&pool, &dir, &["dbmigrate", "apply", "blog:0001_b"])
        .await
        .unwrap();
    assert_eq!(out, "Nothing to apply.\n");
    // Real descendants: the plan prints, nothing runs.
    let flat = tmp.path().join("flat");
    let fdir = flat.join("migrations");
    v2_project(&fdir);
    let fpool = sqlite(&flat).await;
    cli(&fpool, &fdir, &["dbmigrate", "apply"]).await.unwrap();
    let out = cli(
        &fpool,
        &fdir,
        &["dbmigrate", "apply", "0001_t", "--plan", "--allow-rollback"],
    )
    .await
    .unwrap();
    assert!(
        out.starts_with("-- 0002_n\n") && out.lines().count() > 1,
        "{out}"
    );
    let out = cli(&fpool, &fdir, &["dbmigrate", "status"]).await.unwrap();
    assert_eq!(out, "[X] project:0001_t\n[X] project:0002_n\n");
}

/// `squash --prune` finds the checkpoint in the folder `--app` names only,
/// and deletes from that folder: never the project's own same-named file.
#[tokio::test]
async fn prune_stays_in_the_checkpoint_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    let mk = |app: &str, id: &str, parents: &[&str], table: &str| {
        json!({"engine": 2, "format": 1, "id": id, "app": app, "parents": parents,
            "target": "tenant", "operations": [{"op": "create_table", "v": 1,
            "table": {"name": table, "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]})
    };
    fs::write(
        dir.join("0001_initial.json"),
        mk("project", "0001_initial", &[], "pr_p").to_string(),
    )
    .unwrap();
    let blog = tmp.path().join("blog").join("migrations");
    fs::create_dir_all(&blog).unwrap();
    for (id, parents, table) in [
        ("0001_initial", &[][..], "pr_b1"),
        ("0002_x", &["0001_initial"][..], "pr_b2"),
    ] {
        fs::write(
            blog.join(format!("{id}.json")),
            mk("blog", id, parents, table).to_string(),
        )
        .unwrap();
    }
    crate::migrate::v2::squash::squash(&dir, &blog, "blog", "0001_initial", "0002_x").unwrap();
    let pool = sqlite(tmp.path()).await;
    let e = cli(
        &pool,
        &dir,
        &[
            "dbmigrate",
            "squash",
            "--prune",
            "0002_squash",
            "--assume-all-applied",
        ],
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("no squash checkpoint"), "{e}");
    assert!(
        dir.join("0001_initial.json").exists(),
        "the project's file was pruned"
    );
    cli(
        &pool,
        &dir,
        &[
            "dbmigrate",
            "squash",
            "--prune",
            "0002_squash",
            "--app",
            "blog",
            "--assume-all-applied",
        ],
    )
    .await
    .unwrap();
    assert!(dir.join("0001_initial.json").exists());
    assert!(!blog.join("0001_initial.json").exists());
    assert!(!blog.join("0002_x.json").exists());
}

/// A bare id two apps have is refused for `apply` and `down --to` even when
/// the ledger holds one of them only.
#[tokio::test]
async fn an_id_two_apps_have_is_refused_by_the_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    for app in ["aa", "bb"] {
        let folder = tmp.path().join(app).join("migrations");
        fs::create_dir_all(&folder).unwrap();
        let create = json!({"op": "create_table", "v": 1, "table": {"name": format!("{app}_t"),
            "scope": "tenant", "fields": [{"column": "id", "ty": "i64", "primary_key": true,
            "nullable": false}]}});
        let f = json!({"engine": 2, "format": 1, "id": "0001_x", "app": app, "parents": [],
            "target": "tenant", "operations": [create]});
        fs::write(folder.join("0001_x.json"), f.to_string()).unwrap();
    }
    let pool = sqlite(tmp.path()).await;
    cli(&pool, &dir, &["dbmigrate", "apply", "aa:0001_x"])
        .await
        .unwrap();
    for args in [
        &["dbmigrate", "apply", "0001_x"][..],
        &["dbmigrate", "down", "--to", "0001_x"],
    ] {
        let e = cli(&pool, &dir, args).await.unwrap_err().to_string();
        assert!(
            e.contains("aa:0001_x") && e.contains("bb:0001_x"),
            "{args:?}: {e}"
        );
    }
    let out = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert_eq!(out, "[X] aa:0001_x\n[ ] bb:0001_x\n");
}

/// `make --app` for an app with no registered model says so.
#[tokio::test]
async fn make_warns_on_an_app_with_no_models() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    let pool = sqlite(tmp.path()).await;
    let out = cli(&pool, &dir, &["dbmigrate", "make", "--app", "mk_no_models"])
        .await
        .unwrap();
    assert!(
        out.contains("warning: app `mk_no_models` has no registered models"),
        "{out}"
    );
    assert!(out.contains("Models seen: none"), "{out}");
    assert!(out.ends_with("No changes detected.\n"), "{out}");
}

/// A pending contract file that drops a fill default: `status` shows the
/// expand's age, `check --drift` the temporary default, `apply` the warning.
#[tokio::test]
async fn a_pending_fill_contract_shows_in_status_drift_and_apply() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let add = json!({"op": "add_column", "v": 1, "table": "cl_t",
        "column": {"column": "q", "ty": "i32", "nullable": false, "default": "5"}});
    let drop = json!({"op": "alter_column", "v": 1, "table": "cl_t", "column": "q",
        "changes": {"default": {"from": "5", "to": null}}});
    for (id, parent, op, phase) in [
        ("0003_q", "0002_n", add, None),
        ("0004_q_contract", "0003_q", drop, Some("contract")),
    ] {
        let mut f = json!({"engine": 2, "format": 1, "id": id, "app": "project",
            "parents": [parent], "target": "tenant", "operations": [op]});
        if let Some(p) = phase {
            f["phase"] = json!(p);
        }
        fs::write(dir.join(format!("{id}.json")), f.to_string()).unwrap();
    }
    let pool = sqlite(tmp.path()).await;
    cli(&pool, &dir, &["dbmigrate", "apply", "0003_q"])
        .await
        .unwrap();
    let out = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert!(
        out.ends_with(
            "[ ] project:0004_q_contract (contract; its expand file was applied 0 day(s) ago)\n"
        ),
        "{out}"
    );
    let out = cli(&pool, &dir, &["dbmigrate", "check", "--drift"])
        .await
        .unwrap();
    assert_eq!(
        out,
        "note: `cl_t.q` keeps a temporary default until contract file 0004_q_contract runs\n\
         No drift.\n"
    );
    let out = cli(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    assert!(
        out.starts_with("Contract file 0004_q_contract runs now: old code must be gone.")
            && out.contains("Applied 0004_q_contract"),
        "{out}"
    );
    let out = cli(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
    assert!(out.ends_with("[X] project:0004_q_contract\n"), "{out}");
}

/// `--app project` is the flat folder, for `make --data-rust` as for `make`:
/// the file goes beside the others, with the next number.
#[tokio::test]
async fn app_project_means_the_flat_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    v2_project(&dir);
    let pool = sqlite(tmp.path()).await;
    cli(
        &pool,
        &dir,
        &[
            "dbmigrate",
            "make",
            "--app",
            "project",
            "--data-rust",
            "fill_n",
            "--tables",
            "cl_t",
        ],
    )
    .await
    .unwrap();
    assert!(dir.join("0003_fill_n.json").exists());
    assert!(!tmp.path().join("project").exists());
}
