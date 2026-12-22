//! Minimal JWT — sign, verify, decode. HS256 always; RS256 and ES256
//! with the `jwt-asym` feature, and a JWKS URL with `jwt-jwks`.
//!
//! Use this for plain JWTs: magic-link tokens, service-to-service
//! tokens, or a token you hand to a third party.
//!
//! For refresh tokens, a JTI blocklist and sliding rotation, use
//! [`crate::tenancy::jwt_lifecycle`], which wraps this module but
//! needs the `tenancy` feature.
//!
//! ## Algorithm
//!
//! [`encode`](crate::auth::jwt::encode) / [`decode`](crate::auth::jwt::decode) are HS256:
//! both sides share one secret.
//! With `jwt-asym`, `encode_with_key` / `decode_with_key` sign with a
//! private key and verify with a public one (RS256, ES256), and with
//! `jwt-jwks`, `Jwks` verifies against an identity provider's key set.
//! Each verifier accepts only its own algorithms: the token's `alg`
//! header never picks the key or the check.
//!
//! ## Quick start
//!
//! ```
//! use rustango::auth::jwt::{Claims, encode, decode};
//! use std::time::Duration;
//!
//! let secret = b"thirty-two-bytes-of-shared-secret-mat";
//!
//! let mut claims = Claims::new("user-42")
//!     .ttl(Duration::from_secs(3600))
//!     .issuer("api.example.com");
//! claims.set("role", "admin");
//!
//! let token = encode(&claims, secret).unwrap();
//!
//! let verified = decode(&token, secret).unwrap();
//! assert_eq!(verified.subject(), Some("user-42"));
//! assert_eq!(verified.get::<String>("role").as_deref(), Some("admin"));
//! ```

use std::time::Duration;

#[cfg(feature = "jwt-asym")]
mod asym;
#[cfg(feature = "jwt-asym")]
pub use crate::auth::jwks::Algorithm;
#[cfg(feature = "jwt-jwks")]
pub use asym::Jwks;
#[cfg(feature = "jwt-asym")]
pub use asym::{decode_at_with_key, decode_with_key, encode_with_key, PrivateKey, PublicKey};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Map, Value};
use subtle::ConstantTimeEq;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JwtError {
    #[error("malformed token: expected three base64url segments")]
    Malformed,
    /// The `alg` header is not one this key or verifier accepts.
    #[error("unsupported algorithm: {0}")]
    UnsupportedAlg(String),
    #[error("signature mismatch")]
    BadSignature,
    #[error("token expired (exp={0})")]
    Expired(u64),
    /// No `exp` claim. A token without one never expires, so `decode`
    /// refuses it; mint with `.ttl()` or decode with
    /// [`decode_allowing_no_exp`].
    #[error("token has no exp claim and would never expire")]
    MissingExp,
    #[error("token not yet valid (nbf={0})")]
    NotYetValid(u64),
    #[error("decode error: {0}")]
    Decode(String),
    /// The HMAC key is under 32 bytes: guessable, so it never signs or verifies.
    #[error("HMAC secret must be >= 32 bytes (a shorter key is guessable)")]
    WeakKey,
    /// [`Validation::issuer`] is set and `iss` is missing or another issuer.
    #[error("token issuer is missing or not the expected one")]
    InvalidIssuer,
    /// [`Validation::audience`] is set and `aud` names none of the expected audiences.
    #[error("token audience is missing or not an expected one")]
    InvalidAudience,
    /// No key in the JWKS has the token's `kid` and algorithm.
    #[error("no key matches the token's kid")]
    UnknownKey,
    /// `Jwks` was given a [`Validation`] with no [`Validation::audience`]:
    /// an identity provider signs tokens for every app it serves.
    #[error("a JWKS token must be checked against an audience: set Validation::audience")]
    AudienceRequired,
    /// A PEM key did not parse, or a JWKS could not be fetched or read.
    #[error("key: {0}")]
    Key(String),
}

/// JWT claims. A JSON object, so you can mix the standard claims
/// (`sub`, `exp`, `iat`, `iss`, `aud`, `nbf`, `jti`) with your own.
#[derive(Debug, Clone, Default)]
pub struct Claims {
    inner: Map<String, Value>,
}

impl Claims {
    /// New claims with `sub` set + `iat` set to now.
    #[must_use]
    pub fn new(subject: impl Into<String>) -> Self {
        let mut c = Self::default();
        c.inner.insert("sub".into(), Value::String(subject.into()));
        c.inner.insert(
            "iat".into(),
            Value::from(crate::core::clock::unix_now_or(0)),
        );
        c
    }

