//! A database to try things in: a new SQLite file, with the crate's own two
//! tables made by its migrations, as an app does it.

use rustango::sql::Pool;

pub type BoxError = Box<dyn std::error::Error>;

/// Keep the folder: the database goes with it.
pub async fn new_database() -> Result<(Pool, tempfile::TempDir), BoxError> {
    let project = tempfile::tempdir()?;
    let file = project.path().join("app.db");
    let pool = Pool::connect(&format!("sqlite:{}?mode=rwc", file.display())).await?;

    // The same as `manage dynmodels sync`, then `manage dbmigrate apply`.
    let dir = project.path().join("migrations");
    rustango_dynmodels::sync_migrations(&dir, &pool).await?;
    // And `manage schedules sync`, for an app with timetables.
    #[cfg(feature = "schedules")]
    rustango_schedules::sync_migrations(&dir, &pool).await?;
    let apply = ["dbmigrate", "apply"].map(String::from);
    rustango::manage::migrate::run_with_writer(&pool, &dir, apply, &mut Vec::new()).await?;
    Ok((pool, project))
}
