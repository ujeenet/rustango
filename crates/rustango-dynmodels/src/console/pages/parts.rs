//! Indexes, rules, and tables that link two others.

use super::super::form::{table_label, table_name, IndexForm, RuleForm, TESTS};
use super::formula::{For, FormulaBox};
use super::*;
use rustango::sql::DialectKind;

use crate::{tables::part_is_taken, DataLoss};

/// The columns a form offers: a secret one is not there.
fn column_names(t: &Table) -> Vec<&DynIdent> {
    let shown = t.spec.columns.iter().filter(|c| !c.is_hidden());
    shown.map(|c| &c.name).collect()
}

pub(super) async fn index_form(page: Page) -> Answer {
    let t = page.table().await?;
    let only = FormulaBox::new(For::Index, "");
    show_index(&page, &t, &IndexForm::default(), &only, None)
}

fn show_index(
    page: &Page,
    t: &Table,
    form: &IndexForm,
    only: &FormulaBox,
    wrong: Option<Wrong>,
) -> Answer {
    let mut picked = form.columns.clone();
    picked.resize(IndexForm::COLUMNS, String::new());
    // MySQL and MariaDB have no index over some of the rows.
    let some = page.pool().dialect().kind() != DialectKind::Mysql;
    let values = json!({
        "picked": picked, "unique": form.unique, "columns": column_names(t),
        "box": some.then(|| only.json(page, t)),
    });
    page.form("index.html", "New index", &t.row, values, wrong)
}

pub(super) async fn add_index(page: Page) -> Answer {
    let t = page.table().await?;
    let form = IndexForm::read(&page.posted);
    let mut only = FormulaBox::posted(For::Index, &page);
    let rows = page.rows().await?;
    match try_index(&page, &t, &form, &mut only, &rows).await {
        Ok(Some(row)) => page.done(&row, AuditOp::Update).await,
        Ok(None) => show_index(&page, &t, &form, &only, None),
        Err(wrong) => show_index(&page, &t, &form, &only, Some(wrong)),
    }
}

/// `None` when it only looked.
async fn try_index(
    page: &Page,
    t: &Table,
    form: &IndexForm,
    only: &mut FormulaBox,
    rows: &[DynTable],
) -> Result<Option<DynTable>, Wrong> {
    let some = match only.is_empty() {
        true => None,
        false => Some(only.test(page, t)?),
    };
    if page.only_looks() {
        let some = some.ok_or_else(|| unfit("Write a formula first.".to_owned()))?;
        only.look_at_test(page, t, &some).await?;
        return Ok(None);
    }
    page.fresh(&t.row)?;
    let taken = |name: &str| part_is_taken(name, &t.spec.table, rows);
    let mut index = form.index(&t.spec, &taken).map_err(unfit)?;
    if let Some(some) = some {
        index = index.only(some);
    }
    let made = page.tables.add_index(&t.spec.table, index).await;
    made.map(Some).map_err(|e| page.explain(&e))
}

/// The index or rule the URL names, unless it tells of a secret column.
fn part(page: &Page, t: &Table, kind: &str) -> Result<DynIdent, Response> {
    let name = page.param("part");
    let hidden = t.spec.columns.iter().filter(|c| c.is_hidden());
    let mut hidden = hidden.flat_map(|c| t.spec.uses_of_column(c.name.as_str()));
    let part = t.spec.part_names().find(|p| p.as_str() == name);
    let part = part.filter(|_| !hidden.any(|u| u == format!("{kind} {name}")));
    part.cloned()
        .ok_or_else(|| page.gone("This is not there any more. Someone may have dropped it."))
}

pub(super) async fn drop_index(page: Page) -> Answer {
    let t = page.table().await?;
    let name = part(&page, &t, "index")?;
    let gone = page.tables.drop_index(&t.spec.table, &name).await;
    let row = gone.map_err(|e| page.refused(&e))?;
    page.done(&row, AuditOp::Update).await
}

pub(super) async fn rule_form(page: Page) -> Answer {
    let t = page.table().await?;
    let the = FormulaBox::new(For::Rule, "");
    show_rule(&page, &t, &RuleForm::default(), &the, None)
}

