//! Per-op rendering: `(state before, state after, op, backend) -> units`.
//!
//! Pure: no pool, so nothing here reads the live catalog. Each op renders
//! only its own statements, in place; defaults go out exactly as written;
//! no `IF [NOT] EXISTS` except `create_extension`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::format::{File, Kind, Op, OpTx, Probe as FileProbe, ProbeKind};
use super::replay::{apply, Ctx};
use super::state::{
    Backend, CheckDef, ColumnDef, FkDef, IndexDef, OnDelete, State, TableState, Target,
};
use super::{Code, LoadError, MAX_IDENT};
use crate::migrate::diff::{self, DefaultText, SchemaChange};
use crate::migrate::rebuild::{TableRebuild, REBUILD_PREFIX};
use crate::migrate::snapshot::{FieldSnapshot, IndexSnapshot, SchemaSnapshot, TableSnapshot};
use crate::sql::{Dialect, TableTarget};

/// How a unit runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnitKind {
    /// One transaction, with the ledger update.
    Tx,
    /// Each statement commits on its own (MySQL DDL, PG `CONCURRENTLY`).
    Autocommit,
    /// SQLite rebuild: FK enforcement off outside, `foreign_key_check` before commit.
    Rebuild,
    /// A data step: one transaction on the runner's own connection, with
    /// the ledger update, rolled back when poisoned (5.4).
    Data,
}

/// A table where a unit puts it, frozen with the plan: `schema` is the
/// physical one, `None` the connection's own, so a resume probes where the
/// unit wrote even after the names changed.
/// Stored format: additive (`schema` absent when `None`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct TableRef {
    pub(crate) table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) schema: Option<String>,
}

impl TableRef {
    /// `table` in the connection's own database (Postgres: schema).
    pub(crate) fn own(table: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            schema: None,
        }
    }

    /// `name` (an index, a sequence) in this table's schema.
    pub(crate) fn sibling(&self, name: &str) -> Self {
        Self {
            table: name.to_owned(),
            schema: self.schema.clone(),
        }
    }

    pub(crate) fn target(&self) -> TableTarget<'_> {
        TableTarget::in_schema(self.schema.as_deref(), &self.table)
    }

    pub(crate) fn quoted(&self, d: &dyn Dialect) -> String {
        self.target().quoted(d)
    }
}

impl std::fmt::Display for TableRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.schema {
            Some(s) => write!(f, "{s}.{}", self.table),
            None => f.write_str(&self.table),
        }
    }
}

pub(crate) use crate::migrate::places::Place;

impl Place<'_> {
    /// Where `table` lives as `st` holds it (a table or an extern); a
    /// table `st` lacks is in the own database.
    ///
    /// # Errors
    /// As [`Place::schema`].
    pub(crate) fn of(
        &self,
        st: &State,
        table: &str,
    ) -> Result<TableRef, crate::sql::SchemaAliasError> {
        let logical = match st.tables.get(table) {
            Some(t) => t.schema.as_deref(),
            None => st.externs.get(table).and_then(|e| e.schema.as_deref()),
        };
        Ok(TableRef {
            table: table.to_owned(),
            schema: self.schema(logical)?,
        })
    }
}

/// What a probe checks after an autocommit unit: the state just after it.
/// Every table it names is a [`TableRef`]: where the unit wrote.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "expect", rename_all = "snake_case")]
pub(crate) enum Expect {
    Table {
        table: Box<TableState>,
        /// The physical schema the table is in; `None` is the own one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schema: Option<String>,
        /// The physical schema of each FK parent outside the own one.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        parents: BTreeMap<String, String>,
    },
    NoTable {
        #[serde(flatten)]
        table: TableRef,
    },
    /// `column` as it is after the unit; `before` as it was, when it existed.
    Column {
        #[serde(flatten)]
        table: TableRef,
        column: ColumnDef,
        before: Option<ColumnDef>,
    },
    NoColumn {
        #[serde(flatten)]
        table: TableRef,
        column: String,
    },
    Index {
        #[serde(flatten)]
        table: TableRef,
        index: IndexDef,
    },
    NoIndex {
        #[serde(flatten)]
        table: TableRef,
        name: String,
    },
    Check {
        #[serde(flatten)]
        table: TableRef,
        check: CheckDef,
    },
    NoCheck {
        #[serde(flatten)]
        table: TableRef,
        name: String,
    },
    Fk {
        #[serde(flatten)]
        table: TableRef,
        fk: FkDef,
        /// The parent's physical schema; `None` is the own one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
    },
    NoFk {
        #[serde(flatten)]
        table: TableRef,
        name: String,
    },
    /// The file's own probe SQL: a row back means done.
    Sql { sql: String },
    /// The statement is safe to run again.
    Idempotent,
    /// A table outside state exists (an archive, 7.5).
    TableExists {
        #[serde(flatten)]
        table: TableRef,
    },
    /// A check or FK added `NOT VALID` earlier, now validated (PG).
    Validated {
        #[serde(flatten)]
        table: TableRef,
        name: String,
    },
}

/// One unit: its op index, how it runs, its SQL and, for autocommit units,
/// the probe of the state after it.
/// Stored format: additive (ledger `unit_plan`); a new variant fails an older
/// reader's resume or rollback of that row, never its boot or status.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Unit {
    /// The first op it runs; [`Unit::span`] for all of them.
    pub(crate) op: usize,
    /// The last op merged into it. `None` in plans stored before 0.99 and
    /// in install plans, whose ops are not the file's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last: Option<usize>,
    pub(crate) kind: UnitKind,
    pub(crate) sql: Vec<String>,
    pub(crate) probe: Option<Vec<Expect>>,
    /// A data unit's `{{?}}` values, in text order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) binds: Vec<super::format::Bind>,
    /// A `data_rust` unit's step and what it may touch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) step: Option<StepRef>,
    /// A batched data unit: it runs once per batch, each batch its own tx.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) batch: Option<BatchPlan>,
    /// A rebuild unit's table: its FKs and referrers are checked for orphans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rebuilds: Option<String>,
}

impl Unit {
    /// The lowest and highest op it covers; `None` when its plan does not
    /// say. Only a [`UnitKind::Tx`] unit is ever merged.
    pub(crate) fn span(&self) -> Option<(usize, usize)> {
        match self.last {
            Some(last) => Some((self.op.min(last), self.op.max(last))),
            None if self.kind == UnitKind::Tx => None,
            None => Some((self.op, self.op)),
        }
    }

    /// It indexes an archive, which may have the index already; MySQL's
    /// `ADD INDEX` has no `IF NOT EXISTS`.
    pub(crate) fn indexes_an_archive(&self) -> bool {
        matches!(self.probe.as_deref(), Some([Expect::Index { table, .. }])
            if table.table.starts_with(super::format::ARCHIVE_PREFIX))
    }

    /// Name its ops through `to`: a reverse unit names the ops it undoes.
    pub(crate) fn renumber(&mut self, to: impl Fn(usize) -> usize) {
        self.op = to(self.op);
        self.last = self.last.map(to);
    }
}

/// `stored` with the spans of `rendered`, when both are one plan.
pub(crate) fn with_spans(stored: &[Unit], rendered: &[Unit]) -> Option<Vec<Unit>> {
    let same = |(s, r): (&Unit, &Unit)| s.op == r.op && s.kind == r.kind && s.sql == r.sql;
    (stored.len() == rendered.len() && stored.iter().zip(rendered).all(same)).then(|| {
        stored
            .iter()
            .zip(rendered)
            .map(|(s, r)| Unit {
                last: r.last,
                ..s.clone()
            })
            .collect()
    })
}

/// How a batched unit walks its table, frozen with the plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BatchPlan {
    #[serde(flatten)]
    pub(crate) table: TableRef,
    pub(crate) key: String,
    /// The key column's type: the cursor is stored and decoded as it.
    pub(crate) key_ty: String,
    pub(crate) size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sleep_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_batches_per_run: Option<u64>,
    /// A reverse unit: walks down the progress of forward op `n` from its
    /// cursor (`effect_hi`), each batch shrinking it (7.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) down_of: Option<usize>,
}

impl BatchPlan {
    fn of(spec: &super::format::BatchSpec, state: &State, table: TableRef) -> Option<Self> {
        let t = state.tables.get(spec.table.as_str())?;
        let c = t.column(&spec.key.0)?;
        Some(Self {
            table,
            key: spec.key.0.clone(),
            key_ty: c.ty.clone(),
            size: spec.size,
            sleep_ms: spec.sleep_ms,
            max_batches_per_run: spec.max_batches_per_run,
            down_of: None,
        })
    }
}

/// The step a `data_rust` unit runs, frozen with the plan: its id, the
/// direction, and the footprint tables as state holds them at the op.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StepRef {
    pub(crate) id: String,
    pub(crate) reverse: bool,
    /// Forward: capture undo rows. Reverse: restore from them (7.4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) undo: bool,
    /// A reverse undo unit: the forward unit whose undo rows it restores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) undo_of: Option<usize>,
    pub(crate) footprint: super::format::Footprint,
    pub(crate) tables: std::collections::BTreeMap<String, TableState>,
}

/// Column types only PostgreSQL has.
fn pg_only(ty: &str) -> bool {
    ["array_", "range_", "hstore", "vector", "geometry"]
        .iter()
        .any(|p| ty.starts_with(p))
}

/// Session and transaction statements: refused in a transactional unit.
/// Any `SET` is (but [`ends_with_unit`]'s): it outlives the unit, or on
/// MySQL (`SET autocommit`) commits it.
const SESSION_STMTS: &[&str] = &[
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "START TRANSACTION",
    "SET",
    "USE ",
];

/// Statements MySQL commits on its own, by their first keywords: refused
/// in a transactional raw_sql unit there.
const MYSQL_DDL: &[&str] = &[
    "CREATE",
    "ALTER",
    "DROP",
    "RENAME",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "LOCK TABLES",
    "UNLOCK TABLES",
    "ANALYZE TABLE",
    "OPTIMIZE TABLE",
    "REPAIR TABLE",
    "FLUSH",
    "INSTALL",
    "UNINSTALL",
    "LOAD INDEX",
    "CACHE INDEX",
    "RESET",
];

/// The one-statement, comment-aware checks of a resolved raw statement on
/// `b`; a transactional unit refuses what would end it or outlive it.
/// `raw_sql`, `data_sql` and a step's `ctx.raw` all pass through here.
pub(super) fn raw_statement_checks(s: &str, b: Backend, autocommit: bool) -> Result<(), String> {
    let (code, stmts) = strip_comments(s, b == Backend::Mysql);
    if stmts > 1 {
        return Err(format!(
            "{stmts} statements in one op: write one op per statement"
        ));
    }
    let head = first_words(&code, 2);
    let starts = |p: &str| head == p || head.starts_with(&format!("{p} "));
    let safe = !autocommit && ends_with_unit(&code, b);
    if starts("PRAGMA") && !safe {
        return Err("`PRAGMA` is not allowed in raw_sql".into());
    }
    if !autocommit && !safe && SESSION_STMTS.iter().any(|p| starts(p.trim_end())) {
        return Err(format!("`{s}` is not allowed in a transactional unit"));
    }
    if !autocommit && !safe && b == Backend::Mysql && MYSQL_DDL.iter().any(|p| starts(p)) {
        return Err(format!(
            "MySQL commits `{s}` on its own: mark the op `tx: \"autocommit\"` with a probe"
        ));
    }
    Ok(())
}

