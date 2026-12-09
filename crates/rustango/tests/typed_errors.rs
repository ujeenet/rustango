//! Error conditions a caller branches on arrive as typed variants, not text.
#![cfg(all(feature = "sqlite", feature = "tenancy"))]

use std::sync::Arc;

use rustango::auth::jti_store::{JtiFuture, JtiStore, JtiStoreError};
use rustango::core::aggregates::stddev;
use rustango::core::tenant::{BackendKind, Org, StorageMode};
use rustango::core::{AggregateQuery, Model as _, Op};
use rustango::migrate::{v2, MigrateError};
use rustango::sql::{Dialect as _, ExecError, FetcherPool as _, Pool, PoolError, SqlError, Sqlite};
use rustango::tenancy::{TenancyError, TenantPools};
use rustango::Model;

#[derive(Model)]
#[rustango(table = "te_doc")]
#[allow(dead_code)]
pub struct Doc {
    #[rustango(primary_key)]
    id: i64,
    data: serde_json::Value,
}

async fn memory() -> Pool {
    Pool::connect("sqlite::memory:").await.expect("sqlite pool")
}

/// An engine v1 entry handed to the v2 runner carries its stable code.
#[tokio::test]
async fn a_v2_refusal_carries_its_code() {
    let pool = memory().await;
    let v1 = [(
        "0001_initial",
        r#"{"name": "0001_initial", "created_at": "", "snapshot": {"tables": []}, "forward": []}"#,
    )];
    let err = rustango::migrate::migrate_embedded_v2(&pool, &[&v1])
        .await
        .expect_err("a v1 entry is refused");
    assert!(err.to_string().starts_with("MV2-E017: "), "{err}");
    match err {
        MigrateError::V2 { code, .. } => {
            assert_eq!(code, v2::Code::Engine);
            assert_eq!(code.as_str(), "MV2-E017");
        }
        other => panic!("expected MigrateError::V2, got {other:?}"),
    }
}

/// A failed connect keeps the diagnosis, so a caller can branch on the fault.
#[tokio::test]
async fn a_connect_failure_keeps_its_diagnosis() {
    let err = Pool::connect("sqlite:///no/such/dir/te.db?mode=ro")
        .await
        .expect_err("no such file");
    assert!(err.to_string().starts_with("connect: "), "{err}");
    match err {
        PoolError::Connect(d) => assert!(d.endpoint.contains("te.db"), "{d:?}"),
        other => panic!("expected PoolError::Connect, got {other:?}"),
    }
}

/// One variant per refusal: aggregates and operators, whichever backend lacks them.
#[tokio::test]
async fn unsupported_sql_has_one_variant_per_kind() {
    let q = AggregateQuery::new(Doc::SCHEMA, vec![("s".into(), stddev("id").build())]);
    let err = Sqlite.compile_aggregate(&q).unwrap_err();
    assert!(
        matches!(
            err,
            SqlError::AggregateNotSupportedInDialect {
                dialect: "sqlite",
                ..
            }
        ),
        "{err:?}"
    );
    let pool = memory().await;
    let err = Doc::objects()
        .filter_op("data", Op::JsonHasKey, "k")
        .fetch(&pool)
        .await
        .map(|rows: Vec<Doc>| rows.len())
        .expect_err("SQLite has no JSON key operators");
    assert!(
        matches!(
            err,
            ExecError::Sql(SqlError::OpNotSupportedInDialect {
                dialect: "sqlite",
                ..
            })
        ),
        "{err:?}"
    );
}

fn org(slug: &str, mode: StorageMode, url: Option<&str>) -> Org {
    rustango::testkit::org_with(|o| {
        o.slug = slug.to_owned();
        o.display_name = slug.to_owned();
        o.storage_mode = mode;
        o.backend_kind = BackendKind::Sqlite;
        o.schema_name = (mode == StorageMode::Schema).then(|| slug.to_owned());
        o.database_url = url.map(str::to_owned);
    })
}

/// Tenancy conditions a caller answers differently are their own variants.
#[tokio::test]
async fn tenancy_conditions_are_typed() {
    let registry = rustango::sql::sqlx::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("registry");
    let pools: TenantPools<rustango::sql::sqlx::Sqlite> = TenantPools::new(registry);
    let err = pools
        .database_pool_for_org(&org("schemy", StorageMode::Schema, None))
        .await
        .expect_err("schema mode on SQLite");
    assert!(err.to_string().contains("schema-mode"), "{err}");
    assert!(
        matches!(&err, TenancyError::SchemaModeUnsupported { slug, .. } if slug == "schemy"),
        "{err:?}"
    );
    let err = pools
        .database_pool_for_org(&org("nourl", StorageMode::Database, None))
        .await
        .expect_err("no database_url");
    assert!(
        matches!(&err, TenancyError::MissingDatabaseUrl { slug, .. } if slug == "nourl"),
        "{err:?}"
    );
}

/// A store that cannot answer.
struct Down;

impl JtiStore for Down {
    fn is_used<'a>(&'a self, _: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async { Err(JtiStoreError::new("store down")) })
    }
    fn mark_used<'a>(&'a self, _: &'a str, _: i64) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async { Err(JtiStoreError::new("store down")) })
    }
}

/// A store outage refuses tokens: an error never reads as "not revoked".
#[tokio::test]
async fn a_jti_store_outage_fails_closed() {
    let jwt = rustango::tenancy::jwt_lifecycle::JwtLifecycle::new(
        rustango::auth::signed_cookie::SessionSecret::from_bytes(vec![7; 32]),
    )
    .with_jti_store(Arc::new(Down));
    let pair = jwt.issue_pair(7);
    assert!(jwt.verify_access(&pair.access).await.is_none(), "access");
    assert!(jwt.refresh(&pair.refresh).await.is_none(), "refresh");
}

/// The permission API passes the executor's error through, not a driver
/// error made from its text.
#[tokio::test]
async fn permission_errors_keep_their_type() {
    let pool = memory().await;
    let err = rustango::auth::permissions::has_perm_pool(
        rustango::auth::permissions::UserId::new(1),
        "post.view",
        &pool,
    )
    .await
    .expect_err("no tables");
    assert!(matches!(err, TenancyError::Exec(_)), "{err:?}");
}
