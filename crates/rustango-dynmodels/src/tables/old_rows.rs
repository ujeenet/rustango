//! The table that keeps the old rows of another one. The database copies each
//! row there before it changes, so its columns must hold all that ever stood in
//! the first table: it only grows.

use std::collections::BTreeMap;

use rustango::__dynmodels::{trigger_names, DdlTarget, KeepOld, RowTriggers, TriggerChange};

use super::change::{self, Ask};
use super::{unknown, DataLoss, DynTable, TableEditor};
use crate::check::{invalid, MAX_DIGITS};
use crate::plan::retype;
use crate::spec::{DynColumn, DynModelSpec, DynOldRows};
use crate::{
    DynDecimal, DynIdent, DynIndex, DynModel, DynModelError, DynSource, DynType, ReflectOptions,
};

/// Its own columns: a key, the time of the change and `update` or `delete`.
const KEY: &str = "old_id";
const AT: &str = "old_at";
const WHAT: &str = "old_what";

impl TableEditor {
    /// Keep every row of `table` as it was before each update and delete, in
    /// the table `ud_prices_old` for `ud_prices`. The database does it, so it
    /// also sees what other tools change. Called again, it goes on where it
    /// stopped.
    ///
    /// The other table has its own rights, and nobody writes to it.
    ///
    /// # Errors
    /// As [`Self::apply`] and [`Self::create`]; [`DynModelError::InvalidSpec`]
    /// where the database cannot do it for this table.
    pub async fn keep_old_rows(&self, table: &DynIdent) -> Result<DynTable, DynModelError> {
        let old = self.get(table.as_str()).await?.table_spec()?;
        let mut new = old.clone();
        let into = DynIdent::new(format!("{table}_old"))?;
        let keep = || DynOldRows::new(into);
        let keep = new.old_rows.get_or_insert_with(keep).clone();
        new.validate(self.target.kind())?;
        match self.get(keep.table.as_str()).await {
            Ok(_) => {}
            Err(DynModelError::NotFound { .. }) => {
                let (_, spec) = fit(&new, None, None)?;
                let label = format!("Old rows of {table}");
                self.run(
                    &keep.table,
                    Ask::MakeOwn {
                        spec: Box::new(spec),
                        label,
                    },
                    DataLoss::Refuse,
                )
                .await?;
            }
            Err(e) => return Err(e),
        }
        self.widen(&old, &mut new).await?;
        self.own(table, old, new).await
    }

    /// Keep no more old rows of `table`. Those that are there stay.
    ///
    /// # Errors
    /// As [`Self::apply`].
    pub async fn stop_keeping(&self, table: &DynIdent) -> Result<DynTable, DynModelError> {
        let old = self.get(table.as_str()).await?.table_spec()?;
        let mut new = old.clone();
        new.old_rows = None;
        self.own(table, old, new).await
    }

