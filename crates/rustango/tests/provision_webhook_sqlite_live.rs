#![cfg(all(feature = "sqlite", feature = "tenancy", feature = "webhook"))]
//! Inbound provisioning webhook.
//!
//! The acceptance list, each one a way this goes wrong in production:
//! a forged or unsigned delivery is refused; the signature is checked
//! over the **raw bytes**; a replayed delivery outside the window is
//! refused; a retry returns the first run and creates **no second
//! tenant** — tested concurrently, because that is the real case; and
//! the run is visible exactly like a console-initiated one.

use chrono::Utc;
use rustango::tenancy::decommission::Action;
use rustango::tenancy::org_edit::{apply, OrgPatch};
use rustango::testkit;
use serde_json::{json, Value};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use rustango::core::tenant::{BackendKind, Org};
use rustango::http::webhook::{sign, SignatureFormat};
use rustango::orm::audit::AuditLog;
use rustango::sql::{sqlx, FetcherPool as _};
use rustango::tenancy::provision::Provisioner;
use rustango::tenancy::provision_store as store;
use rustango::tenancy::provision_webhook::{router, UrlPolicy, WebhookConfig, WebhookState};
use rustango::tenancy::{db_server, DbServerSpec, TenantDatabase, TenantPools};
use tower::ServiceExt;

const SECRET: &[u8] = b"shared-secret-at-least-32-bytes-long";
static UNIQ: AtomicU64 = AtomicU64::new(0);

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}{}-{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::SeqCst)
    )
}

struct Booted {
    app: axum::Router,
    pools: Arc<TenantPools<sqlx::Sqlite>>,
    tmp: tempfile::TempDir,
    _migrations: tempfile::TempDir,
}

async fn boot_with(policy: UrlPolicy) -> Booted {
    let tmp = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pool = rustango::sql::SqlitePool::connect(&url)
        .await
        .expect("connect");
    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(pool));
    let migrations = tempfile::tempdir().expect("migrations dir");

    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools.as_ref(),
        &url,
        migrations.path(),
        vec!["migrate-registry".to_owned()],
        &mut buf,
    )
    .await
    .expect("migrate-registry");

    let provisioner = Provisioner::new(pools.clone(), url.clone(), migrations.path()).erased();
    let config = WebhookConfig::new(SECRET.to_vec(), "").with_url_policy(policy);
    let app = router("/hooks/provision", WebhookState::new(config, provisioner));

    Booted {
        app,
        pools,
        tmp,
        _migrations: migrations,
    }
}

/// Template policy pointing at sqlite files under `dir`.
async fn boot(dir_hint: &tempfile::TempDir) -> Booted {
    let template = format!(
        "sqlite://{}/t_{{slug}}.db?mode=rwc",
        dir_hint.path().display()
    );
    boot_with(UrlPolicy::Template(template)).await
}

fn body_for(slug: &str, event_id: &str, ts: i64) -> String {
    json!({
        "event_id": event_id,
        "timestamp": ts,
        "slug": slug,
        "host_pattern": format!("{slug}.localhost"),
    })
    .to_string()
}

fn signed(body: &str) -> String {
    sign(
        SignatureFormat::HexSha256WithPrefix,
        SECRET,
        body.as_bytes(),
    )
    .expect("non-empty key")
}

fn post(body: String, signature: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri("/hooks/provision")
        .header("content-type", "application/json");
    if let Some(sig) = signature {
        b = b.header("x-signature-256", sig);
    }
    b.body(Body::from(body)).unwrap()
}

