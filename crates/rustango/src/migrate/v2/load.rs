//! The v2 project loader: folders → files → checksums → decoded files →
//! one ordered DAG per target, then replay with state hashes.

use crate::migrate::library::Marker;
use crate::migrate::{engine, file, library};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde_json::Value;

use super::checksum::checksum;
use super::format::{decode, File, Op};
use super::graph::{order, Node};
use super::json::JsonError;
use super::replay::{apply_file, Ctx};
use super::state::{HashMemo, State, Target};
use super::{Code, LoadError};
use crate::migrate::engine::{read_folder, FileEngine, ProjectEngine, RawFile};

/// The longest slug a file name may carry.
const MAX_SLUG: usize = 50;

/// One loaded file.
#[derive(Debug, Clone)]
pub(crate) struct Loaded {
    pub(crate) path: PathBuf,
    /// The path as errors print it.
    pub(crate) at: String,
    /// Checksum alg 1 of the raw file.
    pub(crate) checksum: String,
    /// The raw file in canonical form: what the ledger stores as `applied_body`.
    pub(crate) body: String,
    pub(crate) file: File,
}

/// A loaded project: its files and the canonical order of each target.
#[derive(Debug, Default)]
pub(crate) struct Project {
    pub(crate) files: Vec<Loaded>,
    pub(crate) order: BTreeMap<Target, Vec<usize>>,
    /// `(app, id)` a squash checkpoint replaces → that checkpoint's id
    /// (9.6). Their files, when still on disk, are not in `files`.
    pub(crate) replaced: BTreeMap<(String, String), String>,
    /// The replaced files still on disk (7.7), by `(app, id)`: a database
    /// that ran part of a squashed range runs the rest from them.
    pub(crate) kept: BTreeMap<(String, String), Loaded>,
    /// The `library.marker` of each library folder, checked against its files.
    pub(crate) libraries: Vec<Marker>,
}

/// Each target's final state, and the state hash before and after each file.
#[derive(Debug, Default)]
pub(crate) struct Replayed {
    pub(crate) states: BTreeMap<Target, State>,
    /// Per file index: `(state_before_hash, state_after_hash)`.
    #[cfg(test)]
    pub(crate) hashes: BTreeMap<usize, (String, String)>,
}

fn engine_error(e: &crate::migrate::MigrateError) -> LoadError {
    LoadError::new(Code::Engine, "project", e.to_string())
}

/// Load the engine v2 project around the migrations dir `dir`.
///
/// # Errors
/// [`Code::Engine`] for a v1 project or a v2 file in `system`,
/// [`Code::V1File`] for a v1 file in a v2 project, and every file and
/// graph error.
pub(crate) fn load_project(dir: &Path) -> Result<Project, LoadError> {
    engine::refuse_v2_in_system(dir).map_err(|e| engine_error(&e))?;
    let folders = file::project_migration_dirs(dir);
    let mut raw: Vec<(PathBuf, Vec<RawFile>)> = Vec::with_capacity(folders.len());
    for f in folders {
        let files = read_folder(&f)
            .map_err(|e| LoadError::new(Code::Io, f.display().to_string(), e.to_string()))?;
        raw.push((f, files));
    }
    let all: Vec<&RawFile> = raw.iter().flat_map(|(_, fs)| fs).collect();
    // A file that does not parse decides no engine: report it as it is.
    if let Some(f) = all.iter().find(|f| f.engine == FileEngine::Unparsable) {
        load_file(&f.path, &f.text)?;
    }
    match ProjectEngine::of_files(all.iter().copied()) {
        ProjectEngine::V1 if all.is_empty() => {}
        ProjectEngine::V1 => {
            return Err(LoadError::new(
                Code::Engine,
                dir.display().to_string(),
                "this project is on engine v1: use `manage migrate` and the other v1 commands, \
                 or run `manage dbmigrate adopt` to switch it to engine v2",
            ))
        }
        ProjectEngine::Mixed { v1, .. } => {
            return Err(LoadError::new(
                Code::V1File,
                v1[0].display().to_string(),
                format!(
                    "written for engine v1 after the switch: delete it and run `manage dbmigrate make` \
                     ({} v1 file(s): {})",
                    v1.len(),
                    engine::path_list(&v1)
                ),
            ))
        }
        _ => {}
    }
    let root = file::project_root_of(dir);
    let libraries = library::markers_of(root, &raw)?;
    load_folders(raw, libraries)
}

/// The framework's system apps this build runs (design items 20-23), as
/// a project of their own: their ledger is the system ledger.
///
/// # Errors
/// A shipped system file that does not load or order.
pub(crate) fn system_project() -> Result<Project, LoadError> {
    let files = super::system::files()?;
    let order = order_targets(&files)?;
    Ok(Project {
        files,
        order,
        ..Project::default()
    })
}

