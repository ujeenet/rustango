//! A small app with two schedules, their pages in the admin, and staff logins.
//! `README.md` beside this file has the commands; `docs/schedules.md` quotes it.

use std::time::Duration;

use rustango::admin::access::ConsoleAccess;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::jobs::{
    DatabaseJobQueue, Job, JobError, JobRegistry as _, JobsInit, JobsInitError, RunHistory,
};
use rustango::manage::Cli;
use rustango::sql::Pool;
use rustango_schedules::{Schedule, Schedules};
use serde::{Deserialize, Serialize};

/// Where the project keeps its migrations; `schedules sync` wrote `../sched`.
const MIGRATIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/app/migrations");

#[derive(Serialize, Deserialize)]
struct SendDigest {
    to: String,
    top: u32,
}

impl Job for SendDigest {
    const NAME: &'static str = "send_digest";

    async fn run(&self) -> Result<(), JobError> {
        println!("digest: the top {} posts go to {}", self.top, self.to);
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct CleanUp {
    older_than_days: u32,
}

impl Job for CleanUp {
    const NAME: &'static str = "clean_up";

    async fn run(&self) -> Result<(), JobError> {
        println!("clean up: drafts older than {} days", self.older_than_days);
        Ok(())
    }
}

fn schedules() -> Schedules {
    Schedules::new()
        // What may run: the admin offers these two jobs and no others.
        .task::<SendDigest>()
        .task::<CleanUp>()
        // When it runs, until someone changes it in the admin.
        .seed(
            "morning-digest",
            Schedule::cron("0 7 * * 1-5").zone("Europe/Berlin"),
            &SendDigest {
                to: "team@example.com".into(),
                top: 10,
            },
        )
        .seed(
            "clean-up",
            Schedule::every(Duration::from_secs(15 * 60)),
            &CleanUp {
                older_than_days: 30,
            },
        )
}

async fn queue(init: JobsInit) -> Result<DatabaseJobQueue, JobsInitError> {
    // Keeps when each job ran, so the schedule's page can show it.
    let queue = DatabaseJobQueue::new(init.pool().clone()).run_history(RunHistory::new());
    queue.register::<SendDigest>().await;
    queue.register::<CleanUp>().await;
    schedules()
        .install(&queue)
        .await
        .map_err(JobsInitError::other)?;
    Ok(queue)
}

fn admin(pool: Pool) -> axum::Router {
    rustango::admin::Builder::new(pool)
        .title("Schedules demo")
        .admin_prefix("/admin")
        .with_session_auth(SessionSecret::from_env_or_random())
        .console_access(ConsoleAccess::AccessAdmin)
        .build()
}

#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if rustango::env::database_url_from_env().is_err() {
        std::env::set_var("DATABASE_URL", "sqlite://schedules-demo.db?mode=rwc");
    }
    Cli::new()
        .migrations_dir(MIGRATIONS)
        .jobs(queue)
        .nest_with("/admin", admin)
        .run()
        .await
}
