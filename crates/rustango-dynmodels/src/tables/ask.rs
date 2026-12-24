//! A stored query as the ORM's own query: over loaded models to run it, over
//! the engine's places to write it into a view.

use rustango::__dynmodels::{query_slot, table_slot, DdlTarget, StoredQuery};
use rustango::core::joins::aliased;
use rustango::core::{
    funcs, AggregateExpr, AggregateQuery, Expr, GroupExpr, Join, JoinKind, ModelSchema, NullsOrder,
    Op, OrderItem, WhereExpr,
};
use rustango::sql::DialectKind;

use crate::check::MAX_COLUMNS;
use crate::formula::{lower, lower_condition, DynResult, Source};
use crate::join::{ALIASES, MAX_JOINS};
use crate::query::no_plain_use;
use crate::saved::{DynQuerySpec, DynShown, DynSource};
use crate::spec::{DynColumn, DynModelSpec};
use crate::{DynExpr, DynIdent, DynModel};

/// What the SQL calls the tables and their columns.
#[derive(Clone, Copy)]
pub(super) enum Names<'a> {
    /// Places of [`names`]: a new spec leaves nothing in the memory.
    Places,
    /// One model for each of the specs.
    Models(&'a [DynModel]),
}

impl Names<'_> {
    fn model(self, table: usize) -> Option<&'static ModelSchema> {
        match self {
            Self::Places => table_slot(table),
            Self::Models(all) => all.get(table).map(DynModel::schema),
        }
    }

    fn column(self, table: usize, place: usize, c: &DynColumn) -> Option<&'static str> {
        match self {
            Self::Places => query_slot(table, place, c.ty.field_type()),
            Self::Models(all) => Some(all.get(table)?.schema().field(c.name.as_str())?.column),
        }
    }
}

/// A query ready to run or to write.
pub(super) struct Asked {
    pub(super) query: AggregateQuery,
    /// Its columns, as a table would hold them.
    pub(super) outputs: Vec<DynColumn>,
    /// The places in `outputs`, as the database gives them: groups come first.
    pub(super) given: Vec<usize>,
}

/// What the SQL calls the output at `place`. No column has such a name, so the
/// name of an output never hides a column in ORDER BY or HAVING.
pub(super) fn alias(place: usize) -> String {
    format!("__{place}")
}

/// The specs a query reads: its own table, then one for each join.
pub(super) fn specs_of<'s>(
    q: &DynQuerySpec,
    find: impl Fn(&DynIdent) -> Option<&'s DynModelSpec>,
) -> Result<Vec<&'s DynModelSpec>, String> {
    if q.joins.len() > MAX_JOINS {
        return Err(format!("a query joins at most {MAX_JOINS} tables"));
    }
    let one = |t: &DynIdent| {
        let spec = find(t).ok_or_else(|| format!("there is no table `{t}`"))?;
        match &spec.source {
            Some(s) if s.is_view() => Err(format!("`{t}` is a view: read its tables")),
            _ => Ok(spec),
        }
    };
    q.tables().map(one).collect()
}

/// What the tables and columns of `specs` are really called, by their places.
fn names<'s>(specs: &[&'s DynModelSpec]) -> Vec<Vec<&'s str>> {
    let columns = |s: &&'s DynModelSpec| {
        let columns = s.columns.iter().map(|c| c.name.as_str());
        std::iter::once(s.table.as_str()).chain(columns).collect()
    };
    specs.iter().map(columns).collect()
}

struct Output {
    /// For HAVING and ORDER BY.
    sql: Expr,
    is: DynResult,
    total: bool,
}

struct Lowering<'a> {
    q: &'a DynQuerySpec,
    specs: &'a [&'a DynModelSpec],
    names: Names<'a>,
}

