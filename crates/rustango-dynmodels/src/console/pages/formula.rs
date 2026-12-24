//! The box a person types a formula in, with a look at the result before it is
//! saved: for a calculated column, a rule, and an index over some rows.

use rustango::__dynmodels::admin_rows;
use rustango::core::{Expr, Op, SqlValue};

use super::super::form::column_name;
use super::super::words::{function_help, kind_of};
use super::columns::first_up;
use super::*;
use crate::check::not_in_formula;
use crate::formula::{fit, lower, lower_condition, DynResult, Source};
use crate::resolvers::ForAdmin;
use crate::text::Asked;
use crate::{aggregates, DynColumn, DynCondition, DynExpr, DynFunction, DynValue, DynWhen};

/// What a look says when the database gives an error.
pub(super) const CANNOT: &str =
    "The database cannot calculate this for the rows there are. A number may be too large.";

/// The rows a look shows.
const ROWS: i64 = 10;

/// What a formula is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum For {
    Column,
    Rule,
    Index,
}

/// What is wrong with a formula, and at which letter, from 1.
struct Mistake {
    at: usize,
    why: String,
}

/// The box as it was posted.
pub(super) struct FormulaBox {
    of: For,
    text: String,
    wrong: Option<Mistake>,
    look: Option<Value>,
}

impl FormulaBox {
    pub(super) fn new(of: For, text: &str) -> Self {
        Self {
            of,
            text: text.to_owned(),
            wrong: None,
            look: None,
        }
    }

