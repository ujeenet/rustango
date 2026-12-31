//! RS256 / ES256 / EdDSA: verify with a public key or a JWKS, sign with a private key.
//!
//! Every verifier pins its algorithms: a token whose `alg` header is not
//! one of them is refused before any signature check, so `none` and an
//! HS256 token made with a public key as its HMAC secret never verify.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ring::rand::SystemRandom;
use ring::signature::{self as s, KeyPair as _};
use serde_json::json;

use super::{check_claims, Claims, JwtError, Validation};
use crate::auth::jwks::{self, Algorithm, JwsError, Key};

impl From<JwsError> for JwtError {
    fn from(e: JwsError) -> Self {
        match e {
            JwsError::Shape => Self::Malformed,
            JwsError::Malformed(what) => Self::Decode(what.to_owned()),
            JwsError::Algorithm(a) => Self::UnsupportedAlg(a),
            JwsError::UnknownKey => Self::UnknownKey,
            JwsError::BadSignature => Self::BadSignature,
            JwsError::Keys(e) => Self::Key(e),
        }
    }
}

/// The one algorithm check: `alg` must be one the verifier was given.
fn pinned(alg: Algorithm, accepted: &[Algorithm]) -> Result<(), JwtError> {
    if accepted.contains(&alg) {
        Ok(())
    } else {
        Err(JwtError::UnsupportedAlg(alg.name().to_owned()))
    }
}

/// A public key that verifies RS256 (RSA, 2048 bits or more), ES256
/// (P-256) or EdDSA (Ed25519) tokens. The key's type fixes its one algorithm.
#[derive(Debug, Clone)]
pub struct PublicKey(Key);

impl PublicKey {
    /// Read a PEM public key: `PUBLIC KEY` (SPKI, RSA, P-256 or Ed25519) or
    /// `RSA PUBLIC KEY` (PKCS#1).
    ///
    /// # Errors
    /// [`JwtError::Key`] for another key type, a bad PEM or an RSA key
    /// under 2048 bits.
    pub fn from_pem(pem: &str) -> Result<Self, JwtError> {
        let key = jwks::public_key_from_pem(pem).ok_or_else(|| {
            JwtError::Key("not an RSA, P-256 or Ed25519 public key in PEM".into())
        })?;
        if key.rsa_bits().is_some_and(|bits| bits < 2048) {
            return Err(JwtError::Key("RSA key under 2048 bits".into()));
        }
        Ok(Self(key))
    }

    /// The one algorithm this key verifies.
    #[must_use]
    pub fn algorithm(&self) -> Algorithm {
        self.0.alg()
    }
}

enum Pair {
    Rsa(s::RsaKeyPair),
    Ec(s::EcdsaKeyPair),
    Ed(s::Ed25519KeyPair),
}

/// A private key that signs RS256, ES256 or EdDSA tokens.
pub struct PrivateKey {
    pair: Pair,
    kid: Option<String>,
}

impl std::fmt::Debug for PrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrivateKey")
            .field("alg", &self.algorithm())
            .field("kid", &self.kid)
            .finish_non_exhaustive()
    }
}

