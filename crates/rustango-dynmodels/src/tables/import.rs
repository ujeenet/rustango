//! Rows from a CSV file: a look before, then insert or update in batches.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::Read;
use std::pin::Pin;

use rustango::core::{Column as _, FieldSchema};
use rustango::orm::audit::{self, PendingEntry};
use rustango::sql::{atomic, atomic_retry, FetcherPool as _, Pool, UpdaterPool as _};
use rustango::Auto;
use serde_json::{Map, Value};

use super::models::DynImport;
use super::sheet::{column_names, Guess, Line, Sheet};
use super::since::{last_change, Since};
use crate::bulk::{retry, Batch, Many};
use crate::{DynColumn, DynIdent, DynModel, DynModelError, DynType, MAX_COLUMNS};

/// Lines a guess of the types reads.
const SAMPLE: usize = 1000;
/// Wrong lines a report tells of; it counts the others.
const TOLD: usize = 100;
/// Lines in one transaction, and their bytes.
const BATCH: usize = 500;
const BATCH_BYTES: u64 = 8 << 20;

/// How to read a CSV file into a runtime table. The first line holds the names
/// of the columns.
#[derive(Debug, Clone)]
pub struct CsvImport {
    delimiter: u8,
    /// The column of a header; `None` leaves it out.
    named: BTreeMap<String, Option<String>>,
    by: Vec<String>,
    keep_good: bool,
    resume_as: Option<String>,
    max_bytes: u64,
    max_line: u64,
}

impl Default for CsvImport {
    fn default() -> Self {
        Self::new()
    }
}

/// One thing that is wrong, and where. The first line of a file is line 1.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct CsvProblem {
    pub line: u64,
    /// The header of the cell, when it is one cell.
    pub column: Option<String>,
    pub why: String,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct CsvReport {
    /// Rows read.
    pub rows: u64,
    /// Rows inserted or updated.
    pub saved: u64,
    /// Rows left out.
    pub refused: u64,
    /// The first 100 of them.
    pub problems: Vec<CsvProblem>,
}

impl CsvReport {
    /// The first problem, to end a sentence with.
    pub(crate) fn first(&self) -> String {
        let first = self.problems.first();
        first
            .map(|p| format!("; line {}: {}", p.line, p.why))
            .unwrap_or_default()
    }
}

/// One column of a file.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[non_exhaustive]
pub struct CsvColumn {
    pub header: String,
    /// The column of the table; `None` when it is left out or not known.
    pub column: Option<String>,
    /// The type its cells look like.
    pub looks_like: DynType,
}

/// One line of a file, a text for each column.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct CsvRow {
    pub line: u64,
    pub cells: Vec<String>,
}

/// The first rows of a file, and what is wrong with them.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[non_exhaustive]
pub struct CsvPreview {
    pub columns: Vec<CsvColumn>,
    pub rows: Vec<CsvRow>,
    pub problems: Vec<CsvProblem>,
}

fn problem(line: u64, column: Option<&str>, why: impl ToString) -> CsvProblem {
    CsvProblem {
        line,
        column: column.map(str::to_owned),
        // It may quote the cell, and a cell may be very long.
        why: why.to_string().chars().take(300).collect(),
    }
}

/// The table's column for each column of a file.
type Fields = Vec<Option<&'static FieldSchema>>;

impl CsvImport {
    /// Commas between the cells, at most 100 MB, and 1 MB in a line. One wrong
    /// row stops all of it.
    #[must_use]
    pub fn new() -> Self {
        Self {
            delimiter: b',',
            named: BTreeMap::new(),
            by: Vec::new(),
            keep_good: false,
            resume_as: None,
            max_bytes: 100 << 20,
            max_line: 1 << 20,
        }
    }

    /// What is between two cells, such as `b';'` or `b'\t'`.
    #[must_use]
    pub fn delimiter(mut self, delimiter: u8) -> Self {
        self.delimiter = delimiter;
        self
    }

    /// Put the cells under `header` into `column`. Without it, `Full name`
    /// goes to `full_name`.
    #[must_use]
    pub fn column(mut self, header: &str, column: &str) -> Self {
        let column = Some(column.to_owned());
        self.named.insert(header.trim().to_owned(), column);
        self
    }

