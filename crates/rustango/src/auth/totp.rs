//! TOTP — Time-based One-Time Passwords (RFC 6238) for 2FA.
//!
//! ## Quick start
//!
//! ```
//! use rustango::auth::totp::{otpauth_url, verify, TotpConfig, TotpSecret};
//!
//! // Enrollment: generate a fresh secret, store `to_base32()` on the user row.
//! let secret = TotpSecret::generate();
//! let cfg = TotpConfig::default(); // 30 s steps, 6 digits, 1 step of drift
//!
//! // Show this URL as a QR code; it carries the same digits and period.
//! let url = otpauth_url("MyApp", "alice@example.com", &secret, cfg);
//! assert!(url.contains("digits=6&period=30"));
//!
//! // Verify the code the user typed.
//! let _accepted = verify(&secret, "123456", cfg);
//! ```

/// The shortest secret [`TotpSecret`] accepts: 80 bits.
pub const MIN_SECRET_BYTES: usize = 10;

/// A TOTP shared secret of at least [`MIN_SECRET_BYTES`]. Store
/// [`Self::to_base32`] on the user row.
#[derive(Clone)]
pub struct TotpSecret(Vec<u8>);

/// Redacted: a logged secret is a second factor given away.
impl std::fmt::Debug for TotpSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TotpSecret(<redacted>)")
    }
}

/// A secret shorter than [`MIN_SECRET_BYTES`], refused by
/// `TotpSecret::try_from`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a TOTP secret needs at least {MIN_SECRET_BYTES} bytes, got {len}")]
#[non_exhaustive]
pub struct SecretTooShort {
    /// The length that was refused.
    pub len: usize,
}

impl TryFrom<Vec<u8>> for TotpSecret {
    type Error = SecretTooShort;

    fn try_from(bytes: Vec<u8>) -> Result<Self, SecretTooShort> {
        if bytes.len() < MIN_SECRET_BYTES {
            return Err(SecretTooShort { len: bytes.len() });
        }
        Ok(Self(bytes))
    }
}

impl TotpSecret {
    /// Generate a 20-byte random secret, the RFC 4226 minimum.
    ///
    /// It uses [`rand::rngs::OsRng`], the OS random source, not
    /// `thread_rng`. `thread_rng` is a userspace PRNG and is not
    /// guaranteed to be safe for key material on every platform. The
    /// rest of the framework's crypto code uses `OsRng` too.
    #[must_use]
    pub fn generate() -> Self {
        use rand::rngs::OsRng;
        use rand::RngCore;
        let mut bytes = vec![0u8; 20];
        OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    /// Encode the secret as base32 with no padding. Authenticator
    /// apps all read this format.
    #[must_use]
    pub fn to_base32(&self) -> String {
        base32_encode(&self.0)
    }

    /// The raw secret bytes, for sealing it at rest.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Decode a base32-encoded secret string (with or without padding).
    /// Returns `None` for invalid base32 or a secret under
    /// [`MIN_SECRET_BYTES`], so an empty column can't become a guessable key.
    #[must_use]
    pub fn from_base32(s: &str) -> Option<Self> {
        base32_decode(s).and_then(|b| Self::try_from(b).ok())
    }
}

/// The code shape both sides agree on: step length, digit count, and
/// the steps of clock drift accepted either side of now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TotpConfig {
    /// Seconds per step; `0` is read as `1`.
    pub step: u64,
    /// Digits per code, up to 10.
    pub digits: u32,
    /// Steps before and after now that still verify.
    pub window: i64,
}

impl Default for TotpConfig {
    /// 30-second steps, 6 digits, one step of drift: what authenticator apps expect.
    fn default() -> Self {
        Self {
            step: 30,
            digits: 6,
            window: 1,
        }
    }
}

impl TotpConfig {
    /// Set the step length in seconds.
    #[must_use]
    pub fn with_step(mut self, step: u64) -> Self {
        self.step = step;
        self
    }

    /// Set the number of digits per code.
    #[must_use]
    pub fn with_digits(mut self, digits: u32) -> Self {
        self.digits = digits;
        self
    }

    /// Set the steps of drift accepted either side of now.
    #[must_use]
    pub fn with_window(mut self, window: i64) -> Self {
        self.window = window;
        self
    }
}

