//! Formulas with a name, stored once and used by tables, views and queries. On
//! PostgreSQL each is a function too, for other tools; rustango never calls it.

use rustango::__dynmodels::{
    apply_change, column_slot, own_function, ChangeError, Changer, Found, FunctionChange,
    TableChange,
};
use rustango::core::Column as _;
use rustango::sql::{atomic, FetcherPool as _, Pool};
use rustango::Auto;

use super::ask::answer_spec;
use super::change::{json, may_change, named, specs_in, Pending};
use super::models::{DynChange, DynSavedFormula, DynState, DynTable, FORMAT, FORMULA};
use super::{DataLoss, DynReader, TableEditor};
use crate::check::invalid;
use crate::expr::{formulas_of, redefine};
use crate::formula::lower;
use crate::spec::DynModelSpec;
use crate::{plan, DynExpr, DynFormula, DynFormulas, DynIdent, DynModelError, DynSource, DynStep};

/// The most formulas of one tenant.
const MAX_FORMULAS: usize = 200;

/// Every formula with a name in what `each` shows, also inside another one.
pub(super) fn used<'e>(each: impl FnOnce(&mut dyn FnMut(&'e DynExpr))) -> Vec<&'e DynFormula> {
    let mut out = Vec::new();
    each(&mut |e| formulas_of(e, &mut out));
    out
}

