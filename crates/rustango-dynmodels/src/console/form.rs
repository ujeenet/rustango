//! The forms of the table pages: what was typed, kept as text so a refused
//! form shows it again, and the part of a spec it describes.

use serde::Serialize;

use super::words::default_text;
use crate::{
    DynCheck, DynColumn, DynCondition, DynDefault, DynExpr, DynIdent, DynIndex, DynModelSpec,
    DynOnDelete, DynOp, DynType, DynValue, MAX_COLUMNS,
};

/// Empty lines of a new form.
const START: usize = 3;
/// The length of a short text without one.
const TEXT: u32 = 200;
/// The digits of a decimal without them.
const DIGITS: (u32, u32) = (12, 2);

/// The kinds a person picks from: the posted word and what the list shows.
pub(super) const KINDS: [(&str, &str); 9] = [
    ("text", "Text"),
    ("long_text", "Long text"),
    ("number", "Whole number"),
    ("decimal", "Decimal number"),
    ("yes_no", "Yes or no"),
    ("date", "Date"),
    ("datetime", "Date and time"),
    ("time", "Time"),
    ("link", "Link to a table"),
];

/// What a row does when the row it links to is deleted.
pub(super) const ON_DELETE: [(&str, &str); 3] = [
    ("restrict", "Refuse: a row in use cannot be deleted"),
    ("cascade", "Delete this row too"),
    ("set_null", "Leave the link empty"),
];

fn on_delete_word(rule: DynOnDelete) -> &'static str {
    match rule {
        DynOnDelete::Restrict => "restrict",
        DynOnDelete::Cascade => "cascade",
        DynOnDelete::SetNull => "set_null",
    }
}

/// One posted column line.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(super) struct Line {
    pub(super) name: String,
    pub(super) kind: String,
    pub(super) size: String,
    pub(super) default: String,
    /// The table a link points to.
    pub(super) target: String,
    /// One of [`ON_DELETE`]; the form of a whole table does not ask.
    pub(super) on_delete: String,
    /// The only texts allowed, one on each line.
    pub(super) choices: String,
    pub(super) required: bool,
    pub(super) unique: bool,
}

impl Line {
    fn is_blank(&self) -> bool {
        let texts = [
            &self.name,
            &self.size,
            &self.default,
            &self.target,
            &self.choices,
        ];
        texts.iter().all(|t| t.is_empty())
    }

    /// The line that would make `c`, for the form that changes it.
    pub(super) fn of(c: &DynColumn) -> Self {
        let size = match (c.max_length, c.decimal) {
            (Some(n), _) => n.to_string(),
            (_, Some(d)) => format!("{},{}", d.digits, d.places),
            _ => String::new(),
        };
        let link = c.references.as_ref();
        let kind = match (link, c.ty, c.max_length) {
            (Some(_), ..) => "link",
            (_, DynType::String, Some(_)) => "text",
            (_, DynType::String, None) => "long_text",
            (_, DynType::Decimal, _) => "decimal",
            _ => "same",
        };
        Self {
            name: c.name.to_string(),
            kind: kind.to_owned(),
            size: if link.is_some() { String::new() } else { size },
            default: default_text(c),
            target: link.map(|r| r.table.to_string()).unwrap_or_default(),
            on_delete: link.map_or("", |r| on_delete_word(r.on_delete)).to_owned(),
            choices: c.choices.join("\n"),
            required: !c.nullable,
            unique: c.unique,
        }
    }

    /// One posted column: the fields without a line number.
    pub(super) fn read(pairs: &[(String, String)]) -> Self {
        let mut line = Self::default();
        for (key, value) in pairs {
            line.set(key, value.trim().to_owned());
        }
        line
    }

    fn set(&mut self, field: &str, text: String) {
        match field {
            "name" => self.name = text,
            "kind" => self.kind = text,
            "size" => self.size = text,
            "default" => self.default = text,
            "target" => self.target = text,
            "on_delete" => self.on_delete = text,
            "choices" => self.choices = text.replace("\r\n", "\n"),
            "required" => self.required = true,
            "unique" => self.unique = true,
            _ => {}
        }
    }

