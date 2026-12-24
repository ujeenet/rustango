//! For whom a query is asked.

#[cfg(any(feature = "admin", feature = "tenancy"))]
use std::collections::{BTreeMap, BTreeSet};

use crate::spec::DynModelSpec;
use crate::{DynIdent, DynModelError, DynQuerySpec};

/// What a query may read: a view or a summary table shows its answer to
/// everyone with the right to read *it*, whatever tables are behind it.
///
/// It is asked when the query is given, not on each read: who loses a right
/// later does not change the view.
#[derive(Debug, Clone)]
pub struct DynReader(Who);

#[derive(Debug, Clone)]
enum Who {
    App,
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    Person {
        tables: BTreeMap<String, May>,
        deleted: bool,
    },
}

/// What a person sees of one table.
#[cfg(any(feature = "admin", feature = "tenancy"))]
#[derive(Debug, Clone)]
struct May {
    columns: BTreeSet<String>,
    /// Other callers may see other rows.
    filtered: bool,
    soft_delete: Option<&'static str>,
}

impl DynReader {
    /// The app asks for itself: every table, column and row but secret columns.
    /// Never for a query a person wrote.
    #[must_use]
    pub fn app() -> Self {
        Self(Who::App)
    }

    /// A person, who may read nothing until [`Self::may_view`] says so.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[must_use]
    pub fn person() -> Self {
        Self(Who::Person {
            tables: BTreeMap::new(),
            deleted: false,
        })
    }

    /// The person has the right to read this table, and sees of it what `view`
    /// shows; [`DynSpecs::served`](crate::DynSpecs::served) gives it. A table
    /// whose view hides rows from some callers stays closed: its rows would be
    /// open to everyone who reads the answer.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[must_use]
    pub fn may_view(mut self, view: &crate::DynView) -> Self {
        let model = view.model();
        let (columns, filtered) = view.shows();
        let may = May {
            columns: columns.iter().cloned().collect(),
            filtered,
            soft_delete: model.schema().soft_delete_column,
        };
        if let Who::Person { tables, .. } = &mut self.0 {
            tables.insert(model.table().to_owned(), may);
        }
        self
    }

    /// The person may also ask for deleted rows.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    #[must_use]
    pub fn may_view_deleted(mut self) -> Self {
        if let Who::Person { deleted, .. } = &mut self.0 {
            *deleted = true;
        }
        self
    }

    /// Whether `q` asks only for what they may read.
    #[cfg_attr(
        not(any(feature = "admin", feature = "tenancy")),
        allow(unused_variables, clippy::unnecessary_wraps)
    )]
    pub(super) fn check<'s>(
        &self,
        q: &DynQuerySpec,
        find: impl Fn(&DynIdent) -> Option<&'s DynModelSpec>,
    ) -> Result<(), DynModelError> {
        #[cfg(any(feature = "admin", feature = "tenancy"))]
        if let Who::Person { tables, deleted } = &self.0 {
            let no = |table: &DynIdent, why: String| DynModelError::Forbidden {
                table: table.to_string(),
                why,
            };
            for t in q.tables() {
                // An unknown table looks the same.
                let may = tables.get(t.as_str());
                let may = may.ok_or_else(|| no(t, format!("you may not read `{t}`")))?;
                if may.filtered {
                    let why = format!("`{t}` shows each person other rows, so no query reads it");
                    return Err(no(t, why));
                }
                let mark = find(t).and_then(|s| s.soft_delete.as_ref());
                if may.soft_delete != mark.map(DynIdent::as_str) {
                    let why = format!(
                        "`{t}` hides deleted rows, and its spec does not say by which column"
                    );
                    return Err(no(t, why));
                }
            }
            let asks = q.with_deleted || q.joins.iter().any(|j| j.with_deleted);
            if asks && !deleted {
                return Err(no(&q.from, "you may not read deleted rows".to_owned()));
            }
            let mut hidden = None;
            q.visit(&mut |t, c| {
                let sees = |m: &May| m.columns.contains(c.as_str());
                if !tables.get(t.as_str()).is_some_and(sees) {
                    hidden.get_or_insert_with(|| {
                        no(t, format!("you may not read the column `{c}` of `{t}`"))
                    });
                }
            });
            if let Some(e) = hidden {
                return Err(e);
            }
        }
        Ok(())
    }
}
