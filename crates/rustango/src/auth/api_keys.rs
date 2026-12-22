//! Create and check API keys.
//!
//! This is the standalone helper. If you want keys stored and
//! checked for you, see [`crate::tenancy::auth_backends`].
//!
//! ## Format
//!
//! A key is `{prefix}.{secret}`:
//! - `prefix` — 8 hex chars, public. Index it so you can find the
//!   row without scanning the table.
//! - `secret` — 32 hex chars. Never store it. Store only the
//!   argon2id hash, and show the plaintext to the user once, at
//!   creation.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::auth::api_keys::{generate_key, verify_key, hash_secret};
//!
//! // Issuing a new key:
//! let key = generate_key()?;
//! // Send `key.token` to the user once. Store `key.prefix` + `key.hash` in your DB.
//!
//! // Verifying an inbound key:
//! let inbound = "abc12345.f9a7d2..."; // from request header
//! let parts = inbound.split_once('.').ok_or("bad format")?;
//! // Look up the row by parts.0 (prefix), then:
//! if verify_key(parts.1, &stored_hash)? {
//!     // authenticated
//! }
//! ```

// This module owns the sync calls the lint bans elsewhere.
#![allow(clippy::disallowed_methods)]

use rand::{rngs::OsRng, RngCore};

use crate::auth::passwords::PasswordError;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ApiKeyError {
    #[error("hashing failed: {0}")]
    Hash(String),
    #[error("verification error: {0}")]
    Verify(String),
    /// No hashing slot freed up in time; see [`PasswordError::Busy`].
    #[error("password hashing is busy")]
    Busy,
}

impl From<PasswordError> for ApiKeyError {
    fn from(e: PasswordError) -> Self {
        match e {
            PasswordError::Hash(m) => Self::Hash(m),
            PasswordError::Verify(m) => Self::Verify(m),
            PasswordError::Busy => Self::Busy,
        }
    }
}

/// A freshly made API key. Give `token` to the user once; store only
/// `prefix` (indexed, for the lookup) and `hash`.
#[derive(Clone)]
#[non_exhaustive]
pub struct NewApiKey {
    /// `{prefix}.{secret}`: the bearer credential. Never store it.
    pub token: String,
    /// The public lookup half.
    pub prefix: String,
    /// The argon2id PHC hash of the secret half.
    pub hash: String,
}

/// Redacted: `token` is a live credential.
impl std::fmt::Debug for NewApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewApiKey")
            .field("token", &"<redacted>")
            .field("prefix", &self.prefix)
            .field("hash", &"<redacted>")
            .finish()
    }
}

/// Make a new API key.
///
/// Give `token` to the user. Store only `prefix` and `hash`; storing
/// the token would let anyone who reads your database use the key.
/// From async code use [`generate_key_async`].
///
/// # Errors
/// [`ApiKeyError::Hash`] if argon2 fails, which is very rare.
pub fn generate_key() -> Result<NewApiKey, ApiKeyError> {
    let (prefix, secret) = new_token();
    let hash = hash_secret(&secret)?;
    Ok(NewApiKey {
        token: format!("{prefix}.{secret}"),
        prefix,
        hash,
    })
}

/// [`generate_key`] with the hash on the blocking pool.
///
/// # Errors
/// As [`generate_key`], or [`ApiKeyError::Busy`].
pub async fn generate_key_async() -> Result<NewApiKey, ApiKeyError> {
    let (prefix, secret) = new_token();
    let hash = hash_secret_async(&secret).await?;
    Ok(NewApiKey {
        token: format!("{prefix}.{secret}"),
        prefix,
        hash,
    })
}

/// A fresh `(prefix, secret)` pair from `OsRng`: the secret is a
/// bearer credential, so it needs a cryptographic source.
fn new_token() -> (String, String) {
    let mut prefix_bytes: [u8; 4] = [0; 4];
    OsRng.fill_bytes(&mut prefix_bytes);
    let mut secret_bytes: [u8; 16] = [0; 16];
    OsRng.fill_bytes(&mut secret_bytes);
    (
        crate::hex::hex_encode(&prefix_bytes),
        crate::hex::hex_encode(&secret_bytes),
    )
}

/// Hash a secret with argon2id via [`crate::auth::passwords::hash`]. The
/// result is a PHC string (`$argon2id$v=19$...`). Store this, never
/// the secret. From async code use [`hash_secret_async`].
///
/// # Errors
/// [`ApiKeyError::Hash`] if argon2 fails.
pub fn hash_secret(secret: &str) -> Result<String, ApiKeyError> {
    Ok(crate::auth::passwords::hash(secret)?)
}

