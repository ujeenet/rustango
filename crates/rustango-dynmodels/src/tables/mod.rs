//! Make and change tables at runtime, with their specs and history kept in
//! the tenant's own database.

mod change;
mod command;
#[cfg(all(test, feature = "sqlite"))]
mod csv_tests;
#[cfg(all(test, feature = "sqlite"))]
mod data_tests;
#[cfg(all(test, feature = "sqlite"))]
mod edge_tests;
mod export;
mod import;
mod lower;
mod models;
mod rights;
mod sheet;
#[cfg(all(test, feature = "sqlite"))]
mod tests;

use rustango::__dynmodels::DdlTarget;
use rustango::core::Column as _;
use rustango::sql::{FetcherPool as _, Pool};

use crate::check::invalid;
use crate::names::MadeOf;
use crate::spec::{DynColumn, DynIndex, DynModelSpec, DynOnDelete};
use crate::{plan, DynExpr, DynIdent, DynModel, DynModelError, DynPlan, ReflectOptions};
#[cfg(feature = "console")]
pub(crate) use change::part_is_taken;
use change::Ask;

pub use command::{sync_migrations, MIGRATIONS};
pub use export::CsvExport;
pub use import::{CsvColumn, CsvImport, CsvPreview, CsvProblem, CsvReport, CsvRow};
pub use models::{DynChange, DynImport, DynState, DynTable, DynUpload, DynUploadState};

/// What to do about a half-done change.
const FINISH: &str = "finish it with `resume`, or take it back with `undo`";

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
}

impl TableEditor {
    pub(crate) fn build(rules: &TableRules, target: DdlTarget) -> Self {
        Self {
            rules: rules.clone(),
            target,
            who: "code".to_owned(),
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

    /// Who changes the tables, for the history: a user name, or a job's name.
    #[must_use]
    pub fn by(mut self, who: impl Into<String>) -> Self {
        self.who = who.into().chars().take(150).collect();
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
        let rows = DynChange::objects()
            .where_(DynChange::kind.eq(models::TABLE.to_owned()))
            .where_(DynChange::name.eq(name.to_owned()));
        let rows = rows.order_by(&[("id", true)]).limit(limit);
        Ok(rows.fetch(self.pool()).await?)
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
        let ask = Ask::Apply {
            old: Box::new(old.clone()),
            new: Box::new(new.clone()),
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
    /// database fills it in for every row that is there.
    ///
    /// # Errors
    /// As [`DynModelSpec::calculated`] and [`Self::apply`].
    pub async fn set_formula(
        &self,
        table: &DynIdent,
        column: &DynIdent,
        formula: DynExpr,
    ) -> Result<DynTable, DynModelError> {
        self.edit(table, DataLoss::Refuse, |s| {
            *s = s.clone().calculated(column.clone(), formula)?;
            Ok(())
        })
        .await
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

    /// Drop the table and its rows, and every `{table}.…` right people hold.
    /// Its history stays.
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
