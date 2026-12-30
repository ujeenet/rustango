//! Testing data steps (5.7): a database at the state just before a step,
//! then up, down and the checks a step must pass.

use std::collections::BTreeMap;
use std::path::Path;

use super::format::Op;
use super::replay::{apply, apply_file, Created, Ctx};
use super::state::{State, Target};
use super::step::{run_step, HistRow, Scope, StepCtx, StepFn};
use crate::sql::Pool;

/// One data step, on a database built at the state before it.
pub struct StepTest {
    pool: Pool,
    scope: Scope,
    up: StepFn,
    down: Option<StepFn>,
    /// The scratch database [`at_url`] made; dropped with the test.
    #[allow(dead_code)] // Held for its `Drop`.
    scratch: Option<Scratch>,
}

/// A database of one test's own, removed on drop.
struct Scratch {
    /// Server: the admin URL and the drop statement. SQLite: the file.
    server: Option<(String, String)>,
    file: Option<std::path::PathBuf>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(f) = self.file.take() {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", f.display()));
            }
        }
        let Some((admin_url, sql)) = self.server.take() else {
            return;
        };
        // Own thread and runtime: this may run inside the test's runtime.
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async {
                if let Ok(admin) = Pool::connect(&admin_url).await {
                    let _ = crate::sql::raw_execute_pool(&sql, Vec::new(), &admin).await;
                    admin.close().await;
                }
            });
        })
        .join();
    }
}

/// [`at`] on a scratch database of its own, made on `url`'s server (a
/// temporary file for SQLite) and removed when the test ends: tests share
/// one URL, in parallel too.
///
/// # Errors
/// As [`at`]; the server refuses `CREATE DATABASE`.
pub async fn at_url(url: &str, dir: &Path, app: &str, step_id: &str) -> Result<StepTest, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let slug = format!("rgo-step-{}-{nanos}-{n}", std::process::id());
    let (pool, scratch) = if url.starts_with("sqlite:") {
        let file = std::env::temp_dir().join(format!("{slug}.db"));
        let pool = Pool::connect(&format!("sqlite:{}?mode=rwc", file.display()))
            .await
            .map_err(|e| e.to_string())?;
        (
            pool,
            Scratch {
                server: None,
                file: Some(file),
            },
        )
    } else {
        let name = crate::sql::server::DatabaseName::new(slug).map_err(|e| e.to_string())?;
        let admin = Pool::connect(url).await.map_err(|e| e.to_string())?;
        let d = admin.dialect();
        let create = d
            .create_database_sql(&name, None)
            .ok_or("this backend has no databases")?;
        let drop = d
            .force_drop_database_sql(&name)
            .or_else(|| d.drop_database_sql(&name))
            .ok_or("this backend has no databases")?;
        crate::sql::raw_execute_pool(&create, Vec::new(), &admin)
            .await
            .map_err(|e| format!("{create}: {e}"))?;
        admin.close().await;
        let scratch = Scratch {
            server: Some((url.to_owned(), drop)),
            file: None,
        };
        let (main, query) = url
            .split_once('?')
            .map_or((url, None), |(m, q)| (m, Some(q)));
        let (scheme, rest) = main.split_once("://").ok_or("a URL with `://`")?;
        let authority = rest.split_once('/').map_or(rest, |(a, _)| a);
        let query = query.map_or(String::new(), |q| format!("?{q}"));
        let own = format!("{scheme}://{authority}/{}{query}", name.as_str());
        (
            Pool::connect(&own).await.map_err(|e| e.to_string())?,
            scratch,
        )
    };
    let mut t = at(&pool, dir, app, step_id).await?;
    t.scratch = Some(scratch);
    Ok(t)
}