fn show_rule(
    page: &Page,
    t: &Table,
    form: &RuleForm,
    the: &FormulaBox,
    wrong: Option<Wrong>,
) -> Answer {
    let values = json!({
        "f": form, "columns": column_names(t), "tests": TESTS, "box": the.json(page, t),
    });
    page.form("rule.html", "New rule", &t.row, values, wrong)
}

pub(super) async fn add_rule(page: Page) -> Answer {
    let t = page.table().await?;
    let form = RuleForm::read(&page.posted);
    let mut the = FormulaBox::posted(For::Rule, &page);
    let rows = page.rows().await?;
    match try_rule(&page, &t, &form, &mut the, &rows).await {
        Ok(Some(row)) => page.done(&row, AuditOp::Update).await,
        Ok(None) => show_rule(&page, &t, &form, &the, None),
        Err(wrong) => show_rule(&page, &t, &form, &the, Some(wrong)),
    }
}

/// `None` when it only looked.
async fn try_rule(
    page: &Page,
    t: &Table,
    form: &RuleForm,
    the: &mut FormulaBox,
    rows: &[DynTable],
) -> Result<Option<DynTable>, Wrong> {
    let condition = match the.is_empty() {
        true => form.condition(&t.spec).map_err(unfit)?,
        false if !form.is_blank() => {
            let why = "Choose from the lists or write a formula, not both.";
            return Err(unfit(why.to_owned()));
        }
        false => the.test(page, t)?,
    };
    if page.only_looks() {
        the.look_at_test(page, t, &condition).await?;
        return Ok(None);
    }
    page.fresh(&t.row)?;
    let taken = |name: &str| part_is_taken(name, &t.spec.table, rows);
    let check = form.check(&t.spec, condition, &taken).map_err(unfit)?;
    let new = t.spec.clone().check(check);
    let made = page.tables.apply(&t.spec, &new, DataLoss::Refuse).await;
    made.map(Some).map_err(|e| page.explain(&e))
}

pub(super) async fn drop_rule(page: Page) -> Answer {
    let t = page.table().await?;
    let name = part(&page, &t, "check")?;
    let mut new = t.spec.clone();
    new.checks.retain(|c| c.name != name);
    let gone = page.tables.apply(&t.spec, &new, DataLoss::Refuse).await;
    let row = gone.map_err(|e| page.refused(&e))?;
    page.done(&row, AuditOp::Update).await
}

pub(super) async fn link_form(page: Page) -> Answer {
    show_link(&page, None).await
}

async fn show_link(page: &Page, wrong: Option<Wrong>) -> Answer {
    let targets = page.targets().await?;
    let (status, error) = wrong.map_or((StatusCode::OK, None), |(s, e)| (s, Some(e)));
    let values = json!({
        "label": page.posted("label"), "left": page.posted("left"), "right": page.posted("right"),
        "targets": table::names(&targets), "error": error,
        "sharing": sharing::for_new(page).await, "choices": sharing::CHOICES,
    });
    let crumbs = vec![AdminCrumb::new("Tables", page.url(""))];
    page.draw("link.html", "Link two tables", crumbs, values, status)
}

pub(super) async fn link(page: Page) -> Answer {
    match try_link(&page).await? {
        Ok(row) => page.made(&row).await,
        Err(wrong) => show_link(&page, Some(wrong)).await,
    }
}

async fn try_link(page: &Page) -> Result<Result<DynTable, Wrong>, Response> {
    let targets = page.targets().await?;
    let side = |field: &str| {
        let to = targets
            .iter()
            .find(|(_, s)| s.table.as_str() == page.posted(field));
        to.map(|(_, s)| s.table.clone())
    };
    let (Some(left), Some(right)) = (side("left"), side("right")) else {
        return Ok(Err(unfit("Choose both tables.".to_owned())));
    };
    let label = page.posted("label");
    let name = table_label(label).and_then(|()| table_name(page.console.rules.prefix(), label));
    let name = match name {
        Ok(name) => name,
        Err(why) => return Ok(Err(unfit(why))),
    };
    let made = page.tables.create_link(&name, &left, &right).await;
    let mut row = match made {
        Ok(row) => row,
        Err(e) => return Ok(Err(page.explain(&e))),
    };
    // The table is there: a lost label only shows its other name.
    match page.tables.set_label(&name, label).await {
        Ok(()) => label.clone_into(&mut row.label),
        Err(e) => tracing::error!(target: "rustango::dynmodels", error = %e, "label"),
    }
    Ok(Ok(row))
}
