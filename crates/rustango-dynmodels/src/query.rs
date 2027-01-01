//! Queries over a [`DynModel`]: the derived-model `QuerySet` run on the
//! interned schema, rows decoded strictly into [`DynRow`]s.

use super::formula::lower_condition;
use super::join::{self, Joined, Place};
use super::model::Refused;
use super::{DynCondition, DynModel, DynModelError, DynPatch, DynRow};
use rustango::__dynmodels as seam;
use rustango::core::{
    AggregateQuery, CountQuery, DeleteQuery, FieldSchema, FieldType, JoinKind, Model, ModelSchema,
    Op, OrderItem, QueryError, SearchClause, SelectQuery, SqlValue, UpdateQuery, WhereExpr,
};
use rustango::query::QuerySet;
use rustango::sql::{DialectKind, Pool, ReusableExecutor, SqlExecutor};
use std::fmt;
use std::future::Future;
use std::pin::Pin;

/// The `T` of a runtime queryset; the schema comes from the model.
pub(crate) struct Unbound;

static UNBOUND: ModelSchema = ModelSchema::new("__dyn_unbound", "__dyn_unbound");

impl Model for Unbound {
    const SCHEMA: &'static ModelSchema = &UNBOUND;
}

/// A lazy query over a [`DynModel`]'s table, with the derived-model lookup
/// grammar. Soft-deleted rows are hidden unless [`Self::with_trashed`] or
/// [`Self::only_trashed`] is set; credential columns are neither
/// read nor matched unless [`Self::with_secrets`] is set.
#[derive(Clone)]
pub struct DynQuerySet {
    pub(super) model: DynModel,
    qs: QuerySet<Unbound>,
    search: Option<(Vec<&'static str>, String)>,
    pub(super) secrets: bool,
    error: Option<Refused>,
    /// The table and the credential column a filter, search or order named.
    touched: Option<(&'static str, String)>,
    pub(super) joins: Vec<Joined>,
    columns: Columns,
    pub(super) distinct: bool,
}

/// What a row holds.
#[derive(Clone, Default)]
struct Columns {
    /// Every plain column of the model by default.
    only: Option<Vec<String>>,
    but: Vec<String>,
}

impl fmt::Debug for DynQuerySet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynQuerySet")
            .field("table", &self.model.table())
            .finish_non_exhaustive()
    }
}

impl DynQuerySet {
    pub(crate) fn new(model: DynModel) -> Self {
        Self {
            qs: seam::queryset(model.schema()),
            model,
            search: None,
            secrets: false,
            error: None,
            touched: None,
            joins: Vec::new(),
            columns: Columns::default(),
            distinct: false,
        }
    }

    /// Soft-deleted rows too. No effect on a model without soft delete.
    #[must_use]
    pub fn with_trashed(mut self) -> Self {
        self.qs = self.qs.with_trashed();
        self
    }

    /// Only soft-deleted rows. No effect on a model without soft delete.
    #[must_use]
    pub fn only_trashed(mut self) -> Self {
        self.qs = self.qs.only_trashed();
        self
    }

    /// Lock the rows until your transaction ends (`FOR UPDATE`): run it with
    /// an `_on` form. SQLite has no row locks, so there it only logs a
    /// warning. PostgreSQL refuses it with `distinct` or `left_join`.
    #[must_use]
    pub fn select_for_update(mut self) -> Self {
        self.qs = self.qs.select_for_update();
        self
    }

    /// Leave out the rows that another transaction has locked. It also locks,
    /// as [`Self::select_for_update`] does.
    #[must_use]
    pub fn skip_locked(mut self) -> Self {
        self.qs = self.qs.skip_locked();
        self
    }

    /// A driver error at once when another transaction has locked a row. It
    /// also locks; [`Self::skip_locked`] wins over it.
    #[must_use]
    pub fn nowait(mut self) -> Self {
        self.qs = self.qs.nowait();
        self
    }

