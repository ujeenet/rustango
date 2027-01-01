//! Single-row writes on a [`DynModel`], from JSON objects read as a JSON
//! write body: typed per field, no form-string coercion.

use rustango::forms::FormError;
use std::future::Future;
use std::pin::Pin;

use serde_json::{Map, Value};

use super::{DynModel, DynModelError, DynQuerySet, DynRow};
use rustango::__dynmodels::{self as seam, JsonBody};
use rustango::core::{
    Assignment, DeleteQuery, FieldSchema, Filter, InsertQuery, Op, SqlValue, UpdateQuery, WhereExpr,
};
use rustango::sql::{ExecError, Pool, ReusableExecutor, SqlExecutor};

/// A write. Boxed as `Send` here, for any executor: a caller's own future then
/// needs no proof about the executor, and it can be spawned.
type Write<'a, T> = Pin<Box<dyn Future<Output = Result<T, DynModelError>> + Send + 'a>>;

/// A parsed JSON fraction went through an f64: a decimal takes it as text.
fn exact_decimal(f: &FieldSchema, v: &Value) -> Result<(), FormError> {
    match v {
        Value::Number(n) if f.ty == rustango::core::FieldType::Decimal && n.is_f64() => {
            Err(FormError::Parse {
                field: f.name.to_owned(),
                ty: "decimal",
                value: n.to_string(),
                detail: "send a fractional decimal as a string, such as \"12.50\"".to_owned(),
            })
        }
        _ => Ok(()),
    }
}

impl DynModel {
    /// Columns a body may set: not read-only, generated, a credential or an auto key.
    pub(crate) fn writable(f: &FieldSchema) -> bool {
        f.editable && f.generated_as.is_none() && !f.is_credential() && !(f.primary_key && f.auto)
    }

    /// `values` as body members; a key that is no writable column is refused.
    pub(crate) fn members(&self, values: &Map<String, Value>) -> Result<JsonBody, DynModelError> {
        self.check_writable()?;
        let mut out = JsonBody::default();
        for (k, v) in values {
            let f = self.settable(k)?;
            exact_decimal(f, v)?;
            out.set(f, v);
        }
        Ok(out)
    }