    pub(super) fn posted(of: For, page: &Page) -> Self {
        Self::new(of, page.posted("formula"))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// For the template `formula.html`.
    pub(super) fn json(&self, page: &Page, t: &Table) -> Value {
        let columns = t.spec.columns.iter().filter(|c| !c.is_hidden());
        let columns = columns.filter(|c| self.of != For::Column || refused(page, c).is_none());
        let columns: Vec<Value> = columns
            .map(|c| json!({ "name": c.name, "kind": kind_of(c) }))
            .collect();
        let functions = DynFunction::ALL.iter().map(|f| function_help(*f));
        json!({
            "text": self.text, "wrong": self.wrong.as_ref().map(|w| w.json(&self.text)),
            "look": self.look, "columns": columns, "functions": functions.collect::<Vec<_>>(),
        })
    }

    /// The error above the form, once the box knows the place.
    fn missed(&mut self, at: usize, why: &str) -> Wrong {
        let why = format!("{}.", first_up(why));
        self.wrong = Some(Mistake {
            at,
            why: why.clone(),
        });
        unfit(format!(
            "The formula is not right yet. At letter {at}: {why}"
        ))
    }

    fn failed(&mut self, page: &Page, e: &DynModelError) -> Wrong {
        match e {
            DynModelError::Formula { at, why } => self.missed(*at, why),
            e => page.explain(e),
        }
    }

    pub(super) fn value(&mut self, page: &Page, t: &Table) -> Result<DynExpr, Wrong> {
        let read = DynExpr::read(&self.text, &|piece| fits(page, t, self.of, piece));
        read.map_err(|e| self.failed(page, &e))
    }

    pub(super) fn test(&mut self, page: &Page, t: &Table) -> Result<DynCondition, Wrong> {
        let read = DynCondition::read(&self.text, &|piece| fits(page, t, self.of, piece));
        read.map_err(|e| self.failed(page, &e))
    }

    /// What `test` says of the first rows.
    pub(super) async fn look_at_test(
        &mut self,
        page: &Page,
        t: &Table,
        test: &DynCondition,
    ) -> Result<(), Wrong> {
        let words = |condition, yes: &str, no: &str| DynExpr::Case {
            when: vec![DynWhen {
                condition,
                then: DynExpr::value(yes),
            }],
            otherwise: Some(Box::new(DynExpr::value(no))),
        };
        // The database refuses only what is surely false: an empty value fits.
        let (title, says) = match self.of {
            For::Rule => ("Fits the rule", words(test.clone().negate(), "no", "yes")),
            _ => ("In the index", words(test.clone(), "yes", "no")),
        };
        self.look_at(page, t, title, &says).await
    }

    /// The first rows with the columns `e` reads, and what it gives there.
    pub(super) async fn look_at(
        &mut self,
        page: &Page,
        t: &Table,
        title: &str,
        e: &DynExpr,
    ) -> Result<(), Wrong> {
        let broke = |e: DynModelError| page.explain(&e);
        let pool = page.pool();
        let specs = &page.console.specs;
        let found = specs.for_admin(&t.row.name, &|_| false, (true, pool)).await;
        let Some(ForAdmin { model, .. }) = found.map_err(broke)? else {
            return Err(page.explain(&DynModelError::NotFound {
                table: t.row.name.clone(),
            }));
        };
        let rows = admin_rows(&page.ctx, model.schema(), &page.parts).await;
        let rows = rows.map_err(|r| {
            let why = "The rows could not be read, so there is nothing to look at.";
            (r.status(), why.to_owned())
        })?;
        if rows.unsure {
            self.look = Some(
                json!({ "none": "You may see only some of the rows, so none are shown here." }),
            );
            return Ok(());
        }
        let source = |_: Option<&str>, n: &str| {
            let holds = DynResult::of(t.spec.column(n)?);
            let f = model.columns().find(|f| f.column == n)?;
            let sql = Expr::Column(f.column);
            Some(Source { sql, holds })
        };
        let (value, is) = lower(e, &source).map_err(unfit)?;
        let key = model.key().map_err(broke)?.name;
        let mut names = vec![key];
        for c in e.columns() {
            let c = model.columns().find(|f| f.column == c.as_str());
            names.extend(c.map(|f| f.name).filter(|n| !names.contains(n)));
        }
        let first = model.objects().where_raw(rows.only).columns(&names);
        let first = first.order_by_asc(key).limit(ROWS).fetch(pool).await;
        let first = first.map_err(broke)?;
        let ty = t.spec.column(key).map(|c| c.ty);
        let id = |row: &crate::DynRow| {
            let v = match row.get(key)? {
                Value::Number(n) => DynValue::Int(n.as_i64()?),
                Value::String(s) => DynValue::Text(s.clone()),
                _ => return None,
            };
            fit(&v, ty?)
        };
        let ids: Vec<SqlValue> = first.iter().filter_map(id).collect();
        let given = model
            .objects()
            .filter_op(key, Op::In, SqlValue::List(ids))
            .values(&[key])
            .beside("__result", value, is.ty.field_type())
            .annotate("__rows", aggregates::count_all());
        let given = given.fetch(pool).await.map_err(|e| {
            tracing::warn!(target: "rustango::dynmodels", error = %e, "a look at a formula");
            unfit(CANNOT.to_owned())
        })?;
        let of = |row: &crate::DynRow| {
            let id = id(row)?.to_display_string();
            let its = given
                .iter()
                .find(|g| g.get(key).is_some_and(|k| k.to_display_string() == id))?;
            its.get("__result").map(result_text)
        };
        let lines: Vec<Vec<String>> = first
            .iter()
            .map(|row| {
                let cells = names.iter().map(|n| cell_text(row.get(n)));
                cells.chain([of(row).unwrap_or_default()]).collect()
            })
            .collect();
        self.look = Some(json!({ "head": names, "title": title, "rows": lines }));
        Ok(())
    }
}

pub(super) fn cell_text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "yes" } else { "no" }.to_owned(),
        Some(v) => v.to_string(),
    }
}

fn result_text(v: &SqlValue) -> String {
    match v {
        SqlValue::Null => String::new(),
        SqlValue::Bool(b) => if *b { "yes" } else { "no" }.to_owned(),
        v => v.to_display_string(),
    }
}

impl Mistake {
    /// The text in three parts: the wrong word is in the middle.
    fn json(&self, text: &str) -> Value {
        let chars: Vec<char> = text.chars().collect();
        let from = (self.at - 1).min(chars.len());
        let rest = &chars[from..];
        let word = |c: &&char| c.is_alphanumeric() || matches!(**c, '_' | '.');
        let n = match rest.first() {
            Some(q @ ('\'' | '"' | '`')) => {
                let end = rest[1..].iter().position(|c| c == q);
                end.map_or(rest.len(), |n| n + 2)
            }
            _ => rest.iter().take_while(word).count().max(1),
        };
        let to = (from + n).min(chars.len());
        let part = |from: usize, to: usize| chars[from..to].iter().collect::<String>();
        json!({
            "why": self.why, "before": part(0, from), "word": part(from, to),
            "after": part(to, chars.len()),
        })
    }
}

/// Why a calculated column cannot read `c`.
fn refused(page: &Page, c: &DynColumn) -> Option<&'static str> {
    not_in_formula(c, page.pool().dialect().kind())
}

