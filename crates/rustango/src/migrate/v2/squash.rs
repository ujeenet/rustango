//! `squash` and `squash --prune` (9.6): an app's chain from its root to
//! `<to>` becomes one checkpoint holding the state, the replaced ids and
//! the ops a fresh install runs that the state cannot hold (data ops,
//! extensions, stateless raw SQL); prune deletes the replaced files.

use crate::migrate::library;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::commute::{keys, Key};
use super::format::{Kind, Op};
use super::invert::{invert, Allow};
use super::load::{load_project, Project};
use super::replay::{apply_file, Ctx};
use super::state::{HashMemo, State, Target};
use super::{load, Code, LoadError};

fn err(code: Code, at: impl Into<String>, msg: impl Into<String>) -> LoadError {
    LoadError::new(code, at, msg)
}

/// Every file `i` reaches through `parents` and `depends_on`, itself included.
fn ancestors(project: &Project, target: Target, i: usize) -> HashSet<usize> {
    let order = &project.order[&target];
    let key = |n: usize| {
        (
            project.files[n].file.app.as_str(),
            project.files[n].file.id.as_str(),
        )
    };
    let mut seen = HashSet::new();
    let mut stack = vec![i];
    while let Some(n) = stack.pop() {
        if !seen.insert(n) {
            continue;
        }
        let f = &project.files[n].file;
        let up: Vec<(&str, &str)> = f
            .parents
            .iter()
            .map(|p| (f.app.as_str(), p.as_str()))
            .chain(f.depends_on.iter().map(|(a, d)| (a.as_str(), d.as_str())))
            .collect();
        stack.extend(order.iter().copied().filter(|&m| up.contains(&key(m))));
    }
    seen
}

fn touches_table(k: &Key, tables: &BTreeSet<String>) -> bool {
    match k {
        Key::Table(t) | Key::Column(t, _) => tables.contains(t),
        Key::All => true,
        _ => false,
    }
}

