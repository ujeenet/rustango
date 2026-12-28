//! Which generic surfaces may serve a table. The admin, the ViewSet and every
//! template view ask here, so they cannot disagree. Each model declares its
//! level with `#[rustango(access = "...")]`; nothing here names a model.

use std::collections::HashMap;
use std::sync::OnceLock;

use super::{ModelEntry, ModelSchema, TableAccess};

/// The strictest level the models registered on `table` declare, so a proxy
/// cannot open what its base closes. `None` when no model registers it:
/// there are no rows to serve, only the admin's custom views use such names.
///
/// Keyed ASCII-lowercase: SQLite and MySQL (`lower_case_table_names`) read
/// `Rustango_Admin_Totp` as the same table.
pub(crate) fn table_access(table: &str) -> Option<TableAccess> {
    static BY_TABLE: OnceLock<HashMap<String, TableAccess>> = OnceLock::new();
    BY_TABLE
        .get_or_init(|| {
            let mut by_table: HashMap<String, TableAccess> = HashMap::new();
            for e in inventory::iter::<ModelEntry> {
                let level = by_table
                    .entry(e.schema.table.to_ascii_lowercase())
                    .or_insert(TableAccess::Open);
                *level = (*level).max(e.schema.table_access());
            }
            by_table
        })
        .get(&table.to_ascii_lowercase())
        .copied()
}

/// Whether the admin's generic pages may serve `table`, or only the custom
/// views registered on it.
#[cfg(feature = "admin")]
pub(crate) fn admin_generic(table: &str) -> bool {
    table_access(table).is_none_or(|access| access < TableAccess::OwnPages)
}

/// Whether a non-admin generic surface may serve `schema`.
pub(crate) fn is_open(schema: &ModelSchema) -> bool {
    let access =
        table_access(schema.table).map_or(schema.table_access(), |r| r.max(schema.table_access()));
    access == TableAccess::Open
}

/// Panic unless a non-admin generic surface (`who`) may serve `schema`.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn assert_generic(schema: &ModelSchema, who: &str) {
    assert!(
        is_open(schema),
        "{who}: `{}` is admin only (or served by its own pages or flow); a generic view cannot serve it",
        schema.table
    );
}

/// Panic when `names` (the fields a generic surface `who` renders, accepts,
/// filters, searches or sorts on) holds a credential of `schema`.
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) fn assert_no_credentials<'a>(
    schema: &ModelSchema,
    who: &str,
    names: impl IntoIterator<Item = &'a str>,
) {
    let names: Vec<&str> = names.into_iter().collect();
    let found: Vec<&str> = schema
        .scalar_fields()
        .filter(|f| f.is_credential() && names.iter().any(|n| *n == f.name || *n == f.column))
        .map(|f| f.name)
        .collect();
    assert!(
        found.is_empty(),
        "{who} `{}`: {found:?} hold credentials, which no generic view may render or accept; \
         drop them from the view's field lists, or serve them from a handler of your own",
        schema.table
    );
}
