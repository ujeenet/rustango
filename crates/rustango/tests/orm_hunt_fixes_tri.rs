//! ORM fixes from the 0.71.0 hunts: relation spans with regex/JSON ops, MySQL
//! `SET` order, uuid-v7 upsert, scoped relation subqueries, proxy content
//! types, `DISTINCT ON` locks, routed locking reads and `bulk_update` checks.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::prelude::*;
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rustango::core::{Filter, Op, QueryError, SqlValue, WhereExpr, F};
use rustango::orm::databases::{self, DatabaseRouter};
use rustango::sql::{Auto, DialectKind, ExecError, ForeignKey, Pool};
use rustango::{tri_dialect_test, Model};
use uuid::Uuid;

fn live_only() -> WhereExpr {
    WhereExpr::Predicate(Filter::new("deleted_at", Op::IsNull, SqlValue::Bool(true)))
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "q12_author",
    app = "q12",
    reverse_has(name = "books", child = "Book", child_fk_column = "author_id"),
    m2m(
        name = "tags",
        to = "q12_tag",
        through = "q12_author_tag",
        src = "author_id",
        dst = "tag_id",
        auto_create = false
    )
)]
pub struct Author {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub name: String,
    pub profile: serde_json::Value,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_book", app = "q12", global_scope(name = "live", apply = live_only))]
pub struct Book {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(column = "author_id")]
    pub author: ForeignKey<Author>,
    #[rustango(max_length = 40)]
    pub title: String,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_tag", app = "q12", global_scope(name = "live", apply = live_only))]
pub struct Tag {
    #[rustango(primary_key)]
    pub id: i64,
    pub weight: i64,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_author_tag", app = "q12")]
pub struct AuthorTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub author_id: i64,
    pub tag_id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "q12_post",
    app = "q12",
    generic_has(
        name = "comments",
        child = "Comment",
        ct_column = "ct_id",
        pk_column = "object_pk"
    )
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: i64,
}

/// Shares `Post`'s table, so it gets a content-type row of its own.
#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_post", app = "q12", proxy)]
pub struct ActivePost {
    #[rustango(primary_key)]
    pub id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_comment", app = "q12", global_scope(name = "live", apply = live_only))]
#[rustango(generic_fk(name = "target", ct_column = "ct_id", pk_column = "object_pk"))]
pub struct Comment {
    #[rustango(primary_key)]
    pub id: i64,
    pub ct_id: i64,
    pub object_pk: i64,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_item", app = "q12")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: i64,
    pub price: i64,
    pub old_price: i64,
    pub a: i64,
    pub b: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_slot", app = "q12", unique_together = "a, b")]
pub struct Slot {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
    #[rustango(max_length = 16)]
    pub a: String,
    #[rustango(max_length = 16)]
    pub b: String,
    #[rustango(max_length = 16)]
    pub label: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_plain", app = "q12")]
pub struct Plain {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
    #[rustango(max_length = 16)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_doc", app = "q12", audit(track = "name"))]
pub struct Doc {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 16)]
    pub name: String,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_job", app = "q12")]
pub struct Job {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 16)]
    pub queue: String,
    #[rustango(max_length = 16)]
    pub state: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_rec", app = "q12")]
pub struct Rec {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 10)]
    pub name: String,
    #[rustango(max_length = 8, choices = "a:A, b:B")]
    pub status: String,
    #[rustango(max_length = 40, validators = "email")]
    pub email: String,
}

/// A self-FK tree, spanned through from [`Entry`].
#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_cat", app = "q12")]
pub struct Cat {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(fk = "self", on = "id")]
    pub parent_id: Option<i64>,
}

