//! Totals over a [`DynQuerySet`]'s rows, for the whole set or per group.
//! It fills core's `AggregateQuery`, so the dialect writers make the SQL.

use std::borrow::Cow;
use std::collections::HashMap;

use super::join::{self, Joined, Place};
use super::model::Refused;
use super::query::{no_plain_use, Unbound};
use super::{DynIdent, DynModel, DynModelError, DynQuerySet, TotalsError};
#[cfg(feature = "tables")]
use super::{DynResult, DynType};
use rustango::__dynmodels as seam;
use rustango::core::{
    AggFunc, AggregateExpr, AggregateQuery, Expr, FieldType, GroupExpr, NullsOrder, Op, OrderItem,
    QueryError, SqlValue, WhereExpr,
};
use rustango::sql::sqlx::Error as SqlxError;
use rustango::sql::{ExecError, Pool, SqlExecutor};

/// The totals a runtime model takes, for [`DynAggregateBuilder::annotate`](super::DynAggregateBuilder::annotate).
pub mod aggregates {
    use super::{DynAggregate, DynTotal};

    fn of(func: DynTotal, column: impl Into<String>) -> DynAggregate {
        DynAggregate {
            func,
            column: Some(column.into()),
        }
    }

    /// The number of rows.
    #[must_use]
    pub fn count_all() -> DynAggregate {
        DynAggregate {
            func: DynTotal::Count,
            column: None,
        }
    }

    /// The number of rows where `column` is not NULL.
    #[must_use]
    pub fn count(column: impl Into<String>) -> DynAggregate {
        of(DynTotal::Count, column)
    }

    /// The number of different values in `column`, NULL left out.
    #[must_use]
    pub fn count_distinct(column: impl Into<String>) -> DynAggregate {
        of(DynTotal::CountDistinct, column)
    }

    /// The sum of a number column.
    #[must_use]
    pub fn sum(column: impl Into<String>) -> DynAggregate {
        of(DynTotal::Sum, column)
    }

    /// The average of a number column, always an `F64`.
    #[must_use]
    pub fn avg(column: impl Into<String>) -> DynAggregate {
        of(DynTotal::Avg, column)
    }

    /// The largest value; not for a bool or a UUID column.
    #[must_use]
    pub fn max(column: impl Into<String>) -> DynAggregate {
        of(DynTotal::Max, column)
    }

    /// The smallest value; not for a bool or a UUID column.
    #[must_use]
    pub fn min(column: impl Into<String>) -> DynAggregate {
        of(DynTotal::Min, column)
    }
}

/// One total, made by a function of [`aggregates`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynAggregate {
    func: DynTotal,
    /// `None` only for `count_all`.
    column: Option<String>,
}

/// What a total of a stored query calculates; see [`aggregates`] for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynTotal {
    Count,
    CountDistinct,
    Sum,
    Avg,
    Max,
    Min,
}

#[cfg(feature = "tables")]
impl DynTotal {
    /// Of whole rows.
    pub(crate) fn of_rows(self) -> Result<(AggregateExpr, DynResult), String> {
        match self {
            Self::Count => Ok((AggregateExpr::CountAll, DynResult::plain(DynType::I64))),
            _ => Err("it needs a value: only `count` counts rows".to_owned()),
        }
    }

    /// Of `arg`, which `holds` a type.
    pub(crate) fn of_value(
        self,
        arg: Expr,
        holds: DynResult,
    ) -> Result<(AggregateExpr, DynResult), String> {
        if !self.takes(holds.ty.field_type()) {
            return Err(format!("this total does not take {}", holds.kind()));
        }
        let is = match self {
            Self::Count | Self::CountDistinct => DynResult::plain(DynType::I64),
            Self::Avg => DynResult::plain(DynType::F64),
            Self::Sum => holds.summed(),
            Self::Max | Self::Min => holds,
        };
        Ok((self.over(arg), is))
    }
}

impl DynTotal {
    /// The column types this takes, the same on every backend.
    fn takes(self, ty: FieldType) -> bool {
        use FieldType as T;
        match self {
            Self::Count => true,
            Self::CountDistinct => !no_plain_use(ty),
            Self::Sum | Self::Avg => {
                matches!(ty, T::I16 | T::I32 | T::I64 | T::F32 | T::F64 | T::Decimal)
            }
            // PostgreSQL has no max() of a boolean or a uuid.
            Self::Max | Self::Min => !no_plain_use(ty) && !matches!(ty, T::Bool | T::Uuid),
        }
    }

