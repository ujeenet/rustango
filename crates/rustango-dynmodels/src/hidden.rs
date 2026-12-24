//! What the options of the app hide, also in views and summary tables that were
//! made before: their columns have names of their own.

use std::collections::BTreeSet;

use crate::{DynColumn, DynIdent, DynModelSpec, DynQuerySpec, DynSource, ReflectOptions};

pub(crate) struct Hidden<'o> {
    opts: &'o ReflectOptions,
    /// The columns of answers and of tables with old rows, with their table,
    /// that came from a hidden one.
    through: BTreeSet<(String, String)>,
}

impl<'o> Hidden<'o> {
    /// `specs` are those a question reads, and those behind them.
    pub(crate) fn new(opts: &'o ReflectOptions, specs: &[DynModelSpec]) -> Self {
        let through = BTreeSet::new();
        let mut out = Self { opts, through };
        // Answers read answers: go on until nothing more is found.
        loop {
            let answers = specs.iter().flat_map(|s| {
                let own = move |c| (s.table.to_string(), c);
                out.answers_of(s).into_iter().map(own)
            });
            let old = specs.iter().flat_map(|s| {
                let left = out.left_by(s);
                out.old_rows_of(s).into_iter().chain(left)
            });
            let all: BTreeSet<_> = answers.chain(old).collect();
            if all == out.through {
                return out;
            }
            out.through = all;
        }
    }

    fn hides(&self, table: &DynIdent, column: &DynIdent) -> bool {
        let named = |(t, c): &(String, String)| t == table.as_str() && c == column.as_str();
        self.opts.hides(column.as_str()) || self.through.iter().any(named)
    }

    /// `q` without all that reads a hidden column.
    fn question(&self, q: &DynQuerySpec) -> DynQuerySpec {
        q.without(&|table, column| self.hides(table, column))
    }

    /// The columns of an answer that show what came from a hidden one.
    fn answers_of(&self, spec: &DynModelSpec) -> Vec<String> {
        let Some(all) = spec.source.as_ref().and_then(DynSource::query) else {
            return Vec::new();
        };
        let left = self.question(all);
        let gone = all.outputs.iter().filter(|o| !left.outputs.contains(o));
        gone.map(|o| o.name.to_string()).collect()
    }

    /// Where the old rows of `spec` keep its hidden columns: after a rename, or
    /// a change of the type, that is under another name.
    fn old_rows_of(&self, spec: &DynModelSpec) -> Vec<(String, String)> {
        let Some(old) = &spec.old_rows else {
            return Vec::new();
        };
        let hidden = spec.columns.iter().map(|c| &c.name);
        let hidden = hidden.filter(|c| self.hides(&spec.table, c));
        let place = |c| (old.table.to_string(), old.place(c).to_string());
        hidden.map(place).collect()
    }

    /// The columns of a table with old rows that kept a hidden one for a time:
    /// `pay_2` for `pay`, which no column of the table itself names any more.
    fn left_by(&self, spec: &DynModelSpec) -> Vec<(String, String)> {
        let Some(DynSource::OldRows(_)) = &spec.source else {
            return Vec::new();
        };
        let numbered = |c: &&DynColumn| {
            c.name.as_str().rsplit_once('_').is_some_and(|(name, n)| {
                n.bytes().all(|b| b.is_ascii_digit()) && self.opts.hides(name)
            })
        };
        let left = spec.columns.iter().filter(numbered);
        left.map(|c| (spec.table.to_string(), c.name.to_string()))
            .collect()
    }

    /// The first hidden column `q` reads, with its table.
    #[cfg(feature = "console")]
    pub(crate) fn first(&self, q: &DynQuerySpec) -> Option<(DynIdent, DynIdent)> {
        let mut first = None;
        q.visit(&mut |table, column| {
            if first.is_none() && self.hides(table, column) {
                first = Some((table.clone(), column.clone()));
            }
        });
        first
    }

    /// `spec` as a person may read it: a hidden column is marked as a secret
    /// one, and the question does not name any. Never store it, the options are
    /// code.
    pub(crate) fn mark(&self, mut spec: DynModelSpec) -> DynModelSpec {
        let through = self.answers_of(&spec);
        for c in &mut spec.columns {
            let answer = through.iter().any(|n| n == c.name.as_str());
            c.secret |= answer || self.hides(&spec.table, &c.name);
        }
        if let Some(q) = spec.source.as_mut().and_then(DynSource::query_mut) {
            *q = self.question(q);
        }
        spec
    }
}
