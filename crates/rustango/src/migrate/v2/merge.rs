//! `make --merge` and `make --rebase` (4.5): two leaves of one app become
//! one, through a merge node when the branches commute, or by moving one
//! leaf on top of the other.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::load::{load_file, Loaded};
use super::state::Target;
use super::{Code, LoadError};

fn err(code: Code, at: impl Into<String>, msg: impl Into<String>) -> LoadError {
    LoadError::new(code, at, msg)
}

/// The folder's files as the loader's graph has them (replaced files out,
/// names of replaced ids remapped), and the next free index on disk.
fn graph_files(folder: &Path) -> Result<(Vec<Loaded>, u32), LoadError> {
    let files = folder_files(folder)?;
    let next = next_index(&files);
    let mut p = super::load::Project {
        files,
        ..Default::default()
    };
    super::load::remap_replaced(&mut p);
    Ok((p.files, next))
}

/// The folder's files, read one by one (the project does not load with
/// two leaves).
fn folder_files(folder: &Path) -> Result<Vec<Loaded>, LoadError> {
    let at = folder.display().to_string();
    let mut paths: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(|e| err(Code::Io, &at, e.to_string()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|p| {
            let text = std::fs::read_to_string(p)
                .map_err(|e| err(Code::Io, p.display().to_string(), e.to_string()))?;
            load_file(p, &text)
        })
        .collect()
}

/// Each target's leaves in the folder: files no other file names as parent.
fn leaves(files: &[Loaded]) -> BTreeMap<Target, Vec<&Loaded>> {
    let mut out: BTreeMap<Target, Vec<&Loaded>> = BTreeMap::new();
    for f in files {
        let child = files.iter().any(|o| {
            o.file.target == f.file.target && o.file.parents.iter().any(|p| *p == f.file.id)
        });
        if !child {
            out.entry(f.file.target).or_default().push(f);
        }
    }
    out
}

fn next_index(files: &[Loaded]) -> u32 {
    files
        .iter()
        .filter_map(|f| crate::migrate::file::extract_index(&f.file.id))
        .max()
        .map_or(1, |n| n + 1)
}

fn write(path: &Path, body: &Value) -> Result<(), LoadError> {
    let text = format!("{}\n", serde_json::to_string_pretty(body).expect("json"));
    std::fs::write(path, text).map_err(|e| err(Code::Io, path.display().to_string(), e.to_string()))
}

/// Write `<n>_merge.json` over the folder's two (or more) leaves of one
/// target, then load the project: branches that do not commute remove it
/// and refuse, both ops named.
///
/// # Errors
/// Fewer than two leaves, a load error, or [`Code::Conflict`].
pub(crate) fn merge(dir: &Path, folder: &Path) -> Result<PathBuf, LoadError> {
    crate::migrate::library::refuse_marked(folder)?;
    let (files, next) = graph_files(folder)?;
    let all = leaves(&files);
    let Some((target, ls)) = all.iter().find(|(_, l)| l.len() > 1) else {
        return Err(err(
            Code::Graph,
            folder.display().to_string(),
            "nothing to merge: every target has one leaf",
        ));
    };
    let id = format!("{next:04}_merge");
    let path = folder.join(format!("{id}.json"));
    let mut parents: Vec<&str> = ls.iter().map(|l| l.file.id.as_str()).collect();
    parents.sort_unstable();
    let mut body = serde_json::json!({
        "engine": 2, "id": id, "app": ls[0].file.app,
        "target": target.as_str(), "parents": parents, "operations": [],
    });
    if let Some(db) = &ls[0].file.database {
        body["database"] = db.as_str().into();
    }
    super::format::stamp(&mut body, &path.display().to_string())?;
    write(&path, &body)?;
    if let Err(e) = super::load::load_project(dir) {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

/// Migration `id` of `folder`, as `rebase` finds it (its app and database
/// say which ledger to check).
///
/// # Errors
/// No such file, or one that does not load.
pub(crate) fn leaf_file(folder: &Path, id: &str) -> Result<Loaded, LoadError> {
    crate::migrate::library::refuse_marked(folder)?;
    let (files, _) = graph_files(folder)?;
    find_id(&files, folder, id).cloned()
}

fn find_id<'f>(files: &'f [Loaded], folder: &Path, id: &str) -> Result<&'f Loaded, LoadError> {
    files.iter().find(|f| f.file.id == id).ok_or_else(|| {
        err(
            Code::Graph,
            folder.display().to_string(),
            format!("no migration `{id}` here"),
        )
    })
}

/// Move leaf `id` on top of the folder's other leaf: renumbered to the
/// next index, its parents reset. Refused when `applied` says a database
/// ran it or `shared` says it is on a remote branch, unless `force`.
///
/// # Errors
/// Not a leaf, not exactly two leaves, a refusal, or a load error.
pub(crate) fn rebase(
    dir: &Path,
    folder: &Path,
    id: &str,
    applied: bool,
    shared: bool,
    force: bool,
) -> Result<PathBuf, LoadError> {
    crate::migrate::library::refuse_marked(folder)?;
    let (files, next) = graph_files(folder)?;
    let all = leaves(&files);
    let mine = find_id(&files, folder, id)?;
    let ls = all.get(&mine.file.target).cloned().unwrap_or_default();
    if !ls.iter().any(|l| l.file.id == id) || ls.len() != 2 {
        return Err(err(
            Code::Graph,
            &mine.at,
            "rebase moves one of exactly two leaves of a target",
        ));
    }
    if !force && (applied || shared) {
        let why = if applied {
            "a database already ran it"
        } else {
            "it is on a remote branch"
        };
        return Err(err(
            Code::State,
            &mine.at,
            format!("`{id}` cannot be rebased: {why}; pass --force if every copy is yours"),
        ));
    }
    let onto = ls.iter().find(|l| l.file.id != id).expect("two leaves");
    let slug = id.split_once('_').map_or(id, |(_, s)| s);
    let new_id = format!("{next:04}_{slug}");
    let original =
        std::fs::read_to_string(&mine.path).map_err(|e| err(Code::Io, &mine.at, e.to_string()))?;
    let mut body: Value =
        serde_json::from_str(&original).map_err(|e| err(Code::File, &mine.at, e.to_string()))?;
    body["id"] = Value::String(new_id.clone());
    body["parents"] = serde_json::json!([onto.file.id]);
    let path = folder.join(format!("{new_id}.json"));
    // The original steps aside (not loaded), and goes only once the moved
    // project loads and replays: a bad rebase never loses the file.
    let old = mine.path.clone();
    let aside = old.with_extension("json.rebase");
    std::fs::rename(&old, &aside).map_err(|e| err(Code::Io, &mine.at, e.to_string()))?;
    let moved = super::load::load_project(dir)
        .and_then(|p| super::load::replay(&p))
        .and_then(|r| {
            let state = r.states.get(&mine.file.target).cloned().unwrap_or_default();
            rebase_ops(&mut body, state, mine.file.target, &mine.at);
            write(&path, &body)?;
            super::load::load_project(dir).and_then(|p| super::load::replay(&p))
        });
    if let Err(e) = moved {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::rename(&aside, &old);
        return Err(err(
            e.code,
            e.at,
            format!(
                "{}; `{id}` does not replay on top of `{}`: delete it and run `manage dbmigrate \
                 make` again to write the change from there",
                e.msg, onto.file.id
            ),
        ));
    }
    std::fs::remove_file(&aside).map_err(|e| err(Code::Io, &mine.at, e.to_string()))?;
    Ok(path)
}

/// Take each `from` of the moved ops from `state`, the new parent's: an
/// alter the other branch made already drops out (4.5).
fn rebase_ops(body: &mut Value, mut state: super::state::State, target: Target, at: &str) {
    let ctx = super::replay::Ctx {
        target,
        registry: None,
    };
    let Some(ops) = body["operations"].as_array_mut() else {
        return;
    };
    let mut kept = Vec::new();
    let mut created = super::replay::Created::default();
    let mut live = true;
    for (i, mut o) in std::mem::take(ops).into_iter().enumerate() {
        let table = state.tables.get(o["table"].as_str().unwrap_or_default());
        match (live, o["op"].as_str(), table) {
            (true, Some("alter_column"), Some(t)) => {
                if let (Some(c), Some(ch)) = (
                    t.column(o["column"].as_str().unwrap_or_default()),
                    o["changes"].as_object_mut(),
                ) {
                    for (k, from) in super::make::alterable(c) {
                        if let Some(change) = ch.get_mut(k) {
                            change["from"] = from;
                        }
                    }
                    ch.retain(|_, c| c["from"] != c["to"]);
                    if ch.is_empty() {
                        continue;
                    }
                }
            }
            (true, Some("alter_table_comment"), Some(t)) => {
                o["from"] = serde_json::json!(t.comment);
            }
            _ => {}
        }
        // Past an op that does not replay, the rest stays as written.
        live = live
            && super::make::decode_one(&o, &format!("{at}#/operations/{i}"))
                .and_then(|op| super::replay::apply(&mut state, &op, at, &ctx, &mut created))
                .is_ok();
        kept.push(o);
    }
    *ops = kept;
}

/// Whether git knows `path` on a remote branch; `false` without git.
pub(crate) fn on_remote_branch(path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["log", "--remotes", "--oneline", "-1", "--"])
        .arg(path)
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn put(dir: &Path, id: &str, parents: &[&str], table: &str) {
        let body = json!({"engine": 2, "format": 1, "id": id, "app": "project",
            "target": "tenant", "parents": parents, "operations": [{"op": "create_table", "v": 1,
            "table": {"name": table, "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}}]});
        write(&dir.join(format!("{id}.json")), &body).unwrap();
    }

    fn put_alter(dir: &Path, id: &str, parents: &[&str], from: u32, to: u32) {
        let body = json!({"engine": 2, "format": 1, "id": id, "app": "project",
            "target": "tenant", "parents": parents, "operations": [{"op": "alter_column",
            "v": 1, "table": "t", "column": "color",
            "changes": {"max_length": {"from": from, "to": to}}}]});
        write(&dir.join(format!("{id}.json")), &body).unwrap();
    }

    /// Branches that alter one column do not commute: merge refuses and
    /// rebase moves one on top, its `from` taken from the new parent.
    #[test]
    fn rebase_moves_a_branch_that_does_not_commute() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let body = json!({"engine": 2, "format": 1, "id": "0001_t", "app": "project",
            "target": "tenant", "parents": [], "operations": [{"op": "create_table", "v": 1,
            "table": {"name": "t", "scope": "tenant", "fields": [
                {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
                {"column": "color", "ty": "string", "max_length": 30, "nullable": true}]}}]});
        write(&dir.join("0001_t.json"), &body).unwrap();
        put_alter(&dir, "0002_color40", &["0001_t"], 30, 40);
        put_alter(&dir, "0002_color50", &["0001_t"], 30, 50);
        assert_eq!(merge(&dir, &dir).unwrap_err().code, Code::Conflict);
        let moved = rebase(&dir, &dir, "0002_color50", false, false, false)
            .unwrap_or_else(|e| panic!("{e}"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&moved).unwrap()).unwrap();
        assert_eq!(v["parents"], json!(["0002_color40"]));
        assert_eq!(
            v["operations"][0]["changes"]["max_length"],
            json!({"from": 40, "to": 50})
        );
        let state = super::super::load::replay(&super::super::load::load_project(&dir).unwrap())
            .unwrap()
            .states
            .remove(&Target::Tenant)
            .unwrap();
        assert_eq!(
            state.tables["t"].column("color").unwrap().max_length,
            Some(50)
        );
    }

    /// After a squash the leaves are the loader's: the checkpoint and the
    /// replaced files kept on disk are not leaves, so rebase and merge work.
    #[test]
    fn rebase_and_merge_after_a_squash() {
        for to in ["0004_d", "0006_f"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("migrations");
            std::fs::create_dir_all(&dir).unwrap();
            let ids = ["0001_a", "0002_b", "0003_c", "0004_d", "0005_e", "0006_f"];
            let mut parent: Vec<&str> = Vec::new();
            for id in ids {
                put(&dir, id, &parent, &format!("t{id}"));
                parent = vec![id];
            }
            super::super::squash::squash(&dir, &dir, "project", "0001_a", to).unwrap();
            let tip = if to == "0006_f" {
                "0006_squash"
            } else {
                "0006_f"
            };
            put(&dir, "0007_a", &[tip], "t7a");
            put(&dir, "0007_b", &[tip], "t7b");
            let merged = merge(&dir, &dir).unwrap_or_else(|e| panic!("{to}: {e}"));
            let v: Value =
                serde_json::from_str(&std::fs::read_to_string(&merged).unwrap()).unwrap();
            assert_eq!(v["parents"], json!(["0007_a", "0007_b"]), "{to}");
            std::fs::remove_file(&merged).unwrap();
            rebase(&dir, &dir, "0007_b", false, false, false)
                .unwrap_or_else(|e| panic!("{to}: {e}"));
        }
    }
}
