//! A schema-mode tenant's schema name, checked once when made.

use super::TenancyError;
use crate::sql::Dialect as _;

/// A schema-mode tenant's schema name, checked when made. The statements
/// that create or drop a tenant schema take one, so they never see a
/// reserved or unchecked name.
///
/// ```
/// use rustango::tenancy::SchemaName;
/// assert_eq!(SchemaName::parse("acme_2").unwrap().as_str(), "acme_2");
/// assert!(SchemaName::parse("public").is_err());
/// assert_eq!(SchemaName::existing("Acme").unwrap().quoted(), "\"Acme\"");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SchemaName(String);

/// How [`SchemaName::drop_sql`] drops a schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchemaDrop {
    /// Only an empty schema. Its callers are Postgres-only.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    Restrict,
    /// The schema and all in it; nothing when it is gone.
    IfExistsCascade,
}

impl SchemaName {
    /// A name for a new schema: lowercase letters, digits, `_` and `-`,
    /// at most 63 bytes, and not one Postgres, the registry or the
    /// migration engine owns.
    ///
    /// # Errors
    /// [`TenancyError::Validation`] naming the broken rule.
    pub fn parse(name: &str) -> Result<Self, TenancyError> {
        super::provision::validate_schema_name(name).map_err(TenancyError::Validation)?;
        Ok(Self(name.to_owned()))
    }

    /// The name an existing row holds. Older rows may spell it any way,
    /// so only the length and the reserved names are checked.
    ///
    /// # Errors
    /// [`TenancyError::Validation`] for an empty, too long or reserved name.
    pub fn existing(name: &str) -> Result<Self, TenancyError> {
        super::provision::validate_stored_schema_name(name).map_err(TenancyError::Validation)?;
        Ok(Self(name.to_owned()))
    }

    /// The name as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Quoted as a Postgres identifier, so case is kept and nothing in it
    /// reads as a pattern or as SQL.
    #[must_use]
    pub fn quoted(&self) -> String {
        crate::sql::Postgres.quote_ident(&self.0)
    }

    /// `CREATE SCHEMA` for this name. Its callers are Postgres-only.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub(crate) fn create_sql(&self) -> String {
        format!("CREATE SCHEMA {}", self.quoted())
    }

    /// `DROP SCHEMA` for this name: the one way the crate drops one.
    pub(crate) fn drop_sql(&self, how: SchemaDrop) -> String {
        match how {
            SchemaDrop::Restrict => format!("DROP SCHEMA {} RESTRICT", self.quoted()),
            SchemaDrop::IfExistsCascade => {
                format!("DROP SCHEMA IF EXISTS {} CASCADE", self.quoted())
            }
        }
    }
}

impl AsRef<str> for SchemaName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SchemaName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// pg_dump reads `--schema` as a pattern; only literal names pass.
    #[test]
    fn schema_name_is_a_literal() {
        assert!(SchemaName::parse("acme_2-x").is_ok());
        for bad in ["", "Acme", "a*", "a.b", "a?", "a\"b", &"a".repeat(64)] {
            assert!(SchemaName::parse(bad).is_err(), "{bad}");
        }
    }

    /// A stored source name is moved as it is, quoted so pg_dump matches it
    /// literally; reserved schemas stay refused.
    #[test]
    fn a_stored_source_schema_is_matched_literally() {
        let s = SchemaName::existing("Acme.x*").unwrap();
        assert_eq!(s.quoted(), "\"Acme.x*\"");
        assert_eq!(SchemaName::existing("a\"b").unwrap().quoted(), "\"a\"\"b\"");
        for bad in [
            "",
            "public",
            "pg_toast",
            "information_schema",
            &"a".repeat(64),
        ] {
            assert!(SchemaName::existing(bad).is_err(), "{bad}");
        }
    }

    /// Neither rule lets `DROP SCHEMA` reach the registry's or the engine's schema.
    #[test]
    fn drop_sql_never_names_a_reserved_schema() {
        let reserved = std::iter::once("public")
            .chain(crate::tenancy::migrate_v2::ENGINE_SCHEMAS.iter().copied());
        for name in reserved {
            assert!(SchemaName::parse(name).is_err(), "{name}");
            assert!(SchemaName::existing(name).is_err(), "{name}");
        }
        let s = SchemaName::existing("Acme").unwrap();
        assert_eq!(
            s.drop_sql(SchemaDrop::Restrict),
            "DROP SCHEMA \"Acme\" RESTRICT"
        );
        assert_eq!(
            s.drop_sql(SchemaDrop::IfExistsCascade),
            "DROP SCHEMA IF EXISTS \"Acme\" CASCADE"
        );
        assert_eq!(s.create_sql(), "CREATE SCHEMA \"Acme\"");
    }
}
