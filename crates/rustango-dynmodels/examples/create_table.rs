//! Make a table while the app runs, and add rows to it.
//! `cargo run --example create_table --features sqlite,tables`

mod common;

use rustango_dynmodels::{
    DynColumn, DynIdent, DynModelSpec, DynType, ReflectOptions, TableEditor, TableRules,
};
use serde_json::json;

#[tokio::main]
pub async fn main() -> Result<(), common::BoxError> {
    let (pool, _folder) = common::new_database().await?;

    // Every table made at runtime gets a name that starts with `ud_`.
    let rules = TableRules::new("ud_")?;
    let tables = TableEditor::new(&rules, &pool)?.by("anna");

    let customers = DynModelSpec::new(
        DynIdent::new("ud_customers")?,
        vec![
            DynColumn::id(DynIdent::column("id")?),
            DynColumn::new(DynIdent::column("name")?, DynType::String).max_length(100),
            DynColumn::new(DynIdent::column("email")?, DynType::String)
                .max_length(200)
                .unique(),
            DynColumn::new(DynIdent::column("joined")?, DynType::DateTime).default_now(),
        ],
    );
    let made = tables.create(&customers, "Customers").await?;
    println!("made {} (version {})", made.name, made.version);

    let model = tables
        .model("ud_customers", ReflectOptions::default())
        .await?;
    for (name, email) in [("Ada", "ada@example.com"), ("Grace", "grace@example.com")] {
        let row = json!({"name": name, "email": email});
        model.insert(row.as_object().unwrap(), &pool).await?;
    }
    let rows = model.objects().order_by_asc("name").fetch(&pool).await?;
    for row in &rows {
        println!(
            "{} <{}>",
            row.get("name").unwrap(),
            row.get("email").unwrap()
        );
    }
    assert_eq!(rows.len(), 2);

    // The database keeps the rule: one email, one customer.
    let twice = json!({"name": "Eve", "email": "ada@example.com"});
    let refused = model.insert(twice.as_object().unwrap(), &pool).await;
    println!("the same email again: {}", refused.unwrap_err());
    Ok(())
}
