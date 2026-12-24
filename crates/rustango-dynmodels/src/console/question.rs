//! The form of a question over tables: what was typed, kept as text so a
//! refused form shows it again, and the query it describes.

use serde::Serialize;

use super::form::column_name;
use crate::tables::ask::{fits, type_of};
use crate::text::Asked;
use crate::{
    DynCondition, DynExpr, DynFunction, DynIdent, DynJoin, DynModelError, DynModelSpec, DynOrder,
    DynQuerySpec, DynShown, DynTotal, DynType, MAX_COLUMNS,
};

/// What a column of the answer shows: the posted word, what the list shows.
pub(super) const SHOWS: [(&str, &str); 12] = [
    ("value", "The value"),
    ("day", "The day"),
    ("week", "The week (its Monday)"),
    ("month", "The month"),
    ("quarter", "The quarter"),
    ("year", "The year"),
    ("count", "How many rows"),
    ("different", "How many different"),
    ("sum", "Sum"),
    ("avg", "Average"),
    ("min", "Smallest"),
    ("max", "Largest"),
];

/// The most lines of one list.
const LINES: usize = 30;

fn bucket(word: &str) -> Option<DynFunction> {
    Some(match word {
        "day" => DynFunction::Date,
        "week" => DynFunction::StartOfWeek,
        "month" => DynFunction::StartOfMonth,
        "quarter" => DynFunction::StartOfQuarter,
        "year" => DynFunction::StartOfYear,
        _ => return None,
    })
}

fn total(word: &str) -> Option<DynTotal> {
    Some(match word {
        "count" => DynTotal::Count,
        "different" => DynTotal::CountDistinct,
        "sum" => DynTotal::Sum,
        "avg" => DynTotal::Avg,
        "min" => DynTotal::Min,
        "max" => DynTotal::Max,
        _ => return None,
    })
}

/// The word of [`SHOWS`] for which `is` holds.
fn word_of(is: impl Fn(&str) -> bool) -> String {
    let found = SHOWS.iter().map(|(word, _)| *word).find(|w| is(w));
    found.unwrap_or("value").to_owned()
}

/// One link the question follows.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(super) struct Follow {
    /// `customer_id`, or `customer.city_id` of a table linked before.
    pub(super) path: String,
    /// What the formulas call the linked table; made from the path when empty.
    pub(super) name: String,
    /// The path the name was made for.
    pub(super) was: String,
    /// Keep the rows without one.
    pub(super) keep: bool,
    pub(super) deleted: bool,
}

/// One column of the answer.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(super) struct Shown {
    pub(super) name: String,
    pub(super) show: String,
    pub(super) of: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(super) struct Sorted {
    pub(super) name: String,
    pub(super) desc: bool,
}

/// What the buttons of the form ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pressed {
    Save,
    /// Show the first rows.
    Look,
    /// Show the form again with other lines.
    Lines,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(super) struct Question {
    pub(super) label: String,
    /// The name in the database; made from the label when empty.
    pub(super) name: String,
    /// `view` or `summary`.
    pub(super) keep: String,
    pub(super) from: String,
    pub(super) links: Vec<Follow>,
    pub(super) columns: Vec<Shown>,
    pub(super) only: Vec<String>,
    pub(super) having: Vec<String>,
    pub(super) order: Vec<Sorted>,
    pub(super) limit: String,
    pub(super) deleted: bool,
}

/// What does not fit, and in which field of the form.
pub(super) struct Misfit {
    pub(super) field: String,
    pub(super) why: String,
}

fn misfit(field: impl Into<String>, why: impl Into<String>) -> Misfit {
    let (field, why) = (field.into(), why.into());
    Misfit { field, why }
}

impl Question {
    /// An empty question over `from`.
    pub(super) fn blank(from: &str) -> Self {
        let mut out = Self {
            keep: "view".to_owned(),
            from: from.to_owned(),
            columns: vec![Shown::default(); 2],
            ..Self::default()
        };
        out.fill_up();
        out
    }

