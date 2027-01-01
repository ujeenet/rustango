//! Relation edges on every backend: a `ForeignKey<T>` to a renamed PK column,
//! the FK key `select_related` stores, join labels past 63 bytes, ad-hoc join
//! aliases, PG prefetch past the bind cap, concurrent M2M `set`, and
//! correlated subqueries whose joins share a name with the outer table.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::subquery::{exists, in_subquery, not_exists, outer_ref};
use rustango::core::{joins::aliased, Expr, Join, Model as _, Op, Relation, SqlValue, WhereExpr};
use rustango::query::QuerySet;
use rustango::sql::{Auto, CounterPool as _, FetcherPool as _, ForeignKey, Pool, UpdaterPool as _};
use rustango::testkit::matrix;
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_acct", app = "edg")]
pub struct Acct {
    #[rustango(primary_key, column = "acct_no")]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_txn", app = "edg")]
pub struct Txn {
    #[rustango(primary_key)]
    pub id: i64,
    pub acct: ForeignKey<Acct>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_country", app = "edg")]
pub struct Country {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(unique)]
    pub num: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_city", app = "edg")]
pub struct City {
    #[rustango(primary_key)]
    pub id: i64,
    pub country: ForeignKey<Country, i64, rustango::col!(Country::num)>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_lp", app = "edg")]
pub struct LongParent {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub an_extremely_long_column_name_for_labels: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_lc", app = "edg")]
pub struct LongChild {
    #[rustango(primary_key)]
    pub id: i64,
    pub a_rather_long_foreign_key_field_name_here: ForeignKey<LongParent>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_bucket", app = "edg")]
pub struct Bucket {
    #[rustango(primary_key)]
    pub id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_drop", app = "edg")]
pub struct Drip {
    #[rustango(primary_key)]
    pub id: i64,
    pub bucket: ForeignKey<Bucket>,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "edg_album",
    app = "edg",
    m2m(
        name = "tags",
        to = "edg_tag",
        through = "edg_album_tag",
        src = "album_id",
        dst = "tag_id"
    )
)]
pub struct Album {
    #[rustango(primary_key)]
    pub id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_album_tag", app = "edg")]
pub struct AlbumTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub album_id: i64,
    pub tag_id: i64,
}

/// Two sources whose M2M share one junction and source column.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "edg_sha",
    app = "edg",
    m2m(
        name = "tags",
        to = "edg_tag",
        through = "edg_share_tag",
        src = "owner_id",
        dst = "tag_id"
    )
)]
pub struct ShareA {
    #[rustango(primary_key)]
    pub id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "edg_shb",
    app = "edg",
    m2m(
        name = "tags",
        to = "edg_tag",
        through = "edg_share_tag",
        src = "owner_id",
        dst = "tag_id"
    )
)]
pub struct ShareB {
    #[rustango(primary_key)]
    pub id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_share_tag", app = "edg")]
pub struct ShareTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub owner_id: i64,
    pub tag_id: i64,
}

/// Its table is named like the FK of [`Work`], so is that FK's join.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "author",
    app = "edg",
    reverse_has(name = "works", child = "Work", child_fk_column = "author")
)]
pub struct Writer {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub name: String,
}

/// Its FK is named like its own table.
#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_node", app = "edg")]
pub struct Node {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub name: String,
    pub edg_node: Option<ForeignKey<Node>>,
}

/// The same name in another case, and an FK to another table.
#[derive(Model, Debug, Clone)]
#[rustango(table = "Edg_Leaf", app = "edg")]
pub struct Leaf {
    #[rustango(primary_key)]
    pub id: i64,
    pub edg_leaf: ForeignKey<Node>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_work", app = "edg")]
pub struct Work {
    #[rustango(primary_key)]
    pub id: i64,
    pub author: ForeignKey<Writer>,
    #[rustango(max_length = 20)]
    pub title: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "edg_remark", app = "edg")]
