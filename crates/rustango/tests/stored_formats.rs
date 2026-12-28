//! Data written by older releases still loads (RELEASING.md, "Stored formats").
//!
//! `fixtures/formats/<tag>/` holds files the `fixtures/formats/generate`
//! program wrote when built against that release tag. Regenerate them, never
//! hand-edit: a hand-written fixture proves only what its author believed.

#![cfg(all(feature = "sqlite", feature = "manage"))]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use rustango::migrate::callbacks::MigrationCallbackFut;
use rustango::register_migration_callback;
use rustango::sql::Pool;
use serde_json::{json, Value};

fn root(tag: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/formats")
        .join(tag)
}

fn scratch(label: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rustango_stored_formats_{label}_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A copy of `<tag>/<sub>`, so a run never writes into the fixtures.
fn copy_of(tag: &str, sub: &str) -> PathBuf {
    let dst = scratch(&format!("{tag}_{sub}").replace(['.', '/'], "_"));
    for entry in std::fs::read_dir(root(tag).join(sub)).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, dst.join(path.file_name().unwrap())).unwrap();
    }
    dst
}

async fn manage(pool: &Pool, dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut out = Vec::new();
    let args = args.iter().map(|a| (*a).to_owned());
    let res = rustango::manage::migrate::run_with_writer(pool, dir, args, &mut out).await;
    let text = String::from_utf8_lossy(&out).into_owned();
    res.map(|()| text.clone())
        .map_err(|e| format!("{e}\n{text}"))
}

static SEEDED: AtomicUsize = AtomicUsize::new(0);

/// Held across a v1 apply so parallel tests count only their own callback run.
static SEED_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn seed(_pool: Pool) -> MigrationCallbackFut {
    Box::pin(async {
        SEEDED.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })
}

fn unseed(_pool: Pool) -> MigrationCallbackFut {
    Box::pin(async { Ok(()) })
}

register_migration_callback!("fmt_seed", seed);
register_migration_callback!("fmt_unseed", unseed);

/// Engine v1 files: schema, data and callback ops, each file loads and the
/// set applies on a fresh database.
async fn v1_files_load_and_apply(tag: &str) {
    let dir = copy_of(tag, "v1");
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    assert_eq!(names.len(), 3, "{tag}: {names:?}");
    for path in &names {
        rustango::migrate::file::load(path)
            .unwrap_or_else(|e| panic!("{tag} {}: {e}", path.display()));
    }
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let _seed = SEED_LOCK.lock().await;
    let before = SEEDED.load(Ordering::SeqCst);
    manage(&pool, &dir, &["migrate"])
        .await
        .unwrap_or_else(|e| panic!("{tag}: {e}"));
    assert_eq!(
        SEEDED.load(Ordering::SeqCst),
        before + 1,
        "{tag}: callback op ran"
    );
}

#[tokio::test]
async fn v1_files_from_0_69_load_and_apply() {
    v1_files_load_and_apply("v0.69.0").await;
}

#[tokio::test]
async fn v1_files_from_0_80_load_and_apply() {
    v1_files_load_and_apply("v0.80.0").await;
}

/// 0.95.0 engine v1 files with a placed table carry the additive
/// `TableSnapshot.schema`: they load, and SQLite refuses them with the
/// typed alias error before any table is made, never a decode error.
#[tokio::test]
async fn v1_placed_files_from_0_95_load_and_sqlite_refuses_them() {
    let dir = copy_of("v0.95.0", "v1");
    let path = dir.join("0001_initial.json");
    let mig = rustango::migrate::file::load(&path).expect("loads");
    let fact = mig.snapshot.table("fmt_fact").expect("fmt_fact");
    assert_eq!(fact.schema.as_deref(), Some("data_warehouse"));
    assert_eq!(
        read_file(&dir, "0001_initial.json")["snapshot"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "fmt_fact")
            .unwrap()["schema"],
        "data_warehouse"
    );

    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let err = manage(&pool, &dir, &["migrate"])
        .await
        .expect_err("SQLite holds one database");
    assert!(err.contains("SQLite"), "{err}");
    let made: Vec<(String,)> = rustango::sql::raw_query_pool(
        "SELECT name FROM sqlite_master WHERE name LIKE 'fmt_%'",
        vec![],
        &pool,
    )
    .await
    .unwrap();
    assert!(made.is_empty(), "{made:?}");
}