/// Whether a piece of a formula fits the table.
fn fits(page: &Page, t: &Table, of: For, piece: Asked<'_>) -> Result<(), String> {
    let names = match &piece {
        Asked::Value(e) => e.columns(),
        Asked::Test(c) => c.columns(),
    };
    for name in names {
        // A secret column is not there, for a person.
        let found = t.spec.column(name.as_str()).filter(|c| !c.is_hidden());
        let c = found.ok_or_else(|| format!("there is no column `{name}`"))?;
        if let Some(why) = refused(page, c).filter(|_| of == For::Column) {
            return Err(format!("`{name}` is {why}"));
        }
    }
    let source = |join: Option<&str>, n: &str| t.spec.source(join, n);
    match piece {
        Asked::Value(e) => lower(e, &source).map(|_| ()),
        Asked::Test(c) => lower_condition(c, &source).map(|_| ()),
    }
}

impl Page {
    /// The button "Look at the result" was pressed, and nothing is saved.
    pub(super) fn only_looks(&self) -> bool {
        self.posted("act") == "look"
    }
}

/// The page of a calculated column; `was` is the one that is there.
fn show(
    page: &Page,
    t: &Table,
    was: Option<&DynColumn>,
    the: &FormulaBox,
    wrong: Option<Wrong>,
) -> Answer {
    // What it gives, once the formula reads.
    let gives = DynExpr::parse(&the.text).ok().and_then(|e| {
        let name = DynIdent::column("result").ok()?;
        let spec = t.spec.clone().calculated(name, e).ok()?;
        spec.columns.last().map(kind_of)
    });
    let gives = gives.filter(|_| the.wrong.is_none());
    let values = json!({
        "column": was.map(|c| &c.name), "new_name": page.posted("name"), "box": the.json(page, t),
        "gives": gives, "l": { "name": was.map(|c| &c.name) },
        "may_drop": was.is_some() && page.may_lose(&t.row.name),
    });
    let title = was.map_or_else(
        || "New calculated column".to_owned(),
        |c| format!("Column {}", c.name),
    );
    page.form("calculated.html", &title, &t.row, values, wrong)
}

pub(super) async fn new_form(page: Page) -> Answer {
    let t = page.table().await?;
    show(&page, &t, None, &FormulaBox::new(For::Column, ""), None)
}

/// The page of the calculated column `c`.
pub(super) fn form(page: &Page, t: &Table, c: &DynColumn, wrong: Option<Wrong>) -> Answer {
    let text = c.generated.as_ref().map(ToString::to_string);
    let the = FormulaBox::new(For::Column, &text.unwrap_or_default());
    show(page, t, Some(c), &the, wrong)
}

pub(super) async fn create(page: Page) -> Answer {
    let t = page.table().await?;
    save(&page, &t, None).await
}

/// Save the posted formula as `was`, or as a new column, or only look at it.
pub(super) async fn save(page: &Page, t: &Table, was: Option<&DynColumn>) -> Answer {
    let mut the = FormulaBox::posted(For::Column, page);
    match try_save(page, t, was, &mut the).await {
        Ok(Some(row)) => page.done(&row, AuditOp::Update).await,
        Ok(None) => show(page, t, was, &the, None),
        Err(wrong) => show(page, t, was, &the, Some(wrong)),
    }
}

/// `None` when it only looked.
async fn try_save(
    page: &Page,
    t: &Table,
    was: Option<&DynColumn>,
    the: &mut FormulaBox,
) -> Result<Option<DynTable>, Wrong> {
    let formula = the.value(page, t)?;
    let name = match was {
        Some(c) => Ok(c.name.clone()),
        None => column_name(page.posted("name")).map_err(|why| unfit(first_up(&why))),
    };
    if page.only_looks() {
        // Its type must fit this database too; the name can wait.
        let any = name.unwrap_or_else(|_| DynIdent::column("result").expect("a name"));
        let new = t.stored.clone().calculated(any, formula.clone());
        let new = new.map_err(|e| page.explain(&e))?;
        let kind = page.pool().dialect().kind();
        new.validate(kind).map_err(|e| page.explain(&e))?;
        the.look_at(page, t, "Result", &formula).await?;
        return Ok(None);
    }
    let tables = page.fresh(&t.row)?;
    let name = name?;
    if was.is_none() && t.spec.column(name.as_str()).is_some() {
        let why = format!("The table has a column `{name}` already. Choose another name.");
        return Err(unfit(why));
    }
    if was.is_none() {
        page.free([&name])?;
    }
    let made = tables.set_formula(&t.spec.table, &name, formula);
    made.await.map(Some).map_err(|e| page.explain(&e))
}