    /// The column of this line; `targets` are the tables it may point to.
    pub(super) fn column(&self, targets: &[DynModelSpec]) -> Result<DynColumn, String> {
        let name = column_name(&self.name)?;
        let ty = match &*self.kind {
            "text" | "long_text" => DynType::String,
            "number" => DynType::I64,
            "decimal" => DynType::Decimal,
            "yes_no" => DynType::Bool,
            "date" => DynType::Date,
            "datetime" => DynType::DateTime,
            "time" => DynType::Time,
            "link" => return self.link(name, targets),
            _ => return Err("choose a type.".to_owned()),
        };
        self.fill(DynColumn::new(name, ty), None)
    }

    /// `was` with what this line changes; its name and what it links to stay.
    pub(super) fn change(&self, was: &DynColumn) -> Result<DynColumn, String> {
        if let Some(link) = &was.references {
            let mut c = was.clone().references(link.table.clone(), self.rule()?);
            c.nullable = !self.required;
            c.unique = self.unique;
            return Ok(c);
        }
        self.fill(was.clone(), Some(&Self::of(was)))
    }

    /// Size, default, choices and rules of a column that is no link. What
    /// reads as in the line `was` of the old column stays as it is.
    fn fill(&self, mut c: DynColumn, was: Option<&Self>) -> Result<DynColumn, String> {
        let same = |of: fn(&Self) -> &String| was.is_some_and(|w| of(w).trim() == of(self));
        match (c.ty, &*self.kind) {
            (DynType::String, _) if same(|l| &l.size) && same(|l| &l.kind) => {}
            (DynType::Decimal, _) if same(|l| &l.size) => {}
            (DynType::String, "long_text") if self.size.is_empty() => c.max_length = None,
            (DynType::String, "text") if self.size.is_empty() => c.max_length = Some(TEXT),
            (DynType::String, "text") => {
                let n = self.size.parse().ok().filter(|n| *n > 0);
                c.max_length = Some(n.ok_or("the length is a whole number, such as 200.")?);
            }
            (DynType::Decimal, _) => {
                let (digits, places) = self.digits()?;
                c = c.decimal(digits, places);
            }
            _ if self.size.is_empty() => {}
            _ => return Err("only text and decimals have a length. Leave it empty.".to_owned()),
        }
        if !same(|l| &l.choices) {
            let texts = self.choices.lines().map(str::trim);
            c.choices = texts.filter(|t| !t.is_empty()).map(str::to_owned).collect();
        }
        if !c.choices.is_empty() && c.ty != DynType::String {
            return Err("only a text has choices. Leave them empty.".to_owned());
        }
        c.nullable = !self.required;
        c.unique = self.unique;
        if !same(|l| &l.default) {
            c.default = self.default_of(&c)?;
        }
        Ok(c)
    }

    fn digits(&self) -> Result<(u32, u32), String> {
        if self.size.is_empty() {
            return Ok(DIGITS);
        }
        let (digits, places) = self
            .size
            .split_once([',', '.'])
            .unwrap_or((&self.size, "0"));
        let pair = digits.trim().parse().ok().zip(places.trim().parse().ok());
        pair.filter(|(d, p)| p <= d).ok_or_else(|| {
            "write the digits like 12,2: twelve digits, two of them after the point.".to_owned()
        })
    }

    fn default_of(&self, c: &DynColumn) -> Result<Option<DynDefault>, String> {
        if self.default.is_empty() {
            return Ok(None);
        }
        if c.ty == DynType::DateTime && self.default.eq_ignore_ascii_case("now") {
            return Ok(Some(DynDefault::Now));
        }
        let value = value_of(c, &self.default).map_err(|why| format!("its default: {why}"))?;
        Ok(Some(DynDefault::Value(value)))
    }

    fn rule(&self) -> Result<DynOnDelete, String> {
        match &*self.on_delete {
            "" | "restrict" => Ok(DynOnDelete::Restrict),
            "cascade" => Ok(DynOnDelete::Cascade),
            "set_null" if self.required => {
                Err("a required link cannot be left empty. Choose another way.".to_owned())
            }
            "set_null" => Ok(DynOnDelete::SetNull),
            _ => Err("choose what happens when the other row is deleted.".to_owned()),
        }
    }

