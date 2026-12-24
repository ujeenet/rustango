//! The runtime tables of the shop: products and categories. Their owner
//! changes them in the admin, so every request reads their columns again.

use rust_decimal::Decimal;
use rustango::sql::{AtomicOptions, Isolation, Pool, RetryOptions};
use rustango_dynmodels::{
    Console, DynModel, DynModelError, DynRow, DynSpecs, DynTable, ReflectOptions, TableRules,
};
use serde::Serialize;
use serde_json::{Map, Value};

/// Every table made in the admin starts with it, so no other can be named.
const PREFIX: &str = "ud_";
pub const PRODUCTS: &str = "ud_products";
pub const CATEGORIES: &str = "ud_categories";

/// Columns the pages place themselves. All others are shown as extra lines.
const PLACED: [&str; 7] = [
    "id",
    "name",
    "price",
    "stock",
    "description",
    "category",
    "on_sale",
];

/// # Errors
/// A prefix the crate refuses.
pub fn rules() -> Result<TableRules, DynModelError> {
    TableRules::new(PREFIX)
}

/// The admin page "Tables", and the pages of their rows.
///
/// # Errors
/// As [`rules`].
pub fn console() -> Result<Console, DynModelError> {
    Console::with_rules(rules()?)
}

/// # Errors
/// As [`rules`].
pub fn specs() -> Result<DynSpecs, DynModelError> {
    DynSpecs::new::<DynTable>(PREFIX)
}

/// Why the shop cannot show its products.
#[derive(Debug)]
pub enum ShelfError {
    /// The owner is changing the table: it, or a column every shop needs, is away.
    Closed(String),
    Table(DynModelError),
}

impl std::fmt::Display for ShelfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed(why) => f.write_str(why),
            Self::Table(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ShelfError {}

impl From<DynModelError> for ShelfError {
    fn from(e: DynModelError) -> Self {
        Self::Table(e)
    }
}

/// One product as the pages show it.
#[derive(Debug, Clone, Serialize)]
pub struct Product {
    pub id: i64,
    pub name: String,
    pub price: Decimal,
    pub stock: i64,
    pub description: String,
    pub category: Option<i64>,
    pub on_sale: bool,
    /// The owner's own columns, such as a colour.
    pub extras: Vec<Extra>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Extra {
    pub name: String,
    pub value: String,
}

/// The table of products, as it is now.
#[derive(Clone)]
pub struct Shelf {
    model: DynModel,
}

impl Shelf {
    /// # Errors
    /// [`ShelfError::Closed`] without the table or a column every shop needs.
    pub async fn open(pool: &Pool) -> Result<Self, ShelfError> {
        let Some(model) = load(PRODUCTS, pool).await? else {
            return Err(ShelfError::Closed("there are no products".into()));
        };
        let shelf = Self { model };
        for column in ["id", "name", "price", "stock"] {
            if !shelf.has(column) {
                return Err(ShelfError::Closed(format!(
                    "`{PRODUCTS}` has no column `{column}`"
                )));
            }
        }
        Ok(shelf)
    }

    #[must_use]
    pub fn model(&self) -> &DynModel {
        &self.model
    }

    #[must_use]
    pub fn has(&self, column: &str) -> bool {
        self.model.columns().any(|c| c.name == column)
    }

    /// The product with this key, also one that is not on sale.
    ///
    /// # Errors
    /// The table cannot be read.
    pub async fn get(&self, id: i64, pool: &Pool) -> Result<Option<Product>, DynModelError> {
        let row = self.model.get(id, pool).await?;
        Ok(row.and_then(|r| self.product(&r)))
    }

    /// `None` for a row without a name, a price or a stock.
    #[must_use]
    pub fn product(&self, row: &DynRow) -> Option<Product> {
        let text = |c: &str| row.get(c).map(words).unwrap_or_default();
        Some(Product {
            id: row.get("id")?.as_i64()?,
            name: row.get("name")?.as_str()?.to_owned(),
            price: words(row.get("price")?).parse().ok()?,
            stock: row.get("stock")?.as_i64()?,
            description: text("description"),
            category: row.get("category").and_then(Value::as_i64),
            on_sale: row.get("on_sale").and_then(Value::as_bool).unwrap_or(true),
            extras: self
                .model
                .columns()
                .filter(|c| !PLACED.contains(&c.name))
                .map(|c| Extra {
                    name: c.name.replace('_', " "),
                    value: text(c.name),
                })
                .filter(|e| !e.value.is_empty())
                .collect(),
        })
    }

    /// Takes `quantity` pieces off the stock; `None` when fewer are left or it
    /// is not on sale. A runtime table has no "stock minus 2", so this reads
    /// and writes: run it in a repeatable-read block with retries, where the
    /// second of two buyers starts again.
    ///
    /// # Errors
    /// The database refused.
    pub async fn take(
        &self,
        id: i64,
        quantity: i64,
        pool: &Pool,
    ) -> Result<Option<Product>, DynModelError> {
        let product = self.get(id, pool).await?;
        let Some(product) = product.filter(|p| p.on_sale && p.stock >= quantity) else {
            return Ok(None);
        };
        self.set_stock(id, product.stock - quantity, pool).await?;
        Ok(Some(product))
    }

    /// Puts `quantity` pieces back; a product that is gone gets none. Run it
    /// as [`Self::take`].
    ///
    /// # Errors
    /// The database refused.
    pub async fn put_back(
        &self,
        id: i64,
        quantity: i64,
        pool: &Pool,
    ) -> Result<(), DynModelError> {
        match self.get(id, pool).await? {
            Some(product) => self.set_stock(id, product.stock + quantity, pool).await,
            None => Ok(()),
        }
    }

    async fn set_stock(&self, id: i64, stock: i64, pool: &Pool) -> Result<(), DynModelError> {
        let new = Map::from_iter([("stock".to_owned(), stock.into())]);
        self.model.update(id, &new, pool).await?;
        Ok(())
    }
}

/// How a change of the stock runs: of two at once, the second starts again.
#[must_use]
pub fn stock_block() -> RetryOptions {
    let safe = AtomicOptions::new().isolation(Isolation::RepeatableRead);
    RetryOptions::new(20).atomic(safe)
}

/// The categories, by name. Empty when the owner has dropped the table.
///
/// # Errors
/// The table cannot be read.
pub async fn categories(pool: &Pool) -> Result<Vec<(i64, String)>, DynModelError> {
    let Some(model) = load(CATEGORIES, pool).await? else {
        return Ok(Vec::new());
    };
    if !model.columns().any(|c| c.name == "name") {
        return Ok(Vec::new());
    }
    let rows = model.objects().order_by_asc("name").limit(100);
    let pair = |r: &DynRow| Some((r.get("id")?.as_i64()?, words(r.get("name")?)));
    Ok(rows.fetch(pool).await?.iter().filter_map(pair).collect())
}

/// The table as it is now; `None` when the owner has dropped it.
///
/// # Errors
/// The table cannot be read.
pub async fn load(name: &str, pool: &Pool) -> Result<Option<DynModel>, DynModelError> {
    let Some((spec, _)) = specs()?.load(name, pool).await? else {
        return Ok(None);
    };
    let model = DynModel::from_spec(&spec, ReflectOptions::default(), pool).await?;
    Ok(Some(model))
}

fn words(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "yes" } else { "no" }.to_owned(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_for_people() {
        let said = [Value::Null, true.into(), 3.into(), "a <b>".into()].map(|v| words(&v));
        assert_eq!(said, ["", "yes", "3", "a <b>"]);
    }
}