impl Lowering<'_> {
    /// Which of the specs the join `name` reads.
    fn table(&self, join: Option<&str>) -> Option<usize> {
        let Some(name) = join else { return Some(0) };
        let at = self.q.joins.iter().position(|j| j.name.as_str() == name)?;
        Some(at + 1)
    }

    fn column(&self, join: Option<&str>, name: &str) -> Option<(usize, usize, &DynColumn)> {
        let table = self.table(join)?;
        let columns = &self.specs[table].columns;
        let place = columns.iter().position(|c| c.name.as_str() == name)?;
        Some((table, place, &columns[place]))
    }

    fn source(&self, join: Option<&str>, name: &str) -> Option<Source> {
        let (table, place, c) = self.column(join, name)?;
        let column = self.names.column(table, place, c)?;
        let sql = match table {
            0 => Expr::Column(column),
            n => aliased(ALIASES[n - 1], column),
        };
        let holds = DynResult::of(c);
        Some(Source { sql, holds })
    }

    /// The same for a person: a secret column is not there.
    #[cfg(feature = "console")]
    fn shown(&self, join: Option<&str>, name: &str) -> Option<Source> {
        let (.., c) = self.column(join, name)?;
        (!c.is_hidden()).then(|| self.source(join, name))?
    }

    /// No name may tell a secret, also not as a filter.
    fn open(&self, e: &DynExpr) -> Result<(), String> {
        let mut why = None;
        e.visit(&mut |join, name| self.see(join, name, &mut why));
        why.map_or(Ok(()), Err)
    }

    fn see(&self, join: Option<&DynIdent>, name: &DynIdent, why: &mut Option<String>) {
        let found = self.column(join.map(DynIdent::as_str), name.as_str());
        if found.is_some_and(|(.., c)| c.is_hidden()) {
            why.get_or_insert_with(|| format!("`{name}` is a secret column"));
        }
    }

    fn joins(&self) -> Result<Vec<Join>, String> {
        let mut out: Vec<Join> = Vec::with_capacity(self.q.joins.len());
        for (i, j) in self.q.joins.iter().enumerate() {
            if self.q.joins[..i].iter().any(|k| k.name == j.name) {
                return Err(format!("two joins are named `{}`", j.name));
            }
            let through = j.through.as_ref().map(DynIdent::as_str);
            let from = self.table(through).filter(|t| *t <= i);
            let from = from.ok_or_else(|| {
                let name = through.unwrap_or_default();
                format!("nothing before `{}` is joined as `{name}`", j.name)
            })?;
            let (_, place, column) = self
                .column(through, j.column.as_str())
                .ok_or_else(|| format!("there is no column `{}`", j.column))?;
            if column
                .references
                .as_ref()
                .is_none_or(|r| r.table != j.table)
            {
                return Err(format!("`{}` does not point to `{}`", j.column, j.table));
            }
            let to = self.specs[i + 1];
            let key = to.columns.iter().position(|c| c.primary_key);
            let key = key.ok_or_else(|| format!("`{}` has no key", j.table))?;
            let names = self.names;
            let lost = || "a table is not loaded".to_owned();
            let model = names.model(i + 1).ok_or_else(lost)?;
            let parent = match from {
                0 => names.model(0).ok_or_else(lost)?.table,
                n => ALIASES[n - 1],
            };
            let own = names.column(from, place, column).ok_or_else(lost)?;
            let key = names
                .column(i + 1, key, &to.columns[key])
                .ok_or_else(lost)?;
            let mut on = vec![WhereExpr::ExprCompare {
                lhs: aliased(ALIASES[i], key),
                op: Op::Eq,
                rhs: aliased(parent, own),
            }];
            if !j.with_deleted {
                on.extend(self.not_deleted(Some(j.name.as_str())));
            }
            // A row that one join lost stays only when the next keeps it too.
            let kind = match j.left {
                true => JoinKind::Left,
                false => JoinKind::Inner,
            };
            out.push(Join::new(model, ALIASES[i], kind, WhereExpr::And(on)));
        }
        Ok(out)
    }

    /// Without the rows the table marks as deleted.
    fn not_deleted(&self, join: Option<&str>) -> Option<WhereExpr> {
        let mark = self.specs[self.table(join)?].soft_delete.as_ref()?;
        Some(WhereExpr::ExprCompare {
            lhs: self.source(join, mark.as_str())?.sql,
            op: Op::IsNull,
            rhs: Expr::Literal(true.into()),
        })
    }

    fn output(&self, value: &DynShown, kind: DialectKind) -> Result<Output, String> {
        let source = |j: Option<&str>, n: &str| self.source(j, n);
        let groups = self.is_grouped();
        let (sql, is, total) = match value {
            DynShown::Value(e) => {
                self.open(e)?;
                // JSON and binary go through as they are.
                let plain = match e {
                    DynExpr::Column(c) => source(None, c.as_str()),
                    DynExpr::Joined { join, column } => {
                        source(Some(join.as_str()), column.as_str())
                    }
                    _ => None,
                };
                let (sql, is) = match plain {
                    Some(s) => (s.sql, s.holds),
                    None => lower(e, &source)?,
                };
                if groups && no_plain_use(is.ty.field_type()) {
                    return Err("JSON or binary data makes no group".to_owned());
                }
                (sql, is, false)
            }
            DynShown::Total { function, of } => {
                let (total, is) = match of {
                    None => function.of_rows()?,
                    Some(e) => {
                        self.open(e)?;
                        let (arg, holds) = lower(e, &source)?;
                        function.of_value(arg, holds)?
                    }
                };
                let sql = Expr::Aggregate(Box::new(total));
                // SQLite adds decimals as floats.
                let sql = match is.decimal {
                    Some(d) => funcs::round_to(sql, i32::try_from(d.places).unwrap_or(0)),
                    None => sql,
                };
                (sql, is, true)
            }
        };
        // Without a cast SQLite compares a calculated value with its own rules.
        let plain = matches!(sql, Expr::Column(_) | Expr::AliasedColumn { .. });
        let sql = match kind {
            DialectKind::Sqlite if !plain => funcs::cast(sql, is.ty.field_type()),
            _ => sql,
        };
        Ok(Output { sql, is, total })
    }

    fn is_grouped(&self) -> bool {
        let total = |v: &DynShown| matches!(v, DynShown::Total { .. });
        self.q.outputs.iter().any(|o| total(&o.value))
    }

    fn run(&self, kind: DialectKind) -> Result<Asked, String> {
        let q = self.q;
        let named = |name: &DynIdent, why: String| format!("`{name}`: {why}");
        if q.outputs.is_empty() {
            return Err("it shows no columns".to_owned());
        }
        if q.outputs.len() > MAX_COLUMNS {
            return Err(format!("it shows more than {MAX_COLUMNS} columns"));
        }
        let joins = self.joins()?;
        let mut cells: Vec<Output> = Vec::with_capacity(q.outputs.len());
        let mut outputs = Vec::with_capacity(q.outputs.len());
        for (i, o) in q.outputs.iter().enumerate() {
            if q.outputs[..i].iter().any(|p| p.name == o.name) {
                return Err(format!("two columns are named `{}`", o.name));
            }
            let cell = self.output(&o.value, kind).map_err(|w| named(&o.name, w))?;
            let mut column = DynColumn::new(o.name.clone(), cell.is.ty);
            column.take_result(cell.is);
            outputs.push(column);
            cells.push(cell);
        }
        let grouped = self.is_grouped();
        if !grouped {
            self.mark_key(&mut outputs);
        }
        let model = self.names.model(0).ok_or("a table is not loaded")?;
        let mut query = AggregateQuery::new(model, Vec::new());
        query.joins = joins;
        let mut given = Vec::with_capacity(cells.len());
        for (i, cell) in cells.iter().enumerate() {
            if grouped && !cell.total {
                let key = GroupExpr::named(alias(i), cell.sql.clone());
                query.group_by_exprs.push(key);
                given.push(i);
            }
        }
        for (i, cell) in cells.iter().enumerate() {
            if !grouped || cell.total {
                // The ORM's form of one value beside others, written as it is.
                let value = AggregateExpr::RelatedAggregate(Box::new(cell.sql.clone()));
                query.aggregates.push((alias(i).into(), value));
                given.push(i);
            }
        }
        let mut only: Vec<WhereExpr> = Vec::new();
        if !q.with_deleted {
            only.extend(self.not_deleted(None));
        }
        if let Some(c) = &q.only {
            let mut why = None;
            c.visit(&mut |join, name| self.see(join, name, &mut why));
            if let Some(why) = why {
                return Err(why);
            }
            let source = |j: Option<&str>, n: &str| self.source(j, n);
            only.push(lower_condition(c, &source).map_err(|w| format!("its filter: {w}"))?);
        }
        query.where_clause = WhereExpr::And(only);
        let shown = |name: &str| q.outputs.iter().position(|o| o.name.as_str() == name);
        if let Some(c) = &q.having {
            if !grouped {
                return Err("`having` filters totals, and it shows none: use a filter".to_owned());
            }
            let source = |join: Option<&str>, name: &str| {
                let cell = &cells[shown(name).filter(|_| join.is_none())?];
                let (sql, holds) = (cell.sql.clone(), cell.is);
                Some(Source { sql, holds })
            };
            let having = lower_condition(c, &source).map_err(|w| format!("its `having`: {w}"))?;
            query.having = Some(having);
        }
        for (i, o) in q.order.iter().enumerate() {
            if q.order[..i].iter().any(|p| p.name == o.name) {
                return Err(format!("it is ordered by `{}` twice", o.name));
            }
            let at = shown(o.name.as_str());
            let at =
                at.ok_or_else(|| format!("it is ordered by `{}`, which it does not show", o.name))?;
            if no_plain_use(cells[at].is.ty.field_type()) {
                return Err(format!("`{}` has no order", o.name));
            }
            query.order_by.push(OrderItem::Expr {
                expr: cells[at].sql.clone(),
                desc: o.desc,
                // Empty counts as the smallest value everywhere.
                nulls: if o.desc {
                    NullsOrder::Last
                } else {
                    NullsOrder::First
                },
            });
        }
        if q.limit.is_some() && q.order.is_empty() {
            return Err("a limit needs an order, or each read may give other rows".to_owned());
        }
        if q.limit == Some(0) {
            return Err("a limit of 0 shows nothing".to_owned());
        }
        query.limit = q.limit.map(i64::from);
        Ok(Asked {
            query,
            outputs,
            given,
        })
    }

    /// A join never doubles a row, so the key of the table names one row here too.
    fn mark_key(&self, outputs: &mut [DynColumn]) {
        let key = self.specs[0].key();
        let is_key = |v: &DynShown| match v {
            DynShown::Value(DynExpr::Column(c)) => key.is_some_and(|k| k.name == *c),
            _ => false,
        };
        let at = self.q.outputs.iter().position(|o| is_key(&o.value));
        if let Some(c) = at.map(|i| &mut outputs[i]) {
            c.primary_key = true;
            c.nullable = false;
        }
    }
}

