//! The one "is this default text a plain literal?" check, shared by the
//! dialects and the migration engine, and the one writer of a value as text.

use super::{Dialect, DialectKind};
use crate::core::SqlValue;

/// Whether SQL text is one plain literal: a number, a `'…'` string, TRUE,
/// FALSE or NULL. A backslash in a string is refused (its meaning differs by dialect).
pub(crate) fn is_plain_literal(sql: &str) -> bool {
    let t = sql.trim();
    let lower = t.to_ascii_lowercase();
    if matches!(lower.as_str(), "true" | "false" | "null") {
        return true;
    }
    if let Some(body) = t.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        return !body.contains('\\') && !body.replace("''", "").contains('\'');
    }
    let n = t.strip_prefix(['-', '+']).unwrap_or(t);
    let (mant, exp) = match n.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e.strip_prefix(['-', '+']).unwrap_or(e))),
        None => (n, None),
    };
    let digits = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit());
    let mant_ok = match mant.split_once('.') {
        Some((a, b)) => {
            (digits(a) || a.is_empty()) && (digits(b) || b.is_empty()) && mant.len() > 1
        }
        None => digits(mant),
    };
    mant_ok && exp.is_none_or(digits)
}

/// `value` as SQL text for DDL, stored and compared as its bind would be.
///
/// # Errors
/// The value has no text that every server mode reads the same.
pub(crate) fn write(d: &dyn Dialect, value: &SqlValue) -> Result<String, &'static str> {
    let kind = d.kind();
    let cast = |text: String, ty: &str| match kind {
        DialectKind::Postgres => format!("{text}::{ty}"),
        _ => text,
    };
    let float = |finite: bool, text: String, ty: &str| match (finite, kind) {
        (false, _) => Err("NaN and infinity cannot be written"),
        (true, DialectKind::Postgres) => Ok(format!("'{text}'::{ty}")),
        (true, _) => Ok(text),
    };
    Ok(match value {
        SqlValue::I16(n) => n.to_string(),
        SqlValue::I32(n) => n.to_string(),
        SqlValue::I64(n) => n.to_string(),
        SqlValue::F32(v) => return float(v.is_finite(), format!("{v:e}"), "real"),
        SqlValue::F64(v) => return float(v.is_finite(), format!("{v:e}"), "double precision"),
        SqlValue::Decimal(v) => v.to_string(),
        SqlValue::Bool(b) => d.bool_literal(*b).to_owned(),
        SqlValue::String(s) if s.contains('\0') => return Err("text with a NUL cannot be written"),
        // Its meaning depends on the session's `NO_BACKSLASH_ESCAPES`.
        SqlValue::String(s) if kind == DialectKind::Mysql && s.contains('\\') => {
            return Err("text with a backslash cannot be written on this server")
        }
        SqlValue::String(s) => quoted(d, s),
        SqlValue::DateTime(t) => match kind {
            DialectKind::Mysql => quoted(d, &t.format("%F %T%.6f").to_string()),
            _ => cast(
                quoted(d, &super::sqlite::encode_datetime(*t)),
                "timestamptz",
            ),
        },
        SqlValue::Date(v) => cast(quoted(d, &v.format("%F").to_string()), "date"),
        SqlValue::Time(v) => cast(quoted(d, &v.format("%T%.f").to_string()), "time"),
        // SQLite keeps a UUID as its 16 bytes.
        SqlValue::Uuid(u) if kind == DialectKind::Sqlite => format!("X'{}'", u.simple()),
        SqlValue::Uuid(u) => cast(quoted(d, &u.hyphenated().to_string()), "uuid"),
        _ => return Err("a value of this type cannot be written"),
    })
}

/// `value` as text for a person to read: [`write`], or a quoted description
/// of what that refuses. Not for a statement that runs.
pub(crate) fn shown(d: &dyn Dialect, value: &SqlValue) -> String {
    match value {
        SqlValue::Null => "NULL".to_owned(),
        SqlValue::Array(items) if d.kind() == DialectKind::Postgres => {
            let items: Vec<String> = items.iter().map(|v| shown(d, v)).collect();
            format!("ARRAY[{}]", items.join(", "))
        }
        _ => write(d, value).unwrap_or_else(|_| quoted(d, &value.to_display_string())),
    }
}

/// `E'…'` on PostgreSQL once a `\` is present, whatever the server's settings.
fn quoted(d: &dyn Dialect, text: &str) -> String {
    if d.kind() == DialectKind::Postgres {
        return super::postgres::escape_string_literal(text);
    }
    d.quote_literal(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::{MySql, Postgres, Sqlite};

    /// Text is quoted for every server mode, or refused.
    #[test]
    fn a_value_is_written_for_its_server() {
        let text = |s: &str| SqlValue::String(s.to_owned());
        assert_eq!(write(&Postgres, &text("o'b\\")).unwrap(), "E'o''b\\\\'");
        assert_eq!(write(&Sqlite, &text("o'b\\")).unwrap(), "'o''b\\'");
        assert!(write(&MySql, &text("o'b\\")).is_err());
        assert_eq!(write(&MySql, &text("o'b")).unwrap(), "'o''b'");
        for d in [&Postgres as &dyn Dialect, &MySql, &Sqlite] {
            assert!(write(d, &text("a\0b")).is_err());
            assert!(write(d, &SqlValue::F64(f64::NAN)).is_err());
            assert!(write(d, &SqlValue::F32(f32::INFINITY)).is_err());
            assert!(write(d, &SqlValue::Binary(vec![1])).is_err());
        }
    }

    use super::is_plain_literal as lit;

    #[test]
    fn literals() {
        for t in [
            "0", "-1", "+2.50", ".5", "1e-3", "'a'", "'it''s'", "''", "NULL", "true", " FALSE ",
        ] {
            assert!(lit(t), "{t}");
        }
    }

    #[test]
    fn not_literals() {
        for t in [
            "CURRENT_TIMESTAMP(6)",
            "NOW(6)",
            "CURRENT_DATE",
            "(1)",
            "('a')",
            "1 + 2",
            "'a' 'b'",
            "'a'||'b'",
            "'it's'",
            "'a\\n'",
            "",
            "-",
            ".",
            "1e",
            "\"x\"",
            "x'1'",
        ] {
            assert!(!lit(t), "{t}");
        }
    }
}
