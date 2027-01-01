//! Reads and writes over several tables, and many rows, in every place.

use rustango::core::SqlValue;
use rustango::sql::DialectKind;
use rustango::testkit::matrix::live_lock;
use serde_json::{json, Map, Value};

use super::tests::{col, f, id, model, places, refused, row, table, text, Place};
use crate::{
    aggregates, DynIndex, DynModel, DynModelError, DynOnDelete, DynRow, DynType, ReflectOptions,
};

struct Shop {
    regions: DynModel,
    customers: DynModel,
    orders: DynModel,
}

/// Orders of customers in regions: Ada has two, Bo none, Cy is deleted with
/// one, and one order has no customer.
async fn shop(p: &Place) -> Shop {
    let (e, at) = (&p.editor, p.label);
    let to = |c: &str, t: &str| {
        col(c, DynType::I64)
            .nullable()
            .references(id(t), DynOnDelete::Restrict)
    };
    for spec in [
        table("ud_regions", vec![text("name", 20)]),
        table(
            "ud_customers",
            vec![
                text("name", 20).unique(),
                col("spent", DynType::Decimal).decimal(10, 2).default(0),
                to("region_id", "ud_regions"),
                text("api_key", 20).nullable(),
                col("deleted_at", DynType::DateTime).nullable(),
            ],
        ),
        table(
            "ud_orders",
            vec![
                to("customer_id", "ud_customers"),
                to("before", "ud_orders"),
                col("total", DynType::Decimal).decimal(10, 2),
                text("name", 20).nullable(),
            ],
        ),
    ] {
        e.create(&spec, "")
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
    }
    let regions = model(e, "ud_regions").await;
    let north = insert(&regions, json!({"name": "north"}), p).await;
    let opts = ReflectOptions::default().soft_delete("deleted_at");
    let customers = e.model("ud_customers", opts).await.unwrap();
    let ada = json!({"name": "Ada", "region_id": north, "spent": "7.50"});
    let ada = insert(&customers, ada, p).await;
    insert(&customers, json!({"name": "Bo"}), p).await;
    let gone = json!({"name": "Cy", "region_id": north, "deleted_at": "2026-01-01T00:00:00Z"});
    // Written by the plain model: the other one would not read it back.
    let gone = insert(&model(e, "ud_customers").await, gone, p).await;
    let orders = model(e, "ud_orders").await;
    let first = insert(
        &orders,
        json!({"customer_id": ada, "total": "5", "name": "a"}),
        p,
    )
    .await;
    insert(
        &orders,
        json!({"customer_id": ada, "total": "2.50", "before": first}),
        p,
    )
    .await;
    insert(&orders, json!({"customer_id": gone, "total": "100"}), p).await;
    insert(&orders, json!({"total": "1"}), p).await;
    Shop {
        regions,
        customers,
        orders,
    }
}

async fn insert(m: &DynModel, values: Value, p: &Place) -> i64 {
    let saved = m.insert(&row(values), p.editor.pool()).await;
    let saved = saved.unwrap_or_else(|x| panic!("{}: {x}", p.label));
    saved.get("id").unwrap().as_i64().unwrap()
}

fn all(rows: Vec<DynRow>) -> Vec<Value> {
    rows.into_iter()
        .map(|r| Value::Object(r.into_map()))
        .collect()
}

