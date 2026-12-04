//! `makemigrations`, empty and data migrations, `add-data-op`.

use super::*;

pub(super) fn makemigrations<W: Write>(
    dir: &Path,
    args: &[String],
    w: &mut W,
) -> Result<(), MigrateError> {
    let mut empty = false;
    let mut merge = false;
    let mut drops = crate::migrate::make::DropAndAdd::Refuse;
    let mut name: Option<String> = None;
    let mut app: Option<String> = None;
    let mut scope_override: Option<crate::core::ModelScope> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--empty" => empty = true,
            "--merge" => merge = true,
            "--drop-and-add" => drops = crate::migrate::make::DropAndAdd::Allow,
            "--app" => {
                app = Some(iter.next().cloned().ok_or_else(|| {
                    MigrateError::Validation("--app requires an app name".into())
                })?);
            }
            "--scope" => {
                let raw = iter.next().cloned().ok_or_else(|| {
                    MigrateError::Validation("--scope requires \"registry\" or \"tenant\"".into())
                })?;
                scope_override =
                    Some(crate::core::ModelScope::from_str(&raw).ok_or_else(|| {
                        MigrateError::Validation(format!(
                            "--scope must be \"registry\" or \"tenant\", got {raw:?}"
                        ))
                    })?);
            }
            "--help" | "-h" => {
                writeln!(
                    w,
                    "makemigrations [name]                  diff registry, write next file in <dir>\n\
                     makemigrations --app <app> [name]      diff one app, write to <project_root>/<app>/migrations/\n\
                     makemigrations --scope <s> [name]      <s> = registry|tenant; one file with that MigrationScope\n\
                     makemigrations --empty <name>          empty scaffold for data ops (--scope picks the chain)\n\
                     makemigrations --merge                 reconcile a divergent chain (two leaves\n\
                                                            on the same parent) by writing an empty\n\
                                                            NNNN_merge.json\n\
                     makemigrations --drop-and-add          write a dropped column beside a new one of\n\
                                                            the same type, or a dropped table beside a new\n\
                                                            one with its columns, as drop + add (deletes\n\
                                                            its data); refused by default as a likely rename\n\
                     \n\
                     In tenancy projects (any registered model with scope = \"registry\"),\n\
                     a flagless makemigrations splits the diff into TWO files — one for\n\
                     registry-scoped models, one for tenant-scoped — so framework tables\n\
                     don't bleed across scopes when migrate-tenants fans out."
                )?;
                return Ok(());
            }
            other if other.starts_with('-') => {
                return Err(unknown_flag(other));
            }
            other => {
                if name.is_some() {
                    return Err(unexpected_positional(other));
                }
                name = Some(other.to_owned());
            }
        }
    }

    if merge {
        if empty || name.is_some() || app.is_some() || scope_override.is_some() {
            return Err(MigrateError::Validation(
                "makemigrations --merge does not combine with --empty / --app / --scope / [name]"
                    .into(),
            ));
        }
        return run_merge(dir, w);
    }

    if empty {
        let Some(n) = name else {
            return Err(MigrateError::Validation(
                "makemigrations --empty requires a name".into(),
            ));
        };
        let scope = match scope_override {
            Some(crate::core::ModelScope::Registry) => crate::migrate::MigrationScope::Registry,
            Some(crate::core::ModelScope::Tenant) | None => crate::migrate::MigrationScope::Tenant,
        };
        let mig = make_empty_in_scope(dir, &n, scope)?;
        writeln!(
            w,
            "wrote {} (empty scaffold — fill in `forward` with data ops)",
            file_path(dir, &mig.name).display()
        )?;
        return Ok(());
    }

    // Per-app makemigrations (slice 9.0g): filter inventory to models
    // whose `resolved_app_label()` matches `<app>` and write the
    // result under `<project_root>/<app>/migrations/`. The `dir`
    // argument's parent is the project root so existing manage CLI
    // wiring (which passes the flat `migrations/` dir) keeps working.
    if let Some(app_name) = app {
        let project_root = dir.parent().unwrap_or(dir);
        match crate::migrate::make::make_migrations_for_app_with(project_root, &app_name, name.as_deref(), drops)? {
            Some(mig) => {
                let app_dir = project_root.join(&app_name).join("migrations");
                writeln!(w, "wrote {}", file_path(&app_dir, &mig.name).display())?;
                for op in &mig.forward {
                    writeln!(w, "    + {}", describe_op(op))?;
                }
            }
            None => writeln!(
                w,
                "app `{app_name}`: no changes — models match latest snapshot (or no models with this app_label)"
            )?,
        }
        return Ok(());
    }

    // Explicit scope flag — emit exactly one file in that scope.
    if let Some(scope) = scope_override {
        return write_scoped_migration(dir, scope, name.as_deref(), drops, w);
    }

    // Auto-detect: if any registered model is `scope = "registry"`,
    // we're in a tenancy project. Run BOTH scopes so framework
    // registry tables get their own file and user's tenant models
    // get theirs. Each scope is a no-op when nothing in that scope
    // changed; the user sees one or two "wrote ..." lines.
    if has_registry_models() {
        // Framework ("system app") migrations first — the framework's own
        // `rustango_*` tables are generated into `<project_root>/system/
        // migrations/` (registry + tenant scope), replacing the
        // hand-written bootstrap/ensure DDL. Silent when the framework
        // schema is unchanged (the common case for app developers).
        // Every file is planned first: a refused scope writes none.
        let run = crate::migrate::make::make_migrations_tenancy(dir, name.as_deref(), drops)?;
        let project_root = dir.parent().unwrap_or(dir);
        for (scope, m) in &run.system {
            writeln!(
                w,
                "wrote {} (system/{} scope)",
                file_path(&project_root.join("system").join("migrations"), &m.name).display(),
                scope.as_str(),
            )?;
            for op in &m.forward {
                writeln!(w, "    + {}", describe_op(op))?;
            }
        }
        for (scope, mig) in &run.app {
            match mig {
                Some(m) => {
                    writeln!(
                        w,
                        "wrote {} ({} scope)",
                        file_path(dir, &m.name).display(),
                        scope.as_str(),
                    )?;
                    for op in &m.forward {
                        writeln!(w, "    + {}", describe_op(op))?;
                    }
                }
                None => writeln!(w, "no changes for {} scope", scope.as_str(),)?,
            }
        }
        return Ok(());
    }

    // Single-tenant (no registry-scoped models): one migration covering
    // every registered model — the v0.24.x behavior.
    match crate::migrate::make::make_migrations_with(dir, name.as_deref(), drops)? {
        Some(mig) => {
            writeln!(w, "wrote {}", file_path(dir, &mig.name).display())?;
            for op in &mig.forward {
                writeln!(w, "    + {}", describe_op(op))?;
            }
        }
        None => writeln!(w, "no changes — registry matches latest snapshot")?,
    }
    Ok(())
}

