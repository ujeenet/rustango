//! One change, from the ask to the record. All of it runs under the migrate
//! lock: the row says `pending` before the first DDL, and `ready` after the last.

use rustango::__dynmodels::{apply_change, ChangeError, Changer, Found, LiveTable, ObjectChange};
use rustango::core::{Column as _, FieldType, SqlValue};
use rustango::sql::{atomic, CounterPool as _, FetcherPool as _, Pool};
use rustango::Auto;
use serde_json::Value;

use super::lower::{difference, leftover, old_constraints, Lower};
use super::models::{DynChange, DynState, DynTable, TABLE};
use super::rights::Held;
use super::{unknown, DataLoss, TableEditor};
use crate::check::invalid;
use crate::spec::DynModelSpec;
use crate::{plan, DynIdent, DynModel, DynModelError, DynPlan, DynStep, ReflectOptions};

/// What the caller wants.
pub(super) enum Ask {
    Create {
        spec: Box<DynModelSpec>,
        label: String,
    },
    Apply {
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
struct Pending {
    who: String,
    old: Option<DynModelSpec>,
    new: Option<DynModelSpec>,
    steps: Vec<DynStep>,
}

impl Pending {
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
            was.is_some() && was != formula(&self.new)
        })
    }

    /// The way back.
    fn reversed(self) -> Result<Self, DynModelError> {
        let steps = match (&self.old, &self.new) {
            (None, _) => vec![DynStep::DropTable],
            (_, None) => vec![DynStep::CreateTable],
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
                match renamed {
                    Some(step) => rename_steps(step, new, old),
                    None => reverse_plan(new, old)?,
                }
            }
        };
        Ok(Self {
            who: self.who,
            old: self.new,
            new: self.old,
            steps,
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
}

pub(super) async fn run(
    editor: &TableEditor,
    table: &DynIdent,
    ask: Ask,
    loss: DataLoss,
) -> Result<DynTable, DynModelError> {
    editor.rules.check_name(table)?;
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
    let mut run = Run {
        editor,
        table,
        ask: Some(ask),
        loss,
        row: None,
        was: None,
        pending: None,
        formulas: Vec::new(),
    };
    match apply_change(&editor.target, &names, &mut run).await {
        Ok(done) => done,
        Err(e) => Err(run.ddl_error(e)),
    }
}

impl Changer for Run<'_> {
    type Out = DynTable;
    type Error = DynModelError;

    async fn decide(&mut self, live: Vec<Option<Found>>) -> Result<ObjectChange, DynModelError> {
        let rows = DynTable::objects().fetch(self.pool()).await?;
        let mut row = rows.iter().find(|r| r.name == self.table.as_str()).cloned();
        let ask = self.ask.take().expect("asked once");
        let resuming = matches!(ask, Ask::Resume | Ask::Undo);
        if let Some(r) = &row {
            // Leaves what a newer version wrote alone, before anything is read.
            if r.state != DynState::Dropped {
                r.table_spec()?;
            }
        }
        let gone = row.as_ref().is_none_or(|r| r.state == DynState::Dropped);
        if gone && !matches!(ask, Ask::Create { .. }) {
            return Err(DynModelError::NotFound {
                table: self.table.to_string(),
            });
        }
        if !resuming && row.as_ref().is_some_and(|r| r.pending.is_some()) {
            return Err(self.half_done(super::FINISH));
        }
        let label = match &ask {
            Ask::Create { label, .. } => Some(label.clone()),
            _ => None,
        };
        let pending = self.begin(ask, row.as_ref(), &rows)?;
        let find = |name: Option<&DynIdent>| {
            let named = |f: &&Found| name.is_some_and(|n| f.table.name == n.as_str());
            live.iter().flatten().find(named)
        };
        let (old_name, new_name) = pending.names();
        let (at_old, at_new) = (find(old_name), find(new_name));
        if !resuming {
            self.limits(&pending, &rows).await?;
            self.is_as_stored(&pending, at_old, at_new)?;
            if let (Some(old), Some(_)) = (&pending.old, &pending.new) {
                self.data_fits(old, &pending).await?;
            }
        }
        self.unused(&pending, &rows, at_old.or(at_new))?;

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
        let change = lower.change(
            pending.old.as_ref(),
            pending.new.as_ref(),
            &pending.steps,
            now,
        )?;

        // Stored and committed before the first DDL: a crash finds it here.
        self.was.clone_from(&row);
        let mut claimed = row
            .take()
            .unwrap_or_else(|| DynTable::blank(self.table.as_str()));
        if let (Some(label), Some(spec)) = (label, &pending.new) {
            claimed.label = label;
            claimed.spec = json(spec);
            claimed.kind = TABLE.to_owned();
            claimed.format = super::models::FORMAT;
        }
        claimed.state = DynState::Pending;
        claimed.pending = Some(json(&pending));
        store(&mut claimed, self.pool()).await?;
        self.row = Some(claimed);
        self.pending = Some(pending);
        Ok(ObjectChange::Table(change))
    }

    async fn done(
        &mut self,
        live: Vec<Option<Found>>,
        failed: Option<ChangeError>,
    ) -> Result<DynTable, DynModelError> {
        let pending = self.pending.take().expect("decided");
        let row = self.row.take().expect("decided");
        let find = |s: Option<&DynModelSpec>| {
            let mut tables = live.iter().flatten().map(|f| &f.table);
            tables.find(|t| s.is_some_and(|s| t.name == s.table.as_str()))
        };
        let kind = self.editor.target.kind();
        let ended = is_now(
            &pending,
            kind,
            find(pending.old.as_ref()),
            find(pending.new.as_ref()),
        )
        .or_else(|| {
            let now = find(pending.new.as_ref());
            let mut same = self
                .formulas
                .iter()
                .filter(|(n, was)| *was == live_formula(now, n));
            let same = same.next().filter(|_| failed.is_some());
            same.map(|(n, _)| format!("`{n}` has its old formula"))
        });
        let Some(why) = ended else {
            return self.record(row, pending).await;
        };
        // A change that began before may have put a new formula there.
        let resumed = self.was.as_ref().is_some_and(|r| r.pending.is_some());
        let unknown_formula = resumed && !self.formulas.is_empty();
        let unchanged = !unknown_formula
            && match (&pending.old, find(pending.old.as_ref())) {
                (None, None) => find(pending.new.as_ref()).is_none(),
                (Some(old), Some(t)) => {
                    let as_before =
                        |(n, was): &(DynIdent, Option<String>)| *was == live_formula(Some(t), n);
                    difference(t, old, kind).is_none()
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
        Err(self.half_done(match failed {
            Some(ChangeError::Failed(e)) => e,
            Some(ChangeError::Busy) => "the table was busy".to_owned(),
            None => why,
        }))
    }
}

/// The server's text of a calculated column.
fn live_formula(live: Option<&LiveTable>, name: &DynIdent) -> Option<String> {
    let column = live?.columns.iter().find(|c| c.name == name.as_str())?;
    column.generated.clone()
}

/// `None` when the change ran to its end, else what is missing.
fn is_now(
    pending: &Pending,
    kind: rustango::sql::DialectKind,
    at_old: Option<&LiveTable>,
    at_new: Option<&LiveTable>,
) -> Option<String> {
    let Some(new) = &pending.new else {
        return at_old.map(|_| "the table is still there".to_owned());
    };
    let Some(live) = at_new else {
        return Some("the table is not there".to_owned());
    };
    let old = pending.old.as_ref();
    difference(live, new, kind)
        .or_else(|| old.and_then(|old| leftover(live, old, new)))
        .or_else(|| {
            let old_named = old_constraints(live, old?, new, kind);
            let (c, _) = old_named.first()?;
            Some(format!("a constraint of `{c}` has its old name"))
        })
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
            ChangeError::Failed(why) => DynModelError::Ddl { table, why },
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
        let taken = |name: &str| part_is_taken(name, self.table, rows);
        let out = match ask {
            Ask::Create { spec, .. } => {
                reused(self.table)?;
                if row.is_some_and(|r| r.state != DynState::Dropped) {
                    return Err(DynModelError::Exists {
                        table: self.table.to_string(),
                    });
                }
                start(None, Some(*spec), vec![DynStep::CreateTable])
            }
            Ask::Apply { old, new } => {
                let stored = stored()?;
                if stored != *old {
                    return Err(DynModelError::Stale {
                        table: self.table.to_string(),
                    });
                }
                let DynPlan { steps, losing } = plan(&stored, &new)?;
                self.may_lose(&losing)?;
                start(Some(stored), Some(*new), steps)
            }
            Ask::RenameColumn { from, to } => {
                let old = stored()?;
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
                self.may_lose(&[DynStep::DropTable])?;
                start(Some(stored()?), None, vec![DynStep::DropTable])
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
        let mut specs = std::collections::BTreeMap::new();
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
                return bad(format!("the name `{name}` is used by `{other}`"));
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
        let day_ago = chrono::Utc::now() - chrono::Duration::days(1);
        let changes = DynChange::objects()
            .where_(DynChange::at.gt(day_ago))
            .count(self.pool())
            .await?;
        if u64::try_from(changes).unwrap_or(0) >= rules.max_changes {
            return Err(DynModelError::Limit {
                what: "changes per day",
                limit: rules.max_changes,
            });
        }
        crate::model::room_for(new.columns.len())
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
        let why = match at_old {
            None => Some("the table is not there".to_owned()),
            Some(f) => difference(&f.table, old, self.editor.target.kind()),
        };
        // A drop of what is there or gone is what the caller wants anyway.
        match why.filter(|_| pending.new.is_some()) {
            None => Ok(()),
            Some(why) => Err(DynModelError::Drifted {
                table: self.table.to_string(),
                why,
            }),
        }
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
                _ => {}
            }
        }
        Ok(())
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
        let mut by = std::collections::BTreeSet::new();
        if let Some(f) = found.filter(|_| drops || reshapes) {
            by.extend(f.views.iter().map(|v| format!("view {v}")));
            if drops {
                by.extend(f.tables.iter().map(|t| format!("table {t}")));
            }
        }
        let renames = pending
            .steps
            .iter()
            .any(|s| matches!(s, DynStep::RenameTable { .. }));
        for r in pointing_to(rows, self.table) {
            if drops {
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
    async fn record(&self, mut row: DynTable, p: Pending) -> Result<DynTable, DynModelError> {
        let pool = self.pool().clone();
        let who = p.who.clone();
        row.version += 1;
        row.pending = None;
        match &p.new {
            Some(new) => {
                row.state = DynState::Ready;
                row.spec = json(new);
            }
            None => row.state = DynState::Dropped,
        }
        let name = p.new.as_ref().or(p.old.as_ref()).expect("a spec");
        let name = name.table.to_string();
        let change = DynChange {
            id: Auto::default(),
            kind: TABLE.to_owned(),
            name: name.clone(),
            who,
            at: chrono::Utc::now(),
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
        atomic(&pool, move |_tx| {
            Box::pin(async move {
                let pool = &on;
                if let Some(to) = moved {
                    let from = std::mem::replace(&mut row.name, to);
                    move_name(&from, &mut row, pool).await?;
                    held.rename(&from, &row.name, pool).await?;
                }
                if let Some(gone) = over {
                    held.forget(&gone, pool).await?;
                }
                store(&mut row, pool).await?;
                let mut change = change;
                change.insert(pool).await?;
                Ok::<_, DynModelError>(row)
            })
        })
        .await
    }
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

/// The other tables with a relation to `table`, by their stored specs.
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
    for c in &mut out.checks {
        c.condition.rename_column(from, to);
    }
    out
}

pub(super) fn json(v: &impl serde::Serialize) -> Value {
    serde_json::to_value(v).expect("specs and steps serialise")
}

async fn store(row: &mut DynTable, pool: &Pool) -> Result<(), DynModelError> {
    row.save(pool).await?;
    Ok(())
}
