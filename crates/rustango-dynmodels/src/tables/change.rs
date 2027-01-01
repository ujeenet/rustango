//! One change, from the ask to the record. All of it runs under the migrate
//! lock: the row says `pending` before the first DDL, and `ready` after the last.

use chrono::Utc;
use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::time::{Duration, Instant};

use rustango::__dynmodels::{
    apply_change, is_lock_wait, server_version, ChangeError, Changer, Found, LiveTable,
    TableChange, ViewChange,
};
use rustango::core::{Column as _, FieldType, SqlValue};
use rustango::orm::shortcuts::PkShortcuts as _;
use rustango::sql::{atomic, CounterPool as _, DialectKind, FetcherPool as _, Pool};
use rustango::Auto;
use serde_json::Value;

use super::ask::{answer_spec, view_query};
use super::lower::{differs, leftover, old_constraints, Lower};
use super::models::{kind_of, DynChange, DynState, DynTable, KINDS};
use super::old_rows::{fit, trigger_changes, wrong_triggers};
use super::refresh::{forget_note, forget_results};
use super::rights::Held;
use super::{functions, unknown, DataLoss, DynReader, TableEditor, TableRules};
use crate::check::invalid;
use crate::expr::redefine;
use crate::spec::DynModelSpec;
use crate::{
    plan, DynExpr, DynFormula, DynIdent, DynModel, DynModelError, DynPlan, DynQuerySpec, DynSource,
    DynStep, ReflectOptions,
};

/// How long a change waits for a refresh of its table to end.
const REFRESH_WAIT: Duration = Duration::from_secs(5);

/// What the caller wants.
pub(super) enum Ask {
    Create {
        spec: Box<DynModelSpec>,
        label: String,
    },
    /// A view or a summary table.
    CreateFrom {
        source: DynSource,
        label: String,
        reader: DynReader,
    },
    Apply {
        old: Box<DynModelSpec>,
        new: Box<DynModelSpec>,
        /// Make this calculated column again when someone changed its formula.
        repair: Option<DynIdent>,
        follows: Option<DynFormula>,
    },
    ChangeQuery {
        query: DynQuerySpec,
        reader: DynReader,
        /// The new definition that is the reason of this change.
        follows: Option<DynFormula>,
    },
    /// The table of old rows, which no caller writes.
    MakeOwn {
        spec: Box<DynModelSpec>,
        label: String,
    },
    /// A change of our own, whose spec no caller wrote.
    Own {
        old: Box<DynModelSpec>,
        new: Box<DynModelSpec>,
    },
    RenameColumn {
        from: DynIdent,
        to: DynIdent,
    },
    RenameTable {
        to: DynIdent,
    },
    Drop,
    Resume,
    Undo,
}

/// A change that began, as its row keeps it: enough to finish it.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Pending {
    who: String,
    old: Option<DynModelSpec>,
    new: Option<DynModelSpec>,
    steps: Vec<DynStep>,
    /// The column whose formula was changed outside and is ours again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repair: Option<DynIdent>,
    /// The formula whose new definition is the reason: all that calls it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follows: Option<DynFormula>,
}

impl Pending {
    /// The object before and after.
    pub(super) fn specs(self) -> (Option<DynModelSpec>, Option<DynModelSpec>) {
        (self.old, self.new)
    }

    /// The table's name before and after.
    fn names(&self) -> (Option<&DynIdent>, Option<&DynIdent>) {
        (
            self.old.as_ref().map(|s| &s.table),
            self.new.as_ref().map(|s| &s.table),
        )
    }

    /// The columns that are made again with a new formula.
    fn new_formulas(&self) -> impl Iterator<Item = &DynIdent> {
        let added = self.steps.iter().filter_map(|s| match s {
            DynStep::AddColumn(c) => Some(c),
            _ => None,
        });
        added.filter(|c| {
            let formula =
                |s: &Option<DynModelSpec>| s.as_ref()?.column(c.as_str())?.generated.clone();
            let was = formula(&self.old);
            was.is_some() && (was != formula(&self.new) || self.repair.as_ref() == Some(*c))
        })
    }

    /// The way back.
    fn reversed(self) -> Result<Self, DynModelError> {
        let steps = match (&self.old, &self.new) {
            (None, _) => vec![DynStep::DropTable],
            (_, None) => vec![DynStep::CreateTable],
            // Drop it, make it and note its query: the same steps go back.
            (Some(old), Some(new)) if old.source != new.source => self.steps.clone(),
            (Some(old), Some(new)) => {
                let renamed = self.steps.iter().find_map(|s| match s {
                    DynStep::RenameColumn { from, to } => Some(DynStep::RenameColumn {
                        from: to.clone(),
                        to: from.clone(),
                    }),
                    DynStep::RenameTable { .. } => Some(DynStep::RenameTable {
                        to: old.table.clone(),
                    }),
                    _ => None,
                });
                let mut steps = match renamed {
                    Some(step) => rename_steps(step, new, old),
                    None => reverse_plan(new, old)?,
                };
                if steps.is_empty() && self.steps.contains(&DynStep::ChangeTriggers) {
                    steps.push(DynStep::ChangeTriggers);
                }
                steps
            }
        };
        Ok(Self {
            who: self.who,
            old: self.new,
            new: self.old,
            steps,
            repair: self.repair,
            follows: None,
        })
    }
}

/// `rename`, then each index and check whose name follows: the new one is made
/// before the old one goes, as MySQL may need it for a foreign key.
fn rename_steps(rename: DynStep, from: &DynModelSpec, to: &DynModelSpec) -> Vec<DynStep> {
    let mut steps = vec![rename];
    for (was, is) in from.indexes.iter().zip(&to.indexes) {
        if was.name != is.name {
            steps.push(DynStep::AddIndex(is.name.clone()));
            steps.push(DynStep::DropIndex(was.name.clone()));
        }
    }
    for (was, is) in from.checks.iter().zip(&to.checks) {
        if was.name != is.name {
            steps.push(DynStep::AddCheck(is.name.clone()));
            steps.push(DynStep::DropCheck(was.name.clone()));
        }
    }
    steps
}

/// [`plan`], where a secret mark may go: it was not there before.
fn reverse_plan(from: &DynModelSpec, to: &DynModelSpec) -> Result<Vec<DynStep>, DynModelError> {
    let mut from = from.clone();
    for c in &mut from.columns {
        if let Some(was) = to.column(c.name.as_str()) {
            c.secret = was.secret;
        }
    }
    Ok(plan(&from, to)?.steps)
}

/// One run of a change; [`Changer::decide`] fills the rest.
struct Run<'a> {
    editor: &'a TableEditor,
    table: &'a DynIdent,
    ask: Option<Ask>,
    loss: DataLoss,
    row: Option<DynTable>,
    /// What to restore the row to when nothing ran.
    was: Option<DynTable>,
    pending: Option<Pending>,
    /// Each column that gets a new formula, and the live text of its old one:
    /// the only sign that a failed change did not come so far.
    formulas: Vec<(DynIdent, Option<String>)>,
    /// The views and summary tables that read this table, as they are after it.
    readers: Vec<Reader>,
    /// Only see whether it can be done, when these are the specs before it.
    look: Option<&'a Specs>,
}

/// An object whose query reads the changed table.
struct Reader {
    row: DynTable,
    spec: DynModelSpec,
}

/// No view or trigger sees such a step.
fn is_unseen(s: &DynStep) -> bool {
    matches!(
        s,
        DynStep::AddIndex(_)
            | DynStep::DropIndex(_)
            | DynStep::ChangeRules(_)
            | DynStep::ChangeQuery
            | DynStep::ChangeTriggers
    )
}