/// Joined columns are read in their own types, filtered, sorted and grouped by.
#[tokio::test]
async fn a_query_follows_relations() {
    let _g = live_lock().lock().await;
    for p in places("a_query_follows_relations").await {
        let (pool, at) = (p.editor.pool(), p.label);
        let s = shop(&p).await;
        let left = s
            .orders
            .objects()
            .left_join("customer_id", &s.customers)
            .left_join("customer.region_id", &s.regions)
            .order_by_asc("id");
        let picked = [
            "total",
            "customer.name",
            "customer.spent",
            "customer.region.name",
        ];
        let rows = left.clone().columns(&picked).fetch(pool).await.unwrap();
        let line = |total: &str, name: Value, spent: Value, region: Value| {
            json!({"total": total, "customer.name": name, "customer.spent": spent,
                   "customer.region.name": region})
        };
        let ada = |total| line(total, json!("Ada"), json!("7.50"), json!("north"));
        // The deleted customer is not there.
        let nobody = |total| line(total, Value::Null, Value::Null, Value::Null);
        let want = [ada("5.00"), ada("2.50"), nobody("100.00"), nobody("1.00")];
        assert_eq!(all(rows), want, "{at}");
        // Without a choice, a row is as before.
        let plain = left.clone().first(pool).await.unwrap().unwrap().into_map();
        assert_eq!(plain.len(), 5, "{at}: {plain:?}");

        let inner = s.orders.objects().join("customer_id", &s.customers);
        assert_eq!(inner.clone().count(pool).await.unwrap(), 2, "{at}");
        let of = |key: &str, v: &str| left.clone().filter(key, v).count(pool);
        assert_eq!(of("customer.name", "Ada").await.unwrap(), 2, "{at}");
        assert_eq!(
            of("customer.name__icontains", "AD").await.unwrap(),
            2,
            "{at}"
        );
        assert!(
            of("customer.region.name__in", "north").await.is_err(),
            "{at}"
        );
        let two = SqlValue::List(vec!["north".into(), "south".into()]);
        let north = left.clone().filter("customer.region.name__in", two);
        assert_eq!(north.count(pool).await.unwrap(), 2, "{at}");
        // Both tables have a `name`: a plain one is the order's.
        let both = inner
            .clone()
            .filter("name", "a")
            .filter("customer.name", "Ada");
        assert_eq!(both.count(pool).await.unwrap(), 1, "{at}");
        let none = left.clone().filter("customer.name__isnull", true);
        assert_eq!(none.count(pool).await.unwrap(), 2, "{at}");
        let not_ada = left.clone().exclude("customer.name", "Ada");
        assert_eq!(not_ada.count(pool).await.unwrap(), 2, "{at}");
        assert!(left
            .clone()
            .filter("customer.name", "Ada")
            .exists(pool)
            .await
            .unwrap());

        // A table joined to itself.
        let before = s.orders.objects().join("before", &s.orders);
        let before = before.columns(&["total", "before.total"]);
        let rows = before.fetch(pool).await.unwrap();
        assert_eq!(
            all(rows),
            [json!({"total": "2.50", "before.total": "5.00"})],
            "{at}"
        );

        let sorted = left.clone().order_by_desc("customer.name").limit(1);
        assert_eq!(
            sorted.columns(&["id"]).fetch(pool).await.unwrap().len(),
            1,
            "{at}"
        );

        let by_name = inner
            .clone()
            .values(&["customer.name"])
            .annotate("sold", aggregates::sum("total"))
            .annotate("most", aggregates::max("customer.spent"))
            .annotate("orders", aggregates::count_all())
            .order_by(&[("sold", true), ("customer.name", false)])
            .fetch(pool)
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(by_name.len(), 1, "{at}");
        let money = |s: &str| s.parse::<rust_decimal::Decimal>().unwrap().into();
        assert_eq!(by_name[0]["customer.name"], "Ada".into(), "{at}");
        assert_eq!(by_name[0]["sold"], money("7.50"), "{at}");
        assert_eq!(by_name[0]["most"], money("7.50"), "{at}");
        assert_eq!(by_name[0]["orders"], 2_i64.into(), "{at}");
        let by_join = |key: &str| {
            let q = inner.clone().order_by_desc(key).values(&["customer.name"]);
            q.annotate("n", aggregates::count_all()).fetch(pool)
        };
        by_join("customer.name")
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        let lost = by_join("customer.spent").await.unwrap_err().to_string();
        assert!(lost.contains("`customer.spent`"), "{at}: {lost}");
        let cut = inner.clone().limit(1).values(&["customer.name"]);
        let cut = cut.annotate("n", aggregates::count_all()).fetch(pool).await;
        refused!(cut, Join, at);
    }
}

