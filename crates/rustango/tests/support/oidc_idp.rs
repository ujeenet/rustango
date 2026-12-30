//! A stub `OpenID` Connect identity provider on loopback: discovery, token, userinfo and a
//! `JWKS`. The test sets the user it signs in; the `id_token` echoes the nonce
//! of the last authorize redirect, as a real identity provider does.

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use axum::routing::{get, post};
use axum::{Json, Router};

/// An ES256 key the stub signs `id_tokens` with.
struct Signer(ring::signature::EcdsaKeyPair);

impl Signer {
    fn new() -> Self {
        use ring::signature::{EcdsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING as ALG};
        let rng = ring::rand::SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&ALG, &rng).unwrap();
        Self(EcdsaKeyPair::from_pkcs8(&ALG, doc.as_ref(), &rng).unwrap())
    }

    fn jwk(&self) -> serde_json::Value {
        use ring::signature::KeyPair as _;
        let p = self.0.public_key().as_ref();
        serde_json::json!({"kty": "EC", "crv": "P-256", "kid": "k1",
            "x": b64(&p[1..33]), "y": b64(&p[33..65])})
    }

    fn sign(&self, claims: &serde_json::Value) -> String {
        let head = b64(br#"{"alg":"ES256","kid":"k1"}"#);
        let input = format!("{head}.{}", b64(claims.to_string().as_bytes()));
        let sig = self
            .0
            .sign(&ring::rand::SystemRandom::new(), input.as_bytes())
            .unwrap();
        format!("{input}.{}", b64(sig.as_ref()))
    }
}

fn b64(v: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v)
}

/// The stub identity provider. Its client id is `cid`.
#[derive(Clone)]
pub struct Idp {
    pub issuer: String,
    claims: Arc<Mutex<serde_json::Value>>,
    nonce: Arc<Mutex<Option<String>>>,
    away: Arc<AtomicBool>,
}

impl Idp {
    /// Serve the stub on a free loopback port. Allows loopback egress for
    /// provider rows (process env: callers serialize their tests).
    pub async fn start() -> Self {
        std::env::set_var("RUSTANGO_OUTBOUND_ALLOW", "127.0.0.1");
        std::env::set_var("RUSTANGO_TENANT_OUTBOUND_ALLOW", "127.0.0.1");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let claims = Arc::new(Mutex::new(serde_json::json!({})));
        let nonce: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let doc = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/auth"),
            "token_endpoint": format!("{issuer}/token"),
            "userinfo_endpoint": format!("{issuer}/userinfo"),
            "jwks_uri": format!("{issuer}/jwks"),
        });
        let key = Arc::new(Signer::new());
        let jwks = serde_json::json!({"keys": [key.jwk()]});
        let (user, iss, n) = (claims.clone(), issuer.clone(), nonce.clone());
        let info = claims.clone();
        let away = Arc::new(AtomicBool::new(false));
        let gone = away.clone();
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || async move { Json(doc) }),
            )
            .route("/jwks", get(move || async move { Json(jwks) }))
            .route(
                "/token",
                post(move || async move {
                    if gone.load(Ordering::Relaxed) {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    let now = chrono::Utc::now().timestamp();
                    let u = user.lock().unwrap().clone();
                    let mut c = serde_json::json!({"iss": iss, "aud": "cid", "exp": now + 300,
                        "sub": u["sub"].clone(), "nonce": n.lock().unwrap().clone()});
                    for (k, v) in u.as_object().unwrap() {
                        c[k] = v.clone();
                    }
                    Json(
                        serde_json::json!({"access_token": "at", "token_type": "Bearer",
                        "id_token": key.sign(&c)}),
                    )
                    .into_response()
                }),
            )
            .route(
                "/userinfo",
                get(move || async move { Json(info.lock().unwrap().clone()) }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            issuer,
            claims,
            nonce,
            away,
        }
    }

    /// Whether the token endpoint answers `503`.
    pub fn away(&self, away: bool) {
        self.away.store(away, Ordering::Relaxed);
    }

    /// The user the next sign-in is: a verified email, plus `extra` claims
    /// (in userinfo and the `id_token`).
    pub fn sign_in_as(&self, sub: &str, email: &str, extra: &serde_json::Value) {
        let mut c = serde_json::json!({"sub": sub, "email": email, "email_verified": true});
        for (k, v) in extra.as_object().into_iter().flatten() {
            c[k] = v.clone();
        }
        *self.claims.lock().unwrap() = c;
    }

    /// Remember the nonce an authorize redirect carries, so the next
    /// `id_token` echoes it.
    pub fn note_authorize(&self, location: &str) {
        *self.nonce.lock().unwrap() = location
            .split(['?', '&'])
            .find_map(|kv| kv.strip_prefix("nonce="))
            .map(str::to_owned);
    }
}
