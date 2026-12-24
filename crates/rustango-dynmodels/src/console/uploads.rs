//! The files people import: how one is read, and the job that saves its rows.

use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rustango::__dynmodels::app_judges_rows;
use rustango::core::{Column as _, Relation};
use rustango::jobs::{Dispatch, Job, JobCtx, JobError, JobRegistry};
use rustango::orm::audit::{self, AuditOp};
use rustango::sql::{FetcherPool as _, Pool, UpdaterPool as _};
use rustango::storage::StorageError;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::rights::Person;
use super::words::explain;
use super::{rights, Console};
use crate::tables::refresh::wanting;
use crate::tables::since::Since;
use crate::tables::LogImport;
use crate::{
    CsvImport, CsvReport, DynImport, DynModel, DynModelError, DynState, DynTable, DynUpload,
    DynUploadState, RefreshSummary,
};

/// Where the files are in the storage.
pub(super) const FOLDER: &str = "dyn-imports/";
/// How often a running import says how far it is.
const NEWS: Duration = Duration::from_secs(2);
/// Files older than this go, with what is known of them.
const KEEP: chrono::Duration = chrono::Duration::days(7);

/// What a file has between two cells: the value of the form, and its name.
pub(super) const SPLITS: [(&str, &str, u8); 3] = [
    ("comma", "Comma", b','),
    ("semicolon", "Semicolon (Excel in many countries)", b';'),
    ("tab", "Tab", b'\t'),
];

pub(super) fn delimiter(name: &str) -> u8 {
    let found = SPLITS.iter().find(|(n, ..)| *n == name);
    found.map_or(b',', |(.., byte)| *byte)
}

/// How to read one file, as a person chose it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Choices {
    pub(super) split: String,
    /// The column of each header; `None` leaves it out.
    pub(super) columns: Vec<(String, Option<String>)>,
    pub(super) by: Vec<String>,
    pub(super) keep_good: bool,
    /// Counts the saves of these choices: what was read with others is no part
    /// of this import.
    pub(super) round: u32,
    /// The newest entry of the history when they were made: a rename after it
    /// is followed.
    pub(super) seen: i64,
}

impl Choices {
    pub(super) fn of(row: &DynUpload) -> Self {
        serde_json::from_value(row.choices.clone()).unwrap_or_default()
    }

    pub(super) fn json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }

    /// These choices with the names that the columns of `table` have now.
    ///
    /// # Errors
    /// The table is another one, or a chosen column is gone.
    pub(super) async fn renamed(&self, table: &DynTable, pool: &Pool) -> Result<Self, Stop> {
        let since = Since::read(&table.name, self.seen, pool).await?;
        let since = since.ok_or_else(|| {
            Stop::Never(
                "This is a new table with the name of the old one. Upload the file again."
                    .to_owned(),
            )
        })?;
        let now = |name: &String| {
            since.now(name).ok_or_else(|| {
                Stop::Never(format!(
                    "The column `{name}` was dropped after the columns were chosen. Start a new \
                     import."
                ))
            })
        };
        let mut out = self.clone();
        for (_, to) in &mut out.columns {
            *to = to.as_ref().map(now).transpose()?;
        }
        out.by = self.by.iter().map(now).collect::<Result<_, _>>()?;
        Ok(out)
    }

    /// The codenames a person needs to import so into `model`.
    fn needs(&self, table: &str, model: &DynModel) -> Vec<String> {
        let mut out = vec![format!("{table}.view"), format!("{table}.add")];
        if !self.by.is_empty() {
            out.push(format!("{table}.change"));
        }
        let chosen = self.columns.iter().filter_map(|(_, to)| to.as_ref());
        for f in chosen.filter_map(|to| model.columns().find(|f| f.column == to)) {
            // A row with a time in it is in the trash.
            if model.schema().soft_delete_column == Some(f.column) {
                out.push(format!("{table}.delete"));
            }
            if let Some(Relation::Fk { to, .. } | Relation::O2O { to, .. }) = f.relation {
                out.push(format!("{to}.view"));
            }
        }
        out
    }

    pub(super) fn import(&self, row: &DynUpload) -> CsvImport {
        let mut how = CsvImport::new()
            .delimiter(delimiter(&self.split))
            .max_bytes(row.size.unsigned_abs())
            .resume_as(self.name(row));
        for (header, column) in &self.columns {
            how = match column {
                Some(column) => how.column(header, column),
                None => how.skip(header),
            };
        }
        let by: Vec<&str> = self.by.iter().map(String::as_str).collect();
        how = how.update_by(&by);
        if self.keep_good {
            how = how.keep_good_rows();
        }
        how
    }

    /// The [`DynImport`] that knows how far it is. SQLite may give the number
    /// of a row again, so the time is in it.
    fn name(&self, row: &DynUpload) -> String {
        let made = row.created_at.get().map(chrono::DateTime::timestamp_micros);
        let (id, made) = (id_of(row), made.unwrap_or_default());
        format!("admin upload {id} {made} {}", self.round)
    }

    /// What is saved already.
    pub(super) async fn so_far(
        &self,
        row: &DynUpload,
        pool: &Pool,
    ) -> Result<CsvReport, DynModelError> {
        let of = DynImport::objects().where_(DynImport::name.eq(self.name(row)));
        let found = of.fetch(pool).await?.into_iter().next();
        let report = found.map(|r| serde_json::from_value(r.report).unwrap_or_default());
        Ok(report.unwrap_or_default())
    }
}

