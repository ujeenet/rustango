//! Runs the queries of a table worked off as a queue
//! ([`ClaimQuery`], [`RowChange`]).

use sqlx::{Row as _, ValueRef as _};

use super::atomic::{self, AtomicOptions, Isolation};
use super::{from_row, run_on, write_on, ExecError, PoolTx, ReusableExecutor, RowRef, SqlExecutor};
use super::{MaybeMyFromRow, MaybePgFromRow, MaybeSqliteFromRow};
use crate::core::{ClaimQuery, Expr, InsertQuery, RowChange};
use crate::sql::writers::compile_insert_if_changed;
use crate::sql::writers::queue::{
    claim_steps, compile_change, compile_claim, compile_value_rows, key_of, ClaimSql, ALSO,
};
use crate::sql::Pool;

/// Whether the claim of `query` needs a transaction on `pool`: where one
/// statement does it all, a bare connection saves two round trips.
pub(crate) fn claims_alone(pool: &Pool) -> bool {
    pool.dialect().supports_dml_in_cte()
}

/// A transaction for a claim: its own, never the caller's open block. READ
/// COMMITTED, so each statement sees what is committed by then and MySQL
/// takes no gap locks. `exclusive` takes SQLite's write lock at once.
pub(crate) async fn begin_claim(
    pool: &Pool,
    exclusive: bool,
) -> Result<PoolTx<'static>, ExecError> {
    let options = AtomicOptions::new().isolation(Isolation::ReadCommitted);
    atomic::begin_block(pool, &options, exclusive).await
}

/// Claim a row by `query` and `decode` it; `None` when none is free. Also
/// whether [`ClaimQuery::also`] finds a row, `false` on SQLite.
///
/// Not counted as queries: a worker's polls are not its app's.
///
/// # Errors
/// The driver's. `decode` keeps its own, so a row that cannot be read is
/// still claimed.
pub(crate) async fn claim_on<E, T>(
    mut exec: E,
    query: &ClaimQuery,
    mut decode: impl FnMut(RowRef<'_>) -> T + Send,
) -> Result<(Option<T>, bool), ExecError>
where
    E: ReusableExecutor,
    T: Send,
{
    let guard = exec.again().guard()?;
    let claim = exec.again().render(|d| compile_claim(d, query))?;
    match claim {
        ClaimSql::One { stmt, always } => {
            let key = key_of(query)?;
            let read = |row: RowRef<'_>| {
                let also = always && flag(&row)?;
                let claimed = !always || !is_null(&row, key)?;
                Ok((claimed.then(|| decode(row)), also))
            };
            let rows = exec.again().fetch_rows(&stmt.sql, stmt.params, read).await;
            let rows = guard.check(rows)?;
            Ok(rows.into_iter().next().unwrap_or((None, false)))
        }
        ClaimSql::Pick(pick) => {
            let read = |row: RowRef<'_>| Ok((id(&row)?, flag(&row)?));
            let rows = exec.again().fetch_rows(&pick.sql, pick.params, read).await;
            let (id, also) = guard
                .check(rows)?
                .into_iter()
                .next()
                .unwrap_or((None, false));
            let Some(id) = id else {
                return Ok((None, also));
            };
            let [change, read] = exec.again().render(|d| claim_steps(d, query, id))?;
            guard.check(exec.again().execute_rows(&change.sql, change.params).await)?;
            let row = exec
                .again()
                .fetch_rows(&read.sql, read.params, |row| Ok(decode(row)))
                .await;
            Ok((guard.check(row)?.into_iter().next(), also))
        }
    }
}

macro_rules! each_row {
    ($row:expr, $r:ident => $read:expr) => {
        match $row {
            #[cfg(feature = "postgres")]
            RowRef::Postgres($r) => $read,
            #[cfg(feature = "mysql")]
            RowRef::Mysql($r) => $read,
            #[cfg(feature = "sqlite")]
            RowRef::Sqlite($r) => $read,
        }
    };
}

/// MySQL has no boolean: there the answer is a number.
fn flag(row: &RowRef<'_>) -> Result<bool, sqlx::Error> {
    match row {
        #[cfg(feature = "mysql")]
        RowRef::Mysql(r) => r.try_get::<i64, _>(ALSO).map(|n| n != 0),
        #[allow(unreachable_patterns)] // MySQL-only builds
        row => each_row!(row, r => r.try_get(ALSO)),
    }
}

