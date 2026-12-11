//! One index name on a registry and a tenant model: an unscoped make keeps
//! both scopes in one snapshot, so it refuses; a per-scope make does not.

use rustango::core::ModelScope;
use rustango::migrate::{
    make_migrations, make_migrations_for_scope_with, DropAndAdd, MigrateError,
};
use rustango::Model;

#[derive(Model)]
#[rustango(table = "ncs_plan", scope = "registry")]
#[rustango(index("code", name = "ncs_code_idx"))]
#[allow(dead_code)]
pub struct Plan {
    #[rustango(primary_key)]
    pub id: i64,
    pub code: i64,
}

#[derive(Model)]
#[rustango(table = "ncs_item")]
#[rustango(index("code", name = "ncs_code_idx"))]
#[allow(dead_code)]
pub struct Item {
    #[rustango(primary_key)]
    pub id: i64,
    pub code: i64,
}

#[test]
fn an_unscoped_make_refuses_a_name_two_scopes_share() {
    let dir = tempfile::tempdir().unwrap();
    match make_migrations(dir.path(), None) {
        Err(MigrateError::NameClash { kind, name, .. }) => {
            assert_eq!((kind, name.as_str()), ("index", "ncs_code_idx"));
        }
        other => panic!("expected NameClash, got {other:?}"),
    }
}

#[test]
fn a_per_scope_make_keeps_both() {
    let dir = tempfile::tempdir().unwrap();
    for scope in [ModelScope::Registry, ModelScope::Tenant] {
        make_migrations_for_scope_with(dir.path(), scope, None, DropAndAdd::Refuse)
            .unwrap_or_else(|e| panic!("{scope:?}: {e}"));
    }
}
