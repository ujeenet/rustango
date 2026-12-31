//! `adopt`, the offline part (9.2): one checkpoint per app folder and
//! target from the last engine v1 snapshot, then the v1 files go (git
//! keeps them).
//!
//! The state is written for one backend: defaults as engine v1 rendered
//! them there, and the names v1 left to that backend where it has them.
//! Names a backend never stores (an unnamed SQLite constraint) get v1's
//! PG spelling; the drift check matches those by shape.

use crate::core::ModelScope;
use crate::migrate::library::Marker;
use crate::migrate::make;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::state::{Backend, HashMemo, IndexDef, State, StateDoc};
use super::{load, Code, LoadError};
use crate::migrate::engine::ProjectEngine;
use crate::migrate::file::{self, Migration, MigrationScope, Operation};
use crate::migrate::snapshot::{SchemaSnapshot, TableSnapshot};

/// What `adopt` did.
#[derive(Debug, Default)]
pub(crate) struct AdoptReport {
    pub(crate) written: Vec<PathBuf>,
    pub(crate) removed: Vec<PathBuf>,
    /// v1 data ops and callbacks: they do not run on fresh installs after the switch.
    pub(crate) data_steps: Vec<String>,
}

fn err(code: Code, at: impl Into<String>, msg: impl Into<String>) -> LoadError {
    LoadError::new(code, at, msg)
}

/// Switch the engine v1 project around `dir` to engine v2 for backend `b`.
///
/// # Errors
/// Not a v1 project, two leaves, a tenant→registry FK, an op v2 does not
/// run yet (composite FKs, M2M, exclusions), or a checkpoint file that
/// exists already.
pub(crate) fn adopt(dir: &Path, b: Backend) -> Result<AdoptReport, LoadError> {
    let at = dir.display().to_string();
    let engine =
        ProjectEngine::of_project(dir).map_err(|e| err(Code::Engine, &at, e.to_string()))?;
    if engine != ProjectEngine::V1 {
        return Err(err(
            Code::Engine,
            &at,
            "only an engine v1 project can be adopted",
        ));
    }
    let mut planned: Vec<(PathBuf, Vec<PathBuf>, Value)> = Vec::new();
    let mut report = AdoptReport::default();
    // A library's tables stay out of every checkpoint: its own chain adopts them.
    let mut libraries = Vec::new();
    let mut folders = Vec::new();
    for folder in crate::migrate::file::project_migration_dirs(dir) {
        let fat = folder.join(crate::migrate::library::MARKER_FILE);
        match Marker::read(&folder)
            .map_err(|e| err(Code::File, fat.display().to_string(), e.to_string()))?
        {
            Some(m) => libraries.push(m),
            None => folders.push(folder),
        }
    }
    for folder in folders {
        let fat = folder.display().to_string();
        let migs = file::list_dir(&folder).map_err(|e| err(Code::File, &fat, e.to_string()))?;
        if migs.is_empty() {
            continue;
        }
        let app = app_label(file::project_root_of(dir), &folder);
        let next = migs
            .iter()
            .filter_map(|m| file::extract_index(&m.name))
            .max()
            .map_or(1, |n| n + 1);
        let v1_files: Vec<PathBuf> = migs
            .iter()
            .map(|m| folder.join(format!("{}.json", m.name)))
            .collect();
        for m in &migs {
            for op in &m.forward {
                match op {
                    Operation::Data(_) => report.data_steps.push(format!("{}: data op", m.name)),
                    Operation::Callback(c) => {
                        report
                            .data_steps
                            .push(format!("{}: callback `{}`", m.name, c.name));
                    }
                    Operation::Schema(_) => {}
                }
            }
        }
        let chain = |scope: MigrationScope| -> Vec<&Migration> {
            migs.iter().filter(|m| m.scope == scope).collect()
        };
        let registry = chain(MigrationScope::Registry);
        let mut bodies = Vec::new();
        if registry.is_empty() {
            // One chain: as engine v1 planned it, tenant-scoped models only.
            let prior: Vec<&Migration> = migs.iter().collect();
            make::refuse_branched(&prior).map_err(|e| err(Code::Graph, &fat, e.to_string()))?;
            let snapshot =
                make::legacy_baseline(&prior, &SchemaSnapshot::default(), ModelScope::Tenant);
            let id = format!("{next:04}_adopt");
            bodies.push((
                id.clone(),
                checkpoint(&snapshot, &prior, &id, &app, "tenant", b, &libraries, &fat)?,
            ));
        } else {
            // A tenancy folder: one checkpoint per target, each from its own chain.
            let reg_snap = make::legacy_chain_snapshot(&registry, &SchemaSnapshot::default());
            let tenant = chain(MigrationScope::Tenant);
            let ten_snap = make::legacy_chain_snapshot(&tenant, &SchemaSnapshot::default());
            refuse_tenant_fks(&ten_snap, &reg_snap, &fat)?;
            for (target, prior, snap) in [
                ("registry", &registry, &reg_snap),
                ("tenant", &tenant, &ten_snap),
            ] {
                if prior.is_empty() {
                    continue;
                }
                make::refuse_branched(prior).map_err(|e| err(Code::Graph, &fat, e.to_string()))?;
                let id = format!("{next:04}_adopt_{target}");
                bodies.push((
                    id.clone(),
                    checkpoint(snap, prior, &id, &app, target, b, &libraries, &fat)?,
                ));
            }
        }
        let mut first = true;
        for (id, body) in bodies {
            // The v1 files go once, with the folder's first checkpoint.
            let gone = if first { v1_files.clone() } else { Vec::new() };
            first = false;
            planned.push((folder.join(format!("{id}.json")), gone, body));
        }
    }
    if planned.is_empty() {
        return Err(err(Code::Engine, &at, "no engine v1 migrations to adopt"));
    }
    link_checkpoints(&mut planned, &libraries, &at)?;
    for (path, _, body) in &mut planned {
        super::format::stamp(body, &path.display().to_string())?;
    }
    // Every checkpoint is written before any v1 file goes.
    for (path, _, body) in &planned {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| err(Code::Io, path.display().to_string(), e.to_string()))?;
        let text = serde_json::to_string_pretty(body).expect("json");
        f.write_all(text.as_bytes())
            .map_err(|e| err(Code::Io, path.display().to_string(), e.to_string()))?;
        report.written.push(path.clone());
    }
    for (_, v1, _) in planned {
        for p in v1 {
            std::fs::remove_file(&p)
                .map_err(|e| err(Code::Io, p.display().to_string(), e.to_string()))?;
            report.removed.push(p);
        }
    }
    Ok(report)
}