/// FKs whose columns differ from their field names, and a decimal.
#[derive(Model, Debug, Clone)]
#[rustango(table = "q12_entry", app = "q12")]
pub struct Entry {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(column = "author_id")]
    pub author: ForeignKey<Author>,
    #[rustango(column = "cat_id")]
    pub cat: Option<ForeignKey<Cat>>,
    pub views: i64,
    pub amount: rust_decimal::Decimal,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    for t in [Entry::SCHEMA, Cat::SCHEMA] {
        drop_table(pool, t.table).await;
    }
    for t in [Book::SCHEMA, AuthorTag::SCHEMA] {
        drop_table(pool, t.table).await;
    }
    fresh_table::<Author>(pool).await;
    fresh_table::<Book>(pool).await;
    fresh_table::<Tag>(pool).await;
    fresh_table::<AuthorTag>(pool).await;
    fresh_table::<Post>(pool).await;
    fresh_table::<Comment>(pool).await;
    fresh_table::<Item>(pool).await;
    fresh_table::<Slot>(pool).await;
    fresh_table::<Plain>(pool).await;
    fresh_table::<Doc>(pool).await;
    fresh_table::<Job>(pool).await;
    fresh_table::<Rec>(pool).await;
    fresh_table::<Cat>(pool).await;
    fresh_table::<Entry>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
}

fn kind(pool: &Pool) -> DialectKind {
    pool.dialect().kind()
}

fn author(id: i64, name: &str, role: &str) -> Author {
    Author {
        id,
        name: name.into(),
        profile: serde_json::json!({ "role": role }),
    }
}

fn book(id: i64, author: i64, title: &str, gone: bool) -> Book {
    Book {
        id,
        author: ForeignKey::new(author),
        title: title.into(),
        deleted_at: gone.then(Utc::now),
    }
}

fn int(row: &HashMap<String, SqlValue>, key: &str) -> i64 {
    match row.get(key) {
        Some(SqlValue::I64(n)) => *n,
        Some(SqlValue::I32(n)) => i64::from(*n),
        other => panic!("`{key}`: {other:?}"),
    }
}

// ---- spans: regex and JSON containment over a relation ----

async fn span_lookups_take_regex_and_json_contains(pool: &Pool) {
    author(1, "Ann", "admin").insert(pool).await.expect("ann");
    author(2, "Bob", "user").insert(pool).await.expect("bob");
    book(1, 1, "by-ann", false).insert(pool).await.expect("b1");
    book(2, 2, "by-bob", false).insert(pool).await.expect("b2");

    let titles = |rows: Vec<Book>| {
        let mut t: Vec<String> = rows.into_iter().map(|b| b.title).collect();
        t.sort();
        t
    };
    // SQLite ships no REGEXP function: a plain `__regex` fails there too.
    let regexes: &[(&str, &str)] = if kind(pool) == DialectKind::Sqlite {
        &[]
    } else {
        &[
            ("regex", "^A"),
            ("iregex", "^a"),
            ("regex", "^a"),
            ("iregex", "^B"),
        ]
    };
    for &(op, pattern) in regexes {
        // The same predicate on the author itself is the reference.
        let own = Author::objects()
            .filter(&format!("name__{op}"), pattern)
            .fetch(pool)
            .await
            .expect("plain lookup");
        let mut want: Vec<String> = own
            .iter()
            .map(|a| format!("by-{}", a.name.to_lowercase()))
            .collect();
        want.sort();
        let got = Book::objects()
            .filter(&format!("author__name__{op}"), pattern)
            .fetch(pool)
            .await
            .unwrap_or_else(|e| panic!("author__name__{op} {pattern}: {e}"));
        assert_eq!(titles(got), want, "author__name__{op} {pattern}");
    }
    if kind(pool) != DialectKind::Sqlite {
        let ann = Book::objects()
            .filter("author__name__regex", "^A")
            .fetch(pool)
            .await
            .unwrap();
        assert_eq!(titles(ann), ["by-ann"]);
    }
    let admin = Book::objects()
        .filter(
            "author__profile__contains",
            serde_json::json!({ "role": "admin" }),
        )
        .fetch(pool)
        .await
        .expect("json contains over a span");
    assert_eq!(titles(admin), ["by-ann"]);
}

// ---- MySQL: SET expressions read the row's old values ----

