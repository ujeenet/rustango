//! Queries over a [`DynModel`]: the derived-model `QuerySet` run on the
//! interned schema, rows decoded strictly into [`DynRow`]s.

use super::{DynModel, DynModelError, DynRow};
use crate::core::{FieldType, Model, ModelSchema, Op, SearchClause, SelectQuery, SqlValue, WhereExpr};
use crate::query::QuerySet;
use crate::sql::{DialectKind, Pool, SqlExecutor};

/// The `T` of a runtime queryset; the schema comes from the model.
pub(crate) struct Unbound;

static UNBOUND: ModelSchema = ModelSchema::new("__dyn_unbound", "__dyn_unbound");

impl Model for Unbound {
    const SCHEMA: &'static ModelSchema = &UNBOUND;
}

/// A lazy query over a [`DynModel`]'s table, with the derived-model lookup
/// grammar. Soft-deleted rows are hidden; credential columns are not read.
pub struct DynQuerySet {
    model: DynModel,
    qs: QuerySet<Unbound>,
    search: Option<(Vec<&'static str>, String)>,
    secrets: bool,
    error: Option<DynModelError>,
}

impl Clone for DynQuerySet {
    fn clone(&self) -> Self {
        // Builders only hold name errors, which are plain data.
        let error = self.error.as_ref().map(|e| match e {
            DynModelError::UnknownField { table, field } => DynModelError::UnknownField {
                table: table.clone(),
                field: field.clone(),
            },
            DynModelError::NotFilterable { field } => DynModelError::NotFilterable {
                field: field.clone(),
            },
            other => unreachable!("a builder holds no {other:?}"),
        });
        Self {
            model: self.model.clone(),
            qs: self.qs.clone(),
            search: self.search.clone(),
            secrets: self.secrets,
            error,
        }
    }
}

impl std::fmt::Debug for DynQuerySet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynQuerySet")
            .field("table", &self.model.table())
            .finish_non_exhaustive()
    }
}

impl DynQuerySet {
    pub(crate) fn new(model: DynModel) -> Self {
        Self {
            qs: QuerySet::for_schema(model.schema()),
            model,
            search: None,
            secrets: false,
            error: None,
        }
    }

    fn fail(mut self, e: DynModelError) -> Self {
        self.error.get_or_insert(e);
        self
    }

    /// `filter("field__lookup", value)`, as on a derived queryset.
    #[must_use]
    pub fn filter(mut self, key: &str, value: impl Into<SqlValue>) -> Self {
        if let Err(e) = self.model.check_lookup(key) {
            return self.fail(e);
        }
        self.qs = self.qs.filter(key, value);
        self
    }

    /// `NOT (filter(key, value))`.
    #[must_use]
    pub fn exclude(mut self, key: &str, value: impl Into<SqlValue>) -> Self {
        if let Err(e) = self.model.check_lookup(key) {
            return self.fail(e);
        }
        self.qs = self.qs.exclude(key, value);
        self
    }

    /// `field <op> value` with an explicit operator.
    #[must_use]
    pub fn filter_op(mut self, field: &str, op: Op, value: impl Into<SqlValue>) -> Self {
        if let Err(e) = self.model.check_plain(field) {
            return self.fail(e);
        }
        self.qs = self.qs.filter_op(field, op, value);
        self
    }

    /// AND a predicate tree; its columns and value types are checked at compile.
    #[must_use]
    pub fn where_raw(mut self, expr: WhereExpr) -> Self {
        self.qs = self.qs.where_raw(expr);
        self
    }

    /// Rows where any of `fields` contains `term`, case-insensitively.
    /// `%` and `_` in `term` match themselves.
    #[must_use]
    pub fn search(self, fields: &[&str], term: impl Into<String>) -> Self {
        let mut cols = Vec::with_capacity(fields.len());
        for f in fields {
            match self.model.text_column(f) {
                Ok(c) => cols.push(c),
                Err(e) => return self.fail(e),
            }
        }
        Self {
            search: Some((cols, term.into())),
            ..self
        }
    }

    #[must_use]
    pub fn order_by_asc(mut self, field: &str) -> Self {
        if let Err(e) = self.model.check_plain(field) {
            return self.fail(e);
        }
        self.qs = self.qs.order_by_asc(field);
        self
    }

