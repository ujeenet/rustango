#![cfg(all(feature = "sqlite", feature = "tenancy"))]
//! Durable provisioning runs.
//!
//! Four things have to hold, and each of them is a failure mode that
//! only shows up in production:
//!
//! * a run **replays** from persistence, so a console that connects
//!   after the POST still sees the opening steps;
//! * a run started on one pod is **readable from another**;
//! * a failed run leaves **nothing that resolves and serves**; and
//! * the stored row **never contains a password**.

use rustango::sql::{sqlx, FetcherPool as _};
use rustango::tenancy::provision::{self, MigrationsOutcome, ProvisionRequest};
use rustango::tenancy::provision_store::{self as store, RunState};
use rustango::tenancy::TenantPools;

async fn registry() -> (TenantPools<sqlx::Sqlite>, String, tempfile::TempDir) {
    let tmpdir = tempfile::tempdir().expect("tempdir");
    let db_path = tmpdir.path().join("registry.db");
    let url = format!("sqlite://{}?mode=rwc", db_path.display());
    let pool = rustango::sql::SqlitePool::connect(&url)
        .await
        .expect("sqlite connect");
    (TenantPools::<sqlx::Sqlite>::new(pool), url, tmpdir)
}

async fn migrate_registry(pools: &TenantPools<sqlx::Sqlite>, url: &str, dir: &std::path::Path) {
    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools,
        url,
        dir,
        vec!["migrate-registry".to_owned()],
        &mut buf,
    )
    .await
    .expect("migrate-registry");
}