/// `q` over `specs`, from [`specs_of`].
pub(super) fn ask(
    q: &DynQuerySpec,
    specs: &[&DynModelSpec],
    names: Names<'_>,
    kind: DialectKind,
) -> Result<Asked, String> {
    Lowering { q, specs, names }.run(kind)
}

/// What `source` makes of the ready tables `find` knows, as the spec of `table`.
pub(super) fn answer_spec<'s>(
    table: &DynIdent,
    source: &DynSource,
    find: impl Fn(&DynIdent) -> Option<&'s DynModelSpec>,
    kind: DialectKind,
) -> Result<DynModelSpec, String> {
    let q = source.query().ok_or("old rows have no query")?;
    if q.tables().any(|t| t == table) {
        return Err("it cannot read itself".to_owned());
    }
    let mut columns = ask(q, &specs_of(q, find)?, Names::Places, kind)?.outputs;
    if !source.is_view() {
        if columns.iter().any(|c| c.name.as_str() == "id") {
            return Err(
                "`id` is the key of a summary table: name that column another way".to_owned(),
            );
        }
        for c in &mut columns {
            c.primary_key = false;
            c.nullable = true;
        }
        let id = DynIdent::column("id").map_err(|e| e.to_string())?;
        columns.insert(0, DynColumn::id(id));
    }
    let mut spec = DynModelSpec::new(table.clone(), columns);
    spec.source = Some(source.clone());
    Ok(spec)
}

