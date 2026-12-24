//! Indexes, rules, and tables that link two others.

use super::super::form::{table_label, table_name, IndexForm, RuleForm, TESTS};
use super::*;
use crate::DataLoss;

/// The columns a form offers: a secret one is not there.
fn column_names(t: &Table) -> Vec<&DynIdent> {
    let shown = t.spec.columns.iter().filter(|c| !c.is_hidden());
    shown.map(|c| &c.name).collect()
}

pub(super) async fn index_form(page: Page) -> Answer {
    let t = page.table().await?;
    show_index(&page, &t, &IndexForm::default(), None)
}

fn show_index(page: &Page, t: &Table, form: &IndexForm, wrong: Option<Wrong>) -> Answer {
    let mut picked = form.columns.clone();
    picked.resize(IndexForm::COLUMNS, String::new());
    let values = json!({ "picked": picked, "unique": form.unique, "columns": column_names(t) });
    page.form("index.html", "New index", &t.row, values, wrong)
}

pub(super) async fn add_index(page: Page) -> Answer {
    let t = page.table().await?;
    let form = IndexForm::read(&page.posted);
    let index = page
        .fresh(&t.row)
        .and_then(|()| form.index(&t.spec).map_err(unfit));
    let made = match index {
        Ok(i) => {
            let made = page.tables.add_index(&t.spec.table, i).await;
            made.map_err(|e| page.explain(&e))
        }
        Err(wrong) => Err(wrong),
    };
    match made {
        Ok(row) => page.done(&row, AuditOp::Update).await,
        Err(wrong) => show_index(&page, &t, &form, Some(wrong)),
    }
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
    show_rule(&page, &t, &RuleForm::default(), None)
}

fn show_rule(page: &Page, t: &Table, form: &RuleForm, wrong: Option<Wrong>) -> Answer {
    let values = json!({ "f": form, "columns": column_names(t), "tests": TESTS });
    page.form("rule.html", "New rule", &t.row, values, wrong)
}

pub(super) async fn add_rule(page: Page) -> Answer {
    let t = page.table().await?;
    let form = RuleForm::read(&page.posted);
    let check = page
        .fresh(&t.row)
        .and_then(|()| form.check(&t.spec).map_err(unfit));
    let made = match check {
        Ok(c) => {
            let new = t.spec.clone().check(c);
            let made = page.tables.apply(&t.spec, &new, DataLoss::Refuse).await;
            made.map_err(|e| page.explain(&e))
        }
        Err(wrong) => Err(wrong),
    };
    match made {
        Ok(row) => page.done(&row, AuditOp::Update).await,
        Err(wrong) => show_rule(&page, &t, &form, Some(wrong)),
    }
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