    /// Empty claims: no subject, no `iat`. Use it when you want full
    /// control over the payload.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Set an arbitrary claim. Reserved standard names work too.
    pub fn set<T: Serialize>(&mut self, name: impl Into<String>, value: T) {
        if let Ok(v) = serde_json::to_value(value) {
            self.inner.insert(name.into(), v);
        }
    }

    /// Get a typed claim. Returns `None` for missing or wrong-shaped
    /// values.
    pub fn get<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        self.inner.get(name).and_then(|v| T::deserialize(v).ok())
    }

    #[must_use]
    pub fn subject(&self) -> Option<&str> {
        self.inner.get("sub").and_then(Value::as_str)
    }

    #[must_use]
    pub fn issuer(self, iss: impl Into<String>) -> Self {
        let mut c = self;
        c.inner.insert("iss".into(), Value::String(iss.into()));
        c
    }

    #[must_use]
    pub fn audience(self, aud: impl Into<String>) -> Self {
        let mut c = self;
        c.inner.insert("aud".into(), Value::String(aud.into()));
        c
    }

    /// Set both `iat` (now) + `exp` (now + ttl) in one call.
    #[must_use]
    pub fn ttl(self, ttl: Duration) -> Self {
        let mut c = self;
        // A broken clock mints a token that is already expired.
        let now = crate::core::clock::unix_now_or(0);
        c.inner.insert("iat".into(), Value::from(now));
        c.inner
            .insert("exp".into(), Value::from(now + ttl.as_secs()));
        c
    }

    /// Override `exp` to an absolute unix-seconds value.
    #[must_use]
    pub fn expires_at(self, unix_secs: u64) -> Self {
        let mut c = self;
        c.inner.insert("exp".into(), Value::from(unix_secs));
        c
    }

    /// Override `nbf` (not-before) to an absolute unix-seconds value.
    #[must_use]
    pub fn not_before(self, unix_secs: u64) -> Self {
        let mut c = self;
        c.inner.insert("nbf".into(), Value::from(unix_secs));
        c
    }

    /// Set `jti`, the token id. Use it to block a token after one
    /// use, as a magic link does.
    #[must_use]
    pub fn jti(self, jti: impl Into<String>) -> Self {
        let mut c = self;
        c.inner.insert("jti".into(), Value::String(jti.into()));
        c
    }

    /// Claims from your own struct; its field names become the claim names.
    /// The result signs with any key: [`encode`] or `encode_with_key`.
    ///
    /// # Errors
    /// [`JwtError::Decode`] when `claims` is not a JSON object, or when its
    /// `exp`, `nbf` or `iat` is not a number: every verifier would refuse
    /// that token. Skip a `None` with `skip_serializing_if`.
    pub fn from_typed<T: Serialize>(claims: &T) -> Result<Self, JwtError> {
        let value =
            serde_json::to_value(claims).map_err(|e| JwtError::Decode(format!("claims: {e}")))?;
        let Value::Object(inner) = value else {
            return Err(JwtError::Decode("claims are not a JSON object".into()));
        };
        let claims = Self { inner };
        for name in ["exp", "nbf", "iat"] {
            numeric_date(&claims, name, f64::floor)?;
        }
        Ok(claims)
    }

    /// All claims as your own struct. Call it on claims a verifier returned:
    /// this reads them and checks nothing.
    ///
    /// # Errors
    /// [`JwtError::Decode`] when a field is missing or has another type.
    pub fn to_typed<T: DeserializeOwned>(&self) -> Result<T, JwtError> {
        serde_json::from_value(Value::Object(self.inner.clone()))
            .map_err(|e| JwtError::Decode(format!("claims: {e}")))
    }

    /// Claims from a raw JSON object, as the token payload holds them.
    #[must_use]
    #[cfg_attr(not(any(feature = "tenancy", feature = "jwt-asym")), allow(dead_code))]
    pub(crate) fn from_map(inner: Map<String, Value>) -> Self {
        Self { inner }
    }

    /// The raw JSON object.
    #[must_use]
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) fn into_map(self) -> Map<String, Value> {
        self.inner
    }

    fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(&self.inner).unwrap_or_else(|_| b"{}".to_vec())
    }

    fn from_json(json: &[u8]) -> Result<Self, JwtError> {
        let inner: Map<String, Value> =
            serde_json::from_slice(json).map_err(|e| JwtError::Decode(format!("claims: {e}")))?;
        Ok(Self { inner })
    }
}

