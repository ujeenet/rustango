//! Opt-in `iss` / `aud` / leeway checks on JWT decode.

#![cfg(feature = "jwt")]

use rustango::auth::jwt::{decode_at, decode_at_with, encode, Claims, JwtError, Validation};

const SECRET: &[u8] = b"test-shared-secret-32-byte-string";

fn token(claims: Claims) -> String {
    encode(&claims.expires_at(1_000), SECRET).unwrap()
}

#[test]
fn issuer_must_match_when_set() {
    let check = Validation::new().issuer("auth.example.com");
    let ok = token(Claims::new("u").issuer("auth.example.com"));
    assert!(decode_at_with(&ok, SECRET, 500, &check).is_ok());
    for t in [
        token(Claims::new("u").issuer("evil.example.com")),
        token(Claims::new("u")),
    ] {
        assert!(
            matches!(
                decode_at_with(&t, SECRET, 500, &check),
                Err(JwtError::InvalidIssuer)
            ),
            "{t}"
        );
    }
}

#[test]
fn audience_must_be_named_when_set() {
    let check = Validation::new().audience("api").audience("admin");
    let one = token(Claims::new("u").audience("admin"));
    assert!(decode_at_with(&one, SECRET, 500, &check).is_ok());
    let mut many = Claims::new("u");
    many.set("aud", ["billing", "api"]);
    assert!(decode_at_with(&token(many), SECRET, 500, &check).is_ok());

    let mut wrong_list = Claims::new("u");
    wrong_list.set("aud", ["billing"]);
    for t in [
        token(Claims::new("u").audience("billing")),
        token(wrong_list),
        token(Claims::new("u")),
    ] {
        assert!(
            matches!(
                decode_at_with(&t, SECRET, 500, &check),
                Err(JwtError::InvalidAudience)
            ),
            "{t}"
        );
    }
}

#[test]
fn leeway_widens_exp_and_nbf() {
    let t = token(Claims::new("u").not_before(400));
    let lax = Validation::new().leeway(std::time::Duration::from_secs(30));
    assert!(decode_at_with(&t, SECRET, 1_030, &lax).is_ok());
    assert!(matches!(
        decode_at_with(&t, SECRET, 1_031, &lax),
        Err(JwtError::Expired(1_000))
    ));
    assert!(decode_at_with(&t, SECRET, 370, &lax).is_ok());
    assert!(matches!(
        decode_at_with(&t, SECRET, 369, &lax),
        Err(JwtError::NotYetValid(400))
    ));
    // No leeway by default.
    assert!(matches!(
        decode_at(&t, SECRET, 1_001),
        Err(JwtError::Expired(1_000))
    ));
}

#[test]
fn defaults_check_no_claims() {
    let t = token(Claims::new("u").issuer("anyone").audience("anything"));
    assert!(decode_at(&t, SECRET, 500).is_ok());
    assert!(decode_at_with(&t, SECRET, 500, &Validation::new()).is_ok());
    let no_exp = encode(&Claims::new("u"), SECRET).unwrap();
    assert!(matches!(
        decode_at_with(&no_exp, SECRET, 500, &Validation::new()),
        Err(JwtError::MissingExp)
    ));
    assert!(decode_at_with(&no_exp, SECRET, 500, &Validation::new().allow_no_exp()).is_ok());
}
