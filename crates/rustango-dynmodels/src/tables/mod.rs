//! Make and change tables at runtime, with their specs and history kept in
//! the tenant's own database.

#[cfg(all(test, feature = "sqlite"))]
mod answer_tests;
pub(crate) mod ask;
#[cfg(all(test, feature = "sqlite", any(feature = "admin", feature = "tenancy")))]
mod audit_tests;
mod change;
mod command;
#[cfg(all(test, feature = "sqlite"))]
mod csv_tests;
#[cfg(all(test, feature = "sqlite"))]
mod data_tests;
#[cfg(all(test, feature = "sqlite"))]
mod edge_tests;
mod export;
#[cfg(all(test, feature = "sqlite"))]
mod function_tests;
mod functions;
mod import;
#[cfg(all(test, feature = "sqlite", feature = "tenancy"))]
mod live_tests;
mod lower;
mod models;
mod old_rows;
mod reader;
pub(crate) mod refresh;
mod rights;
mod sheet;
pub(crate) mod since;
#[cfg(all(test, feature = "sqlite"))]
mod tests;
#[cfg(all(test, feature = "sqlite"))]
mod trigger_tests;
#[cfg(all(test, feature = "sqlite"))]
mod view_tests;
#[cfg(all(test, feature = "sqlite", feature = "tenancy"))]
mod write_tests;

use rustango::__dynmodels::{within, Asks, DdlTarget, TablePlace};
use rustango::core::Column as _;
use rustango::sql::{FetcherPool as _, Pool};

use crate::check::invalid;
use crate::names::MadeOf;
use crate::spec::{DynColumn, DynIndex, DynModelSpec, DynOnDelete};
use crate::{
    plan, DynExpr, DynIdent, DynModel, DynModelError, DynPlan, DynQuerySpec, DynRow, DynSource,
    ReflectOptions,
};
#[cfg(feature = "console")]
pub(crate) use change::part_is_taken;
use change::Ask;

pub use command::{sync_migrations, MIGRATIONS};
pub use export::CsvExport;
#[cfg(feature = "console")]
pub(crate) use import::LogImport;
pub use import::{CsvColumn, CsvImport, CsvPreview, CsvProblem, CsvReport, CsvRow};
pub use models::{
    DynChange, DynImport, DynRefresh, DynSavedFormula, DynState, DynTable, DynUpload,
    DynUploadState,
};
pub use reader::DynReader;
pub use refresh::refresh_summary;
#[cfg(feature = "jobs")]
pub use refresh::RefreshSummary;

/// What to do about a half-done change.
const FINISH: &str = "finish it with `resume`, or take it back with `undo`";

/// The most rows of a preview, and the longest it takes.
const PREVIEW: i64 = 20;
pub(crate) const PREVIEW_TIME: std::time::Duration = std::time::Duration::from_secs(10);

/// The first rows of a query, from [`TableEditor::preview`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DynPreview {
    /// What a table with this answer would hold.
    pub columns: Vec<DynColumn>,
    pub rows: Vec<DynRow>,
}

/// Which tables may be made, and how many.
#[derive(Debug, Clone)]
pub struct TableRules {
    prefix: String,
    max_tables: u64,
    max_changes: u64,
}

impl TableRules {
    /// Every table made at runtime is named `prefix…`, such as `ud_orders`
    /// for `ud_`.
    ///
    /// # Errors
    /// [`DynModelError::InvalidName`] when the prefix is no lowercase name that
    /// ends in `_`, or a table of the app starts with it.
    pub fn new(prefix: &str) -> Result<Self, DynModelError> {
        let bad = || DynModelError::InvalidName {
            what: "prefix",
            name: prefix.to_owned(),
        };
        DynIdent::parse("prefix", prefix.to_owned())?;
        let lower = !prefix.bytes().any(|b| b.is_ascii_uppercase());
        if !lower || prefix.len() < 2 || prefix.len() > 20 || !prefix.ends_with('_') {
            return Err(bad());
        }
        let mut models = rustango::inventory::iter::<rustango::core::ModelEntry>.into_iter();
        if models.any(|e| e.schema.table.to_ascii_lowercase().starts_with(prefix)) {
            return Err(bad());
        }
        Ok(Self {
            prefix: prefix.to_owned(),
            max_tables: 200,
            max_changes: 500,
        })
    }

