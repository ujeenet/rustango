//! Secrets manager — pluggable backend for retrieving secret values.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::crypto::secrets::{Secrets, EnvSecrets};
//! use std::sync::Arc;
//!
//! let secrets: Arc<dyn Secrets> = Arc::new(EnvSecrets::with_prefix("MYAPP_"));
//!
//! let db_password = secrets.get("DB_PASSWORD").await?;  // looks up MYAPP_DB_PASSWORD
//! ```
//!
//! ## Backends
//!
//! | Backend | Description |
//! |---------|-------------|
//! | [`EnvSecrets`] | Environment variables, with an optional prefix |
//! | [`InMemorySecrets`] | A map, for tests |
//! | Vault, AWS, GCP | Write your own `Secrets` impl over their SDK |
//!
//! ## Example: AWS Secrets Manager
//!
//! ```ignore
//! use rustango::crypto::secrets::{Secrets, SecretsError};
//! use async_trait::async_trait;
//!
//! pub struct AwsSecrets { client: aws_sdk_secretsmanager::Client }
//!
//! #[async_trait]
//! impl Secrets for AwsSecrets {
//!     async fn get(&self, key: &str) -> Result<Option<String>, SecretsError> {
//!         let result = self.client.get_secret_value().secret_id(key).send().await
//!             .map_err(|e| SecretsError::Backend(e.to_string()))?;
//!         Ok(result.secret_string)
//!     }
//! }
//! ```
//!
//! [`EnvSecrets`]: crate::crypto::secrets::EnvSecrets
//! [`InMemorySecrets`]: crate::crypto::secrets::InMemorySecrets

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SecretsError {
    #[error("backend error: {0}")]
    Backend(String),
    /// [`Secrets::require`] found no value for this key.
    #[error("secret `{0}` not set")]
    NotFound(String),
    /// The key or the stored value is not valid for this backend.
    #[error("invalid secret: {0}")]
    Invalid(String),
    /// The backend refused access to the secret.
    #[error("access to the secret was denied: {0}")]
    Denied(String),
    /// The backend could not be reached or was busy; try again later.
    #[error("secrets backend unavailable: {0}")]
    Unavailable(String),
}

/// Pluggable secrets backend.
///
/// Keeps `#[async_trait]` because it is used as `dyn`: shared as [`BoxedSecrets`] (`Arc<dyn Secrets>`).
#[async_trait]
pub trait Secrets: Send + Sync + 'static {
    /// Read the secret for `key`, or `None` if the backend has none.
    async fn get(&self, key: &str) -> Result<Option<String>, SecretsError>;

    /// Read a secret that must exist. Missing gives [`SecretsError::NotFound`].
    async fn require(&self, key: &str) -> Result<String, SecretsError> {
        self.get(key)
            .await?
            .ok_or_else(|| SecretsError::NotFound(key.to_owned()))
    }
}

/// `Arc<dyn Secrets>` alias.
pub type BoxedSecrets = Arc<dyn Secrets>;

// ------------------------------------------------------------------ EnvSecrets

/// Secrets read from environment variables.
///
/// With the prefix `"MYAPP_"`, `get("DB_PASSWORD")` reads
/// `MYAPP_DB_PASSWORD`. With no prefix, it reads `DB_PASSWORD`.
pub struct EnvSecrets {
    prefix: String,
}

impl EnvSecrets {
    /// Reader with no prefix: the key is the variable name.
    #[must_use]
    pub fn new() -> Self {
        Self {
            prefix: String::new(),
        }
    }

    /// Reader that puts `prefix` in front of every key.
    #[must_use]
    pub fn with_prefix(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
        }
    }
}

impl Default for EnvSecrets {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Secrets for EnvSecrets {
    async fn get(&self, key: &str) -> Result<Option<String>, SecretsError> {
        let full = format!("{}{key}", self.prefix);
        match std::env::var(&full) {
            Ok(v) => Ok(Some(v)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(SecretsError::Backend(format!(
                "env var `{full}` is not valid UTF-8"
            ))),
        }
    }
}

// ------------------------------------------------------------------ InMemorySecrets

/// In-memory secrets store for tests. You can change it after it is
/// built, because the map is behind a lock.
pub struct InMemorySecrets {
    inner: Mutex<HashMap<String, String>>,
}

impl InMemorySecrets {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Fill the store with key and value pairs.
    #[must_use]
    pub fn with(mut self, pairs: &[(&str, &str)]) -> Self {
        for (k, v) in pairs {
            self.inner
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .insert((*k).to_owned(), (*v).to_owned());
        }
        self
    }

