//! `CompiledStatement` — the result of writing a query to a specific dialect.

use crate::core::{ModelSchema, SqlValue};

use super::{Dialect, DialectKind, SqlError};

/// A parameterized statement ready to hand to a driver.
///
/// `sql` uses dialect-specific placeholder syntax (e.g. `$1` for Postgres).
/// The params are in placeholder order: `params()[i - 1]` binds `$i`.
/// Built only by a dialect's writer or [`Self::new`], so every bind is
/// one its dialect's driver can take:
///
/// ```compile_fail
/// let _ = rustango::sql::CompiledStatement { sql: String::new(), params: Default::default() };
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledStatement {
    pub sql: String,
    pub(in crate::sql) params: BindParams,
    /// Set by the writer when the result set starts with a model's columns.
    pub(in crate::sql) leading: Option<LeadingColumns>,
}

/// The writer's record that a statement's first result columns are
/// `model`'s fields, in declared order. Only the SELECT writer builds one.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LeadingColumns {
    model: &'static ModelSchema,
}

// `ModelSchema` has no `PartialEq`; the writer copies one `&'static` schema.
impl PartialEq for LeadingColumns {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.model, other.model)
    }
}

impl LeadingColumns {
    pub(in crate::sql) fn new(model: &'static ModelSchema) -> Self {
        Self { model }
    }

    /// Proof that a decoder for `schema` may read by position: its columns
    /// are exactly the leading ones, in order.
    pub(crate) fn by_position(self, schema: &ModelSchema) -> Option<ByPosition> {
        let (lead, own) = (self.model.fields, schema.fields);
        let same =
            lead.len() == own.len() && lead.iter().zip(own).all(|(a, b)| a.column == b.column);
        same.then_some(ByPosition(Types::Unseen))
    }
}

/// Lets a derived decoder read column `i` as its field `i`. Only
/// [`LeadingColumns::by_position`] builds one.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct ByPosition(Types);

/// Whether the column types were checked against the fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(feature = "postgres", feature = "mysql")), allow(dead_code))]
enum Types {
    Unseen,
    /// Every column takes its field's type: cells skip the check.
    Match,
    PerCell,
}

impl ByPosition {
    /// Check the column types once, on the first row. Every row of a
    /// result set shares its column types, so later rows skip the check.
    /// Not on SQLite, which types each value.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    pub(crate) fn settle(&mut self, types_match: impl FnOnce() -> bool) -> Self {
        if self.0 == Types::Unseen {
            self.0 = if types_match() {
                Types::Match
            } else {
                Types::PerCell
            };
        }
        *self
    }

    /// Whether a cell read may skip sqlx's per-cell type check.
    #[must_use]
    pub fn types_checked(self) -> bool {
        self.0 == Types::Match
    }
}

impl CompiledStatement {
    /// A hand-written statement for `d`.
    ///
    /// # Errors
    /// [`SqlError::ValueNotSupportedInDialect`] for a bind `d` cannot take.
    pub fn new(
        d: &dyn Dialect,
        sql: impl Into<String>,
        params: Vec<SqlValue>,
    ) -> Result<Self, SqlError> {
        Ok(Self {
            sql: sql.into(),
            params: BindParams::check(d, params)?,
            leading: None,
        })
    }

    /// The statement whose rows tell the column types of now. On SQLite a
    /// connection keeps those it knew before somebody changed the table, so
    /// there it looks at the catalog first and prepares the statement again.
    pub(crate) fn with_types_of_now(mut self, d: DialectKind) -> Self {
        if d == DialectKind::Sqlite {
            self.sql.insert_str(0, crate::sql::sqlite::LOAD_CATALOG_SQL);
            self.params.anew = true;
        }
        self
    }

    /// A statement whose binds are all text, which every backend takes.
    pub(crate) fn with_text(
        sql: impl Into<String>,
        params: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            sql: sql.into(),
            params: BindParams {
                values: params.into_iter().map(SqlValue::String).collect(),
                temps: Vec::new(),
                anew: false,
            },
            leading: None,
        }
    }

    /// The binds, in placeholder order.
    #[must_use]
    pub fn params(&self) -> &[SqlValue] {
        &self.params.values
    }

    /// Where the model's columns sit in the result set, if the writer knows.
    pub(crate) fn leading_columns(&self) -> Option<LeadingColumns> {
        self.leading
    }

    /// The text and the checked binds, for the executor.
    pub(crate) fn into_parts(self) -> (String, BindParams) {
        (self.sql, self.params)
    }
}

/// Bind values checked against the dialect that will bind them: no raw
/// `List`, and no Postgres-only value off Postgres. Only
/// `BindParams::check` (and the text-only constructor) builds one.
///
/// It also carries the temp tables the statement names, since every path
/// to the driver hands these to a binder: the binder refuses the statement
/// off the [`TempConn`](crate::sql::TempConn) that holds them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BindParams {
    values: Vec<SqlValue>,
    /// Each temp-table reference, repeats kept (MySQL refuses a second).
    temps: Vec<&'static str>,
    /// See [`CompiledStatement::with_types_of_now`].
    anew: bool,
}