    /// The most tables of one tenant; 200 unless set.
    #[must_use]
    pub fn max_tables(mut self, n: u64) -> Self {
        self.max_tables = n;
        self
    }

    /// The most changes one tenant makes in 24 hours; 500 unless set. Each new
    /// shape stays in the server's memory, so this keeps room for the others.
    #[must_use]
    pub fn max_changes_per_day(mut self, n: u64) -> Self {
        self.max_changes = n;
        self
    }

    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// `table` may be made or changed: by its name, never by another table's.
    pub(crate) fn check_name(&self, table: &DynIdent) -> Result<(), DynModelError> {
        let rest = table.as_str().strip_prefix(&self.prefix);
        if rest.is_none_or(str::is_empty) {
            return Err(DynModelError::Prefix {
                table: table.to_string(),
                prefix: self.prefix.clone(),
            });
        }
        crate::ident::guard_table(table)
    }
}

/// Whether a change may lose data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataLoss {
    /// Refuse it with [`DynModelError::WouldLoseData`].
    Refuse,
    /// The person was asked, and wants it.
    Allow,
}

/// Makes and changes the runtime tables of one tenant, or of the app's one
/// database. When a call returns `Ok`, the table is as asked.
#[derive(Clone)]
pub struct TableEditor {
    rules: TableRules,
    target: DdlTarget,
    who: String,
    /// The version of the table that the caller showed to a person.
    seen: Option<i64>,
    log: Option<LogChange>,
}

/// Writes one finished change to a log, in the transaction that ends it: the
/// object, the change, and what ran.
pub(crate) type LogChange = for<'a> fn(
    &'a DynTable,
    &'a DynChange,
    &'a [crate::DynStep],
    &'a Pool,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(), DynModelError>> + Send + 'a>,
>;

impl TableEditor {
    pub(crate) fn build(rules: &TableRules, target: DdlTarget) -> Self {
        Self {
            rules: rules.clone(),
            target,
            who: "code".to_owned(),
            seen: None,
            log: None,
        }
    }

    /// The database behind `pool`: of an app without tenants, or of a tenant
    /// that has its own, as a job has it in `JobTenant::pool`.
    ///
    /// # Errors
    /// [`DynModelError::NoTarget`] for the registry's pool, or a schema
    /// tenant's: that login cannot change tables.
    pub fn new(rules: &TableRules, pool: &Pool) -> Result<Self, DynModelError> {
        let target = DdlTarget::own(pool).map_err(no_target)?;
        Ok(Self::build(rules, target))
    }

    /// `org`'s tables, with the server's tenant pools.
    ///
    /// # Errors
    /// [`DynModelError::NoTarget`] when the tenant's pool does not open.
    #[cfg(feature = "tenancy")]
    pub async fn for_tenant<DB: rustango::tenancy::TenantDb>(
        rules: &TableRules,
        pools: &std::sync::Arc<rustango::tenancy::TenantPools<DB>>,
        org: &rustango::core::tenant::Org,
    ) -> Result<Self, DynModelError> {
        let target = DdlTarget::tenant(pools, org).await.map_err(no_target)?;
        Ok(Self::build(rules, target))
    }

    /// The tables of the request's tenant.
    ///
    /// # Errors
    /// The answer to send when the request has no known tenant.
    #[cfg(feature = "tenancy")]
    #[allow(clippy::result_large_err)] // The error is the answer.
    pub async fn for_request(
        rules: &TableRules,
        parts: &axum::http::request::Parts,
    ) -> Result<Self, axum::response::Response> {
        use axum::response::IntoResponse as _;
        let pin = rustango::__dynmodels::RequestPin::tenant(parts).await;
        let pin = pin.map_err(crate::router::refused)?;
        let target = pin.ddl_target(parts).map_err(|why| {
            rustango::http::api_errors::ApiError::from(no_target(why)).into_response()
        })?;
        Ok(Self::build(rules, target))
    }

    /// Write each change, when it ends, with `log` too.
    #[must_use]
    #[cfg(feature = "console")]
    pub(crate) fn logged(mut self, log: LogChange) -> Self {
        self.log = Some(log);
        self
    }