    fn link(&self, name: DynIdent, targets: &[DynModelSpec]) -> Result<DynColumn, String> {
        if !self.size.is_empty() || !self.default.is_empty() || !self.choices.is_empty() {
            return Err("a link has no length, default or choices. Leave them empty.".to_owned());
        }
        let to = targets.iter().find(|t| t.table.as_str() == self.target);
        let to = to.ok_or("choose the table it links to.")?;
        let key = to.key().ok_or("the table it links to has no key.")?;
        let mut c = DynColumn::new(name, key.ty).references(to.table.clone(), self.rule()?);
        c.max_length = key.max_length;
        c.nullable = !self.required;
        c.unique = self.unique;
        Ok(c)
    }
}

/// A typed column name as the name it gets.
pub(super) fn column_name(text: &str) -> Result<DynIdent, String> {
    if text.is_empty() {
        return Err("it has no name.".to_owned());
    }
    let name = plain_name(text)
        .and_then(|n| DynIdent::column(n).ok())
        .ok_or(
        "use a name with the letters a to z, digits and spaces. Start with a letter, and keep it \
         under 60 characters.",
    )?;
    if name.as_str() == "id" {
        return Err("the table gets its `id` by itself. Choose another name.".to_owned());
    }
    if DynColumn::new(name.clone(), DynType::String).is_hidden() {
        return Err(
            "a name like this is kept for secrets, and no page would show it. Choose another name."
                .to_owned(),
        );
    }
    Ok(name)
}

/// The name of a table in the database, from what was typed.
pub(super) fn table_name(prefix: &str, text: &str) -> Result<DynIdent, String> {
    plain_name(text)
        .and_then(|n| {
            let rest = n.strip_prefix(prefix).unwrap_or(&n);
            DynIdent::new(format!("{prefix}{rest}")).ok()
        })
        .ok_or_else(|| {
            "Write a \"Name in the database\" with the letters a to z, digits and underscores, and \
             keep it short."
                .to_owned()
        })
}

pub(super) fn table_label(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Err("Give the table a name.".to_owned());
    }
    if text.chars().count() > 200 {
        return Err("The table's name has more than 200 characters.".to_owned());
    }
    Ok(())
}

/// A typed value of `c`'s type.
fn value_of(c: &DynColumn, text: &str) -> Result<DynValue, String> {
    let text = match (c.ty, &*text.to_lowercase()) {
        (DynType::Bool, "yes" | "true" | "1") => "true",
        (DynType::Bool, "no" | "false" | "0") => "false",
        (DynType::Bool, _) => return Err("write yes or no.".to_owned()),
        _ => text,
    };
    c.value_from_text(text)
        .map_err(|_| format!("`{text}` does not fit the type of the column."))
}

/// What the buttons of the form ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Asked {
    Save,
    /// Show the form again with other lines.
    Lines,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct Form {
    /// The name for people.
    pub(super) label: String,
    /// The name in the database, without the prefix; made from the label when empty.
    pub(super) name: String,
    pub(super) lines: Vec<Line>,
}

impl Form {
    pub(super) fn blank() -> Self {
        Self {
            label: String::new(),
            name: String::new(),
            lines: vec![Line::default(); START],
        }
    }

    /// The posted form, and which button sent it.
    pub(super) fn read(pairs: &[(String, String)]) -> (Self, Asked) {
        let mut form = Self {
            lines: Vec::new(),
            ..Self::blank()
        };
        let mut asked = Asked::Save;
        let mut remove = None;
        for (key, value) in pairs {
            let text = value.trim().to_owned();
            match &**key {
                "label" => form.label = text,
                "name" => form.name = text,
                "_add_line" => asked = Asked::Lines,
                "_remove" => {
                    asked = Asked::Lines;
                    remove = text.parse::<usize>().ok();
                }
                _ => form.set(key, text),
            }
        }
        if let Some(n) = remove.filter(|n| *n < form.lines.len()) {
            form.lines.remove(n);
        } else if asked == Asked::Lines && form.lines.len() < MAX_COLUMNS - 1 {
            form.lines.push(Line::default());
        }
        if form.lines.is_empty() {
            form.lines.push(Line::default());
        }
        (form, asked)
    }