async fn json_of(resp: axum::response::Response) -> Value {
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// Wait for the spawned provisioning task to finish, so assertions
/// about the tenant are not racing it.
async fn await_run(b: &Booted, run_id: i64) -> store::ProvisioningRun {
    let registry = b.pools.registry_pool();
    for _ in 0..200 {
        if let Ok(Some(run)) = store::run_by_id(&registry, run_id).await {
            if store::RunState::parse(&run.state).is_terminal() {
                return run;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("run {run_id} never reached a terminal state");
}

/// `UrlPolicy::Server`: signup creates the tenant's database itself on a
/// saved server (here a SQLite directory) and records it.
#[tokio::test]
async fn the_server_policy_creates_the_database() {
    let b = boot_with(UrlPolicy::Server("files".to_owned())).await;
    let dir = b.tmp.path().join("tenants");
    fs::create_dir_all(&dir).unwrap();
    let spec = DbServerSpec::default()
        .with_name("files".into())
        .with_backend(BackendKind::Sqlite)
        .with_sqlite_dir(Some(dir.display().to_string()))
        .with_active(true);
    db_server::add(&b.pools.registry_pool(), &spec, None)
        .await
        .expect("save the server");
    let slug = unique("signup");
    let body = body_for(&slug, "evt-server", Utc::now().timestamp());
    let resp = b
        .app
        .clone()
        .oneshot(post(body.clone(), Some(&signed(&body))))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let run_id = json_of(resp).await["run_id"].as_i64().expect("a run id");
    let run = await_run(&b, run_id).await;
    assert_eq!(
        store::RunState::parse(&run.state),
        store::RunState::Succeeded,
        "run failed: {:?}",
        run.error
    );
    assert!(
        dir.join(format!("{slug}.db")).exists(),
        "the database file was not made"
    );
    let records: Vec<TenantDatabase> = TenantDatabase::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    assert!(
        records[0].created && records[0].org_id.is_some(),
        "{records:?}"
    );
}

#[tokio::test]
async fn a_signed_delivery_creates_a_tenant() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("acme");
    let body = body_for(&slug, "evt-create", Utc::now().timestamp());

    let resp = b
        .app
        .clone()
        .oneshot(post(body.clone(), Some(&signed(&body))))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::ACCEPTED,
        "should accept and queue"
    );
    let json = json_of(resp).await;
    assert_eq!(json["duplicate"], json!(false));
    let run_id = json["run_id"].as_i64().expect("a run id to poll");

    let run = await_run(&b, run_id).await;
    assert_eq!(
        store::RunState::parse(&run.state),
        store::RunState::Succeeded,
        "run failed: {:?}",
        run.error
    );

    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert_eq!(orgs.len(), 1);
    assert_eq!(orgs[0].slug, slug);
    assert!(orgs[0].active, "a successful run ends with the tenant live");
    // The template derived the URL — the caller never named a host.
    assert!(
        orgs[0]
            .database_url
            .as_deref()
            .is_some_and(|u| u.contains(&format!("t_{slug}.db"))),
        "url should come from the template: {:?}",
        orgs[0].database_url
    );
}

/// The door's row: made by the webhook, with its run and no URL.
#[tokio::test]
async fn a_delivery_is_on_the_audit_log() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("trail");
    let body = body_for(&slug, "evt-trail", Utc::now().timestamp());
    let signature = signed(&body);
    let sent = b.app.clone().oneshot(post(body, Some(&signature))).await;
    let run_id = json_of(sent.unwrap()).await["run_id"].as_i64().unwrap();
    await_run(&b, run_id).await;
    let registry = b.pools.registry_pool();
    // Written just after the run ends.
    let mut rows = Vec::new();
    for _ in 0..200 {
        let read = AuditLog::objects().filter("entity_table", "rustango_orgs");
        rows = read.fetch(&registry).await.unwrap();
        if !rows.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((&*rows[0].source, &rows[0].entity_pk), ("webhook", &slug));
    let want = json!({"action": "create", "run_id": run_id, "tenant_slug": slug});
    assert_eq!(rows[0].changes, want);
}

/// Without `{slug}` every tenant would open one database.
#[tokio::test]
async fn a_template_without_the_slug_is_refused() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let shared = holder.path().join("shared.db");
    let template = format!("sqlite://{}?mode=rwc", shared.display());
    let b = boot_with(UrlPolicy::Template(template)).await;
    let body = body_for(&unique("fixed"), "evt-fixed", Utc::now().timestamp());
    let signature = signed(&body);
    let resp = b.app.clone().oneshot(post(body, Some(&signature))).await;
    let resp = resp.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let said = json_of(resp).await.to_string();
    assert!(said.contains("{slug}"), "{said}");
    assert!(!said.contains("shared.db"), "the URL leaked: {said}");
    let registry = b.pools.registry_pool();
    let orgs = Org::objects().fetch(&registry).await.unwrap();
    assert!(orgs.is_empty(), "an org was made");
    let runs = store::ProvisioningRun::objects().fetch(&registry).await;
    assert!(runs.unwrap().is_empty(), "a run was opened");
    assert!(!shared.exists(), "the shared file was made");
}

#[tokio::test]
async fn an_unsigned_or_forged_delivery_is_refused_and_creates_nothing() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let body = body_for(&unique("forged"), "evt-forged", Utc::now().timestamp());

    for signature in [None, Some("sha256=deadbeef"), Some("garbage")] {
        let resp = b
            .app
            .clone()
            .oneshot(post(body.clone(), signature))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "signature {signature:?} should have been refused"
        );
    }

    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert!(orgs.is_empty(), "a refused delivery must create nothing");
    let runs: Vec<store::ProvisioningRun> = store::ProvisioningRun::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert!(runs.is_empty(), "a refused delivery must not open a run");
}