/// The specs of the ready objects, by name.
pub(super) type Specs = BTreeMap<String, DynModelSpec>;

pub(super) async fn run(
    editor: &TableEditor,
    table: &DynIdent,
    ask: Ask,
    loss: DataLoss,
) -> Result<DynTable, DynModelError> {
    Ok(run_or_look(editor, table, ask, loss, None).await?.0)
}

/// What a change would do.
pub(super) struct Looked {
    /// How many entries of the history.
    pub(super) changes: u64,
    /// The views that are made again with it.
    pub(super) views: Vec<String>,
}

/// Refuse `ask` as [`run`] would, and change nothing. `after` are the specs once
/// all that goes with it is done.
pub(super) async fn look(
    editor: &TableEditor,
    table: &DynIdent,
    ask: Ask,
    after: &Specs,
) -> Result<Looked, DynModelError> {
    let done = run_or_look(editor, table, ask, DataLoss::Refuse, Some(after)).await;
    done.map(|(_, looked)| looked)
}

async fn run_or_look(
    editor: &TableEditor,
    table: &DynIdent,
    mut ask: Ask,
    loss: DataLoss,
    look: Option<&Specs>,
) -> Result<(DynTable, Looked), DynModelError> {
    editor.rules.check_name(table)?;
    let mut changes = 1;
    if let Ask::Apply { old, new, .. } = &mut ask {
        if old.old_rows.is_some() && old.old_rows == new.old_rows {
            new.validate(editor.target.kind())?;
            // Its places are chosen here, so a second look finds the same.
            match look {
                None => editor.widen(new).await?,
                Some(_) => changes += u64::from(editor.room(new).await?.is_some()),
            }
            new.old_rows = new.old_rows.take().map(|k| k.only(&new.columns));
        }
    }
    let mut names = vec![table.to_string()];
    match &ask {
        Ask::RenameTable { to } => {
            editor.rules.check_name(to)?;
            names.push(to.to_string());
        }
        // The other name of a rename that did not end.
        Ask::Resume | Ask::Undo => {
            let row = editor.get(table.as_str()).await?;
            if let Some(Ok(p)) = row.pending.map(serde_json::from_value::<Pending>) {
                let (old, new) = p.names();
                names.extend([old, new].into_iter().flatten().map(ToString::to_string));
                names.sort();
                names.dedup();
            }
        }
        _ => {}
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    not_refreshing(table, editor.pool()).await?;
    let mut run = Run {
        editor,
        table,
        ask: Some(ask),
        loss,
        row: None,
        was: None,
        pending: None,
        formulas: Vec::new(),
        readers: Vec::new(),
        look,
    };
    let done = match apply_change(&editor.target, &names, &mut run).await {
        Ok(done) => done?,
        Err(e) => return Err(run.ddl_error(e)),
    };
    let views = run.readers.iter().map(|r| r.row.name.clone()).collect();
    Ok((done, Looked { changes, views }))
}

impl Changer for Run<'_> {
    type Out = DynTable;
    type Error = DynModelError;

    async fn decide(&mut self, live: Vec<Option<Found>>) -> Result<TableChange, DynModelError> {
        let rows = DynTable::objects().fetch(self.pool()).await?;
        let mut row = rows.iter().find(|r| r.name == self.table.as_str()).cloned();
        let ask = self.ask.take().expect("asked once");
        let resuming = matches!(ask, Ask::Resume | Ask::Undo);
        // Another change may have ended while this one waited for the lock.
        let seen = self.editor.seen;
        if seen.is_some_and(|v| row.as_ref().is_some_and(|r| r.version != v)) {
            return Err(DynModelError::Stale {
                table: self.table.to_string(),
            });
        }
        if let Some(r) = &row {
            // Leaves what a newer version wrote alone, before anything is read.
            if r.state != DynState::Dropped {
                r.table_spec()?;
            }
        }
        let gone = row.as_ref().is_none_or(|r| r.state == DynState::Dropped);
        let creates = matches!(
            ask,
            Ask::Create { .. } | Ask::CreateFrom { .. } | Ask::MakeOwn { .. }
        );
        if gone && !creates {
            return Err(DynModelError::NotFound {
                table: self.table.to_string(),
            });
        }
        if !resuming && row.as_ref().is_some_and(|r| r.pending.is_some()) {
            return Err(self.half_done(super::FINISH));
        }
        let label = match &ask {
            Ask::Create { label, .. }
            | Ask::CreateFrom { label, .. }
            | Ask::MakeOwn { label, .. } => Some(label.clone()),
            _ => None,
        };
        let (repair, follows) = match &ask {
            Ask::Apply {
                repair, follows, ..
            } => (repair.clone(), follows.clone()),
            Ask::ChangeQuery { follows, .. } => (None, follows.clone()),
            _ => (None, None),
        };
        let mut pending = self.begin(ask, row.as_ref(), &rows)?;
        if !resuming {
            pending.follows = follows;
        }
        // Nothing is stored yet when it only looks.
        if let Some(new) = pending
            .new
            .as_ref()
            .filter(|_| !resuming && self.look.is_none())
        {
            self.known_formulas(pending.old.as_ref(), new).await?;
        }
        let find = |name: Option<&DynIdent>| {
            let named = |f: &&Found| name.is_some_and(|n| f.table.name == n.as_str());
            live.iter().flatten().find(named)
        };
        let (old_name, new_name) = pending.names();
        let (at_old, at_new) = (find(old_name), find(new_name));
        if !resuming {
            self.limits(&pending, &rows).await?;
            self.is_as_stored(&pending, at_old, at_new)?;
            let by_hand = self.changed_formulas(row.as_ref(), at_old).await?;
            if let Some(name) = by_hand.first().filter(|_| pending.new.is_some()) {
                if by_hand.len() > 1 || repair.as_ref() != Some(name) {
                    return Err(self.drifted(format!("the formula of `{name}` is another one")));
                }
                pending.steps = remade(&pending, name)?;
                pending.repair.clone_from(&repair);
            }
            if let (Some(old), Some(_)) = (&pending.old, &pending.new) {
                if old.source.is_none() {
                    self.data_fits(old, &pending).await?;
                }
            }
        }
        self.unused(&pending, &rows, at_old.or(at_new))?;
        self.readers = self.readers_after(&pending, &rows)?;

        let keys = |t: &str| {
            let row = rows
                .iter()
                .find(|r| r.name == t && r.state != DynState::Dropped)?;
            let spec = row.table_spec().ok()?;
            spec.key().map(|k| k.name.to_string())
        };
        let lower = Lower {
            target: &self.editor.target,
            keys: &keys,
        };
        let now = at_old.or(at_new).map(|f| &f.table);
        self.formulas = pending
            .new_formulas()
            .map(|name| (name.clone(), live_formula(now, name)))
            .collect();
        let (old, new) = (pending.old.as_ref(), pending.new.as_ref());
        let is_view = |s: Option<&DynModelSpec>| s.is_some_and(DynModelSpec::is_view);
        let views = self.views(&pending, &rows)?;
        let mut change = match is_view(old) || is_view(new) {
            true => lower.change(None, None, &[], None)?,
            false => lower.change(old, new, &pending.steps, now)?,
        };
        change.views = views;
        let unseen = |s: &DynStep| *s != DynStep::ChangeTriggers && is_unseen(s);
        // One that is missing is made again by any change.
        let missing = |f: &Found| {
            new.is_some_and(|n| wrong_triggers(&self.editor.target, &f.triggers, n).is_some())
        };
        if !pending.steps.iter().all(unseen) || at_old.is_some_and(missing) {
            change.triggers = trigger_changes(old, new);
        }

        if self.look.is_some() {
            // Only the views that are made again: `done` reads no more of it.
            self.readers.retain(|r| r.spec.is_view());
            if change.views.is_empty() {
                self.readers.clear();
            }
            self.row = row;
            return Ok(TableChange::default());
        }
        // Stored and committed before the first DDL: a crash finds it here.
        self.was.clone_from(&row);
        let mut claimed = row
            .take()
            .unwrap_or_else(|| DynTable::blank(self.table.as_str()));
        if let (Some(label), Some(spec)) = (label, &pending.new) {
            // Only here: `store` leaves the label of a row alone.
            if claimed.id.get().is_some() {
                claimed.label.clone_from(&label);
                claimed.save_partial(&["label"], self.pool()).await?;
            }
            claimed.label = label;
            claimed.spec = json(spec);
            kind_of(spec).clone_into(&mut claimed.kind);
            claimed.format = super::models::FORMAT;
        }
        claimed.state = DynState::Pending;
        claimed.pending = Some(json(&pending));
        self.claim(&mut claimed, &pending).await?;
        self.row = Some(claimed);
        self.pending = Some(pending);
        Ok(change)
    }

    async fn done(
        &mut self,
        live: Vec<Option<Found>>,
        failed: Option<ChangeError>,
    ) -> Result<DynTable, DynModelError> {
        let row = self.row.take().expect("decided");
        if self.look.is_some() {
            return Ok(row);
        }
        let pending = self.pending.take().expect("decided");
        let find = |s: Option<&DynModelSpec>| {
            let mut found = live.iter().flatten();
            found.find(|f| s.is_some_and(|s| f.table.name == s.table.as_str()))
        };
        let kind = self.editor.target.kind();
        let (at_old, at_new) = (find(pending.old.as_ref()), find(pending.new.as_ref()));
        let ended = is_now(&pending, kind, at_old, at_new);
        let resumed = self.was.as_ref().is_some_and(|r| r.pending.is_some());
        if let (Some(e @ ChangeError::NotBegun(_)), false) = (&failed, resumed) {
            self.release(row, &pending).await?;
            return Err(self.ddl_error(ChangeError::NotBegun(said(e))));
        }
        // Its views come last, each in a step of its own.
        if let (None, Some(e), false) = (&ended, &failed, self.readers.is_empty()) {
            if kind != DialectKind::Postgres {
                return Err(self.half_done(format!("its views are not made again: {}", said(e))));
            }
        }
        let ended = ended.or_else(|| {
            let (new, live) = (pending.new.as_ref()?, at_new?);
            wrong_triggers(&self.editor.target, &live.triggers, new)
        });
        // Their names do not tell which ones they are.
        let triggers = failed.is_some() && pending.steps.contains(&DynStep::ChangeTriggers);
        let ended = ended.or_else(|| triggers.then(|| "its triggers are the old ones".into()));
        let is_view = pending.new.as_ref().is_some_and(DynModelSpec::is_view);
        let old_query = || (is_view && failed.is_some()).then(|| "its query is the old one".into());
        let ended = ended.or_else(old_query).or_else(|| {
            let now = at_new.map(|f| &f.table);
            let mut same = self
                .formulas
                .iter()
                .filter(|(n, was)| *was == live_formula(now, n));
            let same = same.next().filter(|_| failed.is_some());
            same.map(|(n, _)| format!("`{n}` has its old formula"))
        });
        let Some(why) = ended else {
            let live = at_new.map(|f| &f.table);
            return self.record(row, pending, live).await;
        };
        // A change that began before may have put a new formula there.
        let unknown_formula = resumed && !self.formulas.is_empty();
        // No catalog tells which query a view has.
        let query = |s: &Option<DynModelSpec>| s.as_ref().and_then(|s| s.source.clone());
        let unknown_query = resumed && query(&pending.old) != query(&pending.new);
        // MySQL dropped them before what failed, and may have made new ones.
        let old_triggers = at_old.is_some_and(|f| {
            let old = pending.old.as_ref().expect("found by it");
            wrong_triggers(&self.editor.target, &f.triggers, old).is_none()
        });
        let unknown_triggers = triggers && (resumed || kind == DialectKind::Mysql);
        let unchanged = !unknown_formula
            && !unknown_query
            && !unknown_triggers
            && (old_triggers || at_old.is_none())
            && match (&pending.old, at_old) {
                (None, None) => at_new.is_none(),
                (Some(old), Some(f)) => {
                    let t = &f.table;
                    let as_before =
                        |(n, was): &(DynIdent, Option<String>)| *was == live_formula(Some(t), n);
                    let (from, to) = pending.names();
                    differs(Some(f), old, kind).is_none()
                        && (from == to || at_new.is_none())
                        && self.formulas.iter().all(as_before)
                        && pending
                            .new
                            .as_ref()
                            .is_none_or(|n| leftover(t, n, old).is_none())
                }
                _ => false,
            };
        if unchanged {
            self.release(row, &pending).await?;
            return Err(match failed {
                Some(e) => self.ddl_error(e),
                None => self.ddl_error(ChangeError::Failed(why)),
            });
        }
        Err(self.half_done(failed.map_or(why, |e| said(&e))))
    }
}