/// The tables arrive through the generated system-migration chain, the
/// same way `rustango_org_hosts` does — no hand-written DDL anywhere.
#[tokio::test]
async fn the_run_tables_come_from_the_registry_migration_chain() {
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;

    let pool = rustango::sql::SqlitePool::connect(&url)
        .await
        .expect("connect");
    let names: Vec<(String,)> =
        sqlx::query_as("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&pool)
            .await
            .expect("list tables");
    let names: Vec<&str> = names.iter().map(|(n,)| n.as_str()).collect();

    assert!(
        names.contains(&"rustango_provisioning_runs"),
        "runs table missing: {names:?}"
    );
    assert!(
        names.contains(&"rustango_provisioning_events"),
        "events table missing: {names:?}"
    );
}

/// A recorded run is replayable from the beginning, in order, by
/// something that was not watching while it happened. This is the whole
/// reason the events are in a table rather than a broadcast channel.
#[tokio::test]
async fn a_run_replays_in_order_for_a_subscriber_that_was_not_there() {
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;

    let tenant_db = _tmp.path().join("replay.db");
    let request = ProvisionRequest::database(
        "replay",
        format!("sqlite://{}?mode=rwc", tenant_db.display()),
    );

    // No observer at all — nobody watching live.
    let (run, outcome) = provision::provision_tenant_recorded(
        &pools,
        &url,
        migrations.path(),
        &rustango::testkit::routed(request.clone()),
        None,
        Some("cli"),
        None,
    )
    .await
    .expect("provision");

    let run_id = run.id.get().copied().expect("run id");
    assert_eq!(RunState::parse(&run.state), RunState::Succeeded);
    assert_eq!(run.org_id, Some(outcome.org_id));

    // Replay the whole log.
    let registry_pool = pools.registry_pool();
    let events = store::events_since(&registry_pool, run_id, 0)
        .await
        .expect("replay");
    assert!(!events.is_empty(), "a run should leave a log");

    // `seq` is dense and ordered — `Last-Event-ID` counts on it.
    let seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
    let expected: Vec<i64> = (1..=seqs.len() as i64).collect();
    assert_eq!(seqs, expected, "seq must be dense and ordered: {seqs:?}");

    // The opening step is there, which a broadcast bus would have lost.
    let steps: Vec<&str> = events.iter().map(|e| e.step.as_str()).collect();
    assert_eq!(steps.first(), Some(&"validate"), "{steps:?}");
    assert!(steps.contains(&"activate"), "{steps:?}");

    // And a reconnect resumes from where it left off.
    let tail = store::events_since(&registry_pool, run_id, seqs[2])
        .await
        .expect("resume");
    assert_eq!(tail.len(), events.len() - 3);
    assert_eq!(tail.first().map(|e| e.seq), Some(seqs[3]));
}

/// A run written by one connection is readable from another — the
/// stand-in for a second pod, which is the case in-process state gets
/// wrong.
#[tokio::test]
async fn a_run_is_readable_from_a_separate_connection() {
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;

    let tenant_db = _tmp.path().join("otherpod.db");
    let request = ProvisionRequest::database(
        "otherpod",
        format!("sqlite://{}?mode=rwc", tenant_db.display()),
    );
    let (run, _) = provision::provision_tenant_recorded(
        &pools,
        &url,
        migrations.path(),
        &rustango::testkit::routed(request.clone()),
        None,
        None,
        None,
    )
    .await
    .expect("provision");
    let run_id = run.id.get().copied().expect("run id");

    // A completely separate pool — as far as this process is
    // concerned, another pod.
    let other = rustango::sql::Pool::Sqlite(
        rustango::sql::SqlitePool::connect(&url)
            .await
            .expect("second pool"),
    );
    let seen = store::run_by_id(&other, run_id)
        .await
        .expect("read")
        .expect("the run should be visible");
    assert_eq!(seen.slug, "otherpod");
    assert_eq!(RunState::parse(&seen.state), RunState::Succeeded);
    assert!(!store::events_since(&other, run_id, 0)
        .await
        .expect("events")
        .is_empty());
}

/// The stored URL must never carry a password. The single most likely
/// place for a credential to escape into a log or an HTTP response.
#[tokio::test]
async fn the_stored_url_never_contains_the_password() {
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;
    let registry_pool = pools.registry_pool();

    // Straight at the store, with a URL shaped like a real one. (The
    // engine would refuse to connect to this, which is beside the
    // point — redaction happens on the way in.)
    let run = store::open_run(
        &registry_pool,
        "secretive",
        "database",
        "postgres",
        Some("postgres://app:hunter2@db.internal:5432/acme"),
        Some("operator@example.com"),
        None,
    )
    .await
    .expect("open run");

    assert_eq!(
        run.database_url.as_deref(),
        Some("postgres://app:***@db.internal:5432/acme"),
        "the password must be gone before it is stored"
    );

    // And nothing reading the row back can recover it.
    let run_id = run.id.get().copied().expect("id");
    let read = store::run_by_id(&registry_pool, run_id)
        .await
        .expect("read")
        .expect("row");
    assert!(
        !read.database_url.unwrap_or_default().contains("hunter2"),
        "password survived a round-trip"
    );
}

/// **The disposition decision.** A run that fails at the migrate step
/// leaves an `Org` row — an operator needs to see what was half-made —
/// but it is inactive, so nothing resolves to it.
#[tokio::test]
async fn a_failed_migration_leaves_an_inactive_tenant_and_a_failed_run() {
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;

    // A migration directory with a broken tenant-scoped migration:
    // two files creating the same table, so the second collides.
    let broken = tempfile::tempdir().expect("broken dir");
    for name in ["0001_make", "0002_again"] {
        let mig = rustango::migrate::Migration {
            name: name.to_owned(),
            created_at: "2026-09-10T00:00:00Z".into(),
            prev: None,
            atomic: true,
            scope: rustango::migrate::MigrationScope::Tenant,
            replaces: Vec::new(),
            merges: Vec::new(),
            snapshot: serde_json::from_value(serde_json::json!({
                "tables": [{
                    "name": "collide", "model": "T",
                    "fields": [{"name": "id", "column": "id", "ty": "i64",
                                "nullable": false, "primary_key": true}]
                }]
            }))
            .unwrap(),
            forward: vec![rustango::migrate::Operation::Schema(
                rustango::migrate::SchemaChange::CreateTable("collide".into()),
            )],
        };
        rustango::migrate::file::write(&broken.path().join(format!("{name}.json")), &mig).unwrap();
    }

    let tenant_db = _tmp.path().join("broken.db");
    let request = ProvisionRequest::database(
        "broken",
        format!("sqlite://{}?mode=rwc", tenant_db.display()),
    );
    let (run, outcome) = provision::provision_tenant_recorded(
        &pools,
        &url,
        broken.path(),
        &rustango::testkit::routed(request.clone()),
        None,
        None,
        None,
    )
    .await
    .expect("provisioning itself succeeds — the migration is what fails");

    assert!(
        matches!(outcome.migrations, MigrationsOutcome::Failed(_)),
        "{:?}",
        outcome.migrations
    );
    assert_eq!(RunState::parse(&run.state), RunState::Failed);
    assert!(run.error.is_some(), "a failed run must say why");
    assert!(run.finished_at.is_some(), "a failed run is still finished");

    // The row exists — and does not serve.
    let registry_pool = pools.registry_pool();
    let orgs = rustango::core::tenant::Org::objects()
        .fetch(&registry_pool)
        .await
        .expect("fetch orgs");
    assert_eq!(
        orgs.len(),
        1,
        "the half-made tenant is kept for the operator"
    );
    assert!(
        !orgs[0].active,
        "a tenant whose migrations failed must not resolve"
    );

    // And the log names the step that failed.
    let run_id = run.id.get().copied().expect("id");
    let events = store::events_since(&registry_pool, run_id, 0)
        .await
        .expect("events");
    assert!(
        events
            .iter()
            .any(|e| e.step == "migrate" && e.status == "failed"),
        "{:?}",
        events
            .iter()
            .map(|e| (&e.step, &e.status))
            .collect::<Vec<_>>()
    );
    assert!(
        events
            .iter()
            .any(|e| e.step == "activate" && e.status == "skipped"),
        "activation must be skipped, not attempted"
    );
}

/// A run that fails *before* the row lands leaves no tenant at all, and
/// still closes rather than sitting in `running` forever.
#[tokio::test]
async fn a_run_that_fails_early_still_closes() {
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;

    // Another backend's URL: rejected at Validate.
    let request = ProvisionRequest::database("nowhere", "postgres://u@db.invalid/nowhere");

    let err = provision::provision_tenant_recorded(
        &pools,
        &url,
        migrations.path(),
        &rustango::testkit::routed(request.clone()),
        None,
        None,
        None,
    )
    .await
    .expect_err("must be rejected");
    assert!(
        err.to_string().contains("registry runs on sqlite"),
        "got: {err}"
    );

    let registry_pool = pools.registry_pool();
    let runs: Vec<store::ProvisioningRun> = store::ProvisioningRun::objects()
        .fetch(&registry_pool)
        .await
        .expect("fetch runs");
    assert_eq!(runs.len(), 1, "the attempt is still recorded");
    assert_eq!(RunState::parse(&runs[0].state), RunState::Failed);
    assert!(
        runs[0].finished_at.is_some(),
        "a run must never be left in `running`"
    );
    assert_eq!(runs[0].org_id, None, "no tenant was created");
}

/// The idempotency key is unique, so two deliveries of one event cannot
/// both open a run — the constraint, not the handler, is what wins.
#[tokio::test]
async fn an_idempotency_key_cannot_open_two_runs() {
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;
    let registry_pool = pools.registry_pool();

    store::open_run(
        &registry_pool,
        "once",
        "database",
        "sqlite",
        None,
        None,
        Some("evt-1"),
    )
    .await
    .expect("first");
    let second = store::open_run(
        &registry_pool,
        "twice",
        "database",
        "sqlite",
        None,
        None,
        Some("evt-1"),
    )
    .await;
    assert!(second.is_err(), "the unique constraint must refuse this");

    let found = store::run_by_idempotency_key(&registry_pool, "evt-1")
        .await
        .expect("lookup")
        .expect("the first run");
    assert_eq!(found.slug, "once");
}

/// Pruning removes finished runs and their events, and leaves
/// unfinished ones alone however old — one stuck in `running` is
/// evidence of a pod that died, which is what someone comes looking for.
#[tokio::test]
async fn pruning_removes_finished_runs_and_keeps_unfinished_ones() {
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;
    let registry_pool = pools.registry_pool();

    let done = store::open_run(
        &registry_pool,
        "done",
        "database",
        "sqlite",
        None,
        None,
        None,
    )
    .await
    .expect("open");
    let done_id = done.id.get().copied().expect("id");
    store::append_event_text(
        &registry_pool,
        done_id,
        1,
        "validate",
        "ok",
        &store::RunText::default(),
    )
    .await
    .expect("event");
    store::finish_run_text(&registry_pool, done_id, RunState::Succeeded, None)
        .await
        .expect("finish");

    let stuck = store::open_run(
        &registry_pool,
        "stuck",
        "database",
        "sqlite",
        None,
        None,
        None,
    )
    .await
    .expect("open");
    let stuck_id = stuck.id.get().copied().expect("id");

    let cutoff = chrono::Utc::now() + chrono::Duration::minutes(1);
    let removed = store::prune_runs(&registry_pool, cutoff)
        .await
        .expect("prune");
    assert_eq!(removed, 1, "only the finished run should go");

    assert!(store::run_by_id(&registry_pool, done_id)
        .await
        .expect("read")
        .is_none());
    assert!(store::events_since(&registry_pool, done_id, 0)
        .await
        .expect("events")
        .is_empty());
    assert!(
        store::run_by_id(&registry_pool, stuck_id)
            .await
            .expect("read")
            .is_some(),
        "an unfinished run must survive pruning at any age"
    );
}

/// A failed create is what keeps its half-made tenant off: pruning must not
/// free the tenant to be switched on.
#[tokio::test]
async fn pruning_keeps_the_failed_run_of_a_half_made_tenant() {
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;
    let reg = pools.registry_pool();
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = "half".into();
        o.active = false;
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = Some("sqlite::memory:".into());
    });
    org.insert(&reg).await.expect("org");
    let org_id = org.id.get().copied().expect("id");
    let run = store::open_run(&reg, "half", "database", "sqlite", None, None, None)
        .await
        .expect("open");
    let run_id = run.id.get().copied().expect("id");
    store::attach_org(&reg, run_id, org_id).await.expect("link");
    store::finish_run_text(&reg, run_id, RunState::Failed, None)
        .await
        .expect("finish");

    let cutoff = chrono::Utc::now() + chrono::Duration::minutes(1);
    let removed = store::prune_runs(&reg, cutoff).await.expect("prune");
    assert_eq!(removed, 0);
    assert!(store::org_left_by_failed_run(&reg, org_id).await.unwrap());
}

