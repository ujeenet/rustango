//! Single-row writes on a [`DynModel`], from JSON objects read as a JSON
//! write body: typed per field, no form-string coercion.

use serde_json::{Map, Value};

use super::{DynModel, DynModelError, DynRow};
use crate::core::{
    Assignment, DeleteQuery, FieldSchema, InsertQuery, SqlValue, UpdateQuery, WhereExpr,
};
use crate::forms::body::{read_member, BodyMap, BodyValue};
use crate::forms::{absent_takes_default, collect_insert_values_with, Encoding};
use crate::sql::{Pool, ReusableExecutor};

impl DynModel {
    /// Columns a body may set: not read-only, generated, a credential or an auto key.
    fn writable(f: &FieldSchema) -> bool {
        f.editable && f.generated_as.is_none() && !f.is_credential() && !(f.primary_key && f.auto)
    }

    /// `values` as body members; a key that is no writable column is refused.
    fn members(&self, values: &Map<String, Value>) -> Result<BodyMap, DynModelError> {
        let mut out = BodyMap::with_capacity(values.len());
        for (k, v) in values {
            let field = self.schema.field(k);
            match field {
                Some(f) if f.is_credential() => {
                    return Err(DynModelError::CredentialField {
                        table: self.table().to_owned(),
                        fields: vec![k.clone()],
                    })
                }
                Some(f) if Self::writable(f) => {
                    out.insert(k.clone(), BodyValue::from_json(v, Some(f), None));
                }
                _ => {
                    return Err(DynModelError::UnknownField {
                        table: self.table().to_owned(),
                        field: k.clone(),
                    })
                }
            }
        }
        Ok(out)
    }

    /// `pk = value` on a live row, type-checked as a filter is.
    fn by_pk(&self, pk: SqlValue) -> Result<WhereExpr, DynModelError> {
        Ok(self.objects().filter(self.pk.name, pk).compile()?.where_clause)
    }

    /// The live row with this key.
    ///
    /// # Errors
    /// As [`super::DynQuerySet::fetch`].
    pub async fn get(
        &self,
        pk: impl Into<SqlValue>,
        pool: &Pool,
    ) -> Result<Option<DynRow>, DynModelError> {
        self.objects().filter(self.pk.name, pk).first(pool).await
    }

    /// Insert one row and read it back.
    ///
    /// # Errors
    /// [`DynModelError::UnknownField`] for a key that is no writable column,
    /// [`DynModelError::CredentialField`] for a credential,
    /// [`DynModelError::Form`] for a missing or mistyped value, else as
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
    pub async fn insert_on<E: ReusableExecutor>(
        &self,
        values: &Map<String, Value>,
        mut exec: E,
    ) -> Result<DynRow, DynModelError> {
        self.check_target(&exec.again())?;
        let members = self.members(values)?;
        // Left out: unwritable columns, and absent ones a column default fills.
        let skip: Vec<&str> = self
            .columns()
            .filter(|f| {
                !Self::writable(f)
                    || (absent_takes_default(f, Encoding::Json) && !members.contains_key(f.name))
            })
            .map(|f| f.name)
            .collect();
        let read = |f: &FieldSchema| read_member(f, members.get(f.name), Encoding::Json);
        let (columns, values): (Vec<_>, Vec<_>) =
            collect_insert_values_with(self.schema, &skip, read)?.into_iter().unzip();
        let mut q = InsertQuery::new(self.schema, columns, values);
        q.returning = vec![self.pk.column];
        let insert = crate::sql::__macro_internals::insert_returning_on(q.clone(), exec.again());
        let returning = self.scoped(insert).await?;
        let pk = crate::sql::inserted_pk(&q, &returning, self.pk)?;
        self.objects()
            .filter(self.pk.name, pk)
            .first_on(exec.again())
            .await?
            .ok_or_else(|| DynModelError::NotFound {
                table: self.table().to_owned(),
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
    pub async fn update_on<E: ReusableExecutor>(
        &self,
        pk: impl Into<SqlValue>,
        patch: &Map<String, Value>,
        mut exec: E,
    ) -> Result<Option<DynRow>, DynModelError> {
        self.check_target(&exec.again())?;
        let pk = pk.into();
        let members = self.members(patch)?;
        let mut set = Vec::with_capacity(members.len());
        for (name, member) in &members {
            let f = self.schema.field(name).expect("members are fields");
            set.push(Assignment::new(f.column, member.read(f)?));
        }
        let where_clause = self.by_pk(pk.clone())?;
        if !set.is_empty() {
            let q = UpdateQuery::new(self.schema, set, where_clause);
            self.scoped(crate::sql::update_on(&q, exec.again())).await?;
        }
        Ok(self
            .objects()
            .filter(self.pk.name, pk)
            .first_on(exec.again())
            .await?)
    }

    /// Delete the live row with this key: a soft-delete model stamps its
    /// column. `false` when there is none.
    ///
    /// # Errors
    /// As [`super::DynQuerySet::delete`].
    pub async fn delete(&self, pk: impl Into<SqlValue>, pool: &Pool) -> Result<bool, DynModelError> {
        self.delete_on(pk, pool).await
    }

    /// [`Self::delete`] on an executor that knows its pool.
    ///
    /// # Errors
    /// As [`Self::delete`].
    pub async fn delete_on<E: ReusableExecutor>(
        &self,
        pk: impl Into<SqlValue>,
        mut exec: E,
    ) -> Result<bool, DynModelError> {
        self.check_target(&exec.again())?;
        let where_clause = self.by_pk(pk.into())?;
        let n = match self.schema.soft_delete_column {
            Some(col) => {
                let stamp = Assignment::new(col, SqlValue::DateTime(chrono::Utc::now()));
                let q = UpdateQuery::new(self.schema, vec![stamp], where_clause);
                self.scoped(crate::sql::update_on(&q, exec.again())).await?
            }
            None => {
                let q = DeleteQuery::new(self.schema, where_clause);
                self.scoped(crate::sql::__macro_internals::delete_on(&q, exec.again())).await?
            }
        };
        Ok(n > 0)
    }
}