fn said(e: &ChangeError) -> String {
    match e {
        ChangeError::Failed(e) => e.clone(),
        ChangeError::NotBegun(e) => e.clone(),
        ChangeError::Busy => "the table was busy".to_owned(),
    }
}

/// The steps that also make the calculated column `name` again.
fn remade(p: &Pending, name: &DynIdent) -> Result<Vec<DynStep>, DynModelError> {
    let (Some(old), Some(new)) = (&p.old, &p.new) else {
        return Ok(p.steps.clone());
    };
    let mut from = old.clone();
    // What stands there is no formula of ours, so it differs from any.
    if let Some(c) = from.columns.iter_mut().find(|c| c.name == *name) {
        c.generated = Some(DynExpr::Case {
            when: Vec::new(),
            otherwise: None,
        });
    }
    Ok(plan(&from, new)?.steps)
}

/// The server's text of a calculated column.
fn live_formula(live: Option<&LiveTable>, name: &DynIdent) -> Option<String> {
    let column = live?.columns.iter().find(|c| c.name == name.as_str())?;
    column.generated.clone()
}

/// `None` when the change ran to its end, else what is missing.
fn is_now(
    pending: &Pending,
    kind: DialectKind,
    at_old: Option<&Found>,
    at_new: Option<&Found>,
) -> Option<String> {
    let there = || at_old.map(|_| "the old one is still there".to_owned());
    let Some(new) = &pending.new else {
        return there();
    };
    let old = pending.old.as_ref();
    let left = |old: &DynModelSpec| {
        let live = &at_new?.table;
        let moved = (old.table != new.table).then(there).flatten();
        moved.or_else(|| leftover(live, old, new)).or_else(|| {
            let old_named = old_constraints(live, old, new, kind);
            let (c, _) = old_named.first()?;
            Some(format!("a constraint of `{c}` has its old name"))
        })
    };
    differs(at_new, new, kind).or_else(|| old.and_then(left))
}

/// Whether a table other than `own` has an index or check named `name`, or is.
pub(crate) fn part_is_taken(name: &str, own: &DynIdent, rows: &[DynTable]) -> bool {
    let mut others = rows
        .iter()
        .filter(|r| r.name != own.as_str() && r.state != DynState::Dropped);
    others.any(|r| {
        let has = |s: DynModelSpec| s.part_names().any(|n| n.as_str() == name);
        r.name == name || r.table_spec().is_ok_and(has)
    })
}