/// At boot, a run left `running` by a process that died is closed as
/// failed; a live one and a finished one are left alone.
#[tokio::test]
async fn stale_running_runs_are_reaped() {
    use rustango::core::Column as _;
    use rustango::sql::UpdaterPool as _;
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;
    let reg = pools.registry_pool();
    let open = |slug: &'static str| {
        let reg = reg.clone();
        async move {
            let run = store::open_migrate_run(&reg, Some(slug), None)
                .await
                .unwrap();
            run.id.get().copied().unwrap()
        }
    };
    let (dead, live, done) = (open("dead").await, open("live").await, open("done").await);
    for id in [dead, done] {
        store::ProvisioningRun::objects()
            .where_(store::ProvisioningRun::id.eq(id))
            .update()
            .set(
                "started_at",
                chrono::Utc::now() - chrono::Duration::hours(2),
            )
            .execute(&reg)
            .await
            .unwrap();
    }
    store::finish_run_text(&reg, done, RunState::Succeeded, None)
        .await
        .unwrap();

    let reaped = store::reap_stale_runs(&reg, std::time::Duration::from_secs(3600))
        .await
        .unwrap();
    assert_eq!(reaped, 1);
    let state = |id| {
        let reg = reg.clone();
        async move { RunState::parse(&store::run_by_id(&reg, id).await.unwrap().unwrap().state) }
    };
    assert_eq!(state(dead).await, RunState::Failed);
    assert_eq!(state(live).await, RunState::Running);
    assert_eq!(state(done).await, RunState::Succeeded);
}