    /// Leave the cells under `header` out.
    #[must_use]
    pub fn skip(mut self, header: &str) -> Self {
        self.named.insert(header.trim().to_owned(), None);
        self
    }

    /// Update the row that has the same value in these columns, and insert only
    /// a new one: see [`DynModel::upsert_many`].
    #[must_use]
    pub fn update_by(mut self, columns: &[&str]) -> Self {
        self.by = columns.iter().map(|&c| c.to_owned()).collect();
        self
    }

    /// Save the good rows and report the wrong ones. Without it all rows are
    /// saved, or none.
    #[must_use]
    pub fn keep_good_rows(mut self) -> Self {
        self.keep_good = true;
        self
    }

    /// Remember under this name, one for each file, how far the import is. The
    /// same call after a crash goes on from there, and after the end it only
    /// gives the report again. The table and its columns may be renamed meanwhile.
    #[must_use]
    pub fn resume_as(mut self, name: impl Into<String>) -> Self {
        self.resume_as = Some(name.into());
        self
    }

    /// Refuse a larger file.
    #[must_use]
    pub fn max_bytes(mut self, n: u64) -> Self {
        self.max_bytes = n;
        self
    }

    /// Refuse a file with a longer line.
    #[must_use]
    pub fn max_line(mut self, n: u64) -> Self {
        self.max_line = n;
        self
    }

    /// `columns` are those of the table the file is for; it may have more, to
    /// leave out.
    fn open<R: Read>(&self, file: R, columns: usize) -> Result<Sheet<R>, DynModelError> {
        let most = columns.max(MAX_COLUMNS) + MAX_COLUMNS;
        Sheet::open(file, self.delimiter, self.max_line, self.max_bytes, most)
    }

    /// Columns for a new table that takes this file: their names from the
    /// header, their types from the first 1000 rows. All may be empty.
    ///
    /// # Errors
    /// [`DynModelError::Csv`]: the file cannot be read.
    pub fn columns<R: Read>(&self, file: R) -> Result<Vec<DynColumn>, DynModelError> {
        let mut sheet = self.open(file, 0)?;
        let mut rows = Vec::new();
        while rows.len() < SAMPLE {
            let Some(line) = sheet.next()? else { break };
            rows.extend(line.cells);
        }
        let guesses = guesses(&sheet.headers, &rows);
        let mut out = Vec::new();
        for ((header, name), guess) in sheet
            .headers
            .iter()
            .zip(column_names(&sheet.headers))
            .zip(guesses)
        {
            let name = match self.named.get(header) {
                Some(None) => continue,
                Some(Some(column)) => column.clone(),
                None => name,
            };
            out.push(guess.column(DynIdent::column(name)?));
        }
        Ok(out)
    }

    /// The column of `model` for each header, and the headers without one.
    fn fields(&self, model: &DynModel, headers: &[String]) -> (Fields, Vec<CsvProblem>) {
        let mut wrong = Vec::new();
        for header in self.named.keys().filter(|h| !headers.contains(h)) {
            wrong.push(problem(1, Some(header), "the file has no such column"));
        }
        let mut fields: Fields = Vec::with_capacity(headers.len());
        for (header, name) in headers.iter().zip(column_names(headers)) {
            let name = match self.named.get(header) {
                Some(None) => {
                    fields.push(None);
                    continue;
                }
                Some(Some(column)) => column.clone(),
                None => name,
            };
            let mut all = model.columns();
            let field = all.find(|f| f.column.eq_ignore_ascii_case(&name));
            let taken = |f: &FieldSchema| fields.iter().flatten().any(|o| o.column == f.column);
            let why = match field {
                None => Some(format!("the table has no column `{name}`")),
                Some(f) if !DynModel::writable(f) => Some(format!("`{name}` cannot be written")),
                Some(f) if taken(f) => Some(format!("`{name}` is there twice")),
                Some(_) => None,
            };
            match why {
                None => fields.push(field),
                Some(why) => {
                    wrong.push(problem(
                        1,
                        Some(header),
                        format!("{why}: name another column, or skip it"),
                    ));
                    fields.push(None);
                }
            }
        }
        for key in &self.by {
            if !fields.iter().flatten().any(|f| f.column == *key) {
                let why = format!("the file has no column for the key `{key}`");
                wrong.push(problem(1, None, why));
            }
        }
        (fields, wrong)
    }

