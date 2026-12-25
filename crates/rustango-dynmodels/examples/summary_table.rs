//! Save a question as a view, keep its answer in a summary table, refresh it.
//! `cargo run --example summary_table --features sqlite,tables`

mod common;

use rustango_dynmodels::{
    DataLoss, DynColumn, DynExpr, DynIdent, DynModelError, DynModelSpec, DynQuerySpec, DynReader,
    DynTotal, DynType, ReflectOptions, TableEditor, TableRules,
};
use serde_json::json;

#[tokio::main]
pub async fn main() -> Result<(), common::BoxError> {
    let (pool, _folder) = common::new_database().await?;
    let tables = TableEditor::new(&TableRules::new("ud_")?, &pool)?.by("anna");
    let sales = DynIdent::new("ud_sales")?;
    let columns = vec![
        DynColumn::id(DynIdent::column("id")?),
        DynColumn::new(DynIdent::column("city")?, DynType::String).max_length(40),
        DynColumn::new(DynIdent::column("price")?, DynType::Decimal).decimal(10, 2),
        DynColumn::new(DynIdent::column("qty")?, DynType::I32),
    ];
    let spec = DynModelSpec::new(sales.clone(), columns);
    tables.create(&spec, "Sales").await?;
    let sell = async |city: &str, price: &str, qty: i32| -> Result<(), DynModelError> {
        let model = tables.model("ud_sales", ReflectOptions::default()).await?;
        let row = json!({"city": city, "price": price, "qty": qty});
        model.insert(row.as_object().unwrap(), &pool).await?;
        Ok(())
    };
    sell("Rome", "2.50", 4).await?;
    sell("Rome", "80", 1).await?;
    sell("Oslo", "5", 1).await?;

    // The question: what did each city buy?
    let question = DynQuerySpec::new(sales.clone())
        .show(DynIdent::column("city")?, DynExpr::parse("city")?)
        .total(
            DynIdent::column("sold")?,
            DynTotal::Sum,
            DynExpr::parse("price * qty")?,
        )
        .order_by(DynIdent::column("sold")?, true);
    for row in tables.preview(&question, &DynReader::app()).await?.rows {
        println!("{:?} bought for {:?}", row.get("city"), row.get("sold"));
    }

    // The view is always fresh, the summary table as fresh as its refresh.
    let (view, summary) = (
        DynIdent::new("ud_cities")?,
        DynIdent::new("ud_city_totals")?,
    );
    tables
        .create_view(&view, &question, "Cities", &DynReader::app())
        .await?;
    tables
        .create_summary(&summary, &question, "Totals by city", &DynReader::app())
        .await?;
    tables.refresh(&summary).await?;
    sell("Lima", "9", 1).await?;

    let count = async |name: &str| -> Result<i64, DynModelError> {
        let model = tables.model(name, ReflectOptions::default()).await?;
        model.objects().count(&pool).await
    };
    assert_eq!(count("ud_cities").await?, 3);
    assert_eq!(count("ud_city_totals").await?, 2);
    let done = tables.refresh(&summary).await?;
    println!("{:?} rows at {:?}", done.row_count, done.finished_at);
    assert_eq!(count("ud_city_totals").await?, 3);

    // Both need the price, so it stays.
    let price = DynIdent::column("price")?;
    match tables.drop_column(&sales, &price, DataLoss::Allow).await {
        Err(e @ DynModelError::StillUsed { .. }) => println!("{e}"),
        other => panic!("{other:?}"),
    }
    Ok(())
}