/// The signature covers the **exact bytes**. A body altered after
/// signing must fail even when it parses to something plausible — the
/// forgery hole a parse-then-re-serialize handler leaves open.
#[tokio::test]
async fn the_signature_is_checked_over_the_raw_bytes() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let original = body_for("victim", "evt-tamper", Utc::now().timestamp());
    let signature = signed(&original);

    // Same JSON *document* in a different byte encoding (whitespace).
    let reformatted =
        serde_json::to_string_pretty(&serde_json::from_str::<Value>(&original).unwrap()).unwrap();
    assert_ne!(original, reformatted, "the bytes must actually differ");

    let resp = b
        .app
        .clone()
        .oneshot(post(reformatted, Some(&signature)))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "a re-encoded body must not verify"
    );

    // And a genuinely swapped slug, obviously.
    let swapped = original.replace("victim", "attacker");
    let resp = b
        .app
        .clone()
        .oneshot(post(swapped, Some(&signature)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// A signature alone is replayable forever. The timestamp window is
/// what stops a captured delivery being re-sent next month.
#[tokio::test]
async fn a_stale_or_future_delivery_is_refused() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let now = Utc::now().timestamp();

    for (label, ts) in [
        ("stale", now - 3600),
        ("future", now + 3600),
        ("impossible", i64::MIN),
    ] {
        let body = body_for(&unique("replay"), &unique("evt"), ts);
        let resp = b
            .app
            .clone()
            .oneshot(post(body.clone(), Some(&signed(&body))))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "a {label} timestamp should be refused"
        );
    }
}

/// A retried delivery returns the first run and creates no second
/// tenant — the sequential case.
#[tokio::test]
async fn a_retried_delivery_returns_the_first_run() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("retry");
    let body = body_for(&slug, "evt-retry", Utc::now().timestamp());
    let sig = signed(&body);

    let first = b
        .app
        .clone()
        .oneshot(post(body.clone(), Some(&sig)))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::ACCEPTED);
    let first_json = json_of(first).await;
    let run_id = first_json["run_id"].as_i64().unwrap();
    await_run(&b, run_id).await;

    let second = b.app.clone().oneshot(post(body, Some(&sig))).await.unwrap();
    assert_eq!(
        second.status(),
        StatusCode::OK,
        "a duplicate is not a fresh acceptance"
    );
    let second_json = json_of(second).await;
    assert_eq!(second_json["duplicate"], json!(true));
    assert_eq!(
        second_json["run_id"], first_json["run_id"],
        "a retry must point at the original run"
    );

    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert_eq!(orgs.len(), 1, "a retry must not create a second tenant");
}

/// **The real case.** Two deliveries of one event arriving at once —
/// the check-then-insert window. The unique constraint on
/// `idempotency_key`, not the handler, is what has to win.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_simultaneous_deliveries_create_one_tenant() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("racy");
    let body = body_for(&slug, "evt-race", Utc::now().timestamp());
    let sig = signed(&body);

    let handles: Vec<_> = (0..8)
        .map(|_| tokio::spawn(b.app.clone().oneshot(post(body.clone(), Some(&sig)))))
        .collect();
    let mut resps = Vec::new();
    for h in handles {
        resps.push(h.await.unwrap().unwrap());
    }

    // One accepted, the rest de-duplicated; the loser of the unique-key
    // race is a duplicate too, never a 500.
    let statuses: Vec<_> = resps.iter().map(|r| r.status()).collect();
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == StatusCode::ACCEPTED)
            .count(),
        1,
        "{statuses:?}"
    );
    assert!(
        statuses
            .iter()
            .all(|s| *s == StatusCode::ACCEPTED || *s == StatusCode::OK),
        "a racing delivery failed: {statuses:?}"
    );

    // Let whichever run started finish.
    for resp in resps {
        if let Some(id) = json_of(resp).await["run_id"].as_i64() {
            let _ = tokio::time::timeout(Duration::from_secs(10), await_run(&b, id)).await;
        }
    }

    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert!(
        orgs.len() <= 1,
        "two simultaneous deliveries created {} tenants",
        orgs.len()
    );
    let runs: Vec<store::ProvisioningRun> = store::ProvisioningRun::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert_eq!(runs.len(), 1, "one event, one run: {runs:?}");
}