/// Encode + sign claims as an HS256 JWT. Returns the standard
/// three-part base64url-encoded token: `header.payload.signature`.
///
/// # Errors
/// [`JwtError::Decode`] when `secret.len() < 32`. HMAC itself accepts
/// any key length, but a short key can be guessed, and then anyone
/// can forge a token. So this refuses to sign with one.
pub fn encode(claims: &Claims, secret: &[u8]) -> Result<String, JwtError> {
    check_key_len(secret)?;
    let header = json!({"alg": "HS256", "typ": "JWT"});
    let header_b = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).expect("header serialize"));
    let payload_b = URL_SAFE_NO_PAD.encode(claims.to_json());
    let signing_input = format!("{header_b}.{payload_b}");
    let sig = hmac_sha256(secret, signing_input.as_bytes());
    let sig_b = URL_SAFE_NO_PAD.encode(sig);
    Ok(format!("{signing_input}.{sig_b}"))
}

/// [`encode`] for your own claims struct instead of [`Claims`].
///
/// ```
/// use rustango::auth::jwt::{decode_claims, encode_claims, Validation};
///
/// #[derive(serde::Serialize, serde::Deserialize)]
/// struct Access { sub: String, exp: u64, role: String }
///
/// let secret = b"thirty-two-bytes-of-shared-secret-mat";
/// let mine = Access { sub: "u1".into(), exp: 4_000_000_000, role: "admin".into() };
/// let token = encode_claims(&mine, secret).unwrap();
/// let back: Access = decode_claims(&token, secret, &Validation::new()).unwrap();
/// assert_eq!(back.role, "admin");
/// ```
///
/// # Errors
/// As [`encode`] and [`Claims::from_typed`].
pub fn encode_claims<T: Serialize>(claims: &T, secret: &[u8]) -> Result<String, JwtError> {
    encode(&Claims::from_typed(claims)?, secret)
}

/// [`decode_with`] into your own claims struct. Every check runs first, on
/// the token's claims, so a field the struct leaves out is still checked.
///
/// # Errors
/// As [`decode_with`] and [`Claims::to_typed`].
pub fn decode_claims<T: DeserializeOwned>(
    token: &str,
    secret: &[u8],
    validation: &Validation,
) -> Result<T, JwtError> {
    decode_with(token, secret, validation)?.to_typed()
}

/// Decode + verify an HS256 JWT. Checks signature, `exp`, and `nbf`.
///
/// `exp` is **required**: a token without one never expires, and
/// forgetting `.ttl()` is indistinguishable from meaning to omit it.
/// Use [`decode_allowing_no_exp`] for a deliberate service token.
///
/// It does **not** check `iss` or `aud`, and allows no clock-skew
/// leeway. A valid signature alone does not prove the token was made
/// for your service: use [`decode_with`] and a [`Validation`] for those.
///
/// # Errors
/// See [`JwtError`]. A `secret` under 32 bytes is refused as in [`encode`].
pub fn decode(token: &str, secret: &[u8]) -> Result<Claims, JwtError> {
    decode_at(token, secret, crate::core::clock::unix_now_or(u64::MAX))
}

/// `decode` but with an explicit "current" time. Useful for tests +
/// for systems with clock skew tolerance baked in elsewhere.
///
/// # Errors
/// See [`JwtError`].
pub fn decode_at(token: &str, secret: &[u8], now: u64) -> Result<Claims, JwtError> {
    decode_at_with(token, secret, now, &Validation::new())
}

/// The checks [`decode_with`] runs on top of the signature. The default
/// is what [`decode`] checks: `exp` required, no `iss`/`aud`, no leeway.
///
/// ```
/// use rustango::auth::jwt::{decode_with, encode, Claims, JwtError, Validation};
/// use std::time::Duration;
///
/// let secret = b"thirty-two-bytes-of-shared-secret-mat";
/// let token = encode(
///     &Claims::new("u1").ttl(Duration::from_secs(60)).issuer("auth.example.com").audience("api"),
///     secret,
/// )
/// .unwrap();
/// let check = Validation::new()
///     .issuer("auth.example.com")
///     .audience("api")
///     .leeway(Duration::from_secs(30));
/// assert!(decode_with(&token, secret, &check).is_ok());
/// let other = Validation::new().audience("billing");
/// assert!(matches!(decode_with(&token, secret, &other), Err(JwtError::InvalidAudience)));
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Validation {
    issuer: Option<String>,
    audiences: Vec<String>,
    leeway: Duration,
    require_exp: bool,
    allow_expired: bool,
}