/// A statement whose effect ends with its transactional unit: PG's `SET
/// LOCAL`, `SET CONSTRAINTS` and `SET TRANSACTION`, SQLite's
/// `defer_foreign_keys` pragma (off again at COMMIT), and MySQL user
/// variables and temporary tables, session state that goes with the unit's
/// connection, which a MySQL transactional unit closes. `code` has no comments.
fn ends_with_unit(code: &str, b: Backend) -> bool {
    let head = first_words(code, 2);
    let starts = |p: &str| head == p || head.starts_with(&format!("{p} "));
    match b {
        Backend::Postgres => {
            starts("SET LOCAL") || starts("SET CONSTRAINTS") || starts("SET TRANSACTION")
        }
        Backend::Sqlite => {
            let rest: String = code
                .trim()
                .get(6..)
                .unwrap_or_default()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase();
            starts("PRAGMA")
                && rest
                    .strip_prefix("main.")
                    .unwrap_or(&rest)
                    .starts_with("defer_foreign_keys")
        }
        Backend::Mysql => {
            starts("CREATE TEMPORARY")
                || starts("DROP TEMPORARY")
                || (starts("SET") && user_variables_only(code.trim()[3..].trim()))
        }
    }
}

/// Every assignment of a MySQL `SET` list is to a user variable (`@x`, not
/// a system one, `@@x`). Commas inside parens and strings do not split.
fn user_variables_only(list: &str) -> bool {
    let mut parts = vec![String::new()];
    let (mut depth, mut quote) = (0_i32, None::<char>);
    let mut chars = list.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(_), '\\') => {
                parts.last_mut().expect("one").push(c);
                if let Some(n) = chars.next() {
                    parts.last_mut().expect("one").push(n);
                }
                continue;
            }
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, ',') if depth == 0 => {
                parts.push(String::new());
                continue;
            }
            _ => {}
        }
        parts.last_mut().expect("one").push(c);
    }
    parts.iter().all(|p| {
        let p = p.trim();
        p.starts_with('@') && !p.starts_with("@@")
    })
}

/// The `$tag$` opening a PG dollar-quoted string at `i`, if one does.
fn dollar_tag(b: &[char], i: usize) -> Option<Vec<char>> {
    let end = (i + 1..b.len()).find(|&j| !(b[j].is_alphanumeric() || b[j] == '_'))?;
    (b[end] == '$' && !b.get(i + 1).is_some_and(char::is_ascii_digit)).then(|| b[i..=end].to_vec())
}

/// `sql` without comments, and the number of statements in it (a `;`
/// outside strings and quoted names ends one). `#` starts a comment on
/// MySQL only; elsewhere it is an operator. A `;` inside the `BEGIN ...
/// END` body of a `CREATE TRIGGER` (or a MySQL routine or event) belongs
/// to it, as one inside a PG `$$` body does.
pub(super) fn strip_comments(sql: &str, mysql: bool) -> (String, usize) {
    let (code, stmts) = split_statements(sql, mysql);
    (code, stmts.len())
}

/// `strip_comments`, with each statement's comment-free text, not a count.
fn split_statements(sql: &str, mysql: bool) -> (String, Vec<String>) {
    let b: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut stmts: Vec<String> = Vec::new();
    let mut start = 0;
    let mut tail = false;
    let mut i = 0;
    // The statement's first word, whether it creates a body that holds
    // `;`, and how deep in that body (`BEGIN`/`CASE` open, `END` closes).
    let mut first: Option<String> = None;
    let mut compound = false;
    let mut depth = 0_usize;
    while i < b.len() {
        let c = b[i];
        match c {
            c if c.is_ascii_alphabetic() || c == '_' => {
                let end = (i..b.len())
                    .find(|&j| !(b[j].is_ascii_alphanumeric() || b[j] == '_' || b[j] == '$'))
                    .unwrap_or(b.len());
                let word: String = b[i..end].iter().collect::<String>().to_ascii_uppercase();
                let head = first.get_or_insert_with(|| word.clone()).clone();
                let body_kind = match word.as_str() {
                    "TRIGGER" => true,
                    "PROCEDURE" | "FUNCTION" | "EVENT" => mysql,
                    _ => false,
                };
                if head == "CREATE" && depth == 0 && body_kind {
                    compound = true;
                }
                let mut end = end;
                match word.as_str() {
                    "BEGIN" if compound => depth += 1,
                    "CASE" if depth > 0 => depth += 1,
                    "END" if depth > 0 => {
                        // `END IF` / `END LOOP` close what never opened a
                        // level; `END CASE` closes its `CASE`. One token.
                        let from = (end..b.len())
                            .find(|&j| !b[j].is_whitespace())
                            .unwrap_or(b.len());
                        let to = (from..b.len())
                            .find(|&j| !b[j].is_ascii_alphabetic())
                            .unwrap_or(b.len());
                        let next: String =
                            b[from..to].iter().collect::<String>().to_ascii_uppercase();
                        let unopened = matches!(next.as_str(), "IF" | "LOOP" | "WHILE" | "REPEAT");
                        if unopened || next == "CASE" {
                            end = to;
                        }
                        if !unopened {
                            depth -= 1;
                        }
                    }
                    _ => {}
                }
                out.extend(&b[i..end]);
                i = end;
                tail = true;
                continue;
            }
            ';' if depth > 0 => {
                out.push(c);
                i += 1;
                continue;
            }
            '-' if b.get(i + 1) == Some(&'-') => {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
                out.push(' ');
                continue;
            }
            '#' if mysql => {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
                out.push(' ');
                continue;
            }
            '/' if b.get(i + 1) == Some(&'*') => {
                i += 2;
                while i < b.len() && !(b[i] == '*' && b.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
                out.push(' ');
                continue;
            }
            '$' if !mysql && dollar_tag(&b, i).is_some() => {
                // A PG dollar-quoted string runs to the same tag.
                let tag = dollar_tag(&b, i).expect("checked");
                let end = (i + tag.len()..b.len())
                    .find(|&j| b[j..].starts_with(&tag))
                    .map_or(b.len(), |j| j + tag.len());
                out.extend(&b[i..end]);
                i = end;
                tail = true;
                continue;
            }
            '\'' | '"' | '`' => {
                // A backslash escapes on MySQL, and in PG `E'..'` strings only.
                let escapes = c == '\'' && (mysql || (i > 0 && matches!(b[i - 1], 'E' | 'e')));
                out.push(c);
                i += 1;
                while i < b.len() {
                    out.push(b[i]);
                    if b[i] == '\\' && escapes {
                        if let Some(n) = b.get(i + 1) {
                            out.push(*n);
                        }
                        i += 2;
                        continue;
                    }
                    if b[i] == c {
                        break;
                    }
                    i += 1;
                }
                i += 1;
                tail = true;
                continue;
            }
            ';' => {
                if tail {
                    stmts.push(out[start..].to_owned());
                }
                tail = false;
                first = None;
                compound = false;
                out.push(c);
                start = out.len();
                i += 1;
                continue;
            }
            c if !c.is_whitespace() => tail = true,
            _ => {}
        }
        out.push(c);
        i += 1;
    }
    if tail {
        stmts.push(out[start..].to_owned());
    }
    (out, stmts)
}

/// What a MySQL `CREATE` statement makes, when that is a trigger or a
/// function: those two need `SUPER` while the binary log is on (error 1419).
fn trigger_or_function(sql: &str) -> Option<&'static str> {
    split_statements(sql, true)
        .1
        .iter()
        .find_map(|stmt| statement_trigger_or_function(stmt))
}

fn statement_trigger_or_function(code: &str) -> Option<&'static str> {
    let mut words: Vec<String> = Vec::new();
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        if matches!(c, '\'' | '"' | '`') {
            // A quoted definer or name: its text is no keyword.
            for q in chars.by_ref() {
                if q == c {
                    break;
                }
            }
        } else if c.is_ascii_alphabetic() || c == '_' {
            let mut w = c.to_ascii_uppercase().to_string();
            while let Some(n) = chars.next_if(|n| n.is_ascii_alphanumeric() || *n == '_') {
                w.push(n.to_ascii_uppercase());
            }
            words.push(w);
        }
    }
    let mut words = words.into_iter();
    (words.next()? == "CREATE").then_some(())?;
    // Past `OR REPLACE`, `DEFINER = …`, `SQL SECURITY …`, `AGGREGATE`.
    const KINDS: &[&str] = &[
        "TRIGGER",
        "FUNCTION",
        "PROCEDURE",
        "EVENT",
        "VIEW",
        "TABLE",
        "TEMPORARY",
        "INDEX",
        "UNIQUE",
        "FULLTEXT",
        "SPATIAL",
        "DATABASE",
        "SCHEMA",
        "USER",
        "ROLE",
        "SERVER",
        "TABLESPACE",
        "LOGFILE",
        "RESOURCE",
        "SEQUENCE",
    ];
    match words.find(|w| KINDS.contains(&w.as_str()))?.as_str() {
        "TRIGGER" => Some("trigger"),
        "FUNCTION" => Some("function"),
        _ => None,
    }
}

/// The `raw_sql` ops of `file` that create a MySQL trigger or function, as
/// (op id, what). Only `raw_sql` is read: it is the only op that holds
/// hand-written `CREATE` text.
pub(crate) fn mysql_trigger_or_function_ops(file: &File) -> Vec<(&str, &'static str)> {
    file.operations
        .iter()
        .filter_map(|env| match &env.op {
            Op::RawSql { id, up, .. } => {
                let kind = trigger_or_function(&up.get(Backend::Mysql)?.0)?;
                Some((id.as_str(), kind))
            }
            _ => None,
        })
        .collect()
}

/// The first `n` words of `sql`, upper case, one space apart.
fn first_words(sql: &str, n: usize) -> String {
    sql.split_whitespace()
        .take(n)
        .map(str::to_ascii_uppercase)
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn dialect(b: Backend) -> &'static dyn Dialect {
    match b {
        Backend::Postgres => &crate::sql::Postgres,
        Backend::Mysql => &crate::sql::MySql,
        Backend::Sqlite => &crate::sql::Sqlite,
    }
}

