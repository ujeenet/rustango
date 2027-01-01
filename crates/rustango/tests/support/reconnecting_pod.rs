//! Another pod with a tenant cached: its pool opens a new session as soon
//! as one is ended, until stopped.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
#[cfg(feature = "postgres")]
use std::time::Instant;

use rustango::core::tenant::Org;
use rustango::tenancy::{TenantDb, TenantPools};

pub struct ReconnectingPod {
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl ReconnectingPod {
    /// Returns once the pod holds a session in `org`'s database.
    pub async fn start<DB: TenantDb>(pools: TenantPools<DB>, org: Org) -> Self {
        let pools = Arc::new(pools);
        let stop = Arc::new(AtomicBool::new(false));
        let (up, connected) = tokio::sync::oneshot::channel();
        let task = tokio::spawn({
            let stop = stop.clone();
            async move {
                let mut up = Some(up);
                while !stop.load(Ordering::Relaxed) {
                    if let Ok(pool) = pools.scoped_pool(&org).await {
                        let one = rustango::sql::raw_execute_pool("SELECT 1", Vec::new(), &pool);
                        if one.await.is_ok() {
                            if let Some(up) = up.take() {
                                let _ = up.send(());
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                pools.invalidate(&org.slug).await;
            }
        });
        connected.await.expect("the pod connected");
        Self { stop, task }
    }

    pub async fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        self.task.await.unwrap();
    }
}

/// Run `purge` with `pg_database` held, so its next `ALTER` or `DROP
/// DATABASE` on `db` waits; let go once that wait is seen and the pod has
/// had time to reconnect, or as soon as `purge` ends. The reconnect then
/// always lands in the gap, and other suites on the server wait briefly.
#[cfg(feature = "postgres")]
#[allow(dead_code)]
pub async fn race_the_drop<F: std::future::Future>(
    admin_url: &str,
    db: &str,
    purge: F,
) -> F::Output {
    use rustango::sql::sqlx::{self, Connection as _};
    let mut hold = sqlx::PgConnection::connect(admin_url).await.unwrap();
    sqlx::raw_sql("BEGIN; LOCK TABLE pg_catalog.pg_database IN SHARE MODE")
        .execute(&mut hold)
        .await
        .unwrap();
    let watcher = rustango::sql::PgPool::connect(admin_url).await.unwrap();
    let seen = async {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                 AND query ~* '^(ALTER|DROP) DATABASE' AND strpos(query, $1) > 0",
            )
            .bind(db)
            .fetch_one(&watcher)
            .await
            .unwrap();
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    tokio::pin!(purge);
    let out = tokio::select! {
        out = &mut purge => {
            hold.close().await.unwrap();
            out
        }
        () = seen => {
            hold.close().await.unwrap();
            purge.await
        }
    };
    watcher.close().await;
    out
}
