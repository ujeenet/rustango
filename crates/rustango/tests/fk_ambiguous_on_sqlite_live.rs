//! FKs to one model naming different target columns: each FK's type names
//! its column, so none is ambiguous.

#![cfg(feature = "sqlite")]

use rustango::sql::{Auto, ForeignKey, Pool};
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_target")]
#[allow(dead_code)]
pub struct Target {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20, unique)]
    pub code: String,
    #[rustango(max_length = 20, unique)]
    pub slug: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_by_code")]
#[allow(dead_code)]
pub struct ByCode {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub target: ForeignKey<Target, String, rustango::col!(Target::code)>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_by_slug")]
#[allow(dead_code)]
pub struct BySlug {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub target: ForeignKey<Target, String, rustango::col!(Target::slug)>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_currency")]
#[allow(dead_code)]
pub struct Currency {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 3, unique)]
    pub code: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_order")]
#[allow(dead_code)]
pub struct Order {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub currency: ForeignKey<Currency>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_price")]
#[allow(dead_code)]
pub struct Price {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 3)]
    pub currency: ForeignKey<Currency, String, rustango::col!(Currency::code)>,
}

/// A pk-keyed FK keeps working when another FK to the same model uses `on`.
#[tokio::test]
async fn a_pk_fk_and_an_on_fk_to_one_model_both_load() {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::testkit::create_tables_for::<Currency>(&pool)
        .await
        .unwrap();
    // Each code is also another row's id spelled as text, so a wrong column misses.
    for (id, code) in [(1, "2"), (2, "USD")] {
        let mut c = Currency {
            id: Auto::Set(id),
            code: code.into(),
        };
        c.insert(&pool).await.unwrap();
    }
    let mut by_pk: ForeignKey<Currency> = ForeignKey::new(2);
    assert_eq!(by_pk.get(&pool).await.unwrap().code, "USD");
    let mut by_code: ForeignKey<Currency, String, rustango::col!(Currency::code)> =
        ForeignKey::new("2".into());
    assert_eq!(*by_code.get(&pool).await.unwrap().id.get().unwrap(), 1);
}

/// Two FKs to one model on `code` and `slug` (both text) each load their row.
#[tokio::test]
async fn differing_target_columns_both_load() {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    rustango::testkit::create_tables_for::<Target>(&pool)
        .await
        .unwrap();
    // Each code is the other row's slug, so the wrong column loads the wrong row.
    for (id, code, slug) in [(1, "a", "b"), (2, "b", "a")] {
        let mut t = Target {
            id: Auto::Set(id),
            code: code.into(),
            slug: slug.into(),
        };
        t.insert(&pool).await.unwrap();
    }
    let mut by_code: ForeignKey<Target, String, rustango::col!(Target::code)> =
        ForeignKey::new("a".into());
    let mut by_slug: ForeignKey<Target, String, rustango::col!(Target::slug)> =
        ForeignKey::new("a".into());
    assert_eq!(*by_code.get(&pool).await.unwrap().id.get().unwrap(), 1);
    assert_eq!(*by_slug.get(&pool).await.unwrap().id.get().unwrap(), 2);
}