/// The SQL of `q` as a view.
pub(super) fn view_query<'s>(
    target: &DdlTarget,
    q: &DynQuerySpec,
    find: impl Fn(&DynIdent) -> Option<&'s DynModelSpec>,
) -> Result<StoredQuery, String> {
    let specs = specs_of(q, find)?;
    let asked = ask(q, &specs, Names::Places, target.kind())?;
    let columns = asked
        .given
        .iter()
        .map(|i| asked.outputs[*i].name.to_string());
    target.query(&asked.query, &names(&specs), columns.collect())
}

/// Whether a piece of a formula fits the tables `q` reads so far; a form asks
/// it before the query is whole. A secret column is not there, for a person.
#[cfg(feature = "console")]
pub(crate) fn fits(
    q: &DynQuerySpec,
    known: &[DynModelSpec],
    piece: crate::text::Asked<'_>,
) -> Result<(), String> {
    let specs = specs_of(q, |t| known.iter().find(|s| s.table == *t))?;
    let names = Names::Places;
    let specs = &specs[..];
    let one = Lowering { q, specs, names };
    let source = |j: Option<&str>, n: &str| one.shown(j, n);
    match piece {
        crate::text::Asked::Value(e) => lower(e, &source).map(drop),
        crate::text::Asked::Test(c) => lower_condition(c, &source).map(drop),
    }
}

/// The type of `e`, also of a column no formula takes.
#[cfg(feature = "console")]
pub(crate) fn type_of(
    q: &DynQuerySpec,
    known: &[DynModelSpec],
    e: &DynExpr,
) -> Option<crate::DynType> {
    let specs = specs_of(q, |t| known.iter().find(|s| s.table == *t)).ok()?;
    let names = Names::Places;
    let specs = &specs[..];
    let one = Lowering { q, specs, names };
    let source = |j: Option<&str>, n: &str| one.shown(j, n);
    let is = match e {
        DynExpr::Column(c) => one.shown(None, c.as_str())?.holds,
        DynExpr::Joined { join, column } => one.shown(Some(join.as_str()), column.as_str())?.holds,
        e => lower(e, &source).ok()?.1,
    };
    Some(is.ty)
}