async fn set_expressions_read_old_values(pool: &Pool) {
    let row = |id| Item {
        id,
        price: 5,
        old_price: 0,
        a: 1,
        b: 2,
    };
    row(1).insert(pool).await.expect("item");
    Item::objects()
        .filter("id", 1_i64)
        .update()
        .set("price", 10_i64)
        .set_expr("old_price", F("price"))
        .execute_on(pool)
        .await
        .expect("update");
    let stored = Item::objects().fetch(pool).await.expect("fetch");
    assert_eq!(
        (stored[0].price, stored[0].old_price),
        (10, 5),
        "old_price reads the price from before the update"
    );

    let swap = Item::objects()
        .filter("id", 1_i64)
        .update()
        .set_expr("a", F("b"))
        .set_expr("b", F("a"))
        .execute_on(pool)
        .await;
    let stored = Item::objects().fetch(pool).await.expect("fetch");
    if kind(pool) == DialectKind::Mysql {
        // A swap has no safe order there: refused, not half done.
        assert!(swap.is_err(), "{swap:?}");
        assert_eq!((stored[0].a, stored[0].b), (1, 2));
    } else {
        swap.expect("swap");
        assert_eq!((stored[0].a, stored[0].b), (2, 1));
    }
}

/// The same through a JSON path, the table's own name and subqueries: MySQL
/// stored the new value where the old one was read.
async fn nested_set_expressions_read_old_values(pool: &Pool) {
    use rustango::core::{case, Expr, JsonAs};
    author(1, "none", "free")
        .insert(pool)
        .await
        .expect("author");
    let write = |name: Expr| {
        Author::objects()
            .filter("id", 1_i64)
            .update()
            .set("profile", serde_json::json!({ "role": "pro" }))
            .set_expr("name", name)
            .execute_on(pool)
    };
    let role = rustango::core::funcs::json_path(F("profile"), &["role"], JsonAs::Text);
    write(role).await.expect("json path");
    let stored = Author::objects().fetch(pool).await.expect("fetch");
    assert_eq!(stored[0].name, "free");
    assert_eq!(stored[0].profile["role"], "pro");
    // Each needs the other's old value: no order is right on MySQL.
    let swap = Author::objects()
        .update()
        .set_expr(
            "profile",
            case()
                .when(
                    WhereExpr::Predicate(Filter::new("name", Op::Eq, "free")),
                    Expr::Literal(serde_json::json!({ "role": "x" }).into()),
                )
                .default(F("profile")),
        )
        .set_expr(
            "name",
            rustango::core::funcs::json_path(F("profile"), &["role"], JsonAs::Text),
        )
        .execute_on(pool)
        .await;
    assert_eq!(swap.is_err(), kind(pool) == DialectKind::Mysql, "{swap:?}");

    let reset = || async {
        Item::objects().delete_on(pool).await.expect("clear");
        let row = Item {
            id: 1,
            price: 5,
            old_price: 0,
            a: 1,
            b: 2,
        };
        row.insert(pool).await.expect("item");
        Tag::objects().delete_on(pool).await.expect("clear");
        for (id, weight) in [(5, 50), (10, 100)] {
            let tag = Tag {
                id,
                weight,
                deleted_at: None,
            };
            tag.insert(pool).await.expect("tag");
        }
    };
    // The tag whose id is the item's price: it weighs 50 before the write.
    let matching = || {
        Tag::objects()
            .where_raw(WhereExpr::ExprCompare {
                lhs: Expr::Column("id"),
                op: Op::Eq,
                rhs: Expr::OuterRef("price"),
            })
            .compile()
            .expect("tags")
    };
    let weight = || {
        let mut q = matching();
        q.projection = Some(vec!["weight"]);
        q
    };
    let flag = |cond: WhereExpr| {
        case()
            .when(cond, Expr::Literal(1_i64.into()))
            .default(Expr::Literal(0_i64.into()))
    };
    let own = Expr::AliasedColumn {
        alias: "q12_item",
        column: "price",
    };
    let exists = |weight: i64| {
        let mut q = matching();
        q.where_clause = WhereExpr::And(vec![
            q.where_clause,
            WhereExpr::Predicate(Filter::new("weight", Op::Eq, weight)),
        ]);
        Box::new(q)
    };
    let cases: Vec<(&str, Expr, i64)> = vec![
        ("aliased", own, 5),
        ("subquery", Expr::Subquery(Box::new(weight())), 50),
        ("exists", flag(WhereExpr::Exists(exists(50))).into(), 1),
        (
            "not exists",
            flag(WhereExpr::NotExists(exists(100))).into(),
            1,
        ),
        (
            "in subquery",
            flag(WhereExpr::InSubquery {
                column: "price",
                negated: false,
                subquery: Box::new({
                    let five = Tag::objects().filter("weight", 50_i64);
                    let mut q = five.compile().expect("five");
                    q.projection = Some(vec!["id"]);
                    q
                }),
            })
            .into(),
            1,
        ),
    ];
    let mut wrong = Vec::new();
    for (what, expr, want) in cases {
        reset().await;
        Item::objects()
            .filter("id", 1_i64)
            .update()
            .set("price", 10_i64)
            .set_expr("old_price", expr)
            .execute_on(pool)
            .await
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        let stored = Item::objects().fetch(pool).await.expect("fetch");
        if (stored[0].price, stored[0].old_price) != (10, want) {
            wrong.push((what, stored[0].old_price));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

// ---- uuid-v7 upsert ----

async fn upsert_on_a_uuid_v7_pk_writes_the_row(pool: &Pool) {
    let mut p = Plain {
        id: Auto::Unset,
        name: "one".into(),
    };
    p.upsert(pool).await.expect("upsert of a new row");
    let stored = Plain::objects().fetch(pool).await.expect("fetch");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id.get(), p.id.get());
    // A second write on the same PK updates it.
    p.name = "two".into();
    p.upsert(pool).await.expect("upsert of the same id");
    let stored = Plain::objects().fetch(pool).await.expect("fetch");
    assert_eq!((stored.len(), stored[0].name.as_str()), (1, "two"));
}

async fn upsert_reads_back_the_pk_of_a_unique_together_hit(pool: &Pool) {
    let slot = |label: &str| Slot {
        id: Auto::Unset,
        a: "x".into(),
        b: "y".into(),
        label: label.into(),
    };
    let mut first = slot("first");
    if kind(pool) == DialectKind::Mysql {
        // MySQL cannot read a UUID back from an upsert: refused before it writes.
        let err = first.upsert(pool).await.expect_err("refused on MySQL");
        assert!(
            matches!(err, ExecError::UpsertPkUnreadable { .. }),
            "{err:?}"
        );
        // It says why and what to do instead.
        let msg = err.to_string();
        assert!(
            msg.contains("upsert") && msg.contains("MySQL") && msg.contains("insert"),
            "{msg}"
        );
        assert!(Slot::objects().fetch(pool).await.unwrap().is_empty());
        return;
    }
    first.upsert(pool).await.expect("new row");
    let mut second = slot("second");
    second.upsert(pool).await.expect("conflicting row");
    let stored = Slot::objects().fetch(pool).await.expect("fetch");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].label, "second");
    assert_eq!(
        second.id.get(),
        stored[0].id.get(),
        "the row keeps its id; the struct reads it back"
    );
    assert_eq!(first.id.get(), stored[0].id.get());
}

