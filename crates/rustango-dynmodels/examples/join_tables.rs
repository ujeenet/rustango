//! Read two tables in one query, find the best customer, write many rows.
//! `cargo run --example join_tables --features sqlite,tables`

mod common;

use rustango_dynmodels::{
    aggregates, DynColumn, DynIdent, DynModelSpec, DynOnDelete, DynType, ReflectOptions,
    TableEditor, TableRules,
};
use serde_json::{json, Map, Value};

fn row(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

#[tokio::main]
pub async fn main() -> Result<(), common::BoxError> {
    let (pool, _folder) = common::new_database().await?;
    let tables = TableEditor::new(&TableRules::new("ud_")?, &pool)?;
    let id = || DynIdent::column("id").map(DynColumn::id);

    let customers = DynIdent::new("ud_customers")?;
    let name = DynColumn::new(DynIdent::column("name")?, DynType::String).max_length(50);
    let city = DynColumn::new(DynIdent::column("city")?, DynType::String).max_length(50);
    let columns = vec![id()?, name.unique(), city];
    tables
        .create(&DynModelSpec::new(customers.clone(), columns), "Customers")
        .await?;
    let customer = DynColumn::new(DynIdent::column("customer_id")?, DynType::I64)
        .nullable()
        .references(customers, DynOnDelete::SetNull);
    let total = DynColumn::new(DynIdent::column("total")?, DynType::Decimal).decimal(10, 2);
    let columns = vec![id()?, customer, total];
    tables
        .create(
            &DynModelSpec::new(DynIdent::new("ud_orders")?, columns),
            "Orders",
        )
        .await?;

    let customers = tables
        .model("ud_customers", ReflectOptions::default())
        .await?;
    let orders = tables.model("ud_orders", ReflectOptions::default()).await?;
    // All rows in one go.
    let people = [("Ada", "London"), ("Grace", "New York")];
    let people = people.map(|(name, city)| row(json!({"name": name, "city": city})));
    customers.insert_many(&people, &pool).await?;
    let ada = customers
        .objects()
        .filter("name", "Ada")
        .first(&pool)
        .await?;
    let ada = ada.expect("she is there").into_map()["id"].clone();
    let sales = [
        json!({"customer_id": ada, "total": "20"}),
        json!({"total": "5"}),
    ];
    orders.insert_many(&sales.map(row), &pool).await?;

    // `left_join` keeps the order that has no customer.
    let rows = orders
        .objects()
        .left_join("customer_id", &customers)
        .columns(&["total", "customer.name", "customer.city"])
        .order_by_asc("id")
        .fetch(&pool)
        .await?;
    for r in &rows {
        println!("{:?} paid {:?}", r.get("customer.name"), r.get("total"));
    }
    assert_eq!(rows[0].get("customer.city"), Some(&json!("London")));
    assert_eq!(rows[1].get("customer.city"), Some(&Value::Null));

    let best = orders
        .objects()
        .join("customer_id", &customers)
        .values(&["customer.name"])
        .annotate("spent", aggregates::sum("total"))
        .order_by(&[("spent", true)])
        .limit(10)
        .fetch(&pool)
        .await?;
    assert_eq!(best[0]["customer.name"], "Ada".into());

    // Ada moved, Alan is new: one call for both.
    let news = [("Ada", "Paris"), ("Alan", "London")];
    let news = news.map(|(name, city)| row(json!({"name": name, "city": city})));
    customers.upsert_many(&news, &["name"], &pool).await?;
    assert_eq!(customers.objects().count(&pool).await?, 3);
    Ok(())
}