    /// The column `name`, when a caller may set it.
    pub(crate) fn settable(&self, name: &str) -> Result<&'static FieldSchema, DynModelError> {
        match self.schema.field(name) {
            Some(f) if f.is_credential() => Err(DynModelError::CredentialField {
                table: self.table().to_owned(),
                fields: vec![name.to_owned()],
            }),
            Some(f) if Self::writable(f) => Ok(f),
            _ => Err(DynModelError::UnknownField {
                table: self.table().to_owned(),
                field: name.to_owned(),
            }),
        }
    }

    /// `e` of a write: a broken rule in words, or the error itself.
    pub(crate) fn refused(&self, e: ExecError) -> DynModelError {
        match seam::broken_rule(&e, &self.links.rules) {
            Some(rule) => DynModelError::BrokenRule {
                columns: rule.columns.clone(),
                why: rule.message(),
            },
            None => e.into(),
        }
    }

    /// `e` of a delete.
    pub(crate) fn not_deleted(&self, e: ExecError) -> DynModelError {
        if seam::is_still_referenced(&e) {
            let table = self.table().to_owned();
            return DynModelError::StillReferenced { table };
        }
        e.into()
    }

    fn set(&self, members: &JsonBody) -> Result<Vec<Assignment>, DynModelError> {
        let mut set = Vec::new();
        for f in self.columns() {
            if let Some(v) = members.read(f)? {
                set.push(Assignment::new(f.column, v));
            }
        }
        Ok(set)
    }

    /// `patch` as the assignments of an update.
    pub(crate) fn assignments(
        &self,
        patch: &Map<String, Value>,
    ) -> Result<Vec<Assignment>, DynModelError> {
        self.set(&self.members(patch)?)
    }

    /// `text`, as typed in a form or read from a CSV file, as the value that
    /// [`Self::insert`] and [`Self::update`] take for `column`. An empty text
    /// is `null` in a nullable column.
    ///
    /// # Errors
    /// [`DynModelError::UnknownField`], and [`DynModelError::Form`] or
    /// [`DynModelError::Query`] when the text does not fit the column.
    pub fn value_from_text(&self, column: &str, text: &str) -> Result<Value, DynModelError> {
        let field = self.field_named(column)?;
        let value = rustango::forms::parse_form_value(field, Some(text))?;
        rustango::core::validate_value(self.table(), field, &value)?;
        Ok(match value {
            SqlValue::Null => Value::Null,
            SqlValue::I16(n) => n.into(),
            SqlValue::I32(n) => n.into(),
            SqlValue::I64(n) => n.into(),
            SqlValue::F32(n) => n.into(),
            SqlValue::F64(n) => n.into(),
            SqlValue::Bool(b) => b.into(),
            SqlValue::Json(v) => v,
            SqlValue::String(s) => s.into(),
            // Dates, times, decimals and UUIDs travel as the text they came in.
            _ => text.trim().into(),
        })
    }

    /// `pk = value` on one of `rows`, type-checked as a filter is.
    fn by_pk(&self, rows: DynQuerySet, pk: SqlValue) -> Result<WhereExpr, DynModelError> {
        Ok(rows.filter(self.key()?.name, pk).compile()?.where_clause)
    }

    /// The column that marks a deleted row, for a call that needs one.
    fn trash_column(&self) -> Result<&'static str, DynModelError> {
        let column = self.schema.soft_delete_column;
        column.ok_or_else(|| DynModelError::NoSoftDelete {
            table: self.table().to_owned(),
        })
    }

    /// The live row with this key.
    ///
    /// # Errors
    /// As [`super::DynQuerySet::fetch`], and
    /// [`DynModelError::NoSinglePrimaryKey`] for a table without one.
    pub async fn get(
        &self,
        pk: impl Into<SqlValue>,
        pool: &Pool,
    ) -> Result<Option<DynRow>, DynModelError> {
        self.objects()
            .filter(self.key()?.name, pk)
            .first(pool)
            .await
    }

    /// Insert one row and read it back.
    ///
    /// # Errors
    /// [`DynModelError::UnknownField`] for a key that is no writable column,
    /// [`DynModelError::CredentialField`] for a credential,
    /// [`DynModelError::Form`] for a missing or mistyped value,
    /// [`DynModelError::Query`] or [`DynModelError::Exec`] for one the column
    /// does not take, [`DynModelError::BrokenRule`],
    /// [`DynModelError::NoSinglePrimaryKey`] for a table without one, else as
    /// [`super::DynQuerySet::fetch`].
    pub async fn insert(
        &self,
        values: &Map<String, Value>,
        pool: &Pool,
    ) -> Result<DynRow, DynModelError> {
        self.insert_on(values, pool).await
    }

    /// [`Self::insert`] on an executor that knows its pool.
    ///
    /// # Errors
    /// As [`Self::insert`].
    pub fn insert_on<'a, E: ReusableExecutor + 'a>(
        &'a self,
        values: &'a Map<String, Value>,
        mut exec: E,
    ) -> Write<'a, DynRow> {
        Box::pin(async move {
            self.check_writable()?;
            let key = self.key()?;
            self.on(exec.again())?;
            let members = self.members(values)?;
            // MySQL returns only an auto key: any other must be sent, or the row
            // would commit and then not be found.
            if self.pin.kind() == rustango::sql::DialectKind::Mysql
                && !key.auto
                && !members.has(key)
            {
                return Err(FormError::Missing {
                    field: key.name.to_owned(),
                }
                .into());
            }
            let (columns, values): (Vec<_>, Vec<_>) = members
                .insert_values(self.schema, Self::writable)?
                .into_iter()
                .unzip();
            let q = InsertQuery::new(self.schema, columns, values);
            let pk = self.on(exec.again())?.insert(q, key).await;
            let pk = pk.map_err(|e| self.refused(e))?;
            // The values may set the soft-delete mark.
            self.objects()
                .with_trashed()
                .filter(key.name, pk)
                .first_on(exec.again())
                .await?
                .ok_or_else(|| DynModelError::NotFound {
                    table: self.table().to_owned(),
                })
        })
    }

    /// Set the patch's columns on the live row with this key; `None` when
    /// there is none.
    ///
    /// # Errors
    /// As [`Self::insert`].
    pub async fn update(
        &self,
        pk: impl Into<SqlValue>,
        patch: &Map<String, Value>,
        pool: &Pool,
    ) -> Result<Option<DynRow>, DynModelError> {
        self.update_on(pk, patch, pool).await
    }

    /// [`Self::update`] on an executor that knows its pool.
    ///
    /// # Errors
    /// As [`Self::insert`].
    pub fn update_on<'a, E: ReusableExecutor + 'a>(
        &'a self,
        pk: impl Into<SqlValue>,
        patch: &'a Map<String, Value>,
        mut exec: E,
    ) -> Write<'a, Option<DynRow>> {
        let pk = pk.into();
        Box::pin(async move {
            self.check_writable()?;
            let key = self.key()?;
            self.on(exec.again())?;
            let members = self.members(patch)?;
            let set = self.set(&members)?;
            let where_clause = self.by_pk(self.objects(), pk.clone())?;
            // A patch that moves the key reads the row back by its new one.
            let read_pk = members.read(key)?.unwrap_or(pk);
            let mut rows = self.objects();
            if !set.is_empty() {
                let q = UpdateQuery::new(self.schema, set, where_clause);
                let done = self.on(exec.again())?.update(&q).await;
                if done.map_err(|e| self.refused(e))? == 0 {
                    return Ok(None);
                }
                // The patch may have set the soft-delete mark.
                rows = rows.with_trashed();
            }
            rows.filter(key.name, read_pk).first_on(exec.again()).await
        })
    }

    /// Delete the live row with this key: a soft-delete model stamps its
    /// column. `false` when there is none.
    ///
    /// # Errors
    /// As [`super::DynQuerySet::delete`], and
    /// [`DynModelError::NoSinglePrimaryKey`] for a table without one.
    pub async fn delete(
        &self,
        pk: impl Into<SqlValue>,
        pool: &Pool,
    ) -> Result<bool, DynModelError> {
        self.delete_on(pk, pool).await
    }

    /// [`Self::delete`] on an executor that knows its pool.
    ///
    /// # Errors
    /// As [`Self::delete`].
    pub fn delete_on<'a, E: ReusableExecutor + 'a>(
        &'a self,
        pk: impl Into<SqlValue>,
        mut exec: E,
    ) -> Write<'a, bool> {
        let pk = pk.into();
        Box::pin(async move {
            self.check_writable()?;
            self.on(exec.again())?;
            let key = pk.clone();
            let where_clause = self.by_pk(self.objects(), pk)?;
            let n = match self.schema.soft_delete_column {
                Some(col) => {
                    let stamp = Assignment::new(col, SqlValue::DateTime(chrono::Utc::now()));
                    let q = UpdateQuery::new(self.schema, vec![stamp], where_clause);
                    let row = Filter::new(self.key()?.column, Op::Eq, key).into();
                    let done = self.on(exec.again())?.mark_deleted(&q, row).await;
                    done.map_err(|e| self.refused(e))?
                }
                None => {
                    let q = DeleteQuery::new(self.schema, where_clause);
                    self.remove(q, exec.again()).await?
                }
            };
            Ok(n > 0)
        })
    }

    /// Take the soft-deleted row with this key out of the trash. `false` when
    /// no deleted row has it.
    ///
    /// # Errors
    /// [`DynModelError::NoSoftDelete`] on a model without soft delete, else as
    /// [`Self::update`].
    pub async fn restore(
        &self,
        pk: impl Into<SqlValue>,
        pool: &Pool,
    ) -> Result<bool, DynModelError> {
        self.restore_on(pk, pool).await
    }

    /// [`Self::restore`] on an executor that knows its pool.
    ///
    /// # Errors
    /// As [`Self::restore`].
    pub fn restore_on<'a, E: ReusableExecutor + 'a>(
        &'a self,
        pk: impl Into<SqlValue>,
        mut exec: E,
    ) -> Write<'a, bool> {
        let pk = pk.into();
        Box::pin(async move {
            self.check_writable()?;
            let run = self.on(exec.again())?;
            let live = Assignment::new(self.trash_column()?, SqlValue::Null);
            let row = self.by_pk(self.objects().only_trashed(), pk)?;
            let q = UpdateQuery::new(self.schema, vec![live], row);
            let done = run.restore(&q).await;
            Ok(done.map_err(|e| self.refused(e))? > 0)
        })
    }

    /// Delete the row with this key for good, live or in the trash. `false`
    /// when there is none.
    ///
    /// # Errors
    /// [`DynModelError::NoSoftDelete`] on a model without soft delete, where
    /// [`Self::delete`] does this; else as [`Self::delete`].
    pub async fn force_delete(
        &self,
        pk: impl Into<SqlValue>,
        pool: &Pool,
    ) -> Result<bool, DynModelError> {
        self.force_delete_on(pk, pool).await
    }

    /// [`Self::force_delete`] on an executor that knows its pool.
    ///
    /// # Errors
    /// As [`Self::force_delete`].
    pub fn force_delete_on<'a, E: ReusableExecutor + 'a>(
        &'a self,
        pk: impl Into<SqlValue>,
        mut exec: E,
    ) -> Write<'a, bool> {
        let pk = pk.into();
        Box::pin(async move {
            self.check_writable()?;
            self.on(exec.again())?;
            self.trash_column()?;
            let row = self.by_pk(self.objects().with_trashed(), pk)?;
            let q = DeleteQuery::new(self.schema, row);
            Ok(self.remove(q, exec.again()).await? > 0)
        })
    }

    /// Run `query`. When a row it takes may be in the audit log, first find the
    /// tables that link to this one.
    pub(crate) async fn remove<'c, E: SqlExecutor<'c>>(
        &self,
        query: DeleteQuery,
        exec: E,
    ) -> Result<u64, DynModelError> {
        let run = self.on(exec)?;
        if !self.may_log() {
            return run.delete(&query).await.map_err(|e| self.not_deleted(e));
        }
        let model = self.clone();
        run.in_tx(move |tx| {
            Box::pin(async move {
                let links = model.row_links(tx).await?;
                let delete = async {
                    let done = model.on(&mut *tx)?.delete(&query).await;
                    done.map_err(|e| model.not_deleted(e))
                };
                links.scope(delete).await
            })
        })
        .await
    }
}
