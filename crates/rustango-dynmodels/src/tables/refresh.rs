//! Filling a summary table. It needs only the right to change rows, so a job
//! with a tenant's own login does it.

use std::time::Duration;

use rustango::core::{Column as _, DeleteQuery, WhereExpr};
use rustango::sql::{
    atomic_with, AtomicOptions, DialectKind, FetcherPool as _, Isolation, Pool, UpdaterPool as _,
};
use rustango::Auto;

use super::ask::{ask, specs_of, Names};
use super::models::{DynRefresh, DynState, DynTable};
use crate::check::invalid;
use crate::spec::DynModelSpec;
use crate::{DynIdent, DynModel, DynModelError, DynQuerySpec, DynSource, ReflectOptions};

/// The longest one refresh may take. SQLite lets nobody else write meanwhile.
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
    let limit = match pool.dialect().kind() {
        DialectKind::Sqlite => LONGEST_SQLITE,
        _ => LONGEST,
    };
    refresh_within(limit, name, pool).await
}

pub(super) async fn refresh_within(
    limit: Duration,
    name: &str,
    pool: &Pool,
) -> Result<DynRefresh, DynModelError> {
    let row = found(name, pool).await?;
    summary_of(&row.table_spec()?)?;
    let id = began(row.id.get().copied().unwrap_or_default(), pool).await?;
    let filled = tokio::time::timeout(limit, fill(name, id, pool)).await;
    let failed = match filled {
        Ok(Ok(done)) => return Ok(done),
        Ok(Err(e)) => e,
        Err(_) => DynModelError::TooSlow {
            table: name.to_owned(),
            seconds: limit.as_secs(),
        },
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
async fn began(summary: i64, pool: &Pool) -> Result<i64, DynModelError> {
    let mine = || DynRefresh::objects().where_(DynRefresh::summary_id.eq(summary));
    let now = Some(chrono::Utc::now());
    if mine().fetch(pool).await?.is_empty() {
        let mut new = DynRefresh {
            id: Auto::default(),
            summary_id: summary,
            started_at: now,
            finished_at: None,
            row_count: None,
            failed_at: None,
            error: None,
        };
        // Another first refresh may be faster.
        if let Err(e) = new.insert(pool).await {
            if mine().fetch(pool).await?.is_empty() {
                return Err(e.into());
            }
        }
    }
    mine().update().set("started_at", now).execute(pool).await?;
    let note = mine().fetch(pool).await?.into_iter().next();
    let id = note.and_then(|n| n.id.get().copied());
    id.ok_or_else(|| DynModelError::NotFound {
        table: "dyn_refresh".to_owned(),
    })
}

async fn fill(name: &str, note: i64, pool: &Pool) -> Result<DynRefresh, DynModelError> {
    // Each statement sees what is committed: the second of two refreshes
    // deletes the rows of the first.
    let mut options = AtomicOptions::new();
    if pool.dialect().kind() != DialectKind::Sqlite {
        options = options.isolation(Isolation::ReadCommitted);
    }
    let (name, on) = (name.to_owned(), pool.clone());
    atomic_with(pool, options, move |_tx| {
        Box::pin(async move { fill_locked(&name, note, &on).await })
    })
    .await
}

async fn fill_locked(name: &str, note: i64, pool: &Pool) -> Result<DynRefresh, DynModelError> {
    // The lock on this row puts refreshes and changes of the table in a line.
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
        .fill(target.schema(), &columns, &asked.query)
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
        use rustango::jobs::JobError;
        let Some(pool) = ctx.pool() else {
            return self.run().await;
        };
        match refresh_summary(&self.name, pool).await {
            Ok(_) => Ok(()),
            // Another try gives the same answer.
            Err(e @ (DynModelError::NotFound { .. } | DynModelError::InvalidSpec { .. })) => {
                Err(JobError::Fatal(e.to_string()))
            }
            Err(e) => Err(JobError::Retryable(e.to_string())),
        }
    }
}