impl Default for Validation {
    fn default() -> Self {
        Self {
            issuer: None,
            audiences: Vec::new(),
            leeway: Duration::ZERO,
            require_exp: true,
            allow_expired: false,
        }
    }
}

impl Validation {
    /// What [`decode`] checks, and nothing more.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Require `iss` to equal `iss`.
    #[must_use]
    pub fn issuer(mut self, iss: impl Into<String>) -> Self {
        self.issuer = Some(iss.into());
        self
    }

    /// Accept `aud`; repeat to accept several. The token's `aud`, a string
    /// or an array, must name at least one of them.
    #[must_use]
    pub fn audience(mut self, aud: impl Into<String>) -> Self {
        self.audiences.push(aud.into());
        self
    }

    /// Clock skew allowed past `exp` and before `nbf`.
    #[must_use]
    pub fn leeway(mut self, leeway: Duration) -> Self {
        self.leeway = leeway;
        self
    }

    /// Accept a token without `exp`, as [`decode_allowing_no_exp`] does.
    #[must_use]
    pub fn allow_no_exp(mut self) -> Self {
        self.require_exp = false;
        self
    }

    /// Accept a token whose `exp` has passed, to read who it was for: a
    /// logout, or a "your link expired" page. **Never sign anyone in with
    /// it.** Signature, algorithm, `nbf`, `iss` and `aud` are still checked,
    /// and a token with no `exp` is still refused.
    #[must_use]
    pub fn allow_expired(mut self) -> Self {
        self.allow_expired = true;
        self
    }

    /// Whether any audience is required.
    #[cfg(feature = "jwt-jwks")]
    pub(crate) fn has_audience(&self) -> bool {
        !self.audiences.is_empty()
    }

    fn check_issuer(&self, claims: &Claims) -> Result<(), JwtError> {
        match &self.issuer {
            Some(want) if claims.inner.get("iss").and_then(Value::as_str) != Some(want) => {
                Err(JwtError::InvalidIssuer)
            }
            _ => Ok(()),
        }
    }

    fn check_audience(&self, claims: &Claims) -> Result<(), JwtError> {
        if self.audiences.is_empty() {
            return Ok(());
        }
        let accepted = |v: &Value| {
            v.as_str()
                .is_some_and(|a| self.audiences.iter().any(|w| w == a))
        };
        let ok = match claims.inner.get("aud") {
            Some(Value::Array(auds)) => auds.iter().any(accepted),
            Some(aud) => accepted(aud),
            None => false,
        };
        if ok {
            Ok(())
        } else {
            Err(JwtError::InvalidAudience)
        }
    }
}

/// [`decode`] with the checks `validation` adds.
///
/// # Errors
/// See [`JwtError`]; [`JwtError::InvalidIssuer`] and
/// [`JwtError::InvalidAudience`] for a token made for someone else.
pub fn decode_with(
    token: &str,
    secret: &[u8],
    validation: &Validation,
) -> Result<Claims, JwtError> {
    decode_at_with(
        token,
        secret,
        crate::core::clock::unix_now_or(u64::MAX),
        validation,
    )
}

/// [`decode_with`] with an explicit "current" time.
///
/// # Errors
/// See [`decode_with`].
pub fn decode_at_with(
    token: &str,
    secret: &[u8],
    now: u64,
    validation: &Validation,
) -> Result<Claims, JwtError> {
    decode_inner(token, secret, now, validation)
}

/// [`decode`] for a token that deliberately has no `exp` — a
/// non-expiring service token. Every other check still runs.
///
/// This is the explicit branch: `decode` refuses such a token, because
/// forgetting `.ttl()` and meaning to omit it look identical once the
/// token is signed.
///
/// # Errors
/// See [`JwtError`].
pub fn decode_allowing_no_exp(token: &str, secret: &[u8]) -> Result<Claims, JwtError> {
    decode_with(token, secret, &Validation::new().allow_no_exp())
}

/// [`decode_allowing_no_exp`] with an explicit "current" time.
///
/// # Errors
/// See [`JwtError`].
pub fn decode_at_allowing_no_exp(token: &str, secret: &[u8], now: u64) -> Result<Claims, JwtError> {
    decode_at_with(token, secret, now, &Validation::new().allow_no_exp())
}

/// The one decode path. Every public wrapper is a [`Validation`], so the
/// signature, time and claim checks cannot drift apart between them.
fn decode_inner(
    token: &str,
    secret: &[u8],
    now: u64,
    validation: &Validation,
) -> Result<Claims, JwtError> {
    check_claims(verify(token, secret)?, now, validation)
}