impl Run<'_> {
    fn pool(&self) -> &Pool {
        self.editor.pool()
    }

    fn half_done(&self, why: impl Into<String>) -> DynModelError {
        DynModelError::HalfDone {
            table: self.table.to_string(),
            why: why.into(),
        }
    }

    fn ddl_error(&self, e: ChangeError) -> DynModelError {
        let table = self.table.to_string();
        match e {
            ChangeError::Busy => DynModelError::Busy { table },
            ChangeError::Failed(why) | ChangeError::NotBegun(why) => {
                DynModelError::Ddl { table, why }
            }
        }
    }

    /// The ask as a checked change of the stored spec.
    fn begin(
        &self,
        ask: Ask,
        row: Option<&DynTable>,
        rows: &[DynTable],
    ) -> Result<Pending, DynModelError> {
        let kind = self.editor.target.kind();
        let stored = || row.expect("found").table_spec();
        let start = |old, new, steps| Pending {
            who: self.editor.who.clone(),
            old,
            new,
            steps,
            repair: None,
            follows: None,
        };
        // Rights kept by the app itself cannot be deleted here, so a name that
        // had some is never used twice.
        let reused = |name: &DynIdent| {
            let gone = |r: &DynTable| r.name == name.as_str() && r.state == DynState::Dropped;
            if rows.iter().any(gone) && rustango::__dynmodels::app_keeps_rights() {
                return Err(DynModelError::NameUsedBefore {
                    table: name.to_string(),
                });
            }
            Ok(())
        };
        let free = || {
            reused(self.table)?;
            match row.is_some_and(|r| r.state != DynState::Dropped) {
                true => Err(DynModelError::Exists {
                    table: self.table.to_string(),
                }),
                false => Ok(()),
            }
        };
        let same = |old: &DynModelSpec| {
            let stored = stored()?;
            match stored == *old {
                true => Ok(stored),
                false => Err(DynModelError::Stale {
                    table: self.table.to_string(),
                }),
            }
        };
        let taken = |name: &str| part_is_taken(name, self.table, rows);
        let out = match ask {
            Ask::MakeOwn { spec, .. } => {
                free()?;
                start(None, Some(*spec), vec![DynStep::CreateTable])
            }
            Ask::Create { spec, .. } => {
                free()?;
                if spec.old_rows.is_some() {
                    return Err(invalid(self.table, "make it, then use `keep_old_rows`"));
                }
                if spec.source.is_some() {
                    let why = "use `create_view` or `create_summary` for a query";
                    return Err(invalid(self.table, why));
                }
                start(None, Some(*spec), vec![DynStep::CreateTable])
            }
            Ask::CreateFrom { source, reader, .. } => {
                free()?;
                let specs = specs_in(rows);
                if let Some(q) = source.query() {
                    reader.check(q, |t| specs.get(t.as_str()))?;
                }
                let spec = self.answer_spec(self.table, &source, &specs)?;
                start(None, Some(spec), vec![DynStep::CreateTable])
            }
            Ask::ChangeQuery { query, reader, .. } => {
                let old = stored()?;
                let specs = self.look.cloned().unwrap_or_else(|| specs_in(rows));
                reader.check(&query, |t| specs.get(t.as_str()))?;
                let source = match &old.source {
                    Some(DynSource::View(_)) => DynSource::View(query),
                    Some(DynSource::Summary(_)) => DynSource::Summary(query),
                    _ => return Err(invalid(self.table, "it has no query")),
                };
                let mut new = self.answer_spec(self.table, &source, &specs)?;
                new.indexes.clone_from(&old.indexes);
                let steps = match old.is_view() || old.columns == new.columns {
                    true => vec![DynStep::ChangeQuery],
                    // Its rows come back with the next refresh.
                    false => vec![
                        DynStep::DropTable,
                        DynStep::CreateTable,
                        DynStep::ChangeQuery,
                    ],
                };
                start(Some(old), Some(new), steps)
            }
            Ask::Apply { old, new, .. } => {
                let stored = same(&old)?;
                if stored.source.is_some()
                    && (stored.columns != new.columns || !new.checks.is_empty())
                {
                    return Err(invalid(self.table, "change its query, not its columns"));
                }
                self.keeps_old_rows(&stored, &new, rows)?;
                let DynPlan { steps, losing } = plan(&stored, &new)?;
                self.may_lose(&losing)?;
                start(Some(stored), Some(*new), steps)
            }
            Ask::Own { old, new } => {
                let stored = same(&old)?;
                let mut steps = plan(&stored, &new)?.steps;
                // Asked again, it makes a missing trigger again.
                if steps.is_empty() {
                    steps.push(DynStep::ChangeTriggers);
                }
                start(Some(stored), Some(*new), steps)
            }
            Ask::RenameColumn { from, to } => {
                let old = stored()?;
                if old.source.is_some() {
                    return Err(invalid(self.table, "name the column in its query"));
                }
                if old.column(from.as_str()).is_none() {
                    return Err(unknown(self.table, &from));
                }
                if old.column(to.as_str()).is_some() {
                    return Err(invalid(self.table, format!("it has a column `{to}`")));
                }
                let mut new = renamed_column(&old, &from, &to);
                // MySQL takes a calculated column that reads this one away and
                // back, with its indexes: those keep their names.
                let keeps: Vec<DynIdent> = new
                    .indexes
                    .iter()
                    .filter(|i| {
                        let mut all = new.columns.iter().filter(|c| c.reads(to.as_str()));
                        all.any(|c| i.reads(c.name.as_str()))
                    })
                    .map(|i| i.name.clone())
                    .collect();
                new.follow(&old, &keeps, &taken);
                let steps = rename_steps(DynStep::RenameColumn { from, to }, &old, &new);
                start(Some(old), Some(new), steps)
            }
            Ask::RenameTable { to } => {
                let old = stored()?;
                reused(&to)?;
                if rows
                    .iter()
                    .any(|r| r.name == to.as_str() && r.state != DynState::Dropped)
                {
                    return Err(DynModelError::Exists {
                        table: to.to_string(),
                    });
                }
                let mut new = old.clone();
                new.table = to.clone();
                point_to(&mut new, &old.table, &to);
                new.follow(&old, &[], &taken);
                let steps = rename_steps(DynStep::RenameTable { to }, &old, &new);
                start(Some(old), Some(new), steps)
            }
            Ask::Drop => {
                let old = stored()?;
                if !old.is_view() {
                    self.may_lose(&[DynStep::DropTable])?;
                }
                start(Some(old), None, vec![DynStep::DropTable])
            }
            Ask::Resume | Ask::Undo => {
                let pending = row.and_then(|r| r.pending.clone());
                let pending =
                    pending.ok_or_else(|| invalid(self.table, "no change of it is half done"))?;
                let pending: Pending =
                    serde_json::from_value(pending).map_err(|_| DynModelError::UnknownFormat {
                        table: self.table.to_string(),
                    })?;
                return match ask {
                    Ask::Undo => pending.reversed(),
                    _ => Ok(pending),
                };
            }
        };
        if let Some(new) = &out.new {
            self.editor.rules.check_name(&new.table)?;
            new.validate(kind)?;
            self.fits_the_others(new, rows)?;
        }
        Ok(out)
    }

    fn may_lose(&self, losing: &[DynStep]) -> Result<(), DynModelError> {
        if self.loss == DataLoss::Allow || losing.is_empty() {
            return Ok(());
        }
        Err(DynModelError::WouldLoseData {
            table: self.table.to_string(),
            steps: losing.iter().map(ToString::to_string).collect(),
        })
    }

    /// Relations point to ready tables with the same key type, and no other
    /// table has an index or check of the same name.
    fn fits_the_others(&self, new: &DynModelSpec, rows: &[DynTable]) -> Result<(), DynModelError> {
        let bad = |why: String| Err(invalid(&new.table, why));
        let others = rows
            .iter()
            .filter(|r| r.name != self.table.as_str() && r.state != DynState::Dropped);
        let mut specs = BTreeMap::new();
        for r in others {
            if let Ok(spec) = r.table_spec() {
                specs.insert(r.name.as_str(), (r.state, spec));
            }
        }
        for c in &new.columns {
            let Some(r) = &c.references else { continue };
            self.editor.rules.check_name(&r.table)?;
            let target = if r.table == new.table {
                Some(new)
            } else {
                let found = specs.get(r.table.as_str());
                found.filter(|(s, _)| *s == DynState::Ready).map(|(_, s)| s)
            };
            if target.is_some_and(|t| t.source.is_some()) {
                return bad(format!(
                    "`{}` points to `{}`, whose rows come and go with its query",
                    c.name, r.table
                ));
            }
            let Some(key) = target.and_then(DynModelSpec::key) else {
                return bad(format!(
                    "`{}` points to `{}`, which is not there",
                    c.name, r.table
                ));
            };
            if (key.ty, key.max_length) != (c.ty, c.max_length) {
                return bad(format!(
                    "`{}` needs the type of the key of `{}`: {:?}",
                    c.name, r.table, key.ty
                ));
            }
        }
        for name in new.part_names() {
            let has = |s: &DynModelSpec| s.table == *name || s.part_names().any(|n| n == name);
            if let Some((other, _)) = specs.iter().find(|(_, (_, s))| has(s)) {
                let row = rows.iter().find(|r| r.name == *other);
                return Err(DynModelError::NameTaken {
                    name: name.to_string(),
                    by: row.map_or_else(|| (*other).to_owned(), named),
                });
            }
        }
        Ok(())
    }

    async fn limits(&self, pending: &Pending, rows: &[DynTable]) -> Result<(), DynModelError> {
        let rules = &self.editor.rules;
        if pending.old.is_none() {
            let tables = rows.iter().filter(|r| r.state != DynState::Dropped).count();
            if tables as u64 >= rules.max_tables {
                return Err(DynModelError::Limit {
                    what: "tables",
                    limit: rules.max_tables,
                });
            }
        }
        // A drop always goes: it frees names, and makes no new shape.
        let Some(new) = &pending.new else {
            return Ok(());
        };
        may_change(rules, 1, self.pool()).await?;
        crate::model::room_for(new.columns.len(), self.pool())
    }

    /// The table of old rows has room for `new` already.
    fn keeps_old_rows(
        &self,
        stored: &DynModelSpec,
        new: &DynModelSpec,
        rows: &[DynTable],
    ) -> Result<(), DynModelError> {
        let table = |s: &DynModelSpec| s.old_rows.as_ref().map(|k| (k.table.clone(), k.stopped));
        let paused = stored.old_rows.clone().filter(|k| k.stopped);
        let paused = paused.map(|k| k.only(&new.columns));
        if table(stored) != table(new) || (paused.is_some() && paused != new.old_rows) {
            return Err(invalid(
                self.table,
                "use `keep_old_rows` or `stop_keeping` for its old rows",
            ));
        }
        // A look makes no room there.
        let Some(keep) = new.keeps().filter(|_| self.look.is_none()) else {
            return Ok(());
        };
        let there = rows.iter().find(|r| r.name == keep.table.as_str());
        let there = there.map(DynTable::table_spec).transpose()?;
        let (places, wide) = fit(new, there.as_ref(), &BTreeSet::new())?;
        if Some(&wide) == there.as_ref() && Some(&places) == new.old_rows.as_ref() {
            return Ok(());
        }
        Err(DynModelError::Stale {
            table: self.table.to_string(),
        })
    }

    /// The live table is what the row says, so the change starts from there.
    fn is_as_stored(
        &self,
        pending: &Pending,
        at_old: Option<&Found>,
        at_new: Option<&Found>,
    ) -> Result<(), DynModelError> {
        let (old_name, new_name) = pending.names();
        if let Some(to) = new_name.filter(|n| Some(*n) != old_name && at_new.is_some()) {
            return Err(DynModelError::Exists {
                table: to.to_string(),
            });
        }
        let Some(old) = &pending.old else {
            return Ok(());
        };
        let why = differs(at_old, old, self.editor.target.kind());
        // A drop of what is there or gone is what the caller wants anyway.
        match why.filter(|_| pending.new.is_some()) {
            None => Ok(()),
            Some(why) => Err(self.drifted(why)),
        }
    }

    /// The formulas with a name that `new` begins to use are the stored ones.
    async fn known_formulas(
        &self,
        old: Option<&DynModelSpec>,
        new: &DynModelSpec,
    ) -> Result<(), DynModelError> {
        fn used(s: &DynModelSpec) -> Vec<&DynFormula> {
            functions::used(|see| s.each(see))
        }
        let before = old.map(used).unwrap_or_default();
        let mut new = used(new);
        new.retain(|f| !before.contains(f));
        if new.is_empty() {
            return Ok(());
        }
        functions::check_stored(self.table, new, &self.editor.functions().await?)
    }

    fn drifted(&self, why: String) -> DynModelError {
        DynModelError::Drifted {
            table: self.table.to_string(),
            why,
        }
    }

    /// The calculated columns whose live formula is not the one of the last change.
    async fn changed_formulas(
        &self,
        row: Option<&DynTable>,
        at: Option<&Found>,
    ) -> Result<Vec<DynIdent>, DynModelError> {
        let (Some(row), Some(at)) = (row, at) else {
            return Ok(Vec::new());
        };
        changed_formulas(row, &at.table, self.pool()).await
    }

    fn answer_spec(
        &self,
        table: &DynIdent,
        source: &DynSource,
        specs: &Specs,
    ) -> Result<DynModelSpec, DynModelError> {
        let find = |t: &DynIdent| specs.get(t.as_str());
        let target = &self.editor.target;
        let spec = answer_spec(table, source, find, target.kind());
        // Its SQL is not too long; a view's is written again under its names.
        let query = source.query().ok_or("it has no query");
        let short = |s| view_query(target, query?, find).map(|_| s);
        spec.and_then(short).map_err(|why| invalid(table, why))
    }

    /// The objects whose query reads the table, changed to follow it. An error
    /// when one of them could not go on.
    fn readers_after(&self, p: &Pending, rows: &[DynTable]) -> Result<Vec<Reader>, DynModelError> {
        let (old, new) = p.names();
        let names = [old, new];
        // `unused` names them all when the table goes.
        let Some(new) = &p.new else {
            return Ok(Vec::new());
        };
        let specs = self.specs_after(p, rows);
        let made_again = !p.steps.iter().all(is_unseen);
        let (mut out, mut by) = (Vec::new(), Vec::new());
        // A crash may have come before or after a new name was stored.
        for (r, was, mut source) in reading(rows, names) {
            let named = named(r);
            if r.pending.is_some() {
                return Err(DynModelError::Busy {
                    table: r.name.clone(),
                });
            }
            if let Some(to) = &p.follows {
                let mut follows = source.clone();
                let q = follows.query_mut().expect("it reads by a query");
                q.each_mut(&mut |e| redefine(e, to));
                if follows != source {
                    if !was.is_view() {
                        // Its own change comes later in the same call.
                        continue;
                    }
                    if made_again {
                        source = follows;
                    }
                }
            }
            let q = source.query_mut().expect("it reads by a query");
            if let Some(old) = old {
                q.rename_table(old, &new.table);
            }
            for step in &p.steps {
                if let DynStep::RenameColumn { from, to } = step {
                    q.rename_column(&new.table, from, to);
                }
            }
            let before = p.old.iter().flat_map(|s| &s.columns);
            let mut gone = before.filter(|c| new.column(c.name.as_str()).is_none());
            if let Some(c) = gone.find(|c| q.reads(&new.table, &c.name)) {
                return Err(DynModelError::StillUsed {
                    what: format!("{}.{}", new.table, c.name),
                    by: vec![named],
                });
            }
            let mut spec = self.answer_spec(&was.table, &source, &specs).map_err(|e| {
                let why = match e {
                    DynModelError::InvalidSpec { why, .. } => why,
                    e => e.to_string(),
                };
                DynModelError::Breaks {
                    table: new.table.to_string(),
                    by: named.clone(),
                    why,
                }
            })?;
            spec.indexes.clone_from(&was.indexes);
            // The stored rows of a summary table have their types already.
            if !spec.is_view() && spec.columns != was.columns {
                by.push(named);
                continue;
            }
            out.push(Reader {
                row: r.clone(),
                spec,
            });
        }
        if by.is_empty() {
            return Ok(out);
        }
        Err(DynModelError::StillUsed {
            what: self.table.to_string(),
            by,
        })
    }

    /// The views this change makes or drops.
    fn views(&self, p: &Pending, rows: &[DynTable]) -> Result<Vec<ViewChange>, DynModelError> {
        let specs = self.specs_after(p, rows);
        let find = |t: &DynIdent| specs.get(t.as_str());
        let make = |spec: &DynModelSpec| {
            let source = spec.source.as_ref().expect("a view");
            let query = source.query().expect("a view has one");
            let query = view_query(&self.editor.target, query, find);
            let query = query.map_err(|why| invalid(&spec.table, why))?;
            Ok::<_, DynModelError>(ViewChange::Make {
                name: spec.table.to_string(),
                query,
            })
        };
        let mut out = Vec::new();
        if let Some(new) = p.new.as_ref().filter(|s| s.is_view()) {
            out.push(make(new)?);
        }
        if let Some(old) = p.old.as_ref().filter(|s| s.is_view()) {
            if p.new.as_ref().is_none_or(|n| n.table != old.table) {
                let name = old.table.to_string();
                out.push(ViewChange::Drop { name });
            }
        }
        if !p.steps.iter().all(is_unseen) {
            for r in self.readers.iter().filter(|r| r.spec.is_view()) {
                out.push(make(&r.spec)?);
            }
        }
        Ok(out)
    }

    /// The rows fit the new columns. The database would refuse most of these
    /// too, after MySQL committed the steps before.
    async fn data_fits(&self, old: &DynModelSpec, pending: &Pending) -> Result<(), DynModelError> {
        let new = pending.new.as_ref().expect("a changed table");
        let bad = |why: String| Err(invalid(&new.table, why));
        let model = DynModel::from_spec(old, ReflectOptions::default(), self.pool()).await?;
        for step in &pending.steps {
            match step {
                DynStep::AddColumn(c) => {
                    let c = new.column(c.as_str()).expect("planned");
                    if !c.nullable
                        && c.default.is_none()
                        && model.objects().exists(self.pool()).await?
                    {
                        return bad(format!(
                            "the table has rows, so the new column `{}` must be nullable or have a default",
                            c.name
                        ));
                    }
                }
                DynStep::ChangeNullable(name) => {
                    let c = new.column(name.as_str()).expect("planned");
                    let empty = model.objects().filter(&format!("{name}__isnull"), true);
                    if !c.nullable && empty.exists(self.pool()).await? {
                        return bad(format!("`{name}` is empty in some rows: fill them first"));
                    }
                }
                DynStep::ChangeType(name) => {
                    let c = new.column(name.as_str()).expect("planned");
                    let (low, high) = match c.ty.field_type() {
                        FieldType::I16 => (i64::from(i16::MIN), i64::from(i16::MAX)),
                        FieldType::I32 => (i64::from(i32::MIN), i64::from(i32::MAX)),
                        _ => continue,
                    };
                    for (lookup, end) in [("lt", low), ("gt", high)] {
                        let key = format!("{name}__{lookup}");
                        let past = model.objects().filter(&key, SqlValue::I64(end));
                        if past.exists(self.pool()).await? {
                            return bad(format!("`{name}` has a number that does not fit"));
                        }
                    }
                }
                // Other tables wait for this one, so the database's own no is too late.
                DynStep::AddCheck(name) if pending.follows.is_some() => {
                    if self.breaks(old, new, name).await? {
                        return bad(format!("some of its rows break the rule `{name}` then"));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Some row of `old` breaks the check `name` of `new`, by the formulas of `new`.
    async fn breaks(
        &self,
        old: &DynModelSpec,
        new: &DynModelSpec,
        name: &DynIdent,
    ) -> Result<bool, DynModelError> {
        let check = new.checks.iter().find(|c| c.name == *name);
        let mut broken = check.expect("planned").condition.clone().negate();
        broken.each_mut(&mut |e| {
            let DynExpr::Column(c) = e else { return };
            let calculated = new.column(c.as_str()).and_then(|c| c.generated.clone());
            if let Some(formula) = calculated {
                *e = formula;
            }
        });
        // A deleted row has to keep the rule too.
        let mut all = old.clone();
        all.soft_delete = None;
        let model = DynModel::from_spec(&all, ReflectOptions::default(), self.pool()).await?;
        let rows = model.objects().with_secrets().where_(broken);
        rows.exists(self.pool()).await
    }

    /// The specs of what a query may read once `p` is done.
    fn specs_after(&self, p: &Pending, rows: &[DynTable]) -> Specs {
        if let Some(after) = self.look {
            return after.clone();
        }
        let mut specs = specs_after(p, rows);
        // The tables that did not follow yet: a view is made again with each.
        if let Some(to) = &p.follows {
            for s in specs.values_mut().filter(|s| s.source.is_none()) {
                if let Ok(Some(new)) = s.redefined(to) {
                    *s = new;
                }
            }
        }
        specs
    }

    /// The one check of what uses the table: stored specs and the database,
    /// as MySQL and SQLite let a used table go.
    fn unused(
        &self,
        pending: &Pending,
        rows: &[DynTable],
        found: Option<&Found>,
    ) -> Result<(), DynModelError> {
        let drops = pending.new.is_none();
        let reshapes = pending.steps.iter().any(|s| {
            matches!(
                s,
                DynStep::DropColumn(_)
                    | DynStep::ChangeType(_)
                    | DynStep::RenameColumn { .. }
                    | DynStep::RenameTable { .. }
            )
        });
        let mut by = BTreeSet::new();
        if drops {
            by.extend(reading(rows, [Some(self.table), None]).map(|(r, ..)| named(r)));
        }
        if let Some(f) = found.filter(|_| drops || reshapes) {
            // Ours are made again; `readers_after` asks about them.
            let ours = |v: &String| rows.iter().any(|r| r.name == *v && r.kind == KINDS[1]);
            let views = f.views.iter().filter(|v| !ours(v));
            by.extend(views.map(|v| format!("view {v}")));
            if drops {
                by.extend(f.tables.iter().map(|t| format!("table {t}")));
            }
        }
        let renames = pending
            .steps
            .iter()
            .any(|s| matches!(s, DynStep::RenameTable { .. }));
        if drops || renames {
            let keeps = |s: DynModelSpec| s.keeps().is_some_and(|k| k.table == *self.table);
            let there = rows.iter().filter(|r| r.state != DynState::Dropped);
            let there = there.filter(|r| r.table_spec().is_ok_and(keeps));
            by.extend(there.map(|r| format!("the old rows of {}", r.name)));
        }
        if drops || renames {
            // A newer version wrote them, so only their text can tell.
            let unread = rows.iter().filter(|r| r.table_spec().is_err());
            let named_there = unread.filter(|r| {
                r.state != DynState::Dropped
                    && r.name != self.table.as_str()
                    && names(&r.spec, self.table.as_str())
            });
            by.extend(named_there.map(named));
        }
        for r in pointing_to(rows, self.table) {
            // Its old rows stay when it goes.
            if drops && r.kind != KINDS[3] {
                by.insert(format!("table {}", r.name));
            } else if renames && r.pending.is_some() {
                return Err(DynModelError::Busy {
                    table: r.name.clone(),
                });
            }
        }
        if by.is_empty() {
            return Ok(());
        }
        Err(DynModelError::StillUsed {
            what: self.table.to_string(),
            by: by.into_iter().collect(),
        })
    }

    /// Store the start of the change. It waits for no refresh, as it holds the
    /// migrate lock: one that runs ends the change, and one that comes later
    /// finds the table not ready.
    async fn claim(&self, row: &mut DynTable, p: &Pending) -> Result<(), DynModelError> {
        let pool = self.pool().clone();
        let mut mine = row.clone();
        let stored = atomic(&pool, {
            let pool = pool.clone();
            move |_tx| {
                Box::pin(async move {
                    lock_now(&mine.name, &pool).await?;
                    store(&mut mine, &pool).await?;
                    Ok::<_, DynModelError>(mine)
                })
            }
        });
        *row = stored.await.map_err(|e| busy(self.table, e))?;
        for r in self.readers.iter().filter(|r| !r.spec.is_view()) {
            let free = lock_now(&r.row.name, &pool).await;
            if let Err(e) = free {
                self.release(row.clone(), p).await?;
                return Err(busy(self.table, e));
            }
        }
        Ok(())
    }

    /// Nothing ran: the row is as before.
    async fn release(&self, row: DynTable, pending: &Pending) -> Result<(), DynModelError> {
        match &self.was {
            // A half-done change of which nothing ran is over.
            Some(was) if was.pending.is_some() => {
                let mut was = was.clone();
                was.pending = None;
                was.state = match &pending.old {
                    Some(old) => {
                        was.spec = json(old);
                        DynState::Ready
                    }
                    None => DynState::Dropped,
                };
                store(&mut was, self.pool()).await
            }
            Some(was) => store(&mut was.clone(), self.pool()).await,
            None => {
                row.delete(self.pool()).await?;
                Ok(())
            }
        }
    }

    /// It ran to its end: the row, the relations of other tables and the
    /// history, in one transaction.
    async fn record(
        &mut self,
        mut row: DynTable,
        p: Pending,
        live: Option<&LiveTable>,
    ) -> Result<DynTable, DynModelError> {
        let pool = self.pool().clone();
        let who = p.who.clone();
        row.version += 1;
        row.pending = None;
        match &p.new {
            Some(new) => {
                row.state = DynState::Ready;
                row.spec = json(new);
                row.formulas = formulas_of(new, live, &pool).await?;
            }
            None => row.state = DynState::Dropped,
        }
        let source = |s: &Option<DynModelSpec>| s.as_ref().and_then(|s| s.source.clone());
        // The answer of another query says nothing about this one.
        let forget = source(&p.old).is_some() && source(&p.old) != source(&p.new);
        let readers = mem::take(&mut self.readers);
        let name = p.new.as_ref().or(p.old.as_ref()).expect("a spec");
        let name = name.table.to_string();
        let change = DynChange {
            id: Auto::default(),
            kind: row.kind.clone(),
            name: name.clone(),
            who,
            at: Utc::now(),
            before: p.old.as_ref().map(json),
            after: p.new.as_ref().map(json),
            steps: json(&p.steps),
        };
        // A name in use before may still have rights, given while it was being dropped.
        let anew = p.old.is_none() && row.version > 1;
        let over = (p.new.is_none() || anew).then(|| name.clone());
        let moved = (name != row.name).then_some(name);
        let on = pool.clone();
        let held = Held::on(&pool).await?;
        let (log, steps) = (self.editor.log, p.steps);
        atomic(&pool, move |_tx| {
            Box::pin(async move {
                let pool = &on;
                if let Some(to) = moved {
                    let from = mem::replace(&mut row.name, to);
                    move_name(&from, &mut row, pool).await?;
                    held.rename(&from, &row.name, pool).await?;
                }
                if let Some(gone) = over {
                    held.forget(&gone, pool).await?;
                }
                store(&mut row, pool).await?;
                for Reader { mut row, spec } in readers {
                    row.spec = json(&spec);
                    row.version += 1;
                    store(&mut row, pool).await?;
                }
                if let Some(id) = row.id.get().copied().filter(|_| forget) {
                    match row.state {
                        DynState::Dropped => forget_note(id, pool).await?,
                        _ => forget_results(id, pool).await?,
                    }
                }
                let mut change = change;
                change.insert(pool).await?;
                if let Some(log) = log {
                    log(&row, &change, &steps, pool).await?;
                }
                Ok::<_, DynModelError>(row)
            })
        })
        .await
    }
}

/// The tenant has `more` changes left for today.
pub(super) async fn may_change(
    rules: &TableRules,
    more: u64,
    pool: &Pool,
) -> Result<(), DynModelError> {
    let day_ago = Utc::now() - chrono::Duration::days(1);
    let changes = DynChange::objects()
        .where_(DynChange::at.gt(day_ago))
        .count(pool)
        .await?;
    if u64::try_from(changes).unwrap_or(0).saturating_add(more) <= rules.max_changes {
        return Ok(());
    }
    Err(DynModelError::Limit {
        what: "changes per day",
        limit: rules.max_changes,
    })
}

/// Lock the row of `name` until the block ends, or fail at once when a refresh
/// holds it.
async fn lock_now(name: &str, pool: &Pool) -> Result<(), DynModelError> {
    let row = DynTable::objects().where_(DynTable::name.eq(name.to_owned()));
    row.nowait().silent_on_sqlite().fetch(pool).await?;
    Ok(())
}

/// [`DynModelError::Busy`] for a lock that another transaction holds.
fn busy(table: &DynIdent, e: DynModelError) -> DynModelError {
    match e {
        DynModelError::Exec(e) if is_lock_wait(&e) => DynModelError::Busy {
            table: table.to_string(),
        },
        e => e,
    }
}

/// Wait for a refresh of `table` to end, before the change takes the migrate
/// lock that others need.
async fn not_refreshing(table: &DynIdent, pool: &Pool) -> Result<(), DynModelError> {
    let until = Instant::now() + REFRESH_WAIT;
    loop {
        match lock_now(table.as_str(), pool)
            .await
            .map_err(|e| busy(table, e))
        {
            Err(DynModelError::Busy { .. }) if Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            done => return done,
        }
    }
}

/// The specs of what a query may read now.
pub(super) fn specs_in(rows: &[DynTable]) -> Specs {
    let ready = rows.iter().filter(|r| r.state == DynState::Ready);
    let named = ready.filter_map(|r| Some((r.name.clone(), r.table_spec().ok()?)));
    named.collect()
}

/// The same once `p` is done.
fn specs_after(p: &Pending, rows: &[DynTable]) -> Specs {
    let mut specs = specs_in(rows);
    let (old, new) = p.names();
    for name in [old, new].into_iter().flatten() {
        specs.remove(name.as_str());
    }
    if let (Some(old), Some(new)) = (old, new) {
        specs.values_mut().for_each(|s| point_to(s, old, new));
    }
    if let Some(new) = &p.new {
        specs.insert(new.table.to_string(), new.clone());
    }
    specs
}

/// The text of each formula and the server that wrote it: another version may
/// write the same formula another way.
#[derive(serde::Serialize, serde::Deserialize)]
struct Formulas {
    server: String,
    of: BTreeMap<String, Option<String>>,
}

async fn formulas_of(
    spec: &DynModelSpec,
    live: Option<&LiveTable>,
    pool: &Pool,
) -> Result<Option<Value>, DynModelError> {
    let calculated = spec.columns.iter().filter(|c| c.generated.is_some());
    let of = calculated.map(|c| (c.name.to_string(), live_formula(live, &c.name)));
    let of: BTreeMap<_, _> = of.collect();
    if of.is_empty() {
        return Ok(None);
    }
    let server = server_version(pool).await?;
    Ok(Some(json(&Formulas { server, of })))
}

/// The calculated columns of `live` whose formula someone changed since the
/// last change of the table.
pub(super) async fn changed_formulas(
    row: &DynTable,
    live: &LiveTable,
    pool: &Pool,
) -> Result<Vec<DynIdent>, DynModelError> {
    let stored = row.formulas.clone().map(serde_json::from_value::<Formulas>);
    let Some(Ok(stored)) = stored else {
        return Ok(Vec::new());
    };
    if stored.server != server_version(pool).await? {
        return Ok(Vec::new());
    }
    let names = stored
        .of
        .into_iter()
        .map(|(n, was)| Ok((DynIdent::new(n)?, was)));
    let names = names.collect::<Result<Vec<_>, DynModelError>>()?;
    let other = |(n, was): (DynIdent, _)| (live_formula(Some(live), &n) != was).then_some(n);
    Ok(names.into_iter().filter_map(other).collect())
}

/// Free `row`'s new name, keep the old one's version, and point the other
/// tables' relations to the new one.
async fn move_name(from: &str, row: &mut DynTable, pool: &Pool) -> Result<(), DynModelError> {
    let rows = DynTable::objects().fetch(pool).await?;
    if let Some(gone) = rows.iter().find(|r| r.name == row.name) {
        row.version = row.version.max(gone.version + 1);
        gone.delete(pool).await?;
    }
    store(row, pool).await?;
    let mut left = DynTable::blank(from);
    left.version = row.version;
    store(&mut left, pool).await?;
    let (from, to) = (DynIdent::new(from)?, DynIdent::new(row.name.as_str())?);
    for r in pointing_to(&rows, &from).filter(|r| r.name != from.as_str()) {
        let mut other = r.clone();
        let mut spec = other.table_spec()?;
        point_to(&mut spec, &from, &to);
        other.spec = json(&spec);
        other.version += 1;
        store(&mut other, pool).await?;
    }
    Ok(())
}

/// The objects whose query reads one of `tables`.
fn reading<'r>(
    rows: &'r [DynTable],
    tables: [Option<&'r DynIdent>; 2],
) -> impl Iterator<Item = (&'r DynTable, DynModelSpec, DynSource)> {
    let ready = rows.iter().filter(|r| r.state != DynState::Dropped);
    ready.filter_map(move |r| {
        let spec = r.table_spec().ok()?;
        let source = spec.source.clone()?;
        let reads = source.query()?.tables().any(|t| tables.contains(&Some(t)));
        reads.then_some((r, spec, source))
    })
}

/// `table ud_a`, `view ud_best` or `summary table ud_totals`, for an error.
pub(super) fn named(row: &DynTable) -> String {
    let what = match row.kind.as_str() {
        kind if kind == KINDS[1] => "view",
        kind if kind == KINDS[2] => "summary table",
        _ => "table",
    };
    format!("{what} {}", row.name)
}

/// `v` has the text `name` somewhere.
fn names(v: &Value, name: &str) -> bool {
    match v {
        Value::String(s) => s == name,
        Value::Array(all) => all.iter().any(|v| names(v, name)),
        Value::Object(all) => all.values().any(|v| names(v, name)),
        _ => false,
    }
}

/// The other tables with a relation to `table`, by their stored specs, and that
/// of its old rows.
fn pointing_to<'r>(
    rows: &'r [DynTable],
    table: &'r DynIdent,
) -> impl Iterator<Item = &'r DynTable> {
    rows.iter().filter(move |r| {
        r.state != DynState::Dropped
            && r.name != table.as_str()
            && r.table_spec().is_ok_and(|s| {
                let to =
                    |c: &crate::DynColumn| c.references.as_ref().is_some_and(|r| r.table == *table);
                s.columns.iter().any(to)
                    || matches!(&s.source, Some(DynSource::OldRows(of)) if of == table)
            })
    })
}

fn point_to(spec: &mut DynModelSpec, from: &DynIdent, to: &DynIdent) {
    for r in spec
        .columns
        .iter_mut()
        .filter_map(|c| c.references.as_mut())
    {
        if r.table == *from {
            r.table = to.clone();
        }
    }
    if let Some(DynSource::OldRows(of)) = &mut spec.source {
        if of == from {
            of.clone_from(to);
        }
    }
}

/// `spec` with a column renamed everywhere it is named. A name that hid the
/// column goes, so the mark takes over.
fn renamed_column(spec: &DynModelSpec, from: &DynIdent, to: &DynIdent) -> DynModelSpec {
    let mut out = spec.clone();
    let swap = |n: &mut DynIdent| {
        if n == from {
            n.clone_from(to);
        }
    };
    for c in &mut out.columns {
        if c.name == *from {
            c.secret |= c.is_hidden();
        }
        swap(&mut c.name);
        if let Some(formula) = &mut c.generated {
            formula.rename_column(from, to);
        }
    }
    for i in &mut out.indexes {
        i.columns.iter_mut().for_each(|c| swap(&mut c.name));
        i.include.iter_mut().for_each(swap);
        if let Some(only) = &mut i.only {
            only.rename_column(from, to);
        }
    }
    out.soft_delete.iter_mut().for_each(swap);
    out.touched.iter_mut().for_each(swap);
    if let Some(keep) = &mut out.old_rows {
        keep.rename_column(from, to);
    }
    for c in &mut out.checks {
        c.condition.rename_column(from, to);
    }
    out
}

pub(super) fn json(v: &impl serde::Serialize) -> Value {
    serde_json::to_value(v).expect("specs and steps serialise")
}

/// What a change writes. Not the label: people may set it meanwhile.
const OWN: [&str; 9] = [
    "name",
    "kind",
    "format",
    "state",
    "version",
    "spec",
    "formulas",
    "pending",
    "updated_at",
];

pub(super) async fn store(row: &mut DynTable, pool: &Pool) -> Result<(), DynModelError> {
    let deep = depth(&row.spec).max(row.pending.as_ref().map_or(0, depth));
    let saved = match row.id.get() {
        Some(_) => row.save_partial(&OWN, pool).await.map(drop),
        None => row.insert(pool).await.map(drop),
    };
    saved.map_err(|e| match deep > MARIADB_JSON {
        true => DynModelError::InvalidSpec {
            table: row.name.clone(),
            why: "a formula is nested deeper than this database stores: put a part of it in a \
                  column of its own"
                .to_owned(),
        },
        false => e.into(),
    })
}

/// MariaDB stores no JSON with more levels.
const MARIADB_JSON: usize = 31;

/// How many lists and objects stand inside each other.
fn depth(v: &Value) -> usize {
    match v {
        Value::Array(all) => 1 + all.iter().map(depth).max().unwrap_or(0),
        Value::Object(all) => 1 + all.values().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}