    /// Keep the rows as they are until the transaction ends, and read what
    /// others wrote since it began.
    pub(crate) fn locked(mut self) -> Self {
        // SQLite has one writer, so there it needs no lock.
        self.qs = self.qs.select_for_update().silent_on_sqlite();
        self
    }

    /// Keep the first refusal; remember a credential field it names.
    fn check<T>(
        &mut self,
        r: Result<T, Refused>,
        field: impl FnOnce(&T) -> Option<&'static FieldSchema>,
    ) -> bool {
        match r {
            Ok(v) => {
                if let Some(f) = field(&v).filter(|f| f.is_credential()) {
                    let table = self.model.table();
                    self.touched
                        .get_or_insert_with(|| (table, f.name.to_owned()));
                }
                true
            }
            Err(e) => {
                self.error.get_or_insert(e);
                false
            }
        }
    }

    /// Follow the relation in `column` to `other`, whose columns are then
    /// `customer.city` for a relation in `customer_id`. Rows without one are
    /// left out. `column` may be one of a join before: `customer.region_id`.
    #[must_use]
    pub fn join(self, column: &str, other: &DynModel) -> Self {
        self.follow(column, other, JoinKind::Inner)
    }

    /// [`Self::join`] that keeps the rows without one, with empty columns.
    #[must_use]
    pub fn left_join(self, column: &str, other: &DynModel) -> Self {
        self.follow(column, other, JoinKind::Left)
    }

    fn follow(mut self, column: &str, other: &DynModel, kind: JoinKind) -> Self {
        match Joined::follow(&self.model, &self.joins, column, other, kind) {
            Ok(j) => {
                self.qs = self.qs.join(j.sql());
                self.joins.push(j);
            }
            Err(e) => {
                self.error.get_or_insert(e);
            }
        }
        self
    }

    /// Read only these columns, also of joined tables: `customer.city`.
    #[must_use]
    pub fn columns(mut self, names: &[&str]) -> Self {
        self.columns.only = Some(names.iter().map(|&n| n.to_owned()).collect());
        self
    }

    /// Read every column but these, such as a long text a list does not show.
    #[must_use]
    pub fn defer(mut self, names: &[&str]) -> Self {
        let names = names.iter().map(|&n| n.to_owned());
        self.columns.but.extend(names);
        self
    }

    /// Each different row once, by the columns it reads: with
    /// [`Self::columns`], each different mix of those. A column you only
    /// order by counts as one of them.
    #[must_use]
    pub fn distinct(mut self) -> Self {
        self.distinct = true;
        self.qs = self.qs.distinct();
        self
    }

    /// A lookup on a joined column, asked as a query of its own model asks it.
    fn joined_test(&mut self, key: &str, value: SqlValue, negate: bool) -> Result<(), Refused> {
        let (name, lookup) = key.rsplit_once('.').expect("a joined key");
        let j = join::find(&self.joins, name).ok_or_else(|| join::unjoined(&self.model, name))?;
        let field = j.model.check_lookup(lookup)?;
        if let Some(f) = field.filter(|f| f.is_credential()) {
            let table = j.model.table();
            self.touched
                .get_or_insert_with(|| (table, f.name.to_owned()));
        }
        let own = seam::queryset::<Unbound>(j.model.schema()).with_trashed();
        let own = match negate {
            false => own.filter(lookup, value),
            true => own.exclude(lookup, value),
        };
        let test = own.compile().map_err(Refused::Query)?.where_clause;
        let test = if negate {
            j.lift_not(test)
        } else {
            j.lift(test)
        };
        let test = test.ok_or_else(|| Refused::NotFilterable {
            field: key.to_owned(),
        })?;
        self.qs = self.qs.clone().where_raw(test);
        Ok(())
    }

    fn joined(mut self, key: &str, value: SqlValue, negate: bool) -> Self {
        if let Err(e) = self.joined_test(key, value, negate) {
            self.error.get_or_insert(e);
        }
        self
    }