/// The time and claim checks every verifier runs after the signature.
fn check_claims(claims: Claims, now: u64, validation: &Validation) -> Result<Claims, JwtError> {
    let leeway = validation.leeway.as_secs();

    // A fractional `exp` ends at its whole second, a fractional `nbf` starts at the next.
    if let Some(exp) = numeric_date(&claims, "exp", f64::floor)? {
        if !validation.allow_expired && now > exp.saturating_add(leeway) {
            return Err(JwtError::Expired(exp));
        }
    } else if validation.require_exp {
        // Absent `exp` used to skip the check entirely, so a token
        // minted without `.ttl()` was valid forever.
        return Err(JwtError::MissingExp);
    }
    if let Some(nbf) = numeric_date(&claims, "nbf", f64::ceil)? {
        // u64::MAX is a clock that cannot be read, and proves no `nbf` passed.
        if now == u64::MAX || now.saturating_add(leeway) < nbf {
            return Err(JwtError::NotYetValid(nbf));
        }
    }
    validation.check_issuer(&claims)?;
    validation.check_audience(&claims)?;

    Ok(claims)
}

/// The `iss` and `aud` a deployment's tokens carry: written when it issues
/// one, required when it verifies one.
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TokenIdentity {
    pub(crate) issuer: Option<String>,
    pub(crate) audience: Option<String>,
}

#[cfg(feature = "tenancy")]
impl TokenIdentity {
    /// An empty issuer or audience is no value: it would stamp and demand `""`.
    pub(crate) fn non_empty(v: impl Into<String>) -> Option<String> {
        let v = v.into();
        (!v.is_empty()).then_some(v)
    }

    /// Set `iss`; an empty one leaves it as it was.
    pub(crate) fn set_issuer(&mut self, iss: impl Into<String>) {
        if let Some(v) = Self::non_empty(iss) {
            self.issuer = Some(v);
        }
    }

    /// Set `aud`; an empty one leaves it as it was.
    pub(crate) fn set_audience(&mut self, aud: impl Into<String>) {
        if let Some(v) = Self::non_empty(aud) {
            self.audience = Some(v);
        }
    }

    /// Write the configured `iss` and `aud` into `claims`, over any custom ones.
    pub(crate) fn stamp(&self, claims: &mut Map<String, Value>) {
        if let Some(iss) = &self.issuer {
            claims.insert("iss".into(), Value::from(iss.as_str()));
        }
        if let Some(aud) = &self.audience {
            claims.insert("aud".into(), Value::from(aud.as_str()));
        }
    }

    /// [`verify`], then the configured `iss` and `aud`.
    pub(crate) fn verify(&self, token: &str, secret: &[u8]) -> Result<Claims, JwtError> {
        let claims = verify(token, secret)?;
        let mut want = Validation::new();
        want.issuer.clone_from(&self.issuer);
        want.audiences.extend(self.audience.clone());
        want.check_issuer(&claims)?;
        want.check_audience(&claims)?;
        Ok(claims)
    }
}

/// Shape, key length, HS256 signature and header, nothing about time: the
/// one verify step every HS256 token in the crate goes through.
pub(crate) fn verify(token: &str, secret: &[u8]) -> Result<Claims, JwtError> {
    // A verifier with a short or empty key accepts tokens anyone can sign.
    check_key_len(secret)?;
    let mut it = token.split('.');
    let header_b = it.next().ok_or(JwtError::Malformed)?;
    let payload_b = it.next().ok_or(JwtError::Malformed)?;
    let sig_b = it.next().ok_or(JwtError::Malformed)?;
    if it.next().is_some() {
        return Err(JwtError::Malformed);
    }

    // Verify signature first (fail-fast before decoding).
    let signing_input = format!("{header_b}.{payload_b}");
    let expected = hmac_sha256(secret, signing_input.as_bytes());
    let provided = URL_SAFE_NO_PAD
        .decode(sig_b.as_bytes())
        .map_err(|_| JwtError::BadSignature)?;
    if expected.ct_eq(&provided).unwrap_u8() == 0 {
        return Err(JwtError::BadSignature);
    }

    // Decode header — sanity check the algorithm.
    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b.as_bytes())
        .map_err(|e| JwtError::Decode(format!("header b64: {e}")))?;
    let header: Value = serde_json::from_slice(&header_bytes)
        .map_err(|e| JwtError::Decode(format!("header json: {e}")))?;
    let alg = header.get("alg").and_then(Value::as_str).unwrap_or("");
    if alg != "HS256" {
        return Err(JwtError::UnsupportedAlg(alg.to_owned()));
    }

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b.as_bytes())
        .map_err(|e| JwtError::Decode(format!("payload b64: {e}")))?;
    Claims::from_json(&payload_bytes)
}