// ---- audited model, non-Auto PK, auto_now ----

async fn audited_save_with_a_plain_pk_and_an_auto_now_field(pool: &Pool) {
    let mut d = Doc {
        id: 1,
        name: "a".into(),
        updated_at: Auto::Unset,
    };
    d.insert(pool).await.expect("insert");
    d.name = "b".into();
    assert_eq!(d.save(pool).await.expect("save"), 1);
    let stored = Doc::objects().fetch(pool).await.expect("fetch");
    assert_eq!(stored[0].name, "b");
}

// ---- global scopes on relation subqueries ----

async fn relation_subqueries_apply_the_childs_global_scopes(pool: &Pool) {
    for (id, name) in [(1, "Ann"), (2, "Bob"), (3, "Cy")] {
        author(id, name, "user").insert(pool).await.expect("author");
    }
    book(1, 1, "live", false).insert(pool).await.expect("b1");
    book(2, 2, "gone", true).insert(pool).await.expect("b2");
    let ids = |rows: Vec<Author>| {
        let mut v: Vec<i64> = rows.into_iter().map(|a| a.id).collect();
        v.sort_unstable();
        v
    };
    let has = Author::objects()
        .where_has("books")
        .fetch(pool)
        .await
        .unwrap();
    assert_eq!(ids(has), [1], "where_has");
    let none = Author::objects()
        .where_doesnt_have("books")
        .fetch(pool)
        .await
        .unwrap();
    assert_eq!(ids(none), [2, 3], "where_doesnt_have");
    let counted = Author::objects()
        .where_has_count("books", Op::Gte, 1)
        .fetch(pool)
        .await
        .unwrap();
    assert_eq!(ids(counted), [1], "where_has_count");
    let rows = Author::objects()
        .annotate_count("books")
        .fetch(pool)
        .await
        .unwrap();
    let by_id: HashMap<i64, i64> = rows
        .iter()
        .map(|r| (int(r, "id"), int(r, "books_count")))
        .collect();
    assert_eq!(
        by_id,
        HashMap::from([(1, 1), (2, 0), (3, 0)]),
        "annotate_count"
    );
    use rustango::sql::annotate_count_children_on;
    let all = || Author::objects().order_by(&[("id", false)]);
    for parents in [all(), all().distinct_on(&["id"]), all().union(all())] {
        let rows = annotate_count_children_on::<Author, _>(parents, "q12_book", "author_id", pool);
        let mut counts: Vec<_> = rows
            .await
            .unwrap()
            .iter()
            .map(|(a, n)| (a.id, *n))
            .collect();
        counts.sort_unstable();
        assert_eq!(
            counts,
            [(1, 1), (2, 0), (3, 0)],
            "annotate_count_children_on"
        );
    }

    // The M2M target's scope applies to an aggregate over it.
    for (id, weight, gone) in [(1, 5, false), (2, 7, true)] {
        Tag {
            id,
            weight,
            deleted_at: gone.then(Utc::now),
        }
        .insert(pool)
        .await
        .expect("tag");
        AuthorTag {
            id: Auto::Unset,
            author_id: 1,
            tag_id: id,
        }
        .insert(pool)
        .await
        .expect("link");
    }
    let rows = Author::objects()
        .filter("id", 1_i64)
        .annotate_sum("tags", "weight")
        .fetch(pool)
        .await
        .unwrap();
    assert_eq!(int(&rows[0], "tags_sum_weight"), 5, "annotate_sum over M2M");
}

