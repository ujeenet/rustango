//! A [`ViewSet`] over a [`DynModel`], for a table code names.

use super::{DynModel, DynModelError};
use crate::api::viewset::ViewSet;

impl DynModel {
    /// The REST endpoints for `fields`, mountable only on this model's
    /// pool; rows decode strictly. Set permissions as on any `ViewSet`.
    ///
    /// # Errors
    /// [`DynModelError::UnknownField`] or [`DynModelError::CredentialField`]
    /// for a name in `fields`.
    pub fn viewset(&self, fields: &[&str]) -> Result<ViewSet, DynModelError> {
        self.check_fields(fields)?;
        Ok(ViewSet::for_model(self.schema, fields)
            .pinned(self.target.clone(), self.own.clone())
            .strict_bodies(true))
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
