//! FKs to one model naming different `on` columns make `get_pool`
//! an error instead of a silent PK lookup.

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

#[tokio::test]
async fn differing_on_columns_are_refused() {
    let pool = Pool::connect("sqlite::memory:").await.expect("sqlite pool");
    let mut fk: ForeignKey<Target, String> = ForeignKey::unloaded("a".into());
    let err = fk.get_pool(&pool).await.expect_err("ambiguous");
    match err {
        ExecError::AmbiguousForeignKeyTarget { table, columns } => {
            assert_eq!(table, "amb_target");
            assert_eq!(columns, "code, slug");
        }
        other => panic!("wrong error: {other}"),
    }
}