    /// Read the first `rows` rows and check them. Nothing is written, and the
    /// database is not asked, so a double value shows only in [`Self::run`].
    ///
    /// # Errors
    /// [`DynModelError::Csv`]: the file cannot be read.
    pub fn preview<R: Read>(
        &self,
        model: &DynModel,
        file: R,
        rows: usize,
    ) -> Result<CsvPreview, DynModelError> {
        let mut sheet = self.open(file, model.columns().count())?;
        let (fields, mut problems) = self.fields(model, &sheet.headers);
        let mut shown = Vec::new();
        for _ in 0..rows {
            let Some(line) = sheet.next()? else { break };
            let cells = line.cells.clone().unwrap_or_default();
            shown.push(CsvRow {
                line: line.line,
                cells,
            });
            let row = read_row(model, &sheet.headers, &fields, line);
            problems.extend(row.err());
        }
        let cells: Vec<_> = shown.iter().map(|r| r.cells.clone()).collect();
        let columns = sheet
            .headers
            .iter()
            .zip(&fields)
            .zip(guesses(&sheet.headers, &cells));
        let columns = columns.map(|((header, field), guess)| CsvColumn {
            header: header.clone(),
            column: field.map(|f| f.column.to_owned()),
            looks_like: guess.column(sample_name()).ty,
        });
        Ok(CsvPreview {
            columns: columns.collect(),
            rows: shown,
            problems,
        })
    }

    /// Read the whole file into the table of `model`. It needs no request, so
    /// it also runs in a job, and only a right to write rows.
    ///
    /// # Errors
    /// [`DynModelError::NotImported`] with the wrong rows, when not all are
    /// good and [`Self::keep_good_rows`] is not set: nothing was saved.
    /// [`DynModelError::Csv`] when the file cannot be read, a header has no
    /// column, or it is not the file of [`Self::resume_as`];
    /// [`DynModelError::Busy`] when another import of that name runs;
    /// else as [`DynModel::upsert_many`].
    pub async fn run<R: Read + Send + 'static>(
        &self,
        model: &DynModel,
        file: R,
        pool: &Pool,
    ) -> Result<CsvReport, DynModelError> {
        self.run_logged(model, file, None, pool).await
    }

    /// [`Self::run`], with one audit entry for the whole file, saved with its
    /// last step.
    pub(crate) async fn run_logged<R: Read + Send + 'static>(
        &self,
        model: &DynModel,
        file: R,
        log: Option<LogImport>,
        pool: &Pool,
    ) -> Result<CsvReport, DynModelError> {
        model.on(pool)?;
        let by: Vec<_> = self.by.iter().map(String::as_str).collect();
        let how = match by.is_empty() {
            true => Many::Insert,
            false => Many::Upsert(model.upsert_key(&by)?),
        };
        let sheet = self.open(file, model.columns().count())?;
        let (fields, wrong) = self.fields(model, &sheet.headers);
        if let Some(first) = wrong.into_iter().next() {
            let header = first.column.map(|h| format!("`{h}`: ")).unwrap_or_default();
            return Err(DynModelError::Csv {
                line: 1,
                why: format!("{header}{}", first.why),
            });
        }
        let run = Run {
            model: model.clone(),
            pool: pool.clone(),
            how,
            fields,
            name: self.resume_as.clone(),
            log,
        };
        if self.keep_good {
            return run.all(sheet).await;
        }
        atomic(pool, move |_tx| {
            Box::pin(async move {
                let report = run.all(sheet).await?;
                match report.refused {
                    0 => Ok(report),
                    _ => Err(DynModelError::NotImported(Box::new(report))),
                }
            })
        })
        .await
    }
}

fn sample_name() -> DynIdent {
    DynIdent::column("sample").expect("a name")
}