    fn order(mut self, field: &str, desc: bool) -> Self {
        if field.contains('.') {
            let found = join::place(&self.model, &self.joins, field);
            let expr = found.and_then(|p| match p {
                Place::Joined(j, f) => {
                    j.model.check_plain(f.name)?;
                    let touched = f
                        .is_credential()
                        .then(|| (j.model.table(), f.name.to_owned()));
                    Ok((p.expr(), touched))
                }
                Place::Own(_) => unreachable!("a dotted name is a joined one"),
            });
            match expr {
                Ok((expr, touched)) => {
                    self.touched = self.touched.or(touched);
                    self.qs = self.qs.order_by_expr(expr, desc);
                }
                Err(e) => {
                    self.error.get_or_insert(e);
                }
            }
        } else if self.check(self.model.check_plain(field), |f| Some(*f)) {
            self.qs = match desc {
                false => self.qs.order_by_asc(field),
                true => self.qs.order_by_desc(field),
            };
        }
        self
    }

    /// `filter("field__lookup", value)`, as on a derived queryset. A joined
    /// column is `customer.city__lookup`.
    #[must_use]
    pub fn filter(mut self, key: &str, value: impl Into<SqlValue>) -> Self {
        if key.contains('.') {
            return self.joined(key, value.into(), false);
        }
        if self.check(self.model.check_lookup(key), |f| *f) {
            self.qs = self.qs.filter(key, value);
        }
        self
    }

    /// `NOT (filter(key, value))`.
    #[must_use]
    pub fn exclude(mut self, key: &str, value: impl Into<SqlValue>) -> Self {
        if key.contains('.') {
            return self.joined(key, value.into(), true);
        }
        if self.check(self.model.check_lookup(key), |f| *f) {
            self.qs = self.qs.exclude(key, value);
        }
        self
    }

    /// `field <op> value` with an explicit operator.
    #[must_use]
    pub fn filter_op(mut self, field: &str, op: Op, value: impl Into<SqlValue>) -> Self {
        if self.check(self.model.check_plain(field), |f| Some(*f)) {
            self.qs = self.qs.filter_op(field, op, value);
        }
        self
    }

    /// AND a predicate tree; its columns and value types are checked at compile.
    #[must_use]
    pub fn where_raw(mut self, expr: WhereExpr) -> Self {
        if let Some(name) = self.model.credential_in(&expr) {
            self.touched.get_or_insert((self.model.table(), name));
        }
        self.qs = self.qs.where_raw(expr);
        self
    }

    /// Rows where `condition` is true: `DynCondition::parse("stock >= 3")?`. It
    /// names columns of this table only; `filter` reaches a joined one.
    #[must_use]
    pub fn where_(mut self, condition: DynCondition) -> Self {
        let of = |join: Option<&str>, name: &str| match join {
            None => self.model.source_of(name),
            Some(_) => None,
        };
        let lowered = lower_condition(&condition, &of);
        for name in condition.columns() {
            // A name of another table is refused above.
            if let Ok(f) = self.model.field_of(name.as_str()) {
                let kind = self.model.pin.kind();
                let plain = match f.ty {
                    FieldType::Uuid if not_filterable(kind, f.ty) => Err(Refused::NotFilterable {
                        field: name.to_string(),
                    }),
                    _ => Ok(f),
                };
                self.check(plain, |f| Some(*f));
            }
        }
        match lowered {
            Ok(test) => self.qs = self.qs.where_raw(test),
            Err(why) => {
                let table = self.model.table().to_owned();
                self.error.get_or_insert(Refused::Condition { table, why });
            }
        }
        self
    }

    /// Rows where any of `fields` contains `term`, case-insensitively.
    /// `%` and `_` in `term` match themselves.
    #[must_use]
    pub fn search(mut self, fields: &[&str], term: impl Into<String>) -> Self {
        let mut cols = Vec::with_capacity(fields.len());
        for f in fields {
            let r = self.model.text_column(f);
            if let Ok(field) = &r {
                cols.push(field.column);
            }
            if !self.check(r, |f| Some(*f)) {
                return self;
            }
        }
        self.search = Some((cols, term.into()));
        self
    }