/// The race, forced: a trigger opens a twin run under the same key
/// between this delivery's idempotency check and its insert.
#[tokio::test]
async fn a_delivery_that_loses_the_key_race_gets_the_twin_run() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let registry = b.pools.registry_pool();
    let slug = unique("twin");
    // A failed run makes the handler release its key, then insert.
    let old = store::open_run(
        &registry,
        &slug,
        "database",
        "sqlite",
        None,
        None,
        Some("evt-twin"),
    )
    .await
    .unwrap();
    let old_id = old.id.get().copied().unwrap();
    store::finish_run_text(
        &registry,
        old_id,
        store::RunState::Failed,
        Some(&store::RunText::fixed("pod died")),
    )
    .await
    .unwrap();
    let trigger = r#"CREATE TRIGGER twin AFTER UPDATE OF idempotency_key ON rustango_provisioning_runs
        WHEN OLD.idempotency_key = 'evt-twin' AND NEW.idempotency_key IS NULL
        BEGIN
            INSERT INTO rustango_provisioning_runs
                (kind, slug, state, storage_mode, backend_kind, idempotency_key, started_at)
            VALUES (OLD.kind, OLD.slug, 'running', OLD.storage_mode, OLD.backend_kind,
                'evt-twin', OLD.started_at);
        END"#;
    rustango::sql::raw_execute_pool(trigger, Vec::new(), &registry)
        .await
        .expect("trigger");

    let body = body_for(&slug, "evt-twin", Utc::now().timestamp());
    let sig = signed(&body);
    let resp = b.app.clone().oneshot(post(body, Some(&sig))).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "the race loser must be a duplicate"
    );
    let json = json_of(resp).await;
    let twin = store::run_by_idempotency_key(&registry, "evt-twin")
        .await
        .unwrap()
        .expect("twin run");
    assert_eq!(json["duplicate"], json!(true));
    assert_eq!(json["run_id"].as_i64(), twin.id.get().copied());
}

/// The security decision, end to end: a caller-supplied `database_url`
/// is **refused**, not silently ignored.
#[tokio::test]
async fn a_caller_supplied_url_is_refused_under_the_default_policy() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let body = json!({
        "event_id": "evt-policy",
        "timestamp": Utc::now().timestamp(),
        "slug": "sneaky",
        "database_url": "postgres://attacker:pw@evil.example.com:5432/exfil",
    })
    .to_string();

    let resp = b
        .app
        .clone()
        .oneshot(post(body.clone(), Some(&signed(&body))))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a signed-but-disallowed field must be refused, not dropped"
    );
    let json = json_of(resp).await;
    assert!(
        json["message"]
            .as_str()
            .is_some_and(|e| e.contains("derives")),
        "the refusal should say why: {json}"
    );

    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert!(orgs.is_empty());
}

/// A bad slug never reaches the provisioning engine.
#[tokio::test]
async fn a_dangerous_slug_is_refused_at_the_door() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    for bad in ["Acme", "ac me", "acme;DROP TABLE x", "../../etc/passwd"] {
        let body = body_for(bad, &unique("evt"), Utc::now().timestamp());
        let resp = b
            .app
            .clone()
            .oneshot(post(body.clone(), Some(&signed(&body))))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "slug `{bad}` should have been refused"
        );
    }
    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert!(orgs.is_empty());
}

/// A webhook-initiated run is an ordinary run: the same events, the
/// same shape the console renders.
#[tokio::test]
async fn the_run_is_visible_exactly_like_a_console_run() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let body = body_for(&unique("visible"), "evt-visible", Utc::now().timestamp());
    let resp = b
        .app
        .clone()
        .oneshot(post(body.clone(), Some(&signed(&body))))
        .await
        .unwrap();
    let run_id = json_of(resp).await["run_id"].as_i64().unwrap();
    await_run(&b, run_id).await;

    let events = store::events_since(&b.pools.registry_pool(), run_id, 0)
        .await
        .expect("events");
    let steps: Vec<&str> = events.iter().map(|e| e.step.as_str()).collect();
    for expected in ["validate", "register_org", "migrate", "activate"] {
        assert!(steps.contains(&expected), "missing `{expected}`: {steps:?}");
    }
    // Dense and ordered, so the console's `Last-Event-ID` resume works
    // for a webhook run too.
    let seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=seqs.len() as i64).collect::<Vec<_>>());

    // `requested_by` distinguishes it from an operator's own run.
    let run = store::run_by_id(&b.pools.registry_pool(), run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.requested_by.as_deref(), Some("webhook"));
    let _ = &b.tmp;
}

