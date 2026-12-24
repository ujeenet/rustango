//! The few functions and triggers rustango writes itself, for the tables made
//! at runtime. No text from outside gets in: only names, quoted.

use crate::core::{FieldType, SqlValue};
use crate::sql::{literal, Dialect, DialectKind};

/// The note on each function rustango writes; one without it is not ours.
pub(crate) const OWN_FUNCTION: &str = "made by rustango";

/// What the triggers of one table do.
pub struct RowTriggers {
    pub table: String,
    pub key: String,
    /// The columns a write may name: none that is calculated.
    pub columns: Vec<String>,
    /// Set to the time of every insert and update.
    pub touched: Option<String>,
    pub keep: Option<KeepOld>,
}

/// Where a changed or deleted row goes as it was.
pub struct KeepOld {
    pub into: String,
    /// The column for the time.
    pub at: String,
    /// The column for `update` or `delete`.
    pub what: String,
    /// Each kept column and its name there.
    pub columns: Vec<(String, String)>,
}

fn text(d: &dyn Dialect, text: &str) -> Result<String, String> {
    literal::write(d, &SqlValue::String(text.to_owned())).map_err(str::to_owned)
}

/// What must stay the same for PostgreSQL to replace a function in its place.
pub(crate) struct Signature {
    /// `"name"(types)`: another tool may have a function of this name.
    pub(crate) call: String,
    /// The names of its arguments, with a comma between.
    pub(crate) names: String,
    pub(crate) gives: &'static str,
}

pub(crate) fn signature(
    d: &dyn Dialect,
    name: &str,
    args: &[(String, FieldType)],
    gives: FieldType,
) -> Result<Signature, String> {
    let ty = |ty| d.cast_type(ty).ok_or("no function takes this type");
    let types = args.iter().map(|(_, is)| ty(*is));
    let types = types.collect::<Result<Vec<_>, _>>()?.join(", ");
    let names: Vec<&str> = args.iter().map(|(n, _)| n.as_str()).collect();
    Ok(Signature {
        call: format!("{}({types})", d.quote_ident(name)),
        names: names.join(","),
        gives: ty(gives)?,
    })
}

/// The PostgreSQL function `name` of `args` that gives `body`, an
/// [`inline_expr`](super::inline_expr) over their names. Its path is fixed, so
/// no other function gets in. `replace` one of ours that is there, which keeps
/// its rights and what uses it.
pub(crate) fn create_function(
    d: &dyn Dialect,
    name: &str,
    args: &[(String, FieldType)],
    gives: FieldType,
    body: &str,
    replace: bool,
) -> Result<Vec<String>, String> {
    let call = signature(d, name, args, gives)?.call;
    let ty = |ty| d.cast_type(ty).ok_or("no function takes this type");
    let mut takes = Vec::with_capacity(args.len());
    for (arg, is) in args {
        takes.push(format!("{} {}", d.quote_ident(arg), ty(*is)?));
    }
    let (name, takes, gives) = (d.quote_ident(name), takes.join(", "), ty(gives)?);
    let body = text(d, &format!("SELECT CAST({body} AS {gives})"))?;
    let or = if replace { "OR REPLACE " } else { "" };
    Ok(vec![
        format!(
            "CREATE {or}FUNCTION {name}({takes}) RETURNS {gives} LANGUAGE sql IMMUTABLE PARALLEL SAFE \
             SECURITY INVOKER SET search_path = pg_catalog, pg_temp AS {body}"
        ),
        note(&call),
    ])
}

fn note(function: &str) -> String {
    format!("COMMENT ON FUNCTION {function} IS '{OWN_FUNCTION}'")
}

/// Drop the PostgreSQL function `name` of `args`, as the catalog writes them.
pub(crate) fn drop_function(d: &dyn Dialect, name: &str, args: &str) -> String {
    format!("DROP FUNCTION IF EXISTS {}({args})", d.quote_ident(name))
}

/// The names its triggers have: after an insert and an update, then those that
/// keep an updated and a deleted row. PostgreSQL needs no second one.
fn names(table: &str) -> [String; 4] {
    ["set_i", "set_u", "old_u", "old_d"].map(|end| format!("{table}_{end}"))
}

/// The triggers `t` makes, by name.
pub(crate) fn trigger_names(d: &dyn Dialect, t: &RowTriggers) -> Vec<String> {
    let [set_i, set_u, old_u, old_d] = names(&t.table);
    let (set, old) = match d.kind() {
        DialectKind::Postgres => (vec![set_u], vec![old_u]),
        _ => (vec![set_i, set_u], vec![old_u, old_d]),
    };
    let set = t.touched.iter().flat_map(|_| set.clone());
    set.chain(t.keep.iter().flat_map(|_| old.clone())).collect()
}