fn guesses(headers: &[String], rows: &[Vec<String>]) -> Vec<Guess> {
    let mut out: Vec<_> = headers.iter().map(|_| Guess::new(&sample_name())).collect();
    for row in rows {
        out.iter_mut().zip(row).for_each(|(g, cell)| g.see(cell));
    }
    out
}

/// `line` as a row of `model`, or the first thing that is wrong with it.
fn read_row(
    model: &DynModel,
    headers: &[String],
    fields: &Fields,
    line: Line,
) -> Result<Map<String, Value>, CsvProblem> {
    let at = line.line;
    let cells = line.cells.map_err(|why| problem(at, None, why))?;
    if cells.len() != headers.len() {
        let why = format!("it has {} cells, not {}", cells.len(), headers.len());
        return Err(problem(at, None, why));
    }
    let mut row = Map::new();
    for ((cell, field), header) in cells.iter().zip(fields).zip(headers) {
        let Some(f) = field else { continue };
        let text = match f.ty {
            rustango::core::FieldType::String => cell.as_str(),
            _ => cell.trim(),
        };
        // The database fills it, as when the column is not there.
        if text.is_empty() && !f.nullable && f.default.is_some() {
            continue;
        }
        let value = match text {
            "" if !f.nullable => Err("a value is needed".to_owned()),
            _ => model
                .value_from_text(f.name, text)
                .map_err(|e| unfit(f, text).unwrap_or_else(|| e.to_string())),
        };
        let value = value.map_err(|why| problem(at, Some(header), why))?;
        row.insert(f.name.to_owned(), value);
    }
    let checked = model.batches(&Many::Insert, [(1, &row)]);
    checked.map_err(|e| match e {
        DynModelError::Row { why, .. } => problem(at, None, why),
        other => problem(at, None, other),
    })?;
    Ok(row)
}

/// What is wrong with the text of a cell, for people.
fn unfit(field: &FieldSchema, text: &str) -> Option<String> {
    let words = rustango::__dynmodels::unfit_value(field, text)?;
    let words = words.trim_end_matches('.');
    Some(match words.strip_prefix(": ") {
        Some(says) => says.to_owned(),
        None => format!("it{words}"),
    })
}

/// A short number for what was read so far (FNV-1a): not a secret, only a
/// sign that the file is the same.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Mark(u64);

impl Mark {
    fn new(text: &str) -> Self {
        let mut mark = Self(0xcbf2_9ce4_8422_2325);
        mark.add(text);
        mark
    }

