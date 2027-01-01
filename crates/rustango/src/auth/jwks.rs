//! RS256 / ES256 / EdDSA keys, JWS parsing and the one JWKS cache, shared by SSO
//! id_tokens and `auth::jwt`.
//!
//! Key sets are cached per URL, egress policy and client hook for the response's
//! `max-age` (5 minutes to 12 hours), and refetched early at most once a
//! minute when a token names a key the set lacks (rotation). While the
//! provider is down the last good set stays in use, up to 24 hours after it
//! was fetched, so a revoked key never lives longer than that.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{Map, Value};

/// A public-key JWS algorithm. HS256 is not one: its key is a shared
/// secret, so a public key can never be used as one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Algorithm {
    /// RSASSA-PKCS1-v1_5 with SHA-256, keys of 2048 bits or more.
    Rs256,
    /// ECDSA on P-256 with SHA-256.
    Es256,
    /// Ed25519 (an `OKP` key with `crv: Ed25519`).
    EdDsa,
}

impl Algorithm {
    /// The JOSE name, as in a token's `alg` header.
    #[must_use]
    #[cfg_attr(not(feature = "jwt-asym"), allow(dead_code))]
    pub fn name(self) -> &'static str {
        match self {
            Self::Rs256 => "RS256",
            Self::Es256 => "ES256",
            Self::EdDsa => "EdDSA",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "RS256" => Some(Self::Rs256),
            "ES256" => Some(Self::Es256),
            "EdDSA" => Some(Self::EdDsa),
            _ => None,
        }
    }
}

/// Why a JWS failed before its claims were read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JwsError {
    /// Not three dot-separated parts.
    Shape,
    /// A part does not decode.
    Malformed(&'static str),
    /// An algorithm other than RS256 / ES256 / EdDSA.
    Algorithm(String),
    /// No key has this `kid` (or fits the algorithm).
    #[cfg_attr(not(any(feature = "sso", feature = "jwt-jwks")), allow(dead_code))]
    UnknownKey,
    #[cfg_attr(not(any(feature = "sso", feature = "jwt-jwks")), allow(dead_code))]
    BadSignature,
    /// The key set could not be fetched or read.
    #[cfg_attr(not(any(feature = "sso", feature = "jwt-jwks")), allow(dead_code))]
    Keys(String),
}

#[derive(Debug, Clone)]
enum Material {
    /// Modulus and exponent, big-endian without leading zeros.
    Rsa { n: Vec<u8>, e: Vec<u8> },
    /// Uncompressed SEC1 point.
    P256(Vec<u8>),
    /// The 32-byte Ed25519 public key.
    Ed25519(Vec<u8>),
}

/// One verifying key: its algorithm is fixed by its type, never by a token.
#[derive(Debug, Clone)]
pub(crate) struct Key {
    #[cfg_attr(not(any(feature = "sso", feature = "jwt-jwks")), allow(dead_code))]
    kid: Option<String>,
    alg: Algorithm,
    material: Material,
}

impl Key {
    /// An RSA key from its big-endian modulus and exponent.
    pub(crate) fn rsa(n: &[u8], e: &[u8]) -> Self {
        Self {
            kid: None,
            alg: Algorithm::Rs256,
            material: Material::Rsa {
                n: strip_zeros(n.to_vec()),
                e: strip_zeros(e.to_vec()),
            },
        }
    }

    /// A P-256 key from its uncompressed SEC1 point.
    fn p256(point: &[u8]) -> Option<Self> {
        (point.len() == 65 && point[0] == 4).then(|| Self {
            kid: None,
            alg: Algorithm::Es256,
            material: Material::P256(point.to_vec()),
        })
    }

    /// An Ed25519 key from its 32 bytes.
    fn ed25519(key: &[u8]) -> Option<Self> {
        (key.len() == 32).then(|| Self {
            kid: None,
            alg: Algorithm::EdDsa,
            material: Material::Ed25519(key.to_vec()),
        })
    }

    #[cfg(feature = "jwt-asym")]
    pub(crate) fn alg(&self) -> Algorithm {
        self.alg
    }

