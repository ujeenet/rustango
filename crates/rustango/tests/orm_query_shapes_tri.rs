//! Query shapes on every backend: `.aggregate()` returns one row,
//! `last()` under DISTINCT ON, counts over DISTINCT + relation order +
//! LIMIT, empty IN lists, DISTINCT with an expression order, SQLite LIKE
//! against a column, `where_raw` / `Q` checks, `refresh_from_db`, the SQL
//! text with its binds shown, an order set before the totals, and values
//! read beside a `select_related` join.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::aggregates::{count_all, sum};
use rustango::core::funcs::{lower, replace};
use rustango::core::joins::aliased;
use rustango::core::window::row_number;
use rustango::core::{Filter, Join, Op, QueryError, SqlValue, WhereExpr, F};
use rustango::prelude::*;
use rustango::query::Q;
use rustango::sql::{DialectKind, ExecError, ForeignKey, Pool, SqlError};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqs_author", app = "oqs")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqs_post", app = "oqs")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub title: String,
    #[rustango(max_length = 20)]
    pub pattern: String,
    pub grp: i64,
    pub rank: i64,
    pub author: ForeignKey<Author>,
}

fn shown_only() -> WhereExpr {
    WhereExpr::Predicate(Filter::new("shown", Op::Eq, SqlValue::Bool(true)))
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oqs_doc", app = "oqs", global_scope(name = "shown", apply = shown_only))]
pub struct Doc {
    #[rustango(primary_key)]
    pub id: i64,
    pub shown: bool,
    pub n: i64,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    drop_table(pool, Post::SCHEMA.table).await;
    fresh_table::<Author>(pool).await;
    fresh_table::<Post>(pool).await;
    fresh_table::<Doc>(pool).await;
}

/// `(id, title, pattern, grp, rank, author)`.
async fn seed(pool: &Pool) {
    for (id, name) in [(1, "zed"), (2, "amy")] {
        Author {
            id,
            name: name.into(),
        }
        .insert(pool)
        .await
        .expect("author");
    }
    for (id, title, pattern, grp, rank, author) in [
        (1, "xd", "XD", 1, 1, 1),
        (2, "c", "c", 1, 5, 2),
        (3, "b", "b%", 2, 2, 1),
        (4, "a", "A", 2, 9, 2),
    ] {
        Post {
            id,
            title: title.into(),
            pattern: pattern.into(),
            grp,
            rank,
            author: ForeignKey::new(author),
        }
        .insert(pool)
        .await
        .expect("post");
    }
}

fn ids(rows: &[Post]) -> Vec<i64> {
    rows.iter().map(|p| p.id).collect()
}

/// `.aggregate()` with no `.values()` sums the whole set into one row.
async fn aggregate_alone_is_one_row(pool: &Pool) {
    let summary = || {
        Post::objects().aggregate().annotate(
            "high",
            count_all()
                .filter(Post::rank.gt(1_i64))
                .default(0_i64)
                .into(),
        )
    };
    let empty = summary().fetch(pool).await.expect("empty table");
    assert_eq!(empty.len(), 1, "one summary row on an empty table");
    seed(pool).await;
    let rows = summary().fetch(pool).await.expect("aggregate");
    assert_eq!(rows.len(), 1, "one summary row, not one per post: {rows:?}");
    assert_eq!(rows[0]["high"], SqlValue::I64(3));
    // The `.annotate()` shortcut still adds the row's own columns.
    let per_row = Post::objects()
        .annotate("n", count_all().into())
        .fetch(pool)
        .await
        .expect("per row");
    assert_eq!(per_row.len(), 4);
}

/// `last()` keeps the row each DISTINCT ON group picked.
async fn last_under_distinct_on_keeps_the_groups_row(pool: &Pool) {
    seed(pool).await;
    let qs = || {
        Post::objects()
            .distinct_on(&["grp"])
            .order_by(&[("grp", false), ("rank", true)])
    };
    let all = qs().fetch(pool).await.expect("fetch");
    assert_eq!(ids(&all), [2, 4], "highest rank per group");
    let last = qs().last(pool).await.expect("last").expect("a row");
    assert_eq!(last.id, 4, "the last row of the result");
    let first = qs().first(pool).await.expect("first").expect("a row");
    assert_eq!(first.id, 2);
}

/// A count over DISTINCT + relation order + LIMIT selects the order column.
async fn count_over_distinct_relation_order_limit(pool: &Pool) {
    seed(pool).await;
    let qs = || {
        Post::objects()
            .distinct()
            .order_by(&[("author__name", false)])
            .limit(3)
    };
    assert_eq!(qs().fetch(pool).await.expect("fetch").len(), 3);
    assert_eq!(qs().count(pool).await.expect("count"), 3);
    assert!(qs().exists(pool).await.expect("exists"));
}

/// An empty IN matches nothing and an empty NOT IN matches everything.
async fn empty_in_lists(pool: &Pool) {
    seed(pool).await;
    let none = || SqlValue::List(vec![]);
    let got = Post::objects()
        .filter("id__in", none())
        .fetch(pool)
        .await
        .expect("empty IN");
    assert!(got.is_empty());
    let got = Post::objects()
        .exclude("id__in", none())
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("exclude empty IN");
    assert_eq!(ids(&got), [1, 2, 3, 4]);
    let got = Post::objects()
        .filter_op("id", Op::NotIn, none())
        .count(pool)
        .await
        .expect("empty NOT IN");
    assert_eq!(got, 4);
    let got = Post::objects()
        .where_(Q::eq("id", 3_i64) | Q::in_("id", Vec::<i64>::new()))
        .fetch(pool)
        .await
        .expect("empty IN in an OR branch");
    assert_eq!(ids(&got), [3]);
    let got = Post::objects()
        .filter("author__name__in", none())
        .count(pool)
        .await
        .expect("empty IN across a relation");
    assert_eq!(got, 0);
}

/// DISTINCT ordered by an expression selects it, binds and all.
async fn distinct_ordered_by_an_expression(pool: &Pool) {
    seed(pool).await;
    let got = Post::objects()
        .distinct()
        .order_by_expr(lower(F("title")), false)
        .fetch(pool)
        .await
        .expect("lower()");
    assert_eq!(ids(&got), [4, 3, 2, 1]);
    let got: Vec<String> = Post::objects()
        .distinct()
        .order_by_expr(replace(F("title"), "x", "a"), false)
        .values_list_flat("title")
        .fetch::<String>(pool)
        .await
        .expect("an expression with binds");
    assert_eq!(got, ["a", "xd", "b", "c"], "xd sorts as ad");
}

/// LIKE against a column is case-sensitive, or refused on SQLite.
async fn like_against_a_column(pool: &Pool) {
    seed(pool).await;
    let got = Post::objects()
        .where_raw(WhereExpr::ExprCompare {
            lhs: F("title").into(),
            op: Op::Like,
            rhs: F("pattern").into(),
        })
        .order_by(&[("id", false)])
        .fetch(pool)
        .await;
    match pool.dialect().kind() {
        DialectKind::Sqlite => assert!(
            matches!(
                got,
                Err(ExecError::Sql(SqlError::OpNotSupportedInDialect { .. }))
            ),
            "SQLite LIKE ignores case: {got:?}"
        ),
        DialectKind::Postgres | DialectKind::Mysql => {
            assert_eq!(ids(&got.expect("like")), [2, 3])
        }
        _ => unreachable!("unhandled variant"),
    }
}

/// `where_raw` and `Q` are checked against the model at `compile()`.
async fn raw_and_q_checked_at_compile(pool: &Pool) {
    let _ = pool;
    // The FK field `author` is stored in column `author`, not `author_id`.
    let r = Post::objects().where_(Q::eq("author_id", 1_i64)).compile();
    assert!(
        matches!(r, Err(QueryError::UnknownField { ref field, .. }) if field == "author_id"),
        "{r:?}"
    );
    let r = Post::objects()
        .where_(Q::eq("id", 1_i64) | Q::eq("nope", 1_i64))
        .compile();
    assert!(
        matches!(r, Err(QueryError::UnknownField { ref field, .. }) if field == "nope"),
        "{r:?}"
    );
    let r = Post::objects()
        .where_raw(WhereExpr::Predicate(Filter::new(
            "title",
            Op::Eq,
            SqlValue::I64(5),
        )))
        .compile();
    assert!(matches!(r, Err(QueryError::TypeMismatch { .. })), "{r:?}");
    Post::objects()
        .where_(Q::eq("author", 1_i64) & Q::in_("id", [1_i64, 2]) & Q::like("rank", "%1%"))
        .compile()
        .expect("valid columns pass");
}

/// `refresh_from_db` and `fresh` reload a row outside the global scopes.
async fn refresh_ignores_global_scopes(pool: &Pool) {
    Doc {
        id: 1,
        shown: false,
        n: 1,
    }
    .insert(pool)
    .await
    .expect("doc");
    let mut doc = Doc {
        id: 1,
        shown: false,
        n: 0,
    };
    doc.refresh_from_db(pool).await.expect("hidden row reloads");
    assert_eq!(doc.n, 1);
    assert!(doc.fresh(pool).await.expect("fresh").is_some());
}

/// `to_sql_with_binds` is the statement `fetch` runs: run as text it finds
/// the same rows, scope, join and order included. `Debug` hides the values.
async fn sql_with_binds_shown_is_what_fetch_runs(pool: &Pool) {
    seed(pool).await;
    for (id, shown) in [(1, true), (2, false)] {
        let doc = Doc { id, shown, n: 7 };
        doc.insert(pool).await.expect("doc");
    }
    let run = |sql: String| async move {
        let rows: Vec<(i64,)> = rustango::sql::raw_query_pool(&sql, Vec::new(), pool)
            .await
            .unwrap_or_else(|e| panic!("{e}: {sql}"));
        rows.into_iter().map(|(id,)| id).collect::<Vec<_>>()
    };
    let wrapped = |sql: String| format!("SELECT q.id FROM ({sql}) q ORDER BY q.id");

    let docs = || {
        let sevens = SqlValue::List(vec![SqlValue::I64(7), SqlValue::I64(8)]);
        Doc::objects().filter("n__in", sevens)
    };
    let sql = docs().to_sql_with_binds(pool).expect("render");
    assert_eq!(run(wrapped(sql)).await, [1], "the global scope is in");

    let posts = || {
        Post::objects()
            .filter("author__name__startswith", "a")
            .filter("title__ne", "o'b? $1 -- \"`")
            .order_by(&[("rank", true)])
            .limit(1)
    };
    let sql = posts().to_sql_with_binds(pool).expect("render");
    let fetched = ids(&posts().fetch(pool).await.expect("fetch"));
    assert_eq!(run(wrapped(sql.clone())).await, fetched, "{sql}");
    assert!(sql.contains("'o''b? $1 -- \"`'"), "{sql}");

    let none = || Doc::objects().filter("n__in", SqlValue::List(Vec::new()));
    let sql = none().to_sql_with_binds(pool).expect("render");
    assert_eq!(run(wrapped(sql)).await, [] as [i64; 0], "an empty list");
    let many = SqlValue::List((0..2_000).map(SqlValue::I64).collect());
    let sql = Doc::objects().filter("n__in", many).to_sql_with_binds(pool);
    let sql = sql.expect("render");
    assert!(sql.contains("1999"), "{sql}");
    assert_eq!(run(wrapped(sql)).await, [1], "a long list");
    let typo = Doc::objects().filter("nn", 1_i64).to_sql_with_binds(pool);
    assert!(matches!(typo, Err(ExecError::Query(_))), "{typo:?}");

    let plain = posts().to_sql(pool).expect("render");
    let compiled = posts().to_compiled(pool).expect("render");
    assert_eq!(plain, compiled.sql);
    assert!(!plain.contains("o''b"), "{plain}");
    let shown = format!("{compiled:?}");
    assert!(
        shown.contains("BindParams(") && !shown.contains("o'b"),
        "{shown}"
    );
}

fn column(rows: &[std::collections::HashMap<String, SqlValue>], key: &str) -> Vec<i64> {
    let int = |v: &SqlValue| match v {
        SqlValue::I64(n) => *n,
        v => panic!("{key}: {v:?}"),
    };
    rows.iter().map(|r| int(&r[key])).collect()
}

/// An `order_by` before the totals sorts them.
async fn an_order_before_the_totals_is_kept(pool: &Pool) {
    seed(pool).await;
    let n = || count_all().into();
    let by_rank = || Post::objects().order_by(&[("rank", true)]);

    let rows = by_rank()
        .annotate("n", n())
        .fetch(pool)
        .await
        .expect("per row");
    assert_eq!(column(&rows, "id"), [4, 2, 3, 1], "annotate");
    let rows = by_rank().reverse().annotate("n", n()).fetch(pool).await;
    assert_eq!(column(&rows.expect("reversed"), "id"), [1, 3, 2, 4]);
    let top = by_rank().limit(3).annotate("n", n()).fetch(pool).await;
    assert_eq!(column(&top.expect("top"), "id"), [4, 2, 3], "after a limit");

    let by_grp = Post::objects().order_by(Post::grp.desc()).values(&["grp"]);
    let by_grp = by_grp.annotate("n", n()).fetch(pool).await;
    assert_eq!(column(&by_grp.expect("values"), "grp"), [2, 1], "values");
    let by_lower = Post::objects().order_by_expr(F("grp") * -1_i64, false);
    let by_lower = by_lower.aggregate().group_by("grp").annotate("n", n());
    let by_lower = by_lower.fetch(pool).await.expect("expression");
    assert_eq!(
        column(&by_lower, "grp"),
        [2, 1],
        "an expression over the key"
    );
    let by_total = Post::objects()
        .order_by(&[("total", true)])
        .values(&["grp"]);
    let by_total = by_total.annotate("total", sum("rank").into());
    let by_total = by_total.fetch(pool).await.expect("a total");
    assert_eq!(column(&by_total, "total"), [11, 6], "a total's own name");

    let own = by_rank().annotate("n", n()).order_by(&[("id", false)]);
    let own = own.fetch(pool).await.expect("own order");
    assert_eq!(
        column(&own, "id"),
        [1, 2, 3, 4],
        "the totals' own order wins"
    );
    let numbered = by_rank().annotate("rn", row_number().order_by(&[("id", false)]).into());
    let numbered = numbered.fetch(pool).await.expect("window");
    assert_eq!(column(&numbered, "rn"), [4, 2, 3, 1], "a window alone");
}

/// An order the totals cannot follow is an error, unless it chose the rows.
async fn an_order_the_totals_cannot_follow_is_refused(pool: &Pool) {
    seed(pool).await;
    let n = || count_all().into();
    let by_rank = || Post::objects().order_by(&[("rank", true)]);
    let refused = |q: rustango::query::AggregateBuilder<Post>, want: &str| match q.compile() {
        Err(QueryError::OrderNotInResult { column, .. }) => assert_eq!(column, want),
        other => panic!("{want}: {other:?}"),
    };
    refused(by_rank().values(&["grp"]).annotate("n", n()), "rank");
    refused(by_rank().aggregate().annotate("n", n()), "rank");
    refused(
        by_rank().distinct().values(&["grp"]).annotate("n", n()),
        "rank",
    );
    let by_name = Post::objects().order_by(&[("author__name", false)]);
    refused(by_name.annotate("n", n()), "author.name");
    let lowered = Post::objects().order_by_expr(lower(Post::title.f()), false);
    refused(lowered.values(&["grp"]).annotate("n", n()), "title");

    let top = by_rank()
        .limit(2)
        .aggregate()
        .annotate("s", sum("rank").into());
    let top = top.fetch(pool).await.expect("the top two");
    assert_eq!(column(&top, "s"), [14]);
    let cleared = by_rank().unordered().aggregate().annotate("n", n());
    assert_eq!(
        column(&cleared.fetch(pool).await.expect("cleared"), "n"),
        [4]
    );
    assert_eq!(by_rank().count(pool).await.expect("count"), 4);
    let total = by_rank().sum::<i64>("rank", pool).await;
    assert_eq!(total.expect("sum"), Some(17));
}

/// `values_list` keeps a `select_related` join that another part reads, and
/// only then.
async fn values_keep_a_related_join_that_is_read(pool: &Pool) {
    seed(pool).await;
    let list = |qs: rustango::query::QuerySet<Post>| qs.values_list(&["id"]);
    let ints = |rows: Vec<Vec<SqlValue>>| {
        let rows = rows.into_iter().map(|r| match r.as_slice() {
            [SqlValue::I64(id)] => *id,
            other => panic!("{other:?}"),
        });
        rows.collect::<Vec<_>>()
    };
    let related = || Post::objects().select_related("author");
    let by_name = related().order_by_expr(aliased("author", "name"), false);
    let by_name = list(by_name.order_by(&[("id", false)])).fetch(pool).await;
    assert_eq!(ints(by_name.expect("order")), [2, 4, 1, 3]);

    let on = |lhs| WhereExpr::ExprCompare {
        lhs,
        op: Op::Eq,
        rhs: aliased("author", "id"),
    };
    let twin = Join::inner(Author::SCHEMA, "twin", on(aliased("twin", "id")));
    let joined = || related().join(twin.clone()).order_by(&[("id", false)]);
    let rows = list(joined()).fetch(pool).await;
    assert_eq!(ints(rows.expect("join")), [1, 2, 3, 4]);
    let named = joined().values_list(&["id", "author__name"]);
    assert_eq!(named.fetch(pool).await.expect("both").len(), 4);

    let unread = list(related().order_by(&[("id", false)]))
        .compile()
        .unwrap();
    assert!(unread.joins.is_empty(), "{:?}", unread.joins);
    let late = Post::objects().union(Post::objects());
    let late = list(late.select_related("author").order_by(&[("id", false)]));
    assert_eq!(ints(late.fetch(pool).await.expect("late")), [1, 2, 3, 4]);
}

/// The order inside a DISTINCT ON subquery picks the row; PG lost it.
async fn a_nested_distinct_on_keeps_its_order(pool: &Pool) {
    seed(pool).await;
    let best = Post::objects()
        .distinct_on(&["grp"])
        .order_by(&[("grp", false), ("rank", true)]);
    let mut best = best.compile().expect("compile");
    best.projection = Some(vec!["id"]);
    let got = Post::objects()
        .where_in_subquery("id", best)
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("nested DISTINCT ON");
    assert_eq!(ids(&got), [2, 4], "highest rank per group");
}

/// DISTINCT ON a column the joined table has too, and the output leaves out.
async fn distinct_on_a_name_both_tables_have(pool: &Pool) {
    seed(pool).await;
    let rows = Post::objects()
        .distinct_on(&["id"])
        .order_by(&[("id", false)])
        .values_list(&["title", "author__name"])
        .fetch(pool)
        .await
        .expect("DISTINCT ON under a join");
    let text = |s: &str| SqlValue::String(s.into());
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[1], [text("c"), text("amy")]);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        aggregate_alone_is_one_row,
        last_under_distinct_on_keeps_the_groups_row,
        count_over_distinct_relation_order_limit,
        empty_in_lists,
        distinct_ordered_by_an_expression,
        like_against_a_column,
        raw_and_q_checked_at_compile,
        refresh_ignores_global_scopes,
        sql_with_binds_shown_is_what_fetch_runs,
        an_order_before_the_totals_is_kept,
        an_order_the_totals_cannot_follow_is_refused,
        values_keep_a_related_join_that_is_read,
        a_nested_distinct_on_keeps_its_order,
        distinct_on_a_name_both_tables_have,
    ],
}
