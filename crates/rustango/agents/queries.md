# Queries

A queryset, `Model::objects()`, builds a SELECT, UPDATE or DELETE in Rust and runs it on PostgreSQL, MySQL or SQLite. It is part of the core and needs no cargo feature; other names: ORM, query builder, filters, joins, aggregates, QuerySet.

## When to use

- Use it for every read and every bulk write on your models.
- Don't write SQL for filters, joins, counts, upserts or `GROUP BY`: the ORM has them, on all three databases.
- Use raw SQL (`raw_query_pool`, see [database](database.md)) only for what the builder cannot say.

## Cargo feature

None.

## Example

```rust
use rustango::core::aggregates::sum;
use rustango::core::F;
use rustango::prelude::*;
use rustango::sql::Pool;

#[derive(Model, Debug, Clone)]
#[rustango(table = "posts")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub status: String,
    pub views: i64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    rustango::testkit::create_tables_for::<Post>(&pool).await?;
    let mut rows = [("live", 5), ("draft", 0)]
        .map(|(s, views)| Post { id: Auto::Unset, status: s.into(), views });
    Post::bulk_insert(&mut rows, &pool).await?;

    // Strict: the compiler checks the column and the type.
    let live = Post::objects()
        .where_(Post::status.eq("live"))
        .order_by(Post::views.desc())
        .limit(20)
        .fetch(&pool).await?;
    // Relaxed: names as strings, for names you get at run time.
    let busy = Post::objects().filter("views__gte", 1_i64).count(&pool).await?;
    // One UPDATE in the database: no lost counts.
    Post::objects()
        .where_(Post::status.eq("live"))
        .update()
        .set_expr("views", F("views") + 1_i64)
        .execute(&pool).await?;
    // A total over a formula, for each status.
    let rows = Post::objects()
        .values(&["status"])
        .annotate("double", sum(Post::views.f() * 2_i64).into())
        .order_by(&[("status", true)])
        .fetch(&pool).await?;
    assert_eq!(rows[0]["double"], 12_i64.into());
    let total = Post::objects().sum::<i64>(Post::views, &pool).await?;
    assert_eq!((live.len(), busy, total), (1, 1, Some(6)));
    Ok(())
}
```

## Options

- Filters: `eq ne gt gte lt lte is_in not_in like ilike between is_null`; as strings `views__gte`, `title__icontains`, `author__name`.
- Related rows: `.select_related(Comment::post)` joins a `ForeignKey`; `fetch_with_prefetch_related(qs, "tags", &pool)` loads many-to-many and reverse rows.
- Partial save: `post.save_partial(&["title"], &pool)`. Upsert: `Post::bulk_upsert(&rows, &["key"], &["title"], &pool)`.
- Groups: `.values(&["status"]).annotate("n", count_all().into())`.
- Per month: `.aggregate().group_by_expr("month", bucket(Sale::placed_at.f(), DateKind::Month))`; also `Day`, `Week(WeekStart::Monday)`, `Quarter`, `Year`, and `.zone(offset)`. The key is a date on every database.
- `decimal_div(a, b)`: a decimal division, `NULL` for a zero divisor. `/` on integers drops the fraction.

## Errors

- `QueryError::UnknownField`: a wrong string name, found when the query is compiled or run.
- `SqlError::Arithmetic`: a `Decimal` with a float, or `/` on a `Decimal`, in a total. Use `cast` or `decimal_div`.

## Traps

- "`QuerySet` is not an iterator" means a missing `use rustango::prelude::*;`.
- Bulk deletes remove rows for real, even on a soft-delete model.
- `fetch` has no limit of its own: add `.limit(n)`.
- MySQL leaves the ids unset after `bulk_insert`.

## Full guide

[ORM](https://github.com/ujeenet/rustango/blob/main/docs/orm.md)
