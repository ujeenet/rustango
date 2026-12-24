//! Rows from a CSV file: upload it, choose its columns, look, and let a job
//! save them.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Multipart};
use rustango::__dynmodels::{admin_rows, app_judges_rows};
use rustango::core::{Column as _, FieldSchema, Relation, WhereExpr};
use rustango::jobs::{Dispatch, JobSink as _};
use rustango::sql::{atomic, FetcherPool as _};
use rustango::storage::uploads::{save_uploads, UploadConfig, UploadError};
use rustango::Auto;

use super::super::rights::Person;
use super::super::uploads::{
    self, csv_text, delimiter, find, turn, Choices, ImportRows, Stop, FOLDER, JUDGED, SPLITS,
};
use super::rows::{splits, Rows};
use super::*;
use crate::tables::since::last_change;
use crate::{CsvImport, CsvPreview, CsvReport, DynModel, DynUpload, DynUploadState as State};

/// Rows the preview checks, and those it shows.
const CHECKED: usize = 1000;
const SHOWN: usize = 5;
/// Problems on one page.
const TOLD: usize = 20;
/// An import that says nothing for so long has lost its worker.
const SILENT: chrono::Duration = chrono::Duration::minutes(10);
/// What a form has around its file.
const AROUND: usize = 64 << 10;

/// The queue of the database this admin works on.
enum Queue {
    One(Arc<rustango::jobs::DatabaseJobQueue>),
    #[cfg(feature = "tenancy")]
    Tenant(Arc<rustango::jobs::TenantQueue>),
}

impl Queue {
    fn of(page: &Page) -> Option<Self> {
        let known = &page.parts.extensions;
        #[cfg(feature = "tenancy")]
        if page.ctx.is_tenant_admin() {
            let queue = known.get::<rustango::jobs::TenantJobs>()?.on(&page.ctx);
            queue.tenant()?;
            return Some(Self::Tenant(Arc::new(queue)));
        }
        let queue = known.get::<Arc<rustango::jobs::DatabaseJobQueue>>()?;
        Some(Self::One(Arc::clone(queue)))
    }

    async fn push(&self, job: &ImportRows) -> Result<(), String> {
        let pushed = match self {
            Self::One(queue) => queue.enqueue(job, Dispatch::now()).await,
            #[cfg(feature = "tenancy")]
            Self::Tenant(queue) => queue.enqueue(job, Dispatch::now()).await,
        };
        pushed.map(drop).map_err(|e| e.to_string())
    }
}

/// Why a job was not queued.
enum Stuck {
    Database(DynModelError),
    Queue(String),
}

impl From<rustango::sql::ExecError> for Stuck {
    fn from(e: rustango::sql::ExecError) -> Self {
        Self::Database(e.into())
    }
}

/// `n` bytes for people.
fn size_text(n: usize) -> String {
    match n {
        n if n >= 1 << 20 => format!("{} MB", n >> 20),
        n if n >= 1 << 10 => format!("{} KB", n >> 10),
        n => format!("{n} bytes"),
    }
}

/// What the first line has most of.
fn split_of(file: &[u8]) -> &'static str {
    let line = file.split(|b| *b == b'\n').next().unwrap_or_default();
    let count = |byte: u8| line.iter().filter(|b| **b == byte).count();
    let most = SPLITS.iter().rev().max_by_key(|(.., byte)| count(*byte));
    most.map_or("comma", |(name, ..)| name)
}

impl Rows {
    /// The import of a page `import…`; its user holds `{table}.view`.
    pub(super) async fn import(mut self, name: &str, req: Request<Body>) -> Answer {
        if !self.page.ctx.holds(&self.row.name, "add") {
            let why = "You may not add rows to this table.";
            return Err(alert(&self.page.ctx, StatusCode::FORBIDDEN, why));
        }
        if app_judges_rows(&self.row.name) {
            return Err(alert(&self.page.ctx, StatusCode::FORBIDDEN, JUDGED));
        }
        let post = req.method() == Method::POST;
        let Some(id) = name.strip_prefix('/') else {
            return match post {
                true => self.upload(req).await,
                false => self.upload_form(None).await,
            };
        };
        let found = match id.parse() {
            Ok(id) => find(id, self.page.pool()).await,
            Err(_) => Ok(None),
        };
        let found = found.map_err(|e| self.page.refused(&e))?;
        let mine = |u: &DynUpload| u.table_id == id_of(&self.row) && self.is_mine(u);
        let Some(upload) = found.filter(mine) else {
            return Err(self
                .page
                .gone("There is no such import. It may be too old."));
        };
        if !post {
            let again = self.page.query("change") == "1" && self.may_choose(&upload).await?;
            if upload.state == State::Draft || again {
                return self.choose(&upload, None, None).await;
            }
            return self.status(&upload).await;
        }
        self.page.read_form(req).await?;
        self.act(upload).await
    }

