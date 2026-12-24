//! The tables people make in the admin. `rustango-dynmodels` does the work.

use std::sync::Arc;

use rustango::sql::Pool;
use rustango::storage::LocalStorage;
use rustango_dynmodels::{
    Console, DynModel, DynModelError, DynSpecs, DynTable, ReflectOptions, TableRules,
};

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// Every table made in the admin starts with it, so no other can be named.
const PREFIX: &str = "ud_";
/// Where the files wait that people import. A folder is enough for one
/// computer; with more, use a storage that all of them reach, such as S3.
const FILES: &str = "var/files";

/// # Errors
/// A prefix the crate refuses.
pub fn rules() -> Result<TableRules, DynModelError> {
    TableRules::new(PREFIX)
}

/// The admin page "Warehouse", and the pages of the rows.
///
/// # Errors
/// As [`rules`].
pub fn console() -> Result<Console, DynModelError> {
    Ok(Console::with_rules(rules()?)?.storage(Arc::new(LocalStorage::new(FILES.into()))))
}

/// # Errors
/// As [`rules`].
pub fn specs() -> Result<DynSpecs, DynModelError> {
    DynSpecs::new::<DynTable>(PREFIX)
}

/// The table `name`, checked against the live one.
///
/// # Errors
/// There is none of this name, or it does not fit its description.
pub async fn open(name: &str, pool: &Pool) -> Result<DynModel, Failure> {
    let Some((spec, _)) = specs()?.load(name, pool).await? else {
        return Err(format!("there is no table `{name}` on the page Tables").into());
    };
    Ok(DynModel::from_spec(&spec, ReflectOptions::default(), pool).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Refused by name, before any SQL: this pool leads nowhere.
    #[tokio::test]
    async fn only_tables_with_the_prefix_open() {
        let nowhere = Pool::connect_lazy("postgres://x:x@127.0.0.1:1/x").unwrap();
        for name in ["wh_import", "rustango_users", "ud_x; drop", ""] {
            let e = open(name, &nowhere).await.unwrap_err();
            assert!(
                e.to_string().starts_with("there is no table"),
                "{name}: {e}"
            );
        }
    }
}
