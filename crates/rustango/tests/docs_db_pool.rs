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
        let page = include_str!("../../../docs/database-tuning.md");
        let row = |method: &str| -> String {
            let cell = format!("| `{method}` |");
            let line = page
                .lines()
                .find(|l| l.starts_with(&cell))
                .unwrap_or_else(|| panic!("no `{method}` row on the page"));
            line[cell.len()..]
                .split('|')
                .next()
                .unwrap()
                .trim()
                .to_owned()
        };
        let human = |d: Duration| match d.as_secs() {
            s if s >= 60 && s % 60 == 0 => format!("{} min", s / 60),
            s => format!("{s} s"),
        };
        let o = SqlitePoolOptions::new();
        assert_eq!(
            row("max_connections(n)"),
            o.get_max_connections().to_string()
        );
        assert_eq!(
            row("min_connections(n)"),
            o.get_min_connections().to_string()
        );
        assert_eq!(row("acquire_timeout(d)"), human(o.get_acquire_timeout()));
        assert_eq!(row("idle_timeout(d)"), human(o.get_idle_timeout().unwrap()));
        assert_eq!(row("max_lifetime(d)"), human(o.get_max_lifetime().unwrap()));
        assert_eq!(
            row("test_before_acquire(on)"),
            format!("`{}`", o.get_test_before_acquire())
        );
        assert_eq!(row("idle_ping_after(d)"), human(o.get_idle_ping_after()));
        assert_eq!(
            o.max_connections(0).get_max_connections(),
            1,
            "0 is read as 1"
        );
    }
}
