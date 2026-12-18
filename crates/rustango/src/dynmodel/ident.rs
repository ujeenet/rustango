//! Names a runtime model may use, checked once at the edge.

use super::DynModelError;
use crate::core::{is_plain_identifier, MAX_IDENT};

/// A table or column name: a plain ASCII identifier of at most 63 bytes,
/// without `__` (the lookup separator). Quoting it is then exact everywhere.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct DynIdent(String);

impl DynIdent {
    /// # Errors
    /// [`DynModelError::InvalidName`] for any other name.
    pub fn new(name: impl Into<String>) -> Result<Self, DynModelError> {
        Self::parse("table or column", name.into())
    }

    /// `what` names the kind ("table", "column") in the error.
    pub(crate) fn parse(what: &'static str, name: String) -> Result<Self, DynModelError> {
        if is_plain_identifier(&name) && name.len() <= MAX_IDENT && !name.contains("__") {
            Ok(Self(name))
        } else {
            Err(DynModelError::InvalidName { what, name })
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for DynIdent {
    type Error = DynModelError;
    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl TryFrom<&str> for DynIdent {
    type Error = DynModelError;
    fn try_from(name: &str) -> Result<Self, Self::Error> {
        Self::new(name)
    }
}

impl From<DynIdent> for String {
    fn from(id: DynIdent) -> Self {
        id.0
    }
}

impl AsRef<str> for DynIdent {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DynIdent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Refuse tables no runtime model may serve, by name alone (ASCII
/// case-insensitive, as MySQL and SQLite compare): framework, temporary,
/// SQLite and junction tables, and tables a derived model owns.
pub(crate) fn guard_table(table: &DynIdent) -> Result<(), DynModelError> {
    use crate::core::{GenericM2MEntry, ModelEntry};
    let name = table.as_str();
    let lower = name.to_ascii_lowercase();
    let reserved = || DynModelError::ReservedTable {
        table: name.to_owned(),
    };
    if ["rustango_", "tmp_", "sqlite_"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return Err(reserved());
    }
    let entries = || inventory::iter::<ModelEntry>.into_iter();
    // Both kinds of `through`: an auto junction and a through model's table.
    let junction = entries()
        .flat_map(|e| e.schema.m2m.iter().map(|m| m.through))
        .chain(
            inventory::iter::<GenericM2MEntry>
                .into_iter()
                .map(|g| g.through),
        )
        .any(|t| t.eq_ignore_ascii_case(name));
    if junction {
        return Err(reserved());
    }
    if entries().any(|e| e.schema.table.eq_ignore_ascii_case(name)) {
        return Err(DynModelError::RegisteredTable {
            table: name.to_owned(),
        });
    }
    Ok(())
}