/// Render a whole file from `state`: one op at a time, each against the
/// state just before it. Returns the units and the state after.
///
/// # Errors
/// The first op that does not replay or render, or an autocommit unit
/// with no probe ([`Code::Probe`]).
pub(crate) fn render_file(
    state: &State,
    file: &File,
    at: &str,
    ctx: &Ctx<'_>,
    b: Backend,
    place: Place<'_>,
) -> Result<(Vec<Unit>, State), LoadError> {
    refuse_placed(file, at, b)?;
    if file.kind == Kind::Checkpoint {
        let mut after = state.clone();
        super::replay::apply_file(&mut after, file, at, ctx)?;
        return Ok((Vec::new(), after));
    }
    let mut st = state.clone();
    let mut created: BTreeSet<String> = BTreeSet::new();
    let mut units = Vec::new();
    for (i, env) in file.operations.iter().enumerate() {
        let op_at = format!("{at}#/operations/{i}");
        let mut after = st.clone();
        let here: Vec<&str> = created.iter().map(String::as_str).collect();
        apply(&mut after, &env.op, &op_at, ctx, &here)?;
        let r = Render {
            before: &st,
            after: &after,
            d: dialect(b),
            b,
            created: &created,
            at: &op_at,
            registry: ctx.target == Target::Registry,
            owner: Some((&file.app, &file.id)),
            place,
        };
        for mut u in r.op(&env.op, env.tx)? {
            if u.kind == UnitKind::Autocommit && u.probe.is_none() {
                return Err(LoadError::new(
                    Code::Probe,
                    &op_at,
                    format!(
                        "a unit of this op commits on its own on {} and has no probe for the \
                         state after it; give `probe` (or `\"idempotent\": true`)",
                        b.as_str()
                    ),
                ));
            }
            u.op = i;
            units.push(u);
        }
        match &env.op {
            Op::CreateTable { table, .. } | Op::CreateAdopted { table, .. } => {
                created.insert(table.name.clone());
            }
            Op::RenameTable { from, to } if created.remove(from) => {
                created.insert(to.clone());
            }
            _ => {}
        }
        st = after;
    }
    Ok((units, st))
}

/// SQLite has one schema, so a file that places a table is refused on it:
/// when it loads for a SQLite database, not at make (files serve every backend).
///
/// # Errors
/// [`Code::Placement`] on SQLite for such a file.
pub(crate) fn refuse_placed(file: &File, at: &str, b: Backend) -> Result<(), LoadError> {
    if b != Backend::Sqlite || !file.places() {
        return Ok(());
    }
    Err(LoadError::new(
        Code::Placement,
        at,
        "this migration places a table in another schema (`schema` or `move_table`), which \
         SQLite cannot hold: run it on Postgres or MySQL",
    ))
}

/// The units a run executes: [`render_file`], then PG and SQLite merge
/// consecutive transactional schema units (6.1 rule 6).
///
/// # Errors
/// As [`render_file`].
pub(crate) fn render_plan(
    state: &State,
    file: &File,
    at: &str,
    ctx: &Ctx<'_>,
    b: Backend,
    place: Place<'_>,
) -> Result<(Vec<Unit>, State), LoadError> {
    let (units, after) = render_file(state, file, at, ctx, b, place)?;
    let mut units = if b == Backend::Mysql || file.tx == super::format::FileTx::None {
        units
    } else {
        // An op with `tx: "own"` keeps its units to itself.
        let own = |op: usize| file.operations.get(op).and_then(|e| e.tx) == Some(OpTx::Own);
        merge_schema_units(units, own)
    };
    for u in &mut units {
        u.last.get_or_insert(u.op);
    }
    Ok((units, after))
}

/// PG and SQLite: consecutive transactional schema units share one unit
/// (6.1 rule 6), unless `own` says an op runs alone. Data, autocommit and
/// rebuild units stay on their own.
fn merge_schema_units(units: Vec<Unit>, own: impl Fn(usize) -> bool) -> Vec<Unit> {
    let mut out: Vec<Unit> = Vec::with_capacity(units.len());
    for u in units {
        match out.last_mut() {
            Some(prev)
                if prev.kind == UnitKind::Tx
                    && u.kind == UnitKind::Tx
                    && !own(prev.op)
                    && !own(u.op) =>
            {
                prev.sql.extend(u.sql);
                prev.last = Some(u.op);
            }
            _ => out.push(u),
        }
    }
    out
}

/// Every file of `project` rendered for `b`, each target in canonical
/// order, registry first: `(file index, units)`.
///
/// # Errors
/// The first file that does not replay or render.
pub(crate) fn render_project(
    project: &super::load::Project,
    b: Backend,
    place: Place<'_>,
) -> Result<Vec<(usize, Vec<Unit>)>, LoadError> {
    let mut out = Vec::new();
    let mut registry: Option<State> = None;
    for (&target, idx) in &project.order {
        // Each configured database has a state of its own.
        let mut by_db: BTreeMap<Option<&str>, State> = BTreeMap::new();
        for &i in idx {
            let f = &project.files[i];
            let ctx = Ctx {
                target,
                registry: registry.as_ref(),
            };
            let state = by_db.entry(f.file.database.as_deref()).or_default();
            let (units, after) = render_plan(state, &f.file, &f.at, &ctx, b, place)?;
            out.push((i, units));
            *state = after;
        }
        if target == super::state::Target::Registry {
            registry = by_db.pop_last().map(|(_, s)| s);
        }
    }
    Ok(out)
}

struct Render<'a> {
    before: &'a State,
    after: &'a State,
    d: &'static dyn Dialect,
    b: Backend,
    /// Tables this file created before the op: no online recipe for them.
    created: &'a BTreeSet<String>,
    at: &'a str,
    /// A registry file: extensions go to [`EXTENSIONS_SCHEMA`] (8.2).
    registry: bool,
    /// The migration the op is in; `None` when rendering no file's ops.
    owner: Option<super::format::Owner<'a>>,
    /// Where placed tables go.
    place: Place<'a>,
}

/// Where extensions live under tenancy (8.2).
pub(crate) const EXTENSIONS_SCHEMA: &str = "extensions";

/// Schemas the engine owns in the registry database, which no tenant may use.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
pub(crate) const ENGINE_SCHEMAS: &[&str] = &[EXTENSIONS_SCHEMA];

fn q(d: &dyn Dialect, s: &str) -> String {
    d.quote_ident(s)
}

fn list(d: &dyn Dialect, cols: &[String]) -> String {
    cols.iter().map(|c| q(d, c)).collect::<Vec<_>>().join(", ")
}

fn tx(sql: Vec<String>) -> Vec<Unit> {
    if sql.is_empty() {
        return Vec::new();
    }
    vec![Unit {
        op: 0,
        last: None,
        kind: UnitKind::Tx,
        sql,
        probe: None,
        binds: Vec::new(),
        step: None,
        batch: None,
        rebuilds: None,
    }]
}

fn auto(sql: String, probe: Vec<Expect>) -> Unit {
    Unit {
        op: 0,
        last: None,
        kind: UnitKind::Autocommit,
        sql: vec![sql],
        probe: Some(probe),
        binds: Vec::new(),
        step: None,
        batch: None,
        rebuilds: None,
    }
}

pub(crate) fn snapshot(c: &ColumnDef) -> FieldSnapshot {
    FieldSnapshot {
        name: c.column.clone(),
        column: c.column.clone(),
        ty: c.ty.clone(),
        nullable: c.nullable,
        primary_key: c.primary_key,
        max_length: c.max_length,
        min: None,
        max: None,
        default: c.default_text(),
        auto: c.auto,
        unique: false,
        case_insensitive: c.case_insensitive,
        case_sensitive: false,
        generated_as: c.generated_as.clone(),
        db_comment: c.comment.clone(),
        fk: None,
    }
}

pub(crate) fn table_snapshot(t: &TableState) -> TableSnapshot {
    let mut snap: TableSnapshot = serde_json::from_value(serde_json::json!({
        "name": t.name, "model": "", "fields": [],
    }))
    .expect("a minimal TableSnapshot");
    snap.fields = t.columns.iter().map(snapshot).collect();
    snap.db_table_comment.clone_from(&t.comment);
    snap
}

fn index_snapshot(table: &str, i: &IndexDef) -> IndexSnapshot {
    serde_json::from_value(serde_json::json!({
        "name": i.name, "table": table, "columns": i.columns, "unique": i.unique,
        "method": i.method, "where_clause": i.predicate, "include": i.include,
    }))
    .expect("an IndexSnapshot")
}

/// The in-place default clause when only the default changes; `None`
/// for anything else, or when the dialect cannot take the text in place.
fn default_only(d: &dyn Dialect, b: Backend, from: &ColumnDef, to: &ColumnDef) -> Option<String> {
    let bare = |c: &ColumnDef| ColumnDef {
        default: None,
        portable_default: None,
        ..c.clone()
    };
    if bare(from) != bare(to) || from == to {
        return None;
    }
    d.alter_default_clause(to.rendered_default(b).as_deref(), to.nullable)
}

/// The column as `CREATE TABLE`/`ADD COLUMN` writes it: a raw default as
/// written, a typed one in the dialect's own spelling (design item 21).
fn col_def(d: &dyn Dialect, c: &ColumnDef) -> String {
    let mode = if c.portable_default.is_some() {
        DefaultText::Translate
    } else {
        DefaultText::AsWritten
    };
    diff::column_definition(&snapshot(c), d, mode)
}

fn on_delete(o: OnDelete) -> Option<&'static str> {
    (o != OnDelete::NoAction).then(|| o.sql())
}

/// `CONSTRAINT … FOREIGN KEY … REFERENCES <refs>`; `refs` is the parent
/// as the statement names it.
fn fk_clause(d: &dyn Dialect, fk: &FkDef, refs: &str) -> String {
    let mut s = format!(
        "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {refs} ({})",
        q(d, &fk.name),
        list(d, &fk.columns),
        list(d, &fk.on)
    );
    if let Some(a) = on_delete(fk.on_delete) {
        s.push_str(" ON DELETE ");
        s.push_str(a);
    }
    s
}

/// What backend `b` cannot build of `ix`; such an index needs `skipped_on`.
pub(crate) fn unsupported(ix: &IndexDef, b: Backend) -> Option<&'static str> {
    let btree = matches!(ix.method.as_str(), "" | "btree");
    match b {
        Backend::Postgres => None,
        Backend::Mysql if ix.predicate.is_some() => Some("a partial index"),
        _ if !ix.include.is_empty() => Some("INCLUDE"),
        _ if !btree => Some("a non-btree method"),
        _ => None,
    }
}

fn skipped(ix: &IndexDef, b: Backend) -> bool {
    ix.skipped_on.contains(&b)
}

fn is_serial_pk(d: &dyn Dialect, c: &ColumnDef) -> bool {
    c.auto
        && c.primary_key
        && crate::migrate::snapshot::is_integer_ty(&c.ty)
        && d.serial_type_includes_primary_key()
}

/// `CREATE [UNIQUE] INDEX` on PG/SQLite, on `table` as written (quoted,
/// maybe qualified); the index name stays bare (PG puts it in the table's
/// schema). No `IF NOT EXISTS`: it would keep an invalid or different index
/// of the same name.
fn create_index(d: &dyn Dialect, table: &str, ix: &IndexDef, concurrently: bool) -> String {
    index_sql(d, &q(d, &ix.name), table, ix, concurrently)
}

/// [`create_index`] with the index and table names already written.
fn index_sql(
    d: &dyn Dialect,
    name: &str,
    table: &str,
    ix: &IndexDef,
    concurrently: bool,
) -> String {
    let mut s = format!(
        "CREATE {}INDEX {}{} ON {}{} ({})",
        if ix.unique { "UNIQUE " } else { "" },
        if concurrently { "CONCURRENTLY " } else { "" },
        name,
        table,
        d.index_method_clause(&ix.method),
        list(d, &ix.columns)
    );
    if !ix.include.is_empty() {
        s.push_str(&format!(" INCLUDE ({})", list(d, &ix.include)));
    }
    if let Some(p) = &ix.predicate {
        s.push_str(&format!(" WHERE {p}"));
    }
    s
}

