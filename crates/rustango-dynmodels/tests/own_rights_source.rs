//! An app that keeps rights in its own tables: nobody can delete those with a
//! table, so a dropped name is not used again.

#![cfg(all(feature = "sqlite", feature = "tenancy", feature = "tables"))]

#[path = "../examples/common/mod.rs"]
mod common;

use rustango::auth::permissions::{set_grant_source, GrantQuery, GrantSource, PermissionSource};
use rustango::tenancy::TenancyError;
use rustango_dynmodels::{
    DataLoss, DynColumn, DynIdent, DynModelError, DynModelSpec, TableEditor, TableRules,
};

struct Own;

#[async_trait::async_trait]
impl PermissionSource for Own {
    async fn codenames(&self, _: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError> {
        Ok(vec!["ud_a.view".to_owned()])
    }
}

#[tokio::test]
async fn a_dropped_name_is_not_used_again() {
    set_grant_source(GrantSource::alongside(Own)).unwrap();
    let (pool, _folder) = common::new_database().await.unwrap();
    let tables = TableEditor::new(&TableRules::new("ud_").unwrap(), &pool).unwrap();
    let [a, b] = ["ud_a", "ud_b"].map(|n| DynIdent::new(n).unwrap());
    let spec = |name: &DynIdent| {
        let id = DynColumn::id(DynIdent::column("id").unwrap());
        DynModelSpec::new(name.clone(), vec![id])
    };
    tables.create(&spec(&a), "").await.unwrap();
    tables.create(&spec(&b), "").await.unwrap();
    tables.drop_table(&a, DataLoss::Allow).await.unwrap();
    let made = tables.create(&spec(&a), "").await;
    assert!(
        matches!(made, Err(DynModelError::NameUsedBefore { .. })),
        "{made:?}"
    );
    let moved = tables.rename_table(&b, &a).await;
    assert!(
        matches!(moved, Err(DynModelError::NameUsedBefore { .. })),
        "{moved:?}"
    );
}
