//! Backing test for `docs/auth-jwt.md` — RS256 / ES256 keys and the JWKS verifier.
//!
//! Run: `cargo test -p rustango --features jwt-jwks --test auth_jwt_asym_doc`

#![cfg(feature = "jwt-asym")]

use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use rustango::auth::jwt::{
    decode_with_key, encode_with_key, Algorithm, Claims, JwtError, PrivateKey, PublicKey,
    Validation,
};

const PUBLIC_PEM: &str = include_str!("../src/auth/jwt/testdata/rsa_pub.pem");

/// The fixture key is kept as DER; a deployment reads its PEM file.
fn private_pem() -> String {
    let der = include_bytes!("../src/auth/jwt/testdata/rsa_pkcs8.der");
    format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        STANDARD.encode(der)
    )
}

#[test]
fn sign_with_a_private_key_verify_with_the_public_one() {
    // The issuer holds the private key.
    let signing = PrivateKey::from_pem(&private_pem()).unwrap().kid("2026-12");
    let claims = Claims::new("user-42")
        .ttl(Duration::from_secs(900))
        .issuer("auth.example.com")
        .audience("api");
    let token = encode_with_key(&claims, &signing).unwrap();

    // Every service that verifies needs only the public key.
    let key = PublicKey::from_pem(PUBLIC_PEM).unwrap();
    assert_eq!(key.algorithm(), Algorithm::Rs256);
    let check = Validation::new().issuer("auth.example.com").audience("api");
    let verified = decode_with_key(&token, &key, &check).unwrap();
    assert_eq!(verified.subject(), Some("user-42"));

    // An HS256 token is refused by a public key, whatever secret signed it.
    let hs = rustango::auth::jwt::encode(&claims, PUBLIC_PEM.as_bytes()).unwrap();
    assert!(matches!(
        decode_with_key(&hs, &key, &check),
        Err(JwtError::UnsupportedAlg(_))
    ));
}

/// A claims struct and an expired token, with a key pair.
#[test]
fn a_claims_struct_and_an_expired_token_with_a_key_pair() {
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Access {
        sub: String,
        exp: u64,
    }
    let mine = Access {
        sub: "user-42".into(),
        exp: 1_000,
    };
    let signing = PrivateKey::from_pem(&private_pem()).unwrap();
    let token = encode_with_key(&Claims::from_typed(&mine).unwrap(), &signing).unwrap();

    let key = PublicKey::from_pem(PUBLIC_PEM).unwrap();
    assert!(matches!(
        decode_with_key(&token, &key, &Validation::new()),
        Err(JwtError::Expired(1_000))
    ));
    let check = Validation::new().allow_expired();
    let read = decode_with_key(&token, &key, &check).unwrap();
    assert_eq!(read.to_typed::<Access>().unwrap(), mine);
    assert!(matches!(
        decode_with_key(&token, &key, &check.audience("api")),
        Err(JwtError::InvalidAudience)
    ));
}

/// The JWKS snippet compiles; the unit tests run it against a local server.
#[cfg(feature = "jwt-jwks")]
#[allow(dead_code)]
async fn verify_against_a_jwks(token: &str) -> Result<Claims, JwtError> {
    use rustango::auth::jwt::Jwks;

    // The key set is cached process-wide per URL.
    let jwks =
        Jwks::new("https://idp.example.com/.well-known/jwks.json").algorithms([Algorithm::Rs256]);
    let check = Validation::new()
        .issuer("https://idp.example.com/")
        .audience("my-api")
        .leeway(Duration::from_secs(30));
    jwks.decode(token, &check).await
}