pub struct Remark {
    #[rustango(primary_key)]
    pub id: i64,
    pub work: ForeignKey<Work>,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    for t in [
        Leaf::SCHEMA,
        Node::SCHEMA,
        Remark::SCHEMA,
        Work::SCHEMA,
        Txn::SCHEMA,
        City::SCHEMA,
        LongChild::SCHEMA,
        Drip::SCHEMA,
        AlbumTag::SCHEMA,
        ShareTag::SCHEMA,
    ] {
        drop_table(pool, t.table).await;
    }
    fresh_table::<Country>(pool).await;
    fresh_table::<City>(pool).await;
    fresh_table::<LongParent>(pool).await;
    fresh_table::<LongChild>(pool).await;
    fresh_table::<Bucket>(pool).await;
    fresh_table::<Drip>(pool).await;
    fresh_table::<Album>(pool).await;
    fresh_table::<AlbumTag>(pool).await;
    fresh_table::<ShareA>(pool).await;
    fresh_table::<ShareB>(pool).await;
    fresh_table::<ShareTag>(pool).await;
    fresh_table::<Writer>(pool).await;
    fresh_table::<Work>(pool).await;
    fresh_table::<Remark>(pool).await;
    fresh_table::<Node>(pool).await;
    fresh_table::<Leaf>(pool).await;
}

/// No `on`: the FK references the target's PK column, not `id`.
async fn fk_targets_a_renamed_pk_column(pool: &Pool) {
    matrix::drop_table(pool, Txn::SCHEMA.table).await;
    matrix::fresh_table::<Acct>(pool).await;
    let created = rustango::testkit::create_tables(pool, &[Txn::SCHEMA]).await;
    let field = Txn::SCHEMA.field("acct").expect("acct");
    assert!(
        matches!(field.relation, Some(Relation::Fk { on: "acct_no", .. })),
        "{:?} (create: {created:?})",
        field.relation
    );
    created.expect("REFERENCES the renamed PK column");
    Acct {
        id: 7,
        name: "seven".into(),
    }
    .insert(pool)
    .await
    .expect("acct");
    Txn {
        id: 1,
        acct: ForeignKey::new(7),
    }
    .insert(pool)
    .await
    .expect("txn");
    let rows: Vec<Txn> = Txn::objects()
        .select_related("acct")
        .fetch(pool)
        .await
        .expect("select_related joins on the renamed column");
    assert_eq!(rows[0].acct.value().map(|a| a.name.as_str()), Some("seven"));
}

async fn seed_city(pool: &Pool) {
    Country { id: 1, num: 100 }
        .insert(pool)
        .await
        .expect("country");
    City {
        id: 1,
        country: ForeignKey::new(100),
    }
    .insert(pool)
    .await
    .expect("city");
}

/// With `on = "num"` the loaded FK keeps `num`, not the parent's PK.
async fn select_related_keeps_the_fk_key(pool: &Pool) {
    seed_city(pool).await;
    let rows: Vec<City> = City::objects()
        .select_related("country")
        .fetch(pool)
        .await
        .expect("fetch");
    let fk = &rows[0].country;
    assert_eq!(fk.value().map(|c| c.id), Some(1));
    assert_eq!(*fk.key(), 100, "the FK still holds the referenced key");
}

/// The reverse helper matches children on the `on` column, not the parent's PK.
async fn reverse_set_reads_the_fk_target_column(pool: &Pool) {
    seed_city(pool).await;
    let country = Country::objects()
        .fetch(pool)
        .await
        .expect("country")
        .remove(0);
    let cities = country.city_set(pool).await.expect("city_set");
    assert_eq!(cities.iter().map(|c| c.id).collect::<Vec<_>>(), [1]);
}

/// An ad-hoc join named like an FK field is not stitched as `select_related`.
async fn ad_hoc_join_named_like_an_fk(pool: &Pool) {
    seed_city(pool).await;
    let rows: Vec<City> = City::objects()
        .join(
            Join::inner(
                Country::SCHEMA,
                "country",
                WhereExpr::ExprCompare {
                    lhs: aliased("country", "num"),
                    op: Op::Eq,
                    rhs: aliased("edg_city", "country"),
                },
            )
            .with_project(vec!["num"]),
        )
        .fetch(pool)
        .await
        .expect("an ad-hoc join is not decoded as a relation");
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].country.is_loaded());
}