pub(super) fn id_of(row: &DynUpload) -> i64 {
    row.id.get().copied().unwrap_or_default()
}

/// The upload `id`.
pub(super) async fn find(id: i64, pool: &Pool) -> Result<Option<DynUpload>, DynModelError> {
    let rows = DynUpload::objects().filter("id", id).fetch(pool).await?;
    Ok(rows.into_iter().next())
}

/// Save `rows` when it still is in the state `from`; `false` when it is not.
pub(super) async fn turn(
    row: &DynUpload,
    from: DynUploadState,
    pool: &Pool,
) -> Result<bool, DynModelError> {
    let set = DynUpload::objects()
        .filter("id", id_of(row))
        .where_(DynUpload::state.eq(from))
        .update()
        .set("state", row.state)
        .set("file", row.file.clone())
        .set("done", row.done)
        .set("choices", row.choices.clone())
        .set("why", row.why.clone())
        .set("report", row.report.clone())
        .set("updated_at", chrono::Utc::now());
    Ok(set.execute(pool).await? == 1)
}

impl Console {
    /// Take the file of `row` away, and all that is known of it.
    pub(super) async fn forget(&self, row: DynUpload, pool: &Pool) -> Result<(), String> {
        if let Some(files) = self.files.as_ref().filter(|_| !row.file.is_empty()) {
            let gone = files.delete(&row.file).await;
            gone.map_err(|e| format!("`{}` was not removed: {e}", row.file))?;
        }
        let name = Choices::of(&row).name(&row);
        let known = DynImport::objects().where_(DynImport::name.eq(name));
        let of = async {
            for import in known.fetch(pool).await? {
                import.delete(pool).await?;
            }
            row.delete(pool).await
        };
        of.await.map(drop).map_err(|e| e.to_string())
    }

    /// Take away what nobody touched for a week.
    pub(super) async fn forget_old(&self, pool: &Pool) {
        let old = chrono::Utc::now() - KEEP;
        let old = DynUpload::objects().where_(DynUpload::updated_at.lt(old));
        let old = old.limit(20).fetch(pool).await.unwrap_or_default();
        for row in old {
            if let Err(e) = self.forget(row, pool).await {
                tracing::warn!(target: "rustango::dynmodels", error = %e, "an old upload");
            }
        }
    }