async fn generic_relations_apply_scopes_and_the_models_own_content_type(pool: &Pool) {
    use rustango::orm::contenttypes::{self, ContentType};
    // The proxy's row first, so a lookup by table finds it before `Post`'s.
    contenttypes::ensure_table(pool).await.expect("ct table");
    ContentType {
        id: Auto::Unset,
        app_label: "q12".into(),
        model_name: "activepost".into(),
        table: "q12_post".into(),
    }
    .insert_or_ignore(pool)
    .await
    .expect("proxy ct");
    contenttypes::ensure_seeded(pool).await.expect("seed");
    contenttypes::clear_cache();
    let post_ct = *ContentType::for_model::<Post>(pool)
        .await
        .unwrap()
        .expect("post ct")
        .id
        .get()
        .unwrap();
    let proxy_ct = *ContentType::for_model::<ActivePost>(pool)
        .await
        .unwrap()
        .expect("proxy ct")
        .id
        .get()
        .unwrap();
    assert_ne!(post_ct, proxy_ct);
    for id in 1..=4 {
        Post { id }.insert(pool).await.expect("post");
    }
    // Post 1: live comment. Post 2: live comment. Post 3: a comment under the
    // proxy's type. Post 4: only a soft-deleted comment.
    for (id, ct, pk, gone) in [
        (1, post_ct, 1, false),
        (2, post_ct, 2, false),
        (3, proxy_ct, 3, false),
        (4, post_ct, 4, true),
    ] {
        Comment {
            id,
            ct_id: ct,
            object_pk: pk,
            deleted_at: gone.then(Utc::now),
        }
        .insert(pool)
        .await
        .expect("comment");
    }
    let ids = |rows: Vec<Post>| {
        let mut v: Vec<i64> = rows.into_iter().map(|p| p.id).collect();
        v.sort_unstable();
        v
    };
    let has = Post::objects().where_has("comments").fetch(pool).await;
    assert_eq!(ids(has.expect("where_has")), [1, 2]);
    let none = Post::objects()
        .where_doesnt_have("comments")
        .fetch(pool)
        .await;
    assert_eq!(ids(none.expect("where_doesnt_have")), [3, 4]);
    let counted = Post::objects()
        .where_has_count("comments", Op::Gte, 1)
        .fetch(pool)
        .await;
    assert_eq!(ids(counted.expect("where_has_count")), [1, 2]);
    let rows = Post::objects()
        .annotate_count("comments")
        .fetch(pool)
        .await
        .expect("annotate_count");
    let by_id: HashMap<i64, i64> = rows
        .iter()
        .map(|r| (int(r, "id"), int(r, "comments_count")))
        .collect();
    assert_eq!(by_id, HashMap::from([(1, 1), (2, 1), (3, 0), (4, 0)]));
}

