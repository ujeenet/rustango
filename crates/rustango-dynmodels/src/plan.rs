//! What moves one spec to another, as steps.

use super::check::invalid;
use super::formula::DynResult;
use super::spec::{DynCheck, DynColumn, DynIndex, DynModelSpec};
use super::{DynIdent, DynModelError, DynType};

/// One step of a change. A rename is never guessed from a drop and an add.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DynStep {
    CreateTable,
    DropTable,
    RenameTable {
        to: DynIdent,
    },
    AddColumn(DynIdent),
    DropColumn(DynIdent),
    RenameColumn {
        from: DynIdent,
        to: DynIdent,
    },
    /// Its type, length or digits.
    ChangeType(DynIdent),
    ChangeNullable(DynIdent),
    ChangeDefault(DynIdent),
    ChangeUnique(DynIdent),
    ChangeOnDelete(DynIdent),
    /// Its secret mark or choices, which no database holds.
    ChangeRules(DynIdent),
    AddIndex(DynIdent),
    DropIndex(DynIdent),
    AddCheck(DynIdent),
    DropCheck(DynIdent),
    /// Which column marks deleted rows, which no database holds.
    ChangeSoftDelete,
    /// The query of a view or a summary table.
    ChangeQuery,
    /// What the database does by itself at each write: the time of the last
    /// change, and the old rows.
    ChangeTriggers,
}

#[cfg(feature = "console")]
impl DynStep {
    /// The columns, indexes and checks it names.
    pub(crate) fn names(&self) -> Vec<&DynIdent> {
        match self {
            Self::CreateTable
            | Self::DropTable
            | Self::RenameTable { .. }
            | Self::ChangeSoftDelete
            | Self::ChangeTriggers
            | Self::ChangeQuery => Vec::new(),
            Self::RenameColumn { from, to } => vec![from, to],
            Self::AddColumn(n)
            | Self::DropColumn(n)
            | Self::ChangeType(n)
            | Self::ChangeNullable(n)
            | Self::ChangeDefault(n)
            | Self::ChangeUnique(n)
            | Self::ChangeOnDelete(n)
            | Self::ChangeRules(n)
            | Self::AddIndex(n)
            | Self::DropIndex(n)
            | Self::AddCheck(n)
            | Self::DropCheck(n) => vec![n],
        }
    }
}

impl std::fmt::Display for DynStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CreateTable => f.write_str("create the table"),
            Self::DropTable => f.write_str("drop the table"),
            Self::RenameTable { to } => write!(f, "rename the table to `{to}`"),
            Self::AddColumn(c) => write!(f, "add column `{c}`"),
            Self::DropColumn(c) => write!(f, "drop column `{c}`"),
            Self::RenameColumn { from, to } => write!(f, "rename column `{from}` to `{to}`"),
            Self::ChangeType(c) => write!(f, "change the type of `{c}`"),
            Self::ChangeNullable(c) => write!(f, "change whether `{c}` may be empty"),
            Self::ChangeDefault(c) => write!(f, "change the default of `{c}`"),
            Self::ChangeUnique(c) => write!(f, "change whether `{c}` is unique"),
            Self::ChangeOnDelete(c) => write!(f, "change the delete rule of `{c}`"),
            Self::ChangeRules(c) => write!(f, "change the form rules of `{c}`"),
            Self::AddIndex(i) => write!(f, "add index `{i}`"),
            Self::DropIndex(i) => write!(f, "drop index `{i}`"),
            Self::AddCheck(c) => write!(f, "add check `{c}`"),
            Self::DropCheck(c) => write!(f, "drop check `{c}`"),
            Self::ChangeSoftDelete => f.write_str("change which column marks deleted rows"),
            Self::ChangeQuery => f.write_str("change the query"),
            Self::ChangeTriggers => f.write_str("change what happens at each write"),
        }
    }
}

/// The steps between two specs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DynPlan {
    pub steps: Vec<DynStep>,
    /// Those of [`Self::steps`] that may lose data.
    pub losing: Vec<DynStep>,
}

impl DynPlan {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    fn push(&mut self, step: DynStep, loses: bool) {
        if loses {
            self.losing.push(step.clone());
        }
        self.steps.push(step);
    }
}

/// `Some(loses)` for a new type a column can take.
pub(crate) fn retype(old: &DynColumn, new: &DynColumn) -> Option<bool> {
    use DynType as T;
    let int = |t: T| match t {
        T::I16 => Some(1),
        T::I32 => Some(2),
        T::I64 => Some(3),
        _ => None,
    };
    if let (Some(a), Some(b)) = (int(old.ty), int(new.ty)) {
        return Some(b < a);
    }
    Some(match (old.ty, new.ty) {
        (T::String, T::String) => match (old.max_length, new.max_length) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(a), Some(b)) => b < a,
        },
        (T::Decimal, T::Decimal) => match (old.decimal, new.decimal) {
            (Some(a), Some(b)) => {
                b.places < a.places
                    || i64::from(b.digits) - i64::from(b.places)
                        < i64::from(a.digits) - i64::from(a.places)
            }
            _ => true,
        },
        (T::F32, T::F64) => false,
        (T::F64, T::F32) => true,
        (a, b) if a == b => false,
        _ => return None,
    })
}