    /// The form that would make `query`.
    pub(super) fn of(query: &DynQuerySpec) -> Self {
        let link = |j: &DynJoin| {
            let path = match &j.through {
                Some(t) => format!("{t}.{}", j.column),
                None => j.column.to_string(),
            };
            Follow {
                was: path.clone(),
                path,
                name: j.name.to_string(),
                keep: j.left,
                deleted: j.with_deleted,
            }
        };
        let column = |o: &crate::DynOutput| {
            let (show, of) = match &o.value {
                DynShown::Value(e) => match e {
                    DynExpr::Call { function, args }
                        if args.len() == 1
                            && word_of(|w| bucket(w) == Some(*function)) != "value" =>
                    {
                        let word = word_of(|w| bucket(w) == Some(*function));
                        (word, args[0].to_string())
                    }
                    e => ("value".to_owned(), e.to_string()),
                },
                DynShown::Total { function, of } => {
                    let word = word_of(|w| total(w) == Some(*function));
                    (
                        word,
                        of.as_ref().map(ToString::to_string).unwrap_or_default(),
                    )
                }
            };
            Shown {
                name: o.name.to_string(),
                show,
                of,
            }
        };
        let lines = |c: &Option<DynCondition>| match c {
            None => Vec::new(),
            Some(DynCondition::And(all)) => all.iter().map(ToString::to_string).collect(),
            Some(one) => vec![one.to_string()],
        };
        let mut out = Self {
            from: query.from.to_string(),
            links: query.joins.iter().map(link).collect(),
            columns: query.outputs.iter().map(column).collect(),
            only: lines(&query.only),
            having: lines(&query.having),
            order: query
                .order
                .iter()
                .map(|o| Sorted {
                    name: o.name.to_string(),
                    desc: o.desc,
                })
                .collect(),
            limit: query.limit.map(|n| n.to_string()).unwrap_or_default(),
            deleted: query.with_deleted,
            ..Self::default()
        };
        out.fill_up();
        out
    }

    /// One empty line where a list has none.
    fn fill_up(&mut self) {
        if self.columns.is_empty() {
            self.columns.push(Shown::default());
        }
        for list in [&mut self.only, &mut self.having] {
            if list.is_empty() {
                list.push(String::new());
            }
        }
        if self.order.is_empty() {
            self.order.push(Sorted::default());
        }
    }

    /// The posted form, and which button sent it.
    pub(super) fn read(pairs: &[(String, String)]) -> (Self, Pressed) {
        let mut form = Self::default();
        let mut pressed = Pressed::Save;
        let (mut add, mut remove) = (String::new(), String::new());
        for (key, value) in pairs {
            let text = value.trim().to_owned();
            match &**key {
                "label" => form.label = text,
                "name" => form.name = text,
                "keep" => form.keep = text,
                "from" => form.from = text,
                "limit" => form.limit = text,
                "deleted" => form.deleted = true,
                "act" if text == "look" => pressed = Pressed::Look,
                "_add" => add = text,
                "_remove" => remove = text,
                "_use" => pressed = Pressed::Lines,
                _ => form.set(key, text),
            }
        }
        if !add.is_empty() || !remove.is_empty() {
            pressed = Pressed::Lines;
        }
        form.add(&add);
        if let Some((list, n)) = remove.split_once('.') {
            form.remove(list, n.parse().unwrap_or(usize::MAX));
        }
        form.fill_up();
        (form, pressed)
    }

    fn add(&mut self, list: &str) {
        match list {
            "links" => push(&mut self.links),
            "columns" => push(&mut self.columns),
            "only" => push(&mut self.only),
            "having" => push(&mut self.having),
            "order" => push(&mut self.order),
            _ => {}
        }
    }

    fn remove(&mut self, list: &str, n: usize) {
        match list {
            "links" => take(&mut self.links, n),
            "columns" => take(&mut self.columns, n),
            "only" => take(&mut self.only, n),
            "having" => take(&mut self.having, n),
            "order" => take(&mut self.order, n),
            _ => {}
        }
    }

    /// `c3_show`: what line 3 of the columns shows. Anything else is not ours.
    fn set(&mut self, key: &str, text: String) {
        let Some((line, field)) = key.split_once('_') else {
            return;
        };
        let list = line.trim_end_matches(|c: char| c.is_ascii_digit());
        let at = line[list.len()..].parse::<usize>().ok();
        let Some(n) = at.filter(|n| *n < MAX_COLUMNS) else {
            return;
        };
        match (list, field) {
            ("j", "path") => at_line(&mut self.links, n).path = text,
            ("j", "name") => at_line(&mut self.links, n).name = text,
            ("j", "was") => at_line(&mut self.links, n).was = text,
            ("j", "keep") => at_line(&mut self.links, n).keep = true,
            ("j", "deleted") => at_line(&mut self.links, n).deleted = true,
            ("c", "name") => at_line(&mut self.columns, n).name = text,
            ("c", "show") => at_line(&mut self.columns, n).show = text,
            ("c", "of") => at_line(&mut self.columns, n).of = text,
            ("w", "test") => *at_line(&mut self.only, n) = text,
            ("h", "test") => *at_line(&mut self.having, n) = text,
            ("o", "name") => at_line(&mut self.order, n).name = text,
            ("o", "desc") => at_line(&mut self.order, n).desc = text == "1",
            _ => {}
        }
    }