fn is_null(row: &RowRef<'_>, column: &str) -> Result<bool, sqlx::Error> {
    each_row!(row, r => r.try_get_raw(column).map(|v| v.is_null()))
}

fn id(row: &RowRef<'_>) -> Result<Option<i64>, sqlx::Error> {
    each_row!(row, r => r.try_get(0))
}

/// Run `change`; the rows it changed.
///
/// # Errors
/// [`ExecError`] if the change is invalid or the driver rejects it.
pub(crate) async fn change_on<'c>(
    change: &RowChange,
    executor: impl SqlExecutor<'c>,
) -> Result<u64, ExecError> {
    if let RowChange::Update(q) = change {
        q.validate()?;
    }
    let stmt = executor.render(|d| compile_change(d, change))?;
    write_on(executor, &stmt.sql, stmt.params).await
}

/// Add `insert`'s row only if `gate` changes one, in one statement; the rows
/// added. See [`compile_insert_if_changed`].
///
/// # Errors
/// [`ExecError`] if either is invalid here or the driver rejects it.
pub(crate) async fn insert_if_changed_on<'c>(
    gate: &RowChange,
    insert: InsertQuery,
    executor: impl SqlExecutor<'c>,
) -> Result<u64, ExecError> {
    let stmt = executor.render(|d| compile_insert_if_changed(d, gate, insert))?;
    write_on(executor, &stmt.sql, stmt.params).await
}

/// `rows` of values with no table, in one round trip; see
/// [`compile_value_rows`].
///
/// # Errors
/// [`ExecError`] if a value is invalid or does not decode.
pub(crate) async fn select_values_on<'c, T>(
    rows: &[Vec<(&'static str, Expr)>],
    executor: impl SqlExecutor<'c>,
) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    let stmt = executor.render(|d| compile_value_rows(d, rows))?;
    run_on(executor, &stmt.sql, stmt.params, from_row::<T>).await
}

#[cfg(all(test, feature = "testkit"))]
mod tests {
    use super::*;
    use crate::core::{
        funcs, AggregateExpr, Assignment, CountQuery, DeleteQuery, FieldSchema, FieldType, Filter,
        InsertSelectQuery, ModelSchema, Op, OrderClause, SelectQuery, SqlValue, UpdateQuery,
        WhereExpr, F,
    };

    const fn field(name: &'static str, ty: FieldType, nullable: bool) -> FieldSchema {
        let mut field = FieldSchema::new(name, name, ty);
        field.nullable = nullable;
        field
    }

    const ID: FieldSchema = {
        let mut id = field("id", FieldType::I64, false);
        id.primary_key = true;
        id.auto = true;
        id
    };

    const COLUMNS: &[FieldSchema] = &[
        ID,
        field("rank", FieldType::I64, false),
        field("owner", FieldType::I64, true),
        field("taken_at", FieldType::DateTime, true),
    ];

    const fn table(name: &'static str) -> ModelSchema {
        let mut schema = ModelSchema::new("Ticket", name);
        schema.fields = COLUMNS;
        schema
    }

    static OPEN: ModelSchema = table("rustango_t_queue");
    static DONE: ModelSchema = table("rustango_t_queue_done");

    async fn setup(pool: &Pool) {
        for table in [&OPEN, &DONE] {
            crate::testkit::matrix::drop_table(pool, table.table).await;
        }
        let made = crate::migrate::SchemaSnapshot::from_models_forced(&[&OPEN, &DONE]);
        crate::migrate::apply_idempotent(pool, &made)
            .await
            .expect("tables");
        // Its order has an index, as a queue's must: MySQL locks every row it
        // sorts, so without one a claim hides all the free rows.
        let order = crate::sql::BootIndex {
            name: "rustango_t_queue_rank_idx",
            columns: &["rank"],
            unique: false,
            partial: None,
        };
        crate::sql::ensure_indexes(pool, OPEN.table, &[order])
            .await
            .expect("index");
        for rank in [30_i64, 10, 20] {
            let row = InsertQuery::new(&OPEN, vec!["rank"], vec![rank.into()]);
            crate::sql::insert_pool(&row, pool).await.expect("a row");
        }
    }

