//! id_token verification: the signature against the issuer's JWKS (RS256 or
//! ES256), then `aud`, `azp`, `exp`, `nbf` and `iss`. Keys, parsing and the
//! key set cache are the shared ones in `crate::auth::jwks`.

use serde_json::{Map, Value};

use crate::auth::jwks::{self, JwsError, KeySet};
use crate::auth::numeric_date;
use crate::auth::oauth2::{IssuerRule, OAuth2Provider};

/// Clock skew allowed on `exp` and `nbf`.
const LEEWAY_SECS: i64 = 60;

/// Why an id_token was not trusted. Its claims are then absent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdTokenError {
    /// The provider has no JWKS to check against.
    NoKeys,
    /// Not a compact JWS, or a part does not decode.
    Malformed(&'static str),
    /// An algorithm other than RS256 / ES256.
    Algorithm(String),
    /// No key in the set has this `kid` (or fits the algorithm).
    UnknownKey,
    BadSignature,
    /// `aud` (or `azp`) is not this client.
    Audience,
    Expired,
    NotYetValid,
    Issuer,
    /// The key set could not be fetched or read.
    Keys(String),
    /// Signed and valid, but its `nonce` is not the one this sign-in sent.
    Nonce,
}

impl std::fmt::Display for IdTokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoKeys => f.write_str("the provider has no JWKS"),
            Self::Malformed(what) => write!(f, "malformed id_token: {what}"),
            Self::Algorithm(a) => write!(f, "unsupported id_token alg {a:?}"),
            Self::UnknownKey => f.write_str("no JWKS key matches the id_token"),
            Self::BadSignature => f.write_str("id_token signature does not verify"),
            Self::Audience => f.write_str("id_token is for another client"),
            Self::Expired => f.write_str("id_token expired"),
            Self::NotYetValid => f.write_str("id_token not yet valid"),
            Self::Issuer => f.write_str("id_token issuer not accepted"),
            Self::Nonce => f.write_str("id_token nonce is not this sign-in's"),
            Self::Keys(e) => write!(f, "JWKS: {e}"),
        }
    }
}

impl From<JwsError> for IdTokenError {
    fn from(e: JwsError) -> Self {
        match e {
            JwsError::Shape => Self::Malformed("not three parts"),
            JwsError::Malformed(what) => Self::Malformed(what),
            JwsError::Algorithm(a) => Self::Algorithm(a),
            JwsError::UnknownKey => Self::UnknownKey,
            JwsError::BadSignature => Self::BadSignature,
            JwsError::Keys(e) => Self::Keys(e),
        }
    }
}

fn check_claims(
    claims: &Map<String, Value>,
    client_id: &str,
    issuer: &IssuerRule,
    now: i64,
) -> Result<(), IdTokenError> {
    let aud_ok = match claims.get("aud") {
        Some(Value::String(a)) => a == client_id,
        Some(Value::Array(list)) => list.iter().any(|a| a.as_str() == Some(client_id)),
        _ => false,
    };
    // Several audiences: the token must name this client as its authorized party.
    let many = matches!(claims.get("aud"), Some(Value::Array(l)) if l.len() > 1);
    let azp_ok = match claims.get("azp") {
        Some(a) => a.as_str() == Some(client_id),
        None => !many,
    };
    if !aud_ok || !azp_ok {
        return Err(IdTokenError::Audience);
    }
    let seconds = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    let exp = numeric_date(claims.get("exp"), f64::floor)
        .ok()
        .flatten()
        .ok_or(IdTokenError::Malformed("no exp"))?;
    if now > seconds(exp).saturating_add(LEEWAY_SECS) {
        return Err(IdTokenError::Expired);
    }
    let nbf = numeric_date(claims.get("nbf"), f64::ceil)
        .map_err(|_| IdTokenError::Malformed("nbf is not a number"))?;
    if nbf.is_some_and(|nbf| now.saturating_add(LEEWAY_SECS) < seconds(nbf)) {
        return Err(IdTokenError::NotYetValid);
    }
    if !issuer.accepts(claims) {
        return Err(IdTokenError::Issuer);
    }
    Ok(())
}

/// Verify `token` against `set`: the signature, then the claims.
fn verify_with(
    set: &KeySet,
    token: &str,
    client_id: &str,
    issuer: &IssuerRule,
    now: i64,
) -> Result<Map<String, Value>, IdTokenError> {
    let jws = jwks::split(token)?;
    jwks::check_signature(set, &jws)?;
    check_claims(&jws.claims, client_id, issuer, now)?;
    Ok(jws.claims)
}