impl PrivateKey {
    /// Read a PEM private key: `PRIVATE KEY` (PKCS#8, RSA, P-256 or Ed25519) or
    /// `RSA PRIVATE KEY` (PKCS#1). Convert a SEC1 `EC PRIVATE KEY` with
    /// `openssl pkcs8 -topk8 -nocrypt`.
    ///
    /// # Errors
    /// [`JwtError::Key`] when the key does not parse.
    pub fn from_pem(pem: &str) -> Result<Self, JwtError> {
        let bad = |why: &str| JwtError::Key(why.to_owned());
        let (label, der) = jwks::pem_decode(pem).ok_or_else(|| bad("not a PEM private key"))?;
        let pair =
            match label.as_str() {
                "PRIVATE KEY" => {
                    if let Ok(rsa) = s::RsaKeyPair::from_pkcs8(&der) {
                        Pair::Rsa(rsa)
                    } else if let Ok(ec) = s::EcdsaKeyPair::from_pkcs8(
                        &s::ECDSA_P256_SHA256_FIXED_SIGNING,
                        &der,
                        &SystemRandom::new(),
                    ) {
                        Pair::Ec(ec)
                    } else {
                        // openssl writes v1 PKCS#8, without the public key.
                        Pair::Ed(s::Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).map_err(
                            |_| bad("PKCS#8 key is not RSA (2048-4096 bits), P-256 or Ed25519"),
                        )?)
                    }
                }
                "RSA PRIVATE KEY" => Pair::Rsa(
                    s::RsaKeyPair::from_der(&der).map_err(|_| bad("RSA key does not parse"))?,
                ),
                "EC PRIVATE KEY" => {
                    return Err(bad(
                        "SEC1 EC key: convert it with `openssl pkcs8 -topk8 -nocrypt`",
                    ))
                }
                _ => return Err(bad("not a PEM private key")),
            };
        Ok(Self { pair, kid: None })
    }

    /// Write `kid` into every token's header, so a JWKS verifier can pick the key.
    #[must_use]
    pub fn kid(mut self, kid: impl Into<String>) -> Self {
        self.kid = Some(kid.into());
        self
    }

    /// The algorithm this key signs with.
    #[must_use]
    pub fn algorithm(&self) -> Algorithm {
        match self.pair {
            Pair::Rsa(_) => Algorithm::Rs256,
            Pair::Ec(_) => Algorithm::Es256,
            Pair::Ed(_) => Algorithm::EdDsa,
        }
    }

    fn sign(&self, input: &[u8]) -> Result<Vec<u8>, JwtError> {
        let rng = SystemRandom::new();
        let failed = |_| JwtError::Key("signing failed".into());
        match &self.pair {
            Pair::Rsa(pair) => {
                let mut sig = vec![0; pair.public().modulus_len()];
                pair.sign(&s::RSA_PKCS1_SHA256, &rng, input, &mut sig)
                    .map_err(failed)?;
                Ok(sig)
            }
            Pair::Ec(pair) => Ok(pair.sign(&rng, input).map_err(failed)?.as_ref().to_vec()),
            Pair::Ed(pair) => Ok(pair.sign(input).as_ref().to_vec()),
        }
    }

    /// The matching public key.
    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        PublicKey(match &self.pair {
            Pair::Rsa(pair) => {
                let c: s::RsaPublicKeyComponents<Vec<u8>> = pair.public().into();
                Key::rsa(&c.n, &c.e)
            }
            Pair::Ec(pair) => jwks::p256_key(pair.public_key().as_ref())
                .expect("a P-256 public key is an uncompressed point"),
            Pair::Ed(pair) => jwks::ed25519_key(pair.public_key().as_ref())
                .expect("an Ed25519 public key is 32 bytes"),
        })
    }
}

