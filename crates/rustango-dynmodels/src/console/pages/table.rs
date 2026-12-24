//! The list, a new table, one table's page, and what happens to a whole table.

use super::super::form::{table_label, table_name, Asked, Form, KINDS};
use super::super::words::{condition_text, default_text, kind_of, on_delete_text, step_text};
use super::*;
use crate::{DataLoss, DynChange, DynColumn, ReflectOptions};

/// The most entries of the history on a page.
const HISTORY: i64 = 20;

pub(super) async fn list(page: Page) -> Answer {
    let rows: Vec<Value> = page
        .all()
        .await?
        .iter()
        .map(|t| {
            let ready = t.state == DynState::Ready;
            json!({
                "id": id_of(t),
                "label": page.label(t),
                "name": t.name,
                "ready": ready,
                "columns": t.table_spec().ok().map(|s| shown_columns(&s).count()),
                "rows_url": (ready && page.ctx.holds(&t.name, "view"))
                    .then(|| page.ctx.url(&format!("/{}", t.name))),
            })
        })
        .collect();
    let values = json!({ "rows": rows, "may_add": page.ctx.holds(TABLE, "add") });
    page.render("list.html", "Tables", values)
}

/// The columns a table's page lists and the list counts, the key too.
fn shown_columns(spec: &DynModelSpec) -> impl Iterator<Item = &DynColumn> {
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
    let crumbs = vec![AdminCrumb::new("Tables", page.url(""))];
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
    let made = match form.spec(page.console.rules.prefix(), &specs) {
        Ok(spec) => {
            let made = page.tables.create(&spec, &form.label).await;
            made.map_err(|e| page.explain(&e))
        }
        Err(why) => Err(unfit(why)),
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

/// The changes of the table `name`, the newest first, also under its older
/// names, back to when it was made.
async fn history(page: &Page, name: &str) -> Result<Vec<DynChange>, DynModelError> {
    let mut out: Vec<DynChange> = Vec::new();
    let mut name = name.to_owned();
    let mut last = i64::MAX;
    'names: loop {
        for c in page.tables.history(&name, HISTORY).await? {
            let id = c.id.get().copied().unwrap_or_default();
            // Newer entries of an older name are another table's.
            if id >= last {
                continue;
            }
            last = id;
            let was = c.before.as_ref().map(|s| s["table"].as_str());
            let was = was.map(|n| n.unwrap_or_default().to_owned());
            out.push(c);
            match was {
                None => return Ok(out),
                _ if out.len() as i64 >= HISTORY => return Ok(out),
                Some(old) if old != name => {
                    name = old;
                    continue 'names;
                }
                Some(_) => {}
            }
        }
        return Ok(out);
    }
}

/// One entry in plain words; a secret column stays without a name.
fn entry(c: &DynChange) -> Value {
    let specs = [&c.before, &c.after].map(|s| {
        let spec = s.clone().map(serde_json::from_value::<DynModelSpec>);
        spec.and_then(Result::ok)
    });
    let secret = |n: &DynIdent| {
        let mut specs = specs.iter().flatten();
        specs.any(|s| {
            let by = |h: &DynColumn| s.uses_of_column(h.name.as_str());
            let mut hidden = s.columns.iter().filter(|c| c.is_hidden());
            hidden.any(|h| {
                h.name == *n
                    || by(h)
                        .iter()
                        .any(|u| u.split(' ').nth(1) == Some(n.as_str()))
            })
        })
    };
    let say = |s: &DynStep| match s.names().into_iter().any(secret) {
        true => "Changed something about a hidden column".to_owned(),
        false => step_text(s),
    };
    let said: Vec<String> = steps_of(&c.steps).iter().map(say).collect();
    json!({
        "who": c.who, "at": c.at.format("%Y-%m-%d %H:%M UTC").to_string(), "said": said,
    })
}

pub(super) async fn detail(page: Page) -> Answer {
    let (row, all) = page.row().await?;
    let label = page.label(&row);
    let ready = row.state == DynState::Ready;
    let spec = row.table_spec().map_err(|e| page.refused(&e))?;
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
                "choices": c.choices,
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
    let changes = history(&page, &row.name).await.unwrap_or_default();
    let values = json!({
        "id": id_of(&row), "name": row.name, "ready": ready, "columns": columns,
        "version": row.version, "indexes": indexes, "checks": checks, "used_by": used_by,
        "history": changes.iter().map(entry).collect::<Vec<_>>(),
        "may_change": may("change"),
        "may_drop": may("delete") && page.may_lose(&row.name),
        "may_finish": !ready && may_finish(&page, &row),
        "being_made": is_being_made(&row),
        "rows_url": rows("view", ""), "add_url": rows("add", "/new"),
        "sharing": sharing::of(&page, &row).await, "choices": sharing::CHOICES,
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

/// The other tables of `all` with a link to `row`.
fn pointing_here<'t>(row: &'t DynTable, all: &'t [DynTable]) -> impl Iterator<Item = &'t DynTable> {
    let points = |c: &DynColumn, to: &str| {
        let link = c.references.as_ref();
        link.is_some_and(|r| r.table.as_str() == to)
    };
    all.iter().filter(move |t| {
        t.name != row.name
            && t.table_spec()
                .is_ok_and(|s| s.columns.iter().any(|c| points(c, &row.name)))
    })
}

pub(super) async fn rename_form(page: Page) -> Answer {
    let t = page.table().await?;
    let values = json!({ "new_label": page.label(&t.row), "new_name": t.row.name });
    page.form("rename.html", "Rename the table", &t.row, values, None)
}

pub(super) async fn rename(page: Page) -> Answer {
    let t = page.table().await?;
    let (label, name) = (page.posted("label"), page.posted("name"));
    match try_rename(&page, &t, label, name).await {
        Ok(row) => page.done(&row, AuditOp::Update).await,
        Err(wrong) => {
            let values = json!({ "new_label": label, "new_name": name });
            page.form(
                "rename.html",
                "Rename the table",
                &t.row,
                values,
                Some(wrong),
            )
        }
    }
}

async fn try_rename(page: &Page, t: &Table, label: &str, name: &str) -> Result<DynTable, Wrong> {
    page.fresh(&t.row)?;
    table_label(label).map_err(unfit)?;
    let to = match name {
        "" => stored(&t.row.name),
        name => table_name(page.console.rules.prefix(), name).map_err(unfit)?,
    };
    let mut row = t.row.clone();
    if to != t.spec.table {
        let moved = page.tables.rename_table(&t.spec.table, &to).await;
        row = moved.map_err(|e| page.explain(&e))?;
    }
    let set = page.tables.set_label(&to, label).await;
    set.map_err(|e| page.explain(&e))?;
    label.clone_into(&mut row.label);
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
    let model = page.tables.model(&t.name, ReflectOptions::default()).await;
    let rows = match model {
        Ok(m) => m.objects().count(page.pool()).await.ok(),
        Err(_) => None,
    };
    Ok(json!({ "rows": rows, "used_by": used_by, "hidden": hidden }))
}

/// Who may drop a table may delete its rows.
fn droppable(page: &Page, t: &DynTable) -> Result<(), Response> {
    if page.may_lose(&t.name) {
        return Ok(());
    }
    let why = format!(
        "Its rows go too, so you need the right to delete them: `{}.delete`.",
        t.name
    );
    Err(alert(&page.ctx, StatusCode::FORBIDDEN, &why))
}

pub(super) async fn drop_form(page: Page) -> Answer {
    let t = page.table().await?;
    droppable(&page, &t.row)?;
    let values = what_goes(&page, &t.row).await?;
    let title = format!("Drop {}?", page.label(&t.row));
    page.form("drop.html", &title, &t.row, values, None)
}

pub(super) async fn drop_it(page: Page) -> Answer {
    let t = page.table().await?;
    droppable(&page, &t.row)?;
    let sure = if page.posted("sure").is_empty() {
        let why = "Nothing was dropped. Tick the box to say that you are sure.";
        Err(unfit(why.to_owned()))
    } else {
        page.fresh(&t.row)
    };
    let gone = match sure {
        Ok(()) => {
            let gone = page.tables.drop_table(&t.spec.table, DataLoss::Allow).await;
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
    let loses = |s: &DynStep| matches!(s, DynStep::DropTable | DynStep::DropColumn(_));
    let loses = steps_of(&pending["steps"]).iter().any(loses);
    let right = match (pending["old"].is_null(), pending["new"].is_null()) {
        (true, _) => "add",
        (_, true) => "delete",
        _ => "change",
    };
    page.ctx.holds(TABLE, right) && (!loses || page.may_lose(&row.name))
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