async fn seed_long(pool: &Pool) {
    LongParent {
        id: 1,
        an_extremely_long_column_name_for_labels: "deep".into(),
    }
    .insert(pool)
    .await
    .expect("parent");
    LongChild {
        id: 1,
        a_rather_long_foreign_key_field_name_here: ForeignKey::new(1),
    }
    .insert(pool)
    .await
    .expect("child");
}

/// `alias__column` past 63 bytes: PG truncates the label unless it is hashed.
async fn long_join_labels_decode(pool: &Pool) {
    seed_long(pool).await;
    let rows: Vec<LongChild> = LongChild::objects()
        .select_related("a_rather_long_foreign_key_field_name_here")
        .fetch(pool)
        .await
        .expect("a long label decodes");
    let parent = rows[0].a_rather_long_foreign_key_field_name_here.value();
    assert_eq!(
        parent.map(|p| p.an_extremely_long_column_name_for_labels.as_str()),
        Some("deep")
    );
}

/// Dict and JSON rows report a long joined column under its full key.
async fn long_join_labels_keep_their_key(pool: &Pool) {
    seed_long(pool).await;
    let alias = "a_rather_long_foreign_key_field_name_here";
    let key = "a_rather_long_foreign_key_field_name_here__an_extremely_long_column_name_for_labels";
    let joined = || {
        LongChild::objects().join(
            Join::inner(
                LongParent::SCHEMA,
                alias,
                WhereExpr::ExprCompare {
                    lhs: aliased(alias, "id"),
                    op: Op::Eq,
                    rhs: aliased("edg_lc", alias),
                },
            )
            .with_project(vec!["an_extremely_long_column_name_for_labels"]),
        )
    };
    let select = joined().compile().expect("compile");
    let fields: Vec<_> = LongChild::SCHEMA.scalar_fields().collect();
    let json = rustango::sql::select_rows_as_json(&select, &fields, pool)
        .await
        .expect("json rows");
    assert_eq!(json[0][key], "deep", "json: {json:?}");
    let dicts = joined()
        .values_dict(&["id"])
        .fetch(pool)
        .await
        .expect("dicts");
    assert_eq!(
        dicts[0].get(key),
        Some(&SqlValue::String("deep".into())),
        "dicts: {dicts:?}"
    );
}

/// Two `set`s racing on one source: the result is one of them, never both.
async fn concurrent_m2m_sets_keep_one(pool: &Pool) {
    Album { id: 1 }.insert(pool).await.expect("album");
    race_sets(pool, || Album { id: 1 }.tags_m2m()).await;
}

/// Two sources sharing a junction end: each one's sets still serialize.
async fn concurrent_sets_on_a_shared_junction(pool: &Pool) {
    ShareA { id: 1 }.insert(pool).await.expect("a");
    ShareB { id: 2 }.insert(pool).await.expect("b");
    race_sets(pool, || ShareA { id: 1 }.tags_m2m()).await;
    race_sets(pool, || ShareB { id: 2 }.tags_m2m()).await;
}

async fn race_sets(pool: &Pool, manager: impl Fn() -> rustango::sql::M2MManager) {
    for round in 0..40 {
        manager().set(&[9_i64], pool).await.expect("reset");
        let barrier = tokio::sync::Barrier::new(2);
        let run = |ids: &'static [i64]| {
            let (barrier, m) = (&barrier, manager());
            async move {
                barrier.wait().await;
                m.set(ids, pool).await
            }
        };
        let (a, b) = tokio::join!(run(&[1, 2]), run(&[3, 4]));
        a.unwrap_or_else(|e| panic!("round {round}: first set: {e}"));
        b.unwrap_or_else(|e| panic!("round {round}: second set: {e}"));
        let mut got = manager().all::<i64>(pool).await.expect("all");
        got.sort_unstable();
        assert!(got == [1, 2] || got == [3, 4], "round {round}: {got:?}");
    }
}

