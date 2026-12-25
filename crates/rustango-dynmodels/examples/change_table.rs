//! Change a table that has rows, and read what was changed.
//! `cargo run --example change_table --features sqlite,tables`

mod common;

use rustango_dynmodels::{
    DataLoss, DynColumn, DynIdent, DynModelError, DynModelSpec, DynType, ReflectOptions,
    TableEditor, TableRules,
};
use serde_json::json;

#[tokio::main]
pub async fn main() -> Result<(), common::BoxError> {
    let (pool, _folder) = common::new_database().await?;
    let tables = TableEditor::new(&TableRules::new("ud_")?, &pool)?.by("anna");
    let people = DynIdent::new("ud_people")?;
    let name = DynIdent::column("name")?;
    let columns = vec![
        DynColumn::id(DynIdent::column("id")?),
        DynColumn::new(name.clone(), DynType::String).max_length(100),
        DynColumn::new(DynIdent::column("fax")?, DynType::String)
            .max_length(30)
            .nullable(),
    ];
    tables
        .create(&DynModelSpec::new(people.clone(), columns), "People")
        .await?;
    let model = tables.model("ud_people", ReflectOptions::default()).await?;
    let row = json!({"name": "Ada", "fax": "0123"});
    model.insert(row.as_object().unwrap(), &pool).await?;

    // The rows that are there need a value too: give a default, or allow NULL.
    let level = DynColumn::new(DynIdent::column("level")?, DynType::I64).default(1_i64);
    tables.add_column(&people, level).await?;
    let full_name = DynIdent::column("full_name")?;
    tables.rename_column(&people, &name, &full_name).await?;

    // Data would be gone, so you must say that you want it.
    let fax = DynIdent::column("fax")?;
    match tables.drop_column(&people, &fax, DataLoss::Refuse).await {
        Err(e @ DynModelError::WouldLoseData { .. }) => println!("not yet: {e}"),
        other => panic!("{other:?}"),
    }
    tables.drop_column(&people, &fax, DataLoss::Allow).await?;

    // The table is new, so take a new model of it.
    let model = tables.model("ud_people", ReflectOptions::default()).await?;
    let rows = model.objects().fetch(&pool).await?;
    println!("{:?}", rows[0]);

    let history = tables.history("ud_people", 10).await?;
    for change in &history {
        println!("{} changed it at {}", change.who, change.at);
    }
    assert_eq!(history.len(), 4, "the create and three changes");
    Ok(())
}