    #[must_use]
    pub fn order_by_asc(self, field: &str) -> Self {
        self.order(field, false)
    }

    #[must_use]
    pub fn order_by_desc(self, field: &str) -> Self {
        self.order(field, true)
    }

    /// In a fixed order: its own, else by the key. Distinct rows that do not
    /// show their key go by what they show: the key would tell equal ones apart.
    fn in_order(mut self) -> Self {
        let Some(shown) = self.shown_without_key() else {
            self.qs = seam::ordered_or_by_pk(self.qs);
            return self;
        };
        let kind = self.model.pin.kind();
        let plain = shown.iter().filter(|p| !not_filterable(kind, p.field.ty));
        plain.fold(self, |rows, p| rows.order(&p.name, false))
    }

    /// What distinct rows with no order show, when the key is not in it.
    fn shown_without_key(&self) -> Option<Vec<Picked>> {
        if !self.distinct || self.qs.has_order_by() {
            return None;
        }
        // `compile` tells what is wrong with them.
        let shown = self.picked().ok()?;
        let is_key = |p: &Picked| p.of.is_none() && p.field.primary_key;
        (!shown.iter().any(is_key)).then_some(shown)
    }

    #[must_use]
    pub fn limit(mut self, n: i64) -> Self {
        self.qs = self.qs.limit(n);
        self
    }

    #[must_use]
    pub fn offset(mut self, n: i64) -> Self {
        self.qs = self.qs.offset(n);
        self
    }

    /// Read credential columns too, and allow matching on them.
    #[must_use]
    pub fn with_secrets(mut self) -> Self {
        self.secrets = true;
        self
    }

    /// The `SELECT` this queryset runs.
    ///
    /// # Errors
    /// The first builder error, [`DynModelError::CredentialField`] for a
    /// credential matched without [`Self::with_secrets`], or the compile
    /// error of a derived queryset.
    pub fn compile(self) -> Result<SelectQuery, DynModelError> {
        Ok(self.compile_parts()?.select)
    }

    /// The first thing a builder refused.
    fn refusal(&mut self) -> Result<(), DynModelError> {
        if let Some(e) = self.error.take() {
            return Err(e.into());
        }
        if let Some((table, field)) = self.touched.take().filter(|_| !self.secrets) {
            let table = table.to_owned();
            return Err(Refused::Credential { table, field }.into());
        }
        Ok(())
    }

    /// The order set here, over the result rows of `query`.
    pub(super) fn order_over(self, query: &AggregateQuery) -> Result<Vec<OrderItem>, QueryError> {
        seam::carried_order(self.qs, query)
    }

    /// For totals, which choose columns of their own.
    pub(super) fn columns_of_totals(mut self) -> Self {
        self.columns = Columns::default();
        self
    }

    /// What a row holds.
    fn picked(&self) -> Result<Vec<Picked>, DynModelError> {
        let mut out = match &self.columns.only {
            Some(names) => self.picked_only(names)?,
            None => {
                let own = self.model.read_fields(self.secrets);
                own.map(Picked::own).collect()
            }
        };
        for name in &self.columns.but {
            join::place(&self.model, &self.joins, name)?;
        }
        out.retain(|p| !self.columns.but.contains(&p.name));
        if out.is_empty() {
            let why = "a row needs at least one column".to_owned();
            let table = self.model.table().to_owned();
            return Err(DynModelError::Join { table, why });
        }
        Ok(out)
    }

    fn picked_only(&self, names: &[String]) -> Result<Vec<Picked>, DynModelError> {
        let mut out: Vec<Picked> = Vec::new();
        for name in names {
            let place = join::place(&self.model, &self.joins, name)?;
            let field = place.field();
            let (table, picked) = match place {
                Place::Own(f) => (self.model.table(), Picked::own(f)),
                Place::Joined(j, f) => {
                    let picked = Picked {
                        name: format!("{}.{}", j.name, f.name),
                        label: j.label(f.column),
                        field: f,
                        of: Some(j.alias),
                    };
                    (j.model.table(), picked)
                }
            };
            if field.is_credential() && !self.secrets {
                let (table, field) = (table.to_owned(), field.name.to_owned());
                return Err(Refused::Credential { table, field }.into());
            }
            if !out.iter().any(|p| p.name == picked.name) {
                out.push(picked);
            }
        }
        Ok(out)
    }

