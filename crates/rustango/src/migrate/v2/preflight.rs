//! Rollback data probes (7.1 step 6): read-only checks, run under the lock
//! before any reverse statement, for reverse ops that put a constraint
//! back. A hit is a blocker printed with the query that finds the rows.

use super::render::TableRef;
use std::collections::BTreeMap;
use std::fmt;

use super::format::{Op, OpEnvelope};
use super::state::{Backend, CheckBody, State};
use crate::sql::{DialectKind, ExecError, Pool};

/// What a reverse op needs the current rows to satisfy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Need {
    NotNull {
        table: String,
        column: String,
    },
    Unique {
        table: String,
        name: String,
        columns: Vec<String>,
        /// A partial index's predicate: only those rows must be unique.
        predicate: Option<String>,
        skipped_on: Vec<Backend>,
        /// A column compared case-folded: it turns case-insensitive again.
        folded: Option<String>,
    },
    /// A column turns case-insensitive again: every unique index on it
    /// must hold on the folded values.
    Folded {
        table: String,
        column: String,
    },
    Parent {
        table: String,
        columns: Vec<String>,
        to: String,
        on: Vec<String>,
    },
    Check {
        table: String,
        name: String,
        body: CheckBody,
    },
    MaxLength {
        table: String,
        column: String,
        max: u32,
    },
    /// An integer type narrows back: every value must fit its range.
    Range {
        table: String,
        column: String,
        ty: String,
        min: i64,
        max: i64,
    },
    /// An archive refills a column that goes back to NOT NULL: every row
    /// needs an archived value (7.5).
    Archived {
        table: String,
        column: String,
        key: String,
        archive: String,
    },
}

impl Need {
    fn table(&self) -> &str {
        match self {
            Self::NotNull { table, .. }
            | Self::Unique { table, .. }
            | Self::Parent { table, .. }
            | Self::Check { table, .. }
            | Self::MaxLength { table, .. }
            | Self::Range { table, .. }
            | Self::Folded { table, .. }
            | Self::Archived { table, .. } => table,
        }
    }

    fn columns(&self) -> Vec<&str> {
        match self {
            Self::NotNull { column, .. }
            | Self::MaxLength { column, .. }
            | Self::Folded { column, .. }
            | Self::Range { column, .. } => vec![column],
            Self::Unique { columns, .. } | Self::Parent { columns, .. } => {
                columns.iter().map(String::as_str).collect()
            }
            Self::Archived { key, .. } => vec![key],
            Self::Check { .. } => Vec::new(),
        }
    }
}

/// A forward `alter_column` that narrows the column (shorter, smaller int):
/// values that no longer fit fail the migration.
pub(crate) fn narrows(op: &Op) -> bool {
    needs(op)
        .iter()
        .any(|n| matches!(n, Need::Range { .. } | Need::MaxLength { .. }))
}

/// The needs of one reverse op.
pub(crate) fn needs(op: &Op) -> Vec<Need> {
    match op {
        Op::AlterColumn {
            table,
            column,
            changes,
            ..
        } => {
            let mut out = Vec::new();
            if changes.nullable.as_ref().is_some_and(|c| c.from && !c.to) {
                out.push(Need::NotNull {
                    table: table.clone(),
                    column: column.clone(),
                });
            }
            if let Some(c) = &changes.ty {
                if let (Some(from), Some(to)) = (int_range(&c.from), int_range(&c.to)) {
                    if to.0 > from.0 || to.1 < from.1 {
                        out.push(Need::Range {
                            table: table.clone(),
                            column: column.clone(),
                            ty: c.to.clone(),
                            min: to.0,
                            max: to.1,
                        });
                    }
                }
            }
            if let Some(c) = &changes.max_length {
                if let Some(to) = c.to.filter(|to| c.from.is_none_or(|from| from > *to)) {
                    out.push(Need::MaxLength {
                        table: table.clone(),
                        column: column.clone(),
                        max: to,
                    });
                }
            }
            if changes
                .case_insensitive
                .as_ref()
                .is_some_and(|c| !c.from && c.to)
            {
                out.push(Need::Folded {
                    table: table.clone(),
                    column: column.clone(),
                });
            }
            out
        }
        Op::AddIndex { table, index, .. } if index.unique => vec![Need::Unique {
            table: table.clone(),
            name: index.name.clone(),
            columns: index.columns.clone(),
            predicate: index.predicate.clone(),
            skipped_on: index.skipped_on.clone(),
            folded: None,
        }],
        Op::AddFk { table, column, fk } => vec![Need::Parent {
            table: table.clone(),
            columns: vec![column.clone()],
            to: fk.to.clone(),
            on: vec![fk.on.clone()],
        }],
        Op::AddCompositeFk { table, fk } => vec![Need::Parent {
            table: table.clone(),
            columns: fk.columns.clone(),
            to: fk.to.clone(),
            on: fk.on.clone(),
        }],
        Op::AddCheck { table, check } => vec![Need::Check {
            table: table.clone(),
            name: check.name.clone(),
            body: check.body.clone(),
        }],
        Op::ArchiveRestore {
            table,
            column,
            key,
            archive,
            not_null: true,
        } => vec![Need::Archived {
            table: table.clone(),
            column: column.clone(),
            key: key.clone(),
            archive: archive.clone(),
        }],
        _ => Vec::new(),
    }
}