/// Backdate a run so it looks like its pod died two hours ago.
async fn age_run(b: &Booted, run_id: i64) {
    use rustango::core::Column as _;
    use rustango::sql::UpdaterPool as _;
    store::ProvisioningRun::objects()
        .where_(store::ProvisioningRun::id.eq(run_id))
        .update()
        .set("started_at", Utc::now() - chrono::Duration::hours(2))
        .execute(&b.pools.registry_pool())
        .await
        .unwrap();
}

/// A run left `running` by a dead pod no longer answers every retry with
/// `duplicate: running` forever; the retry runs again.
#[tokio::test]
async fn a_retry_after_an_interrupted_run_provisions_again() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("stuck");
    let registry = b.pools.registry_pool();
    let stuck = store::open_run(
        &registry,
        &slug,
        "database",
        "sqlite",
        None,
        Some("webhook"),
        Some("evt-stuck"),
    )
    .await
    .unwrap();
    let stuck_id = stuck.id.get().copied().unwrap();
    age_run(&b, stuck_id).await;

    let body = body_for(&slug, "evt-stuck", Utc::now().timestamp());
    let sig = signed(&body);
    let resp = b.app.clone().oneshot(post(body, Some(&sig))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let json = json_of(resp).await;
    assert_eq!(json["duplicate"], json!(false));
    let run_id = json["run_id"].as_i64().unwrap();
    assert_ne!(run_id, stuck_id);
    assert_eq!(
        store::RunState::parse(&await_run(&b, run_id).await.state),
        store::RunState::Succeeded
    );
    let old = store::run_by_id(&registry, stuck_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(store::RunState::parse(&old.state), store::RunState::Failed);
}

/// A run still making progress is not taken over by a retry.
#[tokio::test]
async fn a_retry_during_a_live_run_is_still_a_duplicate() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("live");
    let registry = b.pools.registry_pool();
    let live = store::open_run(
        &registry,
        &slug,
        "database",
        "sqlite",
        None,
        Some("webhook"),
        Some("evt-live"),
    )
    .await
    .unwrap();
    let body = body_for(&slug, "evt-live", Utc::now().timestamp());
    let sig = signed(&body);
    let resp = b.app.clone().oneshot(post(body, Some(&sig))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = json_of(resp).await;
    assert_eq!(json["duplicate"], json!(true));
    assert_eq!(json["run_id"].as_i64(), live.id.get().copied());
}

/// Insert the inactive Org a run left behind, then fail that run.
async fn half_made(
    b: &Booted,
    holder: &tempfile::TempDir,
    slug: &str,
    key: &str,
    own: bool,
) -> i64 {
    let url = format!("sqlite://{}/t_{slug}.db?mode=rwc", holder.path().display());
    half_made_at(b, &url, slug, key, own).await
}

/// [`half_made`], the Org's `database_url` set to `url`.
async fn half_made_at(b: &Booted, url: &str, slug: &str, key: &str, own: bool) -> i64 {
    let registry = b.pools.registry_pool();
    let run = store::open_run(&registry, slug, "database", "sqlite", None, None, Some(key))
        .await
        .unwrap();
    let run_id = run.id.get().copied().unwrap();
    let mut org = testkit::org_with(|o| {
        o.slug = slug.to_owned();
        o.display_name = slug.to_owned();
        o.backend_kind = BackendKind::Sqlite;
        o.database_url = Some(url.to_owned());
        o.active = false;
        o.host_pattern = Some(format!("{slug}.localhost"));
    });
    org.save(&registry).await.unwrap();
    if own {
        store::attach_org(&registry, run_id, org.id.get().copied().unwrap())
            .await
            .unwrap();
    }
    store::finish_run_text(
        &registry,
        run_id,
        store::RunState::Failed,
        Some(&store::RunText::fixed("pod died")),
    )
    .await
    .unwrap();
    org.id.get().copied().unwrap()
}

/// A retry picks up the tenant its failed run left inactive, instead of
/// failing on "slug already exists".
#[tokio::test]
async fn a_retry_resumes_the_tenant_a_failed_run_left_behind() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("resume");
    let _ = half_made(&b, &holder, &slug, "evt-resume", true).await;

    let body = body_for(&slug, "evt-resume", Utc::now().timestamp());
    let sig = signed(&body);
    let resp = b.app.clone().oneshot(post(body, Some(&sig))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let run_id = json_of(resp).await["run_id"].as_i64().unwrap();
    let run = await_run(&b, run_id).await;
    assert_eq!(
        store::RunState::parse(&run.state),
        store::RunState::Succeeded,
        "{:?}",
        run.error
    );
    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert_eq!(orgs.len(), 1);
    assert!(orgs[0].active, "the resumed tenant was not activated");
}

/// A resumed tenant whose URL now reaches the registry skips the
/// create-time check, so the resume refuses it: the run fails, naming
/// why, and the tenant stays inactive.
#[tokio::test]
async fn a_resume_onto_the_registry_database_is_refused() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("onreg");
    let registry_url = format!(
        "sqlite://{}?mode=rwc",
        b.tmp.path().join("reg.db").display()
    );
    let _ = half_made_at(&b, &registry_url, &slug, "evt-onreg", true).await;

    let body = body_for(&slug, "evt-onreg", Utc::now().timestamp());
    let sig = signed(&body);
    let resp = b.app.clone().oneshot(post(body, Some(&sig))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let run_id = json_of(resp).await["run_id"].as_i64().unwrap();
    let run = await_run(&b, run_id).await;
    assert_eq!(store::RunState::parse(&run.state), store::RunState::Failed);
    let events = store::events_since(&b.pools.registry_pool(), run_id, 0)
        .await
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.step == "validate" && e.message.contains("registry's own database")),
        "no registry refusal in {:?}",
        events
            .iter()
            .map(|e| (&e.step, &e.message))
            .collect::<Vec<_>>()
    );
    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert!(orgs.iter().all(|o| o.slug != slug || !o.active));
}

