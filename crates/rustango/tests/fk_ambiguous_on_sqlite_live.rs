//! FKs to one model naming different `on` columns: the key's type picks
//! the column, and a key that fits more than one is refused.

#![cfg(feature = "sqlite")]

use rustango::sql::{Auto, ExecError, ForeignKey, Pool};
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_target")]
#[allow(dead_code)]
pub struct Target {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub code: String,
    #[rustango(max_length = 20)]
    pub slug: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_by_code")]
#[allow(dead_code)]
pub struct ByCode {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20, on = "code")]
    pub target: ForeignKey<Target, String>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_by_slug")]
#[allow(dead_code)]
pub struct BySlug {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20, on = "slug")]
    pub target: ForeignKey<Target, String>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "amb_currency")]
#[allow(dead_code)]
pub struct Currency {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 3)]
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
    #[rustango(max_length = 3, on = "code")]
    pub currency: ForeignKey<Currency, String>,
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
    let mut by_pk: ForeignKey<Currency> = ForeignKey::unloaded(2);
    assert_eq!(by_pk.get_pool(&pool).await.unwrap().code, "USD");
    let mut by_code: ForeignKey<Currency, String> = ForeignKey::unloaded("2".into());
    assert_eq!(*by_code.get_pool(&pool).await.unwrap().id.get().unwrap(), 1);
}

#[tokio::test]
async fn differing_on_columns_are_refused() {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    let mut fk: ForeignKey<Target, String> = ForeignKey::unloaded("a".into());
    let err = fk.get_pool(&pool).await.expect_err("ambiguous");
    match err {
        ExecError::AmbiguousForeignKeyTarget { table, columns, .. } => {
            assert_eq!(table, "amb_target");
            assert_eq!(columns, "code, slug");
        }
        other => panic!("wrong error: {other}"),
    }
}
