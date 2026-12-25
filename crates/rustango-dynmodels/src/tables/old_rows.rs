//! The table that keeps the old rows of another one. The database copies each
//! row there before it changes, so its columns must hold all that ever stood in
//! the first table: it only grows.

use std::collections::{BTreeMap, BTreeSet};

use rustango::__dynmodels::{trigger_names, DdlTarget, KeepOld, RowTriggers, TriggerChange};

use super::change::{self, Ask};
use super::refresh::ready;
use super::{unknown, DataLoss, DynTable, TableEditor};
use crate::check::{invalid, MAX_DIGITS};
use crate::names::MadeOf;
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
    /// where the database cannot do it for this table; [`DynModelError::Exists`]
    /// when there are old rows of another table that had this name.
    pub async fn keep_old_rows(&self, table: &DynIdent) -> Result<DynTable, DynModelError> {
        let old = self.get(table.as_str()).await?.table_spec()?;
        let mut new = old.clone();
        let into = DynIdent::new(format!("{table}_old"))?;
        let keep = new.old_rows.get_or_insert_with(|| DynOldRows::new(into));
        keep.stopped = false;
        let there = keep.table.clone();
        match self.get(there.as_str()).await {
            Ok(row) => {
                // Rows of a table that had this name before are not its own.
                if old.old_rows.is_none() && self.has_rows(&row).await? {
                    return Err(DynModelError::Exists {
                        table: there.to_string(),
                    });
                }
                new.validate(self.target.kind())?;
            }
            Err(DynModelError::NotFound { .. }) => {
                keep.named.clear();
                new.validate(self.target.kind())?;
                let (keep, spec) = fit(&new, None, &BTreeSet::new())?;
                new.old_rows = Some(keep);
                let label = format!("Old rows of {table}");
                let ask = Ask::MakeOwn {
                    spec: Box::new(spec),
                    label,
                };
                self.run(&there, ask, DataLoss::Refuse).await?;
            }
            Err(e) => return Err(e),
        }
        self.widen(&mut new).await?;
        self.own(table, old, new).await
    }

    async fn has_rows(&self, row: &DynTable) -> Result<bool, DynModelError> {
        let spec = ready(row)?;
        let model = DynModel::from_spec(&spec, ReflectOptions::default(), self.pool()).await?;
        model.objects().exists(self.pool()).await
    }

    /// Keep no more old rows of `table`. Those that are there stay, and
    /// [`Self::keep_old_rows`] goes on with them.
    ///
    /// # Errors
    /// As [`Self::apply`].
    pub async fn stop_keeping(&self, table: &DynIdent) -> Result<DynTable, DynModelError> {
        let old = self.get(table.as_str()).await?.table_spec()?;
        let mut new = old.clone();
        if let Some(keep) = &mut new.old_rows {
            keep.stopped = true;
        }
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
    pub(super) async fn widen(&self, new: &mut DynModelSpec) -> Result<(), DynModelError> {
        let Some((was, wide)) = self.room(new).await? else {
            return Ok(());
        };
        self.own(&was.table.clone(), was, wide).await.map(drop)
    }

    /// Choose the places of `new` there; the table of old rows now and as it
    /// must be, when it is not wide enough.
    pub(super) async fn room(
        &self,
        new: &mut DynModelSpec,
    ) -> Result<Option<(DynModelSpec, DynModelSpec)>, DynModelError> {
        let Some(keep) = new.keeps() else {
            return Ok(None);
        };
        let was = self.get(keep.table.as_str()).await?.table_spec()?;
        // A place that a change made before it failed holds nothing.
        let mut unused = BTreeSet::new();
        let others = new
            .columns
            .iter()
            .filter(|c| !keep.named.contains_key(&c.name));
        for c in others.filter(|c| was.column(c.name.as_str()).is_some()) {
            let there = DynModel::from_spec(&was, ReflectOptions::default(), self.pool()).await?;
            let used = there.objects().with_secrets();
            let used = used.filter(&format!("{}__isnull", c.name), false);
            if !used.exists(self.pool()).await? {
                unused.insert(c.name.clone());
            }
        }
        let (keep, wide) = fit(new, Some(&was), &unused)?;
        wide.validate(self.target.kind())?;
        new.old_rows = Some(keep);
        Ok((wide != was).then_some((was, wide)))
    }
}

/// Where each column of `base` goes, and the spec of the table of old rows that
/// holds them. `was` is that spec now, and nothing ever stood in its columns
/// `unused`.
pub(super) fn fit(
    base: &DynModelSpec,
    was: Option<&DynModelSpec>,
    unused: &BTreeSet<DynIdent>,
) -> Result<(DynOldRows, DynModelSpec), DynModelError> {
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
    let mut named = BTreeMap::new();
    for c in &base.columns {
        // Its own place, as long as what it holds fits there.
        let own = keep.named.get(&c.name).or_else(|| unused.get(&c.name));
        let there = own.and_then(|own| spec.columns.iter_mut().find(|t| t.name == *own));
        let wide = there.and_then(|there| Some((holding_both(there, c)?, there)));
        let place = if let Some((wide, there)) = wide {
            wide.clone_into(there);
            there.name.clone()
        } else {
            let place = free_name(&c.name, &spec)?;
            spec.columns.push(plain(c, &place));
            place
        };
        named.insert(c.name.clone(), place);
    }
    keep.named = named;
    if spec.indexes.is_empty() {
        let key = base.key();
        let key = key.ok_or_else(|| invalid(&base.table, "it has no key".to_owned()))?;
        let key = keep.place(&key.name).clone();
        let name = DynIdent::new(format!("{}_key", keep.table))?;
        let mut index = DynIndex::new(name, vec![key]);
        index.made_of = Some(MadeOf::Words("key".to_owned()));
        spec.indexes.push(index);
    }
    Ok((keep, spec))
}

/// `name`, or `name_2` and so on: a place where nothing ever stood.
fn free_name(name: &DynIdent, spec: &DynModelSpec) -> Result<DynIdent, DynModelError> {
    // Room for the number, as a name has 63 letters.
    let short: String = name.as_str().chars().take(60).collect();
    let mut place = name.clone();
    let mut n = 1;
    while spec.column(place.as_str()).is_some() {
        n += 1;
        place = DynIdent::column(format!("{short}_{n}"))?;
    }
    Ok(place)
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
    if spec.touched.is_none() && spec.keeps().is_none() {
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
        keep: spec.keeps().map(keep),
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