/// Engine v2 files apply and show as applied. (`check` would also compare
/// them with this binary's models, which are not the generator's.)
async fn v2_files_apply(tag: &str) {
    let dir = copy_of(tag, "v2");
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    manage(&pool, &dir, &["dbmigrate", "apply"])
        .await
        .unwrap_or_else(|e| panic!("{tag} apply: {e}"));
    let status = manage(&pool, &dir, &["dbmigrate", "status"])
        .await
        .unwrap_or_else(|e| panic!("{tag} status: {e}"));
    assert!(status.contains("0001_initial"), "{tag}: {status}");
    assert!(!status.contains("pending"), "{tag}: {status}");
}

#[tokio::test]
async fn v2_files_from_0_71_apply() {
    v2_files_apply("v0.71.0").await;
}

#[tokio::test]
async fn v2_files_from_0_80_apply() {
    v2_files_apply("v0.80.0").await;
}

fn read_file(dir: &Path, name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join(name)).unwrap()).unwrap()
}

/// 0.95.0 placed tables: a schema'd `create_table` and the `was` of a
/// dropped table are op v 2 in format-1 files, a move and a placed squash
/// are format 2. They load, and SQLite refuses them by code as the run
/// loads them, before any write: never a decode error.
#[tokio::test]
async fn v2_placed_files_from_0_95_load_and_sqlite_refuses_them() {
    let dir = copy_of("v0.95.0", "v2");
    let initial = read_file(&dir, "0001_initial.json");
    assert_eq!(initial["format"], 1);
    let fact = initial["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["table"]["name"] == "fmt_fact")
        .expect("fmt_fact");
    assert_eq!(
        (&fact["v"], &fact["table"]["schema"]),
        (&json!(2), &json!("data_warehouse"))
    );
    let moved = read_file(&dir, "0002_moved.json");
    assert_eq!(moved["format"], 2);
    let kinds: Vec<&str> = moved["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["op"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["drop_table", "move_table"]);
    let squash = read_file(&dir, "0002_squash.json");
    assert_eq!(squash["format"], 2);
    assert_eq!(
        squash["state"]["tables"]["fmt_moved"]["schema"],
        "data_warehouse"
    );

    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let err = manage(&pool, &dir, &["dbmigrate", "apply"])
        .await
        .expect_err("SQLite holds one schema");
    assert!(err.contains("MV2-E035"), "{err}");
}

/// `(id, state, state_after_hash)` of the project's ledger rows.
async fn ledger(pool: &Pool) -> Vec<(String, String, String)> {
    rustango::sql::raw_query_pool(
        "SELECT id, state, state_after_hash FROM __rustango_migrations_v2 ORDER BY seq",
        vec![],
        pool,
    )
    .await
    .unwrap()
}

/// Checkpoints 0.71.0 wrote load on a fresh database, and the state they
/// make has the hash 0.71.0 recorded for it.
#[tokio::test]
async fn v2_checkpoints_from_0_71_apply_with_the_same_state_hash() {
    let dir = copy_of("v0.71.0", "checkpoints/adopt");
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    manage(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    let want = read_file(&dir, "0002_adopt.json")["base"]["state_sha256"].clone();
    assert!(want.is_string(), "{want}");
    let rows = ledger(&pool).await;
    let ids: Vec<_> = rows.iter().map(|(id, ..)| id.as_str()).collect();
    assert_eq!(ids, ["0002_adopt", "0003_count"]);
    for (id, state, hash) in rows {
        assert_eq!((state.as_str(), &json!(hash)), ("applied", &want), "{id}");
    }

    let recorded: Vec<(String, String)> = serde_json::from_value(read_file(
        &root("v0.71.0"),
        "checkpoints/squash_state_hashes.json",
    ))
    .unwrap();
    let squashed = &recorded.last().expect("a hash").1;
    // Fresh: the checkpoint alone. From the files it replaces: their rows stay.
    for from_files in [false, true] {
        let dir = copy_of("v0.71.0", "checkpoints/squash");
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        if from_files {
            let text = std::fs::read(dir.join("0002_squash.json")).unwrap();
            std::fs::remove_file(dir.join("0002_squash.json")).unwrap();
            manage(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
            std::fs::write(dir.join("0002_squash.json"), text).unwrap();
        }
        manage(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
        let rows = ledger(&pool).await;
        assert_eq!(&rows.last().expect("a row").2, squashed, "{rows:?}");
        assert!(rows.iter().all(|(_, state, _)| state == "applied"));
        let status = manage(&pool, &dir, &["dbmigrate", "status"]).await.unwrap();
        assert!(!status.contains("pending"), "{status}");
        rustango::sql::raw_execute_pool("UPDATE fmt_post SET rank = 1", vec![], &pool)
            .await
            .expect("the squashed column is there");
    }
}

/// A database 0.71.0 left between two batches: this release takes the
/// `running` row over and does the rest, no batch twice.
#[tokio::test]
async fn an_apply_0_71_left_midway_resumes() {
    let dir = copy_of("v0.71.0", "checkpoints/adopt");
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let dump = read_file(&root("v0.71.0"), "checkpoints/adopt_midway.json");
    for sql in dump.as_array().unwrap() {
        rustango::sql::raw_execute_pool(sql.as_str().unwrap(), vec![], &pool)
            .await
            .unwrap_or_else(|e| panic!("{e}: {sql}"));
    }
    let views = || async {
        let rows: Vec<(i64,)> =
            rustango::sql::raw_query_pool("SELECT views FROM fmt_post ORDER BY id", vec![], &pool)
                .await
                .unwrap();
        rows.into_iter().map(|(v,)| v).collect::<Vec<_>>()
    };
    assert_eq!(views().await, [1, 1, 1, 1, 0, 0, 0, 0, 0]);
    let states = |rows: Vec<(String, String, String)>| -> Vec<String> {
        rows.into_iter().map(|(_, state, _)| state).collect()
    };
    let before = ledger(&pool).await;
    assert_eq!(states(before.clone()), ["applied", "running"]);

    manage(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    assert_eq!(views().await, [1; 9], "each row counted once");
    let after = ledger(&pool).await;
    assert_eq!(before[1].2, after[1].2, "the state hash stays");
    assert_eq!(states(after), ["applied", "applied"]);
    let kinds: Vec<(String,)> = rustango::sql::raw_query_pool(
        "SELECT kind FROM __rustango_migrations_v2_events WHERE kind = 'resumed'",
        vec![],
        &pool,
    )
    .await
    .unwrap();
    assert_eq!(kinds.len(), 1, "resumed, not run again");
    let again = manage(&pool, &dir, &["dbmigrate", "apply"]).await.unwrap();
    assert_eq!(views().await, [1; 9], "{again}");
}

/// A file from a newer release says "upgrade rustango", not a serde error.
#[tokio::test]
async fn v2_file_from_a_newer_release_says_upgrade() {
    for bump in ["format", "op"] {
        let dir = copy_of("v0.80.0", "v2");
        let path = dir.join("0001_initial.json");
        let mut file: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        // A newer release adds a key along with the bump.
        if bump == "format" {
            file["format"] = json!(999);
            file["added_later"] = json!(true);
        } else {
            file["operations"][0]["v"] = json!(999);
            file["operations"][0]["added_later"] = json!(true);
        }
        std::fs::write(&path, serde_json::to_string_pretty(&file).unwrap()).unwrap();
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let err = manage(&pool, &dir, &["dbmigrate", "check", "--offline"])
            .await
            .expect_err(bump);
        assert!(err.contains("upgrade rustango"), "{bump}: {err}");
    }
}

// ------------------------------------------------------------ payloads

#[allow(dead_code)]
fn read_json(tag: &str, rel: &str) -> Value {
    let text = std::fs::read_to_string(root(tag).join(rel)).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// `v` with a key a later release might add, at the top level (or on each
/// element of an array).
#[allow(dead_code)]
fn with_later_key(mut v: Value) -> Value {
    match &mut v {
        Value::Object(m) => {
            m.insert("added_in_a_later_release".into(), json!({"x": 1}));
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                *item = with_later_key(item.take());
            }
        }
        _ => panic!("payload is an object or a list"),
    }
    v
}

/// The `tag` payload decodes as `T`, and still does with a later key added.
#[allow(dead_code)]
fn decodes<T: serde::de::DeserializeOwned + serde::Serialize>(tag: &str, rel: &str) -> T {
    let raw = read_json(tag, rel);
    let plain: T = serde_json::from_value(raw.clone())
        .unwrap_or_else(|e| panic!("{tag}/{rel} no longer decodes: {e}"));
    let wide: T = serde_json::from_value(with_later_key(raw))
        .unwrap_or_else(|e| panic!("{tag}/{rel} refuses a later key: {e}"));
    assert_eq!(
        serde_json::to_value(&plain).unwrap(),
        serde_json::to_value(&wide).unwrap(),
        "{tag}/{rel}"
    );
    plain
}

#[allow(dead_code)]
const PAYLOAD_TAGS: [&str; 2] = ["v0.69.0", "v0.80.0"];

#[cfg(all(feature = "tenancy", feature = "sso"))]
#[test]
fn tenancy_cookie_payloads_from_older_releases_decode() {
    use rustango::tenancy::impersonation_handoff::HandoffPayload;
    use rustango::tenancy::member_auth::MemberSessionPayload;
    use rustango::tenancy::session::SessionPayload;
    for tag in PAYLOAD_TAGS {
        assert_eq!(
            decodes::<SessionPayload>(tag, "payloads/tenancy_session.json").oid,
            42
        );
        let member = decodes::<MemberSessionPayload>(tag, "payloads/member_session.json");
        assert_eq!(
            (member.uid, member.org, member.aud.as_str()),
            (7, 3, "member")
        );
        let handoff = decodes::<HandoffPayload>(tag, "payloads/impersonation_handoff.json");
        assert_eq!((handoff.op, handoff.slug.as_str()), (1, "acme"));
    }
}

#[cfg(feature = "admin")]
#[test]
fn admin_session_from_older_releases_decodes() {
    use rustango::admin::session::AdminSession;
    for tag in PAYLOAD_TAGS {
        let s = decodes::<AdminSession>(tag, "payloads/admin_session.json");
        assert_eq!(
            (s.user_id, s.username.as_str(), s.is_superuser),
            (Some(5), "alice", true)
        );
    }
}

#[cfg(feature = "sessions")]
#[test]
fn session_store_data_from_older_releases_decodes() {
    use rustango::auth::session_store::Session;
    for tag in PAYLOAD_TAGS {
        let s = decodes::<Session>(tag, "payloads/session_store.json");
        assert_eq!(s.get::<Vec<i32>>("cart"), Some(vec![1, 2, 3]), "{tag}");
        assert_eq!(s.get::<String>("theme").as_deref(), Some("dark"), "{tag}");
    }
}

#[cfg(all(feature = "_signing", feature = "_axum"))]
#[test]
fn flash_messages_from_older_releases_decode() {
    use rustango::http::messages::{Level, Message};
    for tag in PAYLOAD_TAGS {
        let m = decodes::<Vec<Message>>(tag, "payloads/messages.json");
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].level, m[0].body.as_str()), (Level::Success, "Saved"));
    }
}

#[cfg(feature = "oauth2")]
#[test]
fn oauth2_flow_from_older_releases_decodes() {
    use rustango::auth::oauth2::OAuth2Flow;
    for tag in PAYLOAD_TAGS {
        let f = decodes::<OAuth2Flow>(tag, "payloads/oauth2_flow.json");
        assert_eq!(f.next.as_deref(), Some("/after"), "{tag}");
    }
}

#[cfg(feature = "_signing")]
#[test]
fn signed_values_from_older_releases_load() {
    for tag in PAYLOAD_TAGS {
        let token = std::fs::read_to_string(root(tag).join("payloads/signing_dumps.txt")).unwrap();
        let v: Value =
            rustango::crypto::signing::loads(token.trim(), "fmt.salt", b"k3y", None).unwrap();
        assert_eq!(v, json!({"user": 9}), "{tag}");
    }
}

// ------------------------------------------------------- job payloads

/// Rolling deploy: a row queued by an older worker runs on a newer one, and
/// a row from a newer one (a later key, an empty list left out) runs here.
#[cfg(all(feature = "email", feature = "jobs"))]
#[test]
fn email_job_rows_survive_a_rolling_deploy() {
    use rustango::email::jobs::EmailJob;
    for tag in PAYLOAD_TAGS {
        let job = decodes::<EmailJob>(tag, "jobs/email_job.json");
        assert_eq!(job.email.attachments[0].content, b"hello", "{tag}");
        let mut raw = read_json(tag, "jobs/email_job.json");
        raw["email"] = with_later_key(raw["email"].take());
        let wide: EmailJob = serde_json::from_value(raw).unwrap();
        assert_eq!(wide.email.subject, "Hi");
    }
    let lean = json!({"email": {"to": ["a@example.com"], "subject": "s", "body": "b"}});
    let job: EmailJob = serde_json::from_value(lean).expect("optional fields may be left out");
    assert!(job.email.cc.is_empty() && job.email.headers.is_empty());
}

#[cfg(feature = "webhook-delivery")]
#[test]
fn webhook_rows_survive_a_rolling_deploy() {
    use rustango::jobs::webhook_delivery::WebhookEvent;
    for tag in PAYLOAD_TAGS {
        let e = decodes::<WebhookEvent>(tag, "jobs/webhook_event.json");
        assert_eq!(
            (e.timeout_secs, e.retry_status_codes.as_slice()),
            (10, &[409][..])
        );
        let mut lean = read_json(tag, "jobs/webhook_event.json");
        let m = lean.as_object_mut().unwrap();
        m.remove("headers");
        m.remove("retry_status_codes");
        let e: WebhookEvent = serde_json::from_value(lean).expect("optional lists may be left out");
        assert!(
            e.headers.is_empty() && e.retry_status_codes.is_empty(),
            "{tag}"
        );
    }
}