/// Ann wrote `sea` (with a remark) and `sun`, Bob `sea`, Cid nothing.
async fn seed_writers(pool: &Pool) {
    for (id, name) in [(1, "Ann"), (2, "Bob"), (3, "Cid")] {
        let name = name.into();
        Writer { id, name }.insert(pool).await.expect("writer");
    }
    for (id, author, title) in [(1, 1, "sea"), (2, 1, "sun"), (3, 2, "sea")] {
        let work = Work {
            id,
            author: ForeignKey::new(author),
            title: title.into(),
        };
        work.insert(pool).await.expect("work");
    }
    let work = ForeignKey::new(1);
    Remark { id: 1, work }.insert(pool).await.expect("remark");
}

async fn names(qs: QuerySet<Writer>, pool: &Pool) -> Vec<String> {
    let rows = qs.order_by(&[("id", false)]).fetch(pool).await;
    let rows = rows.expect("writers");
    rows.into_iter().map(|w| w.name).collect()
}

/// `<column> = <the outer row's outer column>`.
fn correlated(column: &'static str, outer: &'static str) -> WhereExpr {
    WhereExpr::ExprCompare {
        lhs: Expr::Column(column),
        op: Op::Eq,
        rhs: outer_ref(outer),
    }
}

/// Works of the writer in the row outside.
fn own_works() -> QuerySet<Work> {
    Work::objects().where_raw(correlated("author", "id"))
}

/// A join in the subquery named like the outer table does not hide the
/// outer row.
async fn a_subquery_join_named_like_the_outer_table(pool: &Pool) {
    seed_writers(pool).await;
    let by_ann = || Work::objects().filter("author__name", "Ann");
    let writers = Writer::objects;

    let has = writers().where_has_filter("works", by_ann().compile().unwrap());
    assert_eq!(names(has, pool).await, ["Ann"], "relation filter");
    let has_not = writers().where_doesnt_have_filter("works", by_ann().compile().unwrap());
    assert_eq!(names(has_not, pool).await, ["Bob", "Cid"], "its opposite");

    let related = own_works().select_related("author").compile().unwrap();
    let related = writers().where_raw(exists(related));
    assert_eq!(names(related, pool).await, ["Ann", "Bob"], "select_related");

    let first = own_works().order_by(&[("author__name", true), ("title", true)]);
    let first = first.limit(1).values_list(&["title"]).compile().unwrap();
    let first = WhereExpr::ExprCompare {
        lhs: Expr::Subquery(Box::new(first)),
        op: Op::Eq,
        rhs: Expr::Literal("sun".into()),
    };
    assert_eq!(
        names(writers().where_raw(first), pool).await,
        ["Ann"],
        "order_by"
    );

    let same_writer = Join::inner(
        Writer::SCHEMA,
        "author",
        WhereExpr::ExprCompare {
            lhs: aliased("author", "id"),
            op: Op::Eq,
            rhs: aliased("edg_work", "author"),
        },
    );
    let named = WhereExpr::ExprCompare {
        lhs: aliased("author", "name"),
        op: Op::Eq,
        rhs: Expr::Literal("Ann".into()),
    };
    let written = own_works().join(same_writer).where_raw(named).compile();
    let written = writers().where_raw(not_exists(written.unwrap()));
    assert_eq!(names(written, pool).await, ["Bob", "Cid"], "a written join");

    let ids = own_works().filter("author__name", "Ann");
    let ids = ids.values_list(&["author"]).compile().unwrap();
    let ids = writers().where_raw(in_subquery("id", ids));
    assert_eq!(names(ids, pool).await, ["Ann"], "IN");
}