/// An inactive Org no failed run made is not taken over.
#[tokio::test]
async fn a_retry_does_not_resume_a_tenant_it_did_not_make() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("foreign");
    let _ = half_made(&b, &holder, &slug, "evt-foreign", false).await;

    let body = body_for(&slug, "evt-foreign", Utc::now().timestamp());
    let sig = signed(&body);
    let resp = b.app.clone().oneshot(post(body, Some(&sig))).await.unwrap();
    let run_id = json_of(resp).await["run_id"].as_i64().unwrap();
    let run = await_run(&b, run_id).await;
    assert_eq!(store::RunState::parse(&run.state), store::RunState::Failed);
    let orgs: Vec<Org> = Org::objects()
        .fetch(&b.pools.registry_pool())
        .await
        .unwrap();
    assert!(!orgs[0].active);
}

/// Purge forgets which run made the Org, so a new tenant that reuses the
/// id (SQLite does) is not taken for the old half-made one.
#[tokio::test]
async fn a_purged_tenant_is_not_resumed_through_a_reused_id() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("reused");
    let old_id = half_made(&b, &holder, &slug, "evt-reused-1", true).await;
    rustango::tenancy::decommission::decommission(
        b.pools.as_ref(),
        &slug,
        Action::Purge {
            purge_database: true,
        },
    )
    .await
    .expect("purge");

    let registry = b.pools.registry_pool();
    // Reused on purpose: a table without AUTOINCREMENT would do it itself.
    let mut org = testkit::org();
    org.id = rustango::sql::Auto::Set(old_id);
    org.slug = slug.clone();
    org.display_name = slug.clone();
    org.backend_kind = BackendKind::Sqlite;
    org.database_url = Some(format!(
        "sqlite://{}/t_{slug}.db?mode=rwc",
        holder.path().display()
    ));
    org.active = false;
    org.insert(&registry).await.unwrap();

    let body = body_for(&slug, "evt-reused-2", Utc::now().timestamp());
    let sig = signed(&body);
    let resp = b.app.clone().oneshot(post(body, Some(&sig))).await.unwrap();
    let run_id = json_of(resp).await["run_id"].as_i64().unwrap();
    let run = await_run(&b, run_id).await;
    assert_eq!(store::RunState::parse(&run.state), store::RunState::Failed);
    let orgs: Vec<Org> = Org::objects().fetch(&registry).await.unwrap();
    assert!(!orgs[0].active, "a purged tenant's run resumed a new one");
}

/// Replay a failed run's delivery and wait for its run.
async fn replay(b: &Booted, slug: &str, key: &str) -> store::ProvisioningRun {
    let body = body_for(slug, key, Utc::now().timestamp());
    let sig = signed(&body);
    let resp = b.app.clone().oneshot(post(body, Some(&sig))).await.unwrap();
    let run_id = json_of(resp).await["run_id"].as_i64().unwrap();
    await_run(b, run_id).await
}