/// A run closed as interrupted keeps that state when its task, still
/// alive after all, finishes later.
#[tokio::test]
async fn a_reaped_run_is_not_flipped_back_by_its_task() {
    use rustango::core::Column as _;
    use rustango::sql::UpdaterPool as _;
    let (pools, url, _tmp) = registry().await;
    let migrations = tempfile::tempdir().expect("migrations dir");
    migrate_registry(&pools, &url, migrations.path()).await;
    let reg = pools.registry_pool();
    let run = store::open_migrate_run(&reg, Some("slow"), None)
        .await
        .unwrap();
    let id = run.id.get().copied().unwrap();
    store::ProvisioningRun::objects()
        .where_(store::ProvisioningRun::id.eq(id))
        .update()
        .set(
            "started_at",
            chrono::Utc::now() - chrono::Duration::hours(2),
        )
        .execute(&reg)
        .await
        .unwrap();
    assert_eq!(
        store::reap_stale_runs(&reg, std::time::Duration::from_secs(3600))
            .await
            .unwrap(),
        1
    );
    store::finish_run_text(&reg, id, RunState::Succeeded, None)
        .await
        .unwrap();
    let state = store::run_by_id(&reg, id).await.unwrap().unwrap().state;
    assert_eq!(RunState::parse(&state), RunState::Failed);
}