    fn is(column: &'static str, value: i64) -> WhereExpr {
        Filter::new(column, Op::Eq, value).into()
    }

    fn free() -> WhereExpr {
        Filter::new("owner", Op::IsNull, true).into()
    }

    /// Take the first free row of rank 20 or lower for `owner`; `also` asks
    /// for a free one above it.
    fn take(owner: i64) -> ClaimQuery {
        let ranked = |op| {
            let rank = Filter::new("rank", op, 20_i64).into();
            SelectQuery::new(&OPEN).where_clause(WhereExpr::And(vec![free(), rank]))
        };
        let mut pick = ranked(Op::Lte);
        pick.order_by = vec![OrderClause::new("rank", false).into()];
        let set = vec![
            Assignment::new("owner", owner),
            Assignment::new("taken_at", funcs::now()),
        ];
        let mut query = ClaimQuery::new(pick, set);
        query.returning = Some(vec!["id", "rank", "owner"]);
        query.also = Some(ranked(Op::Gt));
        query
    }

    fn rank_and_owner(row: RowRef<'_>) -> (i64, i64) {
        each_row!(row, r => (r.try_get("rank").unwrap(), r.try_get("owner").unwrap()))
    }

    async fn claim(pool: &Pool, owner: i64) -> (Option<(i64, i64)>, bool) {
        claim_by(pool, &take(owner)).await
    }

    async fn claim_by(pool: &Pool, query: &ClaimQuery) -> (Option<(i64, i64)>, bool) {
        if claims_alone(pool) {
            let mut conn = pool.acquire().await.expect("conn");
            return claim_on(&mut conn, query, rank_and_owner)
                .await
                .expect("claim");
        }
        let mut tx = begin_claim(pool, false).await.expect("begin");
        let got = claim_on(&mut tx, query, rank_and_owner)
            .await
            .expect("claim");
        tx.commit().await.expect("commit");
        got
    }

    /// Rows are claimed in order, once each, and read back as changed. The
    /// second question is answered whether or not a row was claimed.
    async fn a_claim_takes_each_row_once(pool: &Pool) {
        let asked = pool.dialect().kind() != crate::sql::DialectKind::Sqlite;
        assert_eq!(claim(pool, 1).await, (Some((10, 1)), asked));
        assert_eq!(claim(pool, 2).await, (Some((20, 2)), asked));
        assert_eq!(claim(pool, 3).await, (None, asked));
        let last = RowChange::Delete(DeleteQuery::new(&OPEN, is("rank", 30)));
        assert_eq!(change_on(&last, pool).await.expect("delete"), 1);
        assert_eq!(claim(pool, 3).await, (None, false));
    }

    /// A claim that reads every column goes on when `migrate` adds one, on a
    /// connection that ran the same claim before.
    async fn a_claim_goes_on_when_a_column_is_added(pool: &Pool) {
        let all = |owner| {
            let mut query = take(owner);
            query.returning = None;
            query
        };
        assert_eq!(claim_by(pool, &all(1)).await.0, Some((10, 1)));
        let more = format!("ALTER TABLE {} ADD COLUMN later INTEGER", OPEN.table);
        crate::sql::raw_execute_pool(&more, Vec::new(), pool)
            .await
            .expect("add a column");
        assert_eq!(claim_by(pool, &all(2)).await.0, Some((20, 2)));
    }

    /// A row another worker is claiming is passed over, not waited for.
    async fn a_claim_never_waits_for_another(pool: &Pool) {
        if pool.dialect().kind() == crate::sql::DialectKind::Sqlite {
            return; // one writer at a time
        }
        let mut open = begin_claim(pool, false).await.expect("begin");
        let first = claim_on(&mut open, &take(1), rank_and_owner).await;
        assert_eq!(first.expect("claim").0, Some((10, 1)));
        let second = tokio::time::timeout(std::time::Duration::from_secs(10), claim(pool, 2));
        assert_eq!(second.await.expect("it waited").0, Some((20, 2)));
        open.commit().await.expect("commit");
    }

