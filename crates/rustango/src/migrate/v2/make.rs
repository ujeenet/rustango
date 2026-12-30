//! makemigrations v2 (4.7): the models as state, the ops from the replayed
//! leaf to it, and a self-check that replaying the ops reaches it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use super::format::{Kind, Op};
use super::render::dialect;
use super::replay::Ctx;
use super::state::{
    fk_sorted, pg_object_name, Backend, CheckBody, CheckDef, ColumnDef, ExternColumn, ExternOwner,
    ExternTable, FkDef, IndexDef, OnDelete, State, StateDoc, TableState, Target,
};
use super::{Code, LoadError};
use crate::migrate::library::TableOwner;
use crate::migrate::snapshot::{FieldSnapshot, SchemaSnapshot, TableSnapshot};

fn err(code: Code, at: impl Into<String>, msg: impl Into<String>) -> LoadError {
    LoadError::new(code, at, msg)
}

/// What `make` writes for.
#[derive(Debug, Clone, Default)]
pub(crate) struct MakeOptions {
    /// The configured backends; every default must be one string on all.
    pub(crate) backends: Vec<Backend>,
    /// The slug after the number; derived from the ops when absent.
    pub(crate) name: Option<String>,
    /// `table.column` → constant written into existing rows by `add_column`.
    pub(crate) fills: BTreeMap<String, String>,
    /// Plan only: nothing is written (`make --check`).
    pub(crate) dry_run: bool,
    /// `--rename table.old:new`: `(table, old, new)`.
    pub(crate) renames: Vec<(String, String, String)>,
    /// `--rename old:new` (no dot): `(old table, new table)`.
    pub(crate) table_renames: Vec<(String, String)>,
    /// `--no-rename`: a drop and an add of one type are what they say.
    pub(crate) no_rename: bool,
    /// `--tenancy`: tenant models live apart from registry models, so an FK
    /// between them is refused (decision 4). Also on when the project has
    /// registry-target files.
    pub(crate) tenancy: bool,
    /// `--no-split`: contract ops stay in the one file (6.8).
    pub(crate) no_split: bool,
    /// Hidden `--adopt`: new tables are `adopt_table`, every FK inline, as
    /// a library's first file over tables an older release made.
    pub(crate) adopt: bool,
}

impl MakeOptions {
    /// The configured backends; PostgreSQL when none is.
    fn configured_backends(&self) -> Vec<Backend> {
        if self.backends.is_empty() {
            vec![Backend::Postgres]
        } else {
            self.backends.clone()
        }
    }
}

/// A contract op (6.8): a drop, a rename or move, NOT NULL on an existing column, or
/// a narrowing alter.
pub(crate) fn is_contract_op(op: &Op) -> bool {
    match op {
        Op::DropTable { .. }
        | Op::DropColumn { .. }
        | Op::DropIndex { .. }
        | Op::DropCheck { .. }
        | Op::DropFk { .. }
        | Op::DropCompositeFk { .. }
        | Op::RenameTable { .. }
        | Op::MoveTable { .. }
        | Op::RenameColumn { .. } => true,
        Op::AlterColumn { changes, .. } => {
            changes.nullable.as_ref().is_some_and(|n| n.from && !n.to)
                || super::preflight::narrows(op)
        }
        _ => false,
    }
}

/// The `(table, column)` of an `alter_column` that removes the default and
/// leaves NULL-ness alone.
pub(crate) fn drops_default(op: &Op) -> Option<(&str, &str)> {
    let Op::AlterColumn {
        table,
        column,
        changes,
        ..
    } = op
    else {
        return None;
    };
    let gone = |from: bool, to: bool| from && !to;
    let dropped = changes
        .default
        .as_ref()
        .is_some_and(|d| gone(d.from.is_some(), d.to.is_some()))
        || changes
            .portable_default
            .as_ref()
            .is_some_and(|d| gone(d.from.is_some(), d.to.is_some()));
    (dropped && changes.nullable.is_none()).then_some((table.as_str(), column.as_str()))
}

/// Drops the default of a column that stays NOT NULL: old code that leaves
/// the column out starts failing, so it waits for the contract file.
fn drops_required_default(op: &Op, new: &StateDoc) -> bool {
    drops_default(op).is_some_and(|(table, column)| {
        new.tables
            .get(table)
            .and_then(|t| t.column(column))
            .is_some_and(ColumnDef::required)
    })
}

/// The file `make` wrote (or would write), with one line per op.
#[derive(Debug)]
pub(crate) struct Made {
    pub(crate) path: PathBuf,
    pub(crate) lines: Vec<String>,
    /// Every file written, `path` first: a contract split or, under
    /// tenancy, a registry file and a tenant file.
    pub(crate) written: Vec<PathBuf>,
}