/// Each checkpoint depends on the other apps' checkpoints (same target)
/// and the libraries' first files that own the tables its FKs point at: a
/// fresh install creates those first.
fn link_checkpoints(
    planned: &mut [(PathBuf, Vec<PathBuf>, Value)],
    libraries: &[Marker],
    at: &str,
) -> Result<(), LoadError> {
    let doc = |body: &Value| {
        serde_json::from_value::<StateDoc>(body["state"].clone())
            .map_err(|e| err(Code::File, at, e.to_string()))
    };
    // `(app, id, target, tables)`; `None` target: the library file that first
    // has the table, whatever its target.
    type Owner = (
        String,
        String,
        Option<String>,
        std::collections::BTreeSet<String>,
    );
    let mut owned: Vec<Owner> = planned
        .iter()
        .map(|(_, _, b)| {
            let s = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
            Ok((
                s("app"),
                s("id"),
                Some(s("target")),
                doc(b)?.tables.into_keys().collect(),
            ))
        })
        .collect::<Result<_, LoadError>>()?;
    owned.extend(libraries.iter().flat_map(|m| {
        m.tables
            .iter()
            .map(|(t, id)| (m.app.clone(), id.clone(), None, [t.clone()].into()))
    }));
    for (_, _, body) in planned.iter_mut() {
        let d = doc(body)?;
        let app = body["app"].as_str().unwrap_or_default().to_owned();
        let target = body["target"].as_str().unwrap_or_default().to_owned();
        let deps: Vec<(String, String)> = d
            .tables
            .values()
            .flat_map(|t| t.fks.iter().map(|fk| fk.to.clone()))
            .filter(|to| !d.tables.contains_key(to))
            .filter_map(|to| {
                owned
                    .iter()
                    .find(|(a, _, tg, tables)| {
                        *a != app
                            && tg.as_ref().is_none_or(|tg| *tg == target)
                            && tables.contains(&to)
                    })
                    .map(|(a, id, _, _)| (a.clone(), id.clone()))
            })
            .collect();
        super::squash::link_other_apps(body, &app, deps);
    }
    Ok(())
}