/// [`hash_secret`] on the blocking pool.
///
/// # Errors
/// As [`hash_secret`], or [`ApiKeyError::Busy`].
pub async fn hash_secret_async(secret: &str) -> Result<String, ApiKeyError> {
    Ok(crate::auth::passwords::hash_async(secret).await?)
}

/// Check a plaintext secret against a stored argon2 hash, in constant
/// time. Never use `==`. `Ok(true)` means the secret matches. From
/// async code use [`verify_key_async`].
///
/// # Errors
/// [`ApiKeyError::Verify`] if `stored_hash` is not a valid argon2
/// PHC string.
pub fn verify_key(secret: &str, stored_hash: &str) -> Result<bool, ApiKeyError> {
    Ok(crate::auth::passwords::verify(secret, stored_hash)?)
}

/// [`verify_key`] on the blocking pool.
///
/// # Errors
/// As [`verify_key`], or [`ApiKeyError::Busy`].
pub async fn verify_key_async(secret: &str, stored_hash: &str) -> Result<bool, ApiKeyError> {
    Ok(crate::auth::passwords::verify_async(secret, stored_hash).await?)
}

/// Split a `{prefix}.{secret}` token, or `None` if it is malformed.
#[must_use]
pub fn split_token(token: &str) -> Option<(&str, &str)> {
    let (prefix, secret) = token.split_once('.')?;
    if prefix.len() != 8 || secret.is_empty() {
        return None;
    }
    Some((prefix, secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_returns_well_formed_token() {
        let NewApiKey {
            token,
            prefix,
            hash,
            ..
        } = generate_key().unwrap();
        assert_eq!(prefix.len(), 8);
        assert!(token.starts_with(&prefix));
        assert!(token.contains('.'));
        assert!(hash.starts_with("$argon2id$"));
    }

    #[test]
    fn each_generation_is_unique() {
        let NewApiKey {
            token: t1,
            prefix: p1,
            ..
        } = generate_key().unwrap();
        let NewApiKey {
            token: t2,
            prefix: p2,
            ..
        } = generate_key().unwrap();
        assert_ne!(t1, t2);
        assert_ne!(p1, p2);
    }

    #[test]
    fn verify_key_succeeds_for_correct_secret() {
        let NewApiKey { token, hash, .. } = generate_key().unwrap();
        let (_, secret) = split_token(&token).unwrap();
        assert!(verify_key(secret, &hash).unwrap());
    }

    #[test]
    fn verify_key_fails_for_wrong_secret() {
        let NewApiKey { hash, .. } = generate_key().unwrap();
        assert!(!verify_key(&crate::testkit::secrets::password("wrong"), &hash).unwrap());
    }

    #[tokio::test]
    async fn async_variants_match_the_sync_ones() {
        let NewApiKey { token, hash, .. } = generate_key_async().await.unwrap();
        let (_, secret) = split_token(&token).unwrap();
        assert!(verify_key_async(secret, &hash).await.unwrap());
        assert!(verify_key(secret, &hash_secret_async(secret).await.unwrap()).unwrap());
        assert!(
            !verify_key_async(&crate::testkit::secrets::password("wrong"), &hash)
                .await
                .unwrap()
        );
    }

    #[test]
    fn verify_invalid_hash_returns_error() {
        let r = verify_key(
            &crate::testkit::secrets::password("any"),
            "not-a-valid-hash",
        );
        assert!(r.is_err());
    }

    #[test]
    fn split_token_valid_format() {
        let result = split_token("abcd1234.deadbeef");
        assert_eq!(result, Some(("abcd1234", "deadbeef")));
    }

    #[test]
    fn split_token_missing_dot() {
        assert_eq!(split_token("noTdotHere"), None);
    }

    #[test]
    fn split_token_wrong_prefix_length() {
        assert_eq!(split_token("short.secret"), None);
        assert_eq!(split_token("toolongprefix.secret"), None);
    }

    #[test]
    fn split_token_empty_secret() {
        assert_eq!(split_token("abcd1234."), None);
    }

    #[test]
    fn debug_redacts_the_token_and_hash() {
        let key = generate_key().unwrap();
        let shown = format!("{key:?}");
        assert!(shown.contains(&key.prefix));
        assert!(!shown.contains(&key.token) && !shown.contains(&key.hash));
    }
}