    /// Give the imports and refreshes of the admin to the workers of `queue`. Call it in
    /// every process that runs jobs, before the queue starts. An import runs
    /// in the queue of its own database, or of its own tenant. Pass the queue
    /// itself, not a wrapper around it; the app may wrap it afterwards.
    ///
    /// ```no_run
    /// # use rustango::jobs::JobRegistry;
    /// # use rustango::storage::BoxedStorage;
    /// # use rustango_dynmodels::{Console, DynModelError};
    /// # async fn start(queue: &impl JobRegistry, disk: BoxedStorage) -> Result<(), DynModelError> {
    /// let console = Console::new("ud_")?.storage(disk);
    /// console.jobs(queue).await;
    /// console.install()?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn jobs(&self, queue: &impl JobRegistry) {
        let console = Arc::new(self.clone());
        let run = move |job: ImportRows, ctx: JobCtx| {
            let console = Arc::clone(&console);
            async move { console.import(job.upload, &ctx).await }
        };
        queue.register_with::<ImportRows, _, _>(run).await;
        let specs = self.specs.clone();
        let run = move |job: RefreshSummary, ctx: JobCtx| {
            let specs = specs.clone();
            async move { job.run_shown(&specs, &ctx).await }
        };
        queue.register_with::<RefreshSummary, _, _>(run).await;
        self.workers.keep(queue).await;
    }

    async fn import(&self, upload: i64, ctx: &JobCtx) -> Result<(), JobError> {
        let away = |e: DynModelError| JobError::Retryable(e.to_string());
        let pool = ctx.pool().ok_or_else(|| {
            JobError::Fatal("an import needs a queue that is in a database".to_owned())
        })?;
        let Some(mut row) = find(upload, pool).await.map_err(away)? else {
            return Ok(());
        };
        let was = row.state;
        if !matches!(was, DynUploadState::Waiting | DynUploadState::Running) {
            return Ok(());
        }
        row.state = DynUploadState::Running;
        if !turn(&row, was, pool).await.map_err(away)? {
            return Ok(());
        }
        let choices = Choices::of(&row);
        match self.save_rows(&row, &choices, pool).await {
            Ok((table, report)) => {
                // Before the import is over: a run after a crash asks for it again.
                if report.saved > 0 {
                    for summary in wanting(&table, pool).await.map_err(away)? {
                        let job = RefreshSummary::new(summary);
                        ctx.enqueue(&job, Dispatch::now()).await?;
                    }
                }
                row.state = DynUploadState::Done;
                row.done = row.size;
                row.report = json!(report);
                if let Some(files) = &self.files {
                    match files.delete(&row.file).await {
                        Ok(()) => row.file = String::new(),
                        // It goes with the old ones.
                        Err(e) => {
                            tracing::warn!(target: "rustango::dynmodels", error = %e, "an upload");
                        }
                    }
                }
                turn(&row, DynUploadState::Running, pool)
                    .await
                    .map_err(away)?;
                Ok(())
            }
            Err(Stop::Later(e)) if ctx.attempt() < ImportRows::MAX_ATTEMPTS => {
                Err(JobError::Retryable(e))
            }
            Err(stop) => {
                row.state = DynUploadState::Failed;
                let report = choices.so_far(&row, pool).await.map_err(away)?;
                row.report = json!(report);
                self.note_part(&row, report.saved, pool).await;
                let end = match stop {
                    Stop::Rows(report) => {
                        row.why = format!(
                            "Nothing was saved. Wrong rows: {} of {}.",
                            report.refused, report.rows
                        );
                        row.report = json!(report);
                        Ok(())
                    }
                    Stop::Never(why) => {
                        row.why = why;
                        Ok(())
                    }
                    Stop::Later(e) => {
                        "The database did not answer as expected, five times."
                            .clone_into(&mut row.why);
                        Err(JobError::Fatal(e))
                    }
                };
                turn(&row, DynUploadState::Running, pool)
                    .await
                    .map_err(away)?;
                end
            }
        }
    }

    /// The entry of a file that stopped after `saved` rows.
    async fn note_part(&self, row: &DynUpload, saved: u64, pool: &Pool) {
        let Ok((table, model)) = self.target(row, pool).await else {
            return;
        };
        if saved == 0 || model.schema().audit_track.is_some() {
            return;
        }
        let said = format!("Imported {saved} rows from {}, then it stopped", row.name);
        let entry = rights::entry(&table, AuditOp::Update, &said);
        // The rows are saved already, so a lost entry can only be logged.
        if let Err(e) = audit::emit_one(pool, &entry).await {
            let table = &table.name;
            tracing::error!(target: "rustango::dynmodels", table, error = %e, "audit entry");
        }
    }

    async fn save_rows(
        &self,
        row: &DynUpload,
        choices: &Choices,
        pool: &Pool,
    ) -> Result<(String, CsvReport), Stop> {
        let (table, model) = self.target(row, pool).await?;
        let choices = &choices.renamed(&table, pool).await?;
        may_still(row, choices, &table, &model, pool).await?;
        let file = self.file(row).await?;
        let read = Arc::new(AtomicU64::new(0));
        let file = Counted(Cursor::new(file), Arc::clone(&read));
        let how = choices.import(row);
        // With the audit on, each row has an entry of its own.
        let name = table.name.clone();
        let log = match model.schema().audit_track {
            Some(_) => None,
            None => {
                let from = row.name.clone();
                let log: LogImport = Box::new(move |report| {
                    let said = format!("Imported {} rows from {from}", report.saved);
                    rights::entry(&table, AuditOp::Update, &said)
                });
                Some(log)
            }
        };
        let run = how.run_logged(&model, file, log, pool);
        // On a connection of its own: the rows may be in one long transaction.
        let news = async {
            loop {
                tokio::time::sleep(NEWS).await;
                let done = i64::try_from(read.load(Ordering::Relaxed)).unwrap_or(i64::MAX);
                let set = DynUpload::objects()
                    .filter("id", id_of(row))
                    .where_(DynUpload::state.eq(DynUploadState::Running))
                    .update()
                    .set("done", done)
                    .set("updated_at", chrono::Utc::now());
                // SQLite has one writer, so nobody hears of it there.
                let _ = set.execute(pool).await;
            }
        };
        tokio::select! {
            report = run => Ok((name, report?)),
            () = news => unreachable!("it has no end"),
        }
    }

    /// The table the file goes to, by the name it has now.
    async fn target(&self, row: &DynUpload, pool: &Pool) -> Result<(DynTable, DynModel), Stop> {
        let tables = DynTable::objects()
            .filter("id", row.table_id)
            .where_(DynTable::state.eq(DynState::Ready));
        let table = tables.fetch(pool).await.map_err(DynModelError::from)?;
        let gone = || {
            let why = "The table is gone, or its last change is not finished.";
            Stop::Never(why.to_owned())
        };
        let table = table.into_iter().next().ok_or_else(gone)?;
        let found = self
            .specs
            .for_admin(&table.name, &|_| false, (false, pool))
            .await?;
        Ok((table, found.ok_or_else(gone)?.model))
    }

    /// The bytes of the file; an upload is never larger than the limit.
    pub(super) async fn file(&self, row: &DynUpload) -> Result<Vec<u8>, Stop> {
        let Some(files) = &self.files else {
            let why = "The worker has no storage: call `Console::storage` there too.";
            return Err(Stop::Never(why.to_owned()));
        };
        files.load(&row.file).await.map_err(|e| match e {
            StorageError::NotFound(_) => {
                Stop::Never("The file is not there any more. Upload it again.".to_owned())
            }
            e => Stop::Later(e.to_string()),
        })
    }
}

