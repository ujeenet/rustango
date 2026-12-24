//! What the options of the app hide, also in views and summary tables that were
//! made before: their columns have names of their own.

use std::collections::BTreeSet;

use crate::{DynIdent, DynModelSpec, DynQuerySpec, ReflectOptions};

pub(crate) struct Hidden<'o> {
    opts: &'o ReflectOptions,
    /// The columns of answers, with their table, that came from a hidden one.
    through: BTreeSet<(String, String)>,
}

impl<'o> Hidden<'o> {
    /// `specs` are those a question reads, and those behind them.
    pub(crate) fn new(opts: &'o ReflectOptions, specs: &[DynModelSpec]) -> Self {
        let through = BTreeSet::new();
        let mut out = Self { opts, through };
        // Answers read answers: go on until nothing more is found.
        loop {
            let all = specs.iter().flat_map(|s| {
                let own = move |c| (s.table.to_string(), c);
                out.answers_of(s).into_iter().map(own)
            });
            let all: BTreeSet<_> = all.collect();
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
        let Some(source) = &spec.source else {
            return Vec::new();
        };
        let (all, left) = (source.query(), self.question(source.query()));
        let gone = all.outputs.iter().filter(|o| !left.outputs.contains(o));
        gone.map(|o| o.name.to_string()).collect()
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
            let name = c.name.as_str();
            c.secret |= self.opts.hides(name) || through.iter().any(|n| n == name);
        }
        if let Some(source) = &mut spec.source {
            let shown = self.question(source.query());
            *source.query_mut() = shown;
        }
        spec
    }
}