/// The values an integer type holds.
fn int_range(ty: &str) -> Option<(i64, i64)> {
    match ty {
        "i16" => Some((i16::MIN.into(), i16::MAX.into())),
        "i32" => Some((i32::MIN.into(), i32::MAX.into())),
        "i64" => Some((i64::MIN, i64::MAX)),
        _ => None,
    }
}

/// `table` or `table.column` entries a reverse data op writes.
fn writes(op: &Op) -> Vec<String> {
    match op {
        Op::DataSql { tables, .. } | Op::DataRust { tables, .. } => tables.write.clone(),
        _ => Vec::new(),
    }
}

/// A table as a reverse op names it: the name its rows have now (`None`:
/// the rollback makes it), and the same for each column.
#[derive(Debug, Clone)]
struct Live {
    name: Option<String>,
    columns: BTreeMap<String, Option<String>>,
}

/// The names the reverse ops use, walked op by op, back to the names the
/// rows have now: renames followed back, re-made objects without rows.
struct Names(BTreeMap<String, Live>);

impl Names {
    fn of(now: &State) -> Self {
        Self(
            now.tables
                .values()
                .map(|t| {
                    let columns = t
                        .columns
                        .iter()
                        .map(|c| (c.column.clone(), Some(c.column.clone())))
                        .collect();
                    (
                        t.name.clone(),
                        Live {
                            name: Some(t.name.clone()),
                            columns,
                        },
                    )
                })
                .collect(),
        )
    }

    fn table(&self, t: &str) -> Option<&str> {
        self.0.get(t)?.name.as_deref()
    }

    fn column(&self, t: &str, c: &str) -> Option<&str> {
        let live = self.0.get(t)?;
        live.name.as_ref()?;
        live.columns.get(c)?.as_deref()
    }

    /// The column `live` of table `t` as the ops name it now.
    fn named(&self, t: &str, live: &str) -> Option<&str> {
        self.0
            .get(t)?
            .columns
            .iter()
            .find(|(_, l)| l.as_deref() == Some(live))
            .map(|(c, _)| c.as_str())
    }

    /// The names after `op` runs.
    fn step(&mut self, op: &Op) {
        match op {
            Op::RenameTable { from, to } => {
                if let Some(v) = self.0.remove(from) {
                    self.0.insert(to.clone(), v);
                }
            }
            Op::RenameColumn { table, from, to } => {
                if let Some(t) = self.0.get_mut(table) {
                    let v = t.columns.remove(from).flatten();
                    t.columns.insert(to.clone(), v);
                }
            }
            Op::CreateTable { table, .. } | Op::AdoptTable { table, .. } => {
                self.0.insert(
                    table.name.clone(),
                    Live {
                        name: None,
                        columns: BTreeMap::new(),
                    },
                );
            }
            Op::DropTable { table, .. } => {
                self.0.remove(table);
            }
            Op::AddColumn { table, column, .. } | Op::AdoptColumn { table, column, .. } => {
                if let Some(t) = self.0.get_mut(table) {
                    t.columns.insert(column.column.column.clone(), None);
                }
            }
            Op::DropColumn { table, column, .. } => {
                if let Some(t) = self.0.get_mut(table) {
                    t.columns.remove(column);
                }
            }
            _ => {}
        }
    }