/// `all` have the definitions that are stored now.
pub(super) fn check_stored<'f>(
    who: &DynIdent,
    all: impl IntoIterator<Item = &'f DynFormula>,
    stored: &DynFormulas,
) -> Result<(), DynModelError> {
    for f in all {
        match stored.get(f.name.as_str()) {
            None => return Err(invalid(who, format!("there is no formula `{}`", f.name))),
            Some(now) if now != f => {
                let why = format!("the formula `{}` was changed: read it again", f.name);
                return Err(invalid(who, why));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

impl DynModelSpec {
    /// This spec with the definition `to`; `None` when nothing changes.
    fn redefined(&self, to: &DynFormula) -> Result<Option<Self>, DynModelError> {
        let mut new = self.clone();
        new.each_mut(&mut |e| redefine(e, to));
        if new == *self {
            return Ok(None);
        }
        // The columns of an answer follow its query.
        match new.source {
            Some(_) => Ok(Some(new)),
            None => new.recalculate().map(Some),
        }
    }
}

async fn stored(pool: &Pool) -> Result<Vec<DynSavedFormula>, DynModelError> {
    let rows = DynSavedFormula::objects().order_by(&[("name", false)]);
    Ok(rows.fetch(pool).await?)
}

/// What stands in the text of an object that is changed now, before and after.
fn specs_of(row: &DynTable) -> Vec<DynModelSpec> {
    let pending = row.pending.clone().map(serde_json::from_value::<Pending>);
    let (old, new) = match pending {
        Some(Ok(p)) => p.specs(),
        _ => (None, None),
    };
    let stored = row.table_spec().ok();
    [stored, old, new].into_iter().flatten().collect()
}

fn cannot_follow(row: &DynTable, to: &DynFormula, why: &str) -> DynModelError {
    invalid(&to.name, format!("{} cannot follow it: {why}", named(row)))
}

impl TableEditor {
    /// The formulas with a name, to parse a text with them:
    /// `functions.parse("margin(price, cost)")`.
    ///
    /// # Errors
    /// The query failed, or a newer version wrote one of them.
    pub async fn functions(&self) -> Result<DynFormulas, DynModelError> {
        let rows = stored(self.pool()).await?;
        rows.iter().map(DynSavedFormula::formula).collect()
    }

    /// The same as rows, with their labels.
    ///
    /// # Errors
    /// The query failed.
    pub async fn list_functions(&self) -> Result<Vec<DynSavedFormula>, DynModelError> {
        stored(self.pool()).await
    }

    /// What was changed of the formula `name`, the newest first.
    ///
    /// # Errors
    /// The query failed.
    pub async fn function_history(
        &self,
        name: &str,
        limit: i64,
    ) -> Result<Vec<DynChange>, DynModelError> {
        let rows = DynChange::objects()
            .where_(DynChange::kind.eq(FORMULA.to_owned()))
            .where_(DynChange::name.eq(name.to_owned()));
        let rows = rows.order_by(&[("id", true)]).limit(limit);
        Ok(rows.fetch(self.pool()).await?)
    }

    /// Store a formula with a name, so that others call it: `margin(price, cost)`.
    /// On PostgreSQL it is a function too, named `ud_margin` for the prefix `ud_`.
    ///
    /// # Errors
    /// [`DynModelError::InvalidSpec`], [`DynModelError::Exists`],
    /// [`DynModelError::Limit`], [`DynModelError::Busy`] and [`DynModelError::Ddl`].
    pub async fn create_function(
        &self,
        formula: &DynFormula,
        label: &str,
    ) -> Result<DynSavedFormula, DynModelError> {
        let label = label.chars().take(200).collect();
        let row = self.run_function(&formula.name, Ask::Create(formula, label));
        Ok(row.await?.expect("made"))
    }

    /// Give a formula another definition, everywhere it is used: calculated
    /// columns are filled in again, and views and rules made again. A summary
    /// table keeps its old answer until its next [`Self::refresh`].
    ///
    /// Everything is checked first. When a later step still fails, call it again
    /// with the same definition: it goes on with what is left.
    ///
    /// # Errors
    /// As [`Self::create_function`]; [`DynModelError::NotFound`], and the error of
    /// the table that cannot follow.
    pub async fn change_function(
        &self,
        formula: &DynFormula,
    ) -> Result<DynSavedFormula, DynModelError> {
        self.all_follow(&self.list().await?, formula)?;
        let row = self
            .run_function(&formula.name, Ask::Change(formula))
            .await?;
        // Tables first: what reads them follows on its own as far as it can.
        let mut rows = self.list().await?;
        rows.sort_by_key(|r| r.kind != super::models::KINDS[0]);
        for row in rows {
            let table = DynIdent::new(row.name.as_str())?;
            // A change of another table may have changed this one.
            let old = self.get(&row.name).await?.table_spec()?;
            let Some(new) = old.redefined(formula)? else {
                continue;
            };
            match new.source.as_ref().and_then(DynSource::query) {
                Some(q) => self.change_query(&table, q, &DynReader::app()).await?,
                None => self.apply(&old, &new, DataLoss::Refuse).await?,
            };
        }
        Ok(row.expect("changed"))
    }

    /// Every object can take the new definition, before anything changes.
    fn all_follow(&self, rows: &[DynTable], to: &DynFormula) -> Result<(), DynModelError> {
        let mut specs = specs_in(rows);
        for row in rows {
            if let Some(new) = self.follows(row, to)? {
                specs.insert(row.name.clone(), new);
            }
        }
        let find = |t: &DynIdent| specs.get(t.as_str());
        for row in rows {
            let (Some(new), old) = (specs.get(&row.name), row.table_spec()?) else {
                continue;
            };
            let Some(source) = new.source.as_ref().filter(|s| s.query().is_some()) else {
                continue;
            };
            let after = answer_spec(&new.table, source, find, self.target.kind());
            let after = after.map_err(|why| cannot_follow(row, to, &why))?;
            // Its stored rows keep their types until its own query changes.
            if *new == old && !old.is_view() && after.columns != old.columns {
                return Err(cannot_follow(row, to, "its columns would change"));
            }
        }
        Ok(())
    }

    fn follows(
        &self,
        row: &DynTable,
        to: &DynFormula,
    ) -> Result<Option<DynModelSpec>, DynModelError> {
        let old = row.table_spec()?;
        let what = |e: DynModelError| match e {
            DynModelError::InvalidSpec { why, .. } => cannot_follow(row, to, &why),
            e => e,
        };
        let Some(new) = old.redefined(to).map_err(what)? else {
            return Ok(None);
        };
        if row.state != DynState::Ready {
            return Err(DynModelError::HalfDone {
                table: row.name.clone(),
                why: super::FINISH.to_owned(),
            });
        }
        if new.source.is_none() {
            new.validate(self.target.kind()).map_err(what)?;
            plan(&old, &new).map_err(what)?;
        }
        Ok(Some(new))
    }

    /// Drop a formula with a name.
    ///
    /// # Errors
    /// [`DynModelError::NotFound`]; [`DynModelError::StillUsed`] while a table, a
    /// view or another formula calls it.
    pub async fn drop_function(&self, name: &DynIdent) -> Result<(), DynModelError> {
        self.run_function(name, Ask::Drop).await.map(drop)
    }

    async fn run_function(
        &self,
        name: &DynIdent,
        ask: Ask<'_>,
    ) -> Result<Option<DynSavedFormula>, DynModelError> {
        let own = self.function_name(name)?;
        let mut run = Run {
            editor: self,
            name,
            own: own.clone(),
            ask: Some(ask),
            done: None,
        };
        match apply_change(&self.target, &[own.as_str()], &mut run).await {
            Ok(done) => done,
            Err(e) => Err(run.ddl_error(e)),
        }
    }

    /// The name of its function on PostgreSQL.
    fn function_name(&self, name: &DynIdent) -> Result<DynIdent, DynModelError> {
        DynIdent::new(format!("{}{name}", self.rules.prefix()))
    }
}

enum Ask<'a> {
    Create(&'a DynFormula, String),
    Change(&'a DynFormula),
    Drop,
}

/// What to store when the database is done.
struct Done {
    /// The first is the changed one, then those that call it.
    save: Vec<DynSavedFormula>,
    gone: Option<DynSavedFormula>,
    before: Option<serde_json::Value>,
}

struct Run<'a> {
    editor: &'a TableEditor,
    name: &'a DynIdent,
    own: DynIdent,
    ask: Option<Ask<'a>>,
    done: Option<Done>,
}

impl Run<'_> {
    fn ddl_error(&self, e: ChangeError) -> DynModelError {
        let table = self.name.to_string();
        match e {
            ChangeError::Busy => DynModelError::Busy { table },
            ChangeError::Failed(why) | ChangeError::NotBegun(why) => {
                DynModelError::Ddl { table, why }
            }
        }
    }

    /// `f` as a function of its own.
    fn function(&self, f: &DynFormula) -> Result<FunctionChange, DynModelError> {
        let mut args = Vec::with_capacity(f.args.len());
        for a in &f.args {
            args.push((a.name.to_string(), a.ty.field_type()));
        }
        let find = |join: Option<&str>, name: &str| {
            let place = f.args.iter().position(|a| a.name.as_str() == name)?;
            let a = &f.args[place];
            let slot = column_slot(place, a.ty.field_type())?;
            join.is_none().then(|| a.source(slot))
        };
        let (body, is) = lower(&f.formula, &find).map_err(|why| invalid(&f.name, why))?;
        Ok(FunctionChange::Make {
            name: self.editor.function_name(&f.name)?.to_string(),
            args,
            gives: is.ty.field_type(),
            body,
        })
    }

    /// Who calls it, by the stored specs.
    async fn users(&self, rows: &[DynSavedFormula]) -> Result<Vec<String>, DynModelError> {
        let calls = |all: Vec<&DynFormula>| all.iter().any(|f| f.name == *self.name);
        let mut by = Vec::new();
        for r in rows.iter().filter(|r| r.name != self.name.as_str()) {
            let f = r.formula()?;
            if calls(used(|see| f.formula.each(see))) {
                by.push(format!("formula {}", r.name));
            }
        }
        for t in self.editor.list().await? {
            if specs_of(&t).iter().any(|s| calls(used(|see| s.each(see)))) {
                by.push(named(&t));
            }
        }
        Ok(by)
    }
}

impl Changer for Run<'_> {
    type Out = Option<DynSavedFormula>;
    type Error = DynModelError;

    async fn decide(&mut self, _: Vec<Option<Found>>) -> Result<TableChange, DynModelError> {
        let pool = self.editor.pool();
        let rows = stored(pool).await?;
        let mut row = rows.iter().find(|r| r.name == self.name.as_str()).cloned();
        let mut change = TableChange::default();
        let ask = self.ask.take().expect("asked once");
        let new = match &ask {
            Ask::Create(f, _) | Ask::Change(f) => Some(*f),
            Ask::Drop => None,
        };
        if row.is_none() && !matches!(ask, Ask::Create(..)) {
            return Err(DynModelError::NotFound {
                table: self.name.to_string(),
            });
        }
        let exists = || DynModelError::Exists {
            table: self.name.to_string(),
        };
        if row.is_none() {
            // Another tool's function of this name stays its own.
            let there = own_function(&self.editor.target, self.own.as_str()).await;
            let there = there.map_err(|e| self.ddl_error(ChangeError::Failed(e)))?;
            if there == Some(false) {
                return Err(exists());
            }
        }
        let before = row.as_ref().map(|r| r.spec.clone());
        let Some(new) = new else {
            let by = self.users(&rows).await?;
            if !by.is_empty() {
                return Err(DynModelError::StillUsed {
                    what: self.name.to_string(),
                    by,
                });
            }
            change.functions.push(FunctionChange::Drop {
                name: self.own.to_string(),
            });
            self.done = Some(Done {
                save: Vec::new(),
                gone: row,
                before,
            });
            return Ok(change);
        };
        new.result()?;
        let all = rows.iter().map(DynSavedFormula::formula);
        let all = all.collect::<Result<DynFormulas, _>>()?;
        check_stored(self.name, used(|see| new.formula.each(see)), &all)?;
        if let Ask::Create(_, label) = ask {
            if row.is_some() {
                return Err(exists());
            }
            if rows.len() >= MAX_FORMULAS {
                return Err(DynModelError::Limit {
                    what: "formulas",
                    limit: MAX_FORMULAS as u64,
                });
            }
            row = Some(DynSavedFormula {
                id: Auto::default(),
                name: self.name.to_string(),
                kind: FORMULA.to_owned(),
                format: FORMAT,
                label,
                version: 0,
                spec: serde_json::Value::Null,
                created_at: Auto::default(),
                updated_at: Auto::default(),
            });
        }
        may_change(&self.editor.rules, pool).await?;
        let mut row = row.expect("found or new");
        row.spec = json(new);
        let mut save = vec![row];
        change.functions.push(self.function(new)?);
        for r in rows.iter().filter(|r| r.name != self.name.as_str()) {
            let old = r.formula()?;
            let mut f = old.clone();
            f.formula.each_mut(&mut |e| redefine(e, new));
            if f == old {
                continue;
            }
            // It may give another type now, or call itself in a circle.
            f.result()?;
            change.functions.push(self.function(&f)?);
            let mut row = r.clone();
            row.spec = json(&f);
            save.push(row);
        }
        self.done = Some(Done {
            save,
            gone: None,
            before,
        });
        Ok(change)
    }

    async fn done(
        &mut self,
        _: Vec<Option<Found>>,
        failed: Option<ChangeError>,
    ) -> Result<Self::Out, DynModelError> {
        if let Some(e) = failed {
            return Err(self.ddl_error(e));
        }
        let Done { save, gone, before } = self.done.take().expect("decided");
        // The same definition again only goes on with what uses it.
        if save
            .first()
            .is_some_and(|r| Some(&r.spec) == before.as_ref())
        {
            return Ok(save.into_iter().next());
        }
        let pool = self.editor.pool().clone();
        let after = save.first().map(|r| r.spec.clone());
        let mut change = DynChange {
            id: Auto::default(),
            kind: FORMULA.to_owned(),
            name: self.name.to_string(),
            who: self.editor.who.clone(),
            at: chrono::Utc::now(),
            before,
            after,
            steps: json(&Vec::<DynStep>::new()),
        };
        let on = pool.clone();
        atomic(&pool, move |_tx| {
            Box::pin(async move {
                if let Some(gone) = gone {
                    gone.delete(&on).await?;
                }
                let mut first = None;
                for mut row in save {
                    row.version += 1;
                    row.save(&on).await?;
                    first.get_or_insert(row);
                }
                change.insert(&on).await?;
                Ok::<_, DynModelError>(first)
            })
        })
        .await
    }
}