/// Write the squash checkpoint of `app`'s chain from its root through
/// `to`, then load the project: its tip state must equal the one before.
///
/// # Errors
/// `from` is not the root, a range that is not every ancestor of `to`, a
/// kept data op on a table changed later in the range, another app's file
/// writing this app's tables, or a self-check mismatch.
#[allow(clippy::too_many_lines)]
pub(crate) fn squash(
    dir: &Path,
    folder: &Path,
    app: &str,
    from: &str,
    to: &str,
) -> Result<PathBuf, LoadError> {
    library::refuse_marked(folder)?;
    let at = folder.display().to_string();
    let project = load_project(dir)?;
    let pos = project
        .files
        .iter()
        .position(|l| l.file.app == app && l.file.id == to);
    let Some(to_i) = pos else {
        return Err(err(Code::Graph, &at, format!("no migration `{app}:{to}`")));
    };
    let target = project.files[to_i].file.target;
    let order = project.order[&target].clone();
    let chain: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&i| project.files[i].file.app == app)
        .collect();
    if project.files[chain[0]].file.id != from {
        return Err(err(
            Code::Graph,
            &at,
            format!(
                "a squash starts at the app's root `{}`, not `{from}`",
                project.files[chain[0]].file.id
            ),
        ));
    }
    let up = ancestors(&project, target, to_i);
    let cut = chain.iter().position(|&i| i == to_i).expect("in chain");
    let range: Vec<usize> = chain[..=cut].to_vec();
    if let Some(&stray) = range.iter().find(|i| !up.contains(i)) {
        return Err(err(
            Code::Graph,
            &project.files[stray].at,
            format!(
                "`{}` is not an ancestor of `{to}`: squash up to a node every earlier one leads to",
                project.files[stray].file.id
            ),
        ));
    }
    let tables = load::owned_tables(range.iter().map(|&i| &project.files[i]))?;
    // Another app's ancestor writing these tables would replay twice.
    for &i in order
        .iter()
        .filter(|i| up.contains(i) && !range.contains(i))
    {
        let l = &project.files[i];
        for (n, env) in l.file.operations.iter().enumerate() {
            let k = keys(&env.op, &format!("{}#/operations/{n}", l.at))?;
            if let Some(w) = k.writes.iter().find(|w| touches_table(w, &tables)) {
                return Err(err(
                    Code::Graph,
                    &l.at,
                    format!("`{}:{}` writes {w} of app `{app}`: squash after it, or move the change into `{app}`", l.file.app, l.file.id),
                ));
            }
        }
    }
    // State after the range, the kept ops, and whether every op inverts.
    let ctx = Ctx {
        target,
        registry: None,
    };
    let mut state = State::default();
    let mut kept: Vec<Value> = Vec::new();
    let mut irreversible = false;
    let mut extensions: BTreeSet<String> = BTreeSet::new();
    let mut externs: BTreeSet<String> = BTreeSet::new();
    let range_set: HashSet<usize> = range.iter().copied().collect();
    let mut replaces: Vec<String> = Vec::new();
    for &i in order.iter().filter(|i| up.contains(i)) {
        let l = &project.files[i];
        let mine = range_set.contains(&i);
        if mine {
            if l.file.kind == Kind::Checkpoint {
                // Only real files are replaced: an older squash stands in
                // for its own, which a database may have run one by one.
                // An adopt checkpoint is a real file: it has its own row.
                if l.file.base.is_some() {
                    replaces.push(l.file.id.clone());
                }
                replaces.extend(l.file.replaces.iter().cloned());
                // Its state comes in whole; its kept data ops stay kept,
                // under the same rule as the range's own.
                irreversible = true;
                apply_file(&mut state, &l.file, &l.at, &ctx)?;
                if let Some(doc) = &l.file.state {
                    externs.extend(doc.externs.keys().cloned());
                    extensions.extend(doc.extensions.iter().cloned());
                }
                let raw: Value = serde_json::from_str(&l.body)
                    .map_err(|e| err(Code::File, &l.at, e.to_string()))?;
                for n in 0..l.file.operations.len() {
                    refuse_changed_later(&project, &range, i, n, &l.at)?;
                }
                kept.extend(raw["operations"].as_array().cloned().unwrap_or_default());
                continue;
            }
            replaces.push(l.file.id.clone());
            let raw: Value =
                serde_json::from_str(&l.body).map_err(|e| err(Code::File, &l.at, e.to_string()))?;
            let mut created = super::replay::Created::default();
            for (n, env) in l.file.operations.iter().enumerate() {
                let mut after = state.clone();
                super::replay::apply(&mut after, &env.op, &l.at, &ctx, &mut created)?;
                let owner = (l.file.app.as_str(), l.file.id.as_str());
                if invert(&env.op, &after, Allow { data_loss: true }, &l.at, owner).is_err() {
                    irreversible = true;
                }
                for op in env.op.flat(&l.at)? {
                    match &*op {
                        Op::CreateExtension { name, .. } => {
                            extensions.insert(name.clone());
                        }
                        Op::ExternTable { table, .. } => {
                            externs.insert(table.clone());
                        }
                        _ => {}
                    }
                }
                if env.op.kept_by_squash() {
                    kept.push((raw["operations"][n]).clone());
                    refuse_changed_later(&project, &range, i, n, &l.at)?;
                }
                state = after;
            }
        } else {
            apply_file(&mut state, &l.file, &l.at, &ctx)?;
        }
    }
    let mut doc = state.normalised();
    doc.tables.retain(|t, _| tables.contains(t));
    doc.externs.retain(|t, _| externs.contains(t));
    doc.extensions.retain(|e| extensions.contains(e));
    let idx = crate::migrate::file::extract_index(to).unwrap_or(0);
    let id = format!("{idx:04}_squash");
    let mut body = json!({
        "engine": 2, "kind": "checkpoint", "id": id, "app": app,
        "target": target.as_str(), "parents": [], "replaces": replaces, "state": doc,
        "operations": kept,
        "description": format!("Squashed `{from}`..`{to}`. Rollback stops here."),
    });
    if irreversible {
        body["irreversible_below"] = json!(to);
    }
    // The range's links into other apps order the checkpoint after them.
    link_other_apps(
        &mut body,
        app,
        range
            .iter()
            .flat_map(|&i| project.files[i].file.depends_on.iter().cloned()),
    );
    if let Some(db) = &project.files[to_i].file.database {
        body["database"] = json!(db);
    }
    let path = folder.join(format!("{id}.json"));
    if path.exists() {
        return Err(err(Code::Io, path.display().to_string(), "the file exists"));
    }
    let before = load::replay(&project)?.states.remove(&target);
    let text = super::format::text(&mut body, &path.display().to_string())?;
    fs::write(&path, text).map_err(|e| err(Code::Io, path.display().to_string(), e.to_string()))?;
    // Self-check: the project with the checkpoint replays to the same tip.
    let check = load_project(dir).and_then(|p| load::replay(&p));
    let mut memo = HashMemo::default();
    let same = match &check {
        Ok(r) => {
            r.states.get(&target).map(|s| s.hash(&mut memo))
                == before.as_ref().map(|s| s.hash(&mut memo))
        }
        Err(_) => false,
    };
    if !same {
        let _ = fs::remove_file(&path);
        return Err(match check {
            Err(e) => e,
            Ok(_) => err(
                Code::State,
                &at,
                "internal: the squashed project replays to another state; nothing was written",
            ),
        });
    }
    Ok(path)
}

