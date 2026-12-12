//! Which API key a request proved, for limits and audit lines. Never the secret.

/// The id of the API key a verifying layer accepted, left in the request
/// extensions by `require_auth` (a stored key) and [`HmacAuthLayer`]
/// (the signed `keyId`). Only those layers may insert it.
///
/// [`HmacAuthLayer`]: crate::auth::hmac_auth::HmacAuthLayer
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ApiKeyId(String);

impl ApiKeyId {
    /// A stored key's row id. Ids repeat across tenants, so pair it with the tenant.
    #[cfg(feature = "tenancy")]
    pub(crate) fn row(id: i64) -> Self {
        Self(format!("row:{id}"))
    }

    /// An HMAC `keyId`.
    #[cfg(feature = "hmac-auth")]
    pub(crate) fn signed(key_id: &str) -> Self {
        Self(format!("hmac:{key_id}"))
    }

    /// A stable text form, distinct per kind of key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