    /// `c3_kind`: the kind of line 3. Anything else is not ours.
    fn set(&mut self, key: &str, text: String) {
        let part = key.strip_prefix('c').and_then(|k| k.split_once('_'));
        let Some((Ok(n), field)) = part.map(|(n, f)| (n.parse::<usize>(), f)) else {
            return;
        };
        // One line is the key's.
        if n >= MAX_COLUMNS - 1 {
            return;
        }
        if self.lines.len() <= n {
            self.lines.resize_with(n + 1, Line::default);
        }
        self.lines[n].set(field, text);
    }

    /// The table this form describes.
    ///
    /// # Errors
    /// What to change, in plain words.
    pub(super) fn spec(
        &self,
        prefix: &str,
        targets: &[DynModelSpec],
    ) -> Result<DynModelSpec, String> {
        table_label(&self.label)?;
        let from = if self.name.is_empty() {
            &self.label
        } else {
            &self.name
        };
        let table = table_name(prefix, from)?;
        let mut columns = vec![DynColumn::id(DynIdent::column("id").expect("a plain name"))];
        for (n, line) in self.lines.iter().enumerate() {
            if line.is_blank() {
                continue;
            }
            let at = match &*line.name {
                "" => format!("Column {}", n + 1),
                name => format!("Column {} \"{name}\"", n + 1),
            };
            let c = line.column(targets).map_err(|why| format!("{at}: {why}"))?;
            if columns.iter().any(|o| o.name == c.name) {
                return Err(format!("{at}: another column has this name already."));
            }
            columns.push(c);
        }
        if columns.len() == 1 {
            return Err(
                "The table has no columns. Fill in at least one line under \"Columns\", such as a \
                 text called Name."
                    .to_owned(),
            );
        }
        Ok(DynModelSpec::new(table, columns))
    }
}

/// `First name` as `first_name`; `None` for letters outside a to z, which no
/// two people would write the same way.
fn plain_name(text: &str) -> Option<String> {
    let mut out = String::new();
    for c in text.trim().chars() {
        match c {
            'a'..='z' | '0'..='9' => out.push(c),
            'A'..='Z' => out.push(c.to_ascii_lowercase()),
            _ if c.is_alphanumeric() => return None,
            _ if out.is_empty() || out.ends_with('_') => {}
            _ => out.push('_'),
        }
    }
    let out = out.trim_end_matches('_');
    (!out.is_empty()).then(|| out.to_owned())
}

/// Whether another table of the database has this name for a part.
pub(super) type Taken<'a> = &'a dyn Fn(&str) -> bool;

/// The form of a new index: up to [`IndexForm::COLUMNS`] columns, in order.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct IndexForm {
    pub(super) columns: Vec<String>,
    pub(super) unique: bool,
}

impl IndexForm {
    pub(super) const COLUMNS: usize = 4;

    pub(super) fn read(pairs: &[(String, String)]) -> Self {
        let mut form = Self::default();
        for (key, value) in pairs {
            match &**key {
                "column" if form.columns.len() < Self::COLUMNS => form.columns.push(value.clone()),
                "unique" => form.unique = true,
                _ => {}
            }
        }
        form
    }

    pub(super) fn index(&self, spec: &DynModelSpec, taken: Taken<'_>) -> Result<DynIndex, String> {
        let mut names = Vec::new();
        for c in self.columns.iter().filter(|c| !c.is_empty()) {
            let c = shown(spec, c)?;
            if names.contains(&c.name) {
                return Err(format!("You chose {} twice.", c.name));
            }
            names.push(c.name.clone());
        }
        if names.is_empty() {
            return Err("Choose at least one column.".to_owned());
        }
        let index = DynIndex::on(spec, names, taken);
        Ok(if self.unique { index.unique() } else { index })
    }
}

/// The column of `spec` a form names; a secret one is not there.
fn shown<'s>(spec: &'s DynModelSpec, name: &str) -> Result<&'s DynColumn, String> {
    let found = spec.column(name).filter(|c| !c.is_hidden());
    found.ok_or_else(|| "Choose a column.".to_owned())
}

/// How a rule compares: the posted word and what the list shows.
pub(super) const TESTS: [(&str, &str); 9] = [
    ("gte", "is at least"),
    ("gt", "is more than"),
    ("lte", "is at most"),
    ("lt", "is less than"),
    ("eq", "is"),
    ("ne", "is not"),
    ("one_of", "is one of (split by commas)"),
    ("filled", "is not empty"),
    ("empty", "is empty"),
];