/// Whether the calculated column `c` of both has to be made again: its formula
/// or its type is new, or the type of a column it reads.
fn rebuilt(c: &DynColumn, old: &DynModelSpec, new: &DynModelSpec) -> bool {
    let was = old.column(c.name.as_str());
    let (Some(formula), Some(was)) = (&c.generated, was.filter(|w| w.generated.is_some())) else {
        return false;
    };
    let same = |name: &str| {
        let holds = |s: &DynModelSpec| s.column(name).map(DynResult::of);
        holds(old) == holds(new)
    };
    was.generated != c.generated
        || !same(c.name.as_str())
        || !formula.columns().iter().all(|n| same(n.as_str()))
}

/// The steps that move `old` to `new`, both of one table. A renamed column is
/// a drop and an add here: rename it with its own call.
///
/// # Errors
/// [`DynModelError::InvalidSpec`] for a change no step can make.
pub fn plan(old: &DynModelSpec, new: &DynModelSpec) -> Result<DynPlan, DynModelError> {
    let bad = |why: String| Err(invalid(&new.table, why));
    if old.table != new.table {
        return bad(format!(
            "it is not `{}`: rename a table with its own call",
            old.table
        ));
    }
    if old.source != new.source {
        return bad("a query is changed with its own call".to_owned());
    }
    let mut p = DynPlan::default();
    if old.soft_delete != new.soft_delete {
        p.push(DynStep::ChangeSoftDelete, false);
    }
    if (&old.touched, &old.old_rows) != (&new.touched, &new.old_rows) {
        p.push(DynStep::ChangeTriggers, false);
    }
    // No server changes a formula, or a column that one reads: the calculated
    // column goes first and comes back last, with all that uses it.
    let again: Vec<&DynColumn> = new
        .columns
        .iter()
        .filter(|c| rebuilt(c, old, new))
        .collect();
    let touched = |reads: &dyn Fn(&str) -> bool| again.iter().any(|c| reads(c.name.as_str()));
    let index = |i: &DynIndex| touched(&|c| i.reads(c));
    let check = |k: &DynCheck| touched(&|c| k.condition.reads(c));
    for i in &old.indexes {
        if !new.indexes.contains(i) || index(i) {
            p.push(DynStep::DropIndex(i.name.clone()), false);
        }
    }
    for c in &old.checks {
        if !new.checks.contains(c) || check(c) {
            p.push(DynStep::DropCheck(c.name.clone()), false);
        }
    }
    for c in old.columns.iter().filter(|c| c.generated.is_some()) {
        if new.column(c.name.as_str()).is_none() || again.iter().any(|a| a.name == c.name) {
            // Its values can be calculated again.
            p.push(DynStep::DropColumn(c.name.clone()), false);
        }
    }
    for c in &new.columns {
        let Some(was) = old.column(c.name.as_str()) else {
            if c.generated.is_some() {
                continue;
            }
            if c.primary_key {
                return bad(format!("the key cannot become `{}`", c.name));
            }
            p.push(DynStep::AddColumn(c.name.clone()), false);
            continue;
        };
        if was.generated.is_some() != c.generated.is_some() {
            return bad(format!(
                "`{}` cannot turn calculated or plain: drop the column and add it again",
                c.name
            ));
        }
        if c.generated.is_some() {
            continue;
        }
        let target = |c: &DynColumn| c.references.as_ref().map(|r| r.table.clone());
        if was.primary_key != c.primary_key
            || was.auto != c.auto
            || (c.primary_key && was.ty != c.ty)
        {
            return bad(format!("`{}`: a key cannot change", c.name));
        }
        if target(was) != target(c) {
            return bad(format!(
                "`{}` cannot point to another table: drop the column and add it again",
                c.name
            ));
        }
        if was.is_hidden() && !c.is_hidden() {
            return bad(format!("`{}` is a secret and stays one", c.name));
        }
        if (was.ty, was.max_length, was.decimal) != (c.ty, c.max_length, c.decimal) {
            let Some(loses) = retype(was, c) else {
                return bad(format!(
                    "`{}` cannot turn from {:?} into {:?}: add a new column",
                    c.name, was.ty, c.ty
                ));
            };
            if c.references.is_some() || c.primary_key {
                return bad(format!("`{}` is part of a relation or the key", c.name));
            }
            p.push(DynStep::ChangeType(c.name.clone()), loses);
        }
        if was.default != c.default {
            p.push(DynStep::ChangeDefault(c.name.clone()), false);
        }
        if was.nullable != c.nullable {
            p.push(DynStep::ChangeNullable(c.name.clone()), false);
        }
        if was.unique != c.unique {
            p.push(DynStep::ChangeUnique(c.name.clone()), false);
        }
        if was.references != c.references {
            p.push(DynStep::ChangeOnDelete(c.name.clone()), false);
        }
        if was.choices != c.choices || was.secret != c.secret {
            p.push(DynStep::ChangeRules(c.name.clone()), false);
        }
    }
    for c in old.columns.iter().filter(|c| c.generated.is_none()) {
        if new.column(c.name.as_str()).is_none() {
            if c.primary_key {
                return bad(format!("the key `{}` cannot be dropped", c.name));
            }
            p.push(DynStep::DropColumn(c.name.clone()), true);
        }
    }
    for c in new.columns.iter().filter(|c| c.generated.is_some()) {
        if old.column(c.name.as_str()).is_none() || again.iter().any(|a| a.name == c.name) {
            p.push(DynStep::AddColumn(c.name.clone()), false);
        }
    }
    for i in &new.indexes {
        if !old.indexes.contains(i) || index(i) {
            p.push(DynStep::AddIndex(i.name.clone()), false);
        }
    }
    for c in &new.checks {
        if !old.checks.contains(c) || check(c) {
            p.push(DynStep::AddCheck(c.name.clone()), false);
        }
    }
    Ok(p)
}
