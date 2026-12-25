//! The stored models: an object's spec, what changed when, and how far a job is.

use chrono::{DateTime, Utc};
use rustango::{Auto, Model, TextEnum};
use serde_json::Value;

use crate::{DynFormula, DynModelError, DynModelSpec, DynSource};

/// The one format this version writes and reads.
pub(crate) const FORMAT: i32 = 1;
/// The kinds of objects this version knows: a table, a view, a summary
/// table and a table of old rows.
pub(crate) const KINDS: [&str; 4] = ["table", "view", "summary", "old_rows"];

/// The kind of a stored formula, also in the history.
pub(crate) const FORMULA: &str = "formula";

/// The kind of what `spec` describes.
pub(crate) fn kind_of(spec: &DynModelSpec) -> &'static str {
    match &spec.source {
        None => KINDS[0],
        Some(DynSource::View(_)) => KINDS[1],
        Some(DynSource::Summary(_)) => KINDS[2],
        Some(DynSource::OldRows(_)) => KINDS[3],
    }
}

/// Where an object stands.
#[derive(TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynState {
    /// The table exists, as its spec says.
    Ready,
    /// A change began and did not end. The old shape is served while the table
    /// still has it, else the answer is 503.
    Pending,
    /// The table is gone; the row keeps its version number.
    Dropped,
}

/// One object made at runtime.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "dyn_table",
    app = "dyn",
    display = "name",
    verbose_name = "table",
    verbose_name_plural = "Warehouse",
    access = "own_pages",
    permissions
)]
#[non_exhaustive]
pub struct DynTable {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 63, unique)]
    pub name: String,
    /// `table`, `view`, `summary` or `old_rows`; a text, so a newer version's kind still reads.
    #[rustango(max_length = 16)]
    pub kind: String,
    /// The format of [`Self::spec`], read before it.
    pub format: i32,
    #[rustango(max_length = 200)]
    pub label: String,
    #[rustango(text_enum, max_length = 16)]
    pub state: DynState,
    /// Counts every finished change, also past a drop.
    pub version: i64,
    /// A [`DynModelSpec`].
    pub spec: Value,
    /// The server's own text of each formula, to see one changed by hand.
    pub formulas: Option<Value>,
    /// The change that began, until it ends.
    pub pending: Option<Value>,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

impl DynTable {
    /// A row for `name` with no table yet.
    pub(crate) fn blank(name: &str) -> Self {
        Self {
            id: Auto::default(),
            name: name.to_owned(),
            kind: KINDS[0].to_owned(),
            format: FORMAT,
            label: String::new(),
            state: DynState::Dropped,
            version: 0,
            spec: Value::Object(serde_json::Map::new()),
            formulas: None,
            pending: None,
            created_at: Auto::default(),
            updated_at: Auto::default(),
        }
    }

    /// Its spec.
    ///
    /// # Errors
    /// [`DynModelError::UnknownFormat`] for a row a newer version wrote.
    pub fn table_spec(&self) -> Result<DynModelSpec, DynModelError> {
        known(&self.name, &self.kind, i64::from(self.format))?;
        serde_json::from_value(self.spec.clone()).map_err(|_| DynModelError::UnknownFormat {
            table: self.name.clone(),
        })
    }
}

/// The one test of a stored kind and format, made before the spec is read.
fn known(table: &str, kind: &str, format: i64) -> Result<(), DynModelError> {
    if KINDS.contains(&kind) && format == i64::from(FORMAT) {
        return Ok(());
    }
    Err(DynModelError::UnknownFormat {
        table: table.to_owned(),
    })
}

#[cfg(any(feature = "admin", feature = "tenancy"))]
impl crate::DynSpecSource for DynTable {
    const LABEL_FIELD: Option<&'static str> = Some("label");
    const GATE_FIELDS: &'static [&'static str] = &["state", "kind", "format"];

    /// Every table that was not dropped, and none of an unknown format.
    fn servable(name: &str, row: &serde_json::Map<String, Value>) -> Result<bool, DynModelError> {
        use rustango::core::TextEnum as _;
        let text = |f: &str| row.get(f).and_then(Value::as_str).unwrap_or_default();
        if text("state") == DynState::Dropped.as_str() {
            return Ok(false);
        }
        let format = row.get("format").and_then(Value::as_i64);
        known(name, text("kind"), format.unwrap_or_default())?;
        Ok(true)
    }

    fn changing(row: &serde_json::Map<String, Value>) -> bool {
        use rustango::core::TextEnum as _;
        row.get("state").and_then(Value::as_str) == Some(DynState::Pending.as_str())
    }
}

/// One stored [`DynFormula`].
#[derive(Model, Debug, Clone)]
#[rustango(table = "dyn_function", app = "dyn", access = "never")]
#[non_exhaustive]
pub struct DynSavedFormula {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 63, unique)]
    pub name: String,
    /// `formula`; a text, so a newer version's kind still reads.
    #[rustango(max_length = 16)]
    pub kind: String,
    /// The format of [`Self::spec`], read before it.
    pub format: i32,
    #[rustango(max_length = 200)]
    pub label: String,
    /// Counts every change of it.
    pub version: i64,
    /// A [`DynFormula`].
    pub spec: Value,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