    /// `need` under the names the rows have now; `None` when part of it
    /// has no rows yet (nothing to check).
    fn live(&self, need: &Need) -> Option<Need> {
        let t = |n: &str| self.table(n).map(str::to_owned);
        let c = |tb: &str, n: &str| self.column(tb, n).map(str::to_owned);
        let cs = |tb: &str, ns: &[String]| ns.iter().map(|n| c(tb, n)).collect::<Option<Vec<_>>>();
        Some(match need {
            Need::NotNull { table, column } => Need::NotNull {
                column: c(table, column)?,
                table: t(table)?,
            },
            Need::Unique {
                table,
                name,
                columns,
                predicate,
                skipped_on,
                folded,
            } => Need::Unique {
                columns: cs(table, columns)?,
                folded: match folded {
                    Some(f) => Some(c(table, f)?),
                    None => None,
                },
                table: t(table)?,
                name: name.clone(),
                predicate: predicate.clone(),
                skipped_on: skipped_on.clone(),
            },
            Need::Parent {
                table,
                columns,
                to,
                on,
            } => Need::Parent {
                columns: cs(table, columns)?,
                on: cs(to, on)?,
                table: t(table)?,
                to: t(to)?,
            },
            Need::Check { table, name, body } => Need::Check {
                body: match body {
                    CheckBody::Range { column, min, max } => CheckBody::Range {
                        column: c(table, column)?,
                        min: *min,
                        max: *max,
                    },
                    CheckBody::Sql(_) => body.clone(),
                },
                table: t(table)?,
                name: name.clone(),
            },
            Need::MaxLength { table, column, max } => Need::MaxLength {
                column: c(table, column)?,
                table: t(table)?,
                max: *max,
            },
            Need::Range {
                table,
                column,
                ty,
                min,
                max,
            } => Need::Range {
                column: c(table, column)?,
                table: t(table)?,
                ty: ty.clone(),
                min: *min,
                max: *max,
            },
            Need::Folded { table, column } => Need::Folded {
                column: c(table, column)?,
                table: t(table)?,
            },
            Need::Archived {
                table,
                column,
                key,
                archive,
            } => Need::Archived {
                key: c(table, key)?,
                table: t(table)?,
                column: column.clone(),
                archive: archive.clone(),
            },
        })
    }

    /// A folded need as one unique need per unique index on that column,
    /// read from the rows' table now, named as the ops name it.
    fn folded(&self, table: &str, column: &str, now: &State) -> Vec<Need> {
        let (Some(lt), Some(lc)) = (self.table(table), self.column(table, column)) else {
            return Vec::new();
        };
        let Some(live) = now.tables.get(lt) else {
            return Vec::new();
        };
        live.indexes
            .iter()
            .filter(|i| i.unique && i.columns.iter().any(|c| c == lc))
            .filter_map(|i| {
                let columns = i
                    .columns
                    .iter()
                    .map(|c| self.named(table, c).map(str::to_owned))
                    .collect::<Option<Vec<_>>>()?;
                Some(Need::Unique {
                    table: table.to_owned(),
                    name: i.name.clone(),
                    columns,
                    predicate: i.predicate.clone(),
                    skipped_on: i.skipped_on.clone(),
                    folded: Some(column.to_owned()),
                })
            })
            .collect()
    }
}

/// A rollback's data probes, planned before its first statement.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Planned {
    /// Probed now, under the names the rows have now.
    pub(crate) now: Vec<Need>,
    /// Probed right before reverse op `.0` (an index into `down`), after the
    /// earlier reverse data step that writes those rows; named as then.
    pub(crate) later: Vec<(usize, Need)>,
    /// Needs no probe can check before the rollback: blockers.
    pub(crate) stuck: Vec<String>,
}