    /// What a row holds, and the key to read a large result by in parts: a
    /// number, and nothing else decides the order or the count.
    #[cfg(feature = "tables")]
    pub(crate) fn pages(
        self,
    ) -> Result<(Vec<Picked>, Option<&'static FieldSchema>), DynModelError> {
        let key = self.model.key().ok();
        let c = self.compile_parts()?;
        // The key would tell equal rows apart.
        let whole = c.select.order_by.is_empty()
            && c.select.limit.is_none()
            && c.select.offset.is_none()
            && c.select.distinct.is_none();
        let number = |f: &&FieldSchema| {
            matches!(f.ty, FieldType::I16 | FieldType::I32 | FieldType::I64) && !f.is_credential()
        };
        Ok((c.fields, key.filter(number).filter(|_| whole)))
    }

    #[cfg(feature = "tables")]
    pub(crate) fn table(&self) -> &'static str {
        self.model.table()
    }

    /// Its rows come from the query of a view or a summary table.
    #[cfg(feature = "tables")]
    pub(crate) fn is_answer(&self) -> bool {
        self.model.is_read_only()
    }

    /// The rows a list of the admin shows.
    #[cfg(feature = "console")]
    pub(crate) fn shown(mut self, rows: rustango::__dynmodels::AdminRows) -> Self {
        self.search = rows.search.map(|s| (s.columns, s.query));
        self.where_raw(rows.only)
    }

    /// Read `field` too.
    #[cfg(feature = "tables")]
    pub(crate) fn also(mut self, field: &FieldSchema) -> Self {
        self.columns.but.retain(|n| n != field.name);
        if let Some(names) = &mut self.columns.only {
            if !names.iter().any(|n| n == field.name) {
                names.push(field.name.to_owned());
            }
        }
        self
    }

    pub(super) fn compile_parts(mut self) -> Result<Compiled, DynModelError> {
        self.refusal()?;
        let fields = self.picked()?;
        let mut select = self.qs.compile()?;
        select.search = self.search.map(|(cols, q)| SearchClause::new(cols, q));
        let own = fields.iter().filter(|p| p.of.is_none());
        select.projection = Some(own.map(|p| p.field.column).collect());
        for join in &mut select.joins {
            let its = fields.iter().filter(|p| p.of == Some(join.alias));
            join.project = its.map(|p| p.field.column).collect();
        }
        Ok(Compiled {
            select,
            fields,
            model: self.model,
            joins: self.joins,
        })
    }

    /// Every matching row.
    ///
    /// # Errors
    /// [`DynModelError::WrongTarget`] off the model's pool, a builder or
    /// compile error, a driver error, or a cell that does not decode.
    pub async fn fetch(self, pool: &Pool) -> Result<Vec<DynRow>, DynModelError> {
        self.fetch_on(pool).await
    }

    /// [`Self::fetch`] on an executor that knows its pool (a pool
    /// transaction, a tenant connection).
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn fetch_on<'c, E: SqlExecutor<'c>>(
        self,
        exec: E,
    ) -> Result<Vec<DynRow>, DynModelError> {
        let run = self.model.on(exec)?;
        let c = self.compile_parts()?;
        let cells: Vec<_> = c.fields.iter().map(Picked::cell).collect();
        let rows = run.rows(&c.select, &cells).await?;
        rows.into_iter().map(DynRow::from_value).collect()
    }

    /// [`Self::fetch`], stopped by the database after `limit`. An open `atomic`
    /// block refuses it.
    #[cfg(feature = "tables")]
    pub(crate) async fn fetch_within(
        self,
        limit: std::time::Duration,
        pool: &Pool,
    ) -> Result<Vec<DynRow>, DynModelError> {
        let (table, on) = (self.model.table(), pool.clone());
        let read = move || async move {
            let run = self.model.on(&on)?;
            let c = self.compile_parts()?;
            let cells: Vec<_> = c.fields.iter().map(Picked::cell).collect();
            let rows = run.rows_within(c.select, &cells, limit).await?;
            rows.into_iter().map(DynRow::from_value).collect()
        };
        let rows = seam::within(pool, limit, seam::Asks::Reads, read).await;
        rows.map_err(|e| crate::tables::refresh::stopped(e, table, limit))
    }

    /// The first row by the queryset's order, else by primary key. With
    /// neither, any one row.
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn first(self, pool: &Pool) -> Result<Option<DynRow>, DynModelError> {
        self.first_on(pool).await
    }

    /// [`Self::first`] on an executor that knows its pool.
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn first_on<'c, E: SqlExecutor<'c>>(
        self,
        exec: E,
    ) -> Result<Option<DynRow>, DynModelError> {
        let rows = self.in_order().limit(1).fetch_on(exec).await?;
        Ok(rows.into_iter().next())
    }

    /// The last row by the queryset's order, else by primary key. After a
    /// `limit` or `offset` it is the last of those rows.
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn last(self, pool: &Pool) -> Result<Option<DynRow>, DynModelError> {
        self.last_on(pool).await
    }

    /// [`Self::last`] on an executor that knows its pool. Boxed as `Send`, so
    /// a spawned task can await it.
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub fn last_on<'a, E: ReusableExecutor + 'a>(
        self,
        mut exec: E,
    ) -> Pin<Box<dyn Future<Output = Result<Option<DynRow>, DynModelError>> + Send + 'a>> {
        Box::pin(async move {
            let mut rows = self.in_order();
            let (any, last) = seam::last_row(rows.qs);
            rows.qs = last;
            if let Some(any) = any {
                let mut tail = rows.clone();
                tail.qs = any;
                if tail.fetch_on(exec.again()).await?.is_empty() {
                    return Ok(None);
                }
            }
            Ok(rows.fetch_on(exec.again()).await?.pop())
        })
    }

    /// Page `page` (from 1) of `per_page` rows, and how many rows match in
    /// all: `(rows, total)`, two queries. Without an order the pages go by
    /// primary key. A `limit` or `offset` set before stays.
    ///
    /// # Errors
    /// As [`Self::fetch`].
    pub async fn paginate(
        self,
        page: i64,
        per_page: i64,
        pool: &Pool,
    ) -> Result<(Vec<DynRow>, i64), DynModelError> {
        let total = self.clone().count(pool).await?;
        let mut rows = self.in_order();
        rows.qs = seam::page_within(rows.qs, page, per_page);
        Ok((rows.fetch(pool).await?, total))
    }

    /// # Errors
    /// As [`Self::fetch`], without the decode case.
    pub async fn count(self, pool: &Pool) -> Result<i64, DynModelError> {
        self.count_on(pool).await
    }

    /// # Errors
    /// As [`Self::count`].
    pub async fn count_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<i64, DynModelError> {
        let run = self.model.on(exec)?;
        let select = self.compile()?;
        Ok(run.count(&CountQuery::from_select(select)).await?)
    }

    /// # Errors
    /// As [`Self::count`].
    pub async fn exists(self, pool: &Pool) -> Result<bool, DynModelError> {
        self.exists_on(pool).await
    }

    /// # Errors
    /// As [`Self::count`].
    pub async fn exists_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<bool, DynModelError> {
        let run = self.model.on(exec)?;
        let select = self.compile()?;
        Ok(run.count(&CountQuery::exists(select)).await? > 0)
    }

    /// Delete every matching row; returns how many went. A soft-delete
    /// model's rows are deleted for real; [`DynModel::delete`] puts one in the
    /// trash.
    ///
    /// # Errors
    /// As [`Self::count`]; [`DynModelError::StillReferenced`] when other rows
    /// point to one of them.
    pub async fn delete(self, pool: &Pool) -> Result<u64, DynModelError> {
        self.delete_on(pool).await
    }

    /// # Errors
    /// As [`Self::count`].
    pub async fn delete_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<u64, DynModelError> {
        let model = self.model.clone();
        model.remove(self.compile_write()?, exec).await
    }

    /// The rows a write touches, as a delete of them.
    fn compile_write(mut self) -> Result<DeleteQuery, DynModelError> {
        self.refusal()?;
        self.model.check_writable()?;
        if self.search.is_some() {
            return Err(DynModelError::SearchOnDelete);
        }
        Ok(self.qs.compile_delete()?)
    }

    /// Set the columns of `patch` in every matching row, in one statement;
    /// returns how many matched, also those that change nothing. `patch` is a
    /// JSON object of plain values, or `&[("stock", formula)]`.
    ///
    /// # Errors
    /// As [`DynModel::update`] and [`Self::delete`], and
    /// [`DynModelError::InvalidSpec`] for a formula that does not fit its column.
    pub async fn update(self, patch: impl DynPatch, pool: &Pool) -> Result<u64, DynModelError> {
        let query = self.compile_update(patch)?;
        Self::run_update(query, pool).await
    }

    /// [`Self::update`] on an executor that knows its pool, such as the
    /// transaction of your other models.
    ///
    /// # Errors
    /// As [`Self::update`].
    pub async fn update_on<'c, E: SqlExecutor<'c>>(
        self,
        patch: impl DynPatch,
        exec: E,
    ) -> Result<u64, DynModelError> {
        let query = self.compile_update(patch)?;
        Self::run_update(query, exec).await
    }

    async fn run_update<'c, E: SqlExecutor<'c>>(
        (model, query): (DynModel, UpdateQuery),
        exec: E,
    ) -> Result<u64, DynModelError> {
        let run = model.on(exec)?;
        if query.set.is_empty() {
            return Ok(0);
        }
        run.update(&query).await.map_err(|e| model.refused(e))
    }

    /// The `UPDATE` that sets `patch` in the matching rows.
    fn compile_update(
        self,
        patch: impl DynPatch,
    ) -> Result<(DynModel, UpdateQuery), DynModelError> {
        let model = self.model.clone();
        let set = patch.assignments(&model)?;
        let rows = self.compile_write()?.where_clause;
        Ok((model.clone(), UpdateQuery::new(model.schema(), set, rows)))
    }
}

