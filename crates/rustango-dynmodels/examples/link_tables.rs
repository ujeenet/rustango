//! Two linked tables, and a link table for "many to many".
//! `cargo run --example link_tables --features sqlite,tables`

mod common;

use rustango_dynmodels::{
    DataLoss, DynColumn, DynIdent, DynModelSpec, DynOnDelete, DynType, ReflectOptions, TableEditor,
    TableRules,
};
use serde_json::json;

#[tokio::main]
pub async fn main() -> Result<(), common::BoxError> {
    let (pool, _folder) = common::new_database().await?;
    let tables = TableEditor::new(&TableRules::new("ud_")?, &pool)?;
    let id = || DynIdent::column("id").map(DynColumn::id);
    let name =
        || DynIdent::column("name").map(|n| DynColumn::new(n, DynType::String).max_length(100));

    let customers = DynIdent::new("ud_customers")?;
    let spec = DynModelSpec::new(customers.clone(), vec![id()?, name()?]);
    tables.create(&spec, "Customers").await?;

    // One customer has many orders. When the customer goes, the orders go too.
    let orders = DynIdent::new("ud_orders")?;
    let customer = DynColumn::new(DynIdent::column("customer_id")?, DynType::I64)
        .references(customers.clone(), DynOnDelete::Cascade);
    let spec = DynModelSpec::new(orders.clone(), vec![id()?, customer]);
    tables.create(&spec, "Orders").await?;

    // An order has many products, and a product is in many orders.
    let products = DynIdent::new("ud_products")?;
    let spec = DynModelSpec::new(products.clone(), vec![id()?, name()?]);
    tables.create(&spec, "Products").await?;
    let lines = DynIdent::new("ud_order_products")?;
    let link = tables.create_link(&lines, &orders, &products).await?;
    for column in &link.table_spec()?.columns {
        println!("{}.{}", link.name, column.name);
    }

    let model = async |table: &str| tables.model(table, ReflectOptions::default()).await;
    let customer = json!({"name": "Ada"});
    let customer = model("ud_customers")
        .await?
        .insert(customer.as_object().unwrap(), &pool)
        .await?;
    let order = json!({"customer_id": customer.get("id")});
    let order_model = model("ud_orders").await?;
    order_model
        .insert(order.as_object().unwrap(), &pool)
        .await?;

    // An order for a customer who does not exist is refused by the database.
    let lost = json!({"customer_id": 999});
    let lost = order_model.insert(lost.as_object().unwrap(), &pool).await;
    println!("an order for nobody: {}", lost.unwrap_err());

    // So is a table that another one still points to, even when you allow the loss.
    let gone = tables.drop_table(&customers, DataLoss::Allow).await;
    println!("drop the customers: {}", gone.unwrap_err());

    let key = customer.get("id").and_then(|v| v.as_i64()).unwrap();
    model("ud_customers").await?.delete(key, &pool).await?;
    let left = order_model.objects().fetch(&pool).await?.len();
    println!("orders left without the customer: {left}");
    assert_eq!(left, 0);
    Ok(())
}