    /// Who uploaded a file may see it, and a superuser.
    fn is_mine(&self, upload: &DynUpload) -> bool {
        let who = self.page.who.as_ref();
        let person = json!(Person::of(&self.page.parts));
        who.is_none_or(|w| w.is_superuser) || upload.person == person
    }

    fn url_of(&self, upload: &DynUpload) -> String {
        self.url(&format!("import/{}", uploads::id_of(upload)))
    }

    /// What the app must do first, if this admin cannot import yet.
    fn missing(&self) -> Option<&'static str> {
        if self.page.console.files.is_none() {
            return Some(
                "The app has no place for the files yet: call `Console::storage` at start.",
            );
        }
        if Queue::of(&self.page).is_none() {
            return Some(
                "The app has no workers for this yet: give `Console::jobs` its job queue, and the \
                 admin the queue as an `Extension`.",
            );
        }
        None
    }

    async fn upload_form(self, wrong: Option<Wrong>) -> Answer {
        let recent = DynUpload::objects()
            .where_(DynUpload::table_id.eq(id_of(&self.row)))
            .where_(DynUpload::who.eq(name_of(self.page.who.as_ref())))
            .order_by(&[("id", true)])
            .limit(10)
            .fetch(self.page.pool())
            .await
            .map_err(|e| self.page.refused(&e.into()))?;
        let recent: Vec<Value> = recent
            .iter()
            .map(|u| {
                json!({
                    "name": u.name, "url": self.url_of(u), "state": state_text(u.state),
                    "at": u.created_at.get().map(|t| t.format("%Y-%m-%d %H:%M").to_string()),
                })
            })
            .collect();
        let (status, error) = wrong.map_or((StatusCode::OK, None), |(s, e)| (s, Some(e)));
        let values = json!({
            "to": self.url("import"), "error": error, "missing": self.missing(),
            "limit": size_text(self.page.console.max_upload), "recent": recent,
        });
        self.draw("import.html", "Import", values, status)
    }

    async fn upload(self, mut req: Request<Body>) -> Answer {
        let console = self.page.console;
        let Some(files) = console.files.as_ref().filter(|_| self.missing().is_none()) else {
            return self.upload_form(None).await;
        };
        console.forget_old(self.page.pool()).await;
        let limit = console.max_upload;
        DefaultBodyLimit::max(limit.saturating_add(AROUND)).apply(&mut req);
        let config = UploadConfig::new(FOLDER)
            .max_bytes(limit)
            .max_files(1)
            .allowed_extensions(&["csv", "tsv", "txt"]);
        let saved = match Multipart::from_request(req, &()).await {
            Ok(form) => save_uploads(form, &config, files).await,
            Err(e) => Err(UploadError::Parse(e.to_string())),
        };
        let file = match saved.map(|mut all| all.pop()) {
            Ok(Some(file)) => file,
            Ok(None) => {
                return self
                    .upload_form(Some(unfit("Choose a file.".to_owned())))
                    .await
            }
            Err(e) => {
                let wrong = upload_wrong(&e, limit);
                return self.upload_form(Some(wrong)).await;
            }
        };
        let mut upload = DynUpload {
            id: Auto::default(),
            table_id: id_of(&self.row),
            file: file.key.clone(),
            name: file.original_filename.chars().take(200).collect(),
            size: i64::try_from(file.size_bytes).unwrap_or(i64::MAX),
            done: 0,
            who: name_of(self.page.who.as_ref()),
            person: json!(Person::of(&self.page.parts)),
            choices: json!({}),
            state: State::Draft,
            why: String::new(),
            report: json!(CsvReport::default()),
            created_at: Auto::default(),
            updated_at: Auto::default(),
        };
        if let Err(e) = upload.insert(self.page.pool()).await {
            if let Err(e) = files.delete(&file.key).await {
                tracing::warn!(target: "rustango::dynmodels", error = %e, "an upload is left over");
            }
            return Err(self.page.refused(&e.into()));
        }
        Ok(Redirect::to(&self.url_of(&upload)).into_response())
    }

    /// The columns a file may go to. A link to a table this user may not open
    /// is not one: the answer would tell which rows are there.
    fn fields(&self) -> Vec<&'static FieldSchema> {
        let closed = |f: &FieldSchema| match f.relation {
            Some(Relation::Fk { to, .. } | Relation::O2O { to, .. }) => {
                !self.page.ctx.holds(to, "view")
            }
            Some(_) => true,
            None => false,
        };
        let all = self.model.columns();
        all.filter(|f| DynModel::writable(f) && !closed(f))
            .collect()
    }

    /// The keys to update by, as the form sends them. None for who may not
    /// change every row.
    async fn keys(&self) -> Result<Vec<String>, Response> {
        if !self.page.ctx.holds(&self.row.name, "change") {
            return Ok(Vec::new());
        }
        // Without the query, the rows this user may see at all.
        let mut parts = self.page.parts.clone();
        parts.uri = parts.uri.path().parse().unwrap_or_default();
        let rows = admin_rows(&self.page.ctx, self.model.schema(), &parts).await?;
        if rows.unsure || !matches!(&rows.only, WhereExpr::And(all) if all.is_empty()) {
            return Ok(Vec::new());
        }
        let fields = self.fields();
        let open = |c: &String| fields.iter().any(|f| f.column == c);
        let all = self.model.unique_columns().iter();
        let all = all.filter(|by| by.iter().all(open));
        let usable = |by: &&Vec<String>| {
            let by: Vec<&str> = by.iter().map(String::as_str).collect();
            self.model.upsert_key(&by).is_ok()
        };
        Ok(all.filter(usable).map(|by| by.join(",")).collect())
    }

    /// The first choice: each header goes to the column of its name.
    async fn guess(&self, upload: &DynUpload, file: &Arc<Vec<u8>>) -> Result<Choices, String> {
        let split = split_of(file);
        let how = CsvImport::new()
            .delimiter(delimiter(split))
            .max_bytes(upload.size.unsigned_abs());
        let look = self.preview(how, file, 0).await?;
        let fields = self.fields();
        let open = |c: &String| fields.iter().any(|f| f.column == c);
        let columns = look.columns.into_iter();
        Ok(Choices {
            split: split.to_owned(),
            columns: columns.map(|c| (c.header, c.column.filter(open))).collect(),
            ..Choices::default()
        })
    }

    /// Whether the columns may still be chosen: nothing is saved yet.
    async fn may_choose(&self, upload: &DynUpload) -> Result<bool, Response> {
        if upload.state == State::Draft {
            return Ok(true);
        }
        if upload.state != State::Failed || upload.file.is_empty() {
            return Ok(false);
        }
        let so_far = Choices::of(upload).so_far(upload, self.page.pool()).await;
        Ok(so_far.map_err(|e| self.page.refused(&e))?.saved == 0)
    }

    /// The page where the columns are chosen, with a look at the rows.
    async fn choose(
        self,
        upload: &DynUpload,
        picked: Option<Choices>,
        wrong: Option<Wrong>,
    ) -> Answer {
        let file = self.page.console.file(upload).await;
        let file = Arc::new(file.map_err(|stop| self.no_file(stop))?);
        let stored = Some(Choices::of(upload)).filter(|c| !c.columns.is_empty());
        // With a column that is gone, or another table, they are chosen anew.
        let stored = match stored {
            Some(c) => c.renamed(&self.row, self.page.pool()).await.ok(),
            None => None,
        };
        let (choices, look) = match picked.or(stored) {
            Some(choices) => {
                let look = self.look(upload, &choices, &file).await;
                (choices, look)
            }
            None => match self.guess(upload, &file).await {
                Ok(choices) => {
                    let look = self.look(upload, &choices, &file).await;
                    (choices, look)
                }
                Err(why) => (Choices::default(), Err(why)),
            },
        };
        let (look, unread) = match look {
            Ok(look) => (Some(look), None),
            Err(why) => (None, Some(why)),
        };
        let (status, error) = wrong.map_or((StatusCode::OK, None), |(s, e)| (s, Some(e)));
        let example = |i: usize| {
            let rows = look.iter().flat_map(|l| &l.rows).take(SHOWN);
            let cells = rows.filter_map(|r| r.cells.get(i));
            let cells = cells.filter(|c| !c.trim().is_empty()).take(3);
            cells
                .map(|c| c.chars().take(40).collect())
                .collect::<Vec<String>>()
        };
        let columns = choices.columns.iter().enumerate();
        let columns: Vec<Value> = columns
            .map(|(i, (header, to))| {
                json!({ "n": i, "header": header, "to": to, "example": example(i) })
            })
            .collect();
        let fields: Vec<Value> = self
            .fields()
            .iter()
            .map(|f| json!({ "name": f.column, "needed": !f.nullable && f.default.is_none() }))
            .collect();
        let rows = look.as_ref().map_or(0, |l| l.rows.len());
        let problems = look.iter().flat_map(|l| &l.problems);
        let wrong_rows = problems.clone().filter(|p| p.line > 1).count();
        let values = json!({
            "error": error.or(unread), "to": self.url_of(upload), "file": upload.name,
            "size": size_text(usize::try_from(upload.size).unwrap_or_default()),
            "splits": splits(), "split": choices.split, "columns": columns, "fields": fields,
            "keys": self.keys().await?, "by": choices.by.join(","),
            "keep_good": choices.keep_good, "looked": look.is_some(), "checked": rows,
            "all": rows < CHECKED, "wrong_rows": wrong_rows,
            "problems": problems.take(TOLD).collect::<Vec<_>>(),
        });
        self.draw("import_columns.html", "Import", values, status)
    }

    async fn look(
        &self,
        upload: &DynUpload,
        choices: &Choices,
        file: &Arc<Vec<u8>>,
    ) -> Result<CsvPreview, String> {
        self.preview(choices.import(upload), file, CHECKED).await
    }

    /// Reading a file is long work, so no other request waits for it.
    async fn preview(
        &self,
        how: CsvImport,
        file: &Arc<Vec<u8>>,
        rows: usize,
    ) -> Result<CsvPreview, String> {
        let (model, file) = (self.model.clone(), Arc::clone(file));
        let look = move || how.preview(&model, file.as_slice(), rows);
        let look = tokio::task::spawn_blocking(look).await;
        let look = look.map_err(|e| {
            tracing::error!(target: "rustango::dynmodels", error = %e, "a look at an upload");
            "The file could not be read.".to_owned()
        })?;
        look.map_err(|e| csv_text(&e))
    }

    /// Why the import cannot go on with the table as it is now.
    fn stopped(&self, stop: Stop) -> Response {
        match stop {
            Stop::Never(why) => alert(&self.page.ctx, StatusCode::CONFLICT, &why),
            stop => self.no_file(stop),
        }
    }

    fn no_file(&self, stop: Stop) -> Response {
        let why = match stop {
            Stop::Never(why) => why,
            Stop::Later(e) => {
                tracing::error!(target: "rustango::dynmodels", error = %e, "an upload");
                "The file cannot be read now. Try again in a minute.".to_owned()
            }
            Stop::Rows(_) => "The file has wrong rows.".to_owned(),
        };
        alert(&self.page.ctx, StatusCode::SERVICE_UNAVAILABLE, &why)
    }

    /// The choices that were posted. The headers come from the stored file,
    /// never from the form.
    async fn posted(&self, upload: &DynUpload) -> Result<Result<Choices, Wrong>, Response> {
        let file = self.page.console.file(upload).await;
        let file = Arc::new(file.map_err(|stop| self.no_file(stop))?);
        let old = Choices::of(upload);
        let seen = last_change(self.page.pool()).await;
        let seen = seen.map_err(|e| self.page.refused(&e))?;
        // The columns below are those of `self.row`.
        let now = self.page.tables.get(&self.row.name).await;
        if now.map_err(|e| self.page.refused(&e))?.version != self.row.version {
            let table = self.row.name.clone();
            return Ok(Err(self.page.explain(&DynModelError::Stale { table })));
        }
        let split = self.page.posted("split");
        let how = CsvImport::new()
            .delimiter(delimiter(split))
            .max_bytes(upload.size.unsigned_abs());
        let look = match self.preview(how, &file, 0).await {
            Ok(look) => look,
            Err(why) => return Ok(Err(unfit(why))),
        };
        let fields = self.fields();
        // Another split makes other columns, so the lists do not fit them.
        let typed = self.page.posted("was_split") == split;
        let columns = look.columns.into_iter().enumerate().map(|(i, c)| {
            let to = match typed {
                true => Some(self.page.posted(&format!("c{i}")).to_owned()),
                false => c.column,
            };
            let to = to.filter(|to| fields.iter().any(|f| f.column == to));
            (c.header, to)
        });
        let by = self.page.posted("by");
        if !by.is_empty() && !self.keys().await?.iter().any(|k| k == by) {
            let why = "You cannot update rows by these columns.".to_owned();
            return Ok(Err((StatusCode::FORBIDDEN, why)));
        }
        Ok(Ok(Choices {
            split: split.to_owned(),
            columns: columns.collect(),
            by: by
                .split(',')
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
                .collect(),
            keep_good: self.page.posted("rows") == "good",
            round: old.round + 1,
            seen,
        }))
    }

    async fn act(self, mut upload: DynUpload) -> Answer {
        let was = upload.state;
        match self.page.posted("act") {
            "drop" if !matches!(was, State::Waiting | State::Running) || is_silent(&upload) => {
                let gone = self.page.console.forget(upload, self.page.pool()).await;
                gone.map_err(|e| {
                    tracing::error!(target: "rustango::dynmodels", error = %e, "an upload");
                    let why = "The file could not be removed. Try again in a minute.";
                    alert(&self.page.ctx, StatusCode::SERVICE_UNAVAILABLE, why)
                })?;
                Ok(Redirect::to(&self.url("import")).into_response())
            }
            act @ ("look" | "run") if self.may_choose(&upload).await? => {
                let choices = match self.posted(&upload).await? {
                    Ok(choices) => choices,
                    Err(wrong) => return self.choose(&upload, None, Some(wrong)).await,
                };
                if act == "look" {
                    return self.choose(&upload, Some(choices), None).await;
                }
                let twice = {
                    let mut all: Vec<_> = choices
                        .columns
                        .iter()
                        .filter_map(|(_, to)| to.as_ref())
                        .collect();
                    let n = all.len();
                    all.sort();
                    all.dedup();
                    (n == 0)
                        .then_some("Choose a column for at least one part of the file.")
                        .or((all.len() < n)
                            .then_some("Two parts of the file go to the same column."))
                };
                if let Some(why) = twice {
                    let wrong = unfit(why.to_owned());
                    return self.choose(&upload, Some(choices), Some(wrong)).await;
                }
                upload.choices = choices.json();
                self.start(upload, was).await
            }
            act @ ("again" | "good") if was == State::Failed || is_silent(&upload) => {
                let stored = Choices::of(&upload);
                let choices = stored.renamed(&self.row, self.page.pool()).await;
                let mut choices = choices.map_err(|stop| self.stopped(stop))?;
                let fields = self.fields();
                let mut chosen = choices.columns.iter().filter_map(|(_, to)| to.as_ref());
                if let Some(c) = chosen.find(|to| !fields.iter().any(|f| f.column == *to)) {
                    let why = format!("You may not fill the column `{c}` any more.");
                    return Err(alert(&self.page.ctx, StatusCode::FORBIDDEN, &why));
                }
                if !choices.by.is_empty() && !self.keys().await?.contains(&choices.by.join(",")) {
                    let why = "You may not change the rows of this table any more.";
                    return Err(alert(&self.page.ctx, StatusCode::FORBIDDEN, why));
                }
                choices = stored;
                choices.keep_good |= act == "good";
                upload.choices = choices.json();
                self.start(upload, was).await
            }
            // It went on meanwhile: the page says how far it is.
            _ => Ok(Redirect::to(&self.url_of(&upload)).into_response()),
        }
    }

    /// Queue the job, together with the note that it is queued.
    async fn start(self, mut upload: DynUpload, was: State) -> Answer {
        let Some(queue) = Queue::of(&self.page) else {
            let why = self.missing().unwrap_or("The app has no workers.");
            return Err(alert(&self.page.ctx, StatusCode::SERVICE_UNAVAILABLE, why));
        };
        upload.state = State::Waiting;
        upload.why = String::new();
        upload.done = 0;
        let to = self.url_of(&upload);
        let pool = self.page.pool().clone();
        let queued = atomic(self.page.pool(), move |_tx| {
            Box::pin(async move {
                // Another click was faster: one job is enough.
                if turn(&upload, was, &pool).await.map_err(Stuck::Database)? {
                    let job = ImportRows {
                        upload: uploads::id_of(&upload),
                    };
                    queue.push(&job).await.map_err(Stuck::Queue)?;
                }
                Ok::<_, Stuck>(())
            })
        });
        queued.await.map_err(|e| match e {
            Stuck::Database(e) => self.page.refused(&e),
            Stuck::Queue(e) => {
                tracing::error!(target: "rustango::dynmodels", error = %e, "an import");
                let why =
                    "The import could not be queued. Is `Console::jobs` called for the queue \
                           of this app? The log has the reason.";
                alert(&self.page.ctx, StatusCode::SERVICE_UNAVAILABLE, why)
            }
        })?;
        Ok(Redirect::to(&to).into_response())
    }

    /// How far it is, or what came of it.
    async fn status(self, upload: &DynUpload) -> Answer {
        let runs = matches!(upload.state, State::Waiting | State::Running);
        let report: CsvReport = serde_json::from_value(upload.report.clone()).unwrap_or_default();
        let choices = Choices::of(upload);
        let may_choose = self.may_choose(upload).await?;
        let silent = is_silent(upload);
        let left = report.problems.len() as u64;
        let values = json!({
            "to": self.url_of(upload), "new": self.url("import"), "file": upload.name,
            "state": upload.state, "runs": runs, "silent": silent,
            "percent": (upload.done * 100).checked_div(upload.size).unwrap_or(0).clamp(0, 100),
            "why": upload.why, "saved": report.saved, "refused": report.refused,
            "rows": report.rows, "problems": report.problems, "by": choices.by.join(", "),
            "more": report.refused.saturating_sub(left), "may_choose": may_choose,
            "may_keep": may_choose && !choices.keep_good && report.saved > 0 && report.refused > 0,
        });
        let mut page = self.draw("import_status.html", "Import", values, StatusCode::OK)?;
        if runs && !silent {
            let soon = axum::http::HeaderValue::from_static("3");
            page.headers_mut().insert(header::REFRESH, soon);
        }
        Ok(page)
    }
}

