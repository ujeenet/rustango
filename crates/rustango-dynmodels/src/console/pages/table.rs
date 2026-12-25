//! A new table, one table's page, and what happens to a whole table.

use super::super::form::{table_label, table_name, Asked, Form, KINDS};
use super::super::words::{condition_text, default_text, kind_of, on_delete_text, what_is};
use super::*;
use crate::{DataLoss, DynColumn, DynQuerySpec, ReflectOptions};
use rustango::orm::audit;
use rustango::sql::atomic;

/// The columns a table's page lists and the list counts, the key too.
pub(super) fn shown_columns(spec: &DynModelSpec) -> impl Iterator<Item = &DynColumn> {
    spec.columns.iter().filter(|c| !c.is_hidden())
}

pub(super) async fn new_form(page: Page) -> Answer {
    let targets = page.targets().await?;
    show(&page, &Form::blank(), &targets, None).await
}

/// The form of a new table, with what is wrong above it.
async fn show(
    page: &Page,
    form: &Form,
    targets: &[(String, DynModelSpec)],
    wrong: Option<Wrong>,
) -> Answer {
    let (status, error) = wrong.map_or((StatusCode::OK, None), |(s, e)| (s, Some(e)));
    let roles = sharing::for_new(page).await;
    let values = json!({
        "f": form, "kinds": KINDS, "targets": names(targets), "error": error,
        "prefix": page.console.rules.prefix(), "sharing": roles, "choices": sharing::CHOICES,
    });
    let crumbs = vec![page.home()];
    page.draw("new.html", "New table", crumbs, values, status)
}

/// The tables a link may point to, for a select.
pub(super) fn names(targets: &[(String, DynModelSpec)]) -> Vec<Value> {
    let one = |(label, spec): &(String, DynModelSpec)| json!({"name": spec.table, "label": label});
    targets.iter().map(one).collect()
}

pub(super) async fn create(page: Page) -> Answer {
    let (form, asked) = Form::read(&page.posted);
    let targets = page.targets().await?;
    if asked == Asked::Lines {
        return show(&page, &form, &targets, None).await;
    }
    let specs: Vec<DynModelSpec> = targets.iter().map(|(_, s)| s.clone()).collect();
    let spec = form.spec(page.console.rules.prefix(), &specs);
    let spec = spec.map_err(unfit).and_then(|spec| {
        page.free(spec.columns.iter().map(|c| &c.name))?;
        Ok(spec)
    });
    let made = match spec {
        Ok(spec) => {
            let made = page.tables.create(&spec, &form.label).await;
            made.map_err(|e| page.explain(&e))
        }
        Err(wrong) => Err(wrong),
    };
    match made {
        Ok(row) => page.made(&row).await,
        Err(wrong) => show(&page, &form, &targets, Some(wrong)).await,
    }
}

impl Page {
    /// A table was made: its maker may open it, and the roles that were chosen.
    pub(super) async fn made(&self, row: &DynTable) -> Answer {
        let given = sharing::share_new(self, &row.name).await;
        let shown = self.done(row, AuditOp::Create).await;
        if given.is_ok() {
            return shown;
        }
        let what = "The table is there, but the rights on it could not be saved. Nobody has any \
                    yet. Do not make it again:";
        // Not on the table's page: its maker may not open that one now.
        let why = if self.ctx.holds(&row.name, "view") {
            format!("{what} open it, and choose there who may see it.")
        } else {
            format!(
                "{what} ask a superuser to give you `{0}.view`, `{0}.add`, `{0}.change` and \
                 `{0}.delete` on the permission pages.",
                row.name
            )
        };
        Ok(alert(&self.ctx, StatusCode::OK, &why))
    }
}

