//! The link from a job to what queued it, in the `context` column: it follows
//! the job's row on every backend and in both tenant modes, costs nothing when
//! it is bad, and an older worker does not see it. Run under nextest.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "_aead",
    feature = "jobs-postgres",
    feature = "runtime",
    feature = "tenancy",
    feature = "testkit"
))]

#[path = "support/observer.rs"]
#[allow(dead_code)]
mod observer;

#[cfg(feature = "postgres")]
use rustango::sql::sqlx::Postgres;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use observer::{heard, listen, over, until};
use rustango::jobs::{
    DatabaseJobQueue, Dispatch, Job, JobCtx, JobError, JobQueue as _, JobRegistry as _,
    JobSink as _, PayloadCodec, TenantJobs,
};
use rustango::observe::{End, TraceLink};
use rustango::orm::audit::{current_source, with_source, AuditSource};
use rustango::sql::sqlx::types::Json;
use rustango::sql::{atomic, raw_execute_pool, raw_query_pool, ExecError, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::matrix::drop_table;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::tri_dialect_test;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::Instrument as _;

/// The audit user each run saw.
static USERS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Knows only its own fields, so a key of ours in the payload would fail it.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Note {
    text: String,
}

impl Job for Note {
    const NAME: &'static str = "observe:note";
    async fn run(&self) -> Result<(), JobError> {
        USERS.lock().unwrap().push(current_source().as_token());
        Ok(())
    }
}

fn note() -> Note {
    Note {
        text: "s3cr3t-eve".to_owned(),
    }
}

#[derive(Serialize, Deserialize)]
struct Sealed {
    text: String,
}

impl Job for Sealed {
    const NAME: &'static str = "observe:sealed";
    const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
    async fn run(&self) -> Result<(), JobError> {
        Ok(())
    }
}

async fn setup(pool: &Pool) {
    for table in ["rustango_jobs", "rustango_jobs_failed", "rustango_job_runs"] {
        drop_table(pool, table).await;
    }
    DatabaseJobQueue::ensure_table(pool).await.unwrap();
}

async fn queue(pool: &Pool) -> Arc<DatabaseJobQueue> {
    std::env::set_var(
        "RUSTANGO_SECRET_KEY",
        "a-key-for-the-observer-tests-0123456789abcdef",
    );
    USERS.lock().unwrap().clear();
    let queue =
        DatabaseJobQueue::with_workers(pool.clone(), 1).poll_interval(Duration::from_millis(25));
    queue.register::<Note>().await;
    queue.register::<Sealed>().await;
    Arc::new(queue)
}

/// Stands in for a request.
async fn request<T>(work: impl std::future::Future<Output = T>) -> T {
    work.instrument(tracing::info_span!("request")).await
}

async fn rows(pool: &Pool) -> Vec<(Json<Value>, Option<Json<Value>>)> {
    let sql = "SELECT payload, context FROM rustango_jobs ORDER BY id";
    raw_query_pool(sql, vec![], pool).await.unwrap()
}

async fn set_context(pool: &Pool, context: &Value) {
    let sql = format!("UPDATE rustango_jobs SET context = '{context}'");
    raw_execute_pool(&sql, vec![], pool).await.unwrap();
}

async fn run(queue: &DatabaseJobQueue, jobs: usize) {
    queue.start().await;
    until("the runs", || over().len() == jobs).await;
    queue.shutdown().await;
}

/// It is there with nothing else in the context, and with the audit user.
async fn the_link_is_in_the_context_and_not_in_the_payload(pool: &Pool) {
    let _one = listen().await;
    let queue = queue(pool).await;
    queue.dispatch(&note()).await.unwrap();
    request(async { queue.dispatch(&note()).await.unwrap() }).await;
    let user = AuditSource::User { id: "42".into() };
    request(with_source(user, async {
        queue.enqueue(&note(), Dispatch::now()).await.unwrap();
    }))
    .await;
    let stored = rows(pool).await;
    for (payload, _) in &stored {
        assert_eq!(payload.0, json!({ "text": "s3cr3t-eve" }));
    }
    assert!(stored[0].1.is_none(), "nothing was set: {stored:?}");
    let context = |n: usize| stored[n].1.as_ref().unwrap().0.clone();
    assert_eq!(context(1)["trace"], "request");
    assert_eq!(context(2)["trace"], "request");
    assert_eq!(context(2)["source"]["id"], "42");

    run(&queue, 3).await;
    let senders: Vec<_> = heard().into_iter().map(|h| h.sender).collect();
    let linked = Some("request".to_owned());
    assert_eq!(senders, [None, linked.clone(), linked]);
    assert_eq!(*USERS.lock().unwrap(), ["system", "system", "user:42"]);
    assert!(heard().iter().all(|h| h.tenant.is_none()));
}

/// Rolled back with its block, the job is gone, and its link with it.
async fn a_job_in_a_block_has_the_link_too(pool: &Pool) {
    let _one = listen().await;
    let queue = queue(pool).await;
    for commit in [false, true] {
        let on = Arc::clone(&queue);
        let done: Result<(), ExecError> = request(atomic(pool, move |_tx| {
            Box::pin(async move {
                on.dispatch(&note()).await.unwrap();
                if commit {
                    Ok(())
                } else {
                    Err(rustango::sql::sqlx::Error::RowNotFound.into())
                }
            })
        }))
        .await;
        assert_eq!(done.is_ok(), commit);
    }
    run(&queue, 1).await;
    assert_eq!(heard()[0].sender.as_deref(), Some("request"));
}

/// A row of a worker before the link, and one with nonsense in it: the job
/// runs as its user, only without a link.
async fn a_missing_or_bad_link_costs_only_the_link(pool: &Pool) {
    let _one = listen().await;
    let source = json!({ "kind": "user", "id": "42" });
    let old = json!({ "source": source, "tenant": null, "offset": null });
    let long = "x".repeat(TraceLink::MAX + 1);
    let bad = [
        json!(7),
        json!({ "a": 1 }),
        json!(""),
        json!("a b"),
        json!(long),
        json!(null),
    ];
    let mut contexts = vec![old.clone()];
    for trace in bad {
        let mut context = old.clone();
        context["trace"] = trace;
        contexts.push(context);
    }
    for context in contexts {
        let queue = queue(pool).await;
        queue.dispatch(&note()).await.unwrap();
        set_context(pool, &context).await;
        let before = over().len();
        run(&queue, before + 1).await;
        assert_eq!(*USERS.lock().unwrap(), ["user:42"], "{context}");
        assert_eq!(heard()[before].sender, None, "{context}");
    }
}

/// The seal covers the payload; the link is beside it and says nothing of it.
async fn a_sealed_job_stays_sealed_and_has_its_link(pool: &Pool) {
    let _one = listen().await;
    let queue = queue(pool).await;
    let job = Sealed {
        text: "s3cr3t-eve".to_owned(),
    };
    request(async { queue.dispatch(&job).await.unwrap() }).await;
    let stored = rows(pool).await;
    assert!(stored[0].0 .0.get("$rustango_sealed").is_some());
    assert!(!format!("{stored:?}").contains("s3cr3t"));
    run(&queue, 1).await;
    assert_eq!(heard()[0].sender.as_deref(), Some("request"));
    assert!(matches!(heard()[0].end, Some(End::Done(_))));
}

async fn a_payload_nobody_can_read_is_told(pool: &Pool) {
    let _one = listen().await;
    let queue = queue(pool).await;
    request(async { queue.dispatch(&note()).await.unwrap() }).await;
    let sql = "UPDATE rustango_jobs SET payload = '{\"s3cr3t\": 1}', max_attempts = 1";
    raw_execute_pool(sql, vec![], pool).await.unwrap();
    run(&queue, 1).await;
    assert_eq!(heard()[0].end, Some(End::Failed("undecodable")));
    assert_eq!(heard()[0].sender.as_deref(), Some("request"));
    assert!(!format!("{:?}", heard()).contains("s3cr3t"));
}

/// Waits for the stop signal, then says it went well: the result is dropped.
#[derive(Serialize, Deserialize)]
struct UntilLost;

impl Job for UntilLost {
    const NAME: &'static str = "observe:until_lost";
    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal("the queue calls run_with".into()))
    }
    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        ctx.stopping().await;
        assert!(ctx.lease_lost());
        Ok(())
    }
}