/// One comparison of a rule.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct Test {
    pub(super) column: String,
    pub(super) op: String,
    pub(super) value: String,
    /// Another column to compare with, instead of a value.
    pub(super) other: String,
}

impl Test {
    fn is_blank(&self) -> bool {
        [&self.column, &self.value, &self.other]
            .iter()
            .all(|t| t.is_empty())
    }

    fn condition(&self, spec: &DynModelSpec) -> Result<DynCondition, String> {
        let c = shown(spec, &self.column)?;
        let left = || DynExpr::column(c.name.clone());
        if matches!(&*self.op, "filled" | "empty") {
            if !self.value.is_empty() || !self.other.is_empty() {
                return Err("\"Is empty\" compares with nothing. Leave the value empty.".to_owned());
            }
            let empty = left().is_null();
            return Ok(if self.op == "empty" {
                empty
            } else {
                empty.negate()
            });
        }
        let typed = |text: &str| {
            let v = value_of(c, text.trim());
            let v = v.map_err(|why| format!("The value of {}: {why}", c.name))?;
            Ok::<_, String>(DynExpr::Value(v))
        };
        if self.op == "one_of" {
            let texts = self.value.split(',').filter(|t| !t.trim().is_empty());
            let each = texts.map(|t| Ok(left().compare(DynOp::Eq, typed(t)?)));
            let each = each.collect::<Result<Vec<_>, String>>()?;
            if each.is_empty() || !self.other.is_empty() {
                return Err("Write the values, split by commas.".to_owned());
            }
            return Ok(DynCondition::Or(each));
        }
        let op = match &*self.op {
            "eq" => DynOp::Eq,
            "ne" => DynOp::Ne,
            "lt" => DynOp::Lt,
            "lte" => DynOp::Lte,
            "gt" => DynOp::Gt,
            "gte" => DynOp::Gte,
            _ => return Err("Choose how to compare.".to_owned()),
        };
        let right = match (&*self.value, &*self.other) {
            ("", "") => return Err("Write a value, or choose another column.".to_owned()),
            (text, "") => typed(text)?,
            ("", other) => {
                let other = shown(spec, other)?;
                if other.ty != c.ty {
                    return Err(format!(
                        "{} and {} have different types.",
                        c.name, other.name
                    ));
                }
                DynExpr::column(other.name.clone())
            }
            _ => return Err("Write a value or choose a column, not both.".to_owned()),
        };
        Ok(left().compare(op, right))
    }
}

/// The form of a new rule: one comparison, or two joined.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct RuleForm {
    pub(super) name: String,
    /// `or`; anything else is "and".
    pub(super) join: String,
    pub(super) tests: [Test; 2],
}

impl RuleForm {
    pub(super) fn read(pairs: &[(String, String)]) -> Self {
        let mut form = Self::default();
        for (key, value) in pairs {
            let text = value.trim().to_owned();
            let (at, field) = match (&**key, key.split_once('_')) {
                ("name", _) => {
                    form.name = text;
                    continue;
                }
                ("join", _) => {
                    form.join = text;
                    continue;
                }
                (_, Some(("a", f))) => (0, f),
                (_, Some(("b", f))) => (1, f),
                _ => continue,
            };
            let test = &mut form.tests[at];
            match field {
                "column" => test.column = text,
                "op" => test.op = text,
                "value" => test.value = text,
                "other" => test.other = text,
                _ => {}
            }
        }
        form
    }

    /// Nothing is chosen in the lists.
    pub(super) fn is_blank(&self) -> bool {
        self.tests.iter().all(Test::is_blank)
    }

    /// What the lists say.
    pub(super) fn condition(&self, spec: &DynModelSpec) -> Result<DynCondition, String> {
        let first = self.tests[0].condition(spec)?;
        if self.tests[1].is_blank() {
            return Ok(first);
        }
        let both = vec![first, self.tests[1].condition(spec)?];
        Ok(match &*self.join {
            "or" => DynCondition::Or(both),
            _ => DynCondition::And(both),
        })
    }