pub(super) async fn detail(page: Page) -> Answer {
    let (row, all) = page.row().await?;
    let label = page.label(&row);
    let ready = row.state == DynState::Ready;
    let stored = row.table_spec().map_err(|e| page.refused(&e))?;
    let spec = page.hidden().await?.mark(stored.clone());
    let may = |right: &str| ready && page.ctx.holds(TABLE, right);
    let link = |c: &DynColumn| {
        let to = c.references.as_ref()?;
        let seen = all.iter().find(|t| t.name == to.table.as_str());
        let to_label = seen.map_or_else(|| "a table you may not see".to_owned(), |t| page.label(t));
        Some(json!({
            "label": to_label, "url": seen.map(|t| page.url_of(t, "")),
            "on_delete": on_delete_text(to.on_delete),
        }))
    };
    let columns: Vec<Value> = shown_columns(&spec)
        .map(|c| {
            json!({
                "name": c.name, "kind": kind_of(c), "link": link(c), "key": c.primary_key,
                "required": !c.nullable, "unique": c.unique, "default": shown_default(c),
                "choices": c.choices, "formula": c.generated.as_ref().map(ToString::to_string),
            })
        })
        .collect();
    let hidden: Vec<String> = spec
        .columns
        .iter()
        .filter(|c| c.is_hidden())
        .flat_map(|c| spec.uses_of_column(c.name.as_str()))
        .collect();
    let open = |kind: &str, name: &DynIdent| !hidden.contains(&format!("{kind} {name}"));
    let indexes = spec.indexes.iter().filter(|i| open("index", &i.name));
    let indexes: Vec<Value> = indexes
        .map(|i| {
            let on: Vec<&str> = i.columns.iter().map(|c| c.name.as_str()).collect();
            json!({
                "name": i.name, "columns": on, "unique": i.unique,
                "only": i.only.as_ref().map(condition_text),
            })
        })
        .collect();
    let checks = spec.checks.iter().filter(|c| open("check", &c.name));
    let checks: Vec<Value> = checks
        .map(|c| json!({ "name": c.name, "text": condition_text(&c.condition) }))
        .collect();
    let used_by: Vec<Value> = pointing_here(&row, &all)
        .map(|t| json!({ "label": page.label(t), "url": page.url_of(t, "") }))
        .collect();
    let rows = |right: &str, path: &str| {
        (ready && page.ctx.holds(&row.name, "view") && page.ctx.holds(&row.name, right))
            .then(|| page.ctx.url(&format!("/{}{path}", row.name)))
    };
    let question = questions::card(&page, &row, [&stored, &spec], &all).await;
    let plain = spec.source.is_none();
    // The roles and who is in them are for those who may change that.
    let sharing = match page.ctx.holds(TABLE, "change") {
        true => sharing::of(&page, &row).await,
        false => Value::Null,
    };
    let values = json!({
        "id": id_of(&row), "name": row.name, "ready": ready, "columns": columns,
        "version": row.version, "indexes": indexes, "checks": checks, "used_by": used_by,
        "history": history::of(&page, &row).await,
        "may_change": may("change"),
        "may_drop": may("delete") && (!has_own_rows(&row) || page.may_lose(&row.name)),
        "plain": plain, "what": what_is(&row.kind), "question": question,
        "ask_url": (ready && !spec.is_view() && page.ctx.holds(TABLE, "add"))
            .then(|| page.url(&format!("/new-view?from={}", row.name))),
        "may_finish": !ready && may_finish(&page, &row),
        "being_made": is_being_made(&row),
        "rows_url": rows("view", ""), "add_url": rows("add", "/new").filter(|_| plain),
        "sharing": sharing,
        "choices": if plain { &sharing::CHOICES[..] } else { &sharing::READ_CHOICES[..] },
    });
    page.render("detail.html", &label, values)
}

/// A default as a person reads it.
fn shown_default(c: &DynColumn) -> Option<String> {
    match &c.default {
        None => None,
        Some(crate::DynDefault::Now) => Some("The time of the insert".to_owned()),
        Some(_) => Some(default_text(c)),
    }
}

/// The others of `all` with a link to `row`, or a question that reads it.
fn pointing_here<'t>(row: &'t DynTable, all: &'t [DynTable]) -> impl Iterator<Item = &'t DynTable> {
    let points = |c: &DynColumn, to: &str| {
        let link = c.references.as_ref();
        link.is_some_and(|r| r.table.as_str() == to)
    };
    all.iter().filter(move |t| {
        t.name != row.name
            && t.table_spec().is_ok_and(|s| {
                let mut read = s
                    .source
                    .iter()
                    .filter_map(DynSource::query)
                    .flat_map(DynQuerySpec::tables);
                s.columns.iter().any(|c| points(c, &row.name))
                    || read.any(|t| t.as_str() == row.name)
            })
    })
}

pub(super) async fn rename_form(page: Page) -> Answer {
    let t = page.object().await?;
    let values = json!({ "new_label": page.label(&t.row), "new_name": t.row.name });
    let title = format!("Rename the {}", what_is(&t.row.kind));
    page.form("rename.html", &title, &t.row, values, None)
}

pub(super) async fn rename(page: Page) -> Answer {
    let t = page.object().await?;
    let (label, name) = (page.posted("label"), page.posted("name"));
    match try_rename(&page, &t, label, name).await {
        Ok(row) => page.done(&row, AuditOp::Update).await,
        Err(wrong) => {
            let values = json!({ "new_label": label, "new_name": name });
            page.form(
                "rename.html",
                &format!("Rename the {}", what_is(&t.row.kind)),
                &t.row,
                values,
                Some(wrong),
            )
        }
    }
}

async fn try_rename(page: &Page, t: &Table, label: &str, name: &str) -> Result<DynTable, Wrong> {
    let tables = page.fresh(&t.row)?;
    table_label(label).map_err(unfit)?;
    let to = match name {
        "" => stored(&t.row.name),
        name => table_name(page.console.rules.prefix(), name).map_err(unfit)?,
    };
    let mut row = t.row.clone();
    if to != t.spec.table {
        let moved = tables.rename_table(&t.spec.table, &to).await;
        row = moved.map_err(|e| page.explain(&e))?;
    }
    if label == row.label {
        return Ok(row);
    }
    label.clone_into(&mut row.label);
    let said = format!("Called it {label}");
    let entry = rights::entry(&row, AuditOp::Update, &said);
    let (tables, name) = (page.tables.clone(), label.to_owned());
    let set = atomic(page.pool(), move |_tx| {
        Box::pin(async move {
            tables.set_label(&to, &name).await?;
            Ok::<_, DynModelError>(audit::emit_one(tables.pool(), &entry).await?)
        })
    });
    set.await.map_err(|e| page.explain(&e))?;
    Ok(row)
}

