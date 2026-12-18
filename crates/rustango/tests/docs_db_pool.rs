//! Backing test for `docs/database-tuning.md` — the pool types example and
//! the option defaults its table publishes. SQLite in memory, no server.

/// Always compiled, so a build without `sqlite` says it asserted nothing.
#[test]
fn feature_summary() {
    let on = cfg!(feature = "sqlite");
    println!(
        "pool docs guard: sqlite = {on} — {} assertion(s) active",
        usize::from(on) * 2
    );
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use std::time::Duration;

    use rustango::sql::{Pool, SqlitePool, SqlitePoolOptions};

    /// The page's example, as written.
    #[tokio::test]
    async fn the_pool_types_example_runs() -> Result<(), Box<dyn std::error::Error>> {
        let typed: SqlitePool = SqlitePoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .after_connect(|conn| {
                Box::pin(async move {
                    sqlx::query("PRAGMA foreign_keys = ON")
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .connect("sqlite::memory:")
            .await?;

        let (one,): (i64,) = sqlx::query_as("SELECT 1").fetch_one(&typed).await?;
        assert_eq!(one, 1);

        let mut conn = typed.acquire().await?;
        sqlx::query("CREATE TABLE note (id INTEGER PRIMARY KEY, body TEXT)")
            .execute(&mut conn)
            .await?;
        drop(conn);

        let mut tx = typed.begin().await?;
        sqlx::query("INSERT INTO note (body) VALUES ('hi')")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        let (fk,): (i64,) = sqlx::query_as("PRAGMA foreign_keys")
            .fetch_one(&typed)
            .await?;
        assert_eq!(fk, 1, "after_connect ran");
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM note")
            .fetch_one(&typed)
            .await?;
        assert_eq!(n, 1, "the transaction committed");

        let pool = Pool::from(typed);
        assert!(pool.as_sqlite().is_some());
        Ok(())
    }

    /// The defaults table on the page.
    #[test]
    fn the_published_defaults_hold() {
        let o = SqlitePoolOptions::new();
        assert_eq!(o.get_max_connections(), 10);
        assert_eq!(o.get_min_connections(), 0);
        assert_eq!(o.get_acquire_timeout(), Duration::from_secs(30));
        assert_eq!(o.get_idle_timeout(), Some(Duration::from_secs(600)));
        assert_eq!(o.get_max_lifetime(), Some(Duration::from_secs(1800)));
        assert!(!o.get_test_before_acquire());
        assert_eq!(o.get_idle_ping_after(), Duration::from_secs(30));
        assert_eq!(
            o.max_connections(0).get_max_connections(),
            1,
            "0 is read as 1"
        );
    }
}
