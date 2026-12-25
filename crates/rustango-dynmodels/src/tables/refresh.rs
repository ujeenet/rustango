//! Filling a summary table. It needs only the right to change rows, so a job
//! with a tenant's own login does it.

use std::time::Duration;

use rustango::__dynmodels::{is_stale_table, within, Asks, Stopped};
use rustango::core::{Column as _, DeleteQuery, WhereExpr};
use rustango::sql::{DialectKind, FetcherPool as _, Pool, UpdaterPool as _};
use rustango::Auto;

use super::ask::{ask, specs_of, Names};
use super::models::{DynRefresh, DynState, DynTable, KINDS};
use crate::check::invalid;
use crate::spec::DynModelSpec;
use crate::{DynIdent, DynModel, DynModelError, DynQuerySpec, DynSource, ReflectOptions};

/// The longest one refresh may take, before the database stops it. SQLite lets
/// nobody else write meanwhile.
const LONGEST: Duration = Duration::from_secs(600);
const LONGEST_SQLITE: Duration = Duration::from_secs(60);

/// Ask the query of the summary table `name` again and keep the new answer.
/// Everyone reads the old rows until the new ones are all there; when it fails
/// they stay, and [`DynRefresh::error`] says why.
///
/// `pool` is the tenant's own, as a job has it. Two calls at once run one after
/// the other, and a call that is repeated does no harm.
///
/// # Errors
/// [`DynModelError::NotFound`], [`DynModelError::InvalidSpec`] when it is no
/// summary table, [`DynModelError::HalfDone`] while a change of it or of a
/// table it reads is not finished, [`DynModelError::TooSlow`], else the
/// database's own error.
pub async fn refresh_summary(name: &str, pool: &Pool) -> Result<DynRefresh, DynModelError> {
    refresh_within(limit_of(pool), name, pool, Shown::All).await
}

/// [`refresh_summary`] where the options of `specs` hide columns: a question
/// that reads one is not asked.
#[cfg(feature = "console")]
pub(crate) async fn refresh_shown(
    name: &str,
    specs: &crate::DynSpecs,
    pool: &Pool,
) -> Result<DynRefresh, DynModelError> {
    let shown = Shown::By(Box::new(specs.clone()));
    refresh_within(limit_of(pool), name, pool, shown).await
}

/// Which columns a refresh may read.
pub(super) enum Shown {
    All,
    #[cfg(feature = "console")]
    By(Box<crate::DynSpecs>),
}

impl Shown {
    /// Whether the question of `spec` may be asked.
    #[cfg_attr(
        not(feature = "console"),
        allow(unused_variables, clippy::unused_async)
    )]
    async fn check(&self, spec: &DynModelSpec, pool: &Pool) -> Result<(), DynModelError> {
        match self {
            Self::All => Ok(()),
            #[cfg(feature = "console")]
            Self::By(specs) => {
                let hidden = specs.hidden(spec, pool).await?.first(summary_of(spec)?);
                hidden.map_or(Ok(()), |(table, column)| {
                    Err(DynModelError::HiddenColumn {
                        table: spec.table.to_string(),
                        column: format!("{table}.{column}"),
                    })
                })
            }
        }
    }
}

fn limit_of(pool: &Pool) -> Duration {
    match pool.dialect().kind() {
        DialectKind::Sqlite => LONGEST_SQLITE,
        _ => LONGEST,
    }
}

pub(super) async fn refresh_within(
    limit: Duration,
    name: &str,
    pool: &Pool,
    shown: Shown,
) -> Result<DynRefresh, DynModelError> {
    let row = found(name, pool).await?;
    summary_of(&row.table_spec()?)?;
    let id = began(row.id.get().copied().unwrap_or_default(), pool).await?;
    let (summary, on) = (name.to_owned(), pool.clone());
    let fill = move || async move { fill_locked(&summary, id, &on, limit, &shown).await };
    let failed = match within(pool, limit, Asks::Writes, fill).await {
        Ok(done) => return Ok(done),
        Err(e) => stopped(e, name, limit),
    };
    let why: String = failed.to_string().chars().take(500).collect();
    let noted = DynRefresh::objects()
        .where_(DynRefresh::id.eq(id))
        .update()
        .set("failed_at", Some(chrono::Utc::now()))
        .set("error", Some(why))
        .execute(pool)
        .await;
    if let Err(e) = noted {
        tracing::warn!(target: "rustango_dynmodels", summary = name, error = %e, "a failed refresh is not noted");
    }
    Err(failed)
}