// ---- DISTINCT ON keeps its row lock ----

async fn distinct_on_keeps_the_row_lock(pool: &Pool) {
    for (id, queue) in [(1, "a"), (2, "a"), (3, "b")] {
        Job {
            id,
            queue: queue.into(),
            state: "new".into(),
        }
        .insert(pool)
        .await
        .expect("job");
    }
    let claim = || {
        Job::objects()
            .distinct_on(&["queue"])
            .order_by(&[("queue", false), ("id", false)])
            .select_for_update()
            .silent_on_sqlite()
    };
    let mut tx = rustango::sql::write_transaction(pool).await.expect("tx");
    let res = claim().fetch_on(&mut tx).await;
    match kind(pool) {
        // Postgres refuses the combination itself.
        DialectKind::Postgres => assert!(res.is_err(), "{res:?}"),
        DialectKind::Mysql => {
            assert_eq!(res.expect("fetch").len(), 2);
            let sql = pool
                .dialect()
                .compile_select(&claim().compile().unwrap())
                .unwrap()
                .sql;
            assert!(sql.contains("FOR UPDATE"), "{sql}");
            // Another connection cannot take a locked row.
            let other = Job::objects()
                .filter("id", 1_i64)
                .select_for_update()
                .nowait()
                .fetch(pool)
                .await;
            assert!(other.is_err(), "the row is not locked: {other:?}");
        }
        _ => assert_eq!(res.expect("fetch").len(), 2),
    }
    tx.rollback().await.expect("rollback");
}

// ---- routed(): a locking read goes to the write pool ----

struct JobRouter;

impl DatabaseRouter for JobRouter {
    fn db_for_read(&self, model: &rustango::core::ModelSchema) -> Option<String> {
        (model.table == "q12_job").then(|| "q12_replica".to_owned())
    }
    fn db_for_write(&self, model: &rustango::core::ModelSchema) -> Option<String> {
        (model.table == "q12_job").then(|| "q12_primary".to_owned())
    }
}

/// A second pool on the same database; SQLite gets a database of its own.
async fn second_pool(pool: &Pool) -> Pool {
    if kind(pool) == DialectKind::Sqlite {
        let replica = Pool::connect("sqlite::memory:").await.expect("sqlite");
        rustango::testkit::matrix::fresh_table::<Job>(&replica).await;
        return replica;
    }
    one_conn(pool).await
}