/// A migrated registry model marks a tenancy project. Unmanaged ones
/// don't: `Translation` is registry-scoped in every build (#2360).
pub(super) fn has_registry_models() -> bool {
    inventory::iter::<crate::core::ModelEntry>
        .into_iter()
        .any(|e| e.schema.scope == crate::core::ModelScope::Registry && e.schema.managed)
}

pub(super) fn write_scoped_migration<W: Write>(
    dir: &Path,
    scope: crate::core::ModelScope,
    name: Option<&str>,
    drops: crate::migrate::make::DropAndAdd,
    w: &mut W,
) -> Result<(), MigrateError> {
    match crate::migrate::make::make_migrations_for_scope_with(dir, scope, name, drops)? {
        Some(mig) => {
            writeln!(
                w,
                "wrote {} ({} scope)",
                file_path(dir, &mig.name).display(),
                scope.as_str(),
            )?;
            for op in &mig.forward {
                writeln!(w, "    + {}", describe_op(op))?;
            }
        }
        None => writeln!(
            w,
            "no changes — {} models match latest snapshot",
            scope.as_str(),
        )?,
    }
    Ok(())
}

/// `makemigrations --merge` — issue #346. Reconcile divergent
/// migration history by writing an empty-forward marker file.
pub(super) fn run_merge<W: Write>(dir: &Path, w: &mut W) -> Result<(), MigrateError> {
    match crate::migrate::make::make_merge_migration(dir)? {
        Some(mig) => {
            writeln!(w, "wrote {}", file_path(dir, &mig.name).display())?;
            writeln!(
                w,
                "    merge node — empty `forward`, anchors the chain after divergent leaves"
            )?;
        }
        None => writeln!(
            w,
            "no merge needed — chain has at most one leaf (the history is already linear)"
        )?,
    }
    Ok(())
}