/// The error of a block with a limit.
pub(crate) fn stopped(e: Stopped<DynModelError>, table: &str, limit: Duration) -> DynModelError {
    match e {
        Stopped::Failed(e) => e,
        Stopped::TooSlow => DynModelError::TooSlow {
            table: table.to_owned(),
            seconds: limit.as_secs(),
        },
    }
}

async fn found(name: &str, pool: &Pool) -> Result<DynTable, DynModelError> {
    let rows = DynTable::objects()
        .where_(DynTable::name.eq(name.to_owned()))
        .where_(DynTable::state.ne(DynState::Dropped));
    let row = rows.fetch(pool).await?.into_iter().next();
    row.ok_or_else(|| DynModelError::NotFound {
        table: name.to_owned(),
    })
}

fn summary_of(spec: &DynModelSpec) -> Result<&DynQuerySpec, DynModelError> {
    match &spec.source {
        Some(DynSource::Summary(q)) => Ok(q),
        _ => Err(invalid(&spec.table, "it is no summary table")),
    }
}

/// Note the start; returns the id of the note.
pub(crate) async fn began(summary: i64, pool: &Pool) -> Result<i64, DynModelError> {
    let id = note_of(summary, pool).await?;
    let now = Some(chrono::Utc::now());
    let mine = DynRefresh::objects().where_(DynRefresh::id.eq(id));
    mine.update().set("started_at", now).execute(pool).await?;
    Ok(id)
}

/// The id of the one note about `summary`, made when there is none.
async fn note_of(summary: i64, pool: &Pool) -> Result<i64, DynModelError> {
    let mine = || DynRefresh::objects().where_(DynRefresh::summary_id.eq(summary));
    if mine().fetch(pool).await?.is_empty() {
        let mut new = DynRefresh {
            id: Auto::default(),
            summary_id: summary,
            started_at: None,
            finished_at: None,
            row_count: None,
            failed_at: None,
            error: None,
            after_import: false,
        };
        // Another first refresh may be faster.
        if let Err(e) = new.insert(pool).await {
            if mine().fetch(pool).await?.is_empty() {
                return Err(e.into());
            }
        }
    }
    let note = mine().fetch(pool).await?.into_iter().next();
    let id = note.and_then(|n| n.id.get().copied());
    id.ok_or_else(|| DynModelError::NotFound {
        table: "dyn_refresh".to_owned(),
    })
}

/// The summary table is gone, and with it when to refresh it.
pub(super) async fn forget_note(summary: i64, pool: &Pool) -> Result<(), DynModelError> {
    let mine = DynRefresh::objects().where_(DynRefresh::summary_id.eq(summary));
    mine.delete_on(pool).await?;
    Ok(())
}

/// Its question is another one: the last answer says nothing any more.
pub(super) async fn forget_results(summary: i64, pool: &Pool) -> Result<(), DynModelError> {
    let never = None::<chrono::DateTime<chrono::Utc>>;
    let mine = DynRefresh::objects().where_(DynRefresh::summary_id.eq(summary));
    let set = mine
        .update()
        .set("started_at", never)
        .set("finished_at", never)
        .set("row_count", None::<i64>)
        .set("failed_at", never)
        .set("error", None::<String>);
    set.execute(pool).await?;
    Ok(())
}

/// When the summary tables behind some rows were last filled: whoever reads
/// the rows in parts sees by it that they became other ones.
pub(super) struct Filled {
    summaries: Vec<i64>,
    at: Vec<Option<chrono::DateTime<chrono::Utc>>>,
}