/// A NumericDate claim, integer or not (RFC 7519 allows a fraction);
/// `round` picks the safe whole second. A present non-number is refused,
/// never read as absent.
fn numeric_date(
    claims: &Claims,
    name: &str,
    round: fn(f64) -> f64,
) -> Result<Option<u64>, JwtError> {
    let Some(v) = claims.inner.get(name) else {
        return Ok(None);
    };
    if let Some(n) = v.as_u64() {
        return Ok(Some(n));
    }
    match v.as_f64().map(round) {
        // Saturates past u64::MAX, which no clock reaches.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(f) if f >= 0.0 => Ok(Some(f as u64)),
        _ => Err(JwtError::Decode(format!("`{name}` is not a NumericDate"))),
    }
}

/// Read a token without checking its signature or its `exp`/`nbf`.
/// Use it to find which key signed a token during key rotation, then
/// call [`decode`] with that secret.
///
/// **Never use the result for authorization.** Nothing here proves
/// the token is genuine.
///
/// # Errors
/// See [`JwtError`].
pub fn decode_unverified(token: &str) -> Result<Claims, JwtError> {
    let mut it = token.split('.');
    let _header = it.next().ok_or(JwtError::Malformed)?;
    let payload_b = it.next().ok_or(JwtError::Malformed)?;
    let _sig = it.next().ok_or(JwtError::Malformed)?;
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b.as_bytes())
        .map_err(|e| JwtError::Decode(format!("payload b64: {e}")))?;
    Claims::from_json(&payload_bytes)
}

/// The one key-length rule, for signing and verifying alike.
fn check_key_len(secret: &[u8]) -> Result<(), JwtError> {
    if secret.len() < 32 {
        return Err(JwtError::WeakKey);
    }
    Ok(())
}

// HMAC-SHA256 lives in `crate::crypto::internal`, shared by every caller.
use crate::crypto::internal::hmac_sha256;

#[cfg(test)]
mod tests {
    use super::*;

    fn now_secs() -> u64 {
        crate::core::clock::unix_now().unwrap()
    }

    /// A clock that cannot be read rejects every expiring token.
    #[test]
    fn a_broken_clock_rejects_an_unexpired_token() {
        let token = encode(&Claims::new("x").ttl(Duration::from_secs(3600)), SECRET).unwrap();
        assert!(decode(&token, SECRET).is_ok());
        let refused = crate::core::clock::with_broken_clock(|| decode(&token, SECRET));
        assert!(matches!(refused, Err(JwtError::Expired(_))), "{refused:?}");
    }

    const SECRET: &[u8] = b"test-shared-secret-32-byte-string";

    #[test]
    fn round_trip_encode_decode() {
        let mut c = Claims::new("user-42").ttl(Duration::from_secs(3600));
        c.set("role", "admin");
        c.set("count", 7_i64);
        let token = encode(&c, SECRET).unwrap();
        let v = decode(&token, SECRET).unwrap();
        assert_eq!(v.subject(), Some("user-42"));
        assert_eq!(v.get::<String>("role").as_deref(), Some("admin"));
        assert_eq!(v.get::<i64>("count"), Some(7));
    }

    #[test]
    fn empty_secret_rejected() {
        let c = Claims::new("x");
        assert!(matches!(encode(&c, b""), Err(JwtError::WeakKey)));
    }

    #[test]
    fn short_secret_rejected() {
        // A key under 32 bytes is guessable, so `encode` must refuse
        // it, not only an empty one.
        let c = Claims::new("x");
        assert!(matches!(
            encode(&c, b"only-31-bytes-not-enough-yikes!"),
            Err(JwtError::WeakKey)
        ));
        // 32 bytes is accepted.
        assert!(encode(&c, b"exactly-thirty-two-bytes-of-key!").is_ok());
    }

    #[test]
    fn token_format_is_three_segments() {
        let c = Claims::new("x");
        let t = encode(&c, SECRET).unwrap();
        assert_eq!(t.matches('.').count(), 2);
    }

    #[test]
    fn wrong_secret_fails_signature_check() {
        let c = Claims::new("x");
        let t = encode(&c, SECRET).unwrap();
        let err = decode(&t, b"wrong-secret-bytes-but-long-enough").unwrap_err();
        assert!(matches!(err, JwtError::BadSignature));
    }

