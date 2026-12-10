//! The strict (typed column) ORM flavour emits the same SQL and reads the
//! same rows as the relaxed (string) one, on every backend. Each field
//! here has a column name unlike its Rust name, so a typed key that hands
//! the wrong one to the writer fails.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::aggregates::{count, sum};
use rustango::core::window::row_number;
use rustango::core::{Column as _, Model as _, NullsOrder, F};
use rustango::query::QuerySet;
use rustango::sql::{fetch_aggregate_dict, Auto, FetcherPool as _, ForeignKey, Pool};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "oflv_author", app = "oflv")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64, column = "full_name")]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "oflv_post", app = "oflv")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(column = "writer_id")]
    pub author: ForeignKey<Author>,
    #[rustango(column = "cat_n")]
    pub category: i64,
    #[rustango(column = "views_n")]
    pub views: i64,
    #[rustango(column = "likes_n")]
    pub likes: i64,
    #[rustango(column = "score_n")]
    pub score: Option<i64>,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, Post::SCHEMA.table).await;
    rustango::testkit::matrix::fresh_table::<Author>(pool).await;
    rustango::testkit::matrix::fresh_table::<Post>(pool).await;
}

/// Two authors; posts `(author, category, views, likes, score)`.
async fn seed(pool: &Pool) -> [i64; 2] {
    let mut ids = [0; 2];
    for (i, name) in ["ann", "bob"].into_iter().enumerate() {
        let mut a = Author {
            id: Auto::Unset,
            name: name.into(),
        };
        a.save(pool).await.expect("author");
        ids[i] = a.id.get().copied().expect("author id");
    }
    let rows = [
        (0, 1, 10, 1, Some(5)),
        (0, 2, 30, 4, None),
        (1, 1, 20, 9, Some(7)),
        (1, 2, 40, 2, None),
        (1, 1, 50, 3, Some(1)),
    ];
    for (a, category, views, likes, score) in rows {
        let mut p = Post {
            id: Auto::Unset,
            author: ForeignKey::unloaded(ids[a]),
            category,
            views,
            likes,
            score,
        };
        p.save(pool).await.expect("post");
    }
    ids
}

fn select_sql(pool: &Pool, qs: QuerySet<Post>) -> String {
    let q = qs.compile().expect("compile select");
    pool.dialect()
        .compile_select(&q)
        .expect("render select")
        .sql
}

async fn views_in_order(pool: &Pool, qs: QuerySet<Post>) -> Vec<i64> {
    qs.fetch(pool)
        .await
        .expect("fetch")
        .into_iter()
        .map(|p| p.views)
        .collect()
}

/// `order_by` with typed keys, NULL placement and `reorder`.
async fn typed_order_matches_relaxed(pool: &Pool) {
    seed(pool).await;
    let strict = || {
        Post::objects()
            .order_by(Post::score.desc().nulls_last())
            .order_by(Post::views.asc())
    };
    let relaxed = || {
        Post::objects()
            .order_by_with_nulls(&[("score", true, NullsOrder::Last)])
            .order_by(&[("views", false)])
    };
    assert_eq!(select_sql(pool, strict()), select_sql(pool, relaxed()));
    assert_eq!(views_in_order(pool, strict()).await, [20, 10, 50, 30, 40]);
    assert_eq!(views_in_order(pool, relaxed()).await, [20, 10, 50, 30, 40]);

    let strict = || Post::objects().order_by([Post::category.asc(), Post::views.desc()]);
    let relaxed = || Post::objects().order_by(&[("category", false), ("views", true)]);
    assert_eq!(select_sql(pool, strict()), select_sql(pool, relaxed()));
    assert_eq!(views_in_order(pool, strict()).await, [50, 20, 10, 40, 30]);

    let strict = Post::objects()
        .order_by(Post::category.asc())
        .reorder(Post::likes.desc());
    assert_eq!(views_in_order(pool, strict).await, [20, 30, 50, 40, 10]);
}

/// `Column::f` in `set_expr`, `*_expr` filters and `order_by_expr`.
async fn typed_f_in_update_and_filter(pool: &Pool) {
    seed(pool).await;
    let update_sql = |b: rustango::query::UpdateBuilder<Post>| {
        let q = b.compile().expect("compile update");
        pool.dialect()
            .compile_update(&q)
            .expect("render update")
            .sql
    };
    let strict = || {
        Post::objects()
            .where_(Post::views.eq(10))
            .update()
            .set_typed(Post::views.set_expr(Post::views.f() + Post::likes.f() * 2_i64))
    };
    let relaxed = Post::objects()
        .where_(Post::views.eq(10))
        .update()
        .set_expr("views", F("views_n") + F("likes_n") * 2_i64);
    assert_eq!(update_sql(strict()), update_sql(relaxed));
    let n = rustango::sql::UpdaterPool::execute(strict(), pool)
        .await
        .expect("update");
    assert_eq!(n, 1);
    // 10 + 1 * 2
    let qs = Post::objects().where_(Post::views.eq(12));
    assert_eq!(views_in_order(pool, qs).await, [12]);

    let strict = || {
        Post::objects()
            .where_(Post::views.gt_expr(Post::likes.f() * 5_i64))
            .order_by(Post::views.asc())
    };
    let relaxed = || {
        Post::objects()
            .where_(Post::views.gt_expr(F("likes_n") * 5_i64))
            .order_by(&[("views", false)])
    };
    assert_eq!(select_sql(pool, strict()), select_sql(pool, relaxed()));
    assert_eq!(views_in_order(pool, strict()).await, [12, 30, 40, 50]);
    let bare = Post::objects()
        .where_(Post::likes.lt_expr(Post::score))
        .order_by(Post::views.asc());
    assert_eq!(views_in_order(pool, bare).await, [12]);

    let strict = || Post::objects().order_by_expr(Post::views.f() + Post::likes.f(), true);
    let relaxed = || Post::objects().order_by_expr(F("views_n") + F("likes_n"), true);
    assert_eq!(select_sql(pool, strict()), select_sql(pool, relaxed()));
    assert_eq!(views_in_order(pool, strict()).await, [50, 40, 30, 20, 12]);
}