    /// Give each link its name, and forget one whose table is not in `specs`
    /// or not linked any more.
    pub(super) fn name_links(&mut self, specs: &[DynModelSpec]) {
        for i in 0..self.links.len() {
            let (before, rest) = self.links.split_at_mut(i);
            let link = &mut rest[0];
            if link.path.is_empty() || link.was != link.path {
                link.name.clear();
            }
            if link.path.is_empty() {
                continue;
            }
            let known = links_of(&self.from, before, specs);
            let Some((_, column, _)) = known.into_iter().find(|(path, ..)| *path == link.path)
            else {
                *link = Follow::default();
                continue;
            };
            if link.name.is_empty() {
                let plain = column.strip_suffix("_id").unwrap_or(&column);
                let free = |name: &String| !before.iter().any(|b| b.name == *name);
                let names = std::iter::once(plain.to_owned());
                let mut names = names.chain((2..).map(|n| format!("{plain}{n}")));
                link.name = names.find(free).unwrap_or_default();
            }
            link.was.clone_from(&link.path);
        }
    }

    /// The query this form describes, over the tables `specs`.
    ///
    /// # Errors
    /// What to change, in plain words.
    pub(super) fn query(&self, specs: &[DynModelSpec]) -> Result<DynQuerySpec, Misfit> {
        let from = DynIdent::new(self.from.clone());
        let from = from.map_err(|_| misfit("from", "Choose a table."))?;
        let mut q = DynQuerySpec::new(from);
        q.with_deleted = self.deleted;
        for (i, link) in self.links.iter().enumerate() {
            if !link.path.is_empty() {
                let join = self.join(i, specs);
                q = q.join(join.map_err(|why| misfit(format!("j{i}_path"), why))?);
            }
        }
        for (i, c) in self.columns.iter().enumerate() {
            if c.name.is_empty() && c.of.is_empty() && matches!(&*c.show, "" | "value") {
                continue;
            }
            let at = format!("Column {}", i + 1);
            let value = c.value(&q, specs);
            let value = value.map_err(|e| misfit(format!("c{i}_of"), told(&at, &e)))?;
            let name = c.name_for(self.keep == "view");
            let name = name.map_err(|e| misfit(format!("c{i}_name"), format!("{at}: {e}")))?;
            if q.outputs.iter().any(|o| o.name == name) {
                let why = format!("{at}: another column is called `{name}` already.");
                return Err(misfit(format!("c{i}_name"), why));
            }
            q = match value {
                DynShown::Value(e) => q.show(name, e),
                DynShown::Total { function, of } => match of {
                    Some(e) => q.total(name, function, e),
                    None => q.count(name),
                },
            };
        }
        if q.outputs.is_empty() {
            let why =
                "The answer has no columns. Fill in at least one line under \"What to show\".";
            return Err(misfit("c0_of", why));
        }
        for (i, text) in filled(&self.only) {
            let test = DynCondition::read(text, &|piece| fits(&q, specs, piece));
            let at = format!("Filter {}", i + 1);
            let test = test.map_err(|e| misfit(format!("w{i}_test"), told(&at, &e)))?;
            q = q.only(test);
        }
        for (i, text) in filled(&self.having) {
            let at = format!("Filter {} of the groups", i + 1);
            let test = DynCondition::parse(text);
            let test = test.map_err(|e| misfit(format!("h{i}_test"), told(&at, &e)))?;
            q = q.having(test);
        }
        for (i, o) in self.order.iter().enumerate() {
            if o.name.is_empty() {
                continue;
            }
            let shown = q.outputs.iter().find(|c| c.name.as_str() == o.name);
            let Some(name) = shown.map(|c| c.name.clone()) else {
                let why = format!("Order {}: the answer has no column `{}`.", i + 1, o.name);
                return Err(misfit(format!("o{i}_name"), why));
            };
            q.order.push(DynOrder { name, desc: o.desc });
        }
        if !self.limit.is_empty() {
            let n = self.limit.parse().ok().filter(|n| *n > 0);
            let why = "Write a whole number for the first rows, such as 10.";
            q.limit = Some(n.ok_or_else(|| misfit("limit", why))?);
        }
        Ok(q)
    }