/// What a drop takes, and what is in its way.
async fn what_goes(page: &Page, t: &DynTable) -> Result<Value, Response> {
    // Every table, as one this user may not see is in the way too.
    let all = page.tables.list().await.map_err(|e| page.refused(&e))?;
    let mut hidden = 0;
    let mut used_by = Vec::new();
    for other in pointing_here(t, &all) {
        if page.sees(other) {
            used_by.push(json!({ "label": page.label(other), "url": page.url_of(other, "") }));
        } else {
            hidden += 1;
        }
    }
    let rows = if has_own_rows(t) {
        let model = page.tables.model(&t.name, ReflectOptions::default()).await;
        match model {
            Ok(m) => m.objects().count(page.pool()).await.ok(),
            Err(_) => None,
        }
    } else {
        None
    };
    let what = what_is(&t.kind);
    Ok(json!({ "rows": rows, "used_by": used_by, "hidden": hidden, "what": what }))
}

/// Whether a drop of `t` takes rows that nobody can make again.
fn has_own_rows(t: &DynTable) -> bool {
    !matches!(&*t.kind, "view" | "summary")
}

/// Who may drop a table may delete its rows.
fn droppable(page: &Page, t: &DynTable) -> Result<(), Response> {
    if !has_own_rows(t) || page.may_lose(&t.name) {
        return Ok(());
    }
    let why = format!(
        "Its rows go too, so you need the right to delete them: `{}.delete`.",
        t.name
    );
    Err(alert(&page.ctx, StatusCode::FORBIDDEN, &why))
}

pub(super) async fn drop_form(page: Page) -> Answer {
    let t = page.object().await?;
    droppable(&page, &t.row)?;
    let values = what_goes(&page, &t.row).await?;
    let title = format!("Drop {}?", page.label(&t.row));
    page.form("drop.html", &title, &t.row, values, None)
}

pub(super) async fn drop_it(page: Page) -> Answer {
    let t = page.object().await?;
    droppable(&page, &t.row)?;
    let sure = if page.posted("sure").is_empty() {
        let why = "Nothing was dropped. Tick the box to say that you are sure.";
        Err(unfit(why.to_owned()))
    } else {
        page.fresh(&t.row)
    };
    let gone = match sure {
        Ok(tables) => {
            let gone = tables.drop_table(&t.spec.table, DataLoss::Allow).await;
            gone.map_err(|e| page.explain(&e))
        }
        Err(wrong) => Err(wrong),
    };
    match gone {
        Ok(row) => page.done(&row, AuditOp::Delete).await,
        Err(wrong) => {
            let values = what_goes(&page, &t.row).await?;
            let title = format!("Drop {}?", page.label(&t.row));
            page.form("drop.html", &title, &t.row, values, Some(wrong))
        }
    }
}

/// Finishing a change needs the rights to begin it.
fn may_finish(page: &Page, row: &DynTable) -> bool {
    let Some(pending) = &row.pending else {
        return false;
    };
    let spec = |of: &str| serde_json::from_value::<DynModelSpec>(pending[of].clone()).ok();
    let steps: Option<Vec<DynStep>> = serde_json::from_value(pending["steps"].clone()).ok();
    let loses = match (spec("old"), spec("new"), steps) {
        (None, Some(_), _) => false,
        (Some(old), Some(new), Some(steps)) => steps.iter().any(|s| s.loses(&old, &new)),
        _ => true,
    };
    let right = match (pending["old"].is_null(), pending["new"].is_null()) {
        (true, _) => "add",
        (_, true) => "delete",
        _ => "change",
    };
    page.ctx.holds(TABLE, right) && (!loses || !has_own_rows(row) || page.may_lose(&row.name))
}

pub(super) async fn finish(page: Page) -> Answer {
    end(page, true).await
}

pub(super) async fn undo(page: Page) -> Answer {
    end(page, false).await
}

/// End a half-done change: forward, or back to what was before.
async fn end(page: Page, forward: bool) -> Answer {
    let (row, _) = page.row().await?;
    if row.pending.is_none() {
        // Someone else ended it a moment ago.
        return Ok(Redirect::to(&page.url_of(&row, "")).into_response());
    }
    if !may_finish(&page, &row) {
        let why = "You may not finish this change. Ask who began it, or a superuser.";
        return Err(alert(&page.ctx, StatusCode::FORBIDDEN, why));
    }
    let (name, making) = (stored(&row.name), is_being_made(&row));
    let ended = if forward {
        page.tables.resume(&name).await
    } else {
        page.tables.undo(&name).await
    };
    let row = ended.map_err(|e| page.refused(&e))?;
    if making && row.state == DynState::Ready {
        return page.made(&row).await;
    }
    let op = match row.state {
        DynState::Dropped => AuditOp::Delete,
        _ => AuditOp::Update,
    };
    page.done(&row, op).await
}