impl Filled {
    /// `None` when no summary table is behind `table`.
    pub(super) async fn of(table: &str, pool: &Pool) -> Result<Option<Self>, DynModelError> {
        let row = match found(table, pool).await {
            Ok(row) => row,
            // The app keeps its specs elsewhere, and no refresh fills those.
            Err(DynModelError::NotFound { .. }) => return Ok(None),
            Err(DynModelError::Exec(e)) if is_stale_table(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut summaries = Vec::new();
        match row.table_spec()?.source {
            Some(DynSource::Summary(_)) => summaries.extend(row.id.get().copied()),
            Some(DynSource::View(q)) => {
                let names: Vec<String> = q.tables().map(ToString::to_string).collect();
                let read = DynTable::objects()
                    .where_(DynTable::name.is_in(names))
                    .where_(DynTable::kind.eq(KINDS[2].to_owned()));
                let read = read.fetch(pool).await?;
                summaries.extend(read.iter().filter_map(|r| r.id.get().copied()));
            }
            Some(DynSource::OldRows(_)) | None => {}
        }
        if summaries.is_empty() {
            return Ok(None);
        }
        let at = Self::read(&summaries, pool).await?;
        Ok(Some(Self { summaries, at }))
    }

    async fn read(
        summaries: &[i64],
        pool: &Pool,
    ) -> Result<Vec<Option<chrono::DateTime<chrono::Utc>>>, DynModelError> {
        let notes = DynRefresh::objects()
            .where_(DynRefresh::summary_id.is_in(summaries.to_vec()))
            .order_by(&[("summary_id", false)]);
        let notes = notes.fetch(pool).await?;
        Ok(notes.iter().map(|n| n.finished_at).collect())
    }

    /// Whether none was filled again.
    pub(super) async fn is_still(&self, pool: &Pool) -> Result<bool, DynModelError> {
        Ok(Self::read(&self.summaries, pool).await? == self.at)
    }
}

/// Refresh `summary` after each import into a table it reads, or no longer.
#[cfg(feature = "console")]
pub(crate) async fn after_imports(
    summary: i64,
    wanted: bool,
    pool: &Pool,
) -> Result<(), DynModelError> {
    let id = note_of(summary, pool).await?;
    let mine = DynRefresh::objects().where_(DynRefresh::id.eq(id));
    let set = mine.update().set("after_import", wanted);
    set.execute(pool).await?;
    Ok(())
}

/// The summary tables that want a refresh after an import into `table`.
#[cfg(feature = "console")]
pub(crate) async fn wanting(table: &str, pool: &Pool) -> Result<Vec<String>, DynModelError> {
    let notes = DynRefresh::objects().where_(DynRefresh::after_import.eq(true));
    let notes = notes.fetch(pool).await?;
    if notes.is_empty() {
        return Ok(Vec::new());
    }
    let ready = DynTable::objects().where_(DynTable::state.eq(DynState::Ready));
    let rows = ready.fetch(pool).await?;
    let wants = |row: &&DynTable| {
        let noted = notes.iter().any(|n| row.id.get() == Some(&n.summary_id));
        noted && row.table_spec().is_ok_and(|s| reads(&s, table))
    };
    Ok(rows.iter().filter(wants).map(|r| r.name.clone()).collect())
}

/// Whether `spec` is a summary table over `table`.
#[cfg(feature = "console")]
fn reads(spec: &DynModelSpec, table: &str) -> bool {
    summary_of(spec).is_ok_and(|q| q.tables().any(|t| t.as_str() == table))
}

async fn fill_locked(
    name: &str,
    note: i64,
    pool: &Pool,
    limit: Duration,
    shown: &Shown,
) -> Result<DynRefresh, DynModelError> {
    // The lock on this row puts refreshes in a line, and a change of the table
    // gives way to it. Each statement sees what is committed: the second of two
    // refreshes deletes the rows of the first.
    let row = DynTable::objects()
        .where_(DynTable::name.eq(name.to_owned()))
        .select_for_update()
        .silent_on_sqlite();
    let row = row.fetch(pool).await?.into_iter().next();
    let row = row.ok_or_else(|| DynModelError::NotFound {
        table: name.to_owned(),
    })?;
    let spec = ready(&row)?;
    let q = summary_of(&spec)?;
    shown.check(&spec, pool).await?;
    let mut specs = Vec::new();
    for table in q.tables() {
        specs.push(ready(&found(table.as_str(), pool).await?)?);
    }
    let bad = |why: String| invalid(&spec.table, why);
    let find = |t: &DynIdent| specs.iter().find(|s| s.table == *t);
    let sources = specs_of(q, find).map_err(bad)?;
    let models = models_of(&sources, pool).await?;
    let target = DynModel::from_spec(&spec, ReflectOptions::default(), pool).await?;
    let asked = ask(q, &sources, Names::Models(&models), pool.dialect().kind()).map_err(bad)?;
    let given = asked.given.iter().map(|i| asked.outputs[*i].name.as_str());
    let columns = given.map(|n| Ok(target.field_named(n)?.column));
    let columns = columns.collect::<Result<Vec<_>, DynModelError>>()?;

    let every = DeleteQuery::new(target.schema(), WhereExpr::And(Vec::new()));
    target.on(pool)?.delete(&every).await?;
    let rows = target
        .on(pool)?
        .fill(target.schema(), &columns, &asked.query, limit)
        .await?;
    let mine = || DynRefresh::objects().where_(DynRefresh::id.eq(note));
    mine()
        .update()
        .set("finished_at", Some(chrono::Utc::now()))
        .set("row_count", i64::try_from(rows).ok())
        .set("failed_at", None::<chrono::DateTime<chrono::Utc>>)
        .set("error", None::<String>)
        .execute(pool)
        .await?;
    let done = mine().fetch(pool).await?.into_iter().next();
    done.ok_or_else(|| DynModelError::NotFound {
        table: "dyn_refresh".to_owned(),
    })
}

/// The spec of a table that can be read now.
pub(super) fn ready(row: &DynTable) -> Result<DynModelSpec, DynModelError> {
    match row.state {
        DynState::Ready => row.table_spec(),
        DynState::Dropped => Err(DynModelError::NotFound {
            table: row.name.clone(),
        }),
        DynState::Pending => Err(DynModelError::HalfDone {
            table: row.name.clone(),
            why: super::FINISH.to_owned(),
        }),
    }
}

/// One model for each spec, as [`Names::Models`] wants them.
pub(super) async fn models_of(
    specs: &[&DynModelSpec],
    pool: &Pool,
) -> Result<Vec<DynModel>, DynModelError> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        out.push(DynModel::from_spec(spec, ReflectOptions::default(), pool).await?);
    }
    Ok(out)
}