    /// Who changes the tables, for the history: a user name, or a job's name.
    #[must_use]
    pub fn by(mut self, who: impl Into<String>) -> Self {
        self.who = who.into().chars().take(150).collect();
        self
    }

    /// Change a table only while it has this version, asked under the lock of the
    /// change: else [`DynModelError::Stale`].
    #[cfg(feature = "console")]
    pub(crate) fn seen(mut self, version: i64) -> Self {
        self.seen = Some(version);
        self
    }

    /// The pool the stored rows are on.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        self.target.rows()
    }

    /// The tables that exist, by name, with those a change left half done.
    ///
    /// # Errors
    /// The query failed.
    pub async fn list(&self) -> Result<Vec<DynTable>, DynModelError> {
        let rows = DynTable::objects().where_(DynTable::state.ne(DynState::Dropped));
        Ok(rows.order_by(&[("name", false)]).fetch(self.pool()).await?)
    }

    /// The table named `name`.
    ///
    /// # Errors
    /// [`DynModelError::NotFound`] when there is none.
    pub async fn get(&self, name: &str) -> Result<DynTable, DynModelError> {
        let rows = DynTable::objects()
            .where_(DynTable::name.eq(name.to_owned()))
            .where_(DynTable::state.ne(DynState::Dropped));
        let row = rows.fetch(self.pool()).await?.into_iter().next();
        row.ok_or_else(|| DynModelError::NotFound {
            table: name.to_owned(),
        })
    }

    /// The model of the table named `name`, to read and write its rows. Get
    /// a new one after a change of the table.
    ///
    /// # Errors
    /// As [`Self::get`]; [`DynModelError::HalfDone`] while a change is not
    /// finished, else as [`DynModel::from_spec`].
    pub async fn model(
        &self,
        name: &str,
        options: ReflectOptions,
    ) -> Result<DynModel, DynModelError> {
        let row = self.get(name).await?;
        if row.state != DynState::Ready {
            return Err(DynModelError::HalfDone {
                table: row.name,
                why: FINISH.to_owned(),
            });
        }
        DynModel::from_spec(&row.table_spec()?, options, self.pool()).await
    }

    /// What was changed, the newest first; at most `limit` entries.
    ///
    /// # Errors
    /// The query failed.
    pub async fn history(&self, name: &str, limit: i64) -> Result<Vec<DynChange>, DynModelError> {
        since::history(name, limit, self.pool()).await
    }

    /// The steps from `old` to `new`, after every check that needs no database.
    ///
    /// # Errors
    /// As [`plan`] and [`DynModelSpec::validate`].
    pub fn plan(&self, old: &DynModelSpec, new: &DynModelSpec) -> Result<DynPlan, DynModelError> {
        self.rules.check_name(&new.table)?;
        new.validate(self.target.kind())?;
        plan(old, new)
    }

    async fn run(
        &self,
        table: &DynIdent,
        ask: Ask,
        loss: DataLoss,
    ) -> Result<DynTable, DynModelError> {
        change::run(self, table, ask, loss).await
    }

    /// Make the table. `label` is its name for people; it may be empty.
    ///
    /// # Errors
    /// [`DynModelError::InvalidSpec`], [`DynModelError::Exists`],
    /// [`DynModelError::Limit`], [`DynModelError::Busy`] and
    /// [`DynModelError::Ddl`]; then there is no table and no row for it.
    pub async fn create(
        &self,
        spec: &DynModelSpec,
        label: &str,
    ) -> Result<DynTable, DynModelError> {
        let ask = Ask::Create {
            spec: Box::new(spec.clone()),
            label: label.chars().take(200).collect(),
        };
        self.run(&spec.table, ask, DataLoss::Refuse).await
    }

    /// Make a table that links rows of `left` and `right`: many-to-many. It is
    /// a normal table with an `id`, two relations and a unique pair; a link goes
    /// when either row goes.
    ///
    /// # Errors
    /// As [`Self::create`].
    pub async fn create_link(
        &self,
        name: &DynIdent,
        left: &DynIdent,
        right: &DynIdent,
    ) -> Result<DynTable, DynModelError> {
        let short = |t: &DynIdent| {
            let t = t.as_str();
            t.strip_prefix(&self.rules.prefix).unwrap_or(t).to_owned()
        };
        let (a, b) = if left == right {
            ("from_id".to_owned(), "to_id".to_owned())
        } else {
            (
                format!("{}_id", short(left)),
                format!("{}_id", short(right)),
            )
        };
        let mut columns = vec![DynColumn::id(DynIdent::column("id")?)];
        for (column, table) in [(&a, left), (&b, right)] {
            let spec = self.get(table.as_str()).await?.table_spec()?;
            let key = spec
                .key()
                .ok_or_else(|| invalid(table, "it has no key to point to"))?;
            let mut c = DynColumn::new(DynIdent::column(column.as_str())?, key.ty)
                .references(table.clone(), DynOnDelete::Cascade);
            c.max_length = key.max_length;
            columns.push(c);
        }
        let pair = vec![DynIdent::column(a)?, DynIdent::column(b)?];
        let mut index = DynIndex::new(DynIdent::new(format!("{name}_pair"))?, pair).unique();
        index.made_of = Some(MadeOf::Words("pair".to_owned()));
        self.create(&DynModelSpec::new(name.clone(), columns).index(index), "")
            .await
    }

    /// Change the table from `old`, its spec as you read it, to `new`.
    ///
    /// # Errors
    /// [`DynModelError::Stale`] when someone changed it since,
    /// [`DynModelError::WouldLoseData`] without [`DataLoss::Allow`],
    /// [`DynModelError::StillUsed`], [`DynModelError::Drifted`],
    /// [`DynModelError::HalfDone`], else as [`Self::create`].
    pub async fn apply(
        &self,
        old: &DynModelSpec,
        new: &DynModelSpec,
        loss: DataLoss,
    ) -> Result<DynTable, DynModelError> {
        self.change(old, new, loss, None).await
    }

    async fn change(
        &self,
        old: &DynModelSpec,
        new: &DynModelSpec,
        loss: DataLoss,
        repair: Option<&DynIdent>,
    ) -> Result<DynTable, DynModelError> {
        let ask = Ask::Apply {
            old: Box::new(old.clone()),
            new: Box::new(new.clone()),
            repair: repair.cloned(),
            follows: None,
        };
        self.run(&old.table, ask, loss).await
    }

    /// [`Self::apply`] what `edit` does to the stored spec.
    async fn edit(
        &self,
        table: &DynIdent,
        loss: DataLoss,
        edit: impl FnOnce(&mut DynModelSpec) -> Result<(), DynModelError> + Send,
    ) -> Result<DynTable, DynModelError> {
        let old = self.get(table.as_str()).await?.table_spec()?;
        let mut new = old.clone();
        edit(&mut new)?;
        self.apply(&old, &new, loss).await
    }

    /// Add a column: nullable, with a default, or to an empty table.
    ///
    /// # Errors
    /// As [`Self::apply`].
    pub async fn add_column(
        &self,
        table: &DynIdent,
        column: DynColumn,
    ) -> Result<DynTable, DynModelError> {
        self.edit(table, DataLoss::Refuse, |s| {
            s.columns.push(column);
            Ok(())
        })
        .await
    }

    /// Give the column of this name the type and rules of `column`. The
    /// calculated columns that read it take their new type too.
    ///
    /// # Errors
    /// As [`Self::apply`].
    pub async fn change_column(
        &self,
        table: &DynIdent,
        column: DynColumn,
        loss: DataLoss,
    ) -> Result<DynTable, DynModelError> {
        self.edit(table, loss, |s| {
            let found = s.columns.iter_mut().find(|c| c.name == column.name);
            let Some(found) = found else {
                return Err(unknown(table, &column.name));
            };
            *found = column;
            *s = s.clone().recalculate()?;
            Ok(())
        })
        .await
    }

    /// Add the calculated column `column`, or give it a new formula. The
    /// database fills it in for every row that is there. It also repairs a
    /// formula that [`Self::check`] finds changed.
    ///
    /// # Errors
    /// As [`DynModelSpec::calculated`] and [`Self::apply`].
    pub async fn set_formula(
        &self,
        table: &DynIdent,
        column: &DynIdent,
        formula: DynExpr,
    ) -> Result<DynTable, DynModelError> {
        let old = self.get(table.as_str()).await?.table_spec()?;
        let new = old.clone().calculated(column.clone(), formula)?;
        self.change(&old, &new, DataLoss::Refuse, Some(column))
            .await
    }

    /// Make a view: `query` as a table to read, asked anew on each read.
    /// Whoever has the right to read the view sees its answer, without a right
    /// to the tables behind it; so `reader` says what its maker may read.
    ///
    /// # Errors
    /// [`DynModelError::InvalidSpec`] when the query does not fit the tables,
    /// [`DynModelError::Forbidden`] when `reader` may not read them, else as
    /// [`Self::create`].
    pub async fn create_view(
        &self,
        name: &DynIdent,
        query: &DynQuerySpec,
        label: &str,
        reader: &DynReader,
    ) -> Result<DynTable, DynModelError> {
        self.create_from(name, DynSource::View(query.clone()), label, reader)
            .await
    }

    /// Make a summary table: a table with an `id` that keeps the answer of
    /// `query`. It is empty until its first [`Self::refresh`]. Who may read it
    /// sees all of it, as with [`Self::create_view`].
    ///
    /// # Errors
    /// As [`Self::create_view`].
    pub async fn create_summary(
        &self,
        name: &DynIdent,
        query: &DynQuerySpec,
        label: &str,
        reader: &DynReader,
    ) -> Result<DynTable, DynModelError> {
        self.create_from(name, DynSource::Summary(query.clone()), label, reader)
            .await
    }

    async fn create_from(
        &self,
        name: &DynIdent,
        source: DynSource,
        label: &str,
        reader: &DynReader,
    ) -> Result<DynTable, DynModelError> {
        let label = label.chars().take(200).collect();
        let reader = reader.clone();
        let ask = Ask::CreateFrom {
            source,
            label,
            reader,
        };
        self.run(name, ask, DataLoss::Refuse).await
    }

    /// Give a view or a summary table another query. A summary table with other
    /// columns than before is empty until its next [`Self::refresh`]. Everyone
    /// who may read it sees the new answer, so `reader` must be allowed all of
    /// the new query, whoever made the old one.
    ///
    /// # Errors
    /// As [`Self::create_view`]; [`DynModelError::StillUsed`] while a view reads
    /// a column that goes.
    pub async fn change_query(
        &self,
        name: &DynIdent,
        query: &DynQuerySpec,
        reader: &DynReader,
    ) -> Result<DynTable, DynModelError> {
        let ask = Ask::ChangeQuery {
            query: query.clone(),
            reader: reader.clone(),
            follows: None,
        };
        self.run(name, ask, DataLoss::Refuse).await
    }

    /// What `query` gives, at most 20 rows of it, to show to `reader`. Nothing
    /// is saved, and an open `atomic` block refuses it.
    ///
    /// # Errors
    /// [`DynModelError::InvalidSpec`] when the query does not fit the tables,
    /// [`DynModelError::Forbidden`] when `reader` may not read them,
    /// [`DynModelError::TooSlow`] after 10 seconds, when the database stops it,
    /// else the database's own.
    pub async fn preview(
        &self,
        query: &DynQuerySpec,
        reader: &DynReader,
    ) -> Result<DynPreview, DynModelError> {
        self.preview_within(PREVIEW_TIME, query, reader).await
    }

    async fn preview_within(
        &self,
        limit: std::time::Duration,
        query: &DynQuerySpec,
        reader: &DynReader,
    ) -> Result<DynPreview, DynModelError> {
        let bad = |why: String| invalid(&query.from, why);
        let known = change::specs_in(&self.list().await?);
        let find = |t: &DynIdent| known.get(t.as_str());
        reader.check(query, find)?;
        // It could be a view, so its SQL is not too long either.
        ask::view_query(&self.target, query, find).map_err(bad)?;
        let specs = ask::specs_of(query, find).map_err(bad)?;
        let models = refresh::models_of(&specs, self.pool()).await?;
        let names = ask::Names::Models(&models);
        let mut asked = ask::ask(query, &specs, names, self.target.kind()).map_err(bad)?;
        let most = asked.query.limit.map_or(PREVIEW, |n| n.min(PREVIEW));
        asked.query.limit = Some(most);
        let (columns, asks) = (asked.outputs, asked.query);
        let (on, shown) = (self.pool().clone(), columns.clone());
        let answer = move || async move {
            let labels: Vec<String> = (0..shown.len()).map(ask::alias).collect();
            let cells = shown.iter().zip(&labels).map(|(c, label)| {
                let (name, ty) = (c.name.as_str(), c.ty.field_type());
                let cell = rustango::__dynmodels::answer_cell(label, name, ty);
                cell.expect("every type of a column has one")
            });
            let cells: Vec<_> = cells.collect();
            let run = models[0].on(&on)?.answer(&asks, &cells, limit);
            Ok::<_, DynModelError>(run.await?)
        };
        let rows = within(self.pool(), limit, Asks::Reads, answer).await;
        let rows = rows.map_err(|e| refresh::stopped(e, query.from.as_str(), limit))?;
        let rows = rows.into_iter().map(|mut row| {
            // SQLite and a computed value keep no trailing zeros.
            for c in &columns {
                let (Some(d), Some(serde_json::Value::String(text))) =
                    (c.decimal, row.get_mut(c.name.as_str()))
                else {
                    continue;
                };
                if let Ok(mut n) = text.parse::<rust_decimal::Decimal>() {
                    n.rescale(d.places);
                    *text = n.to_string();
                }
            }
            DynRow::from_value(row)
        });
        let rows = rows.collect::<Result<_, _>>()?;
        Ok(DynPreview { columns, rows })
    }

    /// Fill a summary table now, as [`refresh_summary`] does in a job.
    ///
    /// # Errors
    /// As [`refresh_summary`].
    pub async fn refresh(&self, name: &DynIdent) -> Result<DynRefresh, DynModelError> {
        refresh_summary(name.as_str(), self.pool()).await
    }

    /// When the summary table was filled, and why the last try failed; `None`
    /// before its first refresh.
    ///
    /// # Errors
    /// As [`Self::get`].
    pub async fn last_refresh(&self, name: &DynIdent) -> Result<Option<DynRefresh>, DynModelError> {
        let id = self.get(name.as_str()).await?.id.get().copied();
        let mine = DynRefresh::summary_id.eq(id.unwrap_or_default());
        let rows = DynRefresh::objects().where_(mine).fetch(self.pool());
        // A note without a start only says when to refresh.
        let begun = |r: &DynRefresh| r.started_at.is_some();
        Ok(rows.await?.into_iter().find(begun))
    }

    /// Whether the table is still what its spec says, down to the formulas of
    /// its calculated columns.
    ///
    /// # Errors
    /// [`DynModelError::Drifted`] when someone changed it outside,
    /// [`DynModelError::HalfDone`], else as [`Self::get`].
    pub async fn check(&self, name: &DynIdent) -> Result<(), DynModelError> {
        let row = self.get(name.as_str()).await?;
        let spec = refresh::ready(&row)?;
        let drifted = |why: String| DynModelError::Drifted {
            table: name.to_string(),
            why,
        };
        if spec.is_view() {
            // Reading one row shows whether it still works.
            let view = DynModel::from_spec(&spec, ReflectOptions::default(), self.pool()).await?;
            let read = view.objects().limit(1).fetch(self.pool()).await;
            return read.map(drop).map_err(|e| drifted(e.to_string()));
        }
        let place = TablePlace::of(name.as_str(), None, self.pool())?;
        let live = place.read().await?;
        let live = live.ok_or_else(|| drifted("the table is not there".to_owned()))?;
        if let Some(why) = lower::difference(&live, &spec, self.target.kind()) {
            return Err(drifted(why));
        }
        let triggers = place.triggers().await?;
        if let Some(why) = old_rows::wrong_triggers(&self.target, &triggers, &spec) {
            return Err(drifted(why));
        }
        match change::changed_formulas(&row, &live, self.pool())
            .await?
            .first()
        {
            Some(c) => Err(drifted(format!("the formula of `{c}` is another one"))),
            None => Ok(()),
        }
    }

    /// Drop a column and its data.
    ///
    /// # Errors
    /// As [`Self::apply`]; [`DynModelError::StillUsed`] while an index, a
    /// check or a formula reads it.
    pub async fn drop_column(
        &self,
        table: &DynIdent,
        column: &DynIdent,
        loss: DataLoss,
    ) -> Result<DynTable, DynModelError> {
        self.edit(table, loss, |s| {
            if s.column(column.as_str()).is_none() {
                return Err(unknown(table, column));
            }
            let by = s.uses_of_column(column.as_str());
            if !by.is_empty() {
                let what = format!("{table}.{column}");
                return Err(DynModelError::StillUsed { what, by });
            }
            s.columns.retain(|c| c.name != *column);
            Ok(())
        })
        .await
    }

    /// # Errors
    /// As [`Self::apply`].
    pub async fn add_index(
        &self,
        table: &DynIdent,
        index: DynIndex,
    ) -> Result<DynTable, DynModelError> {
        self.edit(table, DataLoss::Refuse, |s| {
            s.indexes.push(index);
            Ok(())
        })
        .await
    }

    /// # Errors
    /// As [`Self::apply`].
    pub async fn drop_index(
        &self,
        table: &DynIdent,
        index: &DynIdent,
    ) -> Result<DynTable, DynModelError> {
        self.edit(table, DataLoss::Refuse, |s| {
            let before = s.indexes.len();
            s.indexes.retain(|i| i.name != *index);
            if s.indexes.len() == before {
                return Err(unknown(table, index));
            }
            Ok(())
        })
        .await
    }

    /// Rename a column, also in the table's indexes, checks and formulas. The
    /// names the crate made for them follow; those chosen in code stay.
    ///
    /// # Errors
    /// As [`Self::apply`].
    pub async fn rename_column(
        &self,
        table: &DynIdent,
        from: &DynIdent,
        to: &DynIdent,
    ) -> Result<DynTable, DynModelError> {
        let ask = Ask::RenameColumn {
            from: from.clone(),
            to: to.clone(),
        };
        self.run(table, ask, DataLoss::Refuse).await
    }

    /// Rename the table, also in the relations of the tables that point to it
    /// and in the `{table}.…` rights people hold. The names the crate made for
    /// its indexes and checks follow; those chosen in code stay.
    ///
    /// # Errors
    /// As [`Self::apply`]; [`DynModelError::Exists`] when `to` is taken.
    pub async fn rename_table(
        &self,
        table: &DynIdent,
        to: &DynIdent,
    ) -> Result<DynTable, DynModelError> {
        self.run(table, Ask::RenameTable { to: to.clone() }, DataLoss::Refuse)
            .await
    }

    /// Drop the table and its rows, or the view, and every `{table}.…` right
    /// people hold. Its history stays.
    ///
    /// # Errors
    /// As [`Self::apply`]; [`DynModelError::StillUsed`] while a table points to
    /// it or a view reads it.
    pub async fn drop_table(
        &self,
        table: &DynIdent,
        loss: DataLoss,
    ) -> Result<DynTable, DynModelError> {
        self.run(table, Ask::Drop, loss).await
    }

    /// Change the table's name for people.
    ///
    /// # Errors
    /// As [`Self::get`].
    pub async fn set_label(&self, table: &DynIdent, label: &str) -> Result<(), DynModelError> {
        use rustango::sql::UpdaterPool as _;
        self.get(table.as_str()).await?;
        let label: String = label.chars().take(200).collect();
        DynTable::objects()
            .where_(DynTable::name.eq(table.to_string()))
            .update()
            .set("label", label)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Finish the change that [`DynModelError::HalfDone`] tells of: run the
    /// steps that are left.
    ///
    /// # Errors
    /// As [`Self::apply`]; still [`DynModelError::HalfDone`] when it fails again.
    pub async fn resume(&self, table: &DynIdent) -> Result<DynTable, DynModelError> {
        // The loss was allowed when the change began.
        self.run(table, Ask::Resume, DataLoss::Allow).await
    }

    /// Take a half-done change back. A dropped column comes back empty, and a
    /// table that was being made is dropped.
    ///
    /// # Errors
    /// As [`Self::resume`].
    pub async fn undo(&self, table: &DynIdent) -> Result<DynTable, DynModelError> {
        self.run(table, Ask::Undo, DataLoss::Allow).await
    }
}

fn unknown(table: &DynIdent, field: &DynIdent) -> DynModelError {
    DynModelError::UnknownField {
        table: table.to_string(),
        field: field.to_string(),
    }
}

fn no_target(why: String) -> DynModelError {
    DynModelError::NoTarget { why }
}
