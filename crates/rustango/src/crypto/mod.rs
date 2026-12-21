//! Cryptography helpers: value signing, signed URLs, secrets backends,
//! sealed tokens and random strings.

/// Shared HMAC-SHA256 / SHA-256 / hex primitives, plus `constant_time_compare`.
/// Internal: for raw HMAC, depend on `hmac` + `sha2` directly. The cfg list
/// covers every feature that needs one of these primitives.
#[cfg(any(
    feature = "_signing",
    feature = "storage-s3",
    feature = "csrf",
    feature = "totp",
    feature = "tenancy",
    feature = "passkey",
    feature = "jobs-postgres",
))]
pub(crate) mod internal;

/// Value signer — `signing::Signer::sign(value)` and
/// `signing::TimestampSigner` with a TTL. Use it for signed payloads such
/// as password reset tokens, magic links and signed cookies.
#[cfg(feature = "_signing")]
pub mod signing;

/// Signed URL helpers — HMAC-SHA256 with optional expiry.
/// See [`signed_url::sign`] / [`signed_url::verify`].
#[cfg(feature = "signed_url")]
pub mod signed_url;

/// Pluggable secrets backend — [`secrets::Secrets`] trait + [`secrets::EnvSecrets`]
/// + [`secrets::InMemorySecrets`].
#[cfg(feature = "secrets")]
pub mod secrets;

/// The one codec for signed, expiring cookies and tokens (`SealedToken`).
#[cfg(any(feature = "csrf", feature = "passkey", feature = "oauth2"))]
pub mod sealed;

/// Random-string helpers — `get_random_string`,
/// `get_random_token_urlsafe`. CSPRNG-backed, so they suit session IDs,
/// reset tokens and verification codes.
#[cfg(feature = "_rand")]
pub mod random;

/// AEAD sealing shared by `EncryptedString` and sealed tenant secrets.
#[cfg(feature = "_aead")]
pub(crate) mod aead;