/// One column of a row.
pub(crate) struct Picked {
    /// As the row calls it: `customer.city` for a joined one.
    pub(crate) name: String,
    label: String,
    pub(crate) field: &'static FieldSchema,
    /// The join it comes from.
    of: Option<&'static str>,
}

impl Picked {
    fn own(field: &'static FieldSchema) -> Self {
        Self {
            name: field.name.to_owned(),
            label: field.column.to_owned(),
            field,
            of: None,
        }
    }

    fn cell(&self) -> seam::Cell<'_> {
        seam::Cell {
            field: self.field,
            label: &self.label,
            key: &self.name,
        }
    }
}

/// A queryset ready to run.
pub(super) struct Compiled {
    pub(super) select: SelectQuery,
    pub(super) fields: Vec<Picked>,
    pub(super) model: DynModel,
    pub(super) joins: Vec<Joined>,
}

/// Types a plain comparison or `ORDER BY` cannot use on `kind`.
pub(crate) fn not_filterable(kind: DialectKind, ty: FieldType) -> bool {
    // A Uuid binds as a BLOB; a stored text uuid never equals it.
    no_plain_use(ty) || (ty == FieldType::Uuid && kind == DialectKind::Sqlite)
}

/// Types no backend compares, orders or groups alike.
pub(crate) fn no_plain_use(ty: FieldType) -> bool {
    matches!(
        ty,
        FieldType::Json
            | FieldType::Binary
            | FieldType::Array(_)
            | FieldType::Range(_)
            | FieldType::HStore
            | FieldType::Vector(_)
            | FieldType::Geometry(_)
    )
}