/// Drop every trigger of ours on `table`; one that is not there is no error.
pub(crate) fn drop_triggers(d: &dyn Dialect, table: &str) -> Vec<String> {
    let drop = |name: &String| {
        let name = d.quote_ident(name);
        match d.kind() {
            DialectKind::Postgres => vec![
                format!(
                    "DROP TRIGGER IF EXISTS {name} ON {}",
                    d.quote_ident(table)
                ),
                format!("DROP FUNCTION IF EXISTS {name}()"),
            ],
            _ => vec![format!("DROP TRIGGER IF EXISTS {name}")],
        }
    };
    names(table).iter().flat_map(drop).collect()
}

/// Make the triggers of `t`, after [`drop_triggers`].
pub(crate) fn create_triggers(d: &dyn Dialect, t: &RowTriggers) -> Result<Vec<String>, String> {
    let q = |name: &str| d.quote_ident(name);
    let now = d.write_time_sql();
    let table = q(&t.table);
    let [set_i, set_u, old_u, old_d] = names(&t.table);
    let mut out = Vec::new();
    // PostgreSQL has the code of a trigger in a function.
    let with_function = |name: &str, body: &str, when: &str| {
        let name = q(name);
        let body = text(d, body)?;
        Ok::<_, String>([
            format!(
                "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql SECURITY INVOKER \
                 SET search_path = pg_catalog, pg_temp AS {body}"
            ),
            note(&format!("{name}()")),
            format!("CREATE TRIGGER {name} {when} ON {table} FOR EACH ROW EXECUTE FUNCTION {name}()"),
        ])
    };
    // SQLite sets the time with an update of its own, which must fire nothing.
    let others = t.columns.iter().filter(|c| Some(*c) != t.touched.as_ref());
    let others: Vec<String> = others.map(|c| q(c)).collect();
    let others = others.join(", ");
    if let Some(column) = &t.touched {
        let column = q(column);
        match d.kind() {
            DialectKind::Postgres => out.extend(with_function(
                &set_u,
                &format!("BEGIN NEW.{column} := {now}; RETURN NEW; END"),
                "BEFORE INSERT OR UPDATE",
            )?),
            DialectKind::Mysql => {
                for (name, event) in [(&set_i, "INSERT"), (&set_u, "UPDATE")] {
                    let name = q(name);
                    out.push(format!(
                        "CREATE TRIGGER {name} BEFORE {event} ON {table} FOR EACH ROW \
                         SET NEW.{column} = {now}"
                    ));
                }
            }
            DialectKind::Sqlite => {
                let of = format!("UPDATE OF {others}");
                for (name, event) in [(&set_i, "INSERT"), (&set_u, of.as_str())] {
                    let (name, key) = (q(name), q(&t.key));
                    out.push(format!(
                        "CREATE TRIGGER {name} AFTER {event} ON {table} FOR EACH ROW BEGIN \
                         UPDATE {table} SET {column} = {now} WHERE {key} = NEW.{key}; END"
                    ));
                }
            }
        }
    }
    if let Some(keep) = &t.keep {
        let marks = [&keep.at, &keep.what].into_iter();
        let there = marks.chain(keep.columns.iter().map(|(_, there)| there));
        let there: Vec<String> = there.map(|c| q(c)).collect();
        let there = there.join(", ");
        let old = |row: &str| {
            let own = keep.columns.iter().map(|(c, _)| format!("{row}.{}", q(c)));
            own.collect::<Vec<_>>().join(", ")
        };
        if d.kind() == DialectKind::Postgres {
            // The schema is asked for each time: a tenant may move to another.
            let insert = format!(
                "INSERT INTO %I.%I ({there}) SELECT {now}, $2, {}",
                old("($1)")
            );
            let body = format!(
                "BEGIN EXECUTE format({}, TG_TABLE_SCHEMA, {}) USING OLD, lower(TG_OP); \
                 RETURN NULL; END",
                text(d, &insert)?,
                text(d, &keep.into)?
            );
            out.extend(with_function(&old_u, &body, "AFTER UPDATE OR DELETE")?);
        } else {
            let of = match d.kind() {
                DialectKind::Sqlite => format!("UPDATE OF {others}"),
                _ => "UPDATE".to_owned(),
            };
            for (name, event, what) in [
                (&old_u, of.as_str(), "update"),
                (&old_d, "DELETE", "delete"),
            ] {
                let (name, into) = (q(name), q(&keep.into));
                let insert = format!(
                    "INSERT INTO {into} ({there}) VALUES ({now}, {}, {})",
                    text(d, what)?,
                    old("OLD")
                );
                let insert = match d.kind() {
                    DialectKind::Sqlite => format!("BEGIN {insert}; END"),
                    _ => insert,
                };
                out.push(format!(
                    "CREATE TRIGGER {name} AFTER {event} ON {table} FOR EACH ROW {insert}"
                ));
            }
        }
    }
    Ok(out)
}