/// One checkpoint over `snap`, the state after `prior`'s last migration,
/// without the tables a library owns.
#[allow(clippy::too_many_arguments)]
fn checkpoint(
    snap: &SchemaSnapshot,
    prior: &[&Migration],
    id: &str,
    app: &str,
    target: &str,
    b: Backend,
    libraries: &[Marker],
    at: &str,
) -> Result<Value, LoadError> {
    use crate::migrate::library::TableOwner;
    // The v1 baseline folds framework tables to today's models; the ones
    // this chain touched come from its own last snapshot.
    let touched: Vec<TableSnapshot> = prior
        .last()
        .map(|m| {
            m.snapshot
                .tables
                .iter()
                .filter(|t| TableOwner::is_framework(&t.name))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let mut doc = state_of(snap, &touched, b, at)?;
    doc.tables
        .retain(|t, _| !matches!(TableOwner::of(t, libraries), TableOwner::Library(_)));
    if target == "registry" {
        for t in doc.tables.values_mut() {
            t.scope = super::state::Target::Registry;
        }
    }
    let hash = State::from_doc(doc.clone()).hash(&mut HashMemo::default());
    let legacy = prior.last().map_or("", |m| m.name.as_str());
    Ok(json!({
        "engine": 2, "kind": "checkpoint", "id": id, "app": app,
        "target": target, "parents": [],
        "base": {"legacy": legacy, "state_sha256": hash},
        "state": doc,
        "operations": [],
        "description": "Switched from engine v1. Rollback stops here.",
    }))
}

/// Decision 4: a tenant table with an FK to a registry table cannot be
/// adopted; every one is listed.
fn refuse_tenant_fks(
    tenant: &SchemaSnapshot,
    registry: &SchemaSnapshot,
    at: &str,
) -> Result<(), LoadError> {
    let is_registry = |t: &str| {
        registry.tables.iter().any(|r| r.name == t)
            || crate::core::ModelEntry::for_table(t)
                .is_some_and(|e| e.schema.scope == ModelScope::Registry)
    };
    let found: Vec<String> = tenant
        .tables
        .iter()
        .flat_map(|t| {
            t.fields.iter().filter_map(move |f| {
                let fk = f.fk.as_ref()?;
                is_registry(&fk.to).then(|| format!("{}.{} -> {}", t.name, f.column, fk.to))
            })
        })
        .collect();
    if found.is_empty() {
        return Ok(());
    }
    Err(err(
        Code::CrossTarget,
        at,
        format!(
            "tenant→registry FKs cannot cross to engine v2: {}; drop them in a v1 migration \
             first, then adopt",
            found.join(", ")
        ),
    ))
}

/// `project` for the flat `migrations/` (or a bare folder), else the app
/// folder's name (`<root>/<app>/migrations`).
pub(crate) fn app_label(root: &Path, folder: &Path) -> String {
    match folder.parent() {
        Some(parent) if parent != root && folder.file_name().is_some_and(|n| n == "migrations") => {
            parent
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(load::PROJECT_APP)
                .to_owned()
        }
        _ => load::PROJECT_APP.to_owned(),
    }
}

/// The v1 snapshot as v2 state for `b`: the models state, plus the index
/// MySQL added for an FK nothing covers, named after the FK.
fn state_of(
    snap: &SchemaSnapshot,
    touched: &[TableSnapshot],
    b: Backend,
    at: &str,
) -> Result<StateDoc, LoadError> {
    let mut doc = super::make::state_of(snap, &State::default(), &[b], at)?;
    // The system chain owns framework tables (design item 20): one a v1
    // chain touched is named as extern, never owned.
    for t in touched {
        let e = doc
            .externs
            .entry(t.name.clone())
            .or_insert_with(|| super::state::ExternTable {
                table: t.name.clone(),
                schema: None,
                columns: Vec::new(),
                unique_sets: Vec::new(),
                owner: super::state::ExternOwner::System,
            });
        for f in &t.fields {
            if !e.columns.iter().any(|c| c.name == f.column) {
                e.columns.push(super::state::ExternColumn {
                    name: f.column.clone(),
                    ty: f.ty.clone(),
                    unique: f.primary_key || f.unique,
                });
            }
        }
    }
    if b == Backend::Mysql {
        for t in doc.tables.values_mut() {
            for fk in t.fks.clone() {
                if !super::replay::covered(t, &fk.columns, None) {
                    t.indexes.push(IndexDef {
                        name: fk.name.clone(),
                        columns: fk.columns.clone(),
                        unique: false,
                        method: "btree".into(),
                        predicate: None,
                        include: Vec::new(),
                        skipped_on: Vec::new(),
                        constraint: false,
                    });
                }
            }
            t.indexes.sort_by(|a, b| a.name.cmp(&b.name));
        }
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MySQL adds its own index for a two-column FK when only the first
    /// column has one; the adopted state knows it.
    #[test]
    fn the_index_mysql_adds_for_a_composite_fk_is_known() {
        let col = |name: &str, pk: bool| {
            json!({"name": name, "column": name, "ty": "i64", "nullable": false,
                "primary_key": pk})
        };
        let snap: SchemaSnapshot = serde_json::from_value(json!({
            "tables": [
                {"name": "ad_a", "model": "AdA", "fields": [col("id", true), col("k", false)]},
                {"name": "ad_b", "model": "AdB",
                    "fields": [col("id", true), col("a_id", false), col("a_k", false)],
                    "composite_fks": [{"name": "ad_fk", "to": "ad_a", "from": ["a_id", "a_k"],
                        "on": ["id", "k"]}]}],
            "indexes": [
                {"name": "ad_a_key", "table": "ad_a", "columns": ["id", "k"], "unique": true},
                {"name": "ad_b_first", "table": "ad_b", "columns": ["a_id"], "unique": false}]}))
        .unwrap();
        let doc = state_of(&snap, &[], Backend::Mysql, "test").unwrap();
        let t = &doc.tables["ad_b"];
        let added = t.indexes.iter().find(|i| i.columns == ["a_id", "a_k"]);
        assert_eq!(added.map(|i| &i.name), Some(&t.fks[0].name), "{t:?}");
    }
}
