//! The one "is this default text a plain literal?" check, shared by the
//! dialects and the migration engine.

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

#[cfg(test)]
mod tests {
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