async fn one_conn(pool: &Pool) -> Pool {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => Pool::Postgres(
            rustango::sql::PgPoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => Pool::Mysql(
            rustango::sql::MySqlPoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => Pool::Sqlite(
            rustango::sql::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        _ => unreachable!("unhandled variant"),
    }
}

async fn routed_locking_read_uses_the_write_pool(pool: &Pool) {
    let primary = one_conn(pool).await;
    databases::register("q12_primary", primary.clone());
    databases::register("q12_replica", second_pool(pool).await);
    databases::clear_routers();
    databases::register_router(JobRouter);
    let res: Result<(), ExecError> = rustango::atomic!(&primary, |tx| {
        Job {
            id: 1,
            queue: "a".into(),
            state: "new".into(),
        }
        .insert_tx(&mut *tx.lock().await?)
        .await?;
        let new = || Job::objects().filter("state", "new").silent_on_sqlite();
        for locking in [new().select_for_update(), new().for_share()] {
            let locked = locking.routed().first().await?;
            assert!(
                locked.is_some(),
                "the locking read left the block for the replica"
            );
        }
        Ok(())
    })
    .await;
    databases::clear_routers();
    res.expect("atomic block");
}

// ---- bulk_update checks the field rules ----

async fn bulk_update_checks_field_rules(pool: &Pool) {
    let mut r = Rec {
        id: Auto::Unset,
        name: "ok".into(),
        status: "a".into(),
        email: "x@y.co".into(),
    };
    r.insert(pool).await.expect("insert");
    let stored = || async { Rec::objects().fetch(pool).await.expect("fetch").remove(0) };

    r.name = "x".repeat(50);
    let err = Rec::bulk_update(&[r.clone()], &["name"], pool).await;
    assert!(
        matches!(
            err,
            Err(ExecError::Query(QueryError::MaxLengthExceeded { .. }))
        ),
        "{err:?}"
    );
    r.name = "ok".into();
    r.status = "zz".into();
    let err = Rec::bulk_update(&[r.clone()], &["status"], pool).await;
    assert!(
        matches!(err, Err(ExecError::Query(QueryError::InvalidChoice { .. }))),
        "{err:?}"
    );
    r.status = "a".into();
    r.email = "bad".into();
    let err = Rec::bulk_update(&[r.clone()], &["email"], pool).await;
    assert!(
        matches!(
            err,
            Err(ExecError::Query(QueryError::ValidatorFailed { .. }))
        ),
        "{err:?}"
    );
    let s = stored().await;
    assert_eq!(
        (s.name.as_str(), s.status.as_str(), s.email.as_str()),
        ("ok", "a", "x@y.co"),
        "nothing was written"
    );

    r.email = "new@y.co".into();
    Rec::bulk_update(&[r], &["email"], pool)
        .await
        .expect("valid");
    assert_eq!(stored().await.email, "new@y.co");
}

fn dec(s: &str) -> rust_decimal::Decimal {
    s.parse().unwrap()
}

/// Two authors, a two-level `Cat` tree, and three entries.
async fn entries(pool: &Pool) {
    for (id, name) in [(1, "ann"), (2, "bob")] {
        author(id, name, "x").insert(pool).await.unwrap();
    }
    for (id, parent) in [(1, None), (2, Some(1))] {
        Cat {
            id,
            parent_id: parent,
        }
        .insert(pool)
        .await
        .unwrap();
    }
    for (id, a, cat, views, amount) in [
        (1, 1, Some(2), 10, "12.50"),
        (2, 1, Some(1), 30, "0.25"),
        (3, 2, None, 20, "100.00"),
    ] {
        Entry {
            id,
            author: ForeignKey::new(a),
            cat: cat.map(ForeignKey::new),
            views,
            amount: dec(amount),
        }
        .insert(pool)
        .await
        .unwrap();
    }
}

fn ids(rows: &[Entry]) -> Vec<i64> {
    let mut v: Vec<i64> = rows.iter().map(|e| e.id).collect();
    v.sort_unstable();
    v
}

/// A lookup after an FK column at the end of a span is a lookup, not a hop.
async fn span_lookup_after_an_fk_column(pool: &Pool) {
    entries(pool).await;
    let q = |key: &str, v: SqlValue| Entry::objects().filter(key, v).fetch(pool);
    let got = q("cat__parent_id__isnull", SqlValue::Bool(false)).await;
    assert_eq!(ids(&got.expect("isnull")), [1]);
    let got = q("cat__parent_id__gt", SqlValue::I64(0)).await;
    assert_eq!(ids(&got.expect("gt")), [1]);
    // The exact form and a typo keep their meaning.
    assert_eq!(
        ids(&q("cat__parent_id", SqlValue::I64(1)).await.unwrap()),
        [1]
    );
    let err = q("cat__parent_id__bogus", SqlValue::I64(1))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("bogus"), "{err}");
}

/// `distinct_on`, `group_by` and `partition_by` take field names, as
/// `order_by` does, and still take the column names they took before.
async fn builders_take_field_names(pool: &Pool) {
    use rustango::core::aggregates::count_all;
    use rustango::core::window::row_number;
    entries(pool).await;
    for key in ["author", "author_id"] {
        let top = Entry::objects()
            .order_by(&[("author", false), ("views", true)])
            .distinct_on(&[key])
            .fetch(pool)
            .await
            .unwrap_or_else(|e| panic!("distinct_on({key}): {e}"));
        assert_eq!(ids(&top), [2, 3], "distinct_on({key})");
        let q = Entry::objects()
            .aggregate()
            .group_by(key)
            .annotate("n", count_all().into())
            .order_by(&[(key, false)])
            .compile()
            .unwrap_or_else(|e| panic!("group_by({key}): {e}"));
        let rows = rustango::sql::fetch_aggregate_dict(&q, pool).await.unwrap();
        let n: Vec<_> = rows.iter().map(|r| r["n"].clone()).collect();
        assert_eq!(n, [SqlValue::I64(2), SqlValue::I64(1)], "group_by({key})");
    }
    for key in ["author", "author_id"] {
        let q = Entry::objects()
            .aggregate()
            .annotate(
                "rn",
                row_number()
                    .partition_by(key)
                    .order_by(&[("views", true)])
                    .into(),
            )
            .order_by(&[("author", false), ("views", true)])
            .compile()
            .unwrap_or_else(|e| panic!("partition_by({key}): {e}"));
        let rows = rustango::sql::fetch_aggregate_dict(&q, pool).await.unwrap();
        let rn: Vec<_> = rows.iter().map(|r| r["rn"].clone()).collect();
        assert_eq!(
            rn,
            [SqlValue::I64(1), SqlValue::I64(2), SqlValue::I64(1)],
            "partition_by({key})"
        );
    }
}

/// `aggregate().order_by` names are checked at compile, as `group_by`'s are:
/// SQLite would read an unknown quoted name as a string and sort by it.
async fn aggregate_order_by_is_checked(pool: &Pool) {
    use rustango::core::aggregates::count_all;
    let base = || {
        Entry::objects()
            .aggregate()
            .group_by("author")
            .annotate("n", count_all().into())
    };
    let err = base()
        .order_by(&[("nope_typo", false)])
        .compile()
        .unwrap_err();
    assert!(
        matches!(&err, QueryError::UnknownField { field, .. } if field == "nope_typo"),
        "{err:?}"
    );
    entries(pool).await;
    let q = base().order_by(&[("n", true)]).compile().unwrap();
    let rows = rustango::sql::fetch_aggregate_dict(&q, pool).await.unwrap();
    assert_eq!(rows[0]["n"], SqlValue::I64(2));
}

/// A decimal reads back with the scale it was written with, at most: MySQL
/// pads its `DECIMAL(65, 28)` column, and SQLite's SUM is REAL.
async fn decimals_read_back_alike(pool: &Pool) {
    use rustango::core::aggregates::sum;
    entries(pool).await;
    let e = Entry::objects()
        .filter("id", 1_i64)
        .fetch(pool)
        .await
        .unwrap();
    let a = e[0].amount;
    assert_eq!(a, dec("12.50"));
    assert!(a.scale() <= 2, "{a} has scale {}", a.scale());
    let vals = Entry::objects()
        .filter("id", 1_i64)
        .values_dict(&["amount"])
        .fetch(pool)
        .await
        .unwrap();
    match &vals[0]["amount"] {
        SqlValue::Decimal(d) => assert!(*d == dec("12.5") && d.scale() <= 2, "{d}"),
        other => panic!("not a Decimal: {other:?}"),
    }
    let q = Entry::objects()
        .aggregate()
        .annotate("s", sum("amount").into())
        .compile()
        .unwrap();
    let rows = rustango::sql::fetch_aggregate_dict(&q, pool).await.unwrap();
    match &rows[0]["s"] {
        SqlValue::Decimal(d) => assert!(*d == dec("112.75") && d.scale() <= 2, "{d}"),
        other => panic!("SUM over a Decimal is not a Decimal: {other:?}"),
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        span_lookups_take_regex_and_json_contains,
        set_expressions_read_old_values,
        nested_set_expressions_read_old_values,
        upsert_on_a_uuid_v7_pk_writes_the_row,
        upsert_reads_back_the_pk_of_a_unique_together_hit,
        audited_save_with_a_plain_pk_and_an_auto_now_field,
        relation_subqueries_apply_the_childs_global_scopes,
        generic_relations_apply_scopes_and_the_models_own_content_type,
        distinct_on_keeps_the_row_lock,
        routed_locking_read_uses_the_write_pool,
        bulk_update_checks_field_rules,
        span_lookup_after_an_fk_column,
        builders_take_field_names,
        aggregate_order_by_is_checked,
        decimals_read_back_alike,
    ],
}