/// Whether who gave the file may still import it: a job runs later than its page.
async fn may_still(
    row: &DynUpload,
    choices: &Choices,
    table: &DynTable,
    model: &DynModel,
    pool: &Pool,
) -> Result<(), Stop> {
    if app_judges_rows(&table.name, &IMPORTS) {
        return Err(Stop::Never(JUDGED.to_owned()));
    }
    let person = serde_json::from_value::<Person>(row.person.clone());
    let person = person.map_err(|e| Stop::Later(format!("who gave the file: {e}")))?;
    let lacks = person.lacks(&choices.needs(&table.name, model), pool).await;
    match lacks.map_err(Stop::Later)? {
        None => Ok(()),
        Some(codename) => Err(Stop::Never(format!(
            "Who gave the file may not import it any more: they need the right `{codename}`."
        ))),
    }
}

/// What an import does with rows.
pub(super) const IMPORTS: [&str; 3] = ["view", "add", "change"];

/// Why there is no import for such a table.
pub(super) const JUDGED: &str =
    "The app has its own rules for the rows of this table, and an import cannot ask them for each \
     row. Add the rows one by one.";

/// Why an import ended without its rows.
pub(super) enum Stop {
    /// Another run may do it.
    Later(String),
    /// In words for people.
    Never(String),
    Rows(Box<CsvReport>),
}

impl From<DynModelError> for Stop {
    fn from(e: DynModelError) -> Self {
        match e {
            DynModelError::NotImported(report) => Self::Rows(report),
            DynModelError::Csv { .. } => Self::Never(csv_text(&e)),
            DynModelError::Exec(_) | DynModelError::Busy { .. } => Self::Later(e.to_string()),
            e => Self::Never(explain(&e).1),
        }
    }
}

/// `e` of a file, for people.
pub(super) fn csv_text(e: &DynModelError) -> String {
    match e {
        DynModelError::Csv { line, why } => format!("Line {line} of the file: {why}."),
        e => explain(e).1,
    }
}

/// A reader that says how far it is.
struct Counted<R>(R, Arc<AtomicU64>);

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Save the rows of one uploaded file.
#[derive(Serialize, Deserialize)]
pub(super) struct ImportRows {
    pub(super) upload: i64,
}

impl Job for ImportRows {
    const NAME: &'static str = "dyn:import";

    async fn run(&self) -> Result<(), JobError> {
        Err(JobError::Fatal(
            "register it with `Console::jobs`".to_owned(),
        ))
    }
}