/// Verify `token` for `provider`: its JWKS, `client_id` and issuer rule.
///
/// # Errors
/// [`IdTokenError`]; the caller then trusts none of the token's claims.
pub(crate) async fn verify(
    provider: &OAuth2Provider,
    token: &str,
) -> Result<Map<String, Value>, IdTokenError> {
    let (url, issuer) = provider.id_token_keys().ok_or(IdTokenError::NoKeys)?;
    let jws = jwks::split(token)?;
    let set = jwks::key_set(
        url,
        provider.egress_policy(),
        provider.has_client_hook(),
        jws.kid.as_deref(),
        || async { provider.get_document(url).await.map_err(|e| e.to_string()) },
    )
    .await?;
    let now = chrono::Utc::now().timestamp();
    verify_with(&set, token, &provider.client_id, issuer, now)
}

#[cfg(test)]
pub(crate) mod testing {
    //! Signing helpers for tests: an ES256 key made per run, and a fixed RSA key.

    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use ring::rand::SystemRandom;
    use ring::signature::{self as s, KeyPair as _};

    pub(crate) fn enc(v: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(v)
    }

    /// A P-256 signer and its JWK.
    pub(crate) struct Es256 {
        pair: s::EcdsaKeyPair,
        pub(crate) kid: String,
    }

    impl Es256 {
        pub(crate) fn new(kid: &str) -> Self {
            let rng = SystemRandom::new();
            let doc =
                s::EcdsaKeyPair::generate_pkcs8(&s::ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
            let pair = s::EcdsaKeyPair::from_pkcs8(
                &s::ECDSA_P256_SHA256_FIXED_SIGNING,
                doc.as_ref(),
                &rng,
            )
            .unwrap();
            Self {
                pair,
                kid: kid.into(),
            }
        }

        pub(crate) fn jwk(&self) -> Value {
            let p = self.pair.public_key().as_ref();
            serde_json::json!({
                "kty": "EC", "crv": "P-256", "use": "sig", "kid": self.kid,
                "x": enc(&p[1..33]), "y": enc(&p[33..65]),
            })
        }

        pub(crate) fn sign(&self, claims: &Value) -> String {
            let header = serde_json::json!({"alg": "ES256", "kid": self.kid, "typ": "JWT"});
            let input = format!(
                "{}.{}",
                enc(header.to_string().as_bytes()),
                enc(claims.to_string().as_bytes())
            );
            let sig = self
                .pair
                .sign(&SystemRandom::new(), input.as_bytes())
                .unwrap();
            format!("{input}.{}", enc(sig.as_ref()))
        }
    }

    /// The fixed RS256 test key (test data only).
    pub(crate) fn rs256() -> s::RsaKeyPair {
        s::RsaKeyPair::from_der(include_bytes!("testdata/rsa_test_key.der")).unwrap()
    }

    pub(crate) fn rs256_jwk(pair: &s::RsaKeyPair, kid: &str) -> Value {
        let public: s::RsaPublicKeyComponents<Vec<u8>> = pair.public().into();
        serde_json::json!({
            "kty": "RSA", "alg": "RS256", "kid": kid,
            "n": enc(&public.n), "e": enc(&public.e),
        })
    }

