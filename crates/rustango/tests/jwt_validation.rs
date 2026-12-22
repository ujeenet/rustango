//! Opt-in `iss` / `aud` / leeway checks on JWT decode.

#![cfg(feature = "jwt")]

use rustango::auth::jwt::{
    decode_at, decode_at_with, decode_claims, encode, encode_claims, Claims, JwtError, Validation,
};
use serde::{Deserialize, Serialize};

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

/// `exp` long past, so every check that still runs is the only thing left.
fn expired(claims: Claims) -> String {
    encode(&claims.expires_at(1_000), SECRET).unwrap()
}

#[test]
fn allow_expired_is_off_by_default_and_reads_an_expired_token() {
    let t = expired(Claims::new("u"));
    assert!(matches!(
        decode_at_with(&t, SECRET, 9_999, &Validation::new()),
        Err(JwtError::Expired(1_000))
    ));
    let lax = Validation::new().allow_expired();
    let claims = decode_at_with(&t, SECRET, 9_999, &lax).unwrap();
    assert_eq!(claims.subject(), Some("u"));
}

#[test]
fn allow_expired_keeps_every_other_check() {
    let lax = Validation::new().allow_expired();
    let at = |t: &str, v: &Validation| decode_at_with(t, SECRET, 9_999, v).unwrap_err();

    let t = expired(Claims::new("u").issuer("a").audience("api"));
    let other = b"another-shared-secret-32-byte-string";
    assert!(matches!(
        decode_at_with(&t, other, 9_999, &lax),
        Err(JwtError::BadSignature)
    ));
    assert!(matches!(
        at(&t, &lax.clone().issuer("b")),
        JwtError::InvalidIssuer
    ));
    assert!(matches!(
        at(&t, &lax.clone().audience("billing")),
        JwtError::InvalidAudience
    ));
    assert!(matches!(
        at(&expired(Claims::new("u").not_before(20_000)), &lax),
        JwtError::NotYetValid(20_000)
    ));
    // Never expiring is not the same as expired.
    let no_exp = encode(&Claims::new("u"), SECRET).unwrap();
    assert!(matches!(at(&no_exp, &lax), JwtError::MissingExp));
    let mut bad = Claims::new("u");
    bad.set("exp", "soon");
    let bad = encode(&bad, SECRET).unwrap();
    assert!(matches!(at(&bad, &lax), JwtError::Decode(_)));
}

/// A verifier passes `u64::MAX` when the clock cannot be read.
#[test]
fn an_unreadable_clock_proves_no_nbf_passed() {
    let t = expired(Claims::new("u").not_before(500));
    for v in [
        Validation::new().allow_expired(),
        Validation::new().allow_expired().allow_no_exp(),
    ] {
        assert!(matches!(
            decode_at_with(&t, SECRET, u64::MAX, &v),
            Err(JwtError::NotYetValid(500))
        ));
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Access {
    sub: String,
    exp: u64,
    #[serde(rename = "https://example.com/role")]
    role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    org: Option<i64>,
}

fn access() -> Access {
    Access {
        sub: "u1".into(),
        exp: 4_000_000_000,
        role: "admin".into(),
        org: None,
    }
}

#[test]
fn a_claims_struct_round_trips() {
    let t = encode_claims(&access(), SECRET).unwrap();
    let back: Access = decode_claims(&t, SECRET, &Validation::new()).unwrap();
    assert_eq!(back, access());
    // The same token through the map.
    let map = decode_at(&t, SECRET, 500).unwrap();
    assert_eq!(
        map.get::<String>("https://example.com/role").as_deref(),
        Some("admin")
    );
}

/// The struct names neither claim, and both are still checked.
#[test]
fn a_claim_the_struct_leaves_out_is_still_checked() {
    #[derive(Debug, Deserialize)]
    struct Sub {
        #[allow(dead_code)]
        sub: String,
    }
    let decode = |t: &str, v: &Validation| decode_claims::<Sub>(t, SECRET, v).unwrap_err();
    assert!(matches!(
        decode(&expired(Claims::new("u")), &Validation::new()),
        JwtError::Expired(1_000)
    ));
    let live = Claims::new("u").expires_at(4_000_000_000);
    let t = encode(&live, SECRET).unwrap();
    assert!(matches!(
        decode(&t, &Validation::new().audience("api")),
        JwtError::InvalidAudience
    ));
    let no_exp = encode(&Claims::new("u"), SECRET).unwrap();
    assert!(matches!(
        decode(&no_exp, &Validation::new()),
        JwtError::MissingExp
    ));
    assert!(matches!(
        decode_claims::<Sub>(&t, b"short", &Validation::new()),
        Err(JwtError::WeakKey)
    ));
}

#[test]
fn a_struct_no_verifier_would_accept_is_not_signed() {
    #[derive(Serialize)]
    struct Loose {
        exp: Option<u64>,
    }
    for refused in [
        encode_claims(&Loose { exp: None }, SECRET),
        encode_claims(&serde_json::json!({"exp": 5, "nbf": "now"}), SECRET),
        encode_claims(&"just a string", SECRET),
        encode_claims(&vec![1, 2], SECRET),
    ] {
        assert!(matches!(refused, Err(JwtError::Decode(_))), "{refused:?}");
    }
    assert!(matches!(
        encode_claims(&access(), b"short"),
        Err(JwtError::WeakKey)
    ));
}

#[test]
fn a_struct_that_does_not_fit_is_an_error() {
    let t = encode(&Claims::new("u").expires_at(4_000_000_000), SECRET).unwrap();
    let e = decode_claims::<Access>(&t, SECRET, &Validation::new()).unwrap_err();
    assert!(
        matches!(&e, JwtError::Decode(m) if m.contains("role")),
        "{e}"
    );
}
