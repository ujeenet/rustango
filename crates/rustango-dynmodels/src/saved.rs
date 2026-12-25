//! A question over runtime tables as data. A view answers it when it is read;
//! a summary table keeps the answer until its next refresh.

use super::aggregate::DynTotal;
use super::expr::{DynCondition, DynExpr};
use super::DynIdent;

/// What a query reads and gives. No SQL text can be given; the ORM writes it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynQuerySpec {
    pub from: DynIdent,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joins: Vec<DynJoin>,
    /// Its columns. With a total among them, the others are what it groups by.
    pub outputs: Vec<DynOutput>,
    /// Which rows count.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub only: Option<DynCondition>,
    /// Which groups stay, asked of the outputs by their names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub having: Option<DynCondition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<DynOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Count the deleted rows of `from` too, where the table marks them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub with_deleted: bool,
}

/// One relation a query follows, from a row to the row it points to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynJoin {
    /// What formulas call it: `customer`, for `customer.city`.
    pub name: DynIdent,
    /// The column with the relation.
    pub column: DynIdent,
    /// The table it points to.
    pub table: DynIdent,
    /// The join before that has the column; the query's own table without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<DynIdent>,
    /// Keep the rows that point to nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
    /// Follow it to a deleted row too; without it, that row is not there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub with_deleted: bool,
}

impl DynJoin {
    /// Follow `column` to `table`; the query calls that row `name`.
    #[must_use]
    pub fn new(name: DynIdent, column: DynIdent, table: DynIdent) -> Self {
        Self {
            name,
            column,
            table,
            through: None,
            left: false,
            with_deleted: false,
        }
    }

    /// The column is one of the join `name`, not of the query's own table.
    #[must_use]
    pub fn through(mut self, name: DynIdent) -> Self {
        self.through = Some(name);
        self
    }

    /// Keep the rows that point to nothing, with empty values.
    #[must_use]
    pub fn left(mut self) -> Self {
        self.left = true;
        self
    }

    /// Follow the relation to a deleted row too.
    #[must_use]
    pub fn with_deleted(mut self) -> Self {
        self.with_deleted = true;
        self
    }
}

/// One column of the answer.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynOutput {
    pub name: DynIdent,
    pub value: DynShown,
}

/// What an output shows.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynShown {
    /// A column or a formula. Beside a total it is what the rows are grouped by.
    Value(DynExpr),
    Total {
        function: DynTotal,
        /// `None` counts the rows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<DynExpr>,
    },
}

/// The answer's order, by one of its columns.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DynOrder {
    pub name: DynIdent,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub desc: bool,
}

impl DynQuerySpec {
    #[must_use]
    pub fn new(from: DynIdent) -> Self {
        Self {
            from,
            joins: Vec::new(),
            outputs: Vec::new(),
            only: None,
            having: None,
            order: Vec::new(),
            limit: None,
            with_deleted: false,
        }
    }

    #[must_use]
    pub fn join(mut self, join: DynJoin) -> Self {
        self.joins.push(join);
        self
    }

    /// Show `value` as the column `name`.
    #[must_use]
    pub fn show(mut self, name: DynIdent, value: DynExpr) -> Self {
        let value = DynShown::Value(value);
        self.outputs.push(DynOutput { name, value });
        self
    }

    /// Show one total for each group as the column `name`.
    #[must_use]
    pub fn total(mut self, name: DynIdent, function: DynTotal, of: DynExpr) -> Self {
        let of = Some(of);
        let value = DynShown::Total { function, of };
        self.outputs.push(DynOutput { name, value });
        self
    }

    /// Show how many rows each group has as the column `name`.
    #[must_use]
    pub fn count(mut self, name: DynIdent) -> Self {
        let function = DynTotal::Count;
        let value = DynShown::Total { function, of: None };
        self.outputs.push(DynOutput { name, value });
        self
    }

    /// Only the rows that match; with an earlier call, both must.
    #[must_use]
    pub fn only(mut self, condition: DynCondition) -> Self {
        self.only = Some(both(self.only.take(), condition));
        self
    }