/// A kept data op must not touch a table a later op in the range changes:
/// on a fresh install it runs on the final state.
fn refuse_changed_later(
    project: &Project,
    range: &[usize],
    file: usize,
    op: usize,
    at: &str,
) -> Result<(), LoadError> {
    match &project.files[file].file.operations[op].op {
        Op::RawSql { id, .. } => return refuse_reshaped_later(project, range, file, op, id),
        Op::DataSql { .. } | Op::DataRust { .. } => {}
        _ => return Ok(()),
    }
    match changed_later(project, range, file, op)? {
        None => Ok(()),
        Some((later, w)) => Err(err(
            Code::Checkpoint,
            at,
            format!(
                "a kept data op of `{}` touches {w}, which `{}` changes later in the range: \
                 squash before that change",
                project.files[file].file.id, project.files[later].file.id
            ),
        )),
    }
}

/// A kept `raw_sql` runs on the final schema, and what it names is not
/// known: no later op in the range may rename, drop or move a table or
/// column, or add an expression that may use what the SQL made.
fn refuse_reshaped_later(
    project: &Project,
    range: &[usize],
    file: usize,
    op: usize,
    id: &str,
) -> Result<(), LoadError> {
    let start = range.iter().position(|&i| i == file).expect("in range");
    for (si, &i) in range.iter().enumerate().skip(start) {
        let m = &project.files[i];
        for (n, env) in m.file.operations.iter().enumerate() {
            if si == start && n <= op {
                continue;
            }
            let at = format!("{}#/operations/{n}", m.at);
            if let Some(what) = env.op.flat(&at)?.iter().find_map(|op| reshapes(op)) {
                return Err(err(
                    Code::Checkpoint,
                    at,
                    format!(
                        "`{}` {what} after the raw_sql `{id}` of `{}`, which the checkpoint \
                         keeps and a fresh install runs on the final schema: squash before \
                         that change, or give the raw_sql a state",
                        m.file.id, project.files[file].file.id
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// What `op` does that a kept `raw_sql` before it may depend on.
fn reshapes(op: &Op) -> Option<String> {
    let expr = |t: &Option<String>| {
        t.as_deref()
            .is_some_and(|t| !crate::sql::is_plain_literal(t))
    };
    let col = |c: &super::state::ColumnDef| expr(&c.default) || c.generated_as.is_some();
    let sql_check = |c: &super::state::CheckDef| matches!(c.body, super::state::CheckBody::Sql(_));
    match op {
        Op::RenameTable { from, .. } => Some(format!("renames table `{from}`")),
        Op::DropTable { table, .. } => Some(format!("drops table `{table}`")),
        Op::MoveTable { table, .. } => Some(format!("moves table `{table}`")),
        Op::RenameColumn { table, from, .. } => Some(format!("renames `{table}.{from}`")),
        Op::DropColumn { table, column, .. } => Some(format!("drops `{table}.{column}`")),
        Op::CreateTable {
            table,
            indexes,
            checks,
        } if table.fields.iter().any(|f| col(&f.column))
            || indexes.iter().any(|i| i.predicate.is_some())
            || checks.iter().any(sql_check) =>
        {
            Some(format!("creates `{}` with an expression", table.name))
        }
        Op::AddColumn {
            table,
            column,
            fill,
        } if col(&column.column) || expr(fill) => Some(format!(
            "adds `{table}.{}` with an expression",
            column.column.column
        )),
        Op::AlterColumn {
            table,
            column,
            changes,
            ..
        } if changes.default.as_ref().is_some_and(|c| expr(&c.to))
            || changes
                .generated_as
                .as_ref()
                .is_some_and(|c| c.to.is_some()) =>
        {
            Some(format!("changes `{table}.{column}`"))
        }
        Op::AddIndex { table, index, .. } if index.predicate.is_some() => {
            Some(format!("adds partial index `{}` on `{table}`", index.name))
        }
        Op::AddCheck { table, check } if sql_check(check) => {
            Some(format!("adds check `{}` on `{table}`", check.name))
        }
        _ => None,
    }
}

/// The fresh fast path's rule (8.5): every fresh data op (`(file, op)` in
/// `order`) comes after the last schema op on the tables it names.
///
/// # Errors
/// A nested state that does not decode.
pub(crate) fn fresh_ops_follow_schema(
    project: &Project,
    order: &[usize],
    fresh: &[(usize, usize)],
) -> Result<bool, LoadError> {
    for &(file, op) in fresh {
        if changed_later(project, order, file, op)?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The first op after data op `op` of `file` in `seq` that changes the
/// shape of a table the data op names: `(file, key)`.
fn changed_later(
    project: &Project,
    seq: &[usize],
    file: usize,
    op: usize,
) -> Result<Option<(usize, Key)>, LoadError> {
    let l = &project.files[file];
    let k = keys(&l.file.operations[op].op, &l.at)?;
    let tables: BTreeSet<String> = k
        .writes
        .iter()
        .chain(&k.reads)
        .filter_map(|k| match k {
            Key::Table(t) | Key::Column(t, _) => Some(t.clone()),
            _ => None,
        })
        .collect();
    let start = seq.iter().position(|&i| i == file).expect("in sequence");
    for (si, &i) in seq.iter().enumerate().skip(start) {
        let m = &project.files[i];
        if si > start {
            // A checkpoint brings its tables in whole: a schema change.
            if let Some(t) = m
                .file
                .state
                .iter()
                .flat_map(|d| d.tables.keys())
                .find(|t| tables.contains(*t))
            {
                return Ok(Some((i, Key::Table(t.clone()))));
            }
        }
        for (n, env) in m.file.operations.iter().enumerate() {
            if (si == start && n <= op)
                || matches!(env.op, Op::DataSql { .. } | Op::DataRust { .. })
            {
                continue;
            }
            let later = keys(&env.op, &m.at)?;
            if let Some(w) = later.writes.into_iter().find(|w| touches_table(w, &tables)) {
                return Ok(Some((i, w)));
            }
        }
    }
    Ok(None)
}

/// A checkpoint's `depends_on`: its `(app, id)` links into other apps, so
/// the graph orders it after them and a fresh install finds its FK targets.
/// Squash and adopt checkpoints both write it.
pub(crate) fn link_other_apps(
    body: &mut Value,
    app: &str,
    deps: impl IntoIterator<Item = (String, String)>,
) {
    let deps: BTreeSet<String> = deps
        .into_iter()
        .filter(|(a, _)| a != app)
        .map(|(a, d)| format!("{a}:{d}"))
        .collect();
    if !deps.is_empty() {
        body["depends_on"] = json!(deps);
    }
}

/// What says the replaced files are no longer needed (9.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PruneGate {
    /// One database: whether it applied the checkpoint.
    Here { applied: bool },
    /// Under tenancy: the targets (registry or tenant slugs) that ran part
    /// of what the checkpoint replaces and not the checkpoint itself.
    #[cfg(feature = "tenancy")]
    Fleet { behind: Vec<String> },
    /// `--assume-all-applied`.
    Assumed,
}

/// Delete the files `checkpoint` replaces, when `gate` allows it.
///
/// # Errors
/// No such checkpoint, a gate that refuses, or a file that does not delete.
pub(crate) fn prune(
    dir: &Path,
    folder: &Path,
    checkpoint: &str,
    gate: &PruneGate,
) -> Result<Vec<PathBuf>, LoadError> {
    library::refuse_marked(folder)?;
    let project = load_project(dir)?;
    let c = squash_checkpoint(&project, folder, checkpoint)?;
    let refusal = match gate {
        PruneGate::Here { applied: false } => Some(format!(
            "`{checkpoint}` is not applied here: prune after every database ran it, or pass \
             --assume-all-applied"
        )),
        #[cfg(feature = "tenancy")]
        PruneGate::Fleet { behind } if !behind.is_empty() => Some(format!(
            "{} ran part of what `{checkpoint}` replaces and need those files: migrate them \
             first, or pass --assume-all-applied",
            behind.join(", ")
        )),
        _ => None,
    };
    if let Some(msg) = refusal {
        return Err(err(Code::State, &c.at, msg));
    }
    let mut removed = Vec::new();
    // Every file it stands for: the replaced ones and any older squash.
    let gone = project
        .replaced
        .iter()
        .filter(|((app, _), by)| *app == c.file.app && *by == &c.file.id)
        .map(|((_, id), _)| id);
    for id in gone {
        let p = folder.join(format!("{id}.json"));
        if p.exists() {
            fs::remove_file(&p)
                .map_err(|e| err(Code::Io, p.display().to_string(), e.to_string()))?;
            removed.push(p);
        }
    }
    Ok(removed)
}

/// The squash checkpoint `id` in `folder`, never another app's with the
/// same id: prune deletes from `folder` by its `replaces`.
///
/// # Errors
/// No such checkpoint in `folder`.
pub(crate) fn squash_checkpoint<'p>(
    project: &'p Project,
    folder: &Path,
    id: &str,
) -> Result<&'p super::load::Loaded, LoadError> {
    let here = |p: &Path| {
        p.parent().is_some_and(|d| {
            d == folder
                || matches!((d.canonicalize(), folder.canonicalize()), (Ok(a), Ok(b)) if a == b)
        })
    };
    project
        .files
        .iter()
        .find(|l| l.file.id == id && !l.file.replaces.is_empty() && here(&l.path))
        .ok_or_else(|| {
            err(
                Code::Graph,
                folder.display().to_string(),
                format!(
                    "no squash checkpoint `{id}` in this folder; pass `--app <app>` for an \
                     app's checkpoint"
                ),
            )
        })
}

/// Whether a ledger holding `applied` ids of the checkpoint's app still
/// needs the replaced files: part of them ran, the checkpoint did not.
#[cfg(feature = "tenancy")]
pub(crate) fn needs_replaced(c: &super::format::File, applied: &HashSet<String>) -> bool {
    !applied.contains(&c.id)
        && c.replaces.iter().any(|r| applied.contains(r))
        && !c.replaces.iter().all(|r| applied.contains(r))
}

#[cfg(test)]
mod tests {
    #[cfg(all(feature = "postgres", feature = "tenancy"))]
    use super::super::run;
    use super::*;

    /// A squash from the adopt checkpoint replaces it too: one root, so
    /// the project loads with one leaf.
    #[test]
    fn a_squash_from_the_adopt_checkpoint_replaces_it() {
        // The hash of an empty state.
        const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        fs::create_dir_all(&dir).unwrap();
        let adopt = json!({"engine": 2, "format": 1, "kind": "checkpoint", "id": "0003_adopt",
            "app": "project", "target": "tenant", "parents": [],
            "base": {"legacy": "0002_x", "state_sha256": EMPTY}, "state": {}, "operations": []});
        let next = json!({"engine": 2, "format": 1, "id": "0004_changes", "app": "project",
            "target": "tenant", "parents": ["0003_adopt"], "operations": [{"op": "create_table",
            "v": 1, "table": {"name": "sq_t", "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
        for (id, body) in [("0003_adopt", adopt), ("0004_changes", next)] {
            fs::write(dir.join(format!("{id}.json")), body.to_string()).unwrap();
        }
        let path = squash(&dir, &dir, "project", "0003_adopt", "0004_changes")
            .unwrap_or_else(|e| panic!("{e}"));
        let v: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(v["replaces"], json!(["0003_adopt", "0004_changes"]));
        let p = load_project(&dir).unwrap();
        assert_eq!(p.files.len(), 1, "only the squash is in the graph");
    }

    /// The checkpoint keeps what its state cannot hold, in order: the
    /// extension and the stateless raw SQL; the registry setup sees the
    /// extension, from the op or, in an older checkpoint, from the state.
    #[test]
    fn a_squash_keeps_extensions_and_raw_sql() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        fs::create_dir_all(&dir).unwrap();
        let f = |id: &str, parents: Value, ops: Value| {
            json!({"engine": 2, "format": 1, "id": id, "app": "project",
                   "target": "every_database", "parents": parents, "operations": ops})
        };
        let a = f(
            "0001_a",
            json!([]),
            json!([
            {"op": "create_extension", "v": 1, "name": "citext", "skipped_on": ["mysql", "sqlite"]},
            {"op": "create_table", "v": 1, "table": {"name": "sq_e", "scope": "every_database",
                "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]),
        );
        let b = f(
            "0002_b",
            json!(["0001_a"]),
            json!([
            {"op": "raw_sql", "v": 1, "id": "v", "up": {"any": "CREATE VIEW sq_v AS SELECT id FROM sq_e"},
             "state": []},
            {"op": "add_column", "v": 1, "table": "sq_e",
             "column": {"column": "x", "ty": "i32", "nullable": true}}]),
        );
        for (id, body) in [("0001_a", a), ("0002_b", b)] {
            fs::write(dir.join(format!("{id}.json")), body.to_string()).unwrap();
        }
        let path =
            squash(&dir, &dir, "project", "0001_a", "0002_b").unwrap_or_else(|e| panic!("{e}"));
        let mut v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let kinds: Vec<&str> = v["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["op"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["create_extension", "raw_sql"]);
        for id in ["0001_a", "0002_b"] {
            fs::remove_file(dir.join(format!("{id}.json"))).unwrap();
        }
        #[cfg(all(feature = "tenancy", feature = "postgres"))]
        {
            let p = load_project(&dir).unwrap();
            assert!(run::declared_extensions(&p, &[Target::EveryDatabase]).contains_key("citext"));
        }
        // A checkpoint an older release wrote names it in its state only.
        v["operations"] = json!([]);
        fs::write(&path, v.to_string()).unwrap();
        let p = load_project(&dir).unwrap();
        let ops = p.files[0].file.extension_ops();
        assert!(
            matches!(&ops[..], [e] if matches!(&e.op, Op::CreateExtension { name, .. } if name == "citext")),
            "{ops:?}"
        );
        #[cfg(all(feature = "tenancy", feature = "postgres"))]
        assert!(run::declared_extensions(&p, &[Target::EveryDatabase]).contains_key("citext"));
    }

    /// A kept raw_sql runs on the final schema: a later rename, or a check
    /// that may call what it made, is refused at squash time; a literal
    /// default is not.
    #[test]
    fn a_change_after_kept_raw_sql_is_refused() {
        let run = |later: Value| {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("migrations");
            fs::create_dir_all(&dir).unwrap();
            let f = |id: &str, parents: Value, ops: Value| {
                json!({"engine": 2, "format": 1, "id": id, "app": "project",
                       "target": "tenant", "parents": parents, "operations": ops})
            };
            let a = f(
                "0001_a",
                json!([]),
                json!([
                {"op": "create_table", "v": 1, "table": {"name": "sq_old", "scope": "tenant",
                    "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}},
                {"op": "raw_sql", "v": 1, "id": "trg", "up": {"any": "CREATE TRIGGER t AFTER INSERT ON sq_old"},
                 "state": []}]),
            );
            let b = f("0002_b", json!(["0001_a"]), later);
            for (id, body) in [("0001_a", a), ("0002_b", b)] {
                fs::write(dir.join(format!("{id}.json")), body.to_string()).unwrap();
            }
            squash(&dir, &dir, "project", "0001_a", "0002_b").map(|_| ())
        };
        let e = run(json!([{"op": "rename_table", "v": 1, "from": "sq_old", "to": "sq_new"}]))
            .unwrap_err();
        assert_eq!(e.code, Code::Checkpoint);
        assert!(e.to_string().contains("squash before that change"), "{e}");
        let e = run(
            json!([{"op": "add_check", "v": 1, "table": "sq_old", "name": "c",
                            "expr": "f(id)"}]),
        )
        .unwrap_err();
        assert_eq!(e.code, Code::Checkpoint, "{e}");
        run(json!([{"op": "add_column", "v": 1, "table": "sq_old",
                    "column": {"column": "n", "ty": "i32", "nullable": false, "default": "0"}}]))
        .unwrap_or_else(|e| panic!("a literal default: {e}"));
    }

    /// A table made inside `state_only` stays in the checkpoint's state.
    #[test]
    fn a_squash_keeps_a_nested_table() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        fs::create_dir_all(&dir).unwrap();
        let table = |name: &str| {
            json!({"op": "create_table", "v": 1, "table": {"name": name, "scope": "tenant",
                "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}})
        };
        let nested = json!({"op": "state_only", "v": 1, "reason": "made by hand",
            "ops": [table("sq_hand")]});
        for (id, parents, op) in [
            ("0001_a", json!([]), nested),
            ("0002_b", json!(["0001_a"]), table("sq_own")),
        ] {
            let f = json!({"engine": 2, "format": 1, "id": id, "app": "project",
                "target": "tenant", "parents": parents, "operations": [op]});
            fs::write(dir.join(format!("{id}.json")), f.to_string()).unwrap();
        }
        let path = squash(&dir, &dir, "project", "0001_a", "0002_b").unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let tables = v["state"]["tables"].as_object().unwrap();
        assert!(
            tables.contains_key("sq_hand") && tables.contains_key("sq_own"),
            "{v:#}"
        );
    }
}
