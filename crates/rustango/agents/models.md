# Models

A model is a Rust struct with `#[derive(Model)]` that stands for one database table; one value is one row. It is part of the core and needs no cargo feature; other names: ORM model, entity, table struct, schema.

## When to use

- Use it for every table whose columns you know when you write the code.
- Don't use it for tables your users create, or tables you only find at run time: see [dynamic models](dynamic-models.md).
- Don't write `CREATE TABLE` or a migration file by hand: change the struct, then run `cargo run -- dbmigrate make`, see [migrations](migrations.md).

## Cargo feature

None. The database is a feature: `postgres` (default), `mysql` or `sqlite`.

## Example

```rust
use rustango::prelude::*;
use rustango::sql::Pool;

#[derive(Model, Debug, Clone)]
#[rustango(table = "notes", display = "title", default_order = "-id")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: Option<String>, // Option = the column may be NULL
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    rustango::testkit::create_tables_for::<Note>(&pool).await?; // tests only; an app migrates

    let mut note = Note { id: Auto::Unset, title: "Hi".into(), body: None };
    note.save(&pool).await?; // INSERT: the id was unset
    note.title = "Hello".into();
    note.save(&pool).await?; // UPDATE
    let id = *note.id.get().unwrap();
    assert_eq!(Note::find_or_fail(id, &pool).await?.title, "Hello");
    note.delete(&pool).await?;
    Ok(())
}
```

## Options

- Struct: `table` (default: snake-cased name), `display`, `default_order`, `unique_together = "a, b"`, `index("a, b")`, `check(name = "..", expr = "..")`, `audit(track = "..")`, `scope = "registry"` (default `tenant`).
- Field: `primary_key`, `max_length`, `unique`, `default = "'draft'"` (raw SQL), `choices = "a:A, b:B"`, `text_enum`, `min` / `max`, `auto_now_add`, `auto_now`, `soft_delete`, `column`, `fk = "table", on = "id"`.
- Relations: `ForeignKey<Author>` from `rustango::sql`; many-to-many with `m2m(..)` on the struct.

## Errors

- `err.is_not_found()`: `find_or_fail`, or `save` of a key that has no row. `err.is_unique_violation()`: the value is taken.
- `ExecError::Query(..)`: a value breaks `max_length`, `min`, `max` or `choices`; nothing is written.

## Traps

- `find`, `count` and `refresh_from_db` need `use rustango::prelude::*;`.
- A key you set yourself (`String`, `Uuid`) has no unset state: use `insert` for a new row, because `save` updates.
- Use `rust_decimal::Decimal` for money. SQLite keeps about 15 digits of it.
- The column of `author: ForeignKey<Author>` is `author`, not `author_id`.

## Full guide

[Models](https://github.com/ujeenet/rustango/blob/main/docs/models.md)