    fn join(&self, i: usize, specs: &[DynModelSpec]) -> Result<DynJoin, String> {
        let link = &self.links[i];
        let known = links_of(&self.from, &self.links[..i], specs);
        let Some((_, column, to)) = known.into_iter().find(|(path, ..)| *path == link.path) else {
            return Err("This link is not there any more. Choose another one.".to_owned());
        };
        let ident = |n: &str| DynIdent::column(n).map_err(|_| "Choose a link.".to_owned());
        let mut join = DynJoin::new(ident(&link.name)?, ident(&column)?, to);
        if let Some((t, _)) = link.path.split_once('.') {
            join = join.through(ident(t)?);
        }
        join.left = link.keep;
        join.with_deleted = link.deleted;
        Ok(join)
    }
}

fn push<T: Default>(list: &mut Vec<T>) {
    if list.len() < LINES {
        list.push(T::default());
    }
}

fn take<T>(list: &mut Vec<T>, n: usize) {
    if n < list.len() {
        list.remove(n);
    }
}

/// Line `n`, with the empty ones before it.
fn at_line<T: Default>(list: &mut Vec<T>, n: usize) -> &mut T {
    if list.len() <= n {
        list.resize_with(n + 1, T::default);
    }
    &mut list[n]
}

fn filled(list: &[String]) -> impl Iterator<Item = (usize, &String)> {
    list.iter().enumerate().filter(|(_, text)| !text.is_empty())
}

/// `e` of the formula in the line `at`.
fn told(at: &str, e: &DynModelError) -> String {
    match e {
        DynModelError::Formula { at: letter, why } => format!("{at}, at letter {letter}: {why}."),
        e => format!("{at}: {e}."),
    }
}

/// The table that `through` names among `links`.
fn table_of<'s>(
    from: &str,
    links: &[Follow],
    through: Option<&str>,
    specs: &'s [DynModelSpec],
) -> Option<&'s DynModelSpec> {
    let find = |name: &str| specs.iter().find(|s| s.table.as_str() == name);
    let Some(name) = through else {
        return find(from);
    };
    let i = links.iter().position(|l| l.name == name)?;
    let (through, column) = match links[i].path.split_once('.') {
        Some((t, c)) => (Some(t), c),
        None => (None, &*links[i].path),
    };
    let before = table_of(from, &links[..i], through, specs)?;
    let to = before.column(column)?.references.as_ref()?;
    find(to.table.as_str())
}

/// The links a question may follow after `links`: the path, its column, and
/// the table there.
pub(super) fn links_of(
    from: &str,
    links: &[Follow],
    specs: &[DynModelSpec],
) -> Vec<(String, String, DynIdent)> {
    let named = links.iter().filter(|l| !l.name.is_empty());
    let all = std::iter::once(None).chain(named.map(|l| Some(&*l.name)));
    let mut out = Vec::new();
    for through in all {
        let Some(spec) = table_of(from, links, through, specs) else {
            continue;
        };
        for c in spec.columns.iter().filter(|c| !c.is_hidden()) {
            let to = c.references.as_ref().map(|r| &r.table);
            let Some(to) = to.filter(|to| specs.iter().any(|s| s.table == **to)) else {
                continue;
            };
            let path = match through {
                Some(t) => format!("{t}.{}", c.name),
                None => c.name.to_string(),
            };
            out.push((path, c.name.to_string(), to.clone()));
        }
    }
    out
}

/// The columns the formulas may name: as they are written, and their column.
pub(super) fn columns_of<'s>(
    from: &str,
    links: &[Follow],
    specs: &'s [DynModelSpec],
) -> Vec<(String, &'s crate::DynColumn)> {
    let named = links.iter().filter(|l| !l.name.is_empty());
    let all = std::iter::once(None).chain(named.map(|l| Some(&*l.name)));
    let mut out = Vec::new();
    for through in all {
        let spec = table_of(from, links, through, specs);
        for c in spec.iter().flat_map(|s| &s.columns) {
            let own = DynExpr::column(c.name.clone());
            let name = match through.map(DynIdent::column) {
                Some(Ok(t)) => DynExpr::joined(t, c.name.clone()),
                _ => own,
            };
            if !c.is_hidden() {
                out.push((name.to_string(), c));
            }
        }
    }
    out
}