/// `add-data-op` subcommand handler.
pub(super) fn add_data_op_cmd<W: Write>(
    dir: &Path,
    args: &[String],
    w: &mut W,
) -> Result<(), MigrateError> {
    let mut sql: Option<String> = None;
    let mut reverse_sql: Option<String> = None;
    let mut name: Option<String> = None;
    let mut to: Option<String> = None;
    let mut scope: Option<crate::migrate::MigrationScope> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--scope" => {
                let raw = iter.next().ok_or_else(|| {
                    MigrateError::Validation("--scope requires \"registry\" or \"tenant\"".into())
                })?;
                scope = match crate::core::ModelScope::from_str(raw) {
                    Some(crate::core::ModelScope::Registry) => {
                        Some(crate::migrate::MigrationScope::Registry)
                    }
                    Some(crate::core::ModelScope::Tenant) => {
                        Some(crate::migrate::MigrationScope::Tenant)
                    }
                    None => {
                        return Err(MigrateError::Validation(format!(
                            "--scope must be \"registry\" or \"tenant\", got {raw:?}"
                        )))
                    }
                };
            }
            "--sql" => {
                sql = Some(iter.next().cloned().ok_or_else(|| missing_value("--sql"))?);
            }
            "--reverse-sql" => {
                reverse_sql = Some(
                    iter.next()
                        .cloned()
                        .ok_or_else(|| missing_value("--reverse-sql"))?,
                );
            }
            "--name" => {
                name = Some(
                    iter.next()
                        .cloned()
                        .ok_or_else(|| missing_value("--name"))?,
                );
            }
            "--to" => {
                to = Some(iter.next().cloned().ok_or_else(|| {
                    MigrateError::Validation("--to requires a migration name".into())
                })?);
            }
            "--help" | "-h" => {
                writeln!(
                    w,
                    "add-data-op --sql <SQL> [--reverse-sql <SQL>] [--name <name>] [--to <migration> | --scope <s>]"
                )?;
                return Ok(());
            }
            other if other.starts_with('-') => {
                return Err(unknown_flag(other));
            }
            other => {
                return Err(MigrateError::Validation(format!(
                    "unexpected argument: `{other}` — use --sql, --reverse-sql, --name, --to, --scope"
                )));
            }
        }
    }

    let sql = sql.ok_or_else(|| MigrateError::Validation("--sql is required".into()))?;

    if let Some(migration_name) = to {
        if scope.is_some() {
            return Err(MigrateError::Validation(
                "--to appends to that file; it does not combine with --scope".into(),
            ));
        }
        append_data_op(dir, &migration_name, &sql, reverse_sql.as_deref())?;
        writeln!(w, "appended data op to {migration_name}.json")?;
    } else {
        let name = name.unwrap_or_else(|| "data_op".to_owned());
        let mig = make_data_migration_in_scope(
            dir,
            &name,
            &sql,
            reverse_sql.as_deref(),
            scope.unwrap_or_default(),
        )?;
        let rev_note = if reverse_sql.is_some() {
            " (reversible)"
        } else {
            " (irreversible)"
        };
        writeln!(w, "wrote {}{rev_note}", file_path(dir, &mig.name).display())?;
    }
    Ok(())
}

pub(super) fn describe_op(op: &Operation) -> String {
    match op {
        Operation::Schema(c) => format!("{c:?}"),
        Operation::Data(d) => {
            let head: String = d.sql.chars().take(60).collect();
            let ellipsis = if d.sql.chars().count() > 60 {
                "…"
            } else {
                ""
            };
            format!("data: {head}{ellipsis}")
        }
        Operation::Callback(c) => format!("callback: {}", c.name),
    }
}
