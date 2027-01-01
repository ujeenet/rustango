//! `make --fill` as a temporary default: a constant that reads the same on
//! every backend, kept on the column until the contract file drops it.

use super::state::{Backend, ColumnDef, PortableDefault};
use crate::core::FieldType;

/// A `--fill` value typed by its column; only these become a default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FillLiteral {
    /// A typed default each backend spells its own way (`true`, `now()`).
    Portable(PortableDefault),
    /// A number or a quoted string, one spelling on every backend.
    Same(String),
}

impl FillLiteral {
    /// Types `fill` by `c`; `Err` says why it cannot be a default on every
    /// one of `backends`.
    pub(crate) fn parse(fill: &str, c: &ColumnDef, backends: &[Backend]) -> Result<Self, String> {
        let lit = Self::typed(fill, c)?;
        if c.ty == "uuid" && backends.contains(&Backend::Sqlite) {
            return Err(format!(
                "SQLite keeps a uuid as its 16 bytes and would not read `{}` back",
                fill.trim()
            ));
        }
        // MySQL adds a column with an expression default by copying the table.
        if backends.contains(&Backend::Mysql) {
            let text = lit.on(c).default_text().unwrap_or_default();
            let my = super::render::dialect(Backend::Mysql);
            if crate::migrate::diff::render_column_default(&text, &c.ty, c.max_length, my)
                .starts_with('(')
            {
                return Err(format!(
                    "MySQL takes `{}` on a `{}` column only as an expression default, which \
                     copies the whole table",
                    fill.trim(),
                    c.ty
                ));
            }
        }
        Ok(lit)
    }

    fn typed(fill: &str, c: &ColumnDef) -> Result<Self, String> {
        let f = fill.trim();
        let ty = crate::migrate::snapshot::field_type_from_name(&c.ty);
        if let Some(p) = PortableDefault::of(f, &c.ty) {
            return Ok(Self::Portable(p));
        }
        match ty {
            Some(FieldType::I16 | FieldType::I32 | FieldType::I64) => {
                let n: i64 = f.parse().map_err(|_| format!("`{f}` is not an integer"))?;
                let fits = match ty {
                    Some(FieldType::I16) => i16::try_from(n).is_ok(),
                    Some(FieldType::I32) => i32::try_from(n).is_ok(),
                    _ => true,
                };
                if !fits {
                    return Err(format!("`{f}` does not fit `{}`", c.ty));
                }
                Ok(Self::Same(n.to_string()))
            }
            Some(FieldType::F32 | FieldType::F64 | FieldType::Decimal) => {
                let digits = f.strip_prefix('-').unwrap_or(f);
                let (int, frac) = digits.split_once('.').unwrap_or((digits, "0"));
                let ok = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
                if ok(int) && ok(frac) {
                    Ok(Self::Same(f.to_owned()))
                } else {
                    Err(format!("`{f}` is not a plain number"))
                }
            }
            Some(
                FieldType::String
                | FieldType::Uuid
                | FieldType::Date
                | FieldType::Time
                | FieldType::Json,
            ) => {
                let text = unquote(f)?;
                let valid = match ty {
                    Some(FieldType::Uuid) => uuid::Uuid::parse_str(&text).is_ok(),
                    Some(FieldType::Date) => {
                        chrono::NaiveDate::parse_from_str(&text, "%Y-%m-%d").is_ok()
                    }
                    Some(FieldType::Time) => {
                        chrono::NaiveTime::parse_from_str(&text, "%H:%M:%S").is_ok()
                    }
                    Some(FieldType::Json) => {
                        serde_json::from_str::<serde_json::Value>(&text).is_ok()
                    }
                    _ => c
                        .max_length
                        .is_none_or(|m| text.chars().count() <= m as usize),
                };
                if !valid {
                    return Err(format!("`{f}` is not a valid `{}` value", c.ty));
                }
                Ok(Self::Same(f.to_owned()))
            }
            _ => Err(format!(
                "a `{}` column takes no literal default on every backend",
                c.ty
            )),
        }
    }

    /// `c` with this literal as its only default: a typed one left on the
    /// column would render instead of a raw fill.
    pub(crate) fn on(&self, c: &ColumnDef) -> ColumnDef {
        let mut with = c.clone();
        match self {
            Self::Portable(p) => {
                with.portable_default = Some(*p);
                with.default = None;
            }
            Self::Same(s) => {
                with.default = Some(s.clone());
                with.portable_default = None;
            }
        }
        with
    }
}