impl Shown {
    fn value(&self, q: &DynQuerySpec, specs: &[DynModelSpec]) -> Result<DynShown, DynModelError> {
        let function = total(&self.show);
        if self.of.is_empty() {
            if self.show == "count" {
                return Ok(DynShown::Total {
                    function: DynTotal::Count,
                    of: None,
                });
            }
            return Err(DynModelError::Formula {
                at: 1,
                why: "write a column or a formula".to_owned(),
            });
        }
        // JSON and files are shown as they are, and no formula takes them.
        let e = match DynExpr::parse(&self.of)? {
            e @ (DynExpr::Column(_) | DynExpr::Joined { .. }) if function.is_none() => {
                let seen = fits(q, specs, Asked::Value(&e));
                match (seen, bucket(&self.show)) {
                    // The query itself takes it as it is.
                    (Err(_), None) if type_of(q, specs, &e).is_some() => e,
                    (Err(why), _) => return Err(DynModelError::Formula { at: 1, why }),
                    (Ok(()), _) => e,
                }
            }
            _ => DynExpr::read(&self.of, &|piece| fits(q, specs, piece))?,
        };
        if let Some(function) = function {
            let of = Some(e);
            return Ok(DynShown::Total { function, of });
        }
        let Some(function) = bucket(&self.show) else {
            return Ok(DynShown::Value(e));
        };
        // The day of a date is the date.
        let day = function == DynFunction::Date;
        if day && type_of(q, specs, &e) == Some(DynType::Date) {
            return Ok(DynShown::Value(e));
        }
        let e = DynExpr::call(function, vec![e]);
        fits(q, specs, Asked::Value(&e)).map_err(|why| DynModelError::Formula { at: 1, why })?;
        Ok(DynShown::Value(e))
    }

    /// Its name: the typed one, or one that says what it shows.
    fn name_for(&self, is_view: bool) -> Result<DynIdent, String> {
        let name = match (&*self.name, DynExpr::parse(&self.of)) {
            ("", Ok(DynExpr::Column(c) | DynExpr::Joined { column: c, .. })) => {
                match bucket(&self.show).map(|_| &*self.show) {
                    Some(word) => word.to_owned(),
                    None if total(&self.show).is_some() => format!("{}_{c}", self.show),
                    None => c.to_string(),
                }
            }
            ("", _) if self.of.is_empty() => "rows".to_owned(),
            (typed, _) => typed.to_owned(),
        };
        // The key of a view is the one of its table.
        if is_view && name == "id" {
            return DynIdent::column("id").map_err(|e| e.to_string());
        }
        column_name(&name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DynColumn, DynOnDelete};

    fn id(name: &str) -> DynIdent {
        DynIdent::column(name).unwrap()
    }

    /// Orders of customers, who live in cities.
    fn specs() -> Vec<DynModelSpec> {
        let key = || DynColumn::id(id("id"));
        let link = |name: &str, to: &str| {
            DynColumn::new(id(name), DynType::I64).references(id(to), DynOnDelete::Restrict)
        };
        let text = |name: &str| DynColumn::new(id(name), DynType::String).max_length(40);
        let mut token = text("mark");
        token.secret = true;
        vec![
            DynModelSpec::new(
                id("ud_orders"),
                vec![
                    key(),
                    link("customer_id", "ud_customers"),
                    DynColumn::new(id("total"), DynType::Decimal).decimal(12, 2),
                    DynColumn::new(id("placed"), DynType::Date),
                    DynColumn::new(id("made"), DynType::DateTime),
                    token,
                ],
            ),
            DynModelSpec::new(
                id("ud_customers"),
                vec![key(), text("name"), link("city_id", "ud_cities")],
            ),
            DynModelSpec::new(id("ud_cities"), vec![key(), text("name")]),
        ]
    }

    fn typed(pairs: &[(&str, &str)]) -> (Question, Pressed) {
        let own = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
        Question::read(&pairs.iter().map(own).collect::<Vec<_>>())
    }

    fn query(pairs: &[(&str, &str)]) -> Result<DynQuerySpec, Misfit> {
        let (mut form, _) = typed(pairs);
        form.name_links(&specs());
        form.query(&specs())
    }

    fn refused(pairs: &[(&str, &str)]) -> (String, String) {
        let mut all = vec![("from", "ud_orders")];
        all.extend(pairs);
        let Err(wrong) = query(&all) else {
            panic!("{pairs:?} was taken");
        };
        (wrong.field, wrong.why)
    }

    #[test]
    fn the_form_writes_the_query_and_reads_it_back() {
        let made = query(&[
            ("keep", "view"),
            ("from", "ud_orders"),
            ("j0_path", "customer_id"),
            ("j1_path", "customer.city_id"),
            ("j1_keep", "on"),
            ("c0_show", "month"),
            ("c0_of", "made"),
            ("c1_of", "city.name"),
            ("c1_name", "City"),
            ("c2_show", "sum"),
            ("c2_of", "total * 2"),
            ("c2_name", "spent"),
            ("c3_show", "count"),
            ("c4_show", "avg"),
            ("c4_of", "total"),
            ("w0_test", "total > 1"),
            ("w1_test", "customer.name <> 'x' or total < 9"),
            ("h0_test", "spent > 10"),
            ("o0_name", "spent"),
            ("o0_desc", "1"),
            ("limit", "10"),
        ]);
        let made = made.unwrap_or_else(|w| panic!("{}: {}", w.field, w.why));
        let names: Vec<&str> = made.outputs.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["month", "city", "spent", "rows", "avg_total"]);
        assert_eq!(made.joins[1].table.as_str(), "ud_cities");
        assert!(made.joins[1].left && !made.joins[0].left);
        assert_eq!(made.limit, Some(10));
        let mut back = Question::of(&made);
        back.keep = "view".to_owned();
        assert_eq!(back.columns[0].show, "month");
        assert_eq!(back.only.len(), 2);
        let again = back.query(&specs());
        assert!(again.is_ok_and(|again| again == made));
    }