    /// A fractional `exp` / `nbf` is a NumericDate, not a missing claim;
    /// a present non-number is refused.
    #[test]
    fn fractional_and_non_numeric_time_claims() {
        let token = |exp: serde_json::Value, nbf: Option<serde_json::Value>| {
            let mut c = Claims::new("u");
            c.set("exp", exp);
            if let Some(nbf) = nbf {
                c.set("nbf", nbf);
            }
            encode(&c, SECRET).unwrap()
        };
        let expired = token(serde_json::json!(1000.5), None);
        assert!(matches!(
            decode_at(&expired, SECRET, 2000),
            Err(JwtError::Expired(1000))
        ));
        assert!(matches!(
            decode_at_allowing_no_exp(&expired, SECRET, 2000),
            Err(JwtError::Expired(1000))
        ));
        assert!(decode_at(&expired, SECRET, 1000).is_ok());

        let early = token(
            serde_json::json!(9_999_999_999_u64),
            Some(serde_json::json!(5000.5)),
        );
        assert!(matches!(
            decode_at(&early, SECRET, 5000),
            Err(JwtError::NotYetValid(5001))
        ));
        assert!(decode_at(&early, SECRET, 5001).is_ok());

        for bad in [
            serde_json::json!("1000"),
            serde_json::json!(null),
            serde_json::json!(-5),
        ] {
            let t = token(bad.clone(), None);
            assert!(
                matches!(
                    decode_at_allowing_no_exp(&t, SECRET, 0),
                    Err(JwtError::Decode(_))
                ),
                "exp={bad}"
            );
        }
    }

    /// A token signed with a short key, as anyone could make one.
    fn forged(secret: &[u8]) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(br#"{"sub":"admin","exp":99999999999}"#);
        let input = format!("{header}.{payload}");
        let sig = URL_SAFE_NO_PAD.encode(hmac_sha256(secret, input.as_bytes()));
        format!("{input}.{sig}")
    }

    /// A verifier whose key read as empty must not accept a token
    /// signed with that empty key.
    #[test]
    fn decode_refuses_short_keys_like_encode() {
        for key in [&b""[..], b"only-31-bytes-not-enough-yikes!"] {
            let t = forged(key);
            assert!(matches!(decode(&t, key), Err(JwtError::WeakKey)), "{key:?}");
            assert!(matches!(decode_at(&t, key, 0), Err(JwtError::WeakKey)));
            assert!(matches!(
                decode_allowing_no_exp(&t, key),
                Err(JwtError::WeakKey)
            ));
        }
        let key = b"exactly-thirty-two-bytes-of-key!";
        assert!(decode(&forged(key), key).is_ok());
    }

    #[test]
    fn payload_tampering_fails_signature_check() {
        let c = Claims::new("alice");
        let t = encode(&c, SECRET).unwrap();
        // Swap the payload segment for one that decodes to {"sub":"bob"}
        let parts: Vec<&str> = t.split('.').collect();
        let evil_payload = URL_SAFE_NO_PAD.encode(b"{\"sub\":\"bob\"}");
        let tampered = format!("{}.{}.{}", parts[0], evil_payload, parts[2]);
        assert!(matches!(
            decode(&tampered, SECRET),
            Err(JwtError::BadSignature)
        ));
    }

    #[test]
    fn malformed_token_rejected() {
        assert!(matches!(
            decode("only.two", SECRET),
            Err(JwtError::Malformed)
        ));
        assert!(matches!(
            decode("a.b.c.d", SECRET),
            Err(JwtError::Malformed)
        ));
    }

    #[test]
    fn expired_token_rejected_at_decode_time() {
        let c = Claims::new("x").expires_at(now_secs() - 100);
        let t = encode(&c, SECRET).unwrap();
        let err = decode(&t, SECRET).unwrap_err();
        assert!(matches!(err, JwtError::Expired(_)));
    }

    /// A token minted without `.ttl()` carries no `exp`, and the old
    /// `if let Some(exp)` skipped the check entirely — so it was valid
    /// forever. `decode` now refuses it.
    #[test]
    fn a_token_with_no_exp_is_refused() {
        let t = encode(&Claims::new("forever"), SECRET).unwrap();
        assert!(
            matches!(decode(&t, SECRET), Err(JwtError::MissingExp)),
            "a token with no exp never expires and must not decode"
        );
        // Far-future `now`: still refused, because the problem is the
        // absent claim, not the clock.
        assert!(matches!(
            decode_at(&t, SECRET, u64::MAX),
            Err(JwtError::MissingExp)
        ));
    }

