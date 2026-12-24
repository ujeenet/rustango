//! A [`ViewSet`] over a [`DynModel`], for a table code names.

use super::{DynModel, DynModelError};
use rustango::api::viewset::ViewSet;

impl DynModel {
    /// The REST endpoints for `fields`, mountable only on this model's
    /// pool; rows decode strictly. Set permissions as on any `ViewSet`.
    ///
    /// # Errors
    /// [`DynModelError::UnknownField`] or [`DynModelError::CredentialField`]
    /// for a name in `fields`; [`DynModelError::NoSinglePrimaryKey`] for a
    /// table without one. A view or a summary table is read only.
    pub fn viewset(&self, fields: &[&str]) -> Result<ViewSet, DynModelError> {
        self.key()?;
        self.check_fields(fields)?;
        let set = rustango::__dynmodels::viewset(
            self.schema,
            fields,
            &self.pin,
            self.links.rules.clone(),
            std::sync::Arc::new(self.clone()),
        );
        Ok(match self.read_only {
            true => set.read_only(),
            false => set,
        })
    }

    /// Every name is a column a list may be ordered by.
    pub(crate) fn check_sortable(&self, fields: &[&str]) -> Result<(), DynModelError> {
        self.check_fields(fields)?;
        for f in fields {
            self.check_plain(f)?;
        }
        Ok(())
    }

    /// Every name is a column that is no credential.
    pub(crate) fn check_fields(&self, fields: &[&str]) -> Result<(), DynModelError> {
        let mut secret = Vec::new();
        for name in fields {
            if self.field_named(name)?.is_credential() {
                secret.push((*name).to_owned());
            }
        }
        if secret.is_empty() {
            Ok(())
        } else {
            Err(DynModelError::CredentialField {
                table: self.table().to_owned(),
                fields: secret,
            })
        }
    }
}