    pub(super) fn check(
        &self,
        spec: &DynModelSpec,
        condition: DynCondition,
        taken: Taken<'_>,
    ) -> Result<DynCheck, String> {
        let words = plain_name(&self.name).ok_or(
            "Give the rule a name with the letters a to z, digits and spaces, such as \"Price is \
             not negative\".",
        )?;
        Ok(DynCheck::named(spec, &words, condition, taken))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> (Form, Asked) {
        let own = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
        Form::read(&pairs.iter().map(own).collect::<Vec<_>>())
    }

    /// What the browser posts for the form of `c` when nobody touches it.
    fn untouched(c: &DynColumn) -> Line {
        let old = Line::of(c);
        let mut pairs = vec![
            ("kind", old.kind),
            ("size", old.size),
            ("default", old.default),
            ("on_delete", old.on_delete),
            ("choices", old.choices.replace('\n', "\r\n")),
        ];
        pairs.extend(old.required.then(|| ("required", "on".to_owned())));
        pairs.extend(old.unique.then(|| ("unique", "on".to_owned())));
        let own: Vec<_> = pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        Line::read(&own)
    }

    #[test]
    fn a_form_nobody_touched_changes_nothing() {
        let column = |ty| DynColumn::new(DynIdent::column("a").unwrap(), ty);
        let text = || column(DynType::String).max_length(40);
        let to = DynIdent::new("ud_customers").unwrap();
        for c in [
            text().choices(vec!["Paid, in part".to_owned(), "Paid".to_owned()]),
            text().choices(vec!["two\nlines".to_owned()]).unique(),
            text().default(" two spaces "),
            column(DynType::String).nullable(),
            column(DynType::Decimal),
            column(DynType::Decimal).decimal(10, 3).nullable(),
            column(DynType::I32).default(7_i64),
            column(DynType::DateTime).default_now(),
            column(DynType::I64).references(to, DynOnDelete::Cascade),
        ] {
            assert_eq!(untouched(&c).change(&c).unwrap(), c, "{c:?}");
        }
    }

    #[test]
    fn a_line_has_one_choice_on_each_line() {
        let line = |ty: &str| {
            let typed = "Paid, in part\r\n\r\n Paid \r\n";
            [
                ("label", "Orders"),
                ("c0_name", "Status"),
                ("c0_kind", ty),
                ("c0_choices", typed),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
        };
        let spec = |ty| Form::read(&line(ty)).0.spec("ud_", &[]);
        assert_eq!(
            spec("text").unwrap().columns[1].choices,
            ["Paid, in part", "Paid"]
        );
        assert!(spec("number")
            .unwrap_err()
            .contains("only a text has choices"));
        // A list alone is no empty line.
        let (f, _) = form(&[
            ("label", "Orders"),
            ("c0_kind", "text"),
            ("c0_choices", "a"),
        ]);
        assert!(f.spec("ud_", &[]).unwrap_err().contains("it has no name"));
    }

    /// The user's own case: a name and no column was saved, and no table was there.
    #[test]
    fn a_table_without_columns_is_refused() {
        for extra in [&[][..], &[("c0_name", " "), ("c0_kind", "text")][..]] {
            let pairs = [&[("label", "table1")][..], extra].concat();
            let why = form(&pairs).0.spec("ud_", &[]).unwrap_err();
            assert!(why.contains("no columns"), "{why}");
        }
    }

    #[test]
    fn a_line_becomes_a_column() {
        let (f, asked) = form(&[
            ("label", "Spare parts"),
            ("c0_name", "First name"),
            ("c0_kind", "text"),
            ("c0_required", "on"),
            ("c0_unique", "on"),
            ("c1_name", "Price"),
            ("c1_kind", "decimal"),
            ("c1_size", "10,3"),
            ("c1_default", "1.5"),
            ("c3_name", "Paid"),
            ("c3_kind", "yes_no"),
            ("c3_default", "No"),
            ("c4_name", "Seen"),
            ("c4_kind", "datetime"),
            ("c4_default", "now"),
        ]);
        assert_eq!(asked, Asked::Save);
        let spec = f.spec("ud_", &[]).unwrap();
        assert_eq!(spec.table.as_str(), "ud_spare_parts");
        let names: Vec<&str> = spec.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "first_name", "price", "paid", "seen"]);
        assert!(spec.columns[0].primary_key && spec.columns[0].auto);
        let first = &spec.columns[1];
        assert!(first.unique && !first.nullable);
        assert_eq!(first.max_length, Some(TEXT));
        let size = spec.columns[2].decimal.unwrap();
        assert_eq!((size.digits, size.places), (10, 3));
        assert!(spec.columns[2].nullable && spec.columns[2].default.is_some());
        assert_eq!(
            spec.columns[3].default,
            Some(DynDefault::Value(false.into()))
        );
        assert_eq!(spec.columns[4].default, Some(DynDefault::Now));
    }

