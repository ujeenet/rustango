//! Names a runtime model may use, checked once at the edge.

use super::DynModelError;

/// The longest identifier every backend takes (PG truncates at 63 bytes).
const MAX_IDENT: usize = 63;

/// An ASCII identifier: a letter or `_`, then letters, digits or `_`.
fn is_plain_identifier(name: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    name.bytes().next().is_some_and(|b| !b.is_ascii_digit()) && name.bytes().all(word)
}

/// A table or column name: a plain ASCII identifier of at most 63 bytes.
/// Quoting it is then exact everywhere. Only a table name may hold `__`, the
/// lookup separator: check a column with [`Self::column`].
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

    /// A column name: also without `__`, which filters read as a lookup.
    ///
    /// # Errors
    /// [`DynModelError::InvalidName`] for any other name.
    pub fn column(name: impl Into<String>) -> Result<Self, DynModelError> {
        let id = Self::parse("column", name.into())?;
        id.as_column()?;
        Ok(id)
    }

    /// This name also fits a column.
    pub(crate) fn as_column(&self) -> Result<(), DynModelError> {
        if self.0.contains("__") {
            return Err(DynModelError::InvalidName {
                what: "column",
                name: self.0.clone(),
            });
        }
        Ok(())
    }

    /// `what` names the kind ("table", "column") in the error.
    pub(crate) fn parse(what: &'static str, name: String) -> Result<Self, DynModelError> {
        if is_plain_identifier(&name) && name.len() <= MAX_IDENT {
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
    use rustango::core::ModelEntry;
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
    if rustango::__dynmodels::is_junction(name) {
        return Err(reserved());
    }
    let mut models = rustango::inventory::iter::<ModelEntry>.into_iter();
    if models.any(|e| e.schema.table.eq_ignore_ascii_case(name)) {
        return Err(DynModelError::RegisteredTable {
            table: name.to_owned(),
        });
    }
    Ok(())
}