/// A job that refreshes one summary table, for a queue of one database or of
/// tenants, and for a schedule. It is safe to run it twice.
#[cfg(feature = "jobs")]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RefreshSummary {
    /// The name of the summary table.
    pub name: String,
}

#[cfg(feature = "jobs")]
impl RefreshSummary {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

#[cfg(feature = "jobs")]
impl rustango::jobs::Job for RefreshSummary {
    const NAME: &'static str = "dyn_refresh_summary";

    async fn run(&self) -> Result<(), rustango::jobs::JobError> {
        let why = "RefreshSummary needs a queue in the database".to_owned();
        Err(rustango::jobs::JobError::Fatal(why))
    }

    async fn run_with(&self, ctx: &rustango::jobs::JobCtx) -> Result<(), rustango::jobs::JobError> {
        // An app may register the job itself, beside a console with options.
        #[cfg(feature = "console")]
        if let Some(specs) = crate::console::installed() {
            return self.run_shown(specs, ctx).await;
        }
        let Some(pool) = ctx.pool() else {
            return self.run().await;
        };
        ended(refresh_summary(&self.name, pool).await)
    }
}

#[cfg(feature = "console")]
impl RefreshSummary {
    /// The job in an app whose options hide columns.
    pub(crate) async fn run_shown(
        &self,
        specs: &crate::DynSpecs,
        ctx: &rustango::jobs::JobCtx,
    ) -> Result<(), rustango::jobs::JobError> {
        use rustango::jobs::Job as _;
        match ctx.pool() {
            Some(pool) => ended(refresh_shown(&self.name, specs, pool).await),
            None => self.run().await,
        }
    }
}

/// What a refresh gave, as a job says it.
#[cfg(feature = "jobs")]
fn ended(done: Result<DynRefresh, DynModelError>) -> Result<(), rustango::jobs::JobError> {
    use rustango::jobs::JobError;
    use DynModelError as E;
    match done {
        Ok(_) => Ok(()),
        // Another try gives the same answer.
        Err(e @ (E::NotFound { .. } | E::InvalidSpec { .. } | E::HiddenColumn { .. })) => {
            Err(JobError::Fatal(e.to_string()))
        }
        Err(e) => Err(JobError::Retryable(e.to_string())),
    }
}