/// Set `active` without the framework, so only the edit under test unlinks.
async fn set_active_raw(b: &Booted, org_id: i64, active: bool) {
    use rustango::core::Column as _;
    use rustango::sql::UpdaterPool as _;
    Org::objects()
        .where_(Org::id.eq(org_id))
        .update()
        .set("active", active)
        .execute(&b.pools.registry_pool())
        .await
        .unwrap();
}

/// The console's edit path cannot activate a tenant its failed create left
/// inactive: that run must be resumed instead.
#[tokio::test]
async fn the_console_cannot_activate_a_half_made_tenant() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("activated");
    half_made(&b, &holder, &slug, "evt-activated", true).await;
    let registry = b.pools.registry_pool();
    let patch = OrgPatch::default().with_active(Some(true));
    let err = apply(&registry, &slug, &patch)
        .await
        .expect_err("activating a half-made tenant");
    assert!(err.to_string().contains("resume"), "{err}");
    let orgs: Vec<Org> = Org::objects().fetch(&registry).await.unwrap();
    assert!(!orgs[0].active, "the refused edit activated the tenant");
}

/// Any console edit of an active org unlinks it too.
#[tokio::test]
async fn a_retry_does_not_revive_a_tenant_edited_while_active() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("edited");
    let org_id = half_made(&b, &holder, &slug, "evt-edited", true).await;
    let registry = b.pools.registry_pool();
    set_active_raw(&b, org_id, true).await;
    let patch = OrgPatch::default().with_display_name(Some("Renamed".into()));
    apply(&registry, &slug, &patch).await.expect("console edit");
    set_active_raw(&b, org_id, false).await;

    let run = replay(&b, &slug, "evt-edited").await;
    assert_eq!(store::RunState::parse(&run.state), store::RunState::Failed);
    let orgs: Vec<Org> = Org::objects().fetch(&registry).await.unwrap();
    assert!(!orgs[0].active, "a replay revived a suspended tenant");
}

/// Activated by hand, then deactivated: a replay leaves it suspended.
#[tokio::test]
async fn a_retry_does_not_revive_a_deactivated_tenant() {
    use rustango::core::Column as _;
    use rustango::sql::UpdaterPool as _;
    use rustango::tenancy::decommission::decommission;
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("deactivated");
    let org_id = half_made(&b, &holder, &slug, "evt-deactivated", true).await;
    let registry = b.pools.registry_pool();
    Org::objects()
        .where_(Org::id.eq(org_id))
        .update()
        .set("active", true)
        .execute(&registry)
        .await
        .unwrap();
    decommission(b.pools.as_ref(), &slug, Action::Deactivate)
        .await
        .expect("deactivate");

    let run = replay(&b, &slug, "evt-deactivated").await;
    assert_eq!(store::RunState::parse(&run.state), store::RunState::Failed);
    let orgs: Vec<Org> = Org::objects().fetch(&registry).await.unwrap();
    assert!(!orgs[0].active, "a replay revived a deactivated tenant");
}

/// A run left `running` after it activated the org (its close failed) is
/// unlinked too, so once reaped as failed it cannot revive the org.
#[tokio::test]
async fn a_reaped_run_does_not_revive_a_deactivated_tenant() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("reaped");
    let registry = b.pools.registry_pool();
    let run = store::open_run(
        &registry,
        &slug,
        "database",
        "sqlite",
        None,
        None,
        Some("evt-reaped"),
    )
    .await
    .unwrap();
    let run_id = run.id.get().copied().unwrap();
    let mut org = testkit::org();
    org.slug = slug.clone();
    org.display_name = slug.clone();
    org.backend_kind = BackendKind::Sqlite;
    org.database_url = Some(format!(
        "sqlite://{}/t_{slug}.db?mode=rwc",
        holder.path().display()
    ));
    org.active = true;
    org.save(&registry).await.unwrap();
    store::attach_org(&registry, run_id, org.id.get().copied().unwrap())
        .await
        .unwrap();
    rustango::tenancy::decommission::decommission(b.pools.as_ref(), &slug, Action::Deactivate)
        .await
        .expect("deactivate");
    age_run(&b, run_id).await;

    let run = replay(&b, &slug, "evt-reaped").await;
    assert_eq!(store::RunState::parse(&run.state), store::RunState::Failed);
    let orgs: Vec<Org> = Org::objects().fetch(&registry).await.unwrap();
    assert!(!orgs[0].active, "a reaped run revived a deactivated tenant");
}

fn named_body(name: &str, host: &str, event_id: &str) -> String {
    json!({
        "event_id": event_id,
        "timestamp": Utc::now().timestamp(),
        "display_name": name,
        "host_pattern": format!("{host}.localhost"),
    })
    .to_string()
}