    /// Each kind of change counts its rows, and `only` narrows it.
    async fn a_change_counts_its_rows(pool: &Pool) {
        let raise = || {
            let set = vec![Assignment::new("rank", F("rank") + 1_i64)];
            RowChange::Update(UpdateQuery::new(&OPEN, set, free()))
        };
        assert_eq!(change_on(&raise(), pool).await.expect("update"), 3);
        let one = raise().only(is("rank", 11));
        assert_eq!(change_on(&one, pool).await.expect("update"), 1);
        let copy = RowChange::Copy(InsertSelectQuery {
            model: &DONE,
            columns: vec!["rank", "owner"],
            source: SelectQuery::new(&OPEN)
                .where_clause(free())
                .computed(vec![F("rank").into(), 7_i64.into()]),
        });
        let copy = copy.only(is("rank", 12));
        assert_eq!(change_on(&copy, pool).await.expect("copy"), 1);
        let kept = CountQuery::new(&DONE, WhereExpr::And(vec![is("rank", 12), is("owner", 7)]));
        assert_eq!(crate::sql::count_rows_on(pool, &kept).await.expect("n"), 1);
        let gone = RowChange::Delete(DeleteQuery::new(&OPEN, free())).only(is("rank", 99));
        assert_eq!(change_on(&gone, pool).await.expect("delete"), 0);
    }

    /// Several reads come back in one statement, a missing one as NULL.
    async fn values_are_read_without_a_table(pool: &Pool) {
        let lowest = |more| {
            let min = Expr::Aggregate(Box::new(AggregateExpr::Min("rank")));
            let rows = SelectQuery::new(&OPEN).where_clause(more);
            Expr::Subquery(Box::new(rows.computed(vec![min])))
        };
        let none = Expr::Cast {
            expr: Box::new(Expr::Literal(SqlValue::Null)),
            ty: FieldType::I64,
        };
        let rows = [
            vec![("label", 1_i64.into()), ("low", lowest(free()))],
            vec![("label", 2_i64.into()), ("low", none)],
            vec![("label", 3_i64.into()), ("low", lowest(is("rank", 99)))],
        ];
        let mut got: Vec<(i64, Option<i64>)> = select_values_on(&rows, pool).await.expect("values");
        got.sort_unstable();
        assert_eq!(got, [(1, Some(10)), (2, None), (3, None)]);
    }

    /// The generator's last id, `None` where a hand-written id moves it.
    #[cfg(feature = "admin")]
    async fn the_last_generated_id_is_read(pool: &Pool) {
        let on_postgres = pool.dialect().kind() == crate::sql::DialectKind::Postgres;
        let last = |table| async move {
            let mut tx = begin_claim(pool, false).await.expect("begin");
            crate::sql::last_generated_id_tx(table, "id", &mut tx)
                .await
                .expect("the last id")
        };
        assert_eq!(last(OPEN.table).await, on_postgres.then_some(Some(3)));
        assert_eq!(last(DONE.table).await, on_postgres.then_some(None));
    }

    /// PostgreSQL: such a block refuses writes and stops a slow statement.
    #[cfg(feature = "admin")]
    async fn a_read_only_block_neither_writes_nor_hangs(pool: &Pool) {
        if pool.dialect().kind() != crate::sql::DialectKind::Postgres {
            return;
        }
        for (statement, refusal) in [
            ("DELETE FROM rustango_t_queue", "read-only transaction"),
            ("SELECT pg_sleep(30)", "statement timeout"),
        ] {
            let opts = AtomicOptions::new().read_only_within(std::time::Duration::from_millis(50));
            let block: Result<u64, ExecError> = crate::sql::atomic_with(pool, opts, move |tx| {
                Box::pin(async move {
                    let mut tx = tx.lock().await?;
                    crate::sql::raw_execute_tx(statement, Vec::new(), &mut tx).await
                })
            })
            .await;
            let error = block.expect_err(statement).to_string();
            assert!(error.contains(refusal), "{error}");
        }
    }

    crate::tri_dialect_test! {
        setup: setup,
        scenarios: [
            a_claim_takes_each_row_once,
            a_claim_goes_on_when_a_column_is_added,
            a_claim_never_waits_for_another,
            a_change_counts_its_rows,
            values_are_read_without_a_table,
        ],
    }

    #[cfg(feature = "admin")]
    mod admin {
        use super::*;

        crate::tri_dialect_test! {
            setup: setup,
            scenarios: [
                the_last_generated_id_is_read,
                a_read_only_block_neither_writes_nor_hangs,
            ],
        }
    }
}