    fn add(&mut self, text: &str) {
        for b in text.bytes().chain([0xff]) {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn line(&mut self, line: &Line) {
        self.add("line");
        match &line.cells {
            Ok(cells) => cells.iter().for_each(|c| self.add(c)),
            Err(why) => self.add(why),
        }
    }

    fn stored(self) -> i64 {
        self.0.cast_signed()
    }
}

/// One row of the file, and the mark after it.
#[derive(Clone)]
struct Item {
    line: u64,
    mark: Mark,
    row: Result<Map<String, Value>, CsvProblem>,
}

/// How far an import is; stored in the transaction that saves the rows.
#[derive(Clone)]
struct Progress {
    report: CsvReport,
    mark: Mark,
    id: Option<Auto<i64>>,
    finished: bool,
}

impl Progress {
    fn after(&self, items: &[Item]) -> Self {
        let mut next = self.clone();
        for item in items {
            next.mark = item.mark;
            next.report.rows += 1;
            match &item.row {
                Ok(_) => next.report.saved += 1,
                Err(why) => {
                    next.report.refused += 1;
                    if next.report.problems.len() < TOLD {
                        next.report.problems.push(why.clone());
                    }
                }
            }
        }
        next
    }
}

/// The audit entry of an import that ended.
pub(crate) type LogImport = Box<dyn Fn(&CsvReport) -> PendingEntry + Send + Sync>;

struct Run {
    log: Option<LogImport>,
    model: DynModel,
    pool: Pool,
    how: Many,
    fields: Fields,
    name: Option<String>,
}

impl Run {
    /// What the name of an import stands for, with every row after it: the
    /// table and the columns, as they were called at `since`.
    fn mark(&self, headers: &[String], since: &Since) -> Mark {
        let mut mark = Mark::new(&since.table);
        let then = |c: &str| since.then(c).unwrap_or_else(|| format!("new {c}"));
        for (header, field) in headers.iter().zip(&self.fields) {
            mark.add(header);
            mark.add(&field.map_or_else(String::new, |f| then(f.column)));
        }
        self.how.by().iter().for_each(|c| mark.add(&then(c)));
        mark
    }

    /// Where the import of this name is, or a new one, and the mark it began with.
    async fn begin(&self, headers: &[String]) -> Result<(Mark, Progress), DynModelError> {
        let table = self.model.table();
        let mark = self.mark(headers, &Since::now_is(table));
        let mut at = Progress {
            report: CsvReport::default(),
            mark,
            id: None,
            finished: false,
        };
        let Some(name) = &self.name else {
            return Ok((mark, at));
        };
        let rows = DynImport::objects().where_(DynImport::name.eq(name.clone()));
        let seen = last_change(&self.pool).await?;
        if let Some(row) = rows.fetch(&self.pool).await?.into_iter().next() {
            at.id = Some(row.id.clone());
            if row.read_rows == 0 && !row.finished {
                // Nothing of it is done, so it may begin again.
                let begun = begin_again(row.id, (table, mark.stored(), seen), &self.pool);
                return match begun.await? {
                    true => Ok((mark, at)),
                    false => Err(busy(&self.model)),
                };
            }
            let since = Since::read(table, row.seen.unwrap_or(i64::MAX), &self.pool).await?;
            let since = since.ok_or_else(|| self.another_file())?;
            at.report = serde_json::from_value(row.report).unwrap_or_default();
            at.mark = Mark(row.mark.cast_unsigned());
            at.finished = row.finished;
            return Ok((self.mark(headers, &since), at));
        }
        let mut row = DynImport {
            id: Auto::default(),
            name: name.clone(),
            target: table.to_owned(),
            read_rows: 0,
            mark: mark.stored(),
            seen: Some(seen),
            report: super::change::json(&at.report),
            finished: false,
            created_at: Auto::default(),
            updated_at: Auto::default(),
        };
        row.insert(&self.pool).await.map_err(|e| match e {
            e if e.is_unique_violation() => busy(&self.model),
            e => e.into(),
        })?;
        at.id = Some(row.id);
        Ok((mark, at))
    }

    async fn all<R: Read>(&self, mut sheet: Sheet<R>) -> Result<CsvReport, DynModelError> {
        let (mut mark, mut at) = self.begin(&sheet.headers).await?;
        for _ in 0..at.report.rows {
            match sheet.next()? {
                Some(line) => mark.line(&line),
                None => return Err(self.another_file()),
            }
        }
        if mark != at.mark {
            return Err(self.another_file());
        }
        if at.finished {
            return match sheet.next()? {
                None => Ok(at.report),
                Some(_) => Err(self.another_file()),
            };
        }
        loop {
            let (mut items, mut bytes) = (Vec::new(), 0);
            let mut end = Ok(false);
            while items.len() < BATCH && bytes < BATCH_BYTES {
                let line = match sheet.next() {
                    Ok(Some(line)) => line,
                    Ok(None) => {
                        end = Ok(true);
                        break;
                    }
                    Err(e) => {
                        end = Err(e);
                        break;
                    }
                };
                mark.line(&line);
                bytes += line.bytes;
                items.push(Item {
                    line: line.line,
                    mark,
                    row: read_row(&self.model, &sheet.headers, &self.fields, line),
                });
            }
            self.save(&items, &mut at).await?;
            // An unreadable line stops it, after the rows before it.
            if end? {
                break;
            }
        }
        let mut done = at.clone();
        done.finished = true;
        let entry = self.log.as_ref().map(|log| log(&done.report));
        self.store(&at, &done, (Vec::new(), entry)).await?;
        Ok(done.report)
    }

    /// What is wrong with a row, when another one may still go in.
    fn of_a_row(&self, e: &DynModelError) -> Option<String> {
        match e {
            DynModelError::Exec(e) => {
                rustango::__dynmodels::refused_values(e, &self.model.links.rules)
            }
            DynModelError::BrokenRule { why, .. } => Some(why.clone()),
            DynModelError::Row { why, .. } if matches!(**why, DynModelError::Deleted { .. }) => {
                Some(why.to_string())
            }
            _ => None,
        }
    }

    fn another_file(&self) -> DynModelError {
        let name = self.name.as_deref().unwrap_or_default();
        DynModelError::Csv {
            line: 1,
            why: format!("`{name}` was the import of another file: take a new name"),
        }
    }

    /// Save the good rows of `items`; when the database refuses one, find it by
    /// halves and leave it out.
    fn save<'a>(
        &'a self,
        items: &'a [Item],
        at: &'a mut Progress,
    ) -> Pin<Box<dyn Future<Output = Result<(), DynModelError>> + Send + 'a>> {
        Box::pin(async move {
            if items.is_empty() {
                return Ok(());
            }
            let next = at.after(items);
            let good = items.iter().filter_map(|i| i.row.as_ref().ok());
            let queries = self.model.batches(&self.how, good.map(|row| (1, row)))?;
            match self.store(at, &next, (queries, None)).await {
                Ok(()) => {
                    *at = next;
                    Ok(())
                }
                Err(e) => {
                    let Some(why) = self.of_a_row(&e) else {
                        return Err(e);
                    };
                    if let [item] = items {
                        let mut item = item.clone();
                        item.row = Err(problem(item.line, None, why));
                        return self.save(&[item], at).await;
                    }
                    let (first, rest) = items.split_at(items.len() / 2);
                    self.save(first, at).await?;
                    self.save(rest, at).await
                }
            }
        })
    }

