//! Two models declaring one index name with different definitions: both
//! engines' make refuse it, naming both models, instead of keeping one.

use rustango::migrate::{make_migrations, MigrateError};
use rustango::Model;

#[derive(Model)]
#[rustango(table = "nc_order")]
#[rustango(index("customer_ref", name = "nc_order_customer_ref_idx"))]
#[allow(dead_code)]
pub struct Order {
    #[rustango(primary_key)]
    pub id: i64,
    pub customer_ref: i64,
}

#[derive(Model)]
#[rustango(table = "nc_order_customer")]
#[rustango(index("customer_ref_id", name = "nc_order_customer_ref_idx"))]
#[allow(dead_code)]
pub struct OrderCustomer {
    #[rustango(primary_key)]
    pub id: i64,
    pub customer_ref_id: i64,
}

fn assert_clash(e: &MigrateError) {
    match e {
        MigrateError::NameClash { kind, name, .. } => {
            assert_eq!(
                (*kind, name.as_str()),
                ("index", "nc_order_customer_ref_idx")
            );
        }
        other => panic!("expected NameClash, got {other:?}"),
    }
    let msg = e.to_string();
    assert!(
        msg.contains("Order (nc_order)") && msg.contains("OrderCustomer (nc_order_customer)"),
        "{msg}"
    );
}

#[test]
fn makemigrations_refuses_an_index_name_two_models_declare_differently() {
    let dir = tempfile::tempdir().unwrap();
    assert_clash(&make_migrations(dir.path(), None).expect_err("refused"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "no file");
}

#[cfg(all(feature = "manage", feature = "sqlite"))]
#[tokio::test]
async fn dbmigrate_make_refuses_it_too() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    let pool = rustango::sql::Pool::connect_lazy("sqlite::memory:").unwrap();
    let e = rustango::manage::migrate::run(&pool, &dir, ["dbmigrate".into(), "make".into()])
        .await
        .expect_err("refused");
    assert_clash(&e);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no file");
}
