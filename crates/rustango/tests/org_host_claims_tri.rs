//! A host write waits for a concurrent claim of the same host, then
//! refuses it, instead of both tenants getting it (#2099).

#![cfg(all(feature = "tenancy", feature = "testkit"))]

use std::time::Duration;

use rustango::core::Column as _;
use rustango::sql::{Auto, FetcherPool as _, Pool};
use rustango::tenancy::manage::api::{create_tenant, CreateTenantOpts};
use rustango::tenancy::org_edit::{apply, OrgPatch};
use rustango::tenancy::{
    add_host, BackendKind, HostError, Org, OrgHost, StorageMode, TenancyError, TenantPools,
};
use rustango::tri_dialect_test;

async fn setup(pool: &Pool) {
    // Shared registry tables: create what is missing, never drop them.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
}

fn name(tag: &str) -> String {
    format!("claim-{tag}-{}", std::process::id())
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

/// A tenant database on the registry's backend, and the guard that drops it.
async fn tenant_db(pool: &Pool) -> (BackendKind, String, Option<Box<dyn std::any::Any>>) {
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    let scratch = |var: &str| {
        let admin = std::env::var(var).expect(var);
        async move { scratch_db::ScratchDb::create(&admin, "rustango_claim").await }
    };
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => {
            let db = scratch("DATABASE_URL").await;
            (
                BackendKind::Postgres,
                db.url().to_owned(),
                Some(Box::new(db)),
            )
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => {
            let db = scratch("MYSQL_TEST_URL").await;
            (BackendKind::MySql, db.url().to_owned(), Some(Box::new(db)))
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => (BackendKind::Sqlite, "sqlite::memory:".into(), None),
        _ => unreachable!("unhandled variant"),
    }
}

async fn org(pool: &Pool, slug: &str) -> i64 {
    org_with_host(pool, slug, None).await
}

/// As [`org`], with an optional base host.
async fn org_with_host(pool: &Pool, slug: &str, host: Option<String>) -> i64 {
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.to_owned();
        o.display_name = slug.to_owned();
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = Some("sqlite::memory:".into());
        o.host_pattern = host;
    });
    org.save(pool).await.expect("insert org");
    *org.id.get().expect("org id")
}

/// Run `write` while another transaction holds an uncommitted extra-host
/// row for `host` on `owner`, then commit that row.
async fn racing_an_extra_host<T, F>(pool: &Pool, owner: i64, host: &str, write: F) -> T
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let mut tx = rustango::sql::transaction_pool(pool).await.expect("begin");
    let mut row = OrgHost {
        id: Auto::Unset,
        org_id: owner,
        hostname: host.to_owned(),
        enabled: true,
        created_at: Auto::Unset,
    };
    row.insert_tx(&mut tx).await.expect("held host");
    let write = tokio::spawn(write);
    tokio::time::sleep(Duration::from_millis(300)).await;
    tx.commit().await.expect("commit");
    write.await.expect("join")
}

async fn base_host(pool: &Pool, slug: &str) -> Option<String> {
    let orgs: Vec<Org> = Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .fetch(pool)
        .await
        .expect("fetch org");
    orgs.into_iter().next().and_then(|o| o.host_pattern)
}

fn refused<T: std::fmt::Debug>(r: &Result<T, TenancyError>) {
    assert!(
        matches!(r, Err(TenancyError::Validation(m)) if m.contains("already used")),
        "{r:?}"
    );
}

async fn edit_refuses_a_host_claimed_meanwhile(pool: &Pool) {
    let owner = org(pool, &name("edit-a")).await;
    let slug = name("edit-b");
    org(pool, &slug).await;
    let host = format!("{}.example.test", name("edit"));
    let patch = OrgPatch {
        host_pattern: Some(host.clone()),
        ..OrgPatch::default()
    };
    let (p, s) = (pool.clone(), slug.clone());
    let r = racing_an_extra_host(
        pool,
        owner,
        &host,
        async move { apply(&p, &s, &patch).await },
    )
    .await;
    refused(&r);
    assert_eq!(base_host(pool, &slug).await, None);
}

async fn create_refuses_a_host_claimed_meanwhile(pool: &Pool) {
    let owner = org(pool, &name("create-a")).await;
    let slug = name("create-b");
    let host = format!("{}.example.test", name("create"));
    // A database of the registry's backend: another backend's URL is refused.
    let (backend, database_url, _scratch) = tenant_db(pool).await;
    let opts = CreateTenantOpts {
        mode: StorageMode::Database,
        backend: Some(backend),
        database_url: Some(database_url),
        host_pattern: Some(host.clone()),
        no_migrate: true,
        ..CreateTenantOpts::default()
    };
    let (p, s) = (pool.clone(), slug.clone());
    let create = async move {
        let dir = std::path::Path::new("no-migrations");
        match p {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => create_tenant(&TenantPools::new(p), "", dir, &s, opts).await,
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => create_tenant(&TenantPools::new(p), "", dir, &s, opts).await,
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => create_tenant(&TenantPools::new(p), "", dir, &s, opts).await,
            _ => unreachable!("unhandled variant"),
        }
    };
    let r = racing_an_extra_host(pool, owner, &host, create).await;
    refused(&r);
    assert_eq!(base_host(pool, &slug).await, None);
}