/// Every need of `down` (reverse ops in run order), each read at the
/// moment its op runs and mapped back to the rows `now` holds (item 30).
pub(crate) fn checkable(down: &[&OpEnvelope], now: &State) -> Planned {
    let mut names = Names::of(now);
    // `(table, column)` the earlier reverse data steps write, as named now.
    let mut written: Vec<(String, Option<String>)> = Vec::new();
    let mut out = Planned::default();
    for (i, env) in down.iter().enumerate() {
        let mut all = Vec::new();
        for need in needs(&env.op) {
            match need {
                Need::Folded { table, column } => all.extend(names.folded(&table, &column, now)),
                n => all.push(n),
            }
        }
        for need in all {
            let Some(live) = names.live(&need) else {
                continue;
            };
            let t = live.table();
            let fixed = written.iter().any(|(wt, wc)| {
                wt == t
                    && wc
                        .as_ref()
                        .is_none_or(|c| live.columns().contains(&c.as_str()))
            });
            if fixed {
                out.later.push((i, need));
                continue;
            }
            if let Need::Range {
                table, column, ty, ..
            } = &live
            {
                let now_ty = now
                    .tables
                    .get(table.as_str())
                    .and_then(|tb| tb.column(column))
                    .map(|c| c.ty.as_str());
                if now_ty.is_some_and(|x| int_range(x).is_none()) {
                    out.stuck.push(format!(
                        "`{table}.{column}` narrows back to {ty}, but it is `{}` now, so its \
                         values cannot be checked before the rollback: roll back to the file \
                         that changed its type first, check the values, then go on",
                        now_ty.unwrap_or_default()
                    ));
                    continue;
                }
            }
            out.now.push(live);
        }
        for w in writes(&env.op) {
            let (t, c) = match w.split_once('.') {
                Some((t, c)) => (t, Some(c)),
                None => (w.as_str(), None),
            };
            let Some(lt) = names.table(t) else { continue };
            let lc = match c {
                Some(c) => match names.column(t, c) {
                    Some(lc) => Some(lc.to_owned()),
                    None => continue,
                },
                None => None,
            };
            written.push((lt.to_owned(), lc));
        }
        // A nested op that does not decode fails the load elsewhere.
        for op in env.op.flat("").unwrap_or_default() {
            names.step(&op);
        }
    }
    out
}

/// One blocker: why, and the query that lists the rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) why: String,
    pub(crate) find: String,
}

impl fmt::Display for Hit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}; find them with: {}", self.why, self.find)
    }
}

/// Every table `needs` read, where this run has it: placed tables in
/// their physical schema, as `state` holds them.
///
/// # Errors
/// A name the rule refuses.
pub(crate) fn places(
    needs: &[Need],
    place: super::render::Place<'_>,
    state: &State,
) -> Result<BTreeMap<String, TableRef>, crate::sql::SchemaAliasError> {
    let mut out = BTreeMap::new();
    for need in needs {
        let mut tables = vec![need.table()];
        match need {
            Need::Parent { to, .. } => tables.push(to),
            Need::Archived { archive, .. } => tables.push(archive),
            _ => {}
        }
        for t in tables {
            out.insert(t.to_owned(), place.of(state, t)?);
        }
    }
    Ok(out)
}