    /// The type of the total over a column of type `ty`.
    fn gives(self, ty: FieldType) -> FieldType {
        match self {
            Self::Count | Self::CountDistinct => FieldType::I64,
            Self::Avg => FieldType::F64,
            Self::Sum | Self::Max | Self::Min => widest(ty),
        }
    }

    fn over(self, arg: Expr) -> AggregateExpr {
        let func = match self {
            Self::CountDistinct => return AggregateExpr::distinct(AggFunc::Count, arg),
            Self::Count => AggFunc::Count,
            Self::Sum => AggFunc::Sum,
            Self::Avg => AggFunc::Avg,
            Self::Max => AggFunc::Max,
            Self::Min => AggFunc::Min,
        };
        AggregateExpr::over(func, arg)
    }
}

/// SQLite has one integer and one float width, so every backend gives those.
fn widest(ty: FieldType) -> FieldType {
    match ty {
        FieldType::I16 | FieldType::I32 => FieldType::I64,
        FieldType::F32 => FieldType::F64,
        ty => ty,
    }
}

/// Totals over a queryset's rows, from [`DynQuerySet::aggregate`] or
/// [`DynQuerySet::values`]. A wrong name or type is reported by
/// [`Self::compile`] and [`Self::fetch`], before any SQL runs.
#[derive(Debug, Clone)]
pub struct DynAggregateBuilder {
    rows: DynQuerySet,
    /// `None` is one total row; an empty list is refused.
    group: Option<Vec<String>>,
    /// A name, a value of the row, and its type: read beside the group.
    beside: Vec<(String, Expr, FieldType)>,
    totals: Vec<(String, DynAggregate)>,
    having: Vec<(String, Op, SqlValue)>,
    order: Vec<(String, bool)>,
    limit: Option<i64>,
    offset: Option<i64>,
}

impl DynQuerySet {
    /// Totals over every matching row: one result row.
    #[must_use]
    pub fn aggregate(self) -> DynAggregateBuilder {
        DynAggregateBuilder {
            rows: self,
            group: None,
            beside: Vec::new(),
            totals: Vec::new(),
            having: Vec::new(),
            order: Vec::new(),
            limit: None,
            offset: None,
        }
    }

    /// Totals per group: one result row for each different mix of `columns`.
    #[must_use]
    pub fn values(self, columns: &[&str]) -> DynAggregateBuilder {
        let mut b = self.aggregate();
        b.group = Some(columns.iter().map(|&c| c.to_owned()).collect());
        b
    }
}

impl DynAggregateBuilder {
    /// Group by one more column.
    #[must_use]
    pub fn group_by(mut self, column: &str) -> Self {
        self.group
            .get_or_insert_with(Vec::new)
            .push(column.to_owned());
        self
    }

    /// Read `value` too, which depends on the group alone: a formula beside
    /// the key.
    #[cfg(feature = "console")]
    pub(crate) fn beside(mut self, alias: &str, value: Expr, ty: FieldType) -> Self {
        self.beside.push((alias.to_owned(), value, ty));
        self
    }

    /// Add the total `total`, named `alias` in each result row.
    #[must_use]
    pub fn annotate(mut self, alias: impl Into<String>, total: DynAggregate) -> Self {
        self.totals.push((alias.into(), total));
        self
    }

    /// Keep the groups whose total `alias` matches. Every call must match.
    #[must_use]
    pub fn having(mut self, alias: &str, op: Op, value: impl Into<SqlValue>) -> Self {
        self.having.push((alias.to_owned(), op, value.into()));
        self
    }

    /// Order by `(alias or group column, descending)` keys. NULL counts as
    /// the smallest value on every backend. Without this, an order of the
    /// queryset sorts the result; one the result has no column for is an
    /// error, unless a limit or offset there used it.
    #[must_use]
    pub fn order_by(mut self, keys: &[(&str, bool)]) -> Self {
        let keys = keys.iter().map(|&(key, desc)| (key.to_owned(), desc));
        self.order.extend(keys);
        self
    }

    /// At most `n` result rows.
    #[must_use]
    pub fn limit(mut self, n: i64) -> Self {
        self.limit = Some(n);
        self
    }