/// Build the tables of the project around `dir` as they are just before
/// the `data_rust` op `step_id` of `app`, on the empty database of `pool`,
/// and bind that op's registered step.
///
/// # Errors
/// No such op, no registered step, a load error, or the driver.
pub async fn at(pool: &Pool, dir: &Path, app: &str, step_id: &str) -> Result<StepTest, String> {
    let project = super::load::load_project(dir).map_err(|e| e.to_string())?;
    // The chain that holds the op, and the one that runs before it there.
    let holder = project
        .files
        .iter()
        .find(|f| {
            f.file.app == app
                && f.file
                    .operations
                    .iter()
                    .any(|e| matches!(&e.op, Op::DataRust { id, .. } if id == step_id))
        })
        .ok_or_else(|| format!("no data_rust op `{app}:{step_id}`"))?;
    let opts = super::run::Options {
        run_as: match holder.file.target {
            Target::Registry => super::run::RunAs::Registry,
            _ => super::run::RunAs::Single,
        },
        database: holder.file.database.clone(),
        ..super::run::Options::default()
    };
    let mut before: Vec<State> = Vec::new();
    let mut state = State::default();
    let mut found = None;
    'files: for &chain in opts.chains() {
        let ctx = Ctx {
            target: chain,
            registry: None,
        };
        // Each chain replays on a state of its own.
        before.push(std::mem::take(&mut state));
        for i in super::load::chain(&project, chain, opts.database.as_deref()) {
            let f = &project.files[i];
            if f.file.app != app {
                apply_file(&mut state, &f.file, &f.at, &ctx).map_err(|e| e.to_string())?;
                continue;
            }
            // A squash checkpoint brings its state whole; its kept ops run after it.
            if f.file.kind == super::format::Kind::Checkpoint {
                apply_file(&mut state, &f.file, &f.at, &ctx).map_err(|e| e.to_string())?;
            }
            let mut created = Created::default();
            for (n, env) in f.file.operations.iter().enumerate() {
                if let Op::DataRust { id, tables, .. } = &env.op {
                    if id == step_id {
                        found = Some(tables.clone());
                        break 'files;
                    }
                }
                if f.file.kind == super::format::Kind::Checkpoint {
                    continue;
                }
                let at = format!("{}#/operations/{n}", f.at);
                apply(&mut state, &env.op, &at, &ctx, &mut created).map_err(|e| e.to_string())?;
            }
        }
    }
    let footprint = found.ok_or_else(|| format!("no data_rust op `{app}:{step_id}`"))?;
    let step = super::step::registered(app, step_id)
        .into_iter()
        .next()
        .ok_or_else(|| format!("no `#[data_step(app = \"{app}\", id = \"{step_id}\")]`"))?;
    let b = super::run::backend_of(pool);
    for st in before.iter().chain([&state]) {
        install(pool, st, b).await?;
    }
    let scope = Scope {
        app: app.to_owned(),
        tables: footprint
            .tables()
            .filter_map(|t| state.tables.get(t).map(|ts| (t.to_owned(), (**ts).clone())))
            .collect(),
        footprint,
        undo: None,
    };
    Ok(StepTest {
        pool: pool.clone(),
        scope,
        up: step.up,
        down: step.down,
        scratch: None,
    })
}

/// Make `state`'s tables on `pool`.
async fn install(pool: &Pool, state: &State, b: super::state::Backend) -> Result<(), String> {
    let mut externs = State::default();
    externs.externs.clone_from(&state.externs);
    let tables = super::run::fk_order(state, &externs, "testing").map_err(|e| e.to_string())?;
    let place = super::render::Place::Logical;
    for u in super::render::render_install(&externs, &tables, "testing", b, place)
        .map_err(|e| e.to_string())?
    {
        for s in &u.sql {
            crate::sql::raw_execute_pool(s, Vec::new(), pool)
                .await
                .map_err(|e| format!("{s}: {e}"))?;
        }
    }
    Ok(())
}