fn mysql_index_clause(d: &dyn Dialect, ix: &IndexDef) -> String {
    format!(
        "{}INDEX {} ({})",
        if ix.unique { "UNIQUE " } else { "" },
        q(d, &ix.name),
        list(d, &ix.columns)
    )
}

/// `CREATE TABLE <name>` from state: columns, PK, checks, named FKs; on
/// MySQL also the indexes, so the op stays one statement.
fn create_table_sql(d: &dyn Dialect, t: &TableState, name: &str, inline: &[&IndexDef]) -> String {
    let named = Named::own(d, t);
    table_sql(d, t, &q(d, name), &named.refs, inline, Lifetime::Permanent)
}

/// How a `CREATE TABLE` names its table and each FK's parent (in the
/// order of `fks`): bare for the engine's own tables, placed in a run.
pub(crate) struct Named {
    pub(crate) at: TableRef,
    pub(crate) refs: Vec<String>,
}

impl Named {
    /// The table and its parents in the connection's own database.
    pub(crate) fn own(d: &dyn Dialect, t: &TableState) -> Self {
        Self {
            at: TableRef::own(&t.name),
            refs: t.fks.iter().map(|f| q(d, &f.to)).collect(),
        }
    }
}

/// Whether a table outlives the connection that creates it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lifetime {
    Permanent,
    /// A connection's temp table: no FKs (none may cross into it) or comments.
    Temporary,
}

fn table_sql(
    d: &dyn Dialect,
    t: &TableState,
    name: &str,
    refs: &[String],
    inline: &[&IndexDef],
    life: Lifetime,
) -> String {
    let temp = life == Lifetime::Temporary;
    let mut parts: Vec<String> = t.columns.iter().map(|c| col_def(d, c)).collect();
    let pk: Vec<String> = t.primary_key().map(str::to_owned).collect();
    if !pk.is_empty() && !t.columns.iter().any(|c| is_serial_pk(d, c)) {
        parts.push(format!("PRIMARY KEY ({})", list(d, &pk)));
    }
    for k in &t.checks {
        parts.push(format!(
            "CONSTRAINT {} CHECK ({})",
            q(d, &k.name),
            k.body.sql(d)
        ));
    }
    for (f, r) in t.fks.iter().zip(refs).filter(|_| !temp) {
        parts.push(fk_clause(d, f, r));
    }
    // MySQL takes every index inline; elsewhere a UNIQUE constraint lives here.
    if d.kind() != crate::sql::DialectKind::Mysql {
        for ix in t.indexes.iter().filter(|i| i.constraint) {
            parts.push(format!(
                "CONSTRAINT {} UNIQUE ({})",
                q(d, &ix.name),
                list(d, &ix.columns)
            ));
        }
    }
    for ix in inline {
        parts.push(mysql_index_clause(d, ix));
    }
    let head = if temp {
        "CREATE TEMPORARY TABLE"
    } else {
        "CREATE TABLE"
    };
    let mut s = format!("{head} {name} ({})", parts.join(", "));
    if temp {
        if d.temp_tables_end_with_transaction() {
            s.push_str(" ON COMMIT DROP");
        }
        return s;
    }
    if let Some(inline) = t
        .comment
        .as_deref()
        .and_then(|c| d.write_inline_table_comment(c))
    {
        s.push_str(&inline);
    }
    s
}

/// The statements that create `ts` as state holds it: on MySQL one, with
/// its indexes inline; elsewhere the table, its comments, then its indexes.
/// A temp table's indexes go beside it, in the connection's temp schema.
pub(crate) fn create_table_statements(
    d: &dyn Dialect,
    b: Backend,
    ts: &TableState,
    life: Lifetime,
) -> Vec<String> {
    create_table_named(d, b, ts, life, &Named::own(d, ts))
}

/// [`create_table_statements`] with the table and its parents as `named`.
fn create_table_named(
    d: &dyn Dialect,
    b: Backend,
    ts: &TableState,
    life: Lifetime,
    named: &Named,
) -> Vec<String> {
    let built: Vec<&IndexDef> = ts.indexes.iter().filter(|i| !skipped(i, b)).collect();
    let name = named.at.quoted(d);
    if b == Backend::Mysql {
        return vec![table_sql(d, ts, &name, &named.refs, &built, life)];
    }
    let mut sql = vec![table_sql(d, ts, &name, &named.refs, &[], life)];
    if life == Lifetime::Permanent {
        if let Some(c) = &ts.comment {
            sql.extend(d.table_comment_statement(named.at.target(), c));
        }
        for c in &ts.columns {
            if let Some(cm) = &c.comment {
                sql.extend(d.column_comment_statement(named.at.target(), &c.column, cm));
            }
        }
    }
    for ix in built.into_iter().filter(|i| !i.constraint) {
        sql.push(match life {
            Lifetime::Permanent => create_index(d, &name, ix, false),
            Lifetime::Temporary => {
                // PG names the table's schema, SQLite the index's (an index
                // takes no schema on PG; a table none on SQLite).
                let temp = d.temp_schema();
                let (name, table) = if b == Backend::Sqlite {
                    (
                        TableTarget::in_schema(temp, &ix.name).quoted(d),
                        q(d, &ts.name),
                    )
                } else {
                    (
                        q(d, &ix.name),
                        TableTarget::in_schema(temp, &ts.name).quoted(d),
                    )
                };
                index_sql(d, &name, &table, ix, false)
            }
        });
    }
    sql
}

/// `CREATE TEMPORARY TABLE` and its indexes for `ts`, on `b`.
///
/// # Errors
/// An index `b` cannot build, as a migration would refuse it.
pub(crate) fn create_temp_table(b: Backend, ts: &TableState) -> Result<Vec<String>, &'static str> {
    if let Some(what) = ts
        .indexes
        .iter()
        .filter(|i| !skipped(i, b))
        .find_map(|i| unsupported(i, b))
    {
        return Err(what);
    }
    Ok(create_table_statements(
        dialect(b),
        b,
        ts,
        Lifetime::Temporary,
    ))
}

/// The units that create `tables` (in that order) exactly as state holds
/// them, for a fresh install of an adopt checkpoint. No replay rules: the
/// checkpoint is the state engine v1 left, which may predate them.
///
/// # Errors
/// What the backend cannot build (an index it does not support).
pub(crate) fn render_install(
    externs: &State,
    tables: &[&TableState],
    at: &str,
    b: Backend,
    place: Place<'_>,
) -> Result<Vec<Unit>, LoadError> {
    let mut before = externs.clone();
    let mut units = Vec::new();
    for (i, t) in tables.iter().enumerate() {
        let mut after = before.clone();
        after
            .tables
            .insert(Arc::from(t.name.as_str()), Arc::new((*t).clone()));
        let created = BTreeSet::new();
        let r = Render {
            before: &before,
            after: &after,
            d: dialect(b),
            b,
            created: &created,
            at,
            registry: false,
            owner: None,
            place,
        };
        let op = Op::CreateTable {
            table: super::format::TableDef {
                name: t.name.clone(),
                scope: t.scope,
                schema: t.schema.clone(),
                fields: Vec::new(),
                comment: t.comment.clone(),
                pg_names: None,
            },
            indexes: t.indexes.clone(),
            checks: Vec::new(),
        };
        for mut u in r.op(&op, None)? {
            u.op = i;
            units.push(u);
        }
        before = after;
    }
    Ok(units)
}

/// The unit renaming one object to its checkpoint name at the switch:
/// autocommit with a probe on PG and MySQL, one transaction on SQLite.
/// `None` where the backend cannot rename it in place (a SQLite constraint).
pub(crate) fn rename_unit(b: Backend, r: &super::probe::Rename) -> Option<Unit> {
    use super::probe::Renamed;
    let d = dialect(b);
    let t = r.table.quoted(d);
    let old = q(d, &r.old);
    let (sql, probe) = match (&r.to, b) {
        (Renamed::Index(ix), Backend::Postgres) => (
            vec![format!(
                "ALTER INDEX {} RENAME TO {}",
                r.table.sibling(&r.old).quoted(d),
                q(d, &ix.name)
            )],
            Expect::Index {
                table: r.table.clone(),
                index: ix.clone(),
            },
        ),
        (Renamed::Index(ix), Backend::Mysql) => (
            vec![format!(
                "ALTER TABLE {t} RENAME INDEX {old} TO {}",
                q(d, &ix.name)
            )],
            Expect::Index {
                table: r.table.clone(),
                index: ix.clone(),
            },
        ),
        (Renamed::Index(ix), Backend::Sqlite) => {
            return Some(Unit {
                op: 0,
                last: None,
                kind: UnitKind::Tx,
                sql: vec![format!("DROP INDEX {old}"), create_index(d, &t, ix, false)],
                probe: None,
                binds: Vec::new(),
                step: None,
                batch: None,
                rebuilds: None,
            })
        }
        (Renamed::Check(k), Backend::Postgres) => (
            vec![format!(
                "ALTER TABLE {t} RENAME CONSTRAINT {old} TO {}",
                q(d, &k.name)
            )],
            Expect::Check {
                table: r.table.clone(),
                check: k.clone(),
            },
        ),
        (Renamed::Check(k), Backend::Mysql) => (
            vec![format!(
                "ALTER TABLE {t} DROP CHECK {old}, ADD CONSTRAINT {} CHECK ({})",
                q(d, &k.name),
                k.body.sql(d)
            )],
            Expect::Check {
                table: r.table.clone(),
                check: k.clone(),
            },
        ),
        (Renamed::Fk(f), Backend::Postgres) => (
            vec![format!(
                "ALTER TABLE {t} RENAME CONSTRAINT {old} TO {}",
                q(d, &f.name)
            )],
            Expect::Fk {
                table: r.table.clone(),
                fk: f.clone(),
                parent: r.parent.clone(),
            },
        ),
        (Renamed::Fk(f), Backend::Mysql) => (
            vec![format!(
                "ALTER TABLE {t} DROP FOREIGN KEY {old}, ADD {}",
                fk_clause(d, f, &r.refs)
            )],
            Expect::Fk {
                table: r.table.clone(),
                fk: f.clone(),
                parent: r.parent.clone(),
            },
        ),
        (Renamed::Check(_) | Renamed::Fk(_), Backend::Sqlite) => return None,
    };
    Some(Unit {
        op: 0,
        last: None,
        kind: UnitKind::Autocommit,
        sql,
        probe: Some(vec![probe]),
        binds: Vec::new(),
        step: None,
        batch: None,
        rebuilds: None,
    })
}

/// `CREATE TABLE` for `t` alone (no MySQL inline indexes): the v2 ledger
/// tables are built with it.
pub(crate) fn create_table_sql_for(d: &dyn Dialect, t: &TableState) -> String {
    create_table_sql(d, t, &t.name, &[])
}

