//! Two things that did not compile: a typed self-FK `Option<ForeignKey<Self>>`
//! (a const cycle in `SCHEMA`), and `sum::<Decimal>` with the sqlite feature on.

#![cfg(all(feature = "sqlite", feature = "testkit"))]

use rustango::core::{Model as _, Relation};
use rustango::sql::{Auto, FetcherPool as _, ForeignKey, Pool};
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "tsf_category")]
pub struct Category {
    #[rustango(primary_key, column = "cat_pk")]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub name: String,
    #[rustango(column = "parent_id", on_delete = "set_null")]
    pub parent: Option<ForeignKey<Category>>,
    #[rustango(column = "origin_id", related_name = "copies")]
    pub origin: Option<ForeignKey<Self>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "tsf_ledger")]
pub struct Ledger {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub amount: rust_decimal::Decimal,
}

/// Both spellings point at the model's own table and its renamed key.
#[test]
fn a_typed_self_fk_names_its_own_table_and_key() {
    for name in ["parent", "origin"] {
        let f = Category::SCHEMA.field(name).expect("field");
        match f.relation {
            Some(Relation::Fk { to, on, .. }) => assert_eq!((to, on), ("tsf_category", "cat_pk")),
            other => panic!("{name}: {other:?}"),
        }
    }
}

/// A typed SUM over a Decimal column, on SQLite.
#[tokio::test]
async fn sum_of_a_decimal_column_is_a_decimal_on_sqlite() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    rustango::testkit::matrix::fresh_table::<Ledger>(&pool).await;
    rustango::testkit::matrix::fresh_table::<Category>(&pool).await;
    for amount in ["12.50", "0.25"] {
        Ledger {
            id: Auto::Unset,
            amount: amount.parse().unwrap(),
        }
        .insert(&pool)
        .await
        .unwrap();
    }
    let total = Ledger::objects()
        .sum::<rust_decimal::Decimal>("amount", &pool)
        .await
        .unwrap();
    assert_eq!(total, Some("12.75".parse().unwrap()));
    let none = Ledger::objects()
        .filter("id", 0_i64)
        .sum::<rust_decimal::Decimal>("amount", &pool)
        .await
        .unwrap();
    assert_eq!(none, None);
    let mut root = Category {
        id: Auto::Unset,
        name: "root".into(),
        parent: None,
        origin: None,
    };
    root.insert(&pool).await.unwrap();
    let mut leaf = Category {
        id: Auto::Unset,
        name: "leaf".into(),
        parent: Some(ForeignKey::unloaded(*root.id.get().unwrap())),
        origin: None,
    };
    leaf.insert(&pool).await.unwrap();
    let got = Category::objects()
        .filter("parent__name", "root")
        .fetch(&pool)
        .await
        .unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].name, "leaf");
}
