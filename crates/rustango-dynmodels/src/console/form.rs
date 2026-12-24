//! The form of a new table: what was typed, kept as text so a refused form
//! shows it again, and the spec it describes.

use serde::Serialize;

use crate::{DynColumn, DynDefault, DynIdent, DynModelSpec, DynOnDelete, DynType, MAX_COLUMNS};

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

/// A column's kind in plain words.
pub(super) fn kind_of(c: &DynColumn) -> String {
    if c.references.is_some() {
        return "Link".to_owned();
    }
    match (c.ty, c.max_length, c.decimal) {
        (DynType::String, Some(n), _) => format!("Text, up to {n}"),
        (DynType::String, None, _) => "Long text".to_owned(),
        (DynType::Decimal, _, Some(d)) => {
            format!("Decimal, {} digits, {} after the point", d.digits, d.places)
        }
        (ty, ..) => match ty {
            DynType::I16 | DynType::I32 | DynType::I64 => "Whole number",
            DynType::F32 | DynType::F64 | DynType::Decimal => "Decimal number",
            DynType::Bool => "Yes or no",
            DynType::Date => "Date",
            DynType::DateTime => "Date and time",
            DynType::Time => "Time",
            DynType::Uuid => "UUID",
            DynType::Json => "JSON",
            DynType::Binary => "File data",
            DynType::String => "Text",
        }
        .to_owned(),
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
    pub(super) required: bool,
    pub(super) unique: bool,
}

impl Line {
    fn is_blank(&self) -> bool {
        let texts = [&self.name, &self.size, &self.default, &self.target];
        texts.iter().all(|t| t.is_empty())
    }

    /// The column of this line; `targets` are the tables it may point to.
    fn column(&self, targets: &[DynModelSpec]) -> Result<DynColumn, String> {
        if self.name.is_empty() {
            return Err("it has no name.".to_owned());
        }
        let name = plain_name(&self.name)
            .and_then(|n| DynIdent::column(n).ok())
            .ok_or(
                "use a name with the letters a to z, digits and spaces. Start with a letter, and \
                 keep it under 60 characters.",
            )?;
        if name.as_str() == "id" {
            return Err("the table gets its `id` by itself. Choose another name.".to_owned());
        }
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
        let mut c = DynColumn::new(name, ty);
        match &*self.kind {
            "text" if self.size.is_empty() => c = c.max_length(TEXT),
            "text" => {
                let n = self.size.parse().ok().filter(|n| *n > 0);
                c = c.max_length(n.ok_or("the length is a whole number, such as 200.")?);
            }
            "decimal" => {
                let (digits, places) = self.digits()?;
                c = c.decimal(digits, places);
            }
            _ if self.size.is_empty() => {}
            _ => return Err("only text and decimals have a length. Leave it empty.".to_owned()),
        }
        if c.is_hidden() {
            return Err(
                "a name like this is kept for secrets, and no page would show it. Choose another \
                 name."
                    .to_owned(),
            );
        }
        c.nullable = !self.required;
        c.unique = self.unique;
        c.default = self.default_of(&c)?;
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
        let text = match (c.ty, &*self.default.to_lowercase()) {
            (_, "") => return Ok(None),
            (DynType::DateTime, "now") => return Ok(Some(DynDefault::Now)),
            (DynType::Bool, "yes" | "true" | "1") => "true",
            (DynType::Bool, "no" | "false" | "0") => "false",
            (DynType::Bool, _) => return Err("its default is yes or no.".to_owned()),
            _ => &*self.default,
        };
        let value = c.value_from_text(text);
        let value = value.map_err(|_| format!("the default `{}` does not fit its type.", text))?;
        Ok(Some(DynDefault::Value(value)))
    }

    fn link(&self, name: DynIdent, targets: &[DynModelSpec]) -> Result<DynColumn, String> {
        if !self.size.is_empty() || !self.default.is_empty() {
            return Err("a link has no length and no default. Leave both empty.".to_owned());
        }
        let to = targets.iter().find(|t| t.table.as_str() == self.target);
        let to = to.ok_or("choose the table it links to.")?;
        let key = to.key().ok_or("the table it links to has no key.")?;
        let mut c =
            DynColumn::new(name, key.ty).references(to.table.clone(), DynOnDelete::Restrict);
        c.max_length = key.max_length;
        c.nullable = !self.required;
        c.unique = self.unique;
        Ok(c)
    }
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
        let line = &mut self.lines[n];
        match field {
            "name" => line.name = text,
            "kind" => line.kind = text,
            "size" => line.size = text,
            "default" => line.default = text,
            "target" => line.target = text,
            "required" => line.required = true,
            "unique" => line.unique = true,
            _ => {}
        }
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
        if self.label.is_empty() {
            return Err("Give the table a name.".to_owned());
        }
        if self.label.chars().count() > 200 {
            return Err("The table's name has more than 200 characters.".to_owned());
        }
        let from = if self.name.is_empty() {
            &self.label
        } else {
            &self.name
        };
        let table = plain_name(from)
            .and_then(|n| DynIdent::new(format!("{prefix}{}", n.trim_start_matches(prefix))).ok())
            .ok_or(
                "Write a \"Name in the database\" with the letters a to z, digits and underscores, \
                 and keep it short.",
            )?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> (Form, Asked) {
        let own = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
        Form::read(&pairs.iter().map(own).collect::<Vec<_>>())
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