    /// Skip the first `n` result rows.
    #[must_use]
    pub fn offset(mut self, n: i64) -> Self {
        self.offset = Some(n);
        self
    }

    /// The query this runs. Its totals have internal names, not yours.
    ///
    /// # Errors
    /// Those of [`DynQuerySet::compile`]; an unknown, secret or unfit
    /// column; [`DynModelError::Totals`] for a bad alias, key or `having`.
    pub fn compile(self) -> Result<AggregateQuery, DynModelError> {
        Ok(self.plan()?.0)
    }

    /// One map per result row: the group columns and the aliases.
    ///
    /// # Errors
    /// [`DynModelError::WrongTarget`] off the model's pool, those of
    /// [`Self::compile`], a driver error, or a total that cannot be read.
    pub async fn fetch(self, pool: &Pool) -> Result<Vec<HashMap<String, SqlValue>>, DynModelError> {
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
    ) -> Result<Vec<HashMap<String, SqlValue>>, DynModelError> {
        let run = self.rows.model.on(exec)?;
        let (query, cells) = self.plan()?;
        let rows = run.aggregate(&query).await;
        let rows = rows.map_err(|e| under_alias(e, &cells))?;
        rows.into_iter().map(|row| read(row, &cells)).collect()
    }

    fn plan(self) -> Result<(AggregateQuery, Vec<Cell>), DynModelError> {
        let refuse = |table: &str, why| DynModelError::Totals {
            table: table.to_owned(),
            why,
        };
        if self.rows.distinct {
            return Err(refuse(self.rows.model.table(), TotalsError::Distinct));
        }
        let secrets = self.rows.secrets;
        let rows = self.rows.clone();
        // The totals name their own columns.
        let c = self.rows.columns_of_totals().compile_parts()?;
        let (select, model, joins) = (c.select, c.model, c.joins);
        let find = |name: &str, takes: &dyn Fn(FieldType) -> bool| {
            column(&model, &joins, secrets, name, takes)
        };
        // Rows cut short are counted from a list, which has no joined columns.
        let cut = select.limit.is_some() || select.offset.is_some() || select.search.is_some();
        // A negative limit or offset is the error a queryset gives.
        let mut slice = seam::queryset::<Unbound>(model.schema());
        if let Some(n) = self.limit {
            slice = slice.limit(n);
        }
        if let Some(n) = self.offset {
            slice = slice.offset(n);
        }
        slice.compile()?;

        let refuse = |why| refuse(model.table(), why);
        if self.group.as_ref().is_some_and(Vec::is_empty) {
            return Err(refuse(TotalsError::NoGroupColumn));
        }
        if self.totals.is_empty() {
            return Err(refuse(TotalsError::NoTotal));
        }
        let mut cells: Vec<Cell> = Vec::new();
        for name in self.group.unwrap_or_default() {
            let place = find(&name, &|ty| !no_plain_use(ty))?;
            let f = place.field();
            let key = match place {
                Place::Own(_) => Cow::Borrowed(f.column),
                Place::Joined(..) => format!("__key{}", cells.len()).into(),
            };
            cells.push(Cell {
                key,
                name,
                ty: widest(f.ty),
                expr: place.expr(),
            });
        }
        let group_by = cells.iter().filter_map(|c| match c.expr {
            Expr::Column(column) => Some(column),
            _ => None,
        });
        let group_by: Vec<&'static str> = group_by.collect();
        for (name, expr, ty) in self.beside {
            let key = format!("__key{}", cells.len()).into();
            cells.push(Cell {
                key,
                name,
                ty: widest(ty),
                expr,
            });
        }
        let joined = cells.iter().filter(|c| !matches!(c.expr, Expr::Column(_)));
        let joined = joined.map(|c| GroupExpr::named(c.key.clone(), c.expr.clone()));
        let group_by_exprs: Vec<GroupExpr> = joined.collect();
        let mut aggregates = Vec::with_capacity(self.totals.len());
        for (i, (alias, total)) in self.totals.into_iter().enumerate() {
            DynIdent::parse("alias", alias.clone())?;
            let (expr, ty) = match total.column {
                None => (AggregateExpr::Count(None), FieldType::I64),
                Some(c) => {
                    let place = find(&c, &|ty| total.func.takes(ty))?;
                    (
                        total.func.over(place.expr()),
                        total.func.gives(place.field().ty),
                    )
                }
            };
            // An alias equal to a column could shadow it, and no column has `__`.
            let key: Cow<'static, str> = format!("__agg{i}").into();
            cells.push(Cell {
                key: key.clone(),
                name: alias,
                ty,
                expr: Expr::Aggregate(Box::new(expr.clone())),
            });
            aggregates.push((key, expr));
        }
        for (i, c) in cells.iter().enumerate() {
            if cells[..i].iter().any(|d| d.name == c.name) {
                let name = c.name.clone();
                return Err(refuse(TotalsError::DuplicateName { name }));
            }
        }

        let plain = joins.is_empty() && group_by_exprs.is_empty();
        let mut query = if plain || cut {
            let of_joined = |e: &AggregateExpr| matches!(e, AggregateExpr::Agg { arg, .. } if matches!(**arg, Expr::AliasedColumn { .. }));
            if !group_by_exprs.is_empty() || aggregates.iter().any(|(_, e)| of_joined(e)) {
                let why = "totals of a joined column take no limit, offset or search before them";
                return Err(Refused::Join {
                    table: model.table().to_owned(),
                    why: why.to_owned(),
                }
                .into());
            }
            AggregateQuery::over_select(select, aggregates)
        } else {
            let mut query = AggregateQuery::new(select.model, aggregates);
            query.joins = select.joins;
            query.where_clause = select.where_clause;
            query
        };
        query.group_by = group_by;
        query.group_by_exprs = group_by_exprs;
        query.limit = self.limit;
        query.offset = self.offset;
        for (key, desc) in self.order {
            let Some(cell) = cells.iter().find(|c| c.name == key) else {
                return Err(refuse(TotalsError::UnknownOrderKey { key }));
            };
            let item = OrderItem::expr_with_nulls(cell.expr.clone(), desc, nulls_of(desc));
            query.order_by.push(item);
        }
        if query.order_by.is_empty() {
            let carried = rows.order_over(&query).map_err(|e| match e {
                QueryError::OrderNotInResult { column, .. } => {
                    let key = name_of(&model, &joins, column);
                    refuse(TotalsError::UnknownOrderKey { key })
                }
                e => Refused::Query(e).into(),
            })?;
            query.order_by = carried.into_iter().map(nulls_smallest).collect();
        }
        for (alias, op, value) in self.having {
            let total = |c: &&Cell| c.name == alias && matches!(c.expr, Expr::Aggregate(_));
            let Some(cell) = cells.iter().find(total) else {
                return Err(refuse(TotalsError::UnknownAlias { alias }));
            };
            let Some(value) = having_value(op, value, cell.ty) else {
                let total = cell.ty;
                return Err(refuse(TotalsError::Having { alias, op, total }));
            };
            query
                .having
                .get_or_insert_with(|| WhereExpr::And(Vec::new()))
                .push_and(WhereExpr::ExprCompare {
                    lhs: cell.expr.clone(),
                    op,
                    rhs: Expr::Literal(value),
                });
        }
        Ok((query, cells))
    }
}

