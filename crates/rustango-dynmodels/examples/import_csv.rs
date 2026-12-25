//! Make a table from a CSV file, look at the file, import it, export it.
//! `cargo run --example import_csv --features sqlite,tables`

mod common;

use rustango_dynmodels::{
    CsvExport, CsvImport, DynColumn, DynIdent, DynModelError, DynModelSpec, ReflectOptions,
    TableEditor, TableRules,
};

const FILE: &str = "\
Product,Price,Sold on
Lamp,19.90,2026-12-01
Chair,45,2026-12-02
Table,much,2026-12-03
";

#[tokio::main]
pub async fn main() -> Result<(), common::BoxError> {
    let (pool, _folder) = common::new_database().await?;
    let tables = TableEditor::new(&TableRules::new("ud_")?, &pool)?;

    // The file tells which columns it needs. `much` is no number, so the
    // guess for the price is a text; the person says what it is.
    let mut columns = vec![DynColumn::id(DynIdent::column("id")?)];
    for column in CsvImport::new().columns(FILE.as_bytes())? {
        println!("{} looks like {:?}", column.name, column.ty);
        columns.push(match column.name.as_str() {
            "price" => DynColumn::new(column.name, rustango_dynmodels::DynType::Decimal)
                .decimal(10, 2)
                .nullable(),
            _ => column,
        });
    }
    let spec = DynModelSpec::new(DynIdent::new("ud_sold")?, columns);
    tables.create(&spec, "Sold").await?;
    let sold = tables.model("ud_sold", ReflectOptions::default()).await?;

    // Nothing is written yet.
    let preview = CsvImport::new().preview(&sold, FILE.as_bytes(), 20)?;
    for p in &preview.problems {
        println!("line {}: {}", p.line, p.why);
    }
    assert_eq!(preview.problems[0].line, 4);

    // All or nothing is the default, so one wrong price stops it.
    let all = CsvImport::new().run(&sold, FILE.as_bytes(), &pool).await;
    assert!(matches!(all, Err(DynModelError::NotImported(_))));
    assert_eq!(sold.objects().count(&pool).await?, 0);

    // Or save the good rows. The same name twice does nothing twice.
    let csv = CsvImport::new().keep_good_rows().resume_as("december");
    csv.run(&sold, FILE.as_bytes(), &pool).await?;
    let report = csv.run(&sold, FILE.as_bytes(), &pool).await?;
    println!("{} saved, {} refused", report.saved, report.refused);
    assert_eq!(sold.objects().count(&pool).await?, 2);

    let mut file = Vec::new();
    let query = sold.objects().columns(&["product", "price"]);
    CsvExport::new().write(query, &mut file, &pool).await?;
    let file = String::from_utf8(file)?;
    print!("{file}");
    assert_eq!(file, "product,price\nLamp,19.90\nChair,45.00\n");
    Ok(())
}