    /// The rows and the progress, both or none. Another worker that moved the
    /// progress meanwhile makes this one stop.
    async fn store(
        &self,
        was: &Progress,
        next: &Progress,
        (queries, entry): (Vec<Batch>, Option<PendingEntry>),
    ) -> Result<(), DynModelError> {
        if next.id.is_none() && queries.is_empty() && entry.is_none() {
            return Ok(());
        }
        let (again, mut queries) = (self.model.retries(), queries);
        let all = std::sync::Arc::new((
            self.model.clone(),
            self.how.clone(),
            self.pool.clone(),
            (was.clone(), next.clone(), entry),
        ));
        atomic_retry(&self.pool, retry(again), move |tx| {
            let queries = match again {
                true => queries.clone(),
                false => std::mem::take(&mut queries),
            };
            let all = all.clone();
            Box::pin(async move {
                let (model, how, on, (was, next, entry)) = &*all;
                if let Some(id) = next.id.clone() {
                    let moved = DynImport::objects()
                        .where_(DynImport::id.eq(id))
                        .where_(DynImport::read_rows.eq(stored(was.report.rows)))
                        .where_(DynImport::finished.eq(false))
                        .update()
                        .set("read_rows", stored(next.report.rows))
                        .set("mark", next.mark.stored())
                        .set("report", super::change::json(&next.report))
                        .set("finished", next.finished)
                        .set("updated_at", chrono::Utc::now());
                    if moved.execute(on).await? != 1 {
                        return Err(busy(model));
                    }
                }
                model.save(how, queries, &mut *tx.lock().await?).await?;
                match entry {
                    Some(entry) => Ok(audit::emit_one(on, entry).await?),
                    None => Ok(()),
                }
            })
        })
        .await
    }
}

/// Give import `id` a new table, mark and last change. `false` when it saved
/// rows since it was read: another worker runs it.
pub(super) async fn begin_again(
    id: Auto<i64>,
    (table, mark, seen): (&str, i64, i64),
    pool: &Pool,
) -> Result<bool, DynModelError> {
    let moved = DynImport::objects()
        .where_(DynImport::id.eq(id))
        .where_(DynImport::read_rows.eq(0_i64))
        .where_(DynImport::finished.eq(false))
        .update()
        .set("mark", mark)
        .set("seen", seen)
        .set("target", table.to_owned())
        .set("updated_at", chrono::Utc::now());
    Ok(moved.execute(pool).await? == 1)
}

fn busy(model: &DynModel) -> DynModelError {
    DynModelError::Busy {
        table: model.table().to_owned(),
    }
}

fn stored(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}