    #[test]
    fn a_link_takes_the_key_of_its_table() {
        let id = DynColumn::id(DynIdent::column("id").unwrap());
        let to = DynModelSpec::new(DynIdent::new("ud_customers").unwrap(), vec![id]);
        let link = [
            ("label", "Orders"),
            ("c0_name", "Customer"),
            ("c0_kind", "link"),
            ("c0_target", "ud_customers"),
        ];
        let spec = form(&link)
            .0
            .spec("ud_", std::slice::from_ref(&to))
            .unwrap();
        let c = &spec.columns[1];
        assert_eq!(c.ty, DynType::I64);
        assert_eq!(c.references.as_ref().unwrap().table, to.table);
        // A table this user was not offered.
        let why = form(&link).0.spec("ud_", &[]).unwrap_err();
        assert!(why.contains("choose the table"), "{why}");
    }

    #[test]
    fn a_wrong_line_is_named() {
        for (line, word) in [
            (&[("c0_kind", "text"), ("c0_size", "5")][..], "no name"),
            (&[("c0_name", "Größe"), ("c0_kind", "text")], "a to z"),
            (
                &[("c0_name", "2nd"), ("c0_kind", "text")],
                "Start with a letter",
            ),
            (&[("c0_name", "ID"), ("c0_kind", "number")], "by itself"),
            (&[("c0_name", "a")], "choose a type"),
            (
                &[("c0_name", "a"), ("c0_kind", "text"), ("c0_size", "x")],
                "length",
            ),
            (
                &[("c0_name", "a"), ("c0_kind", "decimal"), ("c0_size", "2,9")],
                "12,2",
            ),
            (
                &[("c0_name", "a"), ("c0_kind", "date"), ("c0_size", "9")],
                "Leave it empty",
            ),
            (
                &[("c0_name", "a"), ("c0_kind", "number"), ("c0_default", "x")],
                "does not fit",
            ),
            (
                &[("c0_name", "a"), ("c0_kind", "yes_no"), ("c0_default", "x")],
                "yes or no",
            ),
            (&[("c0_name", "Password"), ("c0_kind", "text")], "secrets"),
            (
                &[
                    ("c0_name", "a b"),
                    ("c0_kind", "date"),
                    ("c1_name", "A_B"),
                    ("c1_kind", "date"),
                ],
                "another column",
            ),
        ] {
            let pairs = [&[("label", "T")][..], line].concat();
            let why = form(&pairs).0.spec("ud_", &[]).unwrap_err();
            assert!(
                why.starts_with("Column ") && why.contains(word),
                "{word}: {why}"
            );
        }
        for label in ["", "Größen"] {
            let pairs = [("label", label), ("c0_name", "a"), ("c0_kind", "date")];
            assert!(form(&pairs).0.spec("ud_", &[]).is_err(), "{label}");
        }
        let named = [
            ("label", "Größen"),
            ("name", "sizes"),
            ("c0_name", "a"),
            ("c0_kind", "date"),
        ];
        assert_eq!(
            form(&named).0.spec("ud_", &[]).unwrap().table.as_str(),
            "ud_sizes"
        );
    }

    /// The line buttons keep what was typed.
    #[test]
    fn lines_come_and_go() {
        let typed = [("c0_name", "a"), ("c1_name", "b")];
        let (f, asked) = form(&[&typed[..], &[("_add_line", "1")]].concat());
        assert_eq!((f.lines.len(), asked), (3, Asked::Lines));
        let (f, _) = form(&[&typed[..], &[("_remove", "0")]].concat());
        assert_eq!(f.lines.len(), 1);
        assert_eq!(f.lines[0].name, "b");
        let (f, _) = form(&[("c99999999_name", "far")]);
        assert_eq!(f.lines.len(), 1);
    }
}