    /// Delete the rows of `old`, a table of old rows such as `ud_prices_old`,
    /// that came before `before`; returns how many went.
    ///
    /// # Errors
    /// [`DynModelError::InvalidSpec`] for another table, and as [`Self::model`].
    pub async fn forget_old_rows(
        &self,
        old: &DynIdent,
        before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, DynModelError> {
        let mut spec = self.get(old.as_str()).await?.table_spec()?;
        if !matches!(spec.source, Some(DynSource::OldRows(_))) {
            return Err(invalid(old, "it keeps no old rows"));
        }
        // Only here somebody writes to it.
        spec.source = None;
        let there = DynModel::from_spec(&spec, ReflectOptions::default(), self.pool()).await?;
        let gone = there.objects().filter(&format!("{AT}__lt"), before);
        gone.delete(self.pool()).await
    }

    /// Let the database set `column` to the time of every insert and update, or
    /// no column any more. It is a `DateTime` that can be empty or starts as now;
    /// nobody writes it then.
    ///
    /// # Errors
    /// As [`Self::apply`].
    pub async fn set_touched(
        &self,
        table: &DynIdent,
        column: Option<&DynIdent>,
    ) -> Result<DynTable, DynModelError> {
        let old = self.get(table.as_str()).await?.table_spec()?;
        let mut new = old.clone();
        if let Some(c) = column.filter(|c| new.column(c.as_str()).is_none()) {
            return Err(unknown(table, c));
        }
        new.touched = column.cloned();
        self.own(table, old, new).await
    }

    /// Boxed, as a change of a table begins with one of its old rows.
    async fn own(
        &self,
        table: &DynIdent,
        old: DynModelSpec,
        new: DynModelSpec,
    ) -> Result<DynTable, DynModelError> {
        let (old, new) = (Box::new(old), Box::new(new));
        let ask = Ask::Own { old, new };
        Box::pin(change::run(self, table, ask, DataLoss::Refuse)).await
    }

    /// Make room for the rows of `new` in the table of its old rows, before the
    /// table itself changes: what is there too early does no harm.
    pub(super) async fn widen(
        &self,
        old: &DynModelSpec,
        new: &mut DynModelSpec,
    ) -> Result<(), DynModelError> {
        let Some(keep) = &new.old_rows else {
            return Ok(());
        };
        let table = keep.table.clone();
        let was = self.get(table.as_str()).await?.table_spec()?;
        let (keep, wide) = fit(new, Some(old), Some(&was))?;
        new.old_rows = Some(keep);
        if wide != was {
            self.own(&table, was, wide).await?;
        }
        Ok(())
    }
}

/// Where each column of `base` goes, and the spec of the table of old rows that
/// holds them. `before` is the table before this change and `was` that spec now.
pub(super) fn fit(
    base: &DynModelSpec,
    before: Option<&DynModelSpec>,
    was: Option<&DynModelSpec>,
) -> Result<(DynOldRows, DynModelSpec), DynModelError> {
    let bad = |why: String| invalid(&base.table, why);
    let mut keep = base.old_rows.clone().expect("it keeps old rows");
    let source = DynSource::OldRows(base.table.clone());
    let mut spec = match was {
        Some(was) if was.source.as_ref() == Some(&source) => was.clone(),
        Some(_) => {
            return Err(DynModelError::Exists {
                table: keep.table.to_string(),
            })
        }
        None => {
            let what = DynColumn::new(DynIdent::column(WHAT)?, DynType::String).max_length(6);
            let columns = vec![
                DynColumn::id(DynIdent::column(KEY)?),
                DynColumn::new(DynIdent::column(AT)?, DynType::DateTime),
                what,
            ];
            let mut spec = DynModelSpec::new(keep.table.clone(), columns);
            spec.source = Some(source);
            spec
        }
    };
    let known = |c: &DynColumn| before.is_some_and(|b| b.column(c.name.as_str()).is_some());
    let (old, new): (Vec<_>, Vec<_>) = base.columns.iter().partition(|c| known(c));
    let mut taken: Vec<DynIdent> = [KEY, AT, WHAT]
        .into_iter()
        .map(DynIdent::column)
        .collect::<Result<_, _>>()?;
    let mut named = BTreeMap::new();
    for c in old.into_iter().chain(new) {
        let first = keep.named.get(&c.name).unwrap_or(&c.name).clone();
        let mut place = None;
        for n in 1..=base.columns.len() + 2 {
            let name = match n {
                1 => first.clone(),
                n => DynIdent::column(format!("{first}_{n}"))?,
            };
            if taken.contains(&name) {
                continue;
            }
            let Some(there) = spec.columns.iter_mut().find(|t| t.name == name) else {
                spec.columns.push(plain(c, &name));
                place = Some(name);
                break;
            };
            // An older column of this name may hold something else.
            if let Some(wide) = holding_both(there, c) {
                wide.clone_into(there);
                place = Some(name);
                break;
            }
        }
        let place =
            place.ok_or_else(|| bad(format!("`{}` has no place in `{}`", c.name, keep.table)))?;
        taken.push(place.clone());
        if place != c.name {
            named.insert(c.name.clone(), place);
        }
    }
    keep.named = named;
    if spec.indexes.is_empty() {
        let key = base.key().ok_or_else(|| bad("it has no key".to_owned()))?;
        let key = keep.place(&key.name).clone();
        let name = DynIdent::new(format!("{}_key", keep.table))?;
        spec.indexes.push(DynIndex::new(name, vec![key]));
    }
    Ok((keep, spec))
}

/// `c` as a column that only keeps its values.
fn plain(c: &DynColumn, name: &DynIdent) -> DynColumn {
    let mut to = DynColumn::new(name.clone(), c.ty).nullable();
    to.max_length = c.max_length;
    to.decimal = c.decimal;
    to.secret = c.is_hidden();
    to
}

/// `there`, wide enough for the values of `c` too.
fn holding_both(there: &DynColumn, c: &DynColumn) -> Option<DynColumn> {
    let more = plain(c, &there.name);
    let mut out = match (retype(there, &more), retype(&more, there)) {
        (Some(false), _) => more.clone(),
        (_, Some(false)) => there.clone(),
        (Some(true), Some(true)) if more.ty == DynType::Decimal => {
            let (a, b) = (there.decimal?, more.decimal?);
            let places = a.places.max(b.places);
            let digits = (a.digits - a.places).max(b.digits - b.places) + places;
            let mut out = there.clone();
            out.decimal = (digits <= MAX_DIGITS).then_some(DynDecimal { digits, places });
            out.decimal?;
            out
        }
        _ => return None,
    };
    out.secret = there.secret || more.secret;
    Some(out)
}

/// What the triggers of `spec` do; `None` when it has none.
pub(super) fn triggers_of(spec: &DynModelSpec) -> Option<RowTriggers> {
    if spec.touched.is_none() && spec.old_rows.is_none() {
        return None;
    }
    let plain = spec.columns.iter().filter(|c| c.generated.is_none());
    let keep = |keep: &DynOldRows| KeepOld {
        into: keep.table.to_string(),
        at: AT.to_owned(),
        what: WHAT.to_owned(),
        columns: spec
            .columns
            .iter()
            .map(|c| (c.name.to_string(), keep.place(&c.name).to_string()))
            .collect(),
    };
    Some(RowTriggers {
        table: spec.table.to_string(),
        key: spec.key()?.name.to_string(),
        columns: plain.map(|c| c.name.to_string()).collect(),
        touched: spec.touched.as_ref().map(ToString::to_string),
        keep: spec.old_rows.as_ref().map(keep),
    })
}

/// The triggers `old` had are dropped and those of `new` made.
pub(super) fn trigger_changes(
    old: Option<&DynModelSpec>,
    new: Option<&DynModelSpec>,
) -> Vec<TriggerChange> {
    let mut out = Vec::new();
    let made = new.and_then(triggers_of);
    if let Some(was) = old.and_then(triggers_of) {
        if made.as_ref().is_none_or(|m| m.table != was.table) {
            out.push(TriggerChange::Drop { table: was.table });
        }
    }
    out.extend(made.map(TriggerChange::Make));
    out
}

/// Why the triggers `live` has are not those of `spec`; `None` when they are.
pub(super) fn wrong_triggers(
    target: &DdlTarget,
    live: &[String],
    spec: &DynModelSpec,
) -> Option<String> {
    let want = triggers_of(spec).map_or(Vec::new(), |t| trigger_names(target, &t));
    let gone = want.iter().find(|n| !live.contains(n));
    gone.map(|n| format!("its trigger `{n}` is missing"))
}
