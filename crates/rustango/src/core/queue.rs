//! The queries of a table worked off as a queue: rows claimed one at a time,
//! and changes that count only while the claim holds.

use super::{
    Assignment, DeleteQuery, InsertSelectQuery, LockMode, SelectQuery, UpdateQuery, WhereExpr,
};

/// One write of rows that are there already.
#[derive(Debug, Clone)]
pub(crate) enum RowChange {
    Update(UpdateQuery),
    Delete(DeleteQuery),
    /// Copy them to another table.
    Copy(InsertSelectQuery),
}

impl RowChange {
    /// This change, only of rows that meet `more` too.
    #[must_use]
    pub(crate) fn only(mut self, more: WhereExpr) -> Self {
        let rows = match &mut self {
            Self::Update(q) => &mut q.where_clause,
            Self::Delete(q) => &mut q.where_clause,
            Self::Copy(q) => &mut q.source.where_clause,
        };
        *rows = match std::mem::replace(rows, WhereExpr::And(Vec::new())) {
            WhereExpr::And(mut all) => {
                all.push(more);
                WhereExpr::And(all)
            }
            one => WhereExpr::And(vec![one, more]),
        };
        self
    }
}

/// Take the first free row of a queue table, change it and read it back.
/// Workers never wait for one another's rows, and no two take the same one.
/// The table's key is one `i64`.
/// The pick's order needs an index: MySQL locks every row it sorts, and other
/// workers pass over them until the claim commits.
#[derive(Debug, Clone)]
pub(crate) struct ClaimQuery {
    /// Finds the row's key: its filter and order.
    pub(crate) pick: SelectQuery,
    pub(crate) set: Vec<Assignment>,
    /// The columns read back; `None` reads all the table has.
    pub(crate) returning: Option<Vec<&'static str>>,
    /// A second question answered in the same round trip: does this find a
    /// row? Not asked on SQLite.
    pub(crate) also: Option<SelectQuery>,
}

impl ClaimQuery {
    /// Claim the first row `pick` finds, by its filter and order.
    #[must_use]
    pub(crate) fn new(mut pick: SelectQuery, set: Vec<Assignment>) -> Self {
        let key = pick.model.primary_key().map(|pk| pk.column);
        pick.projection = Some(key.into_iter().collect());
        pick.limit = Some(1);
        pick.lock_mode = Some(LockMode {
            skip_locked: true,
            // SQLite has one writer: nothing to lock.
            silent_on_sqlite: true,
            ..LockMode::default()
        });
        Self {
            pick,
            set,
            returning: None,
            also: None,
        }
    }
}