/// `select_related(Post::author)` and the typed `fetch_with_prefetch`.
async fn typed_relations(pool: &Pool) {
    let ids = seed(pool).await;
    let strict = || {
        Post::objects()
            .select_related(Post::author)
            .order_by(Post::views.asc())
    };
    let relaxed = || {
        Post::objects()
            .select_related("author")
            .order_by(&[("views", false)])
    };
    assert_eq!(select_sql(pool, strict()), select_sql(pool, relaxed()));
    let names: Vec<String> = strict()
        .fetch(pool)
        .await
        .expect("select_related")
        .into_iter()
        .map(|p| p.author.value().expect("loaded").name.clone())
        .collect();
    assert_eq!(names, ["ann", "bob", "ann", "bob", "bob"]);

    let strict: Vec<(Author, Vec<Post>)> =
        rustango::sql::fetch_with_prefetch(Author::objects(), Post::author, pool)
            .await
            .expect("typed prefetch");
    let relaxed: Vec<(Author, Vec<Post>)> =
        rustango::sql::fetch_with_prefetch(Author::objects(), "author", pool)
            .await
            .expect("relaxed prefetch");
    let shape = |rows: Vec<(Author, Vec<Post>)>| {
        let mut out: Vec<(i64, Vec<i64>)> = rows
            .into_iter()
            .map(|(a, ps)| {
                let mut views: Vec<i64> = ps.into_iter().map(|p| p.views).collect();
                views.sort_unstable();
                (a.id.get().copied().expect("id"), views)
            })
            .collect();
        out.sort_unstable();
        out
    };
    let want = vec![(ids[0], vec![10, 30]), (ids[1], vec![20, 40, 50])];
    assert_eq!(shape(strict), want);
    assert_eq!(shape(relaxed), want);
}

/// Typed `sum` / `count`, `group_by`, aggregate `order_by`, window keys
/// and the queryset `sum` terminal.
async fn typed_aggregate_group_by(pool: &Pool) {
    let ids = seed(pool).await;
    let aggregate_sql = |q: &rustango::core::AggregateQuery| {
        pool.dialect()
            .compile_aggregate(q)
            .expect("render aggregate")
            .sql
    };
    let strict = Post::objects()
        .aggregate()
        .group_by(Post::author)
        .annotate("total", sum(Post::views).into())
        .annotate("n", count(Post::id).into())
        .order_by(Post::author.asc())
        .compile()
        .expect("strict aggregate");
    let relaxed = Post::objects()
        .aggregate()
        .group_by("author")
        .annotate("total", sum("views_n").into())
        .annotate("n", count("id").into())
        .order_by(&[("author", false)])
        .compile()
        .expect("relaxed aggregate");
    assert_eq!(aggregate_sql(&strict), aggregate_sql(&relaxed));
    let rows = fetch_aggregate_dict(&strict, pool).await.expect("fetch");
    assert_eq!(
        rows,
        fetch_aggregate_dict(&relaxed, pool).await.expect("fetch")
    );
    let totals: Vec<(i64, i64)> = rows
        .iter()
        .map(|r| (int(&r["writer_id"]), int(&r["total"])))
        .collect();
    assert_eq!(totals, [(ids[0], 40), (ids[1], 110)]);

    let window = |strict: bool| {
        let rn = if strict {
            row_number()
                .partition_by(Post::author)
                .order_by(Post::views.desc())
        } else {
            row_number()
                .partition_by("writer_id")
                .order_by(&[("views_n", true)])
        };
        Post::objects()
            .aggregate()
            .group_by(Post::id)
            .group_by(Post::author)
            .group_by(Post::views)
            .annotate("_n", count(Post::id).into())
            .annotate("rn", rn.into())
            .order_by(Post::views.asc())
            .compile()
            .expect("window aggregate")
    };
    assert_eq!(aggregate_sql(&window(true)), aggregate_sql(&window(false)));
    let ranks: Vec<(i64, i64)> = fetch_aggregate_dict(&window(true), pool)
        .await
        .expect("window rows")
        .iter()
        .map(|r| (int(&r["views_n"]), int(&r["rn"])))
        .collect();
    assert_eq!(ranks, [(10, 2), (20, 3), (30, 1), (40, 2), (50, 1)]);

    let strict = Post::objects()
        .sum::<i64>(Post::views, pool)
        .await
        .expect("typed sum");
    let relaxed = Post::objects()
        .sum::<i64>("views", pool)
        .await
        .expect("relaxed sum");
    assert_eq!((strict, relaxed), (Some(150), Some(150)));
}

fn int(v: &rustango::core::SqlValue) -> i64 {
    use rustango::core::SqlValue;
    match v {
        SqlValue::I64(n) => *n,
        SqlValue::I32(n) => i64::from(*n),
        SqlValue::I16(n) => i64::from(*n),
        other => panic!("not an integer: {other:?}"),
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        typed_order_matches_relaxed,
        typed_f_in_update_and_filter,
        typed_relations,
        typed_aggregate_group_by,
    ],
}