    /// Only the groups that match, asked by the names of the outputs:
    /// `total > 100`. With an earlier call, both must.
    #[must_use]
    pub fn having(mut self, condition: DynCondition) -> Self {
        self.having = Some(both(self.having.take(), condition));
        self
    }

    #[must_use]
    pub fn order_by(mut self, name: DynIdent, desc: bool) -> Self {
        self.order.push(DynOrder { name, desc });
        self
    }

    /// The first `n` rows of its order.
    #[must_use]
    pub fn limit(mut self, n: u32) -> Self {
        self.limit = Some(n);
        self
    }

    /// Count the deleted rows of its own table too. A joined table has
    /// [`DynJoin::with_deleted`].
    #[must_use]
    pub fn with_deleted(mut self) -> Self {
        self.with_deleted = true;
        self
    }

    /// Every table it reads, its own first; one may be there twice.
    pub fn tables(&self) -> impl Iterator<Item = &DynIdent> {
        std::iter::once(&self.from).chain(self.joins.iter().map(|j| &j.table))
    }
}

fn both(before: Option<DynCondition>, more: DynCondition) -> DynCondition {
    match before {
        None => more,
        Some(DynCondition::And(mut all)) => {
            all.push(more);
            DynCondition::And(all)
        }
        Some(one) => DynCondition::And(vec![one, more]),
    }
}

/// Where the rows of a table come from that nobody writes to. A plain table has none.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynSource {
    /// Asked each time it is read.
    View(DynQuerySpec),
    /// Asked by a refresh, which keeps the answer in the table.
    Summary(DynQuerySpec),
    /// The rows of this table as they were before each update and delete.
    OldRows(DynIdent),
}

impl DynSource {
    /// `None` for old rows.
    #[must_use]
    pub fn query(&self) -> Option<&DynQuerySpec> {
        match self {
            Self::View(q) | Self::Summary(q) => Some(q),
            Self::OldRows(_) => None,
        }
    }

    #[must_use]
    pub fn is_view(&self) -> bool {
        matches!(self, Self::View(_))
    }
}

#[cfg(any(feature = "tables", feature = "admin", feature = "tenancy"))]
impl DynSource {
    /// Every table it reads; one may be there twice.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn tables(&self) -> Vec<&DynIdent> {
        match self {
            Self::View(q) | Self::Summary(q) => q.tables().collect(),
            Self::OldRows(of) => vec![of],
        }
    }

    pub(crate) fn query_mut(&mut self) -> Option<&mut DynQuerySpec> {
        match self {
            Self::View(q) | Self::Summary(q) => Some(q),
            Self::OldRows(_) => None,
        }
    }
}

#[cfg(any(feature = "tables", feature = "admin", feature = "tenancy"))]
impl DynQuerySpec {
    /// The table behind the name of a join; its own without one.
    fn table_of(&self, join: Option<&DynIdent>) -> Option<&DynIdent> {
        let Some(name) = join else {
            return Some(&self.from);
        };
        let join = self.joins.iter().find(|j| j.name == *name)?;
        Some(&join.table)
    }

    /// Whether it names `column` of `table`.
    #[cfg(feature = "tables")]
    pub(crate) fn reads(&self, table: &DynIdent, column: &DynIdent) -> bool {
        let mut found = false;
        self.visit(&mut |t, name| found |= name == column && t == table);
        found
    }

    /// Show `see` every part of every formula in it.
    #[cfg(feature = "tables")]
    pub(crate) fn each<'e>(&'e self, see: &mut dyn FnMut(&'e DynExpr)) {
        for o in &self.outputs {
            match &o.value {
                DynShown::Value(e) | DynShown::Total { of: Some(e), .. } => e.each(see),
                DynShown::Total { of: None, .. } => {}
            }
        }
        for c in self.only.iter().chain(&self.having) {
            c.each(see);
        }
    }

    #[cfg(feature = "tables")]
    pub(crate) fn each_mut(&mut self, see: &mut dyn FnMut(&mut DynExpr)) {
        for o in &mut self.outputs {
            match &mut o.value {
                DynShown::Value(e) | DynShown::Total { of: Some(e), .. } => e.each_mut(see),
                DynShown::Total { of: None, .. } => {}
            }
        }
        for c in self.only.iter_mut().chain(&mut self.having) {
            c.each_mut(see);
        }
    }