/// Run every probe, each table where `at` has it; the hits, each with its
/// finder query.
///
/// # Errors
/// Driver failures.
#[allow(clippy::too_many_lines)]
pub(crate) async fn probe(
    pool: &Pool,
    needs: &[Need],
    at: &BTreeMap<String, TableRef>,
) -> Result<Vec<Hit>, ExecError> {
    let d = pool.dialect();
    let q = |n: &str| d.quote_ident(n);
    let qt = |n: &str| at.get(n).map_or_else(|| q(n), |r| r.quoted(d));
    let mut hits = Vec::new();
    for need in needs {
        let t = qt(need.table());
        let (filter, why) = match need {
            Need::NotNull { table, column } => (
                format!("{} IS NULL", q(column)),
                format!("`{table}.{column}` goes back to NOT NULL, but rows hold NULL"),
            ),
            Need::Unique {
                table,
                name,
                columns,
                predicate,
                skipped_on,
                folded,
            } => {
                if skipped_on.contains(&Backend::of(d.kind())) {
                    continue;
                }
                let cols: Vec<&str> = columns.iter().map(String::as_str).collect();
                let target = at
                    .get(table.as_str())
                    .map_or_else(|| crate::sql::TableTarget::bare(table), TableRef::target);
                let dup = super::super::ensure::has_duplicate_keys_at(
                    pool,
                    target,
                    &cols,
                    predicate.as_deref(),
                    folded.as_deref(),
                )
                .await
                .map_err(ExecError::Driver)?;
                if dup {
                    let mut set: Vec<String> = columns
                        .iter()
                        .map(|c| format!("{} IS NOT NULL", q(c)))
                        .collect();
                    set.extend(predicate.as_ref().map(|p| format!("({p})")));
                    let list: Vec<String> = columns
                        .iter()
                        .map(|c| {
                            if folded.as_deref() == Some(c.as_str()) {
                                format!("LOWER({})", q(c))
                            } else {
                                q(c)
                            }
                        })
                        .collect();
                    let list = list.join(", ");
                    let how = if folded.is_some() { "case-folded " } else { "" };
                    hits.push(Hit {
                        why: format!(
                            "unique `{name}` on `{table}` comes back, but rows repeat its \
                             {how}values"
                        ),
                        find: format!(
                            "SELECT {list}, COUNT(*) FROM {t} WHERE {} GROUP BY {list} \
                             HAVING COUNT(*) > 1",
                            set.join(" AND ")
                        ),
                    });
                }
                continue;
            }
            Need::Parent {
                table,
                columns,
                to,
                on,
            } => {
                let set: Vec<String> = columns
                    .iter()
                    .map(|c| format!("{t}.{} IS NOT NULL", q(c)))
                    .collect();
                let eq: Vec<String> = columns
                    .iter()
                    .zip(on)
                    .map(|(c, o)| format!("p.{} = {t}.{}", q(o), q(c)))
                    .collect();
                (
                    format!(
                        "{} AND NOT EXISTS (SELECT 1 FROM {} AS p WHERE {})",
                        set.join(" AND "),
                        qt(to),
                        eq.join(" AND ")
                    ),
                    format!(
                        "the FK `{table}.{}` → `{to}` comes back, but rows point nowhere",
                        columns.join(", ")
                    ),
                )
            }
            Need::Check { table, name, body } => (
                format!("NOT ({})", body.sql(d)),
                format!("check `{name}` on `{table}` comes back, but rows break it"),
            ),
            // Planned into unique needs by `checkable`.
            Need::Folded { .. } => continue,
            Need::Archived {
                table,
                column,
                key,
                archive,
            } => (
                {
                    let (a, k, v, key) = (qt(archive), q("k"), q("v"), q(key));
                    // The archive has no index yet. SQLite reads it once for `NOT IN`
                    // but once per row for `NOT EXISTS`; the servers join the latter.
                    if d.kind() == DialectKind::Sqlite {
                        format!(
                            "{t}.{key} NOT IN (SELECT {k} FROM {a} \
                             WHERE {k} IS NOT NULL AND {v} IS NOT NULL)"
                        )
                    } else {
                        format!(
                            "NOT EXISTS (SELECT 1 FROM {a} WHERE {a}.{k} = {t}.{key} \
                             AND {a}.{v} IS NOT NULL)"
                        )
                    }
                },
                format!(
                    "`{table}.{column}` comes back NOT NULL from its archive, but rows have no \
                     archived value"
                ),
            ),
            Need::Range {
                table,
                column,
                ty,
                min,
                max,
            } => (
                format!("{c} < {min} OR {c} > {max}", c = q(column)),
                format!("`{table}.{column}` narrows back to {ty}, but values outside it exist"),
            ),
            Need::MaxLength { table, column, max } => {
                let len = match d.kind() {
                    DialectKind::Mysql => "CHAR_LENGTH",
                    _ => "LENGTH",
                };
                (
                    format!("{len}({}) > {max}", q(column)),
                    format!("`{table}.{column}` narrows back to {max}, but longer values exist"),
                )
            }
        };
        let rows: Vec<(i64,)> = crate::sql::raw_query_pool(
            &format!("SELECT COUNT(*) FROM {t} WHERE {filter}"),
            Vec::new(),
            pool,
        )
        .await?;
        if let Some(n) = rows.first().map(|r| r.0).filter(|n| *n > 0) {
            hits.push(Hit {
                why: format!("{why} ({n} row(s))"),
                find: format!("SELECT * FROM {t} WHERE {filter}"),
            });
        }
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn now(columns: Value, indexes: Value) -> State {
        let doc = json!({"tables": {"pf_t": {"name": "pf_t", "scope": "tenant",
            "columns": columns, "indexes": indexes}}});
        State::from_doc(serde_json::from_value(doc).unwrap())
    }

    fn down(ops: Value) -> Vec<OpEnvelope> {
        let f = json!({"engine": 2, "format": 1, "id": "0001_x", "app": "project",
            "target": "tenant", "operations": ops});
        super::super::format::decode(&f, "test").unwrap().operations
    }

    fn col(name: &str, ty: &str) -> Value {
        json!({"column": name, "ty": ty, "max_length": 200, "nullable": true})
    }

    /// A rename later in the rollback is followed back: the probe reads the
    /// column under the name its rows have now.
    #[test]
    fn a_need_follows_renames_back() {
        let now = now(json!([col("title", "string")]), json!([]));
        let ops = down(json!([
            {"op": "rename_column", "v": 1, "table": "pf_t", "from": "title", "to": "name"},
            {"op": "alter_column", "v": 1, "table": "pf_t", "column": "name",
             "changes": {"max_length": {"from": 200, "to": 50}}}]));
        let refs: Vec<&OpEnvelope> = ops.iter().collect();
        let p = checkable(&refs, &now);
        let want = Need::MaxLength {
            table: "pf_t".into(),
            column: "title".into(),
            max: 50,
        };
        assert_eq!(p.now, [want]);
        assert!(p.later.is_empty() && p.stuck.is_empty());
    }

    /// A need on a column an earlier reverse data step writes is probed
    /// after that step, under the names it has then.
    #[test]
    fn a_need_after_a_data_step_waits_for_it() {
        let now = now(json!([col("title", "string")]), json!([]));
        let ops = down(json!([
            {"op": "data_sql", "v": 1, "id": "fix_v1", "tables": {"write": ["pf_t.title"]},
             "up": {"any": "SELECT 1"}, "down": {"any": "SELECT 1"}},
            {"op": "alter_column", "v": 1, "table": "pf_t", "column": "title",
             "changes": {"max_length": {"from": 200, "to": 50}}}]));
        let refs: Vec<&OpEnvelope> = ops.iter().collect();
        let p = checkable(&refs, &now);
        assert!(p.now.is_empty(), "{p:?}");
        assert_eq!(p.later.len(), 1, "{p:?}");
        assert_eq!(p.later[0].0, 1);
    }

    /// A range probe on a column that is not an integer now is a blocker,
    /// not a query the driver refuses.
    #[test]
    fn a_range_on_a_column_no_longer_an_integer_is_stuck() {
        let now = now(json!([col("n", "string")]), json!([]));
        let ops = down(json!([
            {"op": "alter_column", "v": 1, "table": "pf_t", "column": "n",
             "changes": {"ty": {"from": "string", "to": "i64"}}},
            {"op": "alter_column", "v": 1, "table": "pf_t", "column": "n",
             "changes": {"ty": {"from": "i64", "to": "i32"}}}]));
        let refs: Vec<&OpEnvelope> = ops.iter().collect();
        let p = checkable(&refs, &now);
        assert!(p.now.is_empty(), "{p:?}");
        assert_eq!(p.stuck.len(), 1, "{p:?}");
        assert!(p.stuck[0].contains("pf_t.n"), "{p:?}");
    }

    /// Turning case-insensitive again probes each unique index on the
    /// column with the column case-folded.
    #[test]
    fn case_insensitive_again_probes_folded_uniques() {
        let now = now(
            json!([col("email", "string")]),
            json!([{"name": "pf_t_email_key", "columns": ["email"], "unique": true}]),
        );
        let ops = down(json!([
            {"op": "alter_column", "v": 1, "table": "pf_t", "column": "email",
             "changes": {"case_insensitive": {"from": false, "to": true}}}]));
        let refs: Vec<&OpEnvelope> = ops.iter().collect();
        let p = checkable(&refs, &now);
        assert_eq!(
            p.now,
            [Need::Unique {
                table: "pf_t".into(),
                name: "pf_t_email_key".into(),
                columns: vec!["email".into()],
                predicate: None,
                skipped_on: Vec::new(),
                folded: Some("email".into()),
            }]
        );
    }

    /// A rename inside `raw_sql.state` counts like a bare one.
    #[test]
    fn a_need_follows_a_nested_rename_back() {
        let now = now(json!([col("title", "string")]), json!([]));
        let ops = down(json!([
            {"op": "raw_sql", "v": 1, "id": "by_hand", "up": {"any": "SELECT 1"}, "state": [
                {"op": "rename_column", "v": 1, "table": "pf_t", "from": "title", "to": "name"}]},
            {"op": "alter_column", "v": 1, "table": "pf_t", "column": "name",
             "changes": {"max_length": {"from": 200, "to": 50}}}]));
        let refs: Vec<&OpEnvelope> = ops.iter().collect();
        let p = checkable(&refs, &now);
        let want = Need::MaxLength {
            table: "pf_t".into(),
            column: "title".into(),
            max: 50,
        };
        assert_eq!(p.now, [want]);
    }
}