/// The backends put NULL in different places, so name one.
fn nulls_of(desc: bool) -> NullsOrder {
    if desc {
        NullsOrder::Last
    } else {
        NullsOrder::First
    }
}

fn nulls_smallest(mut item: OrderItem) -> OrderItem {
    if let OrderItem::Column { desc, nulls, .. } | OrderItem::Expr { desc, nulls, .. } = &mut item {
        *nulls = nulls_of(*desc);
    }
    item
}

/// `column`, or `alias.column` of a join, as the caller names it.
fn name_of(model: &DynModel, joins: &[Joined], column: String) -> String {
    let named = |m: &DynModel, c: &str| m.schema().field_by_column(c).map(|f| f.name);
    let found = match column.split_once('.') {
        None => named(model, &column).map(str::to_owned),
        Some((alias, c)) => joins
            .iter()
            .find(|j| j.alias == alias)
            .and_then(|j| Some(format!("{}.{}", j.name, named(&j.model, c)?))),
    };
    found.unwrap_or(column)
}

/// One column of the result.
struct Cell {
    /// Its name in the SQL.
    key: Cow<'static, str>,
    /// Its name for the caller.
    name: String,
    ty: FieldType,
    expr: Expr,
}

impl Cell {
    fn unreadable(&self) -> DynModelError {
        ExecError::Driver(SqlxError::ColumnDecode {
            index: format!("{:?}", self.name),
            source: format!("the value is not a {}", self.ty).into(),
        })
        .into()
    }
}