    /// RSA modulus length in bits, `None` for an EC key.
    #[cfg(feature = "jwt-asym")]
    pub(crate) fn rsa_bits(&self) -> Option<usize> {
        match &self.material {
            Material::Rsa { n, .. } => Some(
                n.first()
                    .map_or(0, |b| n.len() * 8 - b.leading_zeros() as usize),
            ),
            Material::P256(_) | Material::Ed25519(_) => None,
        }
    }

    pub(crate) fn verifies(&self, input: &[u8], sig: &[u8]) -> bool {
        use ring::signature as s;
        match &self.material {
            Material::Rsa { n, e } => s::RsaPublicKeyComponents { n, e }
                .verify(&s::RSA_PKCS1_2048_8192_SHA256, input, sig)
                .is_ok(),
            Material::P256(point) => crate::crypto::internal::es256_verifies(
                point,
                input,
                sig,
                crate::crypto::internal::Es256Encoding::Fixed,
            ),
            Material::Ed25519(key) => s::UnparsedPublicKey::new(&s::ED25519, key)
                .verify(input, sig)
                .is_ok(),
        }
    }
}

fn b64(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).ok()
}

fn strip_zeros(mut v: Vec<u8>) -> Vec<u8> {
    let lead = v.iter().take_while(|b| **b == 0).count();
    v.drain(..lead);
    v
}

/// A compact JWS split into its parts.
pub(crate) struct Jws<'a> {
    pub(crate) alg: Algorithm,
    #[cfg_attr(not(any(feature = "sso", feature = "jwt-jwks")), allow(dead_code))]
    pub(crate) kid: Option<String>,
    pub(crate) input: &'a [u8],
    pub(crate) sig: Vec<u8>,
    pub(crate) claims: Map<String, Value>,
}

/// Split `token`. Only RS256, ES256 and EdDSA headers parse, so `none` and every
/// HMAC algorithm are refused before any key is looked at.
pub(crate) fn split(token: &str) -> Result<Jws<'_>, JwsError> {
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(JwsError::Shape);
    };
    let header: Map<String, Value> = b64(h)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or(JwsError::Malformed("header"))?;
    if header.contains_key("crit") {
        return Err(JwsError::Malformed("crit header"));
    }
    let alg_name = header.get("alg").and_then(Value::as_str).unwrap_or("");
    let alg = Algorithm::parse(alg_name).ok_or_else(|| JwsError::Algorithm(alg_name.to_owned()))?;
    let claims: Map<String, Value> = b64(p)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or(JwsError::Malformed("payload"))?;
    Ok(Jws {
        alg,
        kid: header.get("kid").and_then(Value::as_str).map(str::to_owned),
        input: token[..h.len() + 1 + p.len()].as_bytes(),
        sig: b64(s).ok_or(JwsError::Malformed("signature"))?,
        claims,
    })
}

/// The DER body and label of the first PEM block in `text`.
#[cfg(feature = "jwt-asym")]
pub(crate) fn pem_decode(text: &str) -> Option<(String, Vec<u8>)> {
    use base64::engine::general_purpose::STANDARD;
    let mut label = None;
    let mut body = String::new();
    for line in text.lines().map(str::trim) {
        if let Some(l) = line
            .strip_prefix("-----BEGIN ")
            .and_then(|l| l.strip_suffix("-----"))
        {
            label = Some(l.to_owned());
        } else if line.starts_with("-----END ") {
            return label.and_then(|l| Some((l, STANDARD.decode(&body).ok()?)));
        } else if label.is_some() {
            body.push_str(line);
        }
    }
    None
}

/// One DER element: tag, contents, and the bytes after it.
#[cfg(feature = "jwt-asym")]
fn der(d: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, d) = d.split_first()?;
    let (&first, mut d) = d.split_first()?;
    let len = if first < 0x80 {
        usize::from(first)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 || d.len() < n {
            return None;
        }
        let (bytes, rest) = d.split_at(n);
        d = rest;
        bytes.iter().fold(0, |a, b| (a << 8) | usize::from(*b))
    };
    (d.len() >= len).then(|| (tag, &d[..len], &d[len..]))
}