/// Generate the TOTP code for `secret` at the current time.
#[must_use]
pub fn generate(secret: &TotpSecret, cfg: TotpConfig) -> String {
    generate_at(secret, crate::core::clock::unix_now_or(0), cfg)
}

/// Generate the TOTP code for `secret` at a specific unix timestamp.
/// Useful for testing.
#[must_use]
pub fn generate_at(secret: &TotpSecret, unix_secs: u64, cfg: TotpConfig) -> String {
    let counter = unix_secs / cfg.step.max(1);
    hotp(&secret.0, counter, cfg.digits)
}

/// Check a code the user typed. It accepts any code from `cfg.window`
/// steps before now to `cfg.window` steps after, to allow clock drift.
#[must_use]
pub fn verify(secret: &TotpSecret, code: &str, cfg: TotpConfig) -> bool {
    matched_step(secret, code, cfg).is_some()
}

/// Verify at a specific unix timestamp — useful for tests.
#[must_use]
pub fn verify_at(secret: &TotpSecret, code: &str, unix_secs: u64, cfg: TotpConfig) -> bool {
    matched_step_at(secret, code, unix_secs, cfg).is_some()
}

/// [`verify`], returning the time step the code matched. A caller that
/// stores it can refuse the same code twice.
#[must_use]
pub fn matched_step(secret: &TotpSecret, code: &str, cfg: TotpConfig) -> Option<u64> {
    // A clock that cannot be read accepts no code.
    let now = crate::core::clock::unix_now().ok()?;
    matched_step_at(secret, code, now, cfg)
}

/// [`matched_step`] at a specific unix timestamp. The latest matching
/// step wins.
#[must_use]
pub fn matched_step_at(
    secret: &TotpSecret,
    code: &str,
    unix_secs: u64,
    cfg: TotpConfig,
) -> Option<u64> {
    let step = cfg.step.max(1) as i64;
    let center = (unix_secs as i64) / step;
    let mut matched = None;
    // Every step is checked, so timing does not reveal which one matched.
    for offset in -cfg.window..=cfg.window {
        let counter: u64 = match (center + offset).try_into() {
            Ok(c) => c,
            Err(_) => continue,
        };
        if crate::crypto::internal::constant_time_compare(
            hotp(&secret.0, counter, cfg.digits).as_bytes(),
            code.as_bytes(),
        ) {
            matched = Some(counter);
        }
    }
    matched
}

/// Build the `otpauth://` URI for a secret, with `cfg`'s digits and
/// period. Show it as a QR code so the user can enrol with one scan.
#[must_use]
pub fn otpauth_url(issuer: &str, account: &str, secret: &TotpSecret, cfg: TotpConfig) -> String {
    let label = format!("{}:{}", url_encode(issuer), url_encode(account));
    format!(
        "otpauth://totp/{label}?secret={}&issuer={}&algorithm=SHA1&digits={}&period={}",
        secret.to_base32(),
        url_encode(issuer),
        cfg.digits,
        cfg.step.max(1),
    )
}

// ------------------------------------------------------------------ HOTP (RFC 4226)

/// HMAC-Based One-Time Password — the building block for TOTP.
fn hotp(secret: &[u8], counter: u64, digits: u32) -> String {
    use hmac::{Hmac, Mac};
    use sha1::Sha1;

    let mut mac = <Hmac<Sha1>>::new_from_slice(secret).expect("HMAC accepts any key");
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();

    // Dynamic truncation per RFC 4226
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let bin_code = ((hash[offset] & 0x7f) as u32) << 24
        | (hash[offset + 1] as u32) << 16
        | (hash[offset + 2] as u32) << 8
        | (hash[offset + 3] as u32);

    // u64: 10^10 overflows u32.
    let modulo = 10u64.pow(digits.min(10));
    let value = u64::from(bin_code) % modulo;
    format!("{:0width$}", value, width = digits as usize)
}

// ------------------------------------------------------------------ Base32

const BASE32_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn base32_encode(input: &[u8]) -> String {
    let mut out = String::new();
    let mut buffer = 0u64;
    let mut bits_left = 0;
    for &b in input {
        buffer = (buffer << 8) | u64::from(b);
        bits_left += 8;
        while bits_left >= 5 {
            bits_left -= 5;
            let idx = ((buffer >> bits_left) & 0x1f) as usize;
            out.push(BASE32_ALPHABET[idx] as char);
        }
    }
    if bits_left > 0 {
        let idx = ((buffer << (5 - bits_left)) & 0x1f) as usize;
        out.push(BASE32_ALPHABET[idx] as char);
    }
    out
}