impl DynSavedFormula {
    /// Its definition.
    ///
    /// # Errors
    /// [`DynModelError::UnknownFormat`] for a row a newer version wrote.
    pub fn formula(&self) -> Result<DynFormula, DynModelError> {
        let unknown = || DynModelError::UnknownFormat {
            table: self.name.clone(),
        };
        if self.kind != FORMULA || self.format != FORMAT {
            return Err(unknown());
        }
        serde_json::from_value(self.spec.clone()).map_err(|_| unknown())
    }
}

/// One finished change of one object.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "dyn_change",
    app = "dyn",
    access = "never",
    index("kind, name, id")
)]
#[non_exhaustive]
pub struct DynChange {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 16)]
    pub kind: String,
    /// The object's name after the change.
    #[rustango(max_length = 63)]
    pub name: String,
    /// Who asked, as the caller named them.
    #[rustango(max_length = 150)]
    pub who: String,
    #[rustango(index)]
    pub at: DateTime<Utc>,
    /// The spec before it; `None` for a new object.
    pub before: Option<Value>,
    /// The spec after it; `None` for a dropped one.
    pub after: Option<Value>,
    /// What ran, as a list of [`crate::DynStep`].
    pub steps: Value,
}

/// How far an import with a name is ([`crate::CsvImport::resume_as`]).
#[derive(Model, Debug, Clone)]
#[rustango(table = "dyn_import", app = "dyn", access = "never")]
#[non_exhaustive]
pub struct DynImport {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 150, unique)]
    pub name: String,
    /// The table it writes to.
    #[rustango(max_length = 63)]
    pub target: String,
    /// Rows of the file that are done.
    pub read_rows: i64,
    /// Tells this file from another one.
    pub mark: i64,
    /// The newest [`DynChange`] when it began: its columns may be renamed.
    pub seen: Option<i64>,
    /// A [`crate::CsvReport`].
    pub report: Value,
    pub finished: bool,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(auto_now, index)]
    pub updated_at: Auto<DateTime<Utc>>,
}

/// Where a file somebody gave to the admin is.
#[derive(TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynUploadState {
    /// Its columns are still being chosen.
    Draft,
    /// A job was queued.
    Waiting,
    Running,
    Done,
    /// It stopped, and can go on.
    Failed,
}

/// A CSV file that somebody imports in the admin; the file itself is in the
/// storage of the [`Console`](crate::Console) until it is done.
#[derive(Model, Debug, Clone)]
#[rustango(table = "dyn_upload", app = "dyn", access = "never")]
#[non_exhaustive]
pub struct DynUpload {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// The [`DynTable`] it goes to: its name may change meanwhile.
    pub table_id: i64,
    /// Its key in the storage; empty once it was removed.
    #[rustango(max_length = 300)]
    pub file: String,
    /// The name it had on the computer of the user.
    #[rustango(max_length = 200)]
    pub name: String,
    pub size: i64,
    /// Bytes read so far.
    pub done: i64,
    #[rustango(max_length = 150)]
    pub who: String,
    /// The same user for the program, which asks for their rights again.
    pub person: Value,
    /// How to read it, as the pages keep it.
    pub choices: Value,
    #[rustango(text_enum, max_length = 16)]
    pub state: DynUploadState,
    /// Why it stopped, for people.
    pub why: String,
    /// A [`crate::CsvReport`].
    pub report: Value,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(auto_now, index)]
    pub updated_at: Auto<DateTime<Utc>>,
}

/// The last refresh of one summary table.
#[derive(Model, Debug, Clone)]
#[rustango(table = "dyn_refresh", app = "dyn", access = "never")]
#[non_exhaustive]
pub struct DynRefresh {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// The id of its [`DynTable`].
    #[rustango(unique)]
    pub summary_id: i64,
    /// When the last one began.
    pub started_at: Option<DateTime<Utc>>,
    /// When the rows that are there were written; `None` when none are.
    pub finished_at: Option<DateTime<Utc>>,
    pub row_count: Option<i64>,
    /// Set while the last refresh is a failed one; the older rows are kept.
    pub failed_at: Option<DateTime<Utc>>,
    #[rustango(max_length = 500)]
    pub error: Option<String>,
    /// Refresh it after each import into a table it reads.
    pub after_import: bool,
}

// Their rows stay when `flush` empties the app: the live tables do too.
rustango::inventory::submit!(rustango::__dynmodels::RegisterOfTables::new("dyn_table"));
rustango::inventory::submit!(rustango::__dynmodels::RegisterOfTables::new("dyn_change"));
rustango::inventory::submit!(rustango::__dynmodels::RegisterOfTables::new("dyn_function"));
rustango::inventory::submit!(rustango::__dynmodels::RegisterOfTables::new("dyn_import"));
rustango::inventory::submit!(rustango::__dynmodels::RegisterOfTables::new("dyn_upload"));
rustango::inventory::submit!(rustango::__dynmodels::RegisterOfTables::new("dyn_refresh"));