async fn a_run_whose_row_another_worker_took_says_so(pool: &Pool) {
    let _one = listen().await;
    let queue = DatabaseJobQueue::with_workers(pool.clone(), 1)
        .poll_interval(Duration::from_millis(25))
        .heartbeat_interval(Duration::from_millis(20));
    queue.register::<UntilLost>().await;
    queue.dispatch(&UntilLost).await.unwrap();
    queue.start().await;
    until("the start", || heard().len() == 1).await;
    let sql = "UPDATE rustango_jobs SET locked_by = 'another-worker'";
    raw_execute_pool(sql, vec![], pool).await.unwrap();
    until("the end", || over().len() == 1).await;
    queue.shutdown().await;
    assert_eq!(heard()[0].end, Some(End::Failed("lease_lost")));
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        the_link_is_in_the_context_and_not_in_the_payload,
        a_job_in_a_block_has_the_link_too,
        a_missing_or_bad_link_costs_only_the_link,
        a_sealed_job_stays_sealed_and_has_its_link,
        a_payload_nobody_can_read_is_told,
        a_run_whose_row_another_worker_took_says_so,
    ],
}

// ------------------------------------------------------------------ Tenants

/// Each run has its own tenant's name and its own sender.
async fn each_tenant_has_its_own<DB: TenantDb>(tenants: &TwoTenants<DB>) {
    for side in [Side::A, Side::B] {
        // The owner of the schema: a tenant's own login may not create tables.
        let pool = tenants.pools().ddl_pool(tenants.org(side)).await.unwrap();
        DatabaseJobQueue::ensure_table(&pool).await.unwrap();
    }
    let _one = listen().await;
    let jobs = TenantJobs::new().idle_poll_max(Duration::from_millis(100));
    jobs.register::<Note>().await;
    let send = |side, from: tracing::Span| {
        let (jobs, org, pools) = (jobs.clone(), tenants.org(side), tenants.pools());
        async move {
            let queue = jobs.for_org(org, pools).await.unwrap();
            queue.dispatch(&note()).await.unwrap();
        }
        .instrument(from)
    };
    send(Side::A, tracing::info_span!("request_a")).await;
    send(Side::B, tracing::info_span!("request_b")).await;
    let workers = jobs.start(Arc::clone(tenants.pools())).await.unwrap();
    until("both runs", || over().len() == 2).await;
    workers.shutdown().await;
    for (side, sender) in [(Side::A, "request_a"), (Side::B, "request_b")] {
        let org = tenants.tenant_slug(side);
        let runs = heard();
        let of = |h: &&observer::Heard| h.tenant.as_ref().is_some_and(|t| t.slug == org.slug);
        let run = runs.iter().find(of).expect("its run");
        assert_eq!(run.tenant.as_ref().unwrap().id, Some(org.org_id));
        assert_eq!(run.sender.as_deref(), Some(sender));
    }
}

macro_rules! tenants {
    ($($(#[$m:meta])* $name:ident: $db:ty, $mode:ident;)*) => {
        $(
            $(#[$m])*
            #[tokio::test]
            async fn $name() {
                let _guard = rustango::testkit::matrix::live_lock().lock().await;
                let Some(tenants) = TwoTenants::<$db>::$mode(stringify!($name)).await.unwrap()
                else {
                    return;
                };
                each_tenant_has_its_own(&tenants).await;
            }
        )*
    };
}

tenants! {
    #[cfg(feature = "sqlite")]
    tenants_sqlite: rustango::sql::sqlx::Sqlite, database;
    #[cfg(feature = "mysql")]
    tenants_mysql: rustango::sql::sqlx::MySql, database;
    #[cfg(feature = "postgres")]
    tenants_pg_database: Postgres, database;
    #[cfg(feature = "postgres")]
    tenants_pg_schema: Postgres, schema;
}