/// A name alone makes the slug.
#[tokio::test]
async fn a_name_alone_creates_a_tenant() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let slug = unique("named");
    let body = named_body(&slug.to_uppercase(), &slug, "evt-named");
    let resp = b
        .app
        .clone()
        .oneshot(post(body.clone(), Some(&signed(&body))))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let json = json_of(resp).await;
    assert_eq!(json["slug"], json!(slug));
    let run = await_run(&b, json["run_id"].as_i64().unwrap()).await;
    assert_eq!(
        store::RunState::parse(&run.state),
        store::RunState::Succeeded,
        "{:?}",
        run.error
    );
}

/// A failed delivery whose slug another tenant took since: the retry
/// makes a new slug from the name instead of failing forever.
#[tokio::test]
async fn a_retry_that_lost_its_slug_takes_a_new_one() {
    let holder = tempfile::tempdir().expect("tenants dir");
    let b = boot(&holder).await;
    let registry = b.pools.registry_pool();
    let slug = unique("lost");
    // Someone else holds the slug now.
    let other = body_for(&slug, "evt-other", Utc::now().timestamp());
    let resp = b
        .app
        .clone()
        .oneshot(post(other.clone(), Some(&signed(&other))))
        .await
        .unwrap();
    let run_id = json_of(resp).await["run_id"].as_i64().unwrap();
    await_run(&b, run_id).await;
    // The first delivery of this event failed on that slug.
    let failed = store::open_run(
        &registry,
        &slug,
        "database",
        "sqlite",
        None,
        Some("webhook"),
        Some("evt-lost"),
    )
    .await
    .unwrap();
    store::finish_run_text(
        &registry,
        failed.id.get().copied().unwrap(),
        store::RunState::Failed,
        None,
    )
    .await
    .unwrap();

    let body = named_body(&slug, &format!("{slug}-again"), "evt-lost");
    let resp = b
        .app
        .clone()
        .oneshot(post(body.clone(), Some(&signed(&body))))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let json = json_of(resp).await;
    assert_eq!(json["slug"], json!(format!("{slug}-2")));
    let run = await_run(&b, json["run_id"].as_i64().unwrap()).await;
    assert_eq!(
        store::RunState::parse(&run.state),
        store::RunState::Succeeded,
        "{:?}",
        run.error
    );
}

/// A run that died between its `CREATE` and the tenant row: the retry gets
/// the same slug back and replaces the half-made database.
#[tokio::test]
async fn a_retry_reclaims_its_own_half_made_database() {
    use rustango::core::Column as _;
    use rustango::sql::UpdaterPool as _;
    let b = boot_with(UrlPolicy::Server("files".to_owned())).await;
    let registry = b.pools.registry_pool();
    let dir = b.tmp.path().join("tenants");
    fs::create_dir_all(&dir).unwrap();
    let spec = DbServerSpec::default()
        .with_name("files".into())
        .with_backend(BackendKind::Sqlite)
        .with_sqlite_dir(Some(dir.display().to_string()))
        .with_active(true);
    db_server::add(&registry, &spec, None)
        .await
        .expect("save the server");
    let slug = unique("half");
    let dead = store::open_run(
        &registry,
        &slug,
        "database",
        "sqlite",
        None,
        Some("webhook"),
        Some("evt-half"),
    )
    .await
    .unwrap();
    age_run(&b, dead.id.get().copied().unwrap()).await;
    let file = dir.join(format!("{slug}.db"));
    fs::write(&file, b"half made").unwrap();
    let mut record = TenantDatabase::new(slug.clone(), "files", slug.clone());
    record.created = true;
    record.insert(&registry).await.unwrap();
    TenantDatabase::objects()
        .where_(TenantDatabase::org_slug.eq(slug.clone()))
        .update()
        .set("created_at", Utc::now() - chrono::Duration::hours(2))
        .execute(&registry)
        .await
        .unwrap();

    let body = named_body(&slug, &slug, "evt-half");
    let resp = b
        .app
        .clone()
        .oneshot(post(body.clone(), Some(&signed(&body))))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let json = json_of(resp).await;
    assert_eq!(json["slug"], json!(slug));
    let run = await_run(&b, json["run_id"].as_i64().unwrap()).await;
    assert_eq!(
        store::RunState::parse(&run.state),
        store::RunState::Succeeded,
        "{:?}",
        run.error
    );
    let records: Vec<TenantDatabase> = TenantDatabase::objects().fetch(&registry).await.unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(records[0].org_id.is_some());
    assert_ne!(fs::read(&file).unwrap(), b"half made");
}