impl StepTest {
    /// The database's pool, to seed rows and check them.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    async fn unit(&self, f: StepFn, commit: bool) -> Result<(), String> {
        let mut conn = self.pool.acquire().await.map_err(|e| e.to_string())?;
        conn.close_on_drop();
        let tx = conn.begin_write().await.map_err(|e| e.to_string())?;
        let (tx, r) = run_step(tx, self.scope.clone(), move |ctx: &mut StepCtx<'_>| {
            Box::pin(async move { f(ctx, super::step::Batch::whole()).await.map(drop) })
        })
        .await;
        match r {
            Ok(()) if commit => tx.commit().await.map_err(|e| e.to_string()),
            Ok(()) => tx.rollback().await.map_err(|e| e.to_string()),
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e.to_string())
            }
        }
    }

    /// Run `up` in one unit, as the runner does.
    ///
    /// # Errors
    /// The step's error; the unit is rolled back.
    pub async fn up(&self) -> Result<(), String> {
        self.unit(self.up, true).await
    }

    /// Run `down` in one unit.
    ///
    /// # Errors
    /// No `down`, or the step's error.
    pub async fn down(&self) -> Result<(), String> {
        let f = self.down.ok_or("this step has no `down`")?;
        self.unit(f, true).await
    }

    /// Every footprint table's rows, by key.
    ///
    /// # Errors
    /// The driver, or a bad cell.
    pub async fn dump(&self) -> Result<BTreeMap<String, Vec<HistRow>>, String> {
        let mut conn = self.pool.acquire().await.map_err(|e| e.to_string())?;
        let tx = conn.begin().await.map_err(|e| e.to_string())?;
        let mut ctx = StepCtx::new(tx, self.scope.clone());
        let mut out = BTreeMap::new();
        for (name, t) in &self.scope.tables {
            let mut q = ctx.table(name).map_err(|e| e.to_string())?.query();
            for k in t
                .primary_key()
                .chain(t.columns.iter().map(|c| c.column.as_str()))
            {
                q = q.order_by(k, false);
            }
            let rows = q.fetch(&mut ctx).await.map_err(|e| e.to_string())?;
            out.insert(name.clone(), rows);
        }
        ctx.tx.rollback().await.map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// Up then down leaves the footprint tables as they were.
    ///
    /// # Errors
    /// A step error, or the rows differ.
    pub async fn assert_prefix_down(&self) -> Result<(), String> {
        let before = self.dump().await?;
        self.up().await?;
        self.down().await?;
        let after = self.dump().await?;
        if before == after {
            Ok(())
        } else {
            Err(format!(
                "down did not restore the rows:\nbefore {before:?}\nafter  {after:?}"
            ))
        }
    }

    /// A run cut off before its commit, then run again, ends where one
    /// full run ends.
    ///
    /// # Errors
    /// A step error, or the rows differ.
    pub async fn assert_resume_equals_full(&self) -> Result<(), String> {
        self.up().await?;
        let full = self.dump().await?;
        self.down().await?;
        // Cut off: the unit runs and is rolled back, as a crash before commit.
        self.unit(self.up, false).await?;
        self.up().await?;
        let resumed = self.dump().await?;
        if full == resumed {
            Ok(())
        } else {
            Err(format!(
                "a resumed run differs:\nfull    {full:?}\nresumed {resumed:?}"
            ))
        }
    }
}

/// A step context on `pool` over `tables`, every one read and written,
/// outside any run: to exercise [`super::HistTable`] directly. Finish it
/// with [`end`].
///
/// # Errors
/// A table type this build cannot read, or the driver.
pub async fn session(
    pool: &Pool,
    app: &str,
    tables: &[crate::migrate::snapshot::TableSnapshot],
) -> Result<StepCtx<'static>, String> {
    let b = super::run::backend_of(pool);
    let snap = crate::migrate::snapshot::SchemaSnapshot::default();
    let mut scope = Scope {
        app: app.to_owned(),
        ..Scope::default()
    };
    for t in tables {
        let ts = super::make::table_of(t, &snap, &[b], "testing").map_err(|e| e.to_string())?;
        scope.footprint.read.push(t.name.clone());
        scope.footprint.write.push(t.name.clone());
        scope.tables.insert(t.name.clone(), ts);
    }
    let tx = crate::sql::transaction_pool(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(StepCtx::new(tx, scope))
}

/// Commit or roll back a [`session`].
///
/// # Errors
/// The driver.
pub async fn end(mut ctx: StepCtx<'static>, commit: bool) -> Result<(), String> {
    if commit {
        // As at a unit's end: PG sequences move past explicit auto keys.
        ctx.reset_sequences().await.map_err(|e| e.to_string())?;
        ctx.tx.commit().await.map_err(|e| e.to_string())
    } else {
        ctx.tx.rollback().await.map_err(|e| e.to_string())
    }
}
