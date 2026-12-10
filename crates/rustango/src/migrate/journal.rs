//! What a MySQL migration across databases already committed, so a run
//! that failed halfway finishes on the next one.
//!
//! MySQL commits each DDL statement on its own. When a migration that
//! touches aliased tables fails after some of them, the statements that
//! committed are saved to `rustango_migrate_journal` in the connection's
//! database. The next run of the same migration, in the same direction,
//! skips them, so nothing is applied twice and nothing hits "already
//! exists". The rows go once the migration is recorded. The table only
//! exists between a failure and the run that finishes it.

use sqlx::MySqlPool;

/// The table, in the connection's own database.
pub(crate) const TABLE: &str = "rustango_migrate_journal";

/// One migration run's committed statements.
#[derive(Debug, Default)]
pub(crate) struct Journal {
    on: bool,
    /// Saved by an earlier run, not yet met again.
    earlier: Vec<String>,
    /// Committed: met again from `earlier`, or run now and committed.
    done: Vec<String>,
    /// Data statements run in the open transaction, not yet committed.
    pending: Vec<String>,
}

impl Journal {
    /// A journal that skips and records nothing.
    pub(crate) fn off() -> Self {
        Self::default()
    }

    /// The statements an earlier run of `migration` in `direction` saved.
    pub(crate) async fn load(
        pool: &MySqlPool,
        migration: &str,
        direction: &str,
    ) -> Result<Self, sqlx::Error> {
        let mut j = Self {
            on: true,
            ..Self::default()
        };
        if !exists(pool).await? {
            return Ok(j);
        }
        j.earlier = crate::sql::audited::query_scalar(format!(
            "SELECT CAST(stmt AS CHAR) FROM {TABLE} WHERE migration = ? AND direction = ? \
             ORDER BY seq"
        ))
        .bind(migration)
        .bind(direction)
        .fetch_all(pool)
        .await?;
        if !j.earlier.is_empty() {
            tracing::info!(
                target: "rustango::migrate",
                migration,
                direction,
                committed = j.earlier.len(),
                "resuming a migration that failed halfway: its committed statements are skipped"
            );
        }
        Ok(j)
    }

    /// Whether this run records its statements.
    pub(crate) fn is_on(&self) -> bool {
        self.on
    }

    /// `true` when an earlier run committed `stmt`: skip it.
    pub(crate) fn skip(&mut self, stmt: &str) -> bool {
        if !self.on {
            return false;
        }
        match self.earlier.iter().position(|s| s == stmt) {
            Some(i) => {
                self.done.push(self.earlier.remove(i));
                true
            }
            None => false,
        }
    }

    /// A data statement ran in the open transaction.
    pub(crate) fn ran_data(&mut self, stmt: &str) {
        if self.on {
            self.pending.push(stmt.to_owned());
        }
    }

    /// The transaction committed: its data statements are done.
    pub(crate) fn committed(&mut self) {
        if self.on {
            self.done.append(&mut self.pending);
        }
    }

    /// A DDL statement committed. MySQL commits the open transaction
    /// before it, so the data statements before it are done too.
    pub(crate) fn ran_ddl(&mut self, stmt: &str) {
        if self.on {
            self.done.append(&mut self.pending);
            self.done.push(stmt.to_owned());
        }
    }

    /// Save what is committed, for the next run.
    pub(crate) async fn save(
        &self,
        pool: &MySqlPool,
        migration: &str,
        direction: &str,
    ) -> Result<(), sqlx::Error> {
        if !self.on {
            return Ok(());
        }
        crate::sql::audited::query(format!(
            "CREATE TABLE IF NOT EXISTS {TABLE} (migration VARCHAR(255) NOT NULL, \
             direction VARCHAR(8) NOT NULL, seq INT NOT NULL, stmt LONGTEXT NOT NULL, \
             PRIMARY KEY (migration, direction, seq))"
        ))
        .execute(pool)
        .await?;
        let mut tx = pool.begin().await?;
        crate::sql::audited::query(format!(
            "DELETE FROM {TABLE} WHERE migration = ? AND direction = ?"
        ))
        .bind(migration)
        .bind(direction)
        .execute(&mut *tx)
        .await?;
        for (seq, stmt) in self.done.iter().enumerate() {
            crate::sql::audited::query(format!(
                "INSERT INTO {TABLE} (migration, direction, seq, stmt) VALUES (?, ?, ?, ?)"
            ))
            .bind(migration)
            .bind(direction)
            .bind(i32::try_from(seq).unwrap_or(i32::MAX))
            .bind(stmt)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        tracing::warn!(
            target: "rustango::migrate",
            migration,
            direction,
            committed = self.done.len(),
            "migration failed halfway; its committed statements are saved, run it again to finish"
        );
        Ok(())
    }

    /// The migration finished: forget both directions, and the table
    /// once it is empty.
    pub(crate) async fn clear(&self, pool: &MySqlPool, migration: &str) -> Result<(), sqlx::Error> {
        if !self.on || !exists(pool).await? {
            return Ok(());
        }
        crate::sql::audited::query(format!("DELETE FROM {TABLE} WHERE migration = ?"))
            .bind(migration)
            .execute(pool)
            .await?;
        let left: i64 = crate::sql::audited::query_scalar(format!("SELECT COUNT(*) FROM {TABLE}"))
            .fetch_one(pool)
            .await?;
        if left == 0 {
            crate::sql::audited::query(format!("DROP TABLE IF EXISTS {TABLE}"))
                .execute(pool)
                .await?;
        }
        Ok(())
    }
}

async fn exists(pool: &MySqlPool) -> Result<bool, sqlx::Error> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_name = ?",
    )
    .bind(TABLE)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}