/// A PKCS#1 `RSAPublicKey`: `SEQUENCE { n INTEGER, e INTEGER }`.
#[cfg(feature = "jwt-asym")]
fn rsa_public_key(d: &[u8]) -> Option<Key> {
    let (0x30, seq, []) = der(d)? else {
        return None;
    };
    let (0x02, n, rest) = der(seq)? else {
        return None;
    };
    let (0x02, e, []) = der(rest)? else {
        return None;
    };
    Some(Key::rsa(n, e))
}

/// A verifying key from PEM: SPKI (`PUBLIC KEY`, RSA, P-256 or Ed25519) or PKCS#1
/// (`RSA PUBLIC KEY`).
#[cfg(feature = "jwt-asym")]
pub(crate) fn public_key_from_pem(pem: &str) -> Option<Key> {
    const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
    const EC: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
    const P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    const ED25519: &[u8] = &[0x2b, 0x65, 0x70];
    let (label, body) = pem_decode(pem)?;
    match label.as_str() {
        "RSA PUBLIC KEY" => rsa_public_key(&body),
        "PUBLIC KEY" => {
            let (0x30, seq, []) = der(&body)? else {
                return None;
            };
            let (0x30, alg, rest) = der(seq)? else {
                return None;
            };
            let (0x03, bits, []) = der(rest)? else {
                return None;
            };
            let (0, key) = bits.split_first()? else {
                return None;
            };
            let (0x06, oid, params) = der(alg)? else {
                return None;
            };
            match oid {
                RSA => rsa_public_key(key),
                EC => match der(params)? {
                    (0x06, P256, []) => Key::p256(key),
                    _ => None,
                },
                ED25519 if params.is_empty() => Key::ed25519(key),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A P-256 key from its uncompressed point, as a signer reports it.
#[cfg(feature = "jwt-asym")]
pub(crate) fn p256_key(point: &[u8]) -> Option<Key> {
    Key::p256(point)
}

/// An Ed25519 key from its 32 bytes, as a signer reports it.
#[cfg(feature = "jwt-asym")]
pub(crate) fn ed25519_key(key: &[u8]) -> Option<Key> {
    Key::ed25519(key)
}

#[cfg(any(feature = "sso", all(test, feature = "jwt-jwks")))]
pub(crate) use set::KeySet;
#[cfg(any(feature = "sso", feature = "jwt-jwks"))]
pub(crate) use set::{check_signature, key_set};

/// Fetched key sets and their cache.
#[cfg(any(feature = "sso", feature = "jwt-jwks"))]
mod set {
    use std::collections::HashMap;
    use std::future::Future;
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::{b64, Algorithm, Jws, JwsError, Key};
    use crate::http::outbound::TargetPolicy;

    /// One fetched key set.
    #[derive(Debug)]
    pub(crate) struct KeySet {
        keys: Vec<Key>,
        fetched: Instant,
        ttl: Duration,
    }

    impl KeySet {
        /// The usable signing keys of a JWKS document; others are skipped.
        fn parse(body: &[u8], ttl: Duration) -> Result<Self, String> {
            let doc: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            let list = doc
                .get("keys")
                .and_then(Value::as_array)
                .ok_or("no `keys` array")?;
            let text = |k: &Value, f: &str| k.get(f).and_then(Value::as_str).map(str::to_owned);
            let keys = list
                .iter()
                .filter(|k| text(k, "use").is_none_or(|u| u == "sig"))
                .filter_map(|k| {
                    let mut key = match (text(k, "kty")?.as_str(), text(k, "crv")) {
                        ("RSA", _) => Key::rsa(&b64(&text(k, "n")?)?, &b64(&text(k, "e")?)?),
                        ("EC", Some(c)) if c == "P-256" => {
                            let (x, y) = (b64(&text(k, "x")?)?, b64(&text(k, "y")?)?);
                            if x.len() != 32 || y.len() != 32 {
                                return None;
                            }
                            Key::p256(&[&[4u8][..], &x, &y].concat())?
                        }
                        ("OKP", Some(c)) if c == "Ed25519" => Key::ed25519(&b64(&text(k, "x")?)?)?,
                        _ => return None,
                    };
                    if text(k, "alg").is_some_and(|d| Algorithm::parse(&d) != Some(key.alg)) {
                        return None;
                    }
                    key.kid = text(k, "kid");
                    Some(key)
                })
                .collect();
            Ok(Self {
                keys,
                fetched: Instant::now(),
                ttl,
            })
        }

        fn knows(&self, kid: Option<&str>) -> bool {
            kid.is_none_or(|kid| self.keys.iter().any(|k| k.kid.as_deref() == Some(kid)))
        }

        /// A set parsed from `doc`, for tests.
        #[cfg(test)]
        pub(crate) fn from_doc(doc: &Value) -> Self {
            Self::parse(doc.to_string().as_bytes(), DEFAULT_TTL).unwrap()
        }

        #[cfg(all(test, feature = "sso"))]
        pub(crate) fn is_empty(&self) -> bool {
            self.keys.is_empty()
        }
    }

    /// Check the signature against the keys of `set` that have the token's
    /// algorithm and `kid`.
    pub(crate) fn check_signature(set: &KeySet, jws: &Jws<'_>) -> Result<(), JwsError> {
        let mut candidates = set
            .keys
            .iter()
            .filter(|k| k.alg == jws.alg)
            .filter(|k| jws.kid.is_none() || k.kid == jws.kid)
            .peekable();
        if candidates.peek().is_none() {
            return Err(JwsError::UnknownKey);
        }
        if candidates.any(|k| k.verifies(jws.input, &jws.sig)) {
            Ok(())
        } else {
            Err(JwsError::BadSignature)
        }
    }

    const DEFAULT_TTL: Duration = Duration::from_secs(3600);
    const MIN_TTL: Duration = Duration::from_secs(300);
    /// Half of [`MAX_STALE`], so every set can outlive an outage.
    const MAX_TTL: Duration = Duration::from_secs(43_200);
    /// Longest use of a set after its last good fetch, when refreshes fail.
    const MAX_STALE: Duration = Duration::from_secs(86_400);
    /// How long after a failed fetch nothing is fetched.
    const FAIL_TTL: Duration = Duration::from_secs(30);
    /// Least time between two fetches of one set for an unknown `kid`.
    const REFETCH_GAP: Duration = Duration::from_secs(60);
    /// Most key sets cached; past it, the oldest is dropped.
    const MAX_SETS: usize = 256;

    /// URL, egress policy and whether a client hook fetched it: a set
    /// fetched one way says nothing about another, as with discovery.
    type CacheKey = (String, TargetPolicy, bool);

    enum Cached {
        Good(Arc<KeySet>),
        /// The last fetch failed; `last_good` is the set from before it.
        Failed {
            at: Instant,
            error: String,
            last_good: Option<Arc<KeySet>>,
        },
    }

    impl Cached {
        fn at(&self) -> Instant {
            match self {
                Self::Good(set) => set.fetched,
                Self::Failed { at, .. } => *at,
            }
        }

        /// The last good set, while it is young enough to trust.
        fn last_good(&self) -> Option<Arc<KeySet>> {
            let set = match self {
                Self::Good(set) => Some(set),
                Self::Failed { last_good, .. } => last_good.as_ref(),
            };
            set.filter(|s| s.fetched.elapsed() < MAX_STALE).cloned()
        }
    }

    /// What the cache says about a set.
    enum Lookup {
        Fresh(Arc<KeySet>),
        /// A fetch failed moments ago: use this, fetch nothing.
        Paused(Result<Arc<KeySet>, String>),
        Due,
    }

    static SETS: LazyLock<Mutex<HashMap<CacheKey, Cached>>> = LazyLock::new(Mutex::default);

    /// When each set was last refetched for an unknown `kid`, success or not.
    static REFETCHED: LazyLock<Mutex<HashMap<CacheKey, Instant>>> = LazyLock::new(Mutex::default);

    /// Claim the one early refetch `key` may run now: none within
    /// [`REFETCH_GAP`] of the set's fetch or of the last attempt. Single-flight:
    /// concurrent callers see the claim and keep the cached set.
    fn claim_refetch(key: &CacheKey, set: &KeySet) -> bool {
        if set.fetched.elapsed() < REFETCH_GAP {
            return false;
        }
        let mut map = REFETCHED.lock().unwrap_or_else(PoisonError::into_inner);
        if map.get(key).is_some_and(|at| at.elapsed() < REFETCH_GAP) {
            return false;
        }
        if map.len() >= MAX_SETS {
            map.retain(|_, at| at.elapsed() < REFETCH_GAP);
        }
        map.insert(key.clone(), Instant::now());
        true
    }

    fn lookup(key: &CacheKey) -> Lookup {
        let map = SETS.lock().unwrap_or_else(PoisonError::into_inner);
        match map.get(key) {
            Some(Cached::Good(set)) if set.fetched.elapsed() < set.ttl => {
                Lookup::Fresh(Arc::clone(set))
            }
            Some(c @ Cached::Failed { at, error, .. }) if at.elapsed() < FAIL_TTL => {
                Lookup::Paused(c.last_good().ok_or_else(|| error.clone()))
            }
            _ => Lookup::Due,
        }
    }

    /// Note a failed fetch; the last good set when it may still be used.
    fn fetch_failed(key: CacheKey, error: String) -> Result<Arc<KeySet>, String> {
        let mut map = SETS.lock().unwrap_or_else(PoisonError::into_inner);
        let last_good = match map.get(&key) {
            // Another request's fetch succeeded meanwhile: keep it.
            Some(Cached::Good(set)) if set.fetched.elapsed() < set.ttl => {
                return Ok(Arc::clone(set));
            }
            found => found.and_then(Cached::last_good),
        };
        if last_good.is_some() {
            tracing::warn!(
                target: "rustango::jwks",
                "JWKS refresh failed, the last good key set stays in use: {error}"
            );
        }
        let answer = last_good.clone().ok_or_else(|| error.clone());
        let failed = Cached::Failed {
            at: Instant::now(),
            error,
            last_good,
        };
        insert(&mut map, key, failed);
        answer
    }

    fn remember(key: CacheKey, set: Arc<KeySet>) {
        let mut map = SETS.lock().unwrap_or_else(PoisonError::into_inner);
        insert(&mut map, key, Cached::Good(set));
    }

    fn insert(map: &mut HashMap<CacheKey, Cached>, key: CacheKey, entry: Cached) {
        if map.len() >= MAX_SETS && !map.contains_key(&key) {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, c)| c.at())
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(key, entry);
    }

    async fn load<F, Fut>(fetch: &F) -> Result<Arc<KeySet>, String>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<(Vec<u8>, Option<u64>), String>>,
    {
        let (body, max_age) = fetch().await?;
        let ttl = max_age.map_or(DEFAULT_TTL, |s| {
            Duration::from_secs(s).clamp(MIN_TTL, MAX_TTL)
        });
        KeySet::parse(&body, ttl).map(Arc::new)
    }

    /// The key set at `url` under `policy`, from the cache or `fetch`
    /// (the body and its `max-age`); `hooked` when a client hook runs the
    /// fetch. A `kid` the set lacks may be a fresh rotation: it refetches
    /// at most once a minute per set, failed attempts included. A failure
    /// keeps the old set, up to [`MAX_STALE`] after it was fetched.
    pub(crate) async fn key_set<F, Fut>(
        url: &str,
        policy: TargetPolicy,
        hooked: bool,
        kid: Option<&str>,
        fetch: F,
    ) -> Result<Arc<KeySet>, JwsError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<(Vec<u8>, Option<u64>), String>>,
    {
        let key: CacheKey = (url.to_owned(), policy, hooked);
        let mut set = match lookup(&key) {
            Lookup::Fresh(set) => set,
            Lookup::Paused(last) => return last.map_err(JwsError::Keys),
            Lookup::Due => match load(&fetch).await {
                Ok(set) => {
                    remember(key.clone(), Arc::clone(&set));
                    set
                }
                Err(e) => return fetch_failed(key, e).map_err(JwsError::Keys),
            },
        };
        if !set.knows(kid) && claim_refetch(&key, &set) {
            match load(&fetch).await {
                Ok(fresh) => {
                    remember(key, Arc::clone(&fresh));
                    set = fresh;
                }
                Err(e) => tracing::warn!(target: "rustango::jwks", "JWKS refetch failed: {e}"),
            }
        }
        Ok(set)
    }

    /// Replace the cached set for `url` with `doc`, fetched a refetch gap ago.
    #[cfg(test)]
    pub(crate) fn plant_aged(url: &str, policy: TargetPolicy, doc: &Value) {
        let mut set = KeySet::from_doc(doc);
        set.fetched = Instant::now().checked_sub(REFETCH_GAP).unwrap();
        remember((url.to_owned(), policy, false), Arc::new(set));
    }

    #[cfg(test)]
    mod tests {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::*;

        /// A set fetched through a client hook is not the plain client's, and
        /// the other way round: each fetches its own.
        #[tokio::test]
        async fn a_hooked_fetch_does_not_share_the_plain_set() {
            let url = "https://authx-hook.test/jwks";
            let hits = AtomicUsize::new(0);
            let fetch = || {
                hits.fetch_add(1, Ordering::SeqCst);
                async { Ok((br#"{"keys":[]}"#.to_vec(), None)) }
            };
            let policy = TargetPolicy::public_only();
            for hooked in [false, true, false, true] {
                key_set(url, policy.clone(), hooked, None, fetch)
                    .await
                    .unwrap();
            }
            assert_eq!(hits.load(Ordering::SeqCst), 2);
        }

        /// Cache an expired set with key `k1`, last fetched `age` ago.
        fn plant_expired(url: &str, age: Duration) {
            let doc = serde_json::json!({"keys": [{
                "kty": "OKP", "crv": "Ed25519", "kid": "k1",
                "x": "A".repeat(43),
            }]});
            let mut set = KeySet::from_doc(&doc);
            assert!(set.knows(Some("k1")));
            set.ttl = Duration::ZERO;
            set.fetched = Instant::now().checked_sub(age).unwrap();
            let key = (url.to_owned(), TargetPolicy::public_only(), false);
            remember(key, Arc::new(set));
        }

        /// An outage keeps the last good set, asks the provider once per
        /// pause, and does not vouch for a key the set lacks.
        #[tokio::test]
        async fn a_failed_refresh_keeps_the_last_good_set() {
            let url = "https://jwks-stale.test/jwks";
            plant_expired(url, MAX_STALE - Duration::from_secs(60));
            let hits = AtomicUsize::new(0);
            let down = || {
                hits.fetch_add(1, Ordering::SeqCst);
                async { Err("down".to_owned()) }
            };
            for kid in ["k1", "k1", "k2"] {
                let policy = TargetPolicy::public_only();
                let set = key_set(url, policy, false, Some(kid), down).await.unwrap();
                assert_eq!(set.knows(Some(kid)), kid == "k1");
            }
            assert_eq!(hits.load(Ordering::SeqCst), 1, "the pause holds");
        }

        /// Past the cap a revoked key is gone, outage or not.
        #[tokio::test]
        async fn the_last_good_set_ends_at_the_cap() {
            let url = "https://jwks-cap.test/jwks";
            plant_expired(url, MAX_STALE);
            for _ in 0..2 {
                let policy = TargetPolicy::public_only();
                let down = || async { Err("down".to_owned()) };
                let got = key_set(url, policy, false, Some("k1"), down).await;
                assert_eq!(got.err(), Some(JwsError::Keys("down".into())));
            }
        }
    }
}

#[cfg(all(test, any(feature = "sso", feature = "jwt-jwks")))]
pub(crate) use set::plant_aged;