/// The same two and three queries deep, where the hidden row is not the
/// nearest one's.
async fn a_nested_subquery_join_named_like_the_outer_table(pool: &Pool) {
    seed_writers(pool).await;
    let remarks = Remark::objects()
        .filter("work__author__name", "Ann")
        .where_raw(correlated("work", "id"));
    let works = own_works()
        .filter("author__name", "Ann")
        .where_raw(exists(remarks.compile().unwrap()));
    let works = works.compile().unwrap();
    let with = Writer::objects().where_raw(exists(works.clone()));
    assert_eq!(names(with, pool).await, ["Ann"]);
    let without = Writer::objects().where_raw(not_exists(works));
    assert_eq!(names(without, pool).await, ["Bob", "Cid"]);
}

/// A write with such a filter touches only the rows it names.
async fn a_write_filtered_by_a_join_named_like_the_table(pool: &Pool) {
    seed_writers(pool).await;
    let by = |name: &str| {
        let works = Work::objects().filter("author__name", name.to_owned());
        works.compile().unwrap()
    };
    let bob = Writer::objects().where_has_filter("works", by("Bob"));
    let n = bob.update().set("name", "Rob").execute(pool).await;
    assert_eq!(n.expect("update"), 1);
    assert_eq!(names(Writer::objects(), pool).await, ["Ann", "Rob", "Cid"]);

    Remark::objects().delete_on(pool).await.expect("remarks");
    let of_ann = Work::objects().filter("author", 1_i64);
    assert_eq!(of_ann.delete_on(pool).await.expect("works"), 2);
    let idle = Writer::objects().where_doesnt_have_filter("works", by("Rob"));
    assert_eq!(idle.delete_on(pool).await.expect("delete"), 2);
    assert_eq!(names(Writer::objects(), pool).await, ["Rob"]);
}

/// The shapes that need a derived table.
async fn nested_set_operations(
    pool: &Pool,
    titled: impl Fn(&str) -> QuerySet<Work>,
    has: impl Fn(QuerySet<Work>) -> QuerySet<Writer>,
) {
    let sliced = |t: &str| titled(t).order_by(&[("id", false)]).limit(1);
    let inner = titled("tide").union(titled("sun"));
    for (shape, set) in [
        ("nested", titled("moon").union_all(inner)),
        ("limited head", sliced("moon").union(titled("sun"))),
        ("limited branch", titled("moon").union(sliced("sun"))),
        (
            "mixed",
            titled("moon")
                .union(titled("sun"))
                .intersection(titled("sun")),
        ),
    ] {
        assert_eq!(names(has(set), pool).await, ["Ann"], "{shape}");
    }
}

/// Every branch of a set operation reads only the outer row's children.
async fn a_relation_filter_over_a_set_operation(pool: &Pool) {
    seed_writers(pool).await;
    let titled = |t: &str| Work::objects().filter("title", t.to_owned());
    let has = |inner: QuerySet<Work>| {
        Writer::objects().where_has_filter("works", inner.compile().unwrap())
    };
    let has_not = |inner: QuerySet<Work>| {
        Writer::objects().where_doesnt_have_filter("works", inner.compile().unwrap())
    };
    let either = || titled("moon").union(titled("sun"));
    assert_eq!(names(has(either()), pool).await, ["Ann"], "union");
    assert_eq!(names(has_not(either()), pool).await, ["Bob", "Cid"]);
    // MariaDB cannot name the outer row inside a derived table (1054).
    if !matrix::is_mariadb(pool).await {
        nested_set_operations(pool, &titled, &has).await;
    }
    let rest = || titled("sea").difference(titled("sea").filter("author__name", "Bob"));
    assert_eq!(names(has(rest()), pool).await, ["Ann"], "difference");
    let both = || Work::objects().intersection(titled("sun"));
    assert_eq!(names(has(both()), pool).await, ["Ann"], "intersection");

    Remark::objects().delete_on(pool).await.expect("remarks");
    Work::objects()
        .filter("author", 2_i64)
        .delete_on(pool)
        .await
        .expect("works");
    assert_eq!(has_not(either()).delete_on(pool).await.expect("delete"), 2);
    assert_eq!(names(Writer::objects(), pool).await, ["Ann"]);
}