    #[must_use]
    pub fn order_by_desc(mut self, field: &str) -> Self {
        if let Err(e) = self.model.check_plain(field) {
            return self.fail(e);
        }
        self.qs = self.qs.order_by_desc(field);
        self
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

    /// Read credential columns too.
    #[must_use]
    pub fn with_secrets(mut self) -> Self {
        self.secrets = true;
        self
    }

    /// The `SELECT` this queryset runs.
    ///
    /// # Errors
    /// The first builder error, or the compile error of a derived queryset.
    pub fn compile(self) -> Result<SelectQuery, DynModelError> {
        let (select, _) = self.compile_parts()?;
        Ok(select)
    }

    fn compile_parts(self) -> Result<(SelectQuery, DynModel), DynModelError> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let mut select = self.qs.compile()?;
        select.search = self.search.map(|(cols, q)| SearchClause::new(cols, q));
        select.projection = Some(self.model.read_fields(self.secrets).map(|f| f.column).collect());
        Ok((select, self.model))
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
        self.model.check_target(&exec)?;
        let secrets = self.secrets;
        let (select, model) = self.compile_parts()?;
        let fields: Vec<_> = model.read_fields(secrets).collect();
        let rows = model
            .scoped(crate::sql::rows_as_json_strict_on(exec, &select, &fields))
            .await?;
        Ok(rows.into_iter().map(DynRow::from_value).collect())
    }

    /// The first row by the queryset's order, else by primary key.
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
        mut self,
        exec: E,
    ) -> Result<Option<DynRow>, DynModelError> {
        self.qs = self.qs.ordered_or_by_pk().limit(1);
        Ok(self.fetch_on(exec).await?.into_iter().next())
    }

    /// # Errors
    /// As [`Self::fetch`], without the decode case.
    pub async fn count(self, pool: &Pool) -> Result<i64, DynModelError> {
        self.count_on(pool).await
    }

    /// # Errors
    /// As [`Self::count`].
    pub async fn count_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<i64, DynModelError> {
        self.model.check_target(&exec)?;
        let (select, model) = self.compile_parts()?;
        let count = crate::core::CountQuery::from_select(select);
        Ok(model.scoped(crate::sql::count_rows_on(exec, &count)).await?)
    }

    /// # Errors
    /// As [`Self::count`].
    pub async fn exists(self, pool: &Pool) -> Result<bool, DynModelError> {
        self.exists_on(pool).await
    }

    /// # Errors
    /// As [`Self::count`].
    pub async fn exists_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<bool, DynModelError> {
        self.model.check_target(&exec)?;
        let (select, model) = self.compile_parts()?;
        let exists = crate::core::CountQuery::exists(select);
        let n = model.scoped(crate::sql::count_rows_on(exec, &exists)).await?;
        Ok(n > 0)
    }

    /// Delete every matching row; returns how many went. A soft-delete
    /// model's rows are deleted for real: set the column to retire one.
    ///
    /// # Errors
    /// As [`Self::count`].
    pub async fn delete(self, pool: &Pool) -> Result<u64, DynModelError> {
        self.delete_on(pool).await
    }

    /// # Errors
    /// As [`Self::count`].
    pub async fn delete_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<u64, DynModelError> {
        self.model.check_target(&exec)?;
        if let Some(e) = self.error {
            return Err(e);
        }
        if self.search.is_some() {
            return Err(DynModelError::SearchOnDelete);
        }
        let delete = self.qs.compile_delete()?;
        let run = crate::sql::__macro_internals::delete_on(&delete, exec);
        Ok(self.model.scoped(run).await?)
    }
}

/// Types a plain comparison or `ORDER BY` cannot use on `kind`.
pub(crate) fn not_filterable(kind: DialectKind, ty: FieldType) -> bool {
    match ty {
        FieldType::Json
        | FieldType::Binary
        | FieldType::Array(_)
        | FieldType::Range(_)
        | FieldType::HStore
        | FieldType::Vector(_)
        | FieldType::Geometry(_) => true,
        // A Uuid binds as a BLOB; a stored text uuid never equals it.
        FieldType::Uuid => kind == DialectKind::Sqlite,
        _ => false,
    }
}