/// A tenant model with an FK to a registry model: refused, as replay
/// refuses it (decision 4, 3.2), in both tenancy modes.
fn refuse_registry_fks(models: &SchemaSnapshot, at: &str) -> Result<(), LoadError> {
    use crate::core::ModelScope;
    let scope_of = |table: &str| {
        crate::core::ModelEntry::for_table(table).map_or(ModelScope::Tenant, |e| e.schema.scope)
    };
    for t in models
        .tables
        .iter()
        .filter(|t| scope_of(&t.name) == ModelScope::Tenant)
    {
        for f in &t.fields {
            let Some(fk) = &f.fk else { continue };
            if scope_of(&fk.to) == ModelScope::Registry {
                return Err(LoadError::new(
                    Code::CrossTarget,
                    at,
                    format!(
                        "tenant table `{}.{}` references registry table `{}`. Tenant→registry \
                         FKs are not allowed in v2: in DB mode the tables live in different \
                         databases, and schema mode must behave the same. Keep the column plain \
                         and check it in app code.",
                        t.name, f.column, fk.to
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Placed tenant models the schema-alias rule refuses: a logical name its
/// map lacks, a managed model on a shared name (every tenant would create
/// it), or an FK into a table on a shared name.
#[cfg(feature = "tenancy")]
fn refuse_by_rule(
    tenant: &SchemaSnapshot,
    rule: &crate::sql::schema_alias::SchemaAliasRule,
    at: &str,
) -> Result<(), LoadError> {
    let refuse = |msg: String| Err(err(Code::AliasRule, at, msg));
    if let Some(msg) = crate::migrate::places::shared_refusal(rule, tenant) {
        return refuse(msg);
    }
    for t in &tenant.tables {
        if let Some(s) = &t.schema {
            if !rule.maps(s) {
                return refuse(format!(
                    "`{}` has `schema = \"{s}\"`, which [tenancy.schema_aliases.map] lacks",
                    t.name
                ));
            }
        }
    }
    Ok(())
}

/// Write the next v2 file of the app folder `folder` in the project around
/// `dir`, from `models`. `Ok(None)` when the models match the chain. Under
/// tenancy registry models go to a registry file, tenant models to a
/// tenant file.
///
/// # Errors
/// Load and replay errors, two leaves, a default with no one spelling on
/// the configured backends, a NOT NULL column with no default or fill, an
/// op v2 does not generate yet, a table one target's chain owns whose
/// model now has the other scope, or an internal mismatch of the
/// self-check.
pub(crate) fn make(
    dir: &Path,
    folder: &Path,
    models: &SchemaSnapshot,
    opts: &MakeOptions,
) -> Result<Option<Made>, LoadError> {
    // `check` compares a library's models with its files: a dry run writes nothing.
    if !opts.dry_run {
        crate::migrate::library::refuse_marked(folder)?;
    }
    let project = super::load::load_project(dir)?;
    let at = folder.display().to_string();
    let tenancy = opts.tenancy || project.order.contains_key(&Target::Registry);
    if tenancy {
        refuse_registry_fks(models, &at)?;
    }
    if tenancy {
        let tenant = models.filtered_to_scope(crate::core::ModelScope::Tenant);
        let placed = tenant
            .tables
            .iter()
            .filter_map(|t| t.schema.as_deref().map(|s| (t.name.as_str(), s)));
        if let Some(msg) = crate::migrate::places::needs_rule(placed) {
            return Err(err(Code::AliasRule, &at, msg));
        }
    }
    #[cfg(feature = "tenancy")]
    if let Some(rule) = crate::sql::schema_alias::schema_alias_rule() {
        let tenant = if tenancy {
            models.filtered_to_scope(crate::core::ModelScope::Tenant)
        } else {
            models.clone()
        };
        refuse_by_rule(&tenant, &rule, &at)?;
    }
    let replayed = super::load::replay(&project)?;
    let app = super::adopt::app_label(crate::migrate::file::project_root_of(dir), folder);
    // Ids stay unique in the app across every target.
    let mut next = project
        .files
        .iter()
        .filter(|f| f.file.app == app)
        .filter_map(|f| crate::migrate::file::extract_index(&f.file.id))
        .max()
        .map_or(1, |n| n + 1);
    let parts: Vec<(Target, SchemaSnapshot)> = if tenancy {
        [Target::Registry, Target::Tenant]
            .into_iter()
            .map(|t| (t, models.filtered_to_scope(scope_of_target(t))))
            .collect()
    } else {
        vec![(Target::Tenant, models.clone())]
    };
    if tenancy {
        refuse_moved_tables(&project, &app, &parts, &at)?;
    }
    let mut out: Option<Made> = None;
    for (target, part) in &parts {
        let o = opts_for(opts, *target, &parts);
        let Some((made, used)) =
            make_target(&project, &replayed, &app, folder, part, &o, *target, next)?
        else {
            continue;
        };
        next += used;
        out = Some(match out {
            None => made,
            Some(mut m) => {
                m.lines.extend(made.lines);
                m.written.extend(made.written);
                m
            }
        });
    }
    let ext = extension_file(
        &project, &replayed, &app, folder, models, opts, tenancy, next,
    )?;
    Ok(match (out, ext) {
        (out, None) => out,
        (None, Some(e)) => Some(e),
        (Some(mut m), Some(e)) => {
            m.lines.extend(e.lines);
            m.written.extend(e.written);
            Some(m)
        }
    })
}

/// The `every_database` file creating the PG extension a case-insensitive
/// column needs, when no chain every database runs has it yet: that chain
/// runs first on every database, so a fresh install has it before any table.
#[allow(clippy::too_many_arguments)]
fn extension_file(
    project: &super::load::Project,
    replayed: &super::load::Replayed,
    app: &str,
    folder: &Path,
    models: &SchemaSnapshot,
    opts: &MakeOptions,
    tenancy: bool,
    next: u32,
) -> Result<Option<Made>, LoadError> {
    let pg = opts.backends.is_empty() || opts.backends.contains(&Backend::Postgres);
    use crate::sql::Dialect as _;
    let Some(name) = crate::sql::Postgres.ci_text_extension() else {
        return Ok(None);
    };
    let needed = models
        .tables
        .iter()
        .flat_map(|t| &t.fields)
        .any(crate::migrate::diff::is_ci_text);
    // A registry or `database` chain does not run on a database-mode tenant.
    let everywhere: &[Target] = if tenancy {
        &[Target::EveryDatabase]
    } else {
        &[Target::EveryDatabase, Target::Tenant]
    };
    let have = everywhere
        .iter()
        .filter_map(|t| replayed.states.get(t))
        .any(|s| s.extensions.contains(name));
    if !pg || !needed || have {
        return Ok(None);
    }
    let at = folder.display().to_string();
    let parents: Vec<String> = app_chain(project, Target::EveryDatabase, app)
        .last()
        .map(|f| f.file.id.clone())
        .into_iter()
        .collect();
    let id = format!("{next:04}_{name}");
    let path = folder.join(format!("{id}.json"));
    let mut body = json!({
        "engine": 2, "id": id, "app": app, "target": Target::EveryDatabase.as_str(),
        "parents": parents,
        "operations": [op("create_extension", json!({"name": name,
            "skipped_on": super::format::extension_skips()}))],
    });
    let text = super::format::text(&mut body, &at)?;
    super::load::load_file(&path, &text)?;
    if !opts.dry_run {
        use std::io::Write as _;
        std::fs::create_dir_all(folder).map_err(|e| err(Code::Io, &at, e.to_string()))?;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| err(Code::Io, path.display().to_string(), e.to_string()))?;
        f.write_all(text.as_bytes())
            .map_err(|e| err(Code::Io, path.display().to_string(), e.to_string()))?;
    }
    Ok(Some(Made {
        lines: vec![format!("+ create_extension {name} (every_database)")],
        written: vec![path.clone()],
        path,
    }))
}

/// The model scope whose tables a target's chain holds.
fn scope_of_target(t: Target) -> crate::core::ModelScope {
    match t {
        Target::Registry => crate::core::ModelScope::Registry,
        _ => crate::core::ModelScope::Tenant,
    }
}

/// `opts` for one target: a `--fill` or `--rename` goes to the target whose
/// models have its table; one no target has stays with the tenant run,
/// which refuses it.
fn opts_for(opts: &MakeOptions, target: Target, parts: &[(Target, SchemaSnapshot)]) -> MakeOptions {
    let mine = |table: &str| {
        let home = parts
            .iter()
            .find(|(_, p)| p.tables.iter().any(|t| t.name == table))
            .map_or(Target::Tenant, |(t, _)| *t);
        home == target
    };
    let mut o = opts.clone();
    o.fills
        .retain(|k, _| mine(k.split_once('.').map_or(k.as_str(), |(t, _)| t)));
    o.table_renames.retain(|(_, to)| mine(to));
    o.renames.retain(|(t, _, _)| mine(t));
    o
}

/// A table cannot move between the registry and the tenants: one a
/// target's chain owns whose model has the other scope is refused, never
/// dropped from one side and created on the other.
fn refuse_moved_tables(
    project: &super::load::Project,
    app: &str,
    parts: &[(Target, SchemaSnapshot)],
    at: &str,
) -> Result<(), LoadError> {
    for (target, _) in parts {
        let files: Vec<&super::load::Loaded> = app_chain(project, *target, app);
        let owned = owned_tables(&files);
        for (other, part) in parts.iter().filter(|(t, _)| t != target) {
            let names = part
                .tables
                .iter()
                .map(|t| &t.name)
                .chain(part.m2m_tables.iter().map(|m| &m.through));
            if let Some(name) = names.into_iter().find(|n| owned.contains(*n)) {
                let file = files
                    .iter()
                    .find(|f| owned_tables(&[*f]).contains(name))
                    .map_or_else(|| at.to_owned(), |f| f.at.clone());
                return Err(err(
                    Code::CrossTarget,
                    at,
                    format!(
                        "`{name}` is a {o} model, but the {t} chain has the table (from {file}). \
                         A table never moves between the registry and the tenants. If no \
                         database applied that file, delete it and run make again; otherwise \
                         write a {t} migration that drops `{name}` after moving its rows, or \
                         give the model back its old scope",
                        o = other.as_str(),
                        t = target.as_str(),
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The files of `app` in `target`'s chain, in canonical order.
fn app_chain<'p>(
    project: &'p super::load::Project,
    target: Target,
    app: &str,
) -> Vec<&'p super::load::Loaded> {
    project.order.get(&target).map_or_else(Vec::new, |idx| {
        idx.iter()
            .map(|&i| &project.files[i])
            .filter(|f| f.file.app == app)
            .collect()
    })
}

/// [`make`] for one target's chain, numbering from `next`: the file it
/// wrote and how many numbers it used.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn make_target(
    project: &super::load::Project,
    replayed: &super::load::Replayed,
    app: &str,
    folder: &Path,
    models: &SchemaSnapshot,
    opts: &MakeOptions,
    target: Target,
    next: u32,
) -> Result<Option<(Made, u32)>, LoadError> {
    let old = replayed.states.get(&target).cloned().unwrap_or_default();
    let mine = app_chain(project, target, app);
    // One leaf per app: the loader refuses two.
    let leaves: Vec<&str> = mine
        .last()
        .map(|f| f.file.id.as_str())
        .into_iter()
        .collect();
    let owned = owned_tables(&mine);
    let at = folder.display().to_string();
    let backends = opts.configured_backends();
    // Tables outside these models a junction may point at: every chain's
    // and the framework's.
    let mut known = State::default();
    let system = super::load::replay(&super::load::system_project()?)?;
    for st in replayed.states.values().chain(system.states.values()) {
        for (k, t) in &st.tables {
            known.tables.entry(k.clone()).or_insert_with(|| t.clone());
        }
    }
    let mut new = state_of(models, &known, &backends, &at)?;
    keep_externs(&mut new, &old, &at)?;
    for t in new.tables.values_mut() {
        t.scope = target;
    }
    let others = other_apps(project, app, target);
    // Another app's models are diffed into its own folder (`make --app`); a
    // library's tables, by its own chain.
    let apps: BTreeSet<&str> = project.files.iter().map(|f| f.file.app.as_str()).collect();
    new.tables.retain(|t, _| {
        let label = crate::core::ModelEntry::for_table(t).and_then(|e| e.resolved_app_label());
        let library = matches!(
            TableOwner::of(t, &project.libraries),
            TableOwner::Library(m) if m.app != app
        );
        !others.contains_key(t) && !library && !label.is_some_and(|l| l != app && apps.contains(l))
    });
    // Only tables this make would create: one a chain already holds stays there.
    crate::migrate::library::refuse_unsynced(
        new.tables
            .keys()
            .map(String::as_str)
            .filter(|t| !old.tables.contains_key(*t)),
        app,
        project,
        &at,
    )?;
    refuse_unused_fills(&old, &owned, &new, &opts.fills, &at)?;
    // The differ starts from the chain with the table renames done.
    let (renamed, owned_now, rename_ops) = table_renames(&old, &owned, &new, opts, target, &at)?;
    let new = keep_names(&renamed, &owned_now, keep_skips(&renamed, new));
    let mut plan = diff(&renamed, &owned_now, new, &others, opts, &at)?;
    for (o, line) in rename_ops.into_iter().rev() {
        plan.ops.insert(0, o);
        plan.lines.insert(0, line);
    }
    if plan.ops.is_empty() {
        return Ok(None);
    }
    let slug = opts
        .name
        .clone()
        .unwrap_or_else(|| slug_of(&plan, old.tables.is_empty()));
    let id = format!("{next:04}_{slug}");
    let path = folder.join(format!("{id}.json"));
    // The first file carries the links into other apps.
    let file = |id: &str, parents: Vec<String>, ops: &[Value], contract: bool, deps: bool| {
        let mut body = json!({
            "engine": 2, "id": id, "app": app, "target": target.as_str(),
            "parents": parents,
            "operations": ops,
        });
        if contract {
            body["phase"] = json!("contract");
        }
        if deps && !plan.depends_on.is_empty() {
            body["depends_on"] = json!(plan.depends_on);
        }
        super::format::text(&mut body, &at)
    };
    let leaves: Vec<String> = leaves.iter().map(|s| (*s).to_owned()).collect();
    let decoded: Vec<Option<Op>> = plan
        .ops
        .iter()
        .enumerate()
        .map(|(i, v)| decode_one(v, &format!("{at}#/operations/{i}")).ok())
        .collect();
    let contract: Vec<bool> = decoded
        .iter()
        .map(|op| {
            op.as_ref()
                .is_some_and(|o| is_contract_op(o) || drops_required_default(o, &plan.new))
        })
        .collect();
    // An expand op moves ahead of the contract ops before it only when it
    // commutes with each of them (4.5).
    let movable = decoded.iter().enumerate().all(|(j, e)| {
        if contract[j] {
            return true;
        }
        let Some(ek) = e.as_ref().and_then(|e| super::commute::keys(e, &at).ok()) else {
            return false;
        };
        decoded[..j].iter().zip(&contract).all(|(c, is_c)| {
            !is_c
                || c.as_ref()
                    .and_then(|c| super::commute::keys(c, &at).ok())
                    .is_some_and(|ck| ck.conflict(&ek).is_none())
        })
    });
    let any_contract = contract.iter().any(|c| *c);
    let mut lines = plan.lines.clone();
    for op in decoded
        .iter()
        .flatten()
        .filter(|o| super::preflight::narrows(o))
    {
        if let Op::AlterColumn { table, column, .. } = op {
            lines.push(format!(
                "warning: alter_column {table}.{column} narrows the column; values that do not \
                 fit fail the migration"
            ));
        }
    }
    // Expand ops in one file, contract ops in the next (6.8), when that
    // split replays to the models; else one file.
    let mut files: Vec<(PathBuf, String)> = Vec::new();
    if !opts.no_split && movable && any_contract && contract.iter().any(|c| !*c) {
        let mut exp: Vec<Value> = Vec::new();
        let mut con: Vec<Value> = Vec::new();
        for (op, c) in plan.ops.iter().zip(&contract) {
            if *c {
                con.push(op.clone());
            } else {
                exp.push(op.clone());
            }
        }
        let id2 = format!("{:04}_{slug}_contract", next + 1);
        let path2 = folder.join(format!("{id2}.json"));
        let t1 = file(&id, leaves.clone(), &exp, false, true);
        let t2 = file(&id2, vec![id.clone()], &con, true, false);
        let split = t1.ok().zip(t2.ok());
        let split_ok = split.as_ref().and_then(|(t1, t2)| {
            let l = super::load::load_file(&path, t1).ok()?;
            let mut mid = old.clone();
            let ctx = Ctx {
                target,
                registry: None,
            };
            super::replay::apply_file(&mut mid, &l.file, &l.at, &ctx).ok()?;
            verify(&mid, &owned, &plan.new, target, &path2, t2).ok()
        });
        if let (Some(()), Some((t1, t2))) = (split_ok, split) {
            lines.push(format!("contract ops split into {}", path2.display()));
            files.push((path.clone(), t1));
            files.push((path2, t2));
        }
    }
    if files.is_empty() && !plan.fill_split.is_empty() {
        return Err(err(
            Code::Fill,
            &at,
            format!(
                "`{}`: the fill default of a NOT NULL column waits for a contract file, and this \
                 change cannot be split: pass `--no-split` to fill in one step (old code then \
                 fails to insert), or make the other changes in their own migration",
                plan.fill_split.join("`, `")
            ),
        ));
    }
    if files.is_empty() {
        let text = file(&id, leaves, &plan.ops, any_contract, true)?;
        verify(&old, &owned, &plan.new, target, &path, &text)?;
        files.push((path.clone(), text));
    }
    if !opts.dry_run {
        use std::io::Write as _;
        std::fs::create_dir_all(folder).map_err(|e| err(Code::Io, &at, e.to_string()))?;
        for (p, text) in &files {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(p)
                .map_err(|e| err(Code::Io, p.display().to_string(), e.to_string()))?;
            f.write_all(text.as_bytes())
                .map_err(|e| err(Code::Io, p.display().to_string(), e.to_string()))?;
        }
    }
    let used = u32::try_from(files.len()).unwrap_or(1);
    let written = files.into_iter().map(|(p, _)| p).collect();
    Ok(Some((
        Made {
            path,
            lines,
            written,
        },
        used,
    )))
}

/// One op of a file being written, decoded on its own.
pub(crate) fn decode_one(v: &Value, at: &str) -> Result<Op, LoadError> {
    let mut f = json!({"engine": 2, "id": "0001_x", "app": "x", "target": "tenant",
                       "operations": [v]});
    let f = super::format::stamp(&mut f, at)?;
    Ok(f.operations.into_iter().next().expect("one op").op)
}

/// `make --data-rust <name>`: a file with one `data_rust` op (footprint
/// `read`/`write`), the step's `.rs` stub with a test, and its `mod` line.
///
/// # Errors
/// Load errors, a footprint table not in state, or a file that exists.
pub(crate) fn make_data_rust(
    dir: &Path,
    folder: &Path,
    name: &str,
    read: &[String],
    write: &[String],
) -> Result<Made, LoadError> {
    crate::migrate::library::refuse_marked(folder)?;
    let project = super::load::load_project(dir)?;
    let root = crate::migrate::file::project_root_of(dir);
    let app = super::adopt::app_label(root, folder);
    let mine: Vec<&super::load::Loaded> = project
        .order
        .get(&Target::Tenant)
        .map(|idx| {
            idx.iter()
                .map(|&i| &project.files[i])
                .filter(|f| f.file.app == app)
                .collect()
        })
        .unwrap_or_default();
    let next = mine
        .iter()
        .filter_map(|f| crate::migrate::file::extract_index(&f.file.id))
        .max()
        .map_or(1, |n| n + 1);
    let id = format!("{next:04}_{name}");
    let step = format!("{name}_v1");
    let path = folder.join(format!("{id}.json"));
    let mut body = json!({
        "engine": 2, "id": id, "app": app, "target": "tenant",
        "parents": mine.last().map(|f| vec![f.file.id.clone()]).unwrap_or_default(),
        "operations": [{"op": "data_rust", "id": step,
            "tables": {"read": read, "write": write}, "down": "rust"}],
    });
    let text = super::format::text(&mut body, &path.display().to_string())?;
    // The op must replay: its footprint names tables in state.
    let loaded = super::load::load_file(&path, &text)?;
    let mut after = super::load::replay(&project)?
        .states
        .remove(&Target::Tenant)
        .unwrap_or_default();
    super::replay::apply_file(
        &mut after,
        &loaded.file,
        &loaded.at,
        &Ctx {
            target: Target::Tenant,
            registry: None,
        },
    )?;
    let camel: String = name
        .split('_')
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                .unwrap_or_default()
        })
        .collect();
    let steps = root.join("data_steps");
    let rs = steps.join(format!("{name}.rs"));
    let stub = format!(
        r#"//! Data step `{app}:{step}`, run by migration `{id}`.
use rustango::migrate::v2::{{Batch, StepCtx, StepResult}};

#[rustango::data_step(app = "{app}", id = "{step}")]
impl {camel} {{
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {{
        // Read and write through `ctx.table("...")`: only the op's `tables`.
        let _ = ctx;
        Ok(batch.done())
    }}

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {{
        let _ = ctx;
        Ok(batch.done())
    }}
}}

#[cfg(test)]
mod tests {{
    /// Runs on a scratch database of its own, on the server the `DB_*`
    /// variables or `DATABASE_URL` name.
    #[tokio::test]
    async fn down_restores_what_up_changed() {{
        let Ok(url) = rustango::env::database_url_from_env() else {{ return }};
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("{migrations}");
        let step = rustango::migrate::v2::testing::at_url(&url, &dir, "{app}", "{step}")
            .await
            .unwrap();
        step.assert_prefix_down().await.unwrap();
    }}
}}
"#,
        migrations = dir
            .strip_prefix(root.parent().unwrap_or(root))
            .unwrap_or(dir)
            .display(),
    );
    let at = path.display().to_string();
    let io = |e: std::io::Error| err(Code::Io, &at, e.to_string());
    std::fs::create_dir_all(&steps).map_err(io)?;
    for (p, t) in [(&path, text.as_str()), (&rs, stub.as_str())] {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(p)
            .and_then(|mut f| f.write_all(t.as_bytes()))
            .map_err(io)?;
    }
    let mod_rs = steps.join("mod.rs");
    let line = format!("pub mod {name};\n");
    let mut mods = std::fs::read_to_string(&mod_rs).unwrap_or_default();
    if !mods.contains(&line) {
        mods.push_str(&line);
        std::fs::write(&mod_rs, mods).map_err(io)?;
    }
    Ok(Made {
        written: vec![path.clone()],
        path,
        lines: vec![
            format!("+ data_rust {app}:{step}"),
            format!("wrote {}", rs.display()),
            format!("added `pub mod {name};` to {}", mod_rs.display()),
            format!("add `{}` to your crate root once", mod_line(root)),
        ],
    })
}

/// The line that compiles `<root>/data_steps` from the crate root file: a
/// plain `mod` when `root` is `src`, else a `#[path]` from `src/`.
fn mod_line(root: &Path) -> String {
    if root.file_name().is_some_and(|n| n == "src") {
        "mod data_steps;".to_owned()
    } else {
        "#[path = \"../data_steps/mod.rs\"] mod data_steps;".to_owned()
    }
}

/// Tables other apps own in `target`'s chain, each mapped to
/// `<app>:<leaf>` for `depends_on`.
fn other_apps(
    project: &super::load::Project,
    app: &str,
    target: Target,
) -> BTreeMap<String, String> {
    let Some(idx) = project.order.get(&target) else {
        return BTreeMap::new();
    };
    let mut by_app: BTreeMap<&str, Vec<&super::load::Loaded>> = BTreeMap::new();
    for &i in idx {
        let f = &project.files[i];
        if f.file.app != app {
            by_app.entry(f.file.app.as_str()).or_default().push(f);
        }
    }
    let mut out = BTreeMap::new();
    for (other, files) in by_app {
        // Canonical order: the last file is a leaf (one per app, checked at load).
        let leaf = files.last().map(|f| f.file.id.clone()).unwrap_or_default();
        for t in owned_tables(&files) {
            out.insert(t, format!("{other}:{leaf}"));
        }
    }
    out
}

/// Tables the app's files own at its leaf, in canonical order.
fn owned_tables(mine: &[&super::load::Loaded]) -> BTreeSet<String> {
    use super::format::Op;
    let mut out = BTreeSet::new();
    for f in mine {
        if f.file.kind == Kind::Checkpoint {
            if let Some(doc) = &f.file.state {
                out.extend(doc.tables.keys().cloned());
            }
        }
        for env in &f.file.operations {
            match &env.op {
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
    out
}

/// Replay `text` on `old` and compare every table the app owns, before or
/// after, with `new` (4.7 step 3).
fn verify(
    old: &State,
    owned: &BTreeSet<String>,
    new: &StateDoc,
    target: Target,
    path: &Path,
    text: &str,
) -> Result<(), LoadError> {
    let loaded = super::load::load_file(path, text)?;
    let mut after = old.clone();
    let ctx = Ctx {
        target,
        registry: None,
    };
    super::replay::apply_file(&mut after, &loaded.file, &loaded.at, &ctx)?;
    let names: BTreeSet<&String> = owned.iter().chain(new.tables.keys()).collect();
    for name in names {
        let got = after.tables.get(name.as_str()).map(|t| t.normalised());
        let want = new.tables.get(name).map(TableState::normalised);
        if got != want {
            return Err(err(
                Code::State,
                &loaded.at,
                format!(
                    "internal: the ops do not reach the models for `{name}`: replayed {got:?}, \
                     models {want:?}"
                ),
            ));
        }
    }
    for (name, e) in &new.externs {
        if after.externs.get(name.as_str()).map(|x| x.normalised()) != Some(e.normalised()) {
            return Err(err(
                Code::State,
                &loaded.at,
                format!("internal: extern `{name}` does not match the models"),
            ));
        }
    }
    Ok(())
}

/// `--fill` fills a NOT NULL column this file adds; one it would not use
/// is refused, never ignored.
fn refuse_unused_fills(
    old: &State,
    owned: &BTreeSet<String>,
    new: &StateDoc,
    fills: &BTreeMap<String, String>,
    at: &str,
) -> Result<(), LoadError> {
    for key in fills.keys() {
        let (t, c) = key.split_once('.').unwrap_or((key, ""));
        let exists =
            owned.contains(t) && old.tables.get(t).is_some_and(|tb| tb.column(c).is_some());
        let added = new.tables.get(t).is_some_and(|tb| tb.column(c).is_some());
        if exists || !added {
            return Err(err(
                Code::Fill,
                at,
                format!(
                    "`--fill {key}` fills a column this migration adds, and `{key}` {}: for an \
                     existing column, set its NULL rows in a data step first (`make --data-rust`), \
                     then make it NOT NULL",
                    if exists {
                        "already exists"
                    } else {
                        "is not in the models"
                    }
                ),
            ));
        }
    }
    Ok(())
}

/// The chain with each table rename done, the tables the app then owns, and
/// the `rename_table` ops. A table that goes while one sharing a non-key
/// column comes is refused unless `--rename` or `--no-rename` says which.
fn table_renames(
    old: &State,
    owned: &BTreeSet<String>,
    new: &StateDoc,
    opts: &MakeOptions,
    target: Target,
    at: &str,
) -> Result<(State, BTreeSet<String>, Vec<(Value, String)>), LoadError> {
    let mut state = old.clone();
    let mut owned = owned.clone();
    let mut ops = Vec::new();
    let ctx = Ctx {
        target,
        registry: None,
    };
    for (from, to) in &opts.table_renames {
        let gone = owned.contains(from) && !new.tables.contains_key(from);
        if !gone || !new.tables.contains_key(to) || owned.contains(to) {
            return Err(err(
                Code::Rename,
                at,
                format!(
                    "`--rename {from}:{to}`: `{from}` must be in the chain and `{to}` only in \
                     the models"
                ),
            ));
        }
        let o = Op::RenameTable {
            from: from.clone(),
            to: to.clone(),
        };
        super::replay::apply(
            &mut state,
            &o,
            at,
            &ctx,
            &mut super::replay::Created::default(),
        )?;
        owned.remove(from);
        owned.insert(to.clone());
        ops.push((
            op("rename_table", json!({"from": from, "to": to})),
            format!("-> rename_table {from} -> {to}"),
        ));
    }
    if !opts.no_rename {
        let gone = owned
            .iter()
            .filter(|n| !new.tables.contains_key(*n))
            .filter_map(|n| state.tables.get(n.as_str()));
        for g in gone {
            let came = new.tables.values().filter(|t| !owned.contains(&t.name));
            for c in came {
                let shared: Vec<&str> = g
                    .columns
                    .iter()
                    .filter(|o| !o.primary_key)
                    .filter(|o| c.column(&o.column).is_some_and(|n| n.ty == o.ty))
                    .map(|o| o.column.as_str())
                    .collect();
                if !shared.is_empty() {
                    return Err(err(
                        Code::Rename,
                        at,
                        format!(
                            "`{}` goes and `{}` comes, both with `{}`. A rename keeps the rows: \
                             give `--rename {}:{}`, or `--no-rename` to drop one and create \
                             the other",
                            g.name,
                            c.name,
                            shared.join("`, `"),
                            g.name,
                            c.name
                        ),
                    ));
                }
            }
        }
    }
    Ok((state, owned, ops))
}

/// A table the chain has keeps the chain's pkey and sequence names, and
/// the names of an index, check or FK that differs only by the table
/// prefix: a renamed table keeps the names it was created with.
fn keep_names(old: &State, owned: &BTreeSet<String>, mut new: StateDoc) -> StateDoc {
    // `new` is `<table><sfx>` and `was` ends with that `_...` suffix.
    let same_but_table = |table: &str, new: &str, was: &str| {
        new.strip_prefix(table)
            .is_some_and(|sfx| sfx.starts_with('_') && was.ends_with(sfx))
    };
    for t in new.tables.values_mut() {
        let Some(was) = owned
            .contains(&t.name)
            .then(|| old.tables.get(t.name.as_str()))
            .flatten()
        else {
            continue;
        };
        if t.pg_pkey.is_some() && was.pg_pkey.is_some() {
            t.pg_pkey.clone_from(&was.pg_pkey);
        }
        if t.pg_sequence.is_some() && was.pg_sequence.is_some() {
            t.pg_sequence.clone_from(&was.pg_sequence);
        }
        let name = t.name.clone();
        let fresh = |n: &str, names: &[&str]| !names.contains(&n);
        let ix_names: Vec<String> = t.indexes.iter().map(|i| i.name.clone()).collect();
        let ix_names: Vec<&str> = ix_names.iter().map(String::as_str).collect();
        for ix in &mut t.indexes {
            if let Some(o) = was.indexes.iter().find(|o| {
                fresh(&o.name, &ix_names)
                    && same_but_table(&name, &ix.name, &o.name)
                    && IndexDef {
                        name: ix.name.clone(),
                        ..(*o).clone()
                    }
                    .normalised()
                        == ix.normalised()
            }) {
                ix.name.clone_from(&o.name);
            }
        }
        let ck_names: Vec<String> = t.checks.iter().map(|c| c.name.clone()).collect();
        let ck_names: Vec<&str> = ck_names.iter().map(String::as_str).collect();
        for ck in &mut t.checks {
            if let Some(o) = was.checks.iter().find(|o| {
                fresh(&o.name, &ck_names)
                    && same_but_table(&name, &ck.name, &o.name)
                    && o.body == ck.body
            }) {
                ck.name.clone_from(&o.name);
            }
        }
        let fk_names: Vec<String> = t.fks.iter().map(|f| f.name.clone()).collect();
        let fk_names: Vec<&str> = fk_names.iter().map(String::as_str).collect();
        for fk in &mut t.fks {
            if let Some(o) = was.fks.iter().find(|o| {
                fresh(&o.name, &fk_names)
                    && same_but_table(&name, &fk.name, &o.name)
                    && FkDef {
                        name: fk.name.clone(),
                        ..(*o).clone()
                    } == *fk
            }) {
                fk.name.clone_from(&o.name);
            }
        }
    }
    new
}

/// An index the chain already has, but for `skipped_on`, keeps the
/// chain's `skipped_on`: a skip is no change (item 28).
fn keep_skips(old: &State, mut new: StateDoc) -> StateDoc {
    for t in new.tables.values_mut() {
        let Some(was) = old.tables.get(t.name.as_str()) else {
            continue;
        };
        for ix in &mut t.indexes {
            if let Some(o) = was.indexes.iter().find(|o| {
                o.name == ix.name
                    && IndexDef {
                        skipped_on: ix.skipped_on.clone(),
                        ..(*o).clone()
                    } == *ix
            }) {
                ix.skipped_on.clone_from(&o.skipped_on);
            }
        }
    }
    new
}

/// The models as v2 state. Defaults are the one string every backend in
/// `backends` takes; min/max become checks; a many-to-many junction is a
/// plain table. FK covering indexes are added by the differ, which knows
/// the chain.
///
/// # Errors
/// Exclusion constraints, and a default with no one spelling on `backends`.
pub(crate) fn state_of(
    snap: &SchemaSnapshot,
    known: &State,
    backends: &[Backend],
    at: &str,
) -> Result<StateDoc, LoadError> {
    if let Some(x) = snap.excludes.first() {
        return Err(err(
            Code::NotEnabled,
            at,
            format!(
                "exclusion constraint `{}` on `{}`: `make` cannot write exclusion constraints; \
                 add it with a hand-written `raw_sql` op (Postgres only)",
                x.name, x.table
            ),
        ));
    }
    let mut doc = StateDoc::default();
    let mut externs: BTreeMap<String, ExternTable> = BTreeMap::new();
    for t in snap
        .tables
        .iter()
        .filter(|t| !TableOwner::is_framework(&t.name))
    {
        let mut state = table_of(t, snap, backends, at)?;
        for f in &t.fields {
            let Some(rel) = &f.fk else { continue };
            extern_end(&mut externs, &rel.to, &rel.on, &f.ty);
        }
        state.indexes.sort_by(|a, b| a.name.cmp(&b.name));
        one_owner(&mut doc, state, at)?;
    }
    for m in &snap.m2m_tables {
        let state = junction_of(m, snap, known, &mut externs, at)?;
        one_owner(&mut doc, state, at)?;
    }
    for state in generic_pivots(snap, known, &mut externs, at)? {
        one_owner(&mut doc, state, at)?;
    }
    doc.externs = externs;
    Ok(doc)
}

/// Add `state`, refusing a second table of one name: a model and an m2m
/// junction on one table would otherwise keep whichever came last.
fn one_owner(doc: &mut StateDoc, state: TableState, at: &str) -> Result<(), LoadError> {
    match doc.tables.entry(state.name.clone()) {
        std::collections::btree_map::Entry::Vacant(slot) => {
            slot.insert(state);
            Ok(())
        }
        std::collections::btree_map::Entry::Occupied(_) => Err(err(
            Code::State,
            at,
            format!(
                "`{}` is both a model's table and an m2m junction; name the model in \
                 `through = Model`",
                state.name
            ),
        )),
    }
}

/// The chain's externs stay as declared (`adopt` names every column a v1
/// chain touched; the models only their FK ends), plus any FK end they lack.
/// An FK end of another type is refused; a table the models own is not kept.
fn keep_externs(new: &mut StateDoc, old: &State, at: &str) -> Result<(), LoadError> {
    for (name, kept) in &old.externs {
        if new.tables.contains_key(&**name) {
            continue;
        }
        let mut e = (**kept).clone();
        for c in new.externs.get(&**name).map_or(&[][..], |x| &x.columns) {
            match e.columns.iter().find(|k| k.name == c.name) {
                Some(k) if k.ty != c.ty => {
                    return Err(err(
                        Code::State,
                        at,
                        format!(
                            "`{name}.{}` is extern as `{}`; an FK to it is `{}`",
                            c.name, k.ty, c.ty
                        ),
                    ))
                }
                Some(_) => {}
                None => e.columns.push(c.clone()),
            }
        }
        new.externs.insert(name.to_string(), e);
    }
    Ok(())
}

/// A framework table an FK points at is extern (design item 20).
fn extern_end(externs: &mut BTreeMap<String, ExternTable>, to: &str, on: &str, ty: &str) {
    if !TableOwner::is_framework(to) {
        return;
    }
    let e = externs.entry(to.to_owned()).or_insert_with(|| ExternTable {
        table: to.to_owned(),
        schema: None,
        columns: Vec::new(),
        unique_sets: Vec::new(),
        owner: ExternOwner::System,
    });
    if !e.columns.iter().any(|c| c.name == on) {
        e.columns.push(ExternColumn {
            name: on.to_owned(),
            ty: ty.to_owned(),
            unique: true,
        });
    }
}

/// A many-to-many junction as engine v1 creates it: one NOT NULL column
/// per end, typed as that end's primary key, both the primary key, and a
/// CASCADE FK each. An end outside `snap` (another app's model, a
/// framework table) is read from `known`.
fn junction_of(
    m: &crate::migrate::snapshot::M2MTableSnapshot,
    snap: &SchemaSnapshot,
    known: &State,
    externs: &mut BTreeMap<String, ExternTable>,
    at: &str,
) -> Result<TableState, LoadError> {
    struct Pk {
        column: String,
        ty: String,
        max_length: Option<u32>,
    }
    let mut columns = Vec::new();
    let mut fks = Vec::new();
    for (table, col) in [(&m.src_table, &m.src_col), (&m.dst_table, &m.dst_col)] {
        let in_models = snap
            .tables
            .iter()
            .find(|t| &t.name == table)
            .and_then(|t| t.fields.iter().find(|f| f.primary_key))
            .map(|f| Pk {
                column: f.column.clone(),
                ty: f.ty.clone(),
                max_length: f.max_length,
            });
        let pk = in_models
            .or_else(|| {
                let t = known.tables.get(table.as_str())?;
                let mut pk = t.columns.iter().filter(|c| c.primary_key);
                let c = pk.next().filter(|_| pk.next().is_none())?;
                Some(Pk {
                    column: c.column.clone(),
                    ty: c.ty.clone(),
                    max_length: c.max_length,
                })
            })
            .ok_or_else(|| {
                err(
                    Code::State,
                    at,
                    format!(
                        "junction `{}`: `{table}` has no primary key in the models",
                        m.through
                    ),
                )
            })?;
        extern_end(externs, table, &pk.column, &pk.ty);
        columns.push(key_column(col, &pk.ty, pk.max_length));
        fks.push(FkDef {
            name: crate::migrate::ddl::fk_constraint_name(&m.through, col),
            columns: vec![col.clone()],
            to: table.clone(),
            on: vec![pk.column.clone()],
            on_delete: OnDelete::Cascade,
            to_ty: None,
        });
    }
    Ok(TableState {
        name: m.through.clone(),
        scope: Target::Tenant,
        schema: None,
        columns,
        indexes: Vec::new(),
        checks: Vec::new(),
        fks,
        comment: None,
        pg_pkey: Some(pg_object_name(&m.through, None, "pkey", |_| false)),
        pg_sequence: None,
    })
}

/// A NOT NULL primary-key part of a junction or pivot.
fn key_column(column: &str, ty: &str, max_length: Option<u32>) -> ColumnDef {
    ColumnDef {
        column: column.to_owned(),
        ty: ty.to_owned(),
        nullable: false,
        max_length,
        primary_key: true,
        auto: false,
        default: None,
        portable_default: None,
        generated_as: None,
        comment: None,
        case_insensitive: false,
        sealed: false,
    }
}

/// The `generic_m2m` pivots of the models in `snap`: owner pk, content type
/// and related pk, all three the primary key, so a link is stored once. The
/// related end gets a CASCADE FK when `to` names its table; the owner end
/// cannot, as it points at several tables.
fn generic_pivots(
    snap: &SchemaSnapshot,
    known: &State,
    externs: &mut BTreeMap<String, ExternTable>,
    at: &str,
) -> Result<Vec<TableState>, LoadError> {
    use crate::core::{inventory, GenericM2MEntry, Model as _};
    let pk_of = |table: &str| -> Option<(String, String, Option<u32>)> {
        let from_models = snap.tables.iter().find(|t| t.name == table).and_then(|t| {
            let pk = t.fields.iter().find(|f| f.primary_key)?;
            Some((pk.column.clone(), pk.ty.clone(), pk.max_length))
        });
        from_models.or_else(|| {
            let t = known.tables.get(table)?;
            let mut pk = t.columns.iter().filter(|c| c.primary_key);
            let c = pk.next().filter(|_| pk.next().is_none())?;
            Some((c.column.clone(), c.ty.clone(), c.max_length))
        })
    };
    let mut by_through: BTreeMap<&str, Vec<&GenericM2MEntry>> = BTreeMap::new();
    for e in inventory::iter::<GenericM2MEntry> {
        // A pivot the project models itself is that model's table.
        let modelled = crate::core::ModelEntry::for_table(e.through).is_some()
            || snap.tables.iter().any(|t| t.name == e.through);
        if e.auto_create && !modelled && snap.tables.iter().any(|t| t.name == e.owner.table) {
            by_through.entry(e.through).or_default().push(e);
        }
    }
    let ct_ty = crate::orm::contenttypes::ContentType::SCHEMA
        .primary_key()
        .map_or("i64".into(), |f| {
            crate::migrate::snapshot::field_type_name(f.ty).into_owned()
        });
    let mut out = Vec::new();
    for (through, entries) in by_through {
        let first = entries[0];
        let shape = |e: &GenericM2MEntry| (e.pk_col, e.ct_col, e.related_col, e.to);
        let bad = |msg: String| err(Code::State, at, format!("generic pivot `{through}`: {msg}"));
        if let Some(e) = entries.iter().find(|e| shape(e) != shape(first)) {
            return Err(bad(format!(
                "`{}` and `{}` declare it with different columns; give each its own `through`",
                first.owner.name, e.owner.name
            )));
        }
        let mut owner_ty: Option<(String, Option<u32>)> = None;
        for e in &entries {
            let (_, ty, len) = pk_of(e.owner.table)
                .ok_or_else(|| bad(format!("`{}` has no primary key", e.owner.name)))?;
            match &owner_ty {
                Some(prev) if *prev != (ty.clone(), len) => {
                    return Err(bad(format!(
                        "its owners' primary keys differ in type (`{}` is {ty}); give each \
                         its own `through`",
                        e.owner.name
                    )))
                }
                _ => owner_ty = Some((ty, len)),
            }
        }
        let (owner_ty, owner_len) = owner_ty.unwrap_or_else(|| ("i64".into(), None));
        let mut fks = Vec::new();
        let (dst_ty, dst_len) = match first.to {
            Some(to) => {
                let (on, ty, len) = pk_of(to).ok_or_else(|| {
                    bad(format!("`to = \"{to}\"` has no primary key in the models"))
                })?;
                extern_end(externs, to, &on, &ty);
                fks.push(FkDef {
                    name: crate::migrate::ddl::fk_constraint_name(through, first.related_col),
                    columns: vec![first.related_col.to_owned()],
                    to: to.to_owned(),
                    on: vec![on],
                    on_delete: OnDelete::Cascade,
                    to_ty: None,
                });
                (ty, len)
            }
            None => ("i64".into(), None),
        };
        out.push(TableState {
            name: through.to_owned(),
            scope: Target::Tenant,
            schema: None,
            columns: vec![
                key_column(first.pk_col, &owner_ty, owner_len),
                key_column(first.ct_col, &ct_ty, None),
                key_column(first.related_col, &dst_ty, dst_len),
            ],
            indexes: Vec::new(),
            checks: Vec::new(),
            fks,
            comment: None,
            pg_pkey: Some(pg_object_name(through, None, "pkey", |_| false)),
            pg_sequence: None,
        });
    }
    Ok(out)
}

fn on_delete(raw: Option<&str>, at: &str) -> Result<OnDelete, LoadError> {
    Ok(match raw.map(str::to_ascii_uppercase).as_deref() {
        None | Some("NO ACTION" | "DO_NOTHING" | "DO NOTHING") => OnDelete::NoAction,
        Some("RESTRICT" | "PROTECT") => OnDelete::Restrict,
        Some("CASCADE") => OnDelete::Cascade,
        Some("SET NULL" | "SET_NULL") => OnDelete::SetNull,
        Some("SET DEFAULT" | "SET_DEFAULT") => OnDelete::SetDefault,
        Some(other) => return Err(err(Code::File, at, format!("unknown on_delete `{other}`"))),
    })
}

pub(crate) fn table_of(
    t: &TableSnapshot,
    snap: &SchemaSnapshot,
    backends: &[Backend],
    at: &str,
) -> Result<TableState, LoadError> {
    let mut columns = Vec::new();
    let mut indexes = Vec::new();
    let mut checks = Vec::new();
    let mut fks = Vec::new();
    for f in &t.fields {
        columns.push(column_of(&t.name, f, backends, at)?);
        if f.unique && !f.primary_key {
            // The name engine v1 gives an inline UNIQUE, on every backend.
            indexes.push(IndexDef {
                name: crate::migrate::ddl::unique_constraint_name(&t.name, &f.column),
                columns: vec![f.column.clone()],
                unique: true,
                method: "btree".into(),
                predicate: None,
                include: Vec::new(),
                skipped_on: Vec::new(),
                constraint: true,
            });
        }
        if f.min.is_some() || f.max.is_some() {
            // A range: each backend quotes the column its own way.
            checks.push(CheckDef {
                name: pg_object_name(&t.name, Some(&f.column), "check", |_| false),
                body: CheckBody::Range {
                    column: f.column.clone(),
                    min: f.min,
                    max: f.max,
                },
            });
        }
        if let Some(rel) = &f.fk {
            fks.push(FkDef {
                name: crate::migrate::ddl::fk_constraint_name(&t.name, &f.column),
                columns: vec![f.column.clone()],
                to: rel.to.clone(),
                on: vec![rel.on.clone()],
                on_delete: on_delete(rel.on_delete.as_deref(), at)?,
                to_ty: None,
            });
        }
    }
    for cf in &t.composite_fks {
        // Named as engine v1 names it.
        fks.push(FkDef {
            name: crate::migrate::ddl::fk_constraint_name(&t.name, &cf.name),
            columns: cf.from.clone(),
            to: cf.to.clone(),
            on: cf.on.clone(),
            on_delete: OnDelete::NoAction,
            to_ty: None,
        });
    }
    for i in snap.indexes.iter().filter(|i| i.table == t.name) {
        let mut ix = IndexDef {
            name: i.name.clone(),
            columns: i.columns.clone(),
            unique: i.unique,
            method: if i.method.is_empty() {
                "btree".into()
            } else {
                i.method.to_ascii_lowercase()
            },
            predicate: i.where_clause.clone(),
            include: i.include.clone(),
            skipped_on: Vec::new(),
            constraint: false,
        };
        // Skipped where a backend cannot build it, so the file loads there.
        ix.skipped_on = Backend::ALL
            .into_iter()
            .filter(|&b| super::render::unsupported(&ix, b).is_some())
            .collect();
        indexes.push(ix);
    }
    for c in snap.checks.iter().filter(|c| c.table == t.name) {
        checks.push(CheckDef {
            name: c.name.clone(),
            body: CheckBody::Sql(c.expr.clone()),
        });
    }
    let has_pk = t.fields.iter().any(|f| f.primary_key);
    let auto = t.fields.iter().find(|f| f.auto && f.primary_key);
    Ok(TableState {
        name: t.name.clone(),
        scope: Target::Tenant,
        schema: t.schema.clone(),
        columns,
        indexes,
        checks,
        fks,
        comment: t.db_table_comment.clone(),
        pg_pkey: has_pk.then(|| pg_object_name(&t.name, None, "pkey", |_| false)),
        pg_sequence: auto.map(|f| pg_object_name(&t.name, Some(&f.column), "seq", |_| false)),
    })
}

fn column_of(
    table: &str,
    f: &FieldSnapshot,
    backends: &[Backend],
    at: &str,
) -> Result<ColumnDef, LoadError> {
    let mut portable_default = f
        .default
        .as_deref()
        .and_then(|e| super::state::PortableDefault::of(e, &f.ty));
    let default = match f.default.as_deref() {
        None => None,
        Some(_) if portable_default.is_some() => None,
        // `'{}'::jsonb` is PG's spelling of the portable empty object: typed
        // only where one raw string cannot serve every backend.
        Some(e)
            if one_default(e, &f.ty, f.max_length, backends).is_err()
                && jsonb_literal(e, &f.ty).is_some() =>
        {
            portable_default = jsonb_literal(e, &f.ty);
            None
        }
        Some(e) => Some(
            one_default(e, &f.ty, f.max_length, backends).map_err(|(a, b)| {
                err(
                    Code::Dialect,
                    at,
                    format!(
                    "`{table}.{}`: the default is `{}` on {} but `{}` on {}; one string must run \
                     on every configured backend: set this value in app code",
                    f.column,
                    a.1,
                    a.0.as_str(),
                    b.1,
                    b.0.as_str()
                ),
                )
            })?,
        ),
    };
    Ok(ColumnDef {
        column: f.column.clone(),
        ty: f.ty.clone(),
        nullable: f.nullable,
        max_length: f.max_length,
        primary_key: f.primary_key,
        auto: f.auto && f.primary_key,
        default,
        portable_default,
        generated_as: f.generated_as.clone(),
        comment: f.db_comment.clone(),
        case_insensitive: f.case_insensitive,
        sealed: false,
    })
}

type Spelling = (Backend, String);

/// `'{}'::jsonb` or `'[]'::jsonb` on a JSON column, as the typed default.
fn jsonb_literal(expr: &str, ty: &str) -> Option<super::state::PortableDefault> {
    let bare = expr.trim().strip_suffix("::jsonb")?;
    super::state::PortableDefault::of(bare, ty)
}

/// The model default as SQL text for every backend, folded into one string
/// (2.6). Spellings equal but for outer parens fold to the parenthesised
/// one, which every backend takes. `Err` names two backends that differ.
fn one_default(
    expr: &str,
    ty: &str,
    max_length: Option<u32>,
    backends: &[Backend],
) -> Result<String, (Spelling, Spelling)> {
    let all: Vec<Spelling> = backends
        .iter()
        .map(|&b| {
            let text =
                crate::migrate::diff::render_column_default(expr, ty, max_length, dialect(b));
            (b, text)
        })
        .collect();
    let first = all.first().expect("at least one backend").clone();
    let bare = |s: &str| -> String {
        let t = s.trim();
        match t.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
            Some(inner) if !inner.contains(['(', ')']) => inner.trim().to_owned(),
            _ => t.to_owned(),
        }
    };
    for s in &all[1..] {
        if bare(&s.1) != bare(&first.1) {
            return Err((first, s.clone()));
        }
    }
    let wrapped = all.iter().find(|s| s.1.trim().starts_with('('));
    Ok(match wrapped {
        Some(w) if all.iter().any(|s| s.1 != w.1) => w.1.clone(),
        _ => first.1,
    })
}

/// The ops of one file, the lines `make` prints, and the models state with
/// the covering indexes the chain needs.
struct Plan {
    ops: Vec<Value>,
    lines: Vec<String>,
    depends_on: Vec<String>,
    new: StateDoc,
    /// `table.column` of each required column whose `--fill` became a
    /// default the contract file drops: no one-file plan.
    fill_split: Vec<String>,
}

/// An op without `v`: the file's [`super::format::stamp`] sets it.
fn op(kind: &str, mut payload: Value) -> Value {
    let obj = payload.as_object_mut().expect("object");
    obj.insert("op".into(), json!(kind));
    payload
}

pub(crate) fn field_json(c: &ColumnDef, fk: Option<&FkDef>) -> Value {
    let mut v = serde_json::to_value(c).expect("column");
    if let Some(fk) = fk {
        v["fk"] = inline_fk(fk);
    }
    v
}

/// The op that adds (or drops) `f` on `table`, and its line: `add_fk` for
/// one column, `add_composite_fk` for several (3.3).
fn fk_op(add: bool, table: &str, f: &FkDef) -> (Value, String) {
    let (kind, payload) = match (add, f.columns.len()) {
        (true, 1) => (
            "add_fk",
            json!({"table": table, "column": f.columns[0], "fk": inline_fk(f)}),
        ),
        (false, 1) => (
            "drop_fk",
            json!({"table": table, "column": f.columns[0], "was": inline_fk(f)}),
        ),
        (true, _) => ("add_composite_fk", json!({"table": table, "fk": f})),
        (false, _) => ("drop_composite_fk", json!({"table": table, "was": f})),
    };
    let mark = if add { '+' } else { '-' };
    (
        op(kind, payload),
        format!("{mark} {kind} {table}.{}", f.name),
    )
}

pub(crate) fn inline_fk(fk: &FkDef) -> Value {
    let mut v = json!({"name": fk.name, "to": fk.to, "on": fk.on[0]});
    if fk.on_delete != OnDelete::NoAction {
        v["on_delete"] = serde_json::to_value(fk.on_delete).expect("on_delete");
    }
    if let Some(t) = &fk.to_ty {
        v["to_ty"] = json!(t);
    }
    v
}

/// The ops from `old` to `new`, ordered so each replays (4.7 step 2).
#[allow(clippy::too_many_lines)]
fn diff(
    old: &State,
    owned: &BTreeSet<String>,
    mut new: StateDoc,
    others: &BTreeMap<String, String>,
    opts: &MakeOptions,
    at: &str,
) -> Result<Plan, LoadError> {
    let fills = &opts.fills;
    let empty = TableState {
        name: String::new(),
        scope: Target::Tenant,
        schema: None,
        columns: Vec::new(),
        indexes: Vec::new(),
        checks: Vec::new(),
        fks: Vec::new(),
        comment: None,
        pg_pkey: None,
        pg_sequence: None,
    };
    let old_of = |name: &str| -> Option<&Arc<TableState>> {
        owned.contains(name).then(|| old.tables.get(name)).flatten()
    };
    // Covering indexes: an unchanged FK keeps what the chain has; a new one
    // gets `<t>_<c>_idx` when nothing covers it.
    for t in new.tables.values_mut() {
        let before = old_of(&t.name);
        // Wider FKs first: their index covers a narrower one on its lead.
        let mut fks = t.fks.clone();
        fks.sort_by_key(|f| std::cmp::Reverse(f.columns.len()));
        for fk in fks {
            // Covered when the FK columns lead an index or the primary key.
            let leads = |cols: &[&str]| {
                cols.len() >= fk.columns.len() && cols.iter().zip(&fk.columns).all(|(a, b)| a == b)
            };
            let pk: Vec<&str> = t.primary_key().collect();
            if leads(&pk)
                || t.indexes
                    .iter()
                    .any(|i| leads(&i.columns.iter().map(String::as_str).collect::<Vec<_>>()))
            {
                continue;
            }
            let unchanged = before.and_then(|b| {
                b.fks
                    .iter()
                    .find(|f| f.name == fk.name && f.columns == fk.columns)
            });
            let ix = match (unchanged, before) {
                // An FK the chain has keeps what covers it there, if anything
                // does (an adopted PG FK may have no index).
                (Some(_), Some(b)) => match b
                    .indexes
                    .iter()
                    .find(|i| leads(&i.columns.iter().map(String::as_str).collect::<Vec<_>>()))
                {
                    Some(ix) => ix.clone(),
                    None => continue,
                },
                _ => IndexDef {
                    name: pg_object_name(&t.name, Some(&fk.columns.join("_")), "idx", |_| false),
                    columns: fk.columns.clone(),
                    unique: false,
                    method: "btree".into(),
                    predicate: None,
                    include: Vec::new(),
                    skipped_on: Vec::new(),
                    constraint: false,
                },
            };
            t.indexes.push(ix);
        }
        t.indexes.sort_by(|a, b| a.name.cmp(&b.name));
    }

    let mut externs = Vec::new();
    let mut drop_fks = Vec::new();
    let mut drop_checks = Vec::new();
    let mut drop_indexes = Vec::new();
    let mut drop_columns = Vec::new();
    let mut drop_tables = Vec::new();
    let mut moves = Vec::new();
    let mut rename_columns = Vec::new();
    let mut creates = Vec::new();
    let mut add_columns = Vec::new();
    let mut alters = Vec::new();
    let mut comments = Vec::new();
    let mut add_indexes = Vec::new();
    let mut add_checks = Vec::new();
    let mut add_fks = Vec::new();
    // Each `--fill` default's drop on a required column: last, alone, so it
    // splits into contract; `fill_split` holds their `table.column`.
    let mut fill_drops = Vec::new();
    let mut fill_split = Vec::new();
    let mut lines: Vec<(usize, String)> = Vec::new();
    let mut depends_on = BTreeSet::new();
    // SQLite drops a default by a rebuild, so a split buys it nothing.
    let backends = opts.configured_backends();
    let split_fills = !opts.no_split && backends.iter().any(|b| *b != Backend::Sqlite);

    for (name, e) in &new.externs {
        let known = old.externs.get(name.as_str()).map(|x| &**x);
        if let Some(more) = e.since(known) {
            let names: Vec<&str> = more.columns.iter().map(|c| c.name.as_str()).collect();
            lines.push((
                0,
                match known {
                    None => format!("+ extern_table {name}"),
                    Some(_) => format!("+ extern_table {name} ({})", names.join(", ")),
                },
            ));
            externs.push(op(
                "extern_table",
                serde_json::to_value(more).expect("extern"),
            ));
        }
    }

    // Columns whose type changes: FKs on either side are dropped and re-added (3780).
    let mut retyped: BTreeSet<(String, String)> = BTreeSet::new();
    for (name, t) in &new.tables {
        if let Some(b) = old_of(name) {
            for c in &t.columns {
                if b.column(&c.column).is_some_and(|o| o.ty != c.ty) {
                    retyped.insert((name.clone(), c.column.clone()));
                }
            }
        }
    }
    let touches = |table: &str, fk: &FkDef| {
        fk.columns
            .iter()
            .any(|c| retyped.contains(&(table.to_owned(), c.clone())))
            || fk
                .on
                .iter()
                .any(|c| retyped.contains(&(fk.to.clone(), c.clone())))
    };

    // Tables only in old, children first: the reverse of the create order.
    // An FK a cycle holds between two of them is dropped before both.
    let gone: Vec<&TableState> = owned
        .iter()
        .filter(|n| !new.tables.contains_key(*n))
        .filter_map(|n| old.tables.get(n.as_str()).map(|t| &**t))
        .collect();
    let gone_names: BTreeSet<&str> = gone.iter().map(|t| t.name.as_str()).collect();
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    for (b, cycle) in fk_sorted(gone, |t| !gone_names.contains(t)) {
        let mut was = b.clone();
        if cycle {
            let (cut, keep): (Vec<FkDef>, Vec<FkDef>) = b.fks.iter().cloned().partition(|f| {
                f.to != b.name
                    && gone_names.contains(f.to.as_str())
                    && !placed.contains(f.to.as_str())
            });
            for f in &cut {
                let (o, line) = fk_op(false, &b.name, f);
                drop_fks.push(o);
                lines.push((1, line));
            }
            was.fks = keep;
        }
        placed.insert(&b.name);
        drop_tables.push(op(
            "drop_table",
            json!({"table": b.name, "was": serde_json::to_value(&was).expect("table")}),
        ));
        lines.push((4, format!("- drop_table {}", b.name)));
    }
    // FKs from surviving tables into dropped ones go first.
    for (name, t) in &new.tables {
        let b = old_of(name).map_or(&empty, |b| &**b);
        let mine: Vec<&FkDef> = t.fks.iter().collect();
        for f in &b.fks {
            let same = mine.iter().any(|n| *n == f);
            if !same || touches(name, f) {
                let (o, line) = fk_op(false, name, f);
                drop_fks.push(o);
                lines.push((1, line));
            }
        }
    }

    // Tables to create, in FK order; an FK into a table created later, or
    // into itself, becomes an add_fk after.
    let pending: Vec<&TableState> = new
        .tables
        .values()
        .filter(|t| old_of(&t.name).is_none())
        .collect();
    let mut exists: BTreeSet<String> = old.tables.keys().map(ToString::to_string).collect();
    let in_order = fk_sorted(pending, |t| {
        old.tables.contains_key(t) || new.externs.contains_key(t)
    });
    for (t, _) in in_order {
        // An adopted table's FKs exist already: a self-reference goes inline too.
        let inline = |f: &FkDef| {
            f.columns.len() == 1
                && if f.to == t.name {
                    opts.adopt
                } else {
                    exists.contains(&f.to) || new.externs.contains_key(&f.to)
                }
        };
        let mut fields = Vec::new();
        for c in &t.columns {
            let fk = t.fks.iter().find(|f| f.columns[0] == c.column && inline(f));
            fields.push(field_json(c, fk));
        }
        for f in &t.fks {
            if !inline(f) {
                if opts.adopt {
                    return Err(err(
                        Code::Unsupported,
                        at,
                        format!(
                            "`--adopt`: FK `{}` of `{}` cannot be inline (composite or a cycle)",
                            f.name, t.name
                        ),
                    ));
                }
                let (o, line) = fk_op(true, &t.name, f);
                add_fks.push(o);
                lines.push((11, line));
            }
            if !owned.contains(&f.to) && !new.tables.contains_key(&f.to) {
                if let Some(dep) = others.get(&f.to) {
                    depends_on.insert(dep.clone());
                }
            }
        }
        let mut table = json!({"name": t.name, "scope": t.scope.as_str(), "fields": fields});
        if let Some(c) = &t.comment {
            table["comment"] = json!(c);
        }
        if let Some(s) = &t.schema {
            table["schema"] = json!(s);
        }
        let mut payload = json!({"table": table});
        if !t.indexes.is_empty() {
            payload["indexes"] = serde_json::to_value(&t.indexes).expect("indexes");
        }
        if !t.checks.is_empty() {
            payload["checks"] = serde_json::to_value(&t.checks).expect("checks");
        }
        let kind = if opts.adopt {
            "adopt_table"
        } else {
            "create_table"
        };
        creates.push(op(kind, payload));
        lines.push((5, format!("+ {kind} {}", t.name)));
        exists.insert(t.name.clone());
    }

    // Tables in both.
    for (name, t) in &new.tables {
        let Some(b) = old_of(name) else { continue };
        refuse_primary_key_move(b, t, opts, at)?;
        if b.schema != t.schema {
            moves.push(op(
                "move_table",
                json!({"table": name, "from": b.schema, "to": t.schema}),
            ));
            let place = |s: &Option<String>| s.clone().unwrap_or_else(|| "own".into());
            lines.push((
                4,
                format!(
                    "-> move_table {name}: {} -> {}",
                    place(&b.schema),
                    place(&t.schema)
                ),
            ));
        }
        // `new column -> old column` of each rename asked for on this table.
        let mut renamed: BTreeMap<&str, &str> = BTreeMap::new();
        for (table, from, to) in opts.renames.iter().filter(|r| &r.0 == name) {
            if b.column(from).is_none() || t.column(to).is_none() || b.column(to).is_some() {
                return Err(err(
                    Code::Rename,
                    at,
                    format!(
                        "`--rename {table}.{from}:{to}`: `{from}` must be in the chain and `{to}` \
                         only in the models"
                    ),
                ));
            }
            renamed.insert(to, from);
        }
        let dropped: Vec<&ColumnDef> = b
            .columns
            .iter()
            .filter(|c| t.column(&c.column).is_none() && !renamed.values().any(|f| *f == c.column))
            .collect();
        let added: Vec<&ColumnDef> = t
            .columns
            .iter()
            .filter(|c| b.column(&c.column).is_none() && !renamed.contains_key(c.column.as_str()))
            .collect();
        if !opts.no_rename {
            if let Some((d, a)) = dropped
                .iter()
                .find_map(|d| added.iter().find(|a| a.ty == d.ty).map(|a| (d, a)))
            {
                return Err(err(
                    Code::Rename,
                    at,
                    format!(
                        "`{name}`: `{}` goes and `{}` comes, both `{}`. A rename keeps the data: \
                         give `--rename {name}.{}:{}`, or `--no-rename` to drop and add",
                        d.column, a.column, a.ty, d.column, a.column
                    ),
                ));
            }
        }
        for c in dropped {
            drop_columns.push(op(
                "drop_column",
                json!({"table": name, "column": c.column, "was": field_json(c, None)}),
            ));
            lines.push((3, format!("- drop_column {name}.{}", c.column)));
        }
        for (to, from) in &renamed {
            rename_columns.push(op(
                "rename_column",
                json!({"table": name, "from": from, "to": to}),
            ));
            lines.push((3, format!("-> rename_column {name}.{from} -> {to}")));
        }
        for c in &t.columns {
            let before = match renamed.get(c.column.as_str()) {
                Some(from) => b.column(from).map(|o| ColumnDef {
                    column: c.column.clone(),
                    ..o.clone()
                }),
                None => b.column(&c.column).cloned(),
            };
            match before {
                None => {
                    let key = format!("{name}.{}", c.column);
                    let mut payload = json!({"table": name, "column": field_json(c, None)});
                    let fill = fills.get(&key);
                    if fill.is_some() && c.generated_as.is_some() {
                        return Err(err(
                            Code::Fill,
                            at,
                            format!(
                                "`--fill {key}`: the database computes a generated column; leave \
                                 the flag out"
                            ),
                        ));
                    }
                    // `fill` is only for a required column; any other takes the
                    // fill as a temporary default, its own restored in this file.
                    if let Some(fill) = fill.filter(|_| !c.required() || split_fills) {
                        let lit =
                            super::fill::FillLiteral::parse(fill, c, &backends).map_err(|why| {
                                let fix = if c.required() {
                                    format!(
                                        "cannot stay as a default until the contract file: \
                                         {why}. Give a literal, or `--no-split` to fill in one \
                                         step (old code then fails to insert)"
                                    )
                                } else {
                                    format!(
                                        "cannot be a temporary default: {why}. Give a literal, \
                                         or backfill the column in a `data_sql` step"
                                    )
                                };
                                err(Code::Fill, at, format!("`--fill {key}={fill}` {fix}"))
                            })?;
                        let with = lit.on(c);
                        payload["column"] = field_json(&with, None);
                        let restore = op(
                            "alter_column",
                            json!({"table": name, "column": c.column, "changes": changes(&with, c)}),
                        );
                        if c.required() {
                            fill_drops.push(restore);
                            fill_split.push(key.clone());
                            lines.push((
                                12,
                                format!("~ alter_column {key} (drop the fill default)"),
                            ));
                        } else if with != *c {
                            alters.push(restore);
                            lines.push((7, format!("~ alter_column {key} (end the fill default)")));
                        }
                    } else if let Some(fill) = fill {
                        payload["fill"] = json!(fill);
                    } else if c.required() {
                        return Err(err(
                            Code::Fill,
                            at,
                            format!(
                                "`{key}` is NOT NULL with no default on an existing table: give \
                                 `--fill {key}=<sql>` or a default"
                            ),
                        ));
                    }
                    add_columns.push(op("add_column", payload));
                    lines.push((6, format!("+ add_column {key}")));
                }
                Some(o) if &o != c => {
                    alters.push(op(
                        "alter_column",
                        json!({"table": name, "column": c.column, "changes": changes(&o, c)}),
                    ));
                    lines.push((7, format!("~ alter_column {name}.{}", c.column)));
                }
                Some(_) => {}
            }
        }
        if b.comment != t.comment {
            comments.push(op(
                "alter_table_comment",
                json!({"table": name, "from": b.comment, "to": t.comment}),
            ));
            lines.push((8, format!("~ alter_table_comment {name}")));
        }
        for i in &b.indexes {
            if !t.indexes.iter().any(|n| n.normalised() == i.normalised()) {
                drop_indexes.push(op(
                    "drop_index",
                    json!({"table": name, "name": i.name, "was": serde_json::to_value(i).expect("index")}),
                ));
                lines.push((2, format!("- drop_index {name}.{}", i.name)));
            }
        }
        for i in &t.indexes {
            if !b.indexes.iter().any(|o| o.normalised() == i.normalised()) {
                let mut payload = serde_json::to_value(i).expect("index");
                payload["table"] = json!(name);
                add_indexes.push(op("add_index", payload));
                lines.push((9, format!("+ add_index {name}.{}", i.name)));
            }
        }
        for c in &b.checks {
            if !t.checks.contains(c) {
                drop_checks.push(op(
                    "drop_check",
                    json!({"table": name, "name": c.name, "was": c.body}),
                ));
                lines.push((1, format!("- drop_check {name}.{}", c.name)));
            }
        }
        for c in &t.checks {
            if !b.checks.contains(c) {
                let mut payload = serde_json::to_value(c).expect("check");
                payload["table"] = json!(name);
                add_checks.push(op("add_check", payload));
                lines.push((10, format!("+ add_check {name}.{}", c.name)));
            }
        }
        for f in &t.fks {
            if !b.fks.contains(f) || touches(name, f) {
                let (o, line) = fk_op(true, name, f);
                add_fks.push(o);
                lines.push((11, line));
                if !owned.contains(&f.to) && !new.tables.contains_key(&f.to) {
                    if let Some(dep) = others.get(&f.to) {
                        depends_on.insert(dep.clone());
                    }
                }
            }
        }
    }
    // Drop dependants first: tables that others pointed at go last.
    drop_tables.reverse();
    let mut ops: Vec<Value> = [
        externs,
        drop_fks,
        drop_checks,
        drop_indexes,
        drop_columns,
        drop_tables,
        moves,
        rename_columns,
        creates,
        add_columns,
        alters,
        comments,
        add_indexes,
        add_checks,
        add_fks,
    ]
    .into_iter()
    .flatten()
    .collect();
    ops.extend(fill_drops);
    lines.sort_by_key(|(k, _)| *k);
    Ok(Plan {
        fill_split,
        ops,
        lines: lines.into_iter().map(|(_, l)| l).collect(),
        depends_on: depends_on.into_iter().collect(),
        new,
    })
}

pub(crate) fn changes(o: &ColumnDef, c: &ColumnDef) -> Value {
    let mut m = serde_json::Map::new();
    for ((k, from), (_, to)) in alterable(o).into_iter().zip(alterable(c)) {
        if from != to {
            m.insert(k.into(), json!({"from": from, "to": to}));
        }
    }
    Value::Object(m)
}

/// The keys of `alter_column`'s `changes`, with `c`'s value of each.
pub(crate) fn alterable(c: &ColumnDef) -> [(&'static str, Value); 11] {
    [
        ("ty", json!(c.ty)),
        ("nullable", json!(c.nullable)),
        ("default", json!(c.default)),
        ("portable_default", json!(c.portable_default)),
        ("max_length", json!(c.max_length)),
        ("comment", json!(c.comment)),
        ("case_insensitive", json!(c.case_insensitive)),
        ("primary_key", json!(c.primary_key)),
        ("auto", json!(c.auto)),
        ("generated_as", json!(c.generated_as)),
        ("sealed", json!(c.sealed)),
    ]
}

/// A primary key the files and the models disagree on: replay cannot move
/// one, so `make` refuses with the way out (an m2m junction becoming a
/// through model is the usual case).
fn refuse_primary_key_move(
    b: &TableState,
    t: &TableState,
    opts: &MakeOptions,
    at: &str,
) -> Result<(), LoadError> {
    let name = &t.name;
    let renamed = |c: &str| -> String {
        opts.renames
            .iter()
            .find(|r| &r.0 == name && r.2 == c)
            .map_or_else(|| c.to_owned(), |r| r.1.clone())
    };
    let was: Vec<String> = b.primary_key().map(str::to_owned).collect();
    let now: Vec<String> = t.primary_key().map(renamed).collect();
    if was == now {
        return Ok(());
    }
    Err(err(
        Code::Unsupported,
        at,
        format!(
            "`{name}`: the primary key moves from ({}) to ({}), which no v2 op does; \
             to turn an m2m junction into a through model, follow \"Switching an \
             existing junction to a through model\" in docs/models.md",
            was.join(", "),
            now.join(", ")
        ),
    ))
}

/// `create_<t>` for one new table, `initial` for a first file, else `changes`.
fn slug_of(plan: &Plan, first: bool) -> String {
    let creates: Vec<&str> = plan
        .ops
        .iter()
        .filter(|o| o["op"] == "create_table")
        .filter_map(|o| o["table"]["name"].as_str())
        .collect();
    let raw = if first {
        "initial".to_owned()
    } else if plan.ops.len() == 1 {
        let o = &plan.ops[0];
        let kind = o["op"].as_str().unwrap_or("change");
        let what = o["table"]["name"]
            .as_str()
            .or_else(|| o["table"].as_str())
            .unwrap_or("");
        let col = o["column"]["column"]
            .as_str()
            .or_else(|| o["column"].as_str())
            .map(|c| format!("_{c}"))
            .unwrap_or_default();
        format!("{kind}_{what}{col}")
    } else if creates.len() == plan.ops.len() && creates.len() == 1 {
        format!("create_{}", creates[0])
    } else {
        "changes".to_owned()
    };
    let mut s: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    s.truncate(50);
    s
}

/// The project models `make` reads (`Some(app)`: that app's), by app label,
/// picked as `SchemaSnapshot::from_registry{,_for_app}` picks them.
pub(crate) fn models_seen(app: Option<&str>) -> BTreeMap<Option<&'static str>, Vec<&'static str>> {
    use crate::core::ModelEntry;
    let entries = inventory::iter::<ModelEntry>
        .into_iter()
        .filter(|e| app.is_none_or(|a| e.resolved_app_label() == Some(a)))
        .filter(|e| e.schema.owns_table());
    let mut seen: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for e in crate::migrate::snapshot::one_owner_per_table(entries) {
        if !TableOwner::is_framework(e.schema.table) {
            seen.entry(e.resolved_app_label())
                .or_default()
                .push(e.schema.name);
        }
    }
    seen.values_mut().for_each(|models| models.sort_unstable());
    seen
}

/// `make`'s lines on `seen`, and a warning for each of `apps` with no model:
/// the linker drops a model nothing references, and `make` would see none.
pub(crate) fn seen_report(
    seen: &BTreeMap<Option<&str>, Vec<&str>>,
    apps: &[String],
) -> Vec<String> {
    let total: usize = seen.values().map(Vec::len).sum();
    let mut lines = vec![if total == 0 {
        "Models seen: none".to_owned()
    } else {
        format!("Models seen ({total}):")
    }];
    for (app, models) in seen {
        lines.push(format!(
            "  {}: {}",
            app.unwrap_or("(no app)"),
            models.join(", ")
        ));
    }
    for app in apps
        .iter()
        .filter(|a| !seen.contains_key(&Some(a.as_str())))
    {
        lines.push(format!(
            "warning: app `{app}` has no registered models; the linker drops a model \
             nothing in the binary references (e.g. add `let _ = std::any::type_name::<MyModel>();` to main)"
        ));
    }
    lines
}

#[cfg(test)]
#[path = "make_tests.rs"]
mod tests;
