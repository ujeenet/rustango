//! The Rust examples of the run history section in `docs/jobs.md`, compiled.
#![cfg(feature = "jobs-postgres")]

#[path = "support/doc_snippet.rs"]
mod doc_snippet;

#[test]
fn the_guide_publishes_the_compiled_snippets() {
    doc_snippet::assert_published_in_english(include_str!("jobs_history_doc.rs"), "jobs.md");
}

#[allow(dead_code)]
#[rustfmt::skip]
mod blocks {
    use std::time::Duration;

    use rustango::jobs::JobError;
    use rustango::sql::Pool;

    fn dead(pool: Pool) {
        // doc-snippet:start
        // The queue does it, about once an hour.
        let queue = DatabaseJobQueue::with_workers(pool.clone(), 4)
            .purge_failed_after(Duration::from_secs(90 * 86_400));
        // doc-snippet:end
        drop(queue);
    }

    fn on(pool: Pool) {
        // doc-snippet:start
        use rustango::jobs::{DatabaseJobQueue, RunHistory};

        let queue = DatabaseJobQueue::with_workers(pool.clone(), 4)
            .run_history(RunHistory::new());
        // doc-snippet:end
        drop(queue);
    }

    fn ages() {
        // doc-snippet:start
        use rustango::jobs::{HistoryMode, RunHistory};

        let history = RunHistory::new()
            .keep_ok(Duration::from_secs(86_400))              // good runs: one day
            .keep_failures(Duration::from_secs(30 * 86_400))   // all others: 30 days
            .mode(HistoryMode::FailuresOnly);                  // write only runs that did not go well
        // doc-snippet:end
        let _ = history;
    }

    use rustango::jobs::{DatabaseJobQueue, HistoryMode, Job};

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Heartbeat;
    // doc-snippet:start
    impl Job for Heartbeat {
        const NAME: &'static str = "heartbeat";
        const HISTORY: HistoryMode = HistoryMode::FailuresOnly;   // or HistoryMode::Never
        // doc-snippet:end
        async fn run(&self) -> Result<(), JobError> {
            Ok(())
        }
    }

    async fn read(pool: Pool) -> Result<(), JobError> {
        // doc-snippet:start
        use rustango::jobs::{DatabaseJobQueue, RunFilter, RunOutcome};

        // What failed since yesterday? Newest first, 50 at a time.
        let yesterday = chrono::Utc::now() - chrono::Duration::days(1);
        let failed = RunFilter::new().outcome(RunOutcome::Failed).since(yesterday);
        let page = DatabaseJobQueue::runs(&pool, &failed).await?;
        for run in &page.runs {
            println!("{} failed after {:?}: {:?}", run.name, run.duration, run.error);
        }
        // The next page, if there is one.
        if let Some(next) = page.next {
            let older = DatabaseJobQueue::runs(&pool, &failed.before(next)).await?;
            println!("and {} more", older.runs.len());
        }

        // How is each job type doing?
        for t in DatabaseJobQueue::run_summary(&pool, yesterday).await? {
            println!("{}: {} good, {} not, average {:?}", t.name, t.ok, t.failed, t.average);
        }
        // doc-snippet:end
        Ok(())
    }
}
