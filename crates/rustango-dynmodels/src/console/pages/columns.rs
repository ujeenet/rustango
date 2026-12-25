//! One column: add, change, rename, drop.

use super::super::form::{column_name, Line, KINDS, ON_DELETE};
use super::super::words::kind_of;
use super::*;
use crate::{DataLoss, DynColumn};

pub(super) async fn new_form(page: Page) -> Answer {
    let t = page.table().await?;
    show_new(&page, &t, &Line::default(), None).await
}

async fn show_new(page: &Page, t: &Table, line: &Line, wrong: Option<Wrong>) -> Answer {
    let targets = page.targets().await?;
    let values = json!({
        "l": line, "kinds": KINDS, "targets": table::names(&targets), "on_delete": ON_DELETE,
        "column": null, "is_text": true, "is_link": true, "has_size": true, "lossy": false,
    });
    page.form("column.html", "New column", &t.row, values, wrong)
}

pub(super) async fn create(page: Page) -> Answer {
    let t = page.table().await?;
    let line = Line::read(&page.posted);
    let specs: Vec<DynModelSpec> = page.targets().await?.into_iter().map(|(_, s)| s).collect();
    let column = page
        .fresh(&t.row)
        .and_then(|tables| match line.column(&specs) {
            Ok(c) => page.free([&c.name]).map(|()| (tables, c)),
            Err(why) => Err(unfit(first_up(&why))),
        });
    let made = match column {
        Ok((tables, c)) => {
            let made = tables.add_column(&t.spec.table, c).await;
            made.map_err(|e| page.explain(&e))
        }
        Err(wrong) => Err(wrong),
    };
    match made {
        Ok(row) => page.done(&row, AuditOp::Update).await,
        Err(wrong) => show_new(&page, &t, &line, Some(wrong)).await,
    }
}

/// The form's words follow "Column 1:" on the page of a new table.
pub(super) fn first_up(why: &str) -> String {
    let mut chars = why.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    first.unwrap_or_default() + chars.as_str()
}

impl Page {
    /// The column the URL names; the key and secret ones have no page.
    fn column<'t>(&self, t: &'t Table) -> Result<&'t DynColumn, Response> {
        let found = t.spec.column(self.param("part"));
        let found = found.filter(|c| !c.primary_key && !c.is_hidden());
        found.ok_or_else(|| self.gone("There is no such column. It may have been dropped."))
    }
}

pub(super) async fn form(page: Page) -> Answer {
    let t = page.table().await?;
    let c = page.column(&t)?;
    if c.generated.is_some() {
        return formula::form(&page, &t, c, None);
    }
    show(&page, &t, c, &Line::of(c), None)
}

/// The form of an existing column. `wrong` with a loss asks the person first.
fn show(page: &Page, t: &Table, c: &DynColumn, line: &Line, wrong: Option<Refusal>) -> Answer {
    let lossy = matches!(wrong, Some(Refusal::Loses));
    let wrong = wrong.map(|w| match w {
        Refusal::Loses => (
            StatusCode::CONFLICT,
            "Nothing was changed yet: some of the data may not fit and would be lost. Tick the \
             box at the end of the form if that is all right."
                .to_owned(),
        ),
        Refusal::Wrong(wrong) => wrong,
    });
    let link = c.references.as_ref();
    let values = json!({
        "l": line, "kinds": KINDS, "targets": [], "on_delete": ON_DELETE, "column": c.name,
        "kind": kind_of(c), "to": link.map(|r| &r.table), "lossy": lossy,
        "is_text": link.is_none() && c.ty == crate::DynType::String, "is_link": link.is_some(),
        "has_size": link.is_none()
            && matches!(c.ty, crate::DynType::String | crate::DynType::Decimal),
        "may_drop": page.may_lose(&t.row.name),
    });
    let title = format!("Column {}", c.name);
    page.form("column.html", &title, &t.row, values, wrong)
}

enum Refusal {
    /// The database may cut or drop values, and nobody said yes.
    Loses,
    Wrong(Wrong),
}

pub(super) async fn change(page: Page) -> Answer {
    let t = page.table().await?;
    let was = page.column(&t)?;
    if was.generated.is_some() {
        return formula::save(&page, &t, Some(was)).await;
    }
    let line = Line {
        name: was.name.to_string(),
        ..Line::read(&page.posted)
    };
    match try_change(&page, &t, was, &line).await {
        Ok(Some(row)) => page.done(&row, AuditOp::Update).await,
        Ok(None) => Ok(Redirect::to(&page.url_of(&t.row, "")).into_response()),
        Err(refusal) => show(&page, &t, was, &line, Some(refusal)),
    }
}