impl BindParams {
    /// The one check for compiled and raw statements alike.
    ///
    /// # Errors
    /// [`SqlError::ValueNotSupportedInDialect`] naming the first bind `d`
    /// cannot take.
    pub(crate) fn check(d: &dyn Dialect, values: Vec<SqlValue>) -> Result<Self, SqlError> {
        let pg = d.binds_pg_only_values();
        match values.iter().find_map(|v| unbindable(v, pg)) {
            Some(value) => Err(SqlError::ValueNotSupportedInDialect {
                value,
                dialect: d.name(),
            }),
            None => Ok(Self {
                values,
                temps: Vec::new(),
                anew: false,
            }),
        }
    }

    /// The binds, in placeholder order.
    #[must_use]
    pub fn as_slice(&self) -> &[SqlValue] {
        &self.values
    }

    /// These binds for a statement naming the temp tables `temps`.
    pub(crate) fn naming(mut self, temps: Vec<&'static str>) -> Self {
        self.temps = temps;
        self
    }

    #[cfg(feature = "sqlite")]
    pub(crate) fn is_prepared_anew(&self) -> bool {
        self.anew
    }

    /// The values to bind, once `held` (the running connection's temp
    /// tables) admits every temp table the statement names.
    ///
    /// # Errors
    /// [`TempTableError`](crate::sql::TempTableError) from [`crate::sql::temp::admit`].
    pub(crate) fn into_values(
        self,
        held: &crate::sql::temp::Held,
        reopen: bool,
    ) -> Result<Vec<SqlValue>, crate::sql::TempTableError> {
        crate::sql::temp::admit(&self.temps, held, reopen)?;
        Ok(self.values)
    }
}

/// What a bind arm cannot take, by name: a `List` (the writer expands
/// those), an array of a type Postgres does not bind, or, off Postgres
/// (`pg` false), any Postgres-only value, named even inside a list.
pub(crate) fn unbindable(v: &SqlValue, pg: bool) -> Option<&'static str> {
    if !pg {
        if let Some(kind) = v.pg_only_kind() {
            return Some(kind);
        }
    }
    match v {
        SqlValue::List(_) => Some("list"),
        SqlValue::Array(elems) => {
            // One element type per typed array; NULLs bind as NULL elements.
            // With none typed, no element names the PG type to bind.
            let mut typed = elems.iter().filter(|e| !matches!(e, SqlValue::Null));
            let Some(first) = typed.next() else {
                return (!elems.is_empty()).then_some("all-NULL array");
            };
            if !typed.all(|e| std::mem::discriminant(e) == std::mem::discriminant(first)) {
                return Some("mixed array");
            }
            match first {
                SqlValue::I16(_)
                | SqlValue::I32(_)
                | SqlValue::I64(_)
                | SqlValue::String(_)
                | SqlValue::Bool(_)
                | SqlValue::Uuid(_) => None,
                _ => Some("array element"),
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        CompoundBranch, DistinctMode, FieldSchema, FieldType, OrderItem, SelectQuery, SetOp,
    };
    use crate::sql::{MySql, Postgres, Sqlite};

    const fn schema(table: &'static str, fields: &'static [FieldSchema]) -> ModelSchema {
        let mut s = ModelSchema::new("Item", table);
        s.fields = fields;
        s
    }

    const ITEM: &ModelSchema = &schema(
        "pos_item",
        &[
            FieldSchema::new("id", "id", FieldType::I64),
            FieldSchema::new("a", "a", FieldType::I64),
            FieldSchema::new("b", "b", FieldType::I64),
        ],
    );
    /// Same columns, swapped: a decoder for it must not read `ITEM`'s rows by position.
    const SWAPPED: &ModelSchema = &schema(
        "pos_item",
        &[
            FieldSchema::new("id", "id", FieldType::I64),
            FieldSchema::new("b", "b", FieldType::I64),
            FieldSchema::new("a", "a", FieldType::I64),
        ],
    );

    fn lead(q: &SelectQuery) -> [Option<LeadingColumns>; 3] {
        let dialects: [&dyn Dialect; 3] = [&Postgres, &MySql, &Sqlite];
        dialects.map(|d| d.compile_select(q).expect("compile").leading_columns())
    }

    #[test]
    fn plain_select_leads_with_the_model_columns() {
        let mut q = SelectQuery::new(ITEM);
        q.distinct = Some(DistinctMode::All);
        for l in lead(&q) {
            let l = l.expect("leading columns");
            assert!(l.by_position(ITEM).is_some());
            assert!(l.by_position(SWAPPED).is_none());
        }
    }

    #[test]
    fn projections_and_wrappers_read_by_name() {
        let mut values = SelectQuery::new(ITEM);
        values.projection = Some(vec!["b", "a", "id"]);
        assert_eq!(lead(&values), [None, None, None]);

        // Off PG this is a `SELECT * FROM (… ROW_NUMBER() …)` wrapper.
        let mut on = SelectQuery::new(ITEM);
        on.distinct = Some(DistinctMode::On(vec!["a"]));
        let [pg, my, lite] = lead(&on);
        assert!(pg.is_some());
        assert_eq!((my, lite), (None, None));

        // A branch with its own LIMIT is wrapped in `SELECT * FROM (…)`.
        let mut head = SelectQuery::new(ITEM);
        head.limit = Some(1);
        head.order_by = vec![OrderItem::column("a", false)];
        head.compound = vec![CompoundBranch {
            op: SetOp::Union,
            query: Box::new(SelectQuery::new(ITEM)),
        }];
        assert_eq!(lead(&head), [None, None, None]);
    }
}