/// `name`'s field, when a total may read it and `takes` its type.
fn column<'q>(
    model: &DynModel,
    joins: &'q [Joined],
    secrets: bool,
    name: &str,
    takes: &dyn Fn(FieldType) -> bool,
) -> Result<Place<'q>, DynModelError> {
    let place = join::place(model, joins, name)?;
    let f = place.field();
    let field = name.to_owned();
    if f.is_credential() && !secrets {
        let table = match place {
            Place::Own(_) => model.table(),
            Place::Joined(j, _) => j.model.table(),
        }
        .to_owned();
        return Err(Refused::Credential { table, field }.into());
    }
    if !takes(f.ty) {
        return Err(Refused::NotFilterable { field }.into());
    }
    Ok(place)
}

/// `v` as a value of type `ty`, a [`widest`] one; `None` when it is no such
/// value. The backends return and take numbers of different widths.
#[allow(clippy::cast_precision_loss)]
fn as_type(v: SqlValue, ty: FieldType) -> Option<SqlValue> {
    use FieldType as T;
    use SqlValue as V;
    if v.field_type() == Some(ty) {
        return Some(v);
    }
    let int = match v {
        V::I16(n) => Some(i64::from(n)),
        V::I32(n) => Some(i64::from(n)),
        V::I64(n) => Some(n),
        _ => None,
    };
    match (ty, int, v) {
        (T::I64, Some(n), _) => Some(V::I64(n)),
        (T::F64, Some(n), _) => Some(V::F64(n as f64)),
        (T::Decimal, Some(n), _) => Some(V::Decimal(n.into())),
        (T::F64, _, V::F32(x)) => Some(V::F64(x.into())),
        (T::F64, _, V::Decimal(d)) => d.to_string().parse().ok().map(V::F64),
        _ => None,
    }
}

/// The value `op` compares a total of type `ty` with; `None` when it does not fit.
fn having_value(op: Op, value: SqlValue, ty: FieldType) -> Option<SqlValue> {
    let one = |v| as_type(v, ty);
    match (op, value) {
        (Op::IsNull, v @ SqlValue::Bool(_)) => Some(v),
        (Op::Eq | Op::Ne | Op::Lt | Op::Lte | Op::Gt | Op::Gte, v) => one(v),
        (Op::Like | Op::NotLike | Op::ILike | Op::NotILike, v) if ty == FieldType::String => one(v),
        (Op::In | Op::NotIn, SqlValue::List(vs)) => vs
            .into_iter()
            .map(one)
            .collect::<Option<_>>()
            .map(SqlValue::List),
        (Op::Between | Op::NotBetween, SqlValue::List(vs)) if vs.len() == 2 => vs
            .into_iter()
            .map(one)
            .collect::<Option<_>>()
            .map(SqlValue::List),
        _ => None,
    }
}

/// A result row under the caller's names, each value in its declared type.
fn read(
    mut row: HashMap<String, SqlValue>,
    cells: &[Cell],
) -> Result<HashMap<String, SqlValue>, DynModelError> {
    let value = |c: &Cell| {
        let v = row
            .remove(c.key.as_ref())
            .ok_or_else(|| ExecError::Driver(SqlxError::ColumnNotFound(c.name.clone())))?;
        if v == SqlValue::Null {
            return Ok((c.name.clone(), v));
        }
        let v = as_type(v, c.ty);
        Ok((c.name.clone(), v.ok_or_else(|| c.unreadable())?))
    };
    cells.iter().map(value).collect()
}

/// A decode error that names the caller's alias, not the internal one.
fn under_alias(e: ExecError, cells: &[Cell]) -> ExecError {
    match e {
        ExecError::Driver(SqlxError::ColumnDecode { index, source }) => {
            let cell = cells.iter().find(|c| format!("{:?}", c.key) == index);
            let index = cell.map_or(index, |c| format!("{:?}", c.name));
            ExecError::Driver(SqlxError::ColumnDecode { index, source })
        }
        e => e,
    }
}