/// Only a real relation is followed, in one database, and no secret is read.
#[tokio::test]
async fn a_join_keeps_the_rules() {
    let _g = live_lock().lock().await;
    let all_places = places("a_join_keeps_the_rules").await;
    for p in &all_places {
        let (pool, at) = (p.editor.pool(), p.label);
        let s = shop(p).await;
        let orders = || s.orders.objects();
        for (query, why) in [
            (
                orders().join("total", &s.customers),
                "`total` does not point to",
            ),
            (
                orders().join("customer_id", &s.regions),
                "does not point to `ud_regions`",
            ),
            (
                orders().join("customer.region_id", &s.regions),
                "nothing is joined as `customer`",
            ),
            (
                orders().filter("customer.name", "x"),
                "nothing is joined as `customer`",
            ),
            (
                orders().order_by_asc("customer.name"),
                "nothing is joined as `customer`",
            ),
            (
                orders().columns(&["customer.name"]),
                "nothing is joined as `customer`",
            ),
            (orders().columns(&[]), "at least one"),
            (
                orders()
                    .join("customer_id", &s.customers)
                    .join("customer_id", &s.customers),
                "is joined twice",
            ),
        ] {
            let said = refused!(query.fetch(pool).await, Join, at);
            assert!(said.contains(why), "{at}: {said}");
        }
        let joined = || orders().join("customer_id", &s.customers);
        refused!(
            joined().columns(&["customer.nam"]).fetch(pool).await,
            UnknownField,
            at
        );
        refused!(
            joined().filter("customer.nam", 1).fetch(pool).await,
            Query,
            at
        );
        refused!(
            joined().columns(&["customer.api_key"]).fetch(pool).await,
            CredentialField,
            at
        );
        refused!(
            joined().filter("customer.api_key", "x").fetch(pool).await,
            CredentialField,
            at
        );
        refused!(
            joined().order_by_asc("customer.api_key").fetch(pool).await,
            CredentialField,
            at
        );
        let by_key = joined().values(&["customer.api_key"]);
        let by_key = by_key
            .annotate("n", aggregates::count_all())
            .fetch(pool)
            .await;
        refused!(by_key, CredentialField, at);
        let read = joined().with_secrets().columns(&["customer.api_key"]);
        assert_eq!(read.fetch(pool).await.unwrap().len(), 2, "{at}");
        assert!(
            joined().delete(pool).await.is_err(),
            "{at}: a delete reads one table"
        );
        let patch = row(json!({"total": "0"}));
        assert!(joined().update(&patch, pool).await.is_err(), "{at}");
        assert_eq!(orders().count(pool).await.unwrap(), 4, "{at}");
    }
    // Another place's model of a table with the same name.
    let (a, b) = (&all_places[0], &all_places[1]);
    let orders = model(&a.editor, "ud_orders").await;
    let theirs = model(&b.editor, "ud_customers").await;
    let mixed = orders.objects().join("customer_id", &theirs);
    let said = refused!(mixed.fetch(a.editor.pool()).await, Join, a.label);
    assert!(said.contains("another pool"), "{said}");
}