    #[test]
    fn a_day_of_a_date_is_the_date() {
        let all = [
            ("from", "ud_orders"),
            ("c0_show", "day"),
            ("c0_of", "placed"),
        ];
        let made = query(&all).unwrap_or_else(|w| panic!("{}", w.why));
        assert_eq!(
            made.outputs[0].value,
            DynShown::Value(DynExpr::column(id("placed")))
        );
    }

    #[test]
    fn a_wrong_line_is_named() {
        let wrong = |pairs: &[(&str, &str)], field: &str, says: &str| {
            let (at, why) = refused(pairs);
            assert_eq!(at, field, "{why}");
            assert!(why.contains(says), "{why}");
        };
        wrong(&[], "c0_of", "no columns");
        wrong(&[("c1_of", "nothing")], "c1_of", "Column 2, at letter 1");
        wrong(&[("c0_of", "mark")], "c0_of", "mark");
        wrong(
            &[("c0_of", "total"), ("w0_test", "total > mark")],
            "w0_test",
            "at letter 9",
        );
        wrong(
            &[("c0_of", "total"), ("w0_test", "total +")],
            "w0_test",
            "Filter 1",
        );
        wrong(
            &[("c0_of", "total"), ("c1_of", "total")],
            "c1_name",
            "already",
        );
        wrong(
            &[("c0_of", "total"), ("o0_name", "cost")],
            "o0_name",
            "cost",
        );
        wrong(
            &[("c0_of", "total"), ("limit", "-1")],
            "limit",
            "whole number",
        );
        wrong(&[("c0_show", "sum")], "c0_of", "write a column");
        wrong(&[("c0_of", "1 + 1")], "c0_name", "no name");
    }

    #[test]
    fn lines_come_and_go() {
        let (form, pressed) = typed(&[("c0_of", "a"), ("c1_of", "b"), ("_remove", "columns.0")]);
        assert_eq!((form.columns.len(), &*form.columns[0].of), (1, "b"));
        assert_eq!(pressed, Pressed::Lines);
        let (form, _) = typed(&[("c0_of", "a"), ("_add", "links")]);
        assert_eq!(form.links.len(), 1);
        // A number from outside makes no long list.
        let (form, _) = typed(&[("c99999_of", "a"), ("é_x", "a"), ("_remove", "links.7")]);
        assert_eq!(form.columns.len(), 1);
        // A link that went takes those through it along.
        let mut form = typed(&[("from", "ud_orders"), ("j0_path", "customer.city_id")]).0;
        form.name_links(&specs());
        assert_eq!(form.links[0], Follow::default());
    }
}