    pub(crate) fn rs256_sign(pair: &s::RsaKeyPair, kid: &str, claims: &Value) -> String {
        let header = serde_json::json!({"alg": "RS256", "kid": kid});
        let input = format!(
            "{}.{}",
            enc(header.to_string().as_bytes()),
            enc(claims.to_string().as_bytes())
        );
        let mut sig = vec![0; pair.public().modulus_len()];
        pair.sign(
            &s::RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            input.as_bytes(),
            &mut sig,
        )
        .unwrap();
        format!("{input}.{}", enc(&sig))
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    const CID: &str = "client-1";

    fn issuer() -> IssuerRule {
        IssuerRule::AnyOf(vec!["https://idp.test".into()])
    }

    fn claims(now: i64) -> Value {
        serde_json::json!({
            "iss": "https://idp.test", "sub": "u1", "aud": CID,
            "exp": now + 300, "iat": now, "email": "ann@client.org",
        })
    }

    fn set(keys: Vec<Value>) -> KeySet {
        KeySet::from_doc(&serde_json::json!({ "keys": keys }))
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    /// Times at the edge of `i64` are compared, not overflowed.
    #[test]
    fn extreme_exp_and_nbf_do_not_overflow() {
        let mut c = claims(0).as_object().unwrap().clone();
        c.insert("exp".into(), i64::MAX.into());
        assert_eq!(check_claims(&c, CID, &issuer(), 0), Ok(()));
        c.insert("nbf".into(), i64::MAX.into());
        assert_eq!(check_claims(&c, CID, &issuer(), i64::MAX), Ok(()));
        assert_eq!(
            check_claims(&c, CID, &issuer(), 0),
            Err(IdTokenError::NotYetValid)
        );
    }

    #[test]
    fn es256_and_rs256_tokens_verify() {
        let ec = Es256::new("ec1");
        let rsa = rs256();
        let keys = set(vec![ec.jwk(), rs256_jwk(&rsa, "rsa1")]);
        let t = now();
        let got = verify_with(&keys, &ec.sign(&claims(t)), CID, &issuer(), t).unwrap();
        assert_eq!(got["sub"], "u1");
        let tok = rs256_sign(&rsa, "rsa1", &claims(t));
        assert!(verify_with(&keys, &tok, CID, &issuer(), t).is_ok());
    }

    #[test]
    fn a_token_that_fails_any_check_is_refused() {
        let ec = Es256::new("ec1");
        let keys = set(vec![ec.jwk()]);
        let t = now();
        let with = |f: &dyn Fn(&mut Value)| {
            let mut c = claims(t);
            f(&mut c);
            verify_with(&keys, &ec.sign(&c), CID, &issuer(), t)
        };
        assert_eq!(
            with(&|c| c["aud"] = "other".into()),
            Err(IdTokenError::Audience)
        );
        assert_eq!(
            with(&|c| c["aud"] = serde_json::json!(["x", CID])),
            Err(IdTokenError::Audience),
            "several audiences and no azp"
        );
        assert!(with(&|c| {
            c["aud"] = serde_json::json!(["x", CID]);
            c["azp"] = CID.into();
        })
        .is_ok());
        assert!(with(&|c| c["aud"] = serde_json::json!([CID])).is_ok());
        assert_eq!(
            with(&|c| c["azp"] = "other".into()),
            Err(IdTokenError::Audience)
        );
        assert_eq!(
            with(&|c| c["exp"] = (t - 120).into()),
            Err(IdTokenError::Expired)
        );
        assert!(
            with(&|c| c["exp"] = (t - 30).into()).is_ok(),
            "within leeway"
        );
        assert_eq!(
            with(&|c| c["nbf"] = (t + 600).into()),
            Err(IdTokenError::NotYetValid)
        );
        assert_eq!(
            with(&|c| c["iss"] = "https://evil.test".into()),
            Err(IdTokenError::Issuer)
        );
        assert!(matches!(
            with(&|c| {
                c.as_object_mut().unwrap().remove("exp");
            }),
            Err(IdTokenError::Malformed(_))
        ));
        // Another key's signature, a tampered payload, an unknown kid, alg none.
        let other = Es256::new("ec1");
        assert_eq!(
            verify_with(&keys, &other.sign(&claims(t)), CID, &issuer(), t),
            Err(IdTokenError::BadSignature)
        );
        let tok = ec.sign(&claims(t));
        let mut parts: Vec<&str> = tok.split('.').collect();
        let forged = enc(serde_json::json!({"iss": "https://idp.test", "sub": "admin", "aud": CID, "exp": t + 300}).to_string().as_bytes());
        parts[1] = &forged;
        assert_eq!(
            verify_with(&keys, &parts.join("."), CID, &issuer(), t),
            Err(IdTokenError::BadSignature)
        );
        let stranger = Es256::new("ec2");
        assert_eq!(
            verify_with(&keys, &stranger.sign(&claims(t)), CID, &issuer(), t),
            Err(IdTokenError::UnknownKey)
        );
        let none = format!(
            "{}.{}.",
            enc(br#"{"alg":"none"}"#),
            enc(claims(t).to_string().as_bytes())
        );
        assert!(matches!(
            verify_with(&keys, &none, CID, &issuer(), t),
            Err(IdTokenError::Algorithm(_))
        ));
        // An RS256 header never picks an EC key, nor an HS256 one anything.
        let hs = format!(
            "{}.{}.x",
            enc(br#"{"alg":"HS256","kid":"ec1"}"#),
            enc(b"{}")
        );
        assert!(matches!(
            verify_with(&keys, &hs, CID, &issuer(), t),
            Err(IdTokenError::Algorithm(_))
        ));
    }

    #[test]
    fn microsoft_issuer_carries_the_tid() {
        let rule = IssuerRule::MicrosoftTenant;
        let c = |iss: &str, tid: &str| {
            serde_json::json!({"iss": iss, "tid": tid})
                .as_object()
                .unwrap()
                .clone()
        };
        assert!(rule.accepts(&c("https://login.microsoftonline.com/t1/v2.0", "t1")));
        assert!(!rule.accepts(&c("https://login.microsoftonline.com/t2/v2.0", "t1")));
        assert!(!rule.accepts(&c("https://login.microsoftonline.com//v2.0", "")));
    }

    #[test]
    fn jwks_skips_keys_it_cannot_use() {
        let ec = Es256::new("ec1");
        let mut enc_key = ec.jwk();
        enc_key["use"] = "enc".into();
        let mut wrong_alg = ec.jwk();
        wrong_alg["alg"] = "RS256".into();
        let s = set(vec![
            enc_key,
            wrong_alg,
            serde_json::json!({"kty": "oct", "k": "AAAA"}),
            serde_json::json!({"kty": "EC", "crv": "P-384", "x": "AA", "y": "AA"}),
        ]);
        assert!(s.is_empty());
    }

    /// A key set server; `rotate` swaps in a second key.
    /// `later: None` answers every refetch with a 502.
    async fn server(
        first: Value,
        later: Option<Value>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app = axum::Router::new().route(
            "/jwks",
            axum::routing::get(move || {
                let n = h.fetch_add(1, Ordering::SeqCst);
                let body = if n == 0 {
                    Some(first.clone())
                } else {
                    later.clone()
                };
                async move {
                    body.map(axum::Json)
                        .ok_or(axum::http::StatusCode::BAD_GATEWAY)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("{base}/jwks"), hits)
    }

    fn provider(jwks: &str) -> OAuth2Provider {
        OAuth2Provider::new("oidc", CID, "s", "https://app/cb", "https://a", "https://t")
            .with_id_token_keys(jwks, issuer())
            .with_egress(crate::http::outbound::TargetPolicy::Public(
                crate::http::outbound::Allowlist::parse("127.0.0.1"),
            ))
    }

    /// The set is cached; an unknown kid refetches only after the gap.
    #[tokio::test]
    async fn key_sets_are_cached_and_refetched_on_rotation() {
        use std::sync::atomic::Ordering;
        let (old, new) = (Es256::new("old"), Es256::new("new"));
        let (url, hits) = server(
            serde_json::json!({"keys": [old.jwk()]}),
            Some(serde_json::json!({"keys": [old.jwk(), new.jwk()]})),
        )
        .await;
        let p = provider(&url);
        let t = now();
        verify(&p, &old.sign(&claims(t))).await.unwrap();
        verify(&p, &old.sign(&claims(t))).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1, "cached");
        // Rotated in under a minute: not refetched yet.
        assert_eq!(
            verify(&p, &new.sign(&claims(t))).await,
            Err(IdTokenError::UnknownKey)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // Age the set past the gap: one refetch finds the new key.
        jwks::plant_aged(
            &url,
            p.egress_policy(),
            &serde_json::json!({"keys": [old.jwk()]}),
        );
        verify(&p, &new.sign(&claims(t))).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    /// A failed refetch counts against the gap: unknown kids cannot make
    /// every request fetch, and the cached set keeps working.
    #[tokio::test]
    async fn a_failed_refetch_is_not_retried_per_request() {
        use std::sync::atomic::Ordering;
        let (old, stranger) = (Es256::new("old"), Es256::new("stranger"));
        let (url, hits) = server(serde_json::json!({"keys": [old.jwk()]}), None).await;
        let p = provider(&url);
        let t = now();
        verify(&p, &old.sign(&claims(t))).await.unwrap();
        jwks::plant_aged(
            &url,
            p.egress_policy(),
            &serde_json::json!({"keys": [old.jwk()]}),
        );
        let tok = stranger.sign(&claims(t));
        let runs = (0..5).map(|_| verify(&p, &tok));
        for r in futures_util::future::join_all(runs).await {
            assert_eq!(r, Err(IdTokenError::UnknownKey));
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "one refetch for five requests"
        );
        assert_eq!(
            verify(&p, &stranger.sign(&claims(t))).await,
            Err(IdTokenError::UnknownKey)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2, "the failure is remembered");
        verify(&p, &old.sign(&claims(t))).await.unwrap();
    }

    /// RFC 7519 allows a fraction in a date, and a word is no date.
    #[test]
    fn fractional_dates_are_read_and_junk_is_refused() {
        let with = |name: &str, v: Value| {
            let mut c = claims(1_000).as_object().unwrap().clone();
            c.insert(name.into(), v);
            check_claims(&c, CID, &issuer(), 1_000)
        };
        assert_eq!(with("exp", serde_json::json!(1_300.75)), Ok(()));
        assert_eq!(
            with("exp", serde_json::json!(100.5)),
            Err(IdTokenError::Expired)
        );
        assert_eq!(
            with("nbf", serde_json::json!(9_000.5)),
            Err(IdTokenError::NotYetValid)
        );
        assert!(matches!(
            with("nbf", "later".into()),
            Err(IdTokenError::Malformed(_))
        ));
        assert!(matches!(
            with("exp", "later".into()),
            Err(IdTokenError::Malformed(_))
        ));
    }
}