fn base32_decode(input: &str) -> Option<Vec<u8>> {
    let mut buffer = 0u64;
    let mut bits = 0;
    let mut out = Vec::new();
    for c in input.chars() {
        if c == '=' || c.is_whitespace() {
            continue;
        }
        // Not `as u8`: that reads `Ł` (U+0141) as `A`.
        let upper = u8::try_from(c).ok()?.to_ascii_uppercase();
        let val = BASE32_ALPHABET.iter().position(|&b| b == upper)? as u64;
        buffer = (buffer << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

// ------------------------------------------------------------------ helpers

// The otpauth label and issuer use the RFC 3986 unreserved set, so
// route through the shared `crate::http::url_codec::url_encode`.
use crate::http::url_codec::url_encode;

#[cfg(test)]
mod tests {
    use super::*;

    fn rfc_secret() -> TotpSecret {
        TotpSecret::try_from(b"12345678901234567890".to_vec()).unwrap()
    }

    fn cfg(step: u64, digits: u32, window: i64) -> TotpConfig {
        TotpConfig::default()
            .with_step(step)
            .with_digits(digits)
            .with_window(window)
    }

    #[test]
    fn rfc6238_test_vector_sha1() {
        // RFC 6238 Appendix B test vectors (SHA1, T=59).
        // Secret: ASCII "12345678901234567890" (20 bytes).
        let secret = rfc_secret();
        let code = generate_at(&secret, 59, cfg(30, 8, 1));
        assert_eq!(code, "94287082");
    }

    #[test]
    fn rfc6238_test_vector_t_1111111109() {
        let secret = rfc_secret();
        let code = generate_at(&secret, 1_111_111_109, cfg(30, 8, 1));
        assert_eq!(code, "07081804");
    }

    #[test]
    fn matched_step_names_the_step_the_code_belongs_to() {
        let s = TotpSecret::generate();
        let t = 1_700_000_000;
        let prev = generate_at(&s, t - 30, cfg(30, 6, 1));
        assert_eq!(
            matched_step_at(&s, &prev, t, cfg(30, 6, 1)),
            Some(t / 30 - 1)
        );
        let now = generate_at(&s, t, cfg(30, 6, 1));
        assert_eq!(matched_step_at(&s, &now, t, cfg(30, 6, 1)), Some(t / 30));
        let far = generate_at(&s, t + 90, cfg(30, 6, 1));
        assert_eq!(matched_step_at(&s, &far, t, cfg(30, 6, 1)), None);
    }

    #[test]
    fn ten_digits_do_not_overflow_and_debug_is_redacted() {
        let s = rfc_secret();
        assert_eq!(generate_at(&s, 59, cfg(30, 10, 1)).len(), 10);
        assert_eq!(format!("{s:?}"), "TotpSecret(<redacted>)");
    }

    #[test]
    fn generate_returns_correct_digit_count() {
        let s = TotpSecret::generate();
        for digits in [6, 7, 8] {
            let c = generate(&s, TotpConfig::default().with_digits(digits));
            assert_eq!(c.len(), digits as usize);
            assert!(c.chars().all(|c| c.is_ascii_digit()));
        }
    }

    #[test]
    fn verify_accepts_current_step() {
        let s = rfc_secret();
        let code = generate_at(&s, 100, cfg(30, 6, 1));
        assert!(verify_at(&s, &code, 100, cfg(30, 6, 1)));
    }

    #[test]
    fn verify_accepts_within_window() {
        let s = rfc_secret();
        // Code from 30 seconds ago (one step) — should be accepted with window=1
        let code = generate_at(&s, 100 - 30, cfg(30, 6, 1));
        assert!(verify_at(&s, &code, 100, cfg(30, 6, 1)));
        // One in the future
        let code = generate_at(&s, 100 + 30, cfg(30, 6, 1));
        assert!(verify_at(&s, &code, 100, cfg(30, 6, 1)));
    }

    #[test]
    fn verify_rejects_outside_window() {
        let s = rfc_secret();
        // Code from 5 minutes ago — way outside window=1
        let now = 10_000;
        let code = generate_at(&s, now - 300, cfg(30, 6, 1));
        assert!(!verify_at(&s, &code, now, cfg(30, 6, 1)));
    }

    #[test]
    fn verify_rejects_wrong_code() {
        let s = rfc_secret();
        assert!(!verify_at(&s, "000000", 100, cfg(30, 6, 1)));
    }

    #[test]
    fn base32_roundtrip() {
        let original: Vec<u8> = (0..20).collect();
        let encoded = base32_encode(&original);
        let decoded = base32_decode(&encoded).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn base32_decode_handles_padding_and_whitespace() {
        let original = b"hello world".to_vec();
        let encoded = base32_encode(&original);
        // Add some padding + whitespace to mimic real-world input
        let messy = format!("{} ==", encoded);
        let decoded = base32_decode(&messy).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn base32_decode_invalid_returns_none() {
        assert_eq!(base32_decode("not valid 0189!!"), None);
        assert_eq!(base32_decode("ŁBCDEFGH"), None);
    }

    #[test]
    fn secret_from_base32_roundtrip() {
        let s1 = TotpSecret::generate();
        let encoded = s1.to_base32();
        let s2 = TotpSecret::from_base32(&encoded).unwrap();
        assert_eq!(s1.0, s2.0);
    }

    #[test]
    fn from_base32_refuses_a_short_or_empty_secret() {
        assert!(TotpSecret::from_base32("").is_none());
        // 9 bytes, then 10.
        assert!(TotpSecret::from_base32(&base32_encode(&[7; 9])).is_none());
        assert!(TotpSecret::from_base32(&base32_encode(&[7; 10])).is_some());
    }

    #[test]
    fn otpauth_url_format() {
        let secret = rfc_secret();
        let url = otpauth_url("MyApp", "alice@example.com", &secret, TotpConfig::default());
        assert!(url.starts_with("otpauth://totp/MyApp:alice%40example.com?"));
        assert!(url.contains("secret="));
        assert!(url.contains("issuer=MyApp"));
        assert!(url.contains("digits=6"));
        assert!(url.contains("period=30"));
    }

    #[test]
    fn otpauth_url_carries_the_configured_shape() {
        let url = otpauth_url("A", "b", &rfc_secret(), cfg(60, 8, 1));
        assert!(url.ends_with("&digits=8&period=60"), "{url}");
    }

    #[test]
    fn try_from_refuses_a_secret_under_the_minimum() {
        assert_eq!(
            TotpSecret::try_from(vec![7; MIN_SECRET_BYTES - 1]).unwrap_err(),
            SecretTooShort {
                len: MIN_SECRET_BYTES - 1
            }
        );
        assert!(TotpSecret::try_from(Vec::new()).is_err());
        assert!(TotpSecret::try_from(vec![7; MIN_SECRET_BYTES]).is_ok());
    }

    // ---- pin the RNG quality ----

    #[test]
    fn generate_produces_full_20_byte_secrets() {
        // Catches a change that shortens the secret below the RFC
        // 4226 minimum of 160 bits.
        for _ in 0..16 {
            let s = TotpSecret::generate();
            assert_eq!(s.0.len(), 20, "TOTP secret must be exactly 20 bytes");
        }
    }

    #[test]
    fn generate_produces_unique_secrets() {
        // Each secret holds 160 bits, so a real collision is
        // impossible. A duplicate means the RNG became a constant, a
        // counter, or a badly seeded PRNG.
        use std::collections::HashSet;
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        for _ in 0..64 {
            let s = TotpSecret::generate();
            assert!(seen.insert(s.0), "duplicate TOTP secret — RNG regressed");
        }
    }

    #[test]
    fn generate_does_not_produce_trivial_secrets() {
        // An all-zero, all-0xff or single-value secret is what a
        // broken RNG produces.
        let s = TotpSecret::generate();
        assert!(s.0.iter().any(|&b| b != 0), "all-zero secret");
        assert!(s.0.iter().any(|&b| b != 0xff), "all-ones secret");
        let first = s.0[0];
        assert!(
            s.0.iter().any(|&b| b != first),
            "fixed-byte secret (every byte = {first:#x}) — RNG returns constant"
        );
    }
}
