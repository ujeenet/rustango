//! What happened to one table after an entry of the history: work that goes on
//! later finds its table and columns again, whatever they are called now.

use rustango::core::Column as _;
use rustango::sql::{FetcherPool as _, Pool};

use super::models::{DynChange, KINDS};
use crate::{DynModelError, DynStep};

/// The newest entries [`Since`] reads.
const MOST: i64 = 1000;

/// The changes of one table after a moment, the oldest first.
pub(crate) struct Since {
    steps: Vec<DynStep>,
    /// Its name at that moment.
    pub(crate) table: String,
}

impl Since {
    /// Nothing happened to `table`.
    pub(crate) fn now_is(table: &str) -> Self {
        Self {
            steps: Vec::new(),
            table: table.to_owned(),
        }
    }

    /// The table that is `table` now, after the entry `seen`; `None` when it
    /// was made only then.
    pub(crate) async fn read(
        table: &str,
        seen: i64,
        pool: &Pool,
    ) -> Result<Option<Self>, DynModelError> {
        let changes = changes_of(table, seen, MOST, pool).await?;
        let made = changes.last().is_some_and(|c| c.before.is_none());
        if made || changes.len() as i64 >= MOST {
            return Ok(None);
        }
        let was = changes
            .last()
            .and_then(|c| c.before.as_ref()?["table"].as_str());
        let table = was.unwrap_or(table).to_owned();
        let steps = changes.iter().rev();
        let steps = steps.flat_map(|c| {
            serde_json::from_value::<Vec<DynStep>>(c.steps.clone()).unwrap_or_default()
        });
        Ok(Some(Self {
            steps: steps.collect(),
            table,
        }))
    }

    /// What the column that was `name` is called now; `None` when it is gone.
    #[cfg(feature = "console")]
    pub(crate) fn now(&self, name: &str) -> Option<String> {
        let mut now = name.to_owned();
        for step in &self.steps {
            match step {
                DynStep::RenameColumn { from, to } if from.as_str() == now => now = to.to_string(),
                DynStep::DropColumn(c) if c.as_str() == now => return None,
                _ => {}
            }
        }
        Some(now)
    }

    /// What the column `name` was called then; `None` when it was not there.
    pub(crate) fn then(&self, name: &str) -> Option<String> {
        let mut then = name.to_owned();
        for step in self.steps.iter().rev() {
            match step {
                DynStep::RenameColumn { from, to } if to.as_str() == then => {
                    then = from.to_string();
                }
                DynStep::AddColumn(c) if c.as_str() == then => return None,
                _ => {}
            }
        }
        Some(then)
    }
}

/// The newest entry of the history; 0 when there is none.
pub(crate) async fn last_change(pool: &Pool) -> Result<i64, DynModelError> {
    let last = DynChange::objects().order_by(&[("id", true)]).limit(1);
    let last = last.fetch(pool).await?.into_iter().next();
    Ok(last.and_then(|c| c.id.get().copied()).unwrap_or_default())
}

/// The newest `limit` changes of the object `name`.
pub(super) async fn history(
    name: &str,
    limit: i64,
    pool: &Pool,
) -> Result<Vec<DynChange>, DynModelError> {
    let rows = DynChange::objects()
        .where_(DynChange::kind.is_in(KINDS.map(str::to_owned)))
        .where_(DynChange::name.eq(name.to_owned()));
    let rows = rows.order_by(&[("id", true)]).limit(limit);
    Ok(rows.fetch(pool).await?)
}

/// The changes of the table `name` after the entry `after`, the newest first,
/// also under its older names, back to when it was made.
pub(crate) async fn changes_of(
    name: &str,
    after: i64,
    limit: i64,
    pool: &Pool,
) -> Result<Vec<DynChange>, DynModelError> {
    let mut out: Vec<DynChange> = Vec::new();
    let mut name = name.to_owned();
    let mut last = i64::MAX;
    'names: loop {
        for c in history(&name, limit, pool).await? {
            let id = c.id.get().copied().unwrap_or_default();
            // Newer entries of an older name are another table's.
            if id >= last {
                continue;
            }
            if id <= after {
                return Ok(out);
            }
            last = id;
            let was = c.before.as_ref().map(|s| s["table"].as_str());
            let was = was.map(|n| n.unwrap_or_default().to_owned());
            out.push(c);
            match was {
                None => return Ok(out),
                _ if out.len() as i64 >= limit => return Ok(out),
                Some(old) if old != name => {
                    name = old;
                    continue 'names;
                }
                Some(_) => {}
            }
        }
        return Ok(out);
    }
}