    /// Every column it names, with its table.
    #[cfg(feature = "tables")]
    pub(crate) fn visit(&self, on: &mut dyn FnMut(&DynIdent, &DynIdent)) {
        let mut see = |join: Option<&DynIdent>, name: &DynIdent| {
            if let Some(table) = self.table_of(join) {
                on(table, name);
            }
        };
        for j in &self.joins {
            see(j.through.as_ref(), &j.column);
        }
        for o in &self.outputs {
            match &o.value {
                DynShown::Value(e) | DynShown::Total { of: Some(e), .. } => e.visit(&mut see),
                DynShown::Total { of: None, .. } => {}
            }
        }
        if let Some(c) = &self.only {
            c.visit(&mut see);
        }
    }

    /// Without what reads a column that `hidden` tells of: outputs, filters, and
    /// joins with all that goes through them.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn without(&self, hidden: &dyn Fn(&DynIdent, &DynIdent) -> bool) -> Self {
        let mut out = self.clone();
        let mut lost: Vec<&DynIdent> = Vec::new();
        for j in &self.joins {
            let of = self.table_of(j.through.as_ref());
            let through = j.through.as_ref().is_some_and(|t| lost.contains(&t));
            if through || of.is_some_and(|t| hidden(t, &j.column)) {
                lost.push(&j.name);
            }
        }
        out.joins.retain(|j| !lost.contains(&&j.name));
        let reads = |join: Option<&DynIdent>, name: &DynIdent| {
            join.is_some_and(|j| lost.contains(&j))
                || self.table_of(join).is_some_and(|t| hidden(t, name))
        };
        let value = |e: &DynExpr| {
            let mut found = false;
            e.visit(&mut |join, name| found |= reads(join, name));
            found
        };
        out.outputs.retain(|o| match &o.value {
            DynShown::Value(e) | DynShown::Total { of: Some(e), .. } => !value(e),
            DynShown::Total { of: None, .. } => true,
        });
        let there = |name: &DynIdent| out.outputs.iter().any(|o| o.name == *name);
        out.only = keep(&self.only, &reads);
        out.having = keep(&self.having, &|_, name| !there(name));
        out.order.retain(|o| there(&o.name));
        // A limit without an order is refused.
        if out.order.is_empty() {
            out.limit = None;
        }
        out
    }

    /// Follow a renamed column. The names of its outputs stay.
    #[cfg(feature = "tables")]
    pub(crate) fn rename_column(&mut self, table: &DynIdent, from: &DynIdent, to: &DynIdent) {
        let old = self.clone();
        let mut see = |join: Option<&DynIdent>, name: &mut DynIdent| {
            if *name == *from && old.table_of(join) == Some(table) {
                name.clone_from(to);
            }
        };
        for j in &mut self.joins {
            see(j.through.as_ref(), &mut j.column);
        }
        for o in &mut self.outputs {
            match &mut o.value {
                DynShown::Value(e) | DynShown::Total { of: Some(e), .. } => e.visit_mut(&mut see),
                DynShown::Total { of: None, .. } => {}
            }
        }
        if let Some(c) = &mut self.only {
            c.visit_mut(&mut see);
        }
    }

    /// Follow a renamed table.
    #[cfg(feature = "tables")]
    pub(crate) fn rename_table(&mut self, from: &DynIdent, to: &DynIdent) {
        let joined = self.joins.iter_mut().map(|j| &mut j.table);
        for t in std::iter::once(&mut self.from).chain(joined) {
            if t == from {
                t.clone_from(to);
            }
        }
    }
}

/// The parts of `condition` that name nothing `gone` tells of.
#[cfg(any(feature = "admin", feature = "tenancy"))]
fn keep(
    condition: &Option<DynCondition>,
    gone: &dyn Fn(Option<&DynIdent>, &DynIdent) -> bool,
) -> Option<DynCondition> {
    let stays = |c: &DynCondition| {
        let mut found = false;
        c.visit(&mut |join, name| found |= gone(join, name));
        !found
    };
    match condition.clone()? {
        DynCondition::And(mut all) => {
            all.retain(stays);
            (!all.is_empty()).then_some(DynCondition::And(all))
        }
        one => stays(&one).then_some(one),
    }
}
