//! What a statement does, in the words this crate may say: operations from a
//! list and tables the app registered. A value cannot get through.

use std::collections::HashSet;
use std::mem;

use rustango::core::{inventory, ModelEntry};

/// How much of a statement is read.
const READ: usize = 8 * 1024;
/// How long a name may get.
const LONGEST: usize = 255;

/// The tables that may be named.
pub(crate) struct Tables(HashSet<&'static str>);

impl Tables {
    /// Every registered model, and the tables between two of them.
    pub(crate) fn registered() -> Self {
        let schemas = inventory::iter::<ModelEntry>.into_iter().map(|e| e.schema);
        Self(
            schemas
                .flat_map(|s| std::iter::once(s.table).chain(s.m2m.iter().map(|m| m.through)))
                .collect(),
        )
    }

    /// The app is built with tenants: each can have a database of its own.
    pub(crate) fn has_tenants(&self) -> bool {
        self.0.contains("rustango_orgs")
    }

    fn knows(&self, name: &str) -> bool {
        self.0.contains(name) || is_ours(name)
    }
}

/// One of rustango's own tables, model or not: no app table may have such a name.
fn is_ours(name: &str) -> bool {
    name.trim_start_matches('_').starts_with("rustango_")
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Statement {
    /// `SELECT article author`; empty when no word was known.
    pub(crate) summary: String,
    pub(crate) kind: Kind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Kind {
    #[default]
    Work,
    /// `COMMIT`, `SAVEPOINT` and so on.
    Transaction,
    /// `SET`, `PRAGMA`: a connection being made ready.
    SetUp,
}

impl Statement {
    pub(crate) fn read(sql: &str, tables: &Tables) -> Self {
        let mut out = Self::default();
        let mut words = Words::new(sql);
        // The word before, and whether a table's name comes next.
        let (mut before, mut table_next, mut in_from) = (String::new(), false, false);
        let mut first = true;
        while let Some(token) = words.next() {
            let word = match token {
                Token::Word(word) => word,
                Token::Quoted(name) => {
                    if mem::take(&mut table_next) {
                        out.table(words.last_part(name), tables);
                    }
                    before.clear();
                    first = false;
                    continue;
                }
                Token::Other(';') => {
                    first = true;
                    continue;
                }
                Token::Other(c) => {
                    // `FROM a, b`; a bracket opens a query of its own.
                    table_next = c == ',' && in_from;
                    in_from &= c == ',';
                    continue;
                }
            };
            let upper = word.to_ascii_uppercase();
            if mem::take(&mut first) {
                match upper.as_str() {
                    "SET" | "PRAGMA" => out.kind = Kind::SetUp,
                    "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" => {
                        out.kind = Kind::Transaction;
                        out.push(&upper);
                    }
                    "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "REPLACE" | "MERGE" | "CALL"
                    | "LOCK" | "ANALYZE" | "VACUUM" | "EXPLAIN" | "NOTIFY" | "LISTEN" => {
                        out.push(&upper);
                    }
                    _ => {}
                }
            }
            match upper.as_str() {
                "SELECT" | "INSERT" => out.push(&upper),
                // Not `FOR UPDATE`, `DO UPDATE`, `KEY UPDATE`, `ON DELETE`.
                "UPDATE" | "DELETE" if !matches!(&*before, "FOR" | "DO" | "KEY" | "ON") => {
                    out.push(&upper);
                    table_next = upper == "UPDATE";
                }
                "FROM" | "JOIN" | "INTO" | "TABLE" | "TRUNCATE" => {
                    table_next = true;
                    in_from = upper == "FROM";
                }
                "ONLY" | "IF" | "NOT" | "EXISTS" | "LATERAL" | "IGNORE" => {}
                "WHERE" | "ON" | "SET" | "VALUES" | "GROUP" | "ORDER" => {
                    (table_next, in_from) = (false, false);
                }
                _ if mem::take(&mut table_next) => {
                    out.table(words.last_part(word), tables);
                }
                _ => {}
            }
            before = upper;
        }
        out
    }

    fn table(&mut self, name: &str, tables: &Tables) {
        if tables.knows(name) {
            self.push(name);
        }
    }

    fn push(&mut self, word: &str) {
        // Whole words only, and none after the first that does not fit.
        if self.summary.len() + 1 + word.len() > LONGEST {
            return;
        }
        if !self.summary.is_empty() {
            self.summary.push(' ');
        }
        self.summary.push_str(word);
    }
}

enum Token<'a> {
    Word(&'a str),
    /// A name in quotes, without them.
    Quoted(&'a str),
    Other(char),
}

/// The words of a statement, without its texts and comments.
struct Words<'a>(&'a str);

impl<'a> Words<'a> {
    fn new(sql: &'a str) -> Self {
        let mut end = sql.len().min(READ);
        while !sql.is_char_boundary(end) {
            end -= 1;
        }
        Self(&sql[..end])
    }

    /// Up to the next `end`, which is skipped; everything when there is none.
    fn until(&mut self, end: &str) -> &'a str {
        let at = self.0.find(end).unwrap_or(self.0.len());
        let found = &self.0[..at];
        self.0 = self.0.get(at + end.len()..).unwrap_or_default();
        found
    }

    fn word(&mut self) -> &'a str {
        let part = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        let end = self.0.find(|c| !part(c)).unwrap_or(self.0.len());
        let (word, rest) = self.0.split_at(end);
        self.0 = rest;
        word
    }

    /// `"shop"."article"` is `article`.
    fn last_part(&mut self, mut name: &'a str) -> &'a str {
        while let Some(rest) = self.0.strip_prefix('.') {
            self.0 = rest;
            match self.next() {
                Some(Token::Word(part) | Token::Quoted(part)) => name = part,
                _ => break,
            }
        }
        name
    }

    fn next(&mut self) -> Option<Token<'a>> {
        loop {
            self.0 = self.0.trim_start();
            let c = self.0.chars().next()?;
            if c.is_alphanumeric() || c == '_' {
                return Some(Token::Word(self.word()));
            }
            let two = self.0.get(..2);
            self.0 = &self.0[c.len_utf8()..];
            match (c, two) {
                ('\'', _) => {
                    self.until("'");
                }
                ('"', _) => return Some(Token::Quoted(self.until("\""))),
                ('`', _) => return Some(Token::Quoted(self.until("`"))),
                (_, Some("--")) => {
                    self.until("\n");
                }
                (_, Some("/*")) => {
                    self.until("*/");
                }
                ('$', _) => self.dollar(),
                _ => return Some(Token::Other(c)),
            }
        }
    }

    /// `$1`, or a text between `$$` or `$tag$`.
    fn dollar(&mut self) {
        let name = |c: char| c.is_alphanumeric() || c == '_';
        let end = self.0.find(|c| !name(c)).unwrap_or(self.0.len());
        let (tag, rest) = self.0.split_at(end);
        self.0 = rest;
        if let Some(text) = rest.strip_prefix('$') {
            self.0 = text;
            self.until(&format!("${tag}$"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(sql: &str) -> String {
        let tables = Tables(HashSet::from(["article", "author", "tag"]));
        Statement::read(sql, &tables).summary
    }

    #[test]
    fn a_statement_is_named_by_what_it_does() {
        for (sql, name) in [
            (
                r#"SELECT "article"."id" FROM "article" INNER JOIN "author" ON 1=1 WHERE "id" = $1"#,
                "SELECT article author",
            ),
            ("SELECT 1 FROM article, author a", "SELECT article author"),
            ("select * from `shop`.`tag`", "SELECT tag"),
            (
                "INSERT INTO article (a) SELECT b FROM author",
                "INSERT article SELECT author",
            ),
            (
                "INSERT INTO \"tag\" (\"n\") VALUES ($1) ON CONFLICT (\"n\") DO UPDATE SET n = 1",
                "INSERT tag",
            ),
            ("UPDATE article SET a = 1", "UPDATE article"),
            ("DELETE FROM ONLY tag WHERE id = ?", "DELETE tag"),
            ("SELECT id FROM tag FOR UPDATE SKIP LOCKED", "SELECT tag"),
            (
                "WITH t AS (SELECT id FROM tag) DELETE FROM article",
                "SELECT tag DELETE article",
            ),
            ("CREATE TABLE IF NOT EXISTS tag (id INT)", "CREATE tag"),
            ("TRUNCATE tag", "TRUNCATE tag"),
            ("ROLLBACK TO SAVEPOINT rustango_sp_1", "ROLLBACK"),
        ] {
            assert_eq!(read(sql), name, "{sql}");
        }
    }

    /// A table the core makes without a model has its name too.
    #[test]
    fn the_frameworks_own_tables_are_named() {
        for table in ["rustango_jobs", "rustango_events", "__rustango_system_v2"] {
            let name = read(&format!("SELECT 1 FROM {table}"));
            assert_eq!(name, format!("SELECT {table}"));
        }
    }

    #[test]
    fn a_value_is_never_part_of_the_name() {
        for sql in [
            "SELECT * FROM zzleak",
            "SELECT * FROM \"zzleak\".\"zzleak\"",
            "SELECT 'x from article zzleak' FROM zzleak",
            "SELECT $$ from article $$",
            "SELECT $a$ $$ from article $a$",
            "SELECT /* from article */ 1 -- from article",
            "zzleak article",
            "SELECT 'it''s from article'",
            "SELECT 'zzleak",
            "SELECT \"zzleak",
            "SELECT $zz$ leak",
            "SELECT é.zzleak FROM é",
        ] {
            assert!(matches!(read(sql).as_str(), "SELECT" | ""), "{sql}");
        }
    }

    #[test]
    fn a_long_statement_costs_a_little() {
        let joins = "SELECT 1 FROM article JOIN author ON 1=1 ".repeat(20_000);
        let name = read(&joins);
        assert!(name.len() <= LONGEST && name.starts_with("SELECT article author SELECT"));
        // Cut in the middle of a letter.
        read(&"é".repeat(READ));
        read(&format!("x{}", "é".repeat(READ)));
    }

    #[test]
    fn a_connection_being_made_ready_is_no_work() {
        let kind = |sql| Statement::read(sql, &Tables(HashSet::new())).kind;
        assert_eq!(kind("SET time_zone = '+00:00'"), Kind::SetUp);
        assert_eq!(kind("PRAGMA foreign_keys = ON; "), Kind::SetUp);
        assert_eq!(kind("ROLLBACK"), Kind::Transaction);
        assert_eq!(kind("UPDATE a SET b = 1"), Kind::Work);
    }
}