fn is_silent(upload: &DynUpload) -> bool {
    let last = upload.updated_at.get();
    let runs = matches!(upload.state, State::Waiting | State::Running);
    runs && last.is_some_and(|t| *t < chrono::Utc::now() - SILENT)
}

fn state_text(state: State) -> &'static str {
    match state {
        State::Draft => "Columns not chosen yet",
        State::Waiting => "Waiting",
        State::Running => "Running",
        State::Done => "Done",
        State::Failed => "Stopped",
    }
}

fn upload_wrong(e: &UploadError, limit: usize) -> Wrong {
    match e {
        UploadError::TooLarge { .. } | UploadError::BodyTooLarge(_) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "The file is larger than {}. Split it into parts.",
                size_text(limit)
            ),
        ),
        UploadError::BadExtension(_) | UploadError::MissingFilename => {
            unfit("Choose a CSV file: its name ends with .csv, .tsv or .txt.".to_owned())
        }
        UploadError::Storage(e) => {
            tracing::error!(target: "rustango::dynmodels", error = %e, "an upload");
            let why = "The file could not be stored. Try again in a minute.";
            (StatusCode::SERVICE_UNAVAILABLE, why.to_owned())
        }
        _ => unfit("The file could not be read. Choose it again.".to_owned()),
    }
}
