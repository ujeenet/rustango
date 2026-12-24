//! Rows as a CSV file.

use std::io::Write;

use rustango::core::{FieldSchema, FieldType, SqlValue};
use rustango::sql::Pool;
use serde_json::Value;

use crate::{DynModelError, DynQuerySet, DynRow};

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
    text.starts_with(['=', '+', '-', '@', '\t', '\r', '\n'])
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
    /// [`DynModelError::Csv`] when `out` cannot be written, else as
    /// [`DynQuerySet::fetch`].
    pub async fn write<W: Write>(
        &self,
        query: DynQuerySet,
        out: W,
        pool: &Pool,
    ) -> Result<u64, DynModelError> {
        let mut csv = csv::WriterBuilder::new()
            .delimiter(self.delimiter)
            .from_writer(out);
        let (fields, by) = query.clone().pages()?;
        let mut names = csv::StringRecord::new();
        fields.iter().for_each(|f| names.push_field(f.name));
        csv.write_record(&names).map_err(failed)?;
        let mut count = 0;
        let mut after: Option<i64> = None;
        loop {
            let mut page = query.clone();
            if let Some(key) = by {
                if let Some(last) = after {
                    page = page.filter_op(key.name, rustango::core::Op::Gt, SqlValue::I64(last));
                }
                page = page.also(key).order_by_asc(key.name).limit(PAGE);
            }
            let rows = page.fetch(pool).await?;
            for row in &rows {
                let cells = fields.iter().map(|f| self.cell(f, row));
                csv.write_record(cells).map_err(failed)?;
            }
            count += rows.len() as u64;
            let last = by.zip(rows.last());
            after = last.and_then(|(key, row)| row.get(key.name)?.as_i64());
            if after.is_none() || (rows.len() as i64) < PAGE {
                break;
            }
        }
        csv.flush().map_err(failed)?;
        Ok(count)
    }

    fn cell(&self, field: &FieldSchema, row: &DynRow) -> String {
        let text = match row.get(field.name) {
            None | Some(Value::Null) => return String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        if !self.raw && field.ty == FieldType::String && is_formula(&text) {
            return format!("'{text}");
        }
        text
    }
}