    /// Set a secret value.
    pub fn set(&self, key: &str, value: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned(), value.to_owned());
    }

    /// Remove a secret.
    pub fn remove(&self, key: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }
}

impl Default for InMemorySecrets {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Secrets for InMemorySecrets {
    async fn get(&self, key: &str) -> Result<Option<String>, SecretsError> {
        Ok(self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn env_secrets_no_prefix_reads_var() {
        let mut g = crate::error::test_env::lock();
        g.set("RUSTANGO_TEST_SECRET_PLAIN", "foo");
        let s = EnvSecrets::new();
        let v = s.get("RUSTANGO_TEST_SECRET_PLAIN").await.unwrap();
        assert_eq!(v.as_deref(), Some("foo"));
        g.remove("RUSTANGO_TEST_SECRET_PLAIN");
    }

    #[tokio::test]
    async fn env_secrets_with_prefix_prepends() {
        let mut g = crate::error::test_env::lock();
        g.set("MYAPP_DB_PASSWORD", "hunter2");
        let s = EnvSecrets::with_prefix("MYAPP_");
        let v = s.get("DB_PASSWORD").await.unwrap();
        assert_eq!(v.as_deref(), Some("hunter2"));
        g.remove("MYAPP_DB_PASSWORD");
    }

    #[tokio::test]
    async fn env_secrets_missing_returns_none() {
        let mut g = crate::error::test_env::lock();
        g.remove("RUSTANGO_TEST_MISSING_SECRET");
        let s = EnvSecrets::new();
        let v = s.get("RUSTANGO_TEST_MISSING_SECRET").await.unwrap();
        assert_eq!(v, None);
    }

    #[tokio::test]
    async fn require_errors_when_missing() {
        let mut g = crate::error::test_env::lock();
        g.remove("RUSTANGO_TEST_REQUIRED_MISSING");
        let s = EnvSecrets::new();
        let r = s.require("RUSTANGO_TEST_REQUIRED_MISSING").await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn require_names_a_missing_secret_not_found() {
        let r = InMemorySecrets::new().require("stripe_key").await;
        let err = r.unwrap_err();
        assert!(
            matches!(&err, SecretsError::NotFound(k) if k == "stripe_key"),
            "{err:?}"
        );
        assert_eq!(err.to_string(), "secret `stripe_key` not set");
    }

    #[tokio::test]
    async fn require_returns_value_when_present() {
        let mut g = crate::error::test_env::lock();
        g.set("RUSTANGO_TEST_REQUIRED_OK", "value");
        let s = EnvSecrets::new();
        let r = s.require("RUSTANGO_TEST_REQUIRED_OK").await.unwrap();
        assert_eq!(r, "value");
        g.remove("RUSTANGO_TEST_REQUIRED_OK");
    }

    #[tokio::test]
    async fn in_memory_set_and_get() {
        let s = InMemorySecrets::new();
        s.set("api_key", "abc123");
        assert_eq!(s.get("api_key").await.unwrap().as_deref(), Some("abc123"));
    }

    #[tokio::test]
    async fn in_memory_with_builder() {
        let s = InMemorySecrets::new().with(&[("k1", "v1"), ("k2", "v2")]);
        assert_eq!(s.get("k1").await.unwrap().as_deref(), Some("v1"));
        assert_eq!(s.get("k2").await.unwrap().as_deref(), Some("v2"));
    }

    #[tokio::test]
    async fn in_memory_missing_returns_none() {
        let s = InMemorySecrets::new();
        assert!(s.get("ghost").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn in_memory_remove() {
        let s = InMemorySecrets::new().with(&[("k", "v")]);
        s.remove("k");
        assert!(s.get("k").await.unwrap().is_none());
    }
}