/// Exactly one of two results won; the other is the "taken" refusal.
fn one_wins<T: std::fmt::Debug, E: std::fmt::Debug>(
    a: &Result<T, E>,
    b: &Result<T, E>,
    taken: impl Fn(&E) -> bool,
) {
    let refused = |r: &Result<T, E>| r.as_ref().err().is_some_and(&taken);
    assert!(
        (a.is_ok() && refused(b)) || (b.is_ok() && refused(a)),
        "{a:?} / {b:?}"
    );
}

/// Two extra-host claims of one free host at once: MySQL deadlocks the
/// pair, and the loser must retry into "taken", not a driver error.
async fn two_extra_claims_at_once_one_wins(pool: &Pool) {
    let (a, b) = (name("extra-a"), name("extra-b"));
    org(pool, &a).await;
    org(pool, &b).await;
    for i in 0..5 {
        let host = format!("{}-{i}.example.test", name("extra"));
        let (ra, rb) = tokio::join!(
            add_host(pool, &a, &host, "apex.invalid"),
            add_host(pool, &b, &host, "apex.invalid")
        );
        one_wins(&ra, &rb, |e| matches!(e, HostError::Taken(_)));
    }
}

/// Two tenants set one free base host at once: the claim row is gone by
/// commit, so only the claim's lock keeps the second out.
async fn two_base_claims_at_once_one_wins(pool: &Pool) {
    let (a, b) = (name("base-a"), name("base-b"));
    org(pool, &a).await;
    org(pool, &b).await;
    for i in 0..5 {
        let patch = OrgPatch {
            host_pattern: Some(format!("{}-{i}.example.test", name("base"))),
            ..OrgPatch::default()
        };
        let (ra, rb) = tokio::join!(apply(pool, &a, &patch), apply(pool, &b, &patch));
        one_wins(
            &ra,
            &rb,
            |e| matches!(e, TenancyError::Validation(m) if m.contains("already used")),
        );
    }
}

/// Run `apply(slug, patch)` for both slugs at once, `rounds` times with a
/// fresh patch each round; exactly one may win every round.
async fn two_edits_at_once_one_wins(pool: &Pool, tag: &str, patch: impl Fn(usize) -> OrgPatch) {
    let (a, b) = (name(&format!("{tag}-a")), name(&format!("{tag}-b")));
    // A port alone does not route a tenant: give port racers a host.
    let host = |s: &str| (tag == "port").then(|| format!("{s}.example.test"));
    org_with_host(pool, &a, host(&a)).await;
    org_with_host(pool, &b, host(&b)).await;
    for i in 0..10 {
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let edit = |slug: String| {
            let (pool, barrier, patch) = (pool.clone(), barrier.clone(), patch(i));
            tokio::spawn(async move {
                barrier.wait().await;
                apply(&pool, &slug, &patch).await
            })
        };
        let (ra, rb) = (edit(a.clone()), edit(b.clone()));
        let (ra, rb) = (ra.await.expect("join"), rb.await.expect("join"));
        one_wins(
            &ra,
            &rb,
            |e| matches!(e, TenancyError::Validation(m) if m.contains("already used")),
        );
    }
}

/// Two tenants take one free path prefix at once: only one gets it.
async fn two_prefix_claims_at_once_one_wins(pool: &Pool) {
    let tag = name("pfx");
    two_edits_at_once_one_wins(pool, "pfx", |i| OrgPatch {
        path_prefix: Some(format!("/{tag}-{i}")),
        ..OrgPatch::default()
    })
    .await;
}

/// Two tenants take one free port at once: only one gets it.
async fn two_port_claims_at_once_one_wins(pool: &Pool) {
    // Per backend and run, so the shared registry's earlier rows never clash.
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_micros()
        % 1_000;
    let base = 20_000 + run * 10 + port_offset(pool);
    two_edits_at_once_one_wins(pool, "port", |i| OrgPatch {
        port: Some((base as usize + i).to_string()),
        ..OrgPatch::default()
    })
    .await;
}

fn port_offset(pool: &Pool) -> u32 {
    match pool.dialect().kind() {
        rustango::sql::DialectKind::Postgres => 10_000,
        rustango::sql::DialectKind::Mysql => 20_000,
        rustango::sql::DialectKind::Sqlite => 30_000,
        _ => unreachable!("unhandled variant"),
    }
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        edit_refuses_a_host_claimed_meanwhile,
        create_refuses_a_host_claimed_meanwhile,
        two_extra_claims_at_once_one_wins,
        two_base_claims_at_once_one_wins,
        two_prefix_claims_at_once_one_wins,
        two_port_claims_at_once_one_wins,
    ],
}