/// The `REFERENCES` target of an FK of `child` to `to`, as `st` places
/// `to`. MySQL reads a bare one in the child's database, so a placed child
/// names a parent in the own database with that database.
///
/// # Errors
/// A name the rule refuses.
pub(crate) fn refs_of(
    d: &dyn Dialect,
    place: Place<'_>,
    st: &State,
    child: &TableRef,
    to: &str,
) -> Result<String, crate::sql::SchemaAliasError> {
    let mut parent = place.of(st, to)?;
    if d.kind() == crate::sql::DialectKind::Mysql
        && child.schema.is_some()
        && parent.schema.is_none()
    {
        parent.schema = Some(place.own().to_owned());
    }
    Ok(parent.quoted(d))
}

/// The physical schema of each parent of `ts`'s FKs outside the own one.
///
/// # Errors
/// A name the rule refuses.
pub(crate) fn parents_of(
    place: Place<'_>,
    st: &State,
    ts: &TableState,
) -> Result<BTreeMap<String, String>, crate::sql::SchemaAliasError> {
    let mut out = BTreeMap::new();
    for f in &ts.fks {
        if let Some(s) = place.of(st, &f.to)?.schema {
            out.insert(f.to.clone(), s);
        }
    }
    Ok(out)
}

impl Render<'_> {
    fn err(&self, code: Code, msg: impl Into<String>) -> LoadError {
        LoadError::new(code, self.at, msg)
    }

    fn alias(&self, e: &crate::sql::SchemaAliasError) -> LoadError {
        self.err(Code::AliasRule, e.to_string())
    }

    /// Where `t` is in `st`.
    fn at_in(&self, st: &State, t: &str) -> Result<TableRef, LoadError> {
        self.place.of(st, t).map_err(|e| self.alias(&e))
    }

    /// Where `t` is after the op, or before it when the op drops it.
    fn at(&self, t: &str) -> Result<TableRef, LoadError> {
        let after = self.after.tables.contains_key(t) || self.after.externs.contains_key(t);
        self.at_in(if after { self.after } else { self.before }, t)
    }

    /// The quoted subject of a statement on `t`.
    fn t(&self, t: &str) -> Result<String, LoadError> {
        Ok(self.at(t)?.quoted(self.d))
    }

    /// The new name of `ALTER TABLE … RENAME TO`: MySQL puts a bare one in
    /// the connection's database, so it is qualified there; PG takes a bare
    /// name only (the table keeps its schema).
    fn rename_target(&self, to: &str) -> Result<String, LoadError> {
        if self.b == Backend::Mysql {
            self.t(to)
        } else {
            Ok(q(self.d, to))
        }
    }

    /// A PG index or sequence `name` in `table`'s schema, where PG keeps it;
    /// MySQL and SQLite name them bare.
    fn object(&self, table: &str, name: &str) -> Result<String, LoadError> {
        if self.b != Backend::Postgres {
            return Ok(q(self.d, name));
        }
        Ok(self.at(table)?.sibling(name).quoted(self.d))
    }

    /// `CONSTRAINT … FOREIGN KEY` of `child` for `fk`, its parent placed.
    fn fk_sql(&self, child: &TableRef, fk: &FkDef) -> Result<String, LoadError> {
        let refs =
            refs_of(self.d, self.place, self.after, child, &fk.to).map_err(|e| self.alias(&e))?;
        Ok(fk_clause(self.d, fk, &refs))
    }

    /// The parent's physical schema of an FK to `to`, for its probe.
    fn parent(&self, to: &str) -> Result<Option<String>, LoadError> {
        Ok(self.at_in(self.after, to)?.schema)
    }

    /// `ts` placed as `st` holds it, its FK parents included.
    fn named(&self, st: &State, ts: &TableState) -> Result<Named, LoadError> {
        let at = self.at_in(st, &ts.name)?;
        let refs = ts
            .fks
            .iter()
            .map(|f| refs_of(self.d, self.place, st, &at, &f.to))
            .collect::<Result<_, _>>()
            .map_err(|e| self.alias(&e))?;
        Ok(Named { at, refs })
    }

    /// The probe of `ts` whole, where `st` places it.
    fn table_expect(&self, st: &State, ts: &TableState) -> Result<Expect, LoadError> {
        Ok(Expect::Table {
            table: Box::new(ts.clone()),
            schema: self.at_in(st, &ts.name)?.schema,
            parents: parents_of(self.place, st, ts).map_err(|e| self.alias(&e))?,
        })
    }

    /// PG names a new table's pkey and sequence after the table, unique in
    /// its schema; state may keep older names (a rolled-back drop of a
    /// renamed table): rename to them.
    fn keep_pg_names(&self, ts: &TableState) -> Result<Vec<String>, LoadError> {
        use super::state::pg_object_name;
        let d = self.d;
        let taken = |n: &str| super::replay::taken_in(self.before, n, ts.schema.as_deref());
        let pk = pg_object_name(&ts.name, None, "pkey", taken);
        let mut sql = Vec::new();
        if let Some(want) = ts.pg_pkey.as_ref().filter(|w| **w != pk) {
            sql.push(format!(
                "ALTER TABLE {} RENAME CONSTRAINT {} TO {}",
                self.t(&ts.name)?,
                q(d, &pk),
                q(d, want)
            ));
        }
        let auto = ts.columns.iter().find(|c| c.auto);
        if let (Some(c), Some(want)) = (auto, &ts.pg_sequence) {
            let seq = pg_object_name(&ts.name, Some(&c.column), "seq", |n| taken(n) || n == pk);
            if *want != seq {
                sql.push(format!(
                    "ALTER SEQUENCE {} RENAME TO {}",
                    self.object(&ts.name, &seq)?,
                    q(d, want)
                ));
            }
        }
        Ok(sql)
    }

    fn table(&self, s: &State, t: &str) -> Result<Arc<TableState>, LoadError> {
        s.tables
            .get(t)
            .cloned()
            .ok_or_else(|| self.err(Code::State, format!("table `{t}` is not in state")))
    }

    fn existed(&self, t: &str) -> bool {
        !self.created.contains(t)
    }

    /// One unit per statement on MySQL (each DDL commits), one tx elsewhere.
    /// `probe` is the state after the op, given to the last MySQL unit.
    fn ddl(&self, sql: Vec<String>, probe: Vec<Expect>) -> Vec<Unit> {
        if self.b != Backend::Mysql {
            return tx(sql);
        }
        let n = sql.len();
        sql.into_iter()
            .enumerate()
            .map(|(i, s)| Unit {
                op: 0,
                last: None,
                kind: UnitKind::Autocommit,
                sql: vec![s],
                probe: (i + 1 == n).then(|| probe.clone()),
                binds: Vec::new(),
                step: None,
                batch: None,
                rebuilds: None,
            })
            .collect()
    }

    /// What the backend cannot build of `ix`, as a load error.
    fn index_supported(&self, ix: &IndexDef) -> Result<(), LoadError> {
        if skipped(ix, self.b) {
            return Ok(());
        }
        match unsupported(ix, self.b) {
            Some(what) => Err(self.err(
                Code::Dialect,
                format!(
                    "index `{}` uses {what}; add `skipped_on` for {}",
                    ix.name,
                    self.b.as_str()
                ),
            )),
            None => Ok(()),
        }
    }

    /// The SQLite rebuild of `t`: new table, copy, swap, then its indexes.
    fn rebuild(&self, t: &TableState, copy: &[(String, String)]) -> Vec<Unit> {
        let d = self.d;
        let new = format!("{REBUILD_PREFIX}{}", t.name);
        let mut rb = TableRebuild::new(&table_snapshot(t), Vec::new());
        for (c, e) in copy {
            rb = rb.copy_as(c, e.clone());
        }
        let mut sql = vec![create_table_sql(d, t, &new, &[])];
        sql.extend(rb.copy_and_swap(d, &new));
        for ix in t
            .indexes
            .iter()
            .filter(|i| !skipped(i, self.b) && !i.constraint)
        {
            sql.push(create_index(d, &q(d, &t.name), ix, false));
        }
        vec![Unit {
            op: 0,
            last: None,
            kind: UnitKind::Rebuild,
            sql,
            probe: None,
            binds: Vec::new(),
            step: None,
            batch: None,
            rebuilds: Some(t.name.clone()),
        }]
    }

    /// PG on an existing table: `NOT VALID`, then `VALIDATE` in its own unit,
    /// so the scan holds only a SHARE UPDATE EXCLUSIVE lock.
    /// The `VALIDATE` commits on its own, never merged with the add (6.1
    /// rule 6), and its probe says whether a cut-off one finished.
    fn validate_later(&self, table: &str, name: &str, add: String) -> Result<Vec<Unit>, LoadError> {
        let at = self.at(table)?;
        let mut out = tx(vec![format!("{add} NOT VALID")]);
        out.push(auto(
            format!(
                "ALTER TABLE {} VALIDATE CONSTRAINT {}",
                at.quoted(self.d),
                q(self.d, name)
            ),
            vec![Expect::Validated {
                table: at,
                name: name.to_owned(),
            }],
        ));
        Ok(out)
    }

    fn column_expect(&self, table: &str, column: &str) -> Result<Vec<Expect>, LoadError> {
        let at = self.at(table)?;
        let before = self
            .before
            .tables
            .get(table)
            .and_then(|t| t.column(column))
            .cloned();
        Ok(self
            .after
            .tables
            .get(table)
            .and_then(|t| t.column(column))
            .map(|c| {
                vec![Expect::Column {
                    table: at,
                    column: c.clone(),
                    before,
                }]
            })
            .unwrap_or_default())
    }

    /// The index a restore looks archived rows up by. Made here, not with the
    /// archive, so an archive an older version made gets it too.
    fn archive_index(&self, table: &str, key: &str, archive: &str) -> Result<Vec<Unit>, LoadError> {
        let d = self.d;
        let index = IndexDef {
            name: format!("{archive}_k"),
            columns: vec!["k".to_owned()],
            unique: false,
            method: "btree".to_owned(),
            predicate: None,
            include: Vec::new(),
            skipped_on: Vec::new(),
            constraint: false,
        };
        if d.supports_create_index_if_not_exists() {
            let name = format!("IF NOT EXISTS {}", q(d, &index.name));
            return Ok(tx(vec![index_sql(d, &name, &q(d, archive), &index, false)]));
        }
        // An unbounded text or binary column takes only a prefix as its key.
        let whole = self
            .table(self.before, table)?
            .column(key)
            .and_then(|c| {
                let ty = crate::migrate::snapshot::field_type_from_name(&c.ty)?;
                d.index_key_size(&[(ty, c.max_length)])
            })
            .is_some_and(|(bytes, cap)| bytes <= cap);
        let sql = format!(
            "ALTER TABLE {} ADD INDEX {} ({}{})",
            q(d, archive),
            q(d, &index.name),
            q(d, "k"),
            if whole { "" } else { "(191)" }
        );
        let table = TableRef::own(archive);
        Ok(vec![auto(sql, vec![Expect::Index { table, index }])])
    }

    #[allow(clippy::too_many_lines)]
    fn op(&self, op: &Op, op_tx: Option<OpTx>) -> Result<Vec<Unit>, LoadError> {
        let d = self.d;
        let my = self.b == Backend::Mysql;
        let ddl = |sql: String, probe: Vec<Expect>| {
            if my {
                vec![auto(sql, probe)]
            } else {
                tx(vec![sql])
            }
        };
        match op {
            // The archive is copied before the drop, in its own unit (7.5).
            Op::DropColumn {
                table,
                column,
                restore: super::format::Restore::Archive,
                ..
            } => {
                let key = self
                    .table(self.before, table)?
                    .columns
                    .iter()
                    .find(|c| c.primary_key)
                    .map(|c| c.column.clone())
                    .ok_or_else(|| self.err(Code::State, "no primary key to archive by"))?;
                let owner = self
                    .owner
                    .ok_or_else(|| self.err(Code::State, "an archived drop outside a migration"))?;
                let archive = super::format::archive_name(owner, table, column);
                let mut out = ddl(
                    format!(
                        "CREATE TABLE {} AS SELECT {} AS {}, {} AS {} FROM {}",
                        q(d, &archive),
                        q(d, &key),
                        q(d, "k"),
                        q(d, column),
                        q(d, "v"),
                        self.t(table)?
                    ),
                    // An archive lives in the own database.
                    vec![Expect::TableExists {
                        table: TableRef::own(&archive),
                    }],
                );
                out.extend(self.op_plain(op, op_tx)?);
                return Ok(out);
            }
            Op::ArchiveRestore {
                table,
                column,
                key,
                archive,
                ..
            } => {
                let restore = tx(vec![format!(
                    "UPDATE {t} SET {c} = (SELECT {v} FROM {a} WHERE {a}.{k} = {t}.{key})",
                    t = self.t(table)?,
                    c = q(d, column),
                    v = q(d, "v"),
                    a = q(d, archive),
                    k = q(d, "k"),
                    key = q(d, key),
                )]);
                let mut out = self.archive_index(table, key, archive)?;
                out.extend(restore);
                return Ok(out);
            }
            Op::ArchiveDrop { archive } => {
                return Ok(ddl(
                    format!("DROP TABLE {}", q(d, archive)),
                    vec![Expect::NoTable {
                        table: TableRef::own(archive),
                    }],
                ))
            }
            _ => {}
        }
        self.op_plain(op, op_tx)
    }

    fn op_plain(&self, op: &Op, op_tx: Option<OpTx>) -> Result<Vec<Unit>, LoadError> {
        let d = self.d;
        let (pg, my, lite) = (
            self.b == Backend::Postgres,
            self.b == Backend::Mysql,
            self.b == Backend::Sqlite,
        );
        Ok(match op {
            Op::CreateTable { table, indexes, .. } | Op::CreateAdopted { table, indexes, .. } => {
                for ix in indexes {
                    self.index_supported(ix)?;
                }
                let ts = self.table(self.after, &table.name)?;
                let named = self.named(self.after, &ts)?;
                let mut sql = create_table_named(d, self.b, &ts, Lifetime::Permanent, &named);
                if my {
                    vec![auto(
                        sql.remove(0),
                        vec![self.table_expect(self.after, &ts)?],
                    )]
                } else {
                    if pg {
                        sql.extend(self.keep_pg_names(&ts)?);
                    }
                    tx(sql)
                }
            }
            // PG without CASCADE: a missed FK fails loudly.
            Op::DropTable { table, .. } => {
                let at = self.at_in(self.before, table)?;
                self.ddl(
                    vec![format!("DROP TABLE {}", at.quoted(d))],
                    vec![Expect::NoTable { table: at }],
                )
            }
            Op::RenameTable { from, to } => {
                let old_at = self.at_in(self.before, from)?;
                let mut sql = vec![format!(
                    "ALTER TABLE {} RENAME TO {}",
                    old_at.quoted(d),
                    self.rename_target(to)?
                )];
                if pg {
                    // The owned sequence follows; the pkey keeps its stored name.
                    let old = self.table(self.before, from)?;
                    let new = self.table(self.after, to)?;
                    if let (Some(a), Some(b)) = (&old.pg_sequence, &new.pg_sequence) {
                        if a != b {
                            sql.push(format!(
                                "ALTER SEQUENCE {} RENAME TO {}",
                                self.object(to, a)?,
                                q(d, b)
                            ));
                        }
                    }
                }
                let probe = vec![
                    self.table_expect(self.after, &*self.table(self.after, to)?)?,
                    Expect::NoTable { table: old_at },
                ];
                self.ddl(sql, probe)
            }
            // A contract op like a rename: the table, its keys, indexes and
            // FKs go together (MySQL `RENAME TABLE`, PG `SET SCHEMA`).
            Op::MoveTable { table, .. } => {
                let from = self.at_in(self.before, table)?;
                let to = self.at_in(self.after, table)?;
                if from == to {
                    // The rule puts both names in one place.
                    return Ok(Vec::new());
                }
                if my {
                    let ts = self.table(self.after, table)?;
                    vec![auto(
                        format!("RENAME TABLE {} TO {}", from.quoted(d), to.quoted(d)),
                        vec![
                            self.table_expect(self.after, &ts)?,
                            Expect::NoTable { table: from },
                        ],
                    )]
                } else {
                    let schema = to.schema.as_deref().unwrap_or_else(|| self.place.own());
                    tx(vec![format!(
                        "ALTER TABLE {} SET SCHEMA {}",
                        from.quoted(d),
                        q(d, schema)
                    )])
                }
            }
            Op::AlterTableComment { table, to, .. } => {
                let at = self.at(table)?;
                self.ddl(
                    d.alter_table_comment_statement(at.target(), to.as_deref().unwrap_or(""))
                        .into_iter()
                        .collect(),
                    vec![self.table_expect(self.after, &*self.table(self.after, table)?)?],
                )
            }
            Op::AddColumn {
                table,
                column,
                fill,
            } => self.add_column(table, &column.column, fill.as_deref())?,
            Op::DropColumn { table, column, .. } => {
                let at = self.at(table)?;
                self.ddl(
                    vec![format!(
                        "ALTER TABLE {} DROP COLUMN {}",
                        at.quoted(d),
                        q(d, column)
                    )],
                    vec![Expect::NoColumn {
                        table: at,
                        column: column.clone(),
                    }],
                )
            }
            Op::RenameColumn { table, from, to } => {
                let at = self.at(table)?;
                let mut probe = self.column_expect(table, to)?;
                probe.push(Expect::NoColumn {
                    table: at.clone(),
                    column: from.clone(),
                });
                self.ddl(
                    vec![format!(
                        "ALTER TABLE {} RENAME COLUMN {} TO {}",
                        at.quoted(d),
                        q(d, from),
                        q(d, to)
                    )],
                    probe,
                )
            }
            Op::AlterColumn {
                table,
                column,
                using,
                using_down,
                ..
            } => {
                if using.is_some() || using_down.is_some() {
                    return Err(self.err(
                        Code::NotEnabled,
                        "`using` and `using_down` are not enabled in this release",
                    ));
                }
                self.alter_column(table, column)?
            }
            Op::AddIndex {
                table,
                index,
                concurrently,
            } => {
                self.index_supported(index)?;
                if skipped(index, self.b) {
                    return Ok(Vec::new());
                }
                let at = self.at(table)?;
                let t = at.quoted(d);
                let probe = vec![Expect::Index {
                    table: at,
                    index: index.clone(),
                }];
                if index.constraint && lite {
                    return Ok(self.rebuild(&*self.table(self.after, table)?, &[]));
                }
                if index.constraint && pg {
                    return Ok(tx(vec![format!(
                        "ALTER TABLE {t} ADD CONSTRAINT {} UNIQUE ({})",
                        q(d, &index.name),
                        list(d, &index.columns)
                    )]));
                }
                if my {
                    let mut s = format!("ALTER TABLE {t} ADD {}", mysql_index_clause(d, index));
                    if self.existed(table) {
                        // Fail fast rather than fall back to a copying, locking ALTER.
                        s.push_str(", ALGORITHM=INPLACE, LOCK=NONE");
                    }
                    return Ok(vec![auto(s, probe)]);
                }
                let conc = pg && concurrently.unwrap_or_else(|| self.existed(table));
                let sql = create_index(d, &t, index, conc);
                if conc {
                    vec![auto(sql, probe)]
                } else {
                    tx(vec![sql])
                }
            }
            Op::DropIndex {
                table,
                name,
                was,
                concurrently,
            } => {
                if skipped(was, self.b) {
                    return Ok(Vec::new());
                }
                let at = self.at(table)?;
                let t = at.quoted(d);
                let probe = vec![Expect::NoIndex {
                    table: at,
                    name: name.clone(),
                }];
                if was.constraint && lite {
                    return Ok(self.rebuild(&*self.table(self.after, table)?, &[]));
                }
                if was.constraint && pg {
                    return Ok(tx(vec![format!(
                        "ALTER TABLE {t} DROP CONSTRAINT {}",
                        q(d, name)
                    )]));
                }
                if my {
                    return Ok(vec![auto(
                        format!("ALTER TABLE {t} DROP INDEX {}", q(d, name)),
                        probe,
                    )]);
                }
                let conc = pg && concurrently.unwrap_or_else(|| self.existed(table));
                let sql = format!(
                    "DROP INDEX {}{}",
                    if conc { "CONCURRENTLY " } else { "" },
                    self.object(table, name)?
                );
                if conc {
                    vec![auto(sql, probe)]
                } else {
                    tx(vec![sql])
                }
            }
            Op::RenameIndex { table, from, to } => {
                let t = self.table(self.after, table)?;
                let ix = t
                    .indexes
                    .iter()
                    .find(|i| &i.name == to)
                    .ok_or_else(|| self.err(Code::State, format!("index `{to}` missing")))?;
                if skipped(ix, self.b) {
                    return Ok(Vec::new());
                }
                let at = self.at(table)?;
                match self.b {
                    Backend::Postgres => tx(vec![format!(
                        "ALTER INDEX {} RENAME TO {}",
                        self.object(table, from)?,
                        q(d, to)
                    )]),
                    Backend::Mysql => vec![auto(
                        format!(
                            "ALTER TABLE {} RENAME INDEX {} TO {}",
                            at.quoted(d),
                            q(d, from),
                            q(d, to)
                        ),
                        vec![
                            Expect::Index {
                                table: at.clone(),
                                index: ix.clone(),
                            },
                            Expect::NoIndex {
                                table: at,
                                name: from.clone(),
                            },
                        ],
                    )],
                    // A constraint lives in the table's DDL.
                    Backend::Sqlite if ix.constraint => self.rebuild(&t, &[]),
                    // No RENAME INDEX: drop and re-create from state.
                    Backend::Sqlite => tx(vec![
                        format!("DROP INDEX {}", q(d, from)),
                        create_index(d, &at.quoted(d), ix, false),
                    ]),
                }
            }
            Op::AddCheck { table, check } => {
                if lite {
                    return Ok(self.rebuild(&*self.table(self.after, table)?, &[]));
                }
                let at = self.at(table)?;
                let add = format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} CHECK ({})",
                    at.quoted(d),
                    q(d, &check.name),
                    check.body.sql(d)
                );
                if pg && self.existed(table) {
                    self.validate_later(table, &check.name, add)?
                } else {
                    self.ddl(
                        vec![add],
                        vec![Expect::Check {
                            table: at,
                            check: check.clone(),
                        }],
                    )
                }
            }
            Op::DropCheck { table, name, .. } => {
                if lite {
                    return Ok(self.rebuild(&*self.table(self.after, table)?, &[]));
                }
                self.ddl(
                    vec![self.drop_constraint(table, name, "CHECK")?],
                    vec![Expect::NoCheck {
                        table: self.at(table)?,
                        name: name.clone(),
                    }],
                )
            }
            Op::AddFk { table, column, fk } => {
                let t = self.table(self.after, table)?;
                if lite {
                    return Ok(self.rebuild(&t, &[]));
                }
                self.add_fk(table, &fk.state(column))?
            }
            Op::AddCompositeFk { table, fk } => {
                let t = self.table(self.after, table)?;
                if lite {
                    return Ok(self.rebuild(&t, &[]));
                }
                self.add_fk(table, fk)?
            }
            Op::DropCompositeFk {
                table,
                was: FkDef { name, .. },
            }
            | Op::DropFk {
                table,
                was: super::format::InlineFk { name, .. },
                ..
            } => {
                if lite {
                    return Ok(self.rebuild(&*self.table(self.after, table)?, &[]));
                }
                self.ddl(
                    vec![self.drop_constraint(table, name, "FOREIGN KEY")?],
                    vec![Expect::NoFk {
                        table: self.at(table)?,
                        name: name.clone(),
                    }],
                )
            }
            Op::RawSql { up, probe, .. } => {
                let Some(sql) = up.get(self.b) else {
                    return Ok(Vec::new());
                };
                let autocommit = op_tx == Some(OpTx::Autocommit);
                let stmt = self.raw_statement(&sql.0, autocommit)?;
                if autocommit {
                    vec![Unit {
                        op: 0,
                        last: None,
                        kind: UnitKind::Autocommit,
                        sql: vec![stmt],
                        probe: self.raw_probe(op, probe.as_ref())?,
                        binds: Vec::new(),
                        step: None,
                        batch: None,
                        rebuilds: None,
                    }]
                } else {
                    tx(vec![stmt])
                }
            }
            Op::DataSql { up, binds, .. } => {
                let text = match super::data::sql_for(up, self.b) {
                    None => {
                        return Err(self.err(
                            Code::Unresolved,
                            format!("`up` has no SQL for {} and no `any`", self.b.as_str()),
                        ))
                    }
                    Some(None) => return Ok(Vec::new()),
                    Some(Some(t)) => t,
                };
                let Op::DataSql { tables, batch, .. } = op else {
                    unreachable!()
                };
                let key = batch.as_ref().map(|b| b.key.0.as_str());
                let sql = super::data::resolve_with(
                    text,
                    self.b,
                    self.before,
                    tables,
                    binds.len(),
                    key,
                    self.place,
                    self.at,
                )?;
                vec![Unit {
                    op: 0,
                    last: None,
                    kind: UnitKind::Data,
                    sql: vec![self.statement_checks(sql, false)?],
                    probe: None,
                    binds: binds.clone(),
                    step: None,
                    batch: self.batch(batch.as_ref())?,
                    rebuilds: None,
                }]
            }
            Op::DataRust {
                id,
                tables,
                reverse,
                batch,
                undo,
                ..
            } => {
                let mut scope = std::collections::BTreeMap::new();
                for t in tables.tables() {
                    let Some(ts) = self.before.tables.get(t) else {
                        continue;
                    };
                    // A step's tables are read and written by name, bare.
                    if ts.schema.is_some() {
                        return Err(self.err(
                            Code::AliasRule,
                            format!(
                                "data_rust `{id}` touches `{t}`, placed in another schema: \
                                 write it as data_sql"
                            ),
                        ));
                    }
                    if let Some(c) = ts.columns.iter().find(|c| !pg && pg_only(&c.ty)) {
                        return Err(self.err(
                            Code::Dialect,
                            format!(
                                "data_rust `{id}` touches `{t}.{}` ({}), a PostgreSQL-only type",
                                c.column, c.ty
                            ),
                        ));
                    }
                    scope.insert(t.to_owned(), (**ts).clone());
                }
                vec![Unit {
                    op: 0,
                    last: None,
                    kind: UnitKind::Data,
                    sql: Vec::new(),
                    probe: None,
                    binds: Vec::new(),
                    step: Some(StepRef {
                        id: id.clone(),
                        reverse: *reverse,
                        undo: *undo,
                        undo_of: None,
                        footprint: tables.clone(),
                        tables: scope,
                    }),
                    batch: self.batch(batch.as_ref())?,
                    rebuilds: None,
                }]
            }
            Op::StateOnly { .. }
            | Op::ExternTable { .. }
            | Op::AdoptTable { .. }
            | Op::AdoptColumn { .. } => Vec::new(),
            // Rendered by `op`.
            Op::ArchiveRestore { .. } | Op::ArchiveDrop { .. } => Vec::new(),
            Op::CreateExtension {
                name,
                schema,
                skipped_on,
            } => {
                if skipped_on.contains(&self.b) {
                    return Ok(Vec::new());
                }
                if !pg {
                    return Err(self.err(
                        Code::Dialect,
                        format!(
                            "create_extension `{name}` needs `skipped_on` for {}",
                            self.b.as_str()
                        ),
                    ));
                }
                // Under tenancy every extension lives in `extensions` (8.2).
                let schema = match (schema.as_deref(), self.registry) {
                    (None, true) => Some(EXTENSIONS_SCHEMA),
                    (Some(sc), true) if sc != EXTENSIONS_SCHEMA => {
                        return Err(self.err(
                            Code::OtherSchema,
                            format!(
                                "create_extension `{name}`: under tenancy extensions live in \
                                 `{EXTENSIONS_SCHEMA}`; drop `schema`"
                            ),
                        ))
                    }
                    (sc, _) => sc,
                };
                let mut sql = Vec::new();
                if schema == Some(EXTENSIONS_SCHEMA) {
                    sql.push(format!(
                        "CREATE SCHEMA IF NOT EXISTS {}",
                        q(d, EXTENSIONS_SCHEMA)
                    ));
                }
                // The one allowed IF NOT EXISTS: provisioning may have installed it.
                let mut s = format!("CREATE EXTENSION IF NOT EXISTS {}", q(d, name));
                if let Some(sc) = schema {
                    s.push_str(&format!(" SCHEMA {}", q(d, sc)));
                }
                sql.push(s);
                tx(sql)
            }
        })
    }

    /// `ALTER TABLE .. DROP CONSTRAINT`, MySQL's `DROP CHECK`/`DROP FOREIGN
    /// KEY`. Never `IF EXISTS`: a missing constraint means state is wrong.
    fn drop_constraint(
        &self,
        table: &str,
        name: &str,
        mysql_kind: &str,
    ) -> Result<String, LoadError> {
        let what = if self.b == Backend::Mysql {
            mysql_kind
        } else {
            "CONSTRAINT"
        };
        Ok(format!(
            "ALTER TABLE {} DROP {what} {}",
            self.t(table)?,
            q(self.d, name)
        ))
    }

    /// A batched op's walk, frozen with the table's place.
    fn batch(
        &self,
        spec: Option<&super::format::BatchSpec>,
    ) -> Result<Option<BatchPlan>, LoadError> {
        let Some(spec) = spec else { return Ok(None) };
        let at = self.at_in(self.before, &spec.table)?;
        Ok(BatchPlan::of(spec, self.before, at))
    }

    /// `ADD CONSTRAINT … FOREIGN KEY` on `table`; PG validates an existing
    /// table's rows in a unit of its own.
    fn add_fk(&self, table: &str, fk: &FkDef) -> Result<Vec<Unit>, LoadError> {
        let at = self.at(table)?;
        let add = format!(
            "ALTER TABLE {} ADD {}",
            at.quoted(self.d),
            self.fk_sql(&at, fk)?
        );
        if self.b == Backend::Postgres && self.existed(table) {
            return self.validate_later(table, &fk.name, add);
        }
        Ok(self.ddl(
            vec![add],
            vec![Expect::Fk {
                table: at,
                fk: fk.clone(),
                parent: self.parent(&fk.to)?,
            }],
        ))
    }

    /// One `raw_sql` statement with templates expanded. Session statements
    /// are refused in a transactional unit, `PRAGMA` everywhere, and MySQL DDL
    /// unless the op is `tx: "autocommit"` (MySQL commits it anyway).
    fn raw_statement(&self, text: &str, autocommit: bool) -> Result<String, LoadError> {
        let s = self.expand(text.trim())?;
        self.statement_checks(s, autocommit)
    }

    /// The one-statement, comment-aware checks of a raw statement whose
    /// placeholders are already resolved (a data op's).
    fn statement_checks(&self, s: String, autocommit: bool) -> Result<String, LoadError> {
        raw_statement_checks(&s, self.b, autocommit).map_err(|m| self.err(Code::Raw, m))?;
        Ok(s)
    }

    /// The probe after a raw autocommit op: the declared state, the file's
    /// SQL, or idempotent.
    fn raw_probe(
        &self,
        op: &Op,
        probe: Option<&FileProbe>,
    ) -> Result<Option<Vec<Expect>>, LoadError> {
        // An empty probe is no probe: it would say "present" for anything.
        Ok(match probe {
            None => None,
            Some(FileProbe::Named(ProbeKind::State)) => {
                Some(self.declared(op)?).filter(|v| !v.is_empty())
            }
            Some(FileProbe::Spec(spec)) if spec.idempotent => Some(vec![Expect::Idempotent]),
            Some(FileProbe::Spec(spec)) => spec
                .sql
                .as_ref()
                .and_then(|p| p.get(self.b))
                .map(|s| vec![Expect::Sql { sql: s.0.clone() }]),
        })
    }

    /// Expects for a raw op's declared state ops, read from the after-state.
    fn declared(&self, op: &Op) -> Result<Vec<Expect>, LoadError> {
        let mut out = Vec::new();
        for nested in op.nested(self.at)? {
            match &nested {
                Op::AddIndex { table, index, .. } if !skipped(index, self.b) => {
                    out.push(Expect::Index {
                        table: self.at(table)?,
                        index: index.clone(),
                    });
                }
                Op::AddIndex { .. } => {}
                Op::DropIndex { table, name, .. } => out.push(Expect::NoIndex {
                    table: self.at(table)?,
                    name: name.clone(),
                }),
                Op::CreateTable { table, .. } | Op::CreateAdopted { table, .. } => {
                    let ts = self.table(self.after, &table.name)?;
                    out.push(self.table_expect(self.after, &ts)?);
                }
                Op::DropTable { table, .. } => out.push(Expect::NoTable {
                    table: self.at_in(self.before, table)?,
                }),
                Op::AddColumn { table, column, .. } => {
                    out.extend(self.column_expect(table, &column.column.column)?);
                }
                Op::DropColumn { table, column, .. } => out.push(Expect::NoColumn {
                    table: self.at(table)?,
                    column: column.clone(),
                }),
                Op::AddCheck { table, check } => out.push(Expect::Check {
                    table: self.at(table)?,
                    check: check.clone(),
                }),
                Op::DropCheck { table, name, .. } => out.push(Expect::NoCheck {
                    table: self.at(table)?,
                    name: name.clone(),
                }),
                Op::AddFk { table, column, fk } => out.push(Expect::Fk {
                    table: self.at(table)?,
                    fk: fk.state(column),
                    parent: self.parent(&fk.to)?,
                }),
                Op::DropFk { table, was, .. } => out.push(Expect::NoFk {
                    table: self.at(table)?,
                    name: was.name.clone(),
                }),
                Op::AddCompositeFk { table, fk } => out.push(Expect::Fk {
                    table: self.at(table)?,
                    fk: fk.clone(),
                    parent: self.parent(&fk.to)?,
                }),
                Op::DropCompositeFk { table, was } => out.push(Expect::NoFk {
                    table: self.at(table)?,
                    name: was.name.clone(),
                }),
                other => {
                    // Anything else: the whole table it names, from the after-state.
                    if let Some(t) = touched_table(other).and_then(|t| self.after.tables.get(t)) {
                        out.push(self.table_expect(self.after, t)?);
                    }
                }
            }
        }
        Ok(out)
    }

    /// `{{t:name}}` and `{{c:name}}` quoted for the backend; a table must be in state.
    fn expand(&self, sql: &str) -> Result<String, LoadError> {
        let mut out = String::new();
        let mut rest = sql;
        while let Some(at) = rest.find("{{") {
            out.push_str(&rest[..at]);
            let end = rest[at..]
                .find("}}")
                .ok_or_else(|| self.err(Code::Raw, "unclosed `{{`"))?
                + at;
            let tag = &rest[at + 2..end];
            match tag.split_once(':') {
                Some(("t", name)) => {
                    if !self.before.tables.contains_key(name)
                        && !self.after.tables.contains_key(name)
                    {
                        return Err(
                            self.err(Code::State, format!("`{{{{t:{name}}}}}` is not in state"))
                        );
                    }
                    out.push_str(&self.t(name)?);
                }
                Some(("c", name)) => out.push_str(&q(self.d, name)),
                _ => return Err(self.err(Code::Raw, format!("unknown template `{tag}`"))),
            }
            rest = &rest[end + 2..];
        }
        out.push_str(rest);
        Ok(out)
    }

    fn add_column(
        &self,
        table: &str,
        column: &ColumnDef,
        fill: Option<&str>,
    ) -> Result<Vec<Unit>, LoadError> {
        let d = self.d;
        let not_null_no_default = column.required() && column.generated_as.is_none();
        if fill.is_some() && !not_null_no_default {
            return Err(self.err(
                Code::Fill,
                "`fill` is only for a NOT NULL column with no default",
            ));
        }
        let at = self.at(table)?;
        let t = at.quoted(d);
        let c = q(d, &column.column);
        let after = self.table(self.after, table)?;
        match self.b {
            Backend::Sqlite => {
                let default = column.rendered_default(self.b);
                let paren_default = default.as_deref().is_some_and(|x| {
                    let x = x.trim();
                    x.starts_with('(') || x.to_ascii_uppercase().starts_with("CURRENT_")
                });
                if column.generated_as.is_some() || paren_default || not_null_no_default {
                    let value = fill
                        .map(str::to_owned)
                        .or_else(|| default.clone())
                        .unwrap_or_else(|| "NULL".into());
                    let copy = if column.generated_as.is_some() {
                        vec![]
                    } else {
                        vec![(column.column.clone(), value)]
                    };
                    return Ok(self.rebuild(&after, &copy));
                }
                Ok(tx(vec![format!(
                    "ALTER TABLE {t} ADD COLUMN {}",
                    col_def(d, column)
                )]))
            }
            Backend::Mysql => {
                let probe = self.column_expect(table, &column.column)?;
                let Some(f) = fill else {
                    return Ok(vec![auto(
                        format!("ALTER TABLE {t} ADD COLUMN {}", col_def(d, column)),
                        probe,
                    )]);
                };
                // Three units: ADD and a DEFAULT drop in one ALTER is error 1054.
                let mut nullable = column.clone();
                nullable.nullable = true;
                Ok(vec![
                    auto(
                        format!("ALTER TABLE {t} ADD COLUMN {}", col_def(d, &nullable)),
                        vec![Expect::Column {
                            table: at.clone(),
                            column: nullable.clone(),
                            before: None,
                        }],
                    ),
                    Unit {
                        op: 0,
                        last: None,
                        kind: UnitKind::Tx,
                        sql: vec![format!("UPDATE {t} SET {c} = {f}")],
                        probe: None,
                        binds: Vec::new(),
                        step: None,
                        batch: None,
                        rebuilds: None,
                    },
                    auto(
                        format!("ALTER TABLE {t} MODIFY COLUMN {}", col_def(d, column)),
                        vec![Expect::Column {
                            table: at.clone(),
                            column: column.clone(),
                            before: Some(nullable),
                        }],
                    ),
                ])
            }
            Backend::Postgres => {
                let mut sql = Vec::new();
                match fill {
                    // Metadata only on PG 11+: the default fills existing rows.
                    Some(f) => {
                        let mut with = column.clone();
                        with.default = Some(f.to_owned());
                        sql.push(format!("ALTER TABLE {t} ADD COLUMN {}", col_def(d, &with)));
                        sql.push(format!("ALTER TABLE {t} ALTER COLUMN {c} DROP DEFAULT"));
                    }
                    None => sql.push(format!("ALTER TABLE {t} ADD COLUMN {}", col_def(d, column))),
                }
                if let Some(cm) = &column.comment {
                    sql.extend(d.column_comment_statement(at.target(), &column.column, cm));
                }
                Ok(tx(sql))
            }
        }
    }

    /// `alter_column`: v1's `push_alter_changes` splits it; PG renders each
    /// change through the v1 arms, MySQL restates the column once, SQLite
    /// rebuilds.
    fn alter_column(&self, table: &str, column: &str) -> Result<Vec<Unit>, LoadError> {
        let d = self.d;
        let from = self.table(self.before, table)?;
        let after_t = self.table(self.after, table)?;
        let (Some(from), Some(to)) = (from.column(column), after_t.column(column)) else {
            return Err(self.err(Code::State, format!("column `{table}.{column}` missing")));
        };
        let mut changes = Vec::new();
        diff::push_alter_changes(table, &snapshot(from), &snapshot(to), &mut changes);
        if changes.is_empty() {
            return Ok(Vec::new());
        }
        let at = self.at(table)?;
        match self.b {
            Backend::Mysql => Ok(vec![auto(
                match default_only(d, self.b, from, to) {
                    // Metadata only; `MODIFY` would rebuild the table.
                    Some(clause) => format!(
                        "ALTER TABLE {} ALTER COLUMN {} {clause}",
                        at.quoted(d),
                        q(d, column)
                    ),
                    None => format!(
                        "ALTER TABLE {} MODIFY COLUMN {}",
                        at.quoted(d),
                        col_def(d, to)
                    ),
                },
                vec![Expect::Column {
                    table: at,
                    column: to.clone(),
                    before: Some(from.clone()),
                }],
            )]),
            Backend::Postgres => {
                // NULL-ness is v2's: v1 fills NULLs with an UPDATE and never goes online.
                let (null, rest): (Vec<_>, Vec<_>) = changes
                    .into_iter()
                    .partition(|c| matches!(c, SchemaChange::AlterColumnNullable { .. }));
                let lowered = SchemaSnapshot {
                    tables: vec![table_snapshot(&after_t)],
                    indexes: after_t
                        .indexes
                        .iter()
                        .map(|i| index_snapshot(table, i))
                        .collect(),
                    ..SchemaSnapshot::default()
                };
                // v1's arms name the table in its place.
                let batch = diff::render_changes_split_in_schema(
                    &rest,
                    &lowered,
                    d,
                    diff::At::in_schema(at.schema.as_deref()),
                )
                .map_err(|m| self.err(Code::State, m))?;
                let mut sql = batch.immediate;
                let mut out = Vec::new();
                let t = at.quoted(d);
                let c = q(d, column);
                match null.first() {
                    Some(SchemaChange::AlterColumnNullable { nullable: true, .. }) => {
                        sql.push(format!("ALTER TABLE {t} ALTER COLUMN {c} DROP NOT NULL"));
                    }
                    Some(_) if !self.existed(table) => {
                        sql.push(format!("ALTER TABLE {t} ALTER COLUMN {c} SET NOT NULL"));
                    }
                    Some(_) => {
                        let name = self.not_null_check(table, column)?;
                        let nn = q(d, &name);
                        out.extend(tx(std::mem::take(&mut sql)));
                        out.extend(self.validate_later(
                            table,
                            &name,
                            format!("ALTER TABLE {t} ADD CONSTRAINT {nn} CHECK ({c} IS NOT NULL)"),
                        )?);
                        // PG 12+ skips the scan: a valid CHECK proves the column has no NULL.
                        sql.push(format!("ALTER TABLE {t} ALTER COLUMN {c} SET NOT NULL"));
                        sql.push(format!("ALTER TABLE {t} DROP CONSTRAINT {nn}"));
                    }
                    None => {}
                }
                out.extend(tx(sql));
                Ok(out)
            }
            Backend::Sqlite => {
                // VARCHAR(n) is TEXT there and has no comments: nothing to write.
                let only_cosmetic = changes.iter().all(|c| {
                    matches!(
                        c,
                        SchemaChange::AlterColumnMaxLength { .. }
                            | SchemaChange::AlterColumnComment { .. }
                    )
                });
                if only_cosmetic {
                    return Ok(Vec::new());
                }
                Ok(self.rebuild(&after_t, &[]))
            }
        }
    }

    /// The temporary CHECK of PG's online NOT NULL: `<t>_<c>_v2nn`, which
    /// must fit 63 bytes and be free in state.
    fn not_null_check(&self, table: &str, column: &str) -> Result<String, LoadError> {
        let name = format!("{table}_{column}_v2nn");
        if name.len() > MAX_IDENT {
            return Err(self.err(
                Code::Identifier,
                format!("the temporary check `{name}` is longer than {MAX_IDENT} bytes"),
            ));
        }
        if super::replay::taken(self.before, &name) {
            return Err(self.err(Code::State, format!("the name `{name}` is taken in state")));
        }
        Ok(name)
    }
}

/// The table an op names, for a declared-state probe.
fn touched_table(op: &Op) -> Option<&str> {
    match op {
        Op::RenameTable { to, .. } => Some(to),
        Op::MoveTable { table, .. }
        | Op::AlterTableComment { table, .. }
        | Op::RenameColumn { table, .. }
        | Op::AlterColumn { table, .. }
        | Op::RenameIndex { table, .. } => Some(table),
        Op::AdoptTable { table, .. } | Op::CreateAdopted { table, .. } => Some(&table.name),
        _ => None,
    }
}

/// Units as golden text.
pub(crate) fn golden(units: &[Unit]) -> String {
    let mut s = String::new();
    for u in units {
        let kind = match u.kind {
            UnitKind::Tx => "tx",
            UnitKind::Autocommit => "autocommit",
            UnitKind::Rebuild => "rebuild",
            UnitKind::Data => "data",
        };
        s.push_str(&format!("[op {}] {kind}\n", u.op));
        for stmt in &u.sql {
            s.push_str(&format!("  {stmt};\n"));
        }
    }
    s
}