/// An FK named like its own table joins under an alias of its own.
async fn an_fk_named_like_its_own_table(pool: &Pool) {
    for (id, name, up) in [(1, "root", None), (2, "mid", Some(1)), (3, "tip", Some(2))] {
        let (name, edg_node) = (name.into(), up.map(ForeignKey::new));
        let node = Node { id, name, edg_node };
        node.insert(pool).await.expect("node");
    }
    let ids = |rows: Vec<Node>| rows.iter().map(|n| n.id).collect::<Vec<_>>();
    let all = Node::objects().order_by(&[("id", false)]);
    assert_eq!(
        ids(all.clone().fetch(pool).await.expect("plain")),
        [1, 2, 3]
    );
    let of_root = Node::objects().filter("edg_node__name", "root");
    assert_eq!(ids(of_root.clone().fetch(pool).await.expect("filter")), [2]);
    assert_eq!(of_root.count(pool).await.expect("count"), 1);
    let by_name = Node::objects().filter("edg_node__isnull", false);
    let by_name = by_name.order_by(&[("edg_node__name", false)]);
    assert_eq!(ids(by_name.fetch(pool).await.expect("order_by")), [3, 2]);
    let deep = Node::objects().filter("edg_node__edg_node__name", "root");
    assert_eq!(ids(deep.fetch(pool).await.expect("two hops")), [3]);

    let rows = all
        .clone()
        .filter("id__gte", 2_i64)
        .select_related("edg_node");
    let rows = rows.fetch(pool).await.expect("select_related");
    let up = |n: &Node| n.edg_node.as_ref()?.value().cloned();
    let parents: Vec<_> = rows.iter().map(|n| up(n).map(|p| p.name)).collect();
    assert_eq!(parents, [Some("root".to_owned()), Some("mid".to_owned())]);
    let rows = Node::objects().filter("id", 3_i64);
    let rows = rows.select_related("edg_node__edg_node").fetch(pool).await;
    let top = up(&rows.expect("chain")[0]).and_then(|p| up(&p));
    assert_eq!(top.map(|p| p.name).as_deref(), Some("root"));

    // A written alias of the table's name still means the row itself.
    let own = WhereExpr::ExprCompare {
        lhs: aliased("edg_node", "name"),
        op: Op::Eq,
        rhs: Expr::Literal("tip".into()),
    };
    let own = Node::objects().where_raw(own).select_related("edg_node");
    assert_eq!(ids(own.fetch(pool).await.expect("own row")), [3]);

    let names = all.values_list(&["id", "edg_node__name"]);
    let names = names.fetch(pool).await.expect("values_list");
    let s = |t: &str| SqlValue::String(t.to_owned());
    assert_eq!(names[1], [SqlValue::I64(2), s("root")]);

    let edg_leaf = ForeignKey::new(3);
    Leaf { id: 1, edg_leaf }.insert(pool).await.expect("leaf");
    let leaf = Leaf::objects().filter("edg_leaf__name", "tip");
    let leaf = leaf.select_related("edg_leaf").fetch(pool).await;
    let leaf = leaf.expect("another table").remove(0);
    assert_eq!(leaf.edg_leaf.value().map(|n| n.id), Some(3));
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        fk_targets_a_renamed_pk_column,
        select_related_keeps_the_fk_key,
        reverse_set_reads_the_fk_target_column,
        ad_hoc_join_named_like_an_fk,
        long_join_labels_decode,
        long_join_labels_keep_their_key,
        concurrent_m2m_sets_keep_one,
        concurrent_sets_on_a_shared_junction,
        a_subquery_join_named_like_the_outer_table,
        a_nested_subquery_join_named_like_the_outer_table,
        a_write_filtered_by_a_join_named_like_the_table,
        a_relation_filter_over_a_set_operation,
        an_fk_named_like_its_own_table,
    ],
}