/// The text of a single-quoted SQL string. A backslash is refused: MySQL
/// reads it as an escape, PostgreSQL and SQLite as itself.
fn unquote(f: &str) -> Result<String, String> {
    let inner = f
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .filter(|_| f.len() >= 2)
        .ok_or_else(|| format!("`{f}` is not a single-quoted string"))?;
    if inner.contains('\\') {
        return Err(format!(
            "`{f}` holds a backslash, which MySQL reads as an escape"
        ));
    }
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            if chars.next() != Some('\'') {
                return Err(format!("`{f}` has an unescaped quote"));
            }
        }
        out.push(ch);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(ty: &str, max_length: Option<u32>) -> ColumnDef {
        serde_json::from_value(serde_json::json!({
            "column": "c", "ty": ty, "nullable": false, "max_length": max_length
        }))
        .unwrap()
    }

    #[test]
    fn literals_each_backend_reads_the_same_are_typed() {
        let p = |f: &str, ty: &str| FillLiteral::parse(f, &col(ty, Some(10)), &[Backend::Postgres]);
        assert_eq!(p("0", "i64"), Ok(FillLiteral::Same("0".into())));
        assert_eq!(p("-12", "i16"), Ok(FillLiteral::Same("-12".into())));
        assert_eq!(p("1.50", "decimal"), Ok(FillLiteral::Same("1.50".into())));
        assert_eq!(
            p("TRUE", "bool"),
            Ok(FillLiteral::Portable(PortableDefault::True))
        );
        assert_eq!(
            p("now()", "datetime"),
            Ok(FillLiteral::Portable(PortableDefault::Now))
        );
        assert_eq!(
            p("'it''s'", "string"),
            Ok(FillLiteral::Same("'it''s'".into()))
        );
        assert_eq!(
            p("'2024-02-29'", "date"),
            Ok(FillLiteral::Same("'2024-02-29'".into()))
        );
    }

    #[test]
    fn values_that_are_no_portable_default_are_refused() {
        let p = |f: &str, ty: &str| {
            FillLiteral::parse(f, &col(ty, Some(10)), &[Backend::Postgres]).unwrap_err()
        };
        assert!(
            p("1", "bool").contains("takes no literal"),
            "{}",
            p("1", "bool")
        );
        assert!(p("70000", "i16").contains("does not fit"));
        assert!(p("other_col", "i64").contains("not an integer"));
        assert!(p("lower(name)", "string").contains("single-quoted"));
        assert!(p(r"'a\b'", "string").contains("backslash"));
        assert!(p("'a'b'", "string").contains("unescaped quote"));
        assert!(p("'much too long'", "string").contains("not a valid"));
        assert!(p("'2024-02-30'", "date").contains("not a valid"));
        assert!(p("'2024-01-01 00:00'", "datetime").contains("takes no literal"));
        assert!(p("'x'", "binary").contains("takes no literal"));
    }

    #[test]
    fn mysql_refuses_a_fill_it_could_only_add_by_copying_the_table() {
        let both = [Backend::Postgres, Backend::Mysql];
        let p = |f: &str, ty: &str, len: Option<u32>| FillLiteral::parse(f, &col(ty, len), &both);
        assert!(p("'x'", "string", Some(20)).is_ok());
        assert!(p("0", "i64", None).is_ok());
        assert!(p("false", "bool", None).is_ok());
        for (f, ty) in [("'x'", "string"), ("now()", "datetime"), ("'{}'", "json")] {
            let e = p(f, ty, None).unwrap_err();
            assert!(e.contains("copies the whole table"), "{f}: {e}");
            // PostgreSQL alone adds it as metadata.
            assert!(FillLiteral::parse(f, &col(ty, None), &[Backend::Postgres]).is_ok());
        }
    }

    #[test]
    fn a_uuid_fill_is_refused_where_uuids_are_bytes() {
        let id = "'0190a0a0-0000-7000-8000-000000000001'";
        let p = |b: &[Backend]| FillLiteral::parse(id, &col("uuid", None), b);
        assert!(p(&[Backend::Postgres]).is_ok());
        let e = p(&[Backend::Postgres, Backend::Sqlite]).unwrap_err();
        assert!(e.contains("16 bytes"), "{e}");
    }
}