/// `None` when the form changes nothing.
async fn try_change(
    page: &Page,
    t: &Table,
    was: &DynColumn,
    line: &Line,
) -> Result<Option<DynTable>, Refusal> {
    let tables = page.fresh(&t.row).map_err(Refusal::Wrong)?;
    let new = line.change(was);
    let new = new.map_err(|why| Refusal::Wrong(unfit(first_up(&why))))?;
    if new == *was {
        return Ok(None);
    }
    let loss = match page.posted("lose").is_empty() {
        true => DataLoss::Refuse,
        false => DataLoss::Allow,
    };
    if loss == DataLoss::Allow && !page.may_lose(&t.row.name) {
        return Err(Refusal::Wrong(needs_delete(&t.row)));
    }
    match tables.change_column(&t.spec.table, new, loss).await {
        Ok(row) => Ok(Some(row)),
        Err(DynModelError::WouldLoseData { .. }) if page.may_lose(&t.row.name) => {
            Err(Refusal::Loses)
        }
        Err(DynModelError::WouldLoseData { .. }) => Err(Refusal::Wrong(needs_delete(&t.row))),
        Err(e) => Err(Refusal::Wrong(page.explain(&e))),
    }
}

fn needs_delete(t: &DynTable) -> Wrong {
    let why = format!(
        "This can lose data, so you need the right to delete rows too: `{}.delete`.",
        t.name
    );
    (StatusCode::FORBIDDEN, why)
}

pub(super) async fn rename(page: Page) -> Answer {
    let t = page.table().await?;
    let was = page.column(&t)?;
    let to = page
        .fresh(&t.row)
        .and_then(|tables| match column_name(page.posted("name")) {
            Ok(to) => Ok((tables, to)),
            Err(why) => Err(unfit(first_up(&why))),
        });
    let moved = match to {
        Ok((_, to)) if to == was.name => {
            return Ok(Redirect::to(&page.url_of(&t.row, "")).into_response());
        }
        Ok((tables, to)) => match page.loose(&was.name).and_then(|()| page.free([&to])) {
            Ok(()) => {
                let moved = tables.rename_column(&t.spec.table, &was.name, &to);
                moved.await.map_err(|e| page.explain(&e))
            }
            Err(wrong) => Err(wrong),
        },
        Err(wrong) => Err(wrong),
    };
    match moved {
        Ok(row) => page.done(&row, AuditOp::Update).await,
        Err(wrong) if was.generated.is_some() => formula::form(&page, &t, was, Some(wrong)),
        Err(wrong) => show(&page, &t, was, &Line::of(was), Some(Refusal::Wrong(wrong))),
    }
}

/// What of the table still reads `c`: an index or a rule goes first.
fn show_drop(page: &Page, t: &Table, c: &DynColumn, wrong: Option<Wrong>) -> Answer {
    let used_by: Vec<String> = t
        .spec
        .uses_of_column(c.name.as_str())
        .iter()
        .map(|u| u.replacen("check ", "rule ", 1))
        .collect();
    let values = json!({ "column": c.name, "kind": kind_of(c), "used_by": used_by });
    let title = format!("Drop the column {}?", c.name);
    page.form("drop_column.html", &title, &t.row, values, wrong)
}

pub(super) async fn drop_form(page: Page) -> Answer {
    let t = page.table().await?;
    let c = page.column(&t)?;
    if !page.may_lose(&t.row.name) {
        let (status, why) = needs_delete(&t.row);
        return Err(alert(&page.ctx, status, &why));
    }
    show_drop(&page, &t, c, None)
}

pub(super) async fn drop_it(page: Page) -> Answer {
    let t = page.table().await?;
    let c = page.column(&t)?;
    if !page.may_lose(&t.row.name) {
        let (status, why) = needs_delete(&t.row);
        return Err(alert(&page.ctx, status, &why));
    }
    if page.posted("sure").is_empty() {
        let why = "Nothing was dropped. Tick the box to say that you are sure.";
        return show_drop(&page, &t, c, Some(unfit(why.to_owned())));
    }
    let tables = page.fresh(&t.row);
    let tables = match tables.and_then(|tables| page.loose(&c.name).map(|()| tables)) {
        Ok(tables) => tables,
        Err(wrong) => return show_drop(&page, &t, c, Some(wrong)),
    };
    let gone = tables.drop_column(&t.spec.table, &c.name, DataLoss::Allow);
    match gone.await {
        Ok(row) => page.done(&row, AuditOp::Update).await,
        Err(e) => show_drop(&page, &t, c, Some(page.explain(&e))),
    }
}
