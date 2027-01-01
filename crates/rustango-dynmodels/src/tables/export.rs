//! Rows as a CSV file.

use std::io::Write;
use std::time::Duration;

use rustango::core::{FieldSchema, FieldType, Op, SqlValue};
use rustango::sql::Pool;
use serde_json::Value;

use super::refresh::Filled;
use crate::query::Picked;
use crate::{DynModelError, DynQuerySet, DynRow, DynValue};

/// Rows read at once.
const PAGE: i64 = 1000;

/// How to write the rows of a query as a CSV file.
#[derive(Debug, Clone)]
pub struct CsvExport {
    delimiter: u8,
    raw: bool,
}

impl Default for CsvExport {
    fn default() -> Self {
        Self::new()
    }
}

fn failed(e: impl Into<csv::Error>) -> DynModelError {
    DynModelError::Csv {
        line: 0,
        why: e.into().to_string(),
    }
}

/// A spreadsheet would run it as a formula.
fn is_formula(text: &str) -> bool {
    text.starts_with(['=', '+', '-', '@', '\t', '\r', '\n', '＝', '＋', '－', '＠'])
}

impl CsvExport {
    /// Commas between the cells, and safe to open in a spreadsheet.
    #[must_use]
    pub fn new() -> Self {
        Self {
            delimiter: b',',
            raw: false,
        }
    }

    /// What is between two cells, such as `b';'` or `b'\t'`.
    #[must_use]
    pub fn delimiter(mut self, delimiter: u8) -> Self {
        self.delimiter = delimiter;
        self
    }

    /// Write every text as it is, for a program. Without it a text that starts
    /// as a formula does (`=1+1`) gets a `'` in front, so that no spreadsheet
    /// runs what a stranger typed.
    #[must_use]
    pub fn raw(mut self) -> Self {
        self.raw = true;
        self
    }

    /// Write the rows of `query`, the names of its columns first. Returns how
    /// many. A query without an order or a limit, on a table with a numbered
    /// key, is read in parts by that key; any other one in one go.
    ///
    /// # Errors
    /// [`DynModelError::Csv`] when `out` cannot be written,
    /// [`DynModelError::Refreshed`] when a summary table behind it got new rows
    /// meanwhile, else as [`DynQuerySet::fetch`]. What is written then is not
    /// the whole file.
    pub async fn write<W: Write>(
        &self,
        query: DynQuerySet,
        mut out: W,
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        let mut parts = self.parts(query)?;
        while let Some(part) = parts.next(pool).await? {
            out.write_all(&part).map_err(failed)?;
        }
        out.flush().map_err(failed)?;
        Ok(parts.rows)
    }

    /// The file of [`Self::write`] in parts, to send while it is read.
    pub(crate) fn parts(&self, query: DynQuerySet) -> Result<CsvParts, DynModelError> {
        let (fields, by) = query.clone().pages()?;
        Ok(CsvParts {
            export: self.clone(),
            query,
            fields,
            by,
            most: None,
            filled: None,
            after: None,
            at: At::Start,
            rows: 0,
        })
    }

    fn cell(&self, column: &Picked, row: &DynRow) -> String {
        let ty = column.field.ty;
        let text = match row.get(&column.name) {
            None | Some(Value::Null) => return String::new(),
            // A JSON text keeps its quotes, so it reads back as JSON.
            Some(Value::String(s)) if ty != FieldType::Json => s.clone(),
            Some(other) => other.to_string(),
        };
        // Only a number may start with a `-`.
        let text_like = matches!(ty, FieldType::String | FieldType::Json | FieldType::Binary);
        let number = matches!(row.get(&column.name), Some(Value::Number(_)));
        if !self.raw && text_like && !number && is_formula(&text) {
            return format!("'{text}");
        }
        text
    }
}

#[derive(PartialEq, Eq)]
enum At {
    Start,
    Middle,
    End,
}

/// A CSV file that is read part by part.
pub(crate) struct CsvParts {
    export: CsvExport,
    query: DynQuerySet,
    fields: Vec<Picked>,
    /// The key the parts follow.
    by: Option<&'static FieldSchema>,
    /// The most rows read in one go, and the longest it may take.
    most: Option<(u32, Duration)>,
    /// A refresh between two parts would give rows twice.
    filled: Option<Filled>,
    after: Option<SqlValue>,
    at: At,
    rows: u64,
}

impl CsvParts {
    /// Without a key to read by in parts, all rows are in memory at once: stop
    /// after `time`, and refuse more than `rows`.
    #[cfg(feature = "console")]
    pub(crate) fn at_most(mut self, rows: u32, time: Duration) -> Self {
        self.most = Some((rows, time));
        self
    }

    /// The rows of the next part.
    async fn page(&mut self, pool: &Pool) -> Result<Vec<DynRow>, DynModelError> {
        let mut page = self.query.clone();
        let Some(key) = self.by else {
            let Some((most, time)) = self.most else {
                return page.fetch(pool).await;
            };
            let rows = page.limit(i64::from(most) + 1);
            let rows = rows.fetch_within(time, pool).await?;
            if rows.len() > most as usize {
                return Err(DynModelError::Limit {
                    what: "rows read in one go",
                    limit: most.into(),
                });
            }
            return Ok(rows);
        };
        let table = self.query.table();
        if self.at == At::Start && self.query.is_answer() {
            self.filled = Filled::of(table, pool).await?;
        }
        if let Some(last) = self.after.take() {
            page = page.filter_op(key.name, Op::Gt, last);
        }
        page = page.also(key).order_by_asc(key.name).limit(PAGE);
        let rows = page.fetch(pool).await?;
        // The first part is one statement, so it is of one refresh.
        if let Some(filled) = self.filled.as_ref().filter(|_| self.at == At::Middle) {
            if !filled.is_still(pool).await? {
                return Err(DynModelError::Refreshed {
                    table: table.to_owned(),
                });
            }
        }
        Ok(rows)
    }

    /// The next rows as text, the names of the columns first; `None` at the end.
    pub(crate) async fn next(&mut self, pool: &Pool) -> Result<Option<Vec<u8>>, DynModelError> {
        if self.at == At::End {
            return Ok(None);
        }
        let mut csv = csv::WriterBuilder::new()
            .delimiter(self.export.delimiter)
            .from_writer(Vec::new());
        if self.at == At::Start {
            let names = self.fields.iter().map(|f| f.name.as_str());
            csv.write_record(names).map_err(failed)?;
        }
        let rows = self.page(pool).await?;
        for row in &rows {
            let cells = self.fields.iter().map(|f| self.export.cell(f, row));
            csv.write_record(cells).map_err(failed)?;
        }
        self.rows += rows.len() as u64;
        let last = self.by.zip(rows.last());
        self.after =
            last.and_then(|(key, row)| DynValue::Int(row.get(key.name)?.as_i64()?).as_type(key.ty));
        let more = self.after.is_some() && rows.len() as i64 == PAGE;
        self.at = if more { At::Middle } else { At::End };
        csv.into_inner()
            .map(Some)
            .map_err(|e| failed(e.into_error()))
    }
}