/// Many rows go in together or not at all, and a key finds the ones to update.
#[tokio::test]
async fn many_rows_are_written_at_once() {
    let _g = live_lock().lock().await;
    for p in places("many_rows_are_written_at_once").await {
        let (e, at) = (&p.editor, p.label);
        let pool = e.pool();
        let spec = table(
            "ud_goods",
            vec![
                text("code", 20).unique(),
                text("shop", 20),
                col("shelf", DynType::I32).nullable(),
                col("price", DynType::Decimal).decimal(10, 2),
                col("stock", DynType::I64).default(5),
            ],
        )
        .calculated(id("worth"), f("price * stock"))
        .unwrap();
        e.create(&spec, "").await.unwrap();
        let goods = model(e, "ud_goods").await;
        let good = |n: i64| row(json!({"code": format!("c{n}"), "shop": "a", "price": "1.50"}));
        let mut rows: Vec<Map<String, Value>> = (0..2500).map(good).collect();
        rows[1200].insert("stock".to_owned(), json!(7));
        assert_eq!(goods.insert_many(&rows, pool).await.unwrap(), 2500, "{at}");
        let sevens = goods
            .objects()
            .filter("stock", 7_i64)
            .filter("code", "c1200");
        assert_eq!(sevens.count(pool).await.unwrap(), 1, "{at}");
        let fives = goods.objects().filter("stock", 5_i64);
        assert_eq!(fives.count(pool).await.unwrap(), 2499, "{at}");
        assert_eq!(goods.insert_many(&[], pool).await.unwrap(), 0);

        // The second statement fails, and the first goes back too.
        let mut twice = vec![good(9001), good(3)];
        twice[1].insert("stock".to_owned(), json!(1));
        let said = refused!(goods.insert_many(&twice, pool).await, Row, at);
        assert!(said.starts_with("row 2: "), "{at}: {said}");
        let mut wrong = vec![good(9001), good(9002)];
        wrong[1].insert("price".to_owned(), json!("much"));
        let said = refused!(goods.insert_many(&wrong, pool).await, Row, at);
        assert!(said.starts_with("row 2: "), "{at}: {said}");
        assert_eq!(goods.objects().count(pool).await.unwrap(), 2500, "{at}");

        // Two that are there, one new, one of them twice: the last one wins.
        let at_price =
            |code: &str, price: &str| row(json!({"code": code, "shop": "b", "price": price}));
        let news = [
            at_price("c1200", "2"),
            at_price("c1", "3"),
            at_price("new", "4"),
            at_price("c1200", "9"),
        ];
        let done = goods.upsert_many(&news, &["code"], pool).await;
        assert_eq!(done.unwrap_or_else(|x| panic!("{at}: {x}")), 4, "{at}");
        assert_eq!(goods.objects().count(pool).await.unwrap(), 2501, "{at}");
        let of = async |code: &str| {
            let found = goods.objects().filter("code", code).first(pool).await;
            found.unwrap().unwrap().into_map()
        };
        let changed = of("c1200").await;
        assert_eq!(changed["price"], "9.00", "{at}");
        // Not named, so not touched; and what is calculated follows.
        assert_eq!(
            (&changed["stock"], &changed["worth"]),
            (&json!(7), &json!("63.00")),
            "{at}"
        );
        assert_eq!(of("new").await["stock"], 5, "{at}");

        refused!(
            goods.upsert_many(&news, &["shop"], pool).await,
            NotUnique,
            at
        );
        refused!(goods.upsert_many(&news, &[], pool).await, NotUnique, at);
        refused!(goods.upsert_many(&news, &["id"], pool).await, NotUnique, at);
        refused!(
            goods.upsert_many(&news, &["nope"], pool).await,
            UnknownField,
            at
        );

        // A key of two columns; the first one is unique too.
        let pair = DynIndex::new(id("ud_goods_pair"), vec![id("shop"), id("shelf")]).unique();
        e.add_index(&id("ud_goods"), pair).await.unwrap();
        let goods = model(e, "ud_goods").await;
        let shelf = row(json!({"code": "s", "shop": "c", "shelf": 1, "price": "1"}));
        let by = ["shelf", "shop"];
        let done = goods.upsert_many(&[shelf.clone()], &by, pool).await;
        if e.target.kind() == DialectKind::Mysql {
            let said = refused!(done, NotUnique, at);
            assert!(said.contains("`code` is unique too"), "{at}: {said}");
        } else {
            done.unwrap();
            let mut moved = shelf.clone();
            moved.insert("code".to_owned(), json!("t"));
            goods.upsert_many(&[moved], &by, pool).await.unwrap();
            assert_eq!(
                goods
                    .objects()
                    .filter("shop", "c")
                    .count(pool)
                    .await
                    .unwrap(),
                1,
                "{at}"
            );
            // An empty part of a key matches nothing.
            let mut half = shelf;
            half.insert("shelf".to_owned(), Value::Null);
            let said = refused!(goods.upsert_many(&[half], &by, pool).await, Row, at);
            assert!(said.contains("shelf"), "{at}: {said}");
        }

        let cheap = goods
            .objects()
            .filter("price__lt", "2".parse::<rust_decimal::Decimal>().unwrap());
        let patch = row(json!({"stock": 1}));
        let changed = cheap.update(&patch, pool).await.unwrap();
        assert!(changed >= 2498, "{at}: {changed}");
        assert_eq!(of("c2").await["worth"], "1.50", "{at}");
        assert_eq!(of("c1").await["stock"], 5, "{at}");
        let none = goods.objects().update(&Map::new(), pool).await.unwrap();
        assert_eq!(none, 0);
        let wrong = goods
            .objects()
            .update(&row(json!({"worth": "1"})), pool)
            .await;
        refused!(wrong, UnknownField, at);
    }
}