    /// The deliberate non-expiring service token stays reachable, but
    /// only by asking for it.
    #[test]
    fn the_no_exp_opt_out_still_decodes_and_still_checks_everything_else() {
        let t = encode(&Claims::new("service"), SECRET).unwrap();
        let v = decode_allowing_no_exp(&t, SECRET).expect("opt-out decodes");
        assert_eq!(v.subject(), Some("service"));

        // Opting out of `exp` does not opt out of the signature.
        assert!(matches!(
            decode_allowing_no_exp(&t, b"wrong-secret-bytes-but-long-enough"),
            Err(JwtError::BadSignature)
        ));
        // …nor of `nbf`.
        let future = encode(
            &Claims::new("service").not_before(now_secs() + 3600),
            SECRET,
        )
        .unwrap();
        assert!(matches!(
            decode_allowing_no_exp(&future, SECRET),
            Err(JwtError::NotYetValid(_))
        ));
    }

    #[test]
    fn ttl_helper_sets_iat_and_exp() {
        let c = Claims::new("x").ttl(Duration::from_secs(3600));
        assert!(c.get::<u64>("iat").is_some());
        let exp = c.get::<u64>("exp").unwrap();
        assert!(exp > now_secs(), "exp must be in the future");
    }

    #[test]
    fn not_before_rejected_when_future() {
        // Carries an `exp` so the rejection is `nbf`, not the missing
        // expiry — otherwise this passes without exercising `nbf`.
        let c = Claims::new("x")
            .ttl(Duration::from_secs(7200))
            .not_before(now_secs() + 3600);
        let t = encode(&c, SECRET).unwrap();
        assert!(matches!(decode(&t, SECRET), Err(JwtError::NotYetValid(_))));
    }

    #[test]
    fn decode_at_specific_time_lets_us_test_clock_window() {
        let c = Claims::new("x").expires_at(1000);
        let t = encode(&c, SECRET).unwrap();
        // Decode AT t=500 — token still valid.
        let v = decode_at(&t, SECRET, 500).unwrap();
        assert_eq!(v.subject(), Some("x"));
        // Decode AT t=2000 — token expired.
        assert!(matches!(
            decode_at(&t, SECRET, 2000),
            Err(JwtError::Expired(1000))
        ));
    }

    #[test]
    fn alg_other_than_hs256_rejected() {
        // Hand-build a token with alg=none (the classic JWT footgun).
        let header = URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\",\"typ\":\"JWT\"}");
        let payload = URL_SAFE_NO_PAD.encode(b"{\"sub\":\"x\"}");
        let signing_input = format!("{header}.{payload}");
        // Sign it with the right secret so the signature WOULD check out
        // — and verify we still reject because of alg.
        let sig = URL_SAFE_NO_PAD.encode(hmac_sha256(SECRET, signing_input.as_bytes()));
        let token = format!("{signing_input}.{sig}");
        let err = decode(&token, SECRET).unwrap_err();
        assert!(matches!(err, JwtError::UnsupportedAlg(_)));
    }

    #[test]
    fn issuer_audience_jti_round_trip() {
        let c = Claims::new("x")
            .ttl(Duration::from_secs(3600))
            .issuer("api.example.com")
            .audience("client.example.com")
            .jti("token-1");
        let t = encode(&c, SECRET).unwrap();
        let v = decode(&t, SECRET).unwrap();
        assert_eq!(v.get::<String>("iss").as_deref(), Some("api.example.com"));
        assert_eq!(
            v.get::<String>("aud").as_deref(),
            Some("client.example.com")
        );
        assert_eq!(v.get::<String>("jti").as_deref(), Some("token-1"));
    }

    #[test]
    fn decode_unverified_skips_signature_and_exp() {
        let c = Claims::new("x").expires_at(now_secs() - 100);
        let t = encode(&c, SECRET).unwrap();
        // decode() rejects (expired); decode_unverified() reads it.
        assert!(decode(&t, SECRET).is_err());
        let v = decode_unverified(&t).unwrap();
        assert_eq!(v.subject(), Some("x"));
    }

    #[test]
    fn empty_claims_round_trip_when_no_sub() {
        // `Claims::empty()` sets nothing at all, so it needs an
        // explicit expiry to reach `decode` now.
        let c = Claims::empty().ttl(Duration::from_secs(3600));
        let t = encode(&c, SECRET).unwrap();
        let v = decode(&t, SECRET).unwrap();
        assert_eq!(v.subject(), None);
    }
}