/// Load `embed_migrations!` folders (`(stem, text)` each), one app per
/// folder as on disk.
///
/// # Errors
/// [`Code::Engine`] when an entry is not engine v2, and every file and
/// graph error.
pub(crate) fn load_embedded(folders: &[&[(&str, &str)]]) -> Result<Project, LoadError> {
    let mut raw = Vec::with_capacity(folders.len());
    for (i, entries) in folders.iter().enumerate() {
        let folder = PathBuf::from(format!("embedded/{i}"));
        let mut files = Vec::with_capacity(entries.len());
        for (stem, text) in *entries {
            let path = folder.join(format!("{stem}.json"));
            let engine = FileEngine::of(text);
            if engine != FileEngine::V2 {
                if engine == FileEngine::Unparsable {
                    load_file(&path, text)?;
                }
                return Err(LoadError::new(
                    Code::Engine,
                    path.display().to_string(),
                    "an engine v1 migration: embedded engine v2 migrations are all v2",
                ));
            }
            files.push(RawFile {
                path,
                text: (*text).to_owned(),
                engine,
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        raw.push((folder, files));
    }
    load_folders(raw, Vec::new()).map_err(|mut e| {
        if e.code == Code::AppLabel {
            e.msg.push_str(
                "; embed each app folder with its own `embed_migrations!` and pass them all",
            );
        }
        e
    })
}

/// Load already-read v2 folders: one app label per folder, then the graphs.
fn load_folders(
    raw: Vec<(PathBuf, Vec<RawFile>)>,
    libraries: Vec<Marker>,
) -> Result<Project, LoadError> {
    let mut project = Project {
        libraries,
        ..Project::default()
    };
    let mut labels: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (folder, files) in raw {
        let mut label: Option<String> = None;
        for f in files {
            debug_assert_eq!(f.engine, FileEngine::V2);
            let loaded = load_file(&f.path, &f.text)?;
            match &label {
                None => {
                    if let Some(other) = labels.get(&loaded.file.app) {
                        return Err(LoadError::new(
                            Code::AppLabel,
                            loaded.at,
                            format!(
                                "app `{}` is also the label of {}; one label per folder",
                                loaded.file.app,
                                other.display()
                            ),
                        ));
                    }
                    labels.insert(loaded.file.app.clone(), folder.clone());
                    label = Some(loaded.file.app.clone());
                }
                Some(l) if *l != loaded.file.app => {
                    return Err(LoadError::new(
                        Code::AppLabel,
                        loaded.at,
                        format!("app `{}` in a folder labelled `{l}`", loaded.file.app),
                    ))
                }
                Some(_) => {}
            }
            project.files.push(loaded);
        }
    }
    refuse_foreign_writes(&project.files, &project.libraries)?;
    remap_replaced(&mut project);
    project.order = order_targets(&project.files)?;
    super::commute::refuse_conflicts(&project)?;
    Ok(project)
}

/// Framework tables belong to the system chain (design item 20): a project
/// file may name one through `extern_table` and write its rows, never
/// create, alter, drop or rename it. A library's tables belong to its app.
fn refuse_foreign_writes(files: &[Loaded], libraries: &[Marker]) -> Result<(), LoadError> {
    use crate::migrate::library::TableOwner;
    for l in files {
        let hit = written_tables(l)?
            .into_iter()
            .find(|(t, _)| TableOwner::is_framework(t));
        if let Some((t, at)) = hit {
            return Err(LoadError::new(
                Code::FrameworkTable,
                at,
                format!(
                    "`{t}` is a framework table: the framework's system chain owns it; \
                     declare it with `extern_table` instead"
                ),
            ));
        }
    }
    library::refuse_project_owned(files, libraries)
}

/// The app label of the flat `migrations/` folder.
pub(crate) const PROJECT_APP: &str = "project";

/// The migrations folder of `app` in the project around `dir`: the flat one
/// for [`PROJECT_APP`], unless an app folder of that name exists.
pub(crate) fn app_dir(dir: &Path, app: &str) -> PathBuf {
    let own = file::project_root_of(dir).join(app).join("migrations");
    if app == PROJECT_APP && !own.is_dir() {
        return dir.to_path_buf();
    }
    own
}

/// The number the next file of `files`' app takes. All its targets count:
/// an id is unique in the app.
pub(crate) fn next_index<'f>(files: impl IntoIterator<Item = &'f Loaded>) -> u32 {
    files
        .into_iter()
        .filter_map(|f| file::extract_index(&f.file.id))
        .max()
        .map_or(1, |n| n + 1)
}

/// Write `text` to `path`, a new file, making its folder.
///
/// # Errors
/// The file exists, or does not write.
pub(crate) fn create_file(path: &Path, text: &str) -> Result<(), LoadError> {
    use io::Write as _;
    let write = || {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        f.write_all(text.as_bytes())
    };
    write()
        .map_err(|e: io::Error| LoadError::new(Code::Io, path.display().to_string(), e.to_string()))
}

/// Tables an app's `files` own after the last of them, in order.
///
/// # Errors
/// A nested state that does not decode.
pub(crate) fn owned_tables<'f>(
    files: impl IntoIterator<Item = &'f Loaded>,
) -> Result<BTreeSet<String>, LoadError> {
    let mut out = BTreeSet::new();
    for f in files {
        if let Some(doc) = &f.file.state {
            out.extend(doc.tables.keys().cloned());
        }
        for env in &f.file.operations {
            for op in env.op.flat(&f.at)? {
                match &*op {
                    Op::CreateTable { table, .. } | Op::AdoptTable { table, .. } => {
                        out.insert(table.name.clone());
                    }
                    Op::DropTable { table, .. } => {
                        out.remove(table);
                    }
                    Op::RenameTable { from, to } => {
                        out.remove(from);
                        out.insert(to.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(out)
}

/// Each table an op of `l` creates, alters, drops or renames, with the op's
/// pointer. `extern_table` and data ops write no table.
pub(crate) fn written_tables(l: &Loaded) -> Result<Vec<(String, String)>, LoadError> {
    use super::commute::Key;
    let mut out = Vec::new();
    for (i, env) in l.file.operations.iter().enumerate() {
        if matches!(
            env.op,
            Op::ExternTable { .. } | Op::DataSql { .. } | Op::DataRust { .. }
        ) {
            continue;
        }
        let at = format!("{}#/operations/{i}", l.at);
        for k in super::commute::keys(&env.op, &at)?.writes {
            if let Key::Table(t) | Key::Column(t, _) = k {
                out.push((t, at.clone()));
            }
        }
    }
    Ok(out)
}

/// Squash checkpoints stand for the ids they replace, at load (9.6): the
/// replaced files leave the graph, and every `parents`, `depends_on` and
/// `requires` naming one names the checkpoint. An older squash checkpoint
/// whose files a newer one replaces is replaced by it too. `make --merge`
/// and `--rebase` read leaves through this too.
pub(crate) fn remap_replaced(project: &mut Project) {
    for l in &project.files {
        for id in &l.file.replaces {
            let k = (l.file.app.clone(), id.clone());
            // The widest checkpoint wins: it stands for the narrower one.
            let wider = project.replaced.get(&k).is_none_or(|c| {
                project
                    .files
                    .iter()
                    .find(|o| o.file.app == l.file.app && &o.file.id == c)
                    .is_none_or(|o| o.file.replaces.len() < l.file.replaces.len())
            });
            if wider {
                project.replaced.insert(k, l.file.id.clone());
            }
        }
    }
    for l in &project.files {
        if let Some(outer) = superseded_by(&project.files, &l.file) {
            project
                .replaced
                .insert((l.file.app.clone(), l.file.id.clone()), outer);
        }
    }
    if project.replaced.is_empty() {
        return;
    }
    let replaced = &project.replaced;
    let (kept, files): (Vec<Loaded>, Vec<Loaded>) = std::mem::take(&mut project.files)
        .into_iter()
        .partition(|l| replaced.contains_key(&(l.file.app.clone(), l.file.id.clone())));
    project.files = files;
    project.kept = kept
        .into_iter()
        .map(|l| ((l.file.app.clone(), l.file.id.clone()), l))
        .collect();
    // Each checkpoint's target, and the ids still in each target's graph.
    let target_of: BTreeMap<(String, String), Target> = project
        .files
        .iter()
        .map(|l| ((l.file.app.clone(), l.file.id.clone()), l.file.target))
        .collect();
    let live: BTreeSet<(Target, String)> = project
        .files
        .iter()
        .map(|l| (l.file.target, l.file.id.clone()))
        .collect();
    let to = |app: &str, id: &str| replaced.get(&(app.to_owned(), id.to_owned())).cloned();
    for l in &mut project.files {
        let app = l.file.app.clone();
        let mut parents: Vec<String> = Vec::new();
        for p in &l.file.parents {
            let p = to(&app, p).unwrap_or_else(|| p.clone());
            if !parents.contains(&p) {
                parents.push(p);
            }
        }
        l.file.parents = parents;
        for (a, d) in &mut l.file.depends_on {
            if let Some(c) = to(a, d) {
                *d = c;
            }
        }
        for r in &mut l.file.requires {
            if let Some(c) = required_checkpoint(r, replaced, &target_of, &live) {
                *r = c;
            }
        }
    }
}

/// The checkpoint a `requires` (`<side>:<app>:<id>` or `<side>:<id>`)
/// names once its id is squashed: the same app's on the side's target. A
/// bare id another file of that target still has, or two squashes match,
/// stays as written.
fn required_checkpoint(
    r: &str,
    replaced: &BTreeMap<(String, String), String>,
    target_of: &BTreeMap<(String, String), Target>,
    live: &BTreeSet<(Target, String)>,
) -> Option<String> {
    let (side, rest) = r.split_once(':')?;
    let target = match side {
        "registry" => Target::Registry,
        "tenants" => Target::Tenant,
        _ => return None,
    };
    let (app, id) = match rest.split_once(':') {
        Some((a, i)) => (Some(a), i),
        None if live.contains(&(target, rest.to_owned())) => return None,
        None => (None, rest),
    };
    let hits: BTreeSet<(&str, &str)> = replaced
        .iter()
        .filter(|((a, rid), c)| {
            rid == id
                && app.is_none_or(|x| x == a)
                && target_of.get(&(a.clone(), (*c).clone())) == Some(&target)
        })
        .map(|((a, _), c)| (a.as_str(), c.as_str()))
        .collect();
    match hits.into_iter().collect::<Vec<_>>()[..] {
        [(a, c)] => Some(format!("{side}:{a}:{c}")),
        _ => None,
    }
}

/// The squash checkpoint that replaces every file `c` replaces, when `c`
/// is an older squash checkpoint of the same app.
pub(crate) fn superseded_by(files: &[Loaded], c: &File) -> Option<String> {
    if c.replaces.is_empty() {
        return None;
    }
    files
        .iter()
        .find(|o| {
            o.file.app == c.app
                && o.file.id != c.id
                && o.file.replaces.len() > c.replaces.len()
                && c.replaces.iter().all(|r| o.file.replaces.contains(r))
        })
        .map(|o| o.file.id.clone())
}

/// One DAG per target, each in canonical order. An app's `database` files
/// name one database, so each database's chain is its apps' files.
fn order_targets(files: &[Loaded]) -> Result<BTreeMap<Target, Vec<usize>>, LoadError> {
    let mut db_of: BTreeMap<&str, &str> = BTreeMap::new();
    for l in files.iter().filter(|l| l.file.target == Target::Database) {
        let db = l.file.database.as_deref().unwrap_or_default();
        if let Some(other) = db_of.insert(&l.file.app, db).filter(|o| *o != db) {
            return Err(LoadError::new(
                Code::File,
                format!("{}#/database", l.at),
                format!(
                    "app `{}` runs on database `{other}` and `{db}`; one database per app",
                    l.file.app
                ),
            ));
        }
    }
    let mut out = BTreeMap::new();
    for target in [
        Target::EveryDatabase,
        Target::Registry,
        Target::Tenant,
        Target::Database,
    ] {
        let idx: Vec<usize> = (0..files.len())
            .filter(|&i| files[i].file.target == target)
            .collect();
        if idx.is_empty() {
            continue;
        }
        let nodes: Vec<Node<'_>> = idx
            .iter()
            .map(|&i| {
                let f = &files[i].file;
                Node {
                    app: &f.app,
                    id: &f.id,
                    target,
                    parents: &f.parents,
                    depends_on: &f.depends_on,
                    at: &files[i].at,
                }
            })
            .collect();
        let sorted = order(&nodes)?;
        out.insert(target, sorted.into_iter().map(|k| idx[k]).collect());
    }
    alias_order(files)?;
    Ok(out)
}

/// Load one file: its name, checksum and content.
///
/// # Errors
/// [`Code::Name`], [`Code::File`], [`Code::NotInteger`], [`Code::Newer`],
/// [`Code::NotEnabled`], [`Code::Checkpoint`].
pub(crate) fn load_file(path: &Path, text: &str) -> Result<Loaded, LoadError> {
    let at = path.display().to_string();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| LoadError::new(Code::Name, &at, "the file name is not UTF-8"))?;
    check_name(stem, &at)?;
    let raw: Value = super::json::parse(text).map_err(|e| match e {
        JsonError::Syntax(msg) => LoadError::new(Code::File, &at, msg),
        JsonError::Duplicate { pointer } => LoadError::new(
            Code::File,
            format!("{at}#{pointer}"),
            "this key is written twice in one object",
        ),
    })?;
    let checksum = checksum(&raw).map_err(|e| {
        LoadError::new(
            Code::NotInteger,
            format!("{at}#{}", e.pointer),
            "numbers must be integers; write decimals as strings",
        )
    })?;
    let file = decode(&raw, &at)?;
    if file.id != stem {
        return Err(LoadError::new(
            Code::Name,
            format!("{at}#/id"),
            format!("`id` is `{}` but the file stem is `{stem}`", file.id),
        ));
    }
    if let (Some(base), Some(doc)) = (&file.base, &file.state) {
        let hash = State::from_doc(doc.clone()).hash(&mut HashMemo::default());
        if hash != base.state_sha256 {
            return Err(LoadError::new(
                Code::Checkpoint,
                format!("{at}#/base/state_sha256"),
                format!("the state hashes to {hash}; the checkpoint was edited"),
            ));
        }
    }
    let body = super::checksum::canonical(&raw).expect("checked for integers above");
    Ok(Loaded {
        path: path.to_path_buf(),
        at,
        checksum,
        body,
        file,
    })
}

/// `<NNNN>_<slug>`: four or more digits, a lowercase slug of at most 50
/// bytes, never `auto`.
pub(crate) fn check_name(stem: &str, at: &str) -> Result<(), LoadError> {
    let bad = |why: &str| {
        Err(LoadError::new(
            Code::Name,
            at,
            format!("`{stem}`: {why}; name files `<NNNN>_<slug>.json`"),
        ))
    };
    let Some((num, slug)) = stem.split_once('_') else {
        return bad("no `_` after the number");
    };
    if num.len() < 4 || !num.bytes().all(|b| b.is_ascii_digit()) {
        return bad("the number has fewer than four digits");
    }
    if slug.is_empty()
        || slug.len() > MAX_SLUG
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return bad("the slug must be 1 to 50 of a-z, 0-9 and _");
    }
    if slug == "auto" {
        return bad("the slug is never `auto`");
    }
    Ok(())
}

/// Replay each target in canonical order, registry first, hashing state
/// before and after each file.
///
/// # Errors
/// The first op that does not replay.
pub(crate) fn replay(project: &Project) -> Result<Replayed, LoadError> {
    #[cfg(not(test))]
    let states = replay_with(project, |_, _, _| {})?;
    #[cfg(test)]
    let (states, hashes) = {
        let mut memo = HashMemo::default();
        let mut hashes = BTreeMap::new();
        let mut last: BTreeMap<(Target, Option<&str>), String> = BTreeMap::new();
        let empty = State::default().hash(&mut memo);
        let states = replay_with(project, |target, i, after| {
            let chain = (target, project.files[i].file.database.as_deref());
            let prev = last.get(&chain).cloned().unwrap_or_else(|| empty.clone());
            let now = after.hash(&mut memo);
            hashes.insert(i, (prev, now.clone()));
            last.insert(chain, now);
        })?;
        (states, hashes)
    };
    Ok(Replayed {
        states,
        #[cfg(test)]
        hashes,
    })
}

/// Replay each target in canonical order, registry first; `each` sees the
/// state after every file.
///
/// # Errors
/// The first op that does not replay.
pub(crate) fn replay_with(
    project: &Project,
    mut each: impl FnMut(Target, usize, &State),
) -> Result<BTreeMap<Target, State>, LoadError> {
    walk_chains(project, |target, i, state, ctx| {
        let f = &project.files[i];
        apply_file(state, &f.file, &f.at, ctx)?;
        each(target, i, state);
        Ok(())
    })
}

/// Walk each target's chain in canonical order, registry first, with one
/// state per configured database: `step` moves `state` over file `i`.
///
/// # Errors
/// The first error `step` returns.
pub(crate) fn walk_chains(
    project: &Project,
    mut step: impl FnMut(Target, usize, &mut State, &Ctx<'_>) -> Result<(), LoadError>,
) -> Result<BTreeMap<Target, State>, LoadError> {
    let mut states: BTreeMap<Target, State> = BTreeMap::new();
    for (&target, idx) in &project.order {
        // Each configured database has a state of its own.
        let mut by_db: BTreeMap<Option<&str>, State> = BTreeMap::new();
        for &i in idx {
            let ctx = Ctx {
                target,
                registry: states.get(&Target::Registry),
            };
            let f = &project.files[i];
            let state = by_db.entry(f.file.database.as_deref()).or_default();
            step(target, i, state, &ctx)?;
        }
        if let Some((_, state)) = by_db.pop_last() {
            states.insert(target, state);
        }
    }
    Ok(states)
}

/// The files of `target`'s chain that run on configured database `db`
/// (`None` for the other targets), in canonical order.
pub(crate) fn chain<'p>(
    project: &'p Project,
    target: Target,
    db: Option<&'p str>,
) -> impl Iterator<Item = usize> + 'p {
    project
        .order
        .get(&target)
        .into_iter()
        .flatten()
        .copied()
        .filter(move |&i| project.files[i].file.database.as_deref() == db)
}

/// The configured databases `database` files name, each once, a database
/// before every one with a file that `depends_on` a file of it.
///
/// # Errors
/// As [`alias_order`].
pub(crate) fn databases(project: &Project) -> Result<Vec<&str>, LoadError> {
    alias_order(&project.files)
}

/// Each configured database runs its chain once, so the databases order
/// by their files' cross-database `depends_on`; ties by name.
///
/// # Errors
/// [`Code::Graph`]: databases that depend on each other (one would have to
/// run, then the other, then the first again).
fn alias_order(files: &[Loaded]) -> Result<Vec<&str>, LoadError> {
    let by_key: std::collections::HashMap<(&str, &str), &Loaded> = files
        .iter()
        .map(|l| ((l.file.app.as_str(), l.file.id.as_str()), l))
        .collect();
    // Database -> each database it needs first, with one file pair that says so.
    let mut needs: BTreeMap<&str, BTreeMap<&str, (&Loaded, &Loaded)>> = BTreeMap::new();
    for l in files.iter().filter(|l| l.file.target == Target::Database) {
        let here = l.file.database.as_deref().unwrap_or_default();
        let mine = needs.entry(here).or_default();
        for (a, id) in &l.file.depends_on {
            let Some(dep) = by_key.get(&(a.as_str(), id.as_str())) else {
                continue;
            };
            if let Some(there) = dep.file.database.as_deref().filter(|d| *d != here) {
                mine.entry(there).or_insert((l, dep));
            }
        }
    }
    let mut out: Vec<&str> = Vec::with_capacity(needs.len());
    while out.len() < needs.len() {
        let next = needs
            .iter()
            .find(|(db, first)| !out.contains(db) && first.keys().all(|d| out.contains(d)))
            .map(|(db, _)| *db);
        if let Some(db) = next {
            out.push(db);
            continue;
        }
        // No database is ready: walk what is left until one repeats.
        let mut path: Vec<&str> = vec![needs
            .keys()
            .find(|db| !out.contains(db))
            .copied()
            .unwrap_or_default()];
        loop {
            let last = path[path.len() - 1];
            let dep = needs[last]
                .keys()
                .find(|d| !out.contains(d))
                .copied()
                .unwrap_or_default();
            if let Some(start) = path.iter().position(|d| *d == dep) {
                path.drain(..start);
                path.push(dep);
                break;
            }
            path.push(dep);
        }
        let why: Vec<String> = path
            .windows(2)
            .map(|w| {
                let (l, dep) = needs[w[0]][w[1]];
                format!(
                    "`{}:{}` (database `{}`) depends on `{}:{}` (database `{}`)",
                    l.file.app, l.file.id, w[0], dep.file.app, dep.file.id, w[1]
                )
            })
            .collect();
        let (l, _) = needs[path[0]][path[1]];
        return Err(LoadError::new(
            Code::Graph,
            &l.at,
            format!(
                "databases {} depend on each other: {}. Each database runs its files once, \
                 so no order works; move one of these files so the dependency goes one way",
                path[..path.len() - 1]
                    .iter()
                    .map(|d| format!("`{d}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
                why.join("; ")
            ),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn write(dir: &Path, name: &str, v: &Value) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("{name}.json")), v.to_string()).unwrap();
    }

    fn file(app: &str, id: &str, parents: &[&str], ops: Value) -> Value {
        json!({"engine": 2, "format": 1, "id": id, "app": app, "parents": parents,
               "target": "tenant", "operations": ops})
    }

    fn table(name: &str) -> Value {
        json!({"op": "create_table", "v": 1, "table": {"name": name, "scope": "tenant",
            "fields": [{"column": "id", "ty": "i64", "primary_key": true, "nullable": false}]}})
    }

    #[test]
    fn a_project_loads_and_replays() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        write(
            &dir,
            "0001_a",
            &file("project", "0001_a", &[], json!([table("a")])),
        );
        write(
            &dir,
            "0002_b",
            &file("project", "0002_b", &["0001_a"], json!([table("b")])),
        );
        let blog = tmp.path().join("blog/migrations");
        let mut post = file("blog", "0001_post", &[], json!([table("post")]));
        post["depends_on"] = json!(["project:0002_b"]);
        write(&blog, "0001_post", &post);
        // A v1 system chain beside it does not decide the engine.
        write(
            &tmp.path().join("system/migrations"),
            "0001_s",
            &json!({"name": "0001_s", "created_at": "", "snapshot": {"tables": []}, "forward": []}),
        );
        let p = load_project(&dir).unwrap();
        let order: Vec<&str> = p.order[&Target::Tenant]
            .iter()
            .map(|&i| p.files[i].file.id.as_str())
            .collect();
        assert_eq!(order, ["0001_a", "0002_b", "0001_post"]);
        assert!(p
            .files
            .iter()
            .all(|f| f.path.extension().is_some_and(|e| e == "json")));
        let r = replay(&p).unwrap();
        let tables: Vec<&str> = r.states[&Target::Tenant]
            .tables
            .keys()
            .map(|k| &**k)
            .collect();
        assert_eq!(tables, ["a", "b", "post"]);
        // Each file's before-hash is the previous file's after-hash.
        let (_, after_a) = &r.hashes[&p.order[&Target::Tenant][0]];
        let (before_b, _) = &r.hashes[&p.order[&Target::Tenant][1]];
        assert_eq!(after_a, before_b);
    }

    #[test]
    fn engine_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        // Empty: a project born on v2.
        assert!(load_project(&dir).unwrap().files.is_empty());
        let v1 = json!({"name": "0001_old", "created_at": "", "snapshot": {"tables": []},
                        "forward": []});
        write(&dir, "0001_old", &v1);
        assert_eq!(
            load_project(&dir).unwrap_err().code,
            Code::Engine,
            "v1 project"
        );
        write(&dir, "0002_a", &file("project", "0002_a", &[], json!([])));
        let e = load_project(&dir).unwrap_err();
        assert_eq!(e.code, Code::V1File);
        assert!(
            e.msg.contains("written for engine v1 after the switch"),
            "{e}"
        );
        fs::remove_file(dir.join("0001_old.json")).unwrap();
        // A v2 file with a typo is a parse error, not "delete it" or "adopt".
        fs::write(dir.join("0003_typo.json"), r#"{"engine": 2, "format": 1,}"#).unwrap();
        let e = load_project(&dir).unwrap_err();
        assert_eq!(e.code, Code::File, "{e}");
        assert!(e.at.ends_with("0003_typo.json"), "{e}");
        // Alone it is still a parse error, not "this project is on engine v1".
        fs::rename(dir.join("0002_a.json"), tmp.path().join("aside.json")).unwrap();
        assert_eq!(load_project(&dir).unwrap_err().code, Code::File);
        fs::rename(tmp.path().join("aside.json"), dir.join("0002_a.json")).unwrap();
        fs::remove_file(dir.join("0003_typo.json")).unwrap();
        write(
            &tmp.path().join("system/migrations"),
            "0001_s",
            &file("project", "0001_s", &[], json!([])),
        );
        assert_eq!(
            load_project(&dir).unwrap_err().code,
            Code::Engine,
            "v2 in system"
        );
    }

    #[test]
    fn names_and_labels() {
        let ok = file("project", "0001_add_bio", &[], json!([]));
        for (name, code) in [
            ("001_add_bio", Code::Name),
            ("0001_auto", Code::Name),
            ("0001_Add", Code::Name),
            ("0001", Code::Name),
        ] {
            let mut v = ok.clone();
            v["id"] = json!(name);
            let e = load_file(Path::new(&format!("{name}.json")), &v.to_string()).unwrap_err();
            assert_eq!(e.code, code, "{name}");
        }
        let e = load_file(Path::new("0002_other.json"), &ok.to_string()).unwrap_err();
        assert_eq!(e.code, Code::Name, "id differs from the stem");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        write(&dir, "0001_a", &file("project", "0001_a", &[], json!([])));
        write(&dir, "0002_b", &file("other", "0002_b", &[], json!([])));
        assert_eq!(load_project(&dir).unwrap_err().code, Code::AppLabel);
    }

    /// `every_database` and `database` files (design item 20): each target
    /// is a chain of its own, each configured database a state of its own.
    #[test]
    fn every_database_and_database_chains() {
        let on = |app: &str, id: &str, target: &str, db: Option<&str>, t: &str| {
            let mut v = file(app, id, &[], json!([table(t)]));
            v["target"] = json!(target);
            v["operations"][0]["table"]["scope"] = json!(target);
            if let Some(db) = db {
                v["database"] = json!(db);
            }
            v
        };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        write(
            &dir,
            "0001_marks",
            &on("project", "0001_marks", "every_database", None, "marks"),
        );
        write(
            &dir,
            "0002_a",
            &file("project", "0002_a", &[], json!([table("a")])),
        );
        // The same table name in two databases: separate states.
        let x = tmp.path().join("x/migrations");
        write(
            &x,
            "0001_t",
            &on("x", "0001_t", "database", Some("one"), "t"),
        );
        let y = tmp.path().join("y/migrations");
        write(
            &y,
            "0001_t",
            &on("y", "0001_t", "database", Some("two"), "t"),
        );
        let p = load_project(&dir).unwrap();
        let ids = |t: Target, db: Option<&str>| -> Vec<String> {
            chain(&p, t, db)
                .map(|i| format!("{}:{}", p.files[i].file.app, p.files[i].file.id))
                .collect()
        };
        assert_eq!(ids(Target::EveryDatabase, None), ["project:0001_marks"]);
        assert_eq!(ids(Target::Tenant, None), ["project:0002_a"]);
        assert_eq!(ids(Target::Database, Some("one")), ["x:0001_t"]);
        assert_eq!(ids(Target::Database, Some("two")), ["y:0001_t"]);
        let r = replay(&p).unwrap();
        let empty = State::default().hash(&mut HashMemo::default());
        for i in chain(&p, Target::Database, Some("two")) {
            assert_eq!(r.hashes[&i].0, empty, "a database's chain starts empty");
        }
        // Each rule, one file at a time.
        let bad = |v: Value, want: &str| {
            let e = load_file(Path::new("0003_z.json"), &v.to_string()).unwrap_err();
            assert!(e.msg.contains(want), "{e}");
        };
        bad(
            on("project", "0003_z", "database", None, "z"),
            "names the configured database",
        );
        let mut tenant_db = file("project", "0003_z", &[], json!([]));
        tenant_db["database"] = json!("one");
        bad(tenant_db, "belongs on a file with `target: \"database\"`");
        let mut req = on("project", "0003_z", "every_database", None, "z");
        req["requires"] = json!(["registry:0001_a"]);
        bad(req, "has no `requires`");
        let mut v2 = on("x", "0002_u", "database", Some("two"), "u");
        v2["parents"] = json!(["0001_t"]);
        write(&x, "0002_u", &v2);
        let e = load_project(&dir).unwrap_err();
        assert!(e.msg.contains("one database per app"), "{e}");
    }

    /// A key written twice is a load error, not "the last one wins".
    #[test]
    fn duplicate_keys_are_load_errors() {
        let text = r#"{"engine": 2, "format": 1, "id": "0001_a", "app": "project",
            "target": "tenant", "operations": [{"op": "add_check", "v": 1, "table": "t",
            "name": "c", "expr": "x > 0", "expr": "x > 1"}]}"#;
        let e = load_file(Path::new("0001_a.json"), text).unwrap_err();
        assert_eq!(e.code, Code::File);
        assert!(e.at.ends_with("0001_a.json#/operations/0/expr"), "{e}");
    }

    #[test]
    fn floats_are_load_errors() {
        let mut v = file("project", "0001_a", &[], json!([]));
        v["allow"] = json!([{"code": "x", "reason": "y", "n": 1.5}]);
        let e = load_file(Path::new("0001_a.json"), &v.to_string()).unwrap_err();
        assert_eq!(e.code, Code::NotInteger);
        assert!(e.at.ends_with("#/allow/0/n"), "{e}");
    }

    /// A `requires` naming a squashed id names that app's checkpoint on its
    /// target: `<app>:<id>` matches the app, and a bare id never matches
    /// another target's or another app's squash.
    #[test]
    fn requires_follow_a_squash_of_their_app_and_target() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("migrations");
        let reg = |id: &str, parents: &[&str]| {
            let mut v = file("project", id, parents, json!([]));
            v["target"] = json!("registry");
            v
        };
        write(&dir, "0001_initial", &reg("0001_initial", &[]));
        write(&dir, "0002_b", &reg("0002_b", &["0001_initial"]));
        let mut squash = reg("0002_squash", &[]);
        squash["kind"] = json!("checkpoint");
        squash["replaces"] = json!(["0001_initial", "0002_b"]);
        squash["state"] = json!({"tables": {}});
        write(&dir, "0002_squash", &squash);
        let blog = tmp.path().join("blog/migrations");
        let mut t = file("blog", "0001_initial", &[], json!([]));
        t["requires"] = json!(["registry:project:0002_b"]);
        write(&blog, "0001_initial", &t);
        let mut t2 = file("blog", "0002_c", &["0001_initial"], json!([]));
        t2["requires"] = json!(["registry:0002_b"]);
        write(&blog, "0002_c", &t2);
        let p = load_project(&dir).unwrap();
        let req = |id: &str| {
            p.files
                .iter()
                .find(|f| f.file.app == "blog" && f.file.id == id)
                .unwrap()
                .file
                .requires
                .clone()
        };
        assert_eq!(req("0001_initial"), ["registry:project:0002_squash"]);
        assert_eq!(req("0002_c"), ["registry:project:0002_squash"]);
        // blog squashing its own tenant `0001_initial` leaves a registry
        // `requires` of the same bare id alone.
        let other = tempfile::tempdir().unwrap();
        let dir = other.path().join("migrations");
        write(&dir, "0001_initial", &reg("0001_initial", &[]));
        let blog = other.path().join("blog/migrations");
        write(
            &blog,
            "0001_initial",
            &file("blog", "0001_initial", &[], json!([])),
        );
        let mut t = file("blog", "0002_d", &["0001_initial"], json!([]));
        t["requires"] = json!(["registry:0001_initial"]);
        write(&blog, "0002_d", &t);
        let mut squash = file("blog", "0002_squash", &[], json!([]));
        squash["kind"] = json!("checkpoint");
        squash["replaces"] = json!(["0001_initial", "0002_d"]);
        squash["state"] = json!({"tables": {}});
        let mut more = file("blog", "0003_e", &["0002_d"], json!([]));
        more["requires"] = json!(["registry:0001_initial"]);
        write(&blog, "0003_e", &more);
        write(&blog, "0002_squash", &squash);
        let p = load_project(&dir).unwrap();
        let e = p.files.iter().find(|f| f.file.id == "0003_e").unwrap();
        assert_eq!(e.file.requires, ["registry:0001_initial"]);
    }

    /// An edited adopt checkpoint is caught by its state hash.
    #[test]
    fn checkpoint_hash_is_verified() {
        let doc = super::super::state::StateDoc::default();
        let hash = State::from_doc(doc).hash(&mut HashMemo::default());
        let mut v = json!({"engine": 2, "format": 1, "kind": "checkpoint", "id": "0011_adopt",
            "app": "project", "target": "tenant", "operations": [],
            "base": {"legacy": "0010_x", "state_sha256": hash}, "state": {"tables": {}}});
        load_file(Path::new("0011_adopt.json"), &v.to_string()).unwrap();
        v["state"]["extensions"] = json!(["citext"]);
        let e = load_file(Path::new("0011_adopt.json"), &v.to_string()).unwrap_err();
        assert_eq!(e.code, Code::Checkpoint);
    }

    /// Aliases run one after another, each once: a dependency between two
    /// that goes both ways (`a`, then `b`, then `a` again) is refused at load.
    #[test]
    fn aliases_that_depend_on_each_other_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("migrations");
        fs::create_dir_all(&dir).unwrap();
        let db = |app: &str, id: &str, alias: &str, parents: &[&str], deps: &[&str]| {
            let mut v = file(app, id, parents, json!([]));
            v["target"] = json!("database");
            v["database"] = json!(alias);
            v["depends_on"] = json!(deps);
            v
        };
        let reports = root.path().join("reports/migrations");
        let archive = root.path().join("archive/migrations");
        write(
            &reports,
            "0001_a",
            &db("reports", "0001_a", "rep", &[], &[]),
        );
        write(
            &archive,
            "0001_b",
            &db("archive", "0001_b", "arc", &[], &["reports:0001_a"]),
        );
        load_project(&dir).unwrap();
        write(
            &reports,
            "0002_c",
            &db("reports", "0002_c", "rep", &["0001_a"], &["archive:0001_b"]),
        );
        let e = load_project(&dir).unwrap_err();
        assert_eq!(e.code, Code::Graph, "{e}");
        assert!(
            e.msg.contains("`arc`") && e.msg.contains("`rep`") && e.msg.contains("archive:0001_b"),
            "{e}"
        );
    }
}
