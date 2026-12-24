//! Let the database calculate: a total, a month and a label for each sale.
//! `cargo run --example calculate --features sqlite,tables`

mod common;

use rust_decimal::Decimal;
use rustango_dynmodels::{
    aggregates, DynColumn, DynExpr, DynIdent, DynModelError, DynModelSpec, DynType, ReflectOptions,
    TableEditor, TableRules,
};
use serde_json::json;

#[tokio::main]
pub async fn main() -> Result<(), common::BoxError> {
    let (pool, _folder) = common::new_database().await?;
    let tables = TableEditor::new(&TableRules::new("ud_")?, &pool)?.by("anna");
    let sales = DynIdent::new("ud_sales")?;
    let columns = vec![
        DynColumn::id(DynIdent::column("id")?),
        DynColumn::new(DynIdent::column("price")?, DynType::Decimal).decimal(10, 2),
        DynColumn::new(DynIdent::column("qty")?, DynType::I32),
        DynColumn::new(DynIdent::column("sold_on")?, DynType::Date),
    ];

    // What a person types in a form.
    let total = DynExpr::parse("price * qty")?;
    let month = DynExpr::parse("start_of_month(sold_on)")?;
    let spec = DynModelSpec::new(sales.clone(), columns);
    println!("`{total}` gives {}", total.result(&spec)?);
    let spec = spec
        .calculated(DynIdent::column("total")?, total)?
        .calculated(DynIdent::column("month")?, month)?;
    tables.create(&spec, "Sales").await?;

    // A wrong formula says where, so a form can point at it.
    match DynExpr::parse("price * * qty") {
        Err(e @ DynModelError::Formula { .. }) => println!("{e}"),
        other => panic!("{other:?}"),
    }

    let model = tables.model("ud_sales", ReflectOptions::default()).await?;
    for (price, qty, day) in [
        ("2.50", 4, "2026-01-05"),
        ("80", 2, "2026-01-20"),
        ("5", 1, "2026-02-01"),
    ] {
        let row = json!({"price": price, "qty": qty, "sold_on": day});
        model.insert(row.as_object().unwrap(), &pool).await?;
    }

    // Add one later: the rows that are there get it too.
    let size = DynExpr::parse("if(price * qty >= 100, 'big', 'small')")?;
    tables
        .set_formula(&sales, &DynIdent::column("size")?, size)
        .await?;

    let model = tables.model("ud_sales", ReflectOptions::default()).await?;
    let big = model.objects().filter("size", "big");
    assert_eq!(big.count(&pool).await?, 1);
    // A calculated column groups and adds up as any other.
    let months = model
        .objects()
        .values(&["month"])
        .annotate("sold", aggregates::sum("total"))
        .order_by(&[("month", false)])
        .fetch(&pool)
        .await?;
    for m in &months {
        println!("{:?}: {:?}", m.get("month"), m.get("sold"));
    }
    assert_eq!(months[0].get("sold"), Some(&Decimal::new(17_000, 2).into()));
    Ok(())
}