/// Sign `claims` with `key`: RS256, ES256 or EdDSA by the key's type.
///
/// # Errors
/// [`JwtError::Key`] if the signer fails.
pub fn encode_with_key(claims: &Claims, key: &PrivateKey) -> Result<String, JwtError> {
    let mut header = json!({"alg": key.algorithm().name(), "typ": "JWT"});
    if let Some(kid) = &key.kid {
        header["kid"] = kid.as_str().into();
    }
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_json())
    );
    let sig = key.sign(input.as_bytes())?;
    Ok(format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

/// Verify `token` with `key`, then run the `validation` checks.
///
/// The token's `alg` must be the key's own; anything else, `none` and
/// HS256 included, is [`JwtError::UnsupportedAlg`].
///
/// # Errors
/// See [`JwtError`].
pub fn decode_with_key(
    token: &str,
    key: &PublicKey,
    validation: &Validation,
) -> Result<Claims, JwtError> {
    decode_at_with_key(
        token,
        key,
        crate::core::clock::unix_now_or(u64::MAX),
        validation,
    )
}

/// [`decode_with_key`] with an explicit "current" time.
///
/// # Errors
/// See [`decode_with_key`].
pub fn decode_at_with_key(
    token: &str,
    key: &PublicKey,
    now: u64,
    validation: &Validation,
) -> Result<Claims, JwtError> {
    let jws = jwks::split(token)?;
    pinned(jws.alg, &[key.algorithm()])?;
    if !key.0.verifies(jws.input, &jws.sig) {
        return Err(JwtError::BadSignature);
    }
    check_claims(Claims::from_map(jws.claims), now, validation)
}

#[cfg(feature = "jwt-jwks")]
pub use remote::Jwks;

#[cfg(feature = "jwt-jwks")]
mod remote {
    use std::time::Duration;

    use super::{check_claims, jwks, pinned, Algorithm, Claims, JwtError, Validation};
    use crate::http::outbound::{self, TargetPolicy};

    const BODY_MAX: usize = 1 << 20;
    const TIMEOUT: Duration = Duration::from_secs(15);

    /// Verifies RS256 / ES256 / EdDSA tokens against the JWKS at a URL, such as an
    /// identity provider's `jwks_uri`.
    ///
    /// The set is cached for its `max-age` (5 minutes to a day, an hour
    /// without one) and refetched at most once a minute when a token names
    /// a `kid` it lacks. Private hosts are refused unless listed in
    /// `RUSTANGO_OUTBOUND_ALLOW`.
    ///
    /// The [`Validation`] must name an audience: the provider signs tokens
    /// for all its apps. Set the issuer too. On a tenant route, also check
    /// the token's tenant claim against the routed `TenantSlug` before you
    /// trust it.
    #[derive(Debug, Clone)]
    pub struct Jwks {
        url: String,
        algorithms: Vec<Algorithm>,
        egress: TargetPolicy,
    }

    impl Jwks {
        /// The key set at `url`; RS256, ES256 and EdDSA tokens are accepted.
        /// `RUSTANGO_OUTBOUND_ALLOW` is read here, once.
        #[must_use]
        pub fn new(url: impl Into<String>) -> Self {
            Self {
                url: url.into(),
                algorithms: vec![Algorithm::Rs256, Algorithm::Es256, Algorithm::EdDsa],
                egress: TargetPolicy::from_env(),
            }
        }

        /// Accept only these algorithms.
        #[must_use]
        pub fn algorithms(mut self, accepted: impl IntoIterator<Item = Algorithm>) -> Self {
            self.algorithms = accepted.into_iter().collect();
            self
        }

        #[cfg(test)]
        pub(crate) fn with_egress(mut self, policy: TargetPolicy) -> Self {
            self.egress = policy;
            self
        }

        /// Verify `token` with the set's key for its `kid`, then run the
        /// `validation` checks.
        ///
        /// # Errors
        /// See [`JwtError`]; [`JwtError::AudienceRequired`] when `validation`
        /// names no audience, [`JwtError::UnknownKey`] when no key matches,
        /// [`JwtError::Key`] when the set cannot be fetched.
        pub async fn decode(
            &self,
            token: &str,
            validation: &Validation,
        ) -> Result<Claims, JwtError> {
            self.decode_at(token, crate::core::clock::unix_now_or(u64::MAX), validation)
                .await
        }

        /// [`Jwks::decode`] with an explicit "current" time.
        ///
        /// # Errors
        /// See [`Jwks::decode`].
        pub async fn decode_at(
            &self,
            token: &str,
            now: u64,
            validation: &Validation,
        ) -> Result<Claims, JwtError> {
            if !validation.has_audience() {
                return Err(JwtError::AudienceRequired);
            }
            let jws = jwks::split(token)?;
            // Before any fetch: a refused algorithm costs no request.
            pinned(jws.alg, &self.algorithms)?;
            let set = jwks::key_set(
                &self.url,
                self.egress.clone(),
                false,
                jws.kid.as_deref(),
                || fetch(&self.url, &self.egress),
            )
            .await?;
            jwks::check_signature(&set, &jws)?;
            check_claims(Claims::from_map(jws.claims), now, validation)
        }
    }

    /// GET `url` under `policy`: the capped body and its `max-age`.
    async fn fetch(url: &str, policy: &TargetPolicy) -> Result<(Vec<u8>, Option<u64>), String> {
        let target = outbound::shared(policy.clone())
            .map_err(|e| e.to_string())?
            .check(url)
            .await
            .map_err(|e| e.to_string())?;
        let resp = target
            .request(reqwest::Method::GET)
            .timeout(TIMEOUT)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(crate::http::reqwest::chain_without_url)?;
        if !resp.status().is_success() {
            return Err(format!("JWKS answered HTTP {}", resp.status().as_u16()));
        }
        let max_age = outbound::max_age(resp.headers());
        let body = crate::http::reqwest::capped_body(resp, BODY_MAX)
            .await
            .map_err(|e| e.to_string())?;
        Ok((body, max_age))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::internal::hmac_sha256;

    const RSA_PUB: &str = include_str!("testdata/rsa_pub.pem");
    const EC_PUB: &str = include_str!("testdata/ec_pub.pem");
    /// Signed by `openssl dgst -sha256 -sign` with the fixture keys; `exp` 4000000000.
    const OPENSSL_RS256: &str = include_str!("testdata/openssl_rs256.jwt");
    const OPENSSL_ES256: &str = include_str!("testdata/openssl_es256.jwt");
    const ED_PUB: &str = include_str!("testdata/ed25519_pub.pem");
    /// Signed by `openssl pkeyutl -sign -rawin` with the Ed25519 fixture key.
    const OPENSSL_EDDSA: &str = include_str!("testdata/openssl_eddsa.jwt");
    const NOW: u64 = 1_800_000_000;

    fn pem(label: &str, der: &[u8]) -> String {
        use base64::engine::general_purpose::STANDARD;
        let b = STANDARD.encode(der);
        let lines: Vec<&str> = b
            .as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        format!(
            "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
            lines.join("\n")
        )
    }

    fn rsa() -> PrivateKey {
        PrivateKey::from_pem(&pem(
            "PRIVATE KEY",
            include_bytes!("testdata/rsa_pkcs8.der"),
        ))
        .unwrap()
    }

    fn ec() -> PrivateKey {
        PrivateKey::from_pem(&pem("PRIVATE KEY", include_bytes!("testdata/ec_pkcs8.der"))).unwrap()
    }

    /// The openssl-made Ed25519 key, a v1 PKCS#8 without its public key.
    fn ed() -> PrivateKey {
        PrivateKey::from_pem(&pem(
            "PRIVATE KEY",
            include_bytes!("testdata/ed25519_pkcs8.der"),
        ))
        .unwrap()
    }

    /// An Ed25519 key made per run.
    fn fresh_ed() -> PrivateKey {
        let doc = s::Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        PrivateKey::from_pem(&pem("PRIVATE KEY", doc.as_ref())).unwrap()
    }

    /// A P-256 key made per run.
    fn fresh_ec() -> PrivateKey {
        let doc = s::EcdsaKeyPair::generate_pkcs8(
            &s::ECDSA_P256_SHA256_FIXED_SIGNING,
            &SystemRandom::new(),
        )
        .unwrap();
        PrivateKey::from_pem(&pem("PRIVATE KEY", doc.as_ref())).unwrap()
    }

    /// The SSO suite's fixed RSA key, a PKCS#1 `RSA PRIVATE KEY`.
    const OTHER_RSA_DER: &[u8] = include_bytes!("../sso/policy/testdata/rsa_test_key.der");

    fn claims() -> Claims {
        Claims::new("u1")
            .expires_at(NOW + 300)
            .issuer("https://idp.test")
            .audience("api")
    }

    /// A token with this header and payload, signed by `key` over them as given.
    fn forge(header: &str, key: &PrivateKey) -> String {
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header),
            URL_SAFE_NO_PAD.encode(claims().to_json())
        );
        format!(
            "{input}.{}",
            URL_SAFE_NO_PAD.encode(key.sign(input.as_bytes()).unwrap())
        )
    }

    /// Keys and tokens made by openssl read and verify: the PEM and DER
    /// parsing is not only checked against itself.
    #[test]
    fn openssl_keys_and_tokens_verify() {
        let check = Validation::new().issuer("https://idp.test").audience("api");
        for (pub_pem, token, alg) in [
            (RSA_PUB, OPENSSL_RS256, Algorithm::Rs256),
            (EC_PUB, OPENSSL_ES256, Algorithm::Es256),
            (ED_PUB, OPENSSL_EDDSA, Algorithm::EdDsa),
        ] {
            let key = PublicKey::from_pem(pub_pem).unwrap();
            assert_eq!(key.algorithm(), alg);
            let got = decode_at_with_key(token.trim(), &key, NOW, &check).unwrap();
            assert_eq!(got.subject(), Some("openssl"));
            assert!(matches!(
                decode_at_with_key(
                    token.trim(),
                    &key,
                    NOW,
                    &Validation::new().audience("other")
                ),
                Err(JwtError::InvalidAudience)
            ));
        }
    }

    #[test]
    fn rs256_and_es256_round_trip() {
        let check = Validation::new().issuer("https://idp.test").audience("api");
        for (private, public, alg) in [
            (rsa(), RSA_PUB, "RS256"),
            (ec(), EC_PUB, "ES256"),
            (ed(), ED_PUB, "EdDSA"),
        ] {
            let token = encode_with_key(&claims(), &private.kid("k1")).unwrap();
            let header: serde_json::Value = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(token.split('.').next().unwrap())
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                (header["alg"].as_str(), header["kid"].as_str()),
                (Some(alg), Some("k1"))
            );
            let key = PublicKey::from_pem(public).unwrap();
            assert_eq!(
                decode_at_with_key(&token, &key, NOW, &check)
                    .unwrap()
                    .subject(),
                Some("u1")
            );
            assert!(matches!(
                decode_at_with_key(&token, &key, NOW + 301, &check),
                Err(JwtError::Expired(_))
            ));
        }
        // PKCS#1 private and public keys, and `public_key()`.
        let pair = s::RsaKeyPair::from_der(OTHER_RSA_DER).unwrap();
        let other = PrivateKey::from_pem(&pem("RSA PRIVATE KEY", OTHER_RSA_DER)).unwrap();
        let token = encode_with_key(&claims(), &other).unwrap();
        let pkcs1 = PublicKey::from_pem(&pem("RSA PUBLIC KEY", pair.public().as_ref())).unwrap();
        assert!(decode_at_with_key(&token, &pkcs1, NOW, &Validation::new()).is_ok());
        assert!(decode_at_with_key(&token, &other.public_key(), NOW, &Validation::new()).is_ok());
        for e in [fresh_ec(), fresh_ed()] {
            let token = encode_with_key(&claims(), &e).unwrap();
            assert!(decode_at_with_key(&token, &e.public_key(), NOW, &Validation::new()).is_ok());
        }
    }

    /// An Ed25519 key verifies only its own EdDSA tokens: another Ed25519
    /// key's, a tampered one, or another algorithm's are refused.
    #[test]
    fn eddsa_refuses_a_wrong_key_or_algorithm() {
        let v = Validation::new();
        let ed_pub = PublicKey::from_pem(ED_PUB).unwrap();
        let stranger = encode_with_key(&claims(), &fresh_ed()).unwrap();
        assert!(matches!(
            decode_at_with_key(&stranger, &ed_pub, NOW, &v),
            Err(JwtError::BadSignature)
        ));
        let mut parts: Vec<String> = encode_with_key(&claims(), &ed())
            .unwrap()
            .split('.')
            .map(str::to_owned)
            .collect();
        parts[1] = URL_SAFE_NO_PAD.encode(br#"{"sub":"admin","exp":4000000000}"#);
        assert!(matches!(
            decode_at_with_key(&parts.join("."), &ed_pub, NOW, &v),
            Err(JwtError::BadSignature)
        ));
        assert!(matches!(
            decode_at_with_key(OPENSSL_ES256.trim(), &ed_pub, NOW, &v),
            Err(JwtError::UnsupportedAlg(a)) if a == "ES256"
        ));
        // An EdDSA token against a P-256 key: never tried.
        let ec_pub = PublicKey::from_pem(EC_PUB).unwrap();
        assert!(matches!(
            decode_at_with_key(OPENSSL_EDDSA.trim(), &ec_pub, NOW, &v),
            Err(JwtError::UnsupportedAlg(a)) if a == "EdDSA"
        ));
    }

    #[test]
    fn a_wrong_key_or_a_tampered_token_is_refused() {
        let v = Validation::new();
        let rsa_pub = PublicKey::from_pem(RSA_PUB).unwrap();
        let other = PrivateKey::from_pem(&pem("RSA PRIVATE KEY", OTHER_RSA_DER)).unwrap();
        let token = encode_with_key(&claims(), &other).unwrap();
        assert!(matches!(
            decode_at_with_key(&token, &rsa_pub, NOW, &v),
            Err(JwtError::BadSignature)
        ));
        let token = encode_with_key(&claims(), &fresh_ec()).unwrap();
        let ec_pub = PublicKey::from_pem(EC_PUB).unwrap();
        assert!(matches!(
            decode_at_with_key(&token, &ec_pub, NOW, &v),
            Err(JwtError::BadSignature)
        ));
        // An RS256 token against an EC key: another algorithm, never tried.
        assert!(matches!(
            decode_at_with_key(OPENSSL_RS256.trim(), &ec_pub, NOW, &v),
            Err(JwtError::UnsupportedAlg(a)) if a == "RS256"
        ));
        let mut parts: Vec<String> = encode_with_key(&claims(), &rsa())
            .unwrap()
            .split('.')
            .map(str::to_owned)
            .collect();
        parts[1] = URL_SAFE_NO_PAD.encode(br#"{"sub":"admin","exp":4000000000}"#);
        assert!(matches!(
            decode_at_with_key(&parts.join("."), &rsa_pub, NOW, &v),
            Err(JwtError::BadSignature)
        ));
        // Keys that must not load.
        let sec1 = pem("EC PRIVATE KEY", b"\x30\x00");
        assert!(matches!(PrivateKey::from_pem(&sec1), Err(JwtError::Key(_))));
        assert!(matches!(
            PublicKey::from_pem("not a key"),
            Err(JwtError::Key(_))
        ));
        assert!(matches!(
            PublicKey::from_pem(&pem("PUBLIC KEY", b"\x30\x03\x02\x01\x01")),
            Err(JwtError::Key(_))
        ));
    }

    /// The verifier refuses this token for the token's algorithm alone.
    fn refused_for_alg(r: Result<Claims, JwtError>) -> bool {
        matches!(r, Err(JwtError::UnsupportedAlg(_)))
    }

    /// `alg: none`, unsigned or carrying the real key's signature, never verifies.
    #[tokio::test]
    async fn alg_none_is_refused() {
        let key = rsa();
        let public = key.public_key();
        #[cfg(feature = "jwt-jwks")]
        let jwks = Jwks::new("http://127.0.0.1:9/never-fetched");
        for alg in ["none", "None", "NONE"] {
            let signed = forge(&format!(r#"{{"alg":"{alg}"}}"#), &key);
            let (input, _) = signed.rsplit_once('.').unwrap();
            for token in [format!("{input}."), signed.clone()] {
                assert!(
                    refused_for_alg(decode_at_with_key(&token, &public, NOW, &Validation::new())),
                    "{alg}: {token}"
                );
                #[cfg(feature = "jwt-jwks")]
                assert!(refused_for_alg(
                    jwks.decode_at(&token, NOW, &Validation::new().audience("api"))
                        .await
                ));
            }
        }
    }

    /// The RS/HS confusion: an HS256 token keyed with the RSA public key
    /// (its PEM text or its DER) is refused, never checked as an HMAC.
    #[tokio::test]
    async fn hs256_keyed_with_the_public_key_is_refused() {
        use base64::engine::general_purpose::STANDARD;
        let public = PublicKey::from_pem(RSA_PUB).unwrap();
        let der = STANDARD
            .decode(
                RSA_PUB
                    .lines()
                    .filter(|l| !l.starts_with("-----"))
                    .collect::<String>(),
            )
            .unwrap();
        #[cfg(feature = "jwt-jwks")]
        let jwks = Jwks::new("http://127.0.0.1:9/never-fetched");
        for secret in [RSA_PUB.as_bytes(), &der] {
            let input = format!(
                "{}.{}",
                URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#),
                URL_SAFE_NO_PAD.encode(claims().to_json())
            );
            let token = format!(
                "{input}.{}",
                URL_SAFE_NO_PAD.encode(hmac_sha256(secret, input.as_bytes()))
            );
            assert!(refused_for_alg(decode_at_with_key(
                &token,
                &public,
                NOW,
                &Validation::new()
            )));
            #[cfg(feature = "jwt-jwks")]
            assert!(refused_for_alg(
                jwks.decode_at(&token, NOW, &Validation::new().audience("api"))
                    .await
            ));
        }
    }

    /// JWKS fetches from a local server, never the network.
    #[cfg(feature = "jwt-jwks")]
    mod remote {
        use super::*;
        use crate::http::outbound::{Allowlist, TargetPolicy};

        fn jwk(key: &PrivateKey, kid: &str) -> serde_json::Value {
            match &key.pair {
                Pair::Rsa(pair) => {
                    let c: s::RsaPublicKeyComponents<Vec<u8>> = pair.public().into();
                    json!({"kty": "RSA", "kid": kid, "n": URL_SAFE_NO_PAD.encode(&c.n), "e": URL_SAFE_NO_PAD.encode(&c.e)})
                }
                Pair::Ec(pair) => {
                    let p = pair.public_key().as_ref();
                    json!({"kty": "EC", "crv": "P-256", "kid": kid,
                        "x": URL_SAFE_NO_PAD.encode(&p[1..33]), "y": URL_SAFE_NO_PAD.encode(&p[33..65])})
                }
                Pair::Ed(pair) => json!({"kty": "OKP", "crv": "Ed25519", "kid": kid,
                    "x": URL_SAFE_NO_PAD.encode(pair.public_key().as_ref())}),
            }
        }

        /// A key set server: `first` once, then `later`. Counts requests.
        async fn server(
            first: serde_json::Value,
            later: serde_json::Value,
        ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
            use std::sync::atomic::{AtomicUsize, Ordering};
            let hits = std::sync::Arc::new(AtomicUsize::new(0));
            let h = hits.clone();
            let app = axum::Router::new().route(
                "/jwks",
                axum::routing::get(move || {
                    let n = h.fetch_add(1, Ordering::SeqCst);
                    let body = if n == 0 { first.clone() } else { later.clone() };
                    async move { axum::Json(body) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/jwks", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (url, hits)
        }

        fn loopback() -> TargetPolicy {
            TargetPolicy::Public(Allowlist::parse("127.0.0.1"))
        }

        fn local(url: &str) -> Jwks {
            Jwks::new(url).with_egress(loopback())
        }

        /// A failed fetch says why.
        #[tokio::test]
        async fn a_failed_fetch_names_its_cause() {
            let token = encode_with_key(&claims(), &fresh_ec().kid("k")).unwrap();
            let check = Validation::new().audience("api");
            let jwks = local("http://127.0.0.1:1/jwks");
            let err = jwks.decode_at(&token, NOW, &check).await.unwrap_err();
            let err = err.to_string();
            assert!(err.contains("refused"), "{err}");
        }

        /// The set is fetched once; a new `kid` refetches only after the gap.
        #[tokio::test]
        async fn jwks_follows_a_key_rotation() {
            use std::sync::atomic::Ordering;
            let (old, new) = (fresh_ec().kid("old"), rsa().kid("new"));
            let (url, hits) = server(
                json!({"keys": [jwk(&old, "old")]}),
                json!({"keys": [jwk(&old, "old"), jwk(&new, "new")]}),
            )
            .await;
            let jwks = local(&url);
            let check = Validation::new().issuer("https://idp.test").audience("api");
            let by_old = encode_with_key(&claims(), &old).unwrap();
            assert_eq!(
                jwks.decode_at(&by_old, NOW, &check)
                    .await
                    .unwrap()
                    .subject(),
                Some("u1")
            );
            assert!(jwks.decode_at(&by_old, NOW, &check).await.is_ok());
            assert_eq!(hits.load(Ordering::SeqCst), 1, "cached");
            assert!(matches!(
                jwks.decode_at(
                    &by_old,
                    NOW,
                    &Validation::new()
                        .issuer("https://evil.test")
                        .audience("api")
                )
                .await,
                Err(JwtError::InvalidIssuer)
            ));
            let by_new = encode_with_key(&claims(), &new).unwrap();
            assert!(matches!(
                jwks.decode_at(&by_new, NOW, &check).await,
                Err(JwtError::UnknownKey)
            ));
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "not within a minute of the fetch"
            );
            jwks::plant_aged(&url, loopback(), &json!({"keys": [jwk(&old, "old")]}));
            assert!(jwks.decode_at(&by_new, NOW, &check).await.is_ok());
            assert_eq!(hits.load(Ordering::SeqCst), 2);
            // A key of the set, but not the one its kid names.
            let stranger = encode_with_key(&claims(), &fresh_ec().kid("old")).unwrap();
            assert!(matches!(
                jwks.decode_at(&stranger, NOW, &check).await,
                Err(JwtError::BadSignature)
            ));
        }

        /// A JWKS verifier pinned to RS256 refuses an ES256 token signed by a
        /// key of the very same set.
        #[tokio::test]
        async fn jwks_accepts_only_its_algorithms() {
            let (r, e) = (rsa().kid("r"), ec().kid("e"));
            let doc = json!({"keys": [jwk(&r, "r"), jwk(&e, "e")]});
            let (url, _) = server(doc.clone(), doc).await;
            let (by_r, by_e) = (
                encode_with_key(&claims(), &r).unwrap(),
                encode_with_key(&claims(), &e).unwrap(),
            );
            let v = Validation::new().audience("api");
            let both = local(&url);
            assert!(both.decode_at(&by_r, NOW, &v).await.is_ok());
            assert!(both.decode_at(&by_e, NOW, &v).await.is_ok());
            let rs_only = local(&url).algorithms([Algorithm::Rs256]);
            assert!(rs_only.decode_at(&by_r, NOW, &v).await.is_ok());
            assert!(refused_for_alg(rs_only.decode_at(&by_e, NOW, &v).await));
        }

        /// A `Validation` with no audience is refused before any fetch: the
        /// provider signs tokens for every app it serves.
        #[tokio::test]
        async fn jwks_refuses_a_validation_without_an_audience() {
            use std::sync::atomic::Ordering;
            let key = rsa().kid("k");
            let doc = json!({"keys": [jwk(&key, "k")]});
            let (url, hits) = server(doc.clone(), doc).await;
            let token = encode_with_key(&claims(), &key).unwrap();
            for v in [
                Validation::new(),
                Validation::new().issuer("https://idp.test"),
            ] {
                assert!(matches!(
                    local(&url).decode_at(&token, NOW, &v).await,
                    Err(JwtError::AudienceRequired)
                ));
            }
            assert_eq!(hits.load(Ordering::SeqCst), 0, "refused before the fetch");
            let v = Validation::new().audience("api");
            assert!(local(&url).decode_at(&token, NOW, &v).await.is_ok());
        }

        /// An `OKP` Ed25519 key in the set verifies its EdDSA tokens; another
        /// Ed25519 key under its `kid` does not, nor a verifier pinned elsewhere.
        #[tokio::test]
        async fn jwks_verifies_an_okp_ed25519_key() {
            let key = ed().kid("ed");
            let doc = json!({"keys": [jwk(&key, "ed"), jwk(&rsa(), "r")]});
            let (url, _) = server(doc.clone(), doc).await;
            let v = Validation::new().issuer("https://idp.test").audience("api");
            let token = encode_with_key(&claims(), &key).unwrap();
            assert_eq!(
                local(&url)
                    .decode_at(&token, NOW, &v)
                    .await
                    .unwrap()
                    .subject(),
                Some("u1")
            );
            let stranger = encode_with_key(&claims(), &fresh_ed().kid("ed")).unwrap();
            assert!(matches!(
                local(&url).decode_at(&stranger, NOW, &v).await,
                Err(JwtError::BadSignature)
            ));
            let unknown = encode_with_key(&claims(), &fresh_ed().kid("other")).unwrap();
            assert!(local(&url).decode_at(&unknown, NOW, &v).await.is_err());
            let rs_only = local(&url).algorithms([Algorithm::Rs256]);
            assert!(refused_for_alg(rs_only.decode_at(&token, NOW, &v).await));
            // An Ed25519 JWK naming another `alg` is not loaded.
            let mut bad = jwk(&key, "ed");
            bad["alg"] = "ES256".into();
            let set = jwks::KeySet::from_doc(&json!({"keys": [bad]}));
            let jws = jwks::split(&token).unwrap();
            assert!(jwks::check_signature(&set, &jws).is_err());
        }

        /// Two key sets on different URLs with the same `kid`: each verifies
        /// only its own provider's tokens.
        #[tokio::test]
        async fn same_kid_on_two_urls_uses_each_own_set() {
            let (a, b) = (rsa().kid("k"), fresh_ec().kid("k"));
            let (doc_a, doc_b) = (
                json!({"keys": [jwk(&a, "k")]}),
                json!({"keys": [jwk(&b, "k")]}),
            );
            let (url_a, _) = server(doc_a.clone(), doc_a).await;
            let (url_b, _) = server(doc_b.clone(), doc_b).await;
            let (by_a, by_b) = (
                encode_with_key(&claims(), &a).unwrap(),
                encode_with_key(&claims(), &b).unwrap(),
            );
            let v = Validation::new().audience("api");
            let (ja, jb) = (local(&url_a), local(&url_b));
            assert!(ja.decode_at(&by_a, NOW, &v).await.is_ok());
            assert!(jb.decode_at(&by_b, NOW, &v).await.is_ok());
            assert!(ja.decode_at(&by_b, NOW, &v).await.is_err());
            assert!(jb.decode_at(&by_a, NOW, &v).await.is_err());
        }
    }
}
